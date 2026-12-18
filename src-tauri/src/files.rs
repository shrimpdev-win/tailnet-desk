//! Session-bound control messages, with a separate pinned TLS stream per file.
mod disk;
mod history;
pub(crate) mod host_pick;
pub(crate) mod inbox;
mod picker;
mod reveal;
pub(crate) use reveal::handle_remote_reveal;

use crate::{
    state::{now_unix, AppState, Session, UiPreferencesDto, R},
    transport::{blocking, packet, write},
};
use disk::{Downloads, Partial, Root};
use history::TransferHistory;
use rand::{rngs::OsRng, RngCore};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};
use tailnet_desk_input::{clipboard_sequence, ClipboardBridge, Win32ClipboardBridge};
use tailnet_desk_protocol::{
    decode_file_chunk, encode_file_chunk, sanitize_transfer_filename, transfer_reason, DesktopKind,
    WireMessage, EXT_FILE_TRANSFER, FILE_CHUNK_SIZE, MAX_FILE_TRANSFER_BYTES,
};
use tailnet_desk_service::query_active_input_desktop;
use tailnet_desk_tailnet::{TailnetTlsClient, TailnetTlsStream, VerifiedPeer};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore},
    time::timeout,
};
use zeroize::Zeroizing;

const IDLE: Duration = Duration::from_secs(30);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_ACTIVE: usize = 8;
// Match the service host's concurrent receive limit across picker and drop jobs.
const MAX_SENDS_PER_PEER: usize = 2;
// Each native event grants up to eight paths, independently of running jobs.
const MAX_DROP_FILES: usize = 8;
const MAX_DROP_BATCHES: usize = 8;
const DROP_TTL: Duration = Duration::from_secs(10);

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
}

fn random_hex() -> String {
    format!("{:016x}{:016x}", OsRng.next_u64(), OsRng.next_u64())
}

fn interactive() -> bool {
    query_active_input_desktop().ok() == Some(DesktopKind::Default)
}

enum Reply {
    Accepted,
    Complete(Option<String>),
    Failed(&'static str, Option<String>),
    Attached(Box<TailnetTlsStream>),
}

struct Pending {
    is_host: bool,
    picker_epoch: Option<u64>,
    dto: FileTransferDto,
    token: Option<Zeroizing<String>>,
    replies: mpsc::Sender<Reply>,
    cancel: watch::Sender<bool>,
    sealed: bool,
}

#[derive(Default)]
struct Registry {
    active: HashMap<String, Pending>,
    send_slots: HashMap<String, Weak<Semaphore>>,
    drops: HashMap<String, Vec<(Instant, Vec<PathBuf>)>>,
    history: TransferHistory,
    remote_reveals: HashMap<(String, String), oneshot::Sender<Result<(), &'static str>>>,
    reveal_times: HashMap<String, std::collections::VecDeque<Instant>>,
    candidate: Option<picker::Candidate>,
}

impl Registry {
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

