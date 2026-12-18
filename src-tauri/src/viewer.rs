//! Each session serializes subscription changes. Never hold Inner across a
//! webview call or while waiting for the remote capture manager.
pub(crate) mod magnet;

use crate::{
    commands::{finish, session_changed},
    native_theme,
    state::*,
};
use std::time::Duration;
use tailnet_desk_protocol::{ControlCommand, InputEvent, WireMessage};
use tauri::{AppHandle, Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tokio::sync::oneshot;

pub(crate) fn authorize(state: &Inner, label: &str, id: &str) -> R<()> {
    if label == "main" {
        state.viewer(id)?;
        Ok(())
    } else {
        state.check_viewer(label, id).map(|_| ())
    }
}

fn focus(app: &AppHandle, label: &str) -> R<()> {
    let window = app.get_webview_window(label).ok_or("Viewer is closing")?;
    window
        .unminimize()
        .and_then(|()| window.set_focus())
        .map_err(|e| e.to_string())
}

pub(crate) fn destroy(app: &AppHandle, label: &str) {
    if let Some(w) = app.get_webview_window(label) {
        let _ = w.destroy();
    }
}

fn build(app: &AppHandle, id: &str, label: &str) -> R<()> {
    let (ids, theme) = {
        let state = app.state::<AppState>();
        let inner = state.lock()?;
        (
            inner.check_viewer(label, id)?,
            native_theme::preferred(&inner.prefs.theme),
        )
    };
    let mut url = format!("viewer.html?sessionId={id}");
    if let Some(mid) = ids.first() {
        url.push_str(&format!("&monitorId={mid}"));
    }
    // Native drag-drop is enabled by default for WebviewWindowBuilder.
    let mut builder = WebviewWindowBuilder::new(app, label, WebviewUrl::App(url.into()));
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone()).map_err(|e| e.to_string())?;
    }
    let window = builder
        .visible(false)
        .theme(theme)
        .title("TailnetDesk")
        .inner_size(1280.0, 800.0)
        .resizable(true)
        .maximizable(true)
        .build()
        .map_err(|e| e.to_string())?;
    let registered = app
        .state::<AppState>()
        .lock()?
        .check_viewer(window.label(), id);
    if registered.is_err() {
        let _ = window.destroy();
        return Err("Viewer closed during creation".into());
    }
    crate::apply_window_icon(&window);
    magnet::install(&window);
    Ok(())
}

pub(crate) const SUBSCRIPTION_TIMEOUT: &str = "Monitor subscription timed out";

// An ACK has no request ID. Retire the entire connection before the next
// subscription, even if the ACK raced the timeout and already took change.
fn subscription_failed(s: &mut Session, origin: &tokio::sync::mpsc::Sender<WireMessage>) -> bool {
    if s.info.state != "connected" || !s.sender.as_ref().is_some_and(|tx| tx.same_channel(origin)) {
        return false;
    }
    s.change.take();
    !s.request_recovery()
}

async fn subscribe(app: &AppHandle, id: &str, ids: &[u32]) -> R<()> {
    let state = app.state::<AppState>();
    let (rx, origin) = {
        let mut inner = state.lock()?;
        let s = inner.session(id)?;
        if s.info.state != "connected" || s.info.privacy_paused || s.desktop_held.get() {
            return Err("Viewer unavailable".into());
        }
        s.validate_ids(ids)?;
        if s.subscribed == ids {
            return Ok(());
        }
        s.send_input(InputEvent::ReleaseAllKeys)?;
        if !s.multi() {
            s.send(WireMessage::SessionControl(ControlCommand::SelectMonitor {
                monitor_id: ids[0],
            }))?;
            return s.apply_subscription(ids.to_vec());
        }
        let (tx, rx) = oneshot::channel();
        s.send(WireMessage::SessionControl(
            ControlCommand::SetActiveMonitors {
                monitor_ids: ids.to_vec(),
            },
        ))?;
        s.change = Some(tx);
        (rx, s.sender.clone().ok_or("Session unavailable")?)
    };
    match tokio::time::timeout(Duration::from_secs(5), rx).await {
        Ok(Ok(Ok(actual))) if actual == ids => Ok(()),
        Ok(Ok(Err(reason))) => Err(reason),
        _ => {
            let terminate = subscription_failed(state.lock()?.session(id)?, &origin);
            if terminate {
                finish(app, id);
            }
            Err("Monitor subscription lost".into())
        }
    }
}

pub(crate) enum Change {
    Open(Option<Vec<u32>>),
    SetWindow { expected: Vec<u32>, ids: Vec<u32> },
    Transfer(Vec<u32>, MonitorTransfer),
    Switch(u32),
    Replace(Vec<u32>),
}

/// Move ownership atomically. The webview supplies monitor IDs, never a trusted window label.
#[derive(serde::Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum MonitorTransfer {
    Separate { source: u32, replacement: u32 },
    Join { source: u32, anchor: u32 },
    Replace { source: u32, replacement: u32 },
}

fn same_monitors(left: &[u32], right: &[u32]) -> bool {
    left.len() == right.len() && left.iter().all(|id| right.contains(id))
}

struct Plan {
    windows: WindowMonitors,
    focus: Option<String>,
}

