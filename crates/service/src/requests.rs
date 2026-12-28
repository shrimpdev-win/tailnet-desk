use super::{
    collect_local_service_snapshot,
    helper::reported_desktop,
    host_manager::{global_manager, HostManager, OptionsChange, Switch},
    is_running_as_system, live_console, observe_sas, query_active_console_session_id, store,
    SasObservation, ServiceError, ServiceIpcServer,
};
use std::net::Ipv4Addr;
use tailnet_desk_protocol::{
    ErrorCode, ServiceIpcRequest as Request, ServiceIpcResponse as Response,
    TailscaleUnattendedState,
};
use tailnet_desk_tailnet::{
    validate_tailscale_ip, FirewallManager, TailnetError, WindowsFirewallManager, FIREWALL_BUSY,
    FIREWALL_OWN_RULE_CHANGED,
};
use zeroize::Zeroize;

// Keep ownership through authorization, including cancellation and denied calls.
#[derive(serde::Deserialize)]
#[serde(transparent)]
pub(super) struct PipeRequest(pub(super) Request);

impl Drop for PipeRequest {
    fn drop(&mut self) {
        match &mut self.0 {
            Request::SetUnattendedPin { pin: Some(pin), .. } => pin.zeroize(),
            Request::ConfirmTotpSetup {
                secret_base32,
                code,
                ..
            } => {
                secret_base32.zeroize();
                code.zeroize();
            }
            Request::UnlockSettings { pin, otp, .. } => {
                if let Some(p) = pin {
                    p.zeroize();
                }
                if let Some(o) = otp {
                    o.zeroize();
                }
            }
            _ => {}
        }
    }
}

impl ServiceIpcServer {
    pub fn handle_request(req: Request) -> Response {
        let req = PipeRequest(req);
        // Public, unauthenticated calls are intentionally restricted to observation.
        if !matches!(req.0, Request::GetStatus | Request::QueryDesktop) {
            return denied();
        }
        authorized(&req.0)
    }
}

fn denied() -> Response {
    Response::Error {
        code: ErrorCode::Unauthorized,
        message: "pipe authorization required".into(),
    }
}

pub(super) fn authorized(req: &Request) -> Response {
    from_pipe(req, None)
}

pub(super) fn from_pipe(req: &Request, recipient: Option<&crate::caller::Caller>) -> Response {
    answer(req, global_manager().map(|m| m.as_ref()), recipient)
}

fn answer(
    req: &Request,
    manager: Option<&HostManager>,
    recipient: Option<&crate::caller::Caller>,
) -> Response {
    dispatch(req, manager, recipient).unwrap_or_else(|error| Response::Error {
        code: match error {
            ServiceError::AccessDenied(_) | ServiceError::SasPolicyDisabled => {
                ErrorCode::Unauthorized
            }
            _ => ErrorCode::Internal,
        },
        message: error.to_string(),
    })
}

// Keep adapter details, CLI output and raw Windows errors off the pipe.
fn firewall_error(error: TailnetError) -> Response {
    let message = match error {
        TailnetError::TailscaleUnavailable(_)
        | TailnetError::TailscaleTimeout
        | TailnetError::Parse(_)
        | TailnetError::VerificationExpired => "Tailscale status or adapter verification failed",
        TailnetError::Firewall(detail) if detail == "firewall permission denied" => {
            return Response::Error {
                code: ErrorCode::Unauthorized,
                message: "firewall permission denied".into(),
            };
        }
        TailnetError::Firewall(detail) if detail.contains("rollback could not be verified") => {
            "firewall update failed and rollback could not be verified"
        }
        TailnetError::Firewall(detail) if detail.contains("timed out") => {
            "firewall update timed out"
        }
        TailnetError::Firewall(detail) if detail == FIREWALL_BUSY => FIREWALL_BUSY,
        TailnetError::Firewall(detail) if detail == FIREWALL_OWN_RULE_CHANGED => {
            FIREWALL_OWN_RULE_CHANGED
        }
        TailnetError::Firewall(detail) if detail.starts_with("foreign") => {
            "foreign or ambiguous firewall rule"
        }
        TailnetError::Firewall(_) => "firewall rule update failed",
        _ => "firewall validation failed",
    };
    Response::Error {
        code: ErrorCode::Internal,
        message: message.into(),
    }
}

