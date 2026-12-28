//! Drag one existing file with OLE, as Explorer does. Copy is the only effect offered.
//!
//! `drag_out` follows the real mouse. `drop_at` needs no mouse button at all: it drives the
//! drag loop with posted moves, so an interrupted drop can never leave a button held down.
use std::{
    cell::Cell,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use windows::{
    core::{implement, HRESULT, HSTRING},
    Win32::{
        Foundation::{
            BOOL, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, LPARAM, POINT,
            S_OK, WPARAM,
        },
        Graphics::Gdi::ScreenToClient,
        System::{
            Com::IDataObject,
            Ole::{
                DoDragDrop, IDropSource, IDropSource_Impl, OleInitialize, OleUninitialize,
                DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE,
            },
            SystemServices::{MK_LBUTTON, MK_MBUTTON, MK_RBUTTON, MODIFIERKEYS_FLAGS},
            Threading::GetCurrentThreadId,
        },
        UI::{
            Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON},
            Shell::{BHID_DataObject, IShellItem, SHCreateItemFromParsingName},
            WindowsAndMessaging::{
                GetCursorPos, GetGUIThreadInfo, GetSystemMetrics, PostMessageW, SetCursorPos,
                GUITHREADINFO, SM_SWAPBUTTON, WM_MOUSEMOVE,
            },
        },
    },
};

const FAILED: &str = "Cannot drag the file";
/// Web-based targets answer from another process, so the first answers can be stale.
const SETTLE: Duration = Duration::from_millis(150);
const ACCEPT_TIMEOUT: Duration = Duration::from_millis(2500);
/// Time for a slow target to finish its own drop handler.
const GIVE_UP: Duration = Duration::from_secs(5);

struct Ole;

impl Ole {
    fn start() -> Result<Self, &'static str> {
        // SAFETY: Balanced by Drop on this same thread. Ole is never sent elsewhere.
        unsafe { OleInitialize(None) }.map_err(|_| FAILED)?;
        Ok(Self)
    }
}

impl Drop for Ole {
    fn drop(&mut self) {
        // SAFETY: Pairs with the successful OleInitialize in start.
        unsafe { OleUninitialize() };
    }
}

fn data(path: &Path) -> Result<IDataObject, &'static str> {
    let text = path.to_str().ok_or(FAILED)?;
    let text = text.strip_prefix(r"\\?\").unwrap_or(text);
    // SAFETY: The string outlives the call. The shell item owns everything it returns.
    unsafe {
        let item: IShellItem =
            SHCreateItemFromParsingName(&HSTRING::from(text), None).map_err(|_| FAILED)?;
        item.BindToHandler(None, &BHID_DataObject)
            .map_err(|_| FAILED)
    }
}

/// The user's own drag: release drops, Escape or another button cancels.
#[implement(IDropSource)]
struct Held {
    pressed: Cell<bool>,
}

fn follow(escape: bool, keys: MODIFIERKEYS_FLAGS, pressed: &Cell<bool>) -> HRESULT {
    if escape || keys.0 & (MK_RBUTTON.0 | MK_MBUTTON.0) != 0 {
        return DRAGDROP_S_CANCEL;
    }
    if keys.0 & MK_LBUTTON.0 != 0 {
        pressed.set(true);
        S_OK
    } else if pressed.get() {
        DRAGDROP_S_DROP
    } else {
        // Released before the loop began. Never drop by accident.
        DRAGDROP_S_CANCEL
    }
}

impl IDropSource_Impl for Held_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        follow(escape.as_bool(), keys, &self.pressed)
    }
    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// Call on the UI thread while the primary button is down. `Ok(false)` means nothing took it.
pub fn drag_out(path: &Path) -> Result<bool, &'static str> {
    let _ole = Ole::start()?;
    let data = data(path)?;
    // SAFETY: Plain input state queries.
    let down = unsafe {
        let button = if GetSystemMetrics(SM_SWAPBUTTON) != 0 {
            VK_RBUTTON
        } else {
            VK_LBUTTON
        };
        GetAsyncKeyState(i32::from(button.0)) < 0
    };
    if !down {
        return Ok(false);
    }
    let source: IDropSource = Held {
        pressed: Cell::new(false),
    }
    .into();
    let mut effect = DROPEFFECT_NONE;
    // SAFETY: Both objects and the output live through this modal call.
    let result = unsafe { DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect) };
    result.ok().map_err(|_| FAILED)?;
    Ok(result == DRAGDROP_S_DROP && effect.0 & DROPEFFECT_COPY.0 != 0)
}

/// Drops once the window under the pointer keeps offering to copy, or gives up.
#[implement(IDropSource)]
struct Settled {
    started: Instant,
    accepting: Cell<Option<Instant>>,
}

fn settle(escape: bool, now: Instant, started: Instant, accepting: Option<Instant>) -> HRESULT {
    if escape {
        DRAGDROP_S_CANCEL
    } else if accepting.is_some_and(|since| now.saturating_duration_since(since) >= SETTLE) {
        DRAGDROP_S_DROP
    } else if now.saturating_duration_since(started) >= ACCEPT_TIMEOUT {
        DRAGDROP_S_CANCEL
    } else {
        S_OK
    }
}

