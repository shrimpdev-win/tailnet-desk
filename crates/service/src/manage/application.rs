//! The service must reach RUNNING before setup can publish the app. A directory
//! rename brings both generations and their identities under the install lock;
//! retries never use a path supplied by a journal, or delete an unknown file.

use super::{
    delete_file_if_exists_with_retry, is_valid_sha256_hex, move_file_with_retry, prepare,
    remove_dir_if_empty_non_reparse, stage, ManageError, ServicePaths,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::BufReader,
    path::{Path, PathBuf},
};

// Publish the executable last. These are the complete per-machine NSIS payload.
pub(super) const FILES: [&str; 4] = [
    "LICENSE",
    "THIRD_PARTY_NOTICES.md",
    "uninstall.exe",
    "tailnet-desk.exe",
];
pub(super) const PENDING: &str = ".tnd-update";
const RECORD: &str = "application.json";
const UNDO: &str = "rollback.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    before: Option<String>,
    after: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    service: Change,
    files: [Change; FILES.len()],
}

pub(super) struct Update {
    staged: PathBuf,
    journal: Journal,
    published: bool,
}

fn recovery_error(error: impl std::fmt::Display) -> ManageError {
    ManageError::service_backup_state(format!("application recovery: {error}"))
}

fn exists(path: &Path) -> Result<bool, ManageError> {
    stage::reject_reparse_point_path(path)?;
    path.try_exists().map_err(prepare::file_read_error)
}

pub(super) fn has_pending(paths: &ServicePaths) -> Result<bool, ManageError> {
    exists(&paths.base.join(PENDING)).map_err(recovery_error)
}

fn digest(path: &Path) -> Result<Option<String>, ManageError> {
    if !exists(path)? {
        return Ok(None);
    }
    prepare::sha256_regular_non_reparse(path).map(Some)
}

pub(super) fn move_into_empty(from: &Path, to: &Path) -> Result<(), ManageError> {
    if exists(to)? {
        return Err(recovery_error("destination already occupied"));
    }
    move_file_with_retry(from, to)
}

impl Update {
    pub(super) fn prepare(
        paths: &ServicePaths,
        staged: PathBuf,
        gui_hash: &str,
        service_hash: &str,
        diag: &mut impl prepare::DiagStore,
        tx: &mut impl prepare::InstallTxStore,
        tx_id: Option<&str>,
    ) -> Result<Self, ManageError> {
        // This runs in a different process from prepare-install. Do not let its
        // resume permission survive an interrupted or unverifiable installation.
        let mut blocked = |target: &Path, error: &ManageError| {
            if matches!(error, ManageError::ServiceBackupState(_)) {
                let _ = tx.set_auto_resume_allowed(false, &paths.service_image_path(), tx_id);
            }
            prepare::write_file_diag(diag, "install", target, error.exit_code());
        };
        let pending = paths.base.join(PENDING);
        if has_pending(paths).inspect_err(|error| blocked(&pending, error))? {
            let error = recovery_error("unfinished installation");
            blocked(&pending, &error);
            return Err(error);
        }
        stage::ensure_existing_dir_not_reparse(&staged)?;
        let mut installed = |path: &Path| digest(path).inspect_err(|err| blocked(path, err));
        let before = match installed(&paths.exe)? {
            Some(hash) => Some(hash),
            None => installed(&paths.backup)?,
        };
        let mut change = |name: &str| -> Result<Change, ManageError> {
            let live = paths.base.join(name);
            let before = digest(&live).inspect_err(|err| blocked(&live, err))?;
            let after = if name == FILES[3] {
                gui_hash.to_ascii_uppercase()
            } else {
                let input = staged.join(name);
                prepare::sha256_regular_non_reparse(&input)
                    .map_err(|err| ManageError::gui_hash_mismatch(err.to_string()))
                    .inspect_err(|err| blocked(&input, err))?
            };
            Ok(Change { before, after })
        };
        let journal = Journal {
            service: Change {
                before,
                after: service_hash.to_ascii_uppercase(),
            },
            files: [
                change(FILES[0])?,
                change(FILES[1])?,
                change(FILES[2])?,
                change(FILES[3])?,
            ],
        };
        prepare::verify_gui_binary_with(&staged.join(FILES[3]), gui_hash, diag)?;
        // Write and flush outside the live directory. A torn record cannot take
        // ownership of the backup slot, even if setup dies during extraction.
        let record = staged.join(journal.initial_record());
        journal.write(&record).inspect_err(|error| {
            prepare::write_file_diag(diag, "install", &record, error.exit_code());
        })?;
        Ok(Self {
            staged,
            journal,
            published: false,
        })
    }

    pub(super) fn publish(&mut self, paths: &ServicePaths) -> Result<(), ManageError> {
        let pending = paths.base.join(PENDING);
        move_into_empty(&self.staged, &pending)?;
        self.published = true;
        self.journal.apply(paths, &pending, true)
    }

    pub(super) fn rollback(&self, paths: &ServicePaths) -> Result<(), ManageError> {
        if self.published {
            let pending = paths.base.join(PENDING);
            if self.journal.initial_record() == RECORD {
                move_into_empty(&pending.join(RECORD), &pending.join(UNDO))?;
            }
            self.journal.apply(paths, &pending, false)?;
            self.journal.cleanup(&pending, UNDO)?;
        }
        Ok(())
    }

