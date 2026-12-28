use super::*;

pub(crate) mod desktop;
mod recovery;

mod chord {
    use super::*;
    use std::cell::RefCell;
    use tailnet_desk_protocol::KeyChordStep;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
        KEYEVENTF_SCANCODE,
    };

    pub(super) fn steps(keys: &[(u16, bool)]) -> Vec<KeyChordStep> {
        keys.iter()
            .map(|&(scancode, extended)| KeyChordStep {
                scancode,
                extended,
                pressed: true,
                virtual_key: None,
            })
            .chain(keys.iter().rev().map(|&(scancode, extended)| KeyChordStep {
                scancode,
                extended,
                pressed: false,
                virtual_key: None,
            }))
            .collect()
    }

    #[derive(Default)]
    struct SenderLog {
        batches: Vec<Vec<KEYBDINPUT>>,
        limit: Option<usize>,
        reject_ups: Vec<u16>,
    }

    thread_local! {
        static LOG:RefCell<SenderLog>=RefCell::new(SenderLog::default());
    }

    fn record(inputs: &[INPUT], _: bool) -> Result<(), (usize, InputError)> {
        let batch: Vec<_> = inputs
            .iter()
            .map(|record| {
                assert_eq!(record.r#type, INPUT_KEYBOARD);
                // SAFETY: The tag identifies an initialized keyboard record.
                unsafe { record.Anonymous.ki }
            })
            .collect();
        LOG.with_borrow_mut(|log| {
            let rejected = batch.len() == 1 && log.reject_ups.contains(&batch[0].wScan);
            log.batches.push(batch);
            let sent = if rejected {
                0
            } else {
                log.limit.take().unwrap_or(inputs.len())
            };
            if sent < inputs.len() {
                Err((sent, InputError::Win32("simulated interruption".into())))
            } else {
                Ok(())
            }
        })
    }

    fn injector(limit: usize) -> Win32InputInjector {
        LOG.set(SenderLog {
            limit: Some(limit),
            ..Default::default()
        });
        let mut injector = Win32InputInjector::with_release_queue(PendingReleaseQueue::new());
        injector.send = record;
        injector.chord_clear = |_| true;
        injector
    }

    #[test]
    fn shift_stays_down_across_slash_with_mismatched_e0_hints() {
        let bounds = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
        for shift in [0x2a, 0x36] {
            for extended in [false, true] {
                let mut input = injector(1);
                let sequence = [
                    (shift, extended, true, 1),
                    (0x35, false, true, 2),
                    (0x35, false, false, 1),
                    (shift, !extended, false, 0),
                ];
                for (scan, ext, pressed, held) in sequence {
                    input
                        .inject(&key((scan, ext), pressed), &[], &bounds)
                        .unwrap();
                    assert_eq!(input.tracker.pressed_key_count(), held);
                    assert!(input.queue.is_empty());
                }
                drop(input);
                LOG.with_borrow(|log| {
                    assert_eq!(log.batches.len(), sequence.len());
                    for (batch, (scan, _, pressed, _)) in log.batches.iter().zip(sequence) {
                        assert_eq!(batch.len(), 1);
                        let k = batch[0];
                        let mut flags = KEYEVENTF_SCANCODE;
                        if !pressed {
                            flags |= KEYEVENTF_KEYUP;
                        }
                        let expected = if scan == shift { 0x2a } else { scan };
                        assert_eq!((k.wVk.0, k.wScan, k.dwFlags), (0, expected, flags));
                    }
                });
            }
        }
    }

    #[test]
    fn retried_shift_up_and_resend_with_different_e0_hints_release_once() {
        let bounds = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
        let mut input = injector(1);
        input
            .inject(&key((0x36, true), true), &[], &bounds)
            .unwrap();
        LOG.with_borrow_mut(|log| log.limit = Some(0));
        assert!(input
            .inject(&key((0x36, false), false), &[], &bounds)
            .is_err());
        assert_eq!(input.queue.len(), 1);
        input
            .inject(&key((0x36, true), false), &[], &bounds)
            .unwrap();
        assert!(input.queue.is_empty());
        drop(input);
        LOG.with_borrow(|log| {
            assert_eq!(log.batches.len(), 3);
            let retry = log.batches[2][0];
            assert_eq!(retry.wScan, 0x2a);
            assert_eq!(retry.dwFlags, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP);
        });
    }

    #[test]
    fn overlapping_shifts_repeat_and_release_only_at_the_last_up() {
        let _desktop = desktop::default_desktop();
        let bounds = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
        for (first, second) in [(0x2a, 0x36), (0x36, 0x2a)] {
            for (up, last) in [(first, second), (second, first)] {
                let mut input = injector(1);
                for (scan, pressed) in [
                    (first, true),
                    (first, true),
                    (second, true),
                    (up, false),
                    (up, false),
                    (0x35, true),
                    (0x35, false),
                    (last, false),
                    (last, false),
                ] {
                    input
                        .inject(&key((scan, false), pressed), &[], &bounds)
                        .unwrap();
                }
                assert_eq!(input.release_all_stuck_keys().unwrap(), 0);
                LOG.with_borrow(|log| {
                    let events: Vec<_> = log
                        .batches
                        .iter()
                        .flatten()
                        .map(|k| (k.wScan, k.dwFlags))
                        .collect();
                    let down = KEYEVENTF_SCANCODE;
                    let up = down | KEYEVENTF_KEYUP;
                    assert_eq!(events, [(0x2a, down), (0x35, down), (0x35, up), (0x2a, up)]);
                });
            }
        }
    }

    #[test]
    fn another_failed_release_cannot_lift_shift_while_one_side_remains() {
        let _desktop = desktop::default_desktop();
        let bounds = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
        let mut input = injector(1);
        for scan in [0x2a, 0x36, 0x35] {
            input
                .inject(&key((scan, false), true), &[], &bounds)
                .unwrap();
        }
        LOG.with_borrow_mut(|log| log.reject_ups.push(0x35));
        for scan in [0x35, 0x2a] {
            assert!(input
                .inject(&key((scan, false), false), &[], &bounds)
                .is_err());
        }
        assert_eq!(input.queue.len(), 1);
        assert_eq!(input.tracker.pressed_key_count(), 1);
        LOG.with_borrow_mut(|log| log.reject_ups.clear());
        assert_eq!(input.retry_pending().unwrap(), 1);
        input
            .inject(&key((0x36, false), false), &[], &bounds)
            .unwrap();
        assert_eq!(input.release_all_stuck_keys().unwrap(), 0);
        LOG.with_borrow(|log| {
            let scans: Vec<_> = log.batches.iter().flatten().map(|k| k.wScan).collect();
            assert_eq!(scans, [0x2a, 0x35, 0x35, 0x35, 0x35, 0x2a]);
        });
    }

    #[test]
    fn failed_down_never_owns_shift_and_release_all_deduplicates_both_sides() {
        let _desktop = desktop::default_desktop();
        let bounds = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
        let mut input = injector(0);
        assert!(input
            .inject(&key((0x36, false), true), &[], &bounds)
            .is_err());
        assert!(!input.tracker.has_pressed_inputs());
        assert!(input.queue.is_empty());
        for scan in [0x36, 0x2a] {
            input
                .inject(&key((scan, false), true), &[], &bounds)
                .unwrap();
        }
        LOG.with_borrow_mut(|log| log.limit = Some(0));
        assert!(input.release_all_stuck_keys().is_err());
        assert_eq!(input.queue.len(), 1);
        assert_eq!(input.retry_pending().unwrap(), 1);
        assert_eq!(input.release_all_stuck_keys().unwrap(), 0);
        LOG.with_borrow(|log| {
            assert_eq!(log.batches.len(), 4);
            for batch in &log.batches[2..] {
                assert_eq!(batch[0].wScan, 0x2a);
                assert_eq!(batch[0].dwFlags, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP);
            }
        });
    }

    #[test]
    fn partial_right_shift_chord_releases_only_the_inserted_prefix_in_reverse() {
        let bounds = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
        let event = InputEvent::KeyChord {
            steps: steps(&[(0x36, false), (0x35, false)]),
        };
        let expected: &[&[u16]] = &[&[], &[0x2a], &[0x35, 0x2a], &[0x2a], &[]];
        for (sent, &releases) in expected.iter().enumerate() {
            let mut input = injector(sent);
            assert_eq!(input.inject(&event, &[], &bounds).is_ok(), sent == 4);
            assert!(input.queue.is_empty());
            assert!(!input.tracker.has_pressed_inputs());
            drop(input);
            LOG.with_borrow(|log| {
                let scans: Vec<_> = log.batches[0].iter().map(|k| k.wScan).collect();
                assert_eq!(scans, [0x2a, 0x35, 0x35, 0x2a]);
                let ups: Vec<_> = log.batches[1..]
                    .iter()
                    .flatten()
                    .map(|k| {
                        assert_eq!(k.dwFlags, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP);
                        k.wScan
                    })
                    .collect();
                assert_eq!(ups, releases);
            });
        }
    }

    #[test]
    fn six_presets_all_34_insertion_boundaries() {
        const WIN: (u16, bool) = (0x5b, true);
        const ALT: (u16, bool) = (0x38, false);
        const CTRL: (u16, bool) = (0x1d, false);
        const SHIFT: (u16, bool) = (0x2a, false);
        let presets: &[&[(u16, bool)]] = &[
            &[WIN, (0x20, false)],
            &[WIN, (0x26, false)],
            &[WIN, (0x2f, false)],
            &[ALT, (0x0f, false)],
            &[CTRL, SHIFT, (0x01, false)],
            &[WIN, SHIFT, (0x1f, false)],
        ];
        let b = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
        let mut cases = 0;
        for keys in presets {
            let request = InputEvent::KeyChord { steps: steps(keys) };
            let count = keys.len() * 2;
            for sent in 0..=count {
                cases += 1;
                let mut input = injector(sent);
                assert_eq!(input.inject(&request, &[], &b).is_ok(), sent == count);
                assert!(!input.tracker.has_pressed_inputs());
                assert!(input.queue.is_empty());
                drop(input);
                let remaining = sent.min(count - sent);
                LOG.with_borrow(|log| {
                    assert_eq!(log.batches.len(), 1 + remaining);
                    let first = &log.batches[0];
                    assert_eq!(first.len(), count);
                    for (idx, ki) in first.iter().enumerate() {
                        let (scan, ext) = keys[idx.min(count - 1 - idx)];
                        let mut flags = KEYEVENTF_SCANCODE;
                        if ext {
                            flags |= KEYEVENTF_EXTENDEDKEY;
                        }
                        if idx >= keys.len() {
                            flags |= KEYEVENTF_KEYUP;
                        }
                        assert_eq!((ki.wVk.0, ki.wScan, ki.dwFlags), (0, scan, flags));
                    }
                    for (release, &(scan, ext)) in
                        log.batches[1..].iter().zip(keys[..remaining].iter().rev())
                    {
                        assert_eq!(release.len(), 1);
                        assert_eq!(release[0].wScan, scan);
                        assert!(release[0].dwFlags.contains(KEYEVENTF_KEYUP));
                        assert_eq!(release[0].dwFlags.contains(KEYEVENTF_EXTENDEDKEY), ext);
                    }
                });
            }
        }
        assert_eq!(cases, 34);
    }

    #[test]
    fn reverse_order_survives_retry_and_drop_without_replaying_chord() {
        let b = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
        let request = InputEvent::KeyChord {
            steps: steps(&[(0x1d, false), (0x38, false), (0x01, false)]),
        };
        let mut input = injector(3);
        let queue = input.pending_release_queue();
        LOG.with_borrow_mut(|log| log.reject_ups = vec![0x38, 0x1d]);
        assert!(input.inject(&request, &[], &b).is_err());
        assert_eq!(queue.len(), 2);
        drop(input);
        assert_eq!(queue.len(), 2);
        LOG.with_borrow_mut(|log| log.reject_ups.clear());
        assert_eq!(queue.retry_with(record).unwrap(), 2);
        assert!(queue.is_empty());
        LOG.with_borrow(|log| {
            let ups: Vec<_> = log.batches[1..]
                .iter()
                .map(|batch| {
                    assert_eq!(batch.len(), 1);
                    assert!(batch[0].dwFlags.contains(KEYEVENTF_KEYUP));
                    batch[0].wScan
                })
                .collect();
            assert_eq!(ups, [0x01, 0x38, 0x1d, 0x38, 0x1d, 0x38, 0x1d]);
        });
    }

    #[test]
    fn ime_steps_are_not_expanded_and_partial_up_uses_the_same_vk() {
        let b = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
        for vk in [0x13, 0x15, 0x19] {
            let mut changes = steps(&[(0x2a, false), (0, false)]);
            changes[1].virtual_key = Some(vk);
            changes[2].virtual_key = Some(vk);
            let mut input = injector(2);
            assert!(input
                .inject(&InputEvent::KeyChord { steps: changes }, &[], &b)
                .is_err());
            LOG.with_borrow(|log| {
                let batch = &log.batches[0];
                assert_eq!(batch.len(), 4);
                assert_eq!(
                    (batch[1].wVk.0, batch[1].wScan, batch[1].dwFlags.0),
                    (vk, 0, 0)
                );
                assert_eq!((batch[2].wVk.0, batch[2].dwFlags), (vk, KEYEVENTF_KEYUP));
                assert_eq!(
                    (log.batches[1][0].wVk.0, log.batches[1][0].dwFlags),
                    (vk, KEYEVENTF_KEYUP)
                );
                assert_eq!(log.batches[2][0].wScan, 0x2a);
            });
        }
    }

    #[test]
    fn invalid_chords_are_rejected_before_any_submission() {
        let b = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
        let mut input = injector(0);
        let mut mock = MockInputInjector::new();
        let mut unbalanced = steps(&[(0x5b, true), (0x20, false)]);
        unbalanced.swap(2, 3);
        let mut too_long = steps(&[(0x1d, false); 9]);
        too_long.pop();
        for steps in [
            vec![],
            too_long,
            unbalanced,
            steps(&[(0x1d, false), (0x38, false), (0x53, true)]),
            steps(&[(0x5b, false), (0x20, false)]),
            steps(&[(0xe05b, true), (0x20, false)]),
            steps(&[(0x1d, false), (0x1d, false), (0x20, false)]),
            steps(&[(0x2a, false), (0x36, false), (0x35, false)]),
            steps(&[(0x36, false), (0x2a, false), (0x35, false)]),
        ] {
            let event = InputEvent::KeyChord { steps };
            assert!(input.inject(&event, &[], &b).is_err());
            assert!(mock.inject(&event, &[], &b).is_err());
        }
        assert!(mock.events.is_empty());
        LOG.with_borrow(|log| assert!(log.batches.is_empty()));
    }

    #[test]
    fn occupied_or_pending_input_never_runs_a_new_chord() {
        let b = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
        let event = InputEvent::KeyChord {
            steps: steps(&[(0x5b, true), (0x20, false)]),
        };
        let mut input = injector(4);
        input.chord_clear = |_| false;
        assert!(input.inject(&event, &[], &b).is_err());
        input.chord_clear = |_| true;
        input
            .tracker
            .record_mouse_button(MouseButtonKind::Left, true);
        assert!(input.inject(&event, &[], &b).is_err());
        assert!(input.tracker.has_pressed_inputs());
        input
            .tracker
            .record_mouse_button(MouseButtonKind::Left, false);
        input.tracker.record_key(0x1d, false, true);
        input.drain_into_queue();
        assert!(input.inject(&event, &[], &b).is_err());
        LOG.with_borrow(|log| {
            assert_eq!(log.batches.len(), 1);
            assert_eq!(log.batches[0].len(), 1);
            assert_eq!(log.batches[0][0].wScan, 0x1d);
            assert!(log.batches[0][0].dwFlags.contains(KEYEVENTF_KEYUP));
        });
    }

    #[test]
    fn mock_records_atomic_success_and_partial_win_d_compensation() {
        let b = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
        let win = (0x5b, true);
        let d = (0x20, false);
        let event = InputEvent::KeyChord {
            steps: steps(&[win, d]),
        };
        let mut mock = MockInputInjector::new();
        mock.simulate_chord_insertion(2);
        assert!(mock.inject(&event, &[], &b).is_err());
        assert_eq!(
            mock.events,
            [key(win, true), key(d, true), key(d, false), key(win, false)]
        );
        mock.inject(&event, &[], &b).unwrap();
        assert_eq!(mock.events.last(), Some(&event));
        assert_eq!(mock.release_all_stuck_keys().unwrap(), 0);
    }
}

