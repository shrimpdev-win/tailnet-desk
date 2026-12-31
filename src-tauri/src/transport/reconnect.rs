//! A viewer keeps the logical session and native windows while replacing its socket.
//! Resume credentials live only in this task and never cross the webview boundary.
use super::*;
use tokio::time::{sleep, sleep_until, Instant};
#[cfg(test)]
mod auth_tests;
// The DPAPI duplex host in auth_tests sends Applied without a desktop
// boundary. Advertise the legacy display protocol for that fixture.
#[cfg(test)]
use tests::legacy_session as test_session;

const FAST_BACKOFF_MS: [u64; 4] = [500, 1000, 2000, 4000];
const POLL_MS: u64 = 5_000;
const AUTH_BUDGET: Duration = Duration::from_secs(10);
const RESTORE_BUDGET: Duration = Duration::from_secs(8);
const RETRY_BUDGET: Duration = Duration::from_secs(120);
const HOST_BACK: &str = "[td:reconnect.hostBack] Host is back. Authenticate again.";
const PIN_REQUIRED: &str = "[td:auth.pinRequired] Sign in with the unattended PIN.";

// An upper bound. Slow TCP/TLS attempts consume the same wall-clock budget.
pub(crate) const RECONNECT_MAX: u8 = {
    let mut ms = RETRY_BUDGET.as_millis() as u64;
    let mut index = 0;
    while index < FAST_BACKOFF_MS.len() {
        ms -= FAST_BACKOFF_MS[index];
        index += 1;
    }
    (index as u64 + ms / POLL_MS) as u8
};

fn retry_delays() -> impl Iterator<Item = Duration> {
    FAST_BACKOFF_MS
        .into_iter()
        .chain(std::iter::repeat(POLL_MS))
        .take(usize::from(RECONNECT_MAX))
        .map(Duration::from_millis)
}

type Ticket = Zeroizing<String>;

pub(super) struct ViewerLink {
    pub stream: TailnetTlsStream,
    pub rx: mpsc::Receiver<WireMessage>,
    pub motion: Arc<PointerMotion>,
    pub clip_rx: clipboard::Frames,
    pub verified: VerifiedPeer,
    pub ticket: Option<Ticket>,
    pub tagged: MultiMonitorChunkAssembler,
    pub requested: oneshot::Receiver<()>,
}

pub(super) fn accepted(
    response: WireMessage,
    negotiated: &[String],
) -> R<(String, Option<Ticket>, Option<HostView>)> {
    let WireMessage::AuthResponse {
        status,
        session_id,
        retry_after_secs,
        resume_token,
        reason,
        ..
    } = handshake_response(response)?
    else {
        return Err("Connection declined".into());
    };
    let ticket = resume_token.map(Zeroizing::new);
    if status == AuthStatus::RateLimited {
        return Err(format!("Rate limited: {}s", retry_after_secs.unwrap_or(60)));
    }
    if status != AuthStatus::Accepted {
        return Err(match reason.as_deref() {
            Some(APPROVAL_TIMED_OUT) => "Approval timed out",
            _ => "Connection declined",
        }
        .into());
    }
    let remote = session_id
        .filter(|v| !v.is_empty() && v.len() <= 256)
        .ok_or("Invalid session")?;
    if ticket.is_some() && !negotiated.iter().any(|v| v == EXT_SESSION_RESUME) {
        return Err("Unexpected resume credential".into());
    }
    if ticket.as_ref().is_some_and(|t| {
        t.len() != 43
            || !t
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    }) {
        return Err("Invalid resume credential".into());
    }
    Ok((remote, ticket, HostView::parse(reason.as_deref())))
}

async fn dispatch_viewer_message(
    app: &AppHandle,
    id: &str,
    message: WireMessage,
) -> R<Option<WireMessage>> {
    let state = app.state::<AppState>();
    let allowed = match &message {
        WireMessage::RememberDevice { digest } => {
            // Enrollment can wait through a sign-in or behind a clipboard upload.
            // Check the peer before committing consent, not when the offer arrived.
            let state = state.inner();
            crate::device_access::dispatch(state, id, digest, |peer| async move {
                let link = PeerLink::capture(state, id)?;
                refresh_viewer_peer(
                    app,
                    peer,
                    ViewerProof::Existing(&link),
                    ViewerRefresh::Interim,
                )
                .await?;
                Ok(())
            })
            .await?
        }
        WireMessage::WindowMove { request } => {
            let mut inner = state.lock()?;
            crate::window_move::dispatch(inner.session(id)?, request)
        }
        _ => false,
    };
    Ok(allowed.then_some(message))
}

pub(super) async fn supervise(
    app: AppHandle,
    id: String,
    mut link: ViewerLink,
    capabilities: Vec<Capability>,
    local_id: Option<String>,
    mut stopped: oneshot::Receiver<()>,
) {
    let reason = loop {
        let ViewerLink {
            stream,
            rx,
            motion,
            clip_rx,
            verified,
            ticket,
            tagged,
            mut requested,
        } = link;
        let (mut reader, writer) = tokio::io::split(stream);
        let mut writer = ViewerWriter::new(writer);
        let probes = Mutex::default();
        let result = tokio::select! {
            biased;
            _=&mut stopped=> {
                writer.close().await;
                crate::commands::finish(&app,&id);
                return;
            }
            Ok(())=&mut requested=>Err(crate::viewer::SUBSCRIPTION_TIMEOUT.into()),
            r=reverify(&app,&id,verified)=>r,
            r=retry_keyframes(&app,&id)=>r,
            r=viewer_read(&app,&id,&mut reader,tagged,&probes)=>r,
            r=viewer_write_tracked(
                rx, motion, clip_rx, &mut writer,
                |message| dispatch_viewer_message(&app, &id, message),
                clipboard::QueuedFrame::into_outgoing, &probes,
            )=>r,
            _=async {
                let _=clipboard::watch(&app,&id,false).await;
                std::future::pending::<()>().await
            }=>unreachable!(),
        };
        let retryable = result.as_ref().err().is_some_and(|error| transient(error));
        if !retryable {
            writer.close().await;
            break result.err();
        }
        // Never append Disconnect to a partially written frame on a broken socket.
        drop((reader, writer));
        // The socket must outlive the cancellable future borrowing it.
        let mut socket = None;
        let result = wait_for_recovery(
            &mut stopped,
            retry(
                &app,
                &id,
                &capabilities,
                local_id.as_deref(),
                ticket,
                &mut socket,
            ),
        )
        .await;
        match finish_recovery(result, socket).await {
            Some(Ok(fresh)) => link = fresh,
            Some(Err(error)) => break Some(error),
            None => {
                crate::commands::finish(&app, &id);
                return;
            }
        }
    };
    // A policy edit can also stop the viewer while the terminal write or
    // recovery is finishing. Never leave its window open on the last frame.
    let revoked = matches!(
        reason.as_deref(),
        Some(
            crate::device_access::TAG_NOT_ALLOWED
                | crate::device_access::TAG_POLICY_UNAVAILABLE
                | crate::host::bridge::SERVICE_OUTDATED
        )
    );
    if revoked
        || (pause(&app, &id, 0, reason.as_deref()).is_ok()
            && (!matches!(stopped.try_recv(), Err(oneshot::error::TryRecvError::Empty))
                || !has_windows(&app, &id)))
    {
        crate::commands::finish(&app, &id);
    }
}

async fn wait_for_recovery<T>(
    stopped: &mut oneshot::Receiver<()>,
    work: impl Future<Output = R<T>>,
) -> Option<R<T>> {
    tokio::select! {
        biased;
        _ = stopped => None,
        result = timeout(RETRY_BUDGET, work) => Some(result.unwrap_or_else(|_| Err("Reconnect attempts exhausted".into()))),
    }
}

// At this point the retry future has dropped its mutable borrow. Only an
// explicit stop may send Disconnect on the authenticated restoration socket.
async fn finish_recovery<T, S: AsyncWrite + Unpin>(
    result: Option<R<T>>,
    socket: Option<S>,
) -> Option<R<T>> {
    if let Some(mut stream) = socket.filter(|_| result.is_none()) {
        shutdown(&mut stream).await;
    }
    result
}

fn has_windows(app: &AppHandle, id: &str) -> bool {
    app.state::<AppState>()
        .lock()
        .is_ok_and(|s| s.viewer(id).is_ok_and(|v| !v.window_monitors.is_empty()))
}

fn can_recover_windows(app: &AppHandle, id: &str) -> bool {
    app.state::<AppState>()
        .lock()
        .is_ok_and(|s| s.viewer(id).is_ok_and(Session::has_live_or_pending_window))
}

fn disconnect_hint(error: &str) -> Option<&'static str> {
    match error {
        HOST_BACK => Some("reconnect.hostBack"),
        PIN_REQUIRED => Some("auth.pinRequired"),
        crate::device_access::REAUTHENTICATE => Some("auth.rememberExpired"),
        HOST_DISABLED => Some("host.disabled"),
        NO_AUTH_MODES => Some("auth.noModes"),
        SIGN_IN_DATA => Some("auth.dataUnavailable"),
        "Connection declined" | "Host already connected" => Some("reconnect.declined"),
        "Peer identity changed" => Some("reconnect.peerChanged"),
        e if e.starts_with("[td:tofu.mismatch]")
            || e.starts_with("Host fingerprint was revoked") =>
        {
            Some("tofu.mismatch")
        }
        e if e.starts_with("[td:desktop.captureUnavailable]") => Some("desktop.captureUnavailable"),
        e if e.starts_with("[td:desktop.") => Some("desktop.unavailable"),
        e if e.starts_with("[td:peer.outboundLocked]") => Some("peer.outboundLocked"),
        _ => None,
    }
}

fn pause(app: &AppHandle, id: &str, attempt: u8, reason: Option<&str>) -> R<()> {
    let state = app.state::<AppState>();
    let info = {
        let mut inner = state.lock()?;
        let s = inner.session(id)?;
        s.reset_viewer_link();
        s.suspend_viewer(attempt);
        s.info.reconnect_reason = reason.and_then(disconnect_hint).map(str::to_owned);
        s.info.clone()
    };
    display::reset_host_cursor_state(app, id);
    if attempt <= 1 {
        state.transfers.stop_session(id);
    }
    session_changed(app, &info);
    Ok(())
}

fn retryable_resume_error(error: &str, can_retry: bool, can_recover_auth: bool) -> bool {
    // The host may still be detecting the loss of our previous socket or
    // finishing curtain teardown. Retry busy-host before auth for both
    // SessionResume and RememberedDevice recovery.
    can_retry && (transient(error) || (can_recover_auth && error == "Host already connected"))
}

struct Recovery<'a> {
    caps: &'a [Capability],
    local_id: Option<&'a str>,
    remote_id: String,
    ticket: Option<Ticket>,
    // Distinguish a legacy connection without a ticket from an interrupted
    // credential exchange. Never replay a credential after a partial write.
    authenticating: bool,
    view_only_limit: bool,
    // The mode reported by the host in the latest credential exchange.
    host_view: Option<HostView>,
    can_remember_device: bool,
}

async fn retry(
    app: &AppHandle,
    id: &str,
    caps: &[Capability],
    local_id: Option<&str>,
    ticket: Option<Ticket>,
    socket: &mut Option<TailnetTlsStream>,
) -> R<ViewerLink> {
    let deadline = Instant::now() + RETRY_BUDGET;
    let mut recovery = {
        let state = app.state::<AppState>();
        let inner = state.lock()?;
        let s = inner.viewer(id)?;
        Recovery {
            caps,
            local_id,
            remote_id: s.remote_id.clone(),
            ticket,
            authenticating: false,
            view_only_limit: s.remember.view_only,
            host_view: None,
            can_remember_device: local_id.is_some()
                && !s.info.privacy_paused
                && s.info.capabilities.iter().any(|c| c == EXT_REMEMBER_DEVICE),
        }
    };
    for (index, delay) in retry_delays().enumerate() {
        pause(app, id, index as u8 + 1, None)?;
        if !can_recover_windows(app, id) {
            return Err("No viewer windows".into());
        }
        sleep(delay).await;
        if !can_recover_windows(app, id) {
            return Err("No viewer windows".into());
        }
        let result = resume(app, id, &mut recovery, socket).await;
        // Never retain a failed attempt through the next backoff.
        socket.take();
        match result {
            Ok(fresh) => return Ok(fresh),
            Err(error) if !recovery.can_retry(&error) => {
                // Once transmitted, this credential cannot be presented again.
                return Err(if recovery.authenticating && transient(&error) {
                    "Resume request interrupted".into()
                } else {
                    error
                });
            }
            _ => continue,
        }
    }
    sleep_until(deadline).await;
    Err("Reconnect attempts exhausted".into())
}

// Only an explicit terminal failure should relinquish the host's grace slot.
// Dropping this future (including during a partial write) just closes the stream.
async fn finish_restore<S: AsyncWrite + Unpin, T>(
    stream: &mut S,
    result: Result<R<T>, tokio::time::error::Elapsed>,
) -> R<T> {
    let result = result.map_err(|_| crate::viewer::SUBSCRIPTION_TIMEOUT)?;
    if result.as_ref().is_err_and(|error| !transient(error)) {
        shutdown(stream).await;
    }
    result
}

