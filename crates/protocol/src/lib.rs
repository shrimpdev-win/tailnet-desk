use serde::{Deserialize, Serialize};

mod chord;
mod chunks;
mod clipboard_image;
mod codec;
mod media_gate;
pub mod recovery;
mod settings_gate;
mod transfer;
mod video_feedback;
mod window_move;
pub use chord::{is_forbidden_key_chord, KeyChordStep};
pub use chunks::*;
pub use clipboard_image::*;
pub use codec::*;
pub use media_gate::*;
pub use settings_gate::*;
pub use transfer::*;
pub use video_feedback::*;
pub use window_move::*;
#[cfg(test)]
mod display_tests;
#[cfg(test)]
mod extension_tests;
#[cfg(test)]
mod plan_a_tests;
#[cfg(test)]
mod tests;

pub const PROTOCOL_VERSION: u16 = 1;
pub const DEFAULT_PORT: u16 = 41730;
pub const FRAME_MAGIC: [u8; 4] = *b"TNDK";
pub const FRAME_FLAG_CHUNKED: u8 = 1;
pub const FRAME_FLAG_CHUNK_LAST: u8 = 2;
pub const FRAME_FLAG_MONITOR_TAGGED: u8 = 0x04;
pub const FRAME_FLAG_KNOWN_MASK: u8 =
    FRAME_FLAG_CHUNKED | FRAME_FLAG_CHUNK_LAST | FRAME_FLAG_MONITOR_TAGGED;
pub const EXT_MULTI_MONITOR_STREAM: &str = "multiMonitorStream";
pub const EXT_QUICK_ACTION_CHORD: &str = "quickActionChord";
pub const EXT_FILE_TRANSFER: &str = "fileTransfer";
/// A single explicit host-side picker, with no remote path argument.
pub const EXT_HOST_FILE_PICKER: &str = "hostFilePicker";
/// Session-bound host reveal for files received during this session. No path crosses the wire.
pub const EXT_REMOTE_FILE_REVEAL: &str = "remoteFileReveal";
/// Copy the host path of a file received in this session, or drop that file into a host
/// window. Like the reveal, it names a transfer only. No path crosses the wire.
pub const EXT_REMOTE_FILE_HANDOFF: &str = "remoteFileHandoff";
/// Legacy wire identifier. Decode older peers' messages without advertising support.
pub const EXT_FILE_PULL: &str = "filePull";
pub const MAX_CLIPBOARD_FILES: usize = 32;
pub const EXT_CLIPBOARD_IMAGE: &str = "clipboardImage";
pub const EXT_CLIPBOARD_SYNC: &str = "clipboardSync";
pub const EXT_REMEMBER_DEVICE: &str = "rememberDevice";
pub const DEVICE_GRANT_TTL_SECS: u64 = 24 * 60 * 60;
pub const EXT_SESSION_RESUME: &str = "sessionResume";
/// Only this exact disconnect reason announces a transient host restart.
pub const HOST_RESTARTING: &str = "Host restarting";
/// Optional reason for a rejected, unanswered approval. Legacy viewers still see a rejection.
pub const APPROVAL_TIMED_OUT: &str = "approvalTimedOut";
pub const EXT_DESKTOP_STATE: &str = "desktopState";
pub const EXT_VIRTUAL_DISPLAY: &str = "virtualDisplay";
/// Advertise these capabilities only in extra_extensions.
pub const EXT_DISPLAY_MODE: &str = "displayMode";
pub const EXT_HOST_CURTAIN: &str = "hostCurtain";
pub const EXT_HOST_PRIVACY_PAUSE: &str = "hostPrivacyPause";
/// Plan A capabilities: must be advertised only in extra_extensions.
pub const EXT_VIDEO_HEVC: &str = "videoHevc";
pub const EXT_AUDIO_OPUS: &str = "audioOpus";
pub const EXT_QUIC_TRANSPORT: &str = "quicTransport";
/// Negotiated only in `extra_extensions`, so older peers keep their v1 handshake.
pub const EXT_GHOST_POINTER: &str = "ghostPointer";
pub const EXT_AUTH_TOTP_OTC: &str = "authTotpOtc";
/// Advertise only in extra_extensions: host notifies viewer when OS/DWM bakes
/// the mouse cursor directly into a monitor's video frames.
pub const EXT_HOST_CURSOR_STATE: &str = "hostCursorState";
/// A left-button press can request suppression of host edge docking for that drag.
pub const EXT_SUPPRESS_EDGE_SNAP: &str = "suppressEdgeSnap";

/// Current `extra_extensions` catalog, including dynamically disabled capabilities.
/// Use `is_extra_extension` when classifying names from older peers as well.
pub const ALL_EXTRA_EXTENSIONS: &[&str] = &[
    EXT_REMEMBER_DEVICE,
    EXT_MOVE_WINDOW,
    EXT_MOVE_FOREGROUND_WINDOW,
    EXT_HOST_FILE_PICKER,
    EXT_REMOTE_FILE_REVEAL,
    EXT_REMOTE_FILE_HANDOFF,
    EXT_DISPLAY_MODE,
    EXT_HOST_CURTAIN,
    EXT_HOST_PRIVACY_PAUSE,
    EXT_VIDEO_HEVC,
    EXT_AUDIO_OPUS,
    EXT_QUIC_TRANSPORT,
    EXT_GHOST_POINTER,
    EXT_AUTH_TOTP_OTC,
    EXT_HOST_CURSOR_STATE,
    EXT_SUPPRESS_EDGE_SNAP,
];

/// Plan A media/transport extensions that may shrink (never expand) across
/// `SessionResume` without breaking session security invariants.
pub const MEDIA_EXTRA_EXTENSIONS: &[&str] = &[EXT_VIDEO_HEVC, EXT_AUDIO_OPUS, EXT_QUIC_TRANSPORT];

/// Returns `true` iff `name` belongs in `extra_extensions` rather than the
/// legacy 8-slot base `extensions` array.
pub fn is_extra_extension(name: &str) -> bool {
    name == EXT_FILE_PULL || ALL_EXTRA_EXTENSIONS.contains(&name)
}

/// Drops Plan A media extensions whose base dependencies are not negotiated.
/// `videoHevc` and `audioOpus` both require `desktopState`.
pub fn restrict_media_extensions(base: &[String], extra: &mut Vec<String>) {
    if !base.iter().any(|e| e == EXT_DESKTOP_STATE) {
        extra.retain(|e| e != EXT_VIDEO_HEVC && e != EXT_AUDIO_OPUS);
    }
}

/// What both sides support, in the order of `supported`. A virtual display needs the
/// desktop state and the stream of several monitors.
pub fn shared_base_extensions(supported: &[&str], offered: &[String]) -> Vec<String> {
    let shared = |name: &str| supported.contains(&name) && offered.iter().any(|e| e == name);
    let displays = shared(EXT_DESKTOP_STATE) && shared(EXT_MULTI_MONITOR_STREAM);
    supported
        .iter()
        .filter(|&&name| shared(name) && (displays || name != EXT_VIRTUAL_DISPLAY))
        .map(|&name| name.to_owned())
        .collect()
}

/// Drops the display extensions whose base dependencies are not negotiated.
pub fn restrict_display_extensions(base: &[String], extra: &mut Vec<String>) {
    let has = |name: &str| base.iter().any(|e| e == name);
    extra.retain(|e| match e.as_str() {
        EXT_DISPLAY_MODE => {
            has(EXT_DESKTOP_STATE) && has(EXT_MULTI_MONITOR_STREAM) && has(EXT_VIRTUAL_DISPLAY)
        }
        EXT_HOST_CURTAIN | EXT_HOST_PRIVACY_PAUSE => has(EXT_DESKTOP_STATE),
        _ => true,
    });
}

