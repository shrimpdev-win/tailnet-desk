use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    hash::BuildHasher,
    net::{Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{sync_channel, SyncSender},
        Arc, Mutex, MutexGuard, OnceLock, Weak,
    },
    time::Duration,
    time::{SystemTime, UNIX_EPOCH},
};

use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use tailnet_desk_capture::{
    memory::{pressure, Pressure},
    HardwareEncoderInfo, VirtualDisplayStatus,
};
use tailnet_desk_protocol::{
    ApprovalDecision, AuthMode, ControlCommand, DesktopKind, EffectiveInboundPolicy, ErrorCode,
    HostSettingsScope, InputEvent, MonitorInfo, MouseButtonKind, QualityProfile,
    ServiceHostOptions, TailscaleUnattendedState, TotpStatus, VideoCodecPreference, WireMessage,
    DEFAULT_PORT, EXT_GHOST_POINTER, EXT_SUPPRESS_EDGE_SNAP,
};
use tailnet_desk_service::ServiceStatusSnapshot;
use tailnet_desk_tailnet::{
    validate_bind_addr, AuthRateLimiter, ConnectionKind, PinCredential, TailnetStatus, VerifiedPeer,
};
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::{sync::Semaphore, time::Instant};
use zeroize::Zeroizing;

pub(crate) mod codec;
pub(crate) mod resume;
#[cfg(test)]
mod tests;
mod viewer_drag;
mod viewer_quality;

use viewer_quality::ViewerQuality;

/// The v1.3 IPC contract calls this `HostStateDto`.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HostConfigDto {
    pub enabled: bool,
    pub bind_ip: Option<String>,
    pub port: u16,
    pub require_approval_popup: bool,
    #[serde(default)]
    pub auth_modes: Vec<AuthMode>,
    pub unattended_pin_configured: bool,
    pub host_fingerprint_sha256: Option<String>,
    pub firewall_rule_active: bool,
    /// There is a firewall rule of ours, even if it could not be read or does not let the
    /// service in. It can be removed.
    #[serde(default)]
    pub firewall_rule_exists: bool,
    #[serde(default)]
    pub uac_control_ready: bool,
    #[serde(default)]
    pub allow_uac_control: bool,
    #[serde(default)]
    pub allow_host_curtain: bool,
    #[serde(default)]
    pub allow_hevc: bool,
    #[serde(
        default,
        skip_serializing_if = "tailnet_desk_protocol::HostRecovery::is_empty"
    )]
    pub recovery: tailnet_desk_protocol::HostRecovery,
    #[serde(default)]
    pub pre_login_access_enabled: bool,
    #[serde(default)]
    pub settings_scope: HostSettingsScope,
    #[serde(default)]
    pub tailscale_unattended: TailscaleUnattendedState,
    /// Lock the console when the last remote session ends.
    #[serde(default)]
    pub auto_lock_on_disconnect: bool,
    /// Hosting turns itself off at this time. `None` keeps it on.
    #[serde(default)]
    pub host_disarm_at_unix: Option<u64>,
    #[serde(default = "enabled_by_default")]
    pub allow_ghost_pointer: bool,
    /// `None` when the credential store could not be read.
    #[serde(default)]
    pub totp_status: Option<TotpStatus>,
    #[serde(default)]
    pub one_time_code_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_access: Option<tailnet_desk_protocol::SettingsAccessSnapshot>,
    /// See [`Inner::connection_unchecked`].
    #[serde(default)]
    pub connection_unchecked: bool,
    /// Nobody is known to be connected, but that is unchecked, and remote access was on or
    /// nothing at all is known.
    #[serde(default)]
    pub maybe_connected: bool,
    /// Why nobody can connect although hosting is on. Left out if somebody can, and if nothing
    /// is known about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_receiving: Option<tailnet_desk_protocol::HostNotReceiving>,
    #[serde(default)]
    pub share_clipboard_to_viewer: bool,
    #[serde(default)]
    pub auto_create_vdd_on_headless: bool,
    #[serde(default)]
    pub allow_remote_vdd_control: bool,
    #[serde(default)]
    pub cleanup_temp_vdd_on_disconnect: bool,
    /// A non-elevated app is showing an Admin-owned snapshot. All five
    /// `SetHostOptions` switches must send its state; only UAC control elevates.
    #[serde(default)]
    pub options_need_confirmation: bool,
    #[serde(skip)]
    pub(crate) checked_host_options: bool,
    /// Stands for who hosts and with which options, now or as soon as hosting is turned on.
    /// Turning it on has to name the state that was on show: `s` and the number that the
    /// service gave it (an older one gives none), or `a` and one of the app itself.
    #[serde(default)]
    pub state: String,
}

impl HostConfigDto {
    pub(crate) fn options(&self) -> ServiceHostOptions {
        ServiceHostOptions {
            share_clipboard_to_viewer: self.share_clipboard_to_viewer,
            auto_create_vdd_on_headless: self.auto_create_vdd_on_headless,
            allow_remote_vdd_control: self.allow_remote_vdd_control,
            cleanup_temp_vdd_on_disconnect: self.cleanup_temp_vdd_on_disconnect,
            allow_uac_control: self.allow_uac_control,
            allow_host_curtain: self.allow_host_curtain,
            allow_hevc: self.allow_hevc,
            auto_lock_on_disconnect: self.auto_lock_on_disconnect,
            host_disarm_at_unix: self.host_disarm_at_unix,
            allow_ghost_pointer: self.allow_ghost_pointer,
        }
    }

    fn show_preferences(&mut self, prefs: &UiPreferencesDto) {
        self.share_clipboard_to_viewer = prefs.share_clipboard_to_viewer;
        self.auto_create_vdd_on_headless = prefs.auto_create_vdd_on_headless;
        self.allow_remote_vdd_control = prefs.allow_remote_vdd_control;
        self.cleanup_temp_vdd_on_disconnect = prefs.cleanup_temp_vdd_on_disconnect;
    }

    pub(crate) fn service_state(&self) -> Option<u64> {
        self.state.strip_prefix('s')?.parse().ok()
    }
}

#[derive(Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PendingApprovalDto {
    pub request_id: String,
    pub peer_id: String,
    pub peer_name: String,
    pub peer_ip: String,
    pub requested_at_unix: u64,
    #[serde(
        rename = "remainingMs",
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_approval_time"
    )]
    pub expires_at_tick: Option<u32>,
    pub can_remember: bool,
    pub view_only: bool,
}

// A cached request keeps its original deadline, not the time left when it was cached.
// A short interval across GetTickCount's wrap is valid; a past deadline is not.
fn approval_time_left(end: u32, now: u32) -> u32 {
    let left = end.wrapping_sub(now);
    if left <= 30_000 {
        left
    } else {
        0
    }
}

fn serialize_approval_time<S: serde::Serializer>(
    end: &Option<u32>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    end.map(|tick| approval_time_left(tick, crate::host::ticks()))
        .serialize(serializer)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectRequestDto {
    pub peer_id: String,
    pub peer_ip: String,
    pub port: Option<u16>,
    pub mode: AuthMode,
    #[serde(default, deserialize_with = "read_pin")]
    pub pin: Option<Zeroizing<String>>,
    /// Six-digit authenticator code for `unattendedPin` (PIN + OTP) and `totpOnly`.
    #[serde(default, deserialize_with = "read_pin")]
    pub otp_code: Option<Zeroizing<String>>,
    /// Single-use access code issued by the host for `oneTimeCode`.
    #[serde(default, deserialize_with = "read_pin")]
    pub one_time_code: Option<Zeroizing<String>>,
    pub view_only: bool,
    #[serde(default)]
    pub quality: Option<QualityProfile>,
    #[serde(default)]
    pub h264_supported: bool,
    /// WebCodecs HEVC hardware decode probe (`ipc.detectHevc()`). `videoHevc`
    /// is offered only when both this and `h264_supported` are true.
    #[serde(default)]
    pub hevc_supported: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfoDto {
    #[serde(default)]
    pub is_host: bool,
    #[serde(default)]
    pub privacy_paused: bool,
    /// See `ServiceHostSession::pause`. The app's own host has none before the first one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause: Option<u64>,
    #[serde(default)]
    pub host_curtain_active: bool,
    #[serde(default)]
    pub can_host_curtain: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_curtain_reason: Option<String>,
    pub session_id: String,
    pub peer_id: String,
    pub peer_name: String,
    pub peer_ip: String,
    pub state: String,
    pub view_only: bool,
    pub quality: QualityProfile,
    pub target_fps: u8,
    pub active_monitor_id: u32,
    pub monitors: Vec<MonitorInfo>,
    pub active_desktop: DesktopKind,
    pub capabilities: Vec<String>,
    pub open_monitor_ids: Vec<u32>,
    #[serde(default)]
    pub window_monitors: Vec<u32>,
    #[serde(default)]
    pub reconnect_attempt: u8,
    #[serde(default)]
    pub reconnect_max: u8,
    /// Localized UI code only. Never expose a remote reason or a credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconnect_reason: Option<String>,
    #[serde(default = "ready")]
    pub display_state: String,
    #[serde(default)]
    pub uipi_blocked: bool,
    #[serde(default)]
    pub can_add_virtual_display: bool,
    #[serde(default)]
    pub vdd_unavailable_reason: Option<String>,
    #[serde(default)]
    pub can_remove_virtual_display: bool,
    #[serde(default)]
    pub managed_virtual_ids: Vec<u32>,
    /// Last video codec preference applied on a `videoHevc` session.
    #[serde(default)]
    pub video_codec_preference: VideoCodecPreference,
    /// Session HEVC lock-out (decoder fallback latch). Survives `SessionResume`.
    #[serde(default)]
    pub hevc_locked: bool,
    /// The host negotiated `ghostPointer`, so a pointer ping reaches its screen.
    #[serde(default)]
    pub ghost_pointer_enabled: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerPingDto {
    pub peer_ip: String,
    pub connection_kind: ConnectionKind,
    pub latency_ms: Option<u32>,
}

/// Peers with the same tag set count once each, even when several tags match.
/// A preview never needs the identities or addresses of filtered-out PCs.
#[derive(Clone, PartialEq, Serialize)]
pub(crate) struct PeerTagGroup {
    pub tags: Vec<String>,
    pub count: usize,
}

impl std::fmt::Debug for PeerTagGroup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerTagGroup")
            .field("count", &self.count)
            .finish_non_exhaustive()
    }
}

/// Tailnet status as the launcher gets it.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShownTailnetDto {
    #[serde(flatten)]
    pub status: TailnetStatus,
    /// Tailscale did not answer in time, so this is what it said before.
    pub stale: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tag_groups: Option<Vec<PeerTagGroup>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) untagged_peer_count: Option<usize>,
    pub(crate) peer_tag_policy_unavailable: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppStateDto {
    pub tailnet: ShownTailnetDto,
    pub host: HostConfigDto,
    pub ui_preferences: UiPreferencesDto,
    pub preferences_notice: Option<crate::preferences::Notice>,
    pub service: ServiceStatusSnapshot,
    pub virtual_display: VirtualDisplayStatus,
    pub hardware_encoder: HardwareEncoderInfo,
    pub active_session: Option<SessionInfoDto>,
    pub host_session: Option<SessionInfoDto>,
    pub viewer_sessions: Vec<SessionInfoDto>,
    pub pending_approvals: Vec<PendingApprovalDto>,
    pub(crate) device_access: crate::device_access::DeviceAccessDto,
}

pub(crate) fn now_unix() -> Result<u64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_secs())
        .map_err(|_| "Invalid system clock".into())
}

pub(crate) fn peer_address(ip: &str, port: u16) -> Result<Ipv4Addr, String> {
    let ip = ip.parse::<Ipv4Addr>().map_err(|_| "Invalid IPv4 address")?;
    if port == 0 {
        return Err("Invalid port".into());
    }
    validate_bind_addr(SocketAddr::from((ip, port))).map_err(|e| e.to_string())?;
    Ok(ip)
}

fn read_pin<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Zeroizing<String>>, D::Error> {
    Ok(Option::<String>::deserialize(d)?.map(Zeroizing::new))
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiPreferencesDto {
    pub theme: String,
    pub close_to_tray: bool,
    pub default_quality: QualityProfile,
    #[serde(default = "enabled_by_default")]
    pub minimize_power_save: bool,
    // Legacy IPC field. Hosting status is always shown in the system tray.
    #[serde(skip_deserializing, default)]
    pub show_remote_banner: bool,
    #[serde(default = "system_language")]
    pub language: String,
    #[serde(default = "Vec::new")]
    pub hidden_toolbar_items: Vec<String>,
    #[serde(default)]
    pub toolbar_defaults_v2: bool,
    #[serde(default)]
    pub clipboard_auto_sync: bool,
    #[serde(default)]
    pub share_clipboard_to_viewer: bool,
    #[serde(default)]
    pub auto_copy_sent_file_path: bool,
    #[serde(default = "HashMap::new")]
    pub peer_connect_presets: HashMap<String, String>,
    #[serde(default)]
    pub file_receive_dir: Option<String>,
    #[serde(default)]
    pub peer_aliases: HashMap<String, String>,
    #[serde(default)]
    pub hidden_peer_ids: Vec<String>,
    #[serde(default)]
    pub locked_peer_ids: Vec<String>,
    #[serde(default = "enabled_by_default")]
    pub magnetic_snap: bool,
    #[serde(default)]
    pub toolbar_click_only: bool,
    #[serde(default)]
    pub monitor_bar_collapsed: bool,
    #[serde(default)]
    pub auto_start_with_windows: bool,
    #[serde(default)]
    pub auto_create_vdd_on_headless: bool,
    #[serde(default)]
    pub allow_remote_vdd_control: bool,
    #[serde(default)]
    pub cleanup_temp_vdd_on_disconnect: bool,
    #[serde(default)]
    pub allow_uac_control: bool,
    #[serde(default)]
    pub allow_host_curtain: bool,
    #[serde(default)]
    pub allow_hevc: bool,
    #[serde(default = "default_loupe_shape")]
    pub loupe_shape: String,
    #[serde(default = "default_loupe_size")]
    pub loupe_size: String,
    #[serde(default = "default_loupe_zoom")]
    pub loupe_zoom: f32,
    #[serde(default)]
    pub launcher_filter: LauncherFilterPref,
    /// `peer_id -> key expiry` of each expiry warning the user dismissed.
    #[serde(default)]
    pub dismissed_key_expiries: BTreeMap<String, u64>,
    /// Grows with every change, so that a window can ignore an older copy that arrives later.
    /// It is not saved. A window sends back the one of its copy, which only tells how old
    /// that copy is.
    #[serde(default)]
    pub revision: u64,
}

/// How many changes of the loupe an older form can have missed, see [`Inner::loupe_before`].
/// One more is remembered, which tells that there were more.
pub(crate) const LOUPE_HISTORY: usize = 256;

/// Launcher filter chips. Persisted so the list looks the same after a restart.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LauncherFilterPref {
    #[serde(default = "default_launcher_tier")]
    pub tier: String,
    #[serde(default)]
    pub online_only: bool,
    #[serde(default)]
    pub exclude_locked: bool,
    #[serde(default)]
    pub view_only_only: bool,
}

impl Default for LauncherFilterPref {
    fn default() -> Self {
        Self {
            tier: default_launcher_tier(),
            online_only: false,
            exclude_locked: false,
            view_only_only: false,
        }
    }
}

const LOUPE_SHAPES: &[&str] = &["square", "rounded", "circle"];
const LOUPE_SIZES: &[&str] = &["sm", "md", "lg"];
const LOUPE_ZOOMS: &[f32] = &[1.5, 2.0, 3.0, 4.0];
const LAUNCHER_TIERS: &[&str] = &["all", "trusted", "normal", "unblocked"];
pub(crate) const MAX_DISMISSED_KEY_EXPIRIES: usize = 256;

