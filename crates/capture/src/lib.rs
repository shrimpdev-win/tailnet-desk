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