// The transport commits an already validated snapshot under Inner's lock.
// Never call a webview or wait for window_gate from the packet reader.
pub(crate) fn reconcile_layout(s: &mut Session, active_ids: &[u32]) -> Vec<String> {
    s.subscribed = active_ids.to_vec();
    s.info.active_monitor_id = active_ids.first().copied().unwrap_or_default();
    let mut windows = s.window_monitors.clone();
    for tiles in windows.values_mut() {
        tiles.retain(|mid| active_ids.contains(mid));
    }
    // Keep a surviving owner, or reuse the oldest window as the waiting shell.
    let Some(anchor) = windows
        .iter()
        .min_by_key(|(label, ids)| (ids.is_empty(), binding(label).map(|(_, n)| n)))
        .map(|(label, _)| label.clone())
    else {
        // An early inventory update must not count as opening a native window.
        s.info.open_monitor_ids.clear();
        return Vec::new();
    };
    let mut closed = Vec::new();
    windows.retain(|label, tiles| {
        if label == &anchor || !tiles.is_empty() {
            true
        } else {
            closed.push(label.clone());
            false
        }
    });
    let missing = active_ids
        .iter()
        .copied()
        .filter(|mid| s.owner(*mid).is_none());
    windows.entry(anchor).or_default().extend(missing);
    s.install_windows(windows, active_ids.to_vec());
    closed
}

fn plan(s: &mut Session, caller: &str, change: Change) -> R<Plan> {
    let mut windows = s.window_monitors.clone();
    if s.info.monitors.is_empty() {
        if !matches!(change, Change::Open(_)) {
            return Err("No monitor available".into());
        }
        let label = match windows.keys().next() {
            Some(existing) => existing.clone(),
            None => s.allocate_window()?,
        };
        windows.insert(label.clone(), Vec::new());
        return Ok(Plan {
            windows,
            focus: Some(label),
        });
    }
    let mut focus = None;
    match change {
        Change::Open(requested) => {
            // An explicit empty list may race the automatic first display.
            // Keep that display when it arrives before this request.
            let default_layout = requested.is_none();
            let requested = requested.filter(|ids| !ids.is_empty());
            let explicit = requested.is_some();
            let ids = requested.unwrap_or_else(|| {
                // On the first open a rejected saved layout may have left a
                // stale subscription. Resolve the primary under the same lock.
                let id = if default_layout && caller == "main" && windows.is_empty() {
                    s.info
                        .monitors
                        .iter()
                        .find(|m| m.is_primary)
                        .unwrap_or(&s.info.monitors[0])
                        .id
                } else {
                    s.info.active_monitor_id
                };
                vec![id]
            });
            s.validate_ids(&ids)?;
            if let Some(owner) = s.owner(ids[0]) {
                let current = &windows[owner];
                if *current == ids || (ids.len() == 1 && (!explicit || owner != caller)) {
                    return Ok(Plan {
                        windows,
                        focus: Some(owner.to_owned()),
                    });
                }
                // Pop one tile out of the caller's split without duplicating its stream.
                if ids.len() == 1 && owner == caller && current.len() > 1 {
                    windows
                        .get_mut(caller)
                        .unwrap()
                        .retain(|mid| *mid != ids[0]);
                }
            }
            let label = if !s.multi() && !windows.is_empty() {
                windows.keys().next().unwrap().clone()
            } else {
                s.allocate_window()?
            };
            windows.insert(label.clone(), ids);
            focus = Some(label);
        }
        Change::SetWindow { expected, ids } => {
            s.validate_ids(&ids)?;
            let current = windows.get_mut(caller).ok_or("Viewer required")?;
            if !same_monitors(current, &expected) {
                return Err("Window set changed".into());
            }
            *current = ids;
        }
        Change::Transfer(expected, transfer) => {
            s.validate_ids(&expected)?;
            let current = windows.get(caller).ok_or("Viewer required")?;
            if !s.multi() || !same_monitors(&expected, current) {
                return Err("Window set changed".into());
            }
            match transfer {
                MonitorTransfer::Separate {
                    source,
                    replacement,
                } => {
                    s.validate_ids(&[source, replacement])?;
                    if current != &[source] || s.owner(replacement).is_some() {
                        return Err("Window set changed".into());
                    }
                    let label = s.allocate_window()?;
                    windows.insert(caller.to_owned(), vec![replacement]);
                    windows.insert(label.clone(), vec![source]);
                    focus = Some(label);
                }
                MonitorTransfer::Replace {
                    source,
                    replacement,
                } => {
                    s.validate_ids(&[source, replacement])?;
                    let owner = s.owner(source).ok_or("Monitor unavailable")?;
                    if s.owner(replacement).is_some() {
                        return Err("Window set changed".into());
                    }
                    let slots = windows.get_mut(owner).ok_or("Viewer is closing")?;
                    let slot = slots
                        .iter_mut()
                        .find(|id| **id == source)
                        .ok_or("Monitor unavailable")?;
                    *slot = replacement;
                    focus = Some(owner.to_owned());
                }
                MonitorTransfer::Join { source, anchor } => {
                    let from = s.owner(source).ok_or("Monitor unavailable")?;
                    let to = s.owner(anchor).ok_or("Monitor unavailable")?;
                    if from == to || (from != caller && to != caller) {
                        return Err("Wrong viewer".into());
                    }
                    let remaining = windows.get_mut(from).ok_or("Viewer is closing")?;
                    remaining.retain(|&mid| mid != source);
                    if remaining.is_empty() {
                        windows.remove(from);
                    }
                    windows.get_mut(to).ok_or("Viewer is closing")?.push(source);
                    focus = Some(to.to_owned());
                }
            }
        }
        Change::Switch(mid) => {
            if let Some(existing) = s.owner(mid) {
                focus = Some(existing.to_owned());
            } else {
                let label = if caller == "main" {
                    s.owner(s.info.active_monitor_id)
                        .ok_or("No active viewer")?
                } else {
                    caller
                };
                *windows.get_mut(label).ok_or("Viewer required")? = vec![mid];
                focus = Some(label.to_owned());
            }
        }
        Change::Replace(ids) => {
            s.validate_ids(&ids)?;
            // Keep matching owners, then reuse other live windows in place. A replacement
            // either grows or shrinks the set, never giving away slots before a build.
            let mut available = windows;
            windows = WindowMonitors::new();
            let mut pending = Vec::new();
            for mid in ids {
                if let Some(label) = s.owner(mid).filter(|key| available.remove(*key).is_some()) {
                    windows.insert(label.to_owned(), vec![mid]);
                } else {
                    pending.push(mid);
                }
            }
            let mut unused: Vec<_> = available.into_keys().collect();
            unused.sort();
            for mid in pending {
                let label = match unused.pop() {
                    Some(label) => label,
                    None => s.allocate_window()?,
                };
                windows.insert(label, vec![mid]);
            }
        }
    }
    Ok(Plan { windows, focus })
}

