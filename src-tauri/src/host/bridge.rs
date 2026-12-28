//! Only host administration crosses the authenticated service pipe.
//! All blocking operations run off the WebView thread and outside the session lock.
use crate::{commands, state::*};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, TryLockError,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tailnet_desk_protocol::{
    AuthMode, DesktopKind, QualityProfile, ServiceHostOptions, ServiceHostSession,
    ServiceIpcRequest as Request, ServiceIpcResponse as Response, ServiceReceiveNotice,
    SettingsProtectionSupport,
};
use tailnet_desk_service::{ServiceIpcClient, STATE_CHANGED_MSG};
use tauri::{AppHandle, Emitter, Manager};
use windows::{
    core::{w, HRESULT, PCWSTR},
    Win32::{
        Foundation::ERROR_SERVICE_DOES_NOT_EXIST,
        System::Services::{
            CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
            SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_PENDING,
            SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STOPPED,
        },
    },
};
use zeroize::Zeroize;

pub(crate) mod options;

pub(crate) const UNAVAILABLE: &str = "[td:service.unavailable] Service unavailable";
const REJECTED: &str = "Host request rejected";
pub(crate) const SERVICE_REJECTED: &str = "[td:service.rejected] Service rejected the request";
/// Also for a file that cannot be read.
pub(crate) const FILE_IN_USE: &str =
    "[td:service.fileInUse] Could not read or save settings. A TailnetDesk file is in use";
pub(crate) const ADMIN_REQUIRED: &str = "[td:host.adminRequired] Administrator access required";
const OWNER_REQUIRED: &str = "[td:host.ownerRequired] Sign in with the original host account";
const NOT_PAUSED: &str = "[td:host.notPaused] The screen is still being shared";
const NOT_RESUMED: &str = "[td:host.notResumed] Screen sharing was not resumed";
const SESSION_OVER: &str = "[td:host.sessionOver] That session is already over";
const MAY_BE_SHARED: &str = "[td:host.mayBeShared] The screen may be shared again";
const NOT_DISCONNECTED: &str = "[td:host.notDisconnected] The remote session is still there";
const NOT_OFF: &str = "[td:host.notOff] Remote access is still on";
/// The request was sent, but nobody could see what it did.
const UNCHECKED: &str = "[td:host.unchecked] The result could not be checked";
/// Nor what became of an answer to a request to connect. That request waits no longer.
const APPROVAL_GONE: &str = "[td:host.approvalGone] The answer was probably carried out";
/// The settings were not saved here, and the service could not be set back.
const OUT_OF_STEP: &str =
    "[td:preferences.outOfStep] Not saved, but the service may use the new settings; change them again";
/// The running service does not support this change with the required permissions.
pub(crate) const SERVICE_OUTDATED: &str =
    "[td:host.serviceOutdated] Update the TailnetDesk service first";
/// Hosting was not turned on, because it would not be what the user saw.
pub(crate) const STATE_CHANGED: &str = "[td:host.stateChanged] The settings have changed";
/// Not `UNAVAILABLE` itself: the service answered, so the cached host snapshot
/// must not be retired as if it had failed.
const PROTECTION_UNAVAILABLE: &str = "[td:service.unavailable] Settings protection unavailable";

pub(crate) fn is_service_running() -> R<bool> {
    service_running()
}

// Only a missing or stopped service permits a local listener. In particular a
// busy pipe, rejected caller or service upgrade must not create a second host.
pub(crate) fn service_running() -> R<bool> {
    running(service_state())
}

/// What Windows says about the service. `None` if it is not installed.
type Said = R<Option<SERVICE_STATUS_CURRENT_STATE>>;

fn running(said: Said) -> R<bool> {
    match said? {
        Some(SERVICE_RUNNING) => Ok(true),
        None | Some(SERVICE_STOPPED) => Ok(false),
        _ => Err(UNAVAILABLE.into()),
    }
}

/// Whether the service may let others in, though it does not answer: Windows reports it as
/// running or starting. `None` if Windows does not say. It can take a while to answer, so
/// never ask on the main thread: the last answer is in `Inner::service_runs`.
pub(crate) fn service_runs() -> Option<bool> {
    runs(&service_state())
}

fn runs(said: &Said) -> Option<bool> {
    match said {
        Ok(Some(SERVICE_RUNNING | SERVICE_START_PENDING)) => Some(true),
        Ok(None | Some(SERVICE_STOPPED)) => Some(false),
        _ => None,
    }
}

fn service_state() -> Said {
    // SAFETY: Query-only handles are closed immediately after their last use.
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
            .map_err(|_| UNAVAILABLE)?;
        let handle = OpenServiceW(scm, w!("TailnetDeskSvc"), SERVICE_QUERY_STATUS);
        let _ = CloseServiceHandle(scm);
        let service = match handle {
            Ok(h) => h,
            Err(e) if e.code() == HRESULT::from_win32(ERROR_SERVICE_DOES_NOT_EXIST.0) => {
                return Ok(None)
            }
            Err(_) => return Err(UNAVAILABLE.into()),
        };
        let mut status = SERVICE_STATUS::default();
        let result = QueryServiceStatus(service, &mut status);
        let _ = CloseServiceHandle(service);
        result.map_err(|_| UNAVAILABLE)?;
        Ok(Some(status.dwCurrentState))
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct Snapshot {
    pub config: HostConfigDto,
    /// The last known one. [`Inner::connection_unchecked`] says whether it is still certain.
    pub session: Option<ServiceHostSession>,
    pub pending: Vec<PendingApprovalDto>,
    pub device_access: Option<tailnet_desk_protocol::DeviceAccess>,
}

impl Snapshot {
    #[cfg(test)]
    fn parse(response: Response, firewall: bool, system: bool) -> R<Self> {
        Self::parse_with_support(response, firewall, system, true)
    }

    fn parse_with_support(
        response: Response,
        firewall: bool,
        system: bool,
        settings_protection_supported: bool,
    ) -> R<Self> {
        let Response::HostSnapshot {
            enabled,
            bind_ip,
            port,
            unattended_pin_configured,
            host_fingerprint_sha256,
            allow_uac_control,
            allow_host_curtain,
            allow_hevc,
            active_session,
            pending_approvals,
            recent_receives: _,
            device_access,
            recovery,
            pre_login_access_enabled,
            settings_scope,
            tailscale_unattended,
            auto_lock_on_disconnect,
            host_disarm_at_unix,
            allow_ghost_pointer,
            totp_status,
            one_time_code_count,
            settings_access,
            options,
            state,
            checked_host_options,
            not_receiving,
        } = response
        else {
            return Err(UNAVAILABLE.into());
        };
        let settings_access = if settings_protection_supported {
            settings_access.map(|b| *b)
        } else {
            Some(tailnet_desk_protocol::SettingsAccessSnapshot {
                support: tailnet_desk_protocol::SettingsProtectionSupport::Unsupported,
                gate: tailnet_desk_protocol::SettingsGateState::Unsupported,
                ..Default::default()
            })
        };
        let mut auth_modes = vec![AuthMode::HostApprovalPopup];
        if unattended_pin_configured {
            auth_modes.push(AuthMode::UnattendedPin);
        }
        // An older service sends neither. `Inner::config` knows what is shown then.
        let (options, state) = match (options, state) {
            (Some(options), Some(state)) => (*options, format!("s{state}")),
            _ => (ServiceHostOptions::default(), "s".into()),
        };
        Ok(Self {
            config: HostConfigDto {
                enabled,
                bind_ip,
                port,
                unattended_pin_configured,
                host_fingerprint_sha256,
                auth_modes,
                require_approval_popup: !unattended_pin_configured,
                firewall_rule_active: firewall,
                firewall_rule_exists: firewall,
                uac_control_ready: system && allow_uac_control,
                allow_uac_control: system && allow_uac_control,
                allow_host_curtain,
                allow_hevc: system && allow_hevc,
                recovery,
                pre_login_access_enabled: system && pre_login_access_enabled,
                settings_scope,
                tailscale_unattended,
                auto_lock_on_disconnect,
                host_disarm_at_unix,
                allow_ghost_pointer,
                totp_status,
                one_time_code_count,
                settings_access,
                connection_unchecked: false,
                maybe_connected: false,
                not_receiving: not_receiving.filter(|_| enabled),
                share_clipboard_to_viewer: options.share_clipboard_to_viewer,
                auto_create_vdd_on_headless: options.auto_create_vdd_on_headless,
                allow_remote_vdd_control: options.allow_remote_vdd_control,
                cleanup_temp_vdd_on_disconnect: options.cleanup_temp_vdd_on_disconnect,
                options_need_confirmation: false,
                checked_host_options,
                state,
            },
            session: active_session,
            device_access: device_access.map(|devices| *devices),
            pending: pending_approvals
                .into_iter()
                .map(|p| PendingApprovalDto {
                    request_id: p.request_id,
                    peer_id: p.peer_id,
                    peer_name: p.peer_name,
                    peer_ip: p.peer_ip,
                    requested_at_unix: p.requested_at_unix,
                    expires_at_tick: p.expires_at_tick,
                    can_remember: p.can_remember,
                    view_only: p.view_only,
                })
                .collect(),
        })
    }

    fn new_approvals<'a>(
        &'a self,
        old: Option<&'a Self>,
    ) -> impl Iterator<Item = &'a PendingApprovalDto> {
        self.pending.iter().filter(move |p| {
            !old.is_some_and(|s| s.pending.iter().any(|prev| prev.request_id == p.request_id))
        })
    }

    /// What is known once the service has stopped hosting but cannot be read.
    fn hosting_ended(&mut self) {
        self.config.enabled = false;
        self.config.bind_ip = None;
        self.config.not_receiving = None;
        self.session = None;
        self.pending.clear();
    }

    /// The service reports settings protection as unavailable if its worker does not
    /// answer, but also if only its store is busy. The address comes from the worker.
    fn worker_silent(&self) -> bool {
        self.session.is_none()
            && self.config.bind_ip.is_none()
            && (self.config.settings_access.as_ref())
                .is_some_and(|access| access.support == SettingsProtectionSupport::Unavailable)
    }

    fn visually_eq(&self, other: &Self) -> bool {
        if self.session != other.session
            || self.pending != other.pending
            || self.device_access != other.device_access
        {
            return false;
        }
        if self.config == other.config {
            return true;
        }
        // `settings_access.host_unix` ticks every second for OTP clock-skew display;
        // keep it updated in `inner.service_host` without triggering UI/tray churn.
        let mut lhs = self.config.clone();
        let mut rhs = other.config.clone();
        if let Some(sa) = &mut lhs.settings_access {
            sa.host_unix = None;
        }
        if let Some(sb) = &mut rhs.settings_access {
            sb.host_unix = None;
        }
        lhs == rhs
    }

    pub fn session_info(&self) -> Option<SessionInfoDto> {
        let s = self.session.as_ref()?;
        let ready = s.active_desktop == DesktopKind::Default
            || (s.active_desktop == DesktopKind::Winlogon
                && self.config.uac_control_ready
                && s.uac_control_active);
        Some(SessionInfoDto {
            is_host: true,
            privacy_paused: s.privacy_paused,
            pause: s.pause,
            host_curtain_active: s.host_curtain_active,
            can_host_curtain: self.config.allow_host_curtain,
            host_curtain_reason: (!self.config.allow_host_curtain).then(|| "disabledByHost".into()),
            session_id: s.session_id.clone(),
            peer_id: s.peer_id.clone(),
            peer_name: s.peer_name.clone(),
            peer_ip: s.peer_ip.clone(),
            state: s.state.clone(),
            view_only: s.view_only,
            active_desktop: s.active_desktop,
            display_state: if ready { "ready" } else { "desktopHeld" }.into(),
            quality: QualityProfile::Auto,
            target_fps: 0,
            active_monitor_id: 0,
            monitors: vec![],
            capabilities: vec![],
            open_monitor_ids: vec![],
            window_monitors: vec![],
            reconnect_attempt: 0,
            reconnect_max: 0,
            reconnect_reason: None,
            uipi_blocked: false,
            can_add_virtual_display: false,
            can_remove_virtual_display: false,
            managed_virtual_ids: vec![],
            video_codec_preference: Default::default(),
            hevc_locked: false,
            vdd_unavailable_reason: None,
            ghost_pointer_enabled: false,
        })
    }
}

fn request(req: &Request) -> R<Response> {
    ServiceIpcClient::default_pipe()
        .request(req)
        .map_err(|_| UNAVAILABLE.into())
}

type Pipe<'a> = &'a mut dyn FnMut(&Request) -> R<Response>;

/// Whether the service, and not another program, answers, and whether it knows the
/// settings protection.
fn authenticate(pipe: Pipe<'_>) -> R<bool> {
    match pipe(&Request::GetStatus)? {
        Response::Status {
            running_as_system: true,
            settings_protection_supported,
            ..
        } => Ok(settings_protection_supported),
        _ => Err(UNAVAILABLE.into()),
    }
}

fn change(pipe: Pipe<'_>, mut req: Request) -> R<bool> {
    let result = pipe(&req);
    scrub(&mut req);
    change_reply(&req, result?)
}

/// A helper exit code alone does not prove the service accepted the change.
/// Both pipes must return the same typed acknowledgement or refusal.
fn change_reply(req: &Request, reply: Response) -> R<bool> {
    match reply {
        Response::Ack { ok: true, .. } | Response::HostSnapshot { .. } => Ok(true),
        Response::Ack { ok: false, .. }
            if matches!(
                req,
                Request::RespondApproval { .. }
                    | Request::DisconnectHostSession { .. }
                    | Request::SetHostPrivacyPaused { .. }
            ) =>
        {
            Ok(false)
        }
        Response::Ack { ok: false, .. } if is_peer_policy(req) => Ok(false),
        Response::Error { code, message } => {
            let error = rejection(req, code, &message);
            if matches!(req, Request::SetPeerTagPolicy { .. })
                && matches!(
                    code,
                    tailnet_desk_protocol::ErrorCode::Unauthorized
                        | tailnet_desk_protocol::ErrorCode::RateLimited
                )
                && !refused_before_saving(error)
            {
                return Err(SERVICE_REJECTED.into());
            }
            // Any other failure may have come after the policy was saved, so it
            // stays `false` and the caller mirrors a stricter policy.
            if is_peer_policy(req) && !refused_before_saving(error) {
                return Ok(false);
            }
            Err(error.into())
        }
        _ => Err(REJECTED.into()),
    }
}

fn is_peer_policy(req: &Request) -> bool {
    matches!(
        req,
        Request::SetPeerInboundPolicy { .. }
            | Request::SetDefaultInboundPolicy { .. }
            | Request::SetPeerTagPolicy { .. }
            | Request::SetPeerViewOnly { .. }
    )
}

/// Whether `error` is a refusal the service issues before it touches its store,
/// so nothing was saved and nothing may be mirrored. A pipe failure or an
/// unknown error is not one: the service may have saved the change first.
pub(crate) fn refused_before_saving(error: &str) -> bool {
    use crate::settings_access as sa;
    [
        ADMIN_REQUIRED,
        OWNER_REQUIRED,
        crate::prelogin::UAC_CANCELLED,
        crate::prelogin::ELEVATION_FAILED,
        crate::prelogin::ELEVATION_OFFLINE,
        PROTECTION_UNAVAILABLE,
        SERVICE_OUTDATED,
        SERVICE_REJECTED,
        STATE_CHANGED,
        crate::device_access::TAG_POLICY_UNAVAILABLE,
        crate::device_access::VIEW_ONLY_KEPT,
        sa::SETTINGS_LOCKED,
        sa::SETTINGS_AUTH_REQUIRED,
        sa::SETTINGS_RATE_LIMITED,
        sa::SETTINGS_RECOVERY_REQUIRED,
    ]
    .contains(&error)
}

/// The service sends `ServiceError::AccessDenied` through its `Display`, which
/// adds this prefix. Settings gate denials arrive without it.
fn denial_reason(message: &str) -> &str {
    message.strip_prefix("access denied: ").unwrap_or(message)
}

/// More can follow the reason, such as that the remembered devices were lost.
fn is_file_in_use(message: &str) -> bool {
    message
        .strip_prefix("win32 error: ")
        .is_some_and(|reason| reason.starts_with(tailnet_desk_service::STORED_FILE_IN_USE))
}

/// Older services required elevation for these changes. A refusal must not
/// trigger a helper or look like a missing service that permits a local write.
fn admin_refusal(req: &Request) -> &'static str {
    match req {
        Request::SetHostOptions {
            options,
            was: Some(was),
            state: Some(_),
        } if options.allow_uac_control != was.allow_uac_control => ADMIN_REQUIRED,
        Request::SetHostEnabled { enabled: false, .. }
        | Request::SetHostOptions { .. }
        | Request::SetAllowHevc { .. }
        | Request::SetAllowHostCurtain { .. }
        | Request::SetAutoLockOnDisconnect { .. }
        | Request::SetHostDisarmAt { .. }
        | Request::SetAllowGhostPointer { .. }
        | Request::SetRememberPolicy { .. }
        | Request::RevokeRememberedDevice { .. }
        | Request::StartTotpSetup { .. }
        | Request::IssueOneTimeCode { .. }
        | Request::RevokeOneTimeCode { .. } => SERVICE_OUTDATED,
        _ if is_peer_policy(req) => SERVICE_OUTDATED,
        // Only the log-specific denial may request elevation for clearing the audit trail.
        Request::ClearSecurityLog { .. } => SERVICE_REJECTED,
        _ => ADMIN_REQUIRED,
    }
}

/// Never forward a service message: only these fixed, reviewed texts reach the UI.
fn rejection(req: &Request, code: tailnet_desk_protocol::ErrorCode, message: &str) -> &'static str {
    use crate::settings_access as sa;
    use tailnet_desk_protocol::ErrorCode;
    match (code, denial_reason(message)) {
        (ErrorCode::Unauthorized, "administrator required for host configuration") => {
            admin_refusal(req)
        }
        (ErrorCode::Unauthorized, "administrator required to clear security log")
            if matches!(req, Request::ClearSecurityLog { .. }) =>
        {
            ADMIN_REQUIRED
        }
        (ErrorCode::Unauthorized, "host configuration belongs to another account") => {
            OWNER_REQUIRED
        }
        (ErrorCode::Internal, "Tailscale is offline or unavailable") => {
            "[td:host.offline] Tailscale is offline"
        }
        (ErrorCode::Internal, "The view-only limit belongs to another tailnet") => {
            crate::device_access::VIEW_ONLY_KEPT
        }
        (_, STATE_CHANGED_MSG) => STATE_CHANGED,
        // It may have carried the command out, or may still do so.
        (ErrorCode::Internal, "host worker did not answer") => UNCHECKED,
        (ErrorCode::Internal, message) if is_file_in_use(message) => FILE_IN_USE,
        (ErrorCode::Unauthorized, "settings blocked during remote session")
        | (ErrorCode::Unauthorized, "settings locked: remote session cannot escalate own trust")
        | (ErrorCode::Unauthorized, "settings locked") => sa::SETTINGS_LOCKED,
        (ErrorCode::Unauthorized, "settings auth required: pin+otp")
        | (ErrorCode::Unauthorized, "settings auth required: pin")
        | (ErrorCode::Unauthorized, "settings auth required: otp") => sa::SETTINGS_AUTH_REQUIRED,
        (ErrorCode::Unauthorized, "invalid settings otp") => sa::SETTINGS_INVALID_OTP,
        (ErrorCode::Unauthorized, "invalid settings credentials") => {
            sa::SETTINGS_INVALID_CREDENTIALS
        }
        (ErrorCode::RateLimited, "settings unlock rate limited") => sa::SETTINGS_RATE_LIMITED,
        (ErrorCode::Unauthorized, "settings recovery required") => sa::SETTINGS_RECOVERY_REQUIRED,
        (ErrorCode::Unauthorized, "settings protection unavailable") => PROTECTION_UNAVAILABLE,
        (ErrorCode::Unauthorized, "settings protection revision conflict") => {
            sa::SETTINGS_REVISION_CONFLICT
        }
        (
            ErrorCode::Unauthorized,
            "live credential proof required before enabling local settings auth",
        ) => sa::SETTINGS_PROOF_REQUIRED,
        (ErrorCode::Unauthorized, "settings recovery requires zero active remote sessions") => {
            sa::SETTINGS_ACTIVE_SESSION
        }
        (ErrorCode::Unauthorized, "local settings auth requires Windows service") => {
            sa::SETTINGS_SERVICE_REQUIRED
        }
        (ErrorCode::Unauthorized, "OTP required before enabling OTP settings protection") => {
            super::security::TOTP_NOT_CONFIGURED
        }
        (ErrorCode::Unauthorized, "unattended PIN required for settings auth") => {
            sa::SETTINGS_PIN_REQUIRED
        }
        _ => REJECTED,
    }
}

