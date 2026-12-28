use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use tailnet_desk_protocol::{ServiceIpcRequest as Request, ServiceIpcResponse as Response};
use windows::{
    core::PWSTR,
    Win32::{
        Foundation::{LocalFree, HLOCAL},
        Security::Authorization::ConvertSidToStringSidW,
    },
};

#[test]
fn sid_syntax_and_injection() {
    assert!(validate_sid("S-1-5-21-123-456-4294967295-1001").is_ok());
    assert!(validate_sid("S-1-12-1-0-456-4294967295-1001").is_ok());
    for bad in [
        "S-1-12-2-1-2-3-4",
        "S-1-12-1-1-2-3",
        "S-1-12-1-1-2-3-4-5",
        "S-1-12-1-1-2-3-01",
        "S-1-12-1-1-2-3-4294967296",
        "S-1-12-1-1-2-3-4)(A;;GA;;;WD",
        "WD",
        "AU",
        "S-1-5-18",
        "S-1-5-21-1-2-3",
        "S-1-5-21-1-2-3-4-5",
        "S-1-5-21-1-2-3-4294967296",
        "S-1-5-21-1-2-3-+1",
        "S-1-5-21-1-2-3-01",
        "S-1-5-21-1-2-3-4\0",
        "S-1-5-21-1-2-3-4)(A;;GA;;;WD",
        " S-1-5-21-1-2-3-4",
    ] {
        assert!(matches!(
            validate_sid(bad),
            Err(ServiceError::InvalidSid(_))
        ));
        assert!(build_pipe_sddl(&PipeSecurityConfig {
            allowed_user_sid: Some(bad.to_owned()),
            ..Default::default()
        })
        .is_err());
    }
}

#[test]
fn protected_dacl() {
    let mut cfg = PipeSecurityConfig::default();
    assert_eq!(
        build_pipe_sddl(&cfg).unwrap(),
        "D:P(A;;GA;;;SY)(A;;GA;;;BA)"
    );
    cfg.allow_system = false;
    cfg.allow_administrators = false;
    assert!(build_pipe_sddl(&cfg).is_err());
    cfg.allowed_user_sid = Some("S-1-5-21-1-2-3-4".into());
    let sddl = build_pipe_sddl(&cfg).unwrap();
    assert!(sddl.starts_with("D:P"));
    let ace = sddl
        .strip_prefix("D:P(")
        .unwrap()
        .strip_suffix(')')
        .unwrap();
    let mask = u32::from_str_radix(
        ace.split(';').nth(2).unwrap().strip_prefix("0x").unwrap(),
        16,
    )
    .unwrap();
    assert_eq!(mask, 0x12019b);
    assert_eq!(mask & 4, 0);
    for alias in ["WD", "AU", "IU", "SY", "BA", "GW", "GA"] {
        assert!(!sddl.contains(alias));
    }
}

