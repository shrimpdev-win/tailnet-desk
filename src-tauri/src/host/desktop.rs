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

/// False while the viewer still has to confirm the current layout. Nothing changed then.
pub(super) fn apply_subscription(
    state: &AppState,
    id: &str,
    epoch: u64,
    ids: Vec<u32>,
    snapshot: &watch::Sender<Arc<SessionSnapshot>>,
) -> R<bool> {
    let current = snapshot.borrow().clone();
    if current.epoch != epoch || current.desktop != DesktopKind::Default {
        return Ok(false);
    }
    let mut inner = state.lock()?;
    let session = inner.session(id)?;
    if session.desktop_held.get() {
        return Ok(false);
    }
    session.apply_subscription(ids.clone())?;
    session.info.open_monitor_ids = ids.clone();
    snapshot.send_modify(|v| Arc::make_mut(v).active_ids = ids);
    Ok(true)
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

/// `busy`: the driver does not answer for a moment. No viewer knows a word for that here, and
/// one that it does not know would cost it the whole layout, so it gets none.
fn unavailable(
    driver: &str,
    allowed: bool,
    can_add: bool,
    busy: bool,
    slots: usize,
) -> Option<&'static str> {
    match driver {
        "notInstalled" => Some("notInstalled"),
        "restartRequired" => Some("restartRequired"),
        "ready" if !allowed => Some("policyDisabled"),
        "ready" if slots >= 4 || !can_add && !busy => Some("noFreeSlot"),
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
        status.can_add,
        status.add_unavailable_reason.as_deref() == Some("busy"),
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
    Permissions {
        reason,
        add: status.can_add && reason.is_none(),
        remove: allowed
            && status.can_remove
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

/// The desktop that Windows shows now. A release that Windows refused on the normal desktop is
/// no change of the desktop: that would let go of every other key the viewer holds. It is
/// tried again instead.
fn observe(
    current: DesktopKind,
    queue: &PendingReleaseQueue,
    retry: impl FnOnce(&PendingReleaseQueue),
    query: impl FnOnce() -> DesktopKind,
) -> DesktopKind {
    if current == DesktopKind::Default && !queue.is_empty() {
        retry(queue);
    }
    query()
}

pub(super) struct Supervisor<'a> {
    pub app: &'a AppHandle,
    pub info: &'a SessionInfoDto,
    pub input: &'a HostSessionGuard,
    pub responses: mpsc::Sender<WireMessage>,
    pub snapshot: watch::Sender<Arc<SessionSnapshot>>,
    pub layouts: watch::Receiver<Vec<MonitorInfo>>,
    pub inventory: watch::Receiver<Option<VirtualDisplayStatus>>,
    /// The viewer came back to a session with screens to restore.
    pub resumed: bool,
}

pub(super) fn begin_hold(state: &AppState, id: &str, next: &SessionSnapshot) -> R<()> {
    {
        let mut inner = state.lock()?;
        let s = inner.session(id)?;
        s.host_display.disable("secureDesktop");
        s.info.host_curtain_active = false;
        s.leave_desktop();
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

/// The queue belongs to the whole process, and a new epoch drops what is in it. So only the
/// session that is still there may start one: the keys may already be those of the next.
fn advance_input(state: &AppState, id: &str, queue: &PendingReleaseQueue, epoch: u64) -> R<()> {
    // A session can neither end nor begin under this lock.
    let mut inner = state.lock()?;
    inner.session(id)?;
    queue.set_desktop_epoch(epoch);
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct SupervisorUpdate {
    topology_changed: bool,
    layout: bool,
    boundary: bool,
    send_desktop: bool,
    send_barrier: bool,
}

#[allow(clippy::too_many_arguments)]
fn classify_update(
    dynamic: bool,
    held: bool,
    transition: bool,
    forced: bool,
    monitors_changed: bool,
    uipi_changed: bool,
    has_inventory: bool,
    policy_changed: bool,
) -> Option<SupervisorUpdate> {
    let topology_changed = dynamic && !held && (forced || monitors_changed || transition);
    let policy_update = dynamic && !held && has_inventory && policy_changed;
    let layout = topology_changed || policy_update;
    if !transition && !layout && !uipi_changed {
        return None;
    }
    let boundary = transition || topology_changed;
    let send_desktop = boundary || uipi_changed;
    let send_barrier = boundary && !held;
    Some(SupervisorUpdate {
        topology_changed,
        layout,
        boundary,
        send_desktop,
        send_barrier,
    })
}

/// Refresh-rate-only switches leave the monitor rectangles unchanged. The capture
/// thread then only marks the layout, and that mark has to reach the viewer.
#[derive(Default)]
struct LayoutMark(bool);
impl LayoutMark {
    // An update can be abandoned after this read, so the mark stays until `sent`.
    fn read(
        &mut self,
        layouts: &mut watch::Receiver<Vec<MonitorInfo>>,
    ) -> (Vec<MonitorInfo>, bool) {
        let layout = layouts.borrow_and_update();
        self.0 |= layout.has_changed();
        (layout.clone(), self.0)
    }

    fn sent(&mut self) {
        self.0 = false;
    }
}

fn layout_message(next: &SessionSnapshot, policy: &Permissions) -> WireMessage {
    WireMessage::MonitorLayoutChanged {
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
        vdd_unavailable_reason: policy.reason.map(str::to_owned),
        can_remove_virtual: policy.remove,
    }
}

fn publish_barrier(
    snapshot: &watch::Sender<Arc<SessionSnapshot>>,
    next: Arc<SessionSnapshot>,
    send: impl FnOnce(WireMessage) -> R<()>,
) -> R<()> {
    let epoch = next.epoch;
    snapshot.send_replace(next);
    send(WireMessage::StateBarrier { epoch })
}

impl Supervisor<'_> {
    pub async fn run(mut self) -> R<()> {
        let state = self.app.state::<AppState>();
        let mut stable = Stability::default();
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let dynamic = negotiated(self.info, EXT_VIRTUAL_DISPLAY);
        let mut previous: Option<Permissions> = None;
        let mut blocked = false;
        let queue = PendingReleaseQueue::for_process();
        let mut input_epoch = 0;
        let mut mark = LayoutMark::default();
        let mut last_barrier = Instant::now();
        let mut last_keepalive = Instant::now();
        if self.resumed {
            // A returning viewer selects its screens only after a barrier. Without
            // a change on this desktop nothing else would send one.
            let epoch = self.snapshot.borrow().epoch;
            self.responses
                .send(WireMessage::StateBarrier { epoch })
                .await
                .map_err(|_| "Session ended")?;
        }
        loop {
            tick.tick().await;
            if last_keepalive.elapsed() >= Duration::from_secs(25) {
                tailnet_desk_input::keep_display_awake();
                last_keepalive = Instant::now();
            }
            let old = self.snapshot.borrow().clone();
            let observed = observe(
                old.desktop,
                &queue,
                |queue| {
                    let _ = queue.retry_pending_for_epoch(input_epoch);
                },
                || query_active_input_desktop().unwrap_or(DesktopKind::Unknown),
            );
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
            if !held && !elevated {
                tailnet_desk_input::let_go_of_unheard_keys();
            }
            let (monitors, forced) = if !held && dynamic {
                mark.read(&mut self.layouts)
            } else {
                (old.monitors.clone(), false)
            };
            let allowed = {
                let inner = state.lock()?;
                inner.prefs.allow_remote_vdd_control
                    && inner.host_session().is_some_and(|s| !s.view_only)
            };
            let has_inventory = self.inventory.borrow().is_some();
            let policy = if held {
                Permissions::default()
            } else {
                permissions(self.inventory.borrow().as_ref(), &monitors, allowed)
            };
            let Some(update) = classify_update(
                dynamic,
                held,
                transition,
                forced,
                monitors != old.monitors,
                elevated != blocked,
                has_inventory,
                has_inventory && previous.as_ref() != Some(&policy),
            ) else {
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
            };
            let boundary = update.boundary;
            let layout = update.layout;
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
            let capacity = usize::from(update.send_desktop)
                + usize::from(layout)
                + usize::from(update.send_barrier);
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
                advance_input(&state, &self.info.session_id, &queue, input_epoch)?;
            }
            let info = {
                let mut inner = state.lock()?;
                let s = inner.session(&self.info.session_id)?;
                if boundary && !held {
                    if s.info.active_desktop != desktop {
                        s.leave_desktop();
                    }
                    s.pause_for_layout();
                    s.display_epoch = next.epoch;
                    s.revoke_clipboard();
                    s.subscribed = next.active_ids.clone();
                }
                s.info.active_desktop = desktop;
                if update.topology_changed {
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
            if update.send_desktop {
                send(WireMessage::DesktopStateChanged {
                    epoch: next.epoch,
                    desktop,
                    controllable: !held && !elevated && !next.active_ids.is_empty(),
                    uipi_blocked: elevated,
                })?;
            }
            if layout {
                send(layout_message(&next, &policy))?;
                mark.sent();
            }
            if update.send_barrier {
                publish_barrier(&self.snapshot, next, send)?;
                last_barrier = Instant::now();
            }
            blocked = elevated;
            if held {
                previous = None;
            } else if has_inventory {
                previous = Some(policy);
            }
            session_changed(self.app, &info);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inapp_snapshot_precedes_barrier() {
        let initial = SessionSnapshot::initial(&super::super::tests::sample_info());
        let next = initial
            .updated(DesktopKind::Default, initial.monitors.clone())
            .unwrap();
        let (tx, rx) = watch::channel(Arc::new(initial));
        publish_barrier(&tx, Arc::new(next), |msg| {
            let WireMessage::StateBarrier { epoch } = msg else {
                panic!("expected barrier")
            };
            assert_eq!(epoch, 1);
            assert_eq!(rx.borrow().epoch, epoch);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn vdd_reasons_distinguish_driver_policy_and_capacity() {
        for driver in ["notInstalled", "restartRequired", "enumerationError"] {
            assert_eq!(unavailable(driver, true, false, false, 0), Some(driver));
        }
        assert_eq!(
            permissions(None, &[], true).reason,
            Some("enumerationError")
        );
        let ready =
            |allowed, can_add, busy, slots| unavailable("ready", allowed, can_add, busy, slots);
        assert_eq!(ready(false, true, false, 0), Some("policyDisabled"));
        assert_eq!(ready(true, false, false, 0), Some("noFreeSlot"));
        assert_eq!(ready(true, true, false, 4), Some("noFreeSlot"));
        assert_eq!(ready(true, true, false, 3), None);
        // A driver that does not answer for a moment is not full.
        assert_eq!(ready(true, false, true, 3), None);
        assert_eq!(ready(false, false, true, 3), Some("policyDisabled"));
        assert_eq!(ready(true, false, true, 4), Some("noFreeSlot"));
    }

    #[test]
    fn a_vdd_that_can_only_be_removed_offers_no_second_one() {
        let mut monitor = super::super::tests::sample_info().monitors[0].clone();
        (monitor.id, monitor.is_primary) = (7, false);
        let monitors = [monitor];
        for (add, remove) in [(false, true), (true, false), (true, true), (false, false)] {
            let status = serde_json::from_value(serde_json::json!({
                "detected": true, "driverName": null, "displayCount": 2,
                "headlessDetected": false, "driverState": "ready",
                "managedMonitorIds": [7], "canAdd": add, "canRemove": remove,
            }))
            .unwrap();
            let got = permissions(Some(&status), &monitors, true);
            assert_eq!((got.add, got.remove), (add, remove));
            assert_eq!(got.reason, (!add).then_some("noFreeSlot"));
            let got = permissions(Some(&status), &monitors, false);
            assert!(!got.add && !got.remove);
        }
    }

    #[test]
    fn a_busy_driver_is_told_in_a_form_that_every_viewer_reads() {
        let next = SessionSnapshot::initial(&super::super::tests::sample_info());
        let look = |ready: bool| {
            let status = serde_json::from_value(serde_json::json!({
                "detected": true, "driverName": null, "displayCount": 1,
                "headlessDetected": false, "driverState": "ready", "canAdd": ready,
                "addUnavailableReason": (!ready).then_some("busy"),
            }))
            .unwrap();
            permissions(Some(&status), &next.monitors, true)
        };
        for ready in [false, true] {
            let wire =
                tailnet_desk_protocol::encode_wire_message(&layout_message(&next, &look(ready)))
                    .unwrap();
            let (read, _) = tailnet_desk_protocol::decode_wire_message(&wire).unwrap();
            let WireMessage::MonitorLayoutChanged {
                monitors,
                can_add_virtual,
                vdd_unavailable_reason,
                ..
            } = read
            else {
                panic!("expected a layout, got {read:?}")
            };
            assert_eq!((monitors, can_add_virtual), (next.monitors.clone(), ready));
            assert_eq!(vdd_unavailable_reason, None);
        }
        // The look after the driver answers again sends the next layout.
        let changed = look(false) != look(true);
        let update = classify_update(true, false, false, false, false, false, true, changed);
        assert!(update.is_some_and(|update| update.layout));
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
    fn a_refused_release_is_tried_again_and_no_change_of_the_desktop() {
        // The viewer holds Ctrl and A, and Windows refuses the release of A.
        let queue = PendingReleaseQueue::new();
        let mut a = tailnet_desk_input::ModifierTracker::new();
        a.record_key(0x1e, false, true);
        a.drain_into_queue(&queue);
        assert_eq!(queue.len(), 1);
        let mut gate = Stability::default();
        let mut tries = 0;
        let mut tick = |current, taken, shown| {
            let retry = |queue: &PendingReleaseQueue| {
                tries += 1;
                if taken {
                    queue.set_desktop_epoch(1);
                }
            };
            let desktop = gate.observe(current, observe(current, &queue, retry, || shown));
            let held = desktop != DesktopKind::Default;
            let transition = desktop != current;
            // Without an update the supervisor lets go of nothing, so Ctrl stays down.
            let update =
                classify_update(false, held, transition, false, false, false, false, false);
            (desktop, update.is_some(), queue.len(), tries)
        };
        let (normal, prompt) = (DesktopKind::Default, DesktopKind::Winlogon);
        assert_eq!(tick(normal, false, normal), (normal, false, 1, 1));
        // A desktop that did change is seen at once, and nothing is tried there.
        assert_eq!(tick(normal, false, prompt), (prompt, true, 1, 2));
        assert_eq!(tick(prompt, false, prompt), (prompt, false, 1, 2));
        assert_eq!(tick(normal, true, normal), (normal, false, 0, 3));
        assert_eq!(tick(normal, true, normal), (normal, false, 0, 3));
    }
    #[test]
    fn a_session_that_is_over_does_not_drop_the_releases_of_the_next_one() {
        let state = AppState::default();
        let begin = |id: &str| {
            let mut info = super::super::tests::sample_info();
            info.session_id = id.into();
            let (stop, _) = oneshot::channel();
            state.lock().unwrap().incoming = Some(Session::new(info, None, stop));
        };
        let queue = PendingReleaseQueue::new();
        let press = || {
            let mut held = tailnet_desk_input::ModifierTracker::new();
            held.record_key(0x1d, false, true);
            held
        };
        begin("first");
        let mut before = press();
        advance_input(&state, "first", &queue, 1).unwrap();
        // That was another desktop.
        assert_eq!(before.drain_into_queue(&queue), 0);

        // The first session has seen the empty queue, and ends before it goes on.
        begin("second");
        queue.set_desktop_epoch(0);
        let (mut held, mut refused) = (press(), press());
        assert_eq!(refused.drain_into_queue(&queue), 1);
        assert!(advance_input(&state, "first", &queue, 2).is_err());
        assert_eq!(queue.len(), 1);
        held.record_key(0x1e, false, true);
        assert_eq!(held.drain_into_queue(&queue), 1);
        assert_eq!(queue.len(), 2);

        state.lock().unwrap().incoming = None;
        assert!(advance_input(&state, "second", &queue, 3).is_err());
        assert_eq!(queue.len(), 2);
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

    #[test]
    fn vdd_policy_only_updates_do_not_emit_spurious_desktop_held_barriers() {
        // Initial startup before first inventory probe completes: no fake enumerationError barrier.
        assert_eq!(
            classify_update(true, false, false, false, false, false, false, true),
            None
        );

        // First inventory arrives or VDD policy toggles without desktop/monitor/UIPI changes:
        // emit MonitorLayoutChanged only (no epoch boundary, no desktop_held, no StateBarrier).
        assert_eq!(
            classify_update(true, false, false, false, false, false, true, true),
            Some(SupervisorUpdate {
                topology_changed: false,
                layout: true,
                boundary: false,
                send_desktop: false,
                send_barrier: false,
            })
        );

        // Monitor topology change emits a full boundary + StateBarrier.
        assert_eq!(
            classify_update(true, false, false, false, true, false, true, false),
            Some(SupervisorUpdate {
                topology_changed: true,
                layout: true,
                boundary: true,
                send_desktop: true,
                send_barrier: true,
            })
        );

        // Desktop switch to Winlogon (held) emits DesktopStateChanged boundary without barrier.
        assert_eq!(
            classify_update(true, true, true, false, false, false, true, false),
            Some(SupervisorUpdate {
                topology_changed: false,
                layout: false,
                boundary: true,
                send_desktop: true,
                send_barrier: false,
            })
        );

        // UIPI foreground elevation change only emits DesktopStateChanged without barrier.
        assert_eq!(
            classify_update(true, false, false, false, false, true, true, false),
            Some(SupervisorUpdate {
                topology_changed: false,
                layout: false,
                boundary: false,
                send_desktop: true,
                send_barrier: false,
            })
        );
    }

    #[test]
    fn a_layout_mark_survives_an_abandoned_update() {
        let monitors = SessionSnapshot::initial(&super::super::tests::sample_info()).monitors;
        let (tx, mut rx) = watch::channel(monitors.clone());
        let mut mark = LayoutMark::default();
        assert_eq!(mark.read(&mut rx), (monitors.clone(), false));
        // Only the refresh rate changed, so the same list is published again.
        tx.send_replace(monitors.clone());
        assert_eq!(mark.read(&mut rx), (monitors.clone(), true));
        // A selection or a key release got in the way before anything was sent.
        assert_eq!(mark.read(&mut rx), (monitors.clone(), true));
        mark.sent();
        assert_eq!(mark.read(&mut rx), (monitors, false));
    }

    #[test]
    fn a_selection_waits_for_the_layout_to_be_confirmed() {
        let state = AppState::default();
        let mut info = super::super::tests::sample_info();
        let second = MonitorInfo {
            id: 1,
            ..info.monitors[0].clone()
        };
        info.monitors.push(second);
        let (stop, _) = oneshot::channel();
        let (snapshot, _) = watch::channel(Arc::new(SessionSnapshot::initial(&info)));
        state.lock().unwrap().incoming = Some(Session::new(info, None, stop));
        let held = |held| {
            let mut inner = state.lock().unwrap();
            inner.incoming.as_mut().unwrap().desktop_held.set(held);
        };
        let apply = || apply_subscription(&state, "host", 0, vec![1], &snapshot).unwrap();
        held(true);
        assert!(!apply());
        assert_ne!(snapshot.borrow().active_ids, [1]);
        held(false);
        assert!(apply());
        assert_eq!(snapshot.borrow().active_ids, [1]);
        assert!(!apply_subscription(&state, "host", 1, vec![0], &snapshot).unwrap());
    }
}
