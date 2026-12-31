//! Each session serializes subscription changes. Never hold Inner across a
//! webview call or while waiting for the remote capture manager.
pub(crate) mod drag;
pub(crate) mod magnet;

use crate::{
    commands::{finish, session_changed},
    native_theme,
    state::*,
};
use std::time::Duration;
use tailnet_desk_protocol::{ControlCommand, ErrorCode, InputEvent, WireMessage};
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
    #[cfg(windows)]
    let hwnd = window.hwnd().ok().map(|h| h.0 as usize).unwrap_or(0);
    let registered = {
        let state = app.state::<AppState>();
        let mut inner = state.lock()?;
        let check = inner.check_viewer(window.label(), id);
        #[cfg(windows)]
        if check.is_ok() && hwnd != 0 {
            if let Ok(s) = inner.session(id) {
                s.set_window_hwnd(window.label(), hwnd);
            }
        }
        check
    };
    if registered.is_err() {
        let _ = window.destroy();
        return Err("Viewer closed during creation".into());
    }
    crate::apply_window_icon(&window);
    magnet::install(&window);
    crate::webview_guard::watch(&window);
    Ok(())
}

// Closing a window that owns nothing leaves its session alone, so move the
// monitors first. The host keeps the same subscription throughout.
fn hand_over(s: &mut Session, from: &str, to: &str) -> bool {
    let mut windows = s.window_monitors.clone();
    let Some(ids) = windows.remove(from) else {
        return false;
    };
    // The dead page can no longer report key releases.
    let _ = s.release_owner(from);
    windows.insert(to.to_owned(), ids);
    // Transfer the old visibility before install_windows prunes departed labels.
    s.replace_viewer_visibility(from, to);
    s.install_windows(windows, s.info.open_monitor_ids.clone());
    true
}

/// Give the session of a dead WebView a fresh window without reconnecting.
pub(crate) async fn replace_window(app: &AppHandle, label: &str) -> R<()> {
    let Some((id, _)) = binding(label) else {
        return Ok(());
    };
    let state = app.state::<AppState>();
    let gate = state.lock()?.viewer(id).ok().map(|s| s.window_gate.clone());
    let Some(gate) = gate else {
        destroy(app, label);
        return Ok(());
    };
    let _guard = gate.lock().await;
    let next = {
        let mut inner = state.lock()?;
        match inner.session(id) {
            Ok(s) if s.window_monitors.contains_key(label) => {
                let next = s.allocate_window()?;
                hand_over(s, label, &next);
                Some(next)
            }
            _ => None,
        }
    };
    // The user or the host closed it in the meantime.
    let Some(next) = next else {
        destroy(app, label);
        return Ok(());
    };
    let placement = app
        .get_webview_window(label)
        .map(|w| crate::webview_guard::Placement::of(&w));
    let built = build(app, id, &next)
        .and_then(|()| native_theme::refresh(app).map_err(|e| e.to_string()))
        .and_then(|()| {
            app.get_webview_window(&next)
                .ok_or_else(|| "Viewer closed during creation".into())
        });
    let window = match built {
        Ok(window) => window,
        Err(error) => {
            // Keep the dead window as the owner so a retry can find the session.
            let owned = state
                .lock()?
                .session(id)
                .is_ok_and(|s| hand_over(s, &next, label));
            destroy(app, &next);
            if owned && app.get_webview_window(label).is_none() {
                // It was closed while its replacement was starting.
                drop(_guard);
                destroyed(app, label);
                return Ok(());
            }
            return if owned { Err(error) } else { Ok(()) };
        }
    };
    match placement {
        Some(placement) => placement.apply(&window),
        None => window.show().map_err(|e| e.to_string())?,
    }
    crate::transport::show_cursors_again(app, id);
    destroy(app, label);
    if let Some(info) = state.info(id)? {
        session_changed(app, &info);
    }
    Ok(())
}

pub(crate) const SUBSCRIPTION_TIMEOUT: &str = "Monitor subscription timed out";
const INITIAL_VIDEO_SETTLE_WAIT: Duration = Duration::from_millis(400);
pub(crate) const INITIAL_BARRIER_WAIT: Duration = Duration::from_millis(1000);
/// A host takes a request for one from before its latest layout until it has the ACK or
/// this long has passed since it told of that layout.
const BARRIER_ACK_WAIT: Duration = Duration::from_millis(2000);
/// However often the layout changes while one attempt waits. After that the change fails.
const BARRIER_ACK_LIMIT: Duration = Duration::from_secs(6);
const SUBSCRIBE_RETRY_DELAYS_MS: [u64; 5] = [100, 250, 500, 800, 1000];
const INITIAL_RECONNECT_WAIT: Duration = Duration::from_secs(6);
const INITIAL_RECOVERY_GRACE: Duration =
    INITIAL_RECONNECT_WAIT.saturating_add(Duration::from_secs(6));

// An ACK has no request ID. Retire the entire connection before the next
// subscription, even if the ACK raced the timeout and already took change.
fn subscription_failed(s: &mut Session, origin: &tokio::sync::mpsc::Sender<WireMessage>) -> bool {
    if s.info.state != "connected" || !s.sender.as_ref().is_some_and(|tx| tx.same_channel(origin)) {
        return false;
    }
    s.take_change();
    if !s.request_recovery() {
        return true;
    }
    if s.window_monitors.is_empty() {
        let until = tokio::time::Instant::now() + INITIAL_RECOVERY_GRACE;
        s.awaiting_initial_window_until =
            Some(s.awaiting_initial_window_until.unwrap_or(until).max(until));
    }
    false
}

const WINDOWS_CHANGED: &str = "Window set changed";

enum SubscribeFailure {
    /// A newer layout has arrived since the wait ended. Nothing was sent.
    NotReady,
    Transient(Transient),
    Fatal(String),
    TimedOut {
        terminate: bool,
    },
}

/// A reason to ask again after a short while.
enum Transient {
    DesktopHeld,
    WindowsChanged,
    Change(ChangeError),
}

impl From<ChangeError> for SubscribeFailure {
    fn from(error: ChangeError) -> Self {
        match error {
            ChangeError::LayoutChanged
            | ChangeError::Rejected(Some(
                ErrorCode::Unauthorized | ErrorCode::CaptureUnavailable,
            )) => Self::Transient(Transient::Change(error)),
            _ => Self::Fatal(error.to_string()),
        }
    }
}

