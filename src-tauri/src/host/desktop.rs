//! The control reader stays alive while capture is suspended. Only this supervisor
//! changes epochs. Subscription ACKs can change the active set within one epoch.
use super::*;
use crate::display::{can_probe, perform, Request};
use tailnet_desk_capture::{probe_display_inventory, VirtualDisplayStatus};

#[derive(Clone, Debug)]
pub(super) struct SessionSnapshot {
    pub epoch: u64,
    pub desktop: DesktopKind,
    pub monitors: Vec<MonitorInfo>,
    pub active_ids: Vec<u32>,
}
impl SessionSnapshot {
    pub fn initial(info: &SessionInfoDto) -> Self {
        Self {
            epoch: 0,
            desktop: DesktopKind::Default,
            monitors: info.monitors.clone(),
            active_ids: info.open_monitor_ids.clone(),
        }
    }
    fn updated(&self, desktop: DesktopKind, monitors: Vec<MonitorInfo>) -> R<Self> {
        validate_monitors(&monitors)?;
        let mut active_ids = self.active_ids.clone();
        active_ids.retain(|id| monitors.iter().any(|m| m.id == *id));
        if active_ids.is_empty() {
            if let Some(m) = monitors
                .iter()
                .find(|m| m.is_primary)
                .or_else(|| monitors.first())
            {
                active_ids.push(m.id);
            }
        }
        Ok(Self {
            epoch: self.epoch.checked_add(1).ok_or("Display epoch exhausted")?,
            desktop,
            monitors,
            active_ids,
        })
    }
}

pub(super) fn apply_subscription(
    app: &AppHandle,
    id: &str,
    epoch: u64,
    ids: Vec<u32>,
    snapshot: &watch::Sender<Arc<SessionSnapshot>>,
) -> R<()> {
    let current = snapshot.borrow().clone();
    if current.epoch != epoch || current.desktop != DesktopKind::Default {
        return Ok(());
    }
    let state = app.state::<AppState>();
    let mut inner = state.lock()?;
    let session = inner.session(id)?;
    if session.desktop_held.get() {
        return Ok(());
    }
    session.apply_subscription(ids.clone())?;
    session.info.open_monitor_ids = ids.clone();
    snapshot.send_modify(|v| Arc::make_mut(v).active_ids = ids);
    Ok(())
}

// Initial inventory plus three bounded retries for transient enumeration errors.
// A successful inventory decides once. Never retry an actual driver mutation.
#[derive(Clone, Copy)]
struct HeadlessAuto(u8);
impl HeadlessAuto {
    fn new(headless: bool) -> Self {
        Self(if headless { 4 } else { 0 })
    }
    fn observe(&mut self, driver: &str, outputs: u32) -> bool {
        if self.0 == 0 {
            return false;
        }
        if driver == "enumerationError" {
            self.0 -= 1;
            return false;
        }
        self.0 = 0;
        driver == "ready" && outputs == 0
    }
}

// Never block the packet or desktop loops on display driver calls.
pub(super) async fn manage(
    app: &AppHandle,
    info: &SessionInfoDto,
    mut requests: mpsc::Receiver<Request>,
    inventory: watch::Sender<Option<VirtualDisplayStatus>>,
    responses: mpsc::Sender<WireMessage>,
    refresh: Arc<std::sync::atomic::AtomicBool>,
) -> R<()> {
    let mut auto = HeadlessAuto::new(info.monitors.is_empty());
    let mut tick = tokio::time::interval(Duration::from_secs(3));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let request = tokio::select! {
            _=tick.tick()=>None,
            request=requests.recv()=>Some(request.ok_or("Session ended")?),
        };
        if request.is_none() && query_active_input_desktop().ok() != Some(DesktopKind::Default) {
            continue;
        }
        let state = app.state::<AppState>().inner().clone();
        let id = info.session_id.clone();
        let request_id = request.as_ref().map(|r| r.request_id.clone());
        let origin = responses.clone();
        let force_layout = refresh.clone();
        let (result, status, updated) = blocking(move || {
            if !can_probe(&state, &id, &origin, request.as_ref()) {
                return Ok((Err("Display change unavailable".into()), None, auto));
            }
            let initial = probe_display_inventory();
            if !can_probe(&state, &id, &origin, request.as_ref()) {
                return Ok((Err("Display change unavailable".into()), None, auto));
            }
            if request.is_none() && !auto.observe(&initial.driver_state, initial.display_count) {
                return Ok((Ok(None), Some(initial), auto));
            }
            let result = perform(&state, &id, &origin, request.as_ref());
            if result.is_ok() {
                // Refresh on the capture thread to preserve its per-session output IDs.
                force_layout.store(true, std::sync::atomic::Ordering::Release);
            }
            let status = can_probe(&state, &id, &origin, None).then(probe_display_inventory);
            Ok((result, status, auto))
        })
        .await?;
        auto = updated;
        if let Some(status) = status {
            inventory.send_replace(Some(status));
        }
        if let Some(request_id) = request_id {
            responses
                .send(WireMessage::VirtualDisplayResult {
                    request_id,
                    ok: result.is_ok(),
                    code: result
                        .as_ref()
                        .err()
                        .map(|e| crate::display::classify_vdd_error(e).into()),
                    monitor_id: result.ok().flatten(),
                })
                .await
                .map_err(|_| "Session ended")?;
        }
    }
}

