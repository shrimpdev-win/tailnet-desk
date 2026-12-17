use super::*;
use crate::topology::{connector, Connector};
use std::collections::HashSet;

struct Screen {
    path: Path,
    monitor: MonitorInfo,
}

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

    fn preserves(&self, old: &Self, except: Option<&Connector>) -> bool {
        self.adapter == old.adapter
            && old.screens.iter().all(|(id, screen)| {
                Some(id) == except
                    || self
                        .screens
                        .get(id)
                        .is_some_and(|now| now.unchanged(screen))
            })
    }

    fn added(&self, old: &Self) -> Option<(&Connector, &Screen)> {
        if self.screens.len() != old.screens.len() + 1 || !self.preserves(old, None) {
            return None;
        }
        self.screens
            .iter()
            .find(|(id, _)| !old.screens.contains_key(id))
    }

    fn removed(&self, old: &Self, id: &Connector) -> bool {
        old.screens.contains_key(id)
            && !self.screens.contains_key(id)
            && self.screens.len() + 1 == old.screens.len()
            && self.preserves(old, Some(id))
    }

    fn same(&self, old: &Self) -> bool {
        self.screens.len() == old.screens.len() && self.preserves(old, None)
    }
}

// A count command has no slot parameter. Only reverse an increment observed
// by this process on this adapter with exactly the same connectors present.
struct Growth {
    adapter: String,
    previous: HashSet<Connector>,
    added: Connector,
}

impl Growth {
    fn matches(&self, current: &Snapshot, selected: &Connector) -> bool {
        self.adapter == current.adapter
            && &self.added == selected
            && current.screens.contains_key(selected)
            && self.previous.len() + 1 == current.screens.len()
            && self
                .previous
                .iter()
                .all(|id| current.screens.contains_key(id))
    }
}

// All mutations are serialized by CHANGE, including the interval between
// taking a removal proof and issuing the command.
static GROWTH: Mutex<Vec<Growth>> = Mutex::new(Vec::new());

fn unchanged_physical(before: &Inventory, after: &Inventory) -> Result<bool> {
    let a = before.config.placements()?;
    let b = after.config.placements()?;
    let external = |i: &Inventory, p: &Placement| !i.nodes.contains_key(&(p.target.0, p.target.1));
    Ok(a.iter()
        .filter(|p| external(before, p))
        .eq(b.iter().filter(|p| external(after, p))))
}

fn wait<T>(
    seconds: u64,
    mut read: impl FnMut() -> Result<Inventory>,
    mut poll: impl FnMut(Inventory) -> Result<Option<T>>,
) -> Result<T> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        match read() {
            Ok(now) => {
                if let Some(data) = poll(now)? {
                    return Ok(data);
                }
            }
            Err(CaptureError::DesktopSwitchAccessLost) => {
                return Err(CaptureError::DesktopSwitchAccessLost)
            }
            // PnP, CCD and DXGI can be temporarily unavailable during restart.
            Err(_) => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(error(
                "timed out verifying MttVDD change; display count may have changed",
            ));
        }
        thread::sleep(remaining.min(Duration::from_millis(75)));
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
    ShrinkCount(usize),
    DeactivateCcd,
    Unsafe,
}

fn classify_growth_rollback(
    old: &Snapshot,
    live: &Snapshot,
    slots_active: bool,
    physical_unchanged: bool,
    has_prior_active: bool,
) -> GrowthRollback {
    if !physical_unchanged || live.adapter != old.adapter {
        return GrowthRollback::Unsafe;
    }
    if live.same(old) && slots_active {
        return GrowthRollback::NotNeeded;
    }
    if old.screens.is_empty() {
        return if live.added(old).is_some() && has_prior_active {
            GrowthRollback::DeactivateCcd
        } else {
            GrowthRollback::Unsafe
        };
    }
    if live.added(old).is_some() || (live.same(old) && !slots_active) {
        GrowthRollback::ShrinkCount(old.screens.len())
    } else {
        GrowthRollback::Unsafe
    }
}

