//! The launcher sees only policy, opaque revocation IDs, permissions and expiry.
//! The random proof never crosses IPC, enters preferences or becomes a PIN.
use crate::{
    commands::{host_changed, main_only},
    host::bridge,
    state::{now_unix, AppState, Session, R},
    storage,
};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fmt::Write,
    fs,
    io::{ErrorKind, Read},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tailnet_desk_protocol::{
    AuthMode, DesktopKind, DeviceAccess, ServiceIpcRequest, WireMessage, DEVICE_GRANT_TTL_SECS,
    EXT_REMEMBER_DEVICE,
};
use tailnet_desk_service::{device_digest, DeviceChangeGuard, HostStore};
use tailnet_desk_tailnet::{TailnetStatus, VerifiedPeer};
use tauri::{AppHandle, State, WebviewWindow};
use tokio::{sync::oneshot, time::timeout};
use windows::{
    core::HSTRING,
    Win32::Storage::FileSystem::{
        MoveFileExW, DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_GENERIC_READ, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    },
};
use zeroize::{Zeroize, Zeroizing};

pub(crate) const REAUTHENTICATE: &str =
    "[td:auth.rememberExpired] Device access unavailable. Authenticate again.";
const UNAVAILABLE: &str = "[td:auth.rememberUnavailable] Device access unavailable";
const CLOCK_SKEW_SECS: u64 = 60;
const CONSENT_WAIT: Duration = Duration::from_secs(4);
const MAX_CREDENTIAL_BYTES: u64 = 8192;
// One pending grant per pin. Forgetting cancels a pending write even if the host
// accepts it later. Never hold this lock while waiting for a network response.
static VIEWER_STORE: LazyLock<Mutex<ViewerStore>> = LazyLock::new(Mutex::default);

#[derive(Default)]
struct ViewerStore {
    pending: BTreeMap<PathBuf, PathBuf>,
    displayed: BTreeMap<PathBuf, CredentialDisplay>,
}

struct CredentialDisplay {
    viewer_key: String,
    file: FileStamp,
    pin: FileStamp,
    view_only: bool,
    expires_at_unix: u64,
}

#[derive(PartialEq, Eq)]
struct FileStamp(u64, u64, u64);

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let m = fs::symlink_metadata(path).ok()?;
    (m.is_file() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0)
        .then(|| FileStamp(m.creation_time(), m.last_write_time(), m.len()))
}

#[derive(Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeviceAccessDto {
    host: Option<DeviceAccess>,
    remembered: Vec<SavedDevice>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SavedDevice {
    id: String,
    peer_id: String,
    peer_name: String,
    view_only: bool,
    expires_at_unix: u64,
}

pub(crate) fn local_store(app: &AppHandle) -> R<HostStore> {
    // Preserve the user host's display cache between launcher snapshots.
    static LOCAL: Mutex<Option<HostStore>> = Mutex::new(None);
    let dir = storage::directory(app)?;
    let mut local = LOCAL.lock().map_err(|_| UNAVAILABLE)?;
    if let Some(store) = local.as_ref().filter(|store| store.dir() == dir) {
        return Ok(store.clone());
    }
    let store = HostStore::for_dir(dir, false);
    *local = Some(store.clone());
    Ok(store)
}

pub(crate) fn invalidate_local(app: &AppHandle) -> R<DeviceChangeGuard> {
    local_store(app)?
        .invalidate_device_grants()
        .map_err(|_| UNAVAILABLE.into())
}

pub(crate) fn snapshot(
    app: &AppHandle,
    status: &TailnetStatus,
    service: R<Option<(bridge::Snapshot, bool)>>,
) -> DeviceAccessDto {
    let Ok(now) = now_unix() else {
        return DeviceAccessDto::default();
    };
    let host = match service {
        Ok(Some((snapshot, _))) => snapshot.device_access,
        Ok(None) => local_store(app)
            .ok()
            .and_then(|s| s.device_access(now).ok()),
        Err(_) => None,
    };
    let remembered = storage::directory(app)
        .map(|dir| saved_devices(&dir, status, now))
        .unwrap_or_default();
    DeviceAccessDto { host, remembered }
}

fn mutate_policy(app: &AppHandle, request: ServiceIpcRequest) -> R<DeviceAccess> {
    if let Some((snapshot, ok)) = bridge::run(app, |_| Some(request.clone()))? {
        return snapshot
            .device_access
            .filter(|_| ok)
            .ok_or_else(|| UNAVAILABLE.into());
    }
    let store = local_store(app)?;
    match request {
        ServiceIpcRequest::SetRememberPolicy { enabled } => store.set_remember_policy(enabled),
        ServiceIpcRequest::RevokeRememberedDevice { id } => store.revoke_remembered_device(&id),
        _ => return Err(UNAVAILABLE.into()),
    }
    .map_err(|_| UNAVAILABLE)?;
    host_changed(app);
    store
        .device_access(now_unix()?)
        .map_err(|_| UNAVAILABLE.into())
}

