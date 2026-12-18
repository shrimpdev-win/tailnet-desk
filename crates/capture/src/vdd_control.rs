//! Prefer prepared CCD paths. Only use MttVDD's count command for dynamic slots.
mod dynamic;
mod pipe;
#[cfg(test)]
mod tests;
use crate::{
    display::{self, Driver, OutputIds},
    topology::{self, source, source_name, target, Config, Endpoint, Path, Placement},
    CaptureError, MonitorInfo, VirtualDisplayStatus,
};
use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard, TryLockError},
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Devices::Display::{QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS},
    Foundation::LUID,
};

pub use crate::vdd_install::install_mtt_vdd;
pub(crate) static DISPLAY_MUTATION_LOCK: Mutex<()> = Mutex::new(());
const MAX_MANAGED: usize = 4;
type Result<T> = std::result::Result<T, CaptureError>;
fn error(msg: &str) -> CaptureError {
    CaptureError::Backend(msg.into())
}

fn try_lock_change(lock: &Mutex<()>) -> Result<MutexGuard<'_, ()>> {
    match lock.try_lock() {
        Ok(guard) => Ok(guard),
        Err(TryLockError::Poisoned(poisoned)) => {
            tracing::warn!("recovering poisoned virtual display change lock");
            Ok(poisoned.into_inner())
        }
        Err(TryLockError::WouldBlock) => Err(error("virtual display change in progress")),
    }
}

fn monitors() -> Result<Vec<MonitorInfo>> {
    Ok(OutputIds::default()
        .outputs()?
        .into_iter()
        .map(|o| o.info)
        .collect())
}

struct Inventory {
    config: Config,
    // Adapter LUID -> current PnP node, reverified immediately before applying.
    nodes: HashMap<(i32, u32), u32>,
    // Resolve each active source once. A failed lookup must not hide a clone.
    source_names: HashMap<Endpoint, String>,
    // True when at least one adapter in `config.paths` failed PnP resolution.
    unresolved_adapters: bool,
}
impl Inventory {
    fn read(driver: &Driver) -> Result<Self> {
        let config = Config::query(QDC_ALL_PATHS)?;
        Self::from_config(driver, config, source_name, topology::adapter_node)
    }

    fn from_config(
        driver: &Driver,
        config: Config,
        mut resolve_source: impl FnMut(&Path) -> Result<String>,
        mut resolve_adapter: impl FnMut(LUID) -> Result<u32>,
    ) -> Result<Self> {
        let mut source_names = HashMap::new();
        for p in config.active() {
            if let std::collections::hash_map::Entry::Vacant(entry) = source_names.entry(source(p))
            {
                entry.insert(resolve_source(p)?);
            }
        }
        let mut nodes = HashMap::new();
        let mut checked = std::collections::HashSet::new();
        let mut unresolved_adapters = false;
        for path in &config.paths {
            let adapter = path.targetInfo.adapterId;
            let key = (adapter.HighPart, adapter.LowPart);
            if !checked.insert(key) {
                continue;
            }
            match resolve_adapter(adapter) {
                Ok(node) => {
                    if driver.ready_nodes.contains(&node) {
                        nodes.insert(key, node);
                    }
                }
                Err(err) => {
                    unresolved_adapters = true;
                    tracing::debug!(
                        adapter_high = key.0,
                        adapter_low = key.1,
                        reason = %err,
                        "skipping unresolved display adapter during VDD inventory read"
                    );
                }
            }
        }
        Ok(Self {
            config,
            nodes,
            source_names,
            unresolved_adapters,
        })
    }
    fn managed(&self, p: &Path) -> bool {
        let (hi, lo, _) = target(p);
        self.nodes.contains_key(&(hi, lo))
    }
    fn count(&self) -> usize {
        self.config.active().filter(|p| self.managed(p)).count()
    }
    fn unused(&self) -> Option<Path> {
        self.config
            .paths
            .iter()
            .copied()
            .find(|p| self.managed(p) && self.config.vacant(p))
    }
    fn by_output(&self, monitor: &MonitorInfo) -> Option<Path> {
        let mut paths = self
            .config
            .active()
            .filter(|p| self.source_names.get(&source(p)) == Some(&monitor.name));
        let p = *paths.next()?;
        if paths.next().is_some() || !self.managed(&p) {
            return None;
        }
        let placements = self.config.placements().ok()?;
        let m = placements.iter().find(|m| m.target == target(&p))?.mode;
        (m.position.x == monitor.origin_x
            && m.position.y == monitor.origin_y
            && m.width == monitor.width
            && m.height == monitor.height)
            .then_some(p)
    }
}

