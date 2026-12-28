//! A host may end a session after the socket has already failed. In that
//! case there is no way to deliver Disconnect to the waiting viewer. Retain
//! only a short-lived digest of that session, never the peer or its proof.
use super::{retry_read, Digest, HostStore, Sha256};

const PREFIX: &str = "TailnetDesk/recover/";
pub(super) const FILE: &str = "host_disconnected.json";
const LOCK: &str = "host-disconnected.lock";
// Include the heartbeat timeout before the viewer starts its two-minute wait.
const RETAIN_SECS: u64 = 180;

#[derive(Debug, Default)]
pub(super) struct RecentDisconnects {
    loaded: bool,
    entries: Vec<(String, u64)>,
}

/// The legacy client name is only a negative hint. It can never authorize
/// access, and a manual connection has an ordinary name and a new session.
pub fn reconnect_client_name(session_id: &str) -> String {
    format!("{PREFIX}{:x}", Sha256::digest(session_id.as_bytes()))
}

/// Chosen by the viewer: use it only to pick an answer, never to allow anything.
pub fn is_reconnect_client_name(client_name: &str) -> bool {
    client_name.starts_with(PREFIX)
}

pub(crate) fn automatic(client_name: &str) -> bool {
    is_reconnect_client_name(client_name)
}

fn upsert_entry(entries: &mut Vec<(String, u64)>, name: String, until: u64) {
    if let Some((_, existing)) = entries.iter_mut().find(|(n, _)| *n == name) {
        *existing = (*existing).max(until);
    } else {
        entries.push((name, until));
    }
}

fn trim_entries(entries: &mut Vec<(String, u64)>, now: u64) {
    entries.retain(|(_, until)| *until > now);
    if entries.len() > 128 {
        entries.sort_by_key(|(_, until)| *until);
        entries.drain(..entries.len() - 128);
    }
}

fn merge_entries(entries: &mut Vec<(String, u64)>, incoming: Vec<(String, u64)>, now: u64) {
    for (name, until) in incoming {
        if until > now {
            upsert_entry(entries, name, until);
        }
    }
    trim_entries(entries, now);
}

impl HostStore {
    fn read_disconnects(&self) -> Option<Vec<(String, u64)>> {
        // What it says is lost if the next entry is written without it.
        match retry_read(|| self.read_file(FILE)).ok()? {
            None => Some(Vec::new()),
            Some(bytes) => serde_json::from_slice(&bytes).ok(),
        }
    }

    pub fn remember_disconnect(&self, session_id: &str, now: u64) {
        let lock = self.lock_record(LOCK);
        let disk = if lock.is_ok() {
            self.read_disconnects()
        } else {
            None
        };
        // Keep enforcing the in-process decision even on a failed disk read or write,
        // and never overwrite the on-disk record when its previous contents could not be read.
        let persisted = {
            let mut current = self.disconnected.lock().unwrap_or_else(|e| e.into_inner());
            // A previous successful read cannot vouch for the file we just
            // failed to load. Keep known denials and retry before allowing more.
            current.loaded = disk.is_some();
            if let Some(disk_entries) = disk {
                merge_entries(&mut current.entries, disk_entries, now);
            }
            upsert_entry(
                &mut current.entries,
                reconnect_client_name(session_id),
                now.saturating_add(RETAIN_SECS),
            );
            trim_entries(&mut current.entries, now);
            current.loaded.then(|| serde_json::to_vec(&current.entries))
        };
        match persisted {
            Some(Ok(bytes)) => {
                if self.write_atomic(FILE, &bytes).is_err() {
                    tracing::warn!("could not persist host disconnect");
                }
            }
            Some(Err(_)) => tracing::warn!("could not persist host disconnect"),
            None => tracing::warn!("could not read host disconnect record; skipping overwrite"),
        }
        drop(lock);
    }