/// Wipe every secret a request carries once the pipe has taken its copy.
fn scrub(req: &mut Request) {
    match req {
        Request::SetUnattendedPin {
            pin: Some(value), ..
        } => value.zeroize(),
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

/// A request that answers with its own typed response instead of a host
/// snapshot: the security log, diagnostics, TOTP and one-time codes.
fn ask(pipe: Pipe<'_>, req: &Request) -> R<Response> {
    let settings_supported = authenticate(pipe)?;
    // An older service drops the pipe on a request it cannot decode, which
    // would read as a failing service instead of one without this feature.
    if !settings_supported
        && matches!(
            req,
            Request::GetSettingsAccess
                | Request::GetSettingsProtection
                | Request::SetSettingsProtection { .. }
                | Request::UnlockSettings { .. }
                | Request::LockSettings
                | Request::RecoverSettingsProtection { .. }
        )
    {
        return Err(crate::settings_access::SETTINGS_UNSUPPORTED.into());
    }
    typed_reply(req, pipe(req)?)
}

fn typed_reply(req: &Request, reply: Response) -> R<Response> {
    match reply {
        Response::Error { code, message } => Err(refusal(req, code, &message).into()),
        Response::Ack { ok: false, .. } => Err(SERVICE_REJECTED.into()),
        other => Ok(other),
    }
}

/// Why the service refused a typed request, as one of the fixed texts the UI
/// knows. The request decides how an otherwise anonymous refusal reads.
fn refusal(req: &Request, code: tailnet_desk_protocol::ErrorCode, message: &str) -> &'static str {
    use super::security::{OTC_LIMIT, OTC_LIMIT_OTHERS, TOTP_INVALID, TOTP_NOT_CONFIGURED};
    let known = rejection(req, code, message);
    let denied = code == tailnet_desk_protocol::ErrorCode::Unauthorized;
    if known != REJECTED {
        return known;
    }
    match req {
        Request::ConfirmTotpSetup { .. }
            if denied && message.to_ascii_lowercase().contains("code") =>
        {
            TOTP_INVALID
        }
        Request::SetUnattendedAuthMode { mode }
            if denied && *mode != tailnet_desk_protocol::UnattendedAuthMode::PinOnly =>
        {
            TOTP_NOT_CONFIGURED
        }
        Request::IssueOneTimeCode { .. } => match denial_reason(message) {
            "Too many active one-time codes" => OTC_LIMIT,
            "Too many active one-time codes from other accounts" => OTC_LIMIT_OTHERS,
            _ => SERVICE_REJECTED,
        },
        _ => SERVICE_REJECTED,
    }
}

/// `None` means that no service is installed or it is stopped, so the in-app
/// host store answers. A busy or failing service never falls back to it.
pub(crate) fn query(app: &AppHandle, req: Request) -> R<Option<Response>> {
    query_shown(app, req, None)
}

/// `from_service` is whose settings the page has on show: those of the service or of the app.
/// If the other one would answer by now, nobody is asked. `None` if it does not matter.
pub(crate) fn query_shown(
    app: &AppHandle,
    mut req: Request,
    from_service: Option<bool>,
) -> R<Option<Response>> {
    let result = query_running(app, &req, from_service);
    // Also when the service never saw it: the request may carry an OTP secret.
    scrub(&mut req);
    result
}

fn query_running(
    app: &AppHandle,
    req: &Request,
    from_service: Option<bool>,
) -> R<Option<Response>> {
    let state = app.state::<AppState>();
    let _gate = state.service_gate.lock().map_err(|_| UNAVAILABLE)?;
    ask_shown(service_running()?, from_service, || ask(&mut request, req))
}

/// Only a launcher action can take this path. No service gate is held across
/// UAC, and after a refusal the operation can never move to the local store.
fn retry_as_admin<T>(
    req: &Request,
    ordinary: R<Option<T>>,
    retry: impl FnOnce() -> R<T>,
) -> R<Option<T>> {
    match ordinary {
        Err(error)
            if error == ADMIN_REQUIRED
                && tailnet_desk_service::prelogin::is_elevated_ipc_allowed(req) =>
        {
            retry().map(Some)
        }
        other => other,
    }
}

/// Security log and credential actions return their own typed response. Keep
/// just one copy of the request, even while waiting for Windows confirmation.
pub(crate) fn query_action(app: &AppHandle, mut req: Request) -> R<Option<Response>> {
    let ordinary = query_running(app, &req, None);
    let result = retry_as_admin(&req, ordinary, || {
        let reply = crate::prelogin::run_elevated_ipc_request(&req)?;
        typed_reply(&req, reply)
    });
    scrub(&mut req);
    result
}

/// Refuses if the page has shown the settings of the app and the service runs now, or the
/// other way round.
pub(crate) fn check_shown(runs: bool, from_service: bool) -> R<()> {
    if runs != from_service {
        return Err(crate::settings_access::SETTINGS_REVISION_CONFLICT.into());
    }
    Ok(())
}

fn ask_shown(
    runs: bool,
    from_service: Option<bool>,
    ask: impl FnOnce() -> R<Response>,
) -> R<Option<Response>> {
    from_service.map_or(Ok(()), |shown| check_shown(runs, shown))?;
    runs.then(ask).transpose()
}

/// What a look at the service has shown.
enum Reading {
    /// The service knows its session, or that there is none.
    Known(Snapshot),
    /// It could not be read or could not ask its worker. It may still know its settings.
    Unknown(Option<Snapshot>),
    /// It has stopped hosting, which ends every session, but cannot be read.
    Off,
    /// None is installed, or it is stopped. Its worker ends with it.
    NoService,
}

impl Reading {
    fn of(response: R<Response>, settings_supported: bool) -> Self {
        match response
            .and_then(|r| Snapshot::parse_with_support(r, false, true, settings_supported))
        {
            Ok(snapshot) if snapshot.worker_silent() => Self::Unknown(Some(snapshot)),
            Ok(snapshot) => Self::Known(snapshot),
            Err(_) => Self::Unknown(None),
        }
    }
}

/// The only place that changes what is known about the service. A session ends only if the
/// reading proves it, however often the service could not be read. `sent` means that the
/// reading was to show what a request did. Returns what was on show before, what is now,
/// and whether anybody can see the difference.
fn learn(
    inner: &mut Inner,
    reading: Reading,
    sent: bool,
) -> (Option<Snapshot>, Option<Snapshot>, bool) {
    let old = inner.service_host.clone();
    let was_unchecked = inner.connection_unchecked();
    // The shortcut can have resumed since. "Paused" must not stay on show while the viewer
    // sees the screen again.
    let paused = (old.as_ref().and_then(|s| s.session.as_ref())).is_some_and(|s| s.privacy_paused);
    inner.unread = match reading {
        Reading::Unknown(_) if sent || paused => UNREAD_LIMIT,
        Reading::Unknown(_) => UNREAD_LIMIT.min(inner.unread + 1),
        _ => 0,
    };
    match reading {
        Reading::Known(next) => inner.service_host = Some(next),
        Reading::Unknown(Some(mut next)) => {
            if let Some(last) = &old {
                next.session.clone_from(&last.session);
                next.pending.clone_from(&last.pending);
            }
            inner.service_host = Some(next);
        }
        Reading::Unknown(None) => {}
        Reading::Off => {
            if let Some(shown) = &mut inner.service_host {
                shown.hosting_ended();
            }
        }
        Reading::NoService => inner.service_host = None,
    }
    // Some of it depends on more than the snapshot.
    let config = inner.config();
    if let Some(shown) = &mut inner.service_host {
        shown.config = config;
    }
    let next = inner.service_host.clone();
    let changed = was_unchecked != inner.connection_unchecked()
        || match &next {
            Some(next) => snapshot_changed(old.as_ref(), next),
            None => old.is_some(),
        };
    (old, next, changed)
}

/// The service, for as long as `service_gate` is held. So what is known about it changes
/// and reaches the windows in one step, and in order.
struct Link<'a> {
    state: &'a AppState,
    pipe: Pipe<'a>,
    /// Shows what has changed: the snapshot before and the one now.
    show: &'a mut dyn FnMut(Option<&Snapshot>, Option<&Snapshot>),
    settings_supported: bool,
    /// What is on show may be wrong, so a service that cannot be read is marked at once.
    unsure: bool,
}

impl Link<'_> {
    /// Before anything else is read or asked. The in-app host ends as soon as a service
    /// takes over.
    fn open(&mut self) -> R<()> {
        match authenticate(self.pipe) {
            Ok(supported) => self.settings_supported = supported,
            Err(error) => {
                self.learn(Reading::Unknown(None), false)?;
                return Err(error);
            }
        }
        let mut inner = self.state.lock()?;
        if inner.service_host.is_none() {
            inner.host_generation += 1;
            inner.pin_generation += 1;
            inner.stop_host();
            inner.credential = None;
        }
        Ok(())
    }

    /// `said` is what Windows says about the service. `known` is called first, but only if
    /// that says that it runs: otherwise the request fails or goes to the app itself.
    fn reach<T>(
        &mut self,
        said: Said,
        known: &mut dyn FnMut(),
        op: impl FnOnce(&mut Self) -> R<T>,
    ) -> R<Option<T>> {
        self.hear(runs(&said))?;
        match running(said) {
            Ok(true) => {
                known();
                self.open()?;
                op(self).map(Some)
            }
            Ok(false) => self.learn(Reading::NoService, false).map(|()| None),
            // This does not authorize a fallback listener.
            Err(error) => self.learn(Reading::Unknown(None), false).and(Err(error)),
        }
    }

    /// The tray depends on it even while nothing can be read.
    fn hear(&mut self, runs: Option<bool>) -> R<()> {
        let (before, shown) = {
            let mut inner = self.state.lock()?;
            let before = std::mem::replace(&mut inner.service_runs, runs);
            (before, inner.service_host.clone())
        };
        if before != runs {
            (self.show)(shown.as_ref(), shown.as_ref());
        }
        Ok(())
    }

    fn look(&mut self) -> Reading {
        Reading::of(
            (self.pipe)(&Request::GetHostSnapshot),
            self.settings_supported,
        )
    }

    fn learn(&mut self, reading: Reading, sent: bool) -> R<()> {
        let sent = sent || (self.unsure && matches!(reading, Reading::Unknown(None)));
        let (old, next, changed) = learn(&mut *self.state.lock()?, reading, sent);
        if changed {
            (self.show)(old.as_ref(), next.as_ref());
        }
        Ok(())
    }

    /// Fails only if there was no snapshot at all.
    fn read(&mut self, sent: bool) -> R<()> {
        let reading = self.look();
        let failed = matches!(reading, Reading::Unknown(None));
        self.learn(reading, sent)?;
        if failed {
            return Err(UNAVAILABLE.into());
        }
        Ok(())
    }

    fn shown(&self) -> R<Snapshot> {
        let shown = self.state.lock()?.service_host.clone();
        shown.ok_or_else(|| UNAVAILABLE.into())
    }

    /// The last known session, and whether the last reading knew it.
    fn session(&self) -> R<(Option<ServiceHostSession>, bool)> {
        let inner = self.state.lock()?;
        let session = inner.service_host.as_ref().and_then(|s| s.session.clone());
        Ok((session, inner.unread == 0))
    }
}

pub fn run(
    app: &AppHandle,
    command: impl FnOnce(&Inner) -> Option<Request>,
) -> R<Option<(Snapshot, bool)>> {
    run_inner(app, |link| {
        let ok = refresh(link, command)?;
        Ok((link.shown()?, ok))
    })
}

/// Explicit access-policy and PIN changes. `submitted` is called only after
/// the service has authenticated and any read-only preflight has passed.
pub(crate) fn run_action(
    app: &AppHandle,
    req: &Request,
    submitted: impl FnOnce(),
) -> R<Option<(Snapshot, bool)>> {
    let ordinary = run_inner(app, |link| {
        let ok = refresh_request(link, Some(req), submitted)?;
        checked_snapshot(req, link.shown()?, ok)
    });
    retry_as_admin(req, ordinary, || elevated_snapshot(app, req))
}

pub(crate) fn set_pin(
    app: &AppHandle,
    enabled: bool,
    pin: Option<&str>,
) -> R<Option<(Snapshot, bool)>> {
    let mut req = Request::SetUnattendedPin {
        enabled,
        pin: pin.filter(|_| enabled).map(str::to_owned),
    };
    let result = run_action(app, &req, || ());
    scrub(&mut req);
    result
}

fn elevated_snapshot(app: &AppHandle, req: &Request) -> R<(Snapshot, bool)> {
    let reply = crate::prelogin::run_elevated_ipc_request(req);
    after_helper(req, reply, || {
        run_link(app, true, &mut || (), |link| {
            link.read(true)?;
            link.shown()
        })
    })
}

fn after_helper(
    req: &Request,
    reply: R<Response>,
    read: impl FnOnce() -> R<Option<Snapshot>>,
) -> R<(Snapshot, bool)> {
    let done = match reply {
        Ok(answer) => change_reply(req, answer),
        // No mutation was sent. A second, unrelated read failure must not
        // disarm sessions or replace the reason this action was refused.
        Err(error) if refused_before_saving(&error) => return Err(error),
        Err(error) => Err(error),
    };
    // A timeout or a broken pipe can follow a save. Refresh even then, but
    // never infer success from the mere presence of a host or an existing PIN.
    let now = read();
    let ok = done?;
    checked_snapshot(req, now?.ok_or(UNAVAILABLE)?, ok)
}

fn checked_snapshot(req: &Request, snapshot: Snapshot, ok: bool) -> R<(Snapshot, bool)> {
    match req {
        Request::SetHostEnabled { enabled, .. } if snapshot.config.enabled != *enabled => {
            return Err(if *enabled { STATE_CHANGED } else { NOT_OFF }.into());
        }
        Request::SetUnattendedPin { enabled, .. }
            if snapshot.config.unattended_pin_configured != *enabled =>
        {
            return Err(crate::prelogin::ELEVATION_UNCLEAR.into());
        }
        _ => {}
    }
    Ok((snapshot, ok))
}

/// Turns hosting off without reading anything first: the service does that even
/// while it cannot read its settings and so has no snapshot. `None` means that no
/// service runs. An error can also mean that hosting is off but may come back.
pub fn turn_off(app: &AppHandle) -> R<Option<HostConfigDto>> {
    let sent = ahead_of_others(&app.state::<AppState>().service_gate, || {
        if matches!(service_running(), Ok(true)) {
            let _ = request(&OFF);
            return true;
        }
        false
    });
    let result = turn_off_service(app, switch_off)?;
    if sent == Some(true) && result.is_none() {
        return Err(UNCHECKED.into());
    }
    Ok(result)
}

fn turn_off_service(
    app: &AppHandle,
    stop: impl FnOnce(&mut Link<'_>) -> R<()>,
) -> R<Option<HostConfigDto>> {
    run_inner(app, |link| {
        stop(link)?;
        Ok(link.state.lock()?.config())
    })
}

const OFF: Request = Request::SetHostEnabled {
    enabled: false,
    initial_options: None,
    state: None,
};

/// Another request can hold the gate for many seconds, and may be what "off" has to stop. So
/// `send` it at once then. It is sent again in its turn, which also tells how it went.
fn ahead_of_others<T>(gate: &Mutex<()>, send: impl FnOnce() -> T) -> Option<T> {
    let taken = matches!(gate.try_lock(), Err(TryLockError::WouldBlock));
    taken.then(send)
}

const PAUSE: Request = Request::SetHostPrivacyPaused {
    paused: true,
    session_id: None,
    pause: None,
};

/// A pause does not wait for its turn either: sharing would go on all the while. `true` if a
/// session is paused now. Then it must not be asked for again in its turn, because somebody
/// may have resumed by then. `here` pauses the session of the app itself, if it has one.
fn pause_ahead(
    gate: &Mutex<()>,
    here: impl FnOnce() -> bool,
    runs: impl FnOnce() -> bool,
    pipe: Pipe<'_>,
) -> bool {
    let paused = ahead_of_others(gate, || {
        let here = here();
        here | (runs() && change(pipe, PAUSE) == Ok(true))
    });
    paused == Some(true)
}

/// After a change that may or may not have been made. If the service cannot be read now, its
/// state is unknown until it can be, and not what it was before.
pub fn recheck(app: &AppHandle) -> R<()> {
    run_link(app, true, &mut || (), |link| link.read(false)).map(drop)
}

fn snapshot_changed(old: Option<&Snapshot>, next: &Snapshot) -> bool {
    old.is_none_or(|prev| !prev.visually_eq(next))
}

const RECEIPT_PREFIX: &str = "service-receipt:";

pub(crate) fn acknowledge_receipt(state: &AppState, transfer_id: &str) -> R<()> {
    let id = transfer_id
        .strip_prefix(RECEIPT_PREFIX)
        .ok_or("Not a service receipt")?;
    // An old page can only acknowledge a receipt it was actually sent.
    if let Some((_, shown)) = state
        .lock()?
        .service_receipts
        .iter_mut()
        .find(|(k, _)| k == id)
    {
        *shown = true;
    }
    Ok(())
}

// Uptime is shared across the local IPC boundary. Across a wrap only the
// short forward interval is valid. Older workers supplied no deadline.
fn receipt_time_left(end: Option<u32>, now: u32) -> u32 {
    let Some(end) = end else {
        return ServiceReceiveNotice::LIFETIME_MS;
    };
    let left = end.wrapping_sub(now);
    if left <= ServiceReceiveNotice::LIFETIME_MS {
        left
    } else {
        0
    }
}

// An emit can succeed without a listener during startup or WebView replacement.
// Poll until the launcher acknowledges the rendered card. The app keeps only
// IDs; worker retries retain the original recipient and deadline.
fn publish_receipts(
    state: &AppState,
    response: &mut Response,
    mut emit: impl FnMut(serde_json::Value),
) -> R<()> {
    let Response::HostSnapshot {
        recent_receives, ..
    } = response
    else {
        return Ok(());
    };
    if recent_receives.is_empty() {
        return Ok(());
    }
    // Account for a WebView2 dispatch delayed until restore as well as time
    // already spent in the worker or the pipe.
    let issued_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|time| time.as_millis() as u64);
    let tick = crate::host::ticks();
    let console = tailnet_desk_service::query_active_console_session_id();
    for item in recent_receives.drain(..) {
        let remaining = receipt_time_left(item.expires_at_tick, tick);
        if remaining == 0 {
            continue;
        }
        let mut inner = state.lock()?;
        let receipts = &mut inner.service_receipts;
        let existing = receipts.iter().find(|(id, _)| id == &item.id);
        if let Some((_, true)) = existing {
            continue;
        }
        let event = receipt_event(&item, issued_at, console, remaining);
        if existing.is_none() {
            if receipts.len() == ServiceReceiveNotice::MAX_RECENT {
                receipts.pop_front();
            }
            receipts.push_back((item.id, false));
        }
        drop(inner);
        emit(event);
    }
    Ok(())
}