impl IDropSource_Impl for Settled_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, _: MODIFIERKEYS_FLAGS) -> HRESULT {
        settle(
            escape.as_bool(),
            Instant::now(),
            self.started,
            self.accepting.get(),
        )
    }
    fn GiveFeedback(&self, effect: DROPEFFECT) -> HRESULT {
        self.accepting.set(if effect.0 & DROPEFFECT_COPY.0 == 0 {
            None
        } else {
            self.accepting.get().or_else(|| Some(Instant::now()))
        });
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// OLE only advances on input to its hidden capture window. Without a pressed button no real
/// input arrives there, so post the moves ourselves.
fn pump(thread: u32, x: i32, y: i32, stop: &AtomicBool) {
    let end = Instant::now() + GIVE_UP;
    let mut nudge = 0;
    while !stop.load(Ordering::Acquire) && Instant::now() < end {
        nudge ^= 1;
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: Every pointer is a live local. Posting to a stale window only fails.
        unsafe {
            let _ = SetCursorPos(x + nudge, y);
            if GetGUIThreadInfo(thread, &mut info).is_ok() && !info.hwndCapture.is_invalid() {
                let mut at = POINT { x, y };
                let _ = GetCursorPos(&mut at);
                let _ = ScreenToClient(info.hwndCapture, &mut at);
                let packed = (at.y as u16 as u32) << 16 | at.x as u16 as u32;
                let _ = PostMessageW(
                    info.hwndCapture,
                    WM_MOUSEMOVE,
                    WPARAM(MK_LBUTTON.0 as usize),
                    LPARAM(packed as i32 as isize),
                );
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    // SAFETY: Undo the last nudge.
    let _ = unsafe { SetCursorPos(x, y) };
}

/// Blocking. Drops the file at a physical screen position of the current desktop, on a thread
/// of its own. `Ok(false)` means the window there does not take files.
pub fn drop_at(path: &Path, x: i32, y: i32) -> Result<bool, &'static str> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let _ole = Ole::start()?;
                let data = data(path)?;
                // SAFETY: A plain cursor move. It fails when this desktop has no input.
                unsafe { SetCursorPos(x, y) }.map_err(|_| FAILED)?;
                let source: IDropSource = Settled {
                    started: Instant::now(),
                    accepting: Cell::new(None),
                }
                .into();
                let mut effect = DROPEFFECT_NONE;
                let stop = AtomicBool::new(false);
                // SAFETY: Reads the ID of this thread.
                let thread = unsafe { GetCurrentThreadId() };
                let result = std::thread::scope(|inner| {
                    inner.spawn(|| pump(thread, x, y, &stop));
                    // SAFETY: Both objects and the output live through this modal call.
                    let result =
                        unsafe { DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect) };
                    stop.store(true, Ordering::Release);
                    result
                });
                result.ok().map_err(|_| FAILED)?;
                // The target had offered to copy. Some report no effect after a finished drop.
                Ok(result == DRAGDROP_S_DROP)
            })
            .join()
            .map_err(|_| FAILED)?
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_drag_drops_only_after_a_seen_press() {
        let none = MODIFIERKEYS_FLAGS(0);
        assert_eq!(follow(false, none, &Cell::new(false)), DRAGDROP_S_CANCEL);
        let pressed = Cell::new(false);
        assert_eq!(follow(false, MK_LBUTTON, &pressed), S_OK);
        assert_eq!(follow(true, MK_LBUTTON, &pressed), DRAGDROP_S_CANCEL);
        let both = MODIFIERKEYS_FLAGS(MK_LBUTTON.0 | MK_RBUTTON.0);
        assert_eq!(follow(false, both, &pressed), DRAGDROP_S_CANCEL);
        assert_eq!(follow(false, none, &pressed), DRAGDROP_S_DROP);
    }

    #[test]
    fn a_remote_drop_waits_for_a_steady_offer_and_gives_up() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        assert_eq!(settle(false, at(10), start, None), S_OK);
        assert_eq!(settle(false, at(100), start, Some(at(10))), S_OK);
        assert_eq!(settle(false, at(160), start, Some(at(10))), DRAGDROP_S_DROP);
        assert_eq!(
            settle(true, at(160), start, Some(at(10))),
            DRAGDROP_S_CANCEL
        );
        assert_eq!(settle(false, at(2500), start, None), DRAGDROP_S_CANCEL);
    }

    #[test]
    fn the_shell_provides_the_file_and_rejects_a_missing_one() {
        use windows::Win32::System::{
            Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL},
            Ole::CF_HDROP,
        };
        std::thread::spawn(|| {
            let _ole = Ole::start().unwrap();
            let format = FORMATETC {
                cfFormat: CF_HDROP.0,
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            };
            let exe = std::env::current_exe().unwrap();
            let verbatim = std::path::PathBuf::from(format!(r"\\?\{}", exe.display()));
            for path in [&exe, &verbatim] {
                // SAFETY: The format is a live local and carries no device pointer.
                assert_eq!(unsafe { data(path).unwrap().QueryGetData(&format) }, S_OK);
            }
            assert!(data(&exe.with_file_name("missing file.txt")).is_err());
        })
        .join()
        .unwrap();
    }

    /// Accepts or refuses every drag, and reports the dropped path.
    #[implement(windows::Win32::System::Ole::IDropTarget)]
    struct Target {
        accept: bool,
        dropped: std::sync::mpsc::Sender<String>,
    }

    impl Target {
        fn offer(&self, effect: *mut DROPEFFECT) -> windows::core::Result<()> {
            // SAFETY: OLE passes a valid pointer for the duration of each call.
            unsafe {
                *effect = if self.accept {
                    DROPEFFECT_COPY
                } else {
                    DROPEFFECT_NONE
                }
            };
            Ok(())
        }
    }

    impl windows::Win32::System::Ole::IDropTarget_Impl for Target_Impl {
        fn DragEnter(
            &self,
            _: Option<&IDataObject>,
            _: MODIFIERKEYS_FLAGS,
            _: &windows::Win32::Foundation::POINTL,
            effect: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            self.offer(effect)
        }
        fn DragOver(
            &self,
            _: MODIFIERKEYS_FLAGS,
            _: &windows::Win32::Foundation::POINTL,
            effect: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            self.offer(effect)
        }
        fn DragLeave(&self) -> windows::core::Result<()> {
            Ok(())
        }
        fn Drop(
            &self,
            data: Option<&IDataObject>,
            _: MODIFIERKEYS_FLAGS,
            _: &windows::Win32::Foundation::POINTL,
            effect: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            use windows::Win32::{
                System::{
                    Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL},
                    Ole::{ReleaseStgMedium, CF_HDROP},
                },
                UI::Shell::{DragQueryFileW, HDROP},
            };
            let format = FORMATETC {
                cfFormat: CF_HDROP.0,
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            };
            let mut path = [0u16; 1024];
            // SAFETY: The medium stays alive until it is released once, after the read.
            let len = unsafe {
                let mut medium = data.unwrap().GetData(&format)?;
                let len = DragQueryFileW(HDROP(medium.u.hGlobal.0), 0, Some(&mut path));
                ReleaseStgMedium(&mut medium);
                len as usize
            };
            let _ = self.dropped.send(String::from_utf16_lossy(&path[..len]));
            self.offer(effect)
        }
    }

    /// Drop onto a small window of our own and return the outcome with the received path.
    fn drop_on_own_window(accept: bool) -> (Result<bool, &'static str>, Option<String>) {
        use windows::{
            core::w,
            Win32::{
                System::Ole::{IDropTarget, RegisterDragDrop, RevokeDragDrop},
                UI::WindowsAndMessaging::{
                    CreateWindowExW, DestroyWindow, DispatchMessageW, PeekMessageW, MSG, PM_REMOVE,
                    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
                },
            },
        };
        let (dropped, received) = std::sync::mpsc::channel();
        let (ready, shown) = std::sync::mpsc::channel();
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _ole = Ole::start().unwrap();
                let target: IDropTarget = Target { accept, dropped }.into();
                // SAFETY: The window, its registration and its messages stay on this thread.
                unsafe {
                    let window = CreateWindowExW(
                        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                        w!("STATIC"),
                        w!("TailnetDesk drop test"),
                        WS_POPUP | WS_VISIBLE,
                        40,
                        40,
                        120,
                        80,
                        None,
                        None,
                        None,
                        None,
                    )
                    .unwrap();
                    RegisterDragDrop(window, &target).unwrap();
                    ready.send(()).unwrap();
                    let mut msg = MSG::default();
                    while !stop.load(Ordering::Acquire) {
                        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                            DispatchMessageW(&msg);
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    let _ = RevokeDragDrop(window);
                    let _ = DestroyWindow(window);
                }
            });
            shown.recv().unwrap();
            let result = drop_at(&std::env::current_exe().unwrap(), 100, 80);
            stop.store(true, Ordering::Release);
            (result, received.recv_timeout(Duration::from_secs(1)).ok())
        })
    }

    #[test]
    #[ignore = "briefly moves the pointer on an interactive desktop"]
    fn isolated_drop_reaches_a_window_and_respects_a_refusal() {
        let mut before = POINT::default();
        // SAFETY: Plain cursor query. The position is restored below.
        unsafe { GetCursorPos(&mut before) }.unwrap();
        let started = Instant::now();
        let accepted = drop_on_own_window(true);
        let took = started.elapsed();
        let refused = drop_on_own_window(false);
        // SAFETY: Plain cursor move.
        let _ = unsafe { SetCursorPos(before.x, before.y) };
        let exe = std::env::current_exe().unwrap();
        assert_eq!(accepted, (Ok(true), Some(exe.to_str().unwrap().to_owned())));
        assert_eq!(refused, (Ok(false), None));
        println!("dropped in {took:?}");
    }
}
