//! Explicit, single-window placement. No cursor, virtual desktop, or input changes.
mod authority;
mod candidate;
mod geometry;
mod watch;

#[cfg(test)]
pub(crate) use self::geometry::connected_screens;
use self::{
    candidate::Candidate,
    geometry::{rect_within, rescaled, size, undo_tolerance, Placement, Screen},
    WindowMoveError::*,
};
use std::{
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};
use tailnet_desk_protocol::MonitorInfo;
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    UI::WindowsAndMessaging::{
        SetWindowPlacement, SetWindowPos, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOOWNERZORDER,
        SWP_NOZORDER, SW_SHOWNA, WINDOWPLACEMENT, WPF_ASYNCWINDOWPLACEMENT,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum WindowMoveError {
    #[error("no movable foreground window")]
    NoWindow,
    #[error("the foreground window is on another monitor")]
    WrongMonitor,
    #[error("this window is protected")]
    Protected,
    #[error("permission to move this window was revoked")]
    Forbidden,
    #[error("the selected window changed")]
    Changed,
    #[error("the interactive desktop or monitor is unavailable")]
    Unavailable,
    #[error("Windows rejected the placement")]
    Failed,
    #[error("Windows could not confirm the placement")]
    Unknown,
}

impl WindowMoveError {
    /// Stable protocol code. Never include a caption, OS handle, or process name.
    pub fn code(&self) -> &'static str {
        match self {
            NoWindow => "noWindow",
            WrongMonitor => "wrongMonitor",
            Protected => "protected",
            Forbidden => "forbidden",
            Changed => "changed",
            Unavailable => "unavailable",
            Failed => "failed",
            Unknown => "unknown",
        }
    }
}

type Result<T> = std::result::Result<T, WindowMoveError>;
const COMMAND_TIMEOUT: Duration = Duration::from_millis(1500);
// Leave room for the last 100 ms responsiveness probe, display verification and reply.
const VERIFY_RESERVE: Duration = Duration::from_millis(200);
const WRITE_RESERVE: Duration = Duration::from_millis(750);
// The host expires selection and undo after 30 s each. Bound the worker even
// if its owner stops processing requests and retains a stale selection.
const WORKER_LIFETIME: Duration = Duration::from_secs(75);

enum Action {
    Move(MonitorInfo),
    Undo,
}

struct Request {
    action: Action,
    permit: Permit,
    reply: Sender<Result<()>>,
}

// Native validation can take time (e.g. an unresponsive window). Check the
// live connection again on the thread that actually calls SetWindowPos.
struct Permit {
    deadline: Instant,
    allowed: Box<dyn Fn() -> bool + Send>,
}

impl Permit {
    fn can_observe(&self, at: Instant) -> bool {
        self.deadline.saturating_duration_since(at) > VERIFY_RESERVE
    }

    fn has_write_budget(&self, at: Instant) -> bool {
        self.deadline.saturating_duration_since(at) >= WRITE_RESERVE
    }

    fn before_write(&self) -> Result<()> {
        if !(self.allowed)() {
            return Err(Forbidden);
        }
        if !self.has_write_budget(Instant::now()) {
            return Err(Unavailable);
        }
        Ok(())
    }
}

/// A short-lived host-only selection. Dropping it releases the window watch. The
/// host must verify control permission, session and display epoch before every call.
/// Methods block briefly; use a blocking worker, never the video or input pump.
pub struct WindowTarget {
    title: String,
    commands: Sender<Request>,
}

impl std::fmt::Debug for WindowTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowTarget").finish_non_exhaustive()
    }
}

impl WindowTarget {
    /// Select the foreground window once, reporting its actual monitor from
    /// the host's display snapshot. No extra video subscription is needed.
    pub fn capture(monitors: &[MonitorInfo]) -> Result<(Self, u32)> {
        let (commands, requests) = mpsc::channel();
        let (ready, result) = mpsc::channel();
        let monitors = monitors.to_vec();
        thread::Builder::new()
            .name("window-placement".into())
            .spawn(move || {
                if let Err(err) = run(&monitors, &ready, requests) {
                    let _ = ready.send(Err(err));
                }
            })
            .map_err(|_| Unavailable)?;
        let (title, source) = result
            .recv_timeout(COMMAND_TIMEOUT)
            .map_err(|_| Unavailable)??;
        Ok((Self { title, commands }, source))
    }

