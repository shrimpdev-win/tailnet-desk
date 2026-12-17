//! Desktop Duplication capture and lossless BGRA tile transport.
mod codec;
mod display;
mod dxgi;
mod gdi;
mod mf_h264;
mod multi;
mod topology;
pub mod vdd_control;
mod vdd_install;
pub use vdd_control::probe_display_inventory;

pub use codec::{decode_dirty_rect_frame, DirtyRectEncoder};
pub use display::detect_virtual_display;
pub use dxgi::DxgiFrameSource;
pub use gdi::{release_thread_desktop, sync_thread_to_input_desktop};
pub use mf_h264::{AdaptiveEncoder, MfH264Encoder};
pub use multi::MultiMonitorCaptureManager;
use serde::{Deserialize, Serialize};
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
    use std::time::{Duration, Instant};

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