fn default_loupe_shape() -> String {
    "square".into()
}
fn default_loupe_size() -> String {
    "md".into()
}
fn default_loupe_zoom() -> f32 {
    2.0
}
fn default_launcher_tier() -> String {
    "all".into()
}

/// The nearest supported magnification. Anything unusable becomes the default.
fn snap_loupe_zoom(zoom: f32) -> f32 {
    if !zoom.is_finite() {
        return default_loupe_zoom();
    }
    LOUPE_ZOOMS
        .iter()
        .copied()
        .min_by(|a, b| (a - zoom).abs().total_cmp(&(b - zoom).abs()))
        .unwrap_or_else(default_loupe_zoom)
}

/// Drop malformed IDs, then keep the entries that expire last: an old key
/// expiry can no longer produce the warning it was dismissed for.
fn normalize_dismissed_key_expiries(entries: &mut BTreeMap<String, u64>) {
    entries.retain(|peer, expiry| {
        *expiry != 0
            && !peer.is_empty()
            && peer.len() <= 128
            && peer.trim() == peer
            && !peer.chars().any(char::is_control)
    });
    if entries.len() > MAX_DISMISSED_KEY_EXPIRIES {
        let mut newest: Vec<_> = entries.iter().map(|(k, v)| (*v, k.clone())).collect();
        newest.sort_unstable_by(|a, b| b.cmp(a));
        newest.truncate(MAX_DISMISSED_KEY_EXPIRIES);
        let keep: std::collections::HashSet<_> = newest.into_iter().map(|(_, k)| k).collect();
        entries.retain(|peer, _| keep.contains(peer));
    }
}
fn ready() -> String {
    "ready".into()
}
fn system_language() -> String {
    "system".into()
}
fn enabled_by_default() -> bool {
    true
}

const TOOLBAR_ITEMS: &[&str] = &[
    "split",
    "popout",
    "move",
    "quality",
    "scale",
    "clipboard",
    "file",
    "fileList",
    "actions",
    "magnet",
    "viewOnly",
    "fullscreen",
    "keyframe",
    "sas",
    "help",
    "displayMode",
    "hostCurtain",
    "loupe",
    "pointerPing",
];

const MAX_HIDDEN_PEERS: usize = 256;

pub(crate) fn normalize_hidden_peers(ids: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    ids.iter()
        .map(|id| id.trim())
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 128
                && !id.bytes().any(|b| b.is_ascii_control())
                && seen.insert(*id)
        })
        .take(MAX_HIDDEN_PEERS)
        .map(str::to_owned)
        .collect()
}

impl UiPreferencesDto {
    pub(crate) fn set_peer_hidden(&mut self, peer_id: String, hidden: bool) {
        if hidden {
            self.hidden_peer_ids.push(peer_id);
        } else {
            self.hidden_peer_ids.retain(|id| id != peer_id.trim());
        }
        self.hidden_peer_ids = normalize_hidden_peers(&self.hidden_peer_ids);
    }

    pub(crate) fn set_peer_locked(&mut self, peer_id: String, locked: bool) {
        if locked {
            self.locked_peer_ids.push(peer_id);
        } else {
            self.locked_peer_ids.retain(|id| id != peer_id.trim());
        }
        self.locked_peer_ids = normalize_hidden_peers(&self.locked_peer_ids);
    }

    pub fn validate(&mut self) -> R<()> {
        if !matches!(self.theme.as_str(), "system" | "light" | "dark") {
            return Err("Invalid theme".into());
        }
        if !matches!(self.language.as_str(), "system" | "ko" | "en" | "zh" | "ja") {
            return Err("Invalid language".into());
        }
        if self.peer_aliases.len() > 64 {
            return Err("Too many peer aliases".into());
        }
        for (peer, alias) in &mut self.peer_aliases {
            if peer.trim().is_empty()
                || peer.len() > 512
                || peer.chars().any(char::is_control)
                || alias.chars().any(char::is_control)
                || !(1..=48).contains(&alias.trim().chars().count())
            {
                return Err("Invalid peer alias".into());
            }
            *alias = alias.trim().to_owned();
        }
        if self.peer_connect_presets.len() > 64
            || self.peer_connect_presets.iter().any(|(key, mode)| {
                key.trim().is_empty()
                    || key.len() > 512
                    || key.chars().any(char::is_control)
                    || !matches!(mode.as_str(), "primary" | "split" | "allWindows" | "last")
            })
        {
            return Err("Invalid peer preset".into());
        }
        let mut seen = std::collections::HashSet::new();
        self.hidden_toolbar_items
            .retain(|item| TOOLBAR_ITEMS.contains(&item.as_str()) && seen.insert(item.clone()));
        self.hidden_peer_ids = normalize_hidden_peers(&self.hidden_peer_ids);
        self.locked_peer_ids = normalize_hidden_peers(&self.locked_peer_ids);
        // Cosmetic settings never fail a save. An unknown value from a newer or
        // damaged file falls back to its default instead of losing everything else.
        if !LOUPE_SHAPES.contains(&self.loupe_shape.as_str()) {
            self.loupe_shape = default_loupe_shape();
        }
        if !LOUPE_SIZES.contains(&self.loupe_size.as_str()) {
            self.loupe_size = default_loupe_size();
        }
        self.loupe_zoom = snap_loupe_zoom(self.loupe_zoom);
        if !LAUNCHER_TIERS.contains(&self.launcher_filter.tier.as_str()) {
            self.launcher_filter.tier = default_launcher_tier();
        }
        normalize_dismissed_key_expiries(&mut self.dismissed_key_expiries);
        Ok(())
    }
}
impl Default for UiPreferencesDto {
    fn default() -> Self {
        Self {
            theme: "system".into(),
            close_to_tray: true,
            default_quality: QualityProfile::Auto,
            minimize_power_save: true,
            show_remote_banner: false,
            language: system_language(),
            hidden_toolbar_items: [
                "scale",
                "fileList",
                "magnet",
                "viewOnly",
                "hostCurtain",
                "loupe",
                "pointerPing",
                "keyframe",
                "sas",
                "help",
            ]
            .map(str::to_owned)
            .to_vec(),
            toolbar_defaults_v2: true,
            clipboard_auto_sync: false,
            share_clipboard_to_viewer: false,
            auto_copy_sent_file_path: false,
            peer_connect_presets: HashMap::new(),
            file_receive_dir: None,
            peer_aliases: HashMap::new(),
            hidden_peer_ids: vec![],
            locked_peer_ids: vec![],
            magnetic_snap: true,
            toolbar_click_only: false,
            monitor_bar_collapsed: false,
            auto_start_with_windows: false,
            auto_create_vdd_on_headless: false,
            allow_remote_vdd_control: false,
            cleanup_temp_vdd_on_disconnect: false,
            allow_uac_control: false,
            allow_host_curtain: false,
            allow_hevc: false,
            loupe_shape: default_loupe_shape(),
            loupe_size: default_loupe_size(),
            loupe_zoom: default_loupe_zoom(),
            launcher_filter: LauncherFilterPref::default(),
            dismissed_key_expiries: BTreeMap::new(),
            revision: 0,
        }
    }
}
pub(crate) type R<T> = Result<T, String>;
fn random_id() -> String {
    format!(
        "{:032x}",
        u128::from_le_bytes({
            let mut bytes = [0; 16];
            OsRng.fill_bytes(&mut bytes);
            bytes
        })
    )
}

#[derive(Clone)]
pub(crate) struct Scope {
    pub ip: Ipv4Addr,
    pub network: String,
    pub self_peer_id: Option<String>,
    /// Only a label. Renaming the PC in Tailscale changes neither its address nor
    /// its identity, so it does not count as another scope.
    pub name: String,
}
impl PartialEq for Scope {
    fn eq(&self, other: &Self) -> bool {
        (self.ip, &self.network, &self.self_peer_id)
            == (other.ip, &other.network, &other.self_peer_id)
    }
}
impl Eq for Scope {}

/// Why hosting or a waiting session ends.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ending {
    /// Someone at this PC asked for it.
    Operator,
    /// It happened by itself, so nobody may be at this PC.
    Unattended,
}
impl Scope {
    pub fn new(s: &TailnetStatus) -> R<Self> {
        if !s.installed || !s.running {
            return Err("Tailscale is offline".into());
        }
        Ok(Self {
            self_peer_id: s.self_peer_id.clone().filter(|id| !id.is_empty()),
            network: s
                .tailnet_name
                .clone()
                .filter(|s| !s.is_empty())
                .ok_or("Missing tailnet")?,
            ip: peer_address(
                s.self_ip.as_deref().ok_or("Missing local address")?,
                DEFAULT_PORT,
            )?,
            name: s
                .self_host_name
                .clone()
                .filter(|s| !s.is_empty())
                .ok_or("Missing host name")?,
        })
    }
}

pub(crate) struct Host {
    pub scope: Scope,
    pub generation: u64,
    pub fingerprint: String,
    /// See [`HostConfigDto::not_receiving`].
    pub not_receiving: Option<tailnet_desk_protocol::HostNotReceiving>,
    pub _stop: oneshot::Sender<()>,
}

struct Pending {
    dto: PendingApprovalDto,
    peer: VerifiedPeer,
    generation: u64,
    deadline: Instant,
    reply: oneshot::Sender<ApprovalReply>,
}

struct PendingViewer {
    id: String,
    cancel: oneshot::Sender<()>,
    /// Absent until the requested address and node ID have been verified.
    peer: Option<VerifiedPeer>,
}

/// How a request for approval ended. Only `Decided` can let the viewer in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ApprovalReply {
    Decided(ApprovalDecision),
    /// Nobody answered.
    TimedOut,
}
impl Default for ApprovalReply {
    fn default() -> Self {
        Self::Decided(ApprovalDecision::Denied)
    }
}

pub(crate) const MAX_WINDOWS: usize = 6;
const MAX_VIEWERS: usize = 4;

pub(crate) type WindowMonitors = HashMap<String, Vec<u32>>;

pub(crate) fn viewer_label(id: &str, index: u32) -> String {
    format!("viewer-{id}-w{index}")
}

const MAX_QUEUED_FRAMES: usize = 3;
const MAX_QUEUED_BYTES: usize = tailnet_desk_protocol::MAX_ASSEMBLED_BYTES;
// Keep the next decodable picture, even a reassembled 4K frame. Only the
// backlog behind it competes for this smaller budget under pressure.
const LOW_BACKLOG_BYTES: usize = 8 * 1024 * 1024;
const CRITICAL_BACKLOG_BYTES: usize = 2 * 1024 * 1024;
const LATENCY_SAMPLES: usize = 512;
// A queue nobody has read for this long stops asking the host for keyframes.
const IDLE_QUEUE: Duration = Duration::from_secs(10);
const DEFERRED_FREE_BYTES: usize = 1024 * 1024;

struct QueuedFrame {
    received: Instant,
    data: Vec<u8>,
}

// Queues are trimmed and sessions end under the state and queue locks, often in
// callers of this module. Large buffers are therefore freed on another thread.
impl Drop for QueuedFrame {
    fn drop(&mut self) {
        if self.data.capacity() >= DEFERRED_FREE_BYTES && !pressure().is_low() {
            // A busy or missing reaper returns the buffer, which frees it here.
            let _ = reaper().try_send(std::mem::take(&mut self.data));
        }
    }
}

fn reaper() -> &'static SyncSender<Vec<u8>> {
    static REAPER: OnceLock<SyncSender<Vec<u8>>> = OnceLock::new();
    REAPER.get_or_init(|| {
        // Hand off only to a waiting thread. Never build another frame queue.
        let (tx, rx) = sync_channel::<Vec<u8>>(0);
        let _ = std::thread::Builder::new()
            .name("frame-reaper".into())
            .spawn(move || rx.into_iter().for_each(drop));
        tx
    })
}

/// Token proving this caller claimed the single unread `frame-ready` event
/// for a monitor's [`FrameQueue`], allowing emission outside the state lock
/// with rollback on failure.
pub(crate) struct FrameNotifyClaim(Weak<Mutex<FrameQueue>>);

impl FrameNotifyClaim {
    pub(crate) fn emit<E>(self, send: impl FnOnce() -> Result<(), E>) -> Result<(), E> {
        send().inspect_err(|_| {
            // Emission must not keep a detached window's video buffers alive.
            let Some(queue) = self.0.upgrade() else {
                return;
            };
            let Ok(mut stream) = queue.lock() else {
                return;
            };
            stream.notified = false;
        })
    }
}

enum FrameStage {
    BeforeCopy(usize),
    Ready { data: Vec<u8>, notify: bool },
}

enum FrameWait {
    Keyframe,
    Drain,
    Allocation,
}

struct FrameQueue {
    video_rate: viewer_quality::VideoRate,
    pending: VecDeque<QueuedFrame>,
    pending_bytes: usize,
    last: Option<u64>,
    waiting: Option<FrameWait>,
    notified: bool,
    last_polled: Instant,
    samples: [u32; LATENCY_SAMPLES],
    last_pop: Option<Instant>,
    percentiles_us: Option<(u32, u32)>,
    count: usize,
    since: Instant,
}

impl Default for FrameQueue {
    fn default() -> Self {
        Self {
            video_rate: Default::default(),
            pending: VecDeque::with_capacity(MAX_QUEUED_FRAMES),
            pending_bytes: 0,
            last: None,
            waiting: None,
            notified: false,
            last_polled: Instant::now(),
            samples: [0; LATENCY_SAMPLES],
            last_pop: None,
            percentiles_us: None,
            count: 0,
            since: Instant::now(),
        }
    }
}

impl FrameQueue {
    fn push(&mut self, frame: QueuedFrame) {
        self.pending_bytes += frame.data.capacity();
        self.pending.push_back(frame);
    }

    fn clear_pending(&mut self) {
        self.pending.clear();
        self.pending_bytes = 0;
    }

    fn discard(&mut self) {
        self.clear_pending();
        self.notified = false;
        self.last = None;
        self.waiting.get_or_insert(FrameWait::Keyframe);
    }

    fn byte_limit(&self, level: Pressure) -> usize {
        let backlog = match level {
            Pressure::Normal => return MAX_QUEUED_BYTES,
            Pressure::Low => LOW_BACKLOG_BYTES,
            Pressure::Critical => CRITICAL_BACKLOG_BYTES,
        };
        self.pending.front().map_or(MAX_QUEUED_BYTES, |first| {
            (first.data.capacity() + backlog).min(MAX_QUEUED_BYTES)
        })
    }

    fn trim_backlog(&mut self, limit: usize) {
        // Remove only a suffix: dropping the head would invalidate all deltas.
        while self.pending_bytes > limit {
            let frame = self.pending.pop_back().unwrap();
            self.pending_bytes -= frame.data.capacity();
            self.waiting = Some(FrameWait::Drain);
        }
    }

    fn retry_due(&mut self, level: Pressure, minimized: bool) -> bool {
        if minimized || self.idle() {
            if !self.pending.is_empty() {
                self.discard();
            }
            return false;
        }
        // Pressure can change after the last packet.
        self.trim_backlog(self.byte_limit(level));
        match self.waiting {
            Some(FrameWait::Keyframe) => true,
            Some(FrameWait::Drain) => self.pending.is_empty(),
            Some(FrameWait::Allocation) => !level.is_critical(),
            None => false,
        }
    }

    // A delta is useful only on top of the frame queued just before it.
    fn accepts_delta(&self, continuous: bool, seq: u64) -> bool {
        self.last.is_some()
            && (!continuous || self.last.and_then(|last| last.checked_add(1)) == Some(seq))
            && self.pending.len() < MAX_QUEUED_FRAMES
    }

