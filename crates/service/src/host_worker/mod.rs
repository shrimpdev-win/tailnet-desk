//! Active-console headless `SYSTEM` host engine (`tailnet-desk-svc --host-worker <nonce>`).
mod clipboard;
mod display;
mod files;
mod hotkey;
pub use files::serve_local_selection;
mod session;
mod video;

use crate::{
    current_session, is_running_as_system, live_console, query_active_console_session_id,
    query_active_input_desktop,
    store::{self, DeviceAttempt, DeviceAuth, DeviceSession, HostStore, SettingsScope},
    worker_ipc::{
        connect_worker_pipe, recv_worker_message, send_worker_message, validate_worker_nonce,
        worker_pipe_name, Envelope, WorkerCommand, WorkerReply,
    },
    ServiceError,
};
use rand::{rngs::OsRng, RngCore};
use session::{
    is_desktop_controllable, is_transient_error, now_unix, read_pre_auth, run_active_session,
    validate_monitors, write_wire_message, ActiveSessionArgs, SessionShared,
};
use sha2::{Digest, Sha256};
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};
use tailnet_desk_capture::{CaptureError, MultiMonitorCaptureManager};
use tailnet_desk_protocol::{
    ApprovalDecision, AuthMode, AuthStatus, Capability, DesktopKind, ErrorCode, MonitorInfo,
    ServiceApprovalItem, ServiceHostOptions, ServiceHostSession, WireMessage, DEFAULT_PORT,
    EXT_CLIPBOARD_IMAGE, EXT_CLIPBOARD_SYNC, EXT_DESKTOP_STATE, EXT_DISPLAY_MODE,
    EXT_FILE_TRANSFER, EXT_HOST_CURTAIN, EXT_HOST_PRIVACY_PAUSE, EXT_MULTI_MONITOR_STREAM,
    EXT_QUICK_ACTION_CHORD, EXT_REMEMBER_DEVICE, EXT_SESSION_RESUME, EXT_VIRTUAL_DISPLAY,
    PROTOCOL_VERSION,
};
use tailnet_desk_tailnet::{
    validate_tailscale_ip, AuthRateLimiter, CliTailscaleClient, PinCredential, TailnetStatus,
    TailnetTlsListener, TailnetTlsStream, TailscaleClient, VerifiedPeer,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::{oneshot, watch, Semaphore},
    task::JoinSet,
    time::{timeout, Instant},
};
use zeroize::Zeroizing;

const APPROVAL_TIMEOUT: Duration = Duration::from_secs(30);
const RESUME_GRACE: Duration = Duration::from_secs(30);
const CONSOLE_GRACE: Duration = Duration::from_secs(2);

const SUPPORTED_EXTRA_EXTENSIONS: &[&str] = &[
    EXT_REMEMBER_DEVICE,
    EXT_DISPLAY_MODE,
    EXT_HOST_CURTAIN,
    EXT_HOST_PRIVACY_PAUSE,
    tailnet_desk_protocol::EXT_MOVE_WINDOW,
    tailnet_desk_protocol::EXT_MOVE_FOREGROUND_WINDOW,
    tailnet_desk_protocol::EXT_HOST_FILE_PICKER,
    tailnet_desk_protocol::EXT_REMOTE_FILE_REVEAL,
];

const SUPPORTED_EXTENSIONS: &[&str] = &[
    EXT_MULTI_MONITOR_STREAM,
    EXT_DESKTOP_STATE,
    EXT_VIRTUAL_DISPLAY,
    EXT_SESSION_RESUME,
    EXT_CLIPBOARD_SYNC,
    EXT_CLIPBOARD_IMAGE,
    EXT_FILE_TRANSFER,
    EXT_QUICK_ACTION_CHORD,
];

pub(crate) fn negotiate_extensions(offered: &[String]) -> Vec<String> {
    let mut selected: Vec<String> = SUPPORTED_EXTENSIONS
        .iter()
        .filter(|&&ext| offered.iter().any(|o| o == ext))
        .map(|&ext| ext.to_owned())
        .collect();
    if !selected.iter().any(|e| e == EXT_DESKTOP_STATE)
        || !selected.iter().any(|e| e == EXT_MULTI_MONITOR_STREAM)
    {
        selected.retain(|e| e != EXT_VIRTUAL_DISPLAY);
    }
    selected
}

fn negotiate_extra(selected: &[String], extra_extensions: &[String]) -> Vec<String> {
    let mut extra: Vec<String> = SUPPORTED_EXTRA_EXTENSIONS
        .iter()
        .filter(|&&ext| extra_extensions.iter().any(|e| e == ext))
        .map(|&ext| ext.to_owned())
        .collect();
    tailnet_desk_protocol::restrict_window_move_extensions(selected, &mut extra);
    tailnet_desk_protocol::restrict_file_extensions(selected, &mut extra);
    let has = |name: &str| selected.iter().any(|e| e == name);
    extra.retain(|e| match e.as_str() {
        EXT_DISPLAY_MODE => {
            has(EXT_DESKTOP_STATE) && has(EXT_MULTI_MONITOR_STREAM) && has(EXT_VIRTUAL_DISPLAY)
        }
        EXT_HOST_CURTAIN | EXT_HOST_PRIVACY_PAUSE => has(EXT_DESKTOP_STATE),
        _ => true,
    });
    extra
}

fn random_hex_128() -> String {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    let mut out = String::with_capacity(32);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Fixed-size 43-character RFC 4648 base64url ticket without padding.
pub(crate) fn encode_resume_ticket(random: &[u8; 32]) -> Zeroizing<String> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = Zeroizing::new(String::with_capacity(43));
    for chunk in random.chunks(3) {
        let word = u32::from_be_bytes([0, chunk[0], chunk[1], chunk.get(2).copied().unwrap_or(0)]);
        for shift in [18, 12, 6, 0].into_iter().take(chunk.len() + 1) {
            out.push(ALPHABET[((word >> shift) & 63) as usize] as char);
        }
    }
    out
}

/// Constant-time digest/token comparison hardened against compiler short-circuiting.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff = std::hint::black_box(diff | std::hint::black_box(x ^ y));
    }
    std::hint::black_box(diff) == 0
}

fn non_view_capabilities(caps: &[Capability]) -> Vec<Capability> {
    caps.iter()
        .copied()
        .filter(|c| *c != Capability::ViewOnly)
        .collect()
}

#[derive(Clone, PartialEq, Eq)]
struct HostScope {
    ip: Ipv4Addr,
    network: String,
    self_peer_id: Option<String>,
    host_name: String,
}

impl HostScope {
    fn from_status(status: &TailnetStatus) -> Result<Self, String> {
        if !status.installed || !status.running {
            return Err("Tailscale is offline".into());
        }
        let ip: Ipv4Addr = status
            .self_ip
            .as_deref()
            .ok_or("Missing local Tailscale IP")?
            .parse()
            .map_err(|_| "Invalid local Tailscale IP")?;
        validate_tailscale_ip(ip).map_err(|e| e.to_string())?;
        let network = status
            .tailnet_name
            .clone()
            .filter(|s| !s.is_empty())
            .ok_or("Missing tailnet name")?;
        let host_name = status
            .self_host_name
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "tailnet-desk".into());
        Ok(Self {
            ip,
            network,
            self_peer_id: status.self_peer_id.clone().filter(|id| !id.is_empty()),
            host_name,
        })
    }
}

struct PendingApproval {
    item: ServiceApprovalItem,
    peer_expires: VerifiedPeer,
    deadline: Instant,
    reply: oneshot::Sender<ApprovalDecision>,
}

#[derive(Default)]
pub(super) struct TemporaryDisplays {
    closed: bool,
    display: display::DisplayControls,
    ids: Vec<u32>,
}

impl TemporaryDisplays {
    fn close(&mut self) -> Vec<u32> {
        self.closed = true;
        self.display.close();
        std::mem::take(&mut self.ids)
    }

    // Registration and closure share a lock, including across resume grace.
    fn register(&mut self, id: u32) -> bool {
        if self.closed {
            return false;
        }
        if !self.ids.contains(&id) {
            self.ids.push(id);
        }
        true
    }
}

pub(super) type TempVddList = Arc<Mutex<TemporaryDisplays>>;

fn close_displays(list: &TempVddList) -> Vec<u32> {
    list.lock().unwrap_or_else(|e| e.into_inner()).close()
}

// Neither a machine-wide host with a console PIN nor an admin PIN on a
// console-only host grants machine-wide access.
fn session_scope(host: SettingsScope, proof: SettingsScope) -> Option<SettingsScope> {
    use SettingsScope::{Admin, Console};
    match (host, proof) {
        (Admin, Admin) => Some(Admin),
        (Console(hash), Admin) | (Admin, Console(hash)) => Some(Console(hash)),
        (Console(a), Console(b)) if a == b => Some(Console(a)),
        _ => None,
    }
}

