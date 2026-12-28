//! Exercise the real pre-auth framing, Windows DPAPI store and subscription
//! replay over a duplex stream. TLS, the active console and displays are simulated.
use super::{tests::recovery, *};
use std::{fs, path::PathBuf};
use tailnet_desk_service::{
    device_digest, reconnect_client_name, DeviceAttempt, DeviceAuth, HostStore,
};
use tokio::io::{duplex, DuplexStream};

struct Fixture {
    peer: VerifiedPeer,
    pin: PathBuf,
    fingerprint: String,
    old: SessionInfoDto,
}

impl Fixture {
    fn new() -> Self {
        let peer = test_peer();
        let dir =
            std::env::temp_dir().join(format!("td-reconnect-{:032x}", rand::random::<u128>()));
        fs::create_dir(&dir).unwrap();
        let pin = storage::pin_path(&dir, &peer);
        let fingerprint = "e".repeat(64);
        storage::remember(&pin, &fingerprint, true).unwrap();
        let mut old = test_session().info;
        old.capabilities.push(EXT_REMEMBER_DEVICE.into());
        old.capabilities.push(EXT_HOST_PRIVACY_PAUSE.into());
        let mut other = old.monitors[0].clone();
        old.monitors[0].id = 1;
        other.id = 2;
        other.is_primary = false;
        other.origin_x = 16;
        old.monitors.push(other);
        old.open_monitor_ids = vec![2, 1];
        Self {
            peer,
            pin,
            fingerprint,
            old,
        }
    }

    fn grant(&self, view_only: bool, expires_at_unix: u64) {
        let mut plain = Zeroizing::new(
            serde_json::to_vec(&serde_json::json!({
                "host_key": storage::key(&self.peer.tailnet_name, &self.peer.peer_id),
                "viewer_key": storage::key(&self.peer.tailnet_name, "viewer"),
                "fingerprint": self.fingerprint,
                "view_only": view_only,
                "expires_at_unix": expires_at_unix,
                "proof": "c".repeat(64),
            }))
            .unwrap(),
        );
        let cipher = storage::protect(&mut plain, true).unwrap();
        fs::write(self.pin.with_extension("remember"), cipher.as_slice()).unwrap();
    }

    fn prepare_viewer(
        &self,
        store: HostStore,
        view_only: bool,
        now: u64,
    ) -> (DeviceAttempt, VerifiedPeer) {
        let mut viewer = test_peer();
        viewer.peer_id = "viewer".into();
        viewer.tailscale_ip = "100.65.2.4".parse().unwrap();
        viewer.verified_at_unix = now;
        let attempt = DeviceAttempt::prepare(
            store,
            &viewer,
            Some(&self.peer.peer_id),
            &self.fingerprint,
            view_only,
            now,
        )
        .unwrap();
        (attempt, viewer)
    }

    // Enroll on both sides, then discard the first host's in-memory state.
    fn restarted_host(&self, restricted: bool) -> HostStore {
        let dir = self.pin.parent().unwrap().join("host");
        let initial = HostStore::for_dir(dir.clone(), false);
        initial.set_remember_policy(true).unwrap();
        let now = now_unix().unwrap();
        let (attempt, _) = self.prepare_viewer(initial, restricted, now);
        let mut auth = DeviceAuth::new(AuthMode::HostApprovalPopup, restricted, Some(attempt));
        assert_eq!(
            auth.approve(ApprovalDecision::AllowRemember),
            AuthStatus::Accepted
        );
        let (session, offer) = auth.authenticated(now);
        let until = offer
            .unwrap()
            .accept(&session, device_digest(&"c".repeat(64)), now)
            .unwrap();
        self.grant(restricted, until);
        drop(session);
        HostStore::for_dir(dir, false)
    }

