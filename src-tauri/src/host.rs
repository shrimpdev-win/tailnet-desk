//! Interactive desktop bridge. Never switch to another user's or a secure desktop.
use crate::{
    commands::{finish, session_changed},
    device_access::{admit_inbound, device_permission, device_permitted},
    state::{resume::policy_generation, *},
    storage,
    transport::*,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    convert::Infallible,
    future::Future,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tailnet_desk_capture::{cover::WatchedCover, MultiMonitorCaptureManager};
use tailnet_desk_input::{
    clipboard_sequence, ClipboardImageData, ClipboardPayload, InputError, InputInjector,
    PendingReleaseQueue, VirtualDesktopBounds, Win32InputInjector,
};
use tailnet_desk_protocol::recovery::{CONNECTION_CLOSED, HEARTBEAT_LOST};
use tailnet_desk_protocol::*;
use tailnet_desk_service::{
    clipboard_commit::{may_paste, PasteKeys, PendingCommit, PendingCommits, COMMIT_WAIT},
    inbound_declined,
    pointed::Pointed,
    query_active_input_desktop,
    window_move::{MoveQueue, MoveScope, WindowMoves},
    DeviceAttempt, DeviceAuth, DeviceSession, HostSessionWriter, HostStop, HostStore, Listening,
    RememberOffer,
};
use tailnet_desk_tailnet::{
    build_tls13_server_config, CliTailscaleClient, PreAuthLimiter, PreAuthPermit, TailnetError,
    TailnetTlsListener, TailnetTlsStream, TailscaleClient, TlsIdentity, VerifiedPeer,
    BACKGROUND_CLI_TIMEOUT,
};
use tauri::{AppHandle, Emitter, Manager};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time::{timeout, timeout_at, Instant},
};
use zeroize::Zeroizing;

pub(crate) mod bridge;
mod desktop;
mod hotkey;
pub(crate) use hotkey::ticks;
pub(crate) mod pin;
pub(crate) mod privacy;
pub(crate) mod releases;
pub(crate) mod security;
mod video;
use desktop::{apply_subscription, SessionSnapshot};

pub(crate) fn request_local(app: &AppHandle, state: &AppState, enabled: bool) -> R<u64> {
    let pending = &state.pending_device_reset;
    let _transition = state
        .device_reset_gate
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let failed = "[td:auth.rememberUnavailable] Device access unavailable";
    if enabled {
        let store = crate::device_access::local_store(app)?;
        if pending.load(Ordering::Acquire) {
            let _guard = store.invalidate_device_grants().map_err(|_| failed)?;
        }
        store.finish_device_reset().map_err(|_| failed)?;
        pending.store(false, Ordering::Release);
        settle_stop_record(state, &store);
        state.begin_host(true)
    } else {
        turn_off_local(state, || crate::device_access::local_store(app))
    }
}

/// The owner turns in-app hosting off, in the settings or from the tray. Unlocked settings
/// are locked again, and the security log tells when it happened, also when the remembered
/// devices could not be retired. The caller holds `device_reset_gate`.
fn turn_off_local(state: &AppState, store: impl Fn() -> R<HostStore>) -> R<u64> {
    state.settings_access.invalidate_leases();
    let stop = state.begin_stop()?;
    finish_stop(state, stop, store)
}

/// The same for a click that was meant for the host of `generation`. Whoever hosts by now
/// instead of that one is left alone.
pub(crate) fn turn_off_shown(
    state: &AppState,
    generation: u64,
    store: impl Fn() -> R<HostStore>,
) -> R<()> {
    let _transition = state
        .device_reset_gate
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(stop) = state.begin_stop_of(generation)? else {
        return Ok(());
    };
    state.settings_access.invalidate_leases();
    finish_stop(state, stop, store).map(drop)
}

fn finish_stop(
    state: &AppState,
    (generation, was_on): (u64, bool),
    store: impl Fn() -> R<HostStore>,
) -> R<u64> {
    if was_on {
        let at = now_unix().unwrap_or_default();
        state.unrecorded_stop.store(at, Ordering::Release);
    }
    let retired = retire_devices(state, was_on, &store);
    if let Ok(store) = store() {
        settle_stop_record(state, &store);
    }
    retired.map(|()| generation)
}

/// Log a stop that is not in the security log yet, with the time it happened. It stays
/// owed until it is written. The caller holds `device_reset_gate`.
fn settle_stop_record(state: &AppState, store: &HostStore) {
    let at = state.unrecorded_stop.load(Ordering::Acquire);
    if at != 0 && security::audit_stop(store, at) {
        state.unrecorded_stop.store(0, Ordering::Release);
    }
}

/// Retire what the remembered devices were granted, now that in-app hosting is off.
/// Turning off what was already off keeps them, unless an earlier stop could not
/// retire them.
fn retire_devices(state: &AppState, was_on: bool, store: impl FnOnce() -> R<HostStore>) -> R<()> {
    let pending = &state.pending_device_reset;
    if was_on {
        pending.store(true, Ordering::Release);
    }
    if pending.load(Ordering::Acquire) {
        store()?
            .retire_after_stop()
            .map_err(|_| "[td:auth.rememberUnavailable] Device access unavailable")?;
        pending.store(false, Ordering::Release);
    }
    Ok(())
}

/// Atomically recheck live session and disarm preconditions under the `AppState`
/// lock and stop local hosting using the same device-grant retirement path as
/// [`request_local`].
pub(crate) fn disarm_local(app: &AppHandle, state: &AppState, generation: u64) -> R<DisarmAction> {
    let pending = &state.pending_device_reset;
    let _transition = state
        .device_reset_gate
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let failed = "[td:auth.rememberUnavailable] Device access unavailable";
    let (action, dropped) = state
        .lock()?
        .try_begin_disarm(generation, now_unix().unwrap_or(u64::MAX));
    // The waiting timer of a dropped session reports its end.
    if let Some(info) = &dropped {
        state.transfers.stop_session(&info.session_id);
    }
    if action == DisarmAction::Stopped {
        pending.store(true, Ordering::Release);
        crate::device_access::local_store(app)?
            .retire_after_stop()
            .map_err(|_| failed)?;
        pending.store(false, Ordering::Release);
    }
    Ok(action)
}

/// `shown` is the state that the user saw when turning it on.
pub async fn enable(
    app: AppHandle,
    state: AppState,
    host_generation: u64,
    shown: Option<String>,
) -> R<HostConfigDto> {
    let _gate = state.host_gate.lock().await;
    let scope = blocking(|| {
        Scope::new(
            &CliTailscaleClient::new()
                .status()
                .map_err(|e| e.to_string())?,
        )
    })
    .await?;
    {
        let mut s = state.lock()?;
        if s.host_generation != host_generation {
            return Err("Host request superseded".into());
        }
        if s.host.as_ref().is_some_and(|h| h.scope == scope) {
            return Ok(s.config());
        }
        s.stop_host();
        s.reconcile(Some(&scope));
    }
    let dir = storage::directory(&app)?;
    let copy = scope.clone();
    let identity = blocking(move || storage::identity(&dir, &copy)).await?;
    let fingerprint = identity.fingerprint_sha256.clone();
    if blocking(bridge::service_running).await? || state.lock()?.host_generation != host_generation
    {
        return Err("Host request superseded".into());
    }
    let listener = bind(&scope, &identity, BIND_ATTEMPTS)
        .await
        .map_err(|e| e.to_string())?;
    let (stop, mut stopped) = oneshot::channel();
    let host = Host {
        scope: scope.clone(),
        generation: host_generation,
        fingerprint: fingerprint.clone(),
        not_receiving: None,
        _stop: stop,
    };
    let (config, listener) = open(&state, shown.as_deref(), host, listener)?;
    tokio::spawn(async move {
        let mut listening = Listening::new(listener);
        let preauth = Arc::new(PreAuthLimiter::default());
        let approvals = Arc::new(ApprovalGate::default());
        let mut clients = JoinSet::new();
        let mut moved = false;
        let show = |reason| {
            let state = app.state::<AppState>();
            let news =
                (state.lock()).is_ok_and(|mut s| s.set_not_receiving(host_generation, reason));
            if news {
                crate::commands::host_changed(&app);
            }
        };
        let keeps_out = KeepsOut::default();
        let tell = |reason| show(keeps_out.socket(reason));
        let silent = || show(keeps_out.tailscale_silent());
        let watch = watch_tailscale(&scope, local_scope, silent);
        tokio::pin!(watch);
        loop {
            tokio::select! {
                biased;
                _ = &mut stopped => {
                    // stop_host also cancelled the authenticated session. Give
                    // its final Disconnect a bounded chance to reach the peer.
                    let _ = timeout(Duration::from_millis(750), async {
                        while clients.join_next().await.is_some() {}
                    }).await;
                    break;
                }
                change = &mut watch => match change {
                    ScopeChange::Moved => {
                        moved = true;
                        break;
                    }
                    ScopeChange::Back => {
                        listening.lose();
                        show(keeps_out.tailscale_back());
                        watch.set(watch_tailscale(&scope, local_scope, silent));
                    }
                },
                _ = clients.join_next(), if !clients.is_empty() => {},
                bound = rebind(&listening, &identity, |own| bind(&scope, own, 1), &tell), if !listening.has_socket() => {
                    let now = tokio::time::Instant::now();
                    match bound {
                        Some(socket) => listening.renew(socket, now),
                        None => listening.not_bound(now),
                    }
                }
                // Before the accept, because refused connections can come without a break.
                () = listening.seems_to_work() => {
                    listening.works();
                    tell(None);
                }
                (listener, accepted) = listening.accept() => {
                    let doubtful = listening.works_at().is_some();
                    listening.accepted(accepted.as_ref().err(), tokio::time::Instant::now());
                    if !listening.has_socket() {
                        tell(Some(HostNotReceiving::Other));
                    } else if doubtful && listening.works_at().is_none() {
                        tell(None);
                    }
                    let Ok((socket, local, remote)) = accepted else {
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        continue;
                    };
                    // Never queue unlimited handshakes behind a stalled client or let one IP starve others.
                    let Some(permit) = preauth.try_acquire(remote.ip()) else { continue };
                    let network = scope.network.clone();
                    let app = app.clone();
                    let fingerprint = fingerprint.clone();
                    let approvals = approvals.clone();
                    clients.spawn(async move {
                        let (mut stream, peer) = listener
                            .finish_accept_if(socket, local, remote, |peer| {
                                let Ok(now) = now_unix() else {
                                    return false;
                                };
                                if peer.tailnet_name != network || peer.is_expired(now) {
                                    return false;
                                }
                                if admit_inbound(&app, peer).is_none() {
                                    security::record_peer(
                                        &app,
                                        SecurityLogBucket::Alert,
                                        "blockedPeer",
                                        peer,
                                        "",
                                    );
                                    return false;
                                }
                                true
                            })
                            .await
                            .map_err(|_| "TLS handshake failed")?;
                        drop(listener);
                        let first = timeout(Duration::from_secs(5), auth_read(&mut stream))
                            .await.map_err(|_| "Hello timeout")??;
                        if matches!(first, WireMessage::FileStreamAttach { .. }) {
                            // Keep the pre-auth bound through the post-hello peer lookup.
                            return crate::files::attach(&app, stream, peer, first).await;
                        }
                        incoming(
                            &app,
                            host_generation,
                            stream,
                            peer,
                            &fingerprint,
                            first,
                            permit,
                            &approvals,
                        )
                        .await
                    });
                }
            }
        }
        // Abort attached streams too. The incoming guard unwinds held input.
        clients.shutdown().await;
        let state = app.state::<AppState>();
        if let Ok(mut s) = state.lock() {
            if s.host
                .as_ref()
                .is_some_and(|h| h.generation == host_generation)
            {
                s.reconcile(None);
            }
        }
        crate::commands::host_changed(&app);
        if moved {
            crate::report(
                &app,
                Err("[td:host.scopeChanged] Tailscale account or address changed".into()),
            );
        }
    });
    Ok(config)
}

/// The previous listener keeps the port for up to a second after a stop.
const BIND_ATTEMPTS: u32 = 12;

/// The last step of turning hosting on. If the state is no longer the one that the user saw,
/// hosting stays off and `listener` is closed.
pub(crate) fn open<L>(
    state: &AppState,
    shown: Option<&str>,
    host: Host,
    listener: L,
) -> R<(HostConfigDto, L)> {
    let config = state.lock()?.commit_shown_host(shown, host)?;
    Ok((config, listener))
}

async fn bind(
    scope: &Scope,
    identity: &TlsIdentity,
    attempts: u32,
) -> Result<TailnetTlsListener, TailnetError> {
    let mut attempt = 1;
    loop {
        match TailnetTlsListener::bind((scope.ip, DEFAULT_PORT).into(), identity.clone()).await {
            Ok(listener) => return Ok(listener),
            Err(error) if attempt >= attempts => return Err(error),
            Err(_) => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// Listen again after Tailscale came back, but not right after a try that failed. On `None`
/// the caller reports that with `not_bound` and repeats this. `tell` hears why nobody can
/// connect meanwhile.
///
/// `identity` is the one that hosting began with. The file may hold another one by now, but
/// viewers are told the fingerprint of this one, and trust it.
async fn rebind<'a, L, F: std::future::Future<Output = Result<L, TailnetError>>>(
    listening: &Listening<L>,
    identity: &'a TlsIdentity,
    bind: impl FnOnce(&'a TlsIdentity) -> F,
    tell: impl Fn(Option<HostNotReceiving>),
) -> Option<L> {
    // Any other event of the host ends this future. So the time is kept in `listening`.
    listening.may_bind().await;
    let listen = async {
        build_tls13_server_config(identity)
            .map_err(|e| (HostNotReceiving::Identity, e.to_string()))?;
        let bound = bind(identity).await;
        bound.map_err(|e| (not_bound(&e), e.to_string()))
    };
    match listen.await {
        // Whether it works shows later.
        Ok(listener) => Some(listener),
        Err((reason, error)) => {
            tracing::warn!(%error, "in-app host could not listen again yet");
            tell(Some(reason));
            None
        }
    }
}

/// What keeps viewers out. Tailscale and the socket fail on their own, so the end of one failure
/// must not hide the other. Each call returns what the page shows from then on.
#[derive(Default)]
struct KeepsOut(Mutex<(bool, Option<HostNotReceiving>)>);

impl KeepsOut {
    fn change(&self, change: impl FnOnce(&mut bool, &mut Option<HostNotReceiving>)) -> Shown {
        let mut now = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let (silent, socket) = &mut *now;
        change(silent, socket);
        // Without Tailscale no socket is of any use.
        silent.then_some(HostNotReceiving::Tailscale).or(*socket)
    }

    fn socket(&self, reason: Option<HostNotReceiving>) -> Shown {
        self.change(|_, socket| *socket = reason)
    }

    fn tailscale_silent(&self) -> Shown {
        self.change(|silent, _| *silent = true)
    }

    /// The socket is given up then, and the reason stays until there is one that works.
    fn tailscale_back(&self) -> Shown {
        self.change(|silent, socket| {
            (*silent, *socket) = (false, Some(HostNotReceiving::Tailscale));
        })
    }
}

type Shown = Option<HostNotReceiving>;

/// Why [`bind`] failed with a certificate that can be used. It asks Tailscale for the address
/// before it opens the port.
fn not_bound(error: &TailnetError) -> HostNotReceiving {
    match error {
        TailnetError::Tls(_) => HostNotReceiving::Port,
        _ => HostNotReceiving::Tailscale,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ScopeChange {
    /// Another tailnet, node or address. What was allowed here does not carry over.
    Moved,
    /// Tailscale answers again, for the same node, after it did not.
    Back,
}

async fn local_scope() -> R<Scope> {
    blocking(|| {
        let client = CliTailscaleClient::new().with_timeout(BACKGROUND_CLI_TIMEOUT);
        Scope::new(&client.verified_local_status().map_err(|e| e.to_string())?)
    })
    .await
}

/// Returns when hosting has to react. While Tailscale does not answer nobody can
/// connect either, because every peer is verified first. So that only waits, and `silent`
/// hears of it once it is more than a lost answer.
async fn watch_tailscale<F: std::future::Future<Output = R<Scope>>>(
    scope: &Scope,
    observe: impl Fn() -> F,
    silent: impl Fn(),
) -> ScopeChange {
    loop {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let mut failures = 0u32;
        loop {
            match observe().await {
                Ok(observed) if observed != *scope => return ScopeChange::Moved,
                Ok(_) if failures > 3 => return ScopeChange::Back,
                Ok(_) => break,
                Err(_) => {
                    failures = failures.saturating_add(1);
                    if failures > 3 {
                        silent();
                    }
                    let delay = [1, 2, 5].get(failures as usize - 1).copied().unwrap_or(10);
                    tokio::time::sleep(Duration::from_secs(delay)).await;
                }
            }
        }
    }
}

/// What to tell a viewer that this host turns away without a decision of its own.
/// Released viewers go by the code.
fn refusal(error: &str) -> Option<WireMessage> {
    let (code, message) = match error {
        "Session busy" | "PIN verification busy" | "Host already connected" => {
            (ErrorCode::PeerRejected, "Host already connected")
        }
        "No monitor" | "Interactive desktop unavailable" => (
            ErrorCode::DesktopAccessDenied,
            "Interactive desktop unavailable",
        ),
        CAPTURE_UNAVAILABLE => (ErrorCode::DesktopAccessDenied, CAPTURE_UNAVAILABLE),
        "Host disabled" => (ErrorCode::PeerRejected, "Host disabled"),
        SIGN_IN_DATA_UNAVAILABLE => (ErrorCode::Internal, SIGN_IN_DATA_UNAVAILABLE),
        "Connection declined" => return Some(inbound_declined()),
        _ => return None,
    };
    Some(WireMessage::Error {
        code,
        message: message.into(),
    })
}

/// Why nobody gets in any more, whatever the sign-in was: this PC has changed since it began.
/// So the answer does not tell whether the PIN or code was right. `restricted`: this PC now
/// lets the peer only view.
fn changed_meanwhile(
    hosting: bool,
    policy_ok: bool,
    expired: bool,
    restricted: bool,
    resumes: bool,
) -> Option<&'static str> {
    if !hosting {
        Some("Host disabled")
    } else if !policy_ok {
        Some("Connection declined")
    } else if (expired || restricted) && !resumes {
        // No fixed answer names these. The viewer reads that the connection was closed, and
        // the next attempt is judged by the new state. One that resumes would go on trying.
        Some("Connection cancelled")
    } else {
        None
    }
}

/// Authentication and enrollment can both follow a long wait for consent.
/// Only a disabled gate can skip verification, and then the final check must
/// not present the tags from before the wait.
async fn renewed_tag_proof(
    policy: Option<PeerTagPolicy>,
    verify: impl Future<Output = R<VerifiedPeer>>,
) -> R<Option<VerifiedPeer>> {
    let policy = policy.ok_or("Connection declined")?;
    if !policy.is_restricted() {
        return Ok(None);
    }
    let current = verify.await.map_err(|_| "Connection declined")?;
    crate::device_access::check_peer_tags(&policy, &current, now_unix()?)?;
    Ok(Some(current))
}

/// A new or resumed session can outlive today's policy. Even without a
/// restriction, renew memberships seen at TLS before storing them for later.
async fn admission_tag_proof(
    peer: &VerifiedPeer,
    policy: Option<PeerTagPolicy>,
    verify: impl Future<Output = R<VerifiedPeer>>,
) -> R<Option<VerifiedPeer>> {
    if !peer.tags.is_empty() && policy.as_ref().is_some_and(|p| !p.is_restricted()) {
        return optional_tag_proof(peer, verify.await).map_err(|_| "Connection declined".into());
    }
    renewed_tag_proof(policy, verify).await
}

/// Admission and later policy edits must see the same evidence. A skipped
/// lookup keeps the original identity and expiry, not its pre-consent tags.
fn apply_session_proof(peer: &mut VerifiedPeer, proof: Option<VerifiedPeer>) {
    match proof {
        Some(current) => *peer = current,
        None => peer.invalidate_tags(),
    }
}

/// The last look before a session opens. An error is the reason that `changed_meanwhile` has
/// for it, or `None` if the credential itself no longer counts.
fn last_check(
    policy_ok: bool,
    device_ok: impl FnOnce() -> bool,
    restricted: impl FnOnce() -> bool,
    resumes: bool,
) -> Result<(), Option<&'static str>> {
    if policy_ok && !device_ok() {
        return Err(None);
    }
    let restricted = policy_ok && restricted();
    if policy_ok && !restricted {
        return Ok(());
    }
    Err(changed_meanwhile(
        true, policy_ok, false, restricted, resumes,
    ))
}

/// The security log entry for a peer that is refused after it tried to sign in, if it is
/// worth one. `policy_ok`: this PC still lets that peer in.
fn refusal_record(
    policy_ok: bool,
    status: AuthStatus,
    mode: AuthMode,
) -> Option<(&'static str, &'static str)> {
    // Approval is the console operator's own decision, and a failed recovery
    // is a dropped connection. Only a refused credential is worth an alert.
    let unattended = !matches!(mode, AuthMode::HostApprovalPopup | AuthMode::SessionResume);
    match status {
        _ if !policy_ok => Some(("blockedPeer", "")),
        AuthStatus::RateLimited => Some(("rateLimited", security::mode_label(mode))),
        AuthStatus::Rejected if unattended => Some(("authFailed", security::mode_label(mode))),
        _ => None,
    }
}

/// Why a connection cannot open yet. A viewer that does not follow a new layout loses its
/// picture for good once the restore gives the display its real size.
fn too_early(
    restored: bool,
    follows_layout: bool,
    resumes: bool,
    client_name: &str,
) -> Option<&'static str> {
    if restored || follows_layout {
        None
    } else if tries_again(resumes, client_name) {
        Some(CONNECTION_CLOSED)
    } else {
        // Asks the user to connect again a little later.
        Some("Interactive desktop unavailable")
    }
}

/// Whether nobody asked for this attempt. The viewer goes on by itself after a lost
/// connection, but not after an answer.
fn tries_again(resumes: bool, client_name: &str) -> bool {
    resumes || tailnet_desk_service::is_reconnect_client_name(client_name)
}

/// What to say if there is no monitor at all. One may be back the next time.
fn no_monitor(resumes: bool, client_name: &str) -> &'static str {
    if tries_again(resumes, client_name) {
        CONNECTION_CLOSED
    } else {
        "No monitor"
    }
}

/// What to say if the screens cannot be read. They may well be ready the next time.
fn no_capture(locked: bool, resumes: bool, client_name: &str) -> &'static str {
    if tries_again(resumes, client_name) {
        CONNECTION_CLOSED
    } else if locked {
        DESKTOP_UNAVAILABLE
    } else {
        CAPTURE_UNAVAILABLE
    }
}

/// Whether the screens that were announced are still the real ones. A session that waits
/// for its viewer keeps the mode it chose, and restores it only when a new sign-in ends it.
fn still_announced(
    announced: &[MonitorInfo],
    restored: impl FnOnce() -> bool,
    live: impl FnOnce() -> Option<Vec<MonitorInfo>>,
) -> bool {
    // The sizes mean nothing before the restore has ended.
    restored() && live().is_some_and(|live| privacy::same_screens(announced, &live))
}

/// Pass a result on. If it turns the viewer away, tell the viewer why first.
async fn explained<T>(stream: &mut (impl tokio::io::AsyncWrite + Unpin), result: R<T>) -> R<T> {
    if let Some(answer) = result.as_ref().err().and_then(|e| refusal(e)) {
        let _ = write(stream, answer).await;
    }
    result
}

async fn approval_reply(
    reader: &mut (impl AsyncRead + Unpin),
    reply: oneshot::Receiver<ApprovalReply>,
) -> R<ApprovalReply> {
    // No further wire data is legal until the AuthResponse. EOF and early data revoke the request.
    let mut byte = [0];
    tokio::select! {
        biased;
        _=reader.read(&mut byte)=>Err(CONNECTION_CLOSED.into()),
        result=reply=>Ok(result.unwrap_or_default())
    }
}

/// The secrets and negotiated handshake context of one `AuthRequest`.
/// Both secrets are wiped when the attempt ends.
struct AuthSecrets {
    token: Option<Zeroizing<String>>,
    otp: Option<Zeroizing<String>>,
    /// Whether `EXT_AUTH_TOTP_OTC` was negotiated during `Hello` / `HelloAck`.
    totp_otc: bool,
    /// Whether the requested `AuthMode` was advertised in `HelloAck`.
    advertised: bool,
}

const DESKTOP_UNAVAILABLE: &str = "Interactive desktop unavailable";
/// The service sends the same text.
const CAPTURE_UNAVAILABLE: &str = "Screen capture unavailable";
/// The stored PIN or codes could not be read or written. Nobody failed to sign in then.
/// The service sends the same text.
pub(crate) const SIGN_IN_DATA_UNAVAILABLE: &str = "Sign-in data unavailable";

#[derive(Default)]
struct AuthOutcome {
    retry_after_secs: Option<u32>,
    approval_timed_out: bool,
    /// The accepted credential only permits viewing.
    view_only: bool,
    /// True only when TOTP was verified during this login handshake.
    otp_verified: bool,
}

impl AuthOutcome {
    fn approval(&mut self, auth: &mut DeviceAuth, reply: ApprovalReply) -> AuthStatus {
        auth.approve(match reply {
            ApprovalReply::Decided(decision) => decision,
            ApprovalReply::TimedOut => {
                self.approval_timed_out = true;
                ApprovalDecision::Denied
            }
        })
    }

    fn rejection(
        &self,
        status: AuthStatus,
        mode: AuthMode,
        hosting: bool,
        policy_ok: bool,
        expired: bool,
        restricted: bool,
    ) -> R<WireMessage> {
        // Expiry of the verified identity can itself end the prompt. Keep
        // the timeout on the wire without relaxing admission or policy checks.
        if let Some(reason) = changed_meanwhile(
            hosting,
            policy_ok,
            expired && !self.approval_timed_out,
            restricted,
            mode == AuthMode::SessionResume,
        ) {
            return Err(reason.into());
        }
        Ok(WireMessage::AuthResponse {
            status: if status == AuthStatus::RateLimited {
                status
            } else {
                AuthStatus::Rejected
            },
            session_id: None,
            retry_after_secs: self.retry_after_secs,
            resume_token: None,
            remember_until_unix: None,
            reason: self.approval_timed_out.then(|| APPROVAL_TIMED_OUT.into()),
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn verify_unattended_attempt_full(
    limiter: &mut tailnet_desk_tailnet::AuthRateLimiter,
    peer: &VerifiedPeer,
    mode: AuthMode,
    advertised: bool,
    totp_otc: bool,
    credential: Option<&tailnet_desk_tailnet::PinCredential>,
    store: Option<&tailnet_desk_service::HostStore>,
    token: Option<&str>,
    otp_raw: Option<&str>,
    now: u64,
    locked: impl Fn() -> bool,
) -> R<(Result<bool, u64>, bool, bool)> {
    if peer.is_expired(now) {
        return Err("Peer verification expired".into());
    }
    let mut unreadable = false;
    let mut view_only = false;
    let mut otp_verified = false;
    // Codes and OTPs work once, so look at the screen again right before one is used up. The
    // answer must not tell whether the PIN was right.
    let by_pin = mode == AuthMode::UnattendedPin;
    let mut locked_meanwhile = false;
    // Enforce advertised mode, negotiated extension, live policy, and credentials
    // inside the per-peer rate limiter so unnegotiated modes and policy mismatches
    // (e.g. bare UnattendedPin on a TotpOnly host) also accumulate failures.
    let verdict = security::attempt(limiter, peer, now, || {
        if !advertised {
            return Some(false);
        }
        if !by_pin && locked() {
            locked_meanwhile = true;
            return None;
        }
        // None indicates an unavailable store, which must not penalize this peer.
        let access = store.and_then(|store| {
            store
                .verify_unattended_credentials(mode, totp_otc, token, otp_raw, now, false, |pin| {
                    let right = credential.is_some_and(|c| c.verify(pin));
                    locked_meanwhile = otp_raw.is_some() && locked();
                    right && !locked_meanwhile
                })
                .inspect_err(|error| tracing::warn!(?error, "cannot check a sign-in"))
                .ok()
        });
        if locked_meanwhile {
            return None;
        }
        unreadable = access.is_none();
        Some(access?.is_some_and(|consumed| {
            view_only |= consumed.view_only;
            otp_verified = consumed.otp_verified;
            true
        }))
    });
    if locked_meanwhile {
        return Err(DESKTOP_UNAVAILABLE.into());
    }
    if unreadable {
        return Err(SIGN_IN_DATA_UNAVAILABLE.into());
    }
    Ok((verdict, view_only, otp_verified))
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn verify_unattended_attempt(
    limiter: &mut tailnet_desk_tailnet::AuthRateLimiter,
    peer: &VerifiedPeer,
    mode: AuthMode,
    advertised: bool,
    totp_otc: bool,
    credential: Option<&tailnet_desk_tailnet::PinCredential>,
    store: Option<&tailnet_desk_service::HostStore>,
    token: Option<&str>,
    otp_raw: Option<&str>,
    now: u64,
) -> (Result<bool, u64>, bool) {
    let (verdict, view_only, _) = verify_unattended_attempt_full(
        limiter,
        peer,
        mode,
        advertised,
        totp_otc,
        credential,
        store,
        token,
        otp_raw,
        now,
        || false,
    )
    .unwrap();
    (verdict, view_only)
}

/// Success carries the settled view mode in `reason`, so the viewer never shows
/// control that this host will not grant. `view_only_cap` is the permanent
/// limit; the owner's own switch stays liftable and is reported as plain viewing.
pub(crate) fn accepted_reply(
    info: &SessionInfoDto,
    view_only_cap: bool,
    resume_token: Option<String>,
    remember_until_unix: Option<u64>,
) -> WireMessage {
    WireMessage::AuthResponse {
        status: AuthStatus::Accepted,
        session_id: Some(info.session_id.clone()),
        retry_after_secs: None,
        resume_token,
        remember_until_unix,
        reason: Some(HostView::new(info.view_only, view_only_cap).as_str().into()),
    }
}

fn merge_credential_limit(info: &mut SessionInfoDto, view_only: bool) {
    info.view_only |= view_only;
}

const APPROVAL_COOLDOWN_BASE_SECS: u64 = 30;
const APPROVAL_COOLDOWN_MAX_SECS: u64 = 3600;
const APPROVAL_STRIKE_RESET: Duration = Duration::from_secs(3600);
const MAX_APPROVAL_COOLDOWN_ENTRIES: usize = 1024;

struct ApprovalCooldownEntry {
    strikes: u32,
    cooldown_until: Instant,
    last_strike: Instant,
}

#[derive(Default)]
struct ApprovalGateInner {
    in_flight: HashMap<String, Instant>,
    cooldowns: HashMap<String, ApprovalCooldownEntry>,
    superseded: HashSet<String>,
}

/// Per-peer concurrency guard and escalating cooldown for in-app approval prompts,
/// plus clean superseding when another authenticated session activates.
#[derive(Default)]
struct ApprovalGate {
    inner: Mutex<ApprovalGateInner>,
}

struct ApprovalInFlightGuard<'a> {
    gate: &'a ApprovalGate,
    peer_id: String,
    active: bool,
}

impl Drop for ApprovalInFlightGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut inner = self.gate.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.in_flight.remove(&self.peer_id);
        }
    }
}

impl ApprovalGate {
    fn prune_locked(inner: &mut ApprovalGateInner, now: Instant) {
        inner
            .cooldowns
            .retain(|_, e| now < e.cooldown_until + APPROVAL_STRIKE_RESET);
        if inner.superseded.len() > MAX_APPROVAL_COOLDOWN_ENTRIES {
            inner.superseded.clear();
        }
    }

