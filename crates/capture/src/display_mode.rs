//! Session-scoped, non-persistent changes to a named GDI output.
use crate::{gdi::require_default, vdd_control::DISPLAY_MUTATION_LOCK};
use std::{
    cmp::Reverse,
    collections::HashMap,
    sync::{mpsc, Arc, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};
use tailnet_desk_protocol::{
    DisplayModeOption, WireMessage, DISPLAY_MODE_CONFIRM_SECS, MAX_DISPLAY_MODES,
};
use windows::{core::PCWSTR, Win32::Graphics::Gdi::*};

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
            Reverse((m.width * m.height, m.width)),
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
        DEFERRED
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((name.to_owned(), *mode));
        let result = on_default(name, |_| Ok(()));
        if result != Err(DisplayModeError::SecureDesktop) {
            return result;
        }
        let name = name.to_owned();
        thread::Builder::new()
            .name("td-mode-restore".into())
            .spawn(move || loop {
                thread::sleep(Duration::from_millis(500));
                if check_desktop().is_ok()
                    && on_default(&name, |_| Ok(())) != Err(DisplayModeError::SecureDesktop)
                {
                    break;
                }
            })
            .map_err(|_| DisplayModeError::ApplyFailed)?;
        Ok(())
    }
}

struct PendingModeChange {
    request_id: String,
    monitor_id: u32,
    device_name: String,
    previous: SavedDisplayMode,
    applied: DisplayModeOption,
    gen: u64,
    deadline: Instant,
    // Dropping this sender cancels the sleeping timer immediately.
    _cancel: mpsc::Sender<()>,
}

struct State {
    backend: Box<dyn Backend>,
    originals: HashMap<String, SavedDisplayMode>,
    devices: HashMap<u32, String>,
    pending: Option<PendingModeChange>,
    generation: u64,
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
        self.backend.restore(&p.device_name, &p.previous)?;
        let restored = p.previous.option();
        self.pending = None;
        Ok(Some(restored))
    }

    fn restore_all(&mut self, exiting: bool) -> Result<()> {
        let mut result = Ok(());
        self.originals.retain(|name, mode| {
            let restored = if exiting {
                self.backend.restore_on_exit(name, mode)
            } else {
                self.backend.restore(name, mode)
            };
            if let Err(e) = restored {
                result = Err(e);
                true
            } else {
                false
            }
        });
        self.devices
            .retain(|_, name| self.originals.contains_key(name));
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

    pub fn list(&self, name: &str) -> Result<(DisplayModeOption, Vec<DisplayModeOption>)> {
        self.lock().backend.list(name)
    }

    fn with_backend(backend: impl Backend + 'static, timeout: Duration) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                backend: Box::new(backend),
                originals: HashMap::new(),
                devices: HashMap::new(),
                pending: None,
                generation: 0,
            })),
            timeout,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn original(&self, device_name: &str) -> Option<DisplayModeOption> {
        self.lock()
            .originals
            .get(device_name)
            .map(SavedDisplayMode::option)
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
        let mut s = self.lock();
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
                            delay = Duration::from_millis(500);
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
                        .is_some_and(|orig| current.as_ref() != Some(&orig.option()));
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
        let previous = s.backend.apply(device_name, &target)?;
        s.originals.entry(device_name.into()).or_insert(previous);
        s.devices.insert(monitor_id, device_name.into());
        s.generation = gen;
        s.pending = Some(PendingModeChange {
            request_id: request_id.into(),
            monitor_id,
            device_name: device_name.into(),
            previous,
            applied: target,
            gen,
            deadline: Instant::now() + self.timeout,
            _cancel: cancel,
        });
        Ok(gen)
    }

    pub fn confirm(&self, request_id: &str, monitor_id: u32) -> Result<DisplayModeOption> {
        let mut s = self.lock();
        let p = s.matching(request_id, monitor_id)?;
        if Instant::now() >= p.deadline {
            return Err(DisplayModeError::ConfirmTimeout);
        }
        let current = p.applied.clone();
        s.pending = None;
        Ok(current)
    }

    pub fn revert(
        &self,
        request_id: &str,
        monitor_id: u32,
        restore_original: bool,
    ) -> Result<DisplayModeOption> {
        let mut s = self.lock();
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
        let original = *s
            .originals
            .get(&name)
            .ok_or(DisplayModeError::UnknownMonitor)?;
        s.backend.restore(&name, &original)?;
        s.originals.remove(&name);
        s.devices.retain(|_, device| device != &name);
        s.pending = None;
        Ok(original.option())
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
struct Fake(Arc<Mutex<HashMap<String, DisplayModeOption>>>);

impl Fake {
    fn get(&self, name: &str) -> DisplayModeOption {
        self.0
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
        let old = self.0.lock().unwrap().insert(name.into(), target.clone());
        Ok(saved(old.unwrap_or_else(|| mode(1920))))
    }
    fn restore(&self, name: &str, m: &SavedDisplayMode) -> Result<()> {
        self.0.lock().unwrap().insert(name.into(), m.option());
        Ok(())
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
    fn deferred_restore_runs_once_before_the_next_session() {
        let mut queue = vec![("A".to_owned(), saved(mode(1920)))];
        assert_eq!(
            drain_original(&mut queue, "a", |_| Err(DisplayModeError::SecureDesktop)),
            Err(DisplayModeError::SecureDesktop)
        );
        assert_eq!(queue.len(), 1);
        let fake = Fake::default();
        drain_original(&mut queue, "a", |m| fake.restore("a", m)).unwrap();
        let previous = fake.apply("a", &mode(1280)).unwrap();
        assert_eq!(previous.option(), mode(1920));
        drain_original(&mut queue, "A", |_| panic!("stale retry")).unwrap();
        assert_eq!(fake.get("a"), mode(1280));
    }

    #[test]
    fn removed_device_cannot_block_later_changes_after_timeout() {
        struct Removed;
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
        }
        let s = DisplayModeSession::with_backend(Removed, Duration::from_millis(10));
        let (tx, rx) = mpsc::channel();
        s.set("one", 0, "a", mode(1280), move |m| tx.send(m).unwrap())
            .unwrap();
        assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            WireMessage::DisplayModeResult{ok:false,reverted:false,code:Some(reason),..} if reason=="applyFailed"));
        assert!(s.set("two", 1, "b", mode(1600), |_| {}).is_ok());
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
