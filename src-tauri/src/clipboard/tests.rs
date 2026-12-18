use super::*;
use crate::state::SessionInfoDto;
use tailnet_desk_input::ClipboardImageData;
use tailnet_desk_protocol::{
    decode_wire_message, is_clipboard_image_frame, ClipboardImageAssembler, QualityProfile,
    CLIPBOARD_IMAGE_CHUNK_BYTES,
};

#[test]
fn escaped_text_is_bounded_after_encoding() {
    let mut escaped = Sensitive(ClipboardPayload::Text(
        "\"\n".repeat(MAX_CLIPBOARD_UTF8_BYTES / 2),
    ));
    assert!(matches!(encode(&mut escaped, false), Err(e) if e == INVALID));
    let mut plain = Sensitive(ClipboardPayload::Text("a".repeat(MAX_CLIPBOARD_UTF8_BYTES)));
    let frames = encode(&mut plain, false).unwrap();
    assert_eq!(frames.len(), 1);
    assert!(frames[0].len() <= MAX_CLIPBOARD_TEXT_WIRE_BYTES);
    assert!(matches!(decode_wire_message(&frames[0]).unwrap().0,
        WireMessage::ClipboardText { text, .. } if text.len() == MAX_CLIPBOARD_UTF8_BYTES));
}

#[test]
fn tci1_frames_require_negotiation_and_reassemble_in_order() {
    // The wire assembler verifies the PNG signature and payload hash.
    // Native decoding is exercised separately in the input crate.
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.resize(CLIPBOARD_IMAGE_CHUNK_BYTES * 2 + 1, 17);
    let mut payload = Sensitive(ClipboardPayload::Image(ClipboardImageData {
        width: 64,
        height: 32,
        png_bytes: bytes.clone(),
    }));
    assert!(matches!(encode(&mut payload, false), Err(e) if e == UNSUPPORTED));
    let frames = encode(&mut payload, true).unwrap();
    assert_eq!(frames.len(), 3);
    let mut assembler = ClipboardImageAssembler::new();
    let mut result = None;
    for frame in frames {
        assert!(is_clipboard_image_frame(&frame));
        assert!(result.is_none());
        result = assembler.push_wire_frame(&frame).unwrap();
    }
    let image = result.unwrap();
    assert_eq!((image.width, image.height), (64, 32));
    assert!(image.png_bytes == bytes);
}

#[test]
fn transfer_sequence_increases_and_events_contain_only_metadata() {
    let payload = ClipboardPayload::Text("private".into());
    let delayed = Transfer::new("s", "send", &payload);
    let event = Transfer::new("s", "receive", &payload).numbered();
    let seq = event.transfer_seq;
    assert!(delayed.numbered().transfer_seq > seq);
    assert_eq!(
        serde_json::to_value(event).unwrap(),
        serde_json::json!({
            "transferSeq": seq, "sessionId": "s", "direction": "receive", "kind": "text", "bytes": 7
        })
    );
}

fn digest(text: &str) -> [u8; 32] {
    echo_digest(&ClipboardPayload::Text(text.into()))
}

#[test]
fn echo_preserves_a_lone_cr_before_a_windows_newline() {
    assert_eq!(digest("a\r\nb"), digest("a\nb"));
    assert_ne!(digest("a\r\r\nb"), digest("a\r\nb"));
}

#[tokio::test(start_paused = true)]
async fn host_copy_and_reverse_copy_never_bounce_after_sequence_churn() {
    let original = digest("one\r\ntwo");
    let normalized = digest("one\ntwo");
    assert_eq!(original, normalized);
    assert_ne!(original, digest("one\rtwo"));
    for host_origin in [true, false] {
        let (mut host, _h) = session();
        let (mut viewer, _v) = session();
        let (source, receiver) = if host_origin {
            (&mut host, &mut viewer)
        } else {
            (&mut viewer, &mut host)
        };
        let local = Native::default();
        let mut remote = Native::default();
        source
            .clipboard_sent
            .check(Operation::Auto, &local, 1, original)
            .unwrap();
        source.clipboard_sent.record(Operation::Auto, original);
        remote.received.remember(None, original);
        assert_eq!(
            receiver
                .clipboard_sent
                .check(Operation::Auto, &remote, 6, normalized)
                .unwrap_err(),
            EMPTY
        );
        remote.received.remember(Some(7), original);
        for seq in 7..55 {
            tokio::time::advance(POLL).await;
            for (side, history) in [(&*source, &local), (&*receiver, &remote)] {
                assert_eq!(
                    side.clipboard_sent
                        .check(Operation::Auto, history, seq, normalized)
                        .unwrap_err(),
                    EMPTY
                );
                side.clipboard_sent
                    .check(Operation::Push, history, seq, normalized)
                    .unwrap();
            }
        }
        tokio::time::advance(ECHO_TTL).await;
        receiver
            .clipboard_sent
            .check(Operation::Auto, &remote, 8, normalized)
            .unwrap();
        assert!(source
            .clipboard_sent
            .check(Operation::Auto, &local, 2, normalized)
            .is_err());
    }
}

