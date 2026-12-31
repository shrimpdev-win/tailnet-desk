//! Prefer prepared CCD paths. Only use MttVDD's count command for dynamic slots.
mod dynamic;
mod pending;
mod pipe;
#[cfg(test)]
mod tests;
mod unsaved;
#[cfg(test)]
mod unsaved_tests;
use crate::{
    display::{self, Driver, OutputIds},
    topology::{self, source, source_name, target, Config, Endpoint, Path, Placement},
    CaptureError, MonitorInfo, VirtualDisplayStatus,
};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex, MutexGuard, TryLockError, Weak,
    },
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Devices::Display::{QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS},
    Foundation::LUID,
};

pub use crate::vdd_install::{
    install_mtt_vdd, install_mtt_vdd_elevated, install_mtt_vdd_via_elevated_helper,
    is_process_elevated, VDD_EXIT_FAILED, VDD_EXIT_NOT_ELEVATED, VDD_EXIT_OK, VDD_EXIT_TIMEOUT,
    VDD_INSTALL_ARG,
};
pub use pending::{recover_interrupted_growth, GrowthRecovery, InterruptedGrowth, IssuedGrowth};

/// Evidence for one session display-count change, in publication order.
pub enum GrowthEvent {
    /// The complete command was written. This alone never authorizes removal.
    Issued(IssuedGrowth),
    /// Discard the outstanding receipt, including on a successful add.
    Revoked,
    /// A proven interruption supersedes the receipt.
    Interrupted(InterruptedGrowth),
}
pub(crate) static DISPLAY_MUTATION_LOCK: Mutex<()> = Mutex::new(());
const MAX_MANAGED: usize = 4;
const DRIVER_RESTART_SECS: u64 = 10;
const LAYOUT_APPLY_SECS: u64 = 5;
/// A driver restart can require detaching the new output and then activating it again.
pub const ADD_SETTLE_TIME: Duration =
    Duration::from_secs(DRIVER_RESTART_SECS + 2 * LAYOUT_APPLY_SECS);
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
    /// Looks at every screen but the one that is being added or removed.
    fn has_temporary_mode(&self, changed: Endpoint, is_temporary: impl Fn(&str) -> bool) -> bool {
        self.config
            .active()
            .filter(|p| target(p) != changed)
            .filter_map(|p| self.source_names.get(&source(p)))
            .any(|name| is_temporary(name))
    }
    fn count(&self) -> usize {
        self.config.active().filter(|p| self.managed(p)).count()
    }
    fn duplicated(&self) -> bool {
        let mut managed = self.config.active().filter(|p| self.managed(p));
        managed.any(|p| {
            self.config
                .active()
                .filter(|q| source(q) == source(p))
                .count()
                > 1
        })
    }
    // Growth restarts the driver and must preserve even unmanaged screens.
    fn shared_active_source(&self) -> bool {
        let mut sources = std::collections::HashSet::new();
        self.config.active().any(|p| !sources.insert(source(p)))
    }
    fn unused(&self) -> Option<Path> {
        self.unused_where(|_| true)
    }
    fn unused_where(&self, eligible: impl Fn(Endpoint) -> bool) -> Option<Path> {
        self.config
            .paths
            .iter()
            .copied()
            .find(|p| self.managed(p) && self.config.vacant(p) && eligible(target(p)))
    }
    fn add_blocked(
        &self,
        reported: usize,
        pipe: Pipe,
        has_preview: impl FnOnce() -> bool,
    ) -> Option<&'static str> {
        let used = self.count();
        if used >= MAX_MANAGED {
            return Some("noFreeSlot");
        }
        if self.unused().is_some() {
            return None;
        }
        // Growing the driver may store every active screen. An existing session
        // preview can use a vacant slot, but waiting cannot create one safely.
        if pipe == Pipe::Silent
            || !dynamic::all_slots_active(self)
            || self.shared_active_source()
            || has_preview()
        {
            return Some("noFreeSlot");
        }
        match pipe {
            Pipe::Busy => Some("busy"),
            Pipe::Answers
                if self.nodes.len() <= 1
                    && !(self.nodes.is_empty() && self.unresolved_adapters)
                    && used == reported =>
            {
                None
            }
            _ => Some("noFreeSlot"),
        }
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

/// The device whose pipe has answered. Windows gives no device the number 0.
static ANSWERED: AtomicU32 = AtomicU32::new(0);

pub fn probe_display_inventory() -> VirtualDisplayStatus {
    inventory_status(
        display::driver(),
        monitors(),
        Inventory::read,
        pipe::available,
        &ANSWERED,
    )
}

/// What one look learned about the pipe that is asked for another screen.
#[derive(Clone, Copy, PartialEq)]
enum Pipe {
    Answers,
    /// It is away for a moment: the same driver has answered before.
    Busy,
    /// Older drivers have no pipe at all, and of several nobody knows which one answers.
    Silent,
}

