//! The service and interactive worker share one DPAPI-protected audit record.
//! Separate queues keep a burst of failed authentications from evicting access history.
use super::{totp_otc::is_corrupt_record, HostStore, RecordLock, ServiceError};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    net::IpAddr,
    time::{Duration, Instant},
};
use tailnet_desk_protocol::{SecurityLogBucket, SecurityLogEntry};

pub(super) const FILE: &str = "security-log.bin";
const LOCK: &str = "security-log.lock";
const DAMAGED: &str = "security-log.damaged.bin";
// Allow JSON escaping for 70 entries and the persistent clear marker.
const MAX_CIPHER_BYTES: usize = 320 * 1024;
const MAX_FIELDS_BYTES: usize = 2048;
const MAX_ACCESS: usize = 30;
const MAX_POLICY: usize = 20;
const MAX_ALERTS: usize = 20;
const ALERT_WINDOW_SECS: u64 = 60;
const TTL_SECS: u64 = 14 * 86_400;
/// How long an entry is offered again while the file cannot be replaced. Who writes it can hold
/// what others need to turn hosting off.
const SAVE_WAIT: Duration = Duration::from_secs(1);

const INVALID: &str = "Invalid security log";

fn invalid_log() -> ServiceError {
    ServiceError::AccessDenied(INVALID.into())
}

/// The content is unusable, as opposed to a file that is busy or linked.
fn is_damaged(err: &ServiceError) -> bool {
    is_corrupt_record(err) || matches!(err, ServiceError::AccessDenied(m) if m == INVALID)
}

fn valid_fields(entry: &SecurityLogEntry) -> bool {
    let fields = [
        &entry.event,
        &entry.peer_id,
        &entry.peer_name,
        &entry.peer_ip,
        entry.detail.as_str(),
        entry.session_id.as_deref().unwrap_or_default(),
    ];
    !entry.event.is_empty()
        && entry.session_id.as_ref().is_none_or(|s| s.len() <= 128)
        && fields.iter().map(|s| s.len()).sum::<usize>() <= MAX_FIELDS_BYTES
        && !fields.iter().any(|s| s.chars().any(char::is_control))
}

/// Never echo an unrecognized address (it might contain other private data).
pub fn mask_ip(ip: &str) -> String {
    match ip.trim().parse::<IpAddr>() {
        Ok(IpAddr::V4(addr)) => {
            let [first, _, _, last] = addr.octets();
            format!("{first}.***.***.{last}")
        }
        Ok(IpAddr::V6(addr)) => {
            let parts = addr.segments();
            format!("{:x}:***:{:x}", parts[0], parts[7])
        }
        Err(_) if ip.is_empty() => String::new(),
        Err(_) => "***".into(),
    }
}

#[derive(Default, Serialize, Deserialize)]
struct SecurityLog {
    last_id: u64,
    access: VecDeque<SecurityLogEntry>,
    #[serde(default)]
    policy: VecDeque<SecurityLogEntry>,
    alerts: VecDeque<SecurityLogEntry>,
    #[serde(default)]
    last_cleared: Option<SecurityLogEntry>,
}

fn last_seen(e: &SecurityLogEntry) -> u64 {
    e.last_seen_unix.unwrap_or(e.ts_unix)
}

impl SecurityLog {
    fn prune(&mut self, now: u64) -> bool {
        let expired = |e: &SecurityLogEntry| now.saturating_sub(last_seen(e)) >= TTL_SECS;
        let mut changed = false;
        for queue in [&mut self.access, &mut self.policy, &mut self.alerts] {
            let before = queue.len();
            queue.retain(|e| !expired(e));
            changed |= queue.len() != before;
        }
        changed | self.last_cleared.take_if(|e| expired(e)).is_some()
    }

    fn evict_access(&mut self) {
        let mut counts = std::collections::HashMap::new();
        for e in &self.access {
            *counts.entry(&e.peer_id).or_insert(0) += 1;
        }
        let index = [2, 1]
            .into_iter()
            .find_map(|floor| self.access.iter().position(|e| counts[&e.peer_id] > floor))
            .unwrap_or(0);
        self.access.remove(index);
    }

