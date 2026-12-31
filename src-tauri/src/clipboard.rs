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
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, LazyLock, Mutex,
    },
    time::Duration,
};
use tailnet_desk_input::{
    clipboard_digest, clipboard_sequence, ClipboardBridge, ClipboardImageData, ClipboardPayload,
    InputError, Win32ClipboardBridge, MAX_CLIPBOARD_UTF8_BYTES,
};
use tailnet_desk_protocol::{
    clipboard_answer, encode_clipboard_image_chunks, encode_wire_message, ClipboardImageAssembler,
    ControlCommand, DesktopKind, WireMessage, EXT_CLIPBOARD_IMAGE, EXT_CLIPBOARD_SYNC,
    EXT_DESKTOP_STATE, MAX_CLIPBOARD_TEXT_WIRE_BYTES,
};
use tailnet_desk_service::query_active_input_desktop;
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use tokio::{
    sync::{mpsc, oneshot, Mutex as AsyncMutex, Notify},
    time::{interval, timeout, Instant, MissedTickBehavior},
};
use zeroize::{Zeroize, Zeroizing};

type Frame = Zeroizing<Vec<u8>>;
/// A wire frame and the signal to raise once it has been flushed to the socket.
pub(crate) type Outgoing = (Frame, Option<Flushed>);
/// Set once the whole item is on the socket.
type Delivered = Arc<AtomicBool>;

/// Set on a fence and on the final frame of an upload.
pub(crate) struct Flushed {
    waiter: Option<oneshot::Sender<()>>,
    delivered: Option<Delivered>,
}

impl Flushed {
    pub(crate) fn raise(self) {
        if let Some(delivered) = self.delivered {
            delivered.store(true, Ordering::Release);
        }
        if let Some(waiter) = self.waiter {
            let _ = waiter.send(());
        }
    }
}
type SentKey = (u32, [u8; 32]);
pub(crate) type Outbound = mpsc::Sender<QueuedFrame>;
pub(crate) type Frames = mpsc::Receiver<QueuedFrame>;

// Input, video or a slow socket can delay a frame after admission to the
// bounded queue. Recheck the original connection and consent at dequeue.
pub(crate) struct QueuedFrame {
    state: AppState,
    link: Link,
    // Empty for a fence, which only reports that every earlier frame was flushed.
    wire: Frame,
    // Set on the final frame of a paste upload. Dropped if the frame is discarded.
    flushed: Option<oneshot::Sender<()>>,
    // Identifies this upload even if its retry has the same sequence and bytes.
    delivered: Option<Delivered>,
}

impl QueuedFrame {
    fn new(state: &AppState, link: &Link, wire: Frame) -> Self {
        Self {
            state: state.clone(),
            link: link.clone(),
            wire,
            flushed: None,
            delivered: None,
        }
    }

    pub(crate) fn into_wire(self) -> Option<Frame> {
        self.into_outgoing().map(|(wire, _)| wire)
    }

    pub(crate) fn into_outgoing(self) -> Option<Outgoing> {
        self.outgoing_if_current(desktop(), clipboard_sequence)
    }

    #[cfg(test)]
    fn wire_if(self, desktop: R<()>) -> Option<Frame> {
        self.wire_if_current(desktop, clipboard_sequence)
    }

    #[cfg(test)]
    fn wire_if_current(self, desktop: R<()>, current: impl FnOnce() -> u32) -> Option<Frame> {
        self.outgoing_if_current(desktop, current)
            .map(|(wire, _)| wire)
    }

    fn outgoing_if_current(
        self,
        desktop: R<()>,
        current: impl FnOnce() -> u32,
    ) -> Option<Outgoing> {
        let mut inner = self.state.lock().ok()?;
        let allowed =
            desktop.and_then(|()| self.link.check_with_sequence(&inner, current).map(drop));
        if let Err(error) = allowed {
            // The peer never got this item, so a later paste must be able to send it.
            if let (Some(receipt), Ok(session)) = (self.delivered, inner.session(&self.link.id)) {
                session.clipboard_sent.cancel_upload(&receipt);
                // Whoever asked for it is still waiting.
                if matches!(self.link.op, Operation::ServePull(_)) {
                    let _ = session.send(pull_answer(&error));
                }
            }
            return None;
        }
        let signal = (self.flushed.is_some() || self.delivered.is_some()).then_some(Flushed {
            waiter: self.flushed,
            delivered: self.delivered,
        });
        Some((self.wire, signal))
    }
}

pub(crate) fn channel() -> (Outbound, Frames) {
    mpsc::channel(2)
}

const POLL: Duration = Duration::from_millis(300);
const DENIED: &str = "[td:clipboard.unavailable] Clipboard sharing unavailable";
pub(crate) const BUSY: &str = "[td:clipboard.busy] Clipboard is busy or changed";
const EMPTY: &str = "[td:clipboard.empty] Nothing available to share";
const INVALID: &str = "[td:clipboard.invalid] Invalid or oversized clipboard content";
// Internal only. Report BUSY to the viewer without retrying a large allocation on this chord.
const PASTE_MEMORY: &str = "clipboard paste allocation failed";
const NO_ANSWER: &str = "[td:clipboard.noAnswer] The remote PC sent no clipboard content";
const UNSUPPORTED: &str = "[td:clipboard.unsupported] Peer does not support this operation";

/// How long a manual pull waits for content. Images take a while on a slow link,
/// and hosts before this version do not say that they have nothing to send.
pub(crate) const PULL_WAIT: Duration = Duration::from_secs(10);

/// A manual pull that is waiting for the remote PC.
pub(crate) struct PendingPull {
    deadline: Instant,
    reply: oneshot::Sender<R<bool>>,
    // Only one image can be in flight. A replacement pull starts unmarked.
    image_started: bool,
}

impl PendingPull {
    fn waiting(&self) -> bool {
        Instant::now() < self.deadline && !self.reply.is_closed()
    }
}

// A live pull took a refusal that may instead belong to the delivered upload.
// A second answer is evidence only for that pull, not a later clipboard epoch.
struct PossibleRefusal {
    epoch: u64,
    deadline: Instant,
    image_started: bool,
}

impl PossibleRefusal {
    fn current(&self, epoch: u64) -> bool {
        self.epoch == epoch && Instant::now() < self.deadline
    }
}

/// Takes the host's answer that it sends no content. False: some other error.
pub(crate) fn pull_refused(inner: &mut Inner, id: &str, message: &str) -> bool {
    let answer = match message {
        clipboard_answer::NOTHING => Ok(false),
        clipboard_answer::BUSY => Err(BUSY.to_owned()),
        clipboard_answer::REFUSED => Err(DENIED.to_owned()),
        _ => return false,
    };
    let Some(session) = inner.viewers.get_mut(id) else {
        return message != clipboard_answer::BUSY;
    };
    // Both hosts use BUSY and REFUSED for either operation, without IDs.
    // NOTHING is always a pull answer. If it follows an ambiguous answer
    // taken by a live pull, that earlier refusal was for the upload.
    let epoch = session.clipboard_epoch;
    let sent = &mut session.clipboard_sent;
    let paired = sent
        .pull_took_refusal
        .take()
        .is_some_and(|answer| answer.current(epoch));
    if let Some(pull) = session.clipboard_pull.take() {
        if Instant::now() < pull.deadline && pull.reply.send(answer).is_ok() {
            if message != clipboard_answer::NOTHING
                && sent
                    .upload
                    .as_ref()
                    .is_some_and(|(_, delivered)| delivered.load(Ordering::Acquire))
            {
                sent.pull_took_refusal = Some(PossibleRefusal {
                    epoch,
                    deadline: pull.deadline,
                    image_started: pull.image_started,
                });
            }
            return true;
        }
    }
    if message != clipboard_answer::NOTHING || paired {
        sent.upload_refused();
    }
    message != clipboard_answer::BUSY
}

