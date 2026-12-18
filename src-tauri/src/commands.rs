use crate::{
    host,
    state::*,
    storage,
    transport::{self, blocking},
};
use std::{
    collections::HashMap,
    future::Future,
    net::Ipv4Addr,
    sync::{Arc, LazyLock, Mutex, OnceLock},
    time::Duration,
};
use tailnet_desk_capture::{
    probe_display_inventory, HardwareEncoderInfo, MfH264Encoder, VirtualDisplayStatus,
};
use tailnet_desk_protocol::{
    ControlCommand, EncodedFrame, InputEvent, ServiceIpcRequest, ServiceIpcResponse, DEFAULT_PORT,
    PIPE_NAME,
};
use tailnet_desk_service::{
    collect_local_service_snapshot, ServiceIpcClient, ServiceStatusSnapshot,
};
use tailnet_desk_tailnet::{
    CliTailscaleClient, ConnectionKind, FirewallManager, PinCredential, TailnetStatus,
    TailscaleClient, WindowsFirewallManager,
};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use tokio::time::Instant;
use zeroize::Zeroizing;

fn require_main_label(label: &str) -> R<()> {
    if label != "main" {
        return Err("Launcher required".into());
    }
    Ok(())
}

pub(crate) fn main_only(window: &WebviewWindow) -> R<()> {
    require_main_label(window.label())
}
fn tailnet_status() -> TailnetStatus {
    CliTailscaleClient::new()
        .status()
        .unwrap_or_else(|_| TailnetStatus {
            installed: false,
            running: false,
            tailnet_name: None,
            self_ip: None,
            self_peer_id: None,
            self_host_name: None,
            peers: Vec::new(),
            warning: Some("Tailscale status unavailable".into()),
        })
}

pub(crate) fn host_changed(app: &AppHandle) {
    crate::update_tray(app);
    let config = app.state::<AppState>().lock().map(|s| s.config());
    if let Ok(config) = config {
        let _ = app.emit_to("main", "tailnet://host-state-changed", config);
    }
}

#[tauri::command]
pub fn cancel_connect(window: WebviewWindow, state: State<'_, AppState>, peer_id: String) -> bool {
    window.label() == "main" && state.cancel_connect(&peer_id)
}

#[tauri::command]
pub async fn get_pending_approvals(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> R<Vec<PendingApprovalDto>> {
    let state = state.inner().clone();
    blocking(move || {
        main_only(&window)?;
        match host::bridge::run(&app, |_| None)? {
            Some((snapshot, _)) => Ok(snapshot.pending),
            None => state.pending_approvals(),
        }
    })
    .await
}

#[tauri::command]
pub async fn get_app_state(app: AppHandle, window: WebviewWindow) -> Result<AppStateDto, String> {
    main_only(&window)?;
    blocking(move || read_app_state(app)).await
}

// Probing starts and stops a Media Foundation thread, so do it once per process.
fn hardware_encoder() -> HardwareEncoderInfo {
    static ENCODER: OnceLock<HardwareEncoderInfo> = OnceLock::new();
    ENCODER.get_or_init(MfH264Encoder::probe_hardware).clone()
}

fn read_app_state(app: AppHandle) -> R<AppStateDto> {
    let state = app.state::<AppState>();
    let status = tailnet_status();
    {
        let _gate = state
            .preferences_gate
            .lock()
            .map_err(|_| "Preferences unavailable")?;
        let enabled = crate::autostart::is_auto_start_enabled();
        state.lock()?.prefs.auto_start_with_windows = enabled;
    }
    if let Ok(_guard) = state.firewall_gate.try_lock() {
        let scoped = Scope::new(&status).ok();
        let actual =
            scoped.filter(|_| WindowsFirewallManager::new().rule_exists().unwrap_or(false));
        let mut s = state.lock()?;
        if s.host
            .as_ref()
            .is_none_or(|h| Some(&h.scope) == actual.as_ref())
            || actual.is_none()
        {
            s.firewall = actual;
        }
    }
    let bridge = host::bridge::run(&app, |_| None);
    let mut snapshot = state.snapshot(
        status,
        read_service_status(app.clone()),
        probe_display_inventory(),
        hardware_encoder(),
    )?;
    snapshot.device_access = crate::device_access::snapshot(&app, &snapshot.tailnet, bridge);
    Ok(snapshot)
}

#[tauri::command]
pub async fn refresh_peers(app: AppHandle, window: WebviewWindow) -> Result<TailnetStatus, String> {
    main_only(&window)?;
    blocking(move || {
        let status = tailnet_status();
        app.emit_to("main", "tailnet://peers-updated", &status)
            .map_err(|e| e.to_string())?;
        Ok(status)
    })
    .await
}

// Each window pings every five seconds. Share one tailscale.exe run per peer.
const PING_TTL: Duration = Duration::from_millis(3500);

type Slot<V> = Arc<tokio::sync::Mutex<Option<(Instant, V)>>>;

struct Shared<K, V>(Mutex<HashMap<K, Slot<V>>>);

impl<K: std::hash::Hash + Eq, V: Clone> Shared<K, V> {
    fn new() -> Self {
        Self(Mutex::default())
    }

    // Callers for one key queue on its slot and reuse the result of the first.
    async fn get(&self, key: K, ttl: Duration, work: impl Future<Output = V>) -> V {
        let slot = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key)
            .or_default()
            .clone();
        let mut cached = slot.lock().await;
        if let Some((at, value)) = cached.as_ref() {
            if at.elapsed() < ttl {
                return value.clone();
            }
        }
        let value = work.await;
        *cached = Some((Instant::now(), value.clone()));
        value
    }
}

