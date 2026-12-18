//! Native clipboard access. All windows and both session roles share one
//! Windows clipboard, so a remote write must be invisible to every watcher.
use crate::{
    state::{AppState, Inner, Session, R},
    transport::blocking,
};
use serde::Serialize;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, LazyLock, Mutex,
    },
    time::Duration,
};
use tailnet_desk_input::{
    clipboard_digest, clipboard_sequence, ClipboardPayload, Win32ClipboardBridge,
    MAX_CLIPBOARD_UTF8_BYTES,
};
use tailnet_desk_protocol::{
    encode_clipboard_image_chunks, encode_wire_message, ControlCommand, DesktopKind, WireMessage,
    EXT_CLIPBOARD_IMAGE, EXT_CLIPBOARD_SYNC, MAX_CLIPBOARD_TEXT_WIRE_BYTES,
};
use tailnet_desk_service::query_active_input_desktop;
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use tokio::{
    sync::{mpsc, Mutex as AsyncMutex},
    time::{interval, timeout, Instant, MissedTickBehavior},
};
use zeroize::{Zeroize, Zeroizing};

type Frame = Zeroizing<Vec<u8>>;
pub(crate) type Outbound = mpsc::Sender<QueuedFrame>;
pub(crate) type Frames = mpsc::Receiver<QueuedFrame>;

// Input, video or a slow socket can delay a frame after admission to the
// bounded queue. Recheck the original connection and consent at dequeue.
pub(crate) struct QueuedFrame {
    state: AppState,
    link: Link,
    wire: Frame,
}

impl QueuedFrame {
    fn new(state: &AppState, link: &Link, wire: Frame) -> Self {
        Self {
            state: state.clone(),
            link: link.clone(),
            wire,
        }
    }

    pub(crate) fn into_wire(self) -> Option<Frame> {
        self.wire_if(desktop())
    }

    fn wire_if(self, desktop: R<()>) -> Option<Frame> {
        self.wire_if_current(desktop, clipboard_sequence)
    }

    fn wire_if_current(self, desktop: R<()>, current: impl FnOnce() -> u32) -> Option<Frame> {
        desktop.ok()?;
        let inner = self.state.lock().ok()?;
        self.link.check_with_sequence(&inner, current).ok()?;
        Some(self.wire)
    }
}

pub(crate) fn channel() -> (Outbound, Frames) {
    mpsc::channel(2)
}

const POLL: Duration = Duration::from_millis(300);
const DENIED: &str = "[td:clipboard.unavailable] Clipboard sharing unavailable";
const BUSY: &str = "[td:clipboard.busy] Clipboard is busy or changed";
const EMPTY: &str = "[td:clipboard.empty] Nothing available to share";
const INVALID: &str = "[td:clipboard.invalid] Invalid or oversized clipboard content";
const UNSUPPORTED: &str = "[td:clipboard.unsupported] Peer does not support this operation";

const ECHO_TTL: Duration = Duration::from_secs(15);
const HISTORY_SIZE: usize = 8;

fn echo_digest(payload: &ClipboardPayload) -> [u8; 32] {
    // The native digest normalizes CRLF once. A second pass would erase a lone CR.
    clipboard_digest(payload)
}

struct Applied {
    sequence: Option<u32>,
    digest: [u8; 32],
    at: Instant,
}

#[derive(Default)]
struct Recent(VecDeque<Applied>);

impl Recent {
    fn remember(&mut self, sequence: Option<u32>, digest: [u8; 32]) {
        // Coalesce the pending and committed records for the same publication.
        self.0.retain(|item| item.digest != digest);
        if self.0.len() == HISTORY_SIZE {
            self.0.pop_front();
        }
        self.0.push_back(Applied {
            sequence,
            digest,
            at: Instant::now(),
        });
    }

    fn matches(&self, sequence: Option<u32>, digest: [u8; 32]) -> bool {
        let now = Instant::now();
        self.0.iter().any(|item| {
            now.duration_since(item.at) < ECHO_TTL
                && (item.digest == digest || (sequence.is_some() && sequence == item.sequence))
        })
    }
}

#[derive(Default)]
pub(crate) struct Sent {
    recent: Recent,
    last_auto_sent_digest: Option<[u8; 32]>,
}