/// A device that has answered is kept in `answered` until it is gone or switched off. Another
/// look can change that at any time, so all of this one depends on what it read at first.
fn ask_pipe(driver: &Driver, available: impl FnOnce() -> bool, answered: &AtomicU32) -> Pipe {
    let before = answered.load(Ordering::Relaxed);
    // Not if another look has just found the driver that is there now.
    let keep = |old, new| {
        let _ = answered.compare_exchange(old, new, Ordering::Relaxed, Ordering::Relaxed);
    };
    let known = driver.ready_nodes.contains(&before);
    if !known {
        keep(before, 0);
    }
    let mut nodes = driver.ready_nodes.iter();
    let (Some(&node), None) = (nodes.next(), nodes.next()) else {
        return Pipe::Silent;
    };
    if available() {
        keep(if known { before } else { 0 }, node);
        Pipe::Answers
    } else if before == node {
        Pipe::Busy
    } else {
        Pipe::Silent
    }
}

fn inventory_status(
    devices: Result<Driver>,
    outputs: Result<Vec<MonitorInfo>>,
    read: impl FnOnce(&Driver) -> Result<Inventory>,
    pipe_available: impl FnOnce() -> bool,
    answered: &AtomicU32,
) -> VirtualDisplayStatus {
    let detected = devices
        .as_ref()
        .is_ok_and(|d| d.restart || !d.ready_nodes.is_empty());
    let mut status = display::status(detected, outputs.as_ref().map_or(0, |v| v.len() as u32));
    let mut failed = devices.is_err() || outputs.is_err();
    // Asked every time, not only when a slot is missing: then a restart of the driver is known
    // for what it is.
    let pipe = devices
        .as_ref()
        .map_or(Pipe::Silent, |d| ask_pipe(d, pipe_available, answered));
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
        let blocked = i.add_blocked(status.managed_monitor_ids.len(), pipe, || {
            unsaved::active_preview(&i)
        });
        status.can_add = blocked.is_none();
        status.add_unavailable_reason = blocked.map(String::from);
        status.virtual_duplicated = i.duplicated();
        status.can_remove = i.config.active().count() > 1
            && status.display_count > 1
            && outputs.iter().flatten().any(|m| {
                !m.is_primary
                    && (m.origin_x, m.origin_y) != (0, 0)
                    && status.managed_monitor_ids.contains(&m.id)
            });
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

// While Windows rearranges the screens, a read can fail for a moment. Only that is tried
// again. A layout that can be read counts as it is, and a lost desktop or a driver that has
// to restart ends the change at once.
fn read_again<T>(deadline: Instant, mut read: impl FnMut() -> Result<T>) -> Result<T> {
    let stays = |err: &CaptureError| match err {
        CaptureError::DesktopSwitchAccessLost => true,
        CaptureError::Backend(message) => message.starts_with("MttVDD"),
        _ => false,
    };
    loop {
        let result = read();
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || result.as_ref().err().is_none_or(stays) {
            return result;
        }
        thread::sleep(left.min(Duration::from_millis(50)));
    }
}

fn verify_live(
    expected: &[Placement],
    deadline: Instant,
    mut live: impl FnMut() -> Result<Config>,
) -> Result<()> {
    if read_again(deadline, || live()?.placements())? != expected {
        return Err(CaptureError::DisplayModeChanged);
    }
    Ok(())
}

// The last look before the layout is saved.
fn verify_unchanged(
    before: &Inventory,
    expected: &[Placement],
    deadline: Instant,
    mut current: impl FnMut() -> Result<Inventory>,
    live: impl FnMut() -> Result<Config>,
) -> Result<()> {
    let layout = read_again(deadline, || {
        let fresh = current()?;
        if fresh.nodes != before.nodes {
            return Ok(None);
        }
        fresh.config.placements().map(Some)
    })?;
    if layout.as_deref() != Some(expected) {
        return Err(CaptureError::DisplayModeChanged);
    }
    verify_live(expected, deadline, live)
}

fn commit(
    before: &Inventory,
    next: &Config,
    selected: &Path,
    pending: bool,
    allow_winlogon: bool,
    identity: Option<Selection<'_>>,
    database: Option<&unsaved::Seen>,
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
    if let Some(selection) = identity {
        if !selection.matches(&fresh, selected)? {
            return Err(CaptureError::DisplayModeChanged);
        }
    }
    if let Some(prior) = database {
        let now = unsaved::Seen::read()?;
        if !now.matches(&fresh.config) || !now.unchanged_database(prior) {
            return Err(busy());
        }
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
    add_session_monitor(
        width,
        height,
        refresh_hz,
        allow_winlogon,
        false,
        &|| false,
        None,
    )?
    .ok_or(CaptureError::DisplayModeChanged)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Activation {
    Permanent,
    Session,
}

impl Activation {
    fn verified(self, seen: &unsaved::Seen, changed: Endpoint) -> bool {
        match self {
            Self::Session => seen.preview_only(changed),
            Self::Permanent => seen.can_store(changed),
        }
    }

    fn save(self) -> Save<'static> {
        match self {
            Self::Session => Save::Preview,
            Self::Permanent => Save::Normal,
        }
    }

    fn new(cleanup: bool, before: &Config) -> Self {
        if cleanup && before.active().next().is_some() {
            Self::Session
        } else {
            Self::Permanent
        }
    }
}

/// Preview cleanup-enabled outputs only when another screen can survive removal.
/// `cancelled` must not block or acquire session locks. `None` means we stopped
/// before changing the layout or verified its restoration after a driver restart.
/// `report` receives count receipts and interruption evidence. It runs under
/// the display lock and must not perform I/O or wait for another thread.
pub fn add_session_monitor(
    width: u32,
    height: u32,
    refresh_hz: u32,
    allow_winlogon: bool,
    cleanup: bool,
    cancelled: &dyn Fn() -> bool,
    report: Option<&dyn Fn(GrowthEvent)>,
) -> Result<Option<MonitorInfo>> {
    check_preset(width, height, refresh_hz)?;
    let _change = try_lock_change(&DISPLAY_MUTATION_LOCK)?;
    let before = current(allow_winlogon)?;
    if before.count() >= MAX_MANAGED {
        return Err(error("MttVDD four-display limit reached"));
    }
    let activation = Activation::new(cleanup, &before.config);
    if activation == Activation::Session && cancelled() {
        return Ok(None);
    }
    if let Some(path) = before.unused() {
        let path = if activation == Activation::Session {
            let seen = unsaved::Seen::read()?;
            before
                .unused_where(|id| seen.preview_slot(id))
                .ok_or_else(busy)?
        } else {
            path
        };
        let next = before.config.extend(path, width, height, refresh_hz)?;
        if activation == Activation::Session && cancelled() {
            return Ok(None);
        }
        return activate(
            &before,
            &next,
            &path,
            refresh_hz,
            allow_winlogon,
            activation,
            None,
        )
        .map(|screen| Some(screen.monitor));
    }
    if before.shared_active_source() {
        return Err(error("no free slot with duplicated displays"));
    }
    dynamic::grow(
        &before,
        (width, height, refresh_hz),
        allow_winlogon,
        activation,
        cancelled,
        report,
    )
}

fn busy() -> CaptureError {
    error("virtual display change in progress")
}

// A driver restart can save every active output, even for a preview.
fn baseline_for_add(before: &Inventory, growth: bool) -> Result<Option<unsaved::Seen>> {
    if before.config.active().next().is_none() {
        return Ok(None);
    }
    if before
        .source_names
        .values()
        .any(|name| crate::display_mode::is_temporary(name))
    {
        return Err(busy());
    }
    let seen = unsaved::Seen::read().map_err(|_| busy())?;
    if !seen.matches(&before.config) || !seen.ready_to_add(growth) {
        if unsaved::active_preview(before) {
            return Err(error("no free slot while a temporary display is active"));
        }
        return Err(busy());
    }
    Ok(Some(seen))
}

#[derive(Clone)]
struct Activated {
    monitor: MonitorInfo,
    path: Path,
}

#[derive(Clone, Copy)]
struct Selection<'a> {
    connector: &'a topology::Connector,
    active_id: Option<u32>,
}

impl Selection<'_> {
    fn matches(self, inv: &Inventory, path: &Path) -> Result<bool> {
        if topology::connector(path)? != *self.connector {
            return Ok(false);
        }
        let Some(id) = self.active_id else {
            return Ok(true);
        };
        Ok(monitors()?.iter().any(|m| {
            m.id == id
                && inv
                    .by_output(m)
                    .is_some_and(|p| source(&p) == source(path) && target(&p) == target(path))
        }))
    }
}

