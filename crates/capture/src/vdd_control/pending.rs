//! Evidence for a count command that outlived its worker's Default desktop.
//! No CCD or DXGI identifier from that worker can select an output at next login.
mod devices;

use super::*;
use crate::topology::{Connector, StableMode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_PIXELFORMAT_32BPP, DISPLAYCONFIG_ROTATION_IDENTITY,
    DISPLAYCONFIG_SCALING_IDENTITY, DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE,
    DISPLAYCONFIG_TARGET_PREFERRED_MODE,
};

type Key = [u8; 32];
type Layout = Vec<(Key, StableMode, u32)>;

fn adapter_key(adapter: &str) -> Key {
    Sha256::digest(adapter.as_bytes()).into()
}

// A change of ownership (physical vs managed) is a change of connector too.
fn key(inv: &Inventory, target: Endpoint, id: &Connector) -> Key {
    let mut digest = Sha256::new();
    digest.update([u8::from(inv.nodes.contains_key(&(target.0, target.1)))]);
    digest.update(id.instance.to_le_bytes());
    digest.update(id.technology.to_le_bytes());
    digest.update(id.edid.0.to_le_bytes());
    digest.update(id.edid.1.to_le_bytes());
    digest.update(id.device.as_bytes());
    digest.finalize().into()
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Baseline {
    adapter: Key,
    preset: (u32, u32, u32),
    connected: Vec<Key>,
    active: Layout,
    stored: Layout,
}

impl Baseline {
    fn capture(
        inv: &Inventory,
        seen: &unsaved::Seen,
        adapter: &str,
        preset: (u32, u32, u32),
        except: Option<Endpoint>,
    ) -> Option<Self> {
        let mut targets = HashSet::new();
        let mut devices = HashSet::new();
        if check_preset(preset.0, preset.1, preset.2).is_err()
            || adapter.is_empty()
            || inv.nodes.len() != 1
            || inv.unresolved_adapters
            || inv.shared_active_source()
            || !seen.matches(&inv.config)
            || seen.has_session_screen()
            || seen.layout.iter().any(|(p, _)| !targets.insert(p.target))
            || seen
                .layout
                .iter()
                .filter(|(p, _)| (p.mode.position.x, p.mode.position.y) == (0, 0))
                .count()
                != 1
            || !inv
                .config
                .active()
                .any(|p| inv.managed(p) && Some(target(p)) != except)
        {
            return None;
        }
        // Both CCD reads must include the same inactive monitors, not just
        // the same active paths. A disappearing connector is not an addition.
        let available: HashSet<_> = inv
            .config
            .paths
            .iter()
            .filter(|p| p.targetInfo.targetAvailable.as_bool())
            .map(target)
            .collect();
        if available.len() != seen.connected.len()
            || seen
                .connected
                .iter()
                .any(|(endpoint, id)| !available.contains(endpoint) || !devices.insert(&id.device))
        {
            return None;
        }
        let mut connected: Vec<_> = seen
            .connected
            .iter()
            .filter(|(endpoint, _)| Some(**endpoint) != except)
            .map(|(&endpoint, id)| key(inv, endpoint, id))
            .collect();
        connected.sort_unstable();
        let layout = |paths: &[(Placement, u32)]| -> Option<Layout> {
            paths
                .iter()
                .filter(|(p, _)| Some(p.target) != except)
                .map(|(p, flags)| {
                    let id = seen.connected.get(&p.target)?;
                    Some((key(inv, p.target, id), p.stable_mode()?, *flags))
                })
                .collect()
        };
        Some(Self {
            adapter: adapter_key(adapter),
            preset,
            connected,
            active: layout(&seen.layout)?,
            stored: layout(&seen.stored)?,
        })
    }
}

pub(super) struct Witness {
    before: Baseline,
    devices: devices::Devices,
}

/// The pre-command state alone never authorizes removal of a display.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssuedGrowth {
    before: Baseline,
    roster: devices::Roster,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterruptedGrowth {
    before: Baseline,
    addition: devices::Addition,
}

impl Witness {
    pub(super) fn begin<'a>(
        before: &Inventory,
        prior: &unsaved::Seen,
        adapter: &str,
        active: impl Iterator<Item = &'a Connector>,
        preset: (u32, u32, u32),
    ) -> Option<Self> {
        if !prior.ready_to_add(true) || !dynamic::all_slots_active(before) {
            return None;
        }
        Some(Self {
            before: Baseline::capture(before, prior, adapter, preset, None)?,
            devices: devices::Devices::read(adapter, active)?,
        })
    }

    pub(super) fn issued(&self) -> IssuedGrowth {
        IssuedGrowth {
            before: self.before.clone(),
            roster: self.devices.roster(),
        }
    }

    pub(super) fn interrupted(self) -> Option<InterruptedGrowth> {
        // The worker may no longer have a desktop. Only consult PnP, and
        // only briefly: publication can lag the driver's acknowledgement.
        let until = Instant::now() + Duration::from_millis(1500);
        let interval = Duration::from_millis(100);
        while Instant::now() < until {
            if let Some(addition) = self.devices.sole_addition() {
                return Some(InterruptedGrowth {
                    before: self.before,
                    addition,
                });
            }
            if Instant::now() + interval >= until {
                break;
            }
            thread::sleep(interval);
        }
        None
    }
}

