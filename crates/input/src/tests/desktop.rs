//! Keep the real injector, release queue, desktop gate and partial-send path.
//! Only OS desktop observations, docking settings and SendInput are simulated.
use super::*;
use std::cell::RefCell;
use windows::Win32::{
    Foundation::{POINT, RECT},
    Graphics::Gdi::MONITORINFOEXW,
    UI::Input::KeyboardAndMouse::INPUT,
};

#[derive(Clone, Copy, Debug)]
enum Switch {
    Winlogon,
    ScreenSaver,
    QueryError,
    Console,
}
const SWITCHES: [Switch; 4] = [
    Switch::Winlogon,
    Switch::ScreenSaver,
    Switch::QueryError,
    Switch::Console,
];

#[derive(Default)]
struct Native {
    blocked: Option<Switch>,
    after_send: Option<Switch>,
    blocked_probes: usize,
    on_winlogon: bool,
    calls: Vec<usize>,
    unheard: bool,
    dock_disabled: bool,
    dock_writes: Vec<bool>,
    ignored_dock_writes: usize,
    fail_dock_read: Option<usize>,
    dock_reads: usize,
}

thread_local! {
    static OS: RefCell<Option<Native>> = const { RefCell::new(None) };
}

struct Reset;
impl Drop for Reset {
    fn drop(&mut self) {
        OS.set(None);
    }
}

fn simulate(blocked: Option<Switch>, after_send: Option<Switch>) -> Reset {
    OS.set(Some(Native {
        blocked,
        after_send,
        ..Default::default()
    }));
    Reset
}

pub(crate) fn default_desktop() -> impl Drop {
    simulate(None, None)
}

pub(crate) fn probe() -> Option<(u32, u32, Option<&'static str>)> {
    OS.with_borrow_mut(|os| {
        let os = os.as_mut()?;
        os.blocked_probes += usize::from(os.blocked.is_some());
        Some(match os.blocked {
            Some(Switch::Winlogon) => (7, 7, Some("Winlogon")),
            Some(Switch::ScreenSaver) => (7, 7, Some("ScreenSaver")),
            Some(Switch::QueryError) => (7, 7, None),
            Some(Switch::Console) => (7, 8, Some("Default")),
            None => (7, 7, Some("Default")),
        })
    })
}

pub(crate) fn keys_unheard() -> bool {
    OS.with_borrow(|os| os.as_ref().is_some_and(|os| os.unheard))
}

pub(crate) fn dock_moving() -> windows::core::Result<bool> {
    OS.with_borrow_mut(|os| {
        let os = os.as_mut().unwrap();
        os.dock_reads += 1;
        if os.fail_dock_read == Some(os.dock_reads) {
            return Err(windows::Win32::Foundation::E_FAIL.into());
        }
        Ok(!os.dock_disabled)
    })
}

pub(crate) fn set_dock_moving(enabled: bool) -> windows::core::Result<()> {
    OS.with_borrow_mut(|os| {
        let os = os.as_mut().unwrap();
        os.dock_writes.push(enabled);
        if os.ignored_dock_writes > 0 {
            os.ignored_dock_writes -= 1;
        } else {
            os.dock_disabled = !enabled;
        }
    });
    Ok(())
}

/// Windows drops a key that is sent while a window of an administrator is in front, and
/// answers that it was taken.
#[test]
fn a_key_let_go_behind_a_window_of_an_administrator_is_let_go_later() {
    use crate::win32::{has_unheard_keys, let_go_of_unheard_keys};
    let bounds = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
    let _reset = default_desktop();
    let behind = |unheard| OS.with_borrow_mut(|os| os.as_mut().unwrap().unheard = unheard);
    let calls = || OS.with_borrow(|os| os.as_ref().unwrap().calls.len());
    let mut input = Win32InputInjector::with_release_queue(PendingReleaseQueue::new());
    let mut press = |down| input.inject(&key((0x7b, false), down), &[], &bounds);

    // For the session the key is released, so nothing waits for it.
    press(true).unwrap();
    behind(true);
    press(false).unwrap();
    let before = calls();
    let_go_of_unheard_keys();
    assert!(has_unheard_keys() && calls() == before);
    behind(false);
    let_go_of_unheard_keys();
    assert!(!has_unheard_keys() && calls() == before + 1);
    let_go_of_unheard_keys();
    assert_eq!(calls(), before + 1);

    // The next key comes first: it must find the old one released, and stay down itself.
    press(true).unwrap();
    behind(true);
    press(false).unwrap();
    behind(false);
    let before = calls();
    press(true).unwrap();
    assert!(!has_unheard_keys() && calls() == before + 2);
    press(false).unwrap();
    assert!(!has_unheard_keys() && calls() == before + 3);

    // The end of a session lets go of everything, also behind such a window.
    press(true).unwrap();
    behind(true);
    input.release_all_stuck_keys().unwrap();
    assert!(input.queue.is_empty() && has_unheard_keys());
    behind(false);
    let_go_of_unheard_keys();
    assert!(!has_unheard_keys());
}

