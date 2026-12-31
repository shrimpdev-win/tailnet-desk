use super::*;
use crate::{host::HostSessionGuard, transport};
use std::sync::atomic::{AtomicUsize, Ordering};
use tailnet_desk_input::{InputError, InputInjector, VirtualDesktopBounds};
use tailnet_desk_protocol::{
    split_encoded_frame_chunks, DefaultInboundPolicy, EncodedFrame, FrameChunkAssembler,
    PeerInboundPolicy, PeerTagPolicy, VideoCodec, MAX_ASSEMBLED_BYTES,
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

#[test]
fn locked_peers_are_bounded_ordered_and_reversible() {
    let mut prefs = UiPreferencesDto::default();
    assert!(prefs.locked_peer_ids.is_empty());
    prefs.locked_peer_ids = vec![
        "  peer-b  ".into(),
        "".into(),
        "peer-a".into(),
        "peer-b".into(),
        "bad\0id".into(),
    ];
    prefs.validate().unwrap();
    assert_eq!(prefs.locked_peer_ids, ["peer-b", "peer-a"]);
    prefs.set_peer_locked(" peer-b ".into(), false);
    prefs.set_peer_locked("peer-c".into(), true);
    assert_eq!(prefs.locked_peer_ids, ["peer-a", "peer-c"]);
}

#[tokio::test]
async fn enforce_inbound_policy_evicts_sessions_tickets_and_pending() {
    use EffectiveInboundPolicy::{AlwaysApprove, Blocked, Normal};
    let only_target = |policy| {
        move |network: &str, id: &str| {
            if (network, id) == ("office", "node") {
                policy
            } else {
                Normal
            }
        }
    };
    let state = enabled();
    let target = peer();
    let mut other = peer();
    other.peer_id = "other-node".into();
    other.tailscale_ip = Ipv4Addr::new(100, 65, 2, 4);

    // 1) AlwaysApprove evicts PIN-authenticated local host session and its resume ticket.
    let res = state.reserve().unwrap();
    let (tx, _rx) = oneshot::channel();
    let mut info = sample_session(res.id.clone());
    info.capabilities = vec![tailnet_desk_protocol::EXT_SESSION_RESUME.into()];
    let mut session = Session::new(info, None, tx);
    session.peer = Some(target.clone());
    session.host_auth_mode = Some(AuthMode::UnattendedPin);
    let sid = res.id.clone();
    res.activate_host(session, 1, None).unwrap();
    let _ticket = state
        .lock()
        .unwrap()
        .issue_ticket(&sid, 1, Some(0), &[])
        .unwrap();

    let evicted = state
        .enforce_inbound_policy(only_target(AlwaysApprove))
        .unwrap();
    assert!(evicted.is_some());
    assert!(state.lock().unwrap().incoming.is_none());
    assert!(state.lock().unwrap().resume.is_none());

    // 2) AlwaysApprove keeps popup-authenticated session alive, disables can_remember on pending.
    let res2 = state.reserve().unwrap();
    let (tx2, _rx2) = oneshot::channel();
    let info2 = sample_session(res2.id.clone());
    let mut session2 = Session::new(info2, None, tx2);
    session2.peer = Some(target.clone());
    session2.host_auth_mode = Some(AuthMode::HostApprovalPopup);
    res2.activate_host(session2, 1, None).unwrap();
    let (p_target, rx_target) = state.approval(target.clone(), 1, true, false).unwrap();
    let (p_other, _rx_other) = state.approval(other.clone(), 1, true, false).unwrap();

    let kept = state
        .enforce_inbound_policy(only_target(AlwaysApprove))
        .unwrap();
    assert!(kept.is_none());
    assert!(state.lock().unwrap().incoming.is_some());
    let pending = state.pending_approvals().unwrap();
    assert!(
        !pending
            .iter()
            .find(|p| p.request_id == p_target.request_id)
            .unwrap()
            .can_remember
    );
    assert!(
        pending
            .iter()
            .find(|p| p.request_id == p_other.request_id)
            .unwrap()
            .can_remember
    );

    // 3) Blocked evicts the popup session AND denies target's pending approval while keeping other.
    let blocked = state.enforce_inbound_policy(only_target(Blocked)).unwrap();
    assert!(blocked.is_some());
    assert!(state.lock().unwrap().incoming.is_none());
    assert_eq!(rx_target.await.unwrap(), ApprovalReply::default());
    let remaining = state.pending_approvals().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].request_id, p_other.request_id);

    // 4) The saved allowlist evicts untrusted peers and leaves a trusted one connected.
    let dir = std::env::temp_dir().join(format!("tnd-allowlist-{:032x}", rand::random::<u128>()));
    let store = tailnet_desk_service::HostStore::for_dir(dir.clone(), false);
    store
        .set_default_inbound_policy(DefaultInboundPolicy::AllowlistOnly)
        .unwrap();
    let rule = |policy| {
        store
            .set_peer_inbound_policy("office", "node", "OFFICE", "100.65.2.3", policy)
            .unwrap()
    };
    let enforce = || {
        state
            .enforce_inbound_policy(store.inbound_evaluator().unwrap())
            .unwrap()
    };
    rule(PeerInboundPolicy::Trusted);
    let res = state.reserve().unwrap();
    let sid = res.id.clone();
    let (tx, _rx) = oneshot::channel();
    let mut info = sample_session(sid.clone());
    info.capabilities = vec![tailnet_desk_protocol::EXT_SESSION_RESUME.into()];
    let mut session = Session::new(info, None, tx);
    session.peer = Some(target.clone());
    session.host_auth_mode = Some(AuthMode::HostApprovalPopup);
    res.activate_host(session, 1, None).unwrap();
    let _ticket = state
        .lock()
        .unwrap()
        .issue_ticket(&sid, 1, Some(0), &[])
        .unwrap();
    assert!(enforce().is_none());
    // The other peer has no rule, so its approval is declined.
    assert!(state.pending_approvals().unwrap().is_empty());
    assert!(state.lock().unwrap().resume.is_some());
    // Clearing `Trusted` ends even a session that was approved by hand.
    rule(PeerInboundPolicy::Default);
    assert_eq!(enforce().unwrap().session_id, sid);
    assert!(state.lock().unwrap().incoming.is_none());
    assert!(state.lock().unwrap().resume.is_none());
    let _ = std::fs::remove_dir_all(dir);

    // P0-2: activate_host_checked rejects activation under lock when policy check returns false.
    let res3 = state.reserve().unwrap();
    let (tx3, _rx3) = oneshot::channel();
    let info3 = sample_session(res3.id.clone());
    let session3 = Session::new(info3, None, tx3);
    assert_eq!(
        res3.activate_host_checked(session3, 1, None, || false)
            .unwrap_err(),
        "Connection declined"
    );
    assert!(state.lock().unwrap().incoming.is_none());
}

fn team_tags() -> PeerTagPolicy {
    PeerTagPolicy {
        network: "office".into(),
        dns_suffix: "office".into(),
        tags: vec!["tag:support".into(), "tag:team".into()],
        ..Default::default()
    }
}

#[tokio::test]
async fn peer_tag_policy_rechecks_live_approvals_and_tickets_without_granting_access() {
    let state = enabled();
    let mut allowed = peer();
    allowed.tags = vec!["tag:team".into()];
    let other = VerifiedPeer {
        peer_id: "other".into(),
        tags: vec!["tag:team-old".into()],
        ..peer()
    };
    let slot = state.reserve().unwrap();
    let id = slot.id.clone();
    let (stop, mut stopped) = oneshot::channel();
    let mut info = sample_session(id.clone());
    info.capabilities = vec![tailnet_desk_protocol::EXT_SESSION_RESUME.into()];
    let mut session = Session::new(info, None, stop);
    session.peer = Some(allowed.clone());
    session.host_auth_mode = Some(AuthMode::HostApprovalPopup);
    slot.activate_host(session, 1, None).unwrap();
    let _ticket = state
        .lock()
        .unwrap()
        .issue_ticket(&id, 1, None, &[])
        .unwrap();
    let (prompt, mut kept) = state.approval(allowed, 1, false, true).unwrap();
    let (_, mut denied) = state.approval(other, 1, true, false).unwrap();

    assert!(state
        .enforce_peer_tag_policy(&team_tags())
        .unwrap()
        .is_none());
    assert_eq!(denied.try_recv().unwrap(), ApprovalReply::default());
    let remaining = state.pending_approvals().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].request_id, prompt.request_id);
    assert!(remaining[0].view_only && !remaining[0].can_remember);
    assert!(state.lock().unwrap().resume.is_some());

    let foreign = PeerTagPolicy {
        dns_suffix: "another".into(),
        ..team_tags()
    };
    let ended = state.enforce_peer_tag_policy(&foreign).unwrap().unwrap();
    assert_eq!(ended.session_id, id);
    assert_eq!(ended.state, "disconnected");
    assert_eq!(kept.try_recv().unwrap(), ApprovalReply::default());
    assert_eq!(
        stopped.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    );
    assert!(!state
        .respond_approval(&prompt.request_id, true, true)
        .unwrap());
    let inner = state.lock().unwrap();
    assert!(inner.incoming.is_none() && inner.resume.is_none());
}

#[tokio::test]
async fn peer_tag_policy_unavailable_revokes_even_previously_matching_connections() {
    let state = enabled();
    let allowed = VerifiedPeer {
        tags: team_tags().tags,
        ..peer()
    };
    let slot = state.reserve().unwrap();
    let host_id = slot.id.clone();
    let mut session = Session::new(sample_session(host_id.clone()), None, oneshot::channel().0);
    session.peer = Some(allowed.clone());
    slot.activate_host(session, 1, None).unwrap();
    let (id, wire) = viewer_with_monitors(&state, "node", &[0]);
    state.lock().unwrap().session(&id).unwrap().peer = Some(allowed.clone());
    let (_, mut approval) = state.approval(allowed.clone(), 1, true, false).unwrap();
    let mut pending = state.reserve_viewer("other").unwrap();
    pending
        .bind_verified_peer(&VerifiedPeer {
            peer_id: "other".into(),
            ..allowed
        })
        .unwrap();

    assert!(state
        .enforce_peer_tag_policy(&team_tags())
        .unwrap()
        .is_none());
    assert!(!wire.is_closed());
    let ended = state.enforce_unavailable_peer_tags().unwrap().unwrap();
    assert_eq!(ended.session_id, host_id);
    assert!(wire.is_closed());
    assert_eq!(approval.try_recv().unwrap(), ApprovalReply::default());
    pending.cancelled.as_mut().unwrap().try_recv().unwrap();
    assert!(state.enforce_unavailable_peer_tags().unwrap().is_none());
}

