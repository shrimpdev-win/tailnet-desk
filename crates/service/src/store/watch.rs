//! Short-lived scope cache for the watchdog only. Every handshake still opens
//! and authenticates the settings independently of this cache.
use super::{HostStore, ServiceError, SettingsScope};
use std::time::{Duration, Instant};
use windows::{
    core::HSTRING,
    Win32::{
        Foundation::{HANDLE, WAIT_TIMEOUT},
        Storage::FileSystem::{
            FindCloseChangeNotification, FindFirstChangeNotificationW,
            FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION,
            FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
            FILE_NOTIFY_CHANGE_SECURITY, FILE_NOTIFY_CHANGE_SIZE,
        },
        System::Threading::WaitForSingleObject,
    },
};

struct Change(HANDLE);

// SAFETY: This uniquely owned kernel notification has no thread affinity.
// The worker serializes access and destruction with one mutex.
unsafe impl Send for Change {}

impl Change {
    fn arm(store: &HostStore) -> Option<Self> {
        let _dir = store.pin_dir().ok()?;
        let path = HSTRING::from(store.dir().as_os_str());
        // SAFETY: The directory path is valid for this call. Watch its entries
        // because save_config replaces the file atomically from another process.
        unsafe {
            FindFirstChangeNotificationW(
                &path,
                false,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_CREATION
                    | FILE_NOTIFY_CHANGE_ATTRIBUTES
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_SECURITY,
            )
            .ok()
            .map(Self)
        }
    }

    fn unchanged(&self) -> bool {
        // SAFETY: The handle remains owned during the nonblocking wait.
        unsafe { WaitForSingleObject(self.0, 0) == WAIT_TIMEOUT }
    }
}

impl Drop for Change {
    fn drop(&mut self) {
        // SAFETY: A notification must be released with its matching close API.
        unsafe {
            let _ = FindCloseChangeNotification(self.0);
        }
    }
}

#[derive(Default)]
pub(crate) struct ConfigWatch(Option<(Change, Instant, SettingsScope, bool)>);

impl ConfigWatch {
    pub(crate) fn invalidate(&mut self) {
        self.0 = None;
    }

    /// `Ok(None)` means that hosting is off. A read error says nothing about it.
    pub(crate) fn enabled_config(
        &mut self,
        store: &HostStore,
    ) -> Result<Option<(SettingsScope, bool)>, ServiceError> {
        // Also bound the cache lifetime in case a filesystem delays notifications.
        if let Some((change, since, scope, pre_login)) = &self.0 {
            if since.elapsed() < Duration::from_secs(5) && change.unchanged() {
                return Ok(Some((*scope, *pre_login)));
            }
        }
        self.invalidate();
        // Arm before reading so a concurrent replacement cannot become a cache
        // hit. Unsupported notifications fall back to fresh verification.
        let change = Change::arm(store);
        let Some((scope, config)) = store.scoped_config()?.filter(|(_, c)| c.enabled) else {
            return Ok(None);
        };
        let pre_login = config.pre_login_access_enabled;
        if let Some(change) = change {
            self.0 = Some((change, Instant::now(), scope, pre_login));
        }
        Ok(Some((scope, pre_login)))
    }

    #[cfg(test)]
    pub(crate) fn enabled_scope(&mut self, store: &HostStore) -> Option<SettingsScope> {
        self.enabled_config(store).ok()?.map(|(scope, _)| scope)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{HostConfig, CONFIG_FILE};
    use std::fs;

    #[test]
    fn watchdog_caches_only_verified_unchanged_settings() {
        let dir = std::env::temp_dir().join(format!("tnd-watch-{:016x}", rand::random::<u64>()));
        let store = HostStore::for_dir(dir.clone(), false);
        let config = HostConfig {
            enabled: true,
            ..Default::default()
        };
        store.save_config(&config).unwrap();
        let mut watch = ConfigWatch::default();
        assert!(watch.enabled_scope(&store) == Some(SettingsScope::LocalUser));
        let since = watch.0.as_ref().unwrap().1;
        for _ in 0..8 {
            assert!(watch.enabled_scope(&store) == Some(SettingsScope::LocalUser));
            assert_eq!(watch.0.as_ref().unwrap().1, since);
        }
        store.save_config(&HostConfig::default()).unwrap();
        assert!(watch.enabled_scope(&store).is_none());
        store.save_config(&config).unwrap();
        assert!(watch.enabled_scope(&store).is_some());
        let path = dir.join(CONFIG_FILE);
        let mut bytes = fs::read(&path).unwrap();
        bytes[0] ^= 1;
        fs::write(&path, bytes).unwrap();
        assert!(watch.enabled_scope(&store).is_none());
        assert!(watch.0.is_none());
        let _ = fs::remove_dir_all(dir);
    }
}