    /// Private display text for this selection only. Do not persist or log it.
    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn move_to(
        &mut self,
        destination: &MonitorInfo,
        allowed: impl Fn() -> bool + Send + 'static,
    ) -> Result<()> {
        self.submit(Action::Move(destination.clone()), allowed)
    }

    pub fn undo(&mut self, allowed: impl Fn() -> bool + Send + 'static) -> Result<()> {
        self.submit(Action::Undo, allowed)
    }

    fn submit(
        &mut self,
        action: Action,
        allowed: impl Fn() -> bool + Send + 'static,
    ) -> Result<()> {
        let (reply, result) = mpsc::channel();
        self.commands
            .send(Request {
                action,
                permit: Permit {
                    deadline: Instant::now() + COMMAND_TIMEOUT,
                    allowed: Box::new(allowed),
                },
                reply,
            })
            .map_err(|_| Changed)?;
        result
            .recv_timeout(COMMAND_TIMEOUT)
            .map_err(|err| match err {
                RecvTimeoutError::Timeout => Unknown,
                RecvTimeoutError::Disconnected => Changed,
            })?
    }
}

struct Desktop;

impl Drop for Desktop {
    fn drop(&mut self) {
        // Hooks and the DPI guard must already have been released.
        let _ = crate::release_thread_desktop();
    }
}

fn run(
    monitors: &[MonitorInfo],
    ready: &Sender<Result<(String, u32)>>,
    requests: Receiver<Request>,
) -> Result<()> {
    // SetThreadDesktop and accessibility callbacks are thread-affine. Never borrow
    // the caller's input, clipboard or Tokio thread for them.
    let _desktop = Desktop;
    crate::scope::attach_placement_thread().map_err(|_| Unavailable)?;
    let _dpi = crate::win32::physical_dpi().map_err(|_| Unavailable)?;
    let window = Candidate::current()?;
    let original = Location::capture(monitors, window.hwnd)?;
    let title = window.title();
    original.verify(&window, true)?;
    let expires = Instant::now() + WORKER_LIFETIME;
    ready
        .send(Ok((title, original.display.id)))
        .map_err(|_| Changed)?;

    let mut moved = None;
    while Instant::now() < expires {
        let request = match requests.recv_timeout(Duration::from_millis(60)) {
            Ok(request) => request,
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                window.poll(false, moved.is_none())?;
                if !crate::scope::active_default() {
                    return Err(Unavailable);
                }
                continue;
            }
        };
        if Instant::now() >= expires {
            let _ = request.reply.send(Err(Changed));
            break;
        }
        // One move and at most one undo. A failed or uncertain write is never retried.
        let result = match (request.action, moved.take()) {
            (Action::Move(destination), None) => original
                .move_to(&window, destination, &request.permit)
                .map(|location| moved = Some(location)),
            (Action::Undo, Some(current)) => current.undo(&window, &original, &request.permit),
            _ => Err(Changed),
        };
        if request.reply.send(result).is_err() || moved.is_none() {
            break;
        }
    }
    Ok(())
}

struct Location {
    display: MonitorInfo,
    screen: Screen,
    placement: Placement,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    CorrectScale,
    SaveRestore(RECT),
    Confirm,
}

struct Readback {
    target: Placement,
    from_dpi: u32,
    to_dpi: u32,
    tolerance: i32,
    settle: Duration,
    first: Option<(Step, Placement, Instant)>,
    corrected: bool,
    restore_posted: bool,
}

impl Readback {
    fn new(target: Placement, from_dpi: u32, to_dpi: u32) -> Self {
        let slow = target.restore.is_some() || from_dpi != to_dpi;
        Self {
            target,
            from_dpi,
            to_dpi,
            tolerance: undo_tolerance(from_dpi, to_dpi),
            settle: Duration::from_millis(if slow { 120 } else { 45 }),
            first: None,
            corrected: false,
            restore_posted: false,
        }
    }