pub(crate) fn sent_on_winlogon() -> Option<bool> {
    OS.with_borrow(|os| os.as_ref().map(|os| os.on_winlogon))
}

pub(crate) fn send(inputs: &[INPUT]) -> usize {
    OS.with_borrow_mut(|os| {
        let os = os.as_mut().expect("unexpected native input in unit test");
        os.calls.push(inputs.len());
        os.on_winlogon = matches!(os.blocked, Some(Switch::Winlogon));
        os.blocked = os.after_send.take();
        // A chord is interrupted after two DOWNs. Single UPs always succeed.
        inputs.len().min(2)
    })
}

fn assert_blocked_then_recover(queue: &PendingReleaseQueue, prior: &[usize], pending: usize) {
    assert_eq!(queue.len(), pending);
    OS.with_borrow_mut(|os| {
        let os = os.as_mut().unwrap();
        assert!(os.blocked_probes >= pending);
        assert_eq!(os.calls, prior, "native input reached during hold");
        os.blocked = None;
    });
    assert_eq!(queue.retry_pending_for_epoch(0).unwrap(), pending);
    assert_eq!(queue.retry_pending().unwrap(), 0);
    OS.with_borrow(|os| {
        assert_eq!(os.as_ref().unwrap().calls[prior.len()..], vec![1; pending]);
    });
}

thread_local! {
    static LAYOUT: RefCell<Option<Vec<MonitorInfo>>> = const { RefCell::new(None) };
    static POINTS: RefCell<Vec<(i32, i32)>> = const { RefCell::new(Vec::new()) };
}

pub(super) struct Layout;
impl Drop for Layout {
    fn drop(&mut self) {
        LAYOUT.set(None);
    }
}

/// The screens that Windows itself has now, whatever list the injector gets.
pub(super) fn layout(screens: &[MonitorInfo]) -> Layout {
    LAYOUT.set(Some(screens.to_vec()));
    Layout
}

pub(crate) fn layout_bounds() -> Option<VirtualDesktopBounds> {
    LAYOUT.with_borrow(|screens| {
        let screens = screens.as_ref()?;
        Some(VirtualDesktopBounds::from_monitors(screens).unwrap())
    })
}

pub(crate) fn layout_screen(at: POINT) -> Option<Option<MONITORINFOEXW>> {
    LAYOUT.with_borrow(|screens| {
        let mut found = screens.as_ref()?.iter().map(|screen| {
            let (left, top) = (screen.origin_x, screen.origin_y);
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.rcMonitor = RECT {
                left,
                top,
                right: left + screen.width as i32,
                bottom: top + screen.height as i32,
            };
            for (to, from) in info.szDevice.iter_mut().zip(screen.name.encode_utf16()) {
                *to = from;
            }
            info
        });
        Some(found.find(|info| {
            let r = info.monitorInfo.rcMonitor;
            (r.left..r.right).contains(&at.x) && (r.top..r.bottom).contains(&at.y)
        }))
    })
}

fn screen(id: u32, (origin_x, origin_y): (i32, i32), (width, height): (u32, u32)) -> MonitorInfo {
    MonitorInfo {
        id,
        name: format!(r"\\.\DISPLAY{id}"),
        width,
        height,
        origin_x,
        origin_y,
        ..monitors()[0].clone()
    }
}

fn pointer() -> Win32InputInjector {
    POINTS.take();
    let mut input = Win32InputInjector::with_release_queue(PendingReleaseQueue::new());
    input.send = |inputs, _| {
        // SAFETY: These tests only send mouse records.
        let mouse = unsafe { inputs[0].Anonymous.mi };
        POINTS.with_borrow_mut(|points| points.push((mouse.dx, mouse.dy)));
        Ok(())
    };
    input
}