    fn idle(&self) -> bool {
        self.last_polled.elapsed() >= IDLE_QUEUE
    }

    fn pop(&mut self, mid: u32) -> Vec<u8> {
        self.pop_at(mid, Instant::now())
    }

    fn pop_at(&mut self, mid: u32, now: Instant) -> Vec<u8> {
        self.last_polled = now;
        // Also after an empty read: nothing is pending, so the next frame must signal.
        self.notified = false;
        let Some(mut frame) = self.pending.pop_front() else {
            return Vec::new();
        };
        self.pending_bytes -= frame.data.capacity();
        if self
            .last_pop
            .replace(now)
            .is_some_and(|last| now.duration_since(last) > IDLE_QUEUE)
        {
            self.count = 0;
            self.percentiles_us = None;
            self.since = now;
        }
        self.samples[self.count % LATENCY_SAMPLES] = now
            .duration_since(frame.received)
            .as_micros()
            .min(u32::MAX as u128) as u32;
        self.count += 1;
        if now.duration_since(self.since) >= Duration::from_secs(5) {
            let samples = &mut self.samples[..self.count.min(LATENCY_SAMPLES)];
            let [p50_us, p95_us, p99_us] = latency_percentiles(samples);
            self.percentiles_us = Some((p50_us, p95_us));
            tracing::debug!(
                monitor_id = mid,
                frames = self.count,
                p50_us,
                p95_us,
                p99_us,
                "Viewer receive to pop"
            );
            self.count = 0;
            self.since = now;
        }
        std::mem::take(&mut frame.data)
    }
}

fn latency_percentiles(samples: &mut [u32]) -> [u32; 3] {
    samples.sort_unstable();
    [50, 95, 99].map(|p| samples[(samples.len() * p).div_ceil(100) - 1])
}

/// Why a change of the open monitors did not happen. What to do next depends on the kind;
/// the text is only for the user and the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ChangeError {
    /// The host said no, and why.
    Rejected(Option<ErrorCode>),
    /// A new layout replaced the one that the change was meant for.
    LayoutChanged,
    LayoutUnavailable,
    /// The connection was lost before the host answered.
    Interrupted,
}

impl std::fmt::Display for ChangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejected(code) => write!(f, "Monitor change rejected: {code:?}"),
            Self::LayoutChanged => f.write_str("Monitor layout changed"),
            Self::LayoutUnavailable => f.write_str("Monitor layout unavailable"),
            Self::Interrupted => f.write_str("Monitor subscription interrupted"),
        }
    }
}

pub(crate) type ChangeReply = oneshot::Sender<Result<Vec<u32>, ChangeError>>;

type VddReply = oneshot::Sender<R<Option<u32>>>;

// The video reader holds a clone for the lifetime of its session. Policy
// changes are still serialized by the session lock.
#[derive(Clone, Default)]
pub(crate) struct DesktopHold(Arc<AtomicBool>);

impl DesktopHold {
    pub fn get(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    pub fn set(&mut self, held: bool) {
        self.0.store(held, Ordering::Release);
    }
}

#[derive(Default)]
pub(crate) struct PointerMotion {
    latest: Mutex<Option<InputEvent>>,
    pub ready: Notify,
}

impl PointerMotion {
    pub(crate) fn update(&self, event: InputEvent) {
        *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(event);
        self.ready.notify_one();
    }

    pub fn take(&self) -> Option<InputEvent> {
        self.latest.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

#[derive(Default)]
struct InputDenials {
    disconnected: u32,
    permission: u32,
    subscription: u32,
    pending: u32,
    owner: u32,
}

fn denied(counter: &mut u32, reason: &'static str) -> R<bool> {
    *counter = counter.saturating_add(1);
    if counter.is_power_of_two() {
        tracing::debug!(reason, count = *counter, "viewer input declined");
    }
    Ok(false)
}

pub(crate) const STALE_MONITOR_REPLY_TTL: Duration = Duration::from_secs(6);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ViewerMetricsDto {
    pub rtt_ms: Option<u32>,
    pub video_fps_tenths: Option<u32>,
    pub video_bits_per_second: Option<u64>,
    pub queue_p50_us: Option<u32>,
    pub queue_p95_us: Option<u32>,
    pub effective_quality: QualityProfile,
    pub effective_fps: u8,
    pub power_saving: bool,
}

pub(crate) struct Session {
    pub info: SessionInfoDto,
    viewer_quality: ViewerQuality,
    pub desktop_held: DesktopHold,
    pub(crate) winlogon_control: bool,
    // Restore display modes before removing temporary virtual outputs.
    pub host_display: crate::host::privacy::DisplayControls,
    pub display_requests: crate::display::Pending,
    pub restore_subscription: bool,
    pub temporary: Arc<crate::display::Temporary>,
    pub display_epoch: u64,
    /// Grows with the display epoch, but not when only the screens change. File
    /// transfers bind to it, because they do not depend on the screens.
    pub desktop_generation: u64,
    /// Input waits for a new screen layout, on a desktop that is otherwise usable.
    pub layout_pause: bool,
    pub display_acked_epoch: u64,
    pub clipboard_screen: crate::clipboard::Screen,
    pub first_video_received: bool,
    /// The pointer that each screen shows, unless it is the usual arrow. The host does not
    /// repeat it for a window that was not ready yet.
    pub(crate) host_cursors: HashMap<u32, (bool, Option<tailnet_desk_protocol::RemoteCursorShape>)>,
    /// Pointer states that arrived while the connection was being restored.
    pub(crate) restored_cursors:
        HashMap<u32, (bool, Option<tailnet_desk_protocol::RemoteCursorShape>)>,
    pub display_sync: watch::Sender<u64>,
    pub stale_monitor_replies: u32,
    pub stale_monitor_replies_until: Option<Instant>,
    pub awaiting_initial_window_until: Option<Instant>,
    pub vdd_request: Option<(String, VddReply)>,
    pub window_moves: crate::window_move::Requests,
    pub sender: Option<mpsc::Sender<WireMessage>>,
    pub motion: Arc<PointerMotion>,
    pub clipboard: Option<crate::clipboard::Outbound>,
    pub clipboard_auto_sync: Option<bool>,
    pub clipboard_pull: Option<crate::clipboard::PendingPull>,
    pub clipboard_epoch: u64,
    pub clipboard_focus_epoch: u64,
    pub clipboard_sent: crate::clipboard::Sent,
    pub clipboard_gate: Arc<tokio::sync::Mutex<()>>,
    pub request_reconnect: Option<oneshot::Sender<()>>,
    stop: Option<oneshot::Sender<()>>,
    /// Host side: reports the end of a waiting session once its ticket is spent.
    resume_ended: Option<oneshot::Sender<resume::EndedWait>>,
    pub host_input: Option<crate::host::HostSessionGuard>,
    pub host_auth_mode: Option<AuthMode>,
    pub host_otp_verified: bool,
    pub devices: tailnet_desk_service::DeviceSession,
    pub remember: crate::device_access::ViewerAccess,
    pub peer: Option<VerifiedPeer>,
    pub(crate) tag_history: tailnet_desk_tailnet::TagHistory,
    pub endpoint: Option<(SocketAddr, String)>,
    pub remote_id: String,
    pub subscribed: Vec<u32>,
    pub(crate) subscription_times: VecDeque<Instant>,
    pub window_gate: Arc<tokio::sync::Mutex<()>>,
    pub(crate) change: Option<ChangeReply>,
    pub change_ids: Vec<u32>,
    /// Viewer side: tells of each part of a picture that is not complete yet.
    pub partial_picture: Arc<tokio::sync::Notify>,
    streams: HashMap<u32, Arc<Mutex<FrameQueue>>>,
    last_request: HashMap<u32, Instant>,
    input_owner: Option<String>,
    left_down: bool,
    drag_targets: HashMap<String, viewer_drag::Target>,
    input_denials: InputDenials,
    pub window_monitors: WindowMonitors,
    pub window_hwnds: HashMap<String, usize>,
    next_window: u32,
    /// Viewer-side outbound codec downgrade reports (never dropped).
    pub(crate) codec_feedback: codec::CodecFeedbackOutbox,
    /// Host side: the credential that opened this session only permits viewing
    /// (a view-only one-time code). The viewer can never lift it.
    pub(crate) host_view_only_cap: bool,
    /// Viewer side: control was requested on this connection. A host answers
    /// only a refusal, so this stays set until one arrives.
    pub(crate) control_requested: bool,
    /// Viewer side: the open request is `probe_control`, not the user's own.
    pub(crate) view_probe: bool,
    last_pointer_ping: Option<Instant>,
}

/// Both hosts send exactly this text, with `Unauthorized`, only when they refuse
/// `SetViewOnly { view_only: false }`. Other refusals share the code, not the text.
pub(crate) const CONTROL_REFUSED: &str = "Fresh approval required for control";

/// The view mode the host settled on, carried in the `reason` of an accepted
/// `AuthResponse`. Viewers from before v1.3.2 ignore that field on success.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HostView {
    Control,
    /// Viewing now, but the viewer may ask for control later.
    ViewOnly,
    /// The credential only permits viewing for as long as the session lives.
    ViewOnlyCap,
}

impl HostView {
    pub(crate) fn new(view_only: bool, view_only_cap: bool) -> Self {
        match (view_only, view_only_cap) {
            (_, true) => Self::ViewOnlyCap,
            (true, false) => Self::ViewOnly,
            (false, false) => Self::Control,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::ViewOnly => "viewOnly",
            Self::ViewOnlyCap => "viewOnlyCap",
        }
    }

    /// `None` for a host that does not report its mode.
    pub(crate) fn parse(reason: Option<&str>) -> Option<Self> {
        [Self::Control, Self::ViewOnly, Self::ViewOnlyCap]
            .into_iter()
            .find(|view| reason == Some(view.as_str()))
    }

    /// Only ever narrows: a viewer that chose to watch keeps watching, and only
    /// the permanent limit reaches `view_only_cap`.
    pub(crate) fn restrict(self, view_only: &mut bool, view_only_cap: &mut bool) {
        *view_only |= self != Self::Control;
        *view_only_cap |= self == Self::ViewOnlyCap;
    }
}

/// Recovery keeps the original authentication, not the ticket's wire mode.
pub(crate) fn host_mode_permitted(access: EffectiveInboundPolicy, mode: Option<AuthMode>) -> bool {
    match access {
        EffectiveInboundPolicy::Normal => mode.is_some_and(|mode| mode != AuthMode::SessionResume),
        EffectiveInboundPolicy::AlwaysApprove => mode == Some(AuthMode::HostApprovalPopup),
        EffectiveInboundPolicy::Blocked => false,
    }
}

impl Session {
    pub fn new(
        info: SessionInfoDto,
        sender: Option<mpsc::Sender<WireMessage>>,
        stop: oneshot::Sender<()>,
    ) -> Self {
        Self {
            subscribed: if info.monitors.is_empty() {
                vec![]
            } else {
                vec![info.active_monitor_id]
            },
            host_display: Default::default(),
            display_requests: Default::default(),
            viewer_quality: ViewerQuality::default(),
            restore_subscription: false,
            temporary: Arc::default(),
            devices: Default::default(),
            remember: Default::default(),
            desktop_held: DesktopHold::default(),
            winlogon_control: false,
            display_epoch: 0,
            desktop_generation: 0,
            layout_pause: false,
            display_acked_epoch: 0,
            clipboard_screen: Default::default(),
            first_video_received: false,
            host_cursors: HashMap::new(),
            restored_cursors: HashMap::new(),
            display_sync: watch::Sender::default(),
            stale_monitor_replies: 0,
            stale_monitor_replies_until: None,
            awaiting_initial_window_until: None,
            vdd_request: None,
            window_moves: Default::default(),
            remote_id: info.session_id.clone(),
            info,
            sender,
            motion: Arc::default(),
            clipboard: None,
            clipboard_auto_sync: None,
            clipboard_pull: None,
            clipboard_epoch: 0,
            clipboard_focus_epoch: 0,
            clipboard_sent: Default::default(),
            clipboard_gate: Arc::default(),
            request_reconnect: None,
            stop: Some(stop),
            resume_ended: None,
            host_input: None,
            host_auth_mode: None,
            host_otp_verified: false,
            peer: None,
            tag_history: Default::default(),
            endpoint: None,
            streams: HashMap::new(),
            subscription_times: VecDeque::new(),
            window_gate: Arc::default(),
            change: None,
            change_ids: Vec::new(),
            partial_picture: Arc::default(),
            last_request: HashMap::new(),
            input_owner: None,
            left_down: false,
            drag_targets: HashMap::new(),
            input_denials: InputDenials::default(),
            window_monitors: WindowMonitors::new(),
            window_hwnds: HashMap::new(),
            next_window: 0,
            codec_feedback: Default::default(),
            host_view_only_cap: false,
            control_requested: false,
            view_probe: false,
            last_pointer_ping: None,
        }
    }

    /// Ask a host that did not report its view mode to confirm control, so that
    /// its refusal corrects the mode shown. Hosts from before v1.3 have no
    /// view-only credential and would accept anything, so they are not asked.
    pub(crate) fn probe_control(&mut self) -> R<()> {
        if self.info.view_only
            || self.info.privacy_paused
            || !self
                .info
                .capabilities
                .iter()
                .any(|c| c == tailnet_desk_protocol::EXT_AUTH_TOTP_OTC)
        {
            return Ok(());
        }
        self.send(WireMessage::SessionControl(ControlCommand::SetViewOnly {
            view_only: false,
        }))?;
        self.control_requested = true;
        self.view_probe = true;
        Ok(())
    }

    pub(crate) fn notify_display(&self) {
        self.display_sync
            .send_modify(|version| *version = version.wrapping_add(1));
    }

    pub(crate) fn has_live_or_pending_window(&self) -> bool {
        !self.window_monitors.is_empty()
            || self
                .awaiting_initial_window_until
                .is_some_and(|deadline| Instant::now() < deadline)
    }

    pub(crate) fn begin_change(&mut self, ids: &[u32], reply: ChangeReply) {
        self.change_ids = ids.to_vec();
        self.change = Some(reply);
    }

    pub(crate) fn take_change(&mut self) -> Option<ChangeReply> {
        self.change_ids.clear();
        self.change.take()
    }

    pub(crate) fn clear_stale_monitor_replies(&mut self) {
        self.stale_monitor_replies = 0;
        self.stale_monitor_replies_until = None;
    }

    pub(crate) fn prune_stale_monitor_replies(&mut self) {
        if self.stale_monitor_replies > 0
            && self
                .stale_monitor_replies_until
                .is_none_or(|until| Instant::now() >= until)
        {
            self.clear_stale_monitor_replies();
        }
    }

    pub(crate) fn consume_stale_monitor_reply(&mut self) {
        self.stale_monitor_replies = self.stale_monitor_replies.saturating_sub(1);
        if self.stale_monitor_replies == 0 {
            self.stale_monitor_replies_until = None;
        }
    }