fn activate(
    before: &Inventory,
    plan: &Config,
    path: &Path,
    hz: u32,
    allow_winlogon: bool,
    activation: Activation,
    selected: Option<Selection<'_>>,
) -> Result<Activated> {
    apply(
        before,
        plan,
        path,
        Some(hz),
        allow_winlogon,
        activation.save(),
        selected,
    )?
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
    remove_locked(monitor_id, allow_winlogon)
}

/// Removes a monitor that this process added earlier, also if it got another ID since then.
/// True if it is gone, false if that has to be tried again. Only for `Leftovers`, which holds
/// `DISPLAY_MUTATION_LOCK`: all monitors are away while another one is being added.
pub fn remove_added_monitor(monitor_id: u32) -> bool {
    let id = dynamic::present_id(monitor_id);
    settle_added_monitor(id, current(false), monitors, |before, monitor, path| {
        // A new output can occupy the same connector before the layout is applied.
        // commit must still find the exact process-local ID on this path.
        let connector = topology::connector(path)?;
        let selected = Selection {
            connector: &connector,
            active_id: Some(id),
        };
        remove_path_locked(before, monitor, path, false, Some(selected))
    })
}

fn cleanup_path(inv: &Inventory, list: &[MonitorInfo], output: &MonitorInfo) -> Option<Path> {
    let path = inv.by_output(output)?;
    (path.targetInfo.targetAvailable.as_bool()
        && list
            .iter()
            .filter(|m| m.id == output.id || m.name == output.name)
            .count()
            == 1
        && inv
            .config
            .active()
            .filter(|p| target(p) == target(&path))
            .count()
            == 1)
        .then_some(path)
}