fn monitors() -> [MonitorInfo; 2] {
    [
        MonitorInfo {
            id: 3,
            name: "Left".into(),
            width: 1920,
            height: 1080,
            origin_x: -1920,
            origin_y: -360,
            dpi_scale_percent: 100,
            is_primary: false,
            is_virtual: false,
        },
        MonitorInfo {
            id: 7,
            name: "Primary".into(),
            width: 2560,
            height: 1440,
            origin_x: 0,
            origin_y: 0,
            dpi_scale_percent: 150,
            is_primary: true,
            is_virtual: false,
        },
    ]
}

#[test]
fn mixed_dpi_negative_origin_edges_center_and_clamp() {
    let ms = monitors();
    let b = VirtualDesktopBounds::from_monitors(&ms).unwrap();
    assert_eq!(
        b,
        VirtualDesktopBounds {
            left: -1920,
            top: -360,
            width: 4480,
            height: 1800
        }
    );
    for (i, x, y, expected) in [
        (0, 0.0, 0.0, (0, 0)),
        (0, 0.5, 0.5, (14046, 19671)),
        (0, 1.0, 1.0, (28078, 39306)),
        (1, 0.0, 0.0, (28093, 13114)),
        (1, 0.5, 0.5, (46821, 39343)),
        (1, 1.0, 1.0, (65535, 65535)),
        (0, -3.0, 5.0, (0, 39306)),
        (1, 2.0, -0.1, (65535, 13114)),
    ] {
        assert_eq!(
            map_monitor_norm_to_absolute(&ms[i], &b, x, y).unwrap(),
            expected
        );
    }
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(map_monitor_norm_to_absolute(&ms[0], &b, bad, 0.0).is_err());
        assert!(map_monitor_norm_to_absolute(&ms[1], &b, 0.0, bad).is_err());
    }
}

