#[cfg(not(test))]
use super::scope::keys_unheard;
use super::{
    edge_snap::EdgeSnap,
    tracking::{Held, SmallPair},
    InputError, InputEvent, ModifierTracker, MouseButtonKind, VirtualDesktopBounds,
};
#[cfg(test)]
use crate::tests::desktop::{keys_unheard, send as insert};
#[cfg(not(test))]
use std::sync::{Mutex, PoisonError};
use tailnet_desk_protocol::MonitorInfo;
use windows::Win32::{
    Foundation::POINT,
    Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFOEXW, MONITOR_DEFAULTTONULL},
    UI::{
        HiDpi::{
            SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT,
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        },
        Input::KeyboardAndMouse::*,
        WindowsAndMessaging::{
            GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN, XBUTTON1, XBUTTON2,
        },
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

fn desktop_bounds() -> Result<VirtualDesktopBounds, InputError> {
    #[cfg(test)]
    if let Some(bounds) = crate::tests::desktop::layout_bounds() {
        return Ok(bounds);
    }
    // SAFETY: These constant metric indices return physical bounds in the active DPI context.
    unsafe {
        Ok(VirtualDesktopBounds {
            left: GetSystemMetrics(SM_XVIRTUALSCREEN),
            top: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN)
                .try_into()
                .map_err(|_| InputError::InvalidBounds)?,
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN)
                .try_into()
                .map_err(|_| InputError::InvalidBounds)?,
        })
    }
}

fn screen_at(origin: POINT) -> Option<MONITORINFOEXW> {
    #[cfg(test)]
    if let Some(screen) = crate::tests::desktop::layout_screen(origin) {
        return screen;
    }
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: Read-only queries. `cbSize` announces the extended structure, and a point without
    // a screen never falls back to the primary one.
    unsafe {
        let monitor = MonitorFromPoint(origin, MONITOR_DEFAULTTONULL);
        (!monitor.is_invalid() && GetMonitorInfoW(monitor, (&raw mut info).cast()).as_bool())
            .then_some(info)
    }
}

fn unchanged(monitor: &MonitorInfo) -> bool {
    let (x, y) = (monitor.origin_x, monitor.origin_y);
    screen_at(POINT { x, y }).is_some_and(|info| {
        let now = info.monitorInfo.rcMonitor;
        let name = info.szDevice.iter().copied().take_while(|&unit| unit != 0);
        (now.left, now.top) == (x, y)
            && now.right.abs_diff(now.left) == monitor.width
            && now.bottom.abs_diff(now.top) == monitor.height
            && name.eq(monitor.name.encode_utf16())
    })
}

/// Every listed screen must still have its name and place, or a click could land on another
/// one. Windows may have more screens: the list lacks those that cannot be captured. So
/// absolute positions need the returned bounds of the whole desktop, not those of the list.
pub(super) fn validate_desktop(
    monitors: &[MonitorInfo],
) -> Result<(DpiGuard, VirtualDesktopBounds), InputError> {
    let guard = physical_dpi()?;
    if !monitors.iter().all(unchanged) {
        tracing::warn!("Virtual desktop changed, refresh monitor list before pointer input");
        return Err(InputError::InvalidBounds);
    }
    Ok((guard, desktop_bounds()?))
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
    changes: &SmallPair<(Held, bool)>,
) -> Result<SmallPair<INPUT>, InputError> {
    let inputs = match *event {
        InputEvent::MouseMove { .. } => SmallPair::One([mouse(
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            0,
            point.ok_or(InputError::InvalidBounds)?,
        )]),
        InputEvent::MouseWheel { delta_x, delta_y } => {
            let mut wheel = SmallPair::Empty;
            for (delta, flag) in [(delta_y, MOUSEEVENTF_WHEEL), (delta_x, MOUSEEVENTF_HWHEEL)] {
                if delta != 0 {
                    wheel.push(mouse(flag, i32::from(delta) as u32, (0, 0)));
                }
            }
            wheel
        }
        _ => match changes {
            SmallPair::Empty => SmallPair::Empty,
            SmallPair::One([(key, pressed)]) => SmallPair::One([native(*key, *pressed)]),
            SmallPair::Two([(k0, p0), (k1, p1)]) => {
                SmallPair::Two([native(*k0, *p0), native(*k1, *p1)])
            }
        },
    };
    Ok(inputs)
}

/// The flag tells whether these inputs may reach the secure desktop.
pub(super) type Sender = fn(&[INPUT], bool) -> Result<(), (usize, InputError)>;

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
    allow_secure_desktop: bool,
) -> Result<(), InputError> {
    let inputs: Vec<_> = changes
        .iter()
        .map(|&(key, pressed)| native(key, pressed))
        .collect();
    queue.run_chord(tracker, changes, allow_secure_desktop, || {
        send(&inputs, allow_secure_desktop)
    })
}