    fn begin<'a>(
        &'a self,
        peer_id: &str,
        window: Duration,
        now: Instant,
    ) -> Result<ApprovalInFlightGuard<'a>, u64> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_locked(&mut inner, now);
        if let Some(&deadline) = inner.in_flight.get(peer_id) {
            let rem = deadline.saturating_duration_since(now);
            let secs = rem.as_secs() + u64::from(rem.subsec_nanos() > 0);
            return Err(secs.max(1));
        }
        if let Some(entry) = inner.cooldowns.get(peer_id) {
            if entry.cooldown_until > now {
                let rem = entry.cooldown_until.saturating_duration_since(now);
                let secs = rem.as_secs() + u64::from(rem.subsec_nanos() > 0);
                return Err(secs.max(1));
            }
        }
        inner.in_flight.insert(peer_id.to_owned(), now + window);
        Ok(ApprovalInFlightGuard {
            gate: self,
            peer_id: peer_id.to_owned(),
            active: true,
        })
    }

    fn record_strike(&self, peer_id: &str, now: Instant) -> u64 {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_locked(&mut inner, now);
        if !inner.cooldowns.contains_key(peer_id)
            && inner.cooldowns.len() >= MAX_APPROVAL_COOLDOWN_ENTRIES
        {
            if let Some(victim) = inner
                .cooldowns
                .iter()
                .min_by_key(|(_, e)| (e.cooldown_until > now, e.cooldown_until, e.last_strike))
                .map(|(k, _)| k.clone())
            {
                inner.cooldowns.remove(&victim);
            }
        }
        let entry = inner
            .cooldowns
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

    fn clear_cooldown(&self, peer_id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.cooldowns.remove(peer_id);
    }

    fn take_superseded(&self, request_id: &str) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.superseded.remove(request_id)
    }

    /// Cancels all pending approval popups after another authenticated session
    /// takes ownership of the host, marking them superseded so waiting peers
    /// receive `"Host already connected"` instead of an operator-denial strike.
    fn supersede_pending(&self, state: &AppState) {
        let pending = state.pending_approvals().unwrap_or_default();
        if pending.is_empty() {
            return;
        }
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            for dto in &pending {
                inner.superseded.insert(dto.request_id.clone());
            }
        }
        for dto in pending {
            let _ = state.respond_approval(&dto.request_id, false, false);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn request_approval_with_gate<S, E>(
    state: &AppState,
    approvals: &ApprovalGate,
    peer: &VerifiedPeer,
    host_generation: u64,
    has_offer: bool,
    auth: &mut DeviceAuth,
    stream: &mut S,
    outcome: &mut AuthOutcome,
    admit: impl FnOnce(&VerifiedPeer) -> Option<EffectiveInboundPolicy>,
    notify: E,
) -> R<AuthStatus>
where
    S: AsyncRead + Unpin,
    E: FnOnce(&PendingApprovalDto) -> R<()>,
{
    let Some(policy) = admit(peer) else {
        return Err("Connection declined".into());
    };
    if !has_offer && state.lock()?.host_session().is_some() {
        return Err("Host already connected".into());
    }
    let limit = peer
        .approval_window(now_unix()?)
        .ok_or("Peer verification expired")?;
    let _slot = match approvals.begin(&peer.peer_id, limit, Instant::now()) {
        Ok(slot) => slot,
        Err(retry_after) => {
            outcome.retry_after_secs = Some(u32::try_from(retry_after).unwrap_or(u32::MAX));
            return Ok(AuthStatus::RateLimited);
        }
    };
    let (dto, reply) = state.approval_checked(
        peer.clone(),
        host_generation,
        auth.can_remember(),
        auth.view_only,
        |_| Some(policy),
    )?;
    // Recheck after publication so a session that activated concurrently never
    // leaves an orphaned popup behind.
    if !has_offer && state.lock()?.host_session().is_some() {
        let _ = state.respond_approval(&dto.request_id, false, false);
        return Err("Host already connected".into());
    }
    let result = match notify(&dto) {
        Ok(()) => approval_reply(stream, reply).await,
        Err(err) => Err(err),
    };
    if approvals.take_superseded(&dto.request_id) {
        return Err("Host already connected".into());
    }
    match result {
        Err(err) => {
            let _ = state.respond_approval(&dto.request_id, false, false);
            if err == CONNECTION_CLOSED {
                approvals.record_strike(&peer.peer_id, Instant::now());
            }
            Err(err)
        }
        Ok(ApprovalReply::TimedOut) => {
            approvals.record_strike(&peer.peer_id, Instant::now());
            Ok(outcome.approval(auth, ApprovalReply::TimedOut))
        }
        Ok(ApprovalReply::Decided(decision)) => {
            if matches!(
                decision,
                ApprovalDecision::Once | ApprovalDecision::AllowRemember
            ) {
                approvals.clear_cooldown(&peer.peer_id);
            } else {
                approvals.record_strike(&peer.peer_id, Instant::now());
            }
            Ok(outcome.approval(auth, ApprovalReply::Decided(decision)))
        }
    }
}

/// `pin_generation` is the sign-in policy that the offered modes were read under.
#[allow(clippy::too_many_arguments)]
async fn authorize(
    app: &AppHandle,
    peer: &VerifiedPeer,
    host_generation: u64,
    pin_generation: u64,
    auth: &mut DeviceAuth,
    secrets: AuthSecrets,
    stream: &mut TailnetTlsStream,
    outcome: &mut AuthOutcome,
    approvals: &ApprovalGate,
    has_offer: bool,
) -> R<AuthStatus> {
    let state = app.state::<AppState>();
    let mode = auth.mode;
    let AuthSecrets {
        token: pin,
        otp,
        totp_otc,
        advertised,
    } = secrets;
    if mode == AuthMode::RememberedDevice {
        return Ok(if advertised {
            auth.verify(pin.as_deref().map(String::as_str), now_unix()?)
        } else {
            AuthStatus::Rejected
        });
    }
    if mode == AuthMode::HostApprovalPopup {
        if !advertised {
            return Ok(AuthStatus::Rejected);
        }
        return request_approval_with_gate(
            &state,
            approvals,
            peer,
            host_generation,
            has_offer,
            auth,
            stream,
            outcome,
            |peer| admit_inbound(app, peer),
            |dto| {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.show();
                    let _ = w.unminimize();
                    let _ = w.set_focus();
                }
                app.emit_to("main", "tailnet://approval-requested", dto)
                    .map_err(|_| "Approval unavailable".into())
            },
        )
        .await;
    }
    if !matches!(
        mode,
        AuthMode::UnattendedPin | AuthMode::TotpOnly | AuthMode::OneTimeCode
    ) {
        return Ok(AuthStatus::Rejected);
    }
    // The viewer may have waited at the challenge. A policy change must not
    // let a now-blocked device consume an OTP or a one-time code.
    if admit_inbound(app, peer) != Some(EffectiveInboundPolicy::Normal) {
        security::record_peer(app, SecurityLogBucket::Alert, "blockedPeer", peer, "");
        return Err("Connection declined".into());
    }
    let credential = sign_in_settings(&state, host_generation, pin_generation)?;
    let store = crate::device_access::local_store(app).ok();
    let original = credential.clone();
    let limiter = state.limiter.clone();
    let verified = peer.clone();
    let permit = state
        .pin_gate
        .clone()
        .try_acquire_owned()
        .map_err(|_| "PIN verification busy")?;
    let (verdict, view_only, otp_verified) = blocking(move || {
        let _permit = permit;
        let now = now_unix()?;
        let mut limiter = limiter.lock().map_err(|_| "Limiter unavailable")?;
        verify_unattended_attempt_full(
            &mut limiter,
            &verified,
            mode,
            advertised,
            totp_otc,
            credential.as_deref(),
            store.as_ref(),
            pin.as_deref().map(String::as_str),
            otp.as_deref().map(String::as_str),
            now,
            || query_active_input_desktop().ok() != Some(DesktopKind::Default),
        )
    })
    .await?;
    let (hosting, unchanged) =
        sign_in_settings_hold(&state, host_generation, pin_generation, original.as_ref())?;
    let status = match verdict {
        Ok(true) => {
            outcome.view_only |= view_only;
            outcome.otp_verified = otp_verified;
            AuthStatus::Accepted
        }
        Err(delay) => {
            outcome.retry_after_secs = Some(u32::try_from(delay).unwrap_or(u32::MAX));
            AuthStatus::RateLimited
        }
        Ok(false) => AuthStatus::Rejected,
    };
    // The settings of the sign-in count like a limit that was set meanwhile.
    if let Some(reason) = changed_meanwhile(hosting, true, false, !unchanged, false) {
        if let Some((event, detail)) = refusal_record(true, status, mode) {
            security::record_peer(app, SecurityLogBucket::Alert, event, peer, detail);
        }
        return Err(reason.into());
    }
    Ok(status)
}

/// The PIN that counts for an attempt. A change of the policy after this point bumps the
/// generation, and the attempt is then refused whatever it verified.
pub(crate) fn sign_in_settings(
    state: &AppState,
    host_generation: u64,
    pin_generation: u64,
) -> R<Option<Arc<tailnet_desk_tailnet::PinCredential>>> {
    let s = state.lock()?;
    if s.disarming()
        || s.host
            .as_ref()
            .is_none_or(|h| h.generation != host_generation)
    {
        return Err("Host disabled".into());
    }
    // It has changed already. Stop before a one-time code is used up in vain.
    if s.pin_generation != pin_generation {
        return Err("Connection cancelled".into());
    }
    Ok(match &s.credential {
        Some((scope, value)) if s.host.as_ref().is_some_and(|h| h.scope == *scope) => {
            Some(value.clone())
        }
        _ => None,
    })
}

/// Whether this PC still hosts, and whether the settings of the sign-in are the same.
pub(crate) fn sign_in_settings_hold(
    state: &AppState,
    host_generation: u64,
    pin_generation: u64,
    original: Option<&Arc<tailnet_desk_tailnet::PinCredential>>,
) -> R<(bool, bool)> {
    let current = state.lock()?;
    let hosting = !current.disarming()
        && current
            .host
            .as_ref()
            .is_some_and(|h| h.generation == host_generation);
    let unchanged = current.pin_generation == pin_generation
        && match (original, &current.credential) {
            (Some(original), Some((_, value))) => Arc::ptr_eq(value, original),
            (Some(_), None) => false,
            (None, _) => true,
        };
    Ok((hosting, unchanged))
}

/// Post-authentication admission decision evaluated once after refreshed peer
/// policy, desktop availability, expiry, and hosting checks complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PostAuthAction {
    Proceed,
    DesktopUnavailable,
    Reject,
}

fn post_auth_action(
    status: AuthStatus,
    policy_still_ok: bool,
    desktop_default: bool,
    restricted: bool,
    expired: bool,
    hosting: bool,
) -> PostAuthAction {
    if status == AuthStatus::Accepted && policy_still_ok && !desktop_default {
        return PostAuthAction::DesktopUnavailable;
    }
    if status == AuthStatus::Accepted
        && policy_still_ok
        && !restricted
        && desktop_default
        && !expired
        && hosting
    {
        PostAuthAction::Proceed
    } else {
        PostAuthAction::Reject
    }
}

/// Acquires the sole host reservation slot for an authenticated non-resume
/// sign-in. Fails closed with `DESKTOP_UNAVAILABLE` if the desktop is not
/// `Default`, ensuring normal sign-ins never enter `open_session` with
/// `reservation == None`.
pub(crate) fn reserve_post_auth(state: &AppState, desktop_default: bool) -> R<Reservation> {
    if !desktop_default {
        return Err(DESKTOP_UNAVAILABLE.into());
    }
    state.reserve()
}

/// Opens the session unless the settings of its sign-in have changed. Returns the policy
/// that its ticket has to be bound to.
pub(crate) fn open_session(
    state: &AppState,
    reservation: Option<Reservation>,
    session: Session,
    host_generation: u64,
    pin_generation: u64,
    check: impl FnOnce() -> bool,
) -> R<Option<u64>> {
    let policy = match session.host_auth_mode {
        Some(mode) => policy_generation(mode, pin_generation),
        None => Some(pin_generation),
    };
    if let Some(initial) = reservation {
        initial.activate_host_checked(session, host_generation, policy, check)?;
    } else {
        state
            .lock()?
            .replace_waiting_checked(session, host_generation, pin_generation, check)?;
    }
    Ok(policy)
}

// The outer listener can cancel this future during any await. Keep the slot
// occupied until the input guard has released the previous session's keys.
struct IncomingSession<'a> {
    app: &'a AppHandle,
    id: Option<String>,
    peer: VerifiedPeer,
    /// This sign-in replaced a waiting session. If it does not get a session of
    /// its own, the PC still has to be locked for the old one.
    owes_lock: bool,
}
impl Drop for IncomingSession<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let view_only = self.app.state::<AppState>().lock().ok().and_then(|s| {
                s.host_session()
                    .filter(|info| info.session_id == id)
                    .map(|info| info.view_only)
            });
            // Only a session that was still registered ended here. One that the
            // console operator disconnected is already gone.
            if finish(self.app, &id) {
                security::session_ended(self.app, &self.peer, &id, view_only.unwrap_or(false));
            }
        } else if self.owes_lock {
            security::lock_after_waiting(self.app);
        }
    }
}

impl IncomingSession<'_> {
    fn disconnected(&mut self, generation: u64, reason: &str) -> R<()> {
        let Some(id) = self.id.as_deref() else {
            return Ok(());
        };
        if query_active_input_desktop().ok() != Some(DesktopKind::Default) {
            return Ok(());
        }
        let Some(policy) = crate::device_access::local_store(self.app)
            .ok()
            .and_then(|s| s.peer_tag_policy().ok())
        else {
            return Ok(());
        };
        let state = self.app.state::<AppState>();
        let (slot, info) = {
            let mut inner = state.lock()?;
            let Some(waiting) = inner.wait_for_resume_checked(id, generation, &policy, reason)
            else {
                return Ok(());
            };
            state.transfers.stop_session(id);
            waiting
        };
        self.id = None;
        let app = self.app.clone();
        let peer = self.peer.clone();
        let state = state.inner().clone();
        tokio::spawn(async move {
            if let Some(ended) = crate::state::resume::wait_ended(&state, slot).await {
                session_changed(&app, &ended.info);
                security::waiting_session_ended(&app, &peer, &ended.info, ended.ending);
            }
        });
        session_changed(self.app, &info);
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn incoming(
    app: &AppHandle,
    host_generation: u64,
    mut stream: TailnetTlsStream,
    peer: VerifiedPeer,
    fp: &str,
    first: WireMessage,
    permit: PreAuthPermit,
    approvals: &ApprovalGate,
) -> R<()> {
    let state = app.state::<AppState>();
    let WireMessage::Hello {
        protocol_version,
        client_name,
        peer_id,
        capabilities,
        extensions: offered,
        extra_extensions: extra,
    } = first
    else {
        return Err("Expected hello".into());
    };
    if protocol_version != PROTOCOL_VERSION
        || (!peer_id.is_empty() && peer_id != peer.peer_id)
        || peer.is_expired(now_unix()?)
    {
        return Err("Invalid peer".into());
    }
    // First of all checks: a refused peer must not learn whether this host is busy.
    let Some(inbound_policy) = admit_inbound(app, &peer) else {
        security::record_peer(app, SecurityLogBucket::Alert, "blockedPeer", &peer, "");
        return write(&mut stream, inbound_declined()).await;
    };
    let allow_pin = inbound_policy == EffectiveInboundPolicy::Normal;
    let selected = negotiate_inapp_host(&offered, &extra);
    let can_resume = selected.iter().any(|e| e == EXT_SESSION_RESUME);
    let totp_otc = selected.iter().any(|e| e == EXT_AUTH_TOTP_OTC);
    let store = crate::device_access::local_store(app).ok();
    let offer_res = {
        let inner = state.lock()?;
        let now = now_unix()?;
        if inner.disarming()
            || store
                .as_ref()
                .is_some_and(|s| !s.permits_reconnect(&client_name, now))
        {
            Err("Connection declined".to_owned())
        } else {
            inner.offer_resume(&peer, host_generation, can_resume)
        }
    };
    let offer = match offer_res {
        Ok(slot) => slot.filter(|slot| {
            inbound_policy == EffectiveInboundPolicy::Normal
                || slot.auth_mode == AuthMode::HostApprovalPopup
        }),
        Err(err) if err == "Connection declined" => {
            return write(&mut stream, inbound_declined()).await;
        }
        Err(err) => return explained(&mut stream, Err(err)).await,
    };
    // The session before this one may still be restoring a display. Its real size
    // comes a moment later. Nobody is connected yet, so a short wait holds up nothing.
    let restored = blocking(|| Ok(privacy::sizes_are_final(Duration::from_secs(3)))).await?;
    let follows = selected.iter().any(|e| e == EXT_VIRTUAL_DISPLAY);
    if let Some(answer) = too_early(restored, follows, offer.is_some(), &client_name) {
        tracing::info!("connection put off while a display is still being restored");
        return explained(&mut stream, Err(answer.into())).await;
    }
    let opened = blocking(|| {
        let mut source = MultiMonitorCaptureManager::new().map_err(|e| e.to_string())?;
        let monitors = source.list_monitors().map_err(|e| e.to_string())?;
        Ok((source, monitors))
    })
    .await;
    let (mut source, monitors) = match opened {
        Ok(opened) => opened,
        Err(error) => {
            tracing::warn!(%error, "the screens cannot be captured for a new connection");
            let locked = query_active_input_desktop().ok() != Some(DesktopKind::Default);
            let answer = no_capture(locked, offer.is_some(), &client_name);
            return explained(&mut stream, Err(answer.into())).await;
        }
    };
    if monitors.is_empty() && !selected.iter().any(|e| e == EXT_VIRTUAL_DISPLAY) {
        let answer = no_monitor(offer.is_some(), &client_name);
        return explained(&mut stream, Err(answer.into())).await;
    }
    let (mut modes, pin_generation) = {
        let inner = state.lock()?;
        (inner.config().auth_modes, inner.pin_generation)
    };
    if !allow_pin {
        modes.retain(|m| *m != AuthMode::UnattendedPin);
    }
    // Every unattended mode needs the peer's policy to allow it, like the PIN.
    let (totp_required_with_pin, one_time_code_active) = if allow_pin {
        security::Unattended::read(store.as_ref(), now_unix()?).advertise(&mut modes, totp_otc)
    } else {
        (false, false)
    };
    if offer.is_some() {
        modes.insert(0, AuthMode::SessionResume);
    }
    // A session that was only viewing stays that way when it is recovered. A one-time code
    // may have set that without the viewer asking for it, and a change of the view may have
    // been lost with the connection. The stricter view applies, and the answer names it.
    // The current view and the permanent limit are restored separately.
    let (resumes_view_only, resumes_view_only_cap) = offer
        .as_ref()
        .map_or((false, false), |slot| slot.restored_view());
    let desktop = query_active_input_desktop().map_err(|e| e.to_string())?;
    if desktop != DesktopKind::Default {
        return explained(&mut stream, Err(DESKTOP_UNAVAILABLE.into())).await;
    }
    // The owner's per-peer limit applies whatever the viewer asked for, so the
    // approval prompt, a device grant and the session all describe viewing.
    let viewer_only = capabilities.contains(&Capability::ViewOnly)
        || crate::device_access::peer_view_only(app, &peer);
    let device_attempt = if allow_pin && selected.iter().any(|ext| ext == EXT_REMEMBER_DEVICE) {
        let host_id = state
            .lock()?
            .host
            .as_ref()
            .and_then(|h| h.scope.self_peer_id.clone());
        let now = now_unix()?;
        store.clone().and_then(|store| {
            DeviceAttempt::prepare(store, &peer, host_id.as_deref(), fp, viewer_only, now)
        })
    } else {
        None
    };
    if device_attempt
        .as_ref()
        .is_some_and(DeviceAttempt::can_reconnect)
    {
        modes.push(AuthMode::RememberedDevice);
    }
    let mut info = info(
        String::new(),
        &peer,
        monitors,
        desktop,
        viewer_only,
        QualityProfile::Auto,
    )?;
    info.is_host = true;
    info.capabilities = selected;
    if !info.monitors.is_empty() {
        info.open_monitor_ids = vec![info.active_monitor_id];
    }
    let (extensions, extra_extensions) = split_extensions(&info.capabilities);
    write(
        &mut stream,
        WireMessage::HelloAck {
            protocol_version: PROTOCOL_VERSION,
            host_name: "TailnetDesk".into(),
            host_fingerprint_sha256: fp.into(),
            auth_modes: modes.clone(),
            totp_required_with_pin,
            one_time_code_active,
            monitors: info.monitors.clone(),
            active_desktop: desktop,
            extensions,
            extra_extensions,
        },
    )
    .await?;
    let WireMessage::AuthRequest {
        mode,
        pin_or_token,
        otp_code,
        ..
    } = timeout(Duration::from_secs(5), auth_read(&mut stream))
        .await
        .map_err(|_| "Authentication timeout")??
    else {
        return Err("Expected authentication".into());
    };
    // The PC may have been locked since the answer above. Nothing is used up then.
    if query_active_input_desktop().ok() != Some(DesktopKind::Default) {
        return explained(&mut stream, Err(DESKTOP_UNAVAILABLE.into())).await;
    }
    let secrets = AuthSecrets {
        token: pin_or_token.map(Zeroizing::new),
        otp: otp_code.map(Zeroizing::new),
        totp_otc,
        advertised: modes.contains(&mode),
    };
    if !allow_pin && !matches!(mode, AuthMode::HostApprovalPopup | AuthMode::SessionResume) {
        return Err("Authentication mode unavailable".into());
    }
    let resumes_otp_verified = offer.as_ref().is_some_and(|slot| slot.otp_verified);
    if mode == AuthMode::SessionResume && resumes_view_only {
        info.view_only = true;
    }
    let effective_auth_mode = if mode == AuthMode::SessionResume {
        offer
            .as_ref()
            .map_or(AuthMode::HostApprovalPopup, |slot| slot.auth_mode)
    } else {
        mode
    };
    let permits = |policy: Option<EffectiveInboundPolicy>| {
        policy.is_some_and(|access| host_mode_permitted(access, Some(effective_auth_mode)))
    };
    // A one-time code is spent by this session and can never enroll the device.
    let device_attempt = device_attempt.filter(|_| mode != AuthMode::OneTimeCode);
    let mut auth = DeviceAuth::new(mode, viewer_only, device_attempt);
    // Neither a partial handshake nor an auxiliary stream can monopolize
    // the sole desktop reservation. Approval still runs at most once.
    let mut owner = IncomingSession {
        app,
        id: None,
        peer: peer.clone(),
        owes_lock: false,
    };
    let mut offer = offer;
    let mut outcome = AuthOutcome::default();
    let resumes = mode == AuthMode::SessionResume;
    let status = if resumes {
        drop(permit);
        if let Some(slot) = offer.take() {
            info.session_id = slot.id.clone();
            let accepted = crate::state::resume::retry_busy_devices(|| {
                // A ticket without a device lease still needs this socket's
                // admission under the rules in force after HelloAck.
                if peer.is_expired(now_unix()?) || !permits(admit_inbound(app, &peer)) {
                    return Err("Connection declined".into());
                }
                state.lock()?.consume_ticket(
                    &slot,
                    &peer,
                    host_generation,
                    &info,
                    &capabilities,
                    secrets.token.as_deref().map(String::as_str),
                )
            })
            .await?;
            drop(secrets);
            owner.id = Some(slot.id);
            if accepted {
                AuthStatus::Accepted
            } else {
                AuthStatus::Rejected
            }
        } else {
            let status = authorize(
                app,
                &peer,
                host_generation,
                pin_generation,
                &mut auth,
                secrets,
                &mut stream,
                &mut outcome,
                approvals,
                false,
            )
            .await;
            explained(&mut stream, status).await?
        }
    } else {
        drop(permit);
        let status = authorize(
            app,
            &peer,
            host_generation,
            pin_generation,
            &mut auth,
            secrets,
            &mut stream,
            &mut outcome,
            approvals,
            offer.is_some(),
        )
        .await;
        explained(&mut stream, status).await?
    };
    merge_credential_limit(&mut info, outcome.view_only);
    // Nothing the viewer sends later can lift a limit that the credential set.
    let view_only_cap = outcome.view_only || (resumes && resumes_view_only_cap);
    // Approval may have taken almost the full prompt lifetime. Do not open a
    // session (including a resume) on the tags seen before authentication.
    let mut peer = peer;
    let evidence = if status != AuthStatus::Accepted {
        Some(peer.tags.as_slice())
    } else {
        let policy = store.as_ref().and_then(|s| s.peer_tag_policy().ok());
        match admission_tag_proof(&peer, policy, refresh_verified_peer(&peer)).await {
            Ok(proof) => {
                apply_session_proof(&mut peer, proof);
                Some(peer.tags.as_slice())
            }
            Err(_) => None,
        }
    };
    let admission = || {
        store.as_ref()?.admit_inbound(
            &peer.tailnet_name,
            &peer.peer_id,
            peer.tag_evidence_suffix(),
            evidence?,
        )
    };
    let post_policy = admission();
    let policy_still_ok = permits(post_policy);
    let desktop_default = query_active_input_desktop().ok() == Some(DesktopKind::Default);
    let hosting = {
        let s = state.lock()?;
        !s.disarming()
            && s.host
                .as_ref()
                .is_some_and(|h| h.generation == host_generation)
    };
    let expired = peer.is_expired(now_unix()?);
    // The owner may have restricted this peer while it was authenticating.
    let restricted = !info.view_only && crate::device_access::peer_view_only(app, &peer);
    match post_auth_action(
        status,
        policy_still_ok,
        desktop_default,
        restricted,
        expired,
        hosting,
    ) {
        PostAuthAction::DesktopUnavailable => {
            // The credential was right. Do not let the viewer look for a mistake in it.
            return explained(&mut stream, Err(DESKTOP_UNAVAILABLE.into())).await;
        }
        PostAuthAction::Reject => {
            if let Some((event, detail)) = refusal_record(policy_still_ok, status, mode) {
                security::record_peer(app, SecurityLogBucket::Alert, event, &peer, detail);
            }
            let rejection =
                outcome.rejection(status, mode, hosting, policy_still_ok, expired, restricted);
            let answer = explained(&mut stream, rejection).await?;
            return write(&mut stream, answer).await;
        }
        PostAuthAction::Proceed => {}
    }
    // Acquire the host reservation only after auth, refreshed policy, desktop,
    // expiry, and hosting checks all succeed. Non-resume sign-ins always hold a
    // `Reservation`; `None` is strictly for `SessionResume`.
    let reservation = if resumes {
        None
    } else if let Some(slot) = offer {
        let now = now_unix()?;
        let taken = state.take_over_waiting(&slot, &peer, host_generation, || {
            store
                .as_ref()
                .is_some_and(|s| s.permits_reconnect(&client_name, now))
        });
        let (retired, initial) = explained(&mut stream, taken).await?;
        if let Some(retired) = retired {
            owner.owes_lock = true;
            session_changed(app, &retired);
            // The same person goes on in a new session, so the PC is not locked yet.
            let ending = crate::state::Ending::Operator;
            security::waiting_session_ended(app, &peer, &retired, ending);
        }
        if !follows {
            let announced = info.monitors.clone();
            let (kept, same) = blocking(move || {
                let restored = || privacy::sizes_are_final(Duration::from_secs(3));
                let same = still_announced(&announced, restored, || source.list_monitors().ok());
                Ok((source, same))
            })
            .await?;
            source = kept;
            if let Some(answer) = too_early(same, follows, false, &client_name) {
                tracing::info!("connection put off, because the screens have changed");
                return explained(&mut stream, Err(answer.into())).await;
            }
        }
        if query_active_input_desktop().ok() != Some(DesktopKind::Default) {
            return explained(&mut stream, Err(DESKTOP_UNAVAILABLE.into())).await;
        }
        info.session_id = initial.id.clone();
        Some(initial)
    } else {
        let initial = explained(&mut stream, reserve_post_auth(&state, desktop_default)).await?;
        info.session_id = initial.id.clone();
        Some(initial)
    };
    let queue = PendingReleaseQueue::for_process();
    queue.retry_pending().map_err(|e| e.to_string())?;
    queue.set_desktop_epoch(0);
    let input = HostSessionGuard::new(Win32InputInjector::with_release_queue(queue));
    let (cancel, stopped) = oneshot::channel();
    let (responses, messages) = mpsc::channel(32);
    let (outbound, frames) = crate::clipboard::channel();
    let mut session = Session::new(info.clone(), Some(responses.clone()), cancel);
    let (devices, mut remember_offer) = if resumes {
        // The ticket was spent before the probe. Recheck the original lease
        // after that wait, not the empty DeviceAuth made for SessionResume.
        drop(auth);
        let inner = state.lock()?;
        let waiting = inner
            .incoming
            .as_ref()
            .filter(|s| s.info.session_id == info.session_id && s.info.state == "reconnecting")
            .ok_or("Session cancelled")?;
        (waiting.devices.clone(), None)
    } else {
        auth.authenticated_client_for(&client_name, &peer, now_unix()?)
    };
    if post_policy != Some(EffectiveInboundPolicy::Normal) {
        remember_offer = None;
    }
    let remember_until_unix = remember_offer.as_ref().map(RememberOffer::until);
    session.devices = devices.clone();
    session.host_auth_mode = Some(effective_auth_mode);
    session.host_otp_verified =
        outcome.otp_verified || (mode == AuthMode::SessionResume && resumes_otp_verified);
    session.host_view_only_cap = view_only_cap;
    session.peer = Some(peer.clone());
    session.host_input = Some(input.clone());
    session.clipboard = Some(outbound);
    let id = info.session_id.clone();
    let session_view_only = info.view_only;
    // Retry a busy device list outside the state lock. At activation, only
    // non-waiting checks may run under the same lock as policy enforcement.
    let permitted_device = device_permitted(&devices, &peer);
    let mut changed = None;
    let check_live_policy = || {
        let result = last_check(
            permits(admission()),
            || permitted_device && device_permission(&devices, &peer) == Some(true),
            || !session_view_only && crate::device_access::peer_view_only(app, &peer),
            resumes,
        );
        changed = result.err().flatten();
        result.is_ok()
    };
    let opened = open_session(
        &state,
        reservation,
        session,
        host_generation,
        pin_generation,
        check_live_policy,
    );
    if opened.is_ok() {
        owner.id = Some(id.clone());
        owner.owes_lock = false;
        approvals.clear_cooldown(&peer.peer_id);
        approvals.supersede_pending(&state);
    }
    let policy = match opened {
        Ok(policy) => policy,
        Err(err) => {
            if err == "Connection declined" {
                if let Some(reason) = changed {
                    if reason == "Connection declined" {
                        security::record_peer(
                            app,
                            SecurityLogBucket::Alert,
                            "blockedPeer",
                            &peer,
                            "",
                        );
                    }
                    // A remembered device that is only limited now is still remembered.
                    return explained(&mut stream, Err(reason.into())).await;
                }
                let _ = write(
                    &mut stream,
                    WireMessage::AuthResponse {
                        status: AuthStatus::Rejected,
                        session_id: None,
                        retry_after_secs: None,
                        resume_token: None,
                        remember_until_unix: None,
                        reason: None,
                    },
                )
                .await;
                return Ok(());
            }
            return explained(&mut stream, Err(err)).await;
        }
    };
    if state.info(&id)?.is_none() || peer.is_expired(now_unix()?) {
        return Err("Session cancelled".into());
    }
    let (devices, info, privacy, cover, curtain) = {
        let mut inner = state.lock()?;
        let s = inner
            .incoming
            .as_mut()
            .filter(|s| s.info.session_id == id)
            .ok_or("Session cancelled")?;
        (
            s.devices.clone(),
            s.info.clone(),
            s.host_display.privacy.clone(),
            s.host_display.curtain.clone(),
            s.host_display.connect(),
        )
    };
    let _hotkey = hotkey::Hotkey::start(app.clone(), id.clone());
    let mut token = can_resume
        .then(|| {
            state
                .lock()?
                .issue_ticket(&id, host_generation, policy, &capabilities)
        })
        .transpose()?;
    session_changed(app, &info);
    if mode != AuthMode::SessionResume {
        security::record_session(
            app,
            "sessionAccepted",
            &peer,
            &info.session_id,
            info.view_only,
        );
    }
    write(
        &mut stream,
        accepted_reply(
            &info,
            view_only_cap || devices.view_only(),
            token.as_mut().map(|t| std::mem::take(&mut **t)),
            remember_until_unix,
        ),
    )
    .await?;
    tailnet_desk_input::wake_console_display(false);
    let (mut reader, writer) = tokio::io::split(stream);
    let mut writer = HostSessionWriter::new(writer);
    let (ctl, commands) = mpsc::channel(16);
    let requests = Arc::<ClipboardQueue>::default();
    let (tx, rx) = video::channel_for(&input);
    let wake_capture = tx.control_waker();
    let (snapshot, current) = watch::channel(Arc::new(SessionSnapshot::initial(&info)));
    let (layouts, live) = watch::channel(info.monitors.clone());
    let (inventory, status) = watch::channel(None);
    // Do not race the resume reader's subscription ACK with initial VDD policy updates.
    let mut restored = snapshot.subscribe();
    let wait_for_restore = mode == AuthMode::SessionResume && !info.monitors.is_empty();
    let (vdd, changes) = mpsc::channel(1);
    let refresh = Arc::new(AtomicBool::new(false));
    let bridge = video::Bridge {
        privacy: privacy.clone(),
        refresh: refresh.clone(),
        snapshot: snapshot.clone(),
        layouts,
    };
    let capture_info = info.clone();
    let video = capabilities.contains(&Capability::H264AnnexB);
    let capture_bridge = bridge.clone();
    tokio::task::spawn_blocking(move || {
        video::capture(source, capture_info, commands, tx, video, capture_bridge)
    });
    let connection = ControlContext {
        wake_capture: &wake_capture,
        privacy,
        cover,
        refresh: refresh.clone(),
        app,
        devices,
        view_only_cap,
        peer: peer.clone(),
        remember_offer,
        responses: responses.clone(),
        current,
        clipboard: requests.clone(),
        vdd,
    };
    let commits = PendingCommits::default();
    let guard = input.clone();
    let supervisor = desktop::Supervisor {
        app,
        info: &info,
        input: &guard,
        responses: responses.clone(),
        snapshot,
        layouts: live,
        inventory: status,
        resumed: wait_for_restore,
    };
    let result = tokio::select! {
        biased;
        _ = stopped => {
            let cause = if state.lock().is_ok_and(|s| s.shutting_down) {
                HostStop::Restart
            } else {
                HostStop::Disconnect
            };
            writer.finish(cause).await;
            Ok(())
        },
        r = reverify(app, &id, peer) => r,
        r = supervisor.run(), if negotiated(&info,EXT_DESKTOP_STATE)=>r,
        r = async {
            if wait_for_restore {
                let _=timeout(Duration::from_secs(3),restored.changed()).await;
            }
            desktop::manage(app,&info,changes,inventory,responses.clone(),refresh.clone()).await
        },if negotiated(&info,EXT_VIRTUAL_DISPLAY)=>r,
        r = read_session_controls(&mut reader, &info, ctl, input,
            || query_active_input_desktop().ok() == Some(DesktopKind::Default), connection.privacy.clone(), Some(connection), &refresh, &commits, Some(&responses)) => r,
        r = privacy::notices(curtain, responses.clone(), |mut state| {
            privacy::publish_curtain(app, &id, &mut state)
        }), if negotiated(&info, EXT_HOST_CURTAIN) => r,
        r = video::host_write(&mut writer, rx, messages, bridge, app, &info, frames) => r,
        never = clipboard_requests(app, &requests) => match never {},
        _ = watch_clipboard(app, &id), if negotiated(&info, EXT_CLIPBOARD_SYNC) => Ok(()),
    };
    if let Some(reason) = result.as_ref().err().filter(|e| transient(e)) {
        owner.disconnected(host_generation, reason)?;
    }
    result
}

async fn watch_clipboard(app: &AppHandle, id: &str) {
    let _ = crate::clipboard::watch(app, id, true).await;
    std::future::pending::<()>().await;
}

/// What waits while another program holds the clipboard of this PC.
struct ClipboardQueue<T = ClipboardRequest> {
    // Whether it is content from the viewer. The others ask for the content of this PC.
    items: Mutex<VecDeque<(bool, T)>>,
    ready: tokio::sync::Notify,
}

impl<T> Default for ClipboardQueue<T> {
    fn default() -> Self {
        Self {
            items: Mutex::default(),
            ready: tokio::sync::Notify::new(),
        }
    }
}

impl<T> ClipboardQueue<T> {
    const PULLS: usize = 2;

    fn change<R>(&self, change: impl FnOnce(&mut VecDeque<(bool, T)>) -> R) -> R {
        let done = change(&mut self.items.lock().unwrap_or_else(|p| p.into_inner()));
        self.ready.notify_one();
        done
    }

    /// The newest content always gets in. It takes the place of older content, but not past
    /// a request in between, which is about what was there before. So at most
    /// `PULLS + 1` items wait. What it replaces is dropped here.
    fn put(&self, content: T) {
        let _old = self.change(|items| {
            let replaces = items.back().is_some_and(|(is_content, _)| *is_content);
            let old = replaces.then(|| items.pop_back());
            items.push_back((true, content));
            old
        });
    }

    /// Gives the request back if too many wait.
    fn ask(&self, request: T) -> Result<(), T> {
        self.change(|items| {
            if items.len() >= Self::PULLS {
                return Err(request);
            }
            items.push_back((false, request));
            Ok(())
        })
    }

    async fn next(&self) -> T {
        loop {
            let first = {
                let mut items = self.items.lock().unwrap_or_else(|p| p.into_inner());
                items.pop_front()
            };
            if let Some((_, item)) = first {
                return item;
            }
            self.ready.notified().await;
        }
    }
}

enum ClipboardRequest {
    Pull(crate::clipboard::Pull, mpsc::Sender<WireMessage>),
    // The guard is dropped once the write has finished, failed or been discarded, also
    // because newer content took its place.
    Receive(
        crate::clipboard::Incoming,
        PendingCommit,
        mpsc::Sender<WireMessage>,
    ),
}

/// Ends the wait of the paste keys behind clipboard content. A viewer that is not told of
/// a failure counts the content as sent, and the next paste would not send it again.
async fn clipboard_received(
    result: R<()>,
    mut commit: PendingCommit,
    responses: &mpsc::Sender<WireMessage>,
) {
    if result.is_ok() {
        return commit.written();
    }
    drop(commit);
    let busy = clipboard_answer::message(clipboard_answer::BUSY);
    let _ = responses.send(busy).await;
}

/// Whether the viewer sends nothing more of this image. It ignores a refusal before that.
fn ends_image(frame: &[u8]) -> bool {
    // Magic, sequence, width, height, total, offset and digest, then the data.
    let number = |at: usize| {
        let bytes = frame.get(FRAME_HEADER_LEN + at..)?.first_chunk::<4>()?;
        usize::try_from(u32::from_be_bytes(*bytes)).ok()
    };
    let (Some(total), Some(offset)) = (number(20), number(24)) else {
        return true;
    };
    offset.saturating_add(frame.len().saturating_sub(FRAME_HEADER_LEN + 60)) >= total
}

// A busy clipboard must not stall heartbeats or spawn an unbounded number of
// decoders. Work is serialized and cancelled along with this transport.
async fn clipboard_requests(app: &AppHandle, requests: &ClipboardQueue) -> Infallible {
    loop {
        match requests.next().await {
            ClipboardRequest::Pull(pull, responses) => {
                if let Err(error) = crate::clipboard::serve_pull(app, pull).await {
                    let _ = respond(&responses, crate::clipboard::pull_answer(&error)).await;
                }
            }
            ClipboardRequest::Receive(payload, commit, responses) => {
                let result = crate::clipboard::receive(app, payload).await;
                clipboard_received(result, commit, &responses).await;
            }
        }
    }
}

// Either the session owner or the reader may end first. Taking the injector
// synchronously prevents a late packet from pressing a key after teardown.
#[derive(Clone)]
pub(crate) struct HostSessionGuard(
    Arc<Mutex<Option<Box<dyn InputInjector>>>>,
    // How often everything was released, by whomever.
    Arc<AtomicU64>,
    Unseen,
    PasteKeys,
);

/// The screens whose picture stands still in the viewer because they cannot be captured.
/// Nobody sees what input would do there.
#[derive(Clone, Default)]
struct Unseen(Arc<watch::Sender<ScreenVisibility>>);

#[derive(Default)]
struct ScreenVisibility {
    hidden: HashSet<u32>,
    // A loss and recovery can share a single watch wake. The reader must
    // still release buttons held at the time the picture went dark.
    lost: HashSet<u32>,
}

impl Unseen {
    fn subscribe(&self) -> watch::Receiver<ScreenVisibility> {
        self.0.subscribe()
    }

    fn add(&self, ids: &[u32]) {
        self.0.send_if_modified(|screens| {
            let known = screens.hidden.len();
            for &id in ids {
                if screens.hidden.insert(id) {
                    screens.lost.insert(id);
                }
            }
            screens.hidden.len() != known
        });
    }

    fn shown(&self, id: u32, retired: &AtomicBool) {
        if !self.0.borrow().hidden.contains(&id) {
            return;
        }
        // Serialize with add: a picture that started before the loss can
        // finish on the wire but cannot make the monitor safe again.
        self.0.send_if_modified(|screens| {
            !retired.load(Ordering::Acquire) && screens.hidden.remove(&id)
        });
    }

    /// `on`: the screen the viewer pointed at last, if any.
    fn includes(ids: &HashSet<u32>, on: Option<u32>, active_ids: &[u32]) -> bool {
        match on.filter(|id| active_ids.contains(id)) {
            Some(id) => ids.contains(&id),
            None => !active_ids.is_empty() && active_ids.iter().all(|id| ids.contains(id)),
        }
    }

    fn hides(&self, on: Option<u32>, active_ids: &[u32]) -> bool {
        Self::includes(&self.0.borrow().hidden, on, active_ids)
    }

    fn take_losses(&self, at: &Pointed, active_ids: &[u32]) -> bool {
        let mut lost = false;
        self.0.send_if_modified(|screens| {
            lost = at.hidden(|on| Self::includes(&screens.lost, on, active_ids));
            screens.lost.clear();
            false // Only the control reader consumes these edges.
        });
        lost
    }
}

impl HostSessionGuard {
    pub fn new(injector: impl InputInjector + 'static) -> Self {
        let releases = Arc::<AtomicU64>::default();
        let keys = PasteKeys::default();
        let injector = CountedReleases(injector, releases.clone(), keys.clone());
        let injector = Arc::new(Mutex::new(Some(Box::new(injector) as Box<_>)));
        Self(injector, releases, Unseen::default(), keys)
    }

    fn releases(&self) -> u64 {
        self.1.load(Ordering::Acquire)
    }

    // A failed UP remains owned by the scoped queue. A short desktop switch can
    // begin and end between supervisor ticks, so the queue is authoritative too.
    fn release_or_defer(&self, can_hold: bool, interactive: impl FnOnce() -> bool) -> R<bool> {
        self.or_defer(can_hold, interactive, |i| i.release_all_stuck_keys())
    }

    fn or_defer(
        &self,
        can_hold: bool,
        interactive: impl FnOnce() -> bool,
        release: impl FnOnce(&mut dyn InputInjector) -> Result<usize, InputError>,
    ) -> R<bool> {
        match self.with_input(release) {
            Ok(_) => Ok(true),
            Err(_)
                if can_hold
                    && (!interactive() || !PendingReleaseQueue::for_process().is_empty()) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    pub fn with_input<T>(
        &self,
        action: impl FnOnce(&mut dyn InputInjector) -> Result<T, InputError>,
    ) -> R<T> {
        let mut slot = self.0.lock().map_err(|_| "Input unavailable")?;
        let injector = slot.as_mut().ok_or("Session ended")?;
        action(injector.as_mut()).map_err(|e| e.to_string())
    }
}

/// Sees each press and full release where it is made, so that no caller has to report its own.
struct CountedReleases<I>(I, Arc<AtomicU64>, PasteKeys);
impl<I: InputInjector> InputInjector for CountedReleases<I> {
    fn inject(
        &mut self,
        event: &InputEvent,
        monitors: &[MonitorInfo],
        bounds: &VirtualDesktopBounds,
    ) -> Result<(), InputError> {
        let result = self.0.inject(event, monitors, bounds);
        self.2.tried(event, result.is_ok());
        result
    }
    fn release_all_stuck_keys(&mut self) -> Result<usize, InputError> {
        // Also when it fails: what is left is queued, and released without the viewer.
        self.1.fetch_add(1, Ordering::AcqRel);
        self.2.released();
        self.0.release_all_stuck_keys()
    }
    fn let_go(&mut self, release: &InputEvent) -> Result<usize, InputError> {
        self.2.tried(release, true);
        self.0.let_go(release)
    }
}

impl Drop for HostSessionGuard {
    fn drop(&mut self) {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut injector) = slot.take() {
            let _ = injector.release_all_stuck_keys();
            drop(injector);
            releases::after_session();
        }
    }
}

const HOST_SOFT_IDLE: Duration = Duration::from_secs(3);
const HOST_IDLE: Duration = Duration::from_secs(30);

// At most one quality change and one key request. Ordered controls drain both
// before enqueueing, after the reader has enforced input policy locally.
struct PendingControls<'a> {
    queue: VecDeque<ControlCommand>,
    ctl: mpsc::Sender<ControlCommand>,
    wake: &'a (dyn Fn() + Sync),
    privacy: &'a privacy::PrivacyGate,
    key_generation: u64,
}

impl<'a> PendingControls<'a> {
    fn new(
        ctl: mpsc::Sender<ControlCommand>,
        wake: &'a (dyn Fn() + Sync),
        privacy: &'a privacy::PrivacyGate,
    ) -> Self {
        Self {
            queue: Default::default(),
            ctl,
            wake,
            privacy,
            key_generation: privacy.generation(),
        }
    }

    // A full channel also needs a wake to make room at low frame rates.
    fn try_enqueue(&self, cmd: ControlCommand) -> R<Option<ControlCommand>> {
        let unsent = match self.ctl.try_send(cmd) {
            Ok(()) => None,
            Err(mpsc::error::TrySendError::Closed(_)) => return Err("Capture stopped".into()),
            Err(mpsc::error::TrySendError::Full(full)) => Some(full),
        };
        (self.wake)();
        Ok(unsent)
    }

    fn coalesce(&mut self, mut cmd: ControlCommand, generation: u64) -> R<()> {
        if self.queue.is_empty() {
            let Some(full) = self.try_enqueue(cmd)? else {
                return Ok(());
            };
            cmd = full;
        }
        if matches!(cmd, ControlCommand::RequestKeyframe) {
            self.key_generation = generation;
        }
        if let Some(old) = self
            .queue
            .iter_mut()
            .find(|old| std::mem::discriminant(*old) == std::mem::discriminant(&cmd))
        {
            *old = cmd;
        } else {
            self.queue.push_back(cmd);
        }
        Ok(())
    }

    async fn drain(&mut self) -> R<()> {
        while !self.queue.is_empty() {
            // Cancellation before reserve completes leaves the command intact.
            let slot = self.ctl.reserve().await.map_err(|_| "Capture stopped")?;
            let cmd = self.queue.pop_front().unwrap();
            // An ordered send can be waiting here outside the privacy select.
            if matches!(cmd, ControlCommand::RequestKeyframe)
                && !self.privacy.permits(self.key_generation)
            {
                continue;
            }
            slot.send(cmd);
            (self.wake)();
        }
        Ok(())
    }

    async fn ordered(&mut self, cmd: ControlCommand, last: Instant) -> R<()> {
        timeout_at(last + HOST_IDLE, async {
            self.drain().await?;
            if let Some(cmd) = self.try_enqueue(cmd)? {
                self.ctl.send(cmd).await.map_err(|_| "Capture stopped")?;
                (self.wake)();
            }
            Ok(())
        })
        .await
        .map_err(|_| HEARTBEAT_LOST)?
    }
}

/// The reader can be waiting for either a packet or room for its answer. In both
/// cases a key-up may be waiting behind it, and neither wait buys more idle time.
struct ControlIo<'a> {
    input: &'a HostSessionGuard,
    responses: Option<&'a mpsc::Sender<WireMessage>>,
    last: Instant,
    released: bool,
}