fn receipt_event(
    receipt: &ServiceReceiveNotice,
    issued_at: Option<u64>,
    console: u32,
    remaining: u32,
) -> serde_json::Value {
    serde_json::json!({
        "isHost": true,
        "direction": "receive",
        "state": "done",
        "serviceReceipt": true,
        "issuedAtUnixMs": issued_at,
        "remainingMs": remaining,
        "consoleSessionId": console,
        "transferId": format!("{RECEIPT_PREFIX}{}", receipt.id),
        "fileName": receipt.saved_name,
        "savedName": receipt.saved_name,
        "bytesSent": receipt.size_bytes,
        "totalBytes": receipt.size_bytes,
    })
}

fn run_inner<T>(app: &AppHandle, op: impl FnOnce(&mut Link<'_>) -> R<T>) -> R<Option<T>> {
    run_link(app, false, &mut || (), op)
}

/// See [`Link::reach`] for `known`.
fn run_link<T>(
    app: &AppHandle,
    unsure: bool,
    known: &mut dyn FnMut(),
    op: impl FnOnce(&mut Link<'_>) -> R<T>,
) -> R<Option<T>> {
    let state = app.state::<AppState>();
    let mut changed = false;
    let mut changed_tags = None;
    let mut observed_tags = None;
    let done = {
        let _gate = state.service_gate.lock().map_err(|_| UNAVAILABLE)?;
        let mut link = Link {
            state: &state,
            pipe: &mut |req| {
                let mut response = request(req)?;
                if matches!(req, Request::GetHostSnapshot) {
                    // A file-in-use reply never replaces the cached snapshot.
                    // Observe it here, even if the display will not change.
                    observed_tags =
                        Some(crate::device_access::ServiceTagCheck::observed(&response));
                    publish_receipts(&state, &mut response, |event| {
                        let _ = app.emit_to("main", "tailnet://file-progress", event);
                    })?;
                }
                Ok(response)
            },
            show: &mut |old, next| {
                changed = true;
                if let Some(policy) = next.and_then(reported_tag_policy) {
                    if old.and_then(reported_tag_policy) != Some(policy) {
                        changed_tags = Some(policy.clone());
                    }
                }
                publish(app, old, next);
            },
            settings_supported: false,
            unsure,
        };
        link.reach(service_state(), known, op)
    };
    // A service policy applies to viewers of this app, too. Do this after
    // dropping both locks, including when a poll observes another console's edit.
    let enforced = observed_tags.map_or(Ok(()), |tags| tags.enforce(app, changed_tags.as_ref()));
    // Reports the newest state, whoever changed it last. It can wait for a file, so the
    // gate must be free.
    if changed {
        commands::host_changed(app);
    }
    let result = done?;
    enforced?;
    Ok(result)
}

fn reported_tag_policy(snapshot: &Snapshot) -> Option<&tailnet_desk_protocol::PeerTagPolicy> {
    let access = snapshot.device_access.as_ref()?;
    (access.peer_tag_policy_supported && access.peer_tag_policy.is_valid())
        .then_some(&access.peer_tag_policy)
}

/// An error means that hosting has stopped, but the service could not store that or finish
/// what belongs to it, that hosting is on, or that nobody knows.
fn switch_off(link: &mut Link<'_>) -> R<()> {
    let mut failed = false;
    let done = change(
        &mut |req| {
            let response = (link.pipe)(req)?;
            // The service stops the worker before it reports such a failure. A
            // request that it refuses gets another code.
            failed = matches!(
                response,
                Response::Error {
                    code: tailnet_desk_protocol::ErrorCode::Internal,
                    ..
                }
            );
            Ok(response)
        },
        OFF,
    );
    let stored = match done {
        _ if failed => Err(super::security::UNAVAILABLE.into()),
        Ok(_) => Ok(()),
        // Without an answer only the state found afterwards tells. That hosting is off does
        // not mean that this was stored.
        Err(error) => {
            let silent = error == UNAVAILABLE;
            let _ = link.read(silent);
            let inner = link.state.lock()?;
            return match (&inner.service_host, inner.unread) {
                _ if !silent => Err(error),
                (Some(shown), 0) if shown.config.enabled => Err(NOT_OFF.into()),
                _ => Err(UNCHECKED.into()),
            };
        }
    };
    // The answer proves that no session is left of the hosting that has stopped.
    let now = match link.look() {
        Reading::Unknown(None) => Reading::Off,
        Reading::Unknown(Some(snapshot)) => Reading::Known(snapshot),
        known => known,
    };
    let on = matches!(&now, Reading::Known(snapshot) if snapshot.config.enabled);
    link.learn(now, false)?;
    stored.and_then(|()| if on { Err(NOT_OFF.into()) } else { Ok(()) })
}

fn refresh(link: &mut Link<'_>, command: impl FnOnce(&Inner) -> Option<Request>) -> R<bool> {
    // Activation is one authorized operation. Polling is always read-only.
    let mut req = command(&*link.state.lock()?);
    let result = refresh_request(link, req.as_ref(), || ());
    if let Some(req) = &mut req {
        scrub(req);
    }
    result
}

fn refresh_request(
    link: &mut Link<'_>,
    req: Option<&Request>,
    submitted: impl FnOnce(),
) -> R<bool> {
    if matches!(req, Some(Request::SetPeerTagPolicy { .. })) {
        // Do not send an unknown operation to a legacy service. A cached
        // snapshot can belong to the service that ran before an upgrade.
        let reading = link.look();
        let checked = match &reading {
            Reading::Known(snapshot) | Reading::Unknown(Some(snapshot)) => {
                if snapshot
                    .device_access
                    .as_ref()
                    .is_some_and(|access| !access.peer_tag_policy_supported)
                {
                    Err(SERVICE_OUTDATED)
                } else {
                    reported_tag_policy(snapshot)
                        .map(|_| ())
                        .ok_or(crate::device_access::TAG_POLICY_UNAVAILABLE)
                }
            }
            _ => Err(crate::device_access::TAG_POLICY_UNAVAILABLE),
        };
        // Even a refused command can reveal another console's new restriction.
        link.learn(reading, false)?;
        checked?;
    }
    let ok = if let Some(req) = req {
        submitted();
        change_reply(req, (link.pipe)(req)?)?
    } else {
        true
    };
    link.read(false)?;
    Ok(ok)
}

fn session_events(
    old: Option<&Snapshot>,
    next: Option<&Snapshot>,
    mut emit: impl FnMut(SessionInfoDto),
) {
    if old.and_then(|s| s.session.as_ref()) != next.and_then(|s| s.session.as_ref())
        || old.map(|s| s.config.allow_host_curtain) != next.map(|s| s.config.allow_host_curtain)
    {
        if let Some(mut ended) = old.and_then(Snapshot::session_info) {
            if next.and_then(|s| s.session.as_ref()).is_none_or(|s| {
                s.peer_id != ended.peer_id
                    || (s.session_id != ended.session_id && s.state != "connected")
            }) {
                ended.state = "disconnected".into();
                emit(ended);
            }
        }
        if let Some(info) = next.and_then(Snapshot::session_info) {
            emit(info);
        }
    }
}

fn publish(app: &AppHandle, old: Option<&Snapshot>, next: Option<&Snapshot>) {
    if let Some(s) = next {
        for p in s.new_approvals(old) {
            let _ = app.emit_to("main", "tailnet://approval-requested", p);
        }
    }
    session_events(old, next, |info| {
        let _ = app.emit_to("main", "tailnet://session-state", info);
    });
}

/// What the clicked item offered. Sharing may have changed since, and a click on "pause"
/// must never resume it.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum PrivacyOffer {
    /// For whoever is connected.
    #[default]
    Pause,
    /// Only for the session that the item was made for, and for the pause that it showed. An
    /// older page does not say which one.
    Resume {
        session_id: String,
        pause: Option<u64>,
    },
}

impl PrivacyOffer {
    /// `None` if nobody is connected. If that is `unchecked`, only a pause is safe to offer:
    /// by now the session may be another one, or not paused any more.
    pub fn of(session: Option<&SessionInfoDto>, unchecked: bool) -> Option<Self> {
        if unchecked {
            return Some(Self::Pause);
        }
        session.map(|live| {
            if live.privacy_paused {
                Self::Resume {
                    session_id: live.session_id.clone(),
                    pause: live.pause,
                }
            } else {
                Self::Pause
            }
        })
    }
}

/// A click on such an item. Made when the click arrives, before anything waits.
pub struct Click {
    offer: PrivacyOffer,
    at: u32,
    /// The pause that the item showed, or else the latest one of that session as far as the
    /// app knew at the click. Only that one may be ended: by the time the service is asked
    /// somebody can have resumed and paused again.
    pause: Option<u64>,
}

static RESUMING: AtomicBool = AtomicBool::new(false);

impl Click {
    /// `None` for a resume while another one waits or runs. That one is enough, and the
    /// later one could undo a pause made in between.
    pub fn new(offer: PrivacyOffer, state: &AppState) -> Option<Self> {
        let resumes = matches!(offer, PrivacyOffer::Resume { .. });
        if resumes && RESUMING.swap(true, Ordering::AcqRel) {
            return None;
        }
        let at = super::hotkey::ticks();
        let mut click = Self {
            offer,
            at,
            pause: None,
        };
        if let PrivacyOffer::Resume { session_id, pause } = &click.offer {
            click.pause = pause.or_else(|| {
                let inner = state.lock().ok()?;
                let live = inner.service_host.as_ref()?.session.as_ref()?;
                live.pause.filter(|_| live.session_id == *session_id)
            });
        }
        Some(click)
    }
}

impl Drop for Click {
    fn drop(&mut self) {
        if matches!(self.offer, PrivacyOffer::Resume { .. }) {
            RESUMING.store(false, Ordering::Release);
        }
    }
}

/// What a click asks for. All but a pause is meant for one session only.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Act<'a> {
    Pause,
    Resume(&'a str),
    Disconnect(&'a str),
}

/// Asks the service for it. The result says whether there is still a session. `pause` is
/// [`Click::pause`].
fn perform(link: &mut Link<'_>, act: Act<'_>, pause: Option<u64>) -> R<bool> {
    let req = match act {
        // Whatever is known, and for whoever is connected: it only takes access away.
        Act::Pause => PAUSE,
        Act::Resume(id) | Act::Disconnect(id) => {
            let _ = link.read(false);
            let (last, known) = link.session()?;
            let same = last.filter(|live| live.session_id == id);
            match (act, same) {
                (Act::Resume(_), _) if !known => return Err(UNAVAILABLE.into()),
                (_, None) => return Err(SESSION_OVER.into()),
                (Act::Resume(_), Some(live)) => {
                    // Sharing that already goes on is not resumed again: that could
                    // interrupt the clipboard.
                    if !live.privacy_paused {
                        return Ok(true);
                    }
                    // It is a later pause, or the click cannot say which one it meant. The
                    // next click knows, because this reading is kept.
                    if live.pause.is_some() && live.pause != pause {
                        return Err(NOT_RESUMED.into());
                    }
                    // Another viewer can take the place of this one before the service acts,
                    // and another pause that of this one.
                    Request::SetHostPrivacyPaused {
                        paused: false,
                        session_id: Some(id.into()),
                        pause,
                    }
                }
                _ => Request::DisconnectHostSession {
                    session_id: Some(id.into()),
                },
            }
        }
    };
    let answer = change(link.pipe, req);
    let accepted = answer == Ok(true);
    // A reason that the user can act on means that nothing was done. What else the service
    // answers does not count, only the state found afterwards does.
    let refused = answer
        .err()
        .filter(|error| ![UNAVAILABLE, REJECTED, UNCHECKED, FILE_IN_USE].contains(&error.as_str()));
    let _ = link.read(refused.is_none());
    if let Some(error) = refused {
        return Err(error);
    }
    let (last, known) = link.session()?;
    let last = last.as_ref();
    // The service agrees to a resume that comes right after the pause, but does nothing. The
    // pause that is still shown says enough.
    if let (Act::Resume(id), Some(live), true) = (act, last, known && accepted) {
        if live.session_id == id && live.privacy_paused {
            return Ok(true);
        }
    }
    judge(
        act,
        last.map(|s| (s.session_id.as_str(), s.privacy_paused)),
        known,
    )
}

/// Answers a request to connect. `None` means that no service runs.
pub fn respond_approval(
    app: &AppHandle,
    request_id: &str,
    allow: bool,
    remember: bool,
) -> R<Option<bool>> {
    run_inner(app, |link| {
        answer_approval(link, request_id, allow, remember)
    })
}

/// `false` means that the request was over before anybody answered it.
fn answer_approval(link: &mut Link<'_>, id: &str, allow: bool, remember: bool) -> R<bool> {
    let req = Request::RespondApproval {
        request_id: id.into(),
        allow,
        remember,
    };
    let answer = change(link.pipe, req);
    let unknown = matches!(&answer, Err(error) if error == UNAVAILABLE || error == UNCHECKED);
    let read = link.read(unknown);
    {
        let answers = &mut link.state.lock()?.unconfirmed_answers;
        if unknown {
            answers.insert(id.into());
        } else if answer == Ok(false) && answers.contains(id) {
            // The answer before this one may be why there is no request any more.
            return Err(APPROVAL_GONE.into());
        } else if answer == Ok(true) {
            answers.remove(id);
        }
    }
    if !unknown {
        return answer;
    }
    // Only a reading that knows the waiting requests can show that this one is gone.
    let known = read.is_ok() && link.session()?.1;
    let waits = link
        .shown()
        .map(|s| s.pending.iter().any(|p| p.request_id == id));
    Err(match waits {
        Ok(false) if known => APPROVAL_GONE,
        _ => UNCHECKED,
    }
    .into())
}

/// What the user is told. `last` is the session, and whether it is paused, that was found
/// after the request. Unless that is `known` it proves nothing.
fn judge(act: Act<'_>, last: Option<(&str, bool)>, known: bool) -> R<bool> {
    let error = match (act, last) {
        (Act::Resume(_), _) if !known => MAY_BE_SHARED,
        _ if !known => UNCHECKED,
        (Act::Pause, Some((_, false))) => NOT_PAUSED,
        (Act::Resume(id), Some((live, paused))) if live == id => {
            if !paused {
                return Ok(true);
            }
            NOT_RESUMED
        }
        (Act::Resume(_), _) => SESSION_OVER,
        (Act::Disconnect(id), Some((live, _))) if live == id => NOT_DISCONNECTED,
        _ => return Ok(last.is_some()),
    };
    Err(error.into())
}

/// The in-app host goes on while the state of the service cannot be read or the service
/// only starts. What takes access away from its session must work then as well: `None`
/// means to carry it out here.
fn unless_in_app(state: &AppState, act: Act<'_>, done: R<Option<bool>>) -> R<Option<bool>> {
    if done.is_err() {
        let inner = state.lock()?;
        // A session can outlast its host for a moment once a service has taken over.
        let live = inner.host_session().filter(|_| inner.host.is_some());
        if live.is_some_and(|live| match act {
            Act::Pause => true,
            Act::Resume(_) => false,
            Act::Disconnect(id) => live.session_id == id,
        }) {
            return Ok(None);
        }
    }
    done
}

/// The tray offers "pause" while this exists.
struct Resuming<'a>(&'a AppHandle);

impl<'a> Resuming<'a> {
    fn new(app: &'a AppHandle) -> Self {
        Self::count(app, |n| n + 1);
        Self(app)
    }

    fn count(app: &AppHandle, change: impl FnOnce(usize) -> usize) {
        if let Ok(mut inner) = app.state::<AppState>().lock() {
            inner.resuming = change(inner.resuming);
        }
        crate::update_tray(app);
    }
}

impl Drop for Resuming<'_> {
    fn drop(&mut self) {
        Self::count(self.0, |n| n.saturating_sub(1));
    }
}

/// Whether there is still a session. If not, there was nothing to pause.
pub fn privacy(app: &AppHandle, click: &Click) -> R<bool> {
    let act = match &click.offer {
        PrivacyOffer::Pause => Act::Pause,
        PrivacyOffer::Resume { session_id, .. } => Act::Resume(session_id),
    };
    if act == Act::Pause
        && pause_ahead(
            &app.state::<AppState>().service_gate,
            || {
                matches!(
                    super::privacy::set_local(app, Some(true), None),
                    Ok(Some(_))
                )
            },
            || matches!(service_running(), Ok(true)),
            &mut request,
        )
    {
        // Only to show it.
        let _ = run_inner(app, |link| link.read(false));
        return Ok(true);
    }
    // Until the service has been read after it.
    let _resuming = matches!(act, Act::Resume(_)).then(|| Resuming::new(app));
    let done = run_inner(app, |link| perform(link, act, click.pause));
    if let Some(connected) = unless_in_app(&app.state::<AppState>(), act, done)? {
        return Ok(connected);
    }
    let session = || -> R<_> {
        let inner = app.state::<AppState>().inner().clone();
        let live = inner.lock()?.host_session().cloned();
        Ok(live.map(|s| (s.session_id, s.privacy_paused)))
    };
    match act {
        Act::Resume(id) => {
            if session()?.is_some_and(|(live, paused)| live == id && paused) {
                // The session is compared once more in the same step that resumes it.
                let state = app.state::<AppState>();
                if !super::privacy::shows(&state, click.pause)? {
                    return Err(NOT_RESUMED.into());
                }
                if super::privacy::too_soon(&state, (id, click.at))? {
                    return Ok(true);
                }
                if let Some(info) = super::privacy::resume(&state, (id, click.at))? {
                    commands::session_changed(app, &info);
                }
            }
        }
        _ => {
            super::privacy::set_local(app, Some(true), None)?;
        }
    }
    let last = session()?;
    judge(
        act,
        last.as_ref().map(|(id, paused)| (id.as_str(), *paused)),
        true,
    )
}

/// Ends the remote session that the clicked item showed, and no other one.
pub fn disconnect(app: &AppHandle, session_id: &str) -> R<bool> {
    let act = Act::Disconnect(session_id);
    let done = run_inner(app, |link| perform(link, act, None));
    if unless_in_app(&app.state::<AppState>(), act, done)?.is_some() {
        return Ok(true);
    }
    let store = crate::device_access::local_store(app).ok();
    let ended = app
        .state::<AppState>()
        .disconnect_host_if(store.as_ref(), |s| s.info.session_id == session_id)?
        .ok_or(SESSION_OVER)?;
    commands::session_changed(app, &ended);
    super::security::disarm_if_due(app);
    Ok(true)
}

/// What the label of the host item in the tray offered when it was clicked.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum HostOffer {
    /// The label only says that remote access is off. It says so as well before the first
    /// status has been read.
    #[default]
    Nothing,
    TurnOff(Hoster),
    EndSession {
        session_id: String,
    },
}

