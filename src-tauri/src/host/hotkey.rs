//! Register only on the active interactive Default desktop. No launcher dependency.
use super::privacy;
use crate::state::{AppState, R};
use std::{sync::mpsc, thread, time::Duration};
use tailnet_desk_protocol::DesktopKind;
use tailnet_desk_service::shortcut::{Ignored, Registration};
use tauri::Manager;
use windows::Win32::UI::{
    Input::KeyboardAndMouse::{
        RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT,
    },
    WindowsAndMessaging::{PeekMessageW, MSG, PM_REMOVE, WM_HOTKEY},
};

pub(crate) fn ticks() -> u32 {
    // SAFETY: No arguments. WM_HOTKEY timestamps use the same wrapping clock.
    unsafe { windows::Win32::System::SystemInformation::GetTickCount() }
}

pub(super) fn after(time: u32, previous: u32) -> bool {
    time.wrapping_sub(previous) as i32 > 0
}

/// Nobody pauses and resumes this fast, in milliseconds. But a key or a click that the viewer
/// made before the pause can still arrive.
const RESUME_AFTER: u32 = 500;

pub(super) fn too_soon(time: u32, paused_at: u32) -> bool {
    time.wrapping_sub(paused_at) < RESUME_AFTER
}

fn pressed(app: &tauri::AppHandle, key: (&str, u32)) -> R<()> {
    let state = app.state::<AppState>();
    let info = privacy::toggle(&state, key)?;
    if let Some(info) = info {
        super::session_changed(app, &info);
    }
    Ok(())
}

pub(super) struct Hotkey(mpsc::Sender<()>, Option<thread::JoinHandle<()>>);

impl Hotkey {
    pub(super) fn start(app: tauri::AppHandle, id: String) -> Option<Self> {
        let (stop, rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("td-privacy-hotkey".into())
            .spawn(move || {
                let mut registration = Registration::default();
                loop {
                    registration.attempt(|| {
                        tailnet_desk_input::attach_thread_to_default_desktop()
                            .map_err(|e| e.to_string())?;
                        // SAFETY: No HWND. This thread owns and drains its own message queue.
                        unsafe {
                            RegisterHotKey(
                                None,
                                1,
                                MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT,
                                u32::from(b'P'),
                            )
                        }
                        .map_err(|e| e.to_string())
                    });
                    let wait = if registration.is_done() { 50 } else { 1000 };
                    if !matches!(
                        rx.recv_timeout(Duration::from_millis(wait)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        break;
                    }
                    if !registration.is_done() {
                        continue;
                    }
                    let mut event = MSG::default();
                    // SAFETY: Only read WM_HOTKEY records into initialized thread-local storage.
                    if unsafe {
                        PeekMessageW(&mut event, None, WM_HOTKEY, WM_HOTKEY, PM_REMOVE).as_bool()
                    } && event.wParam.0 == 1
                    {
                        if tailnet_desk_service::query_active_input_desktop().ok()
                            != Some(DesktopKind::Default)
                        {
                            Ignored::OtherDesktop.log();
                            continue;
                        }
                        // A refusal must not end this thread: the next press may pause.
                        crate::report(&app, pressed(&app, (&id, event.time)));
                    }
                }
                if registration.is_done() {
                    // SAFETY: Matching thread registration, no foreign window handle.
                    unsafe {
                        let _ = UnregisterHotKey(None, 1);
                    }
                }
                let _ = tailnet_desk_input::release_thread_desktop();
            })
            .map_err(|error| tracing::warn!(%error, "the pause shortcut could not start"))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_ordering_and_resume_cooldown_handle_u32_wraparound() {
        // Equal or earlier timestamps are never "after"; forward wraparound across u32::MAX is.
        assert!(!after(0, 0));
        assert!(!after(100, 100));
        assert!(after(101, 100));
        assert!(!after(99, 100));
        assert!(after(0, u32::MAX));
        assert!(after(10, u32::MAX - 5));
        assert!(!after(u32::MAX, 0));
        assert!(after(i32::MAX as u32, 0));
        assert!(!after(0x8000_0000, 0));

        // 500 ms resume guard is strict (< 500) and survives u32::MAX wraparound.
        assert!(too_soon(1000, 1000));
        assert!(too_soon(1499, 1000));
        assert!(!too_soon(1500, 1000));
        let paused_at = u32::MAX - 199;
        assert!(too_soon(0, paused_at));
        assert!(too_soon(299, paused_at));
        assert!(!too_soon(300, paused_at));
        assert!(!too_soon(paused_at - 1, paused_at));
    }
}