    async fn authenticate_viewer(&self, store: HostStore, host: &mut DuplexStream, revoke: bool) {
        let WireMessage::Hello {
            client_name,
            capabilities,
            ..
        } = auth_read(host).await.unwrap()
        else {
            panic!("Missing viewer hello");
        };
        let now = now_unix().unwrap();
        assert_eq!(client_name, reconnect_client_name("remote"));
        assert!(store.permits_reconnect(&client_name, now));
        let view_only = capabilities.contains(&Capability::ViewOnly);
        assert_eq!(view_only, self.old.view_only);
        let (attempt, mut viewer) = self.prepare_viewer(store.clone(), view_only, now);
        assert!(attempt.can_reconnect());
        write(
            host,
            self.hello(vec![
                AuthMode::RememberedDevice,
                AuthMode::HostApprovalPopup,
            ]),
        )
        .await
        .unwrap();
        let WireMessage::AuthRequest {
            mode, pin_or_token, ..
        } = auth_read(host).await.unwrap()
        else {
            panic!("Missing authentication");
        };
        assert_eq!(mode, AuthMode::RememberedDevice);
        if revoke {
            let grant = store.device_access(now).unwrap().devices.remove(0);
            store.revoke_remembered_device(&grant.id).unwrap();
        }
        let mut auth = DeviceAuth::new(mode, view_only, Some(attempt));
        let status = auth.verify(pin_or_token.as_deref(), now);
        let response = if revoke {
            assert_eq!(status, AuthStatus::Rejected);
            tailnet_desk_service::inbound_declined()
        } else {
            assert_eq!(status, AuthStatus::Accepted);
            let (devices, offer) = auth.authenticated_client(&client_name, now);
            viewer.dns_name.make_ascii_uppercase();
            assert!(offer.is_none() && devices.permits_resume_for(&viewer, now));
            assert_eq!(devices.view_only(), self.old.view_only);
            accepted_session("new-worker")
        };
        write(host, response).await.unwrap();
    }

    fn hello(&self, auth_modes: Vec<AuthMode>) -> WireMessage {
        let (extensions, extra_extensions) = split_extensions(&self.old.capabilities);
        let mut monitors = self.old.monitors.clone();
        for monitor in &mut monitors {
            monitor.id += 10;
        }
        WireMessage::HelloAck {
            protocol_version: PROTOCOL_VERSION,
            host_name: "host".into(),
            host_fingerprint_sha256: self.fingerprint.clone(),
            auth_modes,
            totp_required_with_pin: false,
            one_time_code_active: false,
            monitors,
            active_desktop: DesktopKind::Default,
            extensions,
            extra_extensions,
        }
    }

    async fn exchange(
        &self,
        recovery: &mut Recovery<'_>,
        viewer: &mut DuplexStream,
        local_id: &str,
    ) -> R<SessionInfoDto> {
        recovery
            .exchange(
                viewer,
                &self.old,
                &self.peer,
                &self.pin,
                &self.fingerprint,
                || async { Ok((self.peer.clone(), Some(local_id.into()))) },
            )
            .await
            .map(|(fresh, _)| fresh)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.pin.with_extension("remember"));
        let _ = fs::remove_file(&self.pin);
        let _ = fs::remove_dir_all(self.pin.parent().unwrap().join("host"));
        let _ = fs::remove_dir(self.pin.parent().unwrap());
    }
}

fn accepted_session(id: &str) -> WireMessage {
    WireMessage::AuthResponse {
        status: AuthStatus::Accepted,
        session_id: Some(id.into()),
        retry_after_secs: None,
        resume_token: Some("t".repeat(43)),
        remember_until_unix: None,
        reason: None,
    }
}

async fn next(host: &mut DuplexStream) -> WireMessage {
    let bytes = packet(host, MAX_FRAME_PAYLOAD_BYTES).await.unwrap();
    decode_wire_message(&bytes).unwrap().0
}

#[tokio::test]
async fn restart_uses_dpapi_grant_rotates_session_and_restores_prior_displays_without_elevation() {
    for (was_view_only, restricted) in [(false, false), (true, false), (true, true)] {
        let mut f = Fixture::new();
        f.old.view_only = was_view_only;
        let store = f.restarted_host(restricted);
        let mut recovery = recovery();
        let (mut host, mut viewer) = duplex(16_384);
        let (fresh, ()) = timeout(AUTH_BUDGET, async {
            tokio::join!(
                f.exchange(&mut recovery, &mut viewer, "viewer"),
                f.authenticate_viewer(store, &mut host, false)
            )
        })
        .await
        .unwrap();
        let fresh = fresh.unwrap();
        assert_eq!(fresh.view_only, was_view_only);
        assert_eq!(fresh.session_id, f.old.session_id);
        assert_eq!(recovery.remote_id, "new-worker");
        assert_eq!(recovery.view_only_limit, was_view_only);
        assert_eq!(recovery.ticket.as_deref().unwrap(), &"t".repeat(43));
        write(
            &mut host,
            WireMessage::ActiveMonitors {
                monitor_ids: vec![12, 11],
                cause: MonitorChangeCause::Applied,
                code: None,
            },
        )
        .await
        .unwrap();
        let display = restore_display(&mut viewer, &f.old, fresh, &f.old.open_monitor_ids)
            .await
            .unwrap();
        assert_eq!(display.restored, [(2, 12), (1, 11)]);
        assert_eq!(display.ids, [12, 11]);
        assert!(matches!(
            next(&mut host).await,
            WireMessage::SessionControl(ControlCommand::SetQuality { .. })
        ));
        assert!(
            matches!(next(&mut host).await, WireMessage::SessionControl(ControlCommand::SetActiveMonitors { monitor_ids }) if monitor_ids == [12, 11])
        );
        assert_eq!(
            next(&mut host).await,
            WireMessage::SessionControl(ControlCommand::RequestKeyframe)
        );

        // A second interruption must use the rotated ticket and the new host ID.
        write(
            &mut host,
            f.hello(vec![AuthMode::RememberedDevice, AuthMode::SessionResume]),
        )
        .await
        .unwrap();
        write(&mut host, accepted_session("new-worker"))
            .await
            .unwrap();
        f.exchange(&mut recovery, &mut viewer, "viewer")
            .await
            .unwrap();
        assert!(
            matches!(auth_read(&mut host).await.unwrap(), WireMessage::Hello { client_name, .. }
            if client_name == reconnect_client_name("new-worker"))
        );
        assert!(
            matches!(auth_read(&mut host).await.unwrap(), WireMessage::AuthRequest {
            mode: AuthMode::SessionResume, pin_or_token: Some(token), ..
        } if token == "t".repeat(43))
        );
    }
}