    pub fn reset_display(&mut self) {
        self.motion.take();
        self.window_moves.revoke();
        self.streams.clear();
        self.clear_input_owner();
        self.drag_targets.clear();
        self.last_request.clear();
        if let Some(tx) = self.take_change() {
            // Commands already queued for capture can still apply after the epoch ACK.
            self.prune_stale_monitor_replies();
            self.stale_monitor_replies = self.stale_monitor_replies.saturating_add(1);
            self.stale_monitor_replies_until = Some(Instant::now() + STALE_MONITOR_REPLY_TTL);
            let _ = tx.send(Err(ChangeError::LayoutChanged));
        }
    }
    pub(crate) fn viewer_desktop(
        &mut self,
        desktop: DesktopKind,
        controllable: bool,
        blocked: bool,
    ) {
        let changed = self.info.active_desktop != desktop;
        self.info.active_desktop = desktop;
        if !controllable || blocked || desktop != DesktopKind::Default {
            self.window_moves.revoke();
        }
        if blocked && !self.info.uipi_blocked {
            // Same-epoch elevation skips reset_display. Disarm the drag now,
            // but keep the owner eligible to send its release-all cleanup.
            self.motion.take();
            self.left_down = false;
        }
        self.info.uipi_blocked = blocked;
        self.winlogon_control = desktop == DesktopKind::Winlogon && controllable && !blocked;
        // An elevated window on the normal desktop blocks input and nothing else.
        self.desktop_held.set(match desktop {
            DesktopKind::Default => !controllable && !blocked,
            _ => !self.winlogon_control,
        });
        if changed || self.desktop_held.get() {
            self.leave_desktop();
        }
        self.info.display_state =
            if desktop == DesktopKind::Default && !blocked && self.info.monitors.is_empty() {
                // The host cannot be controlled only because it has no screen. A virtual
                // display can still be added, so this is not a held desktop.
                "waitingDisplay"
            } else if self.desktop_held.get() {
                "desktopHeld"
            } else {
                "ready"
            }
            .into();
        if desktop != DesktopKind::Default {
            self.info.can_add_virtual_display = false;
            self.info.can_remove_virtual_display = false;
            self.info.vdd_unavailable_reason = Some("policyDisabled".into());
            self.vdd_request.take();
        }
    }

    pub fn allows_input(&self) -> bool {
        !self.info.privacy_paused
            && !self.desktop_held.get()
            && !self.info.uipi_blocked
            && self.info.display_state == "ready"
            && (self.info.active_desktop == DesktopKind::Default
                || (self.info.active_desktop == DesktopKind::Winlogon && self.winlogon_control))
            && !self.info.view_only
    }
    /// The desktop itself changed or was taken away. Work that started before must stop.
    pub(crate) fn leave_desktop(&mut self) {
        self.desktop_generation += 1;
        self.layout_pause = false;
    }
    /// Input waits until the new layout is acknowledged.
    pub(crate) fn pause_for_layout(&mut self) {
        self.layout_pause |= !self.desktop_held.get();
        self.desktop_held.set(true);
    }
    pub fn revoke_clipboard(&mut self) {
        self.clipboard_pull = None;
        self.clipboard_epoch = self.clipboard_epoch.wrapping_add(1);
        if matches!(
            self.clipboard_screen,
            crate::clipboard::Screen::FirstDefault(_)
        ) {
            self.clipboard_screen = crate::clipboard::Screen::Announced;
        }
    }

    pub(crate) fn set_window_hwnd(&mut self, label: &str, hwnd: usize) {
        if hwnd != 0 && self.window_monitors.contains_key(label) {
            self.window_hwnds.insert(label.to_owned(), hwnd);
        }
    }

    pub(crate) fn is_foreground(&self) -> bool {
        self.window_hwnds.iter().any(|(label, &hwnd)| {
            self.window_monitors.contains_key(label) && crate::focus::hwnd_is_foreground(hwnd)
        })
    }

    /// Invalidates automatic viewer clipboard sync when focus leaves all viewer
    /// windows of this session (for example, to a local browser or password manager).
    pub(crate) fn note_focus_lost(&mut self) {
        if !self.is_foreground() {
            self.clipboard_focus_epoch = self.clipboard_focus_epoch.wrapping_add(1);
            self.clipboard_sent.clear_pending_due();
        }
    }
    pub fn send(&self, msg: WireMessage) -> R<()> {
        self.sender
            .as_ref()
            .ok_or("Session unavailable")?
            .try_send(msg)
            .map_err(|_| "Session unavailable or busy".into())
    }
    pub fn multi(&self) -> bool {
        self.info
            .capabilities
            .iter()
            .any(|s| s == tailnet_desk_protocol::EXT_MULTI_MONITOR_STREAM)
    }
    pub fn validate_ids(&self, ids: &[u32]) -> R<()> {
        if ids.is_empty()
            || ids.len() > tailnet_desk_protocol::MAX_ACTIVE_MONITORS
            || (ids.len() > 1 && !self.multi())
            || ids.iter().enumerate().any(|(index, id)| {
                ids[..index].contains(id) || !self.info.monitors.iter().any(|m| m.id == *id)
            })
        {
            return Err("Invalid or unsupported monitor selection".into());
        }
        Ok(())
    }
    pub(crate) fn record_subscription(&mut self) {
        if self.subscription_times.len() == 4 {
            self.subscription_times.pop_front();
        }
        self.subscription_times.push_back(Instant::now());
    }

    pub(crate) fn subscription_deadline(&self) -> Option<Instant> {
        if self.subscription_times.len() < 4 {
            return None;
        }
        self.subscription_times
            .front()
            .map(|t| *t + Duration::from_secs(1))
    }

    pub fn apply_subscription(&mut self, ids: Vec<u32>) -> R<()> {
        self.validate_ids(&ids)?;
        self.reset_video_rates();
        self.last_request.retain(|mid, _| ids.contains(mid));
        self.streams.retain(|mid, _| ids.contains(mid));
        self.info.active_monitor_id = ids[0];
        self.subscribed = ids;
        Ok(())
    }
    #[cfg(test)]
    pub fn queue_frame(&mut self, mid: u32, seq: u64, key: bool, data: Vec<u8>) -> R<bool> {
        self.queue_received(mid, seq, key, data, Instant::now())
    }

    // Reject unusable frames before copying a reassembled viewer payload.
    pub(crate) fn admit_frame(
        &mut self,
        frame: &tailnet_desk_protocol::EncodedFrame,
        received: Instant,
    ) -> R<bool> {
        let (accepted, _) = self.queue_stream(
            frame.monitor_id,
            frame.sequence,
            frame.is_keyframe,
            received,
            FrameStage::BeforeCopy(frame.payload.len()),
            pressure(),
        )?;
        Ok(accepted)
    }

    // A missed allocation loses the reference chain, not the connection.
    // The regular retry tick asks for a new base once critical pressure lifts.
    pub(crate) fn video_allocation_failed(&mut self, monitor: Option<u32>) -> R<()> {
        for &mid in &self.subscribed {
            if monitor.is_some_and(|id| id != mid) {
                continue;
            }
            let mut stream = self
                .streams
                .entry(mid)
                .or_default()
                .lock()
                .map_err(|_| "Frame queue unavailable")?;
            stream.discard();
            stream.waiting = Some(FrameWait::Allocation);
        }
        Ok(())
    }

    // Keep dependent deltas in order. Only a keyframe can supersede the queue.
    #[cfg(test)]
    pub(crate) fn queue_received(
        &mut self,
        mid: u32,
        seq: u64,
        key: bool,
        data: Vec<u8>,
        received: Instant,
    ) -> R<bool> {
        let (queued, _) = self.queue_stream(
            mid,
            seq,
            key,
            received,
            FrameStage::Ready {
                data,
                notify: false,
            },
            pressure(),
        )?;
        Ok(queued)
    }

    // Queue the frame and claim the monitor's unread `frame-ready` notification
    // under the same state and stream locks to avoid a second lock round-trip.
    pub(crate) fn queue_received_and_claim_notify(
        &mut self,
        mid: u32,
        seq: u64,
        key: bool,
        data: Vec<u8>,
        received: Instant,
    ) -> R<Option<(String, FrameNotifyClaim)>> {
        let (_, notify) = self.queue_stream(
            mid,
            seq,
            key,
            received,
            FrameStage::Ready { data, notify: true },
            pressure(),
        )?;
        Ok(notify)
    }

    // The state lock is released for the copy. Check visibility, continuity
    // and capacity at both ends, including a minimize or owner change in between.
    fn queue_stream(
        &mut self,
        mid: u32,
        seq: u64,
        key: bool,
        received: Instant,
        stage: FrameStage,
        level: Pressure,
    ) -> R<(bool, Option<(String, FrameNotifyClaim)>)> {
        let open = self.info.open_monitor_ids.contains(&mid);
        let queue = self.streams.entry(mid).or_default().clone();
        let mut stream = queue.lock().map_err(|_| "Frame queue unavailable")?;
        let bytes = match &stage {
            FrameStage::BeforeCopy(bytes) => {
                // Measure once, even for a complete picture that is then dropped.
                if let Some(scope) = self.video_rate_scope(mid) {
                    stream
                        .video_rate
                        .observe(scope, received.into_std(), *bytes);
                }
                *bytes
            }
            FrameStage::Ready { data, .. } => data.capacity(),
        };
        if open && (self.monitor_minimized(mid) || stream.idle()) {
            stream.discard();
            return Ok((false, None));
        }
        if key {
            // Make room before a second full-sized allocation under pressure.
            if level.is_low() || matches!(stage, FrameStage::Ready { .. }) {
                stream.clear_pending();
            }
        } else if !open {
            // Keep the initial picture for the window under construction.
            stream.waiting.get_or_insert(FrameWait::Keyframe);
            return Ok((false, None));
        } else if stream.waiting.is_some() {
            return Ok((false, None));
        } else if !stream.accepts_delta(self.multi(), seq) {
            stream.discard();
            drop(stream);
            self.request_keyframe(mid);
            return Ok((false, None));
        } else {
            let limit = stream.byte_limit(level);
            if stream.pending_bytes.saturating_add(bytes) > limit {
                // Let the reader finish the decodable prefix before requesting
                // another large keyframe. Later deltas cannot bridge this gap.
                stream.trim_backlog(limit);
                stream.waiting = Some(FrameWait::Drain);
                return Ok((false, None));
            }
        }
        let FrameStage::Ready { data, notify } = stage else {
            return Ok((true, None));
        };
        stream.waiting = None;
        stream.last = Some(seq);
        stream.push(QueuedFrame { received, data });
        let claim = if notify && open && !stream.notified {
            self.owner(mid).map(|label| {
                stream.notified = true;
                (label.to_owned(), FrameNotifyClaim(Arc::downgrade(&queue)))
            })
        } else {
            None
        };
        Ok((true, claim))
    }

    fn request_keyframe(&mut self, mid: u32) -> bool {
        if self.viewer_quality.asleep() || !self.viewer_media_ready() {
            return false;
        }
        if self
            .last_request
            .get(&mid)
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
            && self
                .send(WireMessage::SessionControl(ControlCommand::RequestKeyframe))
                .is_ok()
        {
            self.last_request.insert(mid, Instant::now());
            return true;
        }
        false
    }

    fn retry_stream_keyframes(&mut self, level: Pressure) {
        let mut sent = false;
        for i in 0..self.subscribed.len() {
            let mid = self.subscribed[i];
            if !self.info.open_monitor_ids.contains(&mid) {
                continue;
            }
            let minimized = self.monitor_minimized(mid);
            if self.streams.get(&mid).is_some_and(|queue| {
                queue
                    .lock()
                    .is_ok_and(|mut s| s.retry_due(level, minimized))
            }) {
                // A single wire request refreshes the entire subscription.
                if sent {
                    self.last_request.insert(mid, Instant::now());
                } else {
                    sent = self.request_keyframe(mid);
                }
            }
        }
    }

    pub(crate) fn request_recovery(&mut self) -> bool {
        let Some(request) = self.request_reconnect.take() else {
            return false;
        };
        if request.send(()).is_err() {
            return false;
        }
        // The supervisor closes channels after observing the request.
        // Closing here could make viewer_write win the select instead.
        self.reset_viewer_link();
        self.info.state = "reconnecting".into();
        self.clear_input_owner();
        self.motion.take();
        true
    }

    pub(crate) fn suspend_viewer(&mut self, attempt: u8) {
        // The new connection replays requested quality. Only native observations survive.
        self.reset_viewer_link();
        self.window_moves.revoke();
        self.display_requests.clear();
        self.restore_subscription = false;
        self.remember.cancel_offer();
        self.info.state = if attempt == 0 {
            "disconnected"
        } else {
            "reconnecting"
        }
        .into();
        self.info.reconnect_attempt = attempt;
        self.info.reconnect_max = crate::transport::RECONNECT_MAX;
        self.info.reconnect_reason = None;
        self.sender.take();
        self.motion.take();
        self.clipboard.take();
        self.clipboard_sent.connection_lost();
        self.clipboard_pull = None;
        self.request_reconnect.take();
        self.vdd_request.take();
        self.clear_input_owner();
        self.drag_targets.clear();
        self.streams.clear();
        self.subscribed.clear();
        self.last_request.clear();
        self.first_video_received = false;
        self.display_acked_epoch = 0;
        self.clear_stale_monitor_replies();
        // Monitor IDs may be remapped by the resume; the HEVC lock is replayed instead.
        self.codec_feedback.clear();
        if let Some(change) = self.take_change() {
            let _ = change.send(Err(ChangeError::Interrupted));
        }
        self.notify_display();
    }
    pub fn allocate_window(&mut self) -> R<String> {
        let index = self.next_window;
        self.next_window = index.checked_add(1).ok_or("Window index exhausted")?;
        Ok(viewer_label(&self.info.session_id, index))
    }
    pub fn owner(&self, mid: u32) -> Option<&str> {
        self.window_monitors
            .iter()
            .find_map(|(label, ids)| ids.contains(&mid).then_some(label.as_str()))
    }
    pub fn install_windows(&mut self, windows: WindowMonitors, ids: Vec<u32>) {
        for mid in &self.info.open_monitor_ids {
            if !ids.contains(mid) {
                self.streams.remove(mid);
                self.last_request.remove(mid);
            }
        }
        // A different consumer has no reference frame for the previous window's deltas.
        for (label, monitors) in &windows {
            for &mid in monitors {
                let owner = self.owner(mid);
                if owner.is_none() {
                    // The idle period starts when a window first takes the queue.
                    if let Some(Ok(mut queue)) = self.streams.get(&mid).map(|q| q.lock()) {
                        queue.last_polled = Instant::now();
                        queue.video_rate = Default::default();
                    }
                } else if owner != Some(label.as_str()) {
                    self.last_request.remove(&mid);
                    self.streams.insert(
                        mid,
                        Arc::new(Mutex::new(FrameQueue {
                            waiting: Some(FrameWait::Keyframe),
                            ..Default::default()
                        })),
                    );
                }
            }
        }
        if !windows.is_empty() {
            self.awaiting_initial_window_until = None;
        }
        self.retain_drag_targets(&windows);
        self.window_monitors = windows;
        self.window_hwnds
            .retain(|label, _| self.window_monitors.contains_key(label));
        self.info.open_monitor_ids = ids;
        if let Some(&first) = self.info.open_monitor_ids.first() {
            self.info.active_monitor_id = first;
        }
        self.windows_changed();
        self.retry_stream_keyframes(pressure());
    }
    fn clear_input_owner(&mut self) {
        self.input_owner = None;
        self.left_down = false;
    }

    fn ready_for_input(&mut self, label: &str) -> R<bool> {
        let ids = self.window_monitors.get(label).ok_or("Wrong viewer")?;
        if self.info.state != "connected" {
            return denied(&mut self.input_denials.disconnected, "disconnected");
        }
        if !self.allows_input() {
            return denied(&mut self.input_denials.permission, "permission");
        }
        if ids.is_empty() || !ids.iter().all(|mid| self.subscribed.contains(mid)) {
            return denied(&mut self.input_denials.subscription, "subscription");
        }
        if self.change.is_some() {
            return denied(&mut self.input_denials.pending, "pending");
        }
        Ok(true)
    }