#[tauri::command]
pub(crate) async fn set_remember_policy(
    app: AppHandle,
    window: WebviewWindow,
    enabled: bool,
) -> R<DeviceAccess> {
    crate::transport::blocking(move || {
        main_only(&window)?;
        mutate_policy(&app, ServiceIpcRequest::SetRememberPolicy { enabled })
    })
    .await
}

#[tauri::command]
pub(crate) async fn revoke_remembered_device(
    app: AppHandle,
    window: WebviewWindow,
    id: String,
) -> R<DeviceAccess> {
    crate::transport::blocking(move || {
        main_only(&window)?;
        if id.len() != 32 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(UNAVAILABLE.into());
        }
        mutate_policy(&app, ServiceIpcRequest::RevokeRememberedDevice { id })
    })
    .await
}

#[derive(Serialize, Deserialize)]
struct Credential {
    host_key: String,
    viewer_key: String,
    fingerprint: String,
    view_only: bool,
    expires_at_unix: u64,
    proof: String,
}

impl Drop for Credential {
    fn drop(&mut self) {
        self.proof.zeroize();
    }
}

fn reasonable_expiry(now: u64, until: u64) -> bool {
    until > now && until - now <= DEVICE_GRANT_TTL_SECS
}

// Only tolerate skew when receiving a fresh offer. The host must echo its
// original deadline. Consent, reconnects and disk reads cannot refresh it.
fn offer_deadline(now: u64, host_until: u64) -> Option<u64> {
    let limit = now.checked_add(DEVICE_GRANT_TTL_SECS)?;
    (host_until > now && host_until <= limit.saturating_add(CLOCK_SKEW_SECS))
        .then_some(host_until.min(limit))
}

fn read_record(path: &Path, replacing: bool) -> R<Option<Vec<u8>>> {
    // Check delete access up front so a locked destination fails before the
    // host receives a replacement digest. Never follow a reparse point.
    let mut options = fs::OpenOptions::new();
    options
        .access_mode(FILE_GENERIC_READ.0 | if replacing { DELETE.0 } else { 0 })
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(UNAVAILABLE.into()),
    };
    let meta = file.metadata().map_err(|_| UNAVAILABLE)?;
    if !meta.is_file()
        || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
        || (replacing && meta.permissions().readonly())
        || meta.len() > MAX_CREDENTIAL_BYTES
    {
        return Err(UNAVAILABLE.into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_CREDENTIAL_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| UNAVAILABLE)?;
    if bytes.len() as u64 > MAX_CREDENTIAL_BYTES {
        return Err(UNAVAILABLE.into());
    }
    Ok(Some(bytes))
}

impl Credential {
    fn generate(offer: ViewerOffer) -> R<Self> {
        let mut bytes = Zeroizing::new([0u8; 32]);
        OsRng.try_fill_bytes(&mut *bytes).map_err(|_| UNAVAILABLE)?;
        let mut proof = String::with_capacity(64);
        for byte in bytes.iter() {
            write!(&mut proof, "{byte:02x}").map_err(|_| UNAVAILABLE)?;
        }
        Ok(Self {
            host_key: offer.host_key,
            viewer_key: offer.viewer_key,
            fingerprint: offer.fingerprint,
            view_only: offer.view_only,
            expires_at_unix: offer.expires_at_unix,
            proof,
        })
    }

    fn load(pin: &Path, host_key: &str, viewer_key: &str, now: u64) -> Option<Self> {
        let _gate = VIEWER_STORE.lock().ok()?;
        Self::load_locked(pin, host_key, viewer_key, now)
    }

    fn load_locked(pin: &Path, host_key: &str, viewer_key: &str, now: u64) -> Option<Self> {
        let mut cipher = read_record(&pin.with_extension("remember"), false).ok()??;
        let plain = storage::protect(&mut cipher, false).ok()?;
        let value: Self = serde_json::from_slice(&plain).ok()?;
        (value.host_key == host_key
            && value.viewer_key == viewer_key
            && reasonable_expiry(now, value.expires_at_unix)
            && value.proof.len() == 64
            && value.proof.bytes().all(|b| b.is_ascii_hexdigit())
            && fs::read_to_string(pin).ok()? == value.fingerprint)
            .then_some(value)
    }

