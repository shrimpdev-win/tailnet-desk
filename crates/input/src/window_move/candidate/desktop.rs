//! Exercise a visible, independently pumped Win32 frame without exposing it
//! on the interactive desktop or disturbing the user's foreground window.
use super::{Candidate, Identity};
use crate::window_move::{
    geometry::{connected_screens, Screen},
    Location, Permit, WindowMoveError, COMMAND_TIMEOUT,
};
use std::{
    cell::Cell,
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
        Foundation::{HANDLE, HWND, RECT},
        System::Threading::GetCurrentThreadId,
        UI::{
            Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled},
            WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, DispatchMessageW, GetAncestor, GetClientRect,
                IsIconic, IsWindowVisible, IsZoomed, PeekMessageW, SetWindowDisplayAffinity,
                SetWindowLongPtrW, ShowWindow, GA_ROOT, GA_ROOTOWNER, GWLP_HWNDPARENT, MSG,
                PM_REMOVE, SHOW_WINDOW_CMD, SW_MINIMIZE, SW_RESTORE, SW_SHOWMAXIMIZED,
                SW_SHOWNOACTIVATE, SW_SHOWNORMAL, WDA_MONITOR, WDA_NONE, WINDOW_EX_STYLE,
                WINDOW_STYLE, WS_DISABLED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
                WS_OVERLAPPEDWINDOW, WS_POPUP,
            },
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
    fn OpenDesktopW(name: *const u16, flags: u32, inherit: i32, access: u32) -> HANDLE;
    fn GetThreadDesktop(id: u32) -> HANDLE;
    fn SetThreadDesktop(desktop: HANDLE) -> i32;
    fn CloseDesktop(desktop: HANDLE) -> i32;
}

#[test]
#[ignore = "needs two monitors and a non-elevated Windows console; never switches the active desktop"]
fn real_window_survives_minimize_restore_and_remaximize() {
    on_private_desktop(Scenario::Maximized);
}

#[test]
#[ignore = "needs two monitors and a non-elevated Windows console; never switches the active desktop"]
fn real_window_confirms_delayed_normal_move_before_undo() {
    on_private_desktop(Scenario::DelayedNormal);
}

#[test]
#[ignore = "needs two monitors and a non-elevated Windows console; never switches the active desktop"]
fn real_window_waits_for_owner_after_frame_arrives() {
    on_private_desktop(Scenario::BusyAfterMove);
}

#[test]
#[ignore = "needs two monitors and a non-elevated Windows console; never switches the active desktop"]
fn real_owned_popup_moves_without_its_owner() {
    on_private_desktop(Scenario::OwnedPopup);
}

enum Scenario {
    Maximized,
    DelayedNormal,
    BusyAfterMove,
    OwnedPopup,
}

const CHAT_SIZE: (i32, i32) = (360, 440);

enum FrameCommand {
    Show(SHOW_WINDOW_CMD),
    PausePump(mpsc::Sender<()>),
    OpenPopup(WINDOW_EX_STYLE, WINDOW_STYLE, (i32, i32)),
    EnableOwner(bool),
    DetachPopup,
}

fn on_private_desktop(scenario: Scenario) {
    // User32 may retain a desktop association after the last window thread
    // exits. Only the child attaches; the parent owns and closes the desktop.
    const CHILD: &str = "TD_PRIVATE_MOVE_DESKTOP";
    const ACCESS: u32 = 0xcf;
    let desktop_name = |id: u64| HSTRING::from(format!("TailnetDesk-move-test-{id}"));
    if let Ok(id) = std::env::var(CHILD) {
        let name = desktop_name(id.parse().unwrap());
        // SAFETY: The parent keeps this private desktop alive. The child owns
        // its non-inherited handle until process exit, including User32 teardown.
        let desktop = unsafe { OpenDesktopW(name.as_ptr(), 0, 0, ACCESS) };
        assert!(!desktop.is_invalid(), "{}", std::io::Error::last_os_error());
        check_placement(desktop.0 as usize, scenario);
        return;
    }
    // SAFETY: Query only. Concurrent tests must not share a desktop.
    let tid = unsafe { GetCurrentThreadId() };
    let id = (u64::from(std::process::id()) << 32) | u64::from(tid);
    let name = desktop_name(id);
    // SAFETY: Borrow our test thread's own desktop until it has been restored.
    let previous = unsafe { GetThreadDesktop(tid) };
    assert!(!previous.is_invalid());
    // SAFETY: Private desktop with window, observation and hook access only.
    // It has no DESKTOP_SWITCHDESKTOP access and is never made interactive.
    let desktop = unsafe {
        CreateDesktopW(
            name.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            ACCESS,
            std::ptr::null(),
        )
    };
    assert!(!desktop.is_invalid());
    // SAFETY: This thread owns no windows or hooks.
    assert_ne!(unsafe { SetThreadDesktop(previous) }, 0);
    let test = thread::current();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test.name().unwrap(), "--ignored", "--nocapture"])
        .env(CHILD, id.to_string())
        .output();
    // SAFETY: The parent never attached a thread to this handle and the
    // placement process has exited. Do not hide an unsuccessful close.
    assert_ne!(
        unsafe { CloseDesktop(desktop) },
        0,
        "{}",
        std::io::Error::last_os_error()
    );
    let output = output.unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{stderr}"
    );
    eprint!("{stderr}");
}

