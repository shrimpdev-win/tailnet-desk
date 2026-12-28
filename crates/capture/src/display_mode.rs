//! Session-scoped, non-persistent changes to a named GDI output.
use crate::{gdi::require_default, vdd_control::DISPLAY_MUTATION_LOCK};
use std::{
    cmp::Reverse,
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex, MutexGuard, TryLockError, Weak,
    },
    thread,
    time::{Duration, Instant},
};
use tailnet_desk_protocol::{
    DisplayModeOption, WireMessage, DISPLAY_MODE_CONFIRM_SECS, MAX_DISPLAY_MODES,
};
use windows::{
    core::{HSTRING, PCWSTR},
    Win32::Graphics::Gdi::*,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DisplayModeError {
    #[error("secureDesktop")]
    SecureDesktop,
    #[error("unknownMonitor")]
    UnknownMonitor,
    #[error("unsupportedMode")]
    UnsupportedMode,
    #[error("pendingConfirm")]
    PendingConfirm,
    #[error("confirmTimeout")]
    ConfirmTimeout,
    #[error("applyFailed")]
    ApplyFailed,
}

type Result<T> = std::result::Result<T, DisplayModeError>;

/// Long enough for a thread that only looks at the state, too short for a driver call.
const MOMENT: Duration = Duration::from_millis(20);
/// An answer to a change is worth more. A restore that takes longer has made it too late.
const ANSWER: Duration = Duration::from_millis(200);

/// Between attempts to undo a change that nobody confirmed.
const UNDO_INTERVAL: Duration = Duration::from_millis(500);
/// How often that is tried again when the driver refuses, before the viewer is told.
const UNDO_RETRIES: usize = 4;

#[derive(Clone, Copy)]
pub struct SavedDisplayMode(DEVMODEW);

impl SavedDisplayMode {
    pub fn option(&self) -> DisplayModeOption {
        DisplayModeOption {
            width: self.0.dmPelsWidth,
            height: self.0.dmPelsHeight,
            refresh_hz: self.0.dmDisplayFrequency,
        }
    }

    fn orientation(&self) -> DEVMODE_DISPLAY_ORIENTATION {
        // SAFETY: Only display (never printer) settings enter this module.
        unsafe { self.0.Anonymous1.Anonymous2.dmDisplayOrientation }
    }

    pub fn restore(&self, device_name: &str) -> Result<()> {
        let saved = *self;
        on_default(device_name, move |device| change(device, &saved))
    }
}

fn check_desktop() -> Result<()> {
    require_default().map_err(|_| DisplayModeError::SecureDesktop)
}

// A session may end on Winlogon. Drain its original under the display lock
// before a subsequent session can read or mutate the same device. A late
// retry then finds an empty slot and cannot overwrite the new session.
static DEFERRED: Mutex<Vec<(String, SavedDisplayMode)>> = Mutex::new(Vec::new());
static RESTORE_WORKER_ACTIVE: AtomicBool = AtomicBool::new(false);

/// `None` while another thread keeps it for longer than `patience`.
fn lock_within<T>(mutex: &Mutex<T>, patience: Duration) -> Option<MutexGuard<'_, T>> {
    let end = Instant::now() + patience;
    loop {
        match mutex.try_lock() {
            Ok(guard) => return Some(guard),
            Err(TryLockError::Poisoned(p)) => return Some(p.into_inner()),
            Err(TryLockError::WouldBlock) if Instant::now() < end => {
                thread::sleep(Duration::from_millis(2));
            }
            Err(TryLockError::WouldBlock) => return None,
        }
    }
}

// The queue is locked during the driver call as well, and counts as busy then.
fn drained(queue: &Mutex<Vec<(String, SavedDisplayMode)>>) -> bool {
    lock_within(queue, MOMENT).is_some_and(|queue| queue.is_empty())
}

fn queue_deferred(queue: &mut Vec<(String, SavedDisplayMode)>, name: &str, mode: SavedDisplayMode) {
    if !queue.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
        queue.push((name.to_owned(), mode));
    }
}

fn ensure_restore_worker() -> Result<()> {
    if RESTORE_WORKER_ACTIVE
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Ok(());
    }
    struct ResetOnDrop(bool);
    impl Drop for ResetOnDrop {
        fn drop(&mut self) {
            if self.0 {
                RESTORE_WORKER_ACTIVE.store(false, Ordering::Release);
            }
        }
    }
    if thread::Builder::new()
        .name("td-mode-restore".into())
        .spawn(move || {
            let mut reset = ResetOnDrop(true);
            loop {
                thread::sleep(Duration::from_millis(500));
                if check_desktop().is_err() {
                    continue;
                }
                let next = {
                    let queue = DEFERRED.lock().unwrap_or_else(|p| p.into_inner());
                    match queue.first() {
                        Some((name, _)) => Some(name.clone()),
                        None => {
                            RESTORE_WORKER_ACTIVE.store(false, Ordering::Release);
                            reset.0 = false;
                            None
                        }
                    }
                };
                let Some(name) = next else {
                    break;
                };
                let _ = on_default(&name, |_| Ok(()));
            }
        })
        .is_err()
    {
        RESTORE_WORKER_ACTIVE.store(false, Ordering::Release);
        return Err(DisplayModeError::ApplyFailed);
    }
    Ok(())
}

fn drain_original(
    queue: &mut Vec<(String, SavedDisplayMode)>,
    name: &str,
    restore: impl FnOnce(&SavedDisplayMode) -> Result<()>,
) -> Result<()> {
    let Some(index) = queue.iter().position(|(n, _)| n.eq_ignore_ascii_case(name)) else {
        return Ok(());
    };
    let result = restore(&queue[index].1);
    if result != Err(DisplayModeError::SecureDesktop) {
        queue.swap_remove(index);
    }
    result
}

fn on_default<T: Send + 'static>(
    name: &str,
    f: impl FnOnce(PCWSTR) -> Result<T> + Send + 'static,
) -> Result<T> {
    if name.is_empty() || name.contains('\0') {
        return Err(DisplayModeError::UnknownMonitor);
    }
    let name = name.to_owned();
    thread::Builder::new()
        .name("td-display-mode".into())
        .spawn(move || {
            let _guard = DISPLAY_MUTATION_LOCK
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            check_desktop()?;
            let wide: Vec<_> = name.encode_utf16().chain([0]).collect();
            let device = PCWSTR(wide.as_ptr());
            drain_original(
                &mut DEFERRED.lock().unwrap_or_else(|p| p.into_inner()),
                &name,
                |mode| change(device, mode),
            )?;
            check_desktop()?;
            f(device)
        })
        .map_err(|_| DisplayModeError::ApplyFailed)?
        .join()
        .map_err(|_| DisplayModeError::ApplyFailed)?
}