#[test]
fn status_and_non_destructive_ops() {
    let snapshot = collect_local_service_snapshot();
    assert_eq!(snapshot.pipe_name, PIPE_NAME);
    assert_eq!(snapshot.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(snapshot.build_sha.as_deref(), Some(BUILD_SHA));
    assert!(!BUILD_SHA.is_empty());
    let expected_uac = check_uac_control_policy();
    assert!(matches!(
        ServiceIpcServer::handle_request(Request::GetStatus),
        Response::Status {
            allow_uac_control,
            ..
        } if allow_uac_control == expected_uac
    ));
    assert!(matches!(
        ServiceIpcServer::handle_request(Request::QueryDesktop),
        Response::DesktopState { .. }
    ));
    assert!(matches!(
        ServiceIpcServer::handle_request(Request::SendSas {
            session_id: Some(u32::MAX)
        }),
        Response::Error { .. }
    ));
    for ip in [
        "100.100.100.100",
        "127.0.0.1",
        "100.64.0.1 & dir",
        "::",
        "0.0.0.0",
    ] {
        assert!(matches!(
            ServiceIpcServer::handle_request(Request::ConfigureFirewall {
                port: 41730,
                interface_ip: ip.into(),
                enable: true
            }),
            Response::Error { .. }
        ));
    }
}

#[test]
fn remote_or_invalid_pipe_rejected() {
    for name in [
        r"\\server\pipe\test",
        r"\\.\pipe\",
        r"\\.\pipe\test\file",
        "test",
        "C:\\test",
    ] {
        assert!(ServiceIpcServer::new(name, Default::default()).is_err());
        assert!(ServiceIpcClient::new(name)
            .request(&Request::GetStatus)
            .is_err());
    }
}

#[test]
fn a_change_is_only_stored_while_its_caller_waits() {
    use super::{caller, settings_access::void_without_caller};
    let name = format!(r"\\.\pipe\TailnetDeskTest-asker-{}", std::process::id());
    let server = super::worker_ipc::create_worker_pipe(&name, "D:P(A;;GA;;;OW)").unwrap();
    let client = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&name)
        .unwrap();
    assert!(caller::client_waits(&server));
    let dir = std::env::temp_dir().join(format!("tnd-svc-asker-{:016x}", rand::random::<u64>()));
    let store = super::store::HostStore::for_dir(dir.clone(), false);
    let save = |enabled| {
        store.save_config(&super::store::HostConfig {
            enabled,
            ..Default::default()
        })
    };
    let stored = || store.load_config().unwrap().enabled;

    let pipe = server.try_clone().unwrap();
    caller::while_asked(
        move || caller::client_waits(&pipe),
        || {
            save(true).unwrap();
            // It gives up. What has begun can still be taken back.
            drop(client);
            assert!(!caller::client_waits(&server));
            save(false).unwrap();
            save(true).unwrap();
            // It has waited for its turn since, so nothing of it is made.
            caller::turn_came();
            assert!(save(false).is_err());
            assert!(stored());
        },
    );
    save(false).unwrap();
    assert!(!stored(), "the service itself asks nobody");

    // It gives up while the new file is prepared. Then the old one stays.
    let folder = dir.clone();
    let prepared = move || {
        std::fs::read_dir(&folder)
            .unwrap()
            .any(|file| file.unwrap().path().extension().is_some_and(|e| e == "tmp"))
    };
    caller::while_asked(move || !prepared(), || assert!(save(true).is_err()));
    assert!(!stored());
    // The new file cannot be removed at the first try.
    let new_file = |dir: &std::path::Path| {
        let mut files = std::fs::read_dir(dir).unwrap().map(|f| f.unwrap().path());
        files.find(|f| f.extension().is_some_and(|e| e == "tmp"))
    };
    let folder = dir.clone();
    let gives_up = move || {
        let Some(file) = new_file(&folder) else {
            return true;
        };
        let read_only = move |on| {
            let mut access = std::fs::metadata(&file).unwrap().permissions();
            access.set_readonly(on);
            std::fs::set_permissions(&file, access).unwrap();
        };
        read_only(true);
        super::store::refused::then(move || read_only(false));
        false
    };
    caller::while_asked(gives_up, || assert!(save(true).is_err()));
    assert!(!stored());
    assert!(!super::store::refused::is_waiting(), "it was never refused");
    // Windows shows a deleted file for as long as a virus scan has it open.
    let begun = std::time::Instant::now();
    while std::fs::read_dir(&dir)
        .unwrap()
        .any(|file| file.unwrap().path().extension().is_some_and(|e| e == "tmp"))
    {
        assert!(begun.elapsed() < std::time::Duration::from_secs(10));
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    let on = |enabled| Request::SetHostEnabled {
        enabled,
        initial_options: None,
        state: None,
    };
    assert!(void_without_caller(&on(true)));
    assert!(!void_without_caller(&on(false)));
    assert!(void_without_caller(&Request::SetRememberPolicy {
        enabled: true
    }));
    assert!(!void_without_caller(&Request::SetRememberPolicy {
        enabled: false
    }));
    let pin = |enabled| Request::SetUnattendedPin {
        enabled,
        pin: enabled.then(|| "849271".into()),
    };
    assert!(void_without_caller(&pin(true)));
    // That can lower the protection of the settings too, which only the store knows.
    assert!(void_without_caller(&pin(false)));
    use tailnet_desk_protocol::UnattendedAuthMode::{PinAndTotp, PinOnly, TotpOnly};
    for (mode, void) in [(PinOnly, true), (TotpOnly, true), (PinAndTotp, false)] {
        let req = Request::SetUnattendedAuthMode { mode };
        assert_eq!(void_without_caller(&req), void);
    }
    let privacy = |paused| Request::SetHostPrivacyPaused {
        paused,
        session_id: None,
        pause: None,
    };
    assert!(void_without_caller(&privacy(false)));
    assert!(!void_without_caller(&privacy(true)));
    assert!(void_without_caller(&Request::RecoverSettingsProtection {
        clear_credentials: true
    }));
    assert!(!void_without_caller(&Request::UnlockSettings {
        pin: None,
        otp: None,
        pause: None,
    }));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn local_pipe_exchange_and_first_instance() {
    let sid = super::desktop::with_token_user(|user| {
        let mut ptr = PWSTR::null();
        // SAFETY: The token storage is live. The returned string is copied
        // before releasing its LocalAlloc allocation.
        unsafe {
            ConvertSidToStringSidW(user.User.Sid, &mut ptr).unwrap();
            let sid = ptr.to_string();
            let _ = LocalFree(HLOCAL(ptr.0.cast()));
            sid.unwrap()
        }
    })
    .unwrap();
    let cfg = PipeSecurityConfig {
        allowed_user_sid: validate_sid(&sid).ok().map(|_| sid),
        ..Default::default()
    };
    let name = format!(r"\\.\pipe\TailnetDeskTest-{}", std::process::id());
    for (i, req) in [
        Request::GetStatus,
        Request::QueryDesktop,
        Request::GetHostSnapshot,
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("{name}-{i}");
        let server = ServiceIpcServer::new(&name, cfg.clone()).unwrap();
        assert_eq!(server.sddl(), build_pipe_sddl(&cfg).unwrap());
        assert!(matches!(
            ServiceIpcServer::new(&name, cfg.clone()),
            Err(ServiceError::PipeSquatted)
        ));
        let stop = AtomicBool::new(false);
        let client = ServiceIpcClient::new(name);
        let response = std::thread::scope(|scope| {
            let thread = scope.spawn(|| server.serve_test_connection(&stop));
            let response = client.request(&req);
            thread.join().unwrap().unwrap();
            response.unwrap()
        });
        let expected_uac = check_uac_control_policy();
        let valid = match (req, &response) {
            (Request::GetStatus, Response::Status { .. })
            | (Request::QueryDesktop, Response::DesktopState { .. }) => true,
            (
                Request::GetHostSnapshot,
                Response::HostSnapshot {
                    enabled: false,
                    bind_ip: None,
                    port: tailnet_desk_protocol::DEFAULT_PORT,
                    unattended_pin_configured: false,
                    host_fingerprint_sha256: None,
                    allow_uac_control,
                    active_session: None,
                    auto_lock_on_disconnect: false,
                    host_disarm_at_unix: None,
                    allow_ghost_pointer: true,
                    totp_status: None,
                    one_time_code_count: 0,
                    ..
                },
            ) => *allow_uac_control == expected_uac,
            _ => false,
        };
        assert!(valid, "{response:?}");
    }
}

#[test]
fn identity_and_privilege_matrix() {
    use tailnet_desk_protocol::UnattendedAuthMode::TotpOnly;
    let user = "S-1-5-21-11-22-33-44";
    let cfg = PipeSecurityConfig {
        allowed_user_sid: Some(user.into()),
        ..Default::default()
    };
    let host_requests = [
        Request::SetAutoLockOnDisconnect { enabled: true },
        Request::SetHostDisarmAt {
            disarm_at_unix: None,
        },
        Request::SetAllowGhostPointer { enabled: false },
        Request::SetPeerViewOnly {
            network: "home.ts.net".into(),
            peer_id: "node-1".into(),
            peer_name: "Office".into(),
            peer_ip: "100.64.0.1".into(),
            view_only_only: true,
        },
        Request::GetSecurityLog,
        Request::ClearSecurityLog {
            actor_label: "SYSTEM".into(),
        },
        Request::GetDiagSummary,
        Request::GetTotpStatus,
        Request::StartTotpSetup {
            host_label: "Office".into(),
        },
        Request::ConfirmTotpSetup {
            secret_base32: String::new(),
            code: String::new(),
            mode: TotpOnly,
        },
        Request::SetUnattendedAuthMode { mode: TotpOnly },
        Request::DisableTotp,
        Request::IssueOneTimeCode {
            ttl_secs: 1800,
            view_only: true,
        },
        Request::ListOneTimeCodes,
        Request::RevokeOneTimeCode { id: "test".into() },
    ];
    for request in &host_requests {
        assert!(matches!(
            ServiceIpcServer::handle_request(request.clone()),
            Response::Error {
                code: tailnet_desk_protocol::ErrorCode::Unauthorized,
                ..
            }
        ));
    }
    for (sid, session, admin, read, sas, firewall) in [
        (user, 1, false, true, false, false),
        (user, 2, false, false, false, false),
        ("other", 1, false, false, false, false),
        ("admin", 1, true, true, true, true),
        ("admin", 2, true, false, false, false),
        ("S-1-5-18", 0, false, true, true, true),
    ] {
        let who = caller::Caller {
            sid: sid.into(),
            session,
            admin,
        };
        assert_eq!(who.authorize(&cfg, 1, &Request::GetStatus).is_ok(), read);
        assert_eq!(who.authorize(&cfg, 1, &Request::QueryDesktop).is_ok(), read);
        let expected = who.authorize(&cfg, 1, &Request::GetHostSnapshot).ok();
        assert_eq!(expected.is_some(), read);
        for request in &host_requests {
            assert!(
                who.authorize(&cfg, 1, request).ok() == expected,
                "{request:?}"
            );
        }
        assert_eq!(
            who.authorize(&cfg, 1, &Request::SendSas { session_id: None })
                .is_ok(),
            sas
        );
        assert_eq!(
            who.authorize(
                &cfg,
                1,
                &Request::ConfigureFirewall {
                    port: 41730,
                    interface_ip: "100.64.0.1".into(),
                    enable: true
                }
            )
            .is_ok(),
            firewall
        );
    }
}

#[test]
fn system_permission_is_independent_of_admin_membership() {
    let system = caller::Caller {
        sid: "S-1-5-18".into(),
        session: 0,
        admin: false,
    };
    let mut cfg = PipeSecurityConfig {
        allow_administrators: false,
        ..Default::default()
    };
    for req in [
        Request::ConfigureFirewall {
            port: 41730,
            interface_ip: "100.64.0.1".into(),
            enable: true,
        },
        Request::SendSas { session_id: None },
        Request::ClearSecurityLog {
            actor_label: "SYSTEM".into(),
        },
        Request::SetUnattendedPin {
            enabled: false,
            pin: None,
        },
    ] {
        assert!(matches!(
            system.authorize(&cfg, 1, &req),
            Ok(store::SettingsScope::Admin)
        ));
        cfg.allow_system = false;
        assert!(system.authorize(&cfg, 1, &req).is_err());
        cfg.allow_system = true;
    }
}

#[test]
fn firewall_requires_elevated_admin_or_system() {
    use tailnet_desk_protocol::ErrorCode;
    let mut who = caller::Caller {
        sid: "S-1-5-21-11-22-33-44".into(),
        session: 1,
        admin: false,
    };
    let cfg = PipeSecurityConfig {
        allowed_user_sid: Some(who.sid.clone()),
        ..Default::default()
    };
    let request = |port, ip: &str, enable| Request::ConfigureFirewall {
        port,
        interface_ip: ip.into(),
        enable,
    };
    let denied = |response| {
        assert!(matches!(
            response,
            Response::Error {
                code: ErrorCode::Unauthorized,
                ..
            }
        ))
    };
    for enable in [true, false] {
        let req = request(41730, "100.64.0.1", enable);
        assert!(who.authorize(&cfg, 1, &req).is_err());
        who.admin = true;
        assert!(matches!(
            who.authorize(&cfg, 1, &req),
            Ok(store::SettingsScope::Admin)
        ));
        who.admin = false;
        assert!(who.authorize(&cfg, 2, &req).is_err());
        denied(ServiceIpcServer::handle_request(req));
        let wrong = request(41731, "100.64.0.1", enable);
        assert!(who.authorize(&cfg, 1, &wrong).is_err());
        denied(requests::authorized(&wrong));
        for ip in ["127.0.0.1", "100.100.100.100", "::1", "not an IP"] {
            denied(requests::authorized(&request(41730, ip, enable)));
        }
    }
    for inactive in [0, u32::MAX] {
        who.session = inactive;
        assert!(who
            .authorize(&cfg, inactive, &request(41730, "100.64.0.1", true))
            .is_err());
    }
}

#[test]
fn cancel_pending_accept() {
    let mut server = ServiceIpcServer::new(
        format!(r"\\.\pipe\TailnetDeskStop-{}", std::process::id()),
        Default::default(),
    )
    .unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| server.serve_until(&stop));
        std::thread::sleep(std::time::Duration::from_millis(60));
        stop.store(true, Ordering::Release);
        worker.join().unwrap().unwrap();
    });
}
#[test]
fn observer_requires_a_valid_launch_identifier() {
    for id in ["", "xyz", "0000000000000000000000000000000!"] {
        assert!(matches!(
            run_desktop_observer(id),
            Err(ServiceError::AccessDenied(_))
        ));
    }
}