/// The snapshot of a service that cannot host.
fn hosting_off(tailscale_unattended: TailscaleUnattendedState) -> Response {
    Response::HostSnapshot {
        enabled: false,
        bind_ip: None,
        port: tailnet_desk_protocol::DEFAULT_PORT,
        unattended_pin_configured: false,
        host_fingerprint_sha256: None,
        allow_uac_control: store::check_uac_control_policy(),
        allow_host_curtain: false,
        allow_hevc: false,
        active_session: None,
        pending_approvals: Vec::new(),
        recent_receives: Vec::new(),
        device_access: None,
        recovery: Default::default(),
        pre_login_access_enabled: false,
        settings_scope: Default::default(),
        tailscale_unattended,
        auto_lock_on_disconnect: false,
        host_disarm_at_unix: None,
        allow_ghost_pointer: true,
        totp_status: None,
        one_time_code_count: 0,
        settings_access: None,
        options: None,
        state: None,
        checked_host_options: false,
        not_receiving: None,
    }
}

impl HostManager {
    /// What a caller gets that the pipe has let through. The app tests its side with it.
    #[doc(hidden)]
    pub fn answer(&self, req: &Request) -> Response {
        answer(req, Some(self), None)
    }
}

#[cfg(test)]
pub(super) fn dispatch_with_manager(
    req: &Request,
    manager: Option<&HostManager>,
) -> Result<Response, ServiceError> {
    dispatch(req, manager, None)
}