pub(super) fn require_active_desktop(allow_secure_desktop: bool) -> Result<(), InputError> {
    if super::scope::active_desktop_allowed(allow_secure_desktop) {
        Ok(())
    } else {
        Err(InputError::Win32("Interactive desktop unavailable".into()))
    }
}

/// Keys that this process let go of while a window of an administrator was in front. Windows
/// drops them then, but answers that it took them. So they are still down, and nobody else
/// knows: for the session they are released, and it goes on as if they were.
#[derive(Default)]
struct Unheard(Vec<KEYBDINPUT>);

#[cfg(not(test))]
fn with_unheard<T>(action: impl FnOnce(&mut Unheard) -> T) -> T {
    static UNHEARD: Mutex<Unheard> = Mutex::new(Unheard(Vec::new()));
    action(&mut UNHEARD.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Tests run side by side, each with its own Windows.
#[cfg(test)]
fn with_unheard<T>(action: impl FnOnce(&mut Unheard) -> T) -> T {
    thread_local!(static UNHEARD: std::cell::RefCell<Unheard> = Default::default());
    UNHEARD.with_borrow_mut(action)
}

impl Unheard {
    fn note(&mut self, inputs: &[INPUT], heard: bool) {
        for key in inputs.iter().filter_map(key_of) {
            // Whatever comes after it counts instead: a new press has its own release.
            self.0.retain(|old| {
                (old.wVk, old.wScan, old.dwFlags | KEYEVENTF_KEYUP)
                    != (key.wVk, key.wScan, key.dwFlags | KEYEVENTF_KEYUP)
            });
            if !heard && key.dwFlags.contains(KEYEVENTF_KEYUP) {
                self.0.push(key);
            }
        }
    }

    fn let_go(&mut self) {
        if self.0.is_empty() || keys_unheard() || require_active_desktop(false).is_err() {
            return;
        }
        let inputs: Vec<_> = self
            .0
            .iter()
            .map(|&ki| INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 { ki },
            })
            .collect();
        let sent = insert(&inputs).min(inputs.len());
        self.0.drain(..sent);
    }
}

/// Characters have no key that could stay down.
fn key_of(input: &INPUT) -> Option<KEYBDINPUT> {
    if input.r#type != INPUT_KEYBOARD {
        return None;
    }
    // SAFETY: The tag says that this is the keyboard field.
    let key = unsafe { input.Anonymous.ki };
    (!key.dwFlags.contains(KEYEVENTF_UNICODE)).then_some(key)
}

pub fn has_unheard_keys() -> bool {
    with_unheard(|unheard| !unheard.0.is_empty())
}

/// Lets go of what Windows dropped, once an ordinary window is in front. Call it now and then,
/// also after a session.
pub fn let_go_of_unheard_keys() {
    with_unheard(Unheard::let_go);
}

#[cfg(not(test))]
fn insert(inputs: &[INPUT]) -> usize {
    // SAFETY: Each tag matches its initialized union field, and the slice lives through the call.
    unsafe { SendInput(inputs, size_of::<INPUT>() as i32) as usize }
}