    fn prepare(&self, dir: &Path, host_until: u64, now: u64) -> R<PreparedCredential> {
        if !reasonable_expiry(now, self.expires_at_unix)
            || host_until < self.expires_at_unix
            || host_until - self.expires_at_unix > CLOCK_SKEW_SECS
        {
            return Err(UNAVAILABLE.into());
        }
        let mut plain = Zeroizing::new(serde_json::to_vec(self).map_err(|_| UNAVAILABLE)?);
        let cipher = storage::protect(&mut plain, true).map_err(|_| UNAVAILABLE)?;
        let pin = dir.join(format!("peer-{}.sha256", self.host_key));
        let mut store = VIEWER_STORE.lock().map_err(|_| UNAVAILABLE)?;
        if store.pending.contains_key(&pin)
            || fs::read_to_string(&pin).map_err(|_| UNAVAILABLE)? != self.fingerprint
        {
            return Err(UNAVAILABLE.into());
        }
        let previous = read_record(&pin.with_extension("remember"), true)?;
        let pending = pin.with_extension(format!("{:032x}.pending", rand::random::<u128>()));
        // save() flushes the ciphertext and performs a same-directory rename.
        // The prior record remains the only active one until the host confirms.
        storage::save(&pending, &cipher).map_err(|_| UNAVAILABLE)?;
        store.pending.insert(pin.clone(), pending.clone());
        drop(store);
        let prepared = PreparedCredential {
            pin,
            pending,
            previous,
            cipher,
            fingerprint: self.fingerprint.clone(),
            expires_at_unix: self.expires_at_unix,
            host_until,
            view_only: self.view_only,
        };
        let mut disk = read_record(&prepared.pending, true)?.ok_or(UNAVAILABLE)?;
        if disk != *prepared.cipher
            || storage::protect(&mut disk, false).map_err(|_| UNAVAILABLE)? != plain
        {
            return Err(UNAVAILABLE.into());
        }
        Ok(prepared)
    }
}

struct PreparedCredential {
    pin: PathBuf,
    pending: PathBuf,
    previous: Option<Vec<u8>>,
    cipher: Zeroizing<Vec<u8>>,
    fingerprint: String,
    expires_at_unix: u64,
    host_until: u64,
    view_only: bool,
}

impl PreparedCredential {
    fn commit(self, accepted: Option<u64>, now: u64) -> R<u64> {
        let mut store = VIEWER_STORE.lock().map_err(|_| UNAVAILABLE)?;
        let path = self.pin.with_extension("remember");
        if accepted != Some(self.host_until)
            || !reasonable_expiry(now, self.expires_at_unix)
            || store.pending.get(&self.pin) != Some(&self.pending)
            || fs::read_to_string(&self.pin).map_err(|_| UNAVAILABLE)? != self.fingerprint
            || read_record(&path, true)? != self.previous
            || read_record(&self.pending, true)?.as_deref() != Some(self.cipher.as_slice())
        {
            return Err(UNAVAILABLE.into());
        }
        // SAFETY: Both paths are owned, same-directory files. The previous
        // ciphertext stays intact if the atomic replacement fails.
        unsafe {
            MoveFileExW(
                &HSTRING::from(self.pending.as_os_str()),
                &HSTRING::from(path.as_os_str()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        }
        .map_err(|_| UNAVAILABLE)?;
        store.displayed.remove(&self.pin);
        Ok(self.expires_at_unix)
    }
}

impl Drop for PreparedCredential {
    fn drop(&mut self) {
        if let Ok(mut store) = VIEWER_STORE.lock() {
            if store.pending.get(&self.pin) == Some(&self.pending) {
                store.pending.remove(&self.pin);
            }
        }
        // On success the pending path has already been renamed.
        let _ = fs::remove_file(&self.pending);
    }
}

fn saved_devices(dir: &Path, status: &TailnetStatus, now: u64) -> Vec<SavedDevice> {
    // Evict missing peers on each refresh. Acquire the credential gate one peer
    // at a time so a large tailnet cannot stall an unrelated approval.
    let Ok(mut previous) = VIEWER_STORE
        .lock()
        .map(|mut store| std::mem::take(&mut store.displayed))
    else {
        return Vec::new();
    };
    if !status.running {
        return Vec::new();
    }
    let (Some(network), Some(local)) = (
        status.tailnet_name.as_deref(),
        status.self_peer_id.as_deref(),
    ) else {
        return Vec::new();
    };
    let viewer_key = storage::key(network, local);
    status
        .peers
        .iter()
        .filter_map(|peer| {
            let id = storage::key(network, &peer.peer_id);
            let pin = dir.join(format!("peer-{id}.sha256"));
            let mut store = VIEWER_STORE.lock().ok()?;
            let file = file_stamp(&pin.with_extension("remember"))?;
            let pin_stamp = file_stamp(&pin)?;
            let display = match previous.remove(&pin).filter(|v| {
                v.viewer_key == viewer_key
                    && v.file == file
                    && v.pin == pin_stamp
                    && reasonable_expiry(now, v.expires_at_unix)
            }) {
                Some(cached) => cached,
                None => {
                    let credential = Credential::load_locked(&pin, &id, &viewer_key, now)?;
                    CredentialDisplay {
                        viewer_key: viewer_key.clone(),
                        file,
                        pin: pin_stamp,
                        view_only: credential.view_only,
                        expires_at_unix: credential.expires_at_unix,
                    }
                }
            };
            let item = SavedDevice {
                id,
                peer_id: peer.peer_id.clone(),
                peer_name: peer.host_name.clone(),
                view_only: display.view_only,
                expires_at_unix: display.expires_at_unix,
            };
            store.displayed.insert(pin, display);
            Some(item)
        })
        .collect()
}

pub(crate) fn remove_for_pin(pin: &Path) -> R<bool> {
    let mut store = VIEWER_STORE.lock().map_err(|_| UNAVAILABLE)?;
    store.pending.remove(pin);
    store.displayed.remove(pin);
    match fs::remove_file(pin.with_extension("remember")) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(UNAVAILABLE.into()),
    }
}

#[tauri::command]
pub(crate) async fn forget_device(app: AppHandle, window: WebviewWindow, id: String) -> R<bool> {
    crate::transport::blocking(move || {
        main_only(&window)?;
        if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(UNAVAILABLE.into());
        }
        remove_for_pin(&storage::directory(&app)?.join(format!("peer-{id}.sha256")))
    })
    .await
}

