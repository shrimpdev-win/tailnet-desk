//! Security settings, audit trail and unattended credentials of the in-app
//! fallback host. A running service owns all of these itself, so everything
//! here only reads and writes the per-user store beside the app preferences.
use super::bridge::options::HostOption;
use crate::{commands, device_access::local_store, state::*};
use std::{
    collections::HashMap,
    future::Future,
    sync::{atomic::Ordering, Mutex},
    time::{Duration, Instant},
};
use tailnet_desk_protocol::{
    AuthMode, DesktopKind, DeviceAccess, DiagSummary, OneTimeCodeIssued, OneTimeCodeSummary,
    SecurityLogBucket, SecurityLogEntry, ServiceHostOptions, TotpStatus, UnattendedAuthMode,
};
use tailnet_desk_service::{query_active_input_desktop, HostStore, ServiceError};
use tailnet_desk_tailnet::{AuthRateLimiter, VerifiedPeer};
use tauri::{AppHandle, Manager};
use windows::Win32::System::Shutdown::LockWorkStation;
use zeroize::Zeroizing;

pub(crate) const UNAVAILABLE: &str =
    "[td:host.securityUnavailable] Host security settings unavailable";
pub(crate) const TOTP_INVALID: &str = "[td:totp.invalidCode] OTP code does not match";
pub(crate) const TOTP_NOT_CONFIGURED: &str =
    "[td:totp.notConfigured] Set up OTP before requiring it";
pub(crate) const OTC_LIMIT: &str = "[td:otc.limit] Too many active one-time codes";
/// The codes that count belong to others, so this account cannot make room.
pub(crate) const OTC_LIMIT_OTHERS: &str =
    "[td:otc.limitOthers] Too many active one-time codes from other accounts";
pub(crate) const OTC_INVALID_TTL: &str = "[td:otc.invalidTtl] Unsupported one-time code lifetime";
pub(crate) const OTC_UNKNOWN: &str = "[td:otc.unknown] Unknown one-time code";
pub(crate) const DISARM_INVALID: &str = "[td:host.invalidDisarmTime] Choose a time in the future";

const ONE_TIME_CODE_TTLS: [u64; 3] = [30 * 60, 2 * 3600, 24 * 3600];
const MAX_ONE_TIME_CODES: usize = 5;
const MAX_DISARM_AHEAD_SECS: u64 = 30 * 86_400;
const ALERT_SPACING: Duration = Duration::from_secs(10);
const MAX_ALERT_KEYS: usize = 64;

/// A refused peer can retry as fast as the listener accepts, and every alert
/// rewrites the protected log. Write at most one per peer and event in each
/// interval, and none at all while more peers than this are being refused.
fn alert_due(peer_id: &str, event: &'static str) -> bool {
    type Recent = HashMap<(String, &'static str), Instant>;
    static RECENT: Mutex<Option<Recent>> = Mutex::new(None);
    let now = Instant::now();
    let mut guard = RECENT.lock().unwrap_or_else(|e| e.into_inner());
    let recent = guard.get_or_insert_with(HashMap::new);
    recent.retain(|_, at| now.duration_since(*at) < ALERT_SPACING);
    let key = (peer_id.to_owned(), event);
    if recent.len() >= MAX_ALERT_KEYS || recent.contains_key(&key) {
        return false;
    }
    recent.insert(key, now);
    true
}

/// Append one audit entry. `peer` is `(id, name, ip)` of a verified peer or of
/// the target of a local policy edit. Never pass a credential, a code, a client
/// label or a raw error: `event` and `detail` are fixed words.
pub(crate) fn audit(
    app: &AppHandle,
    bucket: SecurityLogBucket,
    event: &'static str,
    peer: Option<(&str, &str, &str)>,
    detail: &'static str,
) {
    audit_with_session(app, bucket, event, peer, detail, None);
}

fn audit_with_session(
    app: &AppHandle,
    bucket: SecurityLogBucket,
    event: &'static str,
    peer: Option<(&str, &str, &str)>,
    detail: &'static str,
    session_id: Option<&str>,
) {
    let id = peer.unwrap_or_default().0;
    if bucket == SecurityLogBucket::Alert && !alert_due(id, event) {
        return;
    }
    if let (Ok(store), Ok(now)) = (local_store(app), now_unix()) {
        append(&store, now, bucket, event, peer, detail, session_id);
    }
}

/// [`audit`] for an access event, for callers that hold the store already.
pub(crate) fn audit_access(
    store: &HostStore,
    event: &'static str,
    peer: Option<(&str, &str, &str)>,
    detail: &'static str,
) {
    if let Ok(now) = now_unix() {
        append(
            store,
            now,
            SecurityLogBucket::Access,
            event,
            peer,
            detail,
            None,
        );
    }
}

/// Log that in-app hosting was turned off at `at`. False if that could not be saved.
pub(crate) fn audit_stop(store: &HostStore, at: u64) -> bool {
    let bucket = SecurityLogBucket::Access;
    append(store, at, bucket, "hostDisabled", None, "", None)
}

fn append(
    store: &HostStore,
    ts_unix: u64,
    bucket: SecurityLogBucket,
    event: &'static str,
    peer: Option<(&str, &str, &str)>,
    detail: &'static str,
    session_id: Option<&str>,
) -> bool {
    let (id, name, ip) = peer.unwrap_or_default();
    let clean = |value: &str| {
        value
            .chars()
            .filter(|c| !c.is_control())
            .take(128)
            .collect::<String>()
    };
    let entry = SecurityLogEntry {
        id: 0,
        ts_unix,
        last_seen_unix: None,
        session_id: session_id.map(|s| clean(&s[..s.floor_char_boundary(128)])),
        bucket,
        event: event.into(),
        peer_id: clean(id),
        peer_name: clean(name),
        peer_ip: ip
            .parse::<std::net::Ipv4Addr>()
            .map(|v| v.to_string())
            .unwrap_or_default(),
        detail: detail.into(),
        count: 1,
    };
    let saved = store.append_security_log(entry).is_ok();
    if !saved {
        tracing::warn!(event, "could not save host security event");
    }
    saved
}

pub(crate) fn audit_peer(
    app: &AppHandle,
    bucket: SecurityLogBucket,
    event: &'static str,
    peer: &VerifiedPeer,
    detail: &'static str,
) {
    let ip = peer.tailscale_ip.to_string();
    audit(
        app,
        bucket,
        event,
        Some((&peer.peer_id, &peer.host_name, &ip)),
        detail,
    );
}

/// [`audit_peer`] for async callers: the protected log is written off the runtime.
pub(crate) fn record_peer(
    app: &AppHandle,
    bucket: SecurityLogBucket,
    event: &'static str,
    peer: &VerifiedPeer,
    detail: &'static str,
) {
    let (app, peer) = (app.clone(), peer.clone());
    tauri::async_runtime::spawn_blocking(move || audit_peer(&app, bucket, event, &peer, detail));
}

pub(crate) fn record_session(
    app: &AppHandle,
    event: &'static str,
    peer: &VerifiedPeer,
    session_id: &str,
    view_only: bool,
) {
    let (app, peer, id) = (app.clone(), peer.clone(), session_id.to_owned());
    tauri::async_runtime::spawn_blocking(move || {
        let ip = peer.tailscale_ip.to_string();
        audit_with_session(
            &app,
            SecurityLogBucket::Access,
            event,
            Some((&peer.peer_id, &peer.host_name, &ip)),
            access_label(view_only),
            Some(&id),
        );
    });
}

/// [`audit`] for async callers, for an event that concerns no peer.
pub(crate) fn record(app: &AppHandle, event: &'static str, detail: &'static str) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        audit(&app, SecurityLogBucket::Access, event, None, detail)
    });
}

/// What a session or a one-time code permits, in the words the service logs.
pub(crate) fn access_label(view_only: bool) -> &'static str {
    if view_only {
        "viewOnly"
    } else {
        "control"
    }
}