impl<'a> ControlIo<'a> {
    fn new(input: &'a HostSessionGuard, responses: Option<&'a mpsc::Sender<WireMessage>>) -> Self {
        Self {
            input,
            responses,
            last: Instant::now(),
            released: false,
        }
    }

    fn received(&mut self) {
        self.last = Instant::now();
        self.released = false;
    }

    async fn wait<T>(&mut self, operation: impl Future<Output = R<T>>) -> R<T> {
        // Keep the partial frame or the sender's place in the queue across soft idle.
        tokio::pin!(operation);
        if !self.released {
            let soft = self.last + HOST_SOFT_IDLE;
            if Instant::now() < soft {
                if let Ok(result) = timeout_at(soft, &mut operation).await {
                    return result;
                }
            }
            self.input.release_or_defer(true, || {
                query_active_input_desktop().ok() == Some(DesktopKind::Default)
            })?;
            self.released = true;
        }
        let hard = self.last + HOST_IDLE;
        if Instant::now() >= hard {
            return Err(HEARTBEAT_LOST.into());
        }
        timeout_at(hard, operation)
            .await
            .map_err(|_| HEARTBEAT_LOST)?
    }

    async fn read(
        &mut self,
        reader: &mut (impl AsyncRead + Unpin),
    ) -> R<Option<Zeroizing<Vec<u8>>>> {
        self.wait(session_packet(reader, 2_500_000)).await
    }

    async fn reply(&mut self, message: WireMessage) -> R<()> {
        let responses = self.responses.ok_or("Missing session")?;
        self.wait(respond(responses, message)).await
    }

    async fn submit_move(
        &mut self,
        moves: &mut MoveQueue,
        request: WindowMoveRequest,
        scope: MoveScope,
        allowed: impl Fn() -> bool + Send + 'static,
    ) -> R<()> {
        let responses = self.responses.ok_or("Missing session")?;
        if let Some(result) = moves.submit(request, scope, responses, allowed)? {
            self.reply(WireMessage::WindowMoveResult { result }).await?;
        }
        Ok(())
    }

    async fn reject_clipboard(&mut self, commit: PendingCommit, answer: &str) -> R<()> {
        // Do not keep paste waiting for the socket or let it use the previous item.
        drop(commit);
        if self.responses.is_some() {
            self.reply(clipboard_answer::message(answer)).await?;
        }
        Ok(())
    }
}

async fn respond(responses: &mpsc::Sender<WireMessage>, reply: WireMessage) -> R<()> {
    // The writer runs alongside the reader, including during a display barrier.
    responses
        .send(reply)
        .await
        .map_err(|_| "Session ended".into())
}

fn action_rejected(code: ErrorCode) -> WireMessage {
    WireMessage::Error {
        code,
        message: "Quick action rejected".into(),
    }
}

fn file_refused(transfer_id: impl Into<String>) -> WireMessage {
    WireMessage::FileAccept {
        transfer_id: transfer_id.into(),
        accepted: false,
        reason: Some(transfer_reason::DESKTOP.into()),
        saved_name: None,
        diag: None,
    }
}

fn reveal_refused(transfer_id: String) -> WireMessage {
    WireMessage::RevealReceivedFileResult {
        transfer_id,
        ok: false,
        reason: Some(transfer_reason::DESKTOP.into()),
    }
}

fn hand_off_refused(transfer_id: String, reason: &str) -> WireMessage {
    WireMessage::HandOffReceivedFileResult {
        transfer_id,
        ok: false,
        reason: Some(reason.into()),
    }
}

fn display_refused(request_id: String, code: &str) -> WireMessage {
    WireMessage::VirtualDisplayResult {
        request_id,
        ok: false,
        monitor_id: None,
        code: Some(code.into()),
    }
}

/// The answer to a request that is about to be dropped unseen, so that the viewer
/// does not wait or wonder. `blocked`: this session may not send input right now,
/// which a pause (`paused`) implies. `active_ids`: the monitors that are shown now.
fn turned_away(
    info: &SessionInfoDto,
    message: &WireMessage,
    paused: bool,
    blocked: bool,
    active_ids: &[u32],
) -> Option<WireMessage> {
    match message {
        // A pause can be too short for the viewer to notice. It would wait for this
        // answer and then reconnect.
        WireMessage::SessionControl(ControlCommand::SetActiveMonitors { .. })
            if paused && negotiated(info, EXT_MULTI_MONITOR_STREAM) =>
        {
            Some(selection_refused(active_ids))
        }
        // Only the service can generate SAS. Keep the GUI session alive.
        WireMessage::SessionControl(ControlCommand::SendSas)
            if negotiated(info, EXT_DESKTOP_STATE) =>
        {
            Some(action_rejected(ErrorCode::DesktopAccessDenied))
        }
        // A pull can cross a pause on the wire. Refuse it without reading the clipboard.
        WireMessage::SessionControl(ControlCommand::RequestClipboard)
            if paused && negotiated(info, EXT_CLIPBOARD_SYNC) =>
        {
            Some(clipboard_answer::message(clipboard_answer::REFUSED))
        }
        WireMessage::AddVirtualMonitor { request_id, .. }
        | WireMessage::RemoveVirtualMonitor { request_id, .. }
            if paused && negotiated(info, EXT_VIRTUAL_DISPLAY) =>
        {
            Some(display_refused(request_id.clone(), "displayUnavailable"))
        }
        // Without a pause the file code answers these itself.
        WireMessage::FileOffer { transfer_id, .. }
            if paused && negotiated(info, EXT_FILE_TRANSFER) =>
        {
            Some(file_refused(transfer_id))
        }
        WireMessage::HostFilePick { transfer_id, .. }
            if paused && negotiated(info, EXT_HOST_FILE_PICKER) =>
        {
            Some(file_refused(transfer_id))
        }
        WireMessage::RevealReceivedFile { transfer_id }
            if paused && negotiated(info, EXT_REMOTE_FILE_REVEAL) =>
        {
            Some(reveal_refused(transfer_id.clone()))
        }
        WireMessage::HandOffReceivedFile { transfer_id, .. }
            if paused && negotiated(info, EXT_REMOTE_FILE_HANDOFF) =>
        {
            Some(hand_off_refused(
                transfer_id.clone(),
                transfer_reason::DESKTOP,
            ))
        }
        WireMessage::RememberDevice { .. } if paused && negotiated(info, EXT_REMEMBER_DEVICE) => {
            Some(WireMessage::RememberDeviceResult {
                expires_at_unix: None,
            })
        }
        WireMessage::Input(InputEvent::KeyChord { .. })
            if blocked && negotiated(info, EXT_QUICK_ACTION_CHORD) =>
        {
            Some(action_rejected(ErrorCode::Unauthorized))
        }
        _ => None,
    }
}

fn selection_refused(active_ids: &[u32]) -> WireMessage {
    // `ActiveMonitors` cannot represent zero outputs.
    if active_ids.is_empty() {
        WireMessage::Error {
            code: ErrorCode::CaptureUnavailable,
            message: "No active monitors".into(),
        }
    } else {
        WireMessage::ActiveMonitors {
            monitor_ids: active_ids.to_vec(),
            cause: MonitorChangeCause::Rejected,
            code: Some(ErrorCode::Unauthorized),
        }
    }
}

struct ControlContext<'a> {
    wake_capture: &'a (dyn Fn() + Sync),
    privacy: Arc<privacy::PrivacyGate>,
    cover: Arc<privacy::CurtainController>,
    refresh: Arc<AtomicBool>,
    app: &'a AppHandle,
    devices: DeviceSession,
    /// The credential that opened the session only permits viewing.
    view_only_cap: bool,
    peer: VerifiedPeer,
    remember_offer: Option<RememberOffer>,
    responses: mpsc::Sender<WireMessage>,
    current: watch::Receiver<Arc<SessionSnapshot>>,
    vdd: mpsc::Sender<crate::display::Request>,
    clipboard: Arc<ClipboardQueue>,
}

enum ControlProbe {
    Capped,
    Checked(Option<VerifiedPeer>),
}

async fn probe_control(
    store: &HostStore,
    peer: &VerifiedPeer,
    verify: impl Future<Output = R<VerifiedPeer>>,
) -> R<ControlProbe> {
    // A cap refuses control without a lookup or any change to the live
    // evidence, including when tag filtering is paused.
    if store
        .peer_view_only(&peer.tailnet_name, &peer.peer_id)
        .map_err(|_| "Connection declined")?
    {
        return Ok(ControlProbe::Capped);
    }
    renewed_tag_proof(store.peer_tag_policy().ok(), verify)
        .await
        .map(ControlProbe::Checked)
}

/// Reconcile a control or enrollment probe under the session lock. The final
/// policy check must see only memberships attested by this grant's own probe.
fn grant_evidence<'a>(
    peer: &'a mut Option<VerifiedPeer>,
    history: &tailnet_desk_tailnet::TagHistory,
    proof: Option<VerifiedPeer>,
) -> R<std::borrow::Cow<'a, VerifiedPeer>> {
    use std::borrow::Cow;
    let prior = peer.as_mut().ok_or("Missing verified peer")?;
    if let Some(mut current) = proof {
        verify_binding(prior, &current)?;
        history.constrain(prior, &mut current);
        if current.verified_at_unix < prior.verified_at_unix {
            // Keep the newer session evidence. Intersecting disagreements
            // could hide a block, while a union could invent an allow.
            verify_binding(&current, prior)?;
            if current.tags != prior.tags {
                current.invalidate_tags();
            }
            return Ok(Cow::Owned(current));
        }
        *prior = current;
    } else {
        // An unrestricted request skipped the CLI. A subsequent policy edit
        // must not see the tags from before the wait as proof of membership.
        prior.invalidate_tags();
    }
    Ok(Cow::Borrowed(prior))
}

/// Existing sessions use the current inbound rules but do not sign in again.
/// Expiration of a remembered credential prevents new grants, not continued
/// use of an established link. Explicit removal still ends that link.
pub(crate) fn check_live_host(
    store: &HostStore,
    peer: &VerifiedPeer,
    mode: Option<AuthMode>,
    view_only: bool,
    devices: &DeviceSession,
) -> R<()> {
    let now = now_unix()?;
    if peer.is_expired(now) {
        return Err("Connection declined".into());
    }
    let access = if view_only {
        store
            .admit_inbound(
                &peer.tailnet_name,
                &peer.peer_id,
                peer.tag_evidence_suffix(),
                &peer.tags,
            )
            .ok_or("Connection declined")?
    } else {
        // Read the cap, the inbound mode and the tags from one protected record.
        let (access, policy) = store
            .file_stream_policy(&peer.tailnet_name, &peer.peer_id)
            .ok_or("Connection declined")?;
        crate::device_access::check_peer_tags(&policy, peer, now)?;
        access
    };
    if !host_mode_permitted(access, mode)
        || (!view_only && devices.view_only())
        || devices.grant_revoked() != Some(false)
    {
        return Err("Connection declined".into());
    }
    Ok(())
}

/// A policy edit during the probe must be seen before input is enabled.
fn check_control_proof(
    session: &mut Session,
    store: &HostStore,
    current: Option<VerifiedPeer>,
) -> R<bool> {
    let skipped = current.is_none();
    let peer = if skipped {
        std::borrow::Cow::Borrowed(session.peer.as_ref().ok_or("Missing verified peer")?)
    } else {
        grant_evidence(&mut session.peer, &session.tag_history, current)?
    };
    // No membership is attested by a skipped probe, even if the session has
    // good evidence of its own. Keep that evidence intact if control is denied.
    let suffix = if skipped {
        ""
    } else {
        peer.tag_evidence_suffix()
    };
    let access = store.admit_inbound(&peer.tailnet_name, &peer.peer_id, suffix, &peer.tags);
    if peer.is_expired(now_unix()?)
        || !access.is_some_and(|access| host_mode_permitted(access, session.host_auth_mode))
    {
        return Err("Connection declined".into());
    }
    // A lapsed credential cannot upgrade a viewer, but it did not revoke
    // that viewer's already established session.
    Ok(device_permission(&session.devices, &peer) == Some(true))
}

fn promote_control(
    inner: &mut Inner,
    id: &str,
    store: &HostStore,
    proof: Option<VerifiedPeer>,
    capped: impl FnOnce() -> bool,
) -> R<Option<SessionInfoDto>> {
    let skipped = proof.is_none();
    if !check_control_proof(inner.session(id)?, store, proof)? {
        return Ok(None);
    }
    let changed = inner.update_host_view_only(id, false, capped)?;
    if skipped && changed.is_some() {
        // Only a successful grant supersedes the previous proof.
        let peer = inner
            .session(id)?
            .peer
            .as_mut()
            .ok_or("Missing verified peer")?;
        peer.invalidate_tags();
    }
    Ok(changed)
}

impl ControlContext<'_> {
    /// Whether this session may never leave view-only. The owner's per-peer rule
    /// is read when control is requested, so it holds from the moment it is saved.
    fn view_only_capped(&self) -> bool {
        self.devices.view_only()
            || self.view_only_cap
            || crate::device_access::peer_view_only(self.app, &self.peer)
    }

    async fn remember(
        &self,
        id: &str,
        epoch: u64,
        generation: u64,
        offer: RememberOffer,
        digest: [u8; 32],
    ) -> R<Option<u64>> {
        let policy = crate::device_access::local_store(self.app)
            .ok()
            .and_then(|s| s.peer_tag_policy().ok());
        let proof = renewed_tag_proof(policy, refresh_verified_peer(&self.peer)).await?;
        if self.current.borrow().epoch != epoch
            || query_active_input_desktop().ok() != Some(DesktopKind::Default)
        {
            return Ok(None);
        }
        let peer = {
            let state = self.app.state::<AppState>();
            let mut inner = state.lock()?;
            let session = inner.session(id)?;
            if session.info.state != "connected"
                || !self.privacy.permits(generation)
                || session.desktop_held.get()
                || session.info.uipi_blocked
                || !offer.matches_view(session.info.view_only)
            {
                return Ok(None);
            }
            grant_evidence(&mut session.peer, &session.tag_history, proof)?.into_owned()
        };
        Ok(offer.accept_for(&self.devices, &peer, digest, now_unix()?))
    }

    async fn request_display(
        &self,
        io: &mut ControlIo<'_>,
        id: &str,
        held: bool,
        request: crate::display::Request,
    ) -> R<()> {
        let state = self.app.state::<AppState>();
        let denied =
            held || !crate::display::can_probe(&state, id, &self.responses, Some(&request));
        let (request, code) = if denied {
            let code = if !state.lock()?.prefs.allow_remote_vdd_control {
                "policyDisabled"
            } else {
                "displayUnavailable"
            };
            (request, code)
        } else if let Err(e) = self.vdd.try_send(request) {
            (e.into_inner(), "busy")
        } else {
            return Ok(());
        };
        io.reply(display_refused(request.request_id, code)).await
    }

    async fn receive_clipboard(
        &self,
        io: &mut ControlIo<'_>,
        id: &str,
        payload: ClipboardPayload,
        commits: &PendingCommits,
    ) -> R<()> {
        let commit = commits.begin();
        let item =
            crate::clipboard::Incoming::admit(&self.app.state::<AppState>(), id, true, payload);
        match item {
            Ok(item) => {
                let responses = self.responses.clone();
                (self.clipboard).put(ClipboardRequest::Receive(item, commit, responses));
                Ok(())
            }
            Err(_) => io.reject_clipboard(commit, clipboard_answer::BUSY).await,
        }
    }

    // The reader validated this key press before it waited for the clipboard.
    fn still_accepts_input(&self, id: &str, epoch: u64) -> R<bool> {
        if self.current.borrow().epoch != epoch {
            return Ok(false);
        }
        let state = self.app.state::<AppState>();
        let mut inner = state.lock()?;
        let session = inner.session(id)?;
        Ok(!session.desktop_held.get() && !session.info.view_only && !session.info.uipi_blocked)
    }

    async fn update_view(
        &self,
        id: &str,
        view_only: bool,
        was_view_only: bool,
        generation: u64,
        epoch: u64,
    ) -> R<bool> {
        let grant = if was_view_only && !view_only {
            if self.devices.view_only() || self.view_only_cap {
                return Ok(false);
            }
            let store = crate::device_access::local_store(self.app)?;
            let ControlProbe::Checked(proof) =
                probe_control(&store, &self.peer, refresh_verified_peer(&self.peer)).await?
            else {
                return Ok(false);
            };
            Some((store, proof))
        } else {
            None
        };
        let state = self.app.state::<AppState>();
        let info = {
            let mut inner = state.lock()?;
            if let Some((store, proof)) = grant {
                let session = inner.session(id)?;
                if !self.privacy.permits(generation)
                    || session.desktop_held.get()
                    || session.display_epoch != epoch
                {
                    return Ok(false);
                }
                promote_control(&mut inner, id, &store, proof, || self.view_only_capped())?
            } else {
                inner.update_host_view_only(id, view_only, || self.view_only_capped())?
            }
        };
        let Some(info) = info else {
            return Ok(false);
        };
        if view_only {
            state.transfers.stop_session(id);
        }
        session_changed(self.app, &info);
        Ok(true)
    }
}

fn negotiated(info: &SessionInfoDto, name: &str) -> bool {
    info.capabilities.iter().any(|cap| cap == name)
}

pub(crate) fn valid_action(steps: &[KeyChordStep]) -> bool {
    if steps.len() < 4 || is_forbidden_key_chord(steps) {
        return false;
    }
    let down = &steps[..steps.len() / 2];
    // Reserve the local pause shortcut for the console operator.
    let has_scan = |code: u16| down.iter().any(|key| key.scancode == code);
    if has_scan(0x1d) && has_scan(0x38) && (has_scan(0x2a) || has_scan(0x36)) && has_scan(0x19) {
        return false;
    }
    let win = down.iter().any(|s| {
        matches!(s.scancode & 0xff, 0x5b | 0x5c) || matches!(s.virtual_key, Some(0x5b | 0x5c))
    });
    if win
        && down
            .iter()
            .any(|s| s.scancode & 0xff == 0x26 || s.virtual_key == Some(0x4c))
    {
        return false;
    }
    down.iter().enumerate().all(|(i, key)| {
        let modifier = matches!(key.scancode, 0x1d | 0x38 | 0x2a | 0x36 | 0x5b | 0x5c);
        modifier == (i + 1 < down.len())
    })
}

#[cfg(test)]
fn open_gate() -> Arc<privacy::PrivacyGate> {
    Arc::new(privacy::PrivacyGate::authenticated())
}

#[cfg(test)]
pub(crate) async fn read_controls(
    reader: &mut (impl AsyncRead + Unpin),
    info: &SessionInfoDto,
    ctl: mpsc::Sender<ControlCommand>,
    input: HostSessionGuard,
    interactive: impl Fn() -> bool,
) -> R<()> {
    read_session_controls(
        reader,
        info,
        ctl,
        input,
        interactive,
        open_gate(),
        None,
        &AtomicBool::new(false),
        &PendingCommits::default(),
        None,
    )
    .await
}

/// Inputs that fail one after another before the session is taken for broken.
const MAX_FAILED_INPUTS: u32 = 50;

/// A key or button that was let go. Lost, it would stay down on this PC.
fn lets_go(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::ReleaseAllKeys
            | InputEvent::Key { pressed: false, .. }
            | InputEvent::UnicodeChar { pressed: false, .. }
            | InputEvent::MouseButton { pressed: false, .. }
    )
}

/// Buttons and the wheel act where the pointer is. After a move that failed, that is not
/// where the viewer pointed, so they are dropped until a move arrives.
#[derive(Default)]
struct PointerPlace {
    wrong: bool,
    unseen: bool,
    wake_display: bool,
    at: Pointed,
    down: Vec<MouseButtonKind>,
    /// `HostSessionGuard::releases` when `down` was last right.
    releases: u64,
    /// Presses that were dropped. Alone, a release could still open a menu.
    dropped: Vec<MouseButtonKind>,
}

impl PointerPlace {
    fn look(&mut self, screens: &Unseen, active: &[u32], lost: bool) -> bool {
        let dark = self.at.hidden(|on| screens.hides(on, active));
        let release = (lost || dark) && !self.unseen;
        if release {
            // Stale clicks and wheel deltas must wait for a successful move.
            self.wrong = true;
        }
        self.wake_display = dark && (self.wake_display || release);
        self.unseen = dark;
        release
    }

    /// Nothing is down any more once everything was released, whoever did that.
    fn follow(&mut self, releases: u64) {
        if self.releases != releases {
            self.releases = releases;
            self.down.clear();
        }
    }

    fn admits(&mut self, event: &InputEvent, unseen: bool) -> bool {
        let wrong = self.wrong || unseen;
        match event {
            InputEvent::MouseWheel { .. } => !wrong,
            InputEvent::MouseButton {
                button,
                pressed: true,
                ..
            } => {
                self.dropped.retain(|b| b != button);
                // The release of a button that is down has to arrive in any case.
                if wrong && !self.down.contains(button) {
                    self.dropped.push(*button);
                }
                !wrong
            }
            InputEvent::MouseButton {
                button,
                pressed: false,
                ..
            } => {
                self.down.retain(|b| b != button);
                let known = self.dropped.len();
                self.dropped.retain(|b| b != button);
                self.dropped.len() == known
            }
            InputEvent::Key { pressed: true, .. }
            | InputEvent::UnicodeChar { pressed: true, .. } => !unseen,
            _ => true,
        }
    }

    /// A move counts as failed until it has arrived. So whatever drops it, the buttons and
    /// the wheel wait for the next one.
    fn asked(&mut self, event: &InputEvent, active_ids: &[u32]) {
        self.wrong |= matches!(event, InputEvent::MouseMove { .. });
        self.at.asked(event, active_ids);
    }

    fn tried(&mut self, event: &InputEvent, arrived: bool) {
        match event {
            InputEvent::MouseMove { .. } => {
                self.wrong = !arrived;
                if arrived {
                    self.at.arrived();
                    // A move to a visible neighbor can end a hold. A loss on
                    // the new screen must then count even before the next packet.
                    self.unseen = false;
                    self.wake_display = false;
                }
            }
            InputEvent::MouseButton {
                button,
                pressed: true,
                ..
            } if arrived && !self.down.contains(button) => self.down.push(*button),
            _ => {}
        }
    }
}

fn allowed_during_pause(message: &WireMessage) -> bool {
    matches!(
        message,
        WireMessage::Ping { .. }
            | WireMessage::AckState { .. }
            | WireMessage::Input(InputEvent::ReleaseAllKeys)
            | WireMessage::SessionControl(
                ControlCommand::Disconnect { .. }
                    | ControlCommand::SetViewOnly { view_only: true }
                    | ControlCommand::SetQuality { .. }
            )
    )
}

#[allow(clippy::too_many_arguments)]
async fn read_session_controls(
    reader: &mut (impl AsyncRead + Unpin),
    info: &SessionInfoDto,
    ctl: mpsc::Sender<ControlCommand>,
    input: HostSessionGuard,
    interactive: impl Fn() -> bool,
    privacy: Arc<privacy::PrivacyGate>,
    context: Option<ControlContext<'_>>,
    refresh: &AtomicBool,
    commits: &PendingCommits,
    responses: Option<&mpsc::Sender<WireMessage>>,
) -> R<()> {
    WindowMoves::with_reader(|window_moves| {
        control_loop(
            reader,
            info,
            ctl,
            input,
            interactive,
            privacy,
            context,
            refresh,
            commits,
            responses,
            window_moves,
        )
    })
    .await
}

