use super::*;
use crate::{host::HostSessionGuard, transport};
use std::sync::atomic::{AtomicUsize, Ordering};
use tailnet_desk_input::{InputError, InputInjector, VirtualDesktopBounds};
use tailnet_desk_protocol::{
    split_encoded_frame_chunks, EncodedFrame, FrameChunkAssembler, VideoCodec, MAX_ASSEMBLED_BYTES,
};

#[test]
fn hidden_peers_are_bounded_ordered_and_reversible() {
    let mut prefs = UiPreferencesDto::default();
    assert!(prefs.hidden_peer_ids.is_empty());
    let max = "é".repeat(64);
    prefs.hidden_peer_ids = vec![
        "  second  ".into(),
        "".into(),
        " \t ".into(),
        "first".into(),
        "second".into(),
        "bad\0id".into(),
        "bad\x7fid".into(),
        "x\ny".into(),
        "x".repeat(129),
        format!("{max}x"),
        max.clone(),
    ];
    prefs.validate().unwrap();
    assert_eq!(prefs.hidden_peer_ids, ["second", "first", max.as_str()]);
    prefs.set_peer_hidden(" first ".into(), true);
    prefs.set_peer_hidden(" second ".into(), false);
    prefs.set_peer_hidden("second".into(), true);
    prefs.set_peer_hidden("bad\tid".into(), true);
    assert_eq!(prefs.hidden_peer_ids, ["first", max.as_str(), "second"]);
    prefs.hidden_peer_ids = (0..300)
        .flat_map(|i| [format!(" {i} "), i.to_string()])
        .collect();
    prefs.validate().unwrap();
    assert_eq!(prefs.hidden_peer_ids.len(), MAX_HIDDEN_PEERS);
    assert_eq!(prefs.hidden_peer_ids.last().unwrap(), "255");
    prefs.set_peer_hidden("overflow".into(), true);
    assert_eq!(prefs.hidden_peer_ids.len(), 256);
}

fn status() -> TailnetStatus {
    TailnetStatus {
        installed: true,
        running: true,
        tailnet_name: Some("office".into()),
        self_ip: Some("100.65.2.2".into()),
        self_peer_id: Some("self".into()),
        self_host_name: Some("pc".into()),
        peers: vec![],
        warning: None,
    }
}
fn scope() -> Scope {
    Scope::new(&status()).unwrap()
}
fn peer() -> VerifiedPeer {
    VerifiedPeer {
        peer_id: "node".into(),
        host_name: "test".into(),
        dns_name: "test.office".into(),
        tailnet_name: "office".into(),
        tailscale_ip: Ipv4Addr::new(100, 65, 2, 3),
        verified_at_unix: now_unix().unwrap(),
        ttl_secs: 180,
    }
}
fn host(generation: u64) -> Host {
    Host {
        generation,
        scope: scope(),
        fingerprint: "f".repeat(64),
        _stop: oneshot::channel().0,
    }
}
fn enabled() -> AppState {
    let state = AppState::default();
    let g = state.begin_host(true).unwrap();
    state.lock().unwrap().commit_host(g, host(g)).unwrap();
    state
}
fn credential(value: u8) -> PinCredential {
    serde_json::from_value(serde_json::json!({"salt":vec![value;16],"salted_hash":vec![value;32]}))
        .unwrap()
}

#[test]
fn invalid_host_is_rejected() {
    assert!(Scope::new(&TailnetStatus {
        running: false,
        ..status()
    })
    .is_err());
    assert!(Scope::new(&TailnetStatus {
        installed: false,
        ..status()
    })
    .is_err());
    for ip in [
        "::",
        "0.0.0.0",
        "10.0.0.1",
        "100.100.100.100",
        "100.128.0.1",
        "invalid",
    ] {
        assert!(Scope::new(&TailnetStatus {
            self_ip: Some(ip.into()),
            ..status()
        })
        .is_err());
    }
}

#[test]
fn late_enable_cannot_undo_disable_or_new_host() {
    let state = AppState::default();
    let old = state.begin_host(true).unwrap();
    state.begin_host(false).unwrap();
    assert!(state.lock().unwrap().commit_host(old, host(old)).is_err());
    assert!(!state.lock().unwrap().config().enabled);
    let newer = state.begin_host(true).unwrap();
    state
        .lock()
        .unwrap()
        .commit_host(newer, host(newer))
        .unwrap();
    assert!(state.lock().unwrap().commit_host(old, host(old)).is_err());
    assert_eq!(
        state.lock().unwrap().host.as_ref().unwrap().generation,
        newer
    );
}

