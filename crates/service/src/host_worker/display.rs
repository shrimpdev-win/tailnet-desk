//! Session-owned display changes and privacy gates survive transport replacement.
use super::{
    session::{SessionShared, SessionSnapshot},
    video::CaptureRefresh,
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Condvar, Mutex, MutexGuard, TryLockError,
    },
    time::{Duration, Instant},
};
use tailnet_desk_capture::{
    cover::{CoverParts, CurtainInner, Screens, Watch, WatchedCover},
    CurtainError, DisplayModeSession, HostPrivacyCurtain, PendingModes,
};
use tailnet_desk_protocol::{
    DesktopKind, DisplayModeOption, MediaGate, MonitorInfo, WireMessage, DISPLAY_MODE_CONFIRM_SECS,
    EXT_DESKTOP_STATE, EXT_HOST_PRIVACY_PAUSE,
};
use tokio::sync::{mpsc, watch};

/// Session-owned privacy and media gate backed by the shared
/// [`tailnet_desk_protocol::MediaGate`] single-atomic state machine.
pub(super) struct PrivacyGate {
    media: MediaGate,
    pub(super) clipboard_epoch: AtomicU64,
    // A revoked grant must stay revoked even if sharing resumes during a driver restart.
    vdd_epoch: AtomicU64,
    // Privacy-pause toggle generation (used by display/file/input pause checks
    // and HostPrivacyState announcements; starts at 0 until first privacy toggle).
    privacy_generation: AtomicU64,
    changed: watch::Sender<u64>,
    // Fired on every MediaGate transition (privacy, desktop, Winlogon, UAC, close/reopen).
    media_changed: watch::Sender<u32>,
}

impl Default for PrivacyGate {
    fn default() -> Self {
        let media = MediaGate::new();
        let (media_changed, _) = watch::channel(media.epoch());
        Self {
            media,
            clipboard_epoch: AtomicU64::new(0),
            vdd_epoch: AtomicU64::new(0),
            privacy_generation: AtomicU64::new(0),
            changed: watch::Sender::default(),
            media_changed,
        }
    }
}

impl PrivacyGate {
    pub(super) fn paused(&self) -> bool {
        self.media.is_privacy_paused()
    }

    pub(super) fn generation(&self) -> u64 {
        self.privacy_generation.load(Ordering::Acquire)
    }

    pub(super) fn permits(&self, generation: u64) -> bool {
        !self.paused() && generation == self.generation()
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    pub(super) fn media_epoch(&self) -> u32 {
        self.media.epoch()
    }

    pub(super) fn allow_video_for_epoch(&self, epoch: u32) -> bool {
        self.media.allow_video_for_epoch(epoch)
    }

    pub(super) fn video_epoch_if_allowed(&self) -> Option<u32> {
        self.media.video_epoch_if_allowed()
    }

    pub(super) fn subscribe_media(&self) -> watch::Receiver<u32> {
        self.media_changed.subscribe()
    }

    /// Marks the session authenticated on `desktop`/`allow_uac`, reopening a
    /// transport-closed gate on a fresh epoch while preserving `privacy_paused`.
    pub(super) fn activate_session(&self, desktop: DesktopKind, allow_uac: bool) -> u32 {
        let before = self.media.epoch();
        self.media.set_authenticated(true);
        self.media.set_allow_uac(allow_uac);
        let mut epoch = self.media.set_desktop(desktop);
        if self.media.is_closed() {
            epoch = self.media.reopen();
        }
        if epoch != before {
            self.media_changed.send_replace(epoch);
        }
        epoch
    }

    /// Synchronizes desktop and UAC policy into `MediaGate`. Pass `bump = true`
    /// to force an epoch advance even when desktop/UAC flags did not change
    /// (e.g., monitor layout transitions).
    pub(super) fn sync_desktop(&self, desktop: DesktopKind, allow_uac: bool, bump: bool) -> u32 {
        let before = self.media.epoch();
        self.media.set_allow_uac(allow_uac);
        let mut epoch = self.media.set_desktop(desktop);
        if bump && epoch == before {
            epoch = self.media.bump_epoch();
        }
        if epoch != before {
            self.media_changed.send_replace(epoch);
        }
        epoch
    }

    pub(super) fn set_allow_uac(&self, allow_uac: bool) -> u32 {
        let before = self.media.epoch();
        let epoch = self.media.set_allow_uac(allow_uac);
        if epoch != before {
            self.media_changed.send_replace(epoch);
        }
        epoch
    }

    /// Atomically closes the underlying `MediaGate` and advances its epoch so
    /// every in-flight video frame is immediately rejected.
    pub(super) fn close_media(&self) -> u32 {
        self.invalidate_vdd();
        let epoch = self.media.bump_epoch_and_close();
        self.media_changed.send_replace(epoch);
        epoch
    }

    /// Clears a transport/scope close latch on a fresh epoch while preserving
    /// `privacy_paused`, desktop, and UAC policy flags.
    pub(super) fn reopen_media(&self) -> u32 {
        if !self.media.is_closed() {
            return self.media.epoch();
        }
        let epoch = self.media.reopen();
        self.media_changed.send_replace(epoch);
        epoch
    }

    pub(super) fn invalidate_clipboard(&self) {
        self.clipboard_epoch.fetch_add(1, Ordering::AcqRel);
    }

    pub(super) fn vdd_epoch(&self) -> u64 {
        self.vdd_epoch.load(Ordering::Acquire)
    }

    pub(super) fn invalidate_vdd(&self) {
        self.vdd_epoch.fetch_add(1, Ordering::AcqRel);
    }

    // Serialized by the session display lock. Close before retiring old work
    // and publish a new generation before reopening.
    pub(super) fn set(&self, paused: bool) {
        if self.paused() == paused {
            return;
        }
        let mut media_epoch = if paused {
            self.invalidate_vdd();
            self.media.set_privacy_paused(true)
        } else {
            self.media.epoch()
        };
        self.invalidate_clipboard();
        let generation = self
            .privacy_generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        if !paused {
            media_epoch = self.media.set_privacy_paused(false);
        }
        self.media_changed.send_replace(media_epoch);
        self.changed.send_replace(generation);
    }
}

/// Decoupled host-curtain controller with lock-free active/allowed reads and a
/// dedicated Win32 operation lock separate from `temporary_vdd` and `WorkerState::inner`.
pub(super) struct CurtainControl {
    inner: Mutex<CurtainInner>,
    // Only ever held for a moment.
    watch: Mutex<Watch>,
    screens: Screens,
    // The windows are up. That alone does not make a cover, see `is_active()`.
    active: Arc<AtomicBool>,
    allowed: AtomicBool,
    revoke_gen: AtomicU64,
    desktop: fn() -> DesktopKind,
    notices: watch::Sender<Option<WireMessage>>,
}

impl Default for CurtainControl {
    fn default() -> Self {
        Self::new(HostPrivacyCurtain::with_desktop_check(|| {
            crate::console_desktop() == DesktopKind::Default
        }))
    }
}

impl WatchedCover for CurtainControl {
    fn parts(&self) -> CoverParts<'_> {
        CoverParts {
            inner: &self.inner,
            watch: &self.watch,
            screens: &self.screens,
            windows: &self.active,
            revoke_gen: &self.revoke_gen,
        }
    }