#[test]
fn concurrent_roles_share_remote_writes_but_not_local_transmissions() {
    let (mut host, _h) = session();
    let (viewer, _v) = session();
    let mut native = Native::default();
    for seq in 1..=9 {
        let hash = digest(&seq.to_string());
        native.received.remember(None, hash);
        native.received.remember(Some(seq), hash);
    }
    assert_eq!(native.received.0.len(), 8);
    for side in [&host, &viewer] {
        let check = |seq, text| {
            side.clipboard_sent
                .check(Operation::Auto, &native, seq, digest(text))
        };
        assert!(check(1, "1").is_ok());
        assert!(check(2, "changed").is_err());
        for seq in 10..100 {
            assert!(check(seq, "2").is_err());
            assert!(check(seq, "9").is_err());
        }
    }
    host.clipboard_sent.record(Operation::Auto, digest("local"));
    host.clipboard_sent.record(Operation::Auto, digest("next"));
    assert!(host
        .clipboard_sent
        .check(Operation::Auto, &native, 15, digest("local"))
        .is_err());
    assert!(viewer
        .clipboard_sent
        .check(Operation::Auto, &native, 15, digest("local"))
        .is_ok());
}

fn session() -> (Session, Frames) {
    let info = SessionInfoDto {
        is_host: false,
        privacy_paused: false,
        host_curtain_active: false,
        can_host_curtain: false,
        host_curtain_reason: None,
        session_id: "s".into(),
        peer_id: "p".into(),
        peer_name: "peer".into(),
        peer_ip: "100.64.0.1".into(),
        state: "connected".into(),
        view_only: false,
        quality: QualityProfile::Auto,
        target_fps: 30,
        active_monitor_id: 0,
        monitors: vec![],
        active_desktop: DesktopKind::Default,
        capabilities: vec![EXT_CLIPBOARD_SYNC.into()],
        open_monitor_ids: vec![],
        window_monitors: vec![],
        reconnect_attempt: 0,
        reconnect_max: 5,
        display_state: "ready".into(),
        uipi_blocked: false,
        can_add_virtual_display: false,
        can_remove_virtual_display: false,
        managed_virtual_ids: vec![],
        vdd_unavailable_reason: None,
    };
    let mut session = Session::new(info, None, tokio::sync::oneshot::channel().0);
    let (tx, rx) = channel();
    session.clipboard = Some(tx);
    (session, rx)
}

#[test]
fn host_off_on_invalidates_queued_auto_and_pull_before_the_next_poll() {
    let state = AppState::default();
    let (host, mut rx) = session();
    let mut inner = state.lock().unwrap();
    inner.incoming = Some(host);
    let auto = Link::bind(&inner, "s", true, Operation::Auto).unwrap();
    let Pull(pull) = Pull::bind(&inner, "s", 91).unwrap();
    for link in [&auto, &pull] {
        let frame = QueuedFrame::new(&state, link, Zeroizing::new(vec![1]));
        assert!(link.tx.try_send(frame).is_ok());
    }
    let mut previous = Some((auto.epoch, 90));
    for enabled in [false, true] {
        let mut prefs = inner.prefs.clone();
        prefs.share_clipboard_to_viewer = enabled;
        inner.commit_preferences(&prefs);
    }
    let fresh = Link::bind(&inner, "s", true, Operation::Auto).unwrap();
    assert_eq!(fresh.epoch, auto.epoch + 1);
    assert!(!changed_since_poll(&mut previous, fresh.epoch, 91));
    assert!(changed_since_poll(&mut previous, fresh.epoch, 92));
    assert!(Pull::bind(&inner, "s", 91).is_ok());
    drop(inner);
    for _ in 0..2 {
        assert!(rx
            .try_recv()
            .unwrap()
            .wire_if_current(Ok(()), || 91)
            .is_none());
    }
}