#[test]
fn pin_generation_prevents_reverse_completion_and_cross_tailnet_use() {
    let state = enabled();
    let a = state.begin_pin(true).unwrap();
    let b = state.begin_pin(true).unwrap();
    state
        .lock()
        .unwrap()
        .commit_pin(b, scope(), credential(2))
        .unwrap();
    assert!(state
        .lock()
        .unwrap()
        .commit_pin(a, scope(), credential(1))
        .is_err());
    assert_eq!(
        *state.lock().unwrap().credential.as_ref().unwrap().1,
        credential(2)
    );
    let c = state.begin_pin(true).unwrap();
    state.begin_pin(false).unwrap();
    assert!(state
        .lock()
        .unwrap()
        .commit_pin(c, scope(), credential(3))
        .is_err());
    assert!(!state.lock().unwrap().config().unattended_pin_configured);
    let d = state.begin_pin(true).unwrap();
    state
        .lock()
        .unwrap()
        .commit_pin(d, scope(), credential(4))
        .unwrap();
    state.lock().unwrap().reconcile(Some(&Scope {
        network: "another".into(),
        ..scope()
    }));
    assert!(state.lock().unwrap().credential.is_none());
    for p in ["12345", "123456", "121212", "111111"] {
        assert!(PinCredential::from_pin(p).is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn approval_expires_at_earlier_of_thirty_seconds_and_ttl() {
    let state = enabled();
    for ttl in [180, 5] {
        let (dto, reply) = state
            .approval(
                VerifiedPeer {
                    ttl_secs: ttl,
                    ..peer()
                },
                1,
                false,
                false,
            )
            .unwrap();
        tokio::time::advance(Duration::from_secs(ttl.min(30))).await;
        assert_eq!(reply.await.unwrap(), ApprovalDecision::Denied);
        assert!(state.lock().unwrap().pending.is_empty());
        assert!(!state
            .respond_approval(&dto.request_id, true, false)
            .unwrap());
    }
    let (dto, reply) = state.approval(peer(), 1, false, false).unwrap();
    tokio::time::advance(Duration::from_secs(30)).await;
    assert!(!state
        .respond_approval(&dto.request_id, true, false)
        .unwrap());
    assert_eq!(reply.await.unwrap_or_default(), ApprovalDecision::Denied);
}

#[tokio::test(start_paused = true)]
async fn approval_is_one_shot_and_run_scoped() {
    let state = enabled();
    let (dto, reply) = state.approval(peer(), 1, false, false).unwrap();
    let next = enabled();
    assert!(!next.respond_approval(&dto.request_id, true, false).unwrap());
    assert_eq!(dto.request_id.len(), 65);
    assert!(state
        .respond_approval(&dto.request_id, true, false)
        .unwrap());
    assert_eq!(reply.await.unwrap(), ApprovalDecision::Once);
    assert!(!state
        .respond_approval(&dto.request_id, false, false)
        .unwrap());
    let (_, reply) = state.approval(peer(), 1, false, false).unwrap();
    state.begin_host(false).unwrap();
    assert_eq!(reply.await.unwrap_or_default(), ApprovalDecision::Denied);
}

#[test]
fn simultaneous_attempts_admit_one_external_connection() {
    let state = AppState::default();
    let barrier = std::sync::Barrier::new(2);
    let run = || {
        barrier.wait();
        let attempt = state.reserve();
        barrier.wait();
        usize::from(attempt.is_ok())
    };
    std::thread::scope(|s| {
        let a = s.spawn(run);
        let b = s.spawn(run);
        assert_eq!(a.join().unwrap() + b.join().unwrap(), 1);
    });
    assert!(state.reserve().is_ok());
}

struct HeldKey(Arc<AtomicUsize>);
impl InputInjector for HeldKey {
    fn inject(
        &mut self,
        _: &InputEvent,
        _: &[MonitorInfo],
        _: &VirtualDesktopBounds,
    ) -> Result<(), InputError> {
        self.0.store(1, Ordering::SeqCst);
        Ok(())
    }
    fn release_all_stuck_keys(&mut self) -> Result<usize, InputError> {
        Ok(self.0.swap(0, Ordering::SeqCst))
    }
}

#[tokio::test]
async fn saturated_session_still_cancels_and_unwinds_host_input() {
    let state = AppState::default();
    let slot = state.reserve_viewer("test").unwrap();
    let id = slot.id.clone();
    let (tx, _rx) = mpsc::channel(1);
    let (stop, stopped) = oneshot::channel();
    let info = SessionInfoDto {
        is_host: false,
        privacy_paused: false,
        host_curtain_active: false,
        can_host_curtain: false,
        host_curtain_reason: None,
        session_id: id.clone(),
        peer_id: "test".into(),
        peer_name: "test".into(),
        peer_ip: "100.64.0.1".into(),
        state: "connected".into(),
        view_only: true,
        quality: QualityProfile::Auto,
        target_fps: 60,
        active_monitor_id: 1,
        monitors: vec![],
        active_desktop: DesktopKind::Default,
        capabilities: vec![],
        open_monitor_ids: vec![],
        window_monitors: Vec::new(),
        reconnect_attempt: 0,
        reconnect_max: 5,
        display_state: "ready".into(),
        uipi_blocked: false,
        can_add_virtual_display: false,
        can_remove_virtual_display: false,
        managed_virtual_ids: vec![],
        vdd_unavailable_reason: None,
    };
    slot.activate(Session::new(info, Some(tx), stop)).unwrap();
    assert!(!state.clipboard(&id, "text".into()).unwrap());
    assert!(state.control(&id, ControlCommand::SendSas).is_err());
    state.input(&id, InputEvent::ReleaseAllKeys).unwrap();
    assert!(state.input(&id, InputEvent::ReleaseAllKeys).is_err());
    let held = Arc::new(AtomicUsize::new(0));
    let injector = HostSessionGuard::new(HeldKey(held.clone()));
    injector
        .with_input(|i| {
            i.inject(
                &InputEvent::Key {
                    scancode: 29,
                    extended: false,
                    pressed: true,
                    virtual_key: None,
                },
                &[],
                &VirtualDesktopBounds {
                    left: 0,
                    top: 0,
                    width: 1,
                    height: 1,
                },
            )
        })
        .unwrap();
    assert!(state.disconnect(Some("old")).unwrap().is_none());
    state.disconnect(Some(&id)).unwrap();
    let task = tokio::spawn(async move {
        let _guard = injector;
        stopped.await
    });
    assert!(task.await.unwrap().is_err());
    assert_eq!(held.load(Ordering::SeqCst), 0);
    assert!(state.poll("viewer", &id, Some(1)).is_err());
}

#[test]
fn reassembled_4k_viewer_packet_has_no_wire_header() {
    let frame = EncodedFrame {
        sequence: 41,
        monitor_id: 1,
        width: 3840,
        height: 2160,
        timestamp_ms: 123,
        codec: VideoCodec::DirtyRectBgraRaw,
        is_keyframe: true,
        rects: vec![tailnet_desk_protocol::DirtyRect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2160,
            data_offset: 0,
            data_len: 3840 * 2160 * 4,
        }],
        payload: vec![3; 3840 * 2160 * 4],
    };
    let mut assembler = FrameChunkAssembler::new(MAX_ASSEMBLED_BYTES);
    let chunks = split_encoded_frame_chunks(&frame, 16 * 1024 * 1024).unwrap();
    assert!(chunks.len() > 1);
    let mut decoded = None;
    for part in chunks {
        decoded = assembler.push_wire_frame(&part).unwrap();
    }
    let data = transport::viewer_payload(&decoded.unwrap()).unwrap();
    assert_eq!(&data[..8], &41u64.to_be_bytes());
    assert_eq!(&data[58..], &frame.payload);
}

fn sample_session(id: String) -> SessionInfoDto {
    transport::info(
        id,
        &peer(),
        vec![MonitorInfo {
            id: 7,
            name: "main".into(),
            width: 1280,
            height: 800,
            origin_x: 0,
            origin_y: 0,
            dpi_scale_percent: 100,
            is_primary: true,
            is_virtual: false,
        }],
        DesktopKind::Default,
        false,
        QualityProfile::Auto,
    )
    .unwrap()
}

#[test]
fn a_pin_commit_invalidates_authentication_during_derivation() {
    let state = enabled();
    let first = state.begin_pin(true).unwrap();
    state
        .lock()
        .unwrap()
        .commit_pin(first, scope(), credential(1))
        .unwrap();
    let request = state.begin_pin(true).unwrap();
    let slot = state.reserve().unwrap();
    let info = sample_session(slot.id.clone());
    let observed = state.lock().unwrap().pin_generation;
    state
        .lock()
        .unwrap()
        .commit_pin(request, scope(), credential(2))
        .unwrap();
    assert!(slot
        .activate_host(
            Session::new(info, None, oneshot::channel().0),
            1,
            Some(observed)
        )
        .is_err());
}

#[test]
fn cancelled_host_or_pin_cannot_activate_after_authorization() {
    for revoke_pin in [false, true] {
        let state = enabled();
        let pin = state.begin_pin(true).unwrap();
        state
            .lock()
            .unwrap()
            .commit_pin(pin, scope(), credential(1))
            .unwrap();
        let pin = state.lock().unwrap().pin_generation;
        let slot = state.reserve().unwrap();
        let info = sample_session(slot.id.clone());
        if revoke_pin {
            state.begin_pin(false).unwrap();
        } else {
            state.begin_host(false).unwrap();
        }
        assert!(slot
            .activate_host(Session::new(info, None, oneshot::channel().0), 1, Some(pin))
            .is_err());
        assert!(state.reserve().is_ok());
    }
}

#[tokio::test(start_paused = true)]
async fn host_reader_releases_held_input_on_eof_timeout_and_disconnect() {
    for end in ["eof", "timeout", "disconnect"] {
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        let (ctl, _commands) = mpsc::channel(1);
        let held = Arc::new(AtomicUsize::new(0));
        let mock = HostSessionGuard::new(HeldKey(held.clone()));
        let task = tokio::spawn(async move {
            crate::host::read_controls(&mut rx, &sample_session("id".into()), ctl, mock, || true)
                .await
        });
        transport::write(
            &mut tx,
            WireMessage::Input(InputEvent::Key {
                scancode: 29,
                extended: false,
                pressed: true,
                virtual_key: None,
            }),
        )
        .await
        .unwrap();
        tokio::task::yield_now().await;
        assert_eq!(held.load(Ordering::SeqCst), 1);
        match end {
            "eof" => drop(tx),
            "timeout" => {
                tokio::time::advance(Duration::from_millis(2999)).await;
                tokio::task::yield_now().await;
                assert_eq!(held.load(Ordering::SeqCst), 1);
                tokio::time::advance(Duration::from_millis(1)).await;
                tokio::task::yield_now().await;
                assert_eq!(held.load(Ordering::SeqCst), 0);
                assert!(!task.is_finished());
                tokio::time::advance(Duration::from_millis(26999)).await;
                tokio::task::yield_now().await;
                assert!(!task.is_finished());
                tokio::time::advance(Duration::from_millis(1)).await;
            }
            _ => transport::shutdown(&mut tx).await,
        }
        let outcome = task.await.unwrap();
        assert_eq!(outcome.is_ok(), end == "disconnect");
        assert_eq!(held.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn shutdown_disarms_host_input_before_reader_is_polled() {
    let state = enabled();
    let slot = state.reserve().unwrap();
    let id = slot.id.clone();
    let held = Arc::new(AtomicUsize::new(1));
    let reader = HostSessionGuard::new(HeldKey(held.clone()));
    let (stop, mut stopped) = oneshot::channel();
    let mut session = Session::new(sample_session(id.clone()), None, stop);
    session.host_input = Some(reader.clone());
    slot.activate_host(session, 1, None).unwrap();
    state.shutdown_all_sessions();
    assert_eq!(held.load(Ordering::SeqCst), 0);
    assert!(reader.with_input(|_| Ok(())).is_err());
    assert_eq!(
        stopped.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    );
    assert!(state.info(&id).unwrap().is_none());
    assert!(state.reserve().is_err());
    assert!(state.begin_host(true).is_err());
    state.shutdown_all_sessions();
}

#[test]
fn h264_requires_explicit_webcodecs_support() {
    for flag in [None, Some(false), Some(true)] {
        let mut value = serde_json::json!({
            "peerId":"test", "peerIp":"100.65.2.3", "mode":"hostApprovalPopup", "viewOnly":true
        });
        if let Some(supported) = flag {
            value["h264Supported"] = supported.into();
        }
        let request = serde_json::from_value(value).unwrap();
        let caps = transport::viewer_capabilities(&request);
        use tailnet_desk_protocol::Capability::*;
        assert_eq!(caps.contains(&H264AnnexB), flag == Some(true));
        assert!(caps.contains(&DirtyRectBgra) && caps.contains(&DirtyRectZlib));
        assert!(caps.contains(&ViewOnly));
    }
}

#[test]
fn tray_disconnect_is_host_only_and_keeps_host_enabled() {
    let state = enabled();
    let slot = state.reserve().unwrap();
    let id = slot.id.clone();
    let (stop, mut stopped) = oneshot::channel();
    let info = sample_session(id.clone());
    assert_eq!(info.target_fps, 60);
    slot.activate_host(Session::new(info, None, stop), 1, None)
        .unwrap();
    {
        let s = state.lock().unwrap();
        let peer = &s.host_session().unwrap().peer_name;
        let (tip, menu) = crate::tray_text(Some(peer), true, false, false);
        assert_eq!(
            crate::tray_text(Some(peer), true, true, false).0,
            "TailnetDesk · 재연결 대기 (test)"
        );
        assert_eq!(tip, "TailnetDesk · 원격 제어 중 (test)");
        assert_eq!(menu, "원격 제어 중 (test) · 끊기");
    }
    let ended = state.disconnect_host().unwrap().unwrap();
    assert_eq!(ended.session_id, id);
    assert_eq!(ended.state, "disconnected");
    assert_eq!(
        stopped.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    );
    assert!(state.lock().unwrap().config().enabled);
    assert!(state.disconnect_host().unwrap().is_none());
    assert_eq!(crate::tray_text(None, true, false, false).0, "TailnetDesk");

    let slot = state.reserve_viewer("node").unwrap();
    let viewer_id = slot.id.clone();
    let (sender, _rx) = mpsc::channel(1);
    slot.activate(Session::new(
        sample_session(viewer_id.clone()),
        Some(sender),
        oneshot::channel().0,
    ))
    .unwrap();
    assert!(state.lock().unwrap().host_session().is_none());
    assert!(state.disconnect_host().unwrap().is_none());
    assert!(state.info(&viewer_id).unwrap().is_some());
}

#[test]
fn legacy_prefs_preserve_user_choices_and_validate_v03_values() {
    let mut prefs: UiPreferencesDto = serde_json::from_value(serde_json::json!({
        "theme":"dark", "closeToTray":false,"defaultQuality":QualityProfile::Auto,
        "showRemoteBanner":true
    }))
    .unwrap();
    assert_eq!(prefs.theme, "dark");
    assert!(!prefs.close_to_tray && !prefs.show_remote_banner);
    assert_eq!(prefs.language, "system");
    assert!(prefs.clipboard_auto_sync && prefs.share_clipboard_to_viewer);
    assert!(prefs.allow_uac_control);
    assert!(prefs.hidden_toolbar_items.is_empty() && prefs.peer_connect_presets.is_empty());
    assert!(prefs.hidden_peer_ids.is_empty());
    prefs.hidden_toolbar_items = [
        "sas",
        "split",
        "sas",
        "disconnect",
        "edit",
        "move",
        "actions",
        "unknown",
    ]
    .map(str::to_owned)
    .to_vec();
    prefs.validate().unwrap();
    assert_eq!(
        prefs.hidden_toolbar_items,
        ["sas", "split", "move", "actions"]
    );
    for lang in ["system", "ko", "en", "zh", "ja"] {
        prefs.language = lang.into();
        prefs.validate().unwrap();
    }
    prefs.language = "invalid".into();
    assert!(prefs.validate().is_err());
    prefs.language = "ko".into();
    prefs.peer_connect_presets = (0..64).map(|i| (i.to_string(), "split".into())).collect();
    prefs.validate().unwrap();
    prefs
        .peer_connect_presets
        .insert("64".into(), "last".into());
    assert!(prefs.validate().is_err());
    prefs.peer_connect_presets.remove("64");
    prefs.peer_connect_presets.insert("0".into(), "bad".into());
    assert!(prefs.validate().is_err());
}

#[test]
fn popup_remains_available_with_a_pin() {
    let state = enabled();
    let cfg = state.lock().unwrap().config();
    assert!(cfg.require_approval_popup);
    assert_eq!(cfg.auth_modes, [AuthMode::HostApprovalPopup]);
    let g = state.begin_pin(true).unwrap();
    let cfg = state
        .lock()
        .unwrap()
        .commit_pin(g, scope(), credential(1))
        .unwrap();
    assert!(!cfg.require_approval_popup);
    assert_eq!(
        cfg.auth_modes,
        [AuthMode::HostApprovalPopup, AuthMode::UnattendedPin]
    );
}

#[test]
fn legacy_preferences_cannot_enable_a_popup() {
    let mut value = serde_json::to_value(UiPreferencesDto::default()).unwrap();
    assert_eq!(value["showRemoteBanner"], false);
    value["showRemoteBanner"] = true.into();
    let prefs: UiPreferencesDto = serde_json::from_value(value).unwrap();
    assert!(!prefs.show_remote_banner);
}

#[tokio::test]
async fn view_only_changes_reach_the_capture_loop() {
    let (mut tx, mut rx) = tokio::io::duplex(4096);
    let (ctl, mut changes) = mpsc::channel(2);
    let held = Arc::new(AtomicUsize::new(1));
    let input = HostSessionGuard::new(HeldKey(held.clone()));
    for view_only in [true, false] {
        transport::write(
            &mut tx,
            WireMessage::SessionControl(ControlCommand::SetViewOnly { view_only }),
        )
        .await
        .unwrap();
    }
    transport::write(
        &mut tx,
        WireMessage::SessionControl(ControlCommand::Disconnect {
            reason: "test".into(),
        }),
    )
    .await
    .unwrap();
    crate::host::read_controls(&mut rx, &sample_session("id".into()), ctl, input, || true)
        .await
        .unwrap();
    for view_only in [true, false] {
        assert_eq!(
            changes.try_recv().unwrap(),
            ControlCommand::SetViewOnly { view_only }
        );
    }
    assert_eq!(held.load(Ordering::SeqCst), 0);
}

fn viewer_with_monitors(
    state: &AppState,
    peer_id: &str,
    open: &[u32],
) -> (String, mpsc::Receiver<WireMessage>) {
    let pending = state.reserve_viewer(peer_id).unwrap();
    let id = pending.id.clone();
    let mut info = sample_session(id.clone());
    info.peer_id = peer_id.into();
    info.capabilities = transport::extensions();
    info.monitors = (0..5)
        .map(|mid| MonitorInfo {
            id: mid,
            is_primary: mid == 0,
            ..info.monitors[0].clone()
        })
        .collect();
    info.active_monitor_id = open[0];
    info.open_monitor_ids = open.to_vec();
    let (tx, rx) = mpsc::channel(16);
    let mut session = Session::new(info, Some(tx), oneshot::channel().0);
    session.apply_subscription(open.to_vec()).unwrap();
    for &mid in open {
        let label = session.allocate_window().unwrap();
        session.window_monitors.insert(label, vec![mid]);
    }
    pending.activate(session).unwrap();
    (id, rx)
}

#[test]
fn incoming_and_four_peer_reservations_are_independent() {
    let state = enabled();
    let host = state.reserve().unwrap();
    let host_id = host.id.clone();
    host.activate_host(
        Session::new(sample_session(host_id.clone()), None, oneshot::channel().0),
        1,
        None,
    )
    .unwrap();
    assert!(state.reserve().is_err());
    let (a, _) = viewer_with_monitors(&state, "a", &[0]);
    assert!(state.reserve_viewer("a").is_err());
    let attempts: Vec<_> = ["b", "c", "d"]
        .into_iter()
        .map(|p| state.reserve_viewer(p).unwrap())
        .collect();
    assert!(state.reserve_viewer("e").is_err());
    drop(attempts);
    for peer in ["b", "c", "d"] {
        viewer_with_monitors(&state, peer, &[0]);
    }
    assert_eq!(state.lock().unwrap().viewers.len(), 4);
    assert!(state.reserve_viewer("e").is_err());
    assert_eq!(
        state.disconnect_host().unwrap().unwrap().session_id,
        host_id
    );
    assert!(state.info(&a).unwrap().is_some());
    state.disconnect(Some(&a)).unwrap();
    assert!(state.reserve_viewer("e").is_ok());
    state.shutdown_all_sessions();
    assert!(state.lock().unwrap().viewers.is_empty());
    assert!(state.reserve_viewer("new").is_err());
}

#[test]
fn monitor_and_global_limits_are_checked_before_mutation() {
    let state = AppState::default();
    let (a, _) = viewer_with_monitors(&state, "a", &[0, 1, 2, 3]);
    let (b, _) = viewer_with_monitors(&state, "b", &[0, 1]);
    let inner = state.lock().unwrap();
    assert!(inner
        .validate_windows(&a, &inner.viewer(&a).unwrap().window_monitors)
        .is_ok());
    let mut windows = inner.viewer(&b).unwrap().window_monitors.clone();
    windows.insert(viewer_label(&b, 2), vec![2]);
    assert!(inner.validate_windows(&b, &windows).is_err());
    windows.remove(&viewer_label(&b, 2));
    windows.insert(viewer_label(&b, 1), vec![1, 2, 3]);
    assert!(inner.validate_windows(&b, &windows).is_ok());
    windows.insert(viewer_label(&b, 1), vec![0, 2]);
    assert!(inner.validate_windows(&b, &windows).is_err());
    for ids in [&[][..], &[0, 0], &[99], &[0, 1, 2, 3, 4]] {
        assert!(inner.viewer(&a).unwrap().validate_ids(ids).is_err());
    }
    assert_eq!(inner.check_viewer(&viewer_label(&a, 0), &a), Ok(vec![0]));
    assert!(inner.check_viewer(&viewer_label(&b, 0), &a).is_err());
    assert!(inner.check_viewer(&viewer_label(&a, 4), &a).is_err());
}

#[test]
fn destroying_a_window_only_ends_the_last_subscription() {
    let state = AppState::default();
    let (id, _) = viewer_with_monitors(&state, "a", &[0, 1]);
    let (other, _) = viewer_with_monitors(&state, "b", &[0]);
    for mid in [0, 1] {
        let info = state
            .lock()
            .unwrap()
            .detach(&id, &viewer_label(&id, mid))
            .unwrap();
        assert!(state
            .lock()
            .unwrap()
            .detach(&id, &viewer_label(&id, mid))
            .is_none());
        if info.open_monitor_ids.is_empty() {
            state.disconnect(Some(&id)).unwrap();
        }
        assert_eq!(state.info(&id).unwrap().is_some(), mid == 0);
        assert!(state.info(&other).unwrap().is_some());
    }
}

#[test]
fn split_windows_isolate_poll_input_and_delayed_close() {
    let state = AppState::default();
    let (id, _rx) = viewer_with_monitors(&state, "a", &[0, 1, 2]);
    let split = viewer_label(&id, 0);
    let retired = viewer_label(&id, 1);
    let other = viewer_label(&id, 2);
    {
        let mut inner = state.lock().unwrap();
        let windows = WindowMonitors::from([(split.clone(), vec![1, 0]), (other.clone(), vec![2])]);
        let ids = inner.validate_windows(&id, &windows).unwrap();
        let s = inner.session(&id).unwrap();
        s.install_windows(windows, ids);
        assert_eq!(s.owner(1), Some(split.as_str()));
        assert_eq!(s.allocate_window().unwrap(), viewer_label(&id, 3));
        assert!(s.queue_frame(1, 1, true, vec![7]).unwrap());
        assert!(inner.detach(&id, &retired).is_none());
    }
    assert!(state.poll(&split, &id, None).is_err());
    assert!(state.poll(&other, &id, Some(1)).is_err());
    assert!(state.poll(&retired, &id, Some(1)).is_err());
    assert_eq!(state.poll(&split, &id, Some(1)).unwrap(), [7]);
    let mouse = |monitor_id| InputEvent::MouseMove {
        monitor_id,
        norm_x: 0.5,
        norm_y: 0.5,
    };
    assert!(state.viewer_input(&split, &id, mouse(0)).unwrap());
    assert!(state.viewer_input(&split, &id, mouse(1)).unwrap());
    assert!(state.viewer_input(&split, &id, mouse(2)).is_err());
    assert!(state.viewer_input(&other, &id, mouse(2)).unwrap());
    assert!(!state
        .viewer_input(&split, &id, InputEvent::ReleaseAllKeys)
        .unwrap());
    let mut inner = state.lock().unwrap();
    assert_eq!(inner.detach(&id, &split).unwrap().open_monitor_ids, [2]);
    assert_eq!(inner.check_viewer(&other, &id).unwrap(), [2]);
}

#[test]
fn positioned_input_keeps_order_and_checks_ownership_before_both_events() {
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "a", &[0, 1]);
    let label = viewer_label(&id, 0);
    let motion = |monitor_id, norm_x| InputEvent::MouseMove {
        monitor_id,
        norm_x,
        norm_y: 0.5,
    };
    let wheel = InputEvent::MouseWheel {
        delta_x: 0,
        delta_y: -240,
    };
    let pair = |first, second| state.viewer_input_with(&label, &id, first, Some(second));
    assert!(pair(motion(1, 0.1), wheel.clone()).is_err());
    assert!(pair(motion(0, f32::NAN), wheel.clone()).is_err());
    assert!(pair(motion(0, 1.1), wheel.clone()).is_err());
    assert!(pair(motion(0, 0.1), InputEvent::ReleaseAllKeys).is_err());
    assert!(pair(wheel.clone(), wheel.clone()).is_err());
    assert!(rx.try_recv().is_err());
    assert!(pair(motion(0, 0.1), wheel.clone()).unwrap());
    for expected in [motion(0, 0.1), wheel.clone()] {
        assert!(matches!(rx.try_recv(), Ok(WireMessage::Input(e)) if e == expected));
    }
    assert!(rx.try_recv().is_err());
    assert!(state.viewer_input(&label, &id, motion(0, 0.2)).unwrap());
    assert!(pair(motion(0, 0.3), wheel.clone()).unwrap());
    {
        let mut inner = state.lock().unwrap();
        let s = inner.session(&id).unwrap();
        assert!(s.motion.take().is_none());
        for _ in 0..13 {
            s.send(WireMessage::Ping { timestamp_ms: 1 }).unwrap();
        }
    }
    assert_eq!(rx.capacity(), 1);
    assert!(pair(motion(0, 0.3), wheel).is_err());
    assert_eq!(rx.capacity(), 1);
}

#[test]
fn independent_monitors_do_not_share_recovery_throttle_or_clipboard_gates() {
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "a", &[0, 1]);
    let (other, _rx) = viewer_with_monitors(&state, "b", &[0]);
    let mut inner = state.lock().unwrap();
    let other_gate = inner.viewer(&other).unwrap().clipboard_gate.clone();
    let s = inner.session(&id).unwrap();
    let _held = other_gate.try_lock().unwrap();
    assert!(s.clipboard_gate.try_lock().is_ok());
    for mid in [0, 1, 0, 1] {
        assert!(!s.queue_frame(mid, 2, false, vec![1]).unwrap());
    }
    for _ in 0..2 {
        assert!(matches!(
            rx.try_recv(),
            Ok(WireMessage::SessionControl(ControlCommand::RequestKeyframe))
        ));
    }
    assert!(rx.try_recv().is_err());
}

#[test]
fn polling_defers_when_session_state_is_busy_and_rechecks_ownership() {
    let state = AppState::default();
    let (id, _rx) = viewer_with_monitors(&state, "a", &[0]);
    let label = viewer_label(&id, 0);
    {
        let mut inner = state.lock().unwrap();
        inner
            .session(&id)
            .unwrap()
            .queue_frame(0, 1, true, vec![7])
            .unwrap();
        assert!(state.try_poll(&label, &id, None).is_none());
    }
    assert!(state.try_poll("another", &id, None).unwrap().is_err());
    assert_eq!(state.try_poll(&label, &id, None).unwrap().unwrap(), [7]);
}

#[test]
fn frame_delay_uses_nearest_rank_and_resets_after_five_seconds() {
    let mut samples: Vec<_> = (1..=100).rev().collect();
    assert_eq!(latency_percentiles(&mut samples), [50, 95, 99]);
    let mut queue = FrameQueue {
        since: Instant::now() - Duration::from_secs(5),
        ..Default::default()
    };
    queue.pending.push_back(QueuedFrame {
        received: Instant::now(),
        data: vec![42],
    });
    assert_eq!(queue.pop(0), [42]);
    assert_eq!(queue.count, 0);
}

#[test]
fn pending_deltas_and_keyframe_recovery_are_monitor_local() {
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "a", &[0, 1]);
    let mut inner = state.lock().unwrap();
    let session = inner.session(&id).unwrap();
    for mid in [0, 1] {
        assert!(session.queue_frame(mid, 1, true, vec![mid as u8]).unwrap());
        assert!(session.queue_frame(mid, 2, false, vec![8]).unwrap());
    }
    for seq in 3..=10 {
        assert_eq!(
            session.queue_frame(1, seq, false, vec![9]).unwrap(),
            seq < 10
        );
    }
    assert!(matches!(
        rx.try_recv(),
        Ok(WireMessage::SessionControl(ControlCommand::RequestKeyframe))
    ));
    assert!(session.poll(1).is_empty());
    assert_eq!(session.poll(0), vec![0]);
    assert_eq!(session.poll(0), vec![8]);
    assert!(session.queue_frame(1, 11, true, vec![6]).unwrap());
    assert_eq!(session.poll(1), vec![6]);
}
#[test]
fn reconnect_clears_streams_senders_and_pending_changes_but_keeps_windows() {
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "peer", &[0, 1]);
    let label = viewer_label(&id, 0);
    let (reply, mut ack) = oneshot::channel();
    let (tx, mut frames) = crate::clipboard::channel();
    {
        let mut inner = state.lock().unwrap();
        let s = inner.session(&id).unwrap();
        s.change = Some(reply);
        s.clipboard = Some(tx);
        s.queue_frame(0, 1, true, vec![1]).unwrap();
        s.suspend_viewer(1);
        assert_eq!(s.info.state, "reconnecting");
        assert!(s.last_request.is_empty() && s.streams.is_empty() && s.subscribed.is_empty());
        assert_eq!(s.info.open_monitor_ids, [0, 1]);
        assert_eq!(s.owner(0), Some(label.as_str()));
    }
    assert!(ack.try_recv().unwrap().is_err());
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected)
    ));
    assert!(matches!(
        frames.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected)
    ));
    assert!(!state
        .viewer_input(
            &label,
            &id,
            InputEvent::MouseWheel {
                delta_x: 1,
                delta_y: 0
            }
        )
        .unwrap());
    assert!(!state.clipboard(&id, "no".into()).unwrap());
    assert!(state.control(&id, ControlCommand::RequestKeyframe).is_err());
    state
        .lock()
        .unwrap()
        .session(&id)
        .unwrap()
        .suspend_viewer(0);
    assert_eq!(state.info(&id).unwrap().unwrap().state, "disconnected");
    let (_, windows) = state.disconnect(Some(&id)).unwrap().unwrap();
    assert_eq!(windows.len(), 2);
}

