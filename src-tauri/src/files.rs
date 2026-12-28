//! Session-bound control messages, with a separate pinned TLS stream per file.
pub(crate) mod copied;
mod disk;
mod history;
pub(crate) mod host_pick;
pub(crate) mod inbox;
mod picker;
mod reveal;
pub(crate) use reveal::{handle_remote_hand_off, handle_remote_reveal, HandOff};

use crate::{
    state::{host_mode_permitted, now_unix, AppState, Inner, Session, UiPreferencesDto, R},
    transport::{blocking, packet, verify_binding, write, Packet},
};
use disk::{Downloads, Partial, Root};
use history::TransferHistory;
use rand::{rngs::OsRng, RngCore};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    cell::Cell,
    collections::HashMap,
    future::Future,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::{Duration, Instant},
};
use tailnet_desk_input::Win32ClipboardBridge;
use tailnet_desk_protocol::{
    decode_file_chunk_ref, encode_file_chunk, sanitize_transfer_filename, transfer_reason,
    DesktopKind, EffectiveInboundPolicy, PeerTagPolicy, WireMessage, EXT_FILE_TRANSFER,
    FILE_CHUNK_SIZE, MAX_FILE_TRANSFER_BYTES,
};
use tailnet_desk_service::{query_active_input_desktop, HostStore};
use tailnet_desk_tailnet::{
    CliTailscaleClient, TailnetError, TailnetTlsClient, TailnetTlsStream, TailscaleClient,
    VerifiedPeer,
};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore},
    time::{timeout, timeout_at},
};
use zeroize::Zeroizing;

const IDLE: Duration = Duration::from_secs(30);
// A peer that has all the data still writes it to its disk before it answers. Slow disks
// save at least this many bytes in a second.
const SAVE_RATE: u64 = 16 * 1024 * 1024;
const CONTROL_TIMEOUT: Duration = Duration::from_secs(3);
// The peer may have all the data and did not say whether it saved the file.
const UNCONFIRMED: &str = "Completion unconfirmed";
// How much later than the closed stream the peer's reason may arrive.
const REASON_WAIT: Duration = Duration::from_secs(2);
const MAX_ACTIVE: usize = 8;
const TRANSFER_BUSY: &str = "File transfer busy";
// Match the service host's concurrent receive limit across picker and drop jobs.
const MAX_SENDS_PER_PEER: usize = 2;
// Each native event grants up to eight paths, independently of running jobs.
const MAX_DROP_FILES: usize = 8;
const MAX_DROP_BATCHES: usize = 8;
const DROP_TTL: Duration = Duration::from_secs(10);

