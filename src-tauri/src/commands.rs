use crate::{
    host::{
        self,
        bridge::options::{
            change_everywhere, change_in_service, confirm, look_again, needs_admin, Files,
            HostOption,
        },
    },
    state::*,
    storage,
    text::Lang,
    transport::{self, blocking},
};
use serde::Serialize;
use std::{
    collections::HashMap,
    future::Future,
    net::Ipv4Addr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock, Mutex, OnceLock, PoisonError,
    },
    time::Duration,
};
use tailnet_desk_capture::{
    probe_display_inventory, HardwareEncoderInfo, MfH264Encoder, VirtualDisplayStatus,
};
use tailnet_desk_protocol::{
    CodecFailReason, ControlCommand, DiagSummary, EncodedFrame, InputEvent, OneTimeCodeIssued,
    OneTimeCodeSummary, PeerTagPolicy, SecurityLogEntry, ServiceIpcRequest, ServiceIpcResponse,
    SettingsAccessSnapshot, TotpStatus, UnattendedAuthMode, VideoCodec, VideoCodecPreference,
    DEFAULT_PORT, PIPE_NAME,
};
use tailnet_desk_service::{
    collect_local_service_snapshot, ServiceIpcClient, ServiceStatusSnapshot,
};
use tailnet_desk_tailnet::{
    CliTailscaleClient, ConnectionKind, ExistingFirewallRule, PeerSummary, PinCredential,
    TailnetError, TailnetStatus, TailscaleClient, WindowsFirewallManager,
};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use tokio::time::Instant;
use zeroize::{Zeroize, Zeroizing};

fn require_main_label(label: &str) -> R<()> {
    if label != "main" {
        return Err("Launcher required".into());
    }
    Ok(())
}

pub(crate) fn main_only(window: &WebviewWindow) -> R<()> {
    require_main_label(window.label())
}
fn classify_tailnet_status_error(has_executable: bool, err: TailnetError) -> TailnetStatus {
    let warning = match err {
        TailnetError::TailscaleUnavailable(detail)
            if has_executable && detail.contains("invalid Tailscale publisher") =>
        {
            Some("[td:tailscale.signatureFailed] Tailscale signature verification failed".into())
        }
        _ if !has_executable => Some("Tailscale status unavailable".into()),
        _ => None,
    };
    TailnetStatus {
        installed: has_executable,
        running: false,
        tailnet_name: None,
        tag_dns_suffix: None,
        self_ip: None,
        self_peer_id: None,
        self_host_name: None,
        peers: Vec::new(),
        warning,
    }
}

fn tailnet_status() -> TailnetStatus {
    let client = CliTailscaleClient::new();
    let has_executable = client.has_executable();
    client
        .status()
        .unwrap_or_else(|err| classify_tailnet_status_error(has_executable, err))
}

/// How long the launcher keeps the last answer while the CLI is too slow.
const STATUS_GRACE: Duration = Duration::from_secs(120);

/// Tailnet status for display only. Decisions that change the firewall or the
/// host ask `tailnet_status` for a fresh answer instead.
#[derive(Default)]
struct ShownStatus(Mutex<Option<Shown>>);

struct Shown {
    finished: std::time::Instant,
    tailnet: ShownTailnetDto,
    /// When the CLI last answered. `None` once it failed outright.
    answered: Option<std::time::Instant>,
}

impl ShownStatus {
    /// Callers that arrive during a query share its result.
    fn get(
        &self,
        query: impl FnOnce() -> Result<TailnetStatus, TailnetStatusError>,
    ) -> ShownTailnetDto {
        let asked = std::time::Instant::now();
        let mut last = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(shown) = last.as_ref().filter(|shown| shown.finished >= asked) {
            return shown.tailnet.clone();
        }
        let result = query();
        let finished = std::time::Instant::now();
        let mut stale = false;
        let (status, answered) = match result {
            Ok(status) => (status, Some(finished)),
            Err((_, TailnetError::TailscaleTimeout))
                if last.as_ref().is_some_and(|shown| {
                    shown
                        .answered
                        .is_some_and(|at| finished.duration_since(at) < STATUS_GRACE)
                }) =>
            {
                let shown = last.take().expect("checked above");
                stale = true;
                (shown.tailnet.status, shown.answered)
            }
            Err((installed, error)) => (classify_tailnet_status_error(installed, error), None),
        };
        let tailnet = ShownTailnetDto {
            status,
            stale,
            tag_groups: None,
            untagged_peer_count: None,
            peer_tag_policy_unavailable: false,
        };
        *last = Some(Shown {
            finished,
            tailnet: tailnet.clone(),
            answered,
        });
        tailnet
    }
}

/// Whether `tailscale.exe` is installed, and why it gave no status.
type TailnetStatusError = (bool, TailnetError);

fn shown_tailnet_status() -> ShownTailnetDto {
    static SHOWN: LazyLock<ShownStatus> = LazyLock::new(ShownStatus::default);
    SHOWN.get(|| {
        let client = CliTailscaleClient::new();
        client.status().map_err(|e| (client.has_executable(), e))
    })
}

/// Restrict the copy leaving the native process, never the shared CLI cache.
/// A stale CLI answer is useful for an unrestricted list, not for proving tags.
pub(crate) fn restrict_peer_list(shown: &mut ShownTailnetDto, policy: Option<&PeerTagPolicy>) {
    let status = &mut shown.status;
    let Some(policy) = policy.filter(|policy| policy.is_valid()) else {
        shown.peer_tag_policy_unavailable = true;
        status.peers.clear();
        return;
    };
    let network = status.tailnet_name.as_deref().unwrap_or_default();
    let suffix = status.tag_dns_suffix.as_deref().unwrap_or_default();
    if shown.stale || !status.running || network.is_empty() || suffix.is_empty() {
        if policy.is_restricted() {
            status.peers.clear();
        }
        return;
    }
    // A missing tag proof is not evidence that the peer is untagged. A valid
    // offline peer, on the other hand, counts just as it does in discovery.
    let verified = |peer: &PeerSummary| {
        !peer.peer_id.is_empty()
            && Some(&peer.peer_id) != status.self_peer_id.as_ref()
            && !peer.key_expired
            && peer.tags_verified
    };
    let mut groups = std::collections::BTreeMap::<&[String], usize>::new();
    let mut untagged = 0usize;
    for peer in &status.peers {
        if !verified(peer) {
            continue;
        }
        if peer.tags.is_empty() {
            untagged += 1;
        } else {
            *groups.entry(&peer.tags).or_default() += 1;
        }
    }
    shown.tag_groups = Some(
        groups
            .into_iter()
            .map(|(tags, count)| PeerTagGroup {
                tags: tags.to_vec(),
                count,
            })
            .collect(),
    );
    shown.untagged_peer_count = Some(untagged);
    if policy.is_restricted() {
        status
            .peers
            .retain(|peer| verified(peer) && policy.permits(network, suffix, &peer.tags));
    }
}

pub(crate) fn host_changed(app: &AppHandle) {
    crate::update_tray(app);
    publish_host(
        &app.state::<AppState>(),
        || crate::settings_access::current_access_snapshot(app),
        |config| {
            let _ = app.emit_to("main", "tailnet://host-state-changed", config);
        },
    );
}

/// The last event always carries the newest state. `access` can wait for a file, so nobody
/// has to wait for it here.
fn publish_host(
    state: &AppState,
    access: impl Fn() -> SettingsAccessSnapshot,
    emit: impl FnOnce(HostConfigDto),
) {
    static ORDER: Mutex<()> = Mutex::new(());
    let mut local = None;
    loop {
        {
            let _order = ORDER.lock().unwrap_or_else(PoisonError::into_inner);
            let Ok(mut config) = state.lock().map(|s| s.config()) else {
                return;
            };
            config.settings_access = config.settings_access.or(local);
            if config.settings_access.is_some() {
                return emit(config);
            }
        }
        local = Some(access());
    }
}

/// The in-app host keeps its settings gate outside `Inner`, so `config()` cannot
/// carry it. The launcher replaces its whole host state with a command response,
/// which must therefore be as complete as the `host-state-changed` event.
/// Call without the state lock: reading the gate takes it.
fn with_settings_access(app: &AppHandle, config: HostConfigDto) -> HostConfigDto {
    complete_host_config(config, || {
        crate::settings_access::current_access_snapshot(app)
    })
}

fn complete_host_config(
    mut config: HostConfigDto,
    access: impl FnOnce() -> SettingsAccessSnapshot,
) -> HostConfigDto {
    // A service answers with its own gate. Never replace that one.
    config.settings_access.get_or_insert_with(access);
    config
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

#[tauri::command]
pub async fn acknowledge_service_receipt(
    window: WebviewWindow,
    state: State<'_, AppState>,
    transfer_id: String,
) -> R<()> {
    main_only(&window)?;
    host::bridge::acknowledge_receipt(&state, &transfer_id)
}

// Probing starts and stops a Media Foundation thread, so do it once per process.
fn hardware_encoder() -> HardwareEncoderInfo {
    static ENCODER: OnceLock<HardwareEncoderInfo> = OnceLock::new();
    ENCODER.get_or_init(MfH264Encoder::probe_hardware).clone()
}

/// See [`crate::preferences::recover`].
pub(crate) fn recover_preferences(
    app: &AppHandle,
    state: &AppState,
    dir: &std::path::Path,
) -> R<bool> {
    let Some(public) = crate::preferences::recover(state, dir)? else {
        return Ok(false);
    };
    let _ = app.emit("tailnet://ui-preferences-changed", &public);
    // Some of them are options of the host. The tray speaks the language of the app.
    host_changed(app);
    Ok(true)
}

fn read_app_state(app: AppHandle) -> R<AppStateDto> {
    let state = app.state::<AppState>();
    let mut tailnet = shown_tailnet_status();
    let status = &tailnet.status;
    {
        let _gate = state
            .preferences_gate
            .lock()
            .map_err(|_| "Preferences unavailable")?;
        recover_preferences(&app, &state, &storage::directory(&app)?)?;
        let enabled = crate::autostart::is_auto_start_enabled();
        let prefs = &mut state.lock()?.prefs;
        if prefs.auto_start_with_windows != enabled {
            prefs.auto_start_with_windows = enabled;
            prefs.revision += 1;
        }
    }
    if !crate::prelogin::has_live_pending_firewall_helper() {
        if let Ok(_guard) = state.firewall_gate.try_lock() {
            let (saved_fw, host_scope) = {
                let s = state.lock()?;
                (s.firewall.clone(), s.host.as_ref().map(|h| h.scope.clone()))
            };
            if let Some((firewall, covers_service)) =
                read_firewall(status, saved_fw.as_ref(), host_scope.as_ref())
            {
                change_firewall(&state, storage::directory(&app), |s| {
                    settle_firewall(s, Some((firewall, covers_service)));
                })?;
            }
        }
    }
    let bridge = host::bridge::run(&app, |_| None);
    if !matches!(bridge, Ok(Some(_))) {
        // P2-7: TTL-cache local fallback probe (15s) so repeated get_app_state polls
        // never spam tailscale.exe spawns when the service is stopped.
        let stale = state.lock().is_ok_and(|inner| {
            inner
                .local_tailscale_unattended_at
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(15))
        });
        if stale {
            let ts = tailnet_desk_tailnet::detect_tailscale_unattended();
            if let Ok(mut inner) = state.lock() {
                inner.local_tailscale_unattended = ts;
                inner.local_tailscale_unattended_at = Some(std::time::Instant::now());
            }
        }
    }
    // First, because it can settle what the host card says about these devices.
    let device_access = crate::device_access::snapshot(&app, &mut tailnet, bridge);
    let mut snapshot = state.snapshot(
        tailnet,
        read_service_status(app.clone()),
        probe_display_inventory(),
        hardware_encoder(),
    )?;
    snapshot.preferences_notice = crate::preferences::notice(&storage::directory(&app)?);
    snapshot.device_access = device_access;
    if snapshot.host.settings_access.is_none() {
        snapshot.host.settings_access = Some(crate::settings_access::current_access_snapshot(&app));
    }
    Ok(snapshot)
}

