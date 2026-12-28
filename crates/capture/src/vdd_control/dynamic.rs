use super::*;
use crate::topology::{connector, Connector};
use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::LazyLock;
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SHUTTINGDOWN};

type Screen = Activated;

impl Screen {
    fn unchanged(&self, other: &Self) -> bool {
        let (a, b) = (&self.monitor, &other.monitor);
        let (x, y) = (
            self.path.targetInfo.refreshRate,
            other.path.targetInfo.refreshRate,
        );
        a.is_primary == b.is_primary
            && (a.origin_x, a.origin_y, a.width, a.height)
                == (b.origin_x, b.origin_y, b.width, b.height)
            && self.path.targetInfo.rotation == other.path.targetInfo.rotation
            && x.Denominator != 0
            && y.Denominator != 0
            && u64::from(x.Numerator) * u64::from(y.Denominator)
                == u64::from(y.Numerator) * u64::from(x.Denominator)
    }
}

struct Snapshot {
    adapter: String,
    screens: HashMap<Connector, Screen>,
}

impl Snapshot {
    fn read(inv: &Inventory, list: &[MonitorInfo]) -> Result<Self> {
        // The pipe selects no adapter. Require one ready driver, even if CCD
        // has no paths yet on the initial headless desktop.
        let driver = display::driver()?;
        if driver.restart
            || driver.ready_nodes.len() != 1
            || inv.nodes.len() > 1
            || inv
                .nodes
                .values()
                .any(|node| !driver.ready_nodes.contains(node))
        {
            return Err(CaptureError::DisplayModeChanged);
        }
        let node = *driver
            .ready_nodes
            .iter()
            .next()
            .ok_or(CaptureError::DisplayModeChanged)?;
        Self::from_inventory(inv, list, topology::device_instance(node)?, connector)
    }

    fn from_inventory(
        inv: &Inventory,
        list: &[MonitorInfo],
        adapter: String,
        identify: impl Fn(&Path) -> Result<Connector>,
    ) -> Result<Self> {
        let mut screens = HashMap::new();
        let mut seen = HashSet::new();
        for m in list {
            let Some(path) = inv.by_output(m) else {
                continue;
            };
            let mut monitor = m.clone();
            monitor.is_virtual = true;
            if !seen.insert(target(&path))
                || screens
                    .insert(identify(&path)?, Screen { path, monitor })
                    .is_some()
            {
                return Err(CaptureError::DisplayModeChanged);
            }
        }
        if inv.count() != screens.len() {
            return Err(CaptureError::DisplayModeChanged);
        }
        Ok(Self { adapter, screens })
    }

    fn preserves(&self, old: &Self) -> bool {
        self.adapter == old.adapter
            && old.screens.iter().all(|(id, screen)| {
                self.screens
                    .get(id)
                    .is_some_and(|now| now.unchanged(screen))
            })
    }

    fn added(&self, old: &Self) -> Option<(&Connector, &Screen)> {
        if self.screens.len() != old.screens.len() + 1 || !self.preserves(old) {
            return None;
        }
        self.screens
            .iter()
            .find(|(id, _)| !old.screens.contains_key(id))
    }

    fn same(&self, old: &Self) -> bool {
        self.screens.len() == old.screens.len() && self.preserves(old)
    }
}

/// The driver starts again when it gets another slot, and its monitors come back with new IDs.
/// Leads from an old ID to the next one. An ID is never given twice.
static RENUMBERED: LazyLock<Mutex<HashMap<u32, u32>>> = LazyLock::new(Mutex::default);

fn follow(renumbered: &HashMap<u32, u32>, mut id: u32) -> u32 {
    for _ in 0..renumbered.len() {
        let Some(&next) = renumbered.get(&id) else {
            break;
        };
        id = next;
    }
    id
}

/// The ID that a monitor has now, as far as that is certain.
pub(super) fn present_id(id: u32) -> u32 {
    follow(&RENUMBERED.lock().unwrap_or_else(|e| e.into_inner()), id)
}

/// Waits for the moment at which all monitors are back after a start of the driver.
struct Restart {
    /// The first ID that was not given yet before the start.
    first_id: u32,
    over: bool,
}

impl Restart {
    fn accounted_for(&self, ids: impl Iterator<Item = u32>, next_id: u32) -> bool {
        let Some(expected) = next_id.checked_sub(self.first_id) else {
            return false;
        };
        ids.filter(|id| *id >= self.first_id).count() == expected as usize
    }

    // A failed enumeration says nothing about retirement. A published list
    // missing an ID allocated since SETDISPLAYCOUNT is positive evidence.
    fn published_gap(&self, outputs: &Result<Vec<MonitorInfo>>, next_id: u32) -> bool {
        outputs
            .as_ref()
            .is_ok_and(|list| !self.accounted_for(list.iter().map(|m| m.id), next_id))
    }

    fn partial_return(&self, old: &Snapshot, live: &Snapshot) -> bool {
        live.screens.len() < old.screens.len()
            && old.preserves(live)
            && live.screens.iter().all(|(id, screen)| {
                let prior = &old.screens[id];
                let from = target(&prior.path);
                let to = target(&screen.path);
                // A new LUID implies new DXGI IDs. On the original adapter
                // even a replacement on the same connector is not a survivor.
                if (from.0, from.1) != (to.0, to.1) {
                    screen.monitor.id >= self.first_id
                } else {
                    screen.monitor.id == prior.monitor.id
                        && from == to
                        && source(&screen.path) == source(&prior.path)
                }
            })
    }

    // CCD can already have detached the screen while DXGI still lists it.
    // That one ID may disappear; no other retirement or allocation is ours.
    fn retired(
        &self,
        before: &[MonitorInfo],
        live: &[MonitorInfo],
        removed: u32,
        next_id: u32,
    ) -> Result<bool> {
        let present = |id| live.iter().any(|m| m.id == id);
        let pending = present(removed);
        if !self.accounted_for(before.iter().map(|m| m.id), next_id)
            || live.len() + usize::from(!pending) != before.len()
            || before.iter().any(|m| m.id != removed && !present(m.id))
        {
            return Err(CaptureError::DisplayModeChanged);
        }
        Ok(!pending)
    }

    /// `ids` are those of all monitors that there are now, `next_id` is the next one to be given.
    fn look(
        &mut self,
        old: &Snapshot,
        live: &Snapshot,
        ids: impl Iterator<Item = u32>,
        next_id: u32,
        renumbered: &mut HashMap<u32, u32>,
    ) {
        // The adapter has another LUID after the start.
        let adapter = |screen: &Screen| (target(&screen.path).0, target(&screen.path).1);
        let before: HashSet<_> = old.screens.values().map(adapter).collect();
        let stopped = !live.screens.values().any(|s| before.contains(&adapter(s)));
        // Later the user may have put another monitor in the place.
        if self.over || !stopped || !live.preserves(old) {
            return;
        }
        self.over = true;
        // An ID that was given and is gone again belonged to a monitor that came and went. It
        // could have been one of these, and another one is in its place now.
        if !self.accounted_for(ids, next_id) {
            tracing::warn!(stage = "growthRestartIdGap", "MttVDD growth");
            return;
        }
        renumbered.extend(
            old.screens
                .iter()
                .map(|(place, screen)| (screen.monitor.id, live.screens[place].monitor.id)),
        );
    }
}

fn unchanged_physical(before: &Inventory, after: &Inventory) -> Result<bool> {
    let a = before.config.placements()?;
    let b = after.config.placements()?;
    let external = |i: &Inventory, p: &Placement| !i.nodes.contains_key(&(p.target.0, p.target.1));
    Ok(a.iter()
        .filter(|p| external(before, p))
        .eq(b.iter().filter(|p| external(after, p))))
}

