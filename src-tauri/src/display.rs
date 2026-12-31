//! Display management is opt-in. Driver installation never crosses the network.
use crate::{commands::main_only, host::privacy::ExitWait, state::*, transport::blocking};
use std::{
    sync::{Arc, Condvar, LazyLock, Mutex},
    time::Duration,
};
use tailnet_desk_capture::{
    vdd_control::{self, Leftovers},
    VirtualDisplayStatus,
};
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
pub async fn install_virtual_display(
    app: AppHandle,
    window: WebviewWindow,
) -> R<VirtualDisplayStatus> {
    main_only(&window)?;
    blocking(move || {
        crate::settings_access::ensure_settings_allowed(
            &app,
            tailnet_desk_protocol::SettingsOperation::Mutate,
        )?;
        if !interactive() {
            return Err("Interactive desktop unavailable".into());
        }
        let status = if vdd_control::is_process_elevated() {
            vdd_control::install_mtt_vdd_elevated()
        } else {
            let exe =
                std::env::current_exe().map_err(|_| "VDD setup: current executable unavailable")?;
            vdd_control::install_mtt_vdd_via_elevated_helper(&exe)
        }
        .map_err(|e| e.to_string())?;
        installed(status)
    })
    .await
}

const INSTALL_UNVERIFIED: &str =
    "[td:vdd.installUnverified] The installer has finished, but no virtual display driver was found";