pub fn probe_display_inventory() -> VirtualDisplayStatus {
    inventory_status(
        display::driver(),
        monitors(),
        Inventory::read,
        pipe::available,
    )
}

fn inventory_status(
    devices: Result<Driver>,
    outputs: Result<Vec<MonitorInfo>>,
    read: impl FnOnce(&Driver) -> Result<Inventory>,
    pipe_available: impl FnOnce() -> bool,
) -> VirtualDisplayStatus {
    let detected = devices
        .as_ref()
        .is_ok_and(|d| d.restart || !d.ready_nodes.is_empty());
    let mut status = display::status(detected, outputs.as_ref().map_or(0, |v| v.len() as u32));
    let mut failed = devices.is_err() || outputs.is_err();
    let single_driver = devices.as_ref().is_ok_and(|d| d.ready_nodes.len() == 1);
    let mut inventory = None;
    if let Ok(driver) = devices {
        if driver.restart {
            status.driver_state = "restartRequired".into();
        } else if !driver.ready_nodes.is_empty() {
            match read(&driver) {
                Ok(i) => inventory = Some(i),
                Err(_) => failed = true,
            }
        }
    }
    for m in outputs.iter().flatten() {
        let managed = inventory
            .as_ref()
            .is_some_and(|inv| inv.by_output(m).is_some());
        if m.is_virtual || managed {
            status.virtual_count += 1;
        }
        if managed {
            status.managed_monitor_ids.push(m.id);
        }
    }
    status.physical_count = status.display_count - status.virtual_count;
    if failed || status.managed_monitor_ids.len() > 8 {
        status.headless_detected = false;
        status.driver_state = "enumerationError".into();
        status.managed_monitor_ids.clear();
    } else if let Some(i) = inventory {
        let can_add = i.count() < MAX_MANAGED
            && (i.unused().is_some()
                || (single_driver
                    && i.nodes.len() <= 1
                    && !(i.nodes.is_empty() && i.unresolved_adapters)
                    && i.count() == status.managed_monitor_ids.len()
                    && dynamic::all_slots_active(&i)
                    && pipe_available()));
        let can_remove = i.config.active().count() > 1
            && status.display_count > 1
            && outputs.iter().flatten().any(|m| {
                !m.is_primary
                    && (m.origin_x, m.origin_y) != (0, 0)
                    && status.managed_monitor_ids.contains(&m.id)
            });
        status.can_manage = can_add || can_remove;
    }
    status
}

fn current(allow_winlogon: bool) -> Result<Inventory> {
    crate::sync_thread_to_input_desktop(allow_winlogon)?;
    let d = display::driver()?;
    if d.restart {
        return Err(error("MttVDD requires restart or device repair"));
    }
    if d.ready_nodes.is_empty() {
        return Err(error("MttVDD is not installed"));
    }
    Inventory::read(&d)
}

// All paths except the selected MttVDD endpoint must retain their relative
// priority and exact source and target modes throughout the transaction.
fn check_others(before: &Inventory, layout: &[Placement], changed: Endpoint) -> Result<()> {
    let original = before.config.placements()?;
    if !before.nodes.contains_key(&(changed.0, changed.1))
        || !original
            .iter()
            .filter(|p| p.target != changed)
            .eq(layout.iter().filter(|p| p.target != changed))
    {
        return Err(CaptureError::DisplayModeChanged);
    }
    Ok(())
}

fn verify_snapshot(expected: &[Placement], live: &Config) -> Result<()> {
    if live.placements()? != expected {
        return Err(CaptureError::DisplayModeChanged);
    }
    Ok(())
}

// Re-query after validation and PnP lookups, immediately before each write.
fn recheck(expected: &[Placement], allow_winlogon: bool) -> Result<()> {
    verify_snapshot(expected, &Config::query(QDC_ONLY_ACTIVE_PATHS)?)?;
    crate::sync_thread_to_input_desktop(allow_winlogon).map(|_| ())
}