#[test]
fn peer_tag_policy_reactivating_a_block_only_cancels_denied_or_unverified_viewers() {
    let state = AppState::default();
    let mut denied = state.reserve_viewer("guest").unwrap();
    let mut unknown = state.reserve_viewer("unknown").unwrap();
    let untagged = peer();
    let kept = state.reserve_viewer(&untagged.peer_id).unwrap();
    kept.bind_verified_peer(&untagged).unwrap();
    denied
        .bind_verified_peer(&VerifiedPeer {
            peer_id: "guest".into(),
            tags: vec!["tag:guest".into()],
            ..peer()
        })
        .unwrap();
    unknown
        .bind_verified_peer(&VerifiedPeer {
            peer_id: "unknown".into(),
            tags_verified: false,
            ..peer()
        })
        .unwrap();

    let mut policy = team_tags();
    policy.blocked_tags.push("tag:guest".into());
    policy.inactive_tags.clone_from(&policy.tags);
    policy.inactive_tags.push("tag:guest".into());
    state.enforce_peer_tag_policy(&policy).unwrap();
    assert_eq!(state.lock().unwrap().outgoing.len(), 3);
    policy.inactive_tags.pop();
    state.enforce_peer_tag_policy(&policy).unwrap();
    denied.cancelled.as_mut().unwrap().try_recv().unwrap();
    unknown.cancelled.as_mut().unwrap().try_recv().unwrap();
    kept.bind_verified_peer(&untagged).unwrap();
}

#[test]
fn peer_tag_policy_cancels_only_unproved_or_disallowed_outbound_attempts() {
    let state = AppState::default();
    let mut unverified = state.reserve_viewer("unknown").unwrap();
    let mut denied = state.reserve_viewer("other").unwrap();
    denied
        .bind_verified_peer(&VerifiedPeer {
            peer_id: "other".into(),
            ..peer()
        })
        .unwrap();
    let allowed = VerifiedPeer {
        tags: vec!["tag:support".into()],
        ..peer()
    };
    let kept = state.reserve_viewer(&allowed.peer_id).unwrap();
    kept.bind_verified_peer(&allowed).unwrap();
    state
        .enforce_peer_tag_policy(&PeerTagPolicy::default())
        .unwrap();
    assert_eq!(state.lock().unwrap().outgoing.len(), 3);

    state.enforce_peer_tag_policy(&team_tags()).unwrap();
    denied.cancelled.as_mut().unwrap().try_recv().unwrap();
    unverified.cancelled.as_mut().unwrap().try_recv().unwrap();
    let replacement = state.reserve_viewer("other").unwrap();
    assert!(denied
        .bind_verified_peer(&VerifiedPeer {
            peer_id: "other".into(),
            ..allowed.clone()
        })
        .is_err());
    drop(denied);
    assert!(state.reserve_viewer("other").is_err());
    drop(replacement);

    let mut session = Session::new(
        sample_session(kept.id.clone()),
        Some(mpsc::channel(1).0),
        oneshot::channel().0,
    );
    session.peer = Some(allowed);
    kept.activate(session).unwrap();
}

