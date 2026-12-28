use super::*;
use windows::Win32::{
    Devices::Display::*, Foundation::LUID, Graphics::Gdi::DISPLAYCONFIG_PATH_MODE_IDX_INVALID,
};

pub(super) fn path(adapter: u32, slot: u32) -> Path {
    let mut p = Path::default();
    let luid = LUID {
        HighPart: 0,
        LowPart: adapter,
    };
    p.sourceInfo.adapterId = luid;
    p.targetInfo.adapterId = luid;
    p.sourceInfo.id = slot;
    p.targetInfo.id = slot;
    p.targetInfo.targetAvailable = true.into();
    p.sourceInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
    p.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
    p
}

// Resolve the pending target as a driver would after a successful preview.
pub(super) fn resolved(mut config: Config) -> Config {
    let t = &mut config.paths.last_mut().unwrap().targetInfo;
    t.Anonymous.modeInfoIdx = config.modes.len() as u32;
    config.modes.push(DISPLAYCONFIG_MODE_INFO {
        infoType: DISPLAYCONFIG_MODE_INFO_TYPE_TARGET,
        id: t.id,
        adapterId: t.adapterId,
        Anonymous: DISPLAYCONFIG_MODE_INFO_0 {
            targetMode: DISPLAYCONFIG_TARGET_MODE {
                targetVideoSignalInfo: DISPLAYCONFIG_VIDEO_SIGNAL_INFO {
                    pixelRate: 148_500_000,
                    hSyncFreq: DISPLAYCONFIG_RATIONAL {
                        Numerator: 67500,
                        Denominator: 1,
                    },
                    vSyncFreq: t.refreshRate,
                    activeSize: DISPLAYCONFIG_2DREGION { cx: 1920, cy: 1080 },
                    totalSize: DISPLAYCONFIG_2DREGION { cx: 2200, cy: 1125 },
                    scanLineOrdering: t.scanLineOrdering,
                    ..Default::default()
                },
            },
        },
    });
    config
}

#[test]
fn a_session_resolution_on_another_screen_keeps_the_layout_unsaved() {
    let mut now = physical_pair();
    let endpoints: Vec<_> = now
        .config
        .active()
        .map(|p| (source(p), target(p)))
        .collect();
    for (i, (from, _)) in endpoints.iter().enumerate() {
        now.source_names.insert(*from, format!("DISPLAY{i}"));
    }
    let absent = (0, 77, 0);
    assert!(!now.has_temporary_mode(absent, |_| false));
    assert!(now.has_temporary_mode(absent, |name| name == "DISPLAY1"));
    // The screen that is being added or removed itself does not matter.
    assert!(!now.has_temporary_mode(endpoints[1].1, |name| name == "DISPLAY1"));
}

#[test]
fn leftovers_notice_late_mode_restoration_without_speeding_up_retries() {
    use std::cell::Cell;
    let elapsed = Cell::new(Duration::ZERO);
    let mut attempts = Vec::new();
    assert!(remove_leftovers(
        vec![1],
        || elapsed.get() >= Duration::from_millis(2450),
        |_| {
            attempts.push(elapsed.get().as_millis());
            attempts.len() == 2
        },
        |delay| elapsed.set(elapsed.get() + delay),
    ));
    assert_eq!(attempts, [2500, 3500]);
}

#[test]
fn leftovers_wait_for_the_desktop_and_get_limited_tries() {
    use std::cell::Cell;
    // An hour on the lock screen costs nothing.
    let (waits, mut tries) = (Cell::new(0), 0);
    let done = remove_leftovers(
        vec![1, 2],
        || waits.get() >= 3600,
        |_| {
            tries += 1;
            tries > 2
        },
        |delay| {
            if waits.get() >= 30 {
                assert_eq!(delay, Duration::from_secs(1));
            }
            waits.set(waits.get() + 1);
        },
    );
    assert!(done);
    assert_eq!((waits.get(), tries), (3601, 4));
    let mut order = vec![];
    let done = remove_leftovers(
        vec![1, 2],
        || true,
        |id| {
            order.push(*id);
            *id == 2
        },
        |_| (),
    );
    assert!(!done);
    assert_eq!(order[..3], [2, 1, 1]);
    assert_eq!(order.len(), 12);
    assert!(remove_leftovers(
        Vec::<u32>::new(),
        || false,
        |_| false,
        |_| panic!()
    ));
}

/// With a lock of its own, so that tests do not wait for each other.
fn own_leftovers<T>() -> Leftovers<T> {
    Leftovers::with_lock(Box::leak(Box::default()))
}

#[test]
fn a_cleanup_that_waits_for_another_change_can_still_be_taken_over() {
    let change: &'static Mutex<()> = Box::leak(Box::default());
    let leftovers = Leftovers::with_lock(change);
    let (removed, removals) = std::sync::mpsc::channel();
    let remove = |removed: &std::sync::mpsc::Sender<u32>| {
        let removed = removed.clone();
        move |id| removed.send(id).is_ok()
    };

    let adding = change.lock().unwrap();
    leftovers.remove_later(vec![(5, ())], || true, remove(&removed));
    thread::sleep(Duration::from_millis(300));
    let taken = leftovers.take_over();
    assert_eq!(taken, [(5, ())], "it is not being removed yet");
    drop(adding);
    let nothing = removals.recv_timeout(Duration::from_millis(1300));
    assert!(nothing.is_err(), "removed under the new session");

    // Without a new session the wait costs nothing but time.
    let adding = change.lock().unwrap();
    leftovers.remove_later(taken, || true, remove(&removed));
    let nothing = removals.recv_timeout(Duration::from_millis(300));
    assert!(nothing.is_err(), "removed during another change");
    drop(adding);
    assert_eq!(removals.recv_timeout(Duration::from_secs(20)), Ok(5));
}

#[test]
fn a_removal_that_failed_is_not_tried_again_under_a_new_session() {
    let leftovers = own_leftovers();
    let (begun, started) = std::sync::mpsc::channel();
    let (release, hang) = std::sync::mpsc::channel::<()>();
    leftovers.remove_later(
        vec![(5, ())],
        || true,
        move |id| {
            begun.send(id).unwrap();
            let _ = hang.recv();
            false
        },
    );
    assert_eq!(started.recv_timeout(Duration::from_secs(20)), Ok(5));
    assert!(leftovers.take_over().is_empty());
    drop(release);
    assert!(leftovers.wait(Duration::from_secs(20), || true));
    let again = started.recv_timeout(Duration::from_millis(1300));
    assert!(again.is_err(), "tried again under the new session");
}