    fn push(&mut self, mut entry: SecurityLogEntry) -> Result<(), ServiceError> {
        if !valid_fields(&entry) {
            return Err(invalid_log());
        }
        entry.last_seen_unix = None;
        if entry.bucket == SecurityLogBucket::Alert {
            // Keep the first timestamp: a continuous stream still produces
            // a fresh record each minute. Ignore future entries on rollback.
            if let Some(previous) = self.alerts.iter_mut().rev().find(|e| {
                e.peer_id == entry.peer_id
                    && e.event == entry.event
                    && entry
                        .ts_unix
                        .checked_sub(e.ts_unix)
                        .is_some_and(|age| age < ALERT_WINDOW_SECS)
            }) {
                previous.count = previous.count.saturating_add(1);
                previous.last_seen_unix = Some(last_seen(previous).max(entry.ts_unix));
                return Ok(());
            }
        }
        self.last_id = self.last_id.checked_add(1).ok_or_else(invalid_log)?;
        entry.id = self.last_id;
        entry.count = 1;
        match entry.bucket {
            SecurityLogBucket::Alert => {
                if self.alerts.len() == MAX_ALERTS {
                    self.alerts.pop_front();
                }
                self.alerts.push_back(entry);
            }
            SecurityLogBucket::Access if entry.peer_id.is_empty() => self.push_local(entry),
            SecurityLogBucket::Access => {
                if self.access.len() == MAX_ACCESS {
                    self.evict_access();
                }
                self.access.push_back(entry);
            }
        }
        Ok(())
    }

    fn push_local(&mut self, entry: SecurityLogEntry) {
        if entry.event == "cleared" {
            self.last_cleared = Some(entry);
        } else {
            if self.policy.len() == MAX_POLICY {
                self.policy.pop_front();
            }
            self.policy.push_back(entry);
        }
    }
}

impl HostStore {
    /// Keep the returned lock alive through the atomic replacement, including
    /// when a reader has to persist TTL pruning.
    fn locked_security_log(&self) -> Result<(RecordLock, SecurityLog), ServiceError> {
        let lock = self.lock_record(LOCK)?;
        Ok((lock, self.load_security_log()?))
    }

    // Called with the record lock held.
    fn load_security_log(&self) -> Result<SecurityLog, ServiceError> {
        let mut log: SecurityLog = self.load_protected(FILE, MAX_CIPHER_BYTES)?;
        let valid = |e: &SecurityLogEntry, bucket| {
            e.bucket == bucket
                && e.id != 0
                && e.id <= log.last_id
                && e.count != 0
                && valid_fields(e)
        };
        for (queue, bucket, limit) in [
            (&log.access, SecurityLogBucket::Access, MAX_ACCESS),
            (&log.policy, SecurityLogBucket::Access, MAX_POLICY),
            (&log.alerts, SecurityLogBucket::Alert, MAX_ALERTS),
        ] {
            if queue.len() > limit || queue.iter().any(|e| !valid(e, bucket)) {
                return Err(invalid_log());
            }
        }
        if log
            .policy
            .iter()
            .any(|e| !e.peer_id.is_empty() || e.event == "cleared")
            || log.last_cleared.as_ref().is_some_and(|e| {
                !valid(e, SecurityLogBucket::Access)
                    || e.event != "cleared"
                    || !e.peer_id.is_empty()
            })
        {
            return Err(invalid_log());
        }
        // v1.3.0 mixed local events into access. Keep their original IDs and times.
        if log.access.iter().any(|e| e.peer_id.is_empty()) {
            for e in std::mem::take(&mut log.access) {
                if e.peer_id.is_empty() {
                    log.push_local(e);
                } else {
                    log.access.push_back(e);
                }
            }
        }
        Ok(log)
    }

    /// A damaged history counts as empty, so that it cannot stop new records.
    fn load_security_log_or_new(&self) -> Result<(SecurityLog, bool), ServiceError> {
        match self.load_security_log() {
            Ok(log) => Ok((log, false)),
            Err(err) if is_damaged(&err) => Ok((SecurityLog::default(), true)),
            Err(err) => Err(err),
        }
    }

    /// Use the host's event time. The store allocates IDs and counts, ignoring
    /// any supplied values. Never pass credentials or tokens in the event detail.
    /// Text fields must be free of control characters and total at most 2 KiB.
    pub fn append_security_log(&self, entry: SecurityLogEntry) -> Result<(), ServiceError> {
        let started = Instant::now();
        loop {
            match self.try_append(entry.clone()) {
                // A virus scan can hold the file for longer than one save waits for it.
                Err(ServiceError::Win32(_)) if started.elapsed() < SAVE_WAIT => {
                    std::thread::sleep(super::BUSY_RETRY);
                }
                result => return result,
            }
        }
    }

