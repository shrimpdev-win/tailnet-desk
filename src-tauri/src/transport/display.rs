//! Apply a display boundary under one session lock. Never take the window gate
//! from the reader: a pending window operation can be waiting on this socket.
use super::*;

pub(super) const CURSOR_EVENT: &str = "tailnet://host-cursor-state";

fn cursor_payload(
    id: &str,
    monitor_id: Option<u32>,
    baked: bool,
    shape: Option<RemoteCursorShape>,
) -> serde_json::Value {
    serde_json::json!({
        "sessionId": id,
        "monitorId": monitor_id,
        "bakedInVideo": baked,
        "shape": shape,
    })
}

pub(super) fn cursor_event(
    s: &mut Session,
    negotiated: bool,
    paused: bool,
    mid: u32,
    baked: bool,
    shape: Option<RemoteCursorShape>,
) -> R<Option<(String, serde_json::Value)>> {
    if !negotiated {
        return Err("Session ended".into());
    }
    if paused || s.desktop_held.get() || !s.info.monitors.iter().any(|m| m.id == mid) {
        return Ok(None);
    }
    if baked || shape.is_some_and(|shape| shape != RemoteCursorShape::Default) {
        s.host_cursors.insert(mid, (baked, shape));
    } else {
        s.host_cursors.remove(&mid);
    }
    Ok(s.owner(mid).map(|label| {
        (
            label.to_owned(),
            cursor_payload(&s.info.session_id, Some(mid), baked, shape),
        )
    }))
}

fn reset_cursor_with(
    id: &str,
    windows: &WindowMonitors,
    mut emit: impl FnMut(&str, &str, &serde_json::Value),
) {
    let payload = cursor_payload(id, None, false, None);
    for label in windows.keys() {
        emit(label, CURSOR_EVENT, &payload);
    }
}

pub(crate) fn reset_cursor_windows(app: &AppHandle, id: &str, windows: &WindowMonitors) {
    reset_cursor_with(id, windows, |label, event, payload| {
        let _ = app.emit_to(label, event, payload);
    });
}

pub(super) fn reset_host_cursor_state(app: &AppHandle, id: &str) {
    let state = app.state::<AppState>();
    let windows = state.lock().ok().and_then(|mut inner| {
        let s = inner.session(id).ok()?;
        s.host_cursors.clear();
        Some(s.window_monitors.clone())
    });
    if let Some(windows) = windows {
        reset_cursor_windows(app, id, &windows);
    }
}

/// The screens moved between windows, but the host still shows the same pointers.
pub(crate) fn show_cursors_again(app: &AppHandle, id: &str) {
    let state = app.state::<AppState>();
    let windows = state
        .lock()
        .ok()
        .and_then(|inner| inner.viewer(id).ok().map(|s| s.window_monitors.clone()));
    let Some(windows) = windows else { return };
    reset_cursor_windows(app, id, &windows);
    for label in windows.keys() {
        repeat_cursors(app, label, id);
    }
}

fn window_cursors(s: &Session, label: &str) -> Vec<serde_json::Value> {
    if s.info.privacy_paused || s.desktop_held.get() {
        return Vec::new();
    }
    let ids = s.window_monitors.get(label).map_or(&[][..], Vec::as_slice);
    let payload = |mid: &u32| {
        let &(baked, shape) = s.host_cursors.get(mid)?;
        Some(cursor_payload(&s.info.session_id, Some(*mid), baked, shape))
    };
    ids.iter().filter_map(payload).collect()
}

/// Tell a window the pointers of its screens. It ignores what came before it was ready.
pub(crate) fn repeat_cursors(app: &AppHandle, label: &str, id: &str) {
    let state = app.state::<AppState>();
    let cursors = state
        .lock()
        .ok()
        .and_then(|inner| inner.viewer(id).ok().map(|s| window_cursors(s, label)));
    for payload in cursors.unwrap_or_default() {
        let _ = app.emit_to(label, CURSOR_EVENT, payload);
    }
}

pub(super) fn emit_restored_cursors(
    app: &AppHandle,
    id: &str,
    cursors: std::collections::HashMap<u32, (bool, Option<RemoteCursorShape>)>,
) -> R<()> {
    let state = app.state::<AppState>();
    for (mid, (baked, shape)) in cursors {
        let event = {
            let mut inner = state.lock()?;
            let s = inner.session(id)?;
            cursor_event(s, true, s.info.privacy_paused, mid, baked, shape)?
        };
        if let Some((owner, payload)) = event {
            let _ = app.emit_to(owner, CURSOR_EVENT, payload);
        }
    }
    Ok(())
}

fn desktop_targets(session: &Session) -> Vec<String> {
    std::iter::once("main".to_owned())
        .chain(session.window_monitors.keys().cloned())
        .collect()
}

use crate::display::{
    resolve, DisplayModeResultDto, DisplayModesDto, Expected, HostCurtainStateDto, Reply,
};

pub(super) fn curtain(
    s: &mut Session,
    active: bool,
    allowed: bool,
    reason: Option<String>,
) -> R<HostCurtainStateDto> {
    if !s.info.capabilities.iter().any(|c| c == EXT_HOST_CURTAIN) {
        return Err("Unnegotiated curtain".into());
    }
    s.info.host_curtain_active = active;
    s.info.can_host_curtain = allowed;
    s.info.host_curtain_reason = reason.clone();
    Ok(HostCurtainStateDto {
        session_id: s.info.session_id.clone(),
        active,
        allowed,
        reason,
    })
}

fn require_privacy(s: &Session) -> R<()> {
    if !s
        .info
        .capabilities
        .iter()
        .any(|c| c == EXT_HOST_PRIVACY_PAUSE)
    {
        return Err("Unnegotiated privacy".into());
    }
    Ok(())
}

pub(super) fn apply_privacy(
    s: &mut Session,
    paused: bool,
    epoch: u64,
    last_epoch: &mut u64,
) -> R<Option<u64>> {
    // Both writers can queue a new layout before publishing its snapshot.
    // Until its barrier, a live notice can still carry the preceding epoch.
    // Held desktops publish first. Never advance the layout from a notice.
    let pending = s.display_acked_epoch < s.display_epoch
        && s.info.display_state != "desktopHeld"
        && epoch.checked_add(1) == Some(s.display_epoch);
    if epoch < *last_epoch || (epoch < s.display_epoch && !pending) {
        require_privacy(s)?;
        return Ok(None);
    }
    privacy(s, paused)?;
    *last_epoch = epoch;
    Ok(Some(epoch.max(s.display_epoch)))
}