impl Sent {
    fn check(&self, op: Operation, native: &Native, seq: u32, digest: [u8; 32]) -> R<()> {
        // Private paths are not shareable, even if a clipboard manager republishes them.
        if native.internal_sequence == Some(seq) || native.internal.matches(None, digest) {
            return Err(EMPTY.into());
        }
        // A remote pull is not local consent to forward another peer's data.
        if op != Operation::Push
            && (native.received.matches(Some(seq), digest)
                || self.last_auto_sent_digest == Some(digest)
                || self.recent.matches(None, digest))
        {
            return Err(EMPTY.into());
        }
        Ok(())
    }

    fn record(&mut self, op: Operation, digest: [u8; 32]) {
        self.recent.remember(None, digest);
        if matches!(op, Operation::Auto | Operation::LegacySync) {
            self.last_auto_sent_digest = Some(digest);
        }
    }
}

// One lock covers native reads and both kinds of writes. Take it before state.
// Remote writes must not evict recent private paths, or vice versa.
#[derive(Default)]
struct Native {
    received: Recent,
    internal: Recent,
    internal_sequence: Option<u32>,
}

impl Native {
    fn copy_internal(&mut self, text: &str, publish: impl FnOnce() -> R<u32>) -> R<bool> {
        let digest = echo_digest(&Sensitive(ClipboardPayload::Text(text.to_owned())).0);
        let sequence = publish()?;
        self.internal_sequence = Some(sequence);
        self.internal.remember(None, digest);
        Ok(true)
    }
}

static NATIVE: LazyLock<Mutex<Native>> = LazyLock::new(Mutex::default);

pub(crate) fn copy_internal(text: &str, publish: impl FnOnce() -> R<u32>) -> R<bool> {
    NATIVE
        .lock()
        .map_err(|_| DENIED)?
        .copy_internal(text, publish)
}
// Never mix chunks of two images on the same connection. The independent
// writers can still schedule input, video and heartbeats between chunks.
static NEXT_SEQUENCE: AtomicU64 = AtomicU64::new(1);
static NEXT_TRANSFER: AtomicU64 = AtomicU64::new(1);