pub(crate) fn proof(
    pin: &Path,
    peer: &VerifiedPeer,
    local_id: Option<&str>,
    fingerprint: &str,
    view_only: bool,
    now: u64,
) -> R<(Zeroizing<String>, bool)> {
    let host_key = storage::key(&peer.tailnet_name, &peer.peer_id);
    let viewer_key = storage::key(&peer.tailnet_name, local_id.ok_or(REAUTHENTICATE)?);
    let mut credential = Credential::load(pin, &host_key, &viewer_key, now)
        .filter(|v| v.fingerprint == fingerprint && (!v.view_only || view_only))
        .ok_or(REAUTHENTICATE)?;
    Ok((
        Zeroizing::new(std::mem::take(&mut credential.proof)),
        credential.view_only,
    ))
}

struct ViewerOffer {
    host_until: u64,
    host_key: String,
    viewer_key: String,
    fingerprint: String,
    expires_at_unix: u64,
    view_only: bool,
}

#[derive(Default)]
pub(crate) struct ViewerAccess {
    pub view_only: bool,
    offer: Option<ViewerOffer>,
    pending: Option<PendingConsent>,
}

struct PendingConsent {
    reply: oneshot::Sender<Option<u64>>,
    pin: PathBuf,
    staging: PathBuf,
    view_only: bool,
    deadline: Instant,
    dispatched: bool,
}

impl PendingConsent {
    fn dispatch(&mut self, view_only: bool) -> bool {
        if self.dispatched
            || self.view_only != view_only
            || self.reply.is_closed()
            || self.deadline <= Instant::now()
            || !VIEWER_STORE
                .lock()
                .is_ok_and(|store| store.pending.get(&self.pin) == Some(&self.staging))
        {
            return false;
        }
        self.dispatched = true;
        true
    }
}

// A clipboard or file message ahead of consent can outlive the waiting UI.
// Do not rotate the host grant for an abandoned staging file.
pub(crate) fn dispatch(session: &mut Session) -> bool {
    if eligible(session)
        && session
            .remember
            .pending
            .as_mut()
            .is_some_and(|pending| pending.dispatch(session.info.view_only))
    {
        return true;
    }
    session.remember.pending = None;
    false
}

impl ViewerAccess {
    pub(crate) fn set_offer(
        &mut self,
        mode: AuthMode,
        peer: &VerifiedPeer,
        local_id: Option<&str>,
        fingerprint: &str,
        host_until: u64,
        view_only: bool,
    ) {
        let Some(local) = local_id else { return };
        if !matches!(mode, AuthMode::UnattendedPin | AuthMode::HostApprovalPopup) {
            return;
        }
        let Some(expires_at_unix) = now_unix()
            .ok()
            .and_then(|now| offer_deadline(now, host_until))
        else {
            return;
        };
        self.view_only |= mode == AuthMode::HostApprovalPopup && view_only;
        self.offer = Some(ViewerOffer {
            host_until,
            host_key: storage::key(&peer.tailnet_name, &peer.peer_id),
            viewer_key: storage::key(&peer.tailnet_name, local),
            fingerprint: fingerprint.to_owned(),
            expires_at_unix,
            view_only,
        });
    }

