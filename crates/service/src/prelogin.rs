//! One-shot elevated helpers for pre-login access, Windows Firewall and host settings.
//! `--elevated-ipc` accepts only a pipe nonce on the command line. The authenticated
//! service remains responsible for authorization and applying the requested change.
//!
//! Because `HostStore::system_default()` encrypts host settings and PINs under
//! `LocalSystem`'s DPAPI scope and `ConfigureFirewall` requires elevated
//! Administrator or `LocalSystem` authorization, this elevated Administrator CLI
//! verifies SCM service state, enables Tailscale Unattended mode when needed,
//! and delegates atomic changes to the running `LocalSystem` `TailnetDeskSvc`
//! over the authenticated service IPC pipe. Only closing the firewall port while that
//! service is stopped is done here directly: an open port must always be closable.

use crate::{
    desktop::is_elevated_admin_or_system,
    host_manager::{PRELOGIN_PIN_REQUIRED_MSG, RECOVERY_PIN_WORKS_MSG, STATE_CHANGED_MSG},
    manage::scm::{ServiceBackend, StartType, Win32ServiceBackend},
    pipe_io,
    worker_ipc::{accept_worker_pipe_unless, connect_worker_pipe, create_worker_pipe},
    PipeSecurityConfig, ServiceError, ServiceIpcClient,
};
use std::{
    ffi::OsString,
    fs::File,
    net::Ipv4Addr,
    os::windows::io::AsRawHandle,
    thread,
    time::{Duration, Instant},
};
use tailnet_desk_protocol::{
    ErrorCode, ServiceHostOptions, ServiceIpcRequest, ServiceIpcResponse, TailscaleUnattendedState,
    DEFAULT_PORT,
};
use tailnet_desk_tailnet::{
    enable_tailscale_unattended, installed_service_path, validate_tailscale_ip, CliTailscaleClient,
    TailnetError, WindowsFirewallManager, FIREWALL_BUSY, FIREWALL_OWN_RULE_CHANGED,
};

pub const PRELOGIN_EXIT_OK: i32 = 0;
pub const PRELOGIN_EXIT_ERROR: i32 = 1;
pub const PRELOGIN_EXIT_NOT_ELEVATED: i32 = 10;
pub const PRELOGIN_EXIT_SERVICE_UNAVAILABLE: i32 = 11;
pub const PRELOGIN_EXIT_PIN_REQUIRED: i32 = 12;
pub const PRELOGIN_EXIT_POLICY_BLOCKED: i32 = 13;
pub const PRELOGIN_EXIT_TAILSCALE_UNAVAILABLE: i32 = 14;
pub const PRELOGIN_EXIT_INVALID_ARGS: i32 = 15;
pub const FIREWALL_EXIT_FOREIGN_RULE: i32 = 16;
pub const FIREWALL_EXIT_TAILSCALE_OFFLINE: i32 = 17;
pub const FIREWALL_EXIT_UNAUTHORIZED: i32 = 18;
pub const FIREWALL_EXIT_TIMED_OUT: i32 = 19;
/// The rule has the mark of TailnetDesk, but somebody changed it or turned it off.
pub const FIREWALL_EXIT_OWN_RULE_CHANGED: i32 = 32;
/// Nothing was changed, because an earlier change still runs in the service.
pub const FIREWALL_EXIT_BUSY: i32 = 33;
/// Turning it on failed, and it may be on nevertheless. The service keeps starting with
/// Windows, so that this PC stays reachable if it is.
pub const PRELOGIN_EXIT_UNCLEAR: i32 = 29;
/// The settings are not those that the user saw. Nothing was changed.
pub const PRELOGIN_EXIT_STATE_CHANGED: i32 = 31;
pub const HOST_OPTION_EXIT_OUTDATED: i32 = 36;
/// Only `--supports-elevated-ipc` returns this code. A legacy binary returns
/// its ordinary usage error, never a successful capability probe.
pub const ELEVATED_IPC_SUPPORTED: i32 = 37;

/// Must stay strictly below the parent launcher's `FIREWALL_ELEVATED_TIMEOUT` (45s)
/// minus the service's 20s pre-apply validation cutoff (`20s + 20s = 40s < 45s`), so a
/// stalled helper or validation aborts cleanly BEFORE mutating Windows Firewall.
const FIREWALL_HELPER_PRE_IPC_BUDGET: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreLoginCliAction {
    /// With the `state` that the user saw.
    ConfigureOn(Option<u64>),
    ConfigureOff,
    EnableTailscaleUnattended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FirewallCliAction {
    ConfigureOn,
    ConfigureOff(Option<Ipv4Addr>),
}

/// Strictly parses fixed pre-login subcommand arguments.
/// Rejects unknown flags, extra positional arguments, and non-UTF-8 inputs.
pub fn parse_prelogin_args(args: &[OsString]) -> Result<PreLoginCliAction, i32> {
    let first = args
        .first()
        .and_then(|s| s.to_str())
        .ok_or(PRELOGIN_EXIT_INVALID_ARGS)?;
    match first {
        "--configure-prelogin" => match (args.len(), args.get(1).and_then(|s| s.to_str())) {
            (2, Some("on")) => Ok(PreLoginCliAction::ConfigureOn(None)),
            (3, Some("on")) => {
                let state = args[2].to_str().and_then(|s| s.parse().ok());
                let state = state.ok_or(PRELOGIN_EXIT_INVALID_ARGS)?;
                Ok(PreLoginCliAction::ConfigureOn(Some(state)))
            }
            (2, Some("off")) => Ok(PreLoginCliAction::ConfigureOff),
            _ => Err(PRELOGIN_EXIT_INVALID_ARGS),
        },
        "--enable-tailscale-unattended" => {
            if args.len() != 1 {
                return Err(PRELOGIN_EXIT_INVALID_ARGS);
            }
            Ok(PreLoginCliAction::EnableTailscaleUnattended)
        }
        _ => Err(PRELOGIN_EXIT_INVALID_ARGS),
    }
}

fn parse_firewall_args(args: &[OsString]) -> Result<FirewallCliAction, i32> {
    if args.first().and_then(|s| s.to_str()) != Some("--configure-firewall") {
        return Err(PRELOGIN_EXIT_INVALID_ARGS);
    }
    match (args.len(), args.get(1).and_then(|s| s.to_str())) {
        (2, Some("on")) => Ok(FirewallCliAction::ConfigureOn),
        (2, Some("off")) => Ok(FirewallCliAction::ConfigureOff(None)),
        (3, Some("off")) => {
            let ip: Ipv4Addr = args[2]
                .to_str()
                .and_then(|s| s.parse().ok())
                .ok_or(PRELOGIN_EXIT_INVALID_ARGS)?;
            // Match tailnet::validate_tailscale_ip (100.64.0.0/10 excluding Quad100).
            let octets = ip.octets();
            if octets[0] != 100
                || !(64..=127).contains(&octets[1])
                || ip == Ipv4Addr::new(100, 100, 100, 100)
            {
                return Err(PRELOGIN_EXIT_INVALID_ARGS);
            }
            Ok(FirewallCliAction::ConfigureOff(Some(ip)))
        }
        _ => Err(PRELOGIN_EXIT_INVALID_ARGS),
    }
}

fn resolve_verified_tailscale_ip() -> Result<Ipv4Addr, TailnetError> {
    let status = CliTailscaleClient::new().verified_local_status()?;
    let ip_text = status
        .self_ip
        .as_deref()
        .ok_or_else(|| TailnetError::TailscaleUnavailable("missing Tailscale IP".into()))?;
    let ip: Ipv4Addr = ip_text
        .parse()
        .map_err(|_| TailnetError::TailscaleUnavailable("invalid Tailscale IP".into()))?;
    validate_tailscale_ip(ip)?;
    Ok(ip)
}

fn existing_owned_firewall_ip() -> Result<Option<Ipv4Addr>, TailnetError> {
    WindowsFirewallManager::new().existing_rule_ip()
}

/// Verifies `TailnetDeskSvc` is installed with the expected LocalSystem binary path
/// and is ALREADY running. Never auto-starts a stopped service so an active in-app
/// local host session is never silently terminated by a firewall toggle.
fn verify_service_already_running() -> Result<(), i32> {
    let exe = installed_service_path().map_err(|_| PRELOGIN_EXIT_SERVICE_UNAVAILABLE)?;
    let expected_image = format!("\"{}\" --service", exe.display());
    let mut scm =
        Win32ServiceBackend::open(false).map_err(|_| PRELOGIN_EXIT_SERVICE_UNAVAILABLE)?;
    let Some(record) = scm
        .query_service_record(&expected_image)
        .map_err(|_| PRELOGIN_EXIT_SERVICE_UNAVAILABLE)?
    else {
        return Err(PRELOGIN_EXIT_SERVICE_UNAVAILABLE);
    };
    if !record.was_running {
        return Err(PRELOGIN_EXIT_SERVICE_UNAVAILABLE);
    }
    Ok(())
}

fn send_ipc_ready_bounded(request: &ServiceIpcRequest) -> Result<ServiceIpcResponse, i32> {
    let client = ServiceIpcClient::default_pipe();
    for attempt in 0..3 {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(200));
        }
        match client.request(request) {
            Ok(resp) => return Ok(resp),
            Err(_) if attempt < 2 => continue,
            Err(_) => return Err(PRELOGIN_EXIT_SERVICE_UNAVAILABLE),
        }
    }
    Err(PRELOGIN_EXIT_SERVICE_UNAVAILABLE)
}

fn send_ipc_once(request: &ServiceIpcRequest) -> Result<ServiceIpcResponse, i32> {
    // Once ConfigureFirewall is written onto the pipe, wait until the service
    // completes or disconnects so the parent's pending-process tracker stays
    // synchronized with the entire lifetime of any in-flight firewall mutation.
    ServiceIpcClient::default_pipe()
        .request_until_response(request)
        .map_err(|err| {
            if matches!(err, crate::ServiceError::PipeIo(ref detail) if detail.contains("timed out"))
            {
                FIREWALL_EXIT_TIMED_OUT
            } else {
                PRELOGIN_EXIT_SERVICE_UNAVAILABLE
            }
        })
}

pub fn run_prelogin_cli(args: &[OsString]) -> i32 {
    let action = match parse_prelogin_args(args) {
        Ok(action) => action,
        Err(code) => return code,
    };
    run_prelogin_action(
        action,
        is_elevated_admin_or_system,
        ensure_service_running,
        set_service_start_type,
        enable_tailscale_unattended,
        send_ipc_with_retry,
    )
}

pub fn run_firewall_cli(args: &[OsString]) -> i32 {
    let action = match parse_firewall_args(args) {
        Ok(action) => action,
        Err(code) => return code,
    };
    let started = Instant::now();
    let (enable, saved_ip) = match action {
        FirewallCliAction::ConfigureOn => (true, None),
        FirewallCliAction::ConfigureOff(saved_ip) => (false, saved_ip),
    };
    // Inspect the live owned rule first; if an offline localized/renamed adapter
    // fails independent alias verification while a verified saved Tailscale IP was
    // supplied by the caller, forward that exact saved IP to service-side Revoke(Some).
    let inspect_existing = || match existing_owned_firewall_ip() {
        Ok(found) => Ok(found),
        Err(err) => match saved_ip {
            Some(ip) => Ok(Some(ip)),
            None => Err(err),
        },
    };
    run_firewall_action(
        enable,
        is_elevated_admin_or_system,
        verify_service_already_running,
        resolve_verified_tailscale_ip,
        inspect_existing,
        send_ipc_ready_bounded,
        send_ipc_once,
        || started.elapsed() >= FIREWALL_HELPER_PRE_IPC_BUDGET,
        |ip| WindowsFirewallManager::new().remove_tailnet_rule_at(ip),
    )
}

/// Verifies `TailnetDeskSvc` is installed with the expected LocalSystem binary path,
/// starts it if stopped, and returns its current `StartType` WITHOUT mutating start type yet.
fn ensure_service_running() -> Result<StartType, i32> {
    let exe = installed_service_path().map_err(|_| PRELOGIN_EXIT_SERVICE_UNAVAILABLE)?;
    let expected_image = format!("\"{}\" --service", exe.display());
    let mut scm =
        Win32ServiceBackend::open(false).map_err(|_| PRELOGIN_EXIT_SERVICE_UNAVAILABLE)?;
    let Some(record) = scm
        .query_service_record(&expected_image)
        .map_err(|_| PRELOGIN_EXIT_SERVICE_UNAVAILABLE)?
    else {
        return Err(PRELOGIN_EXIT_SERVICE_UNAVAILABLE);
    };
    if !record.was_running {
        scm.start_service()
            .map_err(|_| PRELOGIN_EXIT_SERVICE_UNAVAILABLE)?;
    }
    Ok(record.start_type)
}

fn set_service_start_type(start_type: StartType) -> Result<(), i32> {
    let mut scm =
        Win32ServiceBackend::open(false).map_err(|_| PRELOGIN_EXIT_SERVICE_UNAVAILABLE)?;
    scm.set_start_type(start_type)
        .map_err(|_| PRELOGIN_EXIT_SERVICE_UNAVAILABLE)
}

fn send_ipc_with_retry(request: &ServiceIpcRequest) -> Result<ServiceIpcResponse, i32> {
    let client = ServiceIpcClient::default_pipe();
    for attempt in 0..10 {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(250));
        }
        match client.request(request) {
            Ok(resp) => return Ok(resp),
            Err(_) if attempt < 9 => continue,
            Err(_) => return Err(PRELOGIN_EXIT_SERVICE_UNAVAILABLE),
        }
    }
    Err(PRELOGIN_EXIT_SERVICE_UNAVAILABLE)
}

