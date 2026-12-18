//! Session-owned display changes and privacy gates survive transport replacement.
use super::{hotkey, negotiated, session_changed, SessionSnapshot};
use crate::state::{AppState, Session, SessionInfoDto, R};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};
use tailnet_desk_capture::{CurtainDismissal, DisplayModeSession, HostPrivacyCurtain};
use tailnet_desk_protocol::{
    DesktopKind, DisplayModeOption, MonitorInfo, WireMessage, DISPLAY_MODE_CONFIRM_SECS,
    EXT_DESKTOP_STATE, EXT_HOST_PRIVACY_PAUSE,
};
use tailnet_desk_service::query_active_input_desktop;
use tauri::{AppHandle, Manager};
use tokio::sync::{mpsc, watch};

#[derive(Default)]
pub(super) struct PrivacyGate {
    pub(super) privacy_paused: Arc<AtomicBool>,

    // Retire queued work even if a pause/resume pair fits in one capture tick.
    generation: AtomicU64,
    changed: watch::Sender<u64>,
}

impl PrivacyGate {
    pub(super) fn paused(&self) -> bool {
        self.privacy_paused.load(Ordering::Acquire)
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub(super) fn permits(&self, generation: u64) -> bool {
        !self.paused() && generation == self.generation()
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    // Serialized by the session display lock. Close before retiring old work
    // and publish a new generation before reopening.
    pub(super) fn set(&self, paused: bool) {
        if self.paused() == paused {
            return;
        }
        if paused {
            self.privacy_paused.store(true, Ordering::Release);
        }

        let generation = self
            .generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        self.privacy_paused.store(paused, Ordering::Release);
        self.changed.send_replace(generation);
    }
}

pub(crate) struct DisplayControls {
    pub(super) privacy: Arc<PrivacyGate>,
    modes: Arc<Mutex<Option<DisplayModeSession>>>,
    paused_at: u32,
    curtain: HostPrivacyCurtain,
    allowed: bool,
    notices: watch::Sender<Option<WireMessage>>,
}

fn curtain_state(
    request_id: Option<String>,
    active: bool,
    allowed: bool,
    reason: Option<String>,
) -> WireMessage {
    WireMessage::HostCurtainState {
        request_id,
        active,
        allowed,
        reason,
    }
}

impl Default for DisplayControls {
    fn default() -> Self {
        Self {
            privacy: Arc::default(),
            modes: Arc::new(Mutex::new(Some(DisplayModeSession::new()))),
            curtain: HostPrivacyCurtain::with_desktop_check(|| {
                query_active_input_desktop().ok() == Some(DesktopKind::Default)
            }),
            paused_at: 0,
            allowed: false,
            notices: watch::Sender::default(),
        }
    }
}

impl DisplayControls {
    pub(crate) fn permits(&self, generation: u64) -> bool {
        self.privacy.permits(generation)
    }
    pub(super) fn active(&self) -> bool {
        self.curtain.is_active()
    }

    pub(super) fn connect(&mut self) -> watch::Receiver<Option<WireMessage>> {
        let rx = self.notices.subscribe();
        self.notify((!self.allowed).then_some("disabledByHost"));
        rx
    }

    fn notify(&self, reason: Option<&str>) {
        self.notices.send_replace(Some(curtain_state(
            None,
            self.active(),
            self.allowed,
            reason.map(str::to_owned),
        )));
    }

    // A local dismissal or policy notification may overtake a queued response.
    pub(super) fn reconcile(&self, message: &mut WireMessage) {
        if let WireMessage::HostCurtainState {
            active,
            allowed,
            reason,
            ..
        } = message
        {
            let live = self.active();
            if *active != live || *allowed != self.allowed {
                *active = live;
                *allowed = self.allowed;
                *reason = match self.notices.borrow().as_ref() {
                    Some(WireMessage::HostCurtainState { reason, .. }) if !live => reason.clone(),
                    _ => None,
                };
            }
        }
    }

    pub(super) fn set_allowed(&mut self, allowed: bool) {
        if self.allowed != allowed {
            self.allowed = allowed;
            if !allowed {
                self.curtain.disable();
            }
            self.notify((!allowed).then_some("disabledByHost"));
        }
    }

    pub(super) fn disable(&mut self, reason: &str) {
        if self.active() {
            self.curtain.disable();
            self.notify(Some(reason));
        }
    }

    pub(super) fn update_layout(&mut self, monitors: &[MonitorInfo]) {
        if self.active() {
            if let Err(e) = self.curtain.update_monitors(monitors) {
                self.curtain.disable();
                self.notify(Some(&e.to_string()));
            }
        }
    }

    fn rollback_pending(&self) {
        if let Some(modes) = self
            .modes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            if let Some(gen) = modes.pending_generation() {
                if let Err(reason) = modes.rollback_pending_if_matching(gen) {
                    tracing::warn!(%reason, "pending display restoration deferred");
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn test_modes(&self) -> Arc<Mutex<Option<DisplayModeSession>>> {
        self.modes.clone()
    }

    pub(crate) fn detach(&mut self) {
        self.curtain.disable();
        self.rollback_pending();
    }

    pub(super) fn close(&mut self) {
        self.curtain.disable();
        // Take ownership before VDD removal. Drop also retries failed restores.
        if let Some(modes) = self.modes.lock().unwrap_or_else(|p| p.into_inner()).take() {
            if let Err(reason) = modes.restore_all_originals() {
                tracing::warn!(%reason, "retrying display restoration at session exit");
            }
        }
    }

    fn set_curtain(
        &mut self,
        id: String,
        enabled: bool,
        monitors: &[MonitorInfo],
        denied: Option<&str>,
    ) -> WireMessage {
        let reason = if !self.allowed {
            Some("disabledByHost".into())
        } else if let Some(reason) = denied {
            Some(reason.to_owned())
        } else if enabled {
            let notices = self.notices.clone();
            self.curtain
                .enable_with_reason(monitors, move |why| {
                    let reason = match why {
                        CurtainDismissal::LocalEscape => "localEscape",
                        CurtainDismissal::SecureDesktop => "secureDesktop",
                        CurtainDismissal::ApplyFailed => "applyFailed",
                    };
                    notices.send_replace(Some(curtain_state(
                        None,
                        false,
                        true,
                        Some(reason.into()),
                    )));
                })
                .err()
                .map(|e| e.to_string())
        } else {
            self.curtain.disable();
            None
        };
        curtain_state(Some(id), self.active(), self.allowed, reason)
    }
}

impl Drop for DisplayControls {
    fn drop(&mut self) {
        self.close();
    }
}

impl Session {
    pub(crate) fn set_curtain_permission(&mut self, allowed: bool) {
        self.host_display.set_allowed(allowed);
        self.info.can_host_curtain = allowed;
        self.info.host_curtain_active = self.host_display.active();
        self.info.host_curtain_reason = (!allowed).then(|| "disabledByHost".into());
    }

    pub(crate) fn change_privacy(&mut self, paused: bool) {
        self.host_display.privacy.set(paused);
        self.info.privacy_paused = paused;
        self.revoke_clipboard();
        if paused {
            self.host_display.paused_at = hotkey::ticks();
            if self.host_display.active() {
                self.info.host_curtain_reason = Some("privacyPaused".into());
            }
            self.host_display.disable("privacyPaused");
            self.info.host_curtain_active = false;
            if let Some(input) = &self.host_input {
                let _ = input.with_input(|i| i.release_all_stuck_keys());
            }
            self.host_display.rollback_pending();
        }
    }
}

pub(crate) fn set_local(
    app: &AppHandle,
    paused: Option<bool>,
    key: Option<(&str, u32)>,
) -> R<Option<SessionInfoDto>> {
    let state = app.state::<AppState>();
    let info = {
        let mut inner = state.lock()?;
        let Some(s) = inner.incoming.as_mut() else {
            return Ok(None);
        };
        if let Some((id, time)) = key {
            if s.info.session_id != id
                || (s.info.privacy_paused && !hotkey::after(time, s.host_display.paused_at))
            {
                return Ok(None);
            }
        }
        let paused = paused.unwrap_or(!s.info.privacy_paused);
        s.change_privacy(paused);
        if paused {
            state.transfers.stop_session(&s.info.session_id);
        }
        s.info.clone()
    };
    session_changed(app, &info);
    Ok(Some(info))
}

pub(super) fn privacy_message(
    info: &SessionInfoDto,
    snapshot: &SessionSnapshot,
    paused: bool,
) -> Option<WireMessage> {
    let epoch = snapshot.epoch;
    if negotiated(info, EXT_HOST_PRIVACY_PAUSE) {
        Some(WireMessage::HostPrivacyState { paused, epoch })
    } else if negotiated(info, EXT_DESKTOP_STATE) {
        Some(WireMessage::DesktopStateChanged {
            desktop: if paused {
                DesktopKind::ScreenSaver
            } else {
                snapshot.desktop
            },
            controllable: !paused
                && snapshot.desktop == DesktopKind::Default
                && !snapshot.active_ids.is_empty()
                && !info.uipi_blocked,
            epoch,
            uipi_blocked: !paused && info.uipi_blocked,
        })
    } else {
        None
    }
}

pub(super) async fn notices(
    mut rx: watch::Receiver<Option<WireMessage>>,
    responses: mpsc::Sender<WireMessage>,
) -> R<()> {
    while rx.changed().await.is_ok() {
        let next = rx.borrow_and_update().clone();
        if let Some(message) = next {
            responses.send(message).await.map_err(|_| "Session ended")?;
        }
    }
    Err("Session ended".into())
}

// Reconcile delayed replies against local dismissal before publication.
pub(super) fn publish_curtain(app: &AppHandle, id: &str, message: &mut WireMessage) -> R<()> {
    let state = app.state::<AppState>();
    let info = {
        let mut inner = state.lock()?;
        let s = inner.session(id)?;
        s.host_display.reconcile(message);
        if let WireMessage::HostCurtainState {
            active,
            allowed,
            reason,
            ..
        } = message
        {
            s.info.host_curtain_active = *active;
            s.info.can_host_curtain = *allowed;
            s.info.host_curtain_reason = reason.clone();
        }
        s.info.clone()
    };
    session_changed(app, &info);
    Ok(())
}

pub(super) struct Operation {
    pub current: Arc<SessionSnapshot>,
    pub generation: u64,
    pub live_default: bool,
    pub refresh: Arc<AtomicBool>,
    pub responses: mpsc::Sender<WireMessage>,
}

impl Operation {
    pub(super) fn execute(
        self,
        state: &AppState,
        id: &str,
        command: WireMessage,
    ) -> R<WireMessage> {
        self.execute_on(
            state,
            id,
            command,
            query_active_input_desktop().unwrap_or(DesktopKind::Unknown),
        )
    }

    fn execute_on(
        self,
        state: &AppState,
        id: &str,
        command: WireMessage,
        live_desktop: DesktopKind,
    ) -> R<WireMessage> {
        use WireMessage::*;
        let Self {
            current,
            live_default,
            refresh,
            responses,
            generation,
        } = self;
        let mut inner = state.lock()?;
        let s = inner
            .incoming
            .as_mut()
            .filter(|s| {
                s.info.session_id == id
                    && s.sender
                        .as_ref()
                        .is_some_and(|tx| tx.same_channel(&responses))
            })
            .ok_or("Session ended")?;
        let display = &mut s.host_display;
        let privacy = display.privacy.clone();
        // Layout ACKs can still be pending on Default while a mode needs confirmation.
        let desktop_blocked = !live_default
            || responses.is_closed()
            || s.info.active_desktop != DesktopKind::Default
            || current.desktop != DesktopKind::Default
            || live_desktop != DesktopKind::Default;
        let denied = if !privacy.permits(generation) {
            Some("privacyPaused")
        } else if desktop_blocked {
            Some("secureDesktop")
        } else if s.info.view_only && !matches!(command, ListDisplayModes { .. }) {
            Some("viewOnly")
        } else {
            None
        };
        let (request_id, monitor_id) = match &command {
            SetHostCurtain {
                request_id,
                enabled,
            } => {
                return Ok(display.set_curtain(
                    request_id.clone(),
                    *enabled,
                    &current.monitors,
                    denied,
                ))
            }
            ListDisplayModes {
                request_id,
                monitor_id,
            }
            | SetDisplayMode {
                request_id,
                monitor_id,
                ..
            }
            | ConfirmDisplayMode {
                request_id,
                monitor_id,
            }
            | RevertDisplayMode {
                request_id,
                monitor_id,
                ..
            } => (request_id.clone(), *monitor_id),
            _ => unreachable!("display commands only"),
        };
        let name = current
            .monitors
            .iter()
            .find(|m| m.id == monitor_id)
            .map(|m| m.name.as_str());
        // Drivers may wait on an in-flight virtual display mutation. Never
        // hold the curtain lock during enumeration or a mode change.
        let modes = display.modes.clone();
        drop(inner);
        let mode_guard = modes.lock().unwrap_or_else(|p| p.into_inner());
        let modes = mode_guard.as_ref();
        let denied = if !privacy.permits(generation) {
            Some("privacyPaused")
        } else if responses.is_closed() || modes.is_none() {
            Some("secureDesktop")
        } else {
            denied
        };
        let original = || name.and_then(|n| modes?.original(n));
        if matches!(command, ListDisplayModes { .. }) {
            let result = match (denied, name, modes) {
                (Some(reason), _, _) => Err(reason.into()),
                (_, Some(name), Some(modes)) => modes.list(name).map_err(|e| e.to_string()),
                _ => Err("unknownMonitor".into()),
            };
            let (current, options, code) = match result {
                Ok((now, options)) => (Some(now), options, None),
                Err(reason) => (None, vec![], Some(reason)),
            };
            return Ok(DisplayModes {
                request_id,
                monitor_id,
                ok: code.is_none(),
                original: if code.is_none() { original() } else { None },
                current,
                modes: options,
                code,
            });
        }
        let setting = matches!(command, SetDisplayMode { .. });
        let reverting = matches!(command, RevertDisplayMode { .. });
        let result = match (denied, name, modes) {
            (Some(reason), _, _) => Err(reason.to_owned()),
            (_, Some(name), Some(modes)) => match command {
                SetDisplayMode {
                    width,
                    height,
                    refresh_hz,
                    ..
                } => {
                    let target = DisplayModeOption {
                        width,
                        height,
                        refresh_hz,
                    };
                    let responses = responses.downgrade();
                    let wake = refresh.clone();
                    modes
                        .set(
                            &request_id,
                            monitor_id,
                            name,
                            target.clone(),
                            move |reply| {
                                wake.store(true, Ordering::Release);
                                if let Some(tx) = responses.upgrade() {
                                    let _ = tx.blocking_send(reply);
                                }
                            },
                        )
                        .map(|_| target)
                }
                ConfirmDisplayMode { .. } => modes.confirm(&request_id, monitor_id),
                RevertDisplayMode {
                    restore_original, ..
                } => modes.revert(&request_id, monitor_id, restore_original),
                _ => unreachable!(),
            }
            .map_err(|e| e.to_string()),
            _ => Err("unknownMonitor".into()),
        };
        let ok = result.is_ok();
        let pending_confirm = ok && setting;
        if ok && (setting || reverting) {
            refresh.store(true, Ordering::Release);
        }
        let (current, code) = match result {
            Ok(mode) => (Some(mode), None),
            Err(reason) => (None, Some(reason)),
        };
        Ok(DisplayModeResult {
            request_id,
            monitor_id,
            ok,
            pending_confirm,
            confirm_secs: if pending_confirm {
                DISPLAY_MODE_CONFIRM_SECS
            } else {
                0
            },
            reverted: ok && reverting,
            has_original: original().is_some_and(|orig| current.as_ref() != Some(&orig)),
            current,
            code,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tailnet_desk_protocol::{ControlCommand, InputEvent};

    #[test]
    fn pause_only_admits_liveness_release_and_restrictions() {
        use super::super::allowed_during_pause;
        for message in [
            WireMessage::Input(InputEvent::ReleaseAllKeys),
            WireMessage::Ping { timestamp_ms: 1 },
            WireMessage::AckState { epoch: 2 },
            WireMessage::SessionControl(ControlCommand::Disconnect {
                reason: "end".into(),
            }),
            WireMessage::SessionControl(ControlCommand::SetViewOnly { view_only: true }),
        ] {
            assert!(allowed_during_pause(&message));
        }
        for message in [
            WireMessage::Input(InputEvent::MouseMove {
                monitor_id: 0,
                norm_x: 0.5,
                norm_y: 0.5,
            }),
            WireMessage::SessionControl(ControlCommand::SendSas),
            WireMessage::SessionControl(ControlCommand::SetViewOnly { view_only: false }),
            WireMessage::SessionControl(ControlCommand::SetActiveMonitors {
                monitor_ids: vec![1],
            }),
            WireMessage::ClipboardText {
                text: "a".into(),
                sequence: 1,
            },
            WireMessage::ListDisplayModes {
                request_id: "r".into(),
                monitor_id: 0,
            },
            WireMessage::SetHostCurtain {
                request_id: "r".into(),
                enabled: true,
            },
            WireMessage::RevealReceivedFile {
                transfer_id: "r".into(),
            },
        ] {
            assert!(!allowed_during_pause(&message));
        }
    }

    #[test]
    fn pause_overrides_queued_curtain_success_and_uses_legacy_screen_saver() {
        let mut s = crate::transport::test_session();
        s.set_curtain_permission(true);
        let mut stale = curtain_state(Some("r".into()), true, true, None);
        s.host_display.notify(Some("privacyPaused"));
        let snapshot = SessionSnapshot::initial(&s.info);
        s.change_privacy(true);
        s.host_display.reconcile(&mut stale);
        assert_eq!(
            stale,
            curtain_state(Some("r".into()), false, true, Some("privacyPaused".into()))
        );
        assert!(!s.allows_input() && !s.host_display.active() && !s.host_display.permits(0));
        assert!(matches!(
            privacy_message(&s.info, &snapshot, true),
            Some(WireMessage::DesktopStateChanged {
                desktop: DesktopKind::ScreenSaver,
                controllable: false,
                ..
            })
        ));
        s.info.capabilities.push(EXT_HOST_PRIVACY_PAUSE.into());
        assert_eq!(
            privacy_message(&s.info, &snapshot, true),
            Some(WireMessage::HostPrivacyState {
                paused: true,
                epoch: 0
            })
        );
        s.change_privacy(false);
        assert!(s.allows_input() && !s.host_display.permits(0));
    }

    #[test]
    fn mode_changes_survive_default_layout_barriers_but_not_desktop_loss() {
        use WireMessage::*;
        let state = AppState::default();
        let mut s = crate::transport::test_session();
        let (responses, _rx) = mpsc::channel(2);
        s.sender = Some(responses.clone());
        s.set_curtain_permission(true);
        *s.host_display.modes.lock().unwrap() = Some(DisplayModeSession::mock());
        let current = Arc::new(SessionSnapshot::initial(&s.info));
        let monitor_id = current.monitors[0].id;
        state.lock().unwrap().incoming = Some(s);
        let refresh = Arc::new(AtomicBool::new(false));
        let run = |cmd| {
            Operation {
                current: current.clone(),
                generation: 0,
                live_default: true,
                refresh: refresh.clone(),
                responses: responses.clone(),
            }
            .execute_on(&state, "viewer", cmd, DesktopKind::Default)
            .unwrap()
        };
        let transition = |epoch, desktop| {
            let mut inner = state.lock().unwrap();
            let s = inner.incoming.as_mut().unwrap();
            s.display_epoch = epoch;
            s.info.active_desktop = desktop;
            s.desktop_held.set(true);
        };
        let list = ListDisplayModes {
            request_id: "list".into(),
            monitor_id,
        };
        let set = SetDisplayMode {
            request_id: "r".into(),
            monitor_id,
            width: 1280,
            height: 720,
            refresh_hz: 60,
        };
        let confirm = ConfirmDisplayMode {
            request_id: "r".into(),
            monitor_id,
        };
        let revert = RevertDisplayMode {
            request_id: "r".into(),
            monitor_id,
            restore_original: false,
        };
        let curtain = SetHostCurtain {
            request_id: "c".into(),
            enabled: false,
        };
        assert!(matches!(
            run(set.clone()),
            DisplayModeResult {
                ok: true,
                pending_confirm: true,
                ..
            }
        ));
        assert!(refresh.swap(false, Ordering::AcqRel));
        transition(1, DesktopKind::Default);
        assert!(state
            .lock()
            .unwrap()
            .incoming
            .as_ref()
            .unwrap()
            .desktop_held
            .get());
        assert!(matches!(
            run(confirm.clone()),
            DisplayModeResult {
                ok: true,
                pending_confirm: false,
                ..
            }
        ));
        assert!(
            matches!(run(list.clone()), DisplayModes { ok: true, current: Some(mode), .. } if mode.width == 1280)
        );
        assert!(matches!(
            run(curtain.clone()),
            HostCurtainState { reason: None, .. }
        ));
        state
            .lock()
            .unwrap()
            .incoming
            .as_mut()
            .unwrap()
            .info
            .view_only = true;
        assert!(matches!(run(list.clone()), DisplayModes { ok: true, .. }));
        state
            .lock()
            .unwrap()
            .incoming
            .as_mut()
            .unwrap()
            .info
            .view_only = false;
        let next = SetDisplayMode {
            request_id: "r".into(),
            monitor_id,
            width: 1440,
            height: 720,
            refresh_hz: 60,
        };
        assert!(matches!(
            run(next),
            DisplayModeResult {
                ok: true,
                pending_confirm: true,
                ..
            }
        ));
        transition(2, DesktopKind::Default);
        assert!(
            matches!(run(revert.clone()), DisplayModeResult { ok: true, reverted: true, current: Some(mode), .. } if mode.width == 1280)
        );
        let assert_blocked = || {
            for cmd in [&list, &set, &confirm, &revert, &curtain] {
                assert!(matches!(run(cmd.clone()),
                    DisplayModes { ok: false, code: Some(c), .. }
                    | DisplayModeResult { ok: false, code: Some(c), .. }
                    | HostCurtainState { reason: Some(c), .. } if c == "secureDesktop"));
            }
        };
        for desktop in [
            DesktopKind::Winlogon,
            DesktopKind::ScreenSaver,
            DesktopKind::Unknown,
        ] {
            transition(3, desktop);
            assert_blocked();
        }
        transition(4, DesktopKind::Default);
        drop(_rx);
        assert_blocked();
    }

    #[test]
    fn mode_and_curtain_denials_do_not_touch_the_driver() {
        use WireMessage::*;
        let state = AppState::default();
        let mut s = crate::transport::test_session();
        let (responses, _rx) = mpsc::channel(2);
        s.sender = Some(responses.clone());
        s.set_curtain_permission(true);
        let current = Arc::new(SessionSnapshot::initial(&s.info));
        state.lock().unwrap().incoming = Some(s);
        for (view, blocked, paused, code) in [
            (true, false, false, "viewOnly"),
            (false, true, false, "secureDesktop"),
            (false, false, true, "privacyPaused"),
        ] {
            {
                let mut inner = state.lock().unwrap();
                let s = inner.incoming.as_mut().unwrap();
                s.info.view_only = view;
                s.change_privacy(paused);
            }
            let run = |command| {
                Operation {
                    current: current.clone(),
                    generation: 0,
                    live_default: !blocked,
                    refresh: Arc::default(),
                    responses: responses.clone(),
                }
                .execute_on(&state, "viewer", command, DesktopKind::Default)
                .unwrap()
            };
            for message in [
                SetDisplayMode {
                    request_id: "r".into(),
                    monitor_id: 0,
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                },
                ConfirmDisplayMode {
                    request_id: "r".into(),
                    monitor_id: 0,
                },
                RevertDisplayMode {
                    request_id: "r".into(),
                    monitor_id: 0,
                    restore_original: true,
                },
            ] {
                assert!(
                    matches!(run(message),DisplayModeResult{ok:false,code:Some(c),..} if c==code)
                );
            }
            assert!(
                matches!(run(SetHostCurtain{request_id:"c".into(),enabled:true}),HostCurtainState{active:false,reason:Some(c),..} if c==code)
            );
        }
    }
}