struct Sensitive(ClipboardPayload);
impl Drop for Sensitive {
    fn drop(&mut self) {
        match &mut self.0 {
            ClipboardPayload::Text(text) => text.zeroize(),
            ClipboardPayload::Image(image) => image.png_bytes.zeroize(),
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Transfer {
    transfer_seq: u64,
    session_id: String,
    direction: &'static str,
    kind: &'static str,
    bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    height: Option<u32>,
}

impl Transfer {
    fn new(id: &str, direction: &'static str, payload: &ClipboardPayload) -> Self {
        let (kind, bytes, width, height) = match payload {
            ClipboardPayload::Text(text) => ("text", text.len(), None, None),
            ClipboardPayload::Image(img) => (
                "image",
                img.png_bytes.len(),
                Some(img.width),
                Some(img.height),
            ),
        };
        Self {
            transfer_seq: 0,
            session_id: id.to_owned(),
            direction,
            kind,
            bytes,
            width,
            height,
        }
    }

    fn numbered(mut self) -> Self {
        self.transfer_seq = NEXT_TRANSFER.fetch_add(1, Ordering::Relaxed);
        self
    }

    fn emit(self, app: &AppHandle, host: bool) {
        const EVENT: &str = "tailnet://clipboard-transferred";
        let handle = app.clone();
        // Number completed events on the UI thread, after any slow image queueing.
        let _ = app.run_on_main_thread(move || {
            let event = self.numbered();
            if host {
                let _ = handle.emit_to("main", EVENT, &event);
            } else {
                // Any listeners receive every targeted emit. Viewers filter by sessionId.
                let _ = handle.emit(EVENT, &event);
            }
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Auto,
    LegacySync,
    Push,
    Pull,
    ServePull(u32),
    PullResponse,
    Receive,
}

fn desktop() -> R<()> {
    if query_active_input_desktop().ok() == Some(DesktopKind::Default) {
        Ok(())
    } else {
        Err(DENIED.into())
    }
}

fn supports(session: &Session, extension: &str) -> bool {
    session.info.capabilities.iter().any(|s| s == extension)
}

// A resumed session retains its ID but has a new channel. Do not let
// delayed work from a previous connection reach the clipboard or socket.
#[derive(Clone)]
struct Link {
    id: String,
    host: bool,
    op: Operation,
    tx: Outbound,
    gate: Arc<AsyncMutex<()>>,
    epoch: u64,
    display_epoch: u64,
}

impl Link {
    fn bind(inner: &Inner, id: &str, host: bool, op: Operation) -> R<Self> {
        let session = if host {
            inner
                .incoming
                .as_ref()
                .filter(|s| s.info.session_id == id)
                .ok_or(DENIED)?
        } else {
            inner.viewer(id)?
        };
        let tx = session.clipboard.clone().ok_or(DENIED)?;
        let link = Self {
            id: id.to_owned(),
            host,
            op,
            tx,
            gate: session.clipboard_gate.clone(),
            epoch: session.clipboard_epoch,
            display_epoch: session.display_epoch,
        };
        link.authorize(inner)?;
        Ok(link)
    }

    fn check<'a>(&self, inner: &'a Inner) -> R<&'a Session> {
        self.check_with_sequence(inner, clipboard_sequence)
    }

    fn check_with_sequence<'a>(
        &self,
        inner: &'a Inner,
        current: impl FnOnce() -> u32,
    ) -> R<&'a Session> {
        let session = self.authorize(inner)?;
        if let Operation::ServePull(sequence) = self.op {
            if sequence != current() {
                return Err(BUSY.into());
            }
        }
        Ok(session)
    }

    fn authorize<'a>(&self, inner: &'a Inner) -> R<&'a Session> {
        let session = if self.host {
            inner.incoming.as_ref().ok_or(DENIED)?
        } else {
            if inner.active_viewer.as_ref() != Some(&self.id) {
                return Err(DENIED.into());
            }
            inner.viewer(&self.id)?
        };
        if session.clipboard_epoch != self.epoch
            || session.display_epoch != self.display_epoch
            || session.info.session_id != self.id
            || session.info.state != "connected"
            || session.info.privacy_paused
            || session.desktop_held.get()
            || session.info.active_desktop != DesktopKind::Default
            || self.tx.is_closed()
            || !session
                .clipboard
                .as_ref()
                .is_some_and(|tx| self.tx.same_channel(tx))
        {
            return Err(DENIED.into());
        }
        let to_host = if self.host {
            self.op == Operation::Receive
        } else {
            matches!(
                self.op,
                Operation::Push | Operation::Auto | Operation::LegacySync
            )
        };
        if (to_host && session.info.view_only)
            || (self.host && !to_host && !inner.prefs.share_clipboard_to_viewer)
            || (!self.host
                && matches!(
                    self.op,
                    Operation::Auto | Operation::Receive | Operation::LegacySync
                )
                && !session
                    .clipboard_auto_sync
                    .unwrap_or(inner.prefs.clipboard_auto_sync))
        {
            return Err(DENIED.into());
        }
        // Legacy sessions may only use the original viewer-to-host text path.
        if (!to_host || self.op == Operation::Auto) && !supports(session, EXT_CLIPBOARD_SYNC) {
            return Err(UNSUPPORTED.into());
        }
        Ok(session)
    }

    // Hold the guard through publication so revocation and the native commit
    // are ordered. Decoding and OpenClipboard retries run outside this lock.
    fn commit_guard<'a>(
        &self,
        state: &'a AppState,
        check_desktop: impl FnOnce() -> R<()>,
    ) -> Option<std::sync::MutexGuard<'a, Inner>> {
        let inner = state.lock().ok()?;
        self.check(&inner).ok()?;
        check_desktop().ok()?;
        Some(inner)
    }

    fn images(&self, app: &AppHandle) -> R<bool> {
        let state = app.state::<AppState>();
        let inner = state.lock()?;
        let session = self.check(&inner)?;
        Ok(supports(session, EXT_CLIPBOARD_SYNC) && supports(session, EXT_CLIPBOARD_IMAGE))
    }

    async fn reserve(&self, state: &AppState) -> R<mpsc::Permit<'_, QueuedFrame>> {
        loop {
            match timeout(POLL, self.tx.reserve()).await {
                Ok(result) => return result.map_err(|_| DENIED.into()),
                Err(_) => {
                    self.check(&*state.lock()?)?;
                }
            }
        }
    }
}