pub(crate) async fn change(app: &AppHandle, label: &str, id: &str, change: Change) -> R<Vec<u32>> {
    let state = app.state::<AppState>();
    let gate = state.lock()?.viewer(id)?.window_gate.clone();
    let _guard = gate.lock().await;
    let in_place = matches!(change, Change::SetWindow { .. });
    let launcher_open = label == "main" && matches!(change, Change::Open(_));
    let (old, next, ids, initial) = {
        let mut inner = state.lock()?;
        authorize(&inner, label, id)?;
        let s = inner.session(id)?;
        if s.info.state != "connected" {
            return Err("Viewer unavailable".into());
        }
        let old = s.window_monitors.clone();
        let next = plan(s, label, change)?;
        let mut ids = inner.validate_windows(id, &next.windows)?;
        let s = inner.session(id)?;
        // Window ownership and visual order do not change what the host is capturing.
        if same_monitors(&ids, &s.subscribed) {
            ids.clone_from(&s.subscribed);
        }
        // Reserve the first subscribed window in this same transaction. In
        // particular a waiting shell needs no (invalid) empty subscription.
        let initial = old.is_empty() && s.subscribed == ids;
        if initial {
            s.install_windows(next.windows.clone(), ids.clone());
            if inner.active_viewer.is_none() {
                inner.activate_viewer(id);
            }
        }
        (old, next, ids, initial)
    };
    if old != next.windows {
        // No window has been closed on a first launch. A stale saved layout
        // can fail after the ACK, before registration. The launcher retries
        // the default display and disconnects if it cannot open a viewer.
        let first_launch = launcher_open && old.is_empty();
        if !initial {
            subscribe(app, id, &ids).await?;
            // ACKs race native closes, monitor removal and other sessions opening windows.
            let commit = (|| -> R<()> {
                let mut inner = state.lock()?;
                inner.validate_windows(id, &next.windows)?;
                let s = inner.session(id)?;
                if s.window_monitors != old || s.subscribed != ids || s.info.state != "connected" {
                    return Err("Window set changed".into());
                }
                for (owner, monitors) in &old {
                    if next.windows.get(owner) != Some(monitors) {
                        s.release_owner(owner)?;
                    }
                }
                s.install_windows(next.windows.clone(), ids);
                if inner.active_viewer.is_none() {
                    inner.activate_viewer(id);
                }
                Ok(())
            })();
            if let Err(e) = commit {
                if !first_launch {
                    restore(app, id).await;
                }
                return Err(e);
            }
        }
        let added: Vec<_> = next
            .windows
            .keys()
            .filter(|k| !old.contains_key(*k))
            .collect();
        let create = (|| -> R<()> {
            for &key in &added {
                build(app, id, key)?;
            }
            // A preference change can race WebView2 creation. Recheck once
            // for the entire batch while all of its windows are still hidden.
            if !added.is_empty() {
                native_theme::refresh(app).map_err(|e| e.to_string())?;
            }
            for &key in &added {
                app.get_webview_window(key)
                    .ok_or("Viewer closed during creation")?
                    .show()
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        })();
        if let Err(error) = create {
            // Never revive a native window that closed while a WebView was starting.
            let mut live: WindowMonitors = old
                .into_iter()
                .filter(|(key, _)| app.get_webview_window(key).is_some())
                .collect();
            let mut cleanup = next.windows;
            if let Ok(mut inner) = state.lock() {
                if let Ok(s) = inner.viewer(id) {
                    live.retain(|key, ids| {
                        ids.retain(|mid| s.info.monitors.iter().any(|m| m.id == *mid));
                        if let Some(current) = s.window_monitors.get(key) {
                            // The inventory may have changed during native creation.
                            if ids.is_empty() {
                                ids.clone_from(current);
                            }
                            true
                        } else {
                            false
                        }
                    });
                }
                if let Ok(previous) = inner.validate_windows(id, &live) {
                    cleanup.retain(|key, _| !live.contains_key(key));
                    inner.session(id)?.install_windows(live, previous);
                } else if let Ok(s) = inner.session(id) {
                    s.install_windows(WindowMonitors::new(), vec![]);
                }
            }
            for key in cleanup.keys() {
                destroy(app, key);
            }
            if !first_launch {
                restore(app, id).await;
            }
            return Err(error);
        }
        for key in old.keys().filter(|k| !next.windows.contains_key(*k)) {
            destroy(app, key);
        }
    }
    let latest = state.info(id)?.ok_or("Session ended")?;
    session_changed(app, &latest);
    if let Some(target) = next.focus.as_deref() {
        focus(app, target)?;
    }
    if in_place {
        state.lock()?.check_viewer(label, id)
    } else {
        Ok(latest.open_monitor_ids)
    }
}

pub(crate) fn resume_subscription(app: &AppHandle, id: &str) -> R<()> {
    let state = app.state::<AppState>();
    let (gate, origin) = {
        let inner = state.lock()?;
        let s = inner.viewer(id)?;
        if !s.restore_subscription || s.info.privacy_paused || s.desktop_held.get() {
            return Ok(());
        }
        (
            s.window_gate.clone(),
            s.sender.clone().ok_or("Session ended")?,
        )
    };
    let app = app.clone();
    let id = id.to_owned();
    tauri::async_runtime::spawn(async move {
        let _guard = gate.lock().await;
        let state = app.state::<AppState>();
        let live = |s: &Session| {
            s.restore_subscription
                && !s.info.privacy_paused
                && !s.desktop_held.get()
                && s.sender.as_ref().is_some_and(|tx| tx.same_channel(&origin))
        };
        if !state
            .lock()
            .is_ok_and(|inner| inner.viewer(&id).is_ok_and(live))
        {
            return;
        }
        restore(&app, &id).await;
        if let Ok(mut inner) = state.lock() {
            if let Ok(s) = inner.session(&id) {
                if live(s) && s.subscribed == s.info.open_monitor_ids {
                    s.restore_subscription = false;
                    let _ = s.send(WireMessage::SessionControl(ControlCommand::SetQuality {
                        profile: s.info.quality,
                        target_fps: s.info.target_fps,
                    }));
                    let _ = s.send(WireMessage::SessionControl(ControlCommand::RequestKeyframe));
                }
            }
        };
    });
    Ok(())
}

async fn restore(app: &AppHandle, id: &str) {
    let state = app.state::<AppState>();
    for delay in [0, 1050] {
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        let Ok(Some(info)) = state.info(id) else {
            return;
        };
        if info.state != "connected" || info.privacy_paused {
            return;
        }
        if info.open_monitor_ids.is_empty() {
            break;
        }
        if info.display_state == "desktopHeld" {
            return;
        }
        if subscribe(app, id, &info.open_monitor_ids).await.is_ok() {
            if let Ok(Some(latest)) = state.info(id) {
                session_changed(app, &latest);
            }
            return;
        }
    }
    // A new layout can supersede the last ACK while this task is waiting.
    // Do not tear down a waiting shell or a layout the host already restored.
    if state.lock().is_ok_and(|inner| {
        inner.viewer(id).is_ok_and(|s| {
            s.info.state == "connected"
                && !s.info.privacy_paused
                && (s.window_monitors.is_empty()
                    || (!s.desktop_held.get()
                        && !s.info.open_monitor_ids.is_empty()
                        && s.subscribed != s.info.open_monitor_ids))
        })
    }) {
        finish(app, id);
    }
}

fn binding(label: &str) -> Option<(&str, u32)> {
    let (id, index) = label.strip_prefix("viewer-")?.rsplit_once("-w")?;
    let index = index.parse().ok()?;
    (!id.is_empty() && viewer_label(id, index) == label).then_some((id, index))
}

pub(crate) fn focused(app: &AppHandle, label: &str) {
    let Some((id, _)) = binding(label) else {
        return;
    };
    if let Ok(mut s) = app.state::<AppState>().lock() {
        if s.check_viewer(label, id).is_ok() {
            s.activate_viewer(id);
        }
    }
}

pub(crate) fn blur(app: &AppHandle, label: &str) {
    let Some((id, _)) = binding(label) else {
        return;
    };
    let state = app.state::<AppState>();
    let failed = state.lock().is_ok_and(|mut s| {
        s.session(id)
            .is_ok_and(|v| v.release_owner(label).is_err() && v.info.state != "reconnecting")
    });
    if failed {
        finish(app, id);
    }
}

pub(crate) fn destroyed(app: &AppHandle, label: &str) {
    blur(app, label);
    let Some((id, _)) = binding(label) else {
        return;
    };
    let state = app.state::<AppState>();
    let Some((info, last)) = state.lock().ok().and_then(|mut s| {
        let info = s.detach(id, label)?;
        Some((info, s.viewer(id).ok()?.window_monitors.is_empty()))
    }) else {
        return;
    };
    if last {
        finish(app, id);
        return;
    }
    let Ok(gate) = state
        .lock()
        .and_then(|s| s.viewer(id).map(|v| v.window_gate.clone()))
    else {
        return;
    };
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let _guard = gate.lock().await;
        restore(&handle, &info.session_id).await;
    });
}