pub(crate) fn mode_label(mode: AuthMode) -> &'static str {
    match mode {
        AuthMode::HostApprovalPopup => "approval",
        AuthMode::UnattendedPin => "pin",
        AuthMode::SessionResume => "resume",
        AuthMode::RememberedDevice => "rememberedDevice",
        AuthMode::TotpOnly => "totp",
        AuthMode::OneTimeCode => "oneTimeCode",
    }
}

fn unattended_label(mode: UnattendedAuthMode) -> &'static str {
    match mode {
        UnattendedAuthMode::PinOnly => "pinOnly",
        UnattendedAuthMode::TotpOnly => "totpOnly",
        UnattendedAuthMode::PinAndTotp => "pinAndTotp",
    }
}

/// Reload what the host card shows from the per-user store.
pub(crate) fn refresh(app: &AppHandle) -> R<()> {
    refresh_from(&local_store(app)?, &app.state::<AppState>())
}

pub(crate) fn refresh_from(store: &HostStore, state: &AppState) -> R<()> {
    let sign_in = refresh_sign_in(store, state);
    refresh_options(store, state)?.map_err(|_| UNAVAILABLE)?;
    sign_in
}

/// The error inside is why the settings cannot be read.
pub(crate) fn refresh_options(store: &HostStore, state: &AppState) -> R<Result<(), ServiceError>> {
    let options = store.load_config().map(|config| config.options);
    let mut inner = state.lock()?;
    let local = &mut inner.local_security;
    Ok(match options {
        Ok(options) => {
            apply_options(local, &options);
            Ok(())
        }
        Err(err) => {
            // Unreadable settings must not silently drop a protection. A disarm time that
            // is known already stays, and the caller learns that there may be another one.
            local.auto_lock_on_disconnect = true;
            local.allow_ghost_pointer = false;
            Err(err)
        }
    })
}

/// The part of [`refresh`] that a change of the sign-in methods needs. What is only busy is
/// neither "no OTP" nor "no codes", so what was known before stays.
fn refresh_sign_in(store: &HostStore, state: &AppState) -> R<()> {
    let now = now_unix()?;
    let totp_status = match store.totp_status() {
        Err(err) if err.is_not_now() => return Err(UNAVAILABLE.into()),
        status => status.ok(),
    };
    let expiries = match store.list_active_codes(now) {
        Err(err) if err.is_not_now() => return Err(UNAVAILABLE.into()),
        codes => codes
            .map(|codes| codes.iter().map(|code| code.expires_at_unix).collect())
            .unwrap_or_default(),
    };
    let mut inner = state.lock()?;
    inner.local_security.totp_status = totp_status;
    inner.local_security.one_time_code_expiries = expiries;
    Ok(())
}

/// Shows a change of the sign-in methods that was saved. If that cannot be read now, it is
/// read again until it can be, and the caller learns that the page still shows the old state.
fn show_sign_in(app: &AppHandle, store: &HostStore) -> R<()> {
    let refreshed = refresh_sign_in(store, &app.state::<AppState>());
    if refreshed.is_err() {
        tauri::async_runtime::spawn(load_at_start(app.clone()));
    }
    commands::host_changed(app);
    refreshed
}

fn apply_options(local: &mut LocalHostSecurity, options: &ServiceHostOptions) {
    local.auto_lock_on_disconnect = options.auto_lock_on_disconnect;
    local.host_disarm_at_unix = options.host_disarm_at_unix;
    local.allow_ghost_pointer = options.allow_ghost_pointer;
}

/// Failed reads at startup before the owner is told.
const LOAD_ALERT_AFTER: u32 = 5;

/// Load the saved settings when the app starts, then arm the disarm timer. Until
/// they can be read nobody knows whether a disarm time was set, so keep trying.
pub(crate) async fn load_at_start(app: AppHandle) {
    let load = || {
        let app = app.clone();
        crate::transport::blocking(move || {
            let state = app.state::<AppState>();
            let _gate = state.preferences_gate.lock().map_err(|_| UNAVAILABLE)?;
            refresh(&app)
        })
    };
    let state = app.state::<AppState>();
    let changed = || commands::host_changed(&app);
    let alert = || crate::report(&app, Err(UNAVAILABLE.into()));
    load_then_arm(&state, load, changed, alert, || arm_disarm(&app)).await;
}

async fn load_then_arm<F: Future<Output = R<()>>>(
    state: &AppState,
    load: impl Fn() -> F,
    changed: impl Fn(),
    alert: impl Fn(),
    arm: impl Fn(),
) {
    let failed = |failures| {
        // It can be known although something else could not be read.
        arm();
        if failures == 1 {
            tracing::warn!("host security settings unavailable");
            changed();
        }
        // A running service keeps its own settings.
        let local = || {
            let inner = state.lock();
            inner.is_ok_and(|inner| inner.service_host.is_none())
        };
        if failures == LOAD_ALERT_AFTER && local() {
            alert();
        }
    };
    until_loaded(load, failed).await;
    arm();
    changed();
}

async fn until_loaded<F: Future<Output = R<()>>>(load: impl Fn() -> F, failed: impl Fn(u32)) {
    let mut failures = 0u32;
    while load().await.is_err() {
        failures = failures.saturating_add(1);
        failed(failures);
        tokio::time::sleep(Duration::from_secs(failures.min(30).into())).await;
    }
}

// Callers hold `preferences_gate`, which serializes every read-modify-write.
pub(crate) fn save_options(
    store: &HostStore,
    state: &AppState,
    change: impl FnOnce(&mut ServiceHostOptions),
) -> R<()> {
    let mut config = store.load_config().map_err(|_| UNAVAILABLE)?;
    change(&mut config.options);
    store.save_config(&config).map_err(|_| UNAVAILABLE)?;
    // What was saved is known. Reading it back could only fail.
    apply_options(&mut state.lock()?.local_security, &config.options);
    Ok(())
}

/// What the log says about an option that has this value now.
pub(crate) fn option_detail(option: HostOption) -> Option<&'static str> {
    Some(match option {
        HostOption::AutoLock(true) => "autoLockEnabled",
        HostOption::AutoLock(false) => "autoLockDisabled",
        HostOption::GhostPointer(true) => "ghostPointerEnabled",
        HostOption::GhostPointer(false) => "ghostPointerDisabled",
        HostOption::DisarmAt(Some(_)) => "disarmScheduled",
        HostOption::DisarmAt(None) => "disarmCleared",
        _ => return None,
    })
}

/// After a press on an option, in the store of the in-app host or in the service.
/// `in_force` is what became of it, or `None` after a failure. It is not always what was
/// asked for, because somebody else may have changed the option right after it.
pub(crate) fn option_pressed(app: &AppHandle, option: HostOption, in_force: Option<HostOption>) {
    if let Some(detail) = in_force.and_then(option_detail) {
        let bucket = SecurityLogBucket::Access;
        audit(app, bucket, "hostOptionsChanged", None, detail);
    }
    if matches!(option, HostOption::DisarmAt(_)) {
        arm_disarm(app);
    }
}

/// A disarm time must lie ahead, and not so far that it is forgotten.
pub(crate) fn check_disarm_at(at: Option<u64>, now: u64) -> R<()> {
    match at {
        Some(at) if at <= now || at - now > MAX_DISARM_AHEAD_SECS => Err(DISARM_INVALID.into()),
        _ => Ok(()),
    }
}

