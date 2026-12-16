use tailnet_desk_capture::{
    detect_virtual_display, DxgiFrameSource, FrameSource, MfH264EncoderStub,
    MultiMonitorCaptureManager,
};

#[test]
#[ignore = "requires active Windows displays and reads desktop frames into memory"]
fn dxgi_reopen() {
    let mut source = DxgiFrameSource::new().unwrap();
    let vdd = detect_virtual_display();
    let hardware = MfH264EncoderStub::probe_hardware();
    let monitors = source.list_monitors().unwrap();
    println!(
        "Usable outputs={}, DXGI count={}, vendor={:?}",
        vdd.display_count,
        monitors.len(),
        hardware.preferred_vendor
    );
    assert_eq!(vdd.display_count as usize, monitors.len());
    assert_eq!(vdd.headless_detected, monitors.is_empty());
    let monitor = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .expect("no active DXGI monitor");
    source.select_monitor(monitor.id).unwrap();
    for seq in 1..=2 {
        if seq == 2 {
            assert!(source.list_monitors().unwrap().contains(monitor));
            source.recover().unwrap();
        }
        assert!(source.snapshot_cached_frame().is_none());
        let frame = source.capture_frame(1500).unwrap().expect("timeout");
        assert_eq!(frame.sequence, seq);
        assert_eq!(frame.monitor_id, monitor.id);
        assert_eq!((frame.width, frame.height), (monitor.width, monitor.height));
        assert_eq!(
            frame.bgra.len(),
            frame.stride as usize * frame.height as usize
        );
        assert!(frame
            .dirty_rects
            .iter()
            .all(|r| r.x + r.width <= frame.width && r.y + r.height <= frame.height));
        if seq == 2 {
            let snapshot = source.snapshot_cached_frame().unwrap();
            assert_eq!(snapshot.sequence, seq + 1);
            assert_eq!(snapshot.monitor_id, frame.monitor_id);
            assert_eq!(snapshot.bgra, frame.bgra);
            assert_eq!(snapshot.cursor, frame.cursor);
        }
    }

    drop(source);
    let mut manager = MultiMonitorCaptureManager::new().unwrap();
    let ids: Vec<_> = manager
        .list_monitors()
        .unwrap()
        .iter()
        .take(4)
        .map(|m| m.id)
        .collect();
    assert_eq!(manager.set_active_monitors(&ids).unwrap(), ids);
    manager.set_view_only(false);
    for &id in &ids {
        let frame = manager.capture_monitor(id, 1000).unwrap().expect("timeout");
        assert_eq!(frame.monitor_id, id);
        assert_eq!(frame.cursor, None);
        let snapshot = manager.snapshot_cached_frame(id).unwrap();
        assert_eq!(snapshot.sequence, 2);
        assert_eq!(snapshot.bgra, frame.bgra);
    }
    assert!(manager.set_active_monitors(&[u32::MAX]).is_err());
    assert_eq!(manager.active_monitor_ids(), ids);
    manager.recover_monitor(ids[0]).unwrap();
    assert!(manager.snapshot_cached_frame(ids[0]).is_none());
    for &id in &ids[1..] {
        assert_eq!(manager.snapshot_cached_frame(id).unwrap().sequence, 3);
    }
    assert_eq!(
        manager
            .capture_next(ids[0], 1000)
            .unwrap()
            .unwrap()
            .sequence,
        3
    );
}