    pub(super) fn commit(&self, paths: &ServicePaths) -> Result<(), ManageError> {
        let pending = paths.base.join(PENDING);
        if self.journal.initial_record() == UNDO {
            move_into_empty(&pending.join(UNDO), &pending.join(RECORD))?;
        }
        if let Err(error) = self.journal.cleanup(&pending, RECORD) {
            // The files and running service already agree. Keep the record for
            // the next prepare rather than scheduling deletion of a reused path.
            tracing::warn!(%error, "application backup cleanup deferred");
        }
        Ok(())
    }
}

impl Journal {
    // Identical service images cannot tell a committed repair from a failed
    // one. Arm rollback before publication; only a durable commit flips it.
    fn initial_record(&self) -> &'static str {
        if self.service.before.as_ref() == Some(&self.service.after) {
            UNDO
        } else {
            RECORD
        }
    }

    fn write(&self, path: &Path) -> Result<(), ManageError> {
        let mut record = File::create_new(path).map_err(recovery_error)?;
        serde_json::to_writer(&mut record, self).map_err(recovery_error)?;
        record.sync_all().map_err(recovery_error)
    }

    fn apply(
        &self,
        paths: &ServicePaths,
        pending: &Path,
        forward: bool,
    ) -> Result<(), ManageError> {
        for (name, change) in FILES.into_iter().zip(&self.files) {
            let live = paths.base.join(name);
            let incoming = pending.join(name);
            let saved = pending.join(format!("{name}.previous"));
            let (source, displaced, want, was) = if forward {
                (
                    &incoming,
                    &saved,
                    Some(&change.after),
                    change.before.as_ref(),
                )
            } else {
                (
                    &saved,
                    &incoming,
                    change.before.as_ref(),
                    Some(&change.after),
                )
            };
            let current = digest(&live)?;
            if current.as_ref() == want {
                continue;
            }
            if current.is_some() && current.as_ref() != was {
                return Err(recovery_error("installed file changed"));
            }
            if current.is_none() && was.is_some() && digest(displaced)?.as_ref() != was {
                return Err(recovery_error("original file missing or changed"));
            }
            if want.is_some() && digest(source)?.as_ref() != want {
                return Err(recovery_error("replacement missing or changed"));
            }
            if current.is_some() {
                move_into_empty(&live, displaced)?;
            }
            if want.is_some() {
                move_into_empty(source, &live)?;
            }
        }
        Ok(())
    }

    fn cleanup(&self, pending: &Path, record: &str) -> Result<(), ManageError> {
        for (name, change) in FILES.into_iter().zip(&self.files) {
            for (path, expected) in [
                (pending.join(name), Some(&change.after)),
                (
                    pending.join(format!("{name}.previous")),
                    change.before.as_ref(),
                ),
            ] {
                if let Some(found) = digest(&path)? {
                    if Some(&found) != expected {
                        return Err(recovery_error("backup changed"));
                    }
                    delete_file_if_exists_with_retry(&path)?;
                }
            }
        }
        delete_file_if_exists_with_retry(&pending.join(record))?;
        remove_dir_if_empty_non_reparse(pending)
    }
}

/// Called under the native setup mutex after stopping the service and closing
/// our own GUI. A crash can leave either side of any individual rename live.
pub(super) fn recover(paths: &ServicePaths) -> Result<(), ManageError> {
    let pending = paths.base.join(PENDING);
    if !exists(&pending)? {
        return Ok(());
    }
    stage::ensure_existing_dir_not_reparse(&pending)?;
    let record = match (exists(&pending.join(RECORD))?, exists(&pending.join(UNDO))?) {
        (true, false) => RECORD,
        (false, true) => UNDO,
        (true, true) => return Err(recovery_error("conflicting records")),
        // The final directory removal may have been interrupted. Never claim
        // an occupied directory just because it has our reserved name.
        (false, false) => return fs::remove_dir(&pending).map_err(recovery_error),
    };
    let input = File::open(pending.join(record)).map_err(recovery_error)?;
    if input.metadata().map_err(recovery_error)?.len() > 4096 {
        return Err(recovery_error("oversized record"));
    }
    let journal: Journal =
        serde_json::from_reader(BufReader::new(input)).map_err(recovery_error)?;
    for change in journal.files.iter().chain([&journal.service]) {
        if !is_valid_sha256_hex(&change.after)
            || change
                .before
                .as_ref()
                .is_some_and(|hash| !is_valid_sha256_hex(hash))
        {
            return Err(recovery_error("invalid file identity"));
        }
    }
    let forward = match digest(&paths.exe)? {
        Some(hash) if record == RECORD && hash == journal.service.after => true,
        Some(hash) if Some(&hash) == journal.service.before.as_ref() => false,
        // Rollback may have removed the replacement but not yet restored
        // .previous. Only the original generation can justify undo here.
        // Keep the backup in its slot for SCM's owner/trust checks on retry.
        None if digest(&paths.backup)? == journal.service.before => false,
        _ => return Err(recovery_error("service image is not from this update")),
    };
    journal.apply(paths, &pending, forward)?;
    journal.cleanup(&pending, record)
}
