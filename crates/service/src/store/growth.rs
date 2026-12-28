//! One interrupted monitor addition, shared by successive SYSTEM workers.
use super::{
    io_error, reject_reparse_point, retry_read, Digest, HostConfig, HostStore, ServiceError,
    SettingsScope, Sha256, BUSY_RETRY, BUSY_TRIES, CONFIG_FILE, STORED_FILE_IN_USE,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::time::Duration;

pub(super) const FILE: &str = "pending-growth.bin";
pub(super) const REVOKED: &str = "pending-growth.revoked";
const LOCK: &str = "pending-growth.lock";
const MAX_CIPHER_BYTES: usize = 64 * 1024;
// Startup retries reads five times before cancelling. A single writer may need
// the store's full 300 ms retry window to finish replacing a busy file.
const READ_LOCK_WAIT: Duration = Duration::from_millis(40);
const WRITE_LOCK_WAIT: Duration = Duration::from_millis(350);

#[derive(Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record<T> {
    pub(crate) owner: SettingsScope,
    pub(crate) host: SettingsScope,
    pub(crate) created: u64,
    pub(crate) note: T,
}

pub(crate) struct Policy {
    pub(crate) host: SettingsScope,
    pub(crate) config: HostConfig,
    pub(crate) revision: [u8; 32],
}

