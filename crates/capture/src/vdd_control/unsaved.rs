//! Stores the removal of a virtual monitor that could not be stored at once.
//!
//! The database takes all screens together, so nothing is stored while one of them has a
//! temporary resolution. The removed monitor would then come back when the driver starts
//! anew. Once that resolution is gone, the layout is stored without the monitor, but only
//! if nobody has changed anything else since the removal.
use super::*;
use crate::topology::{connector, Connector};
use std::collections::HashSet;
use windows::Win32::Devices::Display::QDC_DATABASE_CURRENT;

const INTERVAL: Duration = Duration::from_secs(2);
/// Windows needs a moment after a change, so one different look does not say much.
const DIFFERENT_LOOKS: u32 = 3;
const TRIES: u32 = 5;

/// Every connected monitor, also those that are off.
pub(super) type Connected = HashMap<Endpoint, Connector>;

/// The screens that are on, with the flags of their paths.
type Layout = Vec<(Placement, u32)>;

fn layout(config: &Config) -> Result<Layout> {
    let flags = config.active().map(|path| path.flags);
    Ok(config.placements()?.into_iter().zip(flags).collect())
}

fn has(layout: &Layout, id: Endpoint) -> bool {
    layout.iter().any(|(p, _)| p.target == id)
}

/// The screens at one moment.
pub(super) struct Seen {
    pub(super) connected: Connected,
    pub(super) stored: Layout,
    active: Config,
    pub(super) layout: Layout,
}

impl Seen {
    pub fn new(connected: Connected, stored: &Config, active: Config) -> Result<Self> {
        Ok(Self {
            connected,
            stored: layout(stored)?,
            layout: layout(&active)?,
            active,
        })
    }

    pub(super) fn read() -> Result<Self> {
        let mut connected = Connected::new();
        for path in &Config::query(QDC_ALL_PATHS)?.paths {
            let id = target(path);
            if path.targetInfo.targetAvailable.as_bool() && !connected.contains_key(&id) {
                connected.insert(id, connector(path)?);
            }
        }
        Self::new(
            connected,
            &Config::query(QDC_DATABASE_CURRENT)?,
            Config::query(QDC_ONLY_ACTIVE_PATHS)?,
        )
    }

    pub(super) fn matches(&self, config: &Config) -> bool {
        layout(config).is_ok_and(|live| live == self.layout)
    }

    pub(super) fn stored_exactly(&self) -> bool {
        same_layout(&self.layout, &self.stored)
    }

    pub(super) fn preview_slot(&self, id: Endpoint) -> bool {
        self.connected.contains_key(&id) && !has(&self.layout, id) && !has(&self.stored, id)
    }

    pub(super) fn detached(&self, prior: &Self, id: Endpoint) -> bool {
        prior.can_detach(id)
            && has(&prior.layout, id)
            && !has(&self.layout, id)
            && self.only_change(prior, id)
    }

    pub(super) fn has_session_screen(&self) -> bool {
        self.protected(None, &session_connectors())
    }

    pub(super) fn ready_to_add(&self, growth: bool) -> bool {
        let mut sources = HashSet::new();
        self.stored_exactly()
            && !self.has_session_screen()
            && (!growth
                || (self.connected.values().collect::<HashSet<_>>().len() == self.connected.len()
                    && self.layout.iter().all(|(p, _)| sources.insert(p.source))))
    }

    pub(super) fn preview_only(&self, added: Endpoint) -> bool {
        let mut survivors = self.layout.clone();
        survivors.retain(|(p, _)| p.target != added);
        survivors.len() + 1 == self.layout.len() && same_layout(&survivors, &self.stored)
    }

    // The driver activated a manual addition without storing it. Only the
    // proven new secondary may differ from the database.
    pub(super) fn store_addition(
        &self,
        inv: &Inventory,
        path: &Path,
        selection: Selection<'_>,
        allow: bool,
    ) -> Result<()> {
        self.active.validate()?;
        let fresh = current(allow)?;
        let seen = Self::read()?;
        if fresh.nodes != inv.nodes
            || !seen.matches(&fresh.config)
            || !seen.matches(&self.active)
            || !seen.unchanged_database(self)
            || !seen.preview_only(target(path))
            || seen.protected(None, &session_connectors())
            || fresh
                .source_names
                .values()
                .any(|name| crate::display_mode::is_temporary(name))
            || !selection.matches(&fresh, path)?
        {
            return Err(busy());
        }
        recheck(&self.active.placements()?, allow)?;
        self.active.persist()
    }