    pub fn send_input(&mut self, event: InputEvent) -> R<()> {
        // A positioned click or wheel has its own FIFO pair in viewer_input_with.
        if matches!(event, InputEvent::MouseMove { .. }) {
            if self.sender.as_ref().is_none_or(mpsc::Sender::is_closed) {
                return Err("Session unavailable".into());
            }
            self.motion.update(event);
            return Ok(());
        }
        // Standalone pointer actions must follow the latest point. Only a
        // button release may use the last slot without its position.
        if matches!(
            event,
            InputEvent::MouseButton { .. } | InputEvent::MouseWheel { .. }
        ) {
            if let (Some(point), Some(tx)) = (self.motion.take(), &self.sender) {
                if let Ok(permits) = tx.try_reserve_many(2) {
                    for (permit, input) in permits.zip([point, event]) {
                        permit.send(WireMessage::Input(input));
                    }
                    return Ok(());
                }
                if !matches!(event, InputEvent::MouseButton { pressed: false, .. }) {
                    self.motion.update(point);
                    return Err("Session unavailable or busy".into());
                }
            }
        }
        let must_deliver = matches!(
            event,
            InputEvent::ReleaseAllKeys
                | InputEvent::Key { pressed: false, .. }
                | InputEvent::Key {
                    scancode: 0x2a | 0x36 | 0x1d | 0x38 | 0x5b | 0x5c,
                    ..
                }
                | InputEvent::UnicodeChar { pressed: false, .. }
                | InputEvent::MouseButton { pressed: false, .. }
        );
        let reset = event == InputEvent::ReleaseAllKeys;
        if reset {
            self.motion.take();
        }
        let result = self.send(WireMessage::Input(event));
        if reset {
            self.clear_input_owner();
        }
        // Never continue sending bare keys after a lost modifier. Retire this
        // socket without signalling a user close to the resume supervisor.
        if result.is_err()
            && must_deliver
            && self.info.state == "connected"
            && !self.request_recovery()
        {
            // Legacy hosts cannot resume. Force held input to unwind.
            self.sender.take();
            self.stop.take();
        }
        result
    }
    pub fn release_owner(&mut self, label: &str) -> R<bool> {
        if self.input_owner.as_deref() != Some(label) {
            return Ok(false);
        }
        self.send_input(InputEvent::ReleaseAllKeys)?;
        Ok(true)
    }
    #[cfg(test)]
    fn poll(&self, mid: u32) -> Vec<u8> {
        self.streams
            .get(&mid)
            .map(|q| q.lock().unwrap().pop(mid))
            .unwrap_or_default()
    }
}

/// Security settings of the in-app fallback host. A running service keeps and
/// reports its own copy in `HostSnapshot`, so this is ignored while it owns hosting.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LocalHostSecurity {
    pub auto_lock_on_disconnect: bool,
    pub host_disarm_at_unix: Option<u64>,
    pub allow_ghost_pointer: bool,
    pub totp_status: Option<TotpStatus>,
    /// Expiry of each issued code, so the count stays right as they lapse.
    pub one_time_code_expiries: Vec<u64>,
    /// A failed change lost the remembered devices, and none has signed in since.
    pub reauthorize_devices: bool,
}

impl Default for LocalHostSecurity {
    fn default() -> Self {
        Self {
            auto_lock_on_disconnect: false,
            host_disarm_at_unix: None,
            allow_ghost_pointer: true,
            totp_status: None,
            one_time_code_expiries: Vec::new(),
            reauthorize_devices: false,
        }
    }
}

impl LocalHostSecurity {
    fn active_one_time_codes(&self, now: u64) -> u32 {
        let active = self
            .one_time_code_expiries
            .iter()
            .filter(|expiry| **expiry > now)
            .count();
        u32::try_from(active).unwrap_or(u32::MAX)
    }
}

/// Minimum spacing of outbound pointer pings. The host enforces its own limit.
const POINTER_PING_INTERVAL: Duration = Duration::from_millis(40);
pub(crate) const POINTER_PING_MAX: u16 = 10_000;

/// So many misses in a row are shown. One or two are nothing to worry about.
pub(crate) const UNREAD_LIMIT: u8 = 3;

type HostSession = Session;
type ViewerSession = Session;
pub(crate) struct Inner {
    run: String,
    pub(crate) shutting_down: bool,
    pub host_generation: u64,
    pub pin_generation: u64,
    /// Bumped by each request to set or remove the PIN, so the latest one wins.
    pin_request: u64,
    pub host: Option<Host>,
    pub service_host: Option<crate::host::bridge::Snapshot>,
    /// Opaque service ID and whether the launcher displayed it. No filenames.
    pub service_receipts: VecDeque<(String, bool)>,
    /// Requests to connect that were answered, but nobody knows whether that arrived.
    pub unconfirmed_answers: std::collections::HashSet<String>,
    /// How often in a row nobody could tell whether the service has a session, up to
    /// [`UNREAD_LIMIT`].
    pub unread: u8,
    /// What Windows said about the service before the last look at it, see
    /// [`crate::host::bridge::service_runs`]. `None` as well before the first look.
    pub service_runs: Option<bool>,
    /// This app runs as an administrator, so the service takes all of its changes.
    pub(crate) elevated: bool,
    /// Resumes of sharing that wait for their answer. Until then nobody knows whether the pause
    /// still lasts.
    pub(crate) resuming: usize,
    /// The last changes of the loupe, newest first: the revision of each, and the shape, size
    /// and zoom before it.
    pub(crate) loupe_before: Vec<(u64, String, String, f32)>,
    pub local_tailscale_unattended: TailscaleUnattendedState,
    pub local_tailscale_unattended_at: Option<std::time::Instant>,
    pub firewall: Option<Scope>,
    /// True when `firewall` covers the current `tailnet-desk-svc.exe` listener (false for
    /// legacy `tailnet-desk.exe` rules that are only kept visible for revocation/migration).
    pub firewall_covers_service: bool,
    pub credential: Option<(Scope, Arc<PinCredential>)>,
    pending: Vec<Pending>,
    attempt: Option<String>,
    pub(crate) incoming: Option<HostSession>,
    pub(crate) resume: Option<resume::ResumeTicket>,
    pub active_viewer: Option<String>,
    outgoing: HashMap<String, PendingViewer>,
    pub viewers: HashMap<String, ViewerSession>,
    pub prefs: UiPreferencesDto,
    pub(crate) local_security: LocalHostSecurity,
    /// Bumped on every change of the disarm time so that an older timer stands down.
    pub(crate) disarm_generation: u64,
    /// Makes the name of a state from what belongs to it.
    state_key: std::hash::RandomState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DisarmAction {
    /// Generation changed, shutting down, service owns hosting, or deadline no longer due.
    Skip,
    /// A live "connected" host session is active; keep waiting until it ends.
    Defer,
    /// Host is already disabled; clear the saved disarm time.
    AlreadyDisabled,
    /// Host was enabled and has now been stopped atomically under the state lock.
    Stopped,
}

impl Inner {
    /// Whether the scheduled disarm deadline has arrived (or the clock is unreadable).
    pub(crate) fn disarming(&self) -> bool {
        self.disarming_at(now_unix().unwrap_or(u64::MAX))
    }

    pub(crate) fn disarming_at(&self, now: u64) -> bool {
        self.local_security
            .host_disarm_at_unix
            .is_some_and(|at| now >= at)
    }

    /// Only an actively connected local host session defers scheduled disarm;
    /// a `"reconnecting"` resume grace slot must never extend hosting past the deadline.
    pub(crate) fn has_connected_host_session(&self) -> bool {
        self.incoming
            .as_ref()
            .is_some_and(|s| s.info.state == "connected")
    }

    /// Atomically verify disarm preconditions and stop the local host under the
    /// state lock so a live `"connected"` session cannot race `disarm()`.
    pub(crate) fn try_begin_disarm(
        &mut self,
        generation: u64,
        now: u64,
    ) -> (DisarmAction, Option<SessionInfoDto>) {
        if self.shutting_down
            || self.disarm_generation != generation
            || self.service_host.is_some()
            || !self.disarming_at(now)
        {
            return (DisarmAction::Skip, None);
        }
        if self.has_connected_host_session() {
            return (DisarmAction::Defer, None);
        }
        let dropped = self
            .incoming
            .as_ref()
            .filter(|s| s.info.state == "reconnecting")
            .map(|s| {
                let mut info = s.info.clone();
                info.state = "disconnected".into();
                info
            });
        // This also supersedes hosting that is still starting.
        self.host_generation += 1;
        if self.host.is_some() {
            self.stop_host_by(Ending::Unattended);
            (DisarmAction::Stopped, dropped)
        } else {
            self.invalidate_resume(Ending::Unattended);
            (DisarmAction::AlreadyDisabled, dropped)
        }
    }

    /// Atomically update a local host session's `view_only` state under the
    /// state lock, rechecking any view-only cap so `SetViewOnly { view_only: false }`
    /// cannot race `enforce_peer_view_only`.
    pub(crate) fn update_host_view_only(
        &mut self,
        id: &str,
        view_only: bool,
        view_only_capped: impl FnOnce() -> bool,
    ) -> R<Option<SessionInfoDto>> {
        let session = self.session(id)?;
        if !view_only
            && (session.host_view_only_cap || session.devices.view_only() || view_only_capped())
        {
            return Ok(None);
        }
        if session.info.view_only != view_only {
            session.revoke_clipboard();
        }
        if view_only {
            session.host_display.disable("viewOnly");
            session.info.host_curtain_active = false;
        }
        session.info.view_only = view_only;
        let info = session.info.clone();
        self.ticket_view(id, view_only);
        Ok(Some(info))
    }

    pub(crate) fn activate_viewer(&mut self, id: &str) {
        if self.active_viewer.as_deref() == Some(id) {
            return;
        }
        // A switch away and back can happen between two clipboard polls.
        if let Some(previous) = self
            .active_viewer
            .as_ref()
            .and_then(|old| self.viewers.get_mut(old))
        {
            previous.revoke_clipboard();
        }
        if let Some(next) = self.viewers.get_mut(id) {
            next.revoke_clipboard();
        }
        self.active_viewer = Some(id.to_owned());
    }

    pub(crate) fn viewer_preference_update(
        &self,
        label: &str,
        update: impl FnOnce(&mut UiPreferencesDto),
    ) -> R<UiPreferencesDto> {
        if label != "main"
            && !self
                .viewers
                .values()
                .any(|v| v.window_monitors.contains_key(label))
        {
            return Err("Wrong viewer".into());
        }
        let mut prefs = self.prefs.clone();
        update(&mut prefs);
        Ok(prefs)
    }

    pub(crate) fn commit_preferences(&mut self, prefs: &UiPreferencesDto) -> UiPreferencesDto {
        if self.prefs.minimize_power_save != prefs.minimize_power_save {
            for viewer in self.viewers.values_mut() {
                viewer.configure_viewer_savings(prefs.minimize_power_save);
            }
        }
        if self.prefs.share_clipboard_to_viewer && !prefs.share_clipboard_to_viewer {
            if let Some(host) = self.incoming.as_mut() {
                host.revoke_clipboard();
            }
        }
        if self.prefs.clipboard_auto_sync && !prefs.clipboard_auto_sync {
            for viewer in self.viewers.values_mut() {
                viewer.clipboard_auto_sync = Some(false);
                viewer.revoke_clipboard();
            }
        }
        if let Some(host) = self.incoming.as_mut() {
            host.set_curtain_permission(prefs.allow_host_curtain);
        }
        crate::viewer::magnet::set_enabled(prefs.magnetic_snap);
        let revision = self.prefs.revision + 1;
        let loupe =
            |p: &UiPreferencesDto| (p.loupe_shape.clone(), p.loupe_size.clone(), p.loupe_zoom);
        let (shape, size, zoom) = loupe(&self.prefs);
        if (shape.clone(), size.clone(), zoom) != loupe(prefs) {
            self.loupe_before.truncate(LOUPE_HISTORY);
            self.loupe_before.insert(0, (revision, shape, size, zoom));
        }
        self.prefs.clone_from(prefs);
        self.prefs.revision = revision;
        // Any listeners must only see global settings. Paths stay on main IPC.
        let mut public = self.prefs.clone();
        public.file_receive_dir = None;
        public
    }

    pub(crate) fn host_session(&self) -> Option<&SessionInfoDto> {
        self.incoming.as_ref().map(|s| &s.info)
    }

    pub fn window_preferences(&self, label: &str) -> UiPreferencesDto {
        let mut prefs = self.prefs.clone();
        if label != "main" {
            prefs.file_receive_dir = None;
        }
        if let Some(enabled) = self
            .viewers
            .values()
            .find(|s| s.window_monitors.contains_key(label))
            .and_then(|s| s.clipboard_auto_sync)
        {
            prefs.clipboard_auto_sync = enabled;
        }
        prefs
    }
    pub fn viewer(&self, id: &str) -> R<&Session> {
        self.viewers
            .get(id)
            .ok_or_else(|| "Unknown viewer session".into())
    }
    pub fn check_viewer(&self, label: &str, id: &str) -> R<Vec<u32>> {
        self.viewer(id)?
            .window_monitors
            .get(label)
            .cloned()
            .ok_or_else(|| "Wrong viewer".into())
    }
    pub fn validate_windows(&self, id: &str, windows: &WindowMonitors) -> R<Vec<u32>> {
        let session = self.viewer(id)?;
        let others: usize = self
            .viewers
            .iter()
            .filter(|(key, _)| key.as_str() != id)
            .map(|(_, s)| s.window_monitors.len())
            .sum();
        if others + windows.len() > MAX_WINDOWS {
            return Err("At most six viewer windows".into());
        }
        if session.info.monitors.is_empty()
            && windows.len() == 1
            && windows.values().all(Vec::is_empty)
        {
            return Ok(vec![]);
        }
        let mut ordered: Vec<_> = windows.iter().collect();
        ordered.sort_unstable_by_key(|(label, _)| {
            label
                .rsplit_once("-w")
                .and_then(|(_, suffix)| suffix.parse::<u32>().ok())
        });
        let mut ids = Vec::new();
        for (_, window) in ordered {
            session.validate_ids(window)?;
            ids.extend_from_slice(window);
        }
        // The same validation on the union rejects overlap and legacy multi-window layouts.
        session.validate_ids(&ids)?;
        Ok(ids)
    }
    pub fn detach(&mut self, id: &str, label: &str) -> Option<SessionInfoDto> {
        let s = self.viewers.get_mut(id)?;
        let removed = s.window_monitors.remove(label)?;
        s.window_hwnds.remove(label);
        s.forget_drag_target(label);
        s.windows_changed();
        s.info.open_monitor_ids.retain(|mid| !removed.contains(mid));
        if let Some(&first) = s.info.open_monitor_ids.first() {
            s.info.active_monitor_id = first;
        }
        for mid in removed {
            s.last_request.remove(&mid);
            s.streams.remove(&mid);
        }
        Some(s.info.clone())
    }
    fn id(&self) -> String {
        format!("{}-{}", self.run, random_id())
    }
    pub(crate) fn firewall_active_for(&self, enabled: bool, bind_ip: Option<&str>) -> bool {
        self.firewall.as_ref().is_some_and(|fw| {
            !enabled
                || (self.firewall_covers_service
                    && bind_ip.is_none_or(|ip| ip == fw.ip.to_string()))
        })
    }
    /// The session on show is only the last known one: the service could not be read for a
    /// while, or not after a request. The in-app host always knows its session.
    pub(crate) fn connection_unchecked(&self) -> bool {
        self.unread >= UNREAD_LIMIT && self.host.is_none()
    }