// Longest time a paste chord waits for its upload to leave this PC. The viewer gives up
// after 3 s, and a slower upload simply continues in the background.
const FLUSH_TIMEOUT: Duration = Duration::from_millis(2500);
// Snipping tools hold the clipboard open or render formats late right after a capture.
const PASTE_RETRY: Duration = Duration::from_millis(100);
const PASTE_RETRY_WINDOW: Duration = Duration::from_secs(1);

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
    source_session_id: Option<String>,
    from_viewer: bool,
}

#[derive(Default)]
struct Recent(VecDeque<Applied>);

impl Recent {
    fn remember(&mut self, sequence: Option<u32>, digest: [u8; 32]) {
        self.remember_from(sequence, digest, None, false);
    }

    fn remember_from(
        &mut self,
        sequence: Option<u32>,
        digest: [u8; 32],
        source_session_id: Option<&str>,
        from_viewer: bool,
    ) {
        // Coalesce the pending and committed records for the same publication.
        self.0.retain(|item| item.digest != digest);
        if self.0.len() == HISTORY_SIZE {
            self.0.pop_front();
        }
        self.0.push_back(Applied {
            sequence,
            digest,
            at: Instant::now(),
            source_session_id: source_session_id.map(str::to_owned),
            from_viewer,
        });
    }

    fn matches(&self, sequence: Option<u32>, digest: [u8; 32]) -> bool {
        let now = Instant::now();
        self.0.iter().any(|item| {
            now.duration_since(item.at) < ECHO_TTL
                && (item.digest == digest || (sequence.is_some() && sequence == item.sequence))
        })
    }

    fn matches_other_viewer_sequence(
        &self,
        seq: u32,
        digest: Option<[u8; 32]>,
        target_id: &str,
    ) -> bool {
        if seq == 0 || target_id.is_empty() {
            return false;
        }
        // Provenance of the current clipboard sequence does not expire on ECHO_TTL:
        // only data written by a DIFFERENT viewer session may be relayed.
        self.0.iter().any(|item| {
            item.sequence == Some(seq)
                && item.from_viewer
                && item
                    .source_session_id
                    .as_deref()
                    .is_some_and(|src| !src.is_empty() && src != target_id)
                && digest.is_none_or(|d| item.digest == d)
        })
    }

    // Pass no digest to judge a sequence before its content has been read.
    fn blocks_auto_send(
        &self,
        sequence: Option<u32>,
        digest: Option<[u8; 32]>,
        target_id: &str,
        target_host: bool,
        sent_at: Option<Instant>,
    ) -> bool {
        let now = Instant::now();
        self.0.iter().any(|item| {
            let exact_seq = sequence.is_some() && sequence == item.sequence;
            // That PC has received something else from here since, so the same content
            // is a new copy and no echo.
            let replaced = item.source_session_id.as_deref() == Some(target_id)
                && sent_at.is_some_and(|sent| item.at < sent);
            let matched = exact_seq
                || (!replaced
                    && now.duration_since(item.at) < ECHO_TTL
                    && digest == Some(item.digest));
            if !matched {
                return false;
            }
            // Incoming host sessions never automatically relay remote clipboards.
            if target_host {
                return true;
            }
            let from_other_viewer = item.from_viewer
                && item
                    .source_session_id
                    .as_deref()
                    .is_some_and(|src| !src.is_empty() && src != target_id);
            !from_other_viewer
        })
    }

    fn has_viewer_relay(&self, seq: u32, target_id: &str) -> bool {
        // The user may look at the other PC for a while before switching, so this must not
        // expire while the sequence is still the one that viewer wrote.
        self.matches_other_viewer_sequence(seq, None, target_id)
    }
}

#[derive(Default)]
pub(crate) struct Sent {
    recent: Recent,
    last_auto_sent_digest: Option<[u8; 32]>,
    last_sent_sequence: Option<SentKey>,
    last_sent_at: Option<Instant>,
    suppressed_sequence: Option<u32>,
    /// The latest upload. An earlier one no longer counts as sent.
    upload: Option<(SentKey, Delivered)>,
    pull_took_refusal: Option<PossibleRefusal>,
    /// The sequence of an upload that was lost with the connection. Only a paste sends it
    /// again, because that PC may hold something newer by now.
    lost: Option<u32>,
    /// The latest upload, if the other PC could not take it. Only a paste or a new copy
    /// sends it again.
    refused: Option<SentKey>,
    /// A new copy (clipboard epoch and sequence) that stayed here only because the latest
    /// upload has the same content. The refusal of that one can still be on its way.
    skipped: Option<(u64, u32)>,
    /// That copy once the refusal is here. It goes by itself like any new copy.
    due: Option<(u64, u32)>,
}

impl Sent {
    #[cfg(test)]
    fn check(&self, op: Operation, native: &Native, seq: u32, digest: [u8; 32]) -> R<()> {
        self.check_for(op, "", true, native, seq, digest)
    }

    fn check_for(
        &self,
        op: Operation,
        target_id: &str,
        target_host: bool,
        native: &Native,
        seq: u32,
        digest: [u8; 32],
    ) -> R<()> {
        // Private paths are not shareable, even if a clipboard manager republishes them.
        if native.internal_sequence == Some(seq) || native.internal.matches(None, digest) {
            return Err(EMPTY.into());
        }
        match op {
            Operation::Push => Ok(()),
            Operation::PasteSync => {
                // A paste chord in a focused viewer is consent to send the current item to
                // that PC, whether it was copied here or came from another viewer. Never
                // echo what the same PC sent (even after ECHO_TTL), and never forward what
                // an incoming controller pushed to this PC.
                if target_host
                    || native.received.blocks_auto_send(
                        Some(seq),
                        Some(digest),
                        target_id,
                        target_host,
                        self.last_sent_at,
                    )
                    || (self.last_sent_sequence == Some((seq, digest)) && self.has_for_paste(seq))
                    || self.is_suppressed_sequence(seq)
                {
                    return Err(EMPTY.into());
                }
                Ok(())
            }
            _ => {
                if self.is_suppressed_sequence(seq) {
                    return Err(EMPTY.into());
                }
                // Cross-viewer relay (viewer A -> viewer B) is keyed by (seq, digest) so
                // re-copying the same text on Host 1 after Host 2 changed still relays once.
                if !target_host
                    && native
                        .received
                        .matches_other_viewer_sequence(seq, Some(digest), target_id)
                {
                    if self.last_sent_sequence == Some((seq, digest)) {
                        return Err(EMPTY.into());
                    }
                    return Ok(());
                }
                // A remote pull is not local consent to forward another peer's data.
                if native.received.blocks_auto_send(
                    Some(seq),
                    Some(digest),
                    target_id,
                    target_host,
                    self.last_sent_at,
                ) || (!matches!(op, Operation::ServePull(_))
                    // Who asks for an item may have ignored it when it came by itself.
                    && !self.refused_before(seq, digest)
                    && (self.last_auto_sent_digest == Some(digest)
                        || self.recent.matches(None, digest)))
                {
                    return Err(EMPTY.into());
                }
                Ok(())
            }
        }
    }

