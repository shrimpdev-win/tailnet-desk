//! Shared by the user host and the SYSTEM worker. Their stores and DPAPI
//! principals are distinct. Only the viewer ever persists the random secret.
use super::{
    dpapi_protect, dpapi_unprotect, reject_reparse_point, verify_handle_not_reparse, File,
    HostStore, OpenOptions, OpenOptionsExt, ServiceError, FILE_FLAG_OPEN_REPARSE_POINT,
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
    ApprovalDecision, AuthMode, AuthStatus, DeviceAccess, RememberedDevice, DEVICE_GRANT_TTL_SECS,
};
use tailnet_desk_tailnet::VerifiedPeer;
use zeroize::Zeroizing;

const FILE: &str = "remembered-host.bin";
const LOCK: &str = "remembered-host.lock";
const RETIRED: &str = "remembered-host.revoked";
const MAX_DEVICES: usize = 32;

fn unavailable() -> ServiceError {
    ServiceError::AccessDenied("Device access unavailable".into())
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
    _file: File,
}

// This is the exact display DTO. Authentication, revocation and enrollment
// always read the protected book and resolve the current account themselves.
pub(super) struct DeviceList {
    stamp: ListStamp,
    sampled: u64,
    refresh_at: u64,
    display: DeviceAccess,
    reauthorize: bool,
}

impl std::fmt::Debug for DeviceList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeviceList")
    }
}