    pub fn config(&self) -> HostConfigDto {
        let connection_unchecked = self.connection_unchecked();
        if let Some(snapshot) = &self.service_host {
            let mut config = snapshot.config.clone();
            config.connection_unchecked = connection_unchecked;
            config.options_need_confirmation = config.settings_scope.is_admin() && !self.elevated;
            config.maybe_connected =
                connection_unchecked && config.enabled && snapshot.session.is_none();
            if connection_unchecked {
                config.not_receiving = None;
            }
            config.firewall_rule_active =
                self.firewall_active_for(config.enabled, config.bind_ip.as_deref());
            config.firewall_rule_exists = self.firewall.is_some();
            if config.service_state().is_none() {
                // An older service does not tell these four.
                config.show_preferences(&self.prefs);
            }
            return config;
        }
        let enabled = self.host.is_some();
        let bind_ip = self.host.as_ref().map(|h| h.scope.ip.to_string());
        // Owned firewall rules target tailnet-desk-svc.exe and never cover the in-app
        // listener, while a leftover rule stays visible and revocable when hosting is off.
        let firewall_rule_active = !enabled && self.firewall.is_some();
        let passed = self.disarming();
        let mut config = HostConfigDto {
            enabled,
            bind_ip,
            port: DEFAULT_PORT,
            require_approval_popup: self.credential.is_none(),
            auth_modes: if self.credential.is_some() {
                vec![AuthMode::HostApprovalPopup, AuthMode::UnattendedPin]
            } else {
                vec![AuthMode::HostApprovalPopup]
            },
            unattended_pin_configured: self.credential.is_some(),
            host_fingerprint_sha256: self.host.as_ref().map(|h| h.fingerprint.clone()),
            firewall_rule_active,
            firewall_rule_exists: self.firewall.is_some(),
            uac_control_ready: false,
            allow_uac_control: false,
            allow_host_curtain: self.prefs.allow_host_curtain,
            allow_hevc: false,
            recovery: tailnet_desk_protocol::HostRecovery {
                reauthorize_devices: self.local_security.reauthorize_devices,
                ..Default::default()
            },
            pre_login_access_enabled: false,
            settings_scope: HostSettingsScope::User,
            tailscale_unattended: self.local_tailscale_unattended,
            auto_lock_on_disconnect: self.local_security.auto_lock_on_disconnect,
            // Hosting would not start with a time that has passed.
            host_disarm_at_unix: (self.local_security.host_disarm_at_unix)
                .filter(|_| enabled || !passed),
            allow_ghost_pointer: self.local_security.allow_ghost_pointer,
            totp_status: self.local_security.totp_status.clone(),
            one_time_code_count: self
                .local_security
                .active_one_time_codes(now_unix().unwrap_or(u64::MAX)),
            settings_access: None,
            connection_unchecked,
            maybe_connected: connection_unchecked,
            not_receiving: self.host.as_ref().and_then(|h| h.not_receiving),
            share_clipboard_to_viewer: false,
            auto_create_vdd_on_headless: false,
            allow_remote_vdd_control: false,
            cleanup_temp_vdd_on_disconnect: false,
            options_need_confirmation: false,
            checked_host_options: false,
            state: String::new(),
        };
        config.show_preferences(&self.prefs);
        let passed = enabled && passed;
        let parts = format!("{enabled} {passed} {:?}", config.options());
        config.state = format!("a{}", self.state_key.hash_one(parts));
        config
    }

    /// `shown` is the [`HostConfigDto::state`] that the user saw when turning hosting on.
    pub(crate) fn still_shown(&self, shown: Option<&str>) -> R<()> {
        if shown == Some(self.config().state.as_str()) {
            return Ok(());
        }
        Err(crate::host::bridge::STATE_CHANGED.into())
    }

    pub(crate) fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// The unattended sign-in policy changed. Handshakes and recovery tickets
    /// that observed the old one must not complete, exactly as after a PIN change.
    pub(crate) fn unattended_policy_changed(&mut self) {
        self.pin_generation += 1;
        self.invalidate_resume(Ending::Operator);
    }
    pub fn session(&mut self, id: &str) -> R<&mut Session> {
        self.viewers
            .get_mut(id)
            .or(self.incoming.as_mut())
            .filter(|s| s.info.session_id == id)
            .ok_or_else(|| "Unknown session".into())
    }
    fn expire(&mut self) {
        let now = Instant::now();
        let unix = now_unix().unwrap_or(u64::MAX);
        let host = self.host.as_ref().map(|h| h.generation);
        let (over, open): (Vec<_>, Vec<_>) = self.pending.drain(..).partition(|p| {
            p.deadline <= now
                || p.peer.is_expired(unix)
                || p.reply.is_closed()
                || host != Some(p.generation)
        });
        self.pending = open;
        for p in over.into_iter().filter(|p| host == Some(p.generation)) {
            let _ = p.reply.send(ApprovalReply::TimedOut);
        }
    }
    fn invalidate_resume(&mut self, ending: Ending) {
        let ticket = self.resume.take();
        if self
            .host_session()
            .is_some_and(|v| v.state == "reconnecting")
        {
            let Some(session) = self.incoming.take() else {
                return;
            };
            let ended = ticket
                .and_then(resume::ResumeTicket::into_ended)
                .or(session.resume_ended);
            if let Some(ended) = ended {
                resume::EndedWait::report(ended, session.info, ending);
            }
        }
    }
    pub fn stop_host(&mut self) {
        self.stop_host_by(Ending::Operator);
    }
    fn stop_host_by(&mut self, ending: Ending) {
        self.invalidate_resume(ending);
        // Revoke synchronously, before cancellation reaches the listener task. That one
        // restores the display modes: the driver can be busy, and this holds the state.
        if let Some(session) = self.incoming.as_mut() {
            session.host_display.uncover();
            session.info.host_curtain_active = false;
            session.revoke_clipboard();
            session.stop.take();
            session.clipboard.take();
        }
        // Cancelling the listener drops IncomingSession, which publishes teardown.
        self.host.take();
        self.pending.clear();
    }
    /// Stop hosting for an administrator recovery. An enable request that is still
    /// starting is superseded, so it cannot bring hosting back afterwards.
    pub(crate) fn stop_host_for_recovery(&mut self, clear_credentials: bool) {
        self.host_generation += 1;
        self.stop_host();
        if clear_credentials {
            self.credential = None;
            self.pin_generation += 1;
            self.pin_request += 1;
        }
    }
    pub fn reconcile(&mut self, scope: Option<&Scope>) {
        if self.host.as_ref().is_some_and(|h| Some(&h.scope) != scope) {
            self.host_generation += 1;
            self.stop_host_by(Ending::Unattended);
        }
        if self
            .credential
            .as_ref()
            .is_some_and(|(s, _)| Some(s) != scope)
        {
            self.pin_generation += 1;
            self.invalidate_resume(Ending::Unattended);
            self.credential = None;
        }
        if self.firewall.as_ref() != scope {
            // The rule still exists, and it must stay possible to remove it.
            self.firewall_covers_service = false;
        }
    }
    /// What the listener of an in-app host finds out. Whether that is news.
    pub(crate) fn set_not_receiving(
        &mut self,
        generation: u64,
        reason: Option<tailnet_desk_protocol::HostNotReceiving>,
    ) -> bool {
        let host = self.host.as_mut().filter(|h| h.generation == generation);
        host.is_some_and(|h| std::mem::replace(&mut h.not_receiving, reason) != reason)
    }
    pub fn commit_shown_host(&mut self, shown: Option<&str>, host: Host) -> R<HostConfigDto> {
        self.still_shown(shown)?;
        self.commit_host(host.generation, host)
    }
    pub fn commit_host(&mut self, g: u64, host: Host) -> R<HostConfigDto> {
        if self.host_generation != g || self.disarming() {
            return Err("Host request superseded".into());
        }
        self.reconcile(Some(&host.scope));
        self.host = Some(host);
        Ok(self.config())
    }
    pub fn commit_pin(
        &mut self,
        g: u64,
        scope: Scope,
        credential: PinCredential,
    ) -> R<HostConfigDto> {
        if self.pin_generation != g || self.host.as_ref().is_some_and(|h| h.scope != scope) {
            return Err("PIN request superseded".into());
        }
        // Invalidate handshakes that observed the old credential while its replacement
        // was being derived. This must be atomic with publishing the new PIN.
        self.pin_generation += 1;
        self.invalidate_resume(Ending::Operator);
        self.credential = Some((scope, Arc::new(credential)));
        Ok(self.config())
    }
}

#[derive(Clone)]
pub struct AppState {
    inner: Arc<Mutex<Inner>>,
    pub(crate) pin_gate: Arc<Semaphore>,
    pub(crate) limiter: Arc<Mutex<AuthRateLimiter>>,
    pub(crate) transfers: crate::files::Transfers,
    pub(crate) host_gate: Arc<tokio::sync::Mutex<()>>,
    pub(crate) pending_device_reset: Arc<AtomicBool>,
    /// When in-app hosting was turned off, until that is in the security log. Zero: it is.
    pub(crate) unrecorded_stop: Arc<std::sync::atomic::AtomicU64>,
    // Serialize host transitions across grant retirement and recovery I/O.
    pub(crate) device_reset_gate: Arc<Mutex<()>>,
    pub(crate) service_gate: Arc<Mutex<()>>,
    pub(crate) preferences_gate: Arc<Mutex<()>>,
    pub(crate) firewall_gate: Arc<tokio::sync::Mutex<()>>,
    pub(crate) firewall_epoch: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) settings_access: Arc<crate::settings_access::InAppSettingsAccess>,
}
impl Default for AppState {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                run: random_id(),
                shutting_down: false,
                host_generation: 0,
                pin_generation: 0,
                pin_request: 0,
                host: None,
                service_host: None,
                service_receipts: VecDeque::new(),
                unconfirmed_answers: Default::default(),
                unread: 0,
                service_runs: None,
                elevated: false,
                resuming: 0,
                loupe_before: vec![],
                local_tailscale_unattended: TailscaleUnattendedState::Unavailable,
                local_tailscale_unattended_at: None,
                firewall: None,
                firewall_covers_service: false,
                credential: None,
                pending: vec![],
                attempt: None,
                incoming: None,
                resume: None,
                active_viewer: None,
                outgoing: HashMap::new(),
                viewers: HashMap::new(),
                prefs: UiPreferencesDto::default(),
                local_security: LocalHostSecurity::default(),
                disarm_generation: 0,
                state_key: Default::default(),
            })),
            pin_gate: Arc::new(Semaphore::new(1)),
            limiter: Arc::new(Mutex::new(AuthRateLimiter::new(5, 600, 900))),
            host_gate: Arc::default(),
            pending_device_reset: Arc::default(),
            unrecorded_stop: Arc::default(),
            device_reset_gate: Arc::default(),
            service_gate: Arc::default(),
            transfers: Default::default(),
            preferences_gate: Arc::default(),
            firewall_gate: Arc::default(),
            firewall_epoch: Arc::default(),
            settings_access: Arc::new(crate::settings_access::InAppSettingsAccess::new()),
        }
    }
}

pub(crate) struct Reservation {
    pub cancelled: Option<oneshot::Receiver<()>>,
    state: AppState,
    pub id: String,
    peer: Option<String>,
}
impl Drop for Reservation {
    fn drop(&mut self) {
        let mut s = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        match &self.peer {
            Some(peer) if s.outgoing.get(peer).is_some_and(|p| p.id == self.id) => {
                s.outgoing.remove(peer);
            }
            None if s.attempt.as_ref() == Some(&self.id) => {
                s.attempt = None;
            }
            _ => {}
        }
    }
}
#[test]
fn reservation_drop_releases_slots_after_poisoning() {
    let state = AppState::default();
    let incoming = state.reserve().unwrap();
    let viewer = state.reserve_viewer("peer").unwrap();
    let inner = state.inner.clone();
    assert!(std::thread::spawn(move || {
        let _guard = inner.lock().unwrap();
        panic!("poison the state mutex");
    })
    .join()
    .is_err());
    drop(incoming);
    drop(viewer);
    let inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
    assert!(inner.attempt.is_none() && inner.outgoing.is_empty());
}

impl Reservation {
    /// Bind before checking the saved policy: an edit then either cancels this
    /// exact attempt or is seen by that check. Never update a replacement attempt.
    pub(crate) fn bind_verified_peer(&self, peer: &VerifiedPeer) -> R<()> {
        let mut state = self.state.lock()?;
        let pending = state
            .outgoing
            .get_mut(&peer.peer_id)
            .filter(|p| p.id == self.id)
            .ok_or("Connection cancelled")?;
        if let Some(prior) = &mut pending.peer {
            crate::transport::verify_binding(prior, peer)?;
            prior.clone_from(peer);
        } else {
            if peer.is_expired(now_unix()?) {
                return Err("Peer changed".into());
            }
            pending.peer = Some(peer.clone());
        }
        Ok(())
    }

    pub fn activate(self, mut session: Session) -> R<()> {
        let mut s = self.state.lock()?;
        let peer = &session.info.peer_id;
        if s.shutting_down
            || self.peer.as_ref() != Some(peer)
            || s.outgoing
                .get(peer)
                .is_none_or(|p| p.id != self.id || (p.peer.is_some() && p.peer != session.peer))
            || self.id != session.info.session_id
            || session.sender.is_none()
        {
            return Err("Connection cancelled".into());
        }
        s.outgoing.remove(peer);
        // A default change must never opt an existing viewer into sharing.
        session.clipboard_auto_sync = Some(s.prefs.clipboard_auto_sync);
        s.viewers.insert(self.id.clone(), session);
        Ok(())
    }
    #[cfg(test)]
    pub fn activate_host(self, session: Session, host: u64, pin: Option<u64>) -> R<()> {
        self.activate_host_checked(session, host, pin, || true)
    }

    pub fn activate_host_checked(
        self,
        mut session: Session,
        host: u64,
        pin: Option<u64>,
        check_policy: impl FnOnce() -> bool,
    ) -> R<()> {
        let mut s = self.state.lock()?;
        let requires_pin_credential = session.host_auth_mode == Some(AuthMode::UnattendedPin);
        if s.shutting_down
            || s.disarming()
            || s.attempt.as_ref() != Some(&self.id)
            || s.incoming.is_some()
            || session.info.session_id != self.id
            || s.host.as_ref().map(|h| h.generation) != Some(host)
            || pin.is_some_and(|p| {
                s.pin_generation != p || (requires_pin_credential && s.credential.is_none())
            })
        {
            return Err("Connection cancelled".into());
        }
        if !check_policy() {
            return Err("Connection declined".into());
        }
        s.attempt = None;
        session.info.is_host = true;
        session.set_curtain_permission(s.prefs.allow_host_curtain);
        session.temporary.take_over_leftovers();
        s.incoming = Some(session);
        Ok(())
    }
}