#[test]
fn bounds_reject_empty_zero_overflow_and_mismatch() {
    assert!(VirtualDesktopBounds::from_monitors(&[]).is_err());
    let mut ms = monitors();
    let small = VirtualDesktopBounds::from_monitors(&ms[1..]).unwrap();
    assert!(map_monitor_norm_to_absolute(&ms[0], &small, 0.0, 0.0).is_err());
    ms[0].width = 0;
    assert!(VirtualDesktopBounds::from_monitors(&ms).is_err());
    ms[0].width = 1;
    ms[0].height = 1;
    let pixel = VirtualDesktopBounds::from_monitors(&ms[..1]).unwrap();
    assert_eq!(
        map_monitor_norm_to_absolute(&ms[0], &pixel, 1.0, 1.0).unwrap(),
        (0, 0)
    );
    ms[0].origin_x = i32::MIN;
    ms[1].origin_x = i32::MAX;
    assert!(VirtualDesktopBounds::from_monitors(&ms).is_err());
}

const MODIFIERS: [(u16, bool); 4] = [(0x1d, false), (0x38, false), (0x2a, false), (0x5b, true)];
fn key((scancode, extended): (u16, bool), pressed: bool) -> InputEvent {
    InputEvent::Key {
        scancode,
        extended,
        pressed,
        virtual_key: None,
    }
}