fn rollback_count_with(
    previous_count: usize,
    set_count: impl FnOnce(usize) -> Result<()>,
    wait_restored: impl FnOnce() -> Result<()>,
) -> Result<()> {
    set_count(previous_count)?;
    wait_restored()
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

fn rollback_growth(before: &Inventory, old: &Snapshot, allow: bool) {
    let Ok(now) = current(allow) else {
        return;
    };
    let physical_unchanged = unchanged_physical(before, &now).unwrap_or(false);
    let Ok(list) = monitors() else {
        return;
    };
    let Ok(live) = Snapshot::read(&now, &list) else {
        return;
    };
    match classify_growth_rollback(
        old,
        &live,
        all_slots_active(&now),
        physical_unchanged,
        before.config.active().next().is_some(),
    ) {
        GrowthRollback::NotNeeded => {}
        GrowthRollback::ShrinkCount(previous_count) => {
            if let Err(err) = rollback_count_with(previous_count, pipe::set_count, || {
                wait(
                    5,
                    || current(allow),
                    |after| {
                        if !all_slots_active(&after)
                            || !unchanged_physical(before, &after).unwrap_or(false)
                        {
                            return Ok(None);
                        }
                        let Ok(live) = monitors().and_then(|list| Snapshot::read(&after, &list))
                        else {
                            return Ok(None);
                        };
                        Ok(live.same(old).then_some(()))
                    },
                )
            }) {
                tracing::warn!(
                    previous_count,
                    reason = %err,
                    "failed to roll back partial MttVDD growth"
                );
            }
        }
        GrowthRollback::DeactivateCcd => {
            if let Some((_, screen)) = live.added(old) {
                let path = screen.path;
                let outcome = now.config.without(target(&path)).and_then(|next| {
                    commit(&now, &next, &path, false, allow)?;
                    finalize(&now, &next, target(&path), None, allow).map(|_| ())
                });
                if let Err(err) = outcome {
                    tracing::warn!(
                        reason = %err,
                        "failed to deactivate partial MttVDD output"
                    );
                }
            }
        }
        GrowthRollback::Unsafe => {
            tracing::warn!("skipping MttVDD growth rollback because display state drifted");
        }
    }
}

fn finish_grow(
    before: &Inventory,
    old: &Snapshot,
    width: u32,
    height: u32,
    hz: u32,
    allow: bool,
) -> Result<(Connector, MonitorInfo)> {
    let mut vacant_since = None;
    let (now, path, id, active) = wait(
        10,
        || current(allow),
        |now| {
            if !unchanged_physical(before, &now).unwrap_or(false) {
                return Ok(None);
            }
            let Ok(live) = monitors().and_then(|list| Snapshot::read(&now, &list)) else {
                return Ok(None);
            };
            if let Some((id, screen)) = live.added(old) {
                if !all_slots_active(&now) {
                    return Ok(None);
                }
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
                                    return Ok(Some((now, path, id, false)));
                                }
                                return Ok(None);
                            }
                        }
                    }
                }
            }
            vacant_since = None;
            Ok(None)
        },
    )?;
    // Revalidate the chosen connector immediately before any mode change.
    if connector(&path)? != id {
        return Err(CaptureError::DisplayModeChanged);
    }
    if !active {
        let plan = now.config.extend(path, width, height, hz)?;
        activate(&now, &plan, &path, hz, allow)?;
    } else {
        let screen = &Snapshot::read(&now, &monitors()?)?;
        let (found, output) = screen.added(old).ok_or(CaptureError::DisplayModeChanged)?;
        if *found != id || target(&output.path) != target(&path) {
            return Err(CaptureError::DisplayModeChanged);
        }
        let refresh = path.targetInfo.refreshRate;
        if (output.monitor.width, output.monitor.height) != (width, height)
            || refresh.Denominator == 0
            || (refresh.Numerator as f64 / refresh.Denominator as f64).round() != hz as f64
        {
            // A rejected preset can still leave a usable new monitor. Only
            // report it after a fresh identity and survivor check below.
            let _ = now
                .config
                .resize(target(&path), width, height, hz)
                .and_then(|plan| activate(&now, &plan, &path, hz, allow));
        }
    }
    let final_inv = current(allow)?;
    if !all_slots_active(&final_inv) || !unchanged_physical(before, &final_inv)? {
        return Err(CaptureError::DisplayModeChanged);
    }
    let actual = Snapshot::read(&final_inv, &monitors()?)?;
    let (added, screen) = actual.added(old).ok_or(CaptureError::DisplayModeChanged)?;
    if *added != id {
        return Err(CaptureError::DisplayModeChanged);
    }
    Ok((id, screen.monitor.clone()))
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
    width: u32,
    height: u32,
    hz: u32,
    allow: bool,
) -> Result<MonitorInfo> {
    ensure_safe_growth_inventory(before)?;
    if !pipe::available() {
        return Err(error("no available inactive MttVDD path or driver pipe"));
    }
    let old = Snapshot::read(before, &monitors()?)?;
    let fresh = current(allow)?;
    ensure_safe_growth_inventory(&fresh)?;
    if fresh.nodes != before.nodes
        || !all_slots_active(before)
        || !all_slots_active(&fresh)
        || !Snapshot::read(&fresh, &monitors()?)?.same(&old)
    {
        return Err(CaptureError::DisplayModeChanged);
    }
    recheck(&before.config.placements()?, allow)?;
    pipe::set_count(old.screens.len() + 1)?;
    let (id, monitor) = run_with_rollback(
        || finish_grow(before, &old, width, height, hz, allow),
        || rollback_growth(before, &old, allow),
    )?;
    let mut history = GROWTH.lock().unwrap_or_else(|e| e.into_inner());
    if history
        .last()
        .is_some_and(|last| !last.matches(&old, &last.added))
    {
        history.clear();
    }
    history.push(Growth {
        adapter: old.adapter,
        previous: old.screens.into_keys().collect(),
        added: id,
    });
    Ok(monitor)
}

