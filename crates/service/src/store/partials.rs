//! The files that the worker is receiving. If it stops in the middle, the next start knows
//! exactly which ones it has to remove.
use super::{HostStore, ServiceError};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub(super) const FILE: &str = "partial-downloads.json";
const LOCK: &str = "partial-downloads.lock";
// Far more than can be under way at once. What cannot be removed must not pile up.
const MAX_NOTES: usize = 64;
const MAX_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialNote {
    pub path: PathBuf,
    // The path alone could name a file that someone else made since then.
    pub volume: u64,
    pub id: [u8; 16],
    pub created: u64,
    /// The worker never changes it, so with another one somebody else has written to the file.
    pub written: u64,
    /// Whose file it is. Only with the rights of this user may it be opened again.
    pub user: Option<String>,
}

impl HostStore {
    #[cfg(test)]
    pub(crate) fn lock_partial_files(&self) -> impl Sized {
        self.lock_record(LOCK).unwrap()
    }

    /// Nothing is certain about a damaged list, so nothing is removed because of it.
    pub(crate) fn partial_files(&self) -> Result<Vec<PartialNote>, ServiceError> {
        let Some(bytes) = self.read_file_bounded(FILE, MAX_BYTES)? else {
            return Ok(Vec::new());
        };
        Ok(serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            tracing::warn!("the list of partial files is damaged");
            Vec::new()
        }))
    }

    pub(crate) fn change_partial_files(
        &self,
        change: impl FnOnce(&mut Vec<PartialNote>),
    ) -> Result<(), ServiceError> {
        let _lock = self.lock_record(LOCK)?;
        let before = self.partial_files()?;
        let mut notes = before.clone();
        change(&mut notes);
        notes.drain(..notes.len().saturating_sub(MAX_NOTES));
        if notes == before {
            return Ok(());
        }
        let bytes = serde_json::to_vec(&notes)
            .map_err(|_| ServiceError::Win32("invalid path of a received file".into()))?;
        self.write_atomic(FILE, &bytes)
    }
}
