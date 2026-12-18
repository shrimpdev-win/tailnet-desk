//! Session-owned display changes and privacy gates survive transport replacement.
use super::{
    session::{SessionShared, SessionSnapshot},
    video::CaptureRefresh,
};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};
use tailnet_desk_capture::{CurtainDismissal, DisplayModeSession, HostPrivacyCurtain};
use tailnet_desk_protocol::{
    DesktopKind, DisplayModeOption, MonitorInfo, WireMessage, DISPLAY_MODE_CONFIRM_SECS,
    EXT_DESKTOP_STATE, EXT_HOST_PRIVACY_PAUSE,
};
use tokio::sync::{mpsc, watch};

#[derive(Default)]
pub(super) struct PrivacyGate {
    pub(super) privacy_paused: Arc<AtomicBool>,
    pub(super) clipboard_epoch: AtomicU64,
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

    pub(super) fn invalidate_clipboard(&self) {
        self.clipboard_epoch.fetch_add(1, Ordering::AcqRel);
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
        self.invalidate_clipboard();
        let generation = self
            .generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        self.privacy_paused.store(paused, Ordering::Release);
        self.changed.send_replace(generation);
    }
}

pub(super) struct DisplayControls {
    pub(super) privacy: Arc<PrivacyGate>,
    modes: Arc<Mutex<Option<DisplayModeSession>>>,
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
                crate::console_desktop() == DesktopKind::Default
            }),
            allowed: false,
            notices: watch::Sender::default(),
        }
    }
}

impl DisplayControls {
    #[cfg(test)]
    pub(super) fn mock_modes(&mut self) {
        self.modes = Arc::new(Mutex::new(Some(DisplayModeSession::mock())));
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

    pub(super) fn pause(&mut self) {
        self.disable("privacyPaused");
        self.rollback_pending();
    }

    pub(super) fn detach(&mut self) {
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

impl SessionShared {
    pub(super) fn privacy_message(&self, snapshot: &SessionSnapshot) -> Option<WireMessage> {
        let paused = self.privacy.paused();
        let epoch = snapshot.epoch;
        if self.has_ext(EXT_HOST_PRIVACY_PAUSE) {
            Some(WireMessage::HostPrivacyState { paused, epoch })
        } else if self.has_ext(EXT_DESKTOP_STATE) {
            Some(WireMessage::DesktopStateChanged {
                desktop: if paused {
                    DesktopKind::ScreenSaver
                } else {
                    snapshot.desktop
                },
                controllable: !paused
                    && super::session::is_desktop_controllable(
                        snapshot.desktop,
                        snapshot.allow_uac,
                    )
                    && (!snapshot.active_ids.is_empty()
                        || snapshot.desktop == DesktopKind::Winlogon),
                epoch,
                uipi_blocked: false,
            })
        } else {
            None
        }
    }

    pub(super) fn display_command(
        &self,
        command: WireMessage,
        current: &SessionSnapshot,
        live_desktop: DesktopKind,
        generation: u64,
        refresh: &CaptureRefresh,
        responses: &mpsc::Sender<WireMessage>,
    ) -> WireMessage {
        use WireMessage::*;
        let (active_desktop, view_only) = self.display_access();
        let mut session = self.temporary_vdd.lock().unwrap_or_else(|p| p.into_inner());
        // A layout ACK pauses input even on Default, including after a successful mode change.
        let desktop_blocked = session.closed
            || self.ended.load(Ordering::Acquire)
            || self.scope_held()
            || active_desktop != DesktopKind::Default
            || current.desktop != DesktopKind::Default
            || live_desktop != DesktopKind::Default;
        let display = &mut session.display;
        let denied = if !self.privacy.permits(generation) {
            Some("privacyPaused")
        } else if desktop_blocked {
            Some("secureDesktop")
        } else if view_only && !matches!(command, ListDisplayModes { .. }) {
            Some("viewOnly")
        } else {
            None
        };
        let (request_id, monitor_id) = match &command {
            SetHostCurtain {
                request_id,
                enabled,
            } => {
                return display.set_curtain(request_id.clone(), *enabled, &current.monitors, denied)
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
        drop(session);
        let mode_guard = modes.lock().unwrap_or_else(|p| p.into_inner());
        let modes = mode_guard.as_ref();
        let denied = if !self.privacy.permits(generation) {
            Some("privacyPaused")
        } else if self.ended.load(Ordering::Acquire) || self.scope_held() || modes.is_none() {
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
            return DisplayModes {
                request_id,
                monitor_id,
                ok: code.is_none(),
                original: if code.is_none() { original() } else { None },
                current,
                modes: options,
                code,
            };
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
                                wake.force_layout();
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
            refresh.force_layout();
        }
        let (current, code) = match result {
            Ok(mode) => (Some(mode), None),
            Err(reason) => (None, Some(reason)),
        };
        DisplayModeResult {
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
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detach_keeps_mode_guard_but_close_retires_it_even_with_other_references() {
        let list = super::super::TempVddList::default();
        let modes = {
            let mut session = list.lock().unwrap();
            session.display.detach();
            session.display.modes.clone()
        };
        assert!(modes.lock().unwrap().is_some());
        super::super::close_displays(&list);
        assert!(modes.lock().unwrap().is_none());
    }

    #[test]
    fn dismissal_overrides_a_queued_curtain_success() {
        let mut display = DisplayControls::default();
        display.set_allowed(true);
        let mut response = curtain_state(Some("curtain".into()), true, true, None);
        display.privacy.set(true);
        display.notify(Some("privacyPaused"));
        display.reconcile(&mut response);
        assert_eq!(
            response,
            curtain_state(
                Some("curtain".into()),
                false,
                true,
                Some("privacyPaused".into())
            )
        );
        display.set_allowed(false);
        display.reconcile(&mut response);
        assert_eq!(
            response,
            curtain_state(
                Some("curtain".into()),
                false,
                false,
                Some("disabledByHost".into())
            )
        );
    }
}