fn run_prelogin_action(
    action: PreLoginCliAction,
    is_elevated: impl FnOnce() -> bool,
    prepare_running: impl FnOnce() -> Result<StartType, i32>,
    mut set_start_type: impl FnMut(StartType) -> Result<(), i32>,
    enable_tailscale: impl FnOnce() -> Result<TailscaleUnattendedState, TailnetError>,
    mut ipc: impl FnMut(&ServiceIpcRequest) -> Result<ServiceIpcResponse, i32>,
) -> i32 {
    if !is_elevated() {
        return PRELOGIN_EXIT_NOT_ELEVATED;
    }
    match action {
        PreLoginCliAction::EnableTailscaleUnattended => match enable_tailscale() {
            Ok(_) => {
                let _ = ipc(&ServiceIpcRequest::RefreshPreLoginStatus);
                PRELOGIN_EXIT_OK
            }
            Err(TailnetError::PolicyBlocked(_)) => PRELOGIN_EXIT_POLICY_BLOCKED,
            Err(_) => PRELOGIN_EXIT_TAILSCALE_UNAVAILABLE,
        },
        PreLoginCliAction::ConfigureOn(shown) => {
            // P2-4: Verify service is running without changing StartType until PIN
            // and Tailscale policy checks have succeeded.
            let prev_start_type = match prepare_running() {
                Ok(st) => st,
                Err(code) => return code,
            };
            let snapshot = match ipc(&ServiceIpcRequest::GetHostSnapshot) {
                Ok(resp) => resp,
                Err(code) => return code,
            };
            let (was_on, seen) = match snapshot {
                ServiceIpcResponse::HostSnapshot {
                    unattended_pin_configured: true,
                    pre_login_access_enabled,
                    state,
                    ..
                } => {
                    if shown.is_some() && state != shown {
                        return PRELOGIN_EXIT_STATE_CHANGED;
                    }
                    (pre_login_access_enabled, state)
                }
                ServiceIpcResponse::HostSnapshot {
                    unattended_pin_configured: false,
                    ..
                } => return PRELOGIN_EXIT_PIN_REQUIRED,
                _ => return PRELOGIN_EXIT_ERROR,
            };
            match enable_tailscale() {
                Ok(_) => {}
                Err(TailnetError::PolicyBlocked(_)) => return PRELOGIN_EXIT_POLICY_BLOCKED,
                Err(_) => return PRELOGIN_EXIT_TAILSCALE_UNAVAILABLE,
            }
            let changed_start_type = prev_start_type != StartType::Auto;
            if changed_start_type {
                if let Err(code) = set_start_type(StartType::Auto) {
                    return code;
                }
            }
            let answer = ipc(&ServiceIpcRequest::SetPreLoginAccess {
                enabled: true,
                // Tailscale can take long, and the settings can be reset meanwhile.
                state: seen,
            });
            let refused = matches!(
                answer,
                Ok(ServiceIpcResponse::Error {
                    code: ErrorCode::Unauthorized | ErrorCode::RateLimited,
                    ..
                })
            );
            let changed = matches!(
                &answer,
                Ok(ServiceIpcResponse::Error { message, .. }) if message == STATE_CHANGED_MSG
            );
            let mut exit = match answer {
                Ok(ServiceIpcResponse::Ack { ok: true, .. }) => {
                    let _ = ipc(&ServiceIpcRequest::RefreshPreLoginStatus);
                    PRELOGIN_EXIT_OK
                }
                // P2-3: Require exact Unauthorized + PIN-required message so storage/internal
                // errors mentioning "PIN" are never misclassified as PIN_REQUIRED.
                Ok(ServiceIpcResponse::Error {
                    code: ErrorCode::Unauthorized,
                    message,
                }) if message == PRELOGIN_PIN_REQUIRED_MSG => PRELOGIN_EXIT_PIN_REQUIRED,
                Ok(ServiceIpcResponse::Error { message, .. }) if message == STATE_CHANGED_MSG => {
                    PRELOGIN_EXIT_STATE_CHANGED
                }
                Ok(ServiceIpcResponse::Error { message, .. }) => settings_protection_exit(&message),
                Ok(_) => PRELOGIN_EXIT_ERROR,
                Err(code) => code,
            };
            // Whatever failed, the settings and the start type must still end up the same
            // way. Even a refusal does not say that nothing was saved: it can be the answer
            // to the second try, after the answer to the first one was lost.
            let mut is_off = false;
            if exit != PRELOGIN_EXIT_OK && !(refused && was_on) {
                is_off = match ipc(&ServiceIpcRequest::GetHostSnapshot) {
                    Ok(ServiceIpcResponse::HostSnapshot {
                        pre_login_access_enabled: true,
                        ..
                    }) => {
                        exit = PRELOGIN_EXIT_OK;
                        false
                    }
                    // Nothing to undo. It may be stored as on and only have no effect, and
                    // "off" could then stop hosting as well.
                    Ok(ServiceIpcResponse::HostSnapshot { .. }) if refused || changed => true,
                    // Nor is it known then that there is something to undo.
                    _ if refused || changed => false,
                    _ if !was_on => matches!(
                        ipc(&ServiceIpcRequest::SetPreLoginAccess {
                            enabled: false,
                            state: None,
                        }),
                        Ok(ServiceIpcResponse::Ack { ok: true, .. })
                    ),
                    answer => matches!(answer, Ok(ServiceIpcResponse::HostSnapshot { .. })),
                };
                if exit != PRELOGIN_EXIT_OK && !is_off {
                    exit = PRELOGIN_EXIT_UNCLEAR;
                }
            }
            // While it may be on, the service has to start with Windows.
            if is_off && changed_start_type {
                let _ = set_start_type(prev_start_type);
            }
            exit
        }
        PreLoginCliAction::ConfigureOff => {
            if let Err(code) = prepare_running() {
                return code;
            }
            // Intentionally never disable Tailscale --unattended so other tools
            // or SSH/RDP workflows on this machine are not disrupted.
            match ipc(&ServiceIpcRequest::SetPreLoginAccess {
                enabled: false,
                state: None,
            }) {
                Ok(ServiceIpcResponse::Ack { ok: true, .. }) => PRELOGIN_EXIT_OK,
                Ok(ServiceIpcResponse::Error { message, .. }) => settings_protection_exit(&message),
                Ok(_) => PRELOGIN_EXIT_ERROR,
                Err(code) => code,
            }
        }
    }
}

/// The network address itself. No PC has it, so no rule can be for it.
const NO_RULE_IP: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 0);

fn map_firewall_response(response: ServiceIpcResponse) -> i32 {
    match response {
        ServiceIpcResponse::Ack { ok: true, .. } => PRELOGIN_EXIT_OK,
        ServiceIpcResponse::Error {
            code: ErrorCode::Unauthorized,
            ..
        } => FIREWALL_EXIT_UNAUTHORIZED,
        ServiceIpcResponse::Error { message, .. } => map_firewall_error(&message),
        _ => PRELOGIN_EXIT_ERROR,
    }
}

fn map_firewall_error(message: &str) -> i32 {
    let detail = message.to_ascii_lowercase();
    if message.contains(FIREWALL_OWN_RULE_CHANGED) {
        FIREWALL_EXIT_OWN_RULE_CHANGED
    } else if message.contains(FIREWALL_BUSY) {
        FIREWALL_EXIT_BUSY
    } else if detail.contains("foreign") || detail.contains("ambiguous") {
        FIREWALL_EXIT_FOREIGN_RULE
    } else if detail.contains("timed out") {
        FIREWALL_EXIT_TIMED_OUT
    } else if detail.contains("tailscale") || detail.contains("adapter verification") {
        FIREWALL_EXIT_TAILSCALE_OFFLINE
    } else {
        PRELOGIN_EXIT_ERROR
    }
}

#[allow(clippy::too_many_arguments)]
fn run_firewall_action(
    enable: bool,
    is_elevated: impl FnOnce() -> bool,
    verify_running: impl FnOnce() -> Result<(), i32>,
    resolve_online_ip: impl FnOnce() -> Result<Ipv4Addr, TailnetError>,
    mut existing_rule_ip: impl FnMut() -> Result<Option<Ipv4Addr>, TailnetError>,
    mut wait_ready_ipc: impl FnMut(&ServiceIpcRequest) -> Result<ServiceIpcResponse, i32>,
    mut firewall_ipc: impl FnMut(&ServiceIpcRequest) -> Result<ServiceIpcResponse, i32>,
    deadline_exceeded: impl Fn() -> bool,
    remove_direct: impl FnOnce(Ipv4Addr) -> Result<(), TailnetError>,
) -> i32 {
    if !is_elevated() {
        return PRELOGIN_EXIT_NOT_ELEVATED;
    }
    let running = verify_running();
    match running {
        Err(code) if enable => return code,
        // Closing the port works without the service.
        Err(_) => {}
        Ok(()) => match wait_ready_ipc(&ServiceIpcRequest::GetStatus) {
            Ok(ServiceIpcResponse::Status {
                running_as_system: true,
                ..
            }) => {}
            Ok(ServiceIpcResponse::Error {
                code: ErrorCode::Unauthorized,
                ..
            }) => return FIREWALL_EXIT_UNAUTHORIZED,
            Ok(_) => return PRELOGIN_EXIT_SERVICE_UNAVAILABLE,
            Err(code) => return code,
        },
    }
    let mut unseen = false;
    let ip = if enable {
        match resolve_online_ip() {
            Ok(ip) => ip,
            Err(_) => return FIREWALL_EXIT_TAILSCALE_OFFLINE,
        }
    } else {
        // When disabling, inspect the owned rule's own IP first so a rule created under
        // a previous Tailscale IP or account can still be revoked while online.
        match existing_rule_ip() {
            Ok(Some(ip)) => ip,
            Ok(None) if running.is_err() => return PRELOGIN_EXIT_OK,
            // An earlier request may still be adding it. Only the service knows.
            Ok(None) => {
                unseen = true;
                NO_RULE_IP
            }
            Err(TailnetError::Firewall(detail))
                if detail.to_ascii_lowercase().contains("foreign")
                    || detail.to_ascii_lowercase().contains("ambiguous") =>
            {
                return map_firewall_error(&detail);
            }
            Err(_) => match resolve_online_ip() {
                Ok(ip) => ip,
                Err(_) => return PRELOGIN_EXIT_ERROR,
            },
        }
    };
    // Abort before mutating Windows Firewall if pre-IPC work already exceeded the budget.
    if deadline_exceeded() {
        return FIREWALL_EXIT_TIMED_OUT;
    }
    if running.is_err() {
        return match remove_direct(ip) {
            Ok(()) => PRELOGIN_EXIT_OK,
            Err(err) => map_firewall_error(&err.to_string()),
        };
    }
    let mut configure = |ip: Ipv4Addr| {
        let req = ServiceIpcRequest::ConfigureFirewall {
            port: DEFAULT_PORT,
            interface_ip: ip.to_string(),
            enable,
        };
        firewall_ipc(&req).map_or_else(|code| code, map_firewall_response)
    };
    let code = configure(ip);
    if unseen && code == FIREWALL_EXIT_FOREIGN_RULE {
        // There is one now, and it has an address.
        return match existing_rule_ip() {
            Ok(Some(ip)) => configure(ip),
            Ok(None) => code,
            Err(err) => map_firewall_error(&err.to_string()),
        };
    }
    code
}

pub const SETTINGS_PROTECT_EXIT_ACTIVE_SESSION: i32 = 20;
pub const SETTINGS_PROTECT_EXIT_PROOF_REQUIRED: i32 = 21;
pub const SETTINGS_PROTECT_EXIT_REVISION_CONFLICT: i32 = 22;
/// Recovery ran but could not reset everything; the old PIN may still work.
pub const SETTINGS_PROTECT_EXIT_RECOVERY_INCOMPLETE: i32 = 23;
/// The settings must be unlocked with the PIN or OTP first.
pub const SETTINGS_PROTECT_EXIT_AUTH_REQUIRED: i32 = 24;
pub const SETTINGS_PROTECT_EXIT_NO_PIN: i32 = 25;
pub const SETTINGS_PROTECT_EXIT_NO_OTP: i32 = 26;
pub const SETTINGS_PROTECT_EXIT_RECOVERY_REQUIRED: i32 = 27;
/// A remote session is in the way.
pub const SETTINGS_PROTECT_EXIT_LOCKED: i32 = 28;
/// The service did not answer in time. It may have made the change, or still be at it.
pub const SETTINGS_PROTECT_EXIT_UNCLEAR: i32 = 30;
/// The recovery is done, but the PIN works again and was kept.
pub const SETTINGS_PROTECT_EXIT_PIN_WORKS: i32 = 34;
/// Another program holds a file of the service.
pub const SETTINGS_PROTECT_EXIT_FILE_IN_USE: i32 = 35;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsProtectionCliAction {
    Recover {
        clear_credentials: bool,
    },
    SetProtection {
        remote: tailnet_desk_protocol::RemoteSettingsAccess,
        local: tailnet_desk_protocol::LocalSettingsAuth,
        expected_revision: u64,
    },
}