    pub(super) fn unchanged_database(&self, earlier: &Self) -> bool {
        self.connected == earlier.connected && self.stored == earlier.stored
    }

    pub(super) fn only_change(&self, earlier: &Self, changed: Endpoint) -> bool {
        let survivor = |(p, _): &&(Placement, u32)| p.target != changed;
        self.unchanged_database(earlier)
            && self
                .layout
                .iter()
                .filter(survivor)
                .eq(earlier.layout.iter().filter(survivor))
    }

    pub(super) fn identifies(&self, id: Endpoint, connector: &Connector) -> bool {
        self.connected.get(&id) == Some(connector)
    }

    // The adapter restart can renumber both ends. Match each survivor by
    // connector first, then compare the remaining settings in priority order.
    fn keeps_survivors(&self, old: &Self, added: Endpoint) -> bool {
        let mut survivors = self.layout.iter().filter(|(p, _)| p.target != added);
        old.layout.iter().all(|(prior, flags)| {
            let Some((now, current_flags)) = survivors.next() else {
                return false;
            };
            let Some(id) = old.connected.get(&prior.target) else {
                return false;
            };
            let mut mapped = *prior;
            mapped.source = now.source;
            mapped.target = now.target;
            self.identifies(now.target, id) && mapped == *now && flags == current_flags
        }) && survivors.next().is_none()
    }

    pub(super) fn grew_by(&self, old: &Self, id: Endpoint, added: &Connector) -> bool {
        let connectors = |seen: &Self| seen.connected.values().cloned().collect::<HashSet<_>>();
        let mut prior = connectors(old);
        let mut sources = HashSet::new();
        old.stored_exactly()
            && self.layout.iter().all(|(p, _)| sources.insert(p.source))
            && prior.len() == old.connected.len()
            && prior.insert(added.clone())
            && prior.len() == self.connected.len()
            && prior == connectors(self)
            && self.identifies(id, added)
            && self.keeps_survivors(old, id)
    }

    pub(super) fn new_secondary(&self, old: &Self, id: Endpoint, added: &Connector) -> bool {
        self.secondary_added(old, id, added) && self.can_detach(id)
    }

    pub(super) fn can_detach(&self, changed: Endpoint) -> bool {
        self.layout.len() == self.stored.len()
            && self
                .layout
                .iter()
                .zip(&self.stored)
                .all(|((a, f), (b, g))| {
                    f == g
                        && if a.target == changed {
                            a.matches_for_detach(b)
                        } else {
                            a.is_stored_as(b)
                        }
                })
            && !self.protected(Some(changed), &session_connectors())
    }

    pub(super) fn secondary_added(&self, old: &Self, id: Endpoint, added: &Connector) -> bool {
        self.grew_by(old, id, added)
            && self.layout.len() == old.layout.len() + 1
            && self
                .layout
                .iter()
                .any(|(p, _)| p.target == id && (p.mode.position.x, p.mode.position.y) != (0, 0))
            && self
                .layout
                .iter()
                .any(|(p, _)| p.target != id && (p.mode.position.x, p.mode.position.y) == (0, 0))
    }

    pub(super) fn protected(&self, except: Option<Endpoint>, protected: &[Connector]) -> bool {
        self.layout.iter().any(|(p, _)| {
            Some(p.target) != except
                && self
                    .connected
                    .get(&p.target)
                    .is_none_or(|id| protected.contains(id))
        })
    }

    pub(super) fn can_store(&self, changed: Endpoint) -> bool {
        self.stored_exactly() && !self.protected(Some(changed), &session_connectors())
    }

    pub(super) fn can_restore(&self, live: &Self, restore: &Config) -> bool {
        self.connected == live.connected
            && self.matches(restore)
            && live.stored_exactly()
            && !self.protected(None, &session_connectors())
    }
}

// A driver restart can store an earlier preview and renumber every endpoint.
// These identities can only veto a save. They never select a screen to remove.
static SESSION: Mutex<Vec<Connector>> = Mutex::new(Vec::new());

fn session_connectors() -> MutexGuard<'static, Vec<Connector>> {
    SESSION.lock().unwrap_or_else(|p| p.into_inner())
}

pub(super) fn active_preview(inv: &Inventory) -> bool {
    if session_connectors().is_empty() {
        return false;
    }
    // A screen removed outside this process must not block later additions.
    // Do not hold the registry lock while asking Windows about a connector.
    inv.config
        .active()
        .any(|p| inv.managed(p) && connector(p).is_ok_and(|id| session_connectors().contains(&id)))
}

pub(super) fn mark_session(id: Connector, temporary: bool) {
    let mut protected = session_connectors();
    protected.retain(|other| *other != id);
    if temporary {
        protected.push(id);
    }
}