#[tauri::command]
pub async fn refresh_peers(app: AppHandle, window: WebviewWindow) -> R<ShownTailnetDto> {
    main_only(&window)?;
    blocking(move || {
        let mut status = shown_tailnet_status();
        let policy = crate::device_access::peer_tag_policy(&app);
        restrict_peer_list(&mut status, policy.as_ref().ok());
        // Only the launcher can issue this command. A second, unsequenced
        // event could replace a newer list after an access change.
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

/// The launcher can measure any permitted PC. A viewer can only measure its own.
fn may_ping(inner: &Inner, label: &str, ip: Ipv4Addr) -> bool {
    require_main_label(label).is_ok()
        || inner
            .viewers
            .values()
            .any(|s| s.window_monitors.contains_key(label) && s.info.peer_ip.parse() == Ok(ip))
}

#[cfg(test)]
#[test]
fn a_viewer_window_only_pings_the_pc_that_it_shows() {
    let state = AppState::default();
    let mut inner = state.lock().unwrap();
    for (id, ip, label) in [
        ("a", "100.64.0.5", "viewer-1"),
        ("b", "100.64.0.6", "viewer-2"),
    ] {
        let mut s = crate::transport::test_session();
        s.info.peer_ip = ip.into();
        s.window_monitors.insert(label.into(), vec![0]);
        inner.viewers.insert(id.into(), s);
    }
    let may = |label, last| may_ping(&inner, label, Ipv4Addr::new(100, 64, 0, last));
    assert!(may("main", 5) && may("main", 9));
    assert!(may("viewer-1", 5) && may("viewer-2", 6));
    assert!(!may("viewer-1", 6) && !may("viewer-2", 5) && !may("viewer-1", 9));
    assert!(!may("viewer-3", 5));
}

#[tauri::command]
pub async fn ping_peer(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    peer_ip: String,
) -> Result<PeerPingDto, String> {
    static PINGS: LazyLock<Shared<Ipv4Addr, Ping>> = LazyLock::new(Shared::new);
    let ip = peer_address(&peer_ip, DEFAULT_PORT)?;
    if !may_ping(&*state.lock()?, window.label(), ip) {
        return Err("Wrong viewer".into());
    }
    let measure = blocking(move || {
        let client = CliTailscaleClient::new();
        let peer = client.verify_peer(ip).map_err(|e| e.to_string())?;
        if peer.tailscale_ip != ip || peer.is_expired(now_unix()?) {
            return Err("Peer not verified".into());
        }
        crate::device_access::require_peer_tags(&app, &peer)?;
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
    enabled: bool,
    state: Option<String>,
) -> R<HostConfigDto> {
    main_only(&window)?;
    let shown = state;
    let state = app.state::<AppState>();
    // The service, the approval and the locks below can all take a while.
    let requested = now_unix()?;
    let handle = app.clone();
    let seen = shown.clone();
    let service = blocking(move || {
        if !enabled {
            return host::bridge::turn_off(&handle);
        }
        // Defaults that only stand in for an unreadable file must not replace the
        // options that an older service has saved.
        let readable = crate::preferences::ensure_readable(&storage::directory(&handle)?).is_ok();
        host::bridge::options::turn_on(&handle, seen.as_deref(), readable)
    })
    .await
    // Whatever a window has missed, it has to show what is there now.
    .inspect_err(|_| host_changed(&app))?;
    if let Some(config) = service {
        return Ok(with_settings_access(&app, config));
    }
    if enabled {
        let check_app = app.clone();
        blocking(move || {
            check_app
                .state::<AppState>()
                .settings_access
                .authorize(&check_app, tailnet_desk_protocol::SettingsOperation::Mutate)
        })
        .await?;
    }
    let handle = app.clone();
    let seen = shown.clone();
    let request = move || {
        if enabled {
            host::security::prepare_enable(&handle, requested, seen.as_deref())?;
        }
        host::request_local(&handle, &handle.state::<AppState>(), enabled)
    };
    let result = match blocking(request).await {
        Ok(g) if enabled => host::enable(app.clone(), state.inner().clone(), g, shown).await,
        Ok(_) => Ok(state.lock()?.config()),
        Err(e) => Err(e),
    };
    // Turning it off is recorded where it is done, for the tray as well.
    if enabled && result.is_ok() {
        host::security::record(&app, "hostEnabled", "");
    }
    host_changed(&app);
    result.map(|config| with_settings_access(&app, config))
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
    // The order in which the user asked, not the one in which the checks below end.
    let request = state.request_pin()?;
    let handle = app.clone();
    let (service, pin) = blocking(move || {
        let service = host::bridge::set_pin(&handle, enabled, pin.as_ref().map(|p| p.as_str()))?;
        Ok((service, pin))
    })
    .await?;
    if let Some((snapshot, _)) = service {
        return Ok(snapshot.config);
    }
    let check_app = app.clone();
    blocking(move || {
        check_app
            .state::<AppState>()
            .settings_access
            .authorize(&check_app, tailnet_desk_protocol::SettingsOperation::Weaken)
    })
    .await?;
    let derive = pin.filter(|_| enabled).map(|pin| {
        move || {
            let scope = Scope::new(&tailnet_status())?;
            let value = PinCredential::from_pin(&pin).map_err(|_| "Invalid PIN")?;
            if Scope::new(&tailnet_status())? != scope {
                return Err("Tailnet changed".into());
            }
            Ok((scope, value))
        }
    });
    let handle = app.clone();
    let store = move || crate::device_access::local_store(&handle);
    let result = host::pin::change(&state, request, store, derive).await;
    if result.is_ok() {
        let detail = if enabled { "enabled" } else { "disabled" };
        host::security::record(&app, "pinChanged", detail);
    }
    host_changed(&app);
    result.map(|config| with_settings_access(&app, config))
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
        if let Some(ok) = host::bridge::respond_approval(&app, &request_id, allow, remember)? {
            return Ok(ok);
        }
        state.answer_approval(&request_id, allow, remember, || {
            let op = tailnet_desk_protocol::SettingsOperation::Mutate;
            state.settings_access.authorize(&app, op)
        })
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
    let emit = |session: &SessionInfoDto| {
        emit_session_state_with(
            session,
            windows,
            |target, event, info| app.emit_to(target, event, info),
            |event, target, state| {
                tracing::warn!(
                    event,
                    target_window = target,
                    state,
                    "session event delivery failed"
                );
            },
        );
    };
    if session.is_host {
        publish_host_session(&app.state::<AppState>(), session, emit);
    } else {
        emit(session);
    }
}

/// The last event of the in-app host always carries its newest state. `session` is the one
/// that something happened to. What the caller knows of it can be outdated by now.
fn publish_host_session(
    state: &AppState,
    session: &SessionInfoDto,
    emit: impl FnOnce(&SessionInfoDto),
) {
    static ORDER: Mutex<()> = Mutex::new(());
    let _order = ORDER.lock().unwrap_or_else(PoisonError::into_inner);
    let Ok(live) = state.lock().map(|s| s.host_session().cloned()) else {
        return;
    };
    emit(&live.unwrap_or_else(|| SessionInfoDto {
        state: "disconnected".into(),
        ..session.clone()
    }));
}

fn emit_session_state_with<E>(
    session: &SessionInfoDto,
    windows: &WindowMonitors,
    mut deliver: impl FnMut(&str, &str, &SessionInfoDto) -> Result<(), E>,
    mut diagnose: impl FnMut(&str, &str, &str),
) {
    const EVENT: &str = "tailnet://session-state";
    let mut emit = |target: &str, info: &SessionInfoDto| {
        if deliver(target, EVENT, info).is_err() {
            diagnose(EVENT, target, &info.state);
        }
    };
    emit("main", session);
    for (label, ids) in windows {
        let mut info = session.clone();
        info.active_monitor_id = ids.first().copied().unwrap_or_default();
        info.window_monitors = ids.clone();
        emit(label, &info);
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
    finish_recorded(app, id, None).unwrap_or(false)
}

fn finish_recorded(
    app: &AppHandle,
    id: &str,
    store: Option<&tailnet_desk_service::HostStore>,
) -> R<bool> {
    let ended = app
        .state::<AppState>()
        .disconnect_recorded(Some(id), store)?;
    if let Some((info, windows)) = ended {
        publish_session(app, &info, &windows);
        crate::transport::reset_cursor_windows(app, id, &windows);
        for label in windows.keys() {
            crate::viewer::destroy(app, label);
        }
        return Ok(true);
    }
    Ok(false)
}

/// `false` means that there was nothing left to end. A connection that could not be ended is an error.
#[tauri::command]
pub async fn disconnect_session(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
) -> R<bool> {
    blocking(move || {
        if window.label() != "main" {
            let state = app.state::<AppState>();
            let state = state.lock()?;
            if state.viewer(&session_id).is_err() {
                return Ok(false);
            }
            state.check_viewer(window.label(), &session_id)?;
        }
        let store = crate::device_access::local_store(&app).ok();
        let ended = finish_recorded(&app, &session_id, store.as_ref())?;
        if ended {
            host::security::disarm_if_due(&app);
        }
        Ok(ended)
    })
    .await
}

#[tauri::command]
pub async fn set_host_privacy_paused(
    app: AppHandle,
    window: WebviewWindow,
    paused: bool,
    session_id: Option<String>,
    pause: Option<u64>,
) -> R<bool> {
    use host::bridge::PrivacyOffer;
    main_only(&window)?;
    let offer = if paused {
        PrivacyOffer::Pause
    } else {
        let session_id = session_id.ok_or("Missing session")?;
        PrivacyOffer::Resume { session_id, pause }
    };
    // Nothing to report: the resume that is under way does.
    let Some(click) = host::bridge::Click::new(offer, &app.state::<AppState>()) else {
        return Ok(false);
    };
    blocking(move || host::bridge::privacy(&app, &click)).await
}

/// Changes one option of the host, in the service and in the files of the app. `shown`: the
/// state that the user saw, for an option that may need the consent of an administrator.
async fn press_option(
    app: AppHandle,
    window: WebviewWindow,
    option: HostOption,
    shown: Option<String>,
) -> R<HostConfigDto> {
    main_only(&window)?;
    blocking(move || {
        let state = app.state::<AppState>();
        let take = || {
            let gate = state.preferences_gate.lock();
            gate.map_err(|_| "Preferences unavailable")
        };
        let gate = take()?;
        let dir = storage::directory(&app)?;
        recover_preferences(&app, &state, &dir)?;
        let files = Files {
            dir: &dir,
            store: &crate::device_access::local_store(&app)?,
        };
        let mut done = change_everywhere(
            &state,
            &files,
            option,
            |known| change_in_service(&app, option, &dir, shown.as_deref(), known),
            |op| state.settings_access.authorize(&app, op),
        );
        drop(gate);
        if done.as_ref().is_err_and(|error| needs_admin(error)) {
            let prompt = crate::prelogin::change_option_as_admin;
            let mut held = None;
            let mut look = || {
                held = Some(take()?);
                look_again(&app)
            };
            let elevated_seen = confirm(
                &state,
                option,
                shown.as_deref(),
                prompt,
                crate::prelogin::run_elevated_ipc_request,
                &mut look,
            );
            if let Some(seen) = elevated_seen {
                // The service has it already, and the files follow.
                let follow = |seen| {
                    let refuse = |_| Err("Service unavailable".into());
                    change_everywhere(&state, &files, option, |_| Ok(Some(seen)), refuse)
                };
                done = seen.and_then(follow);
            }
        }
        host::security::option_pressed(&app, option, done.as_ref().ok().copied());
        // Also after a failure, because a part of it may have been done.
        let public = state.lock()?.window_preferences("");
        let _ = app.emit("tailnet://ui-preferences-changed", &public);
        host_changed(&app);
        done?;
        let config = state.lock()?.config();
        Ok(with_settings_access(&app, config))
    })
    .await
}

/// The switches without a command of their own.
#[tauri::command]
pub async fn set_host_option(
    app: AppHandle,
    window: WebviewWindow,
    option: String,
    enabled: bool,
    state: Option<String>,
) -> R<HostConfigDto> {
    let option = HostOption::named(&option, enabled).ok_or("Unknown option")?;
    press_option(app, window, option, state).await
}

#[tauri::command]
pub async fn set_allow_host_curtain(
    app: AppHandle,
    window: WebviewWindow,
    enabled: bool,
) -> R<HostConfigDto> {
    press_option(app, window, HostOption::Curtain(enabled), None).await
}

#[tauri::command]
pub async fn disconnect_host_session(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
) -> R<bool> {
    main_only(&window)?;
    blocking(move || host::bridge::disconnect(&app, &session_id)).await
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

#[tauri::command]
pub async fn set_video_codec(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
    preference: VideoCodecPreference,
) -> Result<bool, String> {
    crate::viewer::authorize(&*state.lock()?, window.label(), &session_id)?;
    let info = state
        .set_video_codec_explicit(&session_id, preference)
        .await?;
    session_changed(&app, &info);
    Ok(true)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn report_video_codec_fallback(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
    monitor_id: u32,
    failed_codec: VideoCodec,
    reason: CodecFailReason,
    last_good_seq: u64,
) -> Result<bool, String> {
    crate::viewer::authorize(&*state.lock()?, window.label(), &session_id)?;
    let (sent, info) = state.report_video_codec_fallback(
        &session_id,
        monitor_id,
        failed_codec,
        reason,
        last_good_seq,
    )?;
    session_changed(&app, &info);
    Ok(sent)
}

// Publishing reaches every window and rebuilds the tray. Skip it for requests
// such as RequestKeyframe that leave the session DTO untouched.
fn changes_session(command: &ControlCommand) -> bool {
    matches!(
        command,
        ControlCommand::SetQuality { .. }
            | ControlCommand::SetViewOnly { .. }
            | ControlCommand::SetVideoCodec { .. }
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
    if event == InputEvent::ReleaseAllKeys && follow.is_none() {
        return state.viewer_input(window.label(), &session_id, event);
    }
    // Fetch HWND once outside AppState::lock() so the in-lock recheck only runs
    // read-only Win32 syscalls and never blocks on Tauri's main UI thread.
    #[cfg(windows)]
    let hwnd = window.hwnd().ok().map(|h| h.0 as isize);
    #[cfg(windows)]
    let query = move || hwnd.map(crate::focus::query_foreground);
    #[cfg(not(windows))]
    let cached = window.is_focused().unwrap_or(false);
    #[cfg(not(windows))]
    let query = move || {
        cached.then_some(crate::focus::ForegroundHandles {
            viewer: 1,
            foreground: 1,
            root: 1,
            root_owner: 1,
            visible: true,
            enabled: true,
        })
    };
    send_session_input_with(&state, window.label(), &session_id, event, follow, query)
}

fn send_session_input_with(
    state: &AppState,
    label: &str,
    session_id: &str,
    event: InputEvent,
    follow: Option<InputEvent>,
    mut query: impl FnMut() -> Option<crate::focus::ForegroundHandles>,
) -> R<bool> {
    let focused = (event != InputEvent::ReleaseAllKeys || follow.is_some())
        && crate::focus::foreground_is_window(&mut query);
    if !crate::focus::input_gate(focused, &event, follow.as_ref()) {
        return Ok(false);
    }
    state.viewer_input_gated(
        label,
        session_id,
        event,
        follow,
        Some(|| crate::focus::foreground_is_window(&mut query)),
    )
}

#[tauri::command]
pub async fn get_service_status(app: AppHandle, window: WebviewWindow) -> R<ServiceStatusSnapshot> {
    main_only(&window)?;
    blocking(move || Ok(read_service_status(app))).await
}

fn read_service_status(app: AppHandle) -> ServiceStatusSnapshot {
    let ask = || {
        ServiceIpcClient::default_pipe()
            .request(&ServiceIpcRequest::GetStatus)
            .ok()
    };
    let wait = || std::thread::sleep(Duration::from_millis(200));
    let (status, answered) = service_status(ask, host::bridge::service_runs, wait);
    if !answered {
        let _ = app.emit(
            "tailnet://service-alert",
            serde_json::json!({
                "level": "warning", "code": "serviceUnavailable",
                "message": "Service unavailable. Showing local desktop status."
            }),
        );
    }
    status
}

/// The status, and whether it is from the service itself. `runs` is what Windows says.
fn service_status(
    mut ask: impl FnMut() -> Option<ServiceIpcResponse>,
    mut runs: impl FnMut() -> Option<bool>,
    mut wait: impl FnMut(),
) -> (ServiceStatusSnapshot, bool) {
    // Only retry briefly when SCM indicates TailnetDeskSvc is running or starting.
    // A genuinely missing/stopped service falls back immediately without stalling UI startup.
    let attempts = if runs() == Some(false) { 1 } else { 3 };
    for attempt in 0..attempts {
        if attempt > 0 {
            wait();
        }
        if let Some(ServiceIpcResponse::Status {
            running_as_system,
            active_session_id,
            active_desktop,
            sas_policy_enabled,
            version,
            build_sha,
            ..
        }) = ask()
        {
            let status = ServiceStatusSnapshot {
                running_as_system,
                active_session_id,
                active_desktop,
                sas_policy_enabled,
                pipe_name: PIPE_NAME.into(),
                version,
                build_sha,
                service_runs: Some(true),
            };
            return (status, true);
        }
    }
    let mut status = collect_local_service_snapshot();
    // Asked again, because it can have stopped or started meanwhile.
    status.service_runs = runs();
    (status, false)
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
    claim: crate::state::FrameNotifyClaim,
) -> tauri::Result<()> {
    claim.emit(|| {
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

#[test]
fn tailnet_status_error_classifier_preserves_installed_and_signature_diagnostics() {
    let missing = classify_tailnet_status_error(
        false,
        TailnetError::TailscaleUnavailable("tailscale.exe not found".into()),
    );
    assert!(!missing.installed && !missing.running);

    let sig = classify_tailnet_status_error(
        true,
        TailnetError::TailscaleUnavailable("invalid Tailscale publisher".into()),
    );
    assert!(sig.installed && !sig.running);
    assert!(sig
        .warning
        .as_deref()
        .is_some_and(|w| w.starts_with("[td:tailscale.signatureFailed]")));

    let stopped = classify_tailnet_status_error(
        true,
        TailnetError::TailscaleUnavailable("command failed".into()),
    );
    assert!(stopped.installed && !stopped.running);
    assert!(stopped.warning.is_none());
}

#[test]
fn slow_cli_keeps_the_last_shown_status_but_a_real_failure_replaces_it() {
    let running = || TailnetStatus {
        running: true,
        self_ip: Some("100.64.0.1".into()),
        ..classify_tailnet_status_error(true, TailnetError::TailscaleTimeout)
    };
    let slow = || Err((true, TailnetError::TailscaleTimeout));
    let expected = |stale| ShownTailnetDto {
        status: running(),
        stale,
        tag_groups: None,
        untagged_peer_count: None,
        peer_tag_policy_unavailable: false,
    };
    let shown = ShownStatus::default();
    // Nothing is known yet, so nothing can be kept.
    let nothing = shown.get(slow);
    assert!(!nothing.status.running && !nothing.stale);
    assert_eq!(shown.get(|| Ok(running())), expected(false));
    // The launcher learns that this is an old answer, until there is a new one.
    for _ in 0..2 {
        assert_eq!(shown.get(slow), expected(true));
    }
    assert_eq!(shown.get(|| Ok(running())), expected(false));
    let sent = serde_json::to_value(expected(true)).unwrap();
    assert_eq!(
        (&sent["running"], &sent["stale"]),
        (&true.into(), &true.into())
    );

    // The grace counts from the last answer, not from the last timeout.
    let expired = std::time::Instant::now().checked_sub(STATUS_GRACE).unwrap();
    shown.0.lock().unwrap().as_mut().unwrap().answered = Some(expired);
    let gone = shown.get(slow);
    assert!(!gone.status.running && !gone.stale);

    shown.get(|| Ok(running()));
    let failed = || Err((true, TailnetError::TailscaleUnavailable("stopped".into())));
    assert!(!shown.get(failed).status.running);
    // An answer from before the failure must not come back.
    assert!(!shown.get(slow).status.running);
}

#[test]
fn peer_tag_list_filters_before_ipc_and_counts_overlapping_tags_once() {
    let status = CliTailscaleClient::parse_status_json(r#"{
        "BackendState":"Running","CurrentTailnet":{"Name":"office","MagicDNSSuffix":"office.ts.net"},
        "Self":{"ID":"self","DNSName":"host.office.ts.net.","TailscaleIPs":["100.64.0.1"]},
        "Peer":{
          "a":{"ID":"a","OS":"windows","HostName":"match","Online":true,"DNSName":"a.office.ts.net.",
               "TailscaleIPs":["100.64.0.2"],"Tags":["tag:design","tag:desk"]},
          "b":{"ID":"b","OS":"windows","HostName":"prefix-only","Online":true,"DNSName":"b.office.ts.net.",
               "TailscaleIPs":["100.64.0.3"],"Tags":["tag:desktop"]},
          "c":{"ID":"c","OS":"windows","HostName":"untagged","Online":true,"DNSName":"c.office.ts.net.",
               "TailscaleIPs":["100.64.0.4"]}
        }}"#).unwrap();
    let cache = ShownStatus::default();
    let raw = cache.get(|| Ok(status));
    let allow = PeerTagPolicy {
        network: "office".into(),
        dns_suffix: "office.ts.net".into(),
        tags: vec!["tag:desk".into(), "tag:design".into()],
        ..Default::default()
    };
    let show = |policy: Option<&PeerTagPolicy>, stale| {
        let mut shown = raw.clone();
        shown.stale = stale;
        restrict_peer_list(&mut shown, policy);
        shown
    };
    let filtered = show(Some(&allow), false);
    let wire = serde_json::to_value(filtered).unwrap();
    assert_eq!(wire["peers"].as_array().unwrap().len(), 1);
    assert_eq!(wire["peers"][0]["peerId"], "a");
    let groups = wire["tagGroups"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    assert!(groups
        .iter()
        .all(|g| g["count"] == 1 && g.as_object().unwrap().len() == 2));
    let text = wire.to_string();
    assert!(!text.contains("prefix-only") && !text.contains("100.64.0.4"));
    let other = PeerTagPolicy {
        network: "other".into(),
        ..allow.clone()
    };
    assert!(show(Some(&other), false).status.peers.is_empty());
    let renamed = PeerTagPolicy {
        dns_suffix: "other.ts.net".into(),
        ..allow.clone()
    };
    assert!(show(Some(&renamed), false).status.peers.is_empty());
    let stale = show(Some(&allow), true);
    assert!(stale.status.peers.is_empty() && stale.tag_groups.is_none());
    let denied = show(None, false);
    assert!(denied.status.peers.is_empty() && denied.peer_tag_policy_unavailable);

    let mut block_only = PeerTagPolicy {
        blocked_tags: vec!["tag:desk".into()],
        tags: vec!["tag:desktop".into()],
        inactive_tags: vec!["tag:desktop".into()],
        ..allow.clone()
    };
    let mut shown = raw.clone();
    for peer in &mut shown.status.peers {
        match peer.peer_id.as_str() {
            "a" => peer.key_expired = true,
            "b" => peer.tags_verified = false,
            "c" => {
                peer.tags_verified = true;
                peer.online = false;
            }
            _ => unreachable!(),
        }
    }
    restrict_peer_list(&mut shown, Some(&block_only));
    assert_eq!(shown.status.peers.len(), 1);
    assert_eq!(shown.status.peers[0].peer_id, "c");
    assert_eq!(shown.untagged_peer_count, Some(1));
    assert!(shown.tag_groups.unwrap().is_empty());
    block_only.inactive_tags.push("tag:desk".into());
    assert_eq!(show(Some(&block_only), true).status.peers.len(), 3);
    let open = PeerTagPolicy::default();
    assert_eq!(show(Some(&open), true).status.peers.len(), 3);
    let mut recovered = cache.get(|| Err((true, TailnetError::TailscaleTimeout)));
    restrict_peer_list(&mut recovered, Some(&open));
    assert_eq!(recovered.status.peers.len(), 3);
}

#[test]
fn callers_that_wait_for_a_status_query_share_its_result() {
    let shown = ShownStatus::default();
    let status = classify_tailnet_status_error(true, TailnetError::TailscaleTimeout);
    let (started, wait) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            shown.get(|| {
                started.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(300));
                Ok(status.clone())
            })
        });
        wait.recv().unwrap();
        assert_eq!(shown.get(|| panic!("second query")).status, status);
    });
    // A later caller asks again.
    let mut asked = false;
    shown.get(|| {
        asked = true;
        Ok(status.clone())
    });
    assert!(asked);
}

/// What one look at the firewall rule has shown.
#[derive(Clone)]
struct RuleSeen {
    /// `None` without a rule, and as well for one that is not recognized.
    scope: Option<Scope>,
    covers_service: bool,
    /// There is certainly no rule.
    gone: bool,
}

/// Probes the live Windows Firewall rule in both online and offline modes.
/// Returns `None` only when the query itself failed transiently, so callers
/// distinguish that from a rule that is there and from one that is not.
fn probe_live_firewall_state() -> Option<RuleSeen> {
    let manager = WindowsFirewallManager::new();
    probe_firewall_with(
        Scope::new(&tailnet_status()).ok(),
        || manager.verified_rule_ip(),
        || manager.existing_rule_info(),
    )
}

fn probe_firewall_with(
    online_scope: Option<Scope>,
    verified_rule_ip: impl FnOnce() -> Result<Option<Ipv4Addr>, TailnetError>,
    existing_rule: impl FnOnce() -> Result<Option<ExistingFirewallRule>, TailnetError>,
) -> Option<RuleSeen> {
    let rule = match &online_scope {
        // Only a rule for the service passes this check.
        Some(_) => verified_rule_ip().map(|ip| {
            ip.map(|ip| ExistingFirewallRule {
                ip,
                matches_service_exe: true,
            })
        }),
        None => existing_rule(),
    };
    let gone = matches!(rule, Ok(None));
    let rule = match rule {
        Ok(rule) => rule,
        Err(TailnetError::Firewall(detail))
            if online_scope.is_some() && detail.starts_with("foreign") =>
        {
            None
        }
        Err(_) => return None,
    };
    let scope = rule.map(|rule| {
        online_scope
            .filter(|scope| scope.ip == rule.ip)
            .unwrap_or(Scope {
                ip: rule.ip,
                network: String::new(),
                self_peer_id: None,
                name: String::new(),
            })
    });
    Some(RuleSeen {
        covers_service: covers(scope.as_ref(), rule),
        scope,
        gone,
    })
}

/// 3-state firewall reconciliation used by `read_app_state` and post-helper resync.
/// Returns `None` when state is indeterminate (preserve existing `AppState::firewall`),
/// `Some(None)` when absence is confirmed, or `Some(Some(scope))` when active.
fn reconcile_firewall_on_poll_with(
    online_scope: Option<Scope>,
    current: Option<&Scope>,
    host_scope: Option<&Scope>,
    verified_rule_ip: impl FnOnce() -> Result<Option<Ipv4Addr>, TailnetError>,
    existing_rule_ip: impl FnOnce() -> Result<Option<Ipv4Addr>, TailnetError>,
) -> Option<Option<Scope>> {
    if let Some(scoped) = online_scope {
        return match verified_rule_ip() {
            Ok(Some(ip)) => {
                let verified_scope = if ip == scoped.ip {
                    scoped
                } else {
                    Scope {
                        ip,
                        network: String::new(),
                        self_peer_id: None,
                        name: String::new(),
                    }
                };
                host_scope
                    .is_none_or(|h| *h == verified_scope)
                    .then_some(Some(verified_scope))
            }
            Ok(None) => Some(None),
            Err(TailnetError::Firewall(ref detail)) if detail.starts_with("foreign") => {
                if host_scope.is_none() {
                    return match existing_rule_ip() {
                        Ok(Some(ip)) => {
                            if current.is_some_and(|saved| saved.ip == ip) {
                                None
                            } else {
                                Some(Some(Scope {
                                    ip,
                                    network: String::new(),
                                    self_peer_id: None,
                                    name: String::new(),
                                }))
                            }
                        }
                        Ok(None) | Err(_) => Some(None),
                    };
                }
                Some(None)
            }
            Err(_) => {
                // When hosting is off, exhaustively reconcile via existing_rule_ip():
                // preserve saved state when the same IP is confirmed or inspection fails,
                // surface a lingering old-IP rule, and clear only on confirmed Ok(None).
                if host_scope.is_none() {
                    return match existing_rule_ip() {
                        Ok(None) => Some(None),
                        Ok(Some(ip)) => {
                            if current.is_some_and(|saved| saved.ip == ip) {
                                None
                            } else {
                                Some(Some(Scope {
                                    ip,
                                    network: String::new(),
                                    self_peer_id: None,
                                    name: String::new(),
                                }))
                            }
                        }
                        Err(_) => None,
                    };
                }
                if current.is_some_and(|saved| *saved != scoped) {
                    Some(None)
                } else {
                    None
                }
            }
        };
    }
    // Tailscale is offline: preserve previously known firewall state unless rule absence
    // is confirmed, or surface a verified owned Tailscale rule so it can be revoked offline.
    match existing_rule_ip() {
        Ok(None) => Some(None),
        Ok(Some(ip)) => {
            if current.is_some_and(|saved| saved.ip == ip) {
                None
            } else if host_scope.is_none() {
                Some(Some(Scope {
                    ip,
                    network: String::new(),
                    self_peer_id: None,
                    name: String::new(),
                }))
            } else {
                None
            }
        }
        Err(_) => None,
    }
}

/// The firewall rule, and whether it lets the service in. Both come from the same look at
/// the rule, so neither can outlive the other. `None` if the rule could not be read.
fn read_firewall(
    status: &TailnetStatus,
    current: Option<&Scope>,
    host_scope: Option<&Scope>,
) -> Option<(Option<Scope>, bool)> {
    let online_scope = Scope::new(status).ok();
    let (current, host_scope) = (current.cloned(), host_scope.cloned());
    firewall_answer(move || {
        let manager = WindowsFirewallManager::new();
        read_firewall_with(
            online_scope,
            current.as_ref(),
            host_scope.as_ref(),
            || manager.verified_rule_ip(),
            || manager.existing_rule_info(),
        )
    })
}

/// Whether `seen`, what a look at the rule has shown, is `rule` and lets the service in.
fn covers(rule: Option<&Scope>, seen: Option<ExistingFirewallRule>) -> bool {
    seen.is_some_and(|seen| seen.matches_service_exe && rule.is_some_and(|fw| fw.ip == seen.ip))
}

/// Windows Firewall may never answer. Whoever waited for it without a limit would hold
/// `firewall_gate` until the app is restarted. The limit leaves room for tailscale.exe,
/// which is asked as well.
fn firewall_answer<T: Send + 'static>(
    read: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    static READING: AtomicBool = AtomicBool::new(false);
    answer_within(Duration::from_secs(10), &READING, read)
}

/// `None` as well while an earlier `read` still hangs, so that such threads do not pile up.
fn answer_within<T: Send + 'static>(
    limit: Duration,
    reading: &'static AtomicBool,
    read: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    struct Reading(&'static AtomicBool);
    impl Drop for Reading {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    if reading.swap(true, Ordering::AcqRel) {
        return None;
    }
    let running = Reading(reading);
    let (answer, answered) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("td-firewall-read".into())
        .spawn(move || {
            let value = read();
            drop(running);
            let _ = answer.send(value);
        })
        .ok()?;
    let value = answered.recv_timeout(limit);
    if value.is_err() {
        tracing::warn!("Windows Firewall does not answer");
    }
    value.ok().flatten()
}

#[cfg(test)]
#[test]
fn a_firewall_that_does_not_answer_is_given_up_and_asked_again_later() {
    let reading: &'static AtomicBool = Box::leak(Box::default());
    let short = Duration::from_millis(50);
    let long = Duration::from_secs(10);
    let (release, hang) = std::sync::mpsc::channel::<()>();
    let hung = answer_within(short, reading, move || {
        let _ = hang.recv();
        Some(1)
    });
    assert_eq!(hung, None);
    // Nobody waits for the same thing twice.
    assert_eq!(
        answer_within(long, reading, || -> Option<u32> { panic!("read twice") }),
        None
    );
    drop(release);
    while reading.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(answer_within(long, reading, || Some(2)), Some(2));
    assert_eq!(answer_within(long, reading, || None::<u32>), None);
    assert!(!reading.load(Ordering::Acquire));
}

/// Changes what is known about the firewall rule. The caller holds `firewall_gate`. The
/// address on the disk follows at once: after a restart only it can tell that a rule that
/// cannot be read is ours.
fn change_firewall<T>(
    state: &AppState,
    dir: R<std::path::PathBuf>,
    change: impl FnOnce(&mut Inner) -> T,
) -> R<T> {
    let (done, ip) = {
        let mut inner = state.lock()?;
        let done = change(&mut inner);
        (done, inner.firewall.as_ref().map(|fw| fw.ip))
    };
    match dir {
        Ok(dir) => storage::remember_firewall_ip(&dir, ip),
        Err(error) => tracing::warn!(%error, "the address of the firewall rule was not kept"),
    }
    Ok(done)
}

/// What was seen after a change that failed or could not be checked. Without a rule in
/// `seen` there may still be one that cannot be recognized now. Only `gone` rules that out.
fn settle_seen(inner: &mut Inner, seen: RuleSeen) {
    let firewall = if seen.gone {
        None
    } else {
        seen.scope.or(inner.firewall.take())
    };
    settle_firewall(inner, Some((firewall, seen.covers_service)));
}

/// Takes over what was seen after a change, see [`settle_seen`].
fn take_seen(app: &AppHandle, state: &AppState, seen: RuleSeen) -> R<HostConfigDto> {
    let config = change_firewall(state, storage::directory(app), |s| {
        settle_seen(s, seen);
        s.config()
    })?;
    host_changed(app);
    Ok(config)
}

/// What is known after a firewall helper that took too long has ended. If its result cannot
/// be read, the rule stays on show, so that it can be removed, but does not count.
fn settle_firewall(inner: &mut Inner, seen: Option<(Option<Scope>, bool)>) {
    match seen {
        Some((firewall, covers_service)) => {
            inner.firewall = firewall;
            inner.firewall_covers_service = covers_service;
        }
        None => inner.firewall_covers_service = false,
    }
}

#[cfg(test)]
#[test]
fn a_firewall_rule_does_not_count_after_a_late_change_that_cannot_be_read() {
    let scope = Scope {
        ip: Ipv4Addr::new(100, 64, 0, 5),
        network: "example.ts.net".into(),
        self_peer_id: None,
        name: "host".into(),
    };
    let state = AppState::default();
    let mut inner = state.lock().unwrap();
    settle_firewall(&mut inner, Some((Some(scope.clone()), true)));
    assert!(inner.firewall_active_for(true, Some("100.64.0.5")));
    settle_firewall(&mut inner, None);
    assert!(inner.firewall == Some(scope));
    assert!(!inner.firewall_active_for(true, Some("100.64.0.5")));
}

/// At the start: a rule that cannot be read now stays on show, so that it can be removed.
/// The first poll that can read the rule corrects it.
pub(crate) fn recall_firewall(inner: &mut Inner, dir: &std::path::Path) {
    inner.firewall = storage::firewall_ip(dir).map(|ip| Scope {
        ip,
        network: String::new(),
        self_peer_id: None,
        name: String::new(),
    });
}

#[cfg(test)]
#[test]
fn a_rule_of_a_renamed_adapter_can_still_be_removed_after_a_restart_offline() {
    let dir = std::env::temp_dir().join(format!("tnd-firewall-ip-{}", rand::random::<u128>()));
    std::fs::create_dir(&dir).unwrap();
    let ip = Ipv4Addr::new(100, 64, 0, 5);
    let restarted = || {
        let state = AppState::default();
        recall_firewall(&mut state.lock().unwrap(), &dir);
        state
    };
    let offline = |current: Option<&Scope>, rule| {
        let online = || panic!("Tailscale is off");
        read_firewall_with(None, current, None, online, || rule)
    };
    assert!(restarted().lock().unwrap().firewall.is_none());

    storage::remember_firewall_ip(&dir, Some(ip));
    let state = restarted();
    let known = state.lock().unwrap().firewall.clone();
    // The renamed adapter hides whose rule it is, which must not hide the rule.
    let foreign = || TailnetError::Firewall("foreign or ambiguous firewall rule".into());
    assert!(offline(known.as_ref(), Err(foreign())).is_none());
    assert_eq!(known.as_ref().map(|fw| fw.ip), Some(ip));
    assert!(state.lock().unwrap().config().firewall_rule_active);
    // It never counts as open for the service without a look at it.
    assert!(!state.lock().unwrap().firewall_active_for(true, None));
    // A rule that is gone is not kept.
    assert!(matches!(
        offline(known.as_ref(), Ok(None)),
        Some((None, false))
    ));
    storage::remember_firewall_ip(&dir, None);
    assert!(restarted().lock().unwrap().firewall.is_none());

    // Only an address of Tailscale is taken from the file.
    for text in ["192.0.2.5", "0.0.0.0", "*", ""] {
        std::fs::write(dir.join("firewall-ip.txt"), text).unwrap();
        assert!(restarted().lock().unwrap().firewall.is_none(), "{text}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// The helper has changed the rule, but it cannot be read back. A rule that was added stays
/// on show, so that the owner can remove it, but nobody saw that it lets the service in. A
/// removal is not taken for granted. The next look that can read the rule corrects both.
fn keep_unread_change(inner: &mut Inner, added: Option<Scope>) {
    if let Some(added) = added {
        inner.firewall = Some(added);
        inner.firewall_covers_service = false;
    }
}

#[cfg(test)]
#[test]
fn a_changed_rule_that_cannot_be_read_back_stays_on_show_while_hosting_is_on() {
    let scope = Scope {
        ip: Ipv4Addr::new(100, 64, 0, 5),
        network: "example.ts.net".into(),
        self_peer_id: None,
        name: "host".into(),
    };
    let state = AppState::default();
    let mut inner = state.lock().unwrap();
    let mut config = inner.config();
    config.enabled = true;
    config.bind_ip = Some("100.64.0.5".into());
    inner.service_host = Some(crate::host::bridge::Snapshot {
        config,
        session: None,
        pending: vec![],
        device_access: None,
    });
    // A removal of a rule that was not on show does not bring one up.
    keep_unread_change(&mut inner, None);
    assert!(!inner.config().firewall_rule_active);
    keep_unread_change(&mut inner, Some(scope.clone()));
    let config = inner.config();
    assert!(config.firewall_rule_exists && !config.firewall_rule_active);
    // The second look can read it, so all is well.
    let look = || panic!("one look is enough");
    let seen = probe_firewall_with(Some(scope.clone()), || Ok(Some(scope.ip)), look).unwrap();
    assert!(seen.covers_service);
    settle_seen(&mut inner, seen);
    assert!(inner.config().firewall_rule_active);
    // The rule may still be there after a removal.
    keep_unread_change(&mut inner, None);
    assert!(inner.config().firewall_rule_active);
    // Both are corrected once the rule can be read.
    settle_firewall(&mut inner, Some((None, false)));
    assert!(!inner.config().firewall_rule_active);
}

#[cfg(test)]
#[test]
fn the_stored_address_follows_every_change_of_the_rule_at_once() {
    let dir = std::env::temp_dir().join(format!("tnd-firewall-ip-{}", rand::random::<u128>()));
    std::fs::create_dir(&dir).unwrap();
    let scope = |last| Scope {
        ip: Ipv4Addr::new(100, 64, 0, last),
        network: "example.ts.net".into(),
        self_peer_id: None,
        name: "host".into(),
    };
    let state = AppState::default();
    let change = |change: &dyn Fn(&mut Inner)| {
        change_firewall(&state, Ok(dir.clone()), change).unwrap();
        // The app ends here, before anybody reads the state.
        let next = AppState::default();
        recall_firewall(&mut next.lock().unwrap(), &dir);
        let known = next.lock().unwrap().firewall.as_ref().map(|fw| fw.ip);
        known
    };
    let (first, second) = (scope(5), scope(6));
    // Tailscale is on. A rule that nobody recognizes, and then none: one look tells both.
    let look = |verified| {
        let once = || panic!("one look is enough");
        probe_firewall_with(Some(first.clone()), || verified, once).unwrap()
    };
    let foreign = TailnetError::Firewall("foreign or ambiguous firewall rule".into());
    let (strange, none) = (look(Err(foreign)), look(Ok(None)));
    let settled = |rule: Option<Scope>| {
        move |s: &mut Inner| {
            let covers_service = rule.is_some();
            settle_firewall(s, Some((rule.clone(), covers_service)));
        }
    };
    assert_eq!(change(&settled(Some(first.clone()))), Some(first.ip));
    // A removal that failed, and nobody recognizes the rule now.
    assert_eq!(change(&|s| settle_seen(s, strange.clone())), Some(first.ip));
    {
        // With remote access on it does not count as open, but it can be removed.
        let mut inner = state.lock().unwrap();
        let mut config = inner.config();
        config.enabled = true;
        config.bind_ip = Some(first.ip.to_string());
        inner.service_host = Some(crate::host::bridge::Snapshot {
            config,
            session: None,
            pending: vec![],
            device_access: None,
        });
        let config = inner.config();
        assert!(config.firewall_rule_exists && !config.firewall_rule_active);
        // Nor does it get lost when the in-app host starts with another address.
        inner.reconcile(Some(&second));
        assert!(inner.config().firewall_rule_exists);
    }
    assert_eq!(change(&|s| settle_seen(s, none.clone())), None);
    assert!(!state.lock().unwrap().config().firewall_rule_exists);
    // Added, but not read back.
    let added = |s: &mut Inner| keep_unread_change(s, Some(second.clone()));
    assert_eq!(change(&added), Some(second.ip));
    assert_eq!(change(&|s| settle_firewall(s, None)), Some(second.ip));
    assert_eq!(change(&settled(None)), None);
    std::fs::remove_dir_all(dir).unwrap();
}

fn read_firewall_with(
    online_scope: Option<Scope>,
    current: Option<&Scope>,
    host_scope: Option<&Scope>,
    verified_rule_ip: impl FnOnce() -> Result<Option<Ipv4Addr>, TailnetError>,
    existing_rule: impl FnOnce() -> Result<Option<ExistingFirewallRule>, TailnetError>,
) -> Option<(Option<Scope>, bool)> {
    let seen = std::cell::Cell::new(None);
    let absent = std::cell::Cell::new(false);
    let next = reconcile_firewall_on_poll_with(
        online_scope,
        current,
        host_scope,
        || {
            let ip = verified_rule_ip()?;
            absent.set(ip.is_none());
            // Only a rule for the service passes this check.
            seen.set(ip.map(|ip| ExistingFirewallRule {
                ip,
                matches_service_exe: true,
            }));
            Ok(ip)
        },
        || {
            let rule = existing_rule()?;
            absent.set(rule.is_none());
            seen.set(rule);
            Ok(rule.map(|rule| rule.ip))
        },
    );
    let seen = seen.get();
    let firewall = match next {
        // It does not count, but nobody saw that it is gone. So it stays possible to remove it.
        Some(None) if !absent.get() => current.cloned(),
        Some(next) => next,
        // The rule that is known already stays, if one was seen at all.
        None => {
            seen?;
            current.cloned()
        }
    };
    let covers_service = covers(firewall.as_ref(), seen);
    Some((firewall, covers_service))
}

#[cfg(test)]
#[test]
fn a_firewall_rule_counts_for_the_service_only_if_that_was_seen_with_it() {
    let scope = |last| Scope {
        ip: Ipv4Addr::new(100, 64, 0, last),
        network: "example.ts.net".into(),
        self_peer_id: Some("self-1".into()),
        name: "host".into(),
    };
    let (here, elsewhere) = (scope(5), scope(99));
    let rule = |ip, matches_service_exe| {
        Ok(Some(ExistingFirewallRule {
            ip,
            matches_service_exe,
        }))
    };
    let foreign = || TailnetError::Firewall("foreign or ambiguous firewall rule".into());
    let failed = || TailnetError::Firewall("firewall COM operation failed".into());
    let read = |online: Option<&Scope>, current, host, verified, existing| {
        read_firewall_with(online.cloned(), current, host, || verified, || existing)
            .map(|(firewall, covers)| (firewall.map(|fw| fw.ip), covers))
    };

    // The rule was replaced by one for another address between two looks.
    assert!(covers(Some(&here), rule(here.ip, true).unwrap()));
    assert!(!covers(Some(&here), rule(elsewhere.ip, true).unwrap()));
    assert!(!covers(None, rule(here.ip, true).unwrap()));
    // Nothing has been read yet.
    assert!(!AppState::default().lock().unwrap().firewall_covers_service);
    // A rule for an older version is found right after the start.
    let old = read(
        Some(&here),
        None,
        None,
        Err(foreign()),
        rule(here.ip, false),
    );
    assert_eq!(old, Some((Some(here.ip), false)));
    // The same rule again, online and offline.
    for online in [Some(&here), None] {
        for covers in [true, false] {
            let seen = read(
                online,
                Some(&here),
                None,
                Err(failed()),
                rule(here.ip, covers),
            );
            assert_eq!(seen, Some((Some(here.ip), covers)));
        }
    }
    let good = read(Some(&here), None, None, Ok(Some(here.ip)), Err(failed()));
    assert_eq!(good, Some((Some(here.ip), true)));
    let gone = read(Some(&here), Some(&here), None, Ok(None), Err(failed()));
    assert_eq!(gone, Some((None, false)));
    // The in-app host keeps its rule while another address has one.
    let other = read(
        None,
        Some(&here),
        Some(&here),
        Err(failed()),
        rule(elsewhere.ip, true),
    );
    assert_eq!(other, Some((Some(here.ip), false)));
    // A rule that nobody recognizes, on a renamed adapter for example, does not count. But
    // it is still there and can only be removed if it stays known.
    for host in [None, Some(&here)] {
        let strange = |current| read(Some(&here), current, host, Err(foreign()), Err(foreign()));
        assert_eq!(strange(Some(&here)), Some((Some(here.ip), false)));
        assert_eq!(strange(None), Some((None, false)));
    }
    // Nothing was seen, so what is known stays as a whole.
    let unread = read(Some(&here), Some(&here), None, Err(failed()), Err(failed()));
    assert_eq!(unread, None);
}

#[cfg(test)]
#[test]
fn a_rule_for_an_older_version_does_not_count_after_a_change_that_ends_offline() {
    let scope = Scope {
        ip: Ipv4Addr::new(100, 64, 0, 5),
        network: "example.ts.net".into(),
        self_peer_id: None,
        name: "host".into(),
    };
    let foreign = || TailnetError::Firewall("foreign or ambiguous firewall rule".into());
    let rule = |matches_service_exe| {
        Ok(Some(ExistingFirewallRule {
            ip: scope.ip,
            matches_service_exe,
        }))
    };
    let offline = |rule| probe_firewall_with(None, || panic!("Tailscale is off"), || rule);
    for matches in [false, true] {
        let seen = offline(rule(matches)).unwrap();
        // Only one that lets the service in is what was asked for.
        let result = resolve_post_elevated_firewall_state(true, Some(&seen));
        assert_eq!(result.is_ok(), matches);
        assert!(seen.scope.as_ref().is_some_and(|fw| fw.ip == scope.ip));
        let state = AppState::default();
        let mut inner = state.lock().unwrap();
        settle_firewall(&mut inner, Some((seen.scope, seen.covers_service)));
        let active = inner.firewall_active_for(true, Some("100.64.0.5"));
        assert_eq!(active, matches);
        assert!(inner.config().firewall_rule_exists);
    }
    assert!(offline(Err(foreign())).is_none());

    let online = |verified| {
        let once = || panic!("one look is enough");
        probe_firewall_with(Some(scope.clone()), || verified, once)
    };
    let seen = online(Ok(Some(scope.ip))).unwrap();
    assert!(seen.scope == Some(scope.clone()) && seen.covers_service);
    assert!(resolve_post_elevated_firewall_state(true, Some(&seen)).is_ok());
    for verified in [Ok(None), Err(foreign())] {
        let seen = online(verified).unwrap();
        assert!(seen.scope.is_none() && !seen.covers_service);
    }
    assert!(online(Err(TailnetError::TailscaleTimeout)).is_none());
}

const FIREWALL_UNKNOWN: &str =
    "[td:firewall.unknown] The firewall rule could not be checked after the change";

/// What was seen after the helper, and whether it is what was asked for.
type FirewallOpOutcome = (Option<RuleSeen>, R<()>);

/// `ran` is how the helper ended. `unread` hears of a change that may be there although
/// nobody has seen it: the rule cannot be read, or the helper took too long and may still
/// make it.
fn after_firewall_helper(
    ran: R<()>,
    enabled: bool,
    look: impl FnOnce() -> Option<RuleSeen>,
    unread: impl FnOnce(),
) -> FirewallOpOutcome {
    if let Err(err) = ran {
        if err.starts_with("[td:firewall.timeout]") {
            unread();
        }
        return (None, Err(err));
    }
    let live = look();
    if live.is_none() {
        unread();
    }
    let result = resolve_post_elevated_firewall_state(enabled, live.as_ref());
    (live, result)
}

#[cfg(test)]
#[test]
fn a_rule_that_is_added_after_the_time_limit_stays_known_if_it_cannot_be_read() {
    let dir = std::env::temp_dir().join(format!("tnd-firewall-ip-{}", rand::random::<u128>()));
    std::fs::create_dir(&dir).unwrap();
    let scope = Scope {
        ip: Ipv4Addr::new(100, 64, 0, 5),
        network: "example.ts.net".into(),
        self_peer_id: None,
        name: "host".into(),
    };
    let ended = |ran: &str, added: Option<&Scope>| {
        let state = AppState::default();
        let look = || panic!("the helper has not done it");
        let (seen, result) = after_firewall_helper(Err(ran.into()), added.is_some(), look, || {
            let keep = |s: &mut Inner| keep_unread_change(s, added.cloned());
            change_firewall(&state, Ok(dir.clone()), keep).unwrap();
        });
        assert!(seen.is_none());
        assert_eq!(result, Err(ran.to_owned()));
        state
    };
    let shown = |state: &AppState| {
        let inner = state.lock().unwrap();
        (
            inner.firewall.as_ref().map(|fw| fw.ip),
            inner.firewall_active_for(true, Some("100.64.0.5")),
        )
    };
    let timeout = "[td:firewall.timeout] Firewall update timed out; waiting for completion";
    let foreign = || TailnetError::Firewall("foreign or ambiguous firewall rule".into());
    let failed = || TailnetError::Firewall("firewall COM operation failed".into());
    let late = |state: &AppState, rule: &dyn Fn() -> Result<Option<Ipv4Addr>, TailnetError>| {
        let known = state.lock().unwrap().firewall.clone();
        let existing = || {
            rule().map(|ip| {
                ip.map(|ip| ExistingFirewallRule {
                    ip,
                    matches_service_exe: true,
                })
            })
        };
        let seen = read_firewall_with(Some(scope.clone()), known.as_ref(), None, rule, existing);
        change_firewall(state, Ok(dir.clone()), |s| settle_firewall(s, seen)).unwrap();
        shown(state)
    };
    // The helper ends later, and nobody can say what it has done.
    for unclear in [failed, foreign] {
        let state = ended(timeout, Some(&scope));
        assert_eq!(shown(&state), (Some(scope.ip), false));
        assert_eq!(late(&state, &|| Err(unclear())), (Some(scope.ip), false));
        let next = AppState::default();
        recall_firewall(&mut next.lock().unwrap(), &dir);
        assert_eq!(shown(&next), (Some(scope.ip), false));
        // The first look that can read the rule tells.
        assert_eq!(late(&state, &|| Ok(Some(scope.ip))), (Some(scope.ip), true));
        assert_eq!(late(&state, &|| Ok(None)), (None, false));
    }
    // Nothing was to be added, or the helper never ran.
    assert_eq!(shown(&ended(timeout, None)), (None, false));
    let cancelled = "[td:firewall.uacCancelled] UAC elevation cancelled";
    assert_eq!(shown(&ended(cancelled, Some(&scope))), (None, false));
    std::fs::remove_dir_all(dir).unwrap();
}

/// Whether what was seen after the helper has ended is what was asked for.
fn resolve_post_elevated_firewall_state(enabled: bool, live: Option<&RuleSeen>) -> R<()> {
    let Some(seen) = live else {
        return Err(FIREWALL_UNKNOWN.into());
    };
    match (enabled, seen.scope.is_some()) {
        (true, true) if seen.covers_service => Ok(()),
        // It is one for an older version, or it is on another adapter now.
        (true, true) => {
            Err("[td:firewall.failed] Firewall rule does not let the service in".into())
        }
        (true, false) => Err("[td:firewall.failed] Firewall rule not active after update".into()),
        (false, true) => {
            Err("[td:firewall.failed] Firewall rule still active after removal".into())
        }
        (false, false) if seen.gone => Ok(()),
        // A rule is there, but nobody recognizes it. It may be the one to remove.
        (false, false) => Err(FIREWALL_UNKNOWN.into()),
    }
}

#[cfg(test)]
#[test]
fn a_rule_that_nobody_recognizes_is_not_a_rule_that_was_removed() {
    let scope = Scope {
        ip: Ipv4Addr::new(100, 64, 0, 5),
        network: "example.ts.net".into(),
        self_peer_id: None,
        name: "host".into(),
    };
    let look = |verified| {
        let once = || panic!("one look is enough");
        probe_firewall_with(Some(scope.clone()), || verified, once).unwrap()
    };
    let foreign = TailnetError::Firewall("foreign or ambiguous firewall rule".into());
    let strange = look(Err(foreign));
    let result = resolve_post_elevated_firewall_state(false, Some(&strange));
    assert_eq!(result, Err(FIREWALL_UNKNOWN.to_owned()));
    // The command goes on with this then. The address stays, so that it can be removed.
    let state = AppState::default();
    let mut inner = state.lock().unwrap();
    settle_firewall(&mut inner, Some((Some(scope.clone()), true)));
    settle_seen(&mut inner, strange);
    assert!(inner.firewall == Some(scope.clone()));
    assert!(!inner.firewall_active_for(true, Some("100.64.0.5")));

    let gone = look(Ok(None));
    let result = resolve_post_elevated_firewall_state(false, Some(&gone));
    assert_eq!(result, Ok(()));
    settle_seen(&mut inner, gone);
    assert!(inner.firewall.is_none());
}

#[test]
fn firewall_post_elevation_and_offline_poll_distinguish_absent_from_unknown() {
    let ip = Ipv4Addr::new(100, 64, 0, 5);
    let scope = Scope {
        ip,
        network: "example.ts.net".into(),
        self_peer_id: Some("self-1".into()),
        name: "host".into(),
    };

    // Enable: only a confirmed active rule succeeds. Disable: only a confirmed absent one.
    let failed = |enabled, live| {
        resolve_post_elevated_firewall_state(enabled, live)
            .err()
            .unwrap()
    };
    let (there, gone) = (
        RuleSeen {
            scope: Some(scope.clone()),
            covers_service: true,
            gone: false,
        },
        RuleSeen {
            scope: None,
            covers_service: false,
            gone: true,
        },
    );
    assert!(resolve_post_elevated_firewall_state(true, Some(&there)).is_ok());
    assert!(failed(true, Some(&gone)).starts_with("[td:firewall.failed]"));
    assert!(failed(false, Some(&there)).starts_with("[td:firewall.failed]"));
    assert!(resolve_post_elevated_firewall_state(false, Some(&gone)).is_ok());
    // Neither can be claimed when the rule cannot be read.
    for enabled in [true, false] {
        assert_eq!(failed(enabled, None), FIREWALL_UNKNOWN);
    }

    // Offline poll preserves saved firewall scope when owned rule still exists or query errors,
    // clears only when absence is confirmed, and surfaces owned rule on fresh offline start.
    assert!(reconcile_firewall_on_poll_with(
        None,
        Some(&scope),
        None,
        || panic!("online rule_exists not called offline"),
        || Ok(Some(ip)),
    )
    .is_none());
    assert!(reconcile_firewall_on_poll_with(
        None,
        Some(&scope),
        None,
        || panic!("online rule_exists not called offline"),
        || Err(TailnetError::Firewall("com error".into())),
    )
    .is_none());
    assert!(matches!(
        reconcile_firewall_on_poll_with(
            None,
            Some(&scope),
            None,
            || panic!("online rule_exists not called offline"),
            || Ok(None),
        ),
        Some(None)
    ));
    let fresh_offline = reconcile_firewall_on_poll_with(
        None,
        None,
        None,
        || panic!("online rule_exists not called offline"),
        || Ok(Some(ip)),
    )
    .flatten()
    .expect("owned offline rule should be surfaced");
    assert_eq!(fresh_offline.ip, ip);

    // CS-R-003: Online foreign error and online scope mismatch clear stale active state;
    // transient online COM error with matching scope preserves known good state.
    let other_scope = Scope {
        ip: Ipv4Addr::new(100, 64, 0, 99),
        ..scope.clone()
    };
    assert!(matches!(
        reconcile_firewall_on_poll_with(
            Some(scope.clone()),
            Some(&scope),
            None,
            || Err(TailnetError::Firewall(
                "foreign or ambiguous firewall rule".into()
            )),
            || Err(TailnetError::Firewall(
                "foreign or ambiguous firewall rule".into()
            )),
        ),
        Some(None)
    ));
    // F-003 (8449e8): Online legacy tailnet-desk.exe rule (verified_rule_ip -> foreign,
    // existing_rule_ip -> Ok(Some(ip))) stays visible when host is off so user can revoke it.
    let legacy_online = reconcile_firewall_on_poll_with(
        Some(scope.clone()),
        None,
        None,
        || {
            Err(TailnetError::Firewall(
                "foreign or ambiguous firewall rule".into(),
            ))
        },
        || Ok(Some(ip)),
    )
    .flatten()
    .expect("owned legacy rule should remain visible when host is off");
    assert_eq!(legacy_online.ip, ip);
    assert!(matches!(
        reconcile_firewall_on_poll_with(
            Some(other_scope.clone()),
            Some(&scope),
            None,
            || Err(TailnetError::TailscaleUnavailable(
                "Self or key expiry mismatch".into()
            )),
            || Ok(None),
        ),
        Some(None)
    ));
    // F-003: Online IP change with host off surfaces the lingering owned old-IP rule so
    // the settings toggle remains enabled and revocable.
    let old_ip_online = reconcile_firewall_on_poll_with(
        Some(other_scope.clone()),
        None,
        None,
        || {
            Err(TailnetError::TailscaleUnavailable(
                "Self or key expiry mismatch".into(),
            ))
        },
        || Ok(Some(ip)),
    )
    .flatten()
    .expect("owned old-IP rule should remain visible when host is off");
    assert_eq!(old_ip_online.ip, ip);
    // While hosting on the new IP, do not surface the old-IP rule as active.
    assert!(matches!(
        reconcile_firewall_on_poll_with(
            Some(other_scope.clone()),
            Some(&scope),
            Some(&other_scope),
            || Err(TailnetError::TailscaleUnavailable(
                "Self or key expiry mismatch".into()
            )),
            || panic!("existing_rule_ip not needed when host_scope is active"),
        ),
        Some(None)
    ));
    assert!(reconcile_firewall_on_poll_with(
        Some(scope.clone()),
        Some(&scope),
        None,
        || Err(TailnetError::Firewall(
            "firewall COM operation failed".into()
        )),
        || Err(TailnetError::Firewall(
            "firewall COM operation failed".into()
        )),
    )
    .is_none());
    // F-003 follow-up: online COM error followed by confirmed Ok(None) absence clears active state.
    assert!(matches!(
        reconcile_firewall_on_poll_with(
            Some(scope.clone()),
            Some(&scope),
            None,
            || Err(TailnetError::Firewall(
                "firewall COM operation failed".into()
            )),
            || Ok(None),
        ),
        Some(None)
    ));
    // F-001: When verified_rule_ip returns a newer IP than the earlier online_scope snapshot,
    // record the actually verified rule IP instead of the stale online_scope IP.
    let verified_other = reconcile_firewall_on_poll_with(
        Some(scope.clone()),
        None,
        None,
        || Ok(Some(other_scope.ip)),
        || panic!("existing_rule_ip not called when verified_rule_ip succeeds"),
    )
    .flatten()
    .expect("verified rule IP should be recorded");
    assert_eq!(verified_other.ip, other_scope.ip);
    // F-002: Online IP change with host off where existing_rule_ip fails (e.g. localized
    // offline adapter) preserves the saved scope so it remains revocable via saved IP.
    assert!(reconcile_firewall_on_poll_with(
        Some(other_scope.clone()),
        Some(&scope),
        None,
        || Err(TailnetError::TailscaleUnavailable(
            "Self or key expiry mismatch".into()
        )),
        || Err(TailnetError::Firewall(
            "foreign or ambiguous firewall rule".into()
        )),
    )
    .is_none());
    // F-001 (f3a92d): Offline IP-only saved scope returning online with same IP must NOT
    // be cleared due to metadata differences when verified_rule_ip transiently fails and
    // existing_rule_ip confirms the same IP.
    let ip_only_saved = Scope {
        ip,
        network: String::new(),
        self_peer_id: None,
        name: String::new(),
    };
    assert!(reconcile_firewall_on_poll_with(
        Some(scope.clone()),
        Some(&ip_only_saved),
        None,
        || Err(TailnetError::TailscaleUnavailable("temporary".into())),
        || Ok(Some(ip)),
    )
    .is_none());

    // F-003: Inner::config() keeps an old-IP rule visible while hosting is off,
    // but reports firewall_rule_active = false when hosting is bound to a different IP.
    let app_state = AppState::default();
    {
        let mut s = app_state.lock().unwrap();
        s.firewall = Some(scope.clone());
        s.firewall_covers_service = true;
        assert!(s.config().firewall_rule_active);
        let mut svc_cfg = s.config();
        svc_cfg.enabled = true;
        svc_cfg.bind_ip = Some(other_scope.ip.to_string());
        s.service_host = Some(crate::host::bridge::Snapshot {
            config: svc_cfg.clone(),
            session: None,
            pending: vec![],
            device_access: None,
        });
        assert!(!s.config().firewall_rule_active);
        svc_cfg.bind_ip = Some(scope.ip.to_string());
        s.service_host.as_mut().unwrap().config = svc_cfg;
        assert!(s.config().firewall_rule_active);

        // CS-R-001: Legacy tailnet-desk.exe rule (firewall_covers_service = false) must NOT
        // count as active for an enabled service host on the same IP, yet remains visible off.
        s.firewall_covers_service = false;
        assert!(!s.config().firewall_rule_active);
        s.service_host.as_mut().unwrap().config.enabled = false;
        assert!(s.config().firewall_rule_active);

        // F-002: Owned service firewall rule never covers the in-app local host listener,
        // while a leftover rule remains visible and revocable when local hosting is off.
        s.service_host = None;
        s.firewall_covers_service = true;
        assert!(s.config().firewall_rule_active);
        s.host = Some(Host {
            scope: scope.clone(),
            fingerprint: "f".repeat(64),
            generation: 1,
            not_receiving: None,
            _stop: tokio::sync::oneshot::channel().0,
        });
        assert!(!s.config().firewall_rule_active);
    }
}

/// Opening the port goes through the service. Closing it must also work while the
/// service is stopped, or the open port could not be closed from the app.
fn firewall_needs_service(enabled: bool, running: &R<bool>) -> bool {
    enabled && matches!(running, Ok(false))
}

#[cfg(test)]
#[test]
fn a_stopped_service_blocks_opening_the_port_but_not_closing_it() {
    assert!(firewall_needs_service(true, &Ok(false)));
    assert!(!firewall_needs_service(true, &Ok(true)));
    assert!(!firewall_needs_service(false, &Ok(false)));
}

#[tauri::command]
pub async fn set_host_firewall(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    enabled: bool,
) -> R<HostConfigDto> {
    main_only(&window)?;
    if crate::prelogin::has_live_pending_firewall_helper() {
        return Err("[td:firewall.busy] Firewall update already in progress".into());
    }
    let _guard = state.firewall_gate.lock().await;
    if crate::prelogin::has_live_pending_firewall_helper() {
        return Err("[td:firewall.busy] Firewall update already in progress".into());
    }
    let op_epoch = state
        .firewall_epoch
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
        + 1;
    let saved = state.lock()?.firewall.clone();
    let app_for_reap = app.clone();
    let app_for_unknown = app.clone();
    let outcome: R<FirewallOpOutcome> = blocking(move || {
        crate::settings_access::ensure_settings_allowed(
            &app_for_reap,
            tailnet_desk_protocol::SettingsOperation::Weaken,
        )?;
        // Fast pre-flight before launching the helper (direct hidden spawn when already
        // elevated, UAC runas when non-elevated): when enabling, fail immediately if the
        // service is stopped (never auto-start a stopped service and disrupt an in-app
        // host session) or Tailscale is offline. Closing the port needs neither.
        if firewall_needs_service(enabled, &host::bridge::service_running()) {
            return Ok((
                None,
                Err("[td:service.unavailable] Service unavailable".into()),
            ));
        }
        let preflight_scope = if enabled {
            match Scope::new(&tailnet_status()) {
                Ok(scope) => Some(scope),
                Err(_) => {
                    return Ok((
                        None,
                        Err("[td:firewall.tailscaleOffline] Tailscale unavailable".into()),
                    ));
                }
            }
        } else {
            None
        };
        let ran = crate::prelogin::run_elevated_firewall_action(
            enabled,
            saved.as_ref().map(|s| s.ip),
            move || {
                let state = app_for_reap.state::<AppState>();
                // Acquire firewall_gate before querying or writing so late reconciliation
                // can never race with or overwrite a subsequent firewall toggle (F-002/CS-R-004).
                let _guard = state.firewall_gate.blocking_lock();
                if state
                    .firewall_epoch
                    .load(std::sync::atomic::Ordering::Acquire)
                    != op_epoch
                {
                    return;
                }
                let status = tailnet_status();
                let (saved_fw, host_scope) = match state.lock() {
                    Ok(s) => (s.firewall.clone(), s.host.as_ref().map(|h| h.scope.clone())),
                    Err(_) => return,
                };
                let seen = read_firewall(&status, saved_fw.as_ref(), host_scope.as_ref());
                let dir = storage::directory(&app_for_reap);
                let _ = change_firewall(&state, dir, |s| settle_firewall(s, seen));
                host_changed(&app_for_reap);
            },
        );
        let look = || firewall_answer(probe_live_firewall_state);
        Ok(after_firewall_helper(ran, enabled, look, || {
            let state = app_for_unknown.state::<AppState>();
            let _ = change_firewall(&state, storage::directory(&app_for_unknown), |s| {
                keep_unread_change(s, preflight_scope);
            });
            host_changed(&app_for_unknown);
        }))
    })
    .await;
    let (observed, result) = match outcome {
        Ok(pair) => pair,
        Err(err) => (None, Err(err)),
    };
    match result {
        Ok(()) => {
            let config = change_firewall(&state, storage::directory(&app), |s| {
                settle_firewall(s, observed.map(|seen| (seen.scope, seen.covers_service)));
                s.config()
            })?;
            host_changed(&app);
            Ok(with_settings_access(&app, config))
        }
        Err(err) => {
            // Apply any confirmed post-helper observation immediately under firewall_gate so
            // a confirmed Some(None) absence is never lost to a transient second COM error.
            if let Some(actual) = observed {
                let _ = take_seen(&app, &state, actual);
            } else if !err.starts_with("[td:firewall.uacCancelled]")
                && !err.starts_with("[td:firewall.busy]")
                && !err.starts_with("[td:firewall.timeout]")
            {
                if let Ok(Some(actual)) =
                    blocking(|| Ok(firewall_answer(probe_live_firewall_state))).await
                {
                    let done = if enabled {
                        actual.covers_service
                    } else {
                        actual.gone
                    };
                    let config = take_seen(&app, &state, actual)?;
                    if err == FIREWALL_UNKNOWN && done {
                        return Ok(with_settings_access(&app, config));
                    }
                }
            }
            Err(err)
        }
    }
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
        if window.label() != "main" {
            // A viewer keeps its own magnifier. Every other setting in its
            // payload is ignored, exactly like a stale launcher form.
            return persist_viewer(&app, &window, &state, |inner| {
                viewer_loupe(inner, window.label(), prefs)
            });
        }
        let mut theme_changed = false;
        let saved = persist_preferences(&app, &state, |inner| {
            let next = launcher_preferences(inner, prefs);
            theme_changed = inner.prefs.theme != next.theme;
            Ok(next)
        })?;
        // Queue native window work only after the preferences gate is released.
        if theme_changed {
            let _ = crate::native_theme::refresh(&app);
        }
        Ok(saved)
    })
    .await
}

fn viewer_loupe(inner: &Inner, window: &str, mut form: UiPreferencesDto) -> R<UiPreferencesDto> {
    keep_newer_loupe(inner, &mut form);
    inner.viewer_preference_update(window, |saved| take_magnifier(saved, form))
}

fn take_magnifier(saved: &mut UiPreferencesDto, from: UiPreferencesDto) {
    saved.loupe_shape = from.loupe_shape;
    saved.loupe_size = from.loupe_size;
    saved.loupe_zoom = from.loupe_zoom;
}

fn launcher_preferences(inner: &Inner, mut next: UiPreferencesDto) -> UiPreferencesDto {
    // Dedicated commands own these fields. A stale full-form save cannot undo them.
    next.file_receive_dir
        .clone_from(&inner.prefs.file_receive_dir);
    next.peer_aliases.clone_from(&inner.prefs.peer_aliases);
    next.hidden_peer_ids
        .clone_from(&inner.prefs.hidden_peer_ids);
    next.locked_peer_ids
        .clone_from(&inner.prefs.locked_peer_ids);
    next.magnetic_snap = inner.prefs.magnetic_snap;
    next.toolbar_click_only = inner.prefs.toolbar_click_only;
    next.monitor_bar_collapsed = inner.prefs.monitor_bar_collapsed;
    next.auto_copy_sent_file_path = inner.prefs.auto_copy_sent_file_path;
    next.auto_start_with_windows = inner.prefs.auto_start_with_windows;
    next.share_clipboard_to_viewer = inner.prefs.share_clipboard_to_viewer;
    next.auto_create_vdd_on_headless = inner.prefs.auto_create_vdd_on_headless;
    next.allow_remote_vdd_control = inner.prefs.allow_remote_vdd_control;
    next.cleanup_temp_vdd_on_disconnect = inner.prefs.cleanup_temp_vdd_on_disconnect;
    next.allow_uac_control = inner.prefs.allow_uac_control;
    next.allow_host_curtain = inner.prefs.allow_host_curtain;
    next.allow_hevc = inner.prefs.allow_hevc;
    next.hidden_toolbar_items
        .clone_from(&inner.prefs.hidden_toolbar_items);
    keep_newer_loupe(inner, &mut next);
    next.revision = inner.prefs.revision;
    next
}

/// The launcher and the viewers all change the loupe. If another window did so after this form
/// was filled, a value that is still the one from then is only an old copy.
fn keep_newer_loupe(inner: &Inner, form: &mut UiPreferencesDto) {
    let later = |change: &&(u64, String, String, f32)| change.0 > form.revision;
    let count = inner.loupe_before.iter().take_while(later).count();
    // If all of them are later, nobody knows what the form was filled with. Then it counts.
    if count == 0 || count > LOUPE_HISTORY {
        return;
    }
    let (_, shape, size, zoom) = &inner.loupe_before[count - 1];
    let saved = &inner.prefs;
    if form.loupe_shape == *shape {
        form.loupe_shape.clone_from(&saved.loupe_shape);
    }
    if form.loupe_size == *size {
        form.loupe_size.clone_from(&saved.loupe_size);
    }
    if form.loupe_zoom == *zoom {
        form.loupe_zoom = saved.loupe_zoom;
    }
}

#[tauri::command]
pub async fn set_allow_hevc(
    app: AppHandle,
    window: WebviewWindow,
    enabled: bool,
) -> R<HostConfigDto> {
    press_option(app, window, HostOption::Hevc(enabled), None).await
}

#[tauri::command]
pub async fn set_allow_uac_control(
    app: AppHandle,
    window: WebviewWindow,
    enabled: bool,
    state: Option<String>,
) -> R<HostConfigDto> {
    press_option(app, window, HostOption::UacControl(enabled), state).await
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
        crate::settings_access::ensure_settings_allowed(
            &app,
            tailnet_desk_protocol::SettingsOperation::Mutate,
        )?;
        let _gate = state
            .preferences_gate
            .lock()
            .map_err(|_| "Preferences unavailable")?;
        // Before Windows is changed: reading the settings again asks Windows for this one.
        ensure_preferences_loaded(&app, &state, &storage::directory(&app)?)?;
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
pub async fn set_peer_locked(
    app: AppHandle,
    window: WebviewWindow,
    peer_id: String,
    locked: bool,
) -> R<UiPreferencesDto> {
    blocking(move || {
        main_only(&window)?;
        let clean = peer_id.trim();
        if clean.is_empty() || clean.len() > 128 || clean.bytes().any(|b| b.is_ascii_control()) {
            return Err("[td:peer.policyUnavailable] Invalid peer identifier".into());
        }
        update_preferences(&app, |prefs| {
            if locked
                && !prefs.locked_peer_ids.iter().any(|id| id == clean)
                && prefs.locked_peer_ids.len() >= 256
            {
                return Err("[td:peer.policyUnavailable] Too many locked peers".into());
            }
            prefs.set_peer_locked(clean.to_owned(), locked);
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

#[tauri::command]
pub async fn set_monitor_bar_collapsed(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    enabled: bool,
) -> R<UiPreferencesDto> {
    let state = state.inner().clone();
    blocking(move || {
        set_viewer_preference(&app, &window, &state, |prefs| {
            prefs.monitor_bar_collapsed = enabled
        })
    })
    .await
}

#[tauri::command]
pub async fn set_auto_copy_sent_file_path(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    enabled: bool,
) -> R<UiPreferencesDto> {
    let state = state.inner().clone();
    blocking(move || {
        set_viewer_preference(&app, &window, &state, |prefs| {
            prefs.auto_copy_sent_file_path = enabled;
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
    persist_viewer(app, window, state, |s| {
        s.viewer_preference_update(window.label(), update)
    })
}

fn persist_viewer(
    app: &AppHandle,
    window: &WebviewWindow,
    state: &AppState,
    update: impl FnOnce(&Inner) -> R<UiPreferencesDto>,
) -> R<UiPreferencesDto> {
    let _gate = state
        .preferences_gate
        .lock()
        .map_err(|_| "Preferences unavailable")?;
    persist_locked_with_gate(app, state, false, update)?;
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

/// Refuses a change that was made to defaults, because saving it would replace the
/// real values. The caller holds `preferences_gate`.
fn ensure_preferences_loaded(app: &AppHandle, state: &AppState, dir: &std::path::Path) -> R<()> {
    if recover_preferences(app, state, dir)? {
        return Err(crate::preferences::RELOADED.into());
    }
    Ok(())
}

// Both callers hold preferences_gate through the full commit or rollback.
fn persist_locked(
    app: &AppHandle,
    state: &AppState,
    update: impl FnOnce(&Inner) -> R<UiPreferencesDto>,
) -> R<UiPreferencesDto> {
    persist_locked_with_gate(app, state, true, update)
}

fn persist_locked_with_gate(
    app: &AppHandle,
    state: &AppState,
    mut require_settings_gate: bool,
    update: impl FnOnce(&Inner) -> R<UiPreferencesDto>,
) -> R<UiPreferencesDto> {
    let dir = storage::directory(app)?;
    ensure_preferences_loaded(app, state, &dir)?;
    crate::preferences::ensure_readable(&dir)?;
    let mut prefs = {
        let inner = state.lock()?;
        let mut prefs = update(&inner)?;
        prefs.toolbar_defaults_v2 = true;
        prefs.validate()?;
        if prefs == inner.prefs {
            require_settings_gate = false;
        }
        prefs
    };
    if require_settings_gate {
        // The options of the host never come this way.
        let op = tailnet_desk_protocol::SettingsOperation::Mutate;
        crate::settings_access::ensure_settings_allowed(app, op)?;
    }
    storage::save_prefs(&dir, &prefs)?;
    let public = state.lock()?.commit_preferences(&prefs);
    let _ = app.emit("tailnet://ui-preferences-changed", &public);
    // The tray speaks the language of the app.
    crate::update_tray(app);
    prefs.revision = public.revision;
    Ok(prefs)
}

#[tauri::command]
pub async fn check_for_update(
    window: WebviewWindow,
    lang: Option<String>,
) -> R<crate::update_check::UpdateCheckDto> {
    main_only(&window)?;
    let lang = crate::update_check::normalize_lang(lang.as_deref());
    let guard = crate::update_check::acquire_gate()?;
    blocking(move || {
        let _guard = guard;
        crate::update_check::check_sync(lang)
    })
    .await
}

#[tauri::command]
pub async fn open_update_download_page(window: WebviewWindow, lang: Option<String>) -> R<()> {
    main_only(&window)?;
    let lang = crate::update_check::normalize_lang(lang.as_deref());
    blocking(move || crate::update_check::open_download_page(Some(lang))).await
}

// v1.3 host security: settings, audit trail, diagnostics, OTP and one-time
// codes. A running service owns all of them. Without one, the per-user store of
// the in-app host answers through `host::security`.

const SERVICE_UNAVAILABLE: &str = "[td:service.unavailable] Service unavailable";

#[tauri::command]
pub async fn set_auto_lock_on_disconnect(
    app: AppHandle,
    window: WebviewWindow,
    enabled: bool,
) -> R<HostConfigDto> {
    press_option(app, window, HostOption::AutoLock(enabled), None).await
}

#[tauri::command]
pub async fn set_host_disarm_at(
    app: AppHandle,
    window: WebviewWindow,
    disarm_at_unix: Option<u64>,
) -> R<HostConfigDto> {
    main_only(&window)?;
    host::security::check_disarm_at(disarm_at_unix, now_unix()?)?;
    press_option(app, window, HostOption::DisarmAt(disarm_at_unix), None).await
}

#[tauri::command]
pub async fn set_allow_ghost_pointer(
    app: AppHandle,
    window: WebviewWindow,
    enabled: bool,
) -> R<HostConfigDto> {
    press_option(app, window, HostOption::GhostPointer(enabled), None).await
}

/// Ask the service, or the in-app host store when no service runs. A service
/// that answers with anything but the expected reply is treated as unavailable.
fn service_or_local<T>(
    app: &AppHandle,
    request: ServiceIpcRequest,
    reply: impl FnOnce(ServiceIpcResponse) -> Option<T>,
    local: impl FnOnce(&AppHandle) -> R<T>,
) -> R<T> {
    let local_op = tailnet_desk_service::classify_request(&request);
    let invalidates = matches!(
        request,
        ServiceIpcRequest::ConfirmTotpSetup { .. }
            | ServiceIpcRequest::SetUnattendedAuthMode { .. }
            | ServiceIpcRequest::DisableTotp
    );
    match host::bridge::query_action(app, request)? {
        Some(response) => reply(response).ok_or_else(|| SERVICE_UNAVAILABLE.into()),
        None => {
            app.state::<AppState>()
                .settings_access
                .authorize(app, local_op)?;
            let out = local(app)?;
            if invalidates {
                app.state::<AppState>().settings_access.invalidate_leases();
                host_changed(app);
            }
            Ok(out)
        }
    }
}

/// Like [`service_or_local`] for a change to the unattended credentials: one at
/// a time, and the host card learns the new OTP state and code count.
fn credential_change<T>(
    app: &AppHandle,
    request: ServiceIpcRequest,
    reply: impl FnOnce(ServiceIpcResponse) -> Option<T>,
    local: impl FnOnce(&AppHandle) -> R<T>,
) -> R<T> {
    let state = app.state::<AppState>();
    let _gate = state
        .preferences_gate
        .lock()
        .map_err(|_| "Preferences unavailable")?;
    let result = service_or_local(app, request, reply, local);
    // The in-app store already refreshed itself. A failed change may still
    // have reached the service, so its snapshot is read again either way.
    let _ = host::bridge::recheck(app);
    result
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SecurityLogDto {
    entries: Vec<SecurityLogEntry>,
}

fn security_log_reply(response: ServiceIpcResponse) -> Option<SecurityLogDto> {
    match response {
        ServiceIpcResponse::SecurityLog { entries } => Some(SecurityLogDto { entries }),
        _ => None,
    }
}

#[tauri::command]
pub async fn get_security_log(app: AppHandle, window: WebviewWindow) -> R<SecurityLogDto> {
    main_only(&window)?;
    blocking(move || {
        service_or_local(
            &app,
            ServiceIpcRequest::GetSecurityLog,
            security_log_reply,
            |app| host::security::security_log(app).map(|entries| SecurityLogDto { entries }),
        )
    })
    .await
}

/// Who cleared the log, for its tombstone: the Windows account name reduced to
/// plain label characters.
fn actor_label(account: Option<&str>) -> String {
    let label: String = account
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(32)
        .collect();
    if label.is_empty() {
        "local-user".into()
    } else {
        label
    }
}

/// Everything goes except one tombstone that says who cleared it. A service
/// host only obeys an elevated administrator.
#[tauri::command]
pub async fn clear_security_log(app: AppHandle, window: WebviewWindow) -> R<SecurityLogDto> {
    main_only(&window)?;
    blocking(move || {
        let actor_label = actor_label(std::env::var("USERNAME").ok().as_deref());
        service_or_local(
            &app,
            ServiceIpcRequest::ClearSecurityLog {
                actor_label: actor_label.clone(),
            },
            security_log_reply,
            |app| {
                host::security::clear_security_log(app, &actor_label)
                    .map(|entries| SecurityLogDto { entries })
            },
        )
    })
    .await
}

fn read_diag_summary(app: &AppHandle) -> R<DiagSummary> {
    let summary = service_or_local(
        app,
        ServiceIpcRequest::GetDiagSummary,
        |response| match response {
            ServiceIpcResponse::DiagSummaryResponse { summary } => Some(summary),
            _ => None,
        },
        host::security::diag_summary,
    )?;
    let lang = app
        .state::<AppState>()
        .lock()
        .map_or(Lang::En, |inner| Lang::of(&inner.prefs.language));
    Ok(with_export_text(summary, lang))
}

/// The launcher would show a sentence of its own for an empty text, but the file gets this one.
fn with_export_text(mut summary: DiagSummary, lang: Lang) -> DiagSummary {
    if summary.export_text.is_empty() {
        summary.export_text = format!("{}\n", lang.pick(crate::text::NO_DIAGNOSTICS));
    }
    summary
}

#[tauri::command]
pub async fn get_diag_summary(app: AppHandle, window: WebviewWindow) -> R<DiagSummary> {
    main_only(&window)?;
    blocking(move || {
        let summary = read_diag_summary(&app)?;
        crate::diag_export::PREVIEW.show(&summary.export_text);
        Ok(summary)
    })
    .await
}

/// Save the diagnostics summary that was shown where the user says. `text` is what the open
/// preview shows. It is written to that file only: the clipboard is never involved.
#[tauri::command]
pub async fn export_diag_summary_txt(
    app: AppHandle,
    window: WebviewWindow,
    text: Option<String>,
) -> R<crate::diag_export::DiagExportResult> {
    main_only(&window)?;
    // Read it again all the same: the settings may have been locked since it was shown.
    let current = blocking(move || read_diag_summary(&app)).await?.export_text;
    let text = crate::diag_export::PREVIEW.text(text, current)?;
    crate::diag_export::save(&window, text).await
}

fn totp_status_reply(response: ServiceIpcResponse) -> Option<TotpStatus> {
    match response {
        ServiceIpcResponse::TotpStatusResponse { status } => Some(status),
        _ => None,
    }
}

#[tauri::command]
pub async fn get_totp_status(app: AppHandle, window: WebviewWindow) -> R<TotpStatus> {
    main_only(&window)?;
    blocking(move || {
        service_or_local(
            &app,
            ServiceIpcRequest::GetTotpStatus,
            totp_status_reply,
            host::security::totp_status,
        )
    })
    .await
}

/// A pending OTP enrollment. Nothing is stored until a code confirms it, and
/// the secret is wiped as soon as it has been handed to the launcher.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TotpSetupDto {
    secret_base32: String,
    otpauth_uri: String,
    qr_svg: String,
}

impl Drop for TotpSetupDto {
    fn drop(&mut self) {
        self.secret_base32.zeroize();
        self.otpauth_uri.zeroize();
        self.qr_svg.zeroize();
    }
}

#[tauri::command]
pub async fn start_totp_setup(app: AppHandle, window: WebviewWindow) -> R<TotpSetupDto> {
    main_only(&window)?;
    blocking(move || {
        let host_label = host::security::totp_label(
            std::env::var("COMPUTERNAME")
                .ok()
                .as_deref()
                .unwrap_or_default(),
        );
        service_or_local(
            &app,
            ServiceIpcRequest::StartTotpSetup {
                host_label: host_label.clone(),
            },
            |response| match response {
                ServiceIpcResponse::TotpSetupChallenge {
                    secret_base32,
                    otpauth_uri,
                    qr_svg,
                } => Some(TotpSetupDto {
                    secret_base32,
                    otpauth_uri,
                    qr_svg,
                }),
                _ => None,
            },
            |_| {
                let mut setup = host::security::start_totp(&host_label)?;
                Ok(TotpSetupDto {
                    secret_base32: std::mem::take(&mut *setup.secret_base32),
                    otpauth_uri: std::mem::take(&mut *setup.otpauth_uri),
                    qr_svg: std::mem::take(&mut *setup.qr_svg),
                })
            },
        )
    })
    .await
}

#[tauri::command]
pub async fn confirm_totp_setup(
    app: AppHandle,
    window: WebviewWindow,
    secret_base32: String,
    code: String,
    mode: UnattendedAuthMode,
) -> R<TotpStatus> {
    let secret = Zeroizing::new(secret_base32);
    let code = Zeroizing::new(code);
    main_only(&window)?;
    blocking(move || {
        let digits = host::security::otp_digits(Some(&code)).ok_or(host::security::TOTP_INVALID)?;
        if secret.is_empty() || secret.len() > 128 || !secret.is_ascii() {
            return Err(host::security::TOTP_INVALID.into());
        }
        credential_change(
            &app,
            // The bridge wipes its copies once the pipe has taken them.
            ServiceIpcRequest::ConfirmTotpSetup {
                secret_base32: secret.as_str().to_owned(),
                code: digits.as_str().to_owned(),
                mode,
            },
            totp_status_reply,
            |app| host::security::confirm_totp(app, &secret, &digits, mode),
        )
    })
    .await
}

#[tauri::command]
pub async fn set_unattended_auth_mode(
    app: AppHandle,
    window: WebviewWindow,
    mode: UnattendedAuthMode,
) -> R<TotpStatus> {
    main_only(&window)?;
    blocking(move || {
        credential_change(
            &app,
            ServiceIpcRequest::SetUnattendedAuthMode { mode },
            totp_status_reply,
            |app| host::security::set_unattended_mode(app, mode),
        )
    })
    .await
}

#[tauri::command]
pub async fn disable_totp(app: AppHandle, window: WebviewWindow) -> R<TotpStatus> {
    main_only(&window)?;
    blocking(move || {
        credential_change(
            &app,
            ServiceIpcRequest::DisableTotp,
            totp_status_reply,
            host::security::disable_totp,
        )
    })
    .await
}

/// A freshly issued one-time code. This reply is the only time it is shown,
/// so it is wiped once it has been handed to the launcher.
#[derive(Serialize)]
#[serde(transparent)]
pub struct IssuedCodeDto(OneTimeCodeIssued);

impl Drop for IssuedCodeDto {
    fn drop(&mut self) {
        self.0.code.zeroize();
    }
}

#[tauri::command]
pub async fn issue_one_time_code(
    app: AppHandle,
    window: WebviewWindow,
    ttl_secs: u64,
    view_only: bool,
) -> R<IssuedCodeDto> {
    main_only(&window)?;
    blocking(move || {
        host::security::check_one_time_code_ttl(ttl_secs)?;
        credential_change(
            &app,
            ServiceIpcRequest::IssueOneTimeCode {
                ttl_secs,
                view_only,
            },
            |response| match response {
                ServiceIpcResponse::OneTimeCodeIssuedResponse { issued } => {
                    Some(IssuedCodeDto(issued))
                }
                _ => None,
            },
            |app| host::security::issue_one_time_code(app, ttl_secs, view_only).map(IssuedCodeDto),
        )
    })
    .await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OneTimeCodesDto {
    codes: Vec<OneTimeCodeSummary>,
}

fn one_time_codes_reply(response: ServiceIpcResponse) -> Option<OneTimeCodesDto> {
    match response {
        ServiceIpcResponse::OneTimeCodes { codes } => Some(OneTimeCodesDto { codes }),
        _ => None,
    }
}

#[tauri::command]
pub async fn list_one_time_codes(app: AppHandle, window: WebviewWindow) -> R<OneTimeCodesDto> {
    main_only(&window)?;
    blocking(move || {
        service_or_local(
            &app,
            ServiceIpcRequest::ListOneTimeCodes,
            one_time_codes_reply,
            |app| host::security::one_time_codes(app).map(|codes| OneTimeCodesDto { codes }),
        )
    })
    .await
}

#[tauri::command]
pub async fn revoke_one_time_code(
    app: AppHandle,
    window: WebviewWindow,
    id: String,
) -> R<OneTimeCodesDto> {
    main_only(&window)?;
    blocking(move || {
        host::security::check_one_time_code_id(&id)?;
        credential_change(
            &app,
            ServiceIpcRequest::RevokeOneTimeCode { id: id.clone() },
            one_time_codes_reply,
            |app| {
                host::security::revoke_one_time_code(app, &id)
                    .map(|codes| OneTimeCodesDto { codes })
            },
        )
    })
    .await
}

/// Show this viewer's pointer on the host screen. It is a hint, never input,
/// so a view-only session may send it too. `false`: not sent this time.
#[tauri::command]
pub fn send_pointer_ping(
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
    monitor_id: u32,
    norm_x: u16,
    norm_y: u16,
) -> R<bool> {
    state.pointer_ping(window.label(), &session_id, monitor_id, norm_x, norm_y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_that_does_not_answer_is_not_taken_for_a_missing_one() {
        let (runs, stopped, unknown) = (Some(true), Some(false), None);
        // What Windows says before the first attempt and after the last one.
        for (before, after, attempts) in [
            (runs, runs, 3),
            (runs, stopped, 3),
            (runs, unknown, 3),
            (unknown, unknown, 3),
            (unknown, runs, 3),
            (stopped, stopped, 1),
            (stopped, runs, 1),
        ] {
            let row = format!("{before:?} {after:?}");
            let asked = std::cell::Cell::new(0);
            let silent = || {
                asked.set(asked.get() + 1);
                None
            };
            let says = || if asked.get() == 0 { before } else { after };
            let (status, answered) = service_status(silent, says, || ());
            assert_eq!(asked.get(), attempts, "{row}");
            assert!(!answered && !status.running_as_system, "{row}");
            assert_eq!(status.service_runs, after, "{row}");
            let page = serde_json::to_value(&status).unwrap();
            let field = page.get("serviceRuns").and_then(|value| value.as_bool());
            assert_eq!(field, after, "{row}");
        }
        // The pipe answers, whatever Windows says.
        for says in [runs, stopped, unknown] {
            let answer = || {
                Some(ServiceIpcResponse::Status {
                    running_as_system: true,
                    active_session_id: 1,
                    active_desktop: tailnet_desk_protocol::DesktopKind::Default,
                    sas_policy_enabled: false,
                    allow_uac_control: false,
                    version: "1".into(),
                    build_sha: None,
                    settings_protection_supported: true,
                })
            };
            let (status, answered) = service_status(answer, || says, || ());
            assert!(answered && status.running_as_system);
            assert_eq!(status.service_runs, runs);
        }
    }

    #[test]
    fn in_app_host_responses_carry_the_settings_gate_and_keep_a_service_gate() {
        use tailnet_desk_protocol::SettingsProtectionSupport;

        let state = AppState::default();
        let bare = state.lock().unwrap().config();
        // This is what used to reach the launcher after the complete event.
        assert!(serde_json::to_value(&bare)
            .unwrap()
            .get("settingsAccess")
            .is_none());

        let local = SettingsAccessSnapshot {
            support: SettingsProtectionSupport::Supported,
            host_unix: Some(1),
            ..Default::default()
        };
        let sent = complete_host_config(bare, || local);
        assert_eq!(sent.settings_access, Some(local));
        let json = serde_json::to_value(&sent).unwrap();
        assert_eq!(json["settingsAccess"]["support"], "supported");
        assert!(json["settingsAccess"]["policy"].is_object());

        // The gate a service evaluated is authoritative and is not recomputed.
        let kept = complete_host_config(sent, || panic!("service gate replaced"));
        assert_eq!(kept.settings_access, Some(local));
    }

    #[test]
    fn the_last_host_event_is_the_newest_and_no_event_waits_for_the_settings_file() {
        let state = AppState::default();
        let enabled = |on| {
            let mut config = state.lock().unwrap().config();
            config.enabled = on;
            config.settings_access = Some(SettingsAccessSnapshot::default());
            state.lock().unwrap().service_host = Some(host::bridge::Snapshot {
                config,
                session: None,
                pending: vec![],
                device_access: None,
            });
        };
        let sent = std::cell::RefCell::new(Vec::new());
        let emit = |config: HostConfigDto| sent.borrow_mut().push(config.enabled);
        publish_host(
            &state,
            || {
                // Meanwhile a service has answered, and its event is out already.
                enabled(true);
                publish_host(&state, || unreachable!(), emit);
                Default::default()
            },
            emit,
        );
        assert_eq!(*sent.borrow(), [true, true]);
    }

    #[test]
    fn the_last_event_of_the_in_app_host_session_is_the_newest() {
        let state = AppState::default();
        let connect = |id: &str| {
            let mut session = transport::test_session();
            session.info.is_host = true;
            session.info.session_id = id.into();
            let info = session.info.clone();
            state.lock().unwrap().incoming = Some(session);
            info
        };
        let pause = |paused| {
            let mut inner = state.lock().unwrap();
            inner.incoming.as_mut().unwrap().info.privacy_paused = paused;
        };
        let seen = |s: &SessionInfoDto| (s.session_id.clone(), s.state.clone(), s.privacy_paused);
        let sent = |session: &SessionInfoDto| {
            let mut sent = None;
            publish_host_session(&state, session, |s| sent = Some(seen(s)));
            sent.unwrap()
        };
        let a = connect("a");
        pause(true);
        // Copied before the pause, reported after it.
        assert_eq!(sent(&a), ("a".into(), "connected".into(), true));
        // The end of A comes late: B is connected.
        state.lock().unwrap().incoming = None;
        let b = connect("b");
        assert_eq!(sent(&a), ("b".into(), "connected".into(), false));
        // An outdated report does not bring an ended session back.
        state.lock().unwrap().incoming = None;
        assert_eq!(sent(&b), ("b".into(), "disconnected".into(), false));

        // Whoever has taken the state sends it before anybody takes a newer one.
        connect("c");
        let c = state.lock().unwrap().host_session().cloned().unwrap();
        let order = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            publish_host_session(&state, &c, |s| {
                pause(true);
                let (started, start) = std::sync::mpsc::channel();
                let (order, state, c) = (&order, &state, &c);
                scope.spawn(move || {
                    started.send(()).unwrap();
                    publish_host_session(state, c, |s| {
                        order.lock().unwrap().push(s.privacy_paused);
                    });
                });
                start.recv().unwrap();
                std::thread::sleep(Duration::from_millis(100));
                order.lock().unwrap().push(s.privacy_paused);
            });
        });
        assert_eq!(*order.lock().unwrap(), [false, true]);
    }

    #[test]
    fn live_foreground_gate_routes_input_self_heals_active_viewer_and_blocks_follow_bypass() {
        use crate::focus::ForegroundHandles;
        use tailnet_desk_protocol::WireMessage;

        let state = AppState::default();
        let mut session = transport::test_session();
        let id = session.info.session_id.clone();
        let mid = session.info.active_monitor_id;
        let label = "viewer-test";
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        session.sender = Some(tx);
        session.window_monitors.insert(label.into(), vec![mid]);
        let queue = session.motion.clone();
        state.lock().unwrap().viewers.insert(id.clone(), session);
        assert_eq!(state.lock().unwrap().active_viewer, None);
        let motion = InputEvent::MouseMove {
            monitor_id: mid,
            norm_x: 0.5,
            norm_y: 0.5,
        };
        let press = InputEvent::MouseButton {
            button: tailnet_desk_protocol::MouseButtonKind::Left,
            pressed: true,
        };
        let send = |fg, root, owner, visible, enabled, event, follow| {
            send_session_input_with(&state, label, &id, event, follow, move || {
                Some(ForegroundHandles {
                    viewer: 1,
                    foreground: fg,
                    root,
                    root_owner: owner,
                    visible,
                    enabled,
                })
            })
        };
        // Foreign foreground, hidden, or modal-disabled viewer must reject motion and never activate.
        assert_eq!(send(4, 4, 5, true, true, motion.clone(), None), Ok(false));
        assert_eq!(send(1, 1, 1, false, true, motion.clone(), None), Ok(false));
        assert_eq!(send(1, 1, 1, true, false, motion.clone(), None), Ok(false));
        // ReleaseAllKeys with an attached follow must NOT bypass the focus gate.
        assert_eq!(
            send(
                4,
                4,
                5,
                true,
                true,
                InputEvent::ReleaseAllKeys,
                Some(press.clone())
            ),
            Ok(false)
        );
        // Standalone ReleaseAllKeys passes unfocused (no owned input yet -> Ok(false))
        // and must NOT steal active_viewer.
        assert_eq!(
            send(4, 4, 5, true, true, InputEvent::ReleaseAllKeys, None),
            Ok(false)
        );
        assert_eq!(state.lock().unwrap().active_viewer, None);
        assert!(queue.take().is_none());

        // Exact HWND, child (GA_ROOT), and owned popup (GA_ROOTOWNER) pass and self-heal active_viewer.
        for (fg, root, owner) in [(1, 0, 0), (2, 1, 0), (3, 3, 1)] {
            assert_eq!(
                send(fg, root, owner, true, true, motion.clone(), None),
                Ok(true)
            );
            assert_eq!(
                state.lock().unwrap().active_viewer.as_deref(),
                Some(id.as_str())
            );
            assert!(queue.take() == Some(motion.clone()));
            state.lock().unwrap().active_viewer = Some("other".into());
            assert_eq!(
                send(4, 4, 5, true, true, InputEvent::ReleaseAllKeys, None),
                Ok(true)
            );
            assert_eq!(
                state.lock().unwrap().active_viewer.as_deref(),
                Some("other")
            );
            assert!(matches!(
                rx.try_recv(),
                Ok(WireMessage::Input(InputEvent::ReleaseAllKeys))
            ));
        }
        // Focus lost between pre-lock check and AppState::lock() must hard-fail
        // without sending input or changing active_viewer.
        state.lock().unwrap().active_viewer = Some("other".into());
        let mut calls = 0usize;
        let dropped = send_session_input_with(&state, label, &id, motion.clone(), None, || {
            calls += 1;
            Some(ForegroundHandles {
                viewer: 1,
                foreground: if calls == 1 { 1 } else { 4 },
                root: if calls == 1 { 1 } else { 4 },
                root_owner: if calls == 1 { 1 } else { 5 },
                visible: true,
                enabled: true,
            })
        });
        assert_eq!(dropped, Ok(false));
        assert_eq!(calls, 2);
        assert_eq!(
            state.lock().unwrap().active_viewer.as_deref(),
            Some("other")
        );
        assert!(queue.take().is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn failed_session_emit_is_diagnosed() {
        let mut session = transport::test_session().info;
        session.reconnect_reason = Some("private-ticket".into());
        let windows = WindowMonitors::from([("viewer-test".into(), vec![7, 8])]);
        for (failed, expected) in [
            ("main", "tailnet://session-state main connected"),
            (
                "viewer-test",
                "tailnet://session-state viewer-test connected",
            ),
        ] {
            let mut sent = Vec::new();
            let mut diagnostics = Vec::new();
            emit_session_state_with(
                &session,
                &windows,
                |target, event, info| {
                    assert_eq!(event, "tailnet://session-state");
                    sent.push(target.to_owned());
                    if target == "viewer-test" {
                        assert_eq!(info.active_monitor_id, 7);
                        assert_eq!(info.window_monitors, [7, 8]);
                    }
                    if target == failed {
                        return Err("private-pin private-token");
                    }
                    Ok(())
                },
                |event, target, state| diagnostics.push(format!("{event} {target} {state}")),
            );
            assert_eq!(sent, ["main", "viewer-test"]);
            assert_eq!(diagnostics, [expected]);
        }
    }

    #[test]
    fn stale_launcher_save_preserves_toolbar_click_only_and_allow_uac_control() {
        let state = AppState::default();
        let mut inner = state.lock().unwrap();
        for enabled in [true, false] {
            let stale = inner.prefs.clone();
            inner.prefs.toolbar_click_only = enabled;
            inner.prefs.monitor_bar_collapsed = enabled;
            inner.prefs.allow_uac_control = !enabled;
            inner.prefs.allow_host_curtain = !enabled;
            inner.prefs.allow_hevc = !enabled;
            inner.prefs.set_peer_hidden("pc".into(), enabled);
            inner.prefs.set_peer_locked("pc-locked".into(), enabled);
            inner.prefs.hidden_toolbar_items = vec![format!("item-{enabled}")];
            inner.prefs.share_clipboard_to_viewer = enabled;
            inner.prefs.allow_remote_vdd_control = enabled;
            inner.prefs.auto_create_vdd_on_headless = !enabled;
            inner.prefs.cleanup_temp_vdd_on_disconnect = !enabled;
            let merged = launcher_preferences(&inner, stale);
            // Nothing of the host comes from a form of the launcher.
            assert!(merged == inner.prefs);
            assert_eq!(
                merged.hidden_toolbar_items,
                inner.prefs.hidden_toolbar_items
            );
            assert_eq!(merged.hidden_peer_ids, inner.prefs.hidden_peer_ids);
            assert_eq!(merged.locked_peer_ids, inner.prefs.locked_peer_ids);
            assert_eq!(merged.toolbar_click_only, enabled);
            assert_eq!(merged.monitor_bar_collapsed, enabled);
            assert_eq!(merged.allow_uac_control, !enabled);
            assert_eq!(merged.allow_host_curtain, !enabled);
            assert_eq!(merged.allow_hevc, !enabled);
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

    #[test]
    fn the_tombstone_names_the_account_in_plain_label_characters() {
        assert_eq!(actor_label(Some("Jane.Doe-1")), "Jane.Doe-1");
        assert_eq!(actor_label(Some("홍 길동\r\n<b>")), "홍길동b");
        assert_eq!(actor_label(Some(&"a".repeat(80))), "a".repeat(32));
        for missing in [None, Some(""), Some(" \t\\/")] {
            assert_eq!(actor_label(missing), "local-user");
        }
    }

    #[test]
    fn a_summary_without_entries_says_so_in_the_preview_and_in_the_file() {
        let summary = |text: &str| DiagSummary {
            bytes_used: 0,
            bytes_cap: 100,
            entries: vec![],
            export_text: text.into(),
        };
        for lang in [Lang::Ko, Lang::En, Lang::Zh, Lang::Ja] {
            assert!(with_export_text(summary(""), lang).export_text.len() > 10);
        }
        assert_eq!(
            with_export_text(summary("gpu: ok"), Lang::En).export_text,
            "gpu: ok"
        );
    }

    #[test]
    fn v13_replies_use_the_frozen_shapes() {
        let setup = TotpSetupDto {
            secret_base32: "JBSWY3DPEHPK3PXP".into(),
            otpauth_uri: "otpauth://totp/TailnetDesk:PC".into(),
            qr_svg: "<svg/>".into(),
        };
        assert_eq!(
            serde_json::to_value(&setup).unwrap(),
            serde_json::json!({
                "secretBase32": "JBSWY3DPEHPK3PXP",
                "otpauthUri": "otpauth://totp/TailnetDesk:PC",
                "qrSvg": "<svg/>"
            })
        );

        let summary = OneTimeCodeSummary {
            id: "0".repeat(32),
            hint: "AB".into(),
            view_only: true,
            created_at_unix: 1,
            expires_at_unix: 1801,
        };
        let issued = IssuedCodeDto(OneTimeCodeIssued {
            summary: summary.clone(),
            code: "ABCD2345".into(),
        });
        let shown = serde_json::to_value(&issued).unwrap();
        assert_eq!(shown["code"], "ABCD2345");
        assert_eq!(shown["summary"]["viewOnly"], true);
        assert_eq!(shown["summary"]["expiresAtUnix"], 1801);
        assert_eq!(
            serde_json::to_value(OneTimeCodesDto {
                codes: vec![summary]
            })
            .unwrap()["codes"][0]["hint"],
            "AB"
        );
        assert_eq!(
            serde_json::to_value(SecurityLogDto { entries: vec![] }).unwrap(),
            serde_json::json!({ "entries": [] })
        );
        // The frozen mode names, as the launcher sends them.
        for (name, mode) in [
            ("pinOnly", UnattendedAuthMode::PinOnly),
            ("totpOnly", UnattendedAuthMode::TotpOnly),
            ("pinAndTotp", UnattendedAuthMode::PinAndTotp),
        ] {
            assert_eq!(
                serde_json::from_value::<UnattendedAuthMode>(serde_json::json!(name)).unwrap(),
                mode
            );
        }
    }

    #[test]
    fn an_older_form_of_the_launcher_does_not_bring_an_old_loupe_back() {
        let state = AppState::default();
        let mut inner = state.lock().unwrap();
        let form = inner.window_preferences("main");
        let loupe = |p: &UiPreferencesDto| {
            let (shape, size) = (p.loupe_shape.clone(), p.loupe_size.clone());
            (shape, size, p.loupe_zoom)
        };
        let is = |shape: &str, size: &str, zoom| (shape.to_owned(), size.to_owned(), zoom);
        assert_eq!(loupe(&form), is("square", "md", 2.0));
        // Two changes in a viewer, which the launcher has not heard of yet.
        for zoom in [3.0, 4.0] {
            let mut typed = inner.prefs.clone();
            typed.loupe_shape = "circle".into();
            typed.loupe_zoom = zoom;
            let mut saved = inner.prefs.clone();
            take_magnifier(&mut saved, typed);
            inner.commit_preferences(&saved);
        }
        // As the page sends it.
        let send = |inner: &mut Inner, form: &UiPreferencesDto| {
            let form = serde_json::to_value(form).unwrap();
            let next = launcher_preferences(inner, serde_json::from_value(form).unwrap());
            inner.commit_preferences(&next)
        };
        let mut dark = form.clone();
        dark.theme = "dark".into();
        let answer = send(&mut inner, &dark);
        assert_eq!(answer.theme, "dark");
        assert_eq!(loupe(&answer), is("circle", "md", 4.0));
        // What the user changes in such a form counts, also a value that a viewer had for a
        // moment. The rest stays.
        let mut edited = form;
        edited.loupe_zoom = 3.0;
        let answer = send(&mut inner, &edited);
        assert_eq!(loupe(&answer), is("circle", "md", 3.0));
        // With a form that is up to date every value counts, also the ones from before.
        let mut back = answer;
        back.loupe_shape = "square".into();
        back.loupe_zoom = 2.0;
        assert_eq!(loupe(&send(&mut inner, &back)), is("square", "md", 2.0));
    }

    #[test]
    fn as_many_changes_in_a_viewer_as_are_remembered_keep_the_newer_loupe() {
        let state = AppState::default();
        let mut inner = state.lock().unwrap();
        let form = inner.window_preferences("main");
        for change in 1..=LOUPE_HISTORY {
            let mut saved = inner.prefs.clone();
            saved.loupe_zoom = [1.5, 3.0][change % 2];
            inner.commit_preferences(&saved);
        }
        let now = inner.prefs.loupe_zoom;
        assert_ne!(form.loupe_zoom, now);
        assert_eq!(launcher_preferences(&inner, form).loupe_zoom, now);
    }

    #[test]
    fn a_choice_counts_after_more_changes_in_a_viewer_than_are_remembered() {
        let state = AppState::default();
        let mut inner = state.lock().unwrap();
        let mut form = inner.window_preferences("main");
        let zoom = |change: usize| [1.5, 3.0, 4.0][change % 3];
        let changes = LOUPE_HISTORY + 44;
        for change in 1..=changes {
            let mut saved = inner.prefs.clone();
            saved.loupe_zoom = zoom(change);
            inner.commit_preferences(&saved);
        }
        assert_eq!(inner.loupe_before.len(), LOUPE_HISTORY + 1);
        // The user chooses the value from before the oldest change that is remembered.
        let chosen = zoom(changes - LOUPE_HISTORY - 1);
        assert!(chosen == inner.loupe_before.last().unwrap().3 && chosen != inner.prefs.loupe_zoom);
        form.loupe_zoom = chosen;
        assert_eq!(launcher_preferences(&inner, form).loupe_zoom, chosen);
    }

    #[test]
    fn a_viewer_window_does_not_bring_back_the_loupe_from_before_another_window() {
        let state = AppState::default();
        let mut session = crate::transport::test_session();
        for window in ["viewer-1", "viewer-2"] {
            session.window_monitors.insert(window.into(), vec![0]);
        }
        let mut inner = state.lock().unwrap();
        let id = session.info.session_id.clone();
        inner.viewers.insert(id, session);
        // Both windows show the same settings. Then each of them changes another one.
        let [mut first, mut second] = ["viewer-1", "viewer-2"].map(|w| inner.window_preferences(w));
        assert!(first.loupe_zoom != 4.0 && first.loupe_size != "lg");
        first.loupe_zoom = 4.0;
        second.loupe_size = "lg".into();
        for (window, form) in [("viewer-1", first), ("viewer-2", second)] {
            // As the page sends it.
            let form = serde_json::to_value(form).unwrap();
            let form = serde_json::from_value(form).unwrap();
            let saved = viewer_loupe(&inner, window, form).unwrap();
            inner.commit_preferences(&saved);
        }
        assert_eq!(inner.prefs.loupe_zoom, 4.0);
        assert_eq!(inner.prefs.loupe_size, "lg");
        // A window that knows the newest settings can go back to an older value.
        let mut back = inner.window_preferences("viewer-2");
        back.loupe_zoom = 2.0;
        let saved = viewer_loupe(&inner, "viewer-2", back).unwrap();
        assert_eq!(saved.loupe_zoom, 2.0);
        assert_eq!(saved.loupe_size, "lg");
    }

    #[test]
    fn a_viewer_window_saves_its_loupe_and_nothing_else() {
        let state = AppState::default();
        let mut session = crate::transport::test_session();
        session.window_monitors.insert("viewer-1".into(), vec![0]);
        let mut inner = state.lock().unwrap();
        let id = session.info.session_id.clone();
        inner.viewers.insert(id, session);
        // The viewer has the settings from when it was opened.
        let mut typed = inner.window_preferences("viewer-1");
        typed.loupe_shape = "circle".into();
        typed.loupe_size = "lg".into();
        typed.loupe_zoom = 4.0;
        // The launcher saves something else while the viewer's request is on its way.
        let mut launcher = inner.window_preferences("main");
        launcher.theme = "dark".into();
        launcher.launcher_filter.tier = "trusted".into();
        launcher.clipboard_auto_sync = !launcher.clipboard_auto_sync;
        let next = launcher_preferences(&inner, launcher);
        inner.commit_preferences(&next);
        let before = inner.prefs.clone();
        assert_eq!(before.theme, "dark");
        // Everything else in a viewer's payload is stale or hostile.
        typed.allow_uac_control = !typed.allow_uac_control;
        typed.toolbar_click_only = !typed.toolbar_click_only;
        typed.monitor_bar_collapsed = !typed.monitor_bar_collapsed;
        typed.file_receive_dir = Some("C:\\elsewhere".into());

        // A window that shows no session cannot save anything.
        assert!(viewer_loupe(&inner, "viewer-9", typed.clone()).is_err());
        let saved = viewer_loupe(&inner, "viewer-1", typed).unwrap();
        inner.commit_preferences(&saved);
        let expected = UiPreferencesDto {
            loupe_shape: "circle".into(),
            loupe_size: "lg".into(),
            loupe_zoom: 4.0,
            revision: before.revision + 1,
            ..before
        };
        assert_eq!(
            serde_json::to_value(&inner.prefs).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
    }
}