/// Removes files that this app was still receiving when it was last stopped.
pub(crate) fn remove_leftovers(dir: &Path) {
    disk::remove_leftovers(dir);
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileTransferDto {
    transfer_id: String,
    session_id: String,
    is_host: bool,
    direction: &'static str,
    file_name: String,
    bytes_sent: u64,
    total_bytes: u64,
    bytes_per_sec: u64,
    state: &'static str,
    saved_name: Option<String>,
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    diag: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    path_copied: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    remote_expired: bool,
}

impl FileTransferDto {
    fn sent_to_host(&self) -> bool {
        !self.is_host && self.direction == "send" && self.state == "done"
    }
}

fn same_link(tx: &mpsc::Sender<WireMessage>, current: Option<&mpsc::Sender<WireMessage>>) -> bool {
    !tx.is_closed() && current.is_some_and(|live| live.same_channel(tx))
}

fn random_hex() -> String {
    format!("{:016x}{:016x}", OsRng.next_u64(), OsRng.next_u64())
}

fn interactive() -> bool {
    query_active_input_desktop().ok() == Some(DesktopKind::Default)
}

struct CompleteOutcome {
    saved_name: Option<String>,
    path_copied: bool,
}

enum Reply {
    Accepted,
    Complete {
        saved_name: Option<String>,
        path_copied: bool,
    },
    Failed(&'static str, Option<String>),
    Cancelled,
    Attached(Box<TailnetTlsStream>),
}

struct PickerBinding {
    epoch: u64,
    tx: mpsc::WeakSender<WireMessage>,
}

impl PickerBinding {
    fn new(epoch: u64, tx: &mpsc::Sender<WireMessage>) -> Self {
        Self {
            epoch,
            tx: tx.downgrade(),
        }
    }

    fn current(&self, session: &Session) -> bool {
        self.epoch == session.desktop_generation
            && self
                .tx
                .upgrade()
                .is_some_and(|tx| same_link(&tx, session.sender.as_ref()))
    }
}

struct Pending {
    is_host: bool,
    picker: Option<PickerBinding>,
    dto: FileTransferDto,
    token: Option<Zeroizing<String>>,
    replies: mpsc::Sender<Reply>,
    cancel: watch::Sender<bool>,
    sealed: bool,
    // Kept apart from `cancel`, which would report the saved file as cancelled.
    copy_cancelled: Cell<bool>,
}

#[derive(Default)]
struct Registry {
    active: HashMap<String, Pending>,
    send_slots: HashMap<String, Weak<Semaphore>>,
    drops: HashMap<String, Vec<(Instant, Vec<PathBuf>)>>,
    copied: HashMap<String, copied::Slot>,
    history: TransferHistory,
    remote_reveals: HashMap<(String, String), oneshot::Sender<Result<(), &'static str>>>,
    reveal_times: HashMap<String, std::collections::VecDeque<Instant>>,
    candidate: Option<picker::Candidate>,
}

impl Registry {
    fn check_registration(&self, session: &Session, id: &str, picker: bool) -> R<()> {
        // Even a withdrawn request owns its ID and counts towards the limit
        // until its job has delivered any final response and dropped.
        if self.active.len() >= MAX_ACTIVE
            || self.active.contains_key(id)
            || self.history.contains(id)
            || (picker && self.active.values().any(|p| p.holds_picker(session)))
        {
            return Err(TRANSFER_BUSY.into());
        }
        Ok(())
    }

    fn send_slots(&mut self, peer: &str) -> Arc<Semaphore> {
        if let Some(slots) = self.send_slots.get(peer).and_then(Weak::upgrade) {
            return slots;
        }
        // Only selections, waiting jobs and in-flight permits keep a queue alive.
        self.send_slots.retain(|_, slots| slots.strong_count() > 0);
        let slots = Arc::new(Semaphore::new(MAX_SENDS_PER_PEER));
        self.send_slots.insert(peer.into(), Arc::downgrade(&slots));
        slots
    }

    fn list(&self, id: &str, current: Option<&mpsc::Sender<WireMessage>>) -> Vec<FileTransferDto> {
        let mut active: Vec<_> = self
            .active
            .values()
            .filter(|job| job.dto.session_id == id)
            .map(|job| job.dto.clone())
            .collect();
        active.sort_unstable_by(|a, b| a.transfer_id.cmp(&b.transfer_id));
        active.extend(self.history.recent(id, current));
        active
    }
}

#[derive(Default, Clone)]
pub(crate) struct Transfers(Arc<Mutex<Registry>>);

impl Transfers {
    pub(crate) fn has_active_receive(&self) -> bool {
        self.0.lock().is_ok_and(|registry| {
            registry
                .active
                .values()
                .any(|job| job.is_host && job.dto.direction == "receive" && !*job.cancel.borrow())
        })
    }

    pub(crate) fn stop_session(&self, id: &str) {
        let mut registry = self.0.lock().unwrap_or_else(|e| e.into_inner());
        registry.copied.retain(|_, slot| slot.session != id);
        for transfer in registry.active.values().filter(|p| p.dto.session_id == id) {
            transfer.request_cancel();
        }
        registry
            .remote_reveals
            .retain(|(session, _), _| session != id);
        let prefix = format!("viewer-{id}-w");
        registry
            .drops
            .retain(|label, _| !label.starts_with(&prefix));
    }

    fn consume_drop(&self, label: &str, path: &str) -> Option<PathBuf> {
        let mut registry = self.0.lock().ok()?;
        let batches = registry.drops.get_mut(label)?;
        batches.retain(|(when, _)| when.elapsed() < DROP_TTL);
        let (batch, index) = batches.iter().enumerate().find_map(|(batch, (_, paths))| {
            paths
                .iter()
                .position(|p| p.as_os_str() == std::ffi::OsStr::new(path))
                .map(|index| (batch, index))
        })?;
        let granted = batches[batch].1.swap_remove(index);
        if batches[batch].1.is_empty() {
            batches.remove(batch);
        }
        Some(granted)
    }

    async fn claim_drop(&self, label: &str, path: &str) -> R<PathBuf> {
        if let Some(file) = self.consume_drop(label, path) {
            return Ok(file);
        }
        // Native and WebView event dispatch can race on a busy window thread.
        tokio::time::sleep(Duration::from_millis(150)).await;
        // Keep the prefix recognized by the WebView's localized error mapping.
        self.consume_drop(label, path).ok_or_else(|| {
            "Drop a local file into this window again (permission missing or expired)".into()
        })
    }
}

// Native drops confer one-shot permission. Never trust a JS-supplied path by itself.
pub(crate) fn record_drop(state: &AppState, label: &str, paths: &[PathBuf]) {
    if paths.is_empty() || paths.len() > MAX_DROP_FILES {
        return;
    }
    if let Ok(mut registry) = state.transfers.0.lock() {
        // Overlapping drops must neither discard nor renew the earlier grants.
        let now = Instant::now();
        registry.drops.retain(|_, pending| {
            pending.retain(|(when, _)| now.duration_since(*when) < DROP_TTL);
            !pending.is_empty()
        });
        let pending = registry.drops.entry(label.to_owned()).or_default();
        pending.push((now, paths.to_vec()));
        pending.drain(..pending.len().saturating_sub(MAX_DROP_BATCHES));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SendPhase {
    Cancellable,
    Confirming,
}

struct Job {
    is_host: bool,
    offer_sent: bool,
    send_phase: SendPhase,
    copy_path_to_clipboard: bool,
    app: AppHandle,
    dto: FileTransferDto,
    local_path: Option<PathBuf>,
    receive_dir: Option<PathBuf>,
    service_inbox: bool,
    root_dir: Option<Root>,
    tx: mpsc::Sender<WireMessage>,
    replies: mpsc::Receiver<Reply>,
    cancel: watch::Receiver<bool>,
    started: Instant,
    last_update: Instant,
}

fn permitted(session: &Session) -> bool {
    session.info.state == "connected"
        && !session.info.privacy_paused
        && (!session.desktop_held.get() || session.layout_pause)
        && !session.info.view_only
        && session.info.active_desktop == DesktopKind::Default
}

fn supports_transfer(session: &Session) -> bool {
    permitted(session)
        && session
            .info
            .capabilities
            .iter()
            .any(|c| c == EXT_FILE_TRANSFER)
}

// Capture the exact connection before opening the picker. A resume can keep
// the same session ID while replacing the authenticated transport.
#[derive(Clone)]
struct SendPermit {
    label: String,
    slots: Arc<Semaphore>,
    epoch: u64,
    tx: mpsc::Sender<WireMessage>,
    endpoint: (SocketAddr, String),
    remote_id: String,
}

impl SendPermit {
    fn matches(&self, tx: &mpsc::Sender<WireMessage>, epoch: u64) -> bool {
        self.tx.same_channel(tx) && epoch == self.epoch
    }

    fn capture(state: &AppState, label: &str, id: &str, allow_main: bool) -> R<Self> {
        let inner = state.lock()?;
        if label != "main" || !allow_main {
            inner.check_viewer(label, id)?;
        }
        let session = inner.viewer(id)?;
        if !supports_transfer(session) || !interactive() {
            return Err("File transfer is unavailable".into());
        }
        Ok(Self {
            label: label.into(),
            slots: state
                .transfers
                .0
                .lock()
                .map_err(|_| "Transfers unavailable")?
                .send_slots(&session.info.peer_id),
            epoch: session.desktop_generation,
            tx: session.sender.clone().ok_or("Session unavailable")?,
            endpoint: session.endpoint.clone().ok_or("Viewer required")?,
            remote_id: session.remote_id.clone(),
        })
    }
}

enum Route<'a> {
    Upload(&'a SendPermit),
    Receive,
    Request(&'a SendPermit),
    Serve,
}

fn supports_picker(session: &Session) -> bool {
    supports_transfer(session)
        && [
            tailnet_desk_protocol::EXT_HOST_FILE_PICKER,
            tailnet_desk_protocol::EXT_DESKTOP_STATE,
        ]
        .iter()
        .all(|ext| session.info.capabilities.iter().any(|c| c == ext))
}

struct Offer {
    id: String,
    name: String,
    size: u64,
    token: Zeroizing<String>,
    copy_path_to_clipboard: bool,
}

async fn send_control(tx: &mpsc::Sender<WireMessage>, control: WireMessage) -> R<()> {
    reserve_control(tx).await?.send(control);
    Ok(())
}

async fn reserve_control(tx: &mpsc::Sender<WireMessage>) -> R<mpsc::Permit<'_, WireMessage>> {
    timeout(CONTROL_TIMEOUT, tx.reserve())
        .await
        .map_err(|_| "File control queue timed out")?
        .map_err(|_| "File control channel closed".into())
}

// A queued blocking worker can outlive its future. Bind its authority to the
// exact session and the original cancellation channel, even if IDs are reused.
struct TransferGate {
    state: AppState,
    session_id: String,
    transfer_id: String,
    tx: mpsc::Sender<WireMessage>,
    cancel: watch::Receiver<bool>,
}

impl TransferGate {
    async fn wait_to_send(
        &self,
        target: &SendPermit,
        desktop: impl FnOnce() -> bool,
    ) -> R<OwnedSemaphorePermit> {
        let mut cancel = self.cancel.clone();
        let slot = tokio::select! {
            biased;
            _ = cancel.wait_for(|v| *v) => return Err("Cancelled".into()),
            _ = self.tx.closed() => return Err("File control channel closed".into()),
            permit = target.slots.clone().acquire_owned() => permit.map_err(|_| "Transfer stopped")?,
        };
        self.validate(desktop(), Some(target))?;
        Ok(slot)
    }

    fn check(&self) -> R<()> {
        self.check_on(interactive())
    }

    // Publish even a denial before the final policy read. Otherwise a concurrent
    // policy edit or an older callback could still admit the original tags.
    fn bind_file_peer<T>(
        &self,
        policy: &PeerTagPolicy,
        lookup: R<(T, VerifiedPeer)>,
    ) -> R<(T, VerifiedPeer)> {
        let (mut inner, _registry) = self.authorize(None, None)?;
        Self::publish_peer(inner.session(&self.session_id)?, policy, lookup)
    }

    fn publish_peer<T>(
        session: &mut Session,
        policy: &PeerTagPolicy,
        lookup: R<(T, VerifiedPeer)>,
    ) -> R<(T, VerifiedPeer)> {
        let current = session.peer.as_mut().ok_or("Missing verified peer")?;
        let now = now_unix()?;
        let (value, mut fresh) = match lookup.and_then(|(value, peer)| {
            verify_binding(current, &peer)?;
            Ok((value, peer))
        }) {
            Ok(bound) => bound,
            Err(error) => {
                session.tag_history.invalidate(current, now);
                return Err(error);
            }
        };
        session.tag_history.constrain(current, &mut fresh);
        if fresh.verified_at_unix >= current.verified_at_unix {
            if *current != fresh {
                current.clone_from(&fresh);
            }
        } else {
            crate::device_access::check_peer_tags(policy, &fresh, now)?;
        }
        crate::device_access::check_peer_tags(policy, current, now)?;
        // Retain this operation's own proof across the final policy read. A
        // concurrent renewal cannot vouch for a different socket or offer.
        Ok((value, fresh))
    }

    fn authorize_file_action(
        &self,
        policy: &PeerTagPolicy,
        proof: Option<&VerifiedPeer>,
        desktop: bool,
    ) -> R<(MutexGuard<'_, Inner>, MutexGuard<'_, Registry>)> {
        if !desktop {
            return Err("Transfer permission revoked".into());
        }
        let (mut inner, registry) = self.authorize(None, None)?;
        if policy.is_restricted() {
            // A gate enabled after we skipped the lookup cannot use cached tags.
            let proof = proof.ok_or("Transfer permission revoked")?;
            let live = inner
                .session(&self.session_id)?
                .peer
                .as_ref()
                .ok_or("Missing verified peer")?;
            let now = now_unix()?;
            crate::device_access::check_peer_tags(policy, proof, now)?;
            if live != proof {
                verify_binding(proof, live)?;
                crate::device_access::check_peer_tags(policy, live, now)?;
            }
        }
        Ok((inner, registry))
    }

    // An inactive tag registry does not turn off a PC-specific block,
    // view-only limit or requirement for an interactive approval.
    fn host_file_policy(&self, store: &HostStore) -> R<PeerTagPolicy> {
        let (network, id, mode, devices) = {
            let mut inner = self.state.lock()?;
            let session = inner.session(&self.session_id)?;
            if session.endpoint.is_some()
                || session.host_view_only_cap
                || session.devices.view_only()
                || !same_link(&self.tx, session.sender.as_ref())
            {
                return Err("Transfer permission revoked".into());
            }
            let peer = session.peer.as_ref().ok_or("Missing verified peer")?;
            if peer.is_expired(now_unix()?) {
                return Err("Transfer permission revoked".into());
            }
            (
                peer.tailnet_name.clone(),
                peer.peer_id.clone(),
                session.host_auth_mode,
                session.devices.clone(),
            )
        };
        let (access, tags) = store
            .file_stream_policy(&network, &id)
            .ok_or("Transfer permission revoked")?;
        if !host_mode_permitted(access, mode) || devices.grant_revoked() != Some(false) {
            return Err("Transfer permission revoked".into());
        }
        Ok(tags)
    }

    // The main session or a remote file picker may have been open for minutes.
    // Only the identity, never the tags, carries over to the new offer.
    fn check_offer_tags(
        &self,
        policy: &PeerTagPolicy,
        verify: impl FnOnce(Ipv4Addr) -> Option<VerifiedPeer>,
    ) -> R<Option<VerifiedPeer>> {
        if !policy.is_restricted() {
            return Ok(None);
        }
        let ip = self
            .state
            .lock()?
            .session(&self.session_id)?
            .peer
            .as_ref()
            .ok_or("Missing verified peer")?
            .tailscale_ip;
        let lookup = verify(ip)
            .map(|peer| ((), peer))
            .ok_or_else(|| "Transfer permission revoked".to_owned());
        self.bind_file_peer(policy, lookup)
            .map(|((), peer)| Some(peer))
    }

    fn check_file_offer(
        &self,
        mut read_policy: impl FnMut() -> R<PeerTagPolicy>,
        verify: impl FnOnce(Ipv4Addr) -> Option<VerifiedPeer>,
        desktop: impl Fn() -> bool,
    ) -> R<Option<VerifiedPeer>> {
        self.check_on(desktop())?;
        let proof = self.check_offer_tags(&read_policy()?, verify)?;
        drop(self.authorize_file_action(&read_policy()?, proof.as_ref(), desktop())?);
        Ok(proof)
    }

    fn start_receive(
        &self,
        name: &str,
        size: u64,
        mut read_policy: impl FnMut() -> R<PeerTagPolicy>,
        verify: impl FnOnce(Ipv4Addr) -> Option<VerifiedPeer>,
        desktop: impl Fn() -> bool,
        open: impl FnOnce() -> R<Downloads>,
    ) -> R<(Partial, String)> {
        let proof = self.check_file_offer(&mut read_policy, verify, &desktop)?;
        let dir = open().map_err(|_| disk::UNAVAILABLE)?;
        drop(self.authorize_file_action(&read_policy()?, proof.as_ref(), desktop())?);
        Partial::create(dir, name, size)
    }

    // Both the offer on the control channel and the later TCP dial require
    // their own check. The peer may have lost membership between them.
    async fn check_attachment_tags<F>(
        &self,
        endpoint: SocketAddr,
        policy: &PeerTagPolicy,
        refresh: impl FnOnce(VerifiedPeer) -> F,
    ) -> R<Option<VerifiedPeer>>
    where
        F: Future<Output = R<VerifiedPeer>> + Send,
    {
        if !policy.is_restricted() {
            return Ok(None);
        }
        let expected = {
            let inner = self.state.lock()?;
            let viewer = inner.viewer(&self.session_id)?;
            let peer = viewer.peer.as_ref().ok_or("Missing verified peer")?;
            if !same_link(&self.tx, viewer.sender.as_ref()) || endpoint.ip() != peer.tailscale_ip {
                return Err("File transfer peer changed".into());
            }
            peer.clone()
        };
        self.bind_file_peer(policy, refresh(expected).await.map(|peer| ((), peer)))
            .map(|((), peer)| Some(peer))
    }

    async fn authorize_attachment<T, P>(
        &self,
        remote_id: &str,
        policy: &PeerTagPolicy,
        connection: Result<(T, VerifiedPeer), TailnetError>,
        read_policy: impl FnOnce() -> P,
        desktop: impl FnOnce() -> bool,
    ) -> R<T>
    where
        P: Future<Output = R<PeerTagPolicy>> + Send,
    {
        // A transport failure says nothing about membership on the live session.
        // Only a failed peer check invalidates its evidence.
        let lookup = match connection {
            Ok(bound) => Ok(bound),
            Err(error) => {
                let refusal = "File TLS connection failed".to_owned();
                if matches!(error, TailnetError::Tls(_)) {
                    return Err(refusal);
                }
                Err(refusal)
            }
        };
        let (stream, proof) = self.bind_file_peer(policy, lookup)?;
        let current = read_policy().await?;
        let (inner, _registry) = self.authorize_file_action(&current, Some(&proof), desktop())?;
        if inner.viewer(&self.session_id)?.remote_id != remote_id {
            return Err("File transfer peer changed".into());
        }
        Ok(stream)
    }

    async fn publish_file_request<P, F>(
        &self,
        endpoint: SocketAddr,
        mut read_policy: impl FnMut() -> P,
        refresh: impl FnOnce(VerifiedPeer) -> F,
        desktop: impl FnOnce() -> bool,
        offer: impl FnOnce() -> WireMessage,
    ) -> R<()>
    where
        P: Future<Output = R<PeerTagPolicy>> + Send,
        F: Future<Output = R<VerifiedPeer>> + Send,
    {
        // Do not wait for queue capacity after checking the destination. A
        // cancelled probe drops the reservation without publishing metadata.
        let slot = reserve_control(&self.tx).await?;
        let policy = read_policy().await?;
        let proof = self
            .check_attachment_tags(endpoint, &policy, refresh)
            .await?;
        let current = read_policy().await?;
        let (_inner, _registry) =
            self.authorize_file_action(&current, proof.as_ref(), desktop())?;
        slot.send(offer());
        Ok(())
    }

    fn begin_commit(&self) -> R<()> {
        // Serialize the decision with revocation and IPC cancellation. Release
        // both locks before the filesystem rename.
        let mut inner = self.state.lock()?;
        let session = inner.session(&self.session_id)?;
        if !permitted(session)
            || !interactive()
            || self.tx.is_closed()
            || self.cancel.has_changed().is_err()
            || session
                .sender
                .as_ref()
                .is_none_or(|live| !live.same_channel(&self.tx))
        {
            return Err("Transfer permission revoked".into());
        }
        self.state
            .transfers
            .0
            .lock()
            .map_err(|_| "Transfers unavailable")?
            .active
            .get_mut(&self.transfer_id)
            .filter(|p| p.allowed(session))
            .ok_or("Unknown transfer")?
            .begin_commit()
    }

    fn check_on(&self, default_desktop: bool) -> R<()> {
        self.validate(default_desktop, None)
    }

    fn validate(&self, default_desktop: bool, target: Option<&SendPermit>) -> R<()> {
        if !default_desktop {
            return Err("Transfer permission revoked".into());
        }
        // Release both guards before any file or network I/O.
        self.authorize(target, None).map(drop)
    }

    // `saved_epoch` selects work that follows the commit. The entry is sealed by
    // then, so the in-flight check would always refuse it.
    fn authorize(
        &self,
        target: Option<&SendPermit>,
        saved_epoch: Option<u64>,
    ) -> R<(MutexGuard<'_, Inner>, MutexGuard<'_, Registry>)> {
        if self.tx.is_closed() {
            return Err("Transfer permission revoked".into());
        }
        // Match register/commit lock order.
        let mut inner = self.state.lock()?;
        if let Some(target) = target.filter(|t| t.label != "main") {
            inner.check_viewer(&target.label, &self.session_id)?;
        }
        let session = inner.session(&self.session_id)?;
        if !permitted(session)
            || target.is_some_and(|t| !t.matches(&self.tx, session.desktop_generation))
            || saved_epoch.is_some_and(|epoch| epoch != session.desktop_generation)
            || session
                .sender
                .as_ref()
                .is_none_or(|tx| !tx.same_channel(&self.tx))
        {
            return Err("Transfer permission revoked".into());
        }
        let registry = self
            .state
            .transfers
            .0
            .lock()
            .map_err(|_| "Transfers unavailable")?;
        if registry.active.get(&self.transfer_id).is_none_or(|p| {
            p.sealed != saved_epoch.is_some()
                || (p.sealed && p.copy_cancelled.get())
                || p.dto.session_id != self.session_id
                || !p.allowed(session)
        }) || self.cancel.has_changed().is_err()
            || *self.cancel.borrow()
        {
            return Err("Transfer stopped".into());
        }
        Ok((inner, registry))
    }

    // Bind the optional path copy to the current desktop generation, so a switch
    // away and back while the copy is waiting still withdraws it.
    fn saved_copy(self, default_desktop: bool) -> R<SavedCopy> {
        if !default_desktop {
            return Err("Transfer permission revoked".into());
        }
        let epoch = self
            .state
            .lock()?
            .session(&self.session_id)?
            .desktop_generation;
        self.authorize(None, Some(epoch)).map(drop)?;
        Ok(SavedCopy { gate: self, epoch })
    }
}

struct SavedCopy {
    gate: TransferGate,
    epoch: u64,
}

impl SavedCopy {
    // Hold both guards through publication so revocation, cancellation and the
    // native commit are ordered. OpenClipboard retries run outside these locks.
    fn commit_guard(
        &self,
        desktop: impl FnOnce() -> bool,
    ) -> Option<(MutexGuard<'_, Inner>, MutexGuard<'_, Registry>)> {
        let guards = self.gate.authorize(None, Some(self.epoch)).ok()?;
        desktop().then_some(guards)
    }

    // Put the path of the saved file on this PC's clipboard. `write` must call
    // its callback with the clipboard open, just before replacing the contents.
    fn publish(
        &self,
        path: &Path,
        desktop: impl Fn() -> bool,
        write: impl FnOnce(&str, &mut dyn FnMut() -> bool) -> R<Option<u32>>,
    ) -> R<bool> {
        let raw = path.to_str().ok_or("Invalid path encoding")?;
        let text = raw.strip_prefix(r"\\?\").unwrap_or(raw);
        if text.is_empty() {
            return Ok(false);
        }
        copy_guarded_path(text, || self.commit_guard(&desktop), write)
    }
}

// Both automatic and requested copies can wait for another app to release the
// clipboard. Acquire authority only at the native commit and hold it through the write.
fn copy_guarded_path<G>(
    text: &str,
    guard: impl Fn() -> Option<G>,
    write: impl FnOnce(&str, &mut dyn FnMut() -> bool) -> R<Option<u32>>,
) -> R<bool> {
    crate::clipboard::copy_internal(text, || {
        let mut guards = None;
        let sequence = write(text, &mut || {
            guards = guard();
            guards.is_some()
        })?;
        guards
            .map(|_| sequence)
            .ok_or_else(|| "Transfer permission revoked".into())
    })
}

/// How long a peer may take to save a file of this size.
fn save_wait(size: u64) -> Duration {
    IDLE + Duration::from_secs(size / SAVE_RATE)
}

/// The final write may have reached the peer even if it was interrupted.
/// Its control reply also outranks a TLS flush error or a concurrent local cancel.
async fn confirmed(
    phase: SendPhase,
    sent: R<impl AsyncWrite + Unpin>,
    replies: &mut mpsc::Receiver<Reply>,
    cancel: &mut watch::Receiver<bool>,
    wait: Duration,
    tx: &mpsc::Sender<WireMessage>,
    transfer_id: &str,
) -> R<Reply> {
    let stream = match sent {
        Ok(stream) => Some(stream),
        Err(_) if phase == SendPhase::Confirming => None,
        Err(error) => return Err(error),
    };
    let save_deadline = async move {
        // A failed write or flush can still be followed by a slow disk commit.
        // Charge a failed flush against the save wait instead of restarting it.
        let deadline = tokio::time::Instant::now() + wait;
        if let Some(mut stream) = stream {
            if matches!(timeout(IDLE, stream.flush()).await, Ok(Ok(()))) {
                tokio::time::sleep(wait).await;
                return;
            }
        }
        tokio::time::sleep_until(deadline).await;
    };
    let cancelled = tokio::select! {
        biased;
        reply = replies.recv() => return reply.ok_or_else(|| UNCONFIRMED.into()),
        _ = cancel.wait_for(|v| *v) => true,
        _ = save_deadline => false,
    };

    // Queue space and the answer share one deadline. A ready reply always
    // wins, including when space becomes available in the same poll.
    let deadline = tokio::time::Instant::now() + CONTROL_TIMEOUT;
    let mut timed_out = false;
    let reply = tokio::select! {
        biased;
        reply = timeout_at(deadline, replies.recv()) => reply,
        permit = tx.reserve() => {
            if let Ok(permit) = permit {
                permit.send(WireMessage::FileCancel {
                    transfer_id: transfer_id.into(),
                    reason: "Cancelled".into(),
                });
                timed_out = !cancelled;
            }
            timeout_at(deadline, replies.recv()).await
        }
    };
    match reply {
        // Acknowledging a timeout withdrawal isn't a user cancellation.
        Ok(Some(Reply::Cancelled)) if timed_out => Err("File transfer timed out".into()),
        Ok(Some(reply)) => Ok(reply),
        _ => Err(UNCONFIRMED.into()),
    }
}

/// Before the final write, the peer can explain a stream error but cannot have saved.
async fn stream_failure(
    replies: &mut mpsc::Receiver<Reply>,
    error: &str,
) -> (String, Option<String>) {
    match timeout(REASON_WAIT, replies.recv()).await {
        Ok(Some(Reply::Failed(reason, diag))) => (reason.into(), diag),
        Ok(Some(Reply::Cancelled)) => ("Cancelled".into(), None),
        _ => (error.into(), None),
    }
}

async fn next_reply(replies: &mut mpsc::Receiver<Reply>) -> R<Reply> {
    timeout(IDLE, replies.recv())
        .await
        .map_err(|_| "File transfer timed out")?
        .ok_or_else(|| "File transfer stopped".into())
}

/// Once the peer could have saved the file, only its reply can establish cancellation.
fn settle(result: R<CompleteOutcome>, cancelled: bool, phase: SendPhase) -> R<CompleteOutcome> {
    match result {
        Err(_) if cancelled && phase == SendPhase::Cancellable => Err("Cancelled".into()),
        result => result,
    }
}

/// The peer could not be told the outcome. What happened to the file stays as it is.
fn note_undelivered(dto: &mut FileTransferDto, error: String) {
    if dto.state == "done" {
        dto.error = Some(format!("File saved, completion unconfirmed: {error}"));
    } else if dto.error.is_none() {
        dto.error = Some(error);
    }
}

/// Tells the peer how the transfer ended and moves it to the history.
async fn conclude(
    transfers: &Transfers,
    tx: &mpsc::Sender<WireMessage>,
    dto: &mut FileTransferDto,
    notice: Option<WireMessage>,
    (local_path, root_dir): (Option<PathBuf>, Option<disk::Root>),
) {
    let mut reserved = None;
    if let Some(notice) = notice {
        match reserve_control(tx).await {
            Ok(permit) => reserved = Some((permit, notice)),
            Err(error) => {
                tracing::warn!("File transfer status could not be delivered");
                note_undelivered(dto, error);
            }
        }
    }
    // Publish history before either the peer or a local window can request a reveal.
    {
        let mut registry = transfers.0.lock().unwrap_or_else(|e| e.into_inner());
        registry.active.remove(&dto.transfer_id);
        let sent_by = dto.sent_to_host().then(|| tx.downgrade());
        registry
            .history
            .push(dto.clone(), local_path, root_dir, sent_by);
    }
    if let Some((permit, notice)) = reserved {
        permit.send(notice);
    }
}

fn saved_message(transfer_id: String, outcome: &CompleteOutcome) -> WireMessage {
    WireMessage::FileComplete {
        transfer_id,
        ok: true,
        saved_path_label: outcome.saved_name.clone(),
        reason: None,
        diag: None,
        path_copied: outcome.path_copied,
    }
}

impl Job {
    fn gate(&self) -> TransferGate {
        TransferGate {
            state: self.app.state::<AppState>().inner().clone(),
            session_id: self.dto.session_id.clone(),
            transfer_id: self.dto.transfer_id.clone(),
            tx: self.tx.clone(),
            cancel: self.cancel.clone(),
        }
    }

    fn register(app: &AppHandle, session_id: &str, offer: Offer, route: Route<'_>) -> R<Self> {
        let state = app.state::<AppState>();
        let mut inner = state.lock()?;
        let permit = match route {
            Route::Upload(p) | Route::Request(p) => Some(p),
            Route::Receive | Route::Serve => None,
        };
        let is_host = permit.is_none();
        let picker = matches!(route, Route::Request(_) | Route::Serve);
        let receiving = matches!(route, Route::Request(_) | Route::Receive);
        let service_inbox = !is_host && inner.service_host.is_some();
        if let Some(permit) = permit.filter(|p| p.label != "main") {
            inner.check_viewer(&permit.label, session_id)?;
        }
        let receive_dir = if receiving {
            inner.prefs.file_receive_dir.as_deref().map(PathBuf::from)
        } else {
            None
        };
        let session = inner.session(session_id)?;
        if !supports_transfer(session)
            || session.endpoint.is_none() != is_host
            || !interactive()
            || (picker && !supports_picker(session))
        {
            return Err("File transfer is unavailable".into());
        }
        let tx = session.sender.clone().ok_or("Session unavailable")?;
        if tx.is_closed()
            || permit.is_some_and(|permit| !permit.matches(&tx, session.desktop_generation))
        {
            return Err("Connection changed during file selection".into());
        }
        let mut registry = state
            .transfers
            .0
            .lock()
            .map_err(|_| "Transfers unavailable")?;
        registry.check_registration(session, &offer.id, picker)?;
        let (cancel, cancelled) = watch::channel(false);
        let (replies, rx) = mpsc::channel(2);
        let dto = FileTransferDto {
            transfer_id: offer.id,
            session_id: session_id.into(),
            is_host,
            direction: if receiving { "receive" } else { "send" },
            file_name: offer.name,
            bytes_sent: 0,
            total_bytes: offer.size,
            state: if picker && is_host {
                "selecting"
            } else if is_host {
                "transferring"
            } else {
                "queued"
            },
            bytes_per_sec: 0,
            saved_name: None,
            error: None,
            diag: None,
            path_copied: false,
            remote_expired: false,
        };
        registry.active.insert(
            dto.transfer_id.clone(),
            Pending {
                dto: dto.clone(),
                is_host,
                picker: picker.then(|| PickerBinding::new(session.desktop_generation, &tx)),
                token: is_host.then_some(offer.token),
                replies,
                cancel,
                sealed: false,
                copy_cancelled: Cell::new(false),
            },
        );
        drop(registry);
        drop(inner);
        if is_host {
            crate::update_tray(app);
        }
        Ok(Self {
            app: app.clone(),
            is_host,
            offer_sent: false,
            send_phase: SendPhase::Cancellable,
            copy_path_to_clipboard: offer.copy_path_to_clipboard,
            local_path: None,
            receive_dir,
            service_inbox,
            root_dir: None,
            tx,
            replies: rx,
            cancel: cancelled,
            started: Instant::now(),
            last_update: Instant::now(),
            dto,
        })
    }

    fn emit(&mut self) {
        if matches!(self.dto.state, "selecting" | "hashing" | "transferring") {
            let state = self.app.state::<AppState>();
            let mut registry = state.transfers.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pending) = registry.active.get_mut(&self.dto.transfer_id) {
                pending.dto.clone_from(&self.dto);
            }
        }
        let labels = if self.is_host {
            vec!["main".to_owned()]
        } else {
            self.app
                .state::<AppState>()
                .lock()
                .and_then(|inner| {
                    let session = inner.viewer(&self.dto.session_id)?;
                    if self.dto.sent_to_host() {
                        self.dto.remote_expired = !same_link(&self.tx, session.sender.as_ref());
                    }
                    Ok(session.window_monitors.keys().cloned().collect())
                })
                .unwrap_or_default()
        };
        for label in labels {
            for event in ["tailnet://file-progress", "tailnet://file-transfer-updated"] {
                let _ = self.app.emit_to(label.as_str(), event, &self.dto);
            }
        }
    }

    fn advance(&mut self, bytes: usize) {
        self.dto.bytes_sent += bytes as u64;
        if self.last_update.elapsed() >= Duration::from_millis(200)
            || self.dto.bytes_sent == self.dto.total_bytes
        {
            self.dto.bytes_per_sec = (self.dto.bytes_sent as f64
                / self.started.elapsed().as_secs_f64().max(0.001))
                as u64;
            self.last_update = Instant::now();
            self.emit();
        }
    }

    async fn reply(&mut self) -> R<Reply> {
        next_reply(&mut self.replies).await
    }

    async fn stream_failed(&mut self, error: &str) -> String {
        let (reason, diag) = stream_failure(&mut self.replies, error).await;
        self.dto.diag = diag;
        reason
    }

    async fn finish(mut self, result: R<CompleteOutcome>) {
        let receive = self.is_host;
        let transfer_id = self.dto.transfer_id.clone();
        let cancelled = {
            let state = self.app.state::<AppState>();
            let mut registry = state.transfers.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = registry.active.get_mut(&transfer_id) {
                entry.sealed = true;
            }
            *self.cancel.borrow()
        };
        let notice = match settle(result, cancelled, self.send_phase) {
            Ok(mut outcome) => {
                if receive && self.copy_path_to_clipboard {
                    if let Some(path) = self.local_path.clone() {
                        if let Ok(copy) = self.gate().saved_copy(interactive()) {
                            outcome.path_copied = blocking(move || {
                                copy.publish(&path, interactive, |text, allow| {
                                    write_local_text(text, allow)
                                })
                            })
                            .await
                            .unwrap_or(false);
                        }
                    }
                } else if !receive && outcome.path_copied {
                    let state = self.app.state::<AppState>();
                    crate::clipboard::note_remote_clipboard_override(
                        &state,
                        &self.dto.session_id,
                        &self.tx,
                    );
                }
                self.dto.saved_name = outcome.saved_name.clone();
                self.dto.path_copied = outcome.path_copied;
                self.dto.state = "done";
                self.dto.diag = None;
                receive.then(|| saved_message(transfer_id, &outcome))
            }
            Err(e) if e == "Cancelled" => {
                self.dto.state = "cancelled";
                self.dto.diag = None;
                Some(WireMessage::FileCancel {
                    transfer_id,
                    reason: e,
                })
            }
            Err(e) => {
                self.dto.state = "failed";
                let reason = transfer_reason::from_local(&e, self.dto.saved_name.is_some());
                self.dto.error = Some(e);
                Some(if receive {
                    if self.dto.saved_name.is_none() {
                        WireMessage::FileAccept {
                            transfer_id,
                            accepted: false,
                            reason: Some(reason.into()),
                            saved_name: None,
                            diag: None,
                        }
                    } else {
                        WireMessage::FileComplete {
                            transfer_id,
                            ok: false,
                            saved_path_label: None,
                            reason: Some(reason.into()),
                            diag: None,
                            path_copied: false,
                        }
                    }
                } else {
                    WireMessage::FileCancel {
                        transfer_id,
                        reason: "Send failed".into(),
                    }
                })
            }
        };
        // Never withdraw an unsent offer. After the final write only `confirmed`
        // may withdraw, within its deadline, even if the queue stayed full.
        let notice = notice
            .filter(|_| receive || (self.offer_sent && self.send_phase == SendPhase::Cancellable));
        let saved = (self.local_path.take(), self.root_dir.take());
        let state = self.app.state::<AppState>();
        conclude(&state.transfers, &self.tx, &mut self.dto, notice, saved).await;
        self.emit();
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let state = self.app.state::<AppState>();
        let mut registry = state.transfers.0.lock().unwrap_or_else(|e| e.into_inner());
        registry.active.remove(&self.dto.transfer_id);
        drop(registry);
        if self.is_host {
            crate::update_tray(&self.app);
        }
    }
}

#[tauri::command]
pub(crate) async fn send_file_to_peer(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
    local_path: String,
) -> R<FileTransferDto> {
    let state = app.state::<AppState>();
    let permit = SendPermit::capture(&state, window.label(), &session_id, true)?;
    let dropped = state
        .transfers
        .claim_drop(window.label(), &local_path)
        .await?;
    start_files(&app, &session_id, permit, vec![dropped])
        .await?
        .pop()
        .ok_or_else(|| "Missing file".into())
}

#[tauri::command]
pub(crate) async fn pick_and_send_files(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
) -> R<Vec<FileTransferDto>> {
    let permit = SendPermit::capture(&app.state::<AppState>(), window.label(), &session_id, false)?;
    let (_, paths) = picker::pick(&window, false).await?;
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    start_files(&app, &session_id, permit, paths).await
}

struct Source {
    file: std::fs::File,
    name: String,
    size: u64,
    original: Option<PathBuf>,
}

impl Source {
    fn open(path: PathBuf, remember_path: bool) -> R<Self> {
        let (file, name, size) = disk::source(&path)?;
        Ok(Self {
            file,
            name,
            size,
            original: remember_path.then_some(path),
        })
    }
}

async fn start_files(
    app: &AppHandle,
    id: &str,
    permit: SendPermit,
    paths: Vec<PathBuf>,
) -> R<Vec<FileTransferDto>> {
    let sources = blocking(move || {
        paths
            .into_iter()
            .map(|path| Source::open(path, true))
            .collect::<R<Vec<_>>>()
    })
    .await?;
    start_sources(app, id, permit, sources, || Ok(()))
}

fn start_sources(
    app: &AppHandle,
    id: &str,
    permit: SendPermit,
    sources: Vec<Source>,
    before_dispatch: impl FnOnce() -> R<()>,
) -> R<Vec<FileTransferDto>> {
    // Register the whole batch before any job competes for a peer's send slots.
    let copy_path_to_clipboard = app
        .state::<AppState>()
        .lock()
        .map(|inner| inner.prefs.auto_copy_sent_file_path)
        .unwrap_or(false);
    let mut jobs = Vec::with_capacity(sources.len());
    for source in sources {
        let offer = Offer {
            id: random_hex(),
            name: source.name,
            size: source.size,
            token: Zeroizing::default(),
            copy_path_to_clipboard,
        };
        let mut job = Job::register(app, id, offer, Route::Upload(&permit))?;
        job.local_path = source.original;
        jobs.push((job, source.file));
    }
    before_dispatch()?;
    let mut result = Vec::with_capacity(jobs.len());
    for (mut job, source) in jobs {
        let target = permit.clone();
        result.push(job.dto.clone());
        tokio::spawn(async move {
            job.emit();
            let slot = match job.gate().wait_to_send(&target, interactive).await {
                Ok(slot) => slot,
                Err(error) => {
                    job.finish(Err(error)).await;
                    return;
                }
            };
            let sent = cancellable_send(
                job.cancel.clone(),
                send(&mut job, tokio::fs::File::from_std(source), target),
            )
            .await;
            let result = confirm(&mut job, sent).await;
            job.finish(result).await;
            // Keep the peer slot through FileComplete or the terminal cancellation notice.
            drop(slot);
        });
    }
    Ok(result)
}

// Cancellation interrupts I/O promptly. The caller still confirms a final write.
async fn cancellable_send<T>(
    mut cancel: watch::Receiver<bool>,
    send: impl Future<Output = R<T>>,
) -> R<T> {
    tokio::select! {
        biased;
        _ = cancel.wait_for(|v| *v) => Err("Cancelled".into()),
        result = send => result,
    }
}

async fn file_tag_policy(app: AppHandle) -> R<PeerTagPolicy> {
    blocking(move || crate::device_access::peer_tag_policy(&app)).await
}

async fn refresh_file_peer(expected: VerifiedPeer) -> R<VerifiedPeer> {
    crate::transport::refresh_verified_peer(&expected).await
}

async fn attach_stream(
    job: &mut Job,
    target: SendPermit,
    token: Zeroizing<String>,
) -> R<TailnetTlsStream> {
    let gate = job.gate();
    gate.check()?;
    let policy = file_tag_policy(job.app.clone()).await?;
    gate.check_attachment_tags(target.endpoint.0, &policy, refresh_file_peer)
        .await?;
    gate.check()?;
    if !target.tx.same_channel(&job.tx) {
        return Err("File transfer peer changed".into());
    }
    let connection =
        TailnetTlsClient::connect_verified(target.endpoint.0, Some(target.endpoint.1)).await;
    let mut stream = gate
        .authorize_attachment(
            &target.remote_id,
            &policy,
            connection,
            || file_tag_policy(job.app.clone()),
            interactive,
        )
        .await?;
    write_attachment(
        &mut stream,
        &job.dto,
        &mut job.send_phase,
        target.remote_id,
        token,
    )
    .await?;
    Ok(stream)
}

async fn write_attachment(
    stream: &mut (impl AsyncWrite + Unpin),
    dto: &FileTransferDto,
    phase: &mut SendPhase,
    session_id: String,
    token: Zeroizing<String>,
) -> R<()> {
    // A picker request also attaches before it knows the size. Only an empty
    // upload can be published as soon as the peer receives this frame.
    if dto.direction == "send" && dto.total_bytes == 0 {
        *phase = SendPhase::Confirming;
    }
    write(
        stream,
        WireMessage::FileStreamAttach {
            session_id,
            transfer_id: dto.transfer_id.clone(),
            token: token.to_string(),
        },
    )
    .await
}

/// Sends the whole file. `confirm` flushes the stream and learns the outcome.
async fn send(
    job: &mut Job,
    mut source: tokio::fs::File,
    target: SendPermit,
) -> R<TailnetTlsStream> {
    let gate = job.gate();
    job.dto.state = "hashing";
    job.emit();
    let mut buffer = vec![0; FILE_CHUNK_SIZE];
    let mut hash = Sha256::new();
    let mut remaining = job.dto.total_bytes;
    while remaining > 0 {
        gate.check()?;
        let n = remaining.min(FILE_CHUNK_SIZE as u64) as usize;
        source
            .read_exact(&mut buffer[..n])
            .await
            .map_err(|_| "Cannot read source file")?;
        hash.update(&buffer[..n]);
        remaining -= n as u64;
    }
    source
        .rewind()
        .await
        .map_err(|_| "Cannot rewind source file")?;
    gate.check()?;
    let token = Zeroizing::new(format!("{}{}", random_hex(), random_hex()));
    gate.publish_file_request(
        target.endpoint.0,
        || file_tag_policy(job.app.clone()),
        refresh_file_peer,
        interactive,
        || WireMessage::FileOffer {
            transfer_id: job.dto.transfer_id.clone(),
            file_name: job.dto.file_name.clone(),
            size_bytes: job.dto.total_bytes,
            sha256_hex: format!("{:x}", hash.finalize()),
            token: token.to_string(),
            copy_path_to_clipboard: job.copy_path_to_clipboard,
        },
    )
    .await?;
    job.offer_sent = true;
    match job.reply().await? {
        Reply::Accepted => {}
        Reply::Failed(reason, diag) => {
            job.dto.diag = diag;
            return Err(reason.into());
        }
        _ => return Err("Invalid file transfer response".into()),
    }
    let mut stream = attach_stream(job, target, token).await?;
    job.dto.state = "transferring";
    job.emit();
    job.started = Instant::now();
    let total = job.dto.total_bytes;
    let lost = write_chunks(
        &mut source,
        &mut stream,
        &mut buffer,
        total,
        || gate.check(),
        |progress| match progress {
            ChunkProgress::WritingLast => job.send_phase = SendPhase::Confirming,
            ChunkProgress::Written(n) => job.advance(n),
        },
    )
    .await?;
    match lost {
        Some(error) if job.send_phase == SendPhase::Confirming => Err(error.into()),
        Some(error) => Err(job.stream_failed(error).await),
        None => Ok(stream),
    }
}

enum ChunkProgress {
    WritingLast,
    Written(usize),
}

/// Mark the last write before polling it. Dropping a pending write does not retract
/// bytes already accepted by the transport.
async fn write_chunks(
    source: &mut (impl AsyncRead + Unpin),
    stream: &mut (impl AsyncWrite + Unpin),
    buffer: &mut [u8],
    total: u64,
    check: impl Fn() -> R<()>,
    mut advance: impl FnMut(ChunkProgress),
) -> R<Option<&'static str>> {
    let mut sent = 0;
    while sent < total {
        let n = (total - sent).min(FILE_CHUNK_SIZE as u64) as usize;
        source
            .read_exact(&mut buffer[..n])
            .await
            .map_err(|_| "Cannot read source file")?;
        let chunk = encode_file_chunk(sent, &buffer[..n]).map_err(|_| "Invalid file chunk")?;
        check()?;
        if sent + n as u64 == total {
            advance(ChunkProgress::WritingLast);
        }
        match timeout(IDLE, stream.write_all(&chunk)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Ok(Some("File connection closed")),
            Err(_) => return Ok(Some("File write timeout")),
        }
        sent += n as u64;
        advance(ChunkProgress::Written(n));
    }
    Ok(None)
}

async fn confirm(job: &mut Job, sent: R<TailnetTlsStream>) -> R<CompleteOutcome> {
    let reply = confirmed(
        job.send_phase,
        sent,
        &mut job.replies,
        &mut job.cancel,
        save_wait(job.dto.total_bytes),
        &job.tx,
        &job.dto.transfer_id,
    )
    .await?;
    let outcome = completion(reply, &mut job.dto.diag)?;
    // The last write may have been interrupted before progress was recorded.
    job.dto.bytes_sent = job.dto.total_bytes;
    Ok(outcome)
}

fn completion(reply: Reply, diagnostic: &mut Option<String>) -> R<CompleteOutcome> {
    match reply {
        Reply::Cancelled => Err("Cancelled".into()),
        Reply::Complete {
            saved_name,
            path_copied,
        } => Ok(CompleteOutcome {
            saved_name,
            path_copied,
        }),
        Reply::Failed(reason, diag) => {
            *diagnostic = diag;
            Err(reason.into())
        }
        _ => Err("Invalid file transfer response".into()),
    }
}

// Move the validated packet to the disk worker, not a copy of its payload.
struct FileChunk {
    offset: u64,
    start: usize,
    wire: Packet,
}

impl FileChunk {
    fn bytes(&self) -> &[u8] {
        &self.wire[self.start..]
    }
}

async fn read_chunk(
    stream: &mut (impl AsyncRead + Unpin),
    requested: Option<&str>,
    expected: u64,
    remaining: u64,
) -> R<FileChunk> {
    let wire = timeout(IDLE, packet(stream, FILE_CHUNK_SIZE * 2 + 8))
        .await
        .map_err(|_| "File read timeout")??;
    let (offset, bytes, consumed) = decode_file_chunk_ref(&wire).map_err(|_| {
        requested
            .and_then(|id| host_pick::cancel_reason(&wire, id))
            .unwrap_or("Invalid file frame")
    })?;
    if consumed != wire.len() {
        return Err("Trailing file data".into());
    }
    if offset != expected || bytes.is_empty() || bytes.len() as u64 > remaining {
        return Err("Invalid file chunk".into());
    }
    Ok(FileChunk {
        offset,
        start: consumed - bytes.len(),
        wire,
    })
}

// A closed producer means cancellation, including for an empty transfer.
// Only an explicit Finish can authorize verification and publication.
enum DiskWrite {
    Chunk(FileChunk),
    Finish,
}

fn consume_writes(
    mut rx: mpsc::Receiver<DiskWrite>,
    mut append: impl FnMut(u64, &[u8]) -> Result<(), String>,
) -> Result<(), String> {
    while let Some(write) = rx.blocking_recv() {
        match write {
            DiskWrite::Chunk(chunk) => append(chunk.offset, chunk.bytes())?,
            DiskWrite::Finish => return Ok(()),
        }
    }
    Err("Transfer stopped".into())
}

async fn receive(job: &mut Job, source: Incoming) -> R<CompleteOutcome> {
    let (sha256_hex, connected) = match source {
        Incoming::Upload(digest) => (digest, None),
        Incoming::Requested(target, token) => {
            let (digest, stream) = host_pick::request(job, target, token).await?;
            (digest, Some(stream))
        }
    };
    let name = job.dto.file_name.clone();
    let size = job.dto.total_bytes;
    let service_inbox = job.service_inbox;
    let is_host = job.is_host;
    let receive_dir = job.receive_dir.take();
    let gate = job.gate();
    let app = job.app.clone();
    let (ready, init) = oneshot::channel();
    let (tx, rx) = mpsc::channel(4);
    let worker = tokio::task::spawn_blocking(move || {
        let (mut partial, saved) = gate.start_receive(
            &name,
            size,
            || {
                let policy = crate::device_access::peer_tag_policy(&app)?;
                if is_host {
                    let store = crate::device_access::local_store(&app)?;
                    if !policy.same_rules(&gate.host_file_policy(&store)?) {
                        return Err("Transfer permission revoked".into());
                    }
                }
                Ok(policy)
            },
            |ip| CliTailscaleClient::new().verify_peer(ip).ok(),
            interactive,
            || Downloads::for_receiver(receive_dir.as_deref(), service_inbox),
        )?;
        ready
            .send((partial.root().clone(), saved))
            .map_err(|_| "Transfer stopped")?;
        consume_writes(rx, |offset, bytes| {
            gate.check()?;
            partial.append(offset, bytes)
        })?;
        gate.check()?;
        partial.verify(&sha256_hex)?;
        let folder = partial.root().path.clone();
        let saved = partial.publish(&name, || gate.begin_commit())?;
        Ok::<_, String>((folder, saved))
    });

    let feed = async {
        // A closed channel means the worker has a more specific error.
        let Ok((root, saved)) = init.await else {
            return Ok::<_, String>(());
        };
        job.gate().check()?;
        job.root_dir = Some(root);
        let acceptance = WireMessage::FileAccept {
            transfer_id: job.dto.transfer_id.clone(),
            accepted: true,
            reason: None,
            saved_name: Some(saved.clone()),
            diag: None,
        };
        let requested = connected.is_some();
        let mut stream = if let Some(mut stream) = connected {
            write(&mut stream, acceptance).await?;
            job.dto.saved_name = Some(saved);
            stream
        } else {
            send_control(&job.tx, acceptance).await?;
            job.dto.saved_name = Some(saved);
            let Reply::Attached(stream) = job.reply().await? else {
                return Err("Missing file stream".into());
            };
            *stream
        };
        job.dto.state = "transferring";
        job.emit();
        job.started = Instant::now();
        while job.dto.bytes_sent < size {
            let chunk = read_chunk(
                &mut stream,
                requested.then_some(job.dto.transfer_id.as_str()),
                job.dto.bytes_sent,
                size - job.dto.bytes_sent,
            )
            .await?;
            let n = chunk.bytes().len();
            if tx.send(DiskWrite::Chunk(chunk)).await.is_err() {
                return Ok(());
            }
            job.advance(n);
        }
        let _ = tx.send(DiskWrite::Finish).await;
        Ok(())
    };
    let ((), (folder, saved)) = tokio::try_join!(feed, async {
        worker.await.map_err(|_| "File worker stopped".to_owned())?
    })?;
    job.local_path = Some(folder.join(&saved));
    Ok(CompleteOutcome {
        saved_name: Some(saved),
        path_copied: false,
    })
}

fn validate_ids(offer: &Offer) -> R<()> {
    if offer.id.is_empty()
        || offer.id.len() > 128
        || offer.token.len() < 32
        || offer.token.len() > 128
    {
        return Err("Invalid transfer offer".into());
    }
    Ok(())
}

fn validate_offer(offer: &Offer, hash: &str) -> R<()> {
    validate_ids(offer)?;
    if hash.len() != 64
        || !hash.bytes().all(|b| b.is_ascii_hexdigit())
        || offer.size > MAX_FILE_TRANSFER_BYTES
        || sanitize_transfer_filename(&offer.name).is_err()
    {
        return Err("Invalid transfer offer".into());
    }
    Ok(())
}

fn accept_offer(app: &AppHandle, session_id: &str, offer: Offer, hash: String) -> R<()> {
    validate_offer(&offer, &hash)?;
    let job = Job::register(app, session_id, offer, Route::Receive)?;
    spawn_receive(job, Incoming::Upload(hash));
    Ok(())
}

enum Incoming {
    Upload(String),
    Requested(SendPermit, Zeroizing<String>),
}

fn spawn_receive(mut job: Job, source: Incoming) {
    tokio::spawn(async move {
        // Uploads and viewer-initiated requests share the same two slots on
        // the host. Never wait here for a transfer already offered to us.
        let slot = if let Incoming::Requested(ref target, _) = source {
            match job.gate().wait_to_send(target, interactive).await {
                Ok(slot) => {
                    job.dto.state = "selecting";
                    job.emit();
                    Some(slot)
                }
                Err(error) => {
                    job.finish(Err(error)).await;
                    return;
                }
            }
        } else {
            None
        };
        let mut cancel = job.cancel.clone();
        let result = tokio::select! {
            biased;
            _ = cancel.wait_for(|v| *v) => Err("Cancelled".into()),
            result = receive(&mut job, source) => result,
        };
        job.finish(result).await;
        drop(slot);
    });
}

// Called on the main TLS reader. Never block it on disk or auxiliary network I/O.
pub(crate) fn handle(app: &AppHandle, id: &str, msg: WireMessage) -> R<()> {
    let state = app.state::<AppState>();
    let (transfer_id, reply) = match msg {
        WireMessage::RevealReceivedFileResult {
            transfer_id,
            ok,
            reason,
        } => {
            return state
                .transfers
                .resolve_reveal(id, transfer_id, ok, reason.as_deref());
        }
        WireMessage::HandOffReceivedFileResult {
            transfer_id,
            ok,
            reason,
        } => {
            return state
                .transfers
                .resolve_hand_off(id, &transfer_id, ok, reason.as_deref());
        }
        WireMessage::HostFilePick { transfer_id, token } => {
            return host_pick::admit(app, id, transfer_id, Zeroizing::new(token));
        }
        WireMessage::FileOffer {
            transfer_id,
            file_name,
            size_bytes,
            sha256_hex,
            token,
            copy_path_to_clipboard,
        } => {
            let offer = Offer {
                id: transfer_id.clone(),
                name: file_name,
                size: size_bytes,
                token: Zeroizing::new(token),
                copy_path_to_clipboard,
            };
            if let Err(error) = accept_offer(app, id, offer, sha256_hex) {
                if let Some(tx) = &state.lock()?.session(id)?.sender {
                    let _ = tx.try_send(WireMessage::FileAccept {
                        transfer_id,
                        accepted: false,
                        reason: Some(transfer_reason::from_local(&error, false).into()),
                        saved_name: None,
                        diag: None,
                    });
                }
            }
            return Ok(());
        }
        WireMessage::FileAccept {
            transfer_id,
            accepted,
            reason,
            diag,
            ..
        } => {
            let reply = if accepted {
                Reply::Accepted
            } else {
                Reply::Failed(
                    transfer_reason::from_wire(reason.as_deref(), false),
                    transfer_reason::sanitize_diag(diag.as_deref()),
                )
            };
            (transfer_id, Some(reply))
        }
        WireMessage::FileComplete {
            transfer_id,
            ok,
            saved_path_label,
            reason,
            diag,
            path_copied,
        } => {
            let reply = if ok {
                let name = saved_path_label.and_then(|name| sanitize_transfer_filename(&name).ok());
                Reply::Complete {
                    saved_name: name,
                    path_copied,
                }
            } else {
                Reply::Failed(
                    transfer_reason::from_wire(reason.as_deref(), true),
                    transfer_reason::sanitize_diag(diag.as_deref()),
                )
            };
            (transfer_id, Some(reply))
        }
        WireMessage::FileCancel { transfer_id, .. } => (transfer_id, None),
        _ => return Err("Invalid file control".into()),
    };
    let registry = state
        .transfers
        .0
        .lock()
        .map_err(|_| "Transfers unavailable")?;
    if let Some(pending) = registry
        .active
        .get(&transfer_id)
        .filter(|p| p.dto.session_id == id)
    {
        if let Some(reply) = reply {
            if !pending.is_host {
                let _ = pending.replies.try_send(reply);
            }
        } else {
            pending.request_cancel();
            // After the cancel, so whoever reads this knows of the cancel as well.
            if !pending.is_host {
                let _ = pending.replies.try_send(Reply::Cancelled);
            }
        }
    }
    Ok(())
}

fn file_stream_subject<'a>(session: &'a Session, peer: &VerifiedPeer) -> R<&'a VerifiedPeer> {
    if !permitted(session) || session.endpoint.is_some() {
        return Err("Unauthorized file stream".into());
    }
    let expected = session.peer.as_ref().ok_or("Missing verified peer")?;
    verify_binding(expected, peer)?;
    Ok(expected)
}

// Bind the TLS subject and the unconsumed request before a failed lookup
// can invalidate evidence. Only the final handoff consumes the token.
fn file_stream_gate(
    state: &AppState,
    session_id: String,
    transfer_id: String,
    token: &str,
    peer: &VerifiedPeer,
) -> R<TransferGate> {
    let mut inner = state.lock()?;
    let session = inner.session(&session_id)?;
    file_stream_subject(session, peer)?;
    let tx = session.sender.as_ref().ok_or("Session unavailable")?;
    let registry = state
        .transfers
        .0
        .lock()
        .map_err(|_| "Transfers unavailable")?;
    let pending = registry
        .active
        .get(&transfer_id)
        .filter(|p| p.allowed(session))
        .ok_or("Unknown file transfer")?;
    pending.check_claim(&session_id, token)?;
    Ok(TransferGate {
        state: state.clone(),
        session_id,
        transfer_id,
        tx: tx.clone(),
        cancel: pending.cancel.subscribe(),
    })
}

// The auxiliary socket may have waited for its first packet. Verify again on
// the blocking pool, then read the host rules that apply after that wait.
fn file_stream_admission(
    store: &HostStore,
    gate: &TransferGate,
    token: &str,
    mut peer: VerifiedPeer,
    verify: impl FnOnce(Ipv4Addr) -> Option<VerifiedPeer>,
) -> R<(VerifiedPeer, EffectiveInboundPolicy)> {
    let (_, policy) = store
        .file_stream_policy(&peer.tailnet_name, &peer.peer_id)
        .ok_or("Unauthorized file stream")?;
    if policy.is_restricted() {
        let fresh = verify(peer.tailscale_ip);
        if let Some(observed) = &fresh {
            // A different socket subject cannot change the real session.
            verify_binding(&peer, observed)?;
            if observed.verified_at_unix < peer.verified_at_unix {
                return Err("Unauthorized file stream".into());
            }
        }
        let (mut inner, registry) = gate.authorize(None, None)?;
        let session = inner.session(&gate.session_id)?;
        file_stream_subject(session, &peer)?;
        registry
            .active
            .get(&gate.transfer_id)
            .ok_or("Unknown file transfer")?
            .check_claim(&gate.session_id, token)?;
        let lookup = fresh
            .map(|observed| ((), observed))
            .ok_or_else(|| "Unauthorized file stream".to_owned());
        peer = TransferGate::publish_peer(session, &policy, lookup)?.1;
    } else {
        // A restriction enabled after the skipped lookup must not accept TLS-era tags.
        peer.invalidate_tags();
    }
    let (access, policy) = store
        .file_stream_policy(&peer.tailnet_name, &peer.peer_id)
        .ok_or("Unauthorized file stream")?;
    crate::device_access::check_peer_tags(&policy, &peer, now_unix()?)?;
    Ok((peer, access))
}

fn check_file_stream_session(
    session: &Session,
    peer: &VerifiedPeer,
    access: EffectiveInboundPolicy,
) -> R<()> {
    let current = file_stream_subject(session, peer)?;
    // A concurrent probe can withdraw a verified empty list too.
    if !host_mode_permitted(access, session.host_auth_mode)
        || session.host_view_only_cap
        || session.devices.view_only()
        || current.is_expired(now_unix()?)
        || (peer.tags_verified && (!current.tags_verified || peer.tags != current.tags))
        || session.devices.grant_revoked() != Some(false)
    {
        return Err("Unauthorized file stream".into());
    }
    Ok(())
}

pub(crate) async fn attach(
    app: &AppHandle,
    stream: TailnetTlsStream,
    peer: VerifiedPeer,
    msg: WireMessage,
) -> R<()> {
    let WireMessage::FileStreamAttach {
        session_id,
        transfer_id,
        token,
    } = msg
    else {
        return Err("File stream attachment required".into());
    };
    let token = Zeroizing::new(token);
    let gate = file_stream_gate(
        &app.state::<AppState>(),
        session_id,
        transfer_id,
        &token,
        &peer,
    )?;
    let host = app.clone();
    let (gate, token, peer, access) = blocking(move || {
        let store = crate::device_access::local_store(&host)?;
        let (peer, access) = file_stream_admission(&store, &gate, &token, peer, |ip| {
            CliTailscaleClient::new().verify_peer(ip).ok()
        })?;
        Ok((gate, token, peer, access))
    })
    .await?;
    if !interactive() {
        return Err("Unauthorized file stream".into());
    }
    let (mut inner, mut registry) = gate.authorize(None, None)?;
    check_file_stream_session(inner.session(&gate.session_id)?, &peer, access)?;
    let pending = registry
        .active
        .get_mut(&gate.transfer_id)
        .ok_or("Unknown file transfer")?;
    pending.claim(&gate.session_id, &token)?;
    pending
        .replies
        .try_send(Reply::Attached(Box::new(stream)))
        .map_err(|_| "File transfer stopped".into())
}

pub(crate) fn token_matches(expected: &[u8], supplied: &[u8]) -> bool {
    if expected.len() != supplied.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in expected.iter().zip(supplied) {
        diff |= std::hint::black_box(a ^ b);
    }
    diff == 0
}

impl Pending {
    fn holds_picker(&self, session: &Session) -> bool {
        let Some(binding) = &self.picker else {
            return false;
        };
        if self.dto.session_id != session.info.session_id {
            return false;
        }
        // Only an unclaimed host token or a viewer still in the send queue
        // proves there cannot be a live dialog or a sender to tear down.
        let waiting = if self.is_host {
            self.token.is_some()
        } else {
            self.dto.state == "queued"
        };
        self.sealed || !waiting || (!*self.cancel.borrow() && binding.current(session))
    }

    fn allowed(&self, session: &Session) -> bool {
        match &self.picker {
            Some(binding) => {
                supports_picker(session)
                    && self.is_host == (self.dto.direction == "send")
                    && binding.current(session)
            }
            None => supports_transfer(session) && self.is_host == (self.dto.direction == "receive"),
        }
    }

    // Returns whether the transfer itself was cancelled. A saved file stays saved,
    // but the path copy that may still be waiting is withdrawn.
    fn request_cancel(&self) -> bool {
        if self.sealed {
            self.copy_cancelled.set(true);
            return false;
        }
        !self.cancel.send_replace(true)
    }

    fn begin_commit(&mut self) -> R<()> {
        if self.sealed || *self.cancel.borrow() {
            return Err("Cancelled".into());
        }
        self.sealed = true;
        Ok(())
    }

    fn check_claim(&self, id: &str, token: &str) -> R<()> {
        if !self.is_host
            || token.is_empty()
            || self.dto.session_id != id
            || self.sealed
            || *self.cancel.borrow()
            || self
                .token
                .as_ref()
                .is_none_or(|expected| !token_matches(expected.as_bytes(), token.as_bytes()))
        {
            return Err("Unauthorized file transfer".into());
        }
        Ok(())
    }

    fn claim(&mut self, id: &str, token: &str) -> R<()> {
        self.check_claim(id, token)?;
        self.token.take();
        Ok(())
    }
}

#[tauri::command]
pub(crate) fn cancel_file_transfer(
    window: WebviewWindow,
    state: State<'_, AppState>,
    transfer_id: String,
) -> R<bool> {
    let inner = state.lock()?;
    let registry = state
        .transfers
        .0
        .lock()
        .map_err(|_| "Transfers unavailable")?;
    let Some(pending) = registry.active.get(&transfer_id) else {
        return Ok(false);
    };
    if window.label() != "main" {
        inner.check_viewer(window.label(), &pending.dto.session_id)?;
    }
    Ok(pending.request_cancel())
}

#[tauri::command]
pub(crate) fn list_session_transfers(
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
) -> R<Vec<FileTransferDto>> {
    let inner = state.lock()?;
    if window.label() != "main" {
        inner.check_viewer(window.label(), &session_id)?;
    }
    let registry = state
        .transfers
        .0
        .lock()
        .map_err(|_| "Transfers unavailable")?;
    let current = inner
        .viewer(&session_id)
        .ok()
        .and_then(|s| s.sender.as_ref());
    Ok(registry.list(&session_id, current))
}

#[tauri::command]
pub(crate) async fn pick_file_receive_dir(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> R<Option<String>> {
    let gate = app.clone();
    blocking(move || receive_dir_allowed(&gate)).await?;
    let (owner, mut paths) = picker::pick(&window, true).await?;
    // Even cancellation supersedes the previous dialog's uncommitted choice.
    state
        .transfers
        .0
        .lock()
        .map_err(|_| "Transfers unavailable")?
        .candidate = None;
    let Some(path) = paths.pop() else {
        return Ok(None);
    };
    // The settings may have been locked while the dialog was open.
    let allowed = move || receive_dir_allowed(&app);
    let folder = blocking(move || picker::checked_root(Some(&path), allowed)).await?;
    if picker::owner(&window, true)? != owner {
        return Err("Launcher changed".into());
    }
    let display = folder
        .root
        .path
        .to_str()
        .ok_or(disk::UNAVAILABLE)?
        .to_owned();
    let mut registry = state
        .transfers
        .0
        .lock()
        .map_err(|_| "Transfers unavailable")?;
    registry.candidate = Some(picker::Candidate::new(owner, folder.root));
    Ok(Some(display))
}

fn receive_dir_allowed(app: &AppHandle) -> R<()> {
    let change = tailnet_desk_protocol::SettingsOperation::Mutate;
    crate::settings_access::ensure_settings_allowed(app, change)
}

/// The folder that will take received files if `dir` is saved, once it is known that files
/// can be written there. `open` also gets whether the service receives them. A change that
/// is not `allowed` creates nothing and leaves the choice of the folder valid.
fn receive_folder(
    state: &AppState,
    owner: usize,
    dir: Option<&str>,
    allowed: impl FnOnce() -> R<()>,
    open: impl FnOnce(Option<&Path>, bool) -> R<Downloads>,
) -> R<Downloads> {
    allowed()?;
    let service = state.lock()?.service_host.is_some();
    let selected = {
        let mut registry = state
            .transfers
            .0
            .lock()
            .map_err(|_| "Transfers unavailable")?;
        picker::Candidate::consume(&mut registry.candidate, owner, dir)?
    };
    let folder = open(dir.map(Path::new), service)?;
    if selected.is_some_and(|root| root != folder.root) {
        return Err(disk::UNAVAILABLE.into());
    }
    folder.root.probe()?;
    Ok(folder)
}

#[tauri::command]
pub(crate) async fn set_file_receive_dir(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    dir: Option<String>,
) -> R<UiPreferencesDto> {
    let state = state.inner().clone();
    blocking(move || {
        let owner = picker::owner(&window, true)?;
        // The commit below checks this again.
        let allowed = || receive_dir_allowed(&app);
        let open = Downloads::for_receiver;
        // Keep the directory tree locked through the preference commit.
        let _folder = receive_folder(&state, owner, dir.as_deref(), allowed, open)?;
        crate::commands::update_preferences(&app, |prefs| {
            prefs.file_receive_dir = dir;
            Ok(())
        })
    })
    .await
}

#[tauri::command]
pub(crate) async fn open_downloads_folder(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> R<bool> {
    let state = state.inner().clone();
    blocking(move || {
        picker::owner(&window, true)?;
        let (selected, service) = {
            let inner = state.lock()?;
            (
                inner.prefs.file_receive_dir.clone(),
                inner.service_host.is_some(),
            )
        };
        let dir = Downloads::for_receiver(selected.as_deref().map(Path::new), service)?;
        explorer(&dir.root.path, false)
    })
    .await
}

const OPEN_FOLDER_ERROR: &str = "Cannot open transfer folder";

fn explorer_argument(path: &Path, select: bool) -> R<String> {
    let path = path.to_str().ok_or(OPEN_FOLDER_ERROR)?;
    if path.chars().any(|c| c == '"' || c.is_control()) {
        return Err(OPEN_FOLDER_ERROR.into());
    }
    Ok(if select {
        format!("/select,\"{path}\"")
    } else {
        format!("\"{path}\"")
    })
}

fn explorer_command(executable: R<PathBuf>, path: &Path, select: bool) -> R<std::process::Command> {
    use std::os::windows::process::CommandExt;
    let mut command = std::process::Command::new(executable.map_err(|_| OPEN_FOLDER_ERROR)?);
    command.raw_arg(explorer_argument(path, select)?);
    Ok(command)
}

fn explorer(path: &Path, select: bool) -> R<bool> {
    // Windows closes the process handle on drop. Explorer runs independently.
    let child = explorer_command(history::explorer_path(), path, select)?
        .spawn()
        .map_err(|_| OPEN_FOLDER_ERROR)?;
    drop(child);
    Ok(true)
}

fn copy_local_text(text: &str) -> R<bool> {
    // Keep publication, sequence capture and digest registration atomic for all watchers.
    crate::clipboard::copy_internal(text, || {
        if !interactive() {
            return Err("Interactive desktop unavailable".into());
        }
        write_local_text(text, interactive)
    })
}

// `allow` runs with the clipboard open. A denial leaves its contents intact.
fn write_local_text(text: &str, allow: impl FnOnce() -> bool) -> R<Option<u32>> {
    let written = Win32ClipboardBridge::new().write_text_if(text, allow);
    match written.result {
        Ok(true) => Ok(written.sequence),
        Ok(false) => Err("Clipboard permission revoked".into()),
        Err(_) => Err("Cannot copy transfer path".into()),
    }
}

#[tauri::command]
pub(crate) async fn reveal_remote_transfer(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
    transfer_id: String,
) -> R<bool> {
    reveal::request(
        &app.state::<AppState>(),
        window.label(),
        session_id,
        transfer_id,
    )
    .await
}

#[tauri::command]
pub(crate) async fn copy_remote_transfer_path(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
    transfer_id: String,
) -> R<bool> {
    let state = app.state::<AppState>();
    let action = tailnet_desk_protocol::FileHandOff::CopyPath;
    reveal::hand_off(&state, window.label(), session_id, transfer_id, action).await
}

#[tauri::command]
pub(crate) async fn drop_remote_transfer(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
    transfer_id: String,
    monitor_id: u32,
    norm_x: u16,
    norm_y: u16,
) -> R<bool> {
    let action = tailnet_desk_protocol::FileHandOff::Drop {
        monitor_id,
        norm_x,
        norm_y,
    };
    reveal::hand_off(
        &app.state::<AppState>(),
        window.label(),
        session_id,
        transfer_id,
        action,
    )
    .await
}

/// Hand a received file to the user's own drag, while the mouse button is still down.
/// `false` means that nothing took it.
#[tauri::command]
pub(crate) async fn drag_transfer_out(
    app: AppHandle,
    window: WebviewWindow,
    transfer_id: String,
) -> R<bool> {
    static DRAGGING: Semaphore = Semaphore::const_new(1);
    let _slot = DRAGGING.try_acquire().map_err(|_| "Drag already active")?;
    let state = app.state::<AppState>().inner().clone();
    let label = window.label().to_owned();
    let target = blocking(move || history::received(&state, &label, &transfer_id)).await?;
    let (done, result) = oneshot::channel();
    // OLE tracks the mouse on the thread that owns our windows, and pumps messages meanwhile.
    app.run_on_main_thread(move || {
        let _ = done.send(tailnet_desk_service::file_drag::drag_out(&target.path));
    })
    .map_err(|_| "Cannot drag the file")?;
    result
        .await
        .map_err(|_| "Cannot drag the file")?
        .map_err(Into::into)
}

#[tauri::command]
pub(crate) async fn open_transfer_folder(
    window: WebviewWindow,
    state: State<'_, AppState>,
    transfer_id: String,
) -> R<bool> {
    let state = state.inner().clone();
    blocking(move || history::reveal(&state, window.label(), &transfer_id)).await
}

#[tauri::command]
pub(crate) async fn copy_transfer_path(
    window: WebviewWindow,
    state: State<'_, AppState>,
    transfer_id: String,
) -> R<bool> {
    let state = state.inner().clone();
    blocking(move || history::copy(&state, window.label(), &transfer_id)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::SessionInfoDto;
    use std::future::ready;
    use tailnet_desk_protocol::{
        AuthMode, DefaultInboundPolicy, PeerInboundPolicy, QualityProfile,
    };

    #[test]
    fn explorer_quotes_comma_paths_and_rejects_unsafe_arguments() {
        assert_eq!(
            explorer_argument(Path::new(r"C:\Downloads\a,b.txt"), true).unwrap(),
            r#"/select,"C:\Downloads\a,b.txt""#
        );
        assert_eq!(
            explorer_argument(Path::new(r"C:\Downloads\a,b"), false).unwrap(),
            r#""C:\Downloads\a,b""#
        );
        for path in ["a\"b", "a\nb"] {
            for select in [true, false] {
                assert_eq!(
                    explorer_command(Ok("explorer.exe".into()), Path::new(path), select)
                        .unwrap_err(),
                    OPEN_FOLDER_ERROR
                );
            }
        }
    }

    #[tokio::test]
    async fn read_chunk_rejects_wrong_extent_and_malformed_frames_before_disk() {
        let mut truncated = encode_file_chunk(0, b"abc").unwrap();
        truncated.pop();
        let mut overflow = encode_file_chunk(0, b"x").unwrap();
        let header = tailnet_desk_protocol::FRAME_HEADER_LEN;
        overflow[header..header + 8].copy_from_slice(&u64::MAX.to_be_bytes());
        let gap = encode_file_chunk(1, b"x").unwrap();
        let extra = encode_file_chunk(0, b"xy").unwrap();
        for (wire, offset, remaining, reason) in [
            (gap, 0, 2, "Invalid file chunk"),
            (extra, 0, 1, "Invalid file chunk"),
            (truncated, 0, 3, "Truncated frame"),
            (overflow, 0, 1, "Invalid file frame"),
        ] {
            assert_eq!(
                read_chunk(&mut wire.as_slice(), None, offset, remaining)
                    .await
                    .err()
                    .unwrap(),
                reason
            );
        }
    }

    #[tokio::test]
    async fn disk_worker_preserves_order_and_requires_explicit_finish() {
        for finish in [true, false] {
            let (tx, rx) = mpsc::channel(2);
            let writer = tokio::task::spawn_blocking(move || {
                let mut received = Vec::new();
                consume_writes(rx, |offset, data| {
                    assert_eq!(offset as usize, received.len());
                    received.extend_from_slice(data);
                    Ok(())
                })?;
                Ok::<_, String>(received)
            });
            for i in 0..32 {
                let wire = encode_file_chunk(i, &[i as u8]).unwrap();
                let chunk = read_chunk(&mut wire.as_slice(), None, i, 32 - i)
                    .await
                    .unwrap();
                tx.send(DiskWrite::Chunk(chunk)).await.unwrap();
            }
            if finish {
                tx.send(DiskWrite::Finish).await.unwrap();
            }
            drop(tx);
            let result = writer.await.unwrap();
            if finish {
                assert_eq!(result.unwrap(), (0..32).collect::<Vec<_>>());
            } else {
                assert!(result.is_err());
            }
        }
    }

    pub(super) fn pending() -> Pending {
        Pending {
            is_host: true,
            picker: None,
            dto: FileTransferDto {
                transfer_id: "test".into(),
                session_id: "host-session".into(),
                is_host: true,
                direction: "receive",
                file_name: "test.txt".into(),
                bytes_sent: 0,
                total_bytes: 42,
                bytes_per_sec: 0,
                state: "transferring",
                saved_name: None,
                error: None,
                diag: None,
                path_copied: false,
                remote_expired: false,
            },
            token: Some(Zeroizing::new("secret".into())),
            replies: mpsc::channel(2).0,
            cancel: watch::channel(false).0,
            sealed: false,
            copy_cancelled: Cell::new(false),
        }
    }

    fn transfer_info(id: &str) -> SessionInfoDto {
        SessionInfoDto {
            is_host: false,
            privacy_paused: false,
            pause: None,
            host_curtain_active: false,
            can_host_curtain: false,
            host_curtain_reason: None,
            session_id: id.into(),
            peer_id: "p".into(),
            peer_name: "peer".into(),
            peer_ip: "100.64.0.1".into(),
            state: "connected".into(),
            view_only: false,
            quality: QualityProfile::Auto,
            target_fps: 30,
            active_monitor_id: 0,
            monitors: vec![],
            active_desktop: DesktopKind::Default,
            capabilities: vec![EXT_FILE_TRANSFER.into()],
            open_monitor_ids: vec![],
            window_monitors: vec![],
            reconnect_attempt: 0,
            reconnect_max: crate::transport::RECONNECT_MAX,
            reconnect_reason: None,
            display_state: "ready".into(),
            uipi_blocked: false,
            can_add_virtual_display: false,
            can_remove_virtual_display: false,
            managed_virtual_ids: vec![],
            video_codec_preference: Default::default(),
            hevc_locked: false,
            ghost_pointer_enabled: false,
            vdd_unavailable_reason: None,
        }
    }

    #[test]
    fn chunk_gate_rechecks_desktop_session_and_cancel_after_worker_dispatch() {
        let state = AppState::default();
        let pending = pending();
        let (tx, _rx) = mpsc::channel(1);
        let gate = Arc::new(TransferGate {
            state: state.clone(),
            session_id: pending.dto.session_id.clone(),
            transfer_id: pending.dto.transfer_id.clone(),
            tx: tx.clone(),
            cancel: pending.cancel.subscribe(),
        });
        state.lock().unwrap().incoming = Some(Session::new(
            transfer_info(&gate.session_id),
            Some(tx.clone()),
            tokio::sync::oneshot::channel().0,
        ));
        assert!(gate.check_on(true).is_err());
        state
            .transfers
            .0
            .lock()
            .unwrap()
            .active
            .insert(gate.transfer_id.clone(), pending);
        assert!(gate.check_on(true).is_ok());
        assert!(gate.check_on(false).is_err());
        let change = |edit: fn(&mut Session)| {
            edit(state.lock().unwrap().session(&gate.session_id).unwrap());
        };
        change(|s| s.info.privacy_paused = true);
        assert!(gate.check_on(true).is_err());
        change(|s| {
            s.info.privacy_paused = false;
            s.desktop_held.set(true)
        });
        assert!(gate.check_on(true).is_err());
        change(|s| {
            s.desktop_held.set(false);
            s.info.view_only = true;
        });
        assert!(gate.check_on(true).is_err());
        change(|s| {
            s.info.view_only = false;
            s.sender = Some(mpsc::channel(1).0);
        });
        assert!(gate.check_on(true).is_err());
        state
            .lock()
            .unwrap()
            .session(&gate.session_id)
            .unwrap()
            .sender = Some(tx);
        assert!(gate.check_on(true).is_ok());
        let queued = gate.clone();
        state.transfers.stop_session(&gate.session_id);
        assert!(queued.check_on(true).is_err());
    }

    // A host session that is receiving "test", as `register` leaves it.
    pub(super) fn receiving() -> (AppState, TransferGate, mpsc::Receiver<WireMessage>) {
        let state = AppState::default();
        let pending = pending();
        let (tx, rx) = mpsc::channel(1);
        let gate = TransferGate {
            state: state.clone(),
            session_id: pending.dto.session_id.clone(),
            transfer_id: pending.dto.transfer_id.clone(),
            tx: tx.clone(),
            cancel: pending.cancel.subscribe(),
        };
        let mut session = Session::new(
            transfer_info(&gate.session_id),
            Some(tx),
            tokio::sync::oneshot::channel().0,
        );
        session.info.is_host = true;
        session.host_auth_mode = Some(AuthMode::UnattendedPin);
        state.lock().unwrap().incoming = Some(session);
        state
            .transfers
            .0
            .lock()
            .unwrap()
            .active
            .insert(gate.transfer_id.clone(), pending);
        (state, gate, rx)
    }

    fn seal(state: &AppState) {
        state
            .transfers
            .0
            .lock()
            .unwrap()
            .active
            .get_mut("test")
            .unwrap()
            .begin_commit()
            .unwrap();
    }

    // No real clipboard sequence reaches this, so parallel tests stay apart.
    const FAKE_SEQUENCE: u32 = u32::MAX;

    fn gate_of(state: &AppState, gate: &TransferGate) -> TransferGate {
        TransferGate {
            state: state.clone(),
            session_id: gate.session_id.clone(),
            transfer_id: gate.transfer_id.clone(),
            tx: gate.tx.clone(),
            cancel: gate.cancel.clone(),
        }
    }

    // A viewer past the first desktop barrier, ready to send non-internal text.
    fn clipboard_viewer() -> (AppState, String) {
        let viewer = AppState::default();
        let mut session = crate::transport::test_session();
        session.display_epoch = 1;
        session.display_acked_epoch = 1;
        let id = session.info.session_id.clone();
        {
            let mut inner = viewer.lock().unwrap();
            inner.prefs.clipboard_auto_sync = true;
            inner.active_viewer = Some(id.clone());
            inner.viewers.insert(id.clone(), session);
        }
        (viewer, id)
    }

    #[test]
    fn saved_path_copy_succeeds_after_commit_and_suppresses_clipboard_sends() {
        let (state, gate, _rx) = receiving();
        let path = r"C:\Downloads\saved-path-copy-9f1c.txt";
        let verbatim = PathBuf::from(format!(r"\\?\{path}"));
        assert!(gate.check_on(true).is_ok());
        // Nothing is saved yet: the path must not be published early.
        assert!(gate_of(&state, &gate).saved_copy(true).is_err());

        seal(&state);
        // Chunk writes stay refused after the commit.
        assert!(gate.check_on(true).is_err());
        let copy = gate.saved_copy(true).unwrap();
        let mut written = None;
        let mut outcome = CompleteOutcome {
            saved_name: Some("saved-path-copy-9f1c.txt".into()),
            path_copied: false,
        };
        outcome.path_copied = copy
            .publish(
                &verbatim,
                || true,
                |text, allow| {
                    // Waiting for the clipboard must not block revocation.
                    assert!(state.transfers.0.try_lock().is_ok());
                    assert!(allow());
                    // From here to the end of the write, revocation has to wait.
                    assert!(state.transfers.0.try_lock().is_err());
                    let (tx, rx) = std::sync::mpsc::channel();
                    let other = state.clone();
                    std::thread::spawn(move || {
                        let _guard = other.lock();
                        let _ = tx.send(());
                    });
                    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
                    written = Some(text.to_owned());
                    Ok(Some(FAKE_SEQUENCE))
                },
            )
            .unwrap();
        assert!(state.transfers.0.try_lock().is_ok());
        assert_eq!(written.as_deref(), Some(path));
        assert!(matches!(
            saved_message("test".into(), &outcome),
            WireMessage::FileComplete {
                ok: true,
                path_copied: true,
                saved_path_label: Some(name),
                ..
            } if name == "saved-path-copy-9f1c.txt"
        ));

        // The copied path is marked as internal: it never leaves this PC.
        let (viewer, id) = clipboard_viewer();
        let (clipboard, _frames) = crate::clipboard::channel();
        let (tx, _rx) = mpsc::channel(1);
        {
            let mut inner = viewer.lock().unwrap();
            let session = inner.session(&id).unwrap();
            session.clipboard = Some(clipboard);
            session.sender = Some(tx.clone());
        }
        let sends = |text: &str| crate::clipboard::paste_sends(&viewer, &id, text);
        assert!(!sends(path));
        assert!(sends("ordinary text 9f1c"));

        // Sender side: the peer reported the copy, so the older local clipboard
        // item must not overwrite it. Another program may change the real
        // clipboard meanwhile, so only judge an undisturbed attempt.
        for attempt in 0..5 {
            let before = tailnet_desk_input::clipboard_sequence();
            crate::clipboard::note_remote_clipboard_override(&viewer, &id, &tx);
            let sent = sends(&format!("stale local text {attempt}"));
            if before != 0 && before == tailnet_desk_input::clipboard_sequence() {
                assert!(!sent);
                break;
            }
        }
    }

    fn edit_session(state: &AppState, change: impl FnOnce(&mut Session)) {
        change(state.lock().unwrap().session("host-session").unwrap());
    }

    fn edit_entry(state: &AppState, change: impl FnOnce(&mut Pending)) {
        change(
            state
                .transfers
                .0
                .lock()
                .unwrap()
                .active
                .get_mut("test")
                .unwrap(),
        );
    }

    // Authority disappears after the copy started, while another program still
    // keeps the clipboard open.
    fn withdrawn_while_waiting(name: &str, break_it: impl FnOnce(&AppState, &Cell<bool>)) {
        let (state, gate, _rx) = receiving();
        seal(&state);
        let desktop = Cell::new(true);
        let copy = gate.saved_copy(true).expect(name);
        let path = format!(r"C:\Downloads\withdrawn {name} 9f1c.txt");
        let mut written = false;
        let result = copy.publish(
            Path::new(&path),
            || desktop.get(),
            |_, allow| {
                break_it(&state, &desktop);
                written = allow();
                // Even a writer that ignores the denial is not reported as a copy.
                Ok(Some(FAKE_SEQUENCE))
            },
        );
        assert!(!written, "{name}: clipboard written");
        let outcome = CompleteOutcome {
            saved_name: Some("withdrawn.txt".into()),
            path_copied: result.unwrap_or(false),
        };
        assert!(
            matches!(
                saved_message("test".into(), &outcome),
                WireMessage::FileComplete {
                    ok: true,
                    path_copied: false,
                    ..
                }
            ),
            "{name}"
        );
        // The path was never published, so it is ordinary text if copied later.
        let (viewer, id) = clipboard_viewer();
        let (clipboard, _frames) = crate::clipboard::channel();
        viewer.lock().unwrap().session(&id).unwrap().clipboard = Some(clipboard);
        let sends = crate::clipboard::paste_sends(&viewer, &id, &path);
        assert!(sends, "{name}: marked");
    }

    #[test]
    fn saved_path_copy_is_refused_without_live_authority() {
        fn refused(name: &str, break_it: impl Fn(&AppState)) {
            let (state, gate, _rx) = receiving();
            seal(&state);
            assert!(gate_of(&state, &gate).saved_copy(true).is_ok(), "{name}");
            break_it(&state);
            assert!(gate.saved_copy(true).is_err(), "{name}");
            withdrawn_while_waiting(name, |s, _| break_it(s));
        }
        refused("cancelled", |s| {
            edit_entry(s, |p| {
                p.cancel.send_replace(true);
            })
        });
        refused("not saved", |s| edit_entry(s, |p| p.sealed = false));
        refused("entry of another session", |s| {
            edit_entry(s, |p| p.dto.session_id = "other".into())
        });
        refused("another session", |s| {
            edit_session(s, |s| s.info.session_id = "other".into())
        });
        refused("transfer removed", |s| {
            s.transfers.0.lock().unwrap().active.clear();
        });
        refused("session ended", |s| {
            s.lock().unwrap().incoming = None;
        });
        refused("resumed channel", |s| {
            edit_session(s, |s| s.sender = Some(mpsc::channel(1).0))
        });
        refused("secure desktop", |s| {
            edit_session(s, |s| s.info.active_desktop = DesktopKind::Winlogon)
        });
        refused("desktop held", |s| {
            edit_session(s, |s| s.desktop_held.set(true))
        });
        refused("privacy pause", |s| {
            edit_session(s, |s| s.info.privacy_paused = true)
        });
        refused("view only", |s| {
            edit_session(s, |s| s.info.view_only = true)
        });
        refused("no file transfer", |s| {
            edit_session(s, |s| s.info.capabilities.clear())
        });

        let (state, gate, _rx) = receiving();
        seal(&state);
        assert!(gate.saved_copy(false).is_err());
    }

    #[test]
    fn desktop_switch_while_the_clipboard_is_busy_withdraws_the_path_copy() {
        withdrawn_while_waiting("other desktop", |_, desktop| desktop.set(false));
        // The default desktop is back, but the copy belongs to the old generation.
        withdrawn_while_waiting("away and back", |s, _| {
            edit_session(s, |s| s.desktop_generation += 1)
        });
    }

    #[test]
    fn cancel_after_commit_withdraws_the_path_copy_but_keeps_the_saved_file() {
        withdrawn_while_waiting("cancel request", |s, _| {
            edit_entry(s, |p| {
                assert!(!p.request_cancel());
                // The receiver still reports the saved file as complete.
                assert!(!*p.cancel.borrow());
            })
        });
        withdrawn_while_waiting("session stop", |s, _| {
            s.transfers.stop_session("host-session")
        });
        // A cancel that arrives between the commit and the copy counts too.
        let (state, gate, _rx) = receiving();
        seal(&state);
        edit_entry(&state, |p| {
            p.request_cancel();
        });
        assert!(gate.saved_copy(true).is_err());
    }

    #[test]
    fn denied_native_path_write_is_an_error() {
        assert!(write_local_text("denied-path-write-9f1c", || false).is_err());
    }

    #[test]
    fn a_new_screen_layout_does_not_stop_a_transfer() {
        let (state, _rx) = sender();
        let (gate, target) = queued_send(&state, 0);
        let allowed = || gate.validate(true, Some(&target)).is_ok();
        edit_viewer(&state, |s| s.pause_for_layout());
        assert!(allowed());
        edit_viewer(&state, |s| s.desktop_held.set(false));
        assert!(allowed());
        // Taking the desktop away stops it, also if a new layout follows or if the
        // desktop is back before anyone looks.
        let desktop = |usable| {
            edit_viewer(&state, |s| {
                s.viewer_desktop(DesktopKind::Default, usable, false)
            })
        };
        desktop(false);
        assert!(!allowed());
        edit_viewer(&state, |s| s.pause_for_layout());
        assert!(!edit_viewer(&state, |s| permitted(s)));
        desktop(true);
        assert!(edit_viewer(&state, |s| permitted(s)) && !allowed());
    }

    fn edit_viewer<T>(state: &AppState, change: impl FnOnce(&mut Session) -> T) -> T {
        change(state.lock().unwrap().session("viewer").unwrap())
    }

    pub(super) fn tagged_file_peer() -> VerifiedPeer {
        VerifiedPeer {
            peer_id: "p".into(),
            tailnet_name: "office.ts.net".into(),
            tags: vec!["tag:office".into()],
            tags_verified: true,
            tailscale_ip: Ipv4Addr::new(100, 64, 0, 1),
            host_name: "peer".into(),
            dns_name: "peer.office.ts.net".into(),
            verified_at_unix: now_unix().unwrap(),
            ttl_secs: 300,
        }
    }

    fn file_policy_for(peer: &VerifiedPeer) -> PeerTagPolicy {
        PeerTagPolicy {
            network: peer.tailnet_name.clone(),
            dns_suffix: peer.tag_dns_suffix().to_owned(),
            tags: peer.tags.clone(),
            ..Default::default()
        }
    }

    #[test]
    fn direct_file_stream_requires_fresh_membership_after_the_first_packet() {
        let home = disk::tests::Profile::new();
        let store = HostStore::for_dir(home.0.clone(), false);
        let peer = tagged_file_peer();
        let (state, gate, _rx) = receiving();
        edit_session(&state, |session| session.peer = Some(peer.clone()));
        let (plain, _) = file_stream_admission(&store, &gate, "secret", peer.clone(), |_| {
            panic!("unexpected CLI")
        })
        .unwrap();
        store
            .change_peer_tag_policy(&file_policy_for(&peer))
            .unwrap();
        assert!(store
            .admit_inbound(
                &plain.tailnet_name,
                &plain.peer_id,
                plain.tag_evidence_suffix(),
                &plain.tags,
            )
            .is_none());
        let (fresh, access) = file_stream_admission(&store, &gate, "secret", peer.clone(), |_| {
            store
                .set_default_inbound_policy(DefaultInboundPolicy::AlwaysApprove)
                .unwrap();
            Some(peer.clone())
        })
        .unwrap();
        edit_session(&state, |session| {
            session.host_auth_mode = Some(AuthMode::UnattendedPin);
            assert!(check_file_stream_session(session, &fresh, access).is_err());
            session.host_auth_mode = Some(AuthMode::HostApprovalPopup);
            check_file_stream_session(session, &fresh, access).unwrap();
            session.peer.as_mut().unwrap().dns_name = "peer.other.ts.net".into();
            assert!(check_file_stream_session(session, &fresh, access).is_err());
            session.peer = Some(peer.clone());
        });

        let restricted = file_stream_admission(&store, &gate, "secret", peer.clone(), |_| {
            store
                .set_peer_view_only(
                    &peer.tailnet_name,
                    &peer.peer_id,
                    &peer.host_name,
                    &peer.tailscale_ip.to_string(),
                    true,
                )
                .unwrap();
            Some(peer)
        });
        assert!(restricted.is_err());
    }

    #[test]
    fn peer_tag_policy_direct_stream_needs_verified_empty_tags_until_handoff() {
        let home = disk::tests::Profile::new();
        let store = HostStore::for_dir(home.0.clone(), false);
        let mut peer = tagged_file_peer();
        let mut policy = file_policy_for(&peer);
        policy.inactive_tags.clone_from(&policy.tags);
        policy.blocked_tags.push("tag:guest".into());
        store.change_peer_tag_policy(&policy).unwrap();
        peer.tags.clear();
        let (state, gate, _rx) = receiving();
        edit_session(&state, |s| s.peer = Some(peer.clone()));
        let admit = |proof| file_stream_admission(&store, &gate, "secret", peer.clone(), |_| proof);
        let (verified, access) = admit(Some(peer.clone())).unwrap();
        edit_session(&state, |s| {
            check_file_stream_session(s, &verified, access).unwrap();
        });
        assert!(admit(None).is_err());
        edit_session(&state, |s| {
            assert!(check_file_stream_session(s, &verified, access).is_err());
        });
        edit_entry(&state, |p| p.check_claim("host-session", "secret").unwrap());
    }

    #[test]
    fn only_the_bound_direct_stream_can_withdraw_session_tags() {
        let home = disk::tests::Profile::new();
        let store = HostStore::for_dir(home.0.clone(), false);
        let peer = tagged_file_peer();
        store
            .change_peer_tag_policy(&file_policy_for(&peer))
            .unwrap();
        let (state, _owner, _rx) = receiving();
        edit_session(&state, |s| s.peer = Some(peer.clone()));
        let bind = |token: &str, peer: &VerifiedPeer| {
            file_stream_gate(&state, "host-session".into(), "test".into(), token, peer)
        };
        let mut other = peer.clone();
        other.peer_id = "replacement".into();
        assert!(bind("wrong", &peer).is_err());
        assert!(bind("secret", &other).is_err());
        let mut expired = peer.clone();
        expired.ttl_secs = 0;
        assert!(bind("secret", &expired).is_err());
        let gate = bind("secret", &peer).unwrap();
        assert!(
            file_stream_admission(&store, &gate, "secret", peer.clone(), |_| Some(other)).is_err()
        );
        let late = file_stream_admission(&store, &gate, "secret", peer.clone(), |_| {
            edit_entry(&state, |p| p.claim("host-session", "secret").unwrap());
            None
        });
        assert!(late.is_err());
        edit_session(&state, |s| {
            assert_eq!(s.peer.as_ref().unwrap().tags, peer.tags);
        });
    }

    #[test]
    fn direct_stream_revocation_survives_a_late_success_and_blocks_an_earlier_grant() {
        let home = disk::tests::Profile::new();
        let store = HostStore::for_dir(home.0.clone(), false);
        let peer = tagged_file_peer();
        store
            .change_peer_tag_policy(&file_policy_for(&peer))
            .unwrap();
        for unavailable in [false, true] {
            let (state, gate, _rx) = receiving();
            edit_session(&state, |s| s.peer = Some(peer.clone()));
            let admit =
                |proof| file_stream_admission(&store, &gate, "secret", peer.clone(), |_| proof);
            let (approved, access) = admit(Some(peer.clone())).unwrap();
            let mut revoked = peer.clone();
            revoked.tags.clear();
            assert!(admit((!unavailable).then_some(revoked)).is_err());
            assert!(admit(Some(peer.clone())).is_err());
            edit_session(&state, |session| {
                assert!(session.peer.as_ref().unwrap().tags.is_empty());
                assert!(check_file_stream_session(session, &approved, access).is_err());
            });
            edit_entry(&state, |p| p.check_claim("host-session", "secret").unwrap());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn upload_offer_withholds_metadata_on_tag_loss_or_cancellation_during_lookup() {
        let (state, mut controls) = sender();
        let (gate, _) = queued_send(&state, 0);
        let peer = tagged_file_peer();
        let endpoint = SocketAddr::from((peer.tailscale_ip, 41730));
        let policy = file_policy_for(&peer);
        edit_viewer(&state, |session| session.peer = Some(peer));
        let offer = || WireMessage::FileOffer {
            transfer_id: gate.transfer_id.clone(),
            file_name: "test.txt".into(),
            size_bytes: 42,
            sha256_hex: "0".repeat(64),
            token: "one-use".into(),
            copy_path_to_clipboard: false,
        };
        let mut enabled = [PeerTagPolicy::default(), policy.clone()].into_iter();
        let denied = gate
            .publish_file_request(
                endpoint,
                || ready(Ok(enabled.next().unwrap())),
                |_| async { panic!("unexpected CLI") },
                || true,
                offer,
            )
            .await;
        assert!(denied.is_err());
        assert!(controls.is_empty());

        let changed = Cell::new(false);
        let denied = gate
            .publish_file_request(
                endpoint,
                || {
                    let mut current = policy.clone();
                    if changed.get() {
                        current.tags = vec!["tag:other".into()];
                    }
                    ready(Ok(current))
                },
                |peer| {
                    changed.set(true);
                    ready(Ok(peer))
                },
                || true,
                offer,
            )
            .await;
        assert!(denied.is_err());
        assert!(controls.is_empty());

        gate.publish_file_request(
            endpoint,
            || ready(Ok(policy.clone())),
            |peer| ready(Ok(peer)),
            || true,
            offer,
        )
        .await
        .unwrap();
        assert_eq!(controls.try_recv().unwrap(), offer());

        let denied = gate
            .publish_file_request(
                endpoint,
                || ready(Ok(policy.clone())),
                |mut peer| {
                    peer.tags.clear();
                    ready(Ok(peer))
                },
                || true,
                offer,
            )
            .await;
        assert!(denied.is_err());
        assert!(controls.is_empty());
        edit_viewer(&state, |s| {
            assert!(s.peer.as_ref().unwrap().tags.is_empty())
        });

        let pending = gate.publish_file_request(
            endpoint,
            || ready(Ok(policy.clone())),
            |_| {
                state.transfers.stop_session("viewer");
                std::future::pending()
            },
            || true,
            offer,
        );
        let result = timeout(
            CONTROL_TIMEOUT,
            cancellable_send(gate.cancel.clone(), pending),
        )
        .await
        .unwrap();
        assert_eq!(result.unwrap_err(), "Cancelled");
        assert!(controls.is_empty());
        assert_eq!(gate.tx.capacity(), gate.tx.max_capacity());
    }

    #[tokio::test]
    async fn file_attachment_requires_current_tags_for_the_dial_target() {
        let (state, _rx) = sender();
        let (gate, _) = queued_send(&state, 0);
        let peer = tagged_file_peer();
        let endpoint = SocketAddr::from((peer.tailscale_ip, 41730));
        let policy = file_policy_for(&peer);
        edit_viewer(&state, |s| s.peer = Some(peer.clone()));
        gate.check_attachment_tags(endpoint, &PeerTagPolicy::default(), |_| async {
            panic!("unexpected CLI")
        })
        .await
        .unwrap();
        gate.check_attachment_tags(endpoint, &policy, |peer| ready(Ok(peer)))
            .await
            .unwrap();
        let denied = gate
            .check_attachment_tags(endpoint, &policy, |mut peer| {
                peer.tags.clear();
                ready(Ok(peer))
            })
            .await;
        assert!(denied.is_err());
        // A slower successful lookup from the same second cannot undo revocation.
        assert!(gate
            .check_attachment_tags(endpoint, &policy, |_| ready(Ok(peer.clone())))
            .await
            .is_err());
        edit_viewer(&state, |s| {
            assert!(s.peer.as_ref().unwrap().tags.is_empty())
        });
        let other_tailnet = gate
            .check_attachment_tags(endpoint, &policy, |_| {
                let mut other = peer.clone();
                other.dns_name = "peer.other.ts.net".into();
                ready(Ok(other))
            })
            .await;
        assert!(other_tailnet.is_err());
        let other = "100.64.0.2:41730".parse().unwrap();
        assert!(gate
            .check_attachment_tags(other, &policy, |peer| ready(Ok(peer)))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn attachment_tls_failure_preserves_membership_but_failed_verification_revokes_it() {
        let peer = tagged_file_peer();
        let policy = file_policy_for(&peer);
        let mut other = peer.clone();
        other.peer_id = "replacement".into();
        for (connection, still_allowed) in [
            (Err(TailnetError::Tls("handshake timed out".into())), true),
            (Err(TailnetError::PeerNotVerified("unknown".into())), false),
            (Err(TailnetError::VerificationExpired), false),
            (
                Err(TailnetError::TailscaleUnavailable("offline".into())),
                false,
            ),
            (Err(TailnetError::TailscaleTimeout), false),
            (Ok(((), other)), false),
        ] {
            let (state, _rx) = sender();
            let (gate, target) = queued_send(&state, 0);
            edit_viewer(&state, |s| s.peer = Some(peer.clone()));
            let denied = gate
                .authorize_attachment(
                    &target.remote_id,
                    &policy,
                    connection,
                    || ready(Ok(policy.clone())),
                    || true,
                )
                .await;
            assert!(denied.is_err());
            assert_eq!(
                gate.authorize_file_action(&policy, Some(&peer), true)
                    .is_ok(),
                still_allowed
            );
            // A retry in the same second must work after a socket timeout,
            // but cannot bring back evidence invalidated by a failed lookup.
            let retry = gate
                .authorize_attachment(
                    &target.remote_id,
                    &policy,
                    Ok(((), peer.clone())),
                    || ready(Ok(policy.clone())),
                    || true,
                )
                .await;
            assert_eq!(retry.is_ok(), still_allowed);
        }
    }

    #[tokio::test]
    async fn peer_tag_policy_file_request_and_socket_cannot_borrow_a_newer_sessions_tags() {
        let (state, mut controls) = sender();
        let (gate, target) = queued_send(&state, 0);
        let live = tagged_file_peer();
        let endpoint = SocketAddr::from((live.tailscale_ip, 41730));
        edit_viewer(&state, |s| s.peer = Some(live.clone()));
        let mut earlier = live.clone();
        earlier.verified_at_unix -= 1;
        earlier.tags.push("tag:guest".into());
        let mut initial = file_policy_for(&live);
        initial.blocked_tags.push("tag:guest".into());
        initial.inactive_tags.push("tag:guest".into());
        let mut current = initial.clone();
        current.inactive_tags.clear();
        let mut policies = [initial.clone(), current.clone()].into_iter();
        let request = gate
            .publish_file_request(
                endpoint,
                || ready(Ok(policies.next().unwrap())),
                |_| ready(Ok(earlier.clone())),
                || true,
                || WireMessage::HostFilePick {
                    transfer_id: gate.transfer_id.clone(),
                    token: "private".into(),
                },
            )
            .await;
        assert!(request.is_err());
        assert!(controls.try_recv().is_err());
        let attachment = gate
            .authorize_attachment(
                &target.remote_id,
                &initial,
                Ok(((), earlier)),
                || ready(Ok(current)),
                || true,
            )
            .await;
        assert!(attachment.is_err());
        edit_viewer(&state, |s| assert_eq!(s.peer.as_ref(), Some(&live)));
    }

    #[tokio::test]
    async fn attachment_uses_the_socket_proof_and_observes_revocation_during_policy_read() {
        let (state, _rx) = sender();
        let (gate, target) = queued_send(&state, 0);
        let mut original = tagged_file_peer();
        original.verified_at_unix -= 2;
        let policy = file_policy_for(&original);
        edit_viewer(&state, |s| s.peer = Some(original.clone()));
        let mut proof = original;
        proof.verified_at_unix += 1;
        proof.tags = vec!["tag:other".into()];
        let open = PeerTagPolicy::default();
        let denied = gate
            .authorize_attachment(
                &target.remote_id,
                &open,
                Ok(((), proof.clone())),
                || {
                    edit_viewer(&state, |s| {
                        assert_eq!(s.peer.as_ref().unwrap().tags, proof.tags)
                    });
                    ready(Ok(policy))
                },
                || true,
            )
            .await;
        assert!(denied.is_err());

        let allowed = file_policy_for(&proof);
        gate.authorize_attachment(
            &target.remote_id,
            &open,
            Ok(((), proof.clone())),
            || ready(Ok(allowed.clone())),
            || true,
        )
        .await
        .unwrap();
        let denied = gate
            .authorize_attachment(
                &target.remote_id,
                &open,
                Ok(((), proof.clone())),
                || {
                    let mut revoked = proof;
                    revoked.tags.clear();
                    gate.bind_file_peer(&open, Ok(((), revoked))).unwrap();
                    ready(Ok(allowed))
                },
                || true,
            )
            .await;
        assert!(denied.is_err());

        let live = edit_viewer(&state, |s| s.peer.clone().unwrap());
        let cancelled = gate
            .authorize_attachment(
                &target.remote_id,
                &open,
                Ok(((), live)),
                || {
                    state.transfers.stop_session("viewer");
                    ready(Ok(PeerTagPolicy::default()))
                },
                || true,
            )
            .await;
        assert!(cancelled.is_err());
    }

    #[test]
    fn peer_tag_policy_paused_receive_rechecks_device_rights_after_open() {
        use AuthMode::{HostApprovalPopup, UnattendedPin};
        use PeerInboundPolicy::{AlwaysApprove, Blocked, Trusted};
        let home = disk::tests::Profile::new();
        let store = HostStore::for_dir(home.0.clone(), false);
        let peer = tagged_file_peer();
        let (state, gate, _rx) = receiving();
        edit_session(&state, |s| s.peer = Some(peer.clone()));
        let ip = peer.tailscale_ip.to_string();
        let cap = |enabled| {
            store
                .set_peer_view_only(
                    &peer.tailnet_name,
                    &peer.peer_id,
                    &peer.host_name,
                    &ip,
                    enabled,
                )
                .unwrap();
        };
        for paused in [true, false] {
            let mut policy = file_policy_for(&peer);
            policy.disabled = paused;
            if !paused {
                policy.inactive_tags.clone_from(&policy.tags);
            }
            store.change_peer_tag_policy(&policy).unwrap();
            for (rule, mode, capped, allowed) in [
                (Blocked, HostApprovalPopup, false, false),
                (AlwaysApprove, UnattendedPin, false, false),
                (AlwaysApprove, HostApprovalPopup, false, true),
                (Trusted, UnattendedPin, true, false),
                (Trusted, UnattendedPin, false, true),
            ] {
                store
                    .set_peer_inbound_policy(
                        &peer.tailnet_name,
                        &peer.peer_id,
                        &peer.host_name,
                        &ip,
                        rule,
                    )
                    .unwrap();
                cap(capped);
                edit_session(&state, |s| s.host_auth_mode = Some(mode));
                let result = gate.start_receive(
                    "test.txt",
                    42,
                    || gate.host_file_policy(&store),
                    |_| panic!("paused tags must not trigger a lookup"),
                    || true,
                    || {
                        assert!(allowed, "an unauthorized request reached the filesystem");
                        Downloads::under(home.0.clone())
                    },
                );
                assert_eq!(result.is_ok(), allowed, "{rule:?} {mode:?} capped={capped}");
            }
            // Permission can change while a slow destination is opening.
            let denied = gate.start_receive(
                "test.txt",
                42,
                || gate.host_file_policy(&store),
                |_| panic!("unexpected lookup"),
                || true,
                || {
                    let dir = Downloads::under(home.0.clone())?;
                    cap(true);
                    Ok(dir)
                },
            );
            assert!(denied.is_err());
            let dir = home.0.join("Downloads").join("TailnetDesk");
            assert!(std::fs::read_dir(dir).unwrap().next().is_none());
        }
        cap(false);
        edit_session(&state, |s| s.peer.as_mut().unwrap().ttl_secs = 0);
        assert!(gate
            .start_receive(
                "test.txt",
                42,
                || gate.host_file_policy(&store),
                |_| panic!("unexpected lookup"),
                || true,
                || panic!("expired peer reached disk"),
            )
            .is_err());
    }

    #[test]
    fn receive_rechecks_the_post_lookup_policy_and_cancel_before_creating_a_part() {
        let home = disk::tests::Profile::new();
        let (state, gate, _rx) = receiving();
        let peer = tagged_file_peer();
        let policy = file_policy_for(&peer);
        let mut earlier = peer.clone();
        earlier.verified_at_unix -= 1;
        edit_session(&state, |s| s.peer = Some(earlier));
        let mut changed = policy.clone();
        changed.tags = vec!["tag:other".into()];
        let mut policies = [policy.clone(), changed].into_iter();
        let denied = gate.start_receive(
            "test.txt",
            42,
            || Ok(policies.next().unwrap()),
            |_| Some(peer.clone()),
            || true,
            || Downloads::under(home.0.clone()),
        );
        assert!(denied.is_err());
        assert!(!home.0.join("Downloads").exists());
        edit_session(&state, |s| {
            assert_eq!(
                s.peer.as_ref().unwrap().verified_at_unix,
                peer.verified_at_unix
            );
        });

        let mut enabled = [PeerTagPolicy::default(), policy.clone()].into_iter();
        let denied = gate.start_receive(
            "test.txt",
            42,
            || Ok(enabled.next().unwrap()),
            |_| panic!("unexpected CLI"),
            || true,
            || Downloads::under(home.0.clone()),
        );
        assert!(denied.is_err());
        assert!(!home.0.join("Downloads").exists());

        let cancelled = gate.start_receive(
            "test.txt",
            42,
            || Ok(policy.clone()),
            |_| Some(peer),
            || true,
            || {
                let dir = Downloads::under(home.0.clone())?;
                state.transfers.stop_session("host-session");
                Ok(dir)
            },
        );
        assert!(cancelled.is_err());
        let dir = home.0.join("Downloads").join("TailnetDesk");
        assert!(std::fs::read_dir(dir).unwrap().next().is_none());
    }

    #[test]
    fn file_offer_requires_current_tags_on_the_original_connection() {
        let (state, gate, _rx) = receiving();
        let mut peer = tagged_file_peer();
        let mut earlier = peer.clone();
        earlier.verified_at_unix -= 1;
        edit_session(&state, |s| s.peer = Some(earlier.clone()));
        let policy = file_policy_for(&peer);
        gate.check_offer_tags(&PeerTagPolicy::default(), |_| panic!("unexpected CLI"))
            .unwrap();
        gate.check_offer_tags(&policy, |_| Some(earlier.clone()))
            .unwrap();
        assert!(gate.check_offer_tags(&policy, |_| None).is_err());
        edit_session(&state, |s| {
            let live = s.peer.as_ref().unwrap();
            assert!(live.tags.is_empty());
            assert_eq!(live.verified_at_unix, earlier.verified_at_unix);
        });
        // Even a newer snapshot taken before the failed probe is no longer evidence.
        assert!(gate
            .check_offer_tags(&policy, |_| Some(peer.clone()))
            .is_err());
        peer.tags.clear();
        assert!(gate
            .check_offer_tags(&policy, |_| Some(peer.clone()))
            .is_err());
        peer.tags.push("tag:office".into());
        let mut other_tailnet = peer.clone();
        other_tailnet.dns_name = "peer.other.ts.net".into();
        assert!(gate
            .check_offer_tags(&policy, |_| Some(other_tailnet))
            .is_err());
        let (replacement, _rx) = mpsc::channel(1);
        let result = gate.check_offer_tags(&policy, |_| {
            edit_session(&state, |s| s.sender = Some(replacement));
            Some(peer)
        });
        assert!(result.is_err());
    }

    #[test]
    fn native_selection_cannot_cross_resume_or_desktop_barrier() {
        let (tx, _rx) = mpsc::channel(1);
        let selection = SendPermit {
            label: "viewer-a-w0".into(),
            slots: Registry::default().send_slots("peer"),
            epoch: 5,
            tx: tx.clone(),
            endpoint: ("100.64.0.1:41730".parse().unwrap(), "expected".into()),
            remote_id: "host".into(),
        };
        assert!(selection.matches(&tx, 5));
        assert!(!selection.matches(&tx, 6));
        let (reconnected, _rx) = mpsc::channel(1);
        assert!(!selection.matches(&reconnected, 5));
    }

    pub(super) fn sender() -> (AppState, mpsc::Receiver<WireMessage>) {
        let state = AppState::default();
        let (tx, rx) = mpsc::channel(MAX_ACTIVE);
        let mut session = Session::new(
            transfer_info("viewer"),
            Some(tx),
            tokio::sync::oneshot::channel().0,
        );
        session.window_monitors.insert("viewer-w0".into(), vec![0]);
        state
            .lock()
            .unwrap()
            .viewers
            .insert("viewer".into(), session);
        (state, rx)
    }

    fn queued_send(state: &AppState, index: usize) -> (TransferGate, SendPermit) {
        let inner = state.lock().unwrap();
        let session = inner.viewer("viewer").unwrap();
        let mut registry = state.transfers.0.lock().unwrap();
        let target = SendPermit {
            label: "viewer-w0".into(),
            slots: registry.send_slots(&session.info.peer_id),
            epoch: session.desktop_generation,
            tx: session.sender.clone().unwrap(),
            endpoint: ("127.0.0.1:1".parse().unwrap(), "expected".into()),
            remote_id: session.remote_id.clone(),
        };
        let mut entry = pending();
        entry.is_host = false;
        entry.token = None;
        entry.dto.direction = "send";
        entry.dto.state = "queued";
        entry.dto.session_id = session.info.session_id.clone();
        entry.dto.transfer_id = index.to_string();
        let gate = TransferGate {
            state: state.clone(),
            session_id: entry.dto.session_id.clone(),
            transfer_id: entry.dto.transfer_id.clone(),
            tx: target.tx.clone(),
            cancel: entry.cancel.subscribe(),
        };
        registry.active.insert(gate.transfer_id.clone(), entry);
        (gate, target)
    }

    pub(super) fn waiting_host_picker() -> (AppState, TransferGate, mpsc::Receiver<WireMessage>) {
        let (state, gate, rx) = receiving();
        edit_session(&state, |session| {
            session.peer = Some(tagged_file_peer());
            session.info.capabilities.extend([
                tailnet_desk_protocol::EXT_HOST_FILE_PICKER.into(),
                tailnet_desk_protocol::EXT_DESKTOP_STATE.into(),
            ]);
            edit_entry(&state, |pending| {
                pending.dto.direction = "send";
                pending.dto.state = "selecting";
                pending.picker = Some(PickerBinding::new(session.desktop_generation, &gate.tx));
            });
        });
        (state, gate, rx)
    }

    #[test]
    fn cancelled_picker_during_tag_lookup_allows_retry_but_retains_id_and_capacity() {
        let (state, gate, _rx) = waiting_host_picker();
        let peer = tagged_file_peer();
        let lookup = gate.check_offer_tags(&file_policy_for(&peer), |_| {
            let mut inner = state.lock().unwrap();
            let session = inner.session("host-session").unwrap();
            let mut registry = state.transfers.0.lock().unwrap();
            assert!(registry.check_registration(session, "next", true).is_err());
            // FileCancel and the new request can be read back to back, before
            // the old worker observes its watch or sends its refusal.
            let old = registry.active.get_mut("test").unwrap();
            assert!(old.request_cancel());
            assert!(old.claim("host-session", "secret").is_err());
            registry.check_registration(session, "next", true).unwrap();
            assert!(registry.check_registration(session, "test", true).is_err());
            for i in 1..MAX_ACTIVE {
                let mut entry = pending();
                entry.dto.transfer_id = i.to_string();
                registry.active.insert(entry.dto.transfer_id.clone(), entry);
            }
            assert!(registry.check_registration(session, "next", true).is_err());
            Some(peer)
        });
        assert!(lookup.is_err());
    }

    #[test]
    fn only_unattached_pickers_yield_on_a_new_desktop_or_connection() {
        for claimed in [false, true] {
            for reconnect in [false, true] {
                let (state, _gate, _rx) = waiting_host_picker();
                let mut inner = state.lock().unwrap();
                let session = inner.session("host-session").unwrap();
                let mut registry = state.transfers.0.lock().unwrap();
                let old = registry.active.get_mut("test").unwrap();
                assert!(old.allowed(session));
                if claimed {
                    old.claim("host-session", "secret").unwrap();
                    assert!(old.request_cancel());
                }
                let (tx, _new_rx) = mpsc::channel(1);
                if reconnect {
                    session.sender = Some(tx);
                } else {
                    session.desktop_generation += 1;
                }
                assert!(!old.allowed(session));
                assert_eq!(
                    registry.check_registration(session, "next", true).is_ok(),
                    !claimed
                );
            }
        }
    }

    #[test]
    fn a_cancelled_queued_pick_yields_but_a_live_request_or_commit_must_finish() {
        for phase in ["queued", "selecting", "transferring"] {
            let (state, _rx) = sender();
            let (_gate, target) = queued_send(&state, 0);
            let inner = state.lock().unwrap();
            let session = inner.viewer("viewer").unwrap();
            let mut registry = state.transfers.0.lock().unwrap();
            let old = registry.active.get_mut("0").unwrap();
            old.picker = Some(PickerBinding::new(target.epoch, &target.tx));
            old.dto.direction = "receive";
            old.dto.state = phase;
            if phase == "transferring" {
                old.begin_commit().unwrap();
                assert!(!old.request_cancel());
            } else {
                assert!(old.request_cancel());
            }
            assert_eq!(
                registry.check_registration(session, "next", true).is_ok(),
                phase == "queued"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn return_selection_queues_with_uploads_and_rechecks_its_epoch() {
        let (state, _rx) = sender();
        state
            .lock()
            .unwrap()
            .session("viewer")
            .unwrap()
            .info
            .capabilities
            .extend([
                tailnet_desk_protocol::EXT_HOST_FILE_PICKER.into(),
                tailnet_desk_protocol::EXT_DESKTOP_STATE.into(),
            ]);
        let (first, a) = queued_send(&state, 0);
        let (second, b) = queued_send(&state, 1);
        let (request, target) = queued_send(&state, 2);
        {
            let mut registry = state.transfers.0.lock().unwrap();
            let pending = registry.active.get_mut("2").unwrap();
            pending.picker = Some(PickerBinding::new(target.epoch, &target.tx));
            pending.dto.direction = "receive";
        }
        let slot = first.wait_to_send(&a, || true).await.unwrap();
        let _other = second.wait_to_send(&b, || true).await.unwrap();
        let waiting = request.wait_to_send(&target, || true);
        tokio::pin!(waiting);
        assert!(timeout(Duration::from_millis(1), &mut waiting)
            .await
            .is_err());
        drop(slot);
        let picked = waiting.await.unwrap();
        assert_eq!(a.slots.available_permits(), 0);
        assert!(request.check_on(true).is_ok());
        state
            .lock()
            .unwrap()
            .session("viewer")
            .unwrap()
            .desktop_generation += 1;
        assert!(request.check_on(true).is_err());
        drop(picked);
        assert_eq!(a.slots.available_permits(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn three_and_eight_sends_share_two_peer_slots_until_completion() {
        for count in [3, 8] {
            let (state, mut offers) = sender();
            let mut jobs = std::collections::VecDeque::new();
            for index in 0..count {
                // Each independent selection obtains its own handle to the same queue.
                let (gate, target) = queued_send(&state, index);
                let (finish, done) = tokio::sync::oneshot::channel();
                let task = tokio::spawn(async move {
                    let slot = gate.wait_to_send(&target, || true).await.unwrap();
                    send_control(
                        &gate.tx,
                        WireMessage::FileOffer {
                            transfer_id: gate.transfer_id,
                            file_name: "test.txt".into(),
                            size_bytes: 0,
                            sha256_hex: format!("{:x}", Sha256::digest([])),
                            token: String::new(),
                            copy_path_to_clipboard: false,
                        },
                    )
                    .await
                    .unwrap();
                    done.await.unwrap();
                    drop(slot);
                });
                jobs.push_back((finish, task));
                tokio::task::yield_now().await;
            }
            let other = state.transfers.0.lock().unwrap().send_slots("other-peer");
            assert_eq!(other.available_permits(), 2);
            for index in 0..count {
                if index >= 2 {
                    assert!(timeout(Duration::from_secs(1), offers.recv())
                        .await
                        .is_err());
                    let (finish, task) = jobs.pop_front().unwrap();
                    finish.send(()).unwrap();
                    task.await.unwrap();
                }
                let message = timeout(Duration::from_secs(1), offers.recv())
                    .await
                    .unwrap();
                assert!(
                    matches!(message, Some(WireMessage::FileOffer { transfer_id, .. })
                    if transfer_id == index.to_string())
                );
            }
            for (finish, task) in jobs {
                finish.send(()).unwrap();
                task.await.unwrap();
            }
            assert_eq!(
                state
                    .transfers
                    .0
                    .lock()
                    .unwrap()
                    .send_slots("p")
                    .available_permits(),
                2
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn queued_send_cancels_without_waiting_for_active_transfers_and_stops_on_reconnect() {
        let (state, _rx) = sender();
        let (first, target) = queued_send(&state, 0);
        let active = target.slots.acquire_many(2).await.unwrap();
        let (second, next) = queued_send(&state, 1);
        let cancelled = first.wait_to_send(&target, || true);
        let stopped = second.wait_to_send(&next, || true);
        tokio::pin!(cancelled, stopped);
        let tick = Duration::from_millis(10);
        assert!(timeout(tick, &mut cancelled).await.is_err());
        assert!(timeout(tick, &mut stopped).await.is_err());
        assert!(state.transfers.0.lock().unwrap().active["0"].request_cancel());
        assert!(timeout(tick, cancelled).await.unwrap().is_err());
        assert!(timeout(tick, &mut stopped).await.is_err());
        state.transfers.stop_session("viewer");
        assert!(timeout(tick, stopped).await.unwrap().is_err());
        drop(active);
        let (tx, _new_rx) = mpsc::channel(1);
        state.lock().unwrap().session("viewer").unwrap().sender = Some(tx);
        let (fresh, resumed) = queued_send(&state, 2);
        let slot = fresh.wait_to_send(&resumed, || true).await.unwrap();
        assert_eq!(target.slots.available_permits(), 1);
        drop(slot);
        assert_eq!(target.slots.available_permits(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn queued_send_rechecks_channel_desktop_and_permission_on_admission() {
        for change in 0..5 {
            let (state, _rx) = sender();
            let (gate, target) = queued_send(&state, 0);
            let active = target.slots.acquire_many(2).await.unwrap();
            let waiting = gate.wait_to_send(&target, || change != 4);
            tokio::pin!(waiting);
            assert!(timeout(Duration::from_secs(1), &mut waiting).await.is_err());
            {
                let mut inner = state.lock().unwrap();
                let session = inner.session("viewer").unwrap();
                match change {
                    0 => session.sender = Some(mpsc::channel(1).0),
                    1 => session.info.view_only = true,
                    2 => session.desktop_generation += 1,
                    3 => session.window_monitors.clear(),
                    _ => {}
                }
            }
            drop(active);
            assert!(waiting.await.is_err());
            assert_eq!(target.slots.available_permits(), 2);
        }
    }

    #[test]
    fn list_keeps_live_progress_and_the_latest_twenty_in_this_session() {
        let mut registry = Registry::default();
        let mut live = pending();
        live.dto.bytes_sent = 14;
        for index in 0..25 {
            let mut record = live.dto.clone();
            record.transfer_id = index.to_string();
            record.state = "done";
            registry
                .history
                .push(record, Some(r"C:\private\name".into()), None, None);
        }
        registry.active.insert(live.dto.transfer_id.clone(), live);
        let mut other = pending();
        other.dto.session_id = "other".into();
        registry.history.push(other.dto, None, None, None);
        let records = registry.list("host-session", None);
        assert_eq!(records.len(), 21);
        assert_eq!(records[0].bytes_sent, 14);
        assert_eq!(records[1].transfer_id, "24");
        assert_eq!(records.last().unwrap().transfer_id, "5");
        assert!(!serde_json::to_string(&records).unwrap().contains("private"));
        assert!(registry.list("missing", None).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancel_after_the_last_data_leaves_the_outcome_to_the_peer() {
        let complete = || Reply::Complete {
            saved_name: Some("saved.txt".into()),
            path_copied: false,
        };
        // (what the peer answers to the cancel, outcome)
        for (answer, outcome) in [
            (Some(complete()), Ok(Some("saved.txt".to_owned()))),
            (Some(Reply::Cancelled), Err("Cancelled".to_owned())),
            (
                Some(Reply::Failed(transfer_reason::WRITE, None)),
                Err(transfer_reason::WRITE.to_owned()),
            ),
            (None, Err(UNCONFIRMED.to_owned())),
        ] {
            let (replies, mut rx) = mpsc::channel(2);
            let (cancel, mut cancelled) = watch::channel(false);
            let (tx, mut control) = mpsc::channel(1);
            let (reply, ()) = tokio::join!(
                confirmed(
                    SendPhase::Confirming,
                    Ok(tokio::io::sink()),
                    &mut rx,
                    &mut cancelled,
                    IDLE,
                    &tx,
                    "test"
                ),
                async {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    assert!(control.is_empty());
                    cancel.send_replace(true);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    assert!(matches!(
                        control.try_recv(),
                        Ok(WireMessage::FileCancel { transfer_id, .. }) if transfer_id == "test"
                    ));
                    if let Some(answer) = answer {
                        replies.try_send(answer).ok().unwrap();
                    }
                }
            );
            let result = reply.and_then(|reply| completion(reply, &mut None));
            assert_eq!(
                settle(result, true, SendPhase::Confirming).map(|o| o.saved_name),
                outcome
            );
        }
        // Before that, a cancel is a cancel, whatever error it causes.
        let stopped = settle(Err("Transfer stopped".into()), true, SendPhase::Cancellable);
        assert_eq!(stopped.err().unwrap(), "Cancelled");
        // An answer that is already there needs no cancel.
        let (replies, mut rx) = mpsc::channel(2);
        let (_cancel, mut cancelled) = watch::channel(true);
        replies.try_send(complete()).ok().unwrap();
        let (tx, control) = mpsc::channel(1);
        let reply = confirmed(
            SendPhase::Confirming,
            Ok(tokio::io::sink()),
            &mut rx,
            &mut cancelled,
            IDLE,
            &tx,
            "test",
        )
        .await;
        assert!(matches!(reply, Ok(Reply::Complete { .. })));
        assert!(control.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_large_file_has_time_to_be_saved_and_a_late_answer_still_counts() {
        const GIB: u64 = 1024 * 1024 * 1024;
        assert_eq!(save_wait(0), IDLE);
        assert_eq!(save_wait(4 * GIB), IDLE + Duration::from_secs(256));
        let complete = || Reply::Complete {
            saved_name: Some("saved.bin".into()),
            path_copied: false,
        };
        let short = Duration::from_secs(1);
        // (time until the peer answers, its answer, whether it was asked, outcome)
        for (delay, answer, asked, outcome) in [
            // A slow disk needs more than the usual 30 seconds.
            (Duration::from_secs(200), Some(complete()), false, "saved"),
            // It was saved just when the wait was over.
            (save_wait(4 * GIB) + short, Some(complete()), true, "saved"),
            (
                save_wait(4 * GIB) + short,
                Some(Reply::Cancelled),
                true,
                "File transfer timed out",
            ),
            (save_wait(4 * GIB) + short, None, true, UNCONFIRMED),
        ] {
            let (replies, mut rx) = mpsc::channel(2);
            let (cancel, mut cancelled) = watch::channel(false);
            let (tx, mut control) = mpsc::channel(1);
            let started = tokio::time::Instant::now();
            let (reply, _replies) = tokio::join!(
                confirmed(
                    SendPhase::Confirming,
                    Ok(tokio::io::sink()),
                    &mut rx,
                    &mut cancelled,
                    save_wait(4 * GIB),
                    &tx,
                    "test"
                ),
                async {
                    tokio::time::sleep(delay).await;
                    // A session stop can set the watch without a reply. FileCancel
                    // sets it before queuing the peer's acknowledgement.
                    if matches!(answer, None | Some(Reply::Cancelled)) {
                        cancel.send_replace(true);
                    }
                    if let Some(answer) = answer {
                        replies.try_send(answer).ok().unwrap();
                    }
                    replies
                }
            );
            assert!(started.elapsed() < save_wait(4 * GIB) + CONTROL_TIMEOUT + short);
            assert_eq!(
                matches!(control.try_recv(), Ok(WireMessage::FileCancel { .. })),
                asked
            );
            let result = reply.and_then(|reply| completion(reply, &mut None));
            let cancelled = *cancelled.borrow();
            match settle(result, cancelled, SendPhase::Confirming) {
                Ok(_) => assert_eq!(outcome, "saved"),
                Err(error) => assert_eq!(error, outcome),
            }
        }
    }

    #[tokio::test]
    async fn a_cancel_after_the_last_chunk_is_left_to_the_peer() {
        let data = vec![7; FILE_CHUNK_SIZE + 10];
        // (chunks written before the cancel, outcome)
        for (chunks, outcome) in [(1, Err("Transfer stopped".to_owned())), (2, Ok(None))] {
            let written = Cell::new(0);
            let mut wire = Vec::new();
            let result = write_chunks(
                &mut &data[..],
                &mut wire,
                &mut vec![0; FILE_CHUNK_SIZE],
                data.len() as u64,
                || match written.get() {
                    n if n == chunks => Err("Transfer stopped".into()),
                    _ => Ok(()),
                },
                |progress| {
                    if let ChunkProgress::Written(_) = progress {
                        written.set(written.get() + 1);
                    }
                },
            )
            .await;
            assert_eq!(result, outcome);
            assert_eq!(written.get(), chunks);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_a_pending_write_only_defers_to_the_peer_for_the_last_frame() {
        // An empty upload ends with its attachment. A picker attachment does not.
        for (attach, direction, size, last) in [
            (true, "send", 0, true),
            (true, "send", 1, false),
            (true, "receive", 0, false),
            (false, "send", 1, true),
            (false, "send", FILE_CHUNK_SIZE + 1, false),
        ] {
            let mut dto = pending().dto;
            dto.direction = direction;
            dto.total_bytes = size as u64;
            let mut phase = SendPhase::Cancellable;
            // One byte fits. Interrupt the pending write before another can be sent.
            let (mut stream, mut peer) = tokio::io::duplex(1);
            let (cancel, mut cancelled) = watch::channel(false);
            let upload = async {
                if attach {
                    write_attachment(
                        &mut stream,
                        &dto,
                        &mut phase,
                        "session".into(),
                        Zeroizing::new("token".into()),
                    )
                    .await?;
                } else {
                    let lost = write_chunks(
                        &mut &vec![7; size][..],
                        &mut stream,
                        &mut vec![0; FILE_CHUNK_SIZE],
                        dto.total_bytes,
                        || Ok(()),
                        |event| match event {
                            ChunkProgress::WritingLast => phase = SendPhase::Confirming,
                            ChunkProgress::Written(_) => panic!("write was not pending"),
                        },
                    )
                    .await?;
                    assert!(lost.is_none());
                }
                Ok(stream)
            };
            let (sent, ()) = tokio::join!(cancellable_send(cancelled.clone(), upload), async {
                peer.read_u8().await.unwrap();
                cancel.send_replace(true);
            });
            assert_eq!(sent.as_ref().err().map(String::as_str), Some("Cancelled"));
            let (replies, mut rx) = mpsc::channel(1);
            let (tx, control) = mpsc::channel(1);
            replies
                .try_send(Reply::Complete {
                    saved_name: Some("saved.txt".into()),
                    path_copied: true,
                })
                .ok()
                .unwrap();
            let reply = confirmed(phase, sent, &mut rx, &mut cancelled, IDLE, &tx, "test").await;
            assert!(control.is_empty());
            let result = reply.and_then(|reply| completion(reply, &mut dto.diag));
            let result = settle(result, true, phase);
            if last {
                let saved = result.unwrap();
                assert_eq!(saved.saved_name.as_deref(), Some("saved.txt"));
                assert!(saved.path_copied);
            } else {
                assert_eq!(result.err().unwrap(), "Cancelled");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_final_write_or_flush_still_waits_for_a_slow_commit() {
        let saved = || Reply::Complete {
            saved_name: Some("saved.bin".into()),
            path_copied: true,
        };
        for (failed_write, answer, expected) in [
            (true, Some(saved()), Ok(Some("saved.bin".to_owned()))),
            (false, Some(saved()), Ok(Some("saved.bin".to_owned()))),
            (
                false,
                Some(Reply::Failed(
                    transfer_reason::WRITE,
                    Some("write:112".into()),
                )),
                Err(transfer_reason::WRITE.to_owned()),
            ),
            (false, Some(Reply::Cancelled), Err("Cancelled".to_owned())),
            (false, None, Err(UNCONFIRMED.to_owned())),
        ] {
            let (stream, peer) = tokio::io::duplex(1);
            let mut buffered = tokio::io::BufWriter::new(stream);
            buffered.write_all(b"x").await.unwrap();
            drop(peer); // Flushing the pending byte now fails.
            let sent = if failed_write {
                Err("File connection closed".into())
            } else {
                Ok(buffered)
            };
            let (replies, mut rx) = mpsc::channel(1);
            let (_cancel, mut cancelled) = watch::channel(false);
            let (tx, control) = mpsc::channel(1);
            let silent = answer.is_none();
            let (reply, _replies) = tokio::join!(
                confirmed(
                    SendPhase::Confirming,
                    sent,
                    &mut rx,
                    &mut cancelled,
                    save_wait(4 * SAVE_RATE),
                    &tx,
                    "test"
                ),
                async {
                    tokio::time::sleep(IDLE + REASON_WAIT).await;
                    if let Some(answer) = answer {
                        replies.try_send(answer).ok().unwrap();
                    }
                    replies
                }
            );
            assert_eq!(control.is_empty(), !silent);
            let mut diag = None;
            let result = reply.and_then(|reply| completion(reply, &mut diag));
            if let Ok(saved) = &result {
                assert!(saved.path_copied);
            }
            if expected
                .as_ref()
                .is_err_and(|e| e == transfer_reason::WRITE)
            {
                assert_eq!(diag.as_deref(), Some("write:112"));
            }
            assert_eq!(
                settle(result, true, SendPhase::Confirming).map(|o| o.saved_name),
                expected
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_final_flush_does_not_start_a_new_save_wait() {
        let (stream, _peer) = tokio::io::duplex(1);
        let mut buffered = tokio::io::BufWriter::new(stream);
        buffered.write_all(b"xy").await.unwrap();
        let (_replies, mut rx) = mpsc::channel(1);
        let (_cancel, mut cancelled) = watch::channel(false);
        let (tx, mut control) = mpsc::channel(1);
        let started = tokio::time::Instant::now();
        let reply = confirmed(
            SendPhase::Confirming,
            Ok(buffered),
            &mut rx,
            &mut cancelled,
            IDLE,
            &tx,
            "test",
        )
        .await;
        assert_eq!(reply.err().unwrap(), UNCONFIRMED);
        assert!(started.elapsed() >= IDLE + CONTROL_TIMEOUT);
        assert!(started.elapsed() < IDLE + CONTROL_TIMEOUT + Duration::from_secs(1));
        assert!(matches!(
            control.try_recv(),
            Ok(WireMessage::FileCancel { .. })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn losing_the_control_channel_after_the_last_write_is_not_a_cancel() {
        let (replies, mut rx) = mpsc::channel(1);
        let (_cancel, mut cancelled) = watch::channel(true);
        let (tx, control) = mpsc::channel(1);
        drop(replies);
        let reply = confirmed(
            SendPhase::Confirming,
            Ok(tokio::io::sink()),
            &mut rx,
            &mut cancelled,
            IDLE,
            &tx,
            "test",
        )
        .await;
        assert!(control.is_empty());
        let result = reply.and_then(|reply| completion(reply, &mut None));
        assert_eq!(
            settle(result, true, SendPhase::Confirming).err().unwrap(),
            UNCONFIRMED
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_ack_beats_an_unblocked_withdrawal_after_a_cancelled_final_write() {
        let (replies, mut rx) = mpsc::channel(1);
        let (_cancel, mut cancelled) = watch::channel(true);
        let (tx, mut control) = mpsc::channel(1);
        let occupied = tx.reserve().await.unwrap();
        let (reply, ()) = tokio::join!(
            confirmed(
                SendPhase::Confirming,
                Err::<tokio::io::Sink, _>("Cancelled".into()),
                &mut rx,
                &mut cancelled,
                IDLE,
                &tx,
                "test"
            ),
            async {
                tokio::time::sleep(CONTROL_TIMEOUT / 2).await;
                drop(occupied);
                replies
                    .try_send(Reply::Failed(
                        transfer_reason::WRITE,
                        Some("write:112".into()),
                    ))
                    .ok()
                    .unwrap();
            }
        );
        assert!(control.try_recv().is_err());
        let mut diag = None;
        let result = reply.and_then(|reply| completion(reply, &mut diag));
        assert_eq!(
            settle(result, true, SendPhase::Confirming).err().unwrap(),
            transfer_reason::WRITE
        );
        assert_eq!(diag.as_deref(), Some("write:112"));
    }

    #[tokio::test(start_paused = true)]
    async fn queue_space_and_the_withdrawal_reply_share_one_deadline() {
        for cancelled_early in [true, false] {
            for release in [true, false] {
                let (_replies, mut rx) = mpsc::channel(1);
                let (_cancel, mut cancelled) = watch::channel(cancelled_early);
                let (tx, mut control) = mpsc::channel(1);
                let mut occupied = Some(tx.reserve().await.unwrap());
                let wait = if cancelled_early {
                    Duration::ZERO
                } else {
                    IDLE
                };
                let started = tokio::time::Instant::now();
                let (reply, ()) = tokio::join!(
                    confirmed(
                        SendPhase::Confirming,
                        Ok(tokio::io::sink()),
                        &mut rx,
                        &mut cancelled,
                        IDLE,
                        &tx,
                        "test"
                    ),
                    async {
                        tokio::time::sleep(wait + CONTROL_TIMEOUT / 2).await;
                        if release {
                            drop(occupied.take());
                        }
                    }
                );
                assert_eq!(reply.err().unwrap(), UNCONFIRMED);
                assert!(started.elapsed() >= wait + CONTROL_TIMEOUT);
                assert!(started.elapsed() < wait + CONTROL_TIMEOUT + Duration::from_secs(1));
                assert_eq!(
                    matches!(
                        control.try_recv(),
                        Ok(WireMessage::FileCancel { transfer_id, .. }) if transfer_id == "test"
                    ),
                    release
                );
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_stream_is_explained_by_the_reason_of_the_peer() {
        let closed = "File connection closed";
        let diag = Some("write:112".to_owned());
        for (answer, expected) in [
            (
                Some(Reply::Failed(transfer_reason::WRITE, diag.clone())),
                (transfer_reason::WRITE.to_owned(), diag),
            ),
            (Some(Reply::Cancelled), ("Cancelled".to_owned(), None)),
            (None, (closed.to_owned(), None)),
        ] {
            let (replies, mut rx) = mpsc::channel(2);
            let (failure, ()) = tokio::join!(stream_failure(&mut rx, closed), async {
                tokio::time::sleep(REASON_WAIT / 2).await;
                if let Some(answer) = answer {
                    replies.try_send(answer).ok().unwrap();
                }
            });
            assert_eq!(failure, expected);
        }
    }

    #[test]
    fn a_saved_file_stays_available_when_the_sender_could_not_be_told() {
        let mut dto = pending().dto;
        dto.state = "done";
        dto.saved_name = Some("test.txt".into());
        note_undelivered(&mut dto, "File control channel closed".into());
        let warning = dto.error.clone().unwrap();
        assert!(warning.starts_with("File saved, completion unconfirmed"));
        let mut history = TransferHistory::default();
        history.push(dto, Some(r"C:\Downloads\test.txt".into()), None, None);
        assert!(history.reveal_entry("host-session", "test", true).is_some());

        let mut failed = pending().dto;
        failed.state = "failed";
        failed.error = Some("Download failed".into());
        note_undelivered(&mut failed, "File control channel closed".into());
        assert_eq!(failed.error.as_deref(), Some("Download failed"));
    }

    /// The receiving side from the saved file to its list.
    #[tokio::test(start_paused = true)]
    async fn a_received_file_is_listed_as_saved_whatever_comes_after_that() {
        // (someone cancels in the last moment, the sender is still there)
        for (cancelled, connected) in [(false, true), (true, true), (true, false), (false, false)] {
            let (state, gate, mut rx) = receiving();
            seal(&state);
            if cancelled {
                let registry = state.transfers.0.lock().unwrap();
                assert!(!registry.active["test"].request_cancel());
            }
            let outcome = CompleteOutcome {
                saved_name: Some("test.txt".into()),
                path_copied: false,
            };
            let outcome = settle(Ok(outcome), cancelled, SendPhase::Cancellable).unwrap();
            let mut dto = pending().dto;
            dto.state = "done";
            dto.saved_name = outcome.saved_name.clone();
            let notice = saved_message(dto.transfer_id.clone(), &outcome);
            if !connected {
                rx.close();
            }
            let saved = (Some(r"C:\Downloads\test.txt".into()), None);
            conclude(&state.transfers, &gate.tx, &mut dto, Some(notice), saved).await;
            assert_eq!(dto.state, "done");
            assert_eq!(dto.error.is_none(), connected);
            assert_eq!(rx.try_recv().is_ok(), connected);
            let registry = state.transfers.0.lock().unwrap();
            assert!(registry.active.is_empty());
            let listed = registry.history.reveal_entry("host-session", "test", true);
            assert!(listed.is_some(), "not listed as saved");
        }
    }

    #[test]
    fn commit_and_cancel_are_mutually_exclusive() {
        let mut cancelled = pending();
        assert!(cancelled.request_cancel());
        assert!(!cancelled.request_cancel());
        assert!(cancelled.begin_commit().is_err());
        let mut committed = pending();
        committed.begin_commit().unwrap();
        assert!(!committed.copy_cancelled.get());
        // The saved file is not reported as cancelled, only its path copy is.
        assert!(!committed.request_cancel());
        assert!(!*committed.cancel.borrow());
        assert!(committed.copy_cancelled.get());
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_controls_wait_for_capacity_but_have_a_deadline() {
        let (tx, mut rx) = mpsc::channel(1);
        let notice = || WireMessage::FileCancel {
            transfer_id: "test".into(),
            reason: "Cancelled".into(),
        };
        tx.try_send(notice()).unwrap();
        let (result, _) = tokio::join!(send_control(&tx, notice()), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            rx.recv().await.unwrap()
        });
        result.unwrap();
        let started = tokio::time::Instant::now();
        assert!(send_control(&tx, notice()).await.is_err());
        assert!(started.elapsed() >= CONTROL_TIMEOUT);
        drop(rx);
        assert!(send_control(&tx, notice()).await.is_err());
    }

    #[test]
    fn stream_token_is_session_bound_and_one_shot() {
        let mut entry = pending();
        assert!(entry.claim("other", "secret").is_err());
        assert!(entry.claim("host-session", "wrong").is_err());
        assert!(entry.claim("host-session", "Xecret").is_err());
        assert!(entry.claim("host-session", "secreX").is_err());
        assert!(entry.claim("host-session", "secret").is_ok());
        assert!(entry.claim("host-session", "secret").is_err());
    }

    #[test]
    fn tray_counts_receives_even_after_the_token_is_consumed() {
        let transfers = Transfers::default();
        let mut outgoing = pending();
        outgoing.is_host = false;
        outgoing.dto.direction = "send";
        outgoing.token = None;
        transfers
            .0
            .lock()
            .unwrap()
            .active
            .insert("send".into(), outgoing);
        assert!(!transfers.has_active_receive());
        let mut incoming = pending();
        incoming.claim("host-session", "secret").unwrap();
        transfers
            .0
            .lock()
            .unwrap()
            .active
            .insert("receive".into(), incoming);
        assert!(transfers.has_active_receive());
        transfers.0.lock().unwrap().active.remove("receive");
        assert!(!transfers.has_active_receive());
    }

    #[test]
    fn closing_or_revoking_stops_only_the_matching_session() {
        let transfers = Transfers::default();
        transfers
            .0
            .lock()
            .unwrap()
            .active
            .insert("file".into(), pending());
        transfers.stop_session("other");
        assert!(!*transfers.0.lock().unwrap().active["file"].cancel.borrow());
        transfers.stop_session("host-session");
        let mut registry = transfers.0.lock().unwrap();
        assert!(registry
            .active
            .get_mut("file")
            .unwrap()
            .claim("host-session", "secret")
            .is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn drop_claim_waits_once_for_native_dispatch_then_reports_missing_or_expired_permission()
    {
        let state = AppState::default();
        let label = "viewer-a-w0";
        let start = tokio::time::Instant::now();
        let (result, ()) = tokio::join!(state.transfers.claim_drop(label, "late"), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            record_drop(&state, label, &["late".into()]);
        });
        assert_eq!(result.unwrap(), PathBuf::from("late"));
        assert_eq!(start.elapsed(), Duration::from_millis(150));
        record_drop(&state, label, &["old".into()]);
        state
            .transfers
            .0
            .lock()
            .unwrap()
            .drops
            .get_mut(label)
            .unwrap()[0]
            .0 -= DROP_TTL;
        for path in ["old", "late", "missing"] {
            let error = state.transfers.claim_drop(label, path).await.unwrap_err();
            assert!(error.starts_with("Drop a local file"));
            assert!(error.contains("permission missing or expired"));
        }
    }

    #[test]
    fn two_overlapping_eight_file_drops_keep_every_one_shot_grant() {
        let state = AppState::default();
        let label = "viewer-a-w0";
        for batch in 0..2 {
            let paths: Vec<_> = (0..8)
                .map(|n| PathBuf::from(format!("{batch}-{n}")))
                .collect();
            record_drop(&state, label, &paths);
        }
        for n in 0..8 {
            for batch in 0..2 {
                let path = format!("{batch}-{n}");
                assert_eq!(
                    state.transfers.consume_drop(label, &path),
                    Some(PathBuf::from(&path))
                );
                assert!(state.transfers.consume_drop(label, &path).is_none());
            }
        }
    }

    #[test]
    fn overlapping_drops_keep_one_shot_permissions_with_independent_expiry() {
        let state = AppState::default();
        let label = "viewer-a-w0";
        let take = |name| state.transfers.consume_drop(label, name);
        record_drop(&state, label, &["a".into(), "b".into()]);
        assert!(take("a").is_some());
        record_drop(&state, label, &["c".into()]);
        for file in ["b", "c"] {
            assert!(take(file).is_some());
            assert!(take(file).is_none());
        }
        record_drop(&state, label, &["old".into()]);
        {
            let mut registry = state.transfers.0.lock().unwrap();
            registry.drops.get_mut(label).unwrap()[0].0 -= DROP_TTL;
        }
        record_drop(&state, label, &["new".into()]);
        assert!(take("old").is_none());
        assert!(take("new").is_some());
        record_drop(&state, label, &vec!["over".into(); MAX_ACTIVE + 1]);
        assert!(take("over").is_none());
        for _ in 0..=MAX_ACTIVE {
            record_drop(&state, label, &["repeat".into()]);
        }
        assert_eq!(
            state.transfers.0.lock().unwrap().drops[label].len(),
            MAX_ACTIVE
        );
    }

    #[test]
    fn native_drop_authorizes_one_matching_path_and_window() {
        let state = AppState::default();
        let file = r"C:\docs\a.txt";
        record_drop(&state, "viewer-a-w0", &[file.into()]);
        assert!(state.transfers.consume_drop("viewer-b-w0", file).is_none());
        assert!(state
            .transfers
            .consume_drop("viewer-a-w0", r"C:\docs\b.txt")
            .is_none());
        assert_eq!(
            state.transfers.consume_drop("viewer-a-w0", file),
            Some(PathBuf::from(file))
        );
        assert!(state.transfers.consume_drop("viewer-a-w0", file).is_none());
        record_drop(&state, "viewer-a-w1", &[file.into()]);
        record_drop(&state, "viewer-b-w0", &[file.into()]);
        state.transfers.stop_session("a");
        assert!(state.transfers.consume_drop("viewer-a-w1", file).is_none());
        assert!(state.transfers.consume_drop("viewer-b-w0", file).is_some());
    }

    #[test]
    fn the_receive_folder_is_the_one_that_the_receiver_uses() {
        let home = disk::tests::Profile::new();
        let state = AppState::default();
        for service in [false, true] {
            {
                let mut inner = state.lock().unwrap();
                let config = inner.config();
                inner.service_host = service.then(|| crate::host::bridge::Snapshot {
                    config,
                    session: None,
                    pending: vec![],
                    device_access: None,
                });
            }
            let mut asked = None;
            let open = |custom: Option<&Path>, service| {
                asked = Some((custom.is_some(), service));
                Downloads::under(home.0.clone())
            };
            receive_folder(&state, 7, None, || Ok(()), open).unwrap();
            assert_eq!(asked, Some((false, service)));
        }
    }

    #[test]
    fn locked_settings_touch_no_folder_and_keep_the_choice() {
        let home = disk::tests::Profile::new();
        let state = AppState::default();
        let path = home.0.components().collect::<PathBuf>();
        let dir = path.to_str();
        // Choosing the folder does not even test whether it can be written to.
        let missing = path.join("missing");
        let refused = || Err("locked".to_owned());
        for folder in [&path, &missing] {
            let done = picker::checked_root(Some(folder), refused);
            assert_eq!(done.err().unwrap(), "locked");
        }
        let root = picker::checked_root(Some(&path), || Ok(())).unwrap().root;
        state.transfers.0.lock().unwrap().candidate = Some(picker::Candidate::new(7, root));

        let locked = || Err("locked".to_owned());
        for dir in [dir, None] {
            let done = receive_folder(&state, 7, dir, locked, |_, _| panic!("opened a folder"));
            assert_eq!(done.err().unwrap(), "locked");
        }
        // Once unlocked, the same choice is saved.
        receive_folder(&state, 7, dir, || Ok(()), Downloads::for_receiver).unwrap();
    }

    #[test]
    fn file_transfer_dto_omits_empty_diag_and_preserves_sanitized_code() {
        let mut entry = pending();
        let json_none = serde_json::to_string(&entry.dto).unwrap();
        assert!(!json_none.contains("diag"));
        entry.dto.diag = transfer_reason::sanitize_diag(Some("admin_membership:5"));
        let json_some = serde_json::to_string(&entry.dto).unwrap();
        assert!(json_some.contains(r#""diag":"admin_membership:5""#));
        entry.dto.diag = transfer_reason::sanitize_diag(Some(r"C:\Users\secret:5"));
        assert!(entry.dto.diag.is_none());
    }
}