fn read_mode(device: PCWSTR, index: ENUM_DISPLAY_SETTINGS_MODE) -> Option<SavedDisplayMode> {
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: The worker owns the terminated name and a fixed-size DEVMODEW with no driver tail.
    unsafe { EnumDisplaySettingsExW(device, index, &mut mode, ENUM_DISPLAY_SETTINGS_FLAGS(0)) }
        .as_bool()
        .then_some(SavedDisplayMode(mode))
}

/// Whether a display runs in a mode that Windows would not restore after a restart,
/// such as the resolution that a remote session chose for itself, or a rotation. One that cannot be
/// checked counts as temporary, because saving it could not be undone.
pub(crate) fn is_temporary(device_name: &str) -> bool {
    let name = HSTRING::from(device_name);
    let mode = |index| read_mode(PCWSTR(name.as_ptr()), index);
    differs(mode(ENUM_CURRENT_SETTINGS), mode(ENUM_REGISTRY_SETTINGS))
}

fn differs(now: Option<SavedDisplayMode>, saved: Option<SavedDisplayMode>) -> bool {
    let (Some(now), Some(saved)) = (now, saved) else {
        return true;
    };
    // Upside down has the same size.
    if now.orientation() != saved.orientation() {
        return true;
    }
    let (now, saved) = (now.option(), saved.option());
    // Windows reports 59.94 Hz as 59 or 60, and 0 or 1 for the default rate.
    (now.width, now.height) != (saved.width, saved.height)
        || (saved.refresh_hz > 1 && now.refresh_hz.abs_diff(saved.refresh_hz) > 1)
}

fn current(device: PCWSTR) -> Result<SavedDisplayMode> {
    let mode = read_mode(device, ENUM_CURRENT_SETTINGS).ok_or(DisplayModeError::UnknownMonitor)?;
    if mode.0.dmBitsPerPel != 32 || !mode.option().is_valid() {
        return Err(DisplayModeError::UnsupportedMode);
    }
    Ok(mode)
}

fn candidates(device: PCWSTR) -> impl Iterator<Item = SavedDisplayMode> {
    (0..2048).map_while(move |i| read_mode(device, ENUM_DISPLAY_SETTINGS_MODE(i)))
}

fn eligible(mode: &SavedDisplayMode, current: &SavedDisplayMode) -> bool {
    mode.0.dmBitsPerPel == 32
        && mode.orientation() == current.orientation()
        && mode.option().is_valid()
}

fn sorted_modes(
    current: SavedDisplayMode,
    all: impl Iterator<Item = SavedDisplayMode>,
) -> Vec<DisplayModeOption> {
    let mut modes: Vec<_> = all
        .filter(|m| eligible(m, &current))
        .map(|m| m.option())
        .collect();
    let current = current.option();
    modes.push(current.clone());
    modes.sort_unstable_by_key(|m| {
        (
            Reverse((u64::from(m.width) * u64::from(m.height), m.width)),
            m != &current,
            m.refresh_hz < 60,
            m.refresh_hz.abs_diff(60),
        )
    });
    modes.dedup_by_key(|m| (m.width, m.height));
    if modes.len() > MAX_DISPLAY_MODES {
        let keep_current = !modes[..MAX_DISPLAY_MODES].contains(&current);
        modes.truncate(MAX_DISPLAY_MODES);
        if keep_current {
            modes[MAX_DISPLAY_MODES - 1] = current;
        }
    }
    modes
}

/// Returns (current, selectable modes). An unrepresentable current mode fails closed.
pub fn list_display_modes(
    device_name: &str,
) -> Result<(DisplayModeOption, Vec<DisplayModeOption>)> {
    on_default(device_name, |device| {
        let now = current(device)?;
        let modes = sorted_modes(now, candidates(device));
        check_desktop()?;
        Ok((now.option(), modes))
    })
}

fn change(device: PCWSTR, target: &SavedDisplayMode) -> Result<()> {
    for flags in [CDS_TEST, CDS_TYPE(0)] {
        check_desktop()?;
        // SAFETY: Both arguments live on this worker through both synchronous calls.
        if unsafe { ChangeDisplaySettingsExW(device, Some(&target.0), None, flags, None) }
            != DISP_CHANGE_SUCCESSFUL
        {
            return Err(if flags == CDS_TEST {
                DisplayModeError::UnsupportedMode
            } else {
                DisplayModeError::ApplyFailed
            });
        }
    }
    Ok(())
}

/// Low-level primitive. Hosts should use DisplayModeSession::set for automatic rollback.
pub fn apply_display_mode(
    device_name: &str,
    target: &DisplayModeOption,
) -> Result<SavedDisplayMode> {
    if !target.is_valid() {
        return Err(DisplayModeError::UnsupportedMode);
    }
    let target = target.clone();
    on_default(device_name, move |device| {
        let previous = current(device)?;
        if previous.option() != target {
            let mut selected = candidates(device)
                .find(|m| eligible(m, &previous) && m.option() == target)
                .ok_or(DisplayModeError::UnsupportedMode)?;
            // A driver may return a nominal position for an enumerated mode.
            // Preserve the current placement of secondary displays.
            selected.0.dmFields &= !DM_POSITION;
            change(device, &selected)?;
        }
        Ok(previous)
    })
}

trait Backend: Send {
    fn list(&self, name: &str) -> Result<(DisplayModeOption, Vec<DisplayModeOption>)> {
        list_display_modes(name)
    }
    fn apply(&self, name: &str, target: &DisplayModeOption) -> Result<SavedDisplayMode>;
    fn restore(&self, name: &str, mode: &SavedDisplayMode) -> Result<()>;
    /// Fails as well when the driver only does not answer.
    fn current(&self, name: &str) -> Result<DisplayModeOption> {
        on_default(name, |device| {
            read_mode(device, ENUM_CURRENT_SETTINGS)
                .map(|m| m.option())
                .ok_or(DisplayModeError::UnknownMonitor)
        })
    }
    /// Whether Windows lists the active displays, and this is none of them.
    fn gone(&self, name: &str) -> bool {
        crate::topology::active_targets()
            .is_ok_and(|active| !active.keys().any(|n| n.eq_ignore_ascii_case(name)))
    }
    /// Which monitor has this name now, if that can be told.
    fn monitor(&self, name: &str) -> Option<String> {
        crate::topology::monitors_on(name)
    }
    fn restore_on_exit(&self, name: &str, mode: &SavedDisplayMode) -> Result<()> {
        self.restore(name, mode)
    }
}

struct Win32;
impl Backend for Win32 {
    fn apply(&self, name: &str, target: &DisplayModeOption) -> Result<SavedDisplayMode> {
        apply_display_mode(name, target)
    }
    fn restore(&self, name: &str, mode: &SavedDisplayMode) -> Result<()> {
        mode.restore(name)
    }