impl HostStore {
    fn require_growth_store(&self) -> Result<(), ServiceError> {
        if !self.is_system_store() {
            return Err(ServiceError::AccessDenied(
                "monitor recovery requires the system store".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn growth_policy(&self) -> Result<Option<Policy>, ServiceError> {
        self.require_growth_store()?;
        if self.device_reset_pending()? {
            return Ok(None);
        }
        let policy = retry_read(|| {
            let Some(bytes) = self.read_file(CONFIG_FILE)? else {
                return Ok(None);
            };
            // Recovery must not trigger decode_settings' legacy plaintext migration.
            if bytes.trim_ascii_start().starts_with(b"{") {
                return Ok(None);
            }
            // Bind the authenticated settings to this exact save, even after an off/on cycle.
            let revision = Sha256::digest(&bytes).into();
            let Some((host, config)) = self.decode_settings(CONFIG_FILE, Some(bytes), |_| {})?
            else {
                return Ok(None);
            };
            Ok(Some(Policy {
                host,
                config,
                revision,
            }))
        })?;
        // A reset can start while DPAPI is busy retrying the read.
        if policy.is_some() && self.device_reset_pending()? {
            return Ok(None);
        }
        Ok(policy)
    }

    pub(crate) fn save_growth<T: Serialize>(&self, value: &Record<T>) -> Result<(), ServiceError> {
        self.require_growth_store()?;
        let _lock = self.lock_record_within(LOCK, WRITE_LOCK_WAIT)?;
        if self.growth_exists(REVOKED)? {
            // Never expose the old proof, even if the next save is interrupted.
            self.remove_growth_file(FILE)?;
            self.remove_growth_file(REVOKED)?;
        }
        self.save_protected(FILE, value, MAX_CIPHER_BYTES)
    }

    // A normal start or monitor change must not create a recovery lock file.
    fn growth_exists(&self, name: &str) -> Result<bool, ServiceError> {
        let _dir = self.pin_dir()?;
        let path = self.dir.join(name);
        reject_reparse_point(&path)?;
        path.try_exists().map_err(io_error)
    }

    pub(crate) fn load_growth<T: DeserializeOwned>(
        &self,
    ) -> Result<Option<Record<T>>, ServiceError> {
        self.require_growth_store()?;
        if !self.growth_exists(FILE)? {
            return Ok(None);
        }
        let _lock = self.lock_record_within(LOCK, READ_LOCK_WAIT)?;
        self.load_locked_growth()
    }

    fn load_locked_growth<T: DeserializeOwned>(&self) -> Result<Option<Record<T>>, ServiceError> {
        if self.growth_exists(REVOKED)? {
            return Ok(None);
        }
        self.load_protected(FILE, MAX_CIPHER_BYTES)
    }

    /// A worker may have claimed or superseded the addition while it was being observed.
    fn update_current_growth<T: DeserializeOwned>(
        &self,
        matches: impl FnOnce(&Record<T>) -> bool,
        update: impl FnOnce() -> Result<(), ServiceError>,
    ) -> Result<bool, ServiceError> {
        self.require_growth_store()?;
        if !self.growth_exists(FILE)? {
            return Ok(false);
        }
        let _lock = self.lock_record_within(LOCK, WRITE_LOCK_WAIT)?;
        if !self.load_locked_growth()?.as_ref().is_some_and(matches) {
            return Ok(false);
        }
        update()?;
        Ok(true)
    }

    pub(crate) fn retire_growth<T: DeserializeOwned>(
        &self,
        matches: impl FnOnce(&Record<T>) -> bool,
    ) -> Result<bool, ServiceError> {
        self.update_current_growth(matches, || self.revoke_locked_growth())
    }

    pub(crate) fn claim_growth<T: DeserializeOwned + PartialEq>(
        &self,
        expected: &Record<T>,
    ) -> Result<bool, ServiceError> {
        self.retire_growth::<T>(|current| current == expected)
    }

    pub(crate) fn replace_growth<T: Serialize + DeserializeOwned + PartialEq>(
        &self,
        expected: &Record<T>,
        replacement: &Record<T>,
    ) -> Result<bool, ServiceError> {
        if replacement.owner != expected.owner
            || replacement.host != expected.host
            || replacement.created != expected.created
        {
            return Ok(false);
        }
        self.update_current_growth::<T>(
            |current| current == expected,
            || self.save_protected(FILE, replacement, MAX_CIPHER_BYTES),
        )
    }

    // Keep LOCK throughout the bounded wait: a retry must never delete a newer addition.
    fn remove_growth_file(&self, name: &str) -> Result<(), ServiceError> {
        for _ in 1..BUSY_TRIES {
            match self.remove_verified(name) {
                Err(ServiceError::NotNow(reason)) if reason == STORED_FILE_IN_USE => {
                    #[cfg(test)]
                    super::refused::report();
                    std::thread::sleep(BUSY_RETRY);
                }
                result => return result,
            }
        }
        self.remove_verified(name)
    }

    // A later worker must not accept the old ciphertext once the handle closes.
    fn mark_growth_revoked(&self) -> Result<(), ServiceError> {
        if !self.growth_exists(REVOKED)? {
            self.write_atomic(REVOKED, b"1")?;
        }
        Ok(())
    }

    fn revoke_locked_growth(&self) -> Result<(), ServiceError> {
        if let Err(err) = self.remove_growth_file(FILE) {
            self.mark_growth_revoked()?;
            return Err(err);
        }
        Ok(())
    }

    pub(crate) fn discard_growth(&self) -> Result<(), ServiceError> {
        self.require_growth_store()?;
        // A failed presence check is not proof that there is nothing to revoke.
        if matches!(self.growth_exists(FILE), Ok(false)) && !self.growth_exists(REVOKED)? {
            return Ok(());
        }
        let _lock = match self.lock_record_within(LOCK, WRITE_LOCK_WAIT) {
            Ok(lock) => lock,
            Err(err) => {
                // Only unconditional cancellation owns the generation even without LOCK.
                // Fence it without touching the record or the unavailable lock file.
                self.mark_growth_revoked()?;
                return Err(err);
            }
        };
        self.revoke_locked_growth()?;
        if self.growth_exists(REVOKED)? {
            self.remove_growth_file(REVOKED)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::simulated::Service;
    use std::{fs, os::windows::fs::OpenOptionsExt, sync::Barrier, thread};

    fn store() -> HostStore {
        let dir = std::env::temp_dir().join(format!("tnd-growth-{:032x}", rand::random::<u128>()));
        HostStore::for_dir(dir, false)
    }

    fn record<T>(note: T) -> Record<T> {
        Record {
            owner: SettingsScope::Console([1; 32]),
            host: SettingsScope::Admin,
            created: 100,
            note,
        }
    }

    #[test]
    fn growth_policy_changes_on_reenable_resave_and_scope_switch() {
        let _service = Service::start(None);
        let host = store();
        assert!(host.growth_policy().unwrap().is_none());
        let save = |scope, enabled| {
            let config = HostConfig {
                enabled,
                ..Default::default()
            };
            host.save_config_in_scope(scope, &config).unwrap();
            let policy = host.growth_policy().unwrap().unwrap();
            assert!(policy.host == scope && policy.config == config);
            policy.revision
        };
        let owner = SettingsScope::Console([1; 32]);
        let first = save(owner, true);
        assert!(host.growth_policy().unwrap().unwrap().revision == first);
        let off = save(owner, false);
        let on = save(owner, true);
        assert!(first != off && off != on && first != on);
        let resaved = save(owner, true);
        assert!(resaved != on);
        let admin = save(SettingsScope::Admin, true);
        assert!(admin != resaved && save(owner, true) != resaved);
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn growth_never_authenticates_an_oversized_host_configuration() {
        let _service = Service::start(None);
        let host = store();
        host.ensure_dir().unwrap();
        let path = host.dir().join(CONFIG_FILE);
        let mut bytes = br#"{"enabled":true}"#.to_vec();
        bytes.resize(super::super::MAX_HOST_RECORD_BYTES as usize + 1, b' ');
        fs::write(&path, &bytes).unwrap();
        assert!(host.growth_policy().is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn device_reset_blocks_growth_even_with_an_enabled_saved_host() {
        let _service = Service::start(None);
        let host = store();
        let config = HostConfig {
            enabled: true,
            ..Default::default()
        };
        host.save_config_in_scope(SettingsScope::Admin, &config)
            .unwrap();
        assert!(host.growth_policy().unwrap().is_some());
        crate::store::refused::looking_after(Some(0));
        assert!(host.growth_policy().is_err());
        let writer = host.clone();
        crate::store::refused::decrypting(1, crate::store::ERROR_NOT_ENOUGH_MEMORY.0);
        crate::store::refused::then(move || {
            writer
                .write_atomic(crate::store::remember::RETIRED, b"1")
                .unwrap();
        });
        assert!(host.growth_policy().unwrap().is_none());
        assert!(host.device_reset_pending().unwrap());
        assert!(host.growth_policy().unwrap().is_none());
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn retry_authenticates_and_stamps_the_same_replacement() {
        use crate::store::{refused, ERROR_NOT_ENOUGH_MEMORY};

        let _service = Service::start(None);
        let host = store();
        host.save_config_in_scope(SettingsScope::Admin, &HostConfig::default())
            .unwrap();
        let writer = host.clone();
        let owner = SettingsScope::Console([2; 32]);
        refused::decrypting(1, ERROR_NOT_ENOUGH_MEMORY.0);
        refused::then(move || {
            let enabled = HostConfig {
                enabled: true,
                ..Default::default()
            };
            writer.save_config_in_scope(owner, &enabled).unwrap();
        });
        let policy = host.growth_policy().unwrap().unwrap();
        assert!(policy.host == owner && policy.config.enabled);
        let saved = fs::read(host.dir().join(CONFIG_FILE)).unwrap();
        let expected: [u8; 32] = Sha256::digest(saved).into();
        assert!(policy.revision == expected);
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn growth_policy_never_stamps_local_unbound_or_plaintext_settings() {
        let host = store();
        let config = HostConfig {
            enabled: true,
            ..Default::default()
        };
        host.save_config_in_scope(SettingsScope::Admin, &config)
            .unwrap();
        assert!(host.growth_policy().is_err());
        let _service = Service::start(None);
        for scope in [SettingsScope::LocalUser, SettingsScope::Unbound] {
            host.save_config_in_scope(scope, &config).unwrap();
            assert!(host.growth_policy().unwrap().is_none());
        }
        let path = host.dir().join(CONFIG_FILE);
        let legacy = b" \n{\"enabled\":true}";
        fs::write(&path, legacy).unwrap();
        assert!(host.growth_policy().unwrap().is_none());
        assert_eq!(fs::read(path).unwrap(), legacy);
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn swapping_protected_config_and_growth_cannot_authorize_recovery() {
        let _service = Service::start(None);
        let host = store();
        let config = HostConfig {
            enabled: true,
            ..Default::default()
        };
        host.save_config_in_scope(SettingsScope::Admin, &config)
            .unwrap();
        let pending = record(7_u32);
        host.save_growth(&pending).unwrap();
        let settings = host.dir().join(CONFIG_FILE);
        let growth = host.dir().join(FILE);
        let ciphertext = fs::read(&settings).unwrap();
        fs::copy(&growth, &settings).unwrap();
        fs::write(&growth, ciphertext).unwrap();
        assert!(host.growth_policy().is_err());
        assert!(host.load_growth::<u32>().is_err());
        assert!(host.claim_growth(&pending).is_err());
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn local_store_cannot_access_growth_and_empty_reads_create_no_lock() {
        let host = store();
        let pending = record(1_u32);
        {
            let _service = Service::start(None);
            assert!(host.load_growth::<u32>().unwrap().is_none());
            assert!(!host.claim_growth(&pending).unwrap());
            host.discard_growth().unwrap();
            assert!(!host.dir().join(LOCK).exists());
            assert!(!host.dir().join(REVOKED).exists());
            host.save_growth(&pending).unwrap();
        }
        assert!(host.load_growth::<u32>().is_err());
        assert!(host.save_growth(&record(2_u32)).is_err());
        assert!(host.replace_growth(&pending, &record(2)).is_err());
        assert!(host.claim_growth(&pending).is_err());
        assert!(host.discard_growth().is_err());
        let _service = Service::start(None);
        assert!(host.claim_growth(&pending).unwrap());
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn damaged_plaintext_and_wrong_purpose_growth_cannot_be_claimed() {
        let _service = Service::start(None);
        let host = store();
        let pending = record(7_u32);
        host.save_growth(&pending).unwrap();
        let path = host.dir().join(FILE);
        let mut damaged = fs::read(&path).unwrap();
        damaged.truncate(damaged.len() / 2);
        host.save_protected("another.bin", &pending, MAX_CIPHER_BYTES)
            .unwrap();
        for bad in [
            damaged,
            serde_json::to_vec(&pending).unwrap(),
            fs::read(host.dir().join("another.bin")).unwrap(),
        ] {
            fs::write(&path, &bad).unwrap();
            assert!(host.load_growth::<u32>().is_err());
            assert!(host.claim_growth(&pending).is_err());
            assert!(host.replace_growth(&pending, &record(8)).is_err());
            assert_eq!(fs::read(&path).unwrap(), bad);
        }
        host.discard_growth().unwrap();
        assert!(!path.exists());
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn oversized_growth_neither_replaces_a_record_nor_loads_as_valid() {
        let _service = Service::start(None);
        let host = store();
        let pending = record(String::from("small"));
        let large = record("x".repeat(MAX_CIPHER_BYTES));
        host.save_growth(&pending).unwrap();
        assert!(host.save_growth(&large).is_err());
        assert!(host.replace_growth(&pending, &large).is_err());
        assert!(host.load_growth::<String>().unwrap() == Some(pending));
        // A valid protected record if the reader were to ignore its size limit.
        host.save_protected(FILE, &large, 2 * MAX_CIPHER_BYTES)
            .unwrap();
        assert!(host.load_growth::<String>().is_err());
        assert!(host.claim_growth(&large).is_err());
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn retirement_rechecks_the_turn_after_promotion_without_consuming_a_successor() {
        let _service = Service::start(None);
        let host = store();
        let issued = record((1_u32, false));
        let confirmed = record((1, true));
        let same_turn = |current: &Record<(u32, bool)>| current.note.0 == issued.note.0;
        host.save_growth(&issued).unwrap();
        assert!(host.replace_growth(&issued, &confirmed).unwrap());
        assert!(!host.claim_growth(&issued).unwrap());
        assert!(host.retire_growth(same_turn).unwrap());
        assert!(!host.retire_growth(same_turn).unwrap());
        let successor = record((2_u32, false));
        host.save_growth(&successor).unwrap();
        assert!(!host.retire_growth(same_turn).unwrap());
        assert!(host.claim_growth(&successor).unwrap());
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn a_briefly_held_proof_is_removed_without_a_revocation_mark() {
        let _service = Service::start(None);
        let host = store();
        let pending = record(1_u32);
        host.save_growth(&pending).unwrap();
        let held = fs::File::open(host.dir().join(FILE)).unwrap();
        crate::store::refused::then(move || drop(held));
        assert!(host.claim_growth(&pending).unwrap());
        assert!(!host.dir().join(REVOKED).exists());
        assert!(!host.dir().join(FILE).exists());
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn failed_discard_blocks_recovery_across_restart_until_only_new_proof_remains() {
        let _service = Service::start(None);
        let host = store();
        let issued = record(1_u32);
        let confirmed = record(2);
        let next = record(3_u32);
        host.save_growth(&issued).unwrap();
        let path = host.dir().join(FILE);
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert!(host.discard_growth().is_err());
        assert!(host.save_growth(&next).is_err());
        drop(held);
        let restarted = HostStore::for_dir(host.dir().to_owned(), false);
        assert!(path.exists());
        assert!(restarted.load_growth::<u32>().unwrap().is_none());
        assert!(!restarted.claim_growth(&issued).unwrap());
        assert!(!restarted.replace_growth(&issued, &confirmed).unwrap());
        assert!(!restarted.retire_growth::<u32>(|_| true).unwrap());
        restarted.save_growth(&next).unwrap();
        assert!(!host.dir().join(REVOKED).exists());
        assert!(!host.claim_growth(&issued).unwrap());
        assert!(host.claim_growth(&next).unwrap());
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn startup_retries_and_revokes_before_a_stalled_worker_releases_its_lock() {
        let _service = Service::start(None);
        let host = store();
        let issued = record(1_u32);
        host.save_growth(&issued).unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(host.dir().join(LOCK))
            .unwrap();
        held.lock().unwrap();

        let (finished, wait) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                let _worker = Service::start(None);
                let reader = HostStore::for_dir(host.dir().to_owned(), false);
                // Same read retries and unconditional cancellation as worker startup.
                let pending = retry_read(|| reader.load_growth::<u32>());
                assert!(pending.is_err_and(|err| err.is_not_now()));
                assert!(reader.discard_growth().is_err_and(|err| err.is_not_now()));
                finished.send(()).unwrap();
            });
            // Allow scheduling slack but not even one ordinary five-second lock wait.
            let result = wait.recv_timeout(Duration::from_secs(2));
            drop(held);
            result.expect("startup waited for the previous worker's lock");
        });

        let restarted = HostStore::for_dir(host.dir().to_owned(), false);
        assert!(restarted.load_growth::<u32>().unwrap().is_none());
        assert!(!restarted.claim_growth(&issued).unwrap());
        restarted.discard_growth().unwrap();
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn only_unconditional_discard_revokes_when_the_lock_file_is_held() {
        let _service = Service::start(None);
        let host = store();
        let issued = record(1_u32);
        let confirmed = record(2);
        host.save_growth(&issued).unwrap();
        let path = host.dir().join(FILE);
        let original = fs::read(&path).unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(host.dir().join(LOCK))
            .unwrap();
        assert!(host.claim_growth(&issued).is_err());
        assert!(host.replace_growth(&issued, &confirmed).is_err());
        assert!(!host.dir().join(REVOKED).exists());
        assert!(host.discard_growth().is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        drop(held);

        let restarted = HostStore::for_dir(host.dir().to_owned(), false);
        assert!(restarted.load_growth::<u32>().unwrap().is_none());
        assert!(!restarted.claim_growth(&issued).unwrap());
        assert!(!restarted.replace_growth(&issued, &confirmed).unwrap());
        restarted.discard_growth().unwrap();
        assert!(!path.exists());
        assert!(!host.dir().join(REVOKED).exists());
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn revocation_never_writes_through_a_linked_proof_or_lock() {
        let _service = Service::start(None);
        let host = store();
        let issued = record(1_u32);
        host.save_growth(&issued).unwrap();
        let other = host.dir().join("other.bin");
        let path = host.dir().join(FILE);
        let lock = host.dir().join(LOCK);
        fs::hard_link(&path, &other).unwrap();
        let original = fs::read(&other).unwrap();
        assert!(host.discard_growth().is_err());
        assert_eq!(fs::read(&other).unwrap(), original);
        fs::remove_file(&path).unwrap();
        fs::remove_file(&lock).unwrap();
        fs::hard_link(&other, &lock).unwrap();
        assert!(host.save_growth(&issued).is_err());
        assert!(host.discard_growth().is_err());
        assert_eq!(fs::read(&other).unwrap(), original);
        assert!(!path.exists());
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn failed_exact_claim_stays_revoked_until_discard_finishes() {
        let _service = Service::start(None);
        let host = store();
        let pending = record(1_u32);
        host.save_growth(&pending).unwrap();
        // Allow the exact comparison, but not removal.
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(crate::store::FILE_SHARE_READ.0)
            .open(host.dir().join(FILE))
            .unwrap();
        assert!(!host.claim_growth(&record(2_u32)).unwrap());
        assert!(host.claim_growth(&pending).is_err());
        drop(held);
        let restarted = HostStore::for_dir(host.dir().to_owned(), false);
        assert!(restarted.load_growth::<u32>().unwrap().is_none());
        assert!(!restarted.claim_growth(&pending).unwrap());
        restarted.discard_growth().unwrap();
        assert!(!host.dir().join(FILE).exists());
        assert!(!host.dir().join(REVOKED).exists());
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn observer_cannot_rebind_refresh_or_overwrite_a_superseding_addition() {
        let _service = Service::start(None);
        let host = store();
        let issued = record(1_u32);
        let observed = record(2);
        host.save_growth(&issued).unwrap();
        for changed in [
            Record {
                owner: SettingsScope::Console([2; 32]),
                ..record(2)
            },
            Record {
                host: issued.owner,
                ..record(2)
            },
            Record {
                created: issued.created + 1,
                ..record(2)
            },
        ] {
            assert!(!host.replace_growth(&issued, &changed).unwrap());
        }
        assert!(host.replace_growth(&issued, &observed).unwrap());
        assert!(!host.replace_growth(&issued, &record(3)).unwrap());
        assert!(!host.claim_growth(&issued).unwrap());
        assert!(host.claim_growth(&observed).unwrap());

        let newer = Record {
            created: issued.created + 1,
            ..record(1_u32)
        };
        host.save_growth(&newer).unwrap();
        assert!(!host.replace_growth(&issued, &observed).unwrap());
        assert!(host.claim_growth(&newer).unwrap());
        assert!(!host.replace_growth(&issued, &observed).unwrap());
        assert!(host.load_growth::<u32>().unwrap().is_none());
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn observer_and_claimant_cannot_both_consume_the_same_addition() {
        let _service = Service::start(None);
        let host = store();
        let issued = record(1_u32);
        let observed = record(2);
        host.save_growth(&issued).unwrap();
        let barrier = Barrier::new(2);
        thread::scope(|scope| {
            let claimant = scope.spawn(|| {
                let _worker = Service::start(None);
                let reader = HostStore::for_dir(host.dir().to_owned(), false);
                barrier.wait();
                reader.claim_growth(&issued).unwrap()
            });
            barrier.wait();
            let replaced = host.replace_growth(&issued, &observed).unwrap();
            assert_ne!(replaced, claimant.join().unwrap());
            assert_eq!(host.claim_growth(&observed).unwrap(), replaced);
        });
        assert!(host.load_growth::<u32>().unwrap().is_none());
        fs::remove_dir_all(host.dir()).unwrap();
    }

    #[test]
    fn a_replacement_survives_stale_claims_and_only_one_worker_can_claim_it() {
        let _service = Service::start(None);
        let host = store();
        host.save_growth(&record(3_u32)).unwrap();
        let old = host.load_growth::<u32>().unwrap().unwrap();
        let new = Record {
            created: old.created + 1,
            ..record(3_u32)
        };
        host.save_growth(&new).unwrap();
        assert!(!host.claim_growth(&old).unwrap());
        let barrier = Barrier::new(2);
        thread::scope(|scope| {
            let claim = || {
                let _worker = Service::start(None);
                let reader = HostStore::for_dir(host.dir().to_owned(), false);
                barrier.wait();
                reader.claim_growth(&new).unwrap()
            };
            let other = scope.spawn(claim);
            assert_ne!(claim(), other.join().unwrap());
        });
        assert!(host.load_growth::<u32>().unwrap().is_none());
        assert!(!host.claim_growth(&new).unwrap());
        fs::remove_dir_all(host.dir()).unwrap();
    }
}
