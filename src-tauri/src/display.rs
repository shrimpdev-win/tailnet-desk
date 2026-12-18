//! Display management is opt-in. Driver installation never crosses the network.
use crate::{state::*, transport::blocking};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tailnet_desk_capture::{probe_display_inventory, vdd_control, VirtualDisplayStatus};
use tailnet_desk_protocol::{
    DesktopKind, DisplayModeOption, WireMessage, EXT_DISPLAY_MODE, EXT_HOST_CURTAIN,
    EXT_VIRTUAL_DISPLAY,
};
use tailnet_desk_service::query_active_input_desktop;
use tauri::{AppHandle, Manager, WebviewWindow};
use tokio::sync::{mpsc::Sender, oneshot};

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayModesDto {
    pub session_id: String,
    pub request_id: String,
    pub monitor_id: u32,
    pub current: Option<DisplayModeOption>,
    pub original: Option<DisplayModeOption>,
    pub modes: Vec<DisplayModeOption>,
    pub ok: bool,
    pub code: Option<String>,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayModeResultDto {
    pub session_id: String,
    pub request_id: String,
    pub monitor_id: u32,
    pub ok: bool,
    pub pending_confirm: bool,
    pub confirm_secs: u16,
    pub reverted: bool,
    pub has_original: bool,
    pub current: Option<DisplayModeOption>,
    pub code: Option<String>,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostCurtainStateDto {
    pub session_id: String,
    pub active: bool,
    pub allowed: bool,
    pub reason: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Expected {
    List(u32),
    Mode(u32),
    Confirm(u32),
    Revert(u32),
    Curtain,
}

impl Expected {
    fn reply_kind(self) -> Self {
        match self {
            Self::Confirm(mid) | Self::Revert(mid) => Self::Mode(mid),
            other => other,
        }
    }
}

pub(crate) enum Reply {
    List(DisplayModesDto),
    Mode(DisplayModeResultDto),
    Curtain(HostCurtainStateDto),
}
pub(crate) type Pending = std::collections::HashMap<String, (Expected, oneshot::Sender<Reply>)>;

pub(crate) fn resolve(s: &mut Session, key: &str, expected: Expected, reply: Reply) {
    if s.display_requests
        .get(key)
        .is_some_and(|(kind, _)| *kind == expected)
    {
        if let Some((_, tx)) = s.display_requests.remove(key) {
            let _ = tx.send(reply);
        }
    }
}

fn authorize(inner: &Inner, label: &str, id: &str, expected: Expected) -> R<()> {
    let owned = inner.check_viewer(label, id)?;
    let s = inner.viewer(id)?;
    let feature = match expected {
        Expected::Curtain => EXT_HOST_CURTAIN,
        Expected::List(mid)
        | Expected::Mode(mid)
        | Expected::Confirm(mid)
        | Expected::Revert(mid) => {
            if !owned.contains(&mid) {
                return Err("Wrong monitor owner".into());
            }
            s.validate_ids(&[mid])?;
            EXT_DISPLAY_MODE
        }
    };
    if s.info.state != "connected" || !s.info.capabilities.iter().any(|c| c == feature) {
        return Err("Feature unavailable".into());
    }
    let family = match expected {
        Expected::Curtain => "curtain",
        _ => "display",
    };
    if s.info.privacy_paused {
        return Err("[td:privacy.paused] Host paused screen sharing".into());
    }
    let resolving = matches!(expected, Expected::Confirm(_) | Expected::Revert(_));
    if s.info.active_desktop != DesktopKind::Default || (s.desktop_held.get() && !resolving) {
        return Err(format!("[td:{family}.secureDesktop] Secure desktop active"));
    }
    if s.info.view_only && !matches!(expected, Expected::List(_)) {
        return Err(format!("[td:{family}.viewOnly] Session is view-only"));
    }
    Ok(())
}

async fn remote(
    window: &WebviewWindow,
    id: &str,
    key: String,
    expected: Expected,
    message: WireMessage,
) -> R<Reply> {
    let state = window.state::<AppState>();
    let (tx, rx) = oneshot::channel();
    {
        let mut inner = state.lock()?;
        authorize(&inner, window.label(), id, expected)?;
        // Reject malformed IDs and dimensions before they can break the TLS writer.
        tailnet_desk_protocol::encode_wire_message(&message)
            .map_err(|_| "Invalid display command")?;
        let s = inner.session(id)?;
        s.display_requests.retain(|_, (_, tx)| !tx.is_closed());
        if s.display_requests.len() >= 8 || s.display_requests.contains_key(&key) {
            return Err("Display request busy".into());
        }
        s.send(message)?;
        s.display_requests.insert(key, (expected.reply_kind(), tx));
    }
    tokio::time::timeout(Duration::from_secs(10), rx)
        .await
        .map_err(|_| "Display request timed out")?
        .map_err(|_| "Display request interrupted".into())
}

fn new_request() -> String {
    format!("{:032x}", rand::random::<u128>())
}

#[tauri::command]
pub async fn list_remote_display_modes(
    window: WebviewWindow,
    session_id: String,
    monitor_id: u32,
) -> R<DisplayModesDto> {
    let request_id = new_request();
    let message = WireMessage::ListDisplayModes {
        request_id: request_id.clone(),
        monitor_id,
    };
    match remote(
        &window,
        &session_id,
        request_id,
        Expected::List(monitor_id),
        message,
    )
    .await?
    {
        Reply::List(result) => Ok(result),
        _ => Err("Unexpected display response".into()),
    }
}

#[tauri::command]
pub async fn set_remote_display_mode(
    window: WebviewWindow,
    session_id: String,
    monitor_id: u32,
    width: u32,
    height: u32,
    refresh_hz: u32,
) -> R<DisplayModeResultDto> {
    let request_id = new_request();
    let message = WireMessage::SetDisplayMode {
        request_id: request_id.clone(),
        monitor_id,
        width,
        height,
        refresh_hz,
    };
    match remote(
        &window,
        &session_id,
        request_id,
        Expected::Mode(monitor_id),
        message,
    )
    .await?
    {
        Reply::Mode(result) => Ok(result),
        _ => Err("Unexpected display response".into()),
    }
}

#[tauri::command]
pub async fn confirm_remote_display_mode(
    window: WebviewWindow,
    session_id: String,
    monitor_id: u32,
    request_id: String,
) -> R<DisplayModeResultDto> {
    let message = WireMessage::ConfirmDisplayMode {
        request_id: request_id.clone(),
        monitor_id,
    };
    match remote(
        &window,
        &session_id,
        request_id,
        Expected::Confirm(monitor_id),
        message,
    )
    .await?
    {
        Reply::Mode(result) => Ok(result),
        _ => Err("Unexpected display response".into()),
    }
}

#[tauri::command]
pub async fn revert_remote_display_mode(
    window: WebviewWindow,
    session_id: String,
    monitor_id: u32,
    request_id: String,
    restore_original: bool,
) -> R<DisplayModeResultDto> {
    let message = WireMessage::RevertDisplayMode {
        request_id: request_id.clone(),
        monitor_id,
        restore_original,
    };
    match remote(
        &window,
        &session_id,
        request_id,
        Expected::Revert(monitor_id),
        message,
    )
    .await?
    {
        Reply::Mode(result) => Ok(result),
        _ => Err("Unexpected display response".into()),
    }
}

#[tauri::command]
pub async fn set_remote_host_curtain(
    window: WebviewWindow,
    session_id: String,
    enabled: bool,
) -> R<HostCurtainStateDto> {
    let request_id = new_request();
    let message = WireMessage::SetHostCurtain {
        request_id: request_id.clone(),
        enabled,
    };
    match remote(&window, &session_id, request_id, Expected::Curtain, message).await? {
        Reply::Curtain(result) => Ok(result),
        _ => Err("Unexpected display response".into()),
    }
}

fn interactive() -> bool {
    query_active_input_desktop().ok() == Some(DesktopKind::Default)
}

#[tauri::command]
pub async fn install_virtual_display(window: WebviewWindow) -> R<VirtualDisplayStatus> {
    if window.label() != "main" {
        return Err("Launcher required".into());
    }
    blocking(|| {
        if !interactive() {
            return Err("Interactive desktop unavailable".into());
        }
        vdd_control::install_mtt_vdd().map_err(|e| e.to_string())
    })
    .await
}

#[derive(Clone, Copy)]
pub(crate) enum Change {
    Add(u32, u32, u32),
    Remove(u32),
}

impl Change {
    fn allowed(self, s: &Session) -> bool {
        if (s.desktop_held.get() && s.info.display_state != "waitingDisplay")
            || s.info.privacy_paused
            || s.info.view_only
            || s.info.active_desktop != DesktopKind::Default
            || s.info.state != "connected"
            || !s.info.capabilities.iter().any(|e| e == EXT_VIRTUAL_DISPLAY)
        {
            return false;
        }
        match self {
            Self::Add(w, h, r) => {
                s.info.can_add_virtual_display
                    && (640..=7680).contains(&w)
                    && (480..=4320).contains(&h)
                    && (24..=240).contains(&r)
            }
            Self::Remove(id) => {
                s.info.can_remove_virtual_display && s.info.managed_virtual_ids.contains(&id)
            }
        }
    }
    fn message(self, request_id: String, expected_epoch: u64) -> WireMessage {
        match self {
            Self::Add(width, height, refresh_hz) => WireMessage::AddVirtualMonitor {
                request_id,
                expected_epoch,
                width,
                height,
                refresh_hz,
            },
            Self::Remove(monitor_id) => WireMessage::RemoveVirtualMonitor {
                request_id,
                expected_epoch,
                monitor_id,
            },
        }
    }
    fn apply(self) -> R<Option<u32>> {
        if !interactive() {
            return Err("Interactive desktop unavailable".into());
        }
        match self {
            Self::Add(w, h, r) => vdd_control::add_virtual_monitor(w, h, r).map(|m| Some(m.id)),
            Self::Remove(mid) => vdd_control::remove_virtual_monitor(mid).map(|()| None),
        }
        .map_err(|e| e.to_string())
    }
}

// Only these codes leave the host. Never forward backend or peer error text.
pub(crate) fn classify_vdd_error(error: &str) -> &'static str {
    let lower = error.to_ascii_lowercase();
    let has = |patterns: &[&str]| patterns.iter().any(|pattern| lower.contains(pattern));
    if has(&["not installed", "notinstalled"]) {
        "notInstalled"
    } else if has(&["timed out", "timeout"]) {
        "timeout"
    } else if has(&["restart", "reboot"]) {
        "restartRequired"
    } else if has(&[
        "four-display",
        "limit reached",
        "no free",
        "nofreeslot",
        "no unused",
        "no inactive",
        "no available inactive",
    ]) {
        "noFreeSlot"
    } else if has(&["policy", "disabled"]) {
        "policyDisabled"
    } else if has(&[
        "primary",
        "only display",
        "only active display",
        "only monitor",
    ]) {
        "primaryMonitor"
    } else if has(&["in progress", "busy"]) {
        "busy"
    } else if has(&["enumerat", "configuration query", "configuration size"]) {
        "enumerationError"
    } else {
        "displayUnavailable"
    }
}

fn vdd_error(code: &str) -> String {
    let message = match code {
        "notInstalled" => "Virtual display driver is not installed",
        "policyDisabled" => "Remote display changes are disabled",
        "noFreeSlot" => "No free virtual display slot",
        "restartRequired" => "Virtual display driver requires a restart",
        "enumerationError" => "Unable to enumerate displays",
        "timeout" => "Virtual display request timed out",
        "primaryMonitor" => "Cannot remove the primary monitor",
        "busy" => "Display change in progress",
        _ => return "[td:vdd.unavailable] Display change unavailable".into(),
    };
    format!("[td:vdd.{code}] {message}")
}

async fn change(
    app: AppHandle,
    window: WebviewWindow,
    id: Option<String>,
    change: Change,
) -> R<bool> {
    let Some(id) = id else {
        if window.label() != "main" {
            return Err(vdd_error("policyDisabled"));
        }
        return blocking(move || change.apply().map(|_| true))
            .await
            .map_err(|e| vdd_error(classify_vdd_error(&e)));
    };
    let state = app.state::<AppState>();
    let request = format!("{:032x}", rand::random::<u128>());
    let (tx, rx) = oneshot::channel();
    {
        let mut inner = state.lock().map_err(|_| vdd_error("unavailable"))?;
        inner
            .check_viewer(window.label(), &id)
            .map_err(|_| vdd_error("policyDisabled"))?;
        let session = inner.session(&id).map_err(|_| vdd_error("unavailable"))?;
        if session.vdd_request.is_some() {
            return Err(vdd_error("busy"));
        }
        if !change.allowed(session) {
            let code = if session.info.view_only {
                "policyDisabled"
            } else {
                session
                    .info
                    .vdd_unavailable_reason
                    .as_deref()
                    .unwrap_or("displayUnavailable")
            };
            return Err(vdd_error(code));
        }
        session
            .send(change.message(request.clone(), session.display_epoch))
            .map_err(|_| vdd_error("unavailable"))?;
        session.vdd_request = Some((request.clone(), tx));
    }
    let result = wait_for_vdd(rx).await;
    if let Ok(s) = state
        .lock()
        .map_err(|_| vdd_error("unavailable"))?
        .session(&id)
    {
        s.vdd_request.take_if(|(key, _)| key == &request);
    }
    result
}

async fn wait_for_vdd(rx: oneshot::Receiver<R<Option<u32>>>) -> R<bool> {
    match tokio::time::timeout(Duration::from_secs(18), rx).await {
        Ok(Ok(Ok(_))) => Ok(true),
        Ok(Ok(Err(code))) => Err(vdd_error(&code)),
        Err(_) => Err(vdd_error("timeout")),
        Ok(Err(_)) => Err("[td:vdd.unavailable] Session ended during display change".into()),
    }
}

#[tauri::command]
pub async fn add_virtual_monitor(
    app: AppHandle,
    window: WebviewWindow,
    session_id: Option<String>,
    width: u32,
    height: u32,
    refresh_hz: u32,
) -> R<bool> {
    change(
        app,
        window,
        session_id,
        Change::Add(width, height, refresh_hz),
    )
    .await
}

#[tauri::command]
pub async fn remove_virtual_monitor(
    app: AppHandle,
    window: WebviewWindow,
    session_id: Option<String>,
    monitor_id: u32,
) -> R<bool> {
    change(app, window, session_id, Change::Remove(monitor_id)).await
}

// Shared across a ticketed reconnect. Never remove an output we didn't create.
#[derive(Default)]
pub(crate) struct Temporary(Mutex<Vec<u32>>);
impl Drop for Temporary {
    fn drop(&mut self) {
        let Ok(ids) = self.0.get_mut() else { return };
        if ids.is_empty() {
            return;
        }
        let ids = std::mem::take(ids);
        let _ = std::thread::Builder::new()
            .name("display-cleanup".into())
            .spawn(move || {
                for id in ids.into_iter().rev() {
                    if interactive() && probe_display_inventory().managed_monitor_ids.contains(&id)
                    {
                        let _ = vdd_control::remove_virtual_monitor(id);
                    }
                }
            });
    }
}

pub(crate) struct Request {
    pub generation: u64,
    pub request_id: String,
    pub epoch: u64,
    pub change: Change,
}

// Check both periodic polling and explicit operations at worker execution time.
// A queued request cannot acquire permission by crossing a layout or ACK boundary.
pub(crate) fn eligible(
    s: &Session,
    origin: &Sender<WireMessage>,
    allow: bool,
    request: Option<&Request>,
) -> bool {
    // Session IDs and display epochs may repeat on resume. Channel identity cannot.
    !origin.is_closed()
        && s.sender.as_ref().is_some_and(|tx| tx.same_channel(origin))
        && !s.info.privacy_paused
        && !s.desktop_held.get()
        && s.info.state == "connected"
        && s.info.active_desktop == DesktopKind::Default
        && s.info.capabilities.iter().any(|e| e == EXT_VIRTUAL_DISPLAY)
        && request.is_none_or(|r| {
            allow
                && s.host_display.permits(r.generation)
                && r.epoch == s.display_epoch
                && r.change.allowed(s)
        })
}

pub(crate) fn can_probe(
    state: &AppState,
    id: &str,
    origin: &Sender<WireMessage>,
    request: Option<&Request>,
) -> bool {
    state.lock().is_ok_and(|inner| {
        inner.host.is_some()
            && inner.incoming.as_ref().is_some_and(|s| {
                s.info.session_id == id
                    && eligible(s, origin, inner.prefs.allow_remote_vdd_control, request)
            })
    }) && interactive()
}

pub(crate) fn perform(
    state: &AppState,
    id: &str,
    origin: &Sender<WireMessage>,
    request: Option<&Request>,
) -> R<Option<u32>> {
    let (op, cleanup, owner) = {
        let inner = state.lock()?;
        let prefs = &inner.prefs;
        let cleanup = prefs.cleanup_temp_vdd_on_disconnect;
        if request.is_some() && !prefs.allow_remote_vdd_control {
            return Err("policyDisabled".into());
        }
        let s = inner
            .incoming
            .as_ref()
            .filter(|s| {
                inner.host.is_some()
                    && s.info.session_id == id
                    && eligible(s, origin, prefs.allow_remote_vdd_control, request)
            })
            .ok_or("Display change unavailable")?;
        let op = match request {
            Some(r) => r.change,
            None if prefs.auto_create_vdd_on_headless && s.info.monitors.is_empty() => {
                Change::Add(1920, 1080, 60)
            }
            _ => return Err("Display change unavailable".into()),
        };
        (op, cleanup, Arc::clone(&s.temporary))
    };
    let added = op.apply()?;
    if cleanup {
        if let Some(mid) = added {
            owner
                .0
                .lock()
                .map_err(|_| "Display ownership unavailable")?
                .push(mid);
        }
    }
    Ok(added)
}

#[cfg(test)]
#[test]
fn vdd_codes_are_allowlisted() {
    for (error, code) in [
        ("MttVDD is not installed", "notInstalled"),
        ("MttVDD four-display limit reached", "noFreeSlot"),
        (
            "no available inactive MttVDD path or driver pipe",
            "noFreeSlot",
        ),
        (
            "MttVDD requires restart or device repair",
            "restartRequired",
        ),
        ("timed out waiting for virtual display", "timeout"),
        ("virtual display change in progress", "busy"),
        ("cannot remove the only active display", "primaryMonitor"),
        ("display configuration query failed", "enumerationError"),
        ("policyDisabled", "policyDisabled"),
    ] {
        assert_eq!(classify_vdd_error(error), code);
        assert!(vdd_error(code).starts_with(&format!("[td:vdd.{code}]")));
    }
    assert_eq!(classify_vdd_error("private"), "displayUnavailable");
    assert_eq!(
        vdd_error("private"),
        "[td:vdd.unavailable] Display change unavailable"
    );
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn only_confirmed_display_changes_succeed() {
    let (tx, rx) = oneshot::channel();
    tx.send(Ok(None)).unwrap();
    assert!(wait_for_vdd(rx).await.unwrap());
    let (tx, rx) = oneshot::channel();
    tx.send(Err("noFreeSlot".into())).unwrap();
    assert_eq!(wait_for_vdd(rx).await.unwrap_err(), vdd_error("noFreeSlot"));
    let (tx, rx) = oneshot::channel();
    drop(tx);
    assert!(wait_for_vdd(rx)
        .await
        .unwrap_err()
        .starts_with("[td:vdd.unavailable]"));
    let (_tx, rx) = oneshot::channel();
    let now = tokio::time::Instant::now();
    assert_eq!(wait_for_vdd(rx).await.unwrap_err(), vdd_error("timeout"));
    assert_eq!(now.elapsed(), Duration::from_secs(18));
}

#[test]
fn viewer_requests_require_owner_capability_and_live_desktop() {
    let state = AppState::default();
    let mut inner = state.lock().unwrap();
    let mut s = crate::transport::test_session();
    s.window_monitors.insert("owner".into(), vec![0]);
    inner.viewers.insert("viewer".into(), s);
    let check = |inner: &Inner, label, kind| authorize(inner, label, "viewer", kind).is_ok();
    assert!(!check(&inner, "owner", Expected::Mode(0)));
    inner
        .session("viewer")
        .unwrap()
        .info
        .capabilities
        .extend(crate::transport::extra_extensions());
    for kind in [
        Expected::Mode(0),
        Expected::Confirm(0),
        Expected::Revert(0),
        Expected::List(0),
        Expected::Curtain,
    ] {
        assert!(check(&inner, "owner", kind));
        assert!(!check(&inner, "main", kind));
        assert!(!check(&inner, "other", kind));
    }
    assert!(!check(&inner, "owner", Expected::Mode(1)));
    inner.session("viewer").unwrap().info.view_only = true;
    assert_eq!(
        authorize(&inner, "owner", "viewer", Expected::Mode(0)),
        Err("[td:display.viewOnly] Session is view-only".into())
    );
    assert_eq!(
        authorize(&inner, "owner", "viewer", Expected::Curtain),
        Err("[td:curtain.viewOnly] Session is view-only".into())
    );
    inner.session("viewer").unwrap().info.view_only = false;
    inner.session("viewer").unwrap().desktop_held.set(true);
    assert!(!check(&inner, "owner", Expected::List(0)));
    for kind in [Expected::Confirm(0), Expected::Revert(0)] {
        assert!(check(&inner, "owner", kind));
        assert!(kind.reply_kind() == Expected::Mode(0));
        for desktop in [
            DesktopKind::Winlogon,
            DesktopKind::ScreenSaver,
            DesktopKind::Unknown,
        ] {
            inner.session("viewer").unwrap().info.active_desktop = desktop;
            assert_eq!(
                authorize(&inner, "owner", "viewer", kind),
                Err("[td:display.secureDesktop] Secure desktop active".into())
            );
        }
        let info = &mut inner.session("viewer").unwrap().info;
        info.active_desktop = DesktopKind::Default;
        info.view_only = true;
        assert_eq!(
            authorize(&inner, "owner", "viewer", kind),
            Err("[td:display.viewOnly] Session is view-only".into())
        );
        let info = &mut inner.session("viewer").unwrap().info;
        info.view_only = false;
        info.privacy_paused = true;
        assert_eq!(
            authorize(&inner, "owner", "viewer", kind),
            Err("[td:privacy.paused] Host paused screen sharing".into())
        );
        inner.session("viewer").unwrap().info.privacy_paused = false;
    }
    assert_eq!(
        authorize(&inner, "owner", "viewer", Expected::Mode(0)),
        Err("[td:display.secureDesktop] Secure desktop active".into())
    );
    assert_eq!(
        authorize(&inner, "owner", "viewer", Expected::Curtain),
        Err("[td:curtain.secureDesktop] Secure desktop active".into())
    );
    inner.session("viewer").unwrap().desktop_held.set(false);
    inner.session("viewer").unwrap().info.privacy_paused = true;
    assert_eq!(
        authorize(&inner, "owner", "viewer", Expected::List(0)),
        Err("[td:privacy.paused] Host paused screen sharing".into())
    );
    assert_eq!(
        authorize(&inner, "owner", "viewer", Expected::Curtain),
        Err("[td:privacy.paused] Host paused screen sharing".into())
    );
}

#[test]
fn display_replies_require_matching_kind_and_monitor_and_serialize_the_contract() {
    let mut s = crate::transport::test_session();
    let (tx, mut rx) = oneshot::channel();
    s.display_requests
        .insert("op".into(), (Expected::Mode(7), tx));
    let value = DisplayModeResultDto {
        session_id: "viewer".into(),
        request_id: "op".into(),
        monitor_id: 7,
        ok: true,
        pending_confirm: true,
        confirm_secs: 15,
        reverted: false,
        has_original: true,
        current: None,
        code: None,
    };
    for wrong in [Expected::Mode(8), Expected::List(7), Expected::Curtain] {
        resolve(&mut s, "op", wrong, Reply::Mode(value.clone()));
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }
    resolve(&mut s, "op", Expected::Mode(7), Reply::Mode(value));
    let Reply::Mode(result) = rx.try_recv().unwrap() else {
        panic!()
    };
    assert_eq!(
        serde_json::to_value(result).unwrap(),
        serde_json::json!({
            "sessionId":"viewer","requestId":"op","monitorId":7,"ok":true,"pendingConfirm":true,
            "confirmSecs":15,"reverted":false,"hasOriginal":true,"current":null,"code":null
        })
    );
    assert!(s.display_requests.is_empty());
}
