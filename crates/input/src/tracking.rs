use super::{edge_snap::EdgeSnap, win32, InputError, InputEvent, MouseButtonKind, ReleaseScope};
use std::{
    collections::HashSet,
    ops::Deref,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard, OnceLock,
    },
};
use tailnet_desk_protocol::{is_forbidden_key_chord, KeyChordStep};

/// Stack-resident sequence of 0..=2 items for per-event input translation
/// without heap allocation on every pointer/key message.
pub(super) enum SmallPair<T> {
    Empty,
    One([T; 1]),
    Two([T; 2]),
}

impl<T> SmallPair<T> {
    pub(super) fn push(&mut self, item: T) {
        *self = match std::mem::replace(self, Self::Empty) {
            Self::Empty => Self::One([item]),
            Self::One([first]) => Self::Two([first, item]),
            Self::Two(pair) => {
                debug_assert!(false, "SmallPair capacity (2) exceeded");
                Self::Two(pair)
            }
        };
    }

    pub(super) fn as_slice(&self) -> &[T] {
        match self {
            Self::Empty => &[],
            Self::One(one) => one,
            Self::Two(two) => two,
        }
    }
}

impl<T> Deref for SmallPair<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        self.as_slice()
    }
}

pub(super) struct SmallPairIter<T> {
    items: [Option<T>; 2],
    index: usize,
}

impl<T> Iterator for SmallPairIter<T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        while self.index < 2 {
            let i = self.index;
            self.index += 1;
            if let Some(item) = self.items[i].take() {
                return Some(item);
            }
        }
        None
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.items[self.index..].iter().flatten().count();
        (remaining, Some(remaining))
    }
}

impl<T> ExactSizeIterator for SmallPairIter<T> {}

impl<T> IntoIterator for SmallPair<T> {
    type Item = T;
    type IntoIter = SmallPairIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        let items = match self {
            Self::Empty => [None, None],
            Self::One([a]) => [Some(a), None],
            Self::Two([a, b]) => [Some(a), Some(b)],
        };
        SmallPairIter { items, index: 0 }
    }
}

impl<'a, T> IntoIterator for &'a SmallPair<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.as_slice().iter()
    }
}

// A UTF-16 unit can be outstanding independently of the other unit of a scalar.
// Keep the scalar and unit index so different characters sharing a high surrogate
// never release one another.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Held {
    Scan(u16, bool),
    Unicode(char, u8),
    Toggle(u16),
    Button(MouseButtonKind),
}

impl Held {
    const LEFT_SHIFT: Self = Self::Scan(0x2a, false);
    const RIGHT_SHIFT: Self = Self::Scan(0x36, false);

    fn scan(scancode: u16, extended: bool) -> Self {
        // Both Set 1 Shift keys are unprefixed. Canonicalize before tracking so a
        // mismatched E0 hint on DOWN, UP or a retry cannot split one physical key.
        Self::Scan(scancode, extended && !matches!(scancode, 0x2a | 0x36))
    }

    // Keep the two source keys distinct until the host input boundary. Windows
    // may report injected right Shift as extended, and E036 has no Korean VK.
    pub(super) fn host_key(self) -> Self {
        match self {
            Self::RIGHT_SHIFT => Self::LEFT_SHIFT,
            _ => self,
        }
    }

    fn chord_key(step: &KeyChordStep) -> Result<Self, InputError> {
        // Pause shares its scan code with Num Lock, and the IME keys may have none.
        // Such a transition in a chord already has an explicit matching UP.
        if let Some(vk @ (0x13 | 0x15 | 0x19)) = step.virtual_key {
            return Ok(Self::Toggle(vk));
        }
        // Set 1 carries the E0 prefix separately. Restrict to the viewer's physical key table.
        let registered = if step.extended {
            matches!(step.scancode, 0x10 | 0x19 | 0x1c | 0x1d | 0x20 | 0x22 | 0x24 |
                0x2e | 0x30 | 0x35 | 0x37 | 0x38 | 0x47..=0x49 | 0x4b | 0x4d |
                0x4f..=0x53 | 0x5b..=0x5d)
        } else {
            matches!(step.scancode, 0x01..=0x53 | 0x56..=0x58 | 0x70..=0x73 | 0x79 | 0x7b | 0x7d)
        };
        if !registered {
            return Err(InputError::Win32("Invalid chord scan code".into()));
        }
        Ok(Self::scan(step.scancode, step.extended))
    }

