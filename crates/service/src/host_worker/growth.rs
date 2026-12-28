//! Finish an interrupted, cleanup-enabled MttVDD restart on the next interactive
//! console. Nothing is written to the desktop until both the original owner and
//! the driver's evidence have been re-established.
use super::{
    now_unix, session_scope, HostConfig, HostStore, SettingsScope, WorkerState, STATE_CHANGE,
};
use crate::store::growth::Record;
use std::{
    sync::{mpsc, Arc},
    thread,
    time::{Duration, Instant},
};
use tailnet_desk_capture::vdd_control::{
    recover_interrupted_growth, GrowthEvent, GrowthRecovery, InterruptedGrowth, IssuedGrowth,
};
use tailnet_desk_protocol::DesktopKind;
use tokio::sync::watch;

const MAX_AGE: Duration = Duration::from_secs(10 * 60);
const PROBE_INTERVAL: Duration = Duration::from_millis(300);
// Only a driver restart in the session Windows just logged off may be witnessed
// by the service. A later boot or login can consume proof, never create it.
const ISSUANCE_WINDOW: Duration = Duration::from_secs(10);

fn enabled(config: &HostConfig, now: u64) -> bool {
    config.enabled
        && config.options.allow_remote_vdd_control
        && config.options.cleanup_temp_vdd_on_disconnect
        && config
            .options
            .host_disarm_at_unix
            .is_none_or(|end| now < end)
}

// Fingerprint the protected configuration file, not the option values. Saving
// off then on again is a new grant, even with identical final settings.
fn current_policy(store: &HostStore) -> Option<(SettingsScope, [u8; 32])> {
    let policy = store.growth_policy().ok()??;
    enabled(&policy.config, now_unix()).then_some((policy.host, policy.revision))
}

#[derive(Default)]
pub(super) struct Generation {
    number: u64,
    needs_discard: bool,
}

impl Generation {
    fn advance(&mut self, store: &HostStore) -> Result<(), crate::ServiceError> {
        self.number += 1;
        if self.needs_discard {
            store.discard_growth()?;
            self.needs_discard = false;
        }
        Ok(())
    }

    fn publish<T: serde::Serialize>(
        &mut self,
        store: &HostStore,
        number: u64,
        record: &Record<T>,
    ) -> Result<bool, crate::ServiceError> {
        if self.number != number {
            return Ok(false);
        }
        store.save_growth(record)?;
        self.needs_discard = true;
        Ok(true)
    }
}

// Never hold the admission lock while waiting for a journal write. Either the
// successor removes a completed write, or the late result sees a new generation.
pub(super) fn supersede(state: &WorkerState) -> Result<(), crate::ServiceError> {
    state
        .growth
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .advance(&state.store)
}

pub(super) async fn on_activated(state: &Arc<WorkerState>) -> Result<(), String> {
    if let Ok(mut generation) = state.growth.try_lock() {
        if !generation.needs_discard {
            generation.number += 1;
            return Ok(());
        }
    }
    let worker = state.clone();
    tokio::task::spawn_blocking(move || supersede(&worker))
        .await
        .map_err(|_| "Display cleanup interrupted")?
        .map_err(|_| "Display cleanup pending".to_owned())
}

fn fresh(created: u64, now: u64) -> bool {
    now.checked_sub(created)
        .is_some_and(|age| age < MAX_AGE.as_secs())
}

fn owner_matches(owner: SettingsScope, host: SettingsScope) -> bool {
    matches!(owner, SettingsScope::Console(_)) && session_scope(host, owner) == Some(owner)
}

pub(super) struct Origin {
    owner: SettingsScope,
    host: SettingsScope,
    revision: [u8; 32],
    number: u64,
    session: u32,
}

