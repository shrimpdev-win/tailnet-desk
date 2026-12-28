//! Shared by the user host and the SYSTEM worker. Their stores and DPAPI
//! principals are distinct. Only the viewer ever persists the random secret.
use super::{
    dpapi_protect, dpapi_unprotect, io_error, reject_reparse_point, verify_handle_not_reparse,
    HostStore, OpenOptions, OpenOptionsExt, RecordBytes, ServiceError,
    FILE_FLAG_OPEN_REPARSE_POINT,
};
use crate::host_worker::constant_time_eq;
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    os::windows::fs::MetadataExt,
    sync::{atomic::Ordering, Arc, OnceLock},
};
use tailnet_desk_protocol::{
    ApprovalDecision, AuthMode, AuthStatus, DesktopKind, DeviceAccess, EffectiveInboundPolicy,
    HostSettingsScope, RememberedDevice, DEVICE_GRANT_TTL_SECS,
};
use tailnet_desk_tailnet::VerifiedPeer;
use zeroize::Zeroizing;

pub(super) const FILE: &str = "remembered-host.bin";
const LOCK: &str = "remembered-host.lock";
pub(super) const RETIRED: &str = "remembered-host.revoked";
const MAX_DEVICES: usize = 32;
const MAX_CIPHER_BYTES: u64 = 256 * 1024;
const WINDOWS_SIGN_IN_SECS: u64 = 15 * 60;

fn unavailable() -> ServiceError {
    ServiceError::AccessDenied("Device access unavailable".into())
}

/// Adds to a failed change that it also cost the remembered devices.
pub(crate) fn devices_lost(message: &str) -> String {
    format!("{message}. Remembered devices must sign in again")
}

fn random_id() -> Result<String, ServiceError> {
    let mut bytes = [0; 16];
    OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| unavailable())?;
    Ok(format!("{:032x}", u128::from_le_bytes(bytes)))
}

pub fn device_digest(secret: &str) -> [u8; 32] {
    Sha256::new()
        .chain_update(b"TailnetDesk remember device v1\0")
        .chain_update(secret.as_bytes())
        .finalize()
        .into()
}

// GUI storage is already private to its DPAPI principal. SYSTEM storage is
// shared, so a grant also needs a stable, account-specific console binding.
// Old records without this field can only match a user-scoped GUI store.
#[derive(Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Account {
    #[default]
    LocalUser,
    Console([u8; 32]),
}

impl Account {
    // A previous worker may still be shutting down when the active console
    // changes. Never bind that worker's desktop to the next console user.
    fn for_active_worker(
        worker: u32,
        active: impl Fn() -> u32,
        lookup: impl FnOnce() -> Option<Self>,
    ) -> Option<Self> {
        if worker == 0 || worker == u32::MAX || active() != worker {
            return None;
        }
        let account = lookup()?;
        (active() == worker).then_some(account)
    }

    fn console(sid: &str) -> Option<Self> {
        console_hash(sid).map(Self::Console)
    }
}