fn dispatch(
    req: &Request,
    manager: Option<&HostManager>,
    recipient: Option<&crate::caller::Caller>,
) -> Result<Response, ServiceError> {
    // Judged where it is stored, by what is in force then.
    let judged_later = matches!(
        req,
        Request::SetHostOptions { .. } | Request::SetPeerTagPolicy { .. }
    );
    // Before the check, which can wait while the settings protection is reset.
    let resets = manager.map(HostManager::resets);
    let grant = if let Some(mgr) = manager.filter(|_| !judged_later) {
        match mgr.authorize_settings_request(req) {
            Ok(grant) => Some(grant),
            Err(denial) => return Ok(HostManager::denial_response(denial)),
        }
    } else {
        None
    };
    let unavailable = || ServiceError::AccessDenied("service hosting is unavailable".into());
    let host = || manager.ok_or_else(unavailable);
    let proof = || grant.as_ref().ok_or_else(unavailable);
    match req {
        Request::GetStatus => {
            let s = collect_local_service_snapshot();
            Ok(Response::Status {
                running_as_system: s.running_as_system,
                active_session_id: s.active_session_id,
                active_desktop: s.active_desktop,
                sas_policy_enabled: s.sas_policy_enabled,
                allow_uac_control: manager.map_or_else(
                    store::check_uac_control_policy,
                    HostManager::allow_uac_control,
                ),
                version: s.version,
                build_sha: s.build_sha,
                settings_protection_supported: true,
            })
        }
        Request::QueryDesktop => Ok(Response::DesktopState {
            active_session_id: query_active_console_session_id(),
            desktop: reported_desktop(),
        }),
        Request::GetHostSnapshot => {
            if let Some(mgr) = manager {
                return Ok(mgr.get_host_snapshot_inner(false, recipient));
            }
            Ok(hosting_off(Default::default()))
        }
        Request::SetHostEnabled {
            enabled,
            initial_options,
            state,
        } => {
            let mgr = host()?;
            let switch = Switch {
                on: *enabled,
                shown: *state,
                resets,
            };
            Ok(mgr.set_host_enabled_with_options(switch, initial_options.as_ref()))
        }
        Request::SetUnattendedPin { enabled, pin } => {
            let mgr = host()?;
            Ok(mgr.set_unattended_pin(*enabled, pin.as_deref()))
        }
        Request::SetRememberPolicy { enabled } => {
            let mgr = host()?;
            Ok(mgr.set_remember_policy(*enabled))
        }
        Request::RevokeRememberedDevice { id } => {
            let mgr = host()?;
            Ok(mgr.revoke_remembered_device(id))
        }
        Request::SetPeerInboundPolicy {
            network,
            peer_id,
            peer_name,
            peer_ip,
            policy,
        } => {
            let mgr = host()?;
            Ok(mgr.set_peer_inbound_policy(network, peer_id, peer_name, peer_ip, *policy))
        }
        Request::SetDefaultInboundPolicy { policy } => {
            let mgr = host()?;
            Ok(mgr.set_default_inbound_policy(*policy))
        }
        Request::SetPeerTagPolicy { policy } => {
            let mgr = host()?;
            Ok(mgr.set_peer_tag_policy(policy, || mgr.authorize_settings_request(req)))
        }
        Request::RespondApproval {
            request_id,
            allow,
            remember,
        } => {
            let mgr = host()?;
            Ok(mgr.respond_approval(request_id, *allow, *remember))
        }
        Request::DisconnectHostSession { session_id }
        | Request::SetHostPrivacyPaused { session_id, .. } => {
            let mgr = host()?;
            let id = session_id.as_deref();
            Ok(
                if let Request::SetHostPrivacyPaused { paused, pause, .. } = req {
                    mgr.set_host_privacy_paused(*paused, id, *pause)
                } else {
                    mgr.disconnect_host_session(id)
                },
            )
        }
        Request::SetHostOptions {
            options,
            was,
            state,
        } => {
            let mgr = host()?;
            Ok(mgr.set_host_options(OptionsChange {
                options: options.clone(),
                was: was.clone(),
                state: *state,
            }))
        }
        Request::SetAllowHevc { enabled } => {
            let mgr = host()?;
            Ok(mgr.set_allow_hevc(*enabled))
        }
        Request::SetAllowHostCurtain { enabled } => {
            let mgr = host()?;
            Ok(mgr.set_allow_host_curtain(*enabled))
        }
        Request::SetAutoLockOnDisconnect { enabled } => {
            Ok(host()?.set_auto_lock_on_disconnect(*enabled))
        }
        Request::SetHostDisarmAt { disarm_at_unix } => {
            Ok(host()?.set_host_disarm_at(*disarm_at_unix))
        }
        Request::SetAllowGhostPointer { enabled } => Ok(host()?.set_allow_ghost_pointer(*enabled)),
        Request::SetPeerViewOnly {
            network,
            peer_id,
            peer_name,
            peer_ip,
            view_only_only,
        } => Ok(host()?.set_peer_view_only(network, peer_id, peer_name, peer_ip, *view_only_only)),
        Request::GetSecurityLog => host()?.security_log(),
        Request::ClearSecurityLog { actor_label } => {
            host()?.clear_security_log(actor_label, proof()?)
        }
        Request::GetDiagSummary => Ok(Response::DiagSummaryResponse {
            summary: host()?.store().read_diag_summary()?,
        }),
        Request::GetTotpStatus => host()?.totp_status(),
        Request::StartTotpSetup { host_label } => host()?.start_totp_setup(host_label),
        Request::ConfirmTotpSetup {
            secret_base32,
            code,
            mode,
        } => host()?.confirm_totp_setup(secret_base32, code, *mode),
        Request::SetUnattendedAuthMode { mode } => host()?.set_unattended_auth_mode(*mode),
        Request::DisableTotp => host()?.disable_totp(),
        Request::IssueOneTimeCode {
            ttl_secs,
            view_only,
        } => host()?.issue_one_time_code(*ttl_secs, *view_only),
        Request::ListOneTimeCodes => host()?.list_one_time_codes(),
        Request::RevokeOneTimeCode { id } => host()?.revoke_one_time_code(id),
        Request::GetSettingsAccess => Ok(host()?.get_settings_access()),
        Request::GetSettingsProtection => host()?.get_settings_protection(proof()?),
        Request::SetSettingsProtection {
            expected_revision,
            remote,
            local,
        } => host()?.set_settings_protection(*expected_revision, *remote, *local, proof()?),
        Request::UnlockSettings { pin, otp, .. } => {
            Ok(host()?.unlock_settings(proof()?, pin.as_deref(), otp.as_deref()))
        }
        Request::LockSettings => Ok(host()?.lock_settings()),
        Request::RecoverSettingsProtection { clear_credentials } => {
            host()?.recover_settings_protection(*clear_credentials)
        }
        Request::SetPreLoginAccess { enabled, state } => {
            let mgr = host()?;
            Ok(mgr.set_pre_login_access(Switch {
                on: *enabled,
                shown: *state,
                resets,
            }))
        }
        Request::RefreshPreLoginStatus => {
            if let Some(mgr) = manager {
                return Ok(mgr.refresh_pre_login_status());
            }
            Ok(hosting_off(
                tailnet_desk_tailnet::detect_tailscale_unattended(),
            ))
        }
        Request::SendSas { session_id } => {
            let active = query_active_console_session_id();
            if !live_console(active)
                || session_id.is_some_and(|id| id != active)
                || !is_running_as_system()
            {
                return Err(ServiceError::AccessDenied(
                    "SYSTEM and active console session required".into(),
                ));
            }
            // It opens a secure screen, so it follows the permission for those.
            if !manager.map_or_else(
                store::check_uac_control_policy,
                HostManager::allow_uac_control,
            ) {
                return Err(ServiceError::AccessDenied(
                    "remote UAC control is disabled".into(),
                ));
            }
            let observed = observe_sas(false)?;
            Ok(Response::Ack {
                ok: observed == SasObservation::TransitionConfirmed,
                detail: format!("SendSAS invoked, desktop observation: {observed:?}"),
            })
        }
        Request::ConfigureFirewall {
            port,
            interface_ip,
            enable,
        } => {
            let ip = interface_ip
                .parse::<Ipv4Addr>()
                .map_err(|_| ServiceError::AccessDenied("invalid IPv4".into()))?;
            if validate_tailscale_ip(ip).is_err()
                || *port != tailnet_desk_protocol::DEFAULT_PORT
                || !is_running_as_system()
            {
                return Err(ServiceError::AccessDenied(
                    "firewall requires SYSTEM, a tailnet IPv4 and the default port".into(),
                ));
            }
            let manager = WindowsFirewallManager::new();
            let result = if *enable {
                manager.enable_tailnet_rule(ip, *port)
            } else {
                manager.remove_tailnet_rule_at(ip)
            };
            if let Err(error) = result {
                return Ok(firewall_error(error));
            }
            Ok(Response::Ack {
                ok: true,
                detail: "firewall updated".into(),
            })
        }
    }
}