impl Origin {
    /// Sample identity before the driver call, never from a successor's desktop.
    pub(super) fn capture(worker: &WorkerState, gate: &Arc<super::AtomicBool>) -> Option<Self> {
        let number = worker
            .growth
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .number;
        let (host, revision) = current_policy(&worker.store)?;
        let session = crate::current_session()?;
        let owner = SettingsScope::active_console()?;
        if !crate::live_console(session)
            || !owner_matches(owner, host)
            || crate::console_desktop() != DesktopKind::Default
        {
            return None;
        }
        let inner = worker.inner.lock().unwrap_or_else(|e| e.into_inner());
        let active = inner.active.as_ref()?;
        (Arc::ptr_eq(gate, &active.scope_held)
            && !active.summary.view_only
            && owner_matches(owner, active.scope)
            && !inner.admission_closed())
        .then_some(Self {
            owner,
            host,
            revision,
            number,
            session,
        })
    }

    fn journal(self, state: &WorkerState, events: mpsc::Receiver<(u64, GrowthEvent)>) {
        let mut issued = None;
        for (time, event) in events {
            let display = match event {
                GrowthEvent::Issued(seed) => {
                    issued = Some((time, rand::random::<[u8; 16]>()));
                    Proof::Issued(seed)
                }
                GrowthEvent::Interrupted(note) => Proof::Confirmed(note),
                GrowthEvent::Revoked => {
                    let mut generation = state.growth.lock().unwrap_or_else(|e| e.into_inner());
                    if generation.number == self.number && generation.needs_discard {
                        if generation.advance(&state.store).is_err() {
                            tracing::warn!(target: STATE_CHANGE, code = "growthRetirementFailed");
                        } else {
                            tracing::info!(target: STATE_CHANGE, code = "growthRetired");
                        }
                    }
                    return;
                }
            };
            let Some((created, turn)) = issued else {
                return;
            };
            if current_policy(&state.store) != Some((self.host, self.revision))
                || !fresh(created, now_unix())
            {
                tracing::info!(target: STATE_CHANGE, code = "growthOwnerChanged");
                return;
            }
            let code = match display {
                Proof::Issued(_) => "growthIssued",
                Proof::Confirmed(_) => "growthRecorded",
            };
            let record = Record {
                owner: self.owner,
                host: self.host,
                created,
                note: Evidence {
                    revision: self.revision,
                    session: self.session,
                    turn,
                    display,
                },
            };
            let mut generation = state.growth.lock().unwrap_or_else(|e| e.into_inner());
            match generation.publish(&state.store, self.number, &record) {
                Ok(true) => tracing::info!(target: STATE_CHANGE, code = code),
                Ok(false) => {
                    tracing::info!(target: STATE_CHANGE, code = "growthSuperseded");
                    return;
                }
                Err(_) => tracing::warn!(target: STATE_CHANGE, code = "growthRecordFailed"),
            }
        }
    }
}