fn attach(id: usize) -> impl Drop {
    // SAFETY: This fresh thread owns no windows or hooks. No test below
    // creates a window unless it is attached to the private desktop.
    assert_ne!(unsafe { SetThreadDesktop(HANDLE(id as *mut _)) }, 0);
    crate::win32::physical_dpi().unwrap()
}

fn check_placement(id: usize, scenario: Scenario) {
    let owned = matches!(scenario, Scenario::OwnedPopup);
    let delayed = matches!(scenario, Scenario::DelayedNormal | Scenario::BusyAfterMove);
    let pause_after_move = matches!(scenario, Scenario::BusyAfterMove);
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
                let main = CreateWindowExW(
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
                let _ = ShowWindow(main, SW_SHOWNORMAL);
                if !delayed && !owned {
                    let _ = ShowWindow(main, SW_SHOWMAXIMIZED);
                }
                ready.send(main.0 as usize).unwrap();
                // No caption or resize frame: the popup owns its entire client
                // surface, as a custom-drawn chat window would.
                let open_popup = |extended, style, (width, height)| {
                    let popup = CreateWindowExW(
                        extended,
                        w!("STATIC"),
                        w!("TailnetDesk chat test"),
                        WS_POPUP | style,
                        source.origin_x + 110,
                        source.origin_y + 110,
                        width,
                        height,
                        main,
                        None,
                        None,
                        None,
                    )
                    .unwrap();
                    let _ = ShowWindow(popup, SW_SHOWNOACTIVATE);
                    ready.send(popup.0 as usize).unwrap();
                    popup
                };
                let hwnd = if owned {
                    open_popup(
                        WINDOW_EX_STYLE::default(),
                        WINDOW_STYLE::default(),
                        CHAT_SIZE,
                    )
                } else {
                    main
                };
                let mut msg = MSG::default();
                let mut pause_on_arrival = None;
                loop {
                    match commands.recv_timeout(Duration::from_millis(5)) {
                        Ok(FrameCommand::Show(cmd)) => {
                            let _ = ShowWindow(hwnd, cmd);
                            ready.send(hwnd.0 as usize).unwrap();
                        }
                        Ok(FrameCommand::PausePump(armed)) => {
                            if pause_after_move {
                                pause_on_arrival = Some(Screen::resolve(destination).unwrap());
                                armed.send(()).unwrap();
                            } else {
                                // Keep the actual async position request queued past the old
                                // 550 ms confirmation cutoff, within the command deadline.
                                armed.send(()).unwrap();
                                thread::sleep(Duration::from_millis(650));
                            }
                        }
                        Ok(FrameCommand::OpenPopup(extended, style, size)) => {
                            open_popup(extended, style, size);
                        }
                        Ok(FrameCommand::EnableOwner(enabled)) => {
                            let _ = EnableWindow(main, enabled);
                            assert_eq!(IsWindowEnabled(main).as_bool(), enabled);
                            ready.send(main.0 as usize).unwrap();
                        }
                        Ok(FrameCommand::DetachPopup) => {
                            assert_eq!(
                                SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, 0),
                                main.0 as isize
                            );
                            assert_eq!(GetAncestor(hwnd, GA_ROOTOWNER), hwnd);
                            ready.send(hwnd.0 as usize).unwrap();
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&msg);
                    }
                    if pause_on_arrival.is_some_and(|screen| screen.contains(hwnd)) {
                        // The frame is already in place, but the first 100 ms
                        // responsiveness probe cannot succeed until we pump again.
                        pause_on_arrival = None;
                        thread::sleep(Duration::from_millis(300));
                        ready.send(hwnd.0 as usize).unwrap();
                    }
                }
                if owned {
                    DestroyWindow(hwnd).unwrap();
                }
                // Destroying the frame also destroys its remaining owned popups.
                DestroyWindow(main).unwrap();
            }
        });
        let receive = || HWND(frame.recv_timeout(Duration::from_secs(5)).unwrap() as *mut _);
        let main = receive();
        let hwnd = if owned { receive() } else { main };
        let original_owner = owned.then(|| {
            assert_eq!(Identity::read(main).unwrap().pid, std::process::id());
            // SAFETY: Query only the two handles supplied by our private GUI thread.
            unsafe {
                assert_ne!(hwnd, main);
                assert_eq!(GetAncestor(hwnd, GA_ROOT), hwnd);
                assert_eq!(GetAncestor(hwnd, GA_ROOTOWNER), main);
            }
            Location::capture(&monitors, main).unwrap()
        });
        let check_owner = || {
            if let Some(original) = &original_owner {
                let current = Location::capture(&monitors, main).unwrap();
                assert_eq!(current.display.id, source.id);
                assert_eq!(current.placement, original.placement);
            }
        };
        let bind = || {
            assert_eq!(Identity::read(hwnd).unwrap().pid, std::process::id());
            let window = Candidate::bind(hwnd).unwrap();
            assert_eq!(window.hwnd, hwnd);
            window.check(false).unwrap();
            window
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
        let outbound = if delayed {
            assert!(start.placement.restore.is_none());
            let owner = show.clone();
            let requested = Cell::new(false);
            Permit {
                allowed: Box::new(move || {
                    // Arm only after the WM_NULL responsiveness check, immediately
                    // before the first SetWindowPos. Never pause a DPI correction.
                    if !requested.replace(true) {
                        let (armed, ack) = mpsc::channel();
                        owner.send(FrameCommand::PausePump(armed)).unwrap();
                        ack.recv_timeout(Duration::from_secs(1)).unwrap();
                    }
                    true
                }),
                ..permit()
            }
        } else {
            permit()
        };
        // Undo uses the same placement path without requiring the test window
        // to own the user's foreground. It also requires an exact rectangle.
        let confirmed = start.apply(&window, dest, target, true, &outbound).unwrap();
        if pause_after_move {
            // A later capture or undo must not mask a premature success.
            assert_eq!(frame.try_recv().unwrap(), hwnd.0 as usize);
        }
        let moved = Location::capture(&monitors, hwnd).unwrap();
        assert_eq!(moved.display.id, destination.id);
        assert_eq!(moved.placement, target);
        assert_eq!(confirmed, moved.placement);
        check_owner();
        moved.undo(&window, &start, &permit()).unwrap();
        let undone = Location::capture(&monitors, hwnd).unwrap();
        assert_eq!(undone.placement, start.placement);
        assert_eq!(undone.display.id, source.id);
        check_owner();
        if owned {
            let enable_owner = |enabled| {
                show.send(FrameCommand::EnableOwner(enabled)).unwrap();
                assert_eq!(receive(), main);
            };
            // A modal transition after selection must close the write gate.
            enable_owner(false);
            assert_eq!(
                window.before_write(true, false),
                Err(WindowMoveError::NoWindow)
            );
            drop(window);
            let rejected = |popup| {
                assert_eq!(
                    Candidate::bind(popup).and_then(|candidate| candidate.check(false)),
                    Err(WindowMoveError::NoWindow)
                );
            };
            rejected(hwnd);
            enable_owner(true);
            for (extended, style, size) in [
                (WS_EX_TOOLWINDOW, WINDOW_STYLE::default(), CHAT_SIZE),
                (WS_EX_NOACTIVATE, WINDOW_STYLE::default(), CHAT_SIZE),
                (WS_EX_TRANSPARENT, WINDOW_STYLE::default(), CHAT_SIZE),
                (WINDOW_EX_STYLE::default(), WS_DISABLED, CHAT_SIZE),
                // A same-process message helper without any disqualifying style.
                (WINDOW_EX_STYLE::default(), WINDOW_STYLE::default(), (1, 1)),
            ] {
                show.send(FrameCommand::OpenPopup(extended, style, size))
                    .unwrap();
                let other = receive();
                let mut client = RECT::default();
                // SAFETY: Only read the popup created for this negative case.
                unsafe {
                    assert!(IsWindowVisible(other).as_bool());
                    assert_eq!(GetAncestor(other, GA_ROOTOWNER), main);
                    GetClientRect(other, &mut client).unwrap();
                }
                assert_eq!((client.right, client.bottom), size);
                rejected(other);
            }
            let selected = bind();
            // SAFETY: This is our own top-level frame on the private desktop.
            // Display affinity is only available with compositor support.
            match unsafe { SetWindowDisplayAffinity(main, WDA_MONITOR) } {
                Ok(()) => {
                    let protected = selected.before_write(true, false);
                    // SAFETY: Restore the same test frame before checking the result.
                    unsafe { SetWindowDisplayAffinity(main, WDA_NONE) }.unwrap();
                    assert_eq!(protected, Err(WindowMoveError::Protected));
                    selected.check(false).unwrap();
                }
                Err(error) => eprintln!("Owner display affinity unavailable: {error}"),
            }
            show.send(FrameCommand::DetachPopup).unwrap();
            assert_eq!(receive(), hwnd);
            assert!(matches!(
                selected.before_write(true, false),
                Err(WindowMoveError::Changed | WindowMoveError::NoWindow)
            ));
            check_owner();
            return;
        }
        if delayed {
            return;
        }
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
                show.send(FrameCommand::Show(cmd)).unwrap();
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