/// The installer can end without an error although there is no driver. A driver that only
/// needs a restart is there.
fn installed(status: VirtualDisplayStatus) -> R<VirtualDisplayStatus> {
    match status.driver_state.as_str() {
        "notInstalled" | "enumerationError" => Err(INSTALL_UNVERIFIED.into()),
        _ => Ok(status),
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Change {
    Add(u32, u32, u32),
    Remove(u32),
}

impl Change {
    fn reserve_cleanup(self, cleanup: bool, pending: &'static Cleanups) -> Option<Owed> {
        (cleanup && matches!(self, Self::Add(..))).then(|| pending.owe())
    }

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
    /// Why this is not allowed. A full driver only keeps screens from being added.
    fn refusal(self, info: &crate::state::SessionInfoDto) -> &str {
        match info.vdd_unavailable_reason.as_deref() {
            _ if info.view_only => "policyDisabled",
            Some("noFreeSlot") if matches!(self, Self::Remove(_)) => "displayUnavailable",
            reason => reason.unwrap_or("displayUnavailable"),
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
    fn apply(self, cleanup: bool, cancelled: &dyn Fn() -> bool) -> R<Option<u32>> {
        if !interactive() {
            return Err("Interactive desktop unavailable".into());
        }
        match self {
            Self::Add(w, h, r) => {
                vdd_control::add_session_monitor(w, h, r, false, cleanup, cancelled, None)
                    .map(|added| added.map(|m| m.id))
            }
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
    } else if has(&["driver pipe"]) {
        // It answers again once it has finished what it does.
        "busy"
    } else if has(&[
        "four-display",
        "limit reached",
        "no free",
        "nofreeslot",
        "no unused",
        "no inactive",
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
        "paused" => "Sharing was paused before the result arrived",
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
        // Checked apart from the change, so a locked refusal keeps its own code.
        blocking(move || {
            crate::settings_access::ensure_settings_allowed(
                &app,
                tailnet_desk_protocol::SettingsOperation::Mutate,
            )
        })
        .await?;
        return blocking(move || change.apply(false, &|| false).map(|_| true))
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
            return Err(vdd_error(change.refusal(&session.info)));
        }
        session
            .send(change.message(request.clone(), session.display_epoch))
            .map_err(|_| vdd_error("unavailable"))?;
        session.vdd_request = Some((request.clone(), tx));
    }
    let result = wait_for_vdd(change, rx).await;
    if let Ok(s) = state
        .lock()
        .map_err(|_| vdd_error("unavailable"))?
        .session(&id)
    {
        s.vdd_request.take_if(|(key, _)| key == &request);
    }
    result
}

async fn wait_for_vdd(change: Change, rx: oneshot::Receiver<R<Option<u32>>>) -> R<bool> {
    let limit = match change {
        // Leave room for the final inventory probe and the reply after hotplug.
        Change::Add(..) => vdd_control::ADD_SETTLE_TIME + Duration::from_secs(5),
        Change::Remove(_) => Duration::from_secs(18),
    };
    match tokio::time::timeout(limit, rx).await {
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
pub(crate) struct Temporary(Mutex<Vec<(u32, Owed)>>);
impl Temporary {
    fn add(&self, id: u32, owed: Owed) -> R<()> {
        self.0
            .lock()
            .map_err(|_| "Display ownership unavailable")?
            .push((id, owed));
        Ok(())
    }

    /// For a session that starts: what an earlier one left is on its screen now.
    pub(crate) fn take_over_leftovers(&self) {
        self.take_over(&LEFTOVERS);
    }

    fn take_over(&self, leftovers: &Leftovers<Owed>) {
        let mut ids = self.0.lock().unwrap_or_else(|p| p.into_inner());
        ids.extend(leftovers.take_over());
    }

    /// The output was removed already. A new one can get the same number, and that one
    /// is not ours.
    fn forget(&self, id: u32) {
        let mut ids = self.0.lock().unwrap_or_else(|p| p.into_inner());
        ids.retain(|(known, _)| *known != id);
    }
}

#[cfg(test)]
#[test]
fn an_output_that_was_removed_by_hand_is_not_removed_again() {
    let cleanups: &'static Cleanups = Box::leak(Box::default());
    // Never dropped: that would remove displays of this PC, also when the test fails.
    let [first, resumed] = [(); 2].map(|()| &*Box::leak(Box::<Temporary>::default()));
    first.add(1, cleanups.owe()).unwrap();
    first.add(2, cleanups.owe()).unwrap();
    resumed.add(1, cleanups.owe()).unwrap();
    settle_change(Change::Remove(1), [first, resumed]);
    let known = |list: &Temporary| -> Vec<u32> {
        let ids = list.0.lock().unwrap();
        ids.iter().map(|(id, _)| *id).collect()
    };
    assert_eq!((known(first), known(resumed)), (vec![2], vec![]));
    assert_eq!(*cleanups.owed.lock().unwrap(), 1);
    settle_change(Change::Add(1920, 1080, 60), [first]);
    assert_eq!(known(first), [2]);
}

/// After a change that worked: what the user removed is no longer owed by any session.
fn settle_change<'a>(change: Change, sessions: impl IntoIterator<Item = &'a Temporary>) {
    if let Change::Remove(id) = change {
        for session in sessions {
            session.forget(id);
        }
    }
}
static LEFTOVERS: LazyLock<Leftovers<Owed>> = LazyLock::new(Leftovers::default);

/// A session can end on the lock screen. Its outputs go when the desktop is back, and
/// after its display modes.
fn removable() -> bool {
    interactive() && crate::host::privacy::modes_restored(Duration::ZERO)
}
impl Drop for Temporary {
    fn drop(&mut self) {
        let Ok(ids) = self.0.get_mut() else { return };
        let ids = std::mem::take(ids);
        LEFTOVERS.remove_later(ids, removable, vdd_control::remove_added_monitor);
    }
}

/// Counts temporary outputs that still have to be removed. The removal runs on its own
/// thread, which ends with the process, so exit has to wait for it.
#[derive(Default)]
pub(crate) struct Cleanups {
    owed: Mutex<usize>,
    done: Condvar,
}
/// One output still to be removed; dropping it settles the count.
pub(crate) struct Owed(&'static Cleanups);
impl Drop for Owed {
    fn drop(&mut self) {
        *self.0.owed.lock().unwrap_or_else(|p| p.into_inner()) -= 1;
        self.0.done.notify_all();
    }
}
impl Cleanups {
    pub(crate) const fn new() -> Self {
        Self {
            owed: Mutex::new(0),
            done: Condvar::new(),
        }
    }

    pub(crate) fn owe(&'static self) -> Owed {
        *self.owed.lock().unwrap_or_else(|p| p.into_inner()) += 1;
        Owed(self)
    }

    fn count(&self) -> usize {
        *self.owed.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Returns false if something was still left at the timeout.
    pub(crate) fn wait(&self, timeout: Duration) -> bool {
        let owed = self.owed.lock().unwrap_or_else(|p| p.into_inner());
        let (owed, _) = self
            .done
            .wait_timeout_while(owed, timeout, |n| *n > 0)
            .unwrap_or_else(|p| p.into_inner());
        *owed == 0
    }
}
static CLEANUPS: Cleanups = Cleanups::new();
static EXIT_WAIT: ExitWait = ExitWait::new();

/// Call after the sessions have ended, right before the process does. Signing out comes
/// here twice, for the end of the Windows session and for the exit, and waits once.
pub(crate) fn wait_for_cleanup() {
    // Removing one output waits up to 5 s for Windows to settle.
    let limit = Duration::from_secs(8);
    let begun = std::time::Instant::now();
    let owed = CLEANUPS.count();
    wait_at_exit(&EXIT_WAIT, &CLEANUPS, &LEFTOVERS, limit, removable);
    // If an output stays on after signing out, this tells why nothing waited for it.
    tracing::info!(
        desktop = ?query_active_input_desktop(),
        modes_restored = crate::host::privacy::modes_restored(Duration::ZERO),
        owed_before = owed,
        owed = CLEANUPS.count(),
        elapsed_ms = begun.elapsed().as_millis() as u64,
        "waited for temporary virtual displays"
    );
}

fn wait_at_exit(
    exit: &ExitWait,
    cleanups: &Cleanups,
    leftovers: &Leftovers<Owed>,
    limit: Duration,
    ready: impl Fn() -> bool,
) {
    loop {
        let left = exit.left(limit);
        // On a locked PC, or when the display modes are stuck, none can be removed.
        if !leftovers.wait(left, &ready) {
            return;
        }
        // One that is still being created is owed, but not in that list yet.
        let left = exit.left(limit);
        let settled = cleanups.wait(left.min(Duration::from_millis(20)));
        if settled || left.is_zero() || !ready() {
            return;
        }
    }
}

#[cfg(test)]
#[test]
fn only_temporary_adds_reserve_cleanup_before_the_driver_returns() {
    let pending: &'static Cleanups = Box::leak(Box::default());
    let add = Change::Add(1920, 1080, 60);
    assert!(add.reserve_cleanup(false, pending).is_none());
    assert!(Change::Remove(1).reserve_cleanup(true, pending).is_none());
    let creating = add.reserve_cleanup(true, pending).unwrap();
    assert_eq!(pending.count(), 1);
    // A failed add releases the reservation without queuing a removal.
    drop(creating);
    assert_eq!(pending.count(), 0);
}

#[cfg(test)]
#[test]
fn signing_out_waits_only_once_for_temporary_outputs() {
    let cleanups: &'static Cleanups = Box::leak(Box::default());
    let exit = ExitWait::new();
    let left = cleanups.owe();
    let leftovers = Leftovers::default();
    let begun = std::time::Instant::now();
    for _ in 0..3 {
        let limit = Duration::from_millis(400);
        wait_at_exit(&exit, cleanups, &leftovers, limit, || true);
    }
    assert!(begun.elapsed() >= Duration::from_millis(400));
    assert!(begun.elapsed() < Duration::from_millis(800));
    drop(left);
}

#[cfg(test)]
#[test]
fn exit_waits_only_for_outputs_that_can_be_removed() {
    let cleanups: &'static Cleanups = Box::leak(Box::default());
    let leftovers = Leftovers::default();
    let wait = |ready: bool| {
        let begun = std::time::Instant::now();
        let limit = Duration::from_secs(20);
        wait_at_exit(&ExitWait::new(), cleanups, &leftovers, limit, || ready);
        begun.elapsed()
    };
    // The PC is locked, and the owner may be away for hours.
    leftovers.remove_later(vec![(1, cleanups.owe())], || false, |_| true);
    assert!(wait(false) < Duration::from_secs(10));
    drop(leftovers.take_over());

    // This one gets into the list only after the exit has begun.
    let created = cleanups.owe();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(100));
            leftovers.remove_later(vec![(2, created)], || true, |_| true);
        });
        assert!(wait(true) < Duration::from_secs(10));
        assert!(cleanups.wait(Duration::ZERO), "left before it was removed");
    });
}

#[cfg(test)]
#[test]
fn exit_waits_until_temporary_outputs_are_removed() {
    use std::sync::atomic::{AtomicU32, Ordering};
    let cleanups: &'static Cleanups = Box::leak(Box::default());
    assert!(cleanups.wait(Duration::ZERO), "nothing to remove");

    let removed = Arc::new(AtomicU32::new(0));
    let ids = vec![(1, cleanups.owe()), (2, cleanups.owe())];
    assert!(!cleanups.wait(Duration::from_millis(10)), "still in use");
    let seen = Arc::clone(&removed);
    let any = || true;
    let leftovers = Leftovers::default();
    leftovers.remove_later(ids, any, move |_| {
        std::thread::sleep(Duration::from_millis(100));
        seen.fetch_add(1, Ordering::SeqCst);
        true
    });
    assert!(cleanups.wait(Duration::from_secs(10)));
    assert_eq!(removed.load(Ordering::SeqCst), 2);

    // A removal that hangs must not keep the app from closing.
    let (release, hang) = std::sync::mpsc::channel::<()>();
    leftovers.remove_later(vec![(3, cleanups.owe())], any, move |_| {
        let _ = hang.recv();
        true
    });
    assert!(!cleanups.wait(Duration::from_millis(50)));
    drop(release);
    assert!(cleanups.wait(Duration::from_secs(10)));

    // The PC is locked. The next session takes the output over and still owes it.
    let locked = || false;
    leftovers.remove_later(vec![(4, cleanups.owe())], locked, |_| {
        panic!("removed under the new session")
    });
    let next = Temporary::default();
    next.take_over(&leftovers);
    let kept = std::mem::take(&mut *next.0.lock().unwrap());
    assert_eq!(kept.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [4]);
    assert!(!cleanups.wait(Duration::ZERO));
    drop(kept);
    assert!(cleanups.wait(Duration::ZERO));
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
    let (op, owed, owner) = {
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
        // Register before shutdown can take the session and observe no pending work.
        let owed = op.reserve_cleanup(cleanup, &CLEANUPS);
        (op, owed, Arc::clone(&s.temporary))
    };
    let added = op.apply(owed.is_some(), &|| origin.is_closed())?;
    if matches!(op, Change::Remove(_)) {
        // The session can have ended meanwhile, and its list can belong to the next one.
        let inner = state.lock().ok();
        let next = inner.as_ref().and_then(|inner| inner.incoming.as_ref());
        let next = next.map(|s| &*s.temporary);
        settle_change(op, next.into_iter().chain([&*owner]));
    }
    if let (Some(owed), Some(mid)) = (owed, added) {
        // The session can have ended meanwhile, and the next one shows the output now.
        let inner = state.lock().ok();
        let next = inner.as_ref().and_then(|inner| inner.incoming.as_ref());
        next.map_or(&owner, |s| &s.temporary).add(mid, owed)?;
    }
    Ok(added)
}

#[cfg(test)]
#[test]
fn a_refused_removal_is_not_blamed_on_a_full_driver() {
    let (add, remove) = (Change::Add(1920, 1080, 60), Change::Remove(1));
    let mut info = crate::transport::test_session().info;
    info.vdd_unavailable_reason = Some("noFreeSlot".into());
    assert_eq!(add.refusal(&info), "noFreeSlot");
    assert_eq!(remove.refusal(&info), "displayUnavailable");
    info.vdd_unavailable_reason = Some("restartRequired".into());
    assert_eq!(remove.refusal(&info), "restartRequired");
    info.vdd_unavailable_reason = None;
    assert_eq!(remove.refusal(&info), "displayUnavailable");
    // Also while the driver does not answer for a moment: then the host gives no reason.
    assert_eq!(add.refusal(&info), "displayUnavailable");
    info.view_only = true;
    assert_eq!(add.refusal(&info), "policyDisabled");
}

#[cfg(test)]
#[test]
fn an_installation_without_a_driver_is_not_reported_as_done() {
    let after = |state: &str| {
        let mut status: VirtualDisplayStatus = serde_json::from_value(serde_json::json!({
            "detected": false, "driverName": null, "displayCount": 1, "headlessDetected": false
        }))
        .unwrap();
        status.driver_state = state.into();
        installed(status)
    };
    for state in ["ready", "restartRequired"] {
        assert_eq!(after(state).unwrap().driver_state, state);
    }
    for state in ["notInstalled", "enumerationError"] {
        assert_eq!(after(state).unwrap_err(), INSTALL_UNVERIFIED);
    }
}

#[cfg(test)]
#[test]
fn vdd_codes_are_allowlisted() {
    for (error, code) in [
        ("MttVDD is not installed", "notInstalled"),
        ("MttVDD four-display limit reached", "noFreeSlot"),
        ("no available inactive MttVDD path or driver pipe", "busy"),
        ("MttVDD pipe unavailable or busy", "busy"),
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
    let add = Change::Add(1920, 1080, 60);
    let remove = Change::Remove(1);
    let (tx, rx) = oneshot::channel();
    tx.send(Ok(None)).unwrap();
    assert!(wait_for_vdd(remove, rx).await.unwrap());
    let (tx, rx) = oneshot::channel();
    tx.send(Err("noFreeSlot".into())).unwrap();
    assert_eq!(
        wait_for_vdd(add, rx).await.unwrap_err(),
        vdd_error("noFreeSlot")
    );
    assert!(vdd_error("paused").starts_with("[td:vdd.paused]"));
    let (tx, rx) = oneshot::channel();
    drop(tx);
    assert!(wait_for_vdd(add, rx)
        .await
        .unwrap_err()
        .starts_with("[td:vdd.unavailable]"));
    let (tx, rx) = oneshot::channel();
    let reply = async move {
        tokio::time::sleep(vdd_control::ADD_SETTLE_TIME + Duration::from_millis(100)).await;
        tx.send(Ok(Some(1))).unwrap();
    };
    let (result, ()) = tokio::join!(wait_for_vdd(add, rx), reply);
    assert!(result.unwrap());
    for change in [add, remove] {
        let (_tx, rx) = oneshot::channel();
        assert_eq!(
            wait_for_vdd(change, rx).await.unwrap_err(),
            vdd_error("timeout")
        );
    }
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