    #[cfg(test)]
    fn record(&mut self, op: Operation, digest: [u8; 32]) {
        self.record_with_seq(op, 0, digest);
    }

    fn record_with_seq(&mut self, op: Operation, seq: u32, digest: [u8; 32]) {
        self.peer_replaced(digest);
        self.recent.remember(None, digest);
        self.last_sent_at = Some(Instant::now());
        self.suppressed_sequence = None;
        self.refused = None;
        self.skipped = None;
        self.due = None;
        if seq != 0 {
            self.last_sent_sequence = Some((seq, digest));
        }
        if matches!(op, Operation::Auto | Operation::PasteSync) {
            self.last_auto_sent_digest = Some(digest);
        }
    }

    /// That PC now holds something else, so what it got from here before counts as
    /// new when it is copied again.
    fn peer_replaced(&mut self, digest: [u8; 32]) {
        self.pull_took_refusal = None;
        self.recent.0.retain(|item| item.digest == digest);
        self.last_auto_sent_digest.take_if(|sent| *sent != digest);
    }

    // The writer and the paste waiter can notice cancellation at different times.
    // Neither owns a replacement upload, even if the user pasted the same image.
    fn cancel_upload(&mut self, receipt: &Delivered) {
        if let Some((key, _)) = self
            .upload
            .take_if(|(_, current)| Arc::ptr_eq(current, receipt))
        {
            self.forget(key);
        }
    }

    /// That PC never got the item, so the same content has to be able to go again.
    fn forget(&mut self, sent: SentKey) {
        if self.last_sent_sequence == Some(sent) {
            self.last_sent_sequence = None;
        }
        self.recent.0.retain(|item| item.digest != sent.1);
        self.last_auto_sent_digest.take_if(|last| *last == sent.1);
    }

    /// The queue goes with the connection, and nobody has looked at what is in it. An item
    /// that left just before may be lost as well. It still counts as sent: this viewer cannot
    /// tell whether that PC holds something newer by now, and must not write over that.
    /// The same goes for an item it refused before.
    pub(crate) fn connection_lost(&mut self) {
        self.pull_took_refusal = None;
        self.refused = None;
        self.skipped = None;
        self.due = None;
        if let Some((sent, delivered)) = self.upload.take() {
            if !delivered.load(Ordering::Acquire) {
                self.forget(sent);
                self.lost = Some(sent.0);
            }
        }
    }

    /// The other PC could not take an upload, so the next paste has to send it again. One
    /// that has not left yet is not the one meant. It still counts as sent for everything
    /// that goes by itself, or it would go again whenever this viewer is shown.
    fn upload_refused(&mut self) {
        let refused = self
            .upload
            .take_if(|(_, delivered)| delivered.load(Ordering::Acquire));
        if let Some((sent, _)) = refused {
            self.refused = Some(sent);
            self.due = self.skipped.take();
        }
    }

    // Content that could only have used the retired pull cannot be written.
    // Resolve its earlier refusal without disturbing an unrelated upload.
    fn discarded_pull_content(&mut self, epoch: u64, image_started: bool) {
        if self
            .pull_took_refusal
            .take_if(|answer| answer.image_started == image_started)
            .is_some_and(|answer| answer.current(epoch))
        {
            self.upload_refused();
        }
    }

    /// Call for a new copy that `check_for` keeps from going by itself.
    fn note_skipped(&mut self, link: &Link, native: &Native, seq: u32, digest: [u8; 32]) {
        let upload = self.upload.as_ref().map(|(sent, _)| *sent);
        let refused = std::mem::replace(&mut self.refused, upload);
        let would_go = self
            .check_for(link.op, &link.id, link.host, native, seq, digest)
            .is_ok();
        self.refused = refused;
        self.skipped = would_go.then_some((link.epoch, seq));
    }

    fn take_due(&mut self, item: (u64, u32)) -> bool {
        self.due.take_if(|due| *due == item).is_some()
    }

    pub(crate) fn clear_pending_due(&mut self) {
        self.skipped = None;
        self.due = None;
    }

    fn suppress_sequence(&mut self, seq: u32) {
        if seq != 0 {
            self.suppressed_sequence = Some(seq);
        }
    }

    fn is_suppressed_sequence(&self, seq: u32) -> bool {
        seq != 0 && self.suppressed_sequence == Some(seq)
    }

    fn was_sent_sequence(&self, seq: u32) -> bool {
        seq != 0 && self.last_sent_sequence.is_some_and(|(s, _)| s == seq)
    }

    /// Whether this is a new copy of what the other PC could not take.
    fn refused_before(&self, seq: u32, digest: [u8; 32]) -> bool {
        self.refused.is_some_and(|(s, d)| s != seq && d == digest)
    }

    /// Whether a paste can rely on what was sent before.
    fn has_for_paste(&self, seq: u32) -> bool {
        self.was_sent_sequence(seq) && self.refused.is_none_or(|(s, _)| s != seq)
    }
}