fn permits_desktop(
    scope: SettingsScope,
    desktop: DesktopKind,
    active: impl FnOnce() -> Option<SettingsScope>,
    allow_uac: bool,
) -> bool {
    let desktop_ok =
        desktop == DesktopKind::Default || (allow_uac && desktop == DesktopKind::Winlogon);
    match scope {
        SettingsScope::Admin => desktop_ok,
        SettingsScope::Console(_) => desktop_ok && active() == Some(scope),
        SettingsScope::LocalUser => desktop == DesktopKind::Default,
        SettingsScope::Unbound => false,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ScopeCheck {
    Ready,
    Held,
    Missing,
    Revoked,
}

impl ScopeCheck {
    fn console(expected: u32, actual: u32) -> Self {
        match actual {
            0 | u32::MAX => Self::Missing,
            id if id == expected => Self::Ready,
            _ => Self::Revoked,
        }
    }

    fn desktop(
        scope: SettingsScope,
        desktop: DesktopKind,
        user: impl FnOnce() -> Option<SettingsScope>,
        allow_uac: bool,
    ) -> Self {
        if let SettingsScope::Console(_) = scope {
            let active = user();
            if active.is_some_and(|other| other != scope) {
                return Self::Revoked;
            }
            if desktop == DesktopKind::ScreenSaver {
                return Self::Held;
            }
            if desktop == DesktopKind::Unknown || active.is_none() {
                return Self::Missing;
            }
            // When UAC control is off (or view-only), pause I/O on Winlogon
            // without disconnecting so the session resumes cleanly on Default.
            if desktop == DesktopKind::Winlogon && !allow_uac {
                return Self::Held;
            }
            return Self::Ready;
        }
        if desktop == DesktopKind::Unknown {
            Self::Missing
        } else {
            Self::Ready
        }
    }

    fn expires(self, missing_since: &mut Option<Instant>, now: Instant) -> bool {
        if self == Self::Missing {
            return now.duration_since(*missing_since.get_or_insert(now)) >= CONSOLE_GRACE;
        }
        *missing_since = None;
        self == Self::Revoked
    }
}

struct ResumeTicket {
    digest: Zeroizing<[u8; 32]>,
    devices: DeviceSession,
    marker: Arc<()>,
    peer_id: String,
    tailnet_name: String,
    peer_ip: Ipv4Addr,
    pin_generation: u64,
    session_id: String,
    view_only: bool,
    extensions: Vec<String>,
    capabilities: Vec<Capability>,
    expires_at: Option<Instant>,
    temporary_vdd: TempVddList,
}

#[derive(Clone)]
struct ResumeSlot {
    scope: SettingsScope,
    marker: Arc<()>,
    session_id: String,
    deadline: Instant,
}

struct ActiveSlot {
    privacy: Arc<display::PrivacyGate>,
    paused_at: u32,
    scope: SettingsScope,
    scope_held: Arc<AtomicBool>,
    missing_since: Option<Instant>,
    summary: ServiceHostSession,
    cancel: Option<oneshot::Sender<()>>,
    temporary_vdd: TempVddList,
}

impl ActiveSlot {
    fn summary(&self) -> ServiceHostSession {
        let mut summary = self.summary.clone();
        let displays = self.temporary_vdd.lock().unwrap_or_else(|p| p.into_inner());
        summary.privacy_paused = self.privacy.paused();
        summary.host_curtain_active = displays.display.active();
        summary
    }
}

struct WorkerInner {
    bind_ip: Option<String>,
    fingerprint: Option<String>,
    options: ServiceHostOptions,
    credential: Option<(SettingsScope, Arc<PinCredential>)>,
    pin_generation: u64,
    attempt_in_flight: Option<String>,
    active: Option<ActiveSlot>,
    resume: Option<ResumeTicket>,
    pending: Vec<PendingApproval>,
}

pub(crate) struct WorkerState {
    store: HostStore,
    config_watch: Mutex<store::watch::ConfigWatch>,
    inner: Mutex<WorkerInner>,
    limiter: Arc<Mutex<AuthRateLimiter>>,
    pin_gate: Arc<Semaphore>,
    files: files::FileTransferRegistry,
}

impl WorkerState {
    pub(crate) fn new(store: HostStore) -> Self {
        let config = store.load_config().unwrap_or_default();
        let cred = store
            .scoped_pin()
            .ok()
            .flatten()
            .map(|(scope, pin)| (scope, Arc::new(pin)));
        let fp = store.load_fingerprint();
        Self {
            store,
            config_watch: Mutex::default(),
            inner: Mutex::new(WorkerInner {
                bind_ip: None,
                fingerprint: fp,
                options: config.options,
                credential: cred,
                pin_generation: 0,
                attempt_in_flight: None,
                active: None,
                resume: None,
                pending: Vec::new(),
            }),
            limiter: Arc::new(Mutex::new(AuthRateLimiter::new(5, 600, 900))),
            pin_gate: Arc::new(Semaphore::new(1)),
            files: files::FileTransferRegistry::new(),
        }
    }

    pub(super) fn files(&self) -> &files::FileTransferRegistry {
        &self.files
    }

    pub(crate) fn can_attach_file_stream(&self, session_id: &str, peer: &VerifiedPeer) -> bool {
        let scope = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner
                .active
                .as_ref()
                .filter(|a| {
                    a.summary.session_id == session_id
                        && !a.scope_held.load(Ordering::Acquire)
                        && !a.privacy.paused()
                        && a.summary.state == "connected"
                        && a.summary.active_desktop == DesktopKind::Default
                        && !a.summary.view_only
                        && a.summary.peer_id == peer.peer_id
                        && a.summary.peer_ip == peer.tailscale_ip.to_string()
                })
                .map(|a| a.scope)
        };
        scope.is_some_and(|scope| {
            crate::console_desktop() == DesktopKind::Default
                && permits_desktop(
                    scope,
                    DesktopKind::Default,
                    SettingsScope::active_console,
                    false,
                )
                && self
                    .host_scope()
                    .and_then(|host| session_scope(host, scope))
                    == Some(scope)
        })
    }

    pub(super) fn options(&self) -> ServiceHostOptions {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .options
            .clone()
    }

    fn allows_uac_locked(store: &HostStore, inner: &WorkerInner) -> bool {
        if store.is_system_store() {
            store::check_uac_control_policy()
        } else {
            inner.options.allow_uac_control
        }
    }

    pub(crate) fn allows_uac_control(&self) -> bool {
        if self.store.is_system_store() {
            store::check_uac_control_policy()
        } else {
            self.options().allow_uac_control
        }
    }

    fn permits_now(&self, scope: SettingsScope) -> bool {
        self.permits_now_for(scope, false)
    }

    fn permits_now_for(&self, scope: SettingsScope, view_only: bool) -> bool {
        permits_desktop(
            scope,
            crate::console_desktop(),
            SettingsScope::active_console,
            !view_only && self.allows_uac_control(),
        )
    }

    pub(crate) fn set_options(&self, options: ServiceHostOptions) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = &inner.active {
            active
                .temporary_vdd
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .display
                .set_allowed(options.allow_host_curtain);
        }
        inner.options = options;
    }

    fn set_privacy(&self, paused: Option<bool>, hotkey: Option<(&TempVddList, u32)>) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(active) = inner.active.as_mut() else {
            return false;
        };
        if let Some((list, time)) = hotkey {
            if !Arc::ptr_eq(list, &active.temporary_vdd) {
                return false;
            }
            // A key already queued when the host paused cannot resume sharing.
            if active.privacy.paused() && !hotkey::after(time, active.paused_at) {
                return true;
            }
        }
        let paused = paused.unwrap_or_else(|| !active.privacy.paused());
        active.privacy.set(paused);
        if paused {
            active.paused_at = hotkey::ticks();
            self.files.cancel_session(&active.summary.session_id);
            active
                .temporary_vdd
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .display
                .pause();
        }
        true
    }

    pub(crate) fn reload_pin(&self) -> bool {
        let loaded = self.store.scoped_pin();
        let ok = loaded.is_ok();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.credential = loaded
            .ok()
            .flatten()
            .map(|(scope, pin)| (scope, Arc::new(pin)));
        inner.pin_generation = inner.pin_generation.wrapping_add(1);
        Self::invalidate_resume_locked(&mut inner);
        ok
    }

    fn set_listener_info(&self, ip: Option<String>, fingerprint: Option<String>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.bind_ip = ip;
        if fingerprint.is_some() {
            inner.fingerprint = fingerprint;
        }
    }

    pub(super) fn enforce_active_scope(&self, console: ScopeCheck, refresh: bool) {
        let mut watch = self.config_watch.lock().unwrap_or_else(|e| e.into_inner());
        if refresh {
            watch.invalidate();
        }
        let slot = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let policy_uac = Self::allows_uac_locked(&self.store, &inner);
            inner.active.as_ref().map(|active| {
                (
                    active.scope,
                    !active.summary.view_only && policy_uac,
                    active.scope_held.clone(),
                )
            })
        };
        let Some((scope, allow_uac, gate)) = slot else {
            return;
        };
        let check = if console == ScopeCheck::Ready {
            ScopeCheck::desktop(
                scope,
                crate::console_desktop(),
                SettingsScope::active_console,
                allow_uac,
            )
        } else {
            console
        };
        // Block queued I/O immediately, before a settings read can block.
        if check != ScopeCheck::Ready {
            gate.store(true, Ordering::Release);
        }
        let authorized = check != ScopeCheck::Revoked
            && watch
                .enabled_scope(&self.store)
                .and_then(|host| session_scope(host, scope))
                == Some(scope);
        self.disconnect_if(|slot| {
            // A resumed session has a new gate even when its ID is reused.
            let Some(active) = slot.filter(|a| Arc::ptr_eq(&a.scope_held, &gate)) else {
                return false;
            };
            if !authorized || check.expires(&mut active.missing_since, Instant::now()) {
                return true;
            }
            if check == ScopeCheck::Ready {
                gate.store(false, Ordering::Release);
            } else {
                self.files.cancel_session(&active.summary.session_id);
            }
            false
        });
    }

    fn host_scope(&self) -> Option<SettingsScope> {
        let (scope, config) = self.store.scoped_config().ok()??;
        config.enabled.then_some(scope)
    }

    fn pin_scope(&self) -> Option<SettingsScope> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .credential
            .as_ref()
            .map(|(scope, _)| *scope)
    }

    fn has_pin(&self) -> bool {
        self.pin_scope()
            .is_some_and(|scope| scope == SettingsScope::LocalUser || self.permits_now(scope))
    }

    fn auth_modes(&self, allow_approval_popup: bool) -> Vec<AuthMode> {
        let has_pin = self.has_pin();
        let mut modes = Vec::with_capacity(2);
        if allow_approval_popup {
            modes.push(AuthMode::HostApprovalPopup);
        }
        if has_pin {
            modes.push(AuthMode::UnattendedPin);
        }
        modes
    }

    fn prune_pending_locked(inner: &mut WorkerInner) {
        let now = Instant::now();
        let unix = now_unix();
        inner.pending.retain(|p| {
            p.deadline > now && !p.peer_expires.is_expired(unix) && !p.reply.is_closed()
        });
    }

    fn invalidate_resume_locked(inner: &mut WorkerInner) {
        if let Some(ticket) = inner.resume.take() {
            if inner
                .active
                .as_ref()
                .is_some_and(|a| a.summary.state == "reconnecting")
            {
                inner.active.take();
                let ids = close_displays(&ticket.temporary_vdd);
                session::cleanup_temporary_vdd(ids);
            }
        }
    }

    pub(crate) fn snapshot(&self) -> WorkerReply {
        let has_pin = self.has_pin();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_pending_locked(&mut inner);
        let allow_uac_control = Self::allows_uac_locked(&self.store, &inner);
        WorkerReply::Snapshot {
            bind_ip: inner.bind_ip.clone(),
            port: DEFAULT_PORT,
            unattended_pin_configured: has_pin,
            host_fingerprint_sha256: inner.fingerprint.clone(),
            allow_uac_control,
            active_session: inner.active.as_ref().map(ActiveSlot::summary),
            pending_approvals: inner.pending.iter().map(|p| p.item.clone()).collect(),
        }
    }

    pub(crate) fn create_approval(
        &self,
        peer: &VerifiedPeer,
        can_remember: bool,
        view_only: bool,
    ) -> Result<(ServiceApprovalItem, oneshot::Receiver<ApprovalDecision>), String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_pending_locked(&mut inner);
        if inner.pending.len() >= 4 {
            return Err("Too many pending approvals".into());
        }
        let item = ServiceApprovalItem {
            request_id: random_hex_128(),
            peer_id: peer.peer_id.clone(),
            peer_name: peer.host_name.clone(),
            peer_ip: peer.tailscale_ip.to_string(),
            requested_at_unix: now_unix(),
            can_remember,
            view_only,
        };
        let (tx, rx) = oneshot::channel();
        inner.pending.push(PendingApproval {
            item: item.clone(),
            peer_expires: peer.clone(),
            deadline: Instant::now() + APPROVAL_TIMEOUT,
            reply: tx,
        });
        Ok((item, rx))
    }

    pub(crate) fn respond_approval(&self, request_id: &str, allow: bool, remember: bool) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_pending_locked(&mut inner);
        let Some(pos) = inner
            .pending
            .iter()
            .position(|p| p.item.request_id == request_id)
        else {
            return false;
        };
        let entry = inner.pending.remove(pos);
        entry
            .reply
            .send(ApprovalDecision::new(
                allow,
                remember && entry.item.can_remember,
            ))
            .is_ok()
    }

    pub(crate) fn disconnect_active(&self) -> bool {
        self.disconnect_if(|_| true)
    }

    fn disconnect_if(&self, check: impl FnOnce(Option<&mut ActiveSlot>) -> bool) -> bool {
        let (cancel, cleanup_ids) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !check(inner.active.as_mut()) {
                return false;
            }
            self.files.cancel_all();
            inner.pending.clear();
            inner.resume.take();
            let Some(mut active) = inner.active.take() else {
                return false;
            };
            active.scope_held.store(true, Ordering::Release);
            let ids = close_displays(&active.temporary_vdd);
            (active.cancel.take(), ids)
        };
        if let Some(tx) = cancel {
            let _ = tx.send(());
        }
        session::cleanup_temporary_vdd(cleanup_ids);
        true
    }

    pub(super) fn update_session_summary(&self, summary: ServiceHostSession) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = inner.active.as_mut() {
            if active.summary.session_id == summary.session_id {
                active.summary = summary;
            }
        }
    }

    pub(super) fn update_resume_view_only(&self, session_id: &str, view_only: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = inner
            .resume
            .as_mut()
            .filter(|t| t.session_id == session_id && t.expires_at.is_none())
        {
            t.view_only = view_only;
        }
    }

    fn offer_resume(&self, peer: &VerifiedPeer) -> Result<Option<ResumeSlot>, String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if inner
            .resume
            .as_ref()
            .and_then(|t| t.expires_at)
            .is_some_and(|d| d <= now)
        {
            Self::invalidate_resume_locked(&mut inner);
        }
        let Some(active) = inner.active.as_ref() else {
            return Ok(None);
        };
        let slot = inner
            .resume
            .as_ref()
            .filter(|t| {
                t.pin_generation == inner.pin_generation
                    && t.peer_id == peer.peer_id
                    && t.tailnet_name == peer.tailnet_name
                    && t.peer_ip == peer.tailscale_ip
                    && active.summary.state == "reconnecting"
                    && active.summary.session_id == t.session_id
            })
            .and_then(|t| {
                let deadline = t.expires_at?;
                (now < deadline).then(|| ResumeSlot {
                    scope: active.scope,
                    marker: t.marker.clone(),
                    session_id: t.session_id.clone(),
                    deadline,
                })
            })
            .ok_or_else(|| "Host already connected".to_owned())?;
        Ok(Some(slot))
    }

    fn reserve_attempt(&self, replace: Option<&ResumeSlot>) -> Result<String, String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // A fresh authentication may replace only the exact grace slot offered
        // to this verified peer, never a session resumed by a concurrent request.
        if let Some(slot) = replace {
            if inner
                .resume
                .as_ref()
                .is_some_and(|t| Arc::ptr_eq(&slot.marker, &t.marker))
                && inner.active.as_ref().is_some_and(|a| {
                    a.summary.state == "reconnecting"
                        && a.summary.session_id == slot.session_id
                        && !a.privacy.paused()
                })
            {
                Self::invalidate_resume_locked(&mut inner);
            }
        }
        if inner.active.is_some() || inner.attempt_in_flight.is_some() {
            return Err("Host already connected".into());
        }
        let id = random_hex_128();
        inner.attempt_in_flight = Some(id.clone());
        Ok(id)
    }

    fn release_attempt(&self, id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.attempt_in_flight.as_deref() == Some(id) {
            inner.attempt_in_flight = None;
        }
    }

    fn activate_new_session(
        &self,
        attempt_id: &str,
        scope: SettingsScope,
        pin_generation: u64,
        summary: ServiceHostSession,
        cancel: oneshot::Sender<()>,
        temporary_vdd: TempVddList,
    ) -> Result<Arc<AtomicBool>, String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.pin_generation != pin_generation
            || inner.attempt_in_flight.as_deref() != Some(attempt_id)
            || inner.active.is_some()
        {
            return Err("Session reservation lost".into());
        }
        inner.attempt_in_flight = None;
        let scope_held = Arc::new(AtomicBool::new(false));
        let privacy = {
            let mut session = temporary_vdd.lock().unwrap_or_else(|p| p.into_inner());
            session
                .display
                .set_allowed(inner.options.allow_host_curtain);
            session.display.privacy.clone()
        };
        inner.active = Some(ActiveSlot {
            privacy,
            paused_at: hotkey::ticks(),
            scope,
            scope_held: scope_held.clone(),
            missing_since: None,
            summary,
            cancel: Some(cancel),
            temporary_vdd,
        });
        Ok(scope_held)
    }

    #[allow(clippy::too_many_arguments)]
    fn consume_resume_ticket(
        &self,
        slot: &ResumeSlot,
        peer: &VerifiedPeer,
        view_only: bool,
        extensions: &[String],
        capabilities: &[Capability],
        observation: (DesktopKind, Option<SettingsScope>),
        token: Option<&str>,
    ) -> Result<(bool, TempVddList, DeviceSession), String> {
        // Resolve a transient WTS failure before consuming the single-use proof.
        let (desktop, console) = observation;
        if desktop == DesktopKind::Unknown
            || (matches!(slot.scope, SettingsScope::Console(_)) && console.is_none())
        {
            return Err("Console temporarily unavailable".into());
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let allow_uac = !view_only && Self::allows_uac_locked(&self.store, &inner);
        let Some(ticket) = inner
            .resume
            .as_ref()
            .filter(|t| Arc::ptr_eq(&t.marker, &slot.marker))
        else {
            return Err("Resume attempt superseded".into());
        };
        let supplied = Zeroizing::new(<[u8; 32]>::from(Sha256::digest(
            token.unwrap_or_default().as_bytes(),
        )));
        let ok = constant_time_eq(&ticket.digest[..], &supplied[..])
            && ticket.expires_at.is_some_and(|d| Instant::now() < d)
            && ticket.pin_generation == inner.pin_generation
            && ticket.peer_id == peer.peer_id
            && ticket.tailnet_name == peer.tailnet_name
            && ticket.peer_ip == peer.tailscale_ip
            && ticket.session_id == slot.session_id
            && ticket.view_only == view_only
            && (!ticket.devices.view_only() || view_only)
            && permits_desktop(slot.scope, desktop, || console, allow_uac)
            && ticket.extensions == extensions
            && ticket.capabilities == non_view_capabilities(capabilities)
            && is_desktop_controllable(desktop, allow_uac)
            && inner.active.as_ref().is_some_and(|a| {
                a.scope == slot.scope
                    && a.summary.state == "reconnecting"
                    && a.summary.session_id == slot.session_id
            })
            && ticket
                .devices
                .resume_permission(now_unix())
                .ok_or("Console temporarily unavailable")?;
        // Under the same lock, consume both successful and rejected attempts.
        let ticket = inner.resume.take().ok_or("Resume attempt superseded")?;
        Ok((ok, ticket.temporary_vdd, ticket.devices))
    }

    fn activate_resumed_session(
        &self,
        scope: SettingsScope,
        summary: ServiceHostSession,
        cancel: oneshot::Sender<()>,
        temporary_vdd: TempVddList,
        expected_pin_gen: u64,
    ) -> Result<Arc<AtomicBool>, String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.pin_generation != expected_pin_gen
            || inner.resume.is_some()
            || !inner.active.as_ref().is_some_and(|a| {
                a.summary.state == "reconnecting" && a.summary.session_id == summary.session_id
            })
        {
            return Err("Resume cancelled".into());
        }
        let scope_held = Arc::new(AtomicBool::new(false));
        let privacy = {
            let mut session = temporary_vdd.lock().unwrap_or_else(|p| p.into_inner());
            session
                .display
                .set_allowed(inner.options.allow_host_curtain);
            session.display.privacy.clone()
        };
        inner.active = Some(ActiveSlot {
            privacy,
            paused_at: hotkey::ticks(),
            scope,
            scope_held: scope_held.clone(),
            missing_since: None,
            summary,
            cancel: Some(cancel),
            temporary_vdd,
        });
        Ok(scope_held)
    }

    #[allow(clippy::too_many_arguments)]
    fn issue_resume_ticket(
        &self,
        session_id: &str,
        peer: &VerifiedPeer,
        pin_generation: u64,
        view_only: bool,
        extensions: Vec<String>,
        capabilities: &[Capability],
        temporary_vdd: TempVddList,
        devices: DeviceSession,
    ) -> Result<Zeroizing<String>, String> {
        let mut random = Zeroizing::new([0u8; 32]);
        OsRng
            .try_fill_bytes(random.as_mut())
            .map_err(|_| "Random source unavailable".to_owned())?;
        let token = encode_resume_ticket(&random);
        let digest = Zeroizing::new(<[u8; 32]>::from(Sha256::digest(token.as_bytes())));
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.pin_generation != pin_generation
            || !inner.active.as_ref().is_some_and(|a| {
                a.summary.session_id == session_id && a.summary.state == "connected"
            })
        {
            return Err("Session cancelled".into());
        }
        inner.resume = Some(ResumeTicket {
            digest,
            devices,
            marker: Arc::new(()),
            peer_id: peer.peer_id.clone(),
            tailnet_name: peer.tailnet_name.clone(),
            peer_ip: peer.tailscale_ip,
            pin_generation,
            session_id: session_id.to_owned(),
            view_only,
            extensions,
            capabilities: non_view_capabilities(capabilities),
            expires_at: None,
            temporary_vdd,
        });
        Ok(token)
    }

    fn enter_resume_grace(&self, session_id: &str) -> Option<ResumeSlot> {
        self.files.cancel_session(session_id);
        let live_desktop = query_active_input_desktop().ok()?;
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let valid_ticket = inner
            .resume
            .as_ref()
            .is_some_and(|t| t.session_id == session_id && t.expires_at.is_none());
        if !valid_ticket {
            return None;
        }
        let policy_uac = Self::allows_uac_locked(&self.store, &inner);
        let active = inner.active.as_mut()?;
        let allow_uac = !active.summary.view_only && policy_uac;
        if !is_desktop_controllable(live_desktop, allow_uac)
            || active.summary.session_id != session_id
            || active.scope_held.load(Ordering::Acquire)
            || active.summary.state != "connected"
            || !is_desktop_controllable(active.summary.active_desktop, allow_uac)
        {
            return None;
        }
        let scope = active.scope;
        active.cancel.take();
        active.summary.state = "reconnecting".into();
        let deadline = Instant::now() + RESUME_GRACE;
        let ticket = inner.resume.as_mut()?;
        ticket.expires_at = Some(deadline);
        Some(ResumeSlot {
            scope,
            marker: ticket.marker.clone(),
            session_id: ticket.session_id.clone(),
            deadline,
        })
    }

    fn expire_resume_slot(&self, slot: &ResumeSlot) {
        let ids = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let matches = inner.resume.as_ref().is_some_and(|t| {
                Arc::ptr_eq(&t.marker, &slot.marker)
                    && t.expires_at.is_some_and(|d| Instant::now() >= d)
            });
            if !matches {
                return;
            }
            let ticket = inner.resume.take();
            if inner.active.as_ref().is_some_and(|a| {
                a.summary.session_id == slot.session_id && a.summary.state == "reconnecting"
            }) {
                inner.active.take();
            }
            ticket
                .map(|t| close_displays(&t.temporary_vdd))
                .unwrap_or_default()
        };
        session::cleanup_temporary_vdd(ids);
    }

    fn finish_session(&self, session_id: &str) {
        self.files.cancel_session(session_id);
        let ids = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner
                .resume
                .as_ref()
                .is_some_and(|t| t.session_id == session_id)
            {
                inner.resume.take();
            }
            if inner
                .active
                .as_ref()
                .is_some_and(|a| a.summary.session_id == session_id)
            {
                inner
                    .active
                    .take()
                    .map(|a| close_displays(&a.temporary_vdd))
                    .unwrap_or_default()
            } else {
                Vec::new()
            }
        };
        session::cleanup_temporary_vdd(ids);
    }

    pub(crate) fn handle_command(&self, cmd: WorkerCommand) -> (WorkerReply, bool) {
        match cmd {
            WorkerCommand::GetSnapshot => (self.snapshot(), false),
            WorkerCommand::RespondApproval {
                request_id,
                allow,
                remember,
            } => {
                let ok = self.respond_approval(&request_id, allow, remember);
                (
                    WorkerReply::Ack {
                        ok,
                        detail: if ok {
                            "approval updated".into()
                        } else {
                            "no pending approval".into()
                        },
                    },
                    false,
                )
            }
            WorkerCommand::SetPrivacyPaused { paused } => {
                let ok = self.set_privacy(Some(paused), None);
                (
                    WorkerReply::Ack {
                        ok,
                        detail: if ok {
                            "privacy updated"
                        } else {
                            "no active session"
                        }
                        .into(),
                    },
                    false,
                )
            }
            WorkerCommand::Disconnect => {
                let ok = self.disconnect_active();
                (
                    WorkerReply::Ack {
                        ok,
                        detail: if ok {
                            "session disconnected".into()
                        } else {
                            "no active session".into()
                        },
                    },
                    false,
                )
            }
            WorkerCommand::ReloadPin => {
                let ok = self.reload_pin();
                (
                    WorkerReply::Ack {
                        ok,
                        detail: if ok { "reloaded" } else { "PIN reload failed" }.into(),
                    },
                    false,
                )
            }
            WorkerCommand::UpdateOptions { options } => {
                self.set_options(options);
                self.enforce_active_scope(ScopeCheck::Ready, true);
                (
                    WorkerReply::Ack {
                        ok: true,
                        detail: "options updated".into(),
                    },
                    false,
                )
            }
            WorkerCommand::Shutdown => {
                self.disconnect_active();
                (
                    WorkerReply::Ack {
                        ok: true,
                        detail: "shutting down".into(),
                    },
                    true,
                )
            }
        }
    }
}