#[test]
fn tracker_handles_repeat_extended_and_buttons() {
    let mut tracker = ModifierTracker::new();
    for (scan, ext) in MODIFIERS {
        tracker.record_key(scan, ext, true);
        tracker.record_key(scan, ext, true);
    }
    tracker.record_key(0x2a, true, true);
    tracker.record_key(0x36, true, true);
    assert_eq!(tracker.pressed_key_count(), 5);
    tracker.record_key(0x36, false, false);
    tracker.record_key(0x1d, true, true);
    assert_eq!(tracker.pressed_key_count(), 5);
    tracker.record_key(0x1d, true, false);
    tracker.record_mouse_button(MouseButtonKind::X1, true);
    tracker.record_mouse_button(MouseButtonKind::X2, true);
    tracker.record_mouse_button(MouseButtonKind::X2, false);
    let released = tracker.drain_release_events();
    assert_eq!(released.len(), 5);
    for k in MODIFIERS {
        assert!(released.contains(&key(k, false)));
    }
    assert!(released.contains(&InputEvent::MouseButton {
        button: MouseButtonKind::X1,
        pressed: false,
        suppress_edge_snap: false,
    }));
    assert!(!tracker.has_pressed_inputs());
    assert!(tracker.drain_release_events().is_empty());
}