fn move_to(monitor_id: u32, norm: f32) -> InputEvent {
    InputEvent::MouseMove {
        monitor_id,
        norm_x: norm,
        norm_y: norm,
    }
}

const CLICK: InputEvent = InputEvent::MouseButton {
    button: MouseButtonKind::Left,
    pressed: true,
    suppress_edge_snap: false,
};

const FREE_DRAG: InputEvent = InputEvent::MouseButton {
    button: MouseButtonKind::Left,
    pressed: true,
    suppress_edge_snap: true,
};
const LEFT_UP: InputEvent = InputEvent::MouseButton {
    button: MouseButtonKind::Left,
    pressed: false,
    suppress_edge_snap: false,
};

#[test]
fn edge_snap_is_suspended_only_for_a_requested_drag_and_restored_on_every_exit() {
    let screens = [screen(1, (0, 0), (1920, 1080))];
    let bounds = VirtualDesktopBounds::from_monitors(&screens).unwrap();
    let _layout = layout(&screens);
    for exit in ["up", "release", "lost", "disconnect", "blocked", "retired"] {
        let _desktop = default_desktop();
        let mut input = Win32InputInjector::with_release_queue(PendingReleaseQueue::new());
        let inject =
            |input: &mut Win32InputInjector, ev: &InputEvent| input.inject(ev, &screens, &bounds);
        inject(&mut input, &CLICK).unwrap();
        inject(&mut input, &move_to(1, 0.0)).unwrap();
        inject(&mut input, &LEFT_UP).unwrap();
        OS.with_borrow(|os| assert!(os.as_ref().unwrap().dock_writes.is_empty()));
        inject(&mut input, &FREE_DRAG).unwrap();
        assert!(!dock_moving().unwrap());
        for x in [0.5, 0.9, 1.0] {
            inject(&mut input, &move_to(1, x)).unwrap();
            assert!(!dock_moving().unwrap());
        }
        input.let_go(&key((0x1d, false), false)).unwrap();
        assert!(!dock_moving().unwrap());
        match exit {
            "up" => inject(&mut input, &LEFT_UP).unwrap(),
            "release" => inject(&mut input, &InputEvent::ReleaseAllKeys).unwrap(),
            "lost" => assert_eq!(input.let_go(&LEFT_UP).unwrap(), 1),
            "disconnect" => drop(input),
            "blocked" => {
                OS.with_borrow_mut(|os| os.as_mut().unwrap().blocked = Some(Switch::Winlogon));
                assert!(inject(&mut input, &LEFT_UP).is_err());
                assert_eq!(input.queue.len(), 1);
            }
            "retired" => {
                input.queue.set_desktop_epoch(2);
                inject(&mut input, &move_to(1, 0.5)).unwrap();
            }
            _ => unreachable!(),
        }
        assert!(dock_moving().unwrap(), "{exit}");
        OS.with_borrow(|os| assert_eq!(os.as_ref().unwrap().dock_writes, [false, true]));
    }
}

#[test]
fn edge_snap_is_off_at_press_and_rolls_back_rejected_presses_and_clicks() {
    let _desktop = default_desktop();
    let mut tracker = ModifierTracker::new();
    OS.with_borrow_mut(|os| os.as_mut().unwrap().ignored_dock_writes = 1);
    let failed = win32::submit(&FREE_DRAG, None, &mut tracker, |_, _| {
        assert!(!dock_moving().unwrap());
        Err((0, InputError::Win32("rejected press".into())))
    });
    assert!(failed.is_err());
    assert!(dock_moving().unwrap());
    assert!(!tracker.has_pressed_inputs());

    for _ in 0..2 {
        win32::submit(&FREE_DRAG, None, &mut tracker, |_, _| {
            assert!(!dock_moving().unwrap());
            Ok(())
        })
        .unwrap();
        OS.with_borrow_mut(|os| os.as_mut().unwrap().ignored_dock_writes = 1);
        win32::submit(&LEFT_UP, None, &mut tracker, |_, _| {
            assert!(!dock_moving().unwrap());
            Ok(())
        })
        .unwrap();
        assert!(dock_moving().unwrap());
    }
}

