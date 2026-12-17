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
        let status = inventory_status(Ok(ready), Ok(vec![primary]), |_| Ok(i), || available);
        assert_eq!(status.managed_monitor_ids, [1]);
        assert_eq!(status.can_manage, available || vacant);
    }
}

#[test]
fn physical_external_and_managed_outputs_are_counted_once() {
    let mut i = physical_pair();
    i.config = resolved(i.config.extend(path(2, 1), 1920, 1080, 60).unwrap());
    i.source_names = HashMap::from([
        ((0, 1, 9), monitor(1, false).name),
        ((0, 1, 3), monitor(2, true).name),
        ((0, 2, 1), monitor(3, true).name),
    ]);
    let ready = Driver {
        ready_nodes: [501].into(),
        restart: false,
    };
    let outputs = vec![monitor(1, false), monitor(2, true), monitor(3, true)];
    let status = inventory_status(Ok(ready), Ok(outputs), |_| Ok(i), || false);
    assert_eq!(status.display_count, 3);
    assert_eq!((status.physical_count, status.virtual_count), (1, 2));
    assert_eq!(status.managed_monitor_ids, [3]);
    assert!(status.can_manage);
}

#[test]
fn two_active_parsec_outputs_grant_no_management_rights() {
    let outputs = vec![monitor(1, true), monitor(2, true)];
    let status = inventory_status(
        Ok(Driver::default()),
        Ok(outputs),
        |_| unreachable!(),
        || false,
    );
    assert_eq!((status.physical_count, status.virtual_count), (0, 2));
    assert!(!status.headless_detected);
    assert!(status.managed_monitor_ids.is_empty());
    assert!(!status.can_manage);
}

#[test]
fn installed_but_inactive_driver_does_not_relabel_physical_displays() {
    let ready = Driver {
        ready_nodes: [501].into(),
        restart: false,
    };
    let outputs = vec![monitor(1, false), monitor(2, false)];
    let status = inventory_status(Ok(ready), Ok(outputs), |_| Ok(physical_pair()), || false);
    assert!(status.detected);
    assert_eq!((status.physical_count, status.virtual_count), (2, 0));
    assert!(status.managed_monitor_ids.is_empty());
    assert!(!status.can_manage);
    let ready = Driver {
        ready_nodes: [501].into(),
        restart: false,
    };
    let ready = inventory_status(Ok(ready), Ok(vec![]), |_| Ok(physical_pair()), || true);
    assert!(ready.can_manage);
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
    assert!(!parsed.can_manage);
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

    // If all adapters fail and managed nodes are empty, inventory_status refuses dynamic can_manage.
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
    let status = inventory_status(Ok(ready), Ok(vec![]), |_| Ok(unresolved_only), || true);
    assert!(!status.can_manage);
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
            && inv.by_output(m).is_some() && inv.count() == 1 && inv.unused().is_none())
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
}
