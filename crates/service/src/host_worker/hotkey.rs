//! Register only on the active interactive Default desktop. No launcher dependency.
use super::{TempVddList, WorkerState};
use std::{
    sync::{mpsc, Arc},
    thread,
    time::Duration,
};
use tailnet_desk_protocol::DesktopKind;
use windows::Win32::UI::{
    Input::KeyboardAndMouse::{
        RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT,
    },
    WindowsAndMessaging::{PeekMessageW, MSG, PM_REMOVE, WM_HOTKEY},
};

pub(super) fn ticks() -> u32 {
    // SAFETY: No arguments. WM_HOTKEY timestamps use the same wrapping clock.
    unsafe { windows::Win32::System::SystemInformation::GetTickCount() }
}

pub(super) fn after(time: u32, previous: u32) -> bool {
    time.wrapping_sub(previous) as i32 > 0
}

pub(super) struct Hotkey(mpsc::Sender<()>, Option<thread::JoinHandle<()>>);

impl Hotkey {
    pub(super) fn start(state: &Arc<WorkerState>, session: &TempVddList) -> Option<Self> {
        let state = Arc::downgrade(state);
        let session = Arc::downgrade(session);
        let (stop, rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("svc-privacy-hotkey".into())
            .spawn(move || {
                let mut registered = false;
                loop {
                    if !registered && tailnet_desk_input::attach_thread_to_default_desktop().is_ok()
                    {
                        // SAFETY: No HWND. This thread owns and drains its own message queue.
                        registered = unsafe {
                            RegisterHotKey(
                                None,
                                1,
                                MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT,
                                u32::from(b'P'),
                            )
                            .is_ok()
                        };
                    }
                    let wait = if registered { 50 } else { 1000 };
                    if !matches!(
                        rx.recv_timeout(Duration::from_millis(wait)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        break;
                    }
                    if !registered {
                        continue;
                    }
                    let mut event = MSG::default();
                    // SAFETY: Only read WM_HOTKEY records into initialized thread-local storage.
                    if unsafe {
                        PeekMessageW(&mut event, None, WM_HOTKEY, WM_HOTKEY, PM_REMOVE).as_bool()
                    } && event.wParam.0 == 1
                        && crate::console_desktop() == DesktopKind::Default
                    {
                        let (Some(state), Some(session)) = (state.upgrade(), session.upgrade())
                        else {
                            break;
                        };
                        if !state.set_privacy(None, Some((&session, event.time))) {
                            break;
                        }
                    }
                }
                if registered {
                    // SAFETY: Matching thread registration, no foreign window handle.
                    unsafe {
                        let _ = UnregisterHotKey(None, 1);
                    }
                }
                let _ = tailnet_desk_input::release_thread_desktop();
            })
            .ok()?;
        Some(Self(stop, Some(thread)))
    }
}
impl Drop for Hotkey {
    fn drop(&mut self) {
        let _ = self.0.send(());
        if let Some(worker) = self.1.take() {
            let _ = worker.join();
        }
    }
}