impl AppState {
    pub(crate) fn lock(&self) -> R<MutexGuard<'_, Inner>> {
        self.inner.lock().map_err(|_| "State unavailable".into())
    }
    pub(crate) fn snapshot(
        &self,
        tailnet: ShownTailnetDto,
        service: ServiceStatusSnapshot,
        virtual_display: VirtualDisplayStatus,
        hardware_encoder: HardwareEncoderInfo,
    ) -> R<AppStateDto> {
        let mut s = self.lock()?;
        s.expire();
        let mut viewers: Vec<_> = s.viewers.values().map(|v| v.info.clone()).collect();
        viewers.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        // Never register a SYSTEM session in the local input/transport tables.
        let (host_session, pending_approvals) = match &s.service_host {
            Some(snapshot) => (snapshot.session_info(), snapshot.pending.clone()),
            None => (
                s.host_session().cloned(),
                s.pending.iter().map(|p| p.dto.clone()).collect(),
            ),
        };
        Ok(AppStateDto {
            tailnet,
            host: s.config(),
            service,
            virtual_display,
            hardware_encoder,
            ui_preferences: s.prefs.clone(),
            preferences_notice: None,
            active_session: viewers.first().or(host_session.as_ref()).cloned(),
            host_session,
            viewer_sessions: viewers,
            pending_approvals,
            device_access: Default::default(),
        })
    }
    pub(crate) fn begin_host(&self, enabled: bool) -> R<u64> {
        Ok(self.host_transition(enabled)?.0)
    }
    /// Stop in-app hosting, and say whether it was on.
    pub(crate) fn begin_stop(&self) -> R<(u64, bool)> {
        self.host_transition(false)
    }
    /// The same, but only for the host of that generation. `None` if it is off already or
    /// another one hosts by now.
    pub(crate) fn begin_stop_of(&self, generation: u64) -> R<Option<(u64, bool)>> {
        let mut s = self.lock()?;
        if s.host.as_ref().is_none_or(|h| h.generation != generation) {
            return Ok(None);
        }
        Self::change_host(&mut s, false).map(Some)
    }
    fn host_transition(&self, enabled: bool) -> R<(u64, bool)> {
        Self::change_host(&mut *self.lock()?, enabled)
    }
    fn change_host(s: &mut Inner, enabled: bool) -> R<(u64, bool)> {
        if s.service_host.is_some() {
            return Err("Service owns hosting".into());
        }
        if s.shutting_down {
            return Err("Application closing".into());
        }
        s.host_generation += 1;
        let was_on = s.host.is_some();
        if !enabled {
            s.stop_host();
        }
        Ok((s.host_generation, was_on))
    }
    /// Announce a PIN change before its slow part, also before it is known whether the
    /// service takes it. Sign-ins under way are not disturbed until it is applied.
    pub(crate) fn request_pin(&self) -> R<u64> {
        let mut s = self.lock()?;
        s.pin_request += 1;
        Ok(s.pin_request)
    }
    /// Fails once a later request, a recovery or another network made this one
    /// out of date. `scope` is where a new PIN belongs.
    pub(crate) fn check_pin_request(&self, request: u64, scope: Option<&Scope>) -> R<()> {
        let s = self.lock()?;
        if s.service_host.is_some() {
            return Err("Service owns hosting".into());
        }
        let moved = scope.is_some_and(|new| s.host.as_ref().is_some_and(|h| h.scope != *new));
        if s.pin_request != request || moved {
            return Err("PIN request superseded".into());
        }
        Ok(())
    }
    pub(crate) fn begin_pin(&self, enabled: bool) -> R<u64> {
        let mut s = self.lock()?;
        if s.service_host.is_some() {
            return Err("Service owns hosting".into());
        }
        s.pin_generation += 1;
        s.invalidate_resume(Ending::Operator);
        if !enabled {
            s.credential = None
        }
        Ok(s.pin_generation)
    }
    #[cfg(test)]
    pub(crate) fn approval(
        &self,
        peer: VerifiedPeer,
        generation: u64,
        can_remember: bool,
        view_only: bool,
    ) -> R<(PendingApprovalDto, oneshot::Receiver<ApprovalReply>)> {
        self.approval_checked(peer, generation, can_remember, view_only, |_| {
            Some(EffectiveInboundPolicy::Normal)
        })
    }

    pub(crate) fn approval_checked(
        &self,
        peer: VerifiedPeer,
        generation: u64,
        can_remember: bool,
        view_only: bool,
        admit: impl FnOnce(&VerifiedPeer) -> Option<EffectiveInboundPolicy>,
    ) -> R<(PendingApprovalDto, oneshot::Receiver<ApprovalReply>)> {
        let mut s = self.lock()?;
        if s.disarming() {
            return Err("Host disabled".into());
        }
        s.expire();
        let now = now_unix()?;
        let host = s.host.as_ref().ok_or("Host disabled")?;
        let limit = peer.approval_window(now).ok_or("Invalid approval")?;
        if peer.peer_id.is_empty()
            || host.generation != generation
            || peer.tailnet_name != host.scope.network
            || s.pending.len() >= 8
            || s.pending.iter().any(|p| p.peer.peer_id == peer.peer_id)
        {
            return Err("Invalid approval".into());
        }
        // A policy change either finds this request pending or is reflected in
        // both the prompt and the decision stored for it.
        let can_remember = match admit(&peer) {
            Some(EffectiveInboundPolicy::Normal) => can_remember,
            Some(EffectiveInboundPolicy::AlwaysApprove) => false,
            Some(EffectiveInboundPolicy::Blocked) | None => {
                return Err("Connection declined".into())
            }
        };
        validate_bind_addr((peer.tailscale_ip, DEFAULT_PORT).into()).map_err(|e| e.to_string())?;
        let deadline = Instant::now() + limit;
        let dto = PendingApprovalDto {
            request_id: s.id(),
            peer_id: peer.peer_id.clone(),
            peer_name: peer.host_name.clone(),
            peer_ip: peer.tailscale_ip.to_string(),
            requested_at_unix: now,
            expires_at_tick: Some(crate::host::ticks().wrapping_add(limit.as_millis() as u32)),
            can_remember,
            view_only,
        };
        let (reply, rx) = oneshot::channel();
        s.pending.push(Pending {
            dto: dto.clone(),
            generation,
            deadline,
            peer,
            reply,
        });
        let weak = Arc::downgrade(&self.inner);
        let id = dto.request_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            let Some(shared) = weak.upgrade() else { return };
            let Ok(mut s) = shared.lock() else { return };
            if let Some(i) = s.pending.iter().position(|p| p.dto.request_id == id) {
                let _ = s.pending.remove(i).reply.send(ApprovalReply::TimedOut);
            }
        });
        Ok((dto, rx))
    }
    /// An answer given at this PC to the in-app host. Remembering a device changes the
    /// settings, so that needs `authorize`. A single approval and a refusal never do.
    pub(crate) fn answer_approval(
        &self,
        id: &str,
        allow: bool,
        remember: bool,
        authorize: impl FnOnce() -> R<()>,
    ) -> R<bool> {
        if allow && remember {
            authorize()?;
        }
        self.respond_approval(id, allow, remember)
    }
    pub(crate) fn respond_approval(&self, id: &str, allow: bool, remember: bool) -> R<bool> {
        let mut s = self.lock()?;
        s.expire();
        let Some(i) = s.pending.iter().position(|p| p.dto.request_id == id) else {
            return Ok(false);
        };
        let pending = s.pending.remove(i);
        let decision = ApprovalDecision::new(allow, remember && pending.dto.can_remember);
        Ok(pending.reply.send(ApprovalReply::Decided(decision)).is_ok())
    }
    pub(crate) fn cancel_connect(&self, peer: &str) -> bool {
        let Some(pending) = self.lock().ok().and_then(|mut s| s.outgoing.remove(peer)) else {
            return false;
        };
        let _ = pending.cancel.send(());
        true
    }
    pub(crate) fn pending_approvals(&self) -> R<Vec<PendingApprovalDto>> {
        let mut s = self.lock()?;
        s.expire();
        Ok(s.pending.iter().map(|p| p.dto.clone()).collect())
    }
    pub(crate) fn reserve(&self) -> R<Reservation> {
        self.reserve_in(&mut *self.lock()?)
    }
    fn reserve_in(&self, s: &mut Inner) -> R<Reservation> {
        if s.disarming() {
            return Err("Host disabled".into());
        }
        if s.shutting_down || s.incoming.is_some() || s.attempt.is_some() {
            return Err("Session busy".into());
        }
        let id = s.id();
        s.attempt = Some(id.clone());
        Ok(Reservation {
            state: self.clone(),
            id,
            peer: None,
            cancelled: None,
        })
    }
    pub(crate) fn reserve_viewer(&self, peer: &str) -> R<Reservation> {
        let mut s = self.lock()?;
        if s.shutting_down
            || peer.is_empty()
            || s.outgoing.contains_key(peer)
            || s.viewers.values().any(|v| v.info.peer_id == peer)
        {
            return Err("Viewer unavailable or already connected".into());
        }
        if s.outgoing.len() + s.viewers.len() >= MAX_VIEWERS {
            return Err("At most four remote PCs".into());
        }
        let id = s.id();
        let (cancel, cancelled) = oneshot::channel();
        s.outgoing.insert(
            peer.into(),
            PendingViewer {
                id: id.clone(),
                cancel,
                peer: None,
            },
        );
        Ok(Reservation {
            state: self.clone(),
            id,
            peer: Some(peer.into()),
            cancelled: Some(cancelled),
        })
    }
    pub(crate) fn info(&self, id: &str) -> R<Option<SessionInfoDto>> {
        Ok(self.lock()?.session(id).ok().map(|s| s.info.clone()))
    }
    pub(crate) fn shutdown_all_sessions(&self) {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if s.shutting_down {
            drop(s);
            crate::host::privacy::wait_for_modes_at_exit();
            return;
        }
        s.shutting_down = true;
        s.host_generation += 1;
        s.pin_generation += 1;
        s.attempt = None;
        s.stop_host();
        // Drop the input guard synchronously, even if Tokio never polls again.
        s.outgoing.clear();
        let ids: Vec<_> = s
            .viewers
            .keys()
            .cloned()
            .chain(s.host_session().map(|v| v.session_id.clone()))
            .collect();
        s.incoming.take();
        s.active_viewer = None;
        s.viewers.clear();
        drop(s);
        for id in ids {
            self.transfers.stop_session(&id);
        }
        // The restoration runs on a thread of its own, which ends with the process.
        crate::host::privacy::wait_for_modes_at_exit();
    }

    #[cfg(test)]
    pub(crate) fn disconnect_host(&self) -> R<Option<SessionInfoDto>> {
        self.disconnect_host_recorded(None)
    }

    #[cfg(test)]
    pub(crate) fn disconnect_host_recorded(
        &self,
        store: Option<&tailnet_desk_service::HostStore>,
    ) -> R<Option<SessionInfoDto>> {
        self.disconnect_host_if(store, |_| true)
    }

    pub(crate) fn disconnect_host_if(
        &self,
        store: Option<&tailnet_desk_service::HostStore>,
        ends: impl FnOnce(&Session) -> bool,
    ) -> R<Option<SessionInfoDto>> {
        let mut info = {
            let mut state = self.lock()?;
            let Some(mut session) = state.incoming.take_if(|s| ends(s)) else {
                return Ok(None);
            };
            state.resume.take();
            session.stop.take();
            let info = session.info;
            if let (Some(store), Ok(now)) = (store, now_unix()) {
                store.remember_disconnect(&info.session_id, now);
            }
            info
        };
        info.state = "disconnected".into();
        self.transfers.stop_session(&info.session_id);
        Ok(Some(info))
    }

    /// Enforce the saved restriction in both directions. The transport keeps each
    /// session's proof current. Never query Tailscale or wait for I/O under this lock.
    pub(crate) fn enforce_peer_tag_policy(
        &self,
        policy: &tailnet_desk_protocol::PeerTagPolicy,
    ) -> R<Option<SessionInfoDto>> {
        if !policy.is_restricted() {
            return Ok(None);
        }
        self.enforce_peer_tags(Some(policy))
    }

    /// An unreadable authoritative policy is not the same as a disabled one.
    pub(crate) fn enforce_unavailable_peer_tags(&self) -> R<Option<SessionInfoDto>> {
        self.enforce_peer_tags(None)
    }

    fn enforce_peer_tags(
        &self,
        policy: Option<&tailnet_desk_protocol::PeerTagPolicy>,
    ) -> R<Option<SessionInfoDto>> {
        let mut state = self.lock()?;
        let gate = policy.and_then(|policy| now_unix().ok().map(|now| (policy, now)));
        let permits = |peer: &VerifiedPeer| {
            gate.is_some_and(|(policy, now)| {
                crate::device_access::check_peer_tags(policy, peer, now).is_ok()
            })
        };
        let permitted_session = |session: &Session| {
            session.peer.as_ref().is_some_and(|peer| {
                peer.peer_id == session.info.peer_id
                    && session.info.peer_ip.parse::<Ipv4Addr>() == Ok(peer.tailscale_ip)
                    && permits(peer)
            })
        };
        let denied: Vec<_> = state
            .pending
            .extract_if(.., |entry| !permits(&entry.peer))
            .map(|entry| entry.reply)
            .collect();
        let cancelled: Vec<_> = state
            .outgoing
            .extract_if(|_, pending| !pending.peer.as_ref().is_some_and(permits))
            .map(|(_, pending)| pending.cancel)
            .collect();
        let mut stopped = Vec::new();
        for viewer in state.viewers.values_mut() {
            if viewer.info.state != "disconnected" && !permitted_session(viewer) {
                // Signal before closing any channels. The supervisor calls `finish`
                // with the window map intact to notify and close every viewer window.
                viewer.stop.take();
                viewer.revoke_clipboard();
                viewer.suspend_viewer(0);
                stopped.push(viewer.info.session_id.clone());
            }
        }
        if state
            .active_viewer
            .as_ref()
            .is_some_and(|id| stopped.contains(id))
        {
            state.active_viewer = None;
        }
        let ended = if state.incoming.as_ref().is_some_and(permitted_session) {
            None
        } else {
            // Also retires an outstanding or already spent resume slot. The caller
            // reports the end once; the waiting timer must not report it again.
            state.resume.take();
            state.incoming.take()
        };
        drop(state);
        // Drop the input guard and display controls outside the state lock,
        // before waiting on the transfer registry.
        let ended = ended.map(|mut session| {
            session.stop.take();
            session.info.state = "disconnected".into();
            session.info
        });
        for reply in denied {
            let _ = reply.send(ApprovalReply::default());
        }
        for cancel in cancelled {
            let _ = cancel.send(());
        }
        for id in stopped {
            self.transfers.stop_session(&id);
        }
        if let Some(info) = &ended {
            self.transfers.stop_session(&info.session_id);
        }
        Ok(ended)
    }

    /// Evict the host session and resume ticket, and settle pending approvals, of each
    /// peer whose effective policy no longer allows them.
    pub(crate) fn enforce_inbound_policy(
        &self,
        policy_of: impl Fn(&str, &str) -> EffectiveInboundPolicy,
    ) -> R<Option<SessionInfoDto>> {
        // A session the user approved by hand may stay under AlwaysApprove.
        let evicts = |(network, peer_id): (&str, &str), mode| {
            !host_mode_permitted(policy_of(network, peer_id), mode)
        };
        let mut denied_replies = Vec::new();
        let ended = {
            let mut state = self.lock()?;
            let mut remaining = Vec::with_capacity(state.pending.len());
            for mut entry in state.pending.drain(..) {
                match policy_of(&entry.peer.tailnet_name, &entry.peer.peer_id) {
                    EffectiveInboundPolicy::Blocked => {
                        denied_replies.push(entry.reply);
                        continue;
                    }
                    EffectiveInboundPolicy::AlwaysApprove => entry.dto.can_remember = false,
                    EffectiveInboundPolicy::Normal => {}
                }
                remaining.push(entry);
            }
            state.pending = remaining;
            if state
                .resume
                .as_ref()
                .is_some_and(|t| evicts(t.target(), Some(t.auth_mode)))
            {
                state.resume.take();
            }
            let drop_host = state.incoming.as_ref().is_some_and(|s| {
                s.peer
                    .as_ref()
                    .is_some_and(|p| evicts((&p.tailnet_name, &p.peer_id), s.host_auth_mode))
            });
            if drop_host {
                state.resume.take();
                state.incoming.take().map(|mut s| {
                    s.info.state = "disconnected".into();
                    s.info
                })
            } else {
                None
            }
        };
        for reply in denied_replies {
            let _ = reply.send(ApprovalReply::default());
        }
        if let Some(info) = &ended {
            self.transfers.stop_session(&info.session_id);
        }
        Ok(ended)
    }

    /// A peer was restricted to viewing. End whatever still gives it control:
    /// its live session, its recovery ticket and its approvals asking for control.
    pub(crate) fn enforce_peer_view_only(
        &self,
        network: &str,
        peer_id: &str,
    ) -> R<Option<SessionInfoDto>> {
        let denied: Vec<Pending>;
        let ended = {
            let mut state = self.lock()?;
            let (refused, remaining): (Vec<_>, Vec<_>) =
                state.pending.drain(..).partition(|entry| {
                    !entry.dto.view_only
                        && entry.peer.tailnet_name == network
                        && entry.peer.peer_id == peer_id
                });
            state.pending = remaining;
            denied = refused;
            if state
                .resume
                .as_ref()
                .is_some_and(|t| t.target() == (network, peer_id) && !t.view_only())
            {
                state.resume.take();
            }
            let drop_host = state.incoming.as_ref().is_some_and(|s| {
                !s.info.view_only
                    && s.peer
                        .as_ref()
                        .is_some_and(|p| p.tailnet_name == network && p.peer_id == peer_id)
            });
            if drop_host {
                state.resume.take();
                state.incoming.take().map(|mut s| {
                    s.info.state = "disconnected".into();
                    s.info
                })
            } else {
                None
            }
        };
        for entry in denied {
            let _ = entry.reply.send(ApprovalReply::default());
        }
        if let Some(info) = &ended {
            self.transfers.stop_session(&info.session_id);
        }
        Ok(ended)
    }

    /// Show this viewer's pointer on the host screen. It is a hint, never input,
    /// so a view-only session may send it. `false` means it was not sent.
    pub(crate) fn pointer_ping(
        &self,
        label: &str,
        id: &str,
        monitor_id: u32,
        norm_x: u16,
        norm_y: u16,
    ) -> R<bool> {
        if norm_x > POINTER_PING_MAX || norm_y > POINTER_PING_MAX {
            return Err("Invalid pointer position".into());
        }
        let mut state = self.lock()?;
        let ids = state.check_viewer(label, id)?;
        if !ids.contains(&monitor_id) {
            return Err("Missing or unauthorized monitor".into());
        }
        let s = state.session(id)?;
        if !s.info.capabilities.iter().any(|c| c == EXT_GHOST_POINTER) {
            return Err("[td:pointer.unsupported] Host does not show a ghost pointer".into());
        }
        let now = Instant::now();
        if s.info.state != "connected"
            || s.info.privacy_paused
            || s.desktop_held.get()
            || s.info.display_state != "ready"
            || !s.subscribed.contains(&monitor_id)
            || s.change.is_some()
            || s.last_pointer_ping
                .is_some_and(|last| now.duration_since(last) < POINTER_PING_INTERVAL)
        {
            return Ok(false);
        }
        // Lossy by design: never let a hint displace input or control messages.
        if s.send(WireMessage::PointerPing {
            monitor_id,
            norm_x,
            norm_y,
        })
        .is_err()
        {
            return Ok(false);
        }
        s.last_pointer_ping = Some(now);
        Ok(true)
    }

    #[cfg(test)]
    pub(crate) fn disconnect(
        &self,
        id: Option<&str>,
    ) -> R<Option<(SessionInfoDto, WindowMonitors)>> {
        self.disconnect_recorded(id, None)
    }

    /// `store` is given when the user ends the session: the other PC must then not
    /// reconnect to this one on its own.
    pub(crate) fn disconnect_recorded(
        &self,
        id: Option<&str>,
        store: Option<&tailnet_desk_service::HostStore>,
    ) -> R<Option<(SessionInfoDto, WindowMonitors)>> {
        let Some(id) = id else { return Ok(None) };
        let mut state = self.lock()?;
        let ended = if state.host_session().is_some_and(|v| v.session_id == id) {
            state.resume.take();
            if let (Some(store), Ok(now)) = (store, now_unix()) {
                store.remember_disconnect(id, now);
            }
            state.incoming.take()
        } else {
            if state.active_viewer.as_deref() == Some(id) {
                state.active_viewer = None;
            }
            state.viewers.remove(id)
        };
        let info = ended.map(|mut s| {
            s.info.state = "disconnected".into();
            (s.info, s.window_monitors)
        });
        drop(state);
        if info.is_some() {
            self.transfers.stop_session(id);
        }
        Ok(info)
    }
    // One unread frame-ready per queue. The claim and the reader's reset share the
    // queue lock, so a frame queued after a read is always signalled again.
    #[cfg(test)]
    pub(crate) fn notify_frame<E>(
        &self,
        id: &str,
        mid: u32,
        label: &str,
        emit: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E> {
        let claimed = self.lock().ok().and_then(|state| {
            let session = state.viewers.get(id)?;
            // A replaced owner must not consume the new queue's notification.
            if session.owner(mid) != Some(label) {
                return None;
            }
            let queue = session.streams.get(&mid)?.clone();
            let notified = std::mem::replace(&mut queue.lock().ok()?.notified, true);
            (!notified).then_some(queue)
        });
        let Some(queue) = claimed else {
            return Ok(());
        };
        emit().inspect_err(|_| {
            if let Ok(mut stream) = queue.lock() {
                stream.notified = false;
            }
        })
    }
    pub(crate) fn try_poll(
        &self,
        label: &str,
        id: &str,
        requested: Option<u32>,
    ) -> Option<R<Vec<u8>>> {
        let state = self.inner.try_lock().ok()?;
        Some(Self::poll_authorized(state, label, id, requested))
    }

    pub(crate) fn poll(&self, label: &str, id: &str, requested: Option<u32>) -> R<Vec<u8>> {
        Self::poll_authorized(self.lock()?, label, id, requested)
    }

    fn poll_authorized(
        state: MutexGuard<'_, Inner>,
        label: &str,
        id: &str,
        requested: Option<u32>,
    ) -> R<Vec<u8>> {
        // Authorize against the live window layout without cloning its monitor list.
        // Each replacement owner receives a new queue, never this handle.
        let session = state.viewer(id)?;
        let ids = session.window_monitors.get(label).ok_or("Wrong viewer")?;
        if ids.is_empty() || session.desktop_held.get() {
            return Ok(Vec::new());
        }
        let mid = match (requested, ids.as_slice()) {
            (Some(mid), _) if ids.contains(&mid) => mid,
            (None, [only]) => *only,
            _ => return Err("Missing or unauthorized monitor".into()),
        };
        if !session.subscribed.contains(&mid) {
            return Ok(Vec::new());
        }
        let Some(queue) = session.streams.get(&mid).cloned() else {
            return Ok(Vec::new());
        };
        drop(state);
        let mut stream = queue.lock().map_err(|_| "Frame queue unavailable")?;
        Ok(stream.pop(mid))
    }
    pub(crate) fn control(
        &self,
        id: &str,
        command: ControlCommand,
    ) -> Result<SessionInfoDto, String> {
        // Codec preference is a media-only request: it is allowed on view-only,
        // privacy-paused and desktop-held sessions and never touches input.
        if let ControlCommand::SetVideoCodec { preference } = command {
            return self.set_video_codec(id, preference);
        }
        let mut state = self.lock()?;
        let session = state.session(id)?;
        if session.info.state != "connected" {
            return Err("Session unavailable".into());
        }
        if (session.info.privacy_paused || session.desktop_held.get())
            && !matches!(command, ControlCommand::SetViewOnly { view_only: true })
        {
            return Err("Interactive desktop unavailable".into());
        }
        let mut next = session.info.clone();
        match &command {
            ControlCommand::SelectMonitor { .. } | ControlCommand::SetActiveMonitors { .. } => {
                return Err("Use monitor subscription manager".into())
            }
            ControlCommand::SetQuality {
                profile,
                target_fps,
            } => {
                if !(1..=60).contains(target_fps) {
                    return Err("Invalid frame rate".into());
                }
                next.quality = *profile;
                next.target_fps = *target_fps;
            }
            ControlCommand::SetViewOnly { view_only } => {
                if !view_only && session.remember.view_only {
                    return Err(
                        "[td:auth.rememberViewOnly] Fresh authentication required for control"
                            .into(),
                    );
                }
                if *view_only {
                    session.window_moves.revoke();
                    session.send_input(InputEvent::ReleaseAllKeys)?;
                }
                next.view_only = *view_only;
            }
            ControlCommand::SetVideoCodec { .. } => return Err("Use set_video_codec".into()),
            ControlCommand::SendSas => {
                if next.view_only
                    || !next
                        .capabilities
                        .iter()
                        .any(|c| c == tailnet_desk_protocol::EXT_DESKTOP_STATE)
                {
                    return Err("Host does not advertise SendSas".into());
                }
            }
            ControlCommand::Disconnect { .. } => return Err("Use session teardown".into()),
            ControlCommand::RequestClipboard => return Err("Use clipboard commands".into()),
            ControlCommand::RequestKeyframe => {}
        }
        let requests_control =
            matches!(command, ControlCommand::SetViewOnly { view_only } if !view_only);
        if matches!(command, ControlCommand::SetQuality { .. }) {
            session.send_quality(next.quality, next.target_fps)?;
        } else {
            session.send(WireMessage::SessionControl(command))?;
        }
        session.control_requested |= requests_control;
        session.view_probe &= !requests_control;
        let stop_files = !session.info.view_only && next.view_only;
        if stop_files {
            session.revoke_clipboard();
        }
        session.info = next.clone();
        drop(state);
        if stop_files {
            self.transfers.stop_session(id);
        }
        Ok(next)
    }

    /// Viewer side: whether this error answers `probe_control`. Nobody pressed
    /// anything, so the caller corrects the mode without raising an alert.
    pub(crate) fn take_view_probe(&self, id: &str, code: ErrorCode, message: &str) -> R<bool> {
        if code != ErrorCode::Unauthorized || message != CONTROL_REFUSED {
            return Ok(false);
        }
        Ok(self
            .lock()?
            .viewers
            .get_mut(id)
            .is_some_and(|session| std::mem::take(&mut session.view_probe)))
    }

    /// Viewer side: the host refused the control that `control` assumed. Return
    /// to viewing and give back the session to publish. Any other error, or a
    /// refusal nobody asked for, changes nothing.
    pub(crate) fn control_refused(
        &self,
        id: &str,
        code: ErrorCode,
        message: &str,
    ) -> R<Option<SessionInfoDto>> {
        if code != ErrorCode::Unauthorized || message != CONTROL_REFUSED {
            return Ok(None);
        }
        let mut state = self.lock()?;
        let Some(session) = state.viewers.get_mut(id) else {
            return Ok(None);
        };
        if !std::mem::take(&mut session.control_requested) || session.info.view_only {
            return Ok(None);
        }
        // The host already discards input, so only local leftovers need clearing.
        session.window_moves.revoke();
        session.motion.take();
        session.clear_input_owner();
        session.revoke_clipboard();
        session.info.view_only = true;
        let info = session.info.clone();
        drop(state);
        self.transfers.stop_session(id);
        Ok(Some(info))
    }

    pub(crate) fn viewer_input(&self, label: &str, id: &str, event: InputEvent) -> R<bool> {
        self.viewer_input_with(label, id, event, None)
    }

    pub(crate) fn viewer_input_with(
        &self,
        label: &str,
        id: &str,
        event: InputEvent,
        follow: Option<InputEvent>,
    ) -> R<bool> {
        self.viewer_input_gated(label, id, event, follow, None::<fn() -> bool>)
    }

    pub(crate) fn viewer_input_gated(
        &self,
        label: &str,
        id: &str,
        mut event: InputEvent,
        mut follow: Option<InputEvent>,
        still_focused: Option<impl FnOnce() -> bool>,
    ) -> R<bool> {
        // Validate both halves before sending either. Only positioned presses and
        // wheels can share a WebView call, never a key, release or unrelated move.
        if let Some(action) = &follow {
            if !matches!(event, InputEvent::MouseMove { .. })
                || !matches!(
                    action,
                    InputEvent::MouseButton { pressed: true, .. } | InputEvent::MouseWheel { .. }
                )
            {
                return Err("Invalid positioned input".into());
            }
        }
        let mut state = self.lock()?;
        let ids = state
            .viewer(id)?
            .window_monitors
            .get(label)
            .ok_or("Wrong viewer")?;
        let invalid_move = matches!(event, InputEvent::MouseMove { monitor_id, norm_x, norm_y }
            if !ids.contains(&monitor_id) || !(0.0..=1.0).contains(&norm_x) || !(0.0..=1.0).contains(&norm_y));
        if event != InputEvent::ReleaseAllKeys {
            if let Some(check) = still_focused {
                if !check() {
                    return Ok(false);
                }
                state.activate_viewer(id);
            }
        }
        let s = state.session(id)?;
        if event == InputEvent::ReleaseAllKeys {
            return s.release_owner(label);
        }
        if matches!(event, InputEvent::KeyChord { .. }) || invalid_move {
            return Err("Invalid viewer input".into());
        }
        if !s.ready_for_input(label)? {
            return Ok(false);
        }
        // A press or wheel event is the second half of a positioned action.
        // Ownership may have changed after the preceding MouseMove.
        if matches!(
            event,
            InputEvent::MouseButton { .. } | InputEvent::MouseWheel { .. }
        ) && s.input_owner.as_deref() != Some(label)
        {
            return denied(&mut s.input_denials.owner, "owner");
        }
        if s.input_owner.as_deref().is_some_and(|owner| owner != label) {
            s.send_input(InputEvent::ReleaseAllKeys)?;
        }
        let action = follow.as_mut().unwrap_or(&mut event);
        if let InputEvent::MouseButton {
            suppress_edge_snap: true,
            ..
        } = action
        {
            // A controllable lock screen still receives ordinary clicks.
            action.restrict_edge_snap(
                s.info.active_desktop == DesktopKind::Default
                    && s.info
                        .capabilities
                        .iter()
                        .any(|c| c == EXT_SUPPRESS_EDGE_SNAP),
            );
        }
        let left_down = match action {
            InputEvent::MouseButton {
                button: MouseButtonKind::Left,
                pressed,
                ..
            } => *pressed,
            _ => s.left_down,
        };
        if let Some(action) = follow {
            // Never queue an orphaned motion if there is room for just one event.
            let tx = s.sender.as_ref().ok_or("Session unavailable")?;
            let permits = tx
                .try_reserve_many(2)
                .map_err(|_| "Session unavailable or busy")?;
            // The positioned pair supersedes any unsent hover point.
            s.motion.take();
            for (permit, input) in permits.zip([event, action]) {
                permit.send(WireMessage::Input(input));
            }
        } else {
            s.send_input(event)?;
        }
        s.left_down = left_down;
        s.input_owner.get_or_insert_with(|| label.to_owned());
        Ok(true)
    }

    /// Sends a chord while the desktop, the window and the permission are known to be
    /// right: all of it happens under one lock.
    pub(crate) fn quick_action(
        &self,
        label: &str,
        id: &str,
        steps: Vec<tailnet_desk_protocol::KeyChordStep>,
        still_focused: impl FnOnce() -> bool,
    ) -> R<bool> {
        let mut state = self.lock()?;
        state.check_viewer(label, id)?;
        if !still_focused() {
            return Err("Focused viewer required".into());
        }
        let session = state.session(id)?;
        if session.info.state != "connected" {
            return Ok(false);
        }
        // A lock screen can be controlled as well, but not with quick actions.
        if !session.allows_input() || session.info.active_desktop != DesktopKind::Default {
            return Err("Remote control unavailable".into());
        }
        if session.change.is_some()
            || !session
                .info
                .capabilities
                .iter()
                .any(|c| c == tailnet_desk_protocol::EXT_QUICK_ACTION_CHORD)
            || !crate::host::valid_action(&steps)
        {
            return Err("Unavailable quick action".into());
        }
        session.send_input(InputEvent::KeyChord { steps })?;
        Ok(true)
    }
}