pub(crate) fn removed(app: &AppHandle, id: &str, mid: u32) {
    let state = app.state::<AppState>();
    let update = (|| -> Option<_> {
        let mut inner = state.lock().ok()?;
        let s = inner.session(id).ok()?;
        let label = s.owner(mid)?.to_owned();
        // The host has already released held input on a monitor topology change.
        let _ = s.release_owner(&label);
        let tiles = s.window_monitors.get_mut(&label)?;
        tiles.retain(|&m| m != mid);
        let empty = tiles.is_empty();
        let waiting = empty && s.window_monitors.len() == 1 && s.info.monitors.is_empty();
        if waiting {
            s.info.display_state = "waitingDisplay".into();
            s.info.active_monitor_id = 0;
            s.subscribed.clear();
            s.reset_display();
        }
        if empty && !waiting {
            s.window_monitors.remove(&label);
        }
        s.info.open_monitor_ids.retain(|&m| m != mid);
        if let Some(&first) = s.info.open_monitor_ids.first() {
            s.info.active_monitor_id = first;
        }
        Some((
            s.info.clone(),
            (empty && !waiting).then_some(label),
            s.window_monitors.is_empty(),
        ))
    })();
    if let Some((info, close, last)) = update {
        if let Some(label) = close {
            destroy(app, &label);
        }
        if last {
            finish(app, id);
        } else {
            session_changed(app, &info);
        }
    }
}

