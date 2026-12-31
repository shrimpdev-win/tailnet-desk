//! Authoritative settings-access enforcement, lease tracking, and separate
//! rate limiting for `TailnetDeskSvc` (Invariants I1-I12).
#![deny(clippy::wildcard_enum_match_arm)]

use crate::{
    now_unix, query_active_console_session_id,
    store::{
        totp_otc::{active_scope, SettingsEnforcement},
        SettingsScope,
    },
    HostStore, ServiceError,
};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};
use tailnet_desk_protocol::{
    evaluate_settings_gate, is_trusted_for_settings, DefaultInboundPolicy, PeerInboundPolicy,
    RemoteSettingsAccess, RequiredFactors, ServiceHostOptions, ServiceHostSession,
    ServiceIpcRequest as Request, SettingsAccessSnapshot, SettingsGateContext, SettingsGateState,
    SettingsOperation, SettingsProtectionPolicy, SettingsProtectionSupport, SettingsSessionMode,
    UnattendedAuthMode,
};
use tailnet_desk_tailnet::AuthRateLimiter;

const LOCAL_LEASE_IDLE_TTL: Duration = Duration::from_secs(5 * 60);
const LOCAL_LEASE_MAX_TTL: Duration = Duration::from_secs(30 * 60);
const RECENT_PROOF_TTL: Duration = Duration::from_secs(5 * 60);

/// Pre-wait baseline captured at IPC entry before any worker exchange,
/// `unlock_or_resume` wait, `unlock_serial` wait, or PBKDF2 verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UnlockBaseline {
    local_invalidation_gen: u64,
    remote_invalidation_gen: u64,
    console_session: u32,
}

/// Private proof token minted ONLY by [`SettingsAccessManager::authorize`].
/// Any protected write path requiring `&SettingsGrant` cannot be invoked without
/// passing the central settings gate.
#[derive(Debug)]
pub(crate) struct SettingsGrant {
    moment: Option<Moment>,
    baseline: UnlockBaseline,
}

impl PartialEq for SettingsGrant {
    fn eq(&self, other: &Self) -> bool {
        self.moment == other.moment
    }
}

impl Eq for SettingsGrant {}

/// The session, its live state, the number of its latest pause, and whether that
/// one lasts.
#[derive(Debug, PartialEq, Eq)]
struct Moment {
    session_id: String,
    state: String,
    pause: Option<u64>,
    paused: bool,
}

impl SettingsGrant {
    /// Whether the viewer can still do just as much as when this was granted.
    pub(crate) fn still_fits(&self, active: Option<&ActiveSessionInfo>) -> bool {
        self.moment == active.map(ActiveSessionInfo::moment)
    }

    pub(crate) fn with_baseline(mut self, baseline: UnlockBaseline) -> Self {
        self.baseline = baseline;
        self
    }

    pub(crate) fn baseline(&self) -> UnlockBaseline {
        self.baseline
    }
}

/// Whether the request is void once its caller has given up. What only takes access away is
/// made however late it is, and an attempt to unlock counts in any case. Where that depends
/// on what is stored, whoever stores the change calls `caller::changes_access`.
pub(crate) fn void_without_caller(req: &Request) -> bool {
    let takes_away = matches!(
        req,
        Request::SetRememberPolicy { enabled: false }
            | Request::RevokeRememberedDevice { .. }
            | Request::RevokeOneTimeCode { .. }
            // Both proofs are the strictest way to sign in.
            | Request::SetUnattendedAuthMode {
                mode: UnattendedAuthMode::PinAndTotp
            }
            | Request::SetPreLoginAccess { enabled: false, .. }
            | Request::SetPeerViewOnly {
                view_only_only: true,
                ..
            }
            | Request::SetPeerInboundPolicy {
                policy: tailnet_desk_protocol::PeerInboundPolicy::Blocked,
                ..
            }
    );
    !takes_away
        && matches!(
            classify_request(req),
            SettingsOperation::Mutate
                | SettingsOperation::Weaken
                | SettingsOperation::Resume
                | SettingsOperation::Recovery
        )
}

/// What a change of the settings does to the access that others have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AccessChange {
    /// It only takes some away.
    Narrower,
    /// It takes some away and changes something else as well.
    Mixed,
    Other,
}

impl AccessChange {
    pub(crate) fn new(narrower: bool, anything_else: bool) -> Self {
        match (narrower, anything_else) {
            (true, false) => Self::Narrower,
            (true, true) => Self::Mixed,
            (false, _) => Self::Other,
        }
    }
}

/// What `current` and `next` both allow. What gives nobody access stays as it is now.
pub fn options_both_allow(
    current: &ServiceHostOptions,
    next: &ServiceHostOptions,
) -> ServiceHostOptions {
    let ServiceHostOptions {
        share_clipboard_to_viewer,
        auto_create_vdd_on_headless,
        allow_remote_vdd_control,
        cleanup_temp_vdd_on_disconnect,
        allow_uac_control,
        allow_host_curtain,
        allow_hevc,
        auto_lock_on_disconnect,
        host_disarm_at_unix,
        allow_ghost_pointer,
    } = *current;
    ServiceHostOptions {
        share_clipboard_to_viewer: share_clipboard_to_viewer && next.share_clipboard_to_viewer,
        auto_create_vdd_on_headless,
        allow_remote_vdd_control: allow_remote_vdd_control && next.allow_remote_vdd_control,
        cleanup_temp_vdd_on_disconnect,
        allow_uac_control: allow_uac_control && next.allow_uac_control,
        allow_host_curtain: allow_host_curtain && next.allow_host_curtain,
        allow_hevc,
        auto_lock_on_disconnect: auto_lock_on_disconnect || next.auto_lock_on_disconnect,
        // Hosting without an end lasts longest.
        host_disarm_at_unix: host_disarm_at_unix
            .into_iter()
            .chain(next.host_disarm_at_unix)
            .min(),
        allow_ghost_pointer: allow_ghost_pointer && next.allow_ghost_pointer,
    }
}

/// `current` after a change from `was` to `options`. Without `was` all of them are meant.
pub fn apply_change(
    current: &ServiceHostOptions,
    was: Option<&ServiceHostOptions>,
    options: &ServiceHostOptions,
) -> ServiceHostOptions {
    let Some(was) = was else {
        return options.clone();
    };
    macro_rules! changed {
        ($($option:ident),*) => {{
            // Fails to compile if an option is missing.
            let ServiceHostOptions { $($option),* } = *options;
            ServiceHostOptions {
                $($option: if $option == was.$option { current.$option } else { $option }),*
            }
        }};
    }
    changed!(
        share_clipboard_to_viewer,
        auto_create_vdd_on_headless,
        allow_remote_vdd_control,
        cleanup_temp_vdd_on_disconnect,
        allow_uac_control,
        allow_host_curtain,
        allow_hevc,
        auto_lock_on_disconnect,
        host_disarm_at_unix,
        allow_ghost_pointer
    )
}

pub(crate) fn access_change(
    current: &ServiceHostOptions,
    next: &ServiceHostOptions,
) -> AccessChange {
    let both = options_both_allow(current, next);
    AccessChange::new(both != *current, both != *next)
}

/// Exhaustive request classifier. Adding a new `ServiceIpcRequest` variant
/// fails compilation here until its protection class is explicitly assigned. The app asks
/// here too when it hosts by itself.
pub fn classify_request(req: &Request) -> SettingsOperation {
    match req {
        Request::GetStatus
        | Request::QueryDesktop
        | Request::GetHostSnapshot
        | Request::GetSettingsAccess
        | Request::RefreshPreLoginStatus
        | Request::GetTotpStatus => SettingsOperation::Public,

        Request::DisconnectHostSession { .. }
        | Request::SetHostPrivacyPaused { paused: true, .. }
        | Request::SetHostEnabled { enabled: false, .. }
        | Request::LockSettings
        // Only the worker and administrators can send it, and Windows shows its
        // own secure screen. It changes no setting.
        | Request::SendSas { .. } => SettingsOperation::Safety,

        Request::RespondApproval {
            remember: false, ..
        } => SettingsOperation::Approval,
        Request::RespondApproval { remember: true, .. } => SettingsOperation::Mutate,

        Request::RecoverSettingsProtection { .. } => SettingsOperation::Recovery,

        Request::UnlockSettings { .. } => SettingsOperation::Unlock,

        Request::GetSecurityLog
        | Request::GetDiagSummary
        | Request::ListOneTimeCodes
        | Request::GetSettingsProtection => SettingsOperation::SensitiveRead,

        Request::SetUnattendedPin { .. }
        | Request::StartTotpSetup { .. }
        | Request::ConfirmTotpSetup { .. }
        | Request::SetUnattendedAuthMode { .. }
        | Request::DisableTotp
        | Request::IssueOneTimeCode { .. }
        | Request::RevokeOneTimeCode { .. }
        | Request::SetRememberPolicy { enabled: true }
        | Request::SetDefaultInboundPolicy { .. }
        | Request::SetPeerTagPolicy { .. }
        | Request::SetPeerInboundPolicy { .. }
        | Request::SetPeerViewOnly {
            view_only_only: false,
            ..
        }
        | Request::ClearSecurityLog { .. }
        | Request::SetPreLoginAccess { enabled: true, .. }
        | Request::SetSettingsProtection { .. }
        | Request::SetAllowHostCurtain { enabled: true }
        | Request::SetAutoLockOnDisconnect { enabled: false }
        | Request::SetHostDisarmAt {
            disarm_at_unix: None,
        }
        | Request::ConfigureFirewall { .. } => SettingsOperation::Weaken,

        Request::SetHostPrivacyPaused { paused: false, .. } => SettingsOperation::Resume,

        Request::SetHostEnabled { enabled: true, .. }
        | Request::SetRememberPolicy { enabled: false }
        | Request::RevokeRememberedDevice { .. }
        | Request::SetPeerViewOnly {
            view_only_only: true,
            ..
        }
        | Request::SetHostOptions { .. }
        | Request::SetAllowHevc { .. }
        | Request::SetAllowHostCurtain { enabled: false }
        | Request::SetPreLoginAccess { enabled: false, .. }
        | Request::SetAutoLockOnDisconnect { enabled: true }
        | Request::SetHostDisarmAt {
            disarm_at_unix: Some(_),
        }
        | Request::SetAllowGhostPointer { .. } => SettingsOperation::Mutate,
    }
}

/// Exhaustive console-user allowlist delegated to by `caller.rs` so caller
/// authorization and settings classification never drift apart.
pub(crate) const fn console_user_allowed(req: &Request) -> bool {
    match req {
        Request::GetStatus
        | Request::QueryDesktop
        | Request::GetHostSnapshot
        | Request::SetHostEnabled { .. }
        | Request::SetUnattendedPin { .. }
        | Request::SetRememberPolicy { .. }
        | Request::RevokeRememberedDevice { .. }
        | Request::SetPeerInboundPolicy { .. }
        | Request::SetDefaultInboundPolicy { .. }
        | Request::SetPeerTagPolicy { .. }
        | Request::RespondApproval { .. }
        | Request::DisconnectHostSession { .. }
        | Request::SetHostPrivacyPaused { .. }
        | Request::SetHostOptions { .. }
        | Request::SetAllowHevc { .. }
        | Request::SetAllowHostCurtain { .. }
        | Request::SetAutoLockOnDisconnect { .. }
        | Request::SetHostDisarmAt { .. }
        | Request::SetAllowGhostPointer { .. }
        | Request::SetPeerViewOnly { .. }
        | Request::GetSecurityLog
        // Reach the settings gate and the explicit elevation refusal. The
        // system log can only be erased by an authenticated Admin principal.
        | Request::ClearSecurityLog { .. }
        | Request::GetDiagSummary
        | Request::GetTotpStatus
        | Request::StartTotpSetup { .. }
        | Request::ConfirmTotpSetup { .. }
        | Request::SetUnattendedAuthMode { .. }
        | Request::DisableTotp
        | Request::IssueOneTimeCode { .. }
        | Request::ListOneTimeCodes
        | Request::RevokeOneTimeCode { .. }
        | Request::RefreshPreLoginStatus
        | Request::GetSettingsAccess
        | Request::GetSettingsProtection
        | Request::SetSettingsProtection { .. }
        | Request::UnlockSettings { .. }
        | Request::LockSettings => true,

        // Strictly Administrator / SYSTEM only:
        Request::SendSas { .. }
        | Request::ConfigureFirewall { .. }
        | Request::SetPreLoginAccess { .. }
        | Request::RecoverSettingsProtection { .. } => false,
    }
}

/// Exhaustive field-by-field diff for `SetHostOptions` (no `..` allowed).
/// Returns `None` for no-op stale launcher saves so background saves never
/// trigger spurious lock prompts, `Some(Weaken)` if any security-relevant
/// option becomes looser, and `Some(Mutate)` otherwise.
pub fn classify_host_options_diff(
    current: &ServiceHostOptions,
    next: &ServiceHostOptions,
) -> Option<SettingsOperation> {
    let ServiceHostOptions {
        share_clipboard_to_viewer: cur_clip,
        auto_create_vdd_on_headless: cur_auto_vdd,
        allow_remote_vdd_control: cur_remote_vdd,
        cleanup_temp_vdd_on_disconnect: cur_cleanup_vdd,
        allow_uac_control: cur_uac,
        allow_host_curtain: cur_curtain,
        allow_hevc: cur_hevc,
        auto_lock_on_disconnect: cur_autolock,
        host_disarm_at_unix: cur_disarm,
        allow_ghost_pointer: cur_ghost,
    } = current;
    let ServiceHostOptions {
        share_clipboard_to_viewer: nxt_clip,
        auto_create_vdd_on_headless: nxt_auto_vdd,
        allow_remote_vdd_control: nxt_remote_vdd,
        cleanup_temp_vdd_on_disconnect: nxt_cleanup_vdd,
        allow_uac_control: nxt_uac,
        allow_host_curtain: nxt_curtain,
        allow_hevc: nxt_hevc,
        auto_lock_on_disconnect: nxt_autolock,
        host_disarm_at_unix: nxt_disarm,
        allow_ghost_pointer: nxt_ghost,
    } = next;

    let changed = cur_clip != nxt_clip
        || cur_auto_vdd != nxt_auto_vdd
        || cur_remote_vdd != nxt_remote_vdd
        || cur_cleanup_vdd != nxt_cleanup_vdd
        || cur_uac != nxt_uac
        || cur_curtain != nxt_curtain
        || cur_hevc != nxt_hevc
        || cur_autolock != nxt_autolock
        || cur_disarm != nxt_disarm
        || cur_ghost != nxt_ghost;
    if !changed {
        return None;
    }

    let weakens = (!cur_clip && *nxt_clip)
        || (!cur_remote_vdd && *nxt_remote_vdd)
        || (!cur_uac && *nxt_uac)
        || (!cur_curtain && *nxt_curtain)
        || (*cur_autolock && !nxt_autolock)
        || (cur_disarm.is_some() && nxt_disarm.is_none());

    if weakens {
        Some(SettingsOperation::Weaken)
    } else {
        Some(SettingsOperation::Mutate)
    }
}

