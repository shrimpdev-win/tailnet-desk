//! Keeps a privacy cover on the real screens. Both hosts use this: the app and the service.
//!
//! A cover ends in one step under the lock of its `Watch`, see `finish`: from then on it is
//! off for everyone, both sides are told, and nothing calls it on again. Its windows are told
//! to close, and nobody waits for that except the next cover. Whoever ends a cover goes
//! through that step.
//!
//! A host that forbids a cover first changes its own state and then calls `end`, which also
//! cancels the requests that were received before. So a request asks the host only once.
//!
//! The locks of the host and the one of `CurtainInner` are never held together. The one of the
//! watch can be taken under each of them, and nothing is taken under it.
use crate::{
    display::active_screens,
    gdi::{guarded, require_default},
    release_thread_desktop, CloseRequest, CurtainDismissal, CurtainError, HostPrivacyCurtain,
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, MutexGuard, TryLockError, Weak,
    },
    thread,
    time::{Duration, Instant},
};
use tailnet_desk_protocol::MonitorInfo;

/// The windows, and what they were made for. Whoever changes them holds this, and no lock of
/// the host.
pub struct CurtainInner {
    pub curtain: HostPrivacyCurtain,
    /// The screens that the windows were made for, and how often that was done.
    covered: Vec<MonitorInfo>,
    covers: u64,
}

impl CurtainInner {
    pub fn new(curtain: HostPrivacyCurtain) -> Self {
        Self {
            curtain,
            covered: vec![],
            covers: 0,
        }
    }

    pub fn set_covered(&mut self, monitors: Vec<MonitorInfo>) {
        self.covered = monitors;
        self.covers += 1;
    }
}

/// Whether both lists have the same places and sizes, whatever the names and numbers.
pub fn same_screens(a: &[MonitorInfo], b: &[MonitorInfo]) -> bool {
    let places = |monitors: &[MonitorInfo]| {
        let mut places: Vec<_> = monitors
            .iter()
            .map(|m| (m.origin_x, m.origin_y, m.width, m.height))
            .collect();
        places.sort_unstable();
        places
    };
    places(a) == places(b)
}

/// What is known about the cover that is being made or on. There is one watch for each cover.
#[derive(Default)]
pub struct Watch {
    number: u64,
    /// Start of the last look at the real screens that found exactly the covered ones.
    /// `None` as soon as the cover has ended, although its windows can still be up.
    seen: Option<Instant>,
    /// Why it ended, for a request that was on its way.
    why: Option<String>,
    /// Closes the windows of this cover, which do not have to exist yet. `None` once it has
    /// ended, so that a late end never reaches the windows of the next one.
    windows: Option<CloseRequest>,
}

impl Watch {
    /// The watch of a cover that has no windows yet.
    pub fn begin(&mut self, windows: CloseRequest) {
        self.restart(None);
        self.windows = Some(windows);
    }

    /// Ends the watch before this one. The windows stay the same.
    pub fn restart(&mut self, seen: Option<Instant>) -> u64 {
        self.number += 1;
        self.seen = seen;
        self.why = None;
        self.number
    }

    fn fresh(&self, limit: Duration) -> bool {
        self.seen.is_some_and(|seen| seen.elapsed() < limit)
    }
}

type ReadScreens = dyn Fn() -> Option<Vec<MonitorInfo>> + Send + Sync;
type CoverScreens =
    dyn Fn(&mut HostPrivacyCurtain, &[MonitorInfo]) -> Result<(), CurtainError> + Send + Sync;

/// How the real screens are compared with the covered ones. Tests use their own.
pub struct Screens {
    pub read: Arc<ReadScreens>,
    pub cover: Arc<CoverScreens>,
    /// From the start of one comparison to the next.
    pub every: Duration,
    /// The same after one that did not succeed.
    pub retry: Duration,
    /// A cover counts as off when no comparison has succeeded for this long.
    pub limit: Duration,
}

impl Default for Screens {
    fn default() -> Self {
        Self {
            read: Arc::new(live_screens),
            cover: Arc::new(HostPrivacyCurtain::update_monitors),
            every: Duration::from_millis(500),
            retry: Duration::from_millis(150),
            limit: Duration::from_secs(1),
        }
    }
}