#[test]
fn edge_snap_recovers_before_the_first_move_and_keeps_the_original_setting() {
    let screens = [screen(1, (0, 0), (1920, 1080))];
    let bounds = VirtualDesktopBounds::from_monitors(&screens).unwrap();
    let _layout = layout(&screens);
    for failed_read in [None, Some(1), Some(2)] {
        let _desktop = default_desktop();
        OS.with_borrow_mut(|os| os.as_mut().unwrap().fail_dock_read = failed_read);
        let mut input = Win32InputInjector::with_release_queue(PendingReleaseQueue::new());
        input.inject(&FREE_DRAG, &screens, &bounds).unwrap();
        if failed_read.is_none() {
            // A Windows settings refresh between DOWN and the first move.
            OS.with_borrow_mut(|os| os.as_mut().unwrap().dock_disabled = false);
        }
        input.inject(&move_to(1, 0.5), &screens, &bounds).unwrap();
        assert!(!dock_moving().unwrap());
        input.inject(&FREE_DRAG, &screens, &bounds).unwrap();
        input.inject(&move_to(1, 1.0), &screens, &bounds).unwrap();
        assert!(!dock_moving().unwrap());
        input.inject(&LEFT_UP, &screens, &bounds).unwrap();
        assert!(dock_moving().unwrap());
    }
}

#[test]
fn edge_snap_rechecks_disabled_docking_at_first_motion_and_on_exit() {
    let screens = [screen(1, (0, 0), (1920, 1080))];
    let bounds = VirtualDesktopBounds::from_monitors(&screens).unwrap();
    let _layout = layout(&screens);
    for phase in ["click", "before", "after", "missed"] {
        let _desktop = default_desktop();
        OS.with_borrow_mut(|os| {
            let os = os.as_mut().unwrap();
            os.dock_disabled = true;
            os.fail_dock_read = (phase == "missed").then_some(1);
        });
        let mut input = Win32InputInjector::with_release_queue(PendingReleaseQueue::new());
        input.inject(&FREE_DRAG, &screens, &bounds).unwrap();
        let refresh = || OS.with_borrow_mut(|os| os.as_mut().unwrap().dock_disabled = false);
        if phase == "before" {
            refresh();
        }
        if phase != "click" {
            input.inject(&move_to(1, 1.0), &screens, &bounds).unwrap();
            assert!(!dock_moving().unwrap(), "{phase}");
        }
        if matches!(phase, "click" | "after") {
            refresh();
        }
        match phase {
            "before" => drop(input),
            "after" => {
                input.release_all_stuck_keys().unwrap();
            }
            _ => {
                input.inject(&LEFT_UP, &screens, &bounds).unwrap();
            }
        }
        assert!(!dock_moving().unwrap(), "{phase}");
        OS.with_borrow(|os| {
            let writes = &os.as_ref().unwrap().dock_writes;
            assert!(
                !writes.is_empty() && writes.iter().all(|&on| !on),
                "{phase}"
            );
        });
    }
}

#[test]
fn edge_snap_preserves_disabled_docking_and_skips_secure_desktops() {
    let screens = [screen(1, (0, 0), (1920, 1080))];
    let bounds = VirtualDesktopBounds::from_monitors(&screens).unwrap();
    let _layout = layout(&screens);
    for (disabled, blocked) in [
        (true, None),
        (false, Some(Switch::Winlogon)),
        (false, Some(Switch::ScreenSaver)),
    ] {
        let _desktop = simulate(blocked, None);
        OS.with_borrow_mut(|os| os.as_mut().unwrap().dock_disabled = disabled);
        let mut input = Win32InputInjector::with_secure_desktop(PendingReleaseQueue::new(), true);
        let down = input.inject(&FREE_DRAG, &screens, &bounds);
        assert_eq!(down.is_err(), matches!(blocked, Some(Switch::ScreenSaver)));
        OS.with_borrow_mut(|os| os.as_mut().unwrap().blocked = None);
        input.inject(&move_to(1, 1.0), &screens, &bounds).unwrap();
        input.release_all_stuck_keys().unwrap();
        assert_eq!(dock_moving().unwrap(), !disabled);
        OS.with_borrow(|os| {
            let writes = &os.as_ref().unwrap().dock_writes;
            if disabled {
                assert_eq!(writes, &[false]);
            } else {
                assert!(writes.is_empty());
            }
        });
    }
}

