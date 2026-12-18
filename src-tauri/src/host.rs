//! Interactive desktop bridge. Never switch to another user's or a secure desktop.
use crate::{
    commands::{finish, session_changed},
    state::*,
    storage,
    transport::*,
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tailnet_desk_capture::MultiMonitorCaptureManager;
use tailnet_desk_input::{
    ClipboardImageData, ClipboardPayload, InputError, InputInjector, PendingReleaseQueue,
    VirtualDesktopBounds, Win32InputInjector,
};
use tailnet_desk_protocol::*;
use tailnet_desk_service::{
    query_active_input_desktop, DeviceAttempt, DeviceAuth, DeviceSession, RememberOffer,
};
use tailnet_desk_tailnet::{
    CliTailscaleClient, TailnetTlsListener, TailnetTlsStream, TailscaleClient, VerifiedPeer,
};
use tauri::{AppHandle, Emitter, Manager};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::{mpsc, oneshot, watch, Semaphore},
    task::JoinSet,
    time::{timeout, timeout_at, Instant},
};
use zeroize::Zeroizing;

pub(crate) mod bridge;
mod desktop;
mod hotkey;
pub(crate) mod privacy;
mod video;
use desktop::{apply_subscription, SessionSnapshot};

pub(crate) fn request_local(app: &AppHandle, state: &AppState, enabled: bool) -> R<u64> {
    let mut pending = state
        .pending_device_reset
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let failed = "[td:auth.rememberUnavailable] Device access unavailable";
    if enabled {
        let store = crate::device_access::local_store(app)?;
        if *pending {
            let _guard = store.invalidate_device_grants().map_err(|_| failed)?;
        }
        store.finish_device_reset().map_err(|_| failed)?;
        *pending = false;
        state.begin_host(true)
    } else {
        let generation = state.begin_host(false)?;
        *pending = true;
        crate::device_access::local_store(app)?
            .retire_after_stop()
            .map_err(|_| failed)?;
        *pending = false;
        Ok(generation)
    }
}

