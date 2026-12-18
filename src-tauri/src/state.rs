use std::{
    collections::{HashMap, VecDeque},
    net::{Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{sync_channel, SyncSender},
        Arc, Mutex, MutexGuard, OnceLock,
    },
    time::Duration,
    time::{SystemTime, UNIX_EPOCH},
};

use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use tailnet_desk_capture::{HardwareEncoderInfo, VirtualDisplayStatus};
use tailnet_desk_protocol::{
    ApprovalDecision, AuthMode, ControlCommand, DesktopKind, InputEvent, MonitorInfo,
    QualityProfile, WireMessage, DEFAULT_PORT,
};
use tailnet_desk_service::ServiceStatusSnapshot;
use tailnet_desk_tailnet::{
    validate_bind_addr, AuthRateLimiter, ConnectionKind, PinCredential, TailnetStatus, VerifiedPeer,
};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::{sync::Semaphore, time::Instant};
use zeroize::Zeroizing;

pub(crate) mod resume;
#[cfg(test)]
mod tests;

pub type HostStatusDto = HostConfigDto;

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
    #[serde(default)]
    pub uac_control_ready: bool,
    #[serde(default)]
    pub allow_uac_control: bool,
    #[serde(default)]
    pub allow_host_curtain: bool,
    #[serde(
        default,
        skip_serializing_if = "tailnet_desk_protocol::HostRecovery::is_empty"
    )]
    pub recovery: tailnet_desk_protocol::HostRecovery,
}