#[test]
fn disconnect_and_explicit_release_emit_every_up_once() {
    let b = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
    for explicit in [true, false] {
        let mut mock = MockInputInjector::new();
        for k in MODIFIERS {
            mock.inject(&key(k, true), &[], &b).unwrap();
        }
        let button = MouseButtonKind::Left;
        mock.inject(
            &InputEvent::MouseButton {
                button,
                pressed: true,
                suppress_edge_snap: false,
            },
            &[],
            &b,
        )
        .unwrap();
        mock.inject(
            &InputEvent::UnicodeChar {
                ch: '한',
                pressed: true,
            },
            &[],
            &b,
        )
        .unwrap();
        if explicit {
            mock.inject(&InputEvent::ReleaseAllKeys, &[], &b).unwrap();
        } else {
            assert_eq!(mock.release_all_stuck_keys().unwrap(), 6);
        }
        assert_eq!(mock.release_all_stuck_keys().unwrap(), 0);
        let ups = &mock.events[6..];
        assert_eq!(ups.len(), 6);
        for k in MODIFIERS {
            assert!(ups.contains(&key(k, false)));
        }
        assert!(ups.contains(&InputEvent::MouseButton {
            button,
            pressed: false,
            suppress_edge_snap: false,
        }));
        assert!(ups.contains(&InputEvent::UnicodeChar {
            ch: '한',
            pressed: false
        }));
    }
}

#[test]
fn mock_validates_movement_before_recording() {
    let ms = monitors();
    let b = VirtualDesktopBounds::from_monitors(&ms).unwrap();
    let mut mock = MockInputInjector::new();
    let movement = |monitor_id, norm_x| InputEvent::MouseMove {
        monitor_id,
        norm_x,
        norm_y: 0.5,
    };
    mock.inject(&movement(3, 0.5), &ms, &b).unwrap();
    assert_eq!(mock.last_absolute_position, Some((14046, 19671)));
    assert!(matches!(
        mock.inject(&movement(0, 0.0), &ms, &b),
        Err(InputError::MonitorNotFound(0))
    ));
    assert!(mock.inject(&movement(3, f32::NAN), &ms, &b).is_err());
    assert_eq!(mock.events.len(), 1);
}

#[test]
fn embedded_nul_rejected_before_opening_clipboard() {
    assert!(Win32ClipboardBridge::new().write_text("a\0b").is_err());
}

#[test]
fn rejects_stale_bounds_and_ambiguous_ids() {
    let mut ms = monitors();
    let b = VirtualDesktopBounds::from_monitors(&ms).unwrap();
    let event = InputEvent::MouseMove {
        monitor_id: 7,
        norm_x: 0.5,
        norm_y: 0.5,
    };
    let mut mock = MockInputInjector::new();
    assert!(matches!(
        mock.inject(&event, &ms[1..], &b),
        Err(InputError::InvalidBounds)
    ));
    ms[0].id = 7;
    assert!(matches!(
        mock.inject(&event, &ms, &b),
        Err(InputError::InvalidBounds)
    ));
    assert!(mock.events.is_empty());
}