/// Active host session info collected authoritatively from the worker.
#[derive(Clone)]
pub(crate) struct ActiveSessionInfo {
    pub session: ServiceHostSession,
    pub network: Option<String>,
    pub dns_suffix: Option<String>,
}

impl ActiveSessionInfo {
    /// True while a remote session is live OR within its reconnect grace window
    /// (during which the viewer holds a `SessionResume` ticket and may return
    /// without re-authenticating).
    pub(crate) fn is_connected(&self) -> bool {
        matches!(self.session.state.as_str(), "connected" | "reconnecting")
    }

    /// Whether this pause lasts. It does while the viewer is away and may come back.
    pub(crate) fn is_in(&self, pause: u64) -> bool {
        self.session.privacy_paused && self.session.pause == Some(pause)
    }

    fn moment(&self) -> Moment {
        Moment {
            session_id: self.session.session_id.clone(),
            state: self.session.state.clone(),
            pause: self.session.pause,
            paused: self.session.privacy_paused,
        }
    }

    /// Whether this peer would loosen the host-wide default without being trusted. Only
    /// trust makes a peer independent of it. What cannot be read counts as strict and
    /// untrusted.
    fn loosens_default_policy(&self, store: &HostStore, policy: DefaultInboundPolicy) -> bool {
        let current = store
            .default_inbound_policy()
            .unwrap_or(DefaultInboundPolicy::AllowlistOnly);
        let trusted = self.network.as_deref().is_some_and(|network| {
            store
                .peer_inbound_policy(network, &self.session.peer_id)
                .is_ok_and(|rule| rule == PeerInboundPolicy::Trusted)
        });
        policy.strictness() < current.strictness() && !trusted
    }

    pub(crate) fn is_trusted_eligible(&self, store: &HostStore) -> bool {
        let Some(network) = self.network.as_deref() else {
            return false;
        };
        let Ok(peer_policy) = store.peer_inbound_policy(network, &self.session.peer_id) else {
            return false;
        };
        is_trusted_for_settings(
            peer_policy,
            self.session.origin_auth_mode,
            self.session.view_only,
        )
    }
}

/// When each factor was verified; re-entering one factor never renews another.
#[derive(Clone, Copy, Default)]
struct FactorTimes {
    pin: Option<Instant>,
    totp: Option<Instant>,
}

impl FactorTimes {
    fn fresh(self, now: Instant, ttl: Duration) -> RequiredFactors {
        let ok = |at: Option<Instant>| at.is_some_and(|at| now.duration_since(at) <= ttl);
        RequiredFactors {
            pin: ok(self.pin),
            totp: ok(self.totp),
        }
    }

    fn verify(&mut self, factors: RequiredFactors, now: Instant) {
        if factors.pin {
            self.pin = Some(now);
        }
        if factors.totp {
            self.totp = Some(now);
        }
    }
}

/// Credential and policy generations a lease was issued against.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Generations {
    pin: u64,
    secret: u64,
    policy: u64,
}

#[derive(Clone)]
struct LocalLease {
    console_session: u32,
    scope: SettingsScope,
    verified: FactorTimes,
    gens: Generations,
    last_used: Instant,
}

impl LocalLease {
    /// Factors this lease still proves, or `NONE` once it has expired.
    fn factors(&self, console_session: u32, gens: Generations, now: Instant) -> RequiredFactors {
        if self.console_session == console_session
            && self.gens == gens
            && now.duration_since(self.last_used) <= LOCAL_LEASE_IDLE_TTL
        {
            self.verified.fresh(now, LOCAL_LEASE_MAX_TTL)
        } else {
            RequiredFactors::NONE
        }
    }

    /// The UAC helper on the same console acts for the user who unlocked there.
    fn covers(&self, caller: SettingsScope) -> bool {
        self.scope == caller
            || (caller == SettingsScope::Admin && matches!(self.scope, SettingsScope::Console(_)))
    }
}

#[derive(Clone)]
struct RemoteLease {
    session_id: String,
    peer_id: String,
    network: String,
    factors: RequiredFactors,
    gens: Generations,
}

impl RemoteLease {
    fn matches(&self, active: &ActiveSessionInfo, gens: Generations) -> bool {
        self.session_id == active.session.session_id
            && self.peer_id == active.session.peer_id
            && active.network.as_deref() == Some(self.network.as_str())
            && self.gens == gens
    }
}

#[derive(Clone)]
struct ConsoleProof {
    console_session: u32,
    verified: FactorTimes,
    pin_gen: u64,
    secret_gen: u64,
}

/// Store state the gate is evaluated against.
struct StoreState {
    policy: SettingsProtectionPolicy,
    /// Otherwise `policy` is only the default.
    policy_read: bool,
    configured: RequiredFactors,
    secret_gen: u64,
    support: SettingsProtectionSupport,
    corrupted: bool,
    /// A PIN or OTP exists but belongs to another Windows account.
    foreign_owner: bool,
}

struct GateInput {
    policy: SettingsProtectionPolicy,
    policy_read: bool,
    gens: Generations,
    ctx: SettingsGateContext,
    lease_active: bool,
    foreign_owner: bool,
}

impl GateInput {
    /// Recovery cannot help when the missing factor is just another account's.
    fn blocked_by_owner(&self) -> bool {
        self.foreign_owner && !self.ctx.store_corrupted
    }

    fn recovery_denial(&self) -> AccessDenial {
        AccessDenial {
            message: if self.blocked_by_owner() {
                "host configuration belongs to another account"
            } else {
                "settings recovery required"
            },
            rate_limited: false,
        }
    }
}

/// Denial used whenever the state needed for a decision cannot be read.
pub(crate) const UNAVAILABLE_DENIAL: AccessDenial = AccessDenial {
    message: "settings protection unavailable",
    rate_limited: false,
};

/// Denial used when leases or live session state changed during an in-flight unlock.
const STATE_CHANGED_DENIAL: AccessDenial = AccessDenial {
    message: crate::host_manager::STATE_CHANGED_MSG,
    rate_limited: false,
};

#[derive(Debug, Clone)]
pub(crate) struct AccessDenial {
    pub message: &'static str,
    pub rate_limited: bool,
}

/// What a read of the PIN has shown.
pub(crate) struct PinRead {
    /// Whose PIN it is, if there is one. `None`: it cannot be read.
    pub(crate) pin: Option<Option<SettingsScope>>,
    /// The file was read, but it is no PIN.
    pub(crate) damaged: bool,
    /// So it was each time lately, and the recovery is offered.
    lasting: bool,
}

/// Only for a host status response. Do not retain the credential, or count this
/// read toward recovery unless the settings snapshot actually uses it.
pub(crate) struct SnapshotPin {
    began: u64,
    pub(crate) scope: Option<SettingsScope>,
    state: SnapshotPinState,
}

enum SnapshotPinState {
    Known { configured: bool },
    Damaged,
    Unreadable,
}

impl SnapshotPin {
    pub(crate) fn configured(&self, pin_gate: Option<SettingsGateState>) -> Option<bool> {
        let recovery = pin_gate == Some(SettingsGateState::RecoveryRequired);
        match self.state {
            SnapshotPinState::Known { configured } => Some(configured),
            // Only a gate that counted this PIN read can confirm lasting damage.
            SnapshotPinState::Damaged if recovery => Some(false),
            SnapshotPinState::Damaged | SnapshotPinState::Unreadable => None,
        }
    }
}

pub(crate) struct SettingsAccessManager {
    pin_gen: AtomicU64,
    /// Monotonic invalidation generations incremented under the corresponding
    /// lease mutex(es) whenever leases are cleared or explicitly locked, so an
    /// in-flight `unlock()` performing slow PBKDF2 cannot resurrect revoked or
    /// locked leases (or `ConsoleProof`). Separate local/remote generations keep
    /// routine `build_context` housekeeping from aborting an unrelated unlock,
    /// while `lock()` and `invalidate_all_leases()` advance both.
    local_invalidation_gen: AtomicU64,
    remote_invalidation_gen: AtomicU64,
    #[cfg(test)]
    unlock_begun: AtomicU64,
    local_lease: Mutex<Option<LocalLease>>,
    remote_lease: Mutex<Option<RemoteLease>>,
    console_proof: Mutex<Option<ConsoleProof>>,
    local_limiter: Mutex<AuthRateLimiter>,
    remote_limiter: Mutex<AuthRateLimiter>,
    /// One unlock is checked at a time, or parallel guesses would all pass the
    /// limiter before the first failure is recorded.
    unlock_serial: Mutex<()>,
    pin_damage: Mutex<PinDamage>,
}

/// Both change in one step, or a page could offer the recovery without a note of it.
#[derive(Default)]
struct PinDamage {
    /// How often in a row the PIN was read and found damaged.
    reads: u32,
    /// When the recovery was last offered for that reason.
    offered: Option<Instant>,
}

/// Damage that is not found again this often may have been something else.
const DAMAGED_READS: u32 = 3;
/// So long the owner may take to agree to a recovery.
const RECOVERY_OFFER: Duration = Duration::from_secs(10 * 60);

impl Default for SettingsAccessManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsAccessManager {
    pub(crate) fn new() -> Self {
        Self {
            pin_gen: AtomicU64::new(1),
            local_invalidation_gen: AtomicU64::new(0),
            remote_invalidation_gen: AtomicU64::new(0),
            #[cfg(test)]
            unlock_begun: AtomicU64::new(0),
            local_lease: Mutex::new(None),
            remote_lease: Mutex::new(None),
            console_proof: Mutex::new(None),
            local_limiter: Mutex::new(AuthRateLimiter::new(5, 600, 900)),
            remote_limiter: Mutex::new(AuthRateLimiter::new(5, 600, 900)),
            unlock_serial: Mutex::new(()),
            pin_damage: Mutex::default(),
        }
    }

    pub(crate) fn bump_pin_generation(&self) {
        self.pin_gen.fetch_add(1, Ordering::AcqRel);
        self.invalidate_all_leases();
    }

    pub(crate) fn invalidate_local_leases(&self) {
        let mut ll = self.local_lease.lock().unwrap_or_else(|e| e.into_inner());
        let mut cp = self.console_proof.lock().unwrap_or_else(|e| e.into_inner());
        self.local_invalidation_gen.fetch_add(1, Ordering::AcqRel);
        *ll = None;
        *cp = None;
    }

    pub(crate) fn invalidate_remote_leases(&self) {
        let mut rl = self.remote_lease.lock().unwrap_or_else(|e| e.into_inner());
        self.remote_invalidation_gen.fetch_add(1, Ordering::AcqRel);
        *rl = None;
    }

    pub(crate) fn invalidate_all_leases(&self) {
        self.invalidate_local_leases();
        self.invalidate_remote_leases();
    }

    pub(crate) fn capture_unlock_baseline(&self) -> UnlockBaseline {
        UnlockBaseline {
            local_invalidation_gen: self.local_invalidation_gen.load(Ordering::Acquire),
            remote_invalidation_gen: self.remote_invalidation_gen.load(Ordering::Acquire),
            console_session: query_active_console_session_id(),
        }
    }

    pub(crate) fn current_invalidation_gen(&self, remote: bool) -> u64 {
        if remote {
            self.remote_invalidation_gen.load(Ordering::Acquire)
        } else {
            self.local_invalidation_gen.load(Ordering::Acquire)
        }
    }

    fn current_pin_gen(&self) -> u64 {
        self.pin_gen.load(Ordering::Acquire)
    }

    /// Reads the PIN, see `HostStore::read_pin`. `Damaged` only if it was so each time lately.
    /// A key that Windows has lost looks the same, so nothing but the offer of a recovery
    /// follows from this.
    pub(crate) fn read_pin(&self, store: &HostStore) -> PinRead {
        let began = self.current_pin_gen();
        let mut was_read = false;
        let pin = store.read_pin(&mut was_read);
        let damaged = pin.is_err() && was_read;
        let lasting = self.note_pin_read(began, damaged);
        PinRead {
            pin: pin.map(|pin| pin.map(|(scope, _)| scope)).ok(),
            damaged,
            lasting,
        }
    }

    /// Whether the recovery is offered because of this read, which began at that generation of
    /// the PIN.
    fn note_pin_read(&self, began: u64, damaged: bool) -> bool {
        let mut noted = self.pin_damage();
        // Another PIN was set meanwhile.
        if began != self.current_pin_gen() {
            return false;
        }
        noted.reads = if damaged {
            noted.reads.saturating_add(1)
        } else {
            0
        };
        let offered = noted.reads >= DAMAGED_READS;
        if offered {
            noted.offered = Some(Instant::now());
        }
        offered
    }

    /// Whether a recovery that begins now may be the answer to that offer. The PIN can have
    /// been good in between.
    pub(crate) fn damage_offered_recovery(&self) -> bool {
        self.pin_damage()
            .offered
            .is_some_and(|at| at.elapsed() < RECOVERY_OFFER)
    }

    /// The next recovery is one for a PIN like any other again.
    pub(crate) fn forget_recovery_offer(&self) {
        self.pin_damage().offered = None;
    }