    fn try_append(&self, entry: SecurityLogEntry) -> Result<(), ServiceError> {
        let _lock = self.lock_record(LOCK)?;
        let (mut log, damaged) = self.load_security_log_or_new()?;
        log.prune(entry.ts_unix);
        log.push(entry)?;
        if damaged {
            self.rename_verified(FILE, DAMAGED)?;
            tracing::warn!("damaged security log set aside");
        }
        self.save_protected(FILE, &log, MAX_CIPHER_BYTES)
    }

    /// Combined history, newest first with stable ordering within each second.
    pub fn read_security_log(&self, now_unix: u64) -> Result<Vec<SecurityLogEntry>, ServiceError> {
        let (_lock, mut log) = self.locked_security_log()?;
        if log.prune(now_unix) {
            self.save_protected(FILE, &log, MAX_CIPHER_BYTES)?;
        }
        let mut entries: Vec<_> = log
            .access
            .into_iter()
            .chain(log.policy)
            .chain(log.alerts)
            .chain(log.last_cleared)
            .collect();
        entries.sort_unstable_by_key(|e| std::cmp::Reverse((last_seen(e), e.ts_unix, e.id)));
        Ok(entries)
    }

    /// Replace all queues in one write. Keep the ID sequence across clears, unless
    /// the old history is damaged. A copy set aside earlier goes too.
    pub fn clear_with_tombstone(
        &self,
        actor_label: &str,
        now_unix: u64,
    ) -> Result<(), ServiceError> {
        let _lock = self.lock_record(LOCK)?;
        let (mut log, _) = self.load_security_log_or_new()?;
        log.access.clear();
        log.policy.clear();
        log.alerts.clear();
        log.push(SecurityLogEntry {
            id: 0,
            last_seen_unix: None,
            session_id: None,
            ts_unix: now_unix,
            bucket: SecurityLogBucket::Access,
            event: "cleared".into(),
            peer_id: String::new(),
            peer_name: actor_label.into(),
            peer_ip: String::new(),
            detail: String::new(),
            count: 1,
        })?;
        self.save_protected(FILE, &log, MAX_CIPHER_BYTES)?;
        self.remove_verified(DAMAGED)
    }

    pub fn mask_ip(ip: &str) -> String {
        mask_ip(ip)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, sync::Barrier, thread};
    use tailnet_desk_protocol::SecurityLogBucket::{Access, Alert};

    fn store() -> HostStore {
        let dir =
            std::env::temp_dir().join(format!("tnd-security-log-{:032x}", rand::random::<u128>()));
        HostStore::for_dir(dir, false)
    }

    fn entry(bucket: SecurityLogBucket, ts: u64, peer: &str, event: &str) -> SecurityLogEntry {
        SecurityLogEntry {
            last_seen_unix: None,
            session_id: None,
            id: u64::MAX,
            count: u32::MAX,
            ts_unix: ts,
            bucket,
            event: event.into(),
            peer_id: peer.into(),
            peer_name: "workstation".into(),
            peer_ip: "100.72.14.8".into(),
            detail: String::new(),
        }
    }

    #[test]
    fn access_eviction_protects_two_then_one_then_falls_back_to_fifo() {
        let mut log = SecurityLog::default();
        for peer in ["a", "b"] {
            for ts in 0..3 {
                log.push(entry(Access, ts, peer, "connected")).unwrap();
            }
        }
        for ts in 3..43 {
            log.push(entry(Access, ts, "flood", "connected")).unwrap();
        }
        for peer in ["a", "b"] {
            let times: Vec<_> = log
                .access
                .iter()
                .filter(|e| e.peer_id == peer)
                .map(|e| e.ts_unix)
                .collect();
            assert_eq!(times, [1, 2]);
        }
        let mut log = SecurityLog::default();
        for i in 0..16 {
            for ts in 0..2 {
                log.push(entry(Access, ts, &i.to_string(), "connected"))
                    .unwrap();
            }
        }
        for i in 0..16 {
            assert!(log
                .access
                .iter()
                .any(|e| e.peer_id == i.to_string() && e.ts_unix == 1));
        }
        for i in 16..31 {
            log.push(entry(Access, 3, &i.to_string(), "connected"))
                .unwrap();
        }
        assert_eq!(log.access.len(), 30);
        assert!(log
            .access
            .iter()
            .map(|e| &e.peer_id)
            .eq((1..31).map(|i| i.to_string()).collect::<Vec<_>>().iter()));
    }

