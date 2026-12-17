//! A dedicated STA owns each modal picker. Its message-only window receives
//! cancellation even when the shell runs a nested message loop.
use super::{Checked, UNAVAILABLE};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};
use tokio::sync::oneshot;
use windows::{
    core::w,
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        UI::{
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, KillTimer, PostMessageW, SetTimer, HWND_MESSAGE,
                WM_APP, WM_CLOSE, WM_TIMER,
            },
        },
    },
};

const WAKE: u32 = WM_APP + 1;

#[derive(Default)]
struct State {
    cancelled: bool,
    window: Option<usize>,
}

#[derive(Clone, Default)]
pub(super) struct Request(Arc<Mutex<State>>);

struct CancelOnDrop(Request);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.cancelled = true;
        if let Some(address) = state.window {
            // SAFETY: The STA unregisters its window under this same lock before
            // destroying it. Only a wake-up crosses threads, never COM objects.
            unsafe {
                let _ = PostMessageW(HWND(address as *mut _), WAKE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

struct Handler {
    window: HWND,
    request: Request,
    closing: Cell<bool>,
    close: Box<dyn Fn()>,
}

thread_local! {
    static ACTIVE: RefCell<Option<Handler>> = const { RefCell::new(None) };
}

unsafe extern "system" fn receive(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    // Only the owning STA may retire the message sink and its handle.
    if msg == WM_CLOSE {
        return LRESULT(0);
    }
    if msg == WAKE || (msg == WM_TIMER && wp.0 == 1) {
        let _ = ACTIVE.try_with(|slot| {
            let Ok(current) = slot.try_borrow() else {
                return;
            };
            let Some(h) = current.as_ref().filter(|h| h.window == hwnd) else {
                return;
            };
            // Guard nested callbacks, but never assume that a successful close
            // request means Show has returned. Only listener teardown proves it.
            if h.request.cancelled() && !h.closing.replace(true) {
                (h.close)();
                h.closing.set(false);
            }
        });
        return LRESULT(0);
    }
    // SAFETY: Forward the original parameters from this subclass callback.
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

pub(super) struct Listener {
    window: HWND,
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Some(handler) = ACTIVE.with(|slot| slot.take()) {
            handler.request.lock().window = None;
        }
        // SAFETY: This STA owns the message-only window and all its callbacks.
        unsafe {
            let _ = KillTimer(self.window, 1);
            let _ = RemoveWindowSubclass(self.window, Some(receive), 1);
            let _ = DestroyWindow(self.window);
        }
    }
}

impl Request {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn cancelled(&self) -> bool {
        self.lock().cancelled
    }

    pub(super) fn listen(&self, close: impl Fn() + 'static) -> Checked<Listener> {
        if self.cancelled() || ACTIVE.with(|slot| slot.borrow().is_some()) {
            return Err(UNAVAILABLE);
        }
        // SAFETY: STATIC is a built-in class. The callback consults only this
        // thread's state. The timer retries a lost wake-up or early Close.
        let listener = unsafe {
            let window = CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                None,
                Default::default(),
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                None,
                None,
                None,
            )
            .map_err(|_| UNAVAILABLE)?;
            let listener = Listener { window };
            if !SetWindowSubclass(window, Some(receive), 1, 0).as_bool()
                || SetTimer(window, 1, 150, None) == 0
            {
                return Err(UNAVAILABLE);
            }
            listener
        };
        ACTIVE.with(|slot| {
            slot.replace(Some(Handler {
                window: listener.window,
                request: self.clone(),
                closing: Cell::new(false),
                close: Box::new(close),
            }));
        });
        self.lock().window = Some(listener.window.0 as usize);
        Ok(listener)
    }
}

pub(super) async fn run(
    work: impl FnOnce(Request) -> Checked<Option<PathBuf>> + Send + 'static,
) -> Checked<Option<PathBuf>> {
    let guard = CancelOnDrop(Request::default());
    let request = guard.0.clone();
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("host-file-picker".into())
        .spawn(move || {
            if !request.cancelled() {
                let _ = tx.send(work(request));
            }
        })
        .map_err(|_| UNAVAILABLE)?;
    rx.await.map_err(|_| UNAVAILABLE)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        rc::Rc,
        time::{Duration, Instant},
    };
    use tokio::{task::JoinHandle, time::timeout};
    use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, PeekMessageW, MSG, PM_REMOVE};

    // The fixture pumps only its message-only window, never the shell dialog.
    async fn fixture(
        retry: bool,
    ) -> (
        JoinHandle<Checked<Option<PathBuf>>>,
        oneshot::Receiver<usize>,
    ) {
        let (started, ready) = oneshot::channel();
        let (finished, closed) = oneshot::channel();
        let task = tokio::spawn(run(move |request| {
            let attempts = Rc::new(Cell::new(0usize));
            let observed = attempts.clone();
            let listener = request.listen(move || {
                observed.set(observed.get() + 1);
            })?;
            let _ = started.send(());
            let start = Instant::now();
            let mut msg = MSG::default();
            while attempts.get() < if retry { 2 } else { 1 } {
                if start.elapsed() > Duration::from_secs(8) {
                    return Err(UNAVAILABLE);
                }
                // SAFETY: This thread owns the fixture window and message buffer.
                unsafe {
                    if PeekMessageW(&mut msg, listener.window, 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&msg);
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            drop(listener);
            let _ = finished.send(attempts.get());
            Ok(None)
        }));
        timeout(Duration::from_secs(4), ready)
            .await
            .unwrap()
            .unwrap();
        (task, closed)
    }

    #[tokio::test]
    async fn dropping_one_future_closes_only_its_own_sta_and_retries_an_early_close() {
        let (first, closed) = fixture(true).await;
        let (second, mut other) = fixture(false).await;
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        let wait = Duration::from_secs(4);
        assert_eq!(timeout(wait, closed).await.unwrap().unwrap(), 2);
        assert_eq!(other.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        second.abort();
        assert!(second.await.unwrap_err().is_cancelled());
        assert_eq!(timeout(wait, other).await.unwrap().unwrap(), 1);
    }

    #[test]
    fn cancellation_before_registration_prevents_opening() {
        let request = Request::default();
        drop(CancelOnDrop(request.clone()));
        assert!(request.listen(|| {}).is_err());
    }
}