    /// There is another PIN now, or none. What was seen of the one before says nothing any more,
    /// not even if a read of it ends only now.
    pub(crate) fn pin_replaced(&self) {
        let mut noted = self.pin_damage();
        self.pin_gen.fetch_add(1, Ordering::AcqRel);
        *noted = PinDamage::default();
        drop(noted);
        self.invalidate_all_leases();
    }

    fn pin_damage(&self) -> std::sync::MutexGuard<'_, PinDamage> {
        self.pin_damage.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    pub(crate) fn age_recovery_offer(&self) {
        let mut noted = self.pin_damage();
        noted.offered = noted.offered.and_then(|at| at.checked_sub(RECOVERY_OFFER));
    }

    pub(crate) fn read_snapshot_pin(&self, store: &HostStore) -> Result<SnapshotPin, ServiceError> {
        let began = self.current_pin_gen();
        let mut was_read = false;
        let (scope, state) = match store.read_pin(&mut was_read) {
            Ok(pin) => {
                let scope = pin.map(|(scope, _)| scope);
                let configured = scope.is_some_and(active_scope);
                (scope, SnapshotPinState::Known { configured })
            }
            Err(err) if err.is_not_now() => return Err(err),
            Err(_) if was_read => (None, SnapshotPinState::Damaged),
            Err(_) => (None, SnapshotPinState::Unreadable),
        };
        Ok(SnapshotPin {
            began,
            scope,
            state,
        })
    }

    fn read_state(&self, store: &HostStore) -> StoreState {
        self.read_state_with_enforcement(store, store.settings_enforcement(), None)
    }

    fn read_state_with_enforcement(
        &self,
        store: &HostStore,
        enforcement: Result<SettingsEnforcement, ServiceError>,
        snapshot_pin: Option<&SnapshotPin>,
    ) -> StoreState {
        let failed = |policy: Option<SettingsProtectionPolicy>, transient: bool| {
            // A locked or busy file is not damage: refuse for now, but never
            // send the user to a recovery that would reset a healthy store.
            StoreState {
                policy: policy.unwrap_or_default(),
                policy_read: policy.is_some(),
                configured: RequiredFactors::NONE,
                secret_gen: 0,
                support: if transient {
                    SettingsProtectionSupport::Unavailable
                } else {
                    SettingsProtectionSupport::Supported
                },
                corrupted: !transient,
                foreign_owner: false,
            }
        };
        let current = match enforcement {
            Ok(v) => v,
            Err(e) => {
                let transient = matches!(e, ServiceError::Win32(_) | ServiceError::NotNow(_));
                return failed(None, transient);
            }
        };
        let (scope, has_pin) = if let Some(pin) = snapshot_pin {
            let damaged = matches!(pin.state, SnapshotPinState::Damaged);
            let lasting = self.note_pin_read(pin.began, damaged);
            let SnapshotPinState::Known { configured } = pin.state else {
                return failed(Some(current.policy), !lasting);
            };
            (pin.scope, configured)
        } else {
            let read = self.read_pin(store);
            let Some(scope) = read.pin else {
                return failed(Some(current.policy), !read.lasting);
            };
            (scope, scope.is_some_and(active_scope))
        };
        let foreign_pin = scope.is_some() && !has_pin;
        StoreState {
            policy: current.policy,
            policy_read: true,
            configured: RequiredFactors {
                pin: has_pin,
                totp: current.has_totp,
            },
            secret_gen: current.secret_gen,
            support: SettingsProtectionSupport::Supported,
            corrupted: false,
            foreign_owner: foreign_pin || current.foreign_totp,
        }
    }

    fn build_context(
        &self,
        store: &HostStore,
        caller_scope: SettingsScope,
        active: Option<&ActiveSessionInfo>,
        touch_local_lease: bool,
    ) -> GateInput {
        let state = self.read_state(store);
        self.build_context_from_state(store, caller_scope, active, touch_local_lease, state)
    }

    fn build_context_from_state(
        &self,
        store: &HostStore,
        caller_scope: SettingsScope,
        active: Option<&ActiveSessionInfo>,
        touch_local_lease: bool,
        state: StoreState,
    ) -> GateInput {
        let policy = state.policy;
        let gens = Generations {
            pin: self.current_pin_gen(),
            secret: state.secret_gen,
            policy: policy.revision,
        };
        let console_session = query_active_console_session_id();
        let now = Instant::now();

        let active_connected = active.filter(|a| a.is_connected());

        // Invariant S8: an active remote session invalidates any idle local lease,
        // and the console proof that came with it.
        if active_connected.is_some_and(|a| !a.session.privacy_paused) {
            self.invalidate_local_leases();
        }

        let (session_mode, lease_factors, lease_active) = match active_connected {
            Some(a) if !a.session.privacy_paused => {
                let trusted = a.is_trusted_eligible(store);
                let mut rl = self.remote_lease.lock().unwrap_or_else(|e| e.into_inner());
                // Same trust rule as the gate's own unlock branch.
                let may_unlock = trusted || policy.remote == RemoteSettingsAccess::AllowAll;
                let valid = may_unlock && rl.as_ref().is_some_and(|l| l.matches(a, gens));
                if !valid {
                    *rl = None;
                }
                let factors = rl.as_ref().map_or(RequiredFactors::NONE, |l| l.factors);
                let active_flag = rl.is_some() || a.session.otp_verified;
                (
                    SettingsSessionMode::Remote {
                        trusted_eligible: trusted,
                        session_otp_verified: a.session.otp_verified,
                    },
                    factors,
                    active_flag,
                )
            }
            Some(a) => {
                // Paused remote session: local lease applies.
                let trusted = a.is_trusted_eligible(store);
                let (factors, active_flag) = self.check_local_lease(
                    console_session,
                    caller_scope,
                    gens,
                    now,
                    touch_local_lease,
                );
                (
                    SettingsSessionMode::Paused {
                        trusted_eligible: trusted,
                    },
                    factors,
                    active_flag,
                )
            }
            None => {
                // No live remote session: drop stale remote lease, check local lease.
                self.invalidate_remote_leases();
                let (factors, active_flag) = self.check_local_lease(
                    console_session,
                    caller_scope,
                    gens,
                    now,
                    touch_local_lease,
                );
                (SettingsSessionMode::Local, factors, active_flag)
            }
        };

        GateInput {
            policy,
            policy_read: state.policy_read,
            gens,
            ctx: SettingsGateContext {
                support: state.support,
                store_corrupted: state.corrupted,
                session: session_mode,
                configured_factors: state.configured,
                lease_factors,
            },
            lease_active,
            foreign_owner: state.foreign_owner,
        }
    }

    fn check_local_lease(
        &self,
        console_session: u32,
        caller_scope: SettingsScope,
        gens: Generations,
        now: Instant,
        touch: bool,
    ) -> (RequiredFactors, bool) {
        let mut guard = self.local_lease.lock().unwrap_or_else(|e| e.into_inner());
        let Some(lease) = guard.as_mut() else {
            return (RequiredFactors::NONE, false);
        };
        let factors = lease.factors(console_session, gens, now);
        if factors.is_empty() {
            *guard = None;
            return (RequiredFactors::NONE, false);
        }
        // Another caller's lease is not usable here, but it stays valid for them.
        if !lease.covers(caller_scope) {
            return (RequiredFactors::NONE, false);
        }
        if touch {
            lease.last_used = now;
        }
        (factors, true)
    }

    /// True if the active console session has a fresh (<5m) verified PIN/OTP proof
    /// covering `required` factors (used by elevated UAC `LocalSettingsAuth` enabling).
    pub(crate) fn has_recent_console_proof(
        &self,
        store: &HostStore,
        required: RequiredFactors,
    ) -> bool {
        if required.is_empty() {
            return true;
        }
        let Ok(secret_gen) = store.settings_enforcement().map(|s| s.secret_gen) else {
            return false;
        };
        let pin_gen = self.current_pin_gen();
        let console_session = query_active_console_session_id();
        let now = Instant::now();
        let mut guard = self.console_proof.lock().unwrap_or_else(|e| e.into_inner());
        let ok = guard.as_ref().is_some_and(|p| {
            p.console_session == console_session
                && p.pin_gen == pin_gen
                && p.secret_gen == secret_gen
                && p.verified.fresh(now, RECENT_PROOF_TTL).contains(required)
        });
        if !ok
            && guard
                .as_ref()
                .is_some_and(|p| p.verified.fresh(now, RECENT_PROOF_TTL).is_empty())
        {
            *guard = None;
        }
        ok
    }

    pub(crate) fn access_snapshot(
        &self,
        store: &HostStore,
        caller_scope: SettingsScope,
        active: Option<&ActiveSessionInfo>,
    ) -> SettingsAccessSnapshot {
        self.access_snapshot_with_enforcement(
            store,
            caller_scope,
            active,
            store.settings_enforcement(),
            None,
        )
    }

    pub(crate) fn access_snapshot_with_enforcement(
        &self,
        store: &HostStore,
        caller_scope: SettingsScope,
        active: Option<&ActiveSessionInfo>,
        enforcement: Result<SettingsEnforcement, ServiceError>,
        snapshot_pin: Option<&SnapshotPin>,
    ) -> SettingsAccessSnapshot {
        let state = self.read_state_with_enforcement(store, enforcement, snapshot_pin);
        let input = self.build_context_from_state(store, caller_scope, active, false, state);
        let gate = |op| {
            let state = evaluate_settings_gate(&input.policy, &input.ctx, op);
            if matches!(state, SettingsGateState::RecoveryRequired) && input.blocked_by_owner() {
                SettingsGateState::Unavailable
            } else {
                state
            }
        };
        SettingsAccessSnapshot {
            support: input.ctx.support,
            gate: gate(SettingsOperation::SensitiveRead),
            mutate_gate: Some(gate(SettingsOperation::Mutate)),
            weaken_gate: Some(gate(SettingsOperation::Weaken)),
            policy: input.policy,
            local_auth_supported: store.is_system_store(),
            lease_active: input.lease_active,
            host_unix: Some(now_unix()),
        }
    }

    /// Snapshot for when the active remote session could not be determined.
    pub(crate) fn unavailable_snapshot(store: &HostStore) -> SettingsAccessSnapshot {
        Self::unavailable_snapshot_with_enforcement(store, store.settings_enforcement())
    }

    pub(crate) fn unavailable_snapshot_with_enforcement(
        store: &HostStore,
        enforcement: Result<SettingsEnforcement, ServiceError>,
    ) -> SettingsAccessSnapshot {
        SettingsAccessSnapshot {
            support: SettingsProtectionSupport::Unavailable,
            gate: SettingsGateState::Unavailable,
            mutate_gate: Some(SettingsGateState::Unavailable),
            weaken_gate: Some(SettingsGateState::Unavailable),
            policy: enforcement
                .map(|current| current.policy)
                .unwrap_or_default(),
            local_auth_supported: store.is_system_store(),
            lease_active: false,
            host_unix: Some(now_unix()),
        }
    }

    /// Requests the gate allows in every state. Status polling is one of them, so
    /// they must neither renew the local lease nor drop the remote one.
    pub(crate) fn always_allowed(req: &Request) -> bool {
        matches!(
            classify_request(req),
            SettingsOperation::Public
                | SettingsOperation::Safety
                | SettingsOperation::Resume
                | SettingsOperation::Approval
                | SettingsOperation::Recovery
        )
    }