    pub(crate) fn has_offer(&self) -> bool {
        self.offer.is_some()
    }

    pub(crate) fn complete(&mut self, expires_at_unix: Option<u64>) {
        if let Some(pending) = self.pending.take() {
            if pending.dispatched {
                let _ = pending.reply.send(expires_at_unix);
            }
        }
    }

    pub(crate) fn cancel_offer(&mut self) {
        self.offer = None;
        self.pending = None;
    }
}

fn eligible(session: &Session) -> bool {
    session.info.state == "connected"
        && session.info.active_desktop == DesktopKind::Default
        && !session.desktop_held.get()
        && !session.info.uipi_blocked
        && session
            .info
            .capabilities
            .iter()
            .any(|ext| ext == EXT_REMEMBER_DEVICE)
}

#[tauri::command]
pub(crate) fn get_device_access(
    state: State<'_, AppState>,
    window: WebviewWindow,
    session_id: String,
) -> R<Option<u64>> {
    main_only(&window)?;
    let inner = state.lock()?;
    let session = inner.viewer(&session_id)?;
    Ok(session
        .remember
        .offer
        .as_ref()
        .filter(|_| eligible(session))
        .map(|a| a.expires_at_unix))
}

#[tauri::command]
pub(crate) async fn remember_device(
    app: AppHandle,
    state: State<'_, AppState>,
    window: WebviewWindow,
    session_id: String,
    remember: bool,
) -> Result<Option<u64>, String> {
    main_only(&window)?;
    let (offer, sender) = {
        let mut inner = state.lock()?;
        let session = inner.viewers.get_mut(&session_id).ok_or(UNAVAILABLE)?;
        let offer = session.remember.offer.take();
        if !remember {
            return Ok(None);
        }
        let offer = offer
            .filter(|o| eligible(session) && o.view_only == session.info.view_only)
            .ok_or(UNAVAILABLE)?;
        (offer, session.sender.clone().ok_or(UNAVAILABLE)?)
    };
    // DPAPI and disk operations must finish before the host can replace a
    // grant. Do not hold the session lock while doing blocking I/O.
    let (prepared, digest) = crate::transport::blocking(move || {
        let dir = storage::directory(&app).map_err(|_| UNAVAILABLE)?;
        let host_until = offer.host_until;
        let credential = Credential::generate(offer)?;
        let prepared = credential.prepare(&dir, host_until, now_unix()?)?;
        Ok((prepared, device_digest(&credential.proof)))
    })
    .await?;
    let current = |session: &Session| {
        eligible(session)
            && session
                .sender
                .as_ref()
                .is_some_and(|tx| tx.same_channel(&sender))
    };
    let receiver = {
        let mut inner = state.lock()?;
        let session = inner.viewers.get_mut(&session_id).ok_or(UNAVAILABLE)?;
        if !current(session)
            || session.info.view_only != prepared.view_only
            || !reasonable_expiry(now_unix()?, prepared.expires_at_unix)
            || VIEWER_STORE
                .lock()
                .map_err(|_| UNAVAILABLE)?
                .pending
                .get(&prepared.pin)
                != Some(&prepared.pending)
        {
            return Err(UNAVAILABLE.into());
        }
        let (reply, receiver) = oneshot::channel();
        sender
            .try_send(WireMessage::RememberDevice { digest })
            .map_err(|_| UNAVAILABLE)?;
        session.remember.pending = Some(PendingConsent {
            reply,
            pin: prepared.pin.clone(),
            staging: prepared.pending.clone(),
            deadline: Instant::now() + CONSENT_WAIT,
            view_only: prepared.view_only,
            dispatched: false,
        });
        receiver
    };
    let accepted = timeout(CONSENT_WAIT, receiver)
        .await
        .map_err(|_| UNAVAILABLE)?
        .map_err(|_| UNAVAILABLE)?;
    {
        let mut inner = state.lock()?;
        let session = inner.viewers.get_mut(&session_id).ok_or(UNAVAILABLE)?;
        if accepted != Some(prepared.host_until) || !current(session) {
            return Err(UNAVAILABLE.into());
        }
        session.remember.view_only |= prepared.view_only;
    }
    crate::transport::blocking(move || prepared.commit(accepted, now_unix()?).map(Some)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tailnet_desk_tailnet::{ConnectionKind, PeerSummary};

    fn test_peer() -> VerifiedPeer {
        VerifiedPeer {
            peer_id: "host".into(),
            tailnet_name: "example.test".into(),
            tailscale_ip: "100.64.1.2".parse().unwrap(),
            host_name: "Example".into(),
            dns_name: String::new(),
            verified_at_unix: now_unix().unwrap(),
            ttl_secs: 300,
        }
    }

    fn test_status() -> TailnetStatus {
        let p = test_peer();
        TailnetStatus {
            installed: true,
            running: true,
            tailnet_name: Some(p.tailnet_name),
            self_ip: Some("100.64.1.1".into()),
            self_peer_id: Some("viewer".into()),
            self_host_name: Some("Viewer".into()),
            peers: vec![PeerSummary {
                peer_id: p.peer_id,
                host_name: p.host_name,
                dns_name: String::new(),
                tailscale_ip: p.tailscale_ip.to_string(),
                os: "Windows".into(),
                online: true,
                connection_kind: ConnectionKind::Direct,
                latency_ms: None,
                unattended_ready: false,
                screen_locked: false,
            }],
            warning: None,
        }
    }

    struct TestStore {
        dir: PathBuf,
        pin: PathBuf,
        record: PathBuf,
        now: u64,
        end: u64,
    }

    impl TestStore {
        fn new() -> Self {
            let dir = std::env::temp_dir()
                .join(format!("tnd-remember-ui-{:032x}", rand::random::<u128>()));
            fs::create_dir(&dir).unwrap();
            let pin = storage::pin_path(&dir, &test_peer());
            fs::write(&pin, "e".repeat(64)).unwrap();
            let record = pin.with_extension("remember");
            let now = now_unix().unwrap();
            Self {
                dir,
                pin,
                record,
                now,
                end: now + DEVICE_GRANT_TTL_SECS,
            }
        }

        fn credential(&self) -> Credential {
            let peer = test_peer();
            Credential::generate(ViewerOffer {
                host_key: storage::key(&peer.tailnet_name, &peer.peer_id),
                viewer_key: storage::key(&peer.tailnet_name, "viewer"),
                fingerprint: "e".repeat(64),
                view_only: true,
                expires_at_unix: self.end,
                host_until: self.end,
            })
            .unwrap()
        }

        fn stage(&self) -> R<PreparedCredential> {
            self.credential().prepare(&self.dir, self.end, self.now)
        }

        fn publish(&self) -> Vec<u8> {
            self.stage()
                .unwrap()
                .commit(Some(self.end), self.now)
                .unwrap();
            fs::read(&self.record).unwrap()
        }
    }

    impl Drop for TestStore {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn small_clock_skew_never_extends_either_deadline() {
        let store = TestStore::new();
        let now = store.now;
        let end = store.end;
        assert_eq!(offer_deadline(now, now), None);
        assert_eq!(offer_deadline(now, now - 1), None);
        assert_eq!(offer_deadline(now, end - 5), Some(end - 5));
        assert_eq!(offer_deadline(now, end), Some(end));
        assert_eq!(offer_deadline(now, end + 5), Some(end));
        assert_eq!(offer_deadline(now, end + CLOCK_SKEW_SECS), Some(end));
        assert_eq!(offer_deadline(now, end + CLOCK_SKEW_SECS + 1), None);
        assert_eq!(offer_deadline(u64::MAX - 1, u64::MAX), None);
        let host_until = end + 5;
        let value = store.credential();
        let stage = || value.prepare(&store.dir, host_until, now + 20).unwrap();
        assert!(stage().commit(Some(end), now + 21).is_err());
        assert!(!store.record.exists());
        assert_eq!(stage().commit(Some(host_until), now + 21).unwrap(), end);
        assert_eq!(
            saved_devices(&store.dir, &test_status(), end - 1)[0].expires_at_unix,
            end
        );
        assert!(saved_devices(&store.dir, &test_status(), end).is_empty());
        assert!(value.prepare(&store.dir, host_until, end).is_err());
    }

    #[test]
    fn destination_must_be_replaceable_before_sending_a_digest() {
        let store = TestStore::new();
        fs::create_dir(&store.record).unwrap();
        assert!(store.stage().is_err());
        fs::remove_dir(&store.record).unwrap();
        let original = store.publish();
        let locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&store.record)
            .unwrap();
        assert!(store.stage().is_err());
        drop(locked);
        fs::write(&store.pin, "f".repeat(64)).unwrap();
        assert!(store.stage().is_err());
        assert_eq!(fs::read(&store.record).unwrap(), original);
        assert_eq!(fs::read_dir(&store.dir).unwrap().count(), 2);
    }

    #[test]
    fn only_confirmed_grants_replace_previous_ciphertext() {
        let store = TestStore::new();
        let original = store.publish();
        let value = store.credential();
        let staged = value.prepare(&store.dir, store.end, store.now).unwrap();
        let pending_path = staged.pending.clone();
        let disk = fs::read(&pending_path).unwrap();
        assert!(!String::from_utf8_lossy(&disk).contains(&value.proof));
        assert_eq!(fs::read(&store.record).unwrap(), original);
        assert!(store.stage().is_err());
        drop(staged); // Dropped network response or timeout.
        assert!(!pending_path.exists());
        for (accepted, now) in [
            (None, store.now),
            (Some(store.end - 1), store.now),
            (Some(store.end), store.end),
        ] {
            let staged = store.stage().unwrap();
            let path = staged.pending.clone();
            assert!(staged.commit(accepted, now).is_err());
            assert!(!path.exists());
            assert_eq!(fs::read(&store.record).unwrap(), original);
        }
        let replacement = store.publish();
        assert_ne!(original, replacement);
        assert_eq!(fs::read_dir(&store.dir).unwrap().count(), 2);
    }

    #[test]
    fn stale_or_corrupted_staging_does_not_resurrect_forgotten_access() {
        let store = TestStore::new();
        let original = store.publish();
        let staged = store.stage().unwrap();
        fs::write(&staged.pending, b"modified").unwrap();
        assert!(staged.commit(Some(store.end), store.now).is_err());
        assert_eq!(fs::read(&store.record).unwrap(), original);

        let staged = store.stage().unwrap();
        fs::write(&store.pin, "f".repeat(64)).unwrap();
        assert!(staged.commit(Some(store.end), store.now).is_err());
        assert_eq!(fs::read(&store.record).unwrap(), original);
        fs::write(&store.pin, "e".repeat(64)).unwrap();

        let staged = store.stage().unwrap();
        fs::write(&store.record, b"newer").unwrap();
        assert!(staged.commit(Some(store.end), store.now).is_err());
        assert_eq!(fs::read(&store.record).unwrap(), b"newer");

        let staged = store.stage().unwrap();
        assert!(remove_for_pin(&store.pin).unwrap());
        assert!(staged.commit(Some(store.end), store.now).is_err());
        assert!(!store.record.exists());

        let staged = store.stage().unwrap();
        assert!(!remove_for_pin(&store.pin).unwrap());
        let next = store.stage().unwrap();
        assert!(staged.commit(Some(store.end), store.now).is_err());
        assert!(!store.record.exists());
        assert!(next.commit(Some(store.end), store.now).is_ok());
    }

    #[test]
    fn saved_list_follows_peer_identity_file_changes_and_expiration() {
        let store = TestStore::new();
        let original = store.publish();
        let mut status = test_status();
        let list = |s: &TailnetStatus| saved_devices(&store.dir, s, store.now);
        assert!(list(&status)[0].view_only);
        status.peers[0].host_name = "Renamed".into();
        assert_eq!(list(&status)[0].peer_name, "Renamed");
        status.running = false;
        assert!(list(&status).is_empty());
        status.running = true;
        assert_eq!(list(&status).len(), 1);
        status.self_peer_id = Some("different".into());
        assert!(list(&status).is_empty());
        status.self_peer_id = Some("viewer".into());
        assert_eq!(list(&status).len(), 1);
        fs::write(&store.pin, "invalid").unwrap();
        assert!(list(&status).is_empty());
        fs::write(&store.pin, "e".repeat(64)).unwrap();
        assert_eq!(list(&status).len(), 1);
        fs::write(&store.record, b"invalid").unwrap();
        assert!(proof(
            &store.pin,
            &test_peer(),
            Some("viewer"),
            &"e".repeat(64),
            true,
            store.now
        )
        .is_err());
        assert!(list(&status).is_empty());
        fs::write(&store.record, original).unwrap();
        assert!(list(&status)[0].view_only);
        let mut next = store.credential();
        next.view_only = false;
        next.prepare(&store.dir, store.end, store.now)
            .unwrap()
            .commit(Some(store.end), store.now)
            .unwrap();
        assert!(!list(&status)[0].view_only);
        assert!(saved_devices(&store.dir, &status, store.end).is_empty());
        assert_eq!(list(&status).len(), 1);
        assert!(remove_for_pin(&store.pin).unwrap());
        assert!(list(&status).is_empty());
    }

    #[test]
    fn protected_store_reloads_without_granting_other_devices_or_control() {
        let store = TestStore::new();
        let dir = store.dir.clone();
        let pin = store.pin.clone();
        let peer = test_peer();
        let fp = "e".repeat(64);
        let now = store.now;
        let end = store.end;
        let mut session = ViewerAccess::default();
        session.set_offer(
            AuthMode::HostApprovalPopup,
            &peer,
            Some("viewer"),
            &fp,
            end,
            true,
        );
        assert!(session.has_offer());
        let value = Credential::generate(session.offer.take().unwrap()).unwrap();
        assert_eq!(value.proof.len(), 64);
        assert!(!pin.with_extension("remember").exists());
        let prepared = value.prepare(&dir, end, now).unwrap();
        assert!(!pin.with_extension("remember").exists());
        assert!(prepared.pending.exists());
        assert_eq!(prepared.commit(Some(end), now).unwrap(), end);
        let saved = fs::read(pin.with_extension("remember")).unwrap();
        assert!(!String::from_utf8_lossy(&saved).contains(&value.proof));
        let mut status = test_status();
        let summary = saved_devices(&dir, &status, now);
        assert_eq!(summary.len(), 1);
        let json = serde_json::to_string(&summary).unwrap();
        for forbidden in [&*value.proof, &*fp, "proof", "fingerprint", "viewerKey"] {
            assert!(!json.contains(forbidden));
        }
        assert!(summary[0].view_only);
        assert_eq!(summary[0].expires_at_unix, end);
        let (restored, restricted) =
            proof(&pin, &peer, Some("viewer"), &fp, true, end - 1).unwrap();
        assert!(restricted && *restored == value.proof);
        assert!(proof(&pin, &peer, Some("viewer"), &fp, false, end - 1).is_err());
        assert!(proof(&pin, &peer, Some("viewer"), &fp, true, end).is_err());
        assert!(proof(&pin, &peer, Some("viewer"), &"b".repeat(64), true, now).is_err());
        assert!(proof(&pin, &peer, Some("other"), &fp, true, now).is_err());
        let mut other = peer.clone();
        other.tailnet_name = "other.test".into();
        assert!(proof(&pin, &other, Some("viewer"), &fp, true, now).is_err());
        other = peer.clone();
        other.peer_id = "other-host".into();
        assert!(proof(&pin, &other, Some("viewer"), &fp, true, now).is_err());
        assert!(saved_devices(&dir, &status, end).is_empty());
        status.self_peer_id = Some("other-viewer".into());
        assert!(saved_devices(&dir, &status, now).is_empty());
        fs::write(&pin, "a".repeat(64)).unwrap();
        assert!(proof(&pin, &peer, Some("viewer"), &fp, true, now).is_err());
        fs::write(&pin, &fp).unwrap();
        assert!(remove_for_pin(&pin).unwrap());
        assert!(!remove_for_pin(&pin).unwrap());
        assert!(pin.exists());
        assert!(proof(&pin, &peer, Some("viewer"), &fp, true, now).is_err());
    }

    #[test]
    fn queued_consent_requires_an_active_waiter_matching_scope_and_staging_file() {
        let fixture = TestStore::new();
        let prepared = fixture.stage().unwrap();
        let pending = || {
            let (reply, receiver) = oneshot::channel();
            (
                PendingConsent {
                    reply,
                    pin: prepared.pin.clone(),
                    staging: prepared.pending.clone(),
                    deadline: Instant::now() + CONSENT_WAIT,
                    view_only: true,
                    dispatched: false,
                },
                receiver,
            )
        };
        let (mut first, _rx) = pending();
        assert!(!first.dispatch(false));
        assert!(first.dispatch(true));
        assert!(!first.dispatch(true));
        let (mut stale, _rx) = pending();
        stale.deadline = Instant::now();
        assert!(!stale.dispatch(true));
        let (mut stopped, wait) = pending();
        drop(wait);
        assert!(!stopped.dispatch(true));
        let (mut forgotten, _rx) = pending();
        remove_for_pin(&prepared.pin).unwrap();
        assert!(!forgotten.dispatch(true));
    }

    #[test]
    fn eligible_only_after_explicit_new_auth_and_only_before_suspend() {
        let now = now_unix().unwrap();
        let peer = test_peer();
        let fp = "a".repeat(64);
        for (mode, viewer, expiry, eligible) in [
            (AuthMode::SessionResume, Some("viewer"), now + 60, false),
            (AuthMode::RememberedDevice, Some("viewer"), now + 60, false),
            (AuthMode::UnattendedPin, None, now + 60, false),
            (AuthMode::UnattendedPin, Some("viewer"), now, false),
            (
                AuthMode::UnattendedPin,
                Some("viewer"),
                now + DEVICE_GRANT_TTL_SECS + CLOCK_SKEW_SECS + 20,
                false,
            ),
            (AuthMode::UnattendedPin, Some("viewer"), now + 60, true),
            (AuthMode::HostApprovalPopup, Some("viewer"), now + 60, true),
        ] {
            let mut access = ViewerAccess::default();
            access.set_offer(mode, &peer, viewer, &fp, expiry, true);
            assert_eq!(access.has_offer(), eligible);
            access.cancel_offer();
            assert!(!access.has_offer());
        }
    }
}