#[test]
fn escaped_clipboard_text_is_rejected_before_queueing() {
    let state = AppState::default();
    let (id, mut control) = viewer_with_monitors(&state, "peer", &[0]);
    let (tx, mut rx) = crate::clipboard::channel();
    {
        let mut inner = state.lock().unwrap();
        inner.active_viewer = Some(id.clone());
        let s = inner.session(&id).unwrap();
        s.clipboard = Some(tx);
        s.info.capabilities.clear();
    }
    for c in ["\n", "\""] {
        assert!(!state.clipboard(&id, c.repeat(1024 * 1024)).unwrap());
    }
    assert!(rx.try_recv().is_err());
    assert!(state.clipboard(&id, "next".into()).unwrap());
    assert!(rx.try_recv().is_ok());
    assert!(control.try_recv().is_err());
    state
        .lock()
        .unwrap()
        .session(&id)
        .unwrap()
        .clipboard_auto_sync = Some(false);
    assert!(!state.clipboard(&id, "disabled".into()).unwrap());
    assert!(rx.try_recv().is_err());
}

#[test]
fn saturated_shift_down_cannot_be_followed_by_a_bare_slash() {
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "peer", &[0]);
    let label = viewer_label(&id, 0);
    for _ in 0..16 {
        state
            .lock()
            .unwrap()
            .session(&id)
            .unwrap()
            .send(WireMessage::Ping { timestamp_ms: 1 })
            .unwrap();
    }
    let down = |scancode| InputEvent::Key {
        scancode,
        extended: false,
        pressed: true,
        virtual_key: None,
    };
    assert!(state.viewer_input(&label, &id, down(0x2a)).is_err());
    while rx.try_recv().is_ok() {}
    assert!(state.viewer_input(&label, &id, down(0x35)).is_err());
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn both_shift_slash_sequences_reach_the_host_in_fifo_order() {
    struct Recorder(Arc<Mutex<Vec<InputEvent>>>);
    impl InputInjector for Recorder {
        fn inject(
            &mut self,
            event: &InputEvent,
            _: &[MonitorInfo],
            _: &VirtualDesktopBounds,
        ) -> Result<(), InputError> {
            self.0.lock().unwrap().push(event.clone());
            Ok(())
        }
        fn release_all_stuck_keys(&mut self) -> Result<usize, InputError> {
            self.0.lock().unwrap().push(InputEvent::ReleaseAllKeys);
            Ok(0)
        }
    }
    let state = AppState::default();
    let (id, rx) = viewer_with_monitors(&state, "peer", &[0]);
    let label = viewer_label(&id, 0);
    let mut expected = Vec::new();
    for shift in [0x2a, 0x36] {
        for (scancode, pressed) in [(shift, true), (0x35, true), (0x35, false), (shift, false)] {
            let key = InputEvent::Key {
                scancode,
                extended: false,
                pressed,
                virtual_key: None,
            };
            assert!(state.viewer_input(&label, &id, key.clone()).unwrap());
            expected.push(key);
        }
    }
    state
        .lock()
        .unwrap()
        .session(&id)
        .unwrap()
        .send(WireMessage::SessionControl(ControlCommand::Disconnect {
            reason: "test".into(),
        }))
        .unwrap();
    let (_clip, frames) = crate::clipboard::channel();
    let (mut writer, mut reader) = tokio::io::duplex(1024);
    let motion = state.lock().unwrap().session(&id).unwrap().motion.clone();
    let sent = tokio::spawn(async move {
        transport::viewer_write(rx, motion, frames, &mut writer, |_| false).await
    });
    let (ctl, _commands) = mpsc::channel(1);
    let events = Arc::new(Mutex::new(Vec::new()));
    let input = HostSessionGuard::new(Recorder(events.clone()));
    crate::host::read_controls(&mut reader, &sample_session(id), ctl, input, || true)
        .await
        .unwrap();
    sent.abort();
    // HostSessionGuard releases once at teardown, never between these keys.
    expected.push(InputEvent::ReleaseAllKeys);
    assert_eq!(*events.lock().unwrap(), expected);
}