type Ping = R<(ConnectionKind, Option<u32>)>;

#[tauri::command]
pub async fn ping_peer(peer_ip: String) -> Result<PeerPingDto, String> {
    static PINGS: LazyLock<Shared<Ipv4Addr, Ping>> = LazyLock::new(Shared::new);
    let ip = peer_address(&peer_ip, DEFAULT_PORT)?;
    let measure = blocking(move || {
        let client = CliTailscaleClient::new();
        let peer = client.verify_peer(ip).map_err(|e| e.to_string())?;
        if peer.tailscale_ip != ip || peer.is_expired(now_unix()?) {
            return Err("Peer not verified".into());
        }
        client.ping_peer(ip).map_err(|e| e.to_string())
    });
    let (connection_kind, latency_ms) = PINGS.get(ip, PING_TTL, measure).await?;
    Ok(PeerPingDto {
        peer_ip,
        connection_kind,
        latency_ms,
    })
}

#[tauri::command]
pub async fn set_host_enabled(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    enabled: bool,
) -> R<HostConfigDto> {
    main_only(&window)?;
    let handle = app.clone();
    if let Some((snapshot, _)) = blocking(move || {
        host::bridge::run(&handle, |inner| {
            Some(ServiceIpcRequest::SetHostEnabled {
                enabled,
                initial_options: enabled.then(|| host::bridge::options_for(inner, &inner.prefs)),
            })
        })
    })
    .await?
    {
        return Ok(snapshot.config);
    }
    let handle = app.clone();
    let result =
        match blocking(move || host::request_local(&handle, &handle.state::<AppState>(), enabled))
            .await
        {
            Ok(g) if enabled => host::enable(app.clone(), state.inner().clone(), g).await,
            Ok(_) => Ok(state.lock()?.config()),
            Err(e) => Err(e),
        };
    host_changed(&app);
    result
}