    /// Central gate check called for every incoming IPC request.
    /// Returns a private [`SettingsGrant`] on approval.
    pub(crate) fn authorize(
        &self,
        store: &HostStore,
        caller_scope: SettingsScope,
        active: Option<&ActiveSessionInfo>,
        req: &Request,
        current_options: Option<&ServiceHostOptions>,
    ) -> Result<SettingsGrant, AccessDenial> {
        let baseline = self.capture_unlock_baseline();
        let granted = || {
            let moment = active.map(ActiveSessionInfo::moment);
            Ok(SettingsGrant { moment, baseline })
        };
        if Self::always_allowed(req) {
            return granted();
        }
        let mut op = classify_request(req);

        // Refine `SetHostOptions` via exhaustive diff so no-op background saves pass.
        if let (Request::SetHostOptions { options, was, .. }, Some(cur)) = (req, current_options) {
            let next = apply_change(cur, was.as_ref(), options);
            match classify_host_options_diff(cur, &next) {
                None => return granted(),
                Some(refined) => op = refined,
            }
        }
        // Turning hosting on can bring options with it. They count the same.
        if let (
            Request::SetHostEnabled {
                enabled: true,
                initial_options: Some(options),
                ..
            },
            Some(cur),
        ) = (req, current_options)
        {
            if classify_host_options_diff(cur, options) == Some(SettingsOperation::Weaken) {
                op = SettingsOperation::Weaken;
            }
        }

        // Trust, a PIN and a settings lease do not exempt a viewer from the tag
        // filter. A replacement tag or network can admit new peers too. Keep the
        // restriction during a reconnect, when the viewer may return at any time.
        if let Request::SetPeerTagPolicy { policy } = req {
            if !policy.is_valid() {
                return Err(UNAVAILABLE_DENIAL);
            }
            if let Some(a) = active.filter(|a| !a.session.privacy_paused) {
                let current = store.peer_tag_policy().map_err(|_| UNAVAILABLE_DENIAL)?;
                if policy.loosens(&current)
                    || (policy.is_restricted()
                        && (a.network.as_deref() != Some(policy.network.as_str())
                            || a.dns_suffix.as_deref().is_none_or(|suffix| {
                                !policy.dns_suffix.eq_ignore_ascii_case(suffix)
                            })))
                {
                    return Err(AccessDenial {
                        message: "settings locked: remote session cannot escalate own trust",
                        rate_limited: false,
                    });
                }
            }
        }

        // Invariant I11: an active (unpaused) remote session can NEVER escalate its own peer policy.
        if let Some(a) = active.filter(|a| a.is_connected() && !a.session.privacy_paused) {
            match req {
                Request::SetPeerInboundPolicy {
                    network,
                    peer_id,
                    policy,
                    ..
                } if *peer_id == a.session.peer_id => {
                    // Trust in this session's tailnet says nothing about the
                    // same ID elsewhere. Default may also clear stale rules.
                    if *policy != PeerInboundPolicy::Blocked
                        && (network.is_empty()
                            || a.network.as_deref() != Some(network.as_str())
                            || store.loosens_peer_policy(network, peer_id, *policy))
                    {
                        return Err(AccessDenial {
                            message: "settings locked: remote session cannot escalate own trust",
                            rate_limited: false,
                        });
                    }
                }
                Request::SetPeerViewOnly {
                    peer_id,
                    view_only_only: false,
                    ..
                } if *peer_id == a.session.peer_id => {
                    return Err(AccessDenial {
                        message: "settings locked: remote session cannot escalate own trust",
                        rate_limited: false,
                    });
                }
                // The default applies to every peer without a rule of its own.
                Request::SetDefaultInboundPolicy { policy }
                    if a.loosens_default_policy(store, *policy) =>
                {
                    return Err(AccessDenial {
                        message: "settings locked: remote session cannot escalate own trust",
                        rate_limited: false,
                    });
                }
                Request::GetStatus
                | Request::QueryDesktop
                | Request::SendSas { .. }
                | Request::ConfigureFirewall { .. }
                | Request::GetHostSnapshot
                | Request::SetHostEnabled { .. }
                | Request::SetUnattendedPin { .. }
                | Request::RespondApproval { .. }
                | Request::SetRememberPolicy { .. }
                | Request::RevokeRememberedDevice { .. }
                | Request::SetPeerInboundPolicy { .. }
                | Request::SetDefaultInboundPolicy { .. }
                | Request::SetPeerTagPolicy { .. }
                | Request::DisconnectHostSession { .. }
                | Request::SetHostPrivacyPaused { .. }
                | Request::SetHostOptions { .. }
                | Request::SetAllowHevc { .. }
                | Request::SetAllowHostCurtain { .. }
                | Request::SetPreLoginAccess { .. }
                | Request::RefreshPreLoginStatus
                | Request::SetAutoLockOnDisconnect { .. }
                | Request::SetHostDisarmAt { .. }
                | Request::SetAllowGhostPointer { .. }
                | Request::SetPeerViewOnly { .. }
                | Request::GetSecurityLog
                | Request::ClearSecurityLog { .. }
                | Request::GetDiagSummary
                | Request::GetTotpStatus
                | Request::StartTotpSetup { .. }
                | Request::ConfirmTotpSetup { .. }
                | Request::SetUnattendedAuthMode { .. }
                | Request::DisableTotp
                | Request::IssueOneTimeCode { .. }
                | Request::ListOneTimeCodes
                | Request::RevokeOneTimeCode { .. }
                | Request::GetSettingsAccess
                | Request::GetSettingsProtection
                | Request::SetSettingsProtection { .. }
                | Request::UnlockSettings { .. }
                | Request::LockSettings
                | Request::RecoverSettingsProtection { .. } => {}
            }
        }

        let input = self.build_context(store, caller_scope, active, true);
        let policy = input.policy;

        // Refine `SetSettingsProtection`: no-op passes; weakening stays `Weaken`, strengthening is `Mutate`.
        if let Request::SetSettingsProtection { remote, local, .. } = req {
            // The default in place of a policy that could not be read is like nothing.
            if input.policy_read && *remote == policy.remote && *local == policy.local {
                return granted();
            }
            if !policy.remote.is_weakening(*remote) && !policy.local.is_weakening(*local) {
                op = SettingsOperation::Mutate;
            }
        }

        match evaluate_settings_gate(&policy, &input.ctx, op) {
            SettingsGateState::Allowed => granted(),
            SettingsGateState::AuthenticationRequired { pin, totp, .. } => {
                let message = match (pin, totp) {
                    (true, true) => "settings auth required: pin+otp",
                    (true, false) => "settings auth required: pin",
                    (false, true) => "settings auth required: otp",
                    (false, false) => "settings locked",
                };
                Err(AccessDenial {
                    message,
                    rate_limited: false,
                })
            }
            SettingsGateState::BlockedByRemote { .. } => Err(AccessDenial {
                message: "settings blocked during remote session",
                rate_limited: false,
            }),
            SettingsGateState::RecoveryRequired => Err(input.recovery_denial()),
            SettingsGateState::Unsupported | SettingsGateState::Unavailable => {
                Err(UNAVAILABLE_DENIAL)
            }
        }
    }

    /// Verify PIN and/or OTP and mint a bounded memory lease.
    /// Enforces PIN-before-TOTP (never wastes an OTP slot on a bad PIN),
    /// shares the single `totp_otc` anti-replay ledger, and isolates remote vs
    /// local rate-limit buckets (Invariant I10 & I12).
    #[cfg(test)]
    pub(crate) fn unlock(
        &self,
        store: &HostStore,
        caller_scope: SettingsScope,
        active: Option<&ActiveSessionInfo>,
        pin: Option<&str>,
        otp: Option<&str>,
    ) -> Result<SettingsAccessSnapshot, AccessDenial> {
        self.unlock_with(store, caller_scope, active, pin, otp, None, || Ok(true))
    }

    /// Like [`Self::unlock`], accepting a pre-wait [`UnlockBaseline`] captured
    /// before IPC/mutex waits and a caller-supplied pre-commit live-state check
    /// (`still_valid`) invoked after credential verification and before writing
    /// any lease or `ConsoleProof`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn unlock_with(
        &self,
        store: &HostStore,
        caller_scope: SettingsScope,
        active: Option<&ActiveSessionInfo>,
        pin: Option<&str>,
        otp: Option<&str>,
        baseline: Option<UnlockBaseline>,
        still_valid: impl FnOnce() -> Result<bool, AccessDenial>,
    ) -> Result<SettingsAccessSnapshot, AccessDenial> {
        let baseline = baseline.unwrap_or_else(|| self.capture_unlock_baseline());
        let active_remote = active.filter(|a| a.is_connected() && !a.session.privacy_paused);
        let is_remote = active_remote.is_some();
        // Compare against the pre-wait invalidation generation + console session
        // so concurrent `lock_settings()`, `invalidate_*_leases()`, or console
        // switches at any point after request entry cannot be undone.
        let invalidation_gen = if is_remote {
            baseline.remote_invalidation_gen
        } else {
            baseline.local_invalidation_gen
        };
        let console_session = baseline.console_session;
        let still_current = || {
            self.current_invalidation_gen(is_remote) == invalidation_gen
                && (is_remote || query_active_console_session_id() == console_session)
        };
        if !still_current() {
            return Err(STATE_CHANGED_DENIAL);
        }

        let input = self.build_context(store, caller_scope, active, false);
        let (policy, ctx, initial_gens) = (input.policy, input.ctx, input.gens);
        let store_failure = |err: ServiceError| {
            if matches!(err, ServiceError::Win32(_) | ServiceError::NotNow(_)) {
                UNAVAILABLE_DENIAL
            } else {
                input.recovery_denial()
            }
        };

        // Step 1: Reject disallowed unlock attempts BEFORE touching any rate limiter (I12).
        match evaluate_settings_gate(&policy, &ctx, SettingsOperation::Unlock) {
            SettingsGateState::Allowed => {}
            SettingsGateState::BlockedByRemote { .. } => {
                return Err(AccessDenial {
                    message: "settings blocked during remote session",
                    rate_limited: false,
                });
            }
            SettingsGateState::RecoveryRequired => return Err(input.recovery_denial()),
            SettingsGateState::AuthenticationRequired { .. }
            | SettingsGateState::Unsupported
            | SettingsGateState::Unavailable => {
                return Err(AccessDenial {
                    message: "settings protection unavailable",
                    rate_limited: false,
                });
            }
        }

        // Determine what factors to verify right now:
        // - If currently gated, verify the missing factors (or full configured factors if
        //   the caller explicitly supplied both, e.g. proving before enabling LocalSettingsAuth!).
        let need_pin = pin.is_some();
        let need_otp = otp.is_some();
        let gate_for_weaken = evaluate_settings_gate(&policy, &ctx, SettingsOperation::Weaken);
        let (req_pin, req_totp) = match gate_for_weaken {
            SettingsGateState::AuthenticationRequired {
                pin: p, totp: t, ..
            } => (p || need_pin, t || need_otp),
            SettingsGateState::Allowed => (need_pin, need_otp),
            SettingsGateState::BlockedByRemote { .. } => {
                return Err(AccessDenial {
                    message: "settings blocked during remote session",
                    rate_limited: false,
                });
            }
            SettingsGateState::RecoveryRequired => return Err(input.recovery_denial()),
            SettingsGateState::Unsupported | SettingsGateState::Unavailable => {
                return Err(AccessDenial {
                    message: "settings protection unavailable",
                    rate_limited: false,
                });
            }
        };

        if !req_pin && !req_totp {
            return Ok(self.access_snapshot(store, caller_scope, active));
        }

        #[cfg(test)]
        self.unlock_begun.fetch_add(1, Ordering::AcqRel);
        let _serial = self.unlock_serial.lock().unwrap_or_else(|e| e.into_inner());
        // Already invalidated while waiting for `unlock_serial`: abort before
        // touching the rate limiter or consuming an OTP replay slot.
        if !still_current() {
            return Err(STATE_CHANGED_DENIAL);
        }
        let now = now_unix();
        let bucket_key = match active_remote {
            Some(a) => a.session.peer_id.clone(),
            None => local_bucket_key(console_session, caller_scope),
        };

        // Step 2: Check isolated rate limiter bucket.
        {
            let limiter_mutex = if active_remote.is_some() {
                &self.remote_limiter
            } else {
                &self.local_limiter
            };
            let mut lim = limiter_mutex.lock().unwrap_or_else(|e| e.into_inner());
            if lim.check_allowed(&bucket_key, now).is_err() {
                return Err(AccessDenial {
                    message: "settings unlock rate limited",
                    rate_limited: true,
                });
            }
        }

        let record_failure = || {
            let limiter_mutex = if active_remote.is_some() {
                &self.remote_limiter
            } else {
                &self.local_limiter
            };
            let mut lim = limiter_mutex.lock().unwrap_or_else(|e| e.into_inner());
            lim.record_failure(&bucket_key, now);
        };

        // Step 3: Verify PIN FIRST (never spend an OTP step on a wrong PIN!).
        if req_pin {
            let Some(raw_pin) = pin
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 64)
            else {
                record_failure();
                return Err(AccessDenial {
                    message: "invalid settings credentials",
                    rate_limited: false,
                });
            };
            match store.verify_pin_for_settings(raw_pin) {
                Ok(true) => {}
                Ok(false) => {
                    record_failure();
                    return Err(AccessDenial {
                        message: "invalid settings credentials",
                        rate_limited: false,
                    });
                }
                // It could be read right before this.
                Err(_) => return Err(UNAVAILABLE_DENIAL),
            }
        }

        // Step 4: Verify TOTP via shared anti-replay ledger.
        // When both PIN and TOTP are required, return the same unified error as a
        // wrong PIN so callers cannot distinguish PIN success from OTP failure.
        if req_totp {
            let invalid_otp_message = if req_pin {
                "invalid settings credentials"
            } else {
                "invalid settings otp"
            };
            let Some(raw_otp) = otp.and_then(normalize_otp_digits) else {
                record_failure();
                return Err(AccessDenial {
                    message: invalid_otp_message,
                    rate_limited: false,
                });
            };
            match store.try_verify_totp(&raw_otp, now) {
                Ok(true) => {}
                Ok(false) => {
                    record_failure();
                    return Err(AccessDenial {
                        message: invalid_otp_message,
                        rate_limited: false,
                    });
                }
                Err(e) => return Err(store_failure(e)),
            }
        }

        // Re-verify invalidation generation, console session, credential/policy
        // generations, and live session state before clearing failures or minting.
        if !still_current() || !still_valid()? {
            return Err(STATE_CHANGED_DENIAL);
        }
        let current = store.settings_enforcement().map_err(store_failure)?;
        let gens = Generations {
            pin: self.current_pin_gen(),
            secret: current.secret_gen,
            policy: current.policy.revision,
        };
        if gens != initial_gens {
            return Err(STATE_CHANGED_DENIAL);
        }

        // Step 5: Clear rate-limit failure counter and mint lease + console proof.
        {
            let limiter_mutex = if active_remote.is_some() {
                &self.remote_limiter
            } else {
                &self.local_limiter
            };
            limiter_mutex
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record_success(&bucket_key);
        }

        let verified = RequiredFactors {
            pin: req_pin,
            totp: req_totp,
        };
        let instant = Instant::now();

        if let Some(a) = active_remote {
            let network = a.network.clone().unwrap_or_default();
            let mut rl = self.remote_lease.lock().unwrap_or_else(|e| e.into_inner());
            if !still_current() {
                return Err(STATE_CHANGED_DENIAL);
            }
            let prev = rl
                .as_ref()
                .filter(|l| l.matches(a, gens))
                .map_or(RequiredFactors::NONE, |l| l.factors);
            *rl = Some(RemoteLease {
                session_id: a.session.session_id.clone(),
                peer_id: a.session.peer_id.clone(),
                network,
                factors: prev.union(verified),
                gens,
            });
        } else {
            let mut ll = self.local_lease.lock().unwrap_or_else(|e| e.into_inner());
            let mut cp = self.console_proof.lock().unwrap_or_else(|e| e.into_inner());
            if !still_current() {
                return Err(STATE_CHANGED_DENIAL);
            }
            // Only a lease that is still valid contributes, with its own times.
            let mut times = ll
                .as_ref()
                .filter(|l| {
                    l.covers(caller_scope) && !l.factors(console_session, gens, instant).is_empty()
                })
                .map_or_else(FactorTimes::default, |l| l.verified);
            times.verify(verified, instant);
            *ll = Some(LocalLease {
                console_session,
                scope: caller_scope,
                verified: times,
                gens,
                last_used: instant,
            });
            let mut proof = cp
                .as_ref()
                .filter(|p| {
                    p.console_session == console_session
                        && p.pin_gen == gens.pin
                        && p.secret_gen == gens.secret
                })
                .map_or_else(FactorTimes::default, |p| p.verified);
            proof.verify(verified, instant);
            *cp = Some(ConsoleProof {
                console_session,
                verified: proof,
                pin_gen: gens.pin,
                secret_gen: gens.secret,
            });
        }

        Ok(self.access_snapshot(store, caller_scope, active))
    }

    pub(crate) fn lock(
        &self,
        store: &HostStore,
        caller_scope: SettingsScope,
        active: Option<&ActiveSessionInfo>,
    ) -> SettingsAccessSnapshot {
        // Invalidate both local and remote leases and advance both generations
        // unconditionally so any in-flight `unlock()` cannot resurrect a lease.
        self.invalidate_all_leases();
        self.access_snapshot(store, caller_scope, active)
    }

    pub(crate) fn require_admin_recovery_conditions(
        store: &HostStore,
        active: Option<&ActiveSessionInfo>,
        pending_count: usize,
    ) -> Result<(), ServiceError> {
        let scope = store.write_scope()?;
        if store.is_system_store() && scope != SettingsScope::Admin {
            return Err(ServiceError::AccessDenied(
                "administrator required for host configuration".into(),
            ));
        }
        // Invariant I8: 0 active remote sessions (even paused!) and 0 pending approvals.
        if active.is_some() || pending_count > 0 {
            return Err(ServiceError::AccessDenied(
                "settings recovery requires zero active remote sessions".into(),
            ));
        }
        Ok(())
    }
}