#[test]
fn a_session_that_starts_meanwhile_takes_the_leftovers_over() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    };
    let within = Duration::from_secs(20);
    let leftovers = own_leftovers();
    let owed = Arc::new(());
    let settled = |count| {
        let end = Instant::now() + within;
        while Arc::strong_count(&owed) != count {
            assert!(Instant::now() < end, "still owed");
            thread::sleep(Duration::from_millis(5));
        }
    };
    let (removed, removals) = mpsc::channel();
    let unlocked = Arc::new(AtomicBool::new(false));
    let ready = || {
        let unlocked = Arc::clone(&unlocked);
        move || unlocked.load(Ordering::SeqCst)
    };

    // The PC is locked, so the output waits and the next session gets it.
    let tx = removed.clone();
    leftovers.remove_later(vec![(5, owed.clone())], ready(), move |id| {
        tx.send(id).is_ok()
    });
    let taken = leftovers.take_over();
    assert_eq!(taken.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [5]);
    assert!(leftovers.take_over().is_empty());
    unlocked.store(true, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(1300));
    assert!(
        removals.try_recv().is_err(),
        "removed under the new session"
    );

    // That session ends, and now it goes.
    let tx = removed.clone();
    leftovers.remove_later(taken, ready(), move |id| tx.send(id).is_ok());
    assert_eq!(removals.recv_timeout(within), Ok(5));
    settled(1);
    assert!(removals.try_recv().is_err(), "removed twice");

    // A removal that has begun is not handed over any more.
    let (begun, started) = mpsc::channel();
    let (release, hang) = mpsc::channel::<()>();
    leftovers.remove_later(
        vec![(6, owed.clone()), (7, owed.clone())],
        ready(),
        move |id| {
            begun.send(id).unwrap();
            let _ = hang.recv();
            true
        },
    );
    assert_eq!(started.recv_timeout(within), Ok(7));
    let taken = leftovers.take_over();
    assert_eq!(taken.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [6]);
    drop(release);
    settled(2);
    drop(taken);
    settled(1);
    assert!(started.recv_timeout(within).is_err());
}

#[test]
fn a_process_that_ends_waits_for_the_removal_but_not_without_end() {
    let long = Duration::from_secs(20);
    let leftovers = own_leftovers();
    assert!(leftovers.wait(long, || panic!("nothing to wait for")));

    let (release, hang) = std::sync::mpsc::channel::<()>();
    leftovers.remove_later(
        vec![(5, ())],
        || true,
        move |_| {
            let _ = hang.recv();
            true
        },
    );
    assert!(!leftovers.wait(Duration::from_millis(50), || true));
    // Once it has begun it is waited for, even if the PC is locked in the meantime.
    let start = Instant::now();
    assert!(!leftovers.wait(Duration::from_millis(50), || false));
    assert!(start.elapsed() >= Duration::from_millis(50));
    drop(release);
    assert!(leftovers.wait(long, || false));

    // On the lock screen it could take hours.
    let start = Instant::now();
    leftovers.remove_later(vec![(6, ())], || false, |_| true);
    assert!(!leftovers.wait(long, || false));
    assert!(start.elapsed() < long);
}

#[test]
fn ranges_reject_invalid_modes_before_win32() {
    assert!(check_preset(640, 480, 24).is_ok());
    assert!(check_preset(7680, 4320, 240).is_ok());
    for (w, h, f) in [
        (639, 480, 24),
        (640, 479, 24),
        (640, 480, 23),
        (7681, 4320, 240),
        (7680, 4321, 240),
        (7680, 4320, 241),
    ] {
        assert!(add_virtual_monitor(w, h, f).is_err());
    }
}

#[test]
fn empty_inventory_and_first_virtual_screen_have_distinct_states() {
    let empty = Config::default();
    assert!(empty.placements().unwrap().is_empty());
    let first = empty.extend(path(2, 1), 1920, 1080, 60).unwrap();
    assert!(first.placements().is_err());
    let layout = first.planned_placements(Some((0, 2, 1))).unwrap();
    assert_eq!(layout[0].mode.position.x, 0);
    assert_eq!(layout[0].mode.position.y, 0);
    assert_eq!(layout[0].refresh, (60, 1));
    assert!(matches!(
        first.without((0, 2, 1)),
        Err(CaptureError::NoActiveOutputs)
    ));
    assert!(matches!(
        first.without((0, 2, 42)),
        Err(CaptureError::DisplayModeChanged)
    ));
}

#[test]
fn ownership_requires_ready_adapter_and_both_endpoints_free() {
    let mut config = Config::default()
        .extend(path(2, 0), 1920, 1080, 60)
        .unwrap();
    let mut unavailable = path(2, 1);
    unavailable.targetInfo.targetAvailable = false.into();
    let mut clone = path(2, 2);
    clone.sourceInfo.id = 0;
    let mut occupied = path(2, 3);
    occupied.targetInfo.id = 0;
    config
        .paths
        .extend([path(1, 0), unavailable, clone, occupied]);
    let mut i = Inventory {
        config,
        nodes: HashMap::from([((0, 2), 501)]),
        source_names: HashMap::new(),
        unresolved_adapters: false,
    };
    assert!(!i.managed(&path(1, 0)));
    assert_eq!(i.count(), 1);
    assert!(i.unused().is_none());
    i.config.paths.push(path(2, 4));
    assert_eq!(target(&i.unused().unwrap()), (0, 2, 4));
}

#[test]
fn duplicate_inactive_paths_cannot_enable_the_same_slot_twice() {
    let mut i = Inventory {
        config: Config::default(),
        nodes: HashMap::from([((0, 2), 501)]),
        source_names: HashMap::new(),
        unresolved_adapters: false,
    };
    let slot = path(2, 1);
    i.config.paths.extend([slot, slot]);
    let selected = i.unused().unwrap();
    i.config = resolved(i.config.extend(selected, 1920, 1080, 60).unwrap());
    assert_eq!(i.count(), 1);
    i.config.paths.push(slot);
    assert!(i.unused().is_none());
    assert!(i.config.extend(slot, 1920, 1080, 60).is_err());
}

fn monitor(id: u32, is_virtual: bool) -> MonitorInfo {
    MonitorInfo {
        id,
        name: format!(r"\\.\DISPLAY{id}"),
        origin_x: (id as i32 - 1) * 1920,
        origin_y: 0,
        width: 1920,
        height: 1080,
        is_primary: id == 1,
        is_virtual,
        dpi_scale_percent: 100,
    }
}

