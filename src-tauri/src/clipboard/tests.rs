use super::*;
use crate::{focus::SimulatedForeground, state::SessionInfoDto};
use tailnet_desk_protocol::{
    decode_wire_message, is_clipboard_image_frame, QualityProfile, CLIPBOARD_IMAGE_CHUNK_BYTES,
};

const VIEWER_HWND: usize = 0x1001;
const OTHER_VIEWER_HWND: usize = 0x1002;
const LOCAL_APP_HWND: usize = 0x9001;

fn register_window(session: &mut Session, label: &str, monitors: Vec<u32>, hwnd: usize) {
    session.window_monitors.insert(label.into(), monitors);
    session.set_window_hwnd(label, hwnd);
}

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
        .check(Operation::Auto, &native, 15, digest("next"))
        .is_err());
    assert!(viewer
        .clipboard_sent
        .check(Operation::Auto, &native, 15, digest("next"))
        .is_ok());
}

fn session() -> (Session, Frames) {
    let info = SessionInfoDto {
        is_host: false,
        privacy_paused: false,
        pause: None,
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
        reconnect_max: crate::transport::RECONNECT_MAX,
        reconnect_reason: None,
        display_state: "ready".into(),
        uipi_blocked: false,
        can_add_virtual_display: false,
        can_remove_virtual_display: false,
        managed_virtual_ids: vec![],
        video_codec_preference: Default::default(),
        hevc_locked: false,
        ghost_pointer_enabled: false,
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
    inner.prefs.share_clipboard_to_viewer = true;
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
fn a_viewer_is_told_when_a_queued_pull_is_dropped() {
    let state = AppState::default();
    let (mut host, _rx) = session();
    let (responses, mut answers) = tokio::sync::mpsc::channel(4);
    host.sender = Some(responses);
    let Pull(pull) = {
        let mut inner = state.lock().unwrap();
        inner.prefs.share_clipboard_to_viewer = true;
        inner.incoming = Some(host);
        Pull::bind(&inner, "s", 91).unwrap()
    };
    let queued = |last: bool| {
        let mut frame = QueuedFrame::new(&state, &pull, Zeroizing::new(vec![1]));
        frame.delivered = last.then(Delivered::default);
        frame
    };
    // Something else was copied before the last bytes could leave.
    assert!(queued(false).wire_if_current(Ok(()), || 92).is_none());
    assert!(answers.try_recv().is_err(), "one answer for the whole item");
    assert!(queued(true).wire_if_current(Ok(()), || 92).is_none());
    assert_eq!(answers.try_recv().unwrap(), pull_answer(BUSY));
    let locked = Err(DENIED.to_owned());
    assert!(queued(true).wire_if_current(locked, || 91).is_none());
    assert_eq!(answers.try_recv().unwrap(), pull_answer(DENIED));
    assert!(queued(true).wire_if_current(Ok(()), || 91).is_some());
    assert!(answers.try_recv().is_err());
}

#[test]
fn switching_a_b_a_resets_both_watchers_but_split_focus_keeps_the_same_epoch() {
    let state = AppState::default();
    let (mut a, _a_rx) = session();
    let (mut b, _b_rx) = session();
    b.info.session_id = "b".into();
    register_window(&mut a, "viewer-s-w0", vec![0], VIEWER_HWND);
    register_window(&mut a, "viewer-s-w1", vec![1], VIEWER_HWND + 10);
    register_window(&mut b, "viewer-b-w0", vec![0], OTHER_VIEWER_HWND);
    let fg = SimulatedForeground::set(VIEWER_HWND);
    let mut inner = state.lock().unwrap();
    inner.prefs.clipboard_auto_sync = true;
    inner.viewers.insert("s".into(), a);
    inner.viewers.insert("b".into(), b);
    inner.activate_viewer("s");
    let a = Link::bind(&inner, "s", false, Operation::Auto).unwrap();
    let frame = QueuedFrame::new(&state, &a, Zeroizing::new(vec![1]));
    let mut previous = Some((a.epoch, 50));
    inner.session("s").unwrap().clipboard_pull = Some(PendingPull {
        deadline: Instant::now() + POLL,
        reply: oneshot::channel().0,
        image_started: false,
    });
    fg.update(VIEWER_HWND + 10);
    inner.activate_viewer("s");
    assert!(a.check(&inner).unwrap().clipboard_pull.is_some());
    fg.update(OTHER_VIEWER_HWND);
    inner.activate_viewer("b");
    assert!(inner.viewer("s").unwrap().clipboard_pull.is_none());
    let b = Link::bind(&inner, "b", false, Operation::Auto).unwrap();
    let mut other = Some((0, 50));
    assert!(!changed_since_poll(&mut other, b.epoch, 51));
    fg.update(VIEWER_HWND);
    inner.activate_viewer("s");
    assert_eq!(inner.viewer("b").unwrap().clipboard_epoch, b.epoch + 1);
    let new = Link::bind(&inner, "s", false, Operation::Auto).unwrap();
    assert_eq!(new.epoch, a.epoch + 2);
    assert!(!changed_since_poll(&mut previous, new.epoch, 51));
    assert!(changed_since_poll(&mut previous, new.epoch, 52));
    drop(inner);
    assert!(frame.wire_if(Ok(())).is_none());
}

#[tokio::test(start_paused = true)]
async fn the_same_item_syncs_again_after_the_other_pc_got_something_else() {
    let (a, b) = (digest("a"), digest("b"));
    let mut native = Native::default();
    let mut sent = Sent::default();
    let auto = |sent: &Sent, native: &Native, seq, item| {
        sent.check_for(Operation::Auto, "s", false, native, seq, item)
            .is_ok()
    };
    let tick = || tokio::time::advance(Duration::from_secs(1));
    // Copied here, then something else arrives from there, then copied here again.
    assert!(auto(&sent, &native, 1, a));
    sent.record_with_seq(Operation::Auto, 1, a);
    assert!(!auto(&sent, &native, 2, a));
    tick().await;
    native.received.remember_from(Some(3), b, Some("s"), true);
    sent.peer_replaced(b);
    assert!(!auto(&sent, &native, 3, b), "no echo");
    assert!(
        !auto(&sent, &native, 4, b),
        "no echo from a clipboard manager"
    );
    tick().await;
    assert!(auto(&sent, &native, 5, a));
    sent.record_with_seq(Operation::Auto, 5, a);
    // And the item that came from there can go back once it was replaced there.
    tick().await;
    assert!(auto(&sent, &native, 6, b));
    assert!(
        !auto(&sent, &native, 3, b),
        "the received copy itself never returns"
    );
    // Two items copied in turn on this PC.
    let c = digest("c");
    sent.record_with_seq(Operation::Auto, 7, c);
    assert!(auto(&sent, &native, 8, a));
    sent.record_with_seq(Operation::Push, 8, a);
    assert!(auto(&sent, &native, 9, c));
    assert!(!auto(&sent, &native, 10, a));
}

#[test]
fn remote_pull_cannot_forward_recent_data_from_another_session() {
    let mut native = Native::default();
    native.received.remember(Some(30), digest("from\r\nviewer"));
    let mut host = Sent::default();
    let hash = digest("from\nviewer");
    for seq in [30, 31, 32] {
        for op in [Operation::Auto, Operation::ServePull(seq)] {
            assert_eq!(host.check(op, &native, seq, hash).unwrap_err(), EMPTY);
        }
        host.check(Operation::Push, &native, seq, hash).unwrap();
    }
    let local = digest("new local copy");
    host.check(Operation::ServePull(33), &native, 33, local)
        .unwrap();
    host.record(Operation::Auto, local);
    assert_eq!(
        host.check(Operation::Auto, &native, 34, local).unwrap_err(),
        EMPTY
    );
    // The viewer may have ignored it, and asks for it now.
    host.check(Operation::ServePull(34), &native, 34, local)
        .unwrap();
    host.check(Operation::Push, &native, 34, local).unwrap();
}

#[tokio::test(start_paused = true)]
async fn internal_paths_survive_sequence_churn_and_unrelated_remote_writes() {
    let mut native = Native::default();
    let sent = Sent::default();
    let path = r"C:\private\report.txt";
    native.copy_internal(path, || Ok(Some(42))).unwrap();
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
        for op in [Operation::Auto, Operation::ServePull(seq)] {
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
    native
        .copy_internal("second\r\npath", || Ok(Some(45)))
        .unwrap();
    for text in [path, "second\npath"] {
        assert!(sent
            .check(Operation::Auto, &native, 46, digest(text))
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
    let _fg = SimulatedForeground::set(VIEWER_HWND);
    let mut inner = state.lock().unwrap();
    inner.prefs.clipboard_auto_sync = true;
    let (mut viewer, _rx) = session();
    register_window(&mut viewer, "v", vec![0], VIEWER_HWND);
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
    let _fg = SimulatedForeground::set(VIEWER_HWND);
    let mut inner = state.lock().unwrap();
    inner.prefs.clipboard_auto_sync = true;
    let (mut viewer, _rx) = session();
    register_window(&mut viewer, "v", vec![0], VIEWER_HWND);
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
    // View-only sessions are blocked from both sending and reading host clipboard.
    assert!(Link::bind(&inner, "s", false, Operation::Pull).is_err());
    assert!(Link::bind(&inner, "s", false, Operation::Receive).is_err());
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
fn host_sharing_and_view_only_block_all_clipboard_directions() {
    let state = AppState::default();
    let mut inner = state.lock().unwrap();
    let (host, _rx) = session();
    inner.incoming = Some(host);
    // Fresh default has share_clipboard_to_viewer == false.
    assert!(!inner.prefs.share_clipboard_to_viewer);
    assert!(Link::bind(&inner, "s", true, Operation::Auto).is_err());
    assert!(Link::bind(&inner, "s", true, Operation::Push).is_err());
    assert!(Pull::bind(&inner, "s", 1).is_err());
    assert!(Link::bind(&inner, "s", true, Operation::Receive).is_ok());
    // Even with share_clipboard_to_viewer == true, a view-only peer cannot read or write clipboard.
    inner.prefs.share_clipboard_to_viewer = true;
    let live_auto = Link::bind(&inner, "s", true, Operation::Auto).unwrap();
    let Pull(live_pull) = Pull::bind(&inner, "s", 1).unwrap();
    inner.session("s").unwrap().info.view_only = true;
    assert!(live_auto.check(&inner).is_err());
    assert!(live_pull.check_with_sequence(&inner, || 1).is_err());
    assert!(Link::bind(&inner, "s", true, Operation::Auto).is_err());
    assert!(Link::bind(&inner, "s", true, Operation::Push).is_err());
    assert!(Pull::bind(&inner, "s", 1).is_err());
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
    let _fg = SimulatedForeground::set(VIEWER_HWND);
    let (mut viewer, _rx) = session();
    let (tx, mut commands) = mpsc::channel(1);
    viewer.sender = Some(tx);
    register_window(&mut viewer, "viewer-s-w0", vec![0], VIEWER_HWND);
    register_window(&mut viewer, "viewer-s-w1", vec![1], VIEWER_HWND + 10);
    {
        let mut inner = state.lock().unwrap();
        inner.prefs.clipboard_auto_sync = true;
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
    let answer = request_pull(&mut state.lock().unwrap(), "s").unwrap();
    let manual = admit().unwrap();
    assert!(manual.pull.is_some() && !answer.is_terminated());
    assert!(manual.commit_guard(&state, || Ok(())).is_some());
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
    tokio::time::advance(PULL_WAIT).await;
    assert!(admit().is_err());
    commands.try_recv().unwrap();
    // Only what the remote PC really did may be reported.
    for (message, result) in [
        (clipboard_answer::NOTHING, Ok(false)),
        (clipboard_answer::BUSY, Err(BUSY.to_owned())),
        (clipboard_answer::REFUSED, Err(DENIED.to_owned())),
    ] {
        let answer = request_pull(&mut state.lock().unwrap(), "s").unwrap();
        commands.try_recv().unwrap();
        assert!(!pull_refused(&mut state.lock().unwrap(), "s", "other"));
        assert!(pull_refused(&mut state.lock().unwrap(), "s", message));
        assert_eq!(pulled(answer).await, result);
    }
    assert!(!pull_refused(
        &mut state.lock().unwrap(),
        "s",
        clipboard_answer::BUSY
    ));
    let answer = request_pull(&mut state.lock().unwrap(), "s").unwrap();
    commands.try_recv().unwrap();
    assert_eq!(pulled(answer).await, Err(NO_ANSWER.to_owned()));
    let answer = request_pull(&mut state.lock().unwrap(), "s").unwrap();
    commands.try_recv().unwrap();
    state
        .lock()
        .unwrap()
        .session("s")
        .unwrap()
        .revoke_clipboard();
    assert_eq!(pulled(answer).await, Err(DENIED.to_owned()));
    request_pull(&mut state.lock().unwrap(), "s").unwrap();
    let mut inner = state.lock().unwrap();
    inner.session("s").unwrap().suspend_viewer(1);
    assert!(inner.viewer("s").unwrap().clipboard_pull.is_none());
}

fn image_viewer() -> (
    AppState,
    Frames,
    mpsc::Receiver<WireMessage>,
    SimulatedForeground,
) {
    let (state, frames, fg) = viewer_state();
    let (tx, commands) = mpsc::channel(4);
    {
        let mut inner = state.lock().unwrap();
        let session = inner.session("s").unwrap();
        session.info.capabilities.push(EXT_CLIPBOARD_IMAGE.into());
        session.sender = Some(tx);
    }
    (state, frames, commands, fg)
}

fn png_payload(width: u32, height: u32) -> Sensitive {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, width, height);
    encoder.set_color(png::ColorType::Rgb);
    // Keep the number of wire chunks independent of the compressor's heuristics.
    encoder.set_compression(png::Compression::NoCompression);
    let mut writer = encoder.write_header().unwrap();
    writer
        .write_image_data(&vec![23; (width * height * 3) as usize])
        .unwrap();
    writer.finish().unwrap();
    Sensitive(ClipboardPayload::from_shared_png(bytes).unwrap())
}

fn image_chunks(sequence: u64, width: u32, height: u32, size: usize) -> Vec<Vec<u8>> {
    // Exercise the wire signature, envelope and hash, not the native PNG decoder.
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend_from_slice(&width.to_be_bytes());
    png.extend_from_slice(&height.to_be_bytes());
    png.resize(size, 17);
    encode_clipboard_image_chunks(sequence, width, height, &png).unwrap()
}

#[tokio::test]
async fn an_automatic_image_cannot_answer_a_pull_requested_between_chunks() {
    let (state, _frames, _commands, _fg) = image_viewer();
    let mut images = ViewerImages::new();
    let wide = image_chunks(1, 470, 236, CLIPBOARD_IMAGE_CHUNK_BYTES + 1);
    assert!(images.push(&state, "s", &wide[0]).is_none());
    let answer = request_pull(&mut state.lock().unwrap(), "s").unwrap();
    let automatic = images.push(&state, "s", &wide[1]).unwrap();
    assert!(automatic.pull.is_none());
    assert!(automatic.commit_guard(&state, || Ok(())).is_some());
    assert!(pull_refused(
        &mut state.lock().unwrap(),
        "s",
        clipboard_answer::NOTHING
    ));
    assert_eq!(pulled(answer).await, Ok(false));
}

#[tokio::test(start_paused = true)]
async fn a_partial_image_cannot_cross_opt_in_or_claim_a_replacement_pull() {
    let (state, _frames, _commands, _fg) = image_viewer();
    let mut images = ViewerImages::new();
    let wide = image_chunks(1, 470, 236, CLIPBOARD_IMAGE_CHUNK_BYTES + 1);
    let sync = |enabled| set_session_sync(&mut state.lock().unwrap(), "v", "s", enabled).unwrap();
    let pull = || request_pull(&mut state.lock().unwrap(), "s").unwrap();

    assert!(images.push(&state, "s", &wide[0]).is_none());
    sync(false);
    sync(true);
    assert!(images.push(&state, "s", &wide[1]).is_none());

    sync(false);
    assert!(images.push(&state, "s", &wide[0]).is_none());
    let first = pull();
    assert!(images.push(&state, "s", &wide[1]).is_none());
    assert!(images.push(&state, "s", &wide[0]).is_none());
    tokio::time::advance(PULL_WAIT).await;
    let next = pull();
    assert!(first.await.is_err());
    assert!(images.push(&state, "s", &wide[1]).is_none());

    let small = image_chunks(2, 238, 143, 64);
    let manual = images.push(&state, "s", &small[0]).unwrap();
    assert!(manual.pull.is_some() && !next.is_terminated());
    assert!(manual.commit_guard(&state, || Ok(())).is_some());
    assert!(images.push(&state, "s", &small[0]).is_none());
}

#[tokio::test]
async fn a_broken_image_leaves_the_pull_open_for_the_hosts_answer() {
    let (state, _frames, _commands, _fg) = image_viewer();
    set_session_sync(&mut state.lock().unwrap(), "v", "s", false).unwrap();
    let answer = request_pull(&mut state.lock().unwrap(), "s").unwrap();
    let mut images = ViewerImages::new();
    let mut wide = image_chunks(1, 470, 236, CLIPBOARD_IMAGE_CHUNK_BYTES + 1);
    assert!(images.push(&state, "s", &wide[0]).is_none());
    *wide[1].last_mut().unwrap() ^= 1;
    assert!(images.push(&state, "s", &wide[1]).is_none());
    assert!(pull_refused(
        &mut state.lock().unwrap(),
        "s",
        clipboard_answer::BUSY
    ));
    assert_eq!(pulled(answer).await, Err(BUSY.into()));
}

#[tokio::test]
async fn a_closed_pull_cannot_admit_text_or_finish_a_partial_image() {
    let (state, _frames, _commands, _fg) = image_viewer();
    set_session_sync(&mut state.lock().unwrap(), "v", "s", false).unwrap();
    let answer = request_pull(&mut state.lock().unwrap(), "s").unwrap();
    let mut images = ViewerImages::new();
    let wide = image_chunks(1, 470, 236, CLIPBOARD_IMAGE_CHUNK_BYTES + 1);
    assert!(images.push(&state, "s", &wide[0]).is_none());
    drop(answer);
    assert!(images.push(&state, "s", &wide[1]).is_none());
    // The completed response releases its own slot without waiting ten seconds.
    let next = request_pull(&mut state.lock().unwrap(), "s").unwrap();
    drop(next);
    assert!(Incoming::admit(&state, "s", false, ClipboardPayload::Text("in".into())).is_err());
}

#[tokio::test(start_paused = true)]
async fn closed_or_expired_pulls_never_turn_into_automatic_copies() {
    let wide = image_chunks(1, 470, 236, CLIPBOARD_IMAGE_CHUNK_BYTES + 1);
    for enabled in [false, true] {
        let (state, _frames, _commands, _fg) = image_viewer();
        set_session_sync(&mut state.lock().unwrap(), "v", "s", enabled).unwrap();
        let mut images = ViewerImages::new();
        let pull = || request_pull(&mut state.lock().unwrap(), "s").unwrap();
        let text = || Incoming::admit(&state, "s", false, ClipboardPayload::Text("in".into()));

        // Cancellation before the first chunk must release the slot once
        // the reply is complete, even when automatic sharing is disabled.
        drop(pull());
        assert!(images.push(&state, "s", &wide[0]).is_none());
        assert!(images.push(&state, "s", &wide[1]).is_none());
        drop(pull());
        assert!(text().is_err());

        let expired = pull();
        tokio::time::advance(PULL_WAIT).await;
        assert!(images.push(&state, "s", &wide[0]).is_none());
        assert!(images.push(&state, "s", &wide[1]).is_none());
        assert!(expired.await.is_err());
        let expired = pull();
        tokio::time::advance(PULL_WAIT).await;
        assert!(text().is_err());
        assert!(expired.await.is_err());
        assert_eq!(text().is_ok(), enabled);
    }
}

#[tokio::test(start_paused = true)]
async fn a_queued_pull_must_still_be_live_at_native_commit() {
    let (state, _frames, _commands, _fg) = image_viewer();
    set_session_sync(&mut state.lock().unwrap(), "v", "s", false).unwrap();
    let pull = || request_pull(&mut state.lock().unwrap(), "s").unwrap();
    let inbox = Inbox::default();
    let answer = pull();
    inbox.push(Incoming::admit(&state, "s", false, ClipboardPayload::Text("in".into())).unwrap());
    tokio::time::advance(PULL_WAIT).await;
    let expired = inbox.next().await;
    assert!(expired.commit_guard(&state, || Ok(())).is_none());
    drop(answer);

    let window = pull();
    let mut images = ViewerImages::new();
    let small = image_chunks(1, 238, 143, 64);
    let image = images.push(&state, "s", &small[0]).unwrap();
    assert!(image.commit_guard(&state, || Ok(())).is_some());
    // The window can close even during the final desktop check.
    let guard = image.commit_guard(&state, || {
        drop(window);
        Ok(())
    });
    assert!(guard.is_none());
}

#[test]
fn only_automatic_write_failures_warn_the_viewer_without_clipboard_contents() {
    for error in [BUSY, INVALID] {
        assert_eq!(
            receive_warning("s", false, error).unwrap(),
            serde_json::json!({"level":"warning","message":error,"sessionId":"s"})
        );
        assert!(receive_warning("s", true, error).is_none());
    }
    for error in [DENIED, "private clipboard contents"] {
        assert!(receive_warning("s", false, error).is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn a_second_pull_is_busy_until_the_first_one_is_answered_or_expires() {
    let (state, _frames, _fg) = viewer_state();
    let (tx, mut commands) = mpsc::channel(4);
    state.lock().unwrap().session("s").unwrap().sender = Some(tx);
    let pull = || request_pull(&mut state.lock().unwrap(), "s");

    let first = pull().unwrap();
    commands.try_recv().unwrap();
    assert_eq!(pull().err(), Some(BUSY.to_owned()));
    assert!(commands.try_recv().is_err(), "the host is not asked again");
    // The answer still reaches the window that asked.
    assert!(pull_refused(
        &mut state.lock().unwrap(),
        "s",
        clipboard_answer::NOTHING
    ));
    assert_eq!(pulled(first).await, Ok(false));

    // A window that was closed meanwhile does not make its answer another one's.
    drop(pull().unwrap());
    assert_eq!(pull().err(), Some(BUSY.to_owned()));
    tokio::time::advance(PULL_WAIT).await;
    assert!(pull().is_ok());
}

#[test]
fn a_manual_pull_before_the_first_desktop_cannot_leave_an_unanswerable_request() {
    let (state, _frames, _fg) = viewer_state();
    let (tx, mut commands) = mpsc::channel(1);
    let mut inner = state.lock().unwrap();
    let viewer = inner.session("s").unwrap();
    viewer.sender = Some(tx);
    viewer.info.capabilities.push(EXT_DESKTOP_STATE.into());
    assert_eq!(request_pull(&mut inner, "s").err(), Some(BUSY.into()));
    assert!(commands.try_recv().is_err());
    let viewer = inner.session("s").unwrap();
    viewer.display_epoch = 1;
    viewer.display_acked_epoch = 1;
    request_pull(&mut inner, "s").unwrap();
    assert!(matches!(
        commands.try_recv(),
        Ok(WireMessage::SessionControl(
            ControlCommand::RequestClipboard
        ))
    ));
}

#[test]
fn a_pull_waits_for_the_ack_of_a_new_layout() {
    let (state, _frames, _fg) = viewer_state();
    let (tx, mut commands) = mpsc::channel(4);
    let mut inner = state.lock().unwrap();
    let viewer = inner.session("s").unwrap();
    viewer.sender = Some(tx);
    viewer.display_epoch = 2;
    viewer.display_acked_epoch = 1;
    // A host that sends no barriers is asked at once.
    viewer.info.capabilities.retain(|c| c != EXT_DESKTOP_STATE);
    request_pull(&mut inner, "s").unwrap();
    commands.try_recv().unwrap();

    let viewer = inner.session("s").unwrap();
    viewer.revoke_clipboard();
    viewer.info.capabilities.push(EXT_DESKTOP_STATE.into());
    assert_eq!(request_pull(&mut inner, "s").err(), Some(BUSY.to_owned()));
    assert!(commands.try_recv().is_err());
    assert!(inner.viewer("s").unwrap().clipboard_pull.is_none());
    inner.session("s").unwrap().display_acked_epoch = 2;
    request_pull(&mut inner, "s").unwrap();
    commands.try_recv().unwrap();
}

#[test]
fn session_opt_in_survives_an_unrelated_global_save_without_leaking_to_other_viewers() {
    let state = AppState::default();
    let _fg = SimulatedForeground::set(VIEWER_HWND);
    let (mut a, _a_rx) = session();
    let (mut b, _b_rx) = session();
    register_window(&mut a, "viewer-s-w0", vec![0], VIEWER_HWND);
    register_window(&mut a, "viewer-s-w1", vec![1], VIEWER_HWND + 10);
    b.info.session_id = "b".into();
    register_window(&mut b, "viewer-b-w0", vec![0], OTHER_VIEWER_HWND);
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
    let _fg = SimulatedForeground::set(VIEWER_HWND);
    let (mut viewer, _rx) = session();
    let (mut other, _other_rx) = session();
    register_window(&mut viewer, "v", vec![0], VIEWER_HWND);
    other.info.session_id = "other".into();
    register_window(&mut other, "w", vec![0], OTHER_VIEWER_HWND);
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
        assert!(pending.commit_guard(&state, || Ok(())).is_none());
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
    assert!(pending.commit_guard(&state, || Ok(())).is_none());
    assert!(admit().is_err());
}

#[test]
fn queued_text_for_a_text_only_peer_is_revoked_when_disabled_even_after_reenable() {
    let state = AppState::default();
    let (mut viewer, mut rx) = session();
    viewer.info.capabilities.clear();
    viewer.window_monitors.insert("v".into(), vec![0]);
    {
        let mut inner = state.lock().unwrap();
        inner.prefs.clipboard_auto_sync = true;
        inner.active_viewer = Some("s".into());
        inner.viewers.insert("s".into(), viewer);
    }
    let queue = |text: &str| {
        let link = Link::bind(&state.lock().unwrap(), "s", false, Operation::PasteSync).unwrap();
        let mut payload = Sensitive(ClipboardPayload::Text(text.into()));
        for frame in encode(&mut payload, false).unwrap() {
            let queued = QueuedFrame::new(&state, &link, frame);
            assert!(link.tx.try_send(queued).is_ok());
        }
    };
    queue("plain");
    let frame = rx.try_recv().unwrap().wire_if(Ok(())).unwrap();
    assert!(
        matches!(decode_wire_message(&frame).unwrap().0, WireMessage::ClipboardText {text, ..} if text == "plain")
    );
    queue("late");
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
    let allowed = || incoming.commit_guard(&state, || Ok(())).is_some();
    assert!(allowed());
    assert!(incoming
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
        inner.prefs.share_clipboard_to_viewer = true;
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
    let fg = SimulatedForeground::set(VIEWER_HWND);
    let (mut viewer, mut rx) = session();
    register_window(&mut viewer, "v", vec![0], VIEWER_HWND);
    let link = {
        let mut inner = state.lock().unwrap();
        inner.prefs.clipboard_auto_sync = true;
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
    fg.update(LOCAL_APP_HWND);
    assert!(frame.wire_if(Ok(())).is_none());
    fg.update(VIEWER_HWND);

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
    inner.prefs.share_clipboard_to_viewer = true;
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

#[test]
fn multi_pc_viewer_a_to_viewer_b_relays_text_and_image_without_echo_or_ping_pong() {
    let mut native = Native::default();
    let (mut viewer_a, _rx_a) = session();
    let (mut viewer_b, _rx_b) = session();
    let (host, _rx_h) = session();
    viewer_a.info.session_id = "viewer-a".into();
    viewer_b.info.session_id = "viewer-b".into();

    // 1. Host 1 copies text -> viewer-a receives it.
    let text_digest = digest("copied from host 1");
    native
        .received
        .remember_from(Some(101), text_digest, Some("viewer-a"), true);

    // viewer-a must NEVER echo back to Host 1 (neither Auto nor PasteSync).
    assert_eq!(
        viewer_a
            .clipboard_sent
            .check_for(
                Operation::Auto,
                "viewer-a",
                false,
                &native,
                101,
                text_digest
            )
            .unwrap_err(),
        EMPTY
    );
    assert_eq!(
        viewer_a
            .clipboard_sent
            .check_for(
                Operation::PasteSync,
                "viewer-a",
                false,
                &native,
                101,
                text_digest
            )
            .unwrap_err(),
        EMPTY
    );
    assert!(!should_auto_relay(
        &native,
        &viewer_a.clipboard_sent,
        "viewer-a",
        false,
        101,
        None
    ));

    // Incoming host role must NEVER relay viewer-a's clipboard.
    assert_eq!(
        host.clipboard_sent
            .check_for(Operation::Auto, "s", true, &native, 101, text_digest)
            .unwrap_err(),
        EMPTY
    );
    assert!(!should_auto_relay(
        &native,
        &host.clipboard_sent,
        "s",
        true,
        101,
        None
    ));

    // Focus switches to viewer-b -> auto-relay triggers once and allows both Auto & PasteSync.
    assert!(should_auto_relay(
        &native,
        &viewer_b.clipboard_sent,
        "viewer-b",
        false,
        101,
        None
    ));
    // Retry storm prevention: if seq 101 was already attempted this epoch, do not retry every poll.
    assert!(!should_auto_relay(
        &native,
        &viewer_b.clipboard_sent,
        "viewer-b",
        false,
        101,
        Some(101)
    ));
    viewer_b
        .clipboard_sent
        .check_for(
            Operation::Auto,
            "viewer-b",
            false,
            &native,
            101,
            text_digest,
        )
        .unwrap();
    viewer_b
        .clipboard_sent
        .check_for(
            Operation::PasteSync,
            "viewer-b",
            false,
            &native,
            101,
            text_digest,
        )
        .unwrap();

    // Record sent on viewer-b -> subsequent Auto, relay, and PasteSync for same (seq, digest) are 0ms skipped.
    viewer_b
        .clipboard_sent
        .record_with_seq(Operation::Auto, 101, text_digest);
    assert!(!should_auto_relay(
        &native,
        &viewer_b.clipboard_sent,
        "viewer-b",
        false,
        101,
        None
    ));
    assert_eq!(
        viewer_b
            .clipboard_sent
            .check_for(
                Operation::Auto,
                "viewer-b",
                false,
                &native,
                101,
                text_digest
            )
            .unwrap_err(),
        EMPTY
    );
    assert_eq!(
        viewer_b
            .clipboard_sent
            .check_for(
                Operation::PasteSync,
                "viewer-b",
                false,
                &native,
                101,
                text_digest
            )
            .unwrap_err(),
        EMPTY
    );

    // P2-1: Host 2 changes clipboard to Z, then Host 1 re-copies the SAME text X at a new seq (105).
    // viewer-b MUST allow relaying (105, text_digest) for both Auto (right-click paste) and PasteSync.
    native
        .received
        .remember_from(Some(105), text_digest, Some("viewer-a"), true);
    assert!(should_auto_relay(
        &native,
        &viewer_b.clipboard_sent,
        "viewer-b",
        false,
        105,
        Some(101)
    ));
    viewer_b
        .clipboard_sent
        .check_for(
            Operation::Auto,
            "viewer-b",
            false,
            &native,
            105,
            text_digest,
        )
        .unwrap();
    viewer_b
        .clipboard_sent
        .check_for(
            Operation::PasteSync,
            "viewer-b",
            false,
            &native,
            105,
            text_digest,
        )
        .unwrap();

    // 2. Host 1 copies an image -> viewer-a receives it -> viewer-b relays image once.
    let img_digest = echo_digest(&ClipboardPayload::Image(ClipboardImageData {
        width: 4,
        height: 4,
        png_bytes: b"\x89PNG\r\n\x1a\nfake-image".to_vec(),
    }));
    native
        .received
        .remember_from(Some(102), img_digest, Some("viewer-a"), true);
    assert!(should_auto_relay(
        &native,
        &viewer_b.clipboard_sent,
        "viewer-b",
        false,
        102,
        None
    ));
    viewer_b
        .clipboard_sent
        .check_for(
            Operation::PasteSync,
            "viewer-b",
            false,
            &native,
            102,
            img_digest,
        )
        .unwrap();
    viewer_b
        .clipboard_sent
        .record_with_seq(Operation::PasteSync, 102, img_digest);
    assert!(!should_auto_relay(
        &native,
        &viewer_b.clipboard_sent,
        "viewer-b",
        false,
        102,
        None
    ));
    // Switching back to viewer-a does NOT bounce the image back to Host 1.
    assert!(!should_auto_relay(
        &native,
        &viewer_a.clipboard_sent,
        "viewer-a",
        false,
        102,
        None
    ));
    assert_eq!(
        viewer_a
            .clipboard_sent
            .check_for(Operation::Auto, "viewer-a", false, &native, 102, img_digest)
            .unwrap_err(),
        EMPTY
    );
}

#[tokio::test(start_paused = true)]
async fn paste_sync_sends_local_and_other_viewer_items_but_never_echoes_or_forwards() {
    let mut native = Native::default();
    let mut sent = Sent::default();

    // 1. A local item, such as a screenshot taken while the viewer was unfocused, is sent by
    // an explicit paste chord once per sequence. A focus switch alone still never uploads it.
    let screenshot = echo_digest(&ClipboardPayload::Image(ClipboardImageData {
        width: 4,
        height: 4,
        png_bytes: b"\x89PNG\r\n\x1a\nlocal-screenshot".to_vec(),
    }));
    for (seq, local) in [(500, screenshot), (501, digest("local text"))] {
        assert!(!should_auto_relay(
            &native, &sent, "viewer-b", false, seq, None
        ));
        assert!(!native
            .received
            .blocks_auto_send(Some(seq), None, "viewer-b", false, None));
        sent.check_for(Operation::PasteSync, "viewer-b", false, &native, seq, local)
            .unwrap();
        assert_eq!(
            sent.check_for(Operation::PasteSync, "viewer-b", true, &native, seq, local)
                .unwrap_err(),
            EMPTY,
            "incoming host sessions never use PasteSync"
        );
        sent.record_with_seq(Operation::PasteSync, seq, local);
        assert_eq!(
            sent.check_for(Operation::PasteSync, "viewer-b", false, &native, seq, local)
                .unwrap_err(),
            EMPTY,
            "the same item is not uploaded twice"
        );
        // Copying the same content again is a new item.
        sent.check_for(
            Operation::PasteSync,
            "viewer-b",
            false,
            &native,
            seq + 50,
            local,
        )
        .unwrap();
    }

    // 2. Private internal path is blocked on ALL ops including PasteSync and Push.
    let secret = r"C:\Users\user\secret.txt";
    native.copy_internal(secret, || Ok(Some(200))).unwrap();
    for op in [Operation::Auto, Operation::PasteSync, Operation::Push] {
        assert_eq!(
            sent.check_for(op, "viewer-b", false, &native, 200, digest(secret))
                .unwrap_err(),
            EMPTY
        );
    }
    assert!(!should_auto_relay(
        &native, &sent, "viewer-b", false, 200, None
    ));

    // 3. Incoming host origin (from_viewer == false) MUST NOT relay via Auto or PasteSync.
    let incoming_digest = digest("from incoming viewer");
    native
        .received
        .remember_from(Some(201), incoming_digest, Some("incoming-1"), false);
    assert!(!should_auto_relay(
        &native, &sent, "viewer-b", false, 201, None
    ));
    for op in [Operation::Auto, Operation::PasteSync] {
        assert_eq!(
            sent.check_for(op, "viewer-b", false, &native, 201, incoming_digest)
                .unwrap_err(),
            EMPTY
        );
        // A clipboard manager may republish the same data under a new sequence.
        assert_eq!(
            sent.check_for(op, "viewer-b", false, &native, 251, incoming_digest)
                .unwrap_err(),
            EMPTY
        );
    }
    assert!(native
        .received
        .blocks_auto_send(Some(201), None, "viewer-b", false, None));

    // 4. Same-session origin MUST NOT echo back even AFTER ECHO_TTL expires.
    let same_session_digest = digest("copied on viewer-a");
    native
        .received
        .remember_from(Some(202), same_session_digest, Some("viewer-a"), true);
    assert_eq!(
        sent.check_for(
            Operation::PasteSync,
            "viewer-a",
            false,
            &native,
            252,
            same_session_digest
        )
        .unwrap_err(),
        EMPTY,
        "a republished echo is blocked within ECHO_TTL"
    );
    tokio::time::advance(ECHO_TTL + Duration::from_secs(5)).await;
    assert!(native
        .received
        .blocks_auto_send(Some(202), None, "viewer-a", false, None));
    // Switching to another PC after a long look still relays the current item once.
    assert!(native.received.has_viewer_relay(202, "viewer-b"));
    assert!(should_auto_relay(
        &native, &sent, "viewer-b", false, 202, None
    ));
    assert!(!native.received.has_viewer_relay(202, "viewer-a"));
    assert!(!native.received.has_viewer_relay(203, "viewer-b"));
    assert!(!native.received.has_viewer_relay(201, "viewer-b"));
    for op in [Operation::Auto, Operation::PasteSync] {
        assert_eq!(
            sent.check_for(op, "viewer-a", false, &native, 202, same_session_digest)
                .unwrap_err(),
            EMPTY
        );
    }
    // Different viewer session MAY still PasteSync that sequence after ECHO_TTL.
    sent.check_for(
        Operation::PasteSync,
        "viewer-b",
        false,
        &native,
        202,
        same_session_digest,
    )
    .unwrap();

    // 5. view_only viewer, host role, and auto-sync opt-out cannot bind Operation::PasteSync.
    let state = AppState::default();
    let mut inner = state.lock().unwrap();
    inner.prefs.clipboard_auto_sync = true;
    let (mut viewer, _rx_v) = session();
    viewer.info.session_id = "viewer-b".into();
    viewer.info.view_only = true;
    let (host, _rx_h) = session();
    inner.viewers.insert("viewer-b".into(), viewer);
    inner.incoming = Some(host);
    inner.active_viewer = Some("viewer-b".into());
    assert!(Link::bind(&inner, "viewer-b", false, Operation::PasteSync).is_err());
    assert!(Link::bind(&inner, "s", true, Operation::PasteSync).is_err());
    inner.session("viewer-b").unwrap().info.view_only = false;
    assert!(Link::bind(&inner, "viewer-b", false, Operation::PasteSync).is_ok());
    inner.prefs.clipboard_auto_sync = false;
    assert!(Link::bind(&inner, "viewer-b", false, Operation::PasteSync).is_err());
}

fn viewer_state() -> (AppState, Frames, SimulatedForeground) {
    let state = AppState::default();
    let (mut viewer, rx) = session();
    register_window(&mut viewer, "v", vec![0], VIEWER_HWND);
    let mut inner = state.lock().unwrap();
    inner.prefs.clipboard_auto_sync = true;
    inner.viewers.insert("s".into(), viewer);
    inner.activate_viewer("s");
    drop(inner);
    (state, rx, SimulatedForeground::set(VIEWER_HWND))
}

#[test]
fn delayed_render_binds_paste_and_pull_to_the_rendered_item_only() {
    let (state, _frames, _fg) = viewer_state();
    let mut inner = state.lock().unwrap();
    let mut paste = Link::bind(&inner, "s", false, Operation::PasteSync).unwrap();
    paste.paste_source = Some((1, 30));
    paste.rendered(30, 31).unwrap();
    assert_eq!(paste.paste_source, Some((1, 31)));
    assert_eq!(paste.rendered(30, 32), Err(BUSY.into()));
    assert_eq!(paste.paste_source, Some((1, 31)));

    let (mut host, _host_frames) = session();
    host.info.session_id = "host".into();
    inner.incoming = Some(host);
    inner.prefs.share_clipboard_to_viewer = true;
    let mut pull = Pull::bind(&inner, "host", 30).unwrap().0;
    pull.rendered(30, 31).unwrap();
    assert!(pull.check_with_sequence(&inner, || 31).is_ok());
    assert_eq!(
        pull.check_with_sequence(&inner, || 32).err(),
        Some(BUSY.into())
    );
    inner.incoming.as_mut().unwrap().revoke_clipboard();
    assert_eq!(
        pull.check_with_sequence(&inner, || 31).err(),
        Some(DENIED.into())
    );
}

#[tokio::test(start_paused = true)]
async fn paste_waits_only_for_the_same_screen_and_same_item() {
    let (state, _frames, _fg) = viewer_state();
    let link = {
        let mut inner = state.lock().unwrap();
        let viewer = inner.session("s").unwrap();
        viewer.info.capabilities.push(EXT_DESKTOP_STATE.into());
        viewer.display_epoch = 1;
        Link::bind(&inner, "s", false, Operation::PasteSync).unwrap()
    };
    let ready =
        async |seq| ready_for_paste(&state, &mut link.clone(), 81, Instant::now(), || seq).await;
    assert_eq!(ready(82).await, Err(BUSY.into()));
    assert_eq!(ready(81).await, Err(BUSY.into()));
    let ack = async {
        tokio::time::sleep(PASTE_RETRY / 2).await;
        state
            .lock()
            .unwrap()
            .session("s")
            .unwrap()
            .display_acked_epoch = 1;
    };
    assert_eq!(tokio::join!(ready(81), ack).0, Ok(Some(false)));

    state
        .lock()
        .unwrap()
        .session("s")
        .unwrap()
        .display_acked_epoch = 0;
    let revoke = async {
        tokio::time::sleep(PASTE_RETRY / 2).await;
        state
            .lock()
            .unwrap()
            .session("s")
            .unwrap()
            .revoke_clipboard();
    };
    assert_eq!(tokio::join!(ready(81), revoke).0, Err(DENIED.into()));
}

#[tokio::test(start_paused = true)]
async fn a_pending_clipboard_ack_does_not_delay_a_remote_file_path_paste() {
    let (state, _frames, _fg) = viewer_state();
    let mut link = {
        let mut inner = state.lock().unwrap();
        let viewer = inner.session("s").unwrap();
        viewer.info.capabilities.push(EXT_DESKTOP_STATE.into());
        viewer.clipboard_sent.suppress_sequence(82);
        Link::bind(&inner, "s", false, Operation::PasteSync).unwrap()
    };
    let start = Instant::now();
    assert_eq!(
        ready_for_paste(&state, &mut link, 82, start, || 82).await,
        Ok(None)
    );
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert_eq!(paste_candidate(&state, &link, 83), Err(BUSY.into()));
}

#[cfg(windows)]
#[tokio::test(start_paused = true)]
async fn losing_the_paste_window_cancels_the_chord_before_the_first_ack() {
    let (state, _frames, _fg) = viewer_state();
    let mut link = {
        let mut inner = state.lock().unwrap();
        inner
            .session("s")
            .unwrap()
            .info
            .capabilities
            .push(EXT_DESKTOP_STATE.into());
        Link::bind(&inner, "s", false, Operation::PasteSync).unwrap()
    };
    link.paste_source = Some((0, 82));
    let start = Instant::now();
    assert_eq!(
        ready_for_paste(&state, &mut link, 82, start, || 82).await,
        Err(DENIED.into())
    );
    assert_eq!(start.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn paste_on_a_direct_app_host_does_not_require_a_nonzero_epoch() {
    for video in [false, true] {
        let (state, _frames, _fg) = viewer_state();
        let (tx, mut commands) = mpsc::channel(1);
        let mut link = {
            let mut inner = state.lock().unwrap();
            let viewer = inner.session("s").unwrap();
            viewer.sender = Some(tx);
            viewer.info.capabilities.push(EXT_DESKTOP_STATE.into());
            viewer.first_video_received = video;
            Link::bind(&inner, "s", false, Operation::PasteSync).unwrap()
        };
        let start = Instant::now();
        let item = ready_for_paste(&state, &mut link, 82, start, || 82).await;
        assert_eq!(item, Ok(Some(false)));
        if video {
            assert_eq!(start.elapsed(), Duration::ZERO);
        } else {
            let limit = crate::viewer::INITIAL_BARRIER_WAIT;
            assert!((limit..limit + PASTE_RETRY).contains(&start.elapsed()));
        }
        let mut inner = state.lock().unwrap();
        request_pull(&mut inner, "s").unwrap();
        assert!(matches!(
            commands.try_recv(),
            Ok(WireMessage::SessionControl(
                ControlCommand::RequestClipboard
            ))
        ));
        for op in [Operation::Auto, Operation::Push, Operation::PasteSync] {
            Link::bind(&inner, "s", false, op)
                .unwrap()
                .check(&inner)
                .unwrap();
        }
    }
}

#[tokio::test(start_paused = true)]
async fn paste_crosses_only_the_initial_grant_on_the_same_connection() {
    for change in ["none", "focus", "option", "channel", "source", "locked"] {
        let (state, _frames, _fg) = viewer_state();
        let mut bind = {
            let mut inner = state.lock().unwrap();
            inner
                .session("s")
                .unwrap()
                .info
                .capabilities
                .push(EXT_DESKTOP_STATE.into());
            Link::bind(&inner, "s", false, Operation::PasteSync).unwrap()
        };
        let old_epoch = bind.epoch;
        let mut watcher = Watcher::default();
        assert!(!watcher.wants(&state, &bind, 81));
        let (tx, _rx) = channel();
        let ready = ready_for_paste(&state, &mut bind, 82, Instant::now(), || {
            if change == "source" {
                83
            } else {
                82
            }
        });
        let announce = async {
            tokio::time::sleep(PASTE_RETRY / 2).await;
            let mut inner = state.lock().unwrap();
            let s = inner.session("s").unwrap();
            s.revoke_clipboard();
            s.display_epoch = 1;
            s.clipboard_screen = Screen::FirstDefault(old_epoch);
            s.display_acked_epoch = 1;
            match change {
                "focus" => {
                    inner.activate_viewer("other");
                    inner.activate_viewer("s");
                }
                "option" => {
                    s.revoke_clipboard();
                    s.revoke_clipboard();
                }
                "channel" => s.clipboard = Some(tx),
                "locked" => s.info.active_desktop = DesktopKind::Winlogon,
                _ => {}
            }
        };
        let result = tokio::join!(ready, announce).0;
        if change == "none" {
            assert_eq!(result, Ok(Some(false)));
            assert_eq!(bind.display_epoch, 1);
            let auto = Link::bind(&state.lock().unwrap(), "s", false, Operation::Auto).unwrap();
            assert!(watcher.wants(&state, &auto, 82));
            assert!(!watcher.wants(&state, &auto, 82));
        } else {
            assert!(result.is_err(), "{change}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn first_desktop_notice_between_poll_and_prepare_retries_only_the_live_copy() {
    for revoke in [false, true] {
        let (state, _frames, _fg) = viewer_state();
        let mut watcher = Watcher::default();
        let old = {
            let mut inner = state.lock().unwrap();
            inner
                .session("s")
                .unwrap()
                .info
                .capabilities
                .push(EXT_DESKTOP_STATE.into());
            Link::bind(&inner, "s", false, Operation::Auto).unwrap()
        };
        assert!(!watcher.wants(&state, &old, 81));
        assert!(watcher.wants(&state, &old, 82));
        let current = {
            let mut inner = state.lock().unwrap();
            let s = inner.session("s").unwrap();
            s.revoke_clipboard();
            s.clipboard_screen = Screen::FirstDefault(old.epoch);
            s.display_epoch = 1;
            s.display_acked_epoch = 1;
            let failure = old.check(&inner).err().unwrap();
            assert_eq!(failure, BUSY);
            assert_eq!(
                watcher.unsent.finished((old.epoch, 82), &Err(failure)),
                None
            );
            if revoke {
                inner.session("s").unwrap().revoke_clipboard();
            }
            Link::bind(&inner, "s", false, Operation::Auto).unwrap()
        };
        assert_eq!(watcher.wants(&state, &current, 82), !revoke);
        assert_eq!(
            watcher.unsent.finished((current.epoch, 82), &Ok(true)),
            None
        );
        assert!(!watcher.wants(&state, &current, 82));
    }
}

#[tokio::test]
async fn viewer_uploads_wait_for_each_layout_ack_without_losing_the_copy() {
    let (state, mut rx, _fg) = viewer_state();
    let bind = |op| Link::bind(&state.lock().unwrap(), "s", false, op).unwrap();
    let mut watcher = Watcher::default();
    let native = Native::default();
    {
        let mut inner = state.lock().unwrap();
        let viewer = inner.session("s").unwrap();
        viewer.info.capabilities.push(EXT_DESKTOP_STATE.into());
    }

    // Connected, before the first desktop notice. Both epochs are zero.
    let initial = bind(Operation::Auto);
    assert!(!watcher.wants(&state, &initial, 80));
    let paste = bind(Operation::PasteSync);
    assert_eq!(paste_candidate(&state, &paste, 80), Err(BUSY.into()));
    for op in [Operation::Auto, Operation::PasteSync, Operation::Push] {
        let link = bind(op);
        let inner = state.lock().unwrap();
        assert_eq!(link.check(&inner).err().as_deref(), Some(BUSY));
    }

    for (epoch, seq, text, op) in [
        (1, 81, "first copy", Operation::Auto),
        (2, 82, "second copy", Operation::PasteSync),
    ] {
        {
            let mut inner = state.lock().unwrap();
            let viewer = inner.session("s").unwrap();
            viewer.display_epoch = epoch;
            viewer.revoke_clipboard();
        }
        let auto = bind(Operation::Auto);
        let paste = bind(Operation::PasteSync);
        let key = (seq, digest(text));
        let admit = |link| admit_upload(&mut state.lock().unwrap(), link, &native, seq, key.1);
        let queue = async |link: &Link| {
            let frames = vec![Zeroizing::new(vec![1])];
            enqueue(&state, link, frames, key, || Ok(())).await
        };

        assert!(!watcher.wants(&state, &auto, seq - 1));
        assert!(watcher.wants(&state, &auto, seq));
        let attempt = admit(&auto).map(|()| true);
        assert_eq!(attempt, Err(BUSY.into()));
        assert_eq!(watcher.unsent.finished((auto.epoch, seq), &attempt), None);
        assert_eq!(paste_candidate(&state, &paste, seq), Err(BUSY.into()));
        for link in [&auto, &paste, &bind(Operation::Push)] {
            assert_eq!(queue(link).await.unwrap_err(), BUSY);
        }
        assert!(rx.is_empty());

        {
            let mut inner = state.lock().unwrap();
            inner.session("s").unwrap().display_acked_epoch = epoch;
        }
        assert_eq!(paste_candidate(&state, &paste, seq), Ok(Some(false)));
        assert!(watcher.wants(&state, &auto, seq));
        let link = bind(op);
        admit(&link).unwrap();
        let wait = queue(&link).await.unwrap();
        let frame = rx.try_recv().unwrap();
        let (_, signal) = frame.outgoing_if_current(Ok(()), || 0).unwrap();
        signal.unwrap().raise();
        if op == Operation::PasteSync {
            wait.unwrap().confirm(&state, &link, seq).await.unwrap();
        } else {
            assert_eq!(watcher.unsent.finished((auto.epoch, seq), &Ok(true)), None);
            assert!(!watcher.wants(&state, &auto, seq));
        }
        assert_eq!(paste_candidate(&state, &paste, seq), Ok(Some(true)));
        assert_eq!(admit(&auto).unwrap_err(), EMPTY);
        admit(&bind(Operation::Push)).unwrap();
    }
    let inner = state.lock().unwrap();
    assert_eq!(initial.check(&inner).err().as_deref(), Some(DENIED));
}

#[test]
fn legacy_viewers_and_hosts_do_not_wait_for_viewer_layout_acks() {
    let (state, _frames, _fg) = viewer_state();
    let mut inner = state.lock().unwrap();
    let (mut host, _host_frames) = session();
    host.info.capabilities.push(EXT_DESKTOP_STATE.into());
    inner.incoming = Some(host);
    inner.prefs.share_clipboard_to_viewer = true;
    for epoch in [0, 2] {
        inner.viewers.get_mut("s").unwrap().display_epoch = epoch;
        inner.incoming.as_mut().unwrap().display_epoch = epoch;
        for host in [false, true] {
            for op in [Operation::Auto, Operation::Push] {
                let link = Link::bind(&inner, "s", host, op).unwrap();
                link.check(&inner).unwrap();
            }
        }
        Link::bind(&inner, "s", false, Operation::PasteSync)
            .unwrap()
            .check(&inner)
            .unwrap();
    }
}

// An automatic relay is followed by a fence, as a paste chord does.
#[tokio::test(start_paused = true)]
async fn paste_waits_until_the_last_image_chunk_is_flushed_and_the_key_follows_it() {
    use crate::{state::PointerMotion, transport};
    use tailnet_desk_protocol::{InputEvent, MAX_FRAME_PAYLOAD_BYTES};

    for op in [Operation::PasteSync, Operation::Auto] {
        let (state, frames, _commands, _fg) = image_viewer();
        let link = {
            let mut inner = state.lock().unwrap();
            inner.prefs.clipboard_auto_sync = false;
            set_session_sync(&mut inner, "v", "s", true).unwrap();
            Link::bind(&inner, "s", false, op).unwrap()
        };
        let mut payload = png_payload(512, 384);
        let key = (77, echo_digest(&payload.0));
        let native = Native::default();
        admit_upload(&mut state.lock().unwrap(), &link, &native, key.0, key.1).unwrap();
        let wires = encode(&mut payload, link.images(&state).unwrap()).unwrap();
        assert!(wires.len() > 1);

        // Even the shortest re-split tail has a 12-byte header and a 60-byte
        // image envelope. It must not fit in the socket before the peer reads it.
        let (mut socket, mut peer) = tokio::io::duplex(64);
        let (commands, outgoing) = mpsc::channel(4);
        let writer = tokio::spawn(async move {
            transport::viewer_write_with(
                outgoing,
                Arc::<PointerMotion>::default(),
                frames,
                &mut socket,
                |_| false,
                |frame: QueuedFrame| frame.outgoing_if_current(Ok(()), || 0),
            )
            .await
        });
        let chord = InputEvent::Key {
            scancode: 0x2f,
            extended: false,
            pressed: true,
            virtual_key: None,
        };
        let flushed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done = flushed.clone();
        let sent_key = chord.clone();
        let paste = async {
            let wait = enqueue(&state, &link, wires, key, || Ok(())).await.unwrap();
            assert!(state
                .lock()
                .unwrap()
                .viewer("s")
                .unwrap()
                .clipboard_sent
                .was_sent_sequence(77));
            if op == Operation::PasteSync {
                wait.unwrap().confirm(&state, &link, key.0).await.unwrap();
            } else {
                assert!(wait.is_none(), "only a paste upload waits for its flush");
                let paste =
                    Link::bind(&state.lock().unwrap(), "s", false, Operation::PasteSync).unwrap();
                fence(&state, &paste, key.0).await.unwrap();
            }
            done.store(true, Ordering::SeqCst);
            commands.send(WireMessage::Input(sent_key)).await.unwrap();
        };
        let read = async {
            let mut assembler = ClipboardImageAssembler::new();
            let mut image = None;
            loop {
                let bytes = transport::packet(&mut peer, MAX_FRAME_PAYLOAD_BYTES)
                    .await
                    .unwrap();
                if is_clipboard_image_frame(&bytes) {
                    assert!(image.is_none());
                    image = assembler.push_wire_frame(&bytes).unwrap();
                    if image.is_none() {
                        // Let the paste side observe any early signal.
                        tokio::time::sleep(Duration::from_millis(1)).await;
                        assert!(!flushed.load(Ordering::SeqCst), "returned before the flush");
                    }
                    continue;
                }
                match decode_wire_message(&bytes).unwrap().0 {
                    WireMessage::Ping { .. } => {}
                    WireMessage::Input(event) => {
                        assert_eq!(event, chord);
                        break image.expect("the key overtook the image").png_bytes;
                    }
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
        };
        let ((), received) = timeout(Duration::from_secs(20), async { tokio::join!(paste, read) })
            .await
            .unwrap();
        assert_eq!(
            ClipboardPayload::from_shared_png(received).unwrap(),
            payload.0
        );
        writer.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn a_first_image_paste_cannot_pass_a_discarded_or_refused_upload() {
    use tailnet_desk_protocol::InputEvent;

    let chord =
        [(0x1d, true), (0x2f, true), (0x2f, false), (0x1d, false)].map(|(scancode, pressed)| {
            InputEvent::Key {
                scancode,
                extended: false,
                pressed,
                virtual_key: None,
            }
        });
    for (refusal, late_reply) in [
        (None, false),
        (Some(clipboard_answer::BUSY), false),
        (Some(clipboard_answer::REFUSED), false),
        (Some(clipboard_answer::REFUSED), true),
    ] {
        let (state, mut frames, mut commands, _fg) = image_viewer();
        let deliver = |ready: R<()>| -> R<()> {
            ready?;
            let mut inner = state.lock()?;
            let viewer = inner.session("s")?;
            for event in &chord {
                viewer.send_input(event.clone())?;
            }
            Ok(())
        };
        let bind = |op| Link::bind(&state.lock().unwrap(), "s", false, op).unwrap();
        let auto = bind(Operation::Auto);
        let mut payload = png_payload(4, 3);
        let key = (77, echo_digest(&payload.0));
        let wires = encode(&mut payload, auto.images(&state).unwrap()).unwrap();
        drop(enqueue(&state, &auto, wires, key, || Ok(())).await.unwrap());

        // A quick opt-out and opt-in leaves the old upload in front of a new, valid chord.
        if refusal.is_none() {
            for enabled in [false, true] {
                set_session_sync(&mut state.lock().unwrap(), "v", "s", enabled).unwrap();
            }
        }
        let paste = bind(Operation::PasteSync);
        assert_eq!(paste_candidate(&state, &paste, key.0), Ok(Some(true)));
        let writer = async {
            let image = frames.try_recv().unwrap();
            let barrier = timeout(FLUSH_TIMEOUT, frames.recv())
                .await
                .unwrap()
                .unwrap();
            let outgoing = image.outgoing_if_current(Ok(()), || key.0);
            if let Some(answer) = refusal {
                let (wire, signal) = outgoing.unwrap();
                assert!(is_clipboard_image_frame(&wire));
                signal.unwrap().raise();
                if late_reply {
                    let pull = request_pull(&mut state.lock().unwrap(), "s").unwrap();
                    assert!(matches!(
                        commands.try_recv(),
                        Ok(WireMessage::SessionControl(
                            ControlCommand::RequestClipboard
                        ))
                    ));
                    let mut images = ViewerImages::new();
                    let reply = image_chunks(1, 470, 236, CLIPBOARD_IMAGE_CHUNK_BYTES + 1);
                    assert!(images.push(&state, "s", &reply[0]).is_none());
                    pull_refused(&mut state.lock().unwrap(), "s", answer);
                    assert_eq!(pulled(pull).await, Err(DENIED.into()));
                    assert!(
                        images.push(&state, "s", &reply[1]).is_none(),
                        "late reply published before the paste fence"
                    );
                } else {
                    pull_refused(&mut state.lock().unwrap(), "s", answer);
                }
            } else {
                assert!(outgoing.is_none());
            }
            let (wire, signal) = barrier.outgoing_if_current(Ok(()), || key.0).unwrap();
            assert!(wire.is_empty());
            signal.unwrap().raise();
        };
        let (result, ()) = tokio::join!(fence(&state, &paste, key.0), writer);
        let result = deliver(result);
        assert!(commands.is_empty(), "failed upload allowed a stale paste");
        assert_eq!(result, Err(DENIED.into()));

        // The very same image is eligible again, without copying text or reconnecting.
        assert_eq!(paste_candidate(&state, &paste, key.0), Ok(Some(false)));
        let native = Native::default();
        admit_upload(&mut state.lock().unwrap(), &paste, &native, key.0, key.1).unwrap();
        let wires = encode(&mut payload, paste.images(&state).unwrap()).unwrap();
        let wait = enqueue(&state, &paste, wires, key, || Ok(()))
            .await
            .unwrap()
            .expect("paste receipt");
        let queued = frames.try_recv().unwrap();
        let (wire, signal) = queued.outgoing_if_current(Ok(()), || key.0).unwrap();
        let mut assembler = ClipboardImageAssembler::new();
        let received = assembler.push_wire_frame(&wire).unwrap().unwrap();
        assert!(
            ClipboardPayload::from_shared_png(received.png_bytes).unwrap() == payload.0,
            "retry delivered a different image"
        );
        assert!(frames.is_empty(), "retry queued more than one image");
        assert_eq!(
            check_paste_upload(&state, &paste, key.0),
            Err(DENIED.into()),
            "retry became eligible before flush"
        );
        assert!(commands.is_empty(), "paste preceded the retry flush");
        signal.unwrap().raise();
        deliver(wait.confirm(&state, &paste, key.0).await).expect("retry blocked after flush");
        for (index, expected) in chord.iter().enumerate() {
            assert!(
                matches!(commands.try_recv(), Ok(WireMessage::Input(event)) if &event == expected),
                "retry chord diverged at event {index}"
            );
        }
        assert!(commands.is_empty(), "extra input after retry chord");
    }
}

#[tokio::test(start_paused = true)]
async fn late_image_cancellation_only_retires_its_own_paste() -> R<()> {
    for retry in [None, Some(77), Some(78)] {
        let (state, mut frames, _commands, _fg) = image_viewer();
        let mut image = png_payload(4, 3);
        let digest = echo_digest(&image.0);
        let native = Native::default();
        let paste = Link::bind(&*state.lock()?, "s", false, Operation::PasteSync)?;
        let wires = encode(&mut image, paste.images(&state)?)?;
        let wait = enqueue(&state, &paste, wires, (77, digest), || Ok(()))
            .await?
            .expect("paste receipt");
        let old = frames.try_recv().expect("original image");
        let Some(seq) = retry else {
            // The socket fails after dequeue, before a disconnect notification.
            let (_, signal) = old.outgoing_if_current(Ok(()), || 77).expect("admitted");
            drop(signal);
            assert_eq!(wait.confirm(&state, &paste, 77).await, Err(DENIED.into()));
            admit_upload(&mut *state.lock()?, &paste, &native, 77, digest)?;
            continue;
        };

        // A manual resend wins before the old frame is rejected. Its paste
        // must remain blocked until the new final byte is actually flushed.
        let push = Link::bind(&*state.lock()?, "s", false, Operation::Push)?;
        admit_upload(&mut *state.lock()?, &push, &native, seq, digest)?;
        let wires = encode(&mut image, push.images(&state)?)?;
        let manual = enqueue(&state, &push, wires, (seq, digest), || Ok(())).await?;
        assert!(manual.is_none());
        assert!(old.outgoing_if_current(Err(DENIED.into()), || 77).is_none());
        assert_eq!(check_paste_upload(&state, &paste, seq), Err(DENIED.into()));

        let next = frames.try_recv().expect("replacement image");
        let (wire, signal) = next.outgoing_if_current(Ok(()), || seq).expect("admitted");
        assert!(is_clipboard_image_frame(&wire));
        signal.expect("replacement flush").raise();
        assert_eq!(wait.confirm(&state, &paste, 77).await, Err(DENIED.into()));
        check_paste_upload(&state, &paste, seq)?;
        let auto = Link::bind(&*state.lock()?, "s", false, Operation::Auto)?;
        assert_eq!(
            admit_upload(&mut *state.lock()?, &auto, &native, seq + 1, digest),
            Err(EMPTY.into())
        );
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_discarded_upload_fails_the_paste_wait_and_can_be_sent_again() {
    let (state, mut rx, _fg) = viewer_state();
    let (mut other, _other_rx) = session();
    other.info.session_id = "b".into();
    state.lock().unwrap().viewers.insert("b".into(), other);
    let was_sent = || {
        let inner = state.lock().unwrap();
        inner
            .viewer("s")
            .unwrap()
            .clipboard_sent
            .was_sent_sequence(9)
    };
    let bind = || Link::bind(&state.lock().unwrap(), "s", false, Operation::PasteSync).unwrap();
    async fn upload(state: &AppState, link: Link) -> oneshot::Receiver<()> {
        let wires = vec![Zeroizing::new(vec![1]), Zeroizing::new(vec![2])];
        enqueue(state, &link, wires, (9, digest("item")), || Ok(()))
            .await
            .unwrap()
            .expect("paste receipt")
            .flushed
    }

    // The viewer loses focus while the upload is still queued.
    let flushed = upload(&state, bind()).await;
    assert!(was_sent());
    state.lock().unwrap().activate_viewer("b");
    for _ in 0..2 {
        assert!(rx.try_recv().unwrap().wire_if(Ok(())).is_none());
    }
    assert!(flushed.await.is_err());
    assert!(!was_sent());

    state.lock().unwrap().activate_viewer("s");
    let flushed = upload(&state, bind()).await;
    let (first, signal) = rx
        .try_recv()
        .unwrap()
        .outgoing_if_current(Ok(()), || 0)
        .unwrap();
    assert_eq!(first.as_slice(), &[1]);
    assert!(signal.is_none(), "only the final frame reports the flush");
    let (last, signal) = rx
        .try_recv()
        .unwrap()
        .outgoing_if_current(Ok(()), || 0)
        .unwrap();
    assert_eq!(last.as_slice(), &[2]);
    signal.unwrap().raise();
    flushed.await.unwrap();
    assert!(was_sent());

    // Nothing drains the queue, so the wait for earlier uploads is bounded.
    let start = Instant::now();
    assert_eq!(fence(&state, &bind(), 9).await.unwrap_err(), BUSY);
    assert_eq!(start.elapsed(), FLUSH_TIMEOUT);
}

#[tokio::test]
async fn an_upload_that_went_with_the_connection_can_be_sent_again() {
    let (state, mut rx, _fg) = viewer_state();
    let item = digest("item");
    let reconnect = || {
        let mut inner = state.lock().unwrap();
        inner.session("s").unwrap().clipboard_sent.connection_lost();
    };
    let copy_again = || {
        let inner = state.lock().unwrap();
        let sent = &inner.viewer("s").unwrap().clipboard_sent;
        sent.check_for(Operation::Auto, "s", false, &Native::default(), 10, item)
    };
    let upload = || async {
        let link = Link::bind(&state.lock().unwrap(), "s", false, Operation::Auto).unwrap();
        let wires = vec![Zeroizing::new(vec![1]), Zeroizing::new(vec![2])];
        let _ = enqueue(&state, &link, wires, (9, item), || Ok(())).await;
    };

    // Lost in the queue.
    upload().await;
    assert_eq!(copy_again().unwrap_err(), EMPTY);
    while rx.try_recv().is_ok() {}
    reconnect();
    copy_again().unwrap();

    // Lost between the two frames.
    upload().await;
    let mut frame = || {
        let queued = rx.try_recv().unwrap();
        queued.outgoing_if_current(Ok(()), || 0).unwrap().1
    };
    assert!(frame().is_none());
    drop(frame());
    reconnect();
    copy_again().unwrap();

    // Delivered before the connection dropped, so nothing goes by itself.
    upload().await;
    assert!(frame().is_none());
    frame().unwrap().raise();
    reconnect();
    assert_eq!(copy_again().unwrap_err(), EMPTY);
    // Nor with a paste: that PC may hold something newer by now.
    let inner = state.lock().unwrap();
    let sent = &inner.viewer("s").unwrap().clipboard_sent;
    let paste = |seq| {
        let native = Native::default();
        sent.check_for(Operation::PasteSync, "s", false, &native, seq, item)
    };
    assert_eq!(paste(9).unwrap_err(), EMPTY);
    // A copy made here since then goes with it.
    paste(10).unwrap();
}

/// Another program held the clipboard of the other PC. The same content can be pasted
/// afterwards without copying it again.
#[tokio::test]
async fn a_paste_sends_content_again_that_the_other_pc_could_not_take() {
    let (state, mut rx, _fg) = viewer_state();
    let (tx, _commands) = mpsc::channel(4);
    state.lock().unwrap().session("s").unwrap().sender = Some(tx);
    let item = digest("item");
    let bind = || Link::bind(&state.lock().unwrap(), "s", false, Operation::PasteSync).unwrap();
    // `Some(false)`: the next paste sends it.
    let sent = || paste_candidate(&state, &bind(), 9).unwrap();
    let answer = |message| pull_refused(&mut state.lock().unwrap(), "s", message);
    let queue = || async {
        let wires = vec![Zeroizing::new(vec![1])];
        let _ = enqueue(&state, &bind(), wires, (9, item), || Ok(())).await;
    };
    let mut deliver = || {
        let queued = rx.try_recv().unwrap();
        let (_, signal) = queued.outgoing_if_current(Ok(()), || 0).unwrap();
        signal.unwrap().raise();
    };

    assert_eq!(sent(), Some(false));
    queue().await;
    // An answer that comes before it has left is about something older.
    assert!(!answer(clipboard_answer::BUSY));
    assert_eq!(sent(), Some(true));
    deliver();
    assert_eq!(sent(), Some(true));
    assert!(!answer(clipboard_answer::BUSY), "the user is told as well");
    assert_eq!(sent(), Some(false));
    {
        let inner = state.lock().unwrap();
        let record = &inner.viewer("s").unwrap().clipboard_sent;
        // It came from another viewer, so it also went by itself before.
        let mut native = Native::default();
        native
            .received
            .remember_from(Some(9), item, Some("other"), true);
        let check = |op| record.check_for(op, "s", false, &native, 9, item);
        check(Operation::PasteSync).unwrap();
        assert_eq!(check(Operation::Auto).unwrap_err(), EMPTY);
        // The user looked at the other viewer in between, which starts a new epoch.
        assert!(!should_auto_relay(&native, record, "s", false, 9, None));
        assert!(should_auto_relay(
            &native,
            &Sent::default(),
            "s",
            false,
            9,
            None
        ));
        // Copied here: the same copy does not go by itself again, but a new one does.
        let auto =
            |seq| record.check_for(Operation::Auto, "s", false, &Native::default(), seq, item);
        assert_eq!(auto(9).unwrap_err(), EMPTY);
        auto(10).unwrap();
    }

    // This time it works. A pull that fails later says nothing about the upload.
    queue().await;
    deliver();
    let pull = request_pull(&mut state.lock().unwrap(), "s").unwrap();
    assert!(answer(clipboard_answer::BUSY));
    assert_eq!(pulled(pull).await, Err(BUSY.to_owned()));
    assert_eq!(sent(), Some(true));
    // It has the content now, so a new copy of it is no news.
    let again = state
        .lock()
        .unwrap()
        .viewer("s")
        .unwrap()
        .clipboard_sent
        .check_for(Operation::Auto, "s", false, &Native::default(), 10, item);
    assert_eq!(again.unwrap_err(), EMPTY);

    // Both fail. The first answer goes to the pull, whichever it was meant for.
    let pull = request_pull(&mut state.lock().unwrap(), "s").unwrap();
    assert!(answer(clipboard_answer::BUSY));
    assert_eq!(pulled(pull).await, Err(BUSY.to_owned()));
    assert!(answer(clipboard_answer::NOTHING));
    assert_eq!(sent(), Some(false));

    // By the time the connection is back, that PC may hold something newer.
    let mut inner = state.lock().unwrap();
    inner.session("s").unwrap().clipboard_sent.connection_lost();
    drop(inner);
    assert_eq!(sent(), Some(true));
}

async fn delivered_push(state: &AppState, frames: &mut Frames, seq: u32) {
    let link = Link::bind(&state.lock().unwrap(), "s", false, Operation::Push).unwrap();
    let mut payload = png_payload(4, 3);
    let wires = encode(&mut payload, link.images(state).unwrap()).unwrap();
    let key = (seq, echo_digest(&payload.0));
    let flushed = enqueue(state, &link, wires, key, || Ok(())).await.unwrap();
    drop(flushed);
    let queued = frames.try_recv().unwrap();
    let (_, signal) = queued.outgoing_if_current(Ok(()), || 0).unwrap();
    signal.unwrap().raise();
}

#[tokio::test(start_paused = true)]
async fn a_first_image_reply_after_refusal_is_verified_but_never_published() {
    let (state, mut frames, _commands, _fg) = image_viewer();
    set_session_sync(&mut state.lock().unwrap(), "v", "s", false).unwrap();
    let push = Link::bind(&state.lock().unwrap(), "s", false, Operation::Push).unwrap();
    let mut images = ViewerImages::new();
    let mut reply = png_payload(256, 192);
    let sent = |seq| {
        let inner = state.lock().unwrap();
        inner.viewer("s").unwrap().clipboard_sent.has_for_paste(seq)
    };
    for (seq, corrupt) in [(9, true), (10, false)] {
        delivered_push(&state, &mut frames, seq).await;
        let answer = request_pull(&mut state.lock().unwrap(), "s").unwrap();
        assert!(pull_refused(
            &mut state.lock().unwrap(),
            "s",
            clipboard_answer::REFUSED
        ));
        assert_eq!(pulled(answer).await, Err(DENIED.into()));

        // Only a complete manual reply proves that the refusal was for our upload.
        let mut wire = encode(&mut reply, push.images(&state).unwrap()).unwrap();
        assert!(images.push(&state, "s", &wire[0]).is_none());
        assert!(sent(seq));
        if corrupt {
            *wire[1].last_mut().unwrap() ^= 1;
        }
        assert!(images.push(&state, "s", &wire[1]).is_none());
        assert_eq!(sent(seq), corrupt);
    }

    // A new, explicit request can still receive the first image with auto-sync off.
    let _answer = request_pull(&mut state.lock().unwrap(), "s").unwrap();
    let wire = encode(&mut reply, push.images(&state).unwrap()).unwrap();
    assert!(images.push(&state, "s", &wire[0]).is_none());
    let incoming = images.push(&state, "s", &wire[1]).unwrap();
    assert_eq!(incoming.payload.0, reply.0);
    assert!(incoming.commit_guard(&state, || Ok(())).is_some());
}

#[tokio::test(start_paused = true)]
async fn an_interleaved_image_refusal_only_retires_the_original_upload() {
    let (state, mut frames, _commands, _fg) = image_viewer();
    let mut images = ViewerImages::new();
    let wide = image_chunks(1, 470, 236, CLIPBOARD_IMAGE_CHUNK_BYTES + 1);
    for newer in [false, true] {
        delivered_push(&state, &mut frames, 9).await;
        let answer = request_pull(&mut state.lock().unwrap(), "s").unwrap();
        assert!(images.push(&state, "s", &wide[0]).is_none());
        assert!(pull_refused(
            &mut state.lock().unwrap(),
            "s",
            clipboard_answer::BUSY
        ));
        assert_eq!(pulled(answer).await, Err(BUSY.into()));
        if newer {
            delivered_push(&state, &mut frames, 10).await;
        }
        assert!(images.push(&state, "s", &wide[1]).is_none());
        let inner = state.lock().unwrap();
        let sent = &inner.viewer("s").unwrap().clipboard_sent;
        assert_eq!(sent.has_for_paste(if newer { 10 } else { 9 }), newer);
    }
}

#[tokio::test(start_paused = true)]
async fn refused_pull_content_cannot_overwrite_or_reject_a_newer_copy() {
    let (state, mut frames, _commands, _fg) = image_viewer();
    let refuse = || {
        let answer = request_pull(&mut state.lock().unwrap(), "s").unwrap();
        assert!(pull_refused(
            &mut state.lock().unwrap(),
            "s",
            clipboard_answer::REFUSED
        ));
        answer
    };
    let text = || Incoming::admit(&state, "s", false, ClipboardPayload::Text("in".into()));
    let sent = |seq| {
        let inner = state.lock().unwrap();
        inner.viewer("s").unwrap().clipboard_sent.has_for_paste(seq)
    };
    set_session_sync(&mut state.lock().unwrap(), "v", "s", false).unwrap();
    delivered_push(&state, &mut frames, 9).await;
    assert_eq!(pulled(refuse()).await, Err(DENIED.into()));
    assert!(text().is_err());
    assert!(!sent(9));

    delivered_push(&state, &mut frames, 10).await;
    assert_eq!(pulled(refuse()).await, Err(DENIED.into()));
    delivered_push(&state, &mut frames, 11).await;
    assert!(text().is_err());
    assert!(sent(11));

    assert_eq!(pulled(refuse()).await, Err(DENIED.into()));
    tokio::time::advance(PULL_WAIT).await;
    assert!(text().is_err());
    assert!(sent(11));

    set_session_sync(&mut state.lock().unwrap(), "v", "s", true).unwrap();
    delivered_push(&state, &mut frames, 12).await;
    assert_eq!(pulled(refuse()).await, Err(DENIED.into()));
    let automatic = text().unwrap();
    assert!(automatic.pull.is_none());
    assert!(automatic.commit_guard(&state, || Ok(())).is_some());
    assert!(sent(12));
}

#[tokio::test(start_paused = true)]
async fn a_late_nothing_cannot_refuse_an_unrelated_upload() {
    let (state, mut frames, _commands, _fg) = image_viewer();
    let link = Link::bind(&state.lock().unwrap(), "s", false, Operation::Auto).unwrap();
    let pull = || request_pull(&mut state.lock().unwrap(), "s").unwrap();
    let answer = |message| pull_refused(&mut state.lock().unwrap(), "s", message);
    let sent = |seq| {
        let inner = state.lock().unwrap();
        inner.viewer("s").unwrap().clipboard_sent.has_for_paste(seq)
    };
    let mut deliver = async |seq| {
        let wires = vec![Zeroizing::new(vec![1])];
        let key = (seq, digest("item"));
        let flushed = enqueue(&state, &link, wires, key, || Ok(())).await.unwrap();
        drop(flushed);
        let queued = frames.try_recv().unwrap();
        let (_, signal) = queued.outgoing_if_current(Ok(()), || 0).unwrap();
        signal.unwrap().raise();
    };

    deliver(9).await;
    drop(pull());
    assert!(answer(clipboard_answer::NOTHING));
    assert!(sent(9));
    assert_eq!(pulled(pull()).await, Err(NO_ANSWER.to_owned()));
    assert!(answer(clipboard_answer::NOTHING));
    assert!(sent(9));

    // The first BUSY could be about upload 9, but cannot be about upload 10.
    let live = pull();
    assert!(answer(clipboard_answer::BUSY));
    assert_eq!(pulled(live).await, Err(BUSY.into()));
    deliver(10).await;
    assert!(answer(clipboard_answer::NOTHING));
    assert!(sent(10));

    // Both hosts can explicitly refuse an upload, including after a pull.
    let live = pull();
    assert!(answer(clipboard_answer::NOTHING));
    assert_eq!(pulled(live).await, Ok(false));
    assert!(sent(10));
    assert!(answer(clipboard_answer::REFUSED));
    assert!(!sent(10));
}

#[tokio::test(start_paused = true)]
async fn only_a_waiting_pull_can_consume_an_upload_refusal() {
    let (state, mut frames, _commands, _fg) = image_viewer();
    let link = Link::bind(&state.lock().unwrap(), "s", false, Operation::Auto).unwrap();
    let item = digest("item");
    let native = Native::default();
    let pull = || request_pull(&mut state.lock().unwrap(), "s").unwrap();
    let copy = |seq| admit_upload(&mut state.lock().unwrap(), &link, &native, seq, item);
    let mut deliver = async |seq| {
        copy(seq).unwrap();
        let wires = vec![Zeroizing::new(vec![1])];
        drop(
            enqueue(&state, &link, wires, (seq, item), || Ok(()))
                .await
                .unwrap(),
        );
        let queued = frames.try_recv().unwrap();
        let (_, flushed) = queued.outgoing_if_current(Ok(()), || 0).unwrap();
        flushed.unwrap().raise();
    };
    let refused = |seq, message| {
        // A second copy made before the refusal must not be lost either.
        assert_eq!(copy(seq + 1).unwrap_err(), EMPTY);
        let mut inner = state.lock().unwrap();
        let handled = pull_refused(&mut inner, "s", message);
        assert_eq!(handled, message != clipboard_answer::BUSY);
        let sent = &mut inner.session("s").unwrap().clipboard_sent;
        assert!(!sent.has_for_paste(seq));
        assert!(sent.take_due((link.epoch, seq + 1)));
        drop(inner);
        copy(seq + 1).unwrap();
    };

    assert_eq!(pulled(pull()).await, Err(NO_ANSWER.to_owned()));
    deliver(9).await;
    refused(9, clipboard_answer::BUSY);

    // The timeout and a closed receiver are independent.
    let overdue = pull();
    tokio::time::advance(PULL_WAIT).await;
    deliver(11).await;
    refused(11, clipboard_answer::REFUSED);
    assert!(overdue.await.is_err());

    drop(pull());
    deliver(13).await;
    refused(13, clipboard_answer::BUSY);

    // A live window still gets the first answer, not the upload.
    let live = pull();
    deliver(15).await;
    assert!(pull_refused(
        &mut state.lock().unwrap(),
        "s",
        clipboard_answer::BUSY
    ));
    assert_eq!(pulled(live).await, Err(BUSY.to_owned()));
    let inner = state.lock().unwrap();
    assert!(inner.viewer("s").unwrap().clipboard_sent.has_for_paste(15));
}

/// The user copies the same content again before the other PC has said that it could not take
/// the first copy. That second copy is not sent then, so it has to go after the answer.
#[tokio::test]
async fn a_copy_made_before_the_refusal_arrived_goes_after_it() {
    let (state, mut rx, _fg) = viewer_state();
    let item = digest("item");
    let own = Native::default();
    let link = Link::bind(&state.lock().unwrap(), "s", false, Operation::Auto).unwrap();
    let copy =
        |native: &Native, seq| admit_upload(&mut state.lock().unwrap(), &link, native, seq, item);
    let due = |seq| {
        let mut inner = state.lock().unwrap();
        let session = inner.session("s").unwrap();
        session.clipboard_sent.take_due((link.epoch, seq))
    };
    let refuse = || pull_refused(&mut state.lock().unwrap(), "s", clipboard_answer::BUSY);
    let mut watcher = Watcher::default();
    let mut deliver = async |seq| {
        let wires = vec![Zeroizing::new(vec![1])];
        let _ = enqueue(&state, &link, wires, (seq, item), || Ok(())).await;
        let queued = rx.try_recv().unwrap();
        let (_, signal) = queued.outgoing_if_current(Ok(()), || 0).unwrap();
        signal.unwrap().raise();
    };

    copy(&own, 9).unwrap();
    deliver(9).await;
    // What is there when the watcher starts never goes, and each copy goes once.
    assert!(!watcher.wants(&state, &link, 9) && watcher.wants(&state, &link, 10));
    assert_eq!(copy(&own, 10).unwrap_err(), EMPTY);
    assert!(!watcher.wants(&state, &link, 10));
    assert!(!due(10), "that PC may well have it");
    refuse();
    assert!(!due(9) && !due(11));
    assert!(watcher.wants(&state, &link, 10));
    assert!(!due(10), "only once");
    copy(&own, 10).unwrap();

    // Without a second copy nothing goes by itself after a refusal.
    deliver(10).await;
    refuse();
    assert!(!due(10));

    // A copy of what came from that PC stays here, whatever happened to an upload.
    deliver(11).await;
    let mut echoed = Native::default();
    echoed
        .received
        .remember_from(Some(12), item, Some("s"), true);
    assert_eq!(copy(&echoed, 12).unwrap_err(), EMPTY);
    refuse();
    assert!(!due(12));

    // The refusal is lost with the connection, and nothing starts by itself then.
    deliver(13).await;
    assert_eq!(copy(&own, 14).unwrap_err(), EMPTY);
    let mut inner = state.lock().unwrap();
    inner.session("s").unwrap().clipboard_sent.connection_lost();
    drop(inner);
    refuse();
    assert!(!due(14));
}

/// What was copied on another PC was on its way when the connection was lost. The user may
/// have copied something new on that PC meanwhile.
#[test]
fn a_relay_that_was_lost_with_the_connection_only_goes_with_a_paste() {
    let item = digest("item");
    let mut native = Native::default();
    native
        .received
        .remember_from(Some(9), item, Some("other"), true);
    let mut sent = Sent::default();
    assert!(should_auto_relay(&native, &sent, "s", false, 9, None));
    sent.record_with_seq(Operation::Auto, 9, item);
    sent.upload = Some(((9, item), Delivered::default()));
    sent.connection_lost();

    assert!(!should_auto_relay(&native, &sent, "s", false, 9, None));
    assert!(!sent.was_sent_sequence(9));
    let paste = sent.check_for(Operation::PasteSync, "s", false, &native, 9, item);
    assert_eq!(paste, Ok(()));
    // The next item of the other PC is not held back.
    native
        .received
        .remember_from(Some(10), digest("next"), Some("other"), true);
    assert!(should_auto_relay(&native, &sent, "s", false, 10, None));
}

/// Clipboard sharing is turned off while the upload of a paste is still under way.
#[test]
fn turning_sharing_off_cancels_only_the_paste_that_was_sending() {
    let (state, _rx, _fg) = viewer_state();
    let link = Link::bind(&state.lock().unwrap(), "s", false, Operation::PasteSync).unwrap();
    let paste = |tried| paste_without_content(&state, &link, tried);
    // Something else is on the clipboard now, for example content from that same PC.
    assert_eq!(paste(true), Ok(false));

    let mut inner = state.lock().unwrap();
    inner.session("s").unwrap().revoke_clipboard();
    drop(inner);
    assert_eq!(paste_candidate(&state, &link, 9), Ok(None));
    assert!(paste(true).is_err());
    assert_eq!(paste(false), Ok(false), "nothing was tried");
}

#[test]
fn remote_file_path_override_suppresses_stale_local_paste_until_new_copy() {
    let native = Native::default();
    let mut sent = Sent::default();
    let stale_seq = 500;
    let stale_digest = digest("stale local text");

    // Before override, stale local text would be pushed on PasteSync / Auto.
    sent.check_for(
        Operation::PasteSync,
        "viewer-a",
        false,
        &native,
        stale_seq,
        stale_digest,
    )
    .unwrap();

    // After host copies received file path onto remote clipboard, suppress stale local seq.
    sent.suppress_sequence(stale_seq);
    assert!(sent.is_suppressed_sequence(stale_seq));
    for op in [Operation::Auto, Operation::PasteSync] {
        assert_eq!(
            sent.check_for(op, "viewer-a", false, &native, stale_seq, stale_digest)
                .unwrap_err(),
            EMPTY
        );
    }
    // Explicit manual Push still succeeds.
    sent.check_for(
        Operation::Push,
        "viewer-a",
        false,
        &native,
        stale_seq,
        stale_digest,
    )
    .unwrap();
    // A brand-new local copy advances the sequence and resumes PasteSync/Auto normally.
    let new_seq = stale_seq + 1;
    let new_digest = digest("fresh local copy");
    assert!(!sent.is_suppressed_sequence(new_seq));
    for op in [Operation::Auto, Operation::PasteSync] {
        sent.check_for(op, "viewer-a", false, &native, new_seq, new_digest)
            .unwrap();
    }
}

#[tokio::test]
async fn a_slow_clipboard_gets_the_newest_item_and_every_manual_pull() {
    let inbox = Inbox::default();
    // The first one is being written while the others arrive.
    inbox.insert(false, 1);
    assert_eq!(inbox.next().await, 1);
    for item in 2..=5 {
        inbox.insert(false, item);
    }
    assert_eq!(inbox.next().await, 5);
    // A pull that somebody waits for is not replaced by an automatic item.
    inbox.insert(false, 6);
    inbox.insert(true, 7);
    inbox.insert(false, 8);
    inbox.insert(false, 9);
    assert_eq!((inbox.next().await, inbox.next().await), (7, 9));
    // Two windows asked for the clipboard. An automatic item takes neither answer away.
    inbox.insert(true, 10);
    inbox.insert(true, 11);
    inbox.insert(false, 12);
    inbox.insert(false, 13);
    assert_eq!((inbox.next().await, inbox.next().await), (10, 11));
    assert_eq!(inbox.next().await, 13);
    // The number of waiting items stays bounded.
    for item in 14..20 {
        inbox.insert(true, item);
        inbox.insert(false, 100 + item);
    }
    assert_eq!((inbox.next().await, inbox.next().await), (18, 19));
    assert_eq!(inbox.next().await, 119);
    let nothing = timeout(Duration::from_millis(10), inbox.next()).await;
    assert!(nothing.is_err());
}

#[tokio::test(start_paused = true)]
async fn allocation_failure_cancels_this_paste_but_allows_the_same_copy_again() {
    let start = Instant::now();
    let failed = |error| read_error(Operation::PasteSync, error);
    let memory = failed(InputError::ClipboardMemory);
    assert_eq!(retry_paste_upload(memory, start), Err(BUSY.into()));
    assert_eq!(
        retry_paste_upload(failed(InputError::ClipboardBusy), start),
        Ok(true)
    );
    let invalid = failed(InputError::Clipboard("invalid".into()));
    assert_eq!(retry_paste_upload(invalid, start), Ok(false));
    assert_eq!(paste_unsent(invalid.into()), Ok(false));

    let mut unsent = Unsent::default();
    let item = (1, 40);
    let error = read_error(Operation::Auto, InputError::ClipboardMemory);
    assert_eq!(unsent.finished(item, &Err(error.into())), None);
    assert!(unsent.retry(item));
    assert_eq!(unsent.finished(item, &Ok(true)), None);
    assert!(!unsent.retry(item));
}

#[test]
fn a_busy_clipboard_is_tried_again_and_a_lost_item_is_reported_once() {
    let busy = Err(BUSY.to_owned());
    let mut unsent = Unsent::default();
    let item = (1, 40);
    for _ in 1..Unsent::ATTEMPTS {
        assert_eq!(unsent.finished(item, &busy), None);
        assert!(unsent.retry(item));
        // Neither a newer copy nor another connection takes part in this.
        assert!(!unsent.retry((1, 41)) && !unsent.retry((2, 40)));
    }
    assert_eq!(unsent.finished(item, &busy), Some(BUSY));
    assert!(!unsent.retry(item));
    // Once it worked, it is not sent again.
    assert_eq!(unsent.finished(item, &busy), None);
    assert_eq!(unsent.finished(item, &Ok(true)), None);
    assert!(!unsent.retry(item));
    // Each item has its own attempts.
    assert_eq!(unsent.finished(item, &busy), None);
    assert_eq!(unsent.finished((1, 41), &busy), None);
    assert_eq!(unsent.failures, 1);
    for (error, told) in [
        (INVALID, Some(INVALID)),
        (UNSUPPORTED, Some(UNSUPPORTED)),
        (EMPTY, None),
        (DENIED, None),
    ] {
        assert_eq!(unsent.finished((1, 41), &Err(error.into())), told);
        assert!(!unsent.retry((1, 41)), "{error}");
    }
}

#[test]
fn a_copy_says_that_it_failed_and_never_what_was_copied() {
    let mut written = String::new();
    let copied = copy_with("K7M9-4X2P", |text| {
        written.push_str(text);
        Ok(())
    });
    assert_eq!((copied, written.as_str()), (Ok(()), "K7M9-4X2P"));
    let refused = |error| copy_with("K7M9-4X2P", |_| Err(error));
    assert_eq!(refused(InputError::ClipboardBusy), Err(BUSY.into()));
    assert_eq!(
        refused(InputError::Clipboard("K7M9-4X2P".into())),
        Err(INVALID.into())
    );
    // An empty text would only clear what is on the clipboard.
    assert_eq!(copy_with("", |_| unreachable!()), Err(EMPTY.into()));
}

#[test]
fn fresh_defaults_are_safe_and_mid_session_view_only_downgrade_stops_host_clipboard() {
    let state = AppState::default();
    let (mut host, mut rx) = session();
    let (tx, _cmd_rx) = mpsc::channel(4);
    host.sender = Some(tx);
    let mut inner = state.lock().unwrap();
    assert!(!inner.prefs.allow_uac_control);
    assert!(!inner.prefs.share_clipboard_to_viewer);
    assert!(!inner.prefs.clipboard_auto_sync);

    inner.prefs.share_clipboard_to_viewer = true;
    inner.incoming = Some(host);
    let auto = Link::bind(&inner, "s", true, Operation::Auto).unwrap();
    let Pull(pull) = Pull::bind(&inner, "s", 41).unwrap();
    let auto_frame = QueuedFrame::new(&state, &auto, Zeroizing::new(vec![1]));
    let pull_frame = QueuedFrame::new(&state, &pull, Zeroizing::new(vec![2]));
    assert!(auto.tx.try_send(auto_frame).is_ok());
    assert!(pull.tx.try_send(pull_frame).is_ok());

    // Downgrading the host session to view-only revokes clipboard epoch and blocks queued & new sends.
    let updated = inner
        .update_host_view_only("s", true, || false)
        .unwrap()
        .unwrap();
    assert!(updated.view_only);
    assert!(Link::bind(&inner, "s", true, Operation::Auto).is_err());
    assert!(Link::bind(&inner, "s", true, Operation::Push).is_err());
    assert!(Link::bind(&inner, "s", true, Operation::Receive).is_err());
    assert!(Pull::bind(&inner, "s", 41).is_err());
    drop(inner);
    for _ in 0..2 {
        assert!(rx
            .try_recv()
            .unwrap()
            .wire_if_current(Ok(()), || 41)
            .is_none());
    }
}

#[test]
fn unfocused_viewer_blocks_auto_sync_and_host_pushes_and_never_leaks_local_copies_on_return() {
    let state = AppState::default();
    let (mut viewer, mut rx) = session();
    let (cmd_tx, mut cmd_rx) = mpsc::channel(4);
    viewer.sender = Some(cmd_tx);
    viewer.info.capabilities.push(EXT_CLIPBOARD_IMAGE.into());
    register_window(&mut viewer, "viewer-s-w0", vec![0], VIEWER_HWND);
    register_window(&mut viewer, "viewer-s-w1", vec![1], VIEWER_HWND + 10);

    // Fresh default has clipboard_auto_sync == false.
    {
        let mut inner = state.lock().unwrap();
        assert!(!inner.prefs.clipboard_auto_sync);
        inner.viewers.insert("s".into(), viewer);
        inner.activate_viewer("s");
        let _fg = SimulatedForeground::set(VIEWER_HWND);
        assert!(Link::bind(&inner, "s", false, Operation::Auto).is_err());
        assert!(Link::bind(&inner, "s", false, Operation::Receive).is_err());
        // Opt into auto-sync for foreground-gating checks below.
        inner.prefs.clipboard_auto_sync = true;
    }

    let fg = SimulatedForeground::set(VIEWER_HWND);
    let mut watcher = Watcher::default();
    let mut images = ViewerImages::new();

    // 1. Focused viewer establishes baseline and syncs a copy made while focused.
    let link = Link::bind(&state.lock().unwrap(), "s", false, Operation::Auto).unwrap();
    assert!(!watcher.wants(&state, &link, 10));
    assert!(watcher.wants(&state, &link, 11));

    // Queue an auto upload and an incoming automatic host push while still focused.
    let queued_auto = QueuedFrame::new(&state, &link, Zeroizing::new(vec![9]));
    assert!(link.tx.try_send(queued_auto).is_ok());
    let queued_receive =
        Incoming::admit(&state, "s", false, ClipboardPayload::Text("host".into())).unwrap();

    // 2. User switches to a local password manager / browser (active_viewer is STILL "s").
    fg.update(LOCAL_APP_HWND);
    assert_eq!(state.lock().unwrap().active_viewer.as_deref(), Some("s"));
    // Queued auto frame and queued incoming host push are dropped immediately.
    assert!(rx.try_recv().unwrap().wire_if(Ok(())).is_none());
    assert!(queued_receive.commit_guard(&state, || Ok(())).is_none());
    // New automatic upload & automatic host text/image pushes are rejected while unfocused.
    assert!(Link::bind(&state.lock().unwrap(), "s", false, Operation::Auto).is_err());
    assert!(Link::bind(&state.lock().unwrap(), "s", false, Operation::Receive).is_err());
    assert!(Incoming::admit(&state, "s", false, ClipboardPayload::Text("swap".into())).is_err());
    let hostile_img = image_chunks(1, 238, 143, 64);
    assert!(images.push(&state, "s", &hostile_img[0]).is_none());
    // Null foreground (UAC/lock screen) also fails closed.
    fg.update(0);
    assert!(Link::bind(&state.lock().unwrap(), "s", false, Operation::Auto).is_err());
    assert!(Link::bind(&state.lock().unwrap(), "s", false, Operation::Receive).is_err());

    // Manual explicit Push and Pull/PullResponse still work without requiring auto foreground gate.
    fg.update(LOCAL_APP_HWND);
    assert!(Link::bind(&state.lock().unwrap(), "s", false, Operation::Push).is_ok());
    let _pull_rx = request_pull(&mut state.lock().unwrap(), "s").unwrap();
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(WireMessage::SessionControl(
            ControlCommand::RequestClipboard
        ))
    ));
    let manual =
        Incoming::admit(&state, "s", false, ClipboardPayload::Text("pulled".into())).unwrap();
    assert!(manual.pull.is_some());
    assert!(manual.commit_guard(&state, || Ok(())).is_some());

    // 3. Slow return: watch() saw the interruption while unfocused, user copied password seq=12
    //    locally, then returns focus to viewer -> password MUST NOT be uploaded.
    watcher.interrupted();
    fg.update(VIEWER_HWND);
    let returned = Link::bind(&state.lock().unwrap(), "s", false, Operation::Auto).unwrap();
    assert!(
        !watcher.wants(&state, &returned, 12),
        "local copy made while unfocused must become new baseline, never uploaded"
    );
    // A brand-new copy made while focused DOES sync.
    assert!(watcher.wants(&state, &returned, 13));

    // 4. Fast Alt-Tab (< 300ms between polls): blur calls note_focus_lost() while foreground is
    //    local app, user copies password seq=14 and returns before watch() polls -> still NOT uploaded!
    fg.update(LOCAL_APP_HWND);
    state
        .lock()
        .unwrap()
        .session("s")
        .unwrap()
        .note_focus_lost();
    fg.update(VIEWER_HWND);
    let after_fast_return =
        Link::bind(&state.lock().unwrap(), "s", false, Operation::Auto).unwrap();
    assert!(after_fast_return.focus_epoch > returned.focus_epoch);
    assert!(
        !watcher.wants(&state, &after_fast_return, 14),
        "fast focus loss and return must reset baseline without leaking local copy"
    );
    assert!(watcher.wants(&state, &after_fast_return, 15));

    // 5. Split viewer (w0 -> w1 of same session): stays foreground, focus_epoch unchanged.
    let ep_before = state
        .lock()
        .unwrap()
        .viewer("s")
        .unwrap()
        .clipboard_focus_epoch;
    fg.update(VIEWER_HWND + 10);
    state
        .lock()
        .unwrap()
        .session("s")
        .unwrap()
        .note_focus_lost();
    assert_eq!(
        state
            .lock()
            .unwrap()
            .viewer("s")
            .unwrap()
            .clipboard_focus_epoch,
        ep_before
    );
    let split = Link::bind(&state.lock().unwrap(), "s", false, Operation::Auto).unwrap();
    assert!(watcher.wants(&state, &split, 16));
}