    #[test]
    fn legacy_encrypted_log_migrates_local_events_and_preserves_them_through_bursts() {
        let store = store();
        let mut local = entry(Access, 1, "", "pinChanged");
        local.id = 1;
        local.count = 1;
        let old = serde_json::json!({"last_id":1, "access":[local], "alerts":[]});
        assert!(old["access"][0].get("sessionId").is_none());
        assert!(old["access"][0].get("lastSeenUnix").is_none());
        store.ensure_dir().unwrap();
        store.save_protected(FILE, &old, MAX_CIPHER_BYTES).unwrap();
        store
            .append_security_log(entry(Access, 2, "", "totpDisabled"))
            .unwrap();
        for ts in 3..53 {
            store
                .append_security_log(entry(Access, ts, "flood", "connected"))
                .unwrap();
        }
        let rows = store.read_security_log(53).unwrap();
        assert_eq!(rows.len(), MAX_ACCESS + 2);
        assert_eq!(rows[30].event, "totpDisabled");
        assert_eq!(rows[31].event, "pinChanged");
        store.clear_with_tombstone("operator", 54).unwrap();
        for ts in 55..105 {
            store
                .append_security_log(entry(Access, ts, "flood", "connected"))
                .unwrap();
            if ts < 85 {
                store
                    .append_security_log(entry(Alert, ts, &ts.to_string(), "blocked"))
                    .unwrap();
                store
                    .append_security_log(entry(Access, ts, "", "pinChanged"))
                    .unwrap();
            }
        }
        let rows = store.read_security_log(105).unwrap();
        assert_eq!(rows.len(), MAX_ACCESS + MAX_POLICY + MAX_ALERTS + 1);
        assert_eq!(rows.last().unwrap().event, "cleared");
        assert_eq!(
            store.read_security_log(54 + TTL_SECS).unwrap().len(),
            rows.len() - 1
        );
        fs::remove_dir_all(store.dir()).unwrap();
    }

    #[test]
    fn session_fields_are_bounded_in_bytes_and_share_the_text_budget() {
        let mut e = entry(Access, 1, "peer", "sessionAccepted");
        for bad in ["é".repeat(65), "bad\nid".into()] {
            e.session_id = Some(bad);
            assert!(!valid_fields(&e));
        }
        e.session_id = Some("é".repeat(64));
        assert!(valid_fields(&e));
        e.detail = "a".repeat(MAX_FIELDS_BYTES - 128);
        assert!(!valid_fields(&e));
    }

    #[test]
    fn a_hundred_alerts_never_evict_access_history() {
        let store = store();
        assert!(store.read_security_log(0).unwrap().is_empty());
        for ts in 0..31 {
            store
                .append_security_log(entry(Access, ts, "a", "connected"))
                .unwrap();
        }
        let access = store.read_security_log(31).unwrap();
        assert_eq!(access.len(), 30);
        assert_eq!(access[0].id, 31);
        assert_eq!(access[29].id, 2);
        assert!(access.iter().all(|e| e.count == 1));

        for i in 0..100 {
            store
                .append_security_log(entry(Alert, 31 + i, &format!("peer-{i}"), "blocked"))
                .unwrap();
        }
        let rows = store.read_security_log(131).unwrap();
        assert_eq!(rows.len(), 50);
        assert_eq!(rows[0].peer_id, "peer-99");
        assert_eq!(rows[19].peer_id, "peer-80");
        assert_eq!(rows[20..], access);

        store
            .append_security_log(entry(Access, 132, "b", "disconnected"))
            .unwrap();
        let after = store.read_security_log(132).unwrap();
        assert_eq!(after.len(), 50);
        assert_eq!(after[1..21], rows[..20]);
        fs::remove_dir_all(store.dir()).unwrap();
    }