#[derive(Default, PartialEq)]
struct Permissions {
    managed: Vec<u32>,
    add: bool,
    remove: bool,
    reason: Option<&'static str>,
}

fn unavailable(
    driver: &str,
    allowed: bool,
    can_manage: bool,
    slots: usize,
) -> Option<&'static str> {
    match driver {
        "notInstalled" => Some("notInstalled"),
        "restartRequired" => Some("restartRequired"),
        "ready" if !allowed => Some("policyDisabled"),
        "ready" if !can_manage || slots >= 4 => Some("noFreeSlot"),
        "ready" => None,
        _ => Some("enumerationError"),
    }
}

fn permissions(
    status: Option<&VirtualDisplayStatus>,
    monitors: &[MonitorInfo],
    allowed: bool,
) -> Permissions {
    let Some(status) = status else {
        return Permissions {
            reason: Some("enumerationError"),
            ..Default::default()
        };
    };
    let reason = unavailable(
        &status.driver_state,
        allowed,
        status.can_manage,
        status.managed_monitor_ids.len(),
    );
    if status.driver_state != "ready" {
        return Permissions {
            reason,
            ..Default::default()
        };
    }
    let managed: Vec<_> = status
        .managed_monitor_ids
        .iter()
        .copied()
        .filter(|id| monitors.iter().any(|m| m.id == *id))
        .collect();
    let permit = allowed && status.can_manage;
    Permissions {
        reason,
        add: reason.is_none(),
        remove: permit
            && monitors
                .iter()
                .any(|m| managed.contains(&m.id) && !m.is_primary),
        managed,
    }
}

#[derive(Default)]
struct Stability(u8);
impl Stability {
    fn observe(&mut self, current: DesktopKind, observed: DesktopKind) -> DesktopKind {
        if observed != DesktopKind::Default || current == DesktopKind::Default {
            self.0 = 0;
            return observed;
        }
        self.0 = self.0.saturating_add(1);
        if self.0 >= 2 {
            DesktopKind::Default
        } else {
            current
        }
    }
}

pub(super) struct Supervisor<'a> {
    pub app: &'a AppHandle,
    pub info: &'a SessionInfoDto,
    pub input: &'a HostSessionGuard,
    pub responses: mpsc::Sender<WireMessage>,
    pub snapshot: watch::Sender<Arc<SessionSnapshot>>,
    pub layouts: watch::Receiver<Vec<MonitorInfo>>,
    pub inventory: watch::Receiver<Option<VirtualDisplayStatus>>,
}

fn begin_hold(state: &AppState, id: &str, next: &SessionSnapshot) -> R<()> {
    {
        let mut inner = state.lock()?;
        let s = inner.session(id)?;
        s.host_display.disable("secureDesktop");
        s.info.host_curtain_active = false;
        s.desktop_held.set(true);
        s.display_epoch = next.epoch;
        s.info.active_desktop = next.desktop;
        s.info.display_state = "desktopHeld".into();
        s.info.can_add_virtual_display = false;
        s.info.can_remove_virtual_display = false;
        s.revoke_clipboard();
    }
    state.transfers.stop_session(id);
    Ok(())
}