#[test]
fn a_screen_that_cannot_be_captured_does_not_stop_the_pointer() {
    // The list has only screen 2. Windows also has screen 1, which cannot be captured.
    for (hidden, listed, first, last) in [
        // Left of it: 3200 x 1080 in total.
        (
            screen(1, (0, 0), (1280, 800)),
            screen(2, (1280, 0), (1920, 1080)),
            (26222, 0),
            (65535, 65535),
        ),
        // Above it: 1920 x 1880 in total.
        (
            screen(1, (0, -800), (1280, 800)),
            screen(2, (0, 0), (1920, 1080)),
            (0, 27902),
            (65535, 65535),
        ),
        // Right of it: 3200 x 1080 in total.
        (
            screen(1, (1920, 0), (1280, 800)),
            screen(2, (0, 0), (1920, 1080)),
            (0, 0),
            (39313, 65535),
        ),
    ] {
        let _layout = layout(&[hidden, listed.clone()]);
        let list = [listed];
        let bounds = VirtualDesktopBounds::from_monitors(&list).unwrap();
        let mut input = pointer();
        input.inject(&move_to(2, 0.0), &list, &bounds).unwrap();
        input.inject(&move_to(2, 1.0), &list, &bounds).unwrap();
        input.inject(&CLICK, &list, &bounds).unwrap();
        assert_eq!(POINTS.take(), [first, last, (0, 0)]);
    }
}

#[test]
fn an_old_monitor_list_still_moves_and_clicks_nothing() {
    let list = [
        screen(1, (0, 0), (1920, 1080)),
        screen(2, (1920, 0), (1920, 1080)),
    ];
    let bounds = VirtualDesktopBounds::from_monitors(&list).unwrap();
    let [first, second] = list.clone();
    let swapped = [
        MonitorInfo {
            origin_x: 1920,
            ..first.clone()
        },
        MonitorInfo {
            origin_x: 0,
            ..second.clone()
        },
    ];
    for now in [
        // Unplugged, moved, resized, or replaced. The last two keep the outer bounds.
        vec![first.clone()],
        vec![first.clone(), screen(2, (-1920, 0), (1920, 1080))],
        vec![first.clone(), screen(2, (1920, 0), (1280, 800))],
        vec![first.clone(), screen(2, (1920, 0), (2560, 1440))],
        vec![first.clone(), screen(3, (1920, 0), (1920, 1080))],
        swapped.to_vec(),
    ] {
        let _layout = layout(&now);
        let mut input = pointer();
        for event in [move_to(1, 0.5), move_to(2, 0.5), CLICK] {
            assert!(matches!(
                input.inject(&event, &list, &bounds),
                Err(InputError::InvalidBounds)
            ));
        }
        assert!(POINTS.take().is_empty());
        assert!(!input.tracker.has_pressed_inputs());
    }
    let _layout = layout(&list);
    let mut input = pointer();
    input.inject(&move_to(2, 0.0), &list, &bounds).unwrap();
    assert_eq!(POINTS.take(), [(32776, 0)]);
}

#[test]
fn the_screens_of_this_pc_match_their_own_list() {
    let _dpi = win32::physical_dpi().unwrap();
    let list = crate::window_move::connected_screens();
    let (_, desktop) = win32::validate_desktop(&list).unwrap();
    assert_eq!(desktop, VirtualDesktopBounds::from_monitors(&list).unwrap());
    // One of several screens is enough, but it must be the same one.
    let mut one = list[..1].to_vec();
    assert!(win32::validate_desktop(&one).is_ok());
    one[0].width += 1;
    assert!(win32::validate_desktop(&one).is_err());
}

const SECURE_BLOCKED_SWITCHES: [Switch; 3] =
    [Switch::ScreenSaver, Switch::QueryError, Switch::Console];

#[test]
fn screen_saver_exception_is_limited_to_the_wake_move() {
    for (desktop, secure, expected) in [
        (None, false, 1),
        (Some(Switch::ScreenSaver), false, 1),
        (Some(Switch::Winlogon), false, 0),
        (Some(Switch::Winlogon), true, 1),
        (Some(Switch::QueryError), true, 0),
        (Some(Switch::Console), true, 0),
    ] {
        let _reset = simulate(desktop, desktop);
        crate::scope::wake_input(secure);
        OS.with_borrow(|os| assert_eq!(os.as_ref().unwrap().calls, vec![1; expected]));
        if matches!(desktop, Some(Switch::ScreenSaver)) {
            assert!(crate::win32::require_active_desktop(true).is_err());
        }
    }
}