pub(super) struct Removal {
    old: Snapshot,
    selected: Connector,
}

pub(super) fn removal_proof(inv: &Inventory, list: &[MonitorInfo], path: &Path) -> Option<Removal> {
    if !(2..=MAX_MANAGED).contains(&inv.count()) || !all_slots_active(inv) || !pipe::available() {
        return None;
    }
    let old = Snapshot::read(inv, list).ok()?;
    let selected = connector(path).ok()?;
    let history = GROWTH.lock().unwrap_or_else(|e| e.into_inner());
    history
        .last()?
        .matches(&old, &selected)
        .then_some(Removal { old, selected })
}

fn prepare_shrink(
    before: &Inventory,
    path: &Path,
    proof: &Removal,
    ccd_saved: bool,
    allow_winlogon: bool,
) -> Result<()> {
    let now = current(allow_winlogon)?;
    let layout = now.config.placements()?;
    check_others(before, &layout, target(path))?;
    if before.nodes != now.nodes {
        return Err(CaptureError::DisplayModeChanged);
    }
    let current = Snapshot::read(&now, &monitors()?)?;
    let valid = if ccd_saved {
        current.removed(&proof.old, &proof.selected)
            && unique_vacancy(&now).is_some_and(|p| target(&p) == target(path))
    } else {
        current.same(&proof.old) && layout == before.config.placements()? && all_slots_active(&now)
    };
    if !valid || connector(path)? != proof.selected {
        return Err(CaptureError::DisplayModeChanged);
    }
    recheck(&layout, allow_winlogon)
}

fn removal_result(ccd: Result<()>, shrink: Result<()>) -> Result<()> {
    // The optional cleanup must not undo an already committed CCD success.
    ccd.or(shrink)
}