    fn is_modifier(self) -> bool {
        matches!(
            self,
            Self::Scan(0x1d | 0x38, _)
                | Self::Scan(0x2a | 0x36, false)
                | Self::Scan(0x5b | 0x5c, true)
        )
    }

    fn order(self) -> (u8, u32, u8) {
        match self {
            Self::Scan(scan, ext) => {
                let group = match scan {
                    0x2a | 0x36 => 2,
                    0x1d | 0xe01d => 3,
                    0x38 | 0xe038 => 4,
                    0x5b | 0x5c | 0xe05b | 0xe05c => 5,
                    _ => 0,
                };
                (group, scan.into(), u8::from(ext))
            }
            Self::Unicode(ch, index) => (0, 0x10000 + u32::from(ch), index),
            Self::Toggle(vk) => (0, 0x120000 + u32::from(vk), 0),
            Self::Button(button) => (1, button as u32, 0),
        }
    }

    pub(super) fn event(self, pressed: bool) -> InputEvent {
        match self {
            Self::Scan(scancode, extended) => InputEvent::Key {
                scancode,
                extended,
                pressed,
                virtual_key: None,
            },
            Self::Unicode(ch, _) => InputEvent::UnicodeChar { ch, pressed },
            Self::Toggle(vk) => InputEvent::Key {
                scancode: 0,
                extended: false,
                pressed,
                virtual_key: Some(vk),
            },
            Self::Button(button) => InputEvent::MouseButton {
                button,
                pressed,
                suppress_edge_snap: false,
            },
        }
    }
}

/// Validated physical transitions, in wire order, shared by both injectors.
pub(super) fn chord_changes(steps: &[KeyChordStep]) -> Result<Vec<(Held, bool)>, InputError> {
    if is_forbidden_key_chord(steps) {
        return Err(InputError::Win32("Forbidden key chord".into()));
    }
    let half = steps.len() / 2;
    let mut changes = Vec::with_capacity(steps.len());
    // The protocol verifies length, distinct keys, reverse matching UPs and forbidden combinations.
    for (index, step) in steps[..half].iter().enumerate() {
        let key = Held::chord_key(step)?.host_key();
        if changes.contains(&(key, true))
            || key.is_modifier() != (index + 1 < half)
            || (half == 1 && !matches!(key, Held::Toggle(_)))
        {
            return Err(InputError::Win32("Invalid chord press sequence".into()));
        }
        changes.push((key, true));
    }
    for i in (0..half).rev() {
        changes.push((changes[i].0, false));
    }
    Ok(changes)
}

// Standalone public trackers have no queue at the time of the first DOWN.
// Compare that DOWN against the destination queue's last transition, even if
// the caller reused an epoch number. Other queues' transitions do not veto it.
static TRANSITION_SERIAL: AtomicU64 = AtomicU64::new(0);
const MAX_PHYSICAL: usize = 128;
const MAX_UNICODE: usize = 16;

#[derive(Debug, Default)]
pub struct ModifierTracker {
    held: HashSet<Held>,
    pub(super) edge_snap: EdgeSnap,
    // The held inputs that were pressed on Winlogon. All others are released on Default only.
    on_winlogon: HashSet<Held>,
    // submit_with_policy records only the prefix accepted by SendInput.
    pub(super) recorded_down: bool,
    // A distinct allocation also prevents an old injector from surviving an epoch reset.
    owner: Option<Arc<ReleaseScope>>,
    first_down_serial: u64,
}

impl ModifierTracker {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn record_key(&mut self, scancode: u16, extended: bool, pressed: bool) {
        self.record(Held::scan(scancode, extended), pressed);
    }

    pub fn record_mouse_button(&mut self, button: MouseButtonKind, pressed: bool) {
        self.record(Held::Button(button), pressed);
    }

    pub fn has_pressed_inputs(&self) -> bool {
        !self.held.is_empty()
    }
    pub fn pressed_key_count(&self) -> usize {
        self.held
            .iter()
            .filter(|key| !matches!(key, Held::Button(_)))
            .count()
    }