#[derive(Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PendingApprovalDto {
    pub request_id: String,
    pub peer_id: String,
    pub peer_name: String,
    pub peer_ip: String,
    pub requested_at_unix: u64,
    pub can_remember: bool,
    pub view_only: bool,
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
    pub view_only: bool,
    #[serde(default)]
    pub h264_supported: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfoDto {
    #[serde(default)]
    pub is_host: bool,
    #[serde(default)]
    pub privacy_paused: bool,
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
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerPingDto {
    pub peer_ip: String,
    pub connection_kind: ConnectionKind,
    pub latency_ms: Option<u32>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppStateDto {
    pub tailnet: TailnetStatus,
    pub host: HostConfigDto,
    pub ui_preferences: UiPreferencesDto,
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

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiPreferencesDto {
    pub theme: String,
    pub close_to_tray: bool,
    pub default_quality: QualityProfile,
    // Legacy IPC field. Hosting status is always shown in the system tray.
    #[serde(skip_deserializing, default)]
    pub show_remote_banner: bool,
    #[serde(default = "system_language")]
    pub language: String,
    #[serde(default = "Vec::new")]
    pub hidden_toolbar_items: Vec<String>,
    #[serde(default)]
    pub toolbar_defaults_v2: bool,
    #[serde(default = "enabled_by_default")]
    pub clipboard_auto_sync: bool,
    #[serde(default = "enabled_by_default")]
    pub share_clipboard_to_viewer: bool,
    #[serde(default = "HashMap::new")]
    pub peer_connect_presets: HashMap<String, String>,
    #[serde(default)]
    pub file_receive_dir: Option<String>,
    #[serde(default)]
    pub peer_aliases: HashMap<String, String>,
    #[serde(default)]
    pub hidden_peer_ids: Vec<String>,
    #[serde(default = "enabled_by_default")]
    pub magnetic_snap: bool,
    #[serde(default)]
    pub toolbar_click_only: bool,
    #[serde(default)]
    pub auto_start_with_windows: bool,
    #[serde(default)]
    pub auto_create_vdd_on_headless: bool,
    #[serde(default)]
    pub allow_remote_vdd_control: bool,
    #[serde(default)]
    pub cleanup_temp_vdd_on_disconnect: bool,
    #[serde(default = "enabled_by_default")]
    pub allow_uac_control: bool,
    #[serde(default)]
    pub allow_host_curtain: bool,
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
        Ok(())
    }
}
impl Default for UiPreferencesDto {
    fn default() -> Self {
        Self {
            theme: "system".into(),
            close_to_tray: true,
            default_quality: QualityProfile::Auto,
            show_remote_banner: false,
            language: system_language(),
            hidden_toolbar_items: [
                "scale",
                "fileList",
                "magnet",
                "viewOnly",
                "hostCurtain",
                "keyframe",
                "sas",
                "help",
            ]
            .map(str::to_owned)
            .to_vec(),
            toolbar_defaults_v2: true,
            clipboard_auto_sync: enabled_by_default(),
            share_clipboard_to_viewer: enabled_by_default(),
            peer_connect_presets: HashMap::new(),
            file_receive_dir: None,
            peer_aliases: HashMap::new(),
            hidden_peer_ids: vec![],
            magnetic_snap: true,
            toolbar_click_only: false,
            auto_start_with_windows: false,
            auto_create_vdd_on_headless: false,
            allow_remote_vdd_control: false,
            cleanup_temp_vdd_on_disconnect: false,
            allow_uac_control: enabled_by_default(),
            allow_host_curtain: false,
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

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Scope {
    pub ip: Ipv4Addr,
    pub network: String,
    pub self_peer_id: Option<String>,
    pub name: String,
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
    pub _stop: oneshot::Sender<()>,
}

struct Pending {
    dto: PendingApprovalDto,
    peer: VerifiedPeer,
    generation: u64,
    deadline: Instant,
    reply: oneshot::Sender<ApprovalDecision>,
}

pub(crate) const MAX_WINDOWS: usize = 6;
const MAX_VIEWERS: usize = 4;

pub(crate) type WindowMonitors = HashMap<String, Vec<u32>>;

pub(crate) fn viewer_label(id: &str, index: u32) -> String {
    format!("viewer-{id}-w{index}")
}

const MAX_QUEUED_FRAMES: usize = 1 + 8;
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
        if self.data.capacity() >= DEFERRED_FREE_BYTES {
            // A full or missing reaper returns the buffer, which frees it here.
            let _ = reaper().try_send(std::mem::take(&mut self.data));
        }
    }
}

fn reaper() -> &'static SyncSender<Vec<u8>> {
    static REAPER: OnceLock<SyncSender<Vec<u8>>> = OnceLock::new();
    REAPER.get_or_init(|| {
        let (tx, rx) = sync_channel::<Vec<u8>>(MAX_QUEUED_FRAMES);
        let _ = std::thread::Builder::new()
            .name("frame-reaper".into())
            .spawn(move || rx.into_iter().for_each(drop));
        tx
    })
}

struct FrameQueue {
    pending: VecDeque<QueuedFrame>,
    last: Option<u64>,
    waiting: bool,
    notified: bool,
    last_polled: Instant,
    samples: [u32; LATENCY_SAMPLES],
    count: usize,
    since: Instant,
}

impl Default for FrameQueue {
    fn default() -> Self {
        Self {
            pending: VecDeque::with_capacity(MAX_QUEUED_FRAMES),
            last: None,
            waiting: false,
            notified: false,
            last_polled: Instant::now(),
            samples: [0; LATENCY_SAMPLES],
            count: 0,
            since: Instant::now(),
        }
    }
}

impl FrameQueue {
    // A delta is useful only on top of the frame queued just before it.
    fn accepts_delta(&self, continuous: bool, seq: u64) -> bool {
        !self.waiting
            && self.last.is_some()
            && (!continuous || self.last.and_then(|last| last.checked_add(1)) == Some(seq))
            && self.pending.len() < MAX_QUEUED_FRAMES
    }

    fn idle(&self) -> bool {
        self.last_polled.elapsed() >= IDLE_QUEUE
    }

    fn pop(&mut self, mid: u32) -> Vec<u8> {
        let now = Instant::now();
        self.last_polled = now;
        // Also after an empty read: nothing is pending, so the next frame must signal.
        self.notified = false;
        let Some(mut frame) = self.pending.pop_front() else {
            return Vec::new();
        };
        self.samples[self.count % LATENCY_SAMPLES] = now
            .duration_since(frame.received)
            .as_micros()
            .min(u32::MAX as u128) as u32;
        self.count += 1;
        if now.duration_since(self.since) >= Duration::from_secs(5) {
            let samples = &mut self.samples[..self.count.min(LATENCY_SAMPLES)];
            let [p50_us, p95_us, p99_us] = latency_percentiles(samples);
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
    fn update(&self, event: InputEvent) {
        *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(event);
        self.ready.notify_one();
    }

    pub fn take(&self) -> Option<InputEvent> {
        self.latest.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

pub(crate) struct Session {
    pub info: SessionInfoDto,
    pub desktop_held: DesktopHold,
    pub(crate) winlogon_control: bool,
    // Restore display modes before removing temporary virtual outputs.
    pub host_display: crate::host::privacy::DisplayControls,
    pub display_requests: crate::display::Pending,
    pub restore_subscription: bool,
    pub temporary: Arc<crate::display::Temporary>,
    pub display_epoch: u64,
    pub vdd_request: Option<(String, VddReply)>,
    pub window_moves: crate::window_move::Requests,
    pub sender: Option<mpsc::Sender<WireMessage>>,
    pub motion: Arc<PointerMotion>,
    pub clipboard: Option<crate::clipboard::Outbound>,
    pub clipboard_auto_sync: Option<bool>,
    pub clipboard_pull: Option<Instant>,
    pub clipboard_epoch: u64,
    pub clipboard_sent: crate::clipboard::Sent,
    pub clipboard_gate: Arc<tokio::sync::Mutex<()>>,
    pub request_reconnect: Option<oneshot::Sender<()>>,
    stop: Option<oneshot::Sender<()>>,
    pub host_input: Option<crate::host::HostSessionGuard>,
    pub devices: tailnet_desk_service::DeviceSession,
    pub remember: crate::device_access::ViewerAccess,
    pub peer: Option<VerifiedPeer>,
    pub endpoint: Option<(SocketAddr, String)>,
    pub remote_id: String,
    pub subscribed: Vec<u32>,
    pub window_gate: Arc<tokio::sync::Mutex<()>>,
    pub change: Option<oneshot::Sender<R<Vec<u32>>>>,
    streams: HashMap<u32, Arc<Mutex<FrameQueue>>>,
    last_request: HashMap<u32, Instant>,
    input_owner: Option<String>,
    pub window_monitors: WindowMonitors,
    next_window: u32,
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
            restore_subscription: false,
            temporary: Arc::default(),
            devices: Default::default(),
            remember: Default::default(),
            desktop_held: DesktopHold::default(),
            winlogon_control: false,
            display_epoch: 0,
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
            clipboard_sent: Default::default(),
            clipboard_gate: Arc::default(),
            request_reconnect: None,
            stop: Some(stop),
            host_input: None,
            peer: None,
            endpoint: None,
            streams: HashMap::new(),
            window_gate: Arc::default(),
            change: None,
            last_request: HashMap::new(),
            input_owner: None,
            window_monitors: WindowMonitors::new(),
            next_window: 0,
        }
    }
    pub fn reset_display(&mut self) {
        self.motion.take();
        self.window_moves.revoke();
        self.streams.clear();
        self.input_owner = None;
        self.last_request.clear();
        if let Some(tx) = self.change.take() {
            let _ = tx.send(Err("Monitor layout changed".into()));
        }
    }
    pub(crate) fn viewer_desktop(
        &mut self,
        desktop: DesktopKind,
        controllable: bool,
        blocked: bool,
    ) {
        self.info.active_desktop = desktop;
        if !controllable || blocked || desktop != DesktopKind::Default {
            self.window_moves.revoke();
        }
        self.info.uipi_blocked = blocked;
        self.winlogon_control = desktop == DesktopKind::Winlogon && controllable && !blocked;
        self.desktop_held.set(
            !controllable || blocked || !(desktop == DesktopKind::Default || self.winlogon_control),
        );
        self.info.display_state = if self.desktop_held.get() {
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
    pub fn revoke_clipboard(&mut self) {
        self.clipboard_pull = None;
        self.clipboard_epoch = self.clipboard_epoch.wrapping_add(1);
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
    pub fn apply_subscription(&mut self, ids: Vec<u32>) -> R<()> {
        self.validate_ids(&ids)?;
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

    // Cheap check made before the viewer payload is copied. Keyframes always
    // pass, so a window that is about to open has a picture to start from.
    pub(crate) fn admit_frame(&mut self, mid: u32, seq: u64, key: bool) -> R<bool> {
        if key {
            return Ok(true);
        }
        let continuous = self.multi();
        let open = self.info.open_monitor_ids.contains(&mid);
        let mut stream = self
            .streams
            .entry(mid)
            .or_default()
            .lock()
            .map_err(|_| "Frame queue unavailable")?;
        if open && stream.accepts_delta(continuous, seq) {
            return Ok(true);
        }
        // Dropping a delta breaks the chain. Without a window, keep what is
        // queued and ask for a keyframe once one opens (install_windows).
        stream.waiting = true;
        if open {
            stream.pending.clear();
            drop(stream);
            self.request_keyframe(mid);
        }
        Ok(false)
    }

    // Keep dependent deltas in order. Only a keyframe can supersede the queue.
    pub(crate) fn queue_received(
        &mut self,
        mid: u32,
        seq: u64,
        key: bool,
        data: Vec<u8>,
        received: Instant,
    ) -> R<bool> {
        let continuous = self.multi();
        let mut stream = self
            .streams
            .entry(mid)
            .or_default()
            .lock()
            .map_err(|_| "Frame queue unavailable")?;
        if key {
            stream.pending.clear();
            stream.waiting = false;
        } else if !stream.accepts_delta(continuous, seq)
            || stream.pending.iter().map(|f| f.data.len()).sum::<usize>() + data.len()
                > 64 * 1024 * 1024
        {
            stream.waiting = true;
            stream.pending.clear();
            drop(stream);
            self.request_keyframe(mid);
            return Ok(false);
        }
        stream.last = Some(seq);
        stream.pending.push_back(QueuedFrame { received, data });
        Ok(true)
    }

    // Callers must not hold this monitor's queue lock.
    fn request_keyframe(&mut self, mid: u32) {
        if self
            .streams
            .get(&mid)
            .is_some_and(|queue| queue.lock().is_ok_and(|s| s.idle()))
        {
            return;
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
        }
    }

    pub fn retry_keyframe(&mut self) {
        for i in 0..self.subscribed.len() {
            let mid = self.subscribed[i];
            if !self.info.open_monitor_ids.contains(&mid) {
                continue;
            }
            if self
                .streams
                .get(&mid)
                .is_some_and(|queue| queue.lock().is_ok_and(|s| s.waiting))
            {
                self.request_keyframe(mid);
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
        self.info.state = "reconnecting".into();
        self.input_owner = None;
        self.motion.take();
        true
    }

    pub(crate) fn suspend_viewer(&mut self, attempt: u8) {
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
        self.info.reconnect_max = 5;
        self.sender.take();
        self.motion.take();
        self.clipboard.take();
        self.clipboard_pull = None;
        self.request_reconnect.take();
        self.vdd_request.take();
        self.input_owner = None;
        self.streams.clear();
        self.subscribed.clear();
        self.last_request.clear();
        if let Some(change) = self.change.take() {
            let _ = change.send(Err("Monitor subscription interrupted".into()));
        }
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
        // A different consumer has no reference frame for the previous window's deltas.
        for (label, monitors) in &windows {
            for &mid in monitors {
                let owner = self.owner(mid);
                if owner.is_none() {
                    // The idle period starts when a window first takes the queue.
                    if let Some(Ok(mut queue)) = self.streams.get(&mid).map(|q| q.lock()) {
                        queue.last_polled = Instant::now();
                    }
                } else if owner != Some(label.as_str()) {
                    self.last_request.remove(&mid);
                    self.streams.insert(
                        mid,
                        Arc::new(Mutex::new(FrameQueue {
                            waiting: true,
                            ..Default::default()
                        })),
                    );
                }
            }
        }
        self.window_monitors = windows;
        self.info.open_monitor_ids = ids;
        if let Some(&first) = self.info.open_monitor_ids.first() {
            self.info.active_monitor_id = first;
        }
        self.retry_keyframe();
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
            self.input_owner = None;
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

type HostSession = Session;
type ViewerSession = Session;
pub(crate) struct Inner {
    run: String,
    shutting_down: bool,
    pub host_generation: u64,
    pub pin_generation: u64,
    pub host: Option<Host>,
    pub service_host: Option<crate::host::bridge::Snapshot>,
    pub service_failures: u8,
    pub firewall: Option<Scope>,
    pub credential: Option<(Scope, Arc<PinCredential>)>,
    pending: Vec<Pending>,
    attempt: Option<String>,
    pub(crate) incoming: Option<HostSession>,
    pub(crate) resume: Option<resume::ResumeTicket>,
    pub active_viewer: Option<String>,
    outgoing: HashMap<String, (String, oneshot::Sender<()>)>,
    pub viewers: HashMap<String, ViewerSession>,
    pub prefs: UiPreferencesDto,
}

impl Inner {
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
        self.prefs.clone_from(prefs);
        // Any listeners must only see global settings. Paths stay on main IPC.
        let mut public = prefs.clone();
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
    pub fn config(&self) -> HostConfigDto {
        if let Some(snapshot) = &self.service_host {
            let mut config = snapshot.config.clone();
            config.firewall_rule_active = self.firewall.is_some();
            return config;
        }
        HostConfigDto {
            enabled: self.host.is_some(),
            bind_ip: self.host.as_ref().map(|h| h.scope.ip.to_string()),
            port: DEFAULT_PORT,
            require_approval_popup: self.credential.is_none(),
            auth_modes: if self.credential.is_some() {
                vec![AuthMode::HostApprovalPopup, AuthMode::UnattendedPin]
            } else {
                vec![AuthMode::HostApprovalPopup]
            },
            unattended_pin_configured: self.credential.is_some(),
            host_fingerprint_sha256: self.host.as_ref().map(|h| h.fingerprint.clone()),
            firewall_rule_active: self.firewall.is_some(),
            uac_control_ready: false,
            allow_uac_control: false,
            allow_host_curtain: self.prefs.allow_host_curtain,
            recovery: Default::default(),
        }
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
        self.pending.retain_mut(|p| {
            !(p.deadline <= now
                || p.peer.is_expired(unix)
                || p.reply.is_closed()
                || self.host.as_ref().map(|h| h.generation) != Some(p.generation))
        });
    }
    fn invalidate_resume(&mut self) {
        self.resume.take();
        if self
            .host_session()
            .is_some_and(|v| v.state == "reconnecting")
        {
            self.incoming.take();
        }
    }
    pub fn stop_host(&mut self) {
        self.invalidate_resume();
        // Revoke synchronously, before cancellation reaches the listener task.
        if let Some(session) = self.incoming.as_mut() {
            session.revoke_clipboard();
            session.clipboard.take();
        }
        // Cancelling the listener drops IncomingSession, which publishes teardown.
        self.host.take();
        self.pending.clear();
    }
    pub fn reconcile(&mut self, scope: Option<&Scope>) {
        if self.host.as_ref().is_some_and(|h| Some(&h.scope) != scope) {
            self.host_generation += 1;
            self.stop_host();
        }
        if self
            .credential
            .as_ref()
            .is_some_and(|(s, _)| Some(s) != scope)
        {
            self.pin_generation += 1;
            self.invalidate_resume();
            self.credential = None;
        }
        if self.firewall.as_ref() != scope {
            self.firewall = None;
        }
    }
    pub fn commit_host(&mut self, g: u64, host: Host) -> R<HostConfigDto> {
        if self.host_generation != g {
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
        self.invalidate_resume();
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
    pub(crate) pending_device_reset: Arc<Mutex<bool>>,
    pub(crate) service_gate: Arc<Mutex<()>>,
    pub(crate) preferences_gate: Arc<Mutex<()>>,
    pub(crate) firewall_gate: Arc<tokio::sync::Mutex<()>>,
}
impl Default for AppState {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                run: random_id(),
                shutting_down: false,
                host_generation: 0,
                pin_generation: 0,
                host: None,
                service_host: None,
                service_failures: 0,
                firewall: None,
                credential: None,
                pending: vec![],
                attempt: None,
                incoming: None,
                resume: None,
                active_viewer: None,
                outgoing: HashMap::new(),
                viewers: HashMap::new(),
                prefs: UiPreferencesDto::default(),
            })),
            pin_gate: Arc::new(Semaphore::new(1)),
            limiter: Arc::new(Mutex::new(AuthRateLimiter::new(5, 600, 900))),
            host_gate: Arc::default(),
            pending_device_reset: Arc::default(),
            service_gate: Arc::default(),
            transfers: Default::default(),
            preferences_gate: Arc::default(),
            firewall_gate: Arc::default(),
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
        if let Ok(mut s) = self.state.lock() {
            match &self.peer {
                Some(peer) if s.outgoing.get(peer).map(|(id, _)| id) == Some(&self.id) => {
                    s.outgoing.remove(peer);
                }
                None if s.attempt.as_ref() == Some(&self.id) => {
                    s.attempt = None;
                }
                _ => {}
            }
        }
    }
}
impl Reservation {
    pub fn activate(self, mut session: Session) -> R<()> {
        let mut s = self.state.lock()?;
        let peer = &session.info.peer_id;
        if s.shutting_down
            || self.peer.as_ref() != Some(peer)
            || s.outgoing.get(peer).map(|(id, _)| id) != Some(&self.id)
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
    pub fn activate_host(self, mut session: Session, host: u64, pin: Option<u64>) -> R<()> {
        let mut s = self.state.lock()?;
        if s.shutting_down
            || s.attempt.as_ref() != Some(&self.id)
            || s.incoming.is_some()
            || session.info.session_id != self.id
            || s.host.as_ref().map(|h| h.generation) != Some(host)
            || pin.is_some_and(|p| s.pin_generation != p || s.credential.is_none())
        {
            return Err("Connection cancelled".into());
        }
        s.attempt = None;
        session.info.is_host = true;
        session.set_curtain_permission(s.prefs.allow_host_curtain);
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
        tailnet: TailnetStatus,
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
            active_session: viewers.first().or(host_session.as_ref()).cloned(),
            host_session,
            viewer_sessions: viewers,
            pending_approvals,
            device_access: Default::default(),
        })
    }
    pub(crate) fn begin_host(&self, enabled: bool) -> R<u64> {
        let mut s = self.lock()?;
        if s.service_host.is_some() {
            return Err("Service owns hosting".into());
        }
        if s.shutting_down {
            return Err("Application closing".into());
        }
        s.host_generation += 1;
        if !enabled {
            s.stop_host();
        }
        Ok(s.host_generation)
    }
    pub(crate) fn begin_pin(&self, enabled: bool) -> R<u64> {
        let mut s = self.lock()?;
        if s.service_host.is_some() {
            return Err("Service owns hosting".into());
        }
        s.pin_generation += 1;
        s.invalidate_resume();
        if !enabled {
            s.credential = None
        }
        Ok(s.pin_generation)
    }
    pub(crate) fn approval(
        &self,
        peer: VerifiedPeer,
        generation: u64,
        can_remember: bool,
        view_only: bool,
    ) -> R<(PendingApprovalDto, oneshot::Receiver<ApprovalDecision>)> {
        let mut s = self.lock()?;
        s.expire();
        let now = now_unix()?;
        let host = s.host.as_ref().ok_or("Host disabled")?;
        if peer.is_expired(now)
            || peer.peer_id.is_empty()
            || host.generation != generation
            || peer.tailnet_name != host.scope.network
            || s.pending.len() >= 8
            || s.pending.iter().any(|p| p.peer.peer_id == peer.peer_id)
        {
            return Err("Invalid approval".into());
        }
        validate_bind_addr((peer.tailscale_ip, DEFAULT_PORT).into()).map_err(|e| e.to_string())?;
        let ttl = peer
            .ttl_secs
            .saturating_sub(now.saturating_sub(peer.verified_at_unix))
            .min(30);
        let deadline = Instant::now() + Duration::from_secs(ttl);
        let dto = PendingApprovalDto {
            request_id: s.id(),
            peer_id: peer.peer_id.clone(),
            peer_name: peer.host_name.clone(),
            peer_ip: peer.tailscale_ip.to_string(),
            requested_at_unix: now,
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
                let _ = s.pending.remove(i).reply.send(ApprovalDecision::Denied);
            }
        });
        Ok((dto, rx))
    }
    pub(crate) fn respond_approval(&self, id: &str, allow: bool, remember: bool) -> R<bool> {
        let mut s = self.lock()?;
        s.expire();
        let Some(i) = s.pending.iter().position(|p| p.dto.request_id == id) else {
            return Ok(false);
        };
        let pending = s.pending.remove(i);
        let decision = ApprovalDecision::new(allow, remember && pending.dto.can_remember);
        Ok(pending.reply.send(decision).is_ok())
    }
    pub(crate) fn cancel_connect(&self, peer: &str) -> bool {
        let Some((_, tx)) = self.lock().ok().and_then(|mut s| s.outgoing.remove(peer)) else {
            return false;
        };
        let _ = tx.send(());
        true
    }
    pub(crate) fn pending_approvals(&self) -> R<Vec<PendingApprovalDto>> {
        let mut s = self.lock()?;
        s.expire();
        Ok(s.pending.iter().map(|p| p.dto.clone()).collect())
    }
    pub(crate) fn reserve(&self) -> R<Reservation> {
        let mut s = self.lock()?;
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
        s.outgoing.insert(peer.into(), (id.clone(), cancel));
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
    }

    pub(crate) fn disconnect_host(&self) -> R<Option<SessionInfoDto>> {
        let id = self.lock()?.host_session().map(|v| v.session_id.clone());
        Ok(self.disconnect(id.as_deref())?.map(|(info, _)| info))
    }
    pub(crate) fn disconnect(
        &self,
        id: Option<&str>,
    ) -> R<Option<(SessionInfoDto, WindowMonitors)>> {
        let Some(id) = id else { return Ok(None) };
        let mut state = self.lock()?;
        let ended = if state.host_session().is_some_and(|v| v.session_id == id) {
            state.resume.take();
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
        session.send(WireMessage::SessionControl(command))?;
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
        let ids = state.check_viewer(label, id)?;
        let s = state.session(id)?;
        if event == InputEvent::ReleaseAllKeys {
            return s.release_owner(label);
        }
        if matches!(event, InputEvent::KeyChord { .. })
            || matches!(event, InputEvent::MouseMove { monitor_id, norm_x, norm_y }
                if !ids.contains(&monitor_id) || !(0.0..=1.0).contains(&norm_x) || !(0.0..=1.0).contains(&norm_y))
        {
            return Err("Invalid viewer input".into());
        }
        if s.info.state != "connected"
            || !s.allows_input()
            || ids.is_empty()
            || !ids.iter().all(|mid| s.subscribed.contains(mid))
            || s.change.is_some()
        {
            return Ok(false);
        }
        // A press or wheel event is the second half of a positioned action.
        // Ownership may have changed after the preceding MouseMove.
        if matches!(
            event,
            InputEvent::MouseButton { .. } | InputEvent::MouseWheel { .. }
        ) && s.input_owner.as_deref() != Some(label)
        {
            return Ok(false);
        }
        if let Some(old) = s.input_owner.clone().filter(|owner| owner != label) {
            s.release_owner(&old)?;
        }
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
        s.input_owner = Some(label.to_owned());
        Ok(true)
    }

    pub(crate) fn input(&self, id: &str, event: InputEvent) -> Result<bool, String> {
        let mut state = self.lock()?;
        let session = state.session(id)?;
        if session.info.state != "connected" {
            return Ok(false);
        }
        if let InputEvent::KeyChord { ref steps } = event {
            if session.change.is_some()
                || !session
                    .info
                    .capabilities
                    .iter()
                    .any(|c| c == tailnet_desk_protocol::EXT_QUICK_ACTION_CHORD)
                || !crate::host::valid_action(steps)
            {
                return Err("Unavailable quick action".into());
            }
        }
        if !session.allows_input() && event != InputEvent::ReleaseAllKeys {
            return Ok(false);
        }
        session.send_input(event)?;
        Ok(true)
    }
}