pub(super) fn send_input(
    inputs: &[INPUT],
    allow_secure_desktop: bool,
) -> Result<(), (usize, InputError)> {
    // Check every native insertion, including Drop, partial chord cleanup and retries.
    require_active_desktop(allow_secure_desktop).map_err(|error| (0, error))?;
    let send = || (insert(inputs), std::io::Error::last_os_error());
    let (sent, error) = if inputs.iter().any(|input| key_of(input).is_some()) {
        // Locked until the keys are sent, or an old release could still come after a new press.
        with_unheard(|unheard| {
            unheard.let_go();
            // Asked before: what arrived must not be sent again, the person at the PC may press
            // it too.
            let lets_go = |key: KEYBDINPUT| key.dwFlags.contains(KEYEVENTF_KEYUP);
            let heard = !(inputs.iter().filter_map(key_of).any(lets_go) && keys_unheard());
            let result = send();
            unheard.note(&inputs[..result.0.min(inputs.len())], heard);
            result
        })
    } else {
        send()
    };
    if sent == inputs.len() {
        return Ok(());
    }
    Err((
        sent,
        InputError::Win32(format!(
            "SendInput inserted {sent}/{} events: {error}",
            inputs.len()
        )),
    ))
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
    let allow_secure_desktop = allow_secure_desktop && tracker.may_reach_winlogon(&changes);
    if matches!(changes[..], [(key, false)] if !tracker.holds(key)) {
        // Its press was dropped, or it was let go already. The person at the PC may hold it.
        return require_active_desktop(allow_secure_desktop);
    }
    let drag = match event {
        InputEvent::MouseButton {
            button: MouseButtonKind::Left,
            pressed: true,
            suppress_edge_snap: true,
        } if !tracker.holds(Held::Button(MouseButtonKind::Left)) => Some(EdgeSnap::before_press()),
        InputEvent::MouseMove { .. } => {
            tracker.edge_snap.before_motion();
            None
        }
        _ => None,
    };
    let result = send(&inputs, allow_secure_desktop);
    let sent = result
        .as_ref()
        .err()
        .map_or(inputs.len(), |(count, _)| *count);
    let on_winlogon = allow_secure_desktop && super::scope::thread_on_winlogon();
    // A rejected press or a desktop switch drops the local guard immediately.
    if sent > 0 && !on_winlogon {
        if let Some(drag) = drag {
            tracker.edge_snap = drag;
        }
    }
    for (key, pressed) in changes.into_iter().take(sent) {
        tracker.record_on(key, pressed, on_winlogon);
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

    fn translate(
        event: &InputEvent,
        point: Option<(i32, i32)>,
    ) -> Result<SmallPair<INPUT>, InputError> {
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
    fn left_drag_crosses_offset_mixed_dpi_seam_on_the_requested_pixels() {
        let _desktop = crate::tests::desktop::default_desktop();
        let screen = |id, (origin_x, origin_y), (width, height), dpi_scale_percent| MonitorInfo {
            id,
            name: format!(r"\\.\DISPLAY{id}"),
            origin_x,
            origin_y,
            width,
            height,
            dpi_scale_percent,
            is_primary: id == 2,
            is_virtual: false,
        };
        let screens = [
            screen(1, (-480, -160), (480, 800), 100),
            screen(2, (0, 0), (7680, 4320), 175),
        ];
        let bounds = VirtualDesktopBounds::from_monitors(&screens).unwrap();
        thread_local! {
            static SENT: std::cell::Cell<Option<MOUSEINPUT>> = const { std::cell::Cell::new(None) };
        }
        let mut tracker = ModifierTracker::new();
        let mut inject = |event: InputEvent| {
            let point = crate::position(&event, &screens, &bounds, &bounds).unwrap();
            submit(&event, point, &mut tracker, |inputs, _| {
                assert_eq!(inputs.len(), 1);
                assert_eq!(inputs[0].r#type, INPUT_MOUSE);
                // SAFETY: The mouse tag identifies the initialized union field.
                let mouse = unsafe { inputs[0].Anonymous.mi };
                assert!(SENT.replace(Some(mouse)).is_none());
                Ok(())
            })
            .unwrap();
            SENT.take().unwrap()
        };
        let left = |pressed| InputEvent::MouseButton {
            button: MouseButtonKind::Left,
            pressed,
            suppress_edge_snap: pressed,
        };
        // Click, then drag both ways and release on the first pixel across the seam.
        // At x=0, rounding to 3855 would still place the cursor at x=-1.
        for path in [&[0][..], &[-24, -2, -1, 0], &[24, 1, 0, -1]] {
            for (index, &x) in path.iter().enumerate() {
                let m = &screens[usize::from(x >= 0)];
                let moved = inject(InputEvent::MouseMove {
                    monitor_id: m.id,
                    norm_x: (x - m.origin_x) as f32 / (m.width - 1) as f32,
                    norm_y: (120 - m.origin_y) as f32 / (m.height - 1) as f32,
                });
                assert_eq!(
                    moved.dwFlags,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK
                );
                let actual_x = bounds.left + ((moved.dx * bounds.width as i32) >> 16);
                let actual_y = bounds.top + ((moved.dy * bounds.height as i32) >> 16);
                assert_eq!((actual_x, actual_y), (x, 120));
                assert_eq!(crate::tests::desktop::dock_moving().unwrap(), index == 0);
                if index == 0 {
                    assert_eq!(inject(left(true)).dwFlags, MOUSEEVENTF_LEFTDOWN);
                }
            }
            assert_eq!(inject(left(false)).dwFlags, MOUSEEVENTF_LEFTUP);
            assert!(crate::tests::desktop::dock_moving().unwrap());
        }
        assert!(!tracker.has_pressed_inputs());
    }

    #[test]
    fn explicit_ime_toggle_pairs_are_virtual_keys_only() {
        for vk in [0x13, 0x15, 0x19] {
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
            assert!(submit(&event, None, &mut tracker, |_, _| Err((
                1,
                InputError::Win32("partial".into())
            )))
            .is_err());
            tracker.drain_into_queue(&queue);
            assert_eq!(
                queue
                    .retry_with(|input, _| {
                        // SAFETY: Only a partially inserted virtual key is in this queue.
                        let data = unsafe { input[0].Anonymous.ki };
                        assert!(matches!(data.wVk.0, 0x13 | 0x15 | 0x19));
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
            |_, _| Err((0, InputError::Win32("none".into()))),
            |_, _| Err((1, InputError::Win32("partial".into()))),
            |_, _| Ok(()),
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
