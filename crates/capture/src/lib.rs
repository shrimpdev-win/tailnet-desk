//! Desktop Duplication capture and lossless BGRA tile transport.
pub mod circuit_breaker;
mod codec;
pub mod cover;
mod cursor_baked;
mod curtain;
mod display;
mod display_mode;
mod dxgi;
mod gdi;
pub mod gpu;
pub mod memory;
mod mf_h264;
pub mod mf_video;
mod multi;
mod picture_clock;
mod topology;
pub mod vdd_control;
mod vdd_install;
pub use vdd_control::probe_display_inventory;

pub use circuit_breaker::{
    AttemptGuard, BreakerRole, CircuitBreakerConfig, CircuitBreakerState, CircuitBreakerStatus,
    CrashCircuitBreaker,
};
pub use codec::{decode_dirty_rect_frame, DirtyRectEncoder};
pub use cursor_baked::{
    classify_hcursor, CursorBakedDetector, CursorBakedSample, Win32CursorSample,
    STEADY_SW_CURSOR_MIN_DURATION, STEADY_SW_CURSOR_MIN_PRESENTS,
};
pub use curtain::{CloseRequest, CurtainDismissal, CurtainError, HostPrivacyCurtain};
pub use display::detect_virtual_display;
pub use display_mode::{
    apply_display_mode, list_display_modes, DisplayModeError, DisplayModeSession, PendingModes,
    SavedDisplayMode,
};
pub use dxgi::DxgiFrameSource;
pub use gdi::{release_thread_desktop, sync_thread_to_input_desktop};
pub use gpu::{
    AdapterLuid, BgraLease, BgraPool, ContextLockGuard, CursorOverlay, FrameExtent,
    GpuCapturedFrame, GpuCursorCompositor, GpuDevice, GpuVendor, Nv12TextureLease, Nv12TexturePool,
    Nv12VideoProcessor, PointerShapeData, PointerShapeKind, DEFAULT_BGRA_POOL_SIZE,
    DEFAULT_NV12_POOL_SIZE,
};
pub use mf_h264::{
    h264_nal_type, hevc_nal_type, is_h264_filler_nal, is_hevc_filler_nal,
    strip_h264_filler_annex_b, strip_hevc_filler_annex_b, AdaptiveEncoder, EncodedChunks,
    MfH264Encoder, H264_NAL_FILLER, HEVC_NAL_FILLER,
};
pub use mf_video::{
    probe_gpu_capabilities, target_bitrate, EncodedBitstream, EncodedOutput, EncoderTier,
    FailureCooldown, FailureKey, GpuLadderEncoder, GpuMftSession, GpuProbeReport, HevcHeaders,
    HevcSessionBudget, HevcVendorPolicy, OutputCodec, SharedHevcSessionBudget,
};
pub use multi::{CaptureSource, MultiMonitorCaptureManager};
pub use picture_clock::PictureClock;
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
    /// The capture device works but cannot create the textures it needs.
    #[error("capture textures unavailable: {0}")]
    TexturesUnavailable(String),
    /// A transient allocation failure. Keep the session and resume on a fresh frame.
    #[error("not enough memory for a video frame")]
    MemoryPressure,
    /// All output slots are leased. This is local backpressure, not an OOM.
    #[error("capture surface still in use")]
    OutputBusy,
    #[error("[td:vdd.installTimeout] Installer is still running after 10 minutes")]
    VddInstallTimeout,
    #[error("encode/decode error: {0}")]
    EncodeFailed(String),
    /// Hardware MFT enumeration succeeded for this adapter and found no matching encoder.
    #[error("No hardware {} MFT available for adapter {adapter_luid}", .codec.as_str())]
    NoHardwareEncoder {
        codec: OutputCodec,
        adapter_luid: AdapterLuid,
    },
    /// A frame or encoder output tagged with a previous privacy/session epoch
    /// was discarded instead of being transmitted.
    #[error("stale media epoch {frame_epoch} discarded (current epoch {current_epoch})")]
    StaleEpoch {
        frame_epoch: u64,
        current_epoch: u64,
    },
}