pub(super) fn privacy(s: &mut Session, paused: bool) -> R<()> {
    require_privacy(s)?;
    // Both hosts can coalesce a pause and resume into one live notice.
    // Its epoch tracks layout. Retire old picker permits without disturbing
    // a pending layout ACK or repeating the normal pause cleanup.
    if !paused && !s.info.privacy_paused {
        s.desktop_generation += 1;
    }
    s.info.privacy_paused = paused;
    if paused {
        // An open native picker can return after sharing has resumed. Its permit
        // belongs to the desktop from before the pause, even on the same channel.
        s.leave_desktop();
        s.info.host_curtain_active = false;
        // No window may be told an old pointer from now on. The host sends them again later.
        s.host_cursors.clear();
        // A SelectMonitor sent before the first pause notice has no ACK.
        // Retain window ownership but replay it when sharing resumes.
        if s.change.is_some() || (!s.multi() && !s.info.open_monitor_ids.is_empty()) {
            s.restore_subscription = true;
            s.subscribed.clear();
        }
        // The connection is fine. The host only stops telling what became of it.
        if let Some((_, tx)) = s.vdd_request.take() {
            let _ = tx.send(Err("paused".into()));
        }
        s.display_requests.clear();
        s.reset_display();
        s.revoke_clipboard();
    }
    Ok(())
}

fn emit_targets(app: &AppHandle, labels: Vec<String>, name: &str, value: impl serde::Serialize) {
    for label in labels {
        let _ = app.emit_to(label, name, &value);
    }
}

pub(super) fn emit_desktop(app: &AppHandle, id: &str, name: &str, value: impl serde::Serialize) {
    let state = app.state::<AppState>();
    let labels = state
        .lock()
        .ok()
        .and_then(|inner| inner.viewer(id).ok().map(desktop_targets))
        .unwrap_or_default();
    emit_targets(app, labels, name, value);
}

pub(super) fn emit_viewers(app: &AppHandle, id: &str, name: &str, value: impl serde::Serialize) {
    let state = app.state::<AppState>();
    let labels: Vec<_> = state
        .lock()
        .ok()
        .and_then(|inner| {
            inner
                .viewer(id)
                .ok()
                .map(|s| s.window_monitors.keys().cloned().collect())
        })
        .unwrap_or_default();
    emit_targets(app, labels, name, value);
}

pub(super) fn emit_privacy(app: &AppHandle, id: &str, paused: bool, epoch: u64) {
    emit_viewers(
        app,
        id,
        "tailnet://host-privacy-changed",
        serde_json::json!({"sessionId":id,"paused":paused,"epoch":epoch}),
    );
}

pub(super) fn feature(
    app: &AppHandle,
    id: &str,
    message: WireMessage,
    privacy_epoch: &mut u64,
) -> R<Option<bool>> {
    let state = app.state::<AppState>();
    let mut inner = state.lock()?;
    let s = inner.session(id)?;
    let modes = s.info.capabilities.iter().any(|c| c == EXT_DISPLAY_MODE);
    match message {
        WireMessage::DisplayModes {
            request_id,
            monitor_id,
            current,
            original,
            modes: options,
            ok,
            code,
        } if modes => {
            let value = DisplayModesDto {
                session_id: id.into(),
                request_id: request_id.clone(),
                monitor_id,
                current,
                original,
                modes: options,
                ok,
                code,
            };
            resolve(
                s,
                &request_id,
                Expected::List(monitor_id),
                Reply::List(value),
            );
        }
        WireMessage::DisplayModeResult {
            request_id,
            monitor_id,
            ok,
            pending_confirm,
            confirm_secs,
            reverted,
            has_original,
            current,
            code,
        } if modes => {
            let value = DisplayModeResultDto {
                session_id: id.into(),
                request_id: request_id.clone(),
                monitor_id,
                ok,
                pending_confirm,
                confirm_secs,
                reverted,
                has_original,
                current,
                code,
            };
            resolve(
                s,
                &request_id,
                Expected::Mode(monitor_id),
                Reply::Mode(value.clone()),
            );
            let owner = s.owner(monitor_id).map(str::to_owned);
            drop(inner);
            if let Some(label) = owner {
                let _ = app.emit_to(label, "tailnet://display-mode-changed", value);
            }
        }
        WireMessage::HostCurtainState {
            request_id,
            active,
            allowed,
            reason,
        } => {
            let value = curtain(s, active, allowed, reason)?;
            if let Some(key) = request_id {
                resolve(s, &key, Expected::Curtain, Reply::Curtain(value.clone()));
            }
            let info = s.info.clone();
            drop(inner);
            emit_viewers(app, id, "tailnet://host-curtain-changed", value);
            session_changed(app, &info);
        }
        WireMessage::HostPrivacyState { paused, epoch } => {
            let Some(epoch) = apply_privacy(s, paused, epoch, privacy_epoch)? else {
                return Ok(None);
            };
            s.notify_display();
            if !paused {
                crate::device_access::resume_enrollment(s);
            }
            let info = s.info.clone();
            drop(inner);
            if paused {
                state.transfers.stop_session(id);
            }
            reset_host_cursor_state(app, id);
            emit_privacy(app, id, paused, epoch);
            session_changed(app, &info);
            if !paused {
                crate::viewer::resume_subscription(app, id)?;
            }
            return Ok(Some(paused));
        }
        _ => return Err("Unnegotiated display response".into()),
    }
    Ok(None)
}

/// What the host has to hear again behind the ACK of a new desktop.
struct Replay {
    /// Always this socket's sender.
    tx: mpsc::Sender<WireMessage>,
    quality: bool,
    codec: bool,
}

impl Replay {
    /// Each message is made when there is room for it. The user can have chosen something else
    /// while it waited.
    fn send(&mut self, s: &mut Session, permit: mpsc::OwnedPermit<WireMessage>) {
        if std::mem::take(&mut self.quality) {
            s.replay_quality(permit);
            return;
        }
        self.codec = false;
        if s.info.hevc_locked || s.info.video_codec_preference != VideoCodecPreference::Auto {
            let codec = crate::state::codec::resumed_codec(&s.info, s.hevc_negotiated());
            if let Some(replay) = codec.replay {
                permit.send(replay);
                s.codec_feedback.codec_sent();
            }
        }
    }

    fn is_owed(&self) -> bool {
        self.quality || self.codec
    }

