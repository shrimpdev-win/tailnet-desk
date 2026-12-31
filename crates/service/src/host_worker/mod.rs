//! Active-console headless `SYSTEM` host engine (`tailnet-desk-svc --host-worker <nonce>`).
mod clipboard;
mod codec;
mod display;
mod files;
mod growth;
pub(crate) use growth::confirm_logged_off_growth;
mod hotkey;
pub(crate) use hotkey::ticks;
pub(crate) mod pointer_overlay;
mod priority;
mod refusals;
pub use codec::{host_hevc_advertisable, host_hevc_effective};
pub use files::{numbered_file_name, serve_local_selection};
mod session;
mod video;
pub use video::write_gated_frame;

use crate::{
    current_session, is_running_as_system, is_system_shutting_down, live_console,
    log_file::STATE_CHANGE,
    query_active_console_session_id, query_active_input_desktop,
    store::{self, DeviceAttempt, DeviceAuth, DeviceSession, HostConfig, HostStore, SettingsScope},
    worker_ipc::{
        connect_worker_pipe, recv_worker_message, send_worker_message, validate_worker_nonce,
        worker_pipe_name, Envelope, WorkerCommand, WorkerReply, WorkerSnapshot,
    },
    HostStop, ServiceError,
};
use rand::{rngs::OsRng, RngCore};
use session::{
    is_desktop_controllable, now_unix, read_pre_auth, run_active_session, validate_monitors,
    write_wire_message, ActiveSessionArgs, RememberSlot, SessionShared,
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tailnet_desk_capture::{
    BreakerRole, CaptureError, CircuitBreakerConfig, CrashCircuitBreaker,
    MultiMonitorCaptureManager,
};
use tailnet_desk_protocol::recovery::{is_transient_error, CONNECTION_CLOSED};
use tailnet_desk_protocol::{
    effective_uac_for_session, is_trusted_for_settings, ApprovalDecision, AuthMode, AuthStatus,
    Capability, CodecSessionState, DesktopKind, EffectiveInboundPolicy, ErrorCode,
    HostNotReceiving, MonitorInfo, PeerTagPolicy, RemoteSettingsAccess,
    SecurityLogBucket::{Access, Alert},
    ServiceApprovalItem, ServiceHostOptions, ServiceHostSession, TotpStatus, UnattendedAuthMode,
    WireMessage, APPROVAL_TIMED_OUT, DEFAULT_PORT, EXT_AUTH_TOTP_OTC, EXT_CLIPBOARD_IMAGE,
    EXT_CLIPBOARD_SYNC, EXT_DESKTOP_STATE, EXT_DISPLAY_MODE, EXT_FILE_TRANSFER, EXT_GHOST_POINTER,
    EXT_HOST_CURSOR_STATE, EXT_HOST_CURTAIN, EXT_HOST_PRIVACY_PAUSE, EXT_MULTI_MONITOR_STREAM,
    EXT_QUICK_ACTION_CHORD, EXT_REMEMBER_DEVICE, EXT_SESSION_RESUME, EXT_SUPPRESS_EDGE_SNAP,
    EXT_VIDEO_HEVC, EXT_VIRTUAL_DISPLAY, PROTOCOL_VERSION,
};
use tailnet_desk_tailnet::{
    validate_tailscale_ip, watch_local_status, AuthRateLimiter, CliTailscaleClient, PinCredential,
    PreAuthLimiter, PreAuthPermit, TagHistory, TailnetError, TailnetStatus, TailnetTlsListener,
    TailnetTlsStream, TailscaleClient, VerifiedPeer,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::{oneshot, watch, Semaphore},
    task::JoinSet,
    time::{timeout, Instant},
};
use zeroize::Zeroizing;

const RESUME_GRACE: Duration = Duration::from_secs(30);
const CONSOLE_GRACE: Duration = Duration::from_secs(2);
const DEVICE_CHECK_TRIES: u32 = 10;
const DEVICE_CHECK_RETRY: Duration = Duration::from_millis(50);
/// `consume_resume_ticket` could not read the device list and kept the ticket.
const DEVICES_BUSY: &str = "Device access temporarily unavailable";

const SUPPORTED_EXTRA_EXTENSIONS: &[&str] = &[
    EXT_REMEMBER_DEVICE,
    EXT_DISPLAY_MODE,
    EXT_HOST_CURTAIN,
    EXT_HOST_PRIVACY_PAUSE,
    tailnet_desk_protocol::EXT_MOVE_WINDOW,
    tailnet_desk_protocol::EXT_MOVE_FOREGROUND_WINDOW,
    tailnet_desk_protocol::EXT_HOST_FILE_PICKER,
    tailnet_desk_protocol::EXT_REMOTE_FILE_REVEAL,
    tailnet_desk_protocol::EXT_REMOTE_FILE_HANDOFF,
    EXT_GHOST_POINTER,
    EXT_AUTH_TOTP_OTC,
    EXT_HOST_CURSOR_STATE,
    EXT_SUPPRESS_EDGE_SNAP,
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
    tailnet_desk_protocol::shared_base_extensions(SUPPORTED_EXTENSIONS, offered)
}

fn negotiate_extra(
    selected: &[String],
    extra_extensions: &[String],
    capabilities: &[Capability],
    host_hevc_capable: bool,
) -> Vec<String> {
    let mut extra: Vec<String> = SUPPORTED_EXTRA_EXTENSIONS
        .iter()
        .filter(|&&ext| extra_extensions.iter().any(|e| e == ext))
        .map(|&ext| ext.to_owned())
        .collect();
    if host_hevc_capable
        && capabilities.contains(&Capability::H264AnnexB)
        && extra_extensions.iter().any(|e| e == EXT_VIDEO_HEVC)
    {
        extra.push(EXT_VIDEO_HEVC.to_owned());
    }
    tailnet_desk_protocol::restrict_window_move_extensions(selected, &mut extra);
    tailnet_desk_protocol::restrict_file_extensions(selected, &mut extra);
    tailnet_desk_protocol::restrict_media_extensions(selected, &mut extra);
    tailnet_desk_protocol::restrict_display_extensions(selected, &mut extra);
    extra
}

/// Public wrapper over the service host's Hello extension negotiation, used by
/// the G2 wire-compatibility E2E gate to test the production negotiation logic
/// directly against frozen v1.1.0 protocol messages.
pub fn negotiate_host_hello_extensions(
    offered: &[String],
    extra_extensions: &[String],
    capabilities: &[Capability],
    host_hevc_capable: bool,
) -> (Vec<String>, Vec<String>) {
    let selected = negotiate_extensions(offered);
    let extra = negotiate_extra(&selected, extra_extensions, capabilities, host_hevc_capable);
    (selected, extra)
}

fn fail_closed_breaker(reason: impl Into<String>) -> CrashCircuitBreaker {
    let breaker = CrashCircuitBreaker::in_memory(CircuitBreakerConfig {
        failure_threshold: 1,
        cooldown_secs: None,
        environment_fingerprint: None,
    });
    breaker.record_failure("gpu", 0, reason);
    breaker
}

const FINGERPRINT_GPU_KEY: &str = ";gpu=";
const FINGERPRINT_UNKNOWN_GPU: &str = "unknown";

fn compose_gpu_environment_fingerprint(app_version: &str, adapter: Option<&str>) -> String {
    format!(
        "app={app_version}{FINGERPRINT_GPU_KEY}{}",
        adapter.unwrap_or(FINGERPRINT_UNKNOWN_GPU)
    )
}

/// `app=<TailnetDesk version>;gpu=<vendor>:<device>:<subsystem>:<revision>;drv=<driver version>`
/// for the primary hardware display adapter. A TailnetDesk or GPU driver
/// upgrade changes it, which lets a tripped [`CrashCircuitBreaker`] heal
/// instead of pinning the host to the CPU fallback. The read-only DXGI probe
/// never panics; without an identifiable adapter (headless host, Session 0,
/// crashed driver) the GPU part is `unknown`.
fn build_gpu_environment_fingerprint() -> String {
    compose_gpu_environment_fingerprint(
        env!("CARGO_PKG_VERSION"),
        tailnet_desk_capture::circuit_breaker::primary_adapter_fingerprint().as_deref(),
    )
}

/// An unidentifiable GPU is absence of evidence, not evidence of change. A
/// driver that crashes back to the basic display adapter must not be able to
/// erase its own crash history, so for the same app version the fingerprint
/// already stored with the marker is kept.
fn settle_gpu_environment_fingerprint(probed: String, stored: Option<&str>) -> String {
    let unknown = format!("{FINGERPRINT_GPU_KEY}{FINGERPRINT_UNKNOWN_GPU}");
    let Some(app) = probed.strip_suffix(unknown.as_str()) else {
        return probed;
    };
    match stored {
        Some(stored)
            if stored
                .strip_prefix(app)
                .is_some_and(|rest| rest.starts_with(FINGERPRINT_GPU_KEY)) =>
        {
            stored.to_owned()
        }
        _ => probed,
    }
}

fn service_breaker_config(environment_fingerprint: String) -> CircuitBreakerConfig {
    CircuitBreakerConfig {
        failure_threshold: 2,
        cooldown_secs: Some(300),
        environment_fingerprint: Some(environment_fingerprint),
    }
}

fn open_store_breaker(store: &HostStore) -> CrashCircuitBreaker {
    if let Err(err) = store.ensure_dir() {
        tracing::warn!(
            %err,
            dir = %store.dir().display(),
            "HostStore directory unavailable; disabling GPU fail-closed"
        );
        return fail_closed_breaker(format!("host store dir unavailable: {err}"));
    }
    let stored = CrashCircuitBreaker::stored_environment_fingerprint(
        store.dir(),
        BreakerRole::ServiceWorker,
    );
    let fingerprint =
        settle_gpu_environment_fingerprint(build_gpu_environment_fingerprint(), stored.as_deref());
    open_store_breaker_with(store, fingerprint)
}

fn open_store_breaker_with(
    store: &HostStore,
    environment_fingerprint: String,
) -> CrashCircuitBreaker {
    match CrashCircuitBreaker::open_in_dir_with_config(
        store.dir(),
        BreakerRole::ServiceWorker,
        service_breaker_config(environment_fingerprint),
    ) {
        Ok(breaker) => breaker,
        Err(err) => {
            tracing::warn!(
                %err,
                dir = %store.dir().display(),
                "GPU circuit breaker unavailable; disabling GPU fail-closed"
            );
            fail_closed_breaker(err.to_string())
        }
    }
}

// The manager calls this only while no worker owns the marker.
pub(super) fn reset_stored_hevc(store: &HostStore) {
    let breaker = open_store_breaker(store);
    if breaker.is_persistent() {
        breaker.reset();
    }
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

fn same_peer(a: &VerifiedPeer, b: &VerifiedPeer) -> bool {
    a.peer_id == b.peer_id
        && a.tailnet_name == b.tailnet_name
        && a.tag_dns_suffix().eq_ignore_ascii_case(b.tag_dns_suffix())
        && a.tailscale_ip == b.tailscale_ip
}

fn permits_tags(policy: &PeerTagPolicy, peer: &VerifiedPeer) -> bool {
    !policy.is_restricted()
        || (!peer.is_expired(now_unix())
            && policy.permits(&peer.tailnet_name, peer.tag_evidence_suffix(), &peer.tags))
}

/// Only post-approval evidence can seed the live transport. A skipped or
/// unavailable lookup must not grant membership if the policy changes later.
#[derive(Clone, Copy)]
enum AdmissionTags {
    Verified,
    Skipped,
}

impl AdmissionTags {
    fn after_refresh(peer: &mut VerifiedPeer, renewal: Option<VerifiedPeer>) -> Self {
        if let Some(current) = renewal {
            *peer = current;
            Self::Verified
        } else {
            peer.invalidate_tags();
            Self::Skipped
        }
    }

    fn policy(self, store: &HostStore, peer: &VerifiedPeer) -> Option<EffectiveInboundPolicy> {
        // An empty tag list can be a verified match for a block-only policy.
        let suffix = match self {
            Self::Verified => peer.tag_evidence_suffix(),
            Self::Skipped => "",
        };
        store.admit_inbound(&peer.tailnet_name, &peer.peer_id, suffix, &peer.tags)
    }
}

fn permits_mode(policy: EffectiveInboundPolicy, mode: AuthMode) -> bool {
    match policy {
        EffectiveInboundPolicy::Normal => true,
        EffectiveInboundPolicy::AlwaysApprove => mode == AuthMode::HostApprovalPopup,
        EffectiveInboundPolicy::Blocked => false,
    }
}

const APPROVAL_COOLDOWN_BASE_SECS: u64 = 30;
const APPROVAL_COOLDOWN_MAX_SECS: u64 = 3600;
const APPROVAL_STRIKE_RESET: Duration = Duration::from_secs(3600);
const MAX_APPROVAL_COOLDOWN_ENTRIES: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ApprovalError {
    RateLimited(u64),
    Rejected(String),
}

impl std::fmt::Display for ApprovalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RateLimited(secs) => write!(f, "Approval rate limited ({secs}s)"),
            Self::Rejected(msg) => f.write_str(msg),
        }
    }
}

struct ApprovalCooldownEntry {
    strikes: u32,
    cooldown_until: Instant,
    last_strike: Instant,
}

/// Per-peer escalating cooldown for denied, timed-out, or cancelled approval
/// prompts so an unauthenticated peer cannot spam the console with popups.
#[derive(Default)]
struct ApprovalCooldown {
    entries: HashMap<String, ApprovalCooldownEntry>,
}

impl ApprovalCooldown {
    fn prune(&mut self, now: Instant) {
        self.entries
            .retain(|_, e| now < e.cooldown_until + APPROVAL_STRIKE_RESET);
    }

    fn check_allowed(&mut self, peer_id: &str, now: Instant) -> Result<(), u64> {
        self.prune(now);
        let Some(entry) = self.entries.get(peer_id) else {
            return Ok(());
        };
        if entry.cooldown_until > now {
            let rem = entry.cooldown_until.saturating_duration_since(now);
            let secs = rem.as_secs() + u64::from(rem.subsec_nanos() > 0);
            Err(secs.max(1))
        } else {
            Ok(())
        }
    }

    fn record_strike(&mut self, peer_id: &str, now: Instant) -> u64 {
        self.prune(now);
        if !self.entries.contains_key(peer_id)
            && self.entries.len() >= MAX_APPROVAL_COOLDOWN_ENTRIES
        {
            if let Some(victim) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| (e.cooldown_until > now, e.cooldown_until, e.last_strike))
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&victim);
            }
        }
        let entry = self
            .entries
            .entry(peer_id.to_owned())
            .or_insert(ApprovalCooldownEntry {
                strikes: 0,
                cooldown_until: now,
                last_strike: now,
            });
        let secs = APPROVAL_COOLDOWN_BASE_SECS
            .saturating_mul(1u64 << entry.strikes.min(10))
            .min(APPROVAL_COOLDOWN_MAX_SECS);
        entry.strikes = entry.strikes.saturating_add(1);
        entry.cooldown_until = now + Duration::from_secs(secs);
        entry.last_strike = now;
        secs
    }

    fn record_allowed(&mut self, peer_id: &str) {
        self.entries.remove(peer_id);
    }
}

struct ApprovalWait {
    request_id: String,
    deadline: Instant,
}

struct PendingApproval {
    item: ServiceApprovalItem,
    peer: VerifiedPeer,
    deadline: Instant,
    reply: oneshot::Sender<ApprovalReply>,
}

/// How a request for approval ended. Only `Decided` can let the viewer in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ApprovalReply {
    Decided(ApprovalDecision),
    /// Nobody answered.
    TimedOut,
    /// This control request was withdrawn, not declined by the operator.
    ControlWithdrawn,
    /// Another authenticated session activated while this prompt was waiting.
    Superseded,
}

impl Default for ApprovalReply {
    fn default() -> Self {
        Self::Decided(ApprovalDecision::Denied)
    }
}

#[derive(Default)]
pub(super) struct TemporaryDisplays {
    closed: bool,
    display: display::DisplayControls,
    ids: Vec<u32>,
    removing: Option<tailnet_desk_capture::vdd_control::RemovalClaim>,
}

impl TemporaryDisplays {
    #[cfg(test)]
    fn close(&mut self) -> Vec<u32> {
        let (curtain, modes, ids) = self.begin_close();
        display::finish_close(&curtain, &modes);
        ids
    }

    fn begin_close(&mut self) -> (Arc<display::CurtainControl>, display::SharedModes, Vec<u32>) {
        if let Some(id) = self.removing.take().and_then(|claim| claim.finish()) {
            self.register(id);
        }
        self.closed = true;
        let (curtain, modes) = self.display.close_handles();
        (curtain, modes, std::mem::take(&mut self.ids))
    }

    fn forget(&mut self, id: u32) {
        self.ids.retain(|known| *known != id);
        if self.removing.as_ref().is_some_and(|claim| claim.is_for(id)) {
            self.removing = None;
        }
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

/// How long the end of the worker waits for the removal of temporary displays.
pub(super) const DISPLAY_CLEANUP_AT_EXIT: Duration = Duration::from_secs(5);
/// Only an add still inside the driver can extend the total exit budget.
pub(super) const PENDING_VDD_AT_EXIT: Duration =
    tailnet_desk_capture::vdd_control::ADD_SETTLE_TIME.saturating_add(DISPLAY_CLEANUP_AT_EXIT);
pub(super) const SHUTDOWN_PENDING_VDD: &str = "shutting down with pending display";

/// How long a disconnect waits for key releases before it locks the PC anyway.
const INPUT_RELEASE_BEFORE_LOCK: Duration = Duration::from_millis(300);

fn close_displays(list: &TempVddList) -> Vec<u32> {
    let (curtain, modes, ids) = list.lock().unwrap_or_else(|e| e.into_inner()).begin_close();
    display::finish_close(&curtain, &modes);
    ids
}

/// Only a positive absence is safe to use as evidence of logoff. A query
/// failure must still go through normal verification for console file access.
pub(crate) fn console_signed_in(session: u32) -> bool {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows::Win32::{
        Foundation::{ERROR_NO_TOKEN, HANDLE},
        System::RemoteDesktop::WTSQueryUserToken,
    };

    let mut raw = HANDLE::default();
    // SAFETY: On success WTS returns a new owned handle. Never retain it.
    unsafe {
        match WTSQueryUserToken(session, &mut raw) {
            Ok(()) => {
                drop(OwnedHandle::from_raw_handle(raw.0));
                true
            }
            Err(error) => error.code() != ERROR_NO_TOKEN.to_hresult(),
        }
    }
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

/// The account that a one-time code or an OTP signs in for. `console` was seen
/// before the handshake. With nobody signed in then, only the administrator's own
/// proof opens the sign-in screen: someone may have signed in since, and their
/// code must not reach further than their account.
fn code_scope(
    console: Option<SettingsScope>,
    owner: Option<SettingsScope>,
    prelogin: bool,
) -> Option<SettingsScope> {
    console.or(match owner {
        Some(SettingsScope::Admin) => prelogin.then_some(SettingsScope::Admin),
        owner => owner,
    })
}

/// Evaluates whether `scope` may serve `desktop`.
/// When `allow_pre_login` is `false`, even `SettingsScope::Admin` refuses boot-time
/// pre-login `Winlogon` (`active() == None`) so runtime enforcement matches UI state (P2-1).
fn permits_desktop(
    scope: SettingsScope,
    desktop: DesktopKind,
    active: impl FnOnce() -> Option<SettingsScope>,
    allow_uac: bool,
    allow_pre_login: bool,
) -> bool {
    let desktop_ok =
        desktop == DesktopKind::Default || (allow_uac && desktop == DesktopKind::Winlogon);
    match scope {
        SettingsScope::Admin => {
            desktop_ok && (allow_pre_login || desktop == DesktopKind::Default || active().is_some())
        }
        SettingsScope::Console(_) => desktop_ok && active() == Some(scope),
        SettingsScope::LocalUser => desktop == DesktopKind::Default,
        SettingsScope::Unbound => false,
    }
}

// Windows can log off the console before the service receives PRESHUTDOWN.
pub(super) fn session_watch_stop(shutting_down: bool) -> HostStop {
    if shutting_down {
        HostStop::Restart
    } else {
        HostStop::Disconnect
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

    #[cfg(test)]
    fn desktop(
        scope: SettingsScope,
        desktop: DesktopKind,
        user: impl FnOnce() -> Option<SettingsScope>,
        allow_uac: bool,
    ) -> Self {
        Self::desktop_with_prelogin(scope, desktop, user, allow_uac, true)
    }

    fn desktop_with_prelogin(
        scope: SettingsScope,
        desktop: DesktopKind,
        user: impl FnOnce() -> Option<SettingsScope>,
        allow_uac: bool,
        allow_pre_login: bool,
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
        match desktop {
            DesktopKind::Unknown => Self::Missing,
            DesktopKind::ScreenSaver => Self::Held,
            DesktopKind::Winlogon if !allow_uac => Self::Held,
            DesktopKind::Winlogon if !allow_pre_login && user().is_none() => Self::Missing,
            DesktopKind::Winlogon | DesktopKind::Default => Self::Ready,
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
    auth_mode: AuthMode,
    otp_verified: bool,
    /// What the session is doing now; the viewer may have chosen it.
    view_only: bool,
    /// The one-time code only ever granted viewing. Never set by the viewer's
    /// own toggle, so a resume cannot turn that choice into a limit.
    view_only_cap: bool,
    base_extensions: Vec<String>,
    extra_extensions: Vec<String>,
    codec_state: codec::SharedCodecState,
    capabilities: Vec<Capability>,
    expires_at: Option<Instant>,
    temporary_vdd: TempVddList,
}

impl ResumeTicket {
    fn belongs_to(&self, peer: &VerifiedPeer) -> bool {
        self.peer_id == peer.peer_id
            && self.tailnet_name == peer.tailnet_name
            && self.peer_ip == peer.tailscale_ip
    }

    fn fits(&self, base: &[String], extra: &[String], capabilities: &[Capability]) -> bool {
        tailnet_desk_protocol::is_resume_extensions_compatible(
            &self.base_extensions,
            &self.extra_extensions,
            base,
            extra,
        ) && self.capabilities == non_view_capabilities(capabilities)
    }
}

#[derive(Clone)]
struct ResumeSlot {
    scope: SettingsScope,
    auth_mode: AuthMode,
    otp_verified: bool,
    marker: Arc<()>,
    session_id: String,
    deadline: Instant,
}

struct ActiveSlot {
    privacy: Arc<display::PrivacyGate>,
    curtain: Arc<display::CurtainControl>,
    modes: tailnet_desk_capture::PendingModes,
    devices: DeviceSession,
    paused_at: u32,
    /// The number of the latest pause, from `WorkerInner::pauses`.
    pause: u64,
    scope: SettingsScope,
    scope_held: Arc<AtomicBool>,
    missing_since: Option<Instant>,
    // The latest verification of this transport, also used during resume grace.
    peer: VerifiedPeer,
    tag_history: TagHistory,
    auth_mode: AuthMode,
    otp_verified: bool,
    auth_policy: Option<TotpStatus>,
    summary: ServiceHostSession,
    cancel: Option<oneshot::Sender<HostStop>>,
    input: Option<session::InputReleaser>,
    temporary_vdd: TempVddList,
    codec: Arc<codec::CodecControl>,
}

impl ActiveSlot {
    fn accepts_file(&self, session_id: &str, peer: &VerifiedPeer) -> bool {
        self.summary.session_id == session_id
            && self.summary.state == "connected"
            && !self.scope_held.load(Ordering::Acquire)
            && !self.privacy.paused()
            && self.summary.active_desktop == DesktopKind::Default
            && !self.summary.view_only
            && !self.devices.view_only()
            && same_peer(&self.peer, peer)
    }

    /// The caller checked identity and expiry. Only a newer observation can
    /// replace a denial; conflicting simultaneous answers withdraw proof.
    fn publish_peer(&mut self, current: &mut VerifiedPeer) -> bool {
        self.tag_history.constrain(&self.peer, current);
        if current.verified_at_unix < self.peer.verified_at_unix {
            return false;
        }
        self.peer.verified_at_unix = current.verified_at_unix;
        self.peer.ttl_secs = current.ttl_secs;
        self.peer.tags_verified = current.tags_verified;
        if self.peer.tags != current.tags {
            self.peer.tags.clone_from(&current.tags);
        }
        true
    }
}

/// What is left to do for a retired session once the admission lock is free.
/// Display drivers and the input thread can be slow, so neither may run under it.
#[must_use]
#[derive(Default)]
struct Teardown<'a> {
    cancel: Option<(oneshot::Sender<HostStop>, HostStop)>,
    lock_console: bool,
    input: Option<session::InputReleaser>,
    displays: Option<DisplayTeardown<'a>>,
}

struct DisplayTeardown<'a> {
    list: TempVddList,
    restoring: std::sync::MutexGuard<'a, ()>,
    // Held from retirement under `inner` until the last ID has a new owner.
    pending: display::PendingJob,
    stopping: bool,
}

impl ActiveSlot {
    fn summary(&self) -> ServiceHostSession {
        let mut summary = self.summary.clone();
        summary.privacy_paused = self.privacy.paused();
        summary.pause = Some(self.pause);
        summary.host_curtain_active = self.curtain.is_active();
        summary.origin_auth_mode = Some(self.auth_mode);
        summary.otp_verified = self.otp_verified;
        summary
    }
}

struct AuthAttempt {
    id: String,
    policy: Option<TotpStatus>,
    /// This attempt replaced a session in resume grace. Its automatic lock is
    /// still owed unless the attempt becomes the next session.
    lock_if_abandoned: bool,
    /// Keep the replaced session's outputs until this attempt succeeds or is abandoned.
    inherited_displays: Vec<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListenerFailure {
    Tailscale,
    Identity,
    Port,
    Other,
}

impl ListenerFailure {
    /// What often is over in a moment is told only if it lasts this long.
    const TOLD_AFTER: Duration = Duration::from_secs(5);

    /// Tailscale is asked once more before the port is opened.
    fn of_bind(error: &TailnetError) -> Self {
        match error {
            TailnetError::Tls(_) => Self::Port,
            _ => Self::Tailscale,
        }
    }
}

impl From<ListenerFailure> for HostNotReceiving {
    fn from(failure: ListenerFailure) -> Self {
        match failure {
            ListenerFailure::Tailscale => Self::Tailscale,
            ListenerFailure::Identity => Self::Identity,
            ListenerFailure::Port => Self::Port,
            ListenerFailure::Other => Self::Other,
        }
    }
}

struct WorkerInner {
    stopping: bool,
    disarm_pending: bool,
    bind_ip: Option<String>,
    /// Why it does not listen, since it last did.
    listener_failure: Option<ListenerFailure>,
    fingerprint: Option<String>,
    options: ServiceHostOptions,
    credential: Option<(SettingsScope, Arc<PinCredential>)>,
    pin_generation: u64,
    attempt_in_flight: Option<AuthAttempt>,
    active: Option<ActiveSlot>,
    /// The number of the latest pause. A session that comes back counts like one. It begins
    /// with the time of the start, so no number comes twice, not even after a restart.
    pauses: u64,
    resume: Option<ResumeTicket>,
    pending: Vec<PendingApproval>,
    approval_cooldown: ApprovalCooldown,
}

impl WorkerInner {
    fn next_pause(&mut self) -> u64 {
        self.pauses += 1;
        self.pauses
    }

    fn admission_closed(&self) -> bool {
        self.stopping
            || self.disarm_pending
            || self
                .options
                .host_disarm_at_unix
                .is_some_and(|at| now_unix() >= at)
    }

    fn lock_after_disconnect(&self, desktop: impl FnOnce() -> DesktopKind, lock: impl FnOnce()) {
        if self.options.auto_lock_on_disconnect
            && self.active.is_none()
            && desktop() == DesktopKind::Default
        {
            lock();
        }
    }
}

pub(crate) struct WorkerState {
    store: HostStore,
    breaker: CrashCircuitBreaker,
    config_watch: Mutex<store::watch::ConfigWatch>,
    inner: Mutex<WorkerInner>,
    /// Held while a retired session's displays are restored. Taken under `inner`,
    /// and never held while waiting for `inner`.
    display_restore: Mutex<()>,
    display_adds: Arc<display::PendingWork>,
    display_restores: Arc<display::PendingWork>,
    growth: Mutex<growth::Generation>,
    /// Temporary displays of ended sessions that could not be removed yet.
    leftovers: tailnet_desk_capture::vdd_control::Leftovers<()>,
    #[cfg(test)]
    console_locks: std::sync::atomic::AtomicUsize,
    /// Runs once between a check of the console and what follows from it.
    #[cfg(test)]
    console_checked: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    limiter: Arc<Mutex<AuthRateLimiter>>,
    pin_gate: Arc<Semaphore>,
    listener_wake: Arc<tokio::sync::Notify>,
    files: files::FileTransferRegistry,
    pointer: OnceLock<pointer_overlay::GhostPointerOverlay>,
}

/// The saved options and PIN that a worker starts with.
type StoredSettings = (HostConfig, Option<(SettingsScope, PinCredential)>);

/// Small enough for a number of the page.
fn now_unix_ms() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |now| now.as_millis() as u64)
}

/// Never replaces unreadable settings with defaults: automatic locking would be
/// off without anyone noticing.
fn load_stored_settings(store: &HostStore) -> Result<StoredSettings, ServiceError> {
    let config = store::retry_read(|| store.load_config())?;
    let mut was_read = false;
    let pin = match store::retry_read(|| store.read_pin(&mut was_read)) {
        // Waiting does not repair a damaged PIN. It opens nothing until it is
        // replaced, and the user can still approve connections. A file that could not
        // be read or decrypted is not damaged, even if it can be read by now.
        Err(err) if was_read => {
            tracing::warn!(%err, "damaged unattended access data ignored");
            None
        }
        pin => pin?,
    };
    Ok((config, pin))
}

impl WorkerState {
    #[cfg(test)]
    pub(crate) fn new(store: HostStore) -> Self {
        let settings = load_stored_settings(&store).unwrap_or_default();
        Self::with_settings(store, settings)
    }

    fn with_settings(store: HostStore, (config, pin): StoredSettings) -> Self {
        let breaker = open_store_breaker(&store);
        let cred = pin.map(|(scope, pin)| (scope, Arc::new(pin)));
        let fp = store.load_fingerprint();
        Self {
            store,
            breaker,
            config_watch: Mutex::default(),
            inner: Mutex::new(WorkerInner {
                stopping: false,
                disarm_pending: false,
                bind_ip: None,
                listener_failure: None,
                fingerprint: fp,
                options: config.options,
                credential: cred,
                pin_generation: 0,
                attempt_in_flight: None,
                active: None,
                pauses: now_unix_ms(),
                resume: None,
                pending: Vec::new(),
                approval_cooldown: ApprovalCooldown::default(),
            }),
            display_restore: Mutex::new(()),
            display_adds: Default::default(),
            display_restores: Default::default(),
            growth: Mutex::default(),
            leftovers: Default::default(),
            #[cfg(test)]
            console_locks: Default::default(),
            #[cfg(test)]
            console_checked: Default::default(),
            limiter: Arc::new(Mutex::new(AuthRateLimiter::new(5, 600, 900))),
            pin_gate: Arc::new(Semaphore::new(1)),
            listener_wake: Arc::new(tokio::sync::Notify::new()),
            files: files::FileTransferRegistry::new(),
            pointer: OnceLock::new(),
        }
    }

    pub(crate) fn wake_listener(&self) {
        self.listener_wake.notify_one();
    }

    /// Waits before the listener is tried again. A wake ends the wait and starts the
    /// schedule over. Returns whether this worker has to stop.
    async fn pause_listener(
        &self,
        delay: Duration,
        shutdown: &mut watch::Receiver<bool>,
        backoff: &mut ListenerBackoff,
    ) -> bool {
        tokio::select! {
            _ = shutdown.changed() => return true,
            _ = self.listener_wake.notified() => backoff.reset(),
            _ = tokio::time::sleep(delay) => {}
        }
        false
    }

    fn hide_pointer(&self) {
        if let Some(overlay) = self.pointer.get() {
            overlay.hide_immediately();
        }
    }

    fn alert(&self, peer: &VerifiedPeer, event: &'static str) {
        self.store.audit(
            Alert,
            event,
            Some((
                &peer.peer_id,
                &peer.host_name,
                &peer.tailscale_ip.to_string(),
            )),
            "",
        );
    }

    /// Records a sign-in that ended without an answer. Nobody was refused.
    fn alert_unfinished(&self, peer: &VerifiedPeer, error: &str) {
        match error {
            CONNECTION_CLOSED => self.alert(peer, "approvalCancelled"),
            // The rule for this device changed after it had connected.
            "Connection declined" => self.alert(peer, "blockedPeer"),
            _ => {}
        }
    }

    fn malformed_auth(&self, peer: &VerifiedPeer) {
        let limited = self.limiter.lock().map_or(true, |mut limiter| {
            limiter.record_failure(&peer.peer_id, now_unix()).is_some()
        });
        self.alert(peer, if limited { "rateLimited" } else { "authFailed" });
    }

    fn audit_session(&self, summary: &ServiceHostSession, event: &'static str) {
        self.store.audit_with_session(
            Access,
            event,
            Some((&summary.peer_id, &summary.peer_name, &summary.peer_ip)),
            if summary.view_only {
                "viewOnly"
            } else {
                "control"
            },
            Some(&summary.session_id),
        );
    }

    // Every terminal path retires the sole session under the admission lock.
    // A transport loss during resume grace is not a terminal disconnect.
    // The caller runs the teardown after releasing the admission lock.
    fn take_active_locked(&self, inner: &mut WorkerInner) -> Option<(ActiveSlot, Teardown<'_>)> {
        let (active, mut teardown) = self.retire_active_locked(inner)?;
        teardown.lock_console = self.owes_console_lock(inner);
        Some((active, teardown))
    }

    // Retires the session without deciding on the automatic lock.
    fn retire_active_locked(&self, inner: &mut WorkerInner) -> Option<(ActiveSlot, Teardown<'_>)> {
        let mut active = inner.active.take()?;
        active.scope_held.store(true, Ordering::Release);
        active.curtain.disable_silent();
        active.privacy.close_media();
        self.hide_pointer();
        self.audit_session(&active.summary, "sessionEnded");
        let teardown = Teardown {
            input: active.input.take(),
            displays: Some(self.retire_displays(active.temporary_vdd.clone(), inner.stopping)),
            ..Teardown::default()
        };
        Some((active, teardown))
    }

    fn retire_displays(&self, list: TempVddList, stopping: bool) -> DisplayTeardown<'_> {
        DisplayTeardown {
            list,
            restoring: self.begin_display_restore(),
            pending: self.display_restores.reserve(),
            stopping,
        }
    }

    fn begin_display_restore(&self) -> std::sync::MutexGuard<'_, ()> {
        self.display_restore
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn owes_console_lock(&self, inner: &WorkerInner) -> bool {
        let mut owed = false;
        #[cfg(not(test))]
        if self.store.is_system_store() {
            inner.lock_after_disconnect(crate::console_desktop, || owed = true);
        }
        #[cfg(test)]
        inner.lock_after_disconnect(|| DesktopKind::Default, || owed = true);
        owed
    }

    // Ends an unfinished authentication. Returns whether the PC must be locked now.
    fn abandon_attempt_locked(&self, inner: &mut WorkerInner) -> bool {
        let Some(attempt) = inner.attempt_in_flight.take() else {
            return false;
        };
        session::cleanup_temporary_vdd(
            &self.leftovers,
            &self.display_restores,
            attempt.inherited_displays,
        );
        attempt.lock_if_abandoned && self.owes_console_lock(inner)
    }

    fn lock_console(&self) {
        #[cfg(test)]
        self.console_locks.fetch_add(1, Ordering::AcqRel);
        #[cfg(not(test))]
        if crate::console_desktop() == DesktopKind::Default {
            // SAFETY: console_desktop verifies this worker is on the active
            // physical console. Windows may already be locking it.
            let _ = unsafe { windows::Win32::System::Shutdown::LockWorkStation() };
        }
    }

    // Must be called without the admission lock.
    fn finish_teardown(&self, teardown: Teardown<'_>) {
        let Teardown {
            cancel,
            lock_console,
            input,
            displays,
        } = teardown;
        if let Some((tx, cause)) = cancel {
            let _ = tx.send(cause);
        }
        if lock_console {
            // Keys cannot be released on the lock screen, so release them first.
            if let Some(input) = input {
                input.release_within(INPUT_RELEASE_BEFORE_LOCK);
            }
            self.lock_console();
        }
        if let Some(displays) = displays {
            // Once admission is closed, no successor needs the admission barrier.
            // A slow mode restore must not prevent the manager receiving its ACK.
            if displays.stopping {
                let list = displays.list.clone();
                let leftovers = self.leftovers.clone();
                let restores = self.display_restores.clone();
                let pending = restores.reserve();
                let started = thread::Builder::new()
                    .name("svc-display-restore".into())
                    .spawn(move || {
                        let ids = close_displays(&list);
                        session::cleanup_temporary_vdd(&leftovers, &restores, ids);
                        drop(pending);
                    });
                if started.is_ok() {
                    return;
                }
                // Thread creation failed. The original reservation still owns the work.
            }
            let ids = close_displays(&displays.list);
            // Never held while waiting for `inner`, which the next step takes.
            drop(displays.restoring);
            self.clean_displays(ids);
            drop(displays.pending);
        }
    }

    /// Removes temporary displays of an ended session. While another session runs, that
    /// one shows them, so they go when it ends. Must be called without the admission lock.
    fn clean_displays(&self, ids: Vec<u32>) {
        if ids.is_empty() {
            return;
        }
        // Held to the end, so that no session starts in between and misses them.
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(replacement) = inner
            .attempt_in_flight
            .as_mut()
            .filter(|attempt| attempt.lock_if_abandoned)
        {
            replacement.inherited_displays.extend(ids);
            return;
        }
        let ids = match &inner.active {
            Some(active) => {
                let mut list = active
                    .temporary_vdd
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                ids.into_iter().filter(|id| !list.register(*id)).collect()
            }
            None => ids,
        };
        session::cleanup_temporary_vdd(&self.leftovers, &self.display_restores, ids);
    }

    /// Lets a disconnect release this session's keys before it locks the PC.
    fn attach_input(&self, scope_held: &Arc<AtomicBool>, input: session::InputReleaser) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = inner
            .active
            .as_mut()
            .filter(|a| Arc::ptr_eq(&a.scope_held, scope_held))
        {
            active.input = Some(input);
        }
    }

    pub(super) fn breaker(&self) -> CrashCircuitBreaker {
        self.breaker.clone()
    }

    pub(super) fn mark_clean_shutdown(&self) {
        self.breaker.mark_clean_shutdown();
    }

    pub(super) fn files(&self) -> &files::FileTransferRegistry {
        &self.files
    }

    fn admit_peer(&self, peer: &VerifiedPeer) -> Option<EffectiveInboundPolicy> {
        if peer.is_expired(now_unix()) {
            return None;
        }
        AdmissionTags::Verified.policy(&self.store, peer)
    }

    fn control_allowed(&self, network: &str, peer_id: &str) -> bool {
        matches!(self.store.peer_view_only(network, peer_id), Ok(false))
    }

    /// A file offer, remote action and socket claim all require the same live
    /// transport. Never hold the worker lock while reading the protected stores.
    fn with_live_file_policy<T>(
        &self,
        session_id: &str,
        peer: &VerifiedPeer,
        action: impl FnOnce(&ActiveSlot, PeerTagPolicy, u64) -> Option<T>,
    ) -> Option<T> {
        let (transport, devices) = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let active = inner
                .active
                .as_ref()
                .filter(|a| a.accepts_file(session_id, peer))?;
            (active.scope_held.clone(), active.devices.clone())
        };
        if devices.grant_revoked() != Some(false) {
            return None;
        }
        let (inbound, tags) = self
            .store
            .file_stream_policy(&peer.tailnet_name, &peer.peer_id)?;
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let active = inner.active.as_ref()?;
        let now = now_unix();
        let current = &active.peer;
        if !Arc::ptr_eq(&transport, &active.scope_held)
            || !active.accepts_file(session_id, peer)
            || !permits_mode(inbound, active.auth_mode)
            || current.is_expired(now)
            || !tags.permits(
                &current.tailnet_name,
                current.tag_evidence_suffix(),
                &current.tags,
            )
        {
            return None;
        }
        action(active, tags, now)
    }

    fn with_file_stream<T>(
        &self,
        session_id: &str,
        peer: &VerifiedPeer,
        claim: impl FnOnce(&ActiveSlot) -> Option<T>,
    ) -> Option<T> {
        self.with_live_file_policy(session_id, peer, |active, tags, now| {
            // The attaching socket needs its own proof, not just the session's.
            if peer.is_expired(now)
                || !tags.permits(&peer.tailnet_name, peer.tag_evidence_suffix(), &peer.tags)
            {
                return None;
            }
            claim(active)
        })
    }

    #[cfg(test)]
    fn file_stream_scope(&self, session_id: &str, peer: &VerifiedPeer) -> Option<SettingsScope> {
        self.with_file_stream(session_id, peer, |active| Some(active.scope))
    }

    fn file_desktop_allowed(&self, scope: SettingsScope) -> bool {
        crate::console_desktop() == DesktopKind::Default
            && permits_desktop(
                scope,
                DesktopKind::Default,
                SettingsScope::active_console,
                false,
                false,
            )
            && self
                .host_scope()
                .and_then(|host| session_scope(host, scope))
                == Some(scope)
    }

    #[cfg(test)]
    pub(crate) fn can_attach_file_stream(&self, session_id: &str, peer: &VerifiedPeer) -> bool {
        self.file_stream_scope(session_id, peer)
            .is_some_and(|scope| self.file_desktop_allowed(scope))
    }

    fn record_attachment(
        &self,
        pending: &files::PendingAttachment<'_>,
        session_id: &str,
        tls: &VerifiedPeer,
        current: Option<&mut VerifiedPeer>,
    ) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = inner.active.as_mut().filter(|a| {
            Arc::ptr_eq(&a.scope_held, &pending.scope_held) && a.accepts_file(session_id, tls)
        }) else {
            return false;
        };
        let now = now_unix();
        if tls.is_expired(now) {
            return false;
        }
        match current {
            Some(fresh)
                if same_peer(tls, fresh)
                    && !fresh.is_expired(now)
                    && fresh.verified_at_unix >= tls.verified_at_unix =>
            {
                pending.publish(|| {
                    // A concurrent lookup may already have advanced the slot.
                    // Keep that newer proof and evaluate this socket separately.
                    active.publish_peer(fresh);
                })
            }
            // The failed lookup followed authentication. Its failure is new
            // evidence, even if another stream renewed the peer since TLS.
            None => pending.publish(|| {
                active.tag_history.invalidate(&mut active.peer, now);
            }),
            _ => false,
        }
    }

    async fn claim_file_stream<
        F: std::future::Future<Output = Result<VerifiedPeer, TailnetError>>,
    >(
        &self,
        session_id: &str,
        transfer_id: &str,
        token: &str,
        mut peer: VerifiedPeer,
        verify: impl FnOnce(Ipv4Addr) -> F,
        desktop_allowed: impl FnOnce(SettingsScope) -> bool,
    ) -> Option<oneshot::Sender<TailnetTlsStream>> {
        // Authenticate before the lookup, but leave the one-use token intact
        // until both the live transport and all file permissions are checked.
        let pending = self
            .files
            .pending_attachment(session_id, transfer_id, token, &peer)?;
        let scope = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner
                .active
                .as_ref()
                .filter(|a| {
                    Arc::ptr_eq(&a.scope_held, &pending.scope_held)
                        && a.accepts_file(session_id, &peer)
                })?
                .scope
        };
        if self.store.peer_tag_policy().ok()?.is_restricted() {
            let mut current = verify(peer.tailscale_ip).await.ok();
            if !self.record_attachment(&pending, session_id, &peer, current.as_mut()) {
                return None;
            }
            // Read policy after publishing: a concurrent enforcement either
            // saw the new evidence or changed the policy we are reading now.
            let policy = self.store.peer_tag_policy().ok();
            let denied = |p: &VerifiedPeer| policy.as_ref().is_none_or(|t| !permits_tags(t, p));
            if current.as_ref().is_none_or(denied) {
                self.disconnect_if(|slot| {
                    slot.is_some_and(|a| {
                        Arc::ptr_eq(&a.scope_held, &pending.scope_held) && denied(&a.peer)
                    })
                });
                return None;
            }
            peer = current?;
        } else {
            // This socket's TLS-era tags cannot admit it under a newly enabled
            // restriction. Skipping the extra CLI call says nothing about the live peer.
            peer.invalidate_tags();
        }
        if !desktop_allowed(scope) {
            return None;
        }
        // A resume keeps the session ID, not the transport. A concurrent
        // renewal on this transport need not have exactly the socket's tags.
        self.with_file_stream(session_id, &peer, |active| {
            if active.scope != scope || !Arc::ptr_eq(&active.scope_held, &pending.scope_held) {
                return None;
            }
            pending.claim()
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
        let stored = inner.options.allow_uac_control;
        if store.is_system_store() {
            store::uac_control_in_force(stored)
        } else {
            stored
        }
    }

    pub(crate) fn allows_uac_control(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::allows_uac_locked(&self.store, &inner)
    }

    pub(super) fn session_allows_uac(
        &self,
        network: &str,
        peer_id: &str,
        auth_mode: Option<AuthMode>,
        otp_verified: bool,
        view_only: bool,
    ) -> bool {
        Self::session_allows_uac_with_policy(
            &self.store,
            network,
            peer_id,
            auth_mode,
            otp_verified,
            view_only,
            self.allows_uac_control(),
        )
    }

    fn session_allows_uac_with_policy(
        store: &HostStore,
        network: &str,
        peer_id: &str,
        auth_mode: Option<AuthMode>,
        otp_verified: bool,
        view_only: bool,
        policy_uac: bool,
    ) -> bool {
        if view_only || !policy_uac {
            return false;
        }
        // The policy protects the PC, so it applies at the sign-in screen and to
        // every account, not only to the one that set it.
        let Ok(rules) = store.settings_enforcement() else {
            return false;
        };
        let remote = rules.policy.remote;
        if matches!(remote, RemoteSettingsAccess::AllowAll) {
            return true;
        }
        // A trusted PC that signed in without its OTP is not what the owner asked for.
        if matches!(remote, RemoteSettingsAccess::TrustedWithOtp)
            && !(otp_verified && (rules.has_totp || rules.foreign_totp))
        {
            return false;
        }
        let trusted = store
            .peer_inbound_policy(network, peer_id)
            .is_ok_and(|p| is_trusted_for_settings(p, auth_mode, view_only));
        effective_uac_for_session(true, remote, trusted)
    }

    fn permits_now(&self, scope: SettingsScope) -> bool {
        self.permits_now_for(scope, false)
    }

    fn permits_now_for(&self, scope: SettingsScope, view_only: bool) -> bool {
        let allow_pre_login = self
            .host_scope_and_prelogin()
            .is_some_and(|(_, pre_login)| pre_login);
        self.permits_now_for_prelogin(scope, view_only, allow_pre_login)
    }

    fn permits_now_with_prelogin(&self, scope: SettingsScope, allow_pre_login: bool) -> bool {
        self.permits_now_for_prelogin(scope, false, allow_pre_login)
    }

    fn permits_now_for_prelogin(
        &self,
        scope: SettingsScope,
        view_only: bool,
        allow_pre_login: bool,
    ) -> bool {
        permits_desktop(
            scope,
            crate::console_desktop(),
            SettingsScope::active_console,
            !view_only && self.allows_uac_control(),
            allow_pre_login,
        )
    }

    pub(crate) fn allows_hevc(&self) -> bool {
        self.options().allow_hevc
    }

    fn maybe_prewarm_hevc_probe(&self) {
        if self.allows_hevc() {
            codec::start_host_hevc_probe(&self.breaker);
        }
    }

    pub(crate) fn set_options(&self, options: ServiceHostOptions) {
        let allow_host_curtain = options.allow_host_curtain;
        if !options.allow_hevc {
            codec::stop_host_hevc_probe();
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = &inner.active {
            if (inner.options.allow_remote_vdd_control && !options.allow_remote_vdd_control)
                || (inner.options.auto_create_vdd_on_headless
                    && !options.auto_create_vdd_on_headless)
            {
                active.privacy.invalidate_vdd();
            }
            if inner.options.share_clipboard_to_viewer != options.share_clipboard_to_viewer {
                // Even a complete off/on cycle between polls retires queued work.
                active.privacy.invalidate_clipboard();
            }
            if !options.allow_hevc {
                active.codec.downgrade_session();
            }
            // Under the same lock as in the start of a session, which must not undo this.
            active.curtain.set_allowed(allow_host_curtain);
        }
        if !options.allow_hevc {
            if let Some(ticket) = &inner.resume {
                ticket
                    .codec_state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .hevc_locked_out = true;
            }
        }
        if !options.allow_ghost_pointer {
            self.hide_pointer();
        }
        if options.host_disarm_at_unix != inner.options.host_disarm_at_unix {
            inner.disarm_pending = false;
        }
        inner.options = options;
    }

    /// As if the present pause had begun a second earlier.
    #[cfg(test)]
    fn age_pause(&self) {
        if let Some(active) = &mut self.inner.lock().unwrap().active {
            active.paused_at = active.paused_at.wrapping_sub(1000);
        }
    }

    fn set_privacy(&self, paused: Option<bool>, hotkey: Option<(&TempVddList, u32)>) -> bool {
        self.set_privacy_of(None, None, paused, hotkey, None, hotkey::ticks)
    }

    /// Changes nothing if another session than `session_id` is connected, or if another
    /// pause than `pause` is to be ended. Nor does a resume right after the pause, but that
    /// is no failure. `now` tells the time.
    fn set_privacy_of(
        &self,
        session_id: Option<&str>,
        pause: Option<u64>,
        paused: Option<bool>,
        hotkey: Option<(&TempVddList, u32)>,
        expires: Option<u32>,
        now: impl FnOnce() -> u32,
    ) -> bool {
        let paused_modes = {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let inner = &mut *inner;
            let Some(active) = inner
                .active
                .as_mut()
                .filter(|a| session_id.is_none_or(|id| a.summary.session_id == id))
            else {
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
            if !paused && pause.is_some_and(|number| number != active.pause) {
                return false;
            }
            if !paused && active.privacy.paused() {
                // Waiting for the session above can take long.
                let now = now();
                if expires.is_some_and(|end| hotkey::after(now, end)) {
                    return false;
                }
                if hotkey::too_soon(now, active.paused_at) {
                    return true;
                }
            }
            active.privacy.set(paused);
            if paused {
                inner.pauses += 1;
                active.pause = inner.pauses;
                active.curtain.disable("privacyPaused");
                self.hide_pointer();
                active.paused_at = hotkey::ticks();
                self.files.cancel_session(&active.summary.session_id);
                Some(active.modes.clone())
            } else {
                None
            }
        };
        if let Some(modes) = paused_modes {
            modes.cancel();
        }
        true
    }

    pub(crate) fn reload_pin(&self) -> bool {
        // The old PIN opens nothing any more, also while the new state cannot be read.
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.credential = None;
        inner.pin_generation = inner.pin_generation.wrapping_add(1);
        let generation = inner.pin_generation;
        let teardown = self.invalidate_resume_locked(&mut inner);
        drop(inner);
        self.finish_teardown(teardown);
        let Ok(loaded) = store::retry_read(|| self.store.scoped_pin()) else {
            return false;
        };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // A later reload may have been faster, and this may be what was there before it.
        if inner.pin_generation == generation {
            inner.credential = loaded.map(|(scope, pin)| (scope, Arc::new(pin)));
        }
        true
    }

    fn set_listener_info(&self, ip: Option<String>, fingerprint: Option<String>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if ip.is_some() {
            inner.listener_failure = None;
        }
        inner.bind_ip = ip;
        if fingerprint.is_some() {
            inner.fingerprint = fingerprint;
        }
    }

    /// Keeps the reason. The retries go on for as long as it lasts, so it is only logged
    /// when it is new.
    fn listener_failed(&self, reason: ListenerFailure, error: &dyn std::fmt::Display) -> bool {
        self.set_listener_info(None, None);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.listener_failure.replace(reason) == Some(reason) {
            return false;
        }
        drop(inner);
        let what = match reason {
            ListenerFailure::Tailscale => "Tailscale state",
            ListenerFailure::Identity => "host certificate",
            ListenerFailure::Port => "port",
            ListenerFailure::Other => "listener",
        };
        tracing::warn!(target: STATE_CHANGE, %error, "not receiving connections: {what} unavailable");
        true
    }

    /// Call again and again while something else keeps connections away, and without a `why`
    /// once that is over. A reason that says more stays.
    fn listener_waits(
        &self,
        since: &mut Option<Instant>,
        why: Option<&dyn std::fmt::Display>,
        now: Instant,
    ) {
        let Some(why) = why else {
            *since = None;
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner
                .listener_failure
                .take_if(|reason| *reason == ListenerFailure::Other);
            return;
        };
        let since = *since.get_or_insert(now);
        let known = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner
                .listener_failure
                .is_some_and(|reason| reason != ListenerFailure::Other)
        };
        if !known && now.saturating_duration_since(since) >= ListenerFailure::TOLD_AFTER {
            self.listener_failed(ListenerFailure::Other, why);
        }
    }

    /// Call after each accept, and when the listener waits for the next connection again. An
    /// error about one connection says nothing about the listener. It can come between those
    /// of a listener that is broken.
    fn listener_accepts(
        &self,
        failing: &mut Option<Instant>,
        error: Option<&TailnetError>,
        ip: Ipv4Addr,
        now: Instant,
    ) {
        match error {
            Some(error @ TailnetError::Tls(_)) => self.listener_waits(failing, Some(error), now),
            Some(_) => {}
            None if failing.take().is_some() => self.set_listener_info(Some(ip.to_string()), None),
            None => {}
        }
    }

    /// The connection of the session. A resumed session has another one, although it keeps its
    /// ID and its cover.
    fn connection(&self) -> Option<Arc<AtomicBool>> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.active.as_ref().map(|a| a.scope_held.clone())
    }

    /// Stops a connection and ends the cover, because of what was found out about the console
    /// for it. Every such check ends here: the viewer can have come back in the meantime, and
    /// the cover is then that of the next connection. `false` if so.
    fn hold_connection(&self, gate: &Arc<AtomicBool>) -> bool {
        // Nobody else uses this one, so queued input is blocked without waiting for the lock.
        gate.store(true, Ordering::Release);
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = inner
            .active
            .as_ref()
            .filter(|a| Arc::ptr_eq(&a.scope_held, gate))
        else {
            return false;
        };
        // A check that found the console again can have opened it just before the lock.
        gate.store(true, Ordering::Release);
        active.curtain.disable("secureDesktop");
        active.privacy.close_media();
        self.hide_pointer();
        self.files.cancel_session(&active.summary.session_id);
        true
    }

    pub(super) fn enforce_active_scope(&self, console: ScopeCheck, refresh: bool) {
        self.enforce_scope_of(None, console, refresh);
    }

    /// `of` is the connection from before the caller asked for `console`, if it did.
    fn enforce_scope_of(&self, of: Option<&Arc<AtomicBool>>, console: ScopeCheck, refresh: bool) {
        let mut watch = self.config_watch.lock().unwrap_or_else(|e| e.into_inner());
        if refresh {
            watch.invalidate();
        }
        let slot = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let policy_uac = Self::allows_uac_locked(&self.store, &inner);
            inner.active.as_ref().map(|active| {
                let effective_uac = Self::session_allows_uac_with_policy(
                    &self.store,
                    &active.peer.tailnet_name,
                    &active.peer.peer_id,
                    Some(active.auth_mode),
                    active.otp_verified,
                    active.summary.view_only,
                    policy_uac,
                );
                (active.scope, effective_uac, active.scope_held.clone())
            })
        };
        let same = |gate: &Arc<AtomicBool>| of.is_none_or(|of| Arc::ptr_eq(of, gate));
        let Some((scope, allow_uac, gate)) = slot.filter(|(_, _, gate)| same(gate)) else {
            return;
        };
        let (enabled_cfg, unreadable) = match watch.enabled_config(&self.store) {
            Ok(config) => (config, false),
            Err(_) => (None, true),
        };
        let allow_pre_login = enabled_cfg.is_some_and(|(_, pre_login)| pre_login);
        let check = if console == ScopeCheck::Ready {
            ScopeCheck::desktop_with_prelogin(
                scope,
                crate::console_desktop(),
                SettingsScope::active_console,
                allow_uac,
                allow_pre_login,
            )
        } else {
            console
        };
        // A save or a virus scan can briefly hold the file. Pause like for a missing
        // console, and end the session only if the settings stay unreadable.
        let check = if unreadable && check != ScopeCheck::Revoked {
            ScopeCheck::Missing
        } else {
            check
        };
        #[cfg(test)]
        if let Some(meanwhile) = self.console_checked.lock().unwrap().take() {
            meanwhile();
        }
        if check != ScopeCheck::Ready && !self.hold_connection(&gate) {
            return;
        }
        let authorized = check != ScopeCheck::Revoked
            && (unreadable
                || enabled_cfg
                    .map(|(host, _)| host)
                    .and_then(|host| session_scope(host, scope))
                    == Some(scope));
        let stop = session_watch_stop(
            matches!(check, ScopeCheck::Missing | ScopeCheck::Revoked) && is_system_shutting_down(),
        );
        self.end_session(stop, |slot| {
            // A resumed session has a new gate even when its ID is reused.
            let Some(active) = slot.filter(|a| Arc::ptr_eq(&a.scope_held, &gate)) else {
                return false;
            };
            if !authorized || check.expires(&mut active.missing_since, Instant::now()) {
                return true;
            }
            if check == ScopeCheck::Ready {
                gate.store(false, Ordering::Release);
                active.privacy.reopen_media();
            }
            false
        });
    }

    fn host_scope(&self) -> Option<SettingsScope> {
        self.host_scope_and_prelogin().map(|(scope, _)| scope)
    }

    fn host_scope_and_prelogin(&self) -> Option<(SettingsScope, bool)> {
        let (scope, config) = self.store.scoped_config().ok()??;
        config
            .enabled
            .then_some((scope, config.pre_login_access_enabled))
    }

    /// Whether the stored settings say that remote access is off.
    fn turned_off(&self) -> bool {
        matches!(self.store.scoped_config(), Ok(Some((_, config))) if !config.enabled)
    }

    fn pin_scope(&self) -> Option<SettingsScope> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .credential
            .as_ref()
            .map(|(scope, _)| *scope)
    }

    /// Whether the PIN can be used on the screen that is up now.
    fn has_pin(&self) -> bool {
        self.pin_scope()
            .is_some_and(|scope| scope == SettingsScope::LocalUser || self.permits_now(scope))
    }

    /// Whether a PIN is set for whoever is at the console, whatever is on the screen.
    fn pin_configured(&self) -> bool {
        self.pin_scope().is_some_and(|scope| {
            !matches!(scope, SettingsScope::Console(_))
                || SettingsScope::active_console() == Some(scope)
        })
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

    fn prune_pending_locked(inner: &mut WorkerInner, unix: u64) {
        let now = Instant::now();
        let closed: Vec<_> = inner
            .pending
            .extract_if(.., |p| p.reply.is_closed())
            .collect();
        for entry in closed {
            inner
                .approval_cooldown
                .record_strike(&entry.peer.peer_id, now);
        }
        let expired: Vec<_> = inner
            .pending
            .extract_if(.., |p| p.deadline <= now || p.peer.is_expired(unix))
            .collect();
        for entry in expired {
            // A clock change can invalidate the peer before the timer fires.
            // Dropping the sender here would look like an explicit refusal.
            inner
                .approval_cooldown
                .record_strike(&entry.peer.peer_id, now);
            let _ = entry.reply.send(ApprovalReply::TimedOut);
        }
    }

    fn invalidate_resume_locked(&self, inner: &mut WorkerInner) -> Teardown<'_> {
        if inner.resume.take().is_some()
            && inner
                .active
                .as_ref()
                .is_some_and(|a| a.summary.state == "reconnecting")
        {
            if let Some((_, teardown)) = self.take_active_locked(inner) {
                return teardown;
            }
        }
        Teardown::default()
    }

    pub(crate) fn snapshot(&self) -> WorkerReply {
        let pin_configured = self.pin_configured();
        let recent_receives = self.files().recent_receives();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_unix();
        Self::prune_pending_locked(&mut inner, now);
        let allow_uac_control = Self::allows_uac_locked(&self.store, &inner);
        let allow_hevc = inner.options.allow_hevc;
        WorkerReply::Snapshot(Box::new(WorkerSnapshot {
            bind_ip: inner.bind_ip.clone(),
            port: DEFAULT_PORT,
            unattended_pin_configured: pin_configured,
            host_fingerprint_sha256: inner.fingerprint.clone(),
            allow_uac_control,
            allow_hevc,
            active_session: inner.active.as_ref().map(ActiveSlot::summary),
            active_network: inner.active.as_ref().map(|a| a.peer.tailnet_name.clone()),
            active_dns_suffix: inner.active.as_ref().and_then(|a| {
                let suffix = a.peer.tag_evidence_suffix();
                (!suffix.is_empty() && !a.peer.is_expired(now)).then(|| suffix.to_owned())
            }),
            pending_approvals: inner.pending.iter().map(|p| p.item.clone()).collect(),
            recent_receives,
            not_receiving: inner.listener_failure.map(Into::into),
        }))
    }

    #[cfg(test)]
    fn create_approval(
        &self,
        peer: &VerifiedPeer,
        can_remember: bool,
        view_only: bool,
    ) -> Result<(ApprovalWait, oneshot::Receiver<ApprovalReply>), ApprovalError> {
        self.create_approval_checked(peer, can_remember, view_only, false)
    }

    fn create_approval_checked(
        &self,
        peer: &VerifiedPeer,
        can_remember: bool,
        view_only: bool,
        reject_if_connected: bool,
    ) -> Result<(ApprovalWait, oneshot::Receiver<ApprovalReply>), ApprovalError> {
        // Read the policy under the lock, so a policy change either is seen here or
        // finds this approval pending.
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.admission_closed() {
            return Err(ApprovalError::Rejected("Host disabled".into()));
        }
        let live_policy = self
            .admit_peer(peer)
            .ok_or_else(|| ApprovalError::Rejected("Connection declined".into()))?;
        if reject_if_connected
            && inner
                .active
                .as_ref()
                .is_some_and(|a| a.summary.state != "reconnecting" || !same_peer(&a.peer, peer))
        {
            return Err(ApprovalError::Rejected("Host already connected".into()));
        }
        let can_remember = can_remember && live_policy == EffectiveInboundPolicy::Normal;
        let unix = now_unix();
        Self::prune_pending_locked(&mut inner, unix);
        let now = Instant::now();
        if let Some(existing) = inner
            .pending
            .iter()
            .find(|p| p.peer.peer_id == peer.peer_id)
        {
            let rem = existing.deadline.saturating_duration_since(now);
            let secs = rem.as_secs() + u64::from(rem.subsec_nanos() > 0);
            return Err(ApprovalError::RateLimited(secs.max(1)));
        }
        if let Err(retry_after) = inner.approval_cooldown.check_allowed(&peer.peer_id, now) {
            return Err(ApprovalError::RateLimited(retry_after));
        }
        if inner.pending.len() >= 4 {
            return Err(ApprovalError::Rejected("Too many pending approvals".into()));
        }
        // Bound the prompt once, after the policy read. Neither a clock rollback
        // nor starting the socket wait late can extend the verified lifetime.
        let limit = peer
            .approval_window(unix)
            .ok_or_else(|| ApprovalError::Rejected(PEER_EXPIRED.into()))?;
        let wait = ApprovalWait {
            request_id: random_hex_128(),
            deadline: now + limit,
        };
        let item = ServiceApprovalItem {
            request_id: wait.request_id.clone(),
            peer_id: peer.peer_id.clone(),
            peer_name: peer.host_name.clone(),
            peer_ip: peer.tailscale_ip.to_string(),
            requested_at_unix: unix,
            expires_at_tick: Some(ticks().wrapping_add(limit.as_millis() as u32)),
            can_remember,
            view_only,
        };
        let (tx, rx) = oneshot::channel();
        inner.pending.push(PendingApproval {
            item,
            peer: peer.clone(),
            deadline: wait.deadline,
            reply: tx,
        });
        drop(inner);
        // A cap enforced just before insertion would miss this request. Read
        // it after publication, outside the lock, as we do when answering.
        if !view_only && !self.control_allowed(&peer.tailnet_name, &peer.peer_id) {
            self.cancel_approval_without_strike(&wait.request_id);
            return Err(ApprovalError::Rejected(CONTROL_WITHDRAWN.into()));
        }
        Ok((wait, rx))
    }

    fn cancel_approval_without_strike(&self, request_id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = inner
            .pending
            .iter()
            .position(|p| p.item.request_id == request_id)
        {
            let entry = inner.pending.remove(pos);
            let _ = entry.reply.send(ApprovalReply::ControlWithdrawn);
        }
    }

    fn settle_unfinished_approval(&self, request_id: &str, record_strike: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_pending_locked(&mut inner, now_unix());
        if let Some(pos) = inner
            .pending
            .iter()
            .position(|p| p.item.request_id == request_id)
        {
            let entry = inner.pending.remove(pos);
            if record_strike {
                inner
                    .approval_cooldown
                    .record_strike(&entry.peer.peer_id, Instant::now());
            }
            let _ = entry.reply.send(ApprovalReply::TimedOut);
        }
    }

    #[cfg(test)]
    pub(crate) fn respond_approval(&self, request_id: &str, allow: bool, remember: bool) -> bool {
        self.respond_approval_until(request_id, allow, remember, None)
            .unwrap_or(false)
    }

    /// `None`: the answer came after `expires`, so nothing is decided. Waiting for the session
    /// counts as well.
    fn respond_approval_until(
        &self,
        request_id: &str,
        allow: bool,
        remember: bool,
        expires: Option<u32>,
    ) -> Option<bool> {
        // The cap may already be saved while its enforcement command is in
        // flight. Read it outside the lock, then recheck the request and deadline.
        let control_allowed = if allow {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = inner
                .pending
                .iter()
                .find(|p| p.item.request_id == request_id)
            else {
                return Some(false);
            };
            if entry.item.view_only {
                true
            } else {
                let network = entry.peer.tailnet_name.clone();
                let peer_id = entry.peer.peer_id.clone();
                drop(inner);
                self.control_allowed(&network, &peer_id)
            }
        } else {
            true
        };
        let tags = allow.then(|| self.store.peer_tag_policy());
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_pending_locked(&mut inner, now_unix());
        let Some(pos) = inner
            .pending
            .iter()
            .position(|p| p.item.request_id == request_id)
        else {
            return Some(false);
        };
        if expires.is_some_and(|end| hotkey::after(ticks(), end)) {
            return None;
        }
        let entry = inner.pending.remove(pos);
        if !control_allowed {
            let _ = entry.reply.send(ApprovalReply::ControlWithdrawn);
            return Some(false);
        }
        if tags.is_some_and(|result| !result.is_ok_and(|p| permits_tags(&p, &entry.peer))) {
            let _ = entry.reply.send(ApprovalReply::default());
            return Some(false);
        }
        if allow {
            inner.approval_cooldown.record_allowed(&entry.peer.peer_id);
        } else {
            inner
                .approval_cooldown
                .record_strike(&entry.peer.peer_id, Instant::now());
        }
        let decision = ApprovalDecision::new(allow, remember && entry.item.can_remember);
        Some(entry.reply.send(ApprovalReply::Decided(decision)).is_ok())
    }

    #[cfg(test)]
    pub(crate) fn disconnect_active(&self) -> bool {
        self.disconnect_if(|_| true)
    }

    // Close admission before the marker write and the final Disconnect. A
    // handshake can already have an approval or even a redeemed resume ticket.
    fn close_admission(&self) {
        let lock = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            // Start tracking before revocation can make the driver return, not
            // after the possibly slow console lock, marker write or session drain.
            let _ = self.display_adds.start_exit();
            inner.stopping = true;
            if let Some(active) = &inner.active {
                active.privacy.invalidate_vdd();
            }
            inner.pending.clear();
            self.abandon_attempt_locked(&mut inner)
        };
        if lock {
            self.lock_console();
        }
    }

    fn shutdown(&self, cause: HostStop) {
        self.close_admission();
        self.mark_clean_shutdown();
        self.end_session(cause, |_| true);
    }

    // The lease can be filled in after AuthResponse, even on a transport
    // without sessionResume. Register it before the viewer can send consent.
    async fn attach_device_session(
        &self,
        session_id: &str,
        devices: &DeviceSession,
    ) -> Result<(), String> {
        for _ in 0..DEVICE_CHECK_TRIES {
            {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let active = inner
                    .active
                    .as_mut()
                    .filter(|a| a.summary.session_id == session_id)
                    .ok_or("Session cancelled")?;
                // Serialize a previously authenticated lease with RevokeDeviceLease.
                match devices.resume_permission_for(&active.peer, now_unix()) {
                    Some(true) => {
                        active.devices = devices.clone();
                        return Ok(());
                    }
                    Some(false) => return Err("Device access revoked".into()),
                    // Another process is using the device list. Look again shortly.
                    None => {}
                }
            }
            tokio::time::sleep(DEVICE_CHECK_RETRY).await;
        }
        Err("Device access unavailable".into())
    }

    pub(crate) fn enforce_peer_policy(
        &self,
        network: &str,
        peer_id: &str,
        policy: EffectiveInboundPolicy,
    ) {
        self.enforce_inbound(ApprovalReply::default(), |peer, _| {
            if peer.peer_id == peer_id && (network.is_empty() || peer.tailnet_name == network) {
                policy
            } else {
                EffectiveInboundPolicy::Normal
            }
        });
    }

    /// Load the protected settings before taking the admission lock. Neither a
    /// trusted rule nor a manual approval can override the tag restriction.
    pub(crate) fn enforce_default_policy(&self) {
        match (self.store.inbound_evaluator(), self.store.peer_tag_policy()) {
            (Ok(policy_of), Ok(tags)) => {
                self.enforce_inbound(ApprovalReply::default(), |peer, _| {
                    if permits_tags(&tags, peer) {
                        policy_of(&peer.tailnet_name, &peer.peer_id)
                    } else {
                        EffectiveInboundPolicy::Blocked
                    }
                })
            }
            _ => self.enforce_inbound(ApprovalReply::default(), |_, _| {
                EffectiveInboundPolicy::Blocked
            }),
        }
    }

    /// Evict the session and resume ticket, and settle pending approvals, of each
    /// peer whose effective policy no longer allows them.
    fn enforce_inbound(
        &self,
        refusal: ApprovalReply,
        policy_of: impl Fn(&VerifiedPeer, bool) -> EffectiveInboundPolicy,
    ) {
        let mut denied_replies = Vec::new();
        let teardown = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut teardown = Teardown::default();
            let denied = inner.pending.extract_if(.., |entry| {
                match policy_of(&entry.peer, entry.item.view_only) {
                    EffectiveInboundPolicy::Blocked => true,
                    EffectiveInboundPolicy::AlwaysApprove => {
                        entry.item.can_remember = false;
                        false
                    }
                    EffectiveInboundPolicy::Normal => false,
                }
            });
            denied_replies.extend(denied.map(|entry| entry.reply));
            let active = inner
                .active
                .as_ref()
                .map(|a| (a, policy_of(&a.peer, a.summary.view_only)));
            let drop_active = active.is_some_and(|(a, policy)| !permits_mode(policy, a.auth_mode));
            // A ticket is not tag evidence. Only its own live (or reconnecting)
            // slot can attest membership, including any renewal since it was issued.
            let drop_ticket = inner.resume.as_ref().is_some_and(|ticket| {
                drop_active
                    || active.is_none_or(|(a, policy)| {
                        a.summary.session_id != ticket.session_id
                            || !ticket.belongs_to(&a.peer)
                            || !permits_mode(policy, ticket.auth_mode)
                    })
            });
            if drop_active {
                if let Some((mut active, retired)) = self.take_active_locked(&mut inner) {
                    teardown = retired;
                    self.files.end_session(&active.summary.session_id);
                    self.store
                        .remember_disconnect(&active.summary.session_id, now_unix());
                    teardown.cancel = active.cancel.take().map(|tx| (tx, HostStop::Disconnect));
                }
            }
            if drop_ticket {
                if let Some(ticket) = inner.resume.take() {
                    // An evicted session already restores the list it shares.
                    if !drop_active {
                        teardown.displays =
                            Some(self.retire_displays(ticket.temporary_vdd, inner.stopping));
                    }
                }
            }
            teardown
        };
        for reply in denied_replies {
            let _ = reply.send(refusal);
        }
        self.finish_teardown(teardown);
    }

    fn disconnect_if(&self, check: impl FnOnce(Option<&mut ActiveSlot>) -> bool) -> bool {
        self.end_session(HostStop::Disconnect, check)
    }

    fn end_session(
        &self,
        cause: HostStop,
        check: impl FnOnce(Option<&mut ActiveSlot>) -> bool,
    ) -> bool {
        let teardown = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !check(inner.active.as_mut()) {
                return false;
            }
            self.files.cancel_all();
            inner.pending.clear();
            inner.resume.take();
            let Some((mut active, mut teardown)) = self.take_active_locked(&mut inner) else {
                return false;
            };
            if cause == HostStop::Disconnect {
                self.store
                    .remember_disconnect(&active.summary.session_id, now_unix());
            }
            teardown.cancel = active.cancel.take().map(|tx| (tx, cause));
            teardown
        };
        self.finish_teardown(teardown);
        true
    }

    /// Publish the evidence before reading policy, so a concurrent enforcement
    /// either sees this result or has already changed the policy we read below.
    /// An unavailable lookup clears tags even when the old identity may be used
    /// for a little longer on an unrestricted host.
    fn record_peer_check(
        &self,
        session: &SessionShared,
        mut checked: Option<&mut VerifiedPeer>,
        now: u64,
    ) -> bool {
        let peer = &session.peer;
        if checked
            .as_deref()
            .is_some_and(|p| !same_peer(peer, p) || p.is_expired(now))
        {
            return false;
        }
        let mut superseded = None;
        let (mode, view_only, devices) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(active) = inner.active.as_mut().filter(|a| {
                a.summary.state == "connected" && Arc::ptr_eq(&a.scope_held, &session.scope_held)
            }) else {
                return false;
            };
            if let Some(current) = checked.as_deref_mut() {
                // A grant lookup and the periodic check can finish out of order.
                // Give the caller the newest proof as well as keeping it here.
                if !active.publish_peer(current) {
                    superseded = Some(std::mem::replace(current, active.peer.clone()));
                }
            } else {
                active.tag_history.invalidate(&mut active.peer, now);
            }
            if active.peer.is_expired(now) {
                return false;
            }
            (
                active.auth_mode,
                active.summary.view_only,
                active.devices.clone(),
            )
        };
        // A conflicting denial is not proof of a harmless timing inversion.
        if superseded
            .as_ref()
            .is_some_and(|p| self.admit_peer(p).is_none())
        {
            return false;
        }
        // Expiry of a remembered credential prevents resume or new control,
        // not continued viewing. Explicit revocation applies during grace too.
        if (!view_only && devices.view_only()) || devices.grant_revoked() != Some(false) {
            return false;
        }
        let suffix = checked
            .as_deref()
            .map_or("", VerifiedPeer::tag_evidence_suffix);
        let current = checked.as_deref().unwrap_or(peer);
        let network = &current.tailnet_name;
        let access = if view_only {
            self.store
                .admit_inbound(network, &current.peer_id, suffix, &current.tags)
        } else {
            // Read the PC cap, inbound rule and tag restrictions together.
            self.store
                .file_stream_policy(network, &current.peer_id)
                .filter(|(_, tags)| tags.permits(network, suffix, &current.tags))
                .map(|(inbound, _)| inbound)
        };
        access.is_some_and(|policy| permits_mode(policy, mode))
    }

    fn refresh_session_summary(&self, session: &SessionShared) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = inner.active.as_mut().filter(|a| {
            a.summary.state == "connected" && Arc::ptr_eq(&a.scope_held, &session.scope_held)
        }) {
            // Read after taking the same lock as change_session_view. A delayed
            // desktop notification cannot restore obsolete control permissions.
            active.summary = session.summary();
        }
    }

    // Serialize a request for control with EnforcePeerViewOnly. Either this
    // observes the new cap, or the worker command sees a control session.
    fn change_session_view(
        &self,
        session: &SessionShared,
        view_only: bool,
        tags: AdmissionTags,
        apply: impl FnOnce() -> Option<ServiceHostSession>,
    ) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let active = inner.active.as_ref();
        if session.ended.load(Ordering::Acquire)
            || (!view_only && session.scope_held())
            || active.is_some_and(|a| {
                a.summary.state != "connected" || !Arc::ptr_eq(&a.scope_held, &session.scope_held)
            })
        {
            return false;
        }
        if !view_only {
            let Some(active) = active else {
                return false;
            };
            // Use this transport's last renewal, not the original Hello. Pausing
            // the tag filter does not extend the identity or a device lease.
            let peer = &active.peer;
            if active.summary.session_id != session.session_id
                || !same_peer(peer, &session.peer)
                || active.devices.view_only()
            {
                return false;
            }
            let Some((inbound, policy)) = self
                .store
                .file_stream_policy(&peer.tailnet_name, &peer.peer_id)
            else {
                return false;
            };
            let now = now_unix();
            if !permits_mode(inbound, active.auth_mode)
                || peer.is_expired(now)
                || (policy.is_restricted() && matches!(tags, AdmissionTags::Skipped))
                || !policy.permits(&peer.tailnet_name, peer.tag_evidence_suffix(), &peer.tags)
                || !active.devices.permits_resume_for(peer, now)
            {
                return false;
            }
        }
        let Some(summary) = apply() else {
            return false;
        };
        if let Some(active) = inner.active.as_mut() {
            active.summary = summary;
        }
        if let Some(t) = inner
            .resume
            .as_mut()
            .filter(|t| t.session_id == session.session_id && t.expires_at.is_none())
        {
            t.view_only = view_only;
        }
        true
    }

    #[cfg(test)]
    fn offer_resume(&self, peer: &VerifiedPeer) -> Result<Option<ResumeSlot>, String> {
        self.offer_resume_to(peer, "TailnetDesk")
    }

    fn offer_resume_to(
        &self,
        peer: &VerifiedPeer,
        client_name: &str,
    ) -> Result<Option<ResumeSlot>, String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // Serialize the decision with a host disconnect during resume grace.
        if inner.admission_closed() || !self.store.permits_reconnect(client_name, now_unix()) {
            return Err("Connection declined".into());
        }
        let now = Instant::now();
        if inner
            .resume
            .as_ref()
            .and_then(|t| t.expires_at)
            .is_some_and(|d| d <= now)
        {
            let teardown = self.invalidate_resume_locked(&mut inner);
            drop(inner);
            self.finish_teardown(teardown);
            inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.admission_closed() {
                return Err("Connection declined".into());
            }
        }
        let Some(active) = inner.active.as_ref() else {
            return Ok(None);
        };
        let slot = inner
            .resume
            .as_ref()
            .filter(|t| {
                t.pin_generation == inner.pin_generation
                    && t.belongs_to(peer)
                    && same_peer(&active.peer, peer)
                    && active.summary.state == "reconnecting"
                    && active.summary.session_id == t.session_id
            })
            .and_then(|t| {
                let deadline = t.expires_at?;
                (now < deadline).then(|| ResumeSlot {
                    scope: active.scope,
                    auth_mode: t.auth_mode,
                    otp_verified: t.otp_verified,
                    marker: t.marker.clone(),
                    session_id: t.session_id.clone(),
                    deadline,
                })
            })
            .ok_or_else(|| "Host already connected".to_owned())?;
        Ok(Some(slot))
    }

    #[cfg(test)]
    fn reserve_attempt(&self, replace: Option<&ResumeSlot>) -> Result<String, String> {
        self.reserve_attempt_for(replace, "TailnetDesk")
    }

    #[cfg(test)]
    fn reserve_attempt_for(
        &self,
        replace: Option<&ResumeSlot>,
        client_name: &str,
    ) -> Result<String, String> {
        self.reserve_attempt_with_policy(replace, client_name, self.store.totp_status().ok())
    }

    fn reserve_attempt_with_policy(
        &self,
        replace: Option<&ResumeSlot>,
        client_name: &str,
        policy: Option<TotpStatus>,
    ) -> Result<String, String> {
        // Do not start a session on displays that are still being restored.
        let mut inner = loop {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !matches!(
                self.display_restore.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ) {
                break inner;
            }
            drop(inner);
            drop(self.begin_display_restore());
        };
        if inner.admission_closed() {
            return Err("Worker stopping".into());
        }
        // An operator may have ended the waiting session after Hello. A fresh
        // device sign-in must not bypass that decision by finding an empty slot.
        if !self.store.permits_reconnect(client_name, now_unix()) {
            return Err("Connection declined".into());
        }
        let mut teardown = Teardown::default();
        let mut owes_lock = false;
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
                inner.resume.take();
                if let Some((_, retired)) = self.retire_active_locked(&mut inner) {
                    teardown = retired;
                    // Locking now would lock the PC under the peer who is signing
                    // in again. The attempt owes the lock if it fails.
                    owes_lock = true;
                }
            }
        }
        let reserved = if inner.active.is_some() {
            Err("Host already connected".into())
        } else if let Some(other) = inner.attempt_in_flight.as_mut() {
            other.lock_if_abandoned |= owes_lock;
            Err("Host already connected".into())
        } else {
            let id = random_hex_128();
            inner.attempt_in_flight = Some(AuthAttempt {
                id: id.clone(),
                policy,
                lock_if_abandoned: owes_lock,
                inherited_displays: Vec::new(),
            });
            Ok(id)
        };
        drop(inner);
        self.finish_teardown(teardown);
        reserved
    }

    fn release_attempt(&self, id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.attempt_in_flight.as_ref().is_some_and(|a| a.id == id) {
            let lock = self.abandon_attempt_locked(&mut inner);
            drop(inner);
            if lock {
                self.lock_console();
            }
        }
    }

    fn check_auth_policy(
        &self,
        mode: AuthMode,
        original: Option<&TotpStatus>,
    ) -> Result<Option<TotpStatus>, String> {
        if !matches!(mode, AuthMode::UnattendedPin | AuthMode::TotpOnly) {
            return Ok(None);
        }
        // A policy write can land after verification but before ReloadPin.
        // Recheck under the same lock that publishes the active session.
        let (current, key_opens_console) = self
            .store
            .unattended_policy()
            .map_err(|_| "Connection declined".to_owned())?;
        if original != Some(&current) || (mode == AuthMode::TotpOnly && !key_opens_console) {
            return Err("Connection declined".into());
        }
        Ok(Some(current))
    }

    fn check_inbound_for_activation(
        &self,
        peer: &VerifiedPeer,
        tags: AdmissionTags,
        summary: &ServiceHostSession,
        mode: AuthMode,
        desktop: DesktopKind,
    ) -> Result<(), String> {
        if peer.is_expired(now_unix()) {
            return Err(PEER_EXPIRED.into());
        }
        if !tags.policy(&self.store, peer).is_some_and(|policy| {
            permits_mode(policy, mode)
                && (policy == EffectiveInboundPolicy::Normal || desktop == DesktopKind::Default)
        }) {
            return Err("Connection declined".into());
        }
        if !summary.view_only && !self.control_allowed(&peer.tailnet_name, &peer.peer_id) {
            return Err(CONTROL_WITHDRAWN.into());
        }
        Ok(())
    }

    #[cfg(test)]
    fn activate_new_session(
        &self,
        attempt_id: &str,
        scope: SettingsScope,
        pin_generation: u64,
        summary: ServiceHostSession,
        cancel: oneshot::Sender<HostStop>,
        temporary_vdd: TempVddList,
    ) -> Result<Arc<AtomicBool>, String> {
        let desktop = summary.active_desktop;
        self.activate_new_session_for_peer(
            attempt_id,
            scope,
            pin_generation,
            tests::sample_peer(),
            AdmissionTags::Verified,
            AuthMode::HostApprovalPopup,
            desktop,
            summary,
            cancel,
            temporary_vdd,
            Arc::new(codec::CodecControl::new(
                false,
                None,
                std::time::Instant::now(),
            )),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn activate_new_session_for_peer(
        &self,
        attempt_id: &str,
        scope: SettingsScope,
        pin_generation: u64,
        peer: VerifiedPeer,
        tags: AdmissionTags,
        auth_mode: AuthMode,
        desktop: DesktopKind,
        summary: ServiceHostSession,
        cancel: oneshot::Sender<HostStop>,
        temporary_vdd: TempVddList,
        codec: Arc<codec::CodecControl>,
    ) -> Result<Arc<AtomicBool>, String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.admission_closed()
            || inner.pin_generation != pin_generation
            || inner
                .attempt_in_flight
                .as_ref()
                .is_none_or(|a| a.id != attempt_id)
            || inner.active.is_some()
        {
            return Err("Session reservation lost".into());
        }
        let auth_policy = self.check_auth_policy(
            auth_mode,
            inner
                .attempt_in_flight
                .as_ref()
                .and_then(|a| a.policy.as_ref()),
        )?;
        // P0-2 & P2-2: Linearize policy + actual desktop check under `inner` lock with
        // `EnforcePeerPolicy`.
        self.check_inbound_for_activation(&peer, tags, &summary, auth_mode, desktop)?;
        if !inner.options.allow_hevc {
            codec.downgrade_session();
        }
        let attempt = inner
            .attempt_in_flight
            .take()
            .ok_or("Session reservation lost")?;
        let scope_held = Arc::new(AtomicBool::new(false));
        let (privacy, curtain, modes) = {
            let mut session = temporary_vdd.lock().unwrap_or_else(|p| p.into_inner());
            for id in attempt.inherited_displays {
                session.register(id);
            }
            for (id, ()) in self.leftovers.take_over_for_session(&mut session.removing) {
                session.register(id);
            }
            (
                session.display.privacy.clone(),
                session.display.curtain.clone(),
                session.display.pending.clone(),
            )
        };
        let allow_host_curtain = inner.options.allow_host_curtain;
        self.audit_session(&summary, "sessionAccepted");
        inner.approval_cooldown.record_allowed(&peer.peer_id);
        let superseded: Vec<_> = inner.pending.drain(..).map(|p| p.reply).collect();
        inner.active = Some(ActiveSlot {
            privacy,
            curtain: curtain.clone(),
            modes,
            devices: DeviceSession::default(),
            paused_at: hotkey::ticks(),
            pause: inner.next_pause(),
            scope,
            scope_held: scope_held.clone(),
            missing_since: None,
            peer,
            tag_history: TagHistory::default(),
            auth_mode,
            otp_verified: summary.otp_verified,
            auth_policy,
            summary,
            cancel: Some(cancel),
            input: None,
            temporary_vdd,
            codec,
        });
        curtain.set_allowed(allow_host_curtain);
        drop(inner);
        for reply in superseded {
            let _ = reply.send(ApprovalReply::Superseded);
        }
        Ok(scope_held)
    }

    /// `(view_only, view_only_cap)` of the ticket behind `slot`.
    fn resume_view(&self, slot: &ResumeSlot) -> (bool, bool) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resume
            .as_ref()
            .filter(|t| Arc::ptr_eq(&t.marker, &slot.marker))
            .map_or((false, false), |t| (t.view_only, t.view_only_cap))
    }

    /// Whether the session behind `slot` can go on with what this connection agreed on. An
    /// option of this host may have changed since.
    fn resume_fits(
        &self,
        slot: &ResumeSlot,
        base: &[String],
        extra: &[String],
        capabilities: &[Capability],
    ) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let ticket = inner.resume.as_ref();
        ticket
            .filter(|t| Arc::ptr_eq(&t.marker, &slot.marker))
            .is_some_and(|t| t.fits(base, extra, capabilities))
    }

    #[allow(clippy::too_many_arguments)]
    fn consume_resume_ticket(
        &self,
        slot: &ResumeSlot,
        peer: &VerifiedPeer,
        view_only: bool,
        base_extensions: &[String],
        extra_extensions: &[String],
        capabilities: &[Capability],
        observation: (DesktopKind, Option<SettingsScope>),
        token: Option<&str>,
        allow_pre_login: bool,
    ) -> Result<(bool, TempVddList, DeviceSession, CodecSessionState), String> {
        // Resolve a transient WTS failure before consuming the single-use proof. On the lock
        // screen it looks just as if nobody had signed in since the PC started.
        let (desktop, console) = observation;
        let needs_console = match slot.scope {
            SettingsScope::Console(_) => true,
            SettingsScope::Admin => desktop == DesktopKind::Winlogon && !allow_pre_login,
            SettingsScope::LocalUser | SettingsScope::Unbound => false,
        };
        if desktop == DesktopKind::Unknown || (needs_console && console.is_none()) {
            return Err("Console temporarily unavailable".into());
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // Shutdown can win after HelloAck, including between device-list retries.
        // No proof was checked on this attempt: do not consume it or report a rejection.
        if inner.stopping {
            return Err("Worker stopping".into());
        }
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
        // Even a one-use ticket needs this socket's verified membership.
        let policy_ok = self.admit_peer(peer).is_some_and(|policy| {
            permits_mode(policy, ticket.auth_mode)
                && (policy == EffectiveInboundPolicy::Normal || desktop == DesktopKind::Default)
        });
        let ok = !inner.admission_closed()
            && policy_ok
            && (view_only
                || matches!(
                    self.store.peer_view_only(&peer.tailnet_name, &peer.peer_id),
                    Ok(false)
                ))
            && constant_time_eq(&ticket.digest[..], &supplied[..])
            && ticket.expires_at.is_some_and(|d| Instant::now() < d)
            && ticket.pin_generation == inner.pin_generation
            && ticket.belongs_to(peer)
            && ticket.session_id == slot.session_id
            && (!ticket.view_only || view_only)
            && (!ticket.devices.view_only() || view_only)
            && permits_desktop(slot.scope, desktop, || console, allow_uac, allow_pre_login)
            && ticket.fits(base_extensions, extra_extensions, capabilities)
            && is_desktop_controllable(desktop, allow_uac)
            && inner.active.as_ref().is_some_and(|a| {
                a.scope == slot.scope
                    && same_peer(&a.peer, peer)
                    && a.summary.state == "reconnecting"
                    && a.summary.session_id == slot.session_id
            })
            && ticket
                .devices
                .resume_permission_for(peer, now_unix())
                .ok_or(DEVICES_BUSY)?;
        // Under the same lock, consume both successful and rejected attempts.
        let ticket = inner.resume.take().ok_or("Resume attempt superseded")?;
        let mut codec_state = *ticket.codec_state.lock().unwrap_or_else(|p| p.into_inner());
        if !inner.options.allow_hevc {
            codec_state.hevc_locked_out = true;
        }
        Ok((ok, ticket.temporary_vdd, ticket.devices, codec_state))
    }

    #[cfg(test)]
    fn activate_resumed_session(
        &self,
        scope: SettingsScope,
        summary: ServiceHostSession,
        cancel: oneshot::Sender<HostStop>,
        temporary_vdd: TempVddList,
        expected_pin_gen: u64,
    ) -> Result<Arc<AtomicBool>, String> {
        let desktop = summary.active_desktop;
        self.activate_resumed_session_for_peer(
            scope,
            tests::sample_peer(),
            AdmissionTags::Verified,
            AuthMode::HostApprovalPopup,
            desktop,
            summary,
            cancel,
            temporary_vdd,
            Arc::new(codec::CodecControl::new(
                false,
                None,
                std::time::Instant::now(),
            )),
            expected_pin_gen,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn activate_resumed_session_for_peer(
        &self,
        scope: SettingsScope,
        peer: VerifiedPeer,
        tags: AdmissionTags,
        auth_mode: AuthMode,
        desktop: DesktopKind,
        summary: ServiceHostSession,
        cancel: oneshot::Sender<HostStop>,
        temporary_vdd: TempVddList,
        codec: Arc<codec::CodecControl>,
        expected_pin_gen: u64,
    ) -> Result<Arc<AtomicBool>, String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // A pause goes on while the viewer is away, so its time does not begin anew.
        let paused_at = inner
            .active
            .as_ref()
            .filter(|a| {
                a.summary.state == "reconnecting"
                    && a.summary.session_id == summary.session_id
                    && same_peer(&a.peer, &peer)
            })
            .map(|a| a.paused_at);
        let Some(paused_at) = paused_at.filter(|_| {
            !inner.admission_closed()
                && inner.pin_generation == expected_pin_gen
                && inner.resume.is_none()
        }) else {
            return Err("Resume cancelled".into());
        };
        let auth_policy = self.check_auth_policy(
            auth_mode,
            inner.active.as_ref().and_then(|a| a.auth_policy.as_ref()),
        )?;
        self.check_inbound_for_activation(&peer, tags, &summary, auth_mode, desktop)?;
        if !inner.options.allow_hevc {
            codec.downgrade_session();
        }
        let scope_held = Arc::new(AtomicBool::new(false));
        let (privacy, curtain, modes) = {
            let session = temporary_vdd.lock().unwrap_or_else(|p| p.into_inner());
            (
                session.display.privacy.clone(),
                session.display.curtain.clone(),
                session.display.pending.clone(),
            )
        };
        let allow_host_curtain = inner.options.allow_host_curtain;
        inner.approval_cooldown.record_allowed(&peer.peer_id);
        let superseded: Vec<_> = inner.pending.drain(..).map(|p| p.reply).collect();
        inner.active = Some(ActiveSlot {
            privacy,
            curtain: curtain.clone(),
            modes,
            devices: DeviceSession::default(),
            paused_at,
            pause: inner.next_pause(),
            scope,
            scope_held: scope_held.clone(),
            missing_since: None,
            peer,
            tag_history: TagHistory::default(),
            auth_mode,
            otp_verified: summary.otp_verified,
            auth_policy,
            summary,
            cancel: Some(cancel),
            input: None,
            temporary_vdd,
            codec,
        });
        curtain.set_allowed(allow_host_curtain);
        drop(inner);
        for reply in superseded {
            let _ = reply.send(ApprovalReply::Superseded);
        }
        Ok(scope_held)
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn issue_resume_ticket(
        &self,
        session_id: &str,
        peer: &VerifiedPeer,
        pin_generation: u64,
        view_only: bool,
        base_extensions: Vec<String>,
        extra_extensions: Vec<String>,
        codec_state: codec::SharedCodecState,
        capabilities: &[Capability],
        temporary_vdd: TempVddList,
        devices: DeviceSession,
    ) -> Result<Zeroizing<String>, String> {
        self.issue_resume_ticket_with_auth(
            session_id,
            peer,
            pin_generation,
            AuthMode::HostApprovalPopup,
            view_only,
            false,
            base_extensions,
            extra_extensions,
            codec_state,
            capabilities,
            temporary_vdd,
            devices,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn issue_resume_ticket_with_auth(
        &self,
        session_id: &str,
        peer: &VerifiedPeer,
        pin_generation: u64,
        auth_mode: AuthMode,
        view_only: bool,
        view_only_cap: bool,
        base_extensions: Vec<String>,
        extra_extensions: Vec<String>,
        codec_state: codec::SharedCodecState,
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
        if inner.admission_closed()
            || inner.pin_generation != pin_generation
            || !inner.active.as_ref().is_some_and(|a| {
                a.summary.session_id == session_id
                    && a.summary.state == "connected"
                    && same_peer(&a.peer, peer)
            })
        {
            return Err("Session cancelled".into());
        }
        let otp_verified = inner.active.as_ref().is_some_and(|a| a.otp_verified);
        inner.resume = Some(ResumeTicket {
            digest,
            devices,
            marker: Arc::new(()),
            peer_id: peer.peer_id.clone(),
            tailnet_name: peer.tailnet_name.clone(),
            peer_ip: peer.tailscale_ip,
            pin_generation,
            session_id: session_id.to_owned(),
            auth_mode,
            otp_verified,
            view_only,
            view_only_cap,
            base_extensions,
            extra_extensions,
            codec_state,
            capabilities: non_view_capabilities(capabilities),
            expires_at: None,
            temporary_vdd,
        });
        Ok(token)
    }

    async fn enter_resume_grace(&self, session_id: &str) -> Option<ResumeSlot> {
        self.files.end_session(session_id);
        {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let valid_ticket = inner
                .resume
                .as_ref()
                .is_some_and(|t| t.session_id == session_id && t.expires_at.is_none());
            if !valid_ticket || inner.admission_closed() {
                return None;
            }
            let active = inner.active.as_ref()?;
            if active.summary.session_id != session_id || active.summary.state != "connected" {
                return None;
            }
        }
        let live_desktop = query_resume_desktop_with(
            || async {
                tokio::task::spawn_blocking(query_active_input_desktop)
                    .await
                    .ok()
                    .and_then(Result::ok)
            },
            tokio::time::sleep,
        )
        .await?;
        self.enter_resume_grace_with_desktop(session_id, live_desktop, Instant::now())
    }

    fn enter_resume_grace_with_desktop(
        &self,
        session_id: &str,
        live_desktop: DesktopKind,
        now: Instant,
    ) -> Option<ResumeSlot> {
        let tags = self.store.peer_tag_policy().ok()?;
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let valid_ticket = inner
            .resume
            .as_ref()
            .is_some_and(|t| t.session_id == session_id && t.expires_at.is_none());
        if !valid_ticket || inner.admission_closed() {
            return None;
        }
        let policy_uac = Self::allows_uac_locked(&self.store, &inner);
        let active = inner.active.as_mut()?;
        if !permits_tags(&tags, &active.peer) {
            return None;
        }
        let allow_uac = Self::session_allows_uac_with_policy(
            &self.store,
            &active.peer.tailnet_name,
            &active.peer.peer_id,
            Some(active.auth_mode),
            active.otp_verified,
            active.summary.view_only,
            policy_uac,
        );
        // Only reject for `scope_held` when the console missing-grace actually expired;
        // a single transient pre-grace `Missing` watchdog tick must not destroy the
        // resume ticket (`consume_resume_ticket` re-verifies scope and desktop on reconnect).
        let scope_expired = active.scope_held.load(Ordering::Acquire)
            && active
                .missing_since
                .is_some_and(|since| now.duration_since(since) >= CONSOLE_GRACE);
        let summary_ok = is_desktop_controllable(active.summary.active_desktop, allow_uac)
            || active.summary.active_desktop == DesktopKind::Unknown;
        if !is_desktop_controllable(live_desktop, allow_uac)
            || active.summary.session_id != session_id
            || scope_expired
            || active.summary.state != "connected"
            || !summary_ok
        {
            return None;
        }
        let scope = active.scope;
        active.cancel.take();
        active.summary.state = "reconnecting".into();
        let deadline = now + RESUME_GRACE;
        let ticket = inner.resume.as_mut()?;
        ticket.expires_at = Some(deadline);
        Some(ResumeSlot {
            scope,
            auth_mode: ticket.auth_mode,
            otp_verified: ticket.otp_verified,
            marker: ticket.marker.clone(),
            session_id: ticket.session_id.clone(),
            deadline,
        })
    }

    fn expire_resume_slot(&self, slot: &ResumeSlot) {
        let teardown = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let matches = inner.resume.as_ref().is_some_and(|t| {
                Arc::ptr_eq(&t.marker, &slot.marker)
                    && t.expires_at.is_some_and(|d| Instant::now() >= d)
            });
            if !matches {
                return;
            }
            let ticket = inner.resume.take();
            let mut teardown = Teardown::default();
            if inner.active.as_ref().is_some_and(|a| {
                a.summary.session_id == slot.session_id && a.summary.state == "reconnecting"
            }) {
                if let Some((_, retired)) = self.take_active_locked(&mut inner) {
                    teardown = retired;
                }
            } else if let Some(ticket) = ticket {
                teardown.displays =
                    Some(self.retire_displays(ticket.temporary_vdd, inner.stopping));
            }
            teardown
        };
        self.finish_teardown(teardown);
    }

    fn finish_session(&self, session_id: &str) {
        self.files.end_session(session_id);
        let retired = {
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
                self.take_active_locked(&mut inner)
            } else {
                None
            }
        };
        if let Some((_, teardown)) = retired {
            self.finish_teardown(teardown);
        }
    }

    pub(crate) fn handle_command(&self, cmd: WorkerCommand) -> (WorkerReply, bool) {
        match cmd {
            WorkerCommand::GetSnapshot => (self.snapshot(), false),
            WorkerCommand::PrepareDisarm => {
                let lock = {
                    let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    inner.disarm_pending = true;
                    inner.pending.clear();
                    self.abandon_attempt_locked(&mut inner)
                };
                if lock {
                    self.lock_console();
                }
                (self.snapshot(), false)
            }
            WorkerCommand::RespondApproval {
                request_id,
                allow,
                remember,
                expires,
            } => {
                let done = self.respond_approval_until(&request_id, allow, remember, expires);
                let Some(ok) = done else {
                    // The request is still open, so the user can answer once more.
                    let message = "approval came too late".into();
                    return (WorkerReply::Error { message }, false);
                };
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
            WorkerCommand::SetPrivacyPaused {
                paused,
                session_id,
                pause,
                expires,
            } => {
                let ok = self.set_privacy_of(
                    session_id.as_deref(),
                    pause,
                    Some(paused),
                    None,
                    expires,
                    hotkey::ticks,
                );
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
            WorkerCommand::Disconnect { session_id } => {
                let ok = self.disconnect_if(|active| {
                    active.is_some_and(|a| a.summary.session_id == session_id)
                });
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
                self.wake_listener();
                (
                    WorkerReply::Ack {
                        ok,
                        detail: if ok { "reloaded" } else { "PIN reload failed" }.into(),
                    },
                    false,
                )
            }
            WorkerCommand::RevokeDeviceLease { id } => {
                self.disconnect_if(|active| active.is_some_and(|a| a.devices.bound_to(&id)));
                (
                    WorkerReply::Ack {
                        ok: true,
                        detail: "device revocation enforced".into(),
                    },
                    false,
                )
            }
            WorkerCommand::RevokeAllDeviceLeases => {
                self.disconnect_if(|active| active.is_some_and(|a| a.devices.is_remembered()));
                (
                    WorkerReply::Ack {
                        ok: true,
                        detail: "device revocation enforced".into(),
                    },
                    false,
                )
            }
            WorkerCommand::EnforcePeerPolicy {
                network,
                peer_id,
                policy,
            } => {
                self.enforce_peer_policy(&network, &peer_id, policy);
                (
                    WorkerReply::Ack {
                        ok: true,
                        detail: "peer policy enforced".into(),
                    },
                    false,
                )
            }
            WorkerCommand::EnforcePeerViewOnly { network, peer_id } => {
                self.enforce_inbound(ApprovalReply::ControlWithdrawn, |peer, view_only| {
                    if !view_only && peer.tailnet_name == network && peer.peer_id == peer_id {
                        EffectiveInboundPolicy::Blocked
                    } else {
                        EffectiveInboundPolicy::Normal
                    }
                });
                (
                    WorkerReply::Ack {
                        ok: true,
                        detail: "view-only policy enforced".into(),
                    },
                    false,
                )
            }
            WorkerCommand::EnforceDefaultPolicy | WorkerCommand::EnforcePeerTagPolicy => {
                self.enforce_default_policy();
                (
                    WorkerReply::Ack {
                        ok: true,
                        detail: "inbound policy enforced".into(),
                    },
                    false,
                )
            }
            WorkerCommand::UpdateOptions {
                options,
                retry_hevc,
            } => {
                let allow_hevc = options.allow_hevc;
                if retry_hevc && allow_hevc && self.breaker.is_persistent() {
                    // A rejected marker directory must stay GPU-disabled.
                    codec::reset_host_hevc_probe();
                    self.breaker.reset();
                }
                self.set_options(options);
                if allow_hevc && self.store.is_system_store() {
                    self.maybe_prewarm_hevc_probe();
                }
                self.enforce_active_scope(ScopeCheck::Ready, true);
                self.wake_listener();
                (
                    WorkerReply::Ack {
                        ok: true,
                        detail: "options updated".into(),
                    },
                    false,
                )
            }
            WorkerCommand::WakeListener => {
                self.config_watch
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .invalidate();
                self.wake_listener();
                (
                    WorkerReply::Ack {
                        ok: true,
                        detail: "listener woken".into(),
                    },
                    false,
                )
            }
            WorkerCommand::Shutdown { cause } => {
                // The manager can close the job while GPU/CLI tasks are still draining.
                // Resolve the marker before acknowledging the stop on the private pipe.
                self.shutdown(cause);
                // The console watchdog and the manager share the same deadline.
                let detail = if self.display_adds.start_exit().is_some() {
                    SHUTDOWN_PENDING_VDD
                } else {
                    "shutting down"
                };
                (
                    WorkerReply::Ack {
                        ok: true,
                        detail: detail.into(),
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
    reply: oneshot::Receiver<ApprovalReply>,
    deadline: Instant,
) -> Result<ApprovalReply, String> {
    let mut byte = [0u8; 1];
    tokio::select! {
        biased;
        _ = reader.read(&mut byte) => Err(CONNECTION_CLOSED.into()),
        // The sender checked the deadline under the admission lock.
        res = reply => Ok(res.unwrap_or_default()),
        _ = tokio::time::sleep_until(deadline) => Ok(ApprovalReply::TimedOut),
    }
}

#[derive(Default)]
struct UnattendedOffer {
    pin: bool,
    totp_required_with_pin: bool,
    totp_only: bool,
    one_time_code_active: bool,
}

impl UnattendedOffer {
    fn load(store: &HostStore, allowed: bool, negotiated: bool, now: u64) -> Self {
        if !allowed {
            return Self::default();
        }
        let Ok((status, key_opens_console)) = store.unattended_policy() else {
            return Self::default();
        };
        let totp_required_with_pin =
            negotiated && status.configured && status.mode == UnattendedAuthMode::PinAndTotp;
        Self {
            pin: status.mode == UnattendedAuthMode::PinOnly || totp_required_with_pin,
            totp_required_with_pin,
            totp_only: negotiated
                && key_opens_console
                && status.mode == UnattendedAuthMode::TotpOnly,
            one_time_code_active: negotiated
                && store
                    .list_active_codes(now)
                    .is_ok_and(|codes| !codes.is_empty()),
        }
    }

    fn apply(&self, modes: &mut Vec<AuthMode>) {
        if !self.pin {
            modes.retain(|m| *m != AuthMode::UnattendedPin);
        }
        if self.totp_only {
            modes.push(AuthMode::TotpOnly);
        }
        if self.one_time_code_active {
            modes.push(AuthMode::OneTimeCode);
        }
    }
}

struct AuthProof {
    token: Option<Zeroizing<String>>,
    otp: Option<Zeroizing<String>>,
    otp_negotiated: bool,
    advertised: bool,
}

impl AuthProof {
    async fn read(
        reader: &mut (impl AsyncRead + Unpin),
        state: &WorkerState,
        peer: &VerifiedPeer,
        modes: &[AuthMode],
        otp_negotiated: bool,
    ) -> Result<(AuthMode, Self), String> {
        let packet =
            session::read_packet(reader, tailnet_desk_protocol::MAX_PRE_AUTH_PAYLOAD_BYTES).await?;
        let Ok((
            WireMessage::AuthRequest {
                mode,
                pin_or_token,
                otp_code,
                ..
            },
            _,
        )) = tailnet_desk_protocol::decode_pre_auth_wire_message(&packet)
        else {
            // Count a complete but malformed proof, not a transport timeout or EOF.
            state.malformed_auth(peer);
            return Err("Invalid authentication message".into());
        };
        Ok((
            mode,
            Self {
                token: pin_or_token.map(Zeroizing::new),
                otp: otp_code.map(Zeroizing::new),
                otp_negotiated,
                advertised: modes.contains(&mode),
            },
        ))
    }

    fn token(&self) -> Option<&str> {
        self.token.as_deref().map(String::as_str)
    }

    fn otp(&self) -> Option<&str> {
        self.otp.as_deref().map(String::as_str)
    }
}

/// The stored PIN or codes could not be read or written. Nobody failed to sign in then.
const SIGN_IN_DATA_UNAVAILABLE: &str = "Sign-in data unavailable";
const PEER_EXPIRED: &str = "Peer verification expired";
const CONTROL_WITHDRAWN: &str = "Control access withdrawn";
const CHANGED_MEANWHILE: &str = "Screen or account changed during the sign-in";

/// What the check of a PIN found out.
#[derive(Debug, PartialEq, Eq)]
enum PinCheck {
    Right,
    Wrong,
    /// The screen, the account or the settings are not those that the check began with, so
    /// it says nothing about the PIN. Nobody gets in, and nobody failed to sign in.
    Changed,
}

/// What becomes of a sign-in once its proof was checked.
#[derive(Debug, PartialEq, Eq)]
enum SignIn {
    Accepted,
    /// The proof was right, but the screen or the settings changed in the meantime.
    ScreenUnavailable,
    /// The proof was right, but it is no longer certain who sent it.
    PeerExpired,
    /// The credential was not necessarily wrong or expired.
    PolicyDenied,
    /// The event for the owner of this PC.
    Refused(&'static str),
}

fn settle_sign_in(status: AuthStatus, policy_ok: bool, screen_ok: bool, expired: bool) -> SignIn {
    match status {
        _ if !policy_ok => SignIn::PolicyDenied,
        AuthStatus::RateLimited => SignIn::Refused("rateLimited"),
        AuthStatus::Accepted if expired => SignIn::PeerExpired,
        AuthStatus::Accepted if !screen_ok => SignIn::ScreenUnavailable,
        AuthStatus::Accepted => SignIn::Accepted,
        _ => SignIn::Refused("authFailed"),
    }
}

struct AuthVerdict {
    status: AuthStatus,
    generation: u64,
    retry_after: Option<u32>,
    view_only: bool,
    // Only the credential can impose this limit, never the viewer's choice.
    view_only_cap: bool,
    otp_verified: bool,
    /// Whose OTP or one-time code was accepted.
    owner: Option<SettingsScope>,
    /// A view-only code that was not used up, because this screen needs control.
    code_kept: bool,
    /// Nobody answered the approval prompt.
    timed_out: bool,
}

impl AuthVerdict {
    fn new(status: AuthStatus, generation: u64, view_only: bool) -> Self {
        Self {
            status,
            generation,
            retry_after: None,
            view_only,
            view_only_cap: false,
            otp_verified: false,
            owner: None,
            code_kept: false,
            timed_out: false,
        }
    }
}

impl WorkerState {
    /// Whether this sign-in could not use the secure screen however valid it is.
    /// Known before the credential is checked, so nothing is used up for nothing.
    fn secure_screen_refuses(
        &self,
        peer: &VerifiedPeer,
        desktop: DesktopKind,
        mode: AuthMode,
        // An OTP was verified, or comes with this sign-in and may turn out to be right.
        otp: bool,
        view_only: bool,
    ) -> bool {
        desktop == DesktopKind::Winlogon
            && !self.session_allows_uac(
                &peer.tailnet_name,
                &peer.peer_id,
                Some(mode),
                otp,
                view_only,
            )
    }

    fn verify_current_pin(
        &self,
        candidate: &str,
        version: u64,
        permits: impl Fn(SettingsScope) -> bool,
    ) -> Result<PinCheck, ServiceError> {
        let Some((scope, credential)) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .credential
            .clone()
        else {
            return Ok(PinCheck::Wrong);
        };
        if !permits(scope) {
            return Ok(PinCheck::Changed);
        }
        let right = candidate.len() <= 64 && credential.verify(candidate);
        // Before the result is looked at, so that the answer does not give it away.
        if !permits(scope) {
            return Ok(PinCheck::Changed);
        }
        if !right {
            return Ok(PinCheck::Wrong);
        }
        // Re-read the protected credential after the slow KDF, even if the
        // worker has not received a revocation or account change yet.
        if !self
            .store
            .scoped_pin()?
            .is_some_and(|(owner, pin)| owner == scope && pin == *credential)
        {
            return Ok(PinCheck::Wrong);
        }
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let current = inner.pin_generation == version
            && inner
                .credential
                .as_ref()
                .is_some_and(|(_, current)| Arc::ptr_eq(current, &credential));
        drop(inner);
        Ok(if current && permits(scope) {
            PinCheck::Right
        } else {
            PinCheck::Changed
        })
    }

    // Only the complete proof may clear failures. In particular, a correct PIN
    // followed by a missing or wrong OTP must not reset the peer's counter.
    #[allow(clippy::too_many_arguments)]
    fn verify_unattended(
        &self,
        peer: &VerifiedPeer,
        mode: AuthMode,
        proof: &AuthProof,
        view_only: bool,
        now: u64,
        desktop: DesktopKind,
        permits: impl Fn(SettingsScope) -> bool,
        locked: impl Fn() -> bool,
    ) -> Result<AuthVerdict, String> {
        if peer.is_expired(now) {
            return Err(PEER_EXPIRED.into());
        }
        let needs_control = desktop == DesktopKind::Winlogon;
        let mut limiter = self
            .limiter
            .lock()
            .map_err(|_| "Limiter unavailable".to_owned())?;
        let generation = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pin_generation;
        let mut result = AuthVerdict::new(AuthStatus::Rejected, generation, view_only);
        let mut unreadable = None;
        // Codes and OTPs work once. `desktop` is a moment old, so look again right before one
        // is used up. The answer must not tell whether the PIN was right.
        let uses_up = mode != AuthMode::UnattendedPin || proof.otp().is_some();
        let locked = || uses_up && !needs_control && locked();
        let mut changed_meanwhile = false;
        let delay = if let Err(delay) = limiter.check_allowed(&peer.peer_id, now) {
            Some(delay)
        } else if mode != AuthMode::UnattendedPin && locked() {
            return Err(CHANGED_MEANWHILE.into());
        } else {
            let accepted = proof.advertised
                && !peer.peer_id.is_empty()
                && match self.store.verify_unattended_credentials(
                    mode,
                    proof.otp_negotiated,
                    proof.token(),
                    proof.otp(),
                    now,
                    needs_control,
                    |pin| {
                        let check = self
                            .verify_current_pin(pin, generation, permits)
                            .unwrap_or_else(|error| {
                                unreadable = Some(error);
                                PinCheck::Wrong
                            });
                        changed_meanwhile = check == PinCheck::Changed || locked();
                        check == PinCheck::Right && !changed_meanwhile
                    },
                ) {
                    _ if changed_meanwhile => return Err(CHANGED_MEANWHILE.into()),
                    Ok(Some(access)) => {
                        result.code_kept =
                            needs_control && mode == AuthMode::OneTimeCode && access.view_only;
                        result.view_only |= access.view_only;
                        result.view_only_cap = access.view_only;
                        result.otp_verified = access.otp_verified;
                        result.owner = access.owner;
                        true
                    }
                    Ok(None) if unreadable.is_none() => false,
                    failed => {
                        let error = failed.err().or(unreadable);
                        tracing::warn!(?error, "cannot check a sign-in");
                        return Err(SIGN_IN_DATA_UNAVAILABLE.into());
                    }
                };
            if accepted {
                // A code that was not used up could clear the failures again and again.
                if !result.code_kept {
                    limiter.record_success(&peer.peer_id);
                }
                result.status = AuthStatus::Accepted;
                None
            } else {
                limiter.record_failure(&peer.peer_id, now)
            }
        };
        if let Some(delay) = delay {
            result.status = AuthStatus::RateLimited;
            result.retry_after = Some(u32::try_from(delay).unwrap_or(u32::MAX));
        }
        Ok(result)
    }
}

fn desktop_unavailable() -> WireMessage {
    WireMessage::Error {
        code: ErrorCode::DesktopAccessDenied,
        message: "Interactive desktop unavailable".into(),
    }
}

fn already_connected() -> WireMessage {
    WireMessage::Error {
        code: ErrorCode::PeerRejected,
        message: "Host already connected".into(),
    }
}

/// Why this host turns a viewer away without a decision about its sign-in. Released viewers go by
/// the code; the fixed message names the reason. Never sends error details.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    HostDisabled,
    CaptureUnavailable,
    NoAuthMode,
    SignInData,
}

impl Refusal {
    fn answer(self) -> WireMessage {
        let (code, message) = match self {
            Self::HostDisabled => (ErrorCode::PeerRejected, "Host disabled"),
            Self::CaptureUnavailable => {
                (ErrorCode::DesktopAccessDenied, "Screen capture unavailable")
            }
            Self::NoAuthMode => (ErrorCode::PeerRejected, "No authentication mode available"),
            Self::SignInData => (ErrorCode::Internal, SIGN_IN_DATA_UNAVAILABLE),
        };
        WireMessage::Error {
            code,
            message: message.into(),
        }
    }
}

/// Tells the viewer why, then fails with `error` for the log.
async fn refuse<T>(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    refusal: Refusal,
    error: String,
) -> Result<T, String> {
    let _ = write_wire_message(stream, refusal.answer()).await;
    Err(error)
}

/// A viewer that is recovering its session tries again after a plain disconnect, but
/// gives up after an answer. The screen may well be ready the next time.
async fn refuse_capture<T>(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    resuming: bool,
    client_name: &str,
    error: String,
) -> Result<T, String> {
    if resuming || store::reconnects_by_itself(client_name) {
        return Err(error);
    }
    refuse(stream, Refusal::CaptureUnavailable, error).await
}

async fn authorize_peer(
    state: &Arc<WorkerState>,
    peer: &VerifiedPeer,
    auth: &mut DeviceAuth,
    proof: AuthProof,
    desktop: DesktopKind,
    stream: &mut (impl AsyncRead + Unpin),
) -> Result<AuthVerdict, String> {
    let pin_gen = state
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pin_generation;
    let mode = auth.mode;
    // Do not spend a one-use credential after the host has withdrawn access.
    if peer.is_expired(now_unix()) {
        return Err(PEER_EXPIRED.into());
    }
    if mode != AuthMode::HostApprovalPopup
        && state.admit_peer(peer) != Some(EffectiveInboundPolicy::Normal)
    {
        return Err("Connection declined".into());
    }
    if mode == AuthMode::RememberedDevice {
        let status = if proof.advertised {
            auth.verify(proof.token(), now_unix())
        } else {
            AuthStatus::Rejected
        };
        return Ok(AuthVerdict::new(status, pin_gen, auth.view_only));
    }
    if mode == AuthMode::HostApprovalPopup {
        if !proof.advertised {
            return Ok(AuthVerdict::new(
                AuthStatus::Rejected,
                pin_gen,
                auth.view_only,
            ));
        }
        let (wait, reply) =
            match state.create_approval_checked(peer, auth.can_remember(), auth.view_only, true) {
                Ok(created) => created,
                Err(ApprovalError::RateLimited(retry_after)) => {
                    let mut verdict =
                        AuthVerdict::new(AuthStatus::RateLimited, pin_gen, auth.view_only);
                    verdict.retry_after = Some(u32::try_from(retry_after).unwrap_or(u32::MAX));
                    return Ok(verdict);
                }
                Err(ApprovalError::Rejected(msg)) => return Err(msg),
            };
        let decision = approval_reply(stream, reply, wait.deadline).await;
        let reply = match decision {
            Err(err) => {
                state.settle_unfinished_approval(&wait.request_id, err == CONNECTION_CLOSED);
                return Err(err);
            }
            Ok(ApprovalReply::TimedOut) => {
                state.settle_unfinished_approval(&wait.request_id, true);
                let mut verdict = AuthVerdict::new(AuthStatus::Rejected, pin_gen, auth.view_only);
                verdict.timed_out = true;
                return Ok(verdict);
            }
            Ok(ApprovalReply::Superseded) => return Err("Host already connected".into()),
            Ok(ApprovalReply::ControlWithdrawn) => return Err(CONTROL_WITHDRAWN.into()),
            Ok(ApprovalReply::Decided(decision)) => decision,
        };
        let status = auth.approve(reply);
        return Ok(AuthVerdict::new(status, pin_gen, auth.view_only));
    }
    let permit = state
        .pin_gate
        .clone()
        .try_acquire_owned()
        .map_err(|_| "Verification busy".to_owned())?;
    let worker = state.clone();
    let verified = peer.clone();
    let view_only = auth.view_only;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        worker.verify_unattended(
            &verified,
            mode,
            &proof,
            view_only,
            now_unix(),
            desktop,
            |scope| worker.permits_now_for(scope, view_only),
            || crate::console_desktop() == DesktopKind::Winlogon,
        )
    })
    .await
    .map_err(|_| "Verification task stopped".to_owned())?
}

fn refused_reply(
    status: AuthStatus,
    retry_after_secs: Option<u32>,
    timed_out: bool,
) -> WireMessage {
    WireMessage::AuthResponse {
        status: if status == AuthStatus::RateLimited {
            AuthStatus::RateLimited
        } else {
            AuthStatus::Rejected
        },
        session_id: None,
        retry_after_secs,
        reason: timed_out.then(|| APPROVAL_TIMED_OUT.into()),
        resume_token: None,
        remember_until_unix: None,
    }
}

fn accepted_reply(
    shared: &SessionShared,
    resume_token: Option<String>,
    remember_until_unix: Option<u64>,
) -> WireMessage {
    // Match the in-app HostView tokens for both initial and resumed sessions.
    let reason = match (shared.is_view_only(), shared.view_only_capped()) {
        (_, true) => "viewOnlyCap",
        (true, false) => "viewOnly",
        (false, false) => "control",
    };
    WireMessage::AuthResponse {
        status: AuthStatus::Accepted,
        session_id: Some(shared.session_id.clone()),
        retry_after_secs: None,
        reason: Some(reason.into()),
        resume_token,
        remember_until_unix,
    }
}

const INITIAL_CAPTURE_BACKOFF_MS: [u64; 4] = [100, 200, 300, 400];

/// Enumerates monitors during session startup with bounded boot-time retries.
/// Empty outputs or transient Winlogon/display-switch states resolve to `Ok(Vec::new())`
/// so `EXT_VIRTUAL_DISPLAY` sessions can complete handshake and enter headless recovery.
/// Permanent backend failures still fail closed once retries are exhausted.
fn enumerate_initial_monitors_with(
    mut list: impl FnMut() -> Result<Vec<MonitorInfo>, CaptureError>,
    mut sleep_fn: impl FnMut(Duration),
) -> Result<Vec<MonitorInfo>, String> {
    let mut last_backend_error: Option<String> = None;
    for attempt in 0..=INITIAL_CAPTURE_BACKOFF_MS.len() {
        match list() {
            Ok(monitors) if !monitors.is_empty() => return Ok(monitors),
            Ok(_)
            | Err(
                CaptureError::DisplayModeChanged
                | CaptureError::DesktopSwitchAccessLost
                | CaptureError::NoActiveOutputs,
            ) => {
                last_backend_error = None;
            }
            Err(e) => {
                last_backend_error = Some(e.to_string());
            }
        }
        if let Some(&delay_ms) = INITIAL_CAPTURE_BACKOFF_MS.get(attempt) {
            sleep_fn(Duration::from_millis(delay_ms));
        }
    }
    if let Some(err) = last_backend_error {
        Err(err)
    } else {
        Ok(Vec::new())
    }
}

fn initial_capture(
    allow_uac: bool,
) -> Result<(MultiMonitorCaptureManager, Vec<MonitorInfo>), String> {
    let mut source = MultiMonitorCaptureManager::new().map_err(|e| e.to_string())?;
    source.set_allow_secure_desktop(allow_uac);
    let monitors = enumerate_initial_monitors_with(|| source.list_monitors(), thread::sleep)?;
    Ok((source, monitors))
}

/// Retries `query_active_input_desktop()` up to 6×100ms (matching `handshake_desktop`)
/// on transient errors or `DesktopKind::Unknown`, returning immediately on any
/// resolved desktop (`Default`, `Winlogon`, or `ScreenSaver`).
async fn query_resume_desktop_with<Q, QFut, S, SFut>(
    mut query: Q,
    mut sleep_fn: S,
) -> Option<DesktopKind>
where
    Q: FnMut() -> QFut,
    QFut: std::future::Future<Output = Option<DesktopKind>>,
    S: FnMut(Duration) -> SFut,
    SFut: std::future::Future<Output = ()>,
{
    let mut retries = 6usize;
    loop {
        match query().await {
            Some(desktop) if desktop != DesktopKind::Unknown => {
                return Some(desktop);
            }
            _ => {
                if retries == 0 {
                    return None;
                }
                retries -= 1;
                sleep_fn(Duration::from_millis(100)).await;
            }
        }
    }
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

/// Runs `redeem` again while another process uses the device list. The viewer
/// sends its proof only once, so a busy list must not end the recovery.
/// Each try looks at the desktop anew, and `redeem` has to check all the rest.
async fn retry_busy_devices<T, F>(
    mut observe: impl FnMut() -> F,
    mut redeem: impl FnMut((DesktopKind, Option<SettingsScope>)) -> Result<T, String>,
) -> Result<T, String>
where
    F: std::future::Future<Output = Result<(DesktopKind, Option<SettingsScope>), String>>,
{
    for _ in 1..DEVICE_CHECK_TRIES {
        match redeem(observe().await?) {
            Err(err) if err == DEVICES_BUSY => {}
            result => return result,
        }
        tokio::time::sleep(DEVICE_CHECK_RETRY).await;
    }
    redeem(observe().await?)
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

async fn handle_incoming<S: AsyncRead + tokio::io::AsyncWrite + Unpin>(
    state: Arc<WorkerState>,
    scope: HostScope,
    fingerprint: String,
    mut stream: S,
    mut peer: VerifiedPeer,
    first: WireMessage,
    permit: PreAuthPermit,
) -> Result<(), String> {
    let WireMessage::Hello {
        protocol_version,
        client_name,
        peer_id,
        capabilities,
        extensions: offered,
        extra_extensions,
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

    // First of all checks: a refused peer must not learn whether this host is busy.
    let Some(inbound_policy) = state.admit_peer(&peer) else {
        state.alert(&peer, "blockedPeer");
        return write_wire_message(&mut stream, store::inbound_declined()).await;
    };
    let allow_pin = inbound_policy == EffectiveInboundPolicy::Normal;
    let Ok(peer_view_only) = state
        .store
        .peer_view_only(&peer.tailnet_name, &peer.peer_id)
    else {
        state.alert(&peer, "blockedPeer");
        return write_wire_message(&mut stream, store::inbound_declined()).await;
    };

    let base = negotiate_extensions(&offered);
    let can_resume = base.iter().any(|e| e == EXT_SESSION_RESUME);
    let resume_offer = match state.offer_resume_to(&peer, &client_name) {
        Ok(slot) => slot.filter(|slot| {
            inbound_policy == EffectiveInboundPolicy::Normal
                || slot.auth_mode == AuthMode::HostApprovalPopup
        }),
        Err(err) if err == "Connection declined" => {
            return write_wire_message(&mut stream, store::inbound_declined()).await;
        }
        Err(err) if err == "Host already connected" => {
            return write_wire_message(
                &mut stream,
                WireMessage::Error {
                    code: ErrorCode::PeerRejected,
                    message: "Host already connected".into(),
                },
            )
            .await;
        }
        Err(err) => return Err(err),
    };
    let Some((host_scope, allow_pre_login)) = state.host_scope_and_prelogin() else {
        // Settings that cannot be read right now are no decision of the owner.
        return if state.turned_off() {
            refuse(&mut stream, Refusal::HostDisabled, "Host disabled".into()).await
        } else {
            Err("Host settings unavailable".into())
        };
    };
    let desktop_state = base.iter().any(|e| e == EXT_DESKTOP_STATE);
    let view_only = capabilities.contains(&Capability::ViewOnly) || peer_view_only;
    let otp_negotiated = extra_extensions.iter().any(|e| e == EXT_AUTH_TOTP_OTC);
    let unattended = UnattendedOffer::load(&state.store, allow_pin, otp_negotiated, now_unix());
    let offers_code = unattended.totp_only || unattended.one_time_code_active;
    let effective_pin_scope = allow_pin
        .then(|| state.pin_scope())
        .flatten()
        .or_else(|| offers_code.then(SettingsScope::active_console).flatten());
    let allow_uac = !view_only
        && state.allows_uac_control()
        && can_authenticate_on_winlogon(
            host_scope,
            desktop_state,
            effective_pin_scope,
            resume_offer
                .as_ref()
                .filter(|_| can_resume && allow_pin)
                .map(|slot| slot.scope),
        );
    session::wake_display(allow_uac).await?;
    let (desktop, console) = handshake_desktop().await?;
    let allow_popup = desktop == DesktopKind::Default && console.is_some();
    // A session cannot gain videoHevc later, so an unfinished or failed probe
    // must not decide it here. The session starts on H.264 and moves to HEVC
    // when the background probe verifies the encoder.
    let host_hevc = host_hevc_advertisable(state.allows_hevc()) && state.breaker.hevc_recoverable();
    let mut extra = negotiate_extra(&base, &extra_extensions, &capabilities, host_hevc);
    if !state.options().allow_ghost_pointer {
        extra.retain(|e| e != EXT_GHOST_POINTER);
    }
    let can_resume_here = can_resume
        && resume_offer.as_ref().is_some_and(|slot| {
            permits_desktop(slot.scope, desktop, || console, allow_uac, allow_pre_login)
                && state.resume_fits(slot, &base, &extra, &capabilities)
        });
    if !permits_desktop(host_scope, desktop, || console, allow_uac, allow_pre_login)
        || !is_desktop_controllable(desktop, allow_uac)
        || !(allow_popup || (unattended.pin && state.has_pin()) || offers_code || can_resume_here)
    {
        return write_wire_message(&mut stream, desktop_unavailable()).await;
    }

    // Enumeration binds its thread to the input desktop. Never reuse a pool thread.
    let (tx, rx) = oneshot::channel();
    #[cfg(test)]
    let initial_capture = tests::screens_of_test().unwrap_or(initial_capture);
    thread::Builder::new()
        .name("svc-host-enumerate".into())
        .spawn(move || {
            let _ = tx.send(initial_capture(allow_uac));
        })
        .map_err(|_| "Capture init failed".to_owned())?;
    let opened = rx
        .await
        .unwrap_or_else(|_| Err("Capture init stopped".into()))
        .and_then(|(source, monitors)| {
            validate_monitors(&monitors)?;
            Ok((source, monitors))
        });
    let (source, monitors) = match opened {
        Ok(opened) => opened,
        Err(error) => {
            return refuse_capture(&mut stream, resume_offer.is_some(), &client_name, error).await;
        }
    };
    if monitors.is_empty() && !base.iter().any(|e| e == EXT_VIRTUAL_DISPLAY) {
        return write_wire_message(&mut stream, desktop_unavailable()).await;
    }

    if host_hevc
        && desktop_state
        && capabilities.contains(&Capability::H264AnnexB)
        && extra_extensions.iter().any(|e| e == EXT_VIDEO_HEVC)
    {
        state.maybe_prewarm_hevc_probe();
    }
    let can_remember = allow_pin && extra.iter().any(|ext| ext == EXT_REMEMBER_DEVICE);
    let device_attempt = if allow_popup && can_remember {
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
    unattended.apply(&mut auth_modes);
    if can_reconnect {
        auth_modes.push(AuthMode::RememberedDevice);
    }
    // A viewer that sees this mode tries nothing else, so it must be one that can work.
    if can_resume_here {
        auth_modes.insert(0, AuthMode::SessionResume);
    }
    if auth_modes.is_empty() {
        return refuse(
            &mut stream,
            Refusal::NoAuthMode,
            "No authentication mode available".into(),
        )
        .await;
    }

    write_wire_message(
        &mut stream,
        WireMessage::HelloAck {
            protocol_version: PROTOCOL_VERSION,
            host_name: scope.host_name.clone(),
            host_fingerprint_sha256: fingerprint.clone(),
            auth_modes: auth_modes.clone(),
            totp_required_with_pin: unattended.totp_required_with_pin,
            one_time_code_active: unattended.one_time_code_active,
            monitors: monitors.clone(),
            // Announce Default on HelloAck so existing v0.5/v0.6 viewers accept the
            // handshake; when starting on Winlogon with UAC policy enabled, the
            // supervisor immediately emits DesktopStateChanged(Winlogon, controllable=true).
            active_desktop: DesktopKind::Default,
            extensions: base.clone(),
            extra_extensions: extra.clone(),
        },
    )
    .await?;

    let mut selected = base.clone();
    selected.extend(extra.iter().cloned());
    let (mode, proof) = timeout(
        Duration::from_secs(5),
        AuthProof::read(&mut stream, &state, &peer, &auth_modes, otp_negotiated),
    )
    .await
    .map_err(|_| "Authentication timeout".to_owned())??;
    let resume_scope = resume_offer.as_ref().map(|slot| slot.scope);
    let effective_auth_mode = if mode == AuthMode::SessionResume {
        resume_offer
            .as_ref()
            .map_or(AuthMode::HostApprovalPopup, |slot| slot.auth_mode)
    } else {
        mode
    };
    let one_time = effective_auth_mode == AuthMode::OneTimeCode;
    // The PC may have been locked since the answer above. Nothing is used up then.
    let screen = match handshake_desktop().await?.0 {
        DesktopKind::Default => desktop,
        DesktopKind::Winlogon => DesktopKind::Winlogon,
        _ => return write_wire_message(&mut stream, desktop_unavailable()).await,
    };
    let otp = match (mode, &resume_offer) {
        (AuthMode::SessionResume, Some(slot)) => slot.otp_verified,
        (AuthMode::UnattendedPin, _) => proof.otp().is_some(),
        _ => mode == AuthMode::TotpOnly,
    };
    if state.secure_screen_refuses(&peer, screen, effective_auth_mode, otp, view_only) {
        return write_wire_message(&mut stream, desktop_unavailable()).await;
    }
    let mut auth = DeviceAuth::new(mode, view_only, device_attempt.filter(|_| !one_time));
    // Snapshot the generation before checking the PIN. An intervening PIN
    // change, revocation or policy reset must invalidate this authentication.
    let winlogon_attempt = if can_remember
        && desktop == DesktopKind::Winlogon
        && matches!(mode, AuthMode::UnattendedPin | AuthMode::TotpOnly)
    {
        store::WinlogonAttempt::prepare(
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

    let mut attempt_guard = AttemptGuard {
        state: &state,
        id: None,
    };
    let mut cleanup_guard = SessionCleanupGuard {
        state: &state,
        session_id: None,
    };
    let mut resumed_devices = None;
    let mut resumed_codec = None;
    let resumed = mode == AuthMode::SessionResume;
    let (verdict, session_id, temp_vdd) = if resumed {
        let slot = resume_offer.filter(|_| can_resume).ok_or_else(|| {
            state.alert(&peer, "authFailed");
            "Resume unavailable".to_owned()
        })?;
        drop(permit);
        let cur_pin_gen = state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pin_generation;
        {
            let mut verdict = AuthVerdict::new(AuthStatus::Rejected, cur_pin_gen, view_only);
            let (ok, vdd, devices, codec_state) =
                retry_busy_devices(handshake_desktop, |observation| {
                    // The original OTC may have forced view-only even if the viewer
                    // did not request it in either Hello, and a change of the view may
                    // have been lost with the connection. The stricter view applies, and
                    // the answer names it. Carry the current view and that cap across
                    // resume, without turning one into the other.
                    let (current, cap) = state.resume_view(&slot);
                    verdict.view_only |= current;
                    verdict.view_only_cap = cap;
                    state.consume_resume_ticket(
                        &slot,
                        &peer,
                        verdict.view_only,
                        &base,
                        &extra,
                        &capabilities,
                        observation,
                        proof.token(),
                        allow_pre_login,
                    )
                })
                .await?;
            resumed_devices = Some(devices);
            resumed_codec = Some(codec_state);
            drop(proof);
            cleanup_guard.session_id = Some(slot.session_id.clone());
            if ok {
                verdict.status = AuthStatus::Accepted;
            }
            verdict.otp_verified = slot.otp_verified;
            (verdict, slot.session_id, vdd)
        }
    } else {
        let pre_auth_policy = state.store.totp_status().ok();
        drop(permit);
        let verdict = match authorize_peer(&state, &peer, &mut auth, proof, screen, &mut stream)
            .await
        {
            Err(err) if err == "Verification busy" || err == "Host already connected" => {
                return write_wire_message(&mut stream, already_connected()).await;
            }
            Err(err) if err == "Host disabled" => {
                return refuse(&mut stream, Refusal::HostDisabled, err).await;
            }
            Err(err) if err == SIGN_IN_DATA_UNAVAILABLE => {
                store::append_diag_line(&format!("ts={} source=worker stage=read\n", now_unix()));
                return refuse(&mut stream, Refusal::SignInData, err).await;
            }
            Err(err) if err == PEER_EXPIRED => return Err(err),
            Err(err) if err == "Connection declined" || err == CONTROL_WITHDRAWN => {
                state.alert_unfinished(&peer, &err);
                return write_wire_message(&mut stream, store::inbound_declined()).await;
            }
            Err(err) if err == CHANGED_MEANWHILE => {
                return write_wire_message(&mut stream, desktop_unavailable()).await;
            }
            verdict => verdict.inspect_err(|err| state.alert_unfinished(&peer, err))?,
        };
        let session_id = if verdict.status == AuthStatus::Accepted && !verdict.code_kept {
            let reserved = match state.reserve_attempt_with_policy(
                resume_offer.as_ref(),
                &client_name,
                pre_auth_policy,
            ) {
                Ok(id) => id,
                Err(err) if err == "Connection declined" => {
                    return write_wire_message(&mut stream, store::inbound_declined()).await;
                }
                Err(err) if err == "Host already connected" => {
                    return write_wire_message(&mut stream, already_connected()).await;
                }
                Err(err) => return Err(err),
            };
            attempt_guard.id = Some(reserved.clone());
            reserved
        } else {
            String::new()
        };
        (verdict, session_id, Arc::default())
    };

    let AuthVerdict {
        status,
        generation: pin_gen,
        retry_after: retry_after_secs,
        view_only,
        view_only_cap,
        otp_verified,
        owner,
        code_kept,
        timed_out,
    } = verdict;
    // The popup, credential check or recovery can outlive a change in membership.
    // Verify again before either granting a session or offering to remember it.
    let admission_tags = if status == AuthStatus::Accepted {
        match session::refresh_tagged_peer(
            &state.store,
            &peer,
            session::TagRefresh::Admission,
            session::lookup_peer,
        )
        .await
        {
            Ok(renewal) => AdmissionTags::after_refresh(&mut peer, renewal),
            Err(_) => {
                state.alert(&peer, "blockedPeer");
                return write_wire_message(&mut stream, store::inbound_declined()).await;
            }
        }
    } else {
        AdmissionTags::Verified
    };
    let authenticated_at = now_unix();
    // Bind approval and device sessions to the account observed before the
    // handshake. Resuming may narrow the original scope but never widen it.
    let proof = match mode {
        AuthMode::UnattendedPin => state.pin_scope(),
        AuthMode::SessionResume => resume_scope,
        AuthMode::HostApprovalPopup | AuthMode::RememberedDevice => console,
        // Bind an OTP session to the observed account. A logged-out console
        // still requires an explicitly enabled, machine-scoped pre-login PIN.
        AuthMode::TotpOnly | AuthMode::OneTimeCode => code_scope(
            console,
            owner,
            desktop == DesktopKind::Winlogon
                && allow_pre_login
                && host_scope == SettingsScope::Admin
                && state.pin_scope() == Some(SettingsScope::Admin),
        ),
    };
    let access = proof.and_then(|proof| session_scope(host_scope, proof));
    let (post_desktop, post_console) = if status == AuthStatus::Accepted
        && matches!(
            access,
            Some(SettingsScope::Admin | SettingsScope::Console(_))
        ) {
        handshake_desktop().await?
    } else {
        (crate::console_desktop(), None)
    };
    let post_policy = admission_tags.policy(&state.store, &peer);
    let post_normal = post_policy == Some(EffectiveInboundPolicy::Normal);
    let post_uac = post_normal
        && state.session_allows_uac(
            &peer.tailnet_name,
            &peer.peer_id,
            Some(effective_auth_mode),
            otp_verified,
            view_only,
        );
    let desktop_still_ok = state.host_scope_and_prelogin() == Some((host_scope, allow_pre_login))
        && access.is_some_and(|scope| {
            permits_desktop(
                scope,
                post_desktop,
                || post_console,
                post_uac,
                allow_pre_login,
            )
        })
        && is_desktop_controllable(post_desktop, post_uac)
        && (post_desktop == DesktopKind::Default
            || (post_normal
                && desktop_state
                && (resumed
                    || matches!(
                        mode,
                        AuthMode::UnattendedPin | AuthMode::TotpOnly | AuthMode::OneTimeCode
                    ))));
    // desktop_still_ok covers the screen that such a peer may use.
    let policy_still_ok =
        post_policy.is_some_and(|policy| permits_mode(policy, effective_auth_mode));
    match settle_sign_in(
        status,
        policy_still_ok,
        desktop_still_ok && !code_kept,
        peer.is_expired(now_unix()),
    ) {
        SignIn::Accepted => {}
        // The proof was right, so these are no failed sign-ins to warn about.
        SignIn::ScreenUnavailable if state.turned_off() => {
            return refuse(&mut stream, Refusal::HostDisabled, "Host disabled".into()).await;
        }
        SignIn::ScreenUnavailable => {
            return write_wire_message(&mut stream, desktop_unavailable()).await;
        }
        SignIn::PeerExpired => return Err(PEER_EXPIRED.into()),
        SignIn::PolicyDenied => {
            state.alert(&peer, "blockedPeer");
            return write_wire_message(&mut stream, store::inbound_declined()).await;
        }
        SignIn::Refused(event) => {
            state.alert(&peer, event);
            let reply = refused_reply(status, retry_after_secs, timed_out);
            return write_wire_message(&mut stream, reply).await;
        }
    }

    let access = access.ok_or("Missing session scope")?;
    let (cancel_tx, cancel_rx) = oneshot::channel();
    let (devices, immediate) = match resumed_devices {
        Some(devices) => (devices, None),
        None => auth.authenticated_client_for(&client_name, &peer, now_unix()),
    };
    let offer = match post_desktop {
        _ if one_time => None,
        DesktopKind::Default if post_normal => immediate.map(RememberSlot::Immediate),
        DesktopKind::Winlogon if post_normal => winlogon_attempt
            .and_then(|a| a.authenticated_for(mode, post_desktop, &peer, authenticated_at))
            .map(RememberSlot::DeferredWinlogon),
        _ => None,
    };
    let remember_until_unix = offer.as_ref().and_then(RememberSlot::until);
    let mut shared = SessionShared::new(
        session_id.clone(),
        peer.clone(),
        selected.clone(),
        view_only,
        state.clone(),
        temp_vdd.clone(),
    )
    .with_devices(devices.clone(), offer)
    // change_session_view checks the owner's current per-peer policy on every upgrade.
    .with_access_limits(one_time, view_only_cap)
    .with_auth_context(effective_auth_mode, otp_verified)
    .with_resumed_codec(resumed_codec);
    let summary = shared.summary();
    let activated = if resumed {
        state.activate_resumed_session_for_peer(
            access,
            peer,
            admission_tags,
            effective_auth_mode,
            post_desktop,
            summary,
            cancel_tx,
            temp_vdd.clone(),
            shared.codec.clone(),
            pin_gen,
        )
    } else {
        state
            .activate_new_session_for_peer(
                &session_id,
                access,
                pin_gen,
                peer,
                admission_tags,
                effective_auth_mode,
                post_desktop,
                summary,
                cancel_tx,
                temp_vdd.clone(),
                shared.codec.clone(),
            )
            .inspect(|_| {
                attempt_guard.id = None;
                cleanup_guard.session_id = Some(session_id.clone());
            })
    };
    match activated {
        Ok(held) => shared.scope_held = held,
        Err(err) if err == "Connection declined" || err == CONTROL_WITHDRAWN => {
            state.alert_unfinished(&shared.peer, &err);
            return write_wire_message(&mut stream, store::inbound_declined()).await;
        }
        Err(err) => return Err(err),
    }

    // A successfully activated viewer takes over the layout, even if it
    // never requests a monitor change. Pre-auth traffic cannot retire it.
    growth::on_activated(&state).await?;
    state.attach_device_session(&session_id, &devices).await?;
    let shared = Arc::new(shared);
    let mut next_ticket = can_resume
        .then(|| {
            state.issue_resume_ticket_with_auth(
                &session_id,
                &shared.peer,
                pin_gen,
                effective_auth_mode,
                view_only,
                view_only_cap,
                base.clone(),
                extra.clone(),
                shared.codec.resume_handle(),
                &capabilities,
                temp_vdd,
                devices,
            )
        })
        .transpose()?;

    write_wire_message(
        &mut stream,
        accepted_reply(
            &shared,
            next_ticket.as_mut().map(|t| std::mem::take(&mut **t)),
            remember_until_unix,
        ),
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
        if let Some(slot) = state.enter_resume_grace(&session_id).await {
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

async fn console_session_watchdog(expected_session: u32, state: &Arc<WorkerState>) {
    let mut missing_since = None;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        // Before the console is asked, so that the answer is never used for a later connection.
        let connection = state.connection();
        let console = ScopeCheck::console(expected_session, query_active_console_session_id());
        if console.expires(&mut missing_since, Instant::now()) {
            return;
        }
        let Some(gate) = connection else {
            continue;
        };
        // Block queued I/O immediately, before a settings read can block.
        if console != ScopeCheck::Ready && !state.hold_connection(&gate) {
            continue;
        }
        // DPAPI and WTS queries may block. Keep them off the network runtime.
        let worker = state.clone();
        let enforce = move || worker.enforce_scope_of(Some(&gate), console, false);
        if tokio::task::spawn_blocking(enforce).await.is_err() {
            return;
        }
    }
}

// Keep the four-handshake cap and at most one accepted socket waiting outside it.
#[cfg(test)]
async fn wait_for_preauth(slots: &Arc<Semaphore>) -> Option<tokio::sync::OwnedSemaphorePermit> {
    timeout(Duration::from_millis(300), slots.clone().acquire_owned())
        .await
        .ok()?
        .ok()
}

/// Exponential retry schedule for boot/resume Tailscale & listener binding:
/// 500ms -> 1s -> 2s -> 4s -> 5s (capped), resetting immediately on wake or bind success.
#[derive(Debug, Clone)]
struct ListenerBackoff {
    next_ms: u64,
}

impl ListenerBackoff {
    const INITIAL_MS: u64 = 500;
    const MAX_MS: u64 = 5_000;

    fn new() -> Self {
        Self {
            next_ms: Self::INITIAL_MS,
        }
    }

    fn next_delay(&mut self) -> Duration {
        let current = Duration::from_millis(self.next_ms);
        self.next_ms = (self.next_ms.saturating_mul(2)).min(Self::MAX_MS);
        current
    }

    fn reset(&mut self) {
        self.next_ms = Self::INITIAL_MS;
    }
}

async fn drain_clients(clients: &mut JoinSet<()>) {
    // The session writer has a 500 ms deadline. Pending TLS handshakes and
    // display drivers must never hold up the service beyond that grace period.
    let _ = timeout(Duration::from_millis(750), async {
        while clients.join_next().await.is_some() {}
    })
    .await;
    clients.shutdown().await;
}

/// Runs `stop`, which tells the viewers why their session ends, while their
/// connections are still open.
async fn stop_clients(clients: &mut JoinSet<()>, stop: impl FnOnce()) {
    stop();
    drain_clients(clients).await;
}

async fn stop_console_clients(
    state: &WorkerState,
    shutdown: &watch::Sender<bool>,
    clients: &mut JoinSet<()>,
    cause: HostStop,
) {
    // The pipe must refuse new work even while the last viewer is draining.
    shutdown.send_replace(true);
    stop_clients(clients, || state.shutdown(cause)).await;
}

async fn run_listener_supervisor(
    state: Arc<WorkerState>,
    expected_session: u32,
    shutdown_tx: &watch::Sender<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut missing_since = None;
    let mut backoff = ListenerBackoff::new();
    let mut waiting = None;
    while !*shutdown_rx.borrow() {
        let console = ScopeCheck::console(expected_session, query_active_console_session_id());
        if console.expires(&mut missing_since, Instant::now()) {
            break;
        }
        let worker = state.clone();
        // Whether it can listen, and if not, why, unless hosting is off.
        let ready = tokio::task::spawn_blocking(move || {
            if console != ScopeCheck::Ready {
                return (false, None);
            }
            let config = worker
                .config_watch
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .enabled_config(&worker.store);
            match config {
                Ok(None) => (false, None),
                Ok(Some((scope, allow_pre_login)))
                    if (scope == SettingsScope::Admin && allow_pre_login)
                        || worker.permits_now_with_prelogin(scope, allow_pre_login) =>
                {
                    (true, None)
                }
                Ok(Some(_)) => (false, Some("this desktop may not be shared")),
                Err(_) => (false, Some("the settings cannot be read")),
            }
        })
        .await;
        let (ready, why) = ready.unwrap_or((false, Some("the check failed")));
        let why = why.as_ref().map(|why| why as &dyn std::fmt::Display);
        state.listener_waits(&mut waiting, why, Instant::now());
        if !ready {
            let pause = Duration::from_millis(300);
            if state
                .pause_listener(pause, &mut shutdown_rx, &mut backoff)
                .await
            {
                break;
            }
            continue;
        }
        let store = state.store.clone();
        let setup = tokio::task::spawn_blocking(move || {
            let scope = CliTailscaleClient::new()
                .status()
                .map_err(|e| e.to_string())
                .and_then(|status| HostScope::from_status(&status))
                .map_err(|e| (ListenerFailure::Tailscale, e))?;
            let id = store
                .load_or_create_identity(&scope.host_name, scope.ip)
                .map_err(|e| (ListenerFailure::Identity, e.to_string()))?;
            Ok((scope, id))
        })
        .await
        .unwrap_or_else(|e| Err((ListenerFailure::Identity, e.to_string())));

        let (scope, id) = match setup {
            Ok(ready) => ready,
            Err((reason, error)) => {
                state.listener_failed(reason, &error);
                let delay = backoff.next_delay();
                if state
                    .pause_listener(delay, &mut shutdown_rx, &mut backoff)
                    .await
                {
                    break;
                }
                continue;
            }
        };

        let fingerprint = id.fingerprint_sha256.clone();
        let bind_addr = SocketAddr::from((scope.ip, DEFAULT_PORT));
        let mut listening = match TailnetTlsListener::bind(bind_addr, &id).await {
            Ok(l) => crate::Listening::new(l),
            Err(error) => {
                state.listener_failed(ListenerFailure::of_bind(&error), &error);
                state.set_listener_info(None, Some(fingerprint));
                let delay = backoff.next_delay();
                if state
                    .pause_listener(delay, &mut shutdown_rx, &mut backoff)
                    .await
                {
                    break;
                }
                continue;
            }
        };

        backoff.reset();
        state.set_listener_info(Some(scope.ip.to_string()), Some(fingerprint.clone()));
        let preauth = Arc::new(PreAuthLimiter::default());
        let mut clients = JoinSet::new();
        let scope_watch = watch_local_status(&scope, HostScope::from_status);
        let session_watch = console_session_watchdog(expected_session, &state);
        let mut failing = None;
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
                    stop_console_clients(
                        &state,
                        shutdown_tx,
                        &mut clients,
                        session_watch_stop(is_system_shutting_down()),
                    ).await;
                    state.set_listener_info(None, None);
                    return;
                }
                _ = &mut scope_watch => break,
                _ = clients.join_next(), if !clients.is_empty() => {}
                // Before the accept, because refused connections can come without a break.
                () = listening.seems_to_work() => {
                    listening.works();
                    state.listener_accepts(&mut failing, None, scope.ip, Instant::now());
                }
                // Sessions go on while there is no socket for new ones.
                bound = async {
                    listening.may_bind().await;
                    TailnetTlsListener::bind(bind_addr, &id).await
                }, if !listening.has_socket() => match bound {
                    Ok(socket) => listening.renew(socket, Instant::now()),
                    Err(error) => {
                        listening.not_bound(Instant::now());
                        state.listener_failed(ListenerFailure::of_bind(&error), &error);
                    }
                },
                (listener_c, accepted) = listening.accept() => {
                    let error = accepted.as_ref().err();
                    let now = Instant::now();
                    listening.accepted(error, now);
                    state.listener_accepts(&mut failing, error, scope.ip, now);
                    let Ok((socket, local, remote)) = accepted else {
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        continue;
                    };
                    let Some(permit) = preauth.try_acquire(remote.ip()) else {
                        continue;
                    };
                    let state_c = state.clone();
                    let scope_c = scope.clone();
                    let fp_c = fingerprint.clone();
                    clients.spawn(async move {
                        let Ok((mut stream, peer)) = listener_c
                            .finish_accept_if(socket, local, remote, |peer| {
                                // Reject self-connections, cross-tailnet, expired, and
                                // policy/tag-blocked peers BEFORE TLS handshake and Hello wait.
                                if peer.tailnet_name != scope_c.network
                                    || peer.tailscale_ip == scope_c.ip
                                    || scope_c.self_peer_id.as_deref()
                                        == Some(peer.peer_id.as_str())
                                    || peer.is_expired(now_unix())
                                {
                                    return false;
                                }
                                if state_c.admit_peer(peer).is_none() {
                                    state_c.alert(peer, "blockedPeer");
                                    return false;
                                }
                                true
                            })
                            .await
                        else {
                            return;
                        };
                        drop(listener_c);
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
                            let token = Zeroizing::new(token);
                            // Keep the pre-auth bound during the attachment lookup.
                            let claim = state_c.claim_file_stream(
                                &session_id,
                                &transfer_id,
                                &token,
                                peer,
                                session::lookup_peer,
                                |scope| state_c.file_desktop_allowed(scope),
                            ).await;
                            drop(permit);
                            if let Some(tx) = claim {
                                let _ = tx.send(stream);
                            }
                            return;
                        }
                        if let Err(error) =
                            handle_incoming(state_c, scope_c, fp_c, stream, peer, first, permit)
                                .await
                        {
                            tracing::info!(%error, "incoming connection ended");
                        }
                    });
                }
            }
        }

        if *shutdown_rx.borrow() {
            // A deliberate stop already consumed its cancellation sender.
            // Loss of the private pipe also means the service is restarting.
            state.shutdown(HostStop::Restart);
            drain_clients(&mut clients).await;
        } else {
            // Rebinding after a transport outage must not claim a user close.
            stop_clients(&mut clients, || {
                state.end_session(HostStop::Restart, |_| true);
            })
            .await;
        }
        state.set_listener_info(None, None);
    }
}

fn shutdown_ack_left(
    received: std::time::Instant,
    pending: Option<std::time::Instant>,
    now: std::time::Instant,
) -> Duration {
    let deadline = received + Duration::from_secs(1);
    let end = pending.map_or(deadline, |start| deadline.min(start + PENDING_VDD_AT_EXIT));
    end.saturating_duration_since(now)
}

/// Returns whether to read another command. Stopping the next read may
/// interrupt any reply except the ACK of a shutdown already received.
fn answer_worker_command(
    state: &WorkerState,
    shutdown: &watch::Sender<bool>,
    stop: &AtomicBool,
    command: WorkerCommand,
    send: impl FnOnce(WorkerReply, &AtomicBool, Duration) -> Result<(), ServiceError>,
) -> bool {
    let received = matches!(command, WorkerCommand::Shutdown { .. }).then(std::time::Instant::now);
    let (reply, should_exit) = if received.is_none() && *shutdown.borrow() {
        (
            WorkerReply::Error {
                message: "Worker stopping".into(),
            },
            false,
        )
    } else {
        state.handle_command(command)
    };
    let sent = if let Some(received) = received {
        let left = shutdown_ack_left(
            received,
            state.display_adds.start_exit(),
            std::time::Instant::now(),
        );
        !left.is_zero() && send(reply, &AtomicBool::new(false), left).is_ok()
    } else {
        send(reply, stop, Duration::from_secs(3)).is_ok()
    };
    sent && !should_exit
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

    priority::raise();
    let store = HostStore::system_default()?;
    // Before the pipe connects, so that the manager sees a failed launch and waits
    // longer before each new try. It changes no setting during the launch.
    let settings = load_stored_settings(&store).inspect_err(|err| {
        tracing::error!(%err, "host settings unavailable; not serving with defaults");
        store::append_diag_line(&format!("ts={} source=worker stage=read\n", now_unix()));
    })?;
    let pipe_name = worker_pipe_name(&clean)?;
    let pipe = connect_worker_pipe(&pipe_name, true, Duration::from_secs(10))?;
    let state = Arc::new(WorkerState::with_settings(store, settings));
    state.maybe_prewarm_hevc_probe();
    files::remove_leftovers(&state.store);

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
                if !answer_worker_command(
                    &pipe_state,
                    &pipe_shutdown,
                    &pipe_stop,
                    body,
                    |body, cancel, wait| {
                        send_worker_message(&pipe, cancel, &Envelope { seq, body }, wait)
                    },
                ) {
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

    growth::start(&state, shutdown_rx.clone());
    runtime.block_on(run_listener_supervisor(
        state.clone(),
        session,
        &shutdown_tx,
        shutdown_rx,
    ));

    shutdown_tx.send_replace(true);
    state.end_session(session_watch_stop(is_system_shutting_down()), |_| true);
    let settled = session::wait_for_display_cleanup(&state, PENDING_VDD_AT_EXIT, || {
        stop_flag.store(true, Ordering::Release);
        let _ = control_thread.join();
        state.mark_clean_shutdown();
        HostStore::flush_diag_log();
    });
    if !settled {
        tracing::warn!("temporary virtual displays are left behind at the end of the worker");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tailnet_desk_protocol::{DefaultInboundPolicy, PeerInboundPolicy};

    pub(super) fn temp_worker_state(tag: &str) -> (PathBuf, Arc<WorkerState>) {
        let dir = std::env::temp_dir().join(format!(
            "tnd-svc-worker-{tag}-{:016x}",
            rand::random::<u64>()
        ));
        let store = HostStore::for_dir(dir.clone(), false);
        (dir, Arc::new(WorkerState::new(store)))
    }

    pub(super) fn sample_peer() -> VerifiedPeer {
        VerifiedPeer {
            peer_id: "node-viewer".into(),
            tailnet_name: "office.ts.net".into(),
            tags: vec![],
            tags_verified: true,
            tailscale_ip: Ipv4Addr::new(100, 64, 0, 22),
            host_name: "laptop".into(),
            dns_name: "laptop.office.ts.net".into(),
            verified_at_unix: now_unix(),
            ttl_secs: 300,
        }
    }

    const SETUP_KEY: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

    fn proof(token: Option<&str>, otp: Option<&str>) -> AuthProof {
        AuthProof {
            token: token.map(|v| Zeroizing::new(v.into())),
            otp: otp.map(|v| Zeroizing::new(v.into())),
            otp_negotiated: true,
            advertised: true,
        }
    }

    #[test]
    fn a_port_is_only_blamed_if_tailscale_answered() {
        for (error, reason) in [
            (TailnetError::Tls("in use".into()), ListenerFailure::Port),
            (TailnetError::TailscaleTimeout, ListenerFailure::Tailscale),
            (
                TailnetError::TailscaleUnavailable("stopped".into()),
                ListenerFailure::Tailscale,
            ),
        ] {
            assert_eq!(ListenerFailure::of_bind(&error), reason, "{error}");
        }
    }

    #[test]
    fn the_reason_for_not_listening_is_kept_and_logged_only_when_it_changes() {
        use ListenerFailure::{Port, Tailscale};
        let (dir, state) = temp_worker_state("listener-failure");
        let kept = || state.inner.lock().unwrap().listener_failure;
        let told = || match state.snapshot() {
            WorkerReply::Snapshot(s) => s.not_receiving,
            other => panic!("{other:?}"),
        };
        assert_eq!(told(), None);
        assert!(state.listener_failed(Tailscale, &"offline"));
        assert_eq!(told(), Some(HostNotReceiving::Tailscale));
        assert!(!state.listener_failed(Tailscale, &"offline"));
        assert!(state.listener_failed(Port, &"in use"));
        state.set_listener_info(None, Some("a".repeat(64)));
        assert_eq!(kept(), Some(Port));
        assert_eq!(told(), Some(HostNotReceiving::Port));
        state.set_listener_info(Some("100.64.0.9".into()), None);
        assert_eq!((kept(), told()), (None, None));
        assert!(state.listener_failed(Port, &"in use"), "it worked before");

        // The last line of the log names the last reason, however quickly it changed back.
        let lines = crate::log_file::logged(|| {
            for reason in [Tailscale, Tailscale, Port, Tailscale, Tailscale] {
                state.listener_failed(reason, &"offline");
            }
        });
        let named = ["Tailscale state", "port", "Tailscale state"];
        assert_eq!(lines.len(), named.len(), "{lines:?}");
        for (line, what) in lines.iter().zip(named) {
            assert!(
                line.contains(&format!("{what} unavailable error=offline")),
                "{line}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_worker_keeps_uac_control_off_while_only_the_settings_say_so() {
        let alice = SettingsScope::Console([1; 32]);
        let _console = store::simulated::Service::start(Some(alice));
        for (registry, stored, allowed) in [
            (None, false, false),
            (None, true, true),
            (Some(1), false, true),
            (Some(0), true, false),
        ] {
            let _registry = store::simulated::UacControl::start(registry);
            let (dir, state) = temp_worker_state("uac-missing");
            state.inner.lock().unwrap().options.allow_uac_control = stored;
            assert_eq!(state.allows_uac_control(), allowed, "{registry:?} {stored}");
            let shown = matches!(
                state.snapshot(),
                WorkerReply::Snapshot(s) if s.allow_uac_control == allowed
            );
            assert!(shown, "{registry:?} {stored}");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_wait_for_the_listener_is_told_only_if_it_lasts() {
        let (dir, state) = temp_worker_state("listener-wait");
        let told = || match state.snapshot() {
            WorkerReply::Snapshot(s) => s.not_receiving,
            other => panic!("{other:?}"),
        };
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut since = None;
        let why: Option<&dyn std::fmt::Display> = Some(&"locked");
        state.listener_waits(&mut since, why, at(0));
        state.listener_waits(&mut since, why, at(4));
        assert_eq!(told(), None);
        state.listener_waits(&mut since, None, at(5));
        state.listener_waits(&mut since, why, at(6));
        assert_eq!(told(), None, "it was over in between");
        state.listener_waits(&mut since, why, at(11));
        assert_eq!(told(), Some(HostNotReceiving::Other));
        state.listener_waits(&mut since, None, at(12));
        assert_eq!(told(), None);
        // Errors of the listener itself, and between them connections that are refused.
        let ip = Ipv4Addr::new(100, 64, 0, 1);
        let broken = TailnetError::Tls("no sockets".into());
        let refused = TailnetError::PeerNotVerified("this PC".into());
        let accepts = |since: &mut _, error, secs| {
            state.listener_accepts(since, error, ip, at(secs));
            told()
        };
        for secs in 1..20 {
            assert_eq!(accepts(&mut since, Some(&refused), secs), None);
        }
        assert_eq!(accepts(&mut since, Some(&broken), 20), None);
        assert_eq!(accepts(&mut since, None, 21), None);
        assert_eq!(accepts(&mut since, Some(&broken), 22), None);
        assert_eq!(accepts(&mut since, Some(&refused), 26), None);
        let other = Some(HostNotReceiving::Other);
        assert_eq!(accepts(&mut since, Some(&broken), 27), other);
        assert_eq!(accepts(&mut since, Some(&refused), 28), other);
        assert_eq!(accepts(&mut since, None, 29), None);
        assert_eq!(state.inner.lock().unwrap().bind_ip, Some(ip.to_string()));
        // What is known better stays, however long this lasts.
        for (reason, seen) in [
            (ListenerFailure::Port, HostNotReceiving::Port),
            (ListenerFailure::Tailscale, HostNotReceiving::Tailscale),
            (ListenerFailure::Identity, HostNotReceiving::Identity),
        ] {
            state.listener_failed(reason, &"known");
            state.listener_waits(&mut since, None, at(40));
            for secs in [41, 50] {
                state.listener_waits(&mut since, why, at(secs));
                assert_eq!(told(), Some(seen));
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unattended_host_parity_matrix() {
        use AuthMode::{OneTimeCode, TotpOnly as Otp, UnattendedPin as Pin};
        use UnattendedAuthMode::{PinAndTotp, PinOnly, TotpOnly};
        let (dir, state) = temp_worker_state("auth-matrix");
        let store = &state.store;
        store
            .save_pin(&PinCredential::from_pin("849271").unwrap())
            .unwrap();
        assert!(state.reload_pin());
        let mut peer = sample_peer();
        peer.verified_at_unix = 59;
        let check = |mode, negotiated, token: Option<&str>, otp: Option<&str>, peer_view_only| {
            let mut attempt = proof(token, otp);
            attempt.otp_negotiated = negotiated;
            *state.limiter.lock().unwrap() = AuthRateLimiter::new(1, 600, 900);
            let result = state.verify_unattended(
                &peer,
                mode,
                &attempt,
                peer_view_only,
                59,
                DesktopKind::Default,
                |_| true,
                || false,
            );
            match result {
                Ok(verdict) => (verdict.status, verdict.view_only),
                Err(error) => {
                    assert_eq!(error, SIGN_IN_DATA_UNAVAILABLE);
                    (AuthStatus::PeerNotVerified, peer_view_only)
                }
            }
        };
        let valid = Some("849271");
        let grouped = Some("28 7-082");
        let oversized = format!("287082{}", "-".repeat(59));
        // Keep the same proof cases in both hosts. A single bad proof locks this test limiter.
        for (mode, policy, negotiated, token, otp, allowed) in [
            (Pin, PinOnly, false, valid, None, true),
            (Pin, PinOnly, false, valid, grouped, false),
            (Pin, PinOnly, true, valid, grouped, true),
            (Pin, PinAndTotp, true, Some("849270"), grouped, false),
            (Pin, PinAndTotp, true, valid, None, false),
            (Pin, PinAndTotp, true, valid, grouped, true),
            (Pin, TotpOnly, true, valid, grouped, false),
            (Otp, PinAndTotp, true, None, grouped, false),
            (Otp, TotpOnly, false, None, grouped, false),
            (Otp, TotpOnly, true, None, grouped, true),
            (Otp, TotpOnly, true, grouped, None, true),
            (Otp, TotpOnly, true, Some(oversized.as_str()), None, false),
            (Otp, TotpOnly, true, grouped, Some("invalid"), false),
        ] {
            store.clear_secret().unwrap();
            store
                .import_secret("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ")
                .unwrap();
            store.set_unattended_auth_mode(policy).unwrap();
            let status = if allowed {
                AuthStatus::Accepted
            } else {
                AuthStatus::RateLimited
            };
            assert_eq!(
                check(mode, negotiated, token, otp, true),
                (status, true),
                "{mode:?} {policy:?}"
            );
        }
        for peer_view in [false, true] {
            for code_view in [false, true] {
                let issued = store.issue_one_time_code(1800, code_view, 59).unwrap();
                let token = Some(issued.code.as_str());
                assert_eq!(
                    check(OneTimeCode, false, token, None, peer_view),
                    (AuthStatus::RateLimited, peer_view)
                );
                assert_eq!(
                    check(OneTimeCode, true, token, None, peer_view),
                    (AuthStatus::Accepted, peer_view || code_view)
                );
            }
        }
        // A persistence failure must deny without charging even a single failure.
        use std::os::windows::fs::OpenOptionsExt;
        store.clear_secret().unwrap();
        store
            .import_secret("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ")
            .unwrap();
        store.set_unattended_auth_mode(TotpOnly).unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(dir.join("totp-otc.bin"))
            .unwrap();
        assert_eq!(
            check(Otp, true, None, grouped, false),
            (AuthStatus::PeerNotVerified, false)
        );
        drop(held);
        assert_eq!(
            check(Otp, true, None, grouped, false),
            (AuthStatus::Accepted, false)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn credentials_that_another_process_keeps_locked_let_nobody_in() {
        use UnattendedAuthMode::{PinAndTotp, PinOnly};
        let (dir, state) = temp_worker_state("locked-credentials");
        let store = &state.store;
        store
            .save_pin(&PinCredential::from_pin("849271").unwrap())
            .unwrap();
        assert!(state.reload_pin());
        let code = store.issue_one_time_code(1800, false, 59).unwrap().code;
        let mut peer = sample_peer();
        peer.verified_at_unix = 59;
        let sign_in = |mode, token: &str| {
            state.verify_unattended(
                &peer,
                mode,
                &proof(Some(token), None),
                false,
                59,
                DesktopKind::Default,
                |_| true,
                || false,
            )
        };
        let mut open = std::fs::OpenOptions::new();
        let open = open.read(true).write(true);
        let held = open.open(dir.join("totp-otc.lock")).unwrap();
        // Another process has it and keeps it.
        held.lock().unwrap();
        let locked = std::thread::scope(|scope| {
            let pin = scope.spawn(|| sign_in(AuthMode::UnattendedPin, "849271").err());
            let spent = scope.spawn(|| sign_in(AuthMode::OneTimeCode, &code).err());
            let offer = scope.spawn(|| {
                let UnattendedOffer {
                    pin,
                    totp_only,
                    one_time_code_active,
                    ..
                } = UnattendedOffer::load(store, true, true, 59);
                pin || totp_only || one_time_code_active
            });
            let uac = scope.spawn(|| {
                let pin = Some(AuthMode::UnattendedPin);
                WorkerState::session_allows_uac_with_policy(store, "", "", pin, true, false, true)
            });
            let kept = scope.spawn(|| store.keeps_unattended_auth_mode(PinOnly).err());
            let set = scope.spawn(|| store.set_unattended_auth_mode(PinAndTotp).err());
            let protection = scope.spawn(|| store.settings_enforcement().err());
            let consumed = scope.spawn(|| store.consume_one_time_code(&code, 59).is_some());
            for refused in [kept, set] {
                assert!(refused.join().unwrap().unwrap().is_not_now());
            }
            assert!(protection.join().unwrap().unwrap().is_not_now());
            for refused in [pin, spent] {
                let error = refused.join().unwrap();
                assert_eq!(error.as_deref(), Some(SIGN_IN_DATA_UNAVAILABLE));
            }
            [offer, uac, consumed].map(|allowed| allowed.join().unwrap())
        });
        assert_eq!(locked, [false; 3], "offer, UAC, code");
        // Nothing of it was used up or counted.
        held.unlock().unwrap();
        for (mode, token) in [
            (AuthMode::UnattendedPin, "849271"),
            (AuthMode::OneTimeCode, code.as_str()),
        ] {
            let verdict = sign_in(mode, token).unwrap();
            assert_eq!(verdict.status, AuthStatus::Accepted, "{mode:?}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn malformed_otp_counts_for_the_verified_peer_but_eof_does_not() {
        let (dir, state) = temp_worker_state("malformed-proof");
        let peer = sample_peer();
        let modes = [AuthMode::TotpOnly];
        let mut packet = tailnet_desk_protocol::encode_wire_message(&WireMessage::AuthRequest {
            mode: AuthMode::TotpOnly,
            pin_or_token: None,
            otp_code: Some("287082".into()),
            requester_label: "untrusted-label".into(),
        })
        .unwrap();
        let (mode, parsed) = AuthProof::read(&mut packet.as_slice(), &state, &peer, &modes, true)
            .await
            .unwrap();
        assert_eq!(mode, AuthMode::TotpOnly);
        assert_eq!(parsed.otp(), Some("287082"));
        assert!(parsed.otp_negotiated && parsed.advertised);
        assert!(
            AuthProof::read(&mut &packet[..8], &state, &peer, &modes, true)
                .await
                .is_err()
        );
        assert!(state
            .store
            .read_security_log(now_unix())
            .unwrap()
            .is_empty());
        let index = packet.windows(6).position(|w| w == b"287082").unwrap();
        packet[index] = b'X';
        *state.limiter.lock().unwrap() = AuthRateLimiter::new(2, 600, 900);
        for _ in 0..2 {
            assert!(
                AuthProof::read(&mut packet.as_slice(), &state, &peer, &modes, true)
                    .await
                    .is_err()
            );
        }
        let events = state.store.read_security_log(now_unix()).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event, "rateLimited");
        assert_eq!(events[1].event, "authFailed");
        assert!(events
            .iter()
            .all(|e| e.bucket == Alert && e.peer_id == peer.peer_id));
        let text = serde_json::to_string(&events).unwrap();
        assert!(!text.contains("untrusted-label") && !text.contains("X87082"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn policy_tightening_during_totp_auth_cannot_publish_session_before_reload() {
        let (dir, state) = temp_worker_state("auth-policy-race");
        state.store.import_secret(SETUP_KEY).unwrap();
        state
            .store
            .set_unattended_auth_mode(UnattendedAuthMode::TotpOnly)
            .unwrap();
        let id = state.reserve_attempt(None).unwrap();
        let peer = sample_peer();
        let displays = TempVddList::default();
        let shared = SessionShared::new(
            id.clone(),
            peer.clone(),
            vec![],
            false,
            state.clone(),
            displays.clone(),
        );
        state
            .store
            .set_unattended_auth_mode(UnattendedAuthMode::PinAndTotp)
            .unwrap();
        let result = state.activate_new_session_for_peer(
            &id,
            SettingsScope::Admin,
            0,
            peer,
            AdmissionTags::Verified,
            AuthMode::TotpOnly,
            DesktopKind::Default,
            shared.summary(),
            oneshot::channel().0,
            displays,
            shared.codec.clone(),
        );
        assert_eq!(result.unwrap_err(), "Connection declined");
        assert_eq!(is_live(&state), (false, false));
        assert!(state
            .store
            .read_security_log(now_unix())
            .unwrap()
            .is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn clipboard_epoch_changes_only_on_share_option_edges() {
        let (dir, state) = temp_worker_state("clipboard-options");
        let mut options = state.options();
        options.share_clipboard_to_viewer = true;
        state.set_options(options.clone());
        let (_session, _cancel) = live_session(&state, &sample_peer(), AuthMode::UnattendedPin);
        let privacy = state
            .inner
            .lock()
            .unwrap()
            .active
            .as_ref()
            .unwrap()
            .privacy
            .clone();
        let epoch = || privacy.clipboard_epoch.load(Ordering::Acquire);
        let initial = epoch();
        state.set_options(options.clone());
        options.auto_lock_on_disconnect = !options.auto_lock_on_disconnect;
        state.set_options(options.clone());
        assert_eq!(epoch(), initial);
        options.share_clipboard_to_viewer = false;
        state.set_options(options.clone());
        let disabled = epoch();
        assert_ne!(disabled, initial);
        state.set_options(options.clone());
        assert_eq!(epoch(), disabled);
        options.share_clipboard_to_viewer = true;
        state.set_options(options);
        assert_ne!(epoch(), disabled);
        assert_ne!(epoch(), initial);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn auto_lock_requires_the_final_disconnect_on_the_default_desktop() {
        let (dir, state) = temp_worker_state("auto-lock");
        let (session, _cancel) = live_session(&state, &sample_peer(), AuthMode::UnattendedPin);
        let check = |desktop| {
            let mut locked = false;
            state
                .inner
                .lock()
                .unwrap()
                .lock_after_disconnect(|| desktop, || locked = true);
            locked
        };
        let mut options = state.options();
        options.auto_lock_on_disconnect = true;
        state.set_options(options.clone());
        assert!(!check(DesktopKind::Default));
        state.finish_session(&session);
        assert!(check(DesktopKind::Default));
        for desktop in [
            DesktopKind::Winlogon,
            DesktopKind::ScreenSaver,
            DesktopKind::Unknown,
        ] {
            assert!(!check(desktop));
        }
        options.auto_lock_on_disconnect = false;
        state.set_options(options);
        assert!(!check(DesktopKind::Default));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Puts the live session into resume grace, as a lost connection does.
    fn lose_connection(state: &WorkerState, peer: &VerifiedPeer) -> ResumeSlot {
        {
            let mut inner = state.inner.lock().unwrap();
            inner.active.as_mut().unwrap().summary.state = "reconnecting".into();
            inner.resume.as_mut().unwrap().expires_at = Some(Instant::now() + RESUME_GRACE);
        }
        state.offer_resume(peer).unwrap().unwrap()
    }

    #[test]
    fn signing_in_again_during_grace_defers_the_automatic_lock_to_the_attempt() {
        let (dir, state) = temp_worker_state("auto-lock-replace");
        let peer = sample_peer();
        let mut options = state.options();
        options.auto_lock_on_disconnect = true;
        state.set_options(options);
        let locks = || state.console_locks.load(Ordering::Acquire);

        // The replacing attempt fails: the lock it owes happens exactly once.
        let _first = live_session(&state, &peer, AuthMode::UnattendedPin);
        let slot = lose_connection(&state, &peer);
        let attempt = state.reserve_attempt(Some(&slot)).unwrap();
        assert_eq!(locks(), 0);
        state.release_attempt(&attempt);
        assert_eq!(locks(), 1);
        state.release_attempt(&attempt);
        assert_eq!(locks(), 1);

        // An attempt that replaced nothing owes nothing.
        let attempt = state.reserve_attempt(None).unwrap();
        state.release_attempt(&attempt);
        assert_eq!(locks(), 1);

        // The replacing attempt succeeds: only the end of its session locks.
        let _second = live_session(&state, &peer, AuthMode::UnattendedPin);
        let slot = lose_connection(&state, &peer);
        let attempt = state.reserve_attempt(Some(&slot)).unwrap();
        let displays = TempVddList::default();
        let shared = SessionShared::new(
            attempt.clone(),
            peer.clone(),
            vec![],
            false,
            state.clone(),
            displays.clone(),
        );
        let (cancel, _rx) = oneshot::channel();
        state
            .activate_new_session(
                &attempt,
                SettingsScope::Admin,
                0,
                shared.summary(),
                cancel,
                displays,
            )
            .unwrap();
        state.release_attempt(&attempt);
        assert_eq!(locks(), 1);
        state.finish_session(&attempt);
        assert_eq!(locks(), 2);

        // Stopping the worker while the attempt is pending still locks.
        let _third = live_session(&state, &peer, AuthMode::UnattendedPin);
        let slot = lose_connection(&state, &peer);
        let _attempt = state.reserve_attempt(Some(&slot)).unwrap();
        assert_eq!(locks(), 2);
        state.handle_command(WorkerCommand::Shutdown {
            cause: HostStop::Disconnect,
        });
        assert_eq!(locks(), 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_slow_display_restore_does_not_hold_up_a_disconnect_or_the_admission_lock() {
        let (dir, state) = temp_worker_state("slow-restore");
        let peer = sample_peer();
        let (_id, mut cancelled) = live_session(&state, &peer, AuthMode::UnattendedPin);
        let displays = state
            .inner
            .lock()
            .unwrap()
            .active
            .as_ref()
            .unwrap()
            .temporary_vdd
            .clone();
        // A display driver that has not returned yet.
        let busy = displays.lock().unwrap();
        let ending = {
            let state = state.clone();
            std::thread::spawn(move || state.end_session(HostStop::Disconnect, |a| a.is_some()))
        };
        // The stream is told to stop before the displays are touched.
        let deadline = Instant::now() + Duration::from_secs(10);
        let cause = loop {
            match cancelled.try_recv() {
                Ok(cause) => break cause,
                Err(err) => assert_eq!(err, oneshot::error::TryRecvError::Empty),
            }
            assert!(Instant::now() < deadline, "the session was never told");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(cause, HostStop::Disconnect);
        assert!(!is_live(&state).0);
        assert!(!ending.is_finished());
        assert!(matches!(
            state.snapshot(),
            WorkerReply::Snapshot(s) if s.active_session.is_none()
        ));

        // A new session waits for the restore instead of racing it.
        let next = {
            let state = state.clone();
            std::thread::spawn(move || state.reserve_attempt(None))
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(!next.is_finished());
        assert!(state.inner.try_lock().is_ok());
        drop(busy);
        assert!(ending.join().unwrap());
        assert!(next.join().unwrap().is_ok());
        assert!(displays.lock().unwrap().closed);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn vdd_session(
        state: &Arc<WorkerState>,
        cleanup: bool,
    ) -> (SessionShared, oneshot::Receiver<HostStop>) {
        let mut options = state.options();
        options.cleanup_temp_vdd_on_disconnect = cleanup;
        options.allow_remote_vdd_control = true;
        state.set_options(options);
        ticketed_session(
            state,
            &sample_peer(),
            AuthMode::UnattendedPin,
            vec![EXT_SESSION_RESUME.into(), EXT_VIRTUAL_DISPLAY.into()],
        )
    }

    #[test]
    fn worker_shutdown_accounts_for_a_blocked_vdd_add_before_the_driver_returns() {
        let within = Duration::from_secs(5);
        for (cleanup, succeeds) in [(true, true), (true, false), (false, true)] {
            let (dir, state) = temp_worker_state("blocked-vdd-add");
            let (shared, _cancel) = vdd_session(&state, cleanup);
            let settled = || session::wait_for_display_cleanup(&state, Duration::ZERO, || {});
            let (started, starting) = std::sync::mpsc::channel();
            let (release, blocked) = std::sync::mpsc::channel();
            thread::scope(|threads| {
                let origin = &shared;
                let adding = threads.spawn(move || {
                    let grant = origin.privacy.vdd_epoch();
                    origin.add_vdd_with(|temporary| {
                        assert!(!origin.vdd_add_cancelled(grant));
                        started.send(temporary).unwrap();
                        blocked.recv_timeout(within).unwrap();
                        assert!(origin.vdd_add_cancelled(grant));
                        succeeds
                            .then_some(Some(41))
                            .ok_or_else(|| "timeout".to_owned())
                    })
                });
                assert_eq!(starting.recv_timeout(within), Ok(cleanup));
                let (reply, exit) = state.handle_command(WorkerCommand::Shutdown {
                    cause: HostStop::Disconnect,
                });
                assert!(exit);
                let WorkerReply::Ack { ok: true, detail } = reply else {
                    panic!("shutdown was not acknowledged");
                };
                assert_eq!(detail == SHUTDOWN_PENDING_VDD, cleanup);
                assert!(state.display_restores.wait(within));
                assert!(state.leftovers.take_over().is_empty());
                let lines = crate::log_file::logged(|| assert_eq!(settled(), !cleanup));
                assert_eq!(lines.iter().any(|s| s.contains("pendingVddWait")), cleanup);
                assert_eq!(
                    lines.iter().any(|s| s.contains("pendingVddAddTimeout")),
                    cleanup
                );
                assert!(shared
                    .add_vdd_with(|_| panic!("add after shutdown"))
                    .is_err());

                release.send(()).unwrap();
                let result = adding.join().unwrap();
                if succeeds {
                    assert_eq!(result, Ok(Some(41)));
                } else {
                    assert_eq!(result.unwrap_err(), "timeout");
                }
            });
            assert!(!state.display_adds.pending());
            if cleanup && succeeds {
                assert!(!settled());
                assert_eq!(state.leftovers.take_over(), [(41, ())]);
            }
            let lines = crate::log_file::logged(|| assert_eq!(settled(), !cleanup || succeeds));
            assert_eq!(
                lines.iter().any(|s| s.contains("pendingVddUnconfirmed")),
                cleanup && !succeeds
            );
            assert_eq!(
                lines.iter().any(|s| s.contains("pendingVddClean")),
                cleanup && succeeds
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn vdd_exit_accepts_a_verified_late_cancellation_after_an_unrelated_error() {
        let (dir, state) = temp_worker_state("vdd-late-cancel");
        let (shared, _cancel) = vdd_session(&state, true);
        assert_eq!(
            shared.add_vdd_with(|_| Err("busy".into())),
            Err("busy".into())
        );

        // The short limit leaves only the final removal grace. The driver
        // cannot complete until the initial add wait has already timed out.
        let within = Duration::from_secs(3);
        let (started, starting) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        thread::scope(|threads| {
            let origin = &shared;
            let adding = threads.spawn(move || {
                let grant = origin.privacy.vdd_epoch();
                origin.add_vdd_with(|temporary| {
                    started.send(temporary).unwrap();
                    blocked.recv_timeout(within).unwrap();
                    assert!(origin.vdd_add_cancelled(grant));
                    Ok(None)
                })
            });
            assert_eq!(starting.recv_timeout(within), Ok(true));
            state.shutdown(HostStop::Restart);
            let lines = crate::log_file::logged(|| {
                assert!(session::wait_for_display_cleanup(&state, within, || {
                    release.send(()).unwrap();
                }));
            });
            assert_eq!(adding.join().unwrap(), Ok(None));
            assert!(lines.iter().any(|s| s.contains("pendingVddClean")));
        });
        assert!(state.leftovers.take_over().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn vdd_exit_does_not_count_a_driver_unwind_as_a_verified_cancellation() {
        let (dir, state) = temp_worker_state("vdd-unwind");
        let (shared, _cancel) = vdd_session(&state, true);
        let result = thread::scope(|threads| {
            threads
                .spawn(|| {
                    shared.add_vdd_with(|_| {
                        state.shutdown(HostStop::Restart);
                        panic!("driver stopped without a result");
                    })
                })
                .join()
        });
        assert!(result.is_err());
        let lines = crate::log_file::logged(|| {
            assert!(!session::wait_for_display_cleanup(
                &state,
                Duration::from_secs(3),
                || {}
            ));
        });
        assert!(state.leftovers.take_over().is_empty());
        assert!(lines.iter().any(|s| s.contains("pendingVddUnconfirmed")));
        assert!(!lines.iter().any(|s| s.contains("pendingVddClean")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_vdd_add_cannot_resume_on_a_new_grant_after_a_driver_restart() {
        let (dir, state) = temp_worker_state("vdd-grant");
        let (shared, _cancel) = vdd_session(&state, true);
        for privacy in [false, true] {
            let grant = shared.privacy.vdd_epoch();
            let added = shared.add_vdd_with(|_| {
                assert!(!shared.vdd_add_cancelled(grant));
                if privacy {
                    assert!(state.set_privacy(Some(true), None));
                    state.age_pause();
                    assert!(state.set_privacy(Some(false), None));
                    assert!(!shared.privacy.paused());
                } else {
                    let mut options = state.options();
                    options.allow_remote_vdd_control = false;
                    state.set_options(options.clone());
                    options.allow_remote_vdd_control = true;
                    state.set_options(options);
                }
                Ok((!shared.vdd_add_cancelled(grant)).then_some(42))
            });
            assert_eq!(added, Ok(None));
        }
        state.finish_session(&shared.session_id);
        assert!(state.leftovers.take_over().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn vdd_exit_keeps_the_reported_deadline_if_the_add_finishes_during_listener_drain() {
        let (dir, state) = temp_worker_state("vdd-ack-drain");
        let creating = state.display_adds.reserve();
        let (reply, _) = state.handle_command(WorkerCommand::Shutdown {
            cause: HostStop::Disconnect,
        });
        assert!(matches!(
            reply,
            WorkerReply::Ack { ok: true, detail } if detail == SHUTDOWN_PENDING_VDD
        ));
        creating.confirm();
        let lines = crate::log_file::logged(|| {
            assert!(session::wait_for_display_cleanup(
                &state,
                PENDING_VDD_AT_EXIT,
                || {}
            ));
        });
        assert!(lines.iter().any(|s| s.contains("pendingVddClean")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn vdd_exit_allows_a_transient_lock_to_clear_without_forcing_a_removal() {
        let (dir, state) = temp_worker_state("vdd-transient-lock");
        let within = Duration::from_secs(3);
        let (checked, locked) = std::sync::mpsc::channel();
        let (removed, ids) = std::sync::mpsc::channel();
        let unlocked = Arc::new(AtomicBool::new(false));
        let gate = unlocked.clone();
        state.leftovers.remove_later(
            vec![(67, ())],
            move || {
                let ready = gate.load(Ordering::Acquire);
                if !ready {
                    let _ = checked.send(());
                }
                ready
            },
            move |id| removed.send(id).is_ok(),
        );
        locked.recv_timeout(within).unwrap();
        let grace = Duration::from_millis(20);
        let start = std::time::Instant::now();
        assert!(!session::wait_for_display_cleanup(&state, grace, || {}));
        assert!(start.elapsed() >= grace);
        assert!(ids.try_recv().is_err());
        assert!(session::wait_for_display_cleanup(&state, within, || {
            unlocked.store(true, Ordering::Release);
        }));
        assert_eq!(ids.try_recv(), Ok(67));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn console_shutdown_refuses_new_commands_while_the_viewer_is_draining() {
        let (dir, state) = temp_worker_state("watchdog-drain");
        let (_, cancelled) = live_session(&state, &sample_peer(), AuthMode::HostApprovalPopup);
        let (shutdown, _) = watch::channel(false);
        let stop = AtomicBool::new(false);
        let mut snapshot = None;
        assert!(answer_worker_command(
            &state,
            &shutdown,
            &stop,
            WorkerCommand::GetSnapshot,
            |body, _, _| {
                snapshot = Some(body);
                Ok(())
            },
        ));
        assert!(matches!(snapshot, Some(WorkerReply::Snapshot(s)) if s.active_session.is_some()));

        let mut clients = JoinSet::new();
        let (finish, draining) = oneshot::channel();
        clients.spawn(async move {
            let _ = draining.await;
        });
        tokio::join!(
            stop_console_clients(&state, &shutdown, &mut clients, HostStop::Restart),
            async {
                assert_eq!(cancelled.await.unwrap(), HostStop::Restart);
                let mut reply = None;
                assert!(answer_worker_command(
                    &state,
                    &shutdown,
                    &stop,
                    WorkerCommand::PrepareDisarm,
                    |body, _, _| {
                        reply = Some(body);
                        Ok(())
                    },
                ));
                assert!(matches!(reply, Some(WorkerReply::Error { .. })));
                assert!(!state.inner.lock().unwrap().disarm_pending);
                finish.send(()).unwrap();
            }
        );
        assert!(state.display_restores.wait(Duration::from_secs(3)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn shutdown_ack_survives_control_stop_when_the_pending_add_finishes() {
        let (dir, state) = temp_worker_state("shutdown-ack-race");
        let adding = state.display_adds.reserve();
        let (shutdown, _) = watch::channel(true);
        let stop = AtomicBool::new(false);
        let (sending, accepted) = std::sync::mpsc::channel();
        let (draining, stopped) = std::sync::mpsc::channel();
        let within = Duration::from_secs(3);
        thread::scope(|threads| {
            let worker = &state;
            let stop = &stop;
            threads.spawn(move || {
                accepted.recv_timeout(within).unwrap();
                adding.confirm();
                assert!(session::wait_for_display_cleanup(worker, within, || {
                    stop.store(true, Ordering::Release);
                    draining.send(()).unwrap();
                }));
            });
            let mut delivered = None;
            assert!(!answer_worker_command(
                &state,
                &shutdown,
                stop,
                WorkerCommand::Shutdown {
                    cause: HostStop::Restart
                },
                |body, cancel, left| {
                    sending.send(()).unwrap();
                    stopped.recv_timeout(within).unwrap();
                    assert!(!left.is_zero() && left <= Duration::from_secs(1));
                    if !cancel.load(Ordering::Acquire) {
                        delivered = Some(body);
                    }
                    Ok(())
                },
            ));
            assert!(matches!(
                delivered,
                Some(WorkerReply::Ack { ok: true, detail }) if detail == SHUTDOWN_PENDING_VDD
            ));
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn shutdown_ack_never_restarts_the_manager_or_pending_display_deadline() {
        let start = std::time::Instant::now();
        let tail = Duration::from_millis(100);
        let received = start + PENDING_VDD_AT_EXIT - tail;
        assert_eq!(shutdown_ack_left(received, Some(start), received), tail);
        assert!(shutdown_ack_left(received, Some(start), received + tail).is_zero());
        assert_eq!(
            shutdown_ack_left(start, None, start + Duration::from_millis(900)),
            tail
        );
    }

    #[test]
    fn shutdown_ack_revokes_the_session_without_waiting_for_a_blocked_mode_restore() {
        let (dir, state) = temp_worker_state("shutdown-mode-restore");
        let (_, mut cancel) = live_session(&state, &sample_peer(), AuthMode::UnattendedPin);
        let list = state
            .inner
            .lock()
            .unwrap()
            .active
            .as_ref()
            .unwrap()
            .temporary_vdd
            .clone();
        let modes = list.lock().unwrap().display.modes.clone();
        let busy = modes.lock().unwrap();
        let (reply, ack) = std::sync::mpsc::channel();
        let worker = state.clone();
        let command = thread::spawn(move || {
            let answer = worker.handle_command(WorkerCommand::Shutdown {
                cause: HostStop::Restart,
            });
            let _ = reply.send(answer);
        });
        let answer = ack.recv_timeout(Duration::from_secs(3));
        let waiting = state.display_restores.pending();
        drop(busy);
        command.join().unwrap();
        assert!(matches!(
            answer,
            Ok((WorkerReply::Ack { ok: true, .. }, true))
        ));
        assert_eq!(cancel.try_recv(), Ok(HostStop::Restart));
        assert_eq!(is_live(&state), (false, false));
        assert!(waiting);
        assert!(state.display_restores.wait(Duration::from_secs(3)));
        assert!(modes.lock().unwrap().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn shutdown_waits_for_a_replaced_sessions_vdd_handoff_outside_admission() {
        let (dir, state) = temp_worker_state("shutdown-handoff");
        let peer = sample_peer();
        let _live = live_session(&state, &peer, AuthMode::UnattendedPin);
        let slot = lose_connection(&state, &peer);
        let list = state
            .inner
            .lock()
            .unwrap()
            .active
            .as_ref()
            .unwrap()
            .temporary_vdd
            .clone();
        let (started, restoring) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let blocked = Mutex::new(blocked);
        let within = Duration::from_secs(5);
        let modes = tailnet_desk_capture::DisplayModeSession::mock_with(
            Duration::from_secs(60),
            move || {
                started.send(()).unwrap();
                blocked.lock().unwrap().recv_timeout(within).unwrap();
                Ok(())
            },
        );
        let target = tailnet_desk_protocol::DisplayModeOption {
            width: 1280,
            height: 720,
            refresh_hz: 60,
        };
        modes.set("m", 1, "a", target, |_| {}).unwrap();
        {
            let mut session = list.lock().unwrap();
            assert!(session.register(81));
            *session.display.modes.lock().unwrap() = Some(modes);
        }
        let worker = state.clone();
        let replacing = thread::spawn(move || worker.reserve_attempt(Some(&slot)));
        restoring.recv_timeout(within).unwrap();
        state.shutdown(HostStop::Disconnect);
        assert!(state.leftovers.take_over().is_empty());
        assert!(!session::wait_for_display_cleanup(
            &state,
            Duration::ZERO,
            || {}
        ));
        release.send(()).unwrap();
        assert!(state.display_restores.wait(within));
        assert_eq!(state.leftovers.take_over(), [(81, ())]);
        replacing.join().unwrap().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn vdd_removal_racing_takeover_returns_only_a_failed_still_owned_output() {
        let within = Duration::from_secs(5);
        for (removed, user_removed) in [(true, false), (false, false), (false, true)] {
            let (dir, state) = temp_worker_state("vdd-removal-transfer");
            let (started, removing) = std::sync::mpsc::channel();
            let (release, blocked) = std::sync::mpsc::channel();
            state.leftovers.remove_later(
                vec![(19, ())],
                || true,
                move |id| {
                    started.send(id).unwrap();
                    blocked.recv_timeout(within).unwrap();
                    removed
                },
            );
            assert_eq!(removing.recv_timeout(within), Ok(19));
            let (id, _) = live_session(&state, &sample_peer(), AuthMode::UnattendedPin);
            release.send(()).unwrap();
            assert!(state.leftovers.wait(within, || true));
            assert!(removing.try_recv().is_err());
            if user_removed {
                let inner = state.inner.lock().unwrap();
                let active = inner.active.as_ref().unwrap();
                active.temporary_vdd.lock().unwrap().forget(19);
            }
            state.finish_session(&id);
            let owed = state.leftovers.take_over();
            if removed || user_removed {
                assert!(owed.is_empty());
            } else {
                assert_eq!(owed, [(19, ())]);
            }
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn failed_vdd_removal_stays_queued_if_the_claiming_session_already_ended() {
        let (dir, state) = temp_worker_state("vdd-removal-close-first");
        let within = Duration::from_secs(5);
        let (started, removing) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let unlocked = Arc::new(AtomicBool::new(true));
        let ready = unlocked.clone();
        state.leftovers.remove_later(
            vec![(37, ())],
            move || ready.load(Ordering::Acquire),
            move |id| {
                started.send(id).unwrap();
                blocked.recv_timeout(within).unwrap();
                false
            },
        );
        assert_eq!(removing.recv_timeout(within), Ok(37));
        let (id, _) = live_session(&state, &sample_peer(), AuthMode::UnattendedPin);
        state.finish_session(&id);
        unlocked.store(false, Ordering::Release);
        release.send(()).unwrap();
        // Once the first removal returns, another viewer can inherit the same ID.
        assert!(!state.leftovers.wait(within, || false));
        assert_eq!(state.leftovers.take_over(), [(37, ())]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn late_vdd_add_stays_with_the_live_resume_ticket() {
        let (dir, state) = temp_worker_state("vdd-grace");
        let peer = sample_peer();
        let mut options = state.options();
        options.cleanup_temp_vdd_on_disconnect = true;
        state.set_options(options);
        let (shared, _cancel) = ticketed_session(
            &state,
            &peer,
            AuthMode::UnattendedPin,
            vec![EXT_SESSION_RESUME.into(), EXT_VIRTUAL_DISPLAY.into()],
        );
        shared
            .add_vdd_with(|_| {
                lose_connection(&state, &peer);
                Ok(Some(29))
            })
            .unwrap();
        {
            let inner = state.inner.lock().unwrap();
            let displays = &inner.resume.as_ref().unwrap().temporary_vdd;
            assert_eq!(displays.lock().unwrap().ids, [29]);
        }
        assert!(state.leftovers.take_over().is_empty());
        state.finish_session(&shared.session_id);
        assert_eq!(state.leftovers.take_over(), [(29, ())]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn late_vdd_add_follows_the_exact_replacing_attempt() {
        for accepted in [true, false] {
            let (dir, state) = temp_worker_state("vdd-replacement");
            let peer = sample_peer();
            let mut options = state.options();
            options.cleanup_temp_vdd_on_disconnect = true;
            state.set_options(options);
            let (shared, _cancel) = ticketed_session(
                &state,
                &peer,
                AuthMode::UnattendedPin,
                vec![EXT_SESSION_RESUME.into(), EXT_VIRTUAL_DISPLAY.into()],
            );
            let mut replacement = None;
            shared
                .add_vdd_with(|_| {
                    let slot = lose_connection(&state, &peer);
                    assert!(shared.add_vdd_with(|_| panic!("stale transport")).is_err());
                    replacement = Some(state.reserve_attempt(Some(&slot)).unwrap());
                    Ok(Some(53))
                })
                .unwrap();
            let id = replacement.unwrap();
            assert!(state.leftovers.take_over().is_empty());
            if accepted {
                let displays = TempVddList::default();
                let next = SessionShared::new(
                    id.clone(),
                    peer,
                    vec![],
                    false,
                    state.clone(),
                    displays.clone(),
                );
                state
                    .activate_new_session(
                        &id,
                        SettingsScope::Admin,
                        0,
                        next.summary(),
                        oneshot::channel().0,
                        displays.clone(),
                    )
                    .unwrap();
                assert_eq!(displays.lock().unwrap().ids, [53]);
                state.finish_session(&id);
            } else {
                state.release_attempt(&id);
            }
            assert_eq!(state.leftovers.take_over(), [(53, ())]);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn temporary_vdd_cleanup_queues_each_monitor_only_once_across_batches() {
        let (dir, state) = temp_worker_state("duplicate-vdd");
        // A concurrent disconnect can still be handing off its list on the control thread.
        let settled = session::wait_for_display_cleanup(&state, Duration::ZERO, || {
            state.clean_displays(vec![7, 7]);
        });
        assert!(!settled);
        state.clean_displays(vec![7, 8]);
        assert_eq!(state.leftovers.take_over(), [(7, ()), (8, ())]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_new_session_takes_over_displays_that_an_ended_one_left() {
        let (dir, state) = temp_worker_state("leftover-displays");
        let peer = sample_peer();
        let shown = || {
            let inner = state.inner.lock().unwrap();
            let list = inner.active.as_ref().unwrap().temporary_vdd.clone();
            drop(inner);
            let ids = list.lock().unwrap().ids.clone();
            ids
        };
        // The PC is locked, so the display of the ended session is still there.
        state.leftovers.remove_later(
            vec![(4_000_000_001, ())],
            || false,
            |_| panic!("removed under the new session"),
        );
        let _first = live_session(&state, &peer, AuthMode::UnattendedPin);
        assert_eq!(shown(), [4_000_000_001]);
        assert!(state.leftovers.take_over().is_empty());

        // One that the ended session was still creating arrives late.
        state.clean_displays(vec![4_000_000_002]);
        assert_eq!(shown(), [4_000_000_001, 4_000_000_002]);
        assert!(state.leftovers.take_over().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn accepted_reply_reports_the_settled_view_on_the_wire() {
        use tailnet_desk_protocol::{decode_pre_auth_wire_message, encode_wire_message};

        let (dir, state) = temp_worker_state("accepted-view");
        for (view_only, cap, expected) in [
            (false, false, "control"),
            (true, false, "viewOnly"),
            (true, true, "viewOnlyCap"),
            (false, true, "viewOnlyCap"),
        ] {
            let shared = SessionShared::new(
                "session".into(),
                sample_peer(),
                vec![],
                view_only,
                state.clone(),
                TempVddList::default(),
            )
            .with_access_limits(false, cap);
            let reply = accepted_reply(&shared, Some("ticket".into()), Some(123));
            let bytes = encode_wire_message(&reply).unwrap();
            let (decoded, _) = decode_pre_auth_wire_message(&bytes).unwrap();
            assert!(matches!(
                decoded,
                WireMessage::AuthResponse {
                    status: AuthStatus::Accepted,
                    session_id: Some(id),
                    retry_after_secs: None,
                    reason: Some(reason),
                    resume_token: Some(token),
                    remember_until_unix: Some(123),
                } if id == "session" && token == "ticket" && reason == expected
            ));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn control_code_keeps_the_viewers_view_only_choice_liftable() {
        let (dir, state) = temp_worker_state("code-view");
        let peer = sample_peer();
        let now = peer.verified_at_unix;
        for (code_view, expected) in [(false, "viewOnly"), (true, "viewOnlyCap")] {
            let issued = state
                .store
                .issue_one_time_code(1800, code_view, now)
                .unwrap();
            let verdict = state
                .verify_unattended(
                    &peer,
                    AuthMode::OneTimeCode,
                    &proof(Some(&issued.code), None),
                    true,
                    now,
                    DesktopKind::Default,
                    |_| true,
                    || false,
                )
                .unwrap();
            assert_eq!(verdict.status, AuthStatus::Accepted);
            assert!(verdict.view_only);
            assert_eq!(verdict.view_only_cap, code_view);
            let _console = session::control_console(&state);
            let mut shared = SessionShared::new(
                state.reserve_attempt(None).unwrap(),
                peer.clone(),
                vec![],
                verdict.view_only,
                state.clone(),
                TempVddList::default(),
            )
            .with_access_limits(true, verdict.view_only_cap)
            .with_auth_context(AuthMode::OneTimeCode, false);
            shared.scope_held = state
                .activate_new_session_for_peer(
                    &shared.session_id,
                    SettingsScope::Admin,
                    0,
                    peer.clone(),
                    AdmissionTags::Verified,
                    AuthMode::OneTimeCode,
                    DesktopKind::Default,
                    shared.summary(),
                    oneshot::channel().0,
                    shared.temporary_vdd.clone(),
                    shared.codec.clone(),
                )
                .unwrap();
            assert!(matches!(
                accepted_reply(&shared, None, None),
                WireMessage::AuthResponse { reason: Some(reason), .. } if reason == expected
            ));
            assert_eq!(shared.set_view_only(false), !code_view);
            assert_eq!(shared.is_view_only(), code_view);
            assert!(!shared.scope_held());
            state.finish_session(&shared.session_id);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn resume_tells_a_chosen_view_only_from_a_granted_one() {
        for cap in [false, true] {
            let (dir, state) = temp_worker_state("view-cap");
            let peer = sample_peer();
            let (_id, _cancelled) = live_session(&state, &peer, AuthMode::OneTimeCode);
            {
                let mut inner = state.inner.lock().unwrap();
                let ticket = inner.resume.as_mut().unwrap();
                ticket.view_only = true;
                ticket.view_only_cap = cap;
            }
            let slot = lose_connection(&state, &peer);
            let (current, restored_cap) = state.resume_view(&slot);
            assert_eq!((current, restored_cap), (true, cap));
            let shared = SessionShared::new(
                slot.session_id.clone(),
                peer.clone(),
                vec![],
                current,
                state.clone(),
                TempVddList::default(),
            )
            .with_access_limits(true, restored_cap);
            let expected = if cap { "viewOnlyCap" } else { "viewOnly" };
            assert!(matches!(
                accepted_reply(&shared, Some("rotated".into()), None),
                WireMessage::AuthResponse { reason: Some(reason), .. } if reason == expected
            ));
            let mut stale = slot.clone();
            stale.marker = Arc::new(());
            assert_eq!(state.resume_view(&stale), (false, false));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_view_change_that_was_lost_with_the_connection_does_not_end_the_session() {
        // What the viewer asks for, what this host last knew, and whether it is accepted.
        for (asked, known, accepted) in [
            (false, false, true),
            (true, false, true),
            (true, true, true),
            // The caller settles on the stricter view first. Control is never handed out here.
            (false, true, false),
        ] {
            let (dir, state) = temp_worker_state("lost-view");
            let peer = sample_peer();
            let (id, _cancelled) = live_session(&state, &peer, AuthMode::UnattendedPin);
            let token = state
                .issue_resume_ticket(
                    &id,
                    &peer,
                    0,
                    known,
                    vec![EXT_SESSION_RESUME.to_owned()],
                    vec![],
                    Default::default(),
                    &[],
                    TempVddList::default(),
                    DeviceSession::default(),
                )
                .unwrap();
            let slot = lose_connection(&state, &peer);
            assert_eq!(state.resume_view(&slot), (known, false));
            let (ok, ..) = state
                .consume_resume_ticket(
                    &slot,
                    &peer,
                    asked,
                    &[EXT_SESSION_RESUME.to_owned()],
                    &[],
                    &[],
                    (DesktopKind::Default, SettingsScope::active_console()),
                    Some(&token),
                    true,
                )
                .unwrap();
            assert_eq!(ok, accepted, "asked={asked} known={known}");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn the_secure_screen_turns_away_before_anything_is_used_up() {
        use tailnet_desk_protocol::LocalSettingsAuth;
        let (dir, state) = temp_worker_state("secure-screen");
        let peer = sample_peer();
        let now = peer.verified_at_unix;
        state.inner.lock().unwrap().options.allow_uac_control = true;
        let refuses =
            |desktop, mode| state.secure_screen_refuses(&peer, desktop, mode, false, false);
        let modes = [AuthMode::UnattendedPin, AuthMode::OneTimeCode];
        assert!(modes.iter().all(|&m| !refuses(DesktopKind::Winlogon, m)));
        assert!(state.secure_screen_refuses(
            &peer,
            DesktopKind::Winlogon,
            AuthMode::UnattendedPin,
            false,
            true
        ));
        state
            .store
            .save_settings_protection(
                0,
                RemoteSettingsAccess::TrustedOnly,
                LocalSettingsAuth::Off,
                false,
            )
            .unwrap();
        assert!(modes.iter().all(|&m| refuses(DesktopKind::Winlogon, m)));
        assert!(modes.iter().all(|&m| !refuses(DesktopKind::Default, m)));
        set_rule(&state, &peer, PeerInboundPolicy::Trusted);
        assert!(!refuses(DesktopKind::Winlogon, AuthMode::UnattendedPin));
        assert!(refuses(DesktopKind::Winlogon, AuthMode::OneTimeCode));

        // A view-only code is recognized there, and still works afterwards.
        let code = state.store.issue_one_time_code(1800, true, now).unwrap();
        for (desktop, kept) in [(DesktopKind::Winlogon, true), (DesktopKind::Default, false)] {
            let verdict = state
                .verify_unattended(
                    &peer,
                    AuthMode::OneTimeCode,
                    &proof(Some(&code.code), None),
                    false,
                    now,
                    desktop,
                    |_| true,
                    || false,
                )
                .unwrap();
            assert_eq!(verdict.status, AuthStatus::Accepted);
            assert_eq!(verdict.code_kept, kept);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_otp_policy_gives_secure_screens_only_to_a_session_with_a_verified_otp() {
        use tailnet_desk_protocol::LocalSettingsAuth;
        let (dir, state) = temp_worker_state("uac-otp");
        let peer = sample_peer();
        let store = &state.store;
        state.inner.lock().unwrap().options.allow_uac_control = true;
        set_rule(&state, &peer, PeerInboundPolicy::Trusted);
        store.import_secret(SETUP_KEY).unwrap();
        let protect = |revision, remote| {
            store
                .save_settings_protection(revision, remote, LocalSettingsAuth::Off, false)
                .unwrap();
        };
        let modes = [
            AuthMode::UnattendedPin,
            AuthMode::RememberedDevice,
            AuthMode::HostApprovalPopup,
            AuthMode::TotpOnly,
        ];
        let allows = |mode, otp, view_only| {
            let (network, id) = (&peer.tailnet_name, &peer.peer_id);
            state.session_allows_uac(network, id, Some(mode), otp, view_only)
        };

        // The other policies do not ask for an OTP.
        assert!(modes.iter().all(|&m| allows(m, false, false)));
        protect(0, RemoteSettingsAccess::TrustedOnly);
        assert!(modes.iter().all(|&m| allows(m, false, false)));

        protect(1, RemoteSettingsAccess::TrustedWithOtp);
        for mode in modes {
            assert!(!allows(mode, false, false), "{mode:?} without an OTP");
            assert!(allows(mode, true, false), "{mode:?} with an OTP");
            assert!(!allows(mode, true, true), "viewing never gets control");
            let refused =
                |otp| state.secure_screen_refuses(&peer, DesktopKind::Winlogon, mode, otp, false);
            assert!(refused(false) && !refused(true));
        }
        assert!(!allows(AuthMode::OneTimeCode, true, false));
        set_rule(&state, &peer, PeerInboundPolicy::Default);
        assert!(modes.iter().all(|&m| !allows(m, true, false)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_code_that_is_not_used_up_does_not_clear_earlier_failures() {
        let (dir, state) = temp_worker_state("kept-code-limit");
        let peer = sample_peer();
        let now = peer.verified_at_unix;
        let code = state.store.issue_one_time_code(1800, true, now).unwrap();
        let attempt = |code: &str| {
            let verdict = state
                .verify_unattended(
                    &peer,
                    AuthMode::OneTimeCode,
                    &proof(Some(code), None),
                    false,
                    now,
                    DesktopKind::Winlogon,
                    |_| true,
                    || false,
                )
                .unwrap();
            verdict.status
        };
        for _ in 0..4 {
            assert_eq!(attempt("wrong"), AuthStatus::Rejected);
        }
        assert_eq!(attempt(&code.code), AuthStatus::Accepted);
        assert_eq!(attempt("wrong"), AuthStatus::RateLimited);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_lock_during_the_sign_in_uses_up_neither_a_code_nor_an_otp() {
        use AuthStatus::Accepted;
        let (dir, state) = temp_worker_state("locked-meanwhile");
        let mut peer = sample_peer();
        peer.verified_at_unix = 59;
        state
            .store
            .save_pin(&PinCredential::from_pin("849271").unwrap())
            .unwrap();
        assert!(state.reload_pin());
        state.store.import_secret(SETUP_KEY).unwrap();
        let code = state.store.issue_one_time_code(1800, false, 59).unwrap();
        let sign_in = |mode, token: Option<&str>, otp: Option<&str>, desktop, locked: bool| {
            let proof = proof(token, otp);
            state
                .verify_unattended(&peer, mode, &proof, false, 59, desktop, |_| true, || locked)
                .map(|verdict| verdict.status)
        };
        let set_mode = |mode| state.store.set_unattended_auth_mode(mode).unwrap();
        let lost = || Err(CHANGED_MEANWHILE.to_owned());
        let (pin, otp) = (Some("849271"), Some("287082"));
        let (normal, secure) = (DesktopKind::Default, DesktopKind::Winlogon);

        // A PIN alone is not used up.
        set_mode(UnattendedAuthMode::PinOnly);
        let by_pin = AuthMode::UnattendedPin;
        assert_eq!(sign_in(by_pin, pin, None, normal, true), Ok(Accepted));

        set_mode(UnattendedAuthMode::PinAndTotp);
        // More often than the limit for wrong ones.
        for _ in 0..6 {
            assert_eq!(sign_in(by_pin, pin, otp, normal, true), lost());
            assert_eq!(sign_in(by_pin, Some("849270"), otp, normal, true), lost());
            let by_code = AuthMode::OneTimeCode;
            assert_eq!(
                sign_in(by_code, Some(&code.code), None, normal, true),
                lost()
            );
        }
        assert_eq!(sign_in(by_pin, pin, otp, normal, false), Ok(Accepted));
        // The sign-in started at the lock screen and was meant for it.
        let used = sign_in(AuthMode::OneTimeCode, Some(&code.code), None, secure, true);
        assert_eq!(used, Ok(Accepted));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_resume_ticket_opens_the_first_sign_in_screen_only_if_that_is_allowed() {
        for allowed in [false, true] {
            let (dir, state) = temp_worker_state("resume-prelogin");
            let mut opts = state.options();
            opts.allow_uac_control = true;
            state.set_options(opts);
            let peer = sample_peer();
            let (id, _cancelled) = live_session(&state, &peer, AuthMode::UnattendedPin);
            let base = [EXT_SESSION_RESUME.to_owned()];
            let token = state
                .issue_resume_ticket_with_auth(
                    &id,
                    &peer,
                    0,
                    AuthMode::UnattendedPin,
                    false,
                    false,
                    base.to_vec(),
                    vec![],
                    Default::default(),
                    &[],
                    TempVddList::default(),
                    DeviceSession::default(),
                )
                .unwrap();
            let slot = lose_connection(&state, &peer);
            assert!(slot.scope == SettingsScope::Admin);
            let resume = |console| {
                let answer = state.consume_resume_ticket(
                    &slot,
                    &peer,
                    false,
                    &base,
                    &[],
                    &[],
                    (DesktopKind::Winlogon, console),
                    Some(&token),
                    allowed,
                );
                answer.map(|(ok, ..)| ok)
            };
            // Nobody has signed in since the PC started, or Windows does not say who.
            let answer = resume(None);
            if allowed {
                assert_eq!(answer, Ok(true));
            } else {
                assert_eq!(answer, Err("Console temporarily unavailable".into()));
                // It was the lock screen, and the ticket is still there.
                assert_eq!(resume(Some(SettingsScope::Console([1; 32]))), Ok(true));
            }
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_change_of_screen_or_account_during_the_pin_check_is_no_failed_sign_in() {
        use AuthStatus::{Accepted, RateLimited, Rejected};
        let (dir, state) = temp_worker_state("pin-changed-meanwhile");
        let peer = sample_peer();
        let now = peer.verified_at_unix;
        state
            .store
            .save_pin(&PinCredential::from_pin("849271").unwrap())
            .unwrap();
        assert!(state.reload_pin());
        // `looks`: how often the screen and the account still are what they were.
        let sign_in = |pin: &str, looks: usize| {
            let seen = std::cell::Cell::new(0);
            state
                .verify_unattended(
                    &peer,
                    AuthMode::UnattendedPin,
                    &proof(Some(pin), None),
                    false,
                    now,
                    DesktopKind::Default,
                    |_| seen.replace(seen.get() + 1) < looks,
                    || false,
                )
                .map(|verdict| verdict.status)
        };
        let changed = || Err(CHANGED_MEANWHILE.to_owned());
        *state.limiter.lock().unwrap() = AuthRateLimiter::new(2, 600, 900);
        // More often than the limit for wrong ones. The answer is the same for a wrong PIN.
        for looks in 0..3 {
            assert_eq!(sign_in("849271", looks), changed(), "right, {looks}");
        }
        for looks in 0..2 {
            assert_eq!(sign_in("849270", looks), changed(), "wrong, {looks}");
        }
        assert_eq!(sign_in("849270", 9), Ok(Rejected));
        assert_eq!(sign_in("849271", 1), changed(), "clears no failures either");
        assert_eq!(sign_in("849270", 9), Ok(RateLimited));
        assert_eq!(sign_in("849271", 9), Ok(RateLimited));
        *state.limiter.lock().unwrap() = AuthRateLimiter::new(5, 600, 900);
        assert_eq!(sign_in("849271", 9), Ok(Accepted));

        // The settings were loaded again after the check began.
        let version = state.inner.lock().unwrap().pin_generation;
        assert!(state.reload_pin());
        let check = |pin, version| state.verify_current_pin(pin, version, |_| true).unwrap();
        assert_eq!(check("849271", version), PinCheck::Changed);
        assert_eq!(check("849271", version + 1), PinCheck::Right);
        // A PIN that was replaced is a wrong one, even before the worker hears of it.
        state
            .store
            .save_pin(&PinCredential::from_pin("135790").unwrap())
            .unwrap();
        assert_eq!(check("849271", version + 1), PinCheck::Wrong);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_a_wrong_proof_counts_as_a_failed_sign_in() {
        use AuthStatus::{Accepted, RateLimited, Rejected};
        for (status, policy, screen, expired, expected) in [
            (Accepted, true, true, false, SignIn::Accepted),
            (Accepted, true, false, false, SignIn::ScreenUnavailable),
            (Accepted, true, true, true, SignIn::PeerExpired),
            (Accepted, false, false, false, SignIn::PolicyDenied),
            (Rejected, true, false, true, SignIn::Refused("authFailed")),
            (
                RateLimited,
                true,
                true,
                false,
                SignIn::Refused("rateLimited"),
            ),
            (Rejected, false, true, false, SignIn::PolicyDenied),
        ] {
            assert_eq!(settle_sign_in(status, policy, screen, expired), expected);
        }

        let (dir, state) = temp_worker_state("sign-in-data");
        let peer = sample_peer();
        let now = peer.verified_at_unix;
        let code = state.store.issue_one_time_code(1800, false, now).unwrap();
        let sign_in = |code: &str, now| {
            state
                .verify_unattended(
                    &peer,
                    AuthMode::OneTimeCode,
                    &proof(Some(code), None),
                    false,
                    now,
                    DesktopKind::Default,
                    |_| true,
                    || false,
                )
                .map(|verdict| verdict.status)
        };
        assert_eq!(
            sign_in(&code.code, now + peer.ttl_secs),
            Err(PEER_EXPIRED.into())
        );
        let file = dir.join("totp-otc.bin");
        let stored = std::fs::read(&file).unwrap();
        std::fs::write(&file, b"damaged").unwrap();
        // Neither counts against the peer, however often it happens.
        for _ in 0..20 {
            assert_eq!(
                sign_in(&code.code, now),
                Err(SIGN_IN_DATA_UNAVAILABLE.into())
            );
        }
        std::fs::write(&file, stored).unwrap();
        assert_eq!(sign_in(&code.code, now), Ok(Accepted));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_code_opens_the_sign_in_screen_only_for_its_owner() {
        use SettingsScope::Admin;
        let (dir, state) = temp_worker_state("code-owner");
        let store = &state.store;
        let alice = SettingsScope::Console([1; 32]);
        let console = store::simulated::Service::start(None);
        let now = sample_peer().verified_at_unix;
        let owner = |scope: SettingsScope| {
            let code = scope
                .with_request(|| store.issue_one_time_code(1800, false, now))
                .unwrap();
            // Alice signs in after the viewer saw the sign-in screen.
            console.switch(Some(alice));
            store
                .verify_unattended_credentials(
                    AuthMode::OneTimeCode,
                    true,
                    Some(&code.code),
                    None,
                    now,
                    false,
                    |_| false,
                )
                .unwrap()
                .unwrap()
                .owner
        };
        assert!(code_scope(None, owner(alice), true) == Some(alice));
        assert!(code_scope(None, owner(Admin), true) == Some(Admin));
        assert!(code_scope(None, owner(Admin), false).is_none());
        assert!(code_scope(Some(alice), owner(Admin), true) == Some(alice));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_users_settings_do_not_block_the_sign_in_screen_or_other_accounts() {
        use tailnet_desk_protocol::LocalSettingsAuth;
        use UnattendedAuthMode::*;
        let (dir, state) = temp_worker_state("foreign-owner");
        let store = &state.store;
        let (alice, bob) = (
            SettingsScope::Console([1; 32]),
            SettingsScope::Console([2; 32]),
        );
        let console = store::simulated::Service::start(Some(alice));
        set_rule(&state, &sample_peer(), PeerInboundPolicy::Trusted);
        alice.with_request(|| {
            store.import_secret(SETUP_KEY).unwrap();
            store
                .save_settings_protection(
                    0,
                    RemoteSettingsAccess::TrustedOnly,
                    LocalSettingsAuth::Off,
                    false,
                )
                .unwrap();
        });
        let uac = |peer: &str| {
            WorkerState::session_allows_uac_with_policy(
                store,
                "office.ts.net",
                peer,
                Some(AuthMode::UnattendedPin),
                false,
                false,
                true,
            )
        };
        for active in [Some(alice), Some(bob), None] {
            console.switch(active);
            assert!(uac("node-viewer"), "a trusted PC keeps UAC control");
            assert!(!uac("node-other"), "the policy still applies to the others");
            for mode in [PinOnly, PinAndTotp, TotpOnly] {
                alice.with_request(|| store.set_unattended_auth_mode(mode).unwrap());
                let offer = UnattendedOffer::load(store, true, true, 59);
                assert_eq!(offer.pin, mode != TotpOnly);
                assert_eq!(offer.totp_required_with_pin, mode == PinAndTotp);
                assert_eq!(offer.totp_only, mode == TotpOnly && active == Some(alice));
                let status = store.totp_status().unwrap();
                assert!(state
                    .check_auth_policy(AuthMode::UnattendedPin, Some(&status))
                    .is_ok());
                assert_eq!(
                    state
                        .check_auth_policy(AuthMode::TotpOnly, Some(&status))
                        .is_ok(),
                    active == Some(alice)
                );
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn otp_hello_never_advertises_unnegotiated_or_unavailable_modes() {
        use UnattendedAuthMode::*;
        let (dir, state) = temp_worker_state("otp-hello");
        let extra = [EXT_GHOST_POINTER.to_owned(), EXT_AUTH_TOTP_OTC.to_owned()];
        let (base, negotiated) = negotiate_host_hello_extensions(&extra, &extra, &[], false);
        assert!(base.is_empty());
        assert_eq!(negotiated, extra);
        state.store.import_secret(SETUP_KEY).unwrap();
        state.store.issue_one_time_code(1800, true, 59).unwrap();
        for mode in [PinOnly, PinAndTotp, TotpOnly] {
            state.store.set_unattended_auth_mode(mode).unwrap();
            for (allowed, negotiated) in [(true, true), (true, false), (false, true)] {
                let offer = UnattendedOffer::load(&state.store, allowed, negotiated, 59);
                let mut modes = vec![AuthMode::HostApprovalPopup, AuthMode::UnattendedPin];
                offer.apply(&mut modes);
                assert_eq!(
                    modes.contains(&AuthMode::UnattendedPin),
                    allowed && (mode == PinOnly || (negotiated && mode == PinAndTotp))
                );
                assert_eq!(
                    offer.totp_required_with_pin,
                    allowed && negotiated && mode == PinAndTotp
                );
                assert_eq!(
                    modes.contains(&AuthMode::TotpOnly),
                    allowed && negotiated && mode == TotpOnly
                );
                assert_eq!(
                    modes.contains(&AuthMode::OneTimeCode),
                    allowed && negotiated
                );
                assert_eq!(offer.one_time_code_active, allowed && negotiated);
            }
        }
        assert!(!UnattendedOffer::load(&state.store, true, true, 1859).one_time_code_active);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pin_and_totp_counts_missing_extension_and_missing_code_before_allowing_both() {
        let (dir, state) = temp_worker_state("pin-and-totp");
        let mut peer = sample_peer();
        peer.verified_at_unix = 59;
        state
            .store
            .save_pin(&PinCredential::from_pin("849271").unwrap())
            .unwrap();
        assert!(state.reload_pin());
        state.store.import_secret(SETUP_KEY).unwrap();
        state
            .store
            .set_unattended_auth_mode(UnattendedAuthMode::PinAndTotp)
            .unwrap();
        let verify = |p: &AuthProof| {
            state.verify_unattended(
                &peer,
                AuthMode::UnattendedPin,
                p,
                false,
                59,
                DesktopKind::Default,
                |scope| scope == SettingsScope::LocalUser,
                || false,
            )
        };
        let unreadable = |p: &AuthProof| verify(p).err();
        let verify = |p: &AuthProof| verify(p).unwrap();
        let correct = proof(Some("849271"), Some("287082"));
        let mut legacy = proof(Some("849271"), Some("287082"));
        legacy.otp_negotiated = false;
        *state.limiter.lock().unwrap() = AuthRateLimiter::new(2, 600, 900);
        assert_eq!(verify(&legacy).status, AuthStatus::Rejected);
        let blocked = verify(&proof(Some("849271"), None));
        assert_eq!(blocked.status, AuthStatus::RateLimited);
        assert_eq!(blocked.retry_after, Some(900));
        assert_eq!(verify(&correct).status, AuthStatus::RateLimited);
        *state.limiter.lock().unwrap() = AuthRateLimiter::new(5, 600, 900);
        assert_eq!(
            verify(&proof(Some("849270"), Some("287082"))).status,
            AuthStatus::Rejected
        );
        assert_eq!(
            verify(&proof(Some("849271"), Some("000000"))).status,
            AuthStatus::Rejected
        );
        assert_eq!(verify(&correct).status, AuthStatus::Accepted);
        assert_eq!(verify(&correct).status, AuthStatus::Rejected);
        state
            .store
            .set_unattended_auth_mode(UnattendedAuthMode::TotpOnly)
            .unwrap();
        assert_eq!(
            verify(&proof(Some("849271"), None)).status,
            AuthStatus::Rejected
        );
        std::fs::write(dir.join("totp-otc.bin"), b"corrupt").unwrap();
        assert_eq!(
            unreadable(&proof(Some("849271"), None)).as_deref(),
            Some(SIGN_IN_DATA_UNAVAILABLE)
        );
        assert!(!UnattendedOffer::load(&state.store, true, true, 59).pin);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn totp_only_accepts_both_fields_without_a_pin_and_shares_lockout_with_otc() {
        let (dir, state) = temp_worker_state("totp-no-pin");
        let mut peer = sample_peer();
        peer.verified_at_unix = 59;
        state.store.import_secret(SETUP_KEY).unwrap();
        state
            .store
            .set_unattended_auth_mode(UnattendedAuthMode::TotpOnly)
            .unwrap();
        let verify = |p: AuthProof, mode, now| {
            state
                .verify_unattended(
                    &peer,
                    mode,
                    &p,
                    false,
                    now,
                    DesktopKind::Default,
                    |_| panic!("OTP modes must not use a PIN"),
                    || false,
                )
                .unwrap()
        };
        assert!(!state.has_pin());
        assert_eq!(
            verify(proof(None, Some("287082")), AuthMode::TotpOnly, 59).status,
            AuthStatus::Accepted
        );
        assert_eq!(
            verify(proof(Some("359152"), None), AuthMode::TotpOnly, 60).status,
            AuthStatus::Accepted
        );
        *state.limiter.lock().unwrap() = AuthRateLimiter::new(2, 600, 900);
        assert_eq!(
            verify(proof(Some("359152"), None), AuthMode::TotpOnly, 60).status,
            AuthStatus::Rejected
        );
        assert_eq!(
            verify(proof(Some("bad"), None), AuthMode::OneTimeCode, 60).status,
            AuthStatus::RateLimited
        );
        let issued = state.store.issue_one_time_code(1800, true, 60).unwrap();
        let otc = || proof(Some(&issued.code), None);
        assert_eq!(
            verify(otc(), AuthMode::OneTimeCode, 60).status,
            AuthStatus::RateLimited
        );
        assert_eq!(state.store.list_active_codes(60).unwrap().len(), 1);
        *state.limiter.lock().unwrap() = AuthRateLimiter::new(5, 600, 900);
        let mut unnegotiated = otc();
        unnegotiated.otp_negotiated = false;
        assert_eq!(
            verify(unnegotiated, AuthMode::OneTimeCode, 60).status,
            AuthStatus::Rejected
        );
        let accepted = verify(otc(), AuthMode::OneTimeCode, 60);
        assert_eq!(accepted.status, AuthStatus::Accepted);
        assert!(accepted.view_only);
        assert_eq!(
            verify(otc(), AuthMode::OneTimeCode, 60).status,
            AuthStatus::Rejected
        );
        assert!(state.store.list_active_codes(60).unwrap().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn peer_view_only_withdraws_pending_control_before_a_late_approval() {
        let (dir, state) = temp_worker_state("pending-control-cap");
        let peer = sample_peer();
        let second_peer = policy_peer("peer-second", 10);
        let other = policy_peer("other", 9);
        let (first, mut first_rx) = state.create_approval(&peer, true, false).unwrap();
        let (second, mut second_rx) = state.create_approval(&second_peer, true, false).unwrap();
        let (unrelated, mut other_rx) = state.create_approval(&other, false, false).unwrap();
        for p in [&peer, &second_peer] {
            state
                .store
                .set_peer_view_only(
                    &p.tailnet_name,
                    &p.peer_id,
                    &p.host_name,
                    &p.tailscale_ip.to_string(),
                    true,
                )
                .unwrap();
        }

        // The persisted cap already applies, even before its command arrives.
        assert!(!state.respond_approval(&first.request_id, true, true));
        assert_eq!(first_rx.try_recv(), Ok(ApprovalReply::ControlWithdrawn));
        assert!(state.create_approval(&peer, true, false).is_err());
        // A view-only request from the capped peer still succeeds and survives enforcement.
        let (view, mut view_rx) = state.create_approval(&peer, false, true).unwrap();
        let enforce = |network: &str, peer_id: &str| {
            state.handle_command(WorkerCommand::EnforcePeerViewOnly {
                network: network.into(),
                peer_id: peer_id.into(),
            })
        };
        enforce("elsewhere.ts.net", &second_peer.peer_id);
        assert!(second_rx.try_recv().is_err());
        enforce(&second_peer.tailnet_name, &second_peer.peer_id);
        assert_eq!(second_rx.try_recv(), Ok(ApprovalReply::ControlWithdrawn));
        assert!(!state.respond_approval(&second.request_id, true, true));
        enforce(&peer.tailnet_name, &peer.peer_id);
        assert!(state.respond_approval(&view.request_id, true, false));
        assert!(state.respond_approval(&unrelated.request_id, true, false));
        for reply in [&mut view_rx, &mut other_rx] {
            assert_eq!(
                reply.try_recv(),
                Ok(ApprovalReply::Decided(ApprovalDecision::Once))
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_view_only_evicts_only_the_matching_control_session_and_logs_its_end_once() {
        let (dir, state) = temp_worker_state("peer-cap");
        let peer = sample_peer();
        let (id, mut cancelled) = live_session(&state, &peer, AuthMode::UnattendedPin);
        let enforce = |network: &str, peer_id: &str| {
            state.handle_command(WorkerCommand::EnforcePeerViewOnly {
                network: network.into(),
                peer_id: peer_id.into(),
            })
        };
        enforce("elsewhere.ts.net", &peer.peer_id);
        enforce(&peer.tailnet_name, "other");
        assert_eq!(is_live(&state), (true, true));
        state
            .inner
            .lock()
            .unwrap()
            .active
            .as_mut()
            .unwrap()
            .summary
            .view_only = true;
        enforce(&peer.tailnet_name, &peer.peer_id);
        assert!(cancelled.try_recv().is_err());
        state
            .inner
            .lock()
            .unwrap()
            .active
            .as_mut()
            .unwrap()
            .summary
            .view_only = false;
        enforce(&peer.tailnet_name, &peer.peer_id);
        assert_eq!(cancelled.try_recv(), Ok(HostStop::Disconnect));
        assert_eq!(is_live(&state), (false, false));
        state.finish_session(&id);
        let events = state.store.read_security_log(now_unix()).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event, "sessionEnded");
        assert_eq!(events[1].event, "sessionAccepted");
        assert!(events
            .iter()
            .all(|e| e.session_id.as_deref() == Some(id.as_str())));
        assert!(events
            .iter()
            .all(|e| e.bucket == Access && e.peer_id == peer.peer_id));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn shutdown_blocks_approvals_and_new_tickets_before_the_disconnect_is_sent() {
        let (dir, state) = temp_worker_state("shutdown-admission");
        let peer = sample_peer();
        let (shared, _cancel) = ticketed_session(
            &state,
            &peer,
            AuthMode::HostApprovalPopup,
            vec![EXT_SESSION_RESUME.into()],
        );
        let (pending, _reply) = state.create_approval(&peer, false, false).unwrap();
        state.close_admission();
        assert!(!state.respond_approval(&pending.request_id, true, false));
        assert!(state.create_approval(&peer, false, false).is_err());
        assert!(state
            .enter_resume_grace_with_desktop(
                &shared.session_id,
                DesktopKind::Default,
                Instant::now(),
            )
            .is_none());
        assert!(state
            .issue_resume_ticket(
                &shared.session_id,
                &peer,
                0,
                false,
                vec![EXT_SESSION_RESUME.into()],
                vec![],
                shared.codec.resume_handle(),
                &[],
                shared.temporary_vdd.clone(),
                DeviceSession::default(),
            )
            .is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn shutdown_blocks_resume_on_both_sides_of_ticket_redemption() {
        for redeemed in [false, true] {
            let (dir, state) = temp_worker_state("shutdown-resume");
            let peer = sample_peer();
            let extensions = vec![EXT_SESSION_RESUME.to_owned()];
            let (shared, _cancel) = ticketed_session(
                &state,
                &peer,
                AuthMode::HostApprovalPopup,
                extensions.clone(),
            );
            let proof = state
                .issue_resume_ticket(
                    &shared.session_id,
                    &peer,
                    0,
                    false,
                    extensions.clone(),
                    vec![],
                    shared.codec.resume_handle(),
                    &[],
                    shared.temporary_vdd.clone(),
                    DeviceSession::default(),
                )
                .unwrap();
            let slot = lose_connection(&state, &peer);
            if !redeemed {
                state.close_admission();
                assert!(state.offer_resume(&peer).is_err());
            }
            let result = state.consume_resume_ticket(
                &slot,
                &peer,
                false,
                &extensions,
                &[],
                &[],
                (DesktopKind::Default, None),
                Some(&proof),
                false,
            );
            if redeemed {
                let (ok, list, ..) = result.unwrap();
                assert!(ok);
                state.close_admission();
                assert!(state
                    .activate_resumed_session(
                        SettingsScope::Admin,
                        shared.summary(),
                        oneshot::channel().0,
                        list,
                        0,
                    )
                    .is_err());
            } else {
                assert!(matches!(result, Err(e) if e == "Worker stopping"));
                assert!(state.resume_fits(&slot, &extensions, &[], &[]));
            }
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn pending_disarm_prevents_replacement_and_resume_without_evicting_live_session() {
        let (dir, state) = temp_worker_state("disarm");
        let peer = sample_peer();
        let (id, mut cancelled) = live_session(&state, &peer, AuthMode::OneTimeCode);
        let (reply, exit) = state.handle_command(WorkerCommand::PrepareDisarm);
        assert!(
            !exit
                && matches!(
                    reply,
                    WorkerReply::Snapshot(s) if s.active_session.is_some()
                )
        );
        assert!(cancelled.try_recv().is_err());
        assert!(state
            .enter_resume_grace_with_desktop(&id, DesktopKind::Default, Instant::now())
            .is_none());
        state.finish_session(&id);
        assert!(state.reserve_attempt(None).is_err());
        assert!(state.offer_resume(&peer).is_err());
        assert!(state.create_approval(&peer, false, false).is_err());
        let mut options = state.options();
        options.host_disarm_at_unix = Some(now_unix() + 300);
        state.set_options(options);
        assert!(state.reserve_attempt(None).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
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
            let selected = negotiate_extra(&negotiate_extensions(&offered), &extra, &[], false);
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
    fn service_negotiates_edge_snap_only_when_offered_as_an_extra() {
        let request = [EXT_SUPPRESS_EDGE_SNAP.to_owned()];
        let legacy = [EXT_REMEMBER_DEVICE.to_owned()];
        let (base, extra) = negotiate_host_hello_extensions(&request, &legacy, &[], false);
        assert!(base.is_empty());
        assert_eq!(extra, legacy);

        let (base, extra) = negotiate_host_hello_extensions(&[], &request, &[], false);
        assert!(base.is_empty());
        assert_eq!(extra, request);
        assert!(!tailnet_desk_protocol::is_resume_extensions_compatible(
            &base,
            &extra,
            &base,
            &[]
        ));
    }

    #[test]
    fn service_negotiates_host_cursor_state_extra_extension_and_omits_for_v110() {
        use tailnet_desk_protocol::EXT_HOST_CURSOR_STATE;

        assert!(SUPPORTED_EXTRA_EXTENSIONS.len() <= 16);
        assert!(
            SUPPORTED_EXTRA_EXTENSIONS.contains(&EXT_HOST_CURSOR_STATE),
            "service host must advertise EXT_HOST_CURSOR_STATE in SUPPORTED_EXTRA_EXTENSIONS"
        );
        assert!(
            !SUPPORTED_EXTENSIONS.contains(&EXT_HOST_CURSOR_STATE),
            "EXT_HOST_CURSOR_STATE must remain extra-only (never base extensions)"
        );

        let v12_base = vec![
            EXT_DESKTOP_STATE.to_owned(),
            EXT_MULTI_MONITOR_STREAM.to_owned(),
        ];
        let v12_extra = vec![EXT_HOST_CURSOR_STATE.to_owned()];
        let (sel_v12, extra_v12) =
            negotiate_host_hello_extensions(&v12_base, &v12_extra, &[], false);
        assert!(!sel_v12.iter().any(|e| e == EXT_HOST_CURSOR_STATE));
        assert!(
            extra_v12.iter().any(|e| e == EXT_HOST_CURSOR_STATE),
            "service host must negotiate hostCursorState with v1.2 viewers offering it"
        );

        let v110_extra = vec![EXT_REMEMBER_DEVICE.to_owned()];
        let (_, extra_v110) = negotiate_host_hello_extensions(&v12_base, &v110_extra, &[], false);
        assert!(
            !extra_v110.iter().any(|e| e == EXT_HOST_CURSOR_STATE),
            "service host must omit hostCursorState for v1.1.0 viewers"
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
            assert!(permits_desktop(scope, Default, || Some(a), true, true));
            assert!(permits_desktop(scope, Default, || Some(a), false, true));
            assert!(!permits_desktop(scope, Default, || Some(b), true, true));
            assert!(!permits_desktop(scope, Default, || None, true, true));
            // Console(A) permits Winlogon ONLY when allow_uac is true AND active user is A.
            assert!(permits_desktop(scope, Winlogon, || Some(a), true, true));
            assert!(!permits_desktop(scope, Winlogon, || Some(a), false, true));
            assert!(!permits_desktop(scope, Winlogon, || None, true, true));
            assert!(!permits_desktop(scope, Winlogon, || Some(b), true, true));
            for desktop in [ScreenSaver, Unknown] {
                assert!(!permits_desktop(scope, desktop, || Some(a), true, true));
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
        assert!(permits_desktop(Admin, Winlogon, || None, true, true));
        assert!(!permits_desktop(Admin, Winlogon, || None, false, true));
        assert!(!permits_desktop(Admin, Unknown, || None, true, true));
        assert!(!permits_desktop(
            LocalUser,
            Winlogon,
            || Some(a),
            true,
            true
        ));
        assert!(permits_desktop(LocalUser, Default, || None, false, true));
    }

    #[test]
    fn worker_uac_option_toggle_updates_policy_and_winlogon_resume_gating() {
        let (dir, state) = temp_worker_state("uac-resume");
        let mut opts = state.options();
        opts.allow_uac_control = true;
        let (reply, _) = state.handle_command(WorkerCommand::update_options(opts));
        assert!(matches!(reply, WorkerReply::Ack { ok: true, .. }));
        assert!(state.allows_uac_control());
        assert!(matches!(
            state.snapshot(),
            WorkerReply::Snapshot(s) if s.allow_uac_control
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
                pause: None,
                host_curtain_active: false,
                origin_auth_mode: None,
                otp_verified: false,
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
                    vec![],
                    Arc::default(),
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
                auth_mode: t.auth_mode,
                otp_verified: t.otp_verified,
                marker: t.marker.clone(),
                session_id: t.session_id.clone(),
                deadline,
            };
            (slot, token)
        };

        // 1. UAC ON + non-view-only + matching Console(A) -> Winlogon resume allowed!
        let (slot, token) = setup_resume(false);
        let (ok, _, _, _) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &exts,
                &[],
                &caps,
                (DesktopKind::Winlogon, Some(console_a)),
                Some(&token),
                true,
            )
            .unwrap();
        assert!(ok);
        state.finish_session(&slot.session_id);

        // 2. UAC ON + wrong console user B -> Winlogon resume rejected!
        let (slot, token) = setup_resume(false);
        let (ok, _, _, _) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &exts,
                &[],
                &caps,
                (DesktopKind::Winlogon, Some(console_b)),
                Some(&token),
                true,
            )
            .unwrap();
        assert!(!ok);
        state.finish_session(&slot.session_id);

        // 3. UAC ON + view_only -> Winlogon resume rejected!
        let (slot, token) = setup_resume(true);
        let (ok, _, _, _) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                true,
                &exts,
                &[],
                &caps,
                (DesktopKind::Winlogon, Some(console_a)),
                Some(&token),
                true,
            )
            .unwrap();
        assert!(!ok);
        state.finish_session(&slot.session_id);

        // 4. Toggle UAC OFF via UpdateOptions -> Winlogon resume rejected!
        let mut opts = state.options();
        opts.allow_uac_control = false;
        let (reply, _) = state.handle_command(WorkerCommand::update_options(opts));
        assert!(matches!(reply, WorkerReply::Ack { ok: true, .. }));
        assert!(!state.allows_uac_control());
        assert!(matches!(
            state.snapshot(),
            WorkerReply::Snapshot(s) if !s.allow_uac_control
        ));
        let (slot, token) = setup_resume(false);
        let (ok, _, _, _) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &exts,
                &[],
                &caps,
                (DesktopKind::Winlogon, Some(console_a)),
                Some(&token),
                true,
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
            pause: None,
            host_curtain_active: false,
            origin_auth_mode: None,
            otp_verified: false,
        };
        let gate = state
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

        let session = |view_only| {
            SessionShared::new(
                attempt.clone(),
                peer.clone(),
                Vec::new(),
                view_only,
                state.clone(),
                Arc::default(),
            )
        };
        // Switch to Default + view_only -> still blocked!
        let mut viewing = session(true);
        viewing.scope_held = gate.clone();
        state.refresh_session_summary(&viewing);
        assert!(!state.can_attach_file_stream(&attempt, &peer));

        // A resumed session reuses the ID but has a new gate. A late update
        // from the old transport must not publish control or mutate the ticket.
        let retired = session(false);
        state.refresh_session_summary(&retired);
        assert!(
            !state.change_session_view(&retired, false, AdmissionTags::Verified, || {
                panic!("retired transport")
            })
        );
        assert!(
            state
                .inner
                .lock()
                .unwrap()
                .active
                .as_ref()
                .unwrap()
                .summary
                .view_only
        );

        // Switch to Default + controllable, but wrong peer -> blocked!
        let mut control = session(false);
        control.scope_held = gate;
        state.refresh_session_summary(&control);
        assert!(
            !state
                .inner
                .lock()
                .unwrap()
                .active
                .as_ref()
                .unwrap()
                .summary
                .view_only
        );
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

        let WorkerReply::Snapshot(snapshot) = state.snapshot() else {
            panic!("expected snapshot");
        };
        let pending_approvals = snapshot.pending_approvals;
        assert_eq!(pending_approvals.len(), 1);
        assert_eq!(pending_approvals[0].request_id, item.request_id);

        let (reply, exit) = state.handle_command(WorkerCommand::RespondApproval {
            request_id: item.request_id.clone(),
            allow: true,
            remember: true,
            expires: Some(ticks().wrapping_add(60_000)),
        });
        assert!(!exit);
        assert!(matches!(reply, WorkerReply::Ack { ok: true, .. }));
        let once = ApprovalReply::Decided(ApprovalDecision::Once);
        assert_eq!(rx.await.unwrap(), once);

        // Second response for same approval returns ok=false.
        let (dup, _) = state.handle_command(WorkerCommand::RespondApproval {
            request_id: item.request_id,
            allow: false,
            remember: false,
            expires: None,
        });
        assert!(matches!(dup, WorkerReply::Ack { ok: false, .. }));

        // Save PIN and reload into worker state.
        let cred = PinCredential::from_pin("849271").unwrap();
        state.store.save_pin(&cred).unwrap();
        let (reloaded, _) = state.handle_command(WorkerCommand::ReloadPin);
        assert!(matches!(reloaded, WorkerReply::Ack { ok: true, .. }));
        assert!(state.has_pin());

        // The file is busy for a moment. The old PIN is gone by then.
        let mut open = std::fs::OpenOptions::new();
        std::os::windows::fs::OpenOptionsExt::share_mode(open.read(true), 0);
        let held = open.open(dir.join("pin.json")).unwrap();
        let loaded = |state: &WorkerState| {
            let inner = state.inner.lock().unwrap();
            inner.credential.as_ref().map(|(_, pin)| pin.clone())
        };
        let (worker, (tx, rx)) = (state.clone(), std::sync::mpsc::channel());
        store::refused::then(move || {
            assert!(!worker.has_pin());
            drop(held);
            // Another reload gets through in the meantime.
            assert!(worker.reload_pin());
            tx.send(loaded(&worker).unwrap()).unwrap();
        });
        let (reloaded, _) = state.handle_command(WorkerCommand::ReloadPin);
        assert!(matches!(reloaded, WorkerReply::Ack { ok: true, .. }));
        assert!(!store::refused::is_waiting());
        assert!(
            Arc::ptr_eq(&loaded(&state).unwrap(), &rx.recv().unwrap()),
            "the later one counts"
        );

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
                pause: None,
                host_curtain_active: false,
                origin_auth_mode: None,
                otp_verified: false,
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
                    vec![],
                    Arc::default(),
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
                .handle_command(WorkerCommand::SetPrivacyPaused {
                    paused,
                    session_id: None,
                    pause: None,
                    expires: None,
                })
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
        let base_exts = vec![EXT_SESSION_RESUME.into(), EXT_DESKTOP_STATE.into()];
        let extra_exts = vec![EXT_HOST_PRIVACY_PAUSE.into()];
        let proof = state
            .issue_resume_ticket(
                &id,
                &peer,
                0,
                false,
                base_exts.clone(),
                extra_exts.clone(),
                shared.codec.resume_handle(),
                &[],
                displays.clone(),
                DeviceSession::default(),
            )
            .unwrap();
        assert!(matches!(pause(true), WorkerReply::Ack { ok: true, .. }));
        assert!(*transfer.cancel_rx.borrow());
        assert!(!state.can_attach_file_stream(&id, &peer));
        assert!(matches!(
            state.snapshot(),
            WorkerReply::Snapshot(s)
                if s.active_session
                    .as_ref()
                    .is_some_and(|s| s.privacy_paused && !s.host_curtain_active)
        ));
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
        // The shortcut has to ask the service, as a click in the app does.
        let later = at.wrapping_add(1000);
        let press = |time, resume: &mut dyn FnMut(String, u64)| {
            hotkey::pressed(&state, &displays, time, resume)
        };
        assert!(press(at, &mut |_, _| panic!(
            "it was queued before the pause"
        )));
        let mut asked = None;
        assert!(press(later, &mut |id, pause| asked = Some((id, pause))));
        let (asked_id, first) = asked.take().unwrap();
        assert_eq!(asked_id, id);
        assert!(shared.privacy.paused(), "only the service resumes");
        // The answer of the service takes long. Meanwhile somebody resumes with a click and
        // pauses again, or only pauses again.
        let resume = |pause| {
            state.age_pause();
            let command = WorkerCommand::SetPrivacyPaused {
                paused: false,
                session_id: Some(id.clone()),
                pause,
                expires: None,
            };
            matches!(
                state.handle_command(command).0,
                WorkerReply::Ack { ok: true, .. }
            )
        };
        assert!(resume(Some(first)) && !shared.privacy.paused());
        assert!(resume(Some(first)), "it is resumed already");
        assert!(press(later, &mut |_, _| panic!("a pause asks nobody")));
        assert!(!resume(Some(first)) && shared.privacy.paused());
        let mut number = || {
            let soon = hotkey::ticks().wrapping_add(1000);
            assert!(press(soon, &mut |_, pause| asked = Some((id.clone(), pause))));
            asked.take().unwrap().1
        };
        let second = number();
        assert!(matches!(pause(true), WorkerReply::Ack { ok: true, .. }));
        assert!(!resume(Some(second)) && shared.privacy.paused());
        // The request for the pause that is on ends it.
        let third = number();
        assert!(resume(Some(third)) && !shared.privacy.paused());
        // The app is told the number also while nothing is paused.
        assert!(matches!(
            state.snapshot(),
            WorkerReply::Snapshot(s)
                if s.active_session
                    .as_ref()
                    .is_some_and(|s| !s.privacy_paused && s.pause == Some(third))
        ));
        assert!(matches!(pause(true), WorkerReply::Ack { ok: true, .. }));
        let before_it_came_back = number();
        state.age_pause();
        assert!(!hotkey::pressed(
            &state,
            &TempVddList::default(),
            later,
            |_, _| ()
        ));
        // Same transition as grace entry, independent of the test runner's desktop.
        {
            let mut inner = state.inner.lock().unwrap();
            inner.active.as_mut().unwrap().summary.state = "reconnecting".into();
            inner.resume.as_mut().unwrap().expires_at = Some(Instant::now() + RESUME_GRACE);
        }
        let slot = state.offer_resume(&peer).unwrap().unwrap();
        assert!(state.reserve_attempt(Some(&slot)).is_err());
        let (ok, list, _, _) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &base_exts,
                &extra_exts,
                &[],
                (DesktopKind::Default, None),
                Some(&proof),
                true,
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
        // The pause has gone on for longer than a double press takes.
        let mut asks = false;
        assert!(hotkey::pressed(
            &state,
            &displays,
            hotkey::ticks(),
            |_, _| asks = true
        ));
        assert!(asks, "the pause began anew");
        // The page relies on it that the number only goes up while the session is the same.
        assert!(number() > before_it_came_back);
        assert!(!resume(Some(before_it_came_back)) && resumed.privacy.paused());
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
            pause: None,
            host_curtain_active: false,
            origin_auth_mode: None,
            otp_verified: false,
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
                vec![],
                Arc::default(),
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
                auth_mode: t.auth_mode,
                otp_verified: t.otp_verified,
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
                    &[],
                    &caps,
                    (DesktopKind::Default, None),
                    Some(&token),
                    true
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
                &[],
                &caps,
                (transient, None),
                Some(&token),
                true
            )
            .is_err());
        assert!(state.offer_resume(&peer).unwrap().is_some());
        let (ok, _, _, _) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &exts,
                &[],
                &caps,
                (DesktopKind::Default, Some(SettingsScope::Console([2; 32]))),
                Some(&token),
                true,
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
                &[],
                &caps,
                (DesktopKind::Default, Some(scope)),
                Some(&token),
                true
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

    #[tokio::test(start_paused = true)]
    async fn approval_reply_cancels_on_client_eof_and_enforces_timeout() {
        let (client, mut server) = tokio::io::duplex(32);
        let (_tx, rx) = oneshot::channel();
        drop(client);
        assert_eq!(
            approval_reply(&mut server, rx, Instant::now() + Duration::from_secs(30))
                .await
                .unwrap_err(),
            CONNECTION_CLOSED
        );

        let (dir, state) = temp_worker_state("approval-ttl");
        let mut peer = sample_peer();
        peer.ttl_secs = 10;
        let start = Instant::now();
        let (wait, reply) = state.create_approval(&peer, false, false).unwrap();
        tokio::time::advance(Duration::from_secs(4)).await;
        let (_keep, mut stream) = tokio::io::duplex(32);
        assert_eq!(
            approval_reply(&mut stream, reply, wait.deadline)
                .await
                .unwrap(),
            ApprovalReply::TimedOut
        );
        assert!(Instant::now() >= wait.deadline);
        assert!(start.elapsed() < Duration::from_secs(11));
        assert!(!state.respond_approval(&wait.request_id, true, false));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(start_paused = true)]
    async fn fresh_approval_during_recovery_uses_its_own_deadline() {
        let (dir, state) = temp_worker_state("approval-during-recovery");
        #[derive(Clone, Copy, Debug)]
        enum Action {
            Allow,
            Deny,
            CloseAndClick,
            CancelFirst,
        }
        use Action::*;

        // Milliseconds since disconnect. The new 30 s prompt starts at +20 s.
        let accepted = Some((AuthStatus::Accepted, false));
        let expired = Some((AuthStatus::Rejected, true));
        for (at_ms, ttl, action, expected) in [
            (42_000, 300, Allow, accepted),
            (42_000, 300, Deny, Some((AuthStatus::Rejected, false))),
            (42_000, 22, Allow, expired),
            (42_000, 300, CloseAndClick, None),
            (42_000, 300, CancelFirst, None),
            (49_999, 300, Allow, accepted),
            (50_000, 300, Allow, expired),
            (50_001, 300, Allow, expired),
        ] {
            let case = format!("S1 service {action:?} ttl={ttl}s at +{at_ms}ms");
            let start = tokio::time::Instant::now();
            let peer = sample_peer();
            let (old, _cancel) = live_session(&state, &peer, AuthMode::HostApprovalPopup);
            let lost = state
                .enter_resume_grace_with_desktop(&old, DesktopKind::Default, Instant::now())
                .unwrap();
            assert_eq!(
                lost.deadline - start,
                Duration::from_secs(30),
                "{case}: grace"
            );
            tokio::time::advance(Duration::from_secs(20)).await;
            let peer = VerifiedPeer {
                ttl_secs: ttl,
                ..sample_peer()
            };
            state.expire_resume_slot(&lost);
            assert_eq!(is_live(&state), (true, true), "{case}: +20s grace");
            let offer = state.offer_resume(&peer).unwrap().unwrap();
            let id = state.reserve_attempt(Some(&offer)).unwrap();
            // Reservation already retired the old slot. Its timer is now stale.
            assert_eq!(is_live(&state), (false, false), "{case}: +20s reservation");
            let (viewer, mut stream) = tokio::io::duplex(32);
            let mut auth = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
            let decision = authorize_peer(
                &state,
                &peer,
                &mut auth,
                proof(None, None),
                DesktopKind::Default,
                &mut stream,
            );
            tokio::pin!(decision);
            tokio::select! {
                biased;
                _ = &mut decision => panic!("{case}: +20s decision before click"),
                () = std::future::ready(()) => {}
            }
            let WorkerReply::Snapshot(snapshot) = state.snapshot() else {
                panic!("{case}: +20s missing snapshot");
            };
            let [request] = snapshot.pending_approvals.as_slice() else {
                panic!("{case}: +20s expected one prompt");
            };
            tokio::time::advance(Duration::from_secs(10)).await;
            state.expire_resume_slot(&lost);
            {
                let inner = state.inner.lock().unwrap();
                assert!(
                    inner.attempt_in_flight.as_ref().is_some_and(|a| a.id == id),
                    "{case}: +30s attempt lost or replaced"
                );
                assert!(
                    matches!(inner.pending.as_slice(), [p]
                        if p.item.request_id == request.request_id),
                    "{case}: +30s prompt lost or replaced"
                );
            }
            tokio::time::advance(Duration::from_millis(at_ms - 30_000)).await;
            assert_eq!(
                start.elapsed(),
                Duration::from_millis(at_ms),
                "{case}: clock"
            );
            let respond = |allow| state.respond_approval(&request.request_id, allow, false);
            if matches!(action, CloseAndClick | CancelFirst) {
                drop(viewer);
            }
            if !matches!(action, CancelFirst) {
                let answered = respond(!matches!(action, Deny));
                assert_eq!(answered, expected != expired, "{case}: click");
            }
            // A click or EOF must resolve on this poll, without auto-advancing time.
            let result = tokio::select! {
                biased;
                result = &mut decision => result,
                () = std::future::ready(()) => panic!("{case}: stalled decision"),
            };
            assert!(
                state.inner.lock().unwrap().pending.is_empty(),
                "{case}: cleanup"
            );
            assert!(!respond(true), "{case}: late approval accepted");
            if let Some((status, timed_out)) = expected {
                let verdict = result.unwrap_or_else(|_| panic!("{case}: missing verdict"));
                assert_eq!(
                    (verdict.status, verdict.timed_out),
                    (status, timed_out),
                    "{case}: verdict"
                );
                if status == AuthStatus::Accepted {
                    let displays = TempVddList::default();
                    let session = SessionShared::new(
                        id.clone(),
                        peer.clone(),
                        vec![],
                        false,
                        state.clone(),
                        displays.clone(),
                    );
                    state
                        .activate_new_session(
                            &id,
                            SettingsScope::Admin,
                            verdict.generation,
                            session.summary(),
                            oneshot::channel().0,
                            displays,
                        )
                        .unwrap_or_else(|_| panic!("{case}: activation failed"));
                    assert!(id != old, "{case}: reused session");
                    assert!(is_live(&state).0, "{case}: new session");
                    state.finish_session(&id);
                }
            } else {
                assert_eq!(
                    result.err().as_deref(),
                    Some(CONNECTION_CLOSED),
                    "{case}: EOF"
                );
            }
            assert_eq!(is_live(&state), (false, false), "{case}: before release");
            state.release_attempt(&id);
            assert_eq!(is_live(&state), (false, false), "{case}: teardown");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(start_paused = true)]
    async fn approval_clock_changes_cannot_revive_an_expired_peer_or_extend_a_prompt() {
        let (dir, state) = temp_worker_state("approval-clock");
        let base = sample_peer();
        let verified = base.verified_at_unix;
        let prune =
            |unix| WorkerState::prune_pending_locked(&mut state.inner.lock().unwrap(), unix);
        for (i, outside) in [verified - 1, verified + base.ttl_secs]
            .into_iter()
            .enumerate()
        {
            let mut peer = base.clone();
            peer.peer_id = format!("clock-peer-{i}");
            let (item, reply) = state.create_approval(&peer, false, false).unwrap();
            prune(outside);
            prune(verified);
            assert!(!state.respond_approval(&item.request_id, true, false));
            assert_eq!(reply.await.unwrap(), ApprovalReply::TimedOut);
        }
        let mut peer = base;
        peer.peer_id = "clock-peer-2".into();
        let (item, reply) = state.create_approval(&peer, false, false).unwrap();
        prune(verified + 120);
        prune(verified + 1);
        tokio::time::advance(Duration::from_secs(30)).await;
        assert!(!state.respond_approval(&item.request_id, true, false));
        assert_eq!(reply.await.unwrap(), ApprovalReply::TimedOut);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_viewer_that_leaves_before_the_approval_did_not_fail_to_sign_in() {
        let (dir, state) = temp_worker_state("approval-left");
        let peer = sample_peer();
        let events = || {
            let log = state.store.read_security_log(now_unix()).unwrap();
            log.into_iter().map(|e| e.event).collect::<Vec<_>>()
        };
        let ask = || async {
            let mut auth = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
            let (client, mut stream) = tokio::io::duplex(32);
            drop(client);
            let asked = authorize_peer(
                &state,
                &peer,
                &mut auth,
                proof(None, None),
                DesktopKind::Default,
                &mut stream,
            );
            let error = asked.await.err().unwrap();
            state.alert_unfinished(&peer, &error);
        };
        ask().await;
        assert_eq!(events(), ["approvalCancelled"]);
        assert!(state.inner.lock().unwrap().pending.is_empty());

        // It was blocked after it had connected.
        set_rule(&state, &peer, PeerInboundPolicy::Blocked);
        ask().await;
        assert!(events().contains(&"blockedPeer".to_owned()));
        assert!(!events().contains(&"authFailed".to_owned()));

        // Busy or broken, which says nothing about the viewer.
        let before = events();
        state.alert_unfinished(&peer, "Too many pending approvals");
        assert_eq!(events(), before);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_viewer_learns_that_nobody_answered_but_not_why_it_was_refused() {
        let (dir, state) = temp_worker_state("approval-timeout");
        let peer = sample_peer();
        let (item, reply) = state.create_approval(&peer, false, false).unwrap();
        // The app asks for the list just before the connection gives up.
        state.inner.lock().unwrap().pending[0].deadline = Instant::now();
        assert!(!state.respond_approval(&item.request_id, true, false));
        assert_eq!(reply.await.unwrap(), ApprovalReply::TimedOut);
        // The end of hosting is no missing answer.
        let other = policy_peer("other-timeout", 12);
        let (wait, reply) = state.create_approval(&other, false, false).unwrap();
        state.disconnect_active();
        let (_keep, mut stream) = tokio::io::duplex(32);
        let ended = approval_reply(&mut stream, reply, wait.deadline)
            .await
            .unwrap();
        assert_eq!(ended, ApprovalReply::default());

        for (timed_out, expected) in [(true, Some(APPROVAL_TIMED_OUT)), (false, None)] {
            let answer = refused_reply(AuthStatus::Rejected, None, timed_out);
            let bytes = tailnet_desk_protocol::encode_wire_message(&answer).unwrap();
            let (decoded, _) = tailnet_desk_protocol::decode_pre_auth_wire_message(&bytes).unwrap();
            let WireMessage::AuthResponse { status, reason, .. } = decoded else {
                panic!("not an answer to a sign-in");
            };
            // All that a released viewer looks at.
            assert_eq!(status, AuthStatus::Rejected);
            assert_eq!(reason.as_deref(), expected);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn enforce_peer_policy_evicts_sessions_tickets_and_pending_approvals() {
        let dir = std::env::temp_dir().join(format!(
            "tailnet-desk-enforce-policy-{:032x}",
            rand::random::<u128>()
        ));
        let store = HostStore::for_dir(dir.clone(), false);
        store.ensure_dir().unwrap();
        let state = Arc::new(WorkerState::new(store));

        let peer = VerifiedPeer {
            peer_id: "peer-target".into(),
            tailnet_name: "home.ts.net".into(),
            tags: vec![],
            tags_verified: true,
            tailscale_ip: "100.64.5.10".parse().unwrap(),
            host_name: "OFFICE-PC".into(),
            dns_name: "office.home.ts.net".into(),
            verified_at_unix: now_unix(),
            ttl_secs: 300,
        };
        let other = VerifiedPeer {
            peer_id: "peer-other".into(),
            tailnet_name: "home.ts.net".into(),
            tags: vec![],
            tags_verified: true,
            tailscale_ip: "100.64.5.11".parse().unwrap(),
            host_name: "LAB-PC".into(),
            dns_name: "lab.home.ts.net".into(),
            verified_at_unix: now_unix(),
            ttl_secs: 300,
        };

        // 1) AlwaysApprove disconnects an active UnattendedPin session and clears its resume ticket.
        let vdd = Arc::default();
        let attempt = state.reserve_attempt(None).unwrap();
        let shared = SessionShared::new(
            attempt.clone(),
            peer.clone(),
            vec![EXT_SESSION_RESUME.into()],
            false,
            state.clone(),
            Arc::clone(&vdd),
        );
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        state
            .activate_new_session_for_peer(
                &attempt,
                SettingsScope::Admin,
                0,
                peer.clone(),
                AdmissionTags::Verified,
                AuthMode::UnattendedPin,
                DesktopKind::Default,
                shared.summary(),
                cancel_tx,
                Arc::clone(&vdd),
                shared.codec.clone(),
            )
            .unwrap();
        let _token = state
            .issue_resume_ticket_with_auth(
                &attempt,
                &peer,
                0,
                AuthMode::UnattendedPin,
                false,
                false,
                vec![EXT_SESSION_RESUME.into()],
                vec![],
                shared.codec.resume_handle(),
                &[],
                Arc::clone(&vdd),
                DeviceSession::default(),
            )
            .unwrap();

        let (reply, exit) = state.handle_command(WorkerCommand::EnforcePeerPolicy {
            network: "home.ts.net".into(),
            peer_id: "peer-target".into(),
            policy: EffectiveInboundPolicy::AlwaysApprove,
        });
        assert!(!exit && matches!(reply, WorkerReply::Ack { ok: true, .. }));
        assert!(cancel_rx.try_recv().is_ok());
        assert!(state.offer_resume(&peer).unwrap().is_none());

        // 2) AlwaysApprove keeps an active HostApprovalPopup session alive, while disabling
        //    can_remember on pending approvals for that peer.
        let attempt2 = state.reserve_attempt(None).unwrap();
        let shared2 = SessionShared::new(
            attempt2.clone(),
            peer.clone(),
            vec![EXT_SESSION_RESUME.into()],
            false,
            state.clone(),
            Arc::clone(&vdd),
        );
        let (cancel_tx2, mut cancel_rx2) = oneshot::channel();
        state
            .activate_new_session_for_peer(
                &attempt2,
                SettingsScope::Admin,
                0,
                peer.clone(),
                AdmissionTags::Verified,
                AuthMode::HostApprovalPopup,
                DesktopKind::Default,
                shared2.summary(),
                cancel_tx2,
                Arc::clone(&vdd),
                shared2.codec.clone(),
            )
            .unwrap();
        let (pending_target, rx_target) = state.create_approval(&peer, true, false).unwrap();
        let (pending_other, _rx_other) = state.create_approval(&other, true, false).unwrap();
        let _ = state.handle_command(WorkerCommand::EnforcePeerPolicy {
            network: "home.ts.net".into(),
            peer_id: "peer-target".into(),
            policy: EffectiveInboundPolicy::AlwaysApprove,
        });
        assert!(cancel_rx2.try_recv().is_err());
        if let WorkerReply::Snapshot(snapshot) = state.snapshot() {
            let pending_approvals = snapshot.pending_approvals;
            let target_item = pending_approvals
                .iter()
                .find(|p| p.request_id == pending_target.request_id)
                .unwrap();
            let other_item = pending_approvals
                .iter()
                .find(|p| p.request_id == pending_other.request_id)
                .unwrap();
            assert!(!target_item.can_remember);
            assert!(other_item.can_remember);
        } else {
            panic!("expected snapshot");
        }

        // 3) Blocked immediately cancels the active popup session AND denies pending approval for
        //    peer-target, while leaving peer-other untouched.
        let _ = state.handle_command(WorkerCommand::EnforcePeerPolicy {
            network: "home.ts.net".into(),
            peer_id: "peer-target".into(),
            policy: EffectiveInboundPolicy::Blocked,
        });
        assert!(cancel_rx2.try_recv().is_ok());
        assert_eq!(rx_target.await.unwrap(), ApprovalReply::default());
        if let WorkerReply::Snapshot(snapshot) = state.snapshot() {
            assert!(snapshot.active_session.is_none());
            assert_eq!(snapshot.pending_approvals.len(), 1);
            assert_eq!(
                snapshot.pending_approvals[0].request_id,
                pending_other.request_id
            );
        } else {
            panic!("expected snapshot");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn activation_linearizes_policy_and_always_approve_never_resumes_on_winlogon() {
        let dir = std::env::temp_dir().join(format!(
            "tailnet-desk-policy-races-{:032x}",
            rand::random::<u128>()
        ));
        let store = HostStore::for_dir(dir.clone(), false);
        store.ensure_dir().unwrap();
        let state = Arc::new(WorkerState::new(store.clone()));

        let peer = VerifiedPeer {
            peer_id: "peer-race".into(),
            tailnet_name: "home.ts.net".into(),
            tags: vec![],
            tags_verified: true,
            tailscale_ip: "100.64.6.10".parse().unwrap(),
            host_name: "RACE-PC".into(),
            dns_name: "race.home.ts.net".into(),
            verified_at_unix: now_unix(),
            ttl_secs: 300,
        };
        let vdd = Arc::default();

        // P0-2: Peer becomes Blocked right before activate_new_session_for_peer -> rejected!
        let attempt = state.reserve_attempt(None).unwrap();
        let shared = SessionShared::new(
            attempt.clone(),
            peer.clone(),
            vec![EXT_SESSION_RESUME.into()],
            false,
            state.clone(),
            Arc::clone(&vdd),
        );
        store
            .set_peer_inbound_policy(
                "home.ts.net",
                "peer-race",
                "RACE-PC",
                "100.64.6.10",
                PeerInboundPolicy::Blocked,
            )
            .unwrap();
        let (tx, _rx) = oneshot::channel();
        assert_eq!(
            state
                .activate_new_session_for_peer(
                    &attempt,
                    SettingsScope::Admin,
                    0,
                    peer.clone(),
                    AdmissionTags::Verified,
                    AuthMode::HostApprovalPopup,
                    DesktopKind::Default,
                    shared.summary(),
                    tx,
                    Arc::clone(&vdd),
                    shared.codec.clone(),
                )
                .unwrap_err(),
            "Connection declined"
        );
        assert!(state.create_approval(&peer, true, false).is_err());
        assert!(!state.can_attach_file_stream(&attempt, &peer));
        state.release_attempt(&attempt);

        // P0-2 (AlwaysApprove + PIN): PIN activation rejected under lock when policy tightened.
        store
            .set_peer_inbound_policy(
                "home.ts.net",
                "peer-race",
                "RACE-PC",
                "100.64.6.10",
                PeerInboundPolicy::AlwaysApprove,
            )
            .unwrap();
        let attempt_pin = state.reserve_attempt(None).unwrap();
        let shared_pin = SessionShared::new(
            attempt_pin.clone(),
            peer.clone(),
            vec![EXT_SESSION_RESUME.into()],
            false,
            state.clone(),
            Arc::clone(&vdd),
        );
        let (tx_pin, _rx_pin) = oneshot::channel();
        assert_eq!(
            state
                .activate_new_session_for_peer(
                    &attempt_pin,
                    SettingsScope::Admin,
                    0,
                    peer.clone(),
                    AdmissionTags::Verified,
                    AuthMode::UnattendedPin,
                    DesktopKind::Default,
                    shared_pin.summary(),
                    tx_pin,
                    Arc::clone(&vdd),
                    shared_pin.codec.clone(),
                )
                .unwrap_err(),
            "Connection declined"
        );
        state.release_attempt(&attempt_pin);

        // P1-1: AlwaysApprove peer with popup SessionResume ticket MUST be rejected on Winlogon.
        let attempt_pop = state.reserve_attempt(None).unwrap();
        let shared_pop = SessionShared::new(
            attempt_pop.clone(),
            peer.clone(),
            vec![EXT_SESSION_RESUME.into()],
            false,
            state.clone(),
            Arc::clone(&vdd),
        );
        let (tx_pop, _rx_pop) = oneshot::channel();
        state
            .activate_new_session_for_peer(
                &attempt_pop,
                SettingsScope::Admin,
                0,
                peer.clone(),
                AdmissionTags::Verified,
                AuthMode::HostApprovalPopup,
                DesktopKind::Default,
                shared_pop.summary(),
                tx_pop,
                Arc::clone(&vdd),
                shared_pop.codec.clone(),
            )
            .unwrap();
        let token = state
            .issue_resume_ticket_with_auth(
                &attempt_pop,
                &peer,
                0,
                AuthMode::HostApprovalPopup,
                false,
                false,
                vec![EXT_SESSION_RESUME.into()],
                vec![],
                shared_pop.codec.resume_handle(),
                &[],
                Arc::clone(&vdd),
                DeviceSession::default(),
            )
            .unwrap();
        let slot = {
            let mut inner = state.inner.lock().unwrap();
            inner.active.as_mut().unwrap().summary.state = "reconnecting".into();
            let deadline = Instant::now() + RESUME_GRACE;
            let t = inner.resume.as_mut().unwrap();
            t.expires_at = Some(deadline);
            ResumeSlot {
                scope: SettingsScope::Admin,
                auth_mode: t.auth_mode,
                otp_verified: t.otp_verified,
                marker: t.marker.clone(),
                session_id: t.session_id.clone(),
                deadline,
            }
        };
        let (ok, _, _, _) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &[EXT_SESSION_RESUME.into()],
                &[],
                &[],
                (DesktopKind::Winlogon, None),
                Some(&token),
                true,
            )
            .unwrap();
        assert!(!ok, "AlwaysApprove peer must never resume onto Winlogon");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn video_hevc_negotiation_is_conditional_and_v1_1_hello_ack_is_byte_identical() {
        use tailnet_desk_protocol::{
            encode_wire_message, EXT_AUDIO_OPUS, EXT_QUIC_TRANSPORT, EXT_VIDEO_HEVC,
        };
        assert!(!SUPPORTED_EXTRA_EXTENSIONS.contains(&EXT_VIDEO_HEVC));
        assert!(!SUPPORTED_EXTRA_EXTENSIONS.contains(&EXT_AUDIO_OPUS));
        assert!(!SUPPORTED_EXTRA_EXTENSIONS.contains(&EXT_QUIC_TRANSPORT));

        let base_with_desktop = negotiate_extensions(&[
            EXT_DESKTOP_STATE.into(),
            EXT_MULTI_MONITOR_STREAM.into(),
            EXT_SESSION_RESUME.into(),
        ]);
        let base_no_desktop = negotiate_extensions(&[EXT_MULTI_MONITOR_STREAM.into()]);
        let media_offer = vec![
            EXT_HOST_PRIVACY_PAUSE.into(),
            EXT_VIDEO_HEVC.into(),
            EXT_AUDIO_OPUS.into(),
            EXT_QUIC_TRANSPORT.into(),
        ];
        let with_h264 = [Capability::DirtyRectBgra, Capability::H264AnnexB];
        let no_h264 = [Capability::DirtyRectBgra];

        // Host HEVC capable + viewer H264AnnexB + desktopState -> videoHevc negotiated,
        // audioOpus and quicTransport remain strictly unadvertised.
        let negotiated = negotiate_extra(&base_with_desktop, &media_offer, &with_h264, true);
        assert!(negotiated.contains(&EXT_VIDEO_HEVC.to_owned()));
        assert!(!negotiated.contains(&EXT_AUDIO_OPUS.to_owned()));
        assert!(!negotiated.contains(&EXT_QUIC_TRANSPORT.to_owned()));

        // Missing any one prerequisite suppresses videoHevc.
        assert!(
            !negotiate_extra(&base_with_desktop, &media_offer, &with_h264, false)
                .contains(&EXT_VIDEO_HEVC.to_owned())
        );
        assert!(
            !negotiate_extra(&base_with_desktop, &media_offer, &no_h264, true)
                .contains(&EXT_VIDEO_HEVC.to_owned())
        );
        assert!(
            !negotiate_extra(&base_no_desktop, &media_offer, &with_h264, true)
                .contains(&EXT_VIDEO_HEVC.to_owned())
        );

        // v1.1.0 viewer (does not offer videoHevc) gets byte-identical HelloAck
        // regardless of host HEVC capability.
        let v11_extra_offer = vec![EXT_REMEMBER_DEVICE.into(), EXT_HOST_PRIVACY_PAUSE.into()];
        let ack_for = |host_hevc: bool| {
            let extra =
                negotiate_extra(&base_with_desktop, &v11_extra_offer, &with_h264, host_hevc);
            encode_wire_message(&WireMessage::HelloAck {
                protocol_version: PROTOCOL_VERSION,
                host_name: "host-a".into(),
                host_fingerprint_sha256: "ab".repeat(32),
                auth_modes: vec![AuthMode::UnattendedPin],
                totp_required_with_pin: false,
                one_time_code_active: false,
                monitors: vec![],
                active_desktop: DesktopKind::Default,
                extensions: base_with_desktop.clone(),
                extra_extensions: extra,
            })
            .unwrap()
        };
        assert_eq!(ack_for(false), ack_for(true));
    }

    #[test]
    fn gpu_environment_fingerprint_combines_app_version_and_primary_adapter() {
        let version = env!("CARGO_PKG_VERSION");
        assert_eq!(
            compose_gpu_environment_fingerprint(
                "1.3.0",
                Some("10de:2684:16f310de:a1;drv=32.0.15.6094")
            ),
            "app=1.3.0;gpu=10de:2684:16f310de:a1;drv=32.0.15.6094"
        );
        assert_eq!(
            compose_gpu_environment_fingerprint("1.3.0", None),
            "app=1.3.0;gpu=unknown"
        );

        // The live probe never panics (headless / Session 0 report `unknown`)
        // and is stable, so an unchanged host never resets its own breaker.
        let live = build_gpu_environment_fingerprint();
        assert_eq!(live, build_gpu_environment_fingerprint());
        let gpu = live
            .strip_prefix(&format!("app={version};gpu="))
            .unwrap_or_else(|| panic!("unexpected fingerprint {live}"));
        assert!(gpu == "unknown" || gpu.contains(";drv="), "{live}");
        assert!(!live.chars().any(char::is_control));

        // Both an app upgrade and a GPU driver upgrade change the fingerprint.
        let adapter = |driver: &str| format!("10de:2684:16f310de:a1;drv={driver}");
        let base = compose_gpu_environment_fingerprint("1.3.0", Some(&adapter("32.0.15.6094")));
        assert_ne!(
            base,
            compose_gpu_environment_fingerprint("1.3.1", Some(&adapter("32.0.15.6094")))
        );
        assert_ne!(
            base,
            compose_gpu_environment_fingerprint("1.3.0", Some(&adapter("32.0.15.7283")))
        );
    }

    #[test]
    fn unknown_gpu_keeps_the_stored_fingerprint_only_for_the_same_app_version() {
        let known = "app=1.3.0;gpu=10de:2684:16f310de:a1;drv=32.0.15.6094";
        let unknown = || compose_gpu_environment_fingerprint("1.3.0", None);
        let settle = |probed: String, stored: Option<&str>| {
            settle_gpu_environment_fingerprint(probed, stored)
        };

        // An identified GPU always wins over whatever is stored.
        assert_eq!(settle(known.into(), None), known);
        assert_eq!(settle(known.into(), Some("app=1.3.0;gpu=unknown")), known);
        assert_eq!(
            settle(
                known.into(),
                Some("app=1.3.0;gpu=8086:9a49:00000000:01;drv=1.2.3.4")
            ),
            known
        );

        // Unidentifiable GPU: no evidence of change for the same app version.
        assert_eq!(settle(unknown(), Some(known)), known);
        assert_eq!(settle(unknown(), Some("app=1.3.0;gpu=unknown")), unknown());
        // Nothing stored, an app upgrade, a version that merely shares a
        // prefix, or a pre-fingerprint marker still count as a change.
        assert_eq!(settle(unknown(), None), unknown());
        for stored in [
            "app=1.2.0;gpu=10de:2684:16f310de:a1;drv=32.0.15.6094",
            "app=1.3.01;gpu=10de:2684:16f310de:a1;drv=32.0.15.6094",
            "app=1.3.0",
            "1.3.0",
            "",
        ] {
            assert_eq!(settle(unknown(), Some(stored)), unknown(), "{stored}");
        }
    }

    #[test]
    fn store_breaker_stays_tripped_in_the_same_environment_and_auto_recovers_when_it_changes() {
        let (dir, worker) = temp_worker_state("breaker-auto-heal");
        let version = env!("CARGO_PKG_VERSION");
        // 0xffff is not an assignable PCI vendor, so no real adapter collides.
        let env_for = |app: &str, driver: &str| {
            compose_gpu_environment_fingerprint(
                app,
                Some(&format!("ffff:0001:00000000:00;drv={driver}")),
            )
        };
        let old_env = env_for(version, "1.0.0.1");

        let breaker = open_store_breaker_with(&worker.store, old_env.clone());
        for _ in 0..2 {
            breaker.record_failure("hevc", 1, "simulated crash");
        }
        let tripped = breaker.status_snapshot();
        assert!(!tripped.gpu_allowed);
        assert_eq!((tripped.consecutive_failures, tripped.max_failures), (2, 2));

        // Same TailnetDesk + same driver: every restart stays on the CPU fallback.
        for _ in 0..2 {
            let same = open_store_breaker_with(&worker.store, old_env.clone());
            assert_eq!(same.status_snapshot(), tripped);
            assert!(!same.allow_hevc());
            assert!(same.begin_gpu_attempt("h264", 1).is_none());
        }

        // The GPU vanished (driver crashed to the basic adapter, headless
        // boot): the stored fingerprint is kept, so the trip is kept too.
        let stored = CrashCircuitBreaker::stored_environment_fingerprint(
            worker.store.dir(),
            BreakerRole::ServiceWorker,
        );
        assert_eq!(stored.as_deref(), Some(old_env.as_str()));
        let vanished = settle_gpu_environment_fingerprint(
            compose_gpu_environment_fingerprint(version, None),
            stored.as_deref(),
        );
        let still_tripped = open_store_breaker_with(&worker.store, vanished);
        assert_eq!(still_tripped.status_snapshot(), tripped);

        // GPU driver upgrade: automatic recovery, reported exactly once.
        let new_env = env_for(version, "1.0.0.2");
        let healed = open_store_breaker_with(&worker.store, new_env.clone());
        let snapshot = healed.status_snapshot();
        assert!(snapshot.auto_recovered);
        assert!(snapshot.gpu_allowed);
        assert_eq!(
            (snapshot.consecutive_failures, snapshot.max_failures),
            (0, 2)
        );
        assert_eq!(
            snapshot.environment_fingerprint.as_deref(),
            Some(new_env.as_str())
        );
        assert!(healed.allow_hevc());
        assert!(
            !open_store_breaker_with(&worker.store, new_env)
                .status_snapshot()
                .auto_recovered
        );

        // The production path heals a trip left by a previous TailnetDesk
        // version, whether or not this machine has an identifiable GPU.
        let previous = open_store_breaker_with(&worker.store, env_for("0.0.0-previous", "1.0.0.2"));
        for _ in 0..2 {
            previous.record_failure("hevc", 1, "simulated crash");
        }
        assert!(!previous.allow_gpu());
        let live = open_store_breaker(&worker.store).status_snapshot();
        assert!(live.auto_recovered);
        assert!(live.gpu_allowed);
        assert_eq!(live.consecutive_failures, 0);
        // ...and then keeps its own trips across restarts.
        let live_breaker = open_store_breaker(&worker.store);
        assert!(!live_breaker.status_snapshot().auto_recovered);
        for _ in 0..2 {
            live_breaker.record_failure("hevc", 1, "simulated crash");
        }
        let reopened = open_store_breaker(&worker.store).status_snapshot();
        assert!(!reopened.gpu_allowed);
        assert!(!reopened.auto_recovered);
        assert_eq!(reopened.consecutive_failures, 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn service_breaker_uses_a_five_minute_cooldown_and_resets_after_upgrade() {
        let (dir, worker) = temp_worker_state("breaker-cooldown");
        let cfg = service_breaker_config(build_gpu_environment_fingerprint());
        assert_eq!(cfg.cooldown_secs, Some(300));
        assert_eq!(worker.breaker.status().failure_threshold, 2);
        assert_eq!(
            worker.breaker.state_snapshot().environment_fingerprint,
            cfg.environment_fingerprint
        );
        for _ in 0..2 {
            worker.breaker.record_failure("hevc", 1, "simulated crash");
        }
        let marker = dir.join(BreakerRole::ServiceWorker.marker_file_name());
        let mut tripped = worker.breaker.state_snapshot();
        assert!(!open_store_breaker(&worker.store).allow_hevc());

        // Advance the persisted trip time instead of sleeping for five minutes.
        tripped.tripped_at_unix_secs = Some(now_unix().saturating_sub(300));
        std::fs::write(&marker, serde_json::to_vec(&tripped).unwrap()).unwrap();
        let recovering = open_store_breaker(&worker.store);
        let probe = recovering.begin_gpu_attempt("hevc", 1).unwrap();
        probe.mark_healthy();
        assert_eq!(recovering.status().consecutive_failures, 0);

        tripped.tripped_at_unix_secs = Some(now_unix());
        for previous in [None, Some("older-version".into())] {
            tripped.environment_fingerprint = previous;
            std::fs::write(&marker, serde_json::to_vec(&tripped).unwrap()).unwrap();
            let upgraded = open_store_breaker(&worker.store);
            assert!(upgraded.allow_hevc());
            assert!(upgraded.status_snapshot().auto_recovered);
            assert_eq!(upgraded.status().consecutive_failures, 0);
            assert_eq!(
                upgraded.state_snapshot().environment_fingerprint,
                cfg.environment_fingerprint
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn service_breaker_uses_host_store_dir_only_and_fails_closed_on_invalid_dir() {
        // Valid HostStore directory creates/uses marker inside that directory.
        let (dir, state) = temp_worker_state("breaker-ok");
        assert!(state.breaker.is_persistent());
        assert!(state.breaker.allow_gpu());
        assert!(state.breaker.allow_hevc());
        state.breaker.record_failure("hevc", 1, "test");
        assert!(dir
            .join(BreakerRole::ServiceWorker.marker_file_name())
            .exists());
        state.mark_clean_shutdown();
        let _ = std::fs::remove_dir_all(&dir);

        // Inaccessible path (file where directory is expected) must NOT fall back
        // to temp/LOCALAPPDATA — must return an in-memory GPU-disabled breaker.
        let blocker = std::env::temp_dir().join(format!(
            "tnd-svc-breaker-file-{:016x}",
            rand::random::<u64>()
        ));
        std::fs::write(&blocker, b"not-a-dir").unwrap();
        let bad_store = HostStore::for_dir(blocker.clone(), false);
        let bad_state = WorkerState::new(bad_store);
        assert!(!bad_state.breaker.is_persistent());
        let _ = bad_state.handle_command(WorkerCommand::UpdateOptions {
            options: ServiceHostOptions {
                allow_hevc: true,
                ..bad_state.options()
            },
            retry_hevc: true,
        });
        assert!(!bad_state.breaker.allow_gpu());
        assert!(!bad_state.breaker.allow_hevc());
        let _ = std::fs::remove_file(&blocker);
    }

    #[test]
    fn resume_ticket_allows_media_shrink_rejects_expansion_and_inherits_codec_state() {
        use tailnet_desk_protocol::{CodecFailReason, VideoCodec, VideoCodecPreference};

        let (dir, state) = temp_worker_state("resume-codec");
        let peer = sample_peer();
        let base = vec![EXT_SESSION_RESUME.to_owned(), EXT_DESKTOP_STATE.to_owned()];
        let extra_hevc = vec![EXT_HOST_PRIVACY_PAUSE.to_owned(), EXT_VIDEO_HEVC.to_owned()];
        let extra_no_hevc = vec![EXT_HOST_PRIVACY_PAUSE.to_owned()];
        let caps = vec![Capability::DirtyRectBgra, Capability::H264AnnexB];

        let setup = |orig_extra: Vec<String>, mutate: fn(&codec::CodecControl)| {
            let id = state.reserve_attempt(None).unwrap();
            let (tx, _rx) = oneshot::channel();
            let vdd = TempVddList::default();
            let mut all = base.clone();
            all.extend(orig_extra.iter().cloned());
            let shared = SessionShared::new(
                id.clone(),
                peer.clone(),
                all,
                false,
                state.clone(),
                vdd.clone(),
            );
            mutate(&shared.codec);
            state
                .activate_new_session(
                    &id,
                    SettingsScope::Admin,
                    0,
                    shared.summary(),
                    tx,
                    vdd.clone(),
                )
                .unwrap();
            let token = state
                .issue_resume_ticket(
                    &id,
                    &peer,
                    0,
                    false,
                    base.clone(),
                    orig_extra,
                    shared.codec.resume_handle(),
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
                scope: SettingsScope::Admin,
                auth_mode: t.auth_mode,
                otp_verified: t.otp_verified,
                marker: t.marker.clone(),
                session_id: t.session_id.clone(),
                deadline,
            };
            (slot, token)
        };

        // 1. Keeping videoHevc inherits locked-out / preference CodecSessionState.
        let (slot, token) = setup(extra_hevc.clone(), |c| {
            let t0 = std::time::Instant::now();
            c.on_preference(t0, VideoCodecPreference::H264);
            c.on_feedback(
                t0,
                1,
                VideoCodec::HevcAnnexB,
                CodecFailReason::ResourceExhausted,
            );
            c.on_feedback(
                t0 + Duration::from_secs(1),
                2,
                VideoCodec::HevcAnnexB,
                CodecFailReason::ResourceExhausted,
            );
        });
        let (ok, vdd, _, inherited) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &base,
                &extra_hevc,
                &caps,
                (DesktopKind::Default, None),
                Some(&token),
                true,
            )
            .unwrap();
        assert!(ok);
        assert!(inherited.hevc_locked_out);
        assert_eq!(inherited.preference, VideoCodecPreference::H264);
        let mut all = base.clone();
        all.extend(extra_hevc.iter().cloned());
        let resumed = SessionShared::new(
            slot.session_id.clone(),
            peer.clone(),
            all,
            false,
            state.clone(),
            vdd,
        )
        .with_resumed_codec(Some(inherited));
        assert!(!resumed.codec.hevc_allowed());
        state.finish_session(&slot.session_id);

        // 2. Shrinking media extra (dropping videoHevc) succeeds and forces HEVC off.
        let (slot, token) = setup(extra_hevc.clone(), |_| {});
        assert!(state.resume_fits(&slot, &base, &extra_hevc, &caps));
        assert!(state.resume_fits(&slot, &base, &extra_no_hevc, &caps));
        assert!(!state.resume_fits(&slot, &base, &extra_no_hevc, &caps[..1]));
        let (ok, vdd, _, inherited) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &base,
                &extra_no_hevc,
                &caps,
                (DesktopKind::Default, None),
                Some(&token),
                true,
            )
            .unwrap();
        assert!(ok);
        let mut all_shrunk = base.clone();
        all_shrunk.extend(extra_no_hevc.iter().cloned());
        let resumed = SessionShared::new(
            slot.session_id.clone(),
            peer.clone(),
            all_shrunk,
            false,
            state.clone(),
            vdd,
        )
        .with_resumed_codec(Some(inherited));
        assert!(!resumed.codec.hevc_negotiated());
        assert!(!resumed.codec.hevc_allowed());
        state.finish_session(&slot.session_id);

        // 3. Expanding media extra (adding videoHevc) is rejected.
        let (slot, token) = setup(extra_no_hevc.clone(), |_| {});
        assert!(!state.resume_fits(&slot, &base, &extra_hevc, &caps));
        let (ok, _, _, _) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &base,
                &extra_hevc,
                &caps,
                (DesktopKind::Default, None),
                Some(&token),
                true,
            )
            .unwrap();
        assert!(!ok);
        state.finish_session(&slot.session_id);

        // 4. Changing non-media extra (dropping hostPrivacyPause) is rejected.
        let (slot, token) = setup(extra_hevc.clone(), |_| {});
        assert!(!state.resume_fits(&slot, &base, &[EXT_VIDEO_HEVC.to_owned()], &caps));
        let (ok, _, _, _) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &base,
                &[EXT_VIDEO_HEVC.to_owned()],
                &caps,
                (DesktopKind::Default, None),
                Some(&token),
                true,
            )
            .unwrap();
        assert!(!ok);
        state.finish_session(&slot.session_id);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_with_codec_state_re_evaluates_peer_inbound_policy_and_rejects_blocked_or_revoked() {
        use tailnet_desk_protocol::{CodecFailReason, VideoCodec, VideoCodecPreference};

        let (dir, state) = temp_worker_state("resume-policy-codec");
        state.store.ensure_dir().unwrap();
        let peer = sample_peer();
        let base = vec![EXT_SESSION_RESUME.to_owned(), EXT_DESKTOP_STATE.to_owned()];
        let extra_hevc = vec![EXT_HOST_PRIVACY_PAUSE.to_owned(), EXT_VIDEO_HEVC.to_owned()];
        let caps = vec![Capability::DirtyRectBgra, Capability::H264AnnexB];

        // Opt-in HEVC so sessions start with HEVC enabled and record CodecSessionState.
        let mut opts = state.options();
        opts.allow_hevc = true;
        state.set_options(opts);

        let start_hevc_session = |auth_mode: AuthMode, devices: DeviceSession| {
            let id = state.reserve_attempt(None).unwrap();
            let (tx, rx) = oneshot::channel();
            let vdd = TempVddList::default();
            let mut all = base.clone();
            all.extend(extra_hevc.iter().cloned());
            let shared = SessionShared::new(
                id.clone(),
                peer.clone(),
                all,
                false,
                state.clone(),
                vdd.clone(),
            );
            let t0 = std::time::Instant::now();
            shared.codec.on_preference(t0, VideoCodecPreference::H264);
            shared
                .codec
                .on_feedback(t0, 0, VideoCodec::HevcAnnexB, CodecFailReason::DecodeError);
            state
                .activate_new_session_for_peer(
                    &id,
                    SettingsScope::Admin,
                    0,
                    peer.clone(),
                    AdmissionTags::Verified,
                    auth_mode,
                    DesktopKind::Default,
                    shared.summary(),
                    tx,
                    vdd.clone(),
                    shared.codec.clone(),
                )
                .unwrap();
            let token = state
                .issue_resume_ticket_with_auth(
                    &id,
                    &peer,
                    0,
                    auth_mode,
                    false,
                    false,
                    base.clone(),
                    extra_hevc.clone(),
                    shared.codec.resume_handle(),
                    &caps,
                    vdd.clone(),
                    devices,
                )
                .unwrap();
            let slot = {
                let mut inner = state.inner.lock().unwrap();
                inner.active.as_mut().unwrap().summary.state = "reconnecting".into();
                let deadline = Instant::now() + RESUME_GRACE;
                let t = inner.resume.as_mut().unwrap();
                t.expires_at = Some(deadline);
                ResumeSlot {
                    scope: SettingsScope::Admin,
                    auth_mode: t.auth_mode,
                    otp_verified: t.otp_verified,
                    marker: t.marker.clone(),
                    session_id: t.session_id.clone(),
                    deadline,
                }
            };
            (slot, token, shared, rx)
        };

        // 1) Peer becomes Blocked after ticket issuance (carrying HEVC CodecSessionState):
        //    consume_resume_ticket MUST re-evaluate PeerInboundPolicy and reject.
        let (slot, token, shared, _rx) =
            start_hevc_session(AuthMode::HostApprovalPopup, DeviceSession::default());
        state
            .store
            .set_peer_inbound_policy(
                &peer.tailnet_name,
                &peer.peer_id,
                &peer.host_name,
                &peer.tailscale_ip.to_string(),
                PeerInboundPolicy::Blocked,
            )
            .unwrap();
        let (ok, vdd, _, inherited) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &base,
                &extra_hevc,
                &caps,
                (DesktopKind::Default, None),
                Some(&token),
                true,
            )
            .unwrap();
        assert!(
            !ok,
            "Blocked peer must be rejected on SessionResume even with valid HEVC codec state"
        );
        assert_eq!(inherited.preference, VideoCodecPreference::H264);
        // Even if an activation raced after consume, activate_resumed_session_for_peer rejects too.
        let (tx_r, _rx_r) = oneshot::channel();
        assert_eq!(
            state
                .activate_resumed_session_for_peer(
                    SettingsScope::Admin,
                    peer.clone(),
                    AdmissionTags::Verified,
                    AuthMode::HostApprovalPopup,
                    DesktopKind::Default,
                    shared.summary(),
                    tx_r,
                    vdd,
                    shared.codec.clone(),
                    0,
                )
                .unwrap_err(),
            "Connection declined"
        );
        state.finish_session(&slot.session_id);

        // Reset policy to Default for next check.
        state
            .store
            .set_peer_inbound_policy(
                &peer.tailnet_name,
                &peer.peer_id,
                &peer.host_name,
                &peer.tailscale_ip.to_string(),
                PeerInboundPolicy::Default,
            )
            .unwrap();

        // 2) Policy tightened to AlwaysApprove after UnattendedPin HEVC ticket was issued:
        //    both consume_resume_ticket and activate_resumed_session_for_peer MUST reject.
        let (slot, token, shared, _rx) =
            start_hevc_session(AuthMode::UnattendedPin, DeviceSession::default());
        state
            .store
            .set_peer_inbound_policy(
                &peer.tailnet_name,
                &peer.peer_id,
                &peer.host_name,
                &peer.tailscale_ip.to_string(),
                PeerInboundPolicy::AlwaysApprove,
            )
            .unwrap();
        let (ok, vdd, _, _) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &base,
                &extra_hevc,
                &caps,
                (DesktopKind::Default, None),
                Some(&token),
                true,
            )
            .unwrap();
        assert!(
            !ok,
            "AlwaysApprove peer must not resume a PIN session carrying HEVC codec state"
        );
        let (tx_r, _rx_r) = oneshot::channel();
        assert_eq!(
            state
                .activate_resumed_session_for_peer(
                    SettingsScope::Admin,
                    peer.clone(),
                    AdmissionTags::Verified,
                    AuthMode::UnattendedPin,
                    DesktopKind::Default,
                    shared.summary(),
                    tx_r,
                    vdd,
                    shared.codec.clone(),
                    0,
                )
                .unwrap_err(),
            "Connection declined"
        );
        state.finish_session(&slot.session_id);

        // Reset policy to Default for revoked-device check.
        state
            .store
            .set_peer_inbound_policy(
                &peer.tailnet_name,
                &peer.peer_id,
                &peer.host_name,
                &peer.tailscale_ip.to_string(),
                PeerInboundPolicy::Default,
            )
            .unwrap();

        // 3) RememberedDevice grant revoked before SessionResume (with HEVC CodecSessionState):
        //    consume_resume_ticket MUST reject the revoked peer.
        state.store.set_remember_policy(true).unwrap();
        let now = now_unix();
        let fp = "ab".repeat(32);
        let dev_attempt = DeviceAttempt::prepare(
            state.store.clone(),
            &peer,
            Some("host-self"),
            &fp,
            false,
            now,
        )
        .unwrap();
        let offer = dev_attempt.offer(now).unwrap();
        let devices = DeviceSession::default();
        let secret = "c".repeat(64);
        assert!(offer
            .accept(&devices, store::device_digest(&secret), now)
            .is_some());
        let (slot, token, _shared, _rx) = start_hevc_session(AuthMode::RememberedDevice, devices);
        assert_eq!(
            state
                .store
                .revoke_remembered_for_peer_with_retry(&peer.tailnet_name, &peer.peer_id)
                .unwrap(),
            1
        );
        let (ok, _, _, _) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &base,
                &extra_hevc,
                &caps,
                (DesktopKind::Default, None),
                Some(&token),
                true,
            )
            .unwrap();
        assert!(
            !ok,
            "Revoked remembered device must be rejected on SessionResume"
        );
        state.finish_session(&slot.session_id);

        // 4) EnforcePeerPolicy(Blocked) on an active session closes MediaGate immediately.
        let id = state.reserve_attempt(None).unwrap();
        let (tx, mut cancel_rx) = oneshot::channel();
        let vdd = TempVddList::default();
        let shared = SessionShared::new(
            id.clone(),
            peer.clone(),
            base.clone(),
            false,
            state.clone(),
            vdd.clone(),
        );
        let ep = shared.privacy.activate_session(DesktopKind::Default, false);
        assert!(shared.privacy.allow_video_for_epoch(ep));
        state
            .activate_new_session_for_peer(
                &id,
                SettingsScope::Admin,
                0,
                peer.clone(),
                AdmissionTags::Verified,
                AuthMode::HostApprovalPopup,
                DesktopKind::Default,
                shared.summary(),
                tx,
                vdd,
                shared.codec.clone(),
            )
            .unwrap();
        let (reply, _) = state.handle_command(WorkerCommand::EnforcePeerPolicy {
            network: peer.tailnet_name.clone(),
            peer_id: peer.peer_id.clone(),
            policy: EffectiveInboundPolicy::Blocked,
        });
        assert!(matches!(reply, WorkerReply::Ack { ok: true, .. }));
        assert!(cancel_rx.try_recv().is_ok());
        assert!(
            !shared.privacy.allow_video_for_epoch(ep),
            "EnforcePeerPolicy(Blocked) must atomically close MediaGate"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runtime_allow_hevc_kill_switch_defaults_off_and_downgrades_active_and_resumed_sessions() {
        let (dir, state) = temp_worker_state("hevc-kill-switch");
        let peer = sample_peer();
        let base = vec![EXT_SESSION_RESUME.to_owned(), EXT_DESKTOP_STATE.to_owned()];
        let extra_offer = vec![EXT_HOST_PRIVACY_PAUSE.to_owned(), EXT_VIDEO_HEVC.to_owned()];
        let caps = vec![Capability::DirtyRectBgra, Capability::H264AnnexB];

        // 1) Default config MUST be allow_hevc = false (Fail-Closed even when GPU probe is verified).
        assert!(!state.allows_hevc());
        assert!(matches!(
            state.snapshot(),
            WorkerReply::Snapshot(s) if !s.allow_hevc
        ));
        let (_, default_extra) = negotiate_host_hello_extensions(
            &base,
            &extra_offer,
            &caps,
            host_hevc_effective(&state.options(), true),
        );
        assert!(
            !default_extra.iter().any(|e| e == EXT_VIDEO_HEVC),
            "Default OFF config must never advertise videoHevc even on a verified AMD 780M GPU"
        );

        // 2) Opt-in ON via UpdateOptions enables conditional HEVC advertisement when GPU verified.
        let mut opts = state.options();
        opts.allow_hevc = true;
        let (reply, _) = state.handle_command(WorkerCommand::UpdateOptions {
            options: opts.clone(),
            retry_hevc: true,
        });
        assert!(matches!(reply, WorkerReply::Ack { ok: true, .. }));
        assert!(state.allows_hevc());
        assert!(matches!(
            state.snapshot(),
            WorkerReply::Snapshot(s) if s.allow_hevc
        ));
        let (sel_base, sel_extra) = negotiate_host_hello_extensions(
            &base,
            &extra_offer,
            &caps,
            host_hevc_effective(&state.options(), true),
        );
        assert!(sel_extra.iter().any(|e| e == EXT_VIDEO_HEVC));
        // Unverified GPU stays Fail-Closed even when allow_hevc = true.
        let (_, unverified_extra) = negotiate_host_hello_extensions(
            &base,
            &extra_offer,
            &caps,
            host_hevc_effective(&state.options(), false),
        );
        assert!(!unverified_extra.iter().any(|e| e == EXT_VIDEO_HEVC));

        // 3) Start an active HEVC session and issue a resume ticket.
        let id = state.reserve_attempt(None).unwrap();
        let (tx, _rx) = oneshot::channel();
        let vdd = TempVddList::default();
        let mut all = sel_base.clone();
        all.extend(sel_extra.iter().cloned());
        let shared = SessionShared::new(
            id.clone(),
            peer.clone(),
            all,
            false,
            state.clone(),
            vdd.clone(),
        );
        assert!(shared.codec.hevc_allowed());
        state
            .activate_new_session_for_peer(
                &id,
                SettingsScope::Admin,
                0,
                peer.clone(),
                AdmissionTags::Verified,
                AuthMode::HostApprovalPopup,
                DesktopKind::Default,
                shared.summary(),
                tx,
                vdd.clone(),
                shared.codec.clone(),
            )
            .unwrap();
        let token = state
            .issue_resume_ticket_with_auth(
                &id,
                &peer,
                0,
                AuthMode::HostApprovalPopup,
                false,
                false,
                sel_base.clone(),
                sel_extra.clone(),
                shared.codec.resume_handle(),
                &caps,
                vdd,
                DeviceSession::default(),
            )
            .unwrap();

        // 4) Toggle allow_hevc true -> false at runtime:
        //    - Active session immediately downgrades to H.264.
        //    - New HelloAck omits videoHevc.
        //    - SessionResume cleanly shrinks extra_extensions (dropping videoHevc) and pins H.264.
        opts.allow_hevc = false;
        state.set_options(opts.clone());
        assert!(!state.allows_hevc());
        assert!(matches!(
            state.snapshot(),
            WorkerReply::Snapshot(s) if !s.allow_hevc
        ));
        assert!(
            !shared.codec.hevc_allowed(),
            "Runtime toggle true->false must immediately lock active session to H.264"
        );
        let (resume_base, resume_extra) = negotiate_host_hello_extensions(
            &sel_base,
            &sel_extra,
            &caps,
            host_hevc_effective(&state.options(), true),
        );
        assert!(!resume_extra.iter().any(|e| e == EXT_VIDEO_HEVC));

        let slot = {
            let mut inner = state.inner.lock().unwrap();
            inner.active.as_mut().unwrap().summary.state = "reconnecting".into();
            let deadline = Instant::now() + RESUME_GRACE;
            let t = inner.resume.as_mut().unwrap();
            t.expires_at = Some(deadline);
            ResumeSlot {
                scope: SettingsScope::Admin,
                auth_mode: t.auth_mode,
                otp_verified: t.otp_verified,
                marker: t.marker.clone(),
                session_id: t.session_id.clone(),
                deadline,
            }
        };
        let (ok, vdd, _, inherited) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &resume_base,
                &resume_extra,
                &caps,
                (DesktopKind::Default, None),
                Some(&token),
                true,
            )
            .unwrap();
        assert!(ok, "SessionResume with shrunk videoHevc must succeed");
        assert!(inherited.hevc_locked_out);
        let mut resumed_all = resume_base.clone();
        resumed_all.extend(resume_extra.iter().cloned());
        let resumed = SessionShared::new(
            slot.session_id.clone(),
            peer,
            resumed_all,
            false,
            state.clone(),
            vdd,
        )
        .with_resumed_codec(Some(inherited));
        assert!(!resumed.codec.hevc_negotiated());
        assert!(!resumed.codec.hevc_allowed());
        state.finish_session(&slot.session_id);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn admin_scope_pre_login_winlogon_permits_without_active_console_and_holds_when_disallowed() {
        use DesktopKind::{Default, ScreenSaver, Unknown, Winlogon};
        use ScopeCheck::{Held, Missing, Ready};

        // Pre-login boot state: active_console() == None.
        // P2-1 invariant: when pre_login_access_enabled == false, even Admin MUST reject
        // boot-time pre-login Winlogon (active == None), while still permitting logged-in UAC
        // (active == Some(_)) and Default desktop.
        let logged_in = Some(SettingsScope::Console([3; 32]));
        assert!(permits_desktop(
            SettingsScope::Admin,
            Winlogon,
            || None,
            true,
            true
        ));
        assert!(!permits_desktop(
            SettingsScope::Admin,
            Winlogon,
            || None,
            true,
            false
        ));
        assert!(permits_desktop(
            SettingsScope::Admin,
            Winlogon,
            || logged_in,
            true,
            false
        ));
        assert!(permits_desktop(
            SettingsScope::Admin,
            Default,
            || None,
            false,
            false
        ));
        assert_eq!(
            ScopeCheck::desktop_with_prelogin(SettingsScope::Admin, Winlogon, || None, true, false),
            Missing
        );
        assert_eq!(
            ScopeCheck::desktop_with_prelogin(
                SettingsScope::Admin,
                Winlogon,
                || logged_in,
                true,
                false
            ),
            Ready
        );
        assert!(permits_desktop(
            SettingsScope::Admin,
            Winlogon,
            || None,
            true,
            true
        ));
        assert!(!permits_desktop(
            SettingsScope::Admin,
            Winlogon,
            || None,
            false,
            true
        ));
        assert!(permits_desktop(
            SettingsScope::Admin,
            Default,
            || None,
            false,
            true
        ));
        assert!(!permits_desktop(
            SettingsScope::Admin,
            ScreenSaver,
            || None,
            true,
            true
        ));

        // ScopeCheck for Admin matches Winlogon -> Unknown (brief logon) -> Default continuity,
        // while holding on ScreenSaver and Winlogon when allow_uac is off.
        assert_eq!(
            ScopeCheck::desktop(SettingsScope::Admin, Winlogon, || None, true),
            Ready
        );
        assert_eq!(
            ScopeCheck::desktop(SettingsScope::Admin, Winlogon, || None, false),
            Held
        );
        assert_eq!(
            ScopeCheck::desktop(SettingsScope::Admin, ScreenSaver, || None, true),
            Held
        );
        assert_eq!(
            ScopeCheck::desktop(SettingsScope::Admin, Unknown, || None, true),
            Missing
        );
        assert_eq!(
            ScopeCheck::desktop(SettingsScope::Admin, Default, || None, true),
            Ready
        );

        // Admin config + Admin PIN yield Admin session scope and allow Winlogon auth.
        assert!(
            session_scope(SettingsScope::Admin, SettingsScope::Admin) == Some(SettingsScope::Admin)
        );
        assert!(can_authenticate_on_winlogon(
            SettingsScope::Admin,
            true,
            Some(SettingsScope::Admin),
            None
        ));
        // Console PIN on Admin host narrows to Console, so active_console == None is still blocked.
        let user = SettingsScope::Console([9; 32]);
        assert!(session_scope(SettingsScope::Admin, user) == Some(user));
        assert!(!permits_desktop(user, Winlogon, || None, true, true));

        // Verify store load_config / load_pin pass for Admin-scoped entries even without console match.
        let dir = std::env::temp_dir().join(format!(
            "tnd-prelogin-admin-store-{:016x}",
            rand::random::<u64>()
        ));
        let store = HostStore::for_dir(dir.clone(), false);
        let mut options = store::default_host_options();
        options.allow_uac_control = true;
        let cfg = crate::HostConfig {
            enabled: true,
            pre_login_access_enabled: true,
            options,
            ..crate::HostConfig::default()
        };
        let pin = PinCredential::from_pin("246810").unwrap();
        store.save_config(&cfg).unwrap();
        store.save_pin(&pin).unwrap();
        let loaded_cfg = store.load_config().unwrap();
        assert!(loaded_cfg.enabled);
        assert!(loaded_cfg.pre_login_access_enabled);
        assert!(loaded_cfg.options.allow_uac_control);
        assert!(!loaded_cfg.options.allow_hevc);
        assert!(store.load_pin().unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn blocked_and_always_approve_peers_cannot_connect_on_prelogin_winlogon() {
        let (dir, state) = temp_worker_state("winlogon-peer-policy");
        let pin = PinCredential::from_pin("135791").unwrap();
        state.store.save_pin(&pin).unwrap();
        assert!(state.reload_pin());

        let peer = VerifiedPeer {
            peer_id: "peer-restricted".into(),
            tailnet_name: "home.ts.net".into(),
            tags: vec![],
            tags_verified: true,
            tailscale_ip: Ipv4Addr::new(100, 64, 9, 9),
            host_name: "RESTRICTED-PC".into(),
            dns_name: "restricted.home.ts.net.".into(),
            verified_at_unix: now_unix(),
            ttl_secs: 300,
        };
        let summary = ServiceHostSession {
            session_id: "sess-winlogon".into(),
            peer_id: peer.peer_id.clone(),
            peer_name: peer.host_name.clone(),
            peer_ip: peer.tailscale_ip.to_string(),
            state: "connected".into(),
            view_only: false,
            active_desktop: DesktopKind::Winlogon,
            uac_control_active: true,
            privacy_paused: false,
            pause: None,
            host_curtain_active: false,
            origin_auth_mode: None,
            otp_verified: false,
        };

        // Blocked peer is rejected on Winlogon even with Admin scope + UnattendedPin.
        state
            .store
            .set_peer_inbound_policy(
                &peer.tailnet_name,
                &peer.peer_id,
                &peer.host_name,
                &peer.tailscale_ip.to_string(),
                PeerInboundPolicy::Blocked,
            )
            .unwrap();
        let attempt = state.reserve_attempt(None).unwrap();
        let pin_gen = state.inner.lock().unwrap().pin_generation;
        let (tx, _rx) = oneshot::channel();
        let res = state.activate_new_session_for_peer(
            &attempt,
            SettingsScope::Admin,
            pin_gen,
            peer.clone(),
            AdmissionTags::Verified,
            AuthMode::UnattendedPin,
            DesktopKind::Winlogon,
            summary.clone(),
            tx,
            Arc::default(),
            Arc::new(codec::CodecControl::new(
                false,
                None,
                std::time::Instant::now(),
            )),
        );
        assert_eq!(res.unwrap_err(), "Connection declined");
        state.release_attempt(&attempt);

        // AlwaysApprove peer is also rejected on Winlogon even with Admin scope + UnattendedPin
        // or HostApprovalPopup (approval popups cannot display on Winlogon).
        state
            .store
            .set_peer_inbound_policy(
                &peer.tailnet_name,
                &peer.peer_id,
                &peer.host_name,
                &peer.tailscale_ip.to_string(),
                PeerInboundPolicy::AlwaysApprove,
            )
            .unwrap();
        for mode in [AuthMode::UnattendedPin, AuthMode::HostApprovalPopup] {
            let attempt = state.reserve_attempt(None).unwrap();
            let pin_gen = state.inner.lock().unwrap().pin_generation;
            let (tx, _rx) = oneshot::channel();
            let res = state.activate_new_session_for_peer(
                &attempt,
                SettingsScope::Admin,
                pin_gen,
                peer.clone(),
                AdmissionTags::Verified,
                mode,
                DesktopKind::Winlogon,
                summary.clone(),
                tx,
                Arc::default(),
                Arc::new(codec::CodecControl::new(
                    false,
                    None,
                    std::time::Instant::now(),
                )),
            );
            assert_eq!(res.unwrap_err(), "Connection declined");
            state.release_attempt(&attempt);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn listener_backoff_ramps_exponentially_caps_at_5s_and_resets() {
        let mut backoff = ListenerBackoff::new();
        assert_eq!(backoff.next_delay(), Duration::from_millis(500));
        assert_eq!(backoff.next_delay(), Duration::from_millis(1000));
        assert_eq!(backoff.next_delay(), Duration::from_millis(2000));
        assert_eq!(backoff.next_delay(), Duration::from_millis(4000));
        assert_eq!(backoff.next_delay(), Duration::from_millis(5000));
        assert_eq!(backoff.next_delay(), Duration::from_millis(5000));
        backoff.reset();
        assert_eq!(backoff.next_delay(), Duration::from_millis(500));
    }

    type Screens = fn(bool) -> Result<(MultiMonitorCaptureManager, Vec<MonitorInfo>), String>;
    thread_local! {
        static SCREENS: std::cell::Cell<Option<Screens>> = const { std::cell::Cell::new(None) };
    }

    /// What this test sees instead of the screens of this PC.
    pub(super) fn screens_of_test() -> Option<Screens> {
        SCREENS.get()
    }

    /// Each way in which a connection ends before the session, from the greeting to the last
    /// answer that the viewer really gets.
    #[tokio::test]
    async fn a_connection_that_ends_before_the_session_says_why() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Case {
            Off,
            NoCapture,
            NoAnswer,
            OldTicket,
            NoTicket,
            UnknownDevice,
            DeviceBlockedAfterHello,
            Stopping,
        }
        if query_active_input_desktop().ok() != Some(DesktopKind::Default) {
            eprintln!("skipped: the interactive desktop is locked or unavailable");
            return;
        }
        let pin = PinCredential::from_pin("849271").unwrap();
        let error = |code, message: &str| WireMessage::Error {
            code,
            message: message.into(),
        };
        for (case, answer, ended, events) in [
            (
                Case::Off,
                Some(error(ErrorCode::PeerRejected, "Host disabled")),
                Err("Host disabled"),
                &[][..],
            ),
            (
                Case::NoCapture,
                Some(error(
                    ErrorCode::DesktopAccessDenied,
                    "Screen capture unavailable",
                )),
                Err("0x887A0004 private"),
                &[],
            ),
            // Only a viewer whose connection stands still sends nothing in this time.
            (Case::NoAnswer, None, Err("Authentication timeout"), &[]),
            (
                Case::OldTicket,
                Some(refused_reply(AuthStatus::Rejected, None, false)),
                Ok(()),
                &["authFailed"],
            ),
            (
                Case::NoTicket,
                None,
                Err("Resume unavailable"),
                &["authFailed"],
            ),
            (
                Case::UnknownDevice,
                Some(refused_reply(AuthStatus::Rejected, None, false)),
                Ok(()),
                &["authFailed"],
            ),
            (
                Case::DeviceBlockedAfterHello,
                Some(store::inbound_declined()),
                Ok(()),
                &["blockedPeer"],
            ),
            (Case::Stopping, None, Err("Worker stopping"), &[]),
        ] {
            let (dir, state) = temp_worker_state("refused-before-session");
            let config = crate::HostConfig {
                enabled: case != Case::Off,
                ..crate::HostConfig::default()
            };
            state.store.save_config(&config).unwrap();
            state.store.save_pin(&pin).unwrap();
            assert!(state.reload_pin());
            state.inner.lock().unwrap().pin_generation = 0;
            let peer = sample_peer();
            if matches!(case, Case::OldTicket | Case::Stopping) {
                let _ = live_session(&state, &peer, AuthMode::UnattendedPin);
                lose_connection(&state, &peer);
            }
            SCREENS.set(Some(if case == Case::NoCapture {
                |_| Err("0x887A0004 private".into())
            } else {
                |_| {
                    Ok((
                        MultiMonitorCaptureManager::new().unwrap(),
                        vec![MonitorInfo {
                            id: 0,
                            name: "DISPLAY1".into(),
                            origin_x: 0,
                            origin_y: 0,
                            width: 1920,
                            height: 1080,
                            dpi_scale_percent: 100,
                            is_primary: true,
                            is_virtual: false,
                        }],
                    ))
                }
            }));
            let hello = WireMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                client_name: "TailnetDesk".into(),
                peer_id: String::new(),
                capabilities: Vec::new(),
                extensions: vec![EXT_SESSION_RESUME.into()],
                extra_extensions: Vec::new(),
            };
            let scope = HostScope {
                ip: Ipv4Addr::new(100, 64, 0, 1),
                network: peer.tailnet_name.clone(),
                self_peer_id: None,
                host_name: "host".into(),
            };
            let permits = PreAuthLimiter::new(1, 1);
            let permit = permits.try_acquire(peer.tailscale_ip.into()).unwrap();
            let (host, mut viewer) = tokio::io::duplex(64 * 1024);
            let host = handle_incoming(
                state.clone(),
                scope,
                "f".repeat(64),
                host,
                peer,
                hello,
                permit,
            );
            let viewer = async {
                let mut last = None;
                while let Ok(packet) = session::read_packet(&mut viewer, 64 * 1024).await {
                    let (message, _) = tailnet_desk_protocol::decode_wire_message(&packet).unwrap();
                    let greeted = matches!(message, WireMessage::HelloAck { .. });
                    last = (!greeted).then_some(packet.to_vec());
                    if greeted && case == Case::NoAnswer {
                        tokio::time::pause();
                        tokio::time::advance(Duration::from_secs(5)).await;
                        tokio::time::resume();
                    }
                    if greeted && case != Case::NoAnswer {
                        if case == Case::Stopping {
                            // Same proof as OldTicket, but the host stopped before it arrived.
                            state.close_admission();
                        }
                        if case == Case::DeviceBlockedAfterHello {
                            state
                                .store
                                .change_peer_tag_policy(&tag_policy(&["tag:office"]))
                                .unwrap();
                        }
                        let mode = match case {
                            Case::UnknownDevice | Case::DeviceBlockedAfterHello => {
                                AuthMode::RememberedDevice
                            }
                            _ => AuthMode::SessionResume,
                        };
                        let request = WireMessage::AuthRequest {
                            mode,
                            pin_or_token: Some("0".repeat(64)),
                            otp_code: None,
                            requester_label: "TailnetDesk".into(),
                        };
                        let bytes = tailnet_desk_protocol::encode_wire_message(&request).unwrap();
                        tokio::io::AsyncWriteExt::write_all(&mut viewer, &bytes)
                            .await
                            .unwrap();
                    }
                }
                last
            };
            let both = async { tokio::join!(host, viewer) };
            let (result, last) = timeout(Duration::from_secs(30), both).await.unwrap();
            SCREENS.set(None);
            assert_eq!(result, ended.map_err(str::to_owned), "{case:?}");
            let answer = answer.map(|a| tailnet_desk_protocol::encode_wire_message(&a).unwrap());
            assert_eq!(last, answer, "{case:?}");
            let log = state.store.read_security_log(now_unix()).unwrap();
            // Without those of the session that the old ticket is from.
            let seen: Vec<_> = log
                .into_iter()
                .map(|e| e.event)
                .filter(|event| !event.starts_with("session"))
                .collect();
            assert_eq!(seen, events, "{case:?}");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_refused_viewer_learns_the_reason_but_no_error_details() {
        for (refusal, code, reason) in [
            (
                Refusal::HostDisabled,
                ErrorCode::PeerRejected,
                "Host disabled",
            ),
            (
                Refusal::CaptureUnavailable,
                ErrorCode::DesktopAccessDenied,
                "Screen capture unavailable",
            ),
            (
                Refusal::NoAuthMode,
                ErrorCode::PeerRejected,
                "No authentication mode available",
            ),
        ] {
            let (mut host, mut viewer) = tokio::io::duplex(4096);
            let detail = "0x887A0004 private".to_owned();
            let result = refuse::<()>(&mut host, refusal, detail.clone()).await;
            assert_eq!(result.unwrap_err(), detail);
            let bytes = session::read_packet(&mut viewer, 4096).await.unwrap();
            let (answer, _) = tailnet_desk_protocol::decode_wire_message(&bytes).unwrap();
            let WireMessage::Error {
                code: sent,
                message,
            } = answer
            else {
                panic!("not an error: {answer:?}");
            };
            assert_eq!((sent, message.as_str()), (code, reason));
        }
    }

    #[tokio::test]
    async fn an_automatic_reconnect_gets_no_final_answer_when_capture_is_not_ready() {
        for (client_name, resuming, answered) in [
            ("TailnetDesk".to_owned(), false, true),
            ("TailnetDesk".to_owned(), true, false),
            (store::reconnect_client_name("previous"), false, false),
        ] {
            let (mut host, mut viewer) = tokio::io::duplex(4096);
            let error = "not ready".to_owned();
            let result = refuse_capture::<()>(&mut host, resuming, &client_name, error).await;
            assert_eq!(result.unwrap_err(), "not ready");
            drop(host);
            let answer = session::read_packet(&mut viewer, 4096).await;
            assert_eq!(answer.is_ok(), answered, "{client_name}");
        }
    }

    #[test]
    fn initial_capture_retries_boot_transients_and_allows_headless_recovery() {
        let mut sleeps = Vec::new();
        let mut calls = 0usize;
        let sample = MonitorInfo {
            id: 0,
            name: "DISPLAY1".into(),
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
            dpi_scale_percent: 100,
            is_primary: true,
            is_virtual: false,
        };
        let recovered = enumerate_initial_monitors_with(
            || {
                calls += 1;
                match calls {
                    1 => Err(CaptureError::DesktopSwitchAccessLost),
                    2 => Err(CaptureError::Backend("boot dxgi not ready".into())),
                    3 => Ok(Vec::new()),
                    _ => Ok(vec![sample.clone()]),
                }
            },
            |d| sleeps.push(d),
        )
        .unwrap();
        assert_eq!(recovered, vec![sample]);
        assert_eq!(
            sleeps,
            vec![
                Duration::from_millis(100),
                Duration::from_millis(200),
                Duration::from_millis(300),
            ]
        );

        // Persistent NoActiveOutputs resolves to empty Vec for EXT_VIRTUAL_DISPLAY headless recovery.
        let headless =
            enumerate_initial_monitors_with(|| Err(CaptureError::NoActiveOutputs), |_| ()).unwrap();
        assert!(headless.is_empty());

        // Persistent Backend error still fails closed.
        let err = enumerate_initial_monitors_with(
            || Err(CaptureError::Backend("fatal graphics error".into())),
            |_| (),
        )
        .unwrap_err();
        assert!(err.contains("fatal graphics error"));
    }

    #[tokio::test]
    async fn winlogon_to_default_login_transition_advances_media_epoch_without_disconnect() {
        let (dir, state) = temp_worker_state("winlogon-to-default");
        let peer = VerifiedPeer {
            peer_id: "peer-login".into(),
            tailnet_name: "home.ts.net".into(),
            tags: vec![],
            tags_verified: true,
            tailscale_ip: Ipv4Addr::new(100, 64, 1, 20),
            host_name: "LAPTOP".into(),
            dns_name: "laptop.home.ts.net.".into(),
            verified_at_unix: now_unix(),
            ttl_secs: 300,
        };
        let monitor = MonitorInfo {
            id: 0,
            name: "DISPLAY1".into(),
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
            dpi_scale_percent: 100,
            is_primary: true,
            is_virtual: false,
        };
        let shared = Arc::new(SessionShared::new(
            "sess-boot-login".into(),
            peer,
            vec![
                EXT_DESKTOP_STATE.into(),
                EXT_VIRTUAL_DISPLAY.into(),
                EXT_MULTI_MONITOR_STREAM.into(),
            ],
            false,
            state.clone(),
            Arc::default(),
        ));

        // 1. Session starts on Winlogon (pre-login screen) with allow_uac = true.
        let mut initial = session::SessionSnapshot::initial(vec![monitor.clone()], true);
        initial.desktop = DesktopKind::Winlogon;
        let epoch0 = shared.privacy.media_epoch();
        let plan_winlogon = session::plan_desktop_transition(
            &initial,
            DesktopKind::Winlogon,
            true,
            vec![monitor.clone()],
            None,
            false,
            false,
            true,
            true,
        )
        .unwrap();
        assert!(!plan_winlogon.held);
        assert_eq!(plan_winlogon.next.desktop, DesktopKind::Winlogon);
        assert_eq!(plan_winlogon.next.epoch, 1);
        shared.apply_transition(
            plan_winlogon.next.epoch,
            plan_winlogon.next.desktop,
            plan_winlogon.next.allow_uac,
            plan_winlogon.held,
            true,
            session::VddPermissions::default(),
        );
        // MediaGate epoch advances on Winlogon transition; desktop stays held until ACK(1).
        let epoch1 = shared.privacy.media_epoch();
        assert!(epoch1 > epoch0);
        assert!(shared.is_held());
        assert!(shared.summary().uac_control_active);
        shared.ack_epoch(1, DesktopKind::Winlogon, true);
        assert!(!shared.is_held());
        assert_eq!(shared.privacy.video_epoch_if_allowed(), Some(epoch1));

        // 2. User logs in: Winlogon -> Default desktop switch + monitor mode change (e.g. 2560x1440).
        let post_login_monitor = MonitorInfo {
            width: 2560,
            height: 1440,
            ..monitor
        };
        let plan_default = session::plan_desktop_transition(
            &plan_winlogon.next,
            DesktopKind::Default,
            true,
            vec![post_login_monitor],
            None,
            false,
            false,
            true,
            true,
        )
        .unwrap();
        assert!(!plan_default.held);
        assert_eq!(plan_default.next.desktop, DesktopKind::Default);
        assert_eq!(plan_default.next.epoch, 2);
        assert!(plan_default.messages.iter().any(|m| matches!(
            m,
            WireMessage::DesktopStateChanged {
                epoch: 2,
                desktop: DesktopKind::Default,
                controllable: true,
                ..
            }
        )));
        assert!(plan_default
            .messages
            .iter()
            .any(|m| matches!(m, WireMessage::MonitorLayoutChanged { epoch: 2, .. })));
        assert!(plan_default
            .messages
            .iter()
            .any(|m| matches!(m, WireMessage::StateBarrier { epoch: 2 })));

        shared.apply_transition(
            plan_default.next.epoch,
            plan_default.next.desktop,
            plan_default.next.allow_uac,
            plan_default.held,
            true,
            session::VddPermissions::default(),
        );
        // MediaGate epoch MUST advance across Winlogon -> Default and hold until ACK(2).
        let epoch2 = shared.privacy.media_epoch();
        assert!(epoch2 > epoch1);
        assert!(shared.is_held());
        assert!(!shared.summary().uac_control_active);
        assert_eq!(shared.summary().active_desktop, DesktopKind::Default);
        // Stale ACK(1) cannot release epoch 2 hold.
        shared.ack_epoch(1, DesktopKind::Winlogon, true);
        assert!(shared.is_held());
        // Valid ACK(2) seamlessly resumes video/input on Default desktop.
        shared.ack_epoch(2, DesktopKind::Default, true);
        assert!(!shared.is_held());
        assert_eq!(shared.privacy.video_epoch_if_allowed(), Some(epoch2));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn busy_host_reports_host_already_connected_to_allowed_peer_but_declines_blocked_peer() {
        let (dir, state) = temp_worker_state("busy-host-error");
        // Simulate an already-active session owned by peer A.
        let _active_attempt = state.reserve_attempt(None).unwrap();

        let mut peer_allowed = sample_peer();
        peer_allowed.peer_id = "peer-allowed".into();
        peer_allowed.host_name = "ALLOWED-PC".into();
        peer_allowed.tailscale_ip = Ipv4Addr::new(100, 64, 0, 20);
        let mut peer_blocked = sample_peer();
        peer_blocked.peer_id = "peer-blocked".into();
        peer_blocked.host_name = "BLOCKED-PC".into();
        peer_blocked.tailscale_ip = Ipv4Addr::new(100, 64, 0, 21);
        state
            .store
            .set_peer_inbound_policy(
                &peer_blocked.tailnet_name,
                &peer_blocked.peer_id,
                &peer_blocked.host_name,
                "100.64.0.21",
                PeerInboundPolicy::Blocked,
            )
            .unwrap();

        // Mirrors the exact security ordering in handle_connection:
        // 1) Check PeerInboundPolicy FIRST (Blocked -> "Connection declined", never leaks busy state).
        // 2) Only after policy allows, check offer_resume / reserve_attempt ("Host already connected").
        let classify = |peer: &VerifiedPeer| -> WireMessage {
            if state.admit_peer(peer).is_none() {
                return store::inbound_declined();
            }
            match state
                .offer_resume(peer)
                .and_then(|s| state.reserve_attempt(s.as_ref()))
            {
                Err(err) if err == "Host already connected" => WireMessage::Error {
                    code: ErrorCode::PeerRejected,
                    message: "Host already connected".into(),
                },
                other => panic!("unexpected result: {other:?}"),
            }
        };

        assert_eq!(
            classify(&peer_allowed),
            WireMessage::Error {
                code: ErrorCode::PeerRejected,
                message: "Host already connected".into(),
            }
        );
        let declined = WireMessage::Error {
            code: ErrorCode::PeerRejected,
            message: "Connection declined".into(),
        };
        assert_eq!(classify(&peer_blocked), declined);

        // The allowlist and an unreadable policy give the very same reply.
        state
            .store
            .set_default_inbound_policy(DefaultInboundPolicy::AllowlistOnly)
            .unwrap();
        assert_eq!(classify(&peer_allowed), declined);
        std::fs::write(dir.join("peer-policy.bin"), b"corrupted").unwrap();
        assert_eq!(classify(&peer_allowed), declined);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn policy_peer(id: &str, octet: u8) -> VerifiedPeer {
        let mut peer = sample_peer();
        peer.peer_id = id.into();
        peer.host_name = id.to_uppercase();
        peer.tailscale_ip = Ipv4Addr::new(100, 64, 7, octet);
        peer.verified_at_unix = now_unix();
        peer
    }

    pub(super) fn set_rule(state: &WorkerState, peer: &VerifiedPeer, policy: PeerInboundPolicy) {
        state
            .store
            .set_peer_inbound_policy(
                &peer.tailnet_name,
                &peer.peer_id,
                &peer.host_name,
                &peer.tailscale_ip.to_string(),
                policy,
            )
            .unwrap();
    }

    pub(super) fn set_cap(state: &WorkerState, peer: &VerifiedPeer, capped: bool) {
        state
            .store
            .set_peer_view_only(
                &peer.tailnet_name,
                &peer.peer_id,
                &peer.host_name,
                &peer.tailscale_ip.to_string(),
                capped,
            )
            .unwrap();
    }

    /// An active session of `peer` with a live resume ticket.
    fn live_session(
        state: &Arc<WorkerState>,
        peer: &VerifiedPeer,
        mode: AuthMode,
    ) -> (String, oneshot::Receiver<HostStop>) {
        let (shared, rx) = ticketed_session(state, peer, mode, vec![EXT_SESSION_RESUME.into()]);
        (shared.session_id, rx)
    }

    pub(super) fn ticketed_session(
        state: &Arc<WorkerState>,
        peer: &VerifiedPeer,
        mode: AuthMode,
        extensions: Vec<String>,
    ) -> (SessionShared, oneshot::Receiver<HostStop>) {
        let vdd = TempVddList::default();
        let id = state.reserve_attempt(None).unwrap();
        let mut shared = SessionShared::new(
            id.clone(),
            peer.clone(),
            extensions.clone(),
            false,
            state.clone(),
            vdd.clone(),
        );
        let (tx, rx) = oneshot::channel();
        shared.scope_held = state
            .activate_new_session_for_peer(
                &id,
                SettingsScope::Admin,
                0,
                peer.clone(),
                AdmissionTags::Verified,
                mode,
                DesktopKind::Default,
                shared.summary(),
                tx,
                vdd.clone(),
                shared.codec.clone(),
            )
            .unwrap();
        state
            .issue_resume_ticket_with_auth(
                &id,
                peer,
                0,
                mode,
                false,
                false,
                extensions,
                vec![],
                shared.codec.resume_handle(),
                &[],
                vdd,
                DeviceSession::default(),
            )
            .unwrap();
        (shared, rx)
    }

    fn is_live(state: &WorkerState) -> (bool, bool) {
        let inner = state.inner.lock().unwrap();
        (inner.active.is_some(), inner.resume.is_some())
    }

    #[tokio::test]
    async fn graceful_stop_resolves_the_disk_marker_before_ack_and_signals_the_right_cause() {
        for cause in [HostStop::Restart, HostStop::Disconnect] {
            let (dir, state) = temp_worker_state("stop-marker");
            let (id, cancelled) = live_session(&state, &sample_peer(), AuthMode::UnattendedPin);
            let _probe = state.breaker.begin_gpu_attempt("hevc", 7).unwrap();
            assert!(state.breaker.state_snapshot().in_flight.is_some());
            let (reply, exit) = state.handle_command(WorkerCommand::Shutdown { cause });
            assert!(exit && matches!(reply, WorkerReply::Ack { ok: true, .. }));
            assert_eq!(cancelled.await.unwrap(), cause);
            assert_eq!(is_live(&state), (false, false));
            assert!(state.reserve_attempt(None).is_err());
            let reopened = open_store_breaker(&state.store).state_snapshot();
            assert!(reopened.in_flight.is_none());
            assert_eq!(reopened.consecutive_failures, 0);
            assert_eq!(
                HostStore::for_dir(dir.clone(), false)
                    .permits_reconnect(&store::reconnect_client_name(&id), now_unix()),
                cause == HostStop::Restart
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn disconnect_during_network_loss_rejects_automatic_device_auth_even_on_a_new_worker() {
        let (dir, state) = temp_worker_state("disconnect-in-grace");
        let peer = sample_peer();
        let (id, cancelled) = live_session(&state, &peer, AuthMode::RememberedDevice);
        {
            let mut inner = state.inner.lock().unwrap();
            let active = inner.active.as_mut().unwrap();
            active.summary.state = "reconnecting".into();
            active.cancel.take();
            inner.resume.as_mut().unwrap().expires_at = Some(Instant::now() + RESUME_GRACE);
        }
        assert!(cancelled.await.is_err());
        let auto = store::reconnect_client_name(&id);
        let offer = state.offer_resume_to(&peer, &auto).unwrap().unwrap();
        assert!(state.disconnect_active());
        assert_eq!(is_live(&state), (false, false));
        // A device sign-in already past Hello cannot take over the empty slot.
        assert_eq!(
            state.reserve_attempt_for(Some(&offer), &auto).unwrap_err(),
            "Connection declined"
        );
        let manual = state.reserve_attempt(Some(&offer)).unwrap();
        state.release_attempt(&manual);
        for worker in [
            state,
            Arc::new(WorkerState::new(HostStore::for_dir(dir.clone(), false))),
        ] {
            assert!(
                matches!(worker.offer_resume_to(&peer, &auto), Err(e) if e == "Connection declined")
            );
            assert!(worker.offer_resume(&peer).unwrap().is_none());
            assert!(worker
                .store
                .permits_reconnect(&store::reconnect_client_name("another"), now_unix()));
            assert!(worker.store.permits_reconnect(&auto, now_unix() + 181));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn console_loss_allows_recovery_only_during_windows_shutdown() {
        for (shutting_down, expected) in [(false, HostStop::Disconnect), (true, HostStop::Restart)]
        {
            let (dir, state) = temp_worker_state("console-loss");
            let (id, cancelled) = live_session(&state, &sample_peer(), AuthMode::RememberedDevice);
            let stop = session_watch_stop(shutting_down);
            assert_eq!(stop, expected);
            state.shutdown(stop);
            assert_eq!(cancelled.await.unwrap(), expected);
            assert_eq!(is_live(&state), (false, false));
            assert_eq!(
                HostStore::for_dir(dir.clone(), false)
                    .permits_reconnect(&store::reconnect_client_name(&id), now_unix()),
                shutting_down
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_briefly_unreadable_config_pauses_the_session_instead_of_ending_it() {
        use std::os::windows::fs::OpenOptionsExt;

        let _console = store::simulated::Service::start(Some(SettingsScope::Console([1; 32])));
        let (dir, state) = temp_worker_state("config-busy");
        let mut config = store::HostConfig {
            enabled: true,
            ..Default::default()
        };
        let save = |config: &store::HostConfig| {
            state
                .store
                .save_config_in_scope(SettingsScope::Admin, config)
                .unwrap();
        };
        save(&config);
        let (_, mut cancelled) = live_session(&state, &sample_peer(), AuthMode::UnattendedPin);
        let gate = |state: &WorkerState| {
            let inner = state.inner.lock().unwrap();
            inner.active.as_ref().unwrap().scope_held.clone()
        };
        let held = gate(&state);
        let hold = || {
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(dir.join("host_config.json"))
                .unwrap()
        };

        let busy = hold();
        state.enforce_active_scope(ScopeCheck::Ready, true);
        assert_eq!(is_live(&state), (true, true));
        assert!(held.load(Ordering::Acquire), "input and video must pause");
        drop(busy);
        state.enforce_active_scope(ScopeCheck::Ready, true);
        assert_eq!(is_live(&state), (true, true));
        if crate::console_desktop() == DesktopKind::Default {
            assert!(!held.load(Ordering::Acquire));
        }

        // A file that stays unreadable cannot keep the session forever.
        let busy = hold();
        state.enforce_active_scope(ScopeCheck::Ready, true);
        state
            .inner
            .lock()
            .unwrap()
            .active
            .as_mut()
            .unwrap()
            .missing_since = Some(Instant::now() - CONSOLE_GRACE);
        assert!(cancelled.try_recv().is_err());
        state.enforce_active_scope(ScopeCheck::Ready, true);
        assert_eq!(is_live(&state), (false, false));
        drop(busy);

        // Hosting that was really turned off still ends the session at once.
        let _ = live_session(&state, &sample_peer(), AuthMode::UnattendedPin);
        config.enabled = false;
        save(&config);
        state.enforce_active_scope(ScopeCheck::Ready, true);
        assert_eq!(is_live(&state), (false, false));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_busy_device_list_does_not_refuse_a_signed_in_session() {
        let (dir, state) = temp_worker_state("devices-busy");
        let peer = sample_peer();
        let now = now_unix();
        state.store.set_remember_policy(true).unwrap();
        let devices = DeviceSession::default();
        DeviceAttempt::prepare(
            state.store.clone(),
            &peer,
            Some("host"),
            &"f".repeat(64),
            false,
            now,
        )
        .unwrap()
        .offer(now)
        .unwrap()
        .accept(&devices, [1; 32], now)
        .unwrap();
        let (id, _cancelled) = live_session(&state, &peer, AuthMode::RememberedDevice);

        let busy = state.store.invalidate_lock_for_test();
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            drop(busy);
        });
        state.attach_device_session(&id, &devices).await.unwrap();
        release.join().unwrap();

        // A list that stays busy is never taken for permission.
        let busy = state.store.invalidate_lock_for_test();
        assert!(state.attach_device_session(&id, &devices).await.is_err());
        drop(busy);
        state.store.set_remember_policy(false).unwrap();
        assert_eq!(
            state
                .attach_device_session(&id, &devices)
                .await
                .unwrap_err(),
            "Device access revoked"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_busy_device_list_does_not_use_up_a_resume_ticket() {
        let (dir, state) = temp_worker_state("resume-devices-busy");
        let peer = sample_peer();
        let now = now_unix();
        state.store.set_remember_policy(true).unwrap();
        let devices = DeviceSession::default();
        DeviceAttempt::prepare(
            state.store.clone(),
            &peer,
            Some("host"),
            &"f".repeat(64),
            false,
            now,
        )
        .unwrap()
        .offer(now)
        .unwrap()
        .accept(&devices, [1; 32], now)
        .unwrap();
        let exts = [EXT_SESSION_RESUME.to_owned()];
        let interrupted = || {
            let (id, _) = live_session(&state, &peer, AuthMode::RememberedDevice);
            state.inner.lock().unwrap().resume = None;
            let token = state
                .issue_resume_ticket(
                    &id,
                    &peer,
                    0,
                    false,
                    exts.to_vec(),
                    vec![],
                    Arc::default(),
                    &[],
                    TempVddList::default(),
                    devices.clone(),
                )
                .unwrap();
            let mut inner = state.inner.lock().unwrap();
            inner.active.as_mut().unwrap().summary.state = "reconnecting".into();
            inner.resume.as_mut().unwrap().expires_at = Some(Instant::now() + RESUME_GRACE);
            drop(inner);
            (state.offer_resume(&peer).unwrap().unwrap(), token)
        };
        let resume = async |slot: &ResumeSlot, token: &str| {
            let desktop = async || Ok((DesktopKind::Default, None));
            retry_busy_devices(desktop, |observation| {
                state.consume_resume_ticket(
                    slot,
                    &peer,
                    false,
                    &exts,
                    &[],
                    &[],
                    observation,
                    Some(token),
                    true,
                )
            })
            .await
            .map(|(ok, ..)| ok)
        };
        let busy_for = |ms| {
            let busy = state.store.invalidate_lock_for_test();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(ms));
                drop(busy);
            })
        };

        let (slot, token) = interrupted();
        let release = busy_for(120);
        assert_eq!(resume(&slot, &token).await, Ok(true));
        release.join().unwrap();
        state.finish_session(&slot.session_id);

        // A list that stays busy is never taken for permission.
        let (slot, token) = interrupted();
        let busy = state.store.invalidate_lock_for_test();
        assert_eq!(resume(&slot, &token).await, Err(DEVICES_BUSY.into()));
        drop(busy);
        state.finish_session(&slot.session_id);

        // Every condition is checked again, not only the device list.
        let (slot, token) = interrupted();
        let release = busy_for(120);
        let (resumed, ()) = tokio::join!(resume(&slot, &token), async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            state.inner.lock().unwrap().pin_generation += 1;
        });
        assert_eq!(resumed, Ok(false));
        release.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_new_worker_goes_on_with_no_session_of_the_one_before() {
        let (dir, state) = temp_worker_state("new-worker");
        let peer = sample_peer();
        let (id, _cancelled) = live_session(&state, &peer, AuthMode::UnattendedPin);
        assert!(state.set_privacy(Some(true), None));
        let last = state.inner.lock().unwrap().pauses;
        std::thread::sleep(Duration::from_millis(20));
        let restarted = Arc::new(WorkerState::new(state.store.clone()));
        assert!(!is_live(&restarted).0);
        assert!(restarted.offer_resume(&peer).unwrap().is_none());
        // A page that still shows the last pause of the old worker means no other one.
        let (next, _cancelled) = live_session(&restarted, &peer, AuthMode::UnattendedPin);
        assert_ne!(next, id);
        assert!(restarted.set_privacy(Some(true), None));
        let first = restarted
            .inner
            .lock()
            .unwrap()
            .active
            .as_ref()
            .unwrap()
            .pause;
        assert!(first > last && first < 1 << 53, "{last} {first}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn nothing_resumes_a_session_right_after_its_pause() {
        let (dir, state) = temp_worker_state("resume-too-soon");
        let (id, _cancelled) = live_session(&state, &sample_peer(), AuthMode::UnattendedPin);
        let now = || {
            let inner = state.inner.lock().unwrap();
            let active = inner.active.as_ref().unwrap();
            let paused = active.privacy.paused();
            (paused, active.paused_at, active.temporary_vdd.clone())
        };
        for (elapsed, resumes) in [(0, false), (499, false), (500, true), (501, true)] {
            assert!(state.set_privacy(Some(true), None));
            let (_, at, displays) = now();
            let time = at.wrapping_add(elapsed);
            // The shortcut does not even ask the service.
            let mut asks = false;
            let press = |time, asks: &mut bool| {
                crate::log_file::logged(|| {
                    assert!(hotkey::pressed(&state, &displays, time, |_, _| *asks = true));
                })
            };
            let lines = press(time, &mut asks);
            assert_eq!(asks, resumes, "{elapsed} ms");
            // What it ignores leaves a line with the reason.
            let reason = match elapsed {
                0 => Some("before the pause"),
                499 => Some("right after the pause"),
                _ => None,
            };
            assert_eq!(lines.len(), usize::from(reason.is_some()), "{lines:?}");
            assert!(reason.is_none_or(|r| lines[0].contains(r)), "{lines:?}");
            assert!(now().0, "{elapsed} ms");
            // The button and the tray come this way. It is no failure for them.
            assert!(state.set_privacy_of(Some(&id), None, Some(false), None, None, || time));
            assert_eq!(now().0, !resumes, "{elapsed} ms");
        }
        // Another pause begins the time anew.
        assert!(state.set_privacy(Some(true), None));
        state.age_pause();
        assert!(state.set_privacy(Some(true), None));
        let resume = WorkerCommand::SetPrivacyPaused {
            paused: false,
            session_id: Some(id),
            pause: None,
            expires: None,
        };
        let done =
            |command| matches!(state.handle_command(command).0, WorkerReply::Ack { ok, .. } if ok);
        assert!(done(resume.clone()) && now().0);
        state.age_pause();
        assert!(done(resume) && !now().0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_late_command_does_not_reach_another_session_and_a_late_approval_lets_nobody_in() {
        let (dir, state) = temp_worker_state("late-command");
        let peer = sample_peer();
        let done = |command| {
            let (reply, exit) = state.handle_command(command);
            assert!(!exit);
            matches!(reply, WorkerReply::Ack { ok: true, .. })
        };
        let (id, mut cancelled) = live_session(&state, &peer, AuthMode::UnattendedPin);
        let paused = || {
            let inner = state.inner.lock().unwrap();
            inner.active.as_ref().unwrap().privacy.paused()
        };
        let resume = |session_id: &str| WorkerCommand::SetPrivacyPaused {
            paused: false,
            session_id: Some(session_id.into()),
            pause: None,
            expires: None,
        };
        assert!(done(WorkerCommand::SetPrivacyPaused {
            paused: true,
            session_id: None,
            pause: None,
            expires: None,
        }));
        state.age_pause();
        assert!(!done(resume("earlier")) && paused());
        let until = |end| WorkerCommand::SetPrivacyPaused {
            paused: false,
            session_id: Some(id.clone()),
            pause: None,
            expires: Some(end),
        };
        assert!(!done(until(ticks().wrapping_sub(1))) && paused());
        // In time when it came, but the session was busy for longer than that.
        let busy = state.inner.lock().unwrap();
        let end = ticks().wrapping_add(300);
        std::thread::scope(|scope| {
            let late = scope.spawn(|| done(until(end)));
            while !hotkey::after(ticks(), end) {
                std::thread::sleep(Duration::from_millis(20));
            }
            drop(busy);
            assert!(!late.join().unwrap() && paused());
        });
        assert!(done(until(ticks().wrapping_add(60_000))) && !paused());
        assert!(done(resume(&id)) && !paused());

        let session_id = "earlier".to_owned();
        assert!(!done(WorkerCommand::Disconnect { session_id }));
        assert!(cancelled.try_recv().is_err());
        assert!(is_live(&state).0);
        assert!(done(WorkerCommand::Disconnect { session_id: id }));
        assert_eq!(cancelled.await.unwrap(), HostStop::Disconnect);

        let (item, mut rx) = state.create_approval(&peer, false, false).unwrap();
        let answer = |allow, expires| WorkerCommand::RespondApproval {
            request_id: item.request_id.clone(),
            allow,
            remember: false,
            expires,
        };
        assert!(!done(answer(true, Some(ticks().wrapping_sub(1)))));
        assert!(rx.try_recv().is_err(), "still open");
        // In time when it came, but the session was busy for longer than that.
        let busy = state.inner.lock().unwrap();
        let end = ticks().wrapping_add(300);
        std::thread::scope(|scope| {
            let late = scope.spawn(|| done(answer(true, Some(end))));
            while !hotkey::after(ticks(), end) {
                std::thread::sleep(Duration::from_millis(20));
            }
            drop(busy);
            assert!(!late.join().unwrap());
        });
        assert!(rx.try_recv().is_err(), "still open");
        assert!(done(answer(false, None)));
        let refused = ApprovalReply::Decided(ApprovalDecision::new(false, false));
        assert_eq!(rx.try_recv().unwrap(), refused);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn host_disconnect_and_console_revocation_are_terminal_and_retire_the_ticket() {
        for switched in [false, true] {
            let (dir, state) = temp_worker_state("terminal-stop");
            let (session_id, cancelled) =
                live_session(&state, &sample_peer(), AuthMode::HostApprovalPopup);
            if switched {
                state.enforce_active_scope(ScopeCheck::Revoked, true);
            } else {
                let (reply, exit) = state.handle_command(WorkerCommand::Disconnect { session_id });
                assert!(!exit && matches!(reply, WorkerReply::Ack { ok: true, .. }));
            }
            assert_eq!(cancelled.await.unwrap(), HostStop::Disconnect);
            assert_eq!(is_live(&state), (false, false));
            assert!(state.reserve_attempt(None).is_ok());
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn revoking_deferred_remember_ends_only_the_bound_session_and_its_resume_ticket() {
        let (dir, state) = temp_worker_state("deferred-revoke");
        let peer = sample_peer();
        let now = now_unix();
        state.store.set_remember_policy(true).unwrap();
        let pending = store::WinlogonAttempt::prepare(
            state.store.clone(),
            &peer,
            Some("host"),
            &"a".repeat(64),
            false,
            now,
        )
        .unwrap()
        .authenticated(AuthMode::UnattendedPin, DesktopKind::Winlogon, now)
        .unwrap();
        let (session_id, mut cancelled) = live_session(&state, &peer, AuthMode::UnattendedPin);
        let devices = state
            .inner
            .lock()
            .unwrap()
            .resume
            .as_ref()
            .unwrap()
            .devices
            .clone();
        state
            .attach_device_session(&session_id, &devices)
            .await
            .unwrap();
        pending
            .accept(&devices, [1; 32], false, now, || Ok(DesktopKind::Default))
            .unwrap();
        let id = state.store.device_access(now).unwrap().devices[0]
            .id
            .clone();
        let _ = state.handle_command(WorkerCommand::RevokeDeviceLease {
            id: "another".into(),
        });
        assert_eq!(is_live(&state), (true, true));
        assert!(matches!(
            cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        state.store.revoke_remembered_device(&id).unwrap();
        assert!(!devices.permits_resume(now));
        let (reply, _) = state.handle_command(WorkerCommand::RevokeDeviceLease { id });
        assert!(matches!(reply, WorkerReply::Ack { ok: true, .. }));
        assert_eq!(is_live(&state), (false, false));
        assert_eq!(cancelled.try_recv().unwrap(), HostStop::Disconnect);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn turning_remembering_off_ends_only_a_session_with_a_remembered_device() {
        let (dir, state) = temp_worker_state("remember-off");
        let peer = sample_peer();
        let now = now_unix();
        state.store.set_remember_policy(true).unwrap();
        for remembered in [false, true] {
            let (id, mut cancelled) = live_session(&state, &peer, AuthMode::UnattendedPin);
            let devices = DeviceSession::default();
            if remembered {
                let fingerprint = "a".repeat(64);
                crate::DeviceAttempt::prepare(
                    state.store.clone(),
                    &peer,
                    Some("host"),
                    &fingerprint,
                    false,
                    now,
                )
                .unwrap()
                .offer(now)
                .unwrap()
                .accept(&devices, [1; 32], now)
                .unwrap();
            }
            state.attach_device_session(&id, &devices).await.unwrap();
            let (reply, _) = state.handle_command(WorkerCommand::RevokeAllDeviceLeases);
            assert!(matches!(reply, WorkerReply::Ack { ok: true, .. }));
            assert_eq!(is_live(&state), (!remembered, !remembered));
            assert_eq!(
                cancelled.try_recv().ok(),
                remembered.then_some(HostStop::Disconnect)
            );
            state.finish_session(&id);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_screen_that_cannot_be_served_does_not_hide_that_a_pin_is_set() {
        use crate::desktop::SIMULATED_DESKTOP;

        let account = SettingsScope::Console([7; 32]);
        let service = store::simulated::Service::start(Some(account));
        let (dir, _) = temp_worker_state("pin-shown");
        let store = HostStore::for_dir(dir.clone(), false);
        let pin = PinCredential::from_pin("849271").unwrap();
        account.with_request(|| store.save_pin(&pin)).unwrap();
        let state = WorkerState::new(store);
        let shown = || {
            let WorkerReply::Snapshot(snapshot) = state.snapshot() else {
                panic!("expected a snapshot");
            };
            snapshot.unattended_pin_configured
        };
        for desktop in [DesktopKind::Default, DesktopKind::Unknown] {
            SIMULATED_DESKTOP.set(Some(desktop));
            assert_eq!(state.has_pin(), desktop == DesktopKind::Default);
            assert!(shown());
        }
        // The PIN of an account that is not at the console stays hidden.
        service.switch(None);
        assert!(!shown());
        SIMULATED_DESKTOP.set(None);
        drop(service);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_worker_does_not_start_with_defaults_in_place_of_unreadable_settings() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = std::env::temp_dir().join(format!("tnd-start-{:016x}", rand::random::<u64>()));
        let store = HostStore::for_dir(dir.clone(), false);
        let mut config = HostConfig {
            enabled: true,
            ..Default::default()
        };
        config.options.auto_lock_on_disconnect = true;
        store.save_config(&config).unwrap();
        let pin = PinCredential::from_pin("849271").unwrap();
        store.save_pin(&pin).unwrap();
        let hold = |name: &str| {
            let mut open = std::fs::OpenOptions::new();
            open.read(true).share_mode(0).open(dir.join(name)).unwrap()
        };
        let complete = |settings: Result<StoredSettings, ServiceError>| {
            settings.is_ok_and(|(cfg, pin)| cfg.options.auto_lock_on_disconnect && pin.is_some())
        };
        for name in ["host_config.json", "pin.json"] {
            let held = hold(name);
            assert!(load_stored_settings(&store).is_err(), "{name}");
            // It is enough that the file becomes readable shortly after.
            store::refused::then(move || drop(held));
            assert!(complete(load_stored_settings(&store)), "{name}");
            assert!(!store::refused::is_waiting(), "{name}");
        }

        // A PIN that becomes readable only after the last try is not a damaged one. The next
        // start finds it.
        store::refused::after(store::READ_TRIES, {
            let held = hold("pin.json");
            move || drop(held)
        });
        assert!(load_stored_settings(&store).is_err());
        assert!(!store::refused::is_waiting());
        assert!(complete(load_stored_settings(&store)));

        // The same if Windows cannot decrypt it now. The settings are read first.
        const RPC_S_SERVER_UNAVAILABLE: u32 = 1722;
        const ERROR_INVALID_DATA: u32 = 13;
        let decrypt = |times, code| {
            store::refused::decrypting(times, code);
            let mut was_read = false;
            let pin = store::retry_read(|| store.read_pin(&mut was_read));
            (pin.is_ok(), was_read)
        };
        assert_eq!(decrypt(1, RPC_S_SERVER_UNAVAILABLE), (true, true));
        let tries = store::READ_TRIES;
        assert_eq!(decrypt(tries, RPC_S_SERVER_UNAVAILABLE), (false, false));
        assert_eq!(decrypt(tries, ERROR_INVALID_DATA), (false, true));
        assert!(complete(load_stored_settings(&store)));

        // A damaged PIN stays unusable until it is replaced. Approval still works.
        std::fs::write(dir.join("pin.json"), b"damaged").unwrap();
        let (cfg, pin) = load_stored_settings(&store).unwrap();
        assert!(cfg.options.auto_lock_on_disconnect && pin.is_none());
        std::fs::write(dir.join("host_config.json"), b"damaged").unwrap();
        assert!(load_stored_settings(&store).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_viewer_learns_of_a_restart_before_its_connection_closes() {
        let (dir, state) = temp_worker_state("rebind-notice");
        let (_, cancelled) = live_session(&state, &sample_peer(), AuthMode::HostApprovalPopup);
        let (told, mut seen) = oneshot::channel();
        let mut clients = JoinSet::new();
        clients.spawn(async move {
            let cause = cancelled.await.unwrap();
            // Sending the final message takes a moment.
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = told.send(cause);
        });
        stop_clients(&mut clients, || {
            state.end_session(HostStop::Restart, |_| true);
        })
        .await;
        assert_eq!(seen.try_recv(), Ok(HostStop::Restart));
        assert_eq!(is_live(&state), (false, false));
        assert!(clients.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn tag_policy(tags: &[&str]) -> PeerTagPolicy {
        PeerTagPolicy {
            network: "office.ts.net".into(),
            dns_suffix: "office.ts.net".into(),
            tags: tags.iter().map(|s| (*s).to_owned()).collect(),
            ..Default::default()
        }
    }

    fn enforce_tags(state: &WorkerState) {
        let (reply, exit) = state.handle_command(WorkerCommand::EnforcePeerTagPolicy);
        assert!(!exit && matches!(reply, WorkerReply::Ack { ok: true, .. }));
    }

    #[tokio::test]
    async fn peer_tag_policy_denies_anonymous_probes_before_disclosing_host_state() {
        let (dir, state) = temp_worker_state("tag-probe");
        let mut active = sample_peer();
        active.tags.push("tag:staff".into());
        let (id, _cancel) = live_session(&state, &active, AuthMode::HostApprovalPopup);
        state
            .store
            .change_peer_tag_policy(&tag_policy(&["tag:staff"]))
            .unwrap();
        let mut guest = policy_peer("trusted-guest", 18);
        set_rule(&state, &guest, PeerInboundPolicy::Trusted);
        let mut other = guest.clone();
        other.tags.push("tag:staff".into());
        other.dns_name = "other.different.ts.net".into();
        guest.tags.push("tag:staff-extra".into());

        for peer in [guest, other] {
            let (host, mut viewer) = tokio::io::duplex(4096);
            let hello = WireMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                client_name: "tag:staff".into(),
                peer_id: String::new(),
                capabilities: vec![],
                extensions: vec![],
                extra_extensions: vec![],
            };
            let scope = HostScope {
                ip: Ipv4Addr::new(100, 64, 0, 1),
                network: peer.tailnet_name.clone(),
                self_peer_id: None,
                host_name: "host".into(),
            };
            let permits = PreAuthLimiter::new(1, 1);
            let permit = permits.try_acquire(peer.tailscale_ip.into()).unwrap();
            handle_incoming(
                state.clone(),
                scope,
                "f".repeat(64),
                host,
                peer,
                hello,
                permit,
            )
            .await
            .unwrap();
            let packet = session::read_packet(&mut viewer, 4096).await.unwrap();
            let (reply, _) = tailnet_desk_protocol::decode_wire_message(&packet).unwrap();
            assert_eq!(reply, store::inbound_declined());
        }
        assert_eq!(is_live(&state), (true, true));
        state.finish_session(&id);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_worker_snapshot_only_attests_a_current_verified_scope() {
        let (dir, state) = temp_worker_state("tag-scope");
        let mut peer = sample_peer();
        peer.verified_at_unix -= 1;
        let (shared, _stop) = ticketed_session(
            &state,
            &peer,
            AuthMode::HostApprovalPopup,
            vec![EXT_SESSION_RESUME.into()],
        );
        let scope = || match state.snapshot() {
            WorkerReply::Snapshot(snapshot) => snapshot.active_dns_suffix,
            _ => panic!("missing worker snapshot"),
        };
        assert_eq!(scope().as_deref(), Some(peer.tag_dns_suffix()));
        assert!(state.record_peer_check(&shared, None, peer.verified_at_unix));
        assert!(scope().is_none());
        peer.verified_at_unix += 1;
        assert!(state.record_peer_check(&shared, Some(&mut peer), now_unix()));
        assert_eq!(scope().as_deref(), Some(peer.tag_dns_suffix()));
        state
            .inner
            .lock()
            .unwrap()
            .active
            .as_mut()
            .unwrap()
            .peer
            .ttl_secs = 0;
        assert!(scope().is_none());
        state.finish_session(&shared.session_id);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_inactive_rules_never_override_device_access_or_live_proof() {
        let (dir, state) = temp_worker_state("inactive-rules");
        let mut peer = sample_peer();
        peer.verified_at_unix -= 2;
        set_rule(&state, &peer, PeerInboundPolicy::Trusted);
        let mut policy = tag_policy(&["tag:office"]);
        policy.blocked_tags.push("tag:guest".into());
        state.store.change_peer_tag_policy(&policy).unwrap();
        assert!(state.admit_peer(&peer).is_none());

        // Turning off the last allow leaves a block-only policy. A verified
        // untagged PC may connect; skipping the very same check may not.
        policy.inactive_tags.clone_from(&policy.tags);
        state.store.change_peer_tag_policy(&policy).unwrap();
        assert_eq!(
            state.admit_peer(&peer),
            Some(EffectiveInboundPolicy::Normal)
        );
        assert_eq!(AdmissionTags::Skipped.policy(&state.store, &peer), None);
        let (shared, mut stop) = ticketed_session(
            &state,
            &peer,
            AuthMode::RememberedDevice,
            vec![EXT_SESSION_RESUME.into(), EXT_FILE_TRANSFER.into()],
        );
        let id = &shared.session_id;
        assert!(state.file_stream_scope(id, &peer).is_some());
        let mut unknown = peer.clone();
        unknown.invalidate_tags();
        assert!(state.file_stream_scope(id, &unknown).is_none());
        assert!(!state.record_peer_check(&shared, None, peer.verified_at_unix));
        assert!(state.file_stream_scope(id, &peer).is_none());
        peer.verified_at_unix += 1;
        assert!(state.record_peer_check(&shared, Some(&mut peer), now_unix()));
        assert!(state.file_stream_scope(id, &peer).is_some());

        policy.inactive_tags.push("tag:guest".into());
        state.store.change_peer_tag_policy(&policy).unwrap();
        peer.verified_at_unix += 1;
        peer.tags.push("tag:guest".into());
        assert!(state.record_peer_check(&shared, Some(&mut peer), now_unix()));
        enforce_tags(&state);
        assert_eq!(is_live(&state), (true, true));
        set_rule(&state, &peer, PeerInboundPolicy::Blocked);
        assert!(state.admit_peer(&peer).is_none());
        assert!(state.file_stream_scope(id, &peer).is_none());
        assert!(
            !state.change_session_view(&shared, false, AdmissionTags::Skipped, || {
                Some(shared.summary())
            })
        );

        set_rule(&state, &peer, PeerInboundPolicy::Trusted);
        policy.inactive_tags.pop();
        state.store.change_peer_tag_policy(&policy).unwrap();
        enforce_tags(&state);
        assert_eq!(stop.try_recv().unwrap(), HostStop::Disconnect);
        assert_eq!(is_live(&state), (false, false));
        let _ = std::fs::remove_dir_all(dir);
    }

    pub(super) fn remember_active_device(
        state: &WorkerState,
        at: u64,
        view_only: bool,
    ) -> DeviceSession {
        let (mut peer, devices) = {
            let inner = state.inner.lock().unwrap();
            let active = inner.active.as_ref().unwrap();
            (active.peer.clone(), active.devices.clone())
        };
        peer.verified_at_unix = at;
        state.store.set_remember_policy(true).unwrap();
        DeviceAttempt::prepare(
            state.store.clone(),
            &peer,
            Some("host"),
            &"f".repeat(64),
            view_only,
            at,
        )
        .unwrap()
        .offer(at)
        .unwrap()
        .accept(&devices, [7; 32], at)
        .unwrap();
        devices
    }

    #[test]
    fn peer_tag_policy_live_control_rechecks_caps_during_grace_and_renewal() {
        for credential_cap in [false, true] {
            let (dir, state) = temp_worker_state("live-control-cap");
            let _console = session::control_console(&state);
            let mut peer = sample_peer();
            let (shared, _stop) = ticketed_session(
                &state,
                &peer,
                AuthMode::HostApprovalPopup,
                vec![EXT_SESSION_RESUME.into()],
            );
            assert!(state.record_peer_check(&shared, Some(&mut peer), now_unix()));
            if credential_cap {
                remember_active_device(&state, now_unix(), true);
            } else {
                set_cap(&state, &peer, true);
            }
            assert!(!state.record_peer_check(&shared, Some(&mut peer), now_unix()));
            assert!(!state.record_peer_check(&shared, None, now_unix()));
            assert!(shared.set_view_only(true));
            assert!(state.record_peer_check(&shared, None, now_unix()));
            assert!(state.record_peer_check(&shared, Some(&mut peer), now_unix()));
            state.finish_session(&shared.session_id);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn peer_tag_policy_paused_control_requires_a_live_peer_and_current_device_lease() {
        let (dir, state) = temp_worker_state("paused-control");
        let mut policy = tag_policy(&["tag:office"]);
        policy.inactive_tags.clone_from(&policy.tags);
        state.store.change_peer_tag_policy(&policy).unwrap();
        let mut peer = sample_peer();
        peer.verified_at_unix -= 2;
        let now = now_unix();
        state.store.set_remember_policy(true).unwrap();
        let devices = DeviceSession::default();
        DeviceAttempt::prepare(
            state.store.clone(),
            &peer,
            Some("host"),
            &"f".repeat(64),
            false,
            now,
        )
        .unwrap()
        .offer(now)
        .unwrap()
        .accept(&devices, [7; 32], now)
        .unwrap();
        let (shared, mut stop) = ticketed_session(
            &state,
            &peer,
            AuthMode::RememberedDevice,
            vec![EXT_SESSION_RESUME.into()],
        );
        state
            .attach_device_session(&shared.session_id, &devices)
            .await
            .unwrap();
        let change = |view_only| {
            state.change_session_view(&shared, view_only, AdmissionTags::Skipped, || {
                let mut summary = shared.summary();
                summary.view_only = view_only;
                Some(summary)
            })
        };
        assert!(change(true));
        state
            .inner
            .lock()
            .unwrap()
            .active
            .as_mut()
            .unwrap()
            .peer
            .ttl_secs = 0;
        assert!(!change(false));
        peer.verified_at_unix += 1;
        assert!(state.record_peer_check(&shared, Some(&mut peer), now_unix()));
        assert!(change(false));
        assert!(change(true));

        // The protected list changes before the worker receives its revoke command.
        let access = state.store.device_access(now).unwrap();
        state
            .store
            .revoke_remembered_device(&access.devices[0].id)
            .unwrap();
        assert!(!change(false));
        let inner = state.inner.lock().unwrap();
        assert!(inner.active.as_ref().unwrap().summary.view_only);
        assert!(inner.resume.as_ref().unwrap().view_only);
        assert!(stop.try_recv().is_err());
        drop(inner);
        state.finish_session(&shared.session_id);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_paused_control_applies_per_pc_rules_and_rechecks_reactivation() {
        for mode in [AuthMode::UnattendedPin, AuthMode::HostApprovalPopup] {
            let (dir, state) = temp_worker_state("paused-control-mode");
            let peer = sample_peer();
            let mut policy = tag_policy(&["tag:office"]);
            policy.inactive_tags.clone_from(&policy.tags);
            state.store.change_peer_tag_policy(&policy).unwrap();
            let (shared, _stop) =
                ticketed_session(&state, &peer, mode, vec![EXT_SESSION_RESUME.into()]);
            let change = |view_only| {
                state.change_session_view(&shared, view_only, AdmissionTags::Skipped, || {
                    let mut summary = shared.summary();
                    summary.view_only = view_only;
                    Some(summary)
                })
            };
            for (rule, allowed) in [
                (PeerInboundPolicy::Blocked, false),
                (
                    PeerInboundPolicy::AlwaysApprove,
                    mode == AuthMode::HostApprovalPopup,
                ),
                (PeerInboundPolicy::Trusted, true),
            ] {
                assert!(change(true));
                set_rule(&state, &peer, rule);
                assert_eq!(change(false), allowed);
            }
            assert!(change(true));
            set_cap(&state, &peer, true);
            assert!(!change(false));
            set_cap(&state, &peer, false);
            policy.inactive_tags.clear();
            state.store.change_peer_tag_policy(&policy).unwrap();
            assert!(!change(false));
            state.finish_session(&shared.session_id);
            assert!(!change(false));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn peer_tag_policy_enabled_after_skipped_lookup_cannot_use_pre_approval_tags() {
        let (dir, state) = temp_worker_state("tag-skipped");
        let mut peer = sample_peer();
        peer.tags.push("tag:office".into());
        let renewal = session::refresh_tagged_peer(
            &state.store,
            &peer,
            session::TagRefresh::Admission,
            |_| async { Err(TailnetError::TailscaleTimeout) },
        )
        .await
        .unwrap();
        let tags = AdmissionTags::after_refresh(&mut peer, renewal);
        assert!(peer.tags.is_empty());
        let id = state.reserve_attempt(None).unwrap();
        let shared = SessionShared::new(
            id.clone(),
            peer.clone(),
            vec![],
            false,
            state.clone(),
            TempVddList::default(),
        );
        let activate = || {
            state.activate_new_session_for_peer(
                &id,
                SettingsScope::Admin,
                0,
                peer.clone(),
                tags,
                AuthMode::HostApprovalPopup,
                DesktopKind::Default,
                shared.summary(),
                oneshot::channel().0,
                shared.temporary_vdd.clone(),
                shared.codec.clone(),
            )
        };
        assert_eq!(
            tags.policy(&state.store, &peer),
            Some(EffectiveInboundPolicy::Normal)
        );
        let restricted = tag_policy(&["tag:office"]);
        state.store.change_peer_tag_policy(&restricted).unwrap();
        assert_eq!(tags.policy(&state.store, &peer), None);
        assert_eq!(activate().unwrap_err(), "Connection declined");

        // Even after unrestricted activation, a later policy change cannot
        // reuse TLS-era membership that was never renewed after approval.
        state
            .store
            .change_peer_tag_policy(&PeerTagPolicy::default())
            .unwrap();
        activate().unwrap();
        state.store.change_peer_tag_policy(&restricted).unwrap();
        enforce_tags(&state);
        assert_eq!(is_live(&state), (false, false));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn peer_tag_policy_unrestricted_admission_keeps_only_renewed_membership() {
        let (dir, state) = temp_worker_state("tag-seed");
        let mut peer = sample_peer();
        peer.tags.push("tag:old".into());
        let mut fresh = peer.clone();
        fresh.tags = vec!["tag:office".into()];
        let renewal = session::refresh_tagged_peer(
            &state.store,
            &peer,
            session::TagRefresh::Admission,
            |ip| {
                assert_eq!(ip, peer.tailscale_ip);
                std::future::ready(Ok(fresh))
            },
        )
        .await
        .unwrap();
        AdmissionTags::after_refresh(&mut peer, renewal);
        let (_shared, _cancel) = ticketed_session(
            &state,
            &peer,
            AuthMode::HostApprovalPopup,
            vec![EXT_SESSION_RESUME.into()],
        );
        for (tag, expected) in [("tag:office", true), ("tag:old", false)] {
            state
                .store
                .change_peer_tag_policy(&tag_policy(&[tag]))
                .unwrap();
            enforce_tags(&state);
            assert_eq!(is_live(&state), (expected, expected));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn peer_tag_policy_authenticated_file_revocation_retires_input_and_resume() {
        for (unavailable, renewed) in [(false, false), (true, false), (true, true)] {
            let (dir, state) = temp_worker_state("tag-file-revoked");
            let mut peer = sample_peer();
            peer.tags.push("tag:office".into());
            peer.verified_at_unix -= 2;
            state
                .store
                .change_peer_tag_policy(&tag_policy(&["tag:office"]))
                .unwrap();
            let (shared, mut stop) = ticketed_session(
                &state,
                &peer,
                AuthMode::HostApprovalPopup,
                vec![EXT_SESSION_RESUME.into(), EXT_FILE_TRANSFER.into()],
            );
            let id = &shared.session_id;
            let registration = state
                .files
                .register_on(
                    id,
                    &peer,
                    shared.scope_held.clone(),
                    "file".into(),
                    Zeroizing::new("token".into()),
                )
                .unwrap();
            let mut observed = peer.clone();
            observed.verified_at_unix += 1;
            let result = state
                .claim_file_stream(
                    id,
                    "file",
                    "token",
                    peer.clone(),
                    |_| {
                        if renewed {
                            assert!(state.record_peer_check(
                                &shared,
                                Some(&mut observed),
                                now_unix()
                            ));
                        }
                        std::future::ready(if unavailable {
                            Err(TailnetError::TailscaleTimeout)
                        } else {
                            observed.tags.clear();
                            Ok(observed)
                        })
                    },
                    |_| panic!("a denial cannot reach desktop admission"),
                )
                .await;
            assert!(result.is_none());
            assert!(shared.scope_held() && *registration.cancel_rx.borrow());
            assert!(matches!(stop.try_recv(), Ok(HostStop::Disconnect)));
            assert_eq!(is_live(&state), (false, false));
            assert!(!state.record_peer_check(&shared, Some(&mut peer), now_unix()));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn peer_tag_policy_file_claim_checks_both_proofs_after_a_concurrent_renewal() {
        for during_lookup in [true, false] {
            let (dir, state) = temp_worker_state("tag-file-concurrent");
            let both = tag_policy(&["tag:day", "tag:night"]);
            state.store.change_peer_tag_policy(&both).unwrap();
            let mut tls = sample_peer();
            tls.verified_at_unix -= 20;
            tls.tags.push("tag:day".into());
            let (shared, _stop) = ticketed_session(
                &state,
                &tls,
                AuthMode::HostApprovalPopup,
                vec![EXT_SESSION_RESUME.into(), EXT_FILE_TRANSFER.into()],
            );
            let id = &shared.session_id;
            let _registration = state
                .files
                .register_on(
                    id,
                    &tls,
                    shared.scope_held.clone(),
                    "file".into(),
                    Zeroizing::new("token".into()),
                )
                .unwrap();
            let mut earlier = tls.clone();
            earlier.verified_at_unix -= 1;
            assert!(state
                .claim_file_stream(
                    id,
                    "file",
                    "token",
                    tls.clone(),
                    |_| std::future::ready(Ok(earlier)),
                    |_| panic!("attachment evidence predates TLS"),
                )
                .await
                .is_none());

            // A policy change during the desktop check may exclude just the
            // live peer or just the socket. Neither refusal spends the token.
            let mut socket = tls.clone();
            for final_policy in [
                PeerTagPolicy {
                    inactive_tags: vec!["tag:night".into()],
                    ..both.clone()
                },
                PeerTagPolicy {
                    inactive_tags: vec!["tag:day".into()],
                    ..both.clone()
                },
                both.clone(),
            ] {
                state.store.change_peer_tag_policy(&both).unwrap();
                socket.verified_at_unix += 2;
                let renew = || {
                    let mut newer = socket.clone();
                    newer.verified_at_unix += 1;
                    newer.tags = vec!["tag:night".into()];
                    assert!(state.record_peer_check(&shared, Some(&mut newer), now_unix()));
                };
                let claim = state
                    .claim_file_stream(
                        id,
                        "file",
                        "token",
                        tls.clone(),
                        |_| {
                            if during_lookup {
                                renew();
                            }
                            std::future::ready(Ok(socket.clone()))
                        },
                        |_| {
                            if !during_lookup {
                                renew();
                            }
                            state.store.change_peer_tag_policy(&final_policy).unwrap();
                            true
                        },
                    )
                    .await;
                assert_eq!(claim.is_some(), final_policy.same_rules(&both));
            }
            assert!(state
                .claim_file_stream(
                    id,
                    "file",
                    "token",
                    tls,
                    |_| async { panic!("consumed token must not start a lookup") },
                    |_| true,
                )
                .await
                .is_none());
            state
                .store
                .change_peer_tag_policy(&tag_policy(&["tag:night"]))
                .unwrap();
            enforce_tags(&state);
            assert_eq!(is_live(&state), (true, true));
            state.finish_session(id);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn peer_tag_policy_file_claim_respects_current_rule_and_control_cap() {
        let (dir, state) = temp_worker_state("tag-file-cap");
        let mut peer = sample_peer();
        peer.tags.push("tag:office".into());
        state
            .store
            .change_peer_tag_policy(&tag_policy(&["tag:office"]))
            .unwrap();
        let (shared, _stop) = ticketed_session(
            &state,
            &peer,
            AuthMode::UnattendedPin,
            vec![EXT_SESSION_RESUME.into(), EXT_FILE_TRANSFER.into()],
        );
        let id = &shared.session_id;
        let _registration = state
            .files
            .register_on(
                id,
                &peer,
                shared.scope_held.clone(),
                "file".into(),
                Zeroizing::new("token".into()),
            )
            .unwrap();
        for (rule, capped, allowed) in [
            (PeerInboundPolicy::Blocked, false, false),
            (PeerInboundPolicy::AlwaysApprove, false, false),
            (PeerInboundPolicy::Trusted, true, false),
            (PeerInboundPolicy::Trusted, false, true),
        ] {
            let claim = state
                .claim_file_stream(
                    id,
                    "file",
                    "token",
                    peer.clone(),
                    |_| std::future::ready(Ok(peer.clone())),
                    |_| {
                        set_rule(&state, &peer, rule);
                        state
                            .store
                            .set_peer_view_only(
                                &peer.tailnet_name,
                                &peer.peer_id,
                                &peer.host_name,
                                &peer.tailscale_ip.to_string(),
                                capped,
                            )
                            .unwrap();
                        true
                    },
                )
                .await;
            assert_eq!(claim.is_some(), allowed);
        }
        state.finish_session(id);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn peer_tag_policy_only_the_current_unclaimed_file_owner_can_publish() {
        use std::future::ready;
        let (dir, state) = temp_worker_state("tag-file-owner");
        let mut peer = sample_peer();
        peer.tags.push("tag:office".into());
        peer.verified_at_unix -= 5;
        let (shared, _stop) = ticketed_session(
            &state,
            &peer,
            AuthMode::HostApprovalPopup,
            vec![EXT_SESSION_RESUME.into(), EXT_FILE_TRANSFER.into()],
        );
        let id = &shared.session_id;
        let register = |file: &str| {
            state
                .files
                .register_on(
                    id,
                    &peer,
                    shared.scope_held.clone(),
                    file.into(),
                    Zeroizing::new("token".into()),
                )
                .unwrap()
        };
        let plain = register("plain");
        assert!(state
            .claim_file_stream(
                id,
                "plain",
                "token",
                peer.clone(),
                |_| async { panic!("unrestricted attachment must skip the CLI") },
                |_| {
                    state
                        .store
                        .change_peer_tag_policy(&PeerTagPolicy {
                            blocked_tags: vec!["tag:guest".into()],
                            ..tag_policy(&[])
                        })
                        .unwrap();
                    true
                },
            )
            .await
            .is_none());
        state
            .store
            .change_peer_tag_policy(&PeerTagPolicy::default())
            .unwrap();
        let _stream = state
            .claim_file_stream(
                id,
                "plain",
                "token",
                peer.clone(),
                |_| async { panic!("unrestricted attachment must skip the CLI") },
                |_| true,
            )
            .await
            .unwrap();
        drop(plain);
        state
            .store
            .change_peer_tag_policy(&tag_policy(&["tag:office"]))
            .unwrap();
        enforce_tags(&state);
        let _registration = register("file");
        let mut denied = peer.clone();
        denied.tags.clear();
        let mut other = denied.clone();
        other.dns_name = "other.different.ts.net".into();
        for (session, token, tls, observed) in [
            ("other", "token", &peer, &denied),
            (id.as_str(), "wrong", &peer, &denied),
            (id, "token", &other, &other),
            (id, "token", &peer, &other),
        ] {
            assert!(state
                .claim_file_stream(
                    session,
                    "file",
                    token,
                    tls.clone(),
                    |_| ready(Ok(observed.clone())),
                    |_| true,
                )
                .await
                .is_none());
        }
        let mut newer = peer.clone();
        newer.verified_at_unix += 2;
        assert!(state.record_peer_check(&shared, Some(&mut newer), now_unix()));
        assert!(state
            .claim_file_stream(
                id,
                "file",
                "token",
                peer.clone(),
                |_| ready(Ok(denied.clone())),
                |_| true,
            )
            .await
            .is_none());
        assert!(state
            .claim_file_stream(
                id,
                "file",
                "token",
                peer.clone(),
                |_| ready(Ok(newer.clone())),
                |_| false,
            )
            .await
            .is_none());
        let _claimed = state
            .claim_file_stream(
                id,
                "file",
                "token",
                peer.clone(),
                |_| ready(Ok(newer.clone())),
                |_| true,
            )
            .await
            .unwrap();
        denied.verified_at_unix += 3;
        assert!(state
            .claim_file_stream(
                id,
                "file",
                "token",
                peer.clone(),
                |_| ready(Ok(denied.clone())),
                |_| true,
            )
            .await
            .is_none());
        let cancelled = register("other");
        assert!(state
            .claim_file_stream(
                id,
                "other",
                "token",
                peer.clone(),
                |_| {
                    state.files.cancel_transfer(id, "other");
                    ready(Ok(denied.clone()))
                },
                |_| true,
            )
            .await
            .is_none());
        drop(cancelled);
        let _previous = register("previous");
        assert!(state
            .claim_file_stream(
                id,
                "previous",
                "token",
                peer.clone(),
                |_| {
                    // A resume keeps the session and peer, but replaces this gate.
                    state
                        .inner
                        .lock()
                        .unwrap()
                        .active
                        .as_mut()
                        .unwrap()
                        .scope_held = Arc::default();
                    ready(Ok(denied.clone()))
                },
                |_| true,
            )
            .await
            .is_none());
        enforce_tags(&state);
        assert_eq!(is_live(&state), (true, true));
        state.finish_session(id);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_late_success_cannot_undo_denial_or_lookup_loss() {
        let (dir, state) = temp_worker_state("tag-delayed-success");
        let mut peer = sample_peer();
        peer.verified_at_unix -= 10;
        peer.tags.push("tag:office".into());
        state
            .store
            .change_peer_tag_policy(&tag_policy(&["tag:office"]))
            .unwrap();
        let (shared, _cancel) = ticketed_session(
            &state,
            &peer,
            AuthMode::HostApprovalPopup,
            vec![EXT_SESSION_RESUME.into()],
        );
        let at = peer.verified_at_unix;
        let mut denied = peer.clone();
        denied.tags.clear();
        assert!(!state.record_peer_check(&shared, Some(&mut denied), at));
        let mut delayed = peer.clone();
        assert!(!state.record_peer_check(&shared, Some(&mut delayed), at));
        assert!(delayed.tags.is_empty());

        let mut renewal = peer.clone();
        renewal.verified_at_unix = at + 1;
        assert!(state.record_peer_check(&shared, Some(&mut renewal), at + 1));
        let failed_at = at + 5;
        assert!(!state.record_peer_check(&shared, None, failed_at));
        {
            let inner = state.inner.lock().unwrap();
            let saved = &inner.active.as_ref().unwrap().peer;
            assert!(saved.tags.is_empty());
            assert_eq!(saved.verified_at_unix, renewal.verified_at_unix);
            assert_eq!(saved.ttl_secs, renewal.ttl_secs);
        }

        // These answers are newer than the last good proof, but no newer than
        // the failure. Neither the slot nor the caller may reuse those tags.
        for checked_at in [failed_at - 1, failed_at] {
            let mut late = peer.clone();
            late.verified_at_unix = checked_at;
            assert!(!state.record_peer_check(&shared, Some(&mut late), failed_at));
            assert!(late.tags.is_empty());
        }
        let mut current = peer;
        current.verified_at_unix = failed_at + 1;
        assert!(state.record_peer_check(&shared, Some(&mut current), failed_at + 1));
        enforce_tags(&state);
        assert_eq!(is_live(&state), (true, true));
        state.finish_session(&shared.session_id);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_out_of_order_checks_keep_the_newer_allowed_proof() {
        let (dir, state) = temp_worker_state("tag-reordered");
        let mut peer = sample_peer();
        peer.tags.push("tag:day".into());
        peer.verified_at_unix -= 2;
        state
            .store
            .change_peer_tag_policy(&tag_policy(&["tag:day", "tag:night"]))
            .unwrap();
        let (shared, mut cancel) = ticketed_session(
            &state,
            &peer,
            AuthMode::HostApprovalPopup,
            vec![EXT_SESSION_RESUME.into()],
        );
        let mut newer = peer.clone();
        newer.verified_at_unix += 2;
        newer.tags = vec!["tag:night".into()];
        assert!(state.record_peer_check(&shared, Some(&mut newer), now_unix()));
        let mut delayed = peer.clone();
        delayed.verified_at_unix += 1;
        assert!(state.record_peer_check(&shared, Some(&mut delayed), now_unix()));
        assert_eq!(delayed.verified_at_unix, newer.verified_at_unix);
        assert_eq!(delayed.tags, newer.tags);
        state
            .store
            .change_peer_tag_policy(&tag_policy(&["tag:night"]))
            .unwrap();
        enforce_tags(&state);
        assert_eq!(is_live(&state), (true, true));
        assert!(cancel.try_recv().is_err());

        // A conflicting denial or a different identity is not mere reordering.
        assert!(!state.record_peer_check(&shared, Some(&mut peer), now_unix()));
        let mut other = newer;
        other.verified_at_unix -= 1;
        other.dns_name = "laptop.elsewhere.ts.net".into();
        assert!(!state.record_peer_check(&shared, Some(&mut other), now_unix()));
        state.finish_session(&shared.session_id);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_command_uses_latest_proof_for_approvals_sessions_and_grace() {
        let (dir, state) = temp_worker_state("tag-command");
        let mut peer = sample_peer();
        peer.verified_at_unix -= 1;
        peer.tags = vec!["tag:day".into(), "tag:other".into()];
        let mut guest = policy_peer("trusted-guest", 8);
        guest.tags.push("tag:elsewhere".into());
        set_rule(&state, &guest, PeerInboundPolicy::Trusted);
        let (shared, mut cancel) = ticketed_session(
            &state,
            &peer,
            AuthMode::UnattendedPin,
            vec![EXT_SESSION_RESUME.into()],
        );
        let (allowed, mut answer) = state.create_approval(&peer, true, false).unwrap();
        let (denied, mut rejected) = state.create_approval(&guest, true, false).unwrap();
        let writer = HostStore::for_dir(dir.clone(), false);
        writer
            .change_peer_tag_policy(&tag_policy(&["tag:night", "tag:day"]))
            .unwrap();
        enforce_tags(&state);
        assert_eq!(is_live(&state), (true, true));
        assert!(cancel.try_recv().is_err());
        assert_eq!(rejected.try_recv().unwrap(), ApprovalReply::default());
        assert!(!state.respond_approval(&denied.request_id, true, true));
        assert!(state.respond_approval(&allowed.request_id, true, true));
        assert_eq!(
            answer.try_recv().unwrap(),
            ApprovalReply::Decided(ApprovalDecision::AllowRemember)
        );
        assert!(state.create_approval(&guest, true, false).is_err());

        let mut renewed = peer.clone();
        renewed.verified_at_unix += 1;
        renewed.tags = vec!["tag:night".into()];
        assert!(state.record_peer_check(&shared, Some(&mut renewed), now_unix()));
        // Even the same session ID is not sufficient to publish a delayed result.
        let old_transport = SessionShared::new(
            shared.session_id.clone(),
            peer.clone(),
            vec![],
            false,
            state.clone(),
            TempVddList::default(),
        );
        assert!(!state.record_peer_check(&old_transport, Some(&mut peer), now_unix()));
        assert!(
            state.change_session_view(&shared, true, AdmissionTags::Verified, || {
                let mut summary = shared.summary();
                summary.view_only = true;
                Some(summary)
            })
        );
        // The command has not arrived yet. A control upgrade must see the
        // saved policy and the latest tags, not the ones on the original Hello.
        writer
            .change_peer_tag_policy(&tag_policy(&["tag:day"]))
            .unwrap();
        assert!(
            !state.change_session_view(&shared, false, AdmissionTags::Verified, || {
                Some(shared.summary())
            })
        );
        assert!(
            state
                .inner
                .lock()
                .unwrap()
                .resume
                .as_ref()
                .unwrap()
                .view_only
        );
        writer
            .change_peer_tag_policy(&tag_policy(&["tag:night"]))
            .unwrap();
        enforce_tags(&state);
        assert_eq!(is_live(&state), (true, true));
        assert!(
            !state.change_session_view(&shared, false, AdmissionTags::Skipped, || {
                panic!("control needs renewed tags")
            })
        );
        assert!(
            state.change_session_view(&shared, false, AdmissionTags::Verified, || {
                Some(shared.summary())
            })
        );
        assert!(matches!(
            state.file_stream_scope(&shared.session_id, &renewed),
            Some(SettingsScope::Admin)
        ));
        assert!(state.file_stream_scope(&shared.session_id, &peer).is_none());
        let mut wrong_dns = renewed.clone();
        wrong_dns.dns_name = "laptop.different.ts.net".into();
        assert!(state
            .file_stream_scope(&shared.session_id, &wrong_dns)
            .is_none());
        let slot = lose_connection(&state, &renewed);
        assert!(state.offer_resume(&wrong_dns).is_err());
        enforce_tags(&state);
        assert_eq!(is_live(&state), (true, true));
        writer
            .change_peer_tag_policy(&tag_policy(&["tag:day"]))
            .unwrap();
        enforce_tags(&state);
        assert_eq!(is_live(&state), (false, false));
        assert!(!state.resume_fits(&slot, &[EXT_SESSION_RESUME.into()], &[], &[]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_enforcement_fails_closed_without_current_evidence() {
        for missing in ["unavailable", "expired", "corrupt"] {
            let (dir, state) = temp_worker_state("tag-evidence");
            let mut peer = sample_peer();
            peer.tags.push("tag:office".into());
            set_rule(&state, &peer, PeerInboundPolicy::Trusted);
            let (shared, mut cancel) = ticketed_session(
                &state,
                &peer,
                AuthMode::RememberedDevice,
                vec![EXT_SESSION_RESUME.into()],
            );
            // A timeout was tolerable before the restriction was enabled. It
            // must not leave the old tags available to a later command.
            if missing == "unavailable" {
                assert!(state.record_peer_check(&shared, None, now_unix()));
            } else if missing == "expired" {
                let mut inner = state.inner.lock().unwrap();
                inner.active.as_mut().unwrap().peer.ttl_secs = 0;
            }
            state
                .store
                .change_peer_tag_policy(&tag_policy(&["tag:office"]))
                .unwrap();
            if missing == "corrupt" {
                std::fs::write(dir.join("peer-policy.bin"), b"unreadable").unwrap();
            }
            enforce_tags(&state);
            assert_eq!(
                cancel.try_recv().unwrap(),
                HostStop::Disconnect,
                "{missing}"
            );
            assert_eq!(is_live(&state), (false, false));
            assert!(shared.scope_held());
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn peer_tag_policy_reverification_does_not_retry_or_resume_on_loss_of_proof() {
        use std::future::ready;
        for unavailable in [false, true] {
            let (dir, state) = temp_worker_state("tag-renewal");
            let mut peer = sample_peer();
            peer.tags.push("tag:office".into());
            state
                .store
                .change_peer_tag_policy(&tag_policy(&["tag:office"]))
                .unwrap();
            let (shared, _cancel) = ticketed_session(
                &state,
                &peer,
                AuthMode::HostApprovalPopup,
                vec![EXT_SESSION_RESUME.into()],
            );
            let mut calls = 0;
            let check = session::reverify_peer(&shared, |ip| {
                assert_eq!(ip, peer.tailscale_ip);
                calls += 1;
                let mut current = peer.clone();
                ready(if calls == 1 {
                    Ok(current)
                } else if unavailable {
                    Err(TailnetError::TailscaleTimeout)
                } else {
                    current.tags.clear();
                    Ok(current)
                })
            });
            let error = timeout(Duration::from_secs(92), check)
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(calls, 2);
            assert!(!is_transient_error(&error));
            assert!(state
                .enter_resume_grace_with_desktop(
                    &shared.session_id,
                    DesktopKind::Default,
                    Instant::now(),
                )
                .is_none());
            state.finish_session(&shared.session_id);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn peer_tag_policy_never_overrides_approval_blocklist_or_control_limits() {
        let (dir, state) = temp_worker_state("tag-activation");
        let mut peer = sample_peer();
        peer.tags.push("tag:office".into());
        let shared = SessionShared::new(
            "test".into(),
            peer.clone(),
            vec![],
            false,
            state.clone(),
            TempVddList::default(),
        );
        let (pending, mut reply) = state.create_approval(&peer, true, false).unwrap();
        set_rule(&state, &peer, PeerInboundPolicy::Trusted);
        state
            .store
            .change_peer_tag_policy(&tag_policy(&["tag:lab"]))
            .unwrap();
        assert!(!state.respond_approval(&pending.request_id, true, true));
        assert_eq!(reply.try_recv().unwrap(), ApprovalReply::default());
        let allowed = |mode, desktop| {
            state
                .check_inbound_for_activation(
                    &peer,
                    AdmissionTags::Verified,
                    &shared.summary(),
                    mode,
                    desktop,
                )
                .is_ok()
        };
        for mode in [
            AuthMode::HostApprovalPopup,
            AuthMode::UnattendedPin,
            AuthMode::RememberedDevice,
            AuthMode::TotpOnly,
            AuthMode::OneTimeCode,
        ] {
            assert!(!allowed(mode, DesktopKind::Default));
        }
        state
            .store
            .change_peer_tag_policy(&tag_policy(&["tag:office"]))
            .unwrap();
        assert!(allowed(AuthMode::UnattendedPin, DesktopKind::Default));
        set_rule(&state, &peer, PeerInboundPolicy::Blocked);
        assert!(!allowed(AuthMode::HostApprovalPopup, DesktopKind::Default));
        set_rule(&state, &peer, PeerInboundPolicy::AlwaysApprove);
        assert!(allowed(AuthMode::HostApprovalPopup, DesktopKind::Default));
        assert!(!allowed(AuthMode::HostApprovalPopup, DesktopKind::Winlogon));
        assert!(!allowed(AuthMode::UnattendedPin, DesktopKind::Default));
        state
            .store
            .set_default_inbound_policy(DefaultInboundPolicy::AllowlistOnly)
            .unwrap();
        assert!(!allowed(AuthMode::HostApprovalPopup, DesktopKind::Default));
        set_rule(&state, &peer, PeerInboundPolicy::Trusted);
        state
            .store
            .set_peer_view_only(
                &peer.tailnet_name,
                &peer.peer_id,
                &peer.host_name,
                &peer.tailscale_ip.to_string(),
                true,
            )
            .unwrap();
        assert!(!allowed(AuthMode::UnattendedPin, DesktopKind::Default));
        let mut viewing = shared.summary();
        viewing.view_only = true;
        assert!(state
            .check_inbound_for_activation(
                &peer,
                AdmissionTags::Verified,
                &viewing,
                AuthMode::UnattendedPin,
                DesktopKind::Default,
            )
            .is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn peer_tag_policy_remembered_session_uses_current_membership_not_enrollment_tags() {
        let (dir, state) = temp_worker_state("tag-lease");
        let mut peer = sample_peer();
        peer.tags.push("tag:original".into());
        state.store.set_remember_policy(true).unwrap();
        let now = now_unix();
        let devices = DeviceSession::default();
        DeviceAttempt::prepare(
            state.store.clone(),
            &peer,
            Some("host"),
            &"f".repeat(64),
            false,
            now,
        )
        .unwrap()
        .offer(now)
        .unwrap()
        .accept(&devices, [7; 32], now)
        .unwrap();
        peer.tags = vec!["tag:office".into()];
        state
            .store
            .change_peer_tag_policy(&tag_policy(&["tag:office"]))
            .unwrap();
        let exts = [EXT_SESSION_RESUME.to_owned()];
        let (shared, _) =
            ticketed_session(&state, &peer, AuthMode::RememberedDevice, exts.to_vec());
        state
            .attach_device_session(&shared.session_id, &devices)
            .await
            .unwrap();
        assert!(state.record_peer_check(&shared, Some(&mut peer), now_unix()));
        let token = state
            .issue_resume_ticket_with_auth(
                &shared.session_id,
                &peer,
                0,
                AuthMode::RememberedDevice,
                false,
                false,
                exts.to_vec(),
                vec![],
                shared.codec.resume_handle(),
                &[],
                shared.temporary_vdd.clone(),
                devices,
            )
            .unwrap();
        let slot = lose_connection(&state, &peer);
        let (ok, ..) = state
            .consume_resume_ticket(
                &slot,
                &peer,
                false,
                &exts,
                &[],
                &[],
                (DesktopKind::Default, None),
                Some(&token),
                true,
            )
            .unwrap();
        assert!(ok);
        state.finish_session(&shared.session_id);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_requires_the_reconnecting_socket_to_match_before_and_after_redemption() {
        let (dir, state) = temp_worker_state("tag-redeem");
        let mut peer = sample_peer();
        peer.tags.push("tag:office".into());
        let exts = [EXT_SESSION_RESUME.to_owned()];
        for eligible in [false, true] {
            state
                .store
                .change_peer_tag_policy(&tag_policy(&["tag:office"]))
                .unwrap();
            let (shared, _) =
                ticketed_session(&state, &peer, AuthMode::HostApprovalPopup, exts.to_vec());
            let token = state
                .issue_resume_ticket(
                    &shared.session_id,
                    &peer,
                    0,
                    false,
                    exts.to_vec(),
                    vec![],
                    shared.codec.resume_handle(),
                    &[],
                    shared.temporary_vdd.clone(),
                    DeviceSession::default(),
                )
                .unwrap();
            let slot = lose_connection(&state, &peer);
            let mut incoming = peer.clone();
            if !eligible {
                incoming.tags.clear();
            }
            let (ok, vdd, ..) = state
                .consume_resume_ticket(
                    &slot,
                    &incoming,
                    false,
                    &exts,
                    &[],
                    &[],
                    (DesktopKind::Default, None),
                    Some(&token),
                    true,
                )
                .unwrap();
            assert_eq!(ok, eligible);
            if eligible {
                state
                    .store
                    .change_peer_tag_policy(&tag_policy(&["tag:other"]))
                    .unwrap();
                let result = state.activate_resumed_session_for_peer(
                    SettingsScope::Admin,
                    incoming,
                    AdmissionTags::Verified,
                    AuthMode::HostApprovalPopup,
                    DesktopKind::Default,
                    shared.summary(),
                    oneshot::channel().0,
                    vdd,
                    shared.codec.clone(),
                    0,
                );
                assert_eq!(result.unwrap_err(), "Connection declined");
            }
            state.finish_session(&shared.session_id);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn default_policy_evicts_every_untrusted_peer_and_spares_trusted_ones() {
        use AuthMode::{HostApprovalPopup, RememberedDevice, UnattendedPin};
        let (dir, state) = temp_worker_state("default-policy");
        let guest = policy_peer("peer-guest", 10);
        let friend = policy_peer("peer-friend", 11);
        set_rule(&state, &friend, PeerInboundPolicy::Trusted);

        for (default, peer, mode, kept) in [
            (
                DefaultInboundPolicy::AllowlistOnly,
                &guest,
                HostApprovalPopup,
                false,
            ),
            (
                DefaultInboundPolicy::AllowlistOnly,
                &guest,
                UnattendedPin,
                false,
            ),
            (
                DefaultInboundPolicy::AllowlistOnly,
                &friend,
                UnattendedPin,
                true,
            ),
            (
                DefaultInboundPolicy::AlwaysApprove,
                &guest,
                UnattendedPin,
                false,
            ),
            (
                DefaultInboundPolicy::AlwaysApprove,
                &guest,
                RememberedDevice,
                false,
            ),
            (
                DefaultInboundPolicy::AlwaysApprove,
                &guest,
                HostApprovalPopup,
                true,
            ),
            (
                DefaultInboundPolicy::AlwaysApprove,
                &friend,
                RememberedDevice,
                true,
            ),
            (DefaultInboundPolicy::AllowAll, &guest, UnattendedPin, true),
        ] {
            let store = &state.store;
            store
                .set_default_inbound_policy(DefaultInboundPolicy::AllowAll)
                .unwrap();
            let (id, mut cancelled) = live_session(&state, peer, mode);
            let (guest_item, guest_reply) = state.create_approval(&guest, true, false).unwrap();
            let (friend_item, _friend_reply) = state.create_approval(&friend, true, false).unwrap();

            store.set_default_inbound_policy(default).unwrap();
            let (reply, exit) = state.handle_command(WorkerCommand::EnforceDefaultPolicy);
            assert!(!exit && matches!(reply, WorkerReply::Ack { ok: true, .. }));

            let case = format!("{default:?} {} {mode:?}", peer.peer_id);
            assert_eq!(is_live(&state), (kept, kept), "{case}");
            assert_eq!(
                cancelled.try_recv().ok(),
                (!kept).then_some(HostStop::Disconnect),
                "{case}"
            );
            let WorkerReply::Snapshot(snapshot) = state.snapshot() else {
                panic!("expected snapshot");
            };
            let pending_approvals = snapshot.pending_approvals;
            let remember = |id: &str| {
                pending_approvals
                    .iter()
                    .find(|p| p.request_id == id)
                    .map(|p| p.can_remember)
            };
            assert_eq!(remember(&friend_item.request_id), Some(true), "{case}");
            match default {
                DefaultInboundPolicy::AllowlistOnly => {
                    assert_eq!(remember(&guest_item.request_id), None, "{case}");
                    assert_eq!(guest_reply.await.unwrap(), ApprovalReply::default());
                    assert!(state.create_approval(&guest, true, false).is_err());
                }
                DefaultInboundPolicy::AlwaysApprove => {
                    assert_eq!(remember(&guest_item.request_id), Some(false), "{case}");
                    // Remembering was withdrawn, so accepting can no longer enroll.
                    assert!(state.respond_approval(&guest_item.request_id, true, true));
                    assert_eq!(
                        guest_reply.await.unwrap(),
                        ApprovalReply::Decided(ApprovalDecision::new(true, false))
                    );
                    let (item, reply) = state.create_approval(&guest, true, false).unwrap();
                    let WorkerReply::Snapshot(snapshot) = state.snapshot() else {
                        panic!("expected snapshot");
                    };
                    assert!(snapshot
                        .pending_approvals
                        .iter()
                        .any(|p| p.request_id == item.request_id && !p.can_remember));
                    assert!(state.respond_approval(&item.request_id, true, true));
                    assert_eq!(
                        reply.await.unwrap(),
                        ApprovalReply::Decided(ApprovalDecision::Once)
                    );
                }
                DefaultInboundPolicy::AllowAll => {
                    assert_eq!(remember(&guest_item.request_id), Some(true), "{case}");
                }
            }
            state.finish_session(&id);
            state.disconnect_active();
            let mut inner = state.inner.lock().unwrap();
            inner.pending.clear();
            inner.resume = None;
        }

        // An unreadable policy evicts everyone, trusted or not.
        let (_, mut cancelled) = live_session(&state, &friend, HostApprovalPopup);
        std::fs::write(dir.join("peer-policy.bin"), b"corrupted").unwrap();
        state.enforce_default_policy();
        assert_eq!(is_live(&state), (false, false));
        assert!(cancelled.try_recv().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn allowlist_applies_at_activation_and_losing_trust_evicts_the_peer() {
        let (dir, state) = temp_worker_state("allowlist-activation");
        let peer = policy_peer("peer-a", 12);
        state
            .store
            .set_default_inbound_policy(DefaultInboundPolicy::AllowlistOnly)
            .unwrap();
        let activate = |desktop: DesktopKind, mode: AuthMode| {
            let id = state.reserve_attempt(None).unwrap();
            let shared = SessionShared::new(
                id.clone(),
                peer.clone(),
                vec![],
                false,
                state.clone(),
                TempVddList::default(),
            );
            let (tx, _rx) = oneshot::channel();
            let result = state.activate_new_session_for_peer(
                &id,
                SettingsScope::Admin,
                0,
                peer.clone(),
                AdmissionTags::Verified,
                mode,
                desktop,
                shared.summary(),
                tx,
                TempVddList::default(),
                shared.codec.clone(),
            );
            state.release_attempt(&id);
            result.map(|_| ()).map_err(|e| e.to_string())
        };
        let declined = Err("Connection declined".to_owned());
        for mode in [AuthMode::UnattendedPin, AuthMode::HostApprovalPopup] {
            assert_eq!(activate(DesktopKind::Default, mode), declined);
        }
        // Under an AlwaysApprove default, a peer without a rule cannot use the PIN
        // or reach Winlogon, where nobody can answer the popup.
        state
            .store
            .set_default_inbound_policy(DefaultInboundPolicy::AlwaysApprove)
            .unwrap();
        assert_eq!(
            activate(DesktopKind::Default, AuthMode::UnattendedPin),
            declined
        );
        assert_eq!(
            activate(DesktopKind::Winlogon, AuthMode::HostApprovalPopup),
            declined
        );

        state
            .store
            .set_default_inbound_policy(DefaultInboundPolicy::AllowlistOnly)
            .unwrap();
        set_rule(&state, &peer, PeerInboundPolicy::Trusted);
        let (id, mut cancelled) = live_session(&state, &peer, AuthMode::UnattendedPin);
        assert_eq!(is_live(&state), (true, true));
        let change = state
            .store
            .change_peer_inbound_policy(
                &peer.tailnet_name,
                &peer.peer_id,
                "",
                "",
                PeerInboundPolicy::Default,
            )
            .unwrap();
        assert_eq!(change.effective, EffectiveInboundPolicy::Blocked);
        // Refused from the moment the rule is gone, then evicted.
        assert!(!state.can_attach_file_stream(&id, &peer));
        let _ = state.handle_command(WorkerCommand::EnforcePeerPolicy {
            network: peer.tailnet_name.clone(),
            peer_id: peer.peer_id.clone(),
            policy: change.effective,
        });
        assert_eq!(is_live(&state), (false, false));
        assert!(cancelled.try_recv().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resume_grace_retries_desktop_query_and_tolerates_pre_grace_scope_held() {
        use std::sync::atomic::AtomicUsize;

        // 1) Transient None / Unknown recovers within the 6-retry window.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = calls.clone();
        let desktop = query_resume_desktop_with(
            move || {
                let n = calls_c.fetch_add(1, Ordering::AcqRel);
                async move {
                    match n {
                        0 | 1 => None,
                        2 => Some(DesktopKind::Unknown),
                        _ => Some(DesktopKind::Default),
                    }
                }
            },
            |_| async {},
        )
        .await;
        assert_eq!(desktop, Some(DesktopKind::Default));
        assert_eq!(calls.load(Ordering::Acquire), 4);

        // 2) Known non-controllable desktop (ScreenSaver) returns immediately without retrying.
        let ss_calls = Arc::new(AtomicUsize::new(0));
        let ss_calls_c = ss_calls.clone();
        let ss = query_resume_desktop_with(
            move || {
                ss_calls_c.fetch_add(1, Ordering::AcqRel);
                async { Some(DesktopKind::ScreenSaver) }
            },
            |_| async {},
        )
        .await;
        assert_eq!(ss, Some(DesktopKind::ScreenSaver));
        assert_eq!(ss_calls.load(Ordering::Acquire), 1);

        // 3) Transient pre-grace `scope_held` tick must NOT block enter_resume_grace,
        //    whereas an expired `missing_since >= CONSOLE_GRACE` MUST refuse it.
        let (dir, state) = temp_worker_state("resume-grace-scope");
        let peer = sample_peer();
        let setup_session = |state: &Arc<WorkerState>| {
            let id = state.reserve_attempt(None).unwrap();
            let vdd = TempVddList::default();
            let shared = SessionShared::new(
                id.clone(),
                peer.clone(),
                vec![EXT_SESSION_RESUME.into(), EXT_DESKTOP_STATE.into()],
                false,
                state.clone(),
                vdd.clone(),
            );
            let (tx, _rx) = oneshot::channel();
            let scope_held = state
                .activate_new_session_for_peer(
                    &id,
                    SettingsScope::Admin,
                    0,
                    peer.clone(),
                    AdmissionTags::Verified,
                    AuthMode::HostApprovalPopup,
                    DesktopKind::Default,
                    shared.summary(),
                    tx,
                    vdd.clone(),
                    shared.codec.clone(),
                )
                .unwrap();
            let _token = state
                .issue_resume_ticket_with_auth(
                    &id,
                    &peer,
                    0,
                    AuthMode::HostApprovalPopup,
                    false,
                    false,
                    vec![EXT_SESSION_RESUME.into(), EXT_DESKTOP_STATE.into()],
                    vec![],
                    shared.codec.resume_handle(),
                    &[],
                    vdd,
                    DeviceSession::default(),
                )
                .unwrap();
            (id, scope_held)
        };

        // Case A: transient 1-tick scope_held (missing_since < CONSOLE_GRACE) and
        // summary momentarily marked Unknown -> still enters resume grace!
        let (id_a, scope_held_a) = setup_session(&state);
        scope_held_a.store(true, Ordering::Release);
        let now = Instant::now();
        {
            let mut inner = state.inner.lock().unwrap();
            let active = inner.active.as_mut().unwrap();
            active.missing_since = Some(now - Duration::from_millis(250));
            active.summary.active_desktop = DesktopKind::Unknown;
        }
        let slot = state
            .enter_resume_grace_with_desktop(&id_a, DesktopKind::Default, now)
            .expect("transient pre-grace scope_held tick must not wipe resume ticket");
        assert_eq!(slot.session_id, id_a);
        state.finish_session(&id_a);

        // Case B: expired console missing grace (>= CONSOLE_GRACE) -> refuses resume grace.
        let (id_b, scope_held_b) = setup_session(&state);
        scope_held_b.store(true, Ordering::Release);
        {
            let mut inner = state.inner.lock().unwrap();
            inner.active.as_mut().unwrap().missing_since =
                Some(now - CONSOLE_GRACE - Duration::from_millis(50));
        }
        assert!(
            state
                .enter_resume_grace_with_desktop(&id_b, DesktopKind::Default, now)
                .is_none(),
            "expired missing_since must not enter resume grace"
        );
        state.finish_session(&id_b);

        // Case C: ScreenSaver live desktop -> refuses resume grace.
        let (id_c, _) = setup_session(&state);
        assert!(state
            .enter_resume_grace_with_desktop(&id_c, DesktopKind::ScreenSaver, now)
            .is_none());
        state.finish_session(&id_c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A session that may have a cover. No window is ever made: the cover is refused as soon
    /// as it is tried, which the flag tells.
    fn cover_session(state: &Arc<WorkerState>) -> (SessionShared, TempVddList, Arc<AtomicBool>) {
        let tried = Arc::new(AtomicBool::new(false));
        let seen = tried.clone();
        let vdd = TempVddList::default();
        vdd.lock().unwrap().display.curtain = Arc::new(display::CurtainControl::new(
            tailnet_desk_capture::HostPrivacyCurtain::with_desktop_check(move || {
                seen.store(true, Ordering::Release);
                false
            }),
        ));
        let shared = SessionShared::new(
            state.reserve_attempt(None).unwrap(),
            sample_peer(),
            vec![EXT_DESKTOP_STATE.into(), EXT_HOST_CURTAIN.into()],
            false,
            state.clone(),
            vdd.clone(),
        );
        (shared, vdd, tried)
    }

    fn start_cover_session(
        state: &WorkerState,
        summary: ServiceHostSession,
        vdd: &TempVddList,
    ) -> Arc<AtomicBool> {
        let id = summary.session_id.clone();
        let (cancel, _) = oneshot::channel();
        let scope = SettingsScope::Admin;
        state
            .activate_new_session(&id, scope, 0, summary, cancel, vdd.clone())
            .unwrap()
    }

    fn allow_cover(state: &WorkerState, allowed: bool) {
        state.set_options(ServiceHostOptions {
            allow_host_curtain: allowed,
            ..state.options()
        });
    }

    /// A request asks only once whether a cover is allowed, so nothing may be missing here.
    #[test]
    fn whatever_forbids_a_cover_also_cancels_a_request_on_its_way() {
        use tailnet_desk_capture::{cover::WatchedCover, CloseRequest};
        type Event = fn(&WorkerState, &SessionShared);
        let events: [(&str, Event); 7] = [
            ("disabledByHost", |state, _| allow_cover(state, false)),
            ("privacyPaused", |state, _| {
                assert!(state.set_privacy(Some(true), None));
            }),
            ("viewOnly", |_, shared| assert!(shared.set_view_only(true))),
            ("secureDesktop", |_, shared| {
                let policy = Default::default();
                shared.apply_transition(1, DesktopKind::Winlogon, false, false, true, policy);
            }),
            ("secureDesktop", |_, shared| {
                shared.observe_file_desktop(DesktopKind::Winlogon);
            }),
            // The console is held, and then the session has ended.
            ("secureDesktop", |state, _| {
                state.enforce_active_scope(ScopeCheck::Missing, false);
            }),
            ("applyFailed", |state, shared| {
                state.finish_session(&shared.summary().session_id);
            }),
        ];
        for (number, (reason, event)) in events.into_iter().enumerate() {
            let (dir, state) = temp_worker_state("cover-forbidden");
            allow_cover(&state, true);
            let (mut shared, vdd, tried) = cover_session(&state);
            shared.scope_held = start_cover_session(&state, shared.summary(), &vdd);
            let curtain = shared.curtain.clone();
            let ask = |received| {
                let screens = || Some(vec![]);
                match curtain.set_curtain("c".into(), true, received, screens, None) {
                    WireMessage::HostCurtainState { active, reason, .. } => (active, reason),
                    other => panic!("unexpected {other:?}"),
                }
            };
            let received = curtain.asked();
            // Its windows are being made.
            let windows = CloseRequest::default();
            curtain.watch().begin(windows.clone());
            event(&state, &shared);
            assert!(windows.is_marked(), "event {number} lets them open");
            // It is over before the request gets its turn.
            curtain.set_allowed(true);
            // The service names the desktop of this PC when it knows no other reason.
            let (active, why) = ask(received);
            assert!(!active && !tried.load(Ordering::Acquire), "event {number}");
            if reason != "applyFailed" {
                assert_eq!(why.as_deref(), Some(reason), "event {number}");
            }
            // The next request is a new one.
            ask(curtain.asked());
            assert!(tried.load(Ordering::Acquire), "event {number}");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// The cover stays the same object when the viewer comes back, but it is a new cover.
    #[test]
    fn a_console_check_for_an_earlier_connection_leaves_the_resumed_session_alone() {
        use tailnet_desk_capture::{cover::WatchedCover, CloseRequest};
        type Check = fn(&WorkerState, &Arc<AtomicBool>);
        let checks: [(&str, bool, Check); 3] = [
            // The viewer comes back while the check runs.
            ("a check that takes long", true, |state, _| {
                state.enforce_active_scope(ScopeCheck::Missing, false);
            }),
            // It is back before the answer about the console is used.
            ("an old answer", false, |state, earlier| {
                state.enforce_scope_of(Some(earlier), ScopeCheck::Missing, false);
            }),
            ("a late hold", false, |state, earlier| {
                assert!(!state.hold_connection(earlier));
            }),
        ];
        for (name, meanwhile, check) in checks {
            let (dir, state) = temp_worker_state("cover-resumed");
            allow_cover(&state, true);
            let (shared, vdd, _) = cover_session(&state);
            let earlier = start_cover_session(&state, shared.summary(), &vdd);
            let curtain = shared.curtain.clone();
            let windows = CloseRequest::default();
            let come_back = {
                let (state, summary) = (state.clone(), shared.summary());
                let (curtain, windows) = (curtain.clone(), windows.clone());
                move || {
                    let mut inner = state.inner.lock().unwrap();
                    inner.active.as_mut().unwrap().summary.state = "reconnecting".into();
                    drop(inner);
                    let (cancel, _) = oneshot::channel();
                    state
                        .activate_resumed_session(SettingsScope::Admin, summary, cancel, vdd, 0)
                        .unwrap();
                    // The viewer covers the screens again.
                    curtain.watch().begin(windows);
                }
            };
            if meanwhile {
                *state.console_checked.lock().unwrap() = Some(Box::new(come_back));
            } else {
                come_back();
            }
            let epoch = shared.privacy.media_epoch();
            check(&state, &earlier);
            assert!(state.console_checked.lock().unwrap().is_none(), "{name}");
            let current = state.connection().expect(name);
            assert!(!Arc::ptr_eq(&current, &earlier), "{name}");
            assert!(!windows.is_marked(), "{name} ended the new cover");
            assert!(!current.load(Ordering::Acquire), "{name}");
            assert!(shared.privacy.allow_video_for_epoch(epoch), "{name}");
            assert!(earlier.load(Ordering::Acquire) || name == "an old answer");

            // A check for the connection that is there still does all of that.
            assert!(state.hold_connection(&current));
            assert!(windows.is_marked() && current.load(Ordering::Acquire));
            assert!(!shared.privacy.allow_video_for_epoch(epoch));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// Two changes that come close together must not be applied in the wrong order.
    #[test]
    fn a_cover_is_forbidden_in_one_step_with_the_change_of_the_session() {
        use tailnet_desk_capture::cover::WatchedCover;
        fn in_one_step(
            state: &WorkerState,
            curtain: &display::CurtainControl,
            what: &str,
            change: impl FnOnce() + Send,
        ) {
            // Whoever ends a cover or tells about it stops here.
            let watch = curtain.watch();
            std::thread::scope(|scope| {
                let changing = scope.spawn(change);
                let end = Instant::now() + Duration::from_secs(5);
                let mut locked = 0;
                while locked < 20 && Instant::now() < end {
                    let free = state.inner.try_lock().is_ok();
                    locked = if free { 0 } else { locked + 1 };
                    std::thread::sleep(Duration::from_millis(5));
                }
                let waits = !changing.is_finished();
                drop(watch);
                changing.join().unwrap();
                assert!(waits && locked == 20, "{what}: the session was unlocked");
            });
        }
        let (dir, state) = temp_worker_state("cover-one-step");
        allow_cover(&state, true);
        let (mut shared, vdd, _) = cover_session(&state);
        let curtain = shared.curtain.clone();
        // Asking for it takes the lock of the watch as well.
        let summary = shared.summary();
        in_one_step(&state, &curtain, "a new session", || {
            shared.scope_held = start_cover_session(&state, summary, &vdd);
        });
        assert!(curtain.is_allowed());
        in_one_step(&state, &curtain, "the permission", || {
            allow_cover(&state, false);
        });
        in_one_step(&state, &curtain, "a pause", || {
            assert!(state.set_privacy(Some(true), None));
        });
        // The connection comes back, and the permission was given in between.
        {
            let mut inner = state.inner.lock().unwrap();
            inner.options.allow_host_curtain = true;
            inner.active.as_mut().unwrap().summary.state = "reconnecting".into();
        }
        let summary = shared.summary();
        let id = summary.session_id.clone();
        in_one_step(&state, &curtain, "a resumed session", || {
            let (cancel, _) = oneshot::channel();
            state
                .activate_resumed_session(SettingsScope::Admin, summary, cancel, vdd.clone(), 0)
                .unwrap();
        });
        in_one_step(&state, &curtain, "the end", || state.finish_session(&id));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn snapshot_and_options_never_block_while_curtain_is_busy() {
        let (dir, state) = temp_worker_state("curtain-lock-split");
        let peer = sample_peer();
        let id = state.reserve_attempt(None).unwrap();
        let vdd = TempVddList::default();
        let shared = SessionShared::new(
            id.clone(),
            peer.clone(),
            vec![EXT_DESKTOP_STATE.into(), EXT_HOST_CURTAIN.into()],
            false,
            state.clone(),
            vdd.clone(),
        );
        let (tx, _rx) = oneshot::channel();
        state
            .activate_new_session_for_peer(
                &id,
                SettingsScope::Admin,
                0,
                peer.clone(),
                AdmissionTags::Verified,
                AuthMode::HostApprovalPopup,
                DesktopKind::Default,
                shared.summary(),
                tx,
                vdd.clone(),
                shared.codec.clone(),
            )
            .unwrap();

        // Hold `temporary_vdd` lock from another scope (simulating concurrent VDD mutation)
        // and verify `WorkerState::snapshot()`, `set_options()`, `set_privacy()`, and
        // `SessionShared::summary()` complete immediately without touching `temporary_vdd`.
        let _vdd_held = vdd.lock().unwrap();
        assert!(matches!(
            state.snapshot(),
            WorkerReply::Snapshot(s)
                if s.active_session
                    .as_ref()
                    .is_some_and(|s| !s.host_curtain_active)
        ));
        assert!(!shared.summary().host_curtain_active);
        let mut opts = state.options();
        opts.allow_host_curtain = true;
        state.set_options(opts.clone());
        assert!(shared.curtain.is_allowed());
        opts.allow_host_curtain = false;
        state.set_options(opts);
        assert!(!shared.curtain.is_allowed());
        assert!(state.set_privacy(Some(true), None));
        assert!(matches!(
            state.snapshot(),
            WorkerReply::Snapshot(s)
                if s.active_session
                    .as_ref()
                    .is_some_and(|s| s.privacy_paused && !s.host_curtain_active)
        ));
        drop(_vdd_held);
        state.finish_session(&id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn approval_popup_wait_does_not_block_owner_pin_or_resume_and_is_superseded() {
        let (dir, state) = temp_worker_state("approval-supersede");
        let pin = PinCredential::from_pin("849271").unwrap();
        state.store.save_pin(&pin).unwrap();
        assert!(state.reload_pin());

        let attacker = policy_peer("peer-attacker", 40);
        let owner = policy_peer("peer-owner", 41);

        // Attacker enters approval popup wait (does NOT reserve attempt_in_flight).
        let (_attacker_tx, mut attacker_rx) = tokio::io::duplex(32);
        let mut attacker_auth = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
        let attacker_wait = authorize_peer(
            &state,
            &attacker,
            &mut attacker_auth,
            proof(None, None),
            DesktopKind::Default,
            &mut attacker_rx,
        );
        tokio::pin!(attacker_wait);
        tokio::select! {
            biased;
            _ = &mut attacker_wait => panic!("attacker approval should stay pending"),
            () = std::future::ready(()) => {}
        }
        assert!(state.inner.lock().unwrap().attempt_in_flight.is_none());
        assert_eq!(state.inner.lock().unwrap().pending.len(), 1);

        // Owner authenticates via PIN and reserves/activates while attacker is still waiting.
        let verdict = state
            .verify_unattended(
                &owner,
                AuthMode::UnattendedPin,
                &proof(Some("849271"), None),
                false,
                now_unix(),
                DesktopKind::Default,
                |_| true,
                || false,
            )
            .unwrap();
        assert_eq!(verdict.status, AuthStatus::Accepted);
        let attempt_id = state
            .reserve_attempt_with_policy(None, "TailnetDesk", state.store.totp_status().ok())
            .expect("owner must not be blocked with Host already connected");
        let displays = TempVddList::default();
        let shared = SessionShared::new(
            attempt_id.clone(),
            owner.clone(),
            vec![EXT_SESSION_RESUME.into()],
            false,
            state.clone(),
            displays.clone(),
        );
        let (cancel_tx, _cancel_rx) = oneshot::channel();
        state
            .activate_new_session_for_peer(
                &attempt_id,
                SettingsScope::Admin,
                verdict.generation,
                owner.clone(),
                AdmissionTags::Verified,
                AuthMode::UnattendedPin,
                DesktopKind::Default,
                shared.summary(),
                cancel_tx,
                displays.clone(),
                shared.codec.clone(),
            )
            .expect("owner session activation must succeed");

        // Attacker's waiting popup is automatically superseded with Host already connected.
        assert!(state.inner.lock().unwrap().pending.is_empty());
        assert_eq!(
            attacker_wait.await.err().as_deref(),
            Some("Host already connected")
        );

        // Superseding must not charge a denial strike once the owner disconnects.
        state.finish_session(&attempt_id);
        let (item, _rx) = state.create_approval(&attacker, false, false).unwrap();
        assert!(state.respond_approval(&item.request_id, true, false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn approval_requests_rate_limit_duplicates_and_escalate_on_deny_timeout_cancel() {
        let (dir, state) = temp_worker_state("approval-cooldown");
        let attacker = policy_peer("peer-spammer", 50);
        let friend = policy_peer("peer-friend", 51);

        // 1) Concurrent duplicate approval from same peer is rate-limited.
        let (_a1_tx, mut a1_rx) = tokio::io::duplex(32);
        let mut auth1 = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
        let wait1 = authorize_peer(
            &state,
            &attacker,
            &mut auth1,
            proof(None, None),
            DesktopKind::Default,
            &mut a1_rx,
        );
        tokio::pin!(wait1);
        tokio::select! {
            biased;
            _ = &mut wait1 => panic!("first approval should stay pending"),
            () = std::future::ready(()) => {}
        }

        let (_a2_tx, mut a2_rx) = tokio::io::duplex(32);
        let mut auth2 = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
        let dup = authorize_peer(
            &state,
            &attacker,
            &mut auth2,
            proof(None, None),
            DesktopKind::Default,
            &mut a2_rx,
        )
        .await
        .unwrap();
        assert_eq!(dup.status, AuthStatus::RateLimited);
        assert!(dup.retry_after.is_some_and(|s| s >= 1));
        assert_eq!(state.inner.lock().unwrap().pending.len(), 1);

        // 2) Operator denies -> 30s cooldown.
        let req_id = state.inner.lock().unwrap().pending[0]
            .item
            .request_id
            .clone();
        assert!(state.respond_approval(&req_id, false, false));
        assert_eq!(wait1.await.unwrap().status, AuthStatus::Rejected);

        let (_tx, mut rx) = tokio::io::duplex(32);
        let mut auth = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
        let limited = authorize_peer(
            &state,
            &attacker,
            &mut auth,
            proof(None, None),
            DesktopKind::Default,
            &mut rx,
        )
        .await
        .unwrap();
        assert_eq!(limited.status, AuthStatus::RateLimited);
        assert_eq!(limited.retry_after, Some(30));

        // Unrelated peer is not blocked by attacker's cooldown.
        let (friend_item, _friend_rx) = state.create_approval(&friend, false, false).unwrap();
        assert!(state.respond_approval(&friend_item.request_id, true, false));

        // 3) Advance 30s -> timeout escalates cooldown to 60s.
        tokio::time::advance(Duration::from_secs(30)).await;
        let (_t_tx, mut t_rx) = tokio::io::duplex(32);
        let mut t_auth = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
        let wait_timeout = authorize_peer(
            &state,
            &attacker,
            &mut t_auth,
            proof(None, None),
            DesktopKind::Default,
            &mut t_rx,
        );
        tokio::pin!(wait_timeout);
        tokio::select! {
            biased;
            _ = &mut wait_timeout => panic!("timeout approval should wait"),
            () = std::future::ready(()) => {}
        }
        tokio::time::advance(Duration::from_secs(31)).await;
        let timed_out = wait_timeout.await.unwrap();
        assert_eq!(timed_out.status, AuthStatus::Rejected);
        assert!(timed_out.timed_out);

        let (_tx2, mut rx2) = tokio::io::duplex(32);
        let mut auth_r2 = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
        let limited2 = authorize_peer(
            &state,
            &attacker,
            &mut auth_r2,
            proof(None, None),
            DesktopKind::Default,
            &mut rx2,
        )
        .await
        .unwrap();
        assert_eq!(limited2.status, AuthStatus::RateLimited);
        assert_eq!(limited2.retry_after, Some(60));

        // 4) Advance 60s -> client cancel (EOF) escalates cooldown to 120s.
        tokio::time::advance(Duration::from_secs(60)).await;
        let (c_tx, mut c_rx) = tokio::io::duplex(32);
        drop(c_tx);
        let mut c_auth = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
        assert_eq!(
            authorize_peer(
                &state,
                &attacker,
                &mut c_auth,
                proof(None, None),
                DesktopKind::Default,
                &mut c_rx,
            )
            .await
            .err()
            .as_deref(),
            Some(CONNECTION_CLOSED)
        );
        let (_tx3, mut rx3) = tokio::io::duplex(32);
        let mut auth_r3 = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
        let limited3 = authorize_peer(
            &state,
            &attacker,
            &mut auth_r3,
            proof(None, None),
            DesktopKind::Default,
            &mut rx3,
        )
        .await
        .unwrap();
        assert_eq!(limited3.status, AuthStatus::RateLimited);
        assert_eq!(limited3.retry_after, Some(120));

        // 5) Advance 120s -> operator Allow clears cooldown so next deny resets to 30s.
        tokio::time::advance(Duration::from_secs(120)).await;
        let (ok_item, _ok_rx) = state.create_approval(&attacker, false, false).unwrap();
        assert!(state.respond_approval(&ok_item.request_id, true, false));
        let (deny_item, _deny_rx) = state.create_approval(&attacker, false, false).unwrap();
        assert!(state.respond_approval(&deny_item.request_id, false, false));
        assert_eq!(
            state.create_approval(&attacker, false, false).err(),
            Some(ApprovalError::RateLimited(30))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_preauth_guard_and_tag_admission_reject_blocked_peers_without_starving_others() {
        let (dir, state) = temp_worker_state("preauth-tag-gate");
        state
            .store
            .change_peer_tag_policy(&tag_policy(&["tag:staff"]))
            .unwrap();
        let mut blocked = policy_peer("peer-guest", 60);
        blocked.tags = vec!["tag:guest".into()];
        let mut allowed = policy_peer("peer-staff", 61);
        allowed.tags = vec!["tag:staff".into()];

        let preauth = PreAuthLimiter::default();
        // Attacker opening 5 idle connections cannot exhaust pre-auth slots for another IP.
        let mut attacker_permits = Vec::new();
        for _ in 0..5 {
            if let Some(permit) = preauth.try_acquire(blocked.tailscale_ip.into()) {
                attacker_permits.push(permit);
            }
        }
        assert_eq!(
            attacker_permits.len(),
            tailnet_desk_tailnet::DEFAULT_PREAUTH_PER_IP_LIMIT
        );
        let owner_permit = preauth
            .try_acquire(allowed.tailscale_ip.into())
            .expect("legitimate IP must not be starved");

        // Early pre-TLS admission predicate rejects tag-blocked peer immediately and admits staff.
        assert!(state.admit_peer(&blocked).is_none());
        assert_eq!(
            state.admit_peer(&allowed),
            Some(EffectiveInboundPolicy::Normal)
        );
        drop(owner_permit);
        drop(attacker_permits);
        assert_eq!(
            preauth.available_global(),
            tailnet_desk_tailnet::DEFAULT_PREAUTH_GLOBAL_LIMIT
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
