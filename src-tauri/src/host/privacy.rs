//! Session-owned display changes and privacy gates survive transport replacement.
use super::{hotkey, negotiated, session_changed, SessionSnapshot};
use crate::display::Cleanups;
use crate::state::{AppState, Session, SessionInfoDto, R};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex, MutexGuard, OnceLock, TryLockError,
};
use std::time::{Duration, Instant};
pub(super) use tailnet_desk_capture::cover::same_screens;
use tailnet_desk_capture::{
    cover::{live_screens, CoverParts, CurtainInner, Screens, Watch, WatchedCover},
    DisplayModeSession, HostPrivacyCurtain,
};
use tailnet_desk_protocol::{
    DesktopKind, DisplayModeOption, MediaGate, MonitorInfo, WireMessage, DISPLAY_MODE_CONFIRM_SECS,
    EXT_DESKTOP_STATE, EXT_HOST_PRIVACY_PAUSE,
};
use tailnet_desk_service::{query_active_input_desktop, shortcut::Ignored};
use tauri::{AppHandle, Manager};
use tokio::sync::{mpsc, watch};

/// In-app host privacy gate: a thin adapter over the shared, I/O-free
/// [`MediaGate`] used by the service host worker, so both hosts enforce one
/// gate implementation (single `AtomicU64` epoch + policy flags).
///
/// A *generation* is the `MediaGate` epoch relative to the epoch at which the
/// gate was opened for an authenticated session (`base`), so a freshly
/// authenticated session starts at generation 0. The mapping is injective, so
/// `permits(generation)` is exactly `MediaGate::allow_video_for_epoch`: work
/// is retired even if a pause/resume pair fits in one capture tick.
pub(super) struct PrivacyGate {
    media: MediaGate,
    // MediaGate epoch that corresponds to generation 0.
    base: u32,
    changed: watch::Sender<u64>,
}

impl Default for PrivacyGate {
    /// Fail-closed (unauthenticated, `Unknown` desktop): never permits media.
    fn default() -> Self {
        let media = MediaGate::new();
        let base = media.epoch();
        Self {
            media,
            base,
            changed: watch::Sender::default(),
        }
    }
}

impl PrivacyGate {
    /// Gate for an in-app host session that has completed authentication:
    /// `authenticated = true`, `desktop = Default`, generation 0.
    pub(super) fn authenticated() -> Self {
        let media = MediaGate::new();
        media.set_authenticated(true);
        let base = media.set_desktop(DesktopKind::Default);
        Self {
            media,
            base,
            changed: watch::Sender::default(),
        }
    }

    pub(super) fn generation_for_epoch(&self, epoch: u32) -> u64 {
        u64::from(epoch.saturating_sub(self.base))
    }

    pub(super) fn epoch_for_generation(&self, generation: u64) -> Option<u32> {
        u32::try_from(generation)
            .ok()
            .and_then(|generation| self.base.checked_add(generation))
    }

    pub(super) fn media_epoch(&self) -> u32 {
        self.media.epoch()
    }

    pub(super) fn video_epoch_if_allowed(&self) -> Option<u32> {
        self.media.video_epoch_if_allowed()
    }

    pub(super) fn allow_video_for_epoch(&self, epoch: u32) -> bool {
        self.media.allow_video_for_epoch(epoch)
    }

    pub(super) fn paused(&self) -> bool {
        self.media.is_privacy_paused()
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation_for_epoch(self.media.epoch())
    }

    /// Single-load check that media is allowed *and* `generation` is current.
    pub(super) fn permits(&self, generation: u64) -> bool {
        self.epoch_for_generation(generation)
            .is_some_and(|epoch| self.media.allow_video_for_epoch(epoch))
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    // Serialized by the session display lock. The MediaGate closes and moves
    // to a new epoch in one atomic step, so old work is retired before any
    // reopened state can be observed.
    pub(super) fn set(&self, paused: bool) {
        if self.paused() == paused {
            return;
        }
        let epoch = self.media.set_privacy_paused(paused);
        self.changed.send_replace(self.generation_for_epoch(epoch));
    }

    /// Permanently closes the gate (session teardown) and retires all work.
    pub(super) fn close(&self) {
        if self.media.is_closed() {
            return;
        }
        let epoch = self.media.bump_epoch_and_close();
        self.changed.send_replace(self.generation_for_epoch(epoch));
    }

    #[cfg(test)]
    pub(super) fn media(&self) -> &MediaGate {
        &self.media
    }
}

pub(super) struct CurtainController {
    inner: Mutex<CurtainInner>,
    // Only ever held for a moment.
    watch: Mutex<Watch>,
    screens: Screens,
    // Mirrors `HostPrivacyCurtain::active_flag()`: the windows are up. That alone does not
    // make a cover, see `active()`.
    active: Arc<AtomicBool>,
    allowed: AtomicBool,
    // Goes up with everything that forbids or ends a cover. That cancels the requests from
    // before, which run without AppState.
    revoke_gen: AtomicU64,
    notices: watch::Sender<Option<WireMessage>>,
}

impl Default for CurtainController {
    fn default() -> Self {
        Self::new(HostPrivacyCurtain::with_desktop_check(|| {
            query_active_input_desktop().ok() == Some(DesktopKind::Default)
        }))
    }
}

impl WatchedCover for CurtainController {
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
}

impl CurtainController {
    fn new(curtain: HostPrivacyCurtain) -> Self {
        let active = curtain.active_flag();
        Self {
            inner: Mutex::new(CurtainInner::new(curtain)),
            watch: Mutex::default(),
            screens: Screens::default(),
            active,
            allowed: AtomicBool::new(false),
            revoke_gen: AtomicU64::new(0),
            notices: watch::Sender::default(),
        }
    }

    fn allowed(&self) -> bool {
        self.allowed.load(Ordering::Acquire)
    }

    fn notify_state(&self, active: bool, reason: Option<&str>) {
        self.notices.send_replace(Some(curtain_state(
            None,
            active,
            self.allowed(),
            reason.map(str::to_owned),
        )));
    }

    fn notify(&self, reason: Option<&str>) {
        self.while_known(|on| self.notify_state(on, reason));
    }

    /// The reason for the answer. If the cover is on again, why an earlier one ended is no
    /// reason for anything any more. The answer says that it is on, so nobody else is told.
    /// `news` is from before: a notice since then can only be about the new cover, which has
    /// ended already.
    fn turned_on(
        &self,
        done: Result<(), String>,
        news: &watch::Receiver<Option<WireMessage>>,
    ) -> Option<String> {
        done.err().or_else(|| {
            self.while_known(|on| {
                if !on && news.has_changed().is_ok_and(|new| new) {
                    return match news.borrow().as_ref() {
                        Some(WireMessage::HostCurtainState { reason, .. }) => reason.clone(),
                        _ => None,
                    };
                }
                self.notices.send_if_modified(|last| {
                    if on {
                        *last = Some(curtain_state(None, true, self.allowed(), None));
                    }
                    false
                });
                None
            })
        })
    }

    // `asked` is from when the request was received, and `denied` from later: whatever forbids
    // a cover after that cancels the request.
    // `screens` reads the monitors to cover. `None`: their sizes are not certain.
    fn set_curtain(
        self: &Arc<Self>,
        id: String,
        enabled: bool,
        asked: u64,
        screens: impl Fn() -> Option<Vec<MonitorInfo>>,
        denied: Option<&str>,
    ) -> WireMessage {
        let denied = (!self.allowed()).then_some("disabledByHost").or(denied);
        let reason = if let Some(denied) = denied {
            Some(denied.to_owned())
        } else if enabled {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let news = self.notices.subscribe();
            let done = self.turn_on(&mut guard, asked, screens);
            self.turned_on(done, &news)
        } else {
            self.turn_off(asked);
            None
        };
        curtain_state(Some(id), self.active(), self.allowed(), reason)
    }
}

/// Display modes that are being restored, for an ended session or for a cancelled change.
static RESTORES: Cleanups = Cleanups::new();
const RESTORE_WAIT: Duration = Duration::from_secs(8);

/// Whether no display mode is being restored.
pub(crate) fn modes_restored(wait: Duration) -> bool {
    RESTORES.wait(wait)
}

/// Whether the size of every display stays as it is, for a viewer that cannot follow a
/// change. This does not wait for modes that are restored only once someone unlocks this PC.
pub(super) fn sizes_are_final(wait: Duration) -> bool {
    all_restored(&RESTORES, wait, DisplayModeSession::ended_restored)
}

// `ended`: a restore that is waited for can end by being put off, so ask afterwards.
fn all_restored(restores: &Cleanups, wait: Duration, ended: impl FnOnce() -> bool) -> bool {
    restores.wait(wait) && ended()
}

/// The monitors as they are now. The list that a session began with, or that a change
/// announced, can be older than a restored mode. A window covers only the size it was
/// made for, so there is no answer while a restore is owed.
fn screens_to_cover(
    modes: &Arc<Modes>,
    read: impl FnOnce() -> Option<Vec<MonitorInfo>>,
) -> Option<Vec<MonitorInfo>> {
    // The reader loop runs this. It answers at once rather than hold back input.
    if !modes.settled() {
        modes.settle_later();
        return None;
    }
    read().filter(|monitors| !monitors.is_empty())
}

/// Exit passes here several times: from the tray, the exit request and the exit itself.
/// The first one sets the end of the wait for all of them.
pub(crate) struct ExitWait(OnceLock<Instant>);
impl ExitWait {
    pub(crate) const fn new() -> Self {
        Self(OnceLock::new())
    }

