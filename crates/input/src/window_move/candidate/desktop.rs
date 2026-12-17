//! Exercise a visible, independently pumped Win32 frame without exposing it
//! on the interactive desktop or disturbing the user's foreground window.
use super::{Candidate, Identity, Owner, Watch};
use crate::window_move::{
    geometry::{connected_screens, Screen},
    Location, Permit, WindowMoveError, COMMAND_TIMEOUT,
};
use std::{
    ffi::c_void,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, RecvTimeoutError},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{w, HSTRING},
    Win32::{
        Foundation::{ERROR_BUSY, HANDLE, HWND},
        System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, IsIconic, IsWindowVisible, IsZoomed,
            PeekMessageW, ShowWindow, MSG, PM_REMOVE, SW_MINIMIZE, SW_RESTORE, SW_SHOWMAXIMIZED,
            SW_SHOWNORMAL, WS_OVERLAPPEDWINDOW,
        },
    },
};

#[link(name = "user32")]
unsafe extern "system" {
    fn CreateDesktopW(
        name: *const u16,
        device: *const u16,
        devmode: *const c_void,
        flags: u32,
        access: u32,
        security: *const c_void,
    ) -> HANDLE;
    fn GetThreadDesktop(id: u32) -> HANDLE;
    fn SetThreadDesktop(desktop: HANDLE) -> i32;
    fn CloseDesktop(desktop: HANDLE) -> i32;
}

#[test]
#[ignore = "needs two monitors and a non-elevated Windows console; never switches the active desktop"]
fn real_window_survives_minimize_restore_and_remaximize() {
    let name = HSTRING::from(format!("TailnetDesk-move-test-{}", std::process::id()));
    // SAFETY: Borrow our test thread's own desktop until it has been restored.
    let previous = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
    assert!(!previous.is_invalid());
    // SAFETY: Private desktop with window, observation and hook access only.
    // It has no DESKTOP_SWITCHDESKTOP access and is never made interactive.
    let desktop = unsafe {
        CreateDesktopW(
            name.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            0xcf,
            std::ptr::null(),
        )
    };
    assert!(!desktop.is_invalid());
    // SAFETY: This thread owns no windows or hooks.
    assert_ne!(unsafe { SetThreadDesktop(previous) }, 0);
    let id = desktop.0 as usize;
    let result = thread::spawn(move || check_placement(id)).join();
    // SAFETY: Both desktop threads have exited. User32 can still be completing
    // their teardown briefly after the thread handles are signaled.
    let deadline = Instant::now() + Duration::from_secs(2);
    while unsafe { CloseDesktop(desktop) } == 0 {
        let error = std::io::Error::last_os_error();
        assert!(
            error.raw_os_error() == Some(ERROR_BUSY.0 as i32) && Instant::now() < deadline,
            "{error}"
        );
        thread::sleep(Duration::from_millis(25));
    }
    result.unwrap();
}

fn attach(id: usize) -> impl Drop {
    // SAFETY: Only called from fresh test threads while the parent owns this desktop.
    assert_ne!(unsafe { SetThreadDesktop(HANDLE(id as *mut _)) }, 0);
    crate::win32::physical_dpi().unwrap()
}