async fn wait_for_initial_reconnect(state: &AppState, id: &str) {
    let cap = tokio::time::Instant::now() + INITIAL_RECOVERY_GRACE;
    loop {
        let (mut sync, deadline) = {
            let Ok(inner) = state.lock() else {
                return;
            };
            let Ok(s) = inner.viewer(id) else {
                return;
            };
            if s.info.state != "reconnecting" || !s.has_live_or_pending_window() {
                return;
            }
            let deadline = s
                .awaiting_initial_window_until
                .map_or(cap, |until| until.min(cap));
            (s.display_sync.subscribe(), deadline)
        };
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        match tokio::time::timeout_at(deadline, sync.changed()).await {
            Ok(Ok(())) => continue,
            _ => return,
        }
    }
}

pub(crate) fn tells_desktop(s: &Session) -> bool {
    s.info
        .capabilities
        .iter()
        .any(|c| c == tailnet_desk_protocol::EXT_DESKTOP_STATE)
}

/// How long one attempt to change the monitors still waits before it asks the host.
struct DisplayWait {
    started: tokio::time::Instant,
    initial: bool,
    settle: Option<tokio::time::Instant>,
    /// The latest layout, and since when this attempt knows it.
    layout: Option<(u64, tokio::time::Instant)>,
}

#[derive(Clone, Copy)]
enum Readiness {
    WaitUntil(tokio::time::Instant),
    /// The request may be sent now, under the same lock.
    Ready,
    /// The time is up, and the host would still drop the request without an answer.
    TooLate,
}

impl DisplayWait {
    fn new(initial: bool) -> Self {
        Self {
            started: tokio::time::Instant::now(),
            initial,
            settle: None,
            layout: None,
        }
    }

    fn check(&mut self, s: &Session) -> Readiness {
        let now = tokio::time::Instant::now();
        if !tells_desktop(s) {
            return Readiness::Ready;
        }
        let told = match self.layout {
            Some((epoch, told)) if epoch == s.display_epoch => told,
            _ => now,
        };
        self.layout = Some((s.display_epoch, told));
        let waiting_barrier = s.desktop_held.get()
            || (s.display_epoch > 0 && s.display_acked_epoch < s.display_epoch);
        let waiting_initial = self.initial && s.display_epoch == 0 && s.display_acked_epoch == 0;
        let deadline = if waiting_barrier {
            let (rested, limit) = (told + BARRIER_ACK_WAIT, self.started + BARRIER_ACK_LIMIT);
            if limit <= now && now < rested {
                return Readiness::TooLate;
            }
            rested.min(limit)
        } else if waiting_initial {
            self.started + INITIAL_BARRIER_WAIT
        } else if self.initial && s.display_epoch > 0 && !s.first_video_received {
            // Older hosts can ACK before capture has left epoch zero. Start
            // this bounded wait only after the ACK, even on a static screen.
            *self.settle.get_or_insert(now + INITIAL_VIDEO_SETTLE_WAIT)
        } else {
            return Readiness::Ready;
        };
        if now < deadline {
            Readiness::WaitUntil(deadline)
        } else {
            Readiness::Ready
        }
    }
}

async fn wait_for_display_ready(
    state: &AppState,
    id: &str,
    ids: &[u32],
    wait: &mut DisplayWait,
) -> R<()> {
    loop {
        let (mut sync, deadline) = {
            let inner = state.lock()?;
            let s = inner.viewer(id)?;
            if s.info.state != "connected" || s.info.privacy_paused {
                return Err("Viewer unavailable".into());
            }
            s.validate_ids(ids)?;
            if s.subscribed == ids {
                return Ok(());
            }
            if !tells_desktop(s) {
                return Ok(());
            }
            if s.desktop_held.get()
                && s.info.active_desktop != tailnet_desk_protocol::DesktopKind::Default
                && !s.winlogon_control
            {
                return Err("Viewer unavailable".into());
            }
            let Readiness::WaitUntil(deadline) = wait.check(s) else {
                return Ok(());
            };
            (s.display_sync.subscribe(), deadline)
        };
        match tokio::time::timeout_at(deadline, sync.changed()).await {
            Ok(Ok(())) => continue,
            Ok(Err(_)) => return Err("Viewer unavailable".into()),
            Err(_) => return Ok(()),
        }
    }
}

/// How long a host may be silent about a monitor change, and how long it may take at most.
const CHANGE_SILENCE: Duration = Duration::from_secs(5);
const CHANGE_LIMIT: Duration = Duration::from_secs(30);

/// Some hosts answer only when the picture on its way is complete. A large one can take
/// longer than the silence allowed, so each part of it that arrives extends the wait.
async fn change_answer<T>(
    answer: impl std::future::Future<Output = T>,
    partial_picture: &tokio::sync::Notify,
) -> Option<T> {
    use tokio::time::{sleep_until, Instant};
    let end = Instant::now() + CHANGE_LIMIT;
    tokio::pin!(answer);
    loop {
        let silent = end.min(Instant::now() + CHANGE_SILENCE);
        tokio::select! {
            biased;
            answer = &mut answer => return Some(answer),
            () = sleep_until(silent) => return None,
            () = partial_picture.notified() => {}
        }
    }
}