// Capture IDs can be retired or reassigned while the transport is down. Only
// bind a previous window to a monitor with an unambiguous match on both sides.
fn restored_monitors(
    previous: &[MonitorInfo],
    fresh: &[MonitorInfo],
    prior_ids: &[u32],
) -> Vec<(u32, u32)> {
    fn origin(screens: &[MonitorInfo]) -> (i64, i64) {
        (
            screens
                .iter()
                .map(|m| i64::from(m.origin_x))
                .min()
                .unwrap_or_default(),
            screens
                .iter()
                .map(|m| i64::from(m.origin_y))
                .min()
                .unwrap_or_default(),
        )
    }
    fn geometry(m: &MonitorInfo, base: (i64, i64)) -> (bool, u32, u32, i64, i64) {
        (
            m.is_virtual,
            m.width,
            m.height,
            i64::from(m.origin_x) - base.0,
            i64::from(m.origin_y) - base.1,
        )
    }
    fn unique(
        screens: &[MonitorInfo],
        matches: impl Fn(&MonitorInfo) -> bool,
    ) -> Option<&MonitorInfo> {
        let mut hits = screens.iter().filter(|m| matches(m));
        let hit = hits.next()?;
        hits.next().is_none().then_some(hit)
    }
    fn display_number(m: &MonitorInfo) -> Option<i64> {
        m.name
            .rsplit('\\')
            .next()?
            .strip_prefix("DISPLAY")?
            .parse::<u32>()
            .ok()
            .map(i64::from)
    }
    let before = origin(previous);
    let after = origin(fresh);
    let names_kept = previous
        .iter()
        .all(|m| fresh.iter().any(|p| p.name == m.name));
    let only_removed = fresh
        .iter()
        .all(|m| previous.iter().any(|p| p.name == m.name));
    // Replacing one end of a row can shift its origin while named screens stay put.
    let stationary_named = !(names_kept && only_removed)
        && before != after
        && previous.iter().any(|old| {
            unique(previous, |p| p.name == old.name).is_some()
                && unique(fresh, |p| p.name == old.name)
                    .is_some_and(|cur| geometry(cur, (0, 0)) == geometry(old, (0, 0)))
        });
    let geometry_bijection = !stationary_named
        && previous.len() == fresh.len()
        && previous.iter().all(|m| {
            let key = geometry(m, before);
            unique(previous, |p| geometry(p, before) == key).is_some()
                && unique(fresh, |p| geometry(p, after) == key).is_some()
        });
    let (a, b) = if geometry_bijection {
        (before, after)
    } else {
        ((0, 0), (0, 0))
    };
    // A replacement at the same coordinates is not a desktop renumbering.
    // Overlapping Windows names are safe by slot only for a uniform DISPLAYn shift.
    let slot = |old: &MonitorInfo| {
        let key = geometry(old, a);
        unique(fresh, |m| geometry(m, b) == key)
    };
    let mut shift = None;
    let renumbered = geometry_bijection
        && previous.len() > 1
        && (!previous.iter().any(|old| {
            unique(previous, |m| m.name == old.name).is_some()
                && fresh.iter().any(|m| m.name == old.name)
        }) || previous.iter().all(|old| {
            let Some((from, to)) = display_number(old).zip(slot(old).and_then(display_number))
            else {
                return false;
            };
            from != to && *shift.get_or_insert(to - from) == to - from
        }));

    prior_ids
        .iter()
        .filter_map(|&id| {
            let old = previous.iter().find(|m| m.id == id)?;
            if renumbered {
                return Some((id, slot(old)?.id));
            }
            let same_output = |m: &MonitorInfo| {
                m.name == old.name
                    && m.is_virtual == old.is_virtual
                    && m.width == old.width
                    && m.height == old.height
            };
            // Removing the primary can move the last screen out of its old
            // slot entirely. Follow a unique surviving name, never its old ID.
            if (names_kept || only_removed) && unique(previous, |m| m.name == old.name).is_some() {
                if let Some(moved) = unique(fresh, |m| m.name == old.name) {
                    return same_output(moved).then_some((id, moved.id));
                }
            }
            // With fewer identical siblings even an exact old coordinate
            // could now be the next screen in a row translated by Windows.
            let copies = |list: &[MonitorInfo]| list.iter().filter(|m| same_output(m)).count();
            if copies(previous) > copies(fresh) {
                return None;
            }
            let key = geometry(old, a);
            let matched = [true, false].into_iter().find_map(|strict| {
                let matches = |m: &MonitorInfo, base| {
                    m.name == old.name
                        && geometry(m, base) == key
                        && (!strict || m.dpi_scale_percent == old.dpi_scale_percent)
                };
                unique(previous, |m| matches(m, a))?;
                unique(fresh, |m| matches(m, b))
            })?;
            Some((id, matched.id))
        })
        .collect()
}

async fn verify_pin(path: &std::path::Path, expected: &str) -> R<()> {
    verify_pin_with(path, expected, storage::remember).await
}

async fn verify_pin_with<T: Send + 'static>(
    path: &std::path::Path,
    expected: &str,
    check: impl FnOnce(&std::path::Path, &str, bool) -> R<T> + Send + 'static,
) -> R<T> {
    let path = path.to_owned();
    let expected = expected.to_owned();
    tokio::task::spawn_blocking(move || check(&path, &expected, false))
        .await
        .map_err(|_| "Fingerprint check stopped")?
}

struct Authenticated {
    stream: TailnetTlsStream,
    verified: VerifiedPeer,
    activation: ViewerRefresh,
    old: SessionInfoDto,
    fresh: SessionInfoDto,
    path: std::path::PathBuf,
    expected: String,
}

async fn authenticate(
    app: &AppHandle,
    link: &PeerLink<'_>,
    recovery: &mut Recovery<'_>,
) -> R<Authenticated> {
    let state = link.state;
    let proof = ViewerProof::Existing(link);
    let (prior, (address, expected), old) = {
        let mut inner = state.lock()?;
        let s = link.session_evidence(&mut inner)?;
        (
            s.peer.clone().ok_or("Missing peer")?,
            s.endpoint.clone().ok_or("Missing endpoint")?,
            s.info.clone(),
        )
    };
    check_outbound_unlocked(state, &prior.peer_id)?;
    if address.ip() != prior.tailscale_ip {
        return Err("Peer identity changed".into());
    }
    let path = storage::pin_path(&storage::directory(app)?, &prior);
    verify_pin(&path, &expected).await?;
    let bind = |p: &mut VerifiedPeer| proof.bind(p);
    let prior = refresh_viewer_peer(app, prior, proof, ViewerRefresh::Interim).await?;
    let (mut stream, verified) =
        match TailnetTlsClient::connect_verified(address, Some(expected.clone())).await {
            Ok(s) => s,
            Err(TailnetError::Tls(e)) if e.contains("certificate fingerprint mismatch") => {
                let handle = app.clone();
                // Reporting may involve a separate probe. Do not allow that probe to
                // time out the attempt and accidentally retry a known pin mismatch.
                tokio::task::spawn_blocking(move || {
                    let _ = storage::report_mismatch(&handle, &path, address, &prior, &expected);
                });
                return Err("[td:tofu.mismatch] TLS fingerprint mismatch".into());
            }
            Err(TailnetError::Tls(_)) => return Err(CONNECTION_CLOSED.into()),
            Err(error) => return proof.lookup(&prior, Err(verification_error(&prior, error))),
        };
    verify_binding(&prior, &verified)?;
    let activation = ViewerRefresh::from_tls(&verified);
    let verified = require_bound_peer(app, verified, bind).await?;
    let (fresh, verified) = recovery
        .exchange(&mut stream, &old, &verified, &path, &expected, || async {
            let (current, local) =
                proof.lookup(&verified, refresh_peer_with_local_id(&verified).await)?;
            let current = require_bound_peer(app, current, bind).await?;
            check_outbound_unlocked(state, &current.peer_id)?;
            Ok((current, local))
        })
        .await?;
    Ok(Authenticated {
        stream,
        verified,
        activation,
        old,
        fresh,
        path,
        expected,
    })
}

impl Recovery<'_> {
    fn can_retry(&self, error: &str) -> bool {
        let can_retry = !self.authenticating;
        let can_recover_auth = self.ticket.is_some() || self.can_remember_device;
        retryable_resume_error(error, can_retry, can_recover_auth && can_retry)
    }

    fn mode(&self, modes: &[AuthMode], desktop: DesktopKind, paused: bool) -> R<AuthMode> {
        if modes == [AuthMode::UnattendedPin] {
            return Err(PIN_REQUIRED.into());
        }
        if desktop != DesktopKind::Default {
            return Err(HOST_BACK.into());
        }
        // Never fall through from a failed resume to a second auth method.
        if modes.contains(&AuthMode::SessionResume) {
            return self
                .ticket
                .as_ref()
                .map(|_| AuthMode::SessionResume)
                .ok_or_else(|| HOST_BACK.into());
        }
        // Only a real resume can preserve a host-initiated privacy pause.
        if !paused && modes.contains(&AuthMode::RememberedDevice) {
            return Ok(AuthMode::RememberedDevice);
        }
        Err(HOST_BACK.into())
    }

    fn rotate(&mut self, response: WireMessage, offered: &[String], mode: AuthMode) -> R<()> {
        let (remote, ticket, host_view) = accepted(response, offered)?;
        if mode == AuthMode::SessionResume && remote != self.remote_id {
            return Err("Host session changed".into());
        }
        // A service restart creates a new remote session. Keep its ID and token
        // together even if restoring the window layout needs another attempt.
        self.ticket = Some(ticket.ok_or("Missing rotated credential")?);
        self.remote_id = remote;
        self.host_view = host_view;
        self.authenticating = false;
        Ok(())
    }

    async fn exchange<F: Future<Output = R<(VerifiedPeer, Option<String>)>>>(
        &mut self,
        stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
        old: &SessionInfoDto,
        verified: &VerifiedPeer,
        path: &std::path::Path,
        expected: &str,
        verify_peer: impl FnOnce() -> F,
    ) -> R<(SessionInfoDto, VerifiedPeer)> {
        let view_only = old.view_only || self.view_only_limit;
        let mut capabilities = self.caps.to_vec();
        capabilities.retain(|c| *c != Capability::ViewOnly);
        if view_only {
            capabilities.push(Capability::ViewOnly);
        }
        let (extensions, extra_extensions) = split_extensions(&old.capabilities);
        write(
            stream,
            WireMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                client_name: tailnet_desk_service::reconnect_client_name(&self.remote_id),
                peer_id: String::new(),
                capabilities,
                extensions: extensions.clone(),
                extra_extensions: extra_extensions.clone(),
            },
        )
        .await?;
        let WireMessage::HelloAck {
            protocol_version,
            host_fingerprint_sha256,
            auth_modes,
            active_desktop,
            monitors,
            extensions: offered,
            extra_extensions: extra,
            ..
        } = handshake_response(auth_read(stream).await?)?
        else {
            return Err("Resume hello rejected".into());
        };
        if expected != host_fingerprint_sha256 {
            return Err("[td:tofu.mismatch] Host fingerprint changed".into());
        }
        if protocol_version != PROTOCOL_VERSION {
            return Err("Resume binding changed".into());
        }
        let mode = self.mode(&auth_modes, active_desktop, old.privacy_paused)?;
        // Require the same control/security extensions and allow only media
        // shrinkage, even when the new worker requires device authentication.
        if !is_resume_extensions_compatible(&extensions, &extra_extensions, &offered, &extra)
            || !offered.iter().any(|c| c == EXT_SESSION_RESUME)
        {
            return Err("Resume binding changed".into());
        }
        let mut fresh = info(
            old.session_id.clone(),
            verified,
            monitors,
            active_desktop,
            view_only,
            old.quality,
        )?;
        if mode == AuthMode::RememberedDevice
            && (!extra.iter().any(|e| e == EXT_REMEMBER_DEVICE) || self.local_id.is_none())
        {
            return Err(HOST_BACK.into());
        }
        // Tickets and remembered proofs alike must pass the current peer
        // policy after HelloAck. A device proof also binds the local identity
        // from that exact Tailscale status snapshot.
        let (peer, local) = verify_peer().await?;
        verify_binding(verified, &peer)?;
        let proof = if mode == AuthMode::RememberedDevice {
            if local.as_deref() != self.local_id {
                return Err("Peer identity changed".into());
            }
            let (proof, restricted) = crate::device_access::proof(
                path,
                &peer,
                self.local_id,
                expected,
                view_only,
                now_unix()?,
            )?;
            self.view_only_limit |= restricted || view_only;
            Some(proof)
        } else {
            None
        };
        verify_pin(path, expected).await?;
        // The attempt can time out at any await. Spend the ticket only when the
        // request that carries it is the next thing to happen.
        let ticket = self.ticket.take();
        let mut secret = proof.or(ticket).ok_or(HOST_BACK)?;
        self.authenticating = true;
        write(
            stream,
            WireMessage::AuthRequest {
                mode,
                pin_or_token: Some(std::mem::take(&mut *secret)),
                requester_label: String::new(),
                // Recovery proves a ticket or a device grant, never a typed factor.
                otp_code: None,
            },
        )
        .await?;
        self.rotate(auth_read(stream).await?, &offered, mode)?;
        if let Some(view) = self.host_view {
            view.restrict(&mut fresh.view_only, &mut self.view_only_limit);
        }
        fresh.capabilities = old
            .capabilities
            .iter()
            .filter(|cap| offered.contains(cap) || extra.contains(cap))
            .cloned()
            .collect();
        fresh.ghost_pointer_enabled = ghost_pointer_negotiated(&fresh.capabilities);
        Ok((fresh, peer))
    }
}

struct RestoredDisplay {
    restored: Vec<(u32, u32)>,
    ids: Vec<u32>,
    staged: Session,
    tagged: MultiMonitorChunkAssembler,
}

fn restore_ids(old: &SessionInfoDto, fresh: &SessionInfoDto, prior_ids: &[u32]) -> R<Vec<u32>> {
    let restored = restored_monitors(&old.monitors, &fresh.monitors, prior_ids);
    let mut ids: Vec<_> = restored.into_iter().map(|(_, id)| id).collect();
    if ids.len() != prior_ids.len() && !fresh.capabilities.iter().any(|e| e == EXT_VIRTUAL_DISPLAY)
    {
        return Err("Monitor layout unavailable".into());
    }
    // An unmatched window has no identity. Use a single safe default shell
    // instead of assigning arbitrary new outputs to the old tiles.
    if ids.is_empty() && !fresh.monitors.is_empty() {
        ids.push(fresh.active_monitor_id);
    }
    Ok(ids)
}

async fn send_media(
    stream: &mut (impl AsyncWrite + Unpin),
    old: &SessionInfoDto,
    hevc: bool,
) -> R<()> {
    write(
        stream,
        WireMessage::SessionControl(ControlCommand::SetQuality {
            profile: old.quality,
            target_fps: old.target_fps,
        }),
    )
    .await?;
    if let Some(replay) = crate::state::codec::resumed_codec(old, hevc).replay {
        write(stream, replay).await?;
    }
    Ok(())
}