/// The parts of a controller that the watch works on.
pub struct CoverParts<'a> {
    pub inner: &'a Mutex<CurtainInner>,
    /// Only ever held for a moment, also by those who hold locks of the session. Nothing
    /// that can take another lock or call Windows may run under it.
    pub watch: &'a Mutex<Watch>,
    pub screens: &'a Screens,
    /// `HostPrivacyCurtain::active_flag()`: the windows are up. That alone does not make a
    /// cover, see `active()`.
    pub windows: &'a AtomicBool,
    /// Goes up under the lock of the watch when a cover is ended by anything but a request or
    /// a failed one. That cancels the requests that are on their way as well.
    pub revoke_gen: &'a AtomicU64,
}

/// A controller of a cover. It decides who may have one and tells both sides about it.
pub trait WatchedCover: Send + Sync + Sized + 'static {
    fn parts(&self) -> CoverParts<'_>;
    /// Tells both sides that the cover is off. Called under the lock of the watch, so that
    /// this cannot arrive after the news of a newer cover. It must not lock.
    fn tell_off(&self, reason: Option<&str>);
    /// What both sides are told about a failure. Never called under the lock of the watch.
    fn reason(&self, why: CurtainError) -> String {
        why.to_string()
    }

    /// A cover counts as on only while the real screens were the covered ones a short
    /// time ago. Nobody has to notice that for the answer to be right.
    fn active(&self) -> bool {
        self.while_known(|on| on)
    }

    /// The same answer, which cannot change before `tell` returns. It must not lock.
    fn while_known<T>(&self, tell: impl FnOnce(bool) -> T) -> T {
        let watch = self.watch();
        tell(self.windows_up() && watch.fresh(self.parts().screens.limit))
    }

    fn windows_up(&self) -> bool {
        self.parts().windows.load(Ordering::Acquire)
    }

    fn watch(&self) -> MutexGuard<'_, Watch> {
        self.parts().watch.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The generation of a request. The loop that reads the messages takes it as soon as one
    /// is complete, and hands it on with the request: `end` cancels it from then on.
    fn asked(&self) -> u64 {
        self.parts().revoke_gen.load(Ordering::Acquire)
    }

    /// Runs `act` in one step with finding that a request was not cancelled.
    fn unless_cancelled<T>(&self, asked: u64, act: impl FnOnce(&mut Watch) -> T) -> Option<T> {
        let mut watch = self.watch();
        (self.asked() == asked).then(|| act(&mut watch))
    }

    /// Ends the cover and cancels the requests that are on their way. Never waits, so that a
    /// host can call it right where it changes its own state. `always` tells even if there
    /// was no cover.
    fn end(&self, reason: Option<&str>, always: bool) {
        finish(self, reason, always, true, |_| true);
    }

    /// Ends the cover because the viewer asked for that, unless something else has ended it
    /// since then: a cover that is on now is a newer one.
    fn turn_off(&self, asked: u64) {
        // Told in any case, so that nobody keeps the reason of an earlier end.
        finish(self, None, true, false, |_| self.asked() == asked);
    }

    /// Makes the cover, or fits the one that is on. If that fails there is no cover, and the
    /// error says why. The host has allowed it after the request was received. `screens`
    /// gives nothing while the sizes are not certain.
    fn turn_on(
        self: &Arc<Self>,
        inner: &mut CurtainInner,
        asked: u64,
        screens: impl Fn() -> Option<Vec<MonitorInfo>>,
    ) -> Result<(), String> {
        // Only the request is cancelled. A cover that is on is newer.
        let cancelled = || {
            let why = self.watch().why.clone();
            Err(why.unwrap_or_else(|| self.reason(CurtainError::ApplyFailed)))
        };
        let on = |watch: &mut Watch| watch.seen.is_some() && self.windows_up();
        let Some(on) = self.unless_cancelled(asked, on) else {
            return cancelled();
        };
        let mut new = None;
        if !on {
            // Windows of a cover that has ended are never used again.
            if !inner.curtain.close_old() {
                // Someone can have cancelled the request during the wait, which is then why.
                let reason = self.reason(CurtainError::ApplyFailed);
                let failed = self.unless_cancelled(asked, |_| Err(reason));
                return failed.unwrap_or_else(cancelled);
            }
            let windows = CloseRequest::default();
            let begin = |watch: &mut Watch| watch.begin(windows.clone());
            if self.unless_cancelled(asked, begin).is_none() {
                return cancelled();
            }
            new = Some(windows);
        }
        let Err(failure) = make(self, inner, asked, new, screens) else {
            return Ok(());
        };
        let reason = failed(&**self, inner, failure);
        let why = self.watch().why.clone().unwrap_or(reason);
        finish(&**self, Some(&why), false, false, |_| true);
        Err(why)
    }

    /// Watches the cover that has just been made until it is off or replaced. It does not
    /// depend on the capture, which can be paused or reopening. Reading the screens can
    /// hang, so the limit has a thread of its own. Returns whether the cover is on. It is
    /// not if something ended it since the request.
    fn start_watch(self: &Arc<Self>, asked: u64, seen: Instant) -> bool {
        let number = self.unless_cancelled(asked, |watch| {
            // Windows that have been told to close can still be up.
            let on = watch.windows.is_some() && self.windows_up();
            on.then(|| watch.restart(Some(seen)))
        });
        let Some(number) = number.flatten() else {
            return false;
        };
        let cover = Arc::downgrade(self);
        let limit = thread::Builder::new()
            .name("td-curtain-limit".into())
            .spawn(move || keep_limit(&cover, number));
        let cover = Arc::downgrade(self);
        let screens = thread::Builder::new()
            .name("td-curtain-screens".into())
            .spawn(move || follow_screens(&cover, number));
        limit.is_ok() && screens.is_ok() && self.active()
    }
}

