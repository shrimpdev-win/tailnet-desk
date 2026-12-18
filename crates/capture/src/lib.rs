//! Desktop Duplication capture and lossless BGRA tile transport.
mod codec;
mod curtain;
mod display;
mod display_mode;
mod dxgi;
mod gdi;
mod mf_h264;
mod multi;
mod topology;
pub mod vdd_control;
mod vdd_install;
pub use vdd_control::probe_display_inventory;

pub use codec::{decode_dirty_rect_frame, DirtyRectEncoder};
pub use curtain::{CurtainDismissal, CurtainError, HostPrivacyCurtain};
pub use display::detect_virtual_display;
pub use display_mode::{
    apply_display_mode, list_display_modes, DisplayModeError, DisplayModeSession, SavedDisplayMode,
};
pub use dxgi::DxgiFrameSource;
pub use gdi::{release_thread_desktop, sync_thread_to_input_desktop};
pub use mf_h264::{AdaptiveEncoder, MfH264Encoder};
pub use multi::MultiMonitorCaptureManager;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use tailnet_desk_protocol::{EncodedFrame, MonitorInfo, QualityProfile, VideoCodec};

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("dxgi desktop duplication access lost (desktop switch / lock / UAC)")]
    AccessLost,
    #[error("desktop access lost during switch or lock")]
    DesktopSwitchAccessLost,
    #[error("display mode or topology changed")]
    DisplayModeChanged,
    #[error("no active display outputs")]
    NoActiveOutputs,
    #[error("desktop duplication unsupported: {0}")]
    UnsupportedDxgi(String),
    #[error("no monitor selected")]
    NoMonitorSelected,
    #[error("monitor not found: {0}")]
    MonitorNotFound(u32),
    #[error("unsupported pixel format: {0}")]
    UnsupportedFormat(String),
    #[error("capture backend error: {0}")]
    Backend(String),
    #[error("[td:vdd.installTimeout] Installer is still running after 10 minutes")]
    VddInstallTimeout,
    #[error("encode/decode error: {0}")]
    EncodeFailed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RectHint {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CursorState {
    pub x: i32,
    pub y: i32,
    pub visible: bool,
}

#[derive(Debug, Clone)]
pub struct RawFrame {
    pub sequence: u64,
    pub monitor_id: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub timestamp_ms: u64,
    pub bgra: Vec<u8>,
    pub dirty_rects: Vec<RectHint>,
    pub cursor: Option<CursorState>,
}

const MIN_BGRA: usize = 512 * 1024;
const MAX_BGRA: usize = 64 * 1024 * 1024;
const POOL_BYTES: usize = 128 * 1024 * 1024;
const POOL_COUNT: usize = 8;

#[derive(Default)]
struct BgraPool(VecDeque<Vec<u8>>);

impl BgraPool {
    fn take(&mut self, len: usize) -> Option<Vec<u8>> {
        let range = len..=len.saturating_add(len / 4);
        let i = self.0.iter().rposition(|b| range.contains(&b.capacity()))?;
        self.0.remove(i)
    }

    fn recycle(&mut self, buf: Vec<u8>) {
        if !(MIN_BGRA..=MAX_BGRA).contains(&buf.capacity()) {
            return;
        }
        let mut bytes = self.0.iter().map(Vec::capacity).sum::<usize>() + buf.capacity();
        while self.0.len() >= POOL_COUNT || bytes > POOL_BYTES {
            let oldest = self.0.pop_front().expect("a single buffer fits the pool");
            bytes -= oldest.capacity();
        }
        self.0.push_back(buf);
    }
}

static BGRA_POOL: std::sync::Mutex<BgraPool> = std::sync::Mutex::new(BgraPool(VecDeque::new()));

fn take_bgra_copy(src: &[u8]) -> Vec<u8> {
    let cached = BGRA_POOL
        .lock()
        .ok()
        .and_then(|mut pool| pool.take(src.len()));
    // Allocate and copy outside the lock, without zeroing the destination first.
    let mut buf = cached.unwrap_or_else(|| Vec::with_capacity(src.len()));
    buf.clear();
    buf.extend_from_slice(src);
    buf
}

fn recycle_bgra_buffer(buf: Vec<u8>) {
    if (MIN_BGRA..=MAX_BGRA).contains(&buf.capacity()) {
        if let Ok(mut pool) = BGRA_POOL.lock() {
            pool.recycle(buf);
        }
    }
}

impl Drop for RawFrame {
    fn drop(&mut self) {
        recycle_bgra_buffer(std::mem::take(&mut self.bgra));
    }
}

impl RawFrame {
    /// Keep damage relative to the last encoded image when replacing a queued
    /// delta. An empty list requests a full comparison, also bounding backlog.
    pub fn include_skipped_damage(&mut self, skipped: &Self) {
        if self.dirty_rects.is_empty()
            || skipped.dirty_rects.is_empty()
            || self.dirty_rects.len() + skipped.dirty_rects.len() > 256
            || self.sequence != skipped.sequence.wrapping_add(1)
        {
            self.dirty_rects.clear();
        } else {
            self.dirty_rects.extend_from_slice(&skipped.dirty_rects);
        }
    }
}

/// Shared pacing and wire measurements for the interactive and service hosts.
pub mod pipeline {
    use super::QualityProfile;
    #[cfg(windows)]
    use std::{
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        sync::Arc,
    };
    use std::{
        thread,
        time::{Duration, Instant},
    };
    #[cfg(windows)]
    use windows::{
        core::PCWSTR,
        Win32::{
            Foundation::{HANDLE, WAIT_FAILED},
            System::Threading::{
                CreateEventW, CreateWaitableTimerExW, SetEvent, SetWaitableTimer,
                WaitForMultipleObjects, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
            },
        },
    };

    /// Create and wait on the capture thread so the park fallback targets it.
    pub struct FramePacer {
        waker: PacerWaker,
        #[cfg(windows)]
        timer: Option<OwnedHandle>,
    }

    #[derive(Clone)]
    pub struct PacerWaker {
        thread: thread::Thread,
        #[cfg(windows)]
        event: Option<Arc<OwnedHandle>>,
    }

    impl PacerWaker {
        pub fn wake(&self) {
            #[cfg(windows)]
            if let Some(event) = &self.event {
                // SAFETY: This Arc keeps the auto-reset event alive.
                let _ = unsafe { SetEvent(HANDLE(event.as_raw_handle())) };
            }
            self.thread.unpark();
        }
    }

    impl Default for FramePacer {
        fn default() -> Self {
            Self::new()
        }
    }

    impl FramePacer {
        #[cfg(windows)]
        fn handles() -> Option<(OwnedHandle, Arc<OwnedHandle>)> {
            // SAFETY: Unnamed kernel objects with default security. Each successful
            // creation transfers its unique handle to exactly one OwnedHandle.
            unsafe {
                let timer = [CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, 0]
                    .into_iter()
                    .find_map(|flags| {
                        CreateWaitableTimerExW(None, PCWSTR::null(), flags, TIMER_ALL_ACCESS.0).ok()
                    })?;
                let timer = OwnedHandle::from_raw_handle(timer.0);
                let event = CreateEventW(None, false, false, PCWSTR::null()).ok()?;
                Some((timer, Arc::new(OwnedHandle::from_raw_handle(event.0))))
            }
        }

        pub fn new() -> Self {
            #[cfg(windows)]
            let (timer, event) = Self::handles().unzip();
            Self {
                waker: PacerWaker {
                    thread: thread::current(),
                    #[cfg(windows)]
                    event,
                },
                #[cfg(windows)]
                timer,
            }
        }

        pub fn waker(&self) -> PacerWaker {
            self.waker.clone()
        }

        pub fn wait(&self, delay: Duration) {
            if delay.is_zero() {
                return;
            }
            #[cfg(windows)]
            if let (Some(timer), Some(event)) = (&self.timer, &self.waker.event) {
                let timer = HANDLE(timer.as_raw_handle());
                let handles = [HANDLE(event.as_raw_handle()), timer];
                let due = -((delay.as_nanos() / 100).clamp(1, i64::MAX as u128) as i64);
                let timeout = delay
                    .as_nanos()
                    .div_ceil(1_000_000)
                    // Leave a clock tick of slack for the coarse backup timeout.
                    .saturating_add(16)
                    .min(u128::from(u32::MAX - 1)) as u32;
                // SAFETY: Both handles outlive the wait. The timer is one-shot
                // with a relative due time and no callback or retained pointer.
                unsafe {
                    if SetWaitableTimer(timer, &due, 0, None, None, false).is_ok()
                        && WaitForMultipleObjects(&handles, false, timeout) != WAIT_FAILED
                    {
                        return;
                    }
                }
            }
            thread::park_timeout(delay);
        }
    }

    pub fn profile(h264: bool, requested: QualityProfile) -> QualityProfile {
        if h264 {
            requested
        } else {
            QualityProfile::SharpText
        }
    }

    pub fn capture_delay(outputs: usize, produced: bool, fps: u8, elapsed: Duration) -> Duration {
        let remaining = (Duration::from_secs(1) / u32::from(fps.max(1))).saturating_sub(elapsed);
        if outputs > 1 && !produced {
            remaining.min(Duration::from_millis(3))
        } else {
            remaining
        }
    }

    #[derive(Clone, Copy, Default)]
    pub struct FrameSample {
        pub capture_us: u64,
        pub encode_us: u64,
        pub wire_bytes: u64,
    }

    const WINDOW: usize = 120;
    pub struct PipelineStats {
        samples: [FrameSample; WINDOW],
        len: usize,
        next: usize,
        last_log: Instant,
    }

    impl Default for PipelineStats {
        fn default() -> Self {
            Self {
                samples: [FrameSample::default(); WINDOW],
                len: 0,
                next: 0,
                last_log: Instant::now(),
            }
        }
    }

    impl PipelineStats {
        fn percentiles(&self, value: impl Fn(FrameSample) -> u64) -> [u64; 3] {
            let mut values = [0; WINDOW];
            for (dst, sample) in values.iter_mut().zip(&self.samples[..self.len]) {
                *dst = value(*sample);
            }
            values[..self.len].sort_unstable();
            [50, 95, 99].map(|p| values[(self.len * p).div_ceil(100) - 1])
        }

        /// Count only fully written batches. Superseded or retired frames
        /// must not skew the distribution of delivered frames.
        pub fn record(&mut self, sample: FrameSample) {
            self.samples[self.next] = sample;
            self.next = (self.next + 1) % WINDOW;
            self.len = (self.len + 1).min(WINDOW);
            if self.last_log.elapsed() >= Duration::from_secs(5) {
                self.last_log = Instant::now();
                tracing::debug!(
                    frames = self.len,
                    capture_us = ?self.percentiles(|s| s.capture_us),
                    encode_us = ?self.percentiles(|s| s.encode_us),
                    wire_bytes = ?self.percentiles(|s| s.wire_bytes),
                    "host video p50/p95/p99"
                );
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn zero_delay_preserves_pending_wake_and_timed_wait_expires() {
            let pacer = FramePacer::new();
            pacer.waker().wake();
            let start = Instant::now();
            pacer.wait(Duration::ZERO);
            pacer.wait(Duration::from_secs(1));
            assert!(start.elapsed() < Duration::from_millis(50));
            let start = Instant::now();
            pacer.wait(Duration::from_millis(10));
            let elapsed = start.elapsed();
            assert!(
                elapsed >= Duration::from_millis(5) && elapsed < Duration::from_millis(200),
                "{elapsed:?}"
            );
        }

        #[test]
        fn wake_interrupts_long_wait() {
            fn send_sync<T: Send + Sync>() {}
            send_sync::<FramePacer>();
            send_sync::<PacerWaker>();
            let pacer = FramePacer::new();
            let waker = pacer.waker();
            let sender = thread::spawn(move || {
                thread::sleep(Duration::from_millis(10));
                let sent = Instant::now();
                waker.wake();
                sent
            });
            pacer.wait(Duration::from_secs(2));
            let end = Instant::now();
            let sent = sender.join().unwrap();
            let latency = end
                .checked_duration_since(sent)
                .expect("wait ended before wake");
            eprintln!("Wake latency: {latency:?}");
            assert!(latency < Duration::from_millis(50), "{latency:?}");
        }

        #[test]
        fn only_idle_multi_monitor_polls_shorten_the_budget() {
            let elapsed = Duration::from_millis(1);
            assert_eq!(
                capture_delay(2, false, 20, elapsed),
                Duration::from_millis(3)
            );
            assert_eq!(
                capture_delay(1, false, 20, elapsed),
                Duration::from_millis(49)
            );
            assert_eq!(
                capture_delay(4, true, 20, elapsed),
                Duration::from_millis(49)
            );
            assert_eq!(
                capture_delay(4, true, 20, Duration::from_secs(1)),
                Duration::ZERO
            );
            assert_eq!(
                profile(true, QualityProfile::Balanced),
                QualityProfile::Balanced
            );
            assert_eq!(
                profile(false, QualityProfile::Balanced),
                QualityProfile::SharpText
            );
        }

        #[test]
        fn stats_ignore_unused_slots_and_expire_old_samples() {
            let mut stats = PipelineStats::default();
            for n in 1..=140 {
                stats.record(FrameSample {
                    capture_us: n,
                    encode_us: 2 * n,
                    wire_bytes: 3 * n,
                });
                if n == 1 {
                    assert_eq!(stats.percentiles(|s| s.encode_us), [2; 3]);
                }
            }
            assert_eq!(stats.percentiles(|s| s.capture_us), [80, 134, 139]);
            assert_eq!(stats.percentiles(|s| s.wire_bytes), [240, 402, 417]);
        }
    }
}

pub trait FrameSource: Send {
    fn list_monitors(&self) -> Result<Vec<MonitorInfo>, CaptureError>;
    fn select_monitor(&mut self, monitor_id: u32) -> Result<(), CaptureError>;
    fn capture_frame(&mut self, timeout_ms: u32) -> Result<Option<RawFrame>, CaptureError>;
    fn recover(&mut self) -> Result<(), CaptureError>;
}

pub trait VideoEncoder: Send {
    fn codec(&self) -> VideoCodec;
    fn set_profile(&mut self, profile: QualityProfile, target_fps: u8);
    fn encode(
        &mut self,
        frame: &RawFrame,
        force_keyframe: bool,
    ) -> Result<EncodedFrame, CaptureError>;
}

pub struct MockFrameSource {
    monitor: MonitorInfo,
    selected: bool,
    lost: bool,
    sequence: u64,
    recoveries: usize,
}

impl MockFrameSource {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            monitor: MonitorInfo {
                id: 0,
                name: "Mock".into(),
                width,
                height,
                origin_x: 0,
                origin_y: 0,
                dpi_scale_percent: 100,
                is_primary: true,
                is_virtual: false,
            },
            selected: false,
            lost: false,
            sequence: 0,
            recoveries: 0,
        }
    }
    pub fn simulate_access_lost(&mut self) {
        self.lost = true;
    }
    pub fn recovery_count(&self) -> usize {
        self.recoveries
    }
}

impl FrameSource for MockFrameSource {
    fn list_monitors(&self) -> Result<Vec<MonitorInfo>, CaptureError> {
        Ok(vec![self.monitor.clone()])
    }
    fn select_monitor(&mut self, monitor_id: u32) -> Result<(), CaptureError> {
        if monitor_id != self.monitor.id {
            return Err(CaptureError::MonitorNotFound(monitor_id));
        }
        self.selected = true;
        Ok(())
    }
    fn capture_frame(&mut self, _timeout_ms: u32) -> Result<Option<RawFrame>, CaptureError> {
        if !self.selected {
            return Err(CaptureError::NoMonitorSelected);
        }
        if self.lost {
            return Err(CaptureError::AccessLost);
        }
        let (width, height) = (self.monitor.width, self.monitor.height);
        let len = codec::image_len(width, height)?;
        let stride = width
            .checked_mul(4)
            .ok_or_else(|| CaptureError::Backend("invalid mock stride".into()))?;
        self.sequence += 1;
        let mut bgra = vec![0; len];
        for (i, pixel) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel.copy_from_slice(&[
                i as u8,
                (i / width as usize) as u8,
                self.sequence as u8,
                255,
            ]);
        }
        Ok(Some(RawFrame {
            sequence: self.sequence,
            monitor_id: self.monitor.id,
            width,
            height,
            stride,
            timestamp_ms: self.sequence * 16,
            bgra,
            dirty_rects: vec![RectHint {
                x: 0,
                y: 0,
                width,
                height,
            }],
            cursor: None,
        }))
    }
    fn recover(&mut self) -> Result<(), CaptureError> {
        if !self.selected {
            return Err(CaptureError::NoMonitorSelected);
        }
        self.lost = false;
        self.recoveries += 1;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HardwareEncoderInfo {
    pub mf_h264_available: bool,
    pub preferred_vendor: Option<String>,
    pub fallback_reason: Option<String>,
}

#[derive(Default)]
pub struct MfH264EncoderStub;
impl MfH264EncoderStub {
    pub fn new() -> Self {
        Self
    }
    pub fn probe_hardware() -> HardwareEncoderInfo {
        MfH264Encoder::probe_hardware()
    }
}
impl VideoEncoder for MfH264EncoderStub {
    fn codec(&self) -> VideoCodec {
        VideoCodec::H264AnnexB
    }
    fn set_profile(&mut self, _profile: QualityProfile, _target_fps: u8) {}
    fn encode(
        &mut self,
        _frame: &RawFrame,
        _force_keyframe: bool,
    ) -> Result<EncodedFrame, CaptureError> {
        Err(CaptureError::EncodeFailed(
            "Use MfH264Encoder or AdaptiveEncoder for encoding".into(),
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VirtualDisplayStatus {
    pub detected: bool,
    pub driver_name: Option<String>,
    pub display_count: u32,
    pub headless_detected: bool,
    #[serde(default)]
    pub install_guide_url: String,
    #[serde(default)]
    pub install_guidance_url: String,
    #[serde(default)]
    pub physical_count: u32,
    #[serde(default)]
    pub virtual_count: u32,
    #[serde(default)]
    pub driver_state: String,
    #[serde(default)]
    pub managed_monitor_ids: Vec<u32>,
    #[serde(default)]
    pub presets: Vec<String>,
    #[serde(default)]
    pub can_manage: bool,
}

#[derive(Default)]
pub struct AdaptiveBitrateController;
impl AdaptiveBitrateController {
    pub fn new() -> Self {
        Self
    }
    pub fn recommend(&self, is_derp: bool, rtt_ms: Option<u32>) -> (QualityProfile, u8) {
        use QualityProfile::*;
        match (is_derp, rtt_ms) {
            (false, Some(0..=20)) => (SharpText, 60),
            (false, Some(21..=60)) => (Balanced, 45),
            (false, Some(61..=120)) | (true, Some(0..=60)) => (LowBandwidth, 30),
            _ => (LowBandwidth, 20),
        }
    }
}

#[cfg(test)]
mod tests;