async fn send_subscription(
    stream: &mut (impl AsyncWrite + Unpin),
    ids: &[u32],
    staged: &mut Session,
) -> R<()> {
    write(
        stream,
        WireMessage::SessionControl(ControlCommand::SetActiveMonitors {
            monitor_ids: ids.to_vec(),
        }),
    )
    .await?;
    staged.record_subscription();
    Ok(())
}

async fn restore_display(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    old: &SessionInfoDto,
    fresh: SessionInfoDto,
    prior_ids: &[u32],
) -> R<RestoredDisplay> {
    let mut ids = restore_ids(old, &fresh, prior_ids)?;
    let hevc = hevc_negotiated(&fresh.capabilities);
    let codec = crate::state::codec::resumed_codec(old, hevc);
    let mut staged = Session::new(fresh, None, oneshot::channel().0);
    staged.info.video_codec_preference = codec.preference;
    staged.info.hevc_locked = codec.hevc_locked;
    // With no subscription ACK the normal reader owns the first privacy notice.
    if !staged.multi() || ids.is_empty() {
        staged.info.privacy_paused = old.privacy_paused;
    }
    let desktop_state = staged
        .info
        .capabilities
        .iter()
        .any(|c| c == EXT_DESKTOP_STATE);
    if !desktop_state || !staged.multi() || ids.is_empty() {
        send_media(stream, old, hevc).await?;
    }
    let mut tagged = tagged_assembler(hevc);
    if !ids.is_empty() {
        if staged.multi() {
            if !desktop_state {
                send_subscription(stream, &ids, &mut staged).await?;
            }
            // Retained tagged video can span the subscription boundary.
            ids = await_subscription(
                stream,
                &ids,
                &mut tagged,
                &mut staged,
                Some((old, prior_ids)),
            )
            .await?;
            if !ids.contains(&staged.info.active_monitor_id) {
                tagged.remove_monitor(staged.info.active_monitor_id);
            }
        } else {
            write(
                stream,
                WireMessage::SessionControl(ControlCommand::SelectMonitor { monitor_id: ids[0] }),
            )
            .await?;
        }
        write(
            stream,
            WireMessage::SessionControl(ControlCommand::RequestKeyframe),
        )
        .await?;
    }
    // Discard grants from the staged channel. With a single stream or no
    // screens, the regular reader still owns the very first announcement.
    use crate::clipboard::Screen;
    staged.clipboard_screen = match staged.clipboard_screen {
        screen @ Screen::PrivacyOnly(_) => screen,
        Screen::Initial(_) if staged.display_epoch == 0 && !staged.first_video_received => {
            Screen::default()
        }
        _ => Screen::Announced,
    };
    let restored = restored_monitors(&old.monitors, &staged.info.monitors, prior_ids);
    Ok(RestoredDisplay {
        restored,
        ids,
        staged,
        tagged,
    })
}

fn restore_still_valid(current: &[u32], prior: &[u32], staged: &Session, ids: &[u32]) -> bool {
    current == prior && (ids.is_empty() || staged.validate_ids(ids).is_ok())
}

fn restore_windows(s: &mut Session, restored: &[(u32, u32)], ids: &[u32]) -> Vec<String> {
    // Remove unmatched tiles before reconciling, including when a new
    // capture ID happens to equal the one a disconnected window used.
    for tiles in s.window_monitors.values_mut() {
        tiles.retain_mut(|id| {
            let Some(&(_, new)) = restored.iter().find(|(old, _)| *old == *id) else {
                return false;
            };
            *id = new;
            true
        });
    }
    crate::viewer::reconcile_layout(s, ids)
}

async fn resume(
    app: &AppHandle,
    id: &str,
    recovery: &mut Recovery<'_>,
    socket: &mut Option<TailnetTlsStream>,
) -> R<ViewerLink> {
    let state = app.state::<AppState>();
    let link = PeerLink::capture(&state, id)?;
    let Authenticated {
        stream,
        verified,
        activation,
        old,
        fresh,
        path,
        expected,
    } = timeout(AUTH_BUDGET, authenticate(app, &link, recovery))
        .await
        .map_err(|_| CONNECTION_CLOSED)??;

    let stream = socket.insert(stream);
    let prior_ids = state.lock()?.viewer(id)?.info.open_monitor_ids.clone();
    let restoration = timeout(RESTORE_BUDGET, async {
        let display = restore_display(stream, &old, fresh, &prior_ids).await?;
        verify_pin(&path, &expected).await?;
        let verified =
            refresh_viewer_peer(app, verified, ViewerProof::Existing(&link), activation).await?;
        Ok((display, verified))
    })
    .await;
    let (display, verified) = finish_restore(stream, restoration).await?;
    let RestoredDisplay {
        restored,
        ids,
        staged,
        tagged,
    } = display;
    let (tx, rx) = mpsc::channel(VIEWER_QUEUE_CAPACITY);
    let (clip_tx, clip_rx) = clipboard::channel();
    let (request, requested) = oneshot::channel();
    let (updated, closed, motion) = {
        let mut inner = state.lock()?;
        let s = link.session_evidence(&mut inner)?;
        if s.info.state != "reconnecting"
            || !s.has_live_or_pending_window()
            || s.peer.as_ref() != Some(&verified)
        {
            return Err("Session ended".into());
        }
        if !restore_still_valid(&s.info.open_monitor_ids, &prior_ids, &staged, &ids) {
            // The local or remote layout changed. Preserve the freshly rotated
            // credential and retry the remaining layout without Disconnect.
            return Err(CONNECTION_CLOSED.into());
        }
        s.info.privacy_paused = staged.info.privacy_paused;
        s.info.view_only = staged.info.view_only;
        s.control_requested = false;
        s.view_probe = false;
        s.remember.view_only |= recovery.view_only_limit;
        s.remote_id.clone_from(&recovery.remote_id);
        s.info.host_curtain_active = staged.info.host_curtain_active;
        s.info.can_host_curtain = staged.info.can_host_curtain;
        s.info.host_curtain_reason = staged.info.host_curtain_reason;
        s.info.monitors = staged.info.monitors;
        s.info.active_desktop = staged.info.active_desktop;
        s.info.display_state = staged.info.display_state;
        s.info.uipi_blocked = staged.info.uipi_blocked;
        s.info.managed_virtual_ids = staged.info.managed_virtual_ids;
        s.info.can_add_virtual_display = staged.info.can_add_virtual_display;
        s.info.vdd_unavailable_reason = staged.info.vdd_unavailable_reason;
        s.winlogon_control = staged.winlogon_control;
        s.info.can_remove_virtual_display = staged.info.can_remove_virtual_display;
        // Only media extensions can differ (shrink) after a compatible resume.
        s.info.capabilities = staged.info.capabilities.clone();
        s.info.video_codec_preference = staged.info.video_codec_preference;
        s.info.hevc_locked = staged.info.hevc_locked;
        s.display_epoch = staged.display_epoch;
        s.first_video_received = staged.first_video_received;
        s.display_acked_epoch = staged.display_acked_epoch;
        s.clipboard_screen = staged.clipboard_screen;
        s.subscription_times = staged.subscription_times;
        s.desktop_held.set(staged.desktop_held.get());
        s.reset_display();
        s.clear_stale_monitor_replies();
        let closed = restore_windows(s, &restored, &ids);
        if s.info.privacy_paused && !ids.is_empty() {
            s.restore_subscription = true;
            s.subscribed = staged.subscribed;
        }
        s.sender = Some(tx);
        s.clipboard = Some(clip_tx);
        s.request_reconnect = Some(request);
        s.info.state = "connected".into();
        s.info.reconnect_attempt = 0;
        s.info.reconnect_reason = None;
        if recovery.host_view.is_none() {
            s.probe_control()?;
        }
        // The fresh stream received the requested rate during restoration. Apply
        // the current window state now, even if no further desktop ACK is due.
        s.resume_quality(false);
        s.notify_display();
        (s.info.clone(), closed, s.motion.clone())
    };
    display::reset_host_cursor_state(app, id);
    for label in closed {
        crate::viewer::destroy(app, &label);
    }
    session_changed(app, &updated);
    if updated.privacy_paused || old.privacy_paused {
        display::emit_privacy(app, id, updated.privacy_paused, staged.display_epoch);
    }
    if updated.can_host_curtain || updated.host_curtain_reason.is_some() {
        display::emit_viewers(
            app,
            id,
            "tailnet://host-curtain-changed",
            crate::display::HostCurtainStateDto {
                session_id: id.into(),
                active: updated.host_curtain_active,
                allowed: updated.can_host_curtain,
                reason: updated.host_curtain_reason.clone(),
            },
        );
    }
    // Last, because the windows ignore pointer states until they are connected.
    display::emit_restored_cursors(app, id, staged.restored_cursors)?;
    Ok(ViewerLink {
        stream: socket.take().ok_or(CONNECTION_CLOSED)?,
        rx,
        motion,
        clip_rx,
        verified,
        tagged,
        ticket: recovery.ticket.take(),
        requested,
    })
}