#[test]
fn switching_a_b_a_resets_both_watchers_but_split_focus_keeps_the_same_epoch() {
    let state = AppState::default();
    let (mut a, _a_rx) = session();
    let (mut b, _b_rx) = session();
    b.info.session_id = "b".into();
    a.window_monitors.insert("viewer-s-w0".into(), vec![0]);
    a.window_monitors.insert("viewer-s-w1".into(), vec![1]);
    b.window_monitors.insert("viewer-b-w0".into(), vec![0]);
    let mut inner = state.lock().unwrap();
    inner.viewers.insert("s".into(), a);
    inner.viewers.insert("b".into(), b);
    inner.activate_viewer("s");
    let a = Link::bind(&inner, "s", false, Operation::Auto).unwrap();
    let frame = QueuedFrame::new(&state, &a, Zeroizing::new(vec![1]));
    let mut previous = Some((a.epoch, 50));
    inner.session("s").unwrap().clipboard_pull = Some(Instant::now() + POLL);
    inner.activate_viewer("s");
    assert!(a.check(&inner).unwrap().clipboard_pull.is_some());
    inner.activate_viewer("b");
    assert!(inner.viewer("s").unwrap().clipboard_pull.is_none());
    let b = Link::bind(&inner, "b", false, Operation::Auto).unwrap();
    let mut other = Some((0, 50));
    assert!(!changed_since_poll(&mut other, b.epoch, 51));
    inner.activate_viewer("s");
    assert_eq!(inner.viewer("b").unwrap().clipboard_epoch, b.epoch + 1);
    let new = Link::bind(&inner, "s", false, Operation::Auto).unwrap();
    assert_eq!(new.epoch, a.epoch + 2);
    assert!(!changed_since_poll(&mut previous, new.epoch, 51));
    assert!(changed_since_poll(&mut previous, new.epoch, 52));
    drop(inner);
    assert!(frame.wire_if(Ok(())).is_none());
}

#[test]
fn remote_pull_cannot_forward_recent_data_from_another_session() {
    let mut native = Native::default();
    native.received.remember(Some(30), digest("from\r\nviewer"));
    let mut host = Sent::default();
    let hash = digest("from\nviewer");
    for seq in [30, 31, 32] {
        for op in [
            Operation::Auto,
            Operation::ServePull(seq),
            Operation::LegacySync,
        ] {
            assert_eq!(host.check(op, &native, seq, hash).unwrap_err(), EMPTY);
        }
        host.check(Operation::Push, &native, seq, hash).unwrap();
    }
    let local = digest("new local copy");
    host.check(Operation::ServePull(33), &native, 33, local)
        .unwrap();
    host.record(Operation::Auto, local);
    assert_eq!(
        host.check(Operation::ServePull(34), &native, 34, local)
            .unwrap_err(),
        EMPTY
    );
    host.check(Operation::Push, &native, 34, local).unwrap();
}

#[tokio::test(start_paused = true)]
async fn internal_paths_survive_sequence_churn_and_unrelated_remote_writes() {
    let mut native = Native::default();
    let sent = Sent::default();
    let path = r"C:\private\report.txt";
    native.copy_internal(path, || Ok(42)).unwrap();
    assert!(native
        .copy_internal("failed copy", || Err(BUSY.into()))
        .is_err());
    assert_eq!(native.internal_sequence, Some(42));
    assert_eq!(native.internal.0.len(), 1);
    for seq in 100..110 {
        native
            .received
            .remember(Some(seq), digest(&seq.to_string()));
    }
    for seq in [42, 43, 44] {
        for op in [
            Operation::Auto,
            Operation::ServePull(seq),
            Operation::LegacySync,
        ] {
            assert_eq!(
                sent.check(op, &native, seq, digest(path)).unwrap_err(),
                EMPTY
            );
            assert_eq!(
                sent.check(op, &native, seq, digest("ordinary")).is_ok(),
                seq != 42
            );
        }
    }
    native.copy_internal("second\r\npath", || Ok(45)).unwrap();
    for text in [path, "second\npath"] {
        assert!(sent
            .check(Operation::LegacySync, &native, 46, digest(text))
            .is_err());
    }
    tokio::time::advance(ECHO_TTL).await;
    sent.check(Operation::Auto, &native, 46, digest(path))
        .unwrap();
    assert!(sent
        .check(Operation::Auto, &native, 45, digest("second\npath"))
        .is_err());
}