    #[test]
    fn only_alerts_deduplicate_by_peer_and_event_in_fixed_windows() {
        let store = store();
        for e in [
            entry(Alert, 100, "a", "auth_failed"),
            entry(Alert, 101, "b", "auth_failed"),
            entry(Alert, 102, "a", "lockout"),
            entry(Access, 102, "a", "connected"),
            entry(Access, 102, "a", "connected"),
            entry(Alert, 159, "a", "auth_failed"),
            entry(Alert, 135, "a", "auth_failed"),
            entry(Alert, 160, "a", "auth_failed"),
        ] {
            store.append_security_log(e).unwrap();
        }
        let rows = store.read_security_log(160).unwrap();
        assert_eq!(rows.len(), 6);
        assert_eq!((rows[0].id, rows[0].ts_unix, rows[0].count), (6, 160, 1));
        assert_eq!((rows[1].id, rows[1].ts_unix, rows[1].count), (1, 100, 3));
        assert_eq!(rows[1].last_seen_unix, Some(159));
        assert!(rows[2..].iter().all(|e| e.count == 1));
        assert_eq!((rows[2].id, rows[3].id), (5, 4));
        assert_eq!(store.read_security_log(TTL_SECS + 158).unwrap().len(), 2);
        assert_eq!(store.read_security_log(TTL_SECS + 159).unwrap().len(), 1);
        fs::remove_dir_all(store.dir()).unwrap();
    }