    fn next(
        &self,
        now: Placement,
        on_screen: bool,
        matches_frame: impl FnOnce() -> bool,
    ) -> Option<Step> {
        if !on_screen || now.restore.is_some() != self.target.restore.is_some() {
            return None;
        }
        if !matches_frame() {
            return (!self.corrected
                && !self.restore_posted
                && rescaled(now.rect, self.target.rect, self.from_dpi, self.to_dpi))
            .then_some(Step::CorrectScale);
        }
        // The maximized frame has arrived, but Windows can leave its
        // independent saved position on the previous screen.
        match (now.restore, self.target.restore) {
            (Some(a), Some(b)) if !rect_within(a, b, self.tolerance) => {
                (!self.restore_posted).then_some(Step::SaveRestore(b))
            }
            _ => Some(Step::Confirm),
        }
    }

    // Compare against the first qualifying sample, never the previous one: a series
    // of tiny moves must not let the window creep away from the requested position.
    fn observe(
        &mut self,
        now: Placement,
        at: Instant,
        on_screen: bool,
        matches_frame: impl FnOnce() -> bool,
    ) -> Option<Step> {
        let Some(step) = self.next(now, on_screen, matches_frame) else {
            self.first = None;
            return None;
        };
        let (tolerance, delay) = if step == Step::Confirm {
            (self.tolerance, self.settle)
        } else {
            // A follow-up write needs an unchanged frame, not just a close one.
            (0, Duration::from_millis(20))
        };
        if let Some((previous, anchor, since)) = self.first {
            if previous == step && now.matches(anchor, tolerance) {
                return (at.duration_since(since) >= delay).then_some(step);
            }
        }
        self.first = Some((step, now, at));
        None
    }
}

impl Location {
    fn capture(monitors: &[MonitorInfo], hwnd: HWND) -> Result<Self> {
        let (display, screen) = Screen::for_window(monitors, hwnd)?;
        let placement = Placement::read(hwnd)?;
        Ok(Self {
            display: display.clone(),
            screen,
            placement,
        })
    }

    fn verify(&self, window: &Candidate, foreground: bool) -> Result<()> {
        self.verify_with_tolerance(window, foreground, 0)
    }

    fn verify_with_tolerance(
        &self,
        window: &Candidate,
        foreground: bool,
        tolerance: i32,
    ) -> Result<()> {
        window.check(foreground)?;
        self.verify_position(window, foreground, tolerance)
    }

    fn verify_position(&self, window: &Candidate, foreground: bool, tolerance: i32) -> Result<()> {
        if Screen::resolve(&self.display)? != self.screen {
            return Err(Unavailable);
        }
        if !self.screen.contains(window.hwnd)
            || !Placement::read(window.hwnd)?.matches(self.placement, tolerance)
        {
            return Err(Changed);
        }
        window.poll(false, foreground)
    }

    fn move_to(&self, window: &Candidate, display: MonitorInfo, permit: &Permit) -> Result<Self> {
        self.verify(window, true)?;
        let screen = Screen::resolve(&display)?;
        if self.display.id == display.id || self.screen == screen {
            return Err(WrongMonitor);
        }
        let target = self.placement.mapped(self.screen, screen)?;
        let placement = self.apply(window, screen, target, false, permit)?;
        let moved = Self {
            display,
            screen,
            placement,
        };
        let tolerance = undo_tolerance(self.screen.dpi(), screen.dpi());
        moved
            .verify_position(window, false, tolerance)
            .map_err(|_| Unknown)?;
        Ok(moved)
    }

    fn undo(&self, window: &Candidate, original: &Self, permit: &Permit) -> Result<()> {
        let tolerance = undo_tolerance(self.screen.dpi(), original.screen.dpi());
        self.verify_with_tolerance(window, false, tolerance)?;
        if Screen::resolve(&original.display)? != original.screen {
            return Err(Unavailable);
        }
        self.apply(window, original.screen, original.placement, true, permit)?;
        original
            .verify_position(window, false, tolerance)
            .map_err(|_| Unknown)
    }

