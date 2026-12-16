//! Keep the real injector, release queue, desktop gate and partial-send path.
//! Only the OS desktop observations and final SendInput syscall are simulated.
use super::*;
use std::cell::RefCell;
use windows::Win32::UI::Input::KeyboardAndMouse::INPUT;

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
    calls: Vec<usize>,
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

pub(super) fn default_desktop() -> impl Drop {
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

pub(crate) fn send(inputs: &[INPUT]) -> usize {
    OS.with_borrow_mut(|os| {
        let os = os.as_mut().expect("unexpected native input in unit test");
        os.calls.push(inputs.len());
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
    current.record_key(0x1e, false, true);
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

    // Inject across Default -> Winlogon transition including overlapping Shift and drop cleanup.
    let _reset = simulate(None, Some(Switch::Winlogon));
    let queue = PendingReleaseQueue::new();
    let mut input = Win32InputInjector::with_secure_desktop(queue.clone(), true);
    input
        .inject(&key((0x36, false), true), &[], &bounds)
        .unwrap();
    // Now on Winlogon: second Shift, ordinary key, releases, and drop all succeed.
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
    tracker.record_key(0x1d, false, true);
    tracker.drain_into_queue(&queue);
    assert_eq!(queue.retry_pending_for_epoch(2).unwrap(), 1);
    assert!(queue.is_empty());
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