#[test]
fn controllable_winlogon_still_blocks_automatic_clipboard_and_pending_links() {
    let state = AppState::default();
    let mut inner = state.lock().unwrap();
    let (viewer, _rx) = session();
    inner.viewers.insert("s".into(), viewer);
    inner.activate_viewer("s");
    let pending = Link::bind(&inner, "s", false, Operation::Auto).unwrap();
    let session = inner.session("s").unwrap();
    session.viewer_desktop(DesktopKind::Winlogon, true, false);
    assert!(session.allows_input());
    assert!(pending.check(&inner).is_err());
    for op in [Operation::Auto, Operation::Receive] {
        assert!(Link::bind(&inner, "s", false, op).is_err());
    }
    inner
        .session("s")
        .unwrap()
        .viewer_desktop(DesktopKind::Default, true, false);
    assert!(Link::bind(&inner, "s", false, Operation::Auto).is_ok());
}

#[test]
fn viewer_rechecks_focus_preferences_direction_and_resumed_channel() {
    let state = AppState::default();
    let mut inner = state.lock().unwrap();
    let (viewer, _rx) = session();
    inner.viewers.insert("s".into(), viewer);
    assert!(Link::bind(&inner, "s", false, Operation::Auto).is_err());
    inner.active_viewer = Some("s".into());
    let link = Link::bind(&inner, "s", false, Operation::Auto).unwrap();
    inner.prefs.clipboard_auto_sync = false;
    assert!(link.check(&inner).is_err());
    assert!(Link::bind(&inner, "s", false, Operation::Push).is_ok());
    inner.prefs.clipboard_auto_sync = true;
    inner.session("s").unwrap().info.view_only = true;
    assert!(link.check(&inner).is_err());
    assert!(Link::bind(&inner, "s", false, Operation::Pull).is_ok());
    assert!(Link::bind(&inner, "s", false, Operation::Receive).is_ok());
    inner.session("s").unwrap().info.view_only = false;
    assert!(link.check(&inner).is_ok());
    let (tx, _new_rx) = channel();
    inner.session("s").unwrap().clipboard = Some(tx);
    assert!(link.check(&inner).is_err());
    inner.session("s").unwrap().info.capabilities.clear();
    assert!(Link::bind(&inner, "s", false, Operation::Auto).is_err());
    assert!(Link::bind(&inner, "s", false, Operation::Push).is_ok());
}

#[test]
fn host_sharing_and_view_only_are_independent() {
    let state = AppState::default();
    let mut inner = state.lock().unwrap();
    let (host, _rx) = session();
    inner.incoming = Some(host);
    inner.prefs.share_clipboard_to_viewer = false;
    assert!(Link::bind(&inner, "s", true, Operation::Auto).is_err());
    assert!(Link::bind(&inner, "s", true, Operation::Push).is_err());
    assert!(Link::bind(&inner, "s", true, Operation::Receive).is_ok());
    inner.prefs.share_clipboard_to_viewer = true;
    inner.session("s").unwrap().info.view_only = true;
    assert!(Link::bind(&inner, "s", true, Operation::Auto).is_ok());
    assert!(Link::bind(&inner, "s", true, Operation::Receive).is_err());
}

#[test]
fn host_pull_cannot_claim_a_new_clipboard_or_desktop_after_admission() {
    let state = AppState::default();
    let (host, _rx) = session();
    let mut inner = state.lock().unwrap();
    inner.incoming = Some(host);
    inner.prefs.share_clipboard_to_viewer = false;
    assert!(Pull::bind(&inner, "s", 7).is_err());
    inner.prefs.share_clipboard_to_viewer = true;
    assert!(Pull::bind(&inner, "s", 0).is_err());
    assert!(Pull::bind(&inner, "other", 7).is_err());
    let Pull(pending) = Pull::bind(&inner, "s", 7).unwrap();
    assert!(pending.check_with_sequence(&inner, || 7).is_ok());
    assert!(pending.check_with_sequence(&inner, || 8).is_err());
    assert!(pending.check_with_sequence(&inner, || 0).is_err());

    inner.session("s").unwrap().desktop_held.set(true);
    assert!(Pull::bind(&inner, "s", 7).is_err());
    let host = inner.session("s").unwrap();
    host.display_epoch += 1;
    host.desktop_held.set(false);
    assert!(pending.check_with_sequence(&inner, || 7).is_err());
    let Pull(current) = Pull::bind(&inner, "s", 7).unwrap();
    assert!(current.check_with_sequence(&inner, || 7).is_ok());
    inner.session("s").unwrap().revoke_clipboard();
    assert!(current.check_with_sequence(&inner, || 7).is_err());
}