#[test]
fn firewall_backend_errors_are_internal_and_do_not_echo_diagnostics() {
    assert!(matches!(
        firewall_error(TailnetError::Firewall("firewall permission denied".into())),
        Response::Error {
            code: ErrorCode::Unauthorized,
            ..
        }
    ));
    for (error, expected) in [
        (TailnetError::VerificationExpired, "Tailscale"),
        (TailnetError::TailscaleTimeout, "Tailscale"),
        (TailnetError::Parse("private-data".into()), "Tailscale"),
        (
            TailnetError::TailscaleUnavailable("private-data".into()),
            "Tailscale",
        ),
        (TailnetError::Firewall(FIREWALL_BUSY.into()), FIREWALL_BUSY),
        (
            TailnetError::Firewall(FIREWALL_OWN_RULE_CHANGED.into()),
            FIREWALL_OWN_RULE_CHANGED,
        ),
        (
            TailnetError::Firewall("foreign firewall rule".into()),
            "foreign",
        ),
        (
            TailnetError::Firewall("private-data".into()),
            "update failed",
        ),
        (
            TailnetError::Firewall("private-data; rollback could not be verified".into()),
            "rollback",
        ),
        (
            TailnetError::Firewall("private-data timed out before apply".into()),
            "timed out",
        ),
    ] {
        let Response::Error { code, message } = firewall_error(error) else {
            panic!()
        };
        assert_eq!(code, ErrorCode::Internal);
        assert!(message.contains(expected) && !message.contains("private-data"));
    }
}