#[tauri::command]
pub async fn open_viewer_window(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
    monitor_id: Option<u32>,
    monitor_ids: Option<Vec<u32>>,
) -> R<bool> {
    let requested = match (monitor_id, monitor_ids) {
        (Some(_), Some(_)) => return Err("Specify monitorId or monitorIds".into()),
        (Some(mid), None) => Some(vec![mid]),
        (_, ids) => ids,
    };
    change(&app, window.label(), &session_id, Change::Open(requested))
        .await
        .map(|_| true)
}

#[tauri::command]
pub async fn set_window_monitors(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
    monitor_ids: Vec<u32>,
    transfer: Option<MonitorTransfer>,
    expected: Option<Vec<u32>>,
) -> R<Vec<u32>> {
    change(
        &app,
        window.label(),
        &session_id,
        match transfer {
            Some(op) => Change::Transfer(monitor_ids, op),
            None => Change::SetWindow {
                expected: expected.ok_or("Missing current monitor set")?,
                ids: monitor_ids,
            },
        },
    )
    .await
}

#[tauri::command]
pub async fn set_session_monitors(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
    monitor_ids: Vec<u32>,
) -> R<Vec<u32>> {
    change(
        &app,
        window.label(),
        &session_id,
        Change::Replace(monitor_ids),
    )
    .await
}

#[tauri::command(async)]
pub fn close_viewer_window(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
    monitor_id: Option<u32>,
) -> R<bool> {
    let target = {
        let inner = state.lock()?;
        let Some(s) = inner.viewers.get(&session_id) else {
            return Ok(false);
        };
        if window.label() == "main" {
            let owner = s
                .owner(monitor_id.unwrap_or(s.info.active_monitor_id))
                .or_else(|| {
                    s.window_monitors
                        .iter()
                        .find(|(_, ids)| ids.is_empty())
                        .map(|(label, _)| label.as_str())
                });
            let Some(owner) = owner else {
                return Ok(false);
            };
            owner.to_owned()
        } else {
            let ids = inner.check_viewer(window.label(), &session_id)?;
            if monitor_id.is_some_and(|m| !ids.contains(&m)) {
                return Err("Wrong viewer".into());
            }
            window.label().to_owned()
        }
    };
    let Some(w) = app.get_webview_window(&target) else {
        return Ok(false);
    };
    w.close().map_err(|e| e.to_string())?;
    Ok(true)
}

// Events may arrive while the WebView is subscribing. Read the epoch and
// desktop permission under the same lock as the per-window monitor list.
#[derive(serde::Serialize)]
pub struct ViewerSnapshot {
    #[serde(flatten)]
    info: SessionInfoDto,
    epoch: u64,
    controllable: bool,
}

#[tauri::command]
pub fn get_session_info(
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
    monitor_id: Option<u32>,
) -> R<Option<ViewerSnapshot>> {
    let mut inner = state.lock()?;
    viewer_snapshot(&mut inner, window.label(), &session_id, monitor_id)
}

fn viewer_snapshot(
    inner: &mut Inner,
    label: &str,
    session_id: &str,
    monitor_id: Option<u32>,
) -> R<Option<ViewerSnapshot>> {
    let Ok(session) = inner.session(session_id) else {
        return Ok(None);
    };
    let mut info = session.info.clone();
    let epoch = session.display_epoch;
    let controllable = !session.info.privacy_paused && !session.desktop_held.get();
    if label != "main" {
        let ids = inner.check_viewer(label, session_id)?;
        if !ids.is_empty() && monitor_id.is_some_and(|mid| !ids.contains(&mid)) {
            return Err("Wrong monitor".into());
        }
        info.active_monitor_id = ids.first().map_or(0, |&mid| monitor_id.unwrap_or(mid));
        info.window_monitors = ids;
    } else if let Some(mid) = monitor_id {
        if !info.monitors.iter().any(|m| m.id == mid) {
            return Err("Wrong monitor".into());
        }
        info.active_monitor_id = mid;
    }
    Ok(Some(ViewerSnapshot {
        info,
        epoch,
        controllable,
    }))
}