#[test]
fn host_pull_rechecks_each_queued_chunk_before_writing() {
    let state = AppState::default();
    let (host, mut rx) = session();
    let Pull(link) = {
        let mut inner = state.lock().unwrap();
        inner.incoming = Some(host);
        inner.prefs.share_clipboard_to_viewer = true;
        Pull::bind(&inner, "s", 91).unwrap()
    };
    let mut queued = || {
        let frame = QueuedFrame::new(&state, &link, Zeroizing::new(vec![1]));
        assert!(link.tx.try_send(frame).is_ok());
        rx.try_recv().unwrap()
    };
    assert!(queued().wire_if_current(Ok(()), || 91).is_some());
    assert!(queued().wire_if_current(Ok(()), || 92).is_none());
    let delayed = queued();
    state.lock().unwrap().session("s").unwrap().display_epoch += 1;
    assert!(delayed.wire_if_current(Ok(()), || 91).is_none());
}

#[tokio::test(start_paused = true)]
async fn disabled_sync_accepts_one_timely_pull_only_after_successful_request() {
    let state = AppState::default();
    let (mut viewer, _rx) = session();
    let (tx, mut commands) = mpsc::channel(1);
    viewer.sender = Some(tx);
    viewer.window_monitors.insert("viewer-s-w0".into(), vec![0]);
    viewer.window_monitors.insert("viewer-s-w1".into(), vec![1]);
    {
        let mut inner = state.lock().unwrap();
        inner.active_viewer = Some("s".into());
        inner.viewers.insert("s".into(), viewer);
        assert!(set_session_sync(&mut inner, "other", "s", false).is_err());
        let event = set_session_sync(&mut inner, "viewer-s-w0", "s", false).unwrap();
        assert_eq!(event, serde_json::json!({"sessionId":"s", "enabled":false}));
        for label in ["viewer-s-w0", "viewer-s-w1"] {
            assert!(!inner.window_preferences(label).clipboard_auto_sync);
        }
        assert!(inner.window_preferences("main").clipboard_auto_sync);
        assert!(Link::bind(&inner, "s", false, Operation::Auto).is_err());
        assert!(Link::bind(&inner, "s", false, Operation::Push).is_ok());
    }
    let admit = || Incoming::admit(&state, "s", false, ClipboardPayload::Text("in".into()));
    assert!(admit().is_err());
    request_pull(&mut state.lock().unwrap(), "s").unwrap();
    let manual = admit().unwrap();
    assert!(manual.link.commit_guard(&state, || Ok(())).is_some());
    assert!(admit().is_err());
    assert!(request_pull(&mut state.lock().unwrap(), "s").is_err());
    assert!(admit().is_err());
    assert!(matches!(
        commands.try_recv(),
        Ok(WireMessage::SessionControl(
            ControlCommand::RequestClipboard
        ))
    ));
    request_pull(&mut state.lock().unwrap(), "s").unwrap();
    tokio::time::advance(Duration::from_secs(5)).await;
    assert!(admit().is_err());
    commands.try_recv().unwrap();
    request_pull(&mut state.lock().unwrap(), "s").unwrap();
    let mut inner = state.lock().unwrap();
    inner.session("s").unwrap().suspend_viewer(1);
    assert!(inner.viewer("s").unwrap().clipboard_pull.is_none());
}