// A missing ID in the UI's list of manageable screens is not evidence of removal.
// During restart even the adapter can disappear. Do not enumerate (and retire IDs)
// until CCD can identify the driver again.
fn settle_added_monitor(
    id: u32,
    inventory: Result<Inventory>,
    outputs: impl FnOnce() -> Result<Vec<MonitorInfo>>,
    remove: impl FnOnce(&Inventory, &MonitorInfo, &Path) -> Result<()>,
) -> bool {
    let Ok(inv) = inventory else {
        return false;
    };
    if inv.nodes.is_empty() || inv.config.active().next().is_none() || inv.count() > 8
    // Same enumeration limit as inventory_status.
    {
        return false;
    }
    let Ok(list) = outputs() else {
        return false;
    };

    // A clone or a lagging DXGI output elsewhere cannot obscure this exact ID.
    if let Some(output) = list.iter().find(|m| m.id == id) {
        return cleanup_path(&inv, &list, output)
            .is_some_and(|path| remove(&inv, output, &path).is_ok());
    }

    // Only absence needs complete coverage: any unmatched path might be ours.
    !inv.unresolved_adapters
        && inv.config.active().filter(|p| inv.managed(p)).all(|path| {
            inv.source_names
                .get(&source(path))
                .and_then(|name| list.iter().find(|m| &m.name == name))
                .and_then(|output| cleanup_path(&inv, &list, output))
                .is_some()
        })
}

fn remove_locked(monitor_id: u32, allow_winlogon: bool) -> Result<()> {
    let before = current(allow_winlogon)?;
    let outputs = monitors()?;
    let monitor = outputs
        .iter()
        .find(|m| m.id == monitor_id)
        .ok_or(CaptureError::MonitorNotFound(monitor_id))?;
    let path = before
        .by_output(monitor)
        .ok_or_else(|| error("not a unique active MttVDD output"))?;
    remove_path_locked(&before, monitor, &path, allow_winlogon, None)
}

fn remove_path_locked(
    before: &Inventory,
    monitor: &MonitorInfo,
    path: &Path,
    allow_winlogon: bool,
    selected: Option<Selection<'_>>,
) -> Result<()> {
    if before.config.active().count() <= 1 {
        return Err(error("cannot remove the only active display"));
    }
    if !dynamic::secondary(monitor) {
        return Err(error(
            "choose a different primary display before removing this output",
        ));
    }
    // The driver keeps its slot, and the next new monitor takes it. A smaller count restarts
    // the driver, and with it every other virtual monitor. Sometimes none of them came back.
    let next = before.config.without(target(path))?;
    apply(
        before,
        &next,
        path,
        None,
        allow_winlogon,
        Save::Normal,
        selected,
    )
    .map(|_| ())
}

#[derive(Clone, Copy)]
enum Save<'a> {
    Preview,
    Normal,
    Detach(&'a unsaved::Seen),
}

impl Save<'_> {
    // A normal removal must identify the output before commit, not demand that
    // it still be active afterwards in order to roll back a failed change.
    fn expected_live_id(self, hz: Option<u32>, selected: Option<Selection<'_>>) -> Option<u32> {
        if matches!(self, Self::Normal) && hz.is_none() {
            None
        } else {
            selected.and_then(|s| s.active_id)
        }
    }

    fn permits(self, temporary_mode: bool, verified: impl FnOnce() -> bool) -> bool {
        !matches!(self, Self::Preview) && !temporary_mode && verified()
    }

    fn rollback(self, stored: bool) -> bool {
        stored && matches!(self, Self::Normal)
    }
}