    pub fn permits_reconnect(&self, client_name: &str, now: u64) -> bool {
        if !is_reconnect_client_name(client_name) {
            return true;
        }
        let mut current = self.disconnected.lock().unwrap_or_else(|e| e.into_inner());
        if current
            .entries
            .iter()
            .any(|(name, until)| name == client_name && *until > now)
        {
            return false;
        }
        if !current.loaded {
            if let Some(disk_entries) = self.read_disconnects() {
                merge_entries(&mut current.entries, disk_entries, now);
                current.loaded = true;
            } else {
                return false;
            }
        }
        !current
            .entries
            .iter()
            .any(|(name, until)| name == client_name && *until > now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    #[test]
    fn a_new_entry_keeps_those_from_before_when_the_file_was_busy() {
        let dir = std::env::temp_dir().join(format!("tnd-ended-{:016x}", rand::random::<u64>()));
        let store = || HostStore::for_dir(dir.clone(), false);
        store().remember_disconnect("first", 100);
        let mut open = std::fs::OpenOptions::new();
        let held = open.read(true).share_mode(0).open(dir.join(FILE)).unwrap();
        super::super::refused::then(move || drop(held));
        store().remember_disconnect("second", 101);
        let after = store();
        for id in ["first", "second"] {
            assert!(!after.permits_reconnect(&reconnect_client_name(id), 102));
        }
        assert!(after.permits_reconnect(&reconnect_client_name("third"), 102));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn oversized_disconnect_record_stays_closed_and_is_never_replaced() {
        let dir = std::env::temp_dir().join(format!("tnd-ended-{:016x}", rand::random::<u64>()));
        let store = HostStore::for_dir(dir.clone(), false);
        store.ensure_dir().unwrap();
        let entries: Vec<_> = (0..128)
            .map(|id| (reconnect_client_name(&id.to_string()), u64::MAX))
            .collect();
        let mut bytes = serde_json::to_vec(&entries).unwrap();
        let path = dir.join(FILE);
        std::fs::write(&path, &bytes).unwrap();
        assert!(!store.permits_reconnect(&entries[127].0, 1));
        assert!(store.permits_reconnect(&reconnect_client_name("new"), 1));

        // Valid JSON even with the padding: the file limit must reject it.
        bytes.resize(super::super::MAX_HOST_RECORD_BYTES as usize + 1, b' ');
        std::fs::write(&path, &bytes).unwrap();
        store.remember_disconnect("different", 2);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(!store.permits_reconnect(&reconnect_client_name("new"), 2));
        assert!(store.permits_reconnect("TailnetDesk", 2));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unreadable_file_is_not_overwritten_and_stays_fail_closed() {
        let dir = std::env::temp_dir().join(format!("tnd-ended-{:016x}", rand::random::<u64>()));
        let store = || HostStore::for_dir(dir.clone(), false);
        store().remember_disconnect("first", 100);
        let mut open = std::fs::OpenOptions::new();
        let held = open.read(true).share_mode(0).open(dir.join(FILE)).unwrap();
        let writer = store();
        writer.remember_disconnect("second", 101);
        assert!(!writer.permits_reconnect(&reconnect_client_name("first"), 102));
        assert!(!writer.permits_reconnect(&reconnect_client_name("second"), 102));
        assert!(writer.permits_reconnect("TailnetDesk", 102));
        drop(held);

        let after = store();
        assert!(!after.permits_reconnect(&reconnect_client_name("first"), 102));
        assert!(!writer.permits_reconnect(&reconnect_client_name("first"), 102));
        assert!(!writer.permits_reconnect(&reconnect_client_name("second"), 102));
        assert!(writer.permits_reconnect(&reconnect_client_name("third"), 102));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn is_reconnect_client_name_matches_only_prefix() {
        assert!(is_reconnect_client_name(&reconnect_client_name("sess-1")));
        assert!(is_reconnect_client_name(&reconnect_client_name("")));
        assert!(!is_reconnect_client_name("TailnetDesk"));
        assert!(!is_reconnect_client_name(""));
    }
}