#[tauri::command]
pub async fn set_unattended_pin(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    enabled: bool,
    pin: Option<String>,
) -> R<HostConfigDto> {
    let pin = pin.map(Zeroizing::new);
    main_only(&window)?;
    if enabled && pin.as_ref().is_none_or(|p| p.is_empty() || p.len() > 64) {
        return Err("PIN required".into());
    }
    let handle = app.clone();
    let (service, pin) = blocking(move || {
        let service = host::bridge::run(&handle, |_| {
            Some(ServiceIpcRequest::SetUnattendedPin {
                enabled,
                pin: pin.as_ref().filter(|_| enabled).map(|p| p.to_string()),
            })
        })?;
        Ok((service, pin))
    })
    .await?;
    if let Some((snapshot, _)) = service {
        return Ok(snapshot.config);
    }
    let handle = app.clone();
    let _devices = blocking(move || crate::device_access::invalidate_local(&handle)).await?;
    let g = state.begin_pin(enabled)?;
    host_changed(&app);
    if !enabled {
        return Ok(state.lock()?.config());
    }
    let pin = pin.filter(|p| p.len() <= 64).ok_or("PIN required")?;
    let permit = state
        .pin_gate
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| "PIN worker unavailable")?;
    if state.lock()?.pin_generation != g {
        return Err("PIN request superseded".into());
    }
    let (scope, credential) = blocking(move || {
        let _permit = permit;
        let scope = Scope::new(&tailnet_status())?;
        let value = PinCredential::from_pin(&pin).map_err(|_| "Invalid PIN")?;
        if Scope::new(&tailnet_status())? != scope {
            return Err("Tailnet changed".into());
        }
        Ok((scope, value))
    })
    .await?;
    let result = state.lock()?.commit_pin(g, scope, credential);
    host_changed(&app);
    result
}

#[tauri::command]
pub async fn respond_approval(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    request_id: String,
    allow: bool,
    remember: Option<bool>,
) -> R<bool> {
    let state = state.inner().clone();
    blocking(move || {
        main_only(&window)?;
        let remember = remember.unwrap_or(false);
        if let Some((_, ok)) = host::bridge::run(&app, |_| {
            Some(ServiceIpcRequest::RespondApproval {
                request_id: request_id.clone(),
                allow,
                remember,
            })
        })? {
            return Ok(ok);
        }
        state.respond_approval(&request_id, allow, remember)
    })
    .await
}

pub(crate) fn session_changed(app: &AppHandle, session: &SessionInfoDto) {
    let windows = app
        .state::<AppState>()
        .lock()
        .ok()
        .and_then(|inner| {
            inner
                .viewers
                .get(&session.session_id)
                .map(|s| s.window_monitors.clone())
        })
        .unwrap_or_default();
    publish_session(app, session, &windows);
}

fn publish_session(app: &AppHandle, session: &SessionInfoDto, windows: &WindowMonitors) {
    crate::update_tray(app);
    let _ = app.emit_to("main", "tailnet://session-state", session);
    for (label, ids) in windows {
        let mut info = session.clone();
        info.active_monitor_id = ids.first().copied().unwrap_or_default();
        info.window_monitors = ids.clone();
        let _ = app.emit_to(label.as_str(), "tailnet://session-state", &info);
    }
}

#[tauri::command]
pub async fn connect_peer(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    request: ConnectRequestDto,
) -> R<SessionInfoDto> {
    main_only(&window)?;
    transport::connect(app, state.inner().clone(), request).await
}

pub(crate) fn finish(app: &AppHandle, id: &str) -> bool {
    if let Ok(Some((info, windows))) = app.state::<AppState>().disconnect(Some(id)) {
        publish_session(app, &info, &windows);
        for label in windows.keys() {
            crate::viewer::destroy(app, label);
        }
        return true;
    }
    false
}

#[tauri::command]
pub async fn disconnect_session(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
) -> R<bool> {
    blocking(move || {
        let allowed = window.label() == "main"
            || app
                .state::<AppState>()
                .lock()
                .is_ok_and(|s| s.check_viewer(window.label(), &session_id).is_ok());
        Ok(allowed && finish(&app, &session_id))
    })
    .await
}

#[tauri::command]
pub async fn set_host_privacy_paused(
    app: AppHandle,
    window: WebviewWindow,
    paused: bool,
) -> R<Option<SessionInfoDto>> {
    main_only(&window)?;
    blocking(move || host::bridge::privacy(&app, Some(paused))).await
}