pub async fn enable(app: AppHandle, state: AppState, g: u64) -> R<HostConfigDto> {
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
        if s.host_generation != g {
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
    if blocking(bridge::service_running).await? || state.lock()?.host_generation != g {
        return Err("Host request superseded".into());
    }
    let listener = TailnetTlsListener::bind((scope.ip, DEFAULT_PORT).into(), identity)
        .await
        .map_err(|e| e.to_string())?;
    let (stop, mut stopped) = oneshot::channel();
    let config = state.lock()?.commit_host(
        g,
        Host {
            scope: scope.clone(),
            generation: g,
            fingerprint: fingerprint.clone(),
            _stop: stop,
        },
    )?;
    tokio::spawn(async move {
        let listener = Arc::new(listener);
        let preauth = Arc::new(Semaphore::new(4));
        let mut clients = JoinSet::new();
        let monitor = monitor_scope(&scope);
        tokio::pin!(monitor);
        loop {
            tokio::select! {
                biased;
                _ = &mut stopped => break,
                _ = &mut monitor => break,
                _ = clients.join_next(), if !clients.is_empty() => {},
                accepted = listener.accept_tcp() => {
                    let Ok((socket, local, remote)) = accepted else {
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        continue;
                    };
                    // Never queue unlimited handshakes behind a stalled client.
                    let Ok(permit) = preauth.clone().try_acquire_owned() else { continue };
                    let listener = listener.clone();
                    let network = scope.network.clone();
                    let app = app.clone();
                    let fingerprint = fingerprint.clone();
                    clients.spawn(async move {
                        let (mut stream, peer) = listener.finish_accept(socket, local, remote).await
                            .map_err(|_| "TLS handshake failed")?;
                        drop(listener);
                        if peer.tailnet_name != network || peer.is_expired(now_unix()?) {
                            return Err("Invalid peer".into());
                        }
                        let first = timeout(Duration::from_secs(5), auth_read(&mut stream))
                            .await.map_err(|_| "Hello timeout")??;
                        if matches!(first, WireMessage::FileStreamAttach { .. }) {
                            drop(permit);
                            return crate::files::attach(&app, stream, peer, first).await;
                        }
                        incoming(&app, g, stream, peer, &fingerprint, first, permit).await
                    });
                }
            }
        }
        // Abort attached streams too. The incoming guard unwinds held input.
        clients.shutdown().await;
        let state = app.state::<AppState>();
        if let Ok(mut s) = state.lock() {
            if s.host.as_ref().is_some_and(|h| h.generation == g) {
                s.reconcile(None);
            }
        }
        crate::commands::host_changed(&app);
    });
    Ok(config)
}

async fn monitor_scope(scope: &Scope) {
    loop {
        tokio::time::sleep(Duration::from_secs(30)).await;
        for delay in [0, 1, 2, 5] {
            if delay != 0 {
                tokio::time::sleep(Duration::from_secs(delay)).await;
            }
            let result = blocking(move || {
                let client = CliTailscaleClient::new();
                Scope::new(&client.verified_local_status().map_err(|e| e.to_string())?)
            })
            .await;
            match result {
                Ok(observed) if observed == *scope => break,
                Ok(_) => return,
                Err(_) if delay == 5 => return,
                Err(_) => continue,
            }
        }
    }
}

async fn approval_reply(
    reader: &mut (impl AsyncRead + Unpin),
    reply: oneshot::Receiver<ApprovalDecision>,
) -> R<ApprovalDecision> {
    // No further wire data is legal until the AuthResponse. EOF and early data revoke the request.
    let mut byte = [0];
    tokio::select! {
        biased;
        _=reader.read(&mut byte)=>Err("Connection closed".into()),
        result=reply=>Ok(result.unwrap_or_default())
    }
}

async fn authorize(
    app: &AppHandle,
    peer: &VerifiedPeer,
    g: u64,
    auth: &mut DeviceAuth,
    pin: Option<Zeroizing<String>>,
    stream: &mut TailnetTlsStream,
    retry_after: &mut Option<u32>,
) -> R<AuthStatus> {
    let state = app.state::<AppState>();
    let mode = auth.mode;
    if mode == AuthMode::RememberedDevice {
        return Ok(auth.verify(pin.as_deref().map(String::as_str), now_unix()?));
    }
    if mode == AuthMode::HostApprovalPopup {
        let (dto, reply) = state.approval(peer.clone(), g, auth.can_remember(), auth.view_only)?;
        if let Some(w) = app.get_webview_window("main") {
            let _ = w.show();
            let _ = w.unminimize();
            let _ = w.set_focus();
        }
        let result = match app.emit_to("main", "tailnet://approval-requested", &dto) {
            Ok(()) => approval_reply(stream, reply).await,
            Err(_) => Err("Approval unavailable".into()),
        };
        if result.is_err() {
            let _ = state.respond_approval(&dto.request_id, false, false);
        }
        return Ok(auth.approve(result?));
    }
    if mode != AuthMode::UnattendedPin {
        return Ok(AuthStatus::Rejected);
    }
    let Some(pin) = pin.filter(|s| s.len() <= 64) else {
        return Ok(AuthStatus::Rejected);
    };
    let (version, credential) = {
        let s = state.lock()?;
        let Some((scope, value)) = &s.credential else {
            return Ok(AuthStatus::Rejected);
        };
        if !s
            .host
            .as_ref()
            .is_some_and(|h| h.scope == *scope && h.generation == g)
        {
            return Ok(AuthStatus::Rejected);
        }
        (s.pin_generation, value.clone())
    };
    let original = credential.clone();
    let limiter = state.limiter.clone();
    let verified = peer.clone();
    let permit = state
        .pin_gate
        .clone()
        .try_acquire_owned()
        .map_err(|_| "PIN verification busy")?;
    let result = blocking(move || {
        let _permit = permit;
        Ok(limiter
            .lock()
            .map_err(|_| "Limiter unavailable")?
            .verify_peer_pin(&verified, &credential, &pin, now_unix()?))
    })
    .await?;
    let current = state.lock()?;
    Ok(match result {
        Ok(true)
            if current.pin_generation == version
                && current
                    .credential
                    .as_ref()
                    .is_some_and(|(_, value)| Arc::ptr_eq(value, &original)) =>
        {
            AuthStatus::Accepted
        }
        Err(delay) => {
            *retry_after = Some(u32::try_from(delay).unwrap_or(u32::MAX));
            AuthStatus::RateLimited
        }
        _ => AuthStatus::Rejected,
    })
}

// The outer listener can cancel this future during any await. Keep the slot
// occupied until the input guard has released the previous session's keys.
struct IncomingSession<'a>(&'a AppHandle, Option<String>);
impl Drop for IncomingSession<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.1.take() {
            finish(self.0, &id);
        }
    }
}

impl IncomingSession<'_> {
    fn disconnected(&mut self, generation: u64) -> R<()> {
        let Some(id) = self.1.as_deref() else {
            return Ok(());
        };
        if query_active_input_desktop().ok() != Some(DesktopKind::Default) {
            return Ok(());
        }
        let state = self.0.state::<AppState>();
        let (slot, info) = {
            let mut inner = state.lock()?;
            let Some(waiting) = inner.wait_for_resume(id, generation) else {
                return Ok(());
            };
            state.transfers.stop_session(id);
            waiting
        };
        self.1 = None;
        let app = self.0.clone();
        tokio::spawn(async move {
            tokio::time::sleep_until(slot.deadline).await;
            let expired = app
                .state::<AppState>()
                .lock()
                .ok()
                .and_then(|mut s| s.expire_slot(&slot));
            if let Some(info) = expired {
                session_changed(&app, &info);
            }
        });
        session_changed(self.0, &info);
        Ok(())
    }
}