    fn restore_on_exit(&self, name: &str, mode: &SavedDisplayMode) -> Result<()> {
        queue_deferred(
            &mut DEFERRED.lock().unwrap_or_else(|p| p.into_inner()),
            name,
            *mode,
        );
        let result = on_default(name, |_| Ok(()));
        if result != Err(DisplayModeError::SecureDesktop) {
            return result;
        }
        ensure_restore_worker()
    }
}

struct PendingModeChange {
    request_id: String,
    monitor_id: u32,
    device_name: String,
    previous: SavedDisplayMode,
    gen: u64,
    // `revoked` when this change was requested.
    asked: u64,
    deadline: Instant,
    // Dropping this sender cancels the sleeping timer immediately.
    _cancel: mpsc::Sender<()>,
}

struct Original {
    mode: SavedDisplayMode,
    // Windows can give the name to another monitor later.
    monitor: Option<String>,
}

impl Original {
    fn is_for_another(&self, now: &Option<String>) -> bool {
        matches!((&self.monitor, now), (Some(a), Some(b)) if a != b)
    }
}

struct State {
    backend: Box<dyn Backend>,
    originals: HashMap<String, Original>,
    devices: HashMap<u32, String>,
    pending: Option<PendingModeChange>,
    // Modes from before a change that was to be undone, until a display really has them.
    unrestored: HashMap<String, SavedDisplayMode>,
    generation: u64,
    // Changes that still wait for a confirmation do not survive this going up.
    revoked: Arc<AtomicU64>,
}

impl State {
    fn matching(&self, id: &str, monitor: u32) -> Result<&PendingModeChange> {
        self.pending
            .as_ref()
            .filter(|p| p.monitor_id == monitor && p.request_id == id)
            .ok_or(DisplayModeError::ApplyFailed)
    }

    fn rollback(&mut self, gen: u64) -> Result<Option<DisplayModeOption>> {
        let Some(p) = self.pending.as_ref().filter(|p| p.gen == gen) else {
            return Ok(None);
        };
        let (name, previous) = (p.device_name.clone(), p.previous);
        self.unrestored.insert(name.clone(), previous);
        self.backend.restore(&name, &previous)?;
        self.unrestored.remove(&name);
        self.pending = None;
        Ok(Some(previous.option()))
    }

    fn cancelled(&self) -> Option<&PendingModeChange> {
        let revoked = self.revoked.load(Ordering::Acquire);
        self.pending.as_ref().filter(|p| p.asked < revoked)
    }

    /// Whether a change is still to be undone.
    fn owes(&self) -> bool {
        !self.unrestored.is_empty() || self.cancelled().is_some()
    }

    fn settle(&mut self) {
        if let Some((name, previous)) = self
            .cancelled()
            .map(|p| (p.device_name.clone(), p.previous))
        {
            self.unrestored.insert(name, previous);
        }
        for (name, previous) in self.unrestored.clone() {
            if let Err(reason) = self.backend.restore(&name, &previous) {
                // Someone else may have done it, and a display that is gone has no size.
                let now = self.backend.current(&name);
                if now != Ok(previous.option()) && !self.backend.gone(&name) {
                    tracing::warn!(%reason, "a cancelled display mode still cannot be undone");
                    continue;
                }
            }
            self.unrestored.remove(&name);
            if self.pending.as_ref().is_some_and(|p| p.device_name == name) {
                self.pending = None;
            }
        }
    }

    fn restore_all(&mut self, exiting: bool) -> Result<()> {
        let mut result = Ok(());
        self.originals.retain(|name, original| {
            let restored = if original.is_for_another(&self.backend.monitor(name)) {
                Ok(())
            } else if exiting {
                self.backend.restore_on_exit(name, &original.mode)
            } else {
                self.backend.restore(name, &original.mode)
            };
            if let Err(e) = restored {
                result = Err(e);
                true
            } else {
                self.unrestored.remove(name);
                false
            }
        });
        self.devices
            .retain(|_, name| self.originals.contains_key(name));
        if exiting {
            // The next session may use these displays before a late `settle` gets here.
            self.unrestored.clear();
        }
        if exiting
            || self
                .pending
                .as_ref()
                .is_some_and(|p| !self.originals.contains_key(&p.device_name))
        {
            self.pending = None;
        }
        result
    }

    /// Whether the original of this name is from the monitor that has the name now. An ID
    /// belongs to one monitor as well, but one that was plugged in again gets a new ID.
    fn has_original_of(&self, monitor_id: u32, name: &str, now: &Option<String>) -> bool {
        self.originals
            .get(name)
            .is_some_and(|original| match (&original.monitor, now) {
                (Some(then), Some(now)) => then == now,
                _ => self.devices.get(&monitor_id).is_some_and(|d| d == name),
            })
    }

    fn restore_original(&mut self, monitor_id: u32, name: &str) -> Result<DisplayModeOption> {
        if !self.has_original_of(monitor_id, name, &self.backend.monitor(name)) {
            return Err(DisplayModeError::UnknownMonitor);
        }
        let original = self.originals[name].mode;
        self.backend.restore(name, &original)?;
        self.unrestored.remove(name);
        self.originals.remove(name);
        self.devices.retain(|_, device| device != name);
        self.pending = None;
        Ok(original.option())
    }
}

/// Cancels the change that waits for a confirmation. It needs no lock that is held during a
/// driver call, so a pause and the end of a connection do not wait for a driver that hangs.
#[derive(Clone)]
pub struct PendingModes {
    state: Weak<Mutex<State>>,
    revoked: Arc<AtomicU64>,
}

impl PendingModes {
    /// For `set_asked`. Read it when a request comes in, before its permission is checked.
    pub fn asked(&self) -> u64 {
        self.revoked.load(Ordering::Acquire)
    }

    /// Undoes the change on another thread. Until then `settled` says no. A change that was
    /// requested later stays, and so does everything once the session has ended.
    pub fn cancel(&self) {
        self.revoked.fetch_add(1, Ordering::AcqRel);
        let Some(state) = self.state.upgrade() else {
            return;
        };
        // While the driver is busy nobody knows, so the thread has to look.
        if lock_within(&state, Duration::ZERO).is_none_or(|s| s.owes()) {
            settle_on_thread(self.state.clone());
        }
    }
}

fn settle_on_thread(state: Weak<Mutex<State>>) {
    let work = move || {
        if let Some(state) = state.upgrade() {
            state.lock().unwrap_or_else(|p| p.into_inner()).settle();
        }
    };
    if let Err(reason) = thread::Builder::new()
        .name("td-mode-settle".into())
        .spawn(work)
    {
        tracing::warn!(%reason, "cannot undo a cancelled display mode now");
    }
}

