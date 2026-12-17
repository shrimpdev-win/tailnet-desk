use super::{
    tracking::Held, InputError, InputEvent, ModifierTracker, MouseButtonKind, VirtualDesktopBounds,
};
use windows::Win32::UI::{
    HiDpi::{
        SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT,
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    },
    Input::KeyboardAndMouse::*,
    WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN, XBUTTON1, XBUTTON2,
    },
};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetThreadExecutionState(flags: u32) -> u32;
}

/// Refresh the system and display idle timers without persistent state or input.
pub fn keep_display_awake() {
    const ES_SYSTEM_REQUIRED: u32 = 1;
    const ES_DISPLAY_REQUIRED: u32 = 2;
    // SAFETY: This call consumes only the two documented transient flags.
    unsafe {
        SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
    }
}

pub fn wake_console_display(allow_secure_desktop: bool) {
    keep_display_awake();
    super::scope::wake_input(allow_secure_desktop);
}

pub(super) fn send_wake_move() {
    let inputs = [mouse(MOUSEEVENTF_MOVE, 0, (0, 0))];
    #[cfg(not(test))]
    // SAFETY: A single initialized relative move, without buttons or key events.
    unsafe {
        SendInput(&inputs, size_of::<INPUT>() as i32);
    }
    #[cfg(test)]
    crate::tests::desktop::send(&inputs);
}

fn keyboard(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS, pressed: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: if pressed {
                    flags
                } else {
                    flags | KEYEVENTF_KEYUP
                },
                ..Default::default()
            },
        },
    }
}

fn mouse(flags: MOUSE_EVENT_FLAGS, data: u32, (dx, dy): (i32, i32)) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

pub(super) struct DpiGuard(DPI_AWARENESS_CONTEXT);
impl Drop for DpiGuard {
    fn drop(&mut self) {
        // SAFETY: Restore the context returned on this thread, including -1 for unaware callers.
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

pub(super) fn physical_dpi() -> Result<DpiGuard, InputError> {
    // SAFETY: This per-thread setting is restored by the guard on every return path.
    let previous =
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    if previous.0.is_null() {
        return Err(InputError::Win32(
            std::io::Error::last_os_error().to_string(),
        ));
    }
    Ok(DpiGuard(previous))
}

pub(super) fn validate_desktop(bounds: &VirtualDesktopBounds) -> Result<DpiGuard, InputError> {
    let guard = physical_dpi()?;
    // SAFETY: These constant metric indices return physical bounds in the active DPI context.
    let current = unsafe {
        VirtualDesktopBounds {
            left: GetSystemMetrics(SM_XVIRTUALSCREEN),
            top: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN)
                .try_into()
                .map_err(|_| InputError::InvalidBounds)?,
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN)
                .try_into()
                .map_err(|_| InputError::InvalidBounds)?,
        }
    };
    if current != *bounds {
        tracing::warn!("Virtual desktop changed, refresh monitor list before pointer input");
        return Err(InputError::InvalidBounds);
    }
    Ok(guard)
}

pub(super) fn native(key: Held, pressed: bool) -> INPUT {
    match key.host_key() {
        Held::Scan(scancode, extended) => {
            // Held already normalized the E0 prefix. With SCANCODE Windows ignores wVk.
            let mut flags = KEYEVENTF_SCANCODE;
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            keyboard(0, scancode, flags, pressed)
        }
        Held::Unicode(ch, i) => keyboard(
            0,
            ch.encode_utf16(&mut [0; 2])[i as usize],
            KEYEVENTF_UNICODE,
            pressed,
        ),
        Held::Toggle(vk) => keyboard(vk, 0, KEYBD_EVENT_FLAGS::default(), pressed),
        Held::Button(button) => {
            let (down, up, data) = match button {
                MouseButtonKind::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
                MouseButtonKind::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
                MouseButtonKind::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
                MouseButtonKind::X1 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON1),
                MouseButtonKind::X2 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON2),
            };
            mouse(if pressed { down } else { up }, data.into(), (0, 0))
        }
    }
}

fn translate(
    event: &InputEvent,
    point: Option<(i32, i32)>,
    changes: &[(Held, bool)],
) -> Result<Vec<INPUT>, InputError> {
    let mut inputs = Vec::with_capacity(2);
    match *event {
        InputEvent::MouseMove { .. } => inputs.push(mouse(
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            0,
            point.ok_or(InputError::InvalidBounds)?,
        )),
        InputEvent::MouseWheel { delta_x, delta_y } => {
            for (delta, flag) in [(delta_y, MOUSEEVENTF_WHEEL), (delta_x, MOUSEEVENTF_HWHEEL)] {
                if delta != 0 {
                    inputs.push(mouse(flag, i32::from(delta) as u32, (0, 0)));
                }
            }
        }

        _ => inputs.extend(changes.iter().map(|&(key, pressed)| native(key, pressed))),
    }
    Ok(inputs)
}