/// Who lets others in. By the time of the click it can be somebody else.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Hoster {
    Service,
    /// The app itself, with the number of that host.
    App {
        generation: u64,
    },
}

/// Turns hosting off unless it is known to be off, which also ends a session that has begun
/// since. That only takes access away, so it is asked for as well if nothing can be read.
fn turn_off_from_tray(link: &mut Link<'_>) -> R<()> {
    if link.read(false).is_ok() && !link.shown()?.config.enabled {
        return Ok(());
    }
    switch_off(link)
}

/// The click does what its label offered, whatever was learned since.
pub fn tray_action(app: &AppHandle, offer: &HostOffer) -> R<()> {
    match offer {
        HostOffer::Nothing => Ok(()),
        HostOffer::EndSession { session_id } => disconnect(app, session_id).map(drop),
        HostOffer::TurnOff(hoster) => {
            let state = app.state::<AppState>();
            let done = turn_off_offered(
                hoster,
                service_state,
                || std::thread::sleep(Duration::from_millis(200)),
                || turn_off_service(app, turn_off_from_tray).map(|config| config.map(drop)),
                |generation| {
                    let store = || crate::device_access::local_store(app);
                    super::turn_off_shown(&state, generation, store)
                },
            );
            commands::host_changed(app);
            done
        }
    }
}

/// `service` turns hosting of the service off and gives `None` if none runs. Then nobody is
/// let in by it any more, and whoever hosts instead was not on offer. A service that starts
/// refuses requests until it runs, so it gets up to ten seconds.
pub(super) fn turn_off_offered(
    hoster: &Hoster,
    mut said: impl FnMut() -> Said,
    mut pause: impl FnMut(),
    service: impl FnOnce() -> R<Option<()>>,
    local: impl FnOnce(u64) -> R<()>,
) -> R<()> {
    match *hoster {
        Hoster::App { generation } => local(generation),
        Hoster::Service => {
            for _ in 0..50 {
                if !matches!(said(), Ok(Some(SERVICE_START_PENDING))) {
                    break;
                }
                pause();
            }
            service().map(drop)
        }
    }
}

fn poll_delay(hidden: bool, unread: bool, snapshot: Option<&Snapshot>) -> Duration {
    // A listening service reports new approvals only through GetHostSnapshot.
    // While connected the worker rejects concurrent attempts. A reconnecting
    // peer can request fresh approval, so keep the short interval then too.
    let idle = snapshot.is_none_or(|s| {
        s.pending.is_empty()
            && (!s.config.enabled || s.session.as_ref().is_some_and(|v| v.state == "connected"))
    });
    Duration::from_secs(if hidden && idle && !unread { 5 } else { 1 })
}

