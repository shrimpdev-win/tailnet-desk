use super::{
    collect_local_service_snapshot,
    helper::reported_desktop,
    host_manager::{global_manager, HostManager},
    is_running_as_system, live_console, observe_sas, query_active_console_session_id, store,
    SasObservation, ServiceError, ServiceIpcServer,
};
use std::net::Ipv4Addr;
use tailnet_desk_protocol::{
    ErrorCode, ServiceIpcRequest as Request, ServiceIpcResponse as Response,
};
use tailnet_desk_tailnet::{
    validate_tailscale_ip, FirewallManager, TailnetError, WindowsFirewallManager,
};
use zeroize::Zeroize;

// Keep ownership through authorization, including cancellation and denied calls.
#[derive(serde::Deserialize)]
#[serde(transparent)]
pub(super) struct PipeRequest(pub(super) Request);

impl Drop for PipeRequest {
    fn drop(&mut self) {
        if let Request::SetUnattendedPin { pin: Some(pin), .. } = &mut self.0 {
            pin.zeroize();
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
    dispatch(req).unwrap_or_else(|error| Response::Error {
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

fn dispatch(req: &Request) -> Result<Response, ServiceError> {
    dispatch_with_manager(req, global_manager().map(|m| m.as_ref()))
}

pub(super) fn dispatch_with_manager(
    req: &Request,
    manager: Option<&HostManager>,
) -> Result<Response, ServiceError> {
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
            })
        }
        Request::QueryDesktop => Ok(Response::DesktopState {
            active_session_id: query_active_console_session_id(),
            desktop: reported_desktop(),
        }),
        Request::GetHostSnapshot => {
            if let Some(mgr) = manager {
                return Ok(mgr.get_host_snapshot());
            }
            Ok(Response::HostSnapshot {
                enabled: false,
                bind_ip: None,
                port: tailnet_desk_protocol::DEFAULT_PORT,
                unattended_pin_configured: false,
                host_fingerprint_sha256: None,
                allow_uac_control: store::check_uac_control_policy(),
                allow_host_curtain: false,
                active_session: None,
                pending_approvals: Vec::new(),
                device_access: None,
                recovery: Default::default(),
            })
        }
        Request::SetHostEnabled {
            enabled,
            initial_options,
        } => {
            let Some(mgr) = manager else {
                return Ok(Response::Error {
                    code: ErrorCode::Unauthorized,
                    message: "service hosting is unavailable".into(),
                });
            };
            Ok(mgr.set_host_enabled_with_options(*enabled, initial_options.as_ref()))
        }
        Request::SetUnattendedPin { enabled, pin } => {
            let Some(mgr) = manager else {
                return Ok(Response::Error {
                    code: ErrorCode::Unauthorized,
                    message: "service hosting is unavailable".into(),
                });
            };
            Ok(mgr.set_unattended_pin(*enabled, pin.as_deref()))
        }
        Request::SetRememberPolicy { enabled } => {
            let Some(mgr) = manager else {
                return Ok(Response::Error {
                    code: ErrorCode::Unauthorized,
                    message: "service hosting is unavailable".into(),
                });
            };
            Ok(mgr.set_remember_policy(*enabled))
        }
        Request::RevokeRememberedDevice { id } => {
            let Some(mgr) = manager else {
                return Ok(Response::Error {
                    code: ErrorCode::Unauthorized,
                    message: "service hosting is unavailable".into(),
                });
            };
            Ok(mgr.revoke_remembered_device(id))
        }
        Request::RespondApproval {
            request_id,
            allow,
            remember,
        } => {
            let Some(mgr) = manager else {
                return Ok(Response::Error {
                    code: ErrorCode::Unauthorized,
                    message: "service hosting is unavailable".into(),
                });
            };
            Ok(mgr.respond_approval(request_id, *allow, *remember))
        }
        Request::DisconnectHostSession | Request::SetHostPrivacyPaused { .. } => {
            let Some(mgr) = manager else {
                return Ok(Response::Error {
                    code: ErrorCode::Unauthorized,
                    message: "service hosting is unavailable".into(),
                });
            };
            Ok(if let Request::SetHostPrivacyPaused { paused } = req {
                mgr.set_host_privacy_paused(*paused)
            } else {
                mgr.disconnect_host_session()
            })
        }
        Request::SetHostOptions { options } => {
            let Some(mgr) = manager else {
                return Ok(Response::Error {
                    code: ErrorCode::Unauthorized,
                    message: "service hosting is unavailable".into(),
                });
            };
            Ok(mgr.set_host_options(options.clone()))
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
        (TailnetError::Parse("private-data".into()), "Tailscale"),
        (
            TailnetError::TailscaleUnavailable("private-data".into()),
            "Tailscale",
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
    ] {
        let Response::Error { code, message } = firewall_error(error) else {
            panic!()
        };
        assert_eq!(code, ErrorCode::Internal);
        assert!(message.contains(expected) && !message.contains("private-data"));
    }
}