pub fn parse_settings_protection_args(
    args: &[OsString],
) -> Result<SettingsProtectionCliAction, i32> {
    use tailnet_desk_protocol::{LocalSettingsAuth, RemoteSettingsAccess};
    let first = args
        .first()
        .and_then(|s| s.to_str())
        .ok_or(PRELOGIN_EXIT_INVALID_ARGS)?;
    match first {
        "--recover-settings-protection" => {
            if args.len() != 2 {
                return Err(PRELOGIN_EXIT_INVALID_ARGS);
            }
            let clear_credentials = match args[1].to_str() {
                Some("keep") => false,
                Some("clear") => true,
                _ => return Err(PRELOGIN_EXIT_INVALID_ARGS),
            };
            Ok(SettingsProtectionCliAction::Recover { clear_credentials })
        }
        "--set-settings-protection" => {
            if args.len() != 4 {
                return Err(PRELOGIN_EXIT_INVALID_ARGS);
            }
            let remote = match args[1].to_str() {
                Some("allow-all") => RemoteSettingsAccess::AllowAll,
                Some("trusted-only") => RemoteSettingsAccess::TrustedOnly,
                Some("trusted-otp") => RemoteSettingsAccess::TrustedWithOtp,
                Some("paused-local") => RemoteSettingsAccess::PausedOrLocalOnly,
                _ => return Err(PRELOGIN_EXIT_INVALID_ARGS),
            };
            let local = match args[2].to_str() {
                Some("off") => LocalSettingsAuth::Off,
                Some("pin") => LocalSettingsAuth::PinOnly,
                Some("totp") => LocalSettingsAuth::TotpOnly,
                Some("pin-totp") => LocalSettingsAuth::PinAndTotp,
                _ => return Err(PRELOGIN_EXIT_INVALID_ARGS),
            };
            let expected_revision = args[3]
                .to_str()
                .and_then(|s| s.parse::<u64>().ok())
                .ok_or(PRELOGIN_EXIT_INVALID_ARGS)?;
            Ok(SettingsProtectionCliAction::SetProtection {
                remote,
                local,
                expected_revision,
            })
        }
        _ => Err(PRELOGIN_EXIT_INVALID_ARGS),
    }
}

pub fn run_settings_protection_cli(args: &[OsString]) -> i32 {
    let action = match parse_settings_protection_args(args) {
        Ok(a) => a,
        Err(code) => return code,
    };
    if !is_elevated_admin_or_system() {
        return PRELOGIN_EXIT_NOT_ELEVATED;
    }
    let client = ServiceIpcClient::default_pipe();
    let req = match action {
        SettingsProtectionCliAction::Recover { clear_credentials } => {
            ServiceIpcRequest::RecoverSettingsProtection { clear_credentials }
        }
        SettingsProtectionCliAction::SetProtection {
            remote,
            local,
            expected_revision,
        } => ServiceIpcRequest::SetSettingsProtection {
            expected_revision,
            remote,
            local,
        },
    };
    change_settings_protection(&client, &req)
}

fn change_settings_protection(client: &ServiceIpcClient, req: &ServiceIpcRequest) -> i32 {
    match client.request_change(req) {
        Ok(Some(ServiceIpcResponse::SettingsProtectionResponse { .. })) => PRELOGIN_EXIT_OK,
        Ok(Some(ServiceIpcResponse::Error { message, .. })) => settings_protection_exit(&message),
        Ok(Some(_)) => PRELOGIN_EXIT_ERROR,
        Ok(None) => SETTINGS_PROTECT_EXIT_UNCLEAR,
        Err(_) => PRELOGIN_EXIT_SERVICE_UNAVAILABLE,
    }
}

/// All five switches use checked snapshots. Only UAC control uses the elevated helper.
pub(crate) fn one_shared_switch(before: &ServiceHostOptions, after: &ServiceHostOptions) -> bool {
    type Switch = fn(&mut ServiceHostOptions) -> &mut bool;
    const SWITCHES: [Switch; 5] = [
        |o| &mut o.share_clipboard_to_viewer,
        |o| &mut o.auto_create_vdd_on_headless,
        |o| &mut o.allow_remote_vdd_control,
        |o| &mut o.cleanup_temp_vdd_on_disconnect,
        |o| &mut o.allow_uac_control,
    ];
    SWITCHES.iter().any(|field| {
        let mut candidate = before.clone();
        let value = field(&mut candidate);
        *value = !*value;
        candidate == *after
    })
}

/// The requested UAC control value and the state that the user saw.
pub struct HostOptionChange(bool, u64);

/// `--set-host-option allowUacControl <on|off> <state>`
pub fn parse_host_option_args(args: &[OsString]) -> Result<HostOptionChange, i32> {
    let [command, name, on, state] = args else {
        return Err(PRELOGIN_EXIT_INVALID_ARGS);
    };
    if command.to_str() != Some("--set-host-option") || name.to_str() != Some("allowUacControl") {
        return Err(PRELOGIN_EXIT_INVALID_ARGS);
    }
    let on = match on.to_str() {
        Some("on") => true,
        Some("off") => false,
        _ => return Err(PRELOGIN_EXIT_INVALID_ARGS),
    };
    let state = state.to_str().ok_or(PRELOGIN_EXIT_INVALID_ARGS)?;
    // Not `parse` alone, which also takes a sign.
    match state.parse() {
        Ok(number) if state.bytes().all(|b| b.is_ascii_digit()) => Ok(HostOptionChange(on, number)),
        _ => Err(PRELOGIN_EXIT_INVALID_ARGS),
    }
}

pub fn run_host_option_cli(args: &[OsString]) -> i32 {
    let change = match parse_host_option_args(args) {
        Ok(change) => change,
        Err(code) => return code,
    };
    if !is_elevated_admin_or_system() {
        return PRELOGIN_EXIT_NOT_ELEVATED;
    }
    if let Err(code) = verify_service_already_running() {
        return code;
    }
    change_host_option(&change, send_ipc_ready_bounded, |request| {
        ServiceIpcClient::default_pipe().request_change(request)
    })
}

/// `send` gives `None` if the service has the request and does not answer.
#[doc(hidden)]
pub fn change_host_option(
    HostOptionChange(on, shown): &HostOptionChange,
    ask: impl FnOnce(&ServiceIpcRequest) -> Result<ServiceIpcResponse, i32>,
    send: impl FnOnce(&ServiceIpcRequest) -> Result<Option<ServiceIpcResponse>, crate::ServiceError>,
) -> i32 {
    let was = match ask(&ServiceIpcRequest::GetHostSnapshot) {
        Ok(ServiceIpcResponse::HostSnapshot {
            checked_host_options: false,
            ..
        }) => return HOST_OPTION_EXIT_OUTDATED,
        Ok(ServiceIpcResponse::HostSnapshot {
            state: Some(state),
            settings_scope: tailnet_desk_protocol::HostSettingsScope::Admin,
            options: Some(options),
            ..
        }) if state == *shown => *options,
        Ok(ServiceIpcResponse::HostSnapshot { .. }) => return PRELOGIN_EXIT_STATE_CHANGED,
        Ok(_) => return PRELOGIN_EXIT_ERROR,
        Err(code) => return code,
    };
    if was.allow_uac_control == *on {
        return PRELOGIN_EXIT_STATE_CHANGED;
    }
    let request = ServiceIpcRequest::SetHostOptions {
        options: ServiceHostOptions {
            allow_uac_control: *on,
            ..was
        },
        was: Some(was),
        // Somebody can still be faster than this request.
        state: Some(*shown),
    };
    match send(&request) {
        Ok(Some(ServiceIpcResponse::Ack { ok: true, .. })) => PRELOGIN_EXIT_OK,
        Ok(Some(ServiceIpcResponse::Error { message, .. })) if message == STATE_CHANGED_MSG => {
            PRELOGIN_EXIT_STATE_CHANGED
        }
        Ok(Some(ServiceIpcResponse::Error { message, .. }))
            if message.starts_with("Settings saved but worker update unconfirmed")
                || message.ends_with("the settings from before could not be restored") =>
        {
            SETTINGS_PROTECT_EXIT_UNCLEAR
        }
        Ok(Some(ServiceIpcResponse::Error { message, .. })) => settings_protection_exit(&message),
        // It may be stored, and only the worker does not know it.
        Ok(Some(_) | None) => SETTINGS_PROTECT_EXIT_UNCLEAR,
        Err(_) => PRELOGIN_EXIT_SERVICE_UNAVAILABLE,
    }
}

fn settings_protection_exit(message: &str) -> i32 {
    let low = message.to_ascii_lowercase();
    if low.contains("settings recovery incomplete") {
        SETTINGS_PROTECT_EXIT_RECOVERY_INCOMPLETE
    } else if message.contains(RECOVERY_PIN_WORKS_MSG) {
        SETTINGS_PROTECT_EXIT_PIN_WORKS
    } else if low.contains("zero active remote sessions") {
        SETTINGS_PROTECT_EXIT_ACTIVE_SESSION
    } else if low.contains("proof required") {
        SETTINGS_PROTECT_EXIT_PROOF_REQUIRED
    } else if low.contains("revision conflict") {
        SETTINGS_PROTECT_EXIT_REVISION_CONFLICT
    } else if low.contains("settings auth required") {
        SETTINGS_PROTECT_EXIT_AUTH_REQUIRED
    } else if low.contains("unattended pin required") {
        SETTINGS_PROTECT_EXIT_NO_PIN
    } else if low.contains("otp required before enabling") {
        SETTINGS_PROTECT_EXIT_NO_OTP
    } else if low.contains("settings recovery required") {
        SETTINGS_PROTECT_EXIT_RECOVERY_REQUIRED
    } else if low.contains("settings locked") || low.contains("settings blocked during remote") {
        SETTINGS_PROTECT_EXIT_LOCKED
    } else if low.contains("settings protection unavailable") {
        PRELOGIN_EXIT_SERVICE_UNAVAILABLE
    } else if low.contains("administrator") {
        PRELOGIN_EXIT_NOT_ELEVATED
    } else if message.contains(crate::STORED_FILE_IN_USE) {
        SETTINGS_PROTECT_EXIT_FILE_IN_USE
    } else {
        PRELOGIN_EXIT_ERROR
    }
}

/// Validates the 128-bit lowercase hex nonce and builds the private pipe path.
pub fn elevated_ipc_pipe_name(nonce: &str) -> Result<String, i32> {
    if nonce.len() == 32
        && nonce
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    {
        Ok(format!(r"\\.\pipe\TailnetDeskElevated-{nonce}"))
    } else {
        Err(PRELOGIN_EXIT_INVALID_ARGS)
    }
}

/// `--elevated-ipc <32-hex-nonce>`
pub fn parse_elevated_ipc_args(args: &[OsString]) -> Result<String, i32> {
    let [command, nonce] = args else {
        return Err(PRELOGIN_EXIT_INVALID_ARGS);
    };
    if command.to_str() != Some("--elevated-ipc") {
        return Err(PRELOGIN_EXIT_INVALID_ARGS);
    }
    elevated_ipc_pipe_name(nonce.to_str().ok_or(PRELOGIN_EXIT_INVALID_ARGS)?)
}

/// Exhaustive allowlist of service IPC mutations that may be relayed through
/// the elevated `--elevated-ipc` helper after the standard console call receives
/// `ADMIN_REQUIRED`. Dedicated UAC commands and read-only queries stay excluded.
pub fn is_elevated_ipc_allowed(req: &ServiceIpcRequest) -> bool {
    match req {
        // A legacy activation can also replace all the options.
        ServiceIpcRequest::SetHostEnabled {
            enabled: true,
            initial_options: None,
            state: Some(_),
        }
        | ServiceIpcRequest::SetUnattendedPin { .. }
        | ServiceIpcRequest::SetUnattendedAuthMode { .. }
        | ServiceIpcRequest::ConfirmTotpSetup { .. }
        | ServiceIpcRequest::DisableTotp
        | ServiceIpcRequest::ClearSecurityLog { .. } => true,
        ServiceIpcRequest::SetHostEnabled { .. }
        | ServiceIpcRequest::SetDefaultInboundPolicy { .. }
        | ServiceIpcRequest::SetPeerInboundPolicy { .. }
        | ServiceIpcRequest::SetPeerViewOnly { .. }
        | ServiceIpcRequest::SetRememberPolicy { .. }
        | ServiceIpcRequest::RevokeRememberedDevice { .. }
        | ServiceIpcRequest::SetAllowHevc { .. }
        | ServiceIpcRequest::SetAllowHostCurtain { .. }
        | ServiceIpcRequest::SetAutoLockOnDisconnect { .. }
        | ServiceIpcRequest::SetHostDisarmAt { .. }
        | ServiceIpcRequest::SetAllowGhostPointer { .. }
        | ServiceIpcRequest::StartTotpSetup { .. }
        | ServiceIpcRequest::IssueOneTimeCode { .. }
        | ServiceIpcRequest::RevokeOneTimeCode { .. }
        | ServiceIpcRequest::GetStatus
        | ServiceIpcRequest::QueryDesktop
        | ServiceIpcRequest::SendSas { .. }
        | ServiceIpcRequest::GetHostSnapshot
        | ServiceIpcRequest::RespondApproval { .. }
        | ServiceIpcRequest::DisconnectHostSession { .. }
        | ServiceIpcRequest::SetHostPrivacyPaused { .. }
        | ServiceIpcRequest::SetHostOptions { .. }
        | ServiceIpcRequest::SetPeerTagPolicy { .. }
        | ServiceIpcRequest::GetSecurityLog
        | ServiceIpcRequest::GetDiagSummary
        | ServiceIpcRequest::GetTotpStatus
        | ServiceIpcRequest::ListOneTimeCodes
        | ServiceIpcRequest::SetPreLoginAccess { .. }
        | ServiceIpcRequest::RefreshPreLoginStatus
        | ServiceIpcRequest::ConfigureFirewall { .. }
        | ServiceIpcRequest::GetSettingsAccess
        | ServiceIpcRequest::GetSettingsProtection
        | ServiceIpcRequest::SetSettingsProtection { .. }
        | ServiceIpcRequest::UnlockSettings { .. }
        | ServiceIpcRequest::LockSettings
        | ServiceIpcRequest::RecoverSettingsProtection { .. } => false,
    }
}