// The count command and its outcome are the only two messages. The driver
// callback cannot touch storage or wait on the worker's admission locks.
// Joining after the display lock is released keeps the reservation alive.
pub(super) fn observe<T>(
    worker: &WorkerState,
    origin: Option<Origin>,
    add: impl FnOnce(Option<&dyn Fn(GrowthEvent)>) -> Result<T, String>,
) -> Result<T, String> {
    let Some(origin) = origin else {
        return add(None);
    };
    thread::scope(|scope| {
        let (send, receive) = mpsc::channel();
        thread::Builder::new()
            .name("svc-display-receipt".into())
            .spawn_scoped(scope, move || origin.journal(worker, receive))
            .map_err(|_| "displayUnavailable".to_owned())?;
        let added = add(Some(&|event| {
            let _ = send.send((now_unix(), event));
        }));
        drop(send);
        added
    })
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq)]
enum Proof {
    Issued(IssuedGrowth),
    Confirmed(InterruptedGrowth),
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Evidence {
    revision: [u8; 32],
    session: u32,
    turn: [u8; 16],
    display: Proof,
}

type Pending = Record<Evidence>;

// A promotion changes only the proof, not the operation being retired. Claiming
// permission to change a desktop still requires equality of the entire record.
fn same_turn(a: &Pending, b: &Pending) -> bool {
    a.note.turn == b.note.turn
        && a.owner == b.owner
        && a.host == b.host
        && a.created == b.created
        && a.note.session == b.note.session
        && a.note.revision == b.note.revision
}

fn retire(state: &WorkerState, record: &Pending) {
    if state
        .store
        .retire_growth(|current| same_turn(current, record))
        .is_ok()
    {
        return;
    }
    // The read itself can fail before the conditional removal has a chance
    // to mark the record revoked. Only the initial generation still owns the
    // startup record unconditionally. Never supersede a newer connection.
    let mut generation = state.growth.lock().unwrap_or_else(|e| e.into_inner());
    if generation.number == 0
        && generation.needs_discard
        && generation.advance(&state.store).is_err()
    {
        tracing::warn!(target: STATE_CHANGE, code = "growthRetirementFailed");
    }
}

fn in_flight(created: u64, now: u64, session: u32, lost: u32) -> bool {
    session != 0
        && session != u32::MAX
        && session == lost
        && now
            .checked_sub(created)
            .is_some_and(|age| age < ISSUANCE_WINDOW.as_secs())
}

/// Called only by the Session 0 supervisor after an actual WTS logoff. There
/// is no desktop access here. The worker could already be gone, or still be
/// revoking the same receipt. Only a matching CAS may promote it to proof.
pub(crate) fn confirm_logged_off_growth(
    store: &HostStore,
    session: u32,
    still_logged_off: &dyn Fn() -> bool,
) {
    let Ok(Some(record)) = crate::store::retry_read(|| store.load_growth::<Evidence>()) else {
        return;
    };
    let Proof::Issued(seed) = &record.note.display else {
        return;
    };
    if !owner_matches(record.owner, record.host)
        || !in_flight(record.created, now_unix(), record.note.session, session)
    {
        return;
    }
    tracing::info!(target: STATE_CHANGE, code = "growthLogoffObserved");
    let deadline = Instant::now() + ISSUANCE_WINDOW;
    let timely = || {
        Instant::now() < deadline
            && in_flight(record.created, now_unix(), record.note.session, session)
    };
    // A switch to the new sign-in console can take time; an old decision
    // about the deadline or saved policy cannot outlive that transition.
    let active = || timely() && still_logged_off() && timely();
    let policy = || current_policy(store) == Some((record.host, record.note.revision));
    if !policy() {
        return;
    }
    let mut absent = false;
    let mut last = "growthObservationExpired";
    while active() {
        let added = match seed.observe_logout() {
            Ok(None) => {
                absent = true;
                last = "growthRosterUnchanged";
                None
            }
            Ok(Some(display)) => Some(display),
            Err(code) => {
                last = code;
                None
            }
        };
        if let Some(display) = added {
            if !active() || !policy() || !active() {
                return;
            }
            let replacement = Record {
                owner: record.owner,
                host: record.host,
                created: record.created,
                note: Evidence {
                    revision: record.note.revision,
                    session,
                    turn: record.note.turn,
                    display: Proof::Confirmed(display),
                },
            };
            match store.replace_growth(&record, &replacement) {
                Ok(true) => {
                    let code = if absent {
                        "growthArrivedAfterLogout"
                    } else {
                        "growthObservedAtLogout"
                    };
                    tracing::info!(target: STATE_CHANGE, code = code);
                }
                Ok(false) => tracing::info!(target: STATE_CHANGE, code = "growthSuperseded"),
                Err(_) => tracing::warn!(target: STATE_CHANGE, code = "growthRecordFailed"),
            }
            return;
        }
        thread::sleep(Duration::from_millis(125));
    }
    tracing::info!(target: STATE_CHANGE, code = last);
    tracing::info!(target: STATE_CHANGE, code = "growthLogoffUnconfirmed");
}

// A detached waiter has no authority once the worker drops its last sender.
fn shutting_down(shutdown: &watch::Receiver<bool>) -> bool {
    *shutdown.borrow() || shutdown.has_changed().is_err()
}

/// Only a pending record needs a thread. It never binds a Tokio thread to the
/// input desktop and never holds the admission barrier while waiting for login.
pub(super) fn start(state: &Arc<WorkerState>, shutdown: watch::Receiver<bool>) {
    let pending = crate::store::retry_read(|| state.store.load_growth::<Evidence>());
    if matches!(pending, Ok(None)) {
        return;
    }
    // A future login might be able to decrypt a record this worker could not
    // read. Retire it before accepting viewers, even if nobody ever connects.
    state
        .growth
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .needs_discard = true;
    let Ok(Some(record)) = pending else {
        tracing::warn!(target: STATE_CHANGE, code = "growthRecordUnreadable");
        if supersede(state).is_err() {
            tracing::warn!(target: STATE_CHANGE, code = "growthRetirementFailed");
        }
        return;
    };
    if shutting_down(&shutdown) {
        return;
    }
    let worker = state.clone();
    if thread::Builder::new()
        .name("svc-display-recovery".into())
        .spawn(move || wait_for_owner(&worker, record, shutdown))
        .is_err()
    {
        tracing::warn!(target: STATE_CHANGE, code = "growthRecoveryUnavailable");
        if supersede(state).is_err() {
            tracing::warn!(target: STATE_CHANGE, code = "growthRetirementFailed");
        }
    }
}

fn wait_for_owner(state: &WorkerState, mut record: Pending, shutdown: watch::Receiver<bool>) {
    let deadline = Instant::now() + MAX_AGE;
    while !shutting_down(&shutdown) {
        if !fresh(record.created, now_unix())
            || Instant::now() >= deadline
            || !owner_matches(record.owner, record.host)
        {
            retire(state, &record);
            return;
        }
        if crate::console_desktop() == DesktopKind::Default {
            if let Some(user) = SettingsScope::active_console() {
                if user != record.owner
                    || current_policy(&state.store) != Some((record.host, record.note.revision))
                {
                    retire(state, &record);
                    tracing::info!(target: STATE_CHANGE, code = "growthOwnerChanged");
                    return;
                }
                if matches!(record.note.display, Proof::Issued(_)) {
                    // The supervisor can publish while this worker waits at
                    // the sign-in screen. Never infer an addition at login.
                    let latest = crate::store::retry_read(|| state.store.load_growth::<Evidence>());
                    let Ok(Some(latest)) = latest else {
                        if latest.is_err() {
                            retire(state, &record);
                        }
                        return;
                    };
                    if !same_turn(&record, &latest) {
                        return;
                    }
                    record = latest;
                }
                restore(state, &record, &shutdown, recover_interrupted_growth);
                return;
            }
        }
        thread::sleep(PROBE_INTERVAL);
    }
}

fn restore(
    state: &WorkerState,
    record: &Pending,
    shutdown: &watch::Receiver<bool>,
    mut recover: impl FnMut(&InterruptedGrowth, &dyn Fn() -> bool) -> GrowthRecovery,
) {
    let Proof::Confirmed(display) = &record.note.display else {
        retire(state, record);
        tracing::info!(target: STATE_CHANGE, code = "growthReceiptUnproven");
        return;
    };
    let eligible = |inner: &super::WorkerInner| {
        !inner.admission_closed()
            && inner.active.is_none()
            && inner.attempt_in_flight.is_none()
            && inner.resume.is_none()
            && inner.options.allow_remote_vdd_control
            && inner.options.cleanup_temp_vdd_on_disconnect
    };
    // Exclude admission exactly as for ordinary display teardown.
    let inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
    if inner.stopping || shutting_down(shutdown) {
        return;
    }
    if !eligible(&inner) {
        drop(inner);
        retire(state, record);
        return;
    }
    let _restore = match state.display_restore.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            drop(inner);
            retire(state, record);
            return;
        }
    };
    let _pending = state.display_restores.reserve();
    drop(inner);
    // The pipe closes admission before its ACK, but only signals the watch
    // after sending it. Never wait for inner under either display lock, or
    // keep it across the policy and desktop probes.
    let admitted =
        || !shutting_down(shutdown) && state.inner.try_lock().is_ok_and(|inner| eligible(&inner));
    let authorized = || {
        admitted()
            && fresh(record.created, now_unix())
            && current_policy(&state.store) == Some((record.host, record.note.revision))
            && SettingsScope::active_console() == Some(record.owner)
            && crate::console_desktop() == DesktopKind::Default
            && admitted()
    };
    match state.store.claim_growth(record) {
        Ok(true) if authorized() => {}
        Ok(_) => return,
        Err(_) => {
            retire(state, record);
            return;
        }
    }
    // A late DXGI publication may be retried, but no successful or uncertain
    // write can be replayed. The record has already been consumed atomically.
    let deadline = Instant::now() + Duration::from_secs(5);
    let code = loop {
        match recover(display, &authorized) {
            GrowthRecovery::Restored => break "growthRestored",
            GrowthRecovery::Unchanged => break "growthAlreadyClean",
            GrowthRecovery::Changed => break "growthLayoutChanged",
            GrowthRecovery::Retry if Instant::now() < deadline && authorized() => {
                thread::sleep(PROBE_INTERVAL);
            }
            GrowthRecovery::Retry => break "growthRestoreUnavailable",
        }
    };
    tracing::info!(target: STATE_CHANGE, code = code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_session_retires_stored_and_late_results_even_without_another_display_request() {
        let _service = crate::store::simulated::Service::start(None);
        let dir =
            std::env::temp_dir().join(format!("tnd-growth-turn-{:032x}", rand::random::<u128>()));
        let store = HostStore::for_dir(dir.clone(), false);
        let mut generation = Generation::default();
        let record = Record {
            owner: SettingsScope::Console([9; 32]),
            host: SettingsScope::Admin,
            created: 37,
            note: 5_u32,
        };
        let first = generation.number;
        assert!(generation.publish(&store, first, &record).unwrap());
        generation.advance(&store).unwrap();
        assert!(store.load_growth::<u32>().unwrap().is_none());
        assert!(!generation.publish(&store, first, &record).unwrap());
        assert!(store.load_growth::<u32>().unwrap().is_none());
        assert!(generation
            .publish(&store, generation.number, &record)
            .unwrap());
        assert!(store.claim_growth(&record).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn issued_command_alone_never_proves_a_display_and_revocation_survives_restart() {
        use serde_json::json;

        let owner = SettingsScope::Console([3; 32]);
        let _service = crate::store::simulated::Service::start(Some(owner));
        let dir =
            std::env::temp_dir().join(format!("tnd-issuance-{:032x}", rand::random::<u128>()));
        let store = HostStore::for_dir(dir.clone(), false);
        let mut config = HostConfig {
            enabled: true,
            ..HostConfig::default()
        };
        config.options.allow_remote_vdd_control = true;
        config.options.cleanup_temp_vdd_on_disconnect = true;
        store
            .save_config_in_scope(SettingsScope::Admin, &config)
            .unwrap();
        let (host, revision) = current_policy(&store).unwrap();
        let state = WorkerState::new(store);
        let origin = || Origin {
            owner,
            host,
            revision,
            number: 0,
            session: 3,
        };
        let seed = || {
            let panel = [1_u8; 32];
            serde_json::from_value(json!({
                "before": {
                    "adapter": ([4_u8; 32]), "preset": [1920,1080,60],
                    "connected": [panel], "active": [], "stored": []
                },
                "roster": {"count": 1, "digest": ([2_u8; 32])}
            }))
            .unwrap()
        };

        let run = |revoke| {
            let (send, receive) = mpsc::channel();
            let now = now_unix();
            send.send((now, GrowthEvent::Issued(seed()))).unwrap();
            if revoke {
                send.send((now, GrowthEvent::Revoked)).unwrap();
            }
            drop(send);
            origin().journal(&state, receive);
        };
        run(false);
        let issued = state.store.load_growth::<Evidence>().unwrap().unwrap();
        assert!(matches!(issued.note.display, Proof::Issued(_)));
        confirm_logged_off_growth(&state.store, 4, &|| panic!("wrong session observed"));
        confirm_logged_off_growth(&state.store, 3, &|| false);
        assert!(state.store.load_growth::<Evidence>().unwrap().as_ref() == Some(&issued));
        run(true);
        drop(state);
        let restarted = HostStore::for_dir(dir.clone(), false);
        assert!(restarted.load_growth::<Evidence>().unwrap().is_none());
        assert!(!restarted.claim_growth(&issued).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unreadable_growth_must_be_retired_before_a_successor_can_take_over() {
        use crate::store::{refused, simulated::Service, READ_TRIES};
        use serde_json::json;
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Foundation::ERROR_NOT_ENOUGH_MEMORY;

        const SUCCESSOR: SettingsScope = SettingsScope::Console([2; 32]);
        let owner = SettingsScope::Console([1; 32]);
        let console = Service::start(Some(owner));
        let dir = std::env::temp_dir().join(format!(
            "tnd-growth-restart-{:032x}",
            rand::random::<u128>()
        ));
        let store = HostStore::for_dir(dir.clone(), false);
        let mut config = HostConfig {
            enabled: true,
            ..HostConfig::default()
        };
        config.options.allow_remote_vdd_control = true;
        config.options.cleanup_temp_vdd_on_disconnect = true;
        store
            .save_config_in_scope(SettingsScope::Admin, &config)
            .unwrap();
        let (host, revision) = current_policy(&store).unwrap();

        // Use the real protected Evidence type so this record would still load
        // on a restart, not a payload that would always fail deserialization.
        let panel = [3_u8; 32];
        let layout = json!([[panel, {
            "size": [1920, 1080], "position": [0, 0], "format": 3, "rotation": 1,
            "scaling": 1, "refresh": [60, 1], "scanline": 1, "technology": 17,
            "pixel_rate": 148500000, "horizontal": [67500, 1], "vertical": [60, 1],
            "active": [1920, 1080], "total": [2200, 1125], "standard": 0, "signal_scanline": 1
        }, 1]]);
        let display = serde_json::from_value(json!({
            "before": {
                "adapter": ([4_u8; 32]), "preset": [1920, 1080, 60],
                "connected": [panel], "active": layout, "stored": layout
            },
            "addition": ([5_u8; 32])
        }))
        .unwrap();
        let pending = Record {
            owner,
            host,
            created: now_unix(),
            note: Evidence {
                revision,
                session: 1,
                turn: [7; 16],
                display: Proof::Confirmed(display),
            },
        };
        store.save_growth(&pending).unwrap();
        let state = Arc::new(WorkerState::new(store));
        refused::decrypting(READ_TRIES, ERROR_NOT_ENOUGH_MEMORY.0);
        start(&state, watch::channel(true).1);
        assert!(refused::decrypting_again(READ_TRIES));
        assert!(state.store.load_growth::<Evidence>().unwrap().is_none());

        // A foreign user need not open a viewer for an issued receipt to
        // become stale, even if Session 0 promoted it before the login.
        let prior = Record {
            owner,
            host,
            created: pending.created,
            note: Evidence {
                revision,
                session: 1,
                turn: pending.note.turn,
                display: Proof::Issued(
                    serde_json::from_value(json!({
                        "before": {
                            "adapter": ([4_u8; 32]), "preset": [1920, 1080, 60],
                            "connected": [panel], "active": layout, "stored": layout
                        },
                        "roster": {"count": 1, "digest": ([2_u8; 32])}
                    }))
                    .unwrap(),
                ),
            },
        };
        state.store.save_growth(&prior).unwrap();
        assert!(state.store.replace_growth(&prior, &pending).unwrap());
        assert!(!state.store.claim_growth(&prior).unwrap());
        retire(&state, &prior);
        assert!(state.store.load_growth::<Evidence>().unwrap().is_none());

        let mut successor = prior;
        successor.note.turn[0] ^= 1;
        state.store.save_growth(&successor).unwrap();
        retire(&state, &pending);
        assert!(state.store.load_growth::<Evidence>().unwrap().as_ref() == Some(&successor));

        // Lose read access after the initial read but before the foreign
        // login. Even without a viewer, the old record must stay revoked.
        let next = Arc::new(WorkerState::new(HostStore::for_dir(dir.clone(), false)));
        start(&next, watch::channel(true).1);
        let occupied = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(dir.join("pending-growth.bin"))
            .unwrap();
        console.switch(Some(SUCCESSOR));
        retire(&next, &successor);
        drop((occupied, next));
        assert!(state.store.load_growth::<Evidence>().unwrap().is_none());
        state.store.save_growth(&successor).unwrap();
        // The blocking admission task also needs a thread-local SYSTEM store.
        thread_local! {
            static WORKER: Service = Service::start(Some(SUCCESSOR));
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .on_thread_start(|| WORKER.with(|_| {}))
            .build()
            .unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(dir.join("pending-growth.bin"))
            .unwrap();
        // A stale callback cannot retire a newer generation on a read failure.
        retire(&state, &pending);
        drop(held);
        assert!(state.store.load_growth::<Evidence>().unwrap().as_ref() == Some(&successor));
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(dir.join("pending-growth.bin"))
            .unwrap();
        start(&state, watch::channel(true).1);
        assert!(runtime.block_on(on_activated(&state)).is_err());
        drop(held);
        assert!(state.store.load_growth::<Evidence>().unwrap().is_none());
        runtime.block_on(on_activated(&state)).unwrap();
        drop((runtime, state));

        console.switch(Some(owner));
        let restarted = HostStore::for_dir(dir.clone(), false);
        assert!(restarted.load_growth::<Evidence>().unwrap().is_none());
        assert!(!restarted.claim_growth(&pending).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn growth_rechecks_the_console_and_shutdown_ack_before_writing() {
        use super::super::{HostStop, WorkerCommand, WorkerReply};
        use crate::{desktop::SIMULATED_DESKTOP, store::refused};
        use serde_json::json;
        use windows::Win32::Foundation::ERROR_NOT_ENOUGH_MEMORY;

        let owner = SettingsScope::Console([1; 32]);
        let _service = crate::store::simulated::Service::start(Some(owner));
        let dir =
            std::env::temp_dir().join(format!("tnd-growth-stop-{:032x}", rand::random::<u128>()));
        let store = HostStore::for_dir(dir.clone(), false);
        let mut config = HostConfig {
            enabled: true,
            ..HostConfig::default()
        };
        config.options.allow_remote_vdd_control = true;
        config.options.cleanup_temp_vdd_on_disconnect = true;
        store
            .save_config_in_scope(SettingsScope::Admin, &config)
            .unwrap();
        let (host, revision) = current_policy(&store).unwrap();
        let state = Arc::new(WorkerState::new(store));
        let (pipe, shutdown) = watch::channel(false);
        for stop in [false, true] {
            SIMULATED_DESKTOP.set(Some(DesktopKind::Default));
            let display = serde_json::from_value(json!({
                "before": {
                    "adapter": ([4_u8; 32]), "preset": [1920, 1080, 60],
                    "connected": [([3_u8; 32])], "active": [], "stored": []
                },
                "addition": ([5_u8; 32])
            }))
            .unwrap();
            let record = Record {
                owner,
                host,
                created: now_unix(),
                note: Evidence {
                    revision,
                    session: 3,
                    turn: [u8::from(stop); 16],
                    display: Proof::Confirmed(display),
                },
            };
            state.store.save_growth(&record).unwrap();
            let detached = watch::channel(false).1;
            restore(&state, &record, &detached, |_, _| {
                panic!("a detached worker claimed the next worker's receipt")
            });
            assert!(state.store.load_growth::<Evidence>().unwrap().as_ref() == Some(&record));

            let mut attempted = false;
            restore(&state, &record, &shutdown, |_, authorized| {
                assert!(!attempted, "lost authority must also prevent a retry");
                attempted = true;
                assert!(state.display_restores.pending());
                assert!(state.display_restore.try_lock().is_err());
                assert!(authorized());
                if stop {
                    // Close admission during the protected configuration read.
                    // The pipe has returned an ACK but not yet sent the watch.
                    let worker = state.clone();
                    refused::decrypting(1, ERROR_NOT_ENOUGH_MEMORY.0);
                    refused::then(move || {
                        assert!(worker.inner.try_lock().is_ok());
                        assert!(matches!(
                            worker.handle_command(WorkerCommand::Shutdown {
                                cause: HostStop::Restart,
                            }),
                            (WorkerReply::Ack { ok: true, .. }, true)
                        ));
                    });
                } else {
                    // The SID still matches, but this is no longer our desktop.
                    SIMULATED_DESKTOP.set(Some(DesktopKind::Unknown));
                }
                assert!(!authorized());
                assert!(!refused::is_waiting());
                assert!(!*pipe.borrow());
                GrowthRecovery::Retry
            });
            assert!(attempted);
            assert!(!state.display_restores.pending());
            assert!(state.display_restore.try_lock().is_ok());
            assert!(state.store.load_growth::<Evidence>().unwrap().is_none());
        }
        SIMULATED_DESKTOP.set(None);
        drop(state);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_the_original_interactive_owner_can_inherit_display_cleanup() {
        let a = SettingsScope::Console([1; 32]);
        let b = SettingsScope::Console([2; 32]);
        assert!(owner_matches(a, SettingsScope::Admin));
        assert!(owner_matches(a, a));
        assert!(!owner_matches(a, b));
        for unknown in [
            SettingsScope::Admin,
            SettingsScope::LocalUser,
            SettingsScope::Unbound,
        ] {
            assert!(!owner_matches(unknown, SettingsScope::Admin));
        }
    }

    #[test]
    fn logoff_may_witness_only_the_current_driver_restart_in_its_own_console() {
        assert!(in_flight(40, 40, 9, 9));
        assert!(in_flight(40, 49, 9, 9));
        assert!(!in_flight(40, 50, 9, 9));
        assert!(!in_flight(40, 39, 9, 9));
        assert!(!in_flight(40, 41, 9, 10));
        assert!(!in_flight(40, 41, 0, 0));
        assert!(!in_flight(40, 41, u32::MAX, u32::MAX));
    }

    #[test]
    fn interrupted_growth_expires_on_clock_rollback_or_a_stale_login() {
        assert!(!fresh(300, 299));
        assert!(fresh(300, 300));
        assert!(fresh(300, 899));
        assert!(!fresh(300, 900));
        assert!(!fresh(300, u64::MAX));
    }

    #[test]
    fn stopped_or_revoked_host_policy_cannot_authorize_display_recovery() {
        let mut config = HostConfig {
            enabled: true,
            ..HostConfig::default()
        };
        config.options.allow_remote_vdd_control = true;
        config.options.cleanup_temp_vdd_on_disconnect = true;
        config.options.host_disarm_at_unix = Some(80);
        assert!(enabled(&config, 79));
        assert!(!enabled(&config, 80));
        config.options.allow_remote_vdd_control = false;
        assert!(!enabled(&config, 79));
        config.options.allow_remote_vdd_control = true;
        config.options.cleanup_temp_vdd_on_disconnect = false;
        assert!(!enabled(&config, 79));
        config.options.cleanup_temp_vdd_on_disconnect = true;
        config.enabled = false;
        assert!(!enabled(&config, 79));
    }
}