async fn await_subscription(
    reader: &mut (impl AsyncRead + AsyncWrite + Unpin),
    ids: &[u32],
    tagged: &mut MultiMonitorChunkAssembler,
    staged: &mut Session,
    restore: Option<(&SessionInfoDto, &[u32])>,
) -> R<Vec<u32>> {
    let mut ids = ids.to_vec();
    let mut privacy_epoch = staged.display_epoch;
    let mut media_epoch = None;
    let mut media_replays = 0;
    let mut sent_ids = ids.clone();
    let mut retired = Vec::new();
    const MAX_REPLAYS: u8 = 3;
    let desktop_state = staged
        .info
        .capabilities
        .iter()
        .any(|c| c == EXT_DESKTOP_STATE);
    // Desktop-aware restores send their first selection only after AckState.
    let deferred = restore.is_some() && desktop_state;
    let mut pending = deferred;
    let mut acknowledged = None;
    let mut replayed_epoch = None;
    let mut replays = 0;
    // Requests made again without a new epoch in between.
    let mut repeats = 0;
    loop {
        let Some(bytes) =
            viewer_packet(reader, MAX_FRAME_PAYLOAD_BYTES, Some(staged.multi())).await?
        else {
            continue;
        };
        if bytes[6] == FrameKind::Video as u8 {
            match tagged.push_wire_frame(&bytes) {
                Ok(Some(_)) => staged.first_video_received = true,
                Ok(None) => {}
                Err(error)
                    if error.is_video_allocation_failure()
                        && tagged.take_dropped_frame().is_some() =>
                {
                    // No pictures are queued while staging. restore_display
                    // requests a new keyframe after the subscription ACK.
                    tailnet_desk_capture::memory::allocation_failed();
                }
                Err(_) => return Err("Invalid recovery frame".into()),
            }
            continue;
        }
        if bytes[6] == FrameKind::Clipboard as u8 {
            continue;
        }
        let message = decode_wire_message(&bytes)
            .map_err(|_| "Invalid resume response")?
            .0;
        if let Some(result) = host_termination(&message) {
            result?;
            return Err("Session ended".into());
        }
        match message {
            WireMessage::HostCursorState {
                monitor_id,
                baked_in_video,
                shape,
            } if staged
                .info
                .capabilities
                .iter()
                .any(|c| c == EXT_HOST_CURSOR_STATE) =>
            {
                // The host sends only changes, so this one will not come again.
                if staged.info.monitors.iter().any(|m| m.id == monitor_id) {
                    let state = (baked_in_video, shape);
                    staged.restored_cursors.insert(monitor_id, state);
                }
                continue;
            }
            WireMessage::Pong { .. } => continue,
            // The first screen may recover, and another one is about to be selected.
            WireMessage::Error {
                code: ErrorCode::Internal,
                ref message,
            } if message == PICTURE_STALLED => continue,
            WireMessage::HostCurtainState {
                active,
                allowed,
                reason,
                ..
            } => {
                display::curtain(staged, active, allowed, reason)?;
            }
            WireMessage::HostPrivacyState { paused, epoch } => {
                let Some(epoch) =
                    display::apply_privacy(staged, paused, epoch, &mut privacy_epoch)?
                else {
                    continue;
                };
                staged.restored_cursors.clear();
                if paused {
                    // Paused hosts intentionally discard SetActiveMonitors. Commit the
                    // authenticated socket now and replay after the shield is lifted.
                    *tagged = tagged_assembler(staged.hevc_negotiated());
                    if epoch > staged.display_epoch {
                        staged.clipboard_screen = crate::clipboard::Screen::PrivacyOnly(epoch);
                        staged.display_epoch = epoch;
                    }
                    return Ok(ids);
                }
            }
            msg @ (WireMessage::DesktopStateChanged { .. }
            | WireMessage::MonitorLayoutChanged { .. }
            | WireMessage::StateBarrier { .. }) => {
                let layout = matches!(msg, WireMessage::MonitorLayoutChanged { .. });
                if let Some(update) = display::transition(staged, msg)? {
                    if update.reset || staged.desktop_held.get() {
                        staged.restored_cursors.clear();
                    }
                    if let (true, Some((old, prior))) = (layout, restore) {
                        let latest = restore_ids(old, &staged.info, prior)?;
                        if latest != ids {
                            if latest.is_empty() || replays >= MAX_REPLAYS {
                                return Err(CONNECTION_CLOSED.into());
                            }
                            ids = latest;
                            pending = true;
                        }
                    }
                    if update.reset {
                        *tagged = tagged_assembler(staged.hevc_negotiated());
                        acknowledged = None;
                    }
                    if let Some(ack) = update.ack {
                        write(reader, ack).await?;
                        staged.display_acked_epoch = staged.display_epoch;
                        if staged.display_epoch == 0 {
                            staged.clipboard_screen = crate::clipboard::Screen::Announced;
                        }
                        acknowledged = Some(staged.display_epoch);
                        if let Some((old, _)) = restore {
                            if media_replays < MAX_REPLAYS
                                && media_epoch != acknowledged
                                && !staged.desktop_held.get()
                            {
                                send_media(reader, old, staged.hevc_negotiated()).await?;
                                media_epoch = acknowledged;
                                media_replays += 1;
                            }
                        }
                    }
                }
            }
            WireMessage::ActiveMonitors {
                cause: MonitorChangeCause::Rejected,
                code: Some(ErrorCode::Unauthorized),
                ..
            } if desktop_state && (replays < MAX_REPLAYS || repeats < MAX_REPLAYS) => {
                pending = true;
            }
            WireMessage::ActiveMonitors {
                monitor_ids,
                cause: MonitorChangeCause::Applied,
                ..
            } => {
                if deferred && replayed_epoch.is_none() {
                    return Err("Monitor restore rejected".into());
                }
                if monitor_ids == sent_ids && monitor_ids == ids {
                    return Ok(ids);
                }
                // Responses have no request ID. Ignore only known superseded selections.
                if monitor_ids != sent_ids && !retired.contains(&monitor_ids) {
                    return Err("Monitor restore rejected".into());
                }
            }
            WireMessage::ActiveMonitors {
                cause: MonitorChangeCause::Rejected,
                code: Some(ErrorCode::CaptureUnavailable),
                ..
            }
            | WireMessage::Error {
                code: ErrorCode::CaptureUnavailable,
                ..
            } => return Err(CONNECTION_CLOSED.into()),
            _ => return Err("Monitor restore rejected".into()),
        }
        // Rejections can precede or follow the barrier.
        if pending && acknowledged == Some(staged.display_epoch) && !staged.desktop_held.get() {
            if replayed_epoch == acknowledged {
                // A pause too short to be announced also refuses the request, and then
                // no new epoch follows. Give it a moment to end.
                if repeats >= MAX_REPLAYS {
                    continue;
                }
                tokio::time::sleep(Duration::from_millis(100u64 << repeats)).await;
                repeats += 1;
            } else if replays >= MAX_REPLAYS {
                return Err(CONNECTION_CLOSED.into());
            } else {
                replays += 1;
            }
            send_subscription(reader, &ids, staged).await?;
            if sent_ids != ids {
                retired.push(std::mem::replace(&mut sent_ids, ids.clone()));
            }
            replayed_epoch = acknowledged;
            pending = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_session;
    use super::*;

    pub(super) fn legacy_session() -> Session {
        let mut s = test_session();
        s.info
            .capabilities
            .retain(|c| c != EXT_DESKTOP_STATE && c != EXT_VIRTUAL_DISPLAY);
        s
    }

    fn ready() -> WireMessage {
        WireMessage::DesktopStateChanged {
            epoch: 1,
            desktop: DesktopKind::Default,
            controllable: true,
            uipi_blocked: false,
        }
    }

    fn layout(monitors: Vec<MonitorInfo>) -> WireMessage {
        layout_at(1, monitors)
    }

    fn layout_at(epoch: u64, monitors: Vec<MonitorInfo>) -> WireMessage {
        WireMessage::MonitorLayoutChanged {
            epoch,
            active_ids: vec![monitors[0].id],
            monitors,
            availability: DisplayAvailability::Ready,
            managed_ids: vec![],
            can_add_virtual: false,
            can_remove_virtual: false,
            vdd_unavailable_reason: None,
        }
    }

    fn applied(ids: &[u32]) -> WireMessage {
        WireMessage::ActiveMonitors {
            monitor_ids: ids.to_vec(),
            cause: MonitorChangeCause::Applied,
            code: None,
        }
    }

    fn rejected(code: ErrorCode) -> WireMessage {
        WireMessage::ActiveMonitors {
            monitor_ids: vec![0],
            cause: MonitorChangeCause::Rejected,
            code: Some(code),
        }
    }

    async fn restore_exchange(
        old: &SessionInfoDto,
        fresh: SessionInfoDto,
        ids: &[u32],
        messages: Vec<WireMessage>,
    ) -> (RestoredDisplay, Vec<WireMessage>) {
        let (mut host, mut viewer) = tokio::io::duplex(16384);
        for msg in messages {
            write(&mut host, msg).await.unwrap();
        }
        host.shutdown().await.unwrap();
        let display = restore_display(&mut viewer, old, fresh, ids).await.unwrap();
        drop(viewer);
        let mut sent = vec![];
        while let Ok(bytes) = packet(&mut host, 4096).await {
            sent.push(decode_wire_message(&bytes).unwrap().0);
        }
        (display, sent)
    }

    #[tokio::test]
    async fn restore_completes_on_an_unchanged_or_elevated_in_app_host() {
        let old = test_session().info;
        let elevated = WireMessage::DesktopStateChanged {
            epoch: 0,
            desktop: DesktopKind::Default,
            controllable: false,
            uipi_blocked: true,
        };
        let barrier = WireMessage::StateBarrier { epoch: 0 };
        for messages in [
            vec![barrier.clone(), applied(&[0])],
            vec![barrier.clone(), elevated.clone(), applied(&[0])],
            vec![elevated, barrier, applied(&[0])],
        ] {
            let (display, sent) = restore_exchange(&old, old.clone(), &[0], messages).await;
            assert_eq!(sent[0], WireMessage::AckState { epoch: 0 });
            assert!(sent.iter().any(|m| matches!(
                m,
                WireMessage::SessionControl(ControlCommand::SetActiveMonitors { .. })
            )));
            assert!(!display.staged.desktop_held.get());
            assert!(!crate::clipboard::awaiting_display_ack(&display.staged));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn restore_without_a_subscription_still_waits_for_the_first_clipboard_screen() {
        for headless in [true, false] {
            let mut old = test_session().info;
            if headless {
                old.monitors.clear();
            } else {
                old.capabilities
                    .retain(|cap| cap != EXT_MULTI_MONITOR_STREAM);
            }
            let ids: &[u32] = if headless { &[] } else { &[0] };
            let (mut display, _) = restore_exchange(&old, old.clone(), ids, vec![]).await;
            assert!(crate::clipboard::awaiting_display_ack(&display.staged));
            display.staged.first_video_received = true;
            assert!(!crate::clipboard::awaiting_display_ack(&display.staged));
        }
    }

    #[tokio::test]
    async fn restore_orders_subscription_after_ack_only_for_desktop_state() {
        for legacy in [true, false] {
            let old = if legacy {
                legacy_session()
            } else {
                test_session()
            }
            .info;
            let mut messages = vec![];
            if !legacy {
                messages.extend([ready(), WireMessage::StateBarrier { epoch: 1 }]);
            }
            messages.push(applied(&[0]));
            let (_, sent) = restore_exchange(&old, old.clone(), &[0], messages).await;
            let controls = if legacy {
                &sent[..]
            } else {
                assert_eq!(sent[0], WireMessage::AckState { epoch: 1 });
                &sent[1..]
            };
            assert!(matches!(controls, [
                WireMessage::SessionControl(ControlCommand::SetQuality { .. }),
                WireMessage::SessionControl(ControlCommand::SetActiveMonitors { monitor_ids }),
                WireMessage::SessionControl(ControlCommand::RequestKeyframe)
            ] if monitor_ids == &[0]));
        }
    }

    #[tokio::test]
    async fn desktop_restore_cannot_commit_an_unsolicited_pre_barrier_applied() {
        let mut old = split_info();
        old.capabilities.push(EXT_REMEMBER_DEVICE.into());
        let mut fresh = old.clone();
        for monitor in &mut fresh.monitors {
            monitor.id += 10;
        }
        fresh.active_monitor_id = 10;
        let (mut host, mut viewer) = tokio::io::duplex(4096);
        write(&mut host, applied(&[12, 11])).await.unwrap();
        host.shutdown().await.unwrap();
        let result = restore_display(&mut viewer, &old, fresh, &[2, 1]).await;
        assert_eq!(result.err().as_deref(), Some("Monitor restore rejected"));
        drop(viewer);
        assert_eq!(host.read(&mut [0]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn restore_accepts_only_negotiated_cursor_state() {
        for negotiated in [false, true] {
            let (mut host, mut viewer) = tokio::io::duplex(4096);
            let mut staged = test_session();
            if negotiated {
                staged.info.capabilities.push(EXT_HOST_CURSOR_STATE.into());
            }
            for message in [
                WireMessage::HostCursorState {
                    monitor_id: 0,
                    baked_in_video: true,
                    shape: Some(RemoteCursorShape::EwResize),
                },
                ready(),
                WireMessage::StateBarrier { epoch: 1 },
                applied(&[0]),
            ] {
                write(&mut host, message).await.unwrap();
            }
            host.shutdown().await.unwrap();
            let result = await_subscription(
                &mut viewer,
                &[0],
                &mut tagged_assembler(false),
                &mut staged,
                None,
            )
            .await;
            if negotiated {
                assert_eq!(result.unwrap(), [0]);
            } else {
                assert_eq!(result.unwrap_err(), "Monitor restore rejected");
            }
        }
    }

    #[tokio::test]
    async fn capture_unavailable_keeps_resume_ticket() {
        let (mut host, mut viewer) = tokio::io::duplex(2048);
        write(&mut host, rejected(ErrorCode::CaptureUnavailable))
            .await
            .unwrap();
        let mut staged = test_session();
        let result = await_subscription(
            &mut viewer,
            &[0],
            &mut MultiMonitorChunkAssembler::default(),
            &mut staged,
            None,
        )
        .await;
        let error = finish_restore(&mut viewer, Ok(result)).await.unwrap_err();
        assert!(recovery().can_retry(&error), "{error}");
        drop(viewer);
        assert!(packet(&mut host, 1024).await.is_err());
    }

    #[tokio::test]
    async fn resume_recomputes_ids_after_layout_change() {
        let old = test_session().info;
        let mid = old.active_monitor_id;
        let mut screens = old.monitors.clone();
        screens[0].id = 77;
        let (display, sent) = restore_exchange(
            &old,
            old.clone(),
            &[mid],
            vec![
                ready(),
                layout(screens),
                rejected(ErrorCode::Unauthorized),
                WireMessage::StateBarrier { epoch: 1 },
                applied(&[77]),
            ],
        )
        .await;
        assert_eq!(display.ids, [77]);
        assert_eq!(display.restored, [(mid, 77)]);
        assert!(matches!(sent.as_slice(), [
            WireMessage::AckState { epoch: 1 },
            WireMessage::SessionControl(ControlCommand::SetQuality { .. }),
            WireMessage::SessionControl(ControlCommand::SetActiveMonitors { monitor_ids }),
            WireMessage::SessionControl(ControlCommand::RequestKeyframe)
        ] if monitor_ids == &[77]));
    }

    #[tokio::test]
    async fn late_applied_before_remap_does_not_reject_current_request() {
        let old = test_session().info;
        let ids = [old.active_monitor_id];
        let mut screens = old.monitors.clone();
        screens[0].id = 99;
        let (display, _) = restore_exchange(
            &old,
            old.clone(),
            &ids,
            vec![
                ready(),
                layout(screens),
                WireMessage::StateBarrier { epoch: 1 },
                applied(&ids),
                applied(&[99]),
            ],
        )
        .await;
        assert_eq!(display.ids, [99]);
    }

    #[tokio::test]
    async fn media_replay_has_a_total_limit() {
        let old = test_session().info;
        let ids = [old.active_monitor_id];
        let mut messages = vec![];
        for epoch in 1..=4 {
            messages.push(WireMessage::DesktopStateChanged {
                epoch,
                desktop: DesktopKind::Default,
                controllable: true,
                uipi_blocked: false,
            });
            messages.push(WireMessage::StateBarrier { epoch });
        }
        messages.push(applied(&ids));
        let (_, sent) = restore_exchange(&old, old.clone(), &ids, messages).await;
        assert_eq!(
            sent.iter()
                .filter(|msg| matches!(
                    msg,
                    WireMessage::SessionControl(ControlCommand::SetQuality { .. })
                ))
                .count(),
            3
        );
    }

    #[tokio::test]
    async fn applied_vdd_metadata_refresh_keeps_socket() {
        let old = test_session().info;
        let ids = [old.active_monitor_id];
        let mut screens = old.monitors.clone();
        screens[0].dpi_scale_percent += 25;
        let (display, _) = restore_exchange(
            &old,
            old.clone(),
            &ids,
            vec![
                ready(),
                layout(screens.clone()),
                WireMessage::StateBarrier { epoch: 1 },
                applied(&ids),
            ],
        )
        .await;
        assert_eq!(display.staged.info.monitors, screens);
        assert!(restore_still_valid(
            &ids,
            &ids,
            &display.staged,
            &display.ids
        ));
        assert!(!restore_still_valid(
            &[],
            &ids,
            &display.staged,
            &display.ids
        ));
        assert!(!restore_still_valid(&ids, &ids, &display.staged, &[77]));
    }

    #[tokio::test]
    async fn await_subscription_replays_quality_and_codec_after_barrier_ack() {
        let mut old = test_session().info;
        old.capabilities.push(EXT_VIDEO_HEVC.into());
        let ids = [old.active_monitor_id];
        let (_, sent) = restore_exchange(
            &old,
            old.clone(),
            &ids,
            vec![
                rejected(ErrorCode::Unauthorized),
                ready(),
                layout(old.monitors.clone()),
                WireMessage::StateBarrier { epoch: 1 },
                WireMessage::StateBarrier { epoch: 1 },
                applied(&ids),
            ],
        )
        .await;
        assert!(matches!(
            sent.as_slice(),
            [
                WireMessage::AckState { epoch: 1 },
                WireMessage::SessionControl(ControlCommand::SetQuality { .. }),
                WireMessage::SessionControl(ControlCommand::SetVideoCodec { .. }),
                WireMessage::SessionControl(ControlCommand::SetActiveMonitors { .. }),
                WireMessage::AckState { epoch: 1 },
                WireMessage::SessionControl(ControlCommand::RequestKeyframe)
            ]
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn stopped_authenticated_restore_disconnects() {
        let (mut host, viewer) = tokio::io::duplex(4096);
        let (stop, mut stopped) = oneshot::channel();
        let old = test_session().info;
        let ids = [old.active_monitor_id];
        let cancel = async {
            write(&mut host, ready()).await.unwrap();
            write(&mut host, WireMessage::StateBarrier { epoch: 1 })
                .await
                .unwrap();
            packet(&mut host, 1024).await.unwrap();
            packet(&mut host, 1024).await.unwrap();
            stop.send(()).unwrap();
        };
        let mut socket = None;
        let (result, ()) = tokio::join!(
            wait_for_recovery(
                &mut stopped,
                restore_display(socket.insert(viewer), &old, old.clone(), &ids),
            ),
            cancel
        );
        assert!(finish_recovery(result, socket).await.is_none());
        while let Ok(bytes) = packet(&mut host, 1024).await {
            if matches!(
                decode_wire_message(&bytes).unwrap().0,
                WireMessage::SessionControl(ControlCommand::Disconnect { .. })
            ) {
                return;
            }
        }
        panic!("missing Disconnect on explicit cancellation");
    }

    fn split_info() -> SessionInfoDto {
        let mut old = test_session().info;
        old.monitors = (0..4)
            .map(|id| MonitorInfo {
                id,
                origin_x: id as i32 * 640,
                width: 640,
                is_primary: id == 0,
                is_virtual: true,
                ..old.monitors[0].clone()
            })
            .collect();
        old.active_monitor_id = 0;
        old
    }

    #[tokio::test]
    async fn dynamic_resume_partial_vdd_match_does_not_collapse_split() {
        let old = split_info();
        let mut fresh = old.clone();
        for screen in &mut fresh.monitors[1..] {
            screen.dpi_scale_percent += 25;
            screen.name.push('2');
            screen.id += 10;
        }
        let expected = [0, 11, 12, 13];
        let (display, _) = restore_exchange(
            &old,
            fresh,
            &[0, 1, 2, 3],
            vec![
                ready(),
                WireMessage::StateBarrier { epoch: 1 },
                applied(&expected),
            ],
        )
        .await;
        assert_eq!(display.ids, expected);
        assert_eq!(display.restored.len(), 4);
    }

    #[test]
    fn overlapping_display_renumbering_keeps_dev_umpc_slots() {
        let mut old = split_info().monitors;
        let slots = [
            (9, 0, 0),
            (6, -640, -1080),
            (7, 1280, -1080),
            (8, 3200, -1080),
        ];
        for (m, (number, x, y)) in old.iter_mut().zip(slots) {
            m.name = format!(r"\\.\DISPLAY{number}");
            m.origin_x = x;
            m.origin_y = y;
            m.width = if m.id == 0 { 2560 } else { 1920 };
            m.height = if m.id == 0 { 1600 } else { 1080 };
            m.is_virtual = m.id != 0;
        }
        let mut fresh = old.clone();
        for (m, number) in fresh.iter_mut().zip([10, 7, 8, 9]) {
            m.name = format!(r"\\.\DISPLAY{number}");
            m.id += 10;
        }
        fresh.reverse();
        for shift in [0, 640] {
            for m in &mut fresh {
                m.origin_x += shift;
            }
            assert_eq!(
                restored_monitors(&old, &fresh, &[0, 1, 2, 3]),
                [(0, 10), (1, 11), (2, 12), (3, 13)]
            );
        }
    }

    fn named_row(screens: &[(u32, &str, i32)]) -> Vec<MonitorInfo> {
        let template = test_session().info.monitors.remove(0);
        screens
            .iter()
            .map(|&(id, name, origin_x)| MonitorInfo {
                id,
                name: name.into(),
                origin_x,
                origin_y: 0,
                width: 1920,
                height: 1080,
                is_primary: origin_x == 0,
                is_virtual: false,
                ..template.clone()
            })
            .collect()
    }

    #[test]
    fn rearrangement_preserves_moved_and_stationary_named_outputs() {
        let old = named_row(&[(0, "A", -1920), (1, "B", 0)]);
        let fresh = named_row(&[(10, "B", 0), (11, "A", 1920)]);
        assert_eq!(restored_monitors(&old, &fresh, &[0, 1]), [(0, 11), (1, 10)]);
    }

    #[test]
    fn three_monitor_replacement_keeps_both_stationary_outputs() {
        let old = named_row(&[(0, "A", -1920), (1, "B", 0), (2, "C", 1920)]);
        let fresh = named_row(&[(1, "B", 0), (2, "C", 1920), (3, "D", 3840)]);
        assert_eq!(
            restored_monitors(&old, &fresh, &[0, 1, 2]),
            [(1, 1), (2, 2)]
        );
    }

    #[test]
    fn two_monitor_replacement_keeps_only_stationary_primary() {
        let old = named_row(&[(0, "A", -1920), (1, "B", 0)]);
        let fresh = named_row(&[(1, "B", 0), (3, "D", 1920)]);
        assert_eq!(restored_monitors(&old, &fresh, &[0, 1]), [(1, 1)]);
    }

    #[test]
    fn a_new_monitor_in_the_old_place_does_not_take_over_the_window() {
        let old = named_row(&[(0, "A", 0), (1, "B", 1920)]);
        let moved = named_row(&[(10, "A", 0), (11, "B", 3840), (12, "C", 1920)]);
        assert_eq!(restored_monitors(&old, &moved, &[0, 1]), [(0, 10), (1, 11)]);
        // The same monitor came back in another shape: the window has no safe place.
        let mut reshaped = moved.clone();
        reshaped[1].width = 1280;
        assert_eq!(restored_monitors(&old, &reshaped, &[0, 1]), [(0, 10)]);
        // With another name gone as well, the names may have been handed out anew.
        let mut renamed = moved;
        renamed[0].name = "D".into();
        assert_eq!(restored_monitors(&old, &renamed, &[1]), []);
    }

    #[test]
    fn uniform_translation_keeps_all_moving_named_outputs() {
        let old = named_row(&[(0, "A", -1920), (1, "B", 0), (2, "C", 1920)]);
        let fresh = named_row(&[(10, "A", 0), (11, "B", 1920), (12, "C", 3840)]);
        assert_eq!(
            restored_monitors(&old, &fresh, &[0, 1, 2]),
            [(0, 10), (1, 11), (2, 12)]
        );
    }

    #[test]
    fn unique_name_swap_follows_physical_displays() {
        let mut old = split_info().monitors;
        old.truncate(2);
        for (m, name) in old.iter_mut().zip(["A", "B"]) {
            m.name = name.into();
            m.is_virtual = false;
            m.width = 1920;
            m.origin_x = m.id as i32 * 1920;
        }
        let mut fresh = old.clone();
        fresh[0].name = "B".into();
        fresh[1].name = "A".into();
        assert_eq!(restored_monitors(&old, &fresh, &[0, 1]), [(0, 1), (1, 0)]);
    }

    #[test]
    fn removed_primary_does_not_rebind_split_to_shifted_neighbours() {
        let mut old = split_info().monitors;
        old.truncate(3);
        for (screen, name) in old.iter_mut().zip(["A", "B", "C"]) {
            screen.name = name.into();
        }
        let mut fresh = old[1..].to_vec();
        for m in &mut fresh {
            m.id += 10;
            m.origin_x -= 640;
            m.is_primary = m.id == 11;
        }
        assert_eq!(restored_monitors(&old, &fresh, &[0, 1]), [(1, 11)]);
    }

    #[tokio::test]
    async fn reconnect_detached_windows_follow_survivors_not_reused_capture_ids() {
        use tailnet_desk_protocol::{InputEvent, MouseButtonKind};

        let state = AppState::default();
        let mut session = test_session();
        let pending = state.reserve_viewer(&session.info.peer_id).unwrap();
        let id = pending.id.clone();
        session.info.session_id.clone_from(&id);
        session.info.monitors = named_row(&[(0, "A", 0), (1, "B", 1920), (2, "C", 3840)]);
        let [a, b, c] = [0, 1, 2].map(|_| session.allocate_window().unwrap());
        session.install_windows(
            [
                (a.clone(), vec![0]),
                (b.clone(), vec![1]),
                (c.clone(), vec![2]),
            ]
            .into(),
            vec![0, 1, 2],
        );
        let mut fresh = session.info.clone();
        // The host enumerates C first; B and C take A and B's old IDs.
        fresh.monitors = named_row(&[(1, "C", 1920), (0, "B", 0)]);
        fresh.active_monitor_id = 0;
        let stale = layout(session.info.monitors.clone());
        let remapped = fresh.monitors.clone();
        session.suspend_viewer(1);
        let (display, sent) = restore_exchange(
            &session.info,
            fresh,
            &[0, 1, 2],
            vec![
                WireMessage::DesktopStateChanged {
                    epoch: 2,
                    desktop: DesktopKind::Default,
                    controllable: true,
                    uipi_blocked: false,
                },
                WireMessage::StateBarrier { epoch: 2 },
                applied(&[0, 1]),
            ],
        )
        .await;
        assert!(sent.iter().any(|msg| matches!(msg,
            WireMessage::SessionControl(ControlCommand::SetActiveMonitors { monitor_ids })
                if monitor_ids == &[0, 1]
        )));
        session.display_epoch = display.staged.display_epoch;
        session.display_acked_epoch = display.staged.display_acked_epoch;
        session.info.monitors = display.staged.info.monitors;
        session.reset_display();
        let closed = restore_windows(&mut session, &display.restored, &display.ids);
        assert_eq!(closed, [a.as_str()]);
        // A delayed layout would put A back at B's ID and drop C's subscription.
        assert!(display::transition(&mut session, stale).unwrap().is_none());
        assert_eq!(session.display_epoch, 2);
        assert_eq!(session.info.monitors, remapped);
        assert_eq!(session.subscribed, [0, 1]);
        assert_eq!(session.owner(0), Some(b.as_str()));
        assert_eq!(session.owner(1), Some(c.as_str()));
        let (tx, mut rx) = mpsc::channel(4);
        session.sender = Some(tx);
        session.info.state = "connected".into();
        pending.activate(session).unwrap();

        let point = |monitor_id| InputEvent::MouseMove {
            monitor_id,
            norm_x: 0.25,
            norm_y: 0.75,
        };
        let button = |pressed| InputEvent::MouseButton {
            button: MouseButtonKind::Left,
            pressed,
            suppress_edge_snap: false,
        };
        let press = |window: &str, mid| {
            state.viewer_input_with(window, &id, point(mid), Some(button(true)))
        };
        assert!(press(&a, 0).is_err());
        assert!(press(&b, 1).is_err());
        assert!(press(&c, 0).is_err());
        assert!(rx.try_recv().is_err());
        assert!(press(&c, 1).unwrap());
        assert!(state.viewer_input(&c, &id, button(false)).unwrap());
        for event in [point(1), button(true), button(false)] {
            assert_eq!(rx.try_recv().unwrap(), WireMessage::Input(event));
        }
        assert!(rx.try_recv().is_err());

        let mut inner = state.lock().unwrap();
        let session = inner.session(&id).unwrap();
        let latest = named_row(&[(0, "B", 0)]);
        let update = display::transition(session, layout_at(3, latest.clone()))
            .unwrap()
            .unwrap();
        assert!(update.reset);
        assert_eq!(session.display_epoch, 3);
        assert_eq!(session.info.monitors, latest);
        assert_eq!(session.subscribed, [0]);
        assert_eq!(session.owner(0), Some(b.as_str()));
        assert_eq!(session.owner(1), None);
    }

    #[test]
    fn reconnect_same_size_replacement_does_not_inherit_a_detached_window() {
        let old = named_row(&[(0, "A", 0), (1, "B", 1920), (2, "C", 3840)]);
        let fresh = named_row(&[(1, "D", 1920), (2, "A", 0), (0, "C", 3840)]);
        assert_eq!(
            restored_monitors(&old, &fresh, &[0, 1, 2]),
            [(0, 2), (2, 0)]
        );
    }

    #[test]
    fn reconnect_ambiguous_row_uses_one_default_shell_without_inheriting_a_tile() {
        let mut s = test_session();
        s.info.monitors = named_row(&[(0, "Twin", 0), (1, "Twin", 1920), (2, "Twin", 3840)]);
        let mut fresh = s.info.clone();
        fresh.monitors = named_row(&[(2, "Twin", 1920), (1, "Twin", 0)]);
        fresh.active_monitor_id = 1;
        let ids = [0, 1, 2];
        assert!(restored_monitors(&s.info.monitors, &fresh.monitors, &ids).is_empty());
        let selected = restore_ids(&s.info, &fresh, &ids).unwrap();
        assert_eq!(selected, [1]);
        let first = s.allocate_window().unwrap();
        let other = s.allocate_window().unwrap();
        s.install_windows(
            [(first.clone(), vec![0, 2]), (other.clone(), vec![1])].into(),
            ids.to_vec(),
        );
        s.info.monitors = fresh.monitors;
        assert_eq!(restore_windows(&mut s, &[], &selected), [other]);
        assert_eq!(s.owner(1), Some(first.as_str()));
        assert_eq!(s.info.open_monitor_ids, [1]);
    }

    #[test]
    fn renumbered_displays_with_new_dpi_keep_their_slots() {
        let mut old = split_info().monitors;
        for screen in &mut old {
            screen.name = format!("DISPLAY{}", screen.id + 5);
        }
        let mut fresh = old.clone();
        for screen in &mut fresh {
            screen.name = format!("DISPLAY{}", screen.id + 9);
            screen.dpi_scale_percent += 25;
            screen.id += 10;
        }
        fresh.reverse();
        assert_eq!(
            restored_monitors(&old, &fresh, &[0, 1, 2, 3]),
            [(0, 10), (1, 11), (2, 12), (3, 13)]
        );
    }

    #[test]
    fn uniform_translation_preserves_relative_outputs_without_guessing_twins() {
        let old = split_info().monitors;
        let mut fresh = old.clone();
        for m in &mut fresh {
            m.id += 10;
            m.origin_x -= 640;
            m.is_primary = m.id == 11;
        }
        fresh.reverse();
        assert_eq!(
            restored_monitors(&old, &fresh, &[1, 0, 3, 2]),
            [(1, 11), (0, 10), (3, 13), (2, 12)]
        );
        let mut twins = old.clone();
        twins[1].origin_x = 0;
        assert!(restored_monitors(&twins, &old, &[0, 1]).is_empty());
        assert!(restored_monitors(&old, &twins, &[0]).is_empty());
    }

    struct GrantStore(std::path::PathBuf);

    impl Drop for GrantStore {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0.with_extension("remember"));
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn stored_grant() -> (GrantStore, VerifiedPeer, String, u64) {
        let peer = test_peer();
        let store = GrantStore(
            std::env::current_exe()
                .unwrap()
                .with_file_name(format!("reconnect-{:032x}.sha256", rand::random::<u128>())),
        );
        let pin = &store.0;
        let grant = pin.with_extension("remember");
        let fingerprint = "e".repeat(64);
        storage::remember(pin, &fingerprint, true).unwrap();
        // Start an hour into a fixed grant so a refresh would change its deadline.
        let issued = now_unix().unwrap() - 3600;
        let expires = issued + DEVICE_GRANT_TTL_SECS;
        assert_eq!(expires - issued, 86_400);
        let mut plain = Zeroizing::new(
            serde_json::to_vec(&serde_json::json!({
                "host_key": storage::key(&peer.tailnet_name, &peer.peer_id),
                "viewer_key": storage::key(&peer.tailnet_name, "viewer"),
                "fingerprint": fingerprint,
                "view_only": false,
                "expires_at_unix": expires,
                "proof": "c".repeat(64),
            }))
            .unwrap(),
        );
        std::fs::write(
            &grant,
            storage::protect(&mut plain, true).unwrap().as_slice(),
        )
        .unwrap();
        (store, peer, fingerprint, expires)
    }

    #[tokio::test]
    async fn remembered_device_restores_split_after_desktop_ack() {
        let (store, peer, fingerprint, _) = stored_grant();
        let mut old = split_info();
        old.open_monitor_ids = vec![2, 1];
        old.capabilities
            .extend([EXT_REMEMBER_DEVICE.into(), EXT_HOST_PRIVACY_PAUSE.into()]);
        let (extensions, extra_extensions) = split_extensions(&old.capabilities);
        let mut monitors = old.monitors.clone();
        for m in &mut monitors {
            m.id += 10;
        }
        let (mut host, mut viewer) = tokio::io::duplex(16384);
        for msg in [
            WireMessage::HelloAck {
                protocol_version: PROTOCOL_VERSION,
                host_name: "host".into(),
                host_fingerprint_sha256: fingerprint.clone(),
                auth_modes: vec![AuthMode::RememberedDevice],
                totp_required_with_pin: false,
                one_time_code_active: false,
                monitors,
                active_desktop: DesktopKind::Default,
                extensions,
                extra_extensions,
            },
            WireMessage::AuthResponse {
                status: AuthStatus::Accepted,
                session_id: Some("new-worker".into()),
                retry_after_secs: None,
                resume_token: Some("t".repeat(43)),
                remember_until_unix: None,
                reason: None,
            },
            ready(),
            WireMessage::StateBarrier { epoch: 1 },
            applied(&[12, 11]),
        ] {
            write(&mut host, msg).await.unwrap();
        }
        host.shutdown().await.unwrap();
        let mut recovery = recovery();
        let (fresh, _) = recovery
            .exchange(&mut viewer, &old, &peer, &store.0, &fingerprint, || async {
                Ok((peer.clone(), Some("viewer".into())))
            })
            .await
            .unwrap();
        assert_eq!(recovery.remote_id, "new-worker");
        let display = restore_display(&mut viewer, &old, fresh, &old.open_monitor_ids)
            .await
            .unwrap();
        assert_eq!(display.restored, [(2, 12), (1, 11)]);
        drop(viewer);
        assert!(matches!(
            auth_read(&mut host).await.unwrap(),
            WireMessage::Hello { .. }
        ));
        assert!(matches!(
            auth_read(&mut host).await.unwrap(),
            WireMessage::AuthRequest {
                mode: AuthMode::RememberedDevice,
                ..
            }
        ));
        let mut sent = vec![];
        while let Ok(bytes) = packet(&mut host, 4096).await {
            sent.push(decode_wire_message(&bytes).unwrap().0);
        }
        assert!(matches!(sent.as_slice(), [
            WireMessage::AckState { epoch: 1 },
            WireMessage::SessionControl(ControlCommand::SetQuality { .. }),
            WireMessage::SessionControl(ControlCommand::SetActiveMonitors { monitor_ids }),
            WireMessage::SessionControl(ControlCommand::RequestKeyframe)
        ] if monitor_ids == &[12, 11]));
    }

    #[tokio::test]
    async fn reconnection_restores_the_mode_the_host_settled_on() {
        let (store, peer, fingerprint, _) = stored_grant();
        // (viewer was watching, host reply) -> (restored view, permanent limit)
        for (watching, reply, shown, limit) in [
            (false, Some((true, true)), true, true),
            (false, Some((true, false)), true, false),
            (true, Some((true, false)), true, false),
            (true, Some((false, false)), true, false),
            (false, Some((false, false)), false, false),
            // A host from before v1.3.2 reports nothing.
            (false, None, false, false),
            (true, None, true, false),
        ] {
            let mut old = split_info();
            old.view_only = watching;
            let (extensions, extra_extensions) = split_extensions(&old.capabilities);
            let ticket = Some("t".repeat(43));
            let accepted = match reply {
                Some((view_only, cap)) => {
                    let mut host = old.clone();
                    host.session_id = "remote".into();
                    host.view_only = view_only;
                    crate::host::accepted_reply(&host, cap, ticket, None)
                }
                None => WireMessage::AuthResponse {
                    status: AuthStatus::Accepted,
                    session_id: Some("remote".into()),
                    retry_after_secs: None,
                    resume_token: ticket,
                    remember_until_unix: None,
                    reason: None,
                },
            };
            let (mut host, mut viewer) = tokio::io::duplex(16384);
            for msg in [
                WireMessage::HelloAck {
                    protocol_version: PROTOCOL_VERSION,
                    host_name: "host".into(),
                    host_fingerprint_sha256: fingerprint.clone(),
                    auth_modes: vec![AuthMode::SessionResume],
                    totp_required_with_pin: false,
                    one_time_code_active: false,
                    monitors: old.monitors.clone(),
                    active_desktop: DesktopKind::Default,
                    extensions,
                    extra_extensions,
                },
                accepted,
            ] {
                write(&mut host, msg).await.unwrap();
            }
            let mut recovery = recovery();
            let (fresh, _) = recovery
                .exchange(&mut viewer, &old, &peer, &store.0, &fingerprint, || async {
                    Ok((peer.clone(), None))
                })
                .await
                .unwrap();
            // `resume` publishes `fresh.view_only` in its first state.
            assert_eq!(fresh.view_only, shown, "{watching} {reply:?}");
            assert_eq!(recovery.view_only_limit, limit, "{watching} {reply:?}");
            assert_eq!(recovery.host_view.is_none(), reply.is_none());
        }
    }

    #[test]
    fn a_timeout_before_the_request_is_sent_keeps_the_resume_ticket() {
        let (store, peer, fingerprint, _) = stored_grant();
        let old = split_info();
        let (extensions, extra_extensions) = split_extensions(&old.capabilities);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            // The only blocking thread is taken, so the fingerprint check cannot finish.
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let busy = tokio::task::spawn_blocking(move || wait.recv());
            let (mut host, mut viewer) = tokio::io::duplex(16384);
            write(
                &mut host,
                WireMessage::HelloAck {
                    protocol_version: PROTOCOL_VERSION,
                    host_name: "host".into(),
                    host_fingerprint_sha256: fingerprint.clone(),
                    auth_modes: vec![AuthMode::SessionResume],
                    totp_required_with_pin: false,
                    one_time_code_active: false,
                    monitors: old.monitors.clone(),
                    active_desktop: DesktopKind::Default,
                    extensions,
                    extra_extensions,
                },
            )
            .await
            .unwrap();
            let mut recovery = recovery();
            let exchange =
                recovery.exchange(&mut viewer, &old, &peer, &store.0, &fingerprint, || async {
                    Ok((peer.clone(), None))
                });
            assert!(timeout(Duration::from_millis(200), exchange).await.is_err());
            assert_eq!(**recovery.ticket.as_ref().unwrap(), "o".repeat(43));
            assert!(recovery.can_retry("Connection closed"));
            assert!(matches!(
                auth_read(&mut host).await.unwrap(),
                WireMessage::Hello { .. }
            ));
            drop(viewer);
            assert!(auth_read(&mut host).await.is_err(), "nothing was sent");
            drop(release);
            let _ = busy.await.unwrap();
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reconnect_pin_checks_are_offloaded_without_extending_device_expiry() {
        use std::{fs, thread};
        let runtime = thread::current().id();
        let (store, peer, fingerprint, expires) = stored_grant();
        let pin = &store.0;
        let grant = pin.with_extension("remember");
        let deadline = || {
            #[derive(serde::Deserialize)]
            struct Grant {
                expires_at_unix: u64,
            }
            let mut bytes = fs::read(&grant).unwrap();
            let data = storage::protect(&mut bytes, false).unwrap();
            serde_json::from_slice::<Grant>(&data)
                .unwrap()
                .expires_at_unix
        };
        assert_eq!(deadline(), expires);
        let worker = verify_pin_with(pin, &fingerprint, |path, expected, first_contact| {
            assert!(!first_contact);
            storage::remember(path, expected, first_contact)?;
            Ok(thread::current().id())
        })
        .await
        .unwrap();
        assert_ne!(worker, runtime);
        verify_pin(pin, &fingerprint).await.unwrap();
        assert!(verify_pin(pin, &"f".repeat(64)).await.is_err());
        assert_eq!(deadline(), expires);
        let proof_at =
            |now| crate::device_access::proof(pin, &peer, Some("viewer"), &fingerprint, false, now);
        assert!(proof_at(expires - 1).is_ok());
        assert!(proof_at(expires).is_err());
        fs::remove_file(pin).unwrap();
        assert!(verify_pin(pin, &fingerprint).await.is_err());
        assert!(!pin.exists());
    }

    pub(super) fn recovery() -> Recovery<'static> {
        Recovery {
            caps: &[Capability::MultiMonitor, Capability::H264AnnexB],
            local_id: Some("viewer"),
            remote_id: "remote".into(),
            ticket: Some(Zeroizing::new("o".repeat(43))),
            authenticating: false,
            view_only_limit: false,
            host_view: None,
            can_remember_device: false,
        }
    }

    #[test]
    fn reboot_budget_polls_for_two_minutes_with_a_fast_start_and_no_five_attempt_cap() {
        let schedule: Vec<_> = retry_delays().map(|delay| delay.as_millis()).collect();
        assert_eq!(RETRY_BUDGET, Duration::from_secs(120));
        assert_eq!(RECONNECT_MAX, 26);
        assert_eq!(&schedule[..4], &[500, 1000, 2000, 4000]);
        assert!(schedule[4..].iter().all(|ms| *ms == 5000));
        assert_eq!(schedule.iter().sum::<u128>(), 117_500);
    }

    #[tokio::test(start_paused = true)]
    async fn budget_includes_dial_time_and_viewer_cancel_interrupts_in_flight_auth() {
        let (stop, mut stopped) = oneshot::channel();
        let start = Instant::now();
        let result = wait_for_recovery(&mut stopped, async {
            sleep(Duration::from_secs(119)).await;
            sleep(AUTH_BUDGET).await;
            Ok(())
        })
        .await;
        assert!(matches!(result, Some(Err(_))));
        assert_eq!(start.elapsed(), RETRY_BUDGET);
        tokio::spawn(async move {
            sleep(Duration::from_millis(50)).await;
            let _ = stop.send(());
        });
        let start = Instant::now();
        let result = wait_for_recovery::<()>(&mut stopped, std::future::pending()).await;
        assert!(result.is_none());
        assert!(start.elapsed() < Duration::from_millis(100));
    }

    #[tokio::test]
    async fn host_rejections_are_terminal_even_if_the_message_looks_transient() {
        for (code, message) in [
            (ErrorCode::PeerRejected, HOST_RESTARTING),
            (ErrorCode::PeerRejected, "Connection closed"),
            (ErrorCode::Unauthorized, "Connection declined"),
        ] {
            let rejection = WireMessage::Error {
                code,
                message: message.into(),
            };
            let result = host_termination(&rejection).unwrap().unwrap_err();
            assert_eq!(result, "Connection declined");
            assert!(!transient(&result));
            let (mut tx, mut rx) = tokio::io::duplex(1024);
            write(&mut tx, rejection).await.unwrap();
            let mut staged = test_session();
            let mut tagged = tagged_assembler(false);
            let err = await_subscription(&mut rx, &[0], &mut tagged, &mut staged, None)
                .await
                .unwrap_err();
            assert_eq!(err, result);
        }
        assert!(host_termination(&WireMessage::Error {
            code: ErrorCode::Unauthorized,
            message: "Key chord not negotiated".into(),
        })
        .is_none());
    }

    #[tokio::test]
    async fn a_stalled_picture_does_not_end_a_monitor_restore() {
        for (message, restored) in [(PICTURE_STALLED, true), ("Capture failed", false)] {
            let (mut tx, mut rx) = tokio::io::duplex(4096);
            let stalled = WireMessage::Error {
                code: ErrorCode::Internal,
                message: message.into(),
            };
            write(&mut tx, stalled).await.unwrap();
            let applied = WireMessage::ActiveMonitors {
                monitor_ids: vec![0],
                cause: MonitorChangeCause::Applied,
                code: None,
            };
            write(&mut tx, applied).await.unwrap();
            let mut staged = test_session();
            let mut tagged = tagged_assembler(false);
            let result = await_subscription(&mut rx, &[0], &mut tagged, &mut staged, None).await;
            assert_eq!(result.is_ok(), restored, "{message}: {result:?}");
        }
    }

    #[tokio::test]
    async fn only_the_exact_restart_disconnect_can_retry_even_during_monitor_restore() {
        for reason in [
            HOST_RESTARTING,
            "Host disconnected",
            "Connection declined",
            "Peer blocked",
            "Device revoked",
            "Host restarting ",
            "Closed",
            "Connection closed",
        ] {
            let restart = reason == HOST_RESTARTING;
            let message = WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: reason.into(),
            });
            let result = host_termination(&message).unwrap();
            assert_eq!(result.is_ok(), !restart);
            assert_eq!(result.is_err_and(|err| transient(&err)), restart);
            let (mut tx, mut rx) = tokio::io::duplex(1024);
            write(&mut tx, message).await.unwrap();
            let mut staged = test_session();
            let mut tagged = tagged_assembler(false);
            let err = await_subscription(&mut rx, &[0], &mut tagged, &mut staged, None)
                .await
                .unwrap_err();
            assert_eq!(transient(&err), restart);
        }
    }

    #[test]
    fn recovery_remaps_host_ids_per_screen_and_discards_ambiguous_outputs() {
        let screen = |id, x| MonitorInfo {
            id,
            name: "same model".into(),
            width: 1920,
            height: 1080,
            origin_x: x,
            origin_y: 0,
            dpi_scale_percent: 125,
            is_virtual: false,
            is_primary: x == 0,
        };
        let before = [screen(0, -1920), screen(2, 0), screen(9, 1920)];
        let after = [screen(0, 0), screen(2, 1920), screen(4, -1920)];
        assert_eq!(
            restored_monitors(&before, &after, &[9, 0, 2]),
            [(9, 2), (0, 4), (2, 0)]
        );
        let mut changed = after.to_vec();
        changed[0].is_virtual = true;
        changed.push(screen(7, 1920));
        assert_eq!(restored_monitors(&before, &changed, &[9, 0, 2]), [(0, 4)]);
        assert_eq!(
            restored_monitors(&changed, &before, &[0, 2, 4, 7]),
            [(4, 0)]
        );
        assert!(restored_monitors(&before, &[], &[0, 2]).is_empty());
    }

    #[test]
    fn only_transport_losses_are_retryable_and_credentials_require_negotiation() {
        for message in [
            "Heartbeat lost",
            "Connection closed",
            "Truncated frame",
            "Send timeout",
            "Send failed",
        ] {
            assert!(transient(message));
        }
        for message in [
            "Invalid frame",
            "Peer identity changed",
            "TLS fingerprint mismatch",
            "Session ended",
            "Connection declined",
        ] {
            assert!(!transient(message));
        }
        let response = |status, token| WireMessage::AuthResponse {
            status,
            session_id: Some("remote".into()),
            retry_after_secs: None,
            reason: None,
            resume_token: token,
            remember_until_unix: None,
        };
        let offered = extensions();
        let valid = || Some("a".repeat(43));
        assert!(accepted(response(AuthStatus::Rejected, valid()), &offered).is_err());
        assert!(accepted(response(AuthStatus::Accepted, valid()), &[]).is_err());
        assert!(accepted(response(AuthStatus::Accepted, None), &[])
            .unwrap()
            .1
            .is_none());
        assert!(accepted(
            response(AuthStatus::Accepted, Some("!".repeat(43))),
            &offered
        )
        .is_err());
        assert!(accepted(response(AuthStatus::Accepted, valid()), &offered)
            .unwrap()
            .1
            .is_some());
    }

    #[test]
    fn an_unanswered_approval_is_not_shown_as_a_refusal() {
        let answer = |status, reason: Option<&str>| {
            accepted(
                WireMessage::AuthResponse {
                    status,
                    session_id: None,
                    retry_after_secs: None,
                    reason: reason.map(str::to_owned),
                    resume_token: None,
                    remember_until_unix: None,
                },
                &[],
            )
            .unwrap_err()
        };
        let unanswered = Some("approvalTimedOut");
        assert_eq!(
            answer(AuthStatus::Rejected, unanswered),
            "Approval timed out"
        );
        for reason in [None, Some("private")] {
            assert_eq!(answer(AuthStatus::Rejected, reason), "Connection declined");
        }
        // The reason never lets anyone in.
        assert_eq!(answer(AuthStatus::Accepted, unanswered), "Invalid session");
    }

    #[tokio::test(start_paused = true)]
    async fn subscription_timeout_keeps_rotated_ticket_and_sends_no_disconnect() {
        let (mut viewer, mut host) = tokio::io::duplex(2048);
        let mut recovery = recovery();
        let mut staged = test_session();
        let mid = staged.info.active_monitor_id;
        let start = tokio::time::Instant::now();
        timeout(AUTH_BUDGET, async {
            sleep(AUTH_BUDGET - Duration::from_millis(1)).await;
            recovery.rotate(
                WireMessage::AuthResponse {
                    status: AuthStatus::Accepted,
                    session_id: Some("remote".into()),
                    retry_after_secs: None,
                    reason: None,
                    resume_token: Some("r".repeat(43)),
                    remember_until_unix: None,
                },
                &extensions(),
                AuthMode::SessionResume,
            )
        })
        .await
        .unwrap()
        .unwrap();
        let mut tagged = MultiMonitorChunkAssembler::default();
        let result = timeout(
            RESTORE_BUDGET,
            await_subscription(&mut viewer, &[mid], &mut tagged, &mut staged, None),
        )
        .await;
        let error = finish_restore(&mut viewer, result).await.unwrap_err();
        assert_eq!(error, crate::viewer::SUBSCRIPTION_TIMEOUT);
        assert!(transient(&error));
        assert_eq!(*recovery.ticket.unwrap(), "r".repeat(43));
        assert!(start.elapsed() > AUTH_BUDGET + RESTORE_BUDGET - Duration::from_secs(1));
        drop(viewer);
        let mut bytes = vec![];
        host.read_to_end(&mut bytes).await.unwrap();
        assert!(bytes.is_empty());
    }

    #[tokio::test]
    async fn permanent_restore_rejection_releases_host_slot() {
        let (mut tx, mut rx) = tokio::io::duplex(2048);
        let result: R<()> =
            finish_restore(&mut tx, Ok(Err("Monitor restore rejected".into()))).await;
        assert!(result.is_err());
        let release = packet(&mut rx, 1024).await.unwrap();
        let close = packet(&mut rx, 1024).await.unwrap();
        assert_eq!(
            decode_wire_message(&release).unwrap().0,
            WireMessage::Input(InputEvent::ReleaseAllKeys)
        );
        assert!(matches!(
            decode_wire_message(&close).unwrap().0,
            WireMessage::SessionControl(ControlCommand::Disconnect { .. })
        ));
    }

    #[test]
    fn initial_and_resumed_auth_preserve_desktop_denial_without_peer_text() {
        for negotiated in [vec![], vec![EXT_SESSION_RESUME.to_owned()]] {
            let error = accepted(
                WireMessage::Error {
                    code: ErrorCode::DesktopAccessDenied,
                    message: "private".into(),
                },
                &negotiated,
            )
            .unwrap_err();
            assert!(error.starts_with("[td:desktop.unavailable]") && !error.contains("private"));
            assert!(!transient(&error));
        }
    }

    #[tokio::test]
    async fn an_old_pause_cannot_finish_a_live_restore_before_subscription() {
        let (mut host, mut viewer) = tokio::io::duplex(4096);
        let mut staged = test_session();
        staged.info.capabilities.push(EXT_HOST_PRIVACY_PAUSE.into());
        let mid = staged.info.active_monitor_id;
        for msg in [
            WireMessage::HostPrivacyState {
                paused: false,
                epoch: 4,
            },
            WireMessage::HostPrivacyState {
                paused: true,
                epoch: 3,
            },
            applied(&[mid]),
        ] {
            write(&mut host, msg).await.unwrap();
        }
        host.shutdown().await.unwrap();
        let restored = await_subscription(
            &mut viewer,
            &[mid],
            &mut MultiMonitorChunkAssembler::default(),
            &mut staged,
            None,
        )
        .await
        .unwrap();
        assert_eq!(restored, [mid]);
        assert!(!staged.info.privacy_paused);
    }

    #[tokio::test(start_paused = true)]
    async fn paused_multi_monitor_restore_finishes_before_any_ack_or_frame() {
        let (mut host, mut viewer) = tokio::io::duplex(4096);
        let mut staged = test_session();
        staged.info.capabilities = negotiate_viewer(
            &extensions(),
            &viewer_extra_extensions(false, false),
            false,
            false,
        );
        for msg in [
            WireMessage::HostCurtainState {
                request_id: None,
                active: false,
                allowed: true,
                reason: None,
            },
            WireMessage::HostPrivacyState {
                paused: true,
                epoch: 4,
            },
        ] {
            write(&mut host, msg).await.unwrap();
        }
        let mut tagged = MultiMonitorChunkAssembler::default();
        timeout(
            Duration::from_millis(10),
            await_subscription(&mut viewer, &[0, 1], &mut tagged, &mut staged, None),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            staged.info.privacy_paused && staged.info.can_host_curtain && !staged.allows_input()
        );
        assert_eq!(staged.display_epoch, 4);
        staged.restore_subscription = true;
        display::privacy(&mut staged, false).unwrap();
        assert!(crate::clipboard::awaiting_display_ack(&staged));
        staged.restore_subscription = false;
        assert!(!crate::clipboard::awaiting_display_ack(&staged));
        assert_eq!(staged.display_acked_epoch, 0);
        // The host reports elevation on this same desktop without a barrier.
        display::transition(
            &mut staged,
            WireMessage::DesktopStateChanged {
                epoch: 4,
                desktop: DesktopKind::Default,
                controllable: false,
                uipi_blocked: true,
            },
        )
        .unwrap();
        assert!(!crate::clipboard::awaiting_display_ack(&staged));
        display::transition(
            &mut staged,
            WireMessage::DesktopStateChanged {
                epoch: 5,
                desktop: DesktopKind::Default,
                controllable: true,
                uipi_blocked: false,
            },
        )
        .unwrap();
        assert!(crate::clipboard::awaiting_display_ack(&staged));
    }

    #[tokio::test(start_paused = true)]
    async fn resume_asks_again_after_a_refusal_with_a_total_limit() {
        // (epoch, refusals before its barrier, refusals after it), the epoch that was
        // acknowledged before each request, and whether the restore succeeds.
        type Case = (&'static [(u64, u8, u8)], &'static [u64], bool);
        let cases: [Case; 4] = [
            (&[(1, 1, 0), (2, 0, 1)], &[1, 2], true),
            (
                &[(1, 0, 1), (2, 0, 1), (3, 0, 1), (4, 0, 1)],
                &[1, 2, 3],
                false,
            ),
            // A short pause refuses the request without a new epoch.
            (&[(1, 0, 3)], &[1, 1, 1], true),
            (&[(1, 0, 9)], &[1, 1, 1, 1], true),
        ];
        for (script, expected, restored) in cases {
            let (mut host, mut viewer) = tokio::io::duplex(16384);
            let mut staged = test_session();
            let mid = staged.info.active_monitor_id;
            for &(epoch, before, after) in script {
                let desktop = WireMessage::DesktopStateChanged {
                    epoch,
                    desktop: DesktopKind::Default,
                    controllable: true,
                    uipi_blocked: false,
                };
                write(&mut host, desktop).await.unwrap();
                for _ in 0..before {
                    write(&mut host, rejected(ErrorCode::Unauthorized))
                        .await
                        .unwrap();
                }
                write(&mut host, WireMessage::StateBarrier { epoch })
                    .await
                    .unwrap();
                for _ in 0..after {
                    write(&mut host, rejected(ErrorCode::Unauthorized))
                        .await
                        .unwrap();
                }
            }
            write(&mut host, applied(&[mid])).await.unwrap();
            host.shutdown().await.unwrap();
            let result = await_subscription(
                &mut viewer,
                &[mid],
                &mut MultiMonitorChunkAssembler::default(),
                &mut staged,
                None,
            )
            .await;
            // Too many refusals are worth another connection.
            let outcome = if restored {
                Ok(vec![mid])
            } else {
                Err("Connection closed".to_owned())
            };
            assert_eq!(result, outcome, "{script:?}");
            drop(viewer);
            let mut retries = vec![];
            let mut ack = 0;
            while let Ok(bytes) = packet(&mut host, 1024).await {
                match decode_wire_message(&bytes).unwrap().0 {
                    WireMessage::AckState { epoch } => ack = epoch,
                    WireMessage::SessionControl(ControlCommand::SetActiveMonitors {
                        monitor_ids,
                    }) => {
                        assert_eq!(monitor_ids, [mid]);
                        retries.push(ack);
                    }
                    _ => panic!("unexpected recovery message"),
                }
            }
            assert_eq!(retries, expected, "{script:?}");
        }
    }

    #[tokio::test]
    async fn resume_acknowledges_winlogon_before_retrying_subscription() {
        let (mut host, mut viewer) = tokio::io::duplex(4096);
        let mut staged = test_session();
        let mid = staged.info.active_monitor_id;
        for msg in [
            WireMessage::DesktopStateChanged {
                epoch: 1,
                desktop: DesktopKind::Winlogon,
                controllable: true,
                uipi_blocked: false,
            },
            WireMessage::MonitorLayoutChanged {
                epoch: 1,
                monitors: staged.info.monitors.clone(),
                active_ids: vec![mid],
                availability: DisplayAvailability::Ready,
                managed_ids: vec![],
                can_add_virtual: false,
                can_remove_virtual: false,
                vdd_unavailable_reason: Some("policyDisabled".into()),
            },
            WireMessage::ActiveMonitors {
                monitor_ids: vec![mid],
                cause: MonitorChangeCause::Rejected,
                code: Some(ErrorCode::Unauthorized),
            },
            WireMessage::StateBarrier { epoch: 1 },
            WireMessage::ActiveMonitors {
                monitor_ids: vec![mid],
                cause: MonitorChangeCause::Applied,
                code: None,
            },
        ] {
            write(&mut host, msg).await.unwrap();
        }
        let mut tagged = MultiMonitorChunkAssembler::default();
        await_subscription(&mut viewer, &[mid], &mut tagged, &mut staged, None)
            .await
            .unwrap();
        assert!(staged.allows_input() && staged.winlogon_control);
        drop(viewer);
        let ack = packet(&mut host, 1024).await.unwrap();
        assert!(matches!(
            decode_wire_message(&ack).unwrap().0,
            WireMessage::AckState { epoch: 1 }
        ));
        let retry = packet(&mut host, 1024).await.unwrap();
        assert!(
            matches!(decode_wire_message(&retry).unwrap().0, WireMessage::SessionControl(ControlCommand::SetActiveMonitors { monitor_ids }) if monitor_ids == [mid])
        );
    }

    #[tokio::test]
    async fn recovery_ack_preserves_an_inflight_tagged_frame() {
        let frame = EncodedFrame {
            sequence: 1,
            monitor_id: 0,
            width: 16,
            height: 16,
            timestamp_ms: 1,
            codec: VideoCodec::DirtyRectBgraRaw,
            is_keyframe: true,
            rects: vec![DirtyRect {
                x: 0,
                y: 0,
                width: 16,
                height: 16,
                data_offset: 0,
                data_len: 1024,
            }],
            payload: vec![4; 1024],
        };
        let parts = split_encoded_frame_chunks_tagged(&frame, 256).unwrap();
        assert!(parts.len() > 1);
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        tx.write_all(&parts[0]).await.unwrap();
        write(&mut tx, WireMessage::Pong { timestamp_ms: 42 })
            .await
            .unwrap();
        let ack = || WireMessage::ActiveMonitors {
            monitor_ids: vec![0, 2],
            cause: MonitorChangeCause::Applied,
            code: None,
        };
        write(&mut tx, ack()).await.unwrap();
        let mut tagged = MultiMonitorChunkAssembler::default();
        let mut staged = super::super::test_session();
        await_subscription(&mut rx, &[0, 2], &mut tagged, &mut staged, None)
            .await
            .unwrap();
        assert!(!staged.first_video_received);
        let mut decoded = None;
        for part in &parts[1..] {
            decoded = tagged.push_wire_frame(part).unwrap();
        }
        assert_eq!(decoded.unwrap().payload, frame.payload);
        write(&mut tx, ack()).await.unwrap();
        assert!(
            await_subscription(&mut rx, &[2], &mut tagged, &mut staged, None)
                .await
                .is_err()
        );
        // Losing the head of a frame is a protocol violation, not a local
        // allocation failure. A later valid ACK must not make it recoverable.
        tx.write_all(&parts[1]).await.unwrap();
        write(&mut tx, ack()).await.unwrap();
        let mut empty = MultiMonitorChunkAssembler::default();
        assert_eq!(
            await_subscription(&mut rx, &[0, 2], &mut empty, &mut staged, None)
                .await
                .unwrap_err(),
            "Invalid recovery frame"
        );
    }

    #[test]
    fn resume_uses_shared_contract_with_base_check_and_media_only_shrinkage() {
        let s = |list: &[&str]| list.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
        let base = extensions();
        let prior = s(&[
            EXT_REMEMBER_DEVICE,
            EXT_HOST_PRIVACY_PAUSE,
            EXT_VIDEO_HEVC,
            EXT_AUDIO_OPUS,
        ]);
        let ok = |b: &[String], e: &[String]| is_resume_extensions_compatible(&base, &prior, b, e);
        // Identical lists pass.
        assert!(ok(&base, &prior));
        // Dropping media extensions during the grace window passes.
        assert!(ok(
            &base,
            &s(&[EXT_REMEMBER_DEVICE, EXT_HOST_PRIVACY_PAUSE, EXT_AUDIO_OPUS])
        ));
        assert!(ok(
            &base,
            &s(&[EXT_REMEMBER_DEVICE, EXT_HOST_PRIVACY_PAUSE])
        ));
        // Dropping a security/control extension fails closed.
        assert!(!ok(
            &base,
            &s(&[EXT_REMEMBER_DEVICE, EXT_VIDEO_HEVC, EXT_AUDIO_OPUS])
        ));
        // Adding any extension (including media) during resume fails closed.
        assert!(!ok(
            &base,
            &s(&[
                EXT_REMEMBER_DEVICE,
                EXT_HOST_PRIVACY_PAUSE,
                EXT_VIDEO_HEVC,
                EXT_AUDIO_OPUS,
                EXT_QUIC_TRANSPORT,
            ])
        ));
        // Reordering or duplicating security extras fails closed.
        assert!(!ok(
            &base,
            &s(&[EXT_HOST_PRIVACY_PAUSE, EXT_REMEMBER_DEVICE])
        ));
        assert!(!ok(
            &base,
            &s(&[
                EXT_REMEMBER_DEVICE,
                EXT_REMEMBER_DEVICE,
                EXT_HOST_PRIVACY_PAUSE
            ])
        ));
        // Base extensions are part of the contract: any change fails closed.
        let mut shrunk_base = base.clone();
        shrunk_base.retain(|e| e != EXT_VIRTUAL_DISPLAY);
        assert!(!ok(&shrunk_base, &prior));
        let mut reordered = base.clone();
        reordered.swap(0, 1);
        assert!(!ok(&reordered, &prior));
    }

    #[tokio::test]
    async fn await_subscription_preserves_hevc_gate_across_resets() {
        let hevc = EncodedFrame {
            sequence: 1,
            monitor_id: 0,
            width: 16,
            height: 16,
            timestamp_ms: 1,
            codec: VideoCodec::HevcAnnexB,
            is_keyframe: true,
            rects: vec![],
            payload: vec![0, 0, 0, 1, 0x26, 0x01],
        };
        let hevc_wire = split_encoded_frame_chunks_tagged(&hevc, usize::MAX)
            .unwrap()
            .remove(0);

        for allow_hevc in [false, true] {
            let (mut host, mut viewer) = tokio::io::duplex(4096);
            let mut staged = super::super::test_session();
            if allow_hevc {
                staged.info.capabilities.push(EXT_VIDEO_HEVC.into());
            }
            // StateBarrier triggers update.reset -> recreates `*tagged`.
            write(
                &mut host,
                WireMessage::DesktopStateChanged {
                    epoch: 1,
                    desktop: DesktopKind::Default,
                    controllable: true,
                    uipi_blocked: false,
                },
            )
            .await
            .unwrap();
            write(&mut host, WireMessage::StateBarrier { epoch: 1 })
                .await
                .unwrap();
            host.write_all(&hevc_wire).await.unwrap();
            write(
                &mut host,
                WireMessage::ActiveMonitors {
                    monitor_ids: vec![0],
                    cause: MonitorChangeCause::Applied,
                    code: None,
                },
            )
            .await
            .unwrap();
            host.shutdown().await.unwrap();

            let mut tagged = tagged_assembler(allow_hevc);
            let res = await_subscription(&mut viewer, &[0], &mut tagged, &mut staged, None).await;
            assert_eq!(res.is_ok(), allow_hevc, "allow_hevc={allow_hevc}: {res:?}");
            assert_eq!(staged.first_video_received, allow_hevc);
        }
    }

    #[test]
    fn busy_host_retries_before_auth_for_ticket_and_remembered_device_only() {
        assert!(!transient("Host already connected"));
        let error = handshake_response(WireMessage::Error {
            code: ErrorCode::PeerRejected,
            message: "Host already connected".into(),
        })
        .unwrap_err();
        assert!(retryable_resume_error(&error, true, true));
        assert!(!retryable_resume_error(&error, true, false));
        assert!(!retryable_resume_error(&error, false, true));
        assert!(!retryable_resume_error(&error, false, false));

        // SessionResume ticket retries busy host before auth.
        let mut pending = recovery();
        assert!(pending.can_retry(&error));

        // Legacy session with neither ticket nor RememberedDevice stays terminal.
        pending.ticket = None;
        pending.can_remember_device = false;
        assert!(!pending.can_retry(&error));

        // RememberedDevice recovery (no ticket) retries busy host before auth.
        pending.can_remember_device = true;
        assert!(pending.can_retry(&error));

        // After auth starts, even RememberedDevice + ticket must never retry.
        pending.authenticating = true;
        assert!(!pending.can_retry(&error));
        pending.ticket = Some(Zeroizing::new("o".repeat(43)));
        assert!(!pending.can_retry(&error));
        assert!(!pending.can_retry("Connection closed"));

        assert_eq!(disconnect_hint(&error), Some("reconnect.declined"));
    }

    #[test]
    fn other_peer_rejections_remain_terminal_even_with_ticket_or_remembered_device() {
        let mut remembered = recovery();
        remembered.ticket = None;
        remembered.can_remember_device = true;
        for (message, hint) in [
            ("Connection declined", "reconnect.declined"),
            (HOST_RESTARTING, "reconnect.declined"),
            ("Connection closed", "reconnect.declined"),
            ("Host disabled", "host.disabled"),
            ("No authentication mode available", "auth.noModes"),
        ] {
            let error = handshake_response(WireMessage::Error {
                code: ErrorCode::PeerRejected,
                message: message.into(),
            })
            .unwrap_err();
            assert!(!retryable_resume_error(&error, true, true));
            assert!(!retryable_resume_error(&error, true, false));
            assert!(!remembered.can_retry(&error));
            assert_eq!(disconnect_hint(&error), Some(hint));
        }
        let told = |code, message: &str| {
            let message = message.into();
            disconnect_hint(&handshake_response(WireMessage::Error { code, message }).unwrap_err())
        };
        assert_eq!(
            told(ErrorCode::Internal, crate::host::SIGN_IN_DATA_UNAVAILABLE),
            Some("auth.dataUnavailable")
        );
        let desktop = |message| told(ErrorCode::DesktopAccessDenied, message);
        let capture = desktop("Screen capture unavailable");
        assert_eq!(capture, Some("desktop.captureUnavailable"));
        // A text that is not known is never shown.
        assert_eq!(desktop("C:\\secret"), Some("desktop.unavailable"));
        assert!(!retryable_resume_error("Peer not verified", true, true));
        assert!(!remembered.can_retry("Peer not verified"));
        assert!(!remembered.can_retry("Connection declined"));
        // Before authentication, transport losses are retryable with or without a ticket.
        assert!(retryable_resume_error("Connection closed", true, true));
        assert!(retryable_resume_error("Connection closed", true, false));
        assert!(remembered.can_retry("Connection closed"));
        assert!(!retryable_resume_error("Connection closed", false, false));
    }

    #[tokio::test(start_paused = true)]
    async fn initial_window_grace_preserves_reconnect_until_window_registers_or_expires() {
        let mut s = test_session();
        assert!(s.window_monitors.is_empty());
        assert!(!s.has_live_or_pending_window());

        s.awaiting_initial_window_until = Some(Instant::now() + Duration::from_secs(10));
        assert!(s.has_live_or_pending_window());

        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(s.has_live_or_pending_window());

        // Grace expires cleanly if no viewer window ever registers.
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(!s.has_live_or_pending_window());

        // Registering the first window clears the grace so closing it ends reconnect immediately.
        s.awaiting_initial_window_until = Some(Instant::now() + Duration::from_secs(10));
        s.install_windows(
            WindowMonitors::from([("viewer-s-w0".into(), vec![0])]),
            vec![0],
        );
        assert!(s.awaiting_initial_window_until.is_none());
        assert!(s.has_live_or_pending_window());
        s.window_monitors.clear();
        assert!(!s.has_live_or_pending_window());

        // restore_display succeeds during initial-window grace (empty prior_ids) even without VDD.
        let mut old = test_session().info;
        old.capabilities.retain(|c| c != EXT_VIRTUAL_DISPLAY);
        old.open_monitor_ids.clear();
        let fresh = old.clone();
        let (mut host, mut viewer) = tokio::io::duplex(4096);
        let mid = fresh.active_monitor_id;
        write(&mut host, ready()).await.unwrap();
        write(&mut host, WireMessage::StateBarrier { epoch: 1 })
            .await
            .unwrap();
        write(
            &mut host,
            WireMessage::ActiveMonitors {
                monitor_ids: vec![mid],
                cause: MonitorChangeCause::Applied,
                code: None,
            },
        )
        .await
        .unwrap();
        let restored = restore_display(&mut viewer, &old, fresh, &[])
            .await
            .unwrap();
        assert_eq!(restored.ids, [mid]);
    }

    #[tokio::test]
    async fn restore_keeps_the_latest_pointer_of_each_screen() {
        let cursor = |monitor_id, baked_in_video, shape| WireMessage::HostCursorState {
            monitor_id,
            baked_in_video,
            shape: Some(shape),
        };
        let paused = |paused| WireMessage::HostPrivacyState { paused, epoch: 1 };
        use RemoteCursorShape::{Default as Arrow, EwResize, NsResize};
        let begin = [ready(), WireMessage::StateBarrier { epoch: 1 }];
        for (messages, expected) in [
            (
                // The first one belongs to an older state of the desktop.
                vec![
                    cursor(0, true, NsResize),
                    begin[0].clone(),
                    begin[1].clone(),
                    cursor(0, false, NsResize),
                    cursor(9, false, NsResize),
                    cursor(0, false, EwResize),
                    applied(&[0]),
                ],
                vec![(0, (false, Some(EwResize)))],
            ),
            (
                vec![
                    begin[0].clone(),
                    begin[1].clone(),
                    cursor(0, true, Arrow),
                    paused(true),
                ],
                vec![],
            ),
        ] {
            let (mut host, mut viewer) = tokio::io::duplex(4096);
            let mut staged = test_session();
            for cap in [EXT_HOST_CURSOR_STATE, EXT_HOST_PRIVACY_PAUSE] {
                staged.info.capabilities.push(cap.into());
            }
            for message in messages {
                write(&mut host, message).await.unwrap();
            }
            let ids = await_subscription(
                &mut viewer,
                &[0],
                &mut tagged_assembler(false),
                &mut staged,
                None,
            )
            .await;
            assert_eq!(ids.unwrap(), [0]);
            let kept: Vec<_> = staged.restored_cursors.into_iter().collect();
            assert_eq!(kept, expected);
        }
    }
}