#[test]
fn sole_managed_primary_requires_a_pipe_or_vacant_connector() {
    for (available, vacant) in [(false, false), (true, false), (false, true)] {
        let ready = Driver {
            ready_nodes: [501].into(),
            restart: false,
        };
        let primary = monitor(1, true);
        let mut i = Inventory {
            config: resolved(
                Config::default()
                    .extend(path(2, 1), 1920, 1080, 60)
                    .unwrap(),
            ),
            nodes: HashMap::from([((0, 2), 501)]),
            source_names: HashMap::from([((0, 2, 1), primary.name.clone())]),
            unresolved_adapters: false,
        };
        if vacant {
            i.config.paths.push(path(2, 2));
        }
        let status = inventory_status(
            Ok(ready),
            Ok(vec![primary]),
            |_| Ok(i),
            || available,
            &AtomicU32::new(0),
        );
        assert_eq!(status.managed_monitor_ids, [1]);
        assert_eq!(status.can_add, available || vacant);
        assert!(!status.can_remove, "the only screen stays");
    }
}

#[test]
fn cloned_physical_screens_block_growth_but_allow_a_spare_slot() {
    let mut i = physical_pair();
    assert_eq!(i.add_blocked(0, Pipe::Answers, || false), None);
    i.config.paths[1].sourceInfo = i.config.paths[0].sourceInfo;
    assert!(!i.duplicated());
    for pipe in [Pipe::Answers, Pipe::Busy] {
        assert_eq!(i.add_blocked(0, pipe, || false), Some("noFreeSlot"));
    }
    i.config.paths.push(path(2, 1));
    assert_eq!(i.add_blocked(0, Pipe::Answers, || false), None);
}

#[test]
fn a_preview_allows_a_spare_slot_but_not_a_driver_restart() {
    let mut i = Inventory {
        config: resolved(
            Config::default()
                .extend(path(2, 1), 1920, 1080, 60)
                .unwrap(),
        ),
        nodes: HashMap::from([((0, 2), 501)]),
        source_names: HashMap::new(),
        unresolved_adapters: false,
    };
    assert_eq!(i.add_blocked(1, Pipe::Answers, || false), None);
    for pipe in [Pipe::Answers, Pipe::Busy] {
        assert_eq!(i.add_blocked(1, pipe, || true), Some("noFreeSlot"));
    }
    i.config.paths.push(path(2, 2));
    assert_eq!(i.add_blocked(1, Pipe::Busy, || true), None);
}

/// One look at a driver that has `active` of its screens in use and no other slot.
fn look(node: Option<u32>, active: u32, pipe: bool, answered: &AtomicU32) -> VirtualDisplayStatus {
    look_at(node.as_slice(), active, false, || pipe, answered)
}

/// The first of `nodes` has the screens, and one more slot if it is `vacant`.
fn look_at(
    nodes: &[u32],
    active: u32,
    vacant: bool,
    pipe: impl FnOnce() -> bool,
    answered: &AtomicU32,
) -> VirtualDisplayStatus {
    let mut config = Config::default();
    let mut outputs = Vec::new();
    let mut source_names = HashMap::new();
    for id in 1..=active {
        config = resolved(config.extend(path(2, id), 1920, 1080, 60).unwrap());
        outputs.push(monitor(id, true));
        source_names.insert((0, 2, id), monitor(id, true).name);
    }
    if vacant {
        config.paths.push(path(2, active + 1));
    }
    let i = Inventory {
        config,
        nodes: (2..)
            .map(|low| (0, low))
            .zip(nodes.iter().copied())
            .collect(),
        source_names,
        unresolved_adapters: false,
    };
    let driver = Driver {
        ready_nodes: nodes.iter().copied().collect(),
        restart: false,
    };
    inventory_status(Ok(driver), Ok(outputs), |_| Ok(i), pipe, answered)
}

#[test]
fn a_driver_that_answered_before_is_busy_and_not_full() {
    let answered = AtomicU32::new(0);
    let first = look(Some(501), 1, true, &answered);
    assert_eq!((first.can_add, first.add_unavailable_reason), (true, None));
    for _ in 0..2 {
        let restarting = look(Some(501), 1, false, &answered);
        assert!(!restarting.can_add);
        assert_eq!(restarting.add_unavailable_reason.as_deref(), Some("busy"));
    }
    let back = look(Some(501), 1, true, &answered);
    assert_eq!((back.can_add, back.add_unavailable_reason), (true, None));
}

/// The driver answers while it has a free slot. Then the slot is used and it restarts.
#[test]
fn an_answer_counts_also_while_a_slot_is_free() {
    let answered = AtomicU32::new(0);
    let free = look_at(&[501], 1, true, || true, &answered);
    assert_eq!((free.can_add, free.add_unavailable_reason), (true, None));
    let restarting = look_at(&[501], 2, false, || false, &answered);
    assert_eq!(restarting.add_unavailable_reason.as_deref(), Some("busy"));
}

/// Waiting does not help then: which of them the pipe belongs to stays unknown.
#[test]
fn several_drivers_are_never_busy() {
    let answered = AtomicU32::new(0);
    assert!(look(Some(501), 1, true, &answered).can_add);
    let both = look_at(&[501, 502], 1, false, || unreachable!(), &answered);
    assert_eq!(both.managed_monitor_ids, [1]);
    assert!(!both.can_add);
    assert_eq!(both.add_unavailable_reason.as_deref(), Some("noFreeSlot"));
    let alone = look(Some(501), 1, false, &answered);
    assert_eq!(alone.add_unavailable_reason.as_deref(), Some("busy"));
}

/// Two windows ask at the same time, and another driver answers the other one.
#[test]
fn the_answer_to_another_look_does_not_count() {
    let answered = AtomicU32::new(0);
    let other_look = || {
        answered.store(502, Ordering::Relaxed);
        false
    };
    let first = look_at(&[501], 1, false, other_look, &answered);
    assert_eq!(first.add_unavailable_reason.as_deref(), Some("noFreeSlot"));
    // And the answer that it got itself is not taken away from the other one.
    let second = look(Some(502), 1, false, &answered);
    assert_eq!(second.add_unavailable_reason.as_deref(), Some("busy"));
}

/// The older look gets its answer late, when a newer one has found the driver of now.
#[test]
fn a_late_answer_does_not_replace_a_newer_one() {
    for before in [0, 501, 500] {
        let answered = AtomicU32::new(before);
        let newer_look = || look(Some(502), 1, true, &answered).can_add;
        assert!(look_at(&[501], 1, false, newer_look, &answered).can_add);
        let restarting = look(Some(502), 1, false, &answered);
        assert_eq!(restarting.add_unavailable_reason.as_deref(), Some("busy"));
    }
}