    fn wait(&self, restores: &Cleanups, limit: Duration) -> bool {
        restores.wait(self.left(limit))
    }

    /// Normal exits have separate limits. Windows session end caps both stages together.
    pub(crate) fn left(&self, limit: Duration) -> Duration {
        self.left_at(limit, Instant::now(), SESSION_END.get().copied())
    }

    fn left_at(&self, limit: Duration, now: Instant, session_end: Option<Instant>) -> Duration {
        let end = *self.0.get_or_init(|| now + limit);
        end.min(session_end.unwrap_or(end))
            .saturating_duration_since(now)
    }
}
static EXIT_WAIT: ExitWait = ExitWait::new();
static SESSION_END: OnceLock<Instant> = OnceLock::new();
#[cfg(any(windows, test))]
const SESSION_END_WAIT: Duration = Duration::from_secs(3);

#[cfg(windows)]
pub(crate) fn begin_session_end() {
    // Only on confirmation. Never wait for an unlock during sign-out.
    SESSION_END.get_or_init(|| Instant::now() + SESSION_END_WAIT);
}

/// Call after the sessions have ended. A driver that hangs must not keep the app open.
pub(crate) fn wait_for_modes_at_exit() {
    if !EXIT_WAIT.wait(&RESTORES, RESTORE_WAIT) {
        tracing::warn!("exiting before every display mode was restored");
    }
}

/// The display modes that a session changed. A driver can hold `slot` for seconds, so
/// whoever holds `AppState` only revokes here and leaves the driver to another thread.
pub(crate) struct Modes {
    slot: Mutex<ModeSlot>,
    // Where the modes are owed until they are restored.
    restores: &'static Cleanups,
    // Whether no ended session waits for the normal desktop to restore its modes. Only a
    // cover has to know: nothing else may wait for someone to unlock this PC.
    ended_restored: Box<dyn Fn() -> bool + Send + Sync>,
    // Changes that still wait for a confirmation do not survive this going up.
    revoked: AtomicU64,
    closed: AtomicBool,
}

struct ModeSlot {
    session: Option<DisplayModeSession>,
    // A change was tried. Without one there is nothing to undo.
    touched: bool,
    // `revoked` when the latest change that was made had been requested.
    set_at: u64,
}

impl Modes {
    fn new(session: DisplayModeSession) -> Self {
        Self {
            slot: Mutex::new(ModeSlot {
                session: Some(session),
                touched: false,
                set_at: 0,
            }),
            restores: &RESTORES,
            ended_restored: Box::new(DisplayModeSession::ended_restored),
            revoked: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        }
    }

    // `None` while the driver is busy.
    fn untouched(&self) -> Option<bool> {
        let slot = self.slot.try_lock().ok()?;
        Some(!slot.touched)
    }

    /// The slot, unless another thread keeps it for longer than `patience`.
    fn enter(&self, patience: Duration) -> Option<MutexGuard<'_, ModeSlot>> {
        let end = Instant::now() + patience;
        loop {
            match self.slot.try_lock() {
                Ok(slot) => return Some(slot),
                Err(TryLockError::Poisoned(p)) => return Some(p.into_inner()),
                Err(TryLockError::WouldBlock) if Instant::now() < end => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(TryLockError::WouldBlock) => return None,
            }
        }
    }

    /// Whether the size of every display is known to stay as it is.
    fn settled(&self) -> bool {
        self.restores.wait(Duration::ZERO) && (self.ended_restored)() && self.changes_undone()
    }

    // `false` while the driver is busy.
    fn changes_undone(&self) -> bool {
        self.enter(Duration::ZERO)
            .is_some_and(|slot| slot.session.as_ref().is_none_or(|s| s.settled()))
    }

    /// Tries again to undo a cancelled change when the driver failed. Until that works no
    /// cover is made, so each request for one is another chance.
    fn settle_later(self: &Arc<Self>) {
        if !self.restores.wait(Duration::ZERO) || self.changes_undone() {
            return;
        }
        let owed = self.restores.owe();
        let modes = Arc::clone(self);
        let work = move || {
            let slot = modes.slot.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(session) = slot.session.as_ref() {
                session.settle();
            }
            drop(slot);
            drop(owed);
        };
        if let Err(reason) = std::thread::Builder::new()
            .name("td-mode-settle".into())
            .spawn(work)
        {
            tracing::warn!(%reason, "cannot undo a cancelled display mode now");
        }
    }

    fn rollback_pending(self: &Arc<Self>) {
        let revoked = self.revoked.fetch_add(1, Ordering::AcqRel) + 1;
        if self.untouched() == Some(true) {
            return;
        }
        // Owed before the thread runs, so that no cover is made for the size of today.
        let owed = self.restores.owe();
        let modes = Arc::clone(self);
        let work = move || {
            modes.rollback_before(revoked);
            drop(owed);
        };
        if std::thread::Builder::new()
            .name("td-mode-rollback".into())
            .spawn(work)
            .is_err()
        {
            self.rollback_before(revoked);
        }
    }

    // A change requested after the revocation belongs to someone else.
    fn rollback_before(&self, revoked: u64) {
        let slot = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        if slot.set_at >= revoked {
            return;
        }
        let Some(modes) = slot.session.as_ref() else {
            return;
        };
        if let Some(gen) = modes.pending_generation() {
            if let Err(reason) = modes.rollback_pending_if_matching(gen) {
                tracing::warn!(%reason, "pending display restoration deferred");
            }
        }
    }

    fn close(self: &Arc<Self>) {
        self.revoked.fetch_add(1, Ordering::AcqRel);
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        if self.untouched() == Some(true) {
            return self.restore();
        }
        // Owed before the session is gone, so that the next one waits for it.
        let owed = self.restores.owe();
        let modes = Arc::clone(self);
        let work = move || {
            modes.restore();
            drop(owed);
        };
        if std::thread::Builder::new()
            .name("td-mode-close".into())
            .spawn(work)
            .is_err()
        {
            self.restore();
        }
    }

    fn restore(&self) {
        let session = {
            let mut slot = self.slot.lock().unwrap_or_else(|p| p.into_inner());
            slot.session.take()
        };
        let Some(modes) = session else { return };
        if let Err(reason) = modes.restore_all_originals() {
            // Drop retries, on the lock screen only once the normal desktop is back.
            tracing::warn!(%reason, "retrying display restoration at session exit");
        }
    }

    // Tests run side by side, so none may see what another one still has to restore.
    #[cfg(test)]
    fn mock() -> Self {
        let mut modes = Self::new(DisplayModeSession::mock());
        modes.restores = Box::leak(Box::default());
        modes.ended_restored = Box::new(|| true);
        modes
    }

    #[cfg(test)]
    pub(crate) fn ended(&self) -> bool {
        self.slot.lock().unwrap().session.is_none()
    }
}

pub(crate) struct DisplayControls {
    pub(super) privacy: Arc<PrivacyGate>,
    modes: Arc<Modes>,
    paused_at: u32,
    pub(super) curtain: Arc<CurtainController>,
}

/// A cover that is not allowed any more can stay up until a pending Win32 call ends.
/// Viewers refuse that combination and disconnect, so it counts as gone.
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
        Self {
            // Only `Session::new` builds display controls, and the in-app host
            // creates its `Session` after authentication has been accepted.
            privacy: Arc::new(PrivacyGate::authenticated()),
            modes: Arc::new(Modes::new(DisplayModeSession::new())),
            curtain: Arc::default(),
            paused_at: 0,
        }
    }
}

impl DisplayControls {
    pub(crate) fn permits(&self, generation: u64) -> bool {
        self.privacy.permits(generation)
    }
    pub(super) fn active(&self) -> bool {
        self.curtain.active()
    }

    pub(super) fn connect(&mut self) -> watch::Receiver<Option<WireMessage>> {
        let rx = self.curtain.notices.subscribe();
        self.notify((!self.curtain.allowed()).then_some("disabledByHost"));
        rx
    }

    fn notify(&self, reason: Option<&str>) {
        self.curtain.notify(reason);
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
            let permitted = self.curtain.allowed();
            let live = self.active() && permitted;
            if *active != live || *allowed != permitted {
                *active = live;
                *allowed = permitted;
                *reason = match self.curtain.notices.borrow().as_ref() {
                    Some(WireMessage::HostCurtainState { reason, .. }) if !live => reason.clone(),
                    _ => None,
                };
            }
        }
    }

    pub(super) fn set_allowed(&mut self, allowed: bool) {
        let prev = self.curtain.allowed.swap(allowed, Ordering::AcqRel);
        if prev != allowed {
            if !allowed {
                self.curtain.end(Some("disabledByHost"), true);
            } else {
                self.notify(None);
            }
        }
    }

    pub(crate) fn disable(&mut self, reason: &str) {
        self.curtain.end(Some(reason), false);
    }

    #[cfg(test)]
    pub(crate) fn test_modes(&self) -> Arc<Modes> {
        self.modes.clone()
    }

    /// Ends the cover and cancels the requests for one. Nothing here can wait.
    pub(crate) fn uncover(&mut self) {
        self.curtain.end(None, false);
    }

    pub(crate) fn detach(&mut self) {
        self.uncover();
        self.modes.rollback_pending();
    }

    pub(super) fn close(&mut self) {
        self.privacy.close();
        self.curtain.end(None, false);
        // VDD removal waits until this has restored the modes.
        self.modes.close();
    }
}

impl Drop for DisplayControls {
    fn drop(&mut self) {
        self.close();
    }
}