fn same_layout(live: &Layout, stored: &Layout) -> bool {
    live.len() == stored.len()
        && live
            .iter()
            .zip(stored)
            .all(|((a, flags), (b, saved))| a.is_stored_as(b) && flags == saved)
}

/// What was removed, and the screens as they were right after it.
struct Note {
    removed: Vec<Endpoint>,
    connected: Connected,
    stored: Layout,
    different: u32,
    failed: u32,
}

#[derive(Debug, PartialEq, Eq)]
enum Look {
    /// The screens are being changed, or have a temporary resolution.
    Wait,
    /// The active layout is the stored one without the removed monitors.
    Store,
    /// The active layout is another one, and what is the first difference.
    Differs(String),
    /// There is nothing left to store, or somebody else has stored something.
    Drop(String),
}

impl Note {
    fn look(&self, now: &Seen) -> Look {
        if now.connected != self.connected {
            let (was, is) = (self.connected.len(), now.connected.len());
            return Look::Drop(format!("connected monitors {is}, before {was}"));
        }
        if now.stored != self.stored {
            let first = first_difference(&now.stored, &self.stored);
            return Look::Drop(format!("the stored layout changed: {first}"));
        }
        let is_gone = |id: Endpoint| self.removed.contains(&id) && !has(&now.layout, id);
        if !self.stored.iter().any(|(p, _)| is_gone(p.target)) {
            return Look::Drop("the monitor is on again".into());
        }
        let mut sources = HashSet::new();
        if self.stored.iter().any(|(p, _)| !sources.insert(p.source)) {
            return Look::Differs("a duplicated screen".into());
        }
        let kept: Layout = self
            .stored
            .iter()
            .filter(|(p, _)| !is_gone(p.target))
            .copied()
            .collect();
        if !same_layout(&now.layout, &kept) {
            return Look::Differs(first_difference(&now.layout, &kept));
        }
        let is_primary =
            |(p, _): &(Placement, u32)| (p.mode.position.x, p.mode.position.y) == (0, 0);
        if !kept.iter().any(is_primary) {
            return Look::Differs("no primary screen".into());
        }
        Look::Store
    }
}

fn first_difference(now: &Layout, stored: &Layout) -> String {
    if now.len() != stored.len() {
        return format!("screens {}, stored {}", now.len(), stored.len());
    }
    now.iter()
        .zip(stored)
        .find_map(|((a, now), (b, stored))| {
            let flags = || (now != stored).then(|| format!("flags {now:#x}, stored {stored:#x}"));
            a.difference(b).or_else(flags)
        })
        .unwrap_or_else(|| "another field".into())
}

pub(super) trait Screens {
    /// `None` while they cannot be read, or one has a temporary resolution.
    fn read(&mut self) -> Option<Seen>;
    fn validate(&mut self, layout: &Config) -> Result<()>;
    fn store(&mut self, layout: &Config) -> Result<()>;
}

struct Win32;

impl Screens for Win32 {
    fn read(&mut self) -> Option<Seen> {
        crate::sync_thread_to_input_desktop(false).ok()?;
        for path in Config::query(QDC_ONLY_ACTIVE_PATHS).ok()?.active() {
            if crate::display_mode::is_temporary(&source_name(path).ok()?) {
                return None;
            }
        }
        Seen::read()
            .ok()
            .filter(|now| !now.protected(None, &session_connectors()))
    }

    fn validate(&mut self, layout: &Config) -> Result<()> {
        layout.validate()
    }

    // This applies the layout as well. It is the active one, but the screens can still flicker.
    // Windows shows a screen without scaling as "identity", so the stored scaling of the
    // remaining screens can become that.
    fn store(&mut self, layout: &Config) -> Result<()> {
        crate::sync_thread_to_input_desktop(false)?;
        layout.persist()
    }
}

#[derive(Default)]
pub(super) struct Unsaved {
    note: Option<Note>,
    running: bool,
}

impl Unsaved {
    /// True if there is a removal that is still to be stored.
    pub fn add(&mut self, id: Endpoint, now: Seen) -> bool {
        let mut removed = vec![id];
        if let Some(note) = self.note.take() {
            // Whoever has stored something since then has decided about the earlier ones.
            if note.stored == now.stored && note.connected == now.connected {
                // One that is on was added again since then.
                let still = |old: &Endpoint| *old != id && !has(&now.layout, *old);
                removed.extend(note.removed.into_iter().filter(still));
            }
        }
        removed.retain(|id| has(&now.stored, *id));
        self.note = (!removed.is_empty()).then_some(Note {
            removed,
            connected: now.connected,
            stored: now.stored,
            different: 0,
            failed: 0,
        });
        self.note.is_some()
    }