#[test]
fn a_driver_that_never_answered_has_no_free_slot() {
    let answered = AtomicU32::new(0);
    let reason = |node, pipe| look(node, 1, pipe, &answered).add_unavailable_reason;
    for _ in 0..2 {
        assert_eq!(reason(Some(501), false).as_deref(), Some("noFreeSlot"));
    }
    // What another driver could do says nothing about this one, also under the same number.
    assert_eq!(reason(Some(501), true), None);
    assert_eq!(reason(Some(502), false).as_deref(), Some("noFreeSlot"));
    assert_eq!(reason(Some(501), true), None);
    assert_eq!(look(None, 0, false, &answered).driver_state, "notInstalled");
    assert_eq!(reason(Some(501), false).as_deref(), Some("noFreeSlot"));
}

#[test]
fn four_screens_are_the_limit_whatever_the_pipe_says() {
    for pipe in [true, false] {
        let full = look(Some(501), 4, pipe, &AtomicU32::new(501));
        assert_eq!(full.managed_monitor_ids.len(), 4);
        assert!(!full.can_add);
        assert_eq!(full.add_unavailable_reason.as_deref(), Some("noFreeSlot"));
    }
}

/// The owner shows the same picture on the real and the virtual monitor.
#[test]
fn a_duplicated_virtual_monitor_is_told_apart_from_a_full_driver() {
    let alone = look(Some(501), 1, true, &AtomicU32::new(0));
    assert!(alone.can_add && !alone.virtual_duplicated);
    let status = |pipe| {
        let mut i = physical_pair();
        let mut shared = i.config.paths[0];
        shared.targetInfo.adapterId = path(2, 1).targetInfo.adapterId;
        shared.targetInfo.id = 1;
        i.config.paths.push(shared);
        i.source_names = HashMap::from([
            ((0, 1, 9), monitor(1, false).name),
            ((0, 1, 3), monitor(2, false).name),
        ]);
        assert_eq!(i.count(), 1);
        let ready = Driver {
            ready_nodes: [501].into(),
            restart: false,
        };
        let outputs = vec![monitor(1, false), monitor(2, false)];
        let answered = AtomicU32::new(501);
        inventory_status(Ok(ready), Ok(outputs), |_| Ok(i), || pipe, &answered)
    };
    // Also while the pipe is away: waiting would not help.
    for pipe in [true, false] {
        let status = status(pipe);
        assert!(status.virtual_duplicated);
        assert!(status.managed_monitor_ids.is_empty() && !status.can_add);
        assert_eq!(status.add_unavailable_reason.as_deref(), Some("noFreeSlot"));
    }
    // The app and the service can be of different versions.
    let mut json = serde_json::to_value(&alone).unwrap();
    assert_eq!(json["virtualDuplicated"], false);
    json.as_object_mut().unwrap().remove("virtualDuplicated");
    let read: VirtualDisplayStatus = serde_json::from_value(json).unwrap();
    assert_eq!(read, alone);
}

fn mixed_inventory() -> Inventory {
    let mut i = physical_pair();
    i.config = resolved(i.config.extend(path(2, 1), 1920, 1080, 60).unwrap());
    i.source_names = HashMap::from([
        ((0, 1, 9), monitor(1, false).name),
        ((0, 1, 3), monitor(2, true).name),
        ((0, 2, 1), monitor(3, true).name),
    ]);
    i
}

#[test]
fn cleanup_waits_for_the_driver_and_rechecks_the_exact_output() {
    let mut attempt = 0;
    let mut removals = Vec::new();
    assert!(remove_leftovers(
        vec![3],
        || true,
        |&id| {
            attempt += 1;
            let mut inv = mixed_inventory();
            match attempt {
                2 => inv.nodes.clear(),
                3 => inv.unresolved_adapters = true,
                4 => {
                    let mut clone = inv.config.paths[2];
                    clone.targetInfo.id = 2;
                    inv.config.paths.push(clone);
                }
                _ => {}
            }
            settle_added_monitor(
                id,
                if attempt == 1 { Err(busy()) } else { Ok(inv) },
                || {
                    assert!(attempt > 2, "premature DXGI read can retire the old ID");
                    let mut list = vec![monitor(1, false), monitor(2, true)];
                    if attempt > 5 {
                        list.push(monitor(3, true));
                    }
                    Ok(list)
                },
                |_, output, path| {
                    assert_eq!(target(path), (0, 2, 1));
                    removals.push((attempt, output.id));
                    if attempt == 6 {
                        Err(CaptureError::DisplayModeChanged)
                    } else {
                        Ok(())
                    }
                },
            )
        },
        |_| (),
    ));
    assert_eq!(removals, [(6, 3), (7, 3)]);
}

fn with_another_managed_output(clone_of: Option<usize>) -> Inventory {
    let mut inv = mixed_inventory();
    inv.config = resolved(inv.config.extend(path(2, 2), 1920, 1080, 60).unwrap());
    if let Some(index) = clone_of {
        inv.config.paths[3].sourceInfo = inv.config.paths[index].sourceInfo;
    } else {
        inv.source_names.insert((0, 2, 2), monitor(4, true).name);
    }
    inv
}

#[test]
fn cleanup_can_remove_an_exact_id_beside_a_clone_or_an_unpublished_output() {
    for id in [3, 4] {
        let mut unresolved = mixed_inventory();
        unresolved.unresolved_adapters = true;
        for inv in [
            with_another_managed_output(Some(0)),
            with_another_managed_output(None),
            unresolved,
        ] {
            let mut removed = None;
            let settled = settle_added_monitor(
                id,
                Ok(inv),
                || Ok(vec![monitor(1, false), monitor(2, true), monitor(3, true)]),
                |before, output, path| {
                    let changed = target(path);
                    let next = before.config.without(changed)?;
                    check_others(before, &next.placements()?, changed)?;
                    removed = Some((output.id, changed));
                    Ok(())
                },
            );
            assert_eq!(settled, id == 3);
            assert_eq!(removed, (id == 3).then_some((3, (0, 2, 1))));
        }
    }
}

