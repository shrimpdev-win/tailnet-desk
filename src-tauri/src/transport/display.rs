//! Apply a display boundary under one session lock. Never take the window gate
//! from the reader: a pending window operation can be waiting on this socket.
use super::*;

fn desktop_targets(session: &Session) -> Vec<String> {
    std::iter::once("main".to_owned())
        .chain(session.window_monitors.keys().cloned())
        .collect()
}

pub(super) async fn apply(app: &AppHandle, id: &str, msg: WireMessage) -> R<bool> {
    let state = app.state::<AppState>();
    let permit = if matches!(msg, WireMessage::StateBarrier { .. }) {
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
    let can_control =
        !held && !info.view_only && !info.uipi_blocked && info.display_state == "ready";
    let event = serde_json::json!({
        "sessionId": id, "desktop":info.active_desktop, "displayState":info.display_state,
        "controllable":can_control,"uipiBlocked":info.uipi_blocked,"epoch":epoch
    });
    for label in targets {
        let _ = app.emit_to(label, "tailnet://desktop-state", &event);
    }
    session_changed(app, &info);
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
            closed = crate::viewer::reconcile_layout(s, &active_ids);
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