#[test]
fn session_opt_in_survives_an_unrelated_global_save_without_leaking_to_other_viewers() {
    let state = AppState::default();
    let (mut a, _a_rx) = session();
    let (mut b, _b_rx) = session();
    a.window_monitors.insert("viewer-s-w0".into(), vec![0]);
    a.window_monitors.insert("viewer-s-w1".into(), vec![1]);
    b.info.session_id = "b".into();
    b.window_monitors.insert("viewer-b-w0".into(), vec![0]);
    let mut inner = state.lock().unwrap();
    inner.prefs.clipboard_auto_sync = false;
    inner.viewers.insert("s".into(), a);
    inner.viewers.insert("b".into(), b);
    inner.activate_viewer("s");
    let event = set_session_sync(&mut inner, "viewer-s-w1", "s", true).unwrap();
    assert_eq!(
        event,
        serde_json::json!({"sessionId": "s", "enabled": true})
    );
    let link = Link::bind(&inner, "s", false, Operation::Auto).unwrap();
    let mut prefs = inner.window_preferences("main");
    prefs.theme = "dark".into();
    let public = inner.commit_preferences(&prefs);
    assert!(!public.clipboard_auto_sync);
    assert!(link.check(&inner).is_ok());
    for label in ["viewer-s-w0", "viewer-s-w1"] {
        assert!(inner.window_preferences(label).clipboard_auto_sync);
    }
    for label in ["main", "viewer-b-w0"] {
        assert!(!inner.window_preferences(label).clipboard_auto_sync);
    }
    inner.activate_viewer("b");
    assert!(Link::bind(&inner, "b", false, Operation::Auto).is_err());
}

#[test]
fn disabling_sync_revokes_pending_receives_without_opting_in_another_viewer() {
    let state = AppState::default();
    let (mut viewer, _rx) = session();
    let (mut other, _other_rx) = session();
    viewer.window_monitors.insert("v".into(), vec![0]);
    other.info.session_id = "other".into();
    other.window_monitors.insert("w".into(), vec![0]);
    {
        let mut inner = state.lock().unwrap();
        inner.prefs.clipboard_auto_sync = false;
        inner.active_viewer = Some("s".into());
        inner.viewers.insert("s".into(), viewer);
        inner.viewers.insert("other".into(), other);
        assert!(Link::bind(&inner, "s", false, Operation::Receive).is_err());
        set_session_sync(&mut inner, "v", "s", true).unwrap();
        assert!(!inner.window_preferences("w").clipboard_auto_sync);
    }
    let pending = Incoming::admit(&state, "s", false, ClipboardPayload::Text("in".into())).unwrap();
    for enabled in [false, true] {
        set_session_sync(&mut state.lock().unwrap(), "v", "s", enabled).unwrap();
        assert!(pending.link.commit_guard(&state, || Ok(())).is_none());
    }
}

#[test]
fn host_stop_revokes_writes_before_listener_teardown() {
    let state = AppState::default();
    let (host, _rx) = session();
    state.lock().unwrap().incoming = Some(host);
    let admit = || Incoming::admit(&state, "s", true, ClipboardPayload::Text("x".into()));
    let pending = admit().unwrap();
    state.lock().unwrap().stop_host();
    assert!(pending.link.commit_guard(&state, || Ok(())).is_none());
    assert!(admit().is_err());
}

#[test]
fn queued_legacy_text_is_revoked_when_disabled_even_after_reenable() {
    let state = AppState::default();
    let (mut viewer, mut rx) = session();
    viewer.info.capabilities.clear();
    viewer.window_monitors.insert("v".into(), vec![0]);
    {
        let mut inner = state.lock().unwrap();
        inner.active_viewer = Some("s".into());
        inner.viewers.insert("s".into(), viewer);
    }
    assert!(state.clipboard("s", "plain".into()).unwrap());
    let frame = rx.try_recv().unwrap().wire_if(Ok(())).unwrap();
    assert!(
        matches!(decode_wire_message(&frame).unwrap().0, WireMessage::ClipboardText {text, ..} if text == "plain")
    );
    assert!(state.clipboard("s", "late".into()).unwrap());
    for enabled in [false, true] {
        set_session_sync(&mut state.lock().unwrap(), "v", "s", enabled).unwrap();
    }
    assert!(rx.try_recv().unwrap().wire_if(Ok(())).is_none());
}

#[test]
fn native_commit_rechecks_desktop_view_only_generation_and_liveness_after_open() {
    let state = AppState::default();
    let (host, _rx) = session();
    state.lock().unwrap().incoming = Some(host);
    let incoming = Incoming::admit(&state, "s", true, ClipboardPayload::Text("x".into())).unwrap();
    let allowed = || incoming.link.commit_guard(&state, || Ok(())).is_some();
    assert!(allowed());
    assert!(incoming
        .link
        .commit_guard(&state, || Err(DENIED.into()))
        .is_none());
    state.lock().unwrap().session("s").unwrap().info.view_only = true;
    assert!(!allowed());
    state.lock().unwrap().session("s").unwrap().info.view_only = false;
    let (replacement, _new_rx) = channel();
    state.lock().unwrap().session("s").unwrap().clipboard = Some(replacement);
    assert!(!allowed());
    state.lock().unwrap().incoming.take();
    assert!(!allowed());
}