    fn can_press(&self, key: Held) -> bool {
        if matches!(key, Held::Scan(0, _)) {
            return false;
        }
        if self.held.contains(&key) {
            return true;
        }
        if let Held::Unicode(ch, _) = key {
            // A partially released surrogate pair can have only its low unit left.
            self.held.contains(&Held::Unicode(ch, 0))
                || self.held.contains(&Held::Unicode(ch, 1))
                || self
                    .held
                    .iter()
                    .filter(|unit| match unit {
                        Held::Unicode(_, 0) => true,
                        Held::Unicode(c, _) => !self.held.contains(&Held::Unicode(*c, 0)),
                        _ => false,
                    })
                    .count()
                    < MAX_UNICODE
        } else {
            self.held.len() < MAX_PHYSICAL
                || self
                    .held
                    .iter()
                    .filter(|unit| !matches!(unit, Held::Unicode(..)))
                    .count()
                    < MAX_PHYSICAL
        }
    }

    // Validate before native submission so every accepted DOWN remains releasable.
    pub(super) fn validate(&self, event: &InputEvent) -> Result<(), InputError> {
        let down = match *event {
            InputEvent::Key {
                virtual_key: Some(vk @ (0x13 | 0x15 | 0x19)),
                pressed,
                ..
            } => pressed.then_some(Held::Toggle(vk)),
            InputEvent::Key { scancode: 0, .. } => {
                return Err(InputError::Win32("Invalid scan code".into()))
            }
            InputEvent::Key {
                scancode,
                extended,
                pressed: true,
                ..
            } => Some(Held::scan(scancode, extended)),
            InputEvent::MouseButton {
                button,
                pressed: true,
                ..
            } => Some(Held::Button(button)),
            InputEvent::UnicodeChar { ch, pressed: true } => Some(Held::Unicode(ch, 0)),
            _ => None,
        };
        if down.is_some_and(|key| !self.can_press(key)) {
            return Err(InputError::Win32("Too many held inputs".into()));
        }
        Ok(())
    }

    /// Whether these transitions may be sent on Winlogon. A key-up belongs to the desktop
    /// where the key was pressed, so one that was pressed on Default never goes there.
    /// The other way round is fine: Default is always allowed, and a key that was pressed
    /// on Winlogon must not stay down after that desktop is gone.
    pub(super) fn may_reach_winlogon(&self, changes: &[(Held, bool)]) -> bool {
        changes.iter().all(|&(key, pressed)| {
            self.on_winlogon.contains(&key)
                || (!self.held.contains(&key) && (pressed || changes.contains(&(key, true))))
        })
    }

    pub(super) fn record_on(&mut self, key: Held, pressed: bool, winlogon: bool) {
        self.record(key, pressed);
        if winlogon && self.held.contains(&key) {
            self.on_winlogon.insert(key);
        }
    }

    fn forget_held(&mut self) {
        self.edge_snap = EdgeSnap::default();
        self.held.clear();
        self.on_winlogon.clear();
    }

    /// Hands one input over to `self`. If either side was pressed on Default, it stays there.
    fn adopt(&mut self, key: Held, winlogon: bool) {
        let new = self.held.insert(key);
        if !winlogon {
            self.on_winlogon.remove(&key);
        } else if new {
            self.on_winlogon.insert(key);
        }
    }

    pub(super) fn record(&mut self, key: Held, pressed: bool) {
        self.on_winlogon.remove(&key);
        if pressed {
            // Standalone trackers may be fed directly without an injector.
            if !self.can_press(key) {
                return;
            }
            self.recorded_down = true;
            if self.owner.is_none() && self.held.is_empty() {
                self.first_down_serial = TRANSITION_SERIAL.load(Ordering::SeqCst);
            }
            self.held.insert(key);
        } else {
            self.remove_held(key);
        }
    }

    fn remove_held(&mut self, key: Held) -> bool {
        if key == Held::Button(MouseButtonKind::Left) {
            self.edge_snap = EdgeSnap::default();
        }
        self.held.remove(&key)
    }

    pub(super) fn holds(&self, key: Held) -> bool {
        self.held.contains(&key)
    }