pub fn start(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            let handle = app.clone();
            let delay = tauri::async_runtime::spawn_blocking(move || {
                let Ok(result) = run(&handle, |_| None) else {
                    return Duration::from_secs(1);
                };
                let hidden = handle
                    .get_webview_window("main")
                    .is_some_and(|window| window.is_visible().ok() == Some(false));
                let state = handle.state::<AppState>();
                let unread = state.lock().is_ok_and(|inner| inner.unread > 0);
                poll_delay(
                    hidden,
                    unread,
                    result.as_ref().map(|(snapshot, _)| snapshot),
                )
            })
            .await
            .unwrap_or(Duration::from_secs(1));
            tokio::time::sleep(delay).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use tailnet_desk_protocol::{ServiceApprovalItem, DEFAULT_PORT};

    /// Runs `op` as `run_inner` does while a service runs. Also returns the session events.
    fn linked<T>(
        state: &AppState,
        pipe: Pipe<'_>,
        op: impl FnOnce(&mut Link<'_>) -> R<T>,
    ) -> (R<T>, Vec<(String, String)>) {
        let mut events = Vec::new();
        let mut link = Link {
            state,
            pipe,
            show: &mut |old, next| {
                session_events(old, next, |s| events.push((s.session_id, s.state)));
            },
            settings_supported: false,
            unsure: false,
        };
        let done = link.open().and_then(|()| op(&mut link));
        (done, events)
    }

    /// The snapshot before and after it, too.
    fn refresh(
        state: &AppState,
        command: impl FnOnce(&Inner) -> Option<Request>,
        pipe: Pipe<'_>,
    ) -> R<(Option<Snapshot>, Snapshot, bool)> {
        let old = state.lock().unwrap().service_host.clone();
        let (next, ok) = linked(state, pipe, |link| {
            let ok = super::refresh(link, command)?;
            Ok((link.shown()?, ok))
        })
        .0?;
        Ok((old, next, ok))
    }

    fn response(policy: bool, requests: &[&str]) -> Response {
        Response::HostSnapshot {
            enabled: true,
            bind_ip: Some("100.64.0.1".into()),
            port: DEFAULT_PORT,
            unattended_pin_configured: true,
            host_fingerprint_sha256: Some("f".repeat(64)),
            allow_uac_control: policy,
            allow_host_curtain: false,
            allow_hevc: false,
            active_session: Some(ServiceHostSession {
                privacy_paused: false,
                pause: None,
                host_curtain_active: false,
                session_id: "remote".into(),
                peer_id: "peer".into(),
                peer_name: "Remote".into(),
                peer_ip: "100.64.0.2".into(),
                state: "connected".into(),
                view_only: false,
                active_desktop: DesktopKind::Winlogon,
                uac_control_active: true,
                origin_auth_mode: None,
                otp_verified: false,
            }),
            device_access: None,
            recovery: Default::default(),
            pre_login_access_enabled: false,
            settings_scope: Default::default(),
            tailscale_unattended: Default::default(),
            auto_lock_on_disconnect: true,
            host_disarm_at_unix: Some(1_900_000_000),
            allow_ghost_pointer: false,
            totp_status: None,
            one_time_code_count: 2,
            settings_access: None,
            options: Some(Default::default()),
            state: Some(1),
            checked_host_options: true,
            not_receiving: None,
            recent_receives: Vec::new(),
            pending_approvals: requests
                .iter()
                .map(|id| ServiceApprovalItem {
                    request_id: (*id).into(),
                    peer_id: "p".into(),
                    peer_name: "P".into(),
                    peer_ip: "100.64.0.3".into(),
                    requested_at_unix: 1,
                    expires_at_tick: None,
                    can_remember: false,
                    view_only: false,
                })
                .collect(),
        }
    }

    #[test]
    fn connected_replacement_suppresses_disconnect() {
        let old = Snapshot::parse(response(true, &[]), true, true).unwrap();
        let mut next = old.clone();
        next.session.as_mut().unwrap().session_id = "new".into();
        let mut events = Vec::new();
        session_events(Some(&old), Some(&next), |s| {
            events.push((s.session_id, s.state))
        });
        assert_eq!(events, [("new".into(), "connected".into())]);
        events.clear();
        session_events(Some(&next), None, |s| events.push((s.session_id, s.state)));
        assert_eq!(events, [("new".into(), "disconnected".into())]);
    }

    #[test]
    fn connected_replacement_by_another_peer_emits_both_transitions() {
        let old = Snapshot::parse(response(true, &[]), true, true).unwrap();
        let mut next = old.clone();
        let session = next.session.as_mut().unwrap();
        session.session_id = "new".into();
        session.peer_id = "other".into();
        let mut events = Vec::new();
        session_events(Some(&old), Some(&next), |s| {
            events.push((s.peer_id, s.session_id, s.state))
        });
        assert_eq!(
            events,
            [
                ("peer".into(), "remote".into(), "disconnected".into()),
                ("other".into(), "new".into(), "connected".into()),
            ]
        );
    }

    #[test]
    fn only_hidden_inactive_or_busy_hosts_without_pending_prompts_poll_less_often() {
        let fast = Duration::from_secs(1);
        let slow = Duration::from_secs(5);
        assert_eq!(poll_delay(false, false, None), fast);
        assert_eq!(poll_delay(true, false, None), slow);
        let mut s = Snapshot::parse(response(false, &["new"]), false, true).unwrap();
        assert_eq!(poll_delay(true, false, Some(&s)), fast);
        s.pending.clear();
        assert_eq!(poll_delay(false, false, Some(&s)), fast);
        assert_eq!(poll_delay(true, false, Some(&s)), slow);
        // What could not be read is looked at again soon.
        assert_eq!(poll_delay(true, true, Some(&s)), fast);
        assert_eq!(poll_delay(true, true, None), fast);
        s.session.as_mut().unwrap().state = "reconnecting".into();
        assert_eq!(poll_delay(true, false, Some(&s)), fast);
        s.session = None;
        assert_eq!(poll_delay(true, false, Some(&s)), fast);
        s.config.enabled = false;
        assert_eq!(poll_delay(true, false, Some(&s)), slow);
    }

    #[test]
    fn service_privacy_and_curtain_are_not_inferred_from_uac() {
        let mut value = response(false, &[]);
        let Response::HostSnapshot {
            allow_host_curtain,
            allow_hevc,
            active_session: Some(session),
            ..
        } = &mut value
        else {
            panic!()
        };
        assert!(!*allow_hevc);
        *allow_host_curtain = true;
        *allow_hevc = true;
        session.privacy_paused = true;
        let snapshot = Snapshot::parse(value, false, true).unwrap();
        let info = snapshot.session_info().unwrap();
        assert!(
            snapshot.config.allow_host_curtain
                && snapshot.config.allow_hevc
                && info.is_host
                && info.privacy_paused
                && info.can_host_curtain
        );
        assert!(!info.host_curtain_active && !snapshot.config.allow_uac_control);
        let state = AppState::default();
        let mut inner = state.lock().unwrap();
        assert!(!inner.config().allow_hevc);
        inner.service_host = Some(snapshot);
        assert!(inner.config().allow_host_curtain && inner.config().allow_hevc);
        assert!(!change(
            &mut |_| Ok(Response::Ack {
                ok: false,
                detail: String::new()
            }),
            Request::SetHostPrivacyPaused {
                paused: true,
                session_id: None,
                pause: None,
            }
        )
        .unwrap());
    }

    #[test]
    fn polling_is_read_only_and_mutations_refresh_after_ack() {
        let state = AppState::default();
        let mut sent = Vec::new();
        let mut pipe = |req: &Request| {
            assert!(state.lock().is_ok());
            sent.push(req.clone());
            Ok(match req {
                Request::GetStatus => Response::Status {
                    running_as_system: true,
                    active_session_id: 1,
                    active_desktop: DesktopKind::Default,
                    sas_policy_enabled: false,
                    version: "0.6.0".into(),
                    allow_uac_control: false,
                    build_sha: None,
                    settings_protection_supported: true,
                },
                Request::GetHostSnapshot => response(false, &[]),
                _ => Response::Ack {
                    ok: true,
                    detail: String::new(),
                },
            })
        };
        state.lock().unwrap().unread = 2;
        refresh(&state, |_| None, &mut pipe).unwrap();
        assert_eq!(state.lock().unwrap().unread, 0);
        refresh(
            &state,
            |_| {
                Some(Request::SetHostEnabled {
                    enabled: true,
                    initial_options: None,
                    state: Some(1),
                })
            },
            &mut pipe,
        )
        .unwrap();
        assert!(matches!(
            sent.as_slice(),
            [
                Request::GetStatus,
                Request::GetHostSnapshot,
                Request::GetStatus,
                Request::SetHostEnabled {
                    enabled: true,
                    initial_options: None,
                    state: Some(1),
                },
                Request::GetHostSnapshot
            ]
        ));
        assert!(state.lock().unwrap().host.is_none());
    }

    #[test]
    fn activation_failure_explains_ownership_without_exposing_service_text() {
        use tailnet_desk_protocol::ErrorCode;
        for (message, code) in [
            (
                "administrator required for host configuration",
                "host.adminRequired",
            ),
            (
                "host configuration belongs to another account",
                "host.ownerRequired",
            ),
        ] {
            let error = change(
                &mut |_| {
                    Ok(Response::Error {
                        code: ErrorCode::Unauthorized,
                        message: message.into(),
                    })
                },
                Request::SetHostEnabled {
                    enabled: true,
                    initial_options: None,
                    state: None,
                },
            )
            .unwrap_err();
            assert!(error.starts_with(&format!("[td:{code}]")));
            assert!(!error.contains(message));
        }
    }

    /// The text the running service puts on the pipe for a denial (`requests::authorized`).
    fn denied_by_service(reason: &str) -> Response {
        Response::Error {
            code: tailnet_desk_protocol::ErrorCode::Unauthorized,
            message: tailnet_desk_service::ServiceError::AccessDenied(reason.into()).to_string(),
        }
    }

    #[test]
    fn legacy_code_denials_never_retry_or_fall_back() {
        for req in [
            Request::RevokeOneTimeCode { id: "otc".into() },
            Request::IssueOneTimeCode {
                ttl_secs: 600,
                view_only: false,
            },
            Request::StartTotpSetup {
                host_label: "desk".into(),
            },
        ] {
            for (message, expected) in [
                (
                    "administrator required for host configuration",
                    SERVICE_OUTDATED,
                ),
                ("settings locked", crate::settings_access::SETTINGS_LOCKED),
                (
                    "settings auth required: otp",
                    crate::settings_access::SETTINGS_AUTH_REQUIRED,
                ),
                (
                    "host configuration belongs to another account",
                    OWNER_REQUIRED,
                ),
            ] {
                let answer = typed_reply(&req, denied_by_service(message)).map(Some);
                let error = retry_as_admin(&req, answer, || panic!("unexpected UAC")).unwrap_err();
                assert_eq!(error, expected);
                assert!(refused_before_saving(&error));
            }
        }
    }

    #[test]
    fn only_the_log_specific_denial_can_elevate_a_clear_request() {
        let clear = Request::ClearSecurityLog {
            actor_label: "user".into(),
        };
        let reason = "administrator required to clear security log";
        for reply in [
            denied_by_service("administrator required for host configuration"),
            denied_by_service("settings locked"),
            denied_by_service("settings auth required: otp"),
            denied_by_service("host configuration belongs to another account"),
            Response::Error {
                code: tailnet_desk_protocol::ErrorCode::Internal,
                message: reason.into(),
            },
        ] {
            let answer = typed_reply(&clear, reply).map(Some);
            assert!(retry_as_admin(&clear, answer, || panic!("unexpected UAC")).is_err());
        }
        let answer = typed_reply(&clear, denied_by_service(reason)).map(Some);
        let cancelled =
            retry_as_admin(
                &clear,
                answer,
                || Err(crate::prelogin::UAC_CANCELLED.into()),
            );
        assert_eq!(cancelled.unwrap_err(), crate::prelogin::UAC_CANCELLED);
    }

    #[test]
    fn only_a_typed_administrator_denial_can_retry_an_explicit_change() {
        let req = Request::DisableTotp;
        let admin = "administrator required for host configuration";
        let never = || -> R<Response> { panic!("unexpected UAC") };
        for reply in [
            denied_by_service("administrator required to clear security log"),
            denied_by_service("administrator required"),
            denied_by_service("host configuration belongs to another account"),
            denied_by_service("settings auth required: pin"),
            Response::Error {
                code: tailnet_desk_protocol::ErrorCode::Internal,
                message: admin.into(),
            },
        ] {
            let answer = typed_reply(&req, reply).map(Some);
            assert!(retry_as_admin(&req, answer, never).is_err());
        }
        let read = Request::GetSecurityLog;
        assert_eq!(
            retry_as_admin(&read, Err(ADMIN_REQUIRED.into()), never).unwrap_err(),
            ADMIN_REQUIRED
        );
        let answer = typed_reply(&req, denied_by_service(admin)).map(Some);
        let cancel = || Err(crate::prelogin::UAC_CANCELLED.into());
        let cancelled = retry_as_admin(&req, answer, cancel).unwrap_err();
        assert_eq!(cancelled, crate::prelogin::UAC_CANCELLED);
        assert!(refused_before_saving(&cancelled));
        assert!(refused_before_saving(crate::prelogin::ELEVATION_OFFLINE));
        assert!(!refused_before_saving(crate::prelogin::ELEVATION_UNCLEAR));
    }

    #[test]
    fn peer_tag_policy_denials_never_launch_a_helper_or_allow_mirroring() {
        let policy = tailnet_desk_protocol::PeerTagPolicy {
            network: "office".into(),
            dns_suffix: "office.ts.net".into(),
            tags: vec!["tag:studio".into()],
            ..Default::default()
        };
        assert!(policy.is_valid());
        let req = Request::SetPeerTagPolicy { policy };
        for (reason, expected) in [
            (
                "administrator required for host configuration",
                SERVICE_OUTDATED,
            ),
            (
                "host configuration belongs to another account",
                OWNER_REQUIRED,
            ),
            (
                "settings auth required: otp",
                crate::settings_access::SETTINGS_AUTH_REQUIRED,
            ),
            ("settings locked", crate::settings_access::SETTINGS_LOCKED),
        ] {
            let denied = change_reply(&req, denied_by_service(reason)).map(Some);
            let error = retry_as_admin(&req, denied, || panic!("unexpected UAC")).unwrap_err();
            assert_eq!(error, expected);
            assert!(refused_before_saving(&error));
        }
    }

    const ON: Request = Request::SetHostEnabled {
        enabled: true,
        initial_options: None,
        state: Some(1),
    };

    #[test]
    fn elevated_changes_that_were_never_sent_do_not_reconcile_an_unrelated_snapshot() {
        for error in [
            SERVICE_OUTDATED,
            crate::prelogin::UAC_CANCELLED,
            crate::prelogin::ELEVATION_OFFLINE,
            crate::prelogin::ELEVATION_FAILED,
        ] {
            let result = after_helper(&ON, Err(error.into()), || panic!("nothing was sent"));
            assert_eq!(result.err().unwrap(), error);
        }
    }

    #[test]
    fn elevated_changes_need_both_an_ack_and_a_fresh_matching_reading() {
        let accepted = || {
            Ok(Response::Ack {
                ok: true,
                detail: String::new(),
            })
        };
        let on = || Snapshot::parse(response(false, &[]), false, true).map(Some);
        assert_eq!(
            after_helper(&ON, accepted(), || Ok(None)).err().unwrap(),
            UNAVAILABLE
        );
        let off = || {
            let mut shown = response(false, &[]);
            if let Response::HostSnapshot { enabled, .. } = &mut shown {
                *enabled = false;
            }
            Snapshot::parse(shown, false, true).map(Some)
        };
        assert_eq!(
            after_helper(&ON, accepted(), off).err().unwrap(),
            STATE_CHANGED
        );
        let remove = Request::SetUnattendedPin {
            enabled: false,
            pin: None,
        };
        assert_eq!(
            after_helper(&remove, accepted(), on).err().unwrap(),
            crate::prelogin::ELEVATION_UNCLEAR
        );
        let mut refreshed = false;
        let error = crate::prelogin::ELEVATION_UNCLEAR;
        let result = after_helper(&ON, Err(error.into()), || {
            refreshed = true;
            on()
        });
        assert!(refreshed);
        assert_eq!(result.err().unwrap(), error);
    }

    #[test]
    fn service_formatted_denials_keep_their_code() {
        let admin = "administrator required for host configuration";
        let protect = Request::RecoverSettingsProtection {
            clear_credentials: false,
        };
        let mut pipe = |req: &Request| {
            Ok(match req {
                Request::GetStatus => status(),
                _ => denied_by_service(admin),
            })
        };
        // Settings protection uses a dedicated helper, not the generic relay.
        let set = Request::SetSettingsProtection {
            expected_revision: 1,
            remote: Default::default(),
            local: Default::default(),
        };
        for req in [&set, &protect] {
            assert_eq!(ask(&mut pipe, req).unwrap_err(), ADMIN_REQUIRED);
        }
        for req in [
            Request::SetUnattendedPin {
                enabled: false,
                pin: None,
            },
            ON,
        ] {
            assert_eq!(
                change(&mut |_| Ok(denied_by_service(admin)), req).unwrap_err(),
                ADMIN_REQUIRED
            );
        }
        for req in [
            Request::SetRememberPolicy { enabled: true },
            Request::RevokeRememberedDevice { id: "n1".into() },
        ] {
            let error = change(&mut |_| Ok(denied_by_service(admin)), req).unwrap_err();
            assert_eq!(error, SERVICE_OUTDATED);
            assert!(refused_before_saving(&error));
        }
        assert_eq!(
            rejection(
                &protect,
                tailnet_desk_protocol::ErrorCode::Unauthorized,
                "access denied: not for display"
            ),
            REJECTED
        );
    }

    #[test]
    fn refused_inbound_policy_reports_why_and_is_not_mirrored() {
        let requests = [
            Request::SetPeerInboundPolicy {
                network: "home.ts.net".into(),
                peer_id: "peer-1".into(),
                peer_name: "OFFICE".into(),
                peer_ip: "100.64.1.2".into(),
                policy: tailnet_desk_protocol::PeerInboundPolicy::Blocked,
            },
            Request::SetDefaultInboundPolicy {
                policy: tailnet_desk_protocol::DefaultInboundPolicy::AllowlistOnly,
            },
            Request::SetPeerViewOnly {
                network: "home.ts.net".into(),
                peer_id: "peer-1".into(),
                peer_name: "OFFICE".into(),
                peer_ip: "100.64.1.2".into(),
                view_only_only: true,
            },
        ];
        for (reason, code) in [
            (
                "administrator required for host configuration",
                "host.serviceOutdated",
            ),
            (
                "host configuration belongs to another account",
                "host.ownerRequired",
            ),
            ("settings locked", "settings.locked"),
            ("settings auth required: pin", "settings.authRequired"),
            ("settings recovery required", "settings.recoveryRequired"),
            ("settings protection unavailable", "service.unavailable"),
        ] {
            for req in &requests {
                let error =
                    change(&mut |_| Ok(denied_by_service(reason)), req.clone()).unwrap_err();
                assert!(error.starts_with(&format!("[td:{code}]")), "{error}");
                assert!(refused_before_saving(&error));
                assert_ne!(error, UNAVAILABLE);
            }
        }
        // These may follow a save, so the caller still mirrors a stricter policy.
        for req in &requests {
            let late = || denied_by_service("Peer access policy unavailable");
            assert!(!change(&mut |_| Ok(late()), req.clone()).unwrap());
        }
        for error in [UNAVAILABLE, REJECTED, "pipe closed"] {
            assert!(!refused_before_saving(error));
        }
    }

    #[test]
    fn peer_tag_policy_file_errors_are_not_legacy_unrestricted_snapshots() {
        use crate::device_access::{ServiceTagCheck, TAG_POLICY_UNAVAILABLE};
        use tailnet_desk_protocol::ErrorCode;
        let file_error = Response::Error {
            code: ErrorCode::Internal,
            message: format!("win32 error: {}", tailnet_desk_service::STORED_FILE_IN_USE),
        };
        let mut snapshot = response(true, &[]);
        for answer in [&file_error, &snapshot] {
            assert_eq!(
                ServiceTagCheck::observed(answer)
                    .check(|| unreachable!())
                    .unwrap_err(),
                TAG_POLICY_UNAVAILABLE
            );
        }
        if let Response::HostSnapshot { device_access, .. } = &mut snapshot {
            *device_access = Some(Box::default());
        }
        ServiceTagCheck::observed(&snapshot)
            .check(|| Ok(Default::default()))
            .unwrap();
        assert!(ServiceTagCheck::observed(&snapshot)
            .check(|| Err(FILE_IN_USE.into()))
            .is_err());
        if let Response::HostSnapshot { device_access, .. } = &mut snapshot {
            let access = device_access.as_mut().unwrap();
            access.peer_tag_policy_supported = true;
            access.peer_tag_policy.network = "unconfirmed".into();
        }
        assert_eq!(
            ServiceTagCheck::observed(&snapshot)
                .check(|| unreachable!())
                .unwrap_err(),
            TAG_POLICY_UNAVAILABLE
        );
    }

    #[test]
    fn peer_tag_policy_checks_fresh_support_before_sending_even_a_clear() {
        let service = |supported| {
            let mut snapshot = response(true, &[]);
            if let Response::HostSnapshot { device_access, .. } = &mut snapshot {
                *device_access = Some(Box::new(tailnet_desk_protocol::DeviceAccess {
                    peer_tag_policy_supported: supported,
                    ..Default::default()
                }));
            }
            snapshot
        };
        let state = AppState::default();
        let command = |_: &Inner| {
            Some(Request::SetPeerTagPolicy {
                policy: Default::default(),
            })
        };
        for (answer, expected) in [
            (Ok(service(false)), SERVICE_OUTDATED),
            (
                Ok(response(true, &[])),
                crate::device_access::TAG_POLICY_UNAVAILABLE,
            ),
            (
                Err(UNAVAILABLE.into()),
                crate::device_access::TAG_POLICY_UNAVAILABLE,
            ),
        ] {
            state.lock().unwrap().service_host =
                Some(Snapshot::parse(service(true), false, true).unwrap());
            let failed = refresh(&state, command, &mut |req| match req {
                Request::GetStatus => Ok(status()),
                Request::GetHostSnapshot => answer.clone(),
                _ => panic!("sent an unverified change"),
            });
            let error = failed.err().unwrap();
            assert_eq!(error, expected);
            assert!(refused_before_saving(&error));
        }
        let mut sent = 0;
        let (_, _, ok) = refresh(&state, command, &mut |req| {
            Ok(match req {
                Request::GetStatus => status(),
                Request::GetHostSnapshot => service(true),
                Request::SetPeerTagPolicy { .. } => {
                    sent += 1;
                    Response::Ack {
                        ok: true,
                        detail: String::new(),
                    }
                }
                _ => unreachable!(),
            })
        })
        .unwrap();
        assert!(ok);
        assert_eq!(sent, 1);
    }

    #[test]
    fn peer_tag_policy_denials_are_not_mirrored_but_worker_failures_may_follow_a_save() {
        let request = || Request::SetPeerTagPolicy {
            policy: Default::default(),
        };
        for reason in [
            "settings locked: remote session cannot escalate own trust",
            "settings auth required: pin",
            "host configuration belongs to another account",
            "unknown denial",
        ] {
            let error = change(&mut |_| Ok(denied_by_service(reason)), request()).unwrap_err();
            assert!(refused_before_saving(&error));
        }
        assert!(!change(
            &mut |_| Ok(Response::Error {
                code: tailnet_desk_protocol::ErrorCode::Internal,
                message: "host worker did not answer".into(),
            }),
            request(),
        )
        .unwrap());
    }

    #[test]
    fn a_view_only_limit_that_the_service_cannot_lift_is_named() {
        let lift = || Request::SetPeerViewOnly {
            network: "new.ts.net".into(),
            peer_id: "n1".into(),
            peer_name: "pc".into(),
            peer_ip: "100.64.1.2".into(),
            view_only_only: false,
        };
        let answer = |message: &str| {
            let response = Response::Error {
                code: tailnet_desk_protocol::ErrorCode::Internal,
                message: message.into(),
            };
            change(&mut |_| Ok(response.clone()), lift())
        };
        let kept = answer("The view-only limit belongs to another tailnet").unwrap_err();
        assert_eq!(kept, crate::device_access::VIEW_ONLY_KEPT);
        // Nothing was saved, so there is nothing to repeat for hosting by the app.
        assert!(refused_before_saving(&kept));
        // Any other failure may have come after the change.
        assert_eq!(answer("failed to update device access"), Ok(false));
    }

    #[test]
    fn unverified_status_and_denied_requests_never_report_success() {
        let state = AppState::default();
        assert!(
            refresh(&state, |_| panic!("unauthenticated command"), &mut |_| Ok(
                response(true, &[])
            ))
            .is_err()
        );
        let mut denied = |_: &Request| {
            Ok(Response::Error {
                code: tailnet_desk_protocol::ErrorCode::Unauthorized,
                message: "not for display".into(),
            })
        };
        for req in [
            Request::DisconnectHostSession { session_id: None },
            Request::SetUnattendedPin {
                enabled: false,
                pin: None,
            },
            Request::SetHostEnabled {
                enabled: true,
                initial_options: None,
                state: None,
            },
            Request::RespondApproval {
                request_id: "a".into(),
                allow: true,
                remember: false,
            },
            Request::SetHostOptions {
                options: Default::default(),
                was: None,
                state: None,
            },
        ] {
            assert_eq!(
                change(&mut denied, req).unwrap_err(),
                "Host request rejected"
            );
        }
    }

    #[test]
    fn off_does_not_wait_for_another_request() {
        let gate = Mutex::new(());
        let mut sent = 0;
        ahead_of_others(&gate, || sent += 1);
        assert_eq!(sent, 0, "its turn has come anyway");
        let held = gate.lock().unwrap();
        ahead_of_others(&gate, || sent += 1);
        assert_eq!(sent, 1);
        drop(held);
    }

    #[test]
    fn a_pause_does_not_wait_for_another_request() {
        let gate = Mutex::new(());
        // Whether the app paused a session of its own, whether the service runs and what it
        // answers, and whether a session is paused then.
        let ack = |ok| {
            let detail = String::new();
            Ok(Response::Ack { ok, detail })
        };
        let rows = [
            (false, true, ack(true), true),
            (false, true, ack(false), false),
            (false, true, Err(UNAVAILABLE.to_owned()), false),
            (false, false, ack(true), false),
            (true, false, ack(true), true),
            (true, true, ack(false), true),
        ];
        for (here, runs, answer, paused) in rows {
            let row = format!("{here} {runs} {answer:?}");
            let sent = std::cell::Cell::new(0);
            let mut pipe = |req: &Request| {
                assert_eq!(*req, PAUSE);
                sent.set(sent.get() + 1);
                answer.clone()
            };
            let mut ahead = || pause_ahead(&gate, || here, || runs, &mut pipe);
            assert!(!ahead(), "its turn has come anyway");
            assert_eq!(sent.get(), 0, "{row}");
            let held = gate.lock().unwrap();
            assert_eq!(ahead(), paused, "{row}");
            assert_eq!(sent.get(), i32::from(runs), "{row}");
            drop(held);
        }
    }

    #[test]
    fn service_receive_notice_survives_a_missed_poll_without_replaying() {
        let state = AppState::default();
        let poll = |ids: &[&str], delivered| {
            let mut reply = response(false, &[]);
            let Response::HostSnapshot {
                recent_receives, ..
            } = &mut reply
            else {
                unreachable!()
            };
            recent_receives.extend(ids.iter().map(|id| ServiceReceiveNotice {
                id: (*id).into(),
                saved_name: "report (1).txt".into(),
                size_bytes: 0,
                expires_at_tick: None,
            }));
            let mut events = vec![];
            publish_receipts(&state, &mut reply, |event| {
                if delivered {
                    acknowledge_receipt(&state, event["transferId"].as_str().unwrap()).unwrap();
                }
                events.push(event);
            })
            .unwrap();
            events
        };
        // A successful native emit before the listener is ready is not delivery.
        assert_eq!(poll(&["a"], false).len(), 1);
        assert!(acknowledge_receipt(&state, "a").is_err());
        acknowledge_receipt(&state, "service-receipt:b").unwrap();
        let first = poll(&["a", "a"], true);
        assert_eq!(first.len(), 1);
        let event = &first[0];
        assert_eq!(event["transferId"], "service-receipt:a");
        assert_eq!(event["savedName"], "report (1).txt");
        assert_eq!(event["totalBytes"], 0);
        assert_eq!(event["serviceReceipt"], true);
        assert!(poll(&[], true).is_empty());
        // During replacement, neither an old page's late acknowledgement of
        // the first item nor a missed delivery of the second may consume it.
        assert_eq!(poll(&["a", "b"], false).len(), 1);
        acknowledge_receipt(&state, "service-receipt:a").unwrap();
        let next = poll(&["a", "b"], true);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0]["transferId"], "service-receipt:b");
        assert!(poll(&["a", "b"], true).is_empty());
    }

    #[test]
    fn service_receive_notice_deadline_survives_delay_and_clock_wrap() {
        let legacy: ServiceReceiveNotice = serde_json::from_value(serde_json::json!({
            "id": "old", "savedName": "saved.txt", "sizeBytes": 1
        }))
        .unwrap();
        assert_eq!(receipt_time_left(legacy.expires_at_tick, 21), 300_000);
        let end = 100_u32.wrapping_add(300_000);
        assert_eq!(receipt_time_left(Some(end), 100 + 289_000), 11_000);
        assert_eq!(receipt_time_left(Some(end), end), 0);
        assert_eq!(receipt_time_left(Some(end), end + 1), 0);
        assert_eq!(receipt_time_left(Some(99), u32::MAX), 100);
        assert_eq!(receipt_time_left(Some(end), 99), 0);
    }

    #[test]
    fn service_receive_notice_outlives_its_sender_but_grants_no_file_access() {
        let state = AppState::default();
        let mut reply = response(false, &[]);
        let Response::HostSnapshot {
            active_session,
            recent_receives,
            ..
        } = &mut reply
        else {
            unreachable!()
        };
        *active_session = None;
        let saved = ServiceReceiveNotice {
            id: "one".into(),
            saved_name: "invoice.pdf".into(),
            size_bytes: 42,
            expires_at_tick: None,
        };
        recent_receives.push(saved.clone());
        let mut events = vec![];
        publish_receipts(&state, &mut reply, |event| events.push(event)).unwrap();
        let [notice] = events.as_slice() else {
            panic!("the local recipient still needs the notice")
        };
        assert_eq!(notice["savedName"], "invoice.pdf");
        assert!(notice["issuedAtUnixMs"].is_u64());
        assert_eq!(notice["remainingMs"], ServiceReceiveNotice::LIFETIME_MS);
        assert!(notice["consoleSessionId"].is_u64());
        for field in ["sessionId", "peerId", "path", "savedPath"] {
            assert!(notice.get(field).is_none());
        }

        // An empty snapshot after the service TTL must not prevent a late
        // acknowledgement by the launcher that received the original event.
        publish_receipts(&state, &mut reply, |_| panic!("expired")).unwrap();
        acknowledge_receipt(&state, notice["transferId"].as_str().unwrap()).unwrap();
        let mut replay = response(false, &[]);
        if let Response::HostSnapshot {
            recent_receives, ..
        } = &mut replay
        {
            recent_receives.push(saved);
        }
        publish_receipts(&state, &mut replay, |_| panic!("already read")).unwrap();
    }

    #[test]
    fn approval_from_an_old_service_uses_the_original_unix_time() {
        let shown = Snapshot::parse(response(false, &["legacy"]), false, true).unwrap();
        let dto = serde_json::to_value(&shown.pending[0]).unwrap();
        assert_eq!(dto["requestedAtUnix"], 1);
        assert!(dto.get("remainingMs").is_none());
    }

    #[test]
    fn only_new_approval_ids_are_published() {
        let old = Snapshot::parse(response(false, &["a", "b"]), false, true).unwrap();
        let next = Snapshot::parse(response(false, &["b", "c"]), false, true).unwrap();
        assert_eq!(old.new_approvals(None).count(), 2);
        assert_eq!(old.new_approvals(Some(&old)).count(), 0);
        assert_eq!(
            next.new_approvals(Some(&old))
                .map(|p| p.request_id.as_str())
                .collect::<Vec<_>>(),
            ["c"]
        );
    }

    #[test]
    fn service_sessions_are_display_only_and_require_system_and_policy() {
        for (system, policy) in [(false, true), (true, false), (true, true)] {
            let snapshot = Snapshot::parse(response(policy, &[]), true, system).unwrap();
            assert_eq!(snapshot.config.uac_control_ready, system && policy);
            assert_eq!(snapshot.config.allow_uac_control, system && policy);
            assert_eq!(
                snapshot.session_info().unwrap().display_state == "ready",
                system && policy
            );
            assert!(!snapshot.config.require_approval_popup);
            assert!(snapshot
                .config
                .auth_modes
                .contains(&AuthMode::UnattendedPin));
            let state = AppState::default();
            state.lock().unwrap().service_host = Some(snapshot);
            assert!(state.begin_host(true).is_err());
            assert!(state.begin_pin(true).is_err());
            let mut inner = state.lock().unwrap();
            assert!(inner.host_session().is_none());
            assert!(inner.session("remote").is_err());
            assert!(inner.config().enabled);
            assert!(!inner.config().firewall_rule_active);
        }
    }

    #[test]
    fn inbound_policy_service_errors_yield_false_so_typed_code_is_emitted() {
        let peer = Request::SetPeerInboundPolicy {
            network: "home.ts.net".into(),
            peer_id: "peer-1".into(),
            peer_name: "OFFICE".into(),
            peer_ip: "100.64.1.2".into(),
            policy: tailnet_desk_protocol::PeerInboundPolicy::Blocked,
        };
        let default = Request::SetDefaultInboundPolicy {
            policy: tailnet_desk_protocol::DefaultInboundPolicy::AllowlistOnly,
        };
        let mut fail_pipe = |_: &Request| {
            Ok(Response::Error {
                code: tailnet_desk_protocol::ErrorCode::Internal,
                message: "Device access update failed".into(),
            })
        };
        for req in [&peer, &default] {
            assert!(!change(&mut fail_pipe, req.clone()).unwrap());
        }
        let mut ok_pipe = |_: &Request| {
            Ok(Response::Ack {
                ok: true,
                detail: "Peer access policy updated".into(),
            })
        };
        for req in [peer, default] {
            assert!(change(&mut ok_pipe, req).unwrap());
        }
    }

    /// What a service answers that cannot ask its worker about the session.
    fn unknown_session() -> Response {
        let mut value = response(true, &[]);
        let Response::HostSnapshot {
            bind_ip,
            active_session,
            settings_access,
            ..
        } = &mut value
        else {
            unreachable!()
        };
        *bind_ip = None;
        *active_session = None;
        *settings_access = Some(Box::new(tailnet_desk_protocol::SettingsAccessSnapshot {
            support: SettingsProtectionSupport::Unavailable,
            gate: tailnet_desk_protocol::SettingsGateState::Unavailable,
            ..Default::default()
        }));
        value
    }

    /// What a reading finds: a session and whether it is paused, or none.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum See {
        A(bool),
        B(bool),
        Nobody,
        /// Nobody, although the settings store is busy: the worker did answer.
        NobodyBusy,
        Off,
        /// The service cannot ask its worker.
        Silent,
        /// The same with remote access turned off.
        SilentOff,
        /// The service itself does not answer.
        Lost,
        Stopped,
    }
    use See::*;

    impl See {
        fn answer(self) -> R<Response> {
            let mut value = match self {
                Silent | SilentOff => unknown_session(),
                _ => response(true, &[]),
            };
            let unavailable = unknown_session();
            let (
                Response::HostSnapshot {
                    enabled,
                    active_session,
                    settings_access,
                    ..
                },
                Response::HostSnapshot {
                    settings_access: busy,
                    ..
                },
            ) = (&mut value, unavailable)
            else {
                unreachable!()
            };
            match self {
                A(paused) => active_session.as_mut().unwrap().privacy_paused = paused,
                B(paused) => {
                    let live = active_session.as_mut().unwrap();
                    live.session_id = "other".into();
                    live.peer_id = "other".into();
                    live.privacy_paused = paused;
                }
                Nobody => *active_session = None,
                NobodyBusy => {
                    *active_session = None;
                    *settings_access = busy;
                }
                Off => {
                    *active_session = None;
                    *enabled = false;
                }
                Silent => {}
                SilentOff => *enabled = false,
                Lost | Stopped => return Err(UNAVAILABLE.into()),
            }
            Ok(value)
        }

        /// An app that knows this and has just read it.
        fn known(self) -> AppState {
            let state = AppState::default();
            if self != Lost {
                let snapshot = Snapshot::parse(self.answer().unwrap(), false, true).unwrap();
                state.lock().unwrap().service_host = Some(snapshot);
            }
            state
        }
    }

    #[test]
    fn the_page_hears_from_the_service_why_nothing_is_received() {
        use tailnet_desk_protocol::HostNotReceiving;
        let read = |hosting: bool, reason| {
            let mut answer = response(true, &[]);
            let Response::HostSnapshot {
                enabled,
                not_receiving,
                ..
            } = &mut answer
            else {
                unreachable!()
            };
            (*enabled, *not_receiving) = (hosting, reason);
            Snapshot::parse(answer, false, true).unwrap()
        };
        let state = AppState::default();
        let page = |snapshot: &Snapshot, unread| {
            let mut inner = state.lock().unwrap();
            inner.service_host = Some(snapshot.clone());
            inner.unread = unread;
            let config = serde_json::to_value(inner.config()).unwrap();
            config.get("notReceiving").cloned()
        };
        for (reason, sent) in [
            (HostNotReceiving::Tailscale, "tailscale"),
            (HostNotReceiving::Identity, "identity"),
            (HostNotReceiving::Port, "port"),
            (HostNotReceiving::Worker, "worker"),
            (HostNotReceiving::Other, "other"),
        ] {
            let mut snapshot = read(true, Some(reason));
            assert_eq!(page(&snapshot, 0), Some(sent.into()));
            assert!(!snapshot.visually_eq(&read(true, None)));
            // The service does not answer any more, so nothing is known.
            assert_eq!(page(&snapshot, UNREAD_LIMIT), None);
            snapshot.hosting_ended();
            assert_eq!(page(&snapshot, 0), None);
            assert_eq!(page(&read(false, Some(reason)), 0), None);
        }
        assert_eq!(page(&read(true, None), 0), None);
    }

    /// The session on show, whether the connection is marked as unchecked, and whether
    /// somebody may be connected although nobody is on show.
    fn on_show(state: &AppState) -> (Option<String>, bool, bool) {
        let inner = state.lock().unwrap();
        let session = inner.service_host.as_ref().and_then(|s| s.session.as_ref());
        let config = inner.config();
        (
            session.map(|s| s.session_id.clone()),
            config.connection_unchecked,
            config.maybe_connected,
        )
    }

    /// The table of events of the design. It never says that a session has ended unless
    /// that is proven.
    #[test]
    fn a_session_ends_only_with_proof_and_is_marked_after_three_misses() {
        const A_ON: (Option<&str>, bool, bool) = (Some("remote"), false, false);
        const A_MARK: (Option<&str>, bool, bool) = (Some("remote"), true, false);
        const B_ON: (Option<&str>, bool, bool) = (Some("other"), false, false);
        const NONE: (Option<&str>, bool, bool) = (None, false, false);
        const NONE_MARK: (Option<&str>, bool, bool) = (None, true, false);
        const MAYBE: (Option<&str>, bool, bool) = (None, true, true);
        const GONE: (&str, &str) = ("remote", "disconnected");
        const NEW_A: (&str, &str) = ("remote", "connected");
        const NEW_B: (&str, &str) = ("other", "connected");
        /// What is seen, which session events that causes, and what is on show then.
        type Step<'a, T> = (See, &'a [(&'a str, &'a str)], T);
        let table: [(See, Vec<Step<'_, _>>); 16] = [
            // However long it takes, and also if the session was there all the time.
            (
                A(false),
                vec![
                    (Silent, &[], A_ON),
                    (Silent, &[], A_ON),
                    (Silent, &[], A_MARK),
                    (Silent, &[], A_MARK),
                    (Silent, &[], A_MARK),
                    (A(false), &[], A_ON),
                ],
            ),
            (
                A(false),
                vec![
                    (Lost, &[], A_ON),
                    (Lost, &[], A_ON),
                    (Lost, &[], A_MARK),
                    (Lost, &[], A_MARK),
                    (Nobody, &[GONE], NONE),
                ],
            ),
            // "Paused" may be wrong from the first miss on, and must not calm anybody.
            (
                A(true),
                vec![
                    (Silent, &[], A_MARK),
                    (Lost, &[], A_MARK),
                    (A(true), &[], A_ON),
                    (Lost, &[], A_MARK),
                    (A(false), &[NEW_A], A_ON),
                    (Lost, &[], A_ON),
                ],
            ),
            (A(true), vec![(Lost, &[], A_MARK), (Stopped, &[GONE], NONE)]),
            // Both kinds count together.
            (
                A(false),
                vec![(Lost, &[], A_ON), (Silent, &[], A_ON), (Lost, &[], A_MARK)],
            ),
            // One good answer is enough, so that nothing flickers.
            (
                A(false),
                vec![
                    (Silent, &[], A_ON),
                    (Silent, &[], A_ON),
                    (A(false), &[], A_ON),
                    (Silent, &[], A_ON),
                    (Lost, &[], A_ON),
                    (A(false), &[], A_ON),
                    (Silent, &[], A_ON),
                ],
            ),
            (
                A(false),
                vec![
                    (Silent, &[], A_ON),
                    (Silent, &[], A_ON),
                    (Silent, &[], A_MARK),
                    (A(false), &[], A_ON),
                    (Silent, &[], A_ON),
                    (Silent, &[], A_ON),
                    (Silent, &[], A_MARK),
                ],
            ),
            (A(false), vec![(NobodyBusy, &[GONE], NONE)]),
            // The service stops, with and without the mark.
            (A(false), vec![(Stopped, &[GONE], NONE)]),
            (
                A(false),
                vec![
                    (Lost, &[], A_ON),
                    (Lost, &[], A_ON),
                    (Lost, &[], A_MARK),
                    (Stopped, &[GONE], NONE),
                    (Stopped, &[], NONE),
                ],
            ),
            // Another PC has taken its place.
            (
                A(false),
                vec![
                    (Lost, &[], A_ON),
                    (Lost, &[], A_ON),
                    (Lost, &[], A_MARK),
                    (B(false), &[GONE, NEW_B], B_ON),
                ],
            ),
            // Nobody was connected: only if remote access was on may somebody be by now.
            (
                Nobody,
                vec![
                    (Lost, &[], NONE),
                    (Lost, &[], NONE),
                    (Lost, &[], MAYBE),
                    (Nobody, &[], NONE),
                ],
            ),
            (
                Off,
                vec![
                    (Lost, &[], NONE),
                    (Lost, &[], NONE),
                    (Lost, &[], NONE_MARK),
                    (Off, &[], NONE),
                ],
            ),
            // The settings are known although the session is not.
            (
                Nobody,
                vec![
                    (Silent, &[], NONE),
                    (Silent, &[], NONE),
                    (SilentOff, &[], NONE_MARK),
                    (Silent, &[], MAYBE),
                ],
            ),
            // Nothing has been read since the app was started.
            (
                Lost,
                vec![
                    (Lost, &[], NONE),
                    (Lost, &[], NONE),
                    (Lost, &[], MAYBE),
                    (A(false), &[NEW_A], A_ON),
                ],
            ),
            (
                Lost,
                vec![
                    (Lost, &[], NONE),
                    (Lost, &[], NONE),
                    (Lost, &[], MAYBE),
                    (Stopped, &[], NONE),
                ],
            ),
        ];
        for (row, (first, steps)) in table.into_iter().enumerate() {
            let state = first.known();
            for (step, (see, expected, shown)) in steps.into_iter().enumerate() {
                let marked = state.lock().unwrap().connection_unchecked();
                let mut told = 0;
                let mut events = Vec::new();
                let reading = match see {
                    Stopped => Reading::NoService,
                    see => Reading::of(see.answer(), true),
                };
                let mut link = Link {
                    state: &state,
                    pipe: &mut |_| unreachable!(),
                    show: &mut |old, next| {
                        told += 1;
                        session_events(old, next, |s| events.push((s.session_id, s.state)));
                    },
                    settings_supported: true,
                    unsure: false,
                };
                link.learn(reading, false).unwrap();
                let events: Vec<_> = events.iter().map(|(a, b)| (&**a, &**b)).collect();
                assert_eq!(events, expected, "row {row} step {step}");
                let now = on_show(&state);
                assert_eq!(
                    (now.0.as_deref(), now.1, now.2),
                    shown,
                    "row {row} step {step}"
                );
                // The windows learn of the mark when it changes, also without a snapshot.
                assert!(told > 0 || marked == now.1, "row {row} step {step}");
                assert!(state.lock().unwrap().unread <= UNREAD_LIMIT);
            }
        }
        // More misses are no news.
        let state = Lost.known();
        for told in [false, false, true, false, false] {
            let reading = Reading::Unknown(None);
            assert_eq!(learn(&mut state.lock().unwrap(), reading, false).2, told);
        }
    }

    /// Exit code 29 of the service: sign-in before login may be on now.
    #[test]
    fn after_an_unclear_change_a_lost_service_is_unknown_at_once() {
        let state = A(false).known();
        let read = |unsure, status: R<Response>, snapshot: R<Response>| {
            let mut told = false;
            let mut link = Link {
                state: &state,
                pipe: &mut |req| match req {
                    Request::GetStatus => status.clone(),
                    _ => snapshot.clone(),
                },
                show: &mut |_, _| told = true,
                settings_supported: false,
                unsure,
            };
            let _ = link.open().and_then(|()| link.read(false));
            (on_show(&state).1, told)
        };
        let lost = || Err(UNAVAILABLE.to_owned());
        let on = || A(false).answer();
        // An ordinary reading may fail twice before anybody is told.
        assert_eq!(read(false, lost(), lost()), (false, false));
        for status in [lost(), Ok(status())] {
            assert_eq!(read(true, status, lost()), (true, true));
            assert!(read(false, lost(), lost()).0, "stays until it is known");
            assert_eq!(read(false, Ok(self::status()), on()), (false, true));
        }
        // Its worker does not answer, but it knows its own settings.
        let silent = read(true, Ok(self::status()), Silent.answer());
        assert!(!silent.0);
    }

    #[test]
    fn what_was_waiting_for_an_answer_stays_while_nothing_can_be_read() {
        let state = AppState::default();
        let shown = Snapshot::parse(response(true, &["new"]), false, true).unwrap();
        state.lock().unwrap().service_host = Some(shown);
        for see in [Silent, Lost, Silent, Lost] {
            learn(
                &mut state.lock().unwrap(),
                Reading::of(see.answer(), true),
                false,
            );
            let inner = state.lock().unwrap();
            assert_eq!(inner.service_host.as_ref().unwrap().pending.len(), 1);
        }
        learn(
            &mut state.lock().unwrap(),
            Reading::of(Nobody.answer(), true),
            false,
        );
        assert!(state
            .lock()
            .unwrap()
            .service_host
            .as_ref()
            .unwrap()
            .pending
            .is_empty());
    }

    /// How the service answers a request. Only the state found afterwards may count.
    fn answers() -> [R<Response>; 4] {
        let ack = |ok| Response::Ack {
            ok,
            detail: String::new(),
        };
        let failed = Response::Error {
            code: tailnet_desk_protocol::ErrorCode::Internal,
            message: "host worker did not answer".into(),
        };
        [
            Ok(ack(true)),
            Ok(ack(false)),
            Ok(failed),
            Err(UNAVAILABLE.into()),
        ]
    }

    /// Carries `act` out with a service that is seen as in `reads`, one after the other.
    /// Returns what was sent, the result and the session events.
    fn carry_out(
        state: &AppState,
        act: Act<'_>,
        reads: &[See],
        answer: &R<Response>,
    ) -> (Vec<Request>, R<bool>, Vec<(String, String)>) {
        let mut sent = Vec::new();
        let mut reads = reads.iter();
        let (done, events) = linked(
            state,
            &mut |req| match req {
                Request::GetStatus => Ok(status()),
                Request::GetHostSnapshot => reads.next().expect("one reading less").answer(),
                other => {
                    sent.push(other.clone());
                    answer.clone()
                }
            },
            |link| perform(link, act, None),
        );
        assert_eq!(reads.next(), None, "one reading more");
        (sent, done, events)
    }

    /// An answer to a request to connect that nobody confirmed is neither done nor refused.
    #[test]
    fn an_approval_without_an_answer_is_not_known_until_the_request_is_gone() {
        let [done, over, silent, lost] = answers();
        let refused = Ok(Response::Error {
            code: tailnet_desk_protocol::ErrorCode::Unauthorized,
            message: "settings locked".into(),
        });
        let locked = crate::settings_access::SETTINGS_LOCKED;
        let waits = || Ok(response(true, &["new"]));
        let gone = || A(false).answer();
        for (answer, after, expected) in [
            (&silent, waits(), Err(UNCHECKED)),
            (&silent, gone(), Err(APPROVAL_GONE)),
            (&silent, Nobody.answer(), Err(APPROVAL_GONE)),
            // The list of the service is empty because its worker is silent.
            (&silent, Silent.answer(), Err(UNCHECKED)),
            (&silent, Lost.answer(), Err(UNCHECKED)),
            (&lost, waits(), Err(UNCHECKED)),
            (&lost, gone(), Err(APPROVAL_GONE)),
            (&lost, Lost.answer(), Err(UNCHECKED)),
            // A clear answer counts, whatever can be read then.
            (&done, gone(), Ok(true)),
            (&done, Lost.answer(), Ok(true)),
            (&over, Lost.answer(), Ok(false)),
            (&refused, waits(), Err(locked)),
        ] {
            let state = AppState::default();
            let shown = Snapshot::parse(response(true, &["new"]), false, true).unwrap();
            state.lock().unwrap().service_host = Some(shown);
            let mut reads = 0;
            let (told, _) = linked(
                &state,
                &mut |req| match req {
                    Request::GetStatus => Ok(status()),
                    Request::GetHostSnapshot => {
                        reads += 1;
                        after.clone()
                    }
                    _ => answer.clone(),
                },
                |link| answer_approval(link, "new", true, false),
            );
            assert_eq!(
                told.as_ref().map_err(String::as_str),
                expected.as_ref().map_err(|error: &&str| *error),
                "{answer:?} {after:?}"
            );
            assert_eq!(reads, 1, "looked at again at once");
        }
    }

    /// The first answer let somebody in, and only the confirmation was lost.
    #[test]
    fn a_second_answer_does_not_deny_what_the_first_may_have_done() {
        let [_, over, silent, lost] = answers();
        let state = AppState::default();
        let shown = Snapshot::parse(response(true, &["new"]), false, true).unwrap();
        state.lock().unwrap().service_host = Some(shown);
        let press = |answer: &R<Response>, after: R<Response>, id: &str, allow| {
            let pipe = &mut |req: &Request| match req {
                Request::GetStatus => Ok(status()),
                Request::GetHostSnapshot => after.clone(),
                _ => answer.clone(),
            };
            linked(&state, pipe, |link| answer_approval(link, id, allow, false)).0
        };
        for unconfirmed in [&silent, &lost] {
            let waits = Ok(response(true, &["new"]));
            assert_eq!(
                press(unconfirmed, waits, "new", true),
                Err(UNCHECKED.into())
            );
            for after in [A(false), Lost] {
                let told = press(&over, after.answer(), "new", false);
                assert_eq!(told, Err(APPROVAL_GONE.into()));
            }
        }
        // Nobody has answered this one.
        assert_eq!(press(&over, A(false).answer(), "other", false), Ok(false));
        // A confirmed answer settles it, and what comes later is not about the first one.
        let [done, ..] = answers();
        assert_eq!(press(&done, A(false).answer(), "new", true), Ok(true));
        assert_eq!(press(&over, A(false).answer(), "new", false), Ok(false));
    }

    /// The table of commands of the design.
    #[test]
    fn a_command_is_sent_and_reported_only_as_far_as_the_session_is_known() {
        const PAUSE: Act<'_> = Act::Pause;
        const RESUME: Act<'_> = Act::Resume("remote");
        const END: Act<'_> = Act::Disconnect("remote");
        // What was known last, what is read before and after the request, whether it is sent,
        // what the user is told, and whether the mark is on then.
        #[rustfmt::skip]
        type Row<'a> = (Act<'a>, See, &'a [See], bool, Result<bool, &'a str>, bool);
        let table: &[Row<'_>] = &[
            // A pause is sent whatever is known, for whoever is connected.
            (PAUSE, A(false), &[A(true)], true, Ok(true), false),
            (PAUSE, A(false), &[B(true)], true, Ok(true), false),
            (PAUSE, A(false), &[Nobody], true, Ok(false), false),
            (PAUSE, Nobody, &[B(true)], true, Ok(true), false),
            (PAUSE, Lost, &[A(true)], true, Ok(true), false),
            (PAUSE, A(false), &[A(false)], true, Err(NOT_PAUSED), false),
            (PAUSE, A(true), &[B(false)], true, Err(NOT_PAUSED), false),
            (PAUSE, A(false), &[Silent], true, Err(UNCHECKED), true),
            // What was known before is no success.
            (PAUSE, A(true), &[Silent], true, Err(UNCHECKED), true),
            (PAUSE, A(true), &[Lost], true, Err(UNCHECKED), true),
            (PAUSE, Nobody, &[Lost], true, Err(UNCHECKED), true),
            (PAUSE, Lost, &[Lost], true, Err(UNCHECKED), true),
            // A resume needs to see its own session paused.
            (RESUME, A(true), &[A(true), A(false)], true, Ok(true), false),
            (
                RESUME,
                A(true),
                &[A(true), A(true)],
                true,
                Err(NOT_RESUMED),
                false,
            ),
            (
                RESUME,
                A(true),
                &[A(true), Nobody],
                true,
                Err(SESSION_OVER),
                false,
            ),
            (
                RESUME,
                A(true),
                &[A(true), B(true)],
                true,
                Err(SESSION_OVER),
                false,
            ),
            (
                RESUME,
                A(true),
                &[A(true), Silent],
                true,
                Err(MAY_BE_SHARED),
                true,
            ),
            (
                RESUME,
                A(true),
                &[A(true), Lost],
                true,
                Err(MAY_BE_SHARED),
                true,
            ),
            (RESUME, A(true), &[A(false)], false, Ok(true), false),
            (RESUME, A(true), &[B(true)], false, Err(SESSION_OVER), false),
            (RESUME, A(true), &[Nobody], false, Err(SESSION_OVER), false),
            // Nor is the pause on show certain any more.
            (RESUME, A(true), &[Silent], false, Err(UNAVAILABLE), true),
            (RESUME, A(true), &[Lost], false, Err(UNAVAILABLE), true),
            // A disconnect is for the last known session. It goes on if that is unchecked.
            (END, A(false), &[A(false), Nobody], true, Ok(false), false),
            (END, A(false), &[A(false), B(false)], true, Ok(true), false),
            (
                END,
                A(false),
                &[A(false), A(false)],
                true,
                Err(NOT_DISCONNECTED),
                false,
            ),
            (END, A(false), &[Silent, Nobody], true, Ok(false), false),
            (END, A(false), &[Lost, Nobody], true, Ok(false), false),
            (
                END,
                A(false),
                &[Lost, A(false)],
                true,
                Err(NOT_DISCONNECTED),
                false,
            ),
            (
                END,
                A(false),
                &[A(false), Silent],
                true,
                Err(UNCHECKED),
                true,
            ),
            (END, A(false), &[Lost, Lost], true, Err(UNCHECKED), true),
            // A has ended and B is connected since the item was made.
            (END, A(false), &[B(false)], false, Err(SESSION_OVER), false),
            (END, A(false), &[Nobody], false, Err(SESSION_OVER), false),
            (END, B(false), &[B(false)], false, Err(SESSION_OVER), false),
            (END, B(false), &[Silent], false, Err(SESSION_OVER), false),
            (END, Nobody, &[Lost], false, Err(SESSION_OVER), false),
        ];
        for (row, &(act, last, reads, sends, expected, marked)) in table.iter().enumerate() {
            for answer in answers() {
                // The mark may be on already. Then nothing is known to be right either.
                for unread in [0, UNREAD_LIMIT] {
                    let state = last.known();
                    state.lock().unwrap().unread = unread;
                    let known = reads.iter().any(|see| !matches!(see, Silent | Lost));
                    let (sent, done, events) = carry_out(&state, act, reads, &answer);
                    let row = format!("row {row} {act:?} {answer:?} {unread}");
                    let request = match act {
                        Act::Pause => Request::SetHostPrivacyPaused {
                            paused: true,
                            session_id: None,
                            pause: None,
                        },
                        Act::Resume(id) => Request::SetHostPrivacyPaused {
                            paused: false,
                            session_id: Some(id.into()),
                            pause: None,
                        },
                        Act::Disconnect(id) => Request::DisconnectHostSession {
                            session_id: Some(id.into()),
                        },
                    };
                    let requests = if sends { vec![request] } else { vec![] };
                    assert_eq!(sent, requests, "{row}");
                    // The service agrees, but the pause has only begun. The page goes on
                    // showing it, without an error.
                    let too_soon = expected == Err(NOT_RESUMED)
                        && matches!(answer, Ok(Response::Ack { ok: true, .. }));
                    let expected = if too_soon { Ok(true) } else { expected };
                    assert_eq!(done, expected.map_err(String::from), "{row}");
                    let now = on_show(&state);
                    assert_eq!(now.1, marked || (unread > 0 && !known), "{row}");
                    // Without proof the last known session stays, and nobody says otherwise.
                    if !known {
                        assert_eq!(now.0, on_show(&last.known()).0, "{row}");
                        assert_eq!(events, [], "{row}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_refused_command_keeps_its_reason_and_does_not_set_the_mark() {
        for see in [A(false), Silent, Lost] {
            let state = A(false).known();
            let refused = Ok(denied_by_service(
                "administrator required for host configuration",
            ));
            let (sent, done, events) = carry_out(&state, Act::Pause, &[see], &refused);
            assert_eq!((sent.len(), done), (1, Err(ADMIN_REQUIRED.into())));
            assert_eq!(on_show(&state), (Some("remote".into()), false, false));
            assert_eq!(events, []);
        }
        // Nothing is asked of a service that does not identify itself.
        let state = A(false).known();
        let (done, _) = linked(
            &state,
            &mut |req| match req {
                Request::GetStatus => Err(UNAVAILABLE.into()),
                other => panic!("unexpected {other:?}"),
            },
            |link| perform(link, Act::Pause, None),
        );
        assert_eq!(done, Err(UNAVAILABLE.into()));
        assert_eq!(state.lock().unwrap().unread, 1);
    }

    #[test]
    fn a_session_that_a_disconnect_has_ended_never_comes_back_after_an_unseen_resume() {
        let resume = |state: &AppState, reads: &[See]| {
            carry_out(state, Act::Resume("remote"), reads, &answers()[0])
        };
        let end = |state: &AppState, reads: &[See]| {
            carry_out(state, Act::Disconnect("remote"), reads, &answers()[0])
        };
        let gone = [("remote".to_owned(), "disconnected".to_owned())];
        // The resume comes first and nobody sees its result.
        let state = A(true).known();
        let (_, done, events) = resume(&state, &[A(true), Lost]);
        assert_eq!((done, events), (Err(MAY_BE_SHARED.into()), vec![]));
        assert_eq!(on_show(&state), (Some("remote".into()), true, false));
        let (_, done, events) = end(&state, &[Lost, Nobody]);
        assert_eq!((done, events), (Ok(false), gone.to_vec()));
        assert_eq!(on_show(&state), (None, false, false));
        // The disconnect comes first.
        let state = A(true).known();
        assert_eq!(end(&state, &[A(true), Nobody]).2, gone);
        for see in [Nobody, B(true)] {
            let (sent, done, events) = resume(&state, &[see]);
            assert_eq!((sent, done), (vec![], Err(SESSION_OVER.into())));
            assert!(events.iter().all(|(id, _)| id != "remote"));
        }
    }

    #[test]
    fn turning_hosting_off_ends_the_session_only_if_the_service_has_answered() {
        use super::super::security::UNAVAILABLE as NOT_STORED;
        let [accepted, _, failed, lost] = answers();
        let refused = Ok(denied_by_service(
            "administrator required for host configuration",
        ));
        const ENDED: (Option<&str>, bool, bool) = (None, false, false);
        const STAYS: (Option<&str>, bool, bool) = (Some("remote"), false, false);
        const MARKED: (Option<&str>, bool, bool) = (Some("remote"), true, false);
        // The answer, what is read afterwards, what the user is told, what is on show then
        // and whether hosting is.
        for (answer, after, expected, shown, on) in [
            (&accepted, Off, Ok(()), ENDED, false),
            (&accepted, SilentOff, Ok(()), ENDED, false),
            (&accepted, Lost, Ok(()), ENDED, false),
            (&accepted, Nobody, Err(NOT_OFF), ENDED, true),
            // It is over, but a restarted service would accept connections again.
            (&failed, Off, Err(NOT_STORED), ENDED, false),
            (&failed, Lost, Err(NOT_STORED), ENDED, false),
            (&failed, SilentOff, Err(NOT_STORED), ENDED, false),
            (&refused, A(false), Err(SERVICE_OUTDATED), STAYS, true),
            (&refused, Lost, Err(SERVICE_OUTDATED), STAYS, true),
            // It is off, but nobody knows whether that was stored.
            (&lost, Off, Err(UNCHECKED), ENDED, false),
            (&lost, A(false), Err(NOT_OFF), STAYS, true),
            (&lost, Lost, Err(UNCHECKED), MARKED, true),
            (&lost, Silent, Err(UNCHECKED), MARKED, true),
        ] {
            // From the window nothing is read first. From the tray it does not matter if
            // that fails.
            for before in [None, Some(A(false)), Some(Silent), Some(Lost)] {
                let state = A(false).known();
                let mut reads = before.into_iter().chain([after]);
                let mut asked = 0;
                let (done, events) = linked(
                    &state,
                    &mut |req| match req {
                        Request::GetStatus => Ok(status()),
                        Request::GetHostSnapshot => reads.next().unwrap().answer(),
                        Request::SetHostEnabled { enabled: false, .. } => {
                            asked += 1;
                            answer.clone()
                        }
                        other => panic!("unexpected {other:?}"),
                    },
                    |link| match before {
                        None => switch_off(link),
                        Some(_) => turn_off_from_tray(link),
                    },
                );
                let row = format!("{answer:?} {before:?} {after:?}");
                assert_eq!(asked, 1, "{row}");
                assert_eq!(done, expected.map_err(String::from), "{row}");
                let now = on_show(&state);
                assert_eq!((now.0.as_deref(), now.1, now.2), shown, "{row}");
                assert_eq!(state.lock().unwrap().config().enabled, on, "{row}");
                assert_eq!(events.len(), usize::from(shown == ENDED), "{row}");
            }
        }
        // It is off already.
        let state = Nobody.known();
        let (done, _) = linked(
            &state,
            &mut |req| match req {
                Request::GetStatus => Ok(status()),
                Request::GetHostSnapshot => Off.answer(),
                other => panic!("unexpected {other:?}"),
            },
            turn_off_from_tray,
        );
        assert_eq!(done, Ok(()));
        // The in-app host does not stay behind when a service answers.
        let state = AppState::default();
        let generation = state.lock().unwrap().host_generation;
        let _ = linked(&state, &mut |_| Ok(status()), |_| Ok(()));
        assert_ne!(state.lock().unwrap().host_generation, generation);
    }

    #[test]
    fn windows_tells_whether_a_silent_service_may_let_others_in() {
        use windows::Win32::System::Services::SERVICE_STOP_PENDING;
        for (state, expected) in [
            (Ok(Some(SERVICE_RUNNING)), Some(true)),
            (Ok(Some(SERVICE_START_PENDING)), Some(true)),
            (Ok(Some(SERVICE_STOPPED)), Some(false)),
            (Ok(None), Some(false)),
            (Ok(Some(SERVICE_STOP_PENDING)), None),
            (Err(UNAVAILABLE.into()), None),
        ] {
            assert_eq!(runs(&state), expected, "{state:?}");
        }
    }

    /// One look at the service, as `run_inner` does it. Says whether anything is shown again.
    fn look_at(state: &AppState, said: Said, see: See) -> bool {
        let mut shows = false;
        let mut link = Link {
            state,
            pipe: &mut |req| match req {
                Request::GetStatus if see == Lost => Err(UNAVAILABLE.into()),
                Request::GetStatus => Ok(status()),
                Request::GetHostSnapshot => see.answer(),
                other => panic!("unexpected {other:?}"),
            },
            show: &mut |_, _| shows = true,
            settings_supported: false,
            unsure: false,
        };
        let _ = link.reach(said, &mut || (), |link| link.read(false));
        shows
    }

    #[test]
    fn the_tray_offers_a_pause_while_a_resume_waits_for_its_answer() {
        let state = A(true).known();
        let offer = || crate::tray_of(&state.lock().unwrap()).privacy;
        assert!(matches!(offer(), Some(PrivacyOffer::Resume { .. })));
        state.lock().unwrap().resuming = 1;
        assert_eq!(offer(), Some(PrivacyOffer::Pause));
        state.lock().unwrap().resuming = 0;
        assert!(matches!(offer(), Some(PrivacyOffer::Resume { .. })));
        // Nothing is offered for nobody.
        let state = Nobody.known();
        state.lock().unwrap().resuming = 1;
        assert_eq!(crate::tray_of(&state.lock().unwrap()).privacy, None);
    }

    #[test]
    fn the_tray_can_turn_off_what_may_have_been_turned_on() {
        let tray = |state: &AppState| {
            let tray = crate::tray_of(&state.lock().unwrap());
            (tray.offer, tray.label)
        };
        let turn_off = HostOffer::TurnOff(Hoster::Service);
        for says in [SERVICE_RUNNING, SERVICE_START_PENDING] {
            // Remote access was off and is turned on, and the reading after it fails. Windows
            // does not answer either at first.
            let state = Off.known();
            state.lock().unwrap().service_runs = Some(true);
            assert_eq!(tray(&state).0, HostOffer::Nothing, "nothing is unchecked");
            learn(&mut state.lock().unwrap(), Reading::Unknown(None), true);
            assert_eq!(tray(&state).0, turn_off);
            assert!(look_at(&state, Err(UNAVAILABLE.into()), Lost));
            assert_eq!(tray(&state).0, HostOffer::Nothing);
            assert!(!look_at(&state, Err(UNAVAILABLE.into()), Lost));
            // Nothing but the answer of Windows changes, and that is shown.
            assert!(look_at(&state, Ok(Some(says)), Lost));
            assert_eq!(tray(&state).0, turn_off);
            assert!(!look_at(&state, Ok(Some(says)), Lost));

            // The app has just started, and the service does not answer yet. Nobody can say
            // whether remote access is on, and the window is not told anything.
            let state = AppState::default();
            let lang = crate::text::Lang::of(&state.lock().unwrap().prefs.language);
            let off = lang.pick(crate::text::HOSTING_OFF);
            assert_eq!(tray(&state), (HostOffer::Nothing, off.into()));
            assert!(look_at(&state, Ok(Some(says)), Lost));
            let label = lang.pick(crate::text::TURN_OFF);
            assert_eq!(tray(&state), (turn_off.clone(), label.into()));
            assert!(!state.lock().unwrap().config().connection_unchecked);
            // The first good reading decides.
            assert!(look_at(&state, Ok(Some(SERVICE_RUNNING)), Off));
            assert_eq!(tray(&state), (HostOffer::Nothing, off.into()));
            look_at(&state, Ok(Some(SERVICE_RUNNING)), Nobody);
            let on = lang.pick(crate::text::HOSTING_ON);
            assert_eq!(tray(&state), (turn_off.clone(), on.into()));
            assert!(look_at(&state, Ok(Some(SERVICE_STOPPED)), Stopped));
            assert_eq!(tray(&state), (HostOffer::Nothing, off.into()));
        }
        // Who may be connected still comes first.
        let state = A(false).known();
        learn(&mut state.lock().unwrap(), Reading::Unknown(None), true);
        look_at(&state, Ok(Some(SERVICE_RUNNING)), Lost);
        let session_id = "remote".into();
        assert_eq!(tray(&state).0, HostOffer::EndSession { session_id });
    }

    #[test]
    fn a_click_waits_a_moment_for_a_service_that_is_starting() {
        let click = |starts: usize, last: Said| {
            let (looks, sent) = (std::cell::Cell::new(0), std::cell::Cell::new(None));
            let said = || {
                looks.set(looks.get() + 1);
                if looks.get() > starts {
                    last.clone()
                } else {
                    Ok(Some(SERVICE_START_PENDING))
                }
            };
            let service = || {
                sent.set(Some(looks.get()));
                Ok(Some(()))
            };
            let local = |_| panic!("the app was not on offer");
            turn_off_offered(&Hoster::Service, said, || (), service, local).unwrap();
            sent.get()
        };
        assert_eq!(click(0, Ok(Some(SERVICE_RUNNING))), Some(1));
        assert_eq!(click(3, Ok(Some(SERVICE_RUNNING))), Some(4));
        assert_eq!(click(3, Err(UNAVAILABLE.into())), Some(4));
        // It does not wait for ever. The request then says that the service is not there.
        assert_eq!(click(1000, Ok(None)), Some(50));
    }

    #[test]
    fn a_policy_or_a_pin_for_the_app_never_reaches_the_service_nor_the_other_way_round() {
        use crate::settings_access::SETTINGS_REVISION_CONFLICT as CHANGED;
        let send = |runs, from_service| {
            let mut asked = false;
            let answer = ask_shown(runs, from_service, || {
                asked = true;
                Ok(status())
            });
            (asked, answer.map(|answer| answer.is_some()))
        };
        // The service has started or stopped since the page read the settings.
        assert_eq!(send(true, Some(false)), (false, Err(CHANGED.into())));
        // `Ok(None)` would let the app store it.
        assert_eq!(send(false, Some(true)), (false, Err(CHANGED.into())));
        // It is still the same one, or it does not matter.
        for shown in [Some(true), None] {
            assert_eq!(send(true, shown), (true, Ok(true)));
        }
        for shown in [Some(false), None] {
            assert_eq!(send(false, shown), (false, Ok(false)));
        }
    }

    /// `RESUMING` is for the whole app.
    fn one_resume_at_a_time() -> std::sync::MutexGuard<'static, ()> {
        static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        ONE.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The part of the service that counts the pauses of session A.
    struct Pauses {
        paused: bool,
        number: u64,
        /// It does not tell the number and does not compare it.
        old: bool,
    }

    impl Pauses {
        fn again(&mut self) {
            (self.paused, self.number) = (true, self.number + 1);
        }

        fn see(&self) -> R<Response> {
            let mut answer = A(self.paused).answer()?;
            if let Response::HostSnapshot {
                active_session: Some(live),
                ..
            } = &mut answer
            {
                live.pause = (!self.old).then_some(self.number);
            }
            Ok(answer)
        }

        fn shown_in(&self, state: &AppState) {
            learn(
                &mut state.lock().unwrap(),
                Reading::of(self.see(), true),
                false,
            );
        }

        /// Carries the click out. `before` happens while it waits for its turn, and `after`
        /// between the look at the service and the request.
        fn click(
            &mut self,
            state: &AppState,
            click: &Click,
            before: impl FnOnce(&mut Self),
            after: impl FnOnce(&mut Self),
        ) -> R<bool> {
            before(self);
            let mut after = Some(after);
            let act = match &click.offer {
                PrivacyOffer::Pause => Act::Pause,
                PrivacyOffer::Resume { session_id, .. } => Act::Resume(session_id),
            };
            let pipe = &mut |req: &Request| match req {
                Request::GetStatus => Ok(status()),
                Request::GetHostSnapshot => self.see(),
                Request::SetHostPrivacyPaused { paused, pause, .. } => {
                    if let Some(after) = after.take() {
                        after(self);
                    }
                    let ok = *paused || self.old || pause.is_none_or(|n| n == self.number);
                    if ok && *paused {
                        self.again();
                    } else if ok {
                        self.paused = false;
                    }
                    let detail = String::new();
                    Ok(Response::Ack { ok, detail })
                }
                other => panic!("unexpected {other:?}"),
            };
            linked(state, pipe, |link| perform(link, act, click.pause)).0
        }
    }

    #[test]
    fn a_late_click_ends_only_the_pause_that_it_was_for() {
        let _one = one_resume_at_a_time();
        let nothing = |_: &mut Pauses| ();
        let again = |service: &mut Pauses| {
            service.paused = false;
            service.again();
        };
        let new = |old| {
            let (state, mut service) = (
                AppState::default(),
                Pauses {
                    paused: false,
                    number: 4,
                    old,
                },
            );
            service.again();
            service.shown_in(&state);
            (state, service)
        };
        // An older page only names the session. The tray and the page of today take the pause
        // from the snapshot as well.
        let page = |_: &AppState| PrivacyOffer::Resume {
            session_id: "remote".into(),
            pause: None,
        };
        let tray = |state: &AppState| {
            let inner = state.lock().unwrap();
            let live = inner.service_host.as_ref().unwrap().session_info();
            PrivacyOffer::of(live.as_ref(), false).unwrap()
        };
        let still_paused = || Err(NOT_RESUMED.to_owned());
        for offer in [&page as &dyn Fn(&AppState) -> _, &tray] {
            for old in [false, true] {
                let (state, mut service) = new(old);
                let click = Click::new(offer(&state), &state).unwrap();
                assert_eq!(service.click(&state, &click, nothing, nothing), Ok(true));
                assert!(!service.paused, "a normal click, older service: {old}");
            }
            // Somebody resumes and pauses again while the click waits, or right before the
            // service gets the request.
            for waits in [true, false] {
                let (state, mut service) = new(false);
                let click = Click::new(offer(&state), &state).unwrap();
                let done = if waits {
                    service.click(&state, &click, again, nothing)
                } else {
                    service.click(&state, &click, nothing, again)
                };
                assert_eq!(done, still_paused());
                assert!(service.paused);
                drop(click);
                let click = Click::new(offer(&state), &state).unwrap();
                assert_eq!(service.click(&state, &click, nothing, nothing), Ok(true));
                assert!(!service.paused, "the next click is for the new pause");
            }
            // The shortcut has resumed already, but the button is still there.
            let (state, mut service) = new(false);
            let shown = offer(&state);
            service.paused = false;
            service.shown_in(&state);
            let click = Click::new(shown, &state).unwrap();
            assert_eq!(
                service.click(&state, &click, Pauses::again, nothing),
                still_paused()
            );
            assert!(service.paused);
            drop(click);

            // The app has no number for this session, but the service counts by now.
            let (state, mut service) = new(true);
            let click = Click::new(offer(&state), &state).unwrap();
            service.old = false;
            assert_eq!(
                service.click(&state, &click, nothing, nothing),
                still_paused()
            );
            assert!(service.paused);
            drop(click);
            let click = Click::new(offer(&state), &state).unwrap();
            assert_eq!(service.click(&state, &click, nothing, nothing), Ok(true));
            assert!(!service.paused);
        }
        // The app knows of the later pause by the time of the click, but the button does not
        // show it yet.
        let (state, mut service) = new(false);
        let shown = tray(&state);
        again(&mut service);
        service.shown_in(&state);
        let click = Click::new(shown, &state).unwrap();
        assert_eq!(
            service.click(&state, &click, nothing, nothing),
            still_paused()
        );
        assert!(service.paused);
        drop(click);
        // The shortcut or another click was faster with the same pause. That is no failure.
        let resumed = |service: &mut Pauses| service.paused = false;
        for waits in [true, false] {
            let (state, mut service) = new(false);
            let click = Click::new(tray(&state), &state).unwrap();
            let done = if waits {
                service.click(&state, &click, resumed, nothing)
            } else {
                service.click(&state, &click, nothing, resumed)
            };
            assert_eq!(done, Ok(true));
            assert!(!service.paused);
        }
        // The number of another session does not count.
        let (state, service) = new(false);
        let other = PrivacyOffer::Resume {
            session_id: "other".into(),
            pause: None,
        };
        let click = Click::new(other, &state).unwrap();
        assert_eq!(click.pause, None);
        drop(click);
        // A pause needs no number and is never refused.
        let mut service = service;
        service.paused = false;
        let click = Click::new(PrivacyOffer::Pause, &state).unwrap();
        assert_eq!(service.click(&state, &click, nothing, nothing), Ok(true));
        assert!(service.paused);
    }

    #[test]
    fn a_resume_waits_for_nobody_and_keeps_the_time_of_its_click() {
        let _one = one_resume_at_a_time();
        let state = AppState::default();
        let resume = || {
            let resume = PrivacyOffer::Resume {
                session_id: "remote".into(),
                pause: None,
            };
            Click::new(resume, &state)
        };
        let first = resume().unwrap();
        assert!(resume().is_none());
        assert!(resume().is_none(), "a dropped click must not let one in");
        let pause = Click::new(PrivacyOffer::Pause, &state).expect("a pause is never dropped");
        drop(pause);
        assert!(resume().is_none());
        // It was paused once more while the click waited.
        std::thread::sleep(Duration::from_millis(40));
        let paused_at = super::super::hotkey::ticks();
        assert!(!super::super::hotkey::after(first.at, paused_at));
        drop(first);
        assert!(resume().is_some());
    }

    #[test]
    fn access_to_the_in_app_host_can_be_taken_away_while_the_service_cannot_be_read() {
        let failed = || Err(UNAVAILABLE.to_owned());
        let here = Ok(None);
        let state = AppState::default();
        let session = crate::transport::test_session();
        let id = session.info.session_id.clone();
        for act in [Act::Pause, Act::Disconnect(&id)] {
            assert_eq!(unless_in_app(&state, act, failed()), failed(), "no session");
        }
        state.lock().unwrap().incoming = Some(session);
        for act in [Act::Pause, Act::Disconnect(&id)] {
            let done = unless_in_app(&state, act, failed());
            assert_eq!(done, failed(), "a service has taken over");
        }
        state.lock().unwrap().host = Some(Host {
            scope: Scope {
                ip: std::net::Ipv4Addr::new(100, 65, 2, 2),
                network: "office".into(),
                self_peer_id: None,
                name: "host".into(),
            },
            generation: 1,
            fingerprint: String::new(),
            not_receiving: None,
            _stop: tokio::sync::oneshot::channel().0,
        });
        assert_eq!(unless_in_app(&state, Act::Pause, failed()), here);
        assert_eq!(unless_in_app(&state, Act::Disconnect(&id), failed()), here);
        for act in [Act::Resume(&id), Act::Disconnect("another")] {
            assert_eq!(unless_in_app(&state, act, failed()), failed());
        }
        // What the service answered stays.
        assert_eq!(
            unless_in_app(&state, Act::Pause, Ok(Some(true))),
            Ok(Some(true))
        );
    }

    #[test]
    fn a_resume_is_offered_only_for_a_session_that_is_known_to_be_paused() {
        let session = |see: See| {
            let state = see.known();
            let inner = state.lock().unwrap();
            inner.service_host.as_ref().and_then(Snapshot::session_info)
        };
        let resume = PrivacyOffer::Resume {
            session_id: "remote".into(),
            pause: None,
        };
        for (see, unchecked, expected) in [
            (A(true), false, Some(resume)),
            (A(false), false, Some(PrivacyOffer::Pause)),
            (Nobody, false, None),
            (A(true), true, Some(PrivacyOffer::Pause)),
            (A(false), true, Some(PrivacyOffer::Pause)),
            (Nobody, true, Some(PrivacyOffer::Pause)),
            (Lost, true, Some(PrivacyOffer::Pause)),
        ] {
            let offer = PrivacyOffer::of(session(see).as_ref(), unchecked);
            assert_eq!(offer, expected, "{see:?} {unchecked}");
        }
    }

    fn status() -> Response {
        Response::Status {
            running_as_system: true,
            active_session_id: 1,
            active_desktop: DesktopKind::Default,
            sas_policy_enabled: false,
            version: "1.3.0".into(),
            allow_uac_control: false,
            build_sha: None,
            settings_protection_supported: true,
        }
    }

    #[test]
    fn an_older_service_is_never_sent_a_settings_protection_request() {
        for request in [Request::GetSettingsAccess, Request::GetSettingsProtection] {
            let mut sent = 0;
            let result = ask(
                &mut |req| {
                    sent += 1;
                    assert!(matches!(req, Request::GetStatus));
                    let mut old = status();
                    if let Response::Status {
                        settings_protection_supported,
                        ..
                    } = &mut old
                    {
                        *settings_protection_supported = false;
                    }
                    Ok(old)
                },
                &request,
            );
            assert!(
                matches!(result, Err(ref e) if e.as_str() == crate::settings_access::SETTINGS_UNSUPPORTED)
            );
            assert_eq!(sent, 1);
        }
    }

    #[test]
    fn an_unlock_for_a_pause_that_is_over_tells_the_page_that_the_state_changed() {
        use tailnet_desk_protocol::ErrorCode;
        let unlock = Request::UnlockSettings {
            pin: Some("739154".into()),
            otp: None,
            pause: Some(5),
        };
        // From the gate, and from a change after it.
        for code in [ErrorCode::Unauthorized, ErrorCode::Internal] {
            let mut pipe = |req: &Request| match req {
                Request::GetStatus => Ok(status()),
                _ => Ok(Response::Error {
                    code,
                    message: STATE_CHANGED_MSG.into(),
                }),
            };
            let error = ask(&mut pipe, &unlock).unwrap_err();
            assert!(error.starts_with("[td:host.stateChanged]"), "{error}");
        }
    }

    #[test]
    fn a_dedicated_setting_reports_why_the_service_refused_it() {
        use tailnet_desk_protocol::ErrorCode;
        for req in [
            Request::SetAutoLockOnDisconnect { enabled: true },
            Request::SetHostDisarmAt {
                disarm_at_unix: Some(1_900_000_000),
            },
            Request::SetAllowGhostPointer { enabled: false },
        ] {
            let error = change(
                &mut |_| {
                    Ok(Response::Error {
                        code: ErrorCode::Unauthorized,
                        message: "administrator required for host configuration".into(),
                    })
                },
                req.clone(),
            )
            .unwrap_err();
            assert_eq!(error, SERVICE_OUTDATED);
            let refused = change(
                &mut |_| {
                    Ok(Response::Ack {
                        ok: false,
                        detail: "not for display".into(),
                    })
                },
                req.clone(),
            );
            assert_eq!(refused.unwrap_err(), REJECTED);
            assert!(change(&mut |_| Ok(response(false, &[])), req).unwrap());
        }
        // A view-only rule is a policy change: a refusal becomes its typed error.
        let rule = Request::SetPeerViewOnly {
            network: "home.ts.net".into(),
            peer_id: "peer-1".into(),
            peer_name: "OFFICE".into(),
            peer_ip: "100.64.1.2".into(),
            view_only_only: true,
        };
        assert!(!change(
            &mut |_| {
                Ok(Response::Error {
                    code: ErrorCode::Internal,
                    message: "Device access update failed".into(),
                })
            },
            rule
        )
        .unwrap());
    }

    #[test]
    fn typed_requests_need_a_system_service_and_never_show_its_words() {
        use super::super::security::{
            OTC_LIMIT, OTC_LIMIT_OTHERS, TOTP_INVALID, TOTP_NOT_CONFIGURED,
        };
        use tailnet_desk_protocol::{ErrorCode, UnattendedAuthMode};
        // An unverified service is never asked.
        let mut asked = 0;
        assert_eq!(
            ask(
                &mut |req| {
                    asked += 1;
                    assert_eq!(req, &Request::GetStatus);
                    Ok(Response::Ack {
                        ok: true,
                        detail: String::new(),
                    })
                },
                &Request::GetSecurityLog
            )
            .unwrap_err(),
            UNAVAILABLE
        );
        assert_eq!(asked, 1);

        let refused = |req: Request, code: ErrorCode, message: &str| {
            let error = ask(
                &mut |sent| {
                    Ok(match sent {
                        Request::GetStatus => status(),
                        _ => Response::Error {
                            code,
                            message: message.into(),
                        },
                    })
                },
                &req,
            )
            .unwrap_err();
            assert!(error.starts_with("[td:"), "{error}");
            // The one-time code limits are the app's own wording of the same fact.
            assert!(
                !error.contains(message) || [OTC_LIMIT, OTC_LIMIT_OTHERS].contains(&error.as_str())
            );
            error
        };
        let confirm = || Request::ConfirmTotpSetup {
            secret_base32: "JBSWY3DPEHPK3PXP".into(),
            code: "123456".into(),
            mode: UnattendedAuthMode::PinAndTotp,
        };
        let denied = ErrorCode::Unauthorized;
        assert_eq!(
            refused(
                Request::ClearSecurityLog {
                    actor_label: "user".into()
                },
                denied,
                "administrator required to clear security log"
            ),
            ADMIN_REQUIRED
        );
        assert_eq!(
            refused(confirm(), denied, "Invalid authenticator code"),
            TOTP_INVALID
        );
        assert_eq!(
            refused(
                confirm(),
                denied,
                "Invalid or already used authenticator code"
            ),
            TOTP_INVALID
        );
        // Not being allowed to configure the host is not a wrong code.
        assert_eq!(
            refused(
                confirm(),
                denied,
                "administrator required for host configuration"
            ),
            ADMIN_REQUIRED
        );
        assert_eq!(
            refused(confirm(), denied, "missing settings principal"),
            SERVICE_REJECTED
        );
        assert_eq!(
            refused(
                Request::SetUnattendedAuthMode {
                    mode: UnattendedAuthMode::TotpOnly
                },
                denied,
                "Invalid unattended credential"
            ),
            TOTP_NOT_CONFIGURED
        );
        assert_eq!(
            refused(
                Request::SetUnattendedAuthMode {
                    mode: UnattendedAuthMode::PinOnly
                },
                denied,
                "Invalid unattended credential"
            ),
            SERVICE_REJECTED
        );
        for (message, expected) in [
            ("Too many active one-time codes", OTC_LIMIT),
            (
                "Too many active one-time codes from other accounts",
                OTC_LIMIT_OTHERS,
            ),
            ("Invalid one-time code request", SERVICE_REJECTED),
        ] {
            let issue = Request::IssueOneTimeCode {
                ttl_secs: 1800,
                view_only: true,
            };
            assert_eq!(refused(issue, denied, message), expected);
        }
        assert_eq!(
            refused(Request::GetDiagSummary, ErrorCode::Internal, "disk error"),
            SERVICE_REJECTED
        );
        let protect = || Request::SetSettingsProtection {
            expected_revision: 1,
            remote: Default::default(),
            local: Default::default(),
        };
        let held = tailnet_desk_service::STORED_FILE_IN_USE;
        for (message, expected) in [
            (format!("win32 error: {held}"), FILE_IN_USE),
            (
                format!("win32 error: {held}. Remembered devices must sign in again"),
                FILE_IN_USE,
            ),
            (
                "win32 error: Access is denied. (0x80070005)".into(),
                SERVICE_REJECTED,
            ),
        ] {
            assert_eq!(refused(protect(), ErrorCode::Internal, &message), expected);
        }

        // A typed reply passes through. A refusal dressed as an Ack does not.
        let reply = |response: Response| {
            ask(
                &mut |sent| {
                    Ok(match sent {
                        Request::GetStatus => status(),
                        _ => response.clone(),
                    })
                },
                &Request::ListOneTimeCodes,
            )
        };
        assert_eq!(
            reply(Response::OneTimeCodes { codes: vec![] }).unwrap(),
            Response::OneTimeCodes { codes: vec![] }
        );
        assert_eq!(
            reply(Response::Ack {
                ok: false,
                detail: "not for display".into()
            })
            .unwrap_err(),
            SERVICE_REJECTED
        );
    }

    #[test]
    fn a_request_gives_up_its_secrets_once_the_pipe_has_them() {
        let mut confirm = Request::ConfirmTotpSetup {
            secret_base32: "JBSWY3DPEHPK3PXP".into(),
            code: "123456".into(),
            mode: tailnet_desk_protocol::UnattendedAuthMode::TotpOnly,
        };
        scrub(&mut confirm);
        let Request::ConfirmTotpSetup {
            secret_base32,
            code,
            ..
        } = &confirm
        else {
            panic!()
        };
        assert!(secret_base32.is_empty() && code.is_empty());
        let mut pin = Request::SetUnattendedPin {
            enabled: true,
            pin: Some("123456".into()),
        };
        scrub(&mut pin);
        assert_eq!(
            pin,
            Request::SetUnattendedPin {
                enabled: true,
                pin: Some(String::new())
            }
        );
    }

    #[test]
    fn refresh_uses_scope_aware_firewall_active_flag() {
        let state = AppState::default();
        let old_scope = Scope {
            ip: std::net::Ipv4Addr::new(100, 64, 0, 9),
            network: "home.ts.net".into(),
            self_peer_id: Some("self-1".into()),
            name: "host".into(),
        };
        let matching_scope = Scope {
            ip: std::net::Ipv4Addr::new(100, 64, 0, 1),
            ..old_scope.clone()
        };
        let mut pipe = |req: &Request| match req {
            Request::GetStatus => Ok(Response::Status {
                running_as_system: true,
                active_session_id: 1,
                active_desktop: DesktopKind::Default,
                sas_policy_enabled: true,
                allow_uac_control: true,
                version: String::new(),
                build_sha: None,
                settings_protection_supported: true,
            }),
            Request::GetHostSnapshot => Ok(response(true, &[])),
            _ => Ok(Response::Ack {
                ok: true,
                detail: String::new(),
            }),
        };

        // Leftover old-IP firewall rule must report false when service host is enabled on 100.64.0.1.
        {
            let mut inner = state.lock().unwrap();
            inner.firewall = Some(old_scope);
            inner.firewall_covers_service = true;
        }
        let (_, snap_a, _) = refresh(&state, |_| None, &mut pipe).unwrap();
        assert!(!snap_a.config.firewall_rule_active);
        // It is still there and can be removed.
        assert!(snap_a.config.firewall_rule_exists);

        // Matching-IP firewall rule reports true.
        state.lock().unwrap().firewall = Some(matching_scope);
        let (_, snap_c, _) = refresh(&state, |_| None, &mut pipe).unwrap();
        assert!(snap_c.config.firewall_rule_active);
    }

    #[test]
    fn host_unix_tick_alone_does_not_emit_host_changed_but_updates_cached_snapshot() {
        use tailnet_desk_protocol::{SettingsAccessSnapshot, SettingsGateState};

        let make_response = |unix: u64, lease_active: bool| {
            let mut r = response(true, &[]);
            if let Response::HostSnapshot {
                settings_access, ..
            } = &mut r
            {
                *settings_access = Some(Box::new(SettingsAccessSnapshot {
                    lease_active,
                    host_unix: Some(unix),
                    ..Default::default()
                }));
            }
            r
        };

        let snap_t0 = Snapshot::parse(make_response(1_700_000_000, false), true, true).unwrap();
        let snap_t1 = Snapshot::parse(make_response(1_700_000_001, false), true, true).unwrap();
        assert!(
            snap_t0 != snap_t1,
            "raw snapshots still carry the latest host_unix"
        );
        assert!(snapshot_changed(None, &snap_t0));
        assert!(
            !snapshot_changed(Some(&snap_t0), &snap_t1),
            "1-second host_unix tick alone must not trigger host-changed/tooltip flicker"
        );

        // Actual setting changes alongside a host_unix tick still trigger host-changed.
        let snap_lease = Snapshot::parse(make_response(1_700_000_002, true), true, true).unwrap();
        assert!(snapshot_changed(Some(&snap_t1), &snap_lease));

        let mut snap_gate = snap_t1.clone();
        snap_gate.config.settings_access.as_mut().unwrap().gate =
            SettingsGateState::RecoveryRequired;
        assert!(snapshot_changed(Some(&snap_t1), &snap_gate));

        let mut snap_disabled = snap_t1.clone();
        snap_disabled.config.enabled = false;
        assert!(snapshot_changed(Some(&snap_t1), &snap_disabled));

        let mut snap_no_sa = snap_t1.clone();
        snap_no_sa.config.settings_access = None;
        assert!(snapshot_changed(Some(&snap_t1), &snap_no_sa));

        // Verify refresh() still persists the newest host_unix into inner.service_host
        // so OTP clock-skew display stays accurate even when publish() is skipped.
        let state = AppState::default();
        let mut tick = 1_700_000_010u64;
        let mut pipe = |req: &Request| match req {
            Request::GetStatus => Ok(status()),
            Request::GetHostSnapshot => {
                let current = tick;
                tick += 1;
                Ok(make_response(current, false))
            }
            _ => Ok(Response::Ack {
                ok: true,
                detail: String::new(),
            }),
        };
        let (old0, next0, _) = refresh(&state, |_| None, &mut pipe).unwrap();
        assert!(snapshot_changed(old0.as_ref(), &next0));
        let (old1, next1, _) = refresh(&state, |_| None, &mut pipe).unwrap();
        assert!(!snapshot_changed(old1.as_ref(), &next1));
        assert_eq!(
            state
                .lock()
                .unwrap()
                .service_host
                .as_ref()
                .and_then(|s| s.config.settings_access)
                .and_then(|sa| sa.host_unix),
            Some(1_700_000_011)
        );
    }
}