#[tauri::command]
pub async fn set_allow_host_curtain(
    app: AppHandle,
    window: WebviewWindow,
    enabled: bool,
) -> R<HostStatusDto> {
    main_only(&window)?;
    blocking(move || {
        let state = app.state::<AppState>();
        let _gate = state
            .preferences_gate
            .lock()
            .map_err(|_| "Preferences unavailable")?;
        let dir = storage::directory(&app)?;
        let (mut prefs, old) = {
            let inner = state.lock()?;
            (
                inner.prefs.clone(),
                host::bridge::options_for(&inner, &inner.prefs),
            )
        };
        prefs.allow_host_curtain = enabled;
        prefs.toolbar_defaults_v2 = true;
        prefs.validate()?;
        let mut next = old.clone();
        next.allow_host_curtain = enabled;
        let public = host::bridge::save_curtain(&state, old, next, || {
            storage::save_prefs(&dir, &prefs)?;
            Ok(state.lock()?.commit_preferences(&prefs))
        })?;
        let _ = app.emit("tailnet://ui-preferences-changed", &public);
        if let Some((snapshot, _)) = host::bridge::run(&app, |_| None)? {
            return Ok(snapshot.config);
        }
        host_changed(&app);
        let config = state.lock()?.config();
        Ok(config)
    })
    .await
}