    fn tell_off(&self, reason: Option<&str>) {
        self.notify_state(false, reason);
    }

    // The screens cannot be read on the lock screen or a UAC prompt, which is no fault.
    fn reason(&self, why: CurtainError) -> String {
        let secure = why == CurtainError::ApplyFailed && (self.desktop)() != DesktopKind::Default;
        let why = if secure {
            CurtainError::SecureDesktop
        } else {
            why
        };
        why.to_string()
    }
}

impl CurtainControl {
    pub(super) fn new(curtain: HostPrivacyCurtain) -> Self {
        let active = curtain.active_flag();
        Self {
            inner: Mutex::new(CurtainInner::new(curtain)),
            watch: Mutex::default(),
            screens: Screens::default(),
            active,
            allowed: AtomicBool::new(false),
            revoke_gen: AtomicU64::new(0),
            desktop: crate::console_desktop,
            notices: watch::Sender::default(),
        }
    }

    /// Whether every screen is known to be covered.
    pub(super) fn is_active(&self) -> bool {
        self.active()
    }

    pub(super) fn is_allowed(&self) -> bool {
        self.allowed.load(Ordering::Acquire)
    }

    pub(super) fn connect(&self) -> watch::Receiver<Option<WireMessage>> {
        let rx = self.notices.subscribe();
        self.notify((!self.is_allowed()).then_some("disabledByHost"));
        rx
    }

    fn notify_state(&self, active: bool, reason: Option<&str>) {
        self.notices.send_replace(Some(curtain_state(
            None,
            active,
            self.is_allowed(),
            reason.map(str::to_owned),
        )));
    }

    pub(super) fn notify(&self, reason: Option<&str>) {
        self.while_known(|on| self.notify_state(on, reason));
    }

    // A local dismissal or policy notification may overtake a queued response.
    // Lock-free so `write_session_packets` never waits on Win32 curtain toggles.
    pub(super) fn reconcile(&self, message: &mut WireMessage) {
        if let WireMessage::HostCurtainState {
            active,
            allowed,
            reason,
            ..
        } = message
        {
            let live_allowed = self.is_allowed();
            let live = self.is_active() && live_allowed;
            if *active != live || *allowed != live_allowed {
                *active = live;
                *allowed = live_allowed;
                *reason = match self.notices.borrow().as_ref() {
                    Some(WireMessage::HostCurtainState { reason, .. }) if !live => reason.clone(),
                    _ => None,
                };
            }
        }
    }

    pub(super) fn set_allowed(self: &Arc<Self>, allowed: bool) {
        let prev = self.allowed.swap(allowed, Ordering::AcqRel);
        if prev != allowed {
            if !allowed {
                self.end(Some("disabledByHost"), true);
            } else {
                self.notify(None);
            }
        }
    }

    pub(super) fn disable(self: &Arc<Self>, reason: &str) {
        self.end(Some(reason), false);
    }

    pub(super) fn disable_silent(self: &Arc<Self>) {
        self.end(None, false);
    }