    fn other_shift_held(&self, key: Held) -> bool {
        match key {
            Held::LEFT_SHIFT => self.held.contains(&Held::RIGHT_SHIFT),
            Held::RIGHT_SHIFT => self.held.contains(&Held::LEFT_SHIFT),
            _ => false,
        }
    }

    /// Only the first DOWN and last UP change the single host Shift key.
    /// Commit those two transitions after successful native submission.
    pub(super) fn coalesce_shift(
        &mut self,
        key: Held,
        pressed: bool,
        allow_secure_desktop: bool,
    ) -> Result<bool, InputError> {
        if !matches!(key, Held::LEFT_SHIFT | Held::RIGHT_SHIFT) {
            return Ok(false);
        }
        if self.held.contains(&key) == pressed {
            return Ok(true);
        }
        if self.other_shift_held(key) {
            // This transition skips SendInput but changes which key can release
            // the host Shift. Apply the same desktop check before committing it.
            // Nothing is sent, so the host key stays where the first side pressed it.
            let winlogon = [Held::LEFT_SHIFT, Held::RIGHT_SHIFT]
                .iter()
                .any(|side| self.on_winlogon.contains(side));
            win32::require_active_desktop(allow_secure_desktop && winlogon)?;
            self.record_on(key, pressed, winlogon);
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn prepare_chord(&mut self, count: usize) -> Result<(), InputError> {
        if self.has_pressed_inputs() {
            return Err(InputError::Win32("Input already held".into()));
        }
        self.held.reserve(count / 2);
        Ok(())
    }

    /// Apply only the inserted prefix. A balanced chord has unique DOWNs, so
    /// walking these backwards yields the exact remaining compensation order.
    pub(super) fn record_chord_prefix(
        &mut self,
        inserted: &[(Held, bool)],
        releases: &mut Vec<Held>,
    ) {
        for &(key, pressed) in inserted {
            self.record(key, pressed);
        }
        for &(key, pressed) in inserted.iter().rev() {
            if pressed && self.held.remove(&key) {
                releases.push(key);
            }
        }
    }

    pub(super) fn changes(&self, event: &InputEvent) -> SmallPair<(Held, bool)> {
        match *event {
            InputEvent::Key {
                virtual_key: Some(vk @ (0x13 | 0x15 | 0x19)),
                pressed,
                ..
            } => {
                let key = Held::Toggle(vk);
                if pressed {
                    SmallPair::Two([(key, true), (key, false)])
                } else if self.held.contains(&key) {
                    SmallPair::One([(key, false)])
                } else {
                    SmallPair::Empty
                }
            }
            InputEvent::Key {
                scancode,
                extended,
                pressed,
                ..
            } => SmallPair::One([(Held::scan(scancode, extended), pressed)]),
            InputEvent::MouseButton {
                button, pressed, ..
            } => SmallPair::One([(Held::Button(button), pressed)]),
            InputEvent::UnicodeChar { ch, pressed } => {
                let mut out = SmallPair::Empty;
                for n in 0..ch.len_utf16() {
                    let key = Held::Unicode(ch, n as u8);
                    if pressed || self.held.contains(&key) {
                        out.push((key, pressed));
                    }
                }
                out
            }
            _ => SmallPair::Empty,
        }
    }

    fn ordered(&self) -> Vec<Held> {
        let mut keys: Vec<_> = self.held.iter().copied().collect();
        keys.sort_unstable_by_key(|key| key.order());
        keys
    }

    pub fn drain_release_events(&mut self) -> Vec<InputEvent> {
        let mut events: Vec<_> = self
            .ordered()
            .into_iter()
            .map(|key| key.event(false))
            .collect();
        // Mock/protocol events carry whole scalars; native retries use individual units below.
        events.dedup();
        self.forget_held();
        events
    }

    pub fn drain_into_queue(&mut self, queue: &PendingReleaseQueue) -> usize {
        // Pending UPs outlive gestures and must never acquire a settings override.
        self.edge_snap = EdgeSnap::default();
        let mut pending = queue.lock();
        if (self.owner.is_some() && !pending.owns(self))
            || (self.owner.is_none() && self.first_down_serial < pending.last_transition)
        {
            self.forget_held();
            return 0;
        }
        let before = pending.tracker.held.len();
        if !self.held.is_empty() {
            pending.uipi_only = false;
        }
        for key in self.held.drain() {
            let winlogon = self.on_winlogon.remove(&key);
            pending.tracker.adopt(key.host_key(), winlogon);
        }
        pending.tracker.held.len() - before
    }

    /// Transfer only the failed event's outstanding units. An unrelated key
    /// held during typing or a drag must stay with this injector.
    pub(super) fn defer_failed(
        &mut self,
        event: &InputEvent,
        queue: &PendingReleaseQueue,
        error: &InputError,
    ) {
        let mut pending = queue.lock();
        if !pending.owns(self) {
            self.forget_held();
            return;
        }
        let denied = (!pending.tracker.has_pressed_inputs() || pending.uipi_only)
            && error.send_access_denied();
        for (key, _) in self.changes(event) {
            let winlogon = self.on_winlogon.remove(&key);
            if self.remove_held(key) && !self.other_shift_held(key) {
                pending.tracker.adopt(key.host_key(), winlogon);
                pending.uipi_only = denied;
            }
        }
    }
}

struct Pending {
    epoch: u64,
    last_transition: u64,
    owner: Option<Arc<ReleaseScope>>,
    tracker: ModifierTracker,
    // Chord compensation precedes ordinary, deterministically sorted cleanup.
    chord_ups: Vec<Held>,
    allow_secure_desktop: bool,
    process_default: bool,
    uipi_only: bool,
    foreground_elevated: fn() -> bool,
}

impl Pending {
    fn new(epoch: u64) -> Self {
        Self::new_with_policy(epoch, false, false)
    }

    fn new_with_policy(epoch: u64, allow_secure_desktop: bool, process_default: bool) -> Self {
        Self {
            epoch,
            last_transition: 0,
            owner: ReleaseScope::current(epoch).map(Arc::new),
            tracker: ModifierTracker::default(),
            chord_ups: Vec::new(),
            allow_secure_desktop: allow_secure_desktop && !process_default,
            process_default,
            uipi_only: false,
            foreground_elevated: super::is_foreground_elevated,
        }
    }

    fn owns(&self, tracker: &ModifierTracker) -> bool {
        self.owner
            .as_ref()
            .zip(tracker.owner.as_ref())
            .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
    }

    fn check_input(&self, tracker: &ModifierTracker) -> Result<(), InputError> {
        if !self.owns(tracker) {
            return Err(scope_error());
        }
        if self.tracker.has_pressed_inputs() {
            return Err(InputError::Win32("Previous input cleanup pending".into()));
        }
        Ok(())
    }
}

fn scope_error() -> InputError {
    InputError::Win32("Input release scope unavailable or changed".into())
}

/// Retain a clone across injector shutdown, and retry only in the original Windows session.
#[derive(Clone)]
pub struct PendingReleaseQueue(Arc<Mutex<Pending>>);

impl Default for PendingReleaseQueue {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Pending::new(0))))
    }
}

