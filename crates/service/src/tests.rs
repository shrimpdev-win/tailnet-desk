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
    let user = "S-1-5-21-11-22-33-44";
    let cfg = PipeSecurityConfig {
        allowed_user_sid: Some(user.into()),
        ..Default::default()
    };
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
        assert_eq!(
            who.authorize(&cfg, 1, &Request::GetHostSnapshot).is_ok(),
            read
        );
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
        Request::RespondApproval {
            request_id: "test-only".into(),
            allow: true,
            remember: true,
        },
        Request::DisconnectHostSession,
        Request::SetHostPrivacyPaused { paused: true },
        Request::SetHostOptions {
            options: Default::default(),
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
        host_curtain_active: false,
    });
    for output in [format!("{request:?}"), format!("{response:#?}")] {
        assert!(output.contains("[REDACTED]"));
        assert!(!output.contains(sentinel));
    }
}