/// Suppresses automatic/paste-triggered push of the viewer's pre-existing local
/// clipboard sequence after the remote host placed a received file path onto its
/// own clipboard, so an immediate `Ctrl+V` pastes the remote path instead of
/// overwriting it with stale local content.
pub(crate) fn note_remote_clipboard_override(
    state: &AppState,
    session_id: &str,
    tx: &mpsc::Sender<WireMessage>,
) {
    let seq = clipboard_sequence();
    if seq == 0 {
        return;
    }
    if let Ok(mut inner) = state.lock() {
        if let Ok(session) = inner.session(session_id) {
            // A resumed session reuses the id, but not the command queue.
            if session
                .sender
                .as_ref()
                .is_some_and(|sender| sender.same_channel(tx) && !sender.is_closed())
            {
                session.clipboard_sent.suppress_sequence(seq);
            }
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
    fn copy_internal(&mut self, text: &str, publish: impl FnOnce() -> R<Option<u32>>) -> R<bool> {
        let digest = echo_digest(&Sensitive(ClipboardPayload::Text(text.to_owned())).0);
        let sequence = publish()?;
        self.internal_sequence = sequence;
        self.internal.remember(None, digest);
        Ok(true)
    }
}

static NATIVE: LazyLock<Mutex<Native>> = LazyLock::new(Mutex::default);

pub(crate) fn copy_internal(text: &str, publish: impl FnOnce() -> R<Option<u32>>) -> R<bool> {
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
    PasteSync,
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

/// Why the viewer knows this screen. Privacy messages can advance an epoch
/// without announcing a layout; only a real announcement requires a barrier.
#[derive(Clone, Copy)]
pub(crate) enum Screen {
    Initial(Instant),
    FirstDefault(u64),
    Announced,
    PrivacyOnly(u64),
}

impl Default for Screen {
    fn default() -> Self {
        Self::Initial(Instant::now() + crate::viewer::INITIAL_BARRIER_WAIT)
    }
}

impl Screen {
    pub(crate) fn waiting_initial(self, session: &Session) -> bool {
        matches!(self, Self::Initial(until) if session.display_epoch == 0
            && !session.first_video_received && Instant::now() < until)
    }
}

pub(crate) fn awaiting_display_ack(session: &Session) -> bool {
    if !supports(session, EXT_DESKTOP_STATE) {
        return false;
    }
    // An in-app host can stay at zero forever. A real frame or the end of
    // its startup grace period distinguishes it from a service still starting.
    session.clipboard_screen.waiting_initial(session)
        || session.restore_subscription
        || (session.display_acked_epoch < session.display_epoch
            && !matches!(session.clipboard_screen, Screen::PrivacyOnly(epoch) if epoch == session.display_epoch))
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
    focus_epoch: u64,
    display_epoch: u64,
    paste_source: Option<(usize, u32)>,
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
            focus_epoch: session.clipboard_focus_epoch,
            display_epoch: session.display_epoch,
            paste_source: None,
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
        let session = self.authorized_source(inner, current)?;
        // Keep binding available to establish the watcher's consent baseline.
        // Uploads use a separate queue and must wait until the ACK is queued.
        if !self.host
            && matches!(
                self.op,
                Operation::Auto | Operation::PasteSync | Operation::Push
            )
            && awaiting_display_ack(session)
        {
            return Err(BUSY.into());
        }
        Ok(session)
    }

    fn authorized_source<'a>(
        &self,
        inner: &'a Inner,
        current: impl FnOnce() -> u32,
    ) -> R<&'a Session> {
        let session = self.authorize(inner)?;
        if let Some((hwnd, sequence)) = self.paste_source {
            // A chord is not a watcher. Its source cannot be replaced while
            // waiting for an ACK, the clipboard mutex or the writer.
            if !crate::focus::hwnd_is_foreground(hwnd) || sequence != current() {
                return Err(DENIED.into());
            }
        } else if let Operation::ServePull(sequence) = self.op {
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
        if session.info.session_id != self.id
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
            if self.op == Operation::PasteSync {
                return Err(DENIED.into());
            }
            self.op == Operation::Receive
        } else {
            matches!(
                self.op,
                Operation::Push | Operation::Auto | Operation::PasteSync
            )
        };
        if session.info.view_only
            || (self.host && !to_host && !inner.prefs.share_clipboard_to_viewer)
            || (!self.host
                && matches!(
                    self.op,
                    Operation::Auto | Operation::PasteSync | Operation::Receive
                )
                && !session
                    .clipboard_auto_sync
                    .unwrap_or(inner.prefs.clipboard_auto_sync))
            || (!self.host
                && matches!(self.op, Operation::Auto | Operation::Receive)
                && (!session.is_foreground() || session.clipboard_focus_epoch != self.focus_epoch))
        {
            return Err(DENIED.into());
        }
        if session.clipboard_epoch != self.epoch || session.display_epoch != self.display_epoch {
            // The first desktop notice can arrive between a poll and prepare().
            // Retry just the sequence on the next poll, never this stale link.
            if !self.host
                && self.op == Operation::Auto
                && self.display_epoch == 0
                && matches!(session.clipboard_screen, Screen::FirstDefault(from) if from == self.epoch)
            {
                return Err(BUSY.into());
            }
            return Err(DENIED.into());
        }
        // Legacy sessions may only use the original viewer-to-host text path.
        if (!to_host || self.op == Operation::Auto) && !supports(session, EXT_CLIPBOARD_SYNC) {
            return Err(UNSUPPORTED.into());
        }
        Ok(session)
    }

    // The native reader verified this change inside the same open interval.
    // All subsequent focus, epoch and queue checks must use that item's final number.
    fn rendered(&mut self, source: u32, observed: u32) -> R<()> {
        let bound = match (&mut self.paste_source, &mut self.op) {
            (Some((_, seq)), _) | (None, Operation::ServePull(seq)) => seq,
            _ => return Ok(()),
        };
        if *bound != source {
            return Err(BUSY.into());
        }
        *bound = observed;
        Ok(())
    }

    fn images(&self, state: &AppState) -> R<bool> {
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

fn native_error(error: InputError) -> &'static str {
    match error {
        InputError::ClipboardBusy | InputError::ClipboardMemory => BUSY,
        _ => INVALID,
    }
}

fn read_error(op: Operation, error: InputError) -> &'static str {
    if op == Operation::PasteSync && matches!(error, InputError::ClipboardMemory) {
        PASTE_MEMORY
    } else {
        native_error(error)
    }
}

fn prepare(app: &AppHandle, mut link: Link, seq: u32) -> R<(Link, u32, Prepared)> {
    let native = NATIVE.lock().map_err(|_| DENIED)?;
    let state = app.state::<AppState>();
    let images = link.images(&state)?;
    desktop()?;
    if seq == 0 || seq != clipboard_sequence() || native.internal_sequence == Some(seq) {
        return Err(EMPTY.into());
    }
    let mut observed = seq;
    let mut payload = ordinary_payload(has_file_drop(), || {
        let (payload, rendered) = Win32ClipboardBridge::new()
            .read_clipboard_at(seq)
            .map_err(|error| read_error(link.op, error))?;
        observed = rendered;
        Ok(payload)
    })?;
    if observed != clipboard_sequence() {
        return Err(BUSY.into());
    }
    let digest = echo_digest(&payload.0);
    {
        let mut inner = state.lock()?;
        if observed != seq {
            link.rendered(seq, observed)?;
            // A delayed rendering does not cancel suppression of the original copy.
            admit_upload(&mut inner, &link, &native, seq, digest)?;
        }
        admit_upload(&mut inner, &link, &native, observed, digest)?;
    }
    drop(native);
    let event = Transfer::new(&link.id, "send", &payload.0);
    let prepared = Prepared {
        event,
        frames: encode(&mut payload, images)?,
        digest,
    };
    Ok((link, observed, prepared))
}

fn admit_upload(
    inner: &mut Inner,
    link: &Link,
    native: &Native,
    seq: u32,
    digest: [u8; 32],
) -> R<()> {
    link.check(inner)?;
    let sent = &mut inner.session(&link.id)?.clipboard_sent;
    let allowed = sent.check_for(link.op, &link.id, link.host, native, seq, digest);
    if allowed.is_err() && link.op == Operation::Auto {
        sent.note_skipped(link, native, seq, digest);
    }
    allowed
}

#[derive(Debug)]
struct PasteWait {
    flushed: oneshot::Receiver<()>,
    receipt: Delivered,
}

impl PasteWait {
    async fn confirm(self, state: &AppState, link: &Link, seq: u32) -> R<()> {
        match timeout(FLUSH_TIMEOUT, self.flushed).await {
            Ok(Ok(())) => check_paste_upload(state, link, seq),
            Ok(Err(_)) => {
                // The writer can drop the signal without a dequeue rejection.
                if let Ok(session) = state.lock()?.session(&link.id) {
                    session.clipboard_sent.cancel_upload(&self.receipt);
                }
                Err(DENIED.into())
            }
            // A slow upload is still live. The next paste waits behind its fence.
            Err(_) => Err(BUSY.into()),
        }
    }
}