impl PendingReleaseQueue {
    #[cfg(test)]
    pub(super) fn simulated_process(foreground_elevated: fn() -> bool) -> Self {
        let mut pending = Pending::new_with_policy(0, false, true);
        pending.foreground_elevated = foreground_elevated;
        Self(Arc::new(Mutex::new(pending)))
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// A session helper process is scoped to a single interactive Windows session.
    /// Process-default queues remain strictly Default-desktop-only.
    pub fn for_process() -> Self {
        static QUEUE: OnceLock<PendingReleaseQueue> = OnceLock::new();
        QUEUE
            .get_or_init(|| {
                Self(Arc::new(Mutex::new(Pending::new_with_policy(
                    0, false, true,
                ))))
            })
            .clone()
    }

    pub(super) fn set_secure_desktop(&self, allow: bool) {
        let mut pending = self.lock();
        pending.allow_secure_desktop = allow && !pending.process_default;
    }

    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Release held inputs before advancing if the old desktop is still available.
    /// Old cleanup must never be replayed in the new desktop generation.
    pub fn set_desktop_epoch(&self, epoch: u64) {
        let mut pending = self.lock();
        if pending.epoch != epoch {
            Self::retire(&mut pending, epoch);
        }
    }

    /// Start a new session even when both desktop epochs are zero. A shared
    /// process queue must retain other injectors' pending releases.
    pub fn clear_for_new_session(&self) {
        let mut pending = self.lock();
        if !pending.process_default {
            Self::retire(&mut pending, 0);
        }
    }

    fn retire(pending: &mut Pending, epoch: u64) {
        *pending =
            Pending::new_with_policy(epoch, pending.allow_secure_desktop, pending.process_default);
        pending.last_transition = TRANSITION_SERIAL.fetch_add(1, Ordering::SeqCst) + 1;
    }

    pub(super) fn tracker(&self) -> ModifierTracker {
        ModifierTracker {
            owner: self.lock().owner.clone(),
            ..Default::default()
        }
    }

    pub(super) fn prepare_input(&self, tracker: &mut ModifierTracker) -> Result<(), InputError> {
        let mut pending = self.lock();
        if pending.owner.is_none() && !pending.tracker.has_pressed_inputs() {
            pending.owner = ReleaseScope::current(pending.epoch).map(Arc::new);
        }
        if !pending.owns(tracker) {
            tracker.forget_held();
            tracker.owner = pending.owner.clone();
        }
        pending.owner.as_ref().map(|_| ()).ok_or_else(scope_error)
    }

    pub(super) fn run_input(
        &self,
        tracker: &mut ModifierTracker,
        recovery: Option<&InputEvent>,
        submit: impl FnOnce(&mut ModifierTracker) -> Result<(), InputError>,
    ) -> Result<(), InputError> {
        let pending = self.lock();
        let can_recover = match recovery {
            Some(InputEvent::MouseMove { .. }) => true,
            Some(InputEvent::MouseButton { button, .. }) => {
                !pending.tracker.held.contains(&Held::Button(*button))
            }
            _ => false,
        };
        if can_recover && pending.uipi_only {
            if !pending.owns(tracker)
                || pending.owner.as_deref() != ReleaseScope::current(pending.epoch).as_ref()
            {
                return Err(scope_error());
            }
        } else {
            pending.check_input(tracker)?;
        }
        submit(tracker)
    }

    /// A host may keep routing focus moves and clicks while UIPI blocks cleanup.
    /// The injector still checks ownership, desktop policy and button ordering.
    pub fn allows_pointer_recovery(&self) -> bool {
        let pending = self.lock();
        pending.uipi_only && (pending.foreground_elevated)()
    }

    pub fn len(&self) -> usize {
        self.lock().tracker.held.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn retry_pending(&self) -> Result<usize, InputError> {
        self.retry_with(win32::send_input)
    }

    /// Never reaches a secure desktop, whatever the policy of this queue was.
    pub fn retry_on_default_desktop(&self) -> Result<usize, InputError> {
        self.retry_with(|inputs, _| win32::send_input(inputs, false))
    }

    /// Reject stale callers without consuming any newer generation's cleanup.
    pub fn retry_pending_for_epoch(&self, expected_epoch: u64) -> Result<usize, InputError> {
        self.retry_checked(
            Some(expected_epoch),
            None,
            win32::send_input,
            ReleaseScope::current,
        )
    }

    pub(super) fn already_queued_up(&self, event: &InputEvent) -> bool {
        if !matches!(
            event,
            InputEvent::Key { pressed: false, .. } | InputEvent::MouseButton { pressed: false, .. }
        ) {
            return false;
        }
        let pending = self.lock();
        pending
            .tracker
            .changes(event)
            .iter()
            .any(|(key, _)| pending.tracker.held.contains(&key.host_key()))
    }

    pub(super) fn run_chord(
        &self,
        tracker: &mut ModifierTracker,
        changes: &[(Held, bool)],
        allow_secure_desktop: bool,
        submit: impl FnOnce() -> Result<(), (usize, InputError)>,
    ) -> Result<(), InputError> {
        let mut pending = self.lock();
        pending.check_input(tracker)?;
        tracker.prepare_chord(changes.len())?;
        pending.uipi_only = false;
        pending.tracker.held.reserve(changes.len() / 2);
        pending.chord_ups.reserve(changes.len() / 2);
        let result = submit();
        let sent = result
            .as_ref()
            .err()
            .map_or(changes.len(), |(sent, _)| (*sent).min(changes.len()));
        let Pending {
            tracker: queued,
            chord_ups,
            ..
        } = &mut *pending;
        tracker.record_chord_prefix(&changes[..sent], chord_ups);
        let winlogon = allow_secure_desktop && super::scope::thread_on_winlogon();
        for &key in chord_ups.iter() {
            queued.adopt(key, winlogon);
        }
        result.map_err(|(_, error)| error)
    }

    pub(super) fn retry_with(&self, send: win32::Sender) -> Result<usize, InputError> {
        self.retry_checked(None, None, send, ReleaseScope::current)
    }

    pub(super) fn retry_for_tracker(
        &self,
        tracker: &ModifierTracker,
        send: win32::Sender,
    ) -> Result<usize, InputError> {
        self.retry_checked(None, Some(tracker), send, ReleaseScope::current)
    }

    fn retry_checked(
        &self,
        expected: Option<u64>,
        tracker: Option<&ModifierTracker>,
        send: win32::Sender,
        mut current: impl FnMut(u64) -> Option<ReleaseScope>,
    ) -> Result<usize, InputError> {
        let mut pending = self.lock();
        if expected.is_some_and(|epoch| epoch != pending.epoch) {
            return Err(scope_error());
        }
        // A delayed Drop of a retired injector must leave the new owner's UPs alone.
        if tracker.is_some_and(|t| !pending.owns(t)) || !pending.tracker.has_pressed_inputs() {
            return Ok(0);
        }
        let mut first_error = None;
        let mut denied_only = true;
        pending.uipi_only = false;
        let mut count = 0;
        // Serialize retries and remove only successfully inserted UPs. Try the rest
        // even if one fails, keeping every rejected transition in the owner's queue.
        let mut ordered = pending.tracker.ordered();
        if !pending.chord_ups.is_empty() {
            ordered.retain(|key| !pending.chord_ups.contains(key));
            ordered.splice(..0, pending.chord_ups.iter().copied());
        }
        for key in ordered {
            let scope = current(pending.epoch).ok_or_else(scope_error)?;
            if pending.owner.as_deref() != Some(&scope) {
                return Err(scope_error());
            }
            let secure =
                pending.allow_secure_desktop && pending.tracker.may_reach_winlogon(&[(key, false)]);
            match send(&[win32::native(key, false)], secure) {
                Ok(()) => {
                    pending.tracker.record(key, false);
                    pending.chord_ups.retain(|held| *held != key);
                    count += 1;
                }
                Err((_, error)) => {
                    denied_only &= error.send_access_denied();
                    first_error.get_or_insert(error);
                }
            }
        }
        pending.uipi_only = first_error.is_some() && denied_only;
        first_error.map_or(Ok(count), Err)
    }
}

#[cfg(test)]
mod scope_tests {
    use super::*;
    use crate::Win32InputInjector;

    #[test]
    fn standalone_tracker_cannot_relabel_held_inputs_after_epoch_change() {
        let queue = PendingReleaseQueue::new();
        let mut tracker = ModifierTracker::new();
        tracker.record_key(0x1d, false, true);
        queue.set_desktop_epoch(9);
        queue.set_desktop_epoch(0);
        tracker.record_key(0x1d, false, true);
        tracker.record_mouse_button(MouseButtonKind::Left, true);
        assert_eq!(tracker.drain_into_queue(&queue), 0);
        assert!(!tracker.has_pressed_inputs());
        assert!(queue.is_empty());
        tracker.record_key(0x1d, false, true);
        PendingReleaseQueue::new().set_desktop_epoch(1);
        assert_eq!(tracker.drain_into_queue(&queue), 1);
        assert_eq!(queue.retry_with(|_, _| Ok(())).unwrap(), 1);
    }

    #[test]
    fn identity_mismatch_or_query_failure_preserves_cleanup_without_delivery() {
        let queue = PendingReleaseQueue::new();
        queue.set_desktop_epoch(7);
        let mut tracker = queue.tracker();
        tracker.record_key(0x1d, false, true);
        tracker.drain_into_queue(&queue);
        let owner = *tracker.owner.as_deref().unwrap();
        for observed in [
            None,
            Some(ReleaseScope {
                windows_session_id: owner.windows_session_id ^ 1,
                ..owner
            }),
            Some(ReleaseScope {
                logon_luid: owner.logon_luid ^ 1,
                ..owner
            }),
            Some(ReleaseScope {
                desktop_epoch: 6,
                ..owner
            }),
        ] {
            assert!(queue
                .retry_checked(Some(7), None, |_, _| panic!("wrong owner"), |_| observed)
                .is_err());
            assert_eq!(queue.len(), 1);
        }
        assert!(queue
            .retry_checked(
                Some(6),
                None,
                |_, _| panic!("stale caller"),
                |_| Some(owner)
            )
            .is_err());
        assert_eq!(
            queue
                .retry_checked(Some(7), None, |_, _| Ok(()), |_| Some(owner))
                .unwrap(),
            1
        );
        assert_eq!(queue.retry_pending_for_epoch(7).unwrap(), 0);
        assert!(queue.retry_pending_for_epoch(6).is_err());
    }

    #[test]
    fn every_single_up_is_rechecked_even_during_a_retry_batch() {
        let queue = PendingReleaseQueue::new();
        let mut tracker = queue.tracker();
        tracker.record_key(0x1d, false, true);
        tracker.record_mouse_button(MouseButtonKind::Left, true);
        tracker.drain_into_queue(&queue);
        let mut identity = tracker.owner.as_deref().copied();
        assert!(queue
            .retry_checked(None, None, |_, _| Ok(()), |_| identity.take())
            .is_err());
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.retry_with(|_, _| Ok(())).unwrap(), 1);
    }

    #[test]
    fn epoch_change_retires_partial_chord_and_injector_without_touching_new_ups() {
        let queue = PendingReleaseQueue::new();
        let mut old = Win32InputInjector::with_release_queue(queue.clone());
        old.send = |_, _| panic!("retired injector sent an UP");
        old.tracker.record_key(0x1d, false, true);
        let mut chord = queue.tracker();
        let key = Held::Toggle(0x15);
        let changes = [(key, true), (key, false)];
        assert!(queue
            .run_chord(&mut chord, &changes, false, || Err((1, scope_error())))
            .is_err());
        queue.clone().set_desktop_epoch(0);
        assert_eq!(queue.len(), 1);
        queue.set_desktop_epoch(1);
        assert!(queue.is_empty());
        assert!(queue.lock().chord_ups.is_empty());
        queue.set_desktop_epoch(0);
        let mut current = queue.tracker();
        current.record_mouse_button(MouseButtonKind::Left, true);
        current.drain_into_queue(&queue);
        drop(old);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.retry_with(|_, _| Ok(())).unwrap(), 1);
    }