#[test]
fn fresh_session_retires_epoch_zero_cleanup_and_preserves_secure_policy() {
    let _reset = simulate(Some(Switch::Winlogon), None);
    let queue = PendingReleaseQueue::new();
    let mut old = Win32InputInjector::with_secure_desktop(queue.clone(), true);
    old.tracker.record_key(0x1d, false, true);
    assert_eq!(old.drain_into_queue(), 1);
    old.tracker.record_key(0x2a, false, true);
    queue.clear_for_new_session();
    assert!(queue.is_empty());
    let mut current = queue.tracker();
    current.record_on(crate::tracking::Held::Scan(0x1e, false), true, true);
    assert_eq!(current.drain_into_queue(&queue), 1);
    drop(old);
    assert_eq!(queue.retry_pending_for_epoch(0).unwrap(), 1);
    OS.with_borrow(|os| assert_eq!(os.as_ref().unwrap().calls, [1]));
}

#[test]
fn blocked_second_shift_cannot_keep_the_first_shift_down_after_return() {
    let bounds = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
    for (allow, switches) in [
        (false, SWITCHES.as_slice()),
        (true, SECURE_BLOCKED_SWITCHES.as_slice()),
    ] {
        for &switch in switches {
            for (first, second) in [(0x2a, 0x36), (0x36, 0x2a)] {
                let _reset = simulate(None, Some(switch));
                let queue = PendingReleaseQueue::new();
                let mut input = Win32InputInjector::with_secure_desktop(queue.clone(), allow);
                input
                    .inject(&key((first, false), true), &[], &bounds)
                    .unwrap();
                assert!(input
                    .inject(&key((second, true), true), &[], &bounds)
                    .is_err());
                assert_eq!(input.tracker.pressed_key_count(), 1);
                assert!(queue.is_empty());
                OS.with_borrow_mut(|os| {
                    let os = os.as_mut().unwrap();
                    assert_eq!(os.calls, [1]);
                    assert_eq!(os.blocked_probes, 1);
                    os.blocked = None;
                });
                input
                    .inject(&key((first, true), false), &[], &bounds)
                    .unwrap();
                assert!(!input.tracker.has_pressed_inputs());
                assert!(queue.is_empty());
                OS.with_borrow(|os| assert_eq!(os.as_ref().unwrap().calls, [1, 1]));
            }
        }
    }
}

#[test]
fn default_mode_rejects_winlogon_and_secure_mode_still_blocks_screensaver() {
    let bounds = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
    for (flag, switches) in [
        (false, SWITCHES.as_slice()),
        (true, SECURE_BLOCKED_SWITCHES.as_slice()),
    ] {
        for &switch in switches {
            let _reset = simulate(None, Some(switch));
            let queue = PendingReleaseQueue::new();
            let mut input = Win32InputInjector::with_secure_desktop(queue.clone(), flag);
            input
                .inject(&key((0x36, false), true), &[], &bounds)
                .unwrap();
            assert!(input
                .inject(&key((0x35, false), true), &[], &bounds)
                .is_err());
            assert!(input
                .inject(&key((0x36, true), false), &[], &bounds)
                .is_err());
            assert!(input.retry_pending().is_err());
            assert!(queue.retry_pending_for_epoch(1).is_err());
            drop(input);
            assert_blocked_then_recover(&queue, &[1], 1);
        }
    }
}

