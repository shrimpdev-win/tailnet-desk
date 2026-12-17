use super::*;
use std::cell::Cell;
use windows::Win32::{
    Foundation::ERROR_ACCESS_DENIED,
    UI::{
        Input::KeyboardAndMouse::*,
        WindowsAndMessaging::{
            GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN,
        },
    },
};

#[test]
fn failed_repeat_down_does_not_queue_an_up() {
    let bounds = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
    let mut input = Win32InputInjector::with_release_queue(PendingReleaseQueue::new());
    input.send = |_| Ok(());
    let down = key((0x1e, false), true);
    input.inject(&down, &[], &bounds).unwrap();
    input.send = |_| Err((0, InputError::Win32("blocked".into())));
    assert!(input.inject(&down, &[], &bounds).is_err());
    assert_eq!(input.tracker.pressed_key_count(), 1);
    assert!(input.queue.is_empty());
    input.send = |_| Ok(());
    assert_eq!(input.release_all_stuck_keys().unwrap(), 1);
}

#[test]
fn invalid_scans_and_excess_downs_are_rejected_before_submission() {
    let bounds = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
    let mut input = Win32InputInjector::with_release_queue(PendingReleaseQueue::new());
    input.send = |_| panic!("unexpected native insertion");
    for pressed in [true, false] {
        for virtual_key in [None, Some(0x20)] {
            let event = InputEvent::Key {
                scancode: 0,
                extended: false,
                pressed,
                virtual_key,
            };
            assert!(input.inject(&event, &[], &bounds).is_err());
            assert!(MockInputInjector::new()
                .inject(&event, &[], &bounds)
                .is_err());
        }
    }
    input.send = |_| Ok(());
    for vk in [0x15, 0x19] {
        input
            .inject(
                &InputEvent::Key {
                    scancode: 0,
                    extended: false,
                    pressed: true,
                    virtual_key: Some(vk),
                },
                &[],
                &bounds,
            )
            .unwrap();
    }
    // Both shifts release as one host key. Use 128 distinct host keys here.
    for scan in (1..=129).filter(|&scan| scan != 0x36) {
        input
            .inject(&key((scan, false), true), &[], &bounds)
            .unwrap();
    }
    let unicode = |n: u32| InputEvent::UnicodeChar {
        ch: char::from_u32(0x1f600 + n).unwrap(),
        pressed: true,
    };
    for n in 0..16 {
        input.inject(&unicode(n), &[], &bounds).unwrap();
    }
    input.inject(&unicode(1), &[], &bounds).unwrap();
    input.inject(&key((1, false), true), &[], &bounds).unwrap();
    input.send = |_| panic!("over-limit native insertion");
    assert!(input
        .inject(&key((130, false), true), &[], &bounds)
        .is_err());
    assert!(input.inject(&unicode(16), &[], &bounds).is_err());
    input
        .tracker
        .record_mouse_button(MouseButtonKind::Left, true);
    input.tracker.record_key(130, false, true);
    assert_eq!(input.tracker.pressed_key_count(), 128 + 32);
    input.send = |_| Ok(());
    input.inject(&key((1, false), false), &[], &bounds).unwrap();
    input
        .inject(&key((130, false), true), &[], &bounds)
        .unwrap();
    assert_eq!(input.release_all_stuck_keys().unwrap(), 160);
}

thread_local! {
    static ELEVATED: Cell<bool> = const { Cell::new(true) };
    static MOUSE: Cell<usize> = const { Cell::new(0) };
    static RELEASED: Cell<usize> = const { Cell::new(0) };
}

fn denied() -> InputError {
    let error = std::io::Error::from_raw_os_error(ERROR_ACCESS_DENIED.0 as i32);
    InputError::Win32(format!("SendInput inserted 0/1 events: {error}"))
}

fn focus_click(inputs: &[INPUT]) -> Result<(), (usize, InputError)> {
    assert_eq!(inputs.len(), 1);
    if inputs[0].r#type == INPUT_MOUSE {
        MOUSE.set(MOUSE.get() + 1);
        // SAFETY: The tag identifies a mouse record.
        if unsafe { inputs[0].Anonymous.mi.dwFlags }.contains(MOUSEEVENTF_LEFTDOWN) {
            ELEVATED.set(false);
        }
        return Ok(());
    }
    assert_eq!(inputs[0].r#type, INPUT_KEYBOARD);
    // SAFETY: The keyboard tag identifies the initialized union member.
    assert!(unsafe { inputs[0].Anonymous.ki.dwFlags }.contains(KEYEVENTF_KEYUP));
    if ELEVATED.get() {
        return Err((0, denied()));
    }
    RELEASED.set(RELEASED.get() + 1);
    Ok(())
}