// Only a paste waits for its last byte to reach the socket.
async fn enqueue(
    state: &AppState,
    link: &Link,
    frames: Vec<Frame>,
    sent: SentKey,
    desktop: impl Fn() -> R<()>,
) -> R<Option<PasteWait>> {
    let mut wait = None;
    let mut frames = frames.into_iter();
    while let Some(wire) = frames.next() {
        let permit = link.reserve(state).await?;
        desktop()?;
        let mut inner = state.lock()?;
        link.check(&inner)?;
        let mut frame = QueuedFrame::new(state, link, wire);
        if frames.len() == 0 {
            let delivered = Delivered::default();
            if link.op == Operation::PasteSync {
                let (signal, flushed) = oneshot::channel();
                frame.flushed = Some(signal);
                wait = Some(PasteWait {
                    flushed,
                    receipt: delivered.clone(),
                });
            }
            frame.delivered = Some(delivered.clone());
            let record = &mut inner.session(&link.id)?.clipboard_sent;
            record.record_with_seq(link.op, sent.0, sent.1);
            record.upload = Some((sent, delivered));
        }
        permit.send(frame);
    }
    Ok(wait)
}

// A fence orders writes, but a queued upload can be discarded under an older grant
// or refused before the waiter wakes up. Neither case permits pasting the old item.
fn check_paste_upload(state: &AppState, link: &Link, seq: u32) -> R<()> {
    let inner = state.lock()?;
    let sent = &link.check(&inner)?.clipboard_sent;
    if !sent.has_for_paste(seq)
        || sent
            .upload
            .as_ref()
            .is_some_and(|(_, delivered)| !delivered.load(Ordering::Acquire))
    {
        return Err(DENIED.into());
    }
    Ok(())
}

// Wait for uploads that are already queued, such as an automatic relay that started when
// this viewer got focus. The paste chord would otherwise overtake its last chunks.
async fn fence(state: &AppState, link: &Link, seq: u32) -> R<()> {
    let (signal, flushed) = oneshot::channel();
    let mut frame = QueuedFrame::new(state, link, Frame::default());
    frame.flushed = Some(signal);
    timeout(FLUSH_TIMEOUT, async {
        link.reserve(state).await?.send(frame);
        flushed.await.map_err(|_| DENIED.to_owned())?;
        check_paste_upload(state, link, seq)
    })
    .await
    .map_err(|_| BUSY)?
}

async fn send(app: &AppHandle, link: Link, seq: u32) -> R<bool> {
    let guard = timeout(Duration::from_secs(2), link.gate.lock())
        .await
        .map_err(|_| BUSY)?;
    let handle = app.clone();
    let outbound = link.clone();
    let (link, seq, prepared) = blocking(move || prepare(&handle, outbound, seq)).await?;
    let Prepared {
        event,
        frames,
        digest,
    } = prepared;
    let state = app.state::<AppState>();
    // Keep the entire batch inside the receiver's ten-second assembly window.
    let wait = timeout(
        Duration::from_secs(8),
        enqueue(&state, &link, frames, (seq, digest), desktop),
    )
    .await
    .map_err(|_| BUSY)??;
    drop(guard);
    event.emit(app, link.host);
    if let Some(wait) = wait {
        wait.confirm(&state, &link, seq).await?;
    }
    Ok(true)
}

fn changed_since_poll(previous: &mut Option<(u64, u32)>, epoch: u64, seq: u32) -> bool {
    previous
        .replace((epoch, seq))
        .is_some_and(|(old_epoch, old_seq)| old_epoch == epoch && old_seq != seq)
}

fn should_auto_relay(
    native: &Native,
    sent: &Sent,
    target_id: &str,
    target_host: bool,
    seq: u32,
    last_attempted_seq: Option<u32>,
) -> bool {
    if target_host
        || seq == 0
        || native.internal_sequence == Some(seq)
        || sent.was_sent_sequence(seq)
        || sent.lost == Some(seq)
        || last_attempted_seq == Some(seq)
    {
        return false;
    }
    native.received.has_viewer_relay(seq, target_id)
}

/// A copied item that could not be sent yet because the clipboard or the link was busy.
#[derive(Default)]
struct Unsent {
    // Epoch and sequence. An item of another connection is never sent again.
    item: Option<(u64, u32)>,
    failures: u8,
}

impl Unsent {
    /// The sends of one item, a few seconds in all.
    const ATTEMPTS: u8 = 8;

    fn retry(&self, item: (u64, u32)) -> bool {
        self.item == Some(item)
    }

    /// Returns what to tell the user when the item will not be sent.
    fn finished(&mut self, item: (u64, u32), result: &R<bool>) -> Option<&'static str> {
        let failures = if self.retry(item) { self.failures } else { 0 } + 1;
        *self = Self::default();
        let Err(error) = result else { return None };
        if error == BUSY && failures < Self::ATTEMPTS {
            self.item = Some(item);
            self.failures = failures;
            return None;
        }
        // The other reasons are normal, such as a file list or a missing permission.
        [BUSY, INVALID, UNSUPPORTED]
            .into_iter()
            .find(|known| error == known)
    }
}

// Several sessions can fail to send the same item. One notice is enough.
fn tell_unsent(app: &AppHandle, host: bool, seq: u32, message: &str) {
    static TOLD: AtomicU32 = AtomicU32::new(0);
    if TOLD.swap(seq, Ordering::Relaxed) == seq {
        return;
    }
    const EVENT: &str = "tailnet://service-alert";
    let alert = serde_json::json!({"level": "warning", "message": message});
    let _ = if host {
        app.emit_to("main", EVENT, alert)
    } else {
        app.emit(EVENT, alert)
    };
}

/// Decides for one connection which clipboard content goes by itself.
#[derive(Default)]
struct Watcher {
    previous: Option<(u64, u32)>,
    last_focus_epoch: Option<u64>,
    last_relay_attempted: Option<(u64, u32)>,
    unsent: Unsent,
}

impl Watcher {
    /// Nothing can be sent now, and what is copied meanwhile never goes by itself.
    fn interrupted(&mut self) {
        self.previous = None;
        self.unsent = Unsent::default();
    }