pub(super) type Sender = fn(&[INPUT]) -> Result<(), (usize, InputError)>;

pub(super) fn chord_clear(changes: &[(Held, bool)]) -> bool {
    // The session owner separately checks the current desktop and user consent.
    // Only inspect held state for modifiers and the requested keys, never toggle bits.
    let down = |vk: i32| {
        // SAFETY: A virtual key code is passed by value and no pointer is retained.
        unsafe { GetAsyncKeyState(vk) < 0 }
    };
    if [
        VK_LWIN,
        VK_RWIN,
        VK_LSHIFT,
        VK_RSHIFT,
        VK_LCONTROL,
        VK_RCONTROL,
        VK_LMENU,
        VK_RMENU,
    ]
    .iter()
    .any(|vk| down(vk.0.into()))
    {
        return false;
    }
    changes
        .iter()
        .filter(|(_, pressed)| *pressed)
        .all(|(key, _)| {
            let vk = match *key {
                Held::Scan(code, extended) => {
                    let scan = u32::from(code) | if extended { 0xe000 } else { 0 };
                    // SAFETY: A validated Set 1 scan code and the E0 marker are passed by value.
                    unsafe { MapVirtualKeyW(scan, MAPVK_VSC_TO_VK_EX) }
                }
                Held::Toggle(vk) => u32::from(vk),
                _ => return false,
            };
            vk != 0 && !down(vk as i32)
        })
}

pub(super) fn submit_chord(
    changes: &[(Held, bool)],
    tracker: &mut ModifierTracker,
    queue: &super::PendingReleaseQueue,
    send: Sender,
) -> Result<(), InputError> {
    let inputs: Vec<_> = changes
        .iter()
        .map(|&(key, pressed)| native(key, pressed))
        .collect();
    queue.run_chord(tracker, changes, || send(&inputs))
}

pub(super) fn require_active_desktop(allow_secure_desktop: bool) -> Result<(), InputError> {
    if super::scope::active_desktop_allowed(allow_secure_desktop) {
        Ok(())
    } else {
        Err(InputError::Win32("Interactive desktop unavailable".into()))
    }
}

fn send_input_with_policy(
    inputs: &[INPUT],
    allow_secure_desktop: bool,
) -> Result<(), (usize, InputError)> {
    // Check every native insertion, including Drop, partial chord cleanup and retries.
    require_active_desktop(allow_secure_desktop).map_err(|error| (0, error))?;
    #[cfg(not(test))]
    // SAFETY: Each tag matches its initialized union field, and the slice lives through the call.
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) } as usize;
    #[cfg(test)]
    let sent = crate::tests::desktop::send(inputs);
    if sent == inputs.len() {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    Err((
        sent,
        InputError::Win32(format!(
            "SendInput inserted {sent}/{} events: {error}",
            inputs.len()
        )),
    ))
}

pub(super) fn send_input(inputs: &[INPUT]) -> Result<(), (usize, InputError)> {
    send_input_with_policy(inputs, false)
}

pub(super) fn send_input_secure(inputs: &[INPUT]) -> Result<(), (usize, InputError)> {
    send_input_with_policy(inputs, true)
}

pub(super) fn submit_with_policy(
    event: &InputEvent,
    point: Option<(i32, i32)>,
    tracker: &mut ModifierTracker,
    send: Sender,
    allow_secure_desktop: bool,
) -> Result<(), InputError> {
    let changes = tracker.changes(event);
    if let [(key, pressed)] = changes.as_slice() {
        if tracker.coalesce_shift(*key, *pressed, allow_secure_desktop)? {
            return Ok(());
        }
    }
    let inputs = translate(event, point, &changes)?;
    if inputs.is_empty() {
        return Ok(());
    }
    let result = send(&inputs);
    let sent = result
        .as_ref()
        .err()
        .map_or(inputs.len(), |(count, _)| *count);
    for (key, pressed) in changes.into_iter().take(sent) {
        tracker.record(key, pressed);
    }
    result.map_err(|(_, error)| error)
}