#[test]
fn ordinary_buttons_shift_ctrl_alt_win_in_order() {
    let mut t = ModifierTracker::new();
    for (k, ext) in [
        (0x5b, true),
        (0x38, true),
        (0x1d, true),
        (0x36, false),
        (0x1e, false),
    ] {
        t.record_key(k, ext, true);
    }
    t.record_mouse_button(MouseButtonKind::Right, true);
    t.record_mouse_button(MouseButtonKind::Left, true);
    assert_eq!(
        t.drain_release_events(),
        [
            key((0x1e, false), false),
            InputEvent::MouseButton {
                button: MouseButtonKind::Left,
                pressed: false,
                suppress_edge_snap: false,
            },
            InputEvent::MouseButton {
                button: MouseButtonKind::Right,
                pressed: false,
                suppress_edge_snap: false,
            },
            key((0x36, false), false),
            key((0x1d, true), false),
            key((0x38, true), false),
            key((0x5b, true), false)
        ]
    );
}

#[test]
fn drop_retains_failed_ups_and_retries_only_rejected_inputs() {
    use std::cell::RefCell;
    use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT, INPUT_KEYBOARD, KEYEVENTF_KEYUP};
    thread_local! {
        static ATTEMPTS: RefCell<Vec<u16>> = const { RefCell::new(Vec::new()) };
    }
    fn mock_send(batch: &[INPUT], _: bool) -> Result<(), (usize, InputError)> {
        assert_eq!(batch.len(), 1);
        let k = if batch[0].r#type == INPUT_KEYBOARD {
            // SAFETY: Checked the keyboard tag above.
            let data = unsafe { batch[0].Anonymous.ki };
            assert!(data.dwFlags.contains(KEYEVENTF_KEYUP));
            data.wScan
        } else {
            0
        };
        ATTEMPTS.with_borrow_mut(|attempts| {
            attempts.push(k);
            if k == 0x1d && attempts.len() <= 3 {
                Err((0, InputError::Win32("desktop switch".into())))
            } else {
                Ok(())
            }
        })
    }
    let queue = PendingReleaseQueue::new();
    {
        let mut injector = Win32InputInjector::with_release_queue(queue.clone());
        injector.send = mock_send;
        injector.tracker.record_key(0x1d, false, true);
        injector
            .tracker
            .record_mouse_button(MouseButtonKind::Left, true);
        assert!(injector.release_all_stuck_keys().is_err());
        assert_eq!(queue.len(), 1);
    }
    assert_eq!(queue.len(), 1);
    assert_eq!(queue.retry_with(mock_send).unwrap(), 1);
    assert!(queue.is_empty());
    assert_eq!(queue.retry_with(mock_send).unwrap(), 0);
    ATTEMPTS.with_borrow(|attempts| assert_eq!(attempts, &[0, 0x1d, 0x1d, 0x1d]));
}

#[test]
fn shared_queue_merges_repeated_key_and_button_releases() {
    let mut t = ModifierTracker::new();
    let queue = PendingReleaseQueue::new();
    for expected in [2, 0] {
        t.record_key(0x2a, false, true);
        t.record_mouse_button(MouseButtonKind::X2, true);
        assert_eq!(t.drain_into_queue(&queue), expected);
        assert!(!t.has_pressed_inputs());
    }
    assert_eq!(queue.retry_with(|_, _| Ok(())).unwrap(), 2);
    assert!(queue.is_empty());
}

#[test]
fn partial_input_moves_only_unreleased_units_to_the_owners_queue() {
    let bounds = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
    for down in [true, false] {
        let queue = PendingReleaseQueue::new();
        let mut injector = Win32InputInjector::with_release_queue(queue.clone());
        injector.send = |_, _| Ok(());
        injector
            .inject(&key((0x1d, false), true), &[], &bounds)
            .unwrap();
        let unicode = |pressed| InputEvent::UnicodeChar {
            ch: '🦀', pressed
        };
        if !down {
            injector.inject(&unicode(true), &[], &bounds).unwrap();
        }
        injector.send = |items, _| {
            assert_eq!(items.len(), 2);
            Err((1, InputError::Win32("partial".into())))
        };
        assert!(injector.inject(&unicode(down), &[], &bounds).is_err());
        injector.send = |_, _| Ok(());
        assert_eq!(queue.len(), 1);
        assert_eq!(injector.retry_pending().unwrap(), 1);
        assert!(queue.is_empty());
        assert_eq!(injector.release_all_stuck_keys().unwrap(), 1);
    }
}