fn apply(
    before: &Inventory,
    plan: &Config,
    path: &Path,
    hz: Option<u32>,
    allow_winlogon: bool,
    save: Save<'_>,
    selected: Option<Selection<'_>>,
) -> Result<Option<Activated>> {
    let changed = target(path);
    let identity = match save {
        Save::Normal if hz.is_none() || before.config.active().next().is_none() => {
            topology::connector(path).ok()
        }
        _ => Some(topology::connector(path)?),
    };
    if selected.is_some() && selected.map(|s| s.connector) != identity.as_ref() {
        return Err(CaptureError::DisplayModeChanged);
    }
    let preview_slot = matches!(save, Save::Preview) && hz.is_some() && before.config.vacant(path);
    let baseline = match save {
        Save::Preview if preview_slot || hz.is_none() => {
            let seen = unsaved::Seen::read()?;
            if !seen.matches(&before.config)
                || (preview_slot && !seen.preview_slot(changed))
                || (hz.is_none() && !seen.preview_only(changed))
                || !identity
                    .as_ref()
                    .is_some_and(|id| seen.identifies(changed, id))
            {
                return Err(busy());
            }
            Some(seen)
        }
        Save::Preview => None,
        Save::Normal if hz.is_some() => baseline_for_add(before, false)?,
        Save::Normal => unsaved::Seen::read()
            .ok()
            .filter(|s| s.matches(&before.config)),
        Save::Detach(proof) => {
            let fresh = unsaved::Seen::read()?;
            if !fresh.matches(&before.config)
                || !identity
                    .as_ref()
                    .is_some_and(|id| proof.identifies(changed, id))
                || !fresh.unchanged_database(proof)
                || !fresh.can_detach(changed)
                || !proof.matches(&before.config)
            {
                return Err(CaptureError::DisplayModeChanged);
            }
            Some(fresh)
        }
    };
    // Enumeration retires the detached output before reactivation. If another
    // output takes its expected ID, a connector match alone is insufficient.
    let selected = selected.or_else(|| {
        identity.as_ref().map(|connector| Selection {
            connector,
            active_id: None,
        })
    });
    let expected_id = if hz.is_some()
        && before.config.active().next().is_some()
        && selected.is_some_and(|s| s.active_id.is_none())
    {
        monitors()?;
        Some(display::next_id())
    } else {
        save.expected_live_id(hz, selected)
    };
    commit(
        before,
        plan,
        path,
        hz.is_some(),
        allow_winlogon,
        selected,
        baseline.as_ref().filter(|_| !matches!(save, Save::Normal)),
    )?;
    let deadline = Instant::now() + Duration::from_secs(LAYOUT_APPLY_SECS);
    let applied = first_layout(plan, deadline, || {
        Config::query(QDC_ONLY_ACTIVE_PATHS)?.placements()
    });
    let mut saved = None;
    let result = wait_for_change(before, plan, changed, hz, deadline, allow_winlogon).and_then(
        |(config, output)| {
            let output = output
                .map(|monitor| {
                    let path = *config
                        .active()
                        .find(|p| target(p) == changed)
                        .ok_or(CaptureError::DisplayModeChanged)?;
                    if expected_id.is_some_and(|id| id != monitor.id) {
                        return Err(CaptureError::DisplayModeChanged);
                    }
                    Ok(Activated { monitor, path })
                })
                .transpose()?;
            if matches!(save, Save::Preview)
                && output
                    .as_ref()
                    .is_some_and(|s| !dynamic::secondary(&s.monitor))
            {
                return Err(CaptureError::DisplayModeChanged);
            }
            let (expected, stored) = save_verified(
                before,
                &config,
                changed,
                deadline,
                allow_winlogon,
                save,
                baseline.as_ref(),
            )?;
            let checked = verify_live(&expected, deadline, || Config::query(QDC_ONLY_ACTIVE_PATHS));
            saved = save.rollback(stored).then_some(expected);
            checked?;
            if hz.is_some() && matches!(save, Save::Normal) && !stored {
                return Err(busy());
            }
            if let Some(id) = &identity {
                if topology::connector(path)? != *id {
                    return Err(CaptureError::DisplayModeChanged);
                }
                unsaved::mark_session(id.clone(), hz.is_some() && matches!(save, Save::Preview));
            }
            if hz.is_none() && !stored && matches!(save, Save::Normal) {
                if let Some(prior) = &baseline {
                    unsaved::remember(changed, prior);
                }
            }
            Ok(output)
        },
    );
    if result.is_err() && before.config.active().next().is_some() {
        if let Save::Detach(proof) = save {
            // A failed store must never reactivate the removed screen. Queue only
            // the same database and the exact survivors of the verified detach.
            if let Some(id) = identity {
                unsaved::remember_detach(changed, id, proof);
            }
            return result;
        }
        // A relaxed preview can also move a physical screen. Restore only
        // when the complete set of source/target pairs still matches our plan.
        if let Ok(now) = current(allow_winlogon) {
            let observed = now.config.placements()?;
            if before.nodes == now.nodes && observed != before.config.placements()? {
                if let Some(id) = &identity {
                    if topology::connector(path)? != *id {
                        return result;
                    }
                }
                if !safe_to_undo_addition(&before.config, changed, applied.as_deref(), &observed) {
                    return result;
                }
                let mut unpublished = None;
                if let (Some(mut selection), Some(id)) = (selected, expected_id) {
                    let adding = selection.active_id.is_none();
                    selection.active_id = Some(id);
                    let Ok(matches) = selection.matches(&now, path) else {
                        tracing::warn!("MttVDD rollback skipped: could not match the output");
                        return result;
                    };
                    if !matches {
                        if !adding
                            || saved.is_some()
                            || !now.source_names.get(&source(path)).is_some_and(|name| {
                                monitors().is_ok_and(|list| list.iter().all(|m| &m.name != name))
                            })
                            || !unpublished_addition(
                                id,
                                display::next_id(),
                                plan,
                                changed,
                                applied.as_deref(),
                                &observed,
                            )
                            || !baseline.as_ref().is_some_and(|prior| {
                                unsaved::Seen::read().is_ok_and(|live| {
                                    live.matches(&now.config) && live.unchanged_database(prior)
                                })
                            })
                        {
                            tracing::warn!("MttVDD rollback skipped: DXGI ownership not proven");
                            return result;
                        }
                        unpublished = Some(id);
                    }
                }
                let Some(restore_mode) = rollback_mode(plan, &observed, saved.as_deref()) else {
                    return result;
                };
                let restore =
                    rollback_config(&before.config, &now.config, applied.as_deref(), changed)?;
                let restored = restore.placements()?;
                restore.validate()?;
                recheck(&observed, allow_winlogon)?;
                if unpublished.is_some_and(|id| display::next_id() != id) {
                    tracing::warn!("MttVDD rollback skipped: DXGI ID allocated during validation");
                    return result;
                }
                match restore_mode {
                    Rollback::Preview => restore.preview()?,
                    Rollback::Persist => {
                        let live = unsaved::Seen::read()?;
                        if !live.matches(&now.config)
                            || !baseline
                                .as_ref()
                                .is_some_and(|s| s.can_restore(&live, &restore))
                            || before.has_temporary_mode(changed, crate::display_mode::is_temporary)
                        {
                            return result;
                        }
                        recheck(&observed, allow_winlogon)?;
                        restore.persist()?;
                    }
                }
                verify_snapshot(&restored, &Config::query(QDC_ONLY_ACTIVE_PATHS)?)?;
            }
        }
    }
    result
}