#[cfg(test)]
pub(super) fn submit(
    event: &InputEvent,
    point: Option<(i32, i32)>,
    tracker: &mut ModifierTracker,
    send: Sender,
) -> Result<(), InputError> {
    submit_with_policy(event, point, tracker, send, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn translate(event: &InputEvent, point: Option<(i32, i32)>) -> Result<Vec<INPUT>, InputError> {
        super::translate(event, point, &ModifierTracker::new().changes(event))
    }

    #[test]
    fn both_shifts_produce_question_mark_and_uppercase_on_loaded_korean_and_us_layouts() {
        // SAFETY: Enumerate only layouts that are already loaded, without activating any.
        let mut layouts = vec![HKL::default(); unsafe { GetKeyboardLayoutList(None) } as usize];
        // SAFETY: The binding passes the length of the writable slice.
        let count = unsafe { GetKeyboardLayoutList(Some(&mut layouts)) };
        for &layout in layouts.iter().take(count as usize) {
            // Other layouts may assign different punctuation to the same physical key.
            if !matches!(layout.0 as u32, 0x04120412 | 0x04090409) {
                continue;
            }
            for scan in [0x2a, 0x36] {
                let physical = |scancode, extended| {
                    let records = translate(
                        &InputEvent::Key {
                            scancode,
                            extended,
                            pressed: true,
                            virtual_key: None,
                        },
                        None,
                    )
                    .unwrap();
                    assert_eq!(records.len(), 1);
                    assert_eq!(records[0].r#type, INPUT_KEYBOARD);
                    // SAFETY: The keyboard tag identifies the initialized union member.
                    let key = unsafe { records[0].Anonymous.ki };
                    assert_eq!((key.wVk.0, key.dwFlags), (0, KEYEVENTF_SCANCODE));
                    // SAFETY: The layout is from GetKeyboardLayoutList.
                    unsafe { MapVirtualKeyExW(key.wScan.into(), MAPVK_VSC_TO_VK_EX, layout) }
                };
                let shift = physical(scan, true);
                assert_eq!(shift, u32::from(VK_LSHIFT.0));
                for (code, plain, shifted) in [(0x35, b'/', b'?'), (0x1e, b'a', b'A')] {
                    let vk = physical(code, false);
                    for (state, expected) in [(0, plain), (0x80, shifted)] {
                        let mut keys = [0; 256];
                        keys[shift as usize] = state;
                        keys[VK_SHIFT.0 as usize] = state;
                        let mut output = [0; 8];
                        // SAFETY: Both buffers are stack-owned. Bit 2 keeps OS keyboard state intact.
                        let n =
                            unsafe { ToUnicodeEx(vk, code.into(), &keys, &mut output, 4, layout) };
                        assert_eq!((n, output[0]), (1, u16::from(expected)));
                    }
                }
            }
        }
    }

    #[test]
    fn keyboard_flags_and_surrogate_pairs() {
        let key = InputEvent::Key {
            scancode: 0x5b,
            extended: true,
            pressed: false,
            virtual_key: Some(91),
        };
        let inputs = translate(&key, None).unwrap();
        // SAFETY: Key translation initializes the ki union member.
        let ki = unsafe { inputs[0].Anonymous.ki };
        assert_eq!(ki.wScan, 0x5b);
        assert_eq!(ki.wVk.0, 0);
        assert_eq!(
            ki.dwFlags,
            KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP
        );
        let pair = translate(
            &InputEvent::UnicodeChar {
                ch: '🦀',
                pressed: true,
            },
            None,
        )
        .unwrap();
        assert_eq!(pair.len(), 2);
        for (input, unit) in pair.iter().zip("🦀".encode_utf16()) {
            // SAFETY: Unicode translation initializes ki.
            let ki = unsafe { input.Anonymous.ki };
            assert_eq!((ki.wScan, ki.dwFlags), (unit, KEYEVENTF_UNICODE));
        }
    }

    #[test]
    fn signed_wheels_and_virtual_desktop() {
        let wheel = translate(
            &InputEvent::MouseWheel {
                delta_x: -120,
                delta_y: 240,
            },
            None,
        )
        .unwrap();
        let move_event = InputEvent::MouseMove {
            monitor_id: 1,
            norm_x: 0.0,
            norm_y: 1.0,
        };
        let moved = translate(&move_event, Some((0, 65535))).unwrap();
        // SAFETY: Both translation paths initialize mi.
        unsafe {
            let y = wheel[0].Anonymous.mi;
            let x = wheel[1].Anonymous.mi;
            let m = moved[0].Anonymous.mi;
            assert_eq!((x.mouseData as i32, x.dwFlags), (-120, MOUSEEVENTF_HWHEEL));
            assert_eq!((y.mouseData, y.dwFlags), (240, MOUSEEVENTF_WHEEL));
            assert_eq!((m.dx, m.dy), (0, 65535));
            assert_eq!(
                m.dwFlags,
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK
            );
        }
    }

    #[test]
    fn explicit_ime_toggle_pairs_are_virtual_keys_only() {
        for vk in [0x15, 0x19] {
            let event = InputEvent::Key {
                scancode: 0x38,
                extended: true,
                virtual_key: Some(vk),
                pressed: true,
            };
            let native_pair = translate(&event, None).unwrap();
            assert_eq!(native_pair.len(), 2);
            for (index, input) in native_pair.into_iter().enumerate() {
                // SAFETY: The toggle translation creates INPUT_KEYBOARD records.
                let data = unsafe { input.Anonymous.ki };
                assert_eq!((data.wVk.0, data.wScan), (vk, 0));
                assert_eq!(
                    data.dwFlags,
                    if index == 0 {
                        KEYBD_EVENT_FLAGS::default()
                    } else {
                        KEYEVENTF_KEYUP
                    }
                );
            }
            let queue = crate::PendingReleaseQueue::new();
            let mut tracker = ModifierTracker::new();
            assert!(submit(&event, None, &mut tracker, |_| Err((
                1,
                InputError::Win32("partial".into())
            )))
            .is_err());
            tracker.drain_into_queue(&queue);
            assert_eq!(
                queue
                    .retry_with(|input| {
                        // SAFETY: Only a partially inserted virtual key is in this queue.
                        let data = unsafe { input[0].Anonymous.ki };
                        assert!(matches!(data.wVk.0, 0x15 | 0x19));
                        assert_eq!(data.dwFlags, KEYEVENTF_KEYUP);
                        Ok(())
                    })
                    .unwrap(),
                1
            );
        }
        for (scan, ext) in [
            (0x38, false),
            (0x38, true),
            (0x1d, false),
            (0x1d, true),
            (0x2a, false),
            (0x35, true), // Numpad divide must keep E0, unlike the main slash key.
        ] {
            let event = InputEvent::Key {
                scancode: scan,
                extended: ext,
                virtual_key: None,
                pressed: true,
            };
            let single = translate(&event, None).unwrap();
            assert_eq!(single.len(), 1);
            // SAFETY: Scan code translation creates INPUT_KEYBOARD records.
            let data = unsafe { single[0].Anonymous.ki };
            assert!(data.dwFlags.contains(KEYEVENTF_SCANCODE));
            assert_eq!(data.dwFlags.contains(KEYEVENTF_EXTENDEDKEY), ext);
            assert_eq!((data.wVk.0, data.wScan), (0, scan));
        }
    }

    #[test]
    fn partial_surrogate_insertions_release_exactly_the_remaining_units() {
        let key = |pressed| InputEvent::UnicodeChar {
            ch: '🦀', pressed
        };
        let senders: [Sender; 3] = [
            |_| Err((0, InputError::Win32("none".into()))),
            |_| Err((1, InputError::Win32("partial".into()))),
            |_| Ok(()),
        ];
        for (n, &send) in senders.iter().enumerate() {
            let mut tracker = ModifierTracker::new();
            assert_eq!(submit(&key(true), None, &mut tracker, send).is_ok(), n == 2);
            let ups = tracker.changes(&key(false));
            assert_eq!(ups.len(), n);
            for (index, (unit, pressed)) in ups.iter().enumerate() {
                assert_eq!(*unit, Held::Unicode('🦀', index as u8));
                assert!(!pressed);
            }
            let mut tracker = ModifierTracker::new();
            submit(&key(true), None, &mut tracker, senders[2]).unwrap();
            assert_eq!(
                submit(&key(false), None, &mut tracker, send).is_ok(),
                n == 2
            );
            let remaining = tracker.changes(&key(false));
            assert_eq!(remaining.len(), 2 - n);
            for (index, (unit, pressed)) in remaining.iter().enumerate() {
                assert_eq!(*unit, Held::Unicode('🦀', (index + n) as u8));
                assert!(!pressed);
            }
            let q = crate::PendingReleaseQueue::new();
            tracker.drain_into_queue(&q);
            assert_eq!(q.retry_with(senders[2]).unwrap(), 2 - n);
            assert!(q.is_empty());
        }
    }
}