    fn list(&self, id: &str) -> Vec<FileTransferDto> {
        let mut active: Vec<_> = self
            .active
            .values()
            .filter(|job| job.dto.session_id == id)
            .map(|job| job.dto.clone())
            .collect();
        active.sort_unstable_by(|a, b| a.transfer_id.cmp(&b.transfer_id));
        active.extend(self.history.recent(id));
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

struct Job {
    is_host: bool,
    offer_sent: bool,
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
        && !session.desktop_held.get()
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
            epoch: session.display_epoch,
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
        if !default_desktop || self.tx.is_closed() {
            return Err("Transfer permission revoked".into());
        }
        // Match register/commit lock order. Release both guards before any I/O.
        let mut inner = self.state.lock()?;
        if let Some(target) = target.filter(|t| t.label != "main") {
            inner.check_viewer(&target.label, &self.session_id)?;
        }
        let session = inner.session(&self.session_id)?;
        if !permitted(session)
            || target.is_some_and(|t| !t.matches(&self.tx, session.display_epoch))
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
        if registry
            .active
            .get(&self.transfer_id)
            .is_none_or(|p| p.sealed || p.dto.session_id != self.session_id || !p.allowed(session))
            || self.cancel.has_changed().is_err()
            || *self.cancel.borrow()
        {
            return Err("Transfer stopped".into());
        }
        Ok(())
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
            || permit.is_some_and(|permit| !permit.matches(&tx, session.display_epoch))
        {
            return Err("Connection changed during file selection".into());
        }
        let mut registry = state
            .transfers
            .0
            .lock()
            .map_err(|_| "Transfers unavailable")?;
        if registry.active.len() >= MAX_ACTIVE
            || (picker
                && registry
                    .active
                    .values()
                    .any(|p| p.picker_epoch.is_some() && p.dto.session_id == session_id))
            || registry.active.contains_key(&offer.id)
            || registry.history.contains(&offer.id)
        {
            return Err("File transfer busy".into());
        }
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
        };
        registry.active.insert(
            dto.transfer_id.clone(),
            Pending {
                dto: dto.clone(),
                is_host,
                picker_epoch: picker.then_some(session.display_epoch),
                token: is_host.then_some(offer.token),
                replies,
                cancel,
                sealed: false,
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

    fn emit(&self) {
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
                    Ok(inner
                        .viewer(&self.dto.session_id)?
                        .window_monitors
                        .keys()
                        .cloned()
                        .collect())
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
        timeout(IDLE, self.replies.recv())
            .await
            .map_err(|_| "File transfer timed out")?
            .ok_or_else(|| "File transfer stopped".into())
    }

    async fn finish(mut self, result: R<Option<String>>) {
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
        let result = if cancelled {
            Err("Cancelled".into())
        } else {
            result
        };
        let notice = match result {
            Ok(saved) => {
                self.dto.saved_name = saved.clone();
                self.dto.state = "done";
                self.dto.diag = None;
                receive.then_some(WireMessage::FileComplete {
                    transfer_id,
                    ok: true,
                    saved_path_label: saved,
                    reason: None,
                    diag: None,
                })
            }
            Err(e) if cancelled || e == "Cancelled" => {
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
        // A cancelled waiter has no remote transfer to cancel.
        let mut reserved = None;
        if let Some(notice) = notice.filter(|_| receive || self.offer_sent) {
            match reserve_control(&self.tx).await {
                Ok(permit) => reserved = Some((permit, notice)),
                Err(error) => {
                    tracing::warn!("File transfer status could not be delivered");
                    if self.dto.state == "done" {
                        self.dto.state = "failed";
                        self.dto.error =
                            Some(format!("File saved, completion unconfirmed: {error}"));
                    } else if self.dto.error.is_none() {
                        self.dto.error = Some(error);
                    }
                }
            }
        }
        // Publish history before either the peer or a local window can request a reveal.
        {
            let state = self.app.state::<AppState>();
            let mut registry = state.transfers.0.lock().unwrap_or_else(|e| e.into_inner());
            registry.active.remove(&self.dto.transfer_id);
            registry.history.push(
                self.dto.clone(),
                self.local_path.take(),
                self.root_dir.take(),
            );
        }
        if let Some((permit, notice)) = reserved {
            permit.send(notice);
        }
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

async fn start_files(
    app: &AppHandle,
    id: &str,
    permit: SendPermit,
    paths: Vec<PathBuf>,
) -> R<Vec<FileTransferDto>> {
    // Register the whole batch before any job competes for a peer's send slots.
    let sources = blocking(move || {
        paths
            .into_iter()
            .map(|path| {
                let (source, name, size) = disk::source(&path)?;
                Ok((source, name, size, path))
            })
            .collect::<R<Vec<_>>>()
    })
    .await?;
    let mut jobs = Vec::with_capacity(sources.len());
    for (source, name, size, original) in sources {
        let offer = Offer {
            id: random_hex(),
            name,
            size,
            token: Zeroizing::default(),
        };
        let mut job = Job::register(app, id, offer, Route::Upload(&permit))?;
        job.local_path = Some(original);
        jobs.push((job, source));
    }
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
            let mut cancel = job.cancel.clone();
            let result = tokio::select! {
                biased;
                _ = cancel.wait_for(|v| *v) => Err("Cancelled".into()),
                result = send(&mut job, tokio::fs::File::from_std(source), target) => result,
            };
            job.finish(result).await;
            // Keep the peer slot through FileComplete or the terminal cancellation notice.
            drop(slot);
        });
    }
    Ok(result)
}

async fn attach_stream(
    job: &Job,
    target: SendPermit,
    token: Zeroizing<String>,
) -> R<TailnetTlsStream> {
    let gate = job.gate();
    gate.check()?;
    let (mut stream, verified) =
        TailnetTlsClient::connect_verified(target.endpoint.0, Some(target.endpoint.1))
            .await
            .map_err(|_| "File TLS connection failed")?;
    gate.check()?;
    {
        let state = job.app.state::<AppState>();
        let inner = state.lock()?;
        let current = inner.viewer(&job.dto.session_id)?;
        let expected = current.peer.as_ref().ok_or("Missing verified peer")?;
        if verified.peer_id != expected.peer_id
            || verified.tailnet_name != expected.tailnet_name
            || verified.tailscale_ip != expected.tailscale_ip
            || verified.is_expired(now_unix()?)
            || current.remote_id != target.remote_id
            || !target.tx.same_channel(&job.tx)
        {
            return Err("File transfer peer changed".into());
        }
    }
    write(
        &mut stream,
        WireMessage::FileStreamAttach {
            session_id: target.remote_id,
            transfer_id: job.dto.transfer_id.clone(),
            token: token.to_string(),
        },
    )
    .await?;
    Ok(stream)
}

async fn send(job: &mut Job, mut source: tokio::fs::File, target: SendPermit) -> R<Option<String>> {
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
    send_control(
        &job.tx,
        WireMessage::FileOffer {
            transfer_id: job.dto.transfer_id.clone(),
            file_name: job.dto.file_name.clone(),
            size_bytes: job.dto.total_bytes,
            sha256_hex: format!("{:x}", hash.finalize()),
            token: token.to_string(),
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
    while job.dto.bytes_sent < job.dto.total_bytes {
        let n = (job.dto.total_bytes - job.dto.bytes_sent).min(FILE_CHUNK_SIZE as u64) as usize;
        source
            .read_exact(&mut buffer[..n])
            .await
            .map_err(|_| "Cannot read source file")?;
        let chunk = encode_file_chunk(job.dto.bytes_sent, &buffer[..n])
            .map_err(|_| "Invalid file chunk")?;
        gate.check()?;
        timeout(IDLE, stream.write_all(&chunk))
            .await
            .map_err(|_| "File write timeout")?
            .map_err(|_| "File connection closed")?;
        job.advance(n);
    }
    // Drain buffered TLS records before waiting on the separate control stream.
    gate.check()?;
    timeout(IDLE, stream.flush())
        .await
        .map_err(|_| "File flush timeout")?
        .map_err(|_| "File connection closed")?;
    match job.reply().await? {
        Reply::Complete(name) => Ok(name),
        Reply::Failed(reason, diag) => {
            job.dto.diag = diag;
            Err(reason.into())
        }
        _ => Err("Invalid file transfer response".into()),
    }
}

async fn read_chunk(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
    requested: Option<&str>,
) -> R<(u64, Vec<u8>)> {
    let wire = timeout(IDLE, packet(stream, FILE_CHUNK_SIZE * 2 + 8))
        .await
        .map_err(|_| "File read timeout")??;
    let (offset, bytes, consumed) = decode_file_chunk(&wire).map_err(|_| {
        requested
            .and_then(|id| host_pick::cancel_reason(&wire, id))
            .unwrap_or("Invalid file frame")
    })?;
    if consumed != wire.len() {
        return Err("Trailing file data".into());
    }
    Ok((offset, bytes))
}

// A closed producer means cancellation, including for an empty transfer.
// Only an explicit Finish can authorize verification and publication.
enum DiskWrite {
    Chunk(u64, Vec<u8>),
    Finish,
}

fn consume_writes(
    mut rx: mpsc::Receiver<DiskWrite>,
    mut append: impl FnMut(u64, &[u8]) -> Result<(), String>,
) -> Result<(), String> {
    while let Some(write) = rx.blocking_recv() {
        match write {
            DiskWrite::Chunk(offset, bytes) => append(offset, &bytes)?,
            DiskWrite::Finish => return Ok(()),
        }
    }
    Err("Transfer stopped".into())
}

async fn receive(job: &mut Job, source: Incoming) -> R<Option<String>> {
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
    let receive_dir = job.receive_dir.take();
    let gate = job.gate();
    let (ready, init) = oneshot::channel();
    let (tx, rx) = mpsc::channel(4);
    let worker = tokio::task::spawn_blocking(move || {
        gate.check()?;
        let dir = Downloads::for_receiver(receive_dir.as_deref(), service_inbox)
            .map_err(|_| disk::UNAVAILABLE)?;
        gate.check()?;
        let (mut partial, saved) = Partial::create(dir, &name, size)?;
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
            let (offset, bytes) = read_chunk(
                &mut stream,
                requested.then_some(job.dto.transfer_id.as_str()),
            )
            .await?;
            let n = bytes.len();
            if offset != job.dto.bytes_sent || n == 0 || n as u64 > size - job.dto.bytes_sent {
                return Err("Invalid file chunk".into());
            }
            if tx.send(DiskWrite::Chunk(offset, bytes)).await.is_err() {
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
    Ok(Some(saved))
}

fn validate_offer(offer: &Offer, hash: &str) -> R<()> {
    if offer.id.is_empty()
        || offer.id.len() > 128
        || offer.token.len() < 32
        || offer.token.len() > 128
        || hash.len() != 64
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
        WireMessage::HostFilePick { transfer_id, token } => {
            return host_pick::admit(app, id, transfer_id, Zeroizing::new(token));
        }
        WireMessage::FileOffer {
            transfer_id,
            file_name,
            size_bytes,
            sha256_hex,
            token,
        } => {
            let offer = Offer {
                id: transfer_id.clone(),
                name: file_name,
                size: size_bytes,
                token: Zeroizing::new(token),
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
        } => {
            let reply = if ok {
                let name = saved_path_label.and_then(|name| sanitize_transfer_filename(&name).ok());
                Reply::Complete(name)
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
        }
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
    let state = app.state::<AppState>();
    let mut inner = state.lock()?;
    let session = inner.session(&session_id)?;
    let expected = session.peer.as_ref().ok_or("Missing verified peer")?;
    if !permitted(session)
        || session.endpoint.is_some()
        || expected.peer_id != peer.peer_id
        || expected.tailnet_name != peer.tailnet_name
        || expected.tailscale_ip != peer.tailscale_ip
        || peer.is_expired(now_unix()?)
        || !interactive()
    {
        return Err("Unauthorized file stream".into());
    }
    let mut registry = state
        .transfers
        .0
        .lock()
        .map_err(|_| "Transfers unavailable")?;
    let pending = registry
        .active
        .get_mut(&transfer_id)
        .ok_or("Unknown file transfer")?;
    if !pending.allowed(session) {
        return Err("Unauthorized file stream".into());
    }
    pending.claim(&session_id, &token)?;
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
    fn allowed(&self, session: &Session) -> bool {
        match self.picker_epoch {
            Some(epoch) => {
                supports_picker(session)
                    && self.is_host == (self.dto.direction == "send")
                    && epoch == session.display_epoch
            }
            None => supports_transfer(session) && self.is_host == (self.dto.direction == "receive"),
        }
    }

    fn request_cancel(&self) -> bool {
        !self.sealed && !self.cancel.send_replace(true)
    }

    fn begin_commit(&mut self) -> R<()> {
        if self.sealed || *self.cancel.borrow() {
            return Err("Cancelled".into());
        }
        self.sealed = true;
        Ok(())
    }

    fn claim(&mut self, id: &str, token: &str) -> R<()> {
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
    Ok(registry.list(&session_id))
}

#[tauri::command]
pub(crate) async fn pick_file_receive_dir(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> R<Option<String>> {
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
    let folder = blocking(move || picker::checked_root(Some(&path))).await?;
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
        let selected = {
            let mut registry = state
                .transfers
                .0
                .lock()
                .map_err(|_| "Transfers unavailable")?;
            picker::Candidate::consume(&mut registry.candidate, owner, dir.as_deref())?
        };
        let folder = Downloads::open_configured(dir.as_deref().map(Path::new))?;
        if selected.is_some_and(|root| root != folder.root) {
            return Err(disk::UNAVAILABLE.into());
        }
        folder.root.probe()?;
        // Keep the directory tree locked through the preference commit.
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
        Win32ClipboardBridge::new()
            .write_text(text)
            .map_err(|_| "Cannot copy transfer path")?;
        Ok(clipboard_sequence())
    })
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
    use tailnet_desk_protocol::QualityProfile;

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
                tx.send(DiskWrite::Chunk(i, vec![i as u8])).await.unwrap();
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
            picker_epoch: None,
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
            },
            token: Some(Zeroizing::new("secret".into())),
            replies: mpsc::channel(2).0,
            cancel: watch::channel(false).0,
            sealed: false,
        }
    }

    fn transfer_info(id: &str) -> SessionInfoDto {
        SessionInfoDto {
            is_host: false,
            privacy_paused: false,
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
            reconnect_max: 5,
            display_state: "ready".into(),
            uipi_blocked: false,
            can_add_virtual_display: false,
            can_remove_virtual_display: false,
            managed_virtual_ids: vec![],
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
            epoch: session.display_epoch,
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
            pending.picker_epoch = Some(target.epoch);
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
            .display_epoch += 1;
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
                    2 => session.display_epoch += 1,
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
                .push(record, Some(r"C:\private\name".into()), None);
        }
        registry.active.insert(live.dto.transfer_id.clone(), live);
        let mut other = pending();
        other.dto.session_id = "other".into();
        registry.history.push(other.dto, None, None);
        let records = registry.list("host-session");
        assert_eq!(records.len(), 21);
        assert_eq!(records[0].bytes_sent, 14);
        assert_eq!(records[1].transfer_id, "24");
        assert_eq!(records.last().unwrap().transfer_id, "5");
        assert!(!serde_json::to_string(&records).unwrap().contains("private"));
        assert!(registry.list("missing").is_empty());
    }

    #[test]
    fn commit_and_cancel_are_mutually_exclusive() {
        let mut cancelled = pending();
        assert!(cancelled.request_cancel());
        assert!(!cancelled.request_cancel());
        assert!(cancelled.begin_commit().is_err());
        let mut committed = pending();
        committed.begin_commit().unwrap();
        assert!(!committed.request_cancel());
        assert!(!*committed.cancel.borrow());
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