async fn subscribe_once_state(
    state: &AppState,
    id: &str,
    ids: &[u32],
    wait: &mut DisplayWait,
) -> Result<(), SubscribeFailure> {
    let (rx, origin, partial_picture) = {
        let mut inner = state.lock().map_err(SubscribeFailure::Fatal)?;
        let s = inner.session(id).map_err(SubscribeFailure::Fatal)?;
        if s.info.state != "connected" || s.info.privacy_paused {
            return Err(SubscribeFailure::Fatal("Viewer unavailable".into()));
        }
        if s.desktop_held.get() {
            if s.info.active_desktop != tailnet_desk_protocol::DesktopKind::Default
                && !s.winlogon_control
            {
                return Err(SubscribeFailure::Fatal("Viewer unavailable".into()));
            }
            return Err(SubscribeFailure::Transient(Transient::DesktopHeld));
        }
        s.validate_ids(ids).map_err(SubscribeFailure::Fatal)?;
        if s.subscribed == ids {
            return Ok(());
        }
        match wait.check(s) {
            Readiness::WaitUntil(_) => return Err(SubscribeFailure::NotReady),
            // Nothing was sent, so the connection is as good as before.
            Readiness::TooLate => return Err(SubscribeFailure::Fatal(SUBSCRIPTION_TIMEOUT.into())),
            Readiness::Ready => {}
        }
        s.send_input(InputEvent::ReleaseAllKeys)
            .map_err(SubscribeFailure::Fatal)?;
        if !s.multi() {
            s.send(WireMessage::SessionControl(ControlCommand::SelectMonitor {
                monitor_id: ids[0],
            }))
            .map_err(SubscribeFailure::Fatal)?;
            return s
                .apply_subscription(ids.to_vec())
                .map_err(SubscribeFailure::Fatal);
        }
        let (tx, rx) = oneshot::channel();
        s.send(WireMessage::SessionControl(
            ControlCommand::SetActiveMonitors {
                monitor_ids: ids.to_vec(),
            },
        ))
        .map_err(SubscribeFailure::Fatal)?;
        s.record_subscription();
        s.begin_change(ids, tx);
        let origin = s
            .sender
            .clone()
            .ok_or_else(|| SubscribeFailure::Fatal("Session unavailable".into()))?;
        (rx, origin, s.partial_picture.clone())
    };
    match change_answer(rx, &partial_picture).await {
        Some(Ok(Ok(actual))) if actual == ids => Ok(()),
        Some(Ok(Err(reason))) => Err(reason.into()),
        _ => {
            let terminate = state
                .lock()
                .ok()
                .and_then(|mut inner| {
                    inner
                        .session(id)
                        .ok()
                        .map(|s| subscription_failed(s, &origin))
                })
                .unwrap_or(false);
            Err(SubscribeFailure::TimedOut { terminate })
        }
    }
}

async fn wait_retry_backoff(state: &AppState, id: &str, reason: &Transient, delay: Duration) {
    // No news of the layout tells when the capture is ready.
    if matches!(
        reason,
        Transient::Change(ChangeError::Rejected(Some(ErrorCode::CaptureUnavailable)))
    ) {
        tokio::time::sleep(delay).await;
        return;
    }
    let sync = state
        .lock()
        .ok()
        .and_then(|inner| inner.viewer(id).ok().map(|s| s.display_sync.subscribe()));
    if let Some(mut sync) = sync {
        let _ = tokio::time::timeout(delay, sync.changed()).await;
    } else {
        tokio::time::sleep(delay).await;
    }
}

async fn subscribe_state(
    state: &AppState,
    id: &str,
    ids: &[u32],
    wait_initial_barrier: bool,
    mut commit: impl FnMut(&mut Inner) -> Result<(), SubscribeFailure>,
    on_terminate: impl FnOnce(),
) -> R<()> {
    let mut attempt = 0usize;
    let mut wait = DisplayWait::new(wait_initial_barrier);
    loop {
        // window_gate serializes changes across rapid close/reopen operations.
        let deadline = {
            let inner = state.lock()?;
            let s = inner.viewer(id)?;
            s.subscription_deadline()
                .filter(|at| s.subscribed != ids && *at > tokio::time::Instant::now())
        };
        if let Some(at) = deadline {
            tokio::time::sleep_until(at).await;
        }
        wait_for_display_ready(state, id, ids, &mut wait).await?;
        let step = match subscribe_once_state(state, id, ids, &mut wait).await {
            Ok(()) => {
                let mut inner = state.lock()?;
                commit(&mut inner)
            }
            Err(err) => Err(err),
        };
        match step {
            Ok(()) => return Ok(()),
            // The same wait goes on, so its limit holds.
            Err(SubscribeFailure::NotReady) => {}
            Err(SubscribeFailure::TimedOut { terminate }) => {
                if terminate {
                    on_terminate();
                }
                return Err("Monitor subscription lost".into());
            }
            Err(SubscribeFailure::Fatal(err)) => return Err(err),
            Err(SubscribeFailure::Transient(err)) => {
                let Some(&delay_ms) = SUBSCRIBE_RETRY_DELAYS_MS.get(attempt) else {
                    return Err(match err {
                        Transient::DesktopHeld => "Viewer unavailable".into(),
                        Transient::WindowsChanged => WINDOWS_CHANGED.into(),
                        Transient::Change(error) => error.to_string(),
                    });
                };
                {
                    let inner = state.lock()?;
                    let s = inner.viewer(id)?;
                    if s.info.state != "connected" || s.info.privacy_paused {
                        return Err("Viewer unavailable".into());
                    }
                    s.validate_ids(ids)?;
                }
                wait_retry_backoff(state, id, &err, Duration::from_millis(delay_ms)).await;
                attempt += 1;
                wait = DisplayWait::new(false);
            }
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
                return Err(WINDOWS_CHANGED.into());
            }
            *current = ids;
        }
        Change::Transfer(expected, transfer) => {
            s.validate_ids(&expected)?;
            let current = windows.get(caller).ok_or("Viewer required")?;
            if !s.multi() || !same_monitors(&expected, current) {
                return Err(WINDOWS_CHANGED.into());
            }
            match transfer {
                MonitorTransfer::Separate {
                    source,
                    replacement,
                } => {
                    s.validate_ids(&[source, replacement])?;
                    if current != &[source] || s.owner(replacement).is_some() {
                        return Err(WINDOWS_CHANGED.into());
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
                        return Err(WINDOWS_CHANGED.into());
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
    if launcher_open {
        wait_for_initial_reconnect(&state, id).await;
    }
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
            // Wait for any initial StateBarrier ACK and retry transient layout /
            // readiness rejections while all requested monitors stay valid.
            let commit = subscribe_state(
                &state,
                id,
                &ids,
                first_launch,
                |inner| {
                    inner
                        .validate_windows(id, &next.windows)
                        .map_err(SubscribeFailure::Fatal)?;
                    let s = inner.session(id).map_err(SubscribeFailure::Fatal)?;
                    if s.window_monitors != old
                        || s.info.state != "connected"
                        || s.info.privacy_paused
                    {
                        return Err(SubscribeFailure::Fatal(WINDOWS_CHANGED.into()));
                    }
                    if s.subscribed != ids {
                        return Err(SubscribeFailure::Transient(Transient::WindowsChanged));
                    }
                    for (owner, monitors) in &old {
                        if next.windows.get(owner) != Some(monitors) {
                            s.release_owner(owner).map_err(SubscribeFailure::Fatal)?;
                        }
                    }
                    s.install_windows(next.windows.clone(), ids.clone());
                    if inner.active_viewer.is_none() {
                        inner.activate_viewer(id);
                    }
                    Ok(())
                },
                || {
                    finish(app, id);
                },
            )
            .await;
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
        crate::transport::show_cursors_again(app, id);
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
        let mut inner = state.lock()?;
        let s = inner.viewers.get_mut(id).ok_or("Unknown viewer session")?;
        if s.info.privacy_paused || s.desktop_held.get() {
            return Ok(());
        }
        if !s.restore_subscription {
            s.resume_quality(false);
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
                    s.resume_quality(true);
                }
            }
        };
    });
    Ok(())
}

