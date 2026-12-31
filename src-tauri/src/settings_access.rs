//! Tauri command boundary and in-app host settings-access enforcement
//! mirroring `crates/service/src/settings_access.rs` (Invariants I1-I12).
use crate::{
    commands::main_only,
    device_access::local_store,
    host, owner_check,
    prelogin::{self, ElevatedServiceAction},
    state::{now_unix, AppState, Inner, R},
};
use serde::Serialize;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Mutex,
};
use std::time::{Duration, Instant};
use tailnet_desk_protocol::{
    evaluate_settings_gate, is_trusted_for_settings, LocalSettingsAuth, RemoteSettingsAccess,
    RequiredFactors, SecurityLogBucket, ServiceIpcRequest as Request,
    ServiceIpcResponse as Response, SettingsAccessSnapshot, SettingsGateContext, SettingsGateState,
    SettingsOperation, SettingsProtectionPolicy, SettingsProtectionSupport, SettingsSessionMode,
};
use tailnet_desk_service::{HostStore, ServiceError};
use tailnet_desk_tailnet::AuthRateLimiter;
use tauri::{AppHandle, Manager, WebviewWindow};
use zeroize::Zeroizing;

pub(crate) const SETTINGS_LOCKED: &str =
    "[td:settings.locked] Settings are locked during this session";
pub(crate) const SETTINGS_AUTH_REQUIRED: &str =
    "[td:settings.authRequired] Authenticate to access settings";
pub(crate) const SETTINGS_INVALID_OTP: &str = "[td:settings.invalidOtp] OTP code does not match";
pub(crate) const SETTINGS_INVALID_CREDENTIALS: &str =
    "[td:settings.invalidCredentials] PIN or OTP does not match";
pub(crate) const SETTINGS_RATE_LIMITED: &str =
    "[td:settings.rateLimited] Too many attempts. Try again later";
pub(crate) const SETTINGS_RECOVERY_REQUIRED: &str =
    "[td:settings.recoveryRequired] Administrator recovery is required";
pub(crate) const SETTINGS_REVISION_CONFLICT: &str =
    "[td:settings.revisionConflict] Settings changed concurrently. Refresh and retry";
pub(crate) const SETTINGS_PROOF_REQUIRED: &str =
    "[td:settings.proofRequired] Verify your current PIN/OTP before enabling local protection";
pub(crate) const SETTINGS_PIN_REQUIRED: &str =
    "[td:settings.pinRequired] Set an unattended PIN first";
pub(crate) const SETTINGS_ACTIVE_SESSION: &str =
    "[td:settings.activeSession] Disconnect all remote sessions before recovery";
pub(crate) const SETTINGS_SERVICE_REQUIRED: &str =
    "[td:settings.serviceRequired] Local settings authentication requires the Windows service";
pub(crate) const SETTINGS_RECOVERY_INCOMPLETE: &str =
    "[td:settings.recoveryIncomplete] Some items could not be reset. Run recovery again";
const SETTINGS_UNAVAILABLE: &str = "[td:service.unavailable] Settings protection unavailable";
/// Nothing is known about why. In particular, no remote session is to blame.
pub(crate) const SETTINGS_FAILED: &str = "[td:settings.failed] Settings protection was not changed";
const SETTINGS_APPLIED_UNREAD: &str =
    "[td:settings.appliedUnread] Settings protection was changed, but could not be read again";
pub(crate) const SETTINGS_TIMEOUT: &str =
    "[td:settings.timeout] Settings protection change timed out; verify current status";
pub(crate) const SETTINGS_UNSUPPORTED: &str =
    "[td:settings.unsupported] Update the Windows service to manage settings protection";

/// How long an unlock at this PC lasts while sharing is paused, as in the service.
const PAUSED_IDLE_TTL: Duration = Duration::from_secs(5 * 60);
const PAUSED_MAX_TTL: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsProtectionDto {
    pub policy: SettingsProtectionPolicy,
    pub access: SettingsAccessSnapshot,
}

/// A security log entry: bucket, event, the peer as `(id, name, ip)`, and a fixed word.
type Audit<'a> =
    &'a dyn Fn(SecurityLogBucket, &'static str, Option<(&str, &str, &str)>, &'static str);

/// `(id, name, ip)` of a session.
fn peer_of(info: &crate::state::SessionInfoDto) -> (&str, &str, &str) {
    (&info.peer_id, &info.peer_name, &info.peer_ip)
}

/// True while an incoming remote session is live OR within its reconnect grace
/// window (during which the viewer holds a `SessionResume` ticket and may return
/// without re-authenticating).
pub(crate) fn is_active_remote_state(state: &str) -> bool {
    matches!(state, "connected" | "reconnecting")
}

/// Log that the connected peer was refused a setting. Whoever is at this PC while sharing is
/// paused is not that peer. Call without the state lock.
pub(crate) fn record_remote_refusal(app: &AppHandle) {
    remote_refusal(&app.state::<AppState>(), &|bucket, event, peer, detail| {
        host::security::audit(app, bucket, event, peer, detail);
    });
}

fn remote_refusal(state: &AppState, audit: Audit) {
    let info = state.lock().ok().and_then(|inner| {
        let session = inner.incoming.as_ref()?;
        (is_active_remote_state(&session.info.state) && !session.info.privacy_paused)
            .then(|| session.info.clone())
    });
    if let Some(info) = info {
        let peer = Some(peer_of(&info));
        audit(SecurityLogBucket::Alert, "settingsBlockedRemote", peer, "");
    }
}

/// What the user entered to unlock the settings, and the pause that the page showed then.
#[derive(Clone, Copy, Default)]
pub(crate) struct Entered<'a> {
    pause: Option<u64>,
    pin: Option<&'a str>,
    otp: Option<&'a str>,
}

/// Everything a lease is bound to; it stops counting once any of it changes.
#[derive(Clone, PartialEq, Eq)]
struct LeaseBinding {
    session_id: String,
    peer_id: String,
    network: Option<String>,
    /// Factors proven at this PC while paused never carry over to the remote
    /// side after resuming, nor the other way round.
    paused: bool,
    pin_gen: u64,
    secret_gen: u64,
    policy_rev: u64,
}

struct InAppRemoteLease {
    binding: LeaseBinding,
    factors: RequiredFactors,
    /// When the oldest of `factors` was proven.
    verified: Instant,
    last_used: Instant,
}

struct EvaluatedContext {
    policy: SettingsProtectionPolicy,
    ctx: SettingsGateContext,
    lease_active: bool,
    secret_gen: u64,
}

/// Factors of a lease that still belongs to exactly this session state.
fn lease_factors(
    lease: Option<&InAppRemoteLease>,
    binding: &LeaseBinding,
    now: Instant,
) -> Option<RequiredFactors> {
    lease
        .filter(|l| l.binding.network.is_some() && l.binding == *binding)
        .filter(|l| {
            !binding.paused
                || (now.duration_since(l.last_used) <= PAUSED_IDLE_TTL
                    && now.duration_since(l.verified) <= PAUSED_MAX_TTL)
        })
        .map(|l| l.factors)
}

/// Context for a store that could not be read. A busy or locked file only
/// refuses for now; recovery is offered for real damage alone.
fn unreadable_context(err: Option<&ServiceError>) -> SettingsGateContext {
    match err {
        None | Some(ServiceError::Win32(_) | ServiceError::NotNow(_)) => SettingsGateContext {
            support: SettingsProtectionSupport::Unavailable,
            ..Default::default()
        },
        Some(_) => SettingsGateContext {
            support: SettingsProtectionSupport::Supported,
            store_corrupted: true,
            ..Default::default()
        },
    }
}

/// A lock can prevent the initial policy read as well as the final save.
fn store_failure(err: ServiceError) -> &'static str {
    match err {
        ServiceError::Win32(reason) | ServiceError::NotNow(reason) => {
            if reason.starts_with(tailnet_desk_service::STORED_FILE_IN_USE) {
                host::bridge::FILE_IN_USE
            } else {
                SETTINGS_UNAVAILABLE
            }
        }
        _ => SETTINGS_RECOVERY_REQUIRED,
    }
}

#[derive(Default)]
pub(crate) struct InAppSettingsAccess {
    remote_lease: Mutex<Option<InAppRemoteLease>>,
    /// Goes up when leases are withdrawn, so that an unlock that was being checked
    /// meanwhile does not bring one back. Changed only under `remote_lease`.
    withdrawn: AtomicU64,
    /// How many unlocks have read `withdrawn`.
    #[cfg(test)]
    begun: AtomicU64,
    /// Wrong attempts at this PC and by the remote peer count apart, so that
    /// neither can lock the other out or clear the other's count.
    local_limiter: Mutex<Option<AuthRateLimiter>>,
    remote_limiter: Mutex<Option<AuthRateLimiter>>,
    /// One unlock is checked at a time, or parallel guesses would all pass the
    /// limiter before the first failure is recorded.
    unlock_serial: Mutex<()>,
}

impl InAppSettingsAccess {
    pub(crate) fn new() -> Self {
        Self {
            remote_lease: Mutex::new(None),
            withdrawn: AtomicU64::new(0),
            #[cfg(test)]
            begun: AtomicU64::new(0),
            local_limiter: Mutex::new(Some(AuthRateLimiter::new(5, 600, 900))),
            remote_limiter: Mutex::new(Some(AuthRateLimiter::new(5, 600, 900))),
            unlock_serial: Mutex::new(()),
        }
    }

    pub(crate) fn invalidate_leases(&self) {
        let mut lease = self.remote_lease.lock().unwrap_or_else(|e| e.into_inner());
        self.withdrawn.fetch_add(1, Ordering::AcqRel);
        *lease = None;
    }