#[test]
fn cleanup_rejects_a_clone_an_unavailable_target_or_a_second_claim_to_its_name() {
    let mut unavailable = mixed_inventory();
    unavailable.config.paths[2].targetInfo.targetAvailable = false.into();
    for inv in [with_another_managed_output(Some(2)), unavailable] {
        assert!(!settle_added_monitor(
            3,
            Ok(inv),
            || Ok(vec![monitor(1, false), monitor(2, true), monitor(3, true)]),
            |_, _, _| panic!("ambiguous or unavailable target"),
        ));
    }
    let mut duplicate = monitor(3, true);
    duplicate.id = 5;
    assert!(!settle_added_monitor(
        3,
        Ok(mixed_inventory()),
        || Ok(vec![monitor(3, true), duplicate]),
        |_, _, _| panic!("duplicate DXGI name"),
    ));
}

#[test]
fn cleanup_rollback_does_not_require_the_removed_id_to_still_be_active() {
    let inv = mixed_inventory();
    let changed = target(&inv.config.paths[2]);
    let next = inv.config.without(changed).unwrap();
    let observed = next.placements().unwrap();
    let connector = topology::Connector {
        device: "session".into(),
        instance: 1,
        technology: 0,
        edid: (0, 0),
    };
    let selected = Some(Selection {
        connector: &connector,
        active_id: Some(3),
    });
    let proof = unsaved::Seen::new(HashMap::new(), &next, inv.config).unwrap();
    assert_eq!(Save::Normal.expected_live_id(None, selected), None);
    assert_eq!(
        rollback_mode(&next, &observed, None),
        Some(Rollback::Preview)
    );
    assert_eq!(Save::Normal.expected_live_id(Some(60), selected), Some(3));
    for save in [Save::Preview, Save::Detach(&proof)] {
        assert_eq!(save.expected_live_id(None, selected), Some(3));
    }
}

#[test]
fn cleanup_cannot_infer_absence_from_matching_counts_or_an_unmanaged_id() {
    let inv = with_another_managed_output(None);
    let mut duplicate = monitor(3, true);
    duplicate.id = 5;
    assert!(!settle_added_monitor(
        4,
        Ok(inv),
        || Ok(vec![
            monitor(1, false),
            monitor(2, true),
            monitor(3, true),
            duplicate
        ]),
        |_, _, _| panic!("must not remove a different output"),
    ));

    let mut stale = monitor(3, true);
    stale.origin_x += 1;
    assert!(!settle_added_monitor(
        3,
        Ok(mixed_inventory()),
        || Ok(vec![monitor(1, false), monitor(2, true), stale]),
        |_, _, _| panic!("stale geometry"),
    ));
    let settled = |id| {
        let mut inv = physical_pair();
        inv.config.paths.push(path(2, 1));
        settle_added_monitor(
            id,
            Ok(inv),
            || Ok(vec![monitor(1, false), monitor(2, true)]),
            |_, _, _| panic!("no active managed path"),
        )
    };
    assert!(!settled(2));
    assert!(settled(3));
}

#[test]
fn cleanup_hands_back_a_missing_dxgi_output_but_not_a_manually_replaced_one() {
    for (replaced, expected) in [(false, Some(3)), (true, None)] {
        let leftovers = own_leftovers();
        let next = leftovers.clone();
        let (send, receive) = std::sync::mpsc::channel();
        leftovers.remove_later(
            vec![(3, ())],
            || true,
            move |id| {
                let mut claim = None;
                assert!(next.take_over_for_session(&mut claim).is_empty());
                send.send(claim.unwrap()).unwrap();
                let mut list = vec![monitor(1, false), monitor(2, true)];
                if replaced {
                    // The same connector and geometry, but the user reactivated it.
                    let mut replacement = monitor(3, true);
                    replacement.id = 9;
                    list.push(replacement);
                }
                settle_added_monitor(id, Ok(mixed_inventory()), || Ok(list), |_, _, _| panic!())
            },
        );
        let within = Duration::from_secs(20);
        let claim = receive.recv_timeout(within).unwrap();
        assert!(leftovers.wait(within, || true));
        assert_eq!(claim.finish(), expected);
    }
}

#[test]
fn physical_external_and_managed_outputs_are_counted_once() {
    let i = mixed_inventory();
    let ready = Driver {
        ready_nodes: [501].into(),
        restart: false,
    };
    let outputs = vec![monitor(1, false), monitor(2, true), monitor(3, true)];
    let status = inventory_status(
        Ok(ready),
        Ok(outputs),
        |_| Ok(i),
        || false,
        &AtomicU32::new(0),
    );
    assert_eq!(status.display_count, 3);
    assert_eq!((status.physical_count, status.virtual_count), (1, 2));
    assert_eq!(status.managed_monitor_ids, [3]);
    // No free connector and no way to ask the driver for one.
    assert_eq!((status.can_add, status.can_remove), (false, true));
}

#[test]
fn two_active_parsec_outputs_grant_no_management_rights() {
    let outputs = vec![monitor(1, true), monitor(2, true)];
    let status = inventory_status(
        Ok(Driver::default()),
        Ok(outputs),
        |_| unreachable!(),
        || false,
        &AtomicU32::new(0),
    );
    assert_eq!((status.physical_count, status.virtual_count), (0, 2));
    assert!(!status.headless_detected);
    assert!(status.managed_monitor_ids.is_empty());
    assert!(!status.can_add && !status.can_remove);
}

#[test]
fn installed_but_inactive_driver_does_not_relabel_physical_displays() {
    let ready = Driver {
        ready_nodes: [501].into(),
        restart: false,
    };
    let outputs = vec![monitor(1, false), monitor(2, false)];
    let status = inventory_status(
        Ok(ready),
        Ok(outputs),
        |_| Ok(physical_pair()),
        || false,
        &AtomicU32::new(0),
    );
    assert!(status.detected);
    assert_eq!((status.physical_count, status.virtual_count), (2, 0));
    assert!(status.managed_monitor_ids.is_empty());
    assert!(!status.can_add && !status.can_remove);
    let ready = Driver {
        ready_nodes: [501].into(),
        restart: false,
    };
    let ready = inventory_status(
        Ok(ready),
        Ok(vec![]),
        |_| Ok(physical_pair()),
        || true,
        &AtomicU32::new(0),
    );
    assert!(ready.can_add && !ready.can_remove);
    assert!(ready.managed_monitor_ids.is_empty());
}