impl CaptureError {
    /// The number of the Windows error in the message, whose words depend on the language.
    pub fn code(&self) -> Option<String> {
        let text = self.to_string();
        let digits = text.rsplit_once("0x")?.1;
        let digits = digits.get(..8)?;
        digits
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
            .then(|| format!("0x{digits}"))
    }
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

/// How the last picture of a monitor was read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReadBy {
    #[default]
    Unknown,
    Gpu,
    /// Desktop duplication, copied to memory.
    Cpu,
    /// The last image of the desktop duplication once more.
    Snapshot,
    Gdi,
}

/// For the log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PictureSource {
    pub read: ReadBy,
    /// Of the adapter that shows the monitor, as long as it is known.
    pub vendor: Option<GpuVendor>,
    /// Why the GPU rests for a while, if it does.
    pub gpu_paused: Option<&'static str>,
    /// Windows gave the first image of this duplication without a present time, and no
    /// other one since. Such an image is not used.
    pub first_without_time: bool,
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
    pub cursor_rect: Option<RectHint>,
}

const MIN_BGRA: usize = 512 * 1024;
const MAX_BGRA: usize = 64 * 1024 * 1024;
const POOL_BYTES: usize = 128 * 1024 * 1024;
const POOL_COUNT: usize = 8;

#[derive(Default)]
struct CpuBgraPool(VecDeque<Vec<u8>>);

impl CpuBgraPool {
    fn take(&mut self, len: usize) -> Option<Vec<u8>> {
        let range = len..=len.saturating_add(len / 4);
        let i = self.0.iter().rposition(|b| range.contains(&b.capacity()))?;
        self.0.remove(i)
    }

    fn recycle(&mut self, buf: Vec<u8>, pressure: memory::Pressure) {
        let budget = match pressure {
            memory::Pressure::Normal => POOL_BYTES,
            memory::Pressure::Low => 16 * 1024 * 1024,
            memory::Pressure::Critical => 0,
        };
        if !(MIN_BGRA..=MAX_BGRA.min(budget)).contains(&buf.capacity()) {
            return;
        }
        let mut bytes = self.0.iter().map(Vec::capacity).sum::<usize>() + buf.capacity();
        while self.0.len() >= POOL_COUNT || bytes > budget {
            let oldest = self.0.pop_front().expect("a single buffer fits the pool");
            bytes -= oldest.capacity();
        }
        self.0.push_back(buf);
    }
}

static BGRA_POOL: std::sync::Mutex<CpuBgraPool> =
    std::sync::Mutex::new(CpuBgraPool(VecDeque::new()));

/// Retire only spare CPU images; a capture or encoder can still own a live frame.
pub fn release_cached_frames() {
    if let Ok(mut pool) = BGRA_POOL.lock() {
        let retired = std::mem::take(&mut pool.0);
        drop(pool);
        drop(retired);
    }
}

fn take_bgra_copy(src: &[u8]) -> Result<Vec<u8>, CaptureError> {
    let mut buf = BGRA_POOL
        .lock()
        .ok()
        .and_then(|mut pool| pool.take(src.len()))
        .unwrap_or_default();
    // Allocate and copy outside the lock, without zeroing the destination first.
    buf.clear();
    memory::try_reserve(&mut buf, src.len())?;
    buf.extend_from_slice(src);
    Ok(buf)
}

fn resize_bgra_buf(cached: Option<Vec<u8>>, len: usize) -> Result<Vec<u8>, CaptureError> {
    let mut buf = cached.unwrap_or_default();
    let additional = len.saturating_sub(buf.len());
    memory::try_reserve(&mut buf, additional)?;
    buf.resize(len, 0);
    Ok(buf)
}

/// Reuses pooled BGRA storage for callers that overwrite every byte (e.g. GPU
/// staging readback); newly allocated buffers and grown tails are zero-filled.
fn take_bgra_buf(len: usize) -> Result<Vec<u8>, CaptureError> {
    let cached = BGRA_POOL.lock().ok().and_then(|mut pool| pool.take(len));
    resize_bgra_buf(cached, len)
}

