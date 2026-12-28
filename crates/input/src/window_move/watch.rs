//! Observe the selected window's lifetime without tagging or subclassing another app.
use super::{Result, WindowMoveError::*};
use std::cell::Cell;
use windows::Win32::{
    Foundation::HWND,
    UI::{
        Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK},
        WindowsAndMessaging::{
            PeekMessageW, EVENT_OBJECT_DESTROY, EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_SYSTEM_MOVESIZESTART, MSG, OBJID_WINDOW, PM_REMOVE, WINEVENT_OUTOFCONTEXT,
        },
    },
};

#[derive(Clone, Copy)]
struct Events {
    hwnd: HWND,
    invalid: bool,
    relocated: bool,
}

impl Events {
    fn observe(&mut self, event: u32, hwnd: HWND, object: i32, child: i32) {
        if self.hwnd != hwnd || object != OBJID_WINDOW.0 || child != 0 {
            return;
        }
        match event {
            EVENT_OBJECT_DESTROY | EVENT_SYSTEM_MOVESIZESTART => self.invalid = true,
            EVENT_OBJECT_LOCATIONCHANGE => self.relocated = true,
            _ => {}
        }
    }

    /// `in_place` is only asked after a change, so it sees where the window is by then.
    fn check(&mut self, in_place: impl FnOnce() -> bool) -> Result<()> {
        self.invalid |= self.relocated && !in_place();
        self.relocated = false;
        if self.invalid {
            Err(Changed)
        } else {
            Ok(())
        }
    }
}

thread_local! {
    static EVENTS: Cell<Option<Events>> = const { Cell::new(None) };
}

unsafe extern "system" fn record(
    _: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    // OUTOFCONTEXT callbacks run on the registering thread. Never call external
    // code or hold a borrow across a message pump in the callback.
    let _ = EVENTS.try_with(|slot| {
        if let Some(mut state) = slot.get() {
            state.observe(event, hwnd, object, child);
            slot.set(Some(state));
        }
    });
}

pub(super) const MAX_POLL_BURST: usize = 512;

fn drain_burst(
    max_events: usize,
    mut next_message: impl FnMut() -> bool,
    finish: impl FnOnce() -> Result<()>,
) -> Result<()> {
    for _ in 0..max_events {
        if !next_message() {
            return finish();
        }
    }
    Err(Unavailable)
}

pub(super) struct Watch(Vec<HWINEVENTHOOK>);

impl Watch {
    pub(super) fn new(hwnd: HWND, pid: u32, tid: u32) -> Result<Self> {
        // A zero process/thread filter would unintentionally broaden the watch.
        if hwnd.is_invalid() || pid == 0 || tid == 0 || EVENTS.get().is_some() {
            return Err(Unavailable);
        }
        let mut watch = Self(Vec::with_capacity(3));
        EVENTS.set(Some(Events {
            hwnd,
            invalid: false,
            relocated: false,
        }));
        for event in [
            EVENT_OBJECT_DESTROY,
            EVENT_SYSTEM_MOVESIZESTART,
            EVENT_OBJECT_LOCATIONCHANGE,
        ] {
            // SAFETY: No code is injected into the watched process. Keep the callback
            // and its state live on this dedicated thread until all hooks are removed.
            let hook = unsafe {
                SetWinEventHook(
                    event,
                    event,
                    None,
                    Some(record),
                    pid,
                    tid,
                    WINEVENT_OUTOFCONTEXT,
                )
            };
            if hook.is_invalid() {
                return Err(Unavailable);
            }
            watch.0.push(hook);
        }
        watch.poll(|| false)?;
        Ok(watch)
    }

    pub(super) fn poll(&self, in_place: impl FnOnce() -> bool) -> Result<()> {
        // This worker owns no windows or timers. PeekMessage delivers WinEvents.
        // Never execute arbitrary posted messages, nor wait on an unbounded queue.
        let mut msg = MSG::default();
        drain_burst(
            MAX_POLL_BURST,
            || {
                // SAFETY: The output buffer is valid for the duration of the call.
                unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool()
            },
            || {
                let mut state = EVENTS.get().ok_or(Unavailable)?;
                let result = state.check(in_place);
                EVENTS.set(Some(state));
                result
            },
        )
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        for hook in self.0.drain(..) {
            // SAFETY: Every hook was installed on this worker and is removed here once.
            let _ = unsafe { UnhookWinEvent(hook) };
        }
        EVENTS.set(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> Events {
        Events {
            hwnd: HWND(std::ptr::dangling_mut()),
            invalid: false,
            relocated: false,
        }
    }

    #[test]
    fn destruction_or_interactive_move_is_final_even_during_transfer() {
        for event in [EVENT_OBJECT_DESTROY, EVENT_SYSTEM_MOVESIZESTART] {
            let mut s = state();
            s.observe(event, s.hwnd, OBJID_WINDOW.0, 0);
            assert_eq!(s.check(|| true), Err(Changed));
            assert_eq!(s.check(|| false), Err(Changed));
        }
    }

    #[test]
    fn only_allow_position_changes_that_leave_the_window_in_place() {
        let mut s = state();
        s.observe(EVENT_OBJECT_DESTROY, HWND::default(), 0, 0);
        s.observe(EVENT_OBJECT_DESTROY, s.hwnd, 0, 1);
        s.observe(EVENT_OBJECT_DESTROY, s.hwnd, -4, 0);
        assert_eq!(s.check(|| panic!("nothing has moved")), Ok(()));
        s.observe(EVENT_OBJECT_LOCATIONCHANGE, s.hwnd, 0, 0);
        assert_eq!(s.check(|| true), Ok(()));
        assert_eq!(s.check(|| false), Ok(()));
        s.observe(EVENT_OBJECT_LOCATIONCHANGE, s.hwnd, 0, 0);
        assert_eq!(s.check(|| false), Err(Changed));
        assert_eq!(s.check(|| true), Err(Changed));
    }

    #[test]
    fn poll_drains_large_event_bursts_within_cap_and_rejects_floods() {
        const { assert!(MAX_POLL_BURST >= 256) };
        let mut remaining = 128usize;
        let mut drained = 0usize;
        let ok = drain_burst(
            MAX_POLL_BURST,
            || {
                if remaining > 0 {
                    remaining -= 1;
                    drained += 1;
                    true
                } else {
                    false
                }
            },
            || Ok(()),
        );
        assert_eq!(ok, Ok(()));
        assert_eq!(drained, 128);

        let mut flooded = 0usize;
        let err = drain_burst(
            MAX_POLL_BURST,
            || {
                flooded += 1;
                true
            },
            || panic!("unbounded queue must fail closed"),
        );
        assert_eq!(err, Err(Unavailable));
        assert_eq!(flooded, MAX_POLL_BURST);
    }
}