impl Supervisor<'_> {
    pub async fn run(mut self) -> R<()> {
        let state = self.app.state::<AppState>();
        let mut stable = Stability::default();
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let dynamic = negotiated(self.info, EXT_VIRTUAL_DISPLAY);
        let mut previous = Permissions::default();
        let mut blocked = false;
        let queue = PendingReleaseQueue::for_process();
        let mut input_epoch = 0;
        let mut last_barrier = Instant::now();
        let mut last_keepalive = Instant::now();
        loop {
            tick.tick().await;
            if last_keepalive.elapsed() >= Duration::from_secs(25) {
                tailnet_desk_input::keep_display_awake();
                last_keepalive = Instant::now();
            }
            let old = self.snapshot.borrow().clone();
            let observed = if old.desktop == DesktopKind::Default && !queue.is_empty() {
                // A deferred release may outlive a switch shorter than one tick.
                DesktopKind::Unknown
            } else {
                query_active_input_desktop().unwrap_or(DesktopKind::Unknown)
            };
            let desktop = stable.observe(old.desktop, observed);
            let held = desktop != DesktopKind::Default;
            let transition = desktop != old.desktop;
            if transition && desktop == DesktopKind::ScreenSaver {
                tailnet_desk_input::wake_console_display(false);
            }
            if held && !transition {
                continue;
            }
            let elevated = !held && tailnet_desk_input::is_foreground_elevated();
            // Refresh-rate-only switches leave the monitor rectangles unchanged.
            let (monitors, forced) = if !held && dynamic {
                let layout = self.layouts.borrow_and_update();
                (layout.clone(), layout.has_changed())
            } else {
                (old.monitors.clone(), false)
            };
            let allowed = {
                let inner = state.lock()?;
                inner.prefs.allow_remote_vdd_control
                    && inner.host_session().is_some_and(|s| !s.view_only)
            };
            let policy = if held {
                Permissions::default()
            } else {
                permissions(self.inventory.borrow().as_ref(), &monitors, allowed)
            };
            let layout = dynamic
                && !held
                && (forced || monitors != old.monitors || previous != policy || transition);
            if !transition && !layout && elevated == blocked {
                // A short desktop switch can overlap the only ACK without spanning two ticks.
                if !held
                    && last_barrier.elapsed() >= Duration::from_secs(1)
                    && state
                        .lock()?
                        .session(&self.info.session_id)?
                        .desktop_held
                        .get()
                {
                    self.responses
                        .send(WireMessage::StateBarrier { epoch: old.epoch })
                        .await
                        .map_err(|_| "Session ended")?;
                    last_barrier = Instant::now();
                }
                continue;
            }
            let boundary = transition || layout;
            let next = if boundary {
                Arc::new(old.updated(desktop, monitors)?)
            } else {
                old.clone()
            };
            // Revoke local access immediately, even if the wire response queue is full.
            if held {
                begin_hold(&state, &self.info.session_id, &next)?;
                self.snapshot.send_replace(next.clone());
                let _ = self.input.with_input(|i| i.release_all_stuck_keys());
            }
            // Reserve the entire transition outside the session lock. No partial publication.
            let capacity = 1 + usize::from(layout) + usize::from(boundary && !held);
            let mut permits = self
                .responses
                .reserve_many(capacity)
                .await
                .map_err(|_| "Session ended")?;
            if !Arc::ptr_eq(if held { &next } else { &old }, &self.snapshot.borrow()) {
                continue;
            }
            let mut send = |msg| -> R<()> {
                permits.next().ok_or("Missing display permit")?.send(msg);
                Ok(())
            };
            if transition && !held {
                // Retry only the previous owner's releases, before advancing the input generation.
                if queue.retry_pending_for_epoch(input_epoch).is_err() || !queue.is_empty() {
                    continue;
                }
                input_epoch = next.epoch;
                queue.set_desktop_epoch(input_epoch);
            }
            let info = {
                let mut inner = state.lock()?;
                let s = inner.session(&self.info.session_id)?;
                if boundary && !held {
                    s.desktop_held.set(true);
                    s.display_epoch = next.epoch;
                    s.revoke_clipboard();
                    s.subscribed = next.active_ids.clone();
                }
                s.info.active_desktop = desktop;
                if layout {
                    s.host_display.update_layout(&next.monitors);
                    s.info.host_curtain_active = s.host_display.active();
                }
                s.info.monitors = next.monitors.clone();
                s.info.open_monitor_ids = next.active_ids.clone();
                s.info.active_monitor_id = next.active_ids.first().copied().unwrap_or_default();
                s.info.uipi_blocked = elevated;
                s.info.display_state = if held {
                    "desktopHeld"
                } else if next.monitors.is_empty() {
                    "waitingDisplay"
                } else {
                    "ready"
                }
                .into();
                s.info.can_add_virtual_display = policy.add;
                s.info.vdd_unavailable_reason = policy.reason.map(str::to_owned);
                s.info.can_remove_virtual_display = policy.remove;
                s.info.managed_virtual_ids = policy.managed.clone();
                s.info.clone()
            };
            if !held && (boundary || elevated) {
                // The scoped injector queues unreleaseable keys, and checks desktop and logon on every UP.
                let _ = self.input.with_input(|i| i.release_all_stuck_keys());
            }
            send(WireMessage::DesktopStateChanged {
                epoch: next.epoch,
                desktop,
                controllable: !held && !elevated && !next.active_ids.is_empty(),
                uipi_blocked: elevated,
            })?;
            if layout {
                send(WireMessage::MonitorLayoutChanged {
                    epoch: next.epoch,
                    monitors: next.monitors.clone(),
                    active_ids: next.active_ids.clone(),
                    availability: if next.active_ids.is_empty() {
                        DisplayAvailability::WaitingDisplay
                    } else {
                        DisplayAvailability::Ready
                    },
                    managed_ids: policy.managed.clone(),
                    can_add_virtual: policy.add,
                    vdd_unavailable_reason: info.vdd_unavailable_reason.clone(),
                    can_remove_virtual: policy.remove,
                })?;
            }
            if boundary && !held {
                send(WireMessage::StateBarrier { epoch: next.epoch })?;
                last_barrier = Instant::now();
            }
            if boundary && !held {
                self.snapshot.send_replace(next);
            }
            blocked = elevated;
            previous = policy;
            session_changed(self.app, &info);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vdd_reasons_distinguish_driver_policy_and_capacity() {
        for driver in ["notInstalled", "restartRequired", "enumerationError"] {
            assert_eq!(unavailable(driver, true, false, 0), Some(driver));
        }
        assert_eq!(
            permissions(None, &[], true).reason,
            Some("enumerationError")
        );
        assert_eq!(unavailable("ready", false, true, 0), Some("policyDisabled"));
        assert_eq!(unavailable("ready", true, false, 0), Some("noFreeSlot"));
        assert_eq!(unavailable("ready", true, true, 4), Some("noFreeSlot"));
        assert_eq!(unavailable("ready", true, true, 3), None);
    }

    #[test]
    fn transient_inventory_failure_keeps_one_headless_attempt() {
        let mut auto = HeadlessAuto::new(true);
        assert!(!auto.observe("enumerationError", 0));
        assert!(auto.observe("ready", 0));
        assert!(!auto.observe("ready", 0));
        let mut auto = HeadlessAuto::new(true);
        assert!(!auto.observe("enumerationError", 0));
        assert!(!auto.observe("ready", 1));
        assert!(!auto.observe("ready", 0));
        let mut auto = HeadlessAuto::new(true);
        for _ in 0..4 {
            assert!(!auto.observe("enumerationError", 0));
        }
        assert!(!auto.observe("ready", 0));
        assert!(!HeadlessAuto::new(false).observe("ready", 0));
    }

    #[tokio::test]
    async fn hold_revokes_access_before_waiting_for_response_capacity() {
        let state = AppState::default();
        let info = super::super::tests::sample_info();
        let mut next = SessionSnapshot::initial(&info);
        next.epoch = 8;
        next.desktop = DesktopKind::Winlogon;
        let (stop, _) = oneshot::channel();
        state.lock().unwrap().incoming = Some(Session::new(info, None, stop));
        let (tx, _rx) = mpsc::channel(1);
        tx.try_send(WireMessage::Pong { timestamp_ms: 0 }).unwrap();
        begin_hold(&state, "host", &next).unwrap();
        assert!(tx.try_reserve().is_err());
        let inner = state.lock().unwrap();
        let s = inner.incoming.as_ref().unwrap();
        assert!(s.desktop_held.get() && !s.allows_input());
        assert_eq!(s.info.active_desktop, DesktopKind::Winlogon);
        assert_eq!(s.display_epoch, 8);
        assert_eq!(s.clipboard_epoch, 1);
    }
    #[test]
    fn two_defaults_are_required_after_every_hold() {
        let mut gate = Stability::default();
        let mut d = DesktopKind::Default;
        for observed in [
            DesktopKind::Winlogon,
            DesktopKind::Default,
            DesktopKind::Unknown,
            DesktopKind::Default,
        ] {
            d = gate.observe(d, observed);
            assert_ne!(d, DesktopKind::Default);
        }
        assert_eq!(gate.observe(d, DesktopKind::Default), DesktopKind::Default);
    }
    #[test]
    fn headless_layout_recovers_and_retires_removed_output() {
        use tailnet_desk_capture::{FrameSource, MockFrameSource};
        let initial = SessionSnapshot {
            epoch: 3,
            desktop: DesktopKind::Default,
            monitors: vec![],
            active_ids: vec![],
        };
        let monitors = MockFrameSource::new(32, 32).list_monitors().unwrap();
        let ready = initial
            .updated(DesktopKind::Default, monitors.clone())
            .unwrap();
        assert_eq!(ready.active_ids, vec![monitors[0].id]);
        let empty = ready.updated(DesktopKind::Default, vec![]).unwrap();
        assert!(empty.active_ids.is_empty());
        assert_eq!(empty.epoch, 5);
    }
}