struct AttemptGuard<'a> {
    state: &'a WorkerState,
    id: Option<String>,
}

impl Drop for AttemptGuard<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.state.release_attempt(&id);
        }
    }
}

struct SessionCleanupGuard<'a> {
    state: &'a WorkerState,
    session_id: Option<String>,
}

impl Drop for SessionCleanupGuard<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.session_id.take() {
            self.state.finish_session(&id);
        }
    }
}

async fn approval_reply(
    reader: &mut (impl AsyncRead + Unpin),
    reply: oneshot::Receiver<ApprovalDecision>,
) -> Result<ApprovalDecision, String> {
    approval_reply_with_timeout(reader, reply, APPROVAL_TIMEOUT).await
}

async fn approval_reply_with_timeout(
    reader: &mut (impl AsyncRead + Unpin),
    reply: oneshot::Receiver<ApprovalDecision>,
    limit: Duration,
) -> Result<ApprovalDecision, String> {
    let mut byte = [0u8; 1];
    tokio::select! {
        biased;
        _ = tokio::time::sleep(limit) => Ok(ApprovalDecision::Denied),
        _ = reader.read(&mut byte) => Err("Connection closed".into()),
        res = reply => Ok(res.unwrap_or_default()),
    }
}

async fn authorize_peer(
    state: &Arc<WorkerState>,
    peer: &VerifiedPeer,
    auth: &mut DeviceAuth,
    allow_approval_popup: bool,
    pin_value: Option<Zeroizing<String>>,
    stream: &mut TailnetTlsStream,
    retry_after: &mut Option<u32>,
) -> Result<(AuthStatus, u64), String> {
    let pin_gen = state
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pin_generation;
    let mode = auth.mode;
    if mode == AuthMode::RememberedDevice {
        return Ok((
            auth.verify(pin_value.as_deref().map(String::as_str), now_unix()),
            pin_gen,
        ));
    }
    if mode == AuthMode::HostApprovalPopup {
        if !allow_approval_popup {
            return Ok((AuthStatus::Rejected, pin_gen));
        }
        let (item, reply) = state.create_approval(peer, auth.can_remember(), auth.view_only)?;
        let decision = approval_reply(stream, reply).await;
        if decision.is_err() {
            let _ = state.respond_approval(&item.request_id, false, false);
        }
        return Ok((auth.approve(decision?), pin_gen));
    }
    if mode != AuthMode::UnattendedPin {
        return Ok((AuthStatus::Rejected, pin_gen));
    }
    let Some(candidate) = pin_value.filter(|s| s.len() <= 64) else {
        return Ok((AuthStatus::Rejected, pin_gen));
    };
    let (version, (pin_scope, cred)) = {
        let inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(c) = inner.credential.clone() else {
            return Ok((AuthStatus::Rejected, inner.pin_generation));
        };
        (inner.pin_generation, c)
    };
    if !state.permits_now_for(pin_scope, auth.view_only) {
        return Ok((AuthStatus::Rejected, version));
    }
    let original = cred.clone();
    let limiter = state.limiter.clone();
    let verified = peer.clone();
    let permit = state
        .pin_gate
        .clone()
        .try_acquire_owned()
        .map_err(|_| "Verification busy".to_owned())?;
    let outcome = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut guard = limiter
            .lock()
            .map_err(|_| "Limiter unavailable".to_owned())?;
        Ok::<_, String>(guard.verify_peer_pin(&verified, &cred, &candidate, now_unix()))
    })
    .await
    .map_err(|_| "Verification task stopped".to_owned())??;

    // Recheck the protected credential after the slow KDF. A revoked or
    // foreign-scope PIN must not survive a missed worker reload.
    let still_current = matches!(outcome, Ok(true))
        && state
            .store
            .scoped_pin()
            .ok()
            .flatten()
            .is_some_and(|(scope, pin)| {
                scope == pin_scope
                    && pin == *original
                    && state.permits_now_for(scope, auth.view_only)
            });
    let inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
    let status = match outcome {
        Ok(true)
            if still_current
                && inner.pin_generation == version
                && inner
                    .credential
                    .as_ref()
                    .is_some_and(|(_, cur)| Arc::ptr_eq(cur, &original)) =>
        {
            AuthStatus::Accepted
        }
        Err(delay) => {
            *retry_after = Some(u32::try_from(delay).unwrap_or(u32::MAX));
            AuthStatus::RateLimited
        }
        _ => AuthStatus::Rejected,
    };
    Ok((status, version))
}