#[test]
fn queued_mouse_up_reports_uipi_retry_failure() {
    let bounds = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
    let queue = PendingReleaseQueue::simulated_process(|| true);
    let mut input = Win32InputInjector::with_release_queue(queue.clone());
    input
        .tracker
        .record_mouse_button(MouseButtonKind::Left, true);
    input.send = |_| Err((0, denied()));
    let up = InputEvent::MouseButton {
        button: MouseButtonKind::Left,
        pressed: false,
    };
    assert!(input.inject(&up, &[], &bounds).is_err());
    assert_eq!(queue.len(), 1);
    assert!(queue.allows_pointer_recovery());

    let error = input.inject(&up, &[], &bounds).unwrap_err();
    assert_eq!(error.to_string(), denied().to_string());
    assert_eq!(queue.len(), 1);
    input.send = |_| Ok(());
    assert_eq!(input.retry_pending().unwrap(), 1);
    assert!(queue.is_empty());
}

#[test]
fn uipi_recovery_allows_only_pointer_and_retries_up_on_focus_change() {
    ELEVATED.set(true);
    MOUSE.set(0);
    RELEASED.set(0);
    let _dpi = win32::physical_dpi().unwrap();
    let [first, _] = monitors();
    let mut ms = [first];
    // SAFETY: Read the same physical virtual-desktop metrics used by validate_desktop.
    unsafe {
        ms[0].origin_x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        ms[0].origin_y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        ms[0].width = GetSystemMetrics(SM_CXVIRTUALSCREEN) as u32;
        ms[0].height = GetSystemMetrics(SM_CYVIRTUALSCREEN) as u32;
    }
    let bounds = VirtualDesktopBounds::from_monitors(&ms).unwrap();
    let movement = InputEvent::MouseMove {
        monitor_id: ms[0].id,
        norm_x: 0.5,
        norm_y: 0.5,
    };
    let button = |pressed| InputEvent::MouseButton {
        button: MouseButtonKind::Left,
        pressed,
    };
    let queue = PendingReleaseQueue::simulated_process(|| ELEVATED.get());
    let mut input = Win32InputInjector::with_release_queue(queue.clone());
    input.tracker.record_key(0x1d, false, true);
    input.send = focus_click;
    assert!(input
        .inject(&key((0x1d, false), false), &ms, &bounds)
        .is_err());
    assert_eq!(queue.len(), 1);
    assert!(queue.allows_pointer_recovery());
    assert!(input
        .inject(&key((0x1e, false), true), &ms, &bounds)
        .is_err());
    input.inject(&movement, &ms, &bounds).unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(RELEASED.get(), 0);
    input.inject(&button(true), &ms, &bounds).unwrap();
    assert!(queue.is_empty());
    assert!(!queue.allows_pointer_recovery());
    assert_eq!(RELEASED.get(), 1);
    input.inject(&button(false), &ms, &bounds).unwrap();
    assert_eq!(MOUSE.get(), 3);
    assert!(!input.tracker.has_pressed_inputs());
}

#[test]
fn neither_denial_alone_nor_elevation_alone_allows_pointer_recovery() {
    let bounds = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
    for elevated in [false, true] {
        ELEVATED.set(elevated);
        let queue = PendingReleaseQueue::simulated_process(|| ELEVATED.get());
        let mut input = Win32InputInjector::with_release_queue(queue.clone());
        input.tracker.record_key(0x1d, false, true);
        input.send = |inputs| {
            assert_eq!(inputs[0].r#type, INPUT_KEYBOARD);
            Err((
                0,
                if ELEVATED.get() {
                    InputError::Win32("desktop switch".into())
                } else {
                    denied()
                },
            ))
        };
        assert!(input.release_all_stuck_keys().is_err());
        assert_eq!(queue.len(), 1);
        assert!(input
            .inject(
                &InputEvent::MouseButton {
                    button: MouseButtonKind::Left,
                    pressed: false,
                },
                &[],
                &bounds
            )
            .is_err());
        input.send = |_| Ok(());
        assert_eq!(input.retry_pending().unwrap(), 1);
    }
}