#[tokio::test]
async fn motion_flood_preserves_releases_modifiers_and_only_the_latest_position() {
    use tailnet_desk_protocol::decode_wire_message;
    let state = AppState::default();
    let (id, rx) = viewer_with_monitors(&state, "peer", &[0]);
    let label = viewer_label(&id, 0);
    let motion = state.lock().unwrap().session(&id).unwrap().motion.clone();
    let point = |i: u32| InputEvent::MouseMove {
        monitor_id: 0,
        norm_x: i as f32 / 500.0,
        norm_y: 0.5,
    };
    for i in 1..=500 {
        assert!(state.viewer_input(&label, &id, point(i)).unwrap());
    }
    assert_eq!(rx.capacity(), rx.max_capacity());
    let important = [
        InputEvent::Key {
            scancode: 0x2a,
            pressed: true,
            extended: false,
            virtual_key: None,
        },
        InputEvent::Key {
            scancode: 0x35,
            pressed: false,
            extended: false,
            virtual_key: None,
        },
        InputEvent::Key {
            scancode: 0x2a,
            pressed: false,
            extended: false,
            virtual_key: None,
        },
    ];
    for event in &important {
        assert!(state.viewer_input(&label, &id, event.clone()).unwrap());
    }
    let (_clip, frames) = crate::clipboard::channel();
    let (mut writer, mut reader) = tokio::io::duplex(4096);
    let task = tokio::spawn(async move {
        transport::viewer_write(rx, motion, frames, &mut writer, |_| false).await
    });
    let read = async {
        for expected in important
            .into_iter()
            .chain([point(500), InputEvent::ReleaseAllKeys])
        {
            if expected == InputEvent::ReleaseAllKeys {
                assert!(state.viewer_input(&label, &id, expected.clone()).unwrap());
            }
            loop {
                let bytes = transport::packet(&mut reader, 2048).await.unwrap();
                let message = decode_wire_message(&bytes).unwrap().0;
                if !matches!(message, WireMessage::Ping { .. }) {
                    assert_eq!(message, WireMessage::Input(expected));
                    break;
                }
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(2), read)
        .await
        .unwrap();
    assert_eq!(
        state.lock().unwrap().viewer(&id).unwrap().info.state,
        "connected"
    );
    task.abort();
}

#[test]
fn drag_ends_at_the_last_point_and_button_up_survives_one_remaining_slot() {
    use tailnet_desk_protocol::MouseButtonKind;
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "peer", &[0]);
    let label = viewer_label(&id, 0);
    let point = |norm_x| InputEvent::MouseMove {
        monitor_id: 0,
        norm_x,
        norm_y: 0.5,
    };
    let button = |pressed| InputEvent::MouseButton {
        button: MouseButtonKind::Left,
        pressed,
    };
    assert!(state
        .viewer_input_with(&label, &id, point(0.1), Some(button(true)))
        .unwrap());
    for i in 1..=500 {
        assert!(state
            .viewer_input(&label, &id, point(i as f32 / 500.0))
            .unwrap());
    }
    assert!(state.viewer_input(&label, &id, button(false)).unwrap());
    for event in [point(0.1), button(true), point(1.0), button(false)] {
        assert_eq!(rx.try_recv().unwrap(), WireMessage::Input(event));
    }
    let mut inner = state.lock().unwrap();
    let s = inner.session(&id).unwrap();
    assert!(s.motion.take().is_none());
    let (tx, mut single) = mpsc::channel(1);
    s.sender = Some(tx);
    s.send_input(point(0.4)).unwrap();
    s.send_input(button(false)).unwrap();
    assert_eq!(
        single.try_recv().unwrap(),
        WireMessage::Input(button(false))
    );
    assert!(s.motion.take().is_none());
}

#[test]
fn release_all_clears_motion_before_waking_the_writer() {
    use std::task::{Context, Wake, Waker};

    struct Writer(Arc<PointerMotion>, AtomicBool);
    impl Wake for Writer {
        fn wake(self: Arc<Self>) {
            // Observe the slot synchronously at publication, before send_input returns.
            assert!(self.0.take().is_none());
            self.1.store(true, Ordering::SeqCst);
        }
    }

    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "peer", &[0]);
    let label = viewer_label(&id, 0);
    let mut inner = state.lock().unwrap();
    let s = inner.session(&id).unwrap();
    s.input_owner = Some(label.clone());
    s.send_input(InputEvent::MouseMove {
        monitor_id: 0,
        norm_x: 0.2,
        norm_y: 0.5,
    })
    .unwrap();
    let writer = Arc::new(Writer(s.motion.clone(), AtomicBool::new(false)));
    let waker = Waker::from(writer.clone());
    assert!(rx.poll_recv(&mut Context::from_waker(&waker)).is_pending());
    assert!(s.release_owner(&label).unwrap());
    assert!(writer.1.load(Ordering::SeqCst));
    assert!(s.input_owner.is_none());
    assert_eq!(
        rx.try_recv().unwrap(),
        WireMessage::Input(InputEvent::ReleaseAllKeys)
    );
}