/// Seconds until the disarm timer must look again. Zero means disarm now.
fn disarm_wait(now: u64, deadline: u64, service_owns_host: bool, session_active: bool) -> u64 {
    if service_owns_host {
        // The service enforces its own timer. Look again in case it stops.
        30
    } else if now < deadline {
        (deadline - now).min(30)
    } else if session_active {
        // Never cut a live session. Disarm as soon as it has ended.
        2
    } else {
        0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DisarmOutcome {
    Done,
    Deferred,
}

/// Trigger the scheduled disarm immediately if the deadline has passed and no
/// connected local host session remains.
pub(crate) fn disarm_if_due(app: &AppHandle) {
    let due = app.state::<AppState>().lock().is_ok_and(|inner| {
        !inner.shutting_down
            && inner.service_host.is_none()
            && inner.disarming()
            && !inner.has_connected_host_session()
    });
    if due {
        arm_disarm(app);
    }
}

/// (Re)start the single timer for the saved disarm time. Call it once at
/// startup and after every change: an older timer notices and stands down.
pub(crate) fn arm_disarm(app: &AppHandle) {
    let (generation, deadline) = {
        let state = app.state::<AppState>();
        let Ok(mut inner) = state.lock() else {
            return;
        };
        inner.disarm_generation = inner.disarm_generation.wrapping_add(1);
        (
            inner.disarm_generation,
            inner.local_security.host_disarm_at_unix,
        )
    };
    let Some(deadline) = deadline else {
        return;
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let wait = || {
            // An unreadable clock cannot prove that the deadline is still ahead.
            let now = now_unix().unwrap_or(u64::MAX);
            let state = app.state::<AppState>();
            let inner = state.lock().ok()?;
            if inner.shutting_down || inner.disarm_generation != generation {
                return None;
            }
            Some(disarm_wait(
                now,
                deadline,
                inner.service_host.is_some(),
                inner.has_connected_host_session(),
            ))
        };
        let disarm = || {
            let handle = app.clone();
            crate::transport::blocking(move || disarm(&handle, generation))
        };
        run_disarm_timer(wait, disarm).await;
    });
}

/// Seconds between attempts to finish a disarm whose settings could not be saved.
const DISARM_RETRY: u64 = 5;

/// `wait` gives the seconds until the next look, or `None` once another timer has
/// taken over. A failed disarm is repeated: the time that stays behind would
/// refuse every connection after hosting is turned on again.
async fn run_disarm_timer<F: Future<Output = R<DisarmOutcome>>>(
    wait: impl Fn() -> Option<u64>,
    disarm: impl Fn() -> F,
) {
    let mut failed = false;
    while let Some(mut secs) = wait() {
        if secs == 0 {
            secs = match disarm().await {
                Ok(DisarmOutcome::Done) => return,
                Ok(DisarmOutcome::Deferred) => 2,
                Err(error) => {
                    if !failed {
                        tracing::warn!(%error, "could not finish the scheduled disarm yet");
                    }
                    failed = true;
                    DISARM_RETRY
                }
            };
        }
        tokio::time::sleep(Duration::from_secs(secs)).await;
    }
}

/// Call before hosting is turned on. Everything is read again first, and nothing starts if
/// that is not what the user saw: `shown`. A disarm time that passed while hosting was
/// off is history, but it would refuse every connection if it stayed. One that passes
/// after the owner asked, at `requested`, still applies.
pub(crate) fn prepare_enable(app: &AppHandle, requested: u64, shown: Option<&str>) -> R<()> {
    let state = app.state::<AppState>();
    let recover = || {
        let dir = crate::storage::directory(app)?;
        commands::recover_preferences(app, &state, &dir).map(drop)
    };
    let cleared = || {
        audit(
            app,
            SecurityLogBucket::Access,
            "hostOptionsChanged",
            None,
            "disarmCleared",
        );
        arm_disarm(app);
    };
    let store = local_store(app)?;
    check_start(&store, &state, requested, shown, recover, cleared)
}

/// [`prepare_enable`] without the app. `recover` reads the preferences again, and `cleared`
/// is called if a disarm time that had passed was dropped.
pub(crate) fn check_start(
    store: &HostStore,
    state: &AppState,
    requested: u64,
    shown: Option<&str>,
    recover: impl FnOnce() -> R<()>,
    cleared: impl FnOnce(),
) -> R<()> {
    let _gate = state.preferences_gate.lock().map_err(|_| UNAVAILABLE)?;
    recover()?;
    if read_before_start(store, state, requested)? {
        cleared();
    }
    let result = state.lock()?.still_shown(shown);
    result
}

/// Returns whether a disarm time was dropped. Without the settings nobody knows whether there is
/// one, and hosting would go on after it. Damaged settings never become readable, though: then
/// what is known decides, and the owner was told when the app started.
fn read_before_start(store: &HostStore, state: &AppState, requested: u64) -> R<bool> {
    // This is only shown. A sign-in reads it by itself, and `load_at_start` keeps trying.
    let _ = refresh_sign_in(store, state);
    if refresh_options(store, state)?.is_err_and(|err| err.is_not_now()) {
        return Err(UNAVAILABLE.into());
    }
    drop_passed_disarm(store, state, requested)
}

fn drop_passed_disarm(store: &HostStore, state: &AppState, requested: u64) -> R<bool> {
    let passed = {
        let inner = state.lock()?;
        inner.host.is_none() && inner.disarming_at(requested)
    };
    if passed {
        save_options(store, state, |options| options.host_disarm_at_unix = None)?;
    }
    Ok(passed)
}

fn disarm(app: &AppHandle, generation: u64) -> R<DisarmOutcome> {
    let state = app.state::<AppState>();
    let _gate = state.preferences_gate.lock().map_err(|_| UNAVAILABLE)?;
    let was_enabled = match super::disarm_local(app, &state, generation)? {
        DisarmAction::Skip => return Ok(DisarmOutcome::Done),
        DisarmAction::Defer => return Ok(DisarmOutcome::Deferred),
        DisarmAction::AlreadyDisabled => false,
        DisarmAction::Stopped => true,
    };
    // The listener is already down. Keep the time if the store refused to stop
    // cleanly, so the next start reports it instead of silently staying armed.
    save_options(&local_store(app)?, &state, |options| {
        options.host_disarm_at_unix = None;
    })?;
    audit(
        app,
        SecurityLogBucket::Access,
        "hostDisarmed",
        None,
        if was_enabled { "disabled" } else { "" },
    );
    commands::host_changed(app);
    Ok(DisarmOutcome::Done)
}

/// The remote side or the network ended the hosted session. Lock the console if
/// the owner asked for it and hosting is still on: turning hosting off or
/// quitting is something the person at this PC did themselves.
pub(crate) fn session_ended(
    app: &AppHandle,
    peer: &VerifiedPeer,
    session_id: &str,
    view_only: bool,
) {
    let lock = app.state::<AppState>().lock().is_ok_and(|inner| {
        !inner.shutting_down
            && inner.service_host.is_none()
            && inner.host.is_some()
            && inner.local_security.auto_lock_on_disconnect
    });
    if lock {
        lock_console();
    }
    record_session(app, "sessionEnded", peer, session_id, view_only);
    disarm_if_due(app);
}

/// The same for a session that ended while it waited for its viewer. Hosting may
/// have stopped with it, so that does not decide whether to lock.
pub(crate) fn waiting_session_ended(
    app: &AppHandle,
    peer: &VerifiedPeer,
    info: &SessionInfoDto,
    ending: Ending,
) {
    if ending == Ending::Unattended {
        lock_after_waiting(app);
    }
    record_session(app, "sessionEnded", peer, &info.session_id, info.view_only);
    disarm_if_due(app);
}

/// Locks the PC as the owner asked, after a session that no viewer came back to.
pub(crate) fn lock_after_waiting(app: &AppHandle) {
    let lock = app.state::<AppState>().lock().is_ok_and(|inner| {
        !inner.shutting_down
            && inner.service_host.is_none()
            && inner.local_security.auto_lock_on_disconnect
    });
    if lock {
        lock_console();
    }
}

fn lock_console() {
    // A secure or another user's desktop is already out of this session's reach.
    if query_active_input_desktop().ok() != Some(DesktopKind::Default) {
        return;
    }
    // SAFETY: `LockWorkStation` takes no arguments and only locks the caller's
    // own interactive session.
    if unsafe { LockWorkStation() }.is_err() {
        tracing::warn!("could not lock the console after the remote session ended");
    }
}

/// What the in-app host demands of an unattended sign-in right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Unattended {
    /// `None`: the credential store cannot be read, so no unattended mode is safe.
    pub mode: Option<UnattendedAuthMode>,
    pub one_time_codes: bool,
}