#[test]
fn secure_desktop_injector_accepts_default_and_winlogon_but_rejects_screensaver() {
    let bounds = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();

    // Overlapping Shift, an ordinary key, releases and drop cleanup all work on Winlogon.
    let _reset = simulate(Some(Switch::Winlogon), Some(Switch::Winlogon));
    let queue = PendingReleaseQueue::new();
    let mut input = Win32InputInjector::with_secure_desktop(queue.clone(), true);
    input
        .inject(&key((0x36, false), true), &[], &bounds)
        .unwrap();
    input
        .inject(&key((0x2a, false), true), &[], &bounds)
        .unwrap();
    input
        .inject(&key((0x35, false), true), &[], &bounds)
        .unwrap();
    input
        .inject(&key((0x35, false), false), &[], &bounds)
        .unwrap();
    drop(input);
    assert!(queue.is_empty());
    OS.with_borrow(|os| assert_eq!(os.as_ref().unwrap().calls, [1, 1, 1, 1]));

    // Start directly on Winlogon: injection works, then ScreenSaver blocks and Winlogon recovers retry.
    let _reset = simulate(Some(Switch::Winlogon), Some(Switch::ScreenSaver));
    let queue = PendingReleaseQueue::new();
    let mut input = Win32InputInjector::with_secure_desktop(queue.clone(), true);
    input
        .inject(&key((0x1d, false), true), &[], &bounds)
        .unwrap();
    assert!(input
        .inject(&key((0x1e, false), true), &[], &bounds)
        .is_err());
    drop(input);
    assert_eq!(queue.len(), 1);
    OS.with_borrow_mut(|os| {
        os.as_mut().unwrap().blocked = Some(Switch::Winlogon);
    });
    assert_eq!(queue.retry_pending_for_epoch(0).unwrap(), 1);
    assert!(queue.is_empty());
    // Epoch change preserves secure desktop policy on this queue.
    queue.set_desktop_epoch(2);
    let mut tracker = queue.tracker();
    tracker.record_on(crate::tracking::Held::Scan(0x1d, false), true, true);
    tracker.drain_into_queue(&queue);
    assert_eq!(queue.retry_pending_for_epoch(2).unwrap(), 1);
    assert!(queue.is_empty());
}

#[test]
fn a_key_pressed_on_default_is_never_released_on_winlogon() {
    let bounds = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
    let sent = || OS.with_borrow(|os| os.as_ref().unwrap().calls.len());
    let switch = |to| OS.with_borrow_mut(|os| os.as_mut().unwrap().blocked = to);
    // UAC control is allowed, and the prompt appears right after the key press.
    let _reset = simulate(None, Some(Switch::Winlogon));
    let queue = PendingReleaseQueue::new();
    let mut input = Win32InputInjector::with_secure_desktop(queue.clone(), true);
    let shift = |scan, pressed| key((scan, false), pressed);
    input.inject(&shift(0x36, true), &[], &bounds).unwrap();
    // Not the second Shift, a repeat, the key-up, the retry timer or the epoch change.
    assert!(input.inject(&shift(0x2a, true), &[], &bounds).is_err());
    assert!(input.inject(&shift(0x36, false), &[], &bounds).is_err());
    for _ in 0..2 {
        assert!(input.retry_pending().is_err());
        assert!(queue.retry_pending().is_err());
        assert!(input.release_all_stuck_keys().is_err());
    }
    assert_eq!((queue.len(), sent()), (1, 1));
    drop(input);
    assert_eq!((queue.len(), sent()), (1, 1));
    switch(None);
    assert_eq!(queue.retry_pending().unwrap(), 1);
    assert_eq!(sent(), 2);

    // A key-up without a press, such as one from before the switch, stays away too.
    switch(Some(Switch::Winlogon));
    let mut input = Win32InputInjector::with_secure_desktop(queue.clone(), true);
    assert!(input.inject(&shift(0x1d, false), &[], &bounds).is_err());
    assert_eq!(sent(), 2);
    // A key that was pressed on Winlogon is released there, or on Default once it is gone.
    for back in [Some(Switch::Winlogon), None] {
        switch(Some(Switch::Winlogon));
        let before = sent();
        input.inject(&shift(0x1e, true), &[], &bounds).unwrap();
        switch(back);
        assert_eq!(input.release_all_stuck_keys().unwrap(), 1);
        assert_eq!(sent(), before + 2);
    }
}

#[test]
fn a_held_key_is_not_released_on_winlogon_after_the_policy_is_turned_off() {
    let bounds = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
    let sent = || OS.with_borrow(|os| os.as_ref().unwrap().calls.len());
    let _reset = simulate(None, Some(Switch::Winlogon));
    let queue = PendingReleaseQueue::new();
    let mut input = Win32InputInjector::with_secure_desktop(queue.clone(), true);
    input
        .inject(&key((0x1d, false), true), &[], &bounds)
        .unwrap();
    input.set_secure_desktop(false);
    assert!(input.release_all_stuck_keys().is_err());
    // The same queue may outlive the injector and move to a new desktop epoch.
    drop(input);
    assert!(queue.retry_pending().is_err());
    assert_eq!((queue.len(), sent()), (1, 1));
    OS.with_borrow_mut(|os| os.as_mut().unwrap().blocked = None);
    assert_eq!(queue.retry_pending().unwrap(), 1);

    // An injector that is built without the policy turns it off for the queue as well.
    let _reset = simulate(Some(Switch::Winlogon), None);
    let queue = PendingReleaseQueue::new();
    let mut held = queue.tracker();
    held.record_key(0x1d, false, true);
    held.drain_into_queue(&queue);
    let _secure = Win32InputInjector::with_secure_desktop(queue.clone(), true);
    // A release that was set aside waits for the Default desktop even while it is allowed.
    assert!(queue.retry_on_default_desktop().is_err());
    assert_eq!((queue.len(), sent()), (1, 0));
    let _strict = Win32InputInjector::with_secure_desktop(queue.clone(), false);
    assert!(queue.retry_pending().is_err());
    assert_eq!((queue.len(), sent()), (1, 0));
    OS.with_borrow_mut(|os| os.as_mut().unwrap().blocked = None);
    assert_eq!(queue.retry_on_default_desktop().unwrap(), 1);
}