fn wait<T>(
    deadline: Instant,
    mut read: impl FnMut() -> Result<Inventory>,
    mut poll: impl FnMut(Inventory) -> Result<Option<T>>,
) -> Result<T> {
    wait_until(deadline, || match read() {
        Ok(now) => poll(now),
        Err(CaptureError::DesktopSwitchAccessLost) => Err(CaptureError::DesktopSwitchAccessLost),
        // Only a driver restart permits temporarily unavailable PnP/CCD inventory.
        Err(_) => Ok(None),
    })
}

fn wait_until<T>(deadline: Instant, mut poll: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    loop {
        if let Some(data) = poll()? {
            return Ok(data);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        thread::sleep(remaining.min(Duration::from_millis(75)));
        if Instant::now() >= deadline {
            break;
        }
    }
    Err(error(
        "timed out verifying MttVDD change; display count may have changed",
    ))
}

// DXGI can still name the removed source after CCD stopped publishing it.
// Only this enumeration may lag; a failed identity or layout check is final.
fn published_after_detach(outputs: Result<Vec<MonitorInfo>>) -> Result<Option<Vec<MonitorInfo>>> {
    match outputs {
        Ok(live) => Ok(Some(live)),
        Err(CaptureError::DisplayModeChanged) => Ok(None),
        Err(err) => Err(err),
    }
}

// Several paths can reach the same target. Count even a target whose
// only route uses an occupied source when deciding whether a count is safe.
fn inactive_targets(inv: &Inventory) -> impl Iterator<Item = Endpoint> + '_ {
    inv.config
        .paths
        .iter()
        .filter(|p| {
            inv.managed(p)
                && p.targetInfo.targetAvailable.as_bool()
                && !inv
                    .config
                    .active()
                    .any(|active| target(active) == target(p))
        })
        .map(target)
}

fn unique_vacancy(inv: &Inventory) -> Option<Path> {
    let path = inv.unused()?;
    inactive_targets(inv)
        .all(|id| id == target(&path))
        .then_some(path)
}

pub(super) fn all_slots_active(inv: &Inventory) -> bool {
    inactive_targets(inv).next().is_none()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GrowthRollback {
    NotNeeded,
    Deactivate,
    Unsafe,
}

/// The count is never set back: that restarts the driver once more. A slot that nobody uses
/// is taken by the next new monitor. `chosen` is the new screen, once it is known.
fn classify_growth_rollback(
    old: &Snapshot,
    live: &Snapshot,
    chosen: Option<&Chosen>,
    physical_unchanged: bool,
    has_prior_active: bool,
) -> GrowthRollback {
    if !physical_unchanged || live.adapter != old.adapter {
        GrowthRollback::Unsafe
    } else if live.same(old) {
        GrowthRollback::NotNeeded
    } else if has_prior_active
        && live.added(old).is_some_and(|(id, screen)| {
            chosen.is_some_and(|c| c.id == *id && c.still_active(screen))
        })
    {
        GrowthRollback::Deactivate
    } else {
        GrowthRollback::Unsafe
    }
}

fn run_with_rollback<T>(
    operation: impl FnOnce() -> Result<T>,
    rollback: impl FnOnce(),
) -> Result<T> {
    let result = operation();
    if result.is_err() {
        rollback();
    }
    result
}

pub(super) fn secondary(m: &MonitorInfo) -> bool {
    !m.is_primary && (m.origin_x, m.origin_y) != (0, 0)
}

struct Chosen {
    id: Connector,
    confirmed: Screen,
}

impl Chosen {
    fn record(slot: &RefCell<Option<Self>>, id: &Connector, confirmed: Screen) {
        *slot.borrow_mut() = Some(Self {
            id: id.clone(),
            confirmed,
        });
    }

    fn selection(&self) -> Selection<'_> {
        Selection {
            connector: &self.id,
            active_id: Some(self.confirmed.monitor.id),
        }
    }

    fn still_active(&self, live: &Screen) -> bool {
        let old = &self.confirmed;
        old.monitor.id == live.monitor.id
            && target(&old.path) == target(&live.path)
            && source(&old.path) == source(&live.path)
            && old.unchanged(live)
    }
}

pub(super) fn growth_save<'a>(
    prior: &unsaved::Seen,
    seen: &'a unsaved::Seen,
    changed: Endpoint,
    id: &Connector,
) -> Option<Save<'a>> {
    // Detach checks for temporary modes at store time. If blocked, the
    // verified removal can still be saved once those modes are gone.
    if seen.new_secondary(prior, changed, id) {
        Some(Save::Detach(seen))
    } else if seen.secondary_added(prior, changed, id) && seen.preview_only(changed) {
        Some(Save::Preview)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Handoff {
    Skip,
    Unconfirmed,
    CheckDefault,
    AccessLost,
}

impl Handoff {
    fn unreadable(error: &CaptureError) -> Self {
        match error {
            CaptureError::DesktopSwitchAccessLost => Self::AccessLost,
            CaptureError::Backend(_) => Self::CheckDefault,
            _ => Self::Skip,
        }
    }

    fn detach_failed(save: Save<'_>, error: &CaptureError) -> Self {
        if !matches!(save, Save::Detach(_)) {
            return Self::Skip;
        }
        // Backend also carries a rejected database guard (busy). Only the
        // CCD calls themselves can fail here without disproving ownership.
        const CCD_FAILURES: [&str; 4] = [
            "display configuration size failed (",
            "display configuration query failed (",
            "display validation failed (",
            "display apply failed (",
        ];
        match error {
            CaptureError::Backend(message)
                if !CCD_FAILURES
                    .into_iter()
                    .any(|prefix| message.starts_with(prefix)) =>
            {
                Self::Skip
            }
            _ => Self::unreadable(error),
        }
    }
}

fn rollback_growth(
    before: &Inventory,
    old: &Snapshot,
    chosen: Option<&Chosen>,
    allow: bool,
    prior: Option<&unsaved::Seen>,
) -> Handoff {
    let Some(chosen) = chosen else {
        tracing::warn!(stage = "growthOutputUnconfirmed", "MttVDD growth");
        return Handoff::Unconfirmed;
    };
    let now = match current(allow) {
        Ok(now) => now,
        Err(err) => {
            tracing::warn!(stage = "growthInventoryUnavailable", "MttVDD growth");
            return Handoff::unreadable(&err);
        }
    };
    let physical_unchanged = unchanged_physical(before, &now).unwrap_or(false);
    let Ok(list) = monitors() else {
        tracing::warn!(stage = "growthDxgiUnavailable", "MttVDD growth");
        return if physical_unchanged {
            Handoff::CheckDefault
        } else {
            Handoff::Skip
        };
    };
    let live = match Snapshot::read(&now, &list) {
        Ok(live) => live,
        Err(err) => {
            tracing::warn!(stage = "growthIdentityUnavailable", "MttVDD growth");
            return if physical_unchanged {
                Handoff::unreadable(&err)
            } else {
                Handoff::Skip
            };
        }
    };
    match classify_growth_rollback(
        old,
        &live,
        Some(chosen),
        physical_unchanged,
        before.config.active().next().is_some(),
    ) {
        GrowthRollback::NotNeeded => {}
        GrowthRollback::Deactivate => {
            if let Some((id, screen)) = live.added(old) {
                let path = screen.path;
                if !secondary(&screen.monitor) || !connector(&path).is_ok_and(|found| found == *id)
                {
                    tracing::warn!(stage = "growthSecondaryChanged", "MttVDD growth");
                    return Handoff::Skip;
                }
                let proof = match unsaved::Seen::read() {
                    Ok(proof) => proof,
                    Err(err) => {
                        tracing::warn!(stage = "growthRollbackReadFailed", "MttVDD growth");
                        return Handoff::unreadable(&err);
                    }
                };
                let Some(save) = prior
                    .filter(|_| proof.matches(&now.config))
                    .and_then(|old| growth_save(old, &proof, target(&path), id))
                else {
                    tracing::warn!(stage = "growthRollbackProofChanged", "MttVDD growth");
                    return Handoff::Skip;
                };
                let outcome = now.config.without(target(&path)).and_then(|next| {
                    apply(
                        &now,
                        &next,
                        &path,
                        None,
                        allow,
                        save,
                        Some(chosen.selection()),
                    )
                    .map(|_| ())
                });
                if let Err(err) = outcome {
                    tracing::warn!(stage = "growthRollbackFailed", "MttVDD growth");
                    return Handoff::detach_failed(save, &err);
                }
            }
        }
        GrowthRollback::Unsafe => {
            tracing::warn!(stage = "growthRollbackDrift", "MttVDD growth");
        }
    }
    Handoff::Skip
}

fn session_ending() -> bool {
    // SAFETY: This read-only metric takes no pointers.
    unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) != 0 }
}