    #[test]
    fn both_read_and_write_permanently_prune_at_fourteen_days() {
        let store = store();
        store
            .append_security_log(entry(Access, 0, "a", "connected"))
            .unwrap();
        store
            .append_security_log(entry(Alert, 1, "b", "blocked"))
            .unwrap();
        assert_eq!(store.read_security_log(TTL_SECS - 1).unwrap().len(), 2);
        assert_eq!(store.read_security_log(TTL_SECS).unwrap().len(), 1);
        // Moving the test clock back cannot bring pruned entries back.
        assert_eq!(store.read_security_log(0).unwrap()[0].id, 2);
        store
            .append_security_log(entry(Access, TTL_SECS + 1, "a", "connected"))
            .unwrap();
        let remaining = store.read_security_log(0).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, 3);
        fs::remove_dir_all(store.dir()).unwrap();
    }

    #[test]
    fn clear_replaces_both_buckets_with_one_persistent_tombstone() {
        let store = store();
        store
            .append_security_log(entry(Access, 1, "a", "connected"))
            .unwrap();
        store
            .append_security_log(entry(Alert, 2, "b", "blocked"))
            .unwrap();
        store.clear_with_tombstone("operator", 3).unwrap();
        let reopened = HostStore::for_dir(store.dir().to_owned(), false);
        let rows = reopened.read_security_log(3).unwrap();
        assert_eq!(rows.len(), 1);
        let marker = &rows[0];
        assert_eq!(marker.bucket, Access);
        assert_eq!(marker.event, "cleared");
        assert_eq!(marker.peer_name, "operator");
        assert!(marker.peer_ip.is_empty() && marker.peer_id.is_empty() && marker.detail.is_empty());
        assert_eq!((marker.id, marker.ts_unix, marker.count), (3, 3, 1));
        assert!(store.read_security_log(TTL_SECS + 3).unwrap().is_empty());
        fs::remove_dir_all(store.dir()).unwrap();
    }

    #[test]
    fn concurrent_writers_share_one_alert_counter() {
        let store = store();
        store.ensure_dir().unwrap();
        let barrier = Barrier::new(8);
        thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let other = HostStore::for_dir(store.dir().to_owned(), false);
                    barrier.wait();
                    other
                        .append_security_log(entry(Alert, 1, "a", "blocked"))
                        .unwrap();
                });
            }
        });
        let rows = store.read_security_log(1).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].count, 8);
        fs::remove_dir_all(store.dir()).unwrap();
    }

    #[test]
    fn encrypted_log_rejects_linked_objects_corruption_and_oversized_fields() {
        let store = store();
        let normal = entry(Access, 1, "a", "connected");
        store.append_security_log(normal.clone()).unwrap();
        let path = store.dir().join(FILE);
        let mut cipher = fs::read(&path).unwrap();
        assert!(serde_json::from_slice::<serde_json::Value>(&cipher).is_err());
        assert!(super::super::dpapi_unprotect(&mut cipher).is_ok());
        let mut bad = normal.clone();
        bad.detail = "x".repeat(MAX_FIELDS_BYTES);
        assert!(store.append_security_log(bad).is_err());
        assert!(store.clear_with_tombstone("spoof\nentry", 2).is_err());
        assert_eq!(store.read_security_log(2).unwrap().len(), 1);

        for name in [FILE, LOCK] {
            let link = store.dir().join("alias");
            fs::hard_link(store.dir().join(name), &link).unwrap();
            assert!(store.read_security_log(2).is_err());
            assert!(store.clear_with_tombstone("operator", 2).is_err());
            fs::remove_file(link).unwrap();
        }
        fs::remove_dir_all(store.dir()).unwrap();
    }

    #[test]
    fn a_damaged_log_is_set_aside_by_new_entries_and_replaced_by_a_clear() {
        let oversized = vec![b'x'; MAX_CIPHER_BYTES + 1];
        for damage in [b"{}".as_slice(), &oversized] {
            let store = store();
            let normal = entry(Access, 1, "a", "connected");
            store.append_security_log(normal.clone()).unwrap();
            let path = store.dir().join(FILE);
            let aside = store.dir().join(DAMAGED);

            fs::write(&path, damage).unwrap();
            assert!(store.read_security_log(2).is_err());
            // A refused entry does not touch the damaged file.
            let mut bad = normal.clone();
            bad.detail = "x".repeat(MAX_FIELDS_BYTES);
            assert!(store.append_security_log(bad).is_err());
            assert_eq!(fs::read(&path).unwrap(), damage);
            store.append_security_log(normal).unwrap();
            assert_eq!(store.read_security_log(2).unwrap().len(), 1);
            assert_eq!(fs::read(&aside).unwrap(), damage);

            fs::write(&path, damage).unwrap();
            store.clear_with_tombstone("operator", 3).unwrap();
            let rows = store.read_security_log(3).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].event, "cleared");
            assert!(!aside.exists());
            fs::remove_dir_all(store.dir()).unwrap();
        }
    }

    #[test]
    fn a_log_that_windows_cannot_decrypt_now_is_not_set_aside() {
        const RPC_S_SERVER_UNAVAILABLE: u32 = 1722;
        let store = store();
        let normal = entry(Access, 1, "a", "connected");
        store.append_security_log(normal.clone()).unwrap();
        super::super::refused::decrypting(1, RPC_S_SERVER_UNAVAILABLE);
        assert!(store.append_security_log(normal).is_err());
        assert!(!store.dir().join(DAMAGED).exists());
        assert_eq!(store.read_security_log(2).unwrap().len(), 1);
        fs::remove_dir_all(store.dir()).unwrap();
    }

    #[test]
    fn an_entry_is_not_lost_because_the_file_is_busy_for_longer_than_one_save_waits() {
        use super::super::{refused, BUSY_TRIES};
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        let store = store();
        store
            .append_security_log(entry(Access, 1, "a", "connected"))
            .unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
            .open(store.dir().join(FILE))
            .unwrap();
        refused::after(BUSY_TRIES + 1, move || drop(held));
        store
            .append_security_log(entry(Access, 2, "b", "connected"))
            .unwrap();
        assert!(!refused::is_waiting(), "the file was not busy that long");
        let rows = store.read_security_log(2).unwrap();
        let peers: Vec<_> = rows.iter().map(|e| e.peer_id.as_str()).collect();
        assert_eq!(peers, ["b", "a"]);
        fs::remove_dir_all(store.dir()).unwrap();
    }

    #[test]
    fn failed_atomic_clear_preserves_the_original_record() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        let store = store();
        store
            .append_security_log(entry(Access, 1, "a", "connected"))
            .unwrap();
        store
            .append_security_log(entry(Alert, 2, "b", "blocked"))
            .unwrap();
        let path = store.dir().join(FILE);
        let before = fs::read(&path).unwrap();
        // Allow reads, but deny the rename needed by the atomic replacement.
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
            .open(&path)
            .unwrap();
        assert!(store.clear_with_tombstone("operator", 3).is_err());
        drop(held);
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(store.read_security_log(3).unwrap().len(), 2);
        assert_eq!(fs::read_dir(store.dir()).unwrap().count(), 2);
        fs::remove_dir_all(store.dir()).unwrap();
    }

    #[test]
    fn display_masks_addresses_and_never_echoes_invalid_input() {
        assert_eq!(HostStore::mask_ip("100.72.14.8"), "100.***.***.8");
        assert_eq!(mask_ip("fd00:1234::10"), "fd00:***:10");
        assert_eq!(mask_ip("100.72.14.8 user=private"), "***");
        assert_eq!(mask_ip(""), "");
    }
}
