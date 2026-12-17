//! Explicit, single-window placement. No cursor, virtual desktop, or input changes.
mod authority;
mod candidate;
mod geometry;
mod watch;

use self::{
    candidate::Candidate,
    geometry::{rect_within, size, undo_tolerance, Placement, Screen},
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
    fn before_write(&self) -> Result<()> {
        if !(self.allowed)() {
            return Err(Forbidden);
        }
        if self.deadline.saturating_duration_since(Instant::now()) < Duration::from_millis(750) {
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
        moved.verify(window, false).map_err(|_| Unknown)?;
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
            .verify_with_tolerance(window, false, tolerance)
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
        let tolerance = if restoring {
            undo_tolerance(self.screen.dpi(), screen.dpi())
        } else {
            0
        };
        if !crate::scope::active_default() {
            return Err(Unavailable);
        }
        if !Placement::read(window.hwnd)?.matches(self.placement, tolerance) {
            return Err(Changed);
        }
        window.before_write(false, !restoring)?;
        permit.before_write()?;
        position(window.hwnd, target.rect)?;
        // A posted request is not a successful move. A maximized frame has
        // two independent positions, each written at most once.
        let stop = Instant::now() + Duration::from_millis(550);
        let mut last = None;
        let mut since = Instant::now();
        let mut restore_posted = false;
        let settle = Duration::from_millis(if target.restore.is_some() { 120 } else { 45 });
        while Instant::now() < stop {
            window.poll(true, false).map_err(|_| Unknown)?;
            let now = Placement::read(window.hwnd).map_err(|_| Unknown)?;
            if Some(now) != last {
                last = Some(now);
                since = Instant::now();
            }
            if screen.contains(window.hwnd)
                && now.restore.is_some() == target.restore.is_some()
                && (if restoring {
                    rect_within(now.rect, target.rect, tolerance)
                } else {
                    screen.fits_window(window.hwnd, now)
                })
            {
                let restore_matches = match (now.restore, target.restore) {
                    (Some(a), Some(b)) => rect_within(a, b, tolerance),
                    (None, None) => true,
                    _ => false,
                };
                if !restore_matches
                    && !restore_posted
                    && since.elapsed() >= Duration::from_millis(20)
                {
                    // SetWindowPos can leave the saved normal rectangle on the
                    // old monitor. Update it only after the target frame exists
                    // and every live guard still permits a second native call.
                    window.validate(true, !restoring).map_err(|_| Unknown)?;
                    if Placement::read(window.hwnd).map_err(|_| Unknown)? != now {
                        return Err(Unknown);
                    }
                    permit.before_write().map_err(|_| Unknown)?;
                    save_restore_position(window.hwnd, target.restore.ok_or(Unknown)?)?;
                    restore_posted = true;
                } else if restore_matches && since.elapsed() >= settle {
                    return Ok(now);
                }
            }
            thread::sleep(Duration::from_millis(10));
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