// Keep the revocation guard with the witness: any disqualifying observation
// drops both immediately, even when polling continues or the operation unwinds.
struct Receipt<'a> {
    report: &'a dyn Fn(GrowthEvent),
    handed_off: bool,
}

impl<'a> Receipt<'a> {
    fn after_write<W>(
        written: Result<()>,
        witness: Option<W>,
        report: Option<&'a dyn Fn(GrowthEvent)>,
        issue: impl FnOnce(&W, &dyn Fn(GrowthEvent)),
    ) -> Result<Option<(Self, W)>> {
        written.inspect_err(|_| tracing::warn!(stage = "growthCountFailed", "MttVDD growth"))?;
        Ok(witness.zip(report).map(|(witness, report)| {
            let receipt = Self {
                report,
                handed_off: false,
            };
            issue(&witness, report);
            (receipt, witness)
        }))
    }
}

impl Drop for Receipt<'_> {
    fn drop(&mut self) {
        if !self.handed_off {
            (self.report)(GrowthEvent::Revoked);
        }
    }
}

// Cancellation also covers privacy and scope changes; it is not proof of
// logoff. Never wait for Default. Only Witness polls PnP, for at most 1.5 s.
// True transfers responsibility to the service instead of revoking the receipt.
fn report_interruption<T>(
    handoff: Handoff,
    result: &Result<Option<MonitorInfo>>,
    ending: impl FnOnce() -> bool,
    desktop: impl FnOnce() -> Result<()>,
    observe: impl FnOnce() -> Option<T>,
    report: impl FnOnce(T),
) -> bool {
    let Err(failure) = result else {
        return false;
    };
    // Loss of access after a positive identity or layout conflict does not
    // make that conflict safe to ignore.
    if handoff == Handoff::Skip || matches!(failure, CaptureError::DisplayModeChanged) {
        return false;
    }
    if handoff == Handoff::AccessLost || matches!(failure, CaptureError::DesktopSwitchAccessLost) {
        tracing::warn!(stage = "growthAccessLost", "MttVDD growth");
    } else if handoff == Handoff::Unconfirmed && ending() {
        tracing::warn!(stage = "growthSessionEnding", "MttVDD growth");
    } else if matches!(desktop(), Err(CaptureError::DesktopSwitchAccessLost)) {
        tracing::warn!(stage = "growthOriginLost", "MttVDD growth");
    } else {
        tracing::warn!(stage = "growthOriginLossUnproven", "MttVDD growth");
        return false;
    }
    if let Some(note) = observe() {
        report(note);
        tracing::warn!(stage = "growthInterruptedProven", "MttVDD growth");
        true
    } else {
        tracing::warn!(stage = "growthInterruptedUnknown", "MttVDD growth");
        // Only a lost origin before CCD identified an addition can leave
        // the service's short, independently attested logoff window open.
        handoff == Handoff::Unconfirmed
    }
}

struct Growth<'a> {
    activation: Activation,
    prior: Option<&'a unsaved::Seen>,
    stop_requested: &'a dyn Fn() -> bool,
    stopped: bool,
    witness: Option<(Receipt<'a>, pending::Witness)>,
}

impl<'a> Growth<'a> {
    fn new(
        activation: Activation,
        prior: Option<&'a unsaved::Seen>,
        stop_requested: &'a dyn Fn() -> bool,
    ) -> Self {
        Self {
            activation,
            prior,
            stop_requested,
            stopped: false,
            witness: None,
        }
    }

    fn witness_baseline(
        &self,
        allow: bool,
        report: Option<&dyn Fn(GrowthEvent)>,
    ) -> Option<&'a unsaved::Seen> {
        self.prior
            .filter(|_| self.activation == Activation::Session && !allow && report.is_some())
    }

    fn cancelled(&mut self) -> bool {
        // Once we stop waiting for DXGI retirement we must never reactivate.
        if !self.stopped && self.activation == Activation::Session && self.prior.is_some() {
            self.stopped = (self.stop_requested)();
        }
        self.stopped
    }

    // After SETDISPLAYCOUNT, cancellation is a successful no-op only when
    // both Windows layouts still show exactly the original survivors.
    fn start_vacant(
        &mut self,
        config: &Config,
        slot: &Path,
        id: &Connector,
        detached: Option<&Config>,
        read: impl FnOnce() -> Result<unsaved::Seen>,
        start: impl FnOnce() -> Result<Screen>,
    ) -> Result<Option<Screen>> {
        if let Some(prior) = self.prior {
            let seen = read()?;
            let changed = target(slot);
            if !seen.matches(config)
                || detached.is_some_and(|off| !seen.matches(off))
                || !seen.preview_slot(changed)
                || !seen.stored_exactly()
                || !seen.grew_by(prior, changed, id)
            {
                return Err(busy());
            }
        }
        if self.cancelled() {
            return Ok(None);
        }
        start().map(Some)
    }
}