#[tokio::test]
async fn revocation_after_restart_hello_rejects_the_real_grant_and_stops_recovery() {
    let f = Fixture::new();
    let store = f.restarted_host(false);
    let mut recovery = recovery();
    let (mut host, mut viewer) = duplex(16_384);
    let (reply, ()) = timeout(AUTH_BUDGET, async {
        tokio::join!(
            f.exchange(&mut recovery, &mut viewer, "viewer"),
            f.authenticate_viewer(store, &mut host, true)
        )
    })
    .await
    .unwrap();
    let error = reply.err().unwrap();
    assert_eq!(error, "Connection declined");
    assert!(!transient(&error));
    assert!(recovery.ticket.is_none());
}

#[tokio::test]
async fn winlogon_approval_or_paused_host_requests_manual_auth_without_sending_a_secret() {
    let mut f = Fixture::new();
    f.grant(false, now_unix().unwrap() + 3600);
    for (mode, desktop, paused, hint) in [
        (
            AuthMode::UnattendedPin,
            DesktopKind::Default,
            false,
            "auth.pinRequired",
        ),
        (
            AuthMode::UnattendedPin,
            DesktopKind::Winlogon,
            false,
            "auth.pinRequired",
        ),
        (
            AuthMode::HostApprovalPopup,
            DesktopKind::Default,
            false,
            "reconnect.hostBack",
        ),
        (
            AuthMode::RememberedDevice,
            DesktopKind::Default,
            true,
            "reconnect.hostBack",
        ),
    ] {
        f.old.privacy_paused = paused;
        let (mut host, mut viewer) = duplex(8192);
        let mut ack = f.hello(vec![mode]);
        if let WireMessage::HelloAck { active_desktop, .. } = &mut ack {
            *active_desktop = desktop;
        }
        write(&mut host, ack).await.unwrap();
        let err = f
            .exchange(&mut recovery(), &mut viewer, "viewer")
            .await
            .err()
            .unwrap();
        assert_eq!(disconnect_hint(&err), Some(hint));
        assert!(!transient(&err));
        drop(viewer);
        assert!(matches!(
            auth_read(&mut host).await.unwrap(),
            WireMessage::Hello { .. }
        ));
        assert_eq!(host.read(&mut [0]).await.unwrap(), 0);
    }
}

#[tokio::test]
async fn grant_expiry_scope_peer_fingerprint_and_security_extension_mismatches_fail_closed() {
    for case in [
        "missing",
        "expired",
        "view-only grant",
        "local ID",
        "pin",
        "hello",
        "extensions",
        "declined",
    ] {
        let f = Fixture::new();
        let (mut host, mut viewer) = duplex(8192);
        let mut ack = f.hello(vec![AuthMode::RememberedDevice]);
        let now = now_unix().unwrap();
        if case != "missing" {
            f.grant(
                case == "view-only grant",
                if case == "expired" { now } else { now + 3600 },
            );
        }
        if case == "pin" {
            fs::write(&f.pin, "f".repeat(64)).unwrap();
        }
        if let WireMessage::HelloAck {
            host_fingerprint_sha256,
            extra_extensions,
            ..
        } = &mut ack
        {
            if case == "hello" {
                *host_fingerprint_sha256 = "b".repeat(64);
            }
            if case == "extensions" {
                extra_extensions.pop();
            }
        }
        if case == "declined" {
            ack = WireMessage::Error {
                code: ErrorCode::PeerRejected,
                message: HOST_RESTARTING.into(),
            };
        }
        write(&mut host, ack).await.unwrap();
        let local = if case == "local ID" {
            "other"
        } else {
            "viewer"
        };
        let err = timeout(
            Duration::from_secs(2),
            f.exchange(&mut recovery(), &mut viewer, local),
        )
        .await
        .unwrap()
        .err()
        .unwrap();
        assert!(!transient(&err), "{case}");
        drop(viewer);
        assert!(matches!(
            auth_read(&mut host).await.unwrap(),
            WireMessage::Hello { .. }
        ));
        assert_eq!(host.read(&mut [0]).await.unwrap(), 0, "{case}");
    }
    let original = test_peer();
    let mut recased = original.clone();
    recased.dns_name.make_ascii_uppercase();
    verify_binding(&original, &recased).unwrap();
    for field in 0..5 {
        let mut changed = original.clone();
        match field {
            0 => changed.peer_id.push('x'),
            1 => changed.tailnet_name.push('x'),
            2 => changed.tailscale_ip = "100.64.0.42".parse().unwrap(),
            3 => changed.dns_name = "pc.other.ts.net".into(),
            _ => changed.ttl_secs = 0,
        }
        assert_eq!(
            verify_binding(&original, &changed).unwrap_err(),
            "Peer identity changed"
        );
    }
}