    /// `asked` is from when the request was received, and `denied` from later: whatever
    /// forbids a cover after that cancels the request. `screens` reads the monitors to cover.
    /// `None`: their sizes are not certain.
    pub(super) fn set_curtain(
        self: &Arc<Self>,
        id: String,
        enabled: bool,
        asked: u64,
        screens: impl Fn() -> Option<Vec<MonitorInfo>>,
        denied: Option<&str>,
    ) -> WireMessage {
        let denied = (!self.is_allowed()).then_some("disabledByHost").or(denied);
        let reason = if let Some(reason) = denied {
            Some(reason.to_owned())
        } else if enabled {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            self.turn_on(&mut guard, asked, screens).err()
        } else {
            self.turn_off(asked);
            None
        };
        curtain_state(Some(id), self.is_active(), self.is_allowed(), reason)
    }
}

/// The monitors as they are now. The list that the session last announced can be older. A
/// window covers only the size it was made for, so there is no answer while a display mode
/// still has to be restored. No session starts before the last one has restored its modes,
/// except those that wait for the normal desktop: `ended_restored`.
fn screens_to_cover(
    modes: &Mutex<Option<DisplayModeSession>>,
    ended_restored: bool,
    read: impl FnOnce() -> Option<Vec<MonitorInfo>>,
) -> Option<Vec<MonitorInfo>> {
    {
        // Whoever holds this may be restoring a mode.
        let modes = match modes.try_lock() {
            Ok(modes) => modes,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        if let Some(owed) = modes.as_ref().filter(|m| !m.settled()) {
            // Until that works no cover is made, so each request is another chance.
            owed.settle_soon();
            return None;
        }
    }
    if !ended_restored {
        return None;
    }
    read().filter(|monitors| !monitors.is_empty())
}

/// A driver operation can still owe an output even when the cleanup queue is empty.
#[derive(Default)]
pub(super) struct PendingWork {
    state: Mutex<PendingState>,
    finished: Condvar,
}

#[derive(Default)]
struct PendingState {
    running: usize,
    // Only adds still outstanding when admission closes need proof of completion.
    exit_started: Option<Instant>,
    unconfirmed: bool,
}

pub(super) struct PendingJob {
    work: Arc<PendingWork>,
    confirmed: bool,
}

impl PendingWork {
    fn state(&self) -> MutexGuard<'_, PendingState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn reserve(self: &Arc<Self>) -> PendingJob {
        self.state().running += 1;
        PendingJob {
            work: Arc::clone(self),
            confirmed: false,
        }
    }

    /// Snapshot under the completion lock: a failure before shutdown cannot
    /// taint a later exit, and one during teardown cannot race the ACK.
    pub(super) fn start_exit(&self) -> Option<Instant> {
        let mut state = self.state();
        if state.running != 0 {
            state.exit_started.get_or_insert_with(Instant::now);
        }
        state.exit_started
    }

    pub(super) fn unconfirmed(&self) -> bool {
        self.state().unconfirmed
    }

    #[cfg(test)]
    pub(super) fn pending(&self) -> bool {
        self.state().running != 0
    }

    pub(super) fn wait(&self, limit: Duration) -> bool {
        let (state, _) = self
            .finished
            .wait_timeout_while(self.state(), limit, |state| state.running != 0)
            .unwrap_or_else(|p| p.into_inner());
        state.running == 0
    }
}

impl PendingJob {
    pub(super) fn confirm(mut self) {
        self.confirmed = true;
    }
}

impl Drop for PendingJob {
    fn drop(&mut self) {
        let mut state = self.work.state();
        if !self.confirmed && state.exit_started.is_some() {
            state.unconfirmed = true;
        }
        state.running -= 1;
        drop(state);
        self.work.finished.notify_all();
    }
}

pub(super) type SharedModes = Arc<Mutex<Option<DisplayModeSession>>>;

pub(super) struct DisplayControls {
    pub(super) privacy: Arc<PrivacyGate>,
    pub(super) modes: SharedModes,
    // Cancels a change of `modes` without waiting for those who use them.
    pub(super) pending: PendingModes,
    pub(super) curtain: Arc<CurtainControl>,
}

fn lock_modes_within(
    modes: &Mutex<Option<DisplayModeSession>>,
    patience: Duration,
) -> Option<MutexGuard<'_, Option<DisplayModeSession>>> {
    let end = Instant::now() + patience;
    loop {
        match modes.try_lock() {
            Ok(guard) => return Some(guard),
            Err(TryLockError::Poisoned(p)) => return Some(p.into_inner()),
            Err(TryLockError::WouldBlock) if Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(TryLockError::WouldBlock) => return None,
        }
    }
}

fn refused_display_command(
    command: &WireMessage,
    request_id: String,
    monitor_id: u32,
    code: &str,
) -> WireMessage {
    let code = Some(code.to_owned());
    if matches!(command, WireMessage::ListDisplayModes { .. }) {
        return WireMessage::DisplayModes {
            request_id,
            monitor_id,
            ok: false,
            original: None,
            current: None,
            modes: vec![],
            code,
        };
    }
    WireMessage::DisplayModeResult {
        request_id,
        monitor_id,
        ok: false,
        pending_confirm: false,
        confirm_secs: 0,
        reverted: false,
        has_original: false,
        current: None,
        code,
    }
}

