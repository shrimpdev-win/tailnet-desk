//! Real HWND hit tests without changing the user's desktop, focus or pointer.
use super::{hit_test, Hit};
use std::{
    ffi::c_void,
    ptr::null,
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{w, HSTRING},
    Win32::{
        Foundation::{ERROR_BUSY, HANDLE, HWND},
        System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, ShowWindow, SW_HIDE, WS_CHILD, WS_POPUP, WS_VISIBLE,
        },
    },
};

#[link(name = "user32")]
unsafe extern "system" {
    fn CreateDesktopW(
        name: *const u16,
        device: *const u16,
        mode: *const c_void,
        flags: u32,
        access: u32,
        security: *const c_void,
    ) -> HANDLE;
    fn GetThreadDesktop(id: u32) -> HANDLE;
    fn SetThreadDesktop(desktop: HANDLE) -> i32;
    fn CloseDesktop(desktop: HANDLE) -> i32;
}

#[test]
#[ignore = "requires Windows desktop creation rights; never switches the interactive desktop"]
fn drag_hits_real_sibling_through_child_windows_in_both_directions() {
    let name = HSTRING::from(format!("TailnetDesk-drag-test-{}", std::process::id()));
    // SAFETY: Restore this windowless thread immediately. Only the worker
    // creates windows, without DESKTOP_SWITCHDESKTOP access.
    let desktop = unsafe {
        let previous = GetThreadDesktop(GetCurrentThreadId());
        assert!(!previous.is_invalid());
        let desktop = CreateDesktopW(name.as_ptr(), null(), null(), 0, 0xcf, null());
        assert!(!desktop.is_invalid());
        assert_ne!(SetThreadDesktop(previous), 0);
        desktop
    };
    let id = desktop.0 as usize;
    let result = thread::spawn(move || check_windows(id)).join();
    // SAFETY: User32 may briefly retain the exited worker's window queue.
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

fn check_windows(id: usize) {
    // SAFETY: The parent holds the desktop until this fresh thread exits.
    unsafe {
        assert_ne!(SetThreadDesktop(HANDLE(id as *mut _)), 0);
        let create = |x: i32, parent: Option<HWND>| {
            let style = if parent.is_some() { WS_CHILD } else { WS_POPUP };
            CreateWindowExW(
                Default::default(),
                w!("BUTTON"),
                w!("Drag test"),
                WS_VISIBLE | style,
                x,
                20,
                200,
                140,
                parent.unwrap_or_default(),
                None,
                None,
                None,
            )
            .unwrap()
        };
        let a = create(20, None);
        let b = create(280, None);
        create(10, Some(b));
        let left = a.0 as isize;
        let right = b.0 as isize;
        let forward = hit_test(left, 300, 60);
        let reverse = hit_test(right, -220, 60);
        let same = hit_test(left, 40, 60);
        let entering_right = [260, 261].map(|x| hit_test(left, x, 60));
        let entering_left = [-61, -62].map(|x| hit_test(right, x, 60));
        let _ = ShowWindow(b, SW_HIDE);
        let hidden = hit_test(left, 300, 60);
        DestroyWindow(b).unwrap();
        DestroyWindow(a).unwrap();
        let expected = |hwnd, x| {
            Some(Hit {
                hwnd,
                x,
                y: 60,
                width: 200,
                height: 140,
            })
        };
        assert_eq!(forward, expected(right, 40));
        assert_eq!(reverse, expected(left, 40));
        assert_eq!(entering_right, [0, 1].map(|x| expected(right, x)));
        assert_eq!(entering_left, [199, 198].map(|x| expected(left, x)));
        assert_eq!(same, None);
        assert_ne!(hidden.map(|h| h.hwnd), Some(right));
    }
}