#[tauri::command(async)]
pub async fn poll_viewer_frame(
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
    monitor_id: Option<u32>,
) -> R<tauri::ipc::Response> {
    let data = if let Some(result) = state.try_poll(window.label(), &session_id, monitor_id) {
        result?
    } else {
        // Do not stall a runtime worker or lose the last wakeup under contention.
        let state = state.inner().clone();
        crate::transport::blocking(move || state.poll(window.label(), &session_id, monitor_id))
            .await?
    };
    Ok(tauri::ipc::Response::new(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    mod webview;

    fn session() -> Session {
        use tailnet_desk_protocol::{DesktopKind, MonitorInfo, QualityProfile};
        let info = SessionInfoDto {
            is_host: false,
            privacy_paused: false,
            host_curtain_active: false,
            can_host_curtain: false,
            host_curtain_reason: None,
            session_id: "s".into(),
            peer_id: "peer".into(),
            peer_name: "name".into(),
            peer_ip: "100.65.2.3".into(),
            state: "connected".into(),
            view_only: false,
            quality: QualityProfile::Auto,
            target_fps: 60,
            active_monitor_id: 0,
            monitors: (0..3)
                .map(|id| MonitorInfo {
                    id,
                    name: format!("screen {id}"),
                    width: 640,
                    height: 480,
                    origin_x: 0,
                    origin_y: 0,
                    dpi_scale_percent: 100,
                    is_primary: id == 0,
                    is_virtual: false,
                })
                .collect(),
            active_desktop: DesktopKind::Default,
            capabilities: crate::transport::extensions(),
            open_monitor_ids: vec![],
            window_monitors: vec![],
            reconnect_attempt: 0,
            reconnect_max: 5,
            display_state: "ready".into(),
            uipi_blocked: false,
            can_add_virtual_display: false,
            can_remove_virtual_display: false,
            managed_virtual_ids: vec![],
            vdd_unavailable_reason: None,
        };
        Session::new(info, None, oneshot::channel().0)
    }

    #[test]
    fn default_open_resolves_the_current_primary_after_a_layout_change() {
        let mut s = session();
        s.info.active_monitor_id = 99;
        s.info.monitors[0].is_primary = false;
        s.info.monitors[2].is_primary = true;
        let planned = plan(&mut s, "main", Change::Open(None)).unwrap();
        assert_eq!(planned.windows.values().next().unwrap(), &[2]);
        s.info.monitors[2].is_primary = false;
        let planned = plan(&mut s, "main", Change::Open(None)).unwrap();
        assert_eq!(planned.windows.values().next().unwrap(), &[0]);
        s.info.monitors.clear();
        let waiting = plan(&mut s, "main", Change::Open(None)).unwrap();
        assert!(waiting.windows.values().next().unwrap().is_empty());
    }

    #[test]
    fn snapshot_reads_ownership_permission_and_epoch_together() {
        let state = AppState::default();
        let mut inner = state.lock().unwrap();
        let mut s = session();
        let owner = "viewer-s-w1";
        s.install_windows(
            WindowMonitors::from([(owner.into(), vec![2, 0]), ("viewer-s-w2".into(), vec![1])]),
            vec![0, 1, 2],
        );
        s.display_epoch = 27;
        s.viewer_desktop(tailnet_desk_protocol::DesktopKind::Default, false, true);
        inner.viewers.insert("s".into(), s);
        assert!(viewer_snapshot(&mut inner, owner, "missing", None)
            .unwrap()
            .is_none());
        assert!(viewer_snapshot(&mut inner, "viewer-s-w3", "s", None).is_err());
        assert!(viewer_snapshot(&mut inner, owner, "s", Some(1)).is_err());
        let read = viewer_snapshot(&mut inner, owner, "s", None)
            .unwrap()
            .unwrap();
        let data = serde_json::to_value(read).unwrap();
        assert_eq!(data["epoch"], 27);
        assert_eq!(data["displayState"], "desktopHeld");
        assert_eq!(data["controllable"], false);
        assert_eq!(data["uipiBlocked"], true);
        assert_eq!(data["windowMonitors"], serde_json::json!([2, 0]));
        assert_eq!(data["activeMonitorId"], 2);
        let s = inner.session("s").unwrap();
        s.viewer_desktop(tailnet_desk_protocol::DesktopKind::Default, true, false);
        s.display_epoch = 28;
        let read = viewer_snapshot(&mut inner, owner, "s", Some(0))
            .unwrap()
            .unwrap();
        assert_eq!(read.epoch, 28);
        assert!(read.controllable);
        assert_eq!(read.info.active_monitor_id, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn subscription_timeout_retires_only_the_original_socket_and_keeps_windows() {
        let mut s = session();
        let (origin, _rx) = tokio::sync::mpsc::channel(1);
        s.sender = Some(origin.clone());
        let (request, requested) = oneshot::channel();
        s.request_reconnect = Some(request);
        let windows = WindowMonitors::from([("viewer-s-w0".into(), vec![0, 2])]);
        s.install_windows(windows.clone(), vec![0, 2]);
        let (ack, waiting) = oneshot::channel();
        s.change = Some(ack);
        assert!(tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .is_err());
        assert!(!subscription_failed(&mut s, &origin));
        requested.await.unwrap();
        assert!(crate::transport::transient(SUBSCRIPTION_TIMEOUT));
        assert!(s.change.is_none());
        assert_eq!(s.info.state, "reconnecting");
        s.suspend_viewer(1);
        assert_eq!(s.window_monitors, windows);
        assert_eq!(s.info.open_monitor_ids, [0, 2]);

        let (fresh, _new_rx) = tokio::sync::mpsc::channel(1);
        s.sender = Some(fresh.clone());
        s.info.state = "connected".into();
        s.change = Some(oneshot::channel().0);
        assert!(!subscription_failed(&mut s, &origin));
        assert!(s.change.is_some());
        assert!(subscription_failed(&mut s, &fresh));
        assert!(s.change.is_none());
    }

    #[test]
    fn split_popout_and_legacy_switch_use_disjoint_stable_labels() {
        let mut s = session();
        let anchor = "viewer-s-w0";
        let first = plan(&mut s, "main", Change::Open(None)).unwrap();
        assert_eq!(first.focus.as_deref(), Some(anchor));
        s.install_windows(first.windows, vec![0]);
        let split = plan(
            &mut s,
            anchor,
            Change::SetWindow {
                expected: vec![0],
                ids: vec![2, 0],
            },
        )
        .unwrap();
        assert_eq!(split.windows[anchor], [2, 0]);
        s.install_windows(split.windows, vec![2, 0]);
        // An operation queued before the join must not remove the joined tile.
        assert!(plan(
            &mut s,
            anchor,
            Change::SetWindow {
                expected: vec![0],
                ids: vec![1]
            }
        )
        .is_err());
        let pop = plan(&mut s, anchor, Change::Open(Some(vec![2]))).unwrap();
        assert_eq!(pop.windows[anchor], [0]);
        assert_eq!(pop.windows["viewer-s-w1"], [2]);
        assert_eq!(pop.windows.len(), 2);
        s.install_windows(pop.windows, vec![0, 2]);
        let replace = plan(&mut s, "main", Change::Replace(vec![1])).unwrap();
        assert!(replace
            .windows
            .keys()
            .all(|key| s.window_monitors.contains_key(key)));
        s.install_windows(
            WindowMonitors::from([(anchor.into(), vec![2, 0])]),
            vec![2, 0],
        );
        let expected = s.window_monitors[anchor].clone();
        let single = plan(
            &mut s,
            anchor,
            Change::SetWindow {
                expected,
                ids: vec![1],
            },
        )
        .unwrap();
        assert_eq!(single.windows[anchor], [1]);
        s.install_windows(single.windows, vec![1]);
        s.info.capabilities.clear();
        assert!(plan(
            &mut s,
            anchor,
            Change::SetWindow {
                expected: vec![1],
                ids: vec![0, 1]
            }
        )
        .is_err());
        let legacy = plan(&mut s, anchor, Change::Open(Some(vec![2]))).unwrap();
        assert_eq!(legacy.windows[anchor], [2]);
        assert_eq!(legacy.windows.len(), 1);
    }
    #[test]
    fn separate_and_join_preserve_the_single_owner_and_source_monitor_zero() {
        let mut s = session();
        let a = "viewer-s-w0";
        let b = "viewer-s-w1";
        let initial = plan(&mut s, "main", Change::Open(None)).unwrap();
        s.install_windows(initial.windows, vec![0]);
        let separate = || {
            Change::Transfer(
                vec![0],
                MonitorTransfer::Separate {
                    source: 0,
                    replacement: 2,
                },
            )
        };
        let detached = plan(&mut s, a, separate()).unwrap();
        assert_eq!(detached.windows[a], [2]);
        assert_eq!(detached.windows[b], [0]);
        assert_eq!(detached.focus.as_deref(), Some(b));
        // Planning alone never removes the visible tile, even if creation fails.
        assert_eq!(s.window_monitors[a], [0]);
        s.install_windows(detached.windows, vec![2, 0]);
        assert!(plan(&mut s, a, separate()).is_err());
        let joined = plan(
            &mut s,
            b,
            Change::Transfer(
                vec![0],
                MonitorTransfer::Join {
                    source: 0,
                    anchor: 2,
                },
            ),
        )
        .unwrap();
        assert_eq!(joined.windows.len(), 1);
        assert_eq!(joined.windows[a], [2, 0]);
        assert_eq!(joined.focus.as_deref(), Some(a));
        assert!(same_monitors(&joined.windows[a], &[0, 2]));
        assert!(!same_monitors(&joined.windows[a], &[0, 1]));
    }

    #[test]
    fn replacement_only_changes_the_explicitly_chosen_slot() {
        let mut s = session();
        let a = "viewer-s-w0";
        let b = "viewer-s-w1";
        s.install_windows(
            WindowMonitors::from([(a.into(), vec![0]), (b.into(), vec![1])]),
            vec![0, 1],
        );
        let op = |source, replacement| {
            Change::Transfer(
                vec![0],
                MonitorTransfer::Replace {
                    source,
                    replacement,
                },
            )
        };
        let next = plan(&mut s, a, op(1, 2)).unwrap();
        assert_eq!(next.windows[a], [0]);
        assert_eq!(next.windows[b], [2]);
        assert_eq!(next.focus.as_deref(), Some(b));
        assert!(plan(&mut s, a, op(1, 0)).is_err());
        assert!(plan(&mut s, a, op(2, 1)).is_err());
        assert!(plan(&mut s, a, op(1, 3)).is_err());
        assert_eq!(s.window_monitors[b], [1]);
    }

    #[test]
    fn transfer_rejects_stale_owners_missing_targets_and_unrelated_windows() {
        let mut s = session();
        let a = "viewer-s-w0";
        s.install_windows(
            WindowMonitors::from([
                (a.into(), vec![0]),
                ("viewer-s-w1".into(), vec![1]),
                ("viewer-s-w2".into(), vec![2]),
            ]),
            vec![0, 1, 2],
        );
        let old = s.window_monitors.clone();
        for op in [
            MonitorTransfer::Separate {
                source: 0,
                replacement: 1,
            },
            MonitorTransfer::Separate {
                source: 0,
                replacement: 3,
            },
            MonitorTransfer::Join {
                source: 1,
                anchor: 2,
            },
            MonitorTransfer::Join {
                source: 0,
                anchor: 0,
            },
            MonitorTransfer::Join {
                source: 0,
                anchor: 3,
            },
        ] {
            assert!(plan(&mut s, a, Change::Transfer(vec![0], op)).is_err());
        }
        assert_eq!(s.window_monitors, old);
        let joined = plan(
            &mut s,
            a,
            Change::Transfer(
                vec![0],
                MonitorTransfer::Join {
                    source: 1,
                    anchor: 0,
                },
            ),
        )
        .unwrap();
        assert_eq!(joined.windows[a], [0, 1]);
        assert_eq!(joined.windows["viewer-s-w2"], [2]);
    }

    #[test]
    fn monitor_zero_and_hyphenated_session_ids_round_trip() {
        assert_eq!(binding("viewer-abc-def-w0"), Some(("abc-def", 0)));
        for label in [
            "main",
            "viewer-abc",
            "viewer-abc-w-1",
            "viewer-abc-w01",
            "viewer-abc-w4294967296",
        ] {
            assert!(binding(label).is_none());
        }
    }

    #[test]
    fn headless_launch_reuses_one_shell_until_a_real_monitor_arrives() {
        let state = AppState::default();
        let mut s = session();
        let monitors = std::mem::take(&mut s.info.monitors);
        s.info.display_state = "waitingDisplay".into();
        assert!(reconcile_layout(&mut s, &[]).is_empty());
        assert!(s.subscribed.is_empty());
        let first = plan(&mut s, "main", Change::Open(None)).unwrap();
        let shell = first.focus.unwrap();
        assert!(first.windows[&shell].is_empty());
        s.install_windows(first.windows, Vec::new());
        let again = plan(&mut s, "main", Change::Open(Some(vec![]))).unwrap();
        assert_eq!(again.focus, Some(shell.clone()));
        assert_eq!(again.windows, s.window_monitors);
        assert!(plan(&mut s, &shell, Change::Switch(0)).is_err());
        {
            let mut inner = state.lock().unwrap();
            inner.viewers.insert("s".into(), s);
            let ids = inner.validate_windows("s", &again.windows).unwrap();
            assert!(ids.is_empty());
            assert!(inner.check_viewer(&shell, "s").unwrap().is_empty());
            let s = inner.session("s").unwrap();
            s.info.monitors = monitors;
            s.info.display_state = "ready".into();
            assert!(reconcile_layout(s, &[0]).is_empty());
            assert_eq!(s.window_monitors[&shell], [0]);
            assert_eq!(s.info.open_monitor_ids, [0]);
            assert_eq!(s.subscribed, [0]);
        }
    }

    #[test]
    fn layout_preserves_surviving_owners_and_the_last_window() {
        let mut s = session();
        let a = "viewer-s-w0";
        let b = "viewer-s-w1";
        s.install_windows(
            WindowMonitors::from([(a.into(), vec![0, 1]), (b.into(), vec![2])]),
            vec![0, 1, 2],
        );
        assert!(reconcile_layout(&mut s, &[1, 2]).is_empty());
        assert_eq!(s.window_monitors[a], [1]);
        assert_eq!(s.window_monitors[b], [2]);
        assert_eq!(reconcile_layout(&mut s, &[2]), [a]);
        assert!(reconcile_layout(&mut s, &[0]).is_empty());
        assert_eq!(s.window_monitors[b], [0]);
        s.info.monitors.clear();
        assert!(reconcile_layout(&mut s, &[]).is_empty());
        assert!(s.window_monitors[b].is_empty());
        assert!(s.subscribed.is_empty());
        assert!(s.info.open_monitor_ids.is_empty());
    }

    #[test]
    fn inventory_before_first_window_does_not_create_phantom_ownership() {
        let mut s = session();
        assert!(reconcile_layout(&mut s, &[2]).is_empty());
        assert!(s.window_monitors.is_empty());
        assert!(s.info.open_monitor_ids.is_empty());
        let launch = plan(&mut s, "main", Change::Open(Some(vec![]))).unwrap();
        assert_eq!(launch.windows["viewer-s-w0"], [2]);
    }
}
