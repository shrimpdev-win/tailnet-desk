//! Apply a display boundary under one session lock. Never take the window gate
//! from the reader: a pending window operation can be waiting on this socket.
use super::*;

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

pub(super) fn privacy(s: &mut Session, paused: bool) -> R<()> {
    if !s
        .info
        .capabilities
        .iter()
        .any(|c| c == EXT_HOST_PRIVACY_PAUSE)
    {
        return Err("Unnegotiated privacy".into());
    }
    s.info.privacy_paused = paused;
    if paused {
        s.info.host_curtain_active = false;
        // A SelectMonitor sent before the first pause notice has no ACK.
        // Retain window ownership but replay it when sharing resumes.
        if s.change.is_some() || (!s.multi() && !s.info.open_monitor_ids.is_empty()) {
            s.restore_subscription = true;
            s.subscribed.clear();
        }
        s.vdd_request.take();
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

pub(super) fn feature(app: &AppHandle, id: &str, message: WireMessage) -> R<bool> {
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
            privacy(s, paused)?;
            let info = s.info.clone();
            drop(inner);
            if paused {
                state.transfers.stop_session(id);
            }
            emit_privacy(app, id, paused, epoch);
            session_changed(app, &info);
            if !paused {
                crate::viewer::resume_subscription(app, id)?;
            }
            return Ok(true);
        }
        _ => return Err("Unnegotiated display response".into()),
    }
    Ok(false)
}

pub(super) async fn apply(app: &AppHandle, id: &str, msg: WireMessage) -> R<bool> {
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
    let (info, epoch, held, reset, closed, targets) = {
        let mut inner = state.lock()?;
        let s = inner.session(id)?;
        let Some(change) = transition(s, msg)? else {
            return Ok(false);
        };
        if let Some(ack) = change.ack {
            permit.ok_or("Missing ACK permit")?.send(ack);
        }
        (
            s.info.clone(),
            s.display_epoch,
            s.desktop_held.get(),
            change.reset,
            change.closed,
            desktop_targets(s),
        )
    };
    if held || info.active_desktop != DesktopKind::Default {
        state.transfers.stop_session(id);
    }
    for label in closed {
        crate::viewer::destroy(app, &label);
    }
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
    if permit_barrier {
        crate::viewer::resume_subscription(app, id)?;
    }
    Ok(reset)
}

pub(super) struct Update {
    pub reset: bool,
    pub ack: Option<WireMessage>,
    closed: Vec<String>,
}

// Initial login and resume must interpret the same epoch and barrier identically.
pub(super) fn transition(s: &mut Session, msg: WireMessage) -> R<Option<Update>> {
    let mut closed = vec![];
    let mut reset = false;
    let mut ack = None;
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
                || (!allowed && !s.desktop_held.get())
            {
                s.display_epoch = epoch;
                s.reset_display();
                s.revoke_clipboard();
                reset = true;
            }
            s.viewer_desktop(desktop, allowed, uipi_blocked);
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
            if epoch > s.display_epoch {
                s.display_epoch = epoch;
                s.desktop_held.set(true);
                s.winlogon_control = false;
                s.revoke_clipboard();
            }
            reset = true;
            s.reset_display();
            s.info.monitors = monitors;
            s.info.display_state = match availability {
                DisplayAvailability::Ready if s.desktop_held.get() => "desktopHeld",
                DisplayAvailability::Ready => "ready",
                DisplayAvailability::WaitingDisplay => "waitingDisplay",
                DisplayAvailability::DesktopHeld => {
                    s.desktop_held.set(true);
                    s.winlogon_control = false;
                    "desktopHeld"
                }
            }
            .into();
            s.info.managed_virtual_ids = managed_ids;
            s.info.can_add_virtual_display =
                can_add_virtual && s.info.active_desktop == DesktopKind::Default;
            s.info.vdd_unavailable_reason = vdd_unavailable_reason.filter(|_| !can_add_virtual);
            s.info.can_remove_virtual_display =
                can_remove_virtual && s.info.active_desktop == DesktopKind::Default;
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

    Ok(Some(Update { reset, ack, closed }))
}

#[cfg(test)]
mod tests {
    use super::*;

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
                s.change = Some(tx);
            }
            privacy(&mut s, true).unwrap();
            assert!(s.restore_subscription && s.subscribed.is_empty() && !s.allows_input());
            assert_eq!(s.owner(mid), Some("owner"));
            if multi {
                assert!(rx.try_recv().unwrap().is_err());
            }
            privacy(&mut s, false).unwrap();
            assert!(s.restore_subscription && s.allows_input());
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
}