    /// Waits for room without the lock of the sessions.
    async fn finish(mut self, state: &AppState, id: &str) {
        while self.is_owed() {
            let Ok(permit) = self.tx.clone().reserve_owned().await else {
                return;
            };
            let Ok(mut inner) = state.lock() else { return };
            let Ok(s) = inner.session(id) else { return };
            // Another connection has told its host everything itself.
            if !s
                .sender
                .as_ref()
                .is_some_and(|tx| tx.same_channel(&self.tx))
            {
                return;
            }
            self.send(s, permit);
        }
    }
}

fn commit_ack(s: &mut Session, permit: mpsc::OwnedPermit<WireMessage>, ack: WireMessage) -> Replay {
    let tx = permit.send(ack);
    let owed = !s.desktop_held.get() && s.display_acked_epoch < s.display_epoch;
    let mut replay = Replay {
        tx,
        quality: owed,
        codec: owed,
    };
    // Queue behind the ACK before waking subscribers. Only wait for capacity
    // after releasing the session lock.
    while replay.is_owed() {
        let Ok(permit) = replay.tx.clone().try_reserve_owned() else {
            break;
        };
        replay.send(s, permit);
    }
    s.display_acked_epoch = s.display_epoch;
    if s.display_epoch == 0 {
        s.clipboard_screen = crate::clipboard::Screen::Announced;
    }
    crate::device_access::after_desktop_ack(s);
    replay
}

/// What the windows are told of a session.
struct Shown {
    info: SessionInfoDto,
    epoch: u64,
    held: bool,
    targets: Vec<String>,
}

impl Shown {
    fn of(s: &Session) -> Self {
        Self {
            info: s.info.clone(),
            epoch: s.display_epoch,
            held: s.desktop_held.get(),
            targets: desktop_targets(s),
        }
    }
}

/// The user can have chosen something else while the replay waited for room. `None` if
/// another connection has taken over, which tells the windows itself.
async fn shown_after(replay: Replay, state: &AppState, id: &str) -> Option<Shown> {
    let tx = replay.tx.clone();
    replay.finish(state, id).await;
    let inner = state.lock().ok()?;
    let s = inner.viewer(id).ok()?;
    s.sender
        .as_ref()
        .is_some_and(|sender| sender.same_channel(&tx))
        .then(|| Shown::of(s))
}

/// Returns whether the video starts anew, and whether a clipboard item that is still
/// arriving has become void.
pub(super) async fn apply(app: &AppHandle, id: &str, msg: WireMessage) -> R<(bool, bool)> {
    let state = app.state::<AppState>();
    let permit_barrier = matches!(msg, WireMessage::StateBarrier { .. });
    let permit = if permit_barrier {
        let tx = state
            .lock()?
            .viewer(id)?
            .sender
            .clone()
            .ok_or("Session ended")?;
        Some(tx.reserve_owned().await.map_err(|_| "Session ended")?)
    } else {
        None
    };
    let (mut shown, held, stop_files, reset, revoked, closed, replay) = {
        let mut inner = state.lock()?;
        let s = inner.session(id)?;
        let Some(change) = transition(s, msg)? else {
            return Ok((false, false));
        };
        let replay = if let Some(ack) = change.ack {
            Some(commit_ack(s, permit.ok_or("Missing ACK permit")?, ack))
        } else {
            None
        };
        s.notify_display();
        let held = s.desktop_held.get();
        (
            Some(Shown::of(s)),
            held,
            (held && !s.layout_pause) || s.info.active_desktop != DesktopKind::Default,
            change.reset,
            change.clipboard_revoked,
            change.closed,
            replay,
        )
    };
    if let Some(replay) = replay {
        shown = shown_after(replay, &state, id).await;
    }
    if reset || held {
        reset_host_cursor_state(app, id);
    }
    if stop_files {
        state.transfers.stop_session(id);
    }
    for label in closed {
        crate::viewer::destroy(app, &label);
    }
    if let Some(Shown {
        info,
        epoch,
        held,
        targets,
    }) = shown
    {
        let can_control = !held
            && !info.privacy_paused
            && !info.view_only
            && !info.uipi_blocked
            && info.display_state == "ready";
        let event = serde_json::json!({
            "sessionId": id, "desktop":info.active_desktop, "displayState":info.display_state,
            "controllable":can_control,"uipiBlocked":info.uipi_blocked,"epoch":epoch
        });
        for label in targets {
            let _ = app.emit_to(label, "tailnet://desktop-state", &event);
        }
        session_changed(app, &info);
    }
    if permit_barrier {
        crate::viewer::resume_subscription(app, id)?;
    }
    Ok((reset, revoked))
}

pub(super) struct Update {
    pub reset: bool,
    clipboard_revoked: bool,
    pub ack: Option<WireMessage>,
    closed: Vec<String>,
}