    #[test]
    fn epoch_barrier_during_submission_invalidates_the_owner() {
        let queue = PendingReleaseQueue::new();
        let mut tracker = queue.tracker();
        tracker.record_key(0x1d, false, true);
        queue.set_desktop_epoch(2);
        assert!(queue
            .run_input(&mut tracker, None, |_| panic!("stale submission"))
            .is_err());
        assert_eq!(tracker.drain_into_queue(&queue), 0);
        queue.prepare_input(&mut tracker).unwrap();
        assert!(!tracker.has_pressed_inputs());
        queue.run_input(&mut tracker, None, |_| Ok(())).unwrap();
    }

    #[test]
    fn small_pair_preserves_order_and_iteration_without_heap_alloc() {
        let empty: SmallPair<u8> = SmallPair::Empty;
        assert!(empty.is_empty());
        assert!(empty.as_slice().is_empty());
        assert_eq!(empty.into_iter().len(), 0);

        let mut pair = SmallPair::Empty;
        pair.push(10u8);
        assert_eq!(&*pair, &[10]);
        assert_eq!(pair.iter().copied().collect::<Vec<_>>(), vec![10]);

        pair.push(20u8);
        assert_eq!(&*pair, &[10, 20]);
        let borrowed: Vec<u8> = (&pair).into_iter().copied().collect();
        assert_eq!(borrowed, vec![10, 20]);
        let mut iter = pair.into_iter();
        assert_eq!(iter.len(), 2);
        assert_eq!(iter.next(), Some(10));
        assert_eq!(iter.len(), 1);
        assert_eq!(iter.next(), Some(20));
        assert_eq!(iter.len(), 0);
        assert_eq!(iter.next(), None);
    }
}