    /// Whether to send what is on the clipboard. Call it once per poll.
    fn wants(&mut self, state: &AppState, link: &Link, seq: u32) -> bool {
        if !link.host && self.last_focus_epoch != Some(link.focus_epoch) {
            self.interrupted();
            self.last_focus_epoch = Some(link.focus_epoch);
        }
        let item = (link.epoch, seq);
        let due = state.lock().is_ok_and(|mut inner| {
            let Ok(session) = inner.session(&link.id) else {
                return false;
            };
            // A first Default announcement can land between two polls on the
            // same connection. Preserve the old baseline, never the old data.
            if !link.host && session.clipboard_epoch == link.epoch {
                if let Screen::FirstDefault(from) = session.clipboard_screen {
                    if let Some((epoch, _)) = &mut self.previous {
                        if *epoch == from {
                            *epoch = link.epoch;
                        }
                    }
                    if self.unsent.retry((from, seq)) {
                        self.unsent.item = Some(item);
                    }
                }
            }
            session.clipboard_sent.take_due(item)
        });
        // Never upload pre-existing local data on connect, focus switch or opt-in.
        // Relay once when another viewer session just wrote this clipboard entry.
        let changed = changed_since_poll(&mut self.previous, link.epoch, seq);
        let attempted_seq = self
            .last_relay_attempted
            .filter(|(epoch, _)| *epoch == link.epoch)
            .map(|(_, s)| s);
        let (id, host) = (&link.id, link.host);
        let relay = !changed
            && !host
            && NATIVE.lock().ok().is_some_and(|native| {
                state.lock().ok().is_some_and(|inner| {
                    inner.viewer(id).is_ok_and(|s| {
                        should_auto_relay(&native, &s.clipboard_sent, id, host, seq, attempted_seq)
                    })
                })
            });
        if relay {
            self.last_relay_attempted = Some(item);
        }
        changed || relay || due || self.unsent.retry(item)
    }
}