// CCD can publish the entire plan before DXGI allocates even one ID.
// Once any ID was consumed, only an exact live ID match is sufficient.
fn unpublished_addition(
    expected: u32,
    next: u32,
    plan: &Config,
    changed: Endpoint,
    applied: Option<&[Placement]>,
    observed: &[Placement],
) -> bool {
    expected == next
        && applied == Some(observed)
        && matches_plan(plan, observed)
        && plan.planned_placements(Some(changed)).is_ok_and(|planned| {
            planned.iter().any(|p| {
                p.target == changed
                    && observed.iter().filter(|m| m.source == p.source).count() == 1
                    && observed.iter().any(|m| {
                        m.target == changed
                            && m.source == p.source
                            && m.mode == p.mode
                            && m.refresh == p.refresh
                    })
            })
        })
}

fn safe_to_undo_addition(
    before: &Config,
    changed: Endpoint,
    applied: Option<&[Placement]>,
    observed: &[Placement],
) -> bool {
    let Some(now) = observed.iter().find(|p| p.target == changed) else {
        return true;
    };
    let resize = before.active().any(|p| target(p) == changed);
    applied.is_some_and(|layout| layout.contains(now))
        && (resize || (observed.len() > 1 && (now.mode.position.x, now.mode.position.y) != (0, 0)))
}