#[test]
fn default_injector_and_process_queue_always_reject_winlogon() {
    let bounds = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
    let _reset = simulate(Some(Switch::Winlogon), None);
    let queue = PendingReleaseQueue::new();
    let mut strict = Win32InputInjector::with_secure_desktop(queue.clone(), false);
    assert!(strict
        .inject(&key((0x1e, false), true), &[], &bounds)
        .is_err());
    strict.tracker.record_key(0x1d, false, true);
    drop(strict);
    assert_eq!(queue.len(), 1);
    assert!(queue.retry_pending().is_err());
    OS.with_borrow(|os| assert!(os.as_ref().unwrap().calls.is_empty()));

    // Process default queue stays strict Default-only even if passed to with_secure_desktop(..., true).
    let proc_queue = PendingReleaseQueue::for_process();
    let _secure = Win32InputInjector::with_secure_desktop(proc_queue.clone(), true);
    let mut tracker = proc_queue.tracker();
    tracker.record_key(0x1d, false, true);
    tracker.drain_into_queue(&proc_queue);
    assert!(proc_queue.retry_pending().is_err());
    // Clean up static process queue on Default desktop so other tests see it empty.
    OS.with_borrow_mut(|os| os.as_mut().unwrap().blocked = None);
    assert_eq!(proc_queue.retry_pending().unwrap(), 1);
    assert!(proc_queue.is_empty());
}

#[test]
fn retry_rechecks_before_each_up_and_stops_native_calls_on_switch() {
    for switch in SWITCHES {
        let _reset = simulate(None, Some(switch));
        let queue = PendingReleaseQueue::new();
        let mut injector = Win32InputInjector::with_release_queue(queue.clone());
        for scan in [0x1d, 0x2a, 0x1e] {
            injector.tracker.record_key(scan, false, true);
        }
        assert_eq!(injector.drain_into_queue(), 3);
        assert!(queue.retry_pending_for_epoch(0).is_err());
        // Only the first UP reached the OS, before the switch.
        assert_blocked_then_recover(&queue, &[1], 2);
    }
}

#[test]
fn drop_on_protected_desktop_makes_zero_native_calls() {
    for switch in SWITCHES {
        let _reset = simulate(Some(switch), None);
        let queue = PendingReleaseQueue::new();
        let mut injector = Win32InputInjector::with_release_queue(queue.clone());
        injector.tracker.record_key(0x1d, false, true);
        injector
            .tracker
            .record_mouse_button(MouseButtonKind::Left, true);
        drop(injector);
        assert_blocked_then_recover(&queue, &[], 2);
    }
}

#[test]
fn partial_chord_never_sends_compensating_ups_after_switch() {
    let bounds = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
    for switch in SWITCHES {
        let _reset = simulate(None, Some(switch));
        let queue = PendingReleaseQueue::new();
        let mut injector = Win32InputInjector::with_release_queue(queue.clone());
        injector.chord_clear = |_| true;
        let chord = InputEvent::KeyChord {
            steps: chord::steps(&[(0x38, false), (0x0f, false)]),
        };
        assert!(injector.inject(&chord, &[], &bounds).is_err());
        assert_eq!(queue.len(), 2);
        OS.with_borrow(|os| assert_eq!(os.as_ref().unwrap().blocked_probes, 2));
        drop(injector);
        // The sole native call is the original, partially accepted chord.
        assert_blocked_then_recover(&queue, &[4], 2);
    }
}