#[test]
fn dispatch_security_gates_deny_unauthenticated_missing_host_and_invalid_firewall_targets() {
    use tailnet_desk_protocol::{LocalSettingsAuth, RemoteSettingsAccess, DEFAULT_PORT};

    // Unauthenticated handle_request rejects every non-observation request.
    for req in [
        Request::GetHostSnapshot,
        Request::SetHostEnabled {
            enabled: true,
            initial_options: None,
            state: None,
        },
        Request::SetUnattendedPin {
            enabled: false,
            pin: None,
        },
        Request::GetSettingsProtection,
        Request::SetPeerTagPolicy {
            policy: Default::default(),
        },
        Request::LockSettings,
        Request::ClearSecurityLog {
            actor_label: "test".into(),
        },
    ] {
        assert!(matches!(
            ServiceIpcServer::handle_request(req),
            Response::Error {
                code: ErrorCode::Unauthorized,
                ..
            }
        ));
    }

    // Without a host manager, GetHostSnapshot degrades to hosting_off while mutations fail closed.
    assert!(matches!(
        dispatch_with_manager(&Request::GetHostSnapshot, None),
        Ok(Response::HostSnapshot {
            enabled: false,
            device_access: None,
            ..
        })
    ));
    for req in [
        Request::SetHostEnabled {
            enabled: false,
            initial_options: None,
            state: None,
        },
        Request::GetSettingsProtection,
        Request::SetPeerTagPolicy {
            policy: tailnet_desk_protocol::PeerTagPolicy {
                network: "office".into(),
                dns_suffix: "office.ts.net".into(),
                blocked_tags: vec!["tag:guest".into()],
                inactive_tags: vec!["tag:guest".into()],
                ..Default::default()
            },
        },
        Request::SetSettingsProtection {
            expected_revision: 0,
            remote: RemoteSettingsAccess::AllowAll,
            local: LocalSettingsAuth::Off,
        },
        Request::UnlockSettings {
            pin: None,
            otp: None,
            pause: None,
        },
        Request::LockSettings,
        Request::SendSas {
            session_id: Some(u32::MAX),
        },
    ] {
        assert!(matches!(
            dispatch_with_manager(&req, None),
            Err(ServiceError::AccessDenied(_))
        ));
        assert!(matches!(
            answer(&req, None, None),
            Response::Error {
                code: ErrorCode::Unauthorized,
                ..
            }
        ));
    }

    // ConfigureFirewall rejects invalid IPs, non-tailnet/Quad100 IPs, and non-default ports.
    for (ip, port) in [
        ("not-an-ip", DEFAULT_PORT),
        ("192.0.2.10", DEFAULT_PORT),
        ("100.100.100.100", DEFAULT_PORT),
        ("100.64.0.2", DEFAULT_PORT + 1),
    ] {
        let req = Request::ConfigureFirewall {
            port,
            interface_ip: ip.into(),
            enable: true,
        };
        assert!(matches!(
            dispatch_with_manager(&req, None),
            Err(ServiceError::AccessDenied(_))
        ));
    }

    // Fallback firewall_error branch maps unexpected TailnetError variants generically.
    assert!(matches!(
        firewall_error(TailnetError::Quad100Forbidden),
        Response::Error {
            code: ErrorCode::Internal,
            message,
        } if message == "firewall validation failed"
    ));
}