/// Where the change put every screen. Whatever differs from it later was set meanwhile.
/// `None` if the screens stay unreadable, or never become those of the plan: Windows can
/// still show the old ones for a moment, or none at all.
fn first_layout(
    plan: &Config,
    deadline: Instant,
    mut query: impl FnMut() -> Result<Vec<Placement>>,
) -> Option<Vec<Placement>> {
    loop {
        match query() {
            Ok(layout) if matches_plan(plan, &layout) => return Some(layout),
            _ if Instant::now() >= deadline => return None,
            _ => thread::sleep(Duration::from_millis(50)),
        }
    }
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

// The layout from before the change, except for screens that somebody has set since then.
// Without `applied` nobody can tell what the driver did itself, so all of it is undone.
fn rollback_config(
    before: &Config,
    live: &Config,
    applied: Option<&[Placement]>,
    changed: Endpoint,
) -> Result<Config> {
    let mut restore = before.clone();
    restore
        .paths
        .retain(|p| p.flags & windows::Win32::Graphics::Gdi::DISPLAYCONFIG_PATH_ACTIVE != 0);
    let Some(applied) = applied else {
        return Ok(restore);
    };
    for now in live.placements()? {
        let kept = applied
            .iter()
            .any(|p| p.target == now.target && p.same_setting(&now));
        if now.target != changed && !kept {
            restore.adopt(live, now.target)?;
        }
    }
    Ok(restore)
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
    deadline: Instant,
    allow_winlogon: bool,
    save: Save<'_>,
    baseline: Option<&unsaved::Seen>,
) -> Result<(Vec<Placement>, bool)> {
    // Save the exact, observed active modes, not the partial requested mode.
    config.validate()?;
    let expected = config.placements()?;
    check_others(before, &expected, changed)?;
    verify_unchanged(
        before,
        &expected,
        deadline,
        || current(allow_winlogon),
        || Config::query(QDC_ONLY_ACTIVE_PATHS),
    )?;
    crate::sync_thread_to_input_desktop(allow_winlogon)?;
    // Saving stores every screen. A resolution that lasts only for a session must
    // not become the permanent one with it, so the layout then stays unsaved too.
    let store = save.permits(
        before.has_temporary_mode(changed, crate::display_mode::is_temporary),
        || {
            before.config.active().next().is_none()
                || baseline.is_some_and(|prior| {
                    let verified = match save {
                        Save::Detach(_) => prior.can_detach(changed),
                        _ => prior.can_store(changed),
                    };
                    verified
                        && unsaved::Seen::read()
                            .is_ok_and(|now| now.matches(config) && now.only_change(prior, changed))
                })
        },
    );
    if store {
        recheck(&expected, allow_winlogon)?;
        config.persist()?;
    } else if matches!(save, Save::Detach(_)) {
        return Err(CaptureError::DisplayModeChanged);
    }
    Ok((expected, store))
}

/// Removes outputs that must not outlive a session. Nothing works on the lock
/// screen, so that time does not count. `gone` tells whether an item is done.
/// Returns false if some output could not be removed.
pub fn remove_leftovers<T>(
    mut pending: Vec<T>,
    ready: impl Fn() -> bool,
    mut gone: impl FnMut(&T) -> bool,
    mut wait: impl FnMut(Duration),
) -> bool {
    pending.reverse();
    let mut attempts = 0;
    // Catch a mode restore finishing during shutdown. A locked desktop can
    // last for hours, so return to the usual cadence after three seconds.
    let mut quick_checks = 30;
    loop {
        if ready() {
            quick_checks = 0;
            pending.retain(|item| !gone(item));
            attempts += 1;
        }
        if pending.is_empty() || attempts > 10 {
            return pending.is_empty();
        }
        if quick_checks > 0 {
            quick_checks -= 1;
            wait(Duration::from_millis(100));
        } else {
            wait(Duration::from_secs(1));
        }
    }
}

struct Leftover<T> {
    id: u32,
    batch: u64,
    removing: bool,
    after_failure: AfterFailure,
    owed: T,
}

enum AfterFailure {
    Retry,
    Leave,
    Return(Weak<AtomicBool>),
}

/// The single output already under the display mutation lock when a session started.
/// Only a failed removal can transfer its original, process-local output ID.
pub struct RemovalClaim {
    id: u32,
    arrived: Arc<AtomicBool>,
}

impl RemovalClaim {
    pub fn is_for(&self, id: u32) -> bool {
        dynamic::present_id(self.id) == id
    }

    /// The second of session close and removal failure owns the retry. If close
    /// arrives first, the cleanup thread keeps the output instead.
    pub fn finish(self) -> Option<u32> {
        self.arrived.swap(true, Ordering::AcqRel).then_some(self.id)
    }
}

impl AfterFailure {
    fn retry(&self) -> bool {
        match self {
            Self::Retry => true,
            Self::Leave => false,
            Self::Return(claim) => claim
                .upgrade()
                .is_none_or(|arrived| arrived.swap(true, Ordering::AcqRel)),
        }
    }
}

/// Outputs of ended sessions that still have to go. They may wait for the desktop for
/// hours, and a session that starts meanwhile shows them. It takes them over, so that
/// they are not removed under its viewer, and leaves them here again when it ends.
pub struct Leftovers<T> {
    waiting: Arc<Mutex<(u64, Vec<Leftover<T>>)>>,
    change: &'static Mutex<()>,
}

impl<T> Clone for Leftovers<T> {
    fn clone(&self) -> Self {
        Self {
            waiting: Arc::clone(&self.waiting),
            change: self.change,
        }
    }
}

impl Leftovers<()> {
    /// A worker session can keep the exact in-flight registration until it closes.
    /// Do not copy a still-changing output into the ordinary removal list.
    pub fn take_over_for_session(&self, claim: &mut Option<RemovalClaim>) -> Vec<(u32, ())> {
        self.take_over_with(|item| {
            let arrived = Arc::new(AtomicBool::new(false));
            item.after_failure = AfterFailure::Return(Arc::downgrade(&arrived));
            *claim = Some(RemovalClaim {
                id: item.id,
                arrived,
            });
        })
    }
}

impl<T> Default for Leftovers<T> {
    fn default() -> Self {
        Self::with_lock(&DISPLAY_MUTATION_LOCK)
    }
}

impl<T> Leftovers<T> {
    fn with_lock(change: &'static Mutex<()>) -> Self {
        Self {
            waiting: Arc::new(Mutex::new((0, Vec::new()))),
            change,
        }
    }
}

impl<T: Send + 'static> Leftovers<T> {
    fn lock(&self) -> MutexGuard<'_, (u64, Vec<Leftover<T>>)> {
        self.waiting.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Removes the outputs on a thread of its own. `owed` is dropped once its output is
    /// gone or was given up.
    pub fn remove_later(
        &self,
        outputs: Vec<(u32, T)>,
        ready: impl Fn() -> bool + Send + 'static,
        mut remove: impl FnMut(u32) -> bool + Send + 'static,
    ) {
        if outputs.is_empty() {
            return;
        }
        let mut ids = Vec::with_capacity(outputs.len());
        let mut duplicates = Vec::new();
        let batch = {
            let mut state = self.lock();
            state.0 += 1;
            let batch = state.0;
            for (id, owed) in outputs {
                // A late handoff can overlap a batch that is already removing this ID.
                if state.1.iter().any(|item| item.id == id) {
                    duplicates.push(owed);
                    continue;
                }
                ids.push(id);
                state.1.push(Leftover {
                    id,
                    batch,
                    removing: false,
                    after_failure: AfterFailure::Retry,
                    owed,
                });
            }
            batch
        };
        // As in drop_where, release the caller's reservations outside the lock.
        drop(duplicates);
        if ids.is_empty() {
            return;
        }
        let shared = self.clone();
        let spawned = thread::Builder::new()
            .name("display-cleanup".into())
            .spawn(move || {
                let done = remove_leftovers(
                    ids,
                    // Nothing left to wait for once a session has taken them all.
                    || !shared.owes(batch) || ready(),
                    |id| shared.settle(batch, *id, &mut remove),
                    thread::sleep,
                );
                shared.give_up(batch);
                if !done {
                    tracing::warn!("temporary virtual displays could not be removed");
                }
            });
        if spawned.is_err() {
            self.give_up(batch);
        }
    }

    /// Everything that still waits. An output whose removal has begun stays here. If that
    /// fails it is not tried again, and the output stays on.
    pub fn take_over(&self) -> Vec<(u32, T)> {
        self.take_over_with(|item| item.after_failure = AfterFailure::Leave)
    }

    fn take_over_with(&self, removing: impl FnMut(&mut Leftover<T>)) -> Vec<(u32, T)> {
        let mut state = self.lock();
        let (kept, taken) = std::mem::take(&mut state.1)
            .into_iter()
            .partition(|item| item.removing);
        state.1 = kept;
        state.1.iter_mut().for_each(removing);
        let taken: Vec<Leftover<T>> = taken;
        taken.into_iter().map(|item| (item.id, item.owed)).collect()
    }

    /// Waits at most `limit` for everything to go. The process may end after that, and the
    /// removal with it. Where the outputs cannot be removed now, there is nothing to wait for.
    pub fn wait(&self, limit: Duration, ready: impl Fn() -> bool) -> bool {
        let end = Instant::now() + limit;
        loop {
            let removing = match &self.lock().1[..] {
                [] => return true,
                items => items.iter().any(|item| item.removing),
            };
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() || !(removing || ready()) {
                return false;
            }
            thread::sleep(left.min(Duration::from_millis(20)));
        }
    }

    fn owes(&self, batch: u64) -> bool {
        self.lock().1.iter().any(|item| item.batch == batch)
    }

    // `waiting` is free during the removal, which can take seconds. The lock for changes comes
    // first: until it is there, a session can still take the output over.
    fn settle(&self, batch: u64, id: u32, remove: &mut impl FnMut(u32) -> bool) -> bool {
        let _change = self.change.lock().unwrap_or_else(|p| p.into_inner());
        let find = |items: &[Leftover<T>]| {
            items
                .iter()
                .position(|item| item.batch == batch && item.id == id)
        };
        {
            let mut state = self.lock();
            let Some(index) = find(&state.1) else {
                return true; // A session took it over.
            };
            state.1[index].removing = true;
        }
        let removed = remove(id);
        let mut state = self.lock();
        let index = find(&state.1).expect("an in-flight removal stays in the queue");
        let item = &mut state.1[index];
        if !removed && item.after_failure.retry() {
            item.removing = false;
            return false;
        }
        // Finish the handoff and unlink the old batch atomically. Otherwise the
        // next close could enqueue the returned ID and have it mistaken for a duplicate.
        let settled = state.1.remove(index);
        drop(state);
        drop(settled);
        true
    }

    fn give_up(&self, batch: u64) {
        self.drop_where(|item| item.batch == batch);
    }

    // `owed` may run code of the caller when it goes, so not under the lock.
    fn drop_where(&self, gone: impl Fn(&Leftover<T>) -> bool) {
        let mut state = self.lock();
        let (dropped, kept): (Vec<_>, Vec<_>) =
            std::mem::take(&mut state.1).into_iter().partition(gone);
        state.1 = kept;
        drop(state);
        drop(dropped);
    }
}