#[test]
fn resize_keeps_other_modes_exact_and_rollback_checks_endpoints() {
    let mut base = physical_pair();
    let id = (0, 2, 1);
    base.config = resolved(base.config.extend(path(2, 1), 1920, 1080, 60).unwrap());
    let plan = base.config.resize(id, 1280, 720, 75).unwrap();
    let layout = plan.planned_placements(Some(id)).unwrap();
    check_others(&base, &layout, id).unwrap();
    assert_eq!(layout[2].mode.position.x, 3840);
    assert_eq!(layout[2].mode.width, 1280);
    assert_eq!(layout[2].refresh, (75, 1));
    let saved = resolved(plan.clone()).placements().unwrap();
    let mut observed = resolved(plan.clone()).placements().unwrap();
    assert_eq!(
        rollback_mode(&plan, &observed, Some(&saved)),
        Some(Rollback::Persist)
    );
    assert_eq!(
        rollback_mode(&plan, &observed, None),
        Some(Rollback::Preview)
    );
    observed[0].mode.width += 1;
    assert_eq!(rollback_mode(&plan, &observed, Some(&saved)), None);
    assert!(check_others(&base, &observed, id).is_err());
    assert!(matches_plan(&plan, &observed));
    observed[0].target.2 += 1;
    assert!(!matches_plan(&plan, &observed));
}

#[test]
fn a_query_that_fails_for_a_moment_only_delays_a_change() {
    let before = physical_pair();
    let id = (0, 2, 1);
    let plan = before.config.extend(path(2, 1), 1920, 1080, 60).unwrap();
    let expected = plan.planned_placements(Some(id)).unwrap();
    let added = || {
        let mut i = physical_pair();
        i.config = resolved(plan.clone());
        i.source_names.insert(id, monitor(3, true).name);
        i
    };
    let look = |config: Config, current: Result<Inventory>, monitors: Result<Vec<MonitorInfo>>| {
        let (current, monitors) = (|| current, || monitors);
        change_done(&before, &expected, id, Some(60), config, current, monitors)
            .map(|done| done.map(|(_, output)| output.unwrap().id))
    };
    let busy = || error("display configuration query failed");
    let list = || Ok(vec![monitor(3, true)]);
    // The timing of the new screen is not known yet.
    assert!(matches!(look(plan.clone(), Ok(added()), list()), Ok(None)));
    let config = || added().config;
    assert!(matches!(look(config(), Err(busy()), list()), Ok(None)));
    assert!(matches!(look(config(), Ok(added()), Err(busy())), Ok(None)));
    let mut unresolved = added();
    unresolved.config = plan.clone();
    assert!(matches!(look(config(), Ok(unresolved), list()), Ok(None)));
    assert!(matches!(look(config(), Ok(added()), list()), Ok(Some(3))));
    // A real change of another screen still ends the wait.
    let mut moved = config();
    moved.modes[0].Anonymous.sourceMode.position.y = 100;
    assert!(look(moved, Ok(added()), list()).is_err());
}

#[test]
fn a_short_read_error_around_saving_does_not_undo_the_change() {
    let before = physical_pair();
    let expected = before.config.placements().unwrap();
    let busy = || error("display configuration query failed");
    let soon = || Instant::now() + Duration::from_secs(5);
    let mut moved = before.config.clone();
    moved.modes[0].Anonymous.sourceMode.position.y = 100;

    // Both reads before saving fail once.
    let (mut inventories, mut layouts) = (0, 0);
    verify_unchanged(
        &before,
        &expected,
        soon(),
        || {
            inventories += 1;
            (inventories > 1).then(physical_pair).ok_or_else(busy)
        },
        || {
            layouts += 1;
            (layouts > 1)
                .then(|| before.config.clone())
                .ok_or_else(busy)
        },
    )
    .unwrap();
    assert_eq!((inventories, layouts), (2, 2));

    // A layout that somebody changed is no read error: it is refused at the first look.
    let mut looks = 0;
    let result = verify_live(&expected, soon(), || {
        looks += 1;
        Ok(moved.clone())
    });
    assert!(matches!(result, Err(CaptureError::DisplayModeChanged)));
    assert_eq!(looks, 1);
    let result = verify_unchanged(
        &before,
        &expected,
        soon(),
        || Ok(physical_pair()),
        || Ok(moved.clone()),
    );
    assert!(matches!(result, Err(CaptureError::DisplayModeChanged)));

    // An error that stays ends with the time limit, and is not taken for a change.
    let result = verify_live(&expected, Instant::now(), || Err(busy()));
    assert!(matches!(result, Err(CaptureError::Backend(_))));

    // These do not pass by themselves, or not without a new decision.
    for ends in [
        || CaptureError::DesktopSwitchAccessLost,
        || error("MttVDD requires restart or device repair"),
    ] {
        let mut looks = 0;
        let result = verify_live(&expected, soon(), || {
            looks += 1;
            Err(ends())
        });
        assert!(result.is_err());
        assert_eq!(looks, 1);
    }
    // Another driver is seen even if its layout cannot be read yet.
    let mut looks = 0;
    let result = verify_unchanged(
        &before,
        &expected,
        soon(),
        || {
            looks += 1;
            let mut other = physical_pair();
            other.nodes.insert((9, 9), 909);
            other.config.modes.clear();
            Ok(other)
        },
        || unreachable!(),
    );
    assert!(matches!(result, Err(CaptureError::DisplayModeChanged)));
    assert_eq!(looks, 1);
}

#[test]
fn a_rollback_keeps_what_the_user_changed_on_other_screens_meanwhile() {
    let before = physical_pair().config;
    let id = (0, 2, 1);
    let plan = before.extend(path(2, 1), 1920, 1080, 60).unwrap();
    let mut live = resolved(plan.clone());
    // The driver moved the second screen while it added the new one.
    live.modes[2].Anonymous.sourceMode.position.y = 40;
    // The first look at it can fail, or come before the change is there.
    let mut looks = 0;
    let applied = first_layout(&plan, Instant::now() + Duration::from_secs(5), || {
        looks += 1;
        match looks {
            1 => Err(error("display configuration query failed")),
            2 => Ok(Vec::new()),
            3 => before.placements(),
            _ => live.placements(),
        }
    });
    assert_eq!(applied, Some(live.placements().unwrap()));
    let old = first_layout(&plan, Instant::now(), || before.placements());
    assert_eq!(old, None, "the change never came");
    let rollback = |live: &Config| {
        let restore = rollback_config(&before, live, applied.as_deref(), id).unwrap();
        restore.placements().unwrap()
    };
    let original = before.placements().unwrap();
    assert_eq!(rollback(&live), original);

    // Then the user changes the first one, and something else the new one.
    live.modes[0].Anonymous.sourceMode.width = 1280;
    live.modes[0].Anonymous.sourceMode.height = 720;
    live.paths[0].targetInfo.refreshRate.Numerator = 75;
    live.modes[4].Anonymous.sourceMode.width = 800;
    let now = live.placements().unwrap();
    let restored = rollback(&live);
    assert_eq!(restored.len(), 2);
    assert_eq!(restored[0], now[0]);
    assert_eq!(restored[0].mode.width, 1280);
    assert_eq!(restored[1], original[1]);
}