#[test]
fn resending_a_failed_up_does_not_duplicate_the_pending_release() {
    use std::cell::Cell;
    thread_local! { static SENT: Cell<usize> = const { Cell::new(0) }; }
    let b = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
    let mut injector = Win32InputInjector::with_release_queue(PendingReleaseQueue::new());
    injector.send = |_, _| Ok(());
    injector.inject(&key((0x1d, false), true), &[], &b).unwrap();
    injector.send = |_, _| Err((0, InputError::Win32("desktop switch".into())));
    let up = key((0x1d, false), false);
    assert!(injector.inject(&up, &[], &b).is_err());
    assert_eq!(injector.pending_release_queue().len(), 1);
    injector.send = |items, _| {
        SENT.with(|count| count.set(count.get() + items.len()));
        Ok(())
    };
    injector.inject(&up, &[], &b).unwrap();
    drop(injector);
    assert_eq!(SENT.get(), 1);
}

#[test]
fn letting_go_of_one_key_keeps_the_others_down() {
    use std::cell::Cell;
    thread_local! { static SENT: Cell<usize> = const { Cell::new(0) }; }
    let count: win32::Sender = |items, _| {
        SENT.set(SENT.get() + items.len());
        Ok(())
    };
    let b = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
    let left = |pressed| InputEvent::MouseButton {
        button: MouseButtonKind::Left,
        pressed,
        suppress_edge_snap: false,
    };
    for refused in [false, true] {
        let mut injector = Win32InputInjector::with_release_queue(PendingReleaseQueue::new());
        injector.send = |_, _| Ok(());
        injector.inject(&key((0x1d, false), true), &[], &b).unwrap();
        injector.inject(&key((0x1e, false), true), &[], &b).unwrap();
        injector
            .tracker
            .record_mouse_button(MouseButtonKind::Left, true);
        for up in [key((0x1e, false), false), left(false)] {
            if refused {
                injector.send = |_, _| Err((0, InputError::Win32("desktop switch".into())));
                assert!(injector.let_go(&up).is_err());
                assert_eq!(injector.pending_release_queue().len(), 1);
            }
            injector.send = count;
            SENT.set(0);
            // Ctrl stays down in any case. The second time the other one is not down any more. Somebody at this PC may hold it.
            let _ = injector.let_go(&up).unwrap();
            let _ = injector.let_go(&up).unwrap();
            assert_eq!(SENT.get(), 1);
            assert_eq!(injector.tracker.pressed_key_count(), 1);
        }
        injector.send = |_, _| Ok(());
    }
}

/// The person at the PC may hold the same key.
#[test]
fn a_release_sends_nothing_unless_the_press_was_ours() {
    use std::cell::{Cell, RefCell};
    use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT, INPUT_KEYBOARD, KEYEVENTF_KEYUP};
    thread_local! {
        static REFUSES: Cell<bool> = const { Cell::new(false) };
        static UPS: RefCell<Vec<u16>> = const { RefCell::new(Vec::new()) };
    }
    fn windows(batch: &[INPUT], _: bool) -> Result<(), (usize, InputError)> {
        if REFUSES.get() {
            return Err((0, InputError::Win32("desktop switch".into())));
        }
        for input in batch {
            if input.r#type != INPUT_KEYBOARD {
                UPS.with_borrow_mut(|ups| ups.push(0));
                continue;
            }
            // SAFETY: The tag above identifies a keyboard record.
            let data = unsafe { input.Anonymous.ki };
            if data.dwFlags.contains(KEYEVENTF_KEYUP) {
                UPS.with_borrow_mut(|ups| ups.push(data.wScan));
            }
        }
        Ok(())
    }
    const CTRL: (u16, bool) = (0x1d, false);
    const A: (u16, bool) = (0x1e, false);
    const SHIFTS: [(u16, bool); 2] = [(0x2a, false), (0x36, false)];
    let b = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
    let ups = || UPS.take();
    let queue = PendingReleaseQueue::new();
    let mut injector = Win32InputInjector::with_release_queue(queue.clone());
    injector.send = windows;
    let send = |injector: &mut Win32InputInjector, which, pressed| {
        injector.inject(&key(which, pressed), &[], &b)
    };

    // Never pressed, and pressed but refused.
    let left = InputEvent::MouseButton {
        button: MouseButtonKind::Left,
        pressed: false,
        suppress_edge_snap: false,
    };
    send(&mut injector, CTRL, false).unwrap();
    injector.inject(&left, &[], &b).unwrap();
    REFUSES.set(true);
    assert!(send(&mut injector, CTRL, true).is_err());
    REFUSES.set(false);
    send(&mut injector, CTRL, false).unwrap();
    assert!(ups().is_empty());

    // Ours, and only once.
    send(&mut injector, CTRL, true).unwrap();
    injector
        .tracker
        .record_mouse_button(MouseButtonKind::Left, true);
    for _ in 0..2 {
        send(&mut injector, CTRL, false).unwrap();
        injector.inject(&left, &[], &b).unwrap();
    }
    assert_eq!(ups(), [CTRL.0, 0]);

    // Let go by somebody else, or forgotten with its desktop.
    send(&mut injector, CTRL, true).unwrap();
    injector.release_all_stuck_keys().unwrap();
    assert_eq!(ups(), [CTRL.0]);
    send(&mut injector, CTRL, false).unwrap();
    send(&mut injector, CTRL, true).unwrap();
    queue.set_desktop_epoch(1);
    send(&mut injector, CTRL, false).unwrap();
    assert!(ups().is_empty());

    // Both Shift keys are one key here, so only the last release counts.
    for shift in SHIFTS {
        send(&mut injector, shift, true).unwrap();
    }
    send(&mut injector, SHIFTS[1], false).unwrap();
    assert!(ups().is_empty());
    send(&mut injector, SHIFTS[0], false).unwrap();
    assert_eq!(ups(), [SHIFTS[0].0]);
    for shift in SHIFTS {
        send(&mut injector, shift, false).unwrap();
    }
    assert!(ups().is_empty());

    // A refused release is an error until it is sent, and nothing else goes with it.
    for (held, sent) in [(A, A), (SHIFTS[1], SHIFTS[0])] {
        send(&mut injector, CTRL, true).unwrap();
        send(&mut injector, held, true).unwrap();
        REFUSES.set(true);
        for _ in 0..2 {
            assert!(send(&mut injector, held, false).is_err());
        }
        REFUSES.set(false);
        assert_eq!(queue.retry_with(windows).unwrap(), 1);
        send(&mut injector, held, false).unwrap();
        assert_eq!(ups(), [sent.0]);
        assert_eq!(injector.tracker.pressed_key_count(), 1);
        send(&mut injector, CTRL, false).unwrap();
        assert_eq!(ups(), [CTRL.0]);
    }
}