    /// `touch`: a setting is used, which keeps an unlock from expiring for being idle.
    /// Looking at the state does not.
    fn evaluate_context(
        &self,
        state: &AppState,
        store: Option<&HostStore>,
        touch: bool,
    ) -> EvaluatedContext {
        let Some(store) = store else {
            return EvaluatedContext {
                policy: SettingsProtectionPolicy::default(),
                ctx: unreadable_context(None),
                lease_active: false,
                secret_gen: 0,
            };
        };
        let current = match store.settings_enforcement() {
            Ok(v) => v,
            Err(err) => {
                return EvaluatedContext {
                    policy: SettingsProtectionPolicy::default(),
                    ctx: unreadable_context(Some(&err)),
                    lease_active: false,
                    secret_gen: 0,
                };
            }
        };
        let policy = current.policy;

        let (has_pin, pin_gen, incoming) = match state.lock() {
            Ok(inner) => {
                let inc = inner.incoming.as_ref().and_then(|s| {
                    is_active_remote_state(&s.info.state).then(|| {
                        (
                            s.info.session_id.clone(),
                            s.info.peer_id.clone(),
                            s.peer.as_ref().map(|p| p.tailnet_name.clone()),
                            s.host_auth_mode,
                            s.host_otp_verified,
                            s.info.view_only,
                            s.info.privacy_paused,
                        )
                    })
                });
                (inner.credential.is_some(), inner.pin_generation, inc)
            }
            Err(_) => {
                return EvaluatedContext {
                    policy,
                    ctx: SettingsGateContext {
                        support: SettingsProtectionSupport::Unavailable,
                        ..Default::default()
                    },
                    lease_active: false,
                    secret_gen: current.secret_gen,
                };
            }
        };

        // In-app mode never enforces persistent LocalSettingsAuth (Invariant I5).
        let effective_policy = SettingsProtectionPolicy {
            local: LocalSettingsAuth::Off,
            ..policy
        };

        let (session_mode, proven_factors, lease_active) = match incoming {
            Some((sid, peer_id, network, auth_mode, otp_verified, view_only, paused)) => {
                let trusted = network
                    .as_deref()
                    .and_then(|net| store.peer_inbound_policy(net, &peer_id).ok())
                    .is_some_and(|p| is_trusted_for_settings(p, auth_mode, view_only));
                let binding = LeaseBinding {
                    session_id: sid,
                    peer_id,
                    network,
                    paused,
                    pin_gen,
                    secret_gen: current.secret_gen,
                    policy_rev: effective_policy.revision,
                };
                let mut rl = self.remote_lease.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                let mut proven = lease_factors(rl.as_ref(), &binding, now);
                if paused {
                    if let Some(lease) = rl.as_mut().filter(|_| touch && proven.is_some()) {
                        lease.last_used = now;
                    }
                    (
                        SettingsSessionMode::Paused {
                            trusted_eligible: trusted,
                        },
                        proven.unwrap_or(RequiredFactors::NONE),
                        proven.is_some(),
                    )
                } else {
                    // Same trust rule as the gate's own unlock branch.
                    if !trusted && effective_policy.remote != RemoteSettingsAccess::AllowAll {
                        proven = None;
                    }
                    if proven.is_none() {
                        *rl = None;
                    }
                    (
                        SettingsSessionMode::Remote {
                            trusted_eligible: trusted,
                            session_otp_verified: otp_verified,
                        },
                        proven.unwrap_or(RequiredFactors::NONE),
                        proven.is_some() || otp_verified,
                    )
                }
            }
            None => {
                *self.remote_lease.lock().unwrap_or_else(|e| e.into_inner()) = None;
                (SettingsSessionMode::Local, RequiredFactors::NONE, false)
            }
        };

        let ctx = SettingsGateContext {
            support: SettingsProtectionSupport::Supported,
            store_corrupted: false,
            session: session_mode,
            configured_factors: RequiredFactors {
                pin: has_pin,
                totp: current.has_totp,
            },
            lease_factors: proven_factors,
        };
        EvaluatedContext {
            policy: effective_policy,
            ctx,
            lease_active,
            secret_gen: current.secret_gen,
        }
    }

    pub(crate) fn snapshot(&self, app: &AppHandle) -> SettingsAccessSnapshot {
        self.snapshot_of(&app.state::<AppState>(), local_store(app).ok().as_ref())
    }

    fn snapshot_of(&self, state: &AppState, store: Option<&HostStore>) -> SettingsAccessSnapshot {
        let EvaluatedContext {
            policy,
            ctx,
            lease_active,
            ..
        } = self.evaluate_context(state, store, false);
        let gate = evaluate_settings_gate(&policy, &ctx, SettingsOperation::SensitiveRead);
        SettingsAccessSnapshot {
            support: ctx.support,
            gate,
            mutate_gate: Some(evaluate_settings_gate(
                &policy,
                &ctx,
                SettingsOperation::Mutate,
            )),
            weaken_gate: Some(evaluate_settings_gate(
                &policy,
                &ctx,
                SettingsOperation::Weaken,
            )),
            policy,
            local_auth_supported: false,
            lease_active,
            host_unix: now_unix().ok(),
        }
    }

    pub(crate) fn authorize(&self, app: &AppHandle, op: SettingsOperation) -> R<()> {
        let store = local_store(app).ok();
        self.check(&app.state::<AppState>(), store.as_ref(), op)
            .inspect_err(|_| record_remote_refusal(app))
    }

    fn check(&self, state: &AppState, store: Option<&HostStore>, op: SettingsOperation) -> R<()> {
        let EvaluatedContext { policy, ctx, .. } = self.evaluate_context(state, store, true);
        map_gate_to_result(evaluate_settings_gate(&policy, &ctx, op))
    }

    pub(crate) fn unlock(
        &self,
        app: &AppHandle,
        entered: Entered<'_>,
    ) -> R<SettingsAccessSnapshot> {
        self.unlock_at(
            &app.state::<AppState>(),
            local_store(app).ok().as_ref(),
            now_unix()?,
            entered,
            &|bucket, event, peer, by| host::security::audit(app, bucket, event, peer, by),
        )
    }

    fn unlock_at(
        &self,
        state: &AppState,
        store: Option<&HostStore>,
        now: u64,
        entered: Entered<'_>,
        audit: Audit,
    ) -> R<SettingsAccessSnapshot> {
        self.unlock_with(state, store, now, entered, audit, || Ok(()))
    }

    fn unlock_with(
        &self,
        state: &AppState,
        store: Option<&HostStore>,
        now: u64,
        Entered { pause, pin, otp }: Entered<'_>,
        audit: Audit,
        after_verify: impl FnOnce() -> R<()>,
    ) -> R<SettingsAccessSnapshot> {
        // Read before anything waits: what was asked for in a pause must not go to the viewer.
        let withdrawn = self.withdrawn.load(Ordering::Acquire);
        #[cfg(test)]
        self.begun.fetch_add(1, Ordering::AcqRel);
        let _serial = self.unlock_serial.lock().unwrap_or_else(|e| e.into_inner());
        // Void already, so it must not use up the one-time code.
        if self.withdrawn.load(Ordering::Acquire) != withdrawn
            || !host::privacy::shows(state, pause)?
        {
            return Err(host::bridge::STATE_CHANGED.into());
        }
        let EvaluatedContext {
            policy,
            ctx,
            secret_gen: initial_secret_gen,
            ..
        } = self.evaluate_context(state, store, false);
        let initial_policy_rev = policy.revision;
        map_gate_to_result(evaluate_settings_gate(
            &policy,
            &ctx,
            SettingsOperation::Unlock,
        ))?;
        let gate = evaluate_settings_gate(&policy, &ctx, SettingsOperation::Weaken);
        let (req_pin, req_totp) = match gate {
            SettingsGateState::AuthenticationRequired {
                pin: p, totp: t, ..
            } => (p, t),
            SettingsGateState::Allowed => return Ok(self.snapshot_of(state, store)),
            other => {
                map_gate_to_result(other)?;
                return Ok(self.snapshot_of(state, store));
            }
        };

        let store = store.ok_or(SETTINGS_UNAVAILABLE)?;
        let (peer_info, session, network, pin_gen, cred_opt) = {
            let inner = state.lock()?;
            let inc = inner
                .incoming
                .as_ref()
                .filter(|s| is_active_remote_state(&s.info.state));
            (
                inc.map(|s| s.info.clone()),
                inc.map(|s| (s.info.session_id.clone(), s.info.privacy_paused)),
                inc.and_then(|s| s.peer.as_ref().map(|p| p.tailnet_name.clone())),
                inner.pin_generation,
                inner.credential.as_ref().map(|(_, c)| c.clone()),
            )
        };
        if !matches!(ctx.session, SettingsSessionMode::Local) && session.is_none() {
            return Err(host::bridge::STATE_CHANGED.into());
        }

        // Sharing may have been paused or resumed since the gate was read. The attempt
        // is the peer's if the peer could have made it at either moment.
        let remote = matches!(ctx.session, SettingsSessionMode::Remote { .. })
            || matches!(session, Some((_, false)));
        let peer = peer_info.as_ref().map(peer_of);
        let peer_key = peer.map_or("local", |peer| peer.0);
        let (limiter, bucket, by) = if remote {
            (&self.remote_limiter, peer_key, "remote")
        } else {
            (&self.local_limiter, "local", "local")
        };
        let peer = peer.filter(|_| remote);

        {
            let mut guard = limiter.lock().unwrap_or_else(|e| e.into_inner());
            let lim = guard.get_or_insert_with(|| AuthRateLimiter::new(5, 600, 900));
            if lim.check_allowed(bucket, now).is_err() {
                return Err(SETTINGS_RATE_LIMITED.into());
            }
        }
        let fail = || {
            let mut guard = limiter.lock().unwrap_or_else(|e| e.into_inner());
            let lim = guard.get_or_insert_with(|| AuthRateLimiter::new(5, 600, 900));
            lim.record_failure(bucket, now);
            drop(guard);
            audit(SecurityLogBucket::Alert, "settingsUnlockDenied", peer, by);
        };

        if req_pin {
            let valid = pin
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 64)
                .is_some_and(|raw| cred_opt.as_ref().is_some_and(|c| c.verify(raw)));
            if !valid {
                fail();
                return Err(SETTINGS_INVALID_CREDENTIALS.into());
            }
        }