pub(super) fn finish_close(curtain: &Arc<CurtainControl>, modes: &SharedModes) {
    curtain.disable_silent();
    // Take ownership before VDD removal. Drop also retries failed restores.
    if let Some(modes) = modes.lock().unwrap_or_else(|p| p.into_inner()).take() {
        if let Err(reason) = modes.restore_all_originals() {
            tracing::warn!(%reason, "retrying display restoration at session exit");
        }
    }
}

/// A curtain that is not allowed any more can stay up until a pending Win32 call
/// ends. Viewers refuse that combination and disconnect, so it counts as gone.
fn curtain_state(
    request_id: Option<String>,
    active: bool,
    allowed: bool,
    reason: Option<String>,
) -> WireMessage {
    WireMessage::HostCurtainState {
        request_id,
        active: active && allowed,
        allowed,
        reason,
    }
}

impl Default for DisplayControls {
    fn default() -> Self {
        let modes = DisplayModeSession::new();
        Self {
            privacy: Arc::default(),
            pending: modes.pending(),
            modes: Arc::new(Mutex::new(Some(modes))),
            curtain: Arc::default(),
        }
    }
}

impl DisplayControls {
    #[cfg(test)]
    pub(super) fn mock_modes(&mut self) {
        self.use_modes(DisplayModeSession::mock());
    }

    #[cfg(test)]
    fn use_modes(&mut self, modes: DisplayModeSession) {
        self.pending = modes.pending();
        self.modes = Arc::new(Mutex::new(Some(modes)));
    }

    #[cfg(test)]
    pub(super) fn active(&self) -> bool {
        self.curtain.is_active()
    }

    #[cfg(test)]
    pub(super) fn connect(&self) -> watch::Receiver<Option<WireMessage>> {
        self.curtain.connect()
    }

    #[cfg(test)]
    fn notify(&self, reason: Option<&str>) {
        self.curtain.notify(reason);
    }

    #[cfg(test)]
    pub(super) fn reconcile(&self, message: &mut WireMessage) {
        self.curtain.reconcile(message);
    }

    #[cfg(test)]
    pub(super) fn set_allowed(&self, allowed: bool) {
        self.curtain.set_allowed(allowed);
    }

    #[cfg(test)]
    pub(super) fn detach(&self) {
        self.curtain.disable_silent();
        self.pending.cancel();
    }

