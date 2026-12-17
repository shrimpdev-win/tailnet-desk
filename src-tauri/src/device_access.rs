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
use std::{fmt::Write, fs, path::Path, sync::Mutex, time::Duration};
use tailnet_desk_protocol::{
    AuthMode, DesktopKind, DeviceAccess, ServiceIpcRequest, WireMessage, DEVICE_GRANT_TTL_SECS,
    EXT_REMEMBER_DEVICE,
};
use tailnet_desk_service::{device_digest, DeviceChangeGuard, HostStore};
use tailnet_desk_tailnet::{TailnetStatus, VerifiedPeer};
use tauri::{AppHandle, State, WebviewWindow};
use tokio::{sync::oneshot, time::timeout};
use zeroize::{Zeroize, Zeroizing};

pub(crate) const REAUTHENTICATE: &str =
    "[td:auth.rememberExpired] Device access unavailable. Authenticate again.";
const UNAVAILABLE: &str = "[td:auth.rememberUnavailable] Device access unavailable";
static VIEWER_STORE: Mutex<()> = Mutex::new(());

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
    Ok(HostStore::for_dir(storage::directory(app)?, false))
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

#[tauri::command(async)]
pub(crate) fn set_remember_policy(
    app: AppHandle,
    window: WebviewWindow,
    enabled: bool,
) -> R<DeviceAccess> {
    main_only(&window)?;
    mutate_policy(&app, ServiceIpcRequest::SetRememberPolicy { enabled })
}

#[tauri::command(async)]
pub(crate) fn revoke_remembered_device(
    app: AppHandle,
    window: WebviewWindow,
    id: String,
) -> R<DeviceAccess> {
    main_only(&window)?;
    if id.len() != 32 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(UNAVAILABLE.into());
    }
    mutate_policy(&app, ServiceIpcRequest::RevokeRememberedDevice { id })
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
        let path = pin.with_extension("remember");
        let metadata = fs::symlink_metadata(&path).ok()?;
        if !metadata.is_file() || metadata.len() > 8192 {
            return None;
        }
        let mut cipher = fs::read(path).ok()?;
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

    fn save(&self, dir: &Path, now: u64) -> R<()> {
        let _gate = VIEWER_STORE.lock().map_err(|_| UNAVAILABLE)?;
        let pin = dir.join(format!("peer-{}.sha256", self.host_key));
        if !reasonable_expiry(now, self.expires_at_unix)
            || fs::read_to_string(&pin).map_err(|_| UNAVAILABLE)? != self.fingerprint
        {
            return Err(UNAVAILABLE.into());
        }
        let mut plain = Zeroizing::new(serde_json::to_vec(self).map_err(|_| UNAVAILABLE)?);
        let cipher = storage::protect(&mut plain, true).map_err(|_| UNAVAILABLE)?;
        storage::save(&pin.with_extension("remember"), &cipher).map_err(|_| UNAVAILABLE.into())
    }
}

fn saved_devices(dir: &Path, status: &TailnetStatus, now: u64) -> Vec<SavedDevice> {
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
            let credential = Credential::load(&pin, &id, &viewer_key, now)?;
            Some(SavedDevice {
                id,
                peer_id: peer.peer_id.clone(),
                peer_name: peer.host_name.clone(),
                view_only: credential.view_only,
                expires_at_unix: credential.expires_at_unix,
            })
        })
        .collect()
}

pub(crate) fn remove_for_pin(pin: &Path) -> R<bool> {
    let _gate = VIEWER_STORE.lock().map_err(|_| UNAVAILABLE)?;
    match fs::remove_file(pin.with_extension("remember")) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(UNAVAILABLE.into()),
    }
}

#[tauri::command(async)]
pub(crate) fn forget_device(app: AppHandle, window: WebviewWindow, id: String) -> R<bool> {
    main_only(&window)?;
    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(UNAVAILABLE.into());
    }
    remove_for_pin(&storage::directory(&app)?.join(format!("peer-{id}.sha256")))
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
    reply: Option<oneshot::Sender<Option<u64>>>,
}

impl ViewerAccess {
    pub(crate) fn set_offer(
        &mut self,
        mode: AuthMode,
        peer: &VerifiedPeer,
        local_id: Option<&str>,
        fingerprint: &str,
        expires_at_unix: u64,
        view_only: bool,
    ) {
        let Some(local) = local_id else { return };
        if !matches!(mode, AuthMode::UnattendedPin | AuthMode::HostApprovalPopup)
            || !now_unix().is_ok_and(|now| reasonable_expiry(now, expires_at_unix))
        {
            return;
        }
        self.view_only |= mode == AuthMode::HostApprovalPopup && view_only;
        self.offer = Some(ViewerOffer {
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
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(expires_at_unix);
        }
    }

    pub(crate) fn cancel_offer(&mut self) {
        self.offer = None;
        self.reply = None;
    }
}

fn eligible(session: &Session) -> bool {
    session.info.state == "connected"
        && session.info.active_desktop == DesktopKind::Default
        && !session.desktop_held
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
    let (credential, receiver, sender) = {
        let mut inner = state.lock()?;
        let session = inner.viewers.get_mut(&session_id).ok_or(UNAVAILABLE)?;
        let offer = session.remember.offer.take();
        if !remember {
            return Ok(None);
        }
        let offer = offer
            .filter(|o| eligible(session) && o.view_only == session.info.view_only)
            .ok_or(UNAVAILABLE)?;
        let credential = Credential::generate(offer)?;
        let digest = device_digest(&credential.proof);
        let (reply, receiver) = oneshot::channel();
        let sender = session.sender.clone().ok_or(UNAVAILABLE)?;
        sender
            .try_send(WireMessage::RememberDevice { digest })
            .map_err(|_| UNAVAILABLE)?;
        session.remember.reply = Some(reply);
        (credential, receiver, sender)
    };
    let accepted = timeout(Duration::from_secs(4), receiver)
        .await
        .map_err(|_| UNAVAILABLE)?
        .map_err(|_| UNAVAILABLE)?;
    if accepted != Some(credential.expires_at_unix) {
        return Err(UNAVAILABLE.into());
    }
    {
        let mut inner = state.lock()?;
        let session = inner.viewers.get_mut(&session_id).ok_or(UNAVAILABLE)?;
        if !eligible(session)
            || !session
                .sender
                .as_ref()
                .is_some_and(|tx| tx.same_channel(&sender))
        {
            return Err(UNAVAILABLE.into());
        }
        session.remember.view_only = credential.view_only;
    }
    credential.save(&storage::directory(&app)?, now_unix()?)?;
    Ok(accepted)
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

    #[test]
    fn protected_store_reloads_without_granting_other_devices_or_control() {
        let dir =
            std::env::temp_dir().join(format!("tnd-remember-ui-{:032x}", rand::random::<u128>()));
        fs::create_dir(&dir).unwrap();
        let peer = test_peer();
        let pin = storage::pin_path(&dir, &peer);
        let fp = "e".repeat(64);
        fs::write(&pin, &fp).unwrap();
        let now = now_unix().unwrap();
        let end = now + DEVICE_GRANT_TTL_SECS;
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
        value.save(&dir, now).unwrap();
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
        fs::remove_dir_all(dir).unwrap();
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
                now + DEVICE_GRANT_TTL_SECS + 20,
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