/// Share via Arc across the connection and its resume grace period. The timer
/// holds only a weak reference, so it never prolongs the session.
pub struct DisplayModeSession {
    state: Arc<Mutex<State>>,
    timeout: Duration,
}

impl Default for DisplayModeSession {
    fn default() -> Self {
        Self::new()
    }
}

impl DisplayModeSession {
    pub fn new() -> Self {
        Self::with_backend(Win32, Duration::from_secs(DISPLAY_MODE_CONFIRM_SECS.into()))
    }

    /// Exercise the real confirmation and rollback paths without touching a physical display.
    #[doc(hidden)]
    pub fn mock() -> Self {
        Self::with_backend(
            Fake::default(),
            Duration::from_secs(DISPLAY_MODE_CONFIRM_SECS.into()),
        )
    }

    /// Like `mock`, with a driver that asks before it restores a mode. It may fail or hang.
    #[doc(hidden)]
    pub fn mock_with(
        timeout: Duration,
        before_restore: impl Fn() -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        let fake = Fake {
            before_restore: Some(Arc::new(before_restore)),
            ..Default::default()
        };
        Self::with_backend(fake, timeout)
    }

    /// This, `set`, `confirm` and `revert` serve a viewer, whose input waits meanwhile. They
    /// fail while the timer restores a mode, because a driver can take any time for that.
    pub fn list(&self, name: &str) -> Result<(DisplayModeOption, Vec<DisplayModeOption>)> {
        self.unless_busy(MOMENT)?.backend.list(name)
    }

    fn unless_busy(&self, patience: Duration) -> Result<MutexGuard<'_, State>> {
        lock_within(&self.state, patience).ok_or(DisplayModeError::ApplyFailed)
    }

    fn with_backend(backend: impl Backend + 'static, timeout: Duration) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                backend: Box::new(backend),
                originals: HashMap::new(),
                devices: HashMap::new(),
                pending: None,
                unrestored: HashMap::new(),
                generation: 0,
                revoked: Arc::default(),
            })),
            timeout,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether no ended session of this process still waits to restore a mode, which it can
    /// do only when the normal desktop is back. Never waits for a driver.
    pub fn ended_restored() -> bool {
        drained(&DEFERRED)
    }

    /// Whether every change that was to be undone has been undone. Never waits for a
    /// driver: one that is busy may be about to change a size.
    pub fn settled(&self) -> bool {
        lock_within(&self.state, MOMENT).is_some_and(|s| !s.owes())
    }

    /// Tries again to undo what `settled` reports. Waits for the driver.
    pub fn settle(&self) {
        self.lock().settle();
    }

    /// The same without making the caller wait. Nothing happens while the driver is busy:
    /// it may be doing just that.
    pub fn settle_soon(&self) {
        if lock_within(&self.state, MOMENT).is_some_and(|s| s.owes()) {
            settle_on_thread(Arc::downgrade(&self.state));
        }
    }

    pub fn pending(&self) -> PendingModes {
        PendingModes {
            state: Arc::downgrade(&self.state),
            revoked: self.lock().revoked.clone(),
        }
    }

    pub fn original(&self, device_name: &str) -> Option<DisplayModeOption> {
        let s = self.unless_busy(MOMENT).ok()?;
        let original = s.originals.get(device_name)?;
        (!original.is_for_another(&s.backend.monitor(device_name))).then(|| original.mode.option())
    }

    pub fn pending_generation(&self) -> Option<u64> {
        self.lock().pending.as_ref().map(|p| p.gen)
    }

    /// The callback runs outside the lock on timeout. Capture a weak host handle.
    pub fn set(
        &self,
        request_id: &str,
        monitor_id: u32,
        device_name: &str,
        target: DisplayModeOption,
        on_timeout: impl FnOnce(WireMessage) + Send + 'static,
    ) -> Result<u64> {
        let asked = self.unless_busy(MOMENT)?.revoked.load(Ordering::Acquire);
        self.set_asked(
            asked,
            request_id,
            monitor_id,
            device_name,
            target,
            on_timeout,
        )
    }

    /// The same for a request from when `PendingModes::asked` was read. Fails if it has been
    /// cancelled since then.
    pub fn set_asked(
        &self,
        asked: u64,
        request_id: &str,
        monitor_id: u32,
        device_name: &str,
        target: DisplayModeOption,
        on_timeout: impl FnOnce(WireMessage) + Send + 'static,
    ) -> Result<u64> {
        let mut s = self.unless_busy(MOMENT)?;
        if s.revoked.load(Ordering::Acquire) != asked {
            return Err(DisplayModeError::ApplyFailed);
        }
        if s.pending.is_some() {
            return Err(DisplayModeError::PendingConfirm);
        }
        let gen = s.generation.wrapping_add(1);
        let weak = Arc::downgrade(&self.state);
        let (cancel, wait) = mpsc::channel();
        // Reserve the timer thread before changing the display. It cannot read
        // the deadline until the mutation has completed and the lock is released.
        thread::Builder::new()
            .name("td-mode-confirm".into())
            .spawn(move || {
                let Some(deadline) = weak.upgrade().and_then(|state| {
                    let s = state.lock().unwrap_or_else(|p| p.into_inner());
                    s.pending
                        .as_ref()
                        .filter(|p| p.gen == gen)
                        .map(|p| p.deadline)
                }) else {
                    return;
                };
                let mut delay = deadline.saturating_duration_since(Instant::now());
                let mut retries = UNDO_RETRIES;
                while matches!(
                    wait.recv_timeout(delay),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    let Some(state) = weak.upgrade() else { return };
                    let mut s = state.lock().unwrap_or_else(|p| p.into_inner());
                    let Some(p) = s.pending.as_ref().filter(|p| p.gen == gen) else {
                        return;
                    };
                    let request_id = p.request_id.clone();
                    let device_name = p.device_name.clone();
                    let (current, code) = match s.rollback(gen) {
                        Ok(Some(current)) => (Some(current), "confirmTimeout"),
                        Ok(None) => return,
                        Err(DisplayModeError::SecureDesktop) => {
                            delay = UNDO_INTERVAL;
                            continue;
                        }
                        // A driver can refuse for a moment only.
                        Err(DisplayModeError::ApplyFailed | DisplayModeError::UnsupportedMode)
                            if retries > 0 =>
                        {
                            retries -= 1;
                            delay = UNDO_INTERVAL;
                            continue;
                        }
                        Err(_) => {
                            s.pending = None;
                            (None, "applyFailed")
                        }
                    };
                    let has_original = s
                        .originals
                        .get(&device_name)
                        .is_some_and(|orig| current.as_ref() != Some(&orig.mode.option()));
                    drop(s);
                    on_timeout(WireMessage::DisplayModeResult {
                        request_id,
                        monitor_id,
                        ok: false,
                        pending_confirm: false,
                        confirm_secs: 0,
                        reverted: current.is_some(),
                        has_original,
                        current,
                        code: Some(code.into()),
                    });
                    return;
                }
            })
            .map_err(|_| DisplayModeError::ApplyFailed)?;
        let monitor = s.backend.monitor(device_name);
        let previous = s.backend.apply(device_name, &target)?;
        if !s.has_original_of(monitor_id, device_name, &monitor) {
            s.originals.remove(device_name);
            s.devices.retain(|_, name| name != device_name);
        }
        // This size was asked for, so there is nothing older to go back to.
        s.unrestored.remove(device_name);
        s.originals.entry(device_name.into()).or_insert(Original {
            mode: previous,
            monitor,
        });
        s.devices.insert(monitor_id, device_name.into());
        s.generation = gen;
        s.pending = Some(PendingModeChange {
            request_id: request_id.into(),
            monitor_id,
            device_name: device_name.into(),
            previous,
            gen,
            asked,
            deadline: Instant::now() + self.timeout,
            _cancel: cancel,
        });
        Ok(gen)
    }

    pub fn confirm(&self, request_id: &str, monitor_id: u32) -> Result<DisplayModeOption> {
        let mut s = self.unless_busy(ANSWER)?;
        let p = s.matching(request_id, monitor_id)?;
        if s.cancelled().is_some() {
            return Err(DisplayModeError::ApplyFailed);
        }
        if Instant::now() >= p.deadline {
            return Err(DisplayModeError::ConfirmTimeout);
        }
        let name = p.device_name.clone();
        // Another program or person may have changed it since. If it cannot be read, the
        // change stays pending and is undone.
        let current = s.backend.current(&name)?;
        s.unrestored.remove(&name);
        s.pending = None;
        Ok(current)
    }

    pub fn revert(
        &self,
        request_id: &str,
        monitor_id: u32,
        restore_original: bool,
    ) -> Result<DisplayModeOption> {
        let mut s = self.unless_busy(ANSWER)?;
        if !restore_original {
            let gen = s.matching(request_id, monitor_id)?.gen;
            return s.rollback(gen)?.ok_or(DisplayModeError::ApplyFailed);
        }
        if s.pending.is_some() {
            s.matching(request_id, monitor_id)?;
        }
        let name = s
            .devices
            .get(&monitor_id)
            .cloned()
            .ok_or(DisplayModeError::UnknownMonitor)?;
        s.restore_original(monitor_id, &name)
    }

    /// `revert` for the monitor that has this name now. One that was plugged in again has
    /// a new ID, which no earlier change knows.
    pub fn revert_on(
        &self,
        request_id: &str,
        monitor_id: u32,
        device_name: &str,
        restore_original: bool,
    ) -> Result<DisplayModeOption> {
        if !restore_original {
            return self.revert(request_id, monitor_id, false);
        }
        let mut s = self.unless_busy(ANSWER)?;
        if s.pending.is_some() {
            s.matching(request_id, monitor_id)?;
        }
        s.restore_original(monitor_id, device_name)
    }

    pub fn rollback_pending_if_matching(&self, gen: u64) -> Result<Option<DisplayModeOption>> {
        self.lock().rollback(gen)
    }

    pub fn restore_all_originals(&self) -> Result<()> {
        self.lock().restore_all(false)
    }
}