impl Unattended {
    pub(crate) fn read(store: Option<&HostStore>, now: u64) -> Self {
        let mode = store.and_then(|store| store.totp_status().ok()).map(|s| {
            if s.configured {
                s.mode
            } else {
                UnattendedAuthMode::PinOnly
            }
        });
        let one_time_codes = mode.is_some()
            && store
                .and_then(|store| store.list_active_codes(now).ok())
                .is_some_and(|codes| !codes.is_empty());
        Self {
            mode,
            one_time_codes,
        }
    }

    /// Adjust the PIN/approval list for `HelloAck` and return
    /// `(totp_required_with_pin, one_time_code_active)`. A viewer that did not
    /// negotiate `authTotpOtc` can neither parse the new modes nor send an OTP,
    /// so it is only offered what it can actually complete.
    pub(crate) fn advertise(self, modes: &mut Vec<AuthMode>, negotiated: bool) -> (bool, bool) {
        let pin = modes.contains(&AuthMode::UnattendedPin);
        match self.mode {
            Some(UnattendedAuthMode::PinOnly) => {}
            Some(UnattendedAuthMode::PinAndTotp) if negotiated => {}
            Some(UnattendedAuthMode::PinAndTotp) | None => {
                modes.retain(|m| *m != AuthMode::UnattendedPin);
            }
            Some(UnattendedAuthMode::TotpOnly) => {
                modes.retain(|m| *m != AuthMode::UnattendedPin);
                if negotiated {
                    modes.push(AuthMode::TotpOnly);
                }
            }
        }
        let codes = negotiated && self.one_time_codes;
        if codes {
            modes.push(AuthMode::OneTimeCode);
        }
        (
            negotiated && pin && self.mode == Some(UnattendedAuthMode::PinAndTotp),
            codes,
        )
    }
}

/// One attempt against the shared per-peer limiter, with the exact accounting of
/// `AuthRateLimiter::verify_peer_pin`. `check` runs only while the peer is not
/// locked out and must decide on every required factor at once: a success
/// clears the peer's failures, so a PIN accepted on its own would hand anyone
/// who knows it unlimited guesses at the OTP.
pub(crate) fn attempt(
    limiter: &mut AuthRateLimiter,
    peer: &VerifiedPeer,
    now: u64,
    check: impl FnOnce() -> Option<bool>,
) -> Result<bool, u64> {
    if peer.is_expired(now) || peer.peer_id.is_empty() {
        return Ok(false);
    }
    limiter.check_allowed(&peer.peer_id, now)?;
    let Some(accepted) = check() else {
        return Ok(false);
    };
    if accepted {
        limiter.record_success(&peer.peer_id);
        Ok(true)
    } else if let Some(delay) = limiter.record_failure(&peer.peer_id, now) {
        Err(delay)
    } else {
        Ok(false)
    }
}

/// The 6-digit form of a typed authenticator code, or `None`.
/// Authenticator apps show the digits in groups, so spaces and hyphens do not count.
pub(crate) fn otp_digits(code: Option<&str>) -> Option<Zeroizing<String>> {
    // Never grows, so no copy of the digits is left behind.
    let mut digits = Zeroizing::new(String::with_capacity(6));
    for c in code?.trim().chars().filter(|c| !matches!(c, ' ' | '-')) {
        if !c.is_ascii_digit() || digits.len() == 6 {
            return None;
        }
        digits.push(c);
    }
    (digits.len() == 6).then_some(digits)
}

pub(crate) struct TotpSetup {
    pub secret_base32: Zeroizing<String>,
    pub otpauth_uri: Zeroizing<String>,
    pub qr_svg: Zeroizing<String>,
}

/// The account label shown in the authenticator app. Only unreserved ASCII
/// survives: any other byte triples inside the URI, and the QR encoder refuses
/// a URI longer than 106 bytes instead of truncating the secret.
pub(crate) fn totp_label(host_name: &str) -> String {
    let label: String = host_name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(20)
        .collect();
    if label.is_empty() {
        "PC".into()
    } else {
        label
    }
}

/// A fresh enrollment secret. Nothing is stored until a code confirms it.
pub(crate) fn start_totp(label: &str) -> R<TotpSetup> {
    let secret_base32 = HostStore::generate_setup_secret().map_err(|_| UNAVAILABLE)?;
    let otpauth_uri = HostStore::otpauth_uri(label, &secret_base32).map_err(|_| UNAVAILABLE)?;
    let qr_svg = HostStore::qr_svg(&otpauth_uri).map_err(|_| UNAVAILABLE)?;
    Ok(TotpSetup {
        secret_base32,
        otpauth_uri,
        qr_svg,
    })
}

fn policy_changed(app: &AppHandle) -> R<()> {
    app.state::<AppState>().lock()?.unattended_policy_changed();
    Ok(())
}

pub(crate) fn totp_status(app: &AppHandle) -> R<TotpStatus> {
    local_store(app)?
        .totp_status()
        .map_err(|_| UNAVAILABLE.into())
}

/// The store takes the remembered devices away for a change of the sign-in methods.
/// If the change then fails and they cannot be put back, the owner has to know why
/// every device asks again. The host card already has a line for that.
fn noting_lost_devices<T, E>(
    store: &HostStore,
    state: &AppState,
    change: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let count = || {
        let access = store.device_access(now_unix().ok()?).ok()?;
        access.enabled.then_some(access.devices.len())
    };
    let before = count();
    let result = change();
    if result.is_err() && before.is_some_and(|n| n > 0) && count() == Some(0) {
        tracing::warn!("a failed sign-in change lost the remembered devices");
        if let Ok(mut inner) = state.lock() {
            inner.local_security.reauthorize_devices = true;
        }
    }
    result
}

fn change_sign_in<T>(app: &AppHandle, store: &HostStore, change: impl FnOnce() -> R<T>) -> R<T> {
    noting_lost_devices(store, &app.state::<AppState>(), change)
        .inspect_err(|_| commands::host_changed(app))
}

/// The line has done its work once a device is remembered again or none may be.
pub(crate) fn settle_lost_devices(state: &AppState, access: &DeviceAccess) {
    if !access.enabled || !access.devices.is_empty() {
        if let Ok(mut inner) = state.lock() {
            inner.local_security.reauthorize_devices = false;
        }
    }
}

/// Distinguish invalid or replayed codes from storage errors. The store
/// verifies again under the record lock and commits all enrollment fields together.
fn confirm_totp_in_store(
    store: &HostStore,
    secret: &str,
    code: &str,
    mode: UnattendedAuthMode,
    now: u64,
) -> R<()> {
    if !HostStore::verify_totp_candidate(secret, code, now) {
        return Err(TOTP_INVALID.into());
    }
    store
        .change_sign_in(|store| store.confirm_totp_enrollment(secret, code, mode, now))
        .map_err(|err| match err {
            tailnet_desk_service::ServiceError::AccessDenied(reason)
                // The store adds to it when the remembered devices were lost as well.
                if reason.starts_with("Invalid authenticator code") =>
            {
                TOTP_INVALID.into()
            }
            _ => UNAVAILABLE.into(),
        })
}

/// Install `secret` only after `code` proves that the authenticator app has it.
/// A typo therefore never replaces, or removes, a secret that already works.
pub(crate) fn confirm_totp(
    app: &AppHandle,
    secret: &str,
    code: &str,
    mode: UnattendedAuthMode,
) -> R<TotpStatus> {
    let store = local_store(app)?;
    let now = now_unix()?;
    change_sign_in(app, &store, || {
        confirm_totp_in_store(&store, secret, code, mode, now)
    })?;
    policy_changed(app)?;
    audit(
        app,
        SecurityLogBucket::Access,
        "totpConfigured",
        None,
        unattended_label(mode),
    );
    show_sign_in(app, &store)?;
    totp_status(app)
}

