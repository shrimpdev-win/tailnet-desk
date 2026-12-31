//! Exercise a visible, independently pumped Win32 frame without exposing it
//! on the interactive desktop or disturbing the user's foreground window.
use super::{Candidate, Identity};
use crate::window_move::{
    geometry::{connected_screens, Screen},
    Location, Permit, WindowMoveError, COMMAND_TIMEOUT, WRITE_RESERVE,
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
        Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        System::Threading::GetCurrentThreadId,
        UI::{
            Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled},
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetAncestor,
                GetClientRect, GetWindowPlacement, IsIconic, IsWindowVisible, IsZoomed,
                PeekMessageW, RegisterClassW, SetWindowDisplayAffinity, SetWindowLongPtrW,
                SetWindowPlacement, ShowWindow, WindowFromPoint, GA_ROOT, GA_ROOTOWNER,
                GWLP_HWNDPARENT, MINMAXINFO, MSG, PM_REMOVE, SHOW_WINDOW_CMD, SIZE_MAXIMIZED,
                SW_MINIMIZE, SW_RESTORE, SW_SHOWMAXIMIZED, SW_SHOWNA, SW_SHOWNOACTIVATE,
                SW_SHOWNORMAL, WDA_MONITOR, WDA_NONE, WINDOWPLACEMENT, WINDOW_EX_STYLE,
                WINDOW_STYLE, WM_GETMINMAXINFO, WM_SIZE, WNDCLASSW, WS_CAPTION, WS_DISABLED,
                WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_OVERLAPPEDWINDOW,
                WS_POPUP, WS_SYSMENU,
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

#[test]
#[ignore = "needs two monitors and a non-elevated Windows console; never switches the active desktop"]
fn real_maximized_undo_with_foreign_restore_and_min_track_size() {
    on_private_desktop(Scenario::ForeignRestoreMinTrack);
}

#[test]
#[ignore = "needs two monitors and a non-elevated Windows console; never switches the active desktop"]
fn real_maximized_electron_reentrant_minmax_move_and_undo() {
    on_private_desktop(Scenario::ElectronMinMax);
}

enum Scenario {
    Maximized,
    DelayedNormal,
    BusyAfterMove,
    OwnedPopup,
    ForeignRestoreMinTrack,
    ElectronMinMax,
}

#[derive(Clone, Copy, Default)]
struct HookState {
    min_track: Option<POINT>,
    electron_reentrant: bool,
    last_normal: Option<RECT>,
    setting_placement: bool,
    reentrant_hits: usize,
}

thread_local! {
    static HOOK: Cell<HookState> = const { Cell::new(HookState {
        min_track: None,
        electron_reentrant: false,
        last_normal: None,
        setting_placement: false,
        reentrant_hits: 0,
    }) };
}

unsafe extern "system" fn custom_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let mut state = HOOK.get();
    if state.setting_placement {
        // SAFETY: Forward messages during nested SetWindowPlacement just like Electron's
        // NativeWindowViews::PreHandleMSG guard.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    if msg == WM_GETMINMAXINFO {
        if state.electron_reentrant {
            if let Some(saved) = state.last_normal {
                let mut wp = WINDOWPLACEMENT {
                    length: size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                // SAFETY: Runs on the window's own thread with valid stack storage.
                let visible_or_iconic =
                    unsafe { IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() };
                if visible_or_iconic && unsafe { GetWindowPlacement(hwnd, &mut wp) }.is_ok() {
                    wp.rcNormalPosition = saved;
                    state.setting_placement = true;
                    state.reentrant_hits += 1;
                    HOOK.set(state);
                    // SAFETY: Replicates Electron's nested SetWindowPlacement inside WM_GETMINMAXINFO.
                    let _ = unsafe { SetWindowPlacement(hwnd, &wp) };
                    state = HOOK.get();
                    state.setting_placement = false;
                    state.last_normal = None;
                    HOOK.set(state);
                }
            }
        }
        // SAFETY: Let DefWindowProcW populate default track limits before applying min_track.
        let result = unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        if let Some(min_track) = HOOK.get().min_track {
            // SAFETY: lparam points to a live MINMAXINFO for WM_GETMINMAXINFO.
            let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            mmi.ptMinTrackSize.x = mmi.ptMinTrackSize.x.max(min_track.x);
            mmi.ptMinTrackSize.y = mmi.ptMinTrackSize.y.max(min_track.y);
        }
        return result;
    }
    // SAFETY: Standard window message forwarding for our private-desktop test window.
    let result = unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    if msg == WM_SIZE && wparam.0 as u32 == SIZE_MAXIMIZED && HOOK.get().electron_reentrant {
        let mut wp = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: Query our own test window's placement on its owning thread.
        if unsafe { GetWindowPlacement(hwnd, &mut wp) }.is_ok() {
            let mut updated = HOOK.get();
            updated.last_normal = Some(wp.rcNormalPosition);
            HOOK.set(updated);
        }
    }
    result
}

const CHAT_SIZE: (i32, i32) = (360, 440);

enum FrameCommand {
    Show(SHOW_WINDOW_CMD),
    PausePump(mpsc::Sender<()>),
    OpenPopup(WINDOW_EX_STYLE, WINDOW_STYLE, (i32, i32)),
    OpenDialog,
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
    let foreign_min_track = matches!(scenario, Scenario::ForeignRestoreMinTrack);
    let electron_reentrant = matches!(scenario, Scenario::ElectronMinMax);
    let custom_class = foreign_min_track || electron_reentrant;
    let _dpi = attach(id);
    let monitors = connected_screens();
    let source = monitors.iter().find(|m| m.is_primary).unwrap();
    let destination = monitors.iter().find(|m| !m.is_primary).unwrap();
    let dest = Screen::resolve(destination).unwrap();
    let reentrant_hits = Arc::new(AtomicUsize::new(0));
    let hits_out = reentrant_hits.clone();
    thread::scope(|threads| {
        let (ready, frame) = mpsc::channel();
        let (show, commands) = mpsc::channel();
        threads.spawn(move || {
            let _dpi = attach(id);
            // SAFETY: Only our private desktop receives this ordinary top-level
            // test window. This thread owns and pumps its queue through teardown.
            unsafe {
                let class_name = if custom_class {
                    let min_track = foreign_min_track.then(|| {
                        let min_w = (source.width.min(destination.width) as i32 * 2 / 3).max(400);
                        let min_h = (source.height.min(destination.height) as i32 * 2 / 3).max(300);
                        POINT { x: min_w, y: min_h }
                    });
                    HOOK.set(HookState {
                        min_track,
                        electron_reentrant,
                        last_normal: None,
                        setting_placement: false,
                        reentrant_hits: 0,
                    });
                    let name = w!("TailnetDeskMoveTestCustom");
                    let wc = WNDCLASSW {
                        lpfnWndProc: Some(custom_wndproc),
                        lpszClassName: name,
                        ..Default::default()
                    };
                    let _ = RegisterClassW(&wc);
                    name
                } else {
                    w!("STATIC")
                };
                let main = CreateWindowExW(
                    Default::default(),
                    class_name,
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
                    if foreign_min_track {
                        // Store a small foreign rcNormalPosition on the destination monitor
                        // while keeping the window maximized on source. On Undo, a right-flushed
                        // landing rect would expand past source into the neighboring monitor
                        // due to ptMinTrackSize, whereas an origin-anchored landing stays inside.
                        let min_w = HOOK.get().min_track.unwrap().x;
                        let min_h = HOOK.get().min_track.unwrap().y;
                        let foreign = RECT {
                            left: destination.origin_x + 40,
                            top: destination.origin_y + 40,
                            right: destination.origin_x + 40 + (min_w / 3).max(200),
                            bottom: destination.origin_y + 40 + (min_h / 3).max(160),
                        };
                        let wp = WINDOWPLACEMENT {
                            length: size_of::<WINDOWPLACEMENT>() as u32,
                            flags: Default::default(),
                            showCmd: SW_SHOWNA.0 as u32,
                            ptMinPosition: POINT { x: -1, y: -1 },
                            ptMaxPosition: POINT { x: -1, y: -1 },
                            rcNormalPosition: foreign,
                        };
                        SetWindowPlacement(main, &wp).unwrap();
                    }
                }
                ready.send(main.0 as usize).unwrap();
                let open_popup = |extended, style, (width, height), dialog: bool| {
                    let popup = CreateWindowExW(
                        extended,
                        if dialog { w!("#32770") } else { w!("STATIC") },
                        w!("TailnetDesk popup test"),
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
                    let cmd = if dialog {
                        SW_SHOWNORMAL
                    } else {
                        SW_SHOWNOACTIVATE
                    };
                    let _ = ShowWindow(popup, cmd);
                    ready.send(popup.0 as usize).unwrap();
                    popup
                };
                let hwnd = if owned {
                    open_popup(
                        WINDOW_EX_STYLE::default(),
                        WINDOW_STYLE::default(),
                        CHAT_SIZE,
                        false,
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
                            open_popup(extended, style, size, false);
                        }
                        Ok(FrameCommand::OpenDialog) => {
                            open_popup(
                                WINDOW_EX_STYLE::default(),
                                WS_CAPTION | WS_SYSMENU,
                                CHAT_SIZE,
                                true,
                            );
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
                hits_out.store(HOOK.get().reentrant_hits, Ordering::Relaxed);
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
        let check_owner = |enabled| {
            if let Some(original) = &original_owner {
                // SAFETY: Query the private GUI thread's original owner.
                assert_eq!(unsafe { IsWindowEnabled(main) }.as_bool(), enabled);
                let current = Location::capture(&monitors, main).unwrap();
                assert_eq!(current.display.id, source.id);
                assert_eq!(current.placement, original.placement);
            }
        };
        let bind = |hwnd| {
            assert_eq!(Identity::read(hwnd).unwrap().pid, std::process::id());
            let mut window = Candidate::bind(hwnd).unwrap();
            window.private_desktop = true;
            assert_eq!(window.hwnd, hwnd);
            window.check(false).unwrap();
            window
        };
        let mut window = bind(hwnd);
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
        // An expired follow-up budget must leave the original maximized frame intact.
        if target.restore.is_some() {
            let late = Permit {
                deadline: Instant::now() + WRITE_RESERVE + Duration::from_millis(10),
                ..permit()
            };
            assert_eq!(
                start.apply(&window, dest, target, true, &late),
                Err(WindowMoveError::Unavailable)
            );
            assert_eq!(
                Location::capture(&monitors, hwnd).unwrap().placement,
                start.placement
            );
        }
        // Use the exact-rectangle readback required by Undo in both directions.
        let confirmed = start.apply(&window, dest, target, true, &outbound).unwrap();
        if pause_after_move {
            // A later capture or undo must not mask a premature success.
            assert_eq!(frame.try_recv().unwrap(), hwnd.0 as usize);
        }
        let moved = Location::capture(&monitors, hwnd).unwrap();
        assert_eq!(moved.display.id, destination.id);
        assert_eq!(moved.placement, target);
        assert_eq!(confirmed, moved.placement);
        let check_hit = |rect: RECT| {
            let center = POINT {
                x: rect.left + (rect.right - rect.left) / 2,
                y: rect.top + (rect.bottom - rect.top) / 2,
            };
            // SAFETY: Query only our own private-desktop test window's hit-testing.
            let hit = unsafe { GetAncestor(WindowFromPoint(center), GA_ROOT) };
            assert_eq!(
                hit, hwnd,
                "moved window must remain hit-testable at {center:?}"
            );
        };
        check_hit(moved.placement.rect);
        check_owner(true);
        if moved.placement.restore.is_some() {
            // The test frame is not the interactive foreground. A normal
            // selection must reject Undo before restoring or activating it.
            window.private_desktop = false;
            assert_eq!(
                moved.undo(&window, &start, &permit()),
                Err(WindowMoveError::Changed)
            );
            assert_eq!(
                Location::capture(&monitors, hwnd).unwrap().placement,
                moved.placement
            );
            window.private_desktop = true;
        }
        moved.undo(&window, &start, &permit()).unwrap();
        let undone = Location::capture(&monitors, hwnd).unwrap();
        assert_eq!(undone.placement, start.placement);
        assert_eq!(undone.display.id, source.id);
        check_hit(undone.placement.rect);
        check_owner(true);
        if owned {
            let enable_owner = |enabled| {
                show.send(FrameCommand::EnableOwner(enabled)).unwrap();
                assert_eq!(receive(), main);
            };
            // A modal transition after selection must close the write gate.
            enable_owner(false);
            assert_eq!(
                window.before_write(true, false),
                Err(WindowMoveError::Changed)
            );
            drop(window);
            let rejected = |popup| {
                assert_eq!(
                    Candidate::bind(popup).and_then(|candidate| candidate.check(false)),
                    Err(WindowMoveError::NoWindow)
                );
            };
            rejected(main);
            show.send(FrameCommand::OpenDialog).unwrap();
            let dialog = receive();
            // The old chat popup is still enabled but is not the active dialog.
            let mut inactive = Candidate::bind(hwnd).unwrap();
            inactive.private_desktop = true;
            assert_eq!(inactive.check(false), Err(WindowMoveError::Changed));
            drop(inactive);

            let modal = bind(dialog);
            // SAFETY: Verify that the active dialog is an independent owned frame.
            unsafe {
                assert_eq!(GetAncestor(dialog, GA_ROOT), dialog);
                assert_eq!(GetAncestor(dialog, GA_ROOTOWNER), main);
                assert!(IsWindowEnabled(dialog).as_bool());
                assert!(IsWindowVisible(dialog).as_bool());
            }
            let original = Location::capture(&monitors, dialog).unwrap();
            assert_eq!(original.display.id, source.id);
            let moved = original
                .move_to(&modal, destination.clone(), &permit())
                .unwrap();
            assert!(dest.contains(dialog));
            check_owner(false);
            moved.undo(&modal, &original, &permit()).unwrap();
            let restored = Location::capture(&monitors, dialog).unwrap();
            assert_eq!(restored.display.id, source.id);
            assert_eq!(restored.placement, original.placement);
            check_owner(false);

            // Re-enabling the owner invalidates the dialog even if it stays active.
            enable_owner(true);
            assert!(modal.is_foreground());
            assert_eq!(
                modal.before_write(false, false),
                Err(WindowMoveError::Changed)
            );
            drop(modal);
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
            let selected = bind(hwnd);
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
            check_owner(true);
            return;
        }
        if delayed {
            return;
        }
        if foreign_min_track || electron_reentrant {
            drop(window);
            drop(show);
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

        // Simulate revocation after the initial restore onto the source monitor
        // but before the second Win32 write (SW_SHOWMAXIMIZED). The window must
        // not be re-maximized after permission is denied.
        let window = bind(hwnd);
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
        assert_eq!(partial.placement.restore, None);
        // SAFETY: Read-only query on our own private-desktop test window.
        assert!(!unsafe { IsZoomed(hwnd) }.as_bool());
        eprintln!(
            "Verified visible move, undo, minimize/restore, re-maximize and revocation on {} monitors",
            monitors.len()
        );
        drop(show);
    });
    if electron_reentrant {
        assert!(
            reentrant_hits.load(Ordering::Relaxed) >= 2,
            "expected Electron WM_GETMINMAXINFO nested SetWindowPlacement hook to fire on move and undo"
        );
    }
}