#[derive(PartialEq, Eq)]
struct ListStamp {
    file: Option<(u64, u64, u64)>,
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
            .map_err(|_| unavailable())?;
        verify_handle_not_reparse(&file)?;
        if self.apply_system_dacl {
            super::verify_owner(&file)?;
        }
        // Never block an authentication or the service control thread on a
        // lock held by another process. A busy store cannot bypass approval.
        file.try_lock().map_err(|_| unavailable())?;
        Ok(DeviceChangeGuard { _file: file })
    }

    pub fn device_reset_pending(&self) -> Result<bool, ServiceError> {
        let _dir = self.pin_dir()?;
        let flag = self.dir.join(RETIRED);
        reject_reparse_point(&flag)?;
        flag.try_exists().map_err(|_| unavailable())
    }

    fn device_book(&self) -> Result<Book, ServiceError> {
        if self.device_reset_pending()? {
            return Err(unavailable());
        }
        self.read_device_book()
    }

    fn read_device_book(&self) -> Result<Book, ServiceError> {
        let Some(mut cipher) = self.read_file(FILE)? else {
            return Ok(Book::default());
        };
        if cipher.len() > 256 * 1024 {
            return Err(unavailable());
        }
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
            _ => return Err(unavailable()),
        };
        Ok(ListStamp {
            file,
            console: crate::desktop::query_active_console_session_id(),
            epoch: crate::helper::EPOCH.load(Ordering::Acquire),
            #[cfg(test)]
            simulated: tests::CONSOLE.get(),
        })
    }

    pub fn device_access(&self, now: u64) -> Result<DeviceAccess, ServiceError> {
        self.device_access_with_notice(now)
            .map(|(display, _)| display)
    }

    pub(crate) fn device_access_with_notice(
        &self,
        now: u64,
    ) -> Result<(DeviceAccess, bool), ServiceError> {
        let mut cache = self.device_list.lock().map_err(|_| unavailable())?;
        let previous = cache.take();
        let stamp = self.list_stamp()?;
        if let Some(list) =
            previous.filter(|v| v.stamp == stamp && v.sampled <= now && now < v.refresh_at)
        {
            let display = (list.display.clone(), list.reauthorize);
            *cache = Some(list);
            return Ok(display);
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
        let display = DeviceAccess {
            enabled: book.enabled,
            devices: book
                .grants
                .into_iter()
                .filter(|g| book.enabled && g.binding.account == account && g.valid_at(now))
                .map(|g| g.summary)
                .collect(),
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
        });
        Ok((display, reauthorize))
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
        })
    }

    pub fn invalidate_device_grants(&self) -> Result<DeviceChangeGuard, ServiceError> {
        let guard = self.lock_devices()?;
        if self.read_file(FILE)?.is_some() {
            let book = self.read_device_book().unwrap_or_default();
            // Rotate even an empty policy. A consent prompt may still be open.
            self.save_device_book(&Book {
                enabled: book.enabled,
                generation: random_id()?,
                grants: Vec::new(),
            })?;
        }
        if self.device_reset_pending()? {
            self.remove_verified(RETIRED).map_err(|_| unavailable())?;
        }
        Ok(guard)
    }

    /// Called after the listener stops. If another process still owns the book,
    /// invalidate every proof with a durable fence, including across restarts.
    pub fn retire_after_stop(&self) -> Result<(), ServiceError> {
        if self.invalidate_device_grants().is_err() {
            self.write_atomic(RETIRED, b"1")?;
        }
        Ok(())
    }

    pub fn finish_device_reset(&self) -> Result<(), ServiceError> {
        if self.device_reset_pending()? {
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
}

/// Created only for a negotiated connection on the normal interactive desktop.
/// The epoch is captured before the user sees an approval prompt.
pub struct DeviceAttempt {
    store: HostStore,
    binding: Binding,
    generation: String,
    peer_name: String,
    peer_ip: String,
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
        let _guard = store.lock_devices().ok()?;
        let book = store.device_book().ok()?;
        if !book.enabled {
            return None;
        }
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
            peer_name: peer.host_name.chars().take(128).collect(),
            peer_ip: peer.tailscale_ip.to_string(),
            view_only,
            candidate_id,
        })
    }

    // Re-read the console account at each decision. It can change during a
    // prompt or handshake, even while a worker still holds a valid store.
    fn same_account(&self) -> bool {
        self.store.worker_account() == Some(self.binding.account)
    }

    pub fn can_reconnect(&self) -> bool {
        self.candidate_id.is_some() && self.same_account()
    }

    pub fn verify(&self, secret: Option<&str>, now: u64) -> Option<DeviceSession> {
        let secret =
            secret.filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))?;
        let expected = self.candidate_id.as_ref()?;
        let _guard = self.store.lock_devices().ok()?;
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
        let _guard = self.store.lock_devices().ok()?;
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
            .is_some_and(DeviceAttempt::same_account)
    }

    pub fn approve(&mut self, decision: ApprovalDecision) -> AuthStatus {
        if self.mode != AuthMode::HostApprovalPopup || decision == ApprovalDecision::Denied {
            return AuthStatus::Rejected;
        }
        self.approved = decision == ApprovalDecision::AllowRemember && self.can_remember();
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
        let offer = if self.approved || self.mode == AuthMode::UnattendedPin {
            self.attempt.and_then(|a| a.offer(now))
        } else {
            None
        };
        (self.session, offer)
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
        let _guard = a.store.lock_devices().ok()?;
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
            peer_name: a.peer_name.clone(),
            peer_ip: a.peer_ip.clone(),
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
    id: String,
    view_only: bool,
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
                id: grant.id.clone(),
                view_only: grant.view_only,
            })
            .ok()
    }

    pub fn view_only(&self) -> bool {
        self.view_only_limit || self.lease.get().is_some_and(|l| l.view_only)
    }

    pub fn permits_resume(&self, now: u64) -> bool {
        self.resume_permission(now) == Some(true)
    }

    // None means the console cannot be observed. Never grant access in this
    // state, but leave a still-valid single-use proof available for a retry.
    pub(crate) fn resume_permission(&self, now: u64) -> Option<bool> {
        let Some(lease) = self.lease.get() else {
            return Some(true);
        };
        let Ok(_guard) = lease.store.lock_devices() else {
            return Some(false);
        };
        if !lease.store.device_book().is_ok_and(|book| {
            book.find(&lease.binding, lease.view_only, now)
                .is_some_and(|g| g.summary.id == lease.id)
        }) {
            return Some(false);
        }
        lease
            .store
            .worker_account()
            .map(|account| account == lease.binding.account)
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
            dns_name: String::new(),
            verified_at_unix: now,
            ttl_secs: 300,
        }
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
        console.switch(Some(USER_B));
        assert_eq!(session.resume_permission(START + 11), Some(false));
        console.switch(Some(USER_A));
        assert_eq!(session.resume_permission(START + 12), Some(true));
        assert_eq!(session.resume_permission(END + 1), Some(false));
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