pub(crate) fn set_unattended_mode(app: &AppHandle, mode: UnattendedAuthMode) -> R<TotpStatus> {
    let store = local_store(app)?;
    let status = store.totp_status().map_err(|_| UNAVAILABLE)?;
    if !status.configured && mode != UnattendedAuthMode::PinOnly {
        return Err(TOTP_NOT_CONFIGURED.into());
    }
    let changed = change_sign_in(app, &store, || {
        change_mode(&app.state::<AppState>(), &store, mode)
    })?;
    if !changed {
        return totp_status(app);
    }
    policy_changed(app)?;
    audit(
        app,
        SecurityLogBucket::Access,
        "unattendedAuthChanged",
        None,
        unattended_label(mode),
    );
    show_sign_in(app, &store)?;
    totp_status(app)
}

/// Returns whether anything was saved. Nobody signs in under other rules than before if the
/// mode stays, so no device has to do it again, unless a reset of them is still to be done.
///
/// This can wait some seconds for another process, so it never holds `device_reset_gate`:
/// turning hosting off needs that. Without it the reset stays due, as a stop could ask for
/// another one meanwhile. Then the devices are reset once more before the next start.
fn change_mode(state: &AppState, store: &HostStore, mode: UnattendedAuthMode) -> R<bool> {
    if !state.pending_device_reset.load(Ordering::Acquire)
        && store
            .keeps_unattended_auth_mode(mode)
            .map_err(|_| UNAVAILABLE)?
    {
        return Ok(false);
    }
    store
        .change_sign_in(|store| store.set_unattended_auth_mode(mode))
        .map_err(|_| UNAVAILABLE)?;
    Ok(true)
}

/// A recovery ends what the remembered devices were granted, like turning hosting off: what
/// cannot be done now is done before the next start. The caller holds `device_reset_gate`.
pub(crate) fn retire_devices(state: &AppState, store: impl FnOnce() -> R<HostStore>) -> R<()> {
    super::retire_devices(state, true, store)
}

pub(crate) fn disable_totp(app: &AppHandle) -> R<TotpStatus> {
    let store = local_store(app)?;
    change_sign_in(app, &store, || {
        store
            .change_sign_in(HostStore::clear_secret)
            .map_err(|_| UNAVAILABLE.into())
    })?;
    policy_changed(app)?;
    audit(app, SecurityLogBucket::Access, "totpDisabled", None, "");
    show_sign_in(app, &store)?;
    totp_status(app)
}

pub(crate) fn one_time_codes(app: &AppHandle) -> R<Vec<OneTimeCodeSummary>> {
    local_store(app)?
        .list_active_codes(now_unix()?)
        .map_err(|_| UNAVAILABLE.into())
}

pub(crate) fn check_one_time_code_ttl(ttl_secs: u64) -> R<()> {
    if ONE_TIME_CODE_TTLS.contains(&ttl_secs) {
        Ok(())
    } else {
        Err(OTC_INVALID_TTL.into())
    }
}

/// One-time codes are addressed by the 32 hex digits the store gave them.
pub(crate) fn check_one_time_code_id(id: &str) -> R<()> {
    if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(OTC_UNKNOWN.into())
    }
}

pub(crate) fn issue_one_time_code(
    app: &AppHandle,
    ttl_secs: u64,
    view_only: bool,
) -> R<OneTimeCodeIssued> {
    check_one_time_code_ttl(ttl_secs)?;
    let store = local_store(app)?;
    let now = now_unix()?;
    let active = store.list_active_codes(now).map_err(|_| UNAVAILABLE)?;
    if active.len() >= MAX_ONE_TIME_CODES {
        return Err(OTC_LIMIT.into());
    }
    let issued = store
        .issue_one_time_code(ttl_secs, view_only, now)
        .map_err(|_| UNAVAILABLE)?;
    audit(
        app,
        SecurityLogBucket::Access,
        "oneTimeCodeIssued",
        None,
        access_label(view_only),
    );
    // Nobody can see this code again, so it is shown in any case.
    let _ = show_sign_in(app, &store);
    Ok(issued)
}

pub(crate) fn revoke_one_time_code(app: &AppHandle, id: &str) -> R<Vec<OneTimeCodeSummary>> {
    check_one_time_code_id(id)?;
    let store = local_store(app)?;
    if store.revoke_one_time_code(id).map_err(|_| UNAVAILABLE)? {
        audit(
            app,
            SecurityLogBucket::Access,
            "oneTimeCodeRevoked",
            None,
            "",
        );
    }
    show_sign_in(app, &store)?;
    one_time_codes(app)
}

pub(crate) fn security_log(app: &AppHandle) -> R<Vec<SecurityLogEntry>> {
    local_store(app)?
        .read_security_log(now_unix()?)
        .map_err(|_| UNAVAILABLE.into())
}

pub(crate) fn clear_security_log(app: &AppHandle, actor: &str) -> R<Vec<SecurityLogEntry>> {
    let store = local_store(app)?;
    let now = now_unix()?;
    store
        .clear_with_tombstone(actor, now)
        .map_err(|_| UNAVAILABLE)?;
    store.read_security_log(now).map_err(|_| UNAVAILABLE.into())
}