/// The step that ends a cover, if `now` says so. It tells once: whoever comes later finds that
/// it has ended. `cancel` does the same to the requests that are on their way.
fn finish(
    cover: &impl WatchedCover,
    reason: Option<&str>,
    always: bool,
    cancel: bool,
    now: impl FnOnce(&Watch) -> bool,
) -> bool {
    let windows = {
        let mut watch = cover.watch();
        if !now(&watch) {
            return false;
        }
        if cancel {
            cover.parts().revoke_gen.fetch_add(1, Ordering::AcqRel);
        }
        if reason.is_some() {
            watch.why = reason.map(str::to_owned);
        }
        if watch.seen.take().is_some() || always {
            cover.tell_off(reason);
        }
        watch.windows.take().inspect(CloseRequest::mark)
    };
    if let Some(windows) = windows {
        windows.wake();
    }
    true
}

/// The windows have closed by themselves and tell so on their own thread. No newer cover can
/// be hit: `close_old` waits for this before one is made.
fn dismissed(cover: &impl WatchedCover, why: CurtainDismissal) {
    let reason = match why {
        CurtainDismissal::LocalEscape => "localEscape",
        CurtainDismissal::SecureDesktop => "secureDesktop",
        CurtainDismissal::ApplyFailed => "applyFailed",
    };
    cover.end(Some(reason), false);
}

/// What to tell about windows that could not be made or fitted. If they closed by themselves,
/// they have told the real reason afterwards.
fn failed(cover: &impl WatchedCover, inner: &mut CurtainInner, why: CurtainError) -> String {
    if !inner.curtain.is_active() {
        inner.curtain.close_old();
    }
    cover.reason(why)
}

/// `new` belongs to the windows of a new cover. Without it only those that are up are fitted:
/// if they are gone by now, so is the cover.
fn make<C: WatchedCover>(
    cover: &Arc<C>,
    inner: &mut CurtainInner,
    asked: u64,
    new: Option<CloseRequest>,
    screens: impl Fn() -> Option<Vec<MonitorInfo>>,
) -> Result<(), CurtainError> {
    let (monitors, seen) = cover_all(screens, |monitors| {
        let Some(windows) = new else {
            return inner.curtain.update_monitors(monitors);
        };
        let cover = Arc::downgrade(cover);
        let dismissed = move |why| {
            if let Some(cover) = cover.upgrade() {
                dismissed(&*cover, why);
            }
        };
        inner
            .curtain
            .enable_with_reason(monitors, windows, dismissed)
    })?;
    inner.set_covered(monitors);
    if cover.start_watch(asked, seen) {
        Ok(())
    } else {
        Err(CurtainError::ApplyFailed)
    }
}

// `None` once that cover has ended or was replaced.
fn watched<C: WatchedCover>(cover: &Weak<C>, number: u64) -> Option<Arc<C>> {
    cover.upgrade().filter(|c| {
        let watch = c.watch();
        c.windows_up() && watch.number == number && watch.seen.is_some()
    })
}

fn keep_limit<C: WatchedCover>(cover: &Weak<C>, number: u64) {
    while let Some(this) = watched(cover, number) {
        let Some(left) = lapse(&*this, number) else {
            return;
        };
        drop(this);
        thread::sleep(left);
    }
}