    fn apply(
        &self,
        window: &Candidate,
        screen: Screen,
        target: Placement,
        restoring: bool,
        permit: &Permit,
    ) -> Result<Placement> {
        let mut readback = Readback::new(target, self.screen.dpi(), screen.dpi());
        let tolerance = if restoring { readback.tolerance } else { 0 };
        if !crate::scope::active_default() {
            return Err(Unavailable);
        }
        if !Placement::read(window.hwnd)?.matches(self.placement, tolerance) {
            return Err(Changed);
        }
        window.before_write(false, !restoring)?;
        permit.before_write()?;
        position(window.hwnd, target.rect)?;
        // SWP_ASYNCWINDOWPOS only posts a request. Spend the remaining command
        // budget observing the owner, without extending the window for writes.
        let sample = |state: &mut Readback| -> Result<Option<(Step, Placement)>> {
            let now = Placement::read(window.hwnd).map_err(|_| Unknown)?;
            let step = state.observe(now, Instant::now(), screen.contains(window.hwnd), || {
                if restoring {
                    rect_within(now.rect, target.rect, tolerance)
                } else {
                    screen.matches_frame(window.hwnd, now, target.rect, self.screen)
                }
            });
            // A late native transition can still finish on its own after the
            // cutoff for follow-up writes. Only observation is allowed then.
            Ok(step
                .filter(|&step| step == Step::Confirm || permit.has_write_budget(Instant::now()))
                .map(|step| (step, now)))
        };
        while permit.can_observe(Instant::now()) {
            window.poll(true, false).map_err(|_| Unknown)?;
            let Some((step, _)) = sample(&mut readback)? else {
                thread::sleep(Duration::from_millis(10));
                continue;
            };
            // A resize handler may still be busy even after GetWindowRect changes.
            // Recheck the complete candidate and sample again after the probe: the
            // owner's response can itself finish a pending DPI or restore transition.
            let writing = step != Step::Confirm;
            if !window
                .responsive(true, writing && !restoring)
                .map_err(|_| Unknown)?
            {
                continue;
            }
            let Some((verified, now)) = sample(&mut readback)? else {
                continue;
            };
            if verified != step {
                continue;
            }
            match step {
                Step::Confirm => {
                    window.settle(now, readback.tolerance);
                    return Ok(now);
                }
                Step::CorrectScale => {
                    permit.before_write().map_err(|_| Unknown)?;
                    position(window.hwnd, target.rect).map_err(|_| Unknown)?;
                    readback.corrected = true;
                }
                Step::SaveRestore(normal) => {
                    permit.before_write().map_err(|_| Unknown)?;
                    save_restore_position(window.hwnd, normal)?;
                    readback.restore_posted = true;
                }
            }
        }
        Err(Unknown)
    }
}

fn save_restore_position(hwnd: HWND, normal: RECT) -> Result<()> {
    let saved = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        flags: WPF_ASYNCWINDOWPLACEMENT,
        showCmd: SW_SHOWNA.0 as u32,
        ptMinPosition: POINT { x: -1, y: -1 },
        ptMaxPosition: POINT { x: -1, y: -1 },
        rcNormalPosition: normal,
    };
    // SAFETY: Same verified top-level window. SW_SHOWNA keeps its existing
    // maximized state without activating it or issuing a minimize/restore.
    // Windows copies the workspace placement before posting to the owner.
    unsafe { SetWindowPlacement(hwnd, &saved).map_err(|_| Unknown) }
}