impl Drop for DisplayModeSession {
    fn drop(&mut self) {
        if let Err(reason) = self.lock().restore_all(true) {
            tracing::warn!(%reason, "display mode restoration failed at session exit");
        }
    }
}

#[derive(Clone, Default)]
struct Fake {
    modes: Arc<Mutex<HashMap<String, DisplayModeOption>>>,
    before_restore: Option<Arc<dyn Fn() -> Result<()> + Send + Sync>>,
    // `None` is a monitor that Windows does not name right now.
    monitors: Arc<Mutex<HashMap<String, Option<String>>>>,
}

impl Fake {
    fn get(&self, name: &str) -> DisplayModeOption {
        self.modes
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .unwrap_or_else(|| mode(1920))
    }
}

impl Backend for Fake {
    fn list(&self, name: &str) -> Result<(DisplayModeOption, Vec<DisplayModeOption>)> {
        let current = self.get(name);
        Ok((current.clone(), vec![current]))
    }
    fn apply(&self, name: &str, target: &DisplayModeOption) -> Result<SavedDisplayMode> {
        let old = self
            .modes
            .lock()
            .unwrap()
            .insert(name.into(), target.clone());
        Ok(saved(old.unwrap_or_else(|| mode(1920))))
    }
    fn restore(&self, name: &str, m: &SavedDisplayMode) -> Result<()> {
        if let Some(ask) = &self.before_restore {
            ask()?;
        }
        self.modes.lock().unwrap().insert(name.into(), m.option());
        Ok(())
    }
    fn current(&self, name: &str) -> Result<DisplayModeOption> {
        Ok(self.get(name))
    }
    fn gone(&self, _: &str) -> bool {
        false
    }
    fn monitor(&self, name: &str) -> Option<String> {
        let monitors = self.monitors.lock().unwrap();
        monitors
            .get(name)
            .cloned()
            .unwrap_or_else(|| Some(name.into()))
    }
}

fn mode(width: u32) -> DisplayModeOption {
    DisplayModeOption {
        width,
        height: 720,
        refresh_hz: 60,
    }
}