/// Names a pause. They are counted for the whole run of the app from the time of the first one
/// in milliseconds, so that no other session has the same number, also after a restart.
fn next_pause() -> u64 {
    static LAST: std::sync::OnceLock<AtomicU64> = std::sync::OnceLock::new();
    let last = LAST.get_or_init(|| {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        AtomicU64::new(now.map_or(0, |now| now.as_millis() as u64))
    });
    last.fetch_add(1, Ordering::Relaxed) + 1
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
            self.info.pause = Some(next_pause());
            self.host_display.paused_at = hotkey::ticks();
            if self.host_display.active() {
                self.info.host_curtain_reason = Some("privacyPaused".into());
            }
            self.host_display.disable("privacyPaused");
            self.info.host_curtain_active = false;
            if let Some(input) = &self.host_input {
                let _ = input.with_input(|i| i.release_all_stuck_keys());
            }
            self.host_display.modes.rollback_pending();
        }
    }
}

pub(crate) fn set_local(
    app: &AppHandle,
    paused: Option<bool>,
    key: Option<(&str, u32)>,
) -> R<Option<SessionInfoDto>> {
    let info = switch_local(&app.state::<AppState>(), paused, key)?;
    if let Some(info) = &info {
        session_changed(app, info);
    }
    Ok(info)
}

/// Resumes the session `key` for the user at this PC. That is no change of the settings, so
/// their lock does not matter.
pub(crate) fn resume(state: &AppState, key: (&str, u32)) -> R<Option<SessionInfoDto>> {
    switch_local(state, Some(false), Some(key))
}

/// A time at which the session `s` can be resumed.
#[cfg(test)]
pub(crate) fn later(s: &Session) -> u32 {
    s.host_display.paused_at.wrapping_add(1000)
}

/// Whether the pause that the page showed still lasts. `None` if it does not matter.
pub(crate) fn shows(state: &AppState, pause: Option<u64>) -> R<bool> {
    let inner = state.lock()?;
    let live = inner.incoming.as_ref().filter(|s| s.info.privacy_paused);
    Ok(pause.is_none() || live.is_some_and(|s| s.info.pause == pause))
}

/// Whether [`resume`] does nothing because the pause has only begun.
pub(super) fn too_soon(state: &AppState, (id, time): (&str, u32)) -> R<bool> {
    let inner = state.lock()?;
    let session = inner.incoming.as_ref().filter(|s| s.info.session_id == id);
    Ok(session
        .is_some_and(|s| s.info.privacy_paused && hotkey::too_soon(time, s.host_display.paused_at)))
}

/// The shortcut pauses the session `key`, or resumes it like [`resume`].
pub(super) fn toggle(state: &AppState, key: (&str, u32)) -> R<Option<SessionInfoDto>> {
    switch_local(state, None, Some(key))
}

/// Why this press or click does nothing.
fn ignored(session: Option<&Session>, (id, time): (&str, u32)) -> Option<Ignored> {
    let Some(s) = session.filter(|s| s.info.session_id == id) else {
        return Some(Ignored::NoSession);
    };
    let paused_at = s.host_display.paused_at;
    if !s.info.privacy_paused {
        None
    } else if !hotkey::after(time, paused_at) {
        // It was already queued when the host paused.
        Some(Ignored::BeforePause)
    } else {
        hotkey::too_soon(time, paused_at).then_some(Ignored::TooSoon)
    }
}