#[tokio::test(start_paused = true)]
async fn a_saturated_queue_stops_waiting_when_sharing_is_revoked() {
    let state = AppState::default();
    let (host, mut rx) = session();
    let link = {
        let mut inner = state.lock().unwrap();
        inner.incoming = Some(host);
        Link::bind(&inner, "s", true, Operation::Auto).unwrap()
    };
    for _ in 0..link.tx.max_capacity() {
        let frame = QueuedFrame::new(&state, &link, Zeroizing::new(vec![0]));
        assert!(link.tx.try_send(frame).is_ok());
    }
    let revoke = async {
        tokio::time::sleep(Duration::from_millis(1)).await;
        state.lock().unwrap().prefs.share_clipboard_to_viewer = false;
    };
    let (result, ()) = tokio::join!(timeout(POLL * 2, link.reserve(&state)), revoke);
    assert!(matches!(result, Ok(Err(e)) if e == DENIED));
    for _ in 0..link.tx.max_capacity() {
        assert!(rx.try_recv().unwrap().wire_if(Ok(())).is_none());
    }
}

#[test]
fn queued_viewer_frames_recheck_permission_and_connection_at_dequeue() {
    let state = AppState::default();
    let (viewer, mut rx) = session();
    let link = {
        let mut inner = state.lock().unwrap();
        inner.viewers.insert("s".into(), viewer);
        inner.active_viewer = Some("s".into());
        Link::bind(&inner, "s", false, Operation::Auto).unwrap()
    };
    let mut queued = || {
        let frame = QueuedFrame::new(&state, &link, Zeroizing::new(vec![7]));
        assert!(link.tx.try_send(frame).is_ok());
        rx.try_recv().unwrap()
    };
    assert_eq!(queued().wire_if(Ok(())).unwrap().as_slice(), &[7]);
    assert!(queued().wire_if(Err(DENIED.into())).is_none());

    let frame = queued();
    state.lock().unwrap().prefs.clipboard_auto_sync = false;
    assert!(frame.wire_if(Ok(())).is_none());
    state.lock().unwrap().prefs.clipboard_auto_sync = true;

    let frame = queued();
    state.lock().unwrap().active_viewer = Some("other".into());
    assert!(frame.wire_if(Ok(())).is_none());
    state.lock().unwrap().active_viewer = Some("s".into());

    let frame = queued();
    state.lock().unwrap().session("s").unwrap().info.view_only = true;
    assert!(frame.wire_if(Ok(())).is_none());
    state.lock().unwrap().session("s").unwrap().info.view_only = false;

    let frame = queued();
    let (new_tx, _new_rx) = channel();
    state.lock().unwrap().session("s").unwrap().clipboard = Some(new_tx);
    assert!(frame.wire_if(Ok(())).is_none());
}

#[test]
fn file_drop_suppresses_the_shared_auto_push_and_request_payload_before_text_read() {
    let read = || {
        Ok(Some(ClipboardPayload::Text(
            r"C:\private\secret.txt".into(),
        )))
    };
    assert!(
        matches!(ordinary_payload(true, || panic!("read text alongside HDROP")), Err(e) if e == EMPTY)
    );
    assert!(matches!(ordinary_payload(true, read), Err(e) if e == EMPTY));
    assert!(ordinary_payload(false, read).is_ok());
}

#[test]
fn privacy_blocks_both_directions_and_retires_previously_issued_permits() {
    let state = AppState::default();
    let mut inner = state.lock().unwrap();
    let (host, _rx) = session();
    inner.incoming = Some(host);
    let old = Link::bind(&inner, "s", true, Operation::Auto).unwrap();
    inner.session("s").unwrap().change_privacy(true);
    for op in [Operation::Auto, Operation::Push, Operation::Receive] {
        assert!(Link::bind(&inner, "s", true, op).is_err());
    }
    assert!(Pull::bind(&inner, "s", 1).is_err());
    inner.session("s").unwrap().change_privacy(false);
    assert!(old.authorize(&inner).is_err());
    assert!(Link::bind(&inner, "s", true, Operation::Auto).is_ok());
}