fn saved(m: DisplayModeOption) -> SavedDisplayMode {
    SavedDisplayMode(DEVMODEW {
        dmPelsWidth: m.width,
        dmPelsHeight: m.height,
        dmBitsPerPel: 32,
        dmDisplayFrequency: m.refresh_hz,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The driver hangs while it undoes an earlier change. A pause and a lost connection
    /// come in, and later the driver goes on.
    #[test]
    fn cancelling_a_change_never_waits_for_the_driver_and_spares_newer_changes() {
        let (go_on, hang) = mpsc::channel::<()>();
        let (entered, inside) = mpsc::channel();
        let (hang, entered) = (Mutex::new(hang), Mutex::new(entered));
        let s = DisplayModeSession::mock_with(Duration::from_secs(60), move || {
            let _ = entered.lock().unwrap().send(());
            let _ = hang.lock().unwrap().recv();
            Ok(())
        });
        let wait = Duration::from_secs(5);
        let settled = || {
            let end = Instant::now() + wait;
            while !s.settled() {
                assert!(Instant::now() < end, "the change was never undone");
                thread::sleep(Duration::from_millis(5));
            }
        };
        let width = || s.list("a").unwrap().0.width;
        let pending = s.pending();
        let early = pending.asked();
        s.set("r", 1, "a", mode(1280), |_| {}).unwrap();
        let cancel = || {
            let (done, finished) = mpsc::channel();
            let pending = pending.clone();
            thread::spawn(move || {
                pending.cancel();
                let _ = done.send(());
            });
            finished.recv_timeout(wait)
        };
        let first = cancel();
        inside.recv_timeout(wait).expect("nobody undoes the change");
        // The driver is busy now.
        let second = cancel();
        assert!(!s.settled(), "a cover could be made for the wrong size");
        drop(go_on);
        assert!(first.is_ok() && second.is_ok(), "waited for the driver");
        settled();
        assert_eq!(width(), 1920);
        assert!(s.confirm("r", 1).is_err());
        // A request from before the cancellation comes too late.
        let late = s.set_asked(early, "l", 1, "a", mode(1280), |_| {});
        assert_eq!(late, Err(DisplayModeError::ApplyFailed));
        // One from after it stays, even if a thread from before gets there only now.
        s.set("n", 1, "a", mode(1440), |_| {}).unwrap();
        s.settle();
        assert_eq!(width(), 1440);
        assert_eq!(s.confirm("n", 1), Ok(mode(1440)));
    }

    #[test]
    fn a_monitor_with_a_new_id_goes_back_to_its_original_mode() {
        let s = DisplayModeSession::mock();
        s.set("r", 1, "a", mode(1280), |_| {}).unwrap();
        // Another change still waits for its answer.
        assert_eq!(
            s.revert_on("back", 7, "a", true),
            Err(DisplayModeError::ApplyFailed)
        );
        s.confirm("r", 1).unwrap();
        assert_eq!(s.original("a"), Some(mode(1920)));
        assert_eq!(
            s.revert_on("back", 7, "b", true),
            Err(DisplayModeError::UnknownMonitor)
        );
        assert_eq!(s.revert_on("back", 7, "a", true), Ok(mode(1920)));
        assert_eq!(s.list("a").unwrap().0.width, 1920);
        assert_eq!(s.original("a"), None);
    }

    #[test]
    fn a_monitor_that_got_the_name_of_another_one_keeps_its_own_mode() {
        let fake = Fake::default();
        let plug = |monitor: Option<&str>, width| {
            let monitor = monitor.map(str::to_owned);
            fake.monitors.lock().unwrap().insert("a".into(), monitor);
            fake.modes.lock().unwrap().insert("a".into(), mode(width));
        };
        let start = |first: Option<&str>| {
            plug(first, 1920);
            let s = DisplayModeSession::with_backend(fake.clone(), Duration::from_secs(60));
            s.set("r", 1, "a", mode(1280), |_| {}).unwrap();
            s.confirm("r", 1).unwrap();
            s
        };
        let unknown = Err(DisplayModeError::UnknownMonitor);

        let s = start(Some("first"));
        plug(Some("second"), 2560);
        assert_eq!(s.original("a"), None);
        assert_eq!(s.revert_on("back", 7, "a", true), unknown);
        assert_eq!(fake.get("a"), mode(2560));
        // Its own original counts from its first change on.
        s.set("n", 7, "a", mode(1280), |_| {}).unwrap();
        s.confirm("n", 7).unwrap();
        assert_eq!(s.revert_on("back", 7, "a", true), Ok(mode(2560)));

        // Nor does the end of the session change it.
        let s = start(Some("first"));
        plug(Some("second"), 2560);
        drop(s);
        assert_eq!(fake.get("a"), mode(2560));

        // One that cannot be told is refused, unless its ID is still the same.
        for (then, now) in [(None, Some("first")), (Some("first"), None)] {
            let s = start(then);
            plug(now, 1280);
            assert_eq!(s.revert_on("back", 7, "a", true), unknown);
            assert_eq!(s.revert_on("back", 1, "a", true), Ok(mode(1920)));
        }
    }

    #[test]
    fn a_cancelled_change_cannot_be_confirmed_before_it_is_undone() {
        let s = DisplayModeSession::mock();
        s.set("r", 1, "a", mode(1280), |_| {}).unwrap();
        // Cancelled, and the thread has not begun.
        s.lock().revoked.fetch_add(1, Ordering::AcqRel);
        assert!(!s.settled());
        assert_eq!(s.confirm("r", 1), Err(DisplayModeError::ApplyFailed));
        s.settle();
        assert!(s.settled() && s.pending_generation().is_none());
        assert_eq!(s.list("a").unwrap().0.width, 1920);
    }

    #[test]
    fn a_mode_is_temporary_when_windows_would_not_restore_it() {
        let at = |width, refresh_hz| {
            let mut m = mode(width);
            m.refresh_hz = refresh_hz;
            Some(saved(m))
        };
        assert!(!differs(at(1920, 60), at(1920, 60)));
        assert!(!differs(at(1920, 59), at(1920, 60)));
        assert!(!differs(at(1920, 144), at(1920, 0)));
        assert!(differs(at(1280, 60), at(1920, 60)));
        assert!(differs(at(1920, 60), at(1920, 144)));
        assert!(differs(None, at(1920, 60)) && differs(at(1920, 60), None));
        let turned = |orientation| {
            let mut m = saved(mode(1920));
            m.0.Anonymous1.Anonymous2.dmDisplayOrientation = orientation;
            Some(m)
        };
        assert!(!differs(turned(DMDO_180), turned(DMDO_180)));
        assert!(differs(turned(DMDO_180), turned(DMDO_DEFAULT)));
        assert!(differs(turned(DMDO_DEFAULT), turned(DMDO_180)));
    }

    #[test]
    fn filter_sort_deduplicate_and_reserve_the_current_slot() {
        let current = saved(mode(800));
        let mut wrong_depth = saved(mode(1800));
        wrong_depth.0.dmBitsPerPel = 16;
        let mut rotated = saved(mode(2000));
        rotated.0.Anonymous1.Anonymous2.dmDisplayOrientation = DMDO_90;
        let mut high = mode(1280);
        high.refresh_hz = 120;
        let portrait = DisplayModeOption {
            width: 720,
            height: 1280,
            refresh_hz: 144,
        };
        let list = sorted_modes(
            current,
            [
                wrong_depth,
                rotated,
                saved(mode(639)),
                saved(mode(1280)),
                saved(portrait.clone()),
                saved(mode(1280)),
                saved(high),
            ]
            .into_iter(),
        );
        assert_eq!(list, [mode(1280), portrait, current.option()]);
        let capped = sorted_modes(current, (1000..1150).map(|w| saved(mode(w))));
        assert_eq!(capped.len(), MAX_DISPLAY_MODES);
        assert_eq!(capped[0], mode(1149));
        assert_eq!(capped.last(), Some(&mode(800)));
    }

    #[test]
    fn one_rate_per_size_preserves_current_then_prefers_sixty_or_next_higher() {
        let at = |width, refresh_hz| DisplayModeOption {
            refresh_hz,
            ..mode(width)
        };
        let current = at(1920, 144);
        let candidates = [
            (1920, &[60, 120][..]),
            (1600, &[300, 240, 120, 59, 60, 30, 24]),
            (1440, &[24, 59, 120, 240, 300]),
            (1360, &[120, 75, 59]),
            (1280, &[30, 50, 59, 24]),
            (1024, &[24, 50, 30]),
        ];
        let all = candidates
            .into_iter()
            .flat_map(|(width, rates)| rates.iter().map(move |&hz| saved(at(width, hz))));
        assert_eq!(
            sorted_modes(saved(current.clone()), all),
            [
                current,
                at(1600, 60),
                at(1440, 120),
                at(1360, 75),
                at(1280, 59),
                at(1024, 50)
            ]
        );
    }

    #[test]
    fn originals_survive_confirmation_conflicts_stale_timers_and_revert() {
        let fake = Fake::default();
        let s = DisplayModeSession::with_backend(fake.clone(), Duration::from_secs(15));
        let first = s.set("one", 0, "a", mode(1280), |_| {}).unwrap();
        assert_eq!(
            s.set("two", 1, "b", mode(800), |_| {}),
            Err(DisplayModeError::PendingConfirm)
        );
        assert!(s.confirm("one", 1).is_err());
        assert!(s.revert("two", 0, false).is_err());
        assert_eq!(s.confirm("one", 0).unwrap(), mode(1280));
        let second = s.set("two", 0, "a", mode(1440), |_| {}).unwrap();
        assert_eq!(s.rollback_pending_if_matching(first).unwrap(), None);
        assert_eq!(s.pending_generation(), Some(second));
        assert_eq!(
            s.rollback_pending_if_matching(second).unwrap(),
            Some(mode(1280))
        );
        assert_eq!(s.original("a"), Some(mode(1920)));
        s.set("three", 0, "a", mode(1440), |_| {}).unwrap();
        assert_eq!(s.revert("three", 0, false).unwrap(), mode(1280));
        s.set("four", 0, "a", mode(1600), |_| {}).unwrap();
        s.confirm("four", 0).unwrap();
        assert_eq!(s.revert("restore", 0, true).unwrap(), mode(1920));
        assert_eq!(fake.get("a"), mode(1920));
        assert_eq!(s.original("a"), None);
        s.set("five", 0, "a", mode(1280), |_| {}).unwrap();
        assert_eq!(s.original("a"), Some(mode(1920)));
    }

    #[test]
    fn a_confirmation_answers_with_the_mode_that_the_display_really_has() {
        let fake = Fake::default();
        let s = DisplayModeSession::with_backend(fake.clone(), Duration::from_secs(15));
        s.set("one", 0, "a", mode(1280), |_| {}).unwrap();
        fake.modes.lock().unwrap().insert("a".into(), mode(800));
        assert_eq!(s.confirm("one", 0), Ok(mode(800)));
        assert_eq!(s.pending_generation(), None);
        assert_eq!(s.original("a"), Some(mode(1920)));
    }

    #[test]
    fn fifteen_second_timer_restores_only_the_previous_mode() {
        assert_eq!(DisplayModeSession::new().timeout, Duration::from_secs(15));
        let fake = Fake::default();
        let mut s = DisplayModeSession::with_backend(fake.clone(), Duration::from_secs(15));
        s.set("first", 0, "a", mode(1280), |_| {}).unwrap();
        s.confirm("first", 0).unwrap();
        s.timeout = Duration::from_millis(20);
        let (tx, rx) = mpsc::channel();
        s.set("second", 0, "a", mode(1440), move |m| tx.send(m).unwrap())
            .unwrap();
        assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            WireMessage::DisplayModeResult{request_id,monitor_id:0,ok:false,reverted:true,has_original:true,code:Some(reason),..}
                if request_id=="second" && reason=="confirmTimeout"));
        assert_eq!(s.pending_generation(), None);
        assert_eq!(fake.get("a"), mode(1280));
        s.restore_all_originals().unwrap();
        assert_eq!(fake.get("a"), mode(1920));
        assert_eq!(s.original("a"), None);
        let (tx, rx) = mpsc::channel();
        s.set("third", 0, "a", mode(1440), move |m| tx.send(m).unwrap())
            .unwrap();
        assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            WireMessage::DisplayModeResult{request_id,monitor_id:0,ok:false,reverted:true,has_original:false,code:Some(reason),..}
                if request_id=="third" && reason=="confirmTimeout"));
    }

    #[test]
    fn an_unconfirmed_mode_is_undone_even_if_the_driver_refuses_at_first() {
        use std::sync::atomic::AtomicUsize;
        // How often the driver refuses, how often it is asked, and what the viewer hears.
        for (refusals, asks, reason) in [
            (2, 3, "confirmTimeout"),
            (usize::MAX, 1 + UNDO_RETRIES, "applyFailed"),
        ] {
            let asked = Arc::new(AtomicUsize::new(0));
            let count = asked.clone();
            let s = DisplayModeSession::mock_with(Duration::from_millis(20), move || {
                match count.fetch_add(1, Ordering::AcqRel) {
                    n if n >= refusals => Ok(()),
                    n if n % 2 == 0 => Err(DisplayModeError::ApplyFailed),
                    _ => Err(DisplayModeError::UnsupportedMode),
                }
            });
            let (tx, rx) = mpsc::channel();
            s.set("r", 0, "a", mode(1280), move |m| tx.send(m).unwrap())
                .unwrap();
            let undone = refusals != usize::MAX;
            assert!(matches!(rx.recv_timeout(Duration::from_secs(10)).unwrap(),
                WireMessage::DisplayModeResult{ok:false,reverted,code:Some(code),..}
                    if reverted==undone && code==reason));
            assert_eq!(asked.load(Ordering::Acquire), asks);
            assert_eq!(s.pending_generation(), None);
            assert_eq!(s.settled(), undone);
            assert_eq!(
                s.list("a").unwrap().0.width,
                if undone { 1920 } else { 1280 }
            );
        }
    }

    #[test]
    fn deferred_restore_runs_once_before_the_next_session() {
        let shared = Mutex::new(vec![("A".to_owned(), saved(mode(1920)))]);
        let mut queue = shared.lock().unwrap();
        assert_eq!(
            drain_original(&mut queue, "a", |_| Err(DisplayModeError::SecureDesktop)),
            Err(DisplayModeError::SecureDesktop)
        );
        assert_eq!(queue.len(), 1);
        drop(queue);
        assert!(!drained(&shared));
        let mut queue = shared.lock().unwrap();
        let fake = Fake::default();
        // The driver can take its time. Whoever asks meanwhile is not held up.
        drain_original(&mut queue, "a", |m| {
            assert!(!drained(&shared));
            fake.restore("a", m)
        })
        .unwrap();
        drop(queue);
        assert!(drained(&shared), "nothing but the restore itself counts");
        let mut queue = shared.lock().unwrap();
        let previous = fake.apply("a", &mode(1280)).unwrap();
        assert_eq!(previous.option(), mode(1920));
        drain_original(&mut queue, "A", |_| panic!("stale retry")).unwrap();
        assert_eq!(fake.get("a"), mode(1280));
    }

    #[test]
    fn queue_deferred_keeps_earliest_original_without_duplicates() {
        let mut queue = Vec::new();
        queue_deferred(&mut queue, "a", saved(mode(1920)));
        queue_deferred(&mut queue, "A", saved(mode(1280)));
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].1.option(), mode(1920));

        let fake = Fake::default();
        fake.apply("a", &mode(1280)).unwrap();
        drain_original(&mut queue, "a", |m| fake.restore("a", m)).unwrap();
        assert!(queue.is_empty());
        assert_eq!(fake.get("a"), mode(1920));
    }

    #[test]
    fn removed_device_cannot_block_later_changes_after_timeout() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Removed(Arc<AtomicBool>);
        impl Backend for Removed {
            fn apply(&self, _: &str, _: &DisplayModeOption) -> Result<SavedDisplayMode> {
                Ok(saved(mode(1920)))
            }
            fn restore(&self, name: &str, _: &SavedDisplayMode) -> Result<()> {
                if name == "a" {
                    Err(DisplayModeError::UnknownMonitor)
                } else {
                    Ok(())
                }
            }
            fn current(&self, _: &str) -> Result<DisplayModeOption> {
                Err(DisplayModeError::UnknownMonitor)
            }
            fn gone(&self, _: &str) -> bool {
                self.0.load(Ordering::Acquire)
            }
        }
        let gone = Arc::new(AtomicBool::new(false));
        let backend = Removed(gone.clone());
        let s = DisplayModeSession::with_backend(backend, Duration::from_millis(10));
        let (tx, rx) = mpsc::channel();
        s.set("one", 0, "a", mode(1280), move |m| tx.send(m).unwrap())
            .unwrap();
        assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            WireMessage::DisplayModeResult{ok:false,reverted:false,code:Some(reason),..} if reason=="applyFailed"));
        assert!(!s.settled());
        s.settle();
        assert!(!s.settled(), "the display is there, but does not answer");
        gone.store(true, Ordering::Release);
        s.settle();
        assert!(s.settled(), "a display that is gone has no size");
        assert!(s.set("two", 1, "b", mode(1600), |_| {}).is_ok());
    }

    #[test]
    fn a_change_that_could_not_be_undone_is_owed_until_a_size_is_certain() {
        use std::sync::atomic::{AtomicBool, Ordering};
        type Way = fn(&DisplayModeSession, &AtomicBool);
        let ways: [Way; 5] = [
            |s, _| s.settle(),
            |s, _| s.restore_all_originals().unwrap(),
            |s, _| {
                s.revert("back", 0, true).unwrap();
            },
            // The driver still cannot go back, but takes another size.
            |s, broken| {
                broken.store(true, Ordering::Release);
                s.set("next", 0, "a", mode(1440), |_| {}).unwrap();
            },
            // Someone else has restored it, so that the failure no longer matters.
            |s, broken| {
                broken.store(true, Ordering::Release);
                s.lock().backend.apply("a", &mode(1920)).unwrap();
                s.settle();
            },
        ];
        for way in ways {
            let broken = Arc::new(AtomicBool::new(true));
            let fails = broken.clone();
            let s = DisplayModeSession::mock_with(Duration::from_millis(300), move || {
                let failed = fails.load(Ordering::Acquire);
                (!failed).then_some(()).ok_or(DisplayModeError::ApplyFailed)
            });
            let (tx, rx) = mpsc::channel();
            let gen = s
                .set("one", 0, "a", mode(1280), move |m| tx.send(m).unwrap())
                .unwrap();
            assert!(s.settled(), "an ordinary change owes nothing");
            assert!(s.rollback_pending_if_matching(gen).is_err());
            assert!(!s.settled());
            // The timer gives up as well.
            let last = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(matches!(
                last,
                WireMessage::DisplayModeResult {
                    reverted: false,
                    ..
                }
            ));
            assert!(!s.settled());
            s.settle();
            assert!(!s.settled(), "the driver still fails");
            broken.store(false, Ordering::Release);
            way(&s, &broken);
            assert!(s.settled());
            broken.store(false, Ordering::Release);
        }
    }

    #[test]
    fn settling_in_the_background_neither_waits_nor_outlives_the_session() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (answer, driver) = mpsc::channel::<Result<()>>();
        let driver = Mutex::new(driver);
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let s = DisplayModeSession::mock_with(Duration::from_secs(15), move || {
            count.fetch_add(1, Ordering::AcqRel);
            driver.lock().unwrap().recv().unwrap()
        });
        let asks = |n| {
            let end = Instant::now() + Duration::from_secs(5);
            while asked.load(Ordering::Acquire) != n {
                assert!(Instant::now() < end, "the driver was not asked");
                thread::sleep(Duration::from_millis(2));
            }
        };
        let gen = s.set("one", 0, "a", mode(1280), |_| {}).unwrap();
        s.settle_soon();
        answer.send(Err(DisplayModeError::ApplyFailed)).unwrap();
        assert!(s.rollback_pending_if_matching(gen).is_err());
        asks(1);
        let begun = Instant::now();
        s.settle_soon();
        asks(2);
        // Another request must not pile up behind a driver that hangs.
        s.settle_soon();
        assert!(!s.settled());
        assert!(begun.elapsed() < Duration::from_secs(5));
        answer.send(Ok(())).unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while !s.settled() {
            assert!(Instant::now() < end, "the change stayed");
        }
        assert_eq!(asked.load(Ordering::Acquire), 2);

        // At the end of the session nothing is left for a thread that comes late.
        s.lock().unrestored.insert("a".into(), saved(mode(1280)));
        s.lock().originals.clear();
        s.lock().restore_all(true).unwrap();
        assert!(s.settled());
    }

    #[test]
    fn drop_restores_confirmed_and_unconfirmed_devices_without_waiting_for_timers() {
        let fake = Fake::default();
        let s = DisplayModeSession::with_backend(fake.clone(), Duration::from_secs(15));
        s.set("a", 0, "a", mode(1280), |_| {}).unwrap();
        s.confirm("a", 0).unwrap();
        s.set("b", 1, "b", mode(800), |_| {}).unwrap();
        drop(s);
        for name in ["a", "b"] {
            assert_eq!(fake.get(name), mode(1920));
        }
    }
}