fn check_placement(id: usize) {
    let _dpi = attach(id);
    let monitors = connected_screens();
    let source = monitors.iter().find(|m| m.is_primary).unwrap();
    let destination = monitors.iter().find(|m| !m.is_primary).unwrap();
    let dest = Screen::resolve(destination).unwrap();
    thread::scope(|threads| {
        let (ready, frame) = mpsc::channel();
        let (show, commands) = mpsc::channel();
        threads.spawn(move || {
            let _dpi = attach(id);
            // SAFETY: Only our private desktop receives this ordinary top-level
            // test window. This thread owns and pumps its queue through teardown.
            unsafe {
                let hwnd = CreateWindowExW(
                    Default::default(),
                    w!("STATIC"),
                    w!("TailnetDesk placement test"),
                    WS_OVERLAPPEDWINDOW,
                    source.origin_x + 60,
                    source.origin_y + 60,
                    460,
                    320,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
                let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
                let _ = ShowWindow(hwnd, SW_SHOWMAXIMIZED);
                ready.send(hwnd.0 as usize).unwrap();
                let mut msg = MSG::default();
                loop {
                    match commands.recv_timeout(Duration::from_millis(5)) {
                        Ok(cmd) => {
                            let _ = ShowWindow(hwnd, cmd);
                            ready.send(hwnd.0 as usize).unwrap();
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&msg);
                    }
                }
                DestroyWindow(hwnd).unwrap();
            }
        });
        let hwnd = HWND(frame.recv_timeout(Duration::from_secs(5)).unwrap() as *mut _);
        let bind = || {
            let identity = Identity::read(hwnd).unwrap();
            assert_eq!(identity.pid, std::process::id());
            Candidate {
                hwnd,
                owner: Owner::open(identity.pid).unwrap(),
                watch: Watch::new(hwnd, identity.pid, identity.tid).unwrap(),
                identity,
            }
        };
        let window = bind();
        let start = Location::capture(&monitors, hwnd).unwrap();
        assert_eq!(start.display.id, source.id);
        start.verify(&window, false).unwrap();
        let target = start.placement.mapped(start.screen, dest).unwrap();
        let permit = || Permit {
            deadline: Instant::now() + COMMAND_TIMEOUT,
            allowed: Box::new(|| true),
        };
        // Undo uses the same placement path without requiring the test window
        // to own the user's foreground. It also requires an exact rectangle.
        start.apply(&window, dest, target, true, &permit()).unwrap();
        let moved = Location::capture(&monitors, hwnd).unwrap();
        assert_eq!(moved.placement, target);
        moved.undo(&window, &start, &permit()).unwrap();
        let undone = Location::capture(&monitors, hwnd).unwrap();
        assert_eq!(undone.placement, start.placement);
        assert_eq!(undone.display.id, source.id);
        start.apply(&window, dest, target, true, &permit()).unwrap();
        window.check(false).unwrap();
        // SAFETY: Only our own desktop's frame receives state changes.
        unsafe {
            assert!(dest.contains(hwnd));
            assert!(IsWindowVisible(hwnd).as_bool());
            assert!(!IsIconic(hwnd).as_bool());
            assert!(IsZoomed(hwnd).as_bool());
            for (cmd, minimized, maximized) in [
                (SW_MINIMIZE, true, false),
                (SW_RESTORE, false, true),
                (SW_RESTORE, false, false),
                (SW_SHOWMAXIMIZED, false, true),
            ] {
                show.send(cmd).unwrap();
                assert_eq!(
                    frame.recv_timeout(Duration::from_secs(3)).unwrap(),
                    hwnd.0 as usize
                );
                assert_eq!(IsIconic(hwnd).as_bool(), minimized);
                assert_eq!(IsZoomed(hwnd).as_bool(), maximized);
                if minimized {
                    assert!(Location::capture(&monitors, hwnd).is_err());
                } else {
                    assert!(IsWindowVisible(hwnd).as_bool());
                    assert!(
                        dest.contains(hwnd),
                        "returned to the wrong monitor after {cmd:?}"
                    );
                }
            }
        }
        drop(window);

        // Simulate revocation after the visual move but before a second
        // Win32 write. The old restore position must not be altered on denial.
        let window = bind();
        let restored = Location::capture(&monitors, hwnd).unwrap();
        restored.verify(&window, false).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let grants = calls.clone();
        let revoke = Permit {
            allowed: Box::new(move || grants.fetch_add(1, Ordering::Relaxed) == 0),
            ..permit()
        };
        let result = restored.undo(&window, &start, &revoke);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(result, Err(WindowMoveError::Unknown));
        let partial = Location::capture(&monitors, hwnd).unwrap();
        assert_eq!(partial.display.id, source.id);
        assert_eq!(partial.placement.restore, restored.placement.restore);
        eprintln!(
            "Verified visible move, undo, minimize/restore, re-maximize and revocation on {} monitors",
            monitors.len()
        );
        drop(show);
    });
}