#[tokio::test]
async fn revoked_tags_after_hello_stop_both_credential_paths_without_spending_a_ticket() {
    let mut f = Fixture::new();
    f.peer.dns_name = "pc.office.ts.net".into();
    f.peer.tags = vec!["tag:ops".into()];
    f.grant(false, now_unix().unwrap() + 3600);
    let policy = PeerTagPolicy {
        network: f.peer.tailnet_name.clone(),
        dns_suffix: f.peer.tag_dns_suffix().into(),
        tags: f.peer.tags.clone(),
        blocked_tags: vec!["tag:guest".into()],
        ..Default::default()
    };
    crate::device_access::check_peer_tags(&policy, &f.peer, now_unix().unwrap()).unwrap();
    for (mode, block_only) in [AuthMode::SessionResume, AuthMode::RememberedDevice]
        .into_iter()
        .flat_map(|mode| [(mode, false), (mode, true)])
    {
        let mut recovery = recovery();
        let (mut host, mut viewer) = duplex(8192);
        write(&mut host, f.hello(vec![mode])).await.unwrap();
        host.shutdown().await.unwrap();
        let mut current = f.peer.clone();
        let mut policy = policy.clone();
        if block_only {
            policy.inactive_tags.clone_from(&policy.tags);
            current.invalidate_tags();
        } else {
            current.tags.clear();
        }
        let denied = recovery
            .exchange(
                &mut viewer,
                &f.old,
                &f.peer,
                &f.pin,
                &f.fingerprint,
                || async {
                    crate::device_access::check_peer_tags(&policy, &current, now_unix()?)?;
                    Ok((current, Some("viewer".into())))
                },
            )
            .await
            .err()
            .unwrap();
        assert!(!recovery.can_retry(&denied));
        assert_eq!(**recovery.ticket.as_ref().unwrap(), "o".repeat(43));
        drop(viewer);
        assert!(matches!(
            auth_read(&mut host).await.unwrap(),
            WireMessage::Hello { .. }
        ));
        assert_eq!(host.read(&mut [0]).await.unwrap(), 0);
    }
}

#[tokio::test]
async fn rejected_resume_does_not_try_device_proof_and_rejected_proof_never_retries() {
    let f = Fixture::new();
    f.grant(false, now_unix().unwrap() + 3600);
    for resume in [false, true] {
        let (mut host, mut viewer) = duplex(8192);
        let mut recovery = recovery();
        let mut modes = vec![AuthMode::RememberedDevice];
        if resume {
            modes.push(AuthMode::SessionResume);
        }
        write(&mut host, f.hello(modes)).await.unwrap();
        write(
            &mut host,
            WireMessage::AuthResponse {
                status: AuthStatus::Rejected,
                session_id: None,
                retry_after_secs: None,
                resume_token: None,
                remember_until_unix: None,
                reason: Some("Connection closed".into()),
            },
        )
        .await
        .unwrap();
        let err = f
            .exchange(&mut recovery, &mut viewer, "viewer")
            .await
            .err()
            .unwrap();
        assert_eq!(err, "Connection declined");
        assert!(recovery.ticket.is_none());
        assert!(!recovery.can_retry(&err));
        drop(viewer);
        assert!(matches!(
            auth_read(&mut host).await.unwrap(),
            WireMessage::Hello { .. }
        ));
        let expected = if resume {
            AuthMode::SessionResume
        } else {
            AuthMode::RememberedDevice
        };
        assert!(
            matches!(auth_read(&mut host).await.unwrap(), WireMessage::AuthRequest { mode, .. } if mode == expected)
        );
        assert_eq!(host.read(&mut [0]).await.unwrap(), 0);
    }
}