#[test]
fn a_layout_that_was_never_read_is_undone_completely() {
    let before = physical_pair().config;
    let id = (0, 2, 1);
    let plan = before.extend(path(2, 1), 1920, 1080, 60).unwrap();
    let mut live = resolved(plan.clone());
    // The driver gave the first screen another resolution while it added the new one.
    live.modes[0].Anonymous.sourceMode.width = 1280;
    live.modes[0].Anonymous.sourceMode.height = 720;
    let unreadable = || Err(error("display configuration query failed"));
    let applied = first_layout(&plan, Instant::now(), unreadable);
    assert_eq!(applied, None);
    let restore = rollback_config(&before, &live, applied.as_deref(), id).unwrap();
    assert_eq!(restore.placements().unwrap(), before.placements().unwrap());
}

#[test]
fn cloned_source_does_not_grant_management_rights() {
    let mut i = physical_pair();
    i.config = resolved(i.config.extend(path(2, 1), 1920, 1080, 60).unwrap());
    let output = monitor(3, true);
    i.source_names.insert((0, 2, 1), output.name.clone());
    assert!(i.by_output(&output).is_some());
    let mut clone = i.config.paths[2];
    clone.targetInfo.id = 2;
    i.config.paths.push(clone);
    assert!(i.by_output(&output).is_none());
}

#[test]
fn adding_and_removing_a_middle_path_preserves_unrelated_outputs() {
    let mut base = resolved(
        Config::default()
            .extend(path(1, 1), 1920, 1080, 60)
            .unwrap(),
    );
    let negative = base.modes[0].Anonymous;
    // SAFETY: extend constructs a source mode at index 0.
    let mut left = unsafe { negative.sourceMode };
    left.position.x = -1920;
    base.modes[0].Anonymous.sourceMode = left;
    let base = resolved(base.extend(path(1, 2), 2560, 1440, 60).unwrap());
    let expected = base.placements().unwrap();
    let with = resolved(base.extend(path(2, 3), 1280, 720, 60).unwrap());
    let actual = with.placements().unwrap();
    assert_eq!(&actual[..2], expected.as_slice());
    assert_eq!(actual[2].mode.position.x, 2560);
    let with = resolved(with.extend(path(2, 4), 1920, 1080, 60).unwrap());
    let removed = with.without((0, 2, 3)).unwrap();
    let remaining = removed.placements().unwrap();
    assert_eq!(&remaining[..2], expected.as_slice());
    assert_eq!(remaining[2].mode.position.x, 3840);
    assert_eq!(remaining[2].target, (0, 2, 4));
    assert_eq!(removed.modes.len(), 6);
}

#[test]
fn corrupt_mode_indices_and_coordinate_overflow_fail_closed() {
    let mut base = resolved(
        Config::default()
            .extend(path(1, 0), 1920, 1080, 60)
            .unwrap(),
    );
    base.modes[0].Anonymous.sourceMode.position.x = i32::MAX - 1;
    assert!(base.extend(path(2, 0), 1280, 720, 60).is_err());
    base.paths[0].sourceInfo.Anonymous.modeInfoIdx = u32::MAX;
    assert!(base.placements().is_err());
}

#[test]
fn timing_or_scanline_drift_with_same_desktop_mode_blocks_writes() {
    let before = physical_pair();
    let expected = before.config.placements().unwrap();
    for change in 0..12 {
        let mut live = before.config.clone();
        // SAFETY: resolved() put the first target mode at index 1.
        let signal = unsafe { &mut live.modes[1].Anonymous.targetMode.targetVideoSignalInfo };
        match change {
            0 => signal.pixelRate += 1,
            1 => signal.hSyncFreq.Numerator += 1,
            2 => signal.hSyncFreq.Denominator += 1,
            3 => signal.vSyncFreq.Numerator += 1,
            4 => signal.vSyncFreq.Denominator += 1,
            5 => signal.activeSize.cx += 1,
            6 => signal.activeSize.cy += 1,
            7 => signal.totalSize.cx += 1,
            8 => signal.totalSize.cy += 1,
            9 => signal.Anonymous.videoStandard = 1 << 16,
            10 => signal.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_INTERLACED,
            _ => {
                live.paths[0].targetInfo.scanLineOrdering =
                    DISPLAYCONFIG_SCANLINE_ORDERING_INTERLACED
            }
        }
        let layout = live.placements().unwrap();
        assert_eq!(layout[0].mode, expected[0].mode);
        assert_eq!(layout[0].refresh, expected[0].refresh);
        assert!(check_others(&before, &layout, (0, 2, 0)).is_err());
        assert!(verify_snapshot(&expected, &live).is_err());
    }
}

fn physical_pair() -> Inventory {
    let one = resolved(
        Config::default()
            .extend(path(1, 9), 1920, 1080, 60)
            .unwrap(),
    );
    Inventory {
        config: resolved(one.extend(path(1, 3), 1920, 1080, 60).unwrap()),
        nodes: HashMap::from([((0, 2), 501)]),
        source_names: HashMap::new(),
        unresolved_adapters: false,
    }
}

#[test]
fn physical_priority_and_hotplug_are_rechecked_before_save_and_rollback() {
    let before = physical_pair();
    let changed = (0, 2, 0);
    let mut preview = resolved(before.config.extend(path(2, 0), 1920, 1080, 60).unwrap());
    preview.paths.rotate_right(1);
    let expected = preview.placements().unwrap();
    assert!(check_others(&before, &expected, changed).is_ok());
    assert!(verify_snapshot(&expected, &preview).is_ok());
    let mut reordered = preview.clone();
    reordered.paths.swap(1, 2);
    let mut unavailable = preview.clone();
    unavailable.paths[1].targetInfo.targetAvailable = false.into();
    let unplugged = preview.without((0, 1, 9)).unwrap();
    let plugged = resolved(preview.extend(path(3, 1), 1920, 1080, 60).unwrap());
    for live in [reordered, unavailable, unplugged, plugged] {
        assert!(check_others(&before, &live.placements().unwrap(), changed).is_err());
        assert!(verify_snapshot(&expected, &live).is_err());
    }
}