pub(super) fn console_hash(sid: &str) -> Option<[u8; 32]> {
    crate::validate_sid(sid).ok()?;
    Some(
        Sha256::new()
            .chain_update(b"TailnetDesk remember console account v1\0")
            .chain_update(sid.as_bytes())
            .finalize()
            .into(),
    )
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Binding {
    #[serde(default)]
    account: Account,
    network: String,
    host_id: String,
    fingerprint: String,
    viewer_id: String,
}

#[derive(Serialize, Deserialize)]
struct Grant {
    binding: Binding,
    summary: RememberedDevice,
    granted_at: u64,
    digest: [u8; 32],
}

impl Grant {
    fn valid_at(&self, now: u64) -> bool {
        self.granted_at <= now
            && now < self.summary.expires_at_unix
            && self.granted_at.checked_add(DEVICE_GRANT_TTL_SECS)
                == Some(self.summary.expires_at_unix)
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Book {
    enabled: bool,
    generation: String,
    grants: Vec<Grant>,
}

impl Book {
    fn find(&self, binding: &Binding, view_only: bool, now: u64) -> Option<&Grant> {
        if !self.enabled {
            return None;
        }
        self.grants.iter().find(|g| {
            &g.binding == binding && (!g.summary.view_only || view_only) && g.valid_at(now)
        })
    }
}

/// Keep the lock until the PIN change or explicit host shutdown has finished.
/// This prevents a worker from enrolling an old authentication during the change.
#[must_use]
pub struct DeviceChangeGuard {
    _lock: super::FileLock,
}

/// The grants that `take_device_grants` removed, if they may come back.
pub(crate) struct TakenGrants(Option<Book>);

// This is the exact display DTO. Authentication, revocation and enrollment
// always read the protected book and resolve the current account themselves.
pub(super) struct DeviceList {
    stamp: ListStamp,
    sampled: u64,
    refresh_at: u64,
    display: DeviceAccess,
    reauthorize: bool,
    claim_scope: HostSettingsScope,
}

impl std::fmt::Debug for DeviceList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeviceList")
    }
}

#[derive(PartialEq, Eq)]
struct ListStamp {
    file: Option<(u64, u64, u64)>,
    peer_policy_file: Option<(u64, u64, u64)>,
    console: u32,
    epoch: u64,
    #[cfg(test)]
    simulated: tests::Console,
}

impl HostStore {
    fn device_account(&self) -> Option<Account> {
        #[cfg(test)]
        if let tests::Console::Service(sid) = tests::CONSOLE.get() {
            return Account::console(sid?);
        }
        if self.apply_system_dacl {
            let sid = Zeroizing::new(crate::caller::active_user_sid()?);
            Account::console(&sid)
        } else {
            Some(Account::LocalUser)
        }
    }

    // Management runs in session zero. Only authentication and recovery
    // need a worker in the same interactive session as the console user.
    fn worker_account(&self) -> Option<Account> {
        if !self.apply_system_dacl {
            return self.device_account();
        }
        Account::for_active_worker(
            crate::desktop::current_session()?,
            crate::desktop::query_active_console_session_id,
            || self.device_account(),
        )
    }

    fn lock_devices(&self) -> Result<DeviceChangeGuard, ServiceError> {
        let _dir = self.pin_dir()?;
        let path = self.dir.join(LOCK);
        reject_reparse_point(&path)?;
        let file = OpenOptions::new()
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .map_err(io_error)?;
        verify_handle_not_reparse(&file)?;
        if self.apply_system_dacl {
            super::verify_owner(&file)?;
        }
        // Never block an authentication or the service control thread on a
        // lock held by another process. A busy store cannot bypass approval.
        let busy = || ServiceError::NotNow("the device list is in use".into());
        let lock = super::FileLock::try_new(file).ok_or_else(busy)?;
        Ok(DeviceChangeGuard { _lock: lock })
    }

    /// For a sign-in, which happens once: another change holds the list only for
    /// a moment, and without it a remembered device would be refused.
    fn wait_for_devices(&self) -> Result<DeviceChangeGuard, ServiceError> {
        const TRIES: u32 = 10;
        for _ in 1..TRIES {
            if let Ok(guard) = self.lock_devices() {
                return Ok(guard);
            }
            #[cfg(test)]
            super::refused::report();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        self.lock_devices()
    }
    pub fn device_reset_pending(&self) -> Result<bool, ServiceError> {
        let _dir = self.pin_dir()?;
        let flag = self.dir.join(RETIRED);
        reject_reparse_point(&flag)?;
        #[cfg(test)]
        if super::refused::to_look() {
            return Err(ServiceError::NotNow("injected".into()));
        }
        flag.try_exists().map_err(io_error)
    }

    /// Whether the list is not damaged and no reset is left to be finished.
    pub(super) fn devices_are_settled(&self) -> Result<bool, ServiceError> {
        match self.device_book() {
            Err(err) if err.is_not_now() => Err(err),
            book => Ok(book.is_ok()),
        }
    }

    fn device_book(&self) -> Result<Book, ServiceError> {
        if self.device_reset_pending()? {
            return Err(unavailable());
        }
        self.read_device_book()
    }

    fn read_device_book(&self) -> Result<Book, ServiceError> {
        match self.read_record(FILE, MAX_CIPHER_BYTES)? {
            Some(record) => Self::parse_device_book(record),
            None => Ok(Book::default()),
        }
    }

    fn parse_device_book(record: RecordBytes) -> Result<Book, ServiceError> {
        let RecordBytes::Complete(mut cipher) = record else {
            return Err(unavailable());
        };
        let data = dpapi_unprotect(&mut cipher)?;
        let book: Book = serde_json::from_slice(&data).map_err(|_| unavailable())?;
        if book.grants.len() > MAX_DEVICES || book.generation.len() != 32 {
            return Err(unavailable());
        }
        Ok(book)
    }

    fn save_device_book(&self, book: &Book) -> Result<(), ServiceError> {
        let mut data = Zeroizing::new(serde_json::to_vec(book).map_err(|_| unavailable())?);
        self.write_atomic(FILE, &dpapi_protect(&mut data)?)?;
        self.device_list
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        Ok(())
    }

    fn list_stamp(&self) -> Result<ListStamp, ServiceError> {
        if self.device_reset_pending()? {
            return Err(unavailable());
        }
        let file = match std::fs::symlink_metadata(self.dir.join(FILE)) {
            Ok(m)
                if m.is_file()
                    && m.file_attributes() & super::FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 =>
            {
                Some((m.creation_time(), m.last_write_time(), m.len()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(io_error(e)),
            Ok(_) => return Err(unavailable()),
        };
        let peer_policy_file = self.peer_policy_stamp()?;
        Ok(ListStamp {
            file,
            peer_policy_file,
            console: crate::desktop::query_active_console_session_id(),
            epoch: crate::helper::EPOCH.load(Ordering::Acquire),
            #[cfg(test)]
            simulated: tests::CONSOLE.get(),
        })
    }

    pub fn device_access(&self, now: u64) -> Result<DeviceAccess, ServiceError> {
        self.device_access_with_notice(now)
            .map(|(display, _, _)| display)
    }

    pub(crate) fn device_access_with_notice(
        &self,
        now: u64,
    ) -> Result<(DeviceAccess, bool, HostSettingsScope), ServiceError> {
        let mut cache = self.device_list.lock().map_err(|_| unavailable())?;
        let previous = cache.take();
        let stamp = self.list_stamp()?;
        if let Some(list) =
            previous.filter(|v| v.stamp == stamp && v.sampled <= now && now < v.refresh_at)
        {
            let display = list.display.clone();
            let notice = list.reauthorize || self.devices_lost_notice(&display);
            let claim_scope = list.claim_scope;
            *cache = Some(list);
            return Ok((display, notice, claim_scope));
        }
        let book = self.read_device_book()?;
        let account = self.device_account().ok_or_else(unavailable)?;
        // Also re-evaluate future grants after a backwards system clock change.
        let refresh_at = book
            .grants
            .iter()
            .flat_map(|g| [g.granted_at, g.summary.expires_at_unix])
            .filter(|&boundary| boundary > now)
            .min()
            .unwrap_or(u64::MAX);
        // Unscoped grants in SYSTEM storage need one fresh approval. Never
        // expose their device names or bind them to the next person to log on.
        let reauthorize = book.enabled
            && account != Account::LocalUser
            && book
                .grants
                .iter()
                .any(|g| g.binding.account == Account::LocalUser && g.valid_at(now));
        let policy = self.peer_policy_snapshot()?;
        let display = DeviceAccess {
            enabled: book.enabled,
            devices: book
                .grants
                .into_iter()
                .filter(|g| book.enabled && g.binding.account == account && g.valid_at(now))
                .map(|g| g.summary)
                .collect(),
            peer_rules: policy.rules,
            default_inbound_policy: policy.default,
            peer_tag_policy: policy.tags,
            peer_tag_policy_supported: true,
        };
        if stamp != self.list_stamp()? {
            return Err(unavailable());
        }
        *cache = Some(DeviceList {
            stamp,
            sampled: now,
            refresh_at,
            display: display.clone(),
            reauthorize,
            claim_scope: policy.claim_scope,
        });
        let notice = reauthorize || self.devices_lost_notice(&display);
        Ok((display, notice, policy.claim_scope))
    }

    pub fn set_remember_policy(&self, enabled: bool) -> Result<(), ServiceError> {
        let _guard = self.lock_devices()?;
        if enabled && self.device_book()?.enabled {
            return Ok(());
        }
        self.save_device_book(&Book {
            enabled,
            generation: random_id()?,
            grants: Vec::new(),
        })?;
        // The new book holds no old grant, so the reset it was waiting for is done.
        if self.device_reset_pending()? {
            self.remove_reset_mark()?;
        }
        Ok(())
    }

    /// Hosting was turned off if there is a mark. As long as the settings do not say so too,
    /// only the mark keeps hosting off after a restart, and it stays.
    fn remove_reset_mark(&self) -> Result<(), ServiceError> {
        if !self.load_config().is_ok_and(|cfg| !cfg.enabled) {
            return Ok(());
        }
        self.remove_verified(RETIRED).map_err(|_| unavailable())
    }

    pub fn invalidate_device_grants(&self) -> Result<DeviceChangeGuard, ServiceError> {
        self.take_device_grants().map(|(guard, _)| guard)
    }

    /// `invalidate_device_grants` for a change that can still fail. Only the
    /// holder of the guard can put the grants back.
    pub(crate) fn take_device_grants(
        &self,
    ) -> Result<(DeviceChangeGuard, TakenGrants), ServiceError> {
        let guard = self.lock_devices()?;
        // Look before anything is saved. Later that could fail, and the grants would be lost.
        let reset_pending = self.device_reset_pending()?;
        let mut taken = TakenGrants(None);
        // Read it once. A second read could fail, and the grants would be lost.
        if let Some(record) = self.read_record(FILE, MAX_CIPHER_BYTES)? {
            // An oversized book is damaged, not a transient read failure.
            let book = match Self::parse_device_book(record) {
                // It is not damaged. Replacing it would lose what it says.
                Err(err) if err.is_not_now() => return Err(err),
                book => book,
            };
            // Rotate even an empty policy. A consent prompt may still be open.
            self.save_device_book(&Book {
                enabled: book.as_ref().map_or(Book::default().enabled, |b| b.enabled),
                generation: random_id()?,
                grants: Vec::new(),
            })?;
            // Grants that were waiting for a reset must not come back.
            if !reset_pending {
                taken.0 = book.ok();
            }
        }
        // A mark that came meanwhile stays: that reset is still to be done.
        if reset_pending {
            self.remove_reset_mark()?;
        }
        Ok((guard, taken))
    }

    pub(crate) fn restore_device_grants(
        &self,
        _guard: &DeviceChangeGuard,
        taken: TakenGrants,
    ) -> Result<(), ServiceError> {
        match taken.0 {
            Some(book) => self.save_device_book(&book).inspect_err(|err| {
                tracing::warn!(%err, "remembered devices have to sign in again");
                self.devices_lost.store(true, Ordering::Release);
            }),
            None => Ok(()),
        }
    }

    /// Remembered devices were let in under the old sign-in rules. As with a new
    /// PIN they have to sign in again. If nothing changed, they stay.
    pub fn change_sign_in(
        &self,
        change: impl FnOnce(&Self) -> Result<(), ServiceError>,
    ) -> Result<(), ServiceError> {
        let (devices, taken) = self.take_device_grants()?;
        change(self).map_err(|err| {
            if self.restore_device_grants(&devices, taken).is_ok() {
                return err;
            }
            match err {
                ServiceError::AccessDenied(m) => ServiceError::AccessDenied(devices_lost(&m)),
                ServiceError::Win32(m) => ServiceError::Win32(devices_lost(&m)),
                ServiceError::NotNow(m) => ServiceError::NotNow(devices_lost(&m)),
                err => err,
            }
        })
    }

    /// Whether to say that devices must sign in again: a failed change lost their
    /// grants, and none has come back since.
    fn devices_lost_notice(&self, display: &DeviceAccess) -> bool {
        if !display.devices.is_empty() {
            self.devices_lost.store(false, Ordering::Release);
        }
        display.enabled && self.devices_lost.load(Ordering::Acquire)
    }

    /// Called after the listener stops. If another process still owns the book,
    /// invalidate every proof with a durable fence, including across restarts.
    pub fn retire_after_stop(&self) -> Result<(), ServiceError> {
        if self.invalidate_device_grants().is_err() {
            self.write_atomic(RETIRED, b"1")?;
        }
        Ok(())
    }

    /// The same if it could not be stored that hosting is off. The fence then also keeps it
    /// off after a restart.
    pub(crate) fn retire_and_stay_off(&self) -> Result<(), ServiceError> {
        let fence = self.write_atomic(RETIRED, b"1");
        fence.or_else(|_| self.invalidate_device_grants().map(drop))
    }

    /// Before hosting is turned on. An "off" that could not be stored is stored first, or the
    /// mark would have to stay.
    pub fn finish_device_reset(&self) -> Result<(), ServiceError> {
        if self.device_reset_pending()? {
            if let Some((scope, mut cfg)) = self.scoped_config()?.filter(|(_, cfg)| cfg.enabled) {
                cfg.enabled = false;
                self.save_config_in_scope(scope, &cfg)?;
            }
            let _guard = self.invalidate_device_grants()?;
        }
        Ok(())
    }

    pub fn revoke_remembered_device(&self, id: &str) -> Result<(), ServiceError> {
        let _guard = self.lock_devices()?;
        let mut book = self.device_book()?;
        let account = self.device_account().ok_or_else(unavailable)?;
        let before = book.grants.len();
        book.grants
            .retain(|g| g.binding.account != account || g.summary.id != id);
        if before == book.grants.len() {
            return Err(unavailable());
        }
        book.generation = random_id()?;
        self.save_device_book(&book)
    }

    fn revoke_remembered_where(
        &self,
        revoke: impl Fn(&Binding) -> bool,
    ) -> Result<usize, ServiceError> {
        let _guard = self.lock_devices()?;
        if self.device_reset_pending()? {
            return Ok(0);
        }
        let Some(record) = self.read_record(FILE, MAX_CIPHER_BYTES)? else {
            return Ok(0);
        };
        let mut book = Self::parse_device_book(record)?;
        let before = book.grants.len();
        book.grants.retain(|g| !revoke(&g.binding));
        let removed = before.saturating_sub(book.grants.len());
        // Rotate generation even when removed == 0 so any in-flight RememberOffer
        // captured before policy tightening cannot be accepted later after reverting to Default.
        if removed > 0 || book.enabled {
            book.generation = random_id()?;
            self.save_device_book(&book)?;
        }
        Ok(removed)
    }

    /// Revoke one peer's grants. An empty `network` means the tailnet is unknown,
    /// so the peer's grants on every tailnet go.
    pub fn revoke_remembered_for_peer_with_retry(
        &self,
        network: &str,
        peer_id: &str,
    ) -> Result<usize, ServiceError> {
        Self::retry_contention(|| {
            self.revoke_remembered_where(|binding| {
                (network.is_empty() || binding.network == network) && binding.viewer_id == peer_id
            })
        })
    }

    /// Revoke every grant whose peer may not use one under the saved policy,
    /// that is, all but trusted peers once the host-wide default is strict.
    pub fn revoke_disallowed_remembered_with_retry(&self) -> Result<usize, ServiceError> {
        Self::retry_contention(|| {
            let policy_of = self.inbound_evaluator()?;
            self.revoke_remembered_where(|binding| {
                policy_of(&binding.network, &binding.viewer_id) != EffectiveInboundPolicy::Normal
            })
        })
    }

    #[cfg(test)]
    pub(crate) fn invalidate_lock_for_test(&self) -> DeviceChangeGuard {
        self.lock_devices().unwrap()
    }

    /// Briefly retries lock contention on `remembered-host.lock` (`try_lock`) after
    /// policy persistence and active session eviction have already completed.
    fn retry_contention(
        revoke: impl Fn() -> Result<usize, ServiceError>,
    ) -> Result<usize, ServiceError> {
        let mut last = None;
        for attempt in 0..5 {
            match revoke() {
                Ok(n) => return Ok(n),
                Err(err) => {
                    last = Some(err);
                    if attempt < 4 {
                        std::thread::sleep(std::time::Duration::from_millis(15));
                    }
                }
            }
        }
        Err(last.unwrap_or_else(unavailable))
    }
}

impl HostStore {
    // Use one protected read for the current rules and the tag restriction.
    // Withdraw the scope, not just the tags: a verified empty list passes a
    // block-only filter. Without a filter Windows still has its full sign-in window.
    fn grant_permission(&self, peer: &VerifiedPeer, now: u64) -> Option<bool> {
        let suffix = if peer.is_expired(now) {
            ""
        } else {
            peer.tag_evidence_suffix()
        };
        let policy = self
            .checked_admission(&peer.tailnet_name, &peer.peer_id, suffix, &peer.tags)
            .ok()?;
        Some(policy == EffectiveInboundPolicy::Normal)
    }

    // Called under the device lock before PIN verification or an approval prompt.
    fn enrollment_book(
        &self,
        peer: &VerifiedPeer,
        host_id: &str,
        fingerprint: &str,
        now: u64,
    ) -> Option<Book> {
        if [host_id, &peer.peer_id, &peer.tailnet_name]
            .iter()
            .any(|s| s.trim().is_empty() || s.len() > 256 || s.chars().any(char::is_control))
            || host_id == peer.peer_id
            || fingerprint.len() != 64
            || !fingerprint.bytes().all(|b| b.is_ascii_hexdigit())
            || peer.is_expired(now)
        {
            return None;
        }
        if self.admit_inbound(
            &peer.tailnet_name,
            &peer.peer_id,
            peer.tag_evidence_suffix(),
            &peer.tags,
        )? != EffectiveInboundPolicy::Normal
        {
            return None;
        }
        let book = self.device_book().ok()?;
        book.enabled.then_some(book)
    }
}

// A new status sample can change tags, never the connection that was approved.
// A previously unknown DNS suffix supplies no evidence about the current one.
fn same_connection(original: &VerifiedPeer, current: &VerifiedPeer) -> bool {
    let suffix = original.tag_dns_suffix();
    original.peer_id == current.peer_id
        && original.tailnet_name == current.tailnet_name
        && original.tailscale_ip == current.tailscale_ip
        && (suffix.is_empty() || suffix.eq_ignore_ascii_case(current.tag_dns_suffix()))
}

fn refresh_peer(original: &mut Arc<VerifiedPeer>, current: &VerifiedPeer) -> Option<()> {
    if !same_connection(original, current) {
        return None;
    }
    if original.as_ref() != current {
        Arc::make_mut(original).clone_from(current);
    }
    Some(())
}

/// The Winlogon handshake has no authenticated Windows identity. Keep just the
/// enrollment inputs and generation, never a grant or a reconnect candidate.
pub(crate) struct WinlogonAttempt {
    store: HostStore,
    peer: Arc<VerifiedPeer>,
    host_id: String,
    fingerprint: String,
    view_only: bool,
    generation: String,
}

impl WinlogonAttempt {
    pub(crate) fn prepare(
        store: HostStore,
        peer: &VerifiedPeer,
        host_id: Option<&str>,
        fingerprint: &str,
        view_only: bool,
        now: u64,
    ) -> Option<Self> {
        let host_id = host_id?;
        let _guard = store.wait_for_devices().ok()?;
        let book = store.enrollment_book(peer, host_id, fingerprint, now)?;
        Some(Self {
            store,
            peer: Arc::new(peer.clone()),
            host_id: host_id.to_owned(),
            fingerprint: fingerprint.to_owned(),
            view_only,
            generation: book.generation,
        })
    }

    pub(crate) fn authenticated_for(
        mut self,
        mode: AuthMode,
        desktop: DesktopKind,
        peer: &VerifiedPeer,
        authenticated_at: u64,
    ) -> Option<DeferredRememberOffer> {
        refresh_peer(&mut self.peer, peer)?;
        self.authenticated(mode, desktop, authenticated_at)
    }

    pub(crate) fn authenticated(
        self,
        mode: AuthMode,
        desktop: DesktopKind,
        authenticated_at: u64,
    ) -> Option<DeferredRememberOffer> {
        if !proves_stored_credential(mode) || desktop != DesktopKind::Winlogon {
            return None;
        }
        let _guard = self.store.wait_for_devices().ok()?;
        let book = self.store.enrollment_book(
            &self.peer,
            &self.host_id,
            &self.fingerprint,
            authenticated_at,
        )?;
        if book.generation != self.generation {
            return None;
        }
        Some(DeferredRememberOffer {
            attempt: self,
            authenticated_at,
            enroll_deadline: authenticated_at.checked_add(WINDOWS_SIGN_IN_SECS)?,
        })
    }
}

pub(crate) struct DeferredRememberOffer {
    attempt: WinlogonAttempt,
    authenticated_at: u64,
    enroll_deadline: u64,
}

impl DeferredRememberOffer {
    pub(crate) fn accept_for(
        mut self,
        session: &DeviceSession,
        peer: &VerifiedPeer,
        digest: [u8; 32],
        view_only: bool,
        now: u64,
        desktop: impl FnOnce() -> Result<DesktopKind, ServiceError>,
    ) -> Option<u64> {
        refresh_peer(&mut self.attempt.peer, peer)?;
        self.accept(session, digest, view_only, now, desktop)
    }

    pub(crate) fn accept(
        self,
        session: &DeviceSession,
        digest: [u8; 32],
        view_only: bool,
        now: u64,
        desktop: impl FnOnce() -> Result<DesktopKind, ServiceError>,
    ) -> Option<u64> {
        let a = self.attempt;
        if now < self.authenticated_at || now > self.enroll_deadline || view_only != a.view_only {
            return None;
        }
        let account = a.store.worker_account()?;
        if desktop().ok()? != DesktopKind::Default {
            return None;
        }
        // Reuse the normal locked policy, generation and account checks, grant
        // replacement and lease binding. Only enrollment starts the fixed TTL.
        let attempt = DeviceAttempt {
            binding: Binding {
                account,
                network: a.peer.tailnet_name.clone(),
                host_id: a.host_id,
                fingerprint: a.fingerprint,
                viewer_id: a.peer.peer_id.clone(),
            },
            store: a.store,
            generation: a.generation,
            peer: a.peer,
            view_only,
            candidate_id: None,
        };
        RememberOffer {
            attempt,
            authenticated_at: now,
            expires_at_unix: now.checked_add(DEVICE_GRANT_TTL_SECS)?,
        }
        .accept(session, digest, now)
    }
}

/// Created only for a negotiated connection on the normal interactive desktop.
/// The epoch is captured before the user sees an approval prompt.
pub struct DeviceAttempt {
    store: HostStore,
    binding: Binding,
    generation: String,
    // This connection's evidence is shared with its lease, never saved in a grant.
    peer: Arc<VerifiedPeer>,
    view_only: bool,
    candidate_id: Option<String>,
}

impl DeviceAttempt {
    pub fn prepare(
        store: HostStore,
        peer: &VerifiedPeer,
        host_id: Option<&str>,
        fingerprint: &str,
        view_only: bool,
        now: u64,
    ) -> Option<Self> {
        let host_id = host_id?;
        let _guard = store.wait_for_devices().ok()?;
        let book = store.enrollment_book(peer, host_id, fingerprint, now)?;
        let binding = Binding {
            account: store.worker_account()?,
            network: peer.tailnet_name.clone(),
            host_id: host_id.to_owned(),
            fingerprint: fingerprint.to_owned(),
            viewer_id: peer.peer_id.clone(),
        };
        let candidate_id = book
            .find(&binding, view_only, now)
            .map(|g| g.summary.id.clone());
        Some(Self {
            store,
            binding,
            generation: book.generation,
            peer: Arc::new(peer.clone()),
            view_only,
            candidate_id,
        })
    }

    // Re-read the console account at each decision. It can change during a
    // prompt or handshake, even while a worker still holds a valid store.
    fn same_account(&self) -> bool {
        self.store.worker_account() == Some(self.binding.account)
    }

    // This only advertises a choice. Verification, issuing an offer and
    // accepting it each check the evidence's lifetime under the device lock.
    fn can_advertise(&self) -> bool {
        self.same_account()
            && self.store.admit_inbound(
                &self.peer.tailnet_name,
                &self.peer.peer_id,
                self.peer.tag_evidence_suffix(),
                &self.peer.tags,
            ) == Some(EffectiveInboundPolicy::Normal)
    }

    pub fn can_reconnect(&self) -> bool {
        self.candidate_id.is_some() && self.can_advertise()
    }

    pub fn verify(&self, secret: Option<&str>, now: u64) -> Option<DeviceSession> {
        let secret =
            secret.filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))?;
        let expected = self.candidate_id.as_ref()?;
        let _guard = self.store.wait_for_devices().ok()?;
        if !self.store.grant_permission(&self.peer, now)? {
            return None;
        }
        let book = self.store.device_book().ok()?;
        let grant = book.find(&self.binding, self.view_only, now)?;
        if &grant.summary.id != expected
            || !constant_time_eq(&grant.digest, &device_digest(secret))
            || !self.same_account()
        {
            return None;
        }
        let session = DeviceSession::default();
        session.bind(self, &grant.summary)?;
        Some(session)
    }

    /// Called once immediately after successful PIN or explicit approval.
    pub fn offer(self, authenticated_at: u64) -> Option<RememberOffer> {
        let _guard = self.store.wait_for_devices().ok()?;
        if !self.store.grant_permission(&self.peer, authenticated_at)? {
            return None;
        }
        let book = self.store.device_book().ok()?;
        if !book.enabled || book.generation != self.generation || !self.same_account() {
            return None;
        }
        let expires_at_unix = authenticated_at.checked_add(DEVICE_GRANT_TTL_SECS)?;
        Some(RememberOffer {
            attempt: self,
            authenticated_at,
            expires_at_unix,
        })
    }
}

/// The sign-ins that may be followed by "remember this device". A one-time code
/// is not one of them: its access must end with the session.
const fn proves_stored_credential(mode: AuthMode) -> bool {
    matches!(mode, AuthMode::UnattendedPin | AuthMode::TotpOnly)
}

/// Common authorization gate for both listeners. Only a fresh, successful
/// authentication can produce an enrollment offer, never a resume or a grant.
pub struct DeviceAuth {
    pub mode: AuthMode,
    pub view_only: bool,
    attempt: Option<DeviceAttempt>,
    approved: bool,
    session: DeviceSession,
}

impl DeviceAuth {
    pub fn new(mode: AuthMode, view_only: bool, attempt: Option<DeviceAttempt>) -> Self {
        Self {
            mode,
            view_only,
            attempt,
            approved: false,
            session: DeviceSession::default(),
        }
    }

    pub fn can_remember(&self) -> bool {
        self.attempt
            .as_ref()
            .is_some_and(DeviceAttempt::can_advertise)
    }

    pub fn approve(&mut self, decision: ApprovalDecision) -> AuthStatus {
        if self.mode != AuthMode::HostApprovalPopup || decision == ApprovalDecision::Denied {
            return AuthStatus::Rejected;
        }
        // Keep the explicit consent, not a decision based on the old tags.
        // The current policy and verified peer decide whether to issue the offer.
        self.approved = decision == ApprovalDecision::AllowRemember
            && self
                .attempt
                .as_ref()
                .is_some_and(DeviceAttempt::same_account);
        // Approval scope is independent from permission to remember this device.
        self.session.view_only_limit = self.view_only;
        AuthStatus::Accepted
    }

    pub fn verify(&mut self, secret: Option<&str>, now: u64) -> AuthStatus {
        if self.mode == AuthMode::RememberedDevice {
            if let Some(verified) = self.attempt.as_ref().and_then(|a| a.verify(secret, now)) {
                self.session = verified;
                return AuthStatus::Accepted;
            }
        }
        AuthStatus::Rejected
    }

    pub fn authenticated(self, now: u64) -> (DeviceSession, Option<RememberOffer>) {
        let offer = if self.approved || proves_stored_credential(self.mode) {
            self.attempt.and_then(|a| a.offer(now))
        } else {
            None
        };
        (self.session, offer)
    }

    pub fn authenticated_client_for(
        mut self,
        client_name: &str,
        peer: &VerifiedPeer,
        now: u64,
    ) -> (DeviceSession, Option<RememberOffer>) {
        if (self.approved || proves_stored_credential(self.mode))
            && self
                .attempt
                .as_mut()
                .is_some_and(|a| refresh_peer(&mut a.peer, peer).is_none())
        {
            self.attempt = None;
        }
        self.authenticated_client(client_name, now)
    }

    /// An automatically restored view-only session must stay restricted even
    /// when the underlying remembered device has a broader grant.
    pub fn authenticated_client(
        self,
        client_name: &str,
        now: u64,
    ) -> (DeviceSession, Option<RememberOffer>) {
        let restrict = self.mode == AuthMode::RememberedDevice
            && self.view_only
            && super::reconnect::automatic(client_name);
        let (mut session, offer) = self.authenticated(now);
        session.view_only_limit |= restrict;
        (session, offer)
    }
}

pub struct RememberOffer {
    attempt: DeviceAttempt,
    authenticated_at: u64,
    expires_at_unix: u64,
}

impl RememberOffer {
    pub fn matches_view(&self, view_only: bool) -> bool {
        self.attempt.view_only == view_only
    }

    pub fn until(&self) -> u64 {
        self.expires_at_unix
    }

    pub fn accept_for(
        mut self,
        session: &DeviceSession,
        peer: &VerifiedPeer,
        digest: [u8; 32],
        now: u64,
    ) -> Option<u64> {
        refresh_peer(&mut self.attempt.peer, peer)?;
        self.accept(session, digest, now)
    }

    /// Consume the offer even on failure. Neither reconnecting nor a repeated
    /// request on the same transport can move the original expiry.
    pub fn accept(self, session: &DeviceSession, digest: [u8; 32], now: u64) -> Option<u64> {
        let a = self.attempt;
        if session.lease.get().is_some()
            || now < self.authenticated_at
            || now >= self.expires_at_unix
        {
            return None;
        }
        let _guard = a.store.wait_for_devices().ok()?;
        if !a.store.grant_permission(&a.peer, now)? {
            return None;
        }
        let mut book = a.store.device_book().ok()?;
        if !book.enabled || book.generation != a.generation || !a.same_account() {
            return None;
        }
        book.grants.retain(|g| {
            // Drop legacy unscoped entries on the first successful SYSTEM
            // enrollment, without removing other console users' grants.
            let in_store =
                a.binding.account == Account::LocalUser || g.binding.account != Account::LocalUser;
            in_store && g.valid_at(now) && g.binding != a.binding
        });
        if book.grants.len() >= MAX_DEVICES {
            return None;
        }
        let summary = RememberedDevice {
            id: random_id().ok()?,
            peer_name: a.peer.host_name.chars().take(128).collect(),
            peer_ip: a.peer.tailscale_ip.to_string(),
            expires_at_unix: self.expires_at_unix,
            view_only: a.view_only,
        };
        book.grants.push(Grant {
            binding: a.binding.clone(),
            summary: summary.clone(),
            granted_at: self.authenticated_at,
            digest,
        });
        a.store.save_device_book(&book).ok()?;
        session.bind(&a, &summary)?;
        Some(self.expires_at_unix)
    }
}

struct Lease {
    store: HostStore,
    binding: Binding,
    peer: Arc<VerifiedPeer>,
    id: String,
    view_only: bool,
}

impl Lease {
    // None means the account, list or policy could not be observed right now.
    // Never grant access in this state, but leave the proof available for retry.
    fn check(&self, permits: impl FnOnce(&Grant) -> Option<bool>) -> Option<bool> {
        let guard = self.store.lock_devices();
        // A pending reset revokes every device, even while the list is busy.
        if self.store.device_reset_pending().ok()? {
            return Some(false);
        }
        let _guard = guard.ok()?;
        let book = self.store.read_device_book().ok()?;
        let Some(grant) = book
            .grants
            .iter()
            .find(|g| g.summary.id == self.id && g.binding == self.binding)
        else {
            return Some(false);
        };
        if !book.enabled || !permits(grant)? {
            return Some(false);
        }
        self.store
            .worker_account()
            .map(|account| account == self.binding.account)
    }

    fn resume_permission(&self, peer: &VerifiedPeer, now: u64) -> Option<bool> {
        self.check(|grant| {
            if !grant.valid_at(now) || (grant.summary.view_only && !self.view_only) {
                return Some(false);
            }
            self.store.grant_permission(peer, now)
        })
    }
}

/// Shared with the existing 30-second recovery ticket, including when the
/// viewer consents after that ticket was issued. No bearer secret lives here.
#[derive(Clone, Default)]
pub struct DeviceSession {
    lease: Arc<OnceLock<Lease>>,
    view_only_limit: bool,
}

impl DeviceSession {
    fn bind(&self, attempt: &DeviceAttempt, grant: &RememberedDevice) -> Option<()> {
        self.lease
            .set(Lease {
                store: attempt.store.clone(),
                binding: attempt.binding.clone(),
                peer: attempt.peer.clone(),
                id: grant.id.clone(),
                view_only: grant.view_only,
            })
            .ok()
    }

    pub fn view_only(&self) -> bool {
        self.view_only_limit || self.lease.get().is_some_and(|l| l.view_only)
    }

    pub(crate) fn is_remembered(&self) -> bool {
        self.lease.get().is_some()
    }

    pub(crate) fn bound_to(&self, id: &str) -> bool {
        self.lease.get().is_some_and(|lease| lease.id == id)
    }

    // Unit tests of revocation and account changes can reuse the initial
    // verification. Production callers must supply the current peer.
    #[cfg(test)]
    pub(crate) fn permits_resume(&self, now: u64) -> bool {
        self.resume_permission(now) == Some(true)
    }

    #[cfg(test)]
    fn resume_permission(&self, now: u64) -> Option<bool> {
        let Some(lease) = self.lease.get() else {
            return Some(true);
        };
        self.resume_permission_for(&lease.peer, now)
    }

    /// Check only the remembered-device layer. The listener still checks
    /// admission for all sessions, including ones with no remembered device.
    pub fn resume_permission_for(&self, peer: &VerifiedPeer, now: u64) -> Option<bool> {
        let Some(lease) = self.lease.get() else {
            return Some(true);
        };
        if !same_connection(&lease.peer, peer) {
            return Some(false);
        }
        lease.resume_permission(peer, now)
    }

    pub fn permits_resume_for(&self, peer: &VerifiedPeer, now: u64) -> bool {
        self.resume_permission_for(peer, now) == Some(true)
    }

    /// For ending sessions on explicit revocation only, never for sign-in.
    /// Expiration or a policy change does not remove a grant from the list.
    pub fn grant_revoked(&self) -> Option<bool> {
        let Some(lease) = self.lease.get() else {
            return Some(false);
        };
        lease.check(|_| Some(true)).map(|present| !present)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const START: u64 = 1_800_000_000;
    const END: u64 = START + DEVICE_GRANT_TTL_SECS;

    const USER_A: &str = "S-1-5-21-11-22-33-1001";
    const USER_B: &str = "S-1-5-21-11-22-33-1002";

    // Use the normal temporary user store for I/O. Only the account boundary
    // is substituted, so no SYSTEM token or real console switch is needed.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum Console {
        UserStore,
        Service(Option<&'static str>),
    }
    thread_local! {
        pub(super) static CONSOLE: std::cell::Cell<Console> = const {
            std::cell::Cell::new(Console::UserStore)
        };
    }

    struct ConsoleGuard(Console);

    impl ConsoleGuard {
        fn service() -> Self {
            Self(CONSOLE.replace(Console::Service(Some(USER_A))))
        }

        fn switch(&self, sid: Option<&'static str>) {
            CONSOLE.set(Console::Service(sid));
        }
    }

    impl Drop for ConsoleGuard {
        fn drop(&mut self) {
            CONSOLE.set(self.0);
        }
    }

    struct Temp(HostStore);
    impl Temp {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("tnd-remember-{}", random_id().unwrap()));
            Self(HostStore::for_dir(dir, false))
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.0.dir());
        }
    }

    fn peer(id: &str, now: u64) -> VerifiedPeer {
        VerifiedPeer {
            peer_id: id.to_owned(),
            tailnet_name: "example.test".into(),
            tailscale_ip: "100.64.1.2".parse().unwrap(),
            host_name: "Test viewer".into(),
            dns_name: format!("{id}.example.ts.net"),
            tags: Vec::new(),
            tags_verified: true,
            verified_at_unix: now,
            ttl_secs: 300,
        }
    }

    #[test]
    fn an_authenticator_sign_in_can_be_remembered_but_a_one_time_code_cannot() {
        let Temp(ref store) = Temp::new();
        store.set_remember_policy(true).unwrap();
        for (mode, remembered) in [
            (AuthMode::UnattendedPin, true),
            (AuthMode::TotpOnly, true),
            (AuthMode::OneTimeCode, false),
        ] {
            let auth = DeviceAuth::new(mode, false, Some(attempt(store, "viewer", false, START)));
            assert_eq!(
                auth.authenticated(START).1.is_some(),
                remembered,
                "{mode:?}"
            );
            let deferred = winlogon(store, START, false).unwrap().authenticated(
                mode,
                DesktopKind::Winlogon,
                START,
            );
            assert_eq!(
                deferred.is_some(),
                remembered,
                "{mode:?} at the sign-in screen"
            );
        }
    }

    #[test]
    fn the_device_list_is_free_as_soon_as_a_change_ends() {
        let Temp(ref store) = Temp::new();
        let guard = store.lock_devices().unwrap();
        assert!(store.lock_devices().is_err());
        // Keeps the file open, as Windows can for a moment after it was closed.
        let _open = guard._lock.0.try_clone().unwrap();
        drop(guard);
        assert!(store.lock_devices().is_ok());
    }

    #[test]
    fn a_device_list_that_is_busy_for_a_moment_refuses_no_sign_in() {
        let Temp(ref store) = Temp::new();
        store.set_remember_policy(true).unwrap();
        // Holds the list, and lets go once a step of a sign-in was refused.
        fn busy<T>(store: &HostStore, step: impl FnOnce() -> T) -> T {
            let held = store.invalidate_lock_for_test();
            crate::store::refused::then(move || drop(held));
            let result = step();
            assert!(!crate::store::refused::is_waiting(), "never busy");
            result
        }
        let secret = "a".repeat(64);
        let first = busy(store, || attempt(store, "viewer", false, START));
        let offer = busy(store, || first.offer(START)).unwrap();
        let session = DeviceSession::default();
        let until = busy(store, || {
            offer.accept(&session, device_digest(&secret), START)
        });
        assert_eq!(until, Some(END));
        let again = attempt(store, "viewer", false, START + 1);
        assert!(busy(store, || again.verify(Some(&secret), START + 1)).is_some());

        let locked = busy(store, || winlogon(store, START, false)).unwrap();
        assert!(busy(store, || {
            locked.authenticated(AuthMode::UnattendedPin, DesktopKind::Winlogon, START)
        })
        .is_some());

        // A list that stays busy lets nobody in.
        let _held = store.invalidate_lock_for_test();
        assert!(store.lock_devices().is_err_and(|err| err.is_not_now()));
        assert!(again.verify(Some(&secret), START + 1).is_none());
        assert!(winlogon(store, START, false).is_none());
    }
    #[test]
    fn turning_remembering_off_completes_a_pending_reset() {
        let Temp(ref store) = Temp::new();
        store.set_remember_policy(true).unwrap();
        let held = store.invalidate_lock_for_test();
        store.retire_after_stop().unwrap();
        drop(held);
        assert!(store.device_reset_pending().unwrap());
        assert!(store.device_access(START).is_err());
        store.set_remember_policy(false).unwrap();
        assert!(!store.device_reset_pending().unwrap());
        assert!(!store.device_access(START).unwrap().enabled);
    }

    #[test]
    fn a_device_list_that_windows_cannot_decrypt_now_is_kept() {
        const RPC_S_SERVER_UNAVAILABLE: u32 = 1722;
        let fail = || super::super::refused::decrypting(1, RPC_S_SERVER_UNAVAILABLE);
        let Temp(ref store) = Temp::new();
        store.set_remember_policy(true).unwrap();
        let session = enroll(store, "viewer", false);
        let read = || std::fs::read(store.dir().join(FILE)).unwrap();
        let book = read();
        fail();
        let refused = store.change_sign_in(|_| panic!("the devices still have their grants"));
        assert!(refused.is_err());
        assert_eq!(read(), book);
        assert!(session.permits_resume(START));

        // The grants of a host that was turned off still have to go. The setting stays.
        fail();
        store.retire_after_stop().unwrap();
        assert!(store.device_reset_pending().unwrap() && !session.permits_resume(START));
        store.finish_device_reset().unwrap();
        let access = store.device_access(START).unwrap();
        assert!(access.enabled && access.devices.is_empty());
    }

    #[test]
    fn grants_that_could_not_be_put_back_are_reported() {
        use std::os::windows::fs::OpenOptionsExt;

        let Temp(ref store) = Temp::new();
        store.set_remember_policy(true).unwrap();
        enroll(store, "viewer", false);
        let mut held = None;
        let err = store
            .change_sign_in(|store| {
                // Nothing can be written from here on, as on a full disk.
                let mut open = OpenOptions::new();
                open.read(true).share_mode(3);
                held = Some(open.open(store.dir().join(FILE)).unwrap());
                Err(ServiceError::Win32("disk full".into()))
            })
            .unwrap_err()
            .to_string();
        assert!(err.contains("disk full"), "{err}");
        assert!(err.contains("sign in again"), "{err}");
        drop(held);
        assert!(store.device_access_with_notice(START).unwrap().1);
        assert!(store.device_access_with_notice(START).unwrap().1);
        // The notice has done its work once a device signed in again.
        enroll(store, "viewer", false);
        assert!(!store.device_access_with_notice(START).unwrap().1);
    }

    #[test]
    fn oversized_device_books_deny_access_but_can_still_be_explicitly_retired() {
        let Temp(store) = &Temp::new();
        store.set_remember_policy(true).unwrap();
        let session = enroll(store, "viewer", false);
        let path = store.dir().join(FILE);
        // A valid legacy-sized book above the cap for small settings still works.
        let mut plain = Zeroizing::new(serde_json::to_vec(&store.device_book().unwrap()).unwrap());
        plain.resize(super::super::MAX_HOST_RECORD_BYTES as usize + 1, b' ');
        store
            .write_atomic(FILE, &dpapi_protect(&mut plain).unwrap())
            .unwrap();
        assert!(session.permits_resume(START));
        plain.resize(MAX_CIPHER_BYTES as usize, b' ');
        let oversized = dpapi_protect(&mut plain).unwrap();
        assert!(oversized.len() as u64 > MAX_CIPHER_BYTES);
        store.write_atomic(FILE, &oversized).unwrap();
        assert!(!session.permits_resume(START));
        assert!(store.device_access(START).is_err());
        assert!(store.set_remember_policy(true).is_err());
        assert!(store.revoke_remembered_where(|_| true).is_err());
        assert_eq!(fs::read(&path).unwrap(), oversized);

        let (guard, taken) = store.take_device_grants().unwrap();
        store.restore_device_grants(&guard, taken).unwrap();
        drop(guard);
        let access = store.device_access(START).unwrap();
        assert!(!access.enabled && access.devices.is_empty());
        assert!(!session.permits_resume(START));
    }

    #[test]
    fn oversized_device_reset_waits_for_a_readable_unlinked_record() {
        let Temp(store) = &Temp::new();
        store.ensure_dir().unwrap();
        let path = store.dir().join(FILE);
        let other = store.dir().join("original");
        fs::File::create(&path)
            .unwrap()
            .set_len(MAX_CIPHER_BYTES + 1)
            .unwrap();
        fs::hard_link(&path, &other).unwrap();
        assert!(store.take_device_grants().is_err());
        assert_eq!(fs::metadata(&other).unwrap().len(), MAX_CIPHER_BYTES + 1);
        fs::remove_file(&other).unwrap();

        let held = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert!(store
            .take_device_grants()
            .map(drop)
            .unwrap_err()
            .is_not_now());
        store.retire_after_stop().unwrap();
        assert!(store.device_reset_pending().unwrap());
        assert!(store.finish_device_reset().is_err());
        assert!(store.device_reset_pending().unwrap());
        drop(held);
        assert_eq!(fs::metadata(&path).unwrap().len(), MAX_CIPHER_BYTES + 1);
        store.finish_device_reset().unwrap();
        assert!(!store.device_reset_pending().unwrap());
        assert!(!store.device_access(START).unwrap().enabled);
    }

    #[test]
    fn taken_grants_come_back_only_if_no_reset_was_pending() {
        let Temp(ref store) = Temp::new();
        store.set_remember_policy(true).unwrap();
        let session = enroll(store, "viewer", false);
        let (guard, taken) = store.take_device_grants().unwrap();
        assert!(!session.permits_resume(START + 30));
        store.restore_device_grants(&guard, taken).unwrap();
        drop(guard);
        assert!(session.permits_resume(START + 30));
        // The same for a sign-in change that is refused.
        store
            .change_sign_in(|_| Err(ServiceError::AccessDenied("refused".into())))
            .unwrap_err();
        assert!(session.permits_resume(START + 30));
        store.change_sign_in(|_| Ok(())).unwrap();
        assert!(!session.permits_resume(START + 30));
        let session = enroll(store, "viewer", false);

        store.write_atomic(RETIRED, b"1").unwrap();
        let (guard, taken) = store.take_device_grants().unwrap();
        store.restore_device_grants(&guard, taken).unwrap();
        drop(guard);
        assert!(!session.permits_resume(START + 30));
        assert!(store.device_access(START).unwrap().devices.is_empty());
    }

    #[test]
    fn grants_are_not_lost_when_the_mark_of_a_reset_cannot_be_looked_for() {
        use crate::store::refused::looking_after;
        let Temp(ref store) = Temp::new();
        store.set_remember_policy(true).unwrap();
        enroll(store, "viewer", false);
        let read = || std::fs::read(store.dir().join(FILE)).unwrap();
        let before = read();
        looking_after(Some(0));
        let err = store.take_device_grants().map(drop).unwrap_err();
        assert!(!looking_after(None) && err.is_not_now(), "{err}");
        assert!(read() == before);
        // There is only that look.
        looking_after(Some(1));
        let (guard, taken) = store.take_device_grants().unwrap();
        assert!(looking_after(None));
        store.restore_device_grants(&guard, taken).unwrap();
        drop(guard);
        assert_eq!(store.device_access(START).unwrap().devices.len(), 1);
    }

    #[test]
    fn view_only_approval_remains_restricted_without_a_remember_offer() {
        for view_only in [true, false] {
            for decision in [ApprovalDecision::Once, ApprovalDecision::AllowRemember] {
                let mut auth = DeviceAuth::new(AuthMode::HostApprovalPopup, view_only, None);
                assert_eq!(auth.approve(decision), AuthStatus::Accepted);
                let (session, offer) = auth.authenticated(START);
                assert!(offer.is_none());
                assert_eq!(session.view_only(), view_only);
            }
        }
    }

    fn attempt(store: &HostStore, viewer: &str, view: bool, now: u64) -> DeviceAttempt {
        DeviceAttempt::prepare(
            store.clone(),
            &peer(viewer, now),
            Some("host"),
            &"f".repeat(64),
            view,
            now,
        )
        .unwrap()
    }

    fn enroll(store: &HostStore, viewer: &str, view: bool) -> DeviceSession {
        let mut auth = DeviceAuth::new(
            AuthMode::HostApprovalPopup,
            view,
            Some(attempt(store, viewer, view, START)),
        );
        assert_eq!(
            auth.approve(ApprovalDecision::AllowRemember),
            AuthStatus::Accepted
        );
        let (session, offer) = auth.authenticated(START);
        let offer = offer.unwrap();
        assert_eq!(offer.until(), END);
        assert_eq!(
            offer.accept(&session, device_digest(&"a".repeat(64)), START + 29),
            Some(END)
        );
        session
    }

    fn winlogon(store: &HostStore, now: u64, view: bool) -> Option<WinlogonAttempt> {
        WinlogonAttempt::prepare(
            store.clone(),
            &peer("viewer", now),
            Some("host"),
            &"f".repeat(64),
            view,
            now,
        )
    }

    fn deferred(store: &HostStore, now: u64, view: bool) -> DeferredRememberOffer {
        winlogon(store, now, view)
            .unwrap()
            .authenticated(AuthMode::UnattendedPin, DesktopKind::Winlogon, now)
            .unwrap()
    }

    #[test]
    fn deferred_remember_requires_fresh_winlogon_pin_and_unchanged_enabled_policy() {
        use tailnet_desk_protocol::PeerInboundPolicy;
        let Temp(ref store) = Temp::new();
        let console = ConsoleGuard::service();
        console.switch(None);
        assert!(winlogon(store, START, false).is_none());
        store.set_remember_policy(true).unwrap();
        for mode in [
            AuthMode::HostApprovalPopup,
            AuthMode::RememberedDevice,
            AuthMode::SessionResume,
        ] {
            assert!(winlogon(store, START, false)
                .unwrap()
                .authenticated(mode, DesktopKind::Winlogon, START)
                .is_none());
        }
        for desktop in [
            DesktopKind::Default,
            DesktopKind::ScreenSaver,
            DesktopKind::Unknown,
        ] {
            assert!(winlogon(store, START, false)
                .unwrap()
                .authenticated(AuthMode::UnattendedPin, desktop, START)
                .is_none());
        }
        let before_pin_change = winlogon(store, START, false).unwrap();
        drop(store.invalidate_device_grants().unwrap());
        assert!(before_pin_change
            .authenticated(AuthMode::UnattendedPin, DesktopKind::Winlogon, START)
            .is_none());
        for policy in [PeerInboundPolicy::AlwaysApprove, PeerInboundPolicy::Blocked] {
            let pending = deferred(store, START, false);
            store
                .set_peer_inbound_policy("example.test", "viewer", "Viewer", "100.64.1.2", policy)
                .unwrap();
            assert!(winlogon(store, START, false).is_none());
            console.switch(Some(USER_A));
            assert!(pending
                .accept(&DeviceSession::default(), [1; 32], false, START, || Ok(
                    DesktopKind::Default
                ))
                .is_none());
            store
                .set_peer_inbound_policy(
                    "example.test",
                    "viewer",
                    "",
                    "",
                    PeerInboundPolicy::Default,
                )
                .unwrap();
        }
        assert!(store.device_book().unwrap().grants.is_empty());
    }

    #[test]
    fn deferred_remember_rejects_early_late_unobserved_or_changed_scope() {
        let Temp(ref store) = Temp::new();
        let console = ConsoleGuard::service();
        store.set_remember_policy(true).unwrap();
        let session = DeviceSession::default();
        let make = || deferred(store, START, false);
        let accept = |offer: DeferredRememberOffer, view, now| {
            offer.accept(&session, [2; 32], view, now, || Ok(DesktopKind::Default))
        };
        for desktop in [
            DesktopKind::Winlogon,
            DesktopKind::Unknown,
            DesktopKind::ScreenSaver,
        ] {
            assert!(make()
                .accept(&session, [2; 32], false, START, || Ok(desktop))
                .is_none());
        }
        assert!(make()
            .accept(&session, [2; 32], false, START, || Err(unavailable()))
            .is_none());
        assert_eq!(accept(make(), false, START - 1), None);
        assert_eq!(
            accept(make(), false, START + WINDOWS_SIGN_IN_SECS + 1),
            None
        );
        assert_eq!(accept(make(), true, START), None);
        assert_eq!(accept(deferred(store, START, true), false, START), None);
        console.switch(None);
        assert_eq!(accept(make(), false, START), None);
        console.switch(Some(USER_A));
        assert!(make()
            .accept(&session, [2; 32], false, START, || {
                console.switch(Some(USER_B));
                Ok(DesktopKind::Default)
            })
            .is_none());
        let old_pin = make();
        drop(store.invalidate_device_grants().unwrap());
        assert_eq!(accept(old_pin, false, START), None);
        let disabled = make();
        let reenabled = make();
        store.set_remember_policy(false).unwrap();
        assert_eq!(accept(disabled, false, START), None);
        store.set_remember_policy(true).unwrap();
        assert_eq!(accept(reenabled, false, START), None);
        assert!(store.device_book().unwrap().grants.is_empty());
        assert!(session.lease.get().is_none());
        let final_second = START + WINDOWS_SIGN_IN_SECS;
        assert_eq!(
            accept(make(), false, final_second),
            Some(final_second + DEVICE_GRANT_TTL_SECS)
        );
        assert!(accept(make(), false, final_second).is_none());
    }

    #[test]
    fn deferred_remember_binds_login_account_replaces_ten_hours_and_never_slides() {
        let Temp(ref store) = Temp::new();
        let console = ConsoleGuard::service();
        store.set_remember_policy(true).unwrap();
        let old = enroll(store, "viewer", false);
        let now = END - 10 * 3600;
        let old_id = store.device_access(now).unwrap().devices[0].id.clone();
        console.switch(None);
        let offer = deferred(store, now, true);
        let devices = DeviceSession::default();
        let ticket = devices.clone();
        let proof = "b".repeat(64);
        let signed_in = now + 120;
        let until = signed_in + DEVICE_GRANT_TTL_SECS;
        console.switch(Some(USER_A));
        assert_eq!(
            store.device_access(now).unwrap().devices[0].expires_at_unix,
            END
        );
        assert_eq!(
            offer.accept(&devices, device_digest(&proof), true, signed_in, || Ok(
                DesktopKind::Default
            )),
            Some(until)
        );
        let access = store.device_access(signed_in).unwrap();
        assert_eq!(access.devices.len(), 1);
        let grant = &access.devices[0];
        assert_ne!(grant.id, old_id);
        assert_eq!(grant.expires_at_unix, until);
        assert!(grant.view_only && ticket.view_only() && ticket.bound_to(&grant.id));
        assert!(!old.permits_resume(signed_in));
        assert!(ticket.permits_resume(until - 1));
        assert!(!ticket.permits_resume(until));
        assert!(!attempt(store, "viewer", false, signed_in).can_reconnect());
        let check = attempt(store, "viewer", true, until - 1);
        assert!(check.verify(Some(&"a".repeat(64)), until - 1).is_none());
        assert!(check.verify(Some(&proof), until - 1).is_some());
        assert_eq!(
            store.device_access(until - 1).unwrap().devices[0].expires_at_unix,
            until
        );
        console.switch(Some(USER_B));
        assert!(!ticket.permits_resume(signed_in));
        assert!(store.device_access(signed_in).unwrap().devices.is_empty());
        console.switch(Some(USER_A));
        store.revoke_remembered_device(&grant.id).unwrap();
        assert!(!devices.permits_resume(signed_in));
        assert!(!ticket.permits_resume(signed_in));
    }

    #[test]
    fn display_cache_tracks_console_clock_policy_worker_updates_and_revocation_fence() {
        let Temp(ref store) = Temp::new();
        let console = ConsoleGuard::service();
        let worker = HostStore::for_dir(store.dir().to_owned(), false);
        store.set_remember_policy(true).unwrap();
        let lease = enroll(&worker, "viewer", true);
        let list = store.device_access(START + 30).unwrap();
        assert_eq!(list.devices.len(), 1);
        assert!(store.clone().device_access(START + 31).unwrap() == list);
        assert_eq!(
            store.device_list.lock().unwrap().as_ref().unwrap().sampled,
            START + 30
        );
        assert!(store.device_access(START - 1).unwrap().devices.is_empty());
        assert!(store.device_access(START).unwrap() == list);
        assert!(store.device_access(END).unwrap().devices.is_empty());
        assert!(store.device_access(START + 32).unwrap() == list);
        console.switch(None);
        assert!(store.device_access(START + 33).is_err());
        assert!(store.device_list.lock().unwrap().is_none());
        console.switch(Some(USER_A));
        assert!(store.device_access(START + 34).unwrap() == list);
        worker
            .revoke_remembered_device(&list.devices[0].id)
            .unwrap();
        // Authentication must re-read the grant even before the next UI poll.
        assert!(!lease.permits_resume(START + 35));
        assert!(store.device_access(START + 35).unwrap().devices.is_empty());
        enroll(&worker, "other", true);
        assert_eq!(store.device_access(START + 36).unwrap().devices.len(), 1);
        worker.write_atomic(RETIRED, b"1").unwrap();
        assert!(store.device_access(START + 37).is_err());
        assert!(store.device_list.lock().unwrap().is_none());
        worker.finish_device_reset().unwrap();
        assert!(store.device_access(START + 38).unwrap().enabled);
        store.set_remember_policy(false).unwrap();
        assert!(store.device_list.lock().unwrap().is_none());
        assert!(!store.device_access(START + 39).unwrap().enabled);
        worker.set_remember_policy(true).unwrap();
        assert!(store.device_access(START + 40).unwrap().enabled);
        fs::remove_file(store.dir().join(FILE)).unwrap();
        assert!(!store.device_access(START + 41).unwrap().enabled);
    }

    #[test]
    fn stale_worker_cannot_take_the_next_console_account() {
        let lookup = || Account::console(USER_A);
        for (worker, active) in [(0, 0), (u32::MAX, u32::MAX), (2, 3)] {
            assert!(Account::for_active_worker(worker, || active, lookup).is_none());
        }
        let active = std::cell::Cell::new(2);
        let switched = Account::for_active_worker(
            2,
            || active.get(),
            || {
                active.set(3);
                Account::console(USER_B)
            },
        );
        assert!(switched.is_none());
        assert!(Account::for_active_worker(3, || active.get(), || None).is_none());
        assert!(Account::for_active_worker(3, || active.get(), lookup).is_some());
    }

    #[test]
    fn service_grants_follow_the_account_across_restarts_and_keep_users_separate() {
        let Temp(ref store) = Temp::new();
        let console = ConsoleGuard::service();
        store.set_remember_policy(true).unwrap();
        let secret_a = "a".repeat(64);
        let secret_b = "b".repeat(64);
        let original = enroll(store, "viewer", true);
        let active = attempt(store, "viewer", true, START + 30);
        let bound = active.verify(Some(&secret_a), START + 30).unwrap();
        let summary = store.device_access(START + 30).unwrap();
        let id_a = &summary.devices[0].id;
        let public = serde_json::to_string(&summary).unwrap();
        assert!(
            !public.contains(USER_A) && !public.contains("account") && !public.contains("Console")
        );
        assert!(!serde_json::to_string(&store.device_book().unwrap())
            .unwrap()
            .contains(USER_A));

        console.switch(Some(USER_B));
        assert!(!active.can_reconnect());
        assert!(active.verify(Some(&secret_a), START + 31).is_none());
        assert!(!original.permits_resume(START + 31));
        assert!(!bound.permits_resume(START + 31));
        assert!(!attempt(store, "viewer", true, START + 31).can_reconnect());
        assert!(store.device_access(START + 31).unwrap().devices.is_empty());
        assert!(store.revoke_remembered_device(id_a).is_err());

        // Successful unattended PIN enrollment uses the same account boundary.
        let pin = DeviceAuth::new(
            AuthMode::UnattendedPin,
            false,
            Some(attempt(store, "viewer", false, START + 32)),
        );
        let (session_b, offer) = pin.authenticated(START + 32);
        assert_eq!(
            offer
                .unwrap()
                .accept(&session_b, device_digest(&secret_b), START + 33),
            Some(END + 32)
        );
        let for_b = attempt(store, "viewer", true, START + 34);
        assert!(for_b.verify(Some(&secret_b), START + 34).is_some());
        assert!(for_b.verify(Some(&secret_a), START + 34).is_none());
        assert_eq!(store.device_access(START + 34).unwrap().devices.len(), 1);

        console.switch(Some(USER_A));
        let reopened = HostStore::for_dir(store.dir().to_owned(), false);
        let for_a = attempt(&reopened, "viewer", true, START + 35);
        assert!(for_a
            .verify(Some(&secret_a), START + 35)
            .unwrap()
            .view_only());
        assert!(for_a.verify(Some(&secret_b), START + 35).is_none());
        assert!(!attempt(&reopened, "viewer", false, START + 35).can_reconnect());
        assert!(!session_b.permits_resume(START + 35));
        assert!(!for_b.can_reconnect());
        assert_eq!(
            reopened.device_access(START + 35).unwrap().devices[0].id,
            *id_a
        );
        reopened.revoke_remembered_device(id_a).unwrap();
        assert!(!bound.permits_resume(START + 36));
        console.switch(Some(USER_B));
        assert!(session_b.permits_resume(START + 36));
        assert!(for_b.verify(Some(&secret_b), START + 36).is_some());
    }

    #[test]
    fn switched_or_unavailable_console_cannot_finish_pending_grants_or_resume() {
        let Temp(ref store) = Temp::new();
        let console = ConsoleGuard::service();
        store.set_remember_policy(true).unwrap();
        let existing = enroll(store, "existing", false);
        for sid in [Some(USER_B), None, Some("invalid")] {
            for mode in [AuthMode::HostApprovalPopup, AuthMode::UnattendedPin] {
                console.switch(Some(USER_A));
                let make_auth = || {
                    let mut auth = DeviceAuth::new(
                        mode,
                        false,
                        Some(attempt(store, "new", false, START + 30)),
                    );
                    if mode == AuthMode::HostApprovalPopup {
                        assert_eq!(
                            auth.approve(ApprovalDecision::AllowRemember),
                            AuthStatus::Accepted
                        );
                    }
                    auth
                };
                let inflight = attempt(store, "existing", false, START + 30);
                let prompt = make_auth();
                let (session, offer) = make_auth().authenticated(START + 30);
                console.switch(sid);
                assert!(!prompt.can_remember());
                assert!(prompt.authenticated(START + 31).1.is_none());
                assert!(offer
                    .unwrap()
                    .accept(&session, [42; 32], START + 31)
                    .is_none());
                assert!(!existing.permits_resume(START + 31));
                assert!(!inflight.can_reconnect());
                assert!(inflight.verify(Some(&"a".repeat(64)), START + 31).is_none());
                if sid != Some(USER_B) {
                    assert!(DeviceAttempt::prepare(
                        store.clone(),
                        &peer("new", START + 31),
                        Some("host"),
                        &"f".repeat(64),
                        false,
                        START + 31,
                    )
                    .is_none());
                    assert!(store.device_access(START + 31).is_err());
                }
            }
        }
        console.switch(Some(USER_A));
        assert!(existing.permits_resume(START + 32));
        assert_eq!(store.device_access(START + 32).unwrap().devices.len(), 1);
    }

    #[test]
    fn resume_distinguishes_missing_user_from_revoked_access() {
        let Temp(ref store) = Temp::new();
        let console = ConsoleGuard::service();
        store.set_remember_policy(true).unwrap();
        let session = enroll(store, "viewer", false);
        console.switch(None);
        assert_eq!(session.resume_permission(START + 10), None);
        assert!(!session.permits_resume(START + 10));
        assert_eq!(session.grant_revoked(), None);
        console.switch(Some(USER_B));
        assert_eq!(session.resume_permission(START + 11), Some(false));
        assert_eq!(session.grant_revoked(), Some(true));
        console.switch(Some(USER_A));
        assert_eq!(session.resume_permission(START + 12), Some(true));
        assert_eq!(session.resume_permission(END + 1), Some(false));
        assert_eq!(session.grant_revoked(), Some(false));
    }

    #[test]
    fn resume_distinguishes_a_busy_device_list_from_revoked_access() {
        use std::os::windows::fs::OpenOptionsExt;

        let Temp(ref store) = Temp::new();
        store.set_remember_policy(true).unwrap();
        let session = enroll(store, "viewer", false);
        let held = store.invalidate_lock_for_test();
        assert_eq!(session.resume_permission(START + 10), None);
        assert!(!session.permits_resume(START + 10));
        assert_eq!(session.grant_revoked(), None);
        drop(held);
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(store.dir().join(FILE))
            .unwrap();
        assert_eq!(session.resume_permission(START + 10), None);
        drop(held);
        assert_eq!(session.resume_permission(START + 10), Some(true));

        // A reset that is still owed has revoked every device.
        store.write_atomic(RETIRED, b"1").unwrap();
        assert_eq!(session.resume_permission(START + 10), Some(false));
        let _held = store.invalidate_lock_for_test();
        assert_eq!(session.resume_permission(START + 10), Some(false));
        assert_eq!(session.grant_revoked(), Some(true));
        assert_eq!(DeviceSession::default().grant_revoked(), Some(false));
    }

    #[test]
    fn legacy_records_still_work_for_gui_but_are_never_system_grants() {
        let Temp(ref store) = Temp::new();
        store.set_remember_policy(true).unwrap();
        let legacy = enroll(store, "viewer", false);
        let mut book = serde_json::to_value(store.device_book().unwrap()).unwrap();
        book["grants"][0]["binding"]
            .as_object_mut()
            .unwrap()
            .remove("account");
        let mut plain = Zeroizing::new(serde_json::to_vec(&book).unwrap());
        store
            .write_atomic(FILE, &dpapi_protect(&mut plain).unwrap())
            .unwrap();
        assert!(legacy.permits_resume(START + 30));
        assert!(!store.device_access_with_notice(START + 30).unwrap().1);
        assert!(attempt(store, "viewer", false, START + 30).can_reconnect());

        let _console = ConsoleGuard::service();
        assert!(!legacy.permits_resume(START + 31));
        assert!(!attempt(store, "viewer", false, START + 31).can_reconnect());
        assert!(store.device_access(START + 31).unwrap().devices.is_empty());
        assert!(store.device_access_with_notice(START + 31).unwrap().1);
        let current = enroll(store, "viewer", false);
        assert!(current.permits_resume(START + 32));
        assert!(!store.device_access_with_notice(START + 32).unwrap().1);
        assert_eq!(store.device_book().unwrap().grants.len(), 1);
    }

    #[test]
    fn default_off_once_denied_and_legacy_never_issue_a_grant() {
        let Temp(ref store) = Temp::new();
        let access = store.device_access(START).unwrap();
        assert!(!access.enabled && access.devices.is_empty());
        assert!(DeviceAttempt::prepare(
            store.clone(),
            &peer("viewer", START),
            Some("host"),
            &"f".repeat(64),
            false,
            START
        )
        .is_none());
        store.set_remember_policy(true).unwrap();
        for (decision, result) in [
            (ApprovalDecision::Denied, AuthStatus::Rejected),
            (ApprovalDecision::Once, AuthStatus::Accepted),
        ] {
            let mut auth = DeviceAuth::new(
                AuthMode::HostApprovalPopup,
                false,
                Some(attempt(store, "viewer", false, START)),
            );
            assert_eq!(auth.approve(decision), result);
            assert!(auth.authenticated(START).1.is_none());
        }
        let mut legacy = DeviceAuth::new(AuthMode::HostApprovalPopup, false, None);
        assert_eq!(
            legacy.approve(ApprovalDecision::AllowRemember),
            AuthStatus::Accepted
        );
        assert!(legacy.authenticated(START).1.is_none());
        let resume = DeviceAuth::new(
            AuthMode::SessionResume,
            false,
            Some(attempt(store, "viewer", false, START)),
        );
        assert!(resume.authenticated(START).1.is_none());
        let pin = DeviceAuth::new(
            AuthMode::UnattendedPin,
            false,
            Some(attempt(store, "viewer", false, START)),
        );
        let (_, dropped) = pin.authenticated(START);
        assert!(dropped.is_some());
        drop(dropped);
        assert!(store.device_access(START).unwrap().devices.is_empty());
    }

    #[test]
    fn automatic_device_reauth_limits_the_host_to_the_previous_view_only_scope() {
        let Temp(ref store) = Temp::new();
        store.set_remember_policy(true).unwrap();
        let lease = enroll(store, "viewer", false);
        let auto = crate::reconnect_client_name("previous");
        for (client, view, restricted) in [
            (auto.as_str(), true, true),
            (auto.as_str(), false, false),
            ("TailnetDesk", true, false),
        ] {
            let mut auth = DeviceAuth::new(
                AuthMode::RememberedDevice,
                view,
                Some(attempt(store, "viewer", view, START + 30)),
            );
            assert_eq!(
                auth.verify(Some(&"a".repeat(64)), START + 30),
                AuthStatus::Accepted
            );
            let (devices, offer) = auth.authenticated_client(client, START + 30);
            assert_eq!(devices.view_only(), restricted);
            assert!(offer.is_none());
            assert!(devices.permits_resume(END - 1));
        }
        assert!(!lease.view_only());
        assert_eq!(
            store.device_access(START + 30).unwrap().devices[0].expires_at_unix,
            END
        );
    }

    #[test]
    fn persisted_scope_permission_and_fixed_deadline_survive_restart_without_renewal() {
        let Temp(ref original) = Temp::new();
        original.set_remember_policy(true).unwrap();
        let lease = enroll(original, "viewer", true);
        let store = HostStore::for_dir(original.dir().to_owned(), false);
        let cipher = fs::read(store.dir().join(FILE)).unwrap();
        assert!(!String::from_utf8_lossy(&cipher).contains("Test viewer"));
        let summary = store.device_access(END - 1).unwrap();
        assert_eq!(summary.devices[0].expires_at_unix, END);
        let public = serde_json::to_string(&summary).unwrap();
        assert!(
            !public.contains("digest")
                && !public.contains("generation")
                && !public.contains("example.test")
        );
        assert!(!attempt(&store, "viewer", false, START + 30).can_reconnect());
        assert!(!attempt(&store, "other", true, START + 30).can_reconnect());
        assert!(!attempt(&store, "viewer", true, START - 1).can_reconnect());
        assert!(!attempt(&store, "viewer", true, END).can_reconnect());
        assert!(store.device_access(END).unwrap().devices.is_empty());
        assert!(lease.permits_resume(END - 1));
        assert!(!lease.permits_resume(END));
        assert!(lease.view_only());
        let attempt = attempt(&store, "viewer", true, END - 1);
        assert!(attempt.can_reconnect());
        assert!(attempt.verify(Some(&"a".repeat(64)), END).is_none());
        assert!(attempt.verify(Some(&"b".repeat(64)), END - 1).is_none());
        assert!(attempt.verify(Some("123456"), END - 1).is_none());
        let mut auth = DeviceAuth::new(AuthMode::RememberedDevice, true, Some(attempt));
        assert_eq!(
            auth.verify(Some(&"a".repeat(64)), END - 1),
            AuthStatus::Accepted
        );
        let (bound, offer) = auth.authenticated(END - 1);
        assert!(bound.view_only() && offer.is_none());
        assert_eq!(
            store.device_access(END - 1).unwrap().devices[0].expires_at_unix,
            END
        );
    }

    #[test]
    fn no_transfer_between_networks_hosts_keys_or_unverified_devices() {
        let Temp(ref store) = Temp::new();
        store.set_remember_policy(true).unwrap();
        enroll(store, "viewer", false);
        let mut viewer = peer("viewer", START + 60);
        viewer.tailscale_ip = "100.64.1.55".parse().unwrap();
        let valid = |peer: &VerifiedPeer, id: Option<&str>, fp: &str| {
            DeviceAttempt::prepare(store.clone(), peer, id, fp, false, START + 60)
                .is_some_and(|a| a.can_reconnect())
        };
        let fp = "f".repeat(64);
        assert!(valid(&viewer, Some("host"), &fp));
        assert!(!valid(&viewer, None, &fp));
        assert!(!valid(&viewer, Some("other-host"), &fp));
        assert!(!valid(&viewer, Some("host"), &"e".repeat(64)));
        viewer.tailnet_name = "different.test".into();
        assert!(!valid(&viewer, Some("host"), &fp));
        viewer.tailnet_name = "example.test".into();
        viewer.ttl_secs = 0;
        assert!(!valid(&viewer, Some("host"), &fp));
    }

    fn restrict_to_tag(store: &HostStore, tag: &str) {
        store
            .change_peer_tag_policy(&tailnet_desk_protocol::PeerTagPolicy {
                network: "example.test".into(),
                dns_suffix: "example.ts.net".into(),
                tags: vec![tag.into()],
                ..Default::default()
            })
            .unwrap();
    }

    #[test]
    fn peer_tag_policy_resume_uses_current_membership_but_never_another_identity() {
        let Temp(store) = &Temp::new();
        store.set_remember_policy(true).unwrap();
        let session = enroll(store, "viewer", true);
        let now = START + 400;
        let id = store.device_access(now).unwrap().devices[0].id.clone();
        restrict_to_tag(store, "tag:office");
        let mut current = peer("viewer", now);
        assert!(!session.permits_resume_for(&current, now));
        current.tags.push("tag:office".into());
        assert!(!session.permits_resume(now));
        assert!(session.permits_resume_for(&current, now));
        assert!(session.view_only());
        let expired = now + current.ttl_secs;
        assert!(!session.permits_resume_for(&current, expired));
        let reconnect = DeviceAttempt::prepare(
            store.clone(),
            &current,
            Some("host"),
            &"f".repeat(64),
            true,
            now,
        )
        .unwrap();
        let secret = "a".repeat(64);
        assert!(reconnect.verify(Some(&secret), now).is_some());
        assert!(reconnect.verify(Some(&secret), expired).is_none());

        let mut wrong = current.clone();
        wrong.peer_id = "other".into();
        assert!(!session.permits_resume_for(&wrong, now));
        wrong.clone_from(&current);
        wrong.tailnet_name = "different.test".into();
        assert!(!session.permits_resume_for(&wrong, now));
        wrong.clone_from(&current);
        wrong.tailscale_ip = "100.64.1.3".parse().unwrap();
        assert!(!session.permits_resume_for(&wrong, now));
        wrong.clone_from(&current);
        wrong.dns_name = "viewer.other.ts.net".into();
        assert!(!session.permits_resume_for(&wrong, now));
        assert_eq!(session.grant_revoked(), Some(false));

        store.revoke_remembered_device(&id).unwrap();
        assert_eq!(session.grant_revoked(), Some(true));
        assert!(!session.permits_resume_for(&current, now));
    }

    #[test]
    fn peer_tag_policy_block_only_requires_fresh_evidence_even_for_untagged_grants() {
        let Temp(store) = &Temp::new();
        store.set_remember_policy(true).unwrap();
        let session = enroll(store, "viewer", true);
        let now = START + 31;
        let mut current = peer("viewer", now);
        let mut policy = tailnet_desk_protocol::PeerTagPolicy {
            network: current.tailnet_name.clone(),
            dns_suffix: current.tag_dns_suffix().into(),
            tags: vec!["tag:office".into()],
            blocked_tags: vec!["tag:guest".into()],
            inactive_tags: vec!["tag:office".into()],
            ..Default::default()
        };
        store.change_peer_tag_policy(&policy).unwrap();
        assert!(session.permits_resume_for(&current, now));
        let reconnect = attempt(store, "viewer", true, now);
        let proof = "a".repeat(64);
        assert!(reconnect.verify(Some(&proof), now).is_some());
        let expired = now + current.ttl_secs;
        assert!(!session.permits_resume_for(&current, expired));
        assert!(reconnect.verify(Some(&proof), expired).is_none());
        assert!(reconnect.offer(expired).is_none());

        current.tags.push("tag:guest".into());
        assert!(!session.permits_resume_for(&current, now));
        current.invalidate_tags();
        assert!(!session.permits_resume_for(&current, now));
        assert_eq!(session.grant_revoked(), Some(false));
        policy.inactive_tags.push("tag:guest".into());
        store.change_peer_tag_policy(&policy).unwrap();
        assert!(session.permits_resume_for(&current, now));
        assert!(session.view_only());
    }

    #[test]
    fn peer_tag_policy_expires_evidence_at_offer_issue_and_during_windows_sign_in() {
        let Temp(store) = &Temp::new();
        store.set_remember_policy(true).unwrap();
        restrict_to_tag(store, "tag:office");
        let mut original = peer("viewer", START);
        original.tags.push("tag:office".into());
        let fp = "f".repeat(64);
        let prepare = || {
            DeviceAttempt::prepare(store.clone(), &original, Some("host"), &fp, true, START)
                .unwrap()
        };
        let before_login = || {
            WinlogonAttempt::prepare(store.clone(), &original, Some("host"), &fp, true, START)
                .unwrap()
        };
        let deferred = || {
            before_login()
                .authenticated(AuthMode::UnattendedPin, DesktopKind::Winlogon, START)
                .unwrap()
        };
        let now = START + original.ttl_secs;
        let session = DeviceSession::default();
        assert!(prepare().offer(now).is_none());
        assert!(before_login()
            .authenticated(AuthMode::UnattendedPin, DesktopKind::Winlogon, now)
            .is_none());
        assert!(prepare()
            .offer(START)
            .unwrap()
            .accept(&session, [1; 32], now)
            .is_none());
        assert!(deferred()
            .accept(&session, [2; 32], true, now, || Ok(DesktopKind::Default))
            .is_none());
        assert!(store.device_access(now).unwrap().devices.is_empty());

        let mut auth = DeviceAuth::new(AuthMode::HostApprovalPopup, true, Some(prepare()));
        let immediate = prepare().offer(START).unwrap();
        let login = before_login();
        let waiting = deferred();
        let mut current = peer("viewer", now);
        current.tags.push("tag:lab".into());
        restrict_to_tag(store, "tag:lab");
        assert_eq!(
            auth.approve(ApprovalDecision::AllowRemember),
            AuthStatus::Accepted
        );
        let (approved, offer) = auth.authenticated_client_for("viewer", &current, now);
        let offer = offer.unwrap();
        assert!(offer.matches_view(true));
        let mut impostor = current.clone();
        impostor.peer_id = "other".into();
        assert!(offer
            .accept_for(&approved, &impostor, [3; 32], now)
            .is_none());
        assert!(login
            .authenticated_for(
                AuthMode::UnattendedPin,
                DesktopKind::Winlogon,
                &current,
                now
            )
            .is_some());

        // Refreshing evidence cannot move the immediate offer's original deadline.
        assert_eq!(
            immediate.accept_for(&approved, &current, [4; 32], now),
            Some(END)
        );
        assert!(approved.view_only() && approved.permits_resume_for(&current, now));
        assert_eq!(
            waiting.accept_for(&session, &current, [5; 32], true, now, || {
                Ok(DesktopKind::Default)
            }),
            Some(now + DEVICE_GRANT_TTL_SECS)
        );
        assert!(session.view_only() && session.permits_resume_for(&current, now));
        assert_eq!(approved.grant_revoked(), Some(true));
    }

    #[test]
    fn peer_tag_policy_gates_pending_sign_ins_and_resume_without_erasing_grants() {
        use tailnet_desk_protocol::PeerTagPolicy;
        let Temp(store) = &Temp::new();
        store.set_remember_policy(true).unwrap();
        let lease = enroll(store, "viewer", false);
        let now = START + 31;
        let inflight = attempt(store, "viewer", false, now);
        let pending = attempt(store, "viewer", false, now).offer(now).unwrap();
        let winlogon_offer = deferred(store, now, false);
        let grants = store.device_access(now).unwrap().devices;
        assert_eq!(grants.len(), 1);
        let proof = "a".repeat(64);

        let reopened = HostStore::for_dir(store.dir().to_owned(), false);
        let mut policy = PeerTagPolicy {
            network: "example.test".into(),
            dns_suffix: "example.ts.net".into(),
            tags: vec!["tag:office".into()],
            ..Default::default()
        };
        let busy = store.invalidate_lock_for_test();
        reopened.change_peer_tag_policy(&policy).unwrap();
        drop(busy);
        assert_eq!(store.device_access(now).unwrap().peer_tag_policy, policy);
        assert_eq!(lease.resume_permission(now), Some(false));
        assert!(!inflight.can_reconnect());
        assert!(inflight.verify(Some(&proof), now).is_none());
        assert!(inflight.offer(now).is_none());
        let session = DeviceSession::default();
        assert!(pending.accept(&session, [1; 32], now).is_none());
        assert!(winlogon_offer
            .accept(&session, [2; 32], false, now, || Ok(DesktopKind::Default))
            .is_none());
        assert!(winlogon(store, now, false).is_none());

        // Only this new connection's verified tags count, not the identity
        // that originally earned the grant or its previous use.
        let prepare = |peer: &VerifiedPeer| {
            DeviceAttempt::prepare(
                reopened.clone(),
                peer,
                Some("host"),
                &"f".repeat(64),
                false,
                now,
            )
        };
        let mut viewer = peer("viewer", now);
        assert!(prepare(&viewer).is_none());
        viewer.tags.push("tag:office".into());
        viewer.dns_name = "viewer.other.ts.net".into();
        assert!(prepare(&viewer).is_none());
        viewer.dns_name = "viewer.example.ts.net".into();
        let allowed = prepare(&viewer).unwrap().verify(Some(&proof), now).unwrap();
        assert!(allowed.permits_resume(now));

        // A same-name tailnet with the same tags must not inherit an offer
        // or lease, even if the suffix changed while Windows was signing in.
        let pending = prepare(&viewer).unwrap().offer(now).unwrap();
        let deferred = WinlogonAttempt::prepare(
            reopened.clone(),
            &viewer,
            Some("host"),
            &"f".repeat(64),
            false,
            now,
        )
        .unwrap()
        .authenticated(AuthMode::UnattendedPin, DesktopKind::Winlogon, now)
        .unwrap();
        policy.dns_suffix = "other.ts.net".into();
        reopened.change_peer_tag_policy(&policy).unwrap();
        assert_eq!(allowed.resume_permission(now), Some(false));
        assert!(pending.accept(&session, [1; 32], now).is_none());
        assert!(deferred
            .accept(&session, [2; 32], false, now, || Ok(DesktopKind::Default))
            .is_none());

        policy.dns_suffix = "example.ts.net".into();
        reopened.change_peer_tag_policy(&policy).unwrap();
        viewer.tags.clear();
        assert!(prepare(&viewer).is_none());
        policy.tags = vec!["tag:other".into()];
        reopened.change_peer_tag_policy(&policy).unwrap();
        assert_eq!(allowed.resume_permission(now), Some(false));
        assert!(reopened.device_access(now).unwrap().devices == grants);
        fs::write(
            store.dir().join(super::super::peer_policy::FILE),
            b"damaged",
        )
        .unwrap();
        assert_eq!(allowed.resume_permission(now), None);
        assert!(!allowed.permits_resume(now));
    }

    #[test]
    fn targeted_revocation_is_immediate_including_inflight_and_resume() {
        let Temp(ref store) = Temp::new();
        store.set_remember_policy(true).unwrap();
        let first = enroll(store, "first", false);
        let second = enroll(store, "second", false);
        let inflight = attempt(store, "first", false, START + 31);
        let pending = attempt(store, "first", false, START + 31)
            .offer(START + 31)
            .unwrap();
        let id = store.device_access(START + 32).unwrap().devices[0]
            .id
            .clone();
        store.revoke_remembered_device(&id).unwrap();
        assert!(!first.permits_resume(START + 33));
        assert!(second.permits_resume(START + 33));
        assert!(inflight.verify(Some(&"a".repeat(64)), START + 33).is_none());
        assert!(pending
            .accept(&DeviceSession::default(), [1; 32], START + 33)
            .is_none());
        assert_eq!(store.device_access(START + 33).unwrap().devices.len(), 1);
        store.set_remember_policy(false).unwrap();
        store.set_remember_policy(true).unwrap();
        assert!(!second.permits_resume(START + 34));
        assert!(!attempt(store, "second", false, START + 34).can_reconnect());
    }

    #[test]
    fn policy_changes_invalidate_pending_offers_and_unreadable_storage_fails_closed() {
        let Temp(ref store) = Temp::new();
        store.set_remember_policy(true).unwrap();
        let lease = enroll(store, "viewer", false);
        let pending = attempt(store, "viewer", false, START + 31);
        let guard = store.invalidate_device_grants().unwrap();
        assert!(DeviceAttempt::prepare(
            store.clone(),
            &peer("viewer", START),
            Some("host"),
            &"f".repeat(64),
            false,
            START
        )
        .is_none());
        assert!(!lease.permits_resume(START + 32));
        drop(guard);
        assert!(pending.offer(START + 32).is_none());
        assert!(store.device_access(START + 32).unwrap().enabled);
        let stale = attempt(store, "viewer", false, START).offer(START).unwrap();
        assert!(stale
            .accept(&DeviceSession::default(), [1; 32], END)
            .is_none());
        fs::write(store.dir().join(FILE), b"invalid").unwrap();
        assert!(store.device_access(START).is_err());
        assert!(DeviceAttempt::prepare(
            store.clone(),
            &peer("viewer", START),
            Some("host"),
            &"f".repeat(64),
            false,
            START
        )
        .is_none());
        store.set_remember_policy(false).unwrap();
        assert!(!store.device_access(START).unwrap().enabled);
    }
}