        if req_totp {
            // When both PIN and TOTP are required, return the same unified error as
            // a wrong PIN so callers cannot distinguish PIN success from OTP failure.
            let invalid_otp_err = if req_pin {
                SETTINGS_INVALID_CREDENTIALS
            } else {
                SETTINGS_INVALID_OTP
            };
            let Some(digits) = host::security::otp_digits(otp) else {
                fail();
                return Err(invalid_otp_err.into());
            };
            match store.try_verify_totp(&digits, now) {
                Ok(true) => {}
                Ok(false) => {
                    fail();
                    return Err(invalid_otp_err.into());
                }
                Err(err) => return Err(store_failure(err).into()),
            }
        }

        after_verify()?;

        // Re-verify invalidation generation, pause/session state, and credential/policy
        // generations before clearing rate-limit failures or minting any lease
        // (for both `session.is_some()` and `session.is_none()`).
        if self.withdrawn.load(Ordering::Acquire) != withdrawn
            || !host::privacy::shows(state, pause)?
        {
            return Err(host::bridge::STATE_CHANGED.into());
        }
        let (current_pin_gen, current_session) = {
            let inner = state.lock()?;
            let inc = inner
                .incoming
                .as_ref()
                .filter(|s| is_active_remote_state(&s.info.state))
                .map(|s| (s.info.session_id.clone(), s.info.privacy_paused));
            (inner.pin_generation, inc)
        };
        let current = store.settings_enforcement().map_err(store_failure)?;
        if current_pin_gen != pin_gen
            || current_session != session
            || current.secret_gen != initial_secret_gen
            || current.policy.revision != initial_policy_rev
        {
            return Err(host::bridge::STATE_CHANGED.into());
        }

        if let Some((session_id, paused)) = session {
            let binding = LeaseBinding {
                session_id,
                peer_id: peer_key.to_owned(),
                network,
                paused,
                pin_gen,
                secret_gen: current.secret_gen,
                policy_rev: current.policy.revision,
            };
            let mut rl = self.remote_lease.lock().unwrap_or_else(|e| e.into_inner());
            if self.withdrawn.load(Ordering::Acquire) != withdrawn {
                return Err(host::bridge::STATE_CHANGED.into());
            }
            // Only the missing factors were asked for; keep the ones that this
            // same session state has already proven.
            let used = Instant::now();
            let earlier = lease_factors(rl.as_ref(), &binding, used);
            let verified = rl
                .as_ref()
                .filter(|_| earlier.is_some())
                .map_or(used, |lease| lease.verified);
            let earlier = earlier.unwrap_or(RequiredFactors::NONE);
            *rl = Some(InAppRemoteLease {
                binding,
                verified,
                last_used: used,
                factors: earlier.union(RequiredFactors {
                    pin: req_pin,
                    totp: req_totp,
                }),
            });
        }
        {
            let mut guard = limiter.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(lim) = guard.as_mut() {
                lim.record_success(bucket);
            }
        }
        audit(SecurityLogBucket::Access, "settingsUnlockOk", peer, by);
        Ok(self.snapshot_of(state, Some(store)))
    }
}

#[cfg(test)]
impl InAppSettingsAccess {
    pub(crate) fn unlock_for_test(&self) {
        *self.remote_lease.lock().unwrap() = Some(InAppRemoteLease {
            binding: LeaseBinding {
                session_id: "sess-1".into(),
                peer_id: "peer-1".into(),
                network: None,
                paused: false,
                pin_gen: 0,
                secret_gen: 0,
                policy_rev: 0,
            },
            factors: RequiredFactors::NONE,
            verified: Instant::now(),
            last_used: Instant::now(),
        });
    }

    pub(crate) fn has_lease(&self) -> bool {
        self.remote_lease.lock().unwrap().is_some()
    }
}

fn map_gate_to_result(gate: SettingsGateState) -> R<()> {
    match gate {
        SettingsGateState::Allowed | SettingsGateState::Unsupported => Ok(()),
        SettingsGateState::AuthenticationRequired { .. } => Err(SETTINGS_AUTH_REQUIRED.into()),
        SettingsGateState::BlockedByRemote { .. } => Err(SETTINGS_LOCKED.into()),
        SettingsGateState::RecoveryRequired => Err(SETTINGS_RECOVERY_REQUIRED.into()),
        SettingsGateState::Unavailable => {
            Err("[td:service.unavailable] Service unavailable".into())
        }
    }
}

/// Authoritative gate check used by Tauri-local settings commands (preferences,
/// auto-start, firewall, peer alias/hide/lock, VDD, file receive dir, etc.).
pub(crate) fn ensure_settings_allowed(app: &AppHandle, op: SettingsOperation) -> R<()> {
    match host::bridge::query(app, Request::GetSettingsAccess) {
        Ok(None) => app.state::<AppState>().settings_access.authorize(app, op),
        answer => service_gate_result(answer, op),
    }
}

/// Class of a switch that opens this PC up when it is turned on.
pub(crate) fn toggle_operation(enabled: bool) -> SettingsOperation {
    if enabled {
        SettingsOperation::Weaken
    } else {
        SettingsOperation::Mutate
    }
}

/// Decision from the running service's answer; anything unexpected is refused.
fn service_gate_result(answer: R<Option<Response>>, op: SettingsOperation) -> R<()> {
    match answer {
        Ok(Some(Response::SettingsAccessResponse { access })) => {
            if access.support == SettingsProtectionSupport::Unsupported {
                return Ok(());
            }
            let gate = match op {
                SettingsOperation::Public
                | SettingsOperation::Safety
                | SettingsOperation::Resume
                | SettingsOperation::Approval
                | SettingsOperation::Recovery => Some(SettingsGateState::Allowed),
                SettingsOperation::SensitiveRead => Some(access.gate),
                SettingsOperation::Mutate => access.mutate_gate,
                SettingsOperation::Weaken => access.weaken_gate,
                SettingsOperation::Unlock => None,
            };
            map_gate_to_result(gate.unwrap_or(SettingsGateState::Unavailable))
        }
        // A service from before this feature has nothing to enforce.
        Err(err) if err == SETTINGS_UNSUPPORTED => Ok(()),
        Err(err) => Err(err),
        Ok(_) => Err(SETTINGS_UNAVAILABLE.into()),
    }
}

pub(crate) fn current_access_snapshot(app: &AppHandle) -> SettingsAccessSnapshot {
    let state = app.state::<AppState>();
    if let Ok(inner) = state.lock() {
        if let Some(snap) = &inner.service_host {
            if let Some(access) = snap.config.settings_access {
                return access;
            }
        }
    }
    state.settings_access.snapshot(app)
}

fn emit_host_changed(app: &AppHandle) {
    crate::commands::host_changed(app);
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> R<T> + Send + 'static) -> R<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| "Worker unavailable".to_owned())?
}

#[tauri::command]
pub async fn get_settings_access(
    app: AppHandle,
    window: WebviewWindow,
) -> R<SettingsAccessSnapshot> {
    main_only(&window)?;
    blocking(
        move || match host::bridge::query(&app, Request::GetSettingsAccess) {
            Ok(Some(Response::SettingsAccessResponse { access })) => Ok(access),
            Ok(Some(_)) => Err(SETTINGS_UNAVAILABLE.into()),
            Ok(None) => Ok(app.state::<AppState>().settings_access.snapshot(&app)),
            Err(err) if err == SETTINGS_UNSUPPORTED => Ok(SettingsAccessSnapshot {
                support: SettingsProtectionSupport::Unsupported,
                gate: SettingsGateState::Unsupported,
                ..Default::default()
            }),
            Err(err) => Err(err),
        },
    )
    .await
}

#[tauri::command]
pub async fn get_settings_protection(
    app: AppHandle,
    window: WebviewWindow,
) -> R<SettingsProtectionDto> {
    main_only(&window)?;
    blocking(
        move || match host::bridge::query(&app, Request::GetSettingsProtection)? {
            Some(Response::SettingsProtectionResponse { policy, access }) => {
                Ok(SettingsProtectionDto { policy, access })
            }
            Some(_) => Err(SETTINGS_UNSUPPORTED.into()),
            None => {
                let state = app.state::<AppState>();
                state
                    .settings_access
                    .authorize(&app, SettingsOperation::SensitiveRead)?;
                let access = state.settings_access.snapshot(&app);
                Ok(SettingsProtectionDto {
                    policy: access.policy,
                    access,
                })
            }
        },
    )
    .await
}

#[tauri::command]
pub async fn set_settings_protection(
    app: AppHandle,
    window: WebviewWindow,
    expected_revision: u64,
    remote: RemoteSettingsAccess,
    local: LocalSettingsAuth,
    from_service: bool,
) -> R<SettingsProtectionDto> {
    main_only(&window)?;
    blocking(move || {
        let req = Request::SetSettingsProtection {
            expected_revision,
            remote,
            local,
        };
        let res = match host::bridge::query_shown(&app, req, Some(from_service)) {
            Ok(Some(Response::SettingsProtectionResponse { policy, access })) => {
                if (policy.remote, policy.local) != (remote, local) || access.policy != policy {
                    Err(SETTINGS_REVISION_CONFLICT.into())
                } else {
                    Ok(SettingsProtectionDto { policy, access })
                }
            }
            Ok(Some(_)) => Err(SETTINGS_UNSUPPORTED.into()),
            Ok(None) => {
                if local.is_enabled() {
                    return Err(SETTINGS_SERVICE_REQUIRED.into());
                }
                let state = app.state::<AppState>();
                let store = local_store(&app)?;
                let op = protection_change(&store, remote)?;
                state.settings_access.authorize(&app, op)?;
                let has_pin = state.lock()?.credential.is_some();
                let (policy, changed) = store
                    .save_settings_protection(
                        expected_revision,
                        remote,
                        LocalSettingsAuth::Off,
                        has_pin,
                    )
                    .map_err(map_store_err)?;
                // Saving the same policy again keeps the unlock, like the service does.
                if changed {
                    state.settings_access.invalidate_leases();
                    host::security::audit(
                        &app,
                        SecurityLogBucket::Access,
                        "settingsProtectionChanged",
                        None,
                        "",
                    );
                    emit_host_changed(&app);
                }
                let access = state.settings_access.snapshot(&app);
                Ok(SettingsProtectionDto { policy, access })
            }
            Err(err) if err == host::bridge::ADMIN_REQUIRED => {
                // Standard console user enabling/strengthening LocalSettingsAuth:
                // elevate verified `tailnet-desk-svc.exe` via UAC (Invariant I7).
                let done = prelogin::run_elevated_settings_protection_action(
                    ElevatedServiceAction::SetSettingsProtection {
                        remote,
                        local,
                        expected_revision,
                    },
                );
                let answer = host::bridge::query(&app, Request::GetSettingsAccess);
                // An explicit acknowledgement can confirm a no-op. A timeout
                // needs evidence of a write, not just a matching old value.
                let completed = done.is_ok();
                after_elevation(done, answer, |policy| {
                    (policy.revision > expected_revision
                        || (completed && policy.revision == expected_revision))
                        && (policy.remote, policy.local) == (remote, local)
                })
            }
            Err(err) => Err(err),
        };
        let _ = host::bridge::recheck(&app);
        res
    })
    .await
}