fn commit(
    before: &Inventory,
    next: &Config,
    selected: &Path,
    pending: bool,
    allow_winlogon: bool,
) -> Result<()> {
    let changed = target(selected);
    check_others(
        before,
        &next.planned_placements(pending.then_some(changed))?,
        changed,
    )?;
    if pending {
        next.validate_pending()?;
    } else {
        next.validate()?;
    }
    let expected = before.config.placements()?;
    let fresh = current(allow_winlogon)?;
    if expected != fresh.config.placements()?
        || before.nodes != fresh.nodes
        || before.source_names != fresh.source_names
        || !fresh.config.paths.iter().any(|p| {
            target(p) == target(selected)
                && source(p) == source(selected)
                && fresh.managed(p)
                && if pending && !expected.iter().any(|m| m.target == changed) {
                    fresh.config.vacant(p)
                } else {
                    fresh.config.active().any(|a| target(a) == target(p))
                }
        })
    {
        return Err(CaptureError::DisplayModeChanged);
    }
    recheck(&expected, allow_winlogon)?;
    if pending {
        next.preview_allow_changes(changed)
    } else {
        next.preview()
    }
}

fn check_preset(width: u32, height: u32, refresh_hz: u32) -> Result<()> {
    if !(640..=7680).contains(&width)
        || !(480..=4320).contains(&height)
        || !(24..=240).contains(&refresh_hz)
    {
        return Err(error("invalid virtual display resolution or refresh rate"));
    }
    Ok(())
}

pub fn add_virtual_monitor(width: u32, height: u32, refresh_hz: u32) -> Result<MonitorInfo> {
    add_virtual_monitor_with_policy(width, height, refresh_hz, false)
}

/// For service workers explicitly authorized to manage the active Winlogon desktop.
pub fn add_virtual_monitor_secure(width: u32, height: u32, refresh_hz: u32) -> Result<MonitorInfo> {
    add_virtual_monitor_with_policy(width, height, refresh_hz, true)
}

pub fn add_virtual_monitor_with_policy(
    width: u32,
    height: u32,
    refresh_hz: u32,
    allow_winlogon: bool,
) -> Result<MonitorInfo> {
    check_preset(width, height, refresh_hz)?;
    let _change = try_lock_change(&DISPLAY_MUTATION_LOCK)?;
    let before = current(allow_winlogon)?;
    if before.count() >= MAX_MANAGED {
        return Err(error("MttVDD four-display limit reached"));
    }
    if let Some(path) = before.unused() {
        let next = before.config.extend(path, width, height, refresh_hz)?;
        return activate(&before, &next, &path, refresh_hz, allow_winlogon);
    }
    dynamic::grow(&before, width, height, refresh_hz, allow_winlogon)
}

fn activate(
    before: &Inventory,
    plan: &Config,
    path: &Path,
    hz: u32,
    allow_winlogon: bool,
) -> Result<MonitorInfo> {
    commit(before, plan, path, true, allow_winlogon)?;
    finalize(before, plan, target(path), Some(hz), allow_winlogon)?
        .ok_or(CaptureError::DisplayModeChanged)
}

pub fn remove_virtual_monitor(monitor_id: u32) -> Result<()> {
    remove_virtual_monitor_with_policy(monitor_id, false)
}

/// For service workers explicitly authorized to manage the active Winlogon desktop.
pub fn remove_virtual_monitor_secure(monitor_id: u32) -> Result<()> {
    remove_virtual_monitor_with_policy(monitor_id, true)
}

pub fn remove_virtual_monitor_with_policy(monitor_id: u32, allow_winlogon: bool) -> Result<()> {
    let _change = try_lock_change(&DISPLAY_MUTATION_LOCK)?;
    let before = current(allow_winlogon)?;
    let outputs = monitors()?;
    let monitor = outputs
        .iter()
        .find(|m| m.id == monitor_id)
        .ok_or(CaptureError::MonitorNotFound(monitor_id))?;
    let path = before
        .by_output(monitor)
        .ok_or_else(|| error("not a unique active MttVDD output"))?;
    if before.config.active().count() <= 1 {
        return Err(error("cannot remove the only active display"));
    }
    if monitor.is_primary || (monitor.origin_x, monitor.origin_y) == (0, 0) {
        return Err(error(
            "choose a different primary display before removing this output",
        ));
    }
    let proof = dynamic::removal_proof(&before, &outputs, &path);
    let ccd = before.config.without(target(&path)).and_then(|next| {
        commit(&before, &next, &path, false, allow_winlogon)?;
        finalize(&before, &next, target(&path), None, allow_winlogon).map(|_| ())
    });
    if let Some(proof) = proof {
        return dynamic::shrink(&before, &path, proof, ccd, allow_winlogon);
    }
    ccd
}