fn encode(payload: &mut Sensitive, images: bool) -> R<Vec<Frame>> {
    let sequence = NEXT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    match &mut payload.0 {
        ClipboardPayload::Text(text) => {
            if text.len() > MAX_CLIPBOARD_UTF8_BYTES || text.contains('\0') {
                return Err(INVALID.into());
            }
            let mut msg = WireMessage::ClipboardText {
                text: std::mem::take(text),
                sequence,
            };
            let wire = encode_wire_message(&msg);
            if let WireMessage::ClipboardText { text, .. } = &mut msg {
                text.zeroize();
            }
            let frame = Zeroizing::new(wire.map_err(|_| INVALID)?);
            if frame.len() > MAX_CLIPBOARD_TEXT_WIRE_BYTES {
                return Err(INVALID.into());
            }
            Ok(vec![frame])
        }
        ClipboardPayload::Image(img) if images => {
            let chunks =
                encode_clipboard_image_chunks(sequence, img.width, img.height, &img.png_bytes)
                    .map_err(|_| INVALID)?;
            Ok(chunks.into_iter().map(Zeroizing::new).collect())
        }
        ClipboardPayload::Image(_) => Err(UNSUPPORTED.into()),
    }
}

struct Prepared {
    event: Transfer,
    frames: Vec<Frame>,
    digest: [u8; 32],
}

fn has_file_drop() -> bool {
    const CF_HDROP: u32 = 15;
    // SAFETY: This format query does not open the clipboard or take any handles.
    unsafe { windows::Win32::System::DataExchange::IsClipboardFormatAvailable(CF_HDROP) }.is_ok()
}

fn ordinary_payload(
    file_drop: bool,
    read: impl FnOnce() -> R<Option<ClipboardPayload>>,
) -> R<Sensitive> {
    // Never fall back to a text rendering of a file list.
    if file_drop {
        return Err(EMPTY.into());
    }
    Ok(Sensitive(read()?.ok_or(EMPTY)?))
}

fn prepare(app: &AppHandle, link: &Link, seq: u32) -> R<Prepared> {
    let native = NATIVE.lock().map_err(|_| DENIED)?;
    let images = link.images(app)?;
    desktop()?;
    if seq == 0 || seq != clipboard_sequence() || native.internal_sequence == Some(seq) {
        return Err(EMPTY.into());
    }
    let mut payload = ordinary_payload(has_file_drop(), || {
        Win32ClipboardBridge::new()
            .read_clipboard()
            .map_err(|_| BUSY.into())
    })?;
    if seq != clipboard_sequence() {
        return Err(BUSY.into());
    }
    let digest = echo_digest(&payload.0);
    let state = app.state::<AppState>();
    link.check(&*state.lock()?)?
        .clipboard_sent
        .check(link.op, &native, seq, digest)?;
    drop(native);
    let event = Transfer::new(&link.id, "send", &payload.0);
    Ok(Prepared {
        event,
        frames: encode(&mut payload, images)?,
        digest,
    })
}

async fn send(app: &AppHandle, link: Link, seq: u32) -> R<bool> {
    let _guard = timeout(Duration::from_secs(2), link.gate.lock())
        .await
        .map_err(|_| BUSY)?;
    let handle = app.clone();
    let outbound = link.clone();
    let Prepared {
        event,
        frames,
        digest,
    } = blocking(move || prepare(&handle, &outbound, seq)).await?;
    let state = app.state::<AppState>();
    // Keep the entire batch inside the receiver's ten-second assembly window.
    timeout(Duration::from_secs(8), async {
        let mut frames = frames.into_iter();
        while let Some(frame) = frames.next() {
            let permit = link.reserve(&state).await?;
            desktop()?;
            let mut inner = state.lock()?;
            link.check(&inner)?;
            permit.send(QueuedFrame::new(&state, &link, frame));
            if frames.len() == 0 {
                inner
                    .session(&link.id)?
                    .clipboard_sent
                    .record(link.op, digest);
            }
        }
        Ok::<_, String>(())
    })
    .await
    .map_err(|_| BUSY)??;
    event.emit(app, link.host);
    Ok(true)
}