#[tauri::command]
pub async fn unlock_settings(
    app: AppHandle,
    window: WebviewWindow,
    pin: Option<String>,
    otp: Option<String>,
    from_service: bool,
    pause: Option<u64>,
) -> R<SettingsAccessSnapshot> {
    main_only(&window)?;
    let pin = pin.map(Zeroizing::new);
    let otp = otp.map(Zeroizing::new);
    blocking(move || {
        let req = Request::UnlockSettings {
            pin: pin.as_ref().map(|p| p.as_str().to_owned()),
            otp: otp.as_ref().map(|o| o.as_str().to_owned()),
            pause,
        };
        // A PIN for one of them is not tried at the other.
        let result = match host::bridge::query_shown(&app, req, Some(from_service))? {
            Some(Response::SettingsAccessResponse { access }) => Ok(access),
            Some(_) => Err(SETTINGS_UNSUPPORTED.into()),
            None => app.state::<AppState>().settings_access.unlock(
                &app,
                Entered {
                    pause,
                    pin: pin.as_deref().map(String::as_str),
                    otp: otp.as_deref().map(String::as_str),
                },
            ),
        };
        let _ = host::bridge::run(&app, |_| None);
        if result.is_ok() {
            emit_host_changed(&app);
        }
        result
    })
    .await
}

#[tauri::command]
pub async fn lock_settings(app: AppHandle, window: WebviewWindow) -> R<SettingsAccessSnapshot> {
    main_only(&window)?;
    blocking(move || {
        let result = match host::bridge::query(&app, Request::LockSettings)? {
            Some(Response::SettingsAccessResponse { access }) => Ok(access),
            Some(_) => Err(SETTINGS_UNSUPPORTED.into()),
            None => {
                let state = app.state::<AppState>();
                state.settings_access.invalidate_leases();
                Ok(state.settings_access.snapshot(&app))
            }
        };
        let _ = host::bridge::run(&app, |_| None);
        emit_host_changed(&app);
        result
    })
    .await
}

#[tauri::command]
pub async fn recover_settings_protection(
    app: AppHandle,
    window: WebviewWindow,
    clear_credentials: bool,
    owner_message: String,
    from_service: bool,
) -> R<SettingsProtectionDto> {
    main_only(&window)?;
    let owner = owner_check::Prompt::new(&window, &owner_message)?;
    blocking(move || {
        // Do not ask for a password only to refuse afterwards. A connection may
        // still arrive meanwhile, so the recovery itself checks again.
        match host::bridge::query(&app, Request::GetHostSnapshot) {
            Ok(None) => require_no_incoming(&*app.state::<AppState>().lock()?)?,
            Ok(Some(Response::HostSnapshot {
                active_session,
                pending_approvals,
                ..
            })) if active_session.is_some() || !pending_approvals.is_empty() => {
                return Err(SETTINGS_ACTIVE_SESSION.into());
            }
            // Unknown is not a refusal: the service still decides.
            _ => {}
        }
        // Recovery replaces a forgotten PIN, and in-app hosting has no UAC step.
        let confirm = || owner.confirm();
        if recovers_service(from_service, confirm, host::bridge::is_service_running)? {
            let done = prelogin::run_elevated_settings_protection_action(
                ElevatedServiceAction::RecoverSettingsProtection { clear_credentials },
            );
            // An incomplete recovery has still changed the host.
            let _ = host::bridge::recheck(&app);
            let answer = host::bridge::query(&app, Request::GetSettingsAccess);
            // The policy alone cannot prove that credentials and devices were reset.
            let completed = done.is_ok();
            after_elevation(done, answer, |policy| completed && policy.is_unrestricted())
        } else {
            let state = app.state::<AppState>();
            let recovered = recover_in_app(&state, clear_credentials, || local_store(&app))?;
            state.settings_access.invalidate_leases();
            let recovered = recovered.filter(|_| host::security::refresh(&app).is_ok());
            host::security::audit(
                &app,
                SecurityLogBucket::Alert,
                if recovered.is_some() {
                    "settingsProtectionRecovered"
                } else {
                    "settingsProtectionRecoveryFailed"
                },
                None,
                if clear_credentials {
                    "clearCredentials"
                } else {
                    "policyOnly"
                },
            );
            let Some(policy) = recovered else {
                emit_host_changed(&app);
                return Err(SETTINGS_RECOVERY_INCOMPLETE.into());
            };
            let access = state.settings_access.snapshot(&app);
            emit_host_changed(&app);
            Ok(SettingsProtectionDto { policy, access })
        }
    })
    .await
}

/// Asks the owner, and tells whose settings to reset then: those of the service or of the app.
/// That can take a while, and the owner has agreed only to what the page had on show.
fn recovers_service(
    from_service: bool,
    confirm: impl FnOnce() -> R<()>,
    runs: impl FnOnce() -> R<bool>,
) -> R<bool> {
    confirm()?;
    host::bridge::check_shown(runs()?, from_service)?;
    Ok(from_service)
}

/// The result of a change that the elevated helper made. `done` is what the helper reported,
/// `answer` the settings read from the service afterwards. `applied` tells whether these
/// prove the requested change, including when the helper did not finish in time.
fn after_elevation(
    done: R<()>,
    answer: R<Option<Response>>,
    applied: impl Fn(&SettingsProtectionPolicy) -> bool,
) -> R<SettingsProtectionDto> {
    let access = match answer {
        Ok(Some(Response::SettingsAccessResponse { access })) => Some(access),
        // Stopped, restarting or busy. That does not undo the change.
        _ => None,
    };
    let proven = access.as_ref().is_some_and(|a| applied(&a.policy));
    if let Err(err) = done {
        if err != SETTINGS_TIMEOUT || !proven {
            return Err(err);
        }
    }
    let access = access.ok_or(SETTINGS_APPLIED_UNREAD)?;
    if !proven {
        return Err(SETTINGS_REVISION_CONFLICT.into());
    }
    Ok(SettingsProtectionDto {
        policy: access.policy,
        access,
    })
}

/// What it takes to change who may change the settings remotely. Without the policy that is
/// in force nobody can tell whether the new one is weaker.
fn protection_change(store: &HostStore, remote: RemoteSettingsAccess) -> R<SettingsOperation> {
    let current = store.settings_enforcement().map_err(store_failure)?.policy;
    Ok(if current.remote.is_weakening(remote) {
        SettingsOperation::Weaken
    } else {
        SettingsOperation::Mutate
    })
}

/// Stops in-app hosting and resets who may change the settings. An error: nothing was done.
/// `None`: not all of it was.
fn recover_in_app(
    state: &AppState,
    clear_credentials: bool,
    store: impl Fn() -> R<HostStore>,
) -> R<Option<SettingsProtectionPolicy>> {
    let gate = &state.device_reset_gate;
    let _transition = gate.lock().unwrap_or_else(|e| e.into_inner());
    {
        let mut inner = state.lock()?;
        require_no_incoming(&inner)?;
        inner.stop_host_for_recovery(clear_credentials);
    }
    // Hosting has already stopped and the PIN may be gone, so every step
    // runs and any failure is reported instead of claiming success.
    let policy = store()
        .ok()
        .and_then(|store| store.recover_settings_protection(clear_credentials).ok());
    let devices = host::security::retire_devices(state, store).is_ok();
    Ok(policy.filter(|_| devices))
}

fn require_no_incoming(inner: &Inner) -> R<()> {
    if inner.incoming.is_some() || inner.pending_count() > 0 {
        return Err(SETTINGS_ACTIVE_SESSION.into());
    }
    Ok(())
}