fn recycle_bgra_buffer(buf: Vec<u8>) {
    if (MIN_BGRA..=MAX_BGRA).contains(&buf.capacity()) {
        // Sampling can itself drain the pool; never hold its lock here.
        if memory::pressure().is_critical() {
            return;
        }
        if let Ok(mut pool) = BGRA_POOL.lock() {
            pool.recycle(buf, memory::cached_pressure());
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
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::{
        sync::{atomic::AtomicBool, Arc, Mutex},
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

    /// Tagged viewers send SetQuality immediately after authentication. Prepare
    /// the desktop in parallel, but give that first command a bounded head start
    /// over the first encode. Older peers need not send any quality command.
    pub struct StreamQuality {
        settings: (QualityProfile, u8),
        first_deadline: Option<Instant>,
    }

    impl StreamQuality {
        pub fn new(profile: QualityProfile, target_fps: u8, tagged: bool, now: Instant) -> Self {
            Self {
                settings: (profile, target_fps.clamp(1, 60)),
                first_deadline: tagged.then(|| now + Duration::from_millis(200)),
            }
        }

        pub fn choose(&mut self, profile: QualityProfile, target_fps: u8) {
            self.settings = (profile, target_fps.clamp(1, 60));
            self.first_deadline = None;
        }

        /// On a cold start, return the maximum wait before draining commands
        /// again. SetQuality can wake either host sooner.
        pub fn frame_settings(&mut self, now: Instant) -> Result<(QualityProfile, u8), Duration> {
            if let Some(deadline) = self.first_deadline {
                if deadline > now {
                    return Err((deadline - now).min(Duration::from_millis(8)));
                }
                self.first_deadline = None;
            }
            Ok(self.settings)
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
        // Keep idle polls short for new frames unless the viewer is at minimum FPS.
        if outputs > 1 && !produced && fps > 1 {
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
        /// A tagged H.264 delta picture at an interactive Auto rate.
        pub auto_video: bool,
    }

    /// Belongs to one capture queue, never an entire connection. A queued picture
    /// carries this same handle until the last chunk has actually been written.
    #[derive(Debug, Default)]
    pub struct FrameDelivery {
        pub retired: AtomicBool,
        motion: Mutex<Motion>,
    }

    #[derive(Debug, Default)]
    struct Motion {
        last: Option<Instant>,
        pictures: u8,
        compressed_tail: bool,
        not_before: Option<Instant>,
    }

    impl FrameDelivery {
        /// Short bursts of substantial pictures can leave a soft final prediction.
        /// Ignore cursor and small damage updates: a still desktop needs no heartbeat.
        pub fn written(&self, now: Instant, size: (u32, u32), sample: FrameSample) {
            let mut motion = self.motion.lock().unwrap_or_else(|e| e.into_inner());
            let pixels = u64::from(size.0) * u64::from(size.1);
            if !sample.auto_video
                || sample.wire_bytes < pixels.div_ceil(100).max(4096)
                || motion.not_before.is_some_and(|at| now < at)
            {
                motion.pictures = 0;
                return;
            }
            if motion
                .last
                .is_some_and(|at| now.saturating_duration_since(at) > Duration::from_millis(125))
            {
                motion.pictures = 0;
            }
            motion.pictures = motion.pictures.saturating_add(1);
            // Early in a scroll, a well-funded prediction can be sharper than
            // the next IDR. Count it as motion, but leave it on screen if the
            // burst ends there. Half a bit per pixel is a budget heuristic.
            motion.compressed_tail = sample.wire_bytes <= pixels / 16;
            motion.last = Some(now);
        }

        /// Called only on consecutive unchanged polls. The capture queue must be
        /// the sole owner: work in the encoder or on the wire is not idle time.
        pub fn take_refresh(
            queue: &mut Arc<Self>,
            now: Instant,
            profile: QualityProfile,
            fps: u8,
        ) -> bool {
            let Some(delivery) = Arc::get_mut(queue) else {
                return false;
            };
            let motion = delivery.motion.get_mut().unwrap_or_else(|e| e.into_inner());
            if *delivery.retired.get_mut() || profile != QualityProfile::Auto || fps < 20 {
                motion.pictures = 0;
                return false;
            }
            if motion.pictures < 4 || !motion.compressed_tail {
                return false;
            }
            let Some(last) = motion.last else {
                return false;
            };
            let idle = now.saturating_duration_since(last);
            if idle < Duration::from_millis(350) {
                return false;
            }
            motion.pictures = 0;
            if idle >= Duration::from_millis(1500) {
                return false;
            }
            motion.not_before = Some(now + Duration::from_secs(4));
            true
        }
    }

    const WINDOW: usize = 120;

    #[derive(Debug, PartialEq, Eq)]
    struct VideoTotals {
        frames: u64,
        bps: u64,
        fps_tenths: u64,
    }

    pub struct PipelineStats {
        samples: [FrameSample; WINDOW],
        len: usize,
        next: usize,
        last_log: Instant,
        interval_frames: u64,
        interval_bytes: u64,
    }

    impl Default for PipelineStats {
        fn default() -> Self {
            Self {
                samples: [FrameSample::default(); WINDOW],
                len: 0,
                next: 0,
                last_log: Instant::now(),
                interval_frames: 0,
                interval_bytes: 0,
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
            if let Some(totals) = self.record_at(sample, Instant::now()) {
                tracing::debug!(
                    frames = self.len,
                    capture_us = ?self.percentiles(|s| s.capture_us),
                    encode_us = ?self.percentiles(|s| s.encode_us),
                    wire_bytes = ?self.percentiles(|s| s.wire_bytes),
                    interval_sent_frames = totals.frames,
                    sent_video_bps = totals.bps,
                    sent_video_fps_tenths = totals.fps_tenths,
                    "host video p50/p95/p99 and observed video totals across all subscribed monitors"
                );
            }
        }

        fn record_at(&mut self, sample: FrameSample, now: Instant) -> Option<VideoTotals> {
            self.samples[self.next] = sample;
            self.next = (self.next + 1) % WINDOW;
            self.len = (self.len + 1).min(WINDOW);
            self.interval_frames += 1;
            self.interval_bytes += sample.wire_bytes;
            self.take_totals(now)
        }

        fn take_totals(&mut self, now: Instant) -> Option<VideoTotals> {
            // Include idle time before the first write and between reports.
            let elapsed = now.duration_since(self.last_log);
            if self.interval_frames == 0 || elapsed < Duration::from_secs(5) {
                return None;
            }
            let seconds = elapsed.as_secs_f64();
            let totals = VideoTotals {
                frames: self.interval_frames,
                bps: (self.interval_bytes as f64 * 8.0 / seconds).round() as u64,
                fps_tenths: (self.interval_frames as f64 * 10.0 / seconds).round() as u64,
            };
            self.last_log = now;
            self.interval_frames = 0;
            self.interval_bytes = 0;
            Some(totals)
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
        fn stream_quality_prefers_the_viewer_choice_on_the_first_frame() {
            let now = Instant::now();
            let mut stream = StreamQuality::new(QualityProfile::Auto, 60, true, now);
            let next = now + stream.frame_settings(now).unwrap_err();
            stream.choose(QualityProfile::LowBandwidth, 24);
            assert_eq!(
                stream.frame_settings(next),
                Ok((QualityProfile::LowBandwidth, 24))
            );
            stream.choose(QualityProfile::SharpText, 3);
            assert_eq!(
                stream.frame_settings(next),
                Ok((QualityProfile::SharpText, 3))
            );
            stream.choose(QualityProfile::SharpText, 30);
            assert_eq!(
                stream.frame_settings(next),
                Ok((QualityProfile::SharpText, 30))
            );
        }

        #[test]
        fn stream_quality_never_stalls_an_older_viewer_or_restarts_the_wait() {
            let now = Instant::now();
            let mut legacy = StreamQuality::new(QualityProfile::Balanced, 30, false, now);
            assert_eq!(
                legacy.frame_settings(now),
                Ok((QualityProfile::Balanced, 30))
            );
            let mut stream = StreamQuality::new(QualityProfile::Auto, 60, true, now);
            let late = now + Duration::from_millis(250);
            assert_eq!(stream.frame_settings(late), Ok((QualityProfile::Auto, 60)));
            stream.choose(QualityProfile::SharpText, 0);
            assert_eq!(
                stream.frame_settings(late),
                Ok((QualityProfile::SharpText, 1))
            );
            stream.choose(QualityProfile::LowBandwidth, u8::MAX);
            assert_eq!(
                stream.frame_settings(late),
                Ok((QualityProfile::LowBandwidth, 60))
            );
        }

        #[test]
        fn multi_output_capture_delay_respects_minimum_fps() {
            let elapsed = Duration::from_millis(10);
            for produced in [false, true] {
                assert_eq!(
                    capture_delay(2, produced, 1, elapsed),
                    Duration::from_millis(990)
                );
                assert_eq!(
                    capture_delay(2, produced, 1, Duration::from_millis(1001)),
                    Duration::ZERO
                );
            }
            assert_eq!(
                capture_delay(2, false, 0, elapsed),
                Duration::from_millis(990)
            );
            assert_eq!(
                capture_delay(2, false, 60, elapsed),
                Duration::from_millis(3)
            );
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

        fn motion_frame() -> FrameSample {
            FrameSample {
                auto_video: true,
                wire_bytes: 9_000,
                ..FrameSample::default()
            }
        }

        fn burst(stream: &FrameDelivery, start: Instant) -> Instant {
            let mut at = start;
            for _ in 0..4 {
                at += Duration::from_millis(25);
                stream.written(at, (768, 432), motion_frame());
            }
            at
        }

        #[test]
        fn motion_refresh_waits_for_delivery_and_never_repeats_on_idle() {
            let mut stream = Arc::<FrameDelivery>::default();
            let last = burst(&stream, Instant::now());
            let ready = |queue: &mut Arc<_>, ms| {
                FrameDelivery::take_refresh(
                    queue,
                    last + Duration::from_millis(ms),
                    QualityProfile::Auto,
                    60,
                )
            };
            assert!(!ready(&mut stream, 349));
            let in_flight = stream.clone();
            assert!(!ready(&mut stream, 350));
            drop(in_flight);
            assert!(ready(&mut stream, 351));
            assert!(!ready(&mut stream, 719));
            burst(&stream, last + Duration::from_secs(1));
            assert!(!ready(&mut stream, 1500));
            burst(&stream, last + Duration::from_secs(5));
            assert!(ready(&mut stream, 5450));
            assert!(!ready(&mut stream, 10_000));
        }

        #[test]
        fn motion_refresh_does_not_cross_streams_profiles_or_capture_holds() {
            let mut stream = Arc::<FrameDelivery>::default();
            let mut other = Arc::<FrameDelivery>::default();
            let auto = QualityProfile::Auto;
            let mut at = Instant::now();
            for (profile, fps) in [
                (auto, 1),
                (QualityProfile::LowBandwidth, 60),
                (QualityProfile::SharpText, 60),
                (QualityProfile::Balanced, 60),
            ] {
                at = burst(&stream, at) + Duration::from_millis(400);
                assert!(!FrameDelivery::take_refresh(&mut stream, at, profile, fps));
                assert!(!FrameDelivery::take_refresh(&mut stream, at, auto, 60));
            }
            at = burst(&stream, at);
            assert!(!FrameDelivery::take_refresh(
                &mut other,
                at + Duration::from_millis(400),
                auto,
                60
            ));
            assert!(!FrameDelivery::take_refresh(
                &mut stream,
                at + Duration::from_millis(1500),
                auto,
                60
            ));
            at = burst(&stream, at + Duration::from_secs(2));
            stream
                .retired
                .store(true, std::sync::atomic::Ordering::Release);
            assert!(!FrameDelivery::take_refresh(
                &mut stream,
                at + Duration::from_millis(400),
                auto,
                60
            ));
        }

        #[test]
        fn motion_refresh_leaves_a_sharp_tail_alone_even_after_a_compressed_burst() {
            // The last picture, not the average, determines what remains visible.
            for (sizes, refresh) in [
                ([9_000, 9_000, 9_000, 60_000], false),
                ([110_000, 95_000, 75_000, 60_000], false),
                ([43_000, 32_000, 17_000, 9_000], true),
            ] {
                let mut stream = Arc::<FrameDelivery>::default();
                let mut at = Instant::now();
                for wire_bytes in sizes {
                    at += Duration::from_millis(17);
                    stream.written(
                        at,
                        (768, 432),
                        FrameSample {
                            wire_bytes,
                            ..motion_frame()
                        },
                    );
                }
                assert_eq!(
                    FrameDelivery::take_refresh(
                        &mut stream,
                        at + Duration::from_millis(350),
                        QualityProfile::Auto,
                        60,
                    ),
                    refresh
                );
            }
        }

        #[test]
        fn motion_refresh_ignores_small_updates_slow_senders_and_codec_changes() {
            for (picture, size, spacing) in [
                (
                    FrameSample {
                        wire_bytes: 256,
                        ..motion_frame()
                    },
                    (768, 432),
                    25,
                ),
                (motion_frame(), (3840, 2160), 25),
                (
                    FrameSample {
                        auto_video: false,
                        ..motion_frame()
                    },
                    (768, 432),
                    25,
                ),
                (motion_frame(), (768, 432), 126),
            ] {
                let mut stream = Arc::<FrameDelivery>::default();
                let mut at = burst(&stream, Instant::now());
                at += Duration::from_millis(spacing);
                stream.written(at, size, picture);
                for _ in 0..2 {
                    at += Duration::from_millis(25);
                    stream.written(at, (768, 432), motion_frame());
                }
                assert!(!FrameDelivery::take_refresh(
                    &mut stream,
                    at + Duration::from_millis(400),
                    QualityProfile::Auto,
                    60,
                ));
            }
        }

        #[test]
        fn frame_delivery_recovers_from_poisoned_mutex() {
            let mut stream = Arc::<FrameDelivery>::default();
            let poisoned = stream.clone();
            let _ = std::thread::spawn(move || {
                let _guard = poisoned.motion.lock().unwrap();
                panic!("poison motion mutex");
            })
            .join();
            let at = burst(&stream, Instant::now());
            assert!(FrameDelivery::take_refresh(
                &mut stream,
                at + Duration::from_millis(400),
                QualityProfile::Auto,
                60,
            ));
        }

        #[test]
        fn host_video_totals_outlive_the_ring_and_reset_only_after_reporting() {
            let mut stats = PipelineStats::default();
            let start = stats.last_log;
            let sample = FrameSample {
                wire_bytes: 1250,
                ..FrameSample::default()
            };
            let early = start + Duration::from_millis(4999);
            for _ in 0..139 {
                assert_eq!(stats.record_at(sample, early), None);
            }
            let end = start + Duration::from_millis(6250);
            assert_eq!(
                stats.record_at(sample, end),
                Some(VideoTotals {
                    frames: 140,
                    bps: 224_000,
                    fps_tenths: 224,
                })
            );
            assert_eq!(stats.take_totals(end + Duration::from_secs(5)), None);
            assert_eq!(
                stats.record_at(sample, end + Duration::from_secs(5)),
                Some(VideoTotals {
                    frames: 1,
                    bps: 2000,
                    fps_tenths: 2,
                })
            );
            assert_eq!(stats.len, WINDOW);
        }

        #[test]
        fn host_video_totals_include_idle_time_before_the_first_write() {
            let mut stats = PipelineStats::default();
            let start = stats.last_log;
            assert_eq!(stats.take_totals(start + Duration::from_secs(5)), None);
            let sample = FrameSample {
                wire_bytes: 1000,
                ..FrameSample::default()
            };
            assert_eq!(
                stats.record_at(sample, start + Duration::from_secs(12)),
                Some(VideoTotals {
                    frames: 1,
                    bps: 667,
                    fps_tenths: 1,
                })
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
                    ..FrameSample::default()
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
        let mut bgra = take_bgra_buf(len)?;
        self.sequence += 1;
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
            cursor_rect: None,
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
    pub can_add: bool,
    /// Why a driver that is ready takes no more screens: `noFreeSlot`, or `busy` if it does
    /// not answer for a moment.
    #[serde(default)]
    pub add_unavailable_reason: Option<String>,
    /// Windows shows the same picture on a virtual monitor and another one. It cannot be
    /// managed then, and no other can be added. Only for this PC, never sent to a viewer.
    #[serde(default)]
    pub virtual_duplicated: bool,
    #[serde(default)]
    pub can_remove: bool,
}

#[cfg(test)]
mod tests;