fn finish_grow(
    before: &Inventory,
    old: &Snapshot,
    mut restart: Restart,
    chosen: &RefCell<Option<Chosen>>,
    (width, height, hz): (u32, u32, u32),
    allow: bool,
    growth: &mut Growth<'_>,
) -> Result<Option<MonitorInfo>> {
    let (activation, prior) = (growth.activation, growth.prior);
    let mut vacant_since = None;
    let mut warned_gap = false;
    let (mut now, path, id, active) = wait(
        Instant::now() + Duration::from_secs(DRIVER_RESTART_SECS),
        || current(allow),
        |now| {
            let Ok(unchanged) = unchanged_physical(before, &now) else {
                return Ok(None);
            };
            if !unchanged {
                if growth.witness.take().is_some() {
                    tracing::warn!(stage = "growthPhysicalChanged", "MttVDD growth");
                }
                return Ok(None);
            }
            let outputs = monitors();
            let live = outputs
                .as_deref()
                .ok()
                .and_then(|list| Snapshot::read(&now, list).ok());
            // Account for allocations during PnP lookups, even if the CCD
            // snapshot is incomplete and cannot yet confirm any survivors.
            let next_id = display::next_id();
            if growth.witness.is_some() && restart.published_gap(&outputs, next_id) {
                growth.witness = None;
                tracing::warn!(stage = "growthRetiredId", "MttVDD growth");
            }
            let (list, live) = match (outputs, live) {
                (Ok(list), Some(live)) => (list, live),
                (Err(CaptureError::DesktopSwitchAccessLost), _) => {
                    return Err(CaptureError::DesktopSwitchAccessLost);
                }
                _ => return Ok(None),
            };
            restart.look(
                old,
                &live,
                list.iter().map(|m| m.id),
                next_id,
                &mut RENUMBERED.lock().unwrap_or_else(|e| e.into_inner()),
            );
            if let Some((id, screen)) = live.added(old) {
                if !restart.accounted_for(list.iter().map(|m| m.id), display::next_id()) {
                    growth.witness = None;
                    if !warned_gap {
                        tracing::warn!(stage = "growthUnaccountedIds", "MttVDD growth");
                        warned_gap = true;
                    }
                    return Ok(None);
                }
                if !all_slots_active(&now)
                    || screen.monitor.id < restart.first_id
                    || (prior.is_some() && !secondary(&screen.monitor))
                {
                    if growth.witness.take().is_some() {
                        tracing::warn!(stage = "growthInvalidAddition", "MttVDD growth");
                    }
                    return Ok(None);
                }
                Chosen::record(chosen, id, screen.clone());
                return Ok(Some((now, screen.path, id.clone(), true)));
            }
            if live.same(old) {
                if let Some(path) = unique_vacancy(&now) {
                    if let Ok(id) = connector(&path) {
                        if !old.screens.contains_key(&id) {
                            let (slot, since) =
                                vacant_since.get_or_insert((id.clone(), Instant::now()));
                            if *slot == id {
                                if since.elapsed() >= Duration::from_millis(750) {
                                    // A subsequent preview is not a saved hotplug.
                                    growth.witness = None;
                                    if activation == Activation::Session
                                        && (!restart.accounted_for(
                                            list.iter().map(|m| m.id),
                                            display::next_id(),
                                        ) || list.iter().any(|m| {
                                            !now.source_names.values().any(|name| name == &m.name)
                                        }))
                                    {
                                        return Err(CaptureError::DisplayModeChanged);
                                    }
                                    return Ok(Some((now, path, id, false)));
                                }
                                return Ok(None);
                            }
                        }
                    }
                }
            } else if growth.witness.is_some() && !restart.partial_return(old, &live) {
                growth.witness = None;
                tracing::warn!(stage = "growthSurvivorChanged", "MttVDD growth");
            }
            vacant_since = None;
            Ok(None)
        },
    )?;
    // Revalidate the chosen connector immediately before any mode change.
    if connector(&path)? != id {
        return Err(CaptureError::DisplayModeChanged);
    }
    let mut vacancy = (!active).then_some((path, None));
    if active {
        let outputs = monitors()?;
        let screen = Snapshot::read(&now, &outputs)?;
        let (found, output) = screen.added(old).ok_or(CaptureError::DisplayModeChanged)?;
        if *found != id
            || !restart.accounted_for(outputs.iter().map(|m| m.id), display::next_id())
            || !chosen
                .borrow()
                .as_ref()
                .is_some_and(|c| c.still_active(output))
        {
            return Err(CaptureError::DisplayModeChanged);
        }
        let selection = Selection {
            connector: &id,
            active_id: Some(output.monitor.id),
        };
        if activation == Activation::Session {
            unsaved::mark_session(id.clone(), true);
        }
        // SETDISPLAYCOUNT may already have saved the new screen. Only undo that
        // exact addition, while the original and restarted layouts are proven.
        let mut proof = None;
        if let Some(prior) = prior {
            let seen = unsaved::Seen::read()?;
            let changed = target(&path);
            if !seen.matches(&now.config)
                || !seen.secondary_added(prior, changed, &id)
                || now.has_temporary_mode(changed, crate::display_mode::is_temporary)
            {
                growth.witness = None;
                return Err(busy());
            }
            if seen.can_detach(changed) {
                // A hotplug-only scaling difference authorizes removal, never
                // a save. Re-activate at the requested mode even for a manual add.
                if activation == Activation::Session || !seen.stored_exactly() {
                    proof = Some(seen);
                }
            } else {
                growth.witness = None;
                if !seen.preview_only(changed) {
                    return Err(busy());
                }
                if activation == Activation::Permanent {
                    seen.store_addition(&now, &path, selection, allow)?;
                }
            }
        }
        let refresh = path.targetInfo.refreshRate;
        if let Some(proof) = proof {
            let off = now.config.without(target(&path))?;
            let detach_started = Instant::now();
            apply(
                &now,
                &off,
                &path,
                None,
                allow,
                Save::Detach(&proof),
                Some(selection),
            )?;
            growth.witness = None;
            *chosen.borrow_mut() = None;
            let deadline = (detach_started + Duration::from_secs(LAYOUT_APPLY_SECS))
                .min(Instant::now() + Duration::from_secs(1));
            let (vacant, slot) = wait_until(deadline, || {
                let vacant = current(allow)?;
                let slot = unique_vacancy(&vacant).ok_or(CaptureError::DisplayModeChanged)?;
                if vacant.nodes != now.nodes
                    || target(&slot) != target(&path)
                    || connector(&slot)? != id
                {
                    return Err(CaptureError::DisplayModeChanged);
                }
                let Some(live) = published_after_detach(monitors())? else {
                    return Ok(None);
                };
                if !restart.retired(&outputs, &live, output.monitor.id, display::next_id())?
                    && !growth.cancelled()
                {
                    return Ok(None);
                }
                if !Snapshot::read(&vacant, &live)?.same(old) {
                    return Err(CaptureError::DisplayModeChanged);
                }
                Ok(Some((vacant, slot)))
            })?;
            now = vacant;
            vacancy = Some((slot, Some(off)));
        } else if !growth.cancelled()
            && ((output.monitor.width, output.monitor.height) != (width, height)
                || refresh.Denominator == 0
                || (refresh.Numerator as f64 / refresh.Denominator as f64).round() != hz as f64)
        {
            // A rejected preset can still leave a usable new monitor. Only
            // report it after a fresh identity and survivor check below.
            let resized = now.config.resize(target(&path), width, height, hz);
            if let Ok(screen) = resized.and_then(|plan| {
                activate(&now, &plan, &path, hz, allow, activation, Some(selection))
            }) {
                Chosen::record(chosen, &id, screen);
            }
        }
    }
    if let Some((slot, detached)) = vacancy {
        let selection = Selection {
            connector: &id,
            active_id: None,
        };
        let Some(screen) = growth.start_vacant(
            &now.config,
            &slot,
            &id,
            detached.as_ref(),
            unsaved::Seen::read,
            || {
                let plan = now.config.extend(slot, width, height, hz)?;
                activate(&now, &plan, &slot, hz, allow, activation, Some(selection))
            },
        )?
        else {
            recheck(&now.config.placements()?, allow)?;
            return Ok(None);
        };
        Chosen::record(chosen, &id, screen);
    }
    // A preview already on the desktop must be handed to normal session
    // cleanup even if cancellation arrived during the activation.
    let final_inv = current(allow)?;
    if !all_slots_active(&final_inv) || !unchanged_physical(before, &final_inv)? {
        return Err(CaptureError::DisplayModeChanged);
    }
    let actual = Snapshot::read(&final_inv, &monitors()?)?;
    let (added, screen) = actual.added(old).ok_or(CaptureError::DisplayModeChanged)?;
    if *added != id
        || final_inv.nodes != now.nodes
        || target(&screen.path) != target(&path)
        || !chosen
            .borrow()
            .as_ref()
            .is_some_and(|c| c.still_active(screen))
        || (activation == Activation::Session && !secondary(&screen.monitor))
    {
        return Err(CaptureError::DisplayModeChanged);
    }
    if let Some(prior) = prior {
        let seen = unsaved::Seen::read()?;
        let changed = target(&path);
        if !seen.matches(&final_inv.config)
            || !seen.secondary_added(prior, changed, &id)
            || !activation.verified(&seen, changed)
        {
            return Err(busy());
        }
    }
    unsaved::mark_session(id, activation == Activation::Session);
    Ok(Some(screen.monitor.clone()))
}