// One look at a change. While Windows rearranges the screens, a query can fail for a
// moment. That is `None`, like a screen that is not there yet.
fn change_done(
    before: &Inventory,
    expected: &[Placement],
    changed: Endpoint,
    hz: Option<u32>,
    config: Config,
    current: impl FnOnce() -> Result<Inventory>,
    monitors: impl FnOnce() -> Result<Vec<MonitorInfo>>,
) -> Result<Option<(Config, Option<MonitorInfo>)>> {
    let Ok(actual) = config.placements() else {
        return Ok(None);
    };
    check_others(before, &actual, changed)?;
    let requested = expected.iter().find(|p| p.target == changed);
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
    if !ready || actual.len() != expected.len() {
        return Ok(None);
    }
    let Ok(fresh) = current() else {
        return Ok(None);
    };
    let Ok(now) = fresh.config.placements() else {
        return Ok(None);
    };
    if now != actual {
        return Err(CaptureError::DisplayModeChanged);
    }
    let Ok(list) = monitors() else {
        return Ok(None);
    };
    if hz.is_none() {
        return Ok(Some((config, None)));
    }
    let output = list
        .into_iter()
        .find(|m| fresh.by_output(m).is_some_and(|p| target(&p) == changed));
    Ok(output.map(|mut m| {
        m.is_virtual = true;
        (config, Some(m))
    }))
}

// CCD may complete before DXGI publishes the corresponding output. Do not
// report a successful change until both the target and the other paths agree.
fn wait_for_change(
    before: &Inventory,
    plan: &Config,
    changed: Endpoint,
    hz: Option<u32>,
    deadline: Instant,
    allow_winlogon: bool,
) -> Result<(Config, Option<MonitorInfo>)> {
    let expected = plan.planned_placements(hz.map(|_| changed))?;
    loop {
        crate::sync_thread_to_input_desktop(allow_winlogon).map(|_| ())?;
        if let Ok(config) = Config::query(QDC_ONLY_ACTIVE_PATHS) {
            let done = change_done(
                before,
                &expected,
                changed,
                hz,
                config,
                || current(allow_winlogon),
                monitors,
            )?;
            if let Some(done) = done {
                return Ok(done);
            }
        }
        if Instant::now() >= deadline {
            return Err(error("timed out waiting for virtual display"));
        }
        thread::sleep(Duration::from_millis(50));
    }
}