async fn restore(app: &AppHandle, id: &str) {
    let state = app.state::<AppState>();
    let finish = || {
        finish(app, id);
    };
    if restore_state(&state, id, finish).await {
        if let Ok(Some(latest)) = state.info(id) {
            session_changed(app, &latest);
        }
    }
}

/// Whether the host sends what the open windows show again.
async fn restore_state(state: &AppState, id: &str, finish: impl Fn()) -> bool {
    let mut failed = false;
    loop {
        let Ok(Some(info)) = state.info(id) else {
            return false;
        };
        if info.state != "connected" || info.privacy_paused {
            return false;
        }
        if info.open_monitor_ids.is_empty() {
            break;
        }
        if info.display_state == "desktopHeld" {
            return false;
        }
        let ids = &info.open_monitor_ids;
        match subscribe_state(state, id, ids, false, |_| Ok(()), &finish).await {
            Ok(()) => return true,
            // The layout has not come to rest, and nothing was sent. That is no reason to
            // give up the connection.
            Err(error) if error == SUBSCRIPTION_TIMEOUT => {}
            Err(_) if failed => break,
            Err(_) => {
                failed = true;
                tokio::time::sleep(Duration::from_millis(1050)).await;
            }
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
        finish();
    }
    false
}

fn binding(label: &str) -> Option<(&str, u32)> {
    let (id, index) = label.strip_prefix("viewer-")?.rsplit_once("-w")?;
    let index = index.parse().ok()?;
    (!id.is_empty() && viewer_label(id, index) == label).then_some((id, index))
}

#[cfg(windows)]
pub(crate) fn visibility_changed(window: &tauri::Window) {
    use windows::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{IsIconic, IsWindowVisible},
    };

    let label = window.label();
    let Some((id, _)) = binding(label) else {
        return;
    };
    // A hidden builder window, a failed query and focus loss prove nothing.
    let Ok(handle) = window.hwnd() else {
        return;
    };
    let hwnd = HWND(handle.0);
    // SAFETY: Query the event window synchronously without retaining its handle.
    let minimized = unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return;
        }
        IsIconic(hwnd).as_bool()
    };
    if let Ok(mut inner) = window.state::<AppState>().lock() {
        if let Some(s) = inner.viewers.get_mut(id) {
            s.window_minimized(label, minimized);
        }
    }
}