pub(crate) fn diag_summary(app: &AppHandle) -> R<DiagSummary> {
    local_store(app)?
        .read_diag_summary()
        .map_err(|_| UNAVAILABLE.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 6238 Appendix B, SHA-1 rows, reduced to the six digits apps show.
    const RFC_SECRET: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

    #[test]
    fn enrollment_codes_match_the_rfc_6238_vectors_and_nothing_else() {
        for (time, code) in [
            (59, "287082"),
            (1_111_111_109, "081804"),
            (1_111_111_111, "050471"),
            (1_234_567_890, "005924"),
            (2_000_000_000, "279037"),
            (20_000_000_000, "353130"),
        ] {
            assert!(HostStore::verify_totp_candidate(RFC_SECRET, code, time));
            // One step of clock drift either way, and no further.
            assert!(HostStore::verify_totp_candidate(
                RFC_SECRET,
                code,
                time + 30
            ));
            assert!(HostStore::verify_totp_candidate(
                RFC_SECRET,
                code,
                time.saturating_sub(30)
            ));
            assert!(!HostStore::verify_totp_candidate(
                RFC_SECRET,
                code,
                time + 90
            ));
        }
        // Authenticator apps group and lower-case the secret they display.
        assert!(HostStore::verify_totp_candidate(
            "gezd gnbv gy3t qojq gezd gnbv gy3t qojq",
            "287082",
            59
        ));
        for bad in ["28708", "2870820", "28708a", "", "000000"] {
            assert!(
                !HostStore::verify_totp_candidate(RFC_SECRET, bad, 59),
                "{bad:?}"
            );
        }
        // Too short to be a secret, or not Base32 at all.
        assert!(!HostStore::verify_totp_candidate("GEZDGNBV", "287082", 59));
        assert!(!HostStore::verify_totp_candidate(
            "not base32!",
            "287082",
            59
        ));
    }

    #[test]
    fn a_setup_secret_round_trips_through_the_store_and_its_own_qr_code() {
        let setup = start_totp(&totp_label("사무실 PC (본관) desk-01.example")).unwrap();
        assert_eq!(setup.secret_base32.len(), 32);
        assert!(setup
            .otpauth_uri
            .starts_with("otpauth://totp/TailnetDesk:PCdesk-01.example?secret="));
        assert!(setup.qr_svg.starts_with("<svg "));
        // The longest label still fits the QR encoder, and an unusable one has a fallback.
        assert!(start_totp(&totp_label(&"h".repeat(200))).is_ok());
        assert_eq!(totp_label("한글 이름"), "PC");

        let dir =
            std::env::temp_dir().join(format!("tnd-totp-setup-{:032x}", rand::random::<u128>()));
        let store = HostStore::for_dir(dir.clone(), false);
        assert!(setup
            .otpauth_uri
            .contains(&format!("?secret={}&", setup.secret_base32.as_str())));
        store.import_secret(&setup.secret_base32).unwrap();
        assert!(store.totp_status().unwrap().configured);
        // Independently check candidate and persisted verification against an RFC vector.
        store.import_secret(RFC_SECRET).unwrap();
        assert!(HostStore::verify_totp_candidate(RFC_SECRET, "287082", 59));
        assert!(store.try_verify_totp("287082", 59).unwrap());
        assert!(!store.try_verify_totp("287082", 59).unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn advertised_modes_never_offer_a_pin_that_cannot_complete() {
        use AuthMode::{HostApprovalPopup, OneTimeCode, TotpOnly, UnattendedPin};
        let base = || vec![HostApprovalPopup, UnattendedPin];
        let policy = |mode, one_time_codes| Unattended {
            mode,
            one_time_codes,
        };
        let run = |unattended: Unattended, negotiated| {
            let mut modes = base();
            let flags = unattended.advertise(&mut modes, negotiated);
            (modes, flags)
        };
        // PIN only: nothing changes for old and new viewers alike.
        for negotiated in [false, true] {
            assert_eq!(
                run(policy(Some(UnattendedAuthMode::PinOnly), false), negotiated),
                (base(), (false, false))
            );
        }
        // PIN + OTP: a viewer that can send the OTP is told to. An old one is
        // left with approval, because its PIN alone would always be refused.
        assert_eq!(
            run(policy(Some(UnattendedAuthMode::PinAndTotp), false), true),
            (base(), (true, false))
        );
        assert_eq!(
            run(policy(Some(UnattendedAuthMode::PinAndTotp), false), false),
            (vec![HostApprovalPopup], (false, false))
        );
        // OTP only replaces the PIN mode, and one-time codes add theirs.
        assert_eq!(
            run(policy(Some(UnattendedAuthMode::TotpOnly), true), true),
            (
                vec![HostApprovalPopup, TotpOnly, OneTimeCode],
                (false, true)
            )
        );
        assert_eq!(
            run(policy(Some(UnattendedAuthMode::TotpOnly), true), false),
            (vec![HostApprovalPopup], (false, false))
        );
        // An unreadable credential store leaves only approval at the console.
        assert_eq!(
            run(policy(None, false), true),
            (vec![HostApprovalPopup], (false, false))
        );
        // No PIN configured: the flag would describe a mode that is not offered.
        let mut modes = vec![HostApprovalPopup];
        assert_eq!(
            policy(Some(UnattendedAuthMode::PinAndTotp), false).advertise(&mut modes, true),
            (false, false)
        );
        assert_eq!(modes, vec![HostApprovalPopup]);
    }

    #[test]
    fn a_wrong_second_factor_counts_against_the_peer_even_after_a_correct_pin() {
        let now = 1_900_000_000;
        // Verified for the whole test, so only the limiter decides.
        let peer = VerifiedPeer {
            verified_at_unix: now,
            ttl_secs: 200_000,
            ..crate::transport::test_peer()
        };
        let mut limiter = AuthRateLimiter::new(3, 600, 900);
        // The PIN is right every time and the OTP never is, so the combined check fails.
        let right_pin_wrong_otp = || Some(false);
        assert_eq!(
            attempt(&mut limiter, &peer, now, right_pin_wrong_otp),
            Ok(false)
        );
        assert_eq!(
            attempt(&mut limiter, &peer, now, right_pin_wrong_otp),
            Ok(false)
        );
        let locked = attempt(&mut limiter, &peer, now, right_pin_wrong_otp);
        assert!(locked.is_err(), "third failure must lock the peer out");
        // While locked out nothing is evaluated, so no factor can be probed.
        let mut evaluated = false;
        assert!(attempt(&mut limiter, &peer, now + 1, || {
            evaluated = true;
            Some(true)
        })
        .is_err());
        assert!(!evaluated);
        // A full success clears the history once the lockout has passed.
        assert_eq!(
            attempt(&mut limiter, &peer, now + 86_400, || Some(true)),
            Ok(true)
        );
        assert_eq!(
            attempt(&mut limiter, &peer, now + 86_400, || Some(false)),
            Ok(false)
        );
        // A peer whose verification has lapsed is refused without being evaluated.
        let mut evaluated = false;
        assert_eq!(
            attempt(&mut limiter, &peer, now + 200_001, || {
                evaluated = true;
                Some(true)
            }),
            Ok(false)
        );
        assert!(!evaluated);
    }

    #[test]
    fn the_disarm_timer_waits_for_a_live_session_and_defers_to_the_service() {
        let deadline = 1_000;
        assert_eq!(disarm_wait(900, deadline, false, false), 30);
        assert_eq!(disarm_wait(990, deadline, false, true), 10);
        assert_eq!(disarm_wait(1_000, deadline, false, false), 0);
        assert_eq!(disarm_wait(5_000, deadline, false, true), 2);
        assert_eq!(disarm_wait(5_000, deadline, true, false), 30);
        // An unreadable clock is treated as past the deadline.
        assert_eq!(disarm_wait(u64::MAX, deadline, false, false), 0);
    }

    struct TempStore(HostStore);

    impl TempStore {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("tnd-{name}-{:032x}", rand::random::<u128>()));
            Self(HostStore::for_dir(dir, false))
        }

        /// Another program has the settings open and shares nothing.
        fn lock(&self) -> std::fs::File {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(self.0.dir().join("host_config.json"))
                .unwrap()
        }
    }

    impl Drop for TempStore {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.0.dir());
        }
    }

    #[test]
    fn unreadable_settings_keep_the_known_disarm_time_and_report_it() {
        let store = TempStore::new("disarm-unreadable");
        let state = AppState::default();
        let known = || state.lock().unwrap().local_security.clone();
        save_options(&store.0, &state, |o| o.host_disarm_at_unix = Some(4_000)).unwrap();
        assert_eq!(known().host_disarm_at_unix, Some(4_000));

        let held = store.lock();
        assert_eq!(refresh_from(&store.0, &state).unwrap_err(), UNAVAILABLE);
        let local = known();
        assert_eq!(local.host_disarm_at_unix, Some(4_000));
        assert!(local.auto_lock_on_disconnect && !local.allow_ghost_pointer);
        drop(held);

        // A fresh start learns the time as soon as the file can be read.
        let state = AppState::default();
        refresh_from(&store.0, &state).unwrap();
        let local = state.lock().unwrap().local_security.clone();
        assert_eq!(local.host_disarm_at_unix, Some(4_000));
        assert!(!local.auto_lock_on_disconnect);
    }

    #[test]
    fn hosting_is_not_turned_on_before_its_settings_were_read() {
        let store = TempStore::new("start-unread");
        let known = |state: &AppState| state.lock().unwrap().local_security.host_disarm_at_unix;
        let requested = now_unix().unwrap();
        let earlier = AppState::default();
        save_options(&store.0, &earlier, |o| o.host_disarm_at_unix = Some(1)).unwrap();

        // The app has just started, and something else has the file.
        let state = AppState::default();
        let held = store.lock();
        let start = || read_before_start(&store.0, &state, requested);
        assert_eq!(start(), Err(UNAVAILABLE.into()));
        assert_eq!(known(&state), None);
        drop(held);
        // Now the time is found, and it is over.
        assert_eq!(start(), Ok(true));
        let later = Some(u64::MAX);
        save_options(&store.0, &earlier, |o| o.host_disarm_at_unix = later).unwrap();
        assert_eq!((start(), known(&state)), (Ok(false), later));

        // Waiting does not help here.
        std::fs::write(store.0.dir().join("host_config.json"), b"damaged").unwrap();
        assert_eq!((start(), known(&state)), (Ok(false), later));
    }

    #[test]
    fn busy_credentials_are_not_shown_as_missing_ones() {
        use std::os::windows::fs::OpenOptionsExt;
        let store = TempStore::new("credentials-busy");
        let now = now_unix().unwrap();
        store.0.import_secret(&"A".repeat(32)).unwrap();
        let mode = UnattendedAuthMode::PinAndTotp;
        store.0.set_unattended_auth_mode(mode).unwrap();
        store.0.issue_one_time_code(1800, false, now).unwrap();
        let state = AppState::default();
        let shown = || {
            let inner = state.lock().unwrap();
            let local = &inner.local_security;
            (
                local.totp_status.clone(),
                local.one_time_code_expiries.len(),
            )
        };
        refresh_from(&store.0, &state).unwrap();
        let before = shown();
        assert!(before.0.as_ref().is_some_and(|s| s.configured) && before.1 == 1);

        let file = store.0.dir().join("totp-otc.bin");
        let mut open = std::fs::OpenOptions::new();
        let held = open.read(true).share_mode(0).open(&file).unwrap();
        // The settings are read nevertheless.
        let options = |o: &mut ServiceHostOptions| o.host_disarm_at_unix = Some(4_000);
        save_options(&store.0, &AppState::default(), options).unwrap();
        assert_eq!(refresh_from(&store.0, &state), Err(UNAVAILABLE.into()));
        assert_eq!(shown(), before);
        let known = || state.lock().unwrap().local_security.host_disarm_at_unix;
        assert_eq!(known(), Some(4_000));
        // They do not keep hosting from being turned on.
        assert_eq!(read_before_start(&store.0, &state, 1), Ok(false));
        drop(held);

        // Damaged ones are not there.
        std::fs::write(&file, b"damaged").unwrap();
        refresh_from(&store.0, &state).unwrap();
        assert_eq!(shown(), (None, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_disarm_that_could_not_be_saved_is_finished_later() {
        use std::cell::{Cell, RefCell};
        let results = RefCell::new(std::collections::VecDeque::from([
            Ok(DisarmOutcome::Deferred),
            Err(UNAVAILABLE.to_owned()),
            Err(UNAVAILABLE.to_owned()),
            Ok(DisarmOutcome::Done),
        ]));
        let start = tokio::time::Instant::now();
        let next = || std::future::ready(results.borrow_mut().pop_front().unwrap());
        run_disarm_timer(|| Some(0), next).await;
        assert!(results.borrow().is_empty());
        assert_eq!(start.elapsed().as_secs(), 2 + 2 * DISARM_RETRY);

        // Another timer took over while this one was waiting to try again.
        let looks = Cell::new(0);
        let wait = || {
            looks.set(looks.get() + 1);
            (looks.get() == 1).then_some(0)
        };
        run_disarm_timer(wait, || std::future::ready(Err(UNAVAILABLE.into()))).await;
        assert_eq!(looks.get(), 2);
    }

    #[test]
    fn turning_hosting_on_clears_a_disarm_time_that_has_passed() {
        let store = TempStore::new("disarm-passed");
        let state = AppState::default();
        let set = |at| save_options(&store.0, &state, |o| o.host_disarm_at_unix = at).unwrap();
        let known = || state.lock().unwrap().local_security.host_disarm_at_unix;
        let saved = || store.0.load_config().unwrap().options.host_disarm_at_unix;

        let requested = now_unix().unwrap();
        let drop_passed = || drop_passed_disarm(&store.0, &state, requested);

        // The time that lies ahead stays.
        set(Some(u64::MAX));
        assert!(!drop_passed().unwrap());
        assert_eq!((known(), saved()), (Some(u64::MAX), Some(u64::MAX)));

        // So does one that passed only while the request was waiting for its turn.
        let earlier = requested - 60;
        set(Some(requested - 30));
        assert!(!drop_passed_disarm(&store.0, &state, earlier).unwrap());
        assert_eq!(saved(), Some(requested - 30));
        assert!(state.reserve().is_err());

        // Without the saved change hosting would be on and refuse everybody.
        set(Some(1));
        let held = store.lock();
        assert!(drop_passed().is_err());
        assert_eq!(known(), Some(1));
        drop(held);
        assert!(state.reserve().is_err());
        assert!(drop_passed().unwrap());
        assert_eq!((known(), saved()), (None, None));
        assert!(state.reserve().is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn the_owner_is_told_at_startup_and_the_disarm_timer_starts_once_it_is_known() {
        use std::cell::RefCell;
        let store = TempStore::new("load-at-start");
        let saved = AppState::default();
        save_options(&store.0, &saved, |o| o.host_disarm_at_unix = Some(4_000)).unwrap();
        for service in [false, true] {
            let state = AppState::default();
            if service {
                let mut inner = state.lock().unwrap();
                let config = inner.config();
                inner.service_host = Some(crate::host::bridge::Snapshot {
                    config,
                    session: None,
                    pending: vec![],
                    device_access: None,
                });
            }
            let events = RefCell::new(vec![]);
            let push = |event: String| events.borrow_mut().push(event);
            // Somebody holds the file for the first six reads.
            let held = RefCell::new(Some(store.lock()));
            let reads = std::cell::Cell::new(0);
            let load = || {
                reads.set(reads.get() + 1);
                if reads.get() > 6 {
                    held.borrow_mut().take();
                }
                push(format!("read {}", reads.get()));
                std::future::ready(refresh_from(&store.0, &state))
            };
            let arm = || {
                let at = state.lock().unwrap().local_security.host_disarm_at_unix;
                push(format!("arm {at:?}"));
            };
            let (changed, alert) = (|| push("changed".into()), || push("alert".into()));
            load_then_arm(&state, load, changed, alert, arm).await;
            let mut expected = vec!["read 1", "arm None", "changed"];
            for read in ["read 2", "read 3", "read 4", "read 5"] {
                expected.extend([read, "arm None"]);
            }
            // A service has its own settings, so nobody is worried about those of the app.
            expected.extend((!service).then_some("alert"));
            expected.extend(["read 6", "arm None", "read 7", "arm Some(4000)", "changed"]);
            assert_eq!(*events.borrow(), expected, "service: {service}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn settings_are_read_again_until_they_load() {
        use std::cell::{Cell, RefCell};
        let reads = Cell::new(0);
        let failures = RefCell::new(vec![]);
        let load = || {
            reads.set(reads.get() + 1);
            std::future::ready(if reads.get() > 6 {
                Ok(())
            } else {
                Err(UNAVAILABLE.to_owned())
            })
        };
        until_loaded(load, |n| failures.borrow_mut().push(n)).await;
        assert_eq!(reads.get(), 7);
        assert_eq!(*failures.borrow(), [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn the_same_sign_in_mode_resets_devices_only_if_that_is_still_to_be_done() {
        use std::os::windows::fs::OpenOptionsExt;
        use UnattendedAuthMode::{PinOnly, TotpOnly};
        let dir =
            std::env::temp_dir().join(format!("tnd-same-mode-{:032x}", rand::random::<u128>()));
        let store = HostStore::for_dir(dir.clone(), false);
        store.set_remember_policy(true).unwrap();
        store
            .import_secret("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ")
            .unwrap();
        let state = AppState::default();
        let names = ["remembered-host.bin", "totp-otc.bin"];
        let files = || names.map(|name| std::fs::read(dir.join(name)).unwrap());
        let set = |mode| change_mode(&state, &store, mode);
        assert_eq!(set(TotpOnly), Ok(true));
        let before = files();
        assert_eq!(set(TotpOnly), Ok(false));
        assert!(files() == before);
        // The devices, and then the mode, cannot be read now.
        for name in names {
            let mut open = std::fs::OpenOptions::new();
            let held = open.read(true).share_mode(0).open(dir.join(name)).unwrap();
            for mode in [TotpOnly, PinOnly] {
                assert_eq!(set(mode), Err(UNAVAILABLE.into()), "{name}");
            }
            drop(held);
            assert!(files() == before, "{name}");
        }
        // Hosting was turned off, and that could not reset them.
        state.pending_device_reset.store(true, Ordering::Release);
        assert_eq!(set(TotpOnly), Ok(true));
        assert!(files()[0] != before[0]);
        // Only what turns hosting on or off knows that no other reset is due.
        assert!(state.pending_device_reset.load(Ordering::Acquire));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hosting_can_be_turned_off_while_a_change_of_the_sign_in_mode_waits() {
        use std::sync::mpsc;
        const LIMIT: Duration = Duration::from_secs(30);
        // Before the change stops waiting by itself.
        const AT_ONCE: Duration = Duration::from_secs(4);
        // `owed`: a reset of the devices is still to be done, so the mode is saved at once.
        for owed in [false, true] {
            let store = TempStore::new("mode-waits");
            store.0.set_remember_policy(true).unwrap();
            let state = AppState::default();
            super::super::tests::turn_on(&state);
            state.pending_device_reset.store(owed, Ordering::Release);
            // Another process works on the credentials and does not end.
            let mut open = std::fs::OpenOptions::new();
            let open = open.read(true).write(true).create(true).truncate(false);
            let held = open.open(store.0.dir().join("totp-otc.lock")).unwrap();
            held.lock().unwrap();

            std::thread::scope(|scope| {
                let (changed, change) = mpsc::channel();
                let (stopped, stop) = mpsc::channel();
                let (state, store) = (&state, &store.0);
                scope.spawn(move || {
                    let answer = change_mode(state, store, UnattendedAuthMode::PinOnly);
                    changed.send(answer).unwrap();
                });
                let waits = change.recv_timeout(Duration::from_millis(300)).is_err();
                scope.spawn(move || {
                    let gate = &state.device_reset_gate;
                    let _transition = gate.lock().unwrap_or_else(|e| e.into_inner());
                    let answer = super::super::turn_off_local(state, || Ok(store.clone()));
                    stopped.send(answer.is_ok()).unwrap();
                });
                let ended = stop.recv_timeout(AT_ONCE);
                let off = !state.lock().unwrap().config().enabled;
                // Nothing may wait any more before a failed check ends this test.
                held.unlock().unwrap();
                assert!(waits, "{owed}");
                assert_eq!((ended, off), (Ok(true), true), "{owed}");
                change.recv_timeout(LIMIT).unwrap().unwrap();
            });
        }
    }

    #[test]
    fn devices_lost_in_a_failed_sign_in_change_are_shown_until_one_is_back() {
        use std::os::windows::fs::OpenOptionsExt;
        let store = TempStore::new("lost-devices");
        store.0.set_remember_policy(true).unwrap();
        let state = AppState::default();
        let shown = || state.lock().unwrap().config().recovery.reauthorize_devices;
        let settle = || {
            let access = store.0.device_access(now_unix().unwrap()).unwrap();
            settle_lost_devices(&state, &access);
        };
        let remember = || {
            let now = now_unix().unwrap();
            let peer = VerifiedPeer {
                verified_at_unix: now,
                ..crate::transport::test_peer()
            };
            let print = "a".repeat(64);
            tailnet_desk_service::DeviceAttempt::prepare(
                store.0.clone(),
                &peer,
                Some("host"),
                &print,
                false,
                now,
            )
            .unwrap()
            .offer(now)
            .unwrap()
            .accept(&Default::default(), [1; 32], now)
            .unwrap();
        };
        let fail = |lose: bool| {
            let held = std::cell::RefCell::new(None);
            noting_lost_devices(&store.0, &state, || {
                store.0.change_sign_in(|store| {
                    if lose {
                        // Nothing can be written from here on, as on a full disk.
                        let mut open = std::fs::OpenOptions::new();
                        open.read(true).share_mode(3);
                        let file = store.dir().join("remembered-host.bin");
                        *held.borrow_mut() = Some(open.open(file).unwrap());
                    }
                    store.set_unattended_auth_mode(UnattendedAuthMode::TotpOnly)?;
                    Err(tailnet_desk_service::ServiceError::Win32("full".into()))
                })
            })
            .unwrap_err();
        };

        // No device was remembered, so none is lost.
        fail(false);
        assert!(!shown());
        remember();
        // The devices were put back.
        fail(false);
        assert!(!shown());
        fail(true);
        assert!(shown());
        settle();
        assert!(shown(), "no device is back yet");
        remember();
        settle();
        assert!(!shown());
    }

    #[test]
    fn only_six_ascii_digits_are_an_otp() {
        for good in ["123456", " 123456\n", "123 456", "123-456"] {
            assert_eq!(otp_digits(Some(good)).unwrap().as_str(), "123456");
        }
        for bad in [
            None,
            Some(""),
            Some("12345"),
            Some("1234567"),
            Some("12345a"),
            Some("１２３４５６"),
            Some("123 4567"),
            Some("123.456"),
        ] {
            assert!(otp_digits(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn confirm_totp_rejects_replayed_code_without_clobbering_installed_secret() {
        let dir = std::env::temp_dir().join(format!(
            "tnd-confirm-totp-replay-{:032x}",
            rand::random::<u128>()
        ));
        let store = HostStore::for_dir(dir.clone(), false);
        let now = 1_111_111_109;
        let code = "081804";

        // Wrong code on an unconfigured store leaves it unconfigured.
        let wrong = "000000";
        assert_eq!(
            confirm_totp_in_store(
                &store,
                RFC_SECRET,
                wrong,
                UnattendedAuthMode::PinAndTotp,
                now,
            )
            .unwrap_err(),
            TOTP_INVALID
        );
        assert!(!store.totp_status().unwrap().configured);

        // Initial confirmation succeeds, spends the code, and applies the mode.
        confirm_totp_in_store(
            &store,
            RFC_SECRET,
            code,
            UnattendedAuthMode::PinAndTotp,
            now,
        )
        .unwrap();
        let status = store.totp_status().unwrap();
        assert!(status.configured);
        assert_eq!(status.mode, UnattendedAuthMode::PinAndTotp);
        assert!(!store.verify_totp(code, now));
        let before = std::fs::read(dir.join("totp-otc.bin")).unwrap();
        let other = HostStore::generate_setup_secret().unwrap();
        assert_eq!(
            confirm_totp_in_store(&store, &other, "invalid", UnattendedAuthMode::TotpOnly, now)
                .unwrap_err(),
            TOTP_INVALID
        );
        assert_eq!(std::fs::read(dir.join("totp-otc.bin")).unwrap(), before);

        // Replaying the same already-spent code against the same secret MUST fail
        // closed and preserve the existing configured secret and mode.
        assert_eq!(
            confirm_totp_in_store(&store, RFC_SECRET, code, UnattendedAuthMode::TotpOnly, now,)
                .unwrap_err(),
            TOTP_INVALID
        );
        let preserved = store.totp_status().unwrap();
        assert!(preserved.configured);
        assert_eq!(preserved.mode, UnattendedAuthMode::PinAndTotp);

        // A fresh code from the next time step succeeds and updates the mode.
        let next_now = now + 30;
        let next_code = "050471";
        confirm_totp_in_store(
            &store,
            RFC_SECRET,
            next_code,
            UnattendedAuthMode::TotpOnly,
            next_now,
        )
        .unwrap();
        let updated = store.totp_status().unwrap();
        assert!(updated.configured);
        assert_eq!(updated.mode, UnattendedAuthMode::TotpOnly);
        assert!(!store.verify_totp(next_code, next_now));

        let _ = std::fs::remove_dir_all(dir);
    }
}
