//! Display management is opt-in. Driver installation never crosses the network.
use crate::{state::*, transport::blocking};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tailnet_desk_capture::{probe_display_inventory, vdd_control, VirtualDisplayStatus};
use tailnet_desk_protocol::{DesktopKind, WireMessage, EXT_VIRTUAL_DISPLAY};
use tailnet_desk_service::query_active_input_desktop;
use tauri::{AppHandle, Manager, WebviewWindow};
use tokio::sync::{mpsc::Sender, oneshot};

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
        && !s.desktop_held.get()
        && s.info.state == "connected"
        && s.info.active_desktop == DesktopKind::Default
        && s.info.capabilities.iter().any(|e| e == EXT_VIRTUAL_DISPLAY)
        && request.is_none_or(|r| allow && r.epoch == s.display_epoch && r.change.allowed(s))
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