fn current_process_user_sid() -> Result<String, ServiceError> {
    use windows::{
        core::PWSTR,
        Win32::{
            Foundation::{LocalFree, HLOCAL},
            Security::Authorization::ConvertSidToStringSidW,
        },
    };
    crate::desktop::with_token_user(|user| {
        let mut ptr = PWSTR::null();
        // SAFETY: The token storage is live. Copy the SID before releasing
        // the string allocated by ConvertSidToStringSidW.
        unsafe {
            ConvertSidToStringSidW(user.User.Sid, &mut ptr)?;
            let sid = ptr.to_string();
            let _ = LocalFree(HLOCAL(ptr.0.cast()));
            sid.map_err(|_| ServiceError::AccessDenied("current user SID invalid".into()))
        }
    })?
}

/// Creates a single-instance private pipe restricted to SYSTEM, Administrators,
/// and the calling user so an elevated helper can receive one `ServiceIpcRequest`.
pub fn create_elevated_ipc_pipe(nonce: &str) -> Result<File, ServiceError> {
    let pipe_name = elevated_ipc_pipe_name(nonce)
        .map_err(|_| ServiceError::AccessDenied("invalid elevated IPC nonce".into()))?;
    let sddl = crate::build_pipe_sddl(&PipeSecurityConfig {
        allowed_user_sid: Some(current_process_user_sid()?),
        ..Default::default()
    })?;
    create_worker_pipe(&pipe_name, &sddl)
}

/// The launcher holds the process handle returned by Windows across this
/// exchange. Never send even the first byte to another instance or PID.
/// Before `on_sending` the launcher can still say that no change was requested.
/// Once writing starts, a lost reply must not be treated as a refusal.
pub fn exchange_elevated_ipc(
    pipe: &File,
    request: &ServiceIpcRequest,
    expected_pid: u32,
    accept_stopped: &(dyn Fn() -> bool + Sync),
    io_stopped: &(dyn Fn() -> bool + Sync),
    io_timeout: Duration,
    on_sending: impl FnOnce(),
) -> Result<ServiceIpcResponse, ServiceError> {
    if expected_pid == 0 || !is_elevated_ipc_allowed(request) {
        return Err(ServiceError::AccessDenied(
            "elevated IPC request not allowed".into(),
        ));
    }
    // ShellExecuteEx has already returned from UAC. Only the approved helper's
    // startup and exchange count against this deadline.
    let deadline = Instant::now() + io_timeout;
    let cancel = || io_stopped() || Instant::now() >= deadline;
    accept_worker_pipe_unless(pipe, None, Some(expected_pid), accept_stopped, io_timeout)?;
    // A client can connect before ConnectNamedPipe, completing synchronously
    // without polling cancellation. Check again before sending a credential.
    if accept_stopped() || cancel() {
        return Err(ServiceError::PipeIo("elevated IPC cancelled".into()));
    }
    on_sending();
    pipe_io::write_message(
        pipe,
        cancel,
        Some("elevated IPC cancelled"),
        "incomplete elevated IPC write",
        request,
    )?;
    pipe_io::read_message(
        pipe,
        cancel,
        Some("elevated IPC cancelled"),
        "invalid elevated IPC reply",
        "trailing elevated IPC reply bytes",
    )
}

const ELEVATED_PIPE_TIMEOUT: Duration = Duration::from_secs(5);

fn send_elevated_reply(pipe: &File, reply: &mut ServiceIpcResponse) -> i32 {
    use zeroize::Zeroize;

    let deadline = Instant::now() + ELEVATED_PIPE_TIMEOUT;
    let sent = pipe_io::write_message(
        pipe,
        || Instant::now() >= deadline,
        Some("elevated IPC reply timed out"),
        "incomplete elevated IPC reply",
        reply,
    );
    // The wire buffer is already wiped by pipe_io. Also clear the helper's
    // deserialized credentials, including when the launcher has disconnected.
    match reply {
        ServiceIpcResponse::TotpSetupChallenge {
            secret_base32,
            otpauth_uri,
            qr_svg,
        } => {
            secret_base32.zeroize();
            otpauth_uri.zeroize();
            qr_svg.zeroize();
        }
        ServiceIpcResponse::OneTimeCodeIssuedResponse { issued } => issued.code.zeroize(),
        _ => {}
    }
    match sent {
        Ok(()) => PRELOGIN_EXIT_OK,
        Err(_) => SETTINGS_PROTECT_EXIT_UNCLEAR,
    }
}

fn relay_elevated_ipc(
    pipe_name: &str,
    session: u32,
    forward: impl FnOnce(&ServiceIpcRequest) -> Result<Option<ServiceIpcResponse>, ServiceError>,
) -> i32 {
    use windows::Win32::{Foundation::HANDLE, System::Pipes::GetNamedPipeServerSessionId};

    // The desktop created this one local instance before launching us. Never
    // wait for a replacement. The client handle permits identification only.
    let Ok(pipe) = connect_worker_pipe(pipe_name, false, Duration::ZERO) else {
        return PRELOGIN_EXIT_ERROR;
    };
    let mut server_session = u32::MAX;
    // SAFETY: The connected pipe stays live and the session output is writable.
    let checked =
        unsafe { GetNamedPipeServerSessionId(HANDLE(pipe.as_raw_handle()), &mut server_session) };
    // Windows may have approved a different administrator's credentials in
    // this console session. Never compare their SID to the desktop user's SID.
    if checked.is_err() || server_session != session {
        return PRELOGIN_EXIT_ERROR;
    }

    let deadline = Instant::now() + ELEVATED_PIPE_TIMEOUT;
    let req: crate::requests::PipeRequest = match pipe_io::read_message(
        &pipe,
        || Instant::now() >= deadline,
        Some("elevated IPC timed out"),
        "invalid elevated IPC request",
        "trailing elevated IPC request bytes",
    ) {
        Ok(req) => req,
        Err(_) => return PRELOGIN_EXIT_ERROR,
    };
    if !is_elevated_ipc_allowed(&req.0) {
        return PRELOGIN_EXIT_INVALID_ARGS;
    }
    if Instant::now() >= deadline || !crate::caller::client_waits(&pipe) {
        return PRELOGIN_EXIT_ERROR;
    }
    // Forward once, as this authenticated administrator. The service must
    // still check ownership, settings leases, current session and policy.
    let mut reply = match forward(&req.0) {
        Ok(Some(reply)) => reply,
        Ok(None) => return SETTINGS_PROTECT_EXIT_UNCLEAR,
        Err(_) => return PRELOGIN_EXIT_SERVICE_UNAVAILABLE,
    };
    drop(req);
    send_elevated_reply(&pipe, &mut reply)
}