#[test]
fn failed_recovery_request_preserves_state_owner_and_motion() {
    let state = AppState::default();
    let (id, _rx) = viewer_with_monitors(&state, "peer", &[0]);
    let label = viewer_label(&id, 0);
    let point = InputEvent::MouseMove {
        monitor_id: 0,
        norm_x: 0.3,
        norm_y: 0.4,
    };
    assert!(state.viewer_input(&label, &id, point.clone()).unwrap());
    let mut inner = state.lock().unwrap();
    let s = inner.session(&id).unwrap();
    let (request, receiver) = oneshot::channel();
    drop(receiver);
    s.request_reconnect = Some(request);
    assert!(!s.request_recovery());
    assert_eq!(s.info.state, "connected");
    assert_eq!(s.input_owner.as_deref(), Some(label.as_str()));
    assert_eq!(s.motion.take(), Some(point));
}

#[test]
fn standalone_pointer_actions_cannot_overtake_motion_or_use_one_slot() {
    use tailnet_desk_protocol::MouseButtonKind;
    for action in [
        InputEvent::MouseButton {
            button: MouseButtonKind::Left,
            pressed: true,
        },
        InputEvent::MouseWheel {
            delta_x: 0,
            delta_y: 120,
        },
    ] {
        let state = AppState::default();
        let (id, mut rx) = viewer_with_monitors(&state, "peer", &[0]);
        let label = viewer_label(&id, 0);
        let point = InputEvent::MouseMove {
            monitor_id: 0,
            norm_x: 0.3,
            norm_y: 0.4,
        };
        assert!(state.viewer_input(&label, &id, point.clone()).unwrap());
        let ping = WireMessage::Ping { timestamp_ms: 1 };
        let tx = state
            .lock()
            .unwrap()
            .session(&id)
            .unwrap()
            .sender
            .clone()
            .unwrap();
        while tx.capacity() > 1 {
            tx.try_send(ping.clone()).unwrap();
        }
        assert!(state.viewer_input(&label, &id, action.clone()).is_err());
        assert_eq!(tx.capacity(), 1);
        while let Ok(msg) = rx.try_recv() {
            assert_eq!(msg, ping);
        }
        assert!(state.viewer_input(&label, &id, action.clone()).unwrap());
        for event in [point, action] {
            assert_eq!(rx.try_recv().unwrap(), WireMessage::Input(event));
        }
        assert!(state
            .lock()
            .unwrap()
            .session(&id)
            .unwrap()
            .motion
            .take()
            .is_none());
    }
}