#[tauri::command]
pub async fn disconnect_host_session(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> R<bool> {
    let state = state.inner().clone();
    blocking(move || {
        main_only(&window)?;
        if let Some((_, ok)) =
            host::bridge::run(&app, |_| Some(ServiceIpcRequest::DisconnectHostSession))?
        {
            return Ok(ok);
        }
        let Some(info) = state.disconnect_host()? else {
            return Ok(false);
        };
        session_changed(&app, &info);
        Ok(true)
    })
    .await
}

#[tauri::command]
pub async fn send_session_control(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
    command: ControlCommand,
) -> Result<bool, String> {
    if matches!(command, ControlCommand::Disconnect { .. }) {
        return disconnect_session(app, window, session_id).await;
    }
    crate::viewer::authorize(&*state.lock()?, window.label(), &session_id)?;
    let change = match command {
        ControlCommand::SelectMonitor { monitor_id } => {
            Some(crate::viewer::Change::Switch(monitor_id))
        }
        ControlCommand::SetActiveMonitors { ref monitor_ids } => {
            Some(crate::viewer::Change::Replace(monitor_ids.clone()))
        }
        _ => None,
    };
    if let Some(change) = change {
        return crate::viewer::change(&app, window.label(), &session_id, change)
            .await
            .map(|_| true);
    }
    let publish = changes_session(&command);
    let info = state.control(&session_id, command)?;
    if publish {
        session_changed(&app, &info);
    }
    Ok(true)
}

// Publishing reaches every window and rebuilds the tray. Skip it for requests
// such as RequestKeyframe that leave the session DTO untouched.
fn changes_session(command: &ControlCommand) -> bool {
    matches!(
        command,
        ControlCommand::SetQuality { .. }
            | ControlCommand::SetViewOnly { .. }
            | ControlCommand::SelectMonitor { .. }
            | ControlCommand::SetActiveMonitors { .. }
    )
}

#[tauri::command]
pub fn send_session_input(
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
    event: InputEvent,
    follow: Option<InputEvent>,
) -> Result<bool, String> {
    if event != InputEvent::ReleaseAllKeys && !window.is_focused().unwrap_or(false) {
        return Ok(false);
    }
    match follow {
        Some(action) => state.viewer_input_with(window.label(), &session_id, event, Some(action)),
        None => state.viewer_input(window.label(), &session_id, event),
    }
}

#[tauri::command]
pub async fn sync_clipboard(
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
    text: String,
) -> Result<bool, String> {
    let state = state.inner().clone();
    blocking(move || {
        state.lock()?.check_viewer(window.label(), &session_id)?;
        if !window.is_focused().unwrap_or(false) {
            return Ok(false);
        }
        // The legacy queue checks sequence and digest together under the native lock.
        state.clipboard(&session_id, text)
    })
    .await
}

#[tauri::command]
pub async fn get_service_status(app: AppHandle, window: WebviewWindow) -> R<ServiceStatusSnapshot> {
    main_only(&window)?;
    blocking(move || Ok(read_service_status(app))).await
}

fn read_service_status(app: AppHandle) -> ServiceStatusSnapshot {
    if let Ok(ServiceIpcResponse::Status {
        running_as_system,
        active_session_id,
        active_desktop,
        sas_policy_enabled,
        version,
        build_sha,
        ..
    }) = ServiceIpcClient::default_pipe().request(&ServiceIpcRequest::GetStatus)
    {
        return ServiceStatusSnapshot {
            running_as_system,
            active_session_id,
            active_desktop,
            sas_policy_enabled,
            pipe_name: PIPE_NAME.into(),
            version,
            build_sha,
        };
    }
    let _ = app.emit(
        "tailnet://service-alert",
        serde_json::json!({
            "level": "warning", "code": "serviceUnavailable",
            "message": "Service unavailable. Showing local desktop status."
        }),
    );
    collect_local_service_snapshot()
}

#[tauri::command]
pub async fn get_virtual_display_status(window: WebviewWindow) -> R<VirtualDisplayStatus> {
    main_only(&window)?;
    blocking(|| Ok(probe_display_inventory())).await
}

pub(crate) fn frame_ready(
    app: &AppHandle,
    session_id: &str,
    frame: &EncodedFrame,
    label: String,
) -> tauri::Result<()> {
    let state = app.state::<AppState>();
    state.notify_frame(session_id, frame.monitor_id, &label, || {
        app.emit_to(
            label.as_str(),
            "tailnet://frame-ready",
            serde_json::json!({
                "sessionId": session_id, "sequence": frame.sequence,
                "width": frame.width, "height": frame.height,
                "monitorId": frame.monitor_id, "codec": frame.codec
            }),
        )
    })
}

fn firewall_result(response: ServiceIpcResponse) -> R<()> {
    use tailnet_desk_protocol::ErrorCode;
    let detail = match response {
        ServiceIpcResponse::Ack { ok: true, .. } => return Ok(()),
        ServiceIpcResponse::Error {
            code: ErrorCode::Unauthorized,
            ..
        } => return Err("[td:firewall.unauthorized] Firewall permission denied".into()),
        ServiceIpcResponse::Error { message, .. } => message.to_ascii_lowercase(),
        _ => String::new(),
    };
    // Older services encode both rule and adapter failures as Internal.
    if detail.contains("foreign") || detail.contains("ambiguous") {
        Err("[td:firewall.foreignRule] Conflicting firewall rule".into())
    } else if detail.contains("tailscale") || detail.contains("adapter verification") {
        Err("[td:firewall.tailscaleOffline] Tailscale adapter unavailable".into())
    } else {
        Err("[td:firewall.failed] Firewall update failed".into())
    }
}

#[test]
fn firewall_diagnostics_distinguish_denial_conflict_and_adapter_failure() {
    use tailnet_desk_protocol::ErrorCode;
    for (code, message, expected) in [
        (
            ErrorCode::Unauthorized,
            "access denied",
            "firewall.unauthorized",
        ),
        (
            ErrorCode::Internal,
            "foreign or ambiguous firewall rule",
            "firewall.foreignRule",
        ),
        (
            ErrorCode::Internal,
            "Tailscale status or adapter verification failed",
            "firewall.tailscaleOffline",
        ),
        (ErrorCode::Internal, "operation failed", "firewall.failed"),
    ] {
        let error = firewall_result(ServiceIpcResponse::Error {
            code,
            message: message.into(),
        })
        .unwrap_err();
        assert!(error.starts_with(&format!("[td:{expected}]")));
    }
    assert!(firewall_result(ServiceIpcResponse::Ack {
        ok: true,
        detail: String::new()
    })
    .is_ok());
    assert!(firewall_result(ServiceIpcResponse::Ack {
        ok: false,
        detail: String::new()
    })
    .is_err());
}

#[tauri::command]
pub async fn set_host_firewall(
    window: WebviewWindow,
    state: State<'_, AppState>,
    enabled: bool,
) -> R<HostConfigDto> {
    main_only(&window)?;
    let _guard = state.firewall_gate.lock().await;
    let saved = state.lock()?.firewall.clone();
    let scope = blocking(move || {
        let scope = if enabled { None } else { saved }
            .map(Ok)
            .unwrap_or_else(|| Scope::new(&tailnet_status()))
            .map_err(|_| "[td:firewall.tailscaleOffline] Tailscale unavailable")?;
        let req = ServiceIpcRequest::ConfigureFirewall {
            port: DEFAULT_PORT,
            interface_ip: scope.ip.to_string(),
            enable: enabled,
        };
        let response = ServiceIpcClient::default_pipe()
            .request(&req)
            .map_err(|_| "[td:service.unavailable] Service unavailable")?;
        firewall_result(response)?;
        Ok(scope)
    })
    .await?;
    let mut s = state.lock()?;
    s.firewall = enabled.then_some(scope);
    Ok(s.config())
}

#[tauri::command]
pub fn get_ui_preferences(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> R<UiPreferencesDto> {
    Ok(state.lock()?.window_preferences(window.label()))
}

#[tauri::command]
pub async fn update_ui_preferences(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    prefs: UiPreferencesDto,
) -> R<UiPreferencesDto> {
    let state = state.inner().clone();
    blocking(move || {
        main_only(&window)?;
        let mut theme_changed = false;
        let saved = persist_preferences(&app, &state, |inner| {
            theme_changed = inner.prefs.theme != prefs.theme;
            Ok(launcher_preferences(inner, prefs))
        })?;
        // Queue native window work only after the preferences gate is released.
        if theme_changed {
            let _ = crate::native_theme::refresh(&app);
        }
        Ok(saved)
    })
    .await
}

fn launcher_preferences(inner: &Inner, mut next: UiPreferencesDto) -> UiPreferencesDto {
    // Dedicated commands own these fields. A stale full-form save cannot undo them.
    next.file_receive_dir
        .clone_from(&inner.prefs.file_receive_dir);
    next.peer_aliases.clone_from(&inner.prefs.peer_aliases);
    next.hidden_peer_ids
        .clone_from(&inner.prefs.hidden_peer_ids);
    next.magnetic_snap = inner.prefs.magnetic_snap;
    next.toolbar_click_only = inner.prefs.toolbar_click_only;
    next.auto_start_with_windows = inner.prefs.auto_start_with_windows;
    next.allow_uac_control = inner.prefs.allow_uac_control;
    next.allow_host_curtain = inner.prefs.allow_host_curtain;
    next
}

#[tauri::command]
pub async fn set_allow_uac_control(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    enabled: bool,
) -> R<HostConfigDto> {
    let state = state.inner().clone();
    blocking(move || {
        main_only(&window)?;
        let _gate = state
            .preferences_gate
            .lock()
            .map_err(|_| "Preferences unavailable")?;
        let Some((snapshot, _)) = host::bridge::run(&app, |inner| {
            let mut opts = host::bridge::options_for(inner, &inner.prefs);
            opts.allow_uac_control = enabled;
            Some(ServiceIpcRequest::SetHostOptions { options: opts })
        })?
        else {
            return Err("[td:service.unavailable] Service unavailable".into());
        };
        let mut prefs = state.lock()?.prefs.clone();
        prefs.allow_uac_control = snapshot.config.allow_uac_control;
        prefs.toolbar_defaults_v2 = true;
        prefs.validate()?;
        if let Ok(dir) = storage::directory(&app) {
            if let Err(err) = storage::save_prefs(&dir, &prefs) {
                tracing::warn!(%err, "failed to mirror allow_uac_control in preferences.json");
            }
        }
        let public = state.lock()?.commit_preferences(&prefs);
        let _ = app.emit("tailnet://ui-preferences-changed", &public);
        Ok(snapshot.config)
    })
    .await
}

#[tauri::command]
pub async fn set_auto_start(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    enabled: bool,
) -> R<UiPreferencesDto> {
    let state = state.inner().clone();
    blocking(move || {
        main_only(&window)?;
        let _gate = state
            .preferences_gate
            .lock()
            .map_err(|_| "Preferences unavailable")?;
        crate::autostart::change(enabled, || {
            persist_locked(&app, &state, |inner| {
                let mut prefs = inner.prefs.clone();
                prefs.auto_start_with_windows = enabled;
                Ok(prefs)
            })
        })
    })
    .await
}

#[tauri::command]
pub async fn update_viewer_toolbar(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    hidden_toolbar_items: Vec<String>,
) -> R<UiPreferencesDto> {
    let state = state.inner().clone();
    blocking(move || {
        set_viewer_preference(&app, &window, &state, |prefs| {
            prefs.hidden_toolbar_items = hidden_toolbar_items;
            prefs.toolbar_defaults_v2 = true;
        })
    })
    .await
}

pub(crate) fn update_preferences(
    app: &AppHandle,
    edit: impl FnOnce(&mut UiPreferencesDto) -> R<()>,
) -> R<UiPreferencesDto> {
    persist_preferences(app, &app.state::<AppState>(), |s| {
        let mut prefs = s.prefs.clone();
        edit(&mut prefs)?;
        Ok(prefs)
    })
}

#[tauri::command]
pub async fn set_peer_alias(
    app: AppHandle,
    window: WebviewWindow,
    peer_id: String,
    alias: Option<String>,
) -> R<UiPreferencesDto> {
    blocking(move || {
        main_only(&window)?;
        update_preferences(&app, |p| {
            if let Some(value) = alias {
                p.peer_aliases.insert(peer_id, value);
            } else {
                p.peer_aliases.remove(&peer_id);
            }
            Ok(())
        })
    })
    .await
}

#[tauri::command]
pub async fn set_peer_hidden(
    app: AppHandle,
    window: WebviewWindow,
    peer_id: String,
    hidden: bool,
) -> R<UiPreferencesDto> {
    blocking(move || {
        main_only(&window)?;
        update_preferences(&app, |prefs| {
            prefs.set_peer_hidden(peer_id, hidden);
            Ok(())
        })
    })
    .await
}

#[tauri::command]
pub async fn set_hidden_peers(
    app: AppHandle,
    window: WebviewWindow,
    peer_ids: Vec<String>,
) -> R<UiPreferencesDto> {
    blocking(move || {
        main_only(&window)?;
        let ids = normalize_hidden_peers(&peer_ids);
        update_preferences(&app, |prefs| {
            prefs.hidden_peer_ids = ids;
            Ok(())
        })
    })
    .await
}

#[tauri::command]
pub async fn set_magnetic_snap(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    enabled: bool,
) -> R<UiPreferencesDto> {
    let state = state.inner().clone();
    blocking(move || {
        set_viewer_preference(&app, &window, &state, |prefs| prefs.magnetic_snap = enabled)
    })
    .await
}

#[tauri::command]
pub async fn set_toolbar_click_only(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    enabled: bool,
) -> R<UiPreferencesDto> {
    let state = state.inner().clone();
    blocking(move || {
        set_viewer_preference(&app, &window, &state, |prefs| {
            prefs.toolbar_click_only = enabled
        })
    })
    .await
}

fn set_viewer_preference(
    app: &AppHandle,
    window: &WebviewWindow,
    state: &AppState,
    update: impl FnOnce(&mut UiPreferencesDto),
) -> R<UiPreferencesDto> {
    persist_preferences(app, state, |s| {
        s.viewer_preference_update(window.label(), update)
    })?;
    Ok(state.lock()?.window_preferences(window.label()))
}

pub(crate) fn persist_preferences(
    app: &AppHandle,
    state: &AppState,
    update: impl FnOnce(&Inner) -> R<UiPreferencesDto>,
) -> R<UiPreferencesDto> {
    let _gate = state
        .preferences_gate
        .lock()
        .map_err(|_| "Preferences unavailable")?;
    persist_locked(app, state, update)
}

// Both callers hold preferences_gate through the full commit or rollback.
fn persist_locked(
    app: &AppHandle,
    state: &AppState,
    update: impl FnOnce(&Inner) -> R<UiPreferencesDto>,
) -> R<UiPreferencesDto> {
    let dir = storage::directory(app)?;
    let (prefs, old, next) = {
        let inner = state.lock()?;
        let mut prefs = update(&inner)?;
        prefs.toolbar_defaults_v2 = true;
        prefs.validate()?;
        let old = host::bridge::options_for(&inner, &inner.prefs);
        let next = host::bridge::options_for(&inner, &prefs);
        (prefs, old, next)
    };
    let public = host::bridge::save_options(state, old, next, || {
        storage::save_prefs(&dir, &prefs)?;
        let mut inner = state.lock()?;
        crate::viewer::magnet::MAGNETIC_SNAP
            .store(prefs.magnetic_snap, std::sync::atomic::Ordering::Release);
        Ok(inner.commit_preferences(&prefs))
    })?;
    let _ = app.emit("tailnet://ui-preferences-changed", &public);
    Ok(prefs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_launcher_save_preserves_toolbar_click_only_and_allow_uac_control() {
        let state = AppState::default();
        let mut inner = state.lock().unwrap();
        for enabled in [true, false] {
            let stale = inner.prefs.clone();
            inner.prefs.toolbar_click_only = enabled;
            inner.prefs.allow_uac_control = !enabled;
            inner.prefs.allow_host_curtain = !enabled;
            inner.prefs.set_peer_hidden("pc".into(), enabled);
            let merged = launcher_preferences(&inner, stale);
            assert_eq!(merged.hidden_peer_ids, inner.prefs.hidden_peer_ids);
            assert_eq!(merged.toolbar_click_only, enabled);
            assert_eq!(merged.allow_uac_control, !enabled);
            assert_eq!(merged.allow_host_curtain, !enabled);
        }
    }

    #[test]
    fn only_commands_that_change_the_session_are_published() {
        assert!(!changes_session(&ControlCommand::RequestKeyframe));
        assert!(!changes_session(&ControlCommand::SendSas));
        assert!(changes_session(&ControlCommand::SetViewOnly {
            view_only: true
        }));
        assert!(changes_session(&ControlCommand::SetQuality {
            profile: tailnet_desk_protocol::QualityProfile::Auto,
            target_fps: 30,
        }));
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_pings_share_one_run_until_the_result_expires() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let shared = Shared::<u8, usize>::new();
        let runs = AtomicUsize::new(0);
        let work = || async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            runs.fetch_add(1, Ordering::SeqCst) + 1
        };
        let get = |key| shared.get(key, PING_TTL, work());
        assert_eq!(tokio::join!(get(1), get(1), get(1)), (1, 1, 1));
        tokio::time::advance(PING_TTL - Duration::from_millis(1)).await;
        assert_eq!(get(1).await, 1);
        // Another peer is measured on its own.
        assert_eq!(get(2).await, 2);
        tokio::time::advance(PING_TTL).await;
        assert_eq!(get(1).await, 3);
    }

    #[test]
    fn main_only_label_guard_rejects_viewer_and_non_main_windows() {
        assert!(require_main_label("main").is_ok());
        for denied in ["", "viewer", "viewer-1", "MAIN", "main-2"] {
            assert_eq!(
                require_main_label(denied),
                Err("Launcher required".to_owned())
            );
        }
    }
}