pub(crate) async fn watch(app: &AppHandle, id: &str, host: bool) -> R<()> {
    let state = app.state::<AppState>();
    let mut timer = interval(POLL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut watcher = Watcher::default();
    loop {
        timer.tick().await;
        let link = state
            .lock()
            .and_then(|inner| Link::bind(&inner, id, host, Operation::Auto));
        let Ok(link) = link else {
            watcher.interrupted();
            continue;
        };
        // Sample after binding so an old sequence cannot seed a newer epoch.
        let seq = clipboard_sequence();
        if seq == 0 || desktop().is_err() {
            watcher.interrupted();
            continue;
        }
        if watcher.wants(&state, &link, seq) {
            let item = (link.epoch, seq);
            let result = send(app, link, seq).await;
            if let Some(message) = watcher.unsent.finished(item, &result) {
                tell_unsent(app, host, seq, message);
            }
        }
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

pub(crate) async fn serve_pull(app: &AppHandle, Pull(link): Pull) -> R<()> {
    let Operation::ServePull(sequence) = link.op else {
        return Err(DENIED.into());
    };
    let started = Instant::now();
    loop {
        match send(app, link.clone(), sequence).await {
            Err(e)
                if e == BUSY
                    && clipboard_sequence() == sequence
                    && started.elapsed() < PASTE_RETRY_WINDOW =>
            {
                tokio::time::sleep(PASTE_RETRY).await;
            }
            result => return result.map(drop),
        }
    }
}

/// What to tell the viewer about a pull that sent nothing.
pub(crate) fn pull_answer(error: &str) -> WireMessage {
    clipboard_answer::message(match error {
        EMPTY | INVALID | UNSUPPORTED => clipboard_answer::NOTHING,
        BUSY => clipboard_answer::BUSY,
        _ => clipboard_answer::REFUSED,
    })
}

// The first chunk determines consent, not the last. Keep the reply in the
// session until the assembler verifies the whole image, so a broken transfer
// cannot consume a pull or prevent the host from answering it another way.
pub(crate) struct ViewerImages {
    chunks: ClipboardImageAssembler,
    link: Option<Link>,
}

impl ViewerImages {
    pub(crate) fn new() -> Self {
        Self {
            chunks: ClipboardImageAssembler::new(),
            link: None,
        }
    }

    pub(crate) fn clear(&mut self) {
        self.chunks.clear();
        self.link = None;
    }

    pub(crate) fn push(&mut self, state: &AppState, id: &str, wire: &[u8]) -> Option<Incoming> {
        if crate::transport::first_clipboard_image_chunk(wire) {
            self.clear();
            let mut inner = state.lock().ok()?;
            let auto = inner.prefs.clipboard_auto_sync;
            let session = inner.viewers.get_mut(id)?;
            let pending = &mut session.clipboard_pull;
            // A late answer is not an automatic push. Discard the entire
            // image, including continuations, without taking a later pull.
            if pending
                .take_if(|pull| Instant::now() >= pull.deadline)
                .is_some()
            {
                return None;
            }
            // Even a closed window reserves its answer until completion.
            let op = if let Some(pull) = pending {
                pull.image_started = true;
                Operation::PullResponse
            } else if session.clipboard_auto_sync.unwrap_or(auto) {
                Operation::Receive
            } else {
                // A refusal can beat even the first chunk of a manual reply.
                // Verify the whole image before retiring the upload. Without
                // a live pull this response can never reach the clipboard.
                let refusal = session.clipboard_sent.pull_took_refusal.as_mut()?;
                if refusal.image_started || !refusal.current(session.clipboard_epoch) {
                    return None;
                }
                refusal.image_started = true;
                Operation::PullResponse
            };
            self.link = Some(Link::bind(&inner, id, false, op).ok()?);
        }
        self.link.as_ref()?;
        let image = match self.chunks.push_wire_frame(wire) {
            Ok(image) => image?,
            Err(_) => {
                self.clear();
                return None;
            }
        };
        let payload = Sensitive(ClipboardPayload::Image(ClipboardImageData {
            width: image.width,
            height: image.height,
            png_bytes: image.png_bytes,
        }));
        let link = self.link.take()?;
        let mut inner = state.lock().ok()?;
        link.check(&inner).ok()?;
        let pull = if link.op == Operation::PullResponse {
            let session = inner.viewers.get_mut(id)?;
            // An interleaved refusal may have already answered this pull.
            // Never take a replacement request that did not start the image.
            if session.clipboard_pull.is_none() {
                session
                    .clipboard_sent
                    .discarded_pull_content(link.epoch, true);
                return None;
            }
            Some(
                session
                    .clipboard_pull
                    .take_if(|pull| pull.image_started)
                    .filter(PendingPull::waiting)?,
            )
        } else {
            None
        };
        Some(Incoming {
            link,
            payload,
            pull,
        })
    }
}

// Bind at frame arrival, before the bounded decoder queue. In particular an
// old queued push must never be able to claim a later manual pull.
pub(crate) struct Incoming {
    link: Link,
    payload: Sensitive,
    pull: Option<PendingPull>,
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
        let pull = if host {
            None
        } else {
            let auto = inner.prefs.clipboard_auto_sync;
            let session = inner.viewers.get_mut(id).ok_or(DENIED)?;
            let pull = session.clipboard_pull.take();
            if pull.as_ref().is_some_and(|pull| !pull.waiting()) {
                return Err(DENIED.into());
            }
            // A normal automatic copy is independent of a pull refusal.
            // With sync off the content has no other grant and stays out.
            if pull.is_none() && !session.clipboard_auto_sync.unwrap_or(auto) {
                session
                    .clipboard_sent
                    .discarded_pull_content(session.clipboard_epoch, false);
            }
            pull
        };
        let op = if pull.is_some() {
            Operation::PullResponse
        } else {
            Operation::Receive
        };
        let link = Link::bind(&inner, id, host, op)?;
        Ok(Self {
            link,
            payload,
            pull,
        })
    }
}

/// Received items that wait for the Windows clipboard, which another program can hold.
/// A newer item replaces an automatic one. Only a newer answer to a manual pull can
/// push out an older one, so at most `ANSWERS` of them and one automatic item wait.
pub(crate) struct Inbox<T = Incoming> {
    items: Mutex<VecDeque<(bool, T)>>,
    ready: Notify,
}

impl<T> Default for Inbox<T> {
    fn default() -> Self {
        Self {
            items: Mutex::default(),
            ready: Notify::new(),
        }
    }
}

impl<T> Inbox<T> {
    const ANSWERS: usize = 2;

    fn insert(&self, manual: bool, item: T) {
        let mut items = self.items.lock().unwrap_or_else(|p| p.into_inner());
        items.retain(|(manual, _)| *manual);
        while manual && items.len() >= Self::ANSWERS {
            items.pop_front();
        }
        items.push_back((manual, item));
        drop(items);
        self.ready.notify_one();
    }

    pub(crate) async fn next(&self) -> T {
        loop {
            let first = {
                let mut items = self.items.lock().unwrap_or_else(|p| p.into_inner());
                items.pop_front()
            };
            if let Some((_, item)) = first {
                return item;
            }
            self.ready.notified().await;
        }
    }
}

impl Inbox {
    pub(crate) fn push(&self, item: Incoming) {
        self.insert(item.pull.is_some(), item);
    }
}

fn receive_warning(id: &str, manual: bool, error: &str) -> Option<serde_json::Value> {
    // Manual pulls have their own reply. Revocation is normal, and arbitrary
    // native or peer error strings must never reach a window.
    if manual || !matches!(error, BUSY | INVALID) {
        return None;
    }
    Some(serde_json::json!({"level": "warning", "sessionId": id, "message": error}))
}

pub(crate) async fn receive_viewer(app: &AppHandle, id: &str, incoming: Incoming) {
    let manual = incoming.pull.is_some();
    if let Err(error) = receive(app, incoming).await {
        if let Some(alert) = receive_warning(id, manual, &error) {
            let _ = app.emit("tailnet://service-alert", alert);
        }
    }
}

pub(crate) async fn receive(app: &AppHandle, incoming: Incoming) -> R<()> {
    let host = incoming.link.host;
    let handle = app.clone();
    let (result, pull) = blocking(move || {
        let result = incoming.write_received(&handle);
        Ok((result, incoming.pull))
    })
    .await?;
    let result = result.map(|event| event.emit(app, host));
    if let Some(pull) = pull {
        let _ = pull.reply.send(result.clone().map(|()| true));
    }
    result
}

impl Incoming {
    fn pull_still_live(&self) -> bool {
        self.pull.as_ref().is_none_or(PendingPull::waiting)
    }

    // Hold the guard through publication so revocation and the native commit
    // are ordered. Check the original pull last, after OpenClipboard and the
    // desktop probe, not just when the item entered the inbox.
    fn commit_guard<'a>(
        &self,
        state: &'a AppState,
        check_desktop: impl FnOnce() -> R<()>,
    ) -> Option<std::sync::MutexGuard<'a, Inner>> {
        let inner = state.lock().ok()?;
        self.link.check(&inner).ok()?;
        check_desktop().ok()?;
        self.pull_still_live().then_some(inner)
    }

    fn write_received(&self, handle: &AppHandle) -> R<Transfer> {
        let Self { link, payload, .. } = self;
        let mut native = NATIVE.lock().map_err(|_| DENIED)?;
        if !self.pull_still_live() {
            return Err(DENIED.into());
        }
        let digest = echo_digest(&payload.0);
        let state = handle.state::<AppState>();
        let images = link.images(&state)?;
        desktop()?;
        let bridge = Win32ClipboardBridge::new();
        let mut guard = None;
        let allow = || {
            guard = self.commit_guard(&state, desktop);
            if guard.is_some() {
                // The old sequence still belongs to the user's previous clipboard.
                native
                    .received
                    .remember_from(None, digest, Some(&link.id), !link.host);
            }
            guard.is_some()
        };
        let written = match &payload.0 {
            ClipboardPayload::Text(text) => bridge.write_text_if(text, allow),
            ClipboardPayload::Image(img) if images => {
                // Reject a mismatched envelope before publishing any PNG data.
                if img.png_bytes.get(16..20) != Some(&img.width.to_be_bytes())
                    || img.png_bytes.get(20..24) != Some(&img.height.to_be_bytes())
                {
                    return Err(INVALID.into());
                }
                bridge.write_image_if(&img.png_bytes, allow)
            }
            ClipboardPayload::Image(_) => return Err(UNSUPPORTED.into()),
        };
        if guard.is_none() {
            return Err(match written.result {
                Err(error) => native_error(error),
                Ok(_) => DENIED,
            }
            .into());
        }
        drop(guard);
        // Publishing the secondary DIB can fail after the PNG was installed. It is not the
        // number of now: somebody else can have copied something since.
        if let Some(sequence) = written.sequence {
            native
                .received
                .remember_from(Some(sequence), digest, Some(&link.id), !link.host);
        }
        written.result.map_err(|_| BUSY)?;
        if let Ok(session) = state.lock()?.session(&link.id) {
            session.clipboard_sent.peer_replaced(digest);
        }
        Ok(Transfer::new(&link.id, "receive", &payload.0))
    }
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
pub(crate) async fn clipboard_sync_for_paste(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
) -> R<bool> {
    // Query HWND/focus before taking AppState::lock() so we never block on the
    // UI thread's window_getter! while on_window_event waits on AppState.
    let hwnd = crate::focus::window_hwnd_if_focused(&window);
    let (mut link, hwnd) = {
        let state = app.state::<AppState>();
        let mut inner = state.lock()?;
        inner.check_viewer(window.label(), &session_id)?;
        let Some(hwnd) = hwnd else {
            return Ok(false);
        };
        if !crate::focus::hwnd_is_foreground(hwnd) {
            return Ok(false);
        }
        if let Ok(session) = inner.session(&session_id) {
            session.set_window_hwnd(window.label(), hwnd);
        }
        inner.activate_viewer(&session_id);
        let Ok(link) = Link::bind(&inner, &session_id, false, Operation::PasteSync) else {
            return Ok(false);
        };
        (link, hwnd)
    };
    let state = app.state::<AppState>();
    let started = Instant::now();
    let seq = clipboard_sequence();
    if seq == 0 || desktop().is_err() {
        return Ok(false);
    }
    link.paste_source = Some((hwnd, seq));
    let mut tried = false;
    loop {
        let Some(sent) =
            ready_for_paste(&state, &mut link, seq, started, clipboard_sequence).await?
        else {
            return paste_without_content(&state, &link, tried);
        };
        if !sent {
            tried = true;
            match send(&app, link.clone(), seq).await {
                Ok(sent) => return Ok(sent),
                Err(e) if retry_paste_upload(&e, started)? => {
                    tokio::time::sleep(PASTE_RETRY).await;
                    continue;
                }
                // An automatic relay may have queued this item while we waited for the gate.
                Err(e) => match paste_candidate(&state, &link, seq)? {
                    Some(true) => {}
                    Some(false) => return paste_unsent(e),
                    None => return paste_without_content(&state, &link, tried),
                },
            }
        }
        return fence(&state, &link, seq).await.map(|()| true);
    }
}

fn retry_paste_upload(error: &str, started: Instant) -> R<bool> {
    if error == PASTE_MEMORY {
        return Err(BUSY.into());
    }
    Ok(error == BUSY && started.elapsed() < PASTE_RETRY_WINDOW)
}

/// There is nothing to send for a paste chord (any more). If sharing ended while this very
/// paste was sending, the key would paste what the remote PC had before, so it is an error.
/// Without such an attempt the paste is meant for the clipboard of the remote PC.
fn paste_without_content(state: &AppState, link: &Link, tried: bool) -> R<bool> {
    if tried {
        link.check(&*state.lock()?)?;
    }
    Ok(false)
}

/// Nothing was sent for a paste chord. With an error the viewer drops the paste key, or the
/// remote PC would paste what it had before. Content that can never be sent is no error:
/// it would block every paste until something else is copied here.
fn paste_unsent(error: String) -> R<bool> {
    if [EMPTY, INVALID, UNSUPPORTED].contains(&error.as_str()) {
        Ok(false)
    } else {
        Err(error)
    }
}

#[cfg(test)]
#[test]
fn only_a_failed_upload_stops_the_paste_key() {
    for nothing_to_send in [EMPTY, INVALID, UNSUPPORTED] {
        assert_eq!(paste_unsent(nothing_to_send.into()), Ok(false));
    }
    for failed in [BUSY, DENIED, "State unavailable"] {
        assert_eq!(paste_unsent(failed.into()), Err(failed.into()));
    }
}

/// Whether a paste would send this text if it were on the clipboard now.
#[cfg(test)]
pub(crate) fn paste_sends(state: &AppState, id: &str, text: &str) -> bool {
    let digest = echo_digest(&ClipboardPayload::Text(text.into()));
    let native = NATIVE.lock().unwrap();
    let inner = state.lock().unwrap();
    let link = Link::bind(&inner, id, false, Operation::PasteSync).unwrap();
    let sent = &link.check(&inner).unwrap().clipboard_sent;
    sent.check_for(link.op, id, false, &native, clipboard_sequence(), digest)
        .is_ok()
}

// A screen announcement can precede its barrier by a few packets. Keep the
// original consent and item while waiting; never paste a replacement instead.
async fn ready_for_paste(
    state: &AppState,
    link: &mut Link,
    seq: u32,
    started: Instant,
    current: impl Fn() -> u32,
) -> R<Option<bool>> {
    let mut waited = false;
    loop {
        if link.display_epoch == 0 {
            let inner = state.lock()?;
            let session = inner.viewer(&link.id)?;
            // Only the first ordinary announcement can settle an in-flight
            // chord. Focus, opt-in and channel changes still invalidate it.
            if matches!(session.clipboard_screen, Screen::FirstDefault(from) if from == link.epoch)
            {
                link.epoch = session.clipboard_epoch;
                link.display_epoch = session.display_epoch;
            }
            link.authorize(&inner)?;
        }
        match paste_candidate(state, link, seq) {
            Err(error) if error == BUSY && started.elapsed() < PASTE_RETRY_WINDOW => {
                tokio::time::sleep(PASTE_RETRY).await;
                if current() != seq {
                    return Err(BUSY.into());
                }
                waited = true;
            }
            Ok(None) if waited => return Err(DENIED.into()),
            result => return result,
        }
    }
}

// Reject protected items before any clipboard read. Some(true) means that this session
// has already queued the item. `Sent::check_for` repeats these rules with its digest.
fn paste_candidate(state: &AppState, link: &Link, seq: u32) -> R<Option<bool>> {
    let native = NATIVE.lock().map_err(|_| DENIED)?;
    if native.internal_sequence == Some(seq)
        || native
            .received
            .blocks_auto_send(Some(seq), None, &link.id, link.host, None)
    {
        return Ok(None);
    }
    let inner = state.lock()?;
    let session = match link.authorized_source(&inner, clipboard_sequence) {
        Ok(session) => session,
        // Ok(None) lets the chord through with the host's previous clipboard.
        Err(error) if error == BUSY || link.paste_source.is_some() => return Err(error),
        Err(_) => return Ok(None),
    };
    // A remote file-path paste uploads nothing and needs no clipboard ACK.
    if session.clipboard_sent.is_suppressed_sequence(seq) {
        return Ok(None);
    }
    if awaiting_display_ack(session) {
        return Err(BUSY.into());
    }
    Ok(Some(session.clipboard_sent.has_for_paste(seq)))
}

#[tauri::command]
pub(crate) async fn clipboard_pull(
    window: WebviewWindow,
    state: State<'_, AppState>,
    session_id: String,
) -> R<bool> {
    let state = state.inner().clone();
    let answer = blocking(move || {
        desktop()?;
        let mut inner = state.lock()?;
        inner.check_viewer(window.label(), &session_id)?;
        request_pull(&mut inner, &session_id)
    })
    .await?;
    pulled(answer).await
}

/// True once the content is on this PC's clipboard, false if there was none.
async fn pulled(answer: oneshot::Receiver<R<bool>>) -> R<bool> {
    match timeout(PULL_WAIT, answer).await {
        Ok(answer) => answer.unwrap_or_else(|_| Err(DENIED.into())),
        Err(_) => Err(NO_ANSWER.into()),
    }
}

fn request_pull(inner: &mut Inner, id: &str) -> R<oneshot::Receiver<R<bool>>> {
    Link::bind(inner, id, false, Operation::Pull)?;
    let session = inner.session(id)?;
    // The host takes a request from before the ACK for one that the new layout retired,
    // and may not answer it.
    if awaiting_display_ack(session) {
        return Err(BUSY.into());
    }
    // An answer does not say which request it is for. Even a closed
    // window's unanswered request must not become a new window's answer.
    if session
        .clipboard_pull
        .as_ref()
        .is_some_and(|pull| Instant::now() < pull.deadline)
    {
        return Err(BUSY.into());
    }
    session.send(WireMessage::SessionControl(
        ControlCommand::RequestClipboard,
    ))?;
    let (reply, answer) = oneshot::channel();
    session.clipboard_sent.pull_took_refusal = None;
    session.clipboard_pull = Some(PendingPull {
        deadline: Instant::now() + PULL_WAIT,
        reply,
        image_started: false,
    });
    Ok(answer)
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

/// An ordinary copy of the launcher. The page cannot do this: the browser reports success
/// even when another program holds the clipboard and nothing was written.
#[tauri::command]
pub(crate) async fn copy_text(window: WebviewWindow, text: String) -> R<()> {
    crate::commands::main_only(&window)?;
    let text = Zeroizing::new(text);
    blocking(move || copy_with(&text, |text| Win32ClipboardBridge::new().write_text(text))).await
}

/// The text may be a secret, so no error says more than its kind.
fn copy_with(text: &str, write: impl FnOnce(&str) -> Result<(), InputError>) -> R<()> {
    if text.is_empty() {
        return Err(EMPTY.into());
    }
    write(text).map_err(|error| native_error(error).into())
}

#[cfg(test)]
mod tests;