#[test]
fn saturated_release_requests_reconnect_without_signalling_user_stop() {
    let state = AppState::default();
    let (id, _rx) = viewer_with_monitors(&state, "a", &[0]);
    let label = viewer_label(&id, 0);
    let (tx, full) = mpsc::channel(1);
    let (request, mut requested) = oneshot::channel();
    let (stop, mut stopped) = oneshot::channel();
    {
        let mut inner = state.lock().unwrap();
        let s = inner.session(&id).unwrap();
        s.sender = Some(tx);
        s.stop = Some(stop);
        s.request_reconnect = Some(request);
    }
    let key = |pressed| InputEvent::Key {
        scancode: 29,
        extended: false,
        pressed,
        virtual_key: None,
    };
    assert!(state.viewer_input(&label, &id, key(true)).unwrap());
    assert!(state.viewer_input("fake", &id, key(false)).is_err());
    assert!(matches!(
        stopped.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(state.viewer_input(&label, &id, key(false)).is_err());
    assert!(matches!(
        stopped.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    requested.try_recv().unwrap();
    let mut inner = state.lock().unwrap();
    let s = inner.session(&id).unwrap();
    assert_eq!(s.info.state, "reconnecting");
    assert!(!full.is_closed());
    assert!(s.window_monitors.contains_key(&label));
    s.suspend_viewer(1);
    assert!(full.is_closed());
}

#[test]
fn stale_window_release_cannot_disarm_the_new_input_owner() {
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "peer", &[0, 1]);
    let old = viewer_label(&id, 0);
    let new = viewer_label(&id, 1);
    let event = InputEvent::MouseMove {
        monitor_id: 1,
        norm_x: 0.2,
        norm_y: 0.1,
    };
    assert!(state.viewer_input(&old, &id, event.clone()).is_err());
    assert!(state.viewer_input(&new, &id, event).unwrap());
    assert!(!state
        .viewer_input(
            &old,
            &id,
            InputEvent::MouseWheel {
                delta_x: 0,
                delta_y: 120
            }
        )
        .unwrap());
    assert!(!state
        .viewer_input(&old, &id, InputEvent::ReleaseAllKeys)
        .unwrap());
    assert!(state
        .viewer_input(&new, &id, InputEvent::ReleaseAllKeys)
        .unwrap());
    assert!(state
        .lock()
        .unwrap()
        .session(&id)
        .unwrap()
        .motion
        .take()
        .is_none());
    assert_eq!(
        rx.try_recv().unwrap(),
        WireMessage::Input(InputEvent::ReleaseAllKeys)
    );
    assert!(rx.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn saturated_writer_retries_recovery_even_without_new_frames() {
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "peer", &[0]);
    {
        let mut inner = state.lock().unwrap();
        let s = inner.session(&id).unwrap();
        for _ in 0..16 {
            s.send(WireMessage::Ping { timestamp_ms: 1 }).unwrap();
        }
        assert!(!s.queue_frame(0, 2, false, vec![1]).unwrap());
        while rx.try_recv().is_ok() {}
        s.retry_keyframe();
        s.retry_keyframe();
    }
    assert_eq!(
        rx.try_recv().unwrap(),
        WireMessage::SessionControl(ControlCommand::RequestKeyframe)
    );
    assert!(rx.try_recv().is_err());
    tokio::time::advance(Duration::from_millis(500)).await;
    state.lock().unwrap().session(&id).unwrap().retry_keyframe();
    assert!(rx.try_recv().is_ok());
}

#[test]
fn legacy_preferences_default_to_opt_in_and_restrict_paths_and_aliases() {
    let mut prefs: UiPreferencesDto =
        serde_json::from_str(r#"{"theme":"system","closeToTray":true,"defaultQuality":"auto"}"#)
            .unwrap();
    assert!(!prefs.toolbar_click_only && prefs.magnetic_snap && !prefs.auto_create_vdd_on_headless);
    assert!(!prefs.auto_start_with_windows);
    assert!(!prefs.allow_host_curtain);
    assert!(!prefs.allow_remote_vdd_control && !prefs.cleanup_temp_vdd_on_disconnect);
    assert_eq!(prefs.file_receive_dir, None);
    prefs.hidden_toolbar_items = vec!["magnet".into(), "fileList".into(), "fileList".into()];
    prefs.peer_aliases.insert("pc".into(), "  office  ".into());
    prefs.validate().unwrap();
    assert_eq!(prefs.hidden_toolbar_items, ["magnet", "fileList"]);
    assert_eq!(prefs.peer_aliases["pc"], "office");
    for value in ["".to_string(), "a\nb".into(), "x".repeat(49)] {
        prefs.peer_aliases.insert("pc".into(), value);
        assert!(prefs.validate().is_err());
    }
    prefs.peer_aliases = (0..65).map(|n| (n.to_string(), "x".into())).collect();
    assert!(prefs.validate().is_err());
    prefs.peer_aliases.clear();
    prefs.file_receive_dir = Some(r"C:\private".into());
    let state = AppState::default();
    let mut s = state.lock().unwrap();
    s.prefs = prefs;
    assert!(s.window_preferences("main").file_receive_dir.is_some());
    assert!(s.window_preferences("viewer-x").file_receive_dir.is_none());
}

#[test]
fn toolbar_click_only_requires_a_registered_viewer_or_main_and_updates_all_windows() {
    let state = AppState::default();
    let (id, _rx) = viewer_with_monitors(&state, "peer", &[0, 1]);
    let mut inner = state.lock().unwrap();
    assert!(!inner.prefs.toolbar_click_only);
    let enable = |p: &mut UiPreferencesDto| p.toolbar_click_only = true;
    assert!(inner
        .viewer_preference_update(&viewer_label(&id, 2), enable)
        .is_err());
    assert!(inner.viewer_preference_update("other", enable).is_err());
    let prefs = inner
        .viewer_preference_update(&viewer_label(&id, 0), enable)
        .unwrap();
    assert!(inner.commit_preferences(&prefs).toolbar_click_only);
    assert!(inner.window_preferences("main").toolbar_click_only);
    assert!(
        inner
            .window_preferences(&viewer_label(&id, 1))
            .toolbar_click_only
    );
    let prefs = inner
        .viewer_preference_update("main", |p| p.toolbar_click_only = false)
        .unwrap();
    assert!(!inner.commit_preferences(&prefs).toolbar_click_only);
    assert!(
        !inner
            .window_preferences(&viewer_label(&id, 0))
            .toolbar_click_only
    );
}

#[test]
fn global_preferences_do_not_broadcast_split_viewer_overrides_or_private_paths() {
    let state = AppState::default();
    let (a, _a_rx) = viewer_with_monitors(&state, "peer-a", &[0, 1]);
    let (b, _b_rx) = viewer_with_monitors(&state, "peer-b", &[0]);
    let mut inner = state.lock().unwrap();
    inner.session(&a).unwrap().clipboard_auto_sync = Some(false);
    let mut prefs = inner.prefs.clone();
    prefs.file_receive_dir = Some(r"C:\private".into());
    prefs.theme = "dark".into();
    let public = inner.commit_preferences(&prefs);
    assert!(public.clipboard_auto_sync);
    assert_eq!(public.file_receive_dir, None);
    assert_eq!(
        inner.window_preferences("main").file_receive_dir,
        prefs.file_receive_dir
    );
    for index in [0, 1] {
        let view = inner.window_preferences(&viewer_label(&a, index));
        assert!(!view.clipboard_auto_sync);
        assert_eq!(view.theme, "dark");
    }
    assert!(
        inner
            .window_preferences(&viewer_label(&b, 0))
            .clipboard_auto_sync
    );
    prefs.clipboard_auto_sync = false;
    assert!(!inner.commit_preferences(&prefs).clipboard_auto_sync);
    assert!(
        !inner
            .window_preferences(&viewer_label(&b, 0))
            .clipboard_auto_sync
    );
    prefs.clipboard_auto_sync = true;
    assert!(inner.commit_preferences(&prefs).clipboard_auto_sync);
    assert!(
        !inner
            .window_preferences(&viewer_label(&b, 0))
            .clipboard_auto_sync
    );
}

#[test]
fn windows_start_and_headless_display_are_independent_opt_ins() {
    let mut value = serde_json::to_value(UiPreferencesDto::default()).unwrap();
    assert_eq!(value["autoStartWithWindows"], false);
    assert_eq!(value["autoCreateVddOnHeadless"], false);
    value["autoStartWithWindows"] = true.into();
    value["autoCreateVddOnHeadless"] = true.into();
    let prefs: UiPreferencesDto = serde_json::from_value(value).unwrap();
    assert!(prefs.auto_start_with_windows && prefs.auto_create_vdd_on_headless);
}

#[tokio::test]
async fn cancellation_releases_only_the_original_reservation() {
    let state = AppState::default();
    let mut stale = state.reserve_viewer("a").unwrap();
    assert!(state.cancel_connect("a"));
    stale.cancelled.take().unwrap().await.unwrap();
    assert!(!state.cancel_connect("a"));
    let next = state.reserve_viewer("a").unwrap();
    drop(stale);
    assert!(state.reserve_viewer("a").is_err());
    drop(next);
    assert!(state.reserve_viewer("a").is_ok());
}

#[test]
fn winlogon_requires_explicit_viewer_permission_and_respects_view_only() {
    let (stop, _) = oneshot::channel();
    let mut s = Session::new(sample_session("a".into()), None, stop);
    let reader = s.desktop_held.clone();
    s.info.active_desktop = DesktopKind::Winlogon;
    assert!(!s.allows_input());
    s.viewer_desktop(DesktopKind::Winlogon, true, false);
    assert!(s.allows_input() && !s.desktop_held.get());
    assert_eq!(s.info.display_state, "ready");
    s.info.view_only = true;
    assert!(!s.allows_input());
    s.info.view_only = false;
    for d in [DesktopKind::Default, DesktopKind::Winlogon] {
        s.viewer_desktop(d, false, false);
        assert!(reader.get() && s.desktop_held.get() && !s.allows_input());
        assert_eq!(s.info.display_state, "desktopHeld");
    }
    s.viewer_desktop(DesktopKind::Winlogon, true, true);
    assert!(!s.allows_input());
    s.viewer_desktop(DesktopKind::Default, true, false);
    assert!(!reader.get() && s.allows_input() && !s.winlogon_control);
}

#[test]
fn headless_and_protected_sessions_cannot_inject_or_reuse_frames() {
    let (stop, _) = oneshot::channel();
    let mut s = Session::new(sample_session("a".into()), None, stop);
    assert!(s.allows_input());
    s.queue_frame(7, 1, true, vec![1]).unwrap();
    s.reset_display();
    s.desktop_held.set(true);
    assert!(s.poll(7).is_empty());
    assert!(!s.allows_input());
    s.desktop_held.set(false);
    s.info.uipi_blocked = true;
    assert!(!s.allows_input());
    s.info.uipi_blocked = false;
    s.info.display_state = "waitingDisplay".into();
    assert!(!s.allows_input());
    let mut offered = transport::extensions();
    assert_eq!(offered.len(), 8);
    offered.retain(|e| e != tailnet_desk_protocol::EXT_DESKTOP_STATE);
    assert!(!transport::negotiated_extensions(&offered)
        .iter()
        .any(|e| e == tailnet_desk_protocol::EXT_VIRTUAL_DISPLAY));
}

#[tokio::test]
async fn held_control_reader_discards_actions_but_keeps_the_socket() {
    let mut info = sample_session("held".into());
    info.capabilities = transport::extensions();
    let (mut tx, mut rx) = tokio::io::duplex(8192);
    for message in [
        WireMessage::SessionControl(ControlCommand::RequestKeyframe),
        WireMessage::Ping { timestamp_ms: 1 },
        WireMessage::SessionControl(ControlCommand::RequestKeyframe),
        WireMessage::SessionControl(ControlCommand::Disconnect {
            reason: "done".into(),
        }),
    ] {
        transport::write(&mut tx, message).await.unwrap();
    }
    let (ctl, mut cmds) = tokio::sync::mpsc::channel(3);
    let calls = AtomicUsize::new(0);
    let guard = HostSessionGuard::new(tailnet_desk_input::MockInputInjector::new());
    crate::host::read_controls(&mut rx, &info, ctl, guard, || {
        calls.fetch_add(1, Ordering::SeqCst) >= 2
    })
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert_eq!(cmds.try_recv().unwrap(), ControlCommand::RequestKeyframe);
    assert!(cmds.try_recv().is_err());
}

#[tokio::test]
async fn local_pending_snapshot_prunes_abandoned_requests_without_host_changes() {
    let state = enabled();
    let (request, reply) = state.approval(peer(), 1, false, false).unwrap();
    assert_eq!(
        state.pending_approvals().unwrap()[0].request_id,
        request.request_id
    );
    drop(reply);
    assert!(state.pending_approvals().unwrap().is_empty());
    assert!(state.lock().unwrap().config().enabled);
    assert!(!state
        .respond_approval(&request.request_id, true, false)
        .unwrap());
}

#[test]
fn display_requests_require_a_live_acknowledged_epoch_even_before_probing() {
    use crate::display::{eligible, Change, Request};
    let mut info = sample_session("vdd".into());
    info.capabilities = transport::extensions();
    info.can_add_virtual_display = true;
    info.can_remove_virtual_display = true;
    info.managed_virtual_ids = vec![7];
    let (stop, _) = oneshot::channel();
    let (origin, _rx) = mpsc::channel(1);
    let (other, _other_rx) = mpsc::channel(1);
    let mut session = Session::new(info, Some(origin.clone()), stop);
    for change in [Change::Add(1920, 1080, 60), Change::Remove(7)] {
        let req = Request {
            generation: 0,
            request_id: "r".into(),
            epoch: 5,
            change,
        };
        session.display_epoch = 5;
        session.desktop_held.set(true);
        assert!(!eligible(&session, &origin, true, Some(&req)));
        assert!(!eligible(&session, &origin, true, None));
        session.desktop_held.set(false);
        assert!(eligible(&session, &origin, true, Some(&req)));
        assert!(!eligible(&session, &origin, false, Some(&req)));
        assert!(!eligible(&session, &other, true, Some(&req)));
        assert!(!eligible(&session, &other, true, None));
        session.display_epoch = 6;
        assert!(!eligible(&session, &origin, true, Some(&req)));
    }
    session.display_epoch = 5;
    let stale = Request {
        generation: 0,
        request_id: "old".into(),
        epoch: 5,
        change: Change::Remove(7),
    };
    session.change_privacy(true);
    assert!(!eligible(&session, &origin, true, None));
    session.change_privacy(false);
    assert!(!eligible(&session, &origin, true, Some(&stale)));
    assert!(eligible(&session, &origin, true, None));
}

#[test]
fn sas_requires_control_and_desktop_negotiation() {
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "peer", &[0]);
    state
        .lock()
        .unwrap()
        .session(&id)
        .unwrap()
        .viewer_desktop(DesktopKind::Winlogon, true, false);
    state.control(&id, ControlCommand::SendSas).unwrap();
    assert!(matches!(
        rx.try_recv(),
        Ok(WireMessage::SessionControl(ControlCommand::SendSas))
    ));
    state.lock().unwrap().session(&id).unwrap().info.view_only = true;
    assert!(state.control(&id, ControlCommand::SendSas).is_err());
    {
        let mut inner = state.lock().unwrap();
        let s = inner.session(&id).unwrap();
        s.info.view_only = false;
        s.info.capabilities.clear();
    }
    assert!(state.control(&id, ControlCommand::SendSas).is_err());
}

#[tokio::test(start_paused = true)]
async fn unread_queues_stop_requesting_keyframes_until_polled_again() {
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "a", &[0]);
    let label = viewer_label(&id, 0);
    let mut requests = move || std::iter::from_fn(|| rx.try_recv().ok()).count();
    let retry = || {
        state.lock().unwrap().session(&id).unwrap().retry_keyframe();
    };
    // A delta with no keyframe before it leaves the queue waiting.
    assert!(!state
        .lock()
        .unwrap()
        .session(&id)
        .unwrap()
        .queue_frame(0, 2, false, vec![1])
        .unwrap());
    assert_eq!(requests(), 1);
    tokio::time::advance(IDLE_QUEUE - Duration::from_millis(1)).await;
    retry();
    assert_eq!(requests(), 1);
    tokio::time::advance(Duration::from_secs(1)).await;
    retry();
    assert!(!state
        .lock()
        .unwrap()
        .session(&id)
        .unwrap()
        .queue_frame(0, 3, false, vec![1])
        .unwrap());
    assert_eq!(requests(), 0);
    assert!(state.poll(&label, &id, None).unwrap().is_empty());
    retry();
    assert_eq!(requests(), 1);
}

#[test]
fn frame_notifications_coalesce_and_rearm_after_reads_and_failures() {
    let state = AppState::default();
    let (id, _rx) = viewer_with_monitors(&state, "a", &[0]);
    let label = viewer_label(&id, 0);
    let queue = |seq, key| {
        state
            .lock()
            .unwrap()
            .session(&id)
            .unwrap()
            .queue_frame(0, seq, key, vec![seq as u8])
            .unwrap()
    };
    let notify = |label: &str, result: Result<(), ()>| {
        let mut emitted = false;
        let returned = state.notify_frame(&id, 0, label, || {
            emitted = true;
            result
        });
        assert_eq!(returned, if emitted { result } else { Ok(()) });
        emitted
    };
    assert!(queue(1, true));
    assert!(!notify("replaced-window", Ok(())));
    assert!(notify(&label, Err(())));
    assert!(notify(&label, Ok(())));
    assert!(queue(2, false));
    assert!(!notify(&label, Ok(())));
    // A frame that arrives while the reader is draining signals again.
    assert_eq!(state.poll(&label, &id, None).unwrap(), [1]);
    assert!(queue(3, false));
    assert!(notify(&label, Ok(())));
    // So does one that follows an empty read.
    for expected in [vec![2], vec![3], vec![]] {
        assert_eq!(state.poll(&label, &id, None).unwrap(), expected);
    }
    assert!(queue(4, false));
    assert!(notify(&label, Ok(())));
}

#[test]
fn large_discarded_frames_survive_the_hand_off() {
    let state = AppState::default();
    let (id, _rx) = viewer_with_monitors(&state, "a", &[0]);
    let label = viewer_label(&id, 0);
    let large = vec![5; DEFERRED_FREE_BYTES];
    let mut inner = state.lock().unwrap();
    let s = inner.session(&id).unwrap();
    for seq in 1..=32 {
        assert!(s.queue_frame(0, seq, true, large.clone()).unwrap());
    }
    drop(inner);
    assert_eq!(state.poll(&label, &id, None).unwrap(), large);
}

#[test]
fn privacy_fields_default_safely_for_legacy_snapshots() {
    let state = AppState::default();
    let mut config = serde_json::to_value(state.lock().unwrap().config()).unwrap();
    assert_eq!(config["allowHostCurtain"], false);
    config.as_object_mut().unwrap().remove("allowHostCurtain");
    assert!(
        !serde_json::from_value::<HostStatusDto>(config)
            .unwrap()
            .allow_host_curtain
    );
    let mut data = serde_json::to_value(sample_session("test".into())).unwrap();
    assert!(data.get("hostCurtainReason").is_none());
    for key in [
        "isHost",
        "privacyPaused",
        "hostCurtainActive",
        "canHostCurtain",
    ] {
        assert_eq!(data.as_object_mut().unwrap().remove(key).unwrap(), false);
    }
    let info: SessionInfoDto = serde_json::from_value(data).unwrap();
    assert!(
        !info.is_host
            && !info.privacy_paused
            && !info.host_curtain_active
            && !info.can_host_curtain
    );
    assert_eq!(info.host_curtain_reason, None);
    assert_eq!(
        crate::tray_text(Some("PC"), true, false, true).1,
        "원격 제어 중 (PC · 화면 가림) · 끊기"
    );
}