/// Ends the cover when nobody knows any more whether every screen is covered. Returns the
/// time that is left until then, or `None` when there is nothing more to watch.
fn lapse(cover: &impl WatchedCover, number: u64) -> Option<Duration> {
    let limit = cover.parts().screens.limit;
    let left = |watch: &Watch| {
        let seen = watch.seen.filter(|_| watch.number == number)?;
        Some(limit.saturating_sub(seen.elapsed()))
    };
    let first = left(&cover.watch())?;
    if !first.is_zero() {
        return Some(first);
    }
    // It counts as off already, so there is time to ask for the reason.
    let reason = cover.reason(CurtainError::ApplyFailed);
    // A comparison counts either before this or never, and the cover after this one is not hit.
    let over = |watch: &Watch| left(watch).is_some_and(|left| left.is_zero());
    if !finish(cover, Some(&reason), false, true, over) {
        return left(&cover.watch());
    }
    tracing::warn!("turning the cover off, because the screens could not be compared");
    None
}

fn follow_screens<C: WatchedCover>(cover: &Weak<C>, number: u64) {
    let mut looked_again = false;
    while let Some(this) = watched(cover, number) {
        let covers = covered(&*this).map(|inner| inner.covers);
        let read = this.parts().screens.read.clone();
        // A read that hangs must not keep the cover alive.
        drop(this);
        let begun = Instant::now();
        let live = read();
        let Some(this) = watched(cover, number) else {
            return;
        };
        let found = live.map_or(Compared::Not, |live| {
            compare(&*this, number, covers, &live, begun)
        });
        // A screen can come back while the windows are changed, so look again at once.
        looked_again = found == Compared::Fitted && !looked_again;
        let screens = this.parts().screens;
        let next = match found {
            Compared::Same => screens.every,
            _ if looked_again => Duration::ZERO,
            _ => screens.retry,
        };
        drop(this);
        thread::sleep(next.saturating_sub(begun.elapsed()));
    }
}

// `None` while the cover is being changed.
fn covered(cover: &impl WatchedCover) -> Option<MutexGuard<'_, CurtainInner>> {
    match cover.parts().inner.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Compared {
    Same,
    /// The windows were fitted to other screens. Only the next look can confirm that.
    Fitted,
    Not,
}

/// Compares the screens that were read from `begun` on with the covered ones. Others are
/// covered at once, or the cover ends. `covers` is from before the read: a cover made
/// since then may be newer than `live`.
fn compare(
    cover: &impl WatchedCover,
    number: u64,
    covers: Option<u64>,
    live: &[MonitorInfo],
    begun: Instant,
) -> Compared {
    let screens = cover.parts().screens;
    let Some(mut guard) = covered(cover) else {
        return Compared::Not;
    };
    if covers != Some(guard.covers) || !guard.curtain.is_active() {
        return Compared::Not;
    }
    if !same_screens(&guard.covered, live) {
        tracing::info!("covering the screens again, because they are not the covered ones");
        if let Err(why) = (screens.cover)(&mut guard.curtain, live) {
            let reason = failed(cover, &mut guard, why);
            let on = |watch: &Watch| watch.number == number && watch.seen.is_some();
            finish(cover, Some(&reason), false, false, on);
            return Compared::Not;
        }
        guard.set_covered(live.to_vec());
        return Compared::Fitted;
    }
    let mut watch = cover.watch();
    // Too late is too late: both sides are being told that the cover is off.
    if watch.number == number && watch.fresh(screens.limit) {
        watch.seen = Some(begun);
    }
    Compared::Same
}

/// Covers the screens and looks again: one can come back while the windows are made.
/// Also tells when that second look began.
pub fn cover_all(
    screens: impl Fn() -> Option<Vec<MonitorInfo>>,
    cover: impl FnOnce(&[MonitorInfo]) -> Result<(), CurtainError>,
) -> Result<(Vec<MonitorInfo>, Instant), CurtainError> {
    let monitors = screens().ok_or(CurtainError::ApplyFailed)?;
    cover(&monitors)?;
    let seen = Instant::now();
    screens()
        .filter(|now| same_screens(now, &monitors))
        .map(|monitors| (monitors, seen))
        .ok_or(CurtainError::ApplyFailed)
}