pub(crate) fn focused(app: &AppHandle, label: &str) {
    let Some((id, _)) = binding(label) else {
        return;
    };
    #[cfg(windows)]
    let hwnd = app
        .get_webview_window(label)
        .and_then(|w| w.hwnd().ok())
        .map(|h| h.0 as usize)
        .unwrap_or(0);
    if let Ok(mut s) = app.state::<AppState>().lock() {
        if s.check_viewer(label, id).is_ok() {
            #[cfg(windows)]
            if hwnd != 0 {
                if let Ok(session) = s.session(id) {
                    session.set_window_hwnd(label, hwnd);
                }
            }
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
        s.session(id).is_ok_and(|v| {
            v.note_focus_lost();
            v.release_owner(label).is_err() && v.info.state != "reconnecting"
        })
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
        s.forget_drag_target(&label);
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
            s.window_hwnds.remove(&label);
            s.windows_changed();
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
pub(crate) fn set_viewer_drag_regions(
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
    epoch: u64,
    viewport: [i32; 2],
    regions: Vec<drag::Region>,
) -> R<bool> {
    #[cfg(windows)]
    let hwnd = window.hwnd().map_err(|e| e.to_string())?.0 as isize;
    #[cfg(not(windows))]
    let hwnd = 0;
    state.lock()?.session(&session_id)?.set_drag_regions(
        window.label(),
        hwnd,
        epoch,
        viewport,
        regions,
    )
}

#[tauri::command]
pub(crate) fn send_viewer_drag(
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
    x: Option<i32>,
    y: Option<i32>,
    discard_epoch: Option<u64>,
) -> R<bool> {
    let Some(source) = crate::focus::window_hwnd_if_focused(&window) else {
        return Ok(false);
    };
    // WindowFromPoint may call into the UI thread. A local gap needs no hit test.
    let hit = match (x, y, discard_epoch) {
        (Some(x), Some(y), None) => drag::hit_test(source as isize, x, y),
        (None, None, Some(_)) => None,
        _ => return Err("Invalid drag point".into()),
    };
    let mut inner = state.lock()?;
    if !crate::focus::hwnd_is_foreground(source) {
        return Ok(false);
    }
    let session = inner.session(&session_id)?;
    match discard_epoch {
        Some(epoch) => session.discard_drag_motion(window.label(), epoch),
        None => session.move_drag(window.label(), hit),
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
    let snapshot = viewer_snapshot(&mut *state.lock()?, window.label(), &session_id, monitor_id)?;
    // A window asks once it listens to events.
    if snapshot.is_some() {
        crate::transport::repeat_cursors(window.app_handle(), window.label(), &session_id);
    }
    Ok(snapshot)
}

#[tauri::command]
pub(crate) fn get_viewer_metrics(
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
    monitor_id: Option<u32>,
) -> R<ViewerMetricsDto> {
    let inner = state.lock()?;
    let session = inner.viewer(&session_id)?;
    let ids = session
        .window_monitors
        .get(window.label())
        .ok_or("Wrong viewer")?;
    if monitor_id.is_some_and(|id| !ids.contains(&id)) {
        return Err("Wrong monitor".into());
    }
    Ok(session.viewer_metrics(
        monitor_id.or_else(|| ids.first().copied()),
        std::time::Instant::now(),
    ))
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
    let controllable =
        !session.info.privacy_paused && !session.desktop_held.get() && !session.info.uipi_blocked;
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

    mod minimized;
    #[cfg(windows)]
    mod webview;
    #[cfg(windows)]
    mod webview_loss;

    fn session() -> Session {
        use tailnet_desk_protocol::{DesktopKind, MonitorInfo, QualityProfile};
        let info = SessionInfoDto {
            is_host: false,
            privacy_paused: false,
            pause: None,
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
            reconnect_max: crate::transport::RECONNECT_MAX,
            reconnect_reason: None,
            display_state: "ready".into(),
            uipi_blocked: false,
            can_add_virtual_display: false,
            can_remove_virtual_display: false,
            managed_virtual_ids: vec![],
            video_codec_preference: Default::default(),
            hevc_locked: false,
            ghost_pointer_enabled: false,
            vdd_unavailable_reason: None,
        };
        Session::new(info, None, oneshot::channel().0)
    }

    #[test]
    fn a_dead_window_hands_its_monitors_over_without_ending_the_session() {
        let mut s = session();
        s.install_windows(
            WindowMonitors::from([("viewer-s-w1".into(), vec![2, 0])]),
            vec![2, 0],
        );
        assert!(hand_over(&mut s, "viewer-s-w1", "viewer-s-w2"));
        assert_eq!(
            s.window_monitors,
            WindowMonitors::from([("viewer-s-w2".into(), vec![2, 0])])
        );
        assert_eq!(s.info.open_monitor_ids, [2, 0]);
        // Closing the dead window now finds nothing to detach.
        assert!(!hand_over(&mut s, "viewer-s-w1", "viewer-s-w3"));
        let state = AppState::default();
        let mut inner = state.lock().unwrap();
        inner.viewers.insert("s".into(), s);
        assert!(inner.detach("s", "viewer-s-w1").is_none());
        assert!(inner.check_viewer("viewer-s-w2", "s").is_ok());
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
        assert_eq!(data["displayState"], "ready");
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
    async fn a_monitor_change_waits_while_a_large_picture_arrives_but_not_for_ever() {
        // (seconds of picture parts, seconds until the answer, seconds waited, answered)
        for (parts, answer, waited, answered) in [
            (0, 4, 4, true),
            (0, 6, 5, false),
            (12, 13, 13, true),
            (12, 20, 17, false),
            (60, 60, 30, false),
        ] {
            let start = tokio::time::Instant::now();
            let partial = tokio::sync::Notify::new();
            let result = tokio::select! {
                result = change_answer(tokio::time::sleep(Duration::from_secs(answer)), &partial) => result,
                () = async {
                    for _ in 0..parts {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        partial.notify_waiters();
                    }
                    std::future::pending().await
                } => unreachable!(),
            };
            assert_eq!(result.is_some(), answered, "{parts} {answer}");
            assert_eq!(start.elapsed().as_secs(), waited, "{parts} {answer}");
        }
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
        s.begin_change(&[0, 2], ack);
        assert!(tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .is_err());
        assert!(!subscription_failed(&mut s, &origin));
        requested.await.unwrap();
        assert!(crate::transport::transient(SUBSCRIPTION_TIMEOUT));
        assert!(s.change.is_none());
        assert!(s.change_ids.is_empty());
        assert_eq!(s.info.state, "reconnecting");
        s.suspend_viewer(1);
        assert_eq!(s.window_monitors, windows);
        assert_eq!(s.info.open_monitor_ids, [0, 2]);

        let (fresh, _new_rx) = tokio::sync::mpsc::channel(1);
        s.sender = Some(fresh.clone());
        s.info.state = "connected".into();
        s.begin_change(&[2], oneshot::channel().0);
        assert!(!subscription_failed(&mut s, &origin));
        assert!(s.change.is_some());
        assert_eq!(s.change_ids, [2]);
        assert!(subscription_failed(&mut s, &fresh));
        assert!(s.change.is_none());
        assert!(s.change_ids.is_empty());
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

    #[tokio::test(start_paused = true)]
    async fn first_split_settles_from_ack_until_video_or_timeout() {
        for frame_delay in [None, Some(73)] {
            let state = AppState::default();
            state.lock().unwrap().viewers.insert("s".into(), session());
            let start = tokio::time::Instant::now();
            let host = async {
                tokio::time::sleep(Duration::from_millis(650)).await;
                {
                    let mut inner = state.lock().unwrap();
                    let s = inner.session("s").unwrap();
                    s.display_epoch = 1;
                    s.display_acked_epoch = 1;
                    s.notify_display();
                }
                if let Some(delay) = frame_delay {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    let mut inner = state.lock().unwrap();
                    let s = inner.session("s").unwrap();
                    assert!(s.info.open_monitor_ids.is_empty());
                    s.first_video_received = true;
                    s.notify_display();
                }
            };
            let open = async {
                wait_for_display_ready(&state, "s", &[0, 1], &mut DisplayWait::new(true))
                    .await
                    .unwrap();
                start.elapsed()
            };
            let (elapsed, ()) = tokio::join!(open, host);
            assert_eq!(
                elapsed,
                Duration::from_millis(650 + frame_delay.unwrap_or(400))
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_monitor_request_waits_for_the_ack_of_a_layout_that_came_while_it_waited() {
        // When new layouts arrive, when the last one is acknowledged, and when the request
        // is sent. Without an ACK the host counts two seconds from its last notice.
        for (layouts, acked_at, sent_at) in [
            (vec![1800], Some(2100), 2100),
            (vec![1800], None, 3800),
            (vec![1999], None, 3999),
            (vec![], None, 2000),
            // Just before the limit.
            (vec![1500, 3000, 3900], None, 5900),
            (vec![1500, 3000, 4500, 5900], Some(5950), 5950),
        ] {
            let state = AppState::default();
            let (tx, mut rx) = tokio::sync::mpsc::channel(32);
            let mut s = session();
            s.sender = Some(tx);
            s.display_epoch = 1;
            s.first_video_received = true;
            state.lock().unwrap().viewers.insert("s".into(), s);
            let start = tokio::time::Instant::now();
            let host = async {
                for at in &layouts {
                    tokio::time::sleep_until(start + Duration::from_millis(*at)).await;
                    let mut inner = state.lock().unwrap();
                    let s = inner.session("s").unwrap();
                    s.display_epoch += 1;
                    s.notify_display();
                }
                if let Some(at) = acked_at {
                    tokio::time::sleep_until(start + Duration::from_millis(at)).await;
                    let mut inner = state.lock().unwrap();
                    let s = inner.session("s").unwrap();
                    s.display_acked_epoch = s.display_epoch;
                    s.notify_display();
                }
                while !matches!(
                    rx.recv().await.unwrap(),
                    WireMessage::SessionControl(ControlCommand::SetActiveMonitors { .. })
                ) {}
                let sent = start.elapsed();
                let mut inner = state.lock().unwrap();
                let s = inner.session("s").unwrap();
                s.apply_subscription(vec![0, 1]).unwrap();
                s.take_change().unwrap().send(Ok(vec![0, 1])).unwrap();
                sent
            };
            let change = subscribe_state(
                &state,
                "s",
                &[0, 1],
                false,
                |_| Ok(()),
                || panic!("must not terminate"),
            );
            let (sent, changed) = tokio::join!(host, change);
            changed.unwrap();
            // The timer may fire up to a millisecond late.
            let late = sent.saturating_sub(Duration::from_millis(sent_at));
            assert!(
                sent >= Duration::from_millis(sent_at) && late <= Duration::from_millis(1),
                "{layouts:?} {acked_at:?}: {sent:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_fails_alone_if_the_layout_does_not_come_to_rest_in_time() {
        let state = AppState::default();
        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let mut s = session();
        s.sender = Some(tx.clone());
        s.display_epoch = 1;
        s.first_video_received = true;
        s.install_windows(
            WindowMonitors::from([("viewer-s-w0".into(), vec![0, 1])]),
            vec![0, 1],
        );
        // One of two windows was closed, so the host has to be asked in any case.
        s.subscribed = vec![0, 1, 2];
        state.lock().unwrap().viewers.insert("s".into(), s);
        let start = tokio::time::Instant::now();
        let at = |ms| tokio::time::sleep_until(start + Duration::from_millis(ms));
        let layouts = async {
            // A new one every 1.5 seconds until two attempts to restore have failed as well.
            for n in 1..=17 {
                at(n * 1500 - 100).await;
                let mut inner = state.lock().unwrap();
                let s = inner.session("s").unwrap();
                s.display_epoch += 1;
                s.notify_display();
            }
        };
        let changes = async {
            let terminate = || panic!("must not terminate");
            let changed = subscribe_state(&state, "s", &[0, 1], false, |_| Ok(()), terminate).await;
            assert_eq!(changed.unwrap_err(), SUBSCRIPTION_TIMEOUT);
            assert_eq!(start.elapsed().as_secs(), 6);
            assert!(rx.try_recv().is_err(), "nothing was sent");
            {
                let mut inner = state.lock().unwrap();
                let s = inner.session("s").unwrap();
                assert!(s.info.state == "connected" && s.change.is_none());
                assert!(s.sender.as_ref().unwrap().same_channel(&tx));
            }
            // What was open before is asked for as soon as the layout rests.
            let host = async {
                while !matches!(
                    rx.recv().await.unwrap(),
                    WireMessage::SessionControl(ControlCommand::SetActiveMonitors { .. })
                ) {}
                let sent = start.elapsed();
                let mut inner = state.lock().unwrap();
                let s = inner.session("s").unwrap();
                s.apply_subscription(vec![0, 1]).unwrap();
                s.take_change().unwrap().send(Ok(vec![0, 1])).unwrap();
                sent
            };
            let restore = restore_state(&state, "s", || panic!("must not end the session"));
            let (sent, restored) = tokio::join!(host, restore);
            assert!(restored);
            // The last layout came at 25.4 seconds.
            assert!(sent >= Duration::from_millis(27400), "{sent:?}");
            assert!(sent <= Duration::from_millis(27402), "{sent:?}");
        };
        tokio::join!(layouts, changes);
    }

    #[tokio::test(start_paused = true)]
    async fn a_monitor_request_is_held_back_by_a_layout_that_came_right_after_the_wait() {
        let state = AppState::default();
        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let mut s = session();
        s.sender = Some(tx);
        s.display_epoch = 1;
        s.display_acked_epoch = 1;
        state.lock().unwrap().viewers.insert("s".into(), s);
        let mut wait = DisplayWait::new(false);
        wait_for_display_ready(&state, "s", &[0, 1], &mut wait)
            .await
            .unwrap();
        // The lock is free between the wait and the request.
        state.lock().unwrap().session("s").unwrap().display_epoch = 2;
        assert!(matches!(
            subscribe_once_state(&state, "s", &[0, 1], &mut wait).await,
            Err(SubscribeFailure::NotReady)
        ));
        assert!(rx.try_recv().is_err(), "nothing was sent");
    }

    #[tokio::test(start_paused = true)]
    async fn fallback_honors_a_longer_existing_launch_deadline() {
        let state = AppState::default();
        let mut s = session();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        s.sender = Some(tx.clone());
        let (request, _requested) = tokio::sync::oneshot::channel();
        s.request_reconnect = Some(request);
        let start = tokio::time::Instant::now();
        let existing = start + Duration::from_secs(20);
        s.awaiting_initial_window_until = Some(existing);
        assert!(!subscription_failed(&mut s, &tx));
        assert_eq!(s.awaiting_initial_window_until, Some(existing));
        state.lock().unwrap().viewers.insert("s".into(), s);
        wait_for_initial_reconnect(&state, "s").await;
        assert_eq!(start.elapsed(), Duration::from_secs(12));
    }

    #[tokio::test(start_paused = true)]
    async fn initial_timeout_extends_grace_and_waits_past_six_seconds() {
        let state = AppState::default();
        let mut s = session();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        s.sender = Some(tx.clone());
        let (request, _requested) = tokio::sync::oneshot::channel();
        s.request_reconnect = Some(request);
        let start = tokio::time::Instant::now();
        s.awaiting_initial_window_until = Some(start + Duration::from_secs(3));
        assert!(!subscription_failed(&mut s, &tx));
        assert!(s.awaiting_initial_window_until.unwrap() >= start + Duration::from_secs(12));
        state.lock().unwrap().viewers.insert("s".into(), s);
        let resume = async {
            tokio::time::sleep(Duration::from_secs(8)).await;
            let mut inner = state.lock().unwrap();
            let s = inner.session("s").unwrap();
            s.info.state = "connected".into();
            s.notify_display();
        };
        let open = async {
            wait_for_initial_reconnect(&state, "s").await;
            assert_eq!(
                state.lock().unwrap().viewer("s").unwrap().info.state,
                "connected"
            );
            assert_eq!(start.elapsed(), Duration::from_secs(8));
        };
        tokio::join!(open, resume);
    }

    #[tokio::test(start_paused = true)]
    async fn initial_split_waits_past_vdd_probe_but_legacy_is_immediate() {
        for legacy in [true, false] {
            let state = AppState::default();
            let mut s = session();
            if legacy {
                s.info
                    .capabilities
                    .retain(|c| c != tailnet_desk_protocol::EXT_DESKTOP_STATE);
            }
            state.lock().unwrap().viewers.insert("s".into(), s);
            let start = tokio::time::Instant::now();
            let ready = async {
                tokio::time::sleep(Duration::from_millis(650)).await;
                let mut inner = state.lock().unwrap();
                let s = inner.session("s").unwrap();
                s.display_epoch = 1;
                s.display_acked_epoch = 1;
                s.notify_display();
            };
            let open = async {
                wait_for_display_ready(&state, "s", &[0, 1], &mut DisplayWait::new(true))
                    .await
                    .unwrap();
                start.elapsed()
            };
            let (elapsed, ()) = tokio::join!(open, ready);
            assert_eq!(
                elapsed,
                Duration::from_millis(if legacy { 0 } else { 1050 })
            );
        }
    }

    #[test]
    fn a_refused_change_is_tried_again_by_its_code() {
        use ChangeError::{Interrupted, LayoutChanged, LayoutUnavailable, Rejected};
        for (error, again) in [
            (LayoutChanged, true),
            (Rejected(Some(ErrorCode::Unauthorized)), true),
            (Rejected(Some(ErrorCode::CaptureUnavailable)), true),
            (Rejected(Some(ErrorCode::Internal)), false),
            (Rejected(None), false),
            (LayoutUnavailable, false),
            (Interrupted, false),
        ] {
            let text = error.to_string();
            match SubscribeFailure::from(error.clone()) {
                SubscribeFailure::Transient(Transient::Change(kept)) => {
                    assert!(again && kept == error, "{text}");
                }
                SubscribeFailure::Fatal(shown) => assert!(!again && shown == text),
                _ => panic!("{text}"),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn split_opens_closes_and_reopens_after_delayed_capture() {
        let state = AppState::default();
        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let mut s = session();
        s.sender = Some(tx);
        s.display_epoch = 1;
        s.display_acked_epoch = 1;
        state.lock().unwrap().viewers.insert("s".into(), s);
        let mut attempts = Vec::new();
        for ids in [vec![0, 1], vec![0], vec![0, 1]] {
            let start = tokio::time::Instant::now();
            let host = async {
                while let Some(msg) = rx.recv().await {
                    let WireMessage::SessionControl(ControlCommand::SetActiveMonitors {
                        monitor_ids,
                    }) = msg
                    else {
                        continue;
                    };
                    assert_eq!(monitor_ids, ids);
                    attempts.push(tokio::time::Instant::now());
                    assert!(
                        attempts
                            .iter()
                            .filter(|t| t.elapsed() < Duration::from_secs(1))
                            .count()
                            <= 4
                    );
                    let mut inner = state.lock().unwrap();
                    let s = inner.session("s").unwrap();
                    assert_eq!(s.change_ids, monitor_ids);
                    let reply = s.take_change().unwrap();
                    if ids.len() > 1 && start.elapsed() < Duration::from_secs(2) {
                        reply
                            .send(Err(ChangeError::Rejected(Some(
                                ErrorCode::CaptureUnavailable,
                            ))))
                            .unwrap();
                    } else {
                        s.apply_subscription(ids.clone()).unwrap();
                        reply.send(Ok(ids.clone())).unwrap();
                        return;
                    }
                }
            };
            let open = async {
                subscribe_state(
                    &state,
                    "s",
                    &ids,
                    true,
                    |inner| {
                        let s = inner.session("s").unwrap();
                        assert_eq!(s.subscribed, ids);
                        s.install_windows(
                            WindowMonitors::from([("viewer-s-w0".into(), ids.clone())]),
                            ids.clone(),
                        );
                        Ok(())
                    },
                    || panic!("unexpected disconnect"),
                )
                .await
                .unwrap();
            };
            tokio::join!(open, host);
            assert_eq!(
                state
                    .lock()
                    .unwrap()
                    .viewer("s")
                    .unwrap()
                    .info
                    .open_monitor_ids,
                ids
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn initial_subscribe_waits_for_state_barrier_and_retries_transient_rejections() {
        let state = AppState::default();
        let (wire_tx, mut wire_rx) = tokio::sync::mpsc::channel(16);
        let mut s = session();
        s.sender = Some(wire_tx);
        // Simulate an in-flight epoch 1 barrier right after AuthResponse.
        s.display_epoch = 1;
        s.display_acked_epoch = 0;
        s.desktop_held.set(true);
        state.lock().unwrap().viewers.insert("s".into(), s);

        let driver_state = state.clone();
        let host = tokio::spawn(async move {
            // Confirm SetActiveMonitors is held back until the initial StateBarrier ACK.
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(
                wire_rx.try_recv().is_err(),
                "SetActiveMonitors must not race the initial StateBarrier ACK"
            );
            {
                let mut inner = driver_state.lock().unwrap();
                let s = inner.session("s").unwrap();
                s.desktop_held.set(false);
                s.display_acked_epoch = 1;
                s.notify_display();
            }
            let mut set_attempts = 0u8;
            while let Some(msg) = wire_rx.recv().await {
                let WireMessage::SessionControl(ControlCommand::SetActiveMonitors { monitor_ids }) =
                    msg
                else {
                    continue;
                };
                assert_eq!(monitor_ids, [0, 1]);
                set_attempts += 1;
                let mut inner = driver_state.lock().unwrap();
                let s = inner.session("s").unwrap();
                match set_attempts {
                    1 => {
                        // Attempt 1: canceled by racing MonitorLayoutChanged (reset_display).
                        s.reset_display();
                        s.notify_display();
                    }
                    2 => {
                        // Attempt 2: transient CaptureUnavailable from CaptureLoop.
                        let reply = s.take_change().unwrap();
                        let _ = reply.send(Err(ChangeError::Rejected(Some(
                            ErrorCode::CaptureUnavailable,
                        ))));
                    }
                    3 => {
                        // Attempt 3: host accepts [0, 1], then commit succeeds.
                        s.apply_subscription(vec![0, 1]).unwrap();
                        let reply = s.take_change().unwrap();
                        let _ = reply.send(Ok(vec![0, 1]));
                        break;
                    }
                    _ => panic!("unexpected attempt {set_attempts}"),
                }
            }
            set_attempts
        });

        let mut commit_calls = 0u8;
        subscribe_state(
            &state,
            "s",
            &[0, 1],
            true,
            |inner| {
                commit_calls += 1;
                let s = inner.session("s").map_err(SubscribeFailure::Fatal)?;
                if s.subscribed != [0, 1] {
                    return Err(SubscribeFailure::Transient(Transient::WindowsChanged));
                }
                s.install_windows(
                    WindowMonitors::from([("viewer-s-w0".into(), vec![0, 1])]),
                    vec![0, 1],
                );
                Ok(())
            },
            || panic!("must not terminate on transient rejections"),
        )
        .await
        .unwrap();

        assert_eq!(host.await.unwrap(), 3);
        assert_eq!(commit_calls, 1);
        let inner = state.lock().unwrap();
        let s = inner.viewer("s").unwrap();
        assert_eq!(s.subscribed, [0, 1]);
        assert_eq!(s.info.open_monitor_ids, [0, 1]);
    }

    #[tokio::test(start_paused = true)]
    async fn subscribe_retries_commit_window_set_changed_and_stops_when_monitor_disappears() {
        // Case 1: subscribe succeeds, racing layout resets s.subscribed before commit, retry succeeds.
        let state = AppState::default();
        let (wire_tx, mut wire_rx) = tokio::sync::mpsc::channel(16);
        let mut s = session();
        s.sender = Some(wire_tx);
        s.display_epoch = 1;
        s.display_acked_epoch = 1;
        state.lock().unwrap().viewers.insert("s".into(), s);

        let driver = state.clone();
        let host = tokio::spawn(async move {
            let mut count = 0u8;
            while let Some(msg) = wire_rx.recv().await {
                if !matches!(
                    msg,
                    WireMessage::SessionControl(ControlCommand::SetActiveMonitors { .. })
                ) {
                    continue;
                }
                count += 1;
                let mut inner = driver.lock().unwrap();
                let s = inner.session("s").unwrap();
                if count == 1 {
                    // Simulate racing MonitorLayoutChanged(2) resetting s.subscribed right after ACK.
                    s.subscribed = vec![0];
                } else {
                    s.apply_subscription(vec![0, 2]).unwrap();
                }
                let _ = s.take_change().unwrap().send(Ok(vec![0, 2]));
                if count == 2 {
                    break;
                }
            }
            count
        });

        subscribe_state(
            &state,
            "s",
            &[0, 2],
            false,
            |inner| {
                let s = inner.session("s").map_err(SubscribeFailure::Fatal)?;
                if s.subscribed != [0, 2] {
                    return Err(SubscribeFailure::Transient(Transient::WindowsChanged));
                }
                Ok(())
            },
            || panic!("must not terminate"),
        )
        .await
        .unwrap();
        assert_eq!(host.await.unwrap(), 2);

        // Case 2: monitor 2 disappears during MonitorLayoutChanged -> fail immediately without retrying.
        let state2 = AppState::default();
        let (wire_tx2, mut wire_rx2) = tokio::sync::mpsc::channel(16);
        let mut s2 = session();
        s2.sender = Some(wire_tx2);
        s2.display_epoch = 1;
        s2.display_acked_epoch = 1;
        state2.lock().unwrap().viewers.insert("s".into(), s2);

        let driver2 = state2.clone();
        let host2 = tokio::spawn(async move {
            let mut count = 0u8;
            while let Some(msg) = wire_rx2.recv().await {
                if !matches!(
                    msg,
                    WireMessage::SessionControl(ControlCommand::SetActiveMonitors { .. })
                ) {
                    continue;
                }
                count += 1;
                let mut inner = driver2.lock().unwrap();
                let s = inner.session("s").unwrap();
                s.info.monitors.retain(|m| m.id != 2);
                s.reset_display();
                break;
            }
            count
        });

        let err = subscribe_state(
            &state2,
            "s",
            &[0, 2],
            false,
            |_| Ok(()),
            || panic!("must not terminate"),
        )
        .await
        .unwrap_err();
        assert_eq!(err, "Invalid or unsupported monitor selection");
        assert_eq!(host2.await.unwrap(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn initial_launcher_open_waits_for_startup_reconnect_within_grace() {
        let state = AppState::default();
        let mut s = session();
        s.info.state = "reconnecting".into();
        s.awaiting_initial_window_until =
            Some(tokio::time::Instant::now() + Duration::from_secs(10));
        state.lock().unwrap().viewers.insert("s".into(), s);

        let updater = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(600)).await;
            let mut inner = updater.lock().unwrap();
            let s = inner.session("s").unwrap();
            s.info.state = "connected".into();
            s.notify_display();
        });

        wait_for_initial_reconnect(&state, "s").await;
        assert_eq!(
            state.lock().unwrap().viewer("s").unwrap().info.state,
            "connected"
        );
    }
}