#[test]
fn failed_retry_preserves_another_keys_incoming_up() {
    use std::cell::RefCell;
    use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT_KEYBOARD, KEYEVENTF_KEYUP};
    thread_local! {
        static RELEASED: RefCell<Vec<u16>> = const { RefCell::new(Vec::new()) };
    }
    let b = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
    let queue = PendingReleaseQueue::new();
    let mut injector = Win32InputInjector::with_release_queue(queue.clone());
    injector.send = |_, _| Ok(());
    for scan in [0x1e, 0x30] {
        injector.inject(&key((scan, false), true), &[], &b).unwrap();
    }
    injector.send = |_, _| Err((0, InputError::Win32("desktop switch".into())));
    for scan in [0x1e, 0x30] {
        assert!(injector
            .inject(&key((scan, false), false), &[], &b)
            .is_err());
    }
    assert_eq!(queue.len(), 2);
    assert!(!injector.tracker.has_pressed_inputs());
    injector.send = |inputs, _| {
        for input in inputs {
            assert_eq!(input.r#type, INPUT_KEYBOARD);
            // SAFETY: The tag above identifies a keyboard record.
            let data = unsafe { input.Anonymous.ki };
            assert!(data.dwFlags.contains(KEYEVENTF_KEYUP));
            RELEASED.with_borrow_mut(|released| released.push(data.wScan));
        }
        Ok(())
    };
    assert_eq!(injector.retry_pending().unwrap(), 2);
    assert_eq!(injector.retry_pending().unwrap(), 0);
    drop(injector);
    RELEASED.with_borrow(|released| assert_eq!(released, &[0x1e, 0x30]));
}

#[test]
fn a_key_that_is_only_a_virtual_key_never_sticks() {
    let b = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
    for vk in [0x13, 0x15, 0x19] {
        let mut mock = MockInputInjector::new();
        for pressed in [true, false] {
            mock.inject(
                &InputEvent::Key {
                    scancode: 0,
                    extended: false,
                    virtual_key: Some(vk),
                    pressed,
                },
                &[],
                &b,
            )
            .unwrap();
        }
        assert_eq!(mock.events.len(), 2);
        assert_eq!(mock.release_all_stuck_keys().unwrap(), 0);
    }
}

#[test]
fn pause_and_num_lock_stay_two_keys_although_they_share_a_scan_code() {
    let b = VirtualDesktopBounds::from_monitors(&monitors()).unwrap();
    let key = |scancode, virtual_key, pressed| InputEvent::Key {
        scancode,
        extended: false,
        virtual_key,
        pressed,
    };
    let mut mock = MockInputInjector::new();
    for event in [
        key(0x45, None, true),
        key(0x45, Some(0x13), true),
        key(0x45, Some(0x13), false),
    ] {
        mock.inject(&event, &[], &b).unwrap();
    }
    assert_eq!(
        mock.events,
        [
            key(0x45, None, true),
            key(0, Some(0x13), true),
            key(0, Some(0x13), false),
        ]
    );
    // Releasing Pause has left Num Lock down.
    assert_eq!(mock.release_all_stuck_keys().unwrap(), 1);
    assert_eq!(mock.events.last(), Some(&key(0x45, None, false)));
}