impl IssuedGrowth {
    /// The service verifies the issuing session and logoff. Sample only PnP,
    /// once, without waiting for a device that may arrive after that logoff.
    /// `None` is a verified unchanged roster. An error identifies the guard
    /// that failed, not a device or user.
    pub fn observe_logout(&self) -> std::result::Result<Option<InterruptedGrowth>, &'static str> {
        let addition = self.roster.observe_logout(&self.before.adapter)?;
        Ok(addition.map(|addition| InterruptedGrowth {
            before: self.before.clone(),
            addition,
        }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrowthRecovery {
    Restored,
    Unchanged,
    Retry,
    Changed,
}

use GrowthRecovery::{Changed, Restored, Retry, Unchanged};

// Err says why to stop. Log only the guard, never the supplied evidence,
// device identity, desktop or Windows error.
type Check<T> = std::result::Result<T, GrowthRecovery>;

fn stop(outcome: GrowthRecovery, stage: &'static str) -> GrowthRecovery {
    tracing::warn!(stage = stage, "MttVDD growth");
    outcome
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Initial,
    Fresh,
    Written,
}

impl Phase {
    // When startup has finished, only an unreadable Seen or another screen's
    // temporary resolution may settle. No failure is retryable after preview.
    fn unsettled(self) -> GrowthRecovery {
        if self == Self::Written {
            Changed
        } else {
            Retry
        }
    }

    fn pre_write(self, permanent: bool, authorized: &dyn Fn() -> bool) -> Check<()> {
        if !authorized() {
            return Err(stop(Changed, "growthAuthorizationLost"));
        }
        if !permanent {
            return Err(stop(self.unsettled(), "growthTemporaryMode"));
        }
        Ok(())
    }

    fn write(
        self,
        permanent: impl Fn() -> bool,
        authorized: &dyn Fn() -> bool,
        check: impl FnOnce() -> Check<()>,
        apply: impl FnOnce() -> Check<()>,
    ) -> Check<()> {
        self.pre_write(permanent(), authorized)?;
        check()?;
        // CCD and desktop synchronization may outlast the worker's grant.
        // Sample it again before submitting, never by replaying a write.
        self.pre_write(permanent(), authorized)?;
        apply()
    }
}

fn read_failed(
    error: CaptureError,
    authorized: &dyn Fn() -> bool,
    outcome: GrowthRecovery,
    stage: &'static str,
) -> GrowthRecovery {
    if matches!(
        error,
        CaptureError::DesktopSwitchAccessLost | CaptureError::AccessLost
    ) || !authorized()
    {
        stop(Changed, "growthAuthorizationLost")
    } else {
        stop(outcome, stage)
    }
}

struct View {
    inv: Inventory,
    seen: unsaved::Seen,
    adapter: String,
}

impl View {
    fn read(authorized: &dyn Fn() -> bool, phase: Phase) -> Check<Self> {
        if !authorized() {
            return Err(stop(Changed, "growthAuthorizationLost"));
        }
        let missing = if phase == Phase::Initial {
            Retry
        } else {
            Changed
        };
        let inv = current(false)
            .map_err(|e| read_failed(e, authorized, missing, "growthInventoryUnavailable"))?;
        if inv.nodes.len() > 1 {
            return Err(stop(Changed, "growthDriverChanged"));
        }
        let node = *inv
            .nodes
            .values()
            .next()
            .ok_or_else(|| stop(missing, "growthDriverMissing"))?;
        let adapter = topology::device_instance(node)
            .map_err(|e| read_failed(e, authorized, missing, "growthAdapterUnavailable"))?;
        let seen = unsaved::Seen::read()
            .map_err(|e| read_failed(e, authorized, phase.unsettled(), "growthSeenUnreadable"))?;
        if inv.unresolved_adapters || seen.layout.is_empty() || seen.stored.is_empty() {
            return Err(stop(missing, "growthPriorMissing"));
        }
        if !seen.matches(&inv.config) || seen.has_session_screen() {
            return Err(stop(Changed, "growthLayoutConflict"));
        }
        Ok(Self { inv, seen, adapter })
    }

    fn removal(
        &self,
        before: &Baseline,
        matches: impl FnOnce(&str, &Connector) -> bool,
        preferred: impl FnOnce(&Path) -> Check<DISPLAYCONFIG_TARGET_PREFERRED_MODE>,
    ) -> Check<(Path, Save<'_>)> {
        let mut new =
            self.seen.connected.iter().filter(|(endpoint, id)| {
                !before.connected.contains(&key(&self.inv, **endpoint, id))
            });
        let added = new.next();
        let except = added.map(|(&endpoint, _)| endpoint);
        if new.next().is_some()
            || Baseline::capture(&self.inv, &self.seen, &self.adapter, before.preset, except)
                .as_ref()
                != Some(before)
        {
            return Err(stop(Changed, "growthBaselineDiverged"));
        }
        let (&changed, connector) = added.ok_or(Unchanged)?;
        if !self.inv.nodes.contains_key(&(changed.0, changed.1))
            || !matches(&self.adapter, connector)
        {
            return Err(stop(Changed, "growthChildChanged"));
        }
        if self.seen.preview_slot(changed) {
            return Err(Unchanged);
        }
        let path = *self
            .inv
            .config
            .active()
            .find(|p| target(p) == changed)
            .ok_or_else(|| stop(Changed, "growthChildInactive"))?;
        // Only can_detach accepts the hotplug scaling difference, and only
        // for this new target. Both survivor layouts were compared above.
        let save = if self.seen.can_detach(changed) {
            Save::Detach(&self.seen)
        } else if self.seen.preview_only(changed) {
            Save::Preview
        } else {
            return Err(stop(Changed, "growthDatabaseChanged"));
        };
        self.check_mode(&path, before.preset, preferred)?;
        Ok((path, save))
    }

    fn preferred_mode(
        &self,
        path: &Path,
        authorized: &dyn Fn() -> bool,
    ) -> Check<DISPLAYCONFIG_TARGET_PREFERRED_MODE> {
        if !authorized() || crate::sync_thread_to_input_desktop(false).is_err() {
            return Err(stop(Changed, "growthAuthorizationLost"));
        }
        if !topology::connector(path).is_ok_and(|id| self.seen.identifies(target(path), &id)) {
            return Err(stop(Changed, "growthChildChanged"));
        }
        topology::preferred_mode(path).ok_or_else(|| stop(Changed, "growthPreferredUnavailable"))
    }

    // Only called after PnP has identified the new device. SETDISPLAYCOUNT
    // may attach it at the driver's preferred timing before resize runs.
    fn check_mode(
        &self,
        path: &Path,
        (width, height, hz): (u32, u32, u32),
        preferred: impl FnOnce(&Path) -> Check<DISPLAYCONFIG_TARGET_PREFERRED_MODE>,
    ) -> Check<()> {
        let mut right = 0i64;
        let mut added = None;
        for (p, _) in &self.seen.layout {
            if p.target == target(path) {
                added = Some(p);
            } else {
                right = right.max(i64::from(p.mode.position.x) + i64::from(p.mode.width));
            }
        }
        let added = added.ok_or_else(|| stop(Changed, "growthModeMissing"))?;
        let mode = added.mode;
        let t = path.targetInfo;
        let (n, d) = added.refresh;
        if right == 0
            || (i64::from(mode.position.x), mode.position.y) != (right, 0)
            || mode.pixelFormat != DISPLAYCONFIG_PIXELFORMAT_32BPP
            || t.rotation != DISPLAYCONFIG_ROTATION_IDENTITY
            || t.scanLineOrdering != DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE
            || n == 0
            || d == 0
            || !dynamic::all_slots_active(&self.inv)
        {
            return Err(stop(Changed, "growthModeChanged"));
        }
        if (mode.width, mode.height) == (width, height)
            && u64::from(n) == u64::from(hz) * u64::from(d)
        {
            return Ok(());
        }
        let best = preferred(path)?;
        let signal = best.targetMode.targetVideoSignalInfo;
        // A logon desktop can publish a smaller source surface while the
        // actual output keeps the requested preferred signal. Never infer
        // this from the source size or refresh rate alone.
        if (mode.width, mode.height) != (best.width, best.height)
            && !(t.scaling == DISPLAYCONFIG_SCALING_IDENTITY
                && (best.width, best.height) == (width, height)
                && (signal.activeSize.cx, signal.activeSize.cy) == (width, height)
                && mode.width < width
                && mode.height < height
                && check_preset(mode.width, mode.height, hz).is_ok()
                && u64::from(n) == u64::from(hz) * u64::from(d))
        {
            return Err(stop(Changed, "growthPreferredSizeMismatch"));
        }
        let rate = signal.vSyncFreq;
        if rate.Denominator == 0
            || u64::from(n) * u64::from(rate.Denominator)
                != u64::from(rate.Numerator) * u64::from(d)
        {
            return Err(stop(Changed, "growthPreferredRateMismatch"));
        }
        if signal.activeSize.cx == 0
            || signal.activeSize.cy == 0
            || signal.scanLineOrdering != t.scanLineOrdering
            || !added.matches_signal(signal)
        {
            return Err(stop(Changed, "growthPreferredSignalMismatch"));
        }
        Ok(())
    }

    fn select(&self, path: &Path, list: &[MonitorInfo]) -> Check<Selection<'_>> {
        let mut outputs = HashMap::new();
        let mut ids = HashSet::new();
        for m in list {
            if !ids.insert(m.id) || outputs.insert(&m.name, m).is_some() {
                return Err(Changed);
            }
        }
        if outputs.len() != self.seen.layout.len() {
            return Err(if outputs.len() < self.seen.layout.len() {
                Retry
            } else {
                Changed
            });
        }
        let mut selected = None;
        for (p, _) in &self.seen.layout {
            let name = self.inv.source_names.get(&p.source).ok_or(Changed)?;
            let m = outputs.remove(name).ok_or(Changed)?;
            let pos = p.mode.position;
            if (m.origin_x, m.origin_y) != (pos.x, pos.y)
                || (m.width, m.height) != (p.mode.width, p.mode.height)
                || m.is_primary != ((pos.x, pos.y) == (0, 0))
            {
                return Err(Changed);
            }
            if p.target == target(path) {
                if !dynamic::secondary(m)
                    || cleanup_path(&self.inv, list, m).is_none_or(|p| target(&p) != target(path))
                {
                    return Err(Changed);
                }
                selected = Some(Selection {
                    connector: self.seen.connected.get(&p.target).ok_or(Changed)?,
                    active_id: Some(m.id),
                });
            }
        }
        selected.ok_or(Changed)
    }

    fn survivors_permanent(&self, changed: Endpoint) -> bool {
        !self
            .inv
            .has_temporary_mode(changed, crate::display_mode::is_temporary)
    }

    // Unlike an ordinary in-session removal, this must not schedule a later
    // store or roll back over an edit after the authorization has expired.
    fn restore(
        &self,
        note: &InterruptedGrowth,
        path: &Path,
        save: Save<'_>,
        selection: Selection<'_>,
        authorized: &dyn Fn() -> bool,
    ) -> Check<()> {
        let changed = target(path);
        let invalid = |_| stop(Changed, "growthPlanInvalid");
        let next = self.inv.config.without(changed).map_err(invalid)?;
        let expected = next.placements().map_err(invalid)?;
        check_others(&self.inv, &expected, changed).map_err(invalid)?;
        next.validate().map_err(invalid)?;
        let same_devices = |now: &Self| {
            now.adapter == self.adapter
                && now.inv.nodes == self.inv.nodes
                && now.seen.connected == self.seen.connected
                && note.addition.matches(&now.adapter, selection.connector)
        };
        let fresh = Self::read(authorized, Phase::Fresh)?;
        if !same_devices(&fresh)
            || fresh.inv.source_names != self.inv.source_names
            || !fresh.seen.matches(&self.inv.config)
            || !fresh.seen.unchanged_database(&self.seen)
            || !matches!(selection.matches(&fresh.inv, path), Ok(true))
        {
            return Err(stop(Changed, "growthRecheckFailed"));
        }
        fresh.check_mode(path, note.before.preset, |p| {
            fresh.preferred_mode(p, authorized)
        })?;
        let original = self.inv.config.placements().map_err(invalid)?;
        Phase::Fresh.write(
            || fresh.survivors_permanent(changed),
            authorized,
            || recheck(&original, false).map_err(|_| stop(Changed, "growthPreviewConflict")),
            || {
                next.preview()
                    .map_err(|_| stop(Changed, "growthPreviewFailed"))
            },
        )?;

        let deadline = Instant::now() + Duration::from_secs(LAYOUT_APPLY_SECS);
        let (live, _) = wait_for_change(&self.inv, &next, changed, None, deadline, false)
            .map_err(|_| stop(Changed, "growthPreviewUnconfirmed"))?;
        if let Save::Detach(prior) = save {
            live.validate()
                .map_err(|_| stop(Changed, "growthDetachInvalid"))?;
            let off = Self::read(authorized, Phase::Written)?;
            if !same_devices(&off)
                || !off.seen.matches(&next)
                || !off.seen.matches(&live)
                || !off.seen.detached(prior, changed)
            {
                return Err(stop(Changed, "growthDetachConflict"));
            }
            Phase::Written.write(
                || off.survivors_permanent(changed),
                authorized,
                || recheck(&expected, false).map_err(|_| stop(Changed, "growthCommitConflict")),
                || {
                    live.persist()
                        .map_err(|_| stop(Changed, "growthCommitFailed"))
                },
            )?;
        }
        let after = Self::read(authorized, Phase::Written)?;
        if !same_devices(&after)
            || !after.seen.matches(&next)
            || !after.seen.stored_exactly()
            || !after.seen.preview_slot(changed)
            || (matches!(save, Save::Preview) && !after.seen.unchanged_database(&self.seen))
        {
            return Err(stop(Changed, "growthRestoreUnconfirmed"));
        }
        Ok(())
    }
}

/// Attempt a single synchronous removal on the authorized Default desktop.
/// The caller owns the durable note and verifies its owner and lifetime.
pub fn recover_interrupted_growth(
    note: &InterruptedGrowth,
    authorized: &dyn Fn() -> bool,
) -> GrowthRecovery {
    let attempt = || -> Check<()> {
        let _change = try_lock_change(&DISPLAY_MUTATION_LOCK)
            .map_err(|_| stop(Retry, "growthDisplayBusy"))?;
        let now = View::read(authorized, Phase::Initial)?;
        let (path, save) = now.removal(
            &note.before,
            |adapter, id| note.addition.matches(adapter, id),
            |path| now.preferred_mode(path, authorized),
        )?;
        let outputs = monitors()
            .map_err(|e| read_failed(e, authorized, Retry, "growthOutputsUnavailable"))?;
        let selection = now
            .select(&path, &outputs)
            .map_err(|outcome| stop(outcome, "growthOutputUnconfirmed"))?;
        now.restore(note, &path, save, selection, authorized)
    };
    match attempt() {
        Ok(()) => Restored,
        Err(outcome) => outcome,
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{path, resolved};
    use super::*;
    use windows::Win32::Devices::Display::{
        DISPLAYCONFIG_ROTATION_ROTATE180, DISPLAYCONFIG_SCALING_ASPECTRATIOCENTEREDMAX,
        DISPLAYCONFIG_SCALING_STRETCHED,
    };

    const PRESET: (u32, u32, u32) = (1920, 1080, 60);

    // The generation changes every LUID, source/target number and DXGI name.
    // Only the connector keys survive. Slot zero is an external physical panel.
    fn desktop(
        generation: u32,
        slots: &[u32],
        edit: impl FnOnce(&mut Config, &mut Config),
    ) -> View {
        let paths: Vec<_> = slots
            .iter()
            .enumerate()
            .map(|(i, &slot)| path(generation + u32::from(slot == 0), generation + i as u32))
            .collect();
        let connected = paths
            .iter()
            .zip(slots)
            .map(|(p, &slot)| {
                let id = Connector {
                    device: format!("panel-{slot}"),
                    instance: slot,
                    technology: 1,
                    edid: (42, 1),
                };
                (target(p), id)
            })
            .collect();
        let mut active = paths.iter().fold(Config::default(), |config, &p| {
            resolved(config.extend(p, 1920, 1080, 60).unwrap())
        });
        let mut stored = active.clone();
        edit(&mut active, &mut stored);
        let seen = unsaved::Seen::new(connected, &stored, active.clone()).unwrap();
        let source_names = active
            .active()
            .map(|p| (source(p), format!("output-{}", p.sourceInfo.id)))
            .collect();
        for p in paths {
            if !active.active().any(|q| target(q) == target(&p)) {
                active.paths.push(p);
            }
        }
        View {
            inv: Inventory {
                config: active,
                nodes: HashMap::from([((0, generation), generation + 50)]),
                source_names,
                unresolved_adapters: false,
            },
            seen,
            adapter: String::from("driver"),
        }
    }

    pub(super) fn before(slots: &[u32]) -> Baseline {
        let old = desktop(2, slots, |_, _| {});
        let record = Baseline::capture(&old.inv, &old.seen, &old.adapter, PRESET, None).unwrap();
        serde_json::from_slice(&serde_json::to_vec(&record).unwrap()).unwrap()
    }

    fn removal<'a>(view: &'a View, old: &Baseline) -> Check<(Path, Save<'a>)> {
        view.removal(
            old,
            |adapter, id| adapter == "driver" && id.instance == 2,
            |_| Err(Changed),
        )
    }

    #[test]
    fn interrupted_growth_requires_the_requested_preset_even_for_a_scaled_hotplug() {
        let prior = desktop(2, &[1], |_, _| {});
        let capture =
            |preset| Baseline::capture(&prior.inv, &prior.seen, &prior.adapter, preset, None);
        assert!(capture((1280, 720, 0)).is_none());
        let small = capture((1280, 720, 75)).unwrap();
        let hotplug = |scaling| {
            desktop(9, &[1, 2], |active, stored| {
                let id = target(&active.paths[1]);
                *active = resolved(active.resize(id, 1280, 720, 75).unwrap());
                active.paths[1].targetInfo.scaling = DISPLAYCONFIG_SCALING_IDENTITY;
                *stored = active.clone();
                stored.paths[1].targetInfo.scaling = scaling;
            })
        };
        let grown = hotplug(DISPLAYCONFIG_SCALING_ASPECTRATIOCENTEREDMAX);
        assert!(!grown.seen.stored_exactly());
        assert!(matches!(removal(&grown, &small), Ok((_, Save::Detach(_)))));
        for other in [PRESET, (1280, 720, 60), (1280, 800, 75), (1920, 720, 75)] {
            assert!(matches!(
                removal(&grown, &capture(other).unwrap()),
                Err(Changed)
            ));
        }
        let stretched = hotplug(DISPLAYCONFIG_SCALING_STRETCHED);
        assert!(matches!(removal(&stretched, &small), Err(Changed)));
        let native = desktop(9, &[1, 2], |_, _| {});
        assert!(matches!(removal(&native, &small), Err(Changed)));
    }

    #[test]
    fn interrupted_growth_accepts_only_an_independently_proven_initial_timing() {
        use windows::Win32::Devices::Display::{
            DISPLAYCONFIG_2DREGION, DISPLAYCONFIG_RATIONAL, DISPLAYCONFIG_TARGET_MODE,
            DISPLAYCONFIG_VIDEO_SIGNAL_INFO,
        };

        let prior = before(&[1]);
        let grown = desktop(9, &[1, 2], |active, stored| {
            let id = target(&active.paths[1]);
            *active = resolved(active.resize(id, 1280, 800, 60).unwrap());
            active.paths[1].targetInfo.scaling = DISPLAYCONFIG_SCALING_IDENTITY;
            *stored = active.clone();
        });
        let preferred = DISPLAYCONFIG_TARGET_PREFERRED_MODE {
            width: 1280,
            height: 800,
            targetMode: DISPLAYCONFIG_TARGET_MODE {
                targetVideoSignalInfo: DISPLAYCONFIG_VIDEO_SIGNAL_INFO {
                    pixelRate: 148_500_000,
                    hSyncFreq: DISPLAYCONFIG_RATIONAL {
                        Numerator: 67500,
                        Denominator: 1,
                    },
                    vSyncFreq: DISPLAYCONFIG_RATIONAL {
                        Numerator: 60000,
                        Denominator: 1000,
                    },
                    activeSize: DISPLAYCONFIG_2DREGION { cx: 1920, cy: 1080 },
                    totalSize: DISPLAYCONFIG_2DREGION { cx: 2200, cy: 1125 },
                    scanLineOrdering: DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE,
                    ..Default::default()
                },
            },
            ..Default::default()
        };
        let attempt = |best| {
            grown.removal(
                &prior,
                |_, id| id.instance == 2,
                |path| {
                    assert_eq!(target(path), (0, 9, 10));
                    Ok(best)
                },
            )
        };
        assert!(matches!(attempt(preferred), Ok((_, Save::Detach(_)))));
        assert!(matches!(removal(&grown, &prior), Err(Changed)));
        assert!(matches!(
            grown.removal(&prior, |_, _| false, |_| panic!()),
            Err(Changed)
        ));
        let mut resized = preferred;
        resized.width = 1920;
        assert!(matches!(attempt(resized), Err(Changed)));
        resized.height = 1080;
        assert!(matches!(attempt(resized), Ok((_, Save::Detach(_)))));
        let mut edited = resized;
        edited.targetMode.targetVideoSignalInfo.totalSize.cx += 1;
        assert!(matches!(attempt(edited), Err(Changed)));
        let mut different_request = prior.clone();
        different_request.preset = (1920, 1080, 75);
        assert!(matches!(
            grown.removal(&different_request, |_, _| true, |_| Ok(resized)),
            Err(Changed)
        ));
        let stretched = desktop(9, &[1, 2], |active, stored| {
            let id = target(&active.paths[1]);
            *active = resolved(active.resize(id, 1280, 800, 60).unwrap());
            active.paths[1].targetInfo.scaling = DISPLAYCONFIG_SCALING_STRETCHED;
            *stored = active.clone();
        });
        assert!(matches!(
            stretched.removal(&prior, |_, _| true, |_| Ok(resized)),
            Err(Changed)
        ));
        let mut slower = preferred;
        slower.targetMode.targetVideoSignalInfo.vSyncFreq.Numerator = 59940;
        assert!(matches!(attempt(slower), Err(Changed)));
        let mut different = preferred;
        different.targetMode.targetVideoSignalInfo.pixelRate += 1;
        assert!(matches!(attempt(different), Err(Changed)));
    }

    #[test]
    fn interrupted_growth_never_retries_lost_authority_or_a_started_write() {
        let unreadable = |phase: Phase, allowed| {
            read_failed(
                CaptureError::DisplayModeChanged,
                &|| allowed,
                phase.unsettled(),
                "growthSeenUnreadable",
            )
        };
        assert_eq!(unreadable(Phase::Fresh, true), Retry);
        assert_eq!(unreadable(Phase::Fresh, false), Changed);
        assert_eq!(unreadable(Phase::Written, true), Changed);
        assert_eq!(
            read_failed(
                CaptureError::DesktopSwitchAccessLost,
                &|| true,
                Retry,
                "growthSeenUnreadable",
            ),
            Changed
        );
        assert_eq!(Phase::Fresh.pre_write(false, &|| true), Err(Retry));
        assert_eq!(Phase::Fresh.pre_write(false, &|| false), Err(Changed));
        assert_eq!(Phase::Fresh.pre_write(true, &|| false), Err(Changed));
        assert_eq!(Phase::Written.pre_write(false, &|| true), Err(Changed));
        assert_eq!(Phase::Written.pre_write(true, &|| false), Err(Changed));
    }

    #[test]
    fn interrupted_growth_stopped_during_recheck_never_previews_or_commits() {
        use std::cell::Cell;

        for phase in [Phase::Fresh, Phase::Written] {
            let running = Cell::new(true);
            let result = phase.write(
                || true,
                &|| running.get(),
                || {
                    running.set(false);
                    Ok(())
                },
                || panic!("submitted a display change after shutdown"),
            );
            assert!(!running.get());
            assert_eq!(result, Err(Changed));

            let result = phase.write(
                || true,
                &|| true,
                || Err(Changed),
                || panic!("overwrote a conflicting layout"),
            );
            assert_eq!(result, Err(Changed));
        }
    }

    #[test]
    fn interrupted_growth_matches_renumbered_survivors_and_only_the_added_device() {
        let old = before(&[1]);
        let grown = desktop(9, &[1, 2], |active, stored| {
            for c in [active, stored] {
                let rate = &mut c.paths[0].targetInfo.refreshRate;
                rate.Numerator = 60000;
                rate.Denominator = 1000;
            }
        });
        let (path, save) = removal(&grown, &old).unwrap();
        assert!(matches!(save, Save::Detach(_)));
        assert_eq!(target(&path), (0, 9, 10));
        assert!(matches!(
            grown.removal(&old, |_, _| false, |_| panic!()),
            Err(Changed)
        ));
        let preview = desktop(9, &[1, 2], |_, stored| {
            *stored = stored.without(target(&stored.paths[1])).unwrap();
        });
        assert!(matches!(removal(&preview, &old), Ok((_, Save::Preview))));
        let stored_only = desktop(9, &[1, 2], |active, _| {
            *active = active.without(target(&active.paths[1])).unwrap();
        });
        assert!(matches!(removal(&stored_only, &old), Err(Changed)));
        let vacant = desktop(9, &[1, 2], |active, stored| {
            *active = active.without(target(&active.paths[1])).unwrap();
            *stored = active.clone();
        });
        assert!(matches!(removal(&vacant, &old), Err(Unchanged)));
        let gone = desktop(9, &[1], |_, _| {});
        assert!(matches!(removal(&gone, &old), Err(Unchanged)));
    }

    #[test]
    fn interrupted_growth_rejects_foreign_replaced_reordered_and_edited_survivors() {
        let old = before(&[1, 0, 3]);
        let slots = [1, 0, 3, 2];
        let unchanged = desktop(9, &slots, |_, _| {});
        assert!(matches!(
            removal(&unchanged, &old),
            Ok((_, Save::Detach(_)))
        ));
        for ids in [&[1, 0, 4, 2][..], &[1, 3, 2], &[1, 0, 3, 2, 4]] {
            let now = desktop(9, ids, |_, _| {});
            assert!(matches!(removal(&now, &old), Err(Changed)));
        }
        let edits: [fn(&mut Config); 5] = [
            |c| c.paths.swap(1, 2),
            |c| c.paths[1].flags |= 0x20,
            |c| c.paths[0].targetInfo.rotation = DISPLAYCONFIG_ROTATION_ROTATE180,
            |c| c.modes[2].Anonymous.sourceMode.position.y = 8,
            |c| {
                c.modes[3]
                    .Anonymous
                    .targetMode
                    .targetVideoSignalInfo
                    .pixelRate = 999
            },
        ];
        for edit in edits {
            let now = desktop(9, &slots, |active, stored| {
                edit(active);
                edit(stored);
            });
            assert!(now.seen.stored_exactly());
            assert!(matches!(removal(&now, &old), Err(Changed)));
        }
        let changed_db = desktop(9, &slots, |_, stored| stored.paths[1].flags |= 0x20);
        assert!(matches!(removal(&changed_db, &old), Err(Changed)));
        let mut replaced = unchanged;
        replaced.adapter.push('2');
        assert!(matches!(
            replaced.removal(&old, |_, _| true, |_| panic!()),
            Err(Changed)
        ));
    }

    #[test]
    fn interrupted_growth_also_protects_connected_but_disabled_physical_panels() {
        let disable_last = |active: &mut Config, stored: &mut Config| {
            *active = active
                .without(target(active.paths.last().unwrap()))
                .unwrap();
            *stored = active.clone();
        };
        let old = desktop(2, &[1, 0], disable_last);
        let before = Baseline::capture(&old.inv, &old.seen, &old.adapter, PRESET, None).unwrap();
        let intact = desktop(9, &[1, 2, 0], disable_last);
        assert!(matches!(
            removal(&intact, &before),
            Ok((_, Save::Detach(_)))
        ));
        let unplugged = desktop(9, &[1, 2], |_, _| {});
        assert!(matches!(removal(&unplugged, &before), Err(Changed)));
    }

    #[test]
    fn interrupted_growth_does_not_claim_a_primary_clone_or_reconfigured_secondary() {
        let old = before(&[1]);
        let edits: [fn(&mut Config); 6] = [
            |c| c.modes[2].Anonymous.sourceMode.position.x = 0,
            |c| c.modes[2].Anonymous.sourceMode.position.y = 1,
            |c| c.modes[2].Anonymous.sourceMode.width = 1280,
            |c| c.paths[1].targetInfo.rotation = DISPLAYCONFIG_ROTATION_ROTATE180,
            |c| c.paths[1].targetInfo.refreshRate.Numerator = 75,
            |c| c.paths[1].sourceInfo = c.paths[0].sourceInfo,
        ];
        for edit in edits {
            let changed = desktop(9, &[1, 2], |active, stored| {
                edit(active);
                edit(stored);
            });
            assert!(matches!(removal(&changed, &old), Err(Changed)));
        }
        let physical = desktop(9, &[1, 0], |_, _| {});
        assert!(matches!(
            physical.removal(&old, |_, _| true, |_| panic!()),
            Err(Changed)
        ));
    }

    #[test]
    fn interrupted_growth_needs_one_fresh_dxgi_id_and_the_original_primary() {
        let grown = desktop(9, &[1, 2], |_, _| {});
        let (path, _) = removal(&grown, &before(&[1])).unwrap();
        let mut list: Vec<_> = grown
            .seen
            .layout
            .iter()
            .enumerate()
            .map(|(i, (p, _))| MonitorInfo {
                id: 100 + i as u32,
                name: grown.inv.source_names[&p.source].clone(),
                origin_x: p.mode.position.x,
                origin_y: p.mode.position.y,
                width: p.mode.width,
                height: p.mode.height,
                is_primary: i == 0,
                is_virtual: true,
                dpi_scale_percent: 100,
            })
            .collect();
        assert_eq!(grown.select(&path, &list).unwrap().active_id, Some(101));
        assert!(matches!(grown.select(&path, &list[..1]), Err(Retry)));
        list[1].id = 100;
        assert!(matches!(grown.select(&path, &list), Err(Changed)));
        list[1].id = 101;
        list[1].is_primary = true;
        assert!(matches!(grown.select(&path, &list), Err(Changed)));
        list[1].is_primary = false;
        list[1].name = list[0].name.clone();
        assert!(matches!(grown.select(&path, &list), Err(Changed)));
    }
}