fn position(hwnd: HWND, rect: RECT) -> Result<()> {
    let (width, height) = size(rect)?;
    // SAFETY: Only the validated HWND is addressed. Keep the maximized style,
    // z-order and focus. Use physical screen coordinates, not WINDOWPLACEMENT's
    // workspace coordinates. Do not block the caller on another process's queue.
    unsafe {
        SetWindowPos(
            hwnd,
            None,
            rect.left,
            rect.top,
            width,
            height,
            SWP_ASYNCWINDOWPOS | SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER,
        )
        .map_err(|_| Failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_can_store_selection_and_receive_only_stable_failure_codes() {
        fn send<T: Send>() {}
        send::<WindowTarget>();
        assert_eq!(
            [
                NoWindow,
                WrongMonitor,
                Protected,
                Forbidden,
                Changed,
                Unavailable,
                Failed,
                Unknown
            ]
            .map(|e| e.code()),
            [
                "noWindow",
                "wrongMonitor",
                "protected",
                "forbidden",
                "changed",
                "unavailable",
                "failed",
                "unknown"
            ]
        );
    }

    #[test]
    fn disconnected_selection_cannot_be_reused() {
        let (commands, requests) = mpsc::channel();
        let mut target = WindowTarget {
            title: "Private window title".to_owned(),
            commands,
        };
        assert!(!format!("{target:?}").contains(target.title()));
        drop(requests);
        assert_eq!(target.undo(|| true), Err(Changed));
    }

    fn frame(x: i32) -> Placement {
        Placement {
            rect: RECT {
                left: x,
                top: 20,
                right: x + 800,
                bottom: 620,
            },
            restore: None,
        }
    }

    #[test]
    fn delayed_placement_can_settle_without_extending_the_command() {
        let start = Instant::now();
        let permit = Permit {
            deadline: start + COMMAND_TIMEOUT,
            allowed: Box::new(|| true),
        };
        let mut readback = Readback::new(frame(1920), 96, 144);
        let mut observe = |ms, at, on_screen| {
            let when = start + Duration::from_millis(ms);
            assert!(permit.can_observe(when));
            readback.observe(frame(at), when, on_screen, || true)
        };
        assert_eq!(observe(0, 0, false), None);
        assert_eq!(observe(640, 0, false), None);
        assert_eq!(observe(650, 1920, true), None);
        assert_eq!(observe(730, 1921, true), None);
        assert_eq!(observe(780, 1922, true), Some(Step::Confirm));
        assert!(!permit.has_write_budget(start + Duration::from_millis(780)));
        assert!(!permit.can_observe(permit.deadline));
    }

    #[test]
    fn settling_rejects_accumulated_drift_and_interrupted_arrival() {
        let start = Instant::now();
        let mut readback = Readback::new(frame(1920), 96, 96);
        let mut observe = |ms, at, valid| {
            readback.observe(frame(at), start + Duration::from_millis(ms), true, || valid)
        };
        assert_eq!(observe(0, 1918, true), None);
        assert_eq!(observe(30, 1920, true), None);
        assert_eq!(observe(60, 1922, true), None);
        assert_eq!(observe(90, 1922, false), None);
        assert_eq!(observe(120, 1922, true), None);
        assert_eq!(observe(180, 1921, true), Some(Step::Confirm));
    }

    #[test]
    fn owner_finishing_during_probe_cancels_a_stale_restore_write() {
        let start = Instant::now();
        let normal = frame(2000).rect;
        let target = Placement {
            restore: Some(normal),
            ..frame(1920)
        };
        let stale = Placement {
            restore: Some(frame(80).rect),
            ..target
        };
        let mut readback = Readback::new(target, 96, 96);
        let mut observe = |ms, placement| {
            readback.observe(placement, start + Duration::from_millis(ms), true, || true)
        };
        assert_eq!(observe(0, stale), None);
        assert_eq!(observe(30, stale), Some(Step::SaveRestore(normal)));
        // The owner's WM_NULL response can arrive after it has already
        // normalized the saved position. Do not write the stale plan.
        assert_eq!(observe(40, target), None);
        assert_eq!(observe(170, target), Some(Step::Confirm));
        assert_eq!(observe(200, frame(1920)), None);
        readback.restore_posted = true;
        assert_eq!(readback.next(stale, true, || true), None);
    }

    #[test]
    fn only_a_confirmed_dpi_conversion_can_request_one_correction() {
        let target = frame(1920);
        let mut readback = Readback::new(target, 96, 144);
        let twice_scaled = Placement {
            rect: RECT {
                right: 3120,
                bottom: 920,
                ..target.rect
            },
            restore: None,
        };
        assert_eq!(readback.next(frame(2200), true, || false), None);
        assert_eq!(readback.next(twice_scaled, false, || false), None);
        assert_eq!(
            readback.next(twice_scaled, true, || false),
            Some(Step::CorrectScale)
        );
        readback.corrected = true;
        assert_eq!(readback.next(twice_scaled, true, || false), None);
        assert_eq!(readback.next(target, true, || true), Some(Step::Confirm));
    }

    #[test]
    fn queued_write_requires_live_permission_and_time_to_verify() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let signal = Arc::new(AtomicBool::new(true));
        let live = signal.clone();
        let mut permit = Permit {
            deadline: Instant::now() + Duration::from_secs(10),
            allowed: Box::new(move || live.load(Ordering::Acquire)),
        };
        assert_eq!(permit.before_write(), Ok(()));
        signal.store(false, Ordering::Release);
        assert_eq!(permit.before_write(), Err(Forbidden));
        signal.store(true, Ordering::Release);
        permit.deadline = Instant::now();
        assert_eq!(permit.before_write(), Err(Unavailable));
    }
}