    pub(super) fn close_handles(&self) -> (Arc<CurtainControl>, SharedModes) {
        (self.curtain.clone(), self.modes.clone())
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

    /// `received` is the `asked()` of the cover from when the command was received.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn display_command(
        &self,
        command: WireMessage,
        current: &SessionSnapshot,
        live_desktop: DesktopKind,
        generation: u64,
        received: u64,
        refresh: &CaptureRefresh,
        responses: &mpsc::Sender<WireMessage>,
    ) -> WireMessage {
        use WireMessage::*;
        let (active_desktop, view_only) = self.display_access();
        let (closed, curtain, modes, asked) = {
            let session = self.temporary_vdd.lock().unwrap_or_else(|p| p.into_inner());
            (
                session.closed,
                session.display.curtain.clone(),
                session.display.modes.clone(),
                session.display.pending.asked(),
            )
        };
        // A layout ACK pauses input even on Default, including after a successful mode change.
        let desktop_blocked = closed
            || self.ended.load(Ordering::Acquire)
            || self.scope_held()
            || active_desktop != DesktopKind::Default
            || current.desktop != DesktopKind::Default
            || live_desktop != DesktopKind::Default;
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
                // Curtain creation/teardown runs completely outside `temporary_vdd`
                // and `WorkerState::inner`, guarded only by `CurtainControl::inner`.
                let screens = || {
                    let ended = DisplayModeSession::ended_restored();
                    screens_to_cover(&modes, ended, &*curtain.screens.read)
                };
                let id = request_id.clone();
                return curtain.set_curtain(id, *enabled, received, screens, denied);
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
        // hold the temporary_vdd or curtain lock during enumeration or a mode change.
        // Confirm/revert answers wait briefly so a finishing restore does not drop them;
        // list/set refuse immediately rather than stalling session input and heartbeats.
        let answering = matches!(
            command,
            ConfirmDisplayMode { .. } | RevertDisplayMode { .. }
        );
        let patience = Duration::from_millis(if answering { 200 } else { 0 });
        let Some(mode_guard) = lock_modes_within(&modes, patience) else {
            tracing::info!("display command refused while the display driver is busy");
            let code = if self.privacy.permits(generation) {
                denied.unwrap_or("applyFailed")
            } else {
                "privacyPaused"
            };
            return refused_display_command(&command, request_id, monitor_id, code);
        };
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
                        .set_asked(
                            asked,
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
                } => modes.revert_on(&request_id, monitor_id, name, restore_original),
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
    use tailnet_desk_capture::CloseRequest;

    #[test]
    fn detach_keeps_mode_guard_but_close_retires_it_even_with_other_references() {
        let list = super::super::TempVddList::default();
        let modes = {
            let session = list.lock().unwrap();
            session.display.detach();
            session.display.modes.clone()
        };
        assert!(modes.lock().unwrap().is_some());
        super::super::close_displays(&list);
        assert!(modes.lock().unwrap().is_none());
    }

    #[test]
    fn dismissal_overrides_a_queued_curtain_success() {
        let display = DisplayControls::default();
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

    #[test]
    fn curtain_reads_and_reconcile_never_block_while_curtain_op_lock_is_held() {
        let display = DisplayControls::default();
        display.set_allowed(true);
        let _busy = display.curtain.inner.lock().unwrap();
        // While Win32 enable/disable holds `CurtainControl::inner`, lock-free
        // summary reads, `reconcile`, and `set_allowed(false)` must complete immediately.
        assert!(!display.active());
        let mut msg = curtain_state(Some("c".into()), true, true, None);
        display.reconcile(&mut msg);
        assert_eq!(msg, curtain_state(Some("c".into()), false, true, None));
        display.set_allowed(false);
        assert!(!display.curtain.is_allowed());
        display.reconcile(&mut msg);
        assert_eq!(
            msg,
            curtain_state(
                Some("c".into()),
                false,
                false,
                Some("disabledByHost".into())
            )
        );
    }

    #[test]
    fn a_curtain_that_is_still_going_down_is_never_reported_as_up_but_forbidden() {
        let display = DisplayControls::default();
        display.set_allowed(true);
        let mut notices = display.connect();
        let busy = display.curtain.inner.lock().unwrap();
        pretend_on(&display.curtain);
        let mut queued = curtain_state(Some("c".into()), true, true, None);
        display.set_allowed(false);
        assert!(!display.active());

        display.reconcile(&mut queued);
        display.notify(None);
        let notice = notices.borrow_and_update().clone().unwrap();
        // It is refused at once, although someone is still changing the windows.
        let answer = display
            .curtain
            .set_curtain("d".into(), true, 0, || None, None);
        for message in [queued, notice, answer] {
            assert!(tailnet_desk_protocol::encode_wire_message(&message).is_ok());
            let WireMessage::HostCurtainState {
                active, allowed, ..
            } = message
            else {
                panic!("expected a curtain state");
            };
            assert!(!active && !allowed);
        }
        drop(busy);
    }

    #[test]
    fn a_cover_that_is_still_up_after_it_was_forbidden_is_told_as_gone() {
        let display = DisplayControls::default();
        display.set_allowed(true);
        let mut notices = display.connect();
        pretend_on(&display.curtain);
        let mut queued = curtain_state(Some("c".into()), true, true, None);
        // The moment between the two steps of `set_allowed(false)`.
        display.curtain.allowed.store(false, Ordering::Release);

        display.reconcile(&mut queued);
        display.notify(None);
        let notice = notices.borrow_and_update().clone().unwrap();
        let answer = display
            .curtain
            .set_curtain("d".into(), true, 0, || None, None);
        assert!(display.active(), "the cover has to be up all the time");
        for message in [queued, notice, answer] {
            assert!(tailnet_desk_protocol::encode_wire_message(&message).is_ok());
            let WireMessage::HostCurtainState {
                active, allowed, ..
            } = message
            else {
                panic!("expected a curtain state");
            };
            assert!(!active && !allowed);
        }
    }

    /// Windows that are not real. They close when they are told to.
    fn fake_windows(curtain: &CurtainControl) {
        let close = CloseRequest::default();
        curtain.watch().begin(close.clone());
        curtain.active.store(true, Ordering::Release);
        let up = Arc::downgrade(&curtain.active);
        std::thread::spawn(move || {
            while let Some(up) = up.upgrade() {
                if close.is_marked() {
                    return up.store(false, Ordering::Release);
                }
                drop(up);
                std::thread::sleep(Duration::from_millis(1));
            }
        });
    }

    /// As if the screens had just been compared.
    fn pretend_on(curtain: &CurtainControl) {
        fake_windows(curtain);
        curtain
            .watch()
            .restart(Some(Instant::now() + Duration::from_secs(60)));
    }

    const LIMIT: Duration = Duration::from_secs(1);

    fn a_monitor() -> MonitorInfo {
        MonitorInfo {
            id: 1,
            name: r"\\.\DISPLAY1".into(),
            width: 1920,
            height: 1080,
            origin_x: 0,
            origin_y: 0,
            dpi_scale_percent: 100,
            is_primary: true,
            is_virtual: false,
        }
    }

    /// A cover of one screen without windows. `read` gets the number of the look.
    fn watched_cover(
        desktop: fn() -> DesktopKind,
        read: impl Fn(u64) -> Option<Vec<MonitorInfo>> + Send + Sync + 'static,
        cover: impl Fn(&[MonitorInfo]) -> Result<(), CurtainError> + Send + Sync + 'static,
    ) -> DisplayControls {
        let looks = AtomicU64::new(0);
        let curtain = CurtainControl {
            screens: Screens {
                read: Arc::new(move || read(looks.fetch_add(1, Ordering::AcqRel))),
                cover: Arc::new(move |_, monitors| cover(monitors)),
                every: Duration::from_millis(100),
                retry: Duration::from_millis(30),
                limit: LIMIT,
            },
            desktop,
            ..Default::default()
        };
        let display = DisplayControls {
            curtain: Arc::new(curtain),
            ..Default::default()
        };
        display.set_allowed(true);
        let curtain = &display.curtain;
        fake_windows(curtain);
        curtain.inner.lock().unwrap().set_covered(vec![a_monitor()]);
        assert!(curtain.start_watch(0, Instant::now()));
        display
    }

    fn eventually(what: &str, done: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < end, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn goes_off(display: &DisplayControls, reason: &str) {
        let told = Some(curtain_state(None, false, true, Some(reason.into())));
        eventually("both sides still show a cover", || {
            !display.active() && *display.curtain.notices.borrow() == told
        });
        eventually("the windows stayed", || !display.curtain.windows_up());
    }

    const DEFAULT: fn() -> DesktopKind = || DesktopKind::Default;

    #[test]
    fn windows_alone_are_not_a_cover() {
        let display = DisplayControls::default();
        display.set_allowed(true);
        display.curtain.active.store(true, Ordering::Release);
        assert!(!display.active(), "nobody has looked at the screens");
        let mut queued = curtain_state(Some("c".into()), true, true, None);
        display.reconcile(&mut queued);
        assert_eq!(queued, curtain_state(Some("c".into()), false, true, None));
    }

    #[test]
    fn a_screen_that_comes_back_is_covered_whatever_the_viewer_supports() {
        let mut second = a_monitor();
        second.id += 1;
        second.origin_x += 1920;
        let both = vec![a_monitor(), second];
        let now = both.clone();
        let made = Arc::new(Mutex::new(vec![]));
        let record = made.clone();
        let display = watched_cover(
            DEFAULT,
            move |look| {
                Some(if look < 4 {
                    vec![a_monitor()]
                } else {
                    now.clone()
                })
            },
            move |monitors| {
                record.lock().unwrap().push(monitors.to_vec());
                Ok(())
            },
        );
        let end = Instant::now() + LIMIT * 2;
        while Instant::now() < end {
            assert!(display.active());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(*made.lock().unwrap(), [both]);
        display.curtain.disable("viewOnly");
        assert!(!display.active());
        eventually("the watch outlived its cover", || {
            Arc::weak_count(&display.curtain) == 0
        });
    }

    #[test]
    fn a_cover_that_cannot_be_checked_or_moved_ends_with_the_right_reason() {
        let fails = |_: &[MonitorInfo]| Err(CurtainError::ApplyFailed);
        let once = |look| (look == 0).then(|| vec![a_monitor()]);
        goes_off(&watched_cover(DEFAULT, once, fails), "applyFailed");
        let mut grown = a_monitor();
        grown.width += 640;
        let grows = move |look| Some(vec![if look < 2 { a_monitor() } else { grown.clone() }]);
        goes_off(&watched_cover(DEFAULT, grows, fails), "applyFailed");
        // A UAC prompt or the lock screen: the screens cannot be read there either.
        let locked = watched_cover(|| DesktopKind::Winlogon, once, fails);
        goes_off(&locked, "secureDesktop");
    }

    #[test]
    fn a_connection_that_comes_back_never_shows_a_cover_that_is_going_down() {
        let display = watched_cover(DEFAULT, |_| Some(vec![a_monitor()]), |_| Ok(()));
        let changing = display.curtain.inner.lock().unwrap();
        // The connection is lost, and nobody is told why.
        display.curtain.disable_silent();
        assert!(!display.active());
        let mut notices = display.connect();
        let off = curtain_state(None, false, true, None);
        assert_eq!(*notices.borrow_and_update(), Some(off.clone()));
        let mut queued = curtain_state(None, true, true, None);
        display.reconcile(&mut queued);
        assert_eq!(queued, off);
        drop(changing);
        eventually("the windows stayed", || !display.curtain.windows_up());
        assert!(!notices.has_changed().unwrap(), "told twice");
    }

    #[test]
    fn a_request_that_ends_the_cover_is_told_apart_from_its_answer() {
        for (enabled, reason) in [(true, Some("applyFailed")), (false, None)] {
            let display = watched_cover(DEFAULT, |_| Some(vec![a_monitor()]), |_| Ok(()));
            let mut notices = display.connect();
            notices.borrow_and_update();
            let curtain = &display.curtain;
            let asked = curtain.asked();
            let answer = curtain.set_curtain("c".into(), enabled, asked, || None, None);
            let off = |id| curtain_state(id, false, true, reason.map(str::to_owned));
            assert_eq!(answer, off(Some("c".into())));
            assert!(notices.has_changed().unwrap(), "only the answer tells it");
            assert_eq!(*notices.borrow_and_update(), Some(off(None)));
        }
    }

    /// A session whose cover never opens a window: it is refused as soon as it is tried.
    fn a_session(
        desktop: fn() -> DesktopKind,
        modes: DisplayModeSession,
        read: impl Fn() -> Option<Vec<MonitorInfo>> + Send + Sync + 'static,
    ) -> (SessionShared, Arc<AtomicBool>, std::path::PathBuf) {
        let (mut shared, dir) = super::super::session::clipboard_fixture();
        let tried = Arc::new(AtomicBool::new(false));
        let seen = tried.clone();
        let mut curtain = CurtainControl::new(HostPrivacyCurtain::with_desktop_check(move || {
            seen.store(true, Ordering::Release);
            false
        }));
        curtain.desktop = desktop;
        curtain.screens.read = Arc::new(read);
        shared.curtain = Arc::new(curtain);
        shared.curtain.set_allowed(true);
        {
            let mut session = shared.temporary_vdd.lock().unwrap();
            session.display.curtain = shared.curtain.clone();
            session.display.use_modes(modes);
        }
        (shared, tried, dir)
    }

    fn ask_cover(shared: &SessionShared, enabled: bool) -> Option<String> {
        let command = WireMessage::SetHostCurtain {
            request_id: "c".into(),
            enabled,
        };
        let layout = SessionSnapshot::initial(vec![a_monitor()], false);
        let wake = CaptureRefresh::for_test();
        let (tx, _rx) = mpsc::channel(1);
        let desktop = DesktopKind::Default;
        let received = shared.curtain.asked();
        match shared.display_command(command, &layout, desktop, 0, received, &wake, &tx) {
            WireMessage::HostCurtainState { active, reason, .. } => {
                assert!(!active);
                reason
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_cover_is_made_for_the_real_screens_not_the_announced_ones() {
        let live = || Some(vec![a_monitor()]);
        let (shared, tried, dir) = a_session(DEFAULT, DisplayModeSession::mock(), live);
        assert_eq!(ask_cover(&shared, true).as_deref(), Some("secureDesktop"));
        assert!(tried.load(Ordering::Acquire));
        let _ = std::fs::remove_dir_all(dir);

        // The announced list does not help when the real one is not known.
        let winlogon: fn() -> DesktopKind = || DesktopKind::Winlogon;
        for (desktop, reason) in [(DEFAULT, "applyFailed"), (winlogon, "secureDesktop")] {
            let (shared, tried, dir) = a_session(desktop, DisplayModeSession::mock(), || None);
            assert_eq!(ask_cover(&shared, true).as_deref(), Some(reason));
            assert!(!tried.load(Ordering::Acquire));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_lost_connection_does_not_wait_for_a_driver_that_hangs() {
        let (go_on, hang) = std::sync::mpsc::channel::<()>();
        let hang = Mutex::new(hang);
        let modes = DisplayModeSession::mock_with(Duration::from_secs(60), move || {
            let _ = hang.lock().unwrap().recv();
            Ok(())
        });
        let target = DisplayModeOption {
            width: 1280,
            height: 720,
            refresh_hz: 60,
        };
        modes.set("m", 1, "a", target, |_| {}).unwrap();
        let mut display = DisplayControls::default();
        display.modes = Arc::new(Mutex::new(Some(modes)));
        display.pending = display.modes.lock().unwrap().as_ref().unwrap().pending();
        let display = Arc::new(display);
        let detach = || {
            let (done, finished) = std::sync::mpsc::channel();
            let display = display.clone();
            std::thread::spawn(move || {
                display.detach();
                let _ = done.send(());
            });
            finished.recv_timeout(Duration::from_secs(3))
        };
        // A display command is on its way as well, and then only the restore hangs.
        let command = display.modes.lock().unwrap();
        let first = detach();
        drop(command);
        let second = detach();
        drop(go_on);
        assert!(first.is_ok() && second.is_ok(), "waited for the driver");
        eventually("the change was never undone", || {
            let modes = display.modes.lock().unwrap();
            modes.as_ref().is_some_and(DisplayModeSession::settled)
        });
    }

    #[test]
    fn no_cover_is_made_while_a_display_mode_is_owed() {
        let broken = Arc::new(AtomicBool::new(true));
        let driver = broken.clone();
        let modes = DisplayModeSession::mock_with(Duration::from_secs(15), move || {
            let failed = driver.load(Ordering::Acquire);
            (!failed)
                .then_some(())
                .ok_or(tailnet_desk_capture::DisplayModeError::ApplyFailed)
        });
        let live = || Some(vec![a_monitor()]);
        let (shared, tried, dir) = a_session(DEFAULT, modes, live);
        let (modes, pending) = {
            let session = shared.temporary_vdd.lock().unwrap();
            (
                session.display.modes.clone(),
                session.display.pending.clone(),
            )
        };
        let target = DisplayModeOption {
            width: 1280,
            height: 720,
            refresh_hz: 60,
        };
        let name = a_monitor().name;
        let set = |m: &DisplayModeSession| m.set("m", 1, &name, target, |_| {}).unwrap();
        set(modes.lock().unwrap().as_ref().unwrap());
        assert!(screens_to_cover(&modes, true, live).is_some());
        // Sharing is paused, and the driver does not go back.
        pending.cancel();
        assert_eq!(ask_cover(&shared, true).as_deref(), Some("applyFailed"));
        assert!(!tried.load(Ordering::Acquire));
        // Turning it off never depends on the driver.
        assert_eq!(ask_cover(&shared, false), None);
        // Each request tries again, so this does not last for ever.
        broken.store(false, Ordering::Release);
        eventually("no cover was ever possible again", || {
            ask_cover(&shared, true);
            tried.load(Ordering::Acquire)
        });

        let busy = modes.lock().unwrap();
        assert!(screens_to_cover(&modes, true, live).is_none());
        drop(busy);
        // An ended session waits for the owner to unlock the PC.
        assert!(screens_to_cover(&modes, false, live).is_none());
        assert!(screens_to_cover(&modes, true, || Some(vec![])).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn privacy_gate_delegates_video_authority_to_protocol_media_gate() {
        let gate = PrivacyGate::default();
        // Default MediaGate is strictly fail-closed before authentication.
        assert_eq!(gate.video_epoch_if_allowed(), None);
        assert!(!gate.allow_video_for_epoch(gate.media_epoch()));

        let ep_open = gate.activate_session(DesktopKind::Default, false);
        assert_eq!(gate.video_epoch_if_allowed(), Some(ep_open));
        assert!(gate.allow_video_for_epoch(ep_open));

        // Privacy pause bumps MediaGate epoch and blocks prior and current epochs.
        gate.set(true);
        assert!(gate.paused());
        assert!(!gate.allow_video_for_epoch(ep_open));
        assert_eq!(gate.video_epoch_if_allowed(), None);

        // Close + reopen across transport reconnect preserves privacy pause.
        let ep_closed = gate.close_media();
        let ep_reopened = gate.activate_session(DesktopKind::Default, false);
        assert!(ep_reopened > ep_closed);
        assert!(gate.paused());
        assert_eq!(gate.video_epoch_if_allowed(), None);

        // Resuming privacy reopens on a fresh epoch; old epochs stay denied.
        gate.set(false);
        let ep_resumed = gate.video_epoch_if_allowed().unwrap();
        assert!(ep_resumed > ep_reopened);
        assert!(!gate.allow_video_for_epoch(ep_open));
        assert!(gate.allow_video_for_epoch(ep_resumed));

        // Desktop transitions enforce Winlogon UAC policy and block ScreenSaver/Unknown.
        let ep_win_denied = gate.sync_desktop(DesktopKind::Winlogon, false, false);
        assert!(!gate.allow_video_for_epoch(ep_resumed));
        assert!(!gate.allow_video_for_epoch(ep_win_denied));
        let ep_win_uac = gate.sync_desktop(DesktopKind::Winlogon, true, false);
        assert!(gate.allow_video_for_epoch(ep_win_uac));
        let ep_ss = gate.sync_desktop(DesktopKind::ScreenSaver, true, false);
        assert!(!gate.allow_video_for_epoch(ep_win_uac));
        assert!(!gate.allow_video_for_epoch(ep_ss));
        let ep_unk = gate.sync_desktop(DesktopKind::Unknown, true, false);
        assert!(!gate.allow_video_for_epoch(ep_unk));
    }

    #[test]
    fn a_display_command_does_not_wait_for_a_driver_that_hangs() {
        let (shared, _tried, dir) = a_session(DEFAULT, DisplayModeSession::mock(), || {
            Some(vec![a_monitor()])
        });
        let modes = shared.temporary_vdd.lock().unwrap().display.modes.clone();
        let layout = SessionSnapshot::initial(vec![a_monitor()], false);
        let wake = CaptureRefresh::for_test();
        let (tx, _rx) = mpsc::channel(1);
        let run = |command| match shared.display_command(
            command,
            &layout,
            DesktopKind::Default,
            0,
            0,
            &wake,
            &tx,
        ) {
            WireMessage::DisplayModes { ok, code, .. }
            | WireMessage::DisplayModeResult { ok, code, .. } => (ok, code),
            other => panic!("unexpected {other:?}"),
        };
        let (request_id, monitor_id) = ("m".to_owned(), 1);
        let list = WireMessage::ListDisplayModes {
            request_id: request_id.clone(),
            monitor_id,
        };
        let set = WireMessage::SetDisplayMode {
            request_id: request_id.clone(),
            monitor_id,
            width: 1280,
            height: 720,
            refresh_hz: 60,
        };
        let confirm = WireMessage::ConfirmDisplayMode {
            request_id: request_id.clone(),
            monitor_id,
        };
        let revert = WireMessage::RevertDisplayMode {
            request_id,
            monitor_id,
            restore_original: false,
        };

        let (held, release) = std::sync::mpsc::channel::<()>();
        let (ready, entered) = std::sync::mpsc::channel();
        let driver = {
            let modes = modes.clone();
            std::thread::spawn(move || {
                let _guard = modes.lock().unwrap();
                ready.send(()).unwrap();
                let _ = release.recv_timeout(Duration::from_secs(6));
            })
        };
        entered.recv().unwrap();
        let begun = Instant::now();
        let failed = (false, Some("applyFailed".to_owned()));
        for command in [&list, &set, &confirm, &revert] {
            assert_eq!(run(command.clone()), failed);
        }
        assert!(begun.elapsed() < Duration::from_secs(3), "held back input");
        drop(held);
        driver.join().unwrap();

        let guard = modes.lock().unwrap();
        std::thread::scope(|scope| {
            let answer =
                scope.spawn(|| lock_modes_within(&modes, Duration::from_secs(5)).is_some());
            std::thread::sleep(Duration::from_millis(20));
            drop(guard);
            assert!(answer.join().unwrap());
        });
        let _ = std::fs::remove_dir_all(dir);
    }
}
