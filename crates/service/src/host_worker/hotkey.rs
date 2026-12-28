//! Register only on the active interactive Default desktop. No launcher dependency.
use super::{TempVddList, WorkerState};
use crate::shortcut::{Ignored, Registration};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};
use tailnet_desk_protocol::{DesktopKind, ServiceIpcRequest, ServiceIpcResponse};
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

/// Pauses the session at once. To resume it, `resume` asks the service like a click in the
/// app does. `false`: the session is over.
pub(super) fn pressed(
    state: &WorkerState,
    session: &TempVddList,
    time: u32,
    resume: impl FnOnce(String, u64),
) -> bool {
    let paused = {
        let inner = state.inner.lock().unwrap_or_else(|p| p.into_inner());
        let active = inner.active.as_ref();
        let Some(active) = active.filter(|a| Arc::ptr_eq(session, &a.temporary_vdd)) else {
            return false;
        };
        let id = || active.summary.session_id.clone();
        let paused = active.privacy.paused();
        paused.then(|| (id(), active.pause, active.paused_at))
    };
    match paused {
        Some((id, pause, paused_at)) => {
            // A key already queued when the host paused cannot resume sharing.
            if !after(time, paused_at) {
                Ignored::BeforePause.log();
            } else if too_soon(time, paused_at) {
                Ignored::TooSoon.log();
            } else {
                resume(id, pause);
            }
            true
        }
        None => state.set_privacy(Some(true), Some((session, time))),
    }
}

/// The service ends what was unlocked in the pause, and then tells this worker to resume. It
/// may take a while, and this thread has to end with the session. By then someone can have
/// resumed and paused again, so the request is for this `pause` only.
fn ask_to_resume(asking: &Asking, session_id: String, pause: u64) {
    let Some(question) = asking.begin(pause) else {
        Ignored::AskedAlready.log();
        return;
    };
    let asked = thread::Builder::new()
        .name("svc-privacy-resume".into())
        .spawn(move || {
            let request = ServiceIpcRequest::SetHostPrivacyPaused {
                paused: false,
                session_id: Some(session_id),
                pause: Some(pause),
            };
            let answer = crate::ServiceIpcClient::default_pipe().request(&request);
            if !matches!(answer, Ok(ServiceIpcResponse::Ack { ok: true, .. })) {
                tracing::warn!("sharing was not resumed by the shortcut");
            }
            drop(question);
        });
    if asked.is_err() {
        tracing::warn!("the shortcut could not ask to resume sharing");
    }
}

/// The pause of this session that the service is asked about, or 0. More keys do not ask
/// about it again. An answer that is still missing for an earlier one holds up nothing.
#[derive(Clone, Default)]
pub(super) struct Asking(Arc<AtomicU64>);

pub(super) struct Question(Asking, u64);

impl Asking {
    pub(super) fn begin(&self, pause: u64) -> Option<Question> {
        let before = self.0.swap(pause, Ordering::AcqRel);
        (before != pause).then(|| Question(self.clone(), pause))
    }
}

impl Drop for Question {
    fn drop(&mut self) {
        let Self(asking, pause) = self;
        // A later pause may be asked about by now.
        let _ = (asking.0).compare_exchange(*pause, 0, Ordering::AcqRel, Ordering::Acquire);
    }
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
                let mut registration = Registration::default();
                let asking = Asking::default();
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
                        if crate::console_desktop() != DesktopKind::Default {
                            Ignored::OtherDesktop.log();
                            continue;
                        }
                        let ask = |id, pause| ask_to_resume(&asking, id, pause);
                        let live = state.upgrade().zip(session.upgrade());
                        if !live.is_some_and(|(state, session)| {
                            pressed(&state, &session, event.time, ask)
                        }) {
                            Ignored::NoSession.log();
                            break;
                        }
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
    fn a_press_while_the_service_is_still_asked_is_logged() {
        let asking = Asking::default();
        let _slow = asking.begin(1).unwrap();
        let lines = crate::log_file::logged(|| ask_to_resume(&asking, String::new(), 1));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("still asked"), "{lines:?}");
    }

    #[test]
    fn a_missing_answer_holds_up_neither_another_pause_nor_another_session() {
        let (one, other) = (Asking::default(), Asking::default());
        let slow = one.begin(1).unwrap();
        assert!(one.begin(1).is_none(), "one request is enough");
        assert!(other.begin(1).is_some());
        // Somebody has resumed and paused again. The answer for the old pause comes later.
        let current = one.begin(2).unwrap();
        drop(slow);
        assert!(one.begin(2).is_none());
        // It was refused, for example. The user can try again.
        drop(current);
        assert!(one.begin(2).is_some());
    }
}