    /// One look at the screens. Tells how it ended once nothing is left to do.
    pub fn step(&mut self, change: &Mutex<()>, screens: &mut impl Screens) -> Option<String> {
        let Some(note) = &mut self.note else {
            return Some("nothing to store".into());
        };
        let look = match screens.read() {
            Some(now) => note.look(&now),
            None => Look::Wait,
        };
        if look == Look::Store {
            note.different = 0;
        }
        // Without the lock this may be an addition that is only tried out and is undone again.
        // So whatever ends the note is decided under it.
        let looked = match look {
            Look::Wait => Ok(Look::Wait),
            Look::Differs(reason) if note.different + 1 < DIFFERENT_LOOKS => {
                Ok(Look::Differs(reason))
            }
            _ => settle(note, change, screens).map_err(|err| err.to_string()),
        };
        let ended = match looked {
            Ok(Look::Wait) => None,
            Ok(Look::Store) => Some("stored".into()),
            Ok(Look::Drop(reason)) => Some(format!("dropped, {reason}")),
            Ok(Look::Differs(reason)) => {
                note.different += 1;
                (note.different >= DIFFERENT_LOOKS).then(|| format!("dropped, {reason}"))
            }
            Err(reason) => {
                note.failed += 1;
                tracing::warn!(%reason, "the removal of a virtual display could not be stored");
                (note.failed >= TRIES).then(|| "dropped, it failed too often".into())
            }
        };
        if ended.is_some() {
            self.note = None;
        }
        ended
    }
}

// Looks again under the lock, and stores the layout if that is still right. `Look::Store`
// means that it is stored. The lock is only taken here, because an addition or a removal
// fails while it is held.
fn settle(note: &mut Note, change: &Mutex<()>, screens: &mut impl Screens) -> Result<Look> {
    let Ok(_change) = try_lock_change(change) else {
        return Ok(Look::Wait);
    };
    let Some(first) = screens.read() else {
        return Ok(Look::Wait);
    };
    note.removed.retain(|id| !has(&first.layout, *id));
    let look = note.look(&first);
    if look != Look::Store {
        return Ok(look);
    }
    screens.validate(&first.active)?;
    // Both layouts can change until the very last moment.
    let Some(last) = screens.read() else {
        return Ok(Look::Wait);
    };
    let look = note.look(&last);
    if look != Look::Store {
        return Ok(look);
    }
    if last.layout != first.layout {
        return Ok(Look::Wait);
    }
    screens.store(&first.active)?;
    Ok(Look::Store)
}

static UNSAVED: Mutex<Unsaved> = Mutex::new(Unsaved {
    note: None,
    running: false,
});

fn unsaved() -> MutexGuard<'static, Unsaved> {
    UNSAVED.lock().unwrap_or_else(|p| p.into_inner())
}

/// Call it right after a removal that was not stored, under `DISPLAY_MUTATION_LOCK`. Nobody
/// waits for the thread. If the process ends before it is done, the monitor can come back.
pub(super) fn remember(id: Endpoint, prior: &Seen) {
    let now = match Seen::read() {
        Ok(now) => now,
        Err(err) => {
            tracing::warn!(reason = %err, "the removal of a virtual display stays unstored");
            return;
        }
    };
    if !now.unchanged_database(prior) {
        return;
    }
    enqueue(id, now);
}

pub(super) fn remember_detach(id: Endpoint, connector: Connector, prior: &Seen) {
    let Ok(now) = Seen::read() else {
        tracing::warn!("MttVDD detach recovery skipped: layout unavailable");
        return;
    };
    if now.detached(prior, id) {
        mark_session(connector, false);
        enqueue(id, now);
    } else {
        tracing::warn!("MttVDD detach recovery skipped: unchanged database removal not verified");
    }
}

fn enqueue(id: Endpoint, now: Seen) {
    let mut state = unsaved();
    if !state.add(id, now) || state.running {
        return;
    }
    let spawned = thread::Builder::new()
        .name("td-layout-save".into())
        .spawn(|| loop {
            thread::sleep(INTERVAL);
            let mut state = unsaved();
            if let Some(result) = state.step(&DISPLAY_MUTATION_LOCK, &mut Win32) {
                state.running = false;
                tracing::info!(%result, "the removal of a virtual display at a temporary resolution");
                return;
            }
        });
    state.running = spawned.is_ok();
    if spawned.is_err() {
        state.note = None;
    }
}