/// Enforces the `SessionResume` extension compatibility contract:
/// - Base `extensions` and non-media `extra_extensions` (security/privilege
///   capabilities) must match the original negotiated list identically.
/// - Media `extra_extensions` (`videoHevc`, `audioOpus`, `quicTransport`) may
///   only stay the same or shrink to a duplicate-free subset (no additions).
pub fn is_resume_extensions_compatible(
    original_base: &[String],
    original_extra: &[String],
    resumed_base: &[String],
    resumed_extra: &[String],
) -> bool {
    if original_base != resumed_base {
        return false;
    }
    let orig_non_media: Vec<&str> = original_extra
        .iter()
        .map(String::as_str)
        .filter(|e| !MEDIA_EXTRA_EXTENSIONS.contains(e))
        .collect();
    let resumed_non_media: Vec<&str> = resumed_extra
        .iter()
        .map(String::as_str)
        .filter(|e| !MEDIA_EXTRA_EXTENSIONS.contains(e))
        .collect();
    if orig_non_media != resumed_non_media {
        return false;
    }
    let orig_media: Vec<&str> = original_extra
        .iter()
        .map(String::as_str)
        .filter(|e| MEDIA_EXTRA_EXTENSIONS.contains(e))
        .collect();
    let resumed_media: Vec<&str> = resumed_extra
        .iter()
        .map(String::as_str)
        .filter(|e| MEDIA_EXTRA_EXTENSIONS.contains(e))
        .collect();
    resumed_media
        .iter()
        .enumerate()
        .all(|(i, ext)| orig_media.contains(ext) && !resumed_media[..i].contains(ext))
}
pub const MAX_DISPLAY_MODES: usize = 64;
pub const DISPLAY_MODE_CONFIRM_SECS: u16 = 15;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayModeOption {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

impl DisplayModeOption {
    pub fn is_valid(&self) -> bool {
        (640..=7680).contains(&self.width)
            && (480..=4320).contains(&self.height)
            && (24..=240).contains(&self.refresh_hz)
    }
}

pub const CLIPBOARD_IMAGE_MAGIC: [u8; 4] = *b"TCI1";
pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_CLIPBOARD_IMAGE_DIM: u32 = 8192;
pub const MAX_CLIPBOARD_IMAGE_PIXELS: u64 = 16_777_216;
pub const CLIPBOARD_IMAGE_CHUNK_BYTES: usize = 128 * 1024;
pub const MAX_CLIPBOARD_TEXT_WIRE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_KEY_CHORD_STEPS: usize = 16;
pub const MAX_ACTIVE_MONITORS: usize = 4;
pub const FILE_CHUNK_SIZE: usize = 128 * 1024;
pub const MAX_FILE_TRANSFER_BYTES: u64 = 10 * 1024 * 1024 * 1024;
pub const MAX_PRE_AUTH_PAYLOAD_BYTES: usize = 64 * 1024;
pub const FRAME_HEADER_LEN: usize = 12;
pub const MAX_FRAME_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
/// Holds the host state with as many rules as `peer-policy.bin` can store (256 KiB).
pub const MAX_IPC_MESSAGE_BYTES: usize = 320 * 1024;
pub const PIPE_NAME: &str = r"\\.\pipe\TailnetDeskSvcV1";

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("invalid frame magic")]
    InvalidMagic,
    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(u16),
    #[error("payload too large: {len} > {max}")]
    PayloadTooLarge { len: usize, max: usize },
    #[error("invalid frame kind: {0}")]
    InvalidFrameKind(u8),
    #[error("truncated frame")]
    TruncatedFrame,
    #[error("serialization error: {0}")]
    Serialization(String),
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameKind {
    Control = 1,
    Video = 2,
    Input = 3,
    Clipboard = 4,
    Heartbeat = 5,
    Error = 6,
    FileData = 7,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub version: u16,
    pub kind: FrameKind,
    pub flags: u8,
    pub payload_len: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Capability {
    DirtyRectBgra,
    DirtyRectZlib,
    H264AnnexB,
    ClipboardText,
    MultiMonitor,
    SendSas,
    UnattendedPin,
    ViewOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AuthMode {
    HostApprovalPopup,
    UnattendedPin,
    SessionResume,
    RememberedDevice,
    TotpOnly,
    OneTimeCode,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UnattendedAuthMode {
    #[default]
    PinOnly,
    TotpOnly,
    PinAndTotp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SecurityLogBucket {
    Access,
    Alert,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecurityLogEntry {
    pub id: u64,
    pub ts_unix: u64,
    pub bucket: SecurityLogBucket,
    pub event: String,
    pub peer_id: String,
    pub peer_name: String,
    pub peer_ip: String,
    pub detail: String,
    pub count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

impl std::fmt::Debug for SecurityLogEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecurityLogEntry")
            .field("id", &self.id)
            .field("ts_unix", &self.ts_unix)
            .field("bucket", &self.bucket)
            .field("count", &self.count)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagEntry {
    pub ts_unix: u64,
    pub source: String,
    pub stage: String,
    pub win32: Option<u32>,
    pub count: u32,
    pub raw_code: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagSummary {
    pub bytes_used: u64,
    pub bytes_cap: u64,
    pub entries: Vec<DiagEntry>,
    pub export_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OneTimeCodeSummary {
    pub id: String,
    pub hint: String,
    pub view_only: bool,
    pub created_at_unix: u64,
    pub expires_at_unix: u64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OneTimeCodeIssued {
    pub summary: OneTimeCodeSummary,
    pub code: String,
}

impl std::fmt::Debug for OneTimeCodeIssued {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OneTimeCodeIssued")
            .field("code", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TotpStatus {
    pub configured: bool,
    pub mode: UnattendedAuthMode,
    pub updated_at_unix: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AuthStatus {
    Accepted,
    PendingApproval,
    Rejected,
    RateLimited,
    PeerNotVerified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DesktopKind {
    Default,
    Winlogon,
    ScreenSaver,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DisplayAvailability {
    Ready,
    WaitingDisplay,
    DesktopHeld,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VddDriverState {
    NotInstalled,
    Ready,
    RestartRequired,
    EnumerationError,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorInfo {
    pub id: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    pub dpi_scale_percent: u16,
    pub is_primary: bool,
    pub is_virtual: bool,
}

impl MonitorInfo {
    /// Physical desktop position of a point normalized to 0..=10000 on both axes.
    pub fn physical_point(&self, norm_x: u16, norm_y: u16) -> Option<(i32, i32)> {
        let axis = |origin: i32, length: u32, norm: u16| {
            if norm > 10_000 {
                return None;
            }
            // Both endpoints are inclusive. Never spill onto the next monitor.
            let offset = (u64::from(length.checked_sub(1)?) * u64::from(norm) + 5_000) / 10_000;
            origin.checked_add_unsigned(u32::try_from(offset).ok()?)
        };
        Some((
            axis(self.origin_x, self.width, norm_x)?,
            axis(self.origin_y, self.height, norm_y)?,
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VideoCodec {
    DirtyRectBgraRaw,
    DirtyRectBgraZlib,
    H264AnnexB,
    HevcAnnexB,
}

impl VideoCodec {
    /// Wire byte code in the v1 34-byte video frame header.
    pub const fn wire_code(self) -> u8 {
        match self {
            Self::DirtyRectBgraRaw => 1,
            Self::DirtyRectBgraZlib => 2,
            Self::H264AnnexB => 3,
            Self::HevcAnnexB => 4,
        }
    }

    /// Parses a wire codec code from the v1 34-byte video frame header.
    pub const fn from_wire_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::DirtyRectBgraRaw),
            2 => Some(Self::DirtyRectBgraZlib),
            3 => Some(Self::H264AnnexB),
            4 => Some(Self::HevcAnnexB),
            _ => None,
        }
    }

    /// Returns `true` for Annex-B compressed video bitstreams (H.264 / HEVC).
    pub const fn is_annex_b(self) -> bool {
        matches!(self, Self::H264AnnexB | Self::HevcAnnexB)
    }
}

/// Viewer-requested video codec preference for negotiated (`EXT_VIDEO_HEVC`)
/// sessions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VideoCodecPreference {
    #[default]
    Auto,
    Hevc,
    H264,
}

/// Structured decoder failure reason reported in [`WireMessage::VideoCodecFeedback`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CodecFailReason {
    Unsupported,
    DecodeError,
    HardwareUnavailable,
    ResourceExhausted,
    Timeout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub data_offset: u32,
    pub data_len: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncodedFrame {
    pub sequence: u64,
    pub monitor_id: u32,
    pub width: u32,
    pub height: u32,
    pub timestamp_ms: u64,
    pub codec: VideoCodec,
    pub is_keyframe: bool,
    pub rects: Vec<DirtyRect>,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MouseButtonKind {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum InputEvent {
    KeyChord {
        #[serde(deserialize_with = "chord::deserialize_steps")]
        steps: Vec<KeyChordStep>,
    },
    Key {
        scancode: u16,
        extended: bool,
        pressed: bool,
        virtual_key: Option<u16>,
    },
    UnicodeChar {
        ch: char,
        pressed: bool,
    },
    MouseMove {
        monitor_id: u32,
        norm_x: f32,
        norm_y: f32,
    },
    MouseButton {
        button: MouseButtonKind,
        pressed: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        suppress_edge_snap: bool,
    },
    MouseWheel {
        delta_x: i16,
        delta_y: i16,
    },
    ReleaseAllKeys,
}

impl InputEvent {
    /// Only a negotiated left-button press can start a snap-suppressed drag.
    pub fn restrict_edge_snap(&mut self, negotiated: bool) {
        if let Self::MouseButton {
            button,
            pressed,
            suppress_edge_snap,
        } = self
        {
            *suppress_edge_snap &= negotiated && *pressed && *button == MouseButtonKind::Left;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QualityProfile {
    SharpText,
    Balanced,
    LowBandwidth,
    Auto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ControlCommand {
    SetActiveMonitors {
        monitor_ids: Vec<u32>,
    },
    SelectMonitor {
        monitor_id: u32,
    },
    SetQuality {
        profile: QualityProfile,
        target_fps: u8,
    },
    SetViewOnly {
        view_only: bool,
    },
    RequestKeyframe,
    RequestClipboard,
    SendSas,
    Disconnect {
        reason: String,
    },
    /// Negotiated (`EXT_VIDEO_HEVC`) post-authentication sessions only.
    SetVideoCodec {
        preference: VideoCodecPreference,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorCode {
    ProtocolMismatch,
    Unauthorized,
    RateLimited,
    PeerRejected,
    CaptureUnavailable,
    DesktopAccessDenied,
    PayloadTooLarge,
    Internal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MonitorChangeCause {
    Applied,
    Rejected,
    Removed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClipboardFileBlock {
    Symlink,
    TooLarge,
    Unavailable,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardFileEntry {
    pub item_id: u32,
    pub file_name: String,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<ClipboardFileBlock>,
}

impl std::fmt::Debug for ClipboardFileEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipboardFileEntry")
            .field("item_id", &self.item_id)
            .field("file_name", &"[REDACTED]")
            .field("size_bytes", &self.size_bytes)
            .field("blocked", &self.blocked)
            .finish()
    }
}

/// Standard host cursor shapes supported by the viewer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RemoteCursorShape {
    #[default]
    Default,
    Text,
    Pointer,
    EwResize,
    NsResize,
    NwseResize,
    NeswResize,
    Move,
    Wait,
    Progress,
    NotAllowed,
    Crosshair,
    Help,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// What the host does with a file it received in this session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum FileHandOff {
    CopyPath,
    /// Normalized to 0..=10000 on both axes, like a pointer ping.
    Drop {
        monitor_id: u32,
        norm_x: u16,
        norm_y: u16,
    },
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum WireMessage {
    Hello {
        protocol_version: u16,
        client_name: String,
        peer_id: String,
        capabilities: Vec<Capability>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        extensions: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        extra_extensions: Vec<String>,
    },
    HelloAck {
        protocol_version: u16,
        host_name: String,
        host_fingerprint_sha256: String,
        auth_modes: Vec<AuthMode>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        totp_required_with_pin: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        one_time_code_active: bool,
        monitors: Vec<MonitorInfo>,
        active_desktop: DesktopKind,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        extensions: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        extra_extensions: Vec<String>,
    },
    AuthRequest {
        mode: AuthMode,
        pin_or_token: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        otp_code: Option<String>,
        requester_label: String,
    },
    AuthResponse {
        status: AuthStatus,
        session_id: Option<String>,
        retry_after_secs: Option<u32>,
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_token: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remember_until_unix: Option<u64>,
    },
    /// Post-authentication only. Host window handles never cross the wire.
    WindowMove {
        request: WindowMoveRequest,
    },
    WindowMoveResult {
        result: WindowMoveResult,
    },
    /// Post-authentication only. The viewer retains the random secret locally.
    RememberDevice {
        digest: [u8; 32],
    },
    RememberDeviceResult {
        expires_at_unix: Option<u64>,
    },
    SessionControl(ControlCommand),
    /// Post-authentication visual hint in 1/10,000 of the monitor dimensions.
    /// This control message must never inject input on the host.
    PointerPing {
        monitor_id: u32,
        norm_x: u16,
        norm_y: u16,
    },
    /// Post-authentication only, negotiated (`EXT_VIDEO_HEVC`) sessions only.
    VideoCodecFeedback {
        monitor_id: u32,
        failed_codec: VideoCodec,
        reason: CodecFailReason,
        last_good_seq: u64,
    },
    DesktopStateChanged {
        epoch: u64,
        desktop: DesktopKind,
        controllable: bool,
        #[serde(default)]
        uipi_blocked: bool,
    },
    StateBarrier {
        epoch: u64,
    },
    AckState {
        epoch: u64,
    },
    MonitorLayoutChanged {
        epoch: u64,
        monitors: Vec<MonitorInfo>,
        active_ids: Vec<u32>,
        availability: DisplayAvailability,
        #[serde(default)]
        managed_ids: Vec<u32>,
        #[serde(default)]
        can_add_virtual: bool,
        #[serde(default)]
        can_remove_virtual: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        vdd_unavailable_reason: Option<String>,
    },
    ListDisplayModes {
        request_id: String,
        monitor_id: u32,
    },
    DisplayModes {
        request_id: String,
        monitor_id: u32,
        current: Option<DisplayModeOption>,
        original: Option<DisplayModeOption>,
        modes: Vec<DisplayModeOption>,
        ok: bool,
        code: Option<String>,
    },
    SetDisplayMode {
        request_id: String,
        monitor_id: u32,
        width: u32,
        height: u32,
        refresh_hz: u32,
    },
    ConfirmDisplayMode {
        request_id: String,
        monitor_id: u32,
    },
    RevertDisplayMode {
        request_id: String,
        monitor_id: u32,
        restore_original: bool,
    },
    DisplayModeResult {
        request_id: String,
        monitor_id: u32,
        ok: bool,
        pending_confirm: bool,
        confirm_secs: u16,
        reverted: bool,
        has_original: bool,
        current: Option<DisplayModeOption>,
        code: Option<String>,
    },
    SetHostCurtain {
        request_id: String,
        enabled: bool,
    },
    HostCurtainState {
        #[serde(default)]
        request_id: Option<String>,
        active: bool,
        allowed: bool,
        reason: Option<String>,
    },
    HostPrivacyState {
        paused: bool,
        epoch: u64,
    },
    /// Post-authentication only, negotiated (`EXT_HOST_CURSOR_STATE`) sessions only.
    /// Reports whether the host OS/DWM currently bakes the pointer directly into
    /// `monitor_id`'s captured video frames so the viewer can suppress its duplicate
    /// local cursor. Older hosts omit the optional local cursor shape.
    HostCursorState {
        monitor_id: u32,
        baked_in_video: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shape: Option<RemoteCursorShape>,
    },
    AddVirtualMonitor {
        request_id: String,
        expected_epoch: u64,
        width: u32,
        height: u32,
        refresh_hz: u32,
    },
    RemoveVirtualMonitor {
        request_id: String,
        expected_epoch: u64,
        monitor_id: u32,
    },
    VirtualDisplayResult {
        request_id: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        monitor_id: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
    },
    ActiveMonitors {
        monitor_ids: Vec<u32>,
        cause: MonitorChangeCause,
        code: Option<ErrorCode>,
    },
    ClipboardFiles {
        batch_id: String,
        files: Vec<ClipboardFileEntry>,
    },
    FilePullRequest {
        transfer_id: String,
        batch_id: String,
        item_id: u32,
    },
    HostFilePick {
        transfer_id: String,
        token: String,
    },
    FileOffer {
        transfer_id: String,
        file_name: String,
        size_bytes: u64,
        sha256_hex: String,
        token: String,
        #[serde(default, skip_serializing_if = "is_false")]
        copy_path_to_clipboard: bool,
    },
    FileAccept {
        transfer_id: String,
        accepted: bool,
        reason: Option<String>,
        saved_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diag: Option<String>,
    },
    FileComplete {
        transfer_id: String,
        ok: bool,
        saved_path_label: Option<String>,
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diag: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        path_copied: bool,
    },
    RevealReceivedFile {
        transfer_id: String,
    },
    RevealReceivedFileResult {
        transfer_id: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    HandOffReceivedFile {
        transfer_id: String,
        action: FileHandOff,
    },
    HandOffReceivedFileResult {
        transfer_id: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    FileCancel {
        transfer_id: String,
        reason: String,
    },
    FileStreamAttach {
        session_id: String,
        transfer_id: String,
        token: String,
    },
    Input(InputEvent),
    ClipboardText {
        text: String,
        sequence: u64,
    },
    Ping {
        timestamp_ms: u64,
    },
    Pong {
        timestamp_ms: u64,
    },
    Error {
        code: ErrorCode,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceApprovalItem {
    pub request_id: String,
    pub peer_id: String,
    pub peer_name: String,
    pub peer_ip: String,
    pub requested_at_unix: u64,
    /// Local IPC only. The worker and launcher share the Windows uptime clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_tick: Option<u32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_remember: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub view_only: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PeerInboundPolicy {
    #[default]
    Default,
    /// Exempt from a strict [`DefaultInboundPolicy`]. The normal sign-in checks still apply.
    Trusted,
    AlwaysApprove,
    Blocked,
}

impl PeerInboundPolicy {
    /// Total order from loosest to strictest. A higher rank is at least as strict
    /// under every [`DefaultInboundPolicy`].
    pub const fn strictness(self) -> u8 {
        match self {
            Self::Trusted => 0,
            Self::Default => 1,
            Self::AlwaysApprove => 2,
            Self::Blocked => 3,
        }
    }
}

/// Host-wide policy for peers without a stricter or looser rule of their own.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DefaultInboundPolicy {
    /// Every tailnet peer can use the normal approval, PIN and 24-hour access flow.
    #[default]
    AllowAll,
    /// Interactive approval every time, except for `Trusted` peers.
    AlwaysApprove,
    /// Only `Trusted` peers can connect. Others are refused without a prompt.
    AllowlistOnly,
}

impl DefaultInboundPolicy {
    /// Total order from loosest to strictest, whatever rule a peer has.
    pub const fn strictness(self) -> u8 {
        match self {
            Self::AllowAll => 0,
            Self::AlwaysApprove => 1,
            Self::AllowlistOnly => 2,
        }
    }
}

/// What a host enforces for one peer once both policies are combined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EffectiveInboundPolicy {
    Normal,
    AlwaysApprove,
    Blocked,
}

/// The only place the host-wide default and a peer's own rule are combined.
/// Under `AllowlistOnly`, anything but an explicit `Trusted` rule is blocked.
pub const fn effective_inbound_policy(
    default: DefaultInboundPolicy,
    peer: PeerInboundPolicy,
) -> EffectiveInboundPolicy {
    use DefaultInboundPolicy as Host;
    use EffectiveInboundPolicy as Effective;
    use PeerInboundPolicy as Peer;
    match (default, peer) {
        (_, Peer::Blocked) => Effective::Blocked,
        (_, Peer::Trusted) => Effective::Normal,
        (Host::AllowlistOnly, Peer::Default | Peer::AlwaysApprove) => Effective::Blocked,
        (Host::AlwaysApprove, Peer::Default | Peer::AlwaysApprove)
        | (Host::AllowAll, Peer::AlwaysApprove) => Effective::AlwaysApprove,
        (Host::AllowAll, Peer::Default) => Effective::Normal,
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerInboundRule {
    /// An older service may omit the scope. An empty value does not identify a tailnet.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub network: String,
    pub peer_id: String,
    pub peer_name: String,
    pub peer_ip: String,
    pub policy: PeerInboundPolicy,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub view_only_only: bool,
    pub updated_at_unix: u64,
}

impl std::fmt::Debug for PeerInboundRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerInboundRule")
            .field("policy", &self.policy)
            .field("view_only_only", &self.view_only_only)
            .field("updated_at_unix", &self.updated_at_unix)
            .finish_non_exhaustive()
    }
}

fn label_byte(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'
}

/// A canonical MagicDNS suffix, without a trailing root dot.
pub fn valid_tag_dns_suffix(suffix: &str) -> bool {
    (1..=253).contains(&suffix.len())
        && suffix.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.bytes().all(label_byte)
        })
}

/// Only Tailscale status input is case-folded. Stored settings and comparisons
/// always use the complete canonical name, including its `tag:` prefix.
pub fn valid_peer_tag(tag: &str) -> bool {
    let Some(name) = tag.strip_prefix("tag:") else {
        return false;
    };
    (1..=63).contains(&name.len())
        && name.as_bytes()[0].is_ascii_lowercase()
        && name.bytes().all(label_byte)
}

/// An additional local gate, never a grant of access. A display name alone
/// does not identify a tailnet. Setting `disabled` pauses enforcement while
/// preserving saved tags; clearing every field removes the policy entirely.
/// The two lists retain each registered tag's mode even while inactive.
/// Active blocks always win, including for peers with an active allowed tag.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerTagPolicy {
    pub network: String,
    pub dns_suffix: String,
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inactive_tags: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
}

impl PeerTagPolicy {
    /// Whether any tailnet scope or tag rule is stored, even while paused (`disabled`).
    pub fn has_entries(&self) -> bool {
        !self.network.is_empty()
            || !self.dns_suffix.is_empty()
            || !self.tags.is_empty()
            || !self.blocked_tags.is_empty()
            || !self.inactive_tags.is_empty()
    }

    // For a valid registry, each inactive tag accounts for exactly one rule.
    fn has_active_rules(&self) -> bool {
        !self.disabled && self.inactive_tags.len() < self.tags.len() + self.blocked_tags.len()
    }

    /// Invalid settings must not bypass checks, even if they appear paused.
    pub fn is_restricted(&self) -> bool {
        self.has_active_rules() || !self.is_valid()
    }

    pub fn is_valid(&self) -> bool {
        if !self.has_entries() {
            return !self.disabled;
        }
        let total = self.tags.len().saturating_add(self.blocked_tags.len());
        (1..=256).contains(&self.network.len())
            && self.network.trim() == self.network
            && !self.network.chars().any(char::is_control)
            && valid_tag_dns_suffix(&self.dns_suffix)
            && (1..=32).contains(&total)
            && self.inactive_tags.len() <= total
            && self
                .tags
                .iter()
                .enumerate()
                .all(|(i, tag)| valid_peer_tag(tag) && !self.tags[..i].contains(tag))
            && self.blocked_tags.iter().enumerate().all(|(i, tag)| {
                valid_peer_tag(tag)
                    && !self.blocked_tags[..i].contains(tag)
                    && !self.tags.contains(tag)
            })
            && self.inactive_tags.iter().enumerate().all(|(i, tag)| {
                !self.inactive_tags[..i].contains(tag)
                    && (self.tags.contains(tag) || self.blocked_tags.contains(tag))
            })
    }

    /// Compare the entire saved registry, not just its effect on access.
    pub fn same_rules(&self, other: &Self) -> bool {
        let same_set =
            |a: &[String], b: &[String]| a.len() == b.len() && a.iter().all(|tag| b.contains(tag));
        self.disabled == other.disabled
            && self.network == other.network
            && self.dns_suffix == other.dns_suffix
            && same_set(&self.tags, &other.tags)
            && same_set(&self.blocked_tags, &other.blocked_tags)
            && same_set(&self.inactive_tags, &other.inactive_tags)
    }

    fn active<'a>(&'a self, registered: &'a [String]) -> impl Iterator<Item = &'a String> {
        registered
            .iter()
            .filter(move |tag| !self.inactive_tags.contains(tag))
    }

    pub fn permits(&self, network: &str, dns_suffix: &str, tags: &[String]) -> bool {
        if !self.is_valid() {
            return false;
        }
        if !self.has_active_rules() {
            return true;
        }
        if self.network != network
            || !self.dns_suffix.eq_ignore_ascii_case(dns_suffix)
            || self
                .active(&self.blocked_tags)
                .any(|tag| tags.contains(tag))
        {
            return false;
        }
        let mut allows = self.active(&self.tags).peekable();
        allows.peek().is_none() || allows.any(|tag| tags.contains(tag))
    }

    /// Only effective rules affect access. Adding an alternative to an active
    /// allowlist, dropping the last allow, or losing any active block can admit
    /// new peers. Adding the first allow to a block-only policy narrows it.
    pub fn loosens(&self, prior: &Self) -> bool {
        if !self.is_valid() || !prior.is_valid() {
            return true;
        }
        if !prior.has_active_rules() {
            return false;
        }
        if !self.has_active_rules()
            || self.network != prior.network
            || self.dns_suffix != prior.dns_suffix
        {
            return true;
        }
        let mut allows = self.active(&self.tags).peekable();
        let allow_loosened = prior.active(&prior.tags).next().is_some()
            && (allows.peek().is_none()
                || allows
                    .any(|tag| !prior.tags.contains(tag) || prior.inactive_tags.contains(tag)));
        let deny_loosened = prior
            .active(&prior.blocked_tags)
            .any(|tag| !self.blocked_tags.contains(tag) || self.inactive_tags.contains(tag));
        allow_loosened || deny_loosened
    }
}

impl std::fmt::Debug for PeerTagPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerTagPolicy")
            .field("restricted", &self.is_restricted())
            .field("disabled", &self.disabled)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceAccess {
    pub enabled: bool,
    pub devices: Vec<RememberedDevice>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peer_rules: Vec<PeerInboundRule>,
    #[serde(default)]
    pub default_inbound_policy: DefaultInboundPolicy,
    /// Distinguish a deliberately disabled policy from a service too old to enforce it.
    #[serde(default)]
    pub peer_tag_policy_supported: bool,
    #[serde(default)]
    pub peer_tag_policy: PeerTagPolicy,
}

impl std::fmt::Debug for DeviceAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceAccess")
            .field("enabled", &self.enabled)
            .field("device_count", &self.devices.len())
            .field("peer_rule_count", &self.peer_rules.len())
            .field("default_inbound_policy", &self.default_inbound_policy)
            .field("peer_tag_policy_supported", &self.peer_tag_policy_supported)
            .field("peer_tag_policy", &self.peer_tag_policy)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RememberedDevice {
    pub id: String,
    pub peer_name: String,
    pub peer_ip: String,
    pub expires_at_unix: u64,
    pub view_only: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ApprovalDecision {
    #[default]
    Denied,
    Once,
    AllowRemember,
}

impl ApprovalDecision {
    pub fn new(allow: bool, remember: bool) -> Self {
        match (allow, remember) {
            (false, _) => Self::Denied,
            (true, false) => Self::Once,
            (true, true) => Self::AllowRemember,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceHostSession {
    pub session_id: String,
    pub peer_id: String,
    pub peer_name: String,
    pub peer_ip: String,
    pub state: String,
    pub view_only: bool,
    pub active_desktop: DesktopKind,
    pub uac_control_active: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub privacy_paused: bool,
    /// The number of its latest pause, also while it is not paused. See
    /// `SetHostPrivacyPaused::pause`. An older service does not count them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub host_curtain_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_auth_mode: Option<AuthMode>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub otp_verified: bool,
}

fn default_true() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceHostOptions {
    pub share_clipboard_to_viewer: bool,
    pub auto_create_vdd_on_headless: bool,
    pub allow_remote_vdd_control: bool,
    pub cleanup_temp_vdd_on_disconnect: bool,
    /// On where an older version did not write it: there it was always allowed. Code that
    /// builds options on its own starts with `Default`, where every access is off. A new
    /// installation takes `default_host_options` of the service.
    #[serde(default = "default_true")]
    pub allow_uac_control: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_host_curtain: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_hevc: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_lock_on_disconnect: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_disarm_at_unix: Option<u64>,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub allow_ghost_pointer: bool,
}

impl Default for ServiceHostOptions {
    fn default() -> Self {
        Self {
            share_clipboard_to_viewer: false,
            auto_create_vdd_on_headless: false,
            allow_remote_vdd_control: false,
            cleanup_temp_vdd_on_disconnect: false,
            allow_uac_control: false,
            allow_host_curtain: false,
            allow_hevc: false,
            auto_lock_on_disconnect: false,
            host_disarm_at_unix: None,
            allow_ghost_pointer: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TailscaleUnattendedState {
    Enabled,
    EnabledByPolicy,
    Disabled,
    BlockedByPolicy,
    #[default]
    Unavailable,
}

impl TailscaleUnattendedState {
    pub fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled | Self::EnabledByPolicy)
    }

    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HostSettingsScope {
    #[default]
    User,
    Admin,
}

impl HostSettingsScope {
    pub fn is_user(&self) -> bool {
        matches!(self, Self::User)
    }

    pub fn is_admin(self) -> bool {
        matches!(self, Self::Admin)
    }
}

/// Why hosting is on but nobody can connect. Only the kind of reason: no path, account or
/// error text of Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HostNotReceiving {
    /// Tailscale does not answer or is not signed in.
    Tailscale,
    /// The certificate or key of this host cannot be used.
    Identity,
    /// The port cannot be opened.
    Port,
    /// The worker process cannot be started.
    Worker,
    /// A reason that only a newer service knows.
    #[serde(other)]
    Other,
}

/// Informational upgrade prompts. No identities or credentials cross the pipe.
#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostRecovery {
    pub enable_host: bool,
    pub reset_pin: bool,
    pub reauthorize_devices: bool,
}

impl HostRecovery {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum ServiceIpcRequest {
    GetStatus,
    QueryDesktop,
    SendSas {
        session_id: Option<u32>,
    },
    ConfigureFirewall {
        port: u16,
        interface_ip: String,
        enable: bool,
    },
    GetHostSnapshot,
    SetHostEnabled {
        enabled: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        initial_options: Option<ServiceHostOptions>,
        /// The `state` of the snapshot that was on show when the user turned it on. Hosting
        /// starts only if that is still so.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<u64>,
    },
    SetUnattendedPin {
        enabled: bool,
        pin: Option<String>,
    },
    RespondApproval {
        request_id: String,
        allow: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        remember: bool,
    },
    SetRememberPolicy {
        enabled: bool,
    },
    RevokeRememberedDevice {
        id: String,
    },
    SetPeerInboundPolicy {
        network: String,
        peer_id: String,
        peer_name: String,
        peer_ip: String,
        policy: PeerInboundPolicy,
    },
    SetDefaultInboundPolicy {
        policy: DefaultInboundPolicy,
    },
    SetPeerTagPolicy {
        policy: PeerTagPolicy,
    },
    /// `session_id`: the session that the user saw. Without one the service takes the one that
    /// it told of last.
    DisconnectHostSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    /// `session_id` as above. A pause is for whoever is connected.
    SetHostPrivacyPaused {
        paused: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        /// Resumes only while this pause is still on. The host worker counts them, and its
        /// shortcut asks this way. Without it the session alone decides.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pause: Option<u64>,
    },
    #[serde(serialize_with = "serialize_host_options")]
    SetHostOptions {
        #[serde(alias = "checkedOptions")]
        options: ServiceHostOptions,
        /// With it only the options that differ from it are changed.
        #[serde(default)]
        was: Option<ServiceHostOptions>,
        /// When set, require an Admin host and one switch changed from exactly this snapshot.
        #[serde(default)]
        state: Option<u64>,
    },
    SetAllowHevc {
        enabled: bool,
    },
    SetAllowHostCurtain {
        enabled: bool,
    },
    /// `state` as in `SetHostEnabled`: this turns hosting on as well.
    SetPreLoginAccess {
        enabled: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<u64>,
    },
    RefreshPreLoginStatus,
    SetAutoLockOnDisconnect {
        enabled: bool,
    },
    SetHostDisarmAt {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disarm_at_unix: Option<u64>,
    },
    SetAllowGhostPointer {
        enabled: bool,
    },
    SetPeerViewOnly {
        network: String,
        peer_id: String,
        peer_name: String,
        peer_ip: String,
        view_only_only: bool,
    },
    GetSecurityLog,
    ClearSecurityLog {
        actor_label: String,
    },
    GetDiagSummary,
    GetTotpStatus,
    StartTotpSetup {
        host_label: String,
    },
    ConfirmTotpSetup {
        secret_base32: String,
        code: String,
        mode: UnattendedAuthMode,
    },
    SetUnattendedAuthMode {
        mode: UnattendedAuthMode,
    },
    DisableTotp,
    IssueOneTimeCode {
        ttl_secs: u64,
        view_only: bool,
    },
    ListOneTimeCodes,
    RevokeOneTimeCode {
        id: String,
    },
    GetSettingsAccess,
    GetSettingsProtection,
    SetSettingsProtection {
        expected_revision: u64,
        remote: RemoteSettingsAccess,
        local: LocalSettingsAuth,
    },
    UnlockSettings {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pin: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        otp: Option<String>,
        /// Only while this pause lasts, see `ServiceHostSession::pause`. `None` if the page
        /// showed no pause, or is older and does not say.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pause: Option<u64>,
    },
    LockSettings,
    RecoverSettingsProtection {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        clear_credentials: bool,
    },
}

/// A short-lived notification for the local recipient, not a capability to open a file.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceReceiveNotice {
    pub id: String,
    pub saved_name: String,
    pub size_bytes: u64,
    /// Local Windows uptime, as for ServiceApprovalItem. A retry never renews it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_tick: Option<u32>,
}

impl ServiceReceiveNotice {
    pub const MAX_RECENT: usize = 16;
    pub const LIFETIME_MS: u32 = 5 * 60 * 1000;
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
// Only one at a time is in memory, and nearly every one is a snapshot.
#[allow(clippy::large_enum_variant)]
pub enum ServiceIpcResponse {
    Status {
        running_as_system: bool,
        active_session_id: u32,
        active_desktop: DesktopKind,
        sas_policy_enabled: bool,
        version: String,
        #[serde(default)]
        allow_uac_control: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        build_sha: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        settings_protection_supported: bool,
    },
    HostSnapshot {
        enabled: bool,
        bind_ip: Option<String>,
        port: u16,
        unattended_pin_configured: bool,
        host_fingerprint_sha256: Option<String>,
        allow_uac_control: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        allow_host_curtain: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        allow_hevc: bool,
        active_session: Option<ServiceHostSession>,
        pending_approvals: Vec<ServiceApprovalItem>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        recent_receives: Vec<ServiceReceiveNotice>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_access: Option<Box<DeviceAccess>>,
        #[serde(default, skip_serializing_if = "HostRecovery::is_empty")]
        recovery: HostRecovery,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pre_login_access_enabled: bool,
        #[serde(default, skip_serializing_if = "HostSettingsScope::is_user")]
        settings_scope: HostSettingsScope,
        #[serde(
            default,
            skip_serializing_if = "TailscaleUnattendedState::is_unavailable"
        )]
        tailscale_unattended: TailscaleUnattendedState,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        auto_lock_on_disconnect: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_disarm_at_unix: Option<u64>,
        #[serde(default = "default_true", skip_serializing_if = "is_true")]
        allow_ghost_pointer: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        totp_status: Option<TotpStatus>,
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        one_time_code_count: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        settings_access: Option<Box<SettingsAccessSnapshot>>,
        /// All options that hosting has, or would start with now. Older services tell only the
        /// ones above.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        options: Option<Box<ServiceHostOptions>>,
        /// Stands for the settings and the hosting that this snapshot shows. It is another one
        /// after every change of them. Older services do not have it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<u64>,
        /// This service checks the snapshot again when changing an administrator's option.
        #[serde(default, skip_serializing_if = "is_false")]
        checked_host_options: bool,
        /// Only while hosting is on and no connection can be received. `None` also if that is
        /// not known: the worker did not answer, or the service is an older one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        not_receiving: Option<HostNotReceiving>,
    },
    DesktopState {
        active_session_id: u32,
        desktop: DesktopKind,
    },
    SecurityLog {
        entries: Vec<SecurityLogEntry>,
    },
    DiagSummaryResponse {
        summary: DiagSummary,
    },
    TotpStatusResponse {
        status: TotpStatus,
    },
    TotpSetupChallenge {
        secret_base32: String,
        otpauth_uri: String,
        qr_svg: String,
    },
    OneTimeCodeIssuedResponse {
        issued: OneTimeCodeIssued,
    },
    OneTimeCodes {
        codes: Vec<OneTimeCodeSummary>,
    },
    SettingsAccessResponse {
        access: SettingsAccessSnapshot,
    },
    SettingsProtectionResponse {
        policy: SettingsProtectionPolicy,
        access: SettingsAccessSnapshot,
    },
    Ack {
        ok: bool,
        detail: String,
    },
    Error {
        code: ErrorCode,
        message: String,
    },
}

impl std::fmt::Debug for ServiceHostSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceHostSession")
            .field("session_id", &"[REDACTED]")
            .field("active_desktop", &self.active_desktop)
            .field("view_only", &self.view_only)
            .finish_non_exhaustive()
    }
}

// A previous service can ignore unknown fields. Omit its required "options" key for
// conditional writes so even a service replaced between the two pipe calls fails closed.
fn serialize_host_options<S: serde::Serializer>(
    options: &ServiceHostOptions,
    was: &Option<ServiceHostOptions>,
    state: &Option<u64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;
    let mut map = serializer.serialize_map(None)?;
    if let Some(state) = state {
        map.serialize_entry("checkedOptions", options)?;
        map.serialize_entry("state", state)?;
    } else {
        map.serialize_entry("options", options)?;
    }
    if let Some(was) = was {
        map.serialize_entry("was", was)?;
    }
    map.end()
}

impl std::fmt::Debug for ServiceIpcRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::GetStatus => f.write_str("GetStatus"),
            Self::QueryDesktop => f.write_str("QueryDesktop"),
            Self::SendSas { .. } => f
                .debug_struct("SendSas")
                .field("session_id", &"[REDACTED]")
                .finish(),
            Self::ConfigureFirewall { .. } => f.write_str("ConfigureFirewall(..)"),
            Self::GetHostSnapshot => f.write_str("GetHostSnapshot"),
            Self::SetHostEnabled { enabled, .. } => {
                f.debug_tuple("SetHostEnabled").field(enabled).finish()
            }
            Self::SetUnattendedPin { enabled, .. } => f
                .debug_struct("SetUnattendedPin")
                .field("enabled", enabled)
                .field("pin", &"[REDACTED]")
                .finish(),
            Self::SetRememberPolicy { .. } => f.write_str("SetRememberPolicy(..)"),
            Self::RevokeRememberedDevice { .. } => f.write_str("RevokeRememberedDevice(..)"),
            Self::SetPeerInboundPolicy { policy, .. } => f
                .debug_struct("SetPeerInboundPolicy")
                .field("policy", policy)
                .finish_non_exhaustive(),
            Self::SetDefaultInboundPolicy { policy } => f
                .debug_struct("SetDefaultInboundPolicy")
                .field("policy", policy)
                .finish(),
            Self::SetPeerTagPolicy { .. } => f.write_str("SetPeerTagPolicy(..)"),
            Self::RespondApproval { .. } => f.write_str("RespondApproval(..)"),
            Self::DisconnectHostSession { .. } => f.write_str("DisconnectHostSession(..)"),
            Self::SetHostPrivacyPaused { .. } => f.write_str("SetHostPrivacyPaused(..)"),
            Self::SetHostOptions { .. } => f.write_str("SetHostOptions(..)"),
            Self::SetAllowHevc { enabled } => f.debug_tuple("SetAllowHevc").field(enabled).finish(),
            Self::SetAllowHostCurtain { enabled } => {
                f.debug_tuple("SetAllowHostCurtain").field(enabled).finish()
            }
            Self::SetPreLoginAccess { enabled, .. } => {
                f.debug_tuple("SetPreLoginAccess").field(enabled).finish()
            }
            Self::RefreshPreLoginStatus => f.write_str("RefreshPreLoginStatus"),
            Self::SetAutoLockOnDisconnect { enabled } => f
                .debug_tuple("SetAutoLockOnDisconnect")
                .field(enabled)
                .finish(),
            Self::SetHostDisarmAt { disarm_at_unix } => f
                .debug_struct("SetHostDisarmAt")
                .field("disarm_at_unix", disarm_at_unix)
                .finish(),
            Self::SetAllowGhostPointer { enabled } => f
                .debug_tuple("SetAllowGhostPointer")
                .field(enabled)
                .finish(),
            Self::SetPeerViewOnly { view_only_only, .. } => f
                .debug_struct("SetPeerViewOnly")
                .field("view_only_only", view_only_only)
                .finish_non_exhaustive(),
            Self::GetSecurityLog => f.write_str("GetSecurityLog"),
            Self::ClearSecurityLog { .. } => f.write_str("ClearSecurityLog(..)"),
            Self::GetDiagSummary => f.write_str("GetDiagSummary"),
            Self::GetTotpStatus => f.write_str("GetTotpStatus"),
            Self::StartTotpSetup { .. } => f.write_str("StartTotpSetup(..)"),
            Self::ConfirmTotpSetup { mode, .. } => f
                .debug_struct("ConfirmTotpSetup")
                .field("secret_base32", &"[REDACTED]")
                .field("code", &"[REDACTED]")
                .field("mode", mode)
                .finish(),
            Self::SetUnattendedAuthMode { mode } => {
                f.debug_tuple("SetUnattendedAuthMode").field(mode).finish()
            }
            Self::DisableTotp => f.write_str("DisableTotp"),
            Self::IssueOneTimeCode {
                ttl_secs,
                view_only,
            } => f
                .debug_struct("IssueOneTimeCode")
                .field("ttl_secs", ttl_secs)
                .field("view_only", view_only)
                .finish(),
            Self::ListOneTimeCodes => f.write_str("ListOneTimeCodes"),
            Self::RevokeOneTimeCode { .. } => f.write_str("RevokeOneTimeCode(..)"),
            Self::GetSettingsAccess => f.write_str("GetSettingsAccess"),
            Self::GetSettingsProtection => f.write_str("GetSettingsProtection"),
            Self::SetSettingsProtection {
                expected_revision,
                remote,
                local,
            } => f
                .debug_struct("SetSettingsProtection")
                .field("expected_revision", expected_revision)
                .field("remote", remote)
                .field("local", local)
                .finish(),
            Self::UnlockSettings { pause, .. } => f
                .debug_struct("UnlockSettings")
                .field("pin", &"[REDACTED]")
                .field("otp", &"[REDACTED]")
                .field("pause", pause)
                .finish(),
            Self::LockSettings => f.write_str("LockSettings"),
            Self::RecoverSettingsProtection { clear_credentials } => f
                .debug_struct("RecoverSettingsProtection")
                .field("clear_credentials", clear_credentials)
                .finish(),
        }
    }
}

impl std::fmt::Debug for ServiceIpcResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status { .. } => f
                .debug_struct("Status")
                .field("active_session_id", &"[REDACTED]")
                .finish_non_exhaustive(),
            Self::DesktopState { .. } => f
                .debug_struct("DesktopState")
                .field("active_session_id", &"[REDACTED]")
                .finish_non_exhaustive(),
            Self::HostSnapshot {
                enabled,
                active_session,
                pending_approvals,
                ..
            } => f
                .debug_struct("HostSnapshot")
                .field("enabled", enabled)
                .field("active_session", active_session)
                .field("pending_count", &pending_approvals.len())
                .finish_non_exhaustive(),
            Self::SecurityLog { entries } => f
                .debug_struct("SecurityLog")
                .field("count", &entries.len())
                .finish(),
            Self::DiagSummaryResponse { summary } => f
                .debug_struct("DiagSummaryResponse")
                .field("entries", &summary.entries.len())
                .finish(),
            Self::TotpStatusResponse { status } => {
                f.debug_tuple("TotpStatusResponse").field(status).finish()
            }
            Self::TotpSetupChallenge { .. } => f.write_str("TotpSetupChallenge([REDACTED])"),
            Self::OneTimeCodeIssuedResponse { issued } => f
                .debug_tuple("OneTimeCodeIssuedResponse")
                .field(issued)
                .finish(),
            Self::OneTimeCodes { codes } => f
                .debug_struct("OneTimeCodes")
                .field("count", &codes.len())
                .finish(),
            Self::SettingsAccessResponse { access } => f
                .debug_tuple("SettingsAccessResponse")
                .field(&access.gate)
                .finish(),
            Self::SettingsProtectionResponse { policy, access } => f
                .debug_struct("SettingsProtectionResponse")
                .field("revision", &policy.revision)
                .field("gate", &access.gate)
                .finish(),
            Self::Ack { ok, .. } => f.debug_tuple("Ack").field(ok).finish(),
            Self::Error { code, .. } => f.debug_tuple("Error").field(code).finish(),
        }
    }
}

impl std::fmt::Debug for WireMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const REDACTED: &str = "[REDACTED]";
        match self {
            Self::Hello {
                protocol_version, ..
            } => f
                .debug_struct("Hello")
                .field("protocol_version", protocol_version)
                .finish_non_exhaustive(),
            Self::HelloAck {
                protocol_version, ..
            } => f
                .debug_struct("HelloAck")
                .field("protocol_version", protocol_version)
                .finish_non_exhaustive(),
            Self::AuthRequest { mode, .. } => f
                .debug_struct("AuthRequest")
                .field("mode", mode)
                .field("pin_or_token", &REDACTED)
                .field("otp_code", &REDACTED)
                .finish_non_exhaustive(),
            Self::WindowMove { request } => request.fmt(f),
            Self::WindowMoveResult { result } => result.fmt(f),
            Self::RememberDevice { .. } => f.write_str("RememberDevice([REDACTED])"),
            Self::RememberDeviceResult { .. } => f.write_str("RememberDeviceResult(..)"),
            Self::AuthResponse { status, .. } => f
                .debug_struct("AuthResponse")
                .field("status", status)
                .field("session_id", &REDACTED)
                .field("resume_token", &REDACTED)
                .finish_non_exhaustive(),
            Self::ClipboardText { sequence, .. } => f
                .debug_struct("ClipboardText")
                .field("text", &REDACTED)
                .field("sequence", sequence)
                .finish(),
            Self::Input(_) => f.debug_tuple("Input").field(&REDACTED).finish(),
            Self::SessionControl(_) => f.write_str("SessionControl(..)"),
            Self::PointerPing { .. } => f.write_str("PointerPing(..)"),
            Self::VideoCodecFeedback {
                monitor_id,
                failed_codec,
                reason,
                last_good_seq,
            } => f
                .debug_struct("VideoCodecFeedback")
                .field("monitor_id", monitor_id)
                .field("failed_codec", failed_codec)
                .field("reason", reason)
                .field("last_good_seq", last_good_seq)
                .finish(),
            Self::DesktopStateChanged { epoch, .. } => {
                f.debug_tuple("DesktopStateChanged").field(epoch).finish()
            }
            Self::StateBarrier { epoch } => f.debug_tuple("StateBarrier").field(epoch).finish(),
            Self::AckState { epoch } => f.debug_tuple("AckState").field(epoch).finish(),
            Self::MonitorLayoutChanged { epoch, .. } => {
                f.debug_tuple("MonitorLayoutChanged").field(epoch).finish()
            }
            Self::AddVirtualMonitor { .. } => f.write_str("AddVirtualMonitor(..)"),
            Self::ListDisplayModes { .. } => f.write_str("ListDisplayModes([REDACTED])"),
            Self::DisplayModes { .. } => f.write_str("DisplayModes([REDACTED])"),
            Self::SetDisplayMode { .. } => f.write_str("SetDisplayMode([REDACTED])"),
            Self::ConfirmDisplayMode { .. } => f.write_str("ConfirmDisplayMode([REDACTED])"),
            Self::RevertDisplayMode { .. } => f.write_str("RevertDisplayMode([REDACTED])"),
            Self::DisplayModeResult { .. } => f.write_str("DisplayModeResult([REDACTED])"),
            Self::SetHostCurtain { .. } => f.write_str("SetHostCurtain([REDACTED])"),
            Self::HostCurtainState { .. } => f.write_str("HostCurtainState([REDACTED])"),
            Self::HostPrivacyState { .. } => f.write_str("HostPrivacyState([REDACTED])"),
            Self::HostCursorState {
                monitor_id,
                baked_in_video,
                shape,
            } => f
                .debug_struct("HostCursorState")
                .field("monitor_id", monitor_id)
                .field("baked_in_video", baked_in_video)
                .field("shape", shape)
                .finish(),
            Self::RemoveVirtualMonitor { .. } => f.write_str("RemoveVirtualMonitor(..)"),
            Self::VirtualDisplayResult { ok, .. } => {
                f.debug_tuple("VirtualDisplayResult").field(ok).finish()
            }
            Self::ActiveMonitors {
                monitor_ids,
                cause,
                code,
            } => f
                .debug_struct("ActiveMonitors")
                .field("monitor_ids", monitor_ids)
                .field("cause", cause)
                .field("code", code)
                .finish(),
            Self::ClipboardFiles { files, .. } => f
                .debug_struct("ClipboardFiles")
                .field("count", &files.len())
                .finish_non_exhaustive(),
            Self::FilePullRequest { .. } => f.write_str("FilePullRequest(..)"),
            Self::HostFilePick { .. } => f.write_str("HostFilePick(..)"),
            Self::FileOffer { size_bytes, .. } => f
                .debug_struct("FileOffer")
                .field("size_bytes", size_bytes)
                .field("token", &REDACTED)
                .finish_non_exhaustive(),
            Self::FileStreamAttach { .. } => f
                .debug_struct("FileStreamAttach")
                .field("session_id", &REDACTED)
                .field("token", &REDACTED)
                .finish_non_exhaustive(),
            Self::FileAccept { accepted, .. } => f
                .debug_struct("FileAccept")
                .field("accepted", accepted)
                .finish_non_exhaustive(),
            Self::FileComplete { ok, .. } => f
                .debug_struct("FileComplete")
                .field("ok", ok)
                .finish_non_exhaustive(),
            Self::RevealReceivedFile { .. } => f.write_str("RevealReceivedFile(..)"),
            Self::RevealReceivedFileResult { ok, .. } => f
                .debug_struct("RevealReceivedFileResult")
                .field("ok", ok)
                .finish_non_exhaustive(),
            Self::HandOffReceivedFile { .. } => f.write_str("HandOffReceivedFile(..)"),
            Self::HandOffReceivedFileResult { ok, .. } => f
                .debug_struct("HandOffReceivedFileResult")
                .field("ok", ok)
                .finish_non_exhaustive(),
            Self::FileCancel { .. } => f.write_str("FileCancel(..)"),
            Self::Ping { timestamp_ms } => f.debug_tuple("Ping").field(timestamp_ms).finish(),
            Self::Pong { timestamp_ms } => f.debug_tuple("Pong").field(timestamp_ms).finish(),
            Self::Error { code, .. } => f.debug_tuple("Error").field(code).finish(),
        }
    }
}

#[cfg(test)]
mod display_privacy_tests {
    use super::*;
    use serde_json::{json, Value};

    fn check(value: Value, valid: bool) {
        let message: WireMessage = serde_json::from_value(value.clone()).unwrap();
        let mut frame = vec![0; FRAME_HEADER_LEN];
        frame.extend(serde_json::to_vec(&value).unwrap());
        codec::header(&mut frame, FrameKind::Control);
        let encoded = encode_wire_message(&message);
        assert_eq!(encoded.is_ok(), valid, "{value}");
        let decoded = decode_wire_message(&frame);
        assert_eq!(decoded.is_ok(), valid, "{value}");
        if valid {
            assert_eq!(decoded.unwrap(), (message.clone(), frame.len()));
            assert_eq!(decode_wire_message(&encoded.unwrap()).unwrap().0, message);
        }
    }

    #[test]
    fn new_controls_round_trip_and_hide_payloads() {
        let mode = json!({"width":640,"height":480,"refreshHz":24});
        for value in [
            json!({"type":"listDisplayModes","monitorId":0}),
            json!({"type":"displayModes","monitorId":0,"ok":true,"current":mode,"original":mode,"modes":[mode]}),
            json!({"type":"setDisplayMode","monitorId":0,"width":7680,"height":4320,"refreshHz":240}),
            json!({"type":"confirmDisplayMode","monitorId":0}),
            json!({"type":"revertDisplayMode","monitorId":0,"restoreOriginal":true}),
            json!({"type":"displayModeResult","monitorId":0,"ok":true,"pendingConfirm":true,
                "confirmSecs":15,"reverted":false,"hasOriginal":true,"current":mode}),
            json!({"type":"setHostCurtain","enabled":true}),
            json!({"type":"hostCurtainState","active":false,"allowed":true,"reason":"localEscape"}),
            json!({"type":"hostPrivacyState","paused":true,"epoch":u64::MAX}),
        ] {
            let mut v = value;
            if v["type"] == "hostCurtainState" {
                check(v.clone(), true);
            }
            if v["type"] != "hostPrivacyState" {
                for bad in [String::new(), "x".repeat(65), "bad id".into()] {
                    v["requestId"] = json!(bad);
                    check(v.clone(), false);
                }
                v["requestId"] = json!("x".repeat(64));
            }
            let m: WireMessage = serde_json::from_value(v.clone()).unwrap();
            let debug = format!("{m:?}");
            assert!(debug.ends_with("([REDACTED])"));
            assert!(!debug.contains("xxxx"));
            assert!(!debug.contains("localEscape"));
            check(v, true);
        }
    }

    #[test]
    fn validate_modes_and_reasons_on_both_paths() {
        let mode = json!({"width":1920,"height":1080,"refreshHz":60});
        let list = json!({"type":"displayModes","requestId":"a","monitorId":0,"ok":true,"modes":vec![mode.clone();64]});
        check(list.clone(), true);
        let mut bad = list.clone();
        bad["modes"].as_array_mut().unwrap().push(mode.clone());
        check(bad, false);
        let result = json!({"type":"displayModeResult","requestId":"a","monitorId":0,"ok":false,
            "pendingConfirm":false,"confirmSecs":0,"reverted":true,"hasOriginal":true,"code":"confirmTimeout"});
        check(result.clone(), true);
        for (key, n) in [
            ("width", 639),
            ("width", 7681),
            ("height", 479),
            ("height", 4321),
            ("refreshHz", 23),
            ("refreshHz", 241),
        ] {
            let mut invalid = mode.clone();
            invalid[key] = json!(n);
            let mut item = list.clone();
            item["modes"][0] = invalid.clone();
            check(item, false);
            for (mut v, field) in [
                (list.clone(), "original"),
                (list.clone(), "current"),
                (result.clone(), "current"),
            ] {
                v[field] = invalid.clone();
                check(v, false);
            }
            invalid["type"] = json!("setDisplayMode");
            invalid["requestId"] = json!("a");
            invalid["monitorId"] = json!(0);
            check(invalid, false);
        }
        for mut v in [result.clone(), list] {
            v["code"] = json!("arbitrary");
            check(v, false);
        }
        let mut late = result;
        late["confirmSecs"] = json!(16);
        check(late, false);
        check(
            json!({"type":"hostCurtainState","active":false,"allowed":false,"reason":"arbitrary"}),
            false,
        );
    }

    #[test]
    fn new_capabilities_use_only_extra_slots() {
        let mut hello = json!({"type":"hello","protocolVersion":1,"clientName":"a","peerId":"","capabilities":[],
            "extensions":["a","b","c","d","e","f","g","h"],
            "extraExtensions":[EXT_DISPLAY_MODE,EXT_HOST_CURTAIN,EXT_HOST_PRIVACY_PAUSE]});
        for i in 3..16 {
            hello["extraExtensions"]
                .as_array_mut()
                .unwrap()
                .push(json!(i.to_string()));
        }
        check(hello.clone(), true);
        hello["extraExtensions"]
            .as_array_mut()
            .unwrap()
            .push(json!("x"));
        check(hello.clone(), false);
        hello["extraExtensions"] = json!([]);
        hello["extensions"] = json!([EXT_DISPLAY_MODE]);
        check(hello, false);
    }

    #[test]
    fn service_defaults_and_privacy_round_trip() {
        let options: ServiceHostOptions=serde_json::from_value(json!({"shareClipboardToViewer":true,
            "autoCreateVddOnHeadless":false,"allowRemoteVddControl":false,"cleanupTempVddOnDisconnect":true})).unwrap();
        assert!(!options.allow_host_curtain && !options.allow_hevc && options.allow_uac_control);
        // Only a file without the field means "on". Code that says nothing gets no access.
        assert!(!ServiceHostOptions::default().allow_uac_control);
        let mut snapshot: ServiceIpcResponse=serde_json::from_value(json!({"op":"hostSnapshot","enabled":true,
            "port":41730,"unattendedPinConfigured":false,"allowUacControl":true,"pendingApprovals":[],
            "activeSession":{"sessionId":"hidden","peerId":"p","peerName":"n","peerIp":"ip","state":"active",
            "viewOnly":false,"activeDesktop":"default","uacControlActive":false}})).unwrap();
        let ServiceIpcResponse::HostSnapshot {
            allow_host_curtain,
            allow_hevc,
            active_session: Some(s),
            ..
        } = &mut snapshot
        else {
            panic!()
        };
        assert!(
            !*allow_host_curtain && !*allow_hevc && !s.privacy_paused && !s.host_curtain_active
        );
        *allow_host_curtain = true;
        *allow_hevc = true;
        assert_eq!(s.pause, None);
        let older = serde_json::to_value(&*s).unwrap();
        assert!(older.get("pause").is_none());
        // An app reads a session with fields that it does not know as if they were not there.
        let mut newer = older.clone();
        newer["later"] = json!(7);
        assert!(serde_json::from_value::<ServiceHostSession>(newer).unwrap() == *s);
        s.privacy_paused = true;
        s.pause = Some(3);
        s.host_curtain_active = true;
        assert!(!format!("{snapshot:?}").contains("hidden"));
        let bytes = encode_ipc_message(&snapshot).unwrap();
        assert_eq!(decode_ipc_message(&bytes).unwrap(), (snapshot, bytes.len()));
        // The session is an optional field, which an older service reads over.
        for (request, op) in [
            (
                ServiceIpcRequest::DisconnectHostSession { session_id: None },
                json!({"op":"disconnectHostSession"}),
            ),
            (
                ServiceIpcRequest::DisconnectHostSession {
                    session_id: Some("a".into()),
                },
                json!({"op":"disconnectHostSession","sessionId":"a"}),
            ),
            (
                ServiceIpcRequest::SetHostPrivacyPaused {
                    paused: false,
                    session_id: Some("a".into()),
                    pause: None,
                },
                json!({"op":"setHostPrivacyPaused","paused":false,"sessionId":"a"}),
            ),
            (
                ServiceIpcRequest::SetHostPrivacyPaused {
                    paused: false,
                    session_id: Some("a".into()),
                    pause: Some(7),
                },
                json!({"op":"setHostPrivacyPaused","paused":false,"sessionId":"a","pause":7}),
            ),
        ] {
            assert_eq!(serde_json::to_value(&request).unwrap(), op);
            assert_eq!(
                serde_json::from_value::<ServiceIpcRequest>(op).unwrap(),
                request
            );
        }
        let older = json!({"op":"getStatus","sessionId":"a"});
        assert_eq!(
            serde_json::from_value::<ServiceIpcRequest>(older).unwrap(),
            ServiceIpcRequest::GetStatus
        );
        let pause = ServiceIpcRequest::SetHostPrivacyPaused {
            paused: true,
            session_id: None,
            pause: None,
        };
        assert_eq!(
            serde_json::to_value(&pause).unwrap(),
            json!({"op":"setHostPrivacyPaused","paused":true})
        );
        // A field that this side does not know yet changes nothing.
        let newer = json!({"op":"setHostPrivacyPaused","paused":true,"later":7});
        assert_eq!(
            serde_json::from_value::<ServiceIpcRequest>(newer).unwrap(),
            pause
        );
        let bytes = encode_ipc_message(&pause).unwrap();
        assert_eq!(decode_ipc_message(&bytes).unwrap(), (pause, bytes.len()));
        for enabled in [true, false] {
            let curtain = ServiceIpcRequest::SetAllowHostCurtain { enabled };
            assert_eq!(
                serde_json::to_value(&curtain).unwrap(),
                json!({"op":"setAllowHostCurtain","enabled":enabled})
            );
            let bytes = encode_ipc_message(&curtain).unwrap();
            assert_eq!(decode_ipc_message(&bytes).unwrap(), (curtain, bytes.len()));
        }
    }

    #[test]
    fn why_nothing_is_received_is_optional_and_may_be_unknown() {
        // The answer of an older service, or of one that has nothing to say.
        let without = json!({"op":"hostSnapshot","enabled":true,"port":41730,
            "unattendedPinConfigured":false,"allowUacControl":true,"pendingApprovals":[]});
        let read = |value: &serde_json::Value| {
            let snapshot = serde_json::from_value(value.clone()).unwrap();
            let ServiceIpcResponse::HostSnapshot { not_receiving, .. } = &snapshot else {
                panic!("expected HostSnapshot");
            };
            (*not_receiving, serde_json::to_value(&snapshot).unwrap())
        };
        let (reason, written) = read(&without);
        assert_eq!(reason, None);
        assert!(written.get("notReceiving").is_none());

        for (sent, reason) in [
            ("tailscale", HostNotReceiving::Tailscale),
            ("identity", HostNotReceiving::Identity),
            ("port", HostNotReceiving::Port),
            ("worker", HostNotReceiving::Worker),
            ("other", HostNotReceiving::Other),
        ] {
            let mut value = without.clone();
            value["notReceiving"] = json!(sent);
            let (read, written) = read(&value);
            assert_eq!(read, Some(reason));
            assert_eq!(written["notReceiving"], json!(sent));
        }
        // The rest of the snapshot of a newer service stays readable.
        let mut newer = without;
        newer["notReceiving"] = json!("fromTheFuture");
        assert_eq!(read(&newer).0, Some(HostNotReceiving::Other));
    }

    #[test]
    fn pre_login_snapshot_and_ipc_backward_compat() {
        let legacy: ServiceIpcResponse = serde_json::from_value(json!({
            "op": "hostSnapshot",
            "enabled": true,
            "port": 41730,
            "unattendedPinConfigured": true,
            "allowUacControl": true,
            "pendingApprovals": []
        }))
        .unwrap();
        let ServiceIpcResponse::HostSnapshot {
            pre_login_access_enabled,
            settings_scope,
            tailscale_unattended,
            ..
        } = legacy
        else {
            panic!("expected HostSnapshot");
        };
        assert!(!pre_login_access_enabled);
        assert_eq!(settings_scope, HostSettingsScope::User);
        assert_eq!(tailscale_unattended, TailscaleUnattendedState::Unavailable);

        let full = ServiceIpcResponse::HostSnapshot {
            enabled: true,
            bind_ip: Some("100.64.0.1".into()),
            port: 41730,
            unattended_pin_configured: true,
            host_fingerprint_sha256: None,
            allow_uac_control: true,
            allow_host_curtain: false,
            allow_hevc: false,
            active_session: None,
            pending_approvals: Vec::new(),
            recent_receives: Vec::new(),
            device_access: None,
            recovery: HostRecovery::default(),
            pre_login_access_enabled: true,
            settings_scope: HostSettingsScope::Admin,
            tailscale_unattended: TailscaleUnattendedState::Enabled,
            auto_lock_on_disconnect: false,
            host_disarm_at_unix: None,
            allow_ghost_pointer: true,
            totp_status: None,
            one_time_code_count: 0,
            settings_access: None,
            options: Some(Box::default()),
            state: Some(u64::MAX),
            checked_host_options: true,
            not_receiving: None,
        };
        let bytes = encode_ipc_message(&full).unwrap();
        assert_eq!(
            decode_ipc_message(&bytes).unwrap(),
            (full.clone(), bytes.len())
        );

        // A service can know the state but still ignore it on an option change.
        let mut value = serde_json::to_value(&full).unwrap();
        value["fromTheFuture"] = json!({"a": 1});
        assert_eq!(
            serde_json::from_value::<ServiceIpcResponse>(value.clone()).unwrap(),
            full
        );
        value
            .as_object_mut()
            .unwrap()
            .remove("checkedHostOptions")
            .unwrap();
        assert!(matches!(
            serde_json::from_value::<ServiceIpcResponse>(value.clone()).unwrap(),
            ServiceIpcResponse::HostSnapshot {
                state: Some(_),
                checked_host_options: false,
                ..
            }
        ));
        value.as_object_mut().unwrap().remove("options").unwrap();
        value.as_object_mut().unwrap().remove("state").unwrap();
        let ServiceIpcResponse::HostSnapshot {
            options: None,
            state: None,
            ..
        } = serde_json::from_value(value).unwrap()
        else {
            panic!("expected HostSnapshot without options");
        };

        for req in [
            ServiceIpcRequest::SetAllowHevc { enabled: true },
            ServiceIpcRequest::SetAllowHevc { enabled: false },
            ServiceIpcRequest::SetPreLoginAccess {
                enabled: true,
                state: Some(7),
            },
            ServiceIpcRequest::SetPreLoginAccess {
                enabled: false,
                state: Some(7),
            },
            ServiceIpcRequest::RefreshPreLoginStatus,
        ] {
            let bytes = encode_ipc_message(&req).unwrap();
            assert_eq!(decode_ipc_message(&bytes).unwrap(), (req, bytes.len()));
        }
    }
}