#[test]
fn observed_target_must_have_valid_index_discriminator_and_owner() {
    let base = physical_pair().config;
    for index in [0, 3, 4, DISPLAYCONFIG_PATH_MODE_IDX_INVALID] {
        let mut live = base.clone();
        live.paths[0].targetInfo.Anonymous.modeInfoIdx = index;
        assert!(live.placements().is_err());
        assert!(live.planned_placements(Some((0, 2, 0))).is_err());
    }
    let mut live = base;
    live.modes[1].adapterId.LowPart += 1;
    assert!(live.placements().is_err());
}

#[test]
fn legacy_dto_and_presets() {
    let legacy = r#"{"detected":false,"driverName":null,"displayCount":0,"headlessDetected":true,"installGuideUrl":"test"}"#;
    let parsed: VirtualDisplayStatus = serde_json::from_str(legacy).unwrap();
    assert!(!parsed.can_add && !parsed.can_remove);
    assert!(parsed.managed_monitor_ids.is_empty());
    let status = display::status(true, 1);
    assert_eq!(
        status.presets,
        [
            "1280x720@60",
            "1920x1080@60",
            "2560x1440@60",
            "3840x2160@60"
        ]
    );
    assert_eq!(status.install_guide_url, status.install_guidance_url);
    assert_eq!(
        serde_json::from_str::<VirtualDisplayStatus>(&serde_json::to_string(&status).unwrap())
            .unwrap(),
        status
    );
}

#[test]
fn inventory_skips_failing_unrelated_adapters_and_discovers_vdd() {
    let mut config = resolved(
        Config::default()
            .extend(path(2, 0), 1920, 1080, 60)
            .unwrap(),
    );
    // Add an inactive/unrelated adapter (adapter 99) and a healthy physical adapter (adapter 1).
    config.paths.push(path(99, 0));
    config.paths.push(path(1, 0));
    let driver = Driver {
        ready_nodes: [501].into(),
        restart: false,
    };
    let inv = Inventory::from_config(
        &driver,
        config,
        |_| Ok(r"\\.\DISPLAY2".into()),
        |luid| match luid.LowPart {
            99 => Err(CaptureError::DisplayModeChanged),
            1 => Ok(100),
            2 => Ok(501),
            other => Err(error(&format!("unexpected adapter {other}"))),
        },
    )
    .unwrap();
    assert_eq!(inv.nodes.get(&(0, 2)), Some(&501));
    assert!(!inv.nodes.contains_key(&(0, 99)));
    assert!(!inv.nodes.contains_key(&(0, 1)));
    assert!(inv.unresolved_adapters);
    assert_eq!(inv.count(), 1);
    assert!(inv.managed(&path(2, 0)));
    assert!(!inv.managed(&path(99, 0)));

    // If all adapters fail and managed nodes are empty, inventory_status refuses to add one.
    let mut unresolved_only = Inventory {
        config: Config::default(),
        nodes: HashMap::new(),
        source_names: HashMap::new(),
        unresolved_adapters: true,
    };
    unresolved_only.config.paths.push(path(99, 0));
    let ready = Driver {
        ready_nodes: [501].into(),
        restart: false,
    };
    let status = inventory_status(
        Ok(ready),
        Ok(vec![]),
        |_| Ok(unresolved_only),
        || true,
        &AtomicU32::new(0),
    );
    assert!(!status.can_add && !status.can_remove);
}

#[test]
fn change_mutex_recovers_after_poison_and_reports_busy_while_held() {
    let lock = Mutex::new(());
    {
        let _guard = try_lock_change(&lock).unwrap();
        let busy = try_lock_change(&lock).unwrap_err();
        assert!(matches!(busy, CaptureError::Backend(ref text) if text.contains("in progress")));
    }
    let poisoned = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let _guard = lock.lock().unwrap();
                panic!("simulated panic while holding VDD change lock");
            })
            .join()
            .is_err()
    });
    assert!(poisoned);
    assert!(lock.is_poisoned());
    // Must recover cleanly instead of permanently returning "in progress".
    let _recovered = try_lock_change(&lock).unwrap();
}

#[test]
#[ignore = "read-only Windows PnP and desktop inventory smoke test"]
fn local_inventory_without_reconfiguration() {
    let all = Config::query(QDC_ALL_PATHS).unwrap();
    let active = Config::query(QDC_ONLY_ACTIVE_PATHS).unwrap();
    verify_snapshot(&all.placements().unwrap(), &active).unwrap();
    let s = probe_display_inventory();
    println!(
        "Physical: {}, virtual: {}, managed: {}, driver: {}",
        s.physical_count,
        s.virtual_count,
        s.managed_monitor_ids.len(),
        s.driver_state
    );
    assert_ne!(s.driver_state, "enumerationError");
    assert_eq!(s.display_count, s.physical_count + s.virtual_count);
    assert_eq!(s.headless_detected, s.display_count == 0);
    let mut manager = crate::MultiMonitorCaptureManager::new().unwrap();
    let list = manager.refresh_monitors().unwrap();
    assert_eq!(s.display_count as usize, list.len());
    assert!(s
        .managed_monitor_ids
        .iter()
        .all(|id| list.iter().any(|m| m.id == *id)));
}

#[test]
#[ignore = "changes the live MttVDD topology, requires a dedicated single-display test console"]
fn mttvdd_round_trip_on_dedicated_console() {
    fn baseline() -> bool {
        let Ok(inv) = current(false) else {
            return false;
        };
        let Ok(list) = monitors() else { return false };
        matches!(list.as_slice(), [m] if m.is_primary && (m.width,m.height) == (1920,1080)
            && inv.by_output(m).is_some() && inv.count() == 1)
    }
    // Also clean up a partial creation if the mode or DXGI lookup failed.
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            let (Ok(inv), Ok(list)) = (current(false), monitors()) else {
                return;
            };
            if inv.count() == 2 && list.len() == 2 {
                if let Some(m) = list
                    .iter()
                    .find(|m| !m.is_primary && inv.by_output(m).is_some())
                {
                    let _ = remove_virtual_monitor(m.id);
                }
            }
        }
    }
    assert!(baseline() && pipe::available());
    let restore = Restore;
    let result = add_virtual_monitor(1920, 1080, 60);
    let removal = result.as_ref().ok().map(|m| remove_virtual_monitor(m.id));
    drop(restore);
    assert!(baseline(), "original single 1080p output was not restored");
    let created = result.unwrap();
    assert!(created.is_virtual && !created.is_primary);
    removal.unwrap().unwrap();
    // The slot stays for the next monitor.
    assert!(current(false).unwrap().unused().is_some());
}
