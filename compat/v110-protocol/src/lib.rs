use serde::{Deserialize, Serialize};

mod chord;
mod chunks;
mod clipboard_image;
mod codec;
mod transfer;
mod window_move;
pub use chord::{is_forbidden_key_chord, KeyChordStep};
pub use chunks::*;
pub use clipboard_image::*;
pub use codec::*;
pub use transfer::*;
pub use window_move::*;
#[cfg(test)]
mod display_tests;
#[cfg(test)]
mod extension_tests;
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
/// Legacy wire identifier. Decode older peers' messages without advertising support.
pub const EXT_FILE_PULL: &str = "filePull";
pub const MAX_CLIPBOARD_FILES: usize = 32;
pub const EXT_CLIPBOARD_IMAGE: &str = "clipboardImage";
pub const EXT_CLIPBOARD_SYNC: &str = "clipboardSync";
pub const EXT_REMEMBER_DEVICE: &str = "rememberDevice";
pub const DEVICE_GRANT_TTL_SECS: u64 = 24 * 60 * 60;
pub const EXT_SESSION_RESUME: &str = "sessionResume";
pub const EXT_DESKTOP_STATE: &str = "desktopState";
pub const EXT_VIRTUAL_DISPLAY: &str = "virtualDisplay";
/// Advertise these three capabilities only in extra_extensions.
pub const EXT_DISPLAY_MODE: &str = "displayMode";
pub const EXT_HOST_CURTAIN: &str = "hostCurtain";
pub const EXT_HOST_PRIVACY_PAUSE: &str = "hostPrivacyPause";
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
pub const MAX_IPC_MESSAGE_BYTES: usize = 64 * 1024;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VideoCodec {
    DirtyRectBgraRaw,
    DirtyRectBgraZlib,
    H264AnnexB,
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
    },
    MouseWheel {
        delta_x: i16,
        delta_y: i16,
    },
    ReleaseAllKeys,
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_remember: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub view_only: bool,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceAccess {
    pub enabled: bool,
    pub devices: Vec<RememberedDevice>,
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub host_curtain_active: bool,
}

fn default_allow_uac_control() -> bool {
    true
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceHostOptions {
    pub share_clipboard_to_viewer: bool,
    pub auto_create_vdd_on_headless: bool,
    pub allow_remote_vdd_control: bool,
    pub cleanup_temp_vdd_on_disconnect: bool,
    #[serde(default = "default_allow_uac_control")]
    pub allow_uac_control: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_host_curtain: bool,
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
    DisconnectHostSession,
    SetHostPrivacyPaused {
        paused: bool,
    },
    SetHostOptions {
        options: ServiceHostOptions,
    },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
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
        active_session: Option<ServiceHostSession>,
        pending_approvals: Vec<ServiceApprovalItem>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_access: Option<Box<DeviceAccess>>,
        #[serde(default, skip_serializing_if = "HostRecovery::is_empty")]
        recovery: HostRecovery,
    },
    DesktopState {
        active_session_id: u32,
        desktop: DesktopKind,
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
            Self::RespondApproval { .. } => f.write_str("RespondApproval(..)"),
            Self::DisconnectHostSession => f.write_str("DisconnectHostSession"),
            Self::SetHostPrivacyPaused { .. } => f.write_str("SetHostPrivacyPaused(..)"),
            Self::SetHostOptions { .. } => f.write_str("SetHostOptions(..)"),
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
        assert!(!options.allow_host_curtain && options.allow_uac_control);
        let mut snapshot: ServiceIpcResponse=serde_json::from_value(json!({"op":"hostSnapshot","enabled":true,
            "port":41730,"unattendedPinConfigured":false,"allowUacControl":true,"pendingApprovals":[],
            "activeSession":{"sessionId":"hidden","peerId":"p","peerName":"n","peerIp":"ip","state":"active",
            "viewOnly":false,"activeDesktop":"default","uacControlActive":false}})).unwrap();
        let ServiceIpcResponse::HostSnapshot {
            allow_host_curtain,
            active_session: Some(s),
            ..
        } = &mut snapshot
        else {
            panic!()
        };
        assert!(!*allow_host_curtain && !s.privacy_paused && !s.host_curtain_active);
        *allow_host_curtain = true;
        s.privacy_paused = true;
        s.host_curtain_active = true;
        assert!(!format!("{snapshot:?}").contains("hidden"));
        let bytes = encode_ipc_message(&snapshot).unwrap();
        assert_eq!(decode_ipc_message(&bytes).unwrap(), (snapshot, bytes.len()));
        let pause = ServiceIpcRequest::SetHostPrivacyPaused { paused: true };
        assert_eq!(
            serde_json::to_value(&pause).unwrap(),
            json!({"op":"setHostPrivacyPaused","paused":true})
        );
        let bytes = encode_ipc_message(&pause).unwrap();
        assert_eq!(decode_ipc_message(&bytes).unwrap(), (pause, bytes.len()));
    }
}