// Initial login and resume must interpret the same epoch and barrier identically.
pub(super) fn transition(s: &mut Session, msg: WireMessage) -> R<Option<Update>> {
    let mut closed = vec![];
    let mut reset = false;
    let mut ack = None;
    let clipboard = s.clipboard_epoch;
    let supported = |name: &str| s.info.capabilities.iter().any(|e| e == name);
    let desktop_state = supported(EXT_DESKTOP_STATE);
    let dynamic = supported(EXT_VIRTUAL_DISPLAY);
    match msg {
        WireMessage::DesktopStateChanged {
            epoch,
            desktop,
            controllable: allowed,
            uipi_blocked,
        } if desktop_state => {
            if epoch < s.display_epoch {
                return Ok(None);
            }
            if epoch != s.display_epoch
                || desktop != s.info.active_desktop
                || (!allowed && !uipi_blocked && !s.desktop_held.get())
            {
                let first = epoch == 1
                    && s.clipboard_screen.waiting_initial(s)
                    && s.info.active_desktop == DesktopKind::Default
                    && desktop == DesktopKind::Default
                    && allowed
                    && !uipi_blocked
                    && !s.desktop_held.get()
                    && !s.info.privacy_paused;
                s.display_epoch = epoch;
                s.reset_display();
                s.revoke_clipboard();
                s.clipboard_screen = if first {
                    crate::clipboard::Screen::FirstDefault(clipboard)
                } else {
                    crate::clipboard::Screen::Announced
                };
                reset = true;
            }
            // A change of elevation on the same desktop has no new barrier.
            // Older hosts drop the frame they are sending when an elevated window
            // takes the front, so the next one has to start clean.
            reset |= uipi_blocked && !s.info.uipi_blocked;
            s.viewer_desktop(desktop, allowed, uipi_blocked);
            s.remember.observe_desktop(desktop);
        }
        WireMessage::MonitorLayoutChanged {
            epoch,
            monitors,
            active_ids,
            availability,
            managed_ids,
            can_add_virtual,
            vdd_unavailable_reason,
            can_remove_virtual,
        } if dynamic => {
            if epoch < s.display_epoch {
                return Ok(None);
            }
            validate_monitors(&monitors)?;
            if availability == DisplayAvailability::WaitingDisplay && !monitors.is_empty() {
                return Err("Invalid waiting layout".into());
            }
            let same_epoch = epoch == s.display_epoch;
            if epoch > s.display_epoch {
                s.clipboard_screen = crate::clipboard::Screen::Announced;
                s.display_epoch = epoch;
                s.pause_for_layout();
                s.winlogon_control = false;
                s.revoke_clipboard();
            }
            let next_display_state = match availability {
                DisplayAvailability::Ready if s.desktop_held.get() => "desktopHeld",
                DisplayAvailability::Ready => "ready",
                DisplayAvailability::WaitingDisplay => "waitingDisplay",
                DisplayAvailability::DesktopHeld => {
                    s.leave_desktop();
                    s.desktop_held.set(true);
                    s.winlogon_control = false;
                    "desktopHeld"
                }
            };
            // Policy probes may carry the active set from before the latest subscription ACK.
            let policy_only = same_epoch
                && monitors == s.info.monitors
                && (active_ids == s.subscribed || s.validate_ids(&s.subscribed).is_ok())
                && next_display_state == s.info.display_state
                && availability != DisplayAvailability::DesktopHeld;
            if !policy_only {
                reset = true;
                s.reset_display();
                s.info.monitors = monitors;
                s.info.display_state = next_display_state.into();
            }
            s.info.managed_virtual_ids = managed_ids;
            s.info.can_add_virtual_display =
                can_add_virtual && s.info.active_desktop == DesktopKind::Default;
            s.info.vdd_unavailable_reason = vdd_unavailable_reason.filter(|_| !can_add_virtual);
            s.info.can_remove_virtual_display =
                can_remove_virtual && s.info.active_desktop == DesktopKind::Default;
            if !policy_only {
                // During a paused reconnect the host only knows the default output.
                // Preserve surviving local owners until their subscription can be replayed.
                let desired: Vec<_> = s
                    .info
                    .open_monitor_ids
                    .iter()
                    .copied()
                    .filter(|mid| s.info.monitors.iter().any(|m| m.id == *mid))
                    .collect();
                if s.restore_subscription && !desired.is_empty() {
                    closed = crate::viewer::reconcile_layout(s, &desired);
                    s.subscribed = active_ids;
                } else {
                    closed = crate::viewer::reconcile_layout(s, &active_ids);
                }
            }
        }
        WireMessage::StateBarrier { epoch } if desktop_state => {
            if epoch != s.display_epoch
                || !(s.info.active_desktop == DesktopKind::Default || s.winlogon_control)
            {
                return Ok(None);
            }
            // FIFO behind any old queued input. The host discards input through this ACK.
            ack = Some(WireMessage::AckState { epoch });
            // A barrier acknowledges ordering only. It cannot grant input permission.
        }
        WireMessage::VirtualDisplayResult {
            request_id,
            ok,
            monitor_id,
            code,
        } if dynamic => {
            if let Some((_, tx)) = s.vdd_request.take_if(|(request, _)| *request == request_id) {
                let _ = tx.send(if ok {
                    Ok(monitor_id)
                } else {
                    Err(code.unwrap_or_else(|| "displayUnavailable".into()))
                });
            }
            return Ok(None);
        }
        _ => return Err("Unnegotiated display message".into()),
    }

    Ok(Some(Update {
        reset,
        clipboard_revoked: s.clipboard_epoch != clipboard,
        ack,
        closed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn initial_ack_preserves_only_an_uninterrupted_default_grant() {
        use crate::clipboard::{awaiting_display_ack, Screen};

        for (desktop, allowed, first) in [
            (DesktopKind::Default, true, true),
            (DesktopKind::Default, false, false),
            (DesktopKind::Winlogon, true, false),
        ] {
            let mut s = test_session();
            s.info.capabilities.push(EXT_DESKTOP_STATE.into());
            let grant = s.clipboard_epoch;
            transition(
                &mut s,
                WireMessage::DesktopStateChanged {
                    epoch: 1,
                    desktop,
                    controllable: allowed,
                    uipi_blocked: false,
                },
            )
            .unwrap();
            assert_eq!(
                matches!(s.clipboard_screen, Screen::FirstDefault(old) if old == grant),
                first
            );
            tokio::time::advance(crate::viewer::INITIAL_BARRIER_WAIT).await;
            assert!(awaiting_display_ack(&s));
            if first {
                let barrier = transition(&mut s, WireMessage::StateBarrier { epoch: 1 })
                    .unwrap()
                    .unwrap()
                    .ack
                    .unwrap();
                assert!(awaiting_display_ack(&s));
                let (tx, mut rx) = mpsc::channel(8);
                let _ = commit_ack(&mut s, tx.try_reserve_owned().unwrap(), barrier);
                assert!(matches!(
                    rx.try_recv(),
                    Ok(WireMessage::AckState { epoch: 1 })
                ));
                assert!(!awaiting_display_ack(&s));
                s.revoke_clipboard();
                assert!(matches!(s.clipboard_screen, Screen::Announced));
            }
        }
    }

    async fn ack_after_pending_change() -> Session {
        let (tx, mut rx) = mpsc::channel(8);
        let mut s = test_session();
        for id in [1, 2] {
            s.info.monitors.push(MonitorInfo {
                id,
                is_primary: false,
                ..s.info.monitors[0].clone()
            });
        }
        s.display_epoch = 1;
        s.display_acked_epoch = 1;
        let (reply, pending) = oneshot::channel();
        s.begin_change(&[1], reply);
        transition(
            &mut s,
            WireMessage::DesktopStateChanged {
                epoch: 2,
                desktop: DesktopKind::Default,
                controllable: true,
                uipi_blocked: false,
            },
        )
        .unwrap();
        assert_eq!(
            pending.await.unwrap().unwrap_err(),
            crate::state::ChangeError::LayoutChanged
        );
        assert!(s.change.is_none());
        assert!(s.change_ids.is_empty());
        assert_eq!(s.stale_monitor_replies, 1);
        let ack = transition(&mut s, WireMessage::StateBarrier { epoch: 2 })
            .unwrap()
            .unwrap()
            .ack
            .unwrap();
        let replay = commit_ack(&mut s, tx.reserve_owned().await.unwrap(), ack);
        assert!(!replay.is_owed());
        assert_eq!(s.display_acked_epoch, 2);
        assert_eq!(rx.try_recv().unwrap(), WireMessage::AckState { epoch: 2 });
        s
    }

    #[test]
    fn an_elevated_window_restarts_the_video_and_keeps_the_clipboard() {
        let mut s = test_session();
        s.display_epoch = 1;
        let mut state = |epoch, uipi_blocked: bool| {
            let msg = WireMessage::DesktopStateChanged {
                epoch,
                desktop: DesktopKind::Default,
                controllable: !uipi_blocked,
                uipi_blocked,
            };
            let update = transition(&mut s, msg).unwrap().unwrap();
            (update.reset, update.clipboard_revoked)
        };
        assert_eq!(state(1, true), (true, false));
        assert_eq!(state(1, false), (false, false));
        assert_eq!(state(2, false), (true, true));
    }

    fn applied(s: &mut Session, id: u32) -> R<Option<Vec<u32>>> {
        active_monitors(
            s,
            &mut tagged_assembler(false),
            &[id],
            MonitorChangeCause::Applied,
            None,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn barrier_ack_allows_one_late_applied() {
        let mut s = ack_after_pending_change().await;
        assert_eq!(applied(&mut s, 1).unwrap(), Some(vec![0]));
        assert_eq!(s.subscribed, [1]);
        assert_eq!(s.stale_monitor_replies, 0);
        assert!(s.stale_monitor_replies_until.is_none());
        assert_eq!(
            applied(&mut s, 2).unwrap_err(),
            "Unexpected monitor response"
        );
        assert_eq!(s.subscribed, [1]);
    }

    #[tokio::test(start_paused = true)]
    async fn barrier_ack_late_applied_preserves_new_request() {
        let mut s = ack_after_pending_change().await;
        let (reply, mut pending) = oneshot::channel();
        s.begin_change(&[2], reply);
        assert_eq!(applied(&mut s, 1).unwrap(), Some(vec![0]));
        assert_eq!(s.subscribed, [1]);
        assert_eq!(pending.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert!(s.change.is_some());
        assert_eq!(s.change_ids, [2]);
        assert_eq!(s.stale_monitor_replies, 0);
        assert_eq!(applied(&mut s, 2).unwrap(), Some(vec![1]));
        assert_eq!(pending.await.unwrap().unwrap(), [2]);
        assert_eq!(s.subscribed, [2]);
        assert!(s.change.is_none());
        assert!(s.change_ids.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn barrier_ack_matching_applied_leaves_room_for_duplicate() {
        let mut s = ack_after_pending_change().await;
        let (reply, pending) = oneshot::channel();
        s.begin_change(&[1], reply);
        assert_eq!(applied(&mut s, 1).unwrap(), Some(vec![0]));
        assert!(s.change.is_none());
        assert_eq!(pending.await.unwrap().unwrap(), [1]);
        assert_eq!(applied(&mut s, 1).unwrap(), None);
        assert_eq!(s.stale_monitor_replies, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn barrier_ack_late_applied_expires() {
        let mut early = ack_after_pending_change().await;
        let mut late = ack_after_pending_change().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        assert_eq!(applied(&mut early, 1).unwrap(), Some(vec![0]));
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(
            applied(&mut late, 1).unwrap_err(),
            "Unexpected monitor response"
        );
        assert_eq!(late.stale_monitor_replies, 0);
        assert!(late.stale_monitor_replies_until.is_none());
        assert_eq!(late.subscribed, [0]);
    }

    fn quality(profile: QualityProfile, target_fps: u8) -> WireMessage {
        WireMessage::SessionControl(ControlCommand::SetQuality {
            profile,
            target_fps,
        })
    }

    #[test]
    fn minimized_layout_ack_without_replay_restores_manual_rate_once() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut s = test_session();
        s.sender = Some(tx.clone());
        let label = s.allocate_window().unwrap();
        let mid = s.info.active_monitor_id;
        s.install_windows([(label.clone(), vec![mid])].into(), vec![mid]);
        let profile = QualityProfile::SharpText;
        s.info.quality = profile;
        s.info.target_fps = 47;
        let now = std::time::Instant::now();
        s.window_minimized_at(&label, true, now - Duration::from_secs(3));
        s.retry_keyframe_at(now);
        assert_eq!(rx.try_recv().unwrap(), quality(profile, 1));

        let layout = WireMessage::MonitorLayoutChanged {
            epoch: 1,
            monitors: s.info.monitors.clone(),
            active_ids: vec![mid],
            availability: DisplayAvailability::Ready,
            managed_ids: vec![],
            can_add_virtual: true,
            can_remove_virtual: false,
            vdd_unavailable_reason: None,
        };
        transition(&mut s, layout).unwrap();
        assert!(s.desktop_held.get());
        let ack = transition(&mut s, WireMessage::StateBarrier { epoch: 1 })
            .unwrap()
            .unwrap()
            .ack
            .unwrap();
        let replay = commit_ack(&mut s, tx.try_reserve_owned().unwrap(), ack);
        assert_eq!(rx.try_recv().unwrap(), WireMessage::AckState { epoch: 1 });
        assert!(!replay.is_owed() && !s.allows_input());
        s.window_minimized(&label, false);
        assert!(rx.is_empty());
        transition(
            &mut s,
            WireMessage::DesktopStateChanged {
                epoch: 1,
                desktop: DesktopKind::Default,
                controllable: true,
                uipi_blocked: false,
            },
        )
        .unwrap();
        s.resume_quality(false);
        assert_eq!(rx.try_recv().unwrap(), quality(profile, 47));
        assert_eq!(
            rx.try_recv().unwrap(),
            WireMessage::SessionControl(ControlCommand::RequestKeyframe)
        );
        s.retry_keyframe();
        assert!(rx.is_empty());
    }

    #[tokio::test]
    async fn minimized_ack_replays_current_adaptive_rate_once_before_codec() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut s = test_session();
        let id = s.info.session_id.clone();
        s.sender = Some(tx.clone());
        s.info.capabilities.push(EXT_VIDEO_HEVC.into());
        s.info.video_codec_preference = VideoCodecPreference::H264;
        let label = s.allocate_window().unwrap();
        let mid = s.info.active_monitor_id;
        s.install_windows([(label.clone(), vec![mid])].into(), vec![mid]);
        s.display_epoch = 1;
        let ack = transition(&mut s, WireMessage::StateBarrier { epoch: 1 })
            .unwrap()
            .unwrap()
            .ack
            .unwrap();
        let spare = tx.clone().try_reserve_owned().unwrap();
        let replay = commit_ack(&mut s, tx.try_reserve_owned().unwrap(), ack);
        assert!(replay.quality);
        // Both slots are occupied while the desired rate changes.
        let now = std::time::Instant::now();
        s.window_minimized_at(&label, true, now - Duration::from_secs(3));
        for _ in 0..3 {
            s.observe_viewer_rtt(now, 100);
        }
        let metrics = s.viewer_metrics(None, now);
        assert!(!metrics.power_saving);
        assert_eq!(metrics.effective_fps, 60);
        assert_eq!(rx.try_recv().unwrap(), WireMessage::AckState { epoch: 1 });
        drop(spare);
        let state = AppState::default();
        state.lock().unwrap().viewers.insert(id.clone(), s);
        replay.finish(&state, &id).await;
        let mut s = state.lock().unwrap().viewers.remove(&id).unwrap();
        let profile = QualityProfile::Balanced;
        assert_eq!(rx.try_recv().unwrap(), quality(profile, 1));
        assert_eq!(
            rx.try_recv().unwrap(),
            WireMessage::SessionControl(ControlCommand::SetVideoCodec {
                preference: VideoCodecPreference::H264
            })
        );
        let metrics = s.viewer_metrics(None, now);
        assert!(metrics.power_saving);
        assert_eq!(metrics.effective_quality, profile);
        assert_eq!(metrics.effective_fps, 1);
        s.resume_quality(false);
        s.retry_keyframe();
        assert!(rx.is_empty());
        s.window_minimized(&label, false);
        assert_eq!(rx.try_recv().unwrap(), quality(profile, 45));
        assert_eq!(
            rx.try_recv().unwrap(),
            WireMessage::SessionControl(ControlCommand::RequestKeyframe)
        );
        assert_eq!(s.info.quality, QualityProfile::Auto);
        assert_eq!(s.info.target_fps, 60);
        s.retry_keyframe();
        assert!(rx.is_empty());
    }

    #[tokio::test]
    async fn initial_ack_replays_media_once_after_barrier() {
        // The choice that is made while the replay still waits for room.
        for (capacity, chosen) in [(1, None), (1, Some(VideoCodecPreference::Hevc)), (8, None)] {
            let (tx, mut rx) = mpsc::channel(capacity);
            let mut s = test_session();
            let id = s.info.session_id.clone();
            let state = AppState::default();
            s.sender = Some(tx.clone());
            s.info.capabilities.push(EXT_VIDEO_HEVC.into());
            let (mid, now) = (s.info.active_monitor_id, std::time::Instant::now());
            let (hevc, reason) = (VideoCodec::HevcAnnexB, CodecFailReason::DecodeError);
            s.report_codec_fallback(now, mid, hevc, reason, 7).unwrap();
            rx.try_recv().unwrap();
            assert!(s.info.hevc_locked);
            s.info.quality = QualityProfile::SharpText;
            s.info.target_fps = 30;
            transition(
                &mut s,
                WireMessage::DesktopStateChanged {
                    epoch: 1,
                    desktop: DesktopKind::Default,
                    controllable: true,
                    uipi_blocked: false,
                },
            )
            .unwrap();
            for first in [true, false] {
                let ack = transition(&mut s, WireMessage::StateBarrier { epoch: 1 })
                    .unwrap()
                    .unwrap()
                    .ack
                    .unwrap();
                let replay = commit_ack(&mut s, tx.clone().reserve_owned().await.unwrap(), ack);
                assert_eq!(rx.try_recv().unwrap(), WireMessage::AckState { epoch: 1 });
                assert_eq!(s.display_acked_epoch, 1);
                assert_eq!(replay.is_owed(), first && capacity == 1);
                let (quality, expected) =
                    (s.info.quality, chosen.unwrap_or(VideoCodecPreference::H264));
                if let Some(chosen) = chosen.filter(|_| first) {
                    // As `apply_video_codec` leaves it. Its message went out before this one.
                    s.info.video_codec_preference = chosen;
                    s.info.hevc_locked = false;
                }
                let preference = s.info.video_codec_preference;
                state.lock().unwrap().viewers.insert(id.clone(), s);
                let flush = shown_after(replay, &state, &id);
                let receive = async {
                    if first {
                        assert_eq!(
                            rx.recv().await.unwrap(),
                            WireMessage::SessionControl(ControlCommand::SetQuality {
                                profile: quality,
                                target_fps: 30
                            })
                        );
                        assert_eq!(
                            rx.recv().await.unwrap(),
                            WireMessage::SessionControl(ControlCommand::SetVideoCodec {
                                preference: expected
                            })
                        );
                    }
                };
                let (shown, ()) = timeout(Duration::from_secs(1), async {
                    tokio::join!(flush, receive)
                })
                .await
                .unwrap();
                assert_eq!(shown.unwrap().info.video_codec_preference, preference);
                assert!(rx.try_recv().is_err());
                s = state.lock().unwrap().viewers.remove(&id).unwrap();
            }
            // Nobody sends the same again, whether there was room for it at once or not.
            s.flush_codec_feedback(now);
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn a_choice_made_during_the_replay_is_what_the_windows_are_told() {
        for reconnected in [false, true] {
            let (tx, mut rx) = mpsc::channel(1);
            let mut s = test_session();
            let id = s.info.session_id.clone();
            s.sender = Some(tx.clone());
            s.info.video_codec_preference = VideoCodecPreference::H264;
            s.display_epoch = 1;
            let permit = tx.clone().reserve_owned().await.unwrap();
            let replay = commit_ack(&mut s, permit, WireMessage::AckState { epoch: 1 });
            assert!(replay.is_owed());
            let state = AppState::default();
            state.lock().unwrap().viewers.insert(id.clone(), s);
            let choose = async {
                {
                    let mut inner = state.lock().unwrap();
                    let s = inner.session(&id).unwrap();
                    s.info.video_codec_preference = VideoCodecPreference::Hevc;
                    if reconnected {
                        s.sender = Some(mpsc::channel(1).0);
                    }
                }
                while !matches!(
                    timeout(Duration::from_millis(100), rx.recv()).await,
                    Err(_) | Ok(None)
                ) {}
            };
            let (shown, ()) = tokio::join!(shown_after(replay, &state, &id), choose);
            assert_eq!(
                shown.map(|shown| shown.info.video_codec_preference),
                (!reconnected).then_some(VideoCodecPreference::Hevc)
            );
        }
    }

    #[test]
    fn a_window_gets_the_pointer_that_came_before_it_was_ready() {
        use RemoteCursorShape::{Default as Arrow, EwResize};
        let mut s = test_session();
        let shown = |s: &mut Session, baked, shape| {
            cursor_event(s, true, false, 0, baked, Some(shape)).unwrap()
        };
        // There is no window yet, so nobody was told.
        assert!(shown(&mut s, false, EwResize).is_none());
        s.window_monitors.insert("left".into(), vec![0]);
        s.window_monitors.insert("right".into(), vec![7]);
        let wide = |baked| vec![cursor_payload("viewer", Some(0), baked, Some(EwResize))];
        assert_eq!(window_cursors(&s, "left"), wide(false));
        assert!(window_cursors(&s, "right").is_empty());
        assert!(window_cursors(&s, "gone").is_empty());

        shown(&mut s, true, EwResize).unwrap();
        assert_eq!(window_cursors(&s, "left"), wide(true));
        // The usual arrow is what a new window shows anyway.
        shown(&mut s, false, Arrow).unwrap();
        assert!(window_cursors(&s, "left").is_empty());
        // Nothing is kept from a desktop that is not shown.
        assert!(cursor_event(&mut s, true, true, 0, false, Some(EwResize))
            .unwrap()
            .is_none());
        assert!(window_cursors(&s, "left").is_empty());
    }

    #[test]
    fn a_window_gets_no_pointer_from_before_a_pause() {
        let mut s = test_session();
        s.info.capabilities.push(EXT_HOST_PRIVACY_PAUSE.into());
        s.window_monitors.insert("left".into(), vec![0]);
        let shape = Some(RemoteCursorShape::EwResize);
        let show = |s: &mut Session| {
            let paused = s.info.privacy_paused;
            cursor_event(s, true, paused, 0, false, shape).unwrap()
        };
        assert!(show(&mut s).is_some());
        assert_eq!(window_cursors(&s, "left").len(), 1);
        privacy(&mut s, true).unwrap();
        assert!(s.host_cursors.is_empty());
        assert!(show(&mut s).is_none());
        assert!(window_cursors(&s, "left").is_empty());
        // The old one does not come back by itself, only what the host sends anew.
        privacy(&mut s, false).unwrap();
        assert!(window_cursors(&s, "left").is_empty());
        assert!(show(&mut s).is_some());
        assert_eq!(window_cursors(&s, "left").len(), 1);
        // The same while the desktop is held, until the pointers are cleared as well.
        s.desktop_held.set(true);
        assert!(window_cursors(&s, "left").is_empty());
    }

    #[test]
    fn cursor_reset_reaches_all_viewers_including_detached_teardown_snapshot() {
        let mut s = test_session();
        s.info.capabilities.push(EXT_HOST_PRIVACY_PAUSE.into());
        s.window_monitors.insert("left".into(), vec![0]);
        s.window_monitors.insert("right".into(), vec![]);
        let check = |windows: &WindowMonitors| {
            let mut targets = vec![];
            reset_cursor_with("viewer", windows, |label, event, payload| {
                assert_eq!(event, "tailnet://host-cursor-state");
                assert_eq!(
                    *payload,
                    serde_json::json!({"sessionId":"viewer","monitorId":null,"bakedInVideo":false,"shape":null})
                );
                targets.push(label.to_owned());
            });
            targets.sort();
            assert_eq!(targets, ["left", "right"]);
        };
        let update = transition(
            &mut s,
            WireMessage::DesktopStateChanged {
                epoch: 2,
                desktop: DesktopKind::Default,
                controllable: false,
                uipi_blocked: false,
            },
        )
        .unwrap()
        .unwrap();
        assert!(update.reset);
        check(&s.window_monitors);
        for paused in [true, false] {
            privacy(&mut s, paused).unwrap();
            check(&s.window_monitors);
        }
        let state = AppState::default();
        state.lock().unwrap().viewers.insert("viewer".into(), s);
        let (_, detached) = state.disconnect(Some("viewer")).unwrap().unwrap();
        check(&detached);
    }

    #[test]
    fn privacy_notices_respect_established_layout_and_pending_barrier() {
        let mut s = test_session();
        let mut last = 0;
        assert!(apply_privacy(&mut s, true, 0, &mut last).is_err());
        s.info.capabilities.push(EXT_HOST_PRIVACY_PAUSE.into());
        s.display_epoch = 5;
        s.display_acked_epoch = 5;
        let permit = s.desktop_generation;
        for paused in [true, false] {
            assert_eq!(apply_privacy(&mut s, paused, 4, &mut last).unwrap(), None);
            assert!(!s.info.privacy_paused);
            assert_eq!(s.desktop_generation, permit);
        }
        assert_eq!(apply_privacy(&mut s, true, 5, &mut last).unwrap(), Some(5));
        assert_eq!(apply_privacy(&mut s, false, 4, &mut last).unwrap(), None);
        assert!(s.info.privacy_paused);
        s.display_epoch = 6;
        assert_eq!(apply_privacy(&mut s, false, 5, &mut last).unwrap(), Some(6));
        assert!(!s.info.privacy_paused);
        assert_eq!(apply_privacy(&mut s, true, 7, &mut last).unwrap(), Some(7));
        assert_eq!(apply_privacy(&mut s, false, 6, &mut last).unwrap(), None);
        assert!(s.info.privacy_paused);
        assert_eq!(s.display_epoch, 6);
    }

    #[test]
    fn coalesced_resume_retires_picker_without_changing_layout_wait() {
        let mut s = test_session();
        s.info.capabilities.push(EXT_HOST_PRIVACY_PAUSE.into());
        let epoch = s.display_epoch;
        for waiting in [false, true] {
            let permit = s.desktop_generation;
            if waiting {
                s.pause_for_layout();
            }
            privacy(&mut s, false).unwrap();
            assert_ne!(s.desktop_generation, permit);
            assert_eq!(s.display_epoch, epoch);
            assert_eq!(s.layout_pause, waiting);
            assert_eq!(s.desktop_held.get(), waiting);
            assert!(!s.info.privacy_paused);
        }
    }

    #[test]
    fn pause_during_restore_retains_owners_and_retires_unacknowledged_work() {
        for multi in [true, false] {
            let mut s = test_session();
            assert!(privacy(&mut s, true).is_err());
            assert!(curtain(&mut s, true, true, None).is_err());
            if !multi {
                s.info
                    .capabilities
                    .retain(|c| c != EXT_MULTI_MONITOR_STREAM);
            }
            s.info.capabilities.extend(extra_extensions());
            let mid = s.info.active_monitor_id;
            s.info.open_monitor_ids = vec![mid];
            s.window_monitors.insert("owner".into(), vec![mid]);
            let (tx, mut rx) = oneshot::channel();
            if multi {
                s.begin_change(&[mid], tx);
            }
            let picker_epoch = s.desktop_generation;
            privacy(&mut s, true).unwrap();
            assert!(s.restore_subscription && s.subscribed.is_empty() && !s.allows_input());
            assert_eq!(s.owner(mid), Some("owner"));
            if multi {
                assert!(rx.try_recv().unwrap().is_err());
            }
            privacy(&mut s, false).unwrap();
            assert!(s.restore_subscription && s.allows_input());
            assert_ne!(s.desktop_generation, picker_epoch);
            assert_eq!(s.info.open_monitor_ids, [mid]);
        }
    }

    #[test]
    fn desktop_event_targets_only_launcher_and_current_owners() {
        let mut session = test_session();
        session
            .window_monitors
            .insert(viewer_label("viewer", 0), vec![0]);
        session
            .window_monitors
            .insert(viewer_label("viewer", 1), vec![1]);
        let mut targets = desktop_targets(&session);
        targets.sort();
        assert_eq!(targets, ["main", "viewer-viewer-w0", "viewer-viewer-w1"]);
        session.window_monitors.clear();
        assert_eq!(desktop_targets(&session), ["main"]);
    }

    #[test]
    fn initial_winlogon_barrier_preserves_control_and_first_keyframe_in_either_order() {
        for layout_first in [true, false] {
            let mut s = test_session();
            let mid = s.info.active_monitor_id;
            let desktop = WireMessage::DesktopStateChanged {
                epoch: 1,
                desktop: DesktopKind::Winlogon,
                controllable: true,
                uipi_blocked: false,
            };
            let layout = WireMessage::MonitorLayoutChanged {
                epoch: 1,
                monitors: s.info.monitors.clone(),
                active_ids: vec![mid],
                availability: DisplayAvailability::Ready,
                managed_ids: vec![],
                can_add_virtual: false,
                can_remove_virtual: false,
                vdd_unavailable_reason: Some("policyDisabled".into()),
            };
            let messages = if layout_first {
                [layout, desktop]
            } else {
                [desktop, layout]
            };
            for message in messages {
                transition(&mut s, message).unwrap();
            }
            let result = transition(&mut s, WireMessage::StateBarrier { epoch: 1 })
                .unwrap()
                .unwrap();
            assert!(matches!(
                result.ack,
                Some(WireMessage::AckState { epoch: 1 })
            ));
            assert!(s.winlogon_control && !s.desktop_held.get() && s.allows_input());
            assert_eq!(s.info.display_state, "ready");
            assert!(s.subscribed.contains(&mid) && s.queue_frame(mid, 1, true, vec![1]).unwrap());
            transition(
                &mut s,
                WireMessage::DesktopStateChanged {
                    epoch: 2,
                    desktop: DesktopKind::Winlogon,
                    controllable: false,
                    uipi_blocked: false,
                },
            )
            .unwrap();
            assert!(s.desktop_held.get() && !s.winlogon_control);
            assert!(transition(&mut s, WireMessage::StateBarrier { epoch: 2 })
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn vdd_replies_preserve_request_binding_monitor_and_error_code() {
        let mut s = test_session();
        for (ok, code, expected) in [
            (true, None, Ok(Some(9))),
            (false, Some("busy".into()), Err("busy".into())),
            (false, None, Err("displayUnavailable".into())),
        ] {
            let (tx, mut rx) = oneshot::channel();
            s.vdd_request = Some(("match".into(), tx));
            for request_id in ["other", "match"] {
                transition(
                    &mut s,
                    WireMessage::VirtualDisplayResult {
                        request_id: request_id.into(),
                        ok,
                        code: code.clone(),
                        monitor_id: Some(9),
                    },
                )
                .unwrap();
                assert_eq!(s.vdd_request.is_some(), request_id == "other");
            }
            assert_eq!(rx.try_recv().unwrap(), expected);
        }
    }

    #[test]
    fn a_pause_answers_a_waiting_virtual_monitor_request() {
        let mut s = test_session();
        s.info.capabilities.push(EXT_HOST_PRIVACY_PAUSE.into());
        let (tx, mut rx) = oneshot::channel();
        s.vdd_request = Some(("add".into(), tx));
        privacy(&mut s, false).unwrap();
        assert!(s.vdd_request.is_some());
        privacy(&mut s, true).unwrap();
        assert!(s.vdd_request.is_none());
        assert_eq!(rx.try_recv().unwrap(), Err("paused".into()));
    }

    #[test]
    fn stale_policy_ids_do_not_collapse_committed_split() {
        let mut s = test_session();
        s.display_epoch = 1;
        s.info.display_state = "ready".into();
        let first = s.info.monitors[0].clone();
        s.info.monitors = vec![
            MonitorInfo {
                id: 0,
                ..first.clone()
            },
            MonitorInfo { id: 1, ..first },
        ];
        s.apply_subscription(vec![0, 1]).unwrap();
        s.install_windows(
            WindowMonitors::from([("viewer-s-w0".into(), vec![0, 1])]),
            vec![0, 1],
        );
        let monitors = s.info.monitors.clone();
        let msg = WireMessage::MonitorLayoutChanged {
            epoch: 1,
            monitors,
            active_ids: vec![0],
            availability: DisplayAvailability::Ready,
            managed_ids: vec![],
            can_add_virtual: true,
            can_remove_virtual: false,
            vdd_unavailable_reason: None,
        };
        let update = transition(&mut s, msg).unwrap().unwrap();
        assert!(!update.reset && update.closed.is_empty());
        assert_eq!(s.subscribed, [0, 1]);
        assert_eq!(s.info.open_monitor_ids, [0, 1]);
        assert!(s.info.can_add_virtual_display);
    }

    #[test]
    fn same_epoch_vdd_policy_only_layout_preserves_inflight_subscription_and_streams() {
        let mut s = test_session();
        let mid = s.info.active_monitor_id;
        s.display_epoch = 1;
        s.info.display_state = "ready".into();
        let (tx, mut rx) = oneshot::channel();
        s.begin_change(&[mid], tx);
        let monitors = s.info.monitors.clone();
        let update = transition(
            &mut s,
            WireMessage::MonitorLayoutChanged {
                epoch: 1,
                monitors,
                active_ids: vec![mid],
                availability: DisplayAvailability::Ready,
                managed_ids: vec![],
                can_add_virtual: true,
                can_remove_virtual: false,
                vdd_unavailable_reason: None,
            },
        )
        .unwrap()
        .unwrap();
        assert!(!update.reset);
        assert!(s.info.can_add_virtual_display);
        assert_eq!(s.info.vdd_unavailable_reason, None);
        assert!(s.change.is_some());
        assert!(rx.try_recv().is_err());
    }
}