#[allow(clippy::too_many_arguments)]
async fn control_loop(
    reader: &mut (impl AsyncRead + Unpin),
    info: &SessionInfoDto,
    ctl: mpsc::Sender<ControlCommand>,
    input: HostSessionGuard,
    interactive: impl Fn() -> bool,
    privacy: Arc<privacy::PrivacyGate>,
    mut context: Option<ControlContext<'_>>,
    refresh: &AtomicBool,
    commits: &PendingCommits,
    responses: Option<&mpsc::Sender<WireMessage>>,
    mut window_moves: MoveQueue,
) -> R<()> {
    let mut current = Arc::new(SessionSnapshot::initial(info));
    let mut bounds = VirtualDesktopBounds::from_monitors(&current.monitors).ok();
    let desktop_state = negotiated(info, EXT_DESKTOP_STATE);
    let vdd = negotiated(info, EXT_VIRTUAL_DISPLAY);
    let mut view = info.view_only;
    let multi = negotiated(info, EXT_MULTI_MONITOR_STREAM);
    let can_move = multi && desktop_state && negotiated(info, EXT_MOVE_WINDOW);
    let can_suppress_edge_snap = negotiated(info, EXT_SUPPRESS_EDGE_SNAP);
    let mut actions = std::collections::VecDeque::new();
    let mut failed_inputs = 0;
    let mut pointer = PointerPlace::default();
    let mut screens = input.2.subscribe();
    let mut images = negotiated(info, EXT_CLIPBOARD_IMAGE).then(ClipboardImageAssembler::new);
    let mut io = ControlIo::new(&input, responses);
    let mut changes = privacy.subscribe();
    let wake = context.as_ref().map(|cx| cx.wake_capture).unwrap_or(&|| {});
    let mut pending = PendingControls::new(ctl, wake, &privacy);
    loop {
        let Some(bytes) = ({
            // Keep the same read (including its soft release deadline) across retries.
            let packet = io.read(reader);
            tokio::pin!(packet);
            loop {
                tokio::select! {
                    biased;
                    _ = changes.changed() => {
                        window_moves.revoke();
                        if let Some(images) = images.as_mut() { images.clear(); }
                        pending.queue.retain(|cmd| matches!(cmd, ControlCommand::SetQuality { .. }));
                    }
                    // Never restart a partial read, or wait for the next packet
                    // (possibly only the idle timeout) to release a held key.
                    Ok(()) = screens.changed() => {
                        let live = context.as_ref().map(|cx| cx.current.borrow().clone());
                        let active = &live.as_ref().unwrap_or(&current).active_ids;
                        let lost = input.2.take_losses(&pointer.at, active);
                        if pointer.look(&input.2, active, lost) {
                            input.release_or_defer(true, &interactive)?;
                        }
                    }
                    result = pending.drain(), if !pending.queue.is_empty() => result?,
                    packet = &mut packet => break packet?,
                }
            }
        }) else {
            // Only clipboard content of an impossible size is skipped like this.
            io.reject_clipboard(commits.begin(), clipboard_answer::REFUSED)
                .await?;
            continue;
        };
        // Whatever ends a cover from here on also cancels this request, if it is one. So
        // nothing may come before this.
        let received = context.as_ref().map_or(0, |cx| cx.cover.asked());
        let generation = privacy.generation();
        let default = interactive();
        if !default && !desktop_state {
            break;
        }
        let mut held =
            !default || (desktop_state && !PendingReleaseQueue::for_process().is_empty());
        let mut files_held = !default;
        let mut elevated = false;
        if let Some(cx) = &mut context {
            let snapshot = cx.current.borrow_and_update().clone();
            if !Arc::ptr_eq(&current, &snapshot) {
                if current.epoch != snapshot.epoch {
                    window_moves.revoke();
                    if let Some(images) = images.as_mut() {
                        images.clear();
                    }
                    bounds = VirtualDesktopBounds::from_monitors(&snapshot.monitors).ok();
                }
                current = snapshot;
            }
            let state = cx.app.state::<AppState>();
            let mut inner = state.lock()?;
            let session = inner.session(&info.session_id)?;
            let desktop_held = session.desktop_held.get();
            held |= desktop_held || current.desktop != DesktopKind::Default;
            // A layout ACK holds input but not an upload to the same desktop.
            files_held |=
                (desktop_held && !session.layout_pause) || current.desktop != DesktopKind::Default;
            elevated = session.info.uipi_blocked;
        }
        let monitors = &current.monitors;
        if privacy.paused() || held || view || elevated {
            window_moves.revoke();
        }
        if is_clipboard_image_frame(&bytes) {
            let Some(assembler) = images.as_mut() else {
                continue;
            };
            if privacy.paused() || view || held {
                assembler.clear();
                if ends_image(&bytes) {
                    let answer = if privacy.paused() || view {
                        clipboard_answer::REFUSED
                    } else {
                        clipboard_answer::BUSY
                    };
                    io.reject_clipboard(commits.begin(), answer).await?;
                }
                continue;
            }
            let Ok(image) = assembler.push_wire_frame(&bytes) else {
                // Also the rest of an image whose start went with the old layout.
                assembler.clear();
                if ends_image(&bytes) {
                    io.reject_clipboard(commits.begin(), clipboard_answer::BUSY)
                        .await?;
                }
                continue;
            };
            io.received();
            if let (Some(img), Some(cx)) = (image, &context) {
                cx.receive_clipboard(
                    &mut io,
                    &info.session_id,
                    ClipboardPayload::Image(ClipboardImageData {
                        width: img.width,
                        height: img.height,
                        png_bytes: img.png_bytes,
                    }),
                    commits,
                )
                .await?;
            }
            continue;
        }
        let Some(mut message) = session_message(&bytes)? else {
            io.reject_clipboard(commits.begin(), clipboard_answer::REFUSED)
                .await?;
            continue;
        };
        if matches!(message, WireMessage::PointerPing { .. }) {
            // The overlay lives in the service worker and this host never
            // advertises `ghostPointer`. A ping is a hint that must never become
            // input, so drop a stray one without treating it as activity.
            continue;
        }
        io.received();
        if let WireMessage::Input(event) = &mut message {
            event.restrict_edge_snap(
                can_suppress_edge_snap && !held && current.desktop == DesktopKind::Default,
            );
            input.3.asked(event);
            pointer.asked(event, &current.active_ids);
        }
        let display_command = match &message {
            WireMessage::ListDisplayModes { .. }
            | WireMessage::SetDisplayMode { .. }
            | WireMessage::ConfirmDisplayMode { .. }
            | WireMessage::RevertDisplayMode { .. } => negotiated(info, EXT_DISPLAY_MODE),
            WireMessage::SetHostCurtain { .. } => negotiated(info, EXT_HOST_CURTAIN),
            _ => false,
        };
        if display_command {
            let cx = context.as_ref().ok_or("Missing session")?;
            let state = cx.app.state::<AppState>().inner().clone();
            let op = privacy::Operation {
                current: current.clone(),
                live_default: default,
                generation,
                received,
                refresh: cx.refresh.clone(),
                responses: cx.responses.clone(),
            };
            let id = info.session_id.clone();
            let reply = blocking(move || op.execute(&state, &id, message)).await?;
            io.reply(reply).await?;
            continue;
        }
        let paused = !privacy.permits(generation);
        if !held {
            if pointer.look(&input.2, &current.active_ids, false) {
                input.release_or_defer(desktop_state, &interactive)?;
            }
            // Never send wake input just because a local capture stopped.
            if std::mem::take(&mut pointer.wake_display) && !cfg!(test) {
                tailnet_desk_input::wake_console_display(false);
            }
        }
        // Older viewers may still ask on a file-transfer connection. Never
        // start a transfer, and never send a file reply to a non-file peer.
        if let WireMessage::FilePullRequest { transfer_id, .. } = message {
            if responses.is_some()
                && (negotiated(info, EXT_FILE_TRANSFER) || negotiated(info, EXT_FILE_PULL))
            {
                io.reply(WireMessage::FileCancel {
                    transfer_id,
                    reason: "File unavailable".into(),
                })
                .await?;
            }
            continue;
        }
        if responses.is_some() {
            let blocked = paused || held || elevated || view || bounds.is_none();
            if blocked && can_move {
                if let WireMessage::WindowMove { request } = message {
                    // Denied IDs must still advance the move queue's replay watermark.
                    let denied = MoveScope {
                        epoch: current.epoch,
                        foreground: false,
                        allowed: false,
                        monitors: Vec::new(),
                        active_ids: Vec::new(),
                    };
                    io.submit_move(&mut window_moves, request, denied, || false)
                        .await?;
                    continue;
                }
            }
            if let Some(reply) = turned_away(info, &message, paused, blocked, &current.active_ids) {
                match message {
                    WireMessage::RememberDevice { .. } => {
                        if let Some(cx) = context.as_mut() {
                            // A request uses the offer up, whatever the answer is.
                            cx.remember_offer = None;
                        }
                    }
                    WireMessage::HostFilePick { token, .. }
                    | WireMessage::FileOffer { token, .. } => {
                        drop(Zeroizing::new(token));
                    }
                    _ => {}
                }
                io.reply(reply).await?;
                continue;
            }
        }
        if let WireMessage::ClipboardText { text, .. } = &message {
            let answer = if paused || view || text.len() > 1024 * 1024 {
                Some(clipboard_answer::REFUSED)
            } else {
                held.then_some(clipboard_answer::BUSY)
            };
            if let Some(answer) = answer {
                io.reject_clipboard(commits.begin(), answer).await?;
                continue;
            }
        }
        if paused && !allowed_during_pause(&message) {
            continue;
        }
        // The paste chord follows its clipboard payload on this stream. Let that payload
        // reach the Win32 clipboard first. This is a no-op unless one is in flight.
        if !held
            && !view
            && !commits.is_idle()
            && matches!(&message, WireMessage::Input(event) if may_paste(event))
        {
            commits.wait(COMMIT_WAIT).await;
            // Injection rechecks the privacy generation that was captured above.
            let accepted = match &context {
                Some(cx) => cx.still_accepts_input(&info.session_id, current.epoch)?,
                None => true,
            };
            if !accepted || !interactive() {
                continue;
            }
        }
        // That payload did not get there, or not in time. Only the press is dropped: a
        // release of a key that is not down does no harm.
        let pastes = matches!(&message, WireMessage::Input(event) if input.3.pastes(event));
        if pastes && commits.would_paste_old(clipboard_sequence) {
            continue;
        }
        // It can have gone dark during the wait, before the next watch wake.
        let dark = pointer.unseen
            || pointer
                .at
                .hidden(|on| input.2.hides(on, &current.active_ids));
        match message {
            WireMessage::WindowMove { request } if can_move => {
                let cx = context.as_ref().ok_or("Missing session")?;
                let scope = MoveScope {
                    epoch: current.epoch,
                    foreground: negotiated(info, EXT_MOVE_FOREGROUND_WINDOW),
                    allowed: !held
                        && !elevated
                        && !view
                        && bounds.is_some()
                        && default
                        && current.desktop == DesktopKind::Default,
                    monitors: current.monitors.clone(),
                    active_ids: current.active_ids.clone(),
                };
                let snapshot = current.clone();
                let live = cx.current.clone();
                let app = cx.app.clone();
                let id = info.session_id.clone();
                let gate = privacy.clone();
                io.submit_move(&mut window_moves, request, scope, move || {
                    let latest = live.borrow().clone();
                    if !gate.permits(generation)
                        || latest.epoch != snapshot.epoch
                        || latest.active_ids != snapshot.active_ids
                        || latest.desktop != DesktopKind::Default
                        || latest.monitors != snapshot.monitors
                        || query_active_input_desktop().ok() != Some(DesktopKind::Default)
                    {
                        return false;
                    }
                    let state = app.state::<AppState>();
                    let Ok(mut inner) = state.lock() else {
                        return false;
                    };
                    inner.session(&id).is_ok_and(|s| {
                        s.info.state == "connected"
                            && s.display_epoch == latest.epoch
                            && s.allows_input()
                            && s.info.active_desktop == DesktopKind::Default
                    })
                })
                .await?;
            }
            WireMessage::WindowMove { .. } => return Err("Window move was not negotiated".into()),
            WireMessage::RememberDevice { digest } if negotiated(info, EXT_REMEMBER_DEVICE) => {
                if let Some(cx) = &mut context {
                    let offer = cx
                        .remember_offer
                        .take()
                        .filter(|o| !held && !elevated && o.matches_view(view));
                    let expires_at_unix = if let Some(offer) = offer {
                        io.wait(cx.remember(
                            &info.session_id,
                            current.epoch,
                            generation,
                            offer,
                            digest,
                        ))
                        .await?
                    } else {
                        None
                    };
                    if expires_at_unix.is_some() {
                        crate::commands::host_changed(cx.app);
                    }
                    io.reply(WireMessage::RememberDeviceResult { expires_at_unix })
                        .await?;
                }
            }
            WireMessage::Ping { timestamp_ms } => {
                if responses.is_some() {
                    io.reply(WireMessage::Pong { timestamp_ms }).await?;
                }
            }
            WireMessage::AckState { epoch } if desktop_state => {
                if default && current.desktop == DesktopKind::Default && epoch == current.epoch {
                    let cx = context.as_ref().ok_or("Missing session")?;
                    let state = cx.app.state::<AppState>();
                    let mut inner = state.lock()?;
                    let s = inner.session(&info.session_id)?;
                    if s.display_epoch == epoch {
                        s.desktop_held.set(false);
                    }
                }
            }
            WireMessage::SessionControl(ControlCommand::Disconnect { .. }) => break,
            WireMessage::AddVirtualMonitor {
                request_id,
                expected_epoch,
                width,
                height,
                refresh_hz,
            } if vdd => {
                context
                    .as_ref()
                    .ok_or("Missing session")?
                    .request_display(
                        &mut io,
                        &info.session_id,
                        held,
                        crate::display::Request {
                            generation,
                            request_id,
                            epoch: expected_epoch,
                            change: crate::display::Change::Add(width, height, refresh_hz),
                        },
                    )
                    .await?;
            }
            WireMessage::RemoveVirtualMonitor {
                request_id,
                expected_epoch,
                monitor_id,
            } if vdd => {
                context
                    .as_ref()
                    .ok_or("Missing session")?
                    .request_display(
                        &mut io,
                        &info.session_id,
                        held,
                        crate::display::Request {
                            generation,
                            request_id,
                            epoch: expected_epoch,
                            change: crate::display::Change::Remove(monitor_id),
                        },
                    )
                    .await?;
            }
            WireMessage::SessionControl(ControlCommand::SetActiveMonitors { .. })
                if held && multi =>
            {
                if responses.is_some() {
                    io.reply(selection_refused(&current.active_ids)).await?;
                }
            }
            WireMessage::SessionControl(ControlCommand::SetViewOnly { view_only })
                if view_only || !held =>
            {
                if view_only {
                    window_moves.revoke();
                    if let Some(assembler) = images.as_mut() {
                        assembler.clear();
                    }
                    // The switch may be too short for the desktop supervisor to
                    // notice. Queue the releases even then, before capture can block.
                    input.release_or_defer(desktop_state, &interactive)?;
                }
                if let Some(cx) = &context {
                    if !io
                        .wait(cx.update_view(
                            &info.session_id,
                            view_only,
                            view,
                            generation,
                            current.epoch,
                        ))
                        .await?
                    {
                        io.reply(WireMessage::Error {
                            code: ErrorCode::Unauthorized,
                            message: CONTROL_REFUSED.into(),
                        })
                        .await?;
                        continue;
                    }
                }
                view = view_only;
                pending
                    .ordered(ControlCommand::SetViewOnly { view_only }, io.last)
                    .await?;
            }
            WireMessage::RevealReceivedFile { transfer_id }
                if negotiated(info, EXT_REMOTE_FILE_REVEAL) =>
            {
                if held || elevated || view || !interactive() {
                    io.reply(reveal_refused(transfer_id)).await?;
                } else {
                    let cx = context.as_ref().ok_or("Missing session")?;
                    crate::files::handle_remote_reveal(
                        cx.app,
                        &info.session_id,
                        transfer_id,
                        cx.responses.clone(),
                    );
                }
            }
            WireMessage::HandOffReceivedFile {
                transfer_id,
                action,
            } if negotiated(info, EXT_REMOTE_FILE_HANDOFF) => {
                use crate::files::HandOff;
                let action = match action {
                    _ if held || elevated || view || !interactive() => {
                        Err(transfer_reason::DESKTOP)
                    }
                    FileHandOff::CopyPath => Ok(HandOff::CopyPath),
                    // A drop may only land on a monitor this viewer is watching.
                    FileHandOff::Drop {
                        monitor_id,
                        norm_x,
                        norm_y,
                    } => monitors
                        .iter()
                        .find(|m| m.id == monitor_id && current.active_ids.contains(&monitor_id))
                        .filter(|m| !input.2.hides(Some(m.id), &current.active_ids))
                        .and_then(|m| m.physical_point(norm_x, norm_y))
                        .map(|(x, y)| HandOff::Drop(x, y))
                        .ok_or(transfer_reason::NOT_DROPPED),
                };
                match action {
                    Ok(action) => {
                        let cx = context.as_ref().ok_or("Missing session")?;
                        crate::files::handle_remote_hand_off(
                            cx.app,
                            &info.session_id,
                            transfer_id,
                            action,
                            cx.responses.clone(),
                        );
                    }
                    Err(reason) => io.reply(hand_off_refused(transfer_id, reason)).await?,
                }
            }
            msg @ WireMessage::HostFilePick { .. } if negotiated(info, EXT_HOST_FILE_PICKER) => {
                if held || elevated || view {
                    if let WireMessage::HostFilePick { transfer_id, token } = msg {
                        drop(Zeroizing::new(token));
                        io.reply(file_refused(transfer_id)).await?;
                    }
                } else {
                    let cx = context.as_ref().ok_or("Missing session")?;
                    crate::files::handle(cx.app, &info.session_id, msg)?;
                }
            }
            WireMessage::Input(InputEvent::ReleaseAllKeys) => {
                input.release_or_defer(desktop_state, &interactive)?;
            }
            WireMessage::SessionControl(cmd @ ControlCommand::SetQuality { .. }) => {
                pending.coalesce(cmd, generation)?;
            }
            // Both answer for themselves, and neither depends on the new screen layout.
            WireMessage::SessionControl(ControlCommand::RequestClipboard) => {
                if let Some(cx) = context
                    .as_ref()
                    .filter(|_| negotiated(info, EXT_CLIPBOARD_SYNC))
                {
                    let state = cx.app.state::<AppState>();
                    let queued =
                        crate::clipboard::Pull::admit(&state, &info.session_id).and_then(|pull| {
                            let request = ClipboardRequest::Pull(pull, cx.responses.clone());
                            cx.clipboard
                                .ask(request)
                                .map_err(|_| crate::clipboard::BUSY.into())
                        });
                    if let Err(error) = queued {
                        io.reply(crate::clipboard::pull_answer(&error)).await?;
                    }
                }
            }
            WireMessage::FileOffer {
                transfer_id, token, ..
            } if (files_held || view) && negotiated(info, EXT_FILE_TRANSFER) => {
                drop(Zeroizing::new(token));
                io.reply(file_refused(transfer_id)).await?;
            }
            msg @ (WireMessage::FileOffer { .. }
            | WireMessage::FileCancel { .. }
            | WireMessage::FileComplete { .. })
                if negotiated(info, EXT_FILE_TRANSFER) =>
            {
                let cx = context.as_ref().ok_or("Missing session")?;
                if crate::files::handle(cx.app, &info.session_id, msg).is_err() {
                    tracing::warn!("File transfer control rejected");
                }
            }
            // Released now or queued: once nothing holds it any more, nobody lets go again.
            // The viewer does not send the other keys that it holds again, so they stay down.
            WireMessage::Input(event) if held && lets_go(&event) => {
                pointer.follow(input.releases());
                // Not if its press was dropped.
                if pointer.admits(&event, false) {
                    input.or_defer(desktop_state, &interactive, |i| i.let_go(&event))?;
                }
            }
            _ if held => continue,
            WireMessage::Input(_) if elevated || bounds.is_none() || view => continue,
            WireMessage::Input(InputEvent::KeyChord { steps }) => {
                responses.ok_or("Missing session")?;
                if !negotiated(info, EXT_QUICK_ACTION_CHORD) {
                    return Err("Unnegotiated action".into());
                }
                if dark {
                    io.reply(action_rejected(ErrorCode::Unauthorized)).await?;
                    continue;
                }
                let now = Instant::now();
                actions.retain(|&sent| now.duration_since(sent) < Duration::from_secs(1));
                if actions.len() >= 5 {
                    io.reply(action_rejected(ErrorCode::RateLimited)).await?;
                    continue;
                }
                actions.push_back(now);
                if bytes.len() > 2048 + FRAME_HEADER_LEN || !valid_action(&steps) {
                    io.reply(action_rejected(ErrorCode::ProtocolMismatch))
                        .await?;
                    continue;
                }
                let chord = InputEvent::KeyChord { steps };
                let Some(bounds) = &bounds else { continue };
                if input
                    .with_input(|i| {
                        if privacy.permits(generation) {
                            i.inject(&chord, monitors, bounds)
                        } else {
                            Ok(())
                        }
                    })
                    .is_err()
                {
                    io.reply(action_rejected(ErrorCode::Internal)).await?;
                }
            }
            WireMessage::Input(event) => {
                if let InputEvent::MouseMove {
                    monitor_id,
                    norm_x,
                    norm_y,
                } = &event
                {
                    let allowed = current.active_ids.contains(monitor_id)
                        && !input.2.hides(Some(*monitor_id), &current.active_ids);
                    if !allowed
                        || !monitors.iter().any(|m| m.id == *monitor_id)
                        || !(0.0..=1.0).contains(norm_x)
                        || !(0.0..=1.0).contains(norm_y)
                    {
                        continue;
                    }
                }
                let Some(bounds) = &bounds else { continue };
                pointer.follow(input.releases());
                if !pointer.admits(&event, dark) {
                    continue;
                }
                let mut failure = None;
                let mut arrived = false;
                input.with_input(|i| {
                    // Again under this lock: a press from now on is after that release.
                    pointer.follow(input.releases());
                    if privacy.permits(generation) {
                        match i.inject(&event, monitors, bounds) {
                            Err(InputError::InvalidBounds | InputError::MonitorNotFound(_)) => {
                                refresh.store(true, Ordering::Release);
                            }
                            Err(e) if !desktop_state => return Err(e),
                            Err(e) => {
                                failure = Some(e);
                                if lets_go(&event) {
                                    // What cannot be released now is queued for later.
                                    let _ = i.let_go(&event);
                                }
                            }
                            Ok(()) => arrived = true,
                        }
                    }
                    Ok(())
                })?;
                pointer.tried(&event, arrived);
                let Some(error) = failure else {
                    failed_inputs = 0;
                    continue;
                };
                if interactive()
                    && PendingReleaseQueue::for_process().is_empty()
                    && !tailnet_desk_input::is_foreground_elevated()
                {
                    // Nothing blocks input any more, so the window that did has just
                    // closed. Only a failure that stays is worth a new connection.
                    failed_inputs += 1;
                    if failed_inputs == 1 {
                        tracing::warn!(%error, "dropped one remote input");
                    } else if failed_inputs >= MAX_FAILED_INPUTS {
                        tracing::warn!(%error, "remote input keeps failing");
                        return Err("Connection closed".into());
                    }
                }
            }
            WireMessage::SessionControl(cmd @ ControlCommand::SetActiveMonitors { .. })
                if multi =>
            {
                if !input.release_or_defer(desktop_state, &interactive)? {
                    if responses.is_some() {
                        io.reply(selection_refused(&current.active_ids)).await?;
                    }
                    continue;
                }
                pending.ordered(cmd, io.last).await?;
            }
            WireMessage::SessionControl(cmd @ ControlCommand::SelectMonitor { monitor_id }) => {
                if !multi && !info.monitors.iter().any(|m| m.id == monitor_id) {
                    return Err("Unknown monitor".into());
                }
                if !input.release_or_defer(desktop_state, &interactive)? {
                    continue;
                }
                pending.ordered(cmd, io.last).await?;
            }
            WireMessage::SessionControl(cmd @ ControlCommand::RequestKeyframe) => {
                pending.coalesce(cmd, generation)?
            }
            WireMessage::ClipboardText { text, .. } => {
                if let Some(cx) = &context {
                    cx.receive_clipboard(
                        &mut io,
                        &info.session_id,
                        ClipboardPayload::Text(text),
                        commits,
                    )
                    .await?;
                }
            }
            // `turned_away` has answered it already.
            WireMessage::SessionControl(ControlCommand::SendSas) if desktop_state => {}
            WireMessage::VideoCodecFeedback {
                monitor_id,
                failed_codec,
                reason,
                last_good_seq,
            } => {
                // In-app fallback host never advertises EXT_VIDEO_HEVC; ignore
                // unnegotiated codec feedback while keeping the session alive.
                tracing::debug!(
                    monitor_id,
                    ?failed_codec,
                    ?reason,
                    last_good_seq,
                    "ignoring unnegotiated video codec feedback in in-app host"
                );
            }
            WireMessage::SessionControl(ControlCommand::SetVideoCodec { preference }) => {
                // In-app fallback host never advertises EXT_VIDEO_HEVC; ignore
                // unnegotiated codec preference commands while keeping the session alive.
                tracing::debug!(
                    ?preference,
                    "ignoring unnegotiated video codec preference in in-app host"
                );
            }
            _ => return Err("Unsupported or unauthorized command".into()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn observed(ip: [u8; 4], name: &str) -> Scope {
        Scope {
            ip: ip.into(),
            network: "net".into(),
            self_peer_id: Some("self".into()),
            name: name.into(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn hosting_outlasts_a_tailscale_restart_and_a_rename() {
        let home = observed([100, 64, 0, 1], "pc");
        let answers = Mutex::new(std::collections::VecDeque::from([
            Ok(observed([100, 64, 0, 1], "renamed")),
            Err("busy".to_owned()),
            Ok(home.clone()),
        ]));
        answers
            .lock()
            .unwrap()
            .extend((0..60).map(|_| Err("Tailscale is offline".to_owned())));
        answers.lock().unwrap().push_back(Ok(home.clone()));
        let next = || std::future::ready(answers.lock().unwrap().pop_front().unwrap());
        // One lost answer or another name is nothing. Ten minutes away is, but only
        // as a reason to listen again.
        let heard = std::cell::Cell::new(None);
        let silent = || {
            let left = answers.lock().unwrap().len();
            heard.set(heard.get().or(Some(left)));
        };
        let change = watch_tailscale(&home, next, silent).await;
        assert_eq!(change, ScopeChange::Back);
        assert!(answers.lock().unwrap().is_empty());
        // Of the ten minutes, only the first three answers were not told.
        assert_eq!(heard.get(), Some(60 - 4 + 1));

        let other = || std::future::ready(Ok(observed([100, 64, 0, 9], "pc")));
        let change = watch_tailscale(&home, other, || panic!("it did answer")).await;
        assert_eq!(change, ScopeChange::Moved);
    }

    #[tokio::test]
    async fn an_in_app_host_tells_why_it_cannot_listen_again() {
        let state = AppState::default();
        turn_on(&state);
        let generation = state.lock().unwrap().host_generation;
        let shown = || {
            let config = serde_json::to_value(state.lock().unwrap().config()).unwrap();
            assert_eq!(config["enabled"], true);
            config.get("notReceiving").cloned()
        };
        assert_eq!(shown(), None);
        let news = std::cell::Cell::new(0);
        let tell = |reason| {
            let mut state = state.lock().unwrap();
            news.set(news.get() + u32::from(state.set_not_receiving(generation, reason)));
        };
        let mut lost = Listening::new(());
        lost.lose();
        let damaged = TlsIdentity {
            cert_der: vec![1],
            key_der: vec![2],
            fingerprint_sha256: "f".repeat(64),
        };
        // The page hears of it once, not with every attempt.
        for _ in 0..2 {
            let unused = |_: &TlsIdentity| -> std::future::Ready<Result<(), TailnetError>> {
                panic!("nobody could connect with it")
            };
            assert!(rebind(&lost, &damaged, unused, tell).await.is_none());
            assert_eq!((shown(), news.get()), (Some("identity".into()), 1));
        }
        let identity = test_identity();
        let taken = || TailnetError::Tls("the address is in use".into());
        assert_eq!(not_bound(&taken()), HostNotReceiving::Port);
        let bind = |_: &TlsIdentity| std::future::ready(Err(taken()));
        assert!(rebind(&lost, &identity, bind, tell).await.is_none());
        assert_eq!(shown(), Some("port".into()));
        for silent in [
            TailnetError::TailscaleTimeout,
            TailnetError::TailscaleUnavailable("stopped".into()),
        ] {
            assert_eq!(not_bound(&silent), HostNotReceiving::Tailscale);
        }

        // A listener that is over says nothing about the next one.
        turn_on(&state);
        assert_eq!(shown(), None);
        tell(Some(HostNotReceiving::Port));
        assert_eq!(shown(), None);
        state.lock().unwrap().stop_host();
        let config = state.lock().unwrap().config();
        assert_eq!((config.enabled, config.not_receiving), (false, None));
    }

    #[tokio::test(start_paused = true)]
    async fn a_socket_that_works_again_does_not_hide_that_tailscale_is_silent() {
        use HostNotReceiving::{Other, Port, Tailscale};
        let keeps_out = KeepsOut::default();
        let shown = std::cell::Cell::new((None, None));
        let home = observed([100, 64, 0, 1], "pc");
        let answers = std::cell::Cell::new(0);
        let next = || {
            answers.set(answers.get() + 1);
            let back = answers.get() == 5;
            std::future::ready(back.then(|| home.clone()).ok_or("offline".to_owned()))
        };
        // The fourth failure comes within the second after an error of the socket.
        let silent = || shown.set((keeps_out.tailscale_silent(), keeps_out.socket(None)));
        let change = watch_tailscale(&home, next, silent).await;
        assert_eq!(change, ScopeChange::Back);
        assert_eq!(shown.get(), (Some(Tailscale), Some(Tailscale)));
        // The new socket has to show first that it works.
        assert_eq!(keeps_out.tailscale_back(), Some(Tailscale));
        assert_eq!(keeps_out.socket(Some(Port)), Some(Port));
        assert_eq!(keeps_out.socket(None), None);
        // A lost socket is told as before, and stays known while Tailscale is silent.
        assert_eq!(keeps_out.socket(Some(Other)), Some(Other));
        assert_eq!(keeps_out.tailscale_silent(), Some(Tailscale));
        assert_eq!(keeps_out.socket(Some(Port)), Some(Tailscale));
    }

    fn test_identity() -> TlsIdentity {
        TlsIdentity::generate_self_signed("pc", [100, 64, 0, 1].into()).unwrap()
    }

    #[tokio::test]
    async fn a_host_that_listens_again_keeps_the_certificate_that_viewers_are_told() {
        // Every look at the folder without the file makes another certificate.
        let dir = std::env::temp_dir().join(format!("td-again-{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&dir).unwrap();
        let home = observed([100, 64, 0, 1], "pc");
        let identity = storage::identity(&dir, &home).unwrap();
        let told = identity.fingerprint_sha256.clone();
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let mut lost = Listening::new(String::new());
        lost.lose();
        let bind = |own: &TlsIdentity| std::future::ready(Ok(own.fingerprint_sha256.clone()));
        let bound = rebind(&lost, &identity, bind, |_| ()).await;
        assert_eq!(bound, Some(told));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_ends_does_not_shorten_the_wait_for_the_next_bind() {
        let identity = test_identity();
        let tries = std::cell::Cell::new(0);
        let taken = |_: &TlsIdentity| {
            tries.set(tries.get() + 1);
            std::future::ready(Err(TailnetError::Tls("the address is in use".into())))
        };
        let mut listening = Listening::new(());
        listening.lose();
        let start = tokio::time::Instant::now();
        assert!(rebind(&listening, &identity, taken, |_| ()).await.is_none());
        listening.not_bound(tokio::time::Instant::now());
        for _ in 0..3 {
            // The listener drops the future for the client and starts it again.
            let bound = rebind(&listening, &identity, taken, |_| ());
            let ended = timeout(Duration::from_millis(500), bound).await;
            assert!(ended.is_err());
            assert_eq!(tries.get(), 1);
        }
        assert!(rebind(&listening, &identity, taken, |_| ()).await.is_none());
        assert_eq!((tries.get(), start.elapsed().as_secs()), (2, 2));
    }

    #[test]
    fn a_viewer_learns_why_it_was_turned_away() {
        let code = |error| match refusal(error) {
            Some(WireMessage::Error { code, .. }) => Some(code),
            _ => None,
        };
        for busy in [
            "Session busy",
            "PIN verification busy",
            "Host already connected",
            "Host disabled",
        ] {
            assert_eq!(code(busy), Some(ErrorCode::PeerRejected));
        }
        for locked in ["No monitor", "Interactive desktop unavailable"] {
            assert_eq!(code(locked), Some(ErrorCode::DesktopAccessDenied));
        }
        // Anything else says nothing about this PC to a stranger.
        assert_eq!(code("Invalid approval"), None);
    }

    #[test]
    fn a_change_of_this_pc_during_a_sign_in_is_not_told_as_a_wrong_sign_in() {
        let told = |reason: &str| match refusal(reason) {
            Some(WireMessage::Error { message, .. }) => Some(message),
            _ => None,
        };
        for resumes in [false, true] {
            assert_eq!(
                changed_meanwhile(true, true, false, false, resumes),
                None,
                "then only the sign-in counts"
            );
            // Hosting that is off comes first: nothing else matters then.
            for (policy_ok, expired) in [(true, false), (false, true)] {
                let off = changed_meanwhile(false, policy_ok, expired, false, resumes);
                assert_eq!(told(off.unwrap()).as_deref(), Some("Host disabled"));
            }
            let blocked = changed_meanwhile(true, false, false, false, resumes).unwrap();
            assert_eq!(told(blocked).as_deref(), Some("Connection declined"));
        }
        for (expired, restricted) in [(true, false), (false, true)] {
            let closed = changed_meanwhile(true, true, expired, restricted, false).unwrap();
            assert!(told(closed).is_none());
            // A viewer that resumes needs an answer, or it goes on trying.
            assert_eq!(
                changed_meanwhile(true, true, expired, restricted, true),
                None
            );
        }
    }

    #[test]
    fn a_change_right_before_the_session_opens_does_not_drop_a_valid_device() {
        let check = |policy_ok, device_ok, restricted, resumes| {
            last_check(policy_ok, || device_ok, || restricted, resumes)
        };
        for resumes in [false, true] {
            assert_eq!(check(true, true, false, resumes), Ok(()));
            // Only this one is answered as a refused credential.
            assert_eq!(check(true, false, false, resumes), Err(None));
            assert_eq!(check(true, false, true, resumes), Err(None));
            for (device_ok, restricted) in [(true, false), (false, true)] {
                let blocked = check(false, device_ok, restricted, resumes);
                assert_eq!(blocked, Err(Some("Connection declined")));
            }
        }
        assert_eq!(
            check(true, true, true, false),
            Err(Some("Connection cancelled"))
        );
        // A viewer that resumes needs an answer, or it goes on trying.
        assert_eq!(check(true, true, true, true), Err(None));
    }

    #[test]
    fn a_fixed_layout_does_not_open_before_the_displays_are_restored() {
        let automatic = tailnet_desk_service::reconnect_client_name("before");
        for (name, resumes) in [("pc", false), ("pc", true), (&automatic, false)] {
            assert_eq!(too_early(true, false, resumes, name), None);
            assert_eq!(too_early(false, true, resumes, name), None);
        }
        // A person is told to try again later.
        let told = too_early(false, false, false, "pc").unwrap();
        assert!(refusal(told).is_some());
        // An automatic attempt has to go on. An answer would end it.
        for (name, resumes) in [("pc", true), (&automatic, false)] {
            for closed in [
                too_early(false, false, resumes, name).unwrap(),
                no_capture(false, resumes, name),
                no_capture(true, resumes, name),
                no_monitor(resumes, name),
            ] {
                assert!(refusal(closed).is_none() && transient(closed));
            }
        }
        assert!(refusal(no_monitor(false, "pc")).is_some());
        // The same reason as from the service. A locked screen has its own.
        for (locked, reason) in [
            (false, "Screen capture unavailable"),
            (true, "Interactive desktop unavailable"),
        ] {
            assert_eq!(
                refusal(no_capture(locked, false, "pc")),
                Some(WireMessage::Error {
                    code: ErrorCode::DesktopAccessDenied,
                    message: reason.into(),
                })
            );
        }
    }

    #[test]
    fn a_sign_in_that_ends_a_waiting_session_needs_the_screens_it_was_told_of() {
        let chosen = sample_info().monitors;
        let mut original = chosen.clone();
        original[0].width += 640;
        // The waiting session had changed the size, or it had not.
        assert!(!still_announced(&chosen, || true, || Some(original)));
        assert!(still_announced(&chosen, || true, || Some(chosen.clone())));
        assert!(!still_announced(&chosen, || true, || None));
        // The restore hangs. What is read then can still change.
        let early = || -> Option<Vec<MonitorInfo>> { panic!("read before the restore") };
        assert!(!still_announced(&chosen, || false, early));
    }

    #[tokio::test]
    async fn peer_tag_policy_never_reuses_pre_consent_tags_for_a_session_or_grant() {
        let policy = PeerTagPolicy {
            network: "office".into(),
            dns_suffix: "office".into(),
            tags: vec!["tag:team".into()],
            ..Default::default()
        };
        let admitted_after_edit = |peer| {
            let state = AppState::default();
            let mut session = crate::transport::test_session();
            session.info.is_host = true;
            session.peer = Some(peer);
            state.lock().unwrap().incoming = Some(session);
            state.enforce_peer_tag_policy(&policy).unwrap().is_none()
        };
        let untagged = crate::transport::test_peer();
        let mut tagged = untagged.clone();
        tagged.tags = policy.tags.clone();
        let current = |peer| std::future::ready(Ok(peer));
        assert!(
            admission_tag_proof(&tagged, Some(policy.clone()), current(untagged.clone()))
                .await
                .is_err()
        );
        let refreshed =
            admission_tag_proof(&untagged, Some(policy.clone()), current(tagged.clone()))
                .await
                .unwrap();
        let mut peer = untagged.clone();
        apply_session_proof(&mut peer, refreshed);
        assert!(admitted_after_edit(peer));

        // The gate was off at consent. A later edit must keep the verified
        // member connected, but not one which lost the tag during the wait.
        let unrestricted = || Some(PeerTagPolicy::default());
        for (latest, allowed) in [(tagged.clone(), true), (untagged.clone(), false)] {
            let mut prior = tagged.clone();
            prior.verified_at_unix -= 1;
            let proof = admission_tag_proof(&prior, unrestricted(), current(latest.clone()))
                .await
                .unwrap();
            apply_session_proof(&mut prior, proof);
            assert_eq!(prior, latest);
            assert_eq!(admitted_after_edit(prior), allowed);
        }

        let mut prior = untagged;
        let skipped = admission_tag_proof(&prior, unrestricted(), async {
            panic!("an unrestricted, untagged sign-in should not probe")
        })
        .await
        .unwrap();
        apply_session_proof(&mut prior, skipped);
        let block_only = PeerTagPolicy {
            blocked_tags: vec!["tag:guest".into()],
            inactive_tags: policy.tags.clone(),
            ..policy.clone()
        };
        assert!(
            crate::device_access::check_peer_tags(&block_only, &prior, now_unix().unwrap())
                .is_err()
        );
        assert!(!admitted_after_edit(prior));

        let failed = || std::future::ready(Err("Peer verification unavailable".into()));
        assert!(admission_tag_proof(&tagged, None, current(tagged.clone()))
            .await
            .is_err());
        let proof = admission_tag_proof(&tagged, unrestricted(), failed())
            .await
            .unwrap();
        apply_session_proof(&mut tagged, proof);
        assert!(!admitted_after_edit(tagged));
        assert!(renewed_tag_proof(Some(policy), failed()).await.is_err());
        assert!(renewed_tag_proof(unrestricted(), failed())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn peer_tag_policy_refuses_a_view_only_peer_without_probing_for_control() {
        let dir =
            std::env::temp_dir().join(format!("td-control-cap-{:032x}", rand::random::<u128>()));
        let store = HostStore::for_dir(dir.clone(), false);
        let mut peer = crate::transport::test_peer();
        peer.tags.push("tag:team".into());
        store
            .change_peer_tag_policy(&PeerTagPolicy {
                network: peer.tailnet_name.clone(),
                dns_suffix: peer.tag_dns_suffix().into(),
                tags: peer.tags.clone(),
                ..Default::default()
            })
            .unwrap();
        let set_cap = |enabled| {
            store
                .set_peer_view_only(
                    &peer.tailnet_name,
                    &peer.peer_id,
                    &peer.host_name,
                    &peer.tailscale_ip.to_string(),
                    enabled,
                )
                .unwrap();
        };
        let failed = || std::future::ready(Err("Peer verification unavailable".into()));
        set_cap(true);
        assert!(matches!(
            probe_control(&store, &peer, failed()).await,
            Ok(ControlProbe::Capped)
        ));
        set_cap(false);
        assert!(probe_control(&store, &peer, failed()).await.is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn peer_tag_policy_paused_control_refusal_keeps_verified_membership() {
        let dir =
            std::env::temp_dir().join(format!("td-control-paused-{:032x}", rand::random::<u128>()));
        let store = HostStore::for_dir(dir.clone(), false);
        let mut peer = crate::transport::test_peer();
        peer.tags.push("tag:office".into());
        let mut session = crate::transport::test_session();
        let id = session.info.session_id.clone();
        session.info.is_host = true;
        session.info.view_only = true;
        session.host_auth_mode = Some(AuthMode::UnattendedPin);
        session.peer = Some(peer.clone());
        let state = AppState::default();
        state.lock().unwrap().incoming = Some(session);
        let ip = peer.tailscale_ip.to_string();
        let cap = |enabled| {
            store
                .set_peer_view_only(
                    &peer.tailnet_name,
                    &peer.peer_id,
                    &peer.host_name,
                    &ip,
                    enabled,
                )
                .unwrap();
        };
        let capped = || {
            store
                .peer_view_only(&peer.tailnet_name, &peer.peer_id)
                .unwrap()
        };
        for disabled in [true, false] {
            let mut policy = PeerTagPolicy {
                network: peer.tailnet_name.clone(),
                dns_suffix: peer.tag_dns_suffix().into(),
                tags: peer.tags.clone(),
                disabled,
                ..Default::default()
            };
            if !disabled {
                policy.inactive_tags.clone_from(&policy.tags);
            }
            store.change_peer_tag_policy(&policy).unwrap();
            cap(true);
            assert!(matches!(
                probe_control(&store, &peer, async { panic!("unexpected lookup") }).await,
                Ok(ControlProbe::Capped)
            ));
            cap(false);
            let ControlProbe::Checked(proof) =
                probe_control(&store, &peer, async { panic!("unexpected lookup") })
                    .await
                    .unwrap()
            else {
                panic!("control was not probed");
            };
            assert!(proof.is_none());
            // A cap saved while the request waited for the session lock wins.
            cap(true);
            let mut inner = state.lock().unwrap();
            assert!(promote_control(&mut inner, &id, &store, proof, capped)
                .unwrap()
                .is_none());
            let session = inner.session(&id).unwrap();
            assert!(session.info.view_only);
            assert_eq!(session.peer.as_ref(), Some(&peer));
        }
        cap(false);
        let mut inner = state.lock().unwrap();
        inner.session(&id).unwrap().peer.as_mut().unwrap().ttl_secs = 0;
        assert!(promote_control(&mut inner, &id, &store, None, capped).is_err());
        assert!(inner.session(&id).unwrap().info.view_only);
        inner.session(&id).unwrap().peer = Some(peer.clone());
        let granted = promote_control(&mut inner, &id, &store, None, capped)
            .unwrap()
            .unwrap();
        assert!(!granted.view_only);
        let session = inner.session(&id).unwrap();
        assert!(!session.peer.as_ref().unwrap().tags_verified);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn peer_tag_policy_lapsed_credential_keeps_live_view_but_never_grants_control() {
        let dir =
            std::env::temp_dir().join(format!("td-lapsed-control-{:032x}", rand::random::<u128>()));
        let store = HostStore::for_dir(dir.clone(), false);
        store.set_remember_policy(true).unwrap();
        let peer = crate::transport::test_peer();
        let then = now_unix().unwrap() - DEVICE_GRANT_TTL_SECS - 60;
        let enrolled = VerifiedPeer {
            verified_at_unix: then,
            ..peer.clone()
        };
        let devices = DeviceSession::default();
        DeviceAttempt::prepare(
            store.clone(),
            &enrolled,
            Some("host"),
            &"a".repeat(64),
            false,
            then,
        )
        .unwrap()
        .offer(then)
        .unwrap()
        .accept(&devices, [1; 32], then)
        .unwrap();
        let mode = Some(AuthMode::RememberedDevice);
        let mut session = crate::transport::test_session();
        let id = session.info.session_id.clone();
        session.info.is_host = true;
        session.info.view_only = true;
        session.host_auth_mode = mode;
        session.devices = devices.clone();
        session.peer = Some(peer.clone());
        let state = AppState::default();
        let mut inner = state.lock().unwrap();
        inner.incoming = Some(session);
        check_live_host(&store, &peer, mode, true, &devices).unwrap();
        assert!(promote_control(&mut inner, &id, &store, None, || false)
            .unwrap()
            .is_none());
        let session = inner.session(&id).unwrap();
        assert!(session.info.view_only);
        assert_eq!(session.peer.as_ref(), Some(&peer));
        store.set_remember_policy(false).unwrap();
        assert!(check_live_host(&store, &peer, mode, true, &devices).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn peer_tag_policy_rechecks_control_when_the_gate_changes_during_verification() {
        let dir =
            std::env::temp_dir().join(format!("td-control-tags-{:032x}", rand::random::<u128>()));
        let store = HostStore::for_dir(dir.clone(), false);
        let mut session = crate::transport::test_session();
        let mut peer = crate::transport::test_peer();
        peer.tags.push("tag:old".into());
        peer.verified_at_unix -= 1;
        session.peer = Some(peer.clone());
        session.host_auth_mode = Some(AuthMode::UnattendedPin);
        session.info.view_only = true;
        assert!(check_control_proof(&mut session, &store, None).unwrap());
        assert_eq!(session.peer.as_ref(), Some(&peer));

        let policy = PeerTagPolicy {
            network: peer.tailnet_name.clone(),
            dns_suffix: peer.tag_dns_suffix().into(),
            tags: vec!["tag:team".into()],
            ..Default::default()
        };
        store.change_peer_tag_policy(&policy).unwrap();
        // Neither a skipped probe nor a result obtained before the edit can unlock input.
        assert!(check_control_proof(&mut session, &store, None).is_err());
        assert!(check_control_proof(&mut session, &store, Some(peer.clone())).is_err());
        peer.tags = policy.tags;
        // A competing lookup in the same clock tick cannot undo the denial.
        assert!(check_control_proof(&mut session, &store, Some(peer.clone())).is_err());
        peer.verified_at_unix += 1;
        assert!(check_control_proof(&mut session, &store, Some(peer.clone())).unwrap());
        assert_eq!(session.peer.as_ref(), Some(&peer));

        // A later successful periodic check can win the race with this probe.
        let mut earlier = peer.clone();
        earlier.verified_at_unix -= 1;
        assert!(check_control_proof(&mut session, &store, Some(earlier.clone())).unwrap());
        assert_eq!(session.peer.as_ref(), Some(&peer));
        // A real loss of membership on either side is not a timing inversion.
        let mut removed = earlier.clone();
        removed.tags.clear();
        assert!(check_control_proof(&mut session, &store, Some(removed)).is_err());
        session.peer.as_mut().unwrap().tags.clear();
        assert!(check_control_proof(&mut session, &store, Some(earlier.clone())).is_err());
        session.peer = Some(VerifiedPeer {
            ttl_secs: 0,
            ..peer.clone()
        });
        assert!(check_control_proof(&mut session, &store, Some(earlier)).is_err());
        session.peer = Some(peer.clone());

        store
            .set_peer_inbound_policy(
                &peer.tailnet_name,
                &peer.peer_id,
                &peer.host_name,
                &peer.tailscale_ip.to_string(),
                PeerInboundPolicy::AlwaysApprove,
            )
            .unwrap();
        assert!(check_control_proof(&mut session, &store, Some(peer.clone())).is_err());
        session.host_auth_mode = Some(AuthMode::HostApprovalPopup);
        assert!(check_control_proof(&mut session, &store, Some(peer)).unwrap());

        // Turning off the tag gate does not turn off the approval rule.
        store
            .change_peer_tag_policy(&PeerTagPolicy::default())
            .unwrap();
        session.host_auth_mode = Some(AuthMode::UnattendedPin);
        assert!(check_control_proof(&mut session, &store, None).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn peer_tag_policy_control_cannot_reuse_a_probe_from_before_a_failed_lookup() {
        let dir =
            std::env::temp_dir().join(format!("td-control-failed-{:032x}", rand::random::<u128>()));
        let store = HostStore::for_dir(dir.clone(), false);
        let mut session = crate::transport::test_session();
        let mut peer = crate::transport::test_peer();
        peer.tags.push("tag:team".into());
        store
            .change_peer_tag_policy(&PeerTagPolicy {
                network: peer.tailnet_name.clone(),
                dns_suffix: peer.tag_dns_suffix().into(),
                tags: peer.tags.clone(),
                ..Default::default()
            })
            .unwrap();
        let now = peer.verified_at_unix;
        session.host_auth_mode = Some(AuthMode::UnattendedPin);
        session.peer = Some(VerifiedPeer {
            verified_at_unix: now - 4,
            ..peer.clone()
        });
        session
            .tag_history
            .invalidate(session.peer.as_mut().unwrap(), now - 1);
        for time in [now - 2, now - 1] {
            let delayed = VerifiedPeer {
                verified_at_unix: time,
                ..peer.clone()
            };
            assert!(check_control_proof(&mut session, &store, Some(delayed)).is_err());
            assert!(session.peer.as_ref().unwrap().tags.is_empty());
        }
        assert!(check_control_proof(&mut session, &store, Some(peer.clone())).unwrap());
        let mut impostor = peer.clone();
        impostor.peer_id = "other".into();
        assert!(check_control_proof(&mut session, &store, Some(impostor)).is_err());
        assert_eq!(session.peer.as_ref(), Some(&peer));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn peer_tag_policy_device_consent_requires_the_grants_own_membership() {
        let dir =
            std::env::temp_dir().join(format!("td-consent-tags-{:032x}", rand::random::<u128>()));
        let store = HostStore::for_dir(dir.clone(), false);
        store.set_remember_policy(true).unwrap();
        let mut peer = crate::transport::test_peer();
        peer.tags.push("tag:team".into());
        let now = peer.verified_at_unix;
        let policy = PeerTagPolicy {
            network: peer.tailnet_name.clone(),
            dns_suffix: peer.tag_dns_suffix().into(),
            tags: peer.tags.clone(),
            ..Default::default()
        };
        let fingerprint = "a".repeat(64);
        let offer = || {
            DeviceAttempt::prepare(store.clone(), &peer, Some("host"), &fingerprint, false, now)
                .unwrap()
                .offer(now)
                .unwrap()
        };
        let mut session = crate::transport::test_session();
        session.peer = Some(peer.clone());
        let consent = offer();
        let skipped = renewed_tag_proof(Some(store.peer_tag_policy().unwrap()), async {
            panic!("an unrestricted offer should not probe")
        })
        .await
        .unwrap();
        let evidence = grant_evidence(&mut session.peer, &session.tag_history, skipped)
            .unwrap()
            .into_owned();
        store.change_peer_tag_policy(&policy).unwrap();
        assert_eq!(
            consent.accept_for(&session.devices, &evidence, [1; 32], now),
            None
        );

        // Both tags were allowed at the start of the probe. A block added
        // during consent must still see the older probe's conflicting tag.
        let mut initial = policy.clone();
        initial.tags.push("tag:visitor".into());
        store.change_peer_tag_policy(&initial).unwrap();
        let consent = offer();
        let delayed = VerifiedPeer {
            verified_at_unix: now - 1,
            tags: vec!["tag:visitor".into()],
            ..peer.clone()
        };
        let proof = renewed_tag_proof(Some(initial), std::future::ready(Ok(delayed)))
            .await
            .unwrap();
        session.peer = Some(peer.clone());
        let evidence = grant_evidence(&mut session.peer, &session.tag_history, proof)
            .unwrap()
            .into_owned();
        store
            .change_peer_tag_policy(&PeerTagPolicy {
                blocked_tags: vec!["tag:visitor".into()],
                inactive_tags: policy.tags.clone(),
                ..policy.clone()
            })
            .unwrap();
        assert_eq!(
            consent.accept_for(&session.devices, &evidence, [2; 32], now),
            None
        );
        assert!(store.device_access(now).unwrap().devices.is_empty());
        assert_eq!(session.peer.as_ref(), Some(&peer));

        let evidence = grant_evidence(&mut session.peer, &session.tag_history, Some(peer.clone()))
            .unwrap()
            .into_owned();
        assert!(offer()
            .accept_for(&session.devices, &evidence, [3; 32], now)
            .is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn fresh_approval_during_recovery_uses_its_own_deadline() {
        #[derive(Clone, Copy, Debug)]
        enum Action {
            Allow,
            Deny,
            CloseAndClick,
            CancelFirst,
        }
        use Action::*;

        // Milliseconds since disconnect. The new 30 s prompt starts at +20 s.
        let accepted = Some((AuthStatus::Accepted, None));
        let expired = Some((AuthStatus::Rejected, Some("approvalTimedOut")));
        for (at_ms, ttl, action, expected) in [
            (42_000, 180, Allow, accepted),
            (42_000, 180, Deny, Some((AuthStatus::Rejected, None))),
            (42_000, 22, Allow, expired),
            (42_000, 180, CloseAndClick, None),
            (42_000, 180, CancelFirst, None),
            (49_999, 180, Allow, accepted),
            (50_000, 180, Allow, expired),
            (50_001, 180, Allow, expired),
        ] {
            let case = format!("S1 app {action:?} ttl={ttl}s at +{at_ms}ms");
            let start = tokio::time::Instant::now();
            let state = AppState::default();
            turn_on(&state);
            let verified_peer = |ttl_secs| VerifiedPeer {
                tailnet_name: "net".into(),
                ttl_secs,
                ..test_peer()
            };
            let session = |id: &str, peer: &VerifiedPeer| {
                let mut session = test_session();
                session.info.session_id = id.into();
                session.peer = Some(peer.clone());
                session.host_auth_mode = Some(AuthMode::HostApprovalPopup);
                session
            };
            let initial = state.reserve().unwrap();
            let old = initial.id.clone();
            initial
                .activate_host(session(&old, &verified_peer(180)), 1, None)
                .unwrap();
            let lost = {
                let mut host = state.lock().unwrap();
                let _ticket = host.issue_ticket(&old, 1, None, &[]).unwrap();
                host.wait_for_resume(&old, 1).unwrap().0
            };
            assert_eq!(
                lost.deadline - start,
                Duration::from_secs(30),
                "{case}: grace"
            );
            tokio::time::advance(Duration::from_secs(20)).await;
            let peer = verified_peer(ttl);
            let offer = state
                .lock()
                .unwrap()
                .offer_resume(&peer, 1, true)
                .unwrap()
                .unwrap();
            let (request, reply) = state.approval(peer.clone(), 1, false, false).unwrap();
            let (viewer, mut stream) = tokio::io::duplex(32);
            tokio::time::advance(Duration::from_millis(9_999)).await;
            assert!(
                state.lock().unwrap().expire_slot(&lost).is_none(),
                "{case}: +29999ms early retirement"
            );
            tokio::time::advance(Duration::from_millis(1)).await;
            let retired = state
                .lock()
                .unwrap()
                .expire_slot(&lost)
                .unwrap_or_else(|| panic!("{case}: +30s missing retirement"));
            assert!(retired.session_id == old, "{case}: +30s wrong session");
            let pending = state.pending_approvals().unwrap();
            assert!(
                matches!(pending.as_slice(), [p] if p.request_id == request.request_id),
                "{case}: +30s prompt lost or replaced"
            );
            tokio::time::advance(Duration::from_millis(at_ms - 30_000)).await;
            assert_eq!(
                start.elapsed(),
                Duration::from_millis(at_ms),
                "{case}: clock"
            );
            let respond = |allow| {
                state
                    .respond_approval(&request.request_id, allow, false)
                    .unwrap()
            };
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
                result = approval_reply(&mut stream, reply) => result,
                () = std::future::ready(()) => panic!("{case}: stalled decision"),
            };
            if result.is_err() {
                // Mirror the host's EOF cleanup before the late operator click.
                assert!(!respond(false), "{case}: cancellation");
            }
            assert!(
                state.pending_approvals().unwrap().is_empty(),
                "{case}: cleanup"
            );
            assert!(!respond(true), "{case}: late approval accepted");
            let Some((expected_status, reason)) = expected else {
                assert_eq!(
                    result.err().as_deref(),
                    Some("Connection closed"),
                    "{case}: EOF"
                );
                assert!(
                    state.lock().unwrap().host_session().is_none(),
                    "{case}: unexpected session"
                );
                continue;
            };
            let mut auth = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
            let mut outcome = AuthOutcome::default();
            let reply = result.unwrap_or_else(|_| panic!("{case}: missing reply"));
            let status = outcome.approval(&mut auth, reply);
            assert_eq!(status, expected_status, "{case}: verdict");
            assert_eq!(
                outcome.approval_timed_out,
                reason.is_some(),
                "{case}: timeout"
            );
            if status == AuthStatus::Accepted {
                let (retired, reservation) = state
                    .take_over_waiting(&offer, &peer, 1, || true)
                    .unwrap_or_else(|_| panic!("{case}: takeover failed"));
                assert!(retired.is_none(), "{case}: duplicate retirement");
                let id = reservation.id.clone();
                let next = session(&id, &peer);
                open_session(&state, Some(reservation), next, 1, 0, || true)
                    .unwrap_or_else(|_| panic!("{case}: activation failed"));
                assert!(id != old, "{case}: reused session");
                let host = state.lock().unwrap();
                assert!(
                    host.host_session().is_some_and(|s| s.session_id == id),
                    "{case}: new session"
                );
            } else {
                let expired = peer.is_expired(peer.verified_at_unix + (at_ms - 20_000) / 1_000);
                let answer = outcome
                    .rejection(status, auth.mode, true, true, expired, false)
                    .unwrap();
                assert!(
                    matches!(
                        answer,
                        WireMessage::AuthResponse {
                            status: AuthStatus::Rejected,
                            reason: actual,
                            session_id: None,
                            resume_token: None,
                            ..
                        } if actual.as_deref() == reason
                    ),
                    "{case}: rejection response"
                );
                assert_eq!(
                    outcome
                        .rejection(status, auth.mode, true, false, expired, false)
                        .unwrap_err(),
                    "Connection declined",
                    "{case}: policy recheck"
                );
                assert!(
                    state.lock().unwrap().host_session().is_none(),
                    "{case}: unexpected session"
                );
            }
        }
    }

    #[tokio::test]
    async fn approval_is_revoked_on_client_eof_before_reply() {
        let (client, mut server) = tokio::io::duplex(32);
        let (send, reply) = oneshot::channel();
        drop(client);
        assert_eq!(
            approval_reply(&mut server, reply).await.unwrap_err(),
            "Connection closed"
        );
        assert!(send.send(ApprovalReply::default()).is_err());
    }

    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncWriteExt;

    #[tokio::test(start_paused = true)]
    async fn saturated_controls_drain_during_partial_reads_and_stop_on_close() {
        let quality = |target_fps| ControlCommand::SetQuality {
            profile: QualityProfile::Balanced,
            target_fps,
        };
        let select = ControlCommand::SelectMonitor { monitor_id: 0 };
        let wire = encode_wire_message(&WireMessage::SessionControl(select.clone())).unwrap();
        for cut in [4, FRAME_HEADER_LEN + 1] {
            let info = sample_info();
            let (mut tx, mut rx) = tokio::io::duplex(4096);
            let (ctl, mut commands) = mpsc::channel(16);
            for _ in 0..16 {
                ctl.try_send(quality(1)).unwrap();
            }
            for cmd in [
                quality(10),
                ControlCommand::RequestKeyframe,
                quality(60),
                ControlCommand::RequestKeyframe,
            ] {
                write(&mut tx, WireMessage::SessionControl(cmd))
                    .await
                    .unwrap();
            }
            tx.write_all(&wire[..cut]).await.unwrap();
            let releases = Arc::new(AtomicUsize::new(0));
            let guard = HostSessionGuard::new(CountReleases(releases.clone()));
            let read = read_controls(&mut rx, &info, ctl, guard, || true);
            tokio::pin!(read);
            assert!(timeout(Duration::from_millis(10), &mut read).await.is_err());
            for _ in 0..16 {
                assert_eq!(commands.try_recv().unwrap(), quality(1));
            }
            assert!(timeout(Duration::from_millis(10), &mut read).await.is_err());
            assert_eq!(commands.try_recv().unwrap(), quality(60));
            assert_eq!(
                commands.try_recv().unwrap(),
                ControlCommand::RequestKeyframe
            );
            assert!(commands.try_recv().is_err());
            tx.write_all(&wire[cut..]).await.unwrap();
            assert!(timeout(Duration::from_millis(10), &mut read).await.is_err());
            assert_eq!(releases.load(Ordering::SeqCst), 1);
            assert_eq!(commands.try_recv().unwrap(), select);
            drop(commands);
            write(&mut tx, WireMessage::SessionControl(quality(30)))
                .await
                .unwrap();
            assert_eq!(read.await.unwrap_err(), "Capture stopped");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ordered_controls_release_input_before_waiting_for_capacity() {
        let mut info = sample_info();
        info.capabilities = extensions();
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        let (ctl, mut commands) = mpsc::channel(1);
        ctl.try_send(ControlCommand::RequestKeyframe).unwrap();
        let ordered = [
            ControlCommand::SetViewOnly { view_only: true },
            ControlCommand::SetActiveMonitors {
                monitor_ids: vec![0],
            },
            ControlCommand::SelectMonitor { monitor_id: 0 },
        ];
        for cmd in &ordered {
            write(&mut tx, WireMessage::SessionControl(cmd.clone()))
                .await
                .unwrap();
        }
        let releases = Arc::new(AtomicUsize::new(0));
        let guard = HostSessionGuard::new(CountReleases(releases.clone()));
        let read = read_controls(&mut rx, &info, ctl, guard, || true);
        tokio::pin!(read);
        assert!(timeout(Duration::from_millis(10), &mut read).await.is_err());
        assert_eq!(releases.load(Ordering::SeqCst), 1);
        assert_eq!(
            commands.try_recv().unwrap(),
            ControlCommand::RequestKeyframe
        );
        for expected in ordered {
            assert!(timeout(Duration::from_millis(10), &mut read).await.is_err());
            assert_eq!(commands.try_recv().unwrap(), expected);
        }
        assert_eq!(releases.load(Ordering::SeqCst), 3);
    }

    use tailnet_desk_input::MockInputInjector;

    struct Keyboard(Arc<Mutex<MockInputInjector>>);
    impl InputInjector for Keyboard {
        fn inject(
            &mut self,
            event: &InputEvent,
            monitors: &[MonitorInfo],
            bounds: &VirtualDesktopBounds,
        ) -> Result<(), InputError> {
            self.0.lock().unwrap().inject(event, monitors, bounds)
        }

        fn release_all_stuck_keys(&mut self) -> Result<usize, InputError> {
            self.0.lock().unwrap().release_all_stuck_keys()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn view_only_during_a_desktop_switch_releases_keys_before_capture_unblocks() {
        let key = |scancode, pressed| InputEvent::Key {
            scancode,
            extended: false,
            pressed,
            virtual_key: None,
        };
        let mut info = sample_info();
        info.capabilities.push(EXT_DESKTOP_STATE.into());
        let keyboard = Arc::new(Mutex::new(MockInputInjector::new()));
        let guard = HostSessionGuard::new(Keyboard(keyboard.clone()));
        let desktop = std::cell::Cell::new(true);
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        let (ctl, mut commands) = mpsc::channel(1);
        ctl.try_send(ControlCommand::RequestKeyframe).unwrap();
        let read = read_controls(&mut rx, &info, ctl, guard, || desktop.get());
        tokio::pin!(read);
        let tick = Duration::from_millis(1);
        write(&mut tx, WireMessage::Input(key(0x1d, true)))
            .await
            .unwrap();
        assert!(timeout(tick, &mut read).await.is_err());
        assert_eq!(keyboard.lock().unwrap().events, [key(0x1d, true)]);

        desktop.set(false);
        let restrict = ControlCommand::SetViewOnly { view_only: true };
        for message in [
            WireMessage::SessionControl(restrict.clone()),
            WireMessage::Input(key(0x1e, true)),
            WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "done".into(),
            }),
        ] {
            write(&mut tx, message).await.unwrap();
        }
        assert!(timeout(tick, &mut read).await.is_err());
        let released = [key(0x1d, true), key(0x1d, false)];
        assert_eq!(keyboard.lock().unwrap().events, released);
        desktop.set(true);
        assert_eq!(
            commands.try_recv().unwrap(),
            ControlCommand::RequestKeyframe
        );
        read.await.unwrap();
        assert_eq!(commands.try_recv().unwrap(), restrict);
        assert_eq!(keyboard.lock().unwrap().events, released);
    }

    #[tokio::test(start_paused = true)]
    async fn pending_paste_cannot_cross_a_pause_and_view_only_downgrade() {
        let key = |scancode, pressed| InputEvent::Key {
            scancode,
            extended: false,
            pressed,
            virtual_key: None,
        };
        let mut info = sample_info();
        info.capabilities.push(EXT_DESKTOP_STATE.into());
        let keyboard = Arc::new(Mutex::new(MockInputInjector::new()));
        let gate = open_gate();
        let commits = PendingCommits::default();
        let refresh = AtomicBool::new(false);
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        let (ctl, mut commands) = mpsc::channel(2);
        let (responses, mut replies) = mpsc::channel(2);
        let read = read_session_controls(
            &mut rx,
            &info,
            ctl,
            HostSessionGuard::new(Keyboard(keyboard.clone())),
            || true,
            gate.clone(),
            None,
            &refresh,
            &commits,
            Some(&responses),
        );
        tokio::pin!(read);
        let tick = Duration::from_millis(1);
        write(&mut tx, WireMessage::Input(key(0x1d, true)))
            .await
            .unwrap();
        assert!(timeout(tick, &mut read).await.is_err());
        assert_eq!(keyboard.lock().unwrap().events, [key(0x1d, true)]);

        let mut commit = commits.begin();
        let restrict = ControlCommand::SetViewOnly { view_only: true };
        for message in [
            WireMessage::Input(key(0x2f, true)),
            WireMessage::SessionControl(restrict.clone()),
            WireMessage::AckState { epoch: 1 },
            WireMessage::Input(key(0x1e, true)),
            WireMessage::Ping { timestamp_ms: 5 },
        ] {
            write(&mut tx, message).await.unwrap();
        }
        assert!(timeout(tick, &mut read).await.is_err());
        assert!(commands.is_empty());
        assert_eq!(keyboard.lock().unwrap().events, [key(0x1d, true)]);

        // Reopen before the successful write completes. Only the old generation is barred.
        gate.set(true);
        gate.set(false);
        commit.written();
        drop(commit);
        assert!(timeout(tick, &mut read).await.is_err());
        assert_eq!(commands.try_recv().unwrap(), restrict);
        assert_eq!(
            replies.try_recv().unwrap(),
            WireMessage::Pong { timestamp_ms: 5 }
        );
        // Check before disconnect or guard teardown can release Ctrl.
        assert_eq!(
            keyboard.lock().unwrap().events,
            [key(0x1d, true), key(0x1d, false)]
        );
    }

    #[tokio::test]
    async fn pre_downgrade_ticket_can_resume_only_as_viewer() {
        for view_only in [false, true] {
            let state = AppState::default();
            turn_on(&state);
            let peer = VerifiedPeer {
                tailnet_name: "net".into(),
                ..crate::transport::test_peer()
            };
            let reservation = state.reserve().unwrap();
            let id = reservation.id.clone();
            let mut session = crate::transport::test_session();
            session.info.session_id.clone_from(&id);
            session.peer = Some(peer.clone());
            session.host_auth_mode = Some(AuthMode::HostApprovalPopup);
            reservation.activate_host(session, 1, None).unwrap();
            let mut host = state.lock().unwrap();
            let token = host.issue_ticket(&id, 1, None, &[]).unwrap();
            host.update_host_view_only(&id, true, || false)
                .unwrap()
                .unwrap();
            let (slot, mut info) = host.wait_for_resume(&id, 1).unwrap();
            assert_eq!(slot.restored_view(), (true, false));
            info.view_only = view_only;
            assert_eq!(
                host.consume_ticket(&slot, &peer, 1, &info, &[], Some(&token))
                    .unwrap(),
                view_only
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn pong_survives_a_full_state_queue() {
        let (responses, mut rx) = mpsc::channel(1);
        responses
            .try_send(WireMessage::StateBarrier { epoch: 9 })
            .unwrap();
        let input = HostSessionGuard::new(CountReleases(Arc::default()));
        let mut io = ControlIo::new(&input, Some(&responses));
        let ping = io.reply(WireMessage::Pong { timestamp_ms: 42 });
        tokio::pin!(ping);
        assert!(timeout(Duration::from_millis(100), &mut ping)
            .await
            .is_err());
        assert_eq!(
            rx.recv().await,
            Some(WireMessage::StateBarrier { epoch: 9 })
        );
        ping.await.unwrap();
        assert_eq!(
            rx.recv().await,
            Some(WireMessage::Pong { timestamp_ms: 42 })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_rejection_waits_for_a_full_queue_instead_of_ending_the_session() {
        let (responses, mut rx) = mpsc::channel(1);
        responses
            .try_send(WireMessage::StateBarrier { epoch: 9 })
            .unwrap();
        let input = HostSessionGuard::new(CountReleases(Arc::default()));
        let mut io = ControlIo::new(&input, Some(&responses));
        let rejected = io.reply(action_rejected(ErrorCode::RateLimited));
        tokio::pin!(rejected);
        assert!(timeout(Duration::from_millis(100), &mut rejected)
            .await
            .is_err());
        assert_eq!(
            rx.recv().await,
            Some(WireMessage::StateBarrier { epoch: 9 })
        );
        rejected.await.unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(WireMessage::Error {
                code: ErrorCode::RateLimited,
                ..
            })
        ));
    }

    /// The viewer only watches, the connection is slow, and the user presses Ctrl+Alt+Del
    /// and a quick action.
    #[tokio::test(start_paused = true)]
    async fn refused_actions_wait_for_a_full_queue_and_the_session_goes_on() {
        let mut info = sample_info();
        info.view_only = true;
        let extensions = [EXT_DESKTOP_STATE.into(), EXT_QUICK_ACTION_CHORD.into()];
        info.capabilities.extend(extensions);
        let (responses, mut answers) = mpsc::channel(32);
        let waiting = |epoch| WireMessage::StateBarrier { epoch };
        for epoch in 0..32 {
            responses.try_send(waiting(epoch)).unwrap();
        }
        let step = |pressed| KeyChordStep {
            scancode: 0x01,
            extended: false,
            pressed,
            virtual_key: None,
        };
        let steps = vec![step(true), step(false)];
        let (mut tx, mut rx) = tokio::io::duplex(8192);
        for message in [
            WireMessage::SessionControl(ControlCommand::SendSas),
            WireMessage::Input(InputEvent::KeyChord { steps }),
            WireMessage::Input(InputEvent::ReleaseAllKeys),
            WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "done".into(),
            }),
        ] {
            write(&mut tx, message).await.unwrap();
        }
        let (refresh, commits) = (AtomicBool::new(false), PendingCommits::default());
        let count = Arc::<AtomicUsize>::default();
        let read = read_session_controls(
            &mut rx,
            &info,
            mpsc::channel(1).0,
            HostSessionGuard::new(CountReleases(count.clone())),
            || true,
            open_gate(),
            None,
            &refresh,
            &commits,
            Some(&responses),
        );
        tokio::pin!(read);
        // A release is stuck behind the two answers. Soft idle must release it
        // even though the next socket read has not begun.
        assert!(timeout(Duration::from_millis(2999), &mut read)
            .await
            .is_err());
        assert_eq!(count.load(Ordering::SeqCst), 0);
        assert!(timeout(Duration::from_millis(2), &mut read).await.is_err());
        assert_eq!(count.load(Ordering::SeqCst), 1);
        let take = async {
            for epoch in 0..32 {
                assert_eq!(answers.recv().await, Some(waiting(epoch)));
            }
            for code in [ErrorCode::DesktopAccessDenied, ErrorCode::Unauthorized] {
                assert_eq!(answers.recv().await, Some(action_rejected(code)));
            }
        };
        let (read, ()) = tokio::join!(read, take);
        read.unwrap();
        assert!(answers.try_recv().is_err());
        // Soft idle, the explicit release and the session guard on disconnect.
        assert_eq!(count.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_clipboard_rejection_releases_input_and_expires_at_hard_idle() {
        let mut info = sample_info();
        info.view_only = true;
        let (mut tx, mut rx) = tokio::io::duplex(1024);
        write(
            &mut tx,
            WireMessage::ClipboardText {
                text: "test".into(),
                sequence: 1,
            },
        )
        .await
        .unwrap();
        write(
            &mut tx,
            WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "done".into(),
            }),
        )
        .await
        .unwrap();
        let (responses, _answers) = mpsc::channel(32);
        for epoch in 0..32 {
            responses
                .try_send(WireMessage::StateBarrier { epoch })
                .unwrap();
        }
        let count = Arc::<AtomicUsize>::default();
        let start = Instant::now();
        let (refresh, commits) = (AtomicBool::new(false), PendingCommits::default());
        let read = read_session_controls(
            &mut rx,
            &info,
            mpsc::channel(1).0,
            HostSessionGuard::new(CountReleases(count.clone())),
            || true,
            open_gate(),
            None,
            &refresh,
            &commits,
            Some(&responses),
        );
        tokio::pin!(read);
        assert!(
            timeout(HOST_SOFT_IDLE + Duration::from_millis(1), &mut read)
                .await
                .is_err()
        );
        assert_eq!(count.load(Ordering::SeqCst), 1);
        let err = timeout(HOST_IDLE, read).await.unwrap().unwrap_err();
        assert_eq!(err, "Heartbeat lost");
        assert_eq!(start.elapsed(), HOST_IDLE);
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_blocked_quick_action_is_answered() {
        let mut info = sample_info();
        let chord = WireMessage::Input(InputEvent::KeyChord { steps: vec![] });
        assert!(
            turned_away(&info, &chord, false, true, &[0]).is_none(),
            "not negotiated"
        );
        info.capabilities.push(EXT_QUICK_ACTION_CHORD.into());
        assert!(matches!(
            turned_away(&info, &chord, false, true, &[0]),
            Some(WireMessage::Error {
                code: ErrorCode::Unauthorized,
                ..
            })
        ));
        assert!(turned_away(&info, &chord, false, false, &[0]).is_none());
        // Ordinary input is dropped without a word, or every move would be answered.
        let motion = WireMessage::Input(InputEvent::MouseMove {
            monitor_id: 0,
            norm_x: 0.5,
            norm_y: 0.5,
        });
        assert!(turned_away(&info, &motion, true, true, &[0]).is_none());
    }

    #[test]
    fn ctrl_alt_del_and_paused_file_requests_are_always_answered() {
        let mut info = sample_info();
        let sas = WireMessage::SessionControl(ControlCommand::SendSas);
        let offer = WireMessage::FileOffer {
            transfer_id: "a".repeat(32),
            file_name: "test".into(),
            size_bytes: 1,
            sha256_hex: "a".repeat(64),
            token: "b".repeat(64),
            copy_path_to_clipboard: false,
        };
        let pick = WireMessage::HostFilePick {
            transfer_id: "a".repeat(32),
            token: "b".repeat(64),
        };
        for message in [&sas, &offer, &pick] {
            assert!(turned_away(&info, message, true, true, &[0]).is_none());
        }
        info.capabilities.extend([
            EXT_DESKTOP_STATE.into(),
            EXT_FILE_TRANSFER.into(),
            EXT_HOST_FILE_PICKER.into(),
        ]);
        // Paused, held for a new layout, and with nothing in the way.
        for (paused, blocked) in [(true, true), (false, true), (false, false)] {
            assert!(matches!(
                turned_away(&info, &sas, paused, blocked, &[0]),
                Some(WireMessage::Error {
                    code: ErrorCode::DesktopAccessDenied,
                    ..
                })
            ));
            for message in [&offer, &pick] {
                let reply = turned_away(&info, message, paused, blocked, &[0]);
                assert_eq!(reply.is_some(), paused);
                assert!(reply.is_none_or(|reply| matches!(
                    reply,
                    WireMessage::FileAccept { transfer_id, accepted: false, reason: Some(reason), .. }
                        if transfer_id == "a".repeat(32) && reason == transfer_reason::DESKTOP
                )));
            }
        }
    }

    #[test]
    fn a_paused_request_to_remember_the_device_is_refused_at_once() {
        let mut info = sample_info();
        let request = WireMessage::RememberDevice { digest: [7; 32] };
        assert!(turned_away(&info, &request, true, true, &[0]).is_none());
        info.capabilities.push(EXT_REMEMBER_DEVICE.into());
        assert_eq!(
            turned_away(&info, &request, true, true, &[0]),
            Some(WireMessage::RememberDeviceResult {
                expires_at_unix: None
            })
        );
        // Otherwise the offer decides.
        assert!(turned_away(&info, &request, false, true, &[0]).is_none());
    }

    /// The same through the loop that reads the messages. It drops much of what comes while
    /// this PC is held or paused, and these may not be among that.
    #[tokio::test]
    async fn requests_that_meet_a_held_or_paused_session_are_answered() {
        let mut info = sample_info();
        let pull = WireMessage::SessionControl(ControlCommand::RequestClipboard);
        assert!(turned_away(&info, &pull, true, true, &[0]).is_none());
        info.capabilities.extend([
            EXT_DESKTOP_STATE.into(),
            EXT_FILE_TRANSFER.into(),
            EXT_HOST_FILE_PICKER.into(),
            EXT_REMEMBER_DEVICE.into(),
            EXT_CLIPBOARD_SYNC.into(),
        ]);
        assert!(turned_away(&info, &pull, false, true, &[0]).is_none());
        let id = "a".repeat(32);
        let sas = || WireMessage::SessionControl(ControlCommand::SendSas);
        let no_sas = || action_rejected(ErrorCode::DesktopAccessDenied);
        let offer = WireMessage::FileOffer {
            transfer_id: id.clone(),
            file_name: "test".into(),
            size_bytes: 1,
            sha256_hex: "a".repeat(64),
            token: "b".repeat(64),
            copy_path_to_clipboard: false,
        };
        let pick = WireMessage::HostFilePick {
            transfer_id: id.clone(),
            token: "b".repeat(64),
        };
        let remember = WireMessage::RememberDevice { digest: [7; 32] };
        let not_remembered = WireMessage::RememberDeviceResult {
            expires_at_unix: None,
        };
        let refused = || file_refused(&id);
        for (desktop, paused, requests, expected) in [
            // The lock screen, or a new layout that the viewer has not confirmed.
            (false, false, vec![sas()], vec![no_sas()]),
            (
                true,
                true,
                vec![sas(), offer, pick, remember, pull],
                vec![
                    no_sas(),
                    refused(),
                    refused(),
                    not_remembered,
                    clipboard_answer::message(clipboard_answer::REFUSED),
                ],
            ),
        ] {
            let gate = open_gate();
            gate.set(paused);
            let (mut tx, mut rx) = tokio::io::duplex(8192);
            for request in requests {
                write(&mut tx, request).await.unwrap();
            }
            let done = ControlCommand::Disconnect {
                reason: "done".into(),
            };
            write(&mut tx, WireMessage::SessionControl(done))
                .await
                .unwrap();
            let (responses, mut answers) = mpsc::channel(8);
            read_session_controls(
                &mut rx,
                &info,
                mpsc::channel(1).0,
                HostSessionGuard::new(CountReleases(Arc::default())),
                || desktop,
                gate,
                None,
                &AtomicBool::new(false),
                &PendingCommits::default(),
                Some(&responses),
            )
            .await
            .unwrap();
            let mut told = Vec::new();
            while let Ok(answer) = answers.try_recv() {
                told.push(answer);
            }
            assert_eq!(told, expected, "paused: {paused}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn paused_and_held_requests_keep_their_replies_behind_a_barrier() {
        for (paused, negotiated) in [(true, false), (true, true), (false, true)] {
            let mut info = sample_info();
            info.capabilities.push(EXT_DESKTOP_STATE.into());
            if negotiated {
                info.capabilities.extend(
                    [
                        EXT_MULTI_MONITOR_STREAM,
                        EXT_MOVE_WINDOW,
                        EXT_VIRTUAL_DISPLAY,
                        EXT_FILE_TRANSFER,
                        EXT_HOST_FILE_PICKER,
                        EXT_REMOTE_FILE_REVEAL,
                        EXT_REMOTE_FILE_HANDOFF,
                        EXT_CLIPBOARD_SYNC,
                    ]
                    .map(String::from),
                );
            }
            let pick = "a".repeat(32);
            let mut cases = vec![
                (
                    WireMessage::FileOffer {
                        transfer_id: "upload".into(),
                        file_name: "test".into(),
                        size_bytes: 1,
                        sha256_hex: "a".repeat(64),
                        token: "b".repeat(64),
                        copy_path_to_clipboard: false,
                    },
                    file_refused("upload"),
                ),
                (
                    WireMessage::HostFilePick {
                        transfer_id: pick.clone(),
                        token: "b".repeat(64),
                    },
                    file_refused(pick),
                ),
                (
                    WireMessage::RevealReceivedFile {
                        transfer_id: "show".into(),
                    },
                    WireMessage::RevealReceivedFileResult {
                        transfer_id: "show".into(),
                        ok: false,
                        reason: Some(transfer_reason::DESKTOP.into()),
                    },
                ),
                (
                    WireMessage::HandOffReceivedFile {
                        transfer_id: "copy".into(),
                        action: FileHandOff::CopyPath,
                    },
                    WireMessage::HandOffReceivedFileResult {
                        transfer_id: "copy".into(),
                        ok: false,
                        reason: Some(transfer_reason::DESKTOP.into()),
                    },
                ),
                (
                    WireMessage::FilePullRequest {
                        transfer_id: "old".into(),
                        batch_id: "batch".into(),
                        item_id: 1,
                    },
                    WireMessage::FileCancel {
                        transfer_id: "old".into(),
                        reason: "File unavailable".into(),
                    },
                ),
                (
                    WireMessage::WindowMove {
                        request: WindowMoveRequest {
                            request_id: 71,
                            epoch: 0,
                            operation: WindowMoveOperation::Inspect { source_id: 0 },
                        },
                    },
                    WireMessage::WindowMoveResult {
                        result: WindowMoveResult::new(71, WindowMoveCode::Forbidden),
                    },
                ),
            ];
            if paused {
                cases.extend([
                    (
                        WireMessage::AddVirtualMonitor {
                            request_id: "add".into(),
                            expected_epoch: 0,
                            width: 1920,
                            height: 1080,
                            refresh_hz: 60,
                        },
                        display_refused("add".into(), "displayUnavailable"),
                    ),
                    (
                        WireMessage::RemoveVirtualMonitor {
                            request_id: "remove".into(),
                            expected_epoch: 0,
                            monitor_id: 1,
                        },
                        display_refused("remove".into(), "displayUnavailable"),
                    ),
                    (
                        WireMessage::SessionControl(ControlCommand::RequestClipboard),
                        clipboard_answer::message(clipboard_answer::REFUSED),
                    ),
                ]);
            }

            for (request, expected) in cases {
                // Default desktop during a pause, held otherwise.
                behind_barrier(
                    &info,
                    paused,
                    paused,
                    request,
                    negotiated.then_some(expected),
                )
                .await;
            }
        }
    }

    async fn behind_barrier(
        info: &SessionInfoDto,
        paused: bool,
        desktop: bool,
        request: WireMessage,
        expected: Option<WireMessage>,
    ) {
        let gate = open_gate();
        gate.set(paused);
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        write(&mut tx, request).await.unwrap();
        write(
            &mut tx,
            WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "done".into(),
            }),
        )
        .await
        .unwrap();
        let (responses, mut answers) = mpsc::channel(1);
        let barrier = || WireMessage::StateBarrier { epoch: 9 };
        responses.try_send(barrier()).unwrap();
        let (refresh, commits) = (AtomicBool::new(false), PendingCommits::default());
        // No app context: a denial must not reach any desktop operation.
        let read = read_session_controls(
            &mut rx,
            info,
            mpsc::channel(1).0,
            HostSessionGuard::new(CountReleases(Arc::default())),
            || desktop,
            gate,
            None,
            &refresh,
            &commits,
            Some(&responses),
        );
        tokio::pin!(read);
        let tick = Duration::from_millis(10);
        if let Some(expected) = expected {
            assert!(timeout(tick, &mut read).await.is_err(), "{expected:?}");
            assert_eq!(answers.try_recv().unwrap(), barrier());
            timeout(tick, read).await.unwrap().unwrap();
            assert_eq!(answers.try_recv().unwrap(), expected);
        } else {
            timeout(tick, read).await.unwrap().unwrap();
            assert_eq!(answers.try_recv().unwrap(), barrier());
        }
        assert!(answers.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn legacy_file_pull_requires_a_file_extension_on_every_desktop() {
        for extension in [None, Some(EXT_FILE_TRANSFER), Some(EXT_FILE_PULL)] {
            let mut info = sample_info();
            info.capabilities.push(EXT_DESKTOP_STATE.into());
            if let Some(ext) = extension {
                info.capabilities.push(ext.into());
            }
            for (paused, desktop) in [(false, true), (false, false), (true, true)] {
                let request = WireMessage::FilePullRequest {
                    transfer_id: "old".into(),
                    batch_id: "batch".into(),
                    item_id: 1,
                };
                let reply = extension.map(|_| WireMessage::FileCancel {
                    transfer_id: "old".into(),
                    reason: "File unavailable".into(),
                });
                behind_barrier(&info, paused, desktop, request, reply).await;
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stale_and_busy_window_moves_wait_for_room_without_losing_their_reply() {
        let input = HostSessionGuard::new(CountReleases(Arc::default()));
        let (responses, mut answers) = mpsc::channel(1);
        let mut io = ControlIo::new(&input, Some(&responses));
        let (mut moves, _worker) = WindowMoves::queue();
        let request = |request_id, epoch| WindowMoveRequest {
            request_id,
            epoch,
            operation: WindowMoveOperation::Inspect { source_id: 0 },
        };
        let allowed = || MoveScope {
            epoch: 1,
            foreground: false,
            allowed: true,
            monitors: Vec::new(),
            active_ids: Vec::new(),
        };
        // Leave the worker parked with all four jobs waiting.
        for id in 1..=4 {
            io.submit_move(&mut moves, request(id, 1), allowed(), || true)
                .await
                .unwrap();
        }
        for (id, epoch, code) in [
            (5, 0, WindowMoveCode::Changed),
            (6, 1, WindowMoveCode::Busy),
        ] {
            responses
                .try_send(WireMessage::Pong { timestamp_ms: id })
                .unwrap();
            let refusal = io.submit_move(&mut moves, request(id, epoch), allowed(), || true);
            tokio::pin!(refusal);
            assert!(timeout(Duration::from_millis(10), &mut refusal)
                .await
                .is_err());
            assert_eq!(
                answers.try_recv(),
                Ok(WireMessage::Pong { timestamp_ms: id })
            );
            refusal.await.unwrap();
            assert_eq!(
                answers.try_recv(),
                Ok(WireMessage::WindowMoveResult {
                    result: WindowMoveResult::new(id, code),
                })
            );
            assert!(answers.try_recv().is_err());
        }
        drop(answers);
        let closed = io.submit_move(&mut moves, request(7, 0), allowed(), || true);
        assert_eq!(closed.await, Err("Session ended".into()));
    }

    #[test]
    fn a_monitor_change_that_meets_a_pause_is_refused_at_once() {
        let mut info = sample_info();
        info.capabilities.clear();
        let request = WireMessage::SessionControl(ControlCommand::SetActiveMonitors {
            monitor_ids: vec![1],
        });
        assert!(turned_away(&info, &request, true, true, &[0]).is_none());
        info.capabilities.push(EXT_MULTI_MONITOR_STREAM.into());
        assert_eq!(
            turned_away(&info, &request, true, true, &[0]),
            Some(WireMessage::ActiveMonitors {
                monitor_ids: vec![0],
                cause: MonitorChangeCause::Rejected,
                code: Some(ErrorCode::Unauthorized),
            })
        );
        let without_screens = turned_away(&info, &request, true, true, &[]).unwrap();
        assert!(tailnet_desk_protocol::encode_wire_message(&without_screens).is_ok());
        // Otherwise the capture answers.
        assert!(turned_away(&info, &request, false, true, &[0]).is_none());
    }

    struct CountReleases(Arc<AtomicUsize>);
    impl InputInjector for CountReleases {
        fn inject(
            &mut self,
            _: &InputEvent,
            _: &[MonitorInfo],
            _: &VirtualDesktopBounds,
        ) -> Result<(), InputError> {
            Ok(())
        }
        fn release_all_stuck_keys(&mut self) -> Result<usize, InputError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(0)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn soft_release_keeps_partial_headers_and_payloads_then_echoes_ping() {
        let timestamp_ms = 1_234_567_891;
        let wire = encode_wire_message(&WireMessage::Ping { timestamp_ms }).unwrap();
        for cut in [4, FRAME_HEADER_LEN + 1] {
            let (mut tx, mut rx) = tokio::io::duplex(1024);
            let count = Arc::new(AtomicUsize::new(0));
            let input = HostSessionGuard::new(CountReleases(count.clone()));
            tx.write_all(&wire[..cut]).await.unwrap();
            let (responses, mut reply) = mpsc::channel(1);
            let mut io = ControlIo::new(&input, Some(&responses));
            let frame = {
                let read = io.read(&mut rx);
                tokio::pin!(read);
                assert!(timeout(Duration::from_millis(2999), &mut read)
                    .await
                    .is_err());
                assert_eq!(count.load(Ordering::SeqCst), 0);
                assert!(timeout(Duration::from_millis(2), &mut read).await.is_err());
                assert_eq!(count.load(Ordering::SeqCst), 1);
                tx.write_all(&wire[cut..]).await.unwrap();
                read.await.unwrap().unwrap()
            };
            let WireMessage::Ping {
                timestamp_ms: received,
            } = decode_wire_message(&frame).unwrap().0
            else {
                panic!("Missing ping")
            };
            io.reply(WireMessage::Pong {
                timestamp_ms: received,
            })
            .await
            .unwrap();
            assert_eq!(
                reply.try_recv().unwrap(),
                WireMessage::Pong { timestamp_ms }
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn hard_idle_is_transient_after_one_soft_release() {
        let (_tx, mut rx) = tokio::io::duplex(32);
        let count = Arc::new(AtomicUsize::new(0));
        let input = HostSessionGuard::new(CountReleases(count.clone()));
        let start = Instant::now();
        let err = ControlIo::new(&input, None)
            .read(&mut rx)
            .await
            .unwrap_err();
        assert_eq!(start.elapsed(), Duration::from_secs(30));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(err, "Heartbeat lost");
        assert!(transient(&err));
        assert!(!transient("Peer identity changed"));
    }

    pub(super) fn sample_info() -> SessionInfoDto {
        use tailnet_desk_capture::{FrameSource, MockFrameSource};
        SessionInfoDto {
            is_host: false,
            privacy_paused: false,
            pause: None,
            host_curtain_active: false,
            can_host_curtain: false,
            host_curtain_reason: None,
            session_id: "host".into(),
            peer_id: "viewer".into(),
            peer_name: "viewer".into(),
            peer_ip: "100.65.2.3".into(),
            state: "connected".into(),
            view_only: false,
            quality: QualityProfile::Auto,
            target_fps: 60,
            active_monitor_id: 0,
            monitors: MockFrameSource::new(8, 8).list_monitors().unwrap(),
            active_desktop: DesktopKind::Default,
            capabilities: vec![EXT_CLIPBOARD_IMAGE.into()],
            open_monitor_ids: vec![0],
            window_monitors: Vec::new(),
            reconnect_attempt: 0,
            reconnect_max: RECONNECT_MAX,
            reconnect_reason: None,
            display_state: "ready".into(),
            uipi_blocked: false,
            can_add_virtual_display: false,
            can_remove_virtual_display: false,
            managed_virtual_ids: vec![],
            video_codec_preference: Default::default(),
            hevc_locked: false,
            ghost_pointer_enabled: false,
            vdd_unavailable_reason: None,
        }
    }

    struct DeferredRelease;
    impl InputInjector for DeferredRelease {
        fn inject(
            &mut self,
            _: &InputEvent,
            _: &[MonitorInfo],
            _: &VirtualDesktopBounds,
        ) -> Result<(), InputError> {
            panic!("no input may be injected during a deferred release")
        }
        fn release_all_stuck_keys(&mut self) -> Result<usize, InputError> {
            Err(InputError::Win32("scope unavailable".into()))
        }
    }

    #[tokio::test]
    async fn one_failed_input_is_dropped_and_only_lasting_failure_reconnects() {
        /// Fails this many times, then works. Counts the inputs and the releases.
        struct Failing(u32, Arc<AtomicUsize>, Arc<AtomicUsize>);
        impl InputInjector for Failing {
            fn inject(
                &mut self,
                _: &InputEvent,
                _: &[MonitorInfo],
                _: &VirtualDesktopBounds,
            ) -> Result<(), InputError> {
                if self.0 > 0 {
                    self.0 -= 1;
                    return Err(InputError::Win32("SendInput inserted 0/1 events".into()));
                }
                self.1.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn release_all_stuck_keys(&mut self) -> Result<usize, InputError> {
                self.2.fetch_add(1, Ordering::SeqCst);
                Ok(0)
            }
        }
        // (viewer knows desktop states, failures, inputs that arrive, outcome)
        let limit = MAX_FAILED_INPUTS;
        for (aware, failures, arrived, outcome) in [
            (true, 1, 2, Ok(())),
            (true, limit - 1, 1, Ok(())),
            (true, limit, 0, Err("Connection closed")),
            (
                false,
                1,
                0,
                Err("win32 input error: SendInput inserted 0/1 events"),
            ),
        ] {
            let mut info = sample_info();
            info.capabilities.retain(|c| c != EXT_DESKTOP_STATE);
            if aware {
                info.capabilities.push(EXT_DESKTOP_STATE.into());
            }
            let (mut tx, mut rx) = tokio::io::duplex(64 * 1024);
            for _ in 0..failures + arrived {
                let event = InputEvent::MouseButton {
                    button: tailnet_desk_protocol::MouseButtonKind::Left,
                    pressed: false,
                    suppress_edge_snap: false,
                };
                write(&mut tx, WireMessage::Input(event)).await.unwrap();
            }
            let done = ControlCommand::Disconnect {
                reason: "done".into(),
            };
            write(&mut tx, WireMessage::SessionControl(done))
                .await
                .unwrap();
            let (ctl, _commands) = mpsc::channel(1);
            let (sent, released) = <(Arc<AtomicUsize>, Arc<AtomicUsize>)>::default();
            let guard = HostSessionGuard::new(Failing(failures, sent.clone(), released.clone()));
            let result = read_controls(&mut rx, &info, ctl, guard, || true).await;
            if failures == limit && tailnet_desk_input::is_foreground_elevated() {
                // An elevated window on the PC that runs this test explains the failures.
                continue;
            }
            assert_eq!(result, outcome.map_err(str::to_owned), "{failures}");
            if let Err(error) = &result {
                assert_eq!(transient(error), aware);
            }
            assert_eq!(sent.load(Ordering::SeqCst), arrived as usize);
            if aware {
                assert!(released.load(Ordering::SeqCst) >= failures as usize);
            }
        }
    }

    #[tokio::test]
    async fn nothing_is_clicked_where_the_pointer_only_was_before_a_failed_move() {
        /// Fails each move to the left edge.
        struct Edge(Arc<Mutex<Vec<InputEvent>>>);
        impl InputInjector for Edge {
            fn inject(
                &mut self,
                event: &InputEvent,
                _: &[MonitorInfo],
                _: &VirtualDesktopBounds,
            ) -> Result<(), InputError> {
                if matches!(event, InputEvent::MouseMove { norm_x, .. } if *norm_x == 0.0) {
                    return Err(InputError::Win32("SendInput inserted 0/1 events".into()));
                }
                self.0.lock().unwrap().push(event.clone());
                Ok(())
            }
            fn release_all_stuck_keys(&mut self) -> Result<usize, InputError> {
                Ok(0)
            }
        }
        let mut info = sample_info();
        info.capabilities.push(EXT_DESKTOP_STATE.into());
        let to = |norm_x| InputEvent::MouseMove {
            monitor_id: info.monitors[0].id,
            norm_x,
            norm_y: 0.5,
        };
        let button = |button, pressed| InputEvent::MouseButton {
            button,
            pressed,
            suppress_edge_snap: false,
        };
        let wheel = || InputEvent::MouseWheel {
            delta_x: 0,
            delta_y: 120,
        };
        let key = |pressed| InputEvent::Key {
            scancode: 30,
            extended: false,
            pressed,
            virtual_key: None,
        };
        let (left, right) = (MouseButtonKind::Left, MouseButtonKind::Right);
        let all = [
            (to(0.5), true),
            (button(left, true), true),
            (to(0.0), false),
            (wheel(), false),
            (button(right, true), false),
            (button(right, false), false),
            // What is down is let go, and the keyboard has nothing to do with it.
            (button(left, false), true),
            (key(true), true),
            (key(false), true),
            (button(left, true), false),
            (to(0.7), true),
            (button(left, false), false),
            (wheel(), true),
            (button(right, true), true),
            (button(right, false), true),
        ];
        let (mut tx, mut rx) = tokio::io::duplex(64 * 1024);
        for (event, _) in &all {
            write(&mut tx, WireMessage::Input(event.clone()))
                .await
                .unwrap();
        }
        let done = ControlCommand::Disconnect {
            reason: "done".into(),
        };
        write(&mut tx, WireMessage::SessionControl(done))
            .await
            .unwrap();
        let (ctl, _commands) = mpsc::channel(1);
        let seen = Arc::new(Mutex::new(vec![]));
        let guard = HostSessionGuard::new(Edge(seen.clone()));
        read_controls(&mut rx, &info, ctl, guard, || true)
            .await
            .unwrap();
        let expected: Vec<_> = all.into_iter().filter(|e| e.1).map(|e| e.0).collect();
        assert_eq!(*seen.lock().unwrap(), expected);
    }

    #[tokio::test]
    async fn a_click_after_everything_was_released_is_dropped_as_a_whole() {
        /// Fails each move to the left edge.
        struct Edge(Arc<Mutex<Vec<InputEvent>>>);
        impl InputInjector for Edge {
            fn inject(
                &mut self,
                event: &InputEvent,
                _: &[MonitorInfo],
                _: &VirtualDesktopBounds,
            ) -> Result<(), InputError> {
                if matches!(event, InputEvent::MouseMove { norm_x, .. } if *norm_x == 0.0) {
                    return Err(InputError::Win32("SendInput inserted 0/1 events".into()));
                }
                self.0.lock().unwrap().push(event.clone());
                Ok(())
            }
            fn release_all_stuck_keys(&mut self) -> Result<usize, InputError> {
                Ok(0)
            }
        }
        let mut info = sample_info();
        info.capabilities.push(EXT_DESKTOP_STATE.into());
        let to = |norm_x| InputEvent::MouseMove {
            monitor_id: info.monitors[0].id,
            norm_x,
            norm_y: 0.5,
        };
        let right = |pressed| InputEvent::MouseButton {
            button: MouseButtonKind::Right,
            pressed,
            suppress_edge_snap: false,
        };
        // The viewer lost the focus, or this PC let everything go, as for a pause.
        for by_viewer in [true, false] {
            let (mut tx, mut rx) = tokio::io::duplex(64 * 1024);
            let (ctl, _commands) = mpsc::channel(1);
            let seen = Arc::new(Mutex::new(vec![]));
            let guard = HostSessionGuard::new(Edge(seen.clone()));
            let here = guard.clone();
            let viewer = async {
                let first = [to(0.5), right(true)];
                for event in first.clone() {
                    write(&mut tx, WireMessage::Input(event)).await.unwrap();
                }
                while seen.lock().unwrap().len() < first.len() {
                    tokio::task::yield_now().await;
                }
                if by_viewer {
                    let all = WireMessage::Input(InputEvent::ReleaseAllKeys);
                    write(&mut tx, all).await.unwrap();
                } else {
                    here.with_input(|i| i.release_all_stuck_keys()).unwrap();
                }
                for event in [to(0.0), right(true), right(false)] {
                    write(&mut tx, WireMessage::Input(event)).await.unwrap();
                }
                let done = ControlCommand::Disconnect {
                    reason: "done".into(),
                };
                let done = WireMessage::SessionControl(done);
                write(&mut tx, done).await.unwrap();
                first
            };
            let (first, read) =
                tokio::join!(viewer, read_controls(&mut rx, &info, ctl, guard, || true));
            read.unwrap();
            assert_eq!(*seen.lock().unwrap(), first, "by the viewer: {by_viewer}");
        }
    }

    #[test]
    fn a_press_that_failed_is_no_key_that_is_down() {
        struct Fails(bool);
        impl InputInjector for Fails {
            fn inject(
                &mut self,
                _: &InputEvent,
                _: &[MonitorInfo],
                _: &VirtualDesktopBounds,
            ) -> Result<(), InputError> {
                self.0 = !self.0;
                if self.0 {
                    return Err(InputError::InvalidBounds);
                }
                Ok(())
            }
            fn release_all_stuck_keys(&mut self) -> Result<usize, InputError> {
                Ok(0)
            }
        }
        let press = |scancode| InputEvent::Key {
            scancode,
            extended: false,
            pressed: true,
            virtual_key: None,
        };
        let monitors = sample_info().monitors;
        let bounds = VirtualDesktopBounds::from_monitors(&monitors).unwrap();
        let guard = HostSessionGuard::new(Fails(false));
        let ctrl = || guard.with_input(|i| i.inject(&press(0x1d), &monitors, &bounds));
        assert!(ctrl().is_err());
        assert!(!guard.3.pastes(&press(0x2f)));
        assert!(ctrl().is_ok());
        assert!(guard.3.pastes(&press(0x2f)));
    }

    #[tokio::test(start_paused = true)]
    async fn memory_pressure_releases_input_during_a_partial_read_and_requires_a_new_move() {
        let info = sample_info();
        let motion = InputEvent::MouseMove {
            monitor_id: 0,
            norm_x: 0.5,
            norm_y: 0.5,
        };
        let click = |pressed| InputEvent::MouseButton {
            button: MouseButtonKind::Left,
            pressed,
            suppress_edge_snap: false,
        };
        let wire = encode_wire_message(&WireMessage::Ping { timestamp_ms: 42 }).unwrap();
        for (cut, recovered) in [(4, false), (FRAME_HEADER_LEN + 1, true)] {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let guard = HostSessionGuard::new(RecordInput(seen.clone()));
            let releases = guard.1.clone();
            let screens = guard.2.clone();
            let (mut tx, mut rx) = tokio::io::duplex(4096);
            let (ctl, _commands) = mpsc::channel(1);
            let (replies, mut answers) = mpsc::channel(1);
            let refresh = AtomicBool::new(false);
            let commits = PendingCommits::default();
            let read = read_session_controls(
                &mut rx,
                &info,
                ctl,
                guard,
                || true,
                open_gate(),
                None,
                &refresh,
                &commits,
                Some(&replies),
            );
            tokio::pin!(read);
            // Poll the reader to its next wait without advancing the idle timer.
            let mut drain = async || {
                tokio::select! {
                    biased;
                    result = &mut read => panic!("reader ended early: {result:?}"),
                    () = std::future::ready(()) => {}
                }
            };
            for event in [motion.clone(), click(true)] {
                write(&mut tx, WireMessage::Input(event)).await.unwrap();
            }
            tx.write_all(&wire[..cut]).await.unwrap();
            drain().await;
            assert_eq!(*seen.lock().unwrap(), [motion.clone(), click(true)]);
            assert_eq!(releases.load(Ordering::Acquire), 0);

            screens.add(&[0]);
            if recovered {
                // The last chunk arrived before the reader ran again.
                screens.shown(0, &AtomicBool::new(false));
            }
            drain().await;
            assert_eq!(releases.load(Ordering::Acquire), 1);
            screens.shown(0, &AtomicBool::new(false));
            seen.lock().unwrap().clear();
            tx.write_all(&wire[cut..]).await.unwrap();
            for event in [click(true), click(false), motion.clone(), click(true)] {
                write(&mut tx, WireMessage::Input(event)).await.unwrap();
            }
            drain().await;
            assert_eq!(
                answers.try_recv().unwrap(),
                WireMessage::Pong { timestamp_ms: 42 }
            );
            assert_eq!(*seen.lock().unwrap(), [motion.clone(), click(true)]);
            assert_eq!(releases.load(Ordering::Acquire), 1);
        }
    }

    /// Two screens are shown and one of them can no longer be captured. Its picture stands
    /// still, so nothing may be typed or clicked there until it moves again.
    #[tokio::test]
    async fn no_input_reaches_a_screen_that_is_not_captured() {
        struct Record(Arc<Mutex<Vec<InputEvent>>>, Arc<AtomicBool>);
        impl InputInjector for Record {
            fn inject(
                &mut self,
                event: &InputEvent,
                _: &[MonitorInfo],
                _: &VirtualDesktopBounds,
            ) -> Result<(), InputError> {
                let moves = matches!(event, InputEvent::MouseMove { .. });
                if moves && self.1.load(Ordering::Acquire) {
                    return Err(InputError::Win32("SendInput inserted 0/1 events".into()));
                }
                self.0.lock().unwrap().push(event.clone());
                Ok(())
            }
            fn release_all_stuck_keys(&mut self) -> Result<usize, InputError> {
                self.0.lock().unwrap().push(InputEvent::ReleaseAllKeys);
                Ok(1)
            }
        }
        let mut info = sample_info();
        info.capabilities
            .extend([EXT_DESKTOP_STATE, EXT_QUICK_ACTION_CHORD].map(String::from));
        info.monitors.push(MonitorInfo {
            id: 1,
            origin_x: 8,
            is_primary: false,
            ..info.monitors[0].clone()
        });
        info.open_monitor_ids = vec![0, 1];
        let to = |monitor_id| InputEvent::MouseMove {
            monitor_id,
            norm_x: 0.5,
            norm_y: 0.5,
        };
        let click = |pressed| InputEvent::MouseButton {
            button: MouseButtonKind::Left,
            pressed,
            suppress_edge_snap: false,
        };
        let wheel = || InputEvent::MouseWheel {
            delta_x: 0,
            delta_y: 120,
        };
        let key = |pressed| InputEvent::Key {
            scancode: 30,
            extended: false,
            pressed,
            virtual_key: None,
        };
        // A shortcut of the toolbar.
        let step = |scancode, pressed| KeyChordStep {
            scancode,
            extended: scancode == 0x5b,
            pressed,
            virtual_key: None,
        };
        let chord = || InputEvent::KeyChord {
            steps: vec![
                step(0x5b, true),
                step(0x20, true),
                step(0x20, false),
                step(0x5b, false),
            ],
        };
        let (responses, mut answers) = mpsc::channel(4);
        let seen = Arc::new(Mutex::new(vec![]));
        let refuses = Arc::new(AtomicBool::new(false));
        let guard = HostSessionGuard::new(Record(seen.clone(), refuses.clone()));
        let screens = guard.2.clone();
        let (mut tx, mut rx) = tokio::io::duplex(64 * 1024);
        let (ctl, mut commands) = mpsc::channel(1);
        let (refresh, commits) = (AtomicBool::new(false), PendingCommits::default());
        let viewer = async {
            // Sends the events and returns what was injected for them.
            let mut send = async |events: Vec<InputEvent>| {
                for event in events {
                    write(&mut tx, WireMessage::Input(event)).await.unwrap();
                }
                // It comes out behind them.
                let last = WireMessage::SessionControl(ControlCommand::RequestKeyframe);
                write(&mut tx, last).await.unwrap();
                commands.recv().await.unwrap();
                std::mem::take(&mut *seen.lock().unwrap())
            };
            let all = |id| {
                vec![
                    to(id),
                    click(true),
                    click(false),
                    wheel(),
                    key(true),
                    key(false),
                ]
            };
            assert_eq!(send(all(1)).await, all(1));
            assert_eq!(send(vec![click(true)]).await, [click(true)]);
            screens.add(&[1]);
            // What is held there is let go, and a click without a move goes nowhere.
            let still = vec![click(false), click(true), click(false), wheel(), key(true)];
            let let_go = [InputEvent::ReleaseAllKeys, click(false)];
            assert_eq!(send(still).await, let_go);
            assert_eq!(send(all(1)).await, [key(false)]);
            assert_eq!(send(vec![chord()]).await, []);
            assert!(matches!(
                answers.try_recv(),
                Ok(WireMessage::Error {
                    code: ErrorCode::Unauthorized,
                    ..
                })
            ));
            // The other screen can be used all the time.
            assert_eq!(send(all(0)).await, all(0));
            let into_the_dark = vec![to(1), click(true), click(false)];
            assert_eq!(send(into_the_dark).await, [InputEvent::ReleaseAllKeys]);
            // A move to a screen that is not shown does not get the pointer out of there.
            assert_eq!(send(vec![to(2), key(true)]).await, []);
            screens.shown(1, &AtomicBool::new(false));
            assert_eq!(send(all(1)).await, all(1));
            // The screen goes dark while a key is held, and then the viewer moves away. Windows
            // refuses the first move, so the pointer is still where nobody sees it.
            assert_eq!(send(vec![key(true)]).await, [key(true)]);
            screens.add(&[1]);
            refuses.store(true, Ordering::Release);
            let refused = vec![to(0), key(true), click(true), wheel(), chord()];
            assert_eq!(send(refused).await, [InputEvent::ReleaseAllKeys]);
            assert!(answers.try_recv().is_ok());
            refuses.store(false, Ordering::Release);
            assert_eq!(send(all(0)).await[..], all(0));
            screens.shown(1, &AtomicBool::new(false));
            // The same with a move that arrives. The key is let go before it.
            assert_eq!(send(vec![to(1), key(true)]).await, [to(1), key(true)]);
            screens.add(&[1]);
            let let_go = [InputEvent::ReleaseAllKeys, to(0), key(true)];
            assert_eq!(send(vec![to(0), key(true)]).await, let_go);
            screens.shown(1, &AtomicBool::new(false));
            assert_eq!(send(all(1)).await, all(1));
            assert_eq!(send(vec![chord()]).await, [chord()]);
            assert!(answers.try_recv().is_err());
            // It goes dark while a press waits for the clipboard.
            for (event, answered) in [(chord(), true), (key(true), false)] {
                let commit = commits.begin();
                let dark = async {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    screens.add(&[1]);
                    drop(commit);
                };
                let (injected, ()) = tokio::join!(send(vec![event]), dark);
                assert_eq!(injected, [InputEvent::ReleaseAllKeys]);
                assert_eq!(answers.try_recv().is_ok(), answered);
                screens.shown(1, &AtomicBool::new(false));
                assert_eq!(send(vec![]).await, []);
            }
            // From here on the content for a paste is missing, so a press that pastes is dropped.
            let mut missing = commits.begin();
            let press = |(scancode, extended)| InputEvent::Key {
                scancode,
                extended,
                pressed: true,
                virtual_key: None,
            };
            let (ctrl, alt, alt_gr) = ((0x1d, false), (0x38, false), (0x38, true));
            let v = || press((0x2f, false));
            let all_up = || vec![InputEvent::ReleaseAllKeys];
            // Everything is let go while the picture stands still. What the viewer held before or
            // pressed then, it still holds afterwards.
            for (held, pressed, then, expected) in [
                // Alt is not down here, so it is a paste.
                (vec![alt], vec![], vec![ctrl], vec![press(ctrl)]),
                (vec![], vec![alt], vec![ctrl], vec![press(ctrl)]),
                // Somebody at this PC may press Ctrl now.
                (vec![ctrl], vec![], vec![], vec![]),
                (vec![], vec![ctrl], vec![], vec![]),
                // It is a paste only because of that.
                (vec![], vec![], vec![], vec![v()]),
            ] {
                let presses = |keys: Vec<_>| keys.into_iter().map(press).collect::<Vec<_>>();
                let held = presses(held);
                assert_eq!(send(held.clone()).await, held);
                screens.add(&[1]);
                assert_eq!(send(presses(pressed)).await, all_up());
                screens.shown(1, &AtomicBool::new(false));
                let mut then = presses(then);
                then.push(v());
                assert_eq!(send(then).await, expected);
                assert_eq!(send(all_up()).await, all_up());
            }
            // This types a character with some keyboards.
            let typed = vec![press(ctrl), press(alt_gr), v()];
            assert_eq!(send(typed.clone()).await, typed);
            assert_eq!(send(all_up()).await, all_up());
            // A shortcut of the toolbar pastes with its own keys. Alt can be let go before it.
            let step = |(scancode, extended), pressed| tailnet_desk_protocol::KeyChordStep {
                scancode,
                extended,
                pressed,
                virtual_key: None,
            };
            let chord = || {
                let steps = vec![
                    step(ctrl, true),
                    step((0x2f, false), true),
                    step((0x2f, false), false),
                    step(ctrl, false),
                ];
                vec![InputEvent::KeyChord { steps }]
            };
            assert_eq!(send(vec![press(alt)]).await, [press(alt)]);
            assert_eq!(send(chord()).await, []);
            missing.written();
            drop(missing);
            assert_eq!(send(chord()).await, chord());
            assert_eq!(send(all_up()).await, all_up());
            // None of them is captured.
            screens.add(&[0, 1]);
            let nothing = [InputEvent::ReleaseAllKeys, key(false)];
            assert_eq!(send(all(0)).await, nothing);
            let done = ControlCommand::Disconnect {
                reason: "done".into(),
            };
            write(&mut tx, WireMessage::SessionControl(done))
                .await
                .unwrap();
        };
        let read = read_session_controls(
            &mut rx,
            &info,
            ctl,
            guard,
            || true,
            open_gate(),
            None,
            &refresh,
            &commits,
            Some(&responses),
        );
        let ((), read) = tokio::join!(viewer, read);
        read.unwrap();
        // Before the first move the keyboard belongs to whatever can be seen.
        assert!(screens.hides(None, &[0, 1]) && !screens.hides(None, &[]));
        screens.shown(0, &AtomicBool::new(false));
        assert!(!screens.hides(None, &[0, 1]) && !screens.hides(Some(1), &[0]));
    }

    /// A short switch to another desktop is over before anything else looks at the keys.
    #[tokio::test(start_paused = true)]
    async fn what_is_let_go_during_a_desktop_switch_does_not_stay_down() {
        struct Record(Arc<Mutex<Vec<InputEvent>>>, Arc<AtomicBool>);
        impl InputInjector for Record {
            fn inject(
                &mut self,
                event: &InputEvent,
                _: &[MonitorInfo],
                _: &VirtualDesktopBounds,
            ) -> Result<(), InputError> {
                if self.1.load(Ordering::Acquire) {
                    return Err(InputError::Win32("SendInput inserted 0/1 events".into()));
                }
                self.0.lock().unwrap().push(event.clone());
                Ok(())
            }
            fn release_all_stuck_keys(&mut self) -> Result<usize, InputError> {
                self.0.lock().unwrap().push(InputEvent::ReleaseAllKeys);
                Ok(1)
            }
            fn let_go(&mut self, release: &InputEvent) -> Result<usize, InputError> {
                self.0.lock().unwrap().push(release.clone());
                Ok(1)
            }
        }
        let key = |pressed| InputEvent::Key {
            scancode: 30,
            extended: false,
            pressed,
            virtual_key: None,
        };
        let button = |pressed| InputEvent::MouseButton {
            button: MouseButtonKind::Left,
            pressed,
            suppress_edge_snap: false,
        };
        let mut info = sample_info();
        info.capabilities.push(EXT_DESKTOP_STATE.into());
        let seen = Arc::new(Mutex::new(vec![]));
        let ours = AtomicBool::new(true);
        let refuses = Arc::new(AtomicBool::new(false));
        let guard = HostSessionGuard::new(Record(seen.clone(), refuses.clone()));
        let (mut tx, mut rx) = tokio::io::duplex(64 * 1024);
        let (ctl, _commands) = mpsc::channel(1);
        let viewer = async {
            let mut send = async |ours_now, event| {
                ours.store(ours_now, Ordering::Release);
                write(&mut tx, WireMessage::Input(event)).await.unwrap();
                // Nothing comes back while another desktop is shown. The clock is paused, so
                // it goes on only when the reader has nothing left to do.
                tokio::time::sleep(Duration::from_millis(1)).await;
                std::mem::take(&mut *seen.lock().unwrap())
            };
            for event in [key, button] {
                assert_eq!(send(true, event(true)).await, [event(true)]);
                // Another key that the viewer holds stays down. It would not send it again.
                assert_eq!(send(false, event(false)).await, [event(false)]);
                // Nothing is pressed there.
                assert_eq!(send(false, event(true)).await, []);
                // The same if Windows refuses it.
                assert_eq!(send(true, event(true)).await, [event(true)]);
                refuses.store(true, Ordering::Release);
                assert_eq!(send(true, event(true)).await, []);
                assert_eq!(send(true, event(false)).await, [event(false)]);
                refuses.store(false, Ordering::Release);
            }
            // The pointer did not follow there, so a click waits for the next move.
            let to = || InputEvent::MouseMove {
                monitor_id: 0,
                norm_x: 0.5,
                norm_y: 0.5,
            };
            assert_eq!(send(false, to()).await, []);
            assert_eq!(send(true, button(true)).await, []);
            // Its press was dropped, so there is nothing to let go.
            assert_eq!(send(false, button(false)).await, []);
            for event in [to(), button(true), button(false)] {
                assert_eq!(send(true, event.clone()).await, [event]);
            }
            drop(tx);
        };
        let read = read_controls(&mut rx, &info, ctl, guard, || ours.load(Ordering::Acquire));
        let ((), read) = tokio::join!(viewer, read);
        assert!(read.is_err(), "the connection ended");
    }

    #[tokio::test]
    async fn stale_pointer_geometry_refreshes_capture_and_keeps_reading() {
        struct StaleLayout(Option<InputError>);
        impl InputInjector for StaleLayout {
            fn inject(
                &mut self,
                _: &InputEvent,
                _: &[MonitorInfo],
                _: &VirtualDesktopBounds,
            ) -> Result<(), InputError> {
                Err(self.0.take().unwrap())
            }
            fn release_all_stuck_keys(&mut self) -> Result<usize, InputError> {
                Ok(0)
            }
        }
        for error in [InputError::InvalidBounds, InputError::MonitorNotFound(0)] {
            let info = sample_info();
            let (mut tx, mut rx) = tokio::io::duplex(2048);
            for message in [
                WireMessage::Input(InputEvent::MouseMove {
                    monitor_id: 0,
                    norm_x: 0.5,
                    norm_y: 0.5,
                }),
                WireMessage::SessionControl(ControlCommand::RequestKeyframe),
                WireMessage::SessionControl(ControlCommand::Disconnect {
                    reason: "done".into(),
                }),
            ] {
                write(&mut tx, message).await.unwrap();
            }
            let (ctl, mut commands) = mpsc::channel(1);
            let refresh = AtomicBool::new(false);
            let guard = HostSessionGuard::new(StaleLayout(Some(error)));
            read_session_controls(
                &mut rx,
                &info,
                ctl,
                guard,
                || true,
                open_gate(),
                None,
                &refresh,
                &PendingCommits::default(),
                None,
            )
            .await
            .unwrap();
            assert!(refresh.load(Ordering::Acquire));
            assert_eq!(
                commands.try_recv().unwrap(),
                ControlCommand::RequestKeyframe
            );
        }
    }

    #[tokio::test]
    async fn deferred_release_keeps_view_only_and_control_loop_alive() {
        let mut info = sample_info();
        info.capabilities = extensions();
        let (mut tx, mut rx) = tokio::io::duplex(8192);
        for command in [
            ControlCommand::SetViewOnly { view_only: true },
            ControlCommand::SetActiveMonitors {
                monitor_ids: vec![0],
            },
            ControlCommand::SelectMonitor { monitor_id: 0 },
            ControlCommand::RequestKeyframe,
            ControlCommand::Disconnect {
                reason: "done".into(),
            },
        ] {
            write(&mut tx, WireMessage::SessionControl(command))
                .await
                .unwrap();
        }
        let (ctl, mut commands) = mpsc::channel(4);
        let guard = HostSessionGuard::new(DeferredRelease);
        assert!(guard.release_or_defer(false, || false).is_err());
        // Each command initially sees Default. UP fails on the immediate recheck.
        let calls = AtomicUsize::new(0);
        read_controls(&mut rx, &info, ctl, guard, || {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            n >= 6 || n.is_multiple_of(2)
        })
        .await
        .unwrap();
        assert_eq!(
            commands.try_recv().unwrap(),
            ControlCommand::SetViewOnly { view_only: true }
        );
        assert_eq!(
            commands.try_recv().unwrap(),
            ControlCommand::RequestKeyframe
        );
        assert!(commands.try_recv().is_err());
    }

    struct RecordInput(Arc<Mutex<Vec<InputEvent>>>);
    impl InputInjector for RecordInput {
        fn inject(
            &mut self,
            event: &InputEvent,
            _: &[MonitorInfo],
            _: &VirtualDesktopBounds,
        ) -> Result<(), InputError> {
            self.0.lock().unwrap().push(event.clone());
            Ok(())
        }
        fn release_all_stuck_keys(&mut self) -> Result<usize, InputError> {
            Ok(0)
        }
    }

    #[tokio::test]
    async fn host_restricts_edge_snap_before_injection_without_dropping_clicks() {
        let button = |pressed, suppress_edge_snap| InputEvent::MouseButton {
            button: MouseButtonKind::Left,
            pressed,
            suppress_edge_snap,
        };
        for negotiated in [false, true] {
            let mut info = sample_info();
            if negotiated {
                info.capabilities.push(EXT_SUPPRESS_EDGE_SNAP.into());
            }
            let (mut tx, mut rx) = tokio::io::duplex(8192);
            for pressed in [true, false] {
                write(&mut tx, WireMessage::Input(button(pressed, true)))
                    .await
                    .unwrap();
            }
            write(
                &mut tx,
                WireMessage::SessionControl(ControlCommand::Disconnect {
                    reason: "done".into(),
                }),
            )
            .await
            .unwrap();
            let events = Arc::new(Mutex::new(Vec::new()));
            let guard = HostSessionGuard::new(RecordInput(events.clone()));
            let (ctl, _commands) = mpsc::channel(1);
            read_controls(&mut rx, &info, ctl, guard, || true)
                .await
                .unwrap();
            assert_eq!(
                *events.lock().unwrap(),
                [button(true, negotiated), button(false, false)]
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn key_presses_wait_for_the_clipboard_payload_that_arrived_before_them() {
        let key = |pressed| InputEvent::Key {
            scancode: 0x2f,
            extended: false,
            pressed,
            virtual_key: None,
        };
        let motion = InputEvent::MouseMove {
            monitor_id: 0,
            norm_x: 0.5,
            norm_y: 0.5,
        };
        // None is ordinary typing, Some(true) a write that finishes, Some(false) a stuck one.
        for pending in [None, Some(true), Some(false)] {
            let info = sample_info();
            let (mut tx, mut rx) = tokio::io::duplex(8192);
            for event in [motion.clone(), key(true), key(false), key(true)] {
                write(&mut tx, WireMessage::Input(event)).await.unwrap();
            }
            write(
                &mut tx,
                WireMessage::SessionControl(ControlCommand::Disconnect {
                    reason: "done".into(),
                }),
            )
            .await
            .unwrap();
            let events = Arc::new(Mutex::new(Vec::new()));
            let guard = HostSessionGuard::new(RecordInput(events.clone()));
            let commits = PendingCommits::default();
            let mut commit = pending.map(|_| commits.begin());
            let refresh = AtomicBool::new(false);
            let (ctl, _commands) = mpsc::channel(1);
            let start = Instant::now();
            let read = read_session_controls(
                &mut rx,
                &info,
                ctl,
                guard,
                || true,
                open_gate(),
                None,
                &refresh,
                &commits,
                None,
            );
            tokio::pin!(read);
            if pending.is_some() {
                assert!(timeout(Duration::from_millis(200), &mut read)
                    .await
                    .is_err());
                assert_eq!(*events.lock().unwrap(), std::slice::from_ref(&motion));
            }
            if pending == Some(true) {
                commit.take();
            }
            read.await.unwrap();
            assert_eq!(
                start.elapsed(),
                match pending {
                    None => Duration::ZERO,
                    Some(true) => Duration::from_millis(200),
                    Some(false) => COMMIT_WAIT,
                }
            );
            assert_eq!(
                *events.lock().unwrap(),
                [motion.clone(), key(true), key(false), key(true)]
            );
        }
    }

    #[tokio::test]
    async fn a_paste_is_dropped_until_the_content_of_the_viewer_is_there() {
        struct Record(Arc<Mutex<Vec<InputEvent>>>);
        impl InputInjector for Record {
            fn inject(
                &mut self,
                event: &InputEvent,
                _: &[MonitorInfo],
                _: &VirtualDesktopBounds,
            ) -> Result<(), InputError> {
                self.0.lock().unwrap().push(event.clone());
                Ok(())
            }
            fn release_all_stuck_keys(&mut self) -> Result<usize, InputError> {
                Ok(0)
            }
        }
        let key = |scancode, pressed| InputEvent::Key {
            scancode,
            extended: false,
            pressed,
            virtual_key: None,
        };
        let (ctrl, v, other) = (0x1d, 0x2f, 0x1e);
        let typed = [
            key(ctrl, true),
            key(v, true),
            key(v, false),
            key(other, true),
            key(other, false),
            key(ctrl, false),
        ];
        let commits = PendingCommits::default();
        let (responses, mut answers) = mpsc::channel(1);
        // The write fails once. Then the viewer sends the same content again.
        for result in [Err("busy".to_owned()), Ok(())] {
            let written = result.is_ok();
            clipboard_received(result, commits.begin(), &responses).await;
            let told = answers.try_recv().ok();
            let busy = clipboard_answer::message(clipboard_answer::BUSY);
            assert_eq!(told, (!written).then_some(busy));

            let info = sample_info();
            let (mut tx, mut rx) = tokio::io::duplex(8192);
            for event in &typed {
                let message = WireMessage::Input(event.clone());
                write(&mut tx, message).await.unwrap();
            }
            let done = ControlCommand::Disconnect {
                reason: "done".into(),
            };
            let done = WireMessage::SessionControl(done);
            write(&mut tx, done).await.unwrap();
            let events = Arc::new(Mutex::new(Vec::new()));
            read_session_controls(
                &mut rx,
                &info,
                mpsc::channel(1).0,
                HostSessionGuard::new(Record(events.clone())),
                || true,
                open_gate(),
                None,
                &AtomicBool::new(false),
                &commits,
                None,
            )
            .await
            .unwrap();
            let mut expected = typed.to_vec();
            if !written {
                expected.remove(1);
            }
            assert_eq!(*events.lock().unwrap(), expected, "written: {written}");
        }
    }

    #[tokio::test]
    async fn a_slow_clipboard_gets_the_newest_content_and_every_request_in_its_place() {
        let commits = PendingCommits::default();
        let queue = ClipboardQueue::default();
        let put = |n| queue.put((n, Some(commits.begin())));
        put(1);
        // Another program holds the clipboard while this one is written. The viewer goes on
        // copying.
        let (first, mut writing) = queue.next().await;
        assert_eq!(first, 1);
        for n in 2..=5 {
            put(n);
        }
        writing.take().unwrap().written();
        let (newest, mut commit) = queue.next().await;
        assert_eq!(newest, 5);
        assert!(!commits.is_idle(), "the paste key still waits");
        commit.take().unwrap().written();
        // What was replaced on the way does not hold up or cancel the paste.
        assert!(commits.is_idle());
        assert!(!commits.would_paste_old(tailnet_desk_input::clipboard_sequence));

        // Requests for the content of this PC stay behind what was sent before them and
        // before what was sent later, and their number is limited.
        put(6);
        assert!(queue.ask((7, None)).is_ok());
        assert!(queue.ask((8, None)).is_err());
        put(9);
        put(10);
        assert!(queue.ask((11, None)).is_err());
        for expected in [6, 7, 10] {
            assert_eq!(queue.next().await.0, expected);
        }
        let nothing = timeout(Duration::from_millis(10), queue.next()).await;
        assert!(nothing.is_err());
    }

    /// The monitors change while the clipboard of the viewer is on its way. Until the new
    /// layout is confirmed nothing is taken, so the paste key behind it must do nothing.
    #[tokio::test]
    async fn content_that_arrives_during_a_layout_change_is_refused_and_not_pasted_over() {
        struct Record(Arc<Mutex<Vec<InputEvent>>>);
        impl InputInjector for Record {
            fn inject(
                &mut self,
                event: &InputEvent,
                _: &[MonitorInfo],
                _: &VirtualDesktopBounds,
            ) -> Result<(), InputError> {
                self.0.lock().unwrap().push(event.clone());
                Ok(())
            }
            fn release_all_stuck_keys(&mut self) -> Result<usize, InputError> {
                Ok(0)
            }
        }
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(2 * CLIPBOARD_IMAGE_CHUNK_BYTES + 1, 0);
        let image = encode_clipboard_image_chunks(1, 4, 4, &png).unwrap();
        assert_eq!(
            image.iter().map(|f| ends_image(f)).collect::<Vec<_>>(),
            [false, false, true]
        );
        let small = encode_clipboard_image_chunks(2, 4, 4, &png[..100]).unwrap();
        assert!(ends_image(&small[0]) && ends_image(b"broken"));
        let text = encode_wire_message(&WireMessage::ClipboardText {
            text: "text".into(),
            sequence: 3,
        });
        let text = vec![text.unwrap()];
        let (busy, refused) = (clipboard_answer::BUSY, clipboard_answer::REFUSED);
        // What is sent, which of the frames meet the change, the view-only state, the answer.
        for (frames, held, view_only, told) in [
            (&image, 0..3, false, Some(busy)),
            (&image, 1..2, false, Some(busy)),
            (&image, 2..3, false, Some(busy)),
            (&image, 0..0, false, None),
            (&small, 0..1, false, Some(busy)),
            (&text, 0..1, false, Some(busy)),
            (&text, 0..0, false, None),
            (&text, 0..0, true, Some(refused)),
            (&image, 0..0, true, Some(refused)),
        ] {
            let mut info = sample_info();
            info.capabilities.push(EXT_DESKTOP_STATE.into());
            info.view_only = view_only;
            let (mut tx, mut rx) = tokio::io::duplex(1024 * 1024);
            for frame in frames {
                tx.write_all(frame).await.unwrap();
            }
            let key = |scancode| InputEvent::Key {
                scancode,
                extended: false,
                pressed: true,
                virtual_key: None,
            };
            for event in [key(0x1d), key(0x2f)] {
                write(&mut tx, WireMessage::Input(event)).await.unwrap();
            }
            let done = ControlCommand::Disconnect {
                reason: "done".into(),
            };
            write(&mut tx, WireMessage::SessionControl(done))
                .await
                .unwrap();
            let events = Arc::new(Mutex::new(Vec::new()));
            let commits = PendingCommits::default();
            let (responses, mut answers) = mpsc::channel(8);
            let messages = AtomicUsize::new(0);
            let label = format!("{} frames, held {held:?}, {view_only}", frames.len());
            read_session_controls(
                &mut rx,
                &info,
                mpsc::channel(1).0,
                HostSessionGuard::new(Record(events.clone())),
                || !held.contains(&messages.fetch_add(1, Ordering::SeqCst)),
                open_gate(),
                None,
                &AtomicBool::new(false),
                &commits,
                Some(&responses),
            )
            .await
            .unwrap();
            let told = told.map(clipboard_answer::message);
            assert_eq!(answers.try_recv().ok(), told, "{label}");
            assert!(answers.try_recv().is_err(), "one answer for all: {label}");
            let lost = commits.would_paste_old(clipboard_sequence);
            assert_eq!(lost, told.is_some(), "{label}");
            let expected = match (view_only, lost) {
                (true, _) => vec![],
                (_, true) => vec![key(0x1d)],
                (_, false) => vec![key(0x1d), key(0x2f)],
            };
            assert_eq!(*events.lock().unwrap(), expected, "{label}");
        }
    }

    #[tokio::test]
    async fn clipboard_error_still_allows_the_next_control() {
        let info = sample_info();
        let (mut tx, mut rx) = tokio::io::duplex(7 * 1024 * 1024);
        let (ctl, mut commands) = mpsc::channel(1);
        // JSON escaping can put a legacy 1 MiB message above the host read limit.
        let text = "\"\n\u{0001}\u{0002}".repeat(256 * 1024);
        let frame = encode_wire_message(&WireMessage::ClipboardText { text, sequence: 0 }).unwrap();
        assert!(frame.len() > 2_500_000 + FRAME_HEADER_LEN);
        tx.write_all(&frame).await.unwrap();
        let mut invalid = frame[..FRAME_HEADER_LEN].to_vec();
        invalid[8..12].copy_from_slice(&1u32.to_be_bytes());
        invalid.push(b'{');
        tx.write_all(&invalid).await.unwrap();
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(CLIPBOARD_IMAGE_CHUNK_BYTES + 1, 0);
        let chunks = encode_clipboard_image_chunks(1, 4, 4, &png).unwrap();
        let mut broken = chunks[1].clone();
        *broken.last_mut().unwrap() ^= 1;
        for frame in [&chunks[0], &broken, &chunks[0], &chunks[1]] {
            tx.write_all(frame).await.unwrap();
        }
        for message in [
            WireMessage::ClipboardText {
                text: "invalid\0text".into(),
                sequence: 1,
            },
            WireMessage::SessionControl(ControlCommand::RequestKeyframe),
            WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "done".into(),
            }),
        ] {
            write(&mut tx, message).await.unwrap();
        }
        let input = HostSessionGuard::new(tailnet_desk_input::MockInputInjector::new());
        read_controls(&mut rx, &info, ctl, input, || true)
            .await
            .unwrap();
        assert_eq!(
            commands.try_recv().unwrap(),
            ControlCommand::RequestKeyframe
        );
    }

    #[test]
    fn actions_must_be_balanced_and_non_locking() {
        let step = |scancode, pressed| KeyChordStep {
            scancode,
            extended: scancode == 0x5b,
            pressed,
            virtual_key: None,
        };
        let mut steps = vec![
            step(0x5b, true),
            step(0x20, true),
            step(0x20, false),
            step(0x5b, false),
        ];
        assert!(valid_action(&steps));
        steps[2].pressed = true;
        assert!(!valid_action(&steps));
        steps[2] = step(0x26, false);
        steps[1] = step(0x26, true);
        assert!(!valid_action(&steps));
        let pause = vec![
            step(0x1d, true),
            step(0x38, true),
            step(0x2a, true),
            step(0x19, true),
            step(0x19, false),
            step(0x2a, false),
            step(0x38, false),
            step(0x1d, false),
        ];
        assert!(!valid_action(&pause));
    }

    #[test]
    fn inapp_host_extra_extensions_are_isolated_from_viewer_and_block_plan_a_misadvertisement() {
        let inapp = inapp_host_extra_extensions();
        assert!(inapp.len() <= 16);
        let forbidden = [EXT_VIDEO_HEVC, EXT_AUDIO_OPUS, EXT_QUIC_TRANSPORT];
        for ext in forbidden {
            assert!(
                !extensions().iter().any(|e| e == ext),
                "base extensions must not advertise {ext}"
            );
            assert!(
                !inapp.iter().any(|e| e == ext),
                "in-app host must not advertise {ext}"
            );
        }
        // Even when a v1.2 viewer offers Plan A extensions in either extension list,
        // negotiate_inapp_host rejects them and HelloAck never advertises them.
        let mut offered_base = extensions();
        offered_base.extend(forbidden.into_iter().map(String::from));
        let mut offered_extra = viewer_extra_extensions(true, true);
        for ext in forbidden {
            if !offered_extra.iter().any(|e| e == ext) {
                offered_extra.push(ext.into());
            }
        }
        let selected = negotiate_inapp_host(&offered_base, &offered_extra);
        let (base, extra) = split_extensions(&selected);
        assert_eq!(base.len(), 8);
        assert_eq!(extra, inapp);
        for ext in forbidden {
            assert!(!selected.iter().any(|e| e == ext));
            assert!(!base.iter().any(|e| e == ext));
            assert!(!extra.iter().any(|e| e == ext));
        }
    }

    #[tokio::test]
    async fn unnegotiated_video_codec_messages_are_ignored_without_closing_session() {
        let mut info = sample_info();
        info.capabilities =
            negotiate_inapp_host(&extensions(), &viewer_extra_extensions(true, true));
        assert!(!negotiated(&info, EXT_VIDEO_HEVC));
        let (mut tx, mut rx) = tokio::io::duplex(8192);
        for message in [
            WireMessage::VideoCodecFeedback {
                monitor_id: 0,
                failed_codec: VideoCodec::HevcAnnexB,
                reason: CodecFailReason::DecodeError,
                last_good_seq: 42,
            },
            WireMessage::VideoCodecFeedback {
                monitor_id: 0,
                failed_codec: VideoCodec::H264AnnexB,
                reason: CodecFailReason::HardwareUnavailable,
                last_good_seq: 43,
            },
            WireMessage::SessionControl(ControlCommand::SetVideoCodec {
                preference: VideoCodecPreference::Hevc,
            }),
            WireMessage::SessionControl(ControlCommand::SetVideoCodec {
                preference: VideoCodecPreference::H264,
            }),
            WireMessage::SessionControl(ControlCommand::SetVideoCodec {
                preference: VideoCodecPreference::Auto,
            }),
            WireMessage::SessionControl(ControlCommand::RequestKeyframe),
            WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "done".into(),
            }),
        ] {
            write(&mut tx, message).await.unwrap();
        }
        let (ctl, mut commands) = mpsc::channel(4);
        let input = HostSessionGuard::new(tailnet_desk_input::MockInputInjector::new());
        read_controls(&mut rx, &info, ctl, input, || true)
            .await
            .unwrap();
        assert_eq!(
            commands.try_recv().unwrap(),
            ControlCommand::RequestKeyframe
        );
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn sign_in_data_that_cannot_be_read_is_no_failed_sign_in() {
        use tailnet_desk_service::HostStore;
        let dir = std::env::temp_dir().join(format!("tnd-data-{:032x}", rand::random::<u128>()));
        let store = HostStore::for_dir(dir.clone(), false);
        let peer = VerifiedPeer {
            verified_at_unix: 59,
            ttl_secs: 600,
            ..crate::transport::test_peer()
        };
        let code = store.issue_one_time_code(1800, false, 59).unwrap().code;
        let mut limiter = tailnet_desk_tailnet::AuthRateLimiter::new(3, 600, 900);
        let mut sign_in = |store: Option<&HostStore>, code: &str, now| {
            verify_unattended_attempt_full(
                &mut limiter,
                &peer,
                AuthMode::OneTimeCode,
                true,
                true,
                None,
                store,
                Some(code),
                None,
                now,
                || false,
            )
            .map(|(verdict, ..)| verdict)
        };
        let expired = sign_in(Some(&store), &code, 59 + 600).unwrap_err();
        let file = dir.join("totp-otc.bin");
        let stored = std::fs::read(&file).unwrap();
        std::fs::write(&file, b"damaged").unwrap();
        // Neither counts against the peer, however often it happens.
        for store in [Some(&store), None].into_iter().cycle().take(20) {
            let error = sign_in(store, &code, 59).unwrap_err();
            assert_eq!(error, SIGN_IN_DATA_UNAVAILABLE);
        }
        std::fs::write(&file, stored).unwrap();
        assert_eq!(sign_in(Some(&store), "wrong", 59), Ok(Ok(false)));
        assert_eq!(sign_in(Some(&store), &code, 59), Ok(Ok(true)));
        assert!(refusal(&expired).is_none());
        assert!(matches!(
            refusal(SIGN_IN_DATA_UNAVAILABLE),
            Some(WireMessage::Error { code: ErrorCode::Internal, message })
                if message == SIGN_IN_DATA_UNAVAILABLE
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_lock_during_the_sign_in_uses_up_neither_a_code_nor_an_otp() {
        use tailnet_desk_service::HostStore;
        let dir = std::env::temp_dir().join(format!("tnd-lock-{:032x}", rand::random::<u128>()));
        let store = HostStore::for_dir(dir.clone(), false);
        let pin = tailnet_desk_tailnet::PinCredential::from_pin("849271").unwrap();
        let peer = VerifiedPeer {
            verified_at_unix: 59,
            ttl_secs: 600,
            ..crate::transport::test_peer()
        };
        store
            .import_secret("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ")
            .unwrap();
        let code = store.issue_one_time_code(1800, false, 59).unwrap().code;
        let mut limiter = tailnet_desk_tailnet::AuthRateLimiter::new(1, 600, 900);
        let mut sign_in = |mode, token: Option<&str>, otp: Option<&str>, locked: bool| {
            let (pin, store) = (Some(&pin), Some(&store));
            verify_unattended_attempt_full(
                &mut limiter,
                &peer,
                mode,
                true,
                true,
                pin,
                store,
                token,
                otp,
                59,
                || locked,
            )
            .map(|(verdict, ..)| verdict)
        };
        let set_mode = |mode| store.set_unattended_auth_mode(mode).unwrap();
        let lost = || Err(DESKTOP_UNAVAILABLE.to_owned());
        let (right, wrong, otp) = (Some("849271"), Some("849270"), Some("287082"));
        let by_pin = AuthMode::UnattendedPin;
        // A PIN alone is not used up.
        set_mode(UnattendedAuthMode::PinOnly);
        assert_eq!(sign_in(by_pin, right, None, true), Ok(Ok(true)));

        // One wrong try would lock this peer out.
        set_mode(UnattendedAuthMode::TotpOnly);
        assert_eq!(sign_in(AuthMode::TotpOnly, None, otp, true), lost());
        set_mode(UnattendedAuthMode::PinAndTotp);
        assert_eq!(sign_in(by_pin, right, otp, true), lost());
        assert_eq!(sign_in(by_pin, wrong, otp, true), lost());
        let by_code = AuthMode::OneTimeCode;
        assert_eq!(sign_in(by_code, Some(&code), None, true), lost());
        assert_eq!(sign_in(by_pin, right, otp, false), Ok(Ok(true)));
        let by_code = sign_in(AuthMode::OneTimeCode, Some(&code), None, false);
        assert_eq!(by_code, Ok(Ok(true)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unattended_host_parity_matrix() {
        use tailnet_desk_service::HostStore;
        use tailnet_desk_tailnet::{AuthRateLimiter, PinCredential};
        use AuthMode::{OneTimeCode, TotpOnly as Otp, UnattendedPin as Pin};
        use UnattendedAuthMode::{PinAndTotp, PinOnly, TotpOnly};
        let dir = std::env::temp_dir().join(format!("tnd-matrix-{:032x}", rand::random::<u128>()));
        let store = &HostStore::for_dir(dir.clone(), false);
        let pin = PinCredential::from_pin("849271").unwrap();
        let peer = VerifiedPeer {
            verified_at_unix: 59,
            ttl_secs: 600,
            ..crate::transport::test_peer()
        };
        let check = |mode, negotiated, token: Option<&str>, otp: Option<&str>, peer_view_only| {
            let mut limiter = AuthRateLimiter::new(1, 600, 900);
            let Ok((result, cap, _)) = verify_unattended_attempt_full(
                &mut limiter,
                &peer,
                mode,
                true,
                negotiated,
                Some(&pin),
                Some(store),
                token,
                otp,
                59,
                || false,
            ) else {
                return (AuthStatus::PeerNotVerified, peer_view_only);
            };
            let status = match result {
                Ok(true) => AuthStatus::Accepted,
                Ok(false) => AuthStatus::Rejected,
                Err(_) => AuthStatus::RateLimited,
            };
            let mut info = sample_info();
            info.view_only = peer_view_only;
            merge_credential_limit(&mut info, cap);
            (status, info.view_only)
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
    fn unattended_auth_enforces_negotiation_advertisement_and_rate_limits_policy_mismatches() {
        use tailnet_desk_service::HostStore;
        use tailnet_desk_tailnet::{AuthRateLimiter, PinCredential};

        let dir = std::env::temp_dir().join(format!(
            "tnd-host-unattended-auth-{:032x}",
            rand::random::<u128>()
        ));
        let store = HostStore::for_dir(dir.clone(), false);
        let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        let now = 1_111_111_109;
        let code_t0 = "081804"; // RFC 6238 vector at t = 1_111_111_109
        let code_t1 = "050471"; // RFC 6238 vector at t = 1_111_111_111 (next step)
        let pin = PinCredential::from_pin("482917").unwrap();
        let peer = VerifiedPeer {
            verified_at_unix: now,
            ttl_secs: 200_000,
            ..crate::transport::test_peer()
        };

        store.import_secret(secret).unwrap();
        store
            .set_unattended_auth_mode(UnattendedAuthMode::TotpOnly)
            .unwrap();
        let otc = store.issue_one_time_code(30 * 60, true, now).unwrap();

        // 1) Unnegotiated EXT_AUTH_TOTP_OTC fails closed for TotpOnly and OneTimeCode
        // without consuming the code or TOTP time step.
        let mut limiter = AuthRateLimiter::new(10, 600, 900);
        for advertised in [false, true] {
            assert_eq!(
                verify_unattended_attempt(
                    &mut limiter,
                    &peer,
                    AuthMode::TotpOnly,
                    advertised,
                    false,
                    Some(&pin),
                    Some(&store),
                    None,
                    Some(code_t0),
                    now,
                ),
                (Ok(false), false)
            );
            assert_eq!(
                verify_unattended_attempt(
                    &mut limiter,
                    &peer,
                    AuthMode::OneTimeCode,
                    advertised,
                    false,
                    Some(&pin),
                    Some(&store),
                    Some(&otc.code),
                    None,
                    now,
                ),
                (Ok(false), false)
            );
        }

        // 2) Unadvertised mode fails closed even when EXT_AUTH_TOTP_OTC was negotiated.
        assert_eq!(
            verify_unattended_attempt(
                &mut limiter,
                &peer,
                AuthMode::TotpOnly,
                false,
                true,
                Some(&pin),
                Some(&store),
                None,
                Some(code_t0),
                now,
            ),
            (Ok(false), false)
        );
        assert_eq!(
            verify_unattended_attempt(
                &mut limiter,
                &peer,
                AuthMode::OneTimeCode,
                false,
                true,
                Some(&pin),
                Some(&store),
                Some(&otc.code),
                None,
                now,
            ),
            (Ok(false), false)
        );

        // 3) Policy mismatch (bare UnattendedPin against TotpOnly host) accumulates
        // failures in AuthRateLimiter until lockout, whether advertised or not.
        let mut strict_limiter = AuthRateLimiter::new(3, 600, 900);
        assert_eq!(
            verify_unattended_attempt(
                &mut strict_limiter,
                &peer,
                AuthMode::UnattendedPin,
                false,
                true,
                Some(&pin),
                Some(&store),
                Some("482917"),
                None,
                now,
            ),
            (Ok(false), false)
        );
        assert_eq!(
            verify_unattended_attempt(
                &mut strict_limiter,
                &peer,
                AuthMode::UnattendedPin,
                true,
                true,
                Some(&pin),
                Some(&store),
                Some("482917"),
                None,
                now,
            ),
            (Ok(false), false)
        );
        let (locked, _) = verify_unattended_attempt(
            &mut strict_limiter,
            &peer,
            AuthMode::UnattendedPin,
            true,
            true,
            Some(&pin),
            Some(&store),
            Some("482917"),
            None,
            now,
        );
        assert!(
            locked.is_err(),
            "policy mismatches must accumulate in AuthRateLimiter and trigger lockout"
        );

        // 4) Negotiated + advertised TotpOnly and view-only OneTimeCode succeed (proving
        // earlier unnegotiated rejections did not burn the TOTP step or OTC).
        let mut fresh_limiter = AuthRateLimiter::new(5, 600, 900);
        assert_eq!(
            verify_unattended_attempt(
                &mut fresh_limiter,
                &peer,
                AuthMode::TotpOnly,
                true,
                true,
                None,
                Some(&store),
                None,
                Some(code_t0),
                now,
            ),
            (Ok(true), false)
        );
        assert_eq!(
            verify_unattended_attempt(
                &mut fresh_limiter,
                &peer,
                AuthMode::OneTimeCode,
                true,
                true,
                None,
                Some(&store),
                Some(&otc.code),
                None,
                now,
            ),
            (Ok(true), true)
        );

        // 5) PinAndTotp rejects unnegotiated OTP even with valid PIN + OTP, and accepts
        // once negotiated + advertised.
        store
            .set_unattended_auth_mode(UnattendedAuthMode::PinAndTotp)
            .unwrap();
        let next_now = 1_111_111_111;
        assert_eq!(
            verify_unattended_attempt(
                &mut fresh_limiter,
                &peer,
                AuthMode::UnattendedPin,
                true,
                false,
                Some(&pin),
                Some(&store),
                Some("482917"),
                Some(code_t1),
                next_now,
            ),
            (Ok(false), false)
        );
        assert_eq!(
            verify_unattended_attempt(
                &mut fresh_limiter,
                &peer,
                AuthMode::UnattendedPin,
                true,
                true,
                Some(&pin),
                Some(&store),
                Some("482917"),
                Some(code_t1),
                next_now,
            ),
            (Ok(true), false)
        );

        // 6) PinOnly rejects an unnegotiated otp_code payload, while still allowing
        // legacy UnattendedPin without otp_code when totp_otc is false.
        store
            .set_unattended_auth_mode(UnattendedAuthMode::PinOnly)
            .unwrap();
        assert_eq!(
            verify_unattended_attempt(
                &mut fresh_limiter,
                &peer,
                AuthMode::UnattendedPin,
                true,
                false,
                Some(&pin),
                Some(&store),
                Some("482917"),
                Some("123456"),
                next_now,
            ),
            (Ok(false), false)
        );
        assert_eq!(
            verify_unattended_attempt(
                &mut fresh_limiter,
                &peer,
                AuthMode::UnattendedPin,
                true,
                false,
                Some(&pin),
                Some(&store),
                Some("482917"),
                None,
                next_now,
            ),
            (Ok(true), false)
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(start_paused = true)]
    async fn capture_controls_wake_on_full_and_after_each_enqueue() {
        let gate = open_gate();
        let generation = gate.generation();
        let (ctl, commands) = mpsc::channel(1);
        let commands = Mutex::new(commands);
        let seen = Mutex::new(Vec::new());
        // Consume synchronously so a wake before publication fails deterministically.
        let wake = || {
            let cmd = commands.lock().unwrap().try_recv().unwrap();
            seen.lock().unwrap().push(cmd);
        };
        let mut pending = PendingControls::new(ctl.clone(), &wake, &gate);
        let quality = ControlCommand::SetQuality {
            profile: QualityProfile::Balanced,
            target_fps: 1,
        };
        let key = ControlCommand::RequestKeyframe;
        let select = ControlCommand::SelectMonitor { monitor_id: 0 };
        pending.coalesce(quality.clone(), generation).unwrap();
        pending.coalesce(key.clone(), generation).unwrap();
        ctl.try_send(select.clone()).unwrap();
        pending.coalesce(key.clone(), generation).unwrap();
        pending.coalesce(quality.clone(), generation).unwrap();
        pending
            .ordered(select.clone(), Instant::now())
            .await
            .unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            [
                quality.clone(),
                key.clone(),
                select.clone(),
                key,
                quality,
                select
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn ordered_control_rechecks_pending_keyframe_after_privacy_toggle() {
        let gate = open_gate();
        let (ctl, mut commands) = mpsc::channel(1);
        let wakes = AtomicUsize::new(0);
        let wake = || {
            wakes.fetch_add(1, Ordering::SeqCst);
        };
        let select = ControlCommand::SelectMonitor { monitor_id: 0 };
        ctl.try_send(select.clone()).unwrap();
        let mut pending = PendingControls::new(ctl, &wake, &gate);
        pending
            .coalesce(ControlCommand::RequestKeyframe, gate.generation())
            .unwrap();
        let restrict = ControlCommand::SetViewOnly { view_only: true };
        let ordered = pending.ordered(restrict.clone(), Instant::now());
        tokio::pin!(ordered);
        assert!(timeout(Duration::from_millis(10), &mut ordered)
            .await
            .is_err());
        gate.set(true);
        gate.set(false);
        assert_eq!(commands.try_recv().unwrap(), select);
        ordered.await.unwrap();
        assert_eq!(commands.try_recv().unwrap(), restrict);
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn privacy_toggle_keeps_latest_pending_quality_and_drops_stale_keyframe() {
        let info = sample_info();
        let gate = open_gate();
        let events = Arc::new(Mutex::new(Vec::new()));
        let (ctl, mut commands) = mpsc::channel(1);
        let quality = |target_fps| ControlCommand::SetQuality {
            profile: QualityProfile::Balanced,
            target_fps,
        };
        ctl.try_send(quality(60)).unwrap();
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        for cmd in [quality(30), ControlCommand::RequestKeyframe, quality(1)] {
            write(&mut tx, WireMessage::SessionControl(cmd))
                .await
                .unwrap();
        }
        let refresh = AtomicBool::new(false);
        let commits = PendingCommits::default();
        let read = read_session_controls(
            &mut rx,
            &info,
            ctl,
            HostSessionGuard::new(RecordInput(events.clone())),
            || true,
            gate.clone(),
            None,
            &refresh,
            &commits,
            None,
        );
        tokio::pin!(read);
        let tick = Duration::from_millis(10);
        assert!(timeout(tick, &mut read).await.is_err());
        gate.set(true);
        write(
            &mut tx,
            WireMessage::Input(InputEvent::UnicodeChar {
                ch: 'Z',
                pressed: true,
            }),
        )
        .await
        .unwrap();
        assert!(timeout(tick, &mut read).await.is_err());
        gate.set(false);
        assert_eq!(commands.try_recv().unwrap(), quality(60));
        assert!(timeout(tick, &mut read).await.is_err());
        assert_eq!(commands.try_recv().unwrap(), quality(1));
        assert!(timeout(tick, &mut read).await.is_err());
        assert!(commands.try_recv().is_err());
        assert!(events.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn set_quality_reaches_capture_during_pause_without_keyframe_or_view_only_exit() {
        let mut info = sample_info();
        info.view_only = true;
        let gate = open_gate();
        gate.set(true);
        let quality = ControlCommand::SetQuality {
            profile: QualityProfile::SharpText,
            target_fps: 24,
        };
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        for message in [
            WireMessage::SessionControl(quality.clone()),
            WireMessage::SessionControl(ControlCommand::RequestKeyframe),
            WireMessage::SessionControl(ControlCommand::SetViewOnly { view_only: false }),
            WireMessage::Input(InputEvent::UnicodeChar {
                ch: 'Z',
                pressed: true,
            }),
            WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "done".into(),
            }),
        ] {
            write(&mut tx, message).await.unwrap();
        }
        let events = Arc::new(Mutex::new(Vec::new()));
        let (ctl, mut commands) = mpsc::channel(4);
        read_session_controls(
            &mut rx,
            &info,
            ctl,
            HostSessionGuard::new(RecordInput(events.clone())),
            || true,
            gate.clone(),
            None,
            &AtomicBool::new(false),
            &PendingCommits::default(),
            None,
        )
        .await
        .unwrap();
        assert!(gate.paused());
        assert!(events.lock().unwrap().is_empty());
        assert_eq!(commands.try_recv().unwrap(), quality);
        assert!(commands.try_recv().is_err());
    }

    #[tokio::test]
    async fn set_quality_is_accepted_while_held_while_input_remains_dropped() {
        let mut info = sample_info();
        info.capabilities.push(EXT_DESKTOP_STATE.into());
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        for message in [
            WireMessage::SessionControl(ControlCommand::SetQuality {
                profile: QualityProfile::SharpText,
                target_fps: 30,
            }),
            WireMessage::Input(InputEvent::UnicodeChar {
                ch: 'Z',
                pressed: true,
            }),
            WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "done".into(),
            }),
        ] {
            write(&mut tx, message).await.unwrap();
        }
        let (ctl, mut commands) = mpsc::channel(4);
        let events = Arc::new(Mutex::new(Vec::new()));
        let input = HostSessionGuard::new(RecordInput(events.clone()));
        // `interactive = || false` with EXT_DESKTOP_STATE sets `held = true` without tearing down.
        read_controls(&mut rx, &info, ctl, input, || false)
            .await
            .unwrap();
        assert_eq!(
            commands.try_recv().ok(),
            Some(ControlCommand::SetQuality {
                profile: QualityProfile::SharpText,
                target_fps: 30,
            }),
            "SetQuality must not be dropped while held=true"
        );
        assert!(commands.try_recv().is_err());
        assert!(events.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn file_control_is_handled_while_the_layout_waits() {
        let mut info = sample_info();
        info.capabilities
            .extend([EXT_DESKTOP_STATE.into(), EXT_FILE_TRANSFER.into()]);
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        let cancel = WireMessage::FileCancel {
            transfer_id: "a".repeat(32),
            reason: "Cancelled".into(),
        };
        write(&mut tx, cancel).await.unwrap();
        drop(tx);
        let (ctl, _commands) = mpsc::channel(4);
        let input = HostSessionGuard::new(tailnet_desk_input::MockInputInjector::new());
        // Reaching the handler is what counts. There is no app to handle it here.
        assert_eq!(
            read_controls(&mut rx, &info, ctl, input, || false)
                .await
                .unwrap_err(),
            "Missing session"
        );
    }

    pub(super) fn turn_on(state: &AppState) {
        let generation = state.begin_host(true).unwrap();
        let host = Host {
            generation,
            scope: Scope {
                ip: "100.64.0.1".parse().unwrap(),
                network: "net".into(),
                self_peer_id: None,
                name: "self".into(),
            },
            fingerprint: "f".repeat(64),
            not_receiving: None,
            _stop: oneshot::channel().0,
        };
        state.lock().unwrap().commit_host(generation, host).unwrap();
    }

    #[test]
    fn only_a_stop_that_ends_hosting_retires_remembered_devices() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir =
            std::env::temp_dir().join(format!("tnd-stop-local-{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = HostStore::for_dir(dir.clone(), false);
        store.set_remember_policy(true).unwrap();
        let grants = || std::fs::read(dir.join("remembered-host.bin")).unwrap();
        let stop = |state: &AppState| turn_off_local(state, || Ok(store.clone()));

        let state = AppState::default();
        let before = grants();
        stop(&state).unwrap();
        assert_eq!(grants(), before, "hosting was already off");

        turn_on(&state);
        // The store cannot be opened: the stop holds and the next one retries.
        assert!(turn_off_local(&state, || Err("unavailable".into())).is_err());
        assert!(!state.lock().unwrap().config().enabled);
        assert_eq!(grants(), before);
        stop(&state).unwrap();
        assert_ne!(grants(), before);
        assert!(!state.pending_device_reset.load(Ordering::Acquire));

        // The stop could not be logged either. That is made up for once, with its own time.
        let logged = || -> Vec<_> {
            let log = store.read_security_log(now_unix().unwrap()).unwrap();
            log.into_iter().map(|e| (e.event, e.ts_unix)).collect()
        };
        assert_eq!(logged().len(), 1);
        assert_eq!(logged()[0].0, "hostDisabled");
        stop(&state).unwrap();
        assert_eq!(logged().len(), 1);

        // The devices can be retired, but the log cannot be written.
        turn_on(&state);
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(dir.join("security-log.bin"))
            .unwrap();
        stop(&state).unwrap();
        let stopped = state.unrecorded_stop.load(Ordering::Acquire);
        assert_ne!(stopped, 0);
        drop(held);
        state.unrecorded_stop.store(stopped - 60, Ordering::Release);
        for _ in 0..2 {
            stop(&state).unwrap();
            assert_eq!(logged().len(), 2);
        }
        assert!(logged().contains(&("hostDisabled".into(), stopped - 60)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_peer_that_was_blocked_while_it_signed_in_is_logged_as_blocked() {
        use AuthMode::{HostApprovalPopup, SessionResume, UnattendedPin};
        use AuthStatus::{Accepted, RateLimited, Rejected};
        let event = |policy_ok, status, mode| refusal_record(policy_ok, status, mode).map(|r| r.0);
        for status in [Accepted, Rejected, RateLimited] {
            for mode in [HostApprovalPopup, SessionResume, UnattendedPin] {
                assert_eq!(event(false, status, mode), Some("blockedPeer"));
            }
        }
        assert_eq!(event(true, Rejected, UnattendedPin), Some("authFailed"));
        assert_eq!(event(true, RateLimited, UnattendedPin), Some("rateLimited"));
        // The person at this PC said no, or the connection was lost.
        assert_eq!(event(true, Rejected, HostApprovalPopup), None);
        assert_eq!(event(true, Rejected, SessionResume), None);
    }

    #[test]
    fn turning_hosting_off_locks_the_settings_and_is_logged() {
        let dir =
            std::env::temp_dir().join(format!("tnd-turn-off-{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = HostStore::for_dir(dir.clone(), false);
        let state = AppState::default();
        turn_on(&state);
        state.settings_access.unlock_for_test();
        assert!(state.settings_access.has_lease());

        turn_off_local(&state, || Ok(store.clone())).unwrap();
        assert!(!state.settings_access.has_lease());
        let events = || -> Vec<_> {
            let log = store.read_security_log(now_unix().unwrap()).unwrap();
            log.into_iter().map(|e| (e.bucket, e.event)).collect()
        };
        let disabled = || (SecurityLogBucket::Access, "hostDisabled".to_owned());
        assert_eq!(events(), [disabled()]);

        // Nothing was on, so nothing was turned off.
        turn_off_local(&state, || Ok(store.clone())).unwrap();
        assert_eq!(events(), [disabled()]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_late_click_turns_off_only_the_host_that_it_was_offered_for() {
        use bridge::{turn_off_offered, Hoster};
        let dir =
            std::env::temp_dir().join(format!("tnd-late-click-{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = HostStore::for_dir(dir.clone(), false);
        let state = AppState::default();
        let offer = || match crate::tray_of(&state.lock().unwrap()).offer {
            bridge::HostOffer::TurnOff(hoster) => hoster,
            other => panic!("{other:?}"),
        };
        let is_on = || state.lock().unwrap().host.is_some();
        let local = |generation| turn_off_shown(&state, generation, || Ok(store.clone()));
        // No service runs when the click is carried out.
        let click = |hoster| turn_off_offered(hoster, || Ok(None), || (), || Ok(None), local);
        // The item was for the service. It stops, and the owner lets the app host instead.
        state.lock().unwrap().service_runs = Some(true);
        let for_service = offer();
        assert_eq!(for_service, Hoster::Service);
        state.lock().unwrap().service_runs = Some(false);
        turn_on(&state);
        click(&for_service).unwrap();
        assert!(is_on());

        // The item was for the app's host, which was turned off and on again.
        let for_first = offer();
        turn_off_local(&state, || Ok(store.clone())).unwrap();
        turn_on(&state);
        state.settings_access.unlock_for_test();
        click(&for_first).unwrap();
        assert!(is_on() && state.settings_access.has_lease());

        // The item is for this one.
        let service = || panic!("the service was not on offer");
        turn_off_offered(&offer(), || Ok(None), || (), service, local).unwrap();
        assert!(!is_on() && !state.settings_access.has_lease());
        let log = store.read_security_log(now_unix().unwrap()).unwrap();
        assert_eq!(log.len(), 2, "each host that was really turned off");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn turning_hosting_off_is_logged_when_the_devices_cannot_be_retired() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir =
            std::env::temp_dir().join(format!("tnd-turn-off-{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = HostStore::for_dir(dir.clone(), false);
        store.set_remember_policy(true).unwrap();
        let state = AppState::default();
        turn_on(&state);
        // Another program keeps the list from being changed, and the note for later
        // cannot be written either.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(dir.join("remembered-host.bin"))
            .unwrap();
        let note = dir.join("remembered-host.revoked");
        std::fs::create_dir(&note).unwrap();
        let off = || turn_off_local(&state, || Ok(store.clone()));
        let logged = || store.read_security_log(now_unix().unwrap()).unwrap().len();
        assert!(off().unwrap_err().contains("auth.rememberUnavailable"));
        assert_eq!(logged(), 1);

        // Trying again retires them. Hosting was turned off only once.
        drop(held);
        std::fs::remove_dir(&note).unwrap();
        off().unwrap();
        assert!(!state.pending_device_reset.load(Ordering::Acquire));
        assert_eq!(logged(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn approval_popup_wait_does_not_block_owner_signin_and_is_superseded() {
        let state = AppState::default();
        turn_on(&state);
        let pin_gen = state.begin_pin(true).unwrap();
        let scope = state.lock().unwrap().host.as_ref().unwrap().scope.clone();
        state
            .lock()
            .unwrap()
            .commit_pin(
                pin_gen,
                scope,
                tailnet_desk_tailnet::PinCredential::from_pin("849271").unwrap(),
            )
            .unwrap();
        let pin_gen = state.lock().unwrap().pin_generation;
        let approvals = ApprovalGate::default();
        let attacker = VerifiedPeer {
            peer_id: "peer-attacker".into(),
            tailnet_name: "net".into(),
            ..crate::transport::test_peer()
        };
        let owner = VerifiedPeer {
            peer_id: "peer-owner".into(),
            tailnet_name: "net".into(),
            tailscale_ip: std::net::Ipv4Addr::new(100, 64, 0, 50),
            ..crate::transport::test_peer()
        };

        let (_attacker_tx, mut attacker_rx) = tokio::io::duplex(32);
        let mut attacker_auth = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
        let mut attacker_outcome = AuthOutcome::default();
        let waiting = request_approval_with_gate(
            &state,
            &approvals,
            &attacker,
            1,
            false,
            &mut attacker_auth,
            &mut attacker_rx,
            &mut attacker_outcome,
            |_| Some(EffectiveInboundPolicy::Normal),
            |_| Ok(()),
        );
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            _ = &mut waiting => panic!("attacker approval should stay pending"),
            () = std::future::ready(()) => {}
        }
        assert_eq!(state.pending_approvals().unwrap().len(), 1);

        // Owner signing in with PIN/unattended credentials must NOT be blocked
        // by "Session busy" / "Host already connected" while attacker sits in popup.
        let reservation = state
            .reserve()
            .expect("unapproved popup wait must not occupy reservation slot");
        let mut owner_session = crate::transport::test_session();
        owner_session.info.session_id = reservation.id.clone();
        owner_session.peer = Some(owner.clone());
        owner_session.host_auth_mode = Some(AuthMode::UnattendedPin);
        open_session(&state, Some(reservation), owner_session, 1, pin_gen, || {
            true
        })
        .expect("owner session activation must succeed");
        approvals.supersede_pending(&state);

        assert!(state.pending_approvals().unwrap().is_empty());
        let err = waiting.await.unwrap_err();
        assert_eq!(err, "Host already connected");
        assert!(state.lock().unwrap().host_session().is_some());

        // Superseding must not penalize the peer with a denial cooldown once host is free.
        state.disconnect_host().unwrap();
        assert!(approvals
            .begin(&attacker.peer_id, Duration::from_secs(30), Instant::now())
            .is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn approval_requests_enforce_dedup_and_escalating_cooldown_on_deny_timeout_cancel() {
        let state = AppState::default();
        turn_on(&state);
        let approvals = ApprovalGate::default();
        let attacker = VerifiedPeer {
            peer_id: "peer-spammer".into(),
            tailnet_name: "net".into(),
            ..crate::transport::test_peer()
        };
        let friend = VerifiedPeer {
            peer_id: "peer-friend".into(),
            tailnet_name: "net".into(),
            tailscale_ip: std::net::Ipv4Addr::new(100, 64, 0, 77),
            ..crate::transport::test_peer()
        };

        // 1) Concurrent duplicate request from same peer is rate-limited without adding a second prompt.
        let (_a1_tx, mut a1_rx) = tokio::io::duplex(32);
        let mut auth1 = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
        let mut out1 = AuthOutcome::default();
        let req1 = request_approval_with_gate(
            &state,
            &approvals,
            &attacker,
            1,
            false,
            &mut auth1,
            &mut a1_rx,
            &mut out1,
            |_| Some(EffectiveInboundPolicy::Normal),
            |_| Ok(()),
        );
        tokio::pin!(req1);
        tokio::select! {
            biased;
            _ = &mut req1 => panic!("first request should stay pending"),
            () = std::future::ready(()) => {}
        }

        let (_a2_tx, mut a2_rx) = tokio::io::duplex(32);
        let mut auth2 = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
        let mut out2 = AuthOutcome::default();
        let dup_status = request_approval_with_gate(
            &state,
            &approvals,
            &attacker,
            1,
            false,
            &mut auth2,
            &mut a2_rx,
            &mut out2,
            |_| Some(EffectiveInboundPolicy::Normal),
            |_| Ok(()),
        )
        .await
        .unwrap();
        assert_eq!(dup_status, AuthStatus::RateLimited);
        assert!(out2.retry_after_secs.is_some_and(|s| s >= 1));
        assert_eq!(state.pending_approvals().unwrap().len(), 1);

        // 2) Operator denies -> 30s cooldown.
        let req_id = state.pending_approvals().unwrap()[0].request_id.clone();
        assert!(state.respond_approval(&req_id, false, false).unwrap());
        assert_eq!(req1.await.unwrap(), AuthStatus::Rejected);

        let (_tx, mut rx) = tokio::io::duplex(32);
        let mut auth = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
        let mut out = AuthOutcome::default();
        assert_eq!(
            request_approval_with_gate(
                &state,
                &approvals,
                &attacker,
                1,
                false,
                &mut auth,
                &mut rx,
                &mut out,
                |_| Some(EffectiveInboundPolicy::Normal),
                |_| Ok(()),
            )
            .await
            .unwrap(),
            AuthStatus::RateLimited
        );
        assert_eq!(out.retry_after_secs, Some(30));

        // Unrelated peer is not affected by attacker's cooldown.
        let (_f_tx, mut f_rx) = tokio::io::duplex(32);
        let mut f_auth = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
        let mut f_out = AuthOutcome::default();
        let friend_req = request_approval_with_gate(
            &state,
            &approvals,
            &friend,
            1,
            false,
            &mut f_auth,
            &mut f_rx,
            &mut f_out,
            |_| Some(EffectiveInboundPolicy::Normal),
            |_| Ok(()),
        );
        tokio::pin!(friend_req);
        tokio::select! {
            biased;
            _ = &mut friend_req => panic!("friend request should be pending"),
            () = std::future::ready(()) => {}
        }
        let friend_id = state.pending_approvals().unwrap()[0].request_id.clone();
        assert!(state.respond_approval(&friend_id, true, false).unwrap());
        assert_eq!(friend_req.await.unwrap(), AuthStatus::Accepted);

        // 3) Advance 30s -> attacker allowed again; timeout escalates cooldown to 60s.
        tokio::time::advance(Duration::from_secs(30)).await;
        let (_t_tx, mut t_rx) = tokio::io::duplex(32);
        let mut t_auth = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
        let mut t_out = AuthOutcome::default();
        {
            let timed_out = request_approval_with_gate(
                &state,
                &approvals,
                &attacker,
                1,
                false,
                &mut t_auth,
                &mut t_rx,
                &mut t_out,
                |_| Some(EffectiveInboundPolicy::Normal),
                |_| Ok(()),
            );
            tokio::pin!(timed_out);
            tokio::select! {
                biased;
                _ = &mut timed_out => panic!("timeout request should stay pending initially"),
                () = std::future::ready(()) => {}
            }
            tokio::time::advance(Duration::from_secs(31)).await;
            assert_eq!(timed_out.await.unwrap(), AuthStatus::Rejected);
        }
        assert!(t_out.approval_timed_out);

        let (_tx2, mut rx2) = tokio::io::duplex(32);
        let mut auth_r2 = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
        let mut out_r2 = AuthOutcome::default();
        assert_eq!(
            request_approval_with_gate(
                &state,
                &approvals,
                &attacker,
                1,
                false,
                &mut auth_r2,
                &mut rx2,
                &mut out_r2,
                |_| Some(EffectiveInboundPolicy::Normal),
                |_| Ok(()),
            )
            .await
            .unwrap(),
            AuthStatus::RateLimited
        );
        assert_eq!(out_r2.retry_after_secs, Some(60));

        // 4) Advance 60s -> client cancel (EOF) escalates cooldown to 120s.
        tokio::time::advance(Duration::from_secs(60)).await;
        let (c_tx, mut c_rx) = tokio::io::duplex(32);
        drop(c_tx);
        let mut c_auth = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
        let mut c_out = AuthOutcome::default();
        assert_eq!(
            request_approval_with_gate(
                &state,
                &approvals,
                &attacker,
                1,
                false,
                &mut c_auth,
                &mut c_rx,
                &mut c_out,
                |_| Some(EffectiveInboundPolicy::Normal),
                |_| Ok(()),
            )
            .await
            .unwrap_err(),
            CONNECTION_CLOSED
        );

        let (_tx3, mut rx3) = tokio::io::duplex(32);
        let mut auth_r3 = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
        let mut out_r3 = AuthOutcome::default();
        assert_eq!(
            request_approval_with_gate(
                &state,
                &approvals,
                &attacker,
                1,
                false,
                &mut auth_r3,
                &mut rx3,
                &mut out_r3,
                |_| Some(EffectiveInboundPolicy::Normal),
                |_| Ok(()),
            )
            .await
            .unwrap(),
            AuthStatus::RateLimited
        );
        assert_eq!(out_r3.retry_after_secs, Some(120));

        // 5) Advance 120s -> Allow clears strikes so a subsequent deny starts back at 30s.
        tokio::time::advance(Duration::from_secs(120)).await;
        let (_ok_tx, mut ok_rx) = tokio::io::duplex(32);
        let mut ok_auth = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
        let mut ok_out = AuthOutcome::default();
        let allow_req = request_approval_with_gate(
            &state,
            &approvals,
            &attacker,
            1,
            false,
            &mut ok_auth,
            &mut ok_rx,
            &mut ok_out,
            |_| Some(EffectiveInboundPolicy::Normal),
            |_| Ok(()),
        );
        tokio::pin!(allow_req);
        tokio::select! {
            biased;
            _ = &mut allow_req => panic!("allow request should wait for operator"),
            () = std::future::ready(()) => {}
        }
        let allow_id = state.pending_approvals().unwrap()[0].request_id.clone();
        assert!(state.respond_approval(&allow_id, true, false).unwrap());
        assert_eq!(allow_req.await.unwrap(), AuthStatus::Accepted);

        // Next strike resets to 30s base.
        assert_eq!(
            approvals.record_strike(&attacker.peer_id, Instant::now()),
            30
        );
    }

    #[test]
    fn inapp_preauth_limiter_and_early_tag_policy_block_do_not_starve_other_peers() {
        use std::net::{IpAddr, Ipv4Addr};
        let preauth = PreAuthLimiter::default();
        let attacker_ip = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 88));
        let owner_ip = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 12));

        let mut held = Vec::new();
        for _ in 0..4 {
            if let Some(permit) = preauth.try_acquire(attacker_ip) {
                held.push(permit);
            }
        }
        assert_eq!(
            held.len(),
            tailnet_desk_tailnet::DEFAULT_PREAUTH_PER_IP_LIMIT
        );
        let owner_permit = preauth
            .try_acquire(owner_ip)
            .expect("owner must not be starved by attacker idle sockets");
        drop(owner_permit);
        drop(held);
        assert_eq!(
            preauth.available_global(),
            tailnet_desk_tailnet::DEFAULT_PREAUTH_GLOBAL_LIMIT
        );
    }

    #[test]
    fn post_auth_reservation_handles_transient_and_persistent_non_default_desktop() {
        let state = AppState::default();
        turn_on(&state);
        let pin_gen = state.begin_pin(true).unwrap();
        let scope = state.lock().unwrap().host.as_ref().unwrap().scope.clone();
        state
            .lock()
            .unwrap()
            .commit_pin(
                pin_gen,
                scope,
                tailnet_desk_tailnet::PinCredential::from_pin("849271").unwrap(),
            )
            .unwrap();
        let pin_gen = state.lock().unwrap().pin_generation;

        // 1) Persistent non-Default desktop with valid auth + policy fails closed
        // with DESKTOP_UNAVAILABLE and never occupies the reservation slot.
        assert_eq!(
            post_auth_action(AuthStatus::Accepted, true, false, false, false, true),
            PostAuthAction::DesktopUnavailable
        );
        assert_eq!(
            reserve_post_auth(&state, false).err().as_deref(),
            Some(DESKTOP_UNAVAILABLE)
        );
        // The host slot must remain free for a subsequent valid sign-in.
        assert!(state.reserve().is_ok());

        // 2) Blocked policy or failed auth on non-Default desktop rejects without
        // leaking desktop state or acting as a credential oracle.
        assert_eq!(
            post_auth_action(AuthStatus::Accepted, false, false, false, false, true),
            PostAuthAction::Reject
        );
        assert_eq!(
            post_auth_action(AuthStatus::Rejected, true, false, false, false, true),
            PostAuthAction::Reject
        );

        // 3) Transient non-Default desktop right after auth that returns to Default
        // before post-auth commit proceeds and acquires a real Reservation instead
        // of falling into `open_session(..., None, ...)` with an empty session_id.
        let mut stale_session = crate::transport::test_session();
        stale_session.info.session_id.clear();
        stale_session.host_auth_mode = Some(AuthMode::UnattendedPin);
        assert_eq!(
            open_session(&state, None, stale_session, 1, pin_gen, || true).unwrap_err(),
            "Session cancelled"
        );

        assert_eq!(
            post_auth_action(AuthStatus::Accepted, true, true, false, false, true),
            PostAuthAction::Proceed
        );
        let reservation = reserve_post_auth(&state, true).unwrap();
        assert!(!reservation.id.is_empty());
        let mut session = crate::transport::test_session();
        session.info.session_id = reservation.id.clone();
        session.host_auth_mode = Some(AuthMode::UnattendedPin);
        open_session(&state, Some(reservation), session, 1, pin_gen, || true).unwrap();
        assert!(state.lock().unwrap().host_session().is_some());
    }
}