async fn incoming(
    app: &AppHandle,
    g: u64,
    mut stream: TailnetTlsStream,
    peer: VerifiedPeer,
    fp: &str,
    first: WireMessage,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> R<()> {
    let state = app.state::<AppState>();
    let WireMessage::Hello {
        protocol_version,
        peer_id,
        capabilities,
        extensions: offered,
        extra_extensions: extra,
        ..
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
    let selected = negotiate(&offered, &extra);
    let can_resume = selected.iter().any(|e| e == EXT_SESSION_RESUME);
    let offer = state.lock()?.offer_resume(&peer, g, can_resume)?;
    let (source, monitors) = blocking(|| {
        let mut source = MultiMonitorCaptureManager::new().map_err(|e| e.to_string())?;
        let monitors = source.list_monitors().map_err(|e| e.to_string())?;
        Ok((source, monitors))
    })
    .await?;
    if monitors.is_empty() && !selected.iter().any(|e| e == EXT_VIRTUAL_DISPLAY) {
        return Err("No monitor".into());
    }
    let mut modes = state.lock()?.config().auth_modes;
    if offer.is_some() {
        modes.insert(0, AuthMode::SessionResume);
    }
    let desktop = query_active_input_desktop().map_err(|e| e.to_string())?;
    if desktop != DesktopKind::Default {
        return Err("Interactive desktop unavailable".into());
    }
    let viewer_only = capabilities.contains(&Capability::ViewOnly);
    let device_attempt = if selected.iter().any(|ext| ext == EXT_REMEMBER_DEVICE) {
        let host_id = state
            .lock()?
            .host
            .as_ref()
            .and_then(|h| h.scope.self_peer_id.clone());
        let now = now_unix()?;
        crate::device_access::local_store(app)
            .ok()
            .and_then(|store| {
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
            auth_modes: modes,
            monitors: info.monitors.clone(),
            active_desktop: desktop,
            extensions,
            extra_extensions,
        },
    )
    .await?;
    let WireMessage::AuthRequest {
        mode, pin_or_token, ..
    } = timeout(Duration::from_secs(5), auth_read(&mut stream))
        .await
        .map_err(|_| "Authentication timeout")??
    else {
        return Err("Expected authentication".into());
    };
    let pin = pin_or_token.map(Zeroizing::new);
    let mut auth = DeviceAuth::new(mode, viewer_only, device_attempt);
    // Neither a partial handshake nor an auxiliary stream can monopolize
    // the sole desktop reservation. Approval still runs at most once.
    let mut owner = IncomingSession(app, None);
    let generation = state.lock()?.pin_generation;
    let mut reservation = None;
    let mut retry_after_secs = None;
    let status = if let Some(slot) = offer {
        drop(permit);
        if mode != AuthMode::SessionResume {
            let status = authorize(
                app,
                &peer,
                g,
                &mut auth,
                pin,
                &mut stream,
                &mut retry_after_secs,
            )
            .await?;
            if status == AuthStatus::Accepted
                && query_active_input_desktop().ok() == Some(DesktopKind::Default)
                && !peer.is_expired(now_unix()?)
            {
                let retired = state.lock()?.retire_waiting(&slot, &peer, g)?;
                session_changed(app, &retired);
                let initial = state.reserve()?;
                info.session_id = initial.id.clone();
                reservation = Some(initial);
            }
            status
        } else {
            info.session_id = slot.id.clone();
            let accepted = state.lock()?.consume_ticket(
                &slot,
                &peer,
                g,
                &info,
                &capabilities,
                pin.as_deref().map(String::as_str),
            )?;
            drop(pin);
            owner.1 = Some(slot.id);
            if accepted {
                AuthStatus::Accepted
            } else {
                AuthStatus::Rejected
            }
        }
    } else {
        let initial = state.reserve()?;
        drop(permit);
        info.session_id = initial.id.clone();
        reservation = Some(initial);
        authorize(
            app,
            &peer,
            g,
            &mut auth,
            pin,
            &mut stream,
            &mut retry_after_secs,
        )
        .await?
    };
    let valid = status == AuthStatus::Accepted
        && query_active_input_desktop().ok() == Some(DesktopKind::Default)
        && !peer.is_expired(now_unix()?)
        && state
            .lock()?
            .host
            .as_ref()
            .is_some_and(|h| h.generation == g);
    if !valid {
        write(
            &mut stream,
            WireMessage::AuthResponse {
                status: if status == AuthStatus::RateLimited {
                    status
                } else {
                    AuthStatus::Rejected
                },
                session_id: None,
                retry_after_secs,
                resume_token: None,
                remember_until_unix: None,
                reason: None,
            },
        )
        .await?;
        return Ok(());
    }
    let queue = PendingReleaseQueue::for_process();
    queue.retry_pending().map_err(|e| e.to_string())?;
    queue.set_desktop_epoch(0);
    let input = HostSessionGuard::new(Win32InputInjector::with_release_queue(queue));
    let (cancel, stopped) = oneshot::channel();
    let (responses, messages) = mpsc::channel(32);
    let (outbound, frames) = crate::clipboard::channel();
    let mut session = Session::new(info.clone(), Some(responses.clone()), cancel);
    let (devices, remember_offer) = auth.authenticated(now_unix()?);
    let remember_until_unix = remember_offer.as_ref().map(RememberOffer::until);
    session.devices = devices;
    session.peer = Some(peer.clone());
    session.host_input = Some(input.clone());
    session.clipboard = Some(outbound);
    let id = info.session_id.clone();
    if let Some(initial) = reservation {
        initial.activate_host(
            session,
            g,
            (mode == AuthMode::UnattendedPin).then_some(generation),
        )?;
        owner.1 = Some(id.clone());
    } else {
        state.lock()?.replace_waiting(session, g, generation)?;
    }
    if state.info(&id)?.is_none() || peer.is_expired(now_unix()?) {
        return Err("Session cancelled".into());
    }
    let (devices, info, privacy, curtain) = {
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
            s.host_display.connect(),
        )
    };
    let _hotkey = hotkey::Hotkey::start(app.clone(), id.clone());
    let mut token = can_resume
        .then(|| {
            state
                .lock()?
                .issue_ticket(&id, g, generation, &capabilities)
        })
        .transpose()?;
    session_changed(app, &info);
    write(
        &mut stream,
        WireMessage::AuthResponse {
            status: AuthStatus::Accepted,
            session_id: Some(id.clone()),
            retry_after_secs: None,
            resume_token: token.as_mut().map(|t| std::mem::take(&mut **t)),
            remember_until_unix,
            reason: None,
        },
    )
    .await?;
    tailnet_desk_input::wake_console_display(false);
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (ctl, commands) = mpsc::channel(16);
    let (clipboard, requests) = mpsc::channel(2);
    let (tx, rx) = video::channel();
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
        privacy,
        refresh: refresh.clone(),
        app,
        devices,
        remember_offer,
        responses: responses.clone(),
        current,
        clipboard,
        vdd,
    };
    let guard = input.clone();
    let supervisor = desktop::Supervisor {
        app,
        info: &info,
        input: &guard,
        responses: responses.clone(),
        snapshot,
        layouts: live,
        inventory: status,
    };
    let result = tokio::select! {
        biased;
        _ = stopped => Ok(()),
        r = reverify(peer) => r,
        r = supervisor.run(), if negotiated(&info,EXT_DESKTOP_STATE)=>r,
        r = async {
            if wait_for_restore {
                let _=timeout(Duration::from_secs(3),restored.changed()).await;
            }
            desktop::manage(app,&info,changes,inventory,responses.clone(),refresh.clone()).await
        },if negotiated(&info,EXT_VIRTUAL_DISPLAY)=>r,
        r = read_session_controls(&mut reader, &info, ctl, input,
            || query_active_input_desktop().ok() == Some(DesktopKind::Default), Some(connection), &refresh) => r,
        r = privacy::notices(curtain, responses.clone()), if negotiated(&info, EXT_HOST_CURTAIN) => r,
        r = video::host_write(&mut writer, rx, messages, bridge, app, &info, frames) => r,
        _ = clipboard_requests(app, requests) => Ok(()),
        _ = watch_clipboard(app, &id), if negotiated(&info, EXT_CLIPBOARD_SYNC) => Ok(()),
    };
    if result.as_ref().is_err_and(|e| transient(e)) {
        owner.disconnected(g)?;
    }
    result
}

async fn watch_clipboard(app: &AppHandle, id: &str) {
    let _ = crate::clipboard::watch(app, id, true).await;
    std::future::pending::<()>().await;
}

enum ClipboardRequest {
    Pull(crate::clipboard::Pull),
    Receive(crate::clipboard::Incoming),
}

// A busy clipboard must not stall heartbeats or spawn an unbounded number of
// decoders. Work is serialized and cancelled along with this transport.
async fn clipboard_requests(app: &AppHandle, mut requests: mpsc::Receiver<ClipboardRequest>) {
    while let Some(request) = requests.recv().await {
        match request {
            ClipboardRequest::Pull(pull) => crate::clipboard::serve_pull(app, pull).await,
            ClipboardRequest::Receive(payload) => {
                let _ = crate::clipboard::receive(app, payload).await;
            }
        }
    }
}

// Either the session owner or the reader may end first. Taking the injector
// synchronously prevents a late packet from pressing a key after teardown.
#[derive(Clone)]
pub(crate) struct HostSessionGuard(Arc<Mutex<Option<Box<dyn InputInjector>>>>);
impl HostSessionGuard {
    pub fn new(injector: impl InputInjector + 'static) -> Self {
        Self(Arc::new(Mutex::new(Some(Box::new(injector)))))
    }

    // A failed UP remains owned by the scoped queue. A short desktop switch can
    // begin and end between supervisor ticks, so the queue is authoritative too.
    fn release_or_defer(&self, can_hold: bool, interactive: impl FnOnce() -> bool) -> R<bool> {
        match self.with_input(|i| i.release_all_stuck_keys()) {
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
impl Drop for HostSessionGuard {
    fn drop(&mut self) {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut injector) = slot.take() {
            let _ = injector.release_all_stuck_keys();
        }
    }
}

const HOST_SOFT_IDLE: Duration = Duration::from_secs(3);
const HOST_IDLE: Duration = Duration::from_secs(30);

// At most one quality change and one key request. Ordered controls drain both
// before enqueueing, after the reader has enforced input policy locally.
#[derive(Default)]
struct PendingControls(std::collections::VecDeque<ControlCommand>);

impl PendingControls {
    fn coalesce(&mut self, ctl: &mpsc::Sender<ControlCommand>, mut cmd: ControlCommand) -> R<()> {
        if self.0.is_empty() {
            match ctl.try_send(cmd) {
                Ok(()) => return Ok(()),
                Err(mpsc::error::TrySendError::Closed(_)) => return Err("Capture stopped".into()),
                Err(mpsc::error::TrySendError::Full(full)) => cmd = full,
            }
        }
        if let Some(old) = self
            .0
            .iter_mut()
            .find(|old| std::mem::discriminant(*old) == std::mem::discriminant(&cmd))
        {
            *old = cmd;
        } else {
            self.0.push_back(cmd);
        }
        Ok(())
    }

    async fn drain(&mut self, ctl: &mpsc::Sender<ControlCommand>) -> R<()> {
        while !self.0.is_empty() {
            // Cancellation before reserve completes leaves the command intact.
            let slot = ctl.reserve().await.map_err(|_| "Capture stopped")?;
            slot.send(self.0.pop_front().unwrap());
        }
        Ok(())
    }

    async fn ordered(
        &mut self,
        ctl: &mpsc::Sender<ControlCommand>,
        cmd: ControlCommand,
        last: Instant,
    ) -> R<()> {
        timeout_at(last + HOST_IDLE, async {
            self.drain(ctl).await?;
            ctl.send(cmd)
                .await
                .map_err(|_| "Capture stopped".to_owned())
        })
        .await
        .map_err(|_| "Heartbeat lost")?
    }
}

async fn read_control_frame(
    reader: &mut (impl AsyncRead + Unpin),
    input: &HostSessionGuard,
    last: Instant,
    released: &mut bool,
) -> R<Option<Zeroizing<Vec<u8>>>> {
    let frame = session_packet(reader, 2_500_000);
    tokio::pin!(frame);
    // The pinned packet future owns any partially read header or body. Dropping
    // it at soft idle would parse the remaining payload as the next header.
    if !*released {
        let soft = last + HOST_SOFT_IDLE;
        if Instant::now() < soft {
            if let Ok(result) = timeout_at(soft, &mut frame).await {
                return result;
            }
        }
        input.release_or_defer(true, || {
            query_active_input_desktop().ok() == Some(DesktopKind::Default)
        })?;
        *released = true;
    }
    let hard = last + HOST_IDLE;
    if Instant::now() >= hard {
        return Err("Heartbeat lost".into());
    }
    timeout_at(hard, frame)
        .await
        .map_err(|_| "Heartbeat lost")?
}

async fn pong(responses: &mpsc::Sender<WireMessage>, timestamp_ms: u64) -> R<()> {
    // The writer runs alongside the reader, including during a display barrier.
    responses
        .send(WireMessage::Pong { timestamp_ms })
        .await
        .map_err(|_| "Session ended".into())
}

struct ControlContext<'a> {
    privacy: Arc<privacy::PrivacyGate>,
    refresh: Arc<AtomicBool>,
    app: &'a AppHandle,
    devices: DeviceSession,
    remember_offer: Option<RememberOffer>,
    responses: mpsc::Sender<WireMessage>,
    current: watch::Receiver<Arc<SessionSnapshot>>,
    vdd: mpsc::Sender<crate::display::Request>,
    clipboard: mpsc::Sender<ClipboardRequest>,
}

impl ControlContext<'_> {
    async fn reject_selection(&self, active_ids: &[u32]) -> R<()> {
        let reply = if active_ids.is_empty() {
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
        };
        self.responses
            .send(reply)
            .await
            .map_err(|_| "Session ended".into())
    }
    async fn request_display(
        &self,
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
        self.responses
            .send(WireMessage::VirtualDisplayResult {
                request_id: request.request_id,
                ok: false,
                monitor_id: None,
                code: Some(code.into()),
            })
            .await
            .map_err(|_| "Session ended".into())
    }
    fn receive_clipboard(&self, id: &str, payload: ClipboardPayload) {
        let state = self.app.state::<AppState>();
        if let Ok(item) = crate::clipboard::Incoming::admit(&state, id, true, payload) {
            let _ = self.clipboard.try_send(ClipboardRequest::Receive(item));
        }
    }

    fn reject_action(&self, code: ErrorCode) -> R<()> {
        self.responses
            .try_send(WireMessage::Error {
                code,
                message: "Quick action rejected".into(),
            })
            .map_err(|_| "Response queue full".into())
    }

    fn update_view(&self, id: &str, view_only: bool) -> R<()> {
        let state = self.app.state::<AppState>();
        let info = {
            let mut s = state.lock()?;
            s.ticket_view(id, view_only);
            let session = s.session(id)?;
            if session.info.view_only != view_only {
                session.revoke_clipboard();
            }
            if view_only {
                session.host_display.disable("viewOnly");
                session.info.host_curtain_active = false;
            }
            session.info.view_only = view_only;
            session.info.clone()
        };
        if view_only {
            state.transfers.stop_session(id);
        }
        session_changed(self.app, &info);
        Ok(())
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
        None,
        &AtomicBool::new(false),
    )
    .await
}

fn allowed_during_pause(message: &WireMessage) -> bool {
    matches!(
        message,
        WireMessage::Ping { .. }
            | WireMessage::AckState { .. }
            | WireMessage::Input(InputEvent::ReleaseAllKeys)
            | WireMessage::SessionControl(
                ControlCommand::Disconnect { .. } | ControlCommand::SetViewOnly { view_only: true }
            )
    )
}

async fn read_session_controls(
    reader: &mut (impl AsyncRead + Unpin),
    info: &SessionInfoDto,
    ctl: mpsc::Sender<ControlCommand>,
    input: HostSessionGuard,
    interactive: impl Fn() -> bool,
    mut context: Option<ControlContext<'_>>,
    refresh: &AtomicBool,
) -> R<()> {
    let mut current = Arc::new(SessionSnapshot::initial(info));
    let mut bounds = VirtualDesktopBounds::from_monitors(&current.monitors).ok();
    let desktop_state = negotiated(info, EXT_DESKTOP_STATE);
    let vdd = negotiated(info, EXT_VIRTUAL_DISPLAY);
    let mut view = info.view_only;
    let multi = negotiated(info, EXT_MULTI_MONITOR_STREAM);
    let can_move = multi && desktop_state && negotiated(info, EXT_MOVE_WINDOW);
    let (mut window_moves, worker) = tailnet_desk_service::window_move::WindowMoves::queue();
    tokio::pin!(worker);
    let mut actions = std::collections::VecDeque::new();
    let mut images = negotiated(info, EXT_CLIPBOARD_IMAGE).then(ClipboardImageAssembler::new);
    let mut last = Instant::now();
    let mut released = false;
    let privacy = context
        .as_ref()
        .map(|cx| cx.privacy.clone())
        .unwrap_or_default();
    let mut changes = privacy.subscribe();
    let mut pending = PendingControls::default();
    loop {
        let Some(bytes) = ({
            // Keep the same read (including its soft release deadline) across retries.
            let packet = read_control_frame(reader, &input, last, &mut released);
            tokio::pin!(packet);
            loop {
                tokio::select! {
                    biased;
                    _ = changes.changed() => {
                        window_moves.revoke();
                        if let Some(images) = images.as_mut() { images.clear(); }
                        pending.0.clear();
                    }
                    result = &mut worker => return result,
                    result = pending.drain(&ctl), if !pending.0.is_empty() => result?,
                    packet = &mut packet => break packet?,
                }
            }
        }) else {
            continue;
        };
        let generation = privacy.generation();
        let default = interactive();
        if !default && !desktop_state {
            break;
        }
        let mut held =
            !default || (desktop_state && !PendingReleaseQueue::for_process().is_empty());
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
            held |= session.desktop_held.get() || current.desktop != DesktopKind::Default;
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
                continue;
            }
            match assembler.push_wire_frame(&bytes) {
                Ok(Some(img)) => {
                    if let Some(cx) = &context {
                        cx.receive_clipboard(
                            &info.session_id,
                            ClipboardPayload::Image(ClipboardImageData {
                                width: img.width,
                                height: img.height,
                                png_bytes: img.png_bytes,
                            }),
                        );
                    }
                }
                Ok(None) => {}
                Err(_) => {
                    assembler.clear();
                    continue;
                }
            }
            last = Instant::now();
            released = false;
            continue;
        }
        let Some(message) = session_message(&bytes)? else {
            continue;
        };
        last = Instant::now();
        released = false;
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
                refresh: cx.refresh.clone(),
                responses: cx.responses.clone(),
            };
            let id = info.session_id.clone();
            let reply = blocking(move || op.execute(&state, &id, message)).await?;
            cx.responses
                .send(reply)
                .await
                .map_err(|_| "Session ended")?;
            continue;
        }
        if !privacy.permits(generation) && !allowed_during_pause(&message) {
            continue;
        }
        match message {
            WireMessage::WindowMove { request } if can_move => {
                let cx = context.as_ref().ok_or("Missing session")?;
                let scope = tailnet_desk_service::window_move::MoveScope {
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
                window_moves.submit(request, scope, &cx.responses, move || {
                    let latest = live.borrow().clone();
                    if !gate.permits(generation)
                        || latest.epoch != snapshot.epoch
                        || latest.active_ids != snapshot.active_ids
                        || latest.desktop != DesktopKind::Default
                        || latest.monitors != snapshot.monitors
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
                })?;
            }
            WireMessage::WindowMove { .. } => return Err("Window move was not negotiated".into()),
            WireMessage::RememberDevice { digest } if negotiated(info, EXT_REMEMBER_DEVICE) => {
                if let Some(cx) = &mut context {
                    let now = now_unix()?;
                    let expires_at_unix = cx
                        .remember_offer
                        .take()
                        .filter(|o| !held && !elevated && o.matches_view(view))
                        .and_then(|offer| offer.accept(&cx.devices, digest, now));
                    if expires_at_unix.is_some() {
                        crate::commands::host_changed(cx.app);
                    }
                    cx.responses
                        .send(WireMessage::RememberDeviceResult { expires_at_unix })
                        .await
                        .map_err(|_| "Session ended")?;
                }
            }
            WireMessage::Ping { timestamp_ms } => {
                if let Some(cx) = &context {
                    pong(&cx.responses, timestamp_ms).await?;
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
                if let Some(cx) = &context {
                    cx.reject_selection(&current.active_ids).await?;
                }
            }
            WireMessage::SessionControl(ControlCommand::SetViewOnly { view_only: true })
                if held =>
            {
                view = true;
                if let Some(cx) = &context {
                    cx.update_view(&info.session_id, true)?;
                }
                pending
                    .ordered(&ctl, ControlCommand::SetViewOnly { view_only: true }, last)
                    .await?;
            }
            WireMessage::RevealReceivedFile { transfer_id }
                if negotiated(info, EXT_REMOTE_FILE_REVEAL) =>
            {
                let cx = context.as_ref().ok_or("Missing session")?;
                if held || elevated || view || !interactive() {
                    let _ = cx
                        .responses
                        .try_send(WireMessage::RevealReceivedFileResult {
                            transfer_id,
                            ok: false,
                            reason: Some(transfer_reason::DESKTOP.into()),
                        });
                } else {
                    crate::files::handle_remote_reveal(
                        cx.app,
                        &info.session_id,
                        transfer_id,
                        cx.responses.clone(),
                    );
                }
            }
            msg @ WireMessage::HostFilePick { .. } if negotiated(info, EXT_HOST_FILE_PICKER) => {
                let cx = context.as_ref().ok_or("Missing session")?;
                if held || elevated || view {
                    if let WireMessage::HostFilePick { transfer_id, token } = msg {
                        drop(zeroize::Zeroizing::new(token));
                        let _ = cx.responses.try_send(WireMessage::FileAccept {
                            transfer_id,
                            accepted: false,
                            reason: Some(transfer_reason::DESKTOP.into()),
                            saved_name: None,
                            diag: None,
                        });
                    }
                } else {
                    crate::files::handle(cx.app, &info.session_id, msg)?;
                }
            }
            WireMessage::FilePullRequest { transfer_id, .. } => {
                if let Some(cx) = &context {
                    cx.responses
                        .send(WireMessage::FileCancel {
                            transfer_id,
                            reason: "File unavailable".into(),
                        })
                        .await
                        .map_err(|_| "Session ended")?;
                }
            }
            WireMessage::Input(InputEvent::ReleaseAllKeys) => {
                input.release_or_defer(desktop_state, &interactive)?;
            }
            _ if held => continue,
            WireMessage::Input(_) if elevated || bounds.is_none() || view => continue,
            WireMessage::Input(InputEvent::KeyChord { steps }) => {
                let cx = context.as_ref().ok_or("Missing session")?;
                if !negotiated(info, EXT_QUICK_ACTION_CHORD) {
                    return Err("Unnegotiated action".into());
                }
                let now = Instant::now();
                actions.retain(|&sent| now.duration_since(sent) < Duration::from_secs(1));
                if actions.len() >= 5 {
                    cx.reject_action(ErrorCode::RateLimited)?;
                    continue;
                }
                actions.push_back(now);
                if view {
                    cx.reject_action(ErrorCode::Unauthorized)?;
                    continue;
                }
                if bytes.len() > 2048 + FRAME_HEADER_LEN || !valid_action(&steps) {
                    cx.reject_action(ErrorCode::ProtocolMismatch)?;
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
                    cx.reject_action(ErrorCode::Internal)?;
                }
            }
            WireMessage::Input(event) => {
                if let InputEvent::MouseMove {
                    monitor_id,
                    norm_x,
                    norm_y,
                } = &event
                {
                    let allowed = current.active_ids.contains(monitor_id);
                    if !allowed
                        || !monitors.iter().any(|m| m.id == *monitor_id)
                        || !(0.0..=1.0).contains(norm_x)
                        || !(0.0..=1.0).contains(norm_y)
                    {
                        continue;
                    }
                }
                let Some(bounds) = &bounds else { continue };
                if let Err(e) = input.with_input(|i| {
                    if !privacy.permits(generation) {
                        Ok(())
                    } else {
                        match i.inject(&event, monitors, bounds) {
                            Err(InputError::InvalidBounds | InputError::MonitorNotFound(_)) => {
                                refresh.store(true, Ordering::Release);
                                Ok(())
                            }
                            result => result,
                        }
                    }
                }) {
                    if !desktop_state
                        || (interactive()
                            && PendingReleaseQueue::for_process().is_empty()
                            && !tailnet_desk_input::is_foreground_elevated())
                    {
                        return Err(e);
                    }
                }
            }
            WireMessage::SessionControl(ControlCommand::SetViewOnly { view_only }) => {
                if let Some(cx) = context
                    .as_ref()
                    .filter(|cx| !view_only && cx.devices.view_only())
                {
                    cx.responses
                        .send(WireMessage::Error {
                            code: ErrorCode::Unauthorized,
                            message: "Fresh approval required for control".into(),
                        })
                        .await
                        .map_err(|_| "Session ended")?;
                    continue;
                }
                if view_only {
                    window_moves.revoke();
                    if let Some(assembler) = images.as_mut() {
                        assembler.clear();
                    }
                    // Restrict the session immediately even if the native releases must wait.
                    input.release_or_defer(desktop_state, &interactive)?;
                }
                view = view_only;
                if let Some(cx) = &context {
                    cx.update_view(&info.session_id, view)?;
                }
                pending
                    .ordered(&ctl, ControlCommand::SetViewOnly { view_only }, last)
                    .await?;
            }
            WireMessage::SessionControl(cmd @ ControlCommand::SetActiveMonitors { .. })
                if multi =>
            {
                if !input.release_or_defer(desktop_state, &interactive)? {
                    if let Some(cx) = &context {
                        cx.reject_selection(&current.active_ids).await?;
                    }
                    continue;
                }
                pending.ordered(&ctl, cmd, last).await?;
            }
            WireMessage::SessionControl(cmd @ ControlCommand::SelectMonitor { monitor_id }) => {
                if !multi && !info.monitors.iter().any(|m| m.id == monitor_id) {
                    return Err("Unknown monitor".into());
                }
                if !input.release_or_defer(desktop_state, &interactive)? {
                    continue;
                }
                pending.ordered(&ctl, cmd, last).await?;
            }
            WireMessage::SessionControl(
                cmd @ (ControlCommand::SetQuality { .. } | ControlCommand::RequestKeyframe),
            ) => pending.coalesce(&ctl, cmd)?,
            WireMessage::ClipboardText { text, .. } => {
                if !view
                    && text.len() <= 1024 * 1024
                    && bytes.len() <= MAX_CLIPBOARD_TEXT_WIRE_BYTES
                {
                    if let Some(cx) = &context {
                        cx.receive_clipboard(&info.session_id, ClipboardPayload::Text(text));
                    }
                }
            }
            WireMessage::SessionControl(ControlCommand::RequestClipboard) => {
                if let Some(cx) = context
                    .as_ref()
                    .filter(|_| negotiated(info, EXT_CLIPBOARD_SYNC))
                {
                    if let Ok(pull) =
                        crate::clipboard::Pull::admit(&cx.app.state::<AppState>(), &info.session_id)
                    {
                        let _ = cx.clipboard.try_send(ClipboardRequest::Pull(pull));
                    }
                }
            }
            WireMessage::SessionControl(ControlCommand::SendSas) if desktop_state => {
                // Only the service can generate SAS. Keep the GUI session alive.
                if let Some(cx) = &context {
                    cx.reject_action(ErrorCode::DesktopAccessDenied)?;
                }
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
            _ => return Err("Unsupported or unauthorized command".into()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn approval_is_revoked_on_client_eof_before_reply() {
        let (client, mut server) = tokio::io::duplex(32);
        let (send, reply) = oneshot::channel();
        drop(client);
        assert_eq!(
            approval_reply(&mut server, reply).await.unwrap_err(),
            "Connection closed"
        );
        assert!(send.send(ApprovalDecision::Once).is_err());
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

    #[tokio::test(start_paused = true)]
    async fn pong_survives_a_full_state_queue() {
        let (responses, mut rx) = mpsc::channel(1);
        responses
            .try_send(WireMessage::StateBarrier { epoch: 9 })
            .unwrap();
        let ping = pong(&responses, 42);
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
            let start = Instant::now();
            let mut released = false;
            let read = read_control_frame(&mut rx, &input, start, &mut released);
            tokio::pin!(read);
            assert!(timeout(Duration::from_millis(2999), &mut read)
                .await
                .is_err());
            assert_eq!(count.load(Ordering::SeqCst), 0);
            assert!(timeout(Duration::from_millis(2), &mut read).await.is_err());
            assert_eq!(count.load(Ordering::SeqCst), 1);
            tx.write_all(&wire[cut..]).await.unwrap();
            let frame = read.await.unwrap().unwrap();
            let WireMessage::Ping {
                timestamp_ms: received,
            } = decode_wire_message(&frame).unwrap().0
            else {
                panic!("Missing ping")
            };
            let (responses, mut reply) = mpsc::channel(1);
            pong(&responses, received).await.unwrap();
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
        let err = read_control_frame(&mut rx, &input, start, &mut false)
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
            reconnect_max: 5,
            display_state: "ready".into(),
            uipi_blocked: false,
            can_add_virtual_display: false,
            can_remove_virtual_display: false,
            managed_virtual_ids: vec![],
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
            read_session_controls(&mut rx, &info, ctl, guard, || true, None, &refresh)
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
}