fn map_store_err(err: ServiceError) -> String {
    if matches!(err, ServiceError::Win32(_) | ServiceError::NotNow(_)) {
        return store_failure(err).into();
    }
    let low = err.to_string().to_ascii_lowercase();
    if low.contains("revision conflict") {
        SETTINGS_REVISION_CONFLICT.into()
    } else if low.contains("requires windows service") {
        SETTINGS_SERVICE_REQUIRED.into()
    } else if low.contains("otp required") {
        host::security::TOTP_NOT_CONFIGURED.into()
    } else if low.contains("pin required") {
        SETTINGS_PIN_REQUIRED.into()
    } else {
        SETTINGS_FAILED.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIN: RequiredFactors = RequiredFactors {
        pin: true,
        totp: false,
    };

    fn binding(paused: bool) -> LeaseBinding {
        LeaseBinding {
            session_id: "sess-1".into(),
            peer_id: "peer-1".into(),
            network: Some("tailnet-1".into()),
            paused,
            pin_gen: 1,
            secret_gen: 2,
            policy_rev: 3,
        }
    }

    #[test]
    fn a_service_that_stops_during_the_confirmation_does_not_reset_the_policy_of_the_app() {
        let dir = std::env::temp_dir().join(format!("td-recover-shown-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = HostStore::for_dir(dir.clone(), false);
        store
            .save_settings_protection(
                0,
                RemoteSettingsAccess::TrustedOnly,
                LocalSettingsAuth::Off,
                false,
            )
            .unwrap();
        let bytes = || {
            let mut files: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|file| file.unwrap().path())
                .map(|path| (std::fs::read(&path).unwrap(), path))
                .collect();
            files.sort();
            files
        };
        let before = bytes();
        // The app resets its own policy only if this is `Ok(false)`.
        let recover = |from_service, before: bool, after: bool| {
            let runs = std::cell::Cell::new(before);
            let confirm = || {
                runs.set(after);
                Ok(())
            };
            let answer = recovers_service(from_service, confirm, || Ok(runs.get()));
            if answer == Ok(false) {
                store.recover_settings_protection(false).unwrap();
            }
            answer
        };
        let changed = Err(SETTINGS_REVISION_CONFLICT.to_owned());
        assert_eq!(recover(true, true, false), changed);
        // Nor does one that starts meanwhile get reset for the app.
        assert_eq!(recover(false, false, true), changed);
        assert_eq!(recover(true, true, true), Ok(true));
        assert_eq!(bytes(), before);
        assert_eq!(recover(false, false, false), Ok(false));
        assert_ne!(bytes(), before);

        // Without the confirmation nobody looks further.
        let refused = recovers_service(false, || Err("no".into()), || panic!("went on"));
        assert_eq!(refused, Err("no".into()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn local_changes_that_open_this_pc_up_need_the_weaken_gate() {
        assert_eq!(toggle_operation(true), SettingsOperation::Weaken);
        assert_eq!(toggle_operation(false), SettingsOperation::Mutate);
    }

    /// The requests that the app also carries out by itself, and what they need then.
    #[test]
    fn requests_need_the_same_proof_when_the_app_itself_hosts() {
        use tailnet_desk_protocol::{
            DefaultInboundPolicy, PeerInboundPolicy, ServiceIpcRequest as Request,
            UnattendedAuthMode,
        };
        use SettingsOperation::*;
        let text = String::new;
        let peer_policy = |policy| Request::SetPeerInboundPolicy {
            network: text(),
            peer_id: text(),
            peer_name: text(),
            peer_ip: text(),
            policy,
        };
        let view_only = |view_only_only| Request::SetPeerViewOnly {
            network: text(),
            peer_id: text(),
            peer_name: text(),
            peer_ip: text(),
            view_only_only,
        };
        let mode = UnattendedAuthMode::PinAndTotp;
        for (request, operation) in [
            (Request::SetAutoLockOnDisconnect { enabled: false }, Weaken),
            (Request::SetAutoLockOnDisconnect { enabled: true }, Mutate),
            (
                Request::SetHostDisarmAt {
                    disarm_at_unix: None,
                },
                Weaken,
            ),
            (
                Request::SetHostDisarmAt {
                    disarm_at_unix: Some(1),
                },
                Mutate,
            ),
            (Request::SetAllowGhostPointer { enabled: false }, Mutate),
            (Request::SetAllowGhostPointer { enabled: true }, Mutate),
            (Request::GetTotpStatus, Public),
            (Request::GetSecurityLog, SensitiveRead),
            (Request::GetDiagSummary, SensitiveRead),
            (Request::ListOneTimeCodes, SensitiveRead),
            (
                Request::ClearSecurityLog {
                    actor_label: text(),
                },
                Weaken,
            ),
            (Request::StartTotpSetup { host_label: text() }, Weaken),
            (
                Request::ConfirmTotpSetup {
                    secret_base32: text(),
                    code: text(),
                    mode,
                },
                Weaken,
            ),
            (Request::SetUnattendedAuthMode { mode }, Weaken),
            (Request::DisableTotp, Weaken),
            (
                Request::IssueOneTimeCode {
                    ttl_secs: 60,
                    view_only: true,
                },
                Weaken,
            ),
            (Request::RevokeOneTimeCode { id: text() }, Weaken),
            (Request::SetRememberPolicy { enabled: false }, Mutate),
            (Request::SetRememberPolicy { enabled: true }, Weaken),
            (Request::RevokeRememberedDevice { id: text() }, Mutate),
            (
                Request::SetHostPrivacyPaused {
                    paused: false,
                    session_id: None,
                    pause: None,
                },
                Resume,
            ),
            (view_only(true), Mutate),
            (view_only(false), Weaken),
            (peer_policy(PeerInboundPolicy::Blocked), Weaken),
            (peer_policy(PeerInboundPolicy::Trusted), Weaken),
            (
                Request::SetPeerTagPolicy {
                    policy: Default::default(),
                },
                Weaken,
            ),
            (
                Request::SetPeerTagPolicy {
                    policy: tailnet_desk_protocol::PeerTagPolicy {
                        network: "example.test".into(),
                        dns_suffix: "example.ts.net".into(),
                        tags: vec!["tag:office".into()],
                        ..Default::default()
                    },
                },
                Weaken,
            ),
            (
                Request::SetDefaultInboundPolicy {
                    policy: DefaultInboundPolicy::AllowlistOnly,
                },
                Weaken,
            ),
            (
                Request::SetDefaultInboundPolicy {
                    policy: DefaultInboundPolicy::AllowAll,
                },
                Weaken,
            ),
        ] {
            assert_eq!(tailnet_desk_service::classify_request(&request), operation);
        }
    }

    const RFC_SECRET: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
    /// `RFC_CODE` is the OTP of this moment.
    const RFC_TIME: u64 = 1_111_111_109;
    const RFC_CODE: &str = "081804";

    /// A trusted peer is connected and may open the settings with an OTP.
    fn only_otp(otp: &str) -> Entered<'_> {
        Entered {
            otp: Some(otp),
            ..Entered::default()
        }
    }

    fn otp_protected(name: &str) -> (std::path::PathBuf, HostStore, AppState) {
        let dir = std::env::temp_dir().join(format!("tnd-{name}-{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = HostStore::for_dir(dir.clone(), false);
        store.import_secret(RFC_SECRET).unwrap();
        let mut session = crate::transport::test_session();
        session.info.state = "connected".into();
        session.host_auth_mode = Some(tailnet_desk_protocol::AuthMode::UnattendedPin);
        let peer = session.peer.get_or_insert_with(crate::transport::test_peer);
        let network = peer.tailnet_name.clone();
        store
            .set_peer_inbound_policy(
                &network,
                &session.info.peer_id,
                "pc",
                "100.65.2.3",
                tailnet_desk_protocol::PeerInboundPolicy::Trusted,
            )
            .unwrap();
        store
            .save_settings_protection(
                0,
                RemoteSettingsAccess::TrustedWithOtp,
                LocalSettingsAuth::Off,
                false,
            )
            .unwrap();
        let state = AppState::default();
        state.lock().unwrap().incoming = Some(session);
        (dir, store, state)
    }

    #[test]
    fn the_in_app_gate_lets_a_paused_owner_change_settings_but_not_the_peer() {
        let (dir, store, state) = otp_protected("in-app-gate");
        let access = InAppSettingsAccess::new();
        let mutate = |store| access.check(&state, store, SettingsOperation::Mutate);
        // The peer that is connected has not given its OTP.
        assert_eq!(mutate(Some(&store)).unwrap_err(), SETTINGS_AUTH_REQUIRED);
        // Whoever pauses is at this PC, and can resume again.
        edit(&state, |info| info.privacy_paused = true);
        mutate(Some(&store)).unwrap();
        // Nothing is known about the protection.
        assert!(mutate(None).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn edit(state: &AppState, change: impl FnOnce(&mut crate::state::SessionInfoDto)) {
        change(&mut state.lock().unwrap().incoming.as_mut().unwrap().info);
    }

    #[test]
    fn wrong_attempts_at_this_pc_and_by_the_peer_count_apart() {
        let (dir, store, state) = otp_protected("limits");
        let access = InAppSettingsAccess::new();
        let log = std::cell::RefCell::new(Vec::new());
        let try_otp = |code: &str| {
            access
                .unlock_at(
                    &state,
                    Some(&store),
                    RFC_TIME,
                    only_otp(code),
                    &|_, event, peer, by| {
                        let peer = peer.map(|(id, name, ip)| format!("{id} {name} {ip}"));
                        log.borrow_mut().push((event, peer, by));
                    },
                )
                .map(drop)
        };
        let wrong = || Err(SETTINGS_INVALID_OTP.to_owned());
        let limited = || Err(SETTINGS_RATE_LIMITED.to_owned());
        for _ in 0..5 {
            assert_eq!(try_otp("000000"), wrong());
        }
        assert_eq!(try_otp(RFC_CODE), limited());

        // The person at this PC pauses sharing. The peer is no longer trusted with the
        // settings, so an OTP is asked for here too.
        edit(&state, |s| (s.view_only, s.privacy_paused) = (true, true));
        assert_eq!(try_otp("000000"), wrong());
        assert_eq!(try_otp(RFC_CODE), Ok(()));
        // The log names the peer, but only for its own attempts.
        let peer = state.lock().unwrap().incoming.as_ref().map(|s| {
            let (id, name, ip) = peer_of(&s.info);
            format!("{id} {name} {ip}")
        });
        assert_eq!(log.borrow()[4], ("settingsUnlockDenied", peer, "remote"));
        assert_eq!(
            log.borrow()[5..],
            [
                ("settingsUnlockDenied", None, "local"),
                ("settingsUnlockOk", None, "local")
            ]
        );

        // That success gives the peer no new attempts.
        edit(&state, |s| (s.view_only, s.privacy_paused) = (false, false));
        assert_eq!(try_otp("000000"), limited());

        // The person at this PC has a limit as well, and the peer cannot use it up.
        edit(&state, |s| (s.view_only, s.privacy_paused) = (true, true));
        access.invalidate_leases();
        for _ in 0..5 {
            assert_eq!(try_otp("000000"), wrong());
        }
        assert_eq!(try_otp("000000"), limited());
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn lease(paused: bool, now: Instant) -> InAppRemoteLease {
        InAppRemoteLease {
            binding: binding(paused),
            factors: PIN,
            verified: now,
            last_used: now,
        }
    }

    #[test]
    fn a_refused_setting_is_logged_with_the_peer_that_is_connected() {
        let log = std::cell::RefCell::new(Vec::new());
        let refuse = |state: &AppState| {
            remote_refusal(state, &|bucket, event, peer, detail| {
                let peer = peer.map(|(id, _, ip)| format!("{id} {ip}"));
                log.borrow_mut().push((bucket, event, peer, detail));
            });
            std::mem::take(&mut *log.borrow_mut())
        };
        let state = AppState::default();
        assert!(refuse(&state).is_empty(), "nobody is connected");
        let mut session = crate::transport::test_session();
        session.info.state = "connected".into();
        let peer = format!("{} {}", session.info.peer_id, session.info.peer_ip);
        state.lock().unwrap().incoming = Some(session);
        assert_eq!(
            refuse(&state),
            [(
                SecurityLogBucket::Alert,
                "settingsBlockedRemote",
                Some(peer),
                ""
            )]
        );
        edit(&state, |s| s.privacy_paused = true);
        assert!(refuse(&state).is_empty(), "it was someone at this PC");
    }

    #[test]
    fn an_otp_may_be_typed_in_groups() {
        for code in ["081 804", " 081-804 "] {
            let (dir, store, state) = otp_protected("groups");
            let done = state.settings_access.unlock_at(
                &state,
                Some(&store),
                RFC_TIME,
                only_otp(code),
                &|_, _, _, _| (),
            );
            assert!(done.is_ok_and(|access| access.lease_active), "{code}");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_busy_otp_file_is_not_damage() {
        use std::os::windows::fs::OpenOptionsExt;
        let (dir, store, state) = otp_protected("busy");
        let access = &state.settings_access;
        let unlock = || {
            access
                .unlock_at(
                    &state,
                    Some(&store),
                    RFC_TIME,
                    only_otp(RFC_CODE),
                    &|_, _, _, _| (),
                )
                .map(drop)
        };
        // Another program lets it be read, but not replaced to use up the code.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(dir.join("totp-otc.bin"))
            .unwrap();
        assert_eq!(unlock(), Err(host::bridge::FILE_IN_USE.to_owned()));
        assert!(!access.snapshot_of(&state, Some(&store)).lease_active);
        drop(held);
        assert_eq!(unlock(), Ok(()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_policy_that_cannot_be_read_is_not_compared_with_the_new_one() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!(
            "tnd-protection-change-{:032x}",
            rand::random::<u128>()
        ));
        let store = HostStore::for_dir(dir.clone(), false);
        let default = SettingsProtectionPolicy::default().remote;
        let all = [
            RemoteSettingsAccess::AllowAll,
            RemoteSettingsAccess::TrustedOnly,
            RemoteSettingsAccess::PausedOrLocalOnly,
        ];
        let strict = RemoteSettingsAccess::PausedOrLocalOnly;
        store
            .save_settings_protection(0, strict, LocalSettingsAuth::Off, false)
            .unwrap();
        let change = |remote| protection_change(&store, remote);
        assert_eq!(change(default), Ok(SettingsOperation::Weaken));
        assert_eq!(change(strict), Ok(SettingsOperation::Mutate));
        let file = dir.join("totp-otc.bin");
        let mut open = std::fs::OpenOptions::new();
        let held = open.read(true).share_mode(0).open(&file).unwrap();
        for remote in all {
            assert_eq!(change(remote), Err(host::bridge::FILE_IN_USE.into()));
        }
        drop(held);
        std::fs::write(&file, b"damaged").unwrap();
        for remote in all {
            assert_eq!(change(remote), Err(SETTINGS_RECOVERY_REQUIRED.into()));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn settings_windows_distinguish_conflict_from_file_in_use_and_retry() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let dir = std::env::temp_dir().join(format!(
            "tnd-protection-retry-{:032x}",
            rand::random::<u128>()
        ));
        let open = || HostStore::for_dir(dir.clone(), false);
        let policy = |store: &HostStore| store.settings_enforcement().unwrap().policy;
        let save = |store: &HostStore, shown: SettingsProtectionPolicy, remote| {
            store
                .save_settings_protection(shown.revision, remote, shown.local, false)
                .map_err(map_store_err)
        };
        let first = open();
        let second = open();
        let (a, b) = (policy(&first), policy(&second));
        let strict = RemoteSettingsAccess::PausedOrLocalOnly;
        let trusted = RemoteSettingsAccess::TrustedOnly;
        let (saved, changed) = save(&first, a, strict).unwrap();
        assert!(changed);
        assert_eq!(
            save(&second, b, trusted).unwrap_err(),
            SETTINGS_REVISION_CONFLICT
        );
        let refreshed = policy(&second);
        assert_eq!(refreshed, saved);
        assert_eq!(refreshed.remote, strict);

        // Allow the comparison, then deny replacement. The revision is not consumed.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .open(dir.join("totp-otc.bin"))
            .unwrap();
        // A stale write fails before replacement, even with the same handle held.
        assert_eq!(
            save(&second, b, trusted).unwrap_err(),
            SETTINGS_REVISION_CONFLICT
        );
        assert_eq!(
            save(&second, refreshed, trusted).unwrap_err(),
            host::bridge::FILE_IN_USE
        );
        drop(held);
        assert_eq!(policy(&first), saved);
        let (retried, changed) = save(&second, refreshed, trusted).unwrap();
        assert!(changed);
        assert_eq!(retried.revision, saved.revision + 1);
        assert_eq!(retried.remote, trusted);
        drop((first, second));
        assert_eq!(policy(&open()), retried);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn devices_that_a_recovery_could_not_reset_are_reset_before_the_next_start() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir =
            std::env::temp_dir().join(format!("tnd-recover-app-{:032x}", rand::random::<u128>()));
        let store = HostStore::for_dir(dir.clone(), false);
        store.set_remember_policy(true).unwrap();
        let devices = dir.join("remembered-host.bin");
        let before = std::fs::read(&devices).unwrap();
        let state = AppState::default();
        let recover = || recover_in_app(&state, true, || Ok(store.clone())).unwrap();
        let pending = || state.pending_device_reset.load(Ordering::Acquire);

        // The store cannot be opened: only this process knows of the reset.
        let failed = recover_in_app(&state, true, || Err("unavailable".into()));
        assert!(failed.unwrap().is_none() && pending());

        // The list is busy. A note on the disk outlasts this process.
        let mut open = std::fs::OpenOptions::new();
        let held = open.read(true).share_mode(1).open(&devices).unwrap();
        assert!(recover().is_some() && !pending());
        assert!(store.device_reset_pending().unwrap());
        drop(held);
        assert_eq!(std::fs::read(&devices).unwrap(), before);
        store.finish_device_reset().unwrap();
        assert_ne!(std::fs::read(&devices).unwrap(), before);

        // Normally there is nothing left to do.
        assert!(recover().is_some() && !pending());
        assert!(!store.device_reset_pending().unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_unlock_while_paused_does_not_come_back_with_the_next_pause() {
        let (dir, store, state) = otp_protected("pauses");
        edit(&state, |s| s.view_only = true);
        let pause = |paused| {
            host::privacy::switch_local(&state, Some(paused), None).unwrap();
        };
        let access = &state.settings_access;
        let unlocked = || access.snapshot_of(&state, Some(&store)).lease_active;
        pause(true);
        access
            .unlock_at(
                &state,
                Some(&store),
                RFC_TIME,
                only_otp(RFC_CODE),
                &|_, _, _, _| (),
            )
            .unwrap();
        assert!(unlocked());
        pause(true);
        assert!(unlocked(), "it was paused all along");

        // Nothing looks at the unlock in between, which would end it as well.
        pause(false);
        pause(true);
        assert!(!unlocked());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_unlock_that_waited_for_the_end_of_the_pause_is_void() {
        let (dir, store, state) = otp_protected("waited");
        let access = &state.settings_access;
        let unlock = || {
            access.unlock_at(
                &state,
                Some(&store),
                RFC_TIME,
                only_otp(RFC_CODE),
                &|_, _, _, _| (),
            )
        };
        let pause = |paused| {
            host::privacy::switch_local(&state, Some(paused), None).unwrap();
        };
        pause(true);
        // Another one is being checked.
        let other = access.unlock_serial.lock().unwrap();
        std::thread::scope(|scope| {
            let waits = scope.spawn(unlock);
            let start = Instant::now();
            while access.begun.load(Ordering::Acquire) == 0 {
                assert!(start.elapsed() < Duration::from_secs(20), "it waits first");
                std::thread::yield_now();
            }
            pause(false);
            drop(other);
            let done = waits.join().unwrap();
            assert_eq!(done.err().unwrap(), host::bridge::STATE_CHANGED);
        });
        assert!(!access.snapshot_of(&state, Some(&store)).lease_active);
        // The one-time code is still good for a new request.
        assert!(unlock().unwrap().lease_active);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_unlock_counts_only_for_the_pause_that_the_page_showed() {
        let (dir, store, state) = otp_protected("shown");
        let access = &state.settings_access;
        // A wrong code, so whatever is not void is counted.
        let unlock = |pause| {
            let log = std::cell::Cell::new(false);
            let entered = Entered {
                pause,
                ..only_otp("000000")
            };
            let audit: Audit = &|_, _, _, _| log.set(true);
            let done = access.unlock_at(&state, Some(&store), RFC_TIME, entered, audit);
            (done.err().unwrap_or_default(), log.get())
        };
        let pause = |paused| {
            let now = host::privacy::switch_local(&state, Some(paused), None).unwrap();
            now.unwrap().pause
        };
        let void = (host::bridge::STATE_CHANGED.to_owned(), false);
        let checked = (SETTINGS_INVALID_OTP.to_owned(), true);
        edit(&state, |s| s.view_only = true);
        let first = pause(true);
        assert_eq!(unlock(first), checked);
        pause(false);
        assert_eq!(unlock(first), void, "it is over");
        let second = pause(true);
        assert_eq!(unlock(first), void, "it is another one");
        assert_eq!(unlock(second), checked);
        assert_eq!(unlock(None), checked);
        edit(&state, |s| s.state = "reconnecting".into());
        assert_eq!(
            unlock(second),
            checked,
            "the pause goes on without the viewer"
        );
        assert_eq!(unlock(first), void);
        state.lock().unwrap().incoming = None;
        assert_eq!(unlock(second), void, "the viewer has left");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resuming_needs_no_proof_and_gives_the_viewer_no_settings() {
        use RemoteSettingsAccess::{AllowAll, PausedOrLocalOnly, TrustedOnly, TrustedWithOtp};
        // Only the service can lock the settings for the user at this PC as well.
        for remote in [AllowAll, TrustedOnly, TrustedWithOtp, PausedOrLocalOnly] {
            let row = format!("{remote:?}");
            let (dir, store, state) = otp_protected("resume");
            let revision = store.settings_enforcement().unwrap().policy.revision;
            store
                .save_settings_protection(revision, remote, LocalSettingsAuth::Off, false)
                .unwrap();
            let access = &state.settings_access;
            let change = || access.check(&state, Some(&store), SettingsOperation::Mutate);
            let before = change();
            host::privacy::switch_local(&state, Some(true), None).unwrap();
            change().unwrap();
            access
                .unlock_at(
                    &state,
                    Some(&store),
                    RFC_TIME,
                    only_otp(RFC_CODE),
                    &|_, _, _, _| (),
                )
                .unwrap();
            change().unwrap();
            let (id, later) = {
                let inner = state.lock().unwrap();
                let s = inner.incoming.as_ref().unwrap();
                (s.info.session_id.clone(), host::privacy::later(s))
            };
            let resumed = host::privacy::resume(&state, (&id, later)).unwrap();
            assert!(!resumed.unwrap().privacy_paused, "{row}");
            assert_eq!(change(), before, "{row}");
            // Nor is anything open once the viewer has left.
            state.lock().unwrap().incoming = None;
            let left = access.snapshot_of(&state, Some(&store));
            assert!(!left.lease_active, "{row}");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn an_unlock_while_paused_expires_like_the_one_of_the_service() {
        let start = Instant::now();
        let after = |minutes: u64| start + Duration::from_secs(minutes * 60 + 1);
        let mut paused = lease(true, start);
        let proven = |lease: &InAppRemoteLease, now| {
            lease_factors(Some(lease), &lease.binding, now).is_some()
        };
        assert!(proven(&paused, after(4)));
        assert!(!proven(&paused, after(5)), "not used for five minutes");
        paused.last_used = after(29);
        assert!(proven(&paused, after(29)));
        assert!(!proven(&paused, after(30)), "used, but proven too long ago");
        // The unlock of the peer lasts as long as its session.
        assert!(proven(&lease(false, start), after(60)));
    }

    #[test]
    fn a_pin_entered_while_paused_unlocks_weakening_until_resumed() {
        let now = Instant::now();
        let lease = lease(true, now);
        let policy = SettingsProtectionPolicy {
            remote: RemoteSettingsAccess::TrustedOnly,
            ..Default::default()
        };
        let gate = |factors| {
            evaluate_settings_gate(
                &policy,
                &SettingsGateContext {
                    support: SettingsProtectionSupport::Supported,
                    session: SettingsSessionMode::Paused {
                        trusted_eligible: false,
                    },
                    configured_factors: PIN,
                    lease_factors: factors,
                    ..Default::default()
                },
                SettingsOperation::Weaken,
            )
        };
        assert!(!gate(RequiredFactors::NONE).is_allowed());
        let proven = lease_factors(Some(&lease), &binding(true), now).unwrap();
        assert!(gate(proven).is_allowed());
        assert!(lease_factors(Some(&lease), &binding(false), now).is_none());
    }

    #[test]
    fn a_lease_ends_when_anything_it_is_bound_to_changes() {
        let now = Instant::now();
        let lease = lease(false, now);
        assert_eq!(lease_factors(Some(&lease), &binding(false), now), Some(PIN));
        for change in [
            (|b: &mut LeaseBinding| b.session_id = "sess-2".into()) as fn(&mut LeaseBinding),
            |b| b.peer_id = "peer-2".into(),
            |b| b.network = Some("tailnet-2".into()),
            |b| b.network = None,
            |b| b.pin_gen += 1,
            |b| b.secret_gen += 1,
            |b| b.policy_rev += 1,
        ] {
            let mut other = binding(false);
            change(&mut other);
            assert!(lease_factors(Some(&lease), &other, now).is_none());
        }
        assert!(lease_factors(None, &binding(false), now).is_none());
    }

    #[test]
    fn only_damage_asks_for_recovery() {
        for busy in [ServiceError::Win32, ServiceError::NotNow] {
            let busy = busy("sharing violation".into());
            let context = unreadable_context(Some(&busy));
            assert_eq!(context.support, SettingsProtectionSupport::Unavailable);
            assert!(!context.store_corrupted);
            assert_eq!(store_failure(busy), SETTINGS_UNAVAILABLE);
        }
        assert!(
            unreadable_context(Some(&ServiceError::AccessDenied("bad".into()))).store_corrupted
        );
        assert!(!unreadable_context(None).store_corrupted);
    }

    #[test]
    fn a_change_the_helper_made_is_not_reported_as_failed() {
        let answer = |revision| {
            Ok(Some(Response::SettingsAccessResponse {
                access: SettingsAccessSnapshot {
                    policy: SettingsProtectionPolicy {
                        revision,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            }))
        };
        let settle = |done: Result<(), &str>, answer| {
            after_elevation(done.map_err(str::to_owned), answer, |p| p.revision > 3)
                .map(|dto| dto.policy.revision)
        };
        let failed = |err: &str| Err(err.to_owned());
        assert_eq!(settle(Ok(()), answer(4)), Ok(4));
        assert_eq!(
            settle(Ok(()), answer(3)),
            failed(SETTINGS_REVISION_CONFLICT)
        );
        // The service stopped, or it is busy.
        for unread in [Ok(None), Err("pipe closed".into())] {
            assert_eq!(settle(Ok(()), unread), failed(SETTINGS_APPLIED_UNREAD));
        }
        // The helper hung after the service had made the change, or before.
        assert_eq!(settle(Err(SETTINGS_TIMEOUT), answer(4)), Ok(4));
        assert_eq!(
            settle(Err(SETTINGS_TIMEOUT), answer(3)),
            failed(SETTINGS_TIMEOUT)
        );
        assert_eq!(
            settle(Err(SETTINGS_TIMEOUT), Ok(None)),
            failed(SETTINGS_TIMEOUT)
        );
        // A refusal stays one, whatever the service shows.
        assert_eq!(
            settle(Err(SETTINGS_FAILED), answer(4)),
            failed(SETTINGS_FAILED)
        );
    }

    #[test]
    fn a_change_that_could_not_be_saved_does_not_blame_a_remote_session() {
        let denied = |reason: &str| map_store_err(ServiceError::AccessDenied(reason.into()));
        assert_eq!(denied("administrator required"), SETTINGS_FAILED);
        assert_eq!(
            denied("settings protection revision conflict"),
            SETTINGS_REVISION_CONFLICT
        );
        for busy in [ServiceError::Win32, ServiceError::NotNow] {
            let held = busy(tailnet_desk_service::STORED_FILE_IN_USE.into());
            assert_eq!(map_store_err(held), host::bridge::FILE_IN_USE);
            let busy = busy("sharing violation".into());
            assert_eq!(map_store_err(busy), SETTINGS_UNAVAILABLE);
        }
    }

    #[test]
    fn service_answers_are_judged_by_the_operation() {
        let locked = SettingsGateState::BlockedByRemote { can_pause: true };
        let answer = |mutate, weaken| {
            Ok(Some(Response::SettingsAccessResponse {
                access: SettingsAccessSnapshot {
                    support: SettingsProtectionSupport::Supported,
                    gate: SettingsGateState::Allowed,
                    mutate_gate: mutate,
                    weaken_gate: weaken,
                    ..Default::default()
                },
            }))
        };
        let allowed = Some(SettingsGateState::Allowed);
        assert!(
            service_gate_result(answer(allowed, Some(locked)), SettingsOperation::Mutate).is_ok()
        );
        assert_eq!(
            service_gate_result(answer(allowed, Some(locked)), SettingsOperation::Weaken),
            Err(SETTINGS_LOCKED.to_owned())
        );
        // A gate that the service did not send is not permission.
        assert!(service_gate_result(answer(None, None), SettingsOperation::Mutate).is_err());
        assert!(service_gate_result(answer(None, None), SettingsOperation::Weaken).is_err());
    }

    #[test]
    fn only_a_service_without_the_feature_is_let_through() {
        let op = SettingsOperation::Mutate;
        assert!(service_gate_result(Err(SETTINGS_UNSUPPORTED.into()), op).is_ok());
        assert!(service_gate_result(Err("pipe closed".into()), op).is_err());
        let other = Response::Ack {
            ok: true,
            detail: String::new(),
        };
        assert!(service_gate_result(Ok(Some(other)), op).is_err());
    }

    #[test]
    fn reconnecting_session_remains_gated_in_app_while_safety_stays_allowed() {
        let (dir, store, state) = otp_protected("reconnecting-in-app");
        let access = &state.settings_access;
        // Put the incoming session into the 30s reconnect grace window (unpaused).
        edit(&state, |s| {
            s.state = "reconnecting".into();
            s.privacy_paused = false;
        });

        // Under TrustedWithOtp (no login OTP), sensitive reads/mutations/weaken
        // require OTP and cannot fall back to Local / Allowed.
        assert_eq!(
            access
                .check(&state, Some(&store), SettingsOperation::SensitiveRead)
                .unwrap_err(),
            SETTINGS_AUTH_REQUIRED
        );
        assert_eq!(
            access
                .check(&state, Some(&store), SettingsOperation::Weaken)
                .unwrap_err(),
            SETTINGS_AUTH_REQUIRED
        );
        // Safety operations (Disconnect / Pause) remain immediately allowed.
        assert!(access
            .check(&state, Some(&store), SettingsOperation::Safety)
            .is_ok());

        // Refusals during "reconnecting" are logged against the active peer.
        let logged = std::cell::Cell::new(false);
        remote_refusal(&state, &|_, event, peer, _| {
            if event == "settingsBlockedRemote" && peer.is_some() {
                logged.set(true);
            }
        });
        assert!(logged.get());

        // Under PausedOrLocalOnly, even unlock is blocked while reconnecting unpaused.
        let rev = store.settings_enforcement().unwrap().policy.revision;
        store
            .save_settings_protection(
                rev,
                RemoteSettingsAccess::PausedOrLocalOnly,
                LocalSettingsAuth::Off,
                false,
            )
            .unwrap();
        assert_eq!(
            access
                .check(&state, Some(&store), SettingsOperation::Mutate)
                .unwrap_err(),
            SETTINGS_LOCKED
        );
        assert_eq!(
            access
                .unlock_at(
                    &state,
                    Some(&store),
                    RFC_TIME,
                    only_otp(RFC_CODE),
                    &|_, _, _, _| ()
                )
                .unwrap_err(),
            SETTINGS_LOCKED
        );
        assert!(access
            .check(&state, Some(&store), SettingsOperation::Safety)
            .is_ok());

        // Pausing immediately allows the local user to make non-weakening changes.
        edit(&state, |s| s.privacy_paused = true);
        assert!(access
            .check(&state, Some(&store), SettingsOperation::Mutate)
            .is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unlock_pin_and_totp_unifies_error_without_consuming_otp_on_wrong_pin() {
        let (dir, store, state) = otp_protected("in-app-unified-cred");
        {
            let mut inner = state.lock().unwrap();
            inner.credential = Some((
                crate::state::Scope {
                    ip: std::net::Ipv4Addr::new(100, 65, 2, 1),
                    network: "tailnet-1".into(),
                    self_peer_id: None,
                    name: "host".into(),
                },
                std::sync::Arc::new(
                    tailnet_desk_tailnet::PinCredential::from_pin("849271").unwrap(),
                ),
            ));
        }
        // Paused untrusted session with both PIN + TOTP configured requires BOTH factors.
        edit(&state, |s| {
            s.view_only = true;
            s.privacy_paused = true;
        });
        let access = &state.settings_access;
        let attempt = |pin: Option<&str>, otp: Option<&str>| {
            access.unlock_at(
                &state,
                Some(&store),
                RFC_TIME,
                Entered {
                    pause: None,
                    pin,
                    otp,
                },
                &|_, _, _, _| (),
            )
        };

        // Wrong PIN + valid OTP returns unified error AND does not burn the OTP slot.
        let wrong_pin = attempt(Some("000000"), Some(RFC_CODE)).unwrap_err();
        let wrong_otp = attempt(Some("849271"), Some("000000")).unwrap_err();
        let bad_otp_fmt = attempt(Some("849271"), Some("abc")).unwrap_err();
        assert_eq!(wrong_pin, SETTINGS_INVALID_CREDENTIALS);
        assert_eq!(wrong_otp, wrong_pin);
        assert_eq!(bad_otp_fmt, wrong_pin);

        // The valid OTP from the first attempt is still accepted with the right PIN.
        assert!(
            attempt(Some("849271"), Some(RFC_CODE))
                .unwrap()
                .lease_active
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stale_withdrawn_during_unlock_aborts_without_resetting_rate_limiter_or_minting_lease() {
        let (dir, store, state) = otp_protected("stale-withdrawn");
        let access = &state.settings_access;
        let ok_logged = std::cell::Cell::new(false);
        let audit: Audit = &|_, event, _, _| {
            if event == "settingsUnlockOk" {
                ok_logged.set(true);
            }
        };

        // Accumulate 4 failures (one short of the 5-attempt lockout threshold).
        for _ in 0..4 {
            assert_eq!(
                access
                    .unlock_at(&state, Some(&store), RFC_TIME, only_otp("000000"), audit)
                    .unwrap_err(),
                SETTINGS_INVALID_OTP
            );
        }

        // Valid OTP, but leases are withdrawn during verification.
        let err = access
            .unlock_with(
                &state,
                Some(&store),
                RFC_TIME,
                only_otp(RFC_CODE),
                audit,
                || {
                    access.invalidate_leases();
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(err, host::bridge::STATE_CHANGED);
        assert!(!access.has_lease());
        assert!(!ok_logged.get());

        // Rate limiter must NOT have been reset: one more wrong attempt reaches 5 and locks out.
        assert_eq!(
            access
                .unlock_at(&state, Some(&store), RFC_TIME, only_otp("000000"), audit)
                .unwrap_err(),
            SETTINGS_INVALID_OTP
        );
        assert_eq!(
            access
                .unlock_at(&state, Some(&store), RFC_TIME, only_otp("000000"), audit)
                .unwrap_err(),
            SETTINGS_RATE_LIMITED
        );
        std::fs::remove_dir_all(dir).unwrap();

        // Also verify when the active session disappears mid-unlock (withdrawn + session cleared).
        let (dir, store, state) = otp_protected("stale-withdrawn-session-gone");
        let access = &state.settings_access;
        let ok_logged = std::cell::Cell::new(false);
        let audit: Audit = &|_, event, _, _| {
            if event == "settingsUnlockOk" {
                ok_logged.set(true);
            }
        };
        for _ in 0..4 {
            assert_eq!(
                access
                    .unlock_at(&state, Some(&store), RFC_TIME, only_otp("000000"), audit)
                    .unwrap_err(),
                SETTINGS_INVALID_OTP
            );
        }
        let saved_session = state
            .lock()
            .unwrap()
            .incoming
            .as_ref()
            .unwrap()
            .info
            .clone();
        let err = access
            .unlock_with(
                &state,
                Some(&store),
                RFC_TIME,
                only_otp(RFC_CODE),
                audit,
                || {
                    access.invalidate_leases();
                    state.lock().unwrap().incoming = None;
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(err, host::bridge::STATE_CHANGED);
        assert!(!access.has_lease());
        assert!(!ok_logged.get());
        // Restore a session for the same peer and verify the rate limiter was not reset.
        let mut restored = crate::transport::test_session();
        restored.info = saved_session;
        restored.host_auth_mode = Some(tailnet_desk_protocol::AuthMode::UnattendedPin);
        restored.peer = Some(crate::transport::test_peer());
        state.lock().unwrap().incoming = Some(restored);
        assert_eq!(
            access
                .unlock_at(&state, Some(&store), RFC_TIME, only_otp("000000"), audit)
                .unwrap_err(),
            SETTINGS_INVALID_OTP
        );
        assert_eq!(
            access
                .unlock_at(&state, Some(&store), RFC_TIME, only_otp("000000"), audit)
                .unwrap_err(),
            SETTINGS_RATE_LIMITED
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stale_secret_gen_or_policy_revision_during_unlock_aborts_without_resetting_rate_limiter() {
        // Case 1: TOTP secret rotates (`secret_gen` bumps) during unlock verification.
        {
            let (dir, store, state) = otp_protected("stale-secret-gen");
            let access = &state.settings_access;
            let ok_logged = std::cell::Cell::new(false);
            let audit: Audit = &|_, event, _, _| {
                if event == "settingsUnlockOk" {
                    ok_logged.set(true);
                }
            };
            for _ in 0..4 {
                assert_eq!(
                    access
                        .unlock_at(&state, Some(&store), RFC_TIME, only_otp("000000"), audit)
                        .unwrap_err(),
                    SETTINGS_INVALID_OTP
                );
            }
            let err = access
                .unlock_with(
                    &state,
                    Some(&store),
                    RFC_TIME,
                    only_otp(RFC_CODE),
                    audit,
                    || {
                        let before = store.settings_enforcement().unwrap().secret_gen;
                        store.generate_secret().unwrap();
                        assert!(store.settings_enforcement().unwrap().secret_gen > before);
                        Ok(())
                    },
                )
                .unwrap_err();
            assert_eq!(err, host::bridge::STATE_CHANGED);
            assert!(!access.has_lease());
            assert!(!ok_logged.get());
            assert_eq!(
                access
                    .unlock_at(&state, Some(&store), RFC_TIME, only_otp("000000"), audit)
                    .unwrap_err(),
                SETTINGS_INVALID_OTP
            );
            assert_eq!(
                access
                    .unlock_at(&state, Some(&store), RFC_TIME, only_otp("000000"), audit)
                    .unwrap_err(),
                SETTINGS_RATE_LIMITED
            );
            std::fs::remove_dir_all(dir).unwrap();
        }

        // Case 2: Settings protection policy revision bumps during unlock verification.
        {
            let (dir, store, state) = otp_protected("stale-policy-rev");
            let access = &state.settings_access;
            let ok_logged = std::cell::Cell::new(false);
            let audit: Audit = &|_, event, _, _| {
                if event == "settingsUnlockOk" {
                    ok_logged.set(true);
                }
            };
            for _ in 0..4 {
                assert_eq!(
                    access
                        .unlock_at(&state, Some(&store), RFC_TIME, only_otp("000000"), audit)
                        .unwrap_err(),
                    SETTINGS_INVALID_OTP
                );
            }
            let rev = store.settings_enforcement().unwrap().policy.revision;
            let err = access
                .unlock_with(
                    &state,
                    Some(&store),
                    RFC_TIME,
                    only_otp(RFC_CODE),
                    audit,
                    || {
                        store
                            .save_settings_protection(
                                rev,
                                RemoteSettingsAccess::TrustedOnly,
                                LocalSettingsAuth::Off,
                                false,
                            )
                            .unwrap();
                        Ok(())
                    },
                )
                .unwrap_err();
            assert_eq!(err, host::bridge::STATE_CHANGED);
            assert!(!access.has_lease());
            assert!(!ok_logged.get());
            // Switch policy back to TrustedWithOtp so the next attempts hit the remote limiter.
            let rev2 = store.settings_enforcement().unwrap().policy.revision;
            store
                .save_settings_protection(
                    rev2,
                    RemoteSettingsAccess::TrustedWithOtp,
                    LocalSettingsAuth::Off,
                    false,
                )
                .unwrap();
            assert_eq!(
                access
                    .unlock_at(&state, Some(&store), RFC_TIME, only_otp("000000"), audit)
                    .unwrap_err(),
                SETTINGS_INVALID_OTP
            );
            assert_eq!(
                access
                    .unlock_at(&state, Some(&store), RFC_TIME, only_otp("000000"), audit)
                    .unwrap_err(),
                SETTINGS_RATE_LIMITED
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}
