//! Only host administration crosses the authenticated service pipe.
//! All blocking operations run off the WebView thread and outside the session lock.
use crate::{commands, state::*};
use std::time::Duration;
use tailnet_desk_protocol::{
    AuthMode, DesktopKind, QualityProfile, ServiceHostOptions, ServiceHostSession,
    ServiceIpcRequest as Request, ServiceIpcResponse as Response,
};
use tailnet_desk_service::ServiceIpcClient;
use tauri::{AppHandle, Emitter, Manager};
use windows::{
    core::{w, HRESULT, PCWSTR},
    Win32::{
        Foundation::ERROR_SERVICE_DOES_NOT_EXIST,
        System::Services::{
            CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
            SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS,
            SERVICE_STOPPED,
        },
    },
};
use zeroize::Zeroize;

const UNAVAILABLE: &str = "[td:service.unavailable] Service unavailable";

// Only a missing or stopped service permits a local listener. In particular a
// busy pipe, rejected caller or service upgrade must not create a second host.
pub(crate) fn service_running() -> R<bool> {
    // SAFETY: Query-only handles are closed immediately after their last use.
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
            .map_err(|_| UNAVAILABLE)?;
        let handle = OpenServiceW(scm, w!("TailnetDeskSvc"), SERVICE_QUERY_STATUS);
        let _ = CloseServiceHandle(scm);
        let service = match handle {
            Ok(h) => h,
            Err(e) if e.code() == HRESULT::from_win32(ERROR_SERVICE_DOES_NOT_EXIST.0) => {
                return Ok(false)
            }
            Err(_) => return Err(UNAVAILABLE.into()),
        };
        let mut status = SERVICE_STATUS::default();
        let result = QueryServiceStatus(service, &mut status);
        let _ = CloseServiceHandle(service);
        result.map_err(|_| UNAVAILABLE)?;
        match status.dwCurrentState {
            SERVICE_RUNNING => Ok(true),
            SERVICE_STOPPED => Ok(false),
            _ => Err(UNAVAILABLE.into()),
        }
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct Snapshot {
    pub config: HostConfigDto,
    pub session: Option<ServiceHostSession>,
    pub pending: Vec<PendingApprovalDto>,
    pub device_access: Option<tailnet_desk_protocol::DeviceAccess>,
}

impl Snapshot {
    fn parse(response: Response, firewall: bool, system: bool) -> R<Self> {
        let Response::HostSnapshot {
            enabled,
            bind_ip,
            port,
            unattended_pin_configured,
            host_fingerprint_sha256,
            allow_uac_control,
            allow_host_curtain,
            active_session,
            pending_approvals,
            device_access,
            recovery,
        } = response
        else {
            return Err(UNAVAILABLE.into());
        };
        let mut auth_modes = vec![AuthMode::HostApprovalPopup];
        if unattended_pin_configured {
            auth_modes.push(AuthMode::UnattendedPin);
        }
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
                uac_control_ready: system && allow_uac_control,
                allow_uac_control: system && allow_uac_control,
                allow_host_curtain,
                recovery,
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

    pub fn session_info(&self) -> Option<SessionInfoDto> {
        let s = self.session.as_ref()?;
        let ready = s.active_desktop == DesktopKind::Default
            || (s.active_desktop == DesktopKind::Winlogon
                && self.config.uac_control_ready
                && s.uac_control_active);
        Some(SessionInfoDto {
            is_host: true,
            privacy_paused: s.privacy_paused,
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
            uipi_blocked: false,
            can_add_virtual_display: false,
            can_remove_virtual_display: false,
            managed_virtual_ids: vec![],
            vdd_unavailable_reason: None,
        })
    }
}

pub fn options(prefs: &UiPreferencesDto) -> ServiceHostOptions {
    ServiceHostOptions {
        share_clipboard_to_viewer: prefs.share_clipboard_to_viewer,
        auto_create_vdd_on_headless: prefs.auto_create_vdd_on_headless,
        allow_remote_vdd_control: prefs.allow_remote_vdd_control,
        cleanup_temp_vdd_on_disconnect: prefs.cleanup_temp_vdd_on_disconnect,
        allow_uac_control: prefs.allow_uac_control,
        allow_host_curtain: prefs.allow_host_curtain,
    }
}

pub(crate) fn options_for(inner: &Inner, prefs: &UiPreferencesDto) -> ServiceHostOptions {
    let mut opts = options(prefs);
    if let Some(snapshot) = &inner.service_host {
        opts.allow_uac_control = snapshot.config.allow_uac_control;
        opts.allow_host_curtain = snapshot.config.allow_host_curtain;
    }
    opts
}

fn request(req: &Request) -> R<Response> {
    ServiceIpcClient::default_pipe()
        .request(req)
        .map_err(|_| UNAVAILABLE.into())
}

type Pipe<'a> = &'a mut dyn FnMut(&Request) -> R<Response>;

fn authenticate(pipe: Pipe<'_>) -> R<bool> {
    match pipe(&Request::GetStatus)? {
        Response::Status {
            running_as_system: true,
            allow_uac_control,
            ..
        } => Ok(allow_uac_control),
        _ => Err(UNAVAILABLE.into()),
    }
}

fn change(pipe: Pipe<'_>, mut req: Request) -> R<bool> {
    let result = pipe(&req);
    if let Request::SetUnattendedPin {
        pin: Some(value), ..
    } = &mut req
    {
        value.zeroize();
    }
    match result? {
        Response::Ack { ok: true, .. } | Response::HostSnapshot { .. } => Ok(true),
        Response::Ack { ok: false, .. }
            if matches!(
                req,
                Request::RespondApproval { .. }
                    | Request::DisconnectHostSession
                    | Request::SetHostPrivacyPaused { .. }
            ) =>
        {
            Ok(false)
        }
        Response::Error { code, message }
            if matches!(
                req,
                Request::SetHostEnabled { .. } | Request::SetHostOptions { .. }
            ) =>
        {
            use tailnet_desk_protocol::ErrorCode;
            Err(match (code, message.as_str()) {
                (ErrorCode::Unauthorized, "administrator required for host configuration") => {
                    "[td:host.adminRequired] Administrator access required"
                }
                (ErrorCode::Unauthorized, "host configuration belongs to another account") => {
                    "[td:host.ownerRequired] Sign in with the original host account"
                }
                (ErrorCode::Internal, "Tailscale is offline or unavailable") => {
                    "[td:host.offline] Tailscale is offline"
                }
                _ => "Host request rejected",
            }
            .into())
        }
        _ => Err("Host request rejected".into()),
    }
}

// Called with preferences_gate held. Serialize the service update and disk
// commit with snapshot reads and host activation.
pub fn save_options<T>(
    state: &AppState,
    old: ServiceHostOptions,
    next: ServiceHostOptions,
    save: impl FnOnce() -> R<T>,
) -> R<T> {
    if old == next {
        return save();
    }
    save_options_inner(state, old, next, false, save)
}

pub fn save_curtain<T>(
    state: &AppState,
    old: ServiceHostOptions,
    next: ServiceHostOptions,
    save: impl FnOnce() -> R<T>,
) -> R<T> {
    save_options_inner(state, old, next, true, save)
}

fn save_options_inner<T>(
    state: &AppState,
    mut old: ServiceHostOptions,
    mut next: ServiceHostOptions,
    curtain: bool,
    save: impl FnOnce() -> R<T>,
) -> R<T> {
    let _gate = state.service_gate.lock().map_err(|_| UNAVAILABLE)?;
    if !service_running()? {
        return save();
    }
    let service_allow_uac = authenticate(&mut request)?;
    let Response::HostSnapshot {
        allow_host_curtain, ..
    } = request(&Request::GetHostSnapshot)?
    else {
        return Err(UNAVAILABLE.into());
    };
    old.allow_host_curtain = allow_host_curtain;
    if !curtain {
        next.allow_host_curtain = allow_host_curtain;
    }
    if old.allow_uac_control == next.allow_uac_control {
        // Preserve authoritative service UAC policy during unrelated preference saves.
        old.allow_uac_control = service_allow_uac;
        next.allow_uac_control = service_allow_uac;
    }
    change(&mut request, Request::SetHostOptions { options: next })?;
    let result = save();
    if result.is_err() {
        change(&mut request, Request::SetHostOptions { options: old })?;
    }
    result
}

fn failed_snapshot(inner: &mut Inner) -> Option<Snapshot> {
    inner.service_failures = inner.service_failures.saturating_add(1);
    if inner.service_failures >= 3 {
        return inner.service_host.take();
    }
    None
}

pub fn run(
    app: &AppHandle,
    command: impl FnOnce(&Inner) -> Option<Request>,
) -> R<Option<(Snapshot, bool)>> {
    let state = app.state::<AppState>();
    let _gate = state.service_gate.lock().map_err(|_| UNAVAILABLE)?;
    let running = service_running();
    if matches!(running, Ok(false)) {
        let stopped = {
            let mut inner = state.lock()?;
            inner.service_failures = 0;
            inner.service_host.take()
        };
        if let Some(old) = stopped {
            publish(app, Some(&old), None);
        }
        return Ok(None);
    }
    let (old, next, ok) = match running.and_then(|_| refresh(&state, command, &mut request)) {
        Ok(value) => value,
        Err(error) => {
            // Retire stale UI state without authorizing a fallback listener.
            if error == UNAVAILABLE {
                let stale = failed_snapshot(&mut *state.lock()?);
                if let Some(old) = stale {
                    publish(app, Some(&old), None);
                }
            }
            return Err(error);
        }
    };
    if old.as_ref() != Some(&next) {
        publish(app, old.as_ref(), Some(&next));
    }
    Ok(Some((next, ok)))
}

fn refresh(
    state: &AppState,
    command: impl FnOnce(&Inner) -> Option<Request>,
    pipe: Pipe<'_>,
) -> R<(Option<Snapshot>, Snapshot, bool)> {
    authenticate(pipe)?;
    let req = {
        let mut inner = state.lock()?;
        if inner.service_host.is_none() {
            inner.host_generation += 1;
            inner.pin_generation += 1;
            inner.stop_host();
            inner.credential = None;
        }
        // Activation is one authorized operation. Polling is always read-only.
        command(&inner)
    };
    let ok = req
        .map(|req| change(pipe, req))
        .transpose()?
        .unwrap_or(true);
    let response = pipe(&Request::GetHostSnapshot)?;
    let (old, next) = {
        let mut inner = state.lock()?;
        let next = Snapshot::parse(response, inner.firewall.is_some(), true)?;
        inner.service_failures = 0;
        (inner.service_host.replace(next.clone()), next)
    };
    Ok((old, next, ok))
}

fn publish(app: &AppHandle, old: Option<&Snapshot>, next: Option<&Snapshot>) {
    if let Some(s) = next {
        for p in s.new_approvals(old) {
            let _ = app.emit_to("main", "tailnet://approval-requested", p);
        }
    }
    if old.and_then(|s| s.session.as_ref()) != next.and_then(|s| s.session.as_ref())
        || old.map(|s| s.config.allow_host_curtain) != next.map(|s| s.config.allow_host_curtain)
    {
        if let Some(mut ended) = old.and_then(Snapshot::session_info) {
            if next
                .and_then(|s| s.session.as_ref())
                .is_none_or(|s| s.session_id != ended.session_id)
            {
                ended.state = "disconnected".into();
                let _ = app.emit_to("main", "tailnet://session-state", ended);
            }
        }
        if let Some(info) = next.and_then(Snapshot::session_info) {
            let _ = app.emit_to("main", "tailnet://session-state", info);
        }
    }
    commands::host_changed(app);
}

pub fn privacy(app: &AppHandle, paused: Option<bool>) -> R<Option<SessionInfoDto>> {
    if let Some((snapshot, ok)) = run(app, |inner| {
        let paused = paused.or_else(|| {
            Some(
                !inner
                    .service_host
                    .as_ref()?
                    .session
                    .as_ref()?
                    .privacy_paused,
            )
        })?;
        Some(Request::SetHostPrivacyPaused { paused })
    })? {
        let info = snapshot.session_info();
        if let Some(live) = &info {
            commands::session_changed(app, live);
            if !ok {
                return Err("Privacy change rejected".into());
            }
        }
        return Ok(info);
    }
    super::privacy::set_local(app, paused, None)
}

pub fn tray_action(app: &AppHandle) -> R<()> {
    if run(app, |inner| {
        let snapshot = inner.service_host.as_ref()?;
        if snapshot.session.is_some() {
            Some(Request::DisconnectHostSession)
        } else if snapshot.config.enabled {
            Some(Request::SetHostEnabled {
                enabled: false,
                initial_options: None,
            })
        } else {
            None
        }
    })?
    .is_none()
    {
        let state = app.state::<AppState>();
        if let Some(info) = state.disconnect_host()? {
            commands::session_changed(app, &info);
        } else {
            let stopped = super::request_local(app, &state, false);
            commands::host_changed(app);
            stopped?;
        }
    }
    Ok(())
}

fn poll_delay(hidden: bool, snapshot: Option<&Snapshot>) -> Duration {
    // A listening service reports new approvals only through GetHostSnapshot.
    // While connected the worker rejects concurrent attempts. A reconnecting
    // peer can request fresh approval, so keep the short interval then too.
    let idle = snapshot.is_none_or(|s| {
        s.pending.is_empty()
            && (!s.config.enabled || s.session.as_ref().is_some_and(|v| v.state == "connected"))
    });
    Duration::from_secs(if hidden && idle { 5 } else { 1 })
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
                poll_delay(hidden, result.as_ref().map(|(snapshot, _)| snapshot))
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

    fn response(policy: bool, requests: &[&str]) -> Response {
        Response::HostSnapshot {
            enabled: true,
            bind_ip: Some("100.64.0.1".into()),
            port: DEFAULT_PORT,
            unattended_pin_configured: true,
            host_fingerprint_sha256: Some("f".repeat(64)),
            allow_uac_control: policy,
            allow_host_curtain: false,
            active_session: Some(ServiceHostSession {
                privacy_paused: false,
                host_curtain_active: false,
                session_id: "remote".into(),
                peer_id: "peer".into(),
                peer_name: "Remote".into(),
                peer_ip: "100.64.0.2".into(),
                state: "connected".into(),
                view_only: false,
                active_desktop: DesktopKind::Winlogon,
                uac_control_active: true,
            }),
            device_access: None,
            recovery: Default::default(),
            pending_approvals: requests
                .iter()
                .map(|id| ServiceApprovalItem {
                    request_id: (*id).into(),
                    peer_id: "p".into(),
                    peer_name: "P".into(),
                    peer_ip: "100.64.0.3".into(),
                    requested_at_unix: 1,
                    can_remember: false,
                    view_only: false,
                })
                .collect(),
        }
    }

    #[test]
    fn only_hidden_inactive_or_busy_hosts_without_pending_prompts_poll_less_often() {
        let fast = Duration::from_secs(1);
        let slow = Duration::from_secs(5);
        assert_eq!(poll_delay(false, None), fast);
        assert_eq!(poll_delay(true, None), slow);
        let mut s = Snapshot::parse(response(false, &["new"]), false, true).unwrap();
        assert_eq!(poll_delay(true, Some(&s)), fast);
        s.pending.clear();
        assert_eq!(poll_delay(false, Some(&s)), fast);
        assert_eq!(poll_delay(true, Some(&s)), slow);
        s.session.as_mut().unwrap().state = "reconnecting".into();
        assert_eq!(poll_delay(true, Some(&s)), fast);
        s.session = None;
        assert_eq!(poll_delay(true, Some(&s)), fast);
        s.config.enabled = false;
        assert_eq!(poll_delay(true, Some(&s)), slow);
    }

    #[test]
    fn service_privacy_and_curtain_are_not_inferred_from_uac() {
        let mut value = response(false, &[]);
        let Response::HostSnapshot {
            allow_host_curtain,
            active_session: Some(session),
            ..
        } = &mut value
        else {
            panic!()
        };
        *allow_host_curtain = true;
        session.privacy_paused = true;
        let snapshot = Snapshot::parse(value, false, true).unwrap();
        let info = snapshot.session_info().unwrap();
        assert!(
            snapshot.config.allow_host_curtain
                && info.is_host
                && info.privacy_paused
                && info.can_host_curtain
        );
        assert!(!info.host_curtain_active && !snapshot.config.allow_uac_control);
        let state = AppState::default();
        let mut inner = state.lock().unwrap();
        inner.service_host = Some(snapshot);
        assert!(options_for(&inner, &inner.prefs).allow_host_curtain);
        assert!(!change(
            &mut |_| Ok(Response::Ack {
                ok: false,
                detail: String::new()
            }),
            Request::SetHostPrivacyPaused { paused: true }
        )
        .unwrap());
    }

    #[test]
    fn consecutive_failures_retire_the_snapshot_once() {
        let state = AppState::default();
        let mut inner = state.lock().unwrap();
        inner.service_host =
            Some(Snapshot::parse(response(true, &["pending"]), false, true).unwrap());
        assert!(failed_snapshot(&mut inner).is_none());
        assert!(failed_snapshot(&mut inner).is_none());
        assert!(inner.service_host.is_some());
        assert!(failed_snapshot(&mut inner).is_some());
        assert!(inner.service_host.is_none());
        assert!(failed_snapshot(&mut inner).is_none());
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
                },
                Request::GetHostSnapshot => response(false, &[]),
                _ => Response::Ack {
                    ok: true,
                    detail: String::new(),
                },
            })
        };
        state.lock().unwrap().service_failures = 2;
        refresh(&state, |_| None, &mut pipe).unwrap();
        assert_eq!(state.lock().unwrap().service_failures, 0);
        refresh(
            &state,
            |inner| {
                Some(Request::SetHostEnabled {
                    enabled: true,
                    initial_options: Some(options(&inner.prefs)),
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
                    initial_options: Some(_)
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
                },
            )
            .unwrap_err();
            assert!(error.starts_with(&format!("[td:{code}]")));
            assert!(!error.contains(message));
        }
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
            Request::DisconnectHostSession,
            Request::SetUnattendedPin {
                enabled: false,
                pin: None,
            },
            Request::SetHostEnabled {
                enabled: true,
                initial_options: None,
            },
            Request::RespondApproval {
                request_id: "a".into(),
                allow: true,
                remember: false,
            },
            Request::SetHostOptions {
                options: Default::default(),
            },
        ] {
            assert_eq!(
                change(&mut denied, req).unwrap_err(),
                "Host request rejected"
            );
        }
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
    fn all_host_preferences_and_only_host_preferences_trigger_sync() {
        let mut prefs = UiPreferencesDto::default();
        let before = options(&prefs);
        prefs.hidden_toolbar_items.clear();
        prefs.clipboard_auto_sync = false;
        assert_eq!(before, options(&prefs));
        prefs.share_clipboard_to_viewer = false;
        prefs.auto_create_vdd_on_headless = true;
        prefs.allow_remote_vdd_control = true;
        prefs.cleanup_temp_vdd_on_disconnect = true;
        prefs.allow_uac_control = false;
        let after = options(&prefs);
        assert!(!after.share_clipboard_to_viewer && after.auto_create_vdd_on_headless);
        assert!(after.allow_remote_vdd_control && after.cleanup_temp_vdd_on_disconnect);
        assert!(!after.allow_uac_control);
        assert_ne!(before, after);

        // options_for preserves authoritative service_host UAC state over local prefs.
        let state = AppState::default();
        let mut inner = state.lock().unwrap();
        assert!(!options_for(&inner, &prefs).allow_uac_control);
        inner.service_host = Some(Snapshot::parse(response(true, &[]), false, true).unwrap());
        assert!(options_for(&inner, &prefs).allow_uac_control);
        inner.service_host = Some(Snapshot::parse(response(false, &[]), false, true).unwrap());
        let prefs_on = UiPreferencesDto {
            allow_uac_control: true,
            ..Default::default()
        };
        assert!(!options_for(&inner, &prefs_on).allow_uac_control);
    }
}