pub(crate) fn switch_local(
    state: &AppState,
    paused: Option<bool>,
    key: Option<(&str, u32)>,
) -> R<Option<SessionInfoDto>> {
    let mut inner = state.lock()?;
    if let Some(why) = key.and_then(|key| ignored(inner.incoming.as_ref(), key)) {
        // Only the shortcut has a time and leaves open what to do. A click shows its result.
        if paused.is_none() {
            why.log();
        }
        return Ok(None);
    }
    let Some(s) = inner.incoming.as_mut() else {
        return Ok(None);
    };
    let paused = paused.unwrap_or(!s.info.privacy_paused);
    if s.info.privacy_paused != paused {
        // Unlocked settings belong to this one pause, or to the time between two.
        state.settings_access.invalidate_leases();
    }
    s.change_privacy(paused);
    if paused {
        state.transfers.stop_session(&s.info.session_id);
    }
    Ok(Some(s.info.clone()))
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

/// Passes the state of the cover on to the viewer. `publish` shows it on this PC first and
/// at once, however long the network keeps the viewer waiting. Of several states that wait
/// for the network, the viewer needs only the last.
pub(super) async fn notices(
    mut rx: watch::Receiver<Option<WireMessage>>,
    responses: mpsc::Sender<WireMessage>,
    publish: impl Fn(WireMessage) -> R<()>,
) -> R<()> {
    let mut waiting = None;
    loop {
        tokio::select! {
            biased;
            changed = rx.changed() => {
                changed.map_err(|_| "Session ended")?;
                let next = rx.borrow_and_update().clone();
                if let Some(message) = next {
                    publish(message.clone())?;
                    waiting = Some(message);
                }
            }
            room = responses.reserve(), if waiting.is_some() => {
                let room = room.map_err(|_| "Session ended")?;
                if let Some(message) = waiting.take() {
                    room.send(message);
                }
            }
        }
    }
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

/// The answer to a display mode command that was not carried out.
fn refused(command: &WireMessage, request_id: String, monitor_id: u32, code: &str) -> WireMessage {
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

pub(super) struct Operation {
    pub current: Arc<SessionSnapshot>,
    pub generation: u64,
    /// The `asked()` of the cover from when the command was received.
    pub received: u64,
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
            received,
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
                // Never hold AppState across blocking Win32 curtain creation.
                let request_id = request_id.clone();
                let enabled = *enabled;
                let curtain = display.curtain.clone();
                let modes = display.modes.clone();
                drop(inner);
                return Ok(curtain.set_curtain(
                    request_id,
                    enabled,
                    received,
                    || screens_to_cover(&modes, live_screens),
                    denied,
                ));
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
        let shared = display.modes.clone();
        let requested_at = shared.revoked.load(Ordering::Acquire);
        drop(inner);
        let setting = matches!(command, SetDisplayMode { .. });
        // An earlier session may still be restoring this display. A mode saved now would
        // be the one it is about to undo, and even a list waits for the driver. The reader
        // loop runs this, so it answers at once rather than hold back input.
        let restoring = (setting || matches!(command, ListDisplayModes { .. }))
            && !shared.restores.wait(Duration::ZERO);
        if restoring && denied.is_none() {
            tracing::info!("display command refused while an earlier mode is being restored");
        }
        // The slot can be held by a restore that hangs in the driver. A viewer's answer to
        // a change is worth a moment: a restore that finds nothing to undo is soon over.
        // One that takes longer cancels the change, and the answer comes too late anyway.
        let answering = matches!(
            command,
            ConfirmDisplayMode { .. } | RevertDisplayMode { .. }
        );
        let patience = Duration::from_millis(if answering { 200 } else { 0 });
        let Some(mut slot) = shared.enter(patience) else {
            tracing::info!("display command refused while the display driver is busy");
            let code = if privacy.permits(generation) {
                denied.unwrap_or("applyFailed")
            } else {
                "privacyPaused"
            };
            return Ok(refused(&command, request_id, monitor_id, code));
        };
        let denied = if !privacy.permits(generation) {
            Some("privacyPaused")
        } else if responses.is_closed()
            || slot.session.is_none()
            || shared.revoked.load(Ordering::Acquire) != requested_at
        {
            Some("secureDesktop")
        } else if denied.is_none() && restoring {
            Some("applyFailed")
        } else if denied.is_none()
            && matches!(command, ConfirmDisplayMode { .. })
            && slot.set_at < requested_at
        {
            // A pause or a lost connection has already cancelled this change.
            Some("applyFailed")
        } else {
            denied
        };
        let slot = &mut *slot;
        slot.touched |= setting && denied.is_none() && name.is_some();
        let modes = slot.session.as_ref();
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
                        .map(|_| {
                            // A refused request leaves the change before it as it was.
                            slot.set_at = requested_at;
                            target
                        })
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
    use tailnet_desk_capture::{cover::cover_all, CloseRequest, CurtainError, DisplayModeError};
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
            WireMessage::HandOffReceivedFile {
                transfer_id: "r".into(),
                action: tailnet_desk_protocol::FileHandOff::CopyPath,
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
        s.host_display.modes = Arc::new(Modes::mock());
        let current = Arc::new(SessionSnapshot::initial(&s.info));
        let monitor_id = current.monitors[0].id;
        state.lock().unwrap().incoming = Some(s);
        let refresh = Arc::new(AtomicBool::new(false));
        let run = |cmd| {
            Operation {
                current: current.clone(),
                generation: 0,
                received: 0,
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
    fn a_monitor_that_was_plugged_in_again_goes_back_to_its_original_mode() {
        use WireMessage::*;
        let state = AppState::default();
        let mut s = crate::transport::test_session();
        let (responses, _rx) = mpsc::channel(2);
        s.sender = Some(responses.clone());
        s.host_display.modes = Arc::new(Modes::mock());
        let mut current = SessionSnapshot::initial(&s.info);
        state.lock().unwrap().incoming = Some(s);
        let run = |current: &SessionSnapshot, command| {
            Operation {
                current: Arc::new(current.clone()),
                generation: 0,
                received: 0,
                live_default: true,
                refresh: Arc::default(),
                responses: responses.clone(),
            }
            .execute_on(&state, "viewer", command, DesktopKind::Default)
            .unwrap()
        };
        let monitor_id = current.monitors[0].id;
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
        for command in [set, confirm] {
            assert!(matches!(
                run(&current, command),
                DisplayModeResult { ok: true, .. }
            ));
        }
        // It is the same monitor, but Windows gave it another ID.
        current.monitors[0].id = monitor_id + 7;
        let back = RevertDisplayMode {
            request_id: "back".into(),
            monitor_id: monitor_id + 7,
            restore_original: true,
        };
        assert!(matches!(
            run(&current, back),
            DisplayModeResult { ok: true, reverted: true, current: Some(mode), .. } if mode.width != 1280
        ));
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
                    received: 0,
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

    #[test]
    fn privacy_gate_is_backed_by_the_shared_media_gate() {
        // Default is fail-closed: unauthenticated on an unknown desktop.
        let closed = PrivacyGate::default();
        assert!(!closed.media().is_authenticated());
        assert_eq!(closed.media().desktop(), DesktopKind::Unknown);
        assert!(!closed.permits(closed.generation()));
        assert_eq!(closed.media().video_epoch_if_allowed(), None);

        // An authenticated in-app host session opens on Default at generation 0.
        let gate = PrivacyGate::authenticated();
        assert!(gate.media().is_authenticated());
        assert_eq!(gate.media().desktop(), DesktopKind::Default);
        assert_eq!(gate.generation(), 0);
        assert!(gate.permits(0) && !gate.paused());
        let open_epoch = gate.media().video_epoch_if_allowed().unwrap();
        assert!(gate.media().allow_video_for_epoch(open_epoch));

        let mut changes = gate.subscribe();
        gate.set(true);
        assert!(gate.paused() && gate.media().is_privacy_paused());
        assert_eq!(gate.generation(), 1);
        assert_eq!(*changes.borrow_and_update(), 1);
        assert!(!gate.permits(0) && !gate.permits(1));
        assert!(!gate.media().allow_video_for_epoch(open_epoch));
        // Idempotent: no new generation or notification.
        gate.set(true);
        assert_eq!(gate.generation(), 1);
        assert!(!changes.has_changed().unwrap());

        gate.set(false);
        assert_eq!(gate.generation(), 2);
        assert_eq!(*changes.borrow_and_update(), 2);
        // Work issued before the pause stays retired after resume.
        assert!(!gate.permits(0) && !gate.permits(1) && gate.permits(2));
        assert_eq!(
            gate.media().video_epoch_if_allowed(),
            Some(open_epoch + 2),
            "generation maps 1:1 onto the MediaGate epoch"
        );
        assert!(!gate.permits(u64::MAX) && !gate.permits(u64::from(u32::MAX) + 1));

        // Teardown closes the gate for every generation and notifies.
        gate.close();
        assert!(gate.media().is_closed());
        assert!(!gate.permits(2) && !gate.permits(gate.generation()));
        assert!(changes.has_changed().unwrap());
        gate.set(false);
        assert!(!gate.permits(gate.generation()));
    }

    #[test]
    fn session_display_controls_open_authenticated_and_close_on_drop() {
        let controls = DisplayControls::default();
        let gate = controls.privacy.clone();
        assert!(controls.permits(0));
        drop(controls);
        assert!(gate.media().is_closed());
        assert!(!gate.permits(0) && !gate.permits(gate.generation()));
    }

    #[test]
    fn set_host_curtain_does_not_hold_app_state_across_curtain_lock() {
        let state = AppState::default();
        let mut s = crate::transport::test_session();
        let (responses, _rx) = mpsc::channel(2);
        s.sender = Some(responses.clone());
        s.set_curtain_permission(true);
        let curtain = s.host_display.curtain.clone();
        let current = Arc::new(SessionSnapshot::initial(&s.info));
        state.lock().unwrap().incoming = Some(s);

        // Hold the dedicated curtain lock while a worker executes SetHostCurtain.
        let held = curtain.inner.lock().unwrap();
        let worker_state = state.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            Operation {
                current,
                generation: 0,
                received: 0,
                live_default: true,
                refresh: Arc::default(),
                responses,
            }
            .execute_on(
                &worker_state,
                "viewer",
                WireMessage::SetHostCurtain {
                    request_id: "curtain-lock-test".into(),
                    enabled: false,
                },
                DesktopKind::Default,
            )
        });
        started_rx.recv().unwrap();
        // Give the worker thread a moment to drop AppState and block on curtain.curtain.
        std::thread::sleep(std::time::Duration::from_millis(40));
        // AppState must remain lockable while SetHostCurtain is blocked in the curtain mutex.
        let inner = state
            .lock()
            .expect("AppState must not be held across curtain lock");
        assert!(inner.incoming.is_some());
        drop(inner);
        drop(held);
        let reply = handle.join().unwrap().unwrap();
        assert!(matches!(
            reply,
            WireMessage::HostCurtainState {
                active: false,
                allowed: true,
                reason: None,
                ..
            }
        ));
    }

    /// A request asks only once whether a cover is allowed, so nothing may be missing here.
    #[test]
    fn whatever_forbids_a_cover_also_cancels_a_request_on_its_way() {
        type Event = fn(&AppState);
        fn on_session(state: &AppState, event: impl FnOnce(&mut Session)) {
            event(state.lock().unwrap().incoming.as_mut().unwrap());
        }
        let events: [(&str, Event); 8] = [
            ("disabledByHost", |state| {
                on_session(state, |s| s.set_curtain_permission(false));
            }),
            ("privacyPaused", |state| {
                on_session(state, |s| s.change_privacy(true))
            }),
            ("viewOnly", |state| {
                let mut inner = state.lock().unwrap();
                let changed = inner.update_host_view_only("viewer", true, || false);
                assert!(changed.unwrap().is_some());
            }),
            ("secureDesktop", |state| {
                let mut next = SessionSnapshot::initial(&crate::transport::test_session().info);
                next.desktop = DesktopKind::Winlogon;
                super::super::desktop::begin_hold(state, "viewer", &next).unwrap();
            }),
            // Hosting is stopped, the connection is lost or closed, and the session is gone.
            ("applyFailed", |state| state.lock().unwrap().stop_host()),
            ("applyFailed", |state| {
                on_session(state, |s| s.host_display.detach())
            }),
            ("applyFailed", |state| {
                on_session(state, |s| s.host_display.close())
            }),
            ("applyFailed", |state| {
                let gone = state.lock().unwrap().incoming.take();
                drop(gone);
            }),
        ];
        for (number, (reason, event)) in events.into_iter().enumerate() {
            let state = AppState::default();
            let mut s = crate::transport::test_session();
            s.host_display.modes = Arc::new(Modes::mock());
            // This cover never opens a window: it is refused as soon as it is tried.
            let tried = Arc::new(AtomicBool::new(false));
            let seen = tried.clone();
            let curtain = Arc::new(CurtainController::new(
                HostPrivacyCurtain::with_desktop_check(move || {
                    seen.store(true, Ordering::Release);
                    false
                }),
            ));
            s.host_display.curtain = curtain.clone();
            s.set_curtain_permission(true);
            state.lock().unwrap().incoming = Some(s);
            let ask = |received| {
                let screens = || Some(vec![a_monitor()]);
                curtain.set_curtain("c".into(), true, received, screens, None)
            };

            let received = curtain.asked();
            // Its windows are being made.
            let windows = CloseRequest::default();
            curtain.watch().begin(windows.clone());
            event(&state);
            assert!(windows.is_marked(), "event {number} lets them open");
            // It is over before the request gets its turn.
            curtain.allowed.store(true, Ordering::Release);
            let refused = curtain_state(Some("c".into()), false, true, Some(reason.into()));
            assert_eq!(ask(received), refused, "event {number}");
            assert!(!tried.load(Ordering::Acquire), "event {number}");
            // The next request is a new one.
            ask(curtain.asked());
            assert!(tried.load(Ordering::Acquire), "event {number}");
        }
    }

    #[test]
    fn a_cover_revoked_while_it_is_being_changed_is_off_at_once() {
        for reason in [
            Some("disabledByHost"),
            Some("privacyPaused"),
            Some("secureDesktop"),
            None,
        ] {
            let mut controls = DisplayControls::default();
            controls.set_allowed(true);
            let mut notices = controls.connect();
            let curtain = controls.curtain.clone();
            let changing = curtain.inner.lock().unwrap();
            pretend_on(&curtain);
            notices.borrow_and_update();
            let allowed = reason != Some("disabledByHost");
            match reason {
                Some(reason) if allowed => controls.disable(reason),
                Some(_) => controls.set_allowed(false),
                None => controls.detach(),
            }
            // Nobody waits for the windows. They do not count any more.
            assert!(!controls.active());
            let off = |id| curtain_state(id, false, allowed, reason.map(str::to_owned));
            assert!(notices.has_changed().unwrap(), "{reason:?} was not told");
            assert_eq!(*notices.borrow_and_update(), Some(off(None)));
            // Nor does an answer from before.
            let mut queued = curtain_state(Some("c".into()), true, true, None);
            controls.reconcile(&mut queued);
            assert_eq!(queued, off(Some("c".into())));
            drop(changing);
            eventually("the windows stayed", || !curtain.windows_up());
            assert!(!notices.has_changed().unwrap(), "told twice");
        }
    }

    /// The windows are up, but nobody has compared the screens yet.
    #[test]
    fn a_cover_revoked_while_it_is_going_up_does_not_come_on() {
        for reason in [
            Some("disabledByHost"),
            Some("privacyPaused"),
            Some("secureDesktop"),
            None,
        ] {
            let mut controls = DisplayControls::default();
            controls.set_allowed(true);
            let curtain = controls.curtain.clone();
            let asked = curtain.asked();
            let making = curtain.inner.lock().unwrap();
            fake_windows(&curtain);
            let allowed = reason != Some("disabledByHost");
            match reason {
                Some(reason) if allowed => controls.disable(reason),
                Some(_) => controls.set_allowed(false),
                None => controls.detach(),
            }
            // This is what the request does next. The windows may not have closed yet.
            curtain.active.store(true, Ordering::Release);
            assert!(
                !curtain.start_watch(asked, Instant::now()),
                "{reason:?} did not cancel it"
            );
            drop(making);
            assert!(!controls.active());
            let mut answer = curtain_state(Some("c".into()), true, true, None);
            controls.reconcile(&mut answer);
            let WireMessage::HostCurtainState {
                active: false,
                allowed: told,
                ..
            } = answer
            else {
                panic!("{reason:?}: {answer:?}")
            };
            assert_eq!(told, allowed);
        }
    }

    #[test]
    fn a_request_that_ends_the_cover_is_told_apart_from_its_answer() {
        for (enabled, reason) in [(true, Some("applyFailed")), (false, None)] {
            let mut controls = DisplayControls::default();
            controls.set_allowed(true);
            let mut notices = controls.connect();
            pretend_on(&controls.curtain);
            notices.borrow_and_update();
            let answer = controls.curtain.set_curtain(
                "c".into(),
                enabled,
                controls.curtain.asked(),
                || None,
                None,
            );
            let off = |id| curtain_state(id, false, true, reason.map(str::to_owned));
            assert_eq!(answer, off(Some("c".into())));
            assert!(
                notices.has_changed().unwrap(),
                "this PC waits for the answer"
            );
            assert_eq!(*notices.borrow_and_update(), Some(off(None)));
        }
    }

    /// Windows that are not real. They close when they are told to.
    fn fake_windows(curtain: &CurtainController) {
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
    fn pretend_on(curtain: &CurtainController) {
        fake_windows(curtain);
        let later = Instant::now() + Duration::from_secs(60);
        curtain.watch().restart(Some(later));
    }

    const LIMIT: Duration = Duration::from_secs(1);
    type Made = Arc<Mutex<Vec<Vec<MonitorInfo>>>>;

    /// A cover of one screen without windows. `read` gets the number of the look. Also
    /// returns what was covered later.
    fn watched_cover(
        read: impl Fn(usize) -> Option<Vec<MonitorInfo>> + Send + Sync + 'static,
    ) -> (DisplayControls, Made) {
        let made = Made::default();
        let record = made.clone();
        let controls = watched_cover_with(read, move |monitors| {
            record.lock().unwrap().push(monitors.to_vec());
            Ok(())
        });
        (controls, made)
    }

    fn watched_cover_with(
        read: impl Fn(usize) -> Option<Vec<MonitorInfo>> + Send + Sync + 'static,
        cover: impl Fn(&[MonitorInfo]) -> Result<(), CurtainError> + Send + Sync + 'static,
    ) -> DisplayControls {
        let looks = AtomicU64::new(0);
        let screens = Screens {
            read: Arc::new(move || read(looks.fetch_add(1, Ordering::AcqRel) as usize)),
            cover: Arc::new(move |_, monitors| cover(monitors)),
            every: Duration::from_millis(100),
            retry: Duration::from_millis(30),
            limit: LIMIT,
        };
        let curtain = CurtainController {
            screens,
            ..Default::default()
        };
        let mut controls = DisplayControls::default();
        controls.curtain = Arc::new(curtain);
        controls.set_allowed(true);
        let curtain = &controls.curtain;
        fake_windows(curtain);
        curtain.inner.lock().unwrap().set_covered(vec![a_monitor()]);
        assert!(curtain.start_watch(0, Instant::now()));
        controls
    }

    fn told_off(controls: &DisplayControls) -> bool {
        let off = curtain_state(None, false, true, Some("applyFailed".into()));
        *controls.curtain.notices.borrow() == Some(off)
    }

    fn stays_on(controls: &DisplayControls, time: Duration) {
        let end = Instant::now() + time;
        while Instant::now() < end {
            assert!(controls.active() && !told_off(controls));
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn goes_off(controls: &DisplayControls) {
        let begun = Instant::now();
        eventually("both sides still show a cover", || {
            !controls.active() && told_off(controls)
        });
        assert!(begun.elapsed() < LIMIT * 3, "{:?}", begun.elapsed());
    }

    #[test]
    fn a_cover_that_fits_stays_on_through_single_failed_looks() {
        // Another number and name do not matter to a window.
        let renamed = MonitorInfo {
            id: 7,
            name: "other".into(),
            ..a_monitor()
        };
        let (mut controls, made) =
            watched_cover(move |look| (look % 3 != 1).then(|| vec![renamed.clone()]));
        // Something else needs the cover for a moment.
        let curtain = controls.curtain.clone();
        let busy = curtain.inner.lock().unwrap();
        std::thread::sleep(LIMIT / 4);
        drop(busy);
        stays_on(&controls, LIMIT * 3);
        assert!(made.lock().unwrap().is_empty(), "covered without a reason");
        controls.disable("privacyPaused");
        assert!(!controls.active());
        drop(curtain);
        eventually("the watch outlived its cover", || {
            Arc::weak_count(&controls.curtain) == 0
        });
    }

    #[test]
    fn a_cover_ends_when_the_screens_cannot_be_compared() {
        let (failing, _) = watched_cover(|look| (look == 0).then(|| vec![a_monitor()]));
        goes_off(&failing);
        eventually("the windows stayed", || !failing.curtain.windows_up());

        // The driver does not answer at all.
        let (answer, hang) = std::sync::mpsc::channel::<()>();
        let hang = Mutex::new(hang);
        let (hanging, _) = watched_cover(move |_| {
            let _ = hang.lock().unwrap().recv();
            Some(vec![a_monitor()])
        });
        goes_off(&hanging);
        eventually("the windows stayed", || !hanging.curtain.windows_up());
        // An answer that comes too late does not bring it back.
        drop(answer);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!hanging.active() && told_off(&hanging));

        // Changing the windows hangs, so not even turning them off is possible.
        let (busy, _) = watched_cover(|_| Some(vec![a_monitor()]));
        let changing = busy.curtain.inner.lock().unwrap();
        goes_off(&busy);
        drop(changing);
        eventually("the windows stayed", || !busy.curtain.windows_up());
    }

    #[test]
    fn a_late_change_of_the_screens_is_covered_once_or_ends_the_cover() {
        let mut grown = a_monitor();
        grown.width += 640;
        let mut second = a_monitor();
        second.id += 1;
        second.origin_x += 1920;
        for changed in [vec![grown], vec![a_monitor(), second]] {
            let now = changed.clone();
            let live = move |look| {
                Some(if look < 4 {
                    vec![a_monitor()]
                } else {
                    now.clone()
                })
            };
            // The same layout is seen many times and covered once.
            let (controls, made) = watched_cover(live.clone());
            stays_on(&controls, LIMIT * 2);
            assert_eq!(*made.lock().unwrap(), std::slice::from_ref(&changed));

            // These windows cannot be made.
            let controls = watched_cover_with(live, |_| Err(CurtainError::ApplyFailed));
            goes_off(&controls);
            eventually("the windows stayed", || !controls.curtain.windows_up());
        }
    }

    #[test]
    fn of_two_quick_changes_of_the_screens_the_latest_stays_covered() {
        let wider = |by: u32| {
            let mut monitor = a_monitor();
            monitor.width += by;
            vec![monitor]
        };
        // The second one comes while the windows are changed for the first.
        let live = Arc::new(Mutex::new(wider(0)));
        let made = Made::default();
        let controls = {
            let (read, change, made) = (live.clone(), live.clone(), made.clone());
            watched_cover_with(
                move |_| Some(read.lock().unwrap().clone()),
                move |monitors| {
                    made.lock().unwrap().push(monitors.to_vec());
                    *change.lock().unwrap() = wider(1280);
                    Ok(())
                },
            )
        };
        *live.lock().unwrap() = wider(640);
        eventually("the latest screens are not covered", || {
            made.lock().unwrap().len() == 2
        });
        stays_on(&controls, LIMIT * 2);
        assert_eq!(*made.lock().unwrap(), [wider(640), wider(1280)]);

        // A look from before a change must not bring the old layout back after it.
        let (looking, begun) = std::sync::mpsc::channel();
        let (answer, wait) = std::sync::mpsc::channel::<()>();
        let (looking, wait) = (Mutex::new(looking), Mutex::new(wait));
        let (controls, made) = watched_cover(move |look| {
            if look == 1 {
                looking.lock().unwrap().send(()).unwrap();
                let _ = wait.lock().unwrap().recv();
            }
            Some(wider(if look <= 1 { 0 } else { 640 }))
        });
        begun.recv_timeout(Duration::from_secs(5)).unwrap();
        controls
            .curtain
            .inner
            .lock()
            .unwrap()
            .set_covered(wider(640));
        answer.send(()).unwrap();
        stays_on(&controls, LIMIT * 2);
        assert!(made.lock().unwrap().is_empty(), "covered the old layout");
    }

    #[test]
    fn a_cover_counts_only_when_the_screens_are_still_the_same_afterwards() {
        let a = a_monitor();
        let mut b = a.clone();
        b.origin_x += 1920;
        for (after, covered) in [
            (Some(vec![a.clone()]), true),
            (Some(vec![a.clone(), b]), false),
            (None, false),
        ] {
            let answers = std::cell::RefCell::new(vec![after, Some(vec![a.clone()])]);
            let result = cover_all(|| answers.borrow_mut().pop().unwrap(), |_| Ok(()));
            assert_eq!(result.is_ok(), covered);
        }
    }

    #[test]
    fn a_deliberate_change_forgets_why_an_earlier_cover_ended() {
        let mut controls = DisplayControls::default();
        controls.set_allowed(true);
        controls.curtain.notify_state(false, Some("localEscape"));
        let reply = controls
            .curtain
            .set_curtain("off".into(), false, 0, || None, None);
        assert_eq!(reply, curtain_state(Some("off".into()), false, true, None));
        // The answer to the request that had turned it on is published only now.
        let mut late = curtain_state(Some("on".into()), true, true, None);
        controls.reconcile(&mut late);
        assert_eq!(late, curtain_state(Some("on".into()), false, true, None));
    }

    #[test]
    fn a_cover_that_is_on_again_forgets_why_the_earlier_one_ended() {
        let controls = watched_cover_with(|_| Some(vec![a_monitor()]), |_| Ok(()));
        let curtain = &controls.curtain;
        // The key at this PC ends the cover, and the viewer turns it on again. Real windows
        // would be on this desktop, so this does what `turn_on` does with them.
        curtain.end(Some("localEscape"), false);
        let ended = curtain_state(None, false, true, Some("localEscape".into()));
        assert_eq!(*curtain.notices.borrow(), Some(ended));
        eventually("the windows are still up", || !curtain.windows_up());
        let news = curtain.notices.subscribe();
        fake_windows(curtain);
        assert!(curtain.start_watch(curtain.asked(), Instant::now()));
        let reason = curtain.turned_on(Ok(()), &news);
        let on = curtain_state(Some("on".into()), curtain.active(), true, reason);
        assert_eq!(on, curtain_state(Some("on".into()), true, true, None));
        // The windows are gone, and nobody has said why yet. The answer that is sent just
        // now must not give the reason of the earlier cover.
        curtain.active.store(false, Ordering::Release);
        let mut late = on;
        controls.reconcile(&mut late);
        assert_eq!(late, curtain_state(Some("on".into()), false, true, None));

        // The next one is on, but the desktop is switched before the answer is made.
        let news = curtain.notices.subscribe();
        fake_windows(curtain);
        assert!(curtain.start_watch(curtain.asked(), Instant::now()));
        curtain.end(Some("secureDesktop"), false);
        let reason = curtain.turned_on(Ok(()), &news);
        assert_eq!(reason.as_deref(), Some("secureDesktop"));
    }

    fn run_request(state: &AppState, command: WireMessage) -> WireMessage {
        let received = {
            let mut inner = state.lock().unwrap();
            inner
                .incoming
                .as_mut()
                .unwrap()
                .host_display
                .curtain
                .asked()
        };
        run_received(state, command, received)
    }

    fn run_received(state: &AppState, command: WireMessage, received: u64) -> WireMessage {
        let (current, responses) = {
            let mut inner = state.lock().unwrap();
            let s = inner.incoming.as_mut().unwrap();
            let current = Arc::new(SessionSnapshot::initial(&s.info));
            (current, s.sender.clone().unwrap())
        };
        let operation = Operation {
            current,
            generation: 0,
            received,
            live_default: true,
            refresh: Arc::default(),
            responses,
        };
        let reply = operation.execute_on(state, "viewer", command, DesktopKind::Default);
        reply.unwrap()
    }

    fn run_curtain_request(state: &AppState, enabled: bool) -> WireMessage {
        let request_id = "c".into();
        let command = WireMessage::SetHostCurtain {
            request_id,
            enabled,
        };
        run_request(state, command)
    }

    #[test]
    fn a_cancelled_mode_change_is_undone_whatever_the_viewer_asks_next() {
        let state = AppState::default();
        let mut s = crate::transport::test_session();
        let (responses, _rx) = mpsc::channel(2);
        s.sender = Some(responses);
        let modes = Arc::new(Modes::mock());
        s.host_display.modes = modes.clone();
        let monitor_id = s.info.monitors[0].id;
        state.lock().unwrap().incoming = Some(s);
        let set = |request: &str, width| WireMessage::SetDisplayMode {
            request_id: request.into(),
            monitor_id,
            width,
            height: 720,
            refresh_hz: 60,
        };
        let confirm = WireMessage::ConfirmDisplayMode {
            request_id: "first".into(),
            monitor_id,
        };
        let code = |reply| match reply {
            WireMessage::DisplayModeResult { ok, code, .. } => (ok, code),
            _ => panic!("expected a mode result"),
        };
        for (next, refusal) in [
            (set("second", 1440), "pendingConfirm"),
            (confirm, "applyFailed"),
        ] {
            assert_eq!(code(run_request(&state, set("first", 1280))), (true, None));
            // Sharing was paused and resumed. The driver is too busy to undo it yet.
            let revoked = modes.revoked.fetch_add(1, Ordering::AcqRel) + 1;
            assert_eq!(
                code(run_request(&state, next)),
                (false, Some(refusal.to_owned()))
            );
            assert!(pending(&modes));
            modes.rollback_before(revoked);
            assert!(!pending(&modes), "{refusal}: the change stayed");
        }
    }

    #[test]
    fn a_cover_is_refused_while_an_ended_session_still_restores_a_display() {
        let state = AppState::default();
        let mut s = crate::transport::test_session();
        let (responses, _rx) = mpsc::channel(2);
        s.sender = Some(responses);
        s.set_curtain_permission(true);
        let modes = Modes::mock();
        let restores = modes.restores;
        s.host_display.modes = Arc::new(modes);
        // This cover never opens a window: it is refused as soon as it is tried.
        let tried = HostPrivacyCurtain::with_desktop_check(|| false);
        s.host_display.curtain = Arc::new(CurtainController::new(tried));
        s.set_curtain_permission(true);
        state.lock().unwrap().incoming = Some(s);

        let owed = restores.owe();
        let begun = std::time::Instant::now();
        let refused = Some("applyFailed".to_owned());
        assert_eq!(
            run_curtain_request(&state, true),
            curtain_state(Some("c".into()), false, true, refused)
        );
        // Turning it off never depends on the restore.
        assert_eq!(
            run_curtain_request(&state, false),
            curtain_state(Some("c".into()), false, true, None)
        );
        assert!(begun.elapsed() < Duration::from_secs(3), "held back input");
        drop(owed);
    }

    #[test]
    fn no_cover_is_made_while_a_cancelled_mode_change_is_being_undone() {
        type Cancel = fn(&mut Session);
        let cancels: [Cancel; 2] = [|s| s.change_privacy(true), |s| s.host_display.detach()];
        for cancel in cancels {
            let mut s = crate::transport::test_session();
            let modes = Arc::new(Modes::mock());
            s.host_display.modes = modes.clone();
            change_mode(&mut modes.slot.lock().unwrap(), "first", 1280, 0);
            let screens = || screens_to_cover(&modes, || Some(vec![a_monitor()]));
            assert!(screens().is_some(), "an ordinary change forbids nothing");
            // The driver is slow to undo it.
            let driver = modes.slot.lock().unwrap();
            cancel(&mut s);
            assert_eq!(screens(), None);
            drop(driver);
            eventually("the restore never ended", || screens().is_some());
            assert!(!pending(&modes));
        }
    }

    #[test]
    fn no_cover_is_made_before_a_failed_restore_has_succeeded() {
        let broken = Arc::new(AtomicBool::new(true));
        let driver = broken.clone();
        let session = DisplayModeSession::mock_with(Duration::from_millis(300), move || {
            let failed = driver.load(Ordering::Acquire);
            (!failed).then_some(()).ok_or(DisplayModeError::ApplyFailed)
        });
        let mut modes = Modes::mock();
        modes.slot.lock().unwrap().session = Some(session);
        let locked = Arc::new(AtomicBool::new(false));
        let desktop = locked.clone();
        modes.ended_restored = Box::new(move || !desktop.load(Ordering::Acquire));
        let modes = Arc::new(modes);
        let screens = || screens_to_cover(&modes, || Some(vec![a_monitor()]));
        let state = AppState::default();
        let mut s = crate::transport::test_session();
        let (responses, _rx) = mpsc::channel(2);
        s.sender = Some(responses);
        s.host_display.modes = modes.clone();
        let command = WireMessage::SetDisplayMode {
            request_id: "first".into(),
            monitor_id: s.info.monitors[0].id,
            width: 1280,
            height: 720,
            refresh_hz: 60,
        };
        state.lock().unwrap().incoming = Some(s);
        run_request(&state, command);
        assert!(pending(&modes));
        assert!(screens().is_some(), "an ordinary change forbids nothing");
        // Sharing is paused. The driver fails then, and again when the time is up.
        modes.rollback_before(1);
        assert_eq!(screens(), None);
        eventually("the timer never ended the change", || !pending(&modes));
        let end = Instant::now() + Duration::from_millis(300);
        while Instant::now() < end {
            assert_eq!(screens(), None, "the old size is still owed");
            std::thread::sleep(Duration::from_millis(10));
        }
        // The next requests try it again, so this does not last for ever.
        broken.store(false, Ordering::Release);
        eventually("no cover was ever possible again", || screens().is_some());

        // The session ended on the lock screen, and the owner comes back later.
        locked.store(true, Ordering::Release);
        assert_eq!(screens(), None);
        assert!(modes.restores.wait(Duration::ZERO), "exit has to wait");
        locked.store(false, Ordering::Release);
        assert!(screens().is_some());
    }

    #[test]
    fn a_restore_that_was_put_off_keeps_a_fixed_layout_waiting() {
        let restores: &'static Cleanups = Box::leak(Box::default());
        let owed = restores.owe();
        let ended = || -> bool { panic!("asked before the restore had ended") };
        assert!(!all_restored(restores, Duration::ZERO, ended));
        drop(owed);
        assert!(all_restored(restores, Duration::ZERO, || true));
        // The lock screen came in between. Nobody waits for the owner to unlock this PC.
        let begun = Instant::now();
        assert!(!all_restored(restores, Duration::from_secs(60), || false));
        assert!(begun.elapsed() < Duration::from_secs(30));
    }

    #[tokio::test]
    async fn this_pc_shows_the_end_of_a_cover_although_the_network_is_stuck() {
        let (notices, rx) = watch::channel(None);
        let (responses, mut network) = mpsc::channel(1);
        responses
            .try_send(WireMessage::Pong { timestamp_ms: 1 })
            .unwrap();
        let shown = std::cell::RefCell::new(vec![]);
        let publish = |message| {
            shown.borrow_mut().push(message);
            Ok(())
        };
        let state = |active, reason: Option<&str>| {
            curtain_state(None, active, true, reason.map(str::to_owned))
        };
        let (on, off) = (state(true, None), state(false, Some("applyFailed")));
        let work = super::notices(rx, responses, publish);
        let events = async {
            for (count, message) in [(1, &on), (2, &off)] {
                notices.send_replace(Some(message.clone()));
                while shown.borrow().len() < count {
                    tokio::task::yield_now().await;
                }
            }
            assert_eq!(*shown.borrow(), [on.clone(), off.clone()]);
            // The network goes on. The viewer learns how it ended.
            assert!(matches!(
                network.recv().await,
                Some(WireMessage::Pong { .. })
            ));
            assert_eq!(network.recv().await, Some(off.clone()));
        };
        let both = async {
            tokio::select! {
                ended = work => panic!("ended early: {ended:?}"),
                () = events => {}
            }
        };
        let limit = Duration::from_secs(5);
        tokio::time::timeout(limit, both)
            .await
            .expect("nobody was told");
    }

    fn a_monitor() -> MonitorInfo {
        crate::transport::test_session().info.monitors.remove(0)
    }

    #[test]
    fn a_cover_cancelled_while_its_request_waits_is_not_turned_on() {
        let state = AppState::default();
        let mut s = crate::transport::test_session();
        let (responses, _rx) = mpsc::channel(2);
        s.sender = Some(responses);
        s.host_display.modes = Arc::new(Modes::mock());
        // This cover never opens a window: it is refused as soon as it is tried.
        let tried = Arc::new(AtomicBool::new(false));
        let seen = tried.clone();
        let curtain = Arc::new(CurtainController::new(
            HostPrivacyCurtain::with_desktop_check(move || {
                seen.store(true, Ordering::Release);
                false
            }),
        ));
        s.host_display.curtain = curtain.clone();
        s.set_curtain_permission(true);
        state.lock().unwrap().incoming = Some(s);

        let changing = curtain.inner.lock().unwrap();
        let worker = state.clone();
        let held = Arc::strong_count(&curtain);
        let request = std::thread::spawn(move || run_curtain_request(&worker, true));
        // The request takes the cover once it was received and has passed its checks. After
        // that it can only wait, because the cover is locked here.
        eventually("the request does not start", || {
            Arc::strong_count(&curtain) > held
        });
        {
            let mut inner = state.lock().unwrap();
            let s = inner.incoming.as_mut().unwrap();
            s.host_display.disable("secureDesktop");
        }
        drop(changing);
        let refused = Some("secureDesktop".to_owned());
        assert_eq!(
            request.join().unwrap(),
            curtain_state(Some("c".into()), false, true, refused)
        );
        assert!(!tried.load(Ordering::Acquire), "the cancellation was lost");
        // The next request is a new one.
        run_curtain_request(&state, true);
        assert_eq!(curtain.revoke_gen.load(Ordering::Acquire), 1);
    }

    /// The shortcut on this PC, while the request still waits for a thread to carry it out.
    #[test]
    fn a_request_to_cover_received_before_the_shortcut_does_not_cover_again() {
        let state = AppState::default();
        let mut s = crate::transport::test_session();
        let (responses, _rx) = mpsc::channel(2);
        s.sender = Some(responses);
        s.host_display.modes = Arc::new(Modes::mock());
        // This cover never opens a window: it is refused as soon as it is tried.
        let tried = Arc::new(AtomicBool::new(false));
        let seen = tried.clone();
        let curtain = Arc::new(CurtainController::new(
            HostPrivacyCurtain::with_desktop_check(move || {
                seen.store(true, Ordering::Release);
                false
            }),
        ));
        s.host_display.curtain = curtain.clone();
        s.set_curtain_permission(true);
        state.lock().unwrap().incoming = Some(s);

        let received = curtain.asked();
        curtain.end(Some("localEscape"), false);
        let request = WireMessage::SetHostCurtain {
            request_id: "c".into(),
            enabled: true,
        };
        let refused = Some("localEscape".to_owned());
        assert_eq!(
            run_received(&state, request, received),
            curtain_state(Some("c".into()), false, true, refused)
        );
        assert!(!tried.load(Ordering::Acquire), "the shortcut was undone");
    }

    #[test]
    fn a_cover_uses_the_screens_as_they_are_after_the_restore() {
        let modes = Arc::new(Modes::mock());
        let now = crate::transport::test_session().info.monitors;
        let owed = modes.restores.owe();
        assert_eq!(
            screens_to_cover(&modes, || panic!("the sizes can still change")),
            None
        );
        drop(owed);
        let seen = screens_to_cover(&modes, || Some(now.clone()));
        assert_eq!(seen, Some(now));
        assert_eq!(screens_to_cover(&modes, || None), None);
        assert_eq!(screens_to_cover(&modes, || Some(vec![])), None);
    }

    fn eventually(what: &str, done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn change_mode(slot: &mut ModeSlot, request: &str, width: u32, requested_at: u64) {
        let target = DisplayModeOption {
            width,
            height: 720,
            refresh_hz: 60,
        };
        slot.touched = true;
        slot.set_at = requested_at;
        let modes = slot.session.as_ref().unwrap();
        modes.set(request, 0, "a", target, |_| {}).unwrap();
    }

    fn pending(modes: &Modes) -> bool {
        let slot = modes.slot.lock().unwrap();
        let session = slot.session.as_ref();
        session.is_some_and(|s| s.pending_generation().is_some())
    }

    #[test]
    fn stopping_the_host_leaves_the_display_modes_to_the_end_of_the_session() {
        let state = AppState::default();
        let mut s = crate::transport::test_session();
        s.host_display.modes = Arc::new(Modes::mock());
        let modes = s.host_display.modes.clone();
        state.lock().unwrap().incoming = Some(s);
        change_mode(&mut modes.slot.lock().unwrap(), "stop", 1280, 0);
        state.lock().unwrap().stop_host();
        assert_eq!(modes.revoked.load(Ordering::Acquire), 0);
        assert!(modes.restores.wait(Duration::ZERO) && pending(&modes));
        let session = state.lock().unwrap().incoming.take();
        drop(session);
        eventually("the mode was not restored", || modes.ended());
    }

    #[test]
    fn a_busy_display_driver_never_delays_a_pause_or_the_end_of_a_session() {
        let state = AppState::default();
        let mut s = crate::transport::test_session();
        s.host_display.modes = Arc::new(Modes::mock());
        let modes = s.host_display.modes.clone();
        state.lock().unwrap().incoming = Some(s);
        type Action = fn(&AppState);
        let actions: [(&str, Action); 3] = [
            ("pause", |state| {
                let mut inner = state.lock().unwrap();
                inner.incoming.as_mut().unwrap().change_privacy(true);
            }),
            ("detach", |state| {
                let mut inner = state.lock().unwrap();
                inner.incoming.as_mut().unwrap().host_display.detach();
            }),
            ("disconnect", |state| {
                state.disconnect_host().unwrap().unwrap();
            }),
        ];
        for (name, action) in actions {
            // The driver is inside a change that the viewer asked for before.
            let mut slot = modes.slot.lock().unwrap();
            let requested_at = modes.revoked.load(Ordering::Acquire);
            let (done, finished) = std::sync::mpsc::channel();
            let worker = state.clone();
            std::thread::spawn(move || {
                action(&worker);
                let _ = done.send(());
            });
            let prompt = finished.recv_timeout(Duration::from_secs(3));
            change_mode(&mut slot, name, 1280, requested_at);
            drop(slot);
            assert!(prompt.is_ok(), "{name} waited for the display driver");
            // The change that finished late is still undone.
            eventually(name, || !pending(&modes));
            if name == "disconnect" {
                eventually(name, || modes.ended());
            }
        }
        assert!(modes.restores.wait(Duration::from_secs(5)));
    }

    #[test]
    fn a_display_command_does_not_wait_for_a_driver_that_hangs() {
        let state = AppState::default();
        let mut s = crate::transport::test_session();
        let (responses, _open) = mpsc::channel(1);
        s.sender = Some(responses);
        let modes = Arc::new(Modes::mock());
        s.host_display.modes = modes.clone();
        state.lock().unwrap().incoming = Some(s);
        let run = |command| match run_request(&state, command) {
            WireMessage::DisplayModes { ok, code, .. }
            | WireMessage::DisplayModeResult { ok, code, .. } => (ok, code),
            other => panic!("unexpected {other:?}"),
        };
        let (request_id, monitor_id) = ("m".to_owned(), 0);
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
        // The restore of the connection before this one is still in the driver.
        let (held, release) = std::sync::mpsc::channel::<()>();
        let (ready, entered) = std::sync::mpsc::channel();
        let driver = {
            let modes = modes.clone();
            std::thread::spawn(move || {
                let _slot = modes.slot.lock().unwrap();
                ready.send(()).unwrap();
                // Ends by itself, so that a failure does not hang the test.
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

        // An answer that meets a thread on its way out is not lost.
        let slot = modes.slot.lock().unwrap();
        std::thread::scope(|scope| {
            let answer = scope.spawn(|| modes.enter(Duration::from_secs(5)).is_some());
            std::thread::sleep(Duration::from_millis(20));
            drop(slot);
            assert!(answer.join().unwrap());
        });
    }

    #[test]
    fn a_display_command_does_not_wait_for_the_timer_that_restores_a_mode() {
        let state = AppState::default();
        let mut s = crate::transport::test_session();
        let (responses, _open) = mpsc::channel(4);
        s.sender = Some(responses);
        let monitor_id = s.info.monitors[0].id;
        // The time to confirm is short, and the driver does not come back from the restore.
        let (held, release) = std::sync::mpsc::channel::<()>();
        let (ready, entered) = std::sync::mpsc::channel();
        let driver = Mutex::new((ready, release));
        let session = DisplayModeSession::mock_with(Duration::from_millis(50), move || {
            let driver = driver.lock().unwrap();
            let _ = driver.0.send(());
            // Ends by itself, so that a failure does not hang the test.
            let _ = driver.1.recv_timeout(Duration::from_secs(6));
            Ok(())
        });
        let modes = Modes::mock();
        modes.slot.lock().unwrap().session = Some(session);
        let modes = Arc::new(modes);
        s.host_display.modes = modes.clone();
        state.lock().unwrap().incoming = Some(s);
        let run = |command| match run_request(&state, command) {
            WireMessage::DisplayModes { ok, code, .. }
            | WireMessage::DisplayModeResult { ok, code, .. } => (ok, code),
            other => panic!("unexpected {other:?}"),
        };
        let request_id = "m".to_owned();
        let set = WireMessage::SetDisplayMode {
            request_id: request_id.clone(),
            monitor_id,
            width: 1280,
            height: 720,
            refresh_hz: 60,
        };
        let list = WireMessage::ListDisplayModes {
            request_id: request_id.clone(),
            monitor_id,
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
        assert_eq!(run(set.clone()), (true, None));
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        let begun = Instant::now();
        let failed = (false, Some("applyFailed".to_owned()));
        for command in [&list, &set, &confirm, &revert] {
            assert_eq!(run(command.clone()), failed);
        }
        // Its size is about to change, so no cover is made for it either.
        assert_eq!(screens_to_cover(&modes, || Some(vec![a_monitor()])), None);
        assert!(begun.elapsed() < Duration::from_secs(3), "held back input");
        drop(held);
        eventually("the list never came back", || run(list.clone()).0);
    }

    #[test]
    fn confirmed_session_end_caps_both_stages_without_renewing_the_wait() {
        let modes = ExitWait::new();
        let outputs = ExitWait::new();
        let now = Instant::now();
        let deadline = Some(now + SESSION_END_WAIT);
        assert_eq!(modes.left_at(RESTORE_WAIT, now, None), RESTORE_WAIT);
        assert_eq!(
            modes.left_at(RESTORE_WAIT, now, deadline),
            Duration::from_secs(3)
        );
        let later = now + Duration::from_millis(1750);
        assert_eq!(
            outputs.left_at(RESTORE_WAIT, later, deadline),
            Duration::from_millis(1250)
        );
        for stage in [modes, outputs] {
            assert_eq!(
                stage.left_at(RESTORE_WAIT, now + SESSION_END_WAIT, deadline),
                Duration::ZERO
            );
        }
    }

    #[test]
    fn every_step_of_an_exit_shares_one_wait_for_the_driver() {
        let restores: &'static Cleanups = Box::leak(Box::default());
        let exit = ExitWait::new();
        let hung = restores.owe();
        let begun = Instant::now();
        for _ in 0..3 {
            assert!(!exit.wait(restores, Duration::from_millis(400)));
        }
        let waited = begun.elapsed();
        assert!(waited >= Duration::from_millis(400), "{waited:?}");
        assert!(waited < Duration::from_millis(800), "{waited:?}");
        drop(hung);
        assert!(exit.wait(restores, Duration::from_millis(400)));
    }

    #[test]
    fn whoever_ends_a_session_can_wait_for_its_modes_at_once() {
        let mut s = crate::transport::test_session();
        let modes = Arc::new(Modes::mock());
        s.host_display.modes = modes.clone();
        change_mode(&mut modes.slot.lock().unwrap(), "first", 1280, 0);
        let driver = modes.slot.lock().unwrap();
        drop(s);
        assert!(!modes.restores.wait(Duration::ZERO), "nothing seems owed");
        drop(driver);
        assert!(modes.restores.wait(Duration::from_secs(5)));
        assert!(modes.ended());
    }

    #[test]
    fn the_button_and_the_shortcut_resume_but_not_right_after_the_pause() {
        let state = AppState::default();
        let s = crate::transport::test_session();
        let id = s.info.session_id.clone();
        state.lock().unwrap().incoming = Some(s);
        let now = || {
            let inner = state.lock().unwrap();
            let s = inner.incoming.as_ref().unwrap();
            (s.info.privacy_paused, s.host_display.paused_at)
        };
        let by_button = |key: (&str, u32)| resume(&state, key).unwrap().is_some();
        let by_shortcut = |key: (&str, u32)| toggle(&state, key).unwrap().is_some();
        for press in [&by_button as &dyn Fn((&str, u32)) -> bool, &by_shortcut] {
            for (elapsed, resumes) in [(0, false), (499, false), (500, true), (501, true)] {
                switch_local(&state, Some(true), None).unwrap();
                let at = now().1;
                // One from before the pause, or for another session, changes nothing.
                let before = at.wrapping_sub(1000);
                for key in [(id.as_str(), before), ("other", at.wrapping_add(1000))] {
                    assert!(!press(key) && now() == (true, at));
                    assert!(!too_soon(&state, key).unwrap());
                }
                let key = (id.as_str(), at.wrapping_add(elapsed));
                assert_eq!(too_soon(&state, key).unwrap(), !resumes, "{elapsed} ms");
                let why = |key| ignored(state.lock().unwrap().incoming.as_ref(), key);
                assert_eq!(why((&id, before)), Some(Ignored::BeforePause));
                assert_eq!(why(("other", key.1)), Some(Ignored::NoSession));
                let expected = match elapsed {
                    0 => Some(Ignored::BeforePause),
                    499 => Some(Ignored::TooSoon),
                    _ => None,
                };
                assert_eq!(why(key), expected, "{elapsed} ms");
                assert_eq!(press(key), resumes, "{elapsed} ms");
                assert_eq!(now(), (!resumes, at), "{elapsed} ms");
            }
        }
        // The shortcut pauses at any time.
        assert!(!now().0);
        assert!(by_shortcut((&id, now().1)) && now().0);
    }

    #[test]
    fn a_late_rollback_spares_a_change_requested_after_sharing_resumed() {
        let modes = Arc::new(Modes::mock());
        let revoked = modes.revoked.fetch_add(1, Ordering::AcqRel) + 1;
        change_mode(&mut modes.slot.lock().unwrap(), "new", 1280, revoked);
        modes.rollback_before(revoked);
        assert!(pending(&modes));
        modes.rollback_before(revoked + 1);
        assert!(!pending(&modes));
        modes.close();
        eventually("the original mode is restored", || modes.ended());
    }

    #[test]
    fn a_new_session_changes_a_display_only_after_the_last_one_restored_it() {
        let state = AppState::default();
        let mut s = crate::transport::test_session();
        let (responses, _rx) = mpsc::channel(2);
        s.sender = Some(responses);
        s.host_display.modes = Arc::new(Modes::mock());
        let restores = s.host_display.modes.restores;
        let monitor_id = s.info.monitors[0].id;
        state.lock().unwrap().incoming = Some(s);
        let list = || WireMessage::ListDisplayModes {
            request_id: "r".into(),
            monitor_id,
        };
        let set = || WireMessage::SetDisplayMode {
            request_id: "r".into(),
            monitor_id,
            width: 1280,
            height: 720,
            refresh_hz: 60,
        };
        let answer = |command| match run_request(&state, command) {
            WireMessage::DisplayModes { ok, code, .. }
            | WireMessage::DisplayModeResult { ok, code, .. } => (ok, code),
            _ => panic!("expected a display answer"),
        };

        let owed = restores.owe();
        let begun = std::time::Instant::now();
        for command in [list(), set()] {
            assert_eq!(answer(command), (false, Some("applyFailed".to_owned())));
        }
        assert!(begun.elapsed() < Duration::from_secs(3), "held back input");
        drop(owed);
        for command in [list(), set()] {
            assert_eq!(answer(command), (true, None));
        }
    }
}