/// The places and sizes of all active screens as they are now, also of those that cannot be
/// captured. Their numbers stay 0: giving out numbers takes them from monitors that are
/// missing just now, and a capture may still use those.
///
/// Any thread can ask. It moves to the normal desktop for the look, because the service can
/// have begun on the sign-in screen, and then back.
pub fn live_screens() -> Option<Vec<MonitorInfo>> {
    let screens = guarded(require_default, active_screens);
    let _ = release_thread_desktop();
    match screens {
        Ok(screens) => Some(screens),
        Err(reason) => {
            tracing::warn!(%reason, "cannot read the monitors to cover");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::c_void;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn CreateDesktopW(
            name: *const u16,
            device: *const u16,
            mode: *const c_void,
            flags: u32,
            access: u32,
            security: *const c_void,
        ) -> *mut c_void;
        fn SetThreadDesktop(desktop: *mut c_void) -> i32;
        fn GetThreadDesktop(thread: u32) -> *mut c_void;
        fn CloseDesktop(desktop: *mut c_void) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
    }

    struct Cover {
        inner: Mutex<CurtainInner>,
        watch: Mutex<Watch>,
        screens: Screens,
        windows: Arc<AtomicBool>,
        revoke_gen: AtomicU64,
        told: AtomicU64,
        asked_host: AtomicU64,
    }

    impl WatchedCover for Cover {
        fn parts(&self) -> CoverParts<'_> {
            CoverParts {
                inner: &self.inner,
                watch: &self.watch,
                screens: &self.screens,
                windows: &self.windows,
                revoke_gen: &self.revoke_gen,
            }
        }
        fn reason(&self, why: CurtainError) -> String {
            self.host_code();
            why.to_string()
        }
        fn tell_off(&self, _: Option<&str>) {
            let newer_waits = self.watch.try_lock().is_err();
            assert!(newer_waits, "a newer cover could be told of before");
            self.told.fetch_add(1, Ordering::AcqRel);
        }
    }

    impl Cover {
        /// What a host does here can wait for someone who asks whether the cover is on.
        fn host_code(&self) {
            self.asked_host.fetch_add(1, Ordering::AcqRel);
            let end = Instant::now() + Duration::from_secs(2);
            while self.watch.try_lock().is_err() {
                assert!(
                    Instant::now() < end,
                    "the watch is locked, which can deadlock"
                );
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn a_screen(width: u32) -> Vec<MonitorInfo> {
        vec![MonitorInfo {
            id: 0,
            name: String::new(),
            width,
            height: 1080,
            origin_x: 0,
            origin_y: 0,
            dpi_scale_percent: 100,
            is_primary: true,
            is_virtual: false,
        }]
    }

    /// Windows that are not real. They close when they are told to.
    fn fake_windows(up: &Arc<AtomicBool>) -> CloseRequest {
        let close = CloseRequest::default();
        up.store(true, Ordering::Release);
        let (windows, up) = (close.clone(), Arc::downgrade(up));
        thread::spawn(move || {
            while let Some(up) = up.upgrade() {
                if windows.is_marked() {
                    return up.store(false, Ordering::Release);
                }
                drop(up);
                thread::sleep(Duration::from_millis(1));
            }
        });
        close
    }

    fn eventually(what: &str, done: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < end, "{what}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// A cover without real windows and without its threads, last seen so long ago.
    fn a_cover(ago: Duration, fails: bool) -> (Cover, u64) {
        let curtain = HostPrivacyCurtain::new();
        let windows = curtain.active_flag();
        let close = fake_windows(&windows);
        let answer = if fails {
            Err(CurtainError::ApplyFailed)
        } else {
            Ok(())
        };
        let mut inner = CurtainInner::new(curtain);
        inner.set_covered(a_screen(1920));
        let cover = Cover {
            inner: Mutex::new(inner),
            watch: Mutex::default(),
            screens: Screens {
                cover: Arc::new(move |_, _| answer),
                limit: Duration::from_secs(60),
                ..Default::default()
            },
            windows,
            revoke_gen: AtomicU64::new(0),
            told: AtomicU64::new(0),
            asked_host: AtomicU64::new(0),
        };
        let seen = Instant::now().checked_sub(ago).unwrap();
        cover.watch().begin(close);
        let number = cover.watch().restart(Some(seen));
        (cover, number)
    }

    /// Never opens a window: it refuses as soon as it is tried, which the flag tells.
    fn never_opens() -> (HostPrivacyCurtain, Arc<AtomicBool>) {
        let tried = Arc::new(AtomicBool::new(false));
        let seen = tried.clone();
        let curtain = HostPrivacyCurtain::with_desktop_check(move || {
            seen.store(true, Ordering::Release);
            false
        });
        (curtain, tried)
    }

    const LONG: Duration = Duration::from_secs(61);
    const NEARLY: Duration = Duration::from_secs(50);

    /// Whether it counts, whether it has windows that stay, and how often its end was told.
    fn state(cover: &Cover) -> (bool, bool, u64) {
        let told = cover.told.load(Ordering::Acquire);
        let windows = cover.watch().windows.is_some();
        if !windows {
            eventually("the windows stayed", || !cover.windows_up());
        }
        (cover.active(), windows, told)
    }

    #[test]
    fn a_comparison_at_the_limit_counts_before_the_end_or_never() {
        // The comparison is first. The limit thread was about to end the cover.
        let (cover, number) = a_cover(NEARLY, false);
        let begun = Instant::now();
        let found = compare(&cover, number, Some(1), &a_screen(1920), begun);
        assert_eq!(found, Compared::Same);
        let left = lapse(&cover, number).expect("ended a cover that was just confirmed");
        assert!(left > Duration::from_secs(30));
        assert_eq!(state(&cover), (true, true, 0));
        assert_eq!(cover.revoke_gen.load(Ordering::Acquire), 0);

        // The end is first, while someone changes the windows. It does not wait for that.
        let (cover, number) = a_cover(LONG, false);
        let changing = cover.inner.lock().unwrap();
        assert_eq!(lapse(&cover, number), None);
        assert_eq!(state(&cover), (false, false, 1));
        // What a comparison does at its end.
        assert!(!cover.watch().fresh(cover.screens.limit));
        drop(changing);
        let begun = Instant::now();
        let found = compare(&cover, number, Some(1), &a_screen(1920), begun);
        assert_eq!(found, Compared::Not);
        assert_eq!(state(&cover), (false, false, 1));
    }

    #[test]
    fn only_the_newest_cover_is_ended_or_confirmed() {
        let (cover, old) = a_cover(LONG, false);
        let number = cover.watch().restart(Some(Instant::now()));
        assert_eq!(lapse(&cover, old), None);
        assert_eq!(state(&cover), (true, true, 0));
        // A look from before says nothing about the new cover, even about the same screens.
        let seen = cover.watch().seen;
        compare(&cover, old, Some(1), &a_screen(1920), Instant::now());
        assert_eq!(cover.watch().seen, seen);
        // Nor does one whose cover was made again while it looked.
        cover.inner.lock().unwrap().set_covered(a_screen(1920));
        let begun = Instant::now();
        let found = compare(&cover, number, Some(1), &a_screen(1280), begun);
        assert_eq!(found, Compared::Not);
        assert_eq!(state(&cover), (true, true, 0));
        // Changed screens that cannot be covered end it at once.
        let (cover, number) = a_cover(NEARLY, true);
        let found = compare(&cover, number, Some(1), &a_screen(1280), begun);
        assert_eq!(found, Compared::Not);
        assert_eq!(state(&cover), (false, false, 1));
    }

    #[test]
    fn the_screens_are_read_again_right_after_the_windows_were_changed() {
        let (mut cover, number) = a_cover(NEARLY, false);
        // The screens never stay the same, so no look confirms the windows.
        let looks = Arc::new(AtomicU64::new(0));
        let count = looks.clone();
        cover.screens.read = Arc::new(move || {
            let look = count.fetch_add(1, Ordering::AcqRel) as u32;
            Some(a_screen(2000 + look))
        });
        cover.screens.retry = Duration::from_secs(1);
        let cover = Arc::new(cover);
        let begun = Instant::now();
        let weak = Arc::downgrade(&cover);
        let follow = thread::spawn(move || follow_screens(&weak, number));
        eventually("did not look again", || looks.load(Ordering::Acquire) == 2);
        assert!(begun.elapsed() < cover.screens.retry / 2, "waited first");
        // But not without a pause for ever.
        thread::sleep(cover.screens.retry / 4);
        assert_eq!(looks.load(Ordering::Acquire), 2);
        cover.end(None, false);
        follow.join().unwrap();
    }

    #[test]
    fn a_late_end_never_closes_the_windows_of_a_newer_cover() {
        let (cover, old) = a_cover(LONG, false);
        let first = cover.watch().windows.clone().unwrap();
        let received = cover.asked();
        cover.end(None, false);
        assert!(first.is_marked());
        // The next one is on its way and has no windows yet, but can be closed already.
        let second = CloseRequest::default();
        cover.watch().begin(second.clone());
        cover.watch().restart(Some(Instant::now()));
        assert_eq!(lapse(&cover, old), None);
        cover.turn_off(received);
        assert!(
            !second.is_marked(),
            "closed by what was meant for the first one"
        );
        assert_eq!(cover.told.load(Ordering::Acquire), 1);
        cover.end(None, false);
        assert!(second.is_marked());
    }

    #[test]
    fn a_cover_that_was_turned_off_while_it_was_made_does_not_come_on() {
        let (cover, _) = a_cover(NEARLY, false);
        let asked = cover.asked();
        cover.turn_off(asked);
        eventually("the windows stayed", || !cover.windows_up());
        // As if the windows had not got to it yet.
        cover.windows.store(true, Ordering::Release);
        let cover = Arc::new(cover);
        assert!(!cover.start_watch(asked, Instant::now()));
        assert!(!cover.active());
    }

    #[test]
    fn changed_windows_do_not_count_as_a_comparison() {
        let (cover, number) = a_cover(NEARLY, false);
        let seen = cover.watch().seen;
        let begun = Instant::now();
        let grown = a_screen(2560);
        let found = compare(&cover, number, Some(1), &grown, begun);
        assert_eq!(found, Compared::Fitted);
        assert_eq!(cover.watch().seen, seen);
        // The next look does, and one that finds the old screen again does not.
        let found = compare(&cover, number, Some(2), &a_screen(1920), begun);
        assert_eq!((found, cover.watch().seen), (Compared::Fitted, seen));
        let found = compare(&cover, number, Some(3), &a_screen(1920), begun);
        assert_eq!((found, cover.watch().seen), (Compared::Same, Some(begun)));
    }

    fn ask(cover: &Arc<Cover>, screens: impl Fn() -> Option<Vec<MonitorInfo>>) -> String {
        let asked = cover.asked();
        let mut inner = cover.inner.lock().unwrap();
        let screens = || {
            cover.host_code();
            screens()
        };
        let answer = cover.turn_on(&mut inner, asked, screens);
        answer.expect_err("made a cover without windows")
    }

    #[test]
    fn a_request_that_ends_the_cover_tells_so_before_it_answers() {
        let covered = || Some(a_screen(1920));
        // These windows are not real, so they cannot be fitted either.
        for screens in [&covered as &dyn Fn() -> _, &|| None] {
            let cover = Arc::new(a_cover(NEARLY, false).0);
            assert_eq!(ask(&cover, screens), "applyFailed");
            assert_eq!(state(&cover), (false, false, 1));
        }
        let (cover, _) = a_cover(NEARLY, false);
        cover.turn_off(cover.asked());
        assert_eq!(state(&cover), (false, false, 1));
    }

    #[test]
    fn a_request_cancelled_while_it_waits_for_old_windows_says_why() {
        for (reason, answer) in [
            (Some("disabledByHost"), "disabledByHost"),
            (None, "applyFailed"),
        ] {
            let (cover, _) = a_cover(NEARLY, false);
            cover.end(None, false);
            eventually("the windows stayed", || !cover.windows_up());
            // The thread of the old windows hangs.
            let mut inner = cover.inner.lock().unwrap();
            let hangs = inner.curtain.hang_for_test();
            drop(inner);
            let cover = Arc::new(cover);
            let asked = cover.asked();
            let waiting = cover.clone();
            let request = thread::spawn(move || {
                let mut inner = waiting.inner.lock().unwrap();
                waiting.turn_on(&mut inner, asked, || panic!("did not wait"))
            });
            eventually("did not begin", || cover.inner.try_lock().is_err());
            if reason.is_some() {
                // After the first look at the request, which takes no time.
                thread::sleep(Duration::from_millis(500));
                cover.end(reason, true);
            }
            assert_eq!(request.join().unwrap(), Err(answer.to_owned()));
            drop(hangs);
        }
    }

    /// The host holds its own locks while it asks whether the cover is on, and can take the
    /// same ones to say why it failed.
    #[test]
    fn no_code_of_the_host_runs_under_the_lock_of_the_watch() {
        let calls = |cover: &Cover| cover.asked_host.swap(0, Ordering::AcqRel);
        // A request that fails.
        let cover = Arc::new(a_cover(NEARLY, false).0);
        ask(&cover, || None);
        assert_eq!(calls(&cover), 2, "the screens and the reason");
        // One that was cancelled, with and without a known reason.
        let mut inner = cover.inner.lock().unwrap();
        let answer = cover.turn_on(&mut inner, cover.asked() + 1, || None);
        assert!(answer.is_err());
        assert_eq!(calls(&cover), 0, "the end had a reason");
        cover.watch().restart(None);
        let answer = cover.turn_on(&mut inner, cover.asked() + 1, || None);
        assert!(answer.is_err() && calls(&cover) == 1);
        // The limit, and a changed screen that cannot be covered.
        let (cover, number) = a_cover(LONG, false);
        assert_eq!((lapse(&cover, number), calls(&cover)), (None, 1));
        let (cover, number) = a_cover(NEARLY, true);
        compare(&cover, number, Some(1), &a_screen(1280), Instant::now());
        assert_eq!(calls(&cover), 1);
    }

    /// The shortcut on this PC, while a request to cover again reads the screens.
    #[test]
    fn a_cover_that_was_dismissed_is_not_made_again_by_a_request_from_before() {
        let (mut cover, _) = a_cover(NEARLY, false);
        let (curtain, tried) = never_opens();
        cover.windows = curtain.active_flag();
        *cover.watch() = Watch::default();
        cover.watch().begin(fake_windows(&cover.windows));
        cover.watch().restart(Some(Instant::now()));
        cover.inner = Mutex::new(CurtainInner::new(curtain));
        let cover = Arc::new(cover);
        let read = || {
            if cover.windows.swap(false, Ordering::AcqRel) {
                dismissed(&*cover, CurtainDismissal::LocalEscape);
            }
            Some(a_screen(1920))
        };
        assert_eq!(ask(&cover, read), "localEscape");
        assert_eq!(state(&cover), (false, false, 1));
        assert!(!tried.load(Ordering::Acquire), "the shortcut was undone");
        // The next request is a new one.
        ask(&cover, || Some(a_screen(1920)));
        assert!(tried.load(Ordering::Acquire));
    }

    /// The shortcut on this PC, right before a request changes the windows. They are gone and
    /// have not said so yet.
    #[test]
    fn a_request_that_found_windows_only_fits_those() {
        let (mut cover, _) = a_cover(NEARLY, false);
        let (curtain, tried) = never_opens();
        cover.windows = curtain.active_flag();
        cover.windows.store(true, Ordering::Release);
        cover.inner = Mutex::new(CurtainInner::new(curtain));
        let cover = Arc::new(cover);
        let read = || {
            cover.windows.store(false, Ordering::Release);
            Some(a_screen(1920))
        };
        assert_eq!(ask(&cover, read), "applyFailed");
        assert_eq!(state(&cover), (false, false, 1));
        assert!(!tried.load(Ordering::Acquire), "made new windows");
    }

    /// The host forbids the cover while the screens are read for it.
    #[test]
    fn a_new_cover_that_is_cancelled_before_it_has_windows_gets_none() {
        let (mut cover, _) = a_cover(NEARLY, false);
        let (curtain, tried) = never_opens();
        cover.windows = curtain.active_flag();
        cover.watch = Mutex::default();
        cover.inner = Mutex::new(CurtainInner::new(curtain));
        let cover = Arc::new(cover);
        let read = || {
            cover.end(Some("privacyPaused"), false);
            Some(a_screen(1920))
        };
        assert_eq!(ask(&cover, read), "privacyPaused");
        assert_eq!(
            state(&cover),
            (false, false, 0),
            "there was nothing to tell"
        );
        assert!(!tried.load(Ordering::Acquire), "went on");
    }

    /// Asking for numbers would retire those of monitors that are missing just now.
    #[test]
    fn looking_at_the_screens_leaves_the_monitor_numbers_alone() {
        let numbers = crate::display::IDS.lock();
        let (done, looked) = std::sync::mpsc::channel();
        thread::spawn(move || done.send(live_screens()));
        let answer = looked.recv_timeout(Duration::from_secs(10));
        drop(numbers);
        assert!(answer.is_ok(), "waited for the numbers");
    }

    /// The service can begin on the sign-in screen, and so do its new threads.
    #[test]
    fn a_thread_that_began_on_another_desktop_sees_the_screens_and_returns() {
        // Nothing to compare with on a PC without a visible normal desktop.
        let Some(expected) = thread::spawn(live_screens).join().unwrap() else {
            return;
        };
        let name = format!("TailnetDeskCoverTest-{}\0", std::process::id());
        let name: Vec<u16> = name.encode_utf16().collect();
        // SAFETY: The name is terminated and outlives the call. The desktop is never shown.
        let desktop = unsafe {
            CreateDesktopW(
                name.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                0x01FF,
                std::ptr::null(),
            )
        };
        assert!(!desktop.is_null(), "{}", std::io::Error::last_os_error());
        let other = desktop as usize;
        let (seen, back) = thread::spawn(move || {
            // SAFETY: The handle stays open until this thread has ended, and the thread
            // has no windows.
            unsafe { assert_ne!(SetThreadDesktop(other as *mut c_void), 0) };
            let seen = live_screens();
            // SAFETY: This only reads the borrowed handle of the current thread.
            let now = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
            (seen, now as usize == other)
        })
        .join()
        .unwrap();
        // SAFETY: Nobody uses the handle any more.
        unsafe { CloseDesktop(desktop) };
        assert!(same_screens(&seen.expect("no screens"), &expected));
        assert!(back, "the thread stayed on the normal desktop");
    }
}