fn initial_capture(
    allow_uac: bool,
) -> Result<(MultiMonitorCaptureManager, Vec<MonitorInfo>), String> {
    let mut source = MultiMonitorCaptureManager::new().map_err(|e| e.to_string())?;
    source.set_allow_secure_desktop(allow_uac);
    for attempt in 0..=3 {
        match source.list_monitors() {
            Ok(monitors) if !monitors.is_empty() => return Ok((source, monitors)),
            Ok(_)
            | Err(
                CaptureError::DisplayModeChanged
                | CaptureError::DesktopSwitchAccessLost
                | CaptureError::NoActiveOutputs,
            ) => {
                if attempt < 3 {
                    thread::sleep(Duration::from_millis(200));
                }
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok((source, Vec::new()))
}

fn can_authenticate_on_winlogon(
    host: SettingsScope,
    desktop_state: bool,
    pin: Option<SettingsScope>,
    resume: Option<SettingsScope>,
) -> bool {
    // Approval and remembered-device proofs always complete on Default.
    // PIN and session-resume proofs may authenticate on Winlogon when their
    // scope is compatible with the host scope (Console still requires matching
    // active user via permits_desktop).
    desktop_state
        && (pin.is_some_and(|p| session_scope(host, p).is_some())
            || resume.is_some_and(|r| session_scope(host, r).is_some()))
}

async fn handshake_desktop() -> Result<(DesktopKind, Option<SettingsScope>), String> {
    // WTS can briefly have no user during a desktop transition. Retry only
    // missing information, never a known different account or Winlogon.
    let mut retries = 6;
    loop {
        let (desktop, console) = tokio::task::spawn_blocking(|| {
            let console = SettingsScope::active_console();
            (crate::console_desktop(), console)
        })
        .await
        .map_err(|_| "Console check stopped".to_owned())?;
        if retries == 0
            || desktop == DesktopKind::Winlogon
            || (desktop == DesktopKind::Default && console.is_some())
        {
            return Ok((desktop, console));
        }
        retries -= 1;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn handle_incoming(
    state: Arc<WorkerState>,
    scope: HostScope,
    fingerprint: String,
    mut stream: TailnetTlsStream,
    peer: VerifiedPeer,
    first: WireMessage,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<(), String> {
    let WireMessage::Hello {
        protocol_version,
        peer_id,
        capabilities,
        extensions: offered,
        extra_extensions,
        ..
    } = first
    else {
        return Err("Expected hello".into());
    };

    if protocol_version != PROTOCOL_VERSION
        || (!peer_id.is_empty() && peer_id != peer.peer_id)
        || peer.is_expired(now_unix())
    {
        return Err("Invalid peer".into());
    }

    let mut selected = negotiate_extensions(&offered);
    let extra = negotiate_extra(&selected, &extra_extensions);
    let can_resume = selected.iter().any(|e| e == EXT_SESSION_RESUME);
    let resume_offer = state.offer_resume(&peer)?;
    let host_scope = state.host_scope().ok_or("Host disabled")?;
    let desktop_state = selected.iter().any(|e| e == EXT_DESKTOP_STATE);
    let view_only = capabilities.contains(&Capability::ViewOnly);
    let allow_uac = !view_only
        && state.allows_uac_control()
        && can_authenticate_on_winlogon(
            host_scope,
            desktop_state,
            state.pin_scope(),
            resume_offer
                .as_ref()
                .filter(|_| can_resume)
                .map(|slot| slot.scope),
        );
    session::wake_display(allow_uac).await?;
    let (desktop, console) = handshake_desktop().await?;
    let allow_popup = desktop == DesktopKind::Default && console.is_some();
    let can_resume_here = can_resume
        && resume_offer
            .as_ref()
            .is_some_and(|slot| permits_desktop(slot.scope, desktop, || console, allow_uac));
    if !permits_desktop(host_scope, desktop, || console, allow_uac)
        || !is_desktop_controllable(desktop, allow_uac)
        || !(allow_popup || state.has_pin() || can_resume_here)
    {
        return write_wire_message(
            &mut stream,
            WireMessage::Error {
                code: ErrorCode::DesktopAccessDenied,
                message: "Interactive desktop unavailable".into(),
            },
        )
        .await;
    }

    // Enumeration binds its thread to the input desktop. Never reuse a pool thread.
    let (tx, rx) = oneshot::channel();
    thread::Builder::new()
        .name("svc-host-enumerate".into())
        .spawn(move || {
            let _ = tx.send(initial_capture(allow_uac));
        })
        .map_err(|_| "Capture init failed".to_owned())?;
    let (source, monitors) = rx.await.map_err(|_| "Capture init stopped".to_owned())??;
    validate_monitors(&monitors)?;
    if monitors.is_empty() && !selected.iter().any(|e| e == EXT_VIRTUAL_DISPLAY) {
        return Err("No monitor".into());
    }

    let device_attempt = if allow_popup && extra.iter().any(|ext| ext == EXT_REMEMBER_DEVICE) {
        DeviceAttempt::prepare(
            state.store.clone(),
            &peer,
            scope.self_peer_id.as_deref(),
            &fingerprint,
            view_only,
            now_unix(),
        )
    } else {
        None
    };
    let can_reconnect = device_attempt
        .as_ref()
        .is_some_and(DeviceAttempt::can_reconnect);
    let mut auth_modes = state.auth_modes(allow_popup);
    if can_reconnect {
        auth_modes.push(AuthMode::RememberedDevice);
    }
    if can_resume && resume_offer.is_some() {
        auth_modes.insert(0, AuthMode::SessionResume);
    }
    if auth_modes.is_empty() {
        return Err("No authentication mode available".into());
    }

    write_wire_message(
        &mut stream,
        WireMessage::HelloAck {
            protocol_version: PROTOCOL_VERSION,
            host_name: scope.host_name.clone(),
            host_fingerprint_sha256: fingerprint,
            auth_modes,
            monitors: monitors.clone(),
            // Announce Default on HelloAck so existing v0.5/v0.6 viewers accept the
            // handshake; when starting on Winlogon with UAC policy enabled, the
            // supervisor immediately emits DesktopStateChanged(Winlogon, controllable=true).
            active_desktop: DesktopKind::Default,
            extensions: selected.clone(),
            extra_extensions: extra.clone(),
        },
    )
    .await?;

    selected.extend(extra);
    let WireMessage::AuthRequest {
        mode, pin_or_token, ..
    } = timeout(Duration::from_secs(5), read_pre_auth(&mut stream))
        .await
        .map_err(|_| "Authentication timeout".to_owned())??
    else {
        return Err("Expected authentication".into());
    };
    let resume_scope = resume_offer.as_ref().map(|slot| slot.scope);
    let supplied_secret = pin_or_token.map(Zeroizing::new);
    let mut auth = DeviceAuth::new(mode, view_only, device_attempt);

    let mut attempt_guard = AttemptGuard {
        state: &state,
        id: None,
    };
    let mut cleanup_guard = SessionCleanupGuard {
        state: &state,
        session_id: None,
    };
    let mut retry_after_secs = None;
    let mut resumed_devices = None;
    let (status, session_id, pin_gen, resumed, temp_vdd) = if mode == AuthMode::SessionResume {
        let slot = resume_offer
            .filter(|_| can_resume)
            .ok_or_else(|| "Resume unavailable".to_owned())?;
        drop(permit);
        let cur_pin_gen = state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pin_generation;
        {
            let observation = handshake_desktop().await?;
            let (ok, vdd, devices) = state.consume_resume_ticket(
                &slot,
                &peer,
                view_only,
                &selected,
                &capabilities,
                observation,
                supplied_secret.as_deref().map(String::as_str),
            )?;
            resumed_devices = Some(devices);
            drop(supplied_secret);
            cleanup_guard.session_id = Some(slot.session_id.clone());
            (
                if ok {
                    AuthStatus::Accepted
                } else {
                    AuthStatus::Rejected
                },
                slot.session_id,
                cur_pin_gen,
                true,
                vdd,
            )
        }
    } else {
        if !(mode == AuthMode::UnattendedPin && state.has_pin()
            || mode == AuthMode::HostApprovalPopup && allow_popup
            || mode == AuthMode::RememberedDevice && can_reconnect)
        {
            return Err("Authentication mode unavailable".into());
        }
        let reserved = state.reserve_attempt(resume_offer.as_ref())?;
        drop(permit);
        attempt_guard.id = Some(reserved.clone());
        let (st, pgen) = authorize_peer(
            &state,
            &peer,
            &mut auth,
            allow_popup,
            supplied_secret,
            &mut stream,
            &mut retry_after_secs,
        )
        .await?;
        (st, reserved, pgen, false, Arc::default())
    };

    // Bind approval and device sessions to the account observed before the
    // handshake. Resuming may narrow the original scope but never widen it.
    let proof = match mode {
        AuthMode::UnattendedPin => state.pin_scope(),
        AuthMode::SessionResume => resume_scope,
        AuthMode::HostApprovalPopup | AuthMode::RememberedDevice => console,
    };
    let access = proof.and_then(|proof| session_scope(host_scope, proof));
    let (post_desktop, post_console) =
        if status == AuthStatus::Accepted && matches!(access, Some(SettingsScope::Console(_))) {
            handshake_desktop().await?
        } else {
            (crate::console_desktop(), None)
        };
    let post_uac = !view_only && state.allows_uac_control();
    let desktop_still_ok = state.host_scope() == Some(host_scope)
        && access
            .is_some_and(|scope| permits_desktop(scope, post_desktop, || post_console, post_uac))
        && is_desktop_controllable(post_desktop, post_uac)
        && (post_desktop == DesktopKind::Default
            || (desktop_state && (resumed || mode == AuthMode::UnattendedPin)));
    if !desktop_still_ok && post_desktop == DesktopKind::Winlogon {
        return write_wire_message(
            &mut stream,
            WireMessage::Error {
                code: ErrorCode::DesktopAccessDenied,
                message: "Interactive desktop unavailable".into(),
            },
        )
        .await;
    }

    if status != AuthStatus::Accepted || !desktop_still_ok || peer.is_expired(now_unix()) {
        write_wire_message(
            &mut stream,
            WireMessage::AuthResponse {
                status: if status == AuthStatus::RateLimited {
                    AuthStatus::RateLimited
                } else {
                    AuthStatus::Rejected
                },
                session_id: None,
                retry_after_secs,
                reason: None,
                resume_token: None,
                remember_until_unix: None,
            },
        )
        .await?;
        return Ok(());
    }

    let access = access.ok_or("Missing session scope")?;
    let (cancel_tx, cancel_rx) = oneshot::channel();
    let (devices, mut offer) = match resumed_devices {
        Some(devices) => (devices, None),
        None => auth.authenticated(now_unix()),
    };
    if post_desktop != DesktopKind::Default {
        offer = None;
    }
    let remember_until_unix = offer.as_ref().map(store::RememberOffer::until);
    let mut shared = SessionShared::new(
        session_id.clone(),
        peer.clone(),
        selected.clone(),
        view_only,
        state.clone(),
        temp_vdd.clone(),
    )
    .with_devices(devices.clone(), offer);
    let summary = shared.summary();
    if resumed {
        shared.scope_held = state.activate_resumed_session(
            access,
            summary,
            cancel_tx,
            temp_vdd.clone(),
            pin_gen,
        )?;
    } else {
        shared.scope_held = state.activate_new_session(
            &session_id,
            access,
            pin_gen,
            summary,
            cancel_tx,
            temp_vdd.clone(),
        )?;
        attempt_guard.id = None;
        cleanup_guard.session_id = Some(session_id.clone());
    }

    let shared = Arc::new(shared);
    let mut next_ticket = can_resume
        .then(|| {
            state.issue_resume_ticket(
                &session_id,
                &peer,
                pin_gen,
                view_only,
                selected.clone(),
                &capabilities,
                temp_vdd,
                devices,
            )
        })
        .transpose()?;

    write_wire_message(
        &mut stream,
        WireMessage::AuthResponse {
            status: AuthStatus::Accepted,
            session_id: Some(session_id.clone()),
            retry_after_secs: None,
            reason: None,
            resume_token: next_ticket.as_mut().map(|t| std::mem::take(&mut **t)),
            remember_until_unix,
        },
    )
    .await?;

    let result = run_active_session(ActiveSessionArgs {
        stream,
        source,
        monitors,
        capabilities,
        resumed,
        shared,
        cancel_rx,
    })
    .await;

    if result.as_ref().is_err_and(|e| is_transient_error(e)) {
        if let Some(slot) = state.enter_resume_grace(&session_id) {
            cleanup_guard.session_id = None;
            let state_c = state.clone();
            tokio::spawn(async move {
                tokio::time::sleep_until(slot.deadline).await;
                state_c.expire_resume_slot(&slot);
            });
        }
    }

    result
}

async fn monitor_tailnet_scope(scope: HostScope) {
    loop {
        tokio::time::sleep(Duration::from_secs(30)).await;
        for delay in [0u64, 1, 2, 5] {
            if delay != 0 {
                tokio::time::sleep(Duration::from_secs(delay)).await;
            }
            let res = tokio::task::spawn_blocking(|| {
                let client = CliTailscaleClient::new();
                let status = client.verified_local_status().map_err(|e| e.to_string())?;
                HostScope::from_status(&status)
            })
            .await
            .map_err(|_| "Scope monitor stopped".to_owned())
            .and_then(|r| r);
            match res {
                Ok(observed) if observed == scope => break,
                Ok(_) => return,
                Err(_) if delay == 5 => return,
                Err(_) => continue,
            }
        }
    }
}

async fn console_session_watchdog(expected_session: u32, state: &Arc<WorkerState>) {
    let mut missing_since = None;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        let console = ScopeCheck::console(expected_session, query_active_console_session_id());
        if console.expires(&mut missing_since, Instant::now()) {
            return;
        }
        {
            let inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(active) = &inner.active else {
                continue;
            };
            if console != ScopeCheck::Ready {
                active.scope_held.store(true, Ordering::Release);
                state.files.cancel_session(&active.summary.session_id);
            }
        }
        // DPAPI and WTS queries may block. Keep them off the network runtime.
        let worker = state.clone();
        if tokio::task::spawn_blocking(move || worker.enforce_active_scope(console, false))
            .await
            .is_err()
        {
            return;
        }
    }
}

// Keep the four-handshake cap and at most one accepted socket waiting outside it.
async fn wait_for_preauth(slots: &Arc<Semaphore>) -> Option<tokio::sync::OwnedSemaphorePermit> {
    timeout(Duration::from_millis(300), slots.clone().acquire_owned())
        .await
        .ok()?
        .ok()
}

async fn run_listener_supervisor(
    state: Arc<WorkerState>,
    expected_session: u32,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut missing_since = None;
    while !*shutdown_rx.borrow() {
        let console = ScopeCheck::console(expected_session, query_active_console_session_id());
        if console.expires(&mut missing_since, Instant::now()) {
            break;
        }
        let worker = state.clone();
        let ready = tokio::task::spawn_blocking(move || {
            console == ScopeCheck::Ready
                && worker
                    .config_watch
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .enabled_scope(&worker.store)
                    .is_some_and(|scope| scope == SettingsScope::Admin || worker.permits_now(scope))
        })
        .await;
        if !matches!(ready, Ok(true)) {
            tokio::select! {
                _ = shutdown_rx.changed() => break,
                _ = tokio::time::sleep(Duration::from_millis(300)) => continue,
            }
        }
        let store = state.store.clone();
        let setup = tokio::task::spawn_blocking(move || {
            let status = CliTailscaleClient::new()
                .status()
                .map_err(|e| e.to_string())?;
            let scope = HostScope::from_status(&status)?;
            let id = store
                .load_or_create_identity(&scope.host_name, scope.ip)
                .map_err(|e| e.to_string())?;
            Ok::<_, String>((scope, id))
        })
        .await;

        let Ok(Ok((scope, id))) = setup else {
            state.set_listener_info(None, None);
            tokio::select! {
                _ = shutdown_rx.changed() => break,
                _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
            }
        };

        let fingerprint = id.fingerprint_sha256.clone();
        let bind_addr = SocketAddr::from((scope.ip, DEFAULT_PORT));
        let listener = match TailnetTlsListener::bind(bind_addr, &id).await {
            Ok(l) => Arc::new(l),
            Err(_) => {
                state.set_listener_info(None, Some(fingerprint));
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                }
            }
        };

        state.set_listener_info(Some(scope.ip.to_string()), Some(fingerprint.clone()));
        let preauth = Arc::new(Semaphore::new(4));
        let mut clients = JoinSet::new();
        let scope_watch = monitor_tailnet_scope(scope.clone());
        let session_watch = console_session_watchdog(expected_session, &state);
        tokio::pin!(scope_watch);
        tokio::pin!(session_watch);

        loop {
            tokio::select! {
                biased;
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = &mut session_watch => {
                    state.disconnect_active();
                    clients.shutdown().await;
                    state.set_listener_info(None, None);
                    return;
                }
                _ = &mut scope_watch => break,
                _ = clients.join_next(), if !clients.is_empty() => {}
                accepted = listener.accept_tcp() => {
                    let Ok((socket, local, remote)) = accepted else {
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        continue;
                    };
                    let Some(permit) = wait_for_preauth(&preauth).await else {
                        continue;
                    };
                    let listener_c = listener.clone();
                    let state_c = state.clone();
                    let scope_c = scope.clone();
                    let fp_c = fingerprint.clone();
                    clients.spawn(async move {
                        let Ok((mut stream, peer)) =
                            listener_c.finish_accept(socket, local, remote).await
                        else {
                            return;
                        };
                        drop(listener_c);
                        // Reject self-connections and cross-tailnet peers before any protocol parsing.
                        if peer.tailnet_name != scope_c.network
                            || peer.tailscale_ip == scope_c.ip
                            || scope_c.self_peer_id.as_deref() == Some(peer.peer_id.as_str())
                            || peer.is_expired(now_unix())
                        {
                            return;
                        }
                        let Ok(Ok(first)) =
                            timeout(Duration::from_secs(5), read_pre_auth(&mut stream)).await
                        else {
                            return;
                        };
                        if let WireMessage::FileStreamAttach {
                            session_id,
                            transfer_id,
                            token,
                        } = first
                        {
                            drop(permit);
                            let token = Zeroizing::new(token);
                            let allowed = state_c.can_attach_file_stream(&session_id, &peer);
                            let _ = state_c.files().attach_stream(
                                &session_id,
                                &transfer_id,
                                &token,
                                &peer,
                                allowed,
                                stream,
                            );
                            return;
                        }
                        let _ =
                            handle_incoming(state_c, scope_c, fp_c, stream, peer, first, permit)
                                .await;
                    });
                }
            }
        }

        state.disconnect_active();
        clients.shutdown().await;
        state.set_listener_info(None, None);
    }
}

/// Entry point for `tailnet-desk-svc.exe --host-worker <32-hex-nonce>`.
pub fn run_host_worker(nonce: &str) -> Result<(), ServiceError> {
    let denied = || ServiceError::AccessDenied("host worker context denied".into());
    let clean = validate_worker_nonce(nonce)?;
    if !is_running_as_system() {
        return Err(denied());
    }
    let session = current_session().ok_or_else(denied)?;
    let active = query_active_console_session_id();
    if session == 0 || session == u32::MAX || session != active || !live_console(session) {
        return Err(denied());
    }

    let pipe_name = worker_pipe_name(&clean)?;
    let pipe = connect_worker_pipe(&pipe_name, true, Duration::from_secs(10))?;
    let store = HostStore::system_default()?;
    let state = Arc::new(WorkerState::new(store));

    let stop_flag = Arc::new(AtomicBool::new(false));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let pipe_state = state.clone();
    let pipe_stop = stop_flag.clone();
    let pipe_shutdown = shutdown_tx.clone();
    let control_thread = thread::Builder::new()
        .name("svc-worker-pipe".into())
        .spawn(move || {
            let mut last_seq = 0;
            while !pipe_stop.load(Ordering::Acquire) {
                let Ok(Envelope { seq, body }) =
                    recv_worker_message::<Envelope<WorkerCommand>>(&pipe, &pipe_stop, None)
                else {
                    break;
                };
                if seq <= last_seq {
                    break;
                }
                last_seq = seq;
                let (reply, should_exit) = pipe_state.handle_command(body);
                if send_worker_message(
                    &pipe,
                    &pipe_stop,
                    &Envelope { seq, body: reply },
                    Duration::from_secs(3),
                )
                .is_err()
                    || should_exit
                {
                    break;
                }
            }
            pipe_stop.store(true, Ordering::Release);
            let _ = pipe_shutdown.send(true);
        })
        .map_err(|e| ServiceError::Win32(e.to_string()))?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(4)
        .build()
        .map_err(|e| ServiceError::Win32(e.to_string()))?;

    runtime.block_on(run_listener_supervisor(state.clone(), session, shutdown_rx));

    stop_flag.store(true, Ordering::Release);
    let _ = shutdown_tx.send(true);
    state.disconnect_active();
    let _ = control_thread.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_worker_state(tag: &str) -> (PathBuf, Arc<WorkerState>) {
        let dir = std::env::temp_dir().join(format!(
            "tnd-svc-worker-{tag}-{:016x}",
            rand::random::<u64>()
        ));
        let store = HostStore::for_dir(dir.clone(), false);
        (dir, Arc::new(WorkerState::new(store)))
    }

    fn sample_peer() -> VerifiedPeer {
        VerifiedPeer {
            peer_id: "node-viewer".into(),
            tailnet_name: "office.ts.net".into(),
            tailscale_ip: Ipv4Addr::new(100, 64, 0, 22),
            host_name: "laptop".into(),
            dns_name: "laptop.office.ts.net".into(),
            verified_at_unix: now_unix(),
            ttl_secs: 300,
        }
    }

    #[test]
    fn closed_temporary_display_list_rejects_late_additions() {
        let mut list = TemporaryDisplays::default();
        assert!(list.register(7));
        assert_eq!(list.close(), [7]);
        assert!(!list.register(8));
        assert!(list.close().is_empty());
    }

    #[test]
    fn worker_rejects_invalid_nonce_or_non_system_caller() {
        for bad in ["", "short", "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz", "0000"] {
            assert!(matches!(
                run_host_worker(bad),
                Err(ServiceError::AccessDenied(_))
            ));
        }
        // Valid 32-hex nonce still fails when not running as LocalSystem.
        if !is_running_as_system() {
            assert!(matches!(
                run_host_worker("0123456789abcdef0123456789abcdef"),
                Err(ServiceError::AccessDenied(_))
            ));
        }
    }

    #[test]
    fn new_features_are_extra_only_and_require_their_dependencies() {
        let extra = [EXT_DISPLAY_MODE, EXT_HOST_CURTAIN, EXT_HOST_PRIVACY_PAUSE].map(str::to_owned);
        assert!(SUPPORTED_EXTRA_EXTENSIONS.len() <= 16);
        assert!(negotiate_extensions(&extra).is_empty());
        for mask in 0..8 {
            let offered = [
                EXT_DESKTOP_STATE,
                EXT_MULTI_MONITOR_STREAM,
                EXT_VIRTUAL_DISPLAY,
            ]
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(_, name)| name.to_string())
            .collect::<Vec<_>>();
            let selected = negotiate_extra(&negotiate_extensions(&offered), &extra);
            assert_eq!(selected.contains(&extra[0]), mask == 7);
            assert_eq!(selected.contains(&extra[1]), mask & 1 != 0);
            assert_eq!(selected.contains(&extra[2]), mask & 1 != 0);
        }
    }

    #[test]
    fn extension_negotiation_requires_desktop_state_and_multi_monitor_for_vdd() {
        assert_eq!(SUPPORTED_EXTENSIONS.len(), 8);
        assert!(SUPPORTED_EXTRA_EXTENSIONS.contains(&EXT_REMEMBER_DEVICE));
        assert!(SUPPORTED_EXTRA_EXTENSIONS.contains(&tailnet_desk_protocol::EXT_REMOTE_FILE_REVEAL));
        assert!(
            SUPPORTED_EXTRA_EXTENSIONS.contains(&tailnet_desk_protocol::EXT_MOVE_FOREGROUND_WINDOW)
        );
        assert!(negotiate_extensions(&["filePull".into()]).is_empty());
        assert!(SUPPORTED_EXTENSIONS.contains(&EXT_FILE_TRANSFER));
        let all: Vec<String> = SUPPORTED_EXTENSIONS
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        assert_eq!(negotiate_extensions(&all), all);

        let chords = vec![EXT_QUICK_ACTION_CHORD.to_owned()];
        assert_eq!(negotiate_extensions(&chords), chords);
        assert!(negotiate_extensions(&[]).is_empty());

        let without_desktop = vec![
            EXT_MULTI_MONITOR_STREAM.to_owned(),
            EXT_VIRTUAL_DISPLAY.to_owned(),
        ];
        assert_eq!(
            negotiate_extensions(&without_desktop),
            vec![EXT_MULTI_MONITOR_STREAM.to_owned()]
        );
    }

    #[test]
    fn missing_console_is_bounded_but_a_verified_switch_is_immediate() {
        let start = Instant::now();
        let mut since = None;
        for unavailable in [0, u32::MAX] {
            assert_eq!(ScopeCheck::console(7, unavailable), ScopeCheck::Missing);
        }
        assert!(!ScopeCheck::Missing.expires(&mut since, start));
        assert!(!ScopeCheck::Missing.expires(&mut since, start + Duration::from_millis(1999)));
        assert!(!ScopeCheck::console(7, 7).expires(&mut since, start + CONSOLE_GRACE));
        assert!(since.is_none());
        assert!(!ScopeCheck::Missing.expires(&mut since, start));
        assert!(ScopeCheck::Missing.expires(&mut since, start + CONSOLE_GRACE));
        assert!(ScopeCheck::console(7, 8).expires(&mut since, start));
    }

    #[test]
    fn console_scope_permits_uac_when_enabled_and_holds_when_disabled() {
        use DesktopKind::{Default, ScreenSaver, Unknown, Winlogon};
        use ScopeCheck::{Held, Missing, Ready, Revoked};
        let a = SettingsScope::Console([1; 32]);
        let b = SettingsScope::Console([2; 32]);
        let check = |desktop, user, allow_uac| ScopeCheck::desktop(a, desktop, || user, allow_uac);
        assert_eq!(check(Default, None, true), Missing);
        assert_eq!(check(Unknown, Some(a), true), Missing);
        // Active console user with UAC enabled gets live Ready on Winlogon.
        assert_eq!(check(Winlogon, Some(a), true), Ready);
        // With UAC disabled (or view-only), Winlogon holds without disconnecting.
        assert_eq!(check(Winlogon, Some(a), false), Held);
        let mut since = Some(Instant::now() - Duration::from_secs(10));
        assert!(!Held.expires(&mut since, Instant::now()));
        // ScreenSaver always holds regardless of UAC setting.
        assert_eq!(check(ScreenSaver, Some(a), true), Held);
        assert_eq!(check(ScreenSaver, None, true), Held);
        // Logged-out Winlogon (active user None) is Missing and expires after grace.
        assert_eq!(check(Winlogon, None, true), Missing);
        assert_eq!(check(Winlogon, None, false), Missing);
        // Fast User Switch to another user immediately revokes.
        assert_eq!(check(Winlogon, Some(b), true), Revoked);
        assert_eq!(check(Winlogon, Some(b), false), Revoked);
        assert_eq!(check(Default, Some(b), true), Revoked);
        assert_eq!(check(Default, Some(a), true), Ready);
        assert_eq!(check(Default, Some(a), false), Ready);
        assert_eq!(
            ScopeCheck::desktop(SettingsScope::Admin, Unknown, || None, true),
            Missing
        );
        assert_eq!(
            ScopeCheck::desktop(SettingsScope::Admin, Winlogon, || None, true),
            Ready
        );
    }

    #[test]
    fn winlogon_authentication_supports_compatible_console_and_admin_scopes() {
        use SettingsScope::{Admin, Console};
        let (dir, state) = temp_worker_state("admin-popup");
        let user = Console([1; 32]);
        let other = Console([2; 32]);
        assert_eq!(state.auth_modes(true), [AuthMode::HostApprovalPopup]);
        assert!(state.auth_modes(false).is_empty());
        assert!(session_scope(Admin, user) == Some(user));
        assert!(!can_authenticate_on_winlogon(
            Admin,
            true,
            state.pin_scope(),
            None
        ));
        assert!(can_authenticate_on_winlogon(
            Admin,
            true,
            Some(user),
            Some(user)
        ));
        assert!(can_authenticate_on_winlogon(user, true, Some(user), None));
        assert!(can_authenticate_on_winlogon(user, true, None, Some(user)));
        assert!(can_authenticate_on_winlogon(user, true, Some(Admin), None));
        assert!(!can_authenticate_on_winlogon(
            user,
            true,
            Some(other),
            Some(other)
        ));
        assert!(!can_authenticate_on_winlogon(
            Admin,
            false,
            Some(Admin),
            None
        ));
        assert!(can_authenticate_on_winlogon(Admin, true, Some(Admin), None));
        assert!(can_authenticate_on_winlogon(Admin, true, None, Some(Admin)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn console_and_admin_desktop_permissions_enforce_uac_toggle_and_user_match() {
        use DesktopKind::{Default, ScreenSaver, Unknown, Winlogon};
        use SettingsScope::{Admin, Console, LocalUser, Unbound};
        let a = Console([1; 32]);
        let b = Console([2; 32]);
        for (host, proof) in [(a, a), (Admin, a), (a, Admin)] {
            let scope = session_scope(host, proof).unwrap();
            assert!(scope == a);
            assert!(permits_desktop(scope, Default, || Some(a), true));
            assert!(permits_desktop(scope, Default, || Some(a), false));
            assert!(!permits_desktop(scope, Default, || Some(b), true));
            assert!(!permits_desktop(scope, Default, || None, true));
            // Console(A) permits Winlogon ONLY when allow_uac is true AND active user is A.
            assert!(permits_desktop(scope, Winlogon, || Some(a), true));
            assert!(!permits_desktop(scope, Winlogon, || Some(a), false));
            assert!(!permits_desktop(scope, Winlogon, || None, true));
            assert!(!permits_desktop(scope, Winlogon, || Some(b), true));
            for desktop in [ScreenSaver, Unknown] {
                assert!(!permits_desktop(scope, desktop, || Some(a), true));
            }
            // A later machine-wide host cannot widen a resumed session.
            assert!(session_scope(Admin, scope) == Some(a));
        }
        assert!(session_scope(a, b).is_none());
        for bad in [Unbound, LocalUser] {
            assert!(session_scope(Admin, bad).is_none());
            assert!(session_scope(bad, Admin).is_none());
        }
        assert!(session_scope(Admin, Admin) == Some(Admin));
        assert!(permits_desktop(Admin, Winlogon, || None, true));
        assert!(!permits_desktop(Admin, Winlogon, || None, false));
        assert!(!permits_desktop(Admin, Unknown, || None, true));
        assert!(!permits_desktop(LocalUser, Winlogon, || Some(a), true));
        assert!(permits_desktop(LocalUser, Default, || None, false));
    }

    #[test]
    fn worker_uac_option_toggle_updates_policy_and_winlogon_resume_gating() {
        let (dir, state) = temp_worker_state("uac-resume");
        assert!(state.allows_uac_control());
        assert!(matches!(
            state.snapshot(),
            WorkerReply::Snapshot {
                allow_uac_control: true,
                ..
            }
        ));

        let console_a = SettingsScope::Console([9; 32]);
        let console_b = SettingsScope::Console([8; 32]);
        let peer = sample_peer();
        let exts = vec![EXT_SESSION_RESUME.to_owned(), EXT_DESKTOP_STATE.to_owned()];
        let caps = vec![Capability::DirtyRectBgra];

        let setup_resume = |view_only: bool| {
            let attempt = state.reserve_attempt(None).unwrap();
            let (cancel_tx, _cancel_rx) = oneshot::channel();
            let vdd = TempVddList::default();
            let summary = ServiceHostSession {
                session_id: attempt.clone(),
                peer_id: peer.peer_id.clone(),
                peer_name: peer.host_name.clone(),
                peer_ip: peer.tailscale_ip.to_string(),
                state: "connected".into(),
                view_only,
                active_desktop: DesktopKind::Default,
                uac_control_active: false,
                privacy_paused: false,
                host_curtain_active: false,
            };
            state
                .activate_new_session(&attempt, console_a, 0, summary, cancel_tx, vdd.clone())
                .unwrap();
            let token = state
                .issue_resume_ticket(
                    &attempt,
                    &peer,
                    0,
                    view_only,
                    exts.clone(),
                    &caps,
                    vdd,
                    DeviceSession::default(),
                )
                .unwrap();
            let mut inner = state.inner.lock().unwrap();
            inner.active.as_mut().unwrap().summary.state = "reconnecting".into();
            let deadline = Instant::now() + RESUME_GRACE;
            let t = inner.resume.as_mut().unwrap();
            t.expires_at = Some(deadline);
            let slot = ResumeSlot {
                scope: console_a,
                marker: t.marker.clone(),
                session_id: t.session_id.clone(),
                deadline,
            };
            (slot, token)
        };

        // 1. UAC ON + non-view-only + matching Console(A) -> Winlogon resume allowed!
        let (slot, token) = setup_resume(false);
        let (ok, _, _) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &exts,
                &caps,
                (DesktopKind::Winlogon, Some(console_a)),
                Some(&token),
            )
            .unwrap();
        assert!(ok);
        state.finish_session(&slot.session_id);

        // 2. UAC ON + wrong console user B -> Winlogon resume rejected!
        let (slot, token) = setup_resume(false);
        let (ok, _, _) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &exts,
                &caps,
                (DesktopKind::Winlogon, Some(console_b)),
                Some(&token),
            )
            .unwrap();
        assert!(!ok);
        state.finish_session(&slot.session_id);

        // 3. UAC ON + view_only -> Winlogon resume rejected!
        let (slot, token) = setup_resume(true);
        let (ok, _, _) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                true,
                &exts,
                &caps,
                (DesktopKind::Winlogon, Some(console_a)),
                Some(&token),
            )
            .unwrap();
        assert!(!ok);
        state.finish_session(&slot.session_id);

        // 4. Toggle UAC OFF via UpdateOptions -> Winlogon resume rejected!
        let mut opts = state.options();
        opts.allow_uac_control = false;
        let (reply, _) = state.handle_command(WorkerCommand::UpdateOptions { options: opts });
        assert!(matches!(reply, WorkerReply::Ack { ok: true, .. }));
        assert!(!state.allows_uac_control());
        assert!(matches!(
            state.snapshot(),
            WorkerReply::Snapshot {
                allow_uac_control: false,
                ..
            }
        ));
        let (slot, token) = setup_resume(false);
        let (ok, _, _) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &exts,
                &caps,
                (DesktopKind::Winlogon, Some(console_a)),
                Some(&token),
            )
            .unwrap();
        assert!(!ok);
        state.finish_session(&slot.session_id);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn file_stream_attach_gate_rejects_winlogon_view_only_and_wrong_peer() {
        let (dir, state) = temp_worker_state("attach-gate");
        let peer = sample_peer();
        let attempt = state.reserve_attempt(None).unwrap();
        let (cancel_tx, _cancel_rx) = oneshot::channel();
        let summary = ServiceHostSession {
            session_id: attempt.clone(),
            peer_id: peer.peer_id.clone(),
            peer_name: peer.host_name.clone(),
            peer_ip: peer.tailscale_ip.to_string(),
            state: "connected".into(),
            view_only: false,
            active_desktop: DesktopKind::Winlogon,
            uac_control_active: true,
            privacy_paused: false,
            host_curtain_active: false,
        };
        state
            .activate_new_session(
                &attempt,
                SettingsScope::Admin,
                0,
                summary,
                cancel_tx,
                Arc::default(),
            )
            .unwrap();
        // Winlogon even with UAC control active MUST block file attach!
        assert!(!state.can_attach_file_stream(&attempt, &peer));

        // Switch to Default + view_only -> still blocked!
        state.update_session_summary(ServiceHostSession {
            session_id: attempt.clone(),
            peer_id: peer.peer_id.clone(),
            peer_name: peer.host_name.clone(),
            peer_ip: peer.tailscale_ip.to_string(),
            state: "connected".into(),
            view_only: true,
            active_desktop: DesktopKind::Default,
            uac_control_active: false,
            privacy_paused: false,
            host_curtain_active: false,
        });
        assert!(!state.can_attach_file_stream(&attempt, &peer));

        // Switch to Default + controllable, but wrong peer -> blocked!
        state.update_session_summary(ServiceHostSession {
            session_id: attempt.clone(),
            peer_id: peer.peer_id.clone(),
            peer_name: peer.host_name.clone(),
            peer_ip: peer.tailscale_ip.to_string(),
            state: "connected".into(),
            view_only: false,
            active_desktop: DesktopKind::Default,
            uac_control_active: false,
            privacy_paused: false,
            host_curtain_active: false,
        });
        let mut wrong = peer.clone();
        wrong.peer_id = "other-peer".into();
        assert!(!state.can_attach_file_stream(&attempt, &wrong));
        assert!(!state.can_attach_file_stream("wrong-session", &peer));
        state.inner.lock().unwrap().active.as_mut().unwrap().scope =
            SettingsScope::Console([0; 32]);
        assert!(!state.can_attach_file_stream(&attempt, &peer));
        state.enforce_active_scope(ScopeCheck::Ready, false);
        assert!(state.inner.lock().unwrap().active.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn approval_lifecycle_and_disconnect_and_pin_reload() {
        let (dir, state) = temp_worker_state("approval");
        let peer = sample_peer();
        let (item, rx) = state.create_approval(&peer, false, false).unwrap();

        let WorkerReply::Snapshot {
            pending_approvals, ..
        } = state.snapshot()
        else {
            panic!("expected snapshot");
        };
        assert_eq!(pending_approvals.len(), 1);
        assert_eq!(pending_approvals[0].request_id, item.request_id);

        let (reply, exit) = state.handle_command(WorkerCommand::RespondApproval {
            request_id: item.request_id.clone(),
            allow: true,
            remember: true,
        });
        assert!(!exit);
        assert!(matches!(reply, WorkerReply::Ack { ok: true, .. }));
        assert_eq!(rx.await.unwrap(), ApprovalDecision::Once);

        // Second response for same approval returns ok=false.
        let (dup, _) = state.handle_command(WorkerCommand::RespondApproval {
            request_id: item.request_id,
            allow: false,
            remember: false,
        });
        assert!(matches!(dup, WorkerReply::Ack { ok: false, .. }));

        // Save PIN and reload into worker state.
        let cred = PinCredential::from_pin("849271").unwrap();
        state.store.save_pin(&cred).unwrap();
        let (reloaded, _) = state.handle_command(WorkerCommand::ReloadPin);
        assert!(matches!(reloaded, WorkerReply::Ack { ok: true, .. }));
        assert!(state.has_pin());

        // A failed reload must revoke stale credentials and must not ACK success.
        std::fs::write(dir.join("pin.json"), b"invalid").unwrap();
        let (failed, _) = state.handle_command(WorkerCommand::ReloadPin);
        assert!(matches!(failed, WorkerReply::Ack { ok: false, .. }));
        assert!(!state.has_pin());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fifth_attach_waits_for_a_handshake_slot_without_raising_the_cap() {
        let slots = Arc::new(Semaphore::new(4));
        let mut held = Vec::new();
        for _ in 0..4 {
            held.push(wait_for_preauth(&slots).await.unwrap());
        }
        let mut waiting = std::pin::pin!(wait_for_preauth(&slots));
        assert!(timeout(Duration::from_millis(5), &mut waiting)
            .await
            .is_err());
        drop(held.pop());
        let _fifth = waiting.await.unwrap();
        assert_eq!(slots.available_permits(), 0);
    }

    #[test]
    fn only_the_same_verified_peer_can_replace_an_unexpired_grace_slot() {
        let (dir, state) = temp_worker_state("replace");
        let peer = sample_peer();
        let mut other = peer.clone();
        other.peer_id.push('2');
        for expired in [false, true] {
            let id = state.reserve_attempt(None).unwrap();
            let (tx, _rx) = oneshot::channel();
            let vdd = TempVddList::default();
            let summary = ServiceHostSession {
                session_id: id.clone(),
                peer_id: peer.peer_id.clone(),
                peer_name: peer.host_name.clone(),
                peer_ip: peer.tailscale_ip.to_string(),
                state: "connected".into(),
                view_only: false,
                active_desktop: DesktopKind::Winlogon,
                uac_control_active: true,
                privacy_paused: false,
                host_curtain_active: false,
            };
            state
                .activate_new_session(&id, SettingsScope::Admin, 0, summary, tx, Arc::clone(&vdd))
                .unwrap();
            state
                .issue_resume_ticket(
                    &id,
                    &peer,
                    0,
                    false,
                    vec![EXT_FILE_TRANSFER.into()],
                    &[],
                    vdd,
                    DeviceSession::default(),
                )
                .unwrap();
            assert!(state.offer_resume(&peer).is_err());
            {
                let mut inner = state.inner.lock().unwrap();
                inner.active.as_mut().unwrap().summary.state = "reconnecting".into();
                inner.resume.as_mut().unwrap().expires_at = Some(if expired {
                    Instant::now()
                } else {
                    Instant::now() + RESUME_GRACE
                });
            }
            let slot = if expired {
                assert!(state.offer_resume(&other).unwrap().is_none());
                None
            } else {
                assert!(state.offer_resume(&other).is_err());
                let slot = state.offer_resume(&peer).unwrap().unwrap();
                let mut stale = slot.clone();
                stale.marker = Arc::new(());
                assert!(state.reserve_attempt(Some(&stale)).is_err());
                Some(slot)
            };
            let replacement = state.reserve_attempt(slot.as_ref()).unwrap();
            assert!(state.inner.lock().unwrap().resume.is_none());
            assert!(state.reserve_attempt(slot.as_ref()).is_err());
            state.release_attempt(&replacement);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn resume_ticket_is_single_use_and_invalidated_on_pin_change() {
        exercise_ticket(false, SettingsScope::Admin);
        exercise_ticket(true, SettingsScope::Admin);
        exercise_ticket(false, SettingsScope::Console([1; 32]));
    }

    #[test]
    fn worker_pause_cancels_files_and_survives_ticket_rotation_until_explicit_resume() {
        let (dir, state) = temp_worker_state("privacy");
        let peer = sample_peer();
        let id = state.reserve_attempt(None).unwrap();
        let (cancel, _rx) = oneshot::channel();
        let displays = TempVddList::default();
        let exts = vec![
            EXT_SESSION_RESUME.into(),
            EXT_DESKTOP_STATE.into(),
            EXT_HOST_PRIVACY_PAUSE.into(),
        ];
        let shared = SessionShared::new(
            id.clone(),
            peer.clone(),
            exts.clone(),
            false,
            state.clone(),
            displays.clone(),
        );
        let pause = |paused| {
            state
                .handle_command(WorkerCommand::SetPrivacyPaused { paused })
                .0
        };
        assert!(matches!(pause(true), WorkerReply::Ack { ok: false, .. }));
        state
            .activate_new_session(
                &id,
                SettingsScope::Admin,
                0,
                shared.summary(),
                cancel,
                displays.clone(),
            )
            .unwrap();
        let mut notices = displays.lock().unwrap().display.connect();
        let mut opts = state.options();
        for allowed in [true, false] {
            opts.allow_host_curtain = allowed;
            state.set_options(opts.clone());
            assert!(notices.has_changed().unwrap());
            assert!(matches!(notices.borrow_and_update().as_ref(),
                Some(WireMessage::HostCurtainState{allowed:flag,active:false,reason,..})
                    if *flag==allowed && (allowed || reason.as_deref()==Some("disabledByHost"))));
        }
        let transfer = state
            .files
            .register(&id, &peer, "file1".into(), Zeroizing::new("x".repeat(64)))
            .unwrap();
        let proof = state
            .issue_resume_ticket(
                &id,
                &peer,
                0,
                false,
                exts.clone(),
                &[],
                displays.clone(),
                DeviceSession::default(),
            )
            .unwrap();
        assert!(matches!(pause(true), WorkerReply::Ack { ok: true, .. }));
        assert!(*transfer.cancel_rx.borrow());
        assert!(!state.can_attach_file_stream(&id, &peer));
        assert!(
            matches!(state.snapshot(),WorkerReply::Snapshot{active_session:Some(s),..} if s.privacy_paused && !s.host_curtain_active)
        );
        let at = state
            .inner
            .lock()
            .unwrap()
            .active
            .as_ref()
            .unwrap()
            .paused_at;
        assert!(state.set_privacy(None, Some((&displays, at))));
        assert!(shared.privacy.paused());
        // Same transition as grace entry, independent of the test runner's desktop.
        {
            let mut inner = state.inner.lock().unwrap();
            inner.active.as_mut().unwrap().summary.state = "reconnecting".into();
            inner.resume.as_mut().unwrap().expires_at = Some(Instant::now() + RESUME_GRACE);
        }
        let slot = state.offer_resume(&peer).unwrap().unwrap();
        assert!(state.reserve_attempt(Some(&slot)).is_err());
        let (ok, list, _) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &exts,
                &[],
                (DesktopKind::Default, None),
                Some(&proof),
            )
            .unwrap();
        assert!(ok);
        let resumed =
            SessionShared::new(id.clone(), peer, exts, false, state.clone(), list.clone());
        let (cancel, _rx) = oneshot::channel();
        state
            .activate_resumed_session(SettingsScope::Admin, resumed.summary(), cancel, list, 0)
            .unwrap();
        assert!(resumed.privacy.paused());
        assert!(matches!(
            resumed.privacy_message(&session::SessionSnapshot::initial(vec![], false)),
            Some(WireMessage::HostPrivacyState { paused: true, .. })
        ));
        assert!(matches!(pause(false), WorkerReply::Ack { ok: true, .. }));
        assert!(!resumed.privacy.paused());
        state.finish_session(&id);
        assert!(displays.lock().unwrap().closed);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn exercise_ticket(revoke: bool, scope: SettingsScope) {
        let (dir, state) = temp_worker_state("resume");
        if revoke {
            let credential = tailnet_desk_tailnet::PinCredential::from_pin("849271").unwrap();
            state.store.save_pin(&credential).unwrap();
            state.inner.lock().unwrap().credential =
                Some((SettingsScope::LocalUser, Arc::new(credential)));
        }
        let peer = sample_peer();
        let attempt = state.reserve_attempt(None).unwrap();
        let (cancel_tx, _cancel_rx) = oneshot::channel();
        let vdd = TempVddList::default();
        let summary = ServiceHostSession {
            session_id: attempt.clone(),
            peer_id: peer.peer_id.clone(),
            peer_name: peer.host_name.clone(),
            peer_ip: peer.tailscale_ip.to_string(),
            state: "connected".into(),
            view_only: false,
            active_desktop: DesktopKind::Default,
            uac_control_active: false,
            privacy_paused: false,
            host_curtain_active: false,
        };
        state
            .activate_new_session(&attempt, scope, 0, summary, cancel_tx, vdd.clone())
            .unwrap();

        let exts = vec![EXT_SESSION_RESUME.to_owned()];
        let caps = vec![Capability::DirtyRectBgra];
        let token = state
            .issue_resume_ticket(
                &attempt,
                &peer,
                0,
                false,
                exts.clone(),
                &caps,
                vdd,
                DeviceSession::default(),
            )
            .unwrap();
        assert_eq!(token.len(), 43);

        // Manually enter grace without OS desktop dependency.
        let slot = {
            let mut inner = state.inner.lock().unwrap();
            inner.active.as_mut().unwrap().summary.state = "reconnecting".into();
            let deadline = Instant::now() + RESUME_GRACE;
            let t = inner.resume.as_mut().unwrap();
            t.expires_at = Some(deadline);
            ResumeSlot {
                scope,
                marker: t.marker.clone(),
                session_id: t.session_id.clone(),
                deadline,
            }
        };

        assert!(state.offer_resume(&peer).unwrap().unwrap().scope == scope);
        if revoke {
            assert!(state.has_pin());
            state.store.clear_pin().unwrap();
            let (reply, _) = state.handle_command(WorkerCommand::ReloadPin);
            assert!(matches!(reply, WorkerReply::Ack { ok: true, .. }));
            assert!(!state.has_pin());
            assert!(state
                .consume_resume_ticket(
                    &slot,
                    &peer,
                    false,
                    &exts,
                    &caps,
                    (DesktopKind::Default, None),
                    Some(&token)
                )
                .is_err());
            assert!(state.offer_resume(&peer).unwrap().is_none());
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let transient = if scope == SettingsScope::Admin {
            DesktopKind::Unknown
        } else {
            DesktopKind::Default
        };
        assert!(state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &exts,
                &caps,
                (transient, None),
                Some(&token)
            )
            .is_err());
        assert!(state.offer_resume(&peer).unwrap().is_some());
        let (ok, _, _) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &exts,
                &caps,
                (DesktopKind::Default, Some(SettingsScope::Console([2; 32]))),
                Some(&token),
            )
            .unwrap();
        assert_eq!(ok, scope == SettingsScope::Admin);
        // Single-use: second consume fails.
        assert!(state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &exts,
                &caps,
                (DesktopKind::Default, Some(scope)),
                Some(&token),
            )
            .is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn base64url_ticket_has_exact_43_chars_and_constant_time_compare_works() {
        let raw = std::array::from_fn(|i| i as u8);
        assert_eq!(
            encode_resume_ticket(&raw).as_str(),
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8"
        );
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"abcdef", b"abcdef"));
        assert!(!constant_time_eq(b"abcdef", b"bbcdef"));
        assert!(!constant_time_eq(b"abcdef", b"abxdef"));
        assert!(!constant_time_eq(b"abcdef", b"abcdeg"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }

    #[tokio::test]
    async fn approval_reply_cancels_on_client_eof_and_enforces_timeout() {
        assert_eq!(APPROVAL_TIMEOUT, Duration::from_secs(30));
        let (client, mut server) = tokio::io::duplex(32);
        let (_tx, rx) = oneshot::channel();
        drop(client);
        assert_eq!(
            approval_reply(&mut server, rx).await.unwrap_err(),
            "Connection closed"
        );

        let (_keep, mut server2) = tokio::io::duplex(32);
        let (_tx2, rx2) = oneshot::channel();
        let start = Instant::now();
        assert_eq!(
            approval_reply_with_timeout(&mut server2, rx2, Duration::from_millis(50))
                .await
                .unwrap(),
            ApprovalDecision::Denied
        );
        assert!(start.elapsed() >= Duration::from_millis(40));
    }
}