fn changed_since_poll(previous: &mut Option<(u64, u32)>, epoch: u64, seq: u32) -> bool {
    previous
        .replace((epoch, seq))
        .is_some_and(|(old_epoch, old_seq)| old_epoch == epoch && old_seq != seq)
}

pub(crate) async fn watch(app: &AppHandle, id: &str, host: bool) -> R<()> {
    let state = app.state::<AppState>();
    let mut timer = interval(POLL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut previous = None;
    loop {
        timer.tick().await;
        let link = state
            .lock()
            .and_then(|inner| Link::bind(&inner, id, host, Operation::Auto));
        let Ok(link) = link else {
            previous = None;
            continue;
        };
        // Sample after binding so an old sequence cannot seed a newer epoch.
        let seq = clipboard_sequence();
        if seq == 0 || desktop().is_err() {
            previous = None;
            continue;
        }
        // Never upload pre-existing data on connect, focus switch or opt-in.
        if changed_since_poll(&mut previous, link.epoch, seq) {
            let _ = send(app, link, seq).await;
        }
    }
}

impl AppState {
    // Keep the original IPC command for text-only peers. Its automatic sends
    // use the same revocable queue as negotiated clipboard transfers.
    pub(crate) fn clipboard(&self, id: &str, text: String) -> R<bool> {
        let link = {
            let inner = self.lock()?;
            let Ok(link) = Link::bind(&inner, id, false, Operation::LegacySync) else {
                return Ok(false);
            };
            link
        };
        if text.is_empty() {
            return Ok(false);
        }
        let mut payload = Sensitive(ClipboardPayload::Text(text));
        let digest = echo_digest(&payload.0);
        let Ok(mut frames) = encode(&mut payload, false) else {
            return Ok(false);
        };
        let frame = frames.pop().ok_or(INVALID)?;
        let native = NATIVE.lock().map_err(|_| DENIED)?;
        let seq = clipboard_sequence();
        let mut inner = self.lock()?;
        if link
            .check(&inner)
            .and_then(|s| s.clipboard_sent.check(link.op, &native, seq, digest))
            .is_err()
        {
            return Ok(false);
        }
        link.tx
            .try_send(QueuedFrame::new(self, &link, frame))
            .map_err(|_| BUSY)?;
        inner.session(id)?.clipboard_sent.record(link.op, digest);
        Ok(true)
    }
}

pub(crate) async fn push(app: &AppHandle, id: &str, host: bool) -> R<bool> {
    let state = app.state::<AppState>();
    let link = Link::bind(&*state.lock()?, id, host, Operation::Push)?;
    send(app, link, clipboard_sequence()).await
}

// Bind the peer's request before queueing. Native reads and every outbound
// chunk must belong to this clipboard sequence and desktop generation.
pub(crate) struct Pull(Link);

impl Pull {
    pub(crate) fn admit(state: &AppState, id: &str) -> R<Self> {
        let inner = state.lock()?;
        desktop()?;
        Self::bind(&inner, id, clipboard_sequence())
    }

    fn bind(inner: &Inner, id: &str, sequence: u32) -> R<Self> {
        if sequence == 0 {
            return Err(EMPTY.into());
        }
        Link::bind(inner, id, true, Operation::ServePull(sequence)).map(Self)
    }
}

pub(crate) async fn serve_pull(app: &AppHandle, Pull(link): Pull) {
    if let Operation::ServePull(sequence) = link.op {
        let _ = send(app, link, sequence).await;
    }
}

// Bind at frame arrival, before the bounded decoder queue. In particular an
// old queued push must never be able to claim a later manual pull.
pub(crate) struct Incoming {
    link: Link,
    payload: Sensitive,
}

impl Incoming {
    pub(crate) fn admit(
        state: &AppState,
        id: &str,
        host: bool,
        payload: ClipboardPayload,
    ) -> R<Self> {
        let payload = Sensitive(payload);
        let mut inner = state.lock()?;
        let manual = !host
            && inner
                .viewers
                .get_mut(id)
                .and_then(|s| s.clipboard_pull.take())
                .is_some_and(|deadline| Instant::now() < deadline);
        let op = if manual {
            Operation::PullResponse
        } else {
            Operation::Receive
        };
        let link = Link::bind(&inner, id, host, op)?;
        Ok(Self { link, payload })
    }
}

pub(crate) async fn receive(app: &AppHandle, incoming: Incoming) -> R<()> {
    let Incoming { link, payload } = incoming;
    let host = link.host;
    let handle = app.clone();
    let event = blocking(move || {
        let mut native = NATIVE.lock().map_err(|_| DENIED)?;
        let digest = echo_digest(&payload.0);
        let images = link.images(&handle)?;
        desktop()?;
        let bridge = Win32ClipboardBridge::new();
        let state = handle.state::<AppState>();
        let mut guard = None;
        let allow = || {
            guard = link.commit_guard(&state, desktop);
            if guard.is_some() {
                // The old sequence still belongs to the user's previous clipboard.
                native.received.remember(None, digest);
            }
            guard.is_some()
        };
        let before = clipboard_sequence();
        let result = match &payload.0 {
            ClipboardPayload::Text(text) => bridge.write_text_if(text, allow),
            ClipboardPayload::Image(img) if images => {
                // Reject a mismatched envelope before publishing any PNG data.
                if img.png_bytes.get(16..20) != Some(&img.width.to_be_bytes())
                    || img.png_bytes.get(20..24) != Some(&img.height.to_be_bytes())
                {
                    return Err(INVALID.into());
                }
                bridge
                    .write_image_if(&img.png_bytes, allow)
                    .map(|dims| dims.is_some())
            }
            ClipboardPayload::Image(_) => return Err(UNSUPPORTED.into()),
        };
        if guard.is_none() {
            return Err(if result.is_err() { BUSY } else { DENIED }.into());
        }
        drop(guard);
        let sequence = clipboard_sequence();
        // Publishing the secondary DIB can fail after the PNG was installed.
        if result.is_ok() || sequence != before {
            native.received.remember(Some(sequence), digest);
        }
        result.map_err(|_| BUSY)?;
        Ok(Transfer::new(&link.id, "receive", &payload.0))
    })
    .await?;
    event.emit(app, host);
    Ok(())
}

#[tauri::command]
pub(crate) async fn clipboard_push(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
) -> R<bool> {
    {
        let state = app.state::<AppState>();
        state.lock()?.check_viewer(window.label(), &session_id)?;
    }
    push(&app, &session_id, false).await
}

#[tauri::command]
pub(crate) async fn clipboard_pull(
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
) -> R<bool> {
    let state = state.inner().clone();
    blocking(move || {
        desktop()?;
        let mut inner = state.lock()?;
        inner.check_viewer(window.label(), &session_id)?;
        request_pull(&mut inner, &session_id)?;
        Ok(true)
    })
    .await
}

fn request_pull(inner: &mut Inner, id: &str) -> R<()> {
    Link::bind(inner, id, false, Operation::Pull)?;
    let session = inner.session(id)?;
    session.send(WireMessage::SessionControl(
        ControlCommand::RequestClipboard,
    ))?;
    session.clipboard_pull = Some(Instant::now() + Duration::from_secs(5));
    Ok(())
}

fn set_session_sync(
    inner: &mut Inner,
    label: &str,
    id: &str,
    enabled: bool,
) -> R<serde_json::Value> {
    inner.check_viewer(label, id)?;
    let session = inner.session(id)?;
    session.revoke_clipboard();
    session.clipboard_auto_sync = Some(enabled);
    Ok(serde_json::json!({ "sessionId": id, "enabled": enabled }))
}

#[tauri::command]
pub(crate) async fn set_clipboard_sync(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
    enabled: bool,
) -> R<bool> {
    let state = state.inner().clone();
    blocking(move || {
        let _gate = state
            .preferences_gate
            .lock()
            .map_err(|_| "Preferences unavailable")?;
        let event = {
            let mut inner = state.lock()?;
            set_session_sync(&mut inner, window.label(), &session_id, enabled)?
        };
        let _ = app.emit("tailnet://clipboard-sync-changed", event);
        Ok(true)
    })
    .await
}

#[cfg(test)]
mod tests;
