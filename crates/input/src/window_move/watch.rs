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

    fn check(&mut self, moving: bool) -> Result<()> {
        self.invalid |= self.relocated && !moving;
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
        watch.poll(false)?;
        Ok(watch)
    }

    pub(super) fn poll(&self, moving: bool) -> Result<()> {
        // This worker owns no windows or timers. PeekMessage delivers WinEvents.
        // Never execute arbitrary posted messages, nor wait on an unbounded queue.
        let mut msg = MSG::default();
        for _ in 0..32 {
            // SAFETY: The output buffer is valid for the duration of the call.
            if !unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                let mut state = EVENTS.get().ok_or(Unavailable)?;
                let result = state.check(moving);
                EVENTS.set(Some(state));
                return result;
            }
        }
        Err(Unavailable)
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
            assert_eq!(s.check(true), Err(Changed));
            assert_eq!(s.check(false), Err(Changed));
        }
    }

    #[test]
    fn only_allow_position_changes_while_our_request_is_pending() {
        let mut s = state();
        s.observe(EVENT_OBJECT_DESTROY, HWND::default(), 0, 0);
        s.observe(EVENT_OBJECT_DESTROY, s.hwnd, 0, 1);
        s.observe(EVENT_OBJECT_DESTROY, s.hwnd, -4, 0);
        assert_eq!(s.check(false), Ok(()));
        s.observe(EVENT_OBJECT_LOCATIONCHANGE, s.hwnd, 0, 0);
        assert_eq!(s.check(true), Ok(()));
        assert_eq!(s.check(false), Ok(()));
        s.observe(EVENT_OBJECT_LOCATIONCHANGE, s.hwnd, 0, 0);
        assert_eq!(s.check(false), Err(Changed));
        assert_eq!(s.check(true), Err(Changed));
    }
}