pub fn run_elevated_ipc_cli(args: &[OsString]) -> i32 {
    let pipe_name = match parse_elevated_ipc_args(args) {
        Ok(name) => name,
        Err(code) => return code,
    };
    if !is_elevated_admin_or_system() {
        return PRELOGIN_EXIT_NOT_ELEVATED;
    }
    if let Err(code) = verify_service_already_running() {
        return code;
    }
    let Some(session) = crate::desktop::current_session() else {
        return PRELOGIN_EXIT_ERROR;
    };
    if matches!(session, 0 | u32::MAX) || session != crate::query_active_console_session_id() {
        return PRELOGIN_EXIT_ERROR;
    }
    relay_elevated_ipc(&pipe_name, session, |req| {
        ServiceIpcClient::default_pipe().request_change(req)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tailnet_desk_protocol::{HostRecovery, HostSettingsScope, DEFAULT_PORT};

    fn os(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn a_recovery_without_an_answer_is_not_reported_as_failed() {
        let name = format!(r"\\.\pipe\TailnetDeskTest-unclear-{}", std::process::id());
        let recover = || {
            let request = ServiceIpcRequest::RecoverSettingsProtection {
                clear_credentials: true,
            };
            change_settings_protection(&ServiceIpcClient::new(name.as_str()), &request)
        };
        assert_eq!(recover(), PRELOGIN_EXIT_SERVICE_UNAVAILABLE);
        let pipe = crate::worker_ipc::create_worker_pipe(&name, "D:P(A;;GA;;;OW)").unwrap();
        let (stop, wait) = (Default::default(), Duration::from_secs(10));
        let exit = thread::scope(|scope| {
            let client = scope.spawn(recover);
            // The service has the request now, and its answer never comes.
            crate::worker_ipc::accept_worker_pipe(&pipe, None, None, &stop, wait).unwrap();
            crate::worker_ipc::recv_worker_message::<serde_json::Value>(&pipe, &stop, Some(wait))
                .unwrap();
            drop(pipe);
            client.join().unwrap()
        });
        assert_eq!(exit, SETTINGS_PROTECT_EXIT_UNCLEAR);
    }

    #[test]
    fn settings_protection_failures_keep_distinct_exit_codes() {
        for (message, code) in [
            (
                &*crate::ServiceError::Win32(RECOVERY_PIN_WORKS_MSG.into()).to_string(),
                SETTINGS_PROTECT_EXIT_PIN_WORKS,
            ),
            (
                "settings recovery incomplete: pin,devices",
                SETTINGS_PROTECT_EXIT_RECOVERY_INCOMPLETE,
            ),
            (
                "Access denied: settings protection unavailable",
                PRELOGIN_EXIT_SERVICE_UNAVAILABLE,
            ),
            (
                "administrator required for host configuration",
                PRELOGIN_EXIT_NOT_ELEVATED,
            ),
            ("revision conflict", SETTINGS_PROTECT_EXIT_REVISION_CONFLICT),
            (
                "settings recovery requires zero active remote sessions",
                SETTINGS_PROTECT_EXIT_ACTIVE_SESSION,
            ),
            (
                "live credential proof required before enabling local settings auth",
                SETTINGS_PROTECT_EXIT_PROOF_REQUIRED,
            ),
            ("settings auth required: pin+otp", 24),
            ("settings auth required: otp", 24),
            (
                "access denied: unattended PIN required for settings auth",
                25,
            ),
            (
                "access denied: OTP required before enabling OTP settings protection",
                26,
            ),
            ("settings recovery required", 27),
            ("settings locked", 28),
            (
                "settings locked: remote session cannot escalate own trust",
                28,
            ),
            ("settings blocked during remote session", 28),
            ("win32 error: a stored file is in use", 35),
            ("something else", PRELOGIN_EXIT_ERROR),
        ] {
            assert_eq!(settings_protection_exit(message), code, "{message}");
        }
    }

    fn snapshot(pin: bool) -> ServiceIpcResponse {
        ServiceIpcResponse::HostSnapshot {
            enabled: false,
            bind_ip: None,
            port: DEFAULT_PORT,
            unattended_pin_configured: pin,
            host_fingerprint_sha256: None,
            allow_uac_control: true,
            allow_host_curtain: false,
            allow_hevc: false,
            active_session: None,
            pending_approvals: Vec::new(),
            recent_receives: Vec::new(),
            device_access: None,
            recovery: HostRecovery::default(),
            pre_login_access_enabled: false,
            settings_scope: HostSettingsScope::User,
            tailscale_unattended: TailscaleUnattendedState::Disabled,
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

    #[test]
    fn parser_accepts_only_fixed_flags_and_rejects_injection() {
        assert_eq!(
            parse_prelogin_args(&os(&["--configure-prelogin", "on"])),
            Ok(PreLoginCliAction::ConfigureOn(None))
        );
        assert_eq!(
            parse_prelogin_args(&os(&["--configure-prelogin", "off"])),
            Ok(PreLoginCliAction::ConfigureOff)
        );
        assert_eq!(
            parse_prelogin_args(&os(&["--enable-tailscale-unattended"])),
            Ok(PreLoginCliAction::EnableTailscaleUnattended)
        );
        // Public parse_prelogin_args preserves its original 3-variant contract.
        assert_eq!(
            parse_prelogin_args(&os(&["--configure-firewall", "on"])),
            Err(PRELOGIN_EXIT_INVALID_ARGS)
        );
        assert_eq!(
            parse_firewall_args(&os(&["--configure-firewall", "on"])),
            Ok(FirewallCliAction::ConfigureOn)
        );
        assert_eq!(
            parse_firewall_args(&os(&["--configure-firewall", "off"])),
            Ok(FirewallCliAction::ConfigureOff(None))
        );
        for bad in [
            &[][..],
            &["--configure-prelogin"],
            &["--configure-prelogin", "on", "--extra"],
            &["--configure-prelogin", "true"],
            &["--configure-firewall"],
            &["--configure-firewall", "on", "100.64.0.1"],
            &["--configure-firewall", "enable"],
            &["--enable-tailscale-unattended", "on"],
            &["--unknown"],
        ] {
            assert_eq!(
                parse_prelogin_args(&os(bad)),
                Err(PRELOGIN_EXIT_INVALID_ARGS)
            );
            assert_eq!(
                parse_firewall_args(&os(bad)),
                Err(PRELOGIN_EXIT_INVALID_ARGS)
            );
        }
    }

    #[test]
    fn non_elevated_caller_is_immediately_rejected() {
        for action in [
            PreLoginCliAction::ConfigureOn(None),
            PreLoginCliAction::ConfigureOff,
            PreLoginCliAction::EnableTailscaleUnattended,
        ] {
            let code = run_prelogin_action(
                action,
                || false,
                || panic!("must not touch SCM"),
                |_| panic!("must not mutate StartType"),
                || panic!("must not touch Tailscale"),
                |_| panic!("must not touch IPC"),
            );
            assert_eq!(code, PRELOGIN_EXIT_NOT_ELEVATED);
        }
    }

    #[test]
    fn configure_on_checks_pin_and_policy_before_mutating_start_type_and_rolls_back_on_error() {
        // 1. Missing PIN fails BEFORE invoking Tailscale OR changing StartType.
        let code = run_prelogin_action(
            PreLoginCliAction::ConfigureOn(None),
            || true,
            || Ok(StartType::Demand),
            |_| panic!("must not mutate StartType before PIN check"),
            || panic!("must not enable Tailscale when PIN is missing"),
            |req| {
                assert_eq!(*req, ServiceIpcRequest::GetHostSnapshot);
                Ok(snapshot(false))
            },
        );
        assert_eq!(code, PRELOGIN_EXIT_PIN_REQUIRED);

        // 2. Policy block returns dedicated exit code BEFORE changing StartType.
        let code = run_prelogin_action(
            PreLoginCliAction::ConfigureOn(None),
            || true,
            || Ok(StartType::Demand),
            |_| panic!("must not mutate StartType when Tailscale policy blocks"),
            || Err(TailnetError::PolicyBlocked("never".into())),
            |req| {
                assert_eq!(*req, ServiceIpcRequest::GetHostSnapshot);
                Ok(snapshot(true))
            },
        );
        assert_eq!(code, PRELOGIN_EXIT_POLICY_BLOCKED);

        // 3. P2-3 + P2-4: Internal storage error mentioning "PIN" returns PRELOGIN_EXIT_ERROR
        //    (NOT PIN_REQUIRED) and rolls back StartType::Auto -> StartType::Demand.
        let mut start_types = Vec::new();
        let mut turned_off = false;
        let code = run_prelogin_action(
            PreLoginCliAction::ConfigureOn(None),
            || true,
            || Ok(StartType::Demand),
            |st| {
                start_types.push(st);
                Ok(())
            },
            || Ok(TailscaleUnattendedState::Enabled),
            |req| match req {
                ServiceIpcRequest::GetHostSnapshot => Ok(snapshot(true)),
                ServiceIpcRequest::SetPreLoginAccess { enabled: false, .. } => {
                    turned_off = true;
                    Ok(ServiceIpcResponse::Ack {
                        ok: true,
                        detail: "disabled".into(),
                    })
                }
                ServiceIpcRequest::SetPreLoginAccess { enabled: true, .. } => {
                    Ok(ServiceIpcResponse::Error {
                        code: ErrorCode::Internal,
                        message: "failed to promote unattended PIN to admin scope".into(),
                    })
                }
                _ => panic!("unexpected IPC"),
            },
        );
        assert_eq!(code, PRELOGIN_EXIT_ERROR);
        assert_eq!(start_types, vec![StartType::Auto, StartType::Demand]);
        assert!(turned_off);

        // 4. Happy path sets StartType::Auto only after PIN + Tailscale checks pass.
        let mut seen = Vec::new();
        start_types.clear();
        let code = run_prelogin_action(
            PreLoginCliAction::ConfigureOn(None),
            || true,
            || Ok(StartType::Demand),
            |st| {
                start_types.push(st);
                Ok(())
            },
            || Ok(TailscaleUnattendedState::Enabled),
            |req| {
                seen.push(req.clone());
                Ok(match req {
                    ServiceIpcRequest::GetHostSnapshot => snapshot(true),
                    ServiceIpcRequest::SetPreLoginAccess { enabled: true, .. } => {
                        ServiceIpcResponse::Ack {
                            ok: true,
                            detail: "ok".into(),
                        }
                    }
                    ServiceIpcRequest::RefreshPreLoginStatus => snapshot(true),
                    _ => ServiceIpcResponse::Error {
                        code: ErrorCode::Internal,
                        message: "unexpected".into(),
                    },
                })
            },
        );
        assert_eq!(code, PRELOGIN_EXIT_OK);
        assert_eq!(start_types, vec![StartType::Auto]);
        assert_eq!(
            seen,
            vec![
                ServiceIpcRequest::GetHostSnapshot,
                ServiceIpcRequest::SetPreLoginAccess {
                    enabled: true,
                    state: None
                },
                ServiceIpcRequest::RefreshPreLoginStatus,
            ]
        );
    }

    #[test]
    fn a_press_that_came_too_late_does_not_turn_hosting_off() {
        use crate::store::{simulated, HostConfig, PreLoginOrigin};
        use crate::store::{SettingsScope, SettingsScope::Admin};
        let dir = std::env::temp_dir().join(format!("tnd-prelogin-{:016x}", rand::random::<u64>()));
        let store = crate::HostStore::for_dir(dir.clone(), false);
        // Alice has turned it on, Bob sits at the PC, and UAC control was taken away since.
        let bob = SettingsScope::Console([2; 32]);
        let console = simulated::Service::start(Some(bob));
        let _registry = simulated::UacControl::start(Some(0));
        let pin = tailnet_desk_tailnet::PinCredential::from_pin("739154").unwrap();
        store.save_pin_in_scope(Admin, &pin).unwrap();
        let stored = HostConfig {
            enabled: true,
            pre_login_access_enabled: true,
            pre_login_origin: Some(PreLoginOrigin::Console([1; 32])),
            pre_login_prev_uac: Some(false),
            options: crate::store::default_host_options(),
        };
        store.save_config_in_scope(Admin, &stored).unwrap();
        let manager = crate::HostManager::new(store.clone());
        let ask = |req: &ServiceIpcRequest| {
            Admin.with_request(|| crate::requests::dispatch_with_manager(req, Some(&manager)))
        };
        let on_show = |answer| match answer {
            Ok(ServiceIpcResponse::HostSnapshot {
                pre_login_access_enabled: false,
                enabled: true,
                state,
                ..
            }) => state,
            other => panic!("{other:?}"),
        };
        let shown = on_show(ask(&ServiceIpcRequest::GetHostSnapshot));
        assert!(shown.is_some());
        let (mut start, mut sent) = (StartType::Demand, 0);
        let code = run_prelogin_action(
            PreLoginCliAction::ConfigureOn(shown),
            || true,
            || Ok(StartType::Demand),
            |st| {
                start = st;
                Ok(())
            },
            || Ok(TailscaleUnattendedState::Enabled),
            |req| {
                if let ServiceIpcRequest::SetPreLoginAccess { .. } = req {
                    sent += 1;
                    // Somebody changes an option a moment before.
                    let first = ServiceIpcRequest::SetAllowHevc { enabled: true };
                    ask(&first).unwrap();
                }
                Ok(ask(req).unwrap())
            },
        );
        assert_eq!(code, PRELOGIN_EXIT_STATE_CHANGED);
        assert_eq!(sent, 1, "no \"off\" follows");
        assert!(start == StartType::Demand);
        on_show(ask(&ServiceIpcRequest::GetHostSnapshot));
        assert!(store.load_config().unwrap().enabled);
        drop(console);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_configure_on_leaves_settings_and_start_type_alike() {
        let error = |code, message: &str| {
            Ok(ServiceIpcResponse::Error {
                code,
                message: message.into(),
            })
        };
        let unconfirmed = || error(ErrorCode::Internal, "Settings saved but unconfirmed");
        let silent = || Err(PRELOGIN_EXIT_SERVICE_UNAVAILABLE);
        let refused = || error(ErrorCode::Unauthorized, "settings locked");
        let too_late = || error(ErrorCode::Internal, STATE_CHANGED_MSG);
        let unclear = PRELOGIN_EXIT_UNCLEAR;
        // The answer to "on", whether it was on before and is on now (None: unknown),
        // whether "off" is confirmed if it is sent (None: it must not be), the exit code,
        // and whether the service goes on starting with Windows.
        for (answer, before, after, off, exit, auto) in [
            (
                unconfirmed(),
                false,
                Some(true),
                None,
                PRELOGIN_EXIT_OK,
                true,
            ),
            (silent(), false, Some(true), None, PRELOGIN_EXIT_OK, true),
            (
                unconfirmed(),
                false,
                Some(false),
                Some(true),
                PRELOGIN_EXIT_ERROR,
                false,
            ),
            (
                unconfirmed(),
                false,
                Some(false),
                Some(false),
                unclear,
                true,
            ),
            (
                silent(),
                false,
                None,
                Some(true),
                PRELOGIN_EXIT_SERVICE_UNAVAILABLE,
                false,
            ),
            (silent(), false, None, Some(false), unclear, true),
            // Somebody turned it off meanwhile, or it cannot be read: not ours to change.
            (
                unconfirmed(),
                true,
                Some(false),
                None,
                PRELOGIN_EXIT_ERROR,
                false,
            ),
            (silent(), true, None, None, unclear, true),
            // A refusal is no success if it was on before, and nothing has to be undone.
            (
                refused(),
                false,
                Some(false),
                None,
                SETTINGS_PROTECT_EXIT_LOCKED,
                false,
            ),
            (
                refused(),
                true,
                Some(true),
                None,
                SETTINGS_PROTECT_EXIT_LOCKED,
                true,
            ),
            // It is the answer to a second try, and the first one had been carried out.
            (refused(), false, Some(true), None, PRELOGIN_EXIT_OK, true),
            // Nobody can tell which: "off" could stop the hosting of another account.
            (refused(), false, None, None, unclear, true),
            (too_late(), false, None, None, unclear, true),
        ] {
            let case = format!("{answer:?} {before} {after:?} {off:?}");
            let state = |on: bool| {
                let mut state = snapshot(true);
                if let ServiceIpcResponse::HostSnapshot {
                    pre_login_access_enabled,
                    ..
                } = &mut state
                {
                    *pre_login_access_enabled = on;
                }
                state
            };
            let mut answer = Some(answer);
            let mut start = StartType::Demand;
            let mut turned_off = false;
            let code = run_prelogin_action(
                PreLoginCliAction::ConfigureOn(None),
                || true,
                || Ok(StartType::Demand),
                |st| {
                    start = st;
                    Ok(())
                },
                || Ok(TailscaleUnattendedState::Enabled),
                |req| match req {
                    ServiceIpcRequest::GetHostSnapshot if answer.is_some() => Ok(state(before)),
                    ServiceIpcRequest::GetHostSnapshot => {
                        after.map(state).ok_or(PRELOGIN_EXIT_SERVICE_UNAVAILABLE)
                    }
                    ServiceIpcRequest::SetPreLoginAccess { enabled: true, .. } => {
                        answer.take().unwrap()
                    }
                    ServiceIpcRequest::SetPreLoginAccess { enabled: false, .. } => {
                        turned_off = true;
                        match off {
                            Some(true) => Ok(ServiceIpcResponse::Ack {
                                ok: true,
                                detail: String::new(),
                            }),
                            _ => silent(),
                        }
                    }
                    _ => panic!("unexpected IPC"),
                },
            );
            assert_eq!((code, turned_off), (exit, off.is_some()), "{case}");
            assert_eq!(start == StartType::Auto, auto, "{case}");
        }
    }

    #[test]
    fn a_state_that_was_not_on_show_changes_neither_tailscale_nor_the_start_type() {
        let number = |state| {
            let mut value = snapshot(true);
            if let ServiceIpcResponse::HostSnapshot { state: s, .. } = &mut value {
                *s = Some(state);
            }
            value
        };
        let on = OsString::from("on");
        let args = |n: &str| ["--configure-prelogin".into(), on.clone(), n.into()];
        let action = parse_prelogin_args(&args("18446744073709551615")).unwrap();
        assert_eq!(action, PreLoginCliAction::ConfigureOn(Some(u64::MAX)));
        for wrong in ["", "-1", "x", "18446744073709551616"] {
            let parsed = parse_prelogin_args(&args(wrong));
            assert_eq!(parsed, Err(PRELOGIN_EXIT_INVALID_ARGS));
        }
        let code = run_prelogin_action(
            action,
            || true,
            || Ok(StartType::Demand),
            |_| panic!("must not touch StartType"),
            || panic!("must not touch Tailscale"),
            |req| {
                assert_eq!(*req, ServiceIpcRequest::GetHostSnapshot);
                Ok(number(1))
            },
        );
        assert_eq!(code, PRELOGIN_EXIT_STATE_CHANGED);

        // It changes later: the start type is put back. If it is on nevertheless, the first
        // answer was lost and it was turned on by this very request.
        for on_now in [false, true] {
            let mut start = StartType::Demand;
            let mut sent = false;
            let code = run_prelogin_action(
                PreLoginCliAction::ConfigureOn(Some(1)),
                || true,
                || Ok(StartType::Demand),
                |st| {
                    start = st;
                    Ok(())
                },
                || Ok(TailscaleUnattendedState::Enabled),
                |req| match req {
                    ServiceIpcRequest::GetHostSnapshot if !sent => Ok(number(1)),
                    ServiceIpcRequest::GetHostSnapshot => {
                        let mut now = number(2);
                        if let ServiceIpcResponse::HostSnapshot {
                            pre_login_access_enabled: on,
                            ..
                        } = &mut now
                        {
                            *on = on_now;
                        }
                        Ok(now)
                    }
                    ServiceIpcRequest::SetPreLoginAccess {
                        enabled: true,
                        state,
                    } => {
                        assert_eq!(*state, Some(1));
                        sent = true;
                        Ok(ServiceIpcResponse::Error {
                            code: ErrorCode::Internal,
                            message: STATE_CHANGED_MSG.into(),
                        })
                    }
                    _ => Ok(ServiceIpcResponse::Ack {
                        ok: true,
                        detail: String::new(),
                    }),
                },
            );
            let (exit, auto) = if on_now {
                (PRELOGIN_EXIT_OK, StartType::Auto)
            } else {
                (PRELOGIN_EXIT_STATE_CHANGED, StartType::Demand)
            };
            assert_eq!(code, exit);
            assert!(start == auto);
        }
    }

    #[test]
    fn the_state_of_the_first_look_goes_along_if_the_app_names_none() {
        for seen in [Some(7), None] {
            let mut sent = None;
            let code = run_prelogin_action(
                PreLoginCliAction::ConfigureOn(None),
                || true,
                || Ok(StartType::Auto),
                |_| panic!("must not touch StartType"),
                || Ok(TailscaleUnattendedState::Enabled),
                |req| {
                    if let ServiceIpcRequest::SetPreLoginAccess { state, .. } = req {
                        sent = Some(*state);
                        return Ok(ServiceIpcResponse::Ack {
                            ok: true,
                            detail: String::new(),
                        });
                    }
                    let mut first = snapshot(true);
                    if let ServiceIpcResponse::HostSnapshot { state, .. } = &mut first {
                        *state = seen;
                    }
                    Ok(first)
                },
            );
            assert_eq!(code, PRELOGIN_EXIT_OK);
            assert_eq!(sent, Some(seen));
        }
    }

    #[test]
    fn a_state_that_cannot_be_read_changes_nothing_before_and_is_unclear_after() {
        let error = || {
            Ok(ServiceIpcResponse::Error {
                code: ErrorCode::Internal,
                message: "failed to read unattended PIN configuration".into(),
            })
        };
        let run = |first_works: bool| {
            let (mut asked, mut start) = (Vec::new(), StartType::Demand);
            let code = run_prelogin_action(
                PreLoginCliAction::ConfigureOn(None),
                || true,
                || Ok(StartType::Demand),
                |st| {
                    start = st;
                    Ok(())
                },
                || {
                    assert!(first_works, "Tailscale was changed");
                    Ok(TailscaleUnattendedState::Enabled)
                },
                |req| {
                    asked.push(req.clone());
                    let mut state = snapshot(true);
                    if let ServiceIpcResponse::HostSnapshot {
                        pre_login_access_enabled,
                        ..
                    } = &mut state
                    {
                        *pre_login_access_enabled = true;
                    }
                    if first_works && asked.len() == 1 {
                        Ok(state)
                    } else {
                        error()
                    }
                },
            );
            (code, asked.len(), start == StartType::Auto)
        };
        assert_eq!(run(false), (PRELOGIN_EXIT_ERROR, 1, false));
        // It was on, the change failed, and nobody can say what is saved now.
        assert_eq!(run(true), (PRELOGIN_EXIT_UNCLEAR, 3, true));
    }

    #[test]
    fn configure_off_never_disables_tailscale_unattended_or_mutates_start_type() {
        let mut seen = Vec::new();
        let code = run_prelogin_action(
            PreLoginCliAction::ConfigureOff,
            || true,
            || Ok(StartType::Auto),
            |_| panic!("configure off must not touch StartType"),
            || panic!("configure off must not touch Tailscale unattended"),
            |req| {
                seen.push(req.clone());
                Ok(ServiceIpcResponse::Ack {
                    ok: true,
                    detail: "disabled".into(),
                })
            },
        );
        assert_eq!(code, PRELOGIN_EXIT_OK);
        assert_eq!(
            seen,
            vec![ServiceIpcRequest::SetPreLoginAccess {
                enabled: false,
                state: None
            }]
        );
        for (message, expected) in [
            ("settings locked", SETTINGS_PROTECT_EXIT_LOCKED),
            (
                "settings auth required: pin",
                SETTINGS_PROTECT_EXIT_AUTH_REQUIRED,
            ),
            (
                "settings recovery required",
                SETTINGS_PROTECT_EXIT_RECOVERY_REQUIRED,
            ),
            (crate::STORED_FILE_IN_USE, SETTINGS_PROTECT_EXIT_FILE_IN_USE),
            ("unexpected failure", PRELOGIN_EXIT_ERROR),
        ] {
            let code = run_prelogin_action(
                PreLoginCliAction::ConfigureOff,
                || true,
                || Ok(StartType::Auto),
                |_| panic!("configure off must not touch StartType"),
                || panic!("configure off must not touch Tailscale unattended"),
                |_| {
                    Ok(ServiceIpcResponse::Error {
                        code: ErrorCode::Unauthorized,
                        message: message.into(),
                    })
                },
            );
            assert_eq!(code, expected, "{message}");
        }
    }

    #[test]
    fn all_exit_codes_are_distinct() {
        let codes = [
            PRELOGIN_EXIT_OK,
            PRELOGIN_EXIT_ERROR,
            PRELOGIN_EXIT_NOT_ELEVATED,
            PRELOGIN_EXIT_SERVICE_UNAVAILABLE,
            PRELOGIN_EXIT_PIN_REQUIRED,
            PRELOGIN_EXIT_POLICY_BLOCKED,
            PRELOGIN_EXIT_TAILSCALE_UNAVAILABLE,
            PRELOGIN_EXIT_INVALID_ARGS,
            FIREWALL_EXIT_FOREIGN_RULE,
            FIREWALL_EXIT_TAILSCALE_OFFLINE,
            FIREWALL_EXIT_UNAUTHORIZED,
            FIREWALL_EXIT_TIMED_OUT,
            FIREWALL_EXIT_OWN_RULE_CHANGED,
            FIREWALL_EXIT_BUSY,
            PRELOGIN_EXIT_UNCLEAR,
            PRELOGIN_EXIT_STATE_CHANGED,
            HOST_OPTION_EXIT_OUTDATED,
            SETTINGS_PROTECT_EXIT_ACTIVE_SESSION,
            SETTINGS_PROTECT_EXIT_PROOF_REQUIRED,
            SETTINGS_PROTECT_EXIT_REVISION_CONFLICT,
            SETTINGS_PROTECT_EXIT_RECOVERY_INCOMPLETE,
            SETTINGS_PROTECT_EXIT_AUTH_REQUIRED,
            SETTINGS_PROTECT_EXIT_NO_PIN,
            SETTINGS_PROTECT_EXIT_NO_OTP,
            SETTINGS_PROTECT_EXIT_RECOVERY_REQUIRED,
            SETTINGS_PROTECT_EXIT_LOCKED,
            SETTINGS_PROTECT_EXIT_UNCLEAR,
            SETTINGS_PROTECT_EXIT_PIN_WORKS,
            SETTINGS_PROTECT_EXIT_FILE_IN_USE,
        ];
        let unique: std::collections::HashSet<i32> = codes.into_iter().collect();
        assert_eq!(unique.len(), codes.len());
    }

    #[test]
    fn firewall_action_enforces_elevation_verifies_ip_and_maps_outcomes() {
        let ready = || ServiceIpcResponse::Status {
            running_as_system: true,
            active_session_id: 1,
            active_desktop: tailnet_desk_protocol::DesktopKind::Default,
            sas_policy_enabled: false,
            allow_uac_control: true,
            version: "1.3.1".into(),
            build_sha: None,
            settings_protection_supported: true,
        };
        let ip = Ipv4Addr::new(100, 64, 0, 9);

        // Non-elevated rejected immediately before touching SCM or IPC.
        assert_eq!(
            run_firewall_action(
                true,
                || false,
                || panic!("must not touch SCM"),
                || panic!("must not touch Tailscale"),
                || panic!("must not query firewall"),
                |_| panic!("must not touch IPC"),
                |_| panic!("must not touch IPC"),
                || false,
                |_| panic!("must go through the service"),
            ),
            PRELOGIN_EXIT_NOT_ELEVATED
        );

        // Stopped service returns SERVICE_UNAVAILABLE without starting or mutating anything.
        assert_eq!(
            run_firewall_action(
                true,
                || true,
                || Err(PRELOGIN_EXIT_SERVICE_UNAVAILABLE),
                || panic!("must not touch Tailscale when service is stopped"),
                || panic!("must not query firewall when service is stopped"),
                |_| panic!("must not touch IPC when service is stopped"),
                |_| panic!("must not touch IPC when service is stopped"),
                || false,
                |_| panic!("must go through the service"),
            ),
            PRELOGIN_EXIT_SERVICE_UNAVAILABLE
        );

        // Exceeded pre-IPC deadline aborts BEFORE sending ConfigureFirewall.
        assert_eq!(
            run_firewall_action(
                true,
                || true,
                || Ok(()),
                || Ok(ip),
                || panic!("online enable must not query existing rule"),
                |_| Ok(ready()),
                |_| panic!("expired helper must not send ConfigureFirewall"),
                || true,
                |_| panic!("must go through the service"),
            ),
            FIREWALL_EXIT_TIMED_OUT
        );

        // Enable while Tailscale is offline fails closed before sending ConfigureFirewall.
        assert_eq!(
            run_firewall_action(
                true,
                || true,
                || Ok(()),
                || Err(TailnetError::TailscaleUnavailable("offline".into())),
                || panic!("enable must not fall back to existing rule"),
                |_| Ok(ready()),
                |_| panic!("must not send ConfigureFirewall when offline"),
                || false,
                |_| panic!("must go through the service"),
            ),
            FIREWALL_EXIT_TAILSCALE_OFFLINE
        );

        // Enable happy path sends exact DEFAULT_PORT and resolved IP once.
        let mut sent = Vec::new();
        assert_eq!(
            run_firewall_action(
                true,
                || true,
                || Ok(()),
                || Ok(ip),
                || panic!("online enable must not query existing rule"),
                |req| {
                    assert_eq!(*req, ServiceIpcRequest::GetStatus);
                    Ok(ready())
                },
                |req| {
                    sent.push(req.clone());
                    Ok(ServiceIpcResponse::Ack {
                        ok: true,
                        detail: "firewall updated".into(),
                    })
                },
                || false,
                |_| panic!("must go through the service"),
            ),
            PRELOGIN_EXIT_OK
        );
        assert_eq!(
            sent,
            vec![ServiceIpcRequest::ConfigureFirewall {
                port: DEFAULT_PORT,
                interface_ip: "100.64.0.9".into(),
                enable: true,
            }]
        );

        // Disable while offline revokes the owned rule.
        assert_eq!(
            run_firewall_action(
                false,
                || true,
                || Ok(()),
                || Err(TailnetError::TailscaleUnavailable("offline".into())),
                || Err(TailnetError::Firewall(
                    "foreign or ambiguous firewall rule".into()
                )),
                |_| Ok(ready()),
                |_| panic!("foreign rule must not be revoked"),
                || false,
                |_| panic!("must go through the service"),
            ),
            FIREWALL_EXIT_FOREIGN_RULE
        );
        let mut revoked = Vec::new();
        assert_eq!(
            run_firewall_action(
                false,
                || true,
                || Ok(()),
                || Err(TailnetError::TailscaleUnavailable("offline".into())),
                || Ok(Some(ip)),
                |_| Ok(ready()),
                |req| {
                    revoked.push(req.clone());
                    Ok(ServiceIpcResponse::Ack {
                        ok: true,
                        detail: "firewall updated".into(),
                    })
                },
                || false,
                |_| panic!("must go through the service"),
            ),
            PRELOGIN_EXIT_OK
        );
        assert_eq!(
            revoked,
            vec![ServiceIpcRequest::ConfigureFirewall {
                port: DEFAULT_PORT,
                interface_ip: "100.64.0.9".into(),
                enable: false,
            }]
        );

        // F-001: Disable while online with a NEW Tailscale IP still revokes the owned rule's OLD IP.
        let new_ip = Ipv4Addr::new(100, 64, 0, 20);
        let mut rotated = Vec::new();
        assert_eq!(
            run_firewall_action(
                false,
                || true,
                || Ok(()),
                || Ok(new_ip),
                || Ok(Some(ip)),
                |_| Ok(ready()),
                |req| {
                    rotated.push(req.clone());
                    Ok(ServiceIpcResponse::Ack {
                        ok: true,
                        detail: "firewall updated".into(),
                    })
                },
                || false,
                |_| panic!("must go through the service"),
            ),
            PRELOGIN_EXIT_OK
        );
        assert_eq!(
            rotated,
            vec![ServiceIpcRequest::ConfigureFirewall {
                port: DEFAULT_PORT,
                interface_ip: "100.64.0.9".into(),
                enable: false,
            }]
        );

        // Unauthorized, foreign-rule, and timed-out pipe responses map to distinct exit codes.
        assert_eq!(
            map_firewall_response(ServiceIpcResponse::Error {
                code: ErrorCode::Unauthorized,
                message: "denied".into(),
            }),
            FIREWALL_EXIT_UNAUTHORIZED
        );
        assert_eq!(
            map_firewall_response(ServiceIpcResponse::Error {
                code: ErrorCode::Internal,
                message: "foreign or ambiguous firewall rule".into(),
            }),
            FIREWALL_EXIT_FOREIGN_RULE
        );
        assert_eq!(
            map_firewall_response(ServiceIpcResponse::Error {
                code: ErrorCode::Internal,
                message: FIREWALL_BUSY.into(),
            }),
            FIREWALL_EXIT_BUSY
        );
        assert_eq!(
            map_firewall_response(ServiceIpcResponse::Error {
                code: ErrorCode::Internal,
                message: FIREWALL_OWN_RULE_CHANGED.into(),
            }),
            FIREWALL_EXIT_OWN_RULE_CHANGED
        );
        assert_eq!(
            map_firewall_response(ServiceIpcResponse::Error {
                code: ErrorCode::Internal,
                message: "firewall update timed out".into(),
            }),
            FIREWALL_EXIT_TIMED_OUT
        );
        assert_eq!(
            map_firewall_response(ServiceIpcResponse::Error {
                code: ErrorCode::Internal,
                message: "Tailscale status or adapter verification failed".into(),
            }),
            FIREWALL_EXIT_TAILSCALE_OFFLINE
        );

        // F-001/F-002: Parser accepts optional validated Tailscale IP for `off` only,
        // and rejects `on <ip>`, invalid IPs, Quad100, and non-CGNAT addresses.
        assert_eq!(
            parse_firewall_args(&["--configure-firewall".into(), "on".into()]),
            Ok(FirewallCliAction::ConfigureOn)
        );
        assert_eq!(
            parse_firewall_args(&["--configure-firewall".into(), "off".into()]),
            Ok(FirewallCliAction::ConfigureOff(None))
        );
        assert_eq!(
            parse_firewall_args(&[
                "--configure-firewall".into(),
                "off".into(),
                "100.64.0.9".into()
            ]),
            Ok(FirewallCliAction::ConfigureOff(Some(ip)))
        );
        for bad in [
            vec!["--configure-firewall", "on", "100.64.0.9"],
            vec!["--configure-firewall", "off", "100.100.100.100"],
            vec!["--configure-firewall", "off", "192.0.2.10"],
            vec!["--configure-firewall", "off", "100.128.0.1"],
            vec!["--configure-firewall", "off", "not-an-ip"],
            vec!["--configure-firewall", "off", "100.64.0.9", "extra"],
        ] {
            let os: Vec<OsString> = bad.into_iter().map(Into::into).collect();
            assert_eq!(parse_firewall_args(&os), Err(PRELOGIN_EXIT_INVALID_ARGS));
        }

        // Offline localized alias with foreign inspection error: fails closed without
        // saved IP, and sends ConfigureFirewall { enable: false } for exact saved IP when provided.
        let offline_foreign = || {
            Err(TailnetError::Firewall(
                "foreign or ambiguous firewall rule".into(),
            ))
        };
        assert_eq!(
            run_firewall_action(
                false,
                || true,
                || Ok(()),
                || Err(TailnetError::TailscaleUnavailable("offline".into())),
                offline_foreign,
                |_| Ok(ready()),
                |_| panic!("must not send IPC without saved IP"),
                || false,
                |_| panic!("must go through the service"),
            ),
            FIREWALL_EXIT_FOREIGN_RULE
        );
        let mut fallback_sent = Vec::new();
        assert_eq!(
            run_firewall_action(
                false,
                || true,
                || Ok(()),
                || Err(TailnetError::TailscaleUnavailable("offline".into())),
                || match offline_foreign() {
                    Ok(v) => Ok(v),
                    Err(_) => Ok(Some(ip)),
                },
                |_| Ok(ready()),
                |req| {
                    fallback_sent.push(req.clone());
                    Ok(ServiceIpcResponse::Ack {
                        ok: true,
                        detail: "firewall updated".into(),
                    })
                },
                || false,
                |_| panic!("must go through the service"),
            ),
            PRELOGIN_EXIT_OK
        );
        assert_eq!(
            fallback_sent,
            vec![ServiceIpcRequest::ConfigureFirewall {
                port: DEFAULT_PORT,
                interface_ip: "100.64.0.9".into(),
                enable: false,
            }]
        );
    }

    #[test]
    fn only_the_service_says_that_there_is_no_firewall_rule() {
        let ip = Ipv4Addr::new(100, 64, 0, 9);
        assert!(tailnet_desk_tailnet::validate_tailscale_ip(NO_RULE_IP).is_ok());
        let none = || Ok(None);
        let ack = || {
            Ok(ServiceIpcResponse::Ack {
                ok: true,
                detail: "firewall updated".into(),
            })
        };
        let refusal = |message: &str| {
            Ok(ServiceIpcResponse::Error {
                code: ErrorCode::Internal,
                message: message.into(),
            })
        };
        let foreign = || refusal("foreign firewall rule");
        // What is found at each look, and what the service answers each time. Offline.
        let close = |looks: Vec<Result<Option<Ipv4Addr>, TailnetError>>,
                     answers: Vec<Result<ServiceIpcResponse, i32>>| {
            let (mut looks, mut answers) = (looks.into_iter(), answers.into_iter());
            let mut asked = Vec::new();
            let code = run_firewall_action(
                false,
                || true,
                || Ok(()),
                || panic!("the address of this PC says nothing about a rule"),
                || looks.next().unwrap(),
                |_| {
                    Ok(ServiceIpcResponse::Status {
                        running_as_system: true,
                        active_session_id: 1,
                        active_desktop: tailnet_desk_protocol::DesktopKind::Default,
                        sas_policy_enabled: false,
                        allow_uac_control: true,
                        version: "1.3.1".into(),
                        build_sha: None,
                        settings_protection_supported: true,
                    })
                },
                |req| {
                    let ServiceIpcRequest::ConfigureFirewall {
                        interface_ip,
                        enable: false,
                        ..
                    } = req
                    else {
                        panic!("{req:?}");
                    };
                    asked.push(interface_ip.parse().unwrap());
                    answers.next().unwrap()
                },
                || false,
                |_| panic!("must go through the service"),
            );
            assert!(looks.next().is_none() && answers.next().is_none());
            (code, asked)
        };
        let once = vec![NO_RULE_IP];
        assert_eq!(
            close(vec![none()], vec![ack()]),
            (PRELOGIN_EXIT_OK, once.clone())
        );
        // It is being added at this moment.
        assert_eq!(
            close(vec![none()], vec![refusal(FIREWALL_BUSY)]),
            (FIREWALL_EXIT_BUSY, once.clone())
        );
        // It was added between the look and the request.
        assert_eq!(
            close(vec![none(), Ok(Some(ip))], vec![foreign(), ack()]),
            (PRELOGIN_EXIT_OK, vec![NO_RULE_IP, ip])
        );
        let not_ours = Err(TailnetError::Firewall("foreign firewall rule".into()));
        assert_eq!(
            close(vec![none(), not_ours], vec![foreign()]),
            (FIREWALL_EXIT_FOREIGN_RULE, once)
        );
    }

    #[test]
    fn a_stopped_service_does_not_keep_the_firewall_port_open() {
        let ip = Ipv4Addr::new(100, 64, 0, 9);
        let close = |existing: Result<Option<Ipv4Addr>, TailnetError>,
                     late: bool,
                     result: Result<(), TailnetError>| {
            let mut removed = Vec::new();
            let mut existing = Some(existing);
            let code = run_firewall_action(
                false,
                || true,
                || Err(PRELOGIN_EXIT_SERVICE_UNAVAILABLE),
                || Err(TailnetError::TailscaleUnavailable("offline".into())),
                || existing.take().unwrap(),
                |_| panic!("the service is stopped"),
                |_| panic!("the service is stopped"),
                || late,
                |ip| {
                    removed.push(ip);
                    result
                },
            );
            (code, removed)
        };
        let foreign = || TailnetError::Firewall("foreign or ambiguous firewall rule".into());
        let changed = || TailnetError::Firewall(FIREWALL_OWN_RULE_CHANGED.into());
        assert_eq!(
            close(Ok(Some(ip)), false, Ok(())),
            (PRELOGIN_EXIT_OK, vec![ip])
        );
        assert_eq!(close(Ok(None), false, Ok(())), (PRELOGIN_EXIT_OK, vec![]));
        assert_eq!(
            close(Err(changed()), false, Ok(())),
            (FIREWALL_EXIT_OWN_RULE_CHANGED, vec![])
        );
        assert_eq!(
            close(Err(foreign()), false, Ok(())),
            (FIREWALL_EXIT_FOREIGN_RULE, vec![])
        );
        assert_eq!(
            close(Ok(Some(ip)), true, Ok(())),
            (FIREWALL_EXIT_TIMED_OUT, vec![])
        );
        assert_eq!(
            close(Ok(Some(ip)), false, Err(changed())),
            (FIREWALL_EXIT_OWN_RULE_CHANGED, vec![ip])
        );
        assert_eq!(
            close(Ok(Some(ip)), false, Err(foreign())),
            (FIREWALL_EXIT_FOREIGN_RULE, vec![ip])
        );
    }

    #[test]
    fn the_option_helper_takes_only_uac_control_and_a_state() {
        let parse = |args: &[&str]| {
            parse_host_option_args(&os(args)).map(|HostOptionChange(on, state)| (on, state))
        };
        let command = "--set-host-option";
        let name = "allowUacControl";
        assert_eq!(parse(&[command, name, "on", "7"]), Ok((true, 7)));
        let most = u64::MAX.to_string();
        assert_eq!(parse(&[command, name, "off", &most]), Ok((false, u64::MAX)));
        for wrong in [
            &[][..],
            &[command],
            &[command, name, "on"],
            &[command, name, "on", "7", "8"],
            &[command, name, "on", "7", "--force"],
            &[command, name, "yes", "7"],
            &[command, name, "on", "s7"],
            &[command, name, "on", "+7"],
            &[command, name, "on", "-7"],
            &[command, name, "on", ""],
            &[command, name, "on", "18446744073709551616"],
            &[command, "shareClipboardToViewer", "on", "7"],
            &[command, "autoCreateVddOnHeadless", "on", "7"],
            &[command, "allowRemoteVddControl", "on", "7"],
            &[command, "cleanupTempVddOnDisconnect", "on", "7"],
            &[command, "allowuaccontrol", "on", "7"],
            &[command, "enabled", "on", "7"],
            &[command, "hostDisarmAtUnix", "on", "7"],
            &["--configure-prelogin", name, "on", "7"],
        ] {
            assert_eq!(parse(wrong), Err(PRELOGIN_EXIT_INVALID_ARGS), "{wrong:?}");
        }
    }

    #[test]
    fn the_option_helper_says_what_became_of_the_change() {
        let shown = |scope, supported, number| {
            let mut reply = snapshot(false);
            if let ServiceIpcResponse::HostSnapshot {
                settings_scope,
                checked_host_options,
                options,
                state,
                ..
            } = &mut reply
            {
                *settings_scope = scope;
                *checked_host_options = supported;
                *options = Some(Box::new(ServiceHostOptions {
                    allow_uac_control: true,
                    ..crate::store::default_host_options()
                }));
                *state = number;
            }
            Ok(reply)
        };
        let change = HostOptionChange(false, 7);
        let none = |_: &ServiceIpcRequest| panic!("sent");
        use HostSettingsScope::{Admin, User};
        for (scope, supported, number, code) in [
            (User, true, Some(7), PRELOGIN_EXIT_STATE_CHANGED),
            (Admin, false, Some(7), HOST_OPTION_EXIT_OUTDATED),
            (Admin, true, Some(8), PRELOGIN_EXIT_STATE_CHANGED),
            (Admin, true, None, PRELOGIN_EXIT_STATE_CHANGED),
        ] {
            let ask = |_: &ServiceIpcRequest| shown(scope, supported, number);
            assert_eq!(change_host_option(&change, ask, none), code);
        }
        let ask = |_: &ServiceIpcRequest| shown(Admin, true, Some(7));
        let same = HostOptionChange(true, 7);
        assert_eq!(
            change_host_option(&same, ask, none),
            PRELOGIN_EXIT_STATE_CHANGED
        );
        let refuse = |message: &str| {
            Ok(Some(ServiceIpcResponse::Error {
                code: ErrorCode::Unauthorized,
                message: message.into(),
            }))
        };
        let run = |answer| change_host_option(&change, ask, |_| answer);
        for (answer, code) in [
            (refuse("settings locked"), SETTINGS_PROTECT_EXIT_LOCKED),
            (
                refuse("settings auth required: pin"),
                SETTINGS_PROTECT_EXIT_AUTH_REQUIRED,
            ),
            (refuse(STATE_CHANGED_MSG), PRELOGIN_EXIT_STATE_CHANGED),
            (
                refuse("Settings saved but worker update unconfirmed. Worker stopped for reload."),
                SETTINGS_PROTECT_EXIT_UNCLEAR,
            ),
            (refuse("anything else"), PRELOGIN_EXIT_ERROR),
            (Ok(None), SETTINGS_PROTECT_EXIT_UNCLEAR),
            (
                Err(crate::ServiceError::PipeIo("test".into())),
                PRELOGIN_EXIT_SERVICE_UNAVAILABLE,
            ),
        ] {
            assert_eq!(run(answer), code);
        }
        // The number is in the request too, because somebody can come in between.
        let sent = std::cell::RefCell::new(None);
        let send = |request: &ServiceIpcRequest| {
            *sent.borrow_mut() = Some(request.clone());
            Ok(Some(ServiceIpcResponse::Ack {
                ok: true,
                detail: String::new(),
            }))
        };
        let code = change_host_option(&change, ask, send);
        assert_eq!(code, PRELOGIN_EXIT_OK);
        let Some(ServiceIpcRequest::SetHostOptions {
            options,
            was: Some(was),
            state: named,
        }) = sent.take()
        else {
            panic!("nothing sent");
        };
        assert_eq!(named, Some(7));
        assert!(!options.allow_uac_control && was.allow_uac_control);
        let only = ServiceHostOptions {
            allow_uac_control: false,
            ..was
        };
        assert_eq!(options, only);
    }

    #[test]
    fn elevated_ipc_args_are_only_a_local_pipe_nonce() {
        let nonce = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            parse_elevated_ipc_args(&os(&["--elevated-ipc", nonce])),
            Ok(format!(r"\\.\pipe\TailnetDeskElevated-{nonce}"))
        );
        for bad in [
            &["--elevated-ipc"][..],
            &["--elevated-ipc", "short"][..],
            &["--elevated-ipc", "0123456789ABCDEF0123456789ABCDEF"][..],
            &["--elevated-ipc", "0123456789abcdef0123456789abcdeg"][..],
            &["--elevated-ipc", r"\\other\pipe\TailnetDeskElevated"][..],
            &["--elevated-ipc", nonce, "extra"][..],
            &["--service", nonce][..],
        ] {
            assert_eq!(
                parse_elevated_ipc_args(&os(bad)),
                Err(PRELOGIN_EXIT_INVALID_ARGS)
            );
        }
    }

    #[test]
    fn elevated_ipc_only_relays_checked_activation_credentials_and_log_clearing() {
        use ServiceIpcRequest as Request;
        for req in [
            Request::SetHostEnabled {
                enabled: true,
                initial_options: None,
                state: Some(7),
            },
            Request::SetUnattendedPin {
                enabled: true,
                pin: Some("123456".into()),
            },
            Request::SetUnattendedPin {
                enabled: false,
                pin: None,
            },
            Request::SetUnattendedAuthMode {
                mode: Default::default(),
            },
            Request::ConfirmTotpSetup {
                secret_base32: String::new(),
                code: String::new(),
                mode: Default::default(),
            },
            Request::DisableTotp,
            Request::ClearSecurityLog {
                actor_label: "tester".into(),
            },
        ] {
            assert!(is_elevated_ipc_allowed(&req));
        }
        for req in [
            Request::SetDefaultInboundPolicy {
                policy: Default::default(),
            },
            Request::SetPeerInboundPolicy {
                network: "office".into(),
                peer_id: "n1".into(),
                peer_name: "desk".into(),
                peer_ip: "100.64.0.1".into(),
                policy: Default::default(),
            },
            Request::SetPeerViewOnly {
                network: "office".into(),
                peer_id: "n1".into(),
                peer_name: "desk".into(),
                peer_ip: "100.64.0.1".into(),
                view_only_only: true,
            },
            Request::SetRememberPolicy { enabled: true },
            Request::RevokeRememberedDevice { id: "n1".into() },
            Request::SetHostEnabled {
                enabled: false,
                initial_options: None,
                state: Some(7),
            },
            Request::SetHostEnabled {
                enabled: false,
                initial_options: None,
                state: None,
            },
            Request::SetAllowHevc { enabled: true },
            Request::SetAllowHostCurtain { enabled: true },
            Request::SetAutoLockOnDisconnect { enabled: true },
            Request::SetHostDisarmAt {
                disarm_at_unix: None,
            },
            Request::SetAllowGhostPointer { enabled: false },
            Request::StartTotpSetup {
                host_label: "desk".into(),
            },
            Request::IssueOneTimeCode {
                ttl_secs: 600,
                view_only: true,
            },
            Request::RevokeOneTimeCode { id: "otc".into() },
            Request::GetHostSnapshot,
            Request::GetSecurityLog,
            Request::ListOneTimeCodes,
            Request::SendSas { session_id: None },
            Request::ConfigureFirewall {
                port: DEFAULT_PORT,
                interface_ip: String::new(),
                enable: true,
            },
            Request::SetHostOptions {
                options: Default::default(),
                was: None,
                state: None,
            },
            Request::SetHostOptions {
                options: ServiceHostOptions {
                    allow_uac_control: true,
                    ..Default::default()
                },
                was: Some(Default::default()),
                state: Some(7),
            },
            Request::SetHostEnabled {
                enabled: true,
                initial_options: Some(Default::default()),
                state: Some(7),
            },
            Request::SetHostEnabled {
                enabled: true,
                initial_options: None,
                state: None,
            },
            Request::SetPreLoginAccess {
                enabled: true,
                state: Some(7),
            },
            Request::RespondApproval {
                request_id: "n1".into(),
                allow: true,
                remember: true,
            },
            Request::UnlockSettings {
                pin: None,
                otp: None,
                pause: None,
            },
            Request::SetSettingsProtection {
                expected_revision: 1,
                remote: Default::default(),
                local: Default::default(),
            },
            Request::RecoverSettingsProtection {
                clear_credentials: true,
            },
            Request::SetPeerTagPolicy {
                policy: Default::default(),
            },
            Request::SetPeerTagPolicy {
                policy: tailnet_desk_protocol::PeerTagPolicy {
                    network: "office".into(),
                    dns_suffix: "office.ts.net".into(),
                    tags: vec!["tag:studio".into()],
                    blocked_tags: vec!["tag:guest".into()],
                    inactive_tags: vec!["tag:studio".into()],
                    disabled: false,
                },
            },
            Request::SetPeerTagPolicy {
                policy: tailnet_desk_protocol::PeerTagPolicy {
                    inactive_tags: vec!["tag:missing".into()],
                    ..Default::default()
                },
            },
        ] {
            assert!(!is_elevated_ipc_allowed(&req));
        }
    }

    fn elevated_pipe() -> (File, String) {
        let nonce = format!("{:032x}", rand::random::<u128>());
        (
            create_elevated_ipc_pipe(&nonce).unwrap(),
            elevated_ipc_pipe_name(&nonce).unwrap(),
        )
    }

    fn elevated_exchange(
        req: &ServiceIpcRequest,
        forward: impl FnOnce(&ServiceIpcRequest) -> Result<Option<ServiceIpcResponse>, ServiceError>
            + Send,
    ) -> (i32, Result<ServiceIpcResponse, ServiceError>) {
        let (pipe, name) = elevated_pipe();
        let session = crate::desktop::current_session().unwrap();
        thread::scope(|scope| {
            let helper = scope.spawn(|| relay_elevated_ipc(&name, session, forward));
            let sending = std::cell::Cell::new(false);
            let reply = exchange_elevated_ipc(
                &pipe,
                req,
                std::process::id(),
                &|| false,
                &|| false,
                ELEVATED_PIPE_TIMEOUT,
                || sending.set(true),
            );
            assert!(sending.get());
            drop(pipe);
            (helper.join().unwrap(), reply)
        })
    }

    #[test]
    fn elevated_ipc_preserves_the_activation_state_and_service_denials() {
        let req = ServiceIpcRequest::SetHostEnabled {
            enabled: true,
            initial_options: None,
            state: Some(7),
        };
        let (exit, reply) = elevated_exchange(&req, |received| {
            assert_eq!(received, &req);
            Ok(Some(ServiceIpcResponse::Error {
                code: ErrorCode::Unauthorized,
                message: "settings auth required: pin".into(),
            }))
        });
        assert_eq!(exit, PRELOGIN_EXIT_OK);
        assert!(matches!(
            reply,
            Ok(ServiceIpcResponse::Error {
                code: ErrorCode::Unauthorized,
                message,
            }) if message == "settings auth required: pin"
        ));
    }

    #[test]
    fn elevated_ipc_returns_the_confirmed_auth_mode_to_the_approved_launcher() {
        use tailnet_desk_protocol::{TotpStatus, UnattendedAuthMode};
        let mode = UnattendedAuthMode::PinAndTotp;
        let req = ServiceIpcRequest::SetUnattendedAuthMode { mode };
        let (exit, reply) = elevated_exchange(&req, |received| {
            assert_eq!(received, &req);
            Ok(Some(ServiceIpcResponse::TotpStatusResponse {
                status: TotpStatus {
                    mode,
                    configured: true,
                    updated_at_unix: Some(100),
                },
            }))
        });
        assert_eq!(exit, PRELOGIN_EXIT_OK);
        assert!(matches!(
            reply,
            Ok(ServiceIpcResponse::TotpStatusResponse { status })
                if status.configured && status.mode == mode
        ));
    }

    #[test]
    fn elevated_ipc_cancelled_accept_releases_the_only_pipe_instance() {
        let nonce = format!("{:032x}", rand::random::<u128>());
        let pipe = create_elevated_ipc_pipe(&nonce).unwrap();
        assert!(create_elevated_ipc_pipe(&nonce).is_err());
        let result = exchange_elevated_ipc(
            &pipe,
            &ServiceIpcRequest::DisableTotp,
            std::process::id(),
            &|| true,
            &|| true,
            ELEVATED_PIPE_TIMEOUT,
            || panic!("cancelled before connecting"),
        );
        assert!(matches!(result, Err(ServiceError::PipeIo(_))));
        drop(pipe);
        assert!(create_elevated_ipc_pipe(&nonce).is_ok());
    }

    #[test]
    fn elevated_ipc_no_answer_after_submission_is_not_a_failed_start() {
        let req = ServiceIpcRequest::DisableTotp;
        let (exit, reply) = elevated_exchange(&req, |_| Ok(None));
        assert_eq!(exit, SETTINGS_PROTECT_EXIT_UNCLEAR);
        assert!(reply.is_err());

        let (exit, reply) = elevated_exchange(&req, |_| Err(ServiceError::PipeSquatted));
        assert_eq!(exit, PRELOGIN_EXIT_SERVICE_UNAVAILABLE);
        assert!(reply.is_err());
    }

    #[test]
    fn elevated_ipc_wrong_pid_or_cancellation_sends_no_pin() {
        for (expected, cancelled) in [
            (std::process::id().wrapping_add(1), false),
            (std::process::id(), true),
        ] {
            let (pipe, name) = elevated_pipe();
            let client = connect_worker_pipe(&name, false, Duration::ZERO).unwrap();
            let result = exchange_elevated_ipc(
                &pipe,
                &ServiceIpcRequest::SetUnattendedPin {
                    enabled: true,
                    pin: Some("123456".into()),
                },
                expected,
                &|| cancelled,
                &|| false,
                ELEVATED_PIPE_TIMEOUT,
                || panic!("unapproved helper must never receive a request"),
            );
            if cancelled {
                assert!(matches!(result, Err(ServiceError::PipeIo(_))));
            } else {
                assert!(matches!(result, Err(ServiceError::AccessDenied(_))));
            }
            drop(pipe);
            let received = pipe_io::read_message::<crate::requests::PipeRequest>(
                &client,
                || true,
                None,
                "invalid",
                "trailing",
            );
            assert!(received.is_err());
        }
    }

    #[test]
    fn elevated_ipc_helper_rejects_a_disallowed_request_even_from_a_connected_desktop() {
        let session = crate::desktop::current_session().unwrap();
        for req in [
            ServiceIpcRequest::GetHostSnapshot,
            ServiceIpcRequest::RevokeOneTimeCode { id: "otc".into() },
        ] {
            let (pipe, name) = elevated_pipe();
            let stop = Default::default();
            thread::scope(|scope| {
                let helper = scope.spawn(|| {
                    relay_elevated_ipc(&name, session, |_| panic!("unexpected forwarded request"))
                });
                crate::worker_ipc::accept_worker_pipe(
                    &pipe,
                    None,
                    Some(std::process::id()),
                    &stop,
                    ELEVATED_PIPE_TIMEOUT,
                )
                .unwrap();
                crate::worker_ipc::send_worker_message(&pipe, &stop, &req, ELEVATED_PIPE_TIMEOUT)
                    .unwrap();
                assert_eq!(helper.join().unwrap(), PRELOGIN_EXIT_INVALID_ARGS);
            });
        }
    }

    #[test]
    fn elevated_ipc_clears_the_challenge_even_when_the_desktop_has_gone() {
        let (pipe, name) = elevated_pipe();
        let client = connect_worker_pipe(&name, false, Duration::ZERO).unwrap();
        drop(pipe);
        let mut reply = ServiceIpcResponse::TotpSetupChallenge {
            secret_base32: "example".into(),
            otpauth_uri: "otpauth://totp/example".into(),
            qr_svg: "<svg>example</svg>".into(),
        };
        assert_eq!(
            send_elevated_reply(&client, &mut reply),
            SETTINGS_PROTECT_EXIT_UNCLEAR
        );
        assert!(matches!(
            reply,
            ServiceIpcResponse::TotpSetupChallenge {
                secret_base32,
                otpauth_uri,
                qr_svg,
            } if secret_base32.is_empty() && otpauth_uri.is_empty() && qr_svg.is_empty()
        ));
    }
}