#[test]
fn missing_identity_never_dispatches_mutations() {
    for req in [
        Request::SendSas { session_id: None },
        Request::ConfigureFirewall {
            port: 41730,
            interface_ip: "100.64.0.2".into(),
            enable: true,
        },
    ] {
        assert!(matches!(
            ServiceIpcServer::handle_request(req),
            Response::Error {
                code: tailnet_desk_protocol::ErrorCode::Unauthorized,
                ..
            }
        ));
    }
}

#[test]
fn active_console_user_may_control_host_rpcs_but_never_sas_or_unauthenticated() {
    use tailnet_desk_protocol::ErrorCode;
    let user = caller::Caller {
        sid: "S-1-5-21-11-22-33-44".into(),
        session: 1,
        admin: false,
    };
    let wrong_session = caller::Caller {
        sid: user.sid.clone(),
        session: 2,
        admin: false,
    };
    let other_user = caller::Caller {
        sid: "S-1-5-21-11-22-33-99".into(),
        session: 1,
        admin: false,
    };
    let cfg = PipeSecurityConfig {
        allowed_user_sid: Some(user.sid.clone()),
        ..Default::default()
    };
    let denied = |response| {
        matches!(
            response,
            Response::Error {
                code: ErrorCode::Unauthorized,
                ..
            }
        )
    };
    assert!(denied(ServiceIpcServer::handle_request(
        Request::GetHostSnapshot
    )));
    // SendSas remains strictly admin/SYSTEM only.
    assert!(user
        .authorize(&cfg, 1, &Request::SendSas { session_id: None })
        .is_err());

    let dir = std::env::temp_dir().join(format!("tnd-svc-dispatch-{:016x}", rand::random::<u64>()));
    let manager = HostManager::new(HostStore::for_dir(dir.clone(), false));

    for operation in [
        Request::GetHostSnapshot,
        Request::SetHostEnabled {
            enabled: true,
            initial_options: None,
            state: None,
        },
        Request::SetUnattendedPin {
            enabled: true,
            pin: Some("849271".into()),
        },
        Request::SetUnattendedPin {
            enabled: false,
            pin: None,
        },
        Request::SetRememberPolicy { enabled: true },
        Request::RevokeRememberedDevice {
            id: "test-only".into(),
        },
        Request::SetPeerInboundPolicy {
            network: "home.ts.net".into(),
            peer_id: "peer-1".into(),
            peer_name: "OFFICE-PC".into(),
            peer_ip: "100.64.0.10".into(),
            policy: tailnet_desk_protocol::PeerInboundPolicy::AlwaysApprove,
        },
        Request::SetPeerInboundPolicy {
            network: "home.ts.net".into(),
            peer_id: "peer-1".into(),
            peer_name: String::new(),
            peer_ip: String::new(),
            policy: tailnet_desk_protocol::PeerInboundPolicy::Default,
        },
        Request::SetDefaultInboundPolicy {
            policy: tailnet_desk_protocol::DefaultInboundPolicy::AllowlistOnly,
        },
        Request::SetPeerTagPolicy {
            policy: Default::default(),
        },
        Request::RespondApproval {
            request_id: "test-only".into(),
            allow: true,
            remember: true,
        },
        Request::DisconnectHostSession { session_id: None },
        Request::SetHostPrivacyPaused {
            paused: true,
            session_id: None,
            pause: None,
        },
        Request::SetHostOptions {
            options: Default::default(),
            was: None,
            state: None,
        },
    ] {
        // Active console user is authorized for host control RPCs.
        let scope = user.authorize(&cfg, 1, &operation).unwrap();
        assert!(matches!(scope, store::SettingsScope::Console(_)));
        assert!(Some(scope) == store::SettingsScope::console(&user.sid));
        // Other session, inactive console, or other user is always denied.
        assert!(wrong_session.authorize(&cfg, 1, &operation).is_err());
        assert!(user.authorize(&cfg, 0, &operation).is_err());
        assert!(user.authorize(&cfg, u32::MAX, &operation).is_err());
        assert!(other_user.authorize(&cfg, 1, &operation).is_err());
        // Dispatch succeeds cleanly when backed by a HostManager.
        let dispatched = requests::dispatch_with_manager(&operation, Some(&manager)).unwrap();
        assert!(!denied(dispatched));
        // Unauthenticated public handler always denies host RPCs.
        assert!(denied(ServiceIpcServer::handle_request(operation)));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ipc_debug_hides_pin_and_nested_session_identifier() {
    let sentinel = "private-test-value";
    let request = Request::SetUnattendedPin {
        enabled: true,
        pin: Some(sentinel.into()),
    };
    let mut response = requests::authorized(&Request::GetHostSnapshot);
    let Response::HostSnapshot { active_session, .. } = &mut response else {
        panic!("missing host snapshot");
    };
    *active_session = Some(tailnet_desk_protocol::ServiceHostSession {
        session_id: sentinel.into(),
        peer_id: "peer".into(),
        peer_name: "test".into(),
        peer_ip: "100.64.0.2".into(),
        state: "connected".into(),
        view_only: true,
        active_desktop: DesktopKind::Winlogon,
        uac_control_active: false,
        privacy_paused: false,
        pause: None,
        host_curtain_active: false,
        origin_auth_mode: None,
        otp_verified: false,
    });
    for output in [format!("{request:?}"), format!("{response:#?}")] {
        assert!(output.contains("[REDACTED]"));
        assert!(!output.contains(sentinel));
    }
}

#[test]
fn service_security_settings_persist_independently_and_clear_requires_authorization() {
    let dir = std::env::temp_dir().join(format!("tnd-security-ipc-{:016x}", rand::random::<u64>()));
    let store = HostStore::for_dir(dir.clone(), false);
    let manager = HostManager::new(store.clone());
    let dispatch = |req| requests::dispatch_with_manager(&req, Some(&manager)).unwrap();
    let deadline = now_unix() + 3600;
    let peer = |view_only_only| Request::SetPeerViewOnly {
        network: "home.ts.net".into(),
        peer_id: "node-42".into(),
        peer_name: "Office PC".into(),
        peer_ip: "100.64.0.42".into(),
        view_only_only,
    };
    for req in [
        Request::SetAutoLockOnDisconnect { enabled: true },
        Request::SetHostDisarmAt {
            disarm_at_unix: Some(deadline),
        },
        Request::SetAllowGhostPointer { enabled: false },
        peer(true),
    ] {
        assert!(matches!(
            dispatch(req),
            Response::HostSnapshot { enabled: false, .. }
        ));
    }
    let reloaded = HostManager::new(store.clone());
    assert!(matches!(
        reloaded.get_host_snapshot(),
        Response::HostSnapshot {
            enabled: false,
            auto_lock_on_disconnect: true,
            allow_ghost_pointer: false,
            host_disarm_at_unix: Some(at),
            totp_status: Some(status),
            one_time_code_count: 0,
            device_access: Some(access),
            ..
        } if at == deadline && !status.configured && access.peer_rules.len() == 1
            && access.peer_rules[0].view_only_only
    ));
    assert!(matches!(dispatch(peer(false)), Response::HostSnapshot {
        device_access: Some(access), ..
    } if access.peer_rules.is_empty()));
    assert!(matches!(
        dispatch(Request::GetDiagSummary),
        Response::DiagSummaryResponse { .. }
    ));
    assert!(
        matches!(dispatch(Request::GetSecurityLog), Response::SecurityLog { entries }
        if entries.iter().filter(|e| e.event == "peerViewOnlyChanged").count() == 2)
    );
    let clear = Request::ClearSecurityLog {
        actor_label: "operator".into(),
    };
    assert!(matches!(
        ServiceIpcServer::handle_request(clear.clone()),
        Response::Error {
            code: tailnet_desk_protocol::ErrorCode::Unauthorized,
            ..
        }
    ));
    assert!(matches!(dispatch(clear), Response::SecurityLog { entries }
        if entries.len() == 1 && entries[0].event == "cleared" && entries[0].peer_name == "operator"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn peer_tag_policy_ipc_reports_inactive_entries_but_never_a_stale_or_unreadable_list() {
    let dir = std::env::temp_dir().join(format!("tnd-tag-ipc-{:016x}", rand::random::<u64>()));
    let store = HostStore::for_dir(dir.clone(), false);
    let mut policy = tailnet_desk_protocol::PeerTagPolicy {
        network: "office".into(),
        dns_suffix: "office.ts.net".into(),
        tags: vec!["tag:staff".into()],
        blocked_tags: vec!["tag:guest".into()],
        inactive_tags: vec!["tag:staff".into()],
        ..Default::default()
    };
    store.change_peer_tag_policy(&policy).unwrap();
    let manager = HostManager::new(store);
    let snapshot = || {
        let reply = manager.answer(&Request::GetHostSnapshot);
        let bytes = tailnet_desk_protocol::encode_ipc_message(&reply).unwrap();
        let (reply, _) = tailnet_desk_protocol::decode_ipc_message::<Response>(&bytes).unwrap();
        let Response::HostSnapshot { device_access, .. } = reply else {
            panic!("missing host snapshot");
        };
        device_access
    };
    assert_eq!(snapshot().unwrap().peer_tag_policy, policy);
    policy.inactive_tags.push("tag:guest".into());
    let update = |policy| manager.answer(&Request::SetPeerTagPolicy { policy });
    for paused in [false, true, false] {
        policy.disabled = paused;
        assert!(matches!(
            update(policy.clone()),
            Response::Ack { ok: true, .. }
        ));
        let access = snapshot().unwrap();
        assert!(access.peer_tag_policy_supported);
        assert_eq!(access.peer_tag_policy, policy);
    }
    std::fs::write(dir.join("peer-policy.bin"), b"corrupted").unwrap();
    assert!(snapshot().is_none());
    assert!(matches!(update(Default::default()), Response::Error { .. }));
    assert!(snapshot().is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn full_security_log_fits_one_ipc_response_with_escaped_peer_labels() {
    let dir = std::env::temp_dir().join(format!("tnd-log-ipc-{:016x}", rand::random::<u64>()));
    let store = HostStore::for_dir(dir.clone(), false);
    store
        .clear_with_tombstone(&"\"".repeat(2040), now_unix())
        .unwrap();
    let label = "\\".repeat(512);
    for i in 0..49 {
        let id = format!("{i:02}{}", "\"".repeat(254));
        let (bucket, event) = if i < 29 {
            (SecurityLogBucket::Access, "peerViewOnlyChanged")
        } else {
            (SecurityLogBucket::Alert, "rateLimited")
        };
        store.audit(
            bucket,
            event,
            Some((&id, &label, "100.100.100.100")),
            "disabled",
        );
    }
    let response = HostManager::new(store).security_log().unwrap();
    let encoded = tailnet_desk_protocol::encode_ipc_message(&response).unwrap();
    assert!(
        matches!(tailnet_desk_protocol::decode_ipc_message::<Response>(&encoded),
        Ok((Response::SecurityLog { entries }, used)) if entries.len() == 50 && used == encoded.len())
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn one_time_codes_expose_plaintext_only_in_the_issue_response() {
    let dir = std::env::temp_dir().join(format!("tnd-code-ipc-{:016x}", rand::random::<u64>()));
    let manager = HostManager::new(HostStore::for_dir(dir.clone(), false));
    let dispatch = |req| requests::dispatch_with_manager(&req, Some(&manager)).unwrap();
    let Response::OneTimeCodeIssuedResponse { issued } = dispatch(Request::IssueOneTimeCode {
        ttl_secs: 1800,
        view_only: true,
    }) else {
        panic!("missing issued code");
    };
    assert!(issued.summary.view_only);
    assert!(matches!(
        dispatch(Request::GetHostSnapshot),
        Response::HostSnapshot {
            one_time_code_count: 1,
            ..
        }
    ));
    let list = dispatch(Request::ListOneTimeCodes);
    assert!(!serde_json::to_string(&list).unwrap().contains(&issued.code));
    assert!(matches!(list, Response::OneTimeCodes { codes } if codes == [issued.summary.clone()]));
    assert!(matches!(
        dispatch(Request::RevokeOneTimeCode { id: issued.summary.id }),
        Response::OneTimeCodes { codes } if codes.is_empty()
    ));
    assert!(manager
        .store()
        .consume_one_time_code(&issued.code, now_unix())
        .is_none());
    let log = dispatch(Request::GetSecurityLog);
    assert!(!serde_json::to_string(&log).unwrap().contains(&issued.code));
    assert!(matches!(log, Response::SecurityLog { entries }
        if entries.iter().any(|e| e.event == "oneTimeCodeIssued")
        && entries.iter().any(|e| e.event == "oneTimeCodeRevoked")));
    std::fs::remove_dir_all(dir).unwrap();
}