fn finalize(
    before: &Inventory,
    plan: &Config,
    changed: Endpoint,
    hz: Option<u32>,
    allow_winlogon: bool,
) -> Result<Option<MonitorInfo>> {
    let mut saved = None;
    let result =
        wait_for_change(before, plan, changed, hz, allow_winlogon).and_then(|(config, output)| {
            let expected = saved.insert(save_verified(before, &config, changed, allow_winlogon)?);
            verify_snapshot(expected, &Config::query(QDC_ONLY_ACTIVE_PATHS)?)?;
            Ok(output)
        });
    if result.is_err() && before.config.active().next().is_some() {
        // A relaxed preview can also move a physical screen. Restore only
        // when the complete set of source/target pairs still matches our plan.
        if let Ok(now) = current(allow_winlogon) {
            let observed = now.config.placements()?;
            if before.nodes == now.nodes && observed != before.config.placements()? {
                let Some(restore_mode) = rollback_mode(plan, &observed, saved.as_deref()) else {
                    return result;
                };
                let mut restore = before.config.clone();
                restore.paths.retain(|p| {
                    p.flags & windows::Win32::Graphics::Gdi::DISPLAYCONFIG_PATH_ACTIVE != 0
                });
                restore.validate()?;
                recheck(&observed, allow_winlogon)?;
                match restore_mode {
                    Rollback::Preview => restore.preview()?,
                    Rollback::Persist => restore.persist()?,
                }
                verify_snapshot(
                    &before.config.placements()?,
                    &Config::query(QDC_ONLY_ACTIVE_PATHS)?,
                )?;
            }
        }
    }
    result
}

#[derive(Debug, PartialEq, Eq)]
enum Rollback {
    Preview,
    Persist,
}

// A completed database write can only be rolled back if the exact saved
// layout is still active. Do not overwrite a later user change.
fn rollback_mode(
    plan: &Config,
    observed: &[Placement],
    saved: Option<&[Placement]>,
) -> Option<Rollback> {
    match saved {
        Some(expected) => (expected == observed).then_some(Rollback::Persist),
        None => matches_plan(plan, observed).then_some(Rollback::Preview),
    }
}

fn matches_plan(plan: &Config, observed: &[Placement]) -> bool {
    plan.active().count() == observed.len()
        && plan.active().all(|p| {
            observed
                .iter()
                .any(|m| m.source == source(p) && m.target == target(p))
        })
}

fn save_verified(
    before: &Inventory,
    config: &Config,
    changed: Endpoint,
    allow_winlogon: bool,
) -> Result<Vec<Placement>> {
    // Save the exact, observed active modes, not the partial requested mode.
    config.validate()?;
    let expected = config.placements()?;
    check_others(before, &expected, changed)?;
    let fresh = current(allow_winlogon)?;
    if fresh.nodes != before.nodes {
        return Err(CaptureError::DisplayModeChanged);
    }
    verify_snapshot(&expected, &fresh.config)?;
    recheck(&expected, allow_winlogon)?;
    config.persist()?;
    Ok(expected)
}

// CCD may complete before DXGI publishes the corresponding output. Do not
// report a successful change until both the target and the other paths agree.
fn wait_for_change(
    before: &Inventory,
    plan: &Config,
    changed: Endpoint,
    hz: Option<u32>,
    allow_winlogon: bool,
) -> Result<(Config, Option<MonitorInfo>)> {
    let expected = plan.planned_placements(hz.map(|_| changed))?;
    let requested = expected.iter().find(|p| p.target == changed);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        crate::sync_thread_to_input_desktop(allow_winlogon).map(|_| ())?;
        if let Ok(config) = Config::query(QDC_ONLY_ACTIVE_PATHS) {
            let actual = config.placements()?;
            check_others(before, &actual, changed)?;
            let observed = actual.iter().find(|p| p.target == changed);
            let ready = match (observed, requested, hz) {
                (None, None, None) => true,
                (Some(a), Some(b), Some(hz)) => {
                    a.source == b.source
                        && a.mode == b.mode
                        && a.refresh.1 != 0
                        && (a.refresh.0 as f64 / a.refresh.1 as f64).round() == hz as f64
                }
                _ => false,
            };
            if ready && actual.len() == expected.len() {
                let fresh = current(allow_winlogon)?;
                if fresh.config.placements()? != actual {
                    return Err(CaptureError::DisplayModeChanged);
                }
                let list = monitors()?;
                if hz.is_none() {
                    return Ok((config, None));
                }
                if let Some(mut m) = list
                    .into_iter()
                    .find(|m| fresh.by_output(m).is_some_and(|p| target(&p) == changed))
                {
                    m.is_virtual = true;
                    return Ok((config, Some(m)));
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(error("timed out waiting for virtual display"));
        }
        thread::sleep(Duration::from_millis(50));
    }
}