pub(super) fn shrink(
    before: &Inventory,
    path: &Path,
    proof: Removal,
    ccd: Result<()>,
    allow_winlogon: bool,
) -> Result<()> {
    let saved = ccd.is_ok();
    let result = prepare_shrink(before, path, &proof, saved, allow_winlogon).and_then(|()| {
        pipe::set_count(proof.old.screens.len() - 1)?;
        wait(
            8,
            || current(allow_winlogon),
            |after| {
                if !all_slots_active(&after) || !unchanged_physical(before, &after).unwrap_or(false)
                {
                    return Ok(None);
                }
                let Ok(live) = monitors().and_then(|list| Snapshot::read(&after, &list)) else {
                    return Ok(None);
                };
                Ok(live.removed(&proof.old, &proof.selected).then_some(()))
            },
        )
    });
    let mut history = GROWTH.lock().unwrap_or_else(|e| e.into_inner());
    if result.is_ok() {
        history.pop();
    } else {
        history.clear();
    }
    drop(history);
    // A failed optional pipe operation leaves a saved CCD removal valid.
    // A positively observed different survivor set is a separate topology
    // failure, not an optional cleanup failure.
    if saved && result.is_err() {
        if let Ok(after) = current(allow_winlogon) {
            if let Ok(live) = monitors().and_then(|list| Snapshot::read(&after, &list)) {
                if !live.removed(&proof.old, &proof.selected)
                    || !unchanged_physical(before, &after)?
                {
                    return Err(CaptureError::DisplayModeChanged);
                }
            }
        }
    }
    removal_result(ccd, result)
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
    fn shrinking_requires_known_growth_and_all_original_survivors() {
        let before = mock(2, &[(0, 0), (1, 1), (2, 2)]).unwrap();
        let proof = Growth {
            adapter: "driver".into(),
            previous: [key(0), key(1)].into(),
            added: key(2),
        };
        assert!(proof.matches(&before, &key(2)));
        assert!(!proof.matches(&before, &key(1)));
        let replaced = mock(3, &[(7, 0), (8, 3)]).unwrap();
        assert!(!replaced.removed(&before, &key(2)));
        for drift in 0..5 {
            let mut after = mock(3, &[(7, 0), (8, 1)]).unwrap();
            assert!(after.removed(&before, &key(2)));
            let screen = after.screens.get_mut(&key(1)).unwrap();
            match drift {
                0 => screen.monitor.origin_x += 1,
                1 => screen.monitor.is_primary = true,
                2 => screen.monitor.height += 1,
                3 => screen.path.targetInfo.refreshRate.Numerator += 1,
                _ => after.adapter = "different".into(),
            }
            assert!(!after.removed(&before, &key(2)));
        }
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
        let result = wait(0, || Err(error("driver restarting")), |_| Ok(Some(())));
        assert!(
            matches!(result, Err(CaptureError::Backend(message)) if message.contains("timed out"))
        );
    }

    #[test]
    fn saved_removal_survives_optional_pipe_failure() {
        let failed = || Err(error("pipe unavailable"));
        assert!(removal_result(Ok(()), failed()).is_ok());
        assert!(removal_result(failed(), Ok(())).is_ok());
        assert!(removal_result(failed(), failed()).is_err());
    }

    #[test]
    fn partial_growth_rollback_classifies_orphan_slots_and_protects_drift() {
        let old = mock(2, &[(0, 0)]).unwrap();
        let active_orphan = mock(3, &[(8, 0), (9, 1)]).unwrap();
        let same_as_old = mock(3, &[(8, 0)]).unwrap();
        let two_extra = mock(3, &[(8, 0), (9, 1), (10, 2)]).unwrap();
        let empty = mock(2, &[]).unwrap();
        let first_added = mock(3, &[(7, 0)]).unwrap();

        // Active orphan or vacant orphan after partial grow -> shrink back to old count.
        assert_eq!(
            classify_growth_rollback(&old, &active_orphan, true, true, true),
            GrowthRollback::ShrinkCount(1)
        );
        assert_eq!(
            classify_growth_rollback(&old, &same_as_old, false, true, true),
            GrowthRollback::ShrinkCount(1)
        );
        // No change took effect -> nothing to roll back.
        assert_eq!(
            classify_growth_rollback(&old, &same_as_old, true, true, true),
            GrowthRollback::NotNeeded
        );
        // Physical display drift or unexpected extra monitors -> refuse unsafe rollback.
        assert_eq!(
            classify_growth_rollback(&old, &active_orphan, true, false, true),
            GrowthRollback::Unsafe
        );
        assert_eq!(
            classify_growth_rollback(&old, &two_extra, true, true, true),
            GrowthRollback::Unsafe
        );
        // Transitioning from 0 -> 1 never tries SETDISPLAYCOUNT 0; deactivates via CCD only if physical output exists.
        assert_eq!(
            classify_growth_rollback(&empty, &first_added, true, true, true),
            GrowthRollback::DeactivateCcd
        );
        assert_eq!(
            classify_growth_rollback(&empty, &first_added, true, true, false),
            GrowthRollback::Unsafe
        );

        let mut rolled_back_to = None;
        let mut waited = false;
        rollback_count_with(
            1,
            |count| {
                rolled_back_to = Some(count);
                Ok(())
            },
            || {
                waited = true;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(rolled_back_to, Some(1));
        assert!(waited);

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
}