fn local_bucket_key(console_session: u32, scope: SettingsScope) -> String {
    match scope {
        SettingsScope::LocalUser => format!("{console_session}:local"),
        SettingsScope::Admin => format!("{console_session}:admin"),
        SettingsScope::Unbound => format!("{console_session}:unbound"),
        SettingsScope::Console(hash) => {
            let mut key = format!("{console_session}:c:");
            for b in &hash[..8] {
                use std::fmt::Write;
                let _ = write!(&mut key, "{b:02x}");
            }
            key
        }
    }
}

fn normalize_otp_digits(raw: &str) -> Option<String> {
    let mut digits = String::with_capacity(6);
    for b in raw.bytes().filter(|b| !matches!(b, b' ' | b'-')) {
        if !b.is_ascii_digit() || digits.len() == 6 {
            return None;
        }
        digits.push(char::from(b));
    }
    (digits.len() == 6).then_some(digits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{requests, HostManager};
    use tailnet_desk_protocol::{
        AuthMode, DesktopKind, LocalSettingsAuth, RemoteSettingsAccess,
        ServiceIpcResponse as Response,
    };
    use tailnet_desk_tailnet::PinCredential;

    fn temp_store(tag: &str) -> (std::path::PathBuf, HostStore) {
        let dir = std::env::temp_dir().join(format!(
            "tnd-settings-access-{tag}-{:016x}",
            rand::random::<u64>()
        ));
        let store = HostStore::for_dir(dir.clone(), false);
        (dir, store)
    }

    fn remote_session(
        peer_id: &str,
        auth_mode: AuthMode,
        otp_verified: bool,
        view_only: bool,
        privacy_paused: bool,
    ) -> ActiveSessionInfo {
        ActiveSessionInfo {
            session: ServiceHostSession {
                session_id: "sess-1".into(),
                peer_id: peer_id.into(),
                peer_name: "Peer".into(),
                peer_ip: "100.64.0.9".into(),
                state: "connected".into(),
                view_only,
                active_desktop: DesktopKind::Default,
                uac_control_active: false,
                privacy_paused,
                pause: None,
                host_curtain_active: false,
                origin_auth_mode: Some(auth_mode),
                otp_verified,
            },
            network: Some("tailnet-1".into()),
            dns_suffix: Some("office.ts.net".into()),
        }
    }

    #[test]
    fn untrusted_otc_and_view_only_are_blocked_while_trusted_passes() {
        let (dir, store) = temp_store("trust");
        let access = SettingsAccessManager::new();
        let _ = store
            .change_peer_inbound_policy(
                "tailnet-1",
                "trusted-peer",
                "Laptop",
                "100.64.0.9",
                PeerInboundPolicy::Trusted,
            )
            .unwrap();
        store
            .save_settings_protection(
                0,
                RemoteSettingsAccess::TrustedOnly,
                LocalSettingsAuth::Off,
                false,
            )
            .unwrap();

        let mutate_req = Request::GetSecurityLog;
        let safety_req = Request::DisconnectHostSession { session_id: None };
        let pause_req = Request::SetHostPrivacyPaused {
            paused: true,
            session_id: None,
            pause: None,
        };
        let disable_req = Request::SetHostEnabled {
            enabled: false,
            initial_options: None,
            state: None,
        };

        // Untrusted, OTC, and view-only sessions are all blocked on sensitive reads/mutations
        // while emergency safety actions remain allowed.
        for bad in [
            remote_session("other-peer", AuthMode::UnattendedPin, false, false, false),
            remote_session("trusted-peer", AuthMode::OneTimeCode, false, false, false),
            remote_session("trusted-peer", AuthMode::UnattendedPin, false, true, false),
        ] {
            assert!(access
                .authorize(
                    &store,
                    SettingsScope::LocalUser,
                    Some(&bad),
                    &mutate_req,
                    None
                )
                .is_err());
            for safe in [&safety_req, &pause_req, &disable_req] {
                assert!(access
                    .authorize(&store, SettingsScope::LocalUser, Some(&bad), safe, None)
                    .is_ok());
            }
        }

        // Explicitly trusted normal control session passes.
        let good = remote_session("trusted-peer", AuthMode::UnattendedPin, false, false, false);
        assert!(access
            .authorize(
                &store,
                SettingsScope::LocalUser,
                Some(&good),
                &mutate_req,
                None
            )
            .is_ok());

        // Self-escalation of active remote peer is unconditionally blocked even under AllowAll.
        store
            .save_settings_protection(
                1,
                RemoteSettingsAccess::AllowAll,
                LocalSettingsAuth::Off,
                false,
            )
            .unwrap();
        let other = remote_session("other-peer", AuthMode::UnattendedPin, false, false, false);
        let escalate = Request::SetPeerInboundPolicy {
            network: "tailnet-1".into(),
            peer_id: "other-peer".into(),
            peer_name: "Other".into(),
            peer_ip: "100.64.0.9".into(),
            policy: PeerInboundPolicy::Trusted,
        };
        assert!(access
            .authorize(
                &store,
                SettingsScope::LocalUser,
                Some(&other),
                &escalate,
                None
            )
            .is_err());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ctrl_alt_del_is_not_a_settings_change() {
        let (dir, store) = temp_store("sas");
        store
            .save_settings_protection(
                0,
                RemoteSettingsAccess::PausedOrLocalOnly,
                LocalSettingsAuth::Off,
                false,
            )
            .unwrap();
        let access = SettingsAccessManager::new();
        let active = remote_session("other-peer", AuthMode::UnattendedPin, false, false, false);
        let allowed = |req: &Request| {
            access
                .authorize(&store, SettingsScope::LocalUser, Some(&active), req, None)
                .is_ok()
        };
        assert!(allowed(&Request::SendSas { session_id: None }));
        assert!(!allowed(&Request::SetAllowHevc { enabled: true }));
        // It is still reserved for the worker and administrators.
        assert!(!console_user_allowed(&Request::SendSas {
            session_id: None
        }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_cannot_be_widened_by_a_trusted_viewer_or_during_reconnect() {
        use tailnet_desk_protocol::PeerTagPolicy;

        let (dir, store) = temp_store("tags-remote");
        let access = SettingsAccessManager::new();
        let mut viewer = remote_session("peer", AuthMode::UnattendedPin, true, false, false);
        store
            .set_peer_inbound_policy(
                "tailnet-1",
                "peer",
                "PC",
                "100.64.0.9",
                PeerInboundPolicy::Trusted,
            )
            .unwrap();
        let policy = |tags: &[&str]| PeerTagPolicy {
            network: "tailnet-1".into(),
            dns_suffix: "office.ts.net".into(),
            tags: tags.iter().map(|tag| (*tag).into()).collect(),
            ..Default::default()
        };
        store
            .change_peer_tag_policy(&policy(&["tag:ops", "tag:help"]))
            .unwrap();
        let allowed = |active: &ActiveSessionInfo, policy| {
            let req = Request::SetPeerTagPolicy { policy };
            access
                .authorize(&store, SettingsScope::LocalUser, Some(active), &req, None)
                .is_ok()
        };
        // A narrower rule still needs proof that the viewer belongs to the
        // target account, not just a matching tailnet display name.
        for suffix in [None, Some(""), Some("other.ts.net")] {
            viewer.dns_suffix = suffix.map(str::to_owned);
            for state in ["connected", "reconnecting"] {
                viewer.session.state = state.into();
                assert!(!allowed(&viewer, policy(&["tag:ops"])));
            }
        }
        viewer.session.state = "connected".into();
        viewer.dns_suffix = Some("OFFICE.TS.NET".into());
        assert!(allowed(&viewer, policy(&["tag:ops"])));
        assert!(!allowed(
            &viewer,
            policy(&["tag:ops", "tag:help", "tag:new"])
        ));
        assert!(!allowed(&viewer, policy(&["tag:new"])));
        let mut other = policy(&["tag:ops"]);
        other.dns_suffix = "other.ts.net".into();
        assert!(!allowed(&viewer, other));
        assert!(!allowed(&viewer, PeerTagPolicy::default()));

        let registered = PeerTagPolicy {
            blocked_tags: vec!["tag:guest".into()],
            inactive_tags: vec!["tag:help".into()],
            ..policy(&["tag:ops", "tag:help"])
        };
        store.change_peer_tag_policy(&registered).unwrap();
        let mut tighter = registered.clone();
        tighter.blocked_tags.push("tag:extern".into());
        assert!(allowed(&viewer, tighter));
        let mut extra_allow = registered.clone();
        extra_allow.inactive_tags.clear();
        let mut last_allow = registered.clone();
        last_allow.inactive_tags.push("tag:ops".into());
        let mut drop_block = registered.clone();
        drop_block.inactive_tags.push("tag:guest".into());
        let mut paused = registered.clone();
        paused.disabled = true;
        for change in [extra_allow, last_allow.clone(), drop_block, paused] {
            assert!(!allowed(&viewer, change.clone()));
            viewer.session.state = "reconnecting".into();
            assert!(!allowed(&viewer, change));
            viewer.session.state = "connected".into();
        }
        store.change_peer_tag_policy(&last_allow).unwrap();
        assert!(allowed(&viewer, registered.clone()));
        last_allow.inactive_tags.push("tag:guest".into());
        assert!(!allowed(&viewer, last_allow));
        viewer.network = None;
        assert!(!allowed(&viewer, registered));
        viewer.session.state = "reconnecting".into();
        assert!(!allowed(&viewer, PeerTagPolicy::default()));
        viewer.session.state = "connected".into();
        viewer.session.privacy_paused = true;
        assert!(allowed(&viewer, PeerTagPolicy::default()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_connected_peer_cannot_loosen_the_default_unless_it_is_trusted() {
        use DefaultInboundPolicy::{AllowAll, AllowlistOnly, AlwaysApprove};
        let (dir, store) = temp_store("default-policy");
        let access = SettingsAccessManager::new();
        let set = |policy, view_only, paused| {
            let mode = AuthMode::HostApprovalPopup;
            let active = remote_session("peer-1", mode, view_only, false, paused);
            let req = Request::SetDefaultInboundPolicy { policy };
            access
                .authorize(&store, SettingsScope::LocalUser, Some(&active), &req, None)
                .is_ok()
        };
        let own_rule = |rule| {
            let _ = store
                .change_peer_inbound_policy("tailnet-1", "peer-1", "Laptop", "100.64.0.9", rule)
                .unwrap();
        };
        for policy in [AllowAll, AlwaysApprove, AllowlistOnly] {
            assert!(set(policy, false, false), "nothing limits it yet");
        }
        store.change_default_inbound_policy(AllowlistOnly).unwrap();
        for rule in [
            PeerInboundPolicy::Default,
            PeerInboundPolicy::AlwaysApprove,
            PeerInboundPolicy::Blocked,
        ] {
            own_rule(rule);
            for policy in [AllowAll, AlwaysApprove] {
                assert!(!set(policy, false, false), "{rule:?} {policy:?}");
                assert!(!set(policy, true, false), "viewing: {rule:?} {policy:?}");
                assert!(set(policy, false, true), "paused: the local user acts");
            }
            assert!(set(AllowlistOnly, false, false), "no change");
        }
        own_rule(PeerInboundPolicy::Trusted);
        assert!(set(AllowAll, false, false) && set(AlwaysApprove, false, false));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_connected_peer_cannot_clear_its_rules_of_other_tailnets() {
        let (dir, store) = temp_store("other-tailnet");
        let access = SettingsAccessManager::new();
        let mode = AuthMode::HostApprovalPopup;
        let active = remote_session("peer-1", mode, false, false, false);
        let req = Request::SetPeerInboundPolicy {
            network: "tailnet-1".into(),
            peer_id: "peer-1".into(),
            peer_name: "Laptop".into(),
            peer_ip: "100.64.0.9".into(),
            policy: PeerInboundPolicy::Default,
        };
        let clear = || {
            access
                .authorize(&store, SettingsScope::LocalUser, Some(&active), &req, None)
                .is_ok()
        };
        assert!(clear(), "there is nothing to clear");
        let _ = store
            .change_peer_inbound_policy(
                "tailnet-2",
                "peer-1",
                "Laptop",
                "100.64.0.9",
                PeerInboundPolicy::Blocked,
            )
            .unwrap();
        assert!(!clear());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_trusted_peer_cannot_use_its_session_to_change_trust_in_another_tailnet() {
        let (dir, store) = temp_store("trusted-cross-tailnet");
        let access = SettingsAccessManager::new();
        let active = remote_session("peer-1", AuthMode::UnattendedPin, false, false, false);
        for (network, policy) in [
            ("tailnet-1", PeerInboundPolicy::Trusted),
            ("tailnet-2", PeerInboundPolicy::Blocked),
        ] {
            store
                .set_peer_inbound_policy(network, "peer-1", "Laptop", "100.64.0.9", policy)
                .unwrap();
        }
        let allowed = |network: &str, policy| {
            let req = Request::SetPeerInboundPolicy {
                network: network.into(),
                peer_id: "peer-1".into(),
                peer_name: "Laptop".into(),
                peer_ip: "100.64.0.9".into(),
                policy,
            };
            access
                .authorize(&store, SettingsScope::LocalUser, Some(&active), &req, None)
                .is_ok()
        };
        for network in ["tailnet-2", "unknown", ""] {
            assert!(!allowed(network, PeerInboundPolicy::Default));
            assert!(!allowed(network, PeerInboundPolicy::Trusted));
            assert!(!allowed(network, PeerInboundPolicy::AlwaysApprove));
        }
        assert!(allowed("tailnet-1", PeerInboundPolicy::Default));
        assert!(allowed("tailnet-2", PeerInboundPolicy::Blocked));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn options_that_come_with_hosting_are_judged_like_any_other_change() {
        let (dir, store) = temp_store("initial-options");
        let _console = crate::store::simulated::Service::start(None);
        SettingsScope::Admin.with_request(|| {
            store
                .save_settings_protection(
                    0,
                    RemoteSettingsAccess::TrustedOnly,
                    LocalSettingsAuth::Off,
                    false,
                )
                .unwrap();
            store
                .save_pin(&PinCredential::from_pin("849271").unwrap())
                .unwrap();
        });
        let access = SettingsAccessManager::new();
        // Paused: harmless changes are allowed, weakening ones need the PIN first.
        let paused = remote_session("other-peer", AuthMode::UnattendedPin, false, false, true);
        let current = ServiceHostOptions {
            allow_uac_control: false,
            ..ServiceHostOptions::default()
        };
        let enable = |options: Option<ServiceHostOptions>| {
            let req = Request::SetHostEnabled {
                enabled: true,
                initial_options: options,
                state: None,
            };
            let scope = SettingsScope::Admin;
            access
                .authorize(&store, scope, Some(&paused), &req, Some(&current))
                .is_ok()
        };
        assert!(enable(None));
        assert!(enable(Some(current.clone())));
        assert!(!enable(Some(ServiceHostOptions {
            allow_uac_control: true,
            ..current.clone()
        })));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn locking_while_paused_also_drops_the_remote_unlock() {
        let (dir, store) = temp_store("lock-paused");
        let access = SettingsAccessManager::new();
        store
            .save_pin(&PinCredential::from_pin("849271").unwrap())
            .unwrap();
        let live = remote_session("other-peer", AuthMode::UnattendedPin, false, false, false);
        let paused = remote_session("other-peer", AuthMode::UnattendedPin, false, false, true);
        let scope = SettingsScope::LocalUser;
        let unlock = || {
            access
                .unlock(&store, scope, Some(&live), Some("849271"), None)
                .unwrap()
        };
        assert!(unlock().lease_active);
        access.lock(&store, scope, Some(&paused));
        assert!(
            !access
                .access_snapshot(&store, scope, Some(&live))
                .lease_active
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn trusted_with_otp_honors_login_otp_and_requires_one_unlock_for_non_otp_login() {
        let (dir, store) = temp_store("otp");
        let access = SettingsAccessManager::new();
        let _ = store
            .change_peer_inbound_policy(
                "tailnet-1",
                "trusted-peer",
                "Laptop",
                "100.64.0.9",
                PeerInboundPolicy::Trusted,
            )
            .unwrap();
        // Enroll known RFC 6238 secret so we can generate a valid live code.
        let secret = HostStore::generate_setup_secret().unwrap();
        let now = now_unix();
        // Compute current TOTP step via verify_totp_candidate probe? Use replace + known helper:
        store.import_secret(&secret).unwrap();
        store
            .save_settings_protection(
                0,
                RemoteSettingsAccess::TrustedWithOtp,
                LocalSettingsAuth::Off,
                false,
            )
            .unwrap();

        let mutate_req = Request::GetSecurityLog;
        // Session that already verified OTP at login passes immediately without 2nd OTP.
        let logged_with_otp =
            remote_session("trusted-peer", AuthMode::TotpOnly, true, false, false);
        assert!(access
            .authorize(
                &store,
                SettingsScope::LocalUser,
                Some(&logged_with_otp),
                &mutate_req,
                None
            )
            .is_ok());

        // Session logged in via PIN/Remembered/Approval without OTP must authenticate once.
        let logged_no_otp = remote_session(
            "trusted-peer",
            AuthMode::RememberedDevice,
            false,
            false,
            false,
        );
        let err = access
            .authorize(
                &store,
                SettingsScope::LocalUser,
                Some(&logged_no_otp),
                &mutate_req,
                None,
            )
            .unwrap_err();
        assert_eq!(err.message, "settings auth required: otp");

        // Disabling TOTP atomically fails-closed TrustedWithOtp -> PausedOrLocalOnly.
        store.clear_secret().unwrap();
        let after = store.settings_enforcement().unwrap().policy;
        assert_eq!(after.remote, RemoteSettingsAccess::PausedOrLocalOnly);
        assert!(now > 0);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn host_options_diff_allows_noop_and_classifies_weakening() {
        let base = ServiceHostOptions::default();
        assert_eq!(classify_host_options_diff(&base, &base), None);

        let mut hevc_only = base.clone();
        hevc_only.allow_hevc = true;
        assert_eq!(
            classify_host_options_diff(&base, &hevc_only),
            Some(SettingsOperation::Mutate)
        );

        let mut uac_on = base.clone();
        uac_on.allow_uac_control = true;
        assert_eq!(
            classify_host_options_diff(&base, &uac_on),
            Some(SettingsOperation::Weaken)
        );
    }

    #[test]
    fn revision_conflict_and_offline_recovery_reset_cleanly() {
        let (dir, store) = temp_store("recover");
        let manager = HostManager::new(store.clone());
        let pin = PinCredential::from_pin("849271").unwrap();
        store.save_pin(&pin).unwrap();

        let dispatch = |req| requests::dispatch_with_manager(&req, Some(&manager)).unwrap();
        // Set RemoteSettingsAccess to PausedOrLocalOnly at revision 0 -> succeeds with revision 1.
        assert!(matches!(
            dispatch(Request::SetSettingsProtection {
                expected_revision: 0,
                remote: RemoteSettingsAccess::PausedOrLocalOnly,
                local: LocalSettingsAuth::Off,
            }),
            Response::SettingsProtectionResponse { policy, .. }
                if policy.revision == 1 && policy.remote == RemoteSettingsAccess::PausedOrLocalOnly
        ));
        // Stale revision 0 is rejected.
        assert!(matches!(
            requests::dispatch_with_manager(
                &Request::SetSettingsProtection {
                    expected_revision: 0,
                    remote: RemoteSettingsAccess::AllowAll,
                    local: LocalSettingsAuth::Off,
                },
                Some(&manager)
            ),
            Err(ServiceError::AccessDenied(reason))
                if reason == "settings protection revision conflict"
        ));
        // Recovery resets policy to AllowAll + Off and clears PIN when requested.
        assert!(matches!(
            dispatch(Request::RecoverSettingsProtection {
                clear_credentials: true,
            }),
            Response::SettingsProtectionResponse { policy, .. }
                if policy.remote == RemoteSettingsAccess::AllowAll
                    && policy.local == LocalSettingsAuth::Off
        ));
        assert!(!store.has_pin());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn settings_windows_retry_local_change_without_losing_remote_change() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let (dir, first) = temp_store("policy-retry");
        let second = HostStore::for_dir(dir.clone(), false);
        let console = SettingsScope::Console([1; 32]);
        let _service = crate::store::simulated::Service::start(Some(console));
        SettingsScope::Admin.with_request(|| {
            first
                .save_pin(&PinCredential::from_pin("849271").unwrap())
                .unwrap();
            let read = |store: &HostStore| store.settings_enforcement().unwrap().policy;
            let (a, b) = (read(&first), read(&second));
            assert_eq!(a, b);
            let remote = RemoteSettingsAccess::PausedOrLocalOnly;
            let local = LocalSettingsAuth::PinOnly;
            let save_local = |shown: SettingsProtectionPolicy| {
                let has_pin = second.has_pin_checked().unwrap();
                second.save_settings_protection(shown.revision, shown.remote, local, has_pin)
            };
            let (saved, changed) = first
                .save_settings_protection(a.revision, remote, a.local, first.has_pin())
                .unwrap();
            assert!(changed);
            assert_eq!(saved.revision, a.revision + 1);
            assert_eq!((saved.remote, saved.local), (remote, a.local));

            let held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ.0)
                .open(dir.join("totp-otc.bin"))
                .unwrap();
            assert!(matches!(
                save_local(b),
                Err(ServiceError::AccessDenied(reason))
                    if reason == "settings protection revision conflict"
            ));
            let refreshed = read(&second);
            assert_eq!(refreshed, saved);
            assert!(matches!(
                save_local(refreshed),
                Err(ServiceError::Win32(reason)) if reason == crate::STORED_FILE_IN_USE
            ));
            drop(held);

            let fresh = read(&second);
            assert_eq!(fresh, saved);
            let (retried, changed) = save_local(fresh).unwrap();
            assert!(changed);
            assert_eq!(retried.revision, saved.revision + 1);
            assert_eq!((retried.remote, retried.local), (remote, local));
            assert_eq!(read(&HostStore::for_dir(dir.clone(), false)), retried);
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    const GENS: Generations = Generations {
        pin: 1,
        secret: 0,
        policy: 0,
    };
    const PIN_ONLY: RequiredFactors = RequiredFactors {
        pin: true,
        totp: false,
    };
    const BOTH: RequiredFactors = RequiredFactors {
        pin: true,
        totp: true,
    };

    fn lease(scope: SettingsScope, now: Instant) -> LocalLease {
        LocalLease {
            console_session: 1,
            scope,
            verified: FactorTimes {
                pin: Some(now),
                totp: Some(now),
            },
            gens: GENS,
            last_used: now,
        }
    }

    #[test]
    fn each_factor_expires_on_its_own_clock() {
        let start = Instant::now();
        let mut local = lease(SettingsScope::LocalUser, start);
        assert!(local.factors(1, GENS, start) == BOTH);

        // The PIN is entered again later; the OTP keeps its original time.
        let later = start + LOCAL_LEASE_MAX_TTL + Duration::from_secs(1);
        local.verified.verify(PIN_ONLY, later);
        local.last_used = later;
        assert!(local.factors(1, GENS, later) == PIN_ONLY);

        // Any generation change ends the lease at once.
        for gens in [
            Generations { pin: 2, ..GENS },
            Generations { secret: 1, ..GENS },
            Generations { policy: 1, ..GENS },
        ] {
            assert!(local.factors(1, gens, later).is_empty());
        }
    }

    #[test]
    fn a_new_pin_does_not_renew_an_old_otp_proof() {
        let (dir, store) = temp_store("proof");
        let access = SettingsAccessManager::new();
        store
            .save_pin(&PinCredential::from_pin("849271").unwrap())
            .unwrap();
        let old = Instant::now()
            .checked_sub(RECENT_PROOF_TTL + Duration::from_secs(1))
            .expect("the PC has been up for longer than the proof lifetime");
        *access.console_proof.lock().unwrap() = Some(ConsoleProof {
            console_session: query_active_console_session_id(),
            verified: FactorTimes {
                pin: None,
                totp: Some(old),
            },
            pin_gen: access.current_pin_gen(),
            secret_gen: store.settings_enforcement().unwrap().secret_gen,
        });

        assert!(access
            .unlock(&store, SettingsScope::LocalUser, None, Some("849271"), None)
            .is_ok());
        assert!(access.has_recent_console_proof(&store, PIN_ONLY));
        assert!(!access.has_recent_console_proof(&store, BOTH));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_elevated_helper_uses_the_console_lease_and_strangers_leave_it_alone() {
        let access = SettingsAccessManager::new();
        let now = Instant::now();
        let owner = SettingsScope::Console([5; 32]);
        let check = |scope| access.check_local_lease(1, scope, GENS, now, false);

        *access.local_lease.lock().unwrap() = Some(lease(owner, now));
        assert!(check(SettingsScope::Admin) == (BOTH, true));
        assert!(check(SettingsScope::Console([6; 32])) == (RequiredFactors::NONE, false));
        // Neither request used up the owner's unlock.
        assert!(check(owner) == (BOTH, true));

        // It does not work the other way round.
        *access.local_lease.lock().unwrap() = Some(lease(SettingsScope::Admin, now));
        assert!(check(owner) == (RequiredFactors::NONE, false));
    }

    #[test]
    fn status_polling_neither_renews_nor_drops_an_unlock() {
        let (dir, store) = temp_store("polling");
        let access = SettingsAccessManager::new();
        store
            .save_pin(&PinCredential::from_pin("849271").unwrap())
            .unwrap();
        let scope = SettingsScope::LocalUser;
        let polls = [
            Request::GetStatus,
            Request::GetHostSnapshot,
            Request::GetSettingsAccess,
            Request::RespondApproval {
                request_id: "req-1".into(),
                allow: false,
                remember: false,
            },
        ];
        // Polls never look up the session, so they arrive without one.
        let poll = || {
            for req in &polls {
                assert!(access.authorize(&store, scope, None, req, None).is_ok());
            }
        };

        // Local: only a request that uses the unlock keeps it alive.
        assert!(access
            .unlock(&store, scope, None, Some("849271"), None)
            .is_ok());
        let last_used = || {
            access
                .local_lease
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .last_used
        };
        let unlocked_at = last_used();
        std::thread::sleep(Duration::from_millis(20));
        poll();
        assert!(last_used() == unlocked_at);
        assert!(access
            .authorize(&store, scope, None, &Request::GetSecurityLog, None)
            .is_ok());
        assert!(last_used() > unlocked_at);

        // Remote: the unlock survives until the session itself is gone.
        let active = remote_session("other-peer", AuthMode::UnattendedPin, false, false, false);
        assert!(access
            .unlock(&store, scope, Some(&active), Some("849271"), None)
            .is_ok());
        poll();
        assert!(
            access
                .build_context(&store, scope, Some(&active), false)
                .lease_active
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_remote_connection_also_drops_the_console_proof() {
        let (dir, store) = temp_store("proof-remote");
        let access = SettingsAccessManager::new();
        store
            .save_pin(&PinCredential::from_pin("849271").unwrap())
            .unwrap();
        let scope = SettingsScope::LocalUser;
        assert!(access
            .unlock(&store, scope, None, Some("849271"), None)
            .is_ok());
        assert!(access.has_recent_console_proof(&store, PIN_ONLY));

        let active = remote_session("other-peer", AuthMode::UnattendedPin, false, false, false);
        access.build_context(&store, scope, Some(&active), false);
        assert!(!access.has_recent_console_proof(&store, PIN_ONLY));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_remote_peer_cannot_loosen_a_policy_that_cannot_be_read() {
        let (dir, store) = temp_store("unknown-policy");
        let access = SettingsAccessManager::new();
        let mut active = remote_session("peer-1", AuthMode::UnattendedPin, false, false, false);
        active.network = None;
        let set = |policy| {
            let req = Request::SetPeerInboundPolicy {
                network: "tailnet-1".into(),
                peer_id: "peer-1".into(),
                peer_name: "Peer".into(),
                peer_ip: "100.64.0.9".into(),
                policy,
            };
            access.authorize(&store, SettingsScope::LocalUser, Some(&active), &req, None)
        };
        assert!(set(PeerInboundPolicy::Default).is_err());
        assert!(set(PeerInboundPolicy::AlwaysApprove).is_err());
        assert!(set(PeerInboundPolicy::Blocked).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parallel_unlocks_cannot_exceed_the_attempt_limit() {
        let (dir, store) = temp_store("parallel");
        let access = SettingsAccessManager::new();
        store
            .save_pin(&PinCredential::from_pin("849271").unwrap())
            .unwrap();
        let start = std::sync::Barrier::new(8);
        let checked = std::thread::scope(|threads| {
            let attempts: Vec<_> = (0..8)
                .map(|_| {
                    threads.spawn(|| {
                        start.wait();
                        access
                            .unlock(&store, SettingsScope::LocalUser, None, Some("111111"), None)
                            .err()
                            .is_some_and(|denial| !denial.rate_limited)
                    })
                })
                .collect();
            attempts
                .into_iter()
                .filter_map(|attempt| attempt.join().ok())
                .filter(|checked| *checked)
                .count()
        });
        assert_eq!(checked, 5);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_untrusted_session_keeps_its_unlock_under_allow_all() {
        let (dir, store) = temp_store("allow-all");
        let access = SettingsAccessManager::new();
        store
            .save_pin(&PinCredential::from_pin("849271").unwrap())
            .unwrap();
        let active = remote_session("other-peer", AuthMode::UnattendedPin, false, false, false);
        let scope = SettingsScope::LocalUser;

        assert!(access
            .unlock(&store, scope, Some(&active), Some("849271"), None)
            .is_ok());
        for _ in 0..2 {
            let input = access.build_context(&store, scope, Some(&active), false);
            assert!(input.lease_active && input.ctx.lease_factors.pin);
        }

        // Once the policy asks for trust, the same lease no longer counts.
        store
            .save_settings_protection(
                0,
                RemoteSettingsAccess::TrustedOnly,
                LocalSettingsAuth::Off,
                false,
            )
            .unwrap();
        let input = access.build_context(&store, scope, Some(&active), false);
        assert!(!input.lease_active && input.ctx.lease_factors.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_policy_that_cannot_be_read_is_never_the_same_as_the_new_one() {
        const RPC_S_SERVER_UNAVAILABLE: u32 = 1722;
        let (dir, store) = temp_store("same-policy");
        let access = SettingsAccessManager::new();
        let scope = SettingsScope::Admin;
        let alice = SettingsScope::Console([1; 32]);
        let _console = crate::store::simulated::Service::start(Some(alice));
        let default = SettingsProtectionPolicy::default();
        let request = |local| Request::SetSettingsProtection {
            expected_revision: 1,
            remote: default.remote,
            local,
        };
        scope.with_request(|| {
            let pin = PinCredential::from_pin("849271").unwrap();
            store.save_pin(&pin).unwrap();
            store
                .save_settings_protection(0, default.remote, LocalSettingsAuth::PinOnly, true)
                .unwrap();
        });
        let ask = |local| {
            access
                .authorize(&store, scope, None, &request(local), None)
                .map(drop)
                .map_err(|denial| denial.message)
        };
        let unavailable = Err(UNAVAILABLE_DENIAL.message);
        assert_eq!(ask(LocalSettingsAuth::PinOnly), Ok(()));
        let weaker = ask(default.local);
        assert!(weaker.is_err() && weaker != unavailable);
        // The policy, and then the PIN.
        for (skip, same) in [(0, unavailable), (1, Ok(()))] {
            for (local, expected) in [
                (default.local, unavailable),
                (LocalSettingsAuth::PinOnly, same),
            ] {
                crate::store::refused::decrypting_after(skip, 1, RPC_S_SERVER_UNAVAILABLE);
                assert_eq!(ask(local), expected, "{skip} {local:?}");
                assert!(crate::store::refused::decrypting_again(1), "{skip}");
            }
        }
        // Nor is one that is damaged.
        std::fs::write(dir.join("totp-otc.bin"), b"damaged").unwrap();
        assert!(ask(default.local).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn host_snapshot_uses_one_pin_read_for_configuration_and_access() {
        use crate::store::refused;
        const RPC_S_SERVER_UNAVAILABLE: u32 = 1722;
        const ERROR_INVALID_DATA: u32 = 0x0D;

        let (dir, store) = temp_store("snapshot-pin");
        let manager = HostManager::new(store);
        // The PIN is the only encrypted record in this store.
        manager
            .store()
            .save_pin(&PinCredential::from_pin("849271").unwrap())
            .unwrap();
        let poll = || {
            let Response::HostSnapshot {
                unattended_pin_configured,
                settings_access: Some(access),
                ..
            } = manager.get_host_snapshot()
            else {
                panic!("expected a host snapshot");
            };
            (unattended_pin_configured, access.gate)
        };

        // A second decryption used to fail after the PIN had already been shown as set.
        refused::decrypting_after(1, 1, RPC_S_SERVER_UNAVAILABLE);
        let shown = poll();
        assert!(!refused::decrypting_again(1));
        assert_eq!(shown, (true, SettingsGateState::Allowed));

        refused::decrypting(1, RPC_S_SERVER_UNAVAILABLE);
        let busy = manager.get_host_snapshot();
        assert!(refused::decrypting_again(1));
        assert!(matches!(
            busy,
            Response::Error { message, .. } if message == "failed to read unattended PIN configuration"
        ));

        // One bad read per poll, even though a second read would succeed.
        for _ in 1..DAMAGED_READS {
            refused::decrypting(1, ERROR_INVALID_DATA);
            let answer = manager.get_host_snapshot();
            assert!(refused::decrypting_again(1));
            assert!(matches!(answer, Response::Error { .. }));
        }
        refused::decrypting(1, ERROR_INVALID_DATA);
        let shown = poll();
        assert!(refused::decrypting_again(1));
        assert_eq!(shown, (false, SettingsGateState::RecoveryRequired));
        assert_eq!(poll(), (true, SettingsGateState::Allowed));
        manager.store().clear_pin().unwrap();
        assert_eq!(poll(), (false, SettingsGateState::Allowed));
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn host_snapshot_does_not_mistake_policy_recovery_for_confirmed_pin_damage() {
        use crate::store::refused;
        const ERROR_INVALID_DATA: u32 = 0x0D;
        let (dir, store) = temp_store("snapshot-policy-damaged");
        let manager = HostManager::new(store);
        manager
            .store()
            .save_pin(&PinCredential::from_pin("849271").unwrap())
            .unwrap();
        std::fs::write(dir.join("totp-otc.bin"), b"damaged").unwrap();

        // One failed PIN decryption coincides with a corrupt policy.
        refused::decrypting(1, ERROR_INVALID_DATA);
        let answer = manager.get_host_snapshot();
        assert!(refused::decrypting_again(1));
        assert!(matches!(
            answer,
            Response::Error { message, .. }
                if message == "failed to read unattended PIN configuration"
        ));
        assert!(matches!(
            manager.get_settings_access(),
            Response::SettingsAccessResponse { access }
                if access.gate == SettingsGateState::RecoveryRequired
        ));
        assert!(matches!(
            manager.get_host_snapshot(),
            Response::HostSnapshot {
                unattended_pin_configured: true,
                settings_access: Some(access),
                ..
            } if access.gate == SettingsGateState::RecoveryRequired
        ));
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn host_snapshot_counts_only_confirmed_pin_damage_with_a_readable_policy() {
        use crate::store::refused;
        const RPC_S_SERVER_UNAVAILABLE: u32 = 1722;
        let (dir, store) = temp_store("snapshot-policy-busy");
        let manager = HostManager::new(store);
        manager
            .store()
            .issue_one_time_code(1800, false, now_unix())
            .unwrap();
        // Malformed legacy JSON needs no decryption. Only the policy read will be busy.
        std::fs::write(dir.join("pin.json"), b"{").unwrap();
        for _ in 0..DAMAGED_READS {
            refused::decrypting(1, RPC_S_SERVER_UNAVAILABLE);
            let answer = manager.get_host_snapshot();
            assert!(refused::decrypting_again(1));
            assert!(matches!(answer, Response::Error { .. }));
        }
        let not_yet = || {
            assert!(matches!(
                manager.get_host_snapshot(),
                Response::Error { message, .. }
                    if message == "failed to read unattended PIN configuration"
            ));
        };
        not_yet();
        not_yet();

        // The store refuses linked files before reading them. That interrupts the
        // damage streak without making the PIN look absent.
        let alias = dir.join("alias");
        std::fs::hard_link(dir.join("pin.json"), &alias).unwrap();
        assert!(matches!(
            manager.get_host_snapshot(),
            Response::Error { .. }
        ));
        std::fs::remove_file(alias).unwrap();
        not_yet();
        not_yet();
        assert!(matches!(
            manager.get_host_snapshot(),
            Response::HostSnapshot {
                settings_access: Some(access),
                ..
            } if access.gate == SettingsGateState::RecoveryRequired
        ));
        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn host_snapshot_keeps_the_pin_owner_sample_but_authorization_reads_again() {
        let (dir, store) = temp_store("snapshot-owner");
        let owner = SettingsScope::Console([1; 32]);
        let console = crate::store::simulated::Service::start(Some(owner));
        let access = SettingsAccessManager::new();
        owner.with_request(|| {
            store
                .save_pin(&PinCredential::from_pin("849271").unwrap())
                .unwrap();
        });
        SettingsScope::Admin.with_request(|| {
            store
                .save_settings_protection(
                    0,
                    RemoteSettingsAccess::AllowAll,
                    LocalSettingsAuth::PinOnly,
                    true,
                )
                .unwrap();
        });
        let pin = access.read_snapshot_pin(&store).unwrap();
        console.switch(Some(SettingsScope::Console([2; 32])));
        let shown = access.access_snapshot_with_enforcement(
            &store,
            owner,
            None,
            store.settings_enforcement(),
            Some(&pin),
        );
        assert_eq!(pin.configured(Some(shown.gate)), Some(true));
        assert!(matches!(
            shown.gate,
            SettingsGateState::AuthenticationRequired { pin: true, .. }
        ));
        assert_eq!(
            access.access_snapshot(&store, owner, None).gate,
            SettingsGateState::Unavailable
        );
        let change = Request::SetAllowHevc { enabled: true };
        let denied = access.authorize(&store, owner, None, &change, None);
        assert_eq!(
            denied.err().unwrap().message,
            "host configuration belongs to another account"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_a_pin_that_is_damaged_three_times_in_a_row_offers_the_recovery() {
        use crate::store::refused;
        const RPC_S_SERVER_UNAVAILABLE: u32 = 1722;
        // What Windows says about altered data. The last one can also mean a lost key.
        const DAMAGED: [u32; 5] = [0x0D, 0x57, 0x52D, 0xD000_000D, 0x8009_000B];
        let (dir, store) = temp_store("damaged-pin");
        store
            .save_pin(&PinCredential::from_pin("849271").unwrap())
            .unwrap();
        let scope = SettingsScope::LocalUser;
        let closed = SettingsGateState::Unavailable;
        let offered = SettingsGateState::RecoveryRequired;
        for code in DAMAGED {
            // `None`: this read works.
            let now = |answers: &[Option<u32>]| {
                let access = SettingsAccessManager::new();
                let look = |answer: &Option<u32>| {
                    if let Some(code) = answer {
                        refused::decrypting(1, *code);
                    }
                    let gate = access.access_snapshot(&store, scope, None).gate;
                    assert!(refused::decrypting_again(1) || answer.is_none());
                    gate
                };
                let gates: Vec<_> = answers.iter().map(look).collect();
                gates[gates.len() - 1]
            };
            let (bad, busy) = (Some(code), Some(RPC_S_SERVER_UNAVAILABLE));
            assert_eq!(now(&[bad]), closed, "{code:x}");
            assert_eq!(now(&[bad, bad]), closed, "{code:x}");
            assert_eq!(now(&[bad, bad, bad]), offered, "{code:x}");
            assert_eq!(now(&[bad, bad, bad, bad]), offered, "{code:x}");
            assert_eq!(now(&[bad, bad, busy, bad]), closed, "{code:x}");
            assert_eq!(now(&[bad, bad, busy, bad, bad, bad]), offered, "{code:x}");
            assert_eq!(now(&[bad, bad, bad, busy]), closed, "{code:x}");
            assert_eq!(now(&[busy, busy, busy, busy]), closed);
            assert_eq!(now(&[bad, bad, None]), SettingsGateState::Allowed);
            assert_eq!(now(&[bad, bad, None, bad]), closed, "{code:x}");
        }

        // Data that is really altered, and none at all.
        let file = dir.join("pin.json");
        let good = std::fs::read(&file).unwrap();
        for at in (0..good.len()).step_by(good.len() / 16) {
            let mut bytes = good.clone();
            bytes[at] ^= 0x55;
            std::fs::write(&file, &bytes).unwrap();
            if store.scoped_pin().is_ok() {
                // Windows does not check its own description of the data.
                continue;
            }
            let access = SettingsAccessManager::new();
            let look = || access.access_snapshot(&store, scope, None).gate;
            assert_eq!([look(), look(), look()], [closed, closed, offered], "{at}");
            // It only offers that. Nobody is let in, and nothing can be changed.
            let denied = access.unlock(&store, scope, None, Some("849271"), None);
            assert_eq!(denied.unwrap_err().message, "settings recovery required");
            let change = Request::SetAllowHevc { enabled: true };
            let denied = access.authorize(&store, scope, None, &change, None);
            assert_eq!(denied.err().unwrap().message, "settings recovery required");
            assert!(!store.has_pin() && std::fs::read(&file).unwrap() == bytes);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_recovery_is_never_offered_without_a_note_of_it() {
        let access = SettingsAccessManager::new();
        let began = access.current_pin_gen();
        let note = |damaged| access.note_pin_read(began, damaged);
        assert_eq!([note(true), note(true)], [false; 2]);
        assert!(!access.damage_offered_recovery());
        // The answer belongs to the read that was the third one, and so does the note.
        assert!(note(true) && access.damage_offered_recovery());
        assert!(!note(false) && access.damage_offered_recovery());
        assert_eq!([note(true), note(true)], [false; 2]);

        // Another PIN is set while the one before is still being read.
        access.pin_replaced();
        assert_eq!([note(true), note(true), note(true)], [false; 3]);
        assert!(!access.damage_offered_recovery());
        let began = access.current_pin_gen();
        let note = |damaged| access.note_pin_read(began, damaged);
        assert_eq!([note(true), note(true)], [false; 2]);
        // An old read that worked says nothing about this PIN either.
        assert!(!access.note_pin_read(began - 1, false));
        assert!(note(true) && access.damage_offered_recovery());

        // Whatever happens at the same time.
        for _ in 0..200 {
            let access = SettingsAccessManager::new();
            let began = access.current_pin_gen();
            std::thread::scope(|scope| {
                for at in 0..8 {
                    let access = &access;
                    scope.spawn(move || {
                        let offered = access.note_pin_read(began, at != 5);
                        assert!(!offered || access.damage_offered_recovery());
                    });
                }
            });
        }
    }

    #[test]
    fn a_store_that_cannot_be_read_now_never_asks_for_recovery() {
        const RPC_S_SERVER_UNAVAILABLE: u32 = 1722;
        let (dir, store) = temp_store("not-now");
        let access = SettingsAccessManager::new();
        store
            .save_pin(&PinCredential::from_pin("849271").unwrap())
            .unwrap();
        let active = remote_session("other-peer", AuthMode::UnattendedPin, false, false, false);
        let scope = SettingsScope::LocalUser;
        let mut refused = 0;
        for skip in 0.. {
            crate::store::refused::decrypting_after(skip, 1, RPC_S_SERVER_UNAVAILABLE);
            let answer = access.unlock(&store, scope, Some(&active), Some("849271"), None);
            if !crate::store::refused::decrypting_again(1) {
                assert!(answer.is_ok());
                break;
            }
            // The last read only makes the answer, after the unlock.
            match answer {
                Ok(snapshot) => {
                    assert_eq!(snapshot.support, SettingsProtectionSupport::Unavailable)
                }
                Err(denial) => {
                    assert_eq!(denial.message, UNAVAILABLE_DENIAL.message, "{skip}");
                    refused += 1;
                }
            }
        }
        assert_eq!(refused, 2, "the gate, then the check of the PIN");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn reconnecting_session_cannot_bypass_remote_settings_gate_or_self_escalate() {
        let (dir, store) = temp_store("reconnecting-gate");
        let access = SettingsAccessManager::new();
        store
            .save_pin(&PinCredential::from_pin("849271").unwrap())
            .unwrap();
        let secret = HostStore::generate_setup_secret().unwrap();
        store.import_secret(&secret).unwrap();
        store
            .save_settings_protection(
                0,
                RemoteSettingsAccess::PausedOrLocalOnly,
                LocalSettingsAuth::Off,
                true,
            )
            .unwrap();
        let scope = SettingsScope::LocalUser;

        // Establish a local lease and ConsoleProof first; a reconnecting session
        // must immediately drop both (Invariant S8).
        assert!(access
            .unlock(&store, scope, None, Some("849271"), None)
            .is_ok());
        assert!(access.has_recent_console_proof(&store, PIN_ONLY));

        let mut reconnecting =
            remote_session("other-peer", AuthMode::UnattendedPin, false, false, false);
        reconnecting.session.state = "reconnecting".into();

        // Under PausedOrLocalOnly, every non-safety request is blocked and local
        // lease + ConsoleProof are cleared.
        for blocked_req in [
            Request::GetSecurityLog,
            Request::SetAutoLockOnDisconnect { enabled: false },
            Request::SetHostDisarmAt {
                disarm_at_unix: None,
            },
            Request::SetSettingsProtection {
                expected_revision: 1,
                remote: RemoteSettingsAccess::AllowAll,
                local: LocalSettingsAuth::Off,
            },
        ] {
            let err = access
                .authorize(&store, scope, Some(&reconnecting), &blocked_req, None)
                .unwrap_err();
            assert_eq!(err.message, "settings blocked during remote session");
        }
        assert!(!access.has_recent_console_proof(&store, PIN_ONLY));
        assert!(access.local_lease.lock().unwrap().is_none());

        // Unlock is also rejected as remote (must not mint local lease/proof).
        let unlock_err = access
            .unlock(&store, scope, Some(&reconnecting), Some("849271"), None)
            .unwrap_err();
        assert_eq!(unlock_err.message, "settings blocked during remote session");
        assert!(!access.has_recent_console_proof(&store, PIN_ONLY));

        // Local user retains immediate escape via Disconnect / Pause / Disable.
        for safe in [
            Request::DisconnectHostSession { session_id: None },
            Request::SetHostPrivacyPaused {
                paused: true,
                session_id: None,
                pause: None,
            },
            Request::SetHostEnabled {
                enabled: false,
                initial_options: None,
                state: None,
            },
        ] {
            assert!(access
                .authorize(&store, scope, Some(&reconnecting), &safe, None)
                .is_ok());
        }

        // Under TrustedOnly and TrustedWithOtp, an untrusted reconnecting peer is
        // blocked, while a trusted reconnecting peer without login OTP still needs OTP.
        let _ = store
            .change_peer_inbound_policy(
                "tailnet-1",
                "trusted-peer",
                "Trusted",
                "100.64.0.9",
                PeerInboundPolicy::Trusted,
            )
            .unwrap();
        store
            .save_settings_protection(
                1,
                RemoteSettingsAccess::TrustedWithOtp,
                LocalSettingsAuth::Off,
                true,
            )
            .unwrap();
        assert_eq!(
            access
                .authorize(
                    &store,
                    scope,
                    Some(&reconnecting),
                    &Request::GetSecurityLog,
                    None
                )
                .unwrap_err()
                .message,
            "settings blocked during remote session"
        );
        let mut trusted_reconnecting = remote_session(
            "trusted-peer",
            AuthMode::RememberedDevice,
            false,
            false,
            false,
        );
        trusted_reconnecting.session.state = "reconnecting".into();
        assert_eq!(
            access
                .authorize(
                    &store,
                    scope,
                    Some(&trusted_reconnecting),
                    &Request::GetSecurityLog,
                    None
                )
                .unwrap_err()
                .message,
            "settings auth required: otp"
        );

        // Invariant I11: even under AllowAll, a reconnecting unpaused peer cannot
        // escalate its own trust, lift its view-only cap, or loosen the default.
        store
            .save_settings_protection(
                2,
                RemoteSettingsAccess::AllowAll,
                LocalSettingsAuth::Off,
                true,
            )
            .unwrap();
        store
            .change_default_inbound_policy(DefaultInboundPolicy::AllowlistOnly)
            .unwrap();
        for req in [
            Request::SetPeerInboundPolicy {
                network: "tailnet-1".into(),
                peer_id: "other-peer".into(),
                peer_name: "Peer".into(),
                peer_ip: "100.64.0.9".into(),
                policy: PeerInboundPolicy::Trusted,
            },
            Request::SetPeerViewOnly {
                network: "tailnet-1".into(),
                peer_id: "other-peer".into(),
                peer_name: "Peer".into(),
                peer_ip: "100.64.0.9".into(),
                view_only_only: false,
            },
            Request::SetDefaultInboundPolicy {
                policy: DefaultInboundPolicy::AllowAll,
            },
        ] {
            let err = access
                .authorize(&store, scope, Some(&reconnecting), &req, None)
                .unwrap_err();
            assert_eq!(
                err.message,
                "settings locked: remote session cannot escalate own trust"
            );
        }

        // Pausing the reconnecting session returns control to the local console user.
        reconnecting.session.privacy_paused = true;
        assert!(access
            .authorize(
                &store,
                scope,
                Some(&reconnecting),
                &Request::SetDefaultInboundPolicy {
                    policy: DefaultInboundPolicy::AllowAll,
                },
                None
            )
            .is_ok());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unlock_cannot_resurrect_leases_or_console_proof_after_concurrent_lock_or_invalidation() {
        let (dir, store) = temp_store("unlock-toctou");
        let access = SettingsAccessManager::new();
        store
            .save_pin(&PinCredential::from_pin("849271").unwrap())
            .unwrap();
        let scope = SettingsScope::LocalUser;

        // 1. `lock()` during PBKDF2 / before commit aborts local unlock without
        //    minting `LocalLease` or `ConsoleProof`.
        let err = access
            .unlock_with(&store, scope, None, Some("849271"), None, None, || {
                access.lock(&store, scope, None);
                Ok(true)
            })
            .unwrap_err();
        assert_eq!(err.message, crate::host_manager::STATE_CHANGED_MSG);
        assert!(access.local_lease.lock().unwrap().is_none());
        assert!(!access.has_recent_console_proof(&store, PIN_ONLY));

        // 2. `invalidate_local_leases()` (e.g., new remote session or console switch)
        //    during PBKDF2 also prevents resurrecting `LocalLease` or `ConsoleProof`.
        let err = access
            .unlock_with(&store, scope, None, Some("849271"), None, None, || {
                access.invalidate_local_leases();
                Ok(true)
            })
            .unwrap_err();
        assert_eq!(err.message, crate::host_manager::STATE_CHANGED_MSG);
        assert!(access.local_lease.lock().unwrap().is_none());
        assert!(!access.has_recent_console_proof(&store, PIN_ONLY));

        // 3. `lock()` while waiting on `unlock_serial` aborts before PBKDF2/OTP.
        let before = access.unlock_begun.load(Ordering::Acquire);
        let held = access.unlock_serial.lock().unwrap();
        std::thread::scope(|threads| {
            let waiter = threads.spawn(|| access.unlock(&store, scope, None, Some("849271"), None));
            let started = Instant::now();
            while access.unlock_begun.load(Ordering::Acquire) == before {
                assert!(started.elapsed() < Duration::from_secs(10));
                std::thread::yield_now();
            }
            access.lock(&store, scope, None);
            drop(held);
            let denied = waiter.join().unwrap().unwrap_err();
            assert_eq!(denied.message, crate::host_manager::STATE_CHANGED_MSG);
        });
        assert!(access.local_lease.lock().unwrap().is_none());
        assert!(!access.has_recent_console_proof(&store, PIN_ONLY));

        // 4. Remote unlock racing with `invalidate_remote_leases()` rejects cleanly,
        //    while routine `invalidate_local_leases()` (e.g., concurrent status poll)
        //    does not spuriously abort an unrelated remote unlock.
        let active = remote_session("other-peer", AuthMode::UnattendedPin, false, false, false);
        let err = access
            .unlock_with(
                &store,
                scope,
                Some(&active),
                Some("849271"),
                None,
                None,
                || {
                    access.invalidate_remote_leases();
                    Ok(true)
                },
            )
            .unwrap_err();
        assert_eq!(err.message, crate::host_manager::STATE_CHANGED_MSG);
        assert!(access.remote_lease.lock().unwrap().is_none());

        let ok = access
            .unlock_with(
                &store,
                scope,
                Some(&active),
                Some("849271"),
                None,
                None,
                || {
                    access.invalidate_local_leases();
                    Ok(true)
                },
            )
            .unwrap();
        assert!(ok.lease_active);
        assert!(access.remote_lease.lock().unwrap().is_some());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unlock_pin_and_totp_returns_unified_error_and_preserves_totp_only_error() {
        let (dir, store) = temp_store("unified-cred-err");
        let access = SettingsAccessManager::new();
        let scope = SettingsScope::LocalUser;
        store
            .save_pin(&PinCredential::from_pin("849271").unwrap())
            .unwrap();
        let secret = HostStore::generate_setup_secret().unwrap();
        store.import_secret(&secret).unwrap();

        // When both PIN and TOTP are required, wrong PIN + valid OTP and
        // right PIN + wrong/malformed OTP return the exact same error string so
        // callers cannot split factors, and wrong PIN must not burn the OTP slot.
        let live_otp_bytes = crate::store::totp_otc::test_totp_code(&secret, now_unix());
        let live_otp = std::str::from_utf8(&live_otp_bytes[..]).unwrap().to_owned();
        let wrong_pin = access
            .unlock(&store, scope, None, Some("000000"), Some(&live_otp))
            .unwrap_err();
        let wrong_otp = access
            .unlock(&store, scope, None, Some("849271"), Some("000000"))
            .unwrap_err();
        let missing_otp = access
            .unlock(&store, scope, None, Some("849271"), Some("bad"))
            .unwrap_err();
        assert_eq!(wrong_pin.message, "invalid settings credentials");
        assert_eq!(wrong_otp.message, wrong_pin.message);
        assert_eq!(missing_otp.message, wrong_pin.message);

        // The valid OTP from the wrong-PIN attempt was not consumed and succeeds now.
        let unlocked = access
            .unlock(&store, scope, None, Some("849271"), Some(&live_otp))
            .unwrap();
        assert!(unlocked.lease_active);

        // TOTP-only unlock keeps its dedicated OTP error message.
        let totp_only = access
            .unlock(&store, scope, None, None, Some("000000"))
            .unwrap_err();
        assert_eq!(totp_only.message, "invalid settings otp");

        let _ = std::fs::remove_dir_all(dir);
    }
}