#[test]
fn peer_tag_policy_stops_viewers_without_a_live_matching_proof() {
    for proof in [
        None,
        Some(VerifiedPeer {
            tags: vec!["tag:support".into()],
            ttl_secs: 0,
            ..peer()
        }),
        Some(VerifiedPeer {
            tags: vec!["tag:team".into()],
            peer_id: "another-node".into(),
            ..peer()
        }),
        Some(peer()),
    ] {
        let state = AppState::default();
        let (id, wire) = viewer_with_monitors(&state, "node", &[0]);
        let (other, _) = viewer_with_monitors(&state, "other", &[0]);
        let (stop, mut stopped) = oneshot::channel();
        {
            let mut inner = state.lock().unwrap();
            inner.activate_viewer(&id);
            let viewer = inner.session(&id).unwrap();
            viewer.stop = Some(stop);
            if proof.is_none() {
                viewer.suspend_viewer(1);
            }
            viewer.peer = proof;
            inner.session(&other).unwrap().peer = Some(VerifiedPeer {
                peer_id: "other".into(),
                tags: vec!["tag:team".into()],
                ..peer()
            });
        }
        state.enforce_peer_tag_policy(&team_tags()).unwrap();
        assert_eq!(
            stopped.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
        assert!(wire.is_closed());
        let inner = state.lock().unwrap();
        assert!(inner.active_viewer.is_none());
        assert_eq!(inner.viewer(&id).unwrap().info.state, "disconnected");
        assert_eq!(inner.viewer(&other).unwrap().info.state, "connected");
    }
}

fn status() -> TailnetStatus {
    TailnetStatus {
        installed: true,
        running: true,
        tailnet_name: Some("office".into()),
        tag_dns_suffix: Some("office".into()),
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
        tags: Vec::new(),
        tags_verified: true,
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
        not_receiving: None,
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
        "192.0.2.1",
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
fn a_pc_without_a_screen_offers_one_again_after_an_elevated_window() {
    let mut s = crate::transport::test_session();
    let monitors = std::mem::take(&mut s.info.monitors);
    s.info.can_add_virtual_display = true;
    s.viewer_desktop(DesktopKind::Default, false, true);
    assert!(s.info.uipi_blocked && !s.allows_input());
    s.viewer_desktop(DesktopKind::Default, false, false);
    assert_eq!(s.info.display_state, "waitingDisplay");
    assert!(s.info.can_add_virtual_display && !s.allows_input());
    // A secure desktop is still held, with or without a screen.
    s.viewer_desktop(DesktopKind::Winlogon, false, false);
    assert_eq!(s.info.display_state, "desktopHeld");
    s.info.monitors = monitors;
    s.viewer_desktop(DesktopKind::Default, false, false);
    assert_eq!(s.info.display_state, "desktopHeld");
    s.viewer_desktop(DesktopKind::Default, true, false);
    assert_eq!(s.info.display_state, "ready");
}

#[test]
fn a_quick_action_is_checked_again_at_the_moment_it_is_sent() {
    use tailnet_desk_protocol::{KeyChordStep, EXT_QUICK_ACTION_CHORD};
    let state = AppState::default();
    let slot = state.reserve_viewer("test").unwrap();
    let id = slot.id.clone();
    let mut s = crate::transport::test_session();
    let (tx, mut rx) = mpsc::channel(4);
    s.sender = Some(tx);
    s.info.session_id = id.clone();
    s.info.peer_id = "test".into();
    s.info.state = "connected".into();
    s.info.view_only = false;
    s.info.capabilities = vec![EXT_QUICK_ACTION_CHORD.into()];
    s.window_monitors = [("w".to_owned(), vec![0])].into();
    slot.activate(s).unwrap();
    let step = |scancode, pressed| KeyChordStep {
        scancode,
        extended: false,
        pressed,
        virtual_key: None,
    };
    // Ctrl+C
    let steps = vec![
        step(0x1d, true),
        step(0x2e, true),
        step(0x2e, false),
        step(0x1d, false),
    ];
    let send = |label: &str, focused| state.quick_action(label, &id, steps.clone(), || focused);
    let desktop = |kind, controllable, blocked| {
        let mut inner = state.lock().unwrap();
        let s = inner.session(&id).unwrap();
        s.viewer_desktop(kind, controllable, blocked);
        s.allows_input()
    };
    assert!(desktop(DesktopKind::Default, true, false));
    assert_eq!(send("w", false), Err("Focused viewer required".into()));
    assert_eq!(send("other", true), Err("Wrong viewer".into()));
    // A lock screen that can be controlled takes keys, but no quick action.
    let refused = Err("Remote control unavailable".to_owned());
    assert!(desktop(DesktopKind::Winlogon, true, false));
    assert_eq!(send("w", true), refused);
    assert!(!desktop(DesktopKind::Default, true, true));
    assert_eq!(send("w", true), refused);
    assert!(rx.try_recv().is_err(), "a refused chord was sent");
    assert!(desktop(DesktopKind::Default, true, false));
    assert_eq!(send("w", true), Ok(true));
    let chord = InputEvent::KeyChord { steps };
    assert_eq!(rx.try_recv().unwrap(), WireMessage::Input(chord));
}

#[test]
fn late_enable_cannot_undo_a_settings_recovery() {
    for clear_credentials in [false, true] {
        let state = AppState::default();
        let g = state.begin_host(true).unwrap();
        let mut inner = state.lock().unwrap();
        inner.credential = Some((scope(), credential(1).into()));
        inner.stop_host_for_recovery(clear_credentials);
        assert!(inner.commit_host(g, host(g)).is_err());
        assert!(inner.host.is_none());
        assert_eq!(inner.credential.is_none(), clear_credentials);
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

#[test]
fn approval_time_handles_uptime_wrap_and_expired_requests() {
    let requested = u32::MAX - 2_000;
    let end = requested.wrapping_add(30_000);
    assert_eq!(approval_time_left(end, requested), 30_000);
    assert_eq!(approval_time_left(end, 499), 27_500);
    assert_eq!(approval_time_left(end, end), 0);
    assert_eq!(approval_time_left(end, end + 1), 0);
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
        let shown = serde_json::to_value(&dto).unwrap();
        let remaining = shown["remainingMs"].as_u64().unwrap();
        assert!((1..=ttl.min(30) * 1_000).contains(&remaining));
        assert!(shown.get("expiresAtTick").is_none());
        tokio::time::advance(Duration::from_secs(ttl.min(30))).await;
        assert_eq!(reply.await.unwrap(), ApprovalReply::TimedOut);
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
    assert_eq!(reply.await.unwrap(), ApprovalReply::TimedOut);
}

#[tokio::test(start_paused = true)]
async fn approval_uses_remaining_peer_ttl_and_rejects_late_replies_after_retry() {
    let state = enabled();
    let mut aged = peer();
    aged.verified_at_unix -= 160;
    let expires = aged.verified_at_unix + aged.ttl_secs;
    let (old, mut old_reply) = state.approval(aged, 1, true, false).unwrap();

    // Use the app's wall-clock sample even if admission crossed a second boundary.
    let remaining = Duration::from_secs(expires - old.requested_at_unix);
    let step = Duration::from_millis(1);
    tokio::time::advance(remaining - step).await;
    assert_eq!(
        state.pending_approvals().unwrap()[0].request_id,
        old.request_id
    );
    tokio::time::advance(step).await;
    assert!(state.pending_approvals().unwrap().is_empty());
    assert_eq!(old_reply.try_recv().unwrap(), ApprovalReply::TimedOut);

    let (fresh, reply) = state.approval(peer(), 1, false, false).unwrap();
    assert!(!state.respond_approval(&old.request_id, true, true).unwrap());
    tokio::time::advance(Duration::from_secs(30) - step).await;
    assert!(state
        .respond_approval(&fresh.request_id, true, false)
        .unwrap());
    assert_eq!(
        reply.await.unwrap(),
        ApprovalReply::Decided(ApprovalDecision::Once)
    );
}

#[tokio::test]
async fn peer_tag_policy_live_approval_rule_limits_both_prompt_and_reply() {
    let state = enabled();
    let (dto, reply) = state
        .approval_checked(peer(), 1, true, false, |_| {
            Some(EffectiveInboundPolicy::AlwaysApprove)
        })
        .unwrap();
    assert!(!dto.can_remember);
    assert!(!state.pending_approvals().unwrap()[0].can_remember);
    assert!(state.respond_approval(&dto.request_id, true, true).unwrap());
    assert_eq!(
        reply.await.unwrap(),
        ApprovalReply::Decided(ApprovalDecision::Once)
    );
    for admission in [None, Some(EffectiveInboundPolicy::Blocked)] {
        assert!(state
            .approval_checked(peer(), 1, true, false, |_| admission)
            .is_err());
        assert!(state.pending_approvals().unwrap().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn remembering_a_device_needs_the_settings_gate_but_an_approval_does_not() {
    let state = enabled();
    let locked = || Err("locked".to_owned());
    let (dto, reply) = state.approval(peer(), 1, true, false).unwrap();
    let id = &dto.request_id;
    assert!(state.answer_approval(id, true, true, locked).is_err());
    // The request still waits, so that it can be answered in another way.
    assert_eq!(state.pending_approvals().unwrap().len(), 1);
    assert!(state.answer_approval(id, true, false, locked).unwrap());
    let decided = |allow, remember| {
        let decision = ApprovalDecision::new(allow, remember);
        ApprovalReply::Decided(decision)
    };
    assert_eq!(reply.await.unwrap(), decided(true, false));
    for (allow, authorize) in [(false, locked as fn() -> R<()>), (true, || Ok(()))] {
        let (dto, reply) = state.approval(peer(), 1, true, false).unwrap();
        let id = &dto.request_id;
        assert!(state.answer_approval(id, allow, true, authorize).unwrap());
        assert_eq!(reply.await.unwrap(), decided(allow, true));
    }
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
    let once = ApprovalReply::Decided(ApprovalDecision::Once);
    assert_eq!(reply.await.unwrap(), once);
    assert!(!state
        .respond_approval(&dto.request_id, false, false)
        .unwrap());
    let (_, reply) = state.approval(peer(), 1, false, false).unwrap();
    state.begin_host(false).unwrap();
    assert_eq!(reply.await.unwrap_or_default(), ApprovalReply::default());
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
        pause: None,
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
    slot.activate(Session::new(info, Some(tx), stop)).unwrap();
    assert!(state.control(&id, ControlCommand::SendSas).is_err());
    let release = || {
        let mut inner = state.lock().unwrap();
        let session = inner.session(&id).unwrap();
        session.send_input(InputEvent::ReleaseAllKeys)
    };
    release().unwrap();
    assert!(release().is_err());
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
    let data = tailnet_desk_protocol::encode_video_payload(&decoded.unwrap()).unwrap();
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
        let text = |waiting, view_only| {
            crate::tray_text(
                crate::text::Lang::Ko,
                Some((peer, "s")),
                Some(crate::host::bridge::Hoster::Service),
                waiting,
                view_only,
                false,
                false,
            )
        };
        let (tip, menu, _) = text(false, false);
        assert_eq!(text(false, true).0, "TailnetDesk · 원격으로 보는 중 (test)");
        assert_eq!(text(true, false).0, "TailnetDesk · 재연결 대기 (test)");
        assert_eq!(tip, "TailnetDesk · 원격 제어 중 (test)");
        assert_eq!(menu, "원격 제어 중 (test) · 끊기");
    }
    let dir = std::env::temp_dir().join(format!("td-disconnect-{}", random_id()));
    let store = tailnet_desk_service::HostStore::for_dir(dir.clone(), false);
    let ended = state
        .disconnect_host_recorded(Some(&store))
        .unwrap()
        .unwrap();
    let retry = tailnet_desk_service::reconnect_client_name(&id);
    assert!(!store.permits_reconnect(&retry, now_unix().unwrap()));
    assert!(store.permits_reconnect("TailnetDesk", now_unix().unwrap()));
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(ended.session_id, id);
    assert_eq!(ended.state, "disconnected");
    assert_eq!(
        stopped.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    );
    assert!(state.lock().unwrap().config().enabled);
    assert!(state.disconnect_host().unwrap().is_none());
    assert_eq!(
        crate::tray_text(
            crate::text::Lang::Ko,
            None,
            Some(crate::host::bridge::Hoster::Service),
            false,
            false,
            false,
            false
        )
        .0,
        "TailnetDesk"
    );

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
fn a_user_ending_the_host_session_by_id_also_blocks_its_reconnect() {
    let state = AppState::default();
    let id = random_id();
    state.lock().unwrap().incoming = Some(Session::new(
        sample_session(id.clone()),
        None,
        oneshot::channel().0,
    ));
    let dir = std::env::temp_dir().join(format!("td-disconnect-id-{}", random_id()));
    let store = tailnet_desk_service::HostStore::for_dir(dir.clone(), false);
    let ended = state.disconnect_recorded(Some(&id), Some(&store)).unwrap();
    assert_eq!(ended.unwrap().0.session_id, id);
    let retry = tailnet_desk_service::reconnect_client_name(&id);
    assert!(!store.permits_reconnect(&retry, now_unix().unwrap()));
    std::fs::remove_dir_all(dir).unwrap();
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
    assert!(!prefs.clipboard_auto_sync && !prefs.share_clipboard_to_viewer);
    assert!(!prefs.allow_uac_control);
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

#[test]
fn refused_control_returns_the_viewer_to_view_only() {
    // The service host spells this out itself, so the wire text is fixed here.
    const REFUSED: &str = "Fresh approval required for control";
    let refuse = |state: &AppState, id: &str| {
        state
            .control_refused(id, ErrorCode::Unauthorized, REFUSED)
            .unwrap()
    };
    let view = |view_only| ControlCommand::SetViewOnly { view_only };
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "a", &[0]);
    let (other, _other_rx) = viewer_with_monitors(&state, "b", &[0]);
    for id in [&id, &other] {
        state.lock().unwrap().session(id).unwrap().info.view_only = false;
    }

    // Nobody asked for control yet, so a stray refusal changes nothing.
    assert!(refuse(&state, &id).is_none());
    assert!(!state.info(&id).unwrap().unwrap().view_only);

    // The host may refuse any number of attempts.
    for _ in 0..2 {
        assert!(state.control(&id, view(true)).unwrap().view_only);
        assert!(!state.control(&id, view(false)).unwrap().view_only);

        // Other failures leave the view alone and the request open.
        for (code, message) in [
            (
                ErrorCode::Unauthorized,
                "SoftwareSASGeneration policy is not enabled",
            ),
            (ErrorCode::Unauthorized, "SAS unavailable for this session"),
            (ErrorCode::Unauthorized, "Quick action rejected"),
            (ErrorCode::Unauthorized, "Connection declined"),
            (ErrorCode::Unauthorized, ""),
            (ErrorCode::Internal, REFUSED),
            (ErrorCode::DesktopAccessDenied, REFUSED),
        ] {
            assert!(state.control_refused(&id, code, message).unwrap().is_none());
            assert!(!state.info(&id).unwrap().unwrap().view_only);
        }

        let epoch = state.lock().unwrap().viewer(&id).unwrap().clipboard_epoch;
        let published = refuse(&state, &id).unwrap();
        assert!(published.view_only && published.session_id == id);
        {
            let inner = state.lock().unwrap();
            let session = inner.viewer(&id).unwrap();
            assert!(session.info.view_only && session.clipboard_epoch != epoch);
            // The refusal may be temporary. It is not a remembered-device limit.
            assert!(!session.remember.view_only);
        }
        assert!(refuse(&state, &id).is_none());
        while rx.try_recv().is_ok() {}
    }
    assert!(!state.info(&other).unwrap().unwrap().view_only);

    // The viewer already left control: there is nothing to publish.
    state.control(&id, view(false)).unwrap();
    state.control(&id, view(true)).unwrap();
    assert!(refuse(&state, &id).is_none());
    assert!(state.info(&id).unwrap().unwrap().view_only);
    assert!(refuse(&state, "unknown").is_none());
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

fn hover(monitor_id: u32) -> InputEvent {
    InputEvent::MouseMove {
        monitor_id,
        norm_x: 0.5,
        norm_y: 0.5,
    }
}

#[test]
fn hover_reacquires_owner_after_blur_without_click() {
    let state = AppState::default();
    let (id, _rx) = viewer_with_monitors(&state, "peer", &[0]);
    let label = viewer_label(&id, 0);
    assert!(state.viewer_input(&label, &id, hover(0)).unwrap());
    assert!(state
        .viewer_input(&label, &id, InputEvent::ReleaseAllKeys)
        .unwrap());
    assert!(state.viewer_input(&label, &id, hover(0)).unwrap());
    let mut inner = state.lock().unwrap();
    let s = inner.session(&id).unwrap();
    assert_eq!(s.input_owner.as_deref(), Some(label.as_str()));
    assert_eq!(s.motion.take(), Some(hover(0)));
}

#[test]
fn motion_resumes_after_subscription_commit() {
    let state = AppState::default();
    let (id, _rx) = viewer_with_monitors(&state, "peer", &[0, 1]);
    let label = viewer_label(&id, 1);
    state
        .lock()
        .unwrap()
        .session(&id)
        .unwrap()
        .apply_subscription(vec![0])
        .unwrap();
    assert!(!state.viewer_input(&label, &id, hover(1)).unwrap());
    state
        .lock()
        .unwrap()
        .session(&id)
        .unwrap()
        .apply_subscription(vec![0, 1])
        .unwrap();
    assert!(state.viewer_input(&label, &id, hover(1)).unwrap());
    assert_eq!(
        state.lock().unwrap().session(&id).unwrap().motion.take(),
        Some(hover(1))
    );
}

#[test]
fn stale_window_release_cannot_clear_recovered_motion() {
    let state = AppState::default();
    let (id, _rx) = viewer_with_monitors(&state, "peer", &[0, 1]);
    let old = viewer_label(&id, 0);
    let new = viewer_label(&id, 1);
    assert!(state.viewer_input(&old, &id, hover(0)).unwrap());
    assert!(state.viewer_input(&new, &id, hover(1)).unwrap());
    assert!(!state
        .viewer_input(&old, &id, InputEvent::ReleaseAllKeys)
        .unwrap());
    assert_eq!(
        state.lock().unwrap().session(&id).unwrap().motion.take(),
        Some(hover(1))
    );
}

#[test]
fn denied_input_has_bounded_reason_counts() {
    let state = AppState::default();
    let (id, _rx) = viewer_with_monitors(&state, "peer", &[0]);
    let label = viewer_label(&id, 0);
    let send = |event| assert!(!state.viewer_input(&label, &id, event).unwrap());
    send(InputEvent::MouseWheel {
        delta_x: 0,
        delta_y: 1,
    });
    state.lock().unwrap().session(&id).unwrap().change = Some(oneshot::channel().0);
    send(hover(0));
    state
        .lock()
        .unwrap()
        .session(&id)
        .unwrap()
        .subscribed
        .clear();
    send(hover(0));
    state.lock().unwrap().session(&id).unwrap().info.view_only = true;
    send(hover(0));
    state.lock().unwrap().session(&id).unwrap().info.state = "reconnecting".into();
    send(hover(0));
    let mut inner = state.lock().unwrap();
    let counts = &mut inner.session(&id).unwrap().input_denials;
    assert_eq!(
        [
            counts.owner,
            counts.pending,
            counts.subscription,
            counts.permission,
            counts.disconnected
        ],
        [1; 5]
    );
    counts.owner = u32::MAX;
    assert!(!denied(&mut counts.owner, "owner").unwrap());
    assert_eq!(counts.owner, u32::MAX);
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
    queue.push(QueuedFrame {
        received: Instant::now(),
        data: vec![42],
    });
    assert_eq!(queue.pop(0), [42]);
    assert_eq!(queue.count, 0);
}

#[test]
fn viewer_quality_queue_metrics_are_monitor_local_and_expire_after_idle() {
    let state = AppState::default();
    let (id, _rx) = viewer_with_monitors(&state, "a", &[0, 1]);
    let mut inner = state.lock().unwrap();
    let s = inner.session(&id).unwrap();
    let start = Instant::now();
    let end = start + Duration::from_secs(5);
    let mut queue = FrameQueue {
        since: start,
        ..Default::default()
    };
    for us in 1..=20 {
        let at = if us == 20 { end } else { start };
        queue.push(QueuedFrame {
            received: at - Duration::from_micros(us),
            data: vec![42],
        });
        assert_eq!(queue.pop_at(0, at), [42]);
    }
    s.streams.insert(0, Arc::new(Mutex::new(queue)));
    let metrics = s.viewer_metrics(Some(0), end.into_std());
    assert_eq!(metrics.queue_p50_us, Some(10));
    assert_eq!(metrics.queue_p95_us, Some(19));
    assert_eq!(metrics.rtt_ms, None);
    let json = serde_json::to_value(metrics).unwrap();
    assert_eq!(json["queueP50Us"], 10);
    assert_eq!(json["queueP95Us"], 19);
    assert_eq!(json["effectiveQuality"], "auto");
    assert_eq!(json["effectiveFps"], 60);
    assert_eq!(json["powerSaving"], false);
    for mid in [None, Some(1), Some(99)] {
        let metrics = s.viewer_metrics(mid, end.into_std());
        assert_eq!((metrics.queue_p50_us, metrics.queue_p95_us), (None, None));
    }
    let read = |at: Instant| s.viewer_metrics(Some(0), at.into_std()).queue_p50_us;
    let deadline = end + IDLE_QUEUE;
    assert_eq!(read(deadline), Some(10));
    let idle = deadline + Duration::from_micros(1);
    assert!(s.streams[&0].lock().unwrap().pop_at(0, idle).is_empty());
    assert_eq!(read(idle), None);
    s.queue_frame(0, 2, true, vec![1]).unwrap();
    assert_eq!(s.streams[&0].lock().unwrap().pop_at(0, idle), [1]);
    assert_eq!(
        s.viewer_metrics(Some(0), idle.into_std()).queue_p50_us,
        None
    );
    s.reset_display();
    assert_eq!(s.viewer_metrics(Some(0), end.into_std()).queue_p50_us, None);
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
    assert_eq!(MAX_QUEUED_FRAMES, 3);
    for seq in 3..=(MAX_QUEUED_FRAMES as u64 + 1) {
        assert_eq!(
            session.queue_frame(1, seq, false, vec![9]).unwrap(),
            seq <= MAX_QUEUED_FRAMES as u64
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
fn viewer_backlog_pressure_keeps_a_decodable_prefix_and_recovers_in_order() {
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "a", &[0]);
    let mut inner = state.lock().unwrap();
    let s = inner.session(&id).unwrap();
    // A small payload can retain a large allocation. Charge capacity, not len.
    let queue = |s: &mut Session, seq: u8, key, capacity, level| {
        let mut data = Vec::with_capacity(capacity);
        data.push(seq);
        s.queue_stream(
            0,
            u64::from(seq),
            key,
            Instant::now(),
            FrameStage::Ready { data, notify: true },
            level,
        )
        .unwrap()
    };
    let (accepted, claim) = queue(s, 1, true, LOW_BACKLOG_BYTES + 1, Pressure::Critical);
    assert!(accepted && claim.is_some());
    assert!(queue(s, 2, false, CRITICAL_BACKLOG_BYTES, Pressure::Critical).0);
    assert!(!queue(s, 3, false, 1, Pressure::Critical).0);
    assert!(!queue(s, 4, false, 1, Pressure::Low).0);
    s.retry_stream_keyframes(Pressure::Low);
    assert!(rx.is_empty());
    assert_eq!(s.poll(0), [1]);
    assert_eq!(s.poll(0), [2]);
    assert!(s.poll(0).is_empty());
    s.retry_stream_keyframes(Pressure::Low);
    s.retry_stream_keyframes(Pressure::Low);
    assert_eq!(
        rx.try_recv().unwrap(),
        WireMessage::SessionControl(ControlCommand::RequestKeyframe)
    );
    assert!(rx.is_empty());
    assert!(queue(s, 5, true, 1, Pressure::Low).1.is_some());
    assert!(queue(s, 6, false, LOW_BACKLOG_BYTES, Pressure::Low).0);
    assert!(!queue(s, 7, false, 1, Pressure::Low).0);
    assert_eq!(s.poll(0), [5]);
    assert_eq!(s.poll(0), [6]);
    assert!(queue(s, 8, true, 1, Pressure::Normal).0);
    assert!(queue(s, 9, false, LOW_BACKLOG_BYTES + 1, Pressure::Normal).0);
    assert!(queue(s, 10, false, 1, Pressure::Normal).0);
    for seq in 8..=10 {
        assert_eq!(s.poll(0), [seq]);
    }

    // No new network packet is needed to shed a queued suffix on a pressure rise.
    assert!(queue(s, 11, false, 1, Pressure::Normal).0);
    assert!(queue(s, 12, false, CRITICAL_BACKLOG_BYTES + 1, Pressure::Normal).0);
    assert!(queue(s, 13, false, 1, Pressure::Normal).0);
    s.retry_stream_keyframes(Pressure::Critical);
    assert_eq!(s.poll(0), [11]);
    assert!(s.poll(0).is_empty());
    assert!(!queue(s, 14, false, 1, Pressure::Normal).0);
}

#[test]
fn viewer_allocation_failure_waits_for_relief_and_coalesces_recovery() {
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "a", &[0, 1]);
    let mut inner = state.lock().unwrap();
    let s = inner.session(&id).unwrap();
    for mid in [0, 1] {
        assert!(s
            .queue_received_and_claim_notify(mid, 1, true, vec![1], Instant::now())
            .unwrap()
            .is_some());
    }
    s.video_allocation_failed(Some(0)).unwrap();
    assert!(s.poll(0).is_empty());
    assert!(!s.queue_frame(0, 3, false, vec![3]).unwrap());
    assert!(s.queue_frame(1, 2, false, vec![2]).unwrap());
    assert_eq!(s.poll(1), [1]);
    assert_eq!(s.poll(1), [2]);
    s.retry_stream_keyframes(Pressure::Critical);
    assert!(rx.is_empty());
    s.video_allocation_failed(None).unwrap();
    s.retry_stream_keyframes(Pressure::Low);
    s.retry_stream_keyframes(Pressure::Normal);
    assert_eq!(
        rx.try_recv().unwrap(),
        WireMessage::SessionControl(ControlCommand::RequestKeyframe)
    );
    assert!(rx.is_empty());
    for mid in [0, 1] {
        assert!(!s.queue_frame(mid, 4, false, vec![4]).unwrap());
        assert!(s
            .queue_received_and_claim_notify(mid, 5, true, vec![5], Instant::now())
            .unwrap()
            .is_some());
        assert_eq!(s.poll(mid), [5]);
    }
}

#[tokio::test(start_paused = true)]
async fn ownerless_queue_keeps_only_the_starting_picture_until_the_window_opens() {
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "a", &[0]);
    {
        let mut inner = state.lock().unwrap();
        let s = inner.session(&id).unwrap();
        assert!(s.queue_frame(0, 1, true, vec![1]).unwrap());
        s.install_windows(WindowMonitors::new(), vec![]);
        assert!(s.poll(0).is_empty());
        assert!(s.queue_frame(0, 2, true, vec![2]).unwrap());
        assert!(!s.queue_frame(0, 3, false, vec![3]).unwrap());
    }
    tokio::time::advance(IDLE_QUEUE).await;
    let mut inner = state.lock().unwrap();
    let s = inner.session(&id).unwrap();
    s.retry_keyframe();
    assert!(rx.is_empty());
    s.install_windows([(viewer_label(&id, 1), vec![0])].into(), vec![0]);
    assert_eq!(s.poll(0), [2]);
    assert!(s.poll(0).is_empty());
    assert_eq!(
        rx.try_recv().unwrap(),
        WireMessage::SessionControl(ControlCommand::RequestKeyframe)
    );
    assert!(s.queue_frame(0, 4, true, vec![4]).unwrap());
    assert_eq!(s.poll(0), [4]);
    assert!(rx.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_quick_restore_after_the_last_picture_was_polled_requires_a_new_baseline() {
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "a", &[0, 1]);
    let label = viewer_label(&id, 0);
    let mut inner = state.lock().unwrap();
    let s = inner.session(&id).unwrap();
    assert!(s.queue_frame(0, 10, true, vec![1]).unwrap());
    assert_eq!(s.poll(0), [1]);
    s.window_minimized(&label, true);
    assert!(rx.is_empty());
    // Restore before power saving starts, without receiving any hidden frames.
    s.window_minimized(&label, false);
    assert_eq!(
        rx.try_recv().unwrap(),
        WireMessage::SessionControl(ControlCommand::RequestKeyframe)
    );
    assert!(!s.queue_frame(0, 11, false, vec![2]).unwrap());
    assert!(s.poll(0).is_empty());
    assert!(s.queue_frame(0, 12, true, vec![3]).unwrap());
    assert_eq!(s.poll(0), [3]);
    assert!(rx.is_empty());
}

#[tokio::test(start_paused = true)]
async fn minimized_and_idle_queues_release_frames_and_rearm_on_visibility() {
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "a", &[0, 1]);
    let label = viewer_label(&id, 0);
    let claim = |s: &mut Session, seq| {
        s.queue_received_and_claim_notify(0, seq, true, vec![seq as u8], Instant::now())
            .unwrap()
    };
    {
        let mut inner = state.lock().unwrap();
        let s = inner.session(&id).unwrap();
        assert!(claim(s, 1).is_some());
        s.window_minimized(&label, true);
        assert!(s.poll(0).is_empty());
        assert!(claim(s, 2).is_none());
        assert!(!s.queue_frame(0, 3, false, vec![3]).unwrap());
        assert!(s.queue_frame(1, 1, true, vec![8]).unwrap());
        assert_eq!(s.poll(1), [8]);
    }
    tokio::time::advance(IDLE_QUEUE).await;
    {
        let mut inner = state.lock().unwrap();
        let s = inner.session(&id).unwrap();
        s.retry_keyframe();
        assert!(rx.is_empty());
        s.window_minimized(&label, false);
        assert_eq!(
            rx.try_recv().unwrap(),
            WireMessage::SessionControl(ControlCommand::RequestKeyframe)
        );
        assert!(claim(s, 4).is_some());
        assert_eq!(s.poll(0), [4]);
        assert!(claim(s, 5).is_some());
    }
    tokio::time::advance(IDLE_QUEUE).await;
    let mut inner = state.lock().unwrap();
    let s = inner.session(&id).unwrap();
    s.retry_keyframe();
    assert!(claim(s, 6).is_none());
    assert!(!s.queue_frame(0, 7, false, vec![7]).unwrap());
    assert!(rx.is_empty());
    assert!(s.poll(0).is_empty());
    s.retry_keyframe();
    assert_eq!(
        rx.try_recv().unwrap(),
        WireMessage::SessionControl(ControlCommand::RequestKeyframe)
    );
    assert!(claim(s, 8).is_some());
    assert_eq!(s.poll(0), [8]);
    assert!(rx.is_empty());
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
fn drag_across_windows_keeps_one_owner_and_drops_at_the_destination() {
    use crate::viewer::drag::{Hit, Region};
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "peer", &[0, 1]);
    let source = viewer_label(&id, 0);
    let target = viewer_label(&id, 1);
    let start = InputEvent::MouseMove {
        monitor_id: 0,
        norm_x: 0.25,
        norm_y: 0.5,
    };
    let end = InputEvent::MouseMove {
        monitor_id: 1,
        norm_x: 1.0,
        norm_y: 0.0,
    };
    let button = |pressed| InputEvent::MouseButton {
        button: MouseButtonKind::Left,
        pressed,
        suppress_edge_snap: false,
    };
    let hit = Hit {
        hwnd: 2,
        x: 1279,
        y: 50,
        width: 1280,
        height: 900,
    };
    let region = |monitor_id| Region {
        monitor_id,
        image: [0, 50, 1280, 850],
        clip: [0, 0, 1280, 900],
    };
    {
        let mut inner = state.lock().unwrap();
        let s = inner.session(&id).unwrap();
        assert!(s
            .set_drag_regions(&target, 2, 0, [1280, 900], vec![region(0)])
            .is_err());
        assert!(s
            .set_drag_regions(&target, 2, 0, [1280, 900], vec![region(1)])
            .unwrap());
    }
    let motion = |label: &str, point| {
        state
            .lock()
            .unwrap()
            .session(&id)
            .unwrap()
            .move_drag(label, point)
            .unwrap()
    };
    assert!(state.viewer_input(&source, &id, start.clone()).unwrap());
    assert!(!motion(&source, Some(hit)));
    assert!(state
        .viewer_input_with(&source, &id, start.clone(), Some(button(true)))
        .unwrap());
    assert!(state.viewer_input(&source, &id, end.clone()).is_err());
    assert!(!motion(&target, Some(hit)));
    assert!(!motion(&source, Some(Hit { hwnd: 3, ..hit })));
    assert!(!motion(&source, Some(Hit { y: 49, ..hit })));
    assert!(!motion(&source, Some(Hit { width: 800, ..hit })));
    assert!(motion(&source, Some(Hit { x: 654, ..hit })));
    assert!(!motion(&source, None));
    assert!(motion(&source, Some(hit)));
    assert!(!motion(&target, None));
    assert!(state.viewer_input(&source, &id, button(false)).unwrap());
    assert!(!motion(&source, Some(hit)));
    for event in [start, button(true), end, button(false)] {
        assert_eq!(rx.try_recv().unwrap(), WireMessage::Input(event));
    }
    assert!(rx.try_recv().is_err());
}

#[test]
fn drag_gap_and_control_loss_never_replay_an_unsent_edge() {
    use crate::viewer::drag::{Hit, Region};
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "peer", &[0, 1]);
    let source = viewer_label(&id, 0);
    let edge = Hit {
        hwnd: 2,
        x: 639,
        y: 399,
        width: 640,
        height: 480,
    };
    let region = Region {
        monitor_id: 1,
        image: [0, 0, 640, 400],
        clip: [0, 0, 640, 480],
    };
    {
        let mut inner = state.lock().unwrap();
        let s = inner.session(&id).unwrap();
        s.set_drag_regions(&viewer_label(&id, 1), 2, 0, [640, 480], vec![region])
            .unwrap();
    }
    let button = |pressed| InputEvent::MouseButton {
        button: MouseButtonKind::Left,
        pressed,
        suppress_edge_snap: false,
    };
    let motion = |point| {
        let mut inner = state.lock().unwrap();
        inner
            .session(&id)
            .unwrap()
            .move_drag(&source, point)
            .unwrap()
    };
    // Do not poll the transport: UP must contend with the still-pending move.
    let drag_to_edge = || {
        assert!(state
            .viewer_input_with(&source, &id, hover(0), Some(button(true)))
            .unwrap());
        assert!(motion(Some(edge)));
    };
    for gap in [
        None,
        Some(Hit { y: 400, ..edge }),
        Some(Hit { hwnd: 3, ..edge }),
    ] {
        drag_to_edge();
        assert!(!motion(gap));
        assert!(state.viewer_input(&source, &id, button(false)).unwrap());
        for event in [hover(0), button(true), button(false)] {
            assert_eq!(rx.try_recv().unwrap(), WireMessage::Input(event));
        }
        assert!(rx.try_recv().is_err());
    }

    drag_to_edge();
    assert!(state.viewer_input(&source, &id, hover(0)).unwrap());
    assert!(state.viewer_input(&source, &id, button(false)).unwrap());
    for event in [hover(0), button(true), hover(0), button(false)] {
        assert_eq!(rx.try_recv().unwrap(), WireMessage::Input(event));
    }

    drag_to_edge();
    let mut inner = state.lock().unwrap();
    let s = inner.session(&id).unwrap();
    s.viewer_desktop(DesktopKind::Default, false, true);
    s.viewer_desktop(DesktopKind::Default, true, false);
    assert!(s.motion.take().is_none());
    assert!(!s.move_drag(&source, Some(edge)).unwrap());
    assert!(s.release_owner(&source).unwrap());
    for event in [hover(0), button(true), InputEvent::ReleaseAllKeys] {
        assert_eq!(rx.try_recv().unwrap(), WireMessage::Input(event));
    }
    assert!(rx.try_recv().is_err());
}

#[test]
fn drag_withdrawn_destination_drops_only_its_pending_edge_before_button_up() {
    use crate::viewer::drag::{Hit, Region};
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "peer", &[0, 1, 2]);
    let source = viewer_label(&id, 0);
    let target = viewer_label(&id, 1);
    let sibling = viewer_label(&id, 2);
    let button = |pressed| InputEvent::MouseButton {
        button: MouseButtonKind::Left,
        pressed,
        suppress_edge_snap: false,
    };
    let region = |monitor_id, right| Region {
        monitor_id,
        image: [0, 0, right, 400],
        clip: [0, 0, 640, 400],
    };
    let edge = Hit {
        hwnd: 2,
        x: 639,
        y: 0,
        width: 640,
        height: 400,
    };
    // No writer poll or new pointer sample between the edge and UP.
    for change in ["hidden", "resized", "reassigned", "closed"] {
        assert!(state
            .viewer_input_with(&source, &id, hover(0), Some(button(true)))
            .unwrap());
        {
            let mut inner = state.lock().unwrap();
            let s = inner.session(&id).unwrap();
            s.set_drag_regions(&target, 2, 0, [640, 400], vec![region(1, 640)])
                .unwrap();
            assert!(s.move_drag(&source, Some(edge)).unwrap());
            match change {
                "hidden" => {
                    s.set_drag_regions(&target, 2, 0, [640, 400], vec![])
                        .unwrap();
                }
                "resized" => {
                    s.set_drag_regions(&target, 2, 0, [640, 400], vec![region(1, 600)])
                        .unwrap();
                }
                "reassigned" => {
                    let mut windows = s.window_monitors.clone();
                    windows.insert(target.clone(), vec![1, 3]);
                    s.install_windows(windows, vec![0, 1, 3, 2]);
                }
                _ => {
                    inner.detach(&id, &target).unwrap();
                }
            }
        }
        assert!(state.viewer_input(&source, &id, button(false)).unwrap());
        for event in [hover(0), button(true), button(false)] {
            assert_eq!(
                rx.try_recv().unwrap(),
                WireMessage::Input(event),
                "{change}"
            );
        }
        assert!(rx.try_recv().is_err(), "{change}");
    }

    // A fresh drag can still land at the exact edge. Republishing the same
    // picture must not eat its final position.
    assert!(state
        .viewer_input_with(&source, &id, hover(0), Some(button(true)))
        .unwrap());
    {
        let mut inner = state.lock().unwrap();
        let s = inner.session(&id).unwrap();
        s.set_drag_regions(&sibling, 3, 0, [640, 400], vec![region(2, 640)])
            .unwrap();
        assert!(s.move_drag(&source, Some(Hit { hwnd: 3, ..edge })).unwrap());
        s.set_drag_regions(&sibling, 3, 0, [640, 400], vec![region(2, 640)])
            .unwrap();
    }
    assert!(state.viewer_input(&source, &id, button(false)).unwrap());
    let end = InputEvent::MouseMove {
        monitor_id: 2,
        norm_x: 1.0,
        norm_y: 0.0,
    };
    for event in [hover(0), button(true), end, button(false)] {
        assert_eq!(rx.try_recv().unwrap(), WireMessage::Input(event));
    }
    assert!(rx.try_recv().is_err());
}

#[test]
fn drag_uses_physical_client_edges_and_rejects_a_stale_resize() {
    use crate::viewer::drag::{Hit, Region};
    let state = AppState::default();
    let (id, _rx) = viewer_with_monitors(&state, "peer", &[0, 1]);
    let source = viewer_label(&id, 0);
    let target = viewer_label(&id, 1);
    assert!(state
        .viewer_input_with(
            &source,
            &id,
            hover(0),
            Some(InputEvent::MouseButton {
                button: MouseButtonKind::Left,
                pressed: true,
                suppress_edge_snap: false,
            }),
        )
        .unwrap());
    let mut inner = state.lock().unwrap();
    let s = inner.session(&id).unwrap();
    // At 400%, 400.5 CSS pixels are 1602 client pixels, not 1600 or 1604.
    let hit = Hit {
        hwnd: 2,
        x: 0,
        y: 100,
        width: 1602,
        height: 1202,
    };
    let region = Region {
        monitor_id: 1,
        image: [0, 100, 1602, 1102],
        clip: [0, 0, hit.width, hit.height],
    };
    assert!(s
        .set_drag_regions(&target, 2, 0, [hit.width, hit.height], vec![region])
        .unwrap());
    for (x, y, rx, ry) in [
        (0, 100, 0, 0),
        (1, 101, 1, 1),
        (1600, 1100, 1278, 798),
        (1601, 1101, 1279, 799),
    ] {
        assert!(s.move_drag(&source, Some(Hit { x, y, ..hit })).unwrap());
        assert_eq!(
            s.motion.take(),
            Some(InputEvent::MouseMove {
                monitor_id: 1,
                norm_x: rx as f32 / 1279.0,
                norm_y: ry as f32 / 799.0,
            })
        );
    }
    for point in [
        Hit { x: 1602, ..hit },
        Hit { y: 1102, ..hit },
        Hit { width: 1600, ..hit },
        Hit {
            height: 1204,
            ..hit
        },
    ] {
        assert!(!s.move_drag(&source, Some(point)).unwrap());
    }
    assert!(s.motion.take().is_none());
}

#[test]
fn drag_never_survives_blur_or_routes_to_a_stale_picture() {
    use crate::viewer::drag::{Hit, Region};
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "peer", &[0, 1]);
    let source = viewer_label(&id, 0);
    let target = viewer_label(&id, 1);
    let start = InputEvent::MouseMove {
        monitor_id: 0,
        norm_x: 0.25,
        norm_y: 0.5,
    };
    let down = InputEvent::MouseButton {
        button: MouseButtonKind::Left,
        pressed: true,
        suppress_edge_snap: false,
    };
    assert!(state
        .viewer_input_with(&source, &id, start.clone(), Some(down.clone()))
        .unwrap());
    let hit = Hit {
        hwnd: 2,
        x: 80,
        y: 70,
        width: 640,
        height: 400,
    };
    {
        let mut inner = state.lock().unwrap();
        let s = inner.session(&id).unwrap();
        let region = || Region {
            monitor_id: 1,
            image: [0, 0, 640, 400],
            clip: [0, 0, 640, 400],
        };
        s.set_drag_regions(&target, 2, 0, [640, 400], vec![region()])
            .unwrap();
        s.info.view_only = true;
        assert!(!s.move_drag(&source, Some(hit)).unwrap());
        s.info.view_only = false;
        s.subscribed.retain(|&mid| mid != 1);
        assert!(!s.move_drag(&source, Some(hit)).unwrap());
        s.subscribed.push(1);
        s.display_epoch += 1;
        assert!(!s.move_drag(&source, Some(hit)).unwrap());
        assert!(!s
            .set_drag_regions(&target, 2, 0, [640, 400], vec![region()])
            .unwrap());
        s.set_drag_regions(&target, 2, 1, [640, 400], vec![region()])
            .unwrap();
        assert!(s.move_drag(&source, Some(hit)).unwrap());
        assert!(s.release_owner(&source).unwrap());
    }
    // Regaining foreground and moving the mouse does not re-arm the old drag.
    assert!(state.viewer_input(&source, &id, start.clone()).unwrap());
    let mut inner = state.lock().unwrap();
    let s = inner.session(&id).unwrap();
    assert!(!s.move_drag(&source, Some(hit)).unwrap());
    assert!(!s.move_drag(&source, None).unwrap());
    assert_eq!(s.motion.take(), Some(start.clone()));
    for event in [start, down, InputEvent::ReleaseAllKeys] {
        assert_eq!(rx.try_recv().unwrap(), WireMessage::Input(event));
    }
    assert!(rx.try_recv().is_err());
}

#[test]
fn drag_local_gap_discards_only_the_current_owners_unsent_motion() {
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "peer", &[0, 1]);
    let source = viewer_label(&id, 0);
    let other = viewer_label(&id, 1);
    let button = |pressed| InputEvent::MouseButton {
        button: MouseButtonKind::Left,
        pressed,
        suppress_edge_snap: false,
    };
    assert!(state
        .viewer_input_with(&source, &id, hover(0), Some(button(true)))
        .unwrap());
    let edge = InputEvent::MouseMove {
        monitor_id: 0,
        norm_x: 1.0,
        norm_y: 0.5,
    };
    assert!(state.viewer_input(&source, &id, edge).unwrap());
    {
        let mut inner = state.lock().unwrap();
        let s = inner.session(&id).unwrap();
        assert!(!s.discard_drag_motion(&other, 0).unwrap());
        assert!(!s.discard_drag_motion(&source, 1).unwrap());
        assert!(s.discard_drag_motion(&source, 0).unwrap());
    }
    assert!(state.viewer_input(&source, &id, button(false)).unwrap());
    for event in [hover(0), button(true), button(false)] {
        assert_eq!(rx.try_recv().unwrap(), WireMessage::Input(event));
    }
    assert!(rx.try_recv().is_err());
    assert!(state.viewer_input(&source, &id, hover(0)).unwrap());
    let mut inner = state.lock().unwrap();
    let s = inner.session(&id).unwrap();
    assert!(!s.discard_drag_motion(&source, 0).unwrap());
    assert_eq!(s.motion.take(), Some(hover(0)));
}

#[test]
fn viewer_restricts_edge_snap_for_positioned_and_standalone_clicks() {
    let button = |pressed, suppress_edge_snap| InputEvent::MouseButton {
        button: MouseButtonKind::Left,
        pressed,
        suppress_edge_snap,
    };
    for (desktop, negotiated, expected) in [
        (DesktopKind::Default, true, true),
        (DesktopKind::Default, false, false),
        (DesktopKind::Winlogon, true, false),
    ] {
        let state = AppState::default();
        let (id, mut rx) = viewer_with_monitors(&state, "peer", &[0]);
        let label = viewer_label(&id, 0);
        {
            let mut inner = state.lock().unwrap();
            let s = inner.session(&id).unwrap();
            if negotiated {
                s.info.capabilities.push(EXT_SUPPRESS_EDGE_SNAP.into());
            }
            s.viewer_desktop(desktop, true, false);
        }
        for positioned in [true, false] {
            if positioned {
                assert!(state
                    .viewer_input_with(&label, &id, hover(0), Some(button(true, true)))
                    .unwrap());
            } else {
                assert!(state.viewer_input(&label, &id, hover(0)).unwrap());
                assert!(state.viewer_input(&label, &id, button(true, true)).unwrap());
            }
            assert!(state
                .viewer_input(&label, &id, button(false, true))
                .unwrap());
            for event in [hover(0), button(true, expected), button(false, false)] {
                assert_eq!(rx.try_recv().unwrap(), WireMessage::Input(event));
            }
        }
    }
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
        suppress_edge_snap: false,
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
            suppress_edge_snap: false,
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
    assert!(!prefs.monitor_bar_collapsed);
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
fn monitor_bar_collapsed_is_shared_across_registered_viewers_and_main() {
    let state = AppState::default();
    let (a, _a_rx) = viewer_with_monitors(&state, "peer-a", &[0, 1]);
    let (b, _b_rx) = viewer_with_monitors(&state, "peer-b", &[0]);
    let mut inner = state.lock().unwrap();
    let collapse = |p: &mut UiPreferencesDto| p.monitor_bar_collapsed = true;
    assert!(inner.viewer_preference_update("other", collapse).is_err());
    assert!(inner
        .viewer_preference_update(&viewer_label(&a, 2), collapse)
        .is_err());
    let first = viewer_label(&a, 0);
    let split = viewer_label(&a, 1);
    let other_peer = viewer_label(&b, 0);
    for (caller, enabled) in [(first.as_str(), true), ("main", false)] {
        let prefs = inner
            .viewer_preference_update(caller, |p| p.monitor_bar_collapsed = enabled)
            .unwrap();
        let public = inner.commit_preferences(&prefs);
        assert_eq!(public.monitor_bar_collapsed, enabled);
        for label in ["main", &first, &split, &other_peer] {
            let view = inner.window_preferences(label);
            assert_eq!(view.monitor_bar_collapsed, enabled);
            assert_eq!(view.revision, public.revision);
            assert!(!view.toolbar_click_only);
        }
    }
}

#[test]
fn global_preferences_do_not_broadcast_split_viewer_overrides_or_private_paths() {
    let state = AppState::default();
    let mut initial = state.lock().unwrap().prefs.clone();
    assert!(
        !initial.clipboard_auto_sync
            && !initial.share_clipboard_to_viewer
            && !initial.allow_uac_control
    );
    initial.clipboard_auto_sync = true;
    state.lock().unwrap().commit_preferences(&initial);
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
fn fresh_ui_preferences_default_uac_and_clipboard_sync_off_and_preserve_opt_in() {
    let defaults = UiPreferencesDto::default();
    assert!(!defaults.allow_uac_control);
    assert!(!defaults.share_clipboard_to_viewer);
    assert!(!defaults.clipboard_auto_sync);

    let mut value = serde_json::to_value(&defaults).unwrap();
    assert_eq!(value["allowUacControl"], false);
    assert_eq!(value["shareClipboardToViewer"], false);
    assert_eq!(value["clipboardAutoSync"], false);

    value["allowUacControl"] = true.into();
    value["shareClipboardToViewer"] = true.into();
    value["clipboardAutoSync"] = true.into();
    let opted_in: UiPreferencesDto = serde_json::from_value(value).unwrap();
    assert!(opted_in.allow_uac_control);
    assert!(opted_in.share_clipboard_to_viewer);
    assert!(opted_in.clipboard_auto_sync);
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
fn an_elevated_window_blocks_input_but_keeps_the_picture() {
    let mut s = Session::new(sample_session("a".into()), None, oneshot::channel().0);
    s.viewer_desktop(DesktopKind::Default, false, true);
    assert!(!s.desktop_held.get() && !s.allows_input());
    assert_eq!(s.info.display_state, "ready");
    s.queue_frame(7, 1, true, vec![1]).unwrap();
    assert!(!s.poll(7).is_empty());
    s.viewer_desktop(DesktopKind::Default, true, false);
    assert!(s.allows_input());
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
fn queue_received_and_claim_notify_coalesces_and_rolls_back_on_emit_error() {
    let state = AppState::default();
    let (id, _rx) = viewer_with_monitors(&state, "a", &[0]);
    let expected_label = viewer_label(&id, 0);
    let queue_and_claim = |seq, key| {
        state
            .lock()
            .unwrap()
            .session(&id)
            .unwrap()
            .queue_received_and_claim_notify(0, seq, key, vec![seq as u8], Instant::now())
            .unwrap()
    };

    // First frame claims notification under the same lock; failed emit rolls back.
    let (label, claim) = queue_and_claim(1, true).unwrap();
    assert_eq!(label, expected_label);
    assert!(claim.emit(|| Err(())).is_err());

    // After rollback, the next queued frame can claim and emit successfully.
    let (label, claim) = queue_and_claim(2, false).unwrap();
    assert_eq!(label, expected_label);
    claim.emit(|| Ok::<(), ()>(())).unwrap();

    // While unread, subsequent frames stay queued without re-claiming or duplicating events.
    assert!(queue_and_claim(3, false).is_none());

    // Polling clears the notified bit so the next frame claims again.
    assert_eq!(state.poll(&expected_label, &id, None).unwrap(), [1]);
    let (label, claim) = queue_and_claim(4, false).unwrap();
    assert_eq!(label, expected_label);
    claim.emit(|| Ok::<(), ()>(())).unwrap();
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
        !serde_json::from_value::<HostConfigDto>(config)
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
        crate::tray_text(
            crate::text::Lang::Ko,
            Some(("PC", "s")),
            Some(crate::host::bridge::Hoster::Service),
            false,
            false,
            true,
            false
        )
        .1,
        "원격 제어 중 (PC · 화면 가림) · 끊기"
    );
}

#[test]
fn v13_preferences_default_for_old_files_and_repair_what_they_cannot_show() {
    let mut old = serde_json::to_value(UiPreferencesDto::default()).unwrap();
    let fields = old.as_object_mut().unwrap();
    for key in [
        "loupeShape",
        "loupeSize",
        "loupeZoom",
        "launcherFilter",
        "dismissedKeyExpiries",
    ] {
        assert!(fields.remove(key).is_some(), "{key} is not serialized");
    }
    let mut prefs: UiPreferencesDto = serde_json::from_value(old).unwrap();
    prefs.validate().unwrap();
    assert_eq!(
        (prefs.loupe_shape.as_str(), prefs.loupe_size.as_str()),
        ("square", "md")
    );
    assert_eq!(prefs.loupe_zoom, 2.0);
    assert_eq!(prefs.launcher_filter, LauncherFilterPref::default());
    assert_eq!(prefs.launcher_filter.tier, "all");
    assert!(prefs.dismissed_key_expiries.is_empty());

    let mut saved = serde_json::to_value(UiPreferencesDto::default()).unwrap();
    saved.as_object_mut().unwrap().extend(
        serde_json::json!({
            "loupeShape": "circle",
            "loupeSize": "lg",
            "loupeZoom": 3.0,
            "launcherFilter": { "tier": "trusted", "onlineOnly": true, "viewOnlyOnly": true },
            "dismissedKeyExpiries": { "node-a": 1_900_000_000u64 }
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    let mut prefs: UiPreferencesDto = serde_json::from_value(saved).unwrap();
    prefs.validate().unwrap();
    assert_eq!(
        (prefs.loupe_shape.as_str(), prefs.loupe_size.as_str()),
        ("circle", "lg")
    );
    assert_eq!(prefs.loupe_zoom, 3.0);
    assert_eq!(
        prefs.launcher_filter,
        LauncherFilterPref {
            tier: "trusted".into(),
            online_only: true,
            exclude_locked: false,
            view_only_only: true,
        }
    );
    assert_eq!(prefs.dismissed_key_expiries["node-a"], 1_900_000_000);

    // A cosmetic value the app cannot show is repaired, never a reason to
    // lose every other preference.
    prefs.loupe_shape = "star".into();
    prefs.loupe_size = "xl".into();
    prefs.launcher_filter.tier = "vip".into();
    for (typed, snapped) in [
        (f32::NAN, 2.0),
        (0.0, 1.5),
        (2.4, 2.0),
        (2.6, 3.0),
        (99.0, 4.0),
    ] {
        prefs.loupe_zoom = typed;
        prefs.validate().unwrap();
        assert_eq!(prefs.loupe_zoom, snapped);
    }
    assert_eq!(
        (prefs.loupe_shape.as_str(), prefs.loupe_size.as_str()),
        ("square", "md")
    );
    assert_eq!(prefs.launcher_filter.tier, "all");
    assert!(prefs.launcher_filter.online_only);

    prefs.dismissed_key_expiries = (0..300u64)
        .map(|n| (format!("node-{n:03}"), 1_000 + n))
        .chain([
            (String::new(), 9_999),
            (" padded ".into(), 9_999),
            ("zero".into(), 0),
            ("x".repeat(129), 9_999),
        ])
        .collect();
    prefs.validate().unwrap();
    assert_eq!(
        prefs.dismissed_key_expiries.len(),
        MAX_DISMISSED_KEY_EXPIRIES
    );
    // The entries that expire last are the ones that can still matter.
    assert!(prefs.dismissed_key_expiries.contains_key("node-299"));
    assert!(prefs.dismissed_key_expiries.contains_key("node-044"));
    assert!(!prefs.dismissed_key_expiries.contains_key("node-043"));
    let saved = serde_json::to_value(&prefs).unwrap();
    assert_eq!(saved["launcherFilter"]["excludeLocked"], false);
    assert_eq!(saved["loupeZoom"], 4.0);
}

#[test]
fn v13_host_and_session_fields_default_for_older_peers_and_use_the_frozen_names() {
    let mut host = serde_json::to_value(AppState::default().lock().unwrap().config()).unwrap();
    for (key, value) in [
        ("autoLockOnDisconnect", serde_json::json!(false)),
        ("hostDisarmAtUnix", serde_json::Value::Null),
        ("allowGhostPointer", serde_json::json!(true)),
        ("totpStatus", serde_json::Value::Null),
        ("oneTimeCodeCount", serde_json::json!(0)),
    ] {
        assert_eq!(host[key], value, "{key}");
        host.as_object_mut().unwrap().remove(key);
    }
    let legacy: HostConfigDto = serde_json::from_value(host).unwrap();
    assert!(legacy.allow_ghost_pointer && !legacy.auto_lock_on_disconnect);
    assert_eq!(
        (
            legacy.host_disarm_at_unix,
            legacy.totp_status,
            legacy.one_time_code_count
        ),
        (None, None, 0)
    );

    let state = AppState::default();
    {
        let mut inner = state.lock().unwrap();
        inner.local_security = LocalHostSecurity {
            auto_lock_on_disconnect: true,
            host_disarm_at_unix: Some(1_900_000_000),
            allow_ghost_pointer: false,
            totp_status: Some(TotpStatus {
                configured: true,
                mode: tailnet_desk_protocol::UnattendedAuthMode::PinAndTotp,
                updated_at_unix: Some(1_800_000_000),
            }),
            one_time_code_expiries: vec![1, u64::MAX],
            reauthorize_devices: true,
        };
    }
    let shown = serde_json::to_value(state.lock().unwrap().config()).unwrap();
    assert_eq!(shown["autoLockOnDisconnect"], true);
    assert_eq!(shown["recovery"]["reauthorizeDevices"], true);
    assert_eq!(shown["hostDisarmAtUnix"], 1_900_000_000u64);
    assert_eq!(shown["allowGhostPointer"], false);
    assert_eq!(shown["totpStatus"]["mode"], "pinAndTotp");
    // An expired code is no longer counted.
    assert_eq!(shown["oneTimeCodeCount"], 1);

    let mut session = serde_json::to_value(sample_session("s".into())).unwrap();
    assert_eq!(session["ghostPointerEnabled"], false);
    session
        .as_object_mut()
        .unwrap()
        .remove("ghostPointerEnabled");
    let legacy: SessionInfoDto = serde_json::from_value(session).unwrap();
    assert!(!legacy.ghost_pointer_enabled);

    let request = |extra: serde_json::Value| {
        let mut value = serde_json::json!({
            "peerId": "node", "peerIp": "100.65.2.3", "mode": "unattendedPin", "viewOnly": false
        });
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value::<ConnectRequestDto>(value).unwrap()
    };
    let plain = request(serde_json::json!({ "pin": "123456" }));
    assert!(plain.otp_code.is_none() && plain.one_time_code.is_none());
    let both = request(serde_json::json!({
        "pin": "123456", "otpCode": "654321", "oneTimeCode": "ABCD2345"
    }));
    assert_eq!(both.otp_code.as_ref().unwrap().as_str(), "654321");
    assert_eq!(both.one_time_code.as_ref().unwrap().as_str(), "ABCD2345");
}

#[test]
fn a_pointer_ping_is_a_bounded_rate_limited_hint_that_view_only_may_send() {
    let state = AppState::default();
    let (id, mut rx) = viewer_with_monitors(&state, "node", &[0, 1]);
    let label = |mid: u32| {
        let inner = state.lock().unwrap();
        let session = inner.viewer(&id).unwrap();
        session
            .window_monitors
            .iter()
            .find(|(_, mids)| mids.contains(&mid))
            .map(|(label, _)| label.clone())
            .unwrap()
    };
    let (first, second) = (label(0), label(1));
    // Without the negotiated extension nothing is sent.
    assert!(state
        .pointer_ping(&first, &id, 0, 1, 1)
        .unwrap_err()
        .starts_with("[td:pointer.unsupported]"));
    {
        let mut inner = state.lock().unwrap();
        let session = inner.session(&id).unwrap();
        session.info.capabilities.push(EXT_GHOST_POINTER.into());
        // A hint is not input: it needs no control.
        session.info.view_only = true;
    }
    for (x, y) in [(10_001, 0), (0, 10_001), (u16::MAX, u16::MAX)] {
        assert_eq!(
            state.pointer_ping(&first, &id, 0, x, y).unwrap_err(),
            "Invalid pointer position"
        );
    }
    // A window only points on the monitors it shows, in its own session.
    assert!(state.pointer_ping(&first, &id, 1, 5, 5).is_err());
    assert!(state.pointer_ping(&first, &id, 4, 5, 5).is_err());
    assert!(state.pointer_ping("main", &id, 0, 5, 5).is_err());
    assert!(state.pointer_ping(&first, "other", 0, 5, 5).is_err());
    assert!(rx.try_recv().is_err());

    assert!(state.pointer_ping(&first, &id, 0, 0, 10_000).unwrap());
    assert!(matches!(
        rx.try_recv().unwrap(),
        WireMessage::PointerPing {
            monitor_id: 0,
            norm_x: 0,
            norm_y: 10_000
        }
    ));
    // The next one inside the interval is dropped, on any monitor.
    assert!(!state.pointer_ping(&first, &id, 0, 7, 7).unwrap());
    assert!(!state.pointer_ping(&second, &id, 1, 7, 7).unwrap());
    assert!(rx.try_recv().is_err());
    state
        .lock()
        .unwrap()
        .session(&id)
        .unwrap()
        .last_pointer_ping = Some(Instant::now() - POINTER_PING_INTERVAL);
    assert!(state.pointer_ping(&second, &id, 1, 7, 8).unwrap());
    assert!(matches!(
        rx.try_recv().unwrap(),
        WireMessage::PointerPing {
            monitor_id: 1,
            norm_x: 7,
            norm_y: 8
        }
    ));
    // Nothing is pointed at while the host hides its screen.
    {
        let mut inner = state.lock().unwrap();
        let session = inner.session(&id).unwrap();
        session.last_pointer_ping = None;
        session.info.privacy_paused = true;
    }
    assert!(!state.pointer_ping(&first, &id, 0, 1, 1).unwrap());
    assert!(rx.try_recv().is_err());
}

#[test]
fn restricting_a_peer_to_viewing_ends_only_what_still_gives_it_control() {
    let host_session = |state: &AppState, view_only: bool, peer: &VerifiedPeer| {
        let slot = state.reserve().unwrap();
        let id = slot.id.clone();
        let (stop, stopped) = oneshot::channel();
        let mut info = sample_session(id.clone());
        info.view_only = view_only;
        let mut session = Session::new(info, None, stop);
        session.peer = Some(peer.clone());
        slot.activate_host(session, 1, None).unwrap();
        (id, stopped)
    };
    let other = VerifiedPeer {
        peer_id: "other".into(),
        ..peer()
    };

    // A controlling session of that peer ends.
    let state = enabled();
    let (id, mut stopped) = host_session(&state, false, &peer());
    // Another peer, or the same ID on another tailnet, is not touched.
    assert!(state
        .enforce_peer_view_only("office", "other")
        .unwrap()
        .is_none());
    assert!(state
        .enforce_peer_view_only("home", "node")
        .unwrap()
        .is_none());
    assert!(state.lock().unwrap().host_session().is_some());
    let ended = state
        .enforce_peer_view_only("office", "node")
        .unwrap()
        .unwrap();
    assert_eq!(
        (ended.session_id, ended.state.as_str()),
        (id, "disconnected")
    );
    assert_eq!(
        stopped.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    );
    assert!(state.lock().unwrap().host_session().is_none());
    assert!(state.lock().unwrap().config().enabled);

    // A session that only views already obeys the limit and stays.
    let state = enabled();
    let (_, mut stopped) = host_session(&state, true, &peer());
    assert!(state
        .enforce_peer_view_only("office", "node")
        .unwrap()
        .is_none());
    assert_eq!(stopped.try_recv(), Err(oneshot::error::TryRecvError::Empty));

    // So does another peer's controlling session.
    let state = enabled();
    let (_, mut stopped) = host_session(&state, false, &other);
    assert!(state
        .enforce_peer_view_only("office", "node")
        .unwrap()
        .is_none());
    assert_eq!(stopped.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    assert!(state.lock().unwrap().host_session().is_some());
}

#[test]
fn disarm_deadline_blocks_activation_and_only_connected_sessions_defer_disarm() {
    let state = enabled();
    {
        let mut inner = state.lock().unwrap();
        inner.disarm_generation = 7;
        inner.local_security.host_disarm_at_unix = Some(1_000);
        assert!(!inner.disarming_at(999));
        assert!(inner.disarming_at(1_000));
        assert!(inner.disarming_at(1_001));
        assert!(inner.disarming());
    }
    // Past deadline blocks new reservations and approval prompts.
    assert_eq!(state.reserve().err().as_deref(), Some("Host disabled"));
    assert_eq!(
        state.approval(peer(), 1, false, false).err().as_deref(),
        Some("Host disabled")
    );

    // A reservation taken before the deadline cannot activate once disarming begins.
    state.lock().unwrap().local_security.host_disarm_at_unix = Some(u64::MAX);
    let slot = state.reserve().unwrap();
    let info = sample_session(slot.id.clone());
    state.lock().unwrap().local_security.host_disarm_at_unix = Some(1);
    assert_eq!(
        slot.activate_host_checked(
            Session::new(info, None, oneshot::channel().0),
            1,
            None,
            || { true }
        )
        .unwrap_err(),
        "Connection cancelled"
    );
    assert!(state.lock().unwrap().incoming.is_none());

    // Connected session defers disarm; reconnecting grace does not.
    state.lock().unwrap().local_security.host_disarm_at_unix = Some(u64::MAX);
    let slot = state.reserve().unwrap();
    let sid = slot.id.clone();
    let mut info = sample_session(sid.clone());
    info.capabilities = vec![tailnet_desk_protocol::EXT_SESSION_RESUME.into()];
    let mut session = Session::new(info, None, oneshot::channel().0);
    session.peer = Some(peer());
    slot.activate_host(session, 1, None).unwrap();
    {
        let mut inner = state.lock().unwrap();
        let _token = inner.issue_ticket(&sid, 1, Some(0), &[]).unwrap();
        inner.local_security.host_disarm_at_unix = Some(1_000);
        assert!(inner.has_connected_host_session());
        // Wrong generation or before deadline skips.
        let (action, dropped) = inner.try_begin_disarm(6, 1_500);
        assert_eq!(action, DisarmAction::Skip);
        assert!(dropped.is_none());
        let (action, dropped) = inner.try_begin_disarm(7, 999);
        assert_eq!(action, DisarmAction::Skip);
        assert!(dropped.is_none());
        // Live connected session defers disarm without stopping host.
        let (action, dropped) = inner.try_begin_disarm(7, 1_500);
        assert_eq!(action, DisarmAction::Defer);
        assert!(dropped.is_none());
        assert!(inner.host.is_some());
        assert!(inner.has_connected_host_session());

        // Enter reconnecting grace before deadline, then let deadline arrive.
        inner.local_security.host_disarm_at_unix = Some(u64::MAX);
        let (_grace, waiting) = inner.wait_for_resume(&sid, 1).unwrap();
        assert_eq!(waiting.state, "reconnecting");
        assert!(!inner.has_connected_host_session());
        inner.local_security.host_disarm_at_unix = Some(1_000);
        let (action, dropped) = inner.try_begin_disarm(7, 1_500);
        assert_eq!(action, DisarmAction::Stopped);
        let dropped = dropped.expect("reconnecting slot must report disconnect");
        assert_eq!(
            (dropped.session_id, dropped.state.as_str()),
            (sid, "disconnected")
        );
        assert!(inner.host.is_none());
        assert!(inner.incoming.is_none());
        assert!(inner.resume.is_none());
        // Already disabled host reports AlreadyDisabled so saved deadline can be cleared.
        let (action, dropped) = inner.try_begin_disarm(7, 1_500);
        assert_eq!(action, DisarmAction::AlreadyDisabled);
        assert!(dropped.is_none());
    }
}

#[test]
fn hosting_that_is_still_starting_cannot_outlive_the_disarm_time() {
    // The timer comes first, clears the saved time and finds hosting still off.
    let state = AppState::default();
    let g = state.begin_host(true).unwrap();
    let mut inner = state.lock().unwrap();
    inner.local_security.host_disarm_at_unix = Some(1);
    let (action, _) = inner.try_begin_disarm(0, 1);
    assert_eq!(action, DisarmAction::AlreadyDisabled);
    inner.local_security.host_disarm_at_unix = None;
    assert!(inner.commit_host(g, host(g)).is_err());
    assert!(inner.host.is_none());
    drop(inner);

    // Hosting is ready first, but only after the time has passed.
    let g = state.begin_host(true).unwrap();
    let mut inner = state.lock().unwrap();
    inner.local_security.host_disarm_at_unix = Some(1);
    assert!(inner.commit_host(g, host(g)).is_err());
    assert!(inner.host.is_none());
    // A time that lies ahead does not get in the way.
    inner.local_security.host_disarm_at_unix = Some(u64::MAX);
    inner.commit_host(g, host(g)).unwrap();
    assert!(inner.host.is_some());
}

#[test]
fn peer_view_only_linearizes_activation_and_blocks_control_escalation_under_lock() {
    let dir = std::env::temp_dir().join(format!(
        "tnd-peer-view-only-race-{:032x}",
        rand::random::<u128>()
    ));
    let store = tailnet_desk_service::HostStore::for_dir(dir.clone(), false);
    let p = peer();
    store
        .set_peer_view_only(
            &p.tailnet_name,
            &p.peer_id,
            &p.host_name,
            &p.tailscale_ip.to_string(),
            true,
        )
        .unwrap();

    let state = enabled();
    // 1) Activation TOCTOU: control session must be rejected under lock once peer_view_only is set.
    let slot = state.reserve().unwrap();
    let mut ctrl_info = sample_session(slot.id.clone());
    ctrl_info.view_only = false;
    let ctrl_view_only = ctrl_info.view_only;
    let mut ctrl_session = Session::new(ctrl_info, None, oneshot::channel().0);
    ctrl_session.peer = Some(p.clone());
    assert_eq!(
        slot.activate_host_checked(ctrl_session, 1, None, || {
            ctrl_view_only
                || !store
                    .peer_view_only(&p.tailnet_name, &p.peer_id)
                    .unwrap_or(true)
        })
        .unwrap_err(),
        "Connection declined"
    );
    assert!(state.lock().unwrap().incoming.is_none());

    // 2) View-only session activates cleanly under the same live policy check.
    let slot = state.reserve().unwrap();
    let sid = slot.id.clone();
    let mut vo_info = sample_session(sid.clone());
    vo_info.view_only = true;
    vo_info.capabilities = vec![tailnet_desk_protocol::EXT_SESSION_RESUME.into()];
    let vo_flag = vo_info.view_only;
    let mut vo_session = Session::new(vo_info, None, oneshot::channel().0);
    vo_session.peer = Some(p.clone());
    slot.activate_host_checked(vo_session, 1, None, || {
        vo_flag
            || !store
                .peer_view_only(&p.tailnet_name, &p.peer_id)
                .unwrap_or(true)
    })
    .unwrap();
    let _token = state
        .lock()
        .unwrap()
        .issue_ticket(&sid, 1, Some(0), &[])
        .unwrap();

    // 3) Escalation TOCTOU: SetViewOnly { view_only: false } rechecks peer_view_only under lock
    // and rejects escalation without mutating session or resume ticket.
    {
        let mut inner = state.lock().unwrap();
        let updated = inner
            .update_host_view_only(&sid, false, || {
                store
                    .peer_view_only(&p.tailnet_name, &p.peer_id)
                    .unwrap_or(true)
            })
            .unwrap();
        assert!(updated.is_none());
        assert!(inner.host_session().unwrap().view_only);
        assert!(inner.resume.as_ref().unwrap().view_only());

        // Session-level cap (e.g. view-only OTC) also blocks escalation even when peer rule lifts.
        inner.incoming.as_mut().unwrap().host_view_only_cap = true;
        assert!(inner
            .update_host_view_only(&sid, false, || false)
            .unwrap()
            .is_none());
        inner.incoming.as_mut().unwrap().host_view_only_cap = false;
    }

    // 4) If escalation succeeded before peer_view_only was enabled, enforce_peer_view_only evicts it.
    store
        .set_peer_view_only(
            &p.tailnet_name,
            &p.peer_id,
            &p.host_name,
            &p.tailscale_ip.to_string(),
            false,
        )
        .unwrap();
    {
        let mut inner = state.lock().unwrap();
        let updated = inner
            .update_host_view_only(&sid, false, || {
                store
                    .peer_view_only(&p.tailnet_name, &p.peer_id)
                    .unwrap_or(true)
            })
            .unwrap()
            .unwrap();
        assert!(!updated.view_only);
        assert!(!inner.resume.as_ref().unwrap().view_only());
    }
    let evicted = state
        .enforce_peer_view_only(&p.tailnet_name, &p.peer_id)
        .unwrap()
        .unwrap();
    assert_eq!(evicted.session_id, sid);
    assert!(state.lock().unwrap().incoming.is_none());
    assert!(state.lock().unwrap().resume.is_none());

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn totp_only_activation_checks_pin_generation_without_requiring_pin_credential() {
    let state = enabled();
    assert!(state.lock().unwrap().credential.is_none());
    let initial_gen = state.lock().unwrap().pin_generation;

    // TotpOnly activates with matching pin_generation even when no PIN credential exists.
    let slot = state.reserve().unwrap();
    let sid = slot.id.clone();
    let mut totp_session = Session::new(sample_session(sid.clone()), None, oneshot::channel().0);
    totp_session.host_auth_mode = Some(AuthMode::TotpOnly);
    slot.activate_host_checked(totp_session, 1, Some(initial_gen), || true)
        .unwrap();
    state.disconnect_host().unwrap();

    // Policy change bumps pin_generation and rejects a stale TotpOnly activation.
    let slot = state.reserve().unwrap();
    let mut stale_totp = Session::new(sample_session(slot.id.clone()), None, oneshot::channel().0);
    stale_totp.host_auth_mode = Some(AuthMode::TotpOnly);
    state.lock().unwrap().unattended_policy_changed();
    assert_eq!(
        slot.activate_host_checked(stale_totp, 1, Some(initial_gen), || true)
            .unwrap_err(),
        "Connection cancelled"
    );

    // UnattendedPin still strictly requires s.credential.is_some() even when pin_generation matches.
    let current_gen = state.lock().unwrap().pin_generation;
    let slot = state.reserve().unwrap();
    let mut pin_session = Session::new(sample_session(slot.id.clone()), None, oneshot::channel().0);
    pin_session.host_auth_mode = Some(AuthMode::UnattendedPin);
    assert_eq!(
        slot.activate_host_checked(pin_session, 1, Some(current_gen), || true)
            .unwrap_err(),
        "Connection cancelled"
    );
    assert!(state.lock().unwrap().incoming.is_none());
}

#[test]
fn every_change_of_the_preferences_has_a_higher_number_that_is_not_saved() {
    let state = AppState::default();
    let mut inner = state.lock().unwrap();
    let old = inner.window_preferences("main");
    let mut prefs = old.clone();
    prefs.theme = "dark".into();
    let event = inner.commit_preferences(&prefs);
    assert!(event.revision > old.revision);
    // Also if the change was made to an older copy.
    let next = inner.commit_preferences(&old);
    assert!(next.revision > event.revision);
    for label in ["main", "viewer-1"] {
        assert_eq!(inner.window_preferences(label).revision, next.revision);
    }
    // What a window sends sets no number, and the file does not have it.
    let mut from_window = serde_json::to_value(&next).unwrap();
    assert_eq!(from_window["revision"], next.revision);
    from_window["revision"] = 900.into();
    let read: UiPreferencesDto = serde_json::from_value(from_window).unwrap();
    assert_eq!(inner.commit_preferences(&read).revision, next.revision + 1);
    let dir = std::env::temp_dir().join(format!("td-revision-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    crate::storage::save_prefs(&dir, &next).unwrap();
    let file = std::fs::read(dir.join("preferences.json")).unwrap();
    let file: serde_json::Value = serde_json::from_slice(&file).unwrap();
    assert!(file.get("revision").is_none_or(|n| n == 0));
    assert_eq!(crate::storage::preferences(&dir).revision, 0);
    let _ = std::fs::remove_dir_all(dir);
}