fn ensure_safe_growth_inventory(inv: &Inventory) -> Result<()> {
    // If no managed adapter was identified while another adapter failed PnP
    // resolution, refuse dynamic count growth so we never miscount active VDD
    // monitors as zero and inadvertently shrink the display count.
    if inv.nodes.is_empty() && inv.unresolved_adapters {
        return Err(error(
            "unresolved display adapter prevents safe MttVDD count growth",
        ));
    }
    Ok(())
}

pub(super) fn grow(
    before: &Inventory,
    preset: (u32, u32, u32),
    allow: bool,
    activation: Activation,
    cancelled: &dyn Fn() -> bool,
    report: Option<&dyn Fn(GrowthEvent)>,
) -> Result<Option<MonitorInfo>> {
    ensure_safe_growth_inventory(before)?;
    if !pipe::available() {
        return Err(error("no available inactive MttVDD path or driver pipe"));
    }
    let list = monitors()?;
    let first_id = display::next_id();
    let old = Snapshot::read(before, &list)?;
    let fresh = current(allow)?;
    ensure_safe_growth_inventory(&fresh)?;
    let fresh_list = monitors()?;
    let ids = |list: &[MonitorInfo]| list.iter().map(|m| m.id).collect::<HashSet<_>>();
    if fresh.nodes != before.nodes
        || !all_slots_active(before)
        || !all_slots_active(&fresh)
        || !Snapshot::read(&fresh, &fresh_list)?.same(&old)
        // One of them was replaced, maybe before `first_id` was read.
        || ids(&fresh_list) != ids(&list)
    {
        return Err(CaptureError::DisplayModeChanged);
    }
    let prior = baseline_for_add(before, true)?;
    let mut growth = Growth::new(activation, prior.as_ref(), cancelled);
    let witness = growth.witness_baseline(allow, report).and_then(|prior| {
        let witness =
            pending::Witness::begin(before, prior, &old.adapter, old.screens.keys(), preset);
        if witness.is_none() {
            tracing::warn!(stage = "growthWitnessUnavailable", "MttVDD growth");
        }
        witness
    });
    recheck(&before.config.placements()?, allow)?;
    // `first_id` is from the time of `old`: whatever changed after that is noticed.
    let restart = Restart {
        first_id,
        over: false,
    };
    if growth.cancelled() {
        return Ok(None);
    }
    growth.witness = Receipt::after_write(
        pipe::set_count(old.screens.len() + 1),
        witness,
        report,
        |witness, report| report(GrowthEvent::Issued(witness.issued())),
    )?;
    let chosen = RefCell::new(None);
    let mut handoff = Handoff::Skip;
    let result = run_with_rollback(
        || {
            let result = finish_grow(before, &old, restart, &chosen, preset, allow, &mut growth);
            if matches!(result, Err(CaptureError::DisplayModeChanged)) {
                growth.witness = None;
            }
            result
        },
        || {
            handoff = rollback_growth(
                before,
                &old,
                chosen.borrow().as_ref(),
                allow,
                prior.as_ref(),
            );
        },
    );
    if let Err(failure) = &result {
        match failure {
            CaptureError::DesktopSwitchAccessLost => {
                tracing::warn!(stage = "growthFinishAccessLost", "MttVDD growth");
            }
            CaptureError::DisplayModeChanged => {
                tracing::warn!(stage = "growthFinishChanged", "MttVDD growth");
            }
            _ => tracing::warn!(stage = "growthFinishFailed", "MttVDD growth"),
        }
    }
    if let Some((mut receipt, witness)) = growth.witness {
        receipt.handed_off = report_interruption(
            handoff,
            &result,
            session_ending,
            || crate::sync_thread_to_input_desktop(false).map(|_| ()),
            || witness.interrupted(),
            |note| (receipt.report)(GrowthEvent::Interrupted(note)),
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use super::super::tests::{path, resolved};
    use super::*;

    fn key(slot: u32) -> Connector {
        Connector {
            device: format!("test-{slot}"),
            instance: slot,
            technology: 1,
            edid: (1, 2),
        }
    }

    fn mock(adapter: u32, slots: &[(u32, u32)]) -> Result<Snapshot> {
        let mut inv = Inventory {
            config: Config::default(),
            nodes: HashMap::from([((0, adapter), 501)]),
            source_names: HashMap::new(),
            unresolved_adapters: false,
        };
        let mut list = Vec::new();
        for (i, &(number, _)) in slots.iter().enumerate() {
            let path = path(adapter, number);
            let name = format!("monitor-{adapter}-{number}");
            inv.config = resolved(inv.config.extend(path, 1920, 1080, 60)?);
            inv.source_names.insert(source(&path), name.clone());
            list.push(MonitorInfo {
                id: number,
                name,
                origin_x: (i * 1920) as i32,
                origin_y: 0,
                width: 1920,
                height: 1080,
                is_primary: i == 0,
                is_virtual: true,
                dpi_scale_percent: 100,
            });
        }
        inv.config.paths.reverse();
        list.reverse();
        Snapshot::from_inventory(&inv, &list, "driver".into(), |p| {
            let (_, slot) = slots.iter().find(|(id, _)| *id == target(p).2).unwrap();
            Ok(key(*slot))
        })
    }

    // Each snapshot with the next ID at that time. All IDs in it are of virtual monitors.
    fn watch(
        old: &Snapshot,
        first_id: u32,
        seen: &[(&Snapshot, u32)],
        known: &mut HashMap<u32, u32>,
    ) {
        let mut restart = Restart {
            first_id,
            over: false,
        };
        for (live, next_id) in seen {
            let ids: Vec<u32> = live.screens.values().map(|s| s.monitor.id).collect();
            restart.look(old, live, ids.into_iter(), *next_id, known);
        }
    }

    #[test]
    fn an_old_id_leads_to_the_monitor_after_each_start_of_the_driver() {
        let mut known = HashMap::new();
        let first = mock(2, &[(3, 0)]).unwrap();
        let second = mock(3, &[(4, 0), (5, 1)]).unwrap();
        watch(&first, 4, &[(&first, 4), (&second, 6)], &mut known);
        let third = mock(4, &[(6, 0), (7, 1), (8, 2)]).unwrap();
        watch(&second, 6, &[(&third, 9)], &mut known);
        assert_eq!([3, 4, 5].map(|id| follow(&known, id)), [6, 6, 7]);
        // The user replaced monitor 6 before the next start. The old ID does not lead there.
        let replaced = mock(4, &[(9, 0), (7, 1), (8, 2)]).unwrap();
        let fourth = mock(5, &[(10, 0), (11, 1), (12, 2)]).unwrap();
        watch(&replaced, 10, &[(&fourth, 13)], &mut known);
        assert_eq!([3, 6, 9].map(|id| follow(&known, id)), [6, 6, 10]);
    }

    #[test]
    fn a_monitor_that_may_be_another_one_is_not_followed() {
        let old = mock(2, &[(3, 0), (4, 1)]).unwrap();
        let partly = mock(3, &[(5, 0)]).unwrap();
        let back = mock(3, &[(5, 0), (6, 1)]).unwrap();
        let follows = |seen: &[(&Snapshot, u32)]| {
            let mut known = HashMap::new();
            watch(&old, 5, seen, &mut known);
            [3, 4].map(|id| follow(&known, id))
        };
        assert_eq!(follows(&[(&old, 5), (&partly, 6), (&back, 7)]), [5, 6]);
        // One is still away, or the driver has not stopped yet.
        assert_eq!(follows(&[(&old, 5), (&partly, 6)]), [3, 4]);
        // Replaced before all were back, before the driver stopped, or after all were back.
        let other = mock(3, &[(7, 0), (6, 1)]).unwrap();
        assert_eq!(follows(&[(&partly, 6), (&other, 8)]), [3, 4]);
        let early = mock(2, &[(5, 0), (4, 1)]).unwrap();
        let later = mock(3, &[(6, 0), (7, 1)]).unwrap();
        assert_eq!(follows(&[(&early, 6), (&later, 8)]), [3, 4]);
        assert_eq!(follows(&[(&back, 7), (&other, 8)]), [5, 6]);
        // Only the first complete look counts, even if a later one has the same IDs.
        let swapped = mock(3, &[(6, 0), (5, 1)]).unwrap();
        assert_eq!(follows(&[(&back, 7), (&swapped, 7)]), [5, 6]);
    }

    #[test]
    fn a_second_vacant_target_makes_the_count_ambiguous_even_on_a_busy_source() {
        let mut inv = Inventory {
            config: resolved(
                Config::default()
                    .extend(path(2, 0), 1920, 1080, 60)
                    .unwrap(),
            ),
            nodes: HashMap::from([((0, 2), 501)]),
            source_names: HashMap::new(),
            unresolved_adapters: false,
        };
        assert!(all_slots_active(&inv));
        inv.config.paths.extend([path(2, 1), path(2, 1)]);
        assert!(!all_slots_active(&inv));
        assert!(unique_vacancy(&inv).is_some());
        let mut extra = path(2, 2);
        extra.sourceInfo.id = 0;
        inv.config.paths.push(extra);
        assert!(unique_vacancy(&inv).is_none());
    }

    #[test]
    fn renumbered_adapter_and_reversed_priority_need_one_new_connector() {
        let old = mock(2, &[(0, 0)]).unwrap();
        let now = mock(3, &[(8, 0), (7, 1)]).unwrap();
        assert_eq!(now.added(&old).unwrap().1.monitor.id, 7);
        assert!(mock(3, &[(7, 7), (8, 8)]).unwrap().added(&old).is_none());
        assert!(mock(3, &[(7, 0), (8, 0)]).is_err());
        assert!(mock(3, &[(7, 0), (8, 1), (9, 2)])
            .unwrap()
            .added(&old)
            .is_none());
        let mut moved = mock(3, &[(7, 1), (8, 0)]).unwrap();
        assert!(moved.added(&old).is_none());
        moved.adapter = "different".into();
        assert!(!moved.same(&now));
    }

    #[test]
    #[ignore = "read-only check on a local MttVDD console"]
    fn local_mttvdd_stable_identity() {
        let inv = current(false).unwrap();
        assert!(inv.count() > 0);
        let first = Snapshot::read(&inv, &monitors().unwrap()).unwrap();
        let second = Snapshot::read(&current(false).unwrap(), &monitors().unwrap()).unwrap();
        assert!(second.same(&first));
    }

    #[test]
    fn unverified_restart_times_out_without_selecting_an_output() {
        let result = wait(
            Instant::now(),
            || Err(error("driver restarting")),
            |_| Ok(Some(())),
        );
        assert!(
            matches!(result, Err(CaptureError::Backend(message)) if message.contains("timed out"))
        );
    }

    #[test]
    fn a_failed_growth_takes_back_only_its_own_screen_and_never_the_count() {
        use GrowthRollback::*;
        let old = mock(2, &[(0, 0)]).unwrap();
        let with_new = mock(3, &[(8, 0), (9, 1)]).unwrap();
        let same_as_old = mock(3, &[(8, 0)]).unwrap();
        let two_extra = mock(3, &[(8, 0), (9, 1), (10, 2)]).unwrap();
        let empty = mock(2, &[]).unwrap();
        let first = mock(3, &[(7, 0)]).unwrap();
        for (old, live, physical_unchanged, has_prior_active, expected) in [
            (&old, &with_new, true, true, Deactivate),
            // Nothing is shown in the new slot. It stays for the next monitor.
            (&old, &same_as_old, true, true, NotNeeded),
            (&old, &with_new, false, true, Unsafe),
            (&old, &two_extra, true, true, Unsafe),
            (&empty, &first, true, true, Deactivate),
            // It is the only screen.
            (&empty, &first, true, false, Unsafe),
        ] {
            let chosen = live.added(old).map(|(id, screen)| Chosen {
                id: id.clone(),
                confirmed: screen.clone(),
            });
            let found = classify_growth_rollback(
                old,
                live,
                chosen.as_ref(),
                physical_unchanged,
                has_prior_active,
            );
            assert_eq!(found, expected);
        }
        // Once the new screen is known, another one that came on meanwhile is left alone.
        assert_eq!(
            classify_growth_rollback(&old, &with_new, None, true, true),
            Unsafe
        );
        let (id, screen) = with_new.added(&old).unwrap();
        let new = Chosen {
            id: id.clone(),
            confirmed: screen.clone(),
        };
        let other = mock(3, &[(8, 0), (10, 2)]).unwrap();
        let mut replaced = mock(3, &[(8, 0), (9, 1)]).unwrap();
        replaced.screens.get_mut(id).unwrap().monitor.id += 1;
        for (live, expected) in [
            (&with_new, Deactivate),
            (&other, Unsafe),
            (&replaced, Unsafe),
        ] {
            let found = classify_growth_rollback(&old, live, Some(&new), true, true);
            assert_eq!(found, expected);
        }

        let mut rollback_calls = 0;
        let ok: Result<u32> = run_with_rollback(|| Ok(42), || rollback_calls += 1);
        assert_eq!(ok.unwrap(), 42);
        assert_eq!(rollback_calls, 0);

        let err: Result<u32> = run_with_rollback(
            || Err(CaptureError::DisplayModeChanged),
            || rollback_calls += 1,
        );
        assert!(matches!(err, Err(CaptureError::DisplayModeChanged)));
        assert_eq!(rollback_calls, 1);
    }

    #[test]
    fn growth_rollback_tracks_the_last_confirmed_activation_and_resize() {
        let live = mock(3, &[(8, 0), (9, 1)]).unwrap();
        let id = key(1);
        let first = &live.screens[&id];
        let chosen = RefCell::new(None);
        let matches = |screen: &Screen| {
            chosen
                .borrow()
                .as_ref()
                .is_some_and(|c: &Chosen| c.still_active(screen))
        };
        assert!(!matches(first));
        Chosen::record(&chosen, &id, first.clone());
        assert!(matches(first));
        let mut next = first.clone();
        next.monitor.id += 1;
        assert!(!matches(&next));
        Chosen::record(&chosen, &id, next.clone());
        assert!(!matches(first));
        assert!(matches(&next));
        next.monitor.width = 1600;
        assert!(!matches(&next));
        Chosen::record(&chosen, &id, next.clone());
        assert!(matches(&next));
        next.monitor.id += 1;
        assert!(!matches(&next));
    }

    #[test]
    fn growth_partial_return_keeps_only_unmodified_original_survivors() {
        let restart = Restart {
            first_id: 5,
            over: false,
        };
        let old = mock(2, &[(3, 0), (4, 1)]).unwrap();
        let partial = |adapter, slots: &[(u32, u32)]| {
            restart.partial_return(&old, &mock(adapter, slots).unwrap())
        };
        assert!(partial(3, &[]));
        assert!(partial(2, &[(3, 0)]));
        assert!(partial(3, &[(5, 0)]));
        assert!(!partial(2, &[(5, 0)]));
        assert!(!partial(3, &[(3, 0)]));
        assert!(!partial(3, &[(5, 2)]));
        assert!(!partial(3, &[(5, 1)]));
        assert!(!partial(3, &[(5, 0), (6, 1)]));
        let mut live = mock(3, &[(5, 0), (6, 1)]).unwrap();
        live.screens.remove(&key(0));
        assert!(restart.partial_return(&old, &live));
        live.screens.get_mut(&key(1)).unwrap().monitor.origin_y += 1;
        assert!(!restart.partial_return(&old, &live));
        live.screens.get_mut(&key(1)).unwrap().monitor.origin_y -= 1;
        live.adapter.push('2');
        assert!(!restart.partial_return(&old, &live));
    }

    #[test]
    fn growth_restart_distinguishes_unpublished_dxgi_from_a_retired_id() {
        let restart = Restart {
            first_id: 5,
            over: false,
        };
        let mut live = mock(3, &[(5, 0)]).unwrap();
        let published = Ok(vec![live.screens.remove(&key(0)).unwrap().monitor]);
        assert!(!restart.published_gap(&Err(CaptureError::DisplayModeChanged), 6));
        assert!(!restart.published_gap(&published, 6));
        assert!(restart.published_gap(&published, 7));
        assert!(restart.published_gap(&Ok(Vec::new()), 6));
    }

    #[test]
    fn session_restart_rejects_a_retired_intermediate_id() {
        let restart = Restart {
            first_id: 7,
            over: false,
        };
        assert!(restart.accounted_for([2, 7, 8].into_iter(), 9));
        assert!(!restart.accounted_for([2, 8, 9].into_iter(), 10));
    }

    #[test]
    fn session_growth_detach_retries_unpublished_dxgi_but_not_lost_access_or_a_replaced_id() {
        let restart = Restart {
            first_id: 8,
            over: true,
        };
        let grown = mock(3, &[(8, 0), (9, 1)]).unwrap();
        let before = [0, 1].map(|slot| grown.screens[&key(slot)].monitor.clone());
        let poll = |outputs| {
            let Some(live) = published_after_detach(outputs)? else {
                return Ok(None);
            };
            Ok(restart.retired(&before, &live, 9, 10)?.then_some(()))
        };
        let mut reads = [
            Err(CaptureError::DisplayModeChanged),
            Ok(vec![before[0].clone()]),
        ]
        .into_iter();
        let restored = wait_until(Instant::now() + Duration::from_secs(5), || {
            poll(reads.next().unwrap())
        });
        assert!(matches!(restored, Ok(())));

        let expired = wait_until(Instant::now(), || {
            poll(Err(CaptureError::DisplayModeChanged))
        });
        assert!(
            matches!(expired, Err(CaptureError::Backend(message)) if message.contains("timed out"))
        );
        assert!(matches!(
            poll(Err(CaptureError::DesktopSwitchAccessLost)),
            Err(CaptureError::DesktopSwitchAccessLost)
        ));
        assert!(matches!(
            poll(Ok(vec![before[1].clone()])),
            Err(CaptureError::DisplayModeChanged)
        ));
    }

    #[test]
    fn session_growth_detach_waits_for_only_the_expected_dxgi_retirement() {
        let restart = Restart {
            first_id: 8,
            over: true,
        };
        let grown = mock(3, &[(8, 0), (9, 1)]).unwrap();
        let before = [0, 1].map(|slot| grown.screens[&key(slot)].monitor.clone());
        let survivors = &before[..1];
        assert!(!restart.retired(&before, &before, 9, 10).unwrap());
        assert!(restart.retired(&before, survivors, 9, 10).unwrap());

        // A different survivor, or even a short-lived new ID, invalidates ownership.
        let mut replacement = before[0].clone();
        replacement.id = 7;
        assert!(restart.retired(&before, &[replacement], 9, 10).is_err());
        assert!(restart.retired(&before, survivors, 9, 11).is_err());
        assert!(restart.retired(&before, &before[1..], 9, 10).is_err());
    }

    fn grown_vacancy() -> (unsaved::Seen, unsaved::Connected, Config, Path) {
        let desktop = |p| resolved(Config::default().extend(p, 1920, 1080, 60).unwrap());
        let old = desktop(path(2, 3));
        let prior =
            unsaved::Seen::new(HashMap::from([((0, 2, 3), key(0))]), &old, old.clone()).unwrap();
        let connected = HashMap::from([((0, 3, 8), key(0)), ((0, 3, 9), key(1))]);
        (prior, connected, desktop(path(3, 8)), path(3, 9))
    }

    #[test]
    fn growth_witness_requires_a_session_baseline_on_default_and_a_recipient() {
        let (prior, _, _, _) = grown_vacancy();
        let callback = |_: GrowthEvent| {
            panic!("unexpected report");
        };
        let session = Growth::new(Activation::Session, Some(&prior), &|| false);
        assert!(session.witness_baseline(false, Some(&callback)).is_some());
        assert!(session.witness_baseline(true, Some(&callback)).is_none());
        assert!(session.witness_baseline(false, None).is_none());
        let manual = Growth::new(Activation::Permanent, Some(&prior), &|| false);
        assert!(manual.witness_baseline(false, Some(&callback)).is_none());
        let headless = Growth::new(Activation::Session, None, &|| false);
        assert!(headless.witness_baseline(false, Some(&callback)).is_none());
    }

    #[test]
    fn growth_receipt_is_scoped_to_a_complete_write_with_a_witness() {
        let events = RefCell::new(Vec::new());
        let report = |event| {
            assert!(matches!(event, GrowthEvent::Revoked));
            events.borrow_mut().push("revoked");
        };
        let send = |written, witness| {
            Receipt::after_write(written, witness, Some(&report), |&(), _| {
                events.borrow_mut().push("issued");
            })
        };
        assert!(send(Err(error("short write")), Some(())).is_err());
        assert!(send(Ok(()), None).unwrap().is_none());
        assert!(events.borrow().is_empty());

        let mut witness = send(Ok(()), Some(())).unwrap();
        assert_eq!(*events.borrow(), ["issued"]);
        drop(witness.take());
        assert_eq!(*events.borrow(), ["issued", "revoked"]);
        drop(witness);
        assert_eq!(*events.borrow(), ["issued", "revoked"]);

        events.borrow_mut().clear();
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _witness = send(Ok(()), Some(())).unwrap();
            panic!("finish failed");
        }));
        assert!(unwound.is_err());
        assert_eq!(*events.borrow(), ["issued", "revoked"]);
    }

    #[test]
    fn growth_interruption_needs_an_unresolved_failure_and_lost_origin() {
        let no_probe = || -> Result<()> { panic!("unnecessary desktop probe") };
        let no_evidence = || -> Option<()> { panic!("unnecessary PnP read") };
        let no_report = |()| {
            panic!("reported an unproven interruption");
        };
        let mut live = mock(3, &[(8, 0), (9, 1)]).unwrap();
        let added = live.screens.remove(&key(1)).unwrap().monitor;
        for result in [
            Ok(None),
            Ok(Some(added)),
            Err(CaptureError::DisplayModeChanged),
        ] {
            assert!(!report_interruption(
                Handoff::Unconfirmed,
                &result,
                || true,
                no_probe,
                no_evidence,
                no_report,
            ));
        }
        let failure = Err(error("restart not verified"));
        for access in [Ok(()), Err(CaptureError::AccessLost), Err(busy())] {
            assert!(!report_interruption(
                Handoff::Unconfirmed,
                &failure,
                || false,
                || access,
                no_evidence,
                no_report,
            ));
        }
        assert!(report_interruption(
            Handoff::Unconfirmed,
            &failure,
            || true,
            no_probe,
            || None,
            no_report,
        ));
        for handoff in [
            Handoff::Unconfirmed,
            Handoff::AccessLost,
            Handoff::CheckDefault,
            Handoff::Skip,
        ] {
            let retained = report_interruption(
                handoff,
                &Err(CaptureError::DesktopSwitchAccessLost),
                || false,
                no_probe,
                || None,
                no_report,
            );
            assert_eq!(retained, handoff == Handoff::Unconfirmed);
        }
    }

    #[test]
    fn growth_rollback_ccd_failure_needs_lost_access_not_just_shutdown() {
        let (prior, _, _, _) = grown_vacancy();
        let saved = Save::Detach(&prior);
        let write = error("display apply failed (5)");
        let failure = Err(error("restart not verified"));
        for handoff in [
            Handoff::unreadable(&error("display configuration query failed (5)")),
            Handoff::detach_failed(saved, &write),
            Handoff::detach_failed(saved, &error("display validation failed (5)")),
        ] {
            for lost in [false, true] {
                let mut delivered = false;
                report_interruption(
                    handoff,
                    &failure,
                    || true,
                    || {
                        if lost {
                            Err(CaptureError::DesktopSwitchAccessLost)
                        } else {
                            Ok(())
                        }
                    },
                    || {
                        assert!(lost);
                        Some(())
                    },
                    |()| delivered = true,
                );
                assert_eq!(delivered, lost);
            }
        }
        for handoff in [
            Handoff::unreadable(&CaptureError::DisplayModeChanged),
            Handoff::detach_failed(saved, &busy()),
            Handoff::detach_failed(saved, &CaptureError::DisplayModeChanged),
            Handoff::detach_failed(Save::Preview, &write),
        ] {
            report_interruption(
                handoff,
                &Err(CaptureError::DesktopSwitchAccessLost),
                || true,
                || Err(CaptureError::DesktopSwitchAccessLost),
                || -> Option<()> { panic!("probed after a conflicting rollback") },
                |()| panic!("reported after a conflicting rollback"),
            );
        }
    }

    #[test]
    fn growth_interruption_reports_only_the_observed_addition_after_rollback() {
        let lost = CaptureError::DesktopSwitchAccessLost;
        let failed = || error("restart not verified");
        for (handoff, failure, ending, probe) in [
            (Handoff::unreadable(&lost), failed(), false, false),
            (Handoff::Unconfirmed, lost, false, false),
            (Handoff::Unconfirmed, failed(), true, false),
            (Handoff::Unconfirmed, failed(), false, true),
        ] {
            let mut rolled_back = false;
            let result = run_with_rollback(|| Err(failure), || rolled_back = true);
            let mut delivered = None;
            let handed_off = report_interruption(
                handoff,
                &result,
                || ending,
                || {
                    assert!(probe);
                    Err(CaptureError::DesktopSwitchAccessLost)
                },
                || {
                    assert!(rolled_back);
                    Some(key(1))
                },
                |note| delivered = Some(note),
            );
            assert!(handed_off);
            assert!(delivered == Some(key(1)));
        }
    }

    #[test]
    fn session_growth_cancel_during_restore_does_not_start_a_second_preview() {
        let (prior, connected, off, slot) = grown_vacancy();
        let stop = std::cell::Cell::new(false);
        let requested = || stop.get();
        for detached in [None, Some(&off)] {
            stop.set(false);
            let mut growth = Growth::new(Activation::Session, Some(&prior), &requested);
            assert!(!growth.cancelled());
            let result = run_with_rollback(
                || {
                    growth.start_vacant(
                        &off,
                        &slot,
                        &key(1),
                        detached,
                        || {
                            stop.set(true);
                            unsaved::Seen::new(connected.clone(), &off, off.clone())
                        },
                        || panic!("reactivated after cancellation"),
                    )
                },
                || panic!("rolled back an already restored display"),
            );
            assert!(matches!(result, Ok(None)));
        }
    }

    #[test]
    fn session_growth_cancel_requires_the_original_active_and_stored_survivors() {
        let (prior, connected, off, slot) = grown_vacancy();
        let added = resolved(off.extend(slot, 1920, 1080, 60).unwrap());
        let edited = resolved(Config::default().extend(path(3, 8), 1600, 900, 60).unwrap());
        let mut growth = Growth::new(Activation::Session, Some(&prior), &|| true);
        for (current, active, stored, detached) in [
            (&off, &off, &added, None),
            (&off, &added, &off, None),
            (&added, &added, &added, None),
            (&added, &added, &off, None),
            (&edited, &edited, &edited, None),
            (&off, &off, &off, Some(&edited)),
        ] {
            let result = growth.start_vacant(
                current,
                &slot,
                &key(1),
                detached,
                || unsaved::Seen::new(connected.clone(), stored, active.clone()),
                || panic!("started on an unverified vacancy"),
            );
            assert!(result.is_err());
        }
    }

    #[test]
    fn session_growth_late_cancellation_hands_back_the_active_output() {
        let (prior, connected, off, slot) = grown_vacancy();
        let active = mock(3, &[(8, 0), (9, 1)]).unwrap();
        for activation in [Activation::Session, Activation::Permanent] {
            let stop = std::cell::Cell::new(activation == Activation::Permanent);
            let requested = || stop.get();
            let mut growth = Growth::new(activation, Some(&prior), &requested);
            let result = growth.start_vacant(
                &off,
                &slot,
                &key(1),
                Some(&off),
                || unsaved::Seen::new(connected.clone(), &off, off.clone()),
                || {
                    stop.set(true);
                    Ok(active.screens[&key(1)].clone())
                },
            );
            assert_eq!(result.unwrap().unwrap().monitor.id, 9);
        }
    }

    #[test]
    fn session_growth_rollback_leaves_replaced_edited_and_primary_screens_alone() {
        let mut live = mock(3, &[(8, 0), (9, 1)]).unwrap();
        let screen = live.screens.get_mut(&key(1)).unwrap();
        let chosen = Chosen {
            id: key(1),
            confirmed: screen.clone(),
        };
        assert!(secondary(&screen.monitor) && chosen.still_active(screen));
        screen.monitor.id += 1;
        assert!(!chosen.still_active(screen));
        screen.monitor.id -= 1;
        screen.monitor.origin_x = 0;
        assert!(!chosen.still_active(screen));
        assert!(!secondary(&screen.monitor));
        screen.monitor.origin_x = 1920;
        screen.monitor.is_primary = true;
        assert!(!secondary(&screen.monitor));
    }

    #[test]
    fn unresolved_adapter_with_empty_managed_nodes_blocks_dynamic_growth() {
        let empty_unresolved = Inventory {
            config: Config::default(),
            nodes: HashMap::new(),
            source_names: HashMap::new(),
            unresolved_adapters: true,
        };
        assert!(ensure_safe_growth_inventory(&empty_unresolved).is_err());

        // When our managed VDD adapter IS identified, an unrelated failing adapter is safe.
        let known_with_unrelated_failure = Inventory {
            config: Config::default(),
            nodes: HashMap::from([((0, 2), 501)]),
            source_names: HashMap::new(),
            unresolved_adapters: true,
        };
        assert!(ensure_safe_growth_inventory(&known_with_unrelated_failure).is_ok());

        // True headless desktop (no unresolved adapters, no active VDD paths yet) stays allowed.
        let clean_headless = Inventory {
            config: Config::default(),
            nodes: HashMap::new(),
            source_names: HashMap::new(),
            unresolved_adapters: false,
        };
        assert!(ensure_safe_growth_inventory(&clean_headless).is_ok());
    }

    #[test]
    fn follow_stops_on_cycle_and_accounted_for_handles_underflow() {
        let chain = HashMap::from([(1, 2), (2, 3)]);
        assert_eq!(follow(&chain, 1), 3);

        let cycle = HashMap::from([(1, 2), (2, 1)]);
        assert!(matches!(follow(&cycle, 1), 1 | 2));

        let restart = Restart {
            first_id: 10,
            over: false,
        };
        assert!(!restart.accounted_for([10].into_iter(), 5));
        assert!(restart.accounted_for([10, 11].into_iter(), 12));
    }
}
