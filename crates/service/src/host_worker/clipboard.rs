//! Default-desktop-only clipboard bridge for `--host-worker`.
//! Runs clipboard reads and writes on a dedicated OS thread that stays on `winsta0\default`
//! and pauses completely on `Winlogon` (even when UAC control is enabled).
use super::{
    refusals::{AskedAt, Refusals},
    session::{SessionShared, SessionSnapshot},
};
use crate::{
    clipboard_commit::{PendingCommit, PendingCommits},
    query_active_input_desktop,
};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU64, AtomicU8, Ordering},
        Arc, Mutex, MutexGuard, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};
use tailnet_desk_capture::memory;
use tailnet_desk_input::{
    attach_thread_to_default_desktop, clipboard_digest, clipboard_sequence, release_thread_desktop,
    ClipboardPayload, ClipboardWrite, InputError, Win32ClipboardBridge, MAX_CLIPBOARD_UTF8_BYTES,
};
use tailnet_desk_protocol::{
    clipboard_answer, encode_clipboard_image_chunks, encode_wire_message, DesktopKind, WireMessage,
    MAX_CLIPBOARD_TEXT_WIRE_BYTES,
};
use tokio::sync::{mpsc, oneshot, watch};
use zeroize::{Zeroize, Zeroizing};

const POLL_INTERVAL: Duration = Duration::from_millis(300);
const ECHO_TTL: Duration = Duration::from_secs(15);
const ECHO_HISTORY_CAP: usize = 8;

static NEXT_CLIP_SEQ: AtomicU64 = AtomicU64::new(1);

pub(super) struct SensitivePayload(pub(super) ClipboardPayload);

impl Drop for SensitivePayload {
    fn drop(&mut self) {
        match &mut self.0 {
            ClipboardPayload::Text(t) => t.zeroize(),
            ClipboardPayload::Image(img) => img.png_bytes.zeroize(),
        }
    }
}

struct DigestEntry {
    sequence: Option<u32>,
    digest: [u8; 32],
    at: Instant,
    /// The other side has received something else since.
    replaced: bool,
}

#[derive(Default)]
struct DigestRing(VecDeque<DigestEntry>);

impl DigestRing {
    fn remember(&mut self, sequence: Option<u32>, digest: [u8; 32], now: Instant) {
        self.0.retain(|item| item.digest != digest);
        if self.0.len() >= ECHO_HISTORY_CAP {
            self.0.pop_front();
        }
        self.0.push_back(DigestEntry {
            sequence,
            digest,
            at: now,
            replaced: false,
        });
    }

    fn matches(&self, sequence: Option<u32>, digest: [u8; 32], now: Instant) -> bool {
        self.0.iter().any(|item| {
            now.saturating_duration_since(item.at) < ECHO_TTL
                && ((item.digest == digest && !item.replaced)
                    || (sequence.is_some() && sequence == item.sequence))
        })
    }
}

/// Echo suppression ring buffer (recent 8 digests, 15s TTL + last auto-sent digest).
#[derive(Default)]
pub(crate) struct EchoSuppressor {
    received: DigestRing,
    sent: DigestRing,
    internal: DigestRing,
    internal_sequence: Option<u32>,
    last_auto_sent: Option<[u8; 32]>,
}

impl EchoSuppressor {
    pub(crate) fn record_received(
        &mut self,
        sequence: Option<u32>,
        digest: [u8; 32],
        now: Instant,
    ) {
        if sequence.is_some() && sequence != self.internal_sequence {
            self.internal_sequence = None;
        }
        self.received.remember(sequence, digest, now);
        // The viewer holds this now. What it got from here before counts as new when
        // it is copied again.
        self.sent.0.retain(|item| item.digest == digest);
        self.last_auto_sent.take_if(|sent| *sent != digest);
    }

    pub(crate) fn record_internal(
        &mut self,
        sequence: Option<u32>,
        digest: [u8; 32],
        now: Instant,
    ) {
        self.internal.remember(sequence, digest, now);
        if let Some(seq) = sequence.filter(|&seq| seq != 0) {
            self.internal_sequence = Some(seq);
        }
    }

    fn is_internal(&self, sequence: u32, digest: [u8; 32], now: Instant) -> bool {
        (sequence != 0 && self.internal_sequence == Some(sequence))
            || self.internal.matches(Some(sequence), digest, now)
    }

    pub(crate) fn record_sent(&mut self, digest: [u8; 32], is_auto: bool, now: Instant) {
        // The viewer no longer holds what it got before.
        self.sent.0.clear();
        self.last_auto_sent.take_if(|sent| *sent != digest);
        self.sent.remember(None, digest, now);
        // The same the other way round. The item that is still on this clipboard has
        // its sequence, and never goes back.
        for item in &mut self.received.0 {
            item.replaced |= item.digest != digest;
        }
        if is_auto {
            self.last_auto_sent = Some(digest);
        }
    }

    /// The item never got to the viewer, so copying it again has to send it.
    fn forget_sent(&mut self, digest: [u8; 32]) {
        self.sent.0.retain(|item| item.digest != digest);
        self.last_auto_sent.take_if(|sent| *sent == digest);
    }

    pub(crate) fn should_suppress_auto(
        &self,
        sequence: u32,
        digest: [u8; 32],
        now: Instant,
    ) -> bool {
        self.is_internal(sequence, digest, now)
            || self.received.matches(Some(sequence), digest, now)
            || self.sent.matches(None, digest, now)
            || self.last_auto_sent == Some(digest)
    }

    pub(crate) fn should_suppress_pull(
        &self,
        sequence: u32,
        digest: [u8; 32],
        now: Instant,
    ) -> bool {
        self.is_internal(sequence, digest, now)
            || self.received.matches(Some(sequence), digest, now)
    }

    fn suppresses_read(
        &self,
        source: u32,
        rendered: u32,
        digest: [u8; 32],
        auto: bool,
        now: Instant,
    ) -> bool {
        // A delayed rendering is still the original item, even if its byte
        // representation changed. Never echo a local path or a received copy.
        (source != rendered && self.should_suppress_pull(source, digest, now))
            || if auto {
                self.should_suppress_auto(rendered, digest, now)
            } else {
                self.should_suppress_pull(rendered, digest, now)
            }
    }
}

/// Promotion out of the replaceable slot and publication of a new clipboard
/// value must be ordered together. Never hold this lock across a Win32 call.
#[derive(Default)]
struct Outbox {
    pending: Option<(OutboundClipBatch, [u8; 32])>,
    echo: EchoSuppressor,
    writing: bool,
    last_queued: u64,
    withdrawn_through: u64,
    queued_auto: Option<[u8; 32]>,
}

impl Outbox {
    fn record(
        &mut self,
        latest: &Arc<LatestClipboard>,
        digest: [u8; 32],
        is_auto: bool,
    ) -> SentRecord {
        self.last_queued += 1;
        self.queued_auto = is_auto.then_some(digest);
        self.echo.record_sent(digest, is_auto, Instant::now());
        SentRecord {
            latest: latest.clone(),
            id: self.last_queued,
            digest,
            written: false,
        }
    }
}

/// An item counts as sent from the moment it is queued. Roll that back if
/// it is dropped, but never undo a later copy of the same item.
struct SentRecord {
    latest: Arc<LatestClipboard>,
    id: u64,
    digest: [u8; 32],
    written: bool,
}

impl Drop for SentRecord {
    fn drop(&mut self) {
        let mut outbox = self.latest.outbox();
        if self.id == outbox.last_queued {
            outbox.queued_auto = None;
            if !self.written {
                outbox.echo.forget_sent(self.digest);
            }
        }
    }
}

#[derive(PartialEq, Eq)]
enum Dispatch {
    Ready,
    Writing,
    Withdrawn,
}

/// A viewer that asked for the clipboard waits for it. Tells it that nothing comes if
/// the content is dropped before its last frame is written.
struct PullReply {
    refusals: Arc<Refusals>,
    asked: AskedAt,
    written: bool,
}

impl Drop for PullReply {
    fn drop(&mut self) {
        if !self.written {
            self.refusals.pull(self.asked, clipboard_answer::REFUSED);
        }
    }
}

// Keep all chunks until the last one is written. The viewer clears its
// incomplete image when a new display layout is announced.
pub(super) struct OutboundClipBatch {
    clip_epoch: u64,
    display_epoch: u64,
    is_auto: bool,
    frames: Vec<Zeroizing<Vec<u8>>>,
    next: usize,
    /// Set when the batch is queued.
    record: Option<SentRecord>,
    /// Set for content the viewer asked for.
    reply: Option<PullReply>,
}

impl OutboundClipBatch {
    /// The frame from the last `next_wire` is on the socket.
    pub(super) fn frame_written(&mut self) {
        let complete = !self.frames.is_empty() && self.next == self.frames.len();
        if let Some(mut record) = self.record.take_if(|_| complete) {
            record.written = true;
        }
        if let Some(reply) = self.reply.as_mut() {
            reply.written = complete;
        }
    }

    pub(super) fn has_more(&self) -> bool {
        self.next < self.frames.len()
    }

    fn dispatch(&self) -> Dispatch {
        let Some(record) = self.record.as_ref().filter(|_| self.is_auto) else {
            return Dispatch::Ready;
        };
        let outbox = record.latest.outbox();
        if record.id <= outbox.withdrawn_through {
            Dispatch::Withdrawn
        } else if outbox.writing {
            Dispatch::Writing
        } else {
            Dispatch::Ready
        }
    }

    pub(super) fn can_advance(&self, shared: &SessionShared) -> bool {
        let (epoch, paused, _) = shared.clipboard_watch_state();
        epoch != Some(self.clip_epoch) || (!paused && self.dispatch() != Dispatch::Writing)
    }

    pub(super) fn next_wire(
        &mut self,
        shared: &SessionShared,
        desktop: DesktopKind,
    ) -> Option<&[u8]> {
        self.next_on_desktop(
            shared,
            desktop == DesktopKind::Default
                && query_active_input_desktop().ok() == Some(DesktopKind::Default),
        )
    }

    fn next_on_desktop(&mut self, shared: &SessionShared, live_default: bool) -> Option<&[u8]> {
        let (epoch, paused, display) = shared.clipboard_watch_state();
        // The writer may already own an earlier frame. Check again at each
        // handoff so it cannot finish a superseded image.
        let dispatch = self.dispatch();
        if !live_default
            || epoch != Some(self.clip_epoch)
            || (!self.is_auto && self.display_epoch != display)
            || dispatch == Dispatch::Withdrawn
        {
            self.frames.clear();
            return None;
        }
        // A transition can begin after the writer evaluated its select guard.
        if paused || dispatch == Dispatch::Writing || !self.has_more() {
            return None;
        }
        if self.display_epoch != display {
            self.display_epoch = display;
            self.next = 0;
        }
        let wire = &self.frames[self.next];
        self.next += 1;
        Some(wire.as_slice())
    }
}

#[derive(Default)]
struct LatestClipboard {
    outbox: Mutex<Outbox>,
    ready: tokio::sync::Notify,
    commits: PendingCommits,
}

#[derive(Clone, Copy)]
enum Publication {
    Viewer,
    Internal,
}

impl LatestClipboard {
    fn outbox(&self) -> MutexGuard<'_, Outbox> {
        self.outbox.lock().unwrap_or_else(|e| e.into_inner())
    }

    // A write already withdrew pending automatic copies. Don't launch another
    // reader to fetch the same path or the image we just received.
    fn already_published(&self, sequence: u32, now: Instant) -> bool {
        let outbox = self.outbox();
        let echo = &outbox.echo;
        echo.internal_sequence == Some(sequence)
            || echo.received.0.iter().any(|item| {
                item.sequence == Some(sequence) && now.saturating_duration_since(item.at) < ECHO_TTL
            })
    }

    fn replace(&self, batch: OutboundClipBatch, digest: [u8; 32]) {
        let old = self.outbox().pending.replace((batch, digest));
        self.ready.notify_one();
        // Wipe the superseded batch outside the slot lock.
        drop(old);
    }

    /// The clipboard holds `digest` now, and that is not going out. Something older
    /// that still waits would replace it on the other PC.
    fn withdraw_older(&self, digest: [u8; 32]) {
        let old = self
            .outbox()
            .pending
            .take_if(|(_, waiting)| *waiting != digest);
        drop(old);
    }

    // Only the clipboard thread publishes. The callback runs after validation
    // and opening the clipboard, immediately before EmptyClipboard.
    fn begin_write(&self) {
        self.outbox().writing = true;
    }

    fn finish_write(
        &self,
        shared: &SessionShared,
        source: Publication,
        digest: [u8; 32],
        written: ClipboardWrite,
    ) -> bool {
        let mut outbox = self.outbox();
        if !outbox.writing {
            return false;
        }
        outbox.writing = false;
        let success = matches!(written.result, Ok(true));
        // A partial publication can own the clipboard despite a format error.
        // Conversely, a successful write can already have lost ownership.
        let old = if success || written.sequence.is_some() {
            outbox.withdrawn_through = outbox.last_queued;
            if let Some(queued) = outbox.queued_auto.take() {
                outbox.echo.forget_sent(queued);
            }
            let now = Instant::now();
            match source {
                Publication::Viewer => outbox.echo.record_received(written.sequence, digest, now),
                Publication::Internal => outbox.echo.record_internal(written.sequence, digest, now),
            }
            // Even a matching automatic copy is now an echo or a local-only path.
            outbox.pending.take()
        } else {
            None
        };
        let resume = outbox.pending.is_some();
        drop(outbox);
        if resume {
            self.ready.notify_one();
        }
        shared.clipboard_ready.notify_one();
        drop(old);
        success
    }

    fn take_pending(self: &Arc<Self>) -> Option<OutboundClipBatch> {
        let mut outbox = self.outbox();
        if outbox.writing {
            return None;
        }
        let (mut batch, digest) = outbox.pending.take()?;
        batch.record = Some(outbox.record(self, digest, true));
        Some(batch)
    }

    async fn forward(self: &Arc<Self>, outbound: &mpsc::Sender<OutboundClipBatch>) {
        loop {
            self.ready.notified().await;
            // Reserve first so a slow socket cannot pin an obsolete auto copy.
            let Ok(permit) = outbound.reserve().await else {
                return;
            };
            if let Some(batch) = self.take_pending() {
                permit.send(batch);
            }
        }
    }
}

enum Destination<'a> {
    Auto,
    Pull(
        &'a mut Option<mpsc::OwnedPermit<OutboundClipBatch>>,
        AskedAt,
    ),
}

// Cancellation from the transfer owner and the native write compete for the same grant.
#[derive(Default)]
struct PathGrant {
    state: AtomicU8,
    published: OnceLock<(u32, u32)>,
}

#[derive(Clone)]
pub(super) struct PathCopy {
    sequence: u32,
    grant: Arc<PathGrant>,
    // At most one native write can have started on this session's clipboard thread.
    predecessor: Option<Arc<PathGrant>>,
}

impl PathCopy {
    const PENDING: u8 = 0;
    const STARTED: u8 = 1;
    const CANCELLED: u8 = 2;

    pub(super) fn new(sequence: u32, previous: Option<Self>) -> Self {
        let predecessor = previous.and_then(|old| {
            if old.transition(Self::CANCELLED) == Err(Self::STARTED) {
                Some(old.grant)
            } else {
                old.predecessor
            }
        });
        Self {
            sequence,
            grant: Arc::default(),
            predecessor,
        }
    }

    pub(super) fn pending(&self) -> bool {
        self.grant.state.load(Ordering::Acquire) == Self::PENDING
    }

    fn transition(&self, next: u8) -> Result<u8, u8> {
        self.grant
            .state
            .compare_exchange(Self::PENDING, next, Ordering::AcqRel, Ordering::Acquire)
    }

    fn published(&self, before: u32, written: &ClipboardWrite) {
        // The bridge provides a sequence only while it can still prove ownership.
        if let (Ok(true), Some(after)) = (&written.result, written.sequence) {
            let _ = self.grant.published.set((before, after));
        }
    }

    pub(super) fn cancel(&self) {
        let _ = self.transition(Self::CANCELLED);
    }
}

#[derive(Clone)]
struct PathWrite {
    deadline: Instant,
    copy: PathCopy,
}

impl PathWrite {
    fn pending(&self) -> bool {
        Instant::now() < self.deadline && self.copy.pending()
    }

    // Only the proven result of the path write we overtook may replace our baseline.
    fn try_start(&self, sequence: u32) -> bool {
        sequence != 0
            && self.copy.sequence != 0
            && (sequence == self.copy.sequence
                || self.copy.predecessor.as_ref().is_some_and(|previous| {
                    previous.published.get() == Some(&(self.copy.sequence, sequence))
                }))
            && Instant::now() < self.deadline
            && self.copy.transition(PathCopy::STARTED).is_ok()
    }
}

// Dropping the calling future must also withdraw a queued write.
struct PathWait(PathWrite);

impl PathWait {
    fn new(timeout: Duration, copy: PathCopy) -> Self {
        Self(PathWrite {
            deadline: Instant::now() + timeout,
            copy,
        })
    }

    async fn result(self, mut reply: oneshot::Receiver<bool>) -> bool {
        match tokio::time::timeout_at(self.0.deadline.into(), &mut reply).await {
            Ok(result) => result.unwrap_or(false),
            // Once the clipboard callback wins, only the actual write can decide the result.
            Err(_) if self.0.copy.transition(PathCopy::CANCELLED) == Err(PathCopy::STARTED) => {
                reply.await.unwrap_or(false)
            }
            Err(_) => false,
        }
    }
}

impl Drop for PathWait {
    fn drop(&mut self) {
        self.0.copy.cancel();
    }
}

enum ClipJob {
    Receive {
        clip_epoch: u64,
        asked: AskedAt,
        allow_images: bool,
        payload: SensitivePayload,
        queued_image: Option<QueuedImage>,
        // Dropped with the job, whether it was written, refused or never dequeued.
        commit: PendingCommit,
    },
    WriteInternalText {
        clip_epoch: u64,
        write: PathWrite,
        text: Zeroizing<String>,
        commit: PendingCommit,
        reply: oneshot::Sender<bool>,
    },
    ServePull {
        permit: mpsc::OwnedPermit<OutboundClipBatch>,
        clip_epoch: u64,
        asked: AskedAt,
        allow_images: bool,
    },
    Poll {
        allow_images: bool,
        _slot: tokio::sync::OwnedSemaphorePermit,
    },
}

impl ClipJob {
    fn dequeued(&mut self) {
        // The single native writer can now hold this image. Leave capacity for
        // one more even while binding to the desktop or publishing is slow.
        if let Self::Receive { queued_image, .. } = self {
            drop(queued_image.take());
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum QueueError {
    Full,
    /// Nothing can be shared, or the worker is gone.
    Closed,
}

#[derive(Default)]
struct Counters {
    queue_full: AtomicU64,
    queued_images: AtomicU64,
    desktop_unavailable: AtomicU64,
    busy: AtomicU64,
    changed: AtomicU64,
    read_failed: AtomicU64,
}

impl Counters {
    fn full(&self) -> QueueError {
        self.queue_full.fetch_add(1, Ordering::Relaxed);
        QueueError::Full
    }

    // Count normal admissions too: a change in pressure must see the backlog
    // already in the FIFO. A PNG is bounded by the wire image limit (8 MiB).
    fn reserve_image(
        self: &Arc<Self>,
        pressure: memory::Pressure,
    ) -> Result<QueuedImage, QueueError> {
        if pressure.is_low() {
            self.queued_images
                .compare_exchange(0, 1, Ordering::Relaxed, Ordering::Relaxed)
                .map_err(|_| self.full())?;
        } else {
            self.queued_images.fetch_add(1, Ordering::Relaxed);
        }
        Ok(QueuedImage(self.clone()))
    }
}

// Follow the payload through queue refusal and shutdown as well as dequeue.
struct QueuedImage(Arc<Counters>);

impl Drop for QueuedImage {
    fn drop(&mut self) {
        self.0.queued_images.fetch_sub(1, Ordering::Relaxed);
    }
}

const RETRY_INTERVAL: Duration = Duration::from_millis(150);
const MAX_RETRIES: usize = 4;

#[derive(Default)]
struct PollState {
    epoch: Option<u64>,
    observed_seq: Option<u32>,
    processed_seq: Option<u32>,
    // A baseline gets no reads. Each new copy gets its own bounded budget,
    // even if it first appears on the last attempt of a poll.
    attempts_left: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PollError {
    Busy,
    Changed,
    Read,
    Preempted,
    Stopped,
}

fn read_error(error: InputError) -> PollError {
    if error.is_busy_error() {
        PollError::Busy
    } else {
        PollError::Read
    }
}

impl PollState {
    fn active_epoch(&mut self, shared: &SessionShared, bind: impl FnOnce() -> bool) -> Option<u64> {
        let (epoch, paused, _) = shared.clipboard_watch_state();
        if epoch.is_none() || epoch != self.epoch {
            *self = Self::default();
        }
        let epoch = epoch.filter(|_| !paused)?;
        // Do not consume the one-shot ACK sample if this thread cannot yet
        // observe the desktop. A changed grant invalidates it independently.
        if !bind() {
            *self = Self::default();
            return None;
        }
        if self.epoch.is_none() {
            if let Some(seq) = shared.take_clipboard_baseline(epoch) {
                self.observe(epoch, seq);
            }
        }
        Some(epoch)
    }

    // A baseline, an exhausted read, and a successful read are distinct.
    fn observe(&mut self, epoch: u64, seq: u32) -> bool {
        if self.epoch != Some(epoch) {
            *self = Self {
                epoch: Some(epoch),
                observed_seq: Some(seq),
                ..Self::default()
            };
            return false;
        }
        if self.observed_seq != Some(seq) {
            self.observed_seq = Some(seq);
            self.attempts_left = MAX_RETRIES + 1;
        }
        self.processed_seq != Some(seq) && self.attempts_left != 0
    }

    fn run(
        &mut self,
        epoch: u64,
        mut sample: impl FnMut() -> Option<u32>,
        mut process: impl FnMut(u32) -> Result<u32, PollError>,
        mut wait: impl FnMut(Duration),
        counters: &Counters,
    ) -> Result<(), PollError> {
        for attempt in 0..=MAX_RETRIES {
            if attempt > 0 {
                wait(RETRY_INTERVAL);
            }
            let Some(seq) = sample() else {
                return Err(PollError::Stopped);
            };
            if seq == 0 {
                counters.busy.fetch_add(1, Ordering::Relaxed);
                if attempt == MAX_RETRIES {
                    return Err(PollError::Busy);
                }
                continue;
            }
            if !self.observe(epoch, seq) {
                return Ok(());
            }
            match process(seq) {
                Ok(rendered) => {
                    self.observed_seq = Some(rendered);
                    self.processed_seq = Some(rendered);
                    return Ok(());
                }
                Err(error @ (PollError::Stopped | PollError::Preempted)) => return Err(error),
                Err(error) => {
                    let counter = match error {
                        PollError::Busy => &counters.busy,
                        PollError::Changed => &counters.changed,
                        _ => &counters.read_failed,
                    };
                    counter.fetch_add(1, Ordering::Relaxed);
                    self.attempts_left = match error {
                        PollError::Busy | PollError::Changed => self.attempts_left - 1,
                        _ => 0,
                    };
                    if attempt == MAX_RETRIES || self.attempts_left == 0 {
                        return Err(error);
                    }
                }
            }
        }
        unreachable!()
    }
}

struct ClipboardThread {
    shared: Arc<SessionShared>,
    snapshot: watch::Receiver<Arc<SessionSnapshot>>,
    latest: Arc<LatestClipboard>,
    counters: Arc<Counters>,
    bridge: Win32ClipboardBridge,
}

impl ClipboardThread {
    fn bind(&self) -> bool {
        if on_default_desktop(&self.snapshot) && attach_thread_to_default_desktop().is_ok() {
            return true;
        }
        self.counters
            .desktop_unavailable
            .fetch_add(1, Ordering::Relaxed);
        false
    }

    fn run(&self, mut rx: mpsc::Receiver<ClipJob>) {
        let mut state = PollState::default();
        while let Some(mut job) = rx.blocking_recv() {
            job.dequeued();
            if matches!(&job, ClipJob::WriteInternalText { write, .. } if !write.pending()) {
                continue;
            }
            // Polls check authority before binding and recheck it on every attempt.
            if !matches!(&job, ClipJob::Poll { .. }) && !self.bind() {
                match &job {
                    ClipJob::ServePull { asked, .. } => {
                        self.shared.refusals.pull(*asked, clipboard_answer::REFUSED);
                    }
                    ClipJob::Receive { asked, .. } => {
                        self.shared.refusals.upload(*asked, clipboard_answer::BUSY);
                    }
                    _ => {}
                }
                if !on_default_desktop(&self.snapshot) {
                    state = PollState::default();
                }
                continue;
            }
            match job {
                ClipJob::Receive {
                    clip_epoch,
                    asked,
                    allow_images,
                    payload,
                    mut commit,
                    ..
                } => {
                    let written = handle_receive(
                        &self.bridge,
                        &self.latest,
                        &self.shared,
                        &self.snapshot,
                        clip_epoch,
                        allow_images,
                        payload,
                    );
                    if written {
                        commit.written();
                    } else {
                        self.shared.refusals.upload(asked, clipboard_answer::BUSY);
                    }
                    drop(commit);
                }
                ClipJob::WriteInternalText {
                    clip_epoch,
                    write,
                    text,
                    commit,
                    reply,
                } => {
                    let ok = handle_write_internal_text(
                        &self.bridge,
                        &self.latest,
                        &self.shared,
                        &self.snapshot,
                        clip_epoch,
                        &text,
                        &write,
                    );
                    let _ = reply.send(ok);
                    drop(commit);
                }
                ClipJob::ServePull {
                    permit,
                    clip_epoch,
                    asked,
                    allow_images,
                } => {
                    let mut permit = Some(permit);
                    let result = serve(
                        || {
                            handle_send(
                                &self.bridge,
                                &self.latest,
                                &self.shared,
                                &self.snapshot,
                                Destination::Pull(&mut permit, asked),
                                clip_epoch,
                                asked.layout,
                                allow_images,
                                clipboard_sequence(),
                            )
                            .map(|(_, queued)| queued)
                        },
                        thread::sleep,
                    );
                    if let Some(reason) = pull_answer(result) {
                        self.shared.refusals.pull(asked, reason);
                    }
                }
                ClipJob::Poll { allow_images, .. } => {
                    // The next observed permission epoch resets the baseline. A layout
                    // pause alone must leave the last observation and retries intact.
                    let Some(epoch) = state.active_epoch(&self.shared, || self.bind()) else {
                        continue;
                    };
                    let _ = state.run(
                        epoch,
                        || {
                            (self.shared.clipboard_watch_epoch() == Some(epoch) && self.bind())
                                .then(clipboard_sequence)
                        },
                        |seq| self.process(epoch, seq, allow_images),
                        thread::sleep,
                        &self.counters,
                    );
                }
            }
        }
        if release_thread_desktop().is_err() {
            self.counters
                .desktop_unavailable
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    fn process(&self, epoch: u64, seq: u32, allow_images: bool) -> Result<u32, PollError> {
        if self.shared.clipboard_watch_epoch() != Some(epoch) {
            return Err(PollError::Stopped);
        }
        let display_epoch = self.snapshot.borrow().epoch;
        handle_send(
            &self.bridge,
            &self.latest,
            &self.shared,
            &self.snapshot,
            Destination::Auto,
            epoch,
            display_epoch,
            allow_images,
            seq,
        )
        .map(|(rendered, _)| rendered)
    }
}

/// A manual request gets the same patience as an automatic copy.
fn serve(
    mut attempt: impl FnMut() -> Result<bool, PollError>,
    mut wait: impl FnMut(Duration),
) -> Result<bool, PollError> {
    for _ in 0..MAX_RETRIES {
        match attempt() {
            Err(PollError::Busy | PollError::Changed) => wait(RETRY_INTERVAL),
            result => return result,
        }
    }
    attempt()
}

/// What to tell the viewer, unless the content itself is on its way.
fn pull_answer(result: Result<bool, PollError>) -> Option<&'static str> {
    match result {
        Ok(true) => None,
        Ok(false) => Some(clipboard_answer::NOTHING),
        Err(PollError::Busy | PollError::Changed | PollError::Read | PollError::Preempted) => {
            Some(clipboard_answer::BUSY)
        }
        Err(PollError::Stopped) => Some(clipboard_answer::REFUSED),
    }
}

pub(super) struct ClipboardWorker {
    poll_session: std::sync::Weak<SessionShared>,
    privacy: Arc<super::display::PrivacyGate>,
    outbound: mpsc::Sender<OutboundClipBatch>,
    latest: Arc<LatestClipboard>,
    tx: mpsc::Sender<ClipJob>,
    poll_slot: Arc<tokio::sync::Semaphore>,
    counters: Arc<Counters>,
}

impl ClipboardWorker {
    pub(super) fn spawn(
        shared: Arc<SessionShared>,
        snapshot: watch::Receiver<Arc<SessionSnapshot>>,
        outbound: mpsc::Sender<OutboundClipBatch>,
    ) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel::<ClipJob>(8);
        let counters = Arc::<Counters>::default();
        let latest = Arc::<LatestClipboard>::default();
        let worker = ClipboardThread {
            shared: shared.clone(),
            snapshot,
            latest: latest.clone(),
            counters: counters.clone(),
            bridge: Win32ClipboardBridge::new(),
        };
        thread::Builder::new()
            .name("svc-host-clipboard".into())
            .spawn(move || worker.run(rx))
            .map_err(|_| "Clipboard thread unavailable".to_owned())?;
        Ok(Self {
            poll_session: Arc::downgrade(&shared),
            privacy: shared.privacy.clone(),
            tx,
            latest,
            outbound,
            counters,
            poll_slot: Arc::new(tokio::sync::Semaphore::new(1)),
        })
    }

    /// Received payloads that have not reached the Win32 clipboard yet.
    pub(super) fn commits(&self) -> &PendingCommits {
        &self.latest.commits
    }

    /// Content of the viewer was thrown away before anybody tried to write it. The paste key
    /// behind it must not bring what was here before.
    pub(super) fn lost(&self) {
        drop(self.commits().begin());
    }

    fn enqueue(&self, job: ClipJob) -> Result<(), QueueError> {
        self.tx.try_send(job).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => self.counters.full(),
            mpsc::error::TrySendError::Closed(_) => QueueError::Closed,
        })
    }

    fn poll(&self, allow_images: bool) -> Result<(), QueueError> {
        if self.tx.is_closed() {
            return Err(QueueError::Closed);
        }
        // The permit follows the job and is returned on every exit, including bind failure.
        let Ok(slot) = self.poll_slot.clone().try_acquire_owned() else {
            return Ok(());
        };
        self.enqueue(ClipJob::Poll {
            allow_images,
            _slot: slot,
        })
    }

    pub(super) fn receive(
        &self,
        clip_epoch: u64,
        asked: AskedAt,
        allow_images: bool,
        payload: ClipboardPayload,
    ) -> Result<(), QueueError> {
        self.receive_with_pressure(clip_epoch, asked, allow_images, payload, memory::pressure)
    }

    fn receive_with_pressure(
        &self,
        clip_epoch: u64,
        asked: AskedAt,
        allow_images: bool,
        payload: ClipboardPayload,
        pressure: impl FnOnce() -> memory::Pressure,
    ) -> Result<(), QueueError> {
        let payload = SensitivePayload(payload);
        // Begin even on refusal: a later paste must not use an older write
        // that is still in flight. Never overwrite a queued request in place.
        let commit = self.commits().begin();
        if self.privacy.paused() || self.tx.is_closed() {
            return Err(QueueError::Closed);
        }
        let queued_image = match &payload.0 {
            ClipboardPayload::Image(_) => Some(self.counters.reserve_image(pressure())?),
            ClipboardPayload::Text(_) => None,
        };
        self.enqueue(ClipJob::Receive {
            clip_epoch,
            asked,
            allow_images,
            payload,
            queued_image,
            commit,
        })
    }

    /// Writes a host-local path to the active console desktop clipboard without
    /// ever letting it echo or be pulled back over the wire.
    pub(super) async fn write_received_file_path(
        &self,
        clip_epoch: u64,
        path: String,
        copy: PathCopy,
    ) -> bool {
        if !copy.pending()
            || self.privacy.paused()
            || path.is_empty()
            || path.len() > MAX_CLIPBOARD_UTF8_BYTES
            || path.contains('\0')
        {
            return false;
        }
        let text = Zeroizing::new(path);
        // The answer tells the viewer how it went. A failure must not stop later pastes.
        let commit = self.commits().begin_local();
        let slot = match tokio::time::timeout(Duration::from_millis(500), self.tx.reserve()).await {
            Ok(Ok(slot)) => slot,
            Ok(Err(_)) => return false,
            Err(_) => {
                self.counters.queue_full.fetch_add(1, Ordering::Relaxed);
                return false;
            }
        };
        if !copy.pending() {
            return false;
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        let wait = PathWait::new(Duration::from_millis(750), copy);
        slot.send(ClipJob::WriteInternalText {
            clip_epoch,
            write: wait.0.clone(),
            text,
            commit,
            reply: reply_tx,
        });
        wait.result(reply_rx).await
    }

    pub(super) fn serve_pull(
        &self,
        clip_epoch: u64,
        asked: AskedAt,
        allow_images: bool,
    ) -> Result<(), QueueError> {
        if self.privacy.paused() {
            return Err(QueueError::Closed);
        }
        if let Some(shared) = self.poll_session.upgrade() {
            if !shared.allows_clipboard_send(clip_epoch) {
                return Err(QueueError::Closed);
            }
        }
        // Explicit pulls are never overwritten. Report pressure at admission.
        let permit = self
            .outbound
            .clone()
            .try_reserve_owned()
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => self.counters.full(),
                mpsc::error::TrySendError::Closed(_) => QueueError::Closed,
            })?;
        self.enqueue(ClipJob::ServePull {
            permit,
            clip_epoch,
            asked,
            allow_images,
        })
    }
}

/// A worker whose queue is drained by the test, so nothing touches the real clipboard.
#[cfg(test)]
pub(super) struct HeldJobs(mpsc::Receiver<ClipJob>);

#[cfg(test)]
impl HeldJobs {
    pub(super) fn worker(shared: &SessionShared) -> (ClipboardWorker, Self) {
        let (tx, rx) = mpsc::channel(8);
        let worker = ClipboardWorker {
            poll_session: Default::default(),
            privacy: shared.privacy.clone(),
            tx,
            outbound: mpsc::channel(1).0,
            latest: Arc::default(),
            counters: Arc::default(),
            poll_slot: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        (worker, Self(rx))
    }

    /// Returns the guard of the next payload, still pending.
    pub(super) async fn next(&mut self) -> PendingCommit {
        match self.0.recv().await {
            Some(ClipJob::Receive { commit, .. }) => commit,
            _ => panic!("expected clipboard content"),
        }
    }
}

fn on_default_desktop(snapshot: &watch::Receiver<Arc<SessionSnapshot>>) -> bool {
    snapshot.borrow().desktop == DesktopKind::Default
        && query_active_input_desktop().ok() == Some(DesktopKind::Default)
}

/// Returns whether the content is on the clipboard now.
fn handle_receive(
    bridge: &Win32ClipboardBridge,
    latest: &LatestClipboard,
    shared: &SessionShared,
    snapshot: &watch::Receiver<Arc<SessionSnapshot>>,
    clip_epoch: u64,
    allow_images: bool,
    payload: SensitivePayload,
) -> bool {
    if !on_default_desktop(snapshot) || !shared.allows_clipboard_receive(clip_epoch) {
        return false;
    }
    let digest = clipboard_digest(&payload.0);
    let allow = || {
        if !on_default_desktop(snapshot) || !shared.allows_clipboard_receive(clip_epoch) {
            return false;
        }
        latest.begin_write();
        true
    };
    let written = match &payload.0 {
        ClipboardPayload::Text(text) => bridge.write_text_if(text, allow),
        ClipboardPayload::Image(img) if allow_images => {
            if img.png_bytes.get(16..20) != Some(&img.width.to_be_bytes())
                || img.png_bytes.get(20..24) != Some(&img.height.to_be_bytes())
            {
                return false;
            }
            bridge.write_image_if(&img.png_bytes, allow)
        }
        ClipboardPayload::Image(_) => return false,
    };
    latest.finish_write(shared, Publication::Viewer, digest, written)
}

fn handle_write_internal_text(
    bridge: &Win32ClipboardBridge,
    latest: &LatestClipboard,
    shared: &SessionShared,
    snapshot: &watch::Receiver<Arc<SessionSnapshot>>,
    clip_epoch: u64,
    text: &str,
    write: &PathWrite,
) -> bool {
    if !on_default_desktop(snapshot) || !shared.allows_clipboard_receive(clip_epoch) {
        return false;
    }
    let digest = clipboard_digest(&ClipboardPayload::Text(text.to_owned()));
    let mut before = 0;
    let allow = || {
        if shared.live_file_policy().is_none()
            || !on_default_desktop(snapshot)
            || !shared.allows_clipboard_receive(clip_epoch)
        {
            return false;
        }
        before = clipboard_sequence();
        if !write.try_start(before) {
            return false;
        }
        latest.begin_write();
        true
    };
    let written = bridge.write_text_if(text, allow);
    write.copy.published(before, &written);
    latest.finish_write(shared, Publication::Internal, digest, written)
}

fn encode_payload(
    payload: &mut SensitivePayload,
    allow_images: bool,
) -> Option<Vec<Zeroizing<Vec<u8>>>> {
    let sequence = NEXT_CLIP_SEQ.fetch_add(1, Ordering::Relaxed);
    match &mut payload.0 {
        ClipboardPayload::Text(text) => {
            if text.is_empty() || text.len() > MAX_CLIPBOARD_UTF8_BYTES || text.contains('\0') {
                return None;
            }
            let mut wire_msg = WireMessage::ClipboardText {
                text: std::mem::take(text),
                sequence,
            };
            let encoded = encode_wire_message(&wire_msg);
            if let WireMessage::ClipboardText { text: inner, .. } = &mut wire_msg {
                inner.zeroize();
            }
            let frame = Zeroizing::new(encoded.ok()?);
            if frame.len() > MAX_CLIPBOARD_TEXT_WIRE_BYTES {
                return None;
            }
            Some(vec![frame])
        }
        ClipboardPayload::Image(img) if allow_images => {
            let chunks =
                encode_clipboard_image_chunks(sequence, img.width, img.height, &img.png_bytes)
                    .ok()?;
            Some(chunks.into_iter().map(Zeroizing::new).collect())
        }
        ClipboardPayload::Image(_) => None,
    }
}

// A pending write needs this thread before the paste behind it. Remember why
// we cancelled even when a queue refusal releases the commit during pipe I/O.
fn read_guard<'a>(
    commits: &'a PendingCommits,
    authorized: impl Fn() -> bool + 'a,
) -> impl Fn() -> Result<(), PollError> + 'a {
    let cancelled = std::cell::Cell::new(None);
    move || {
        if let Some(reason) = cancelled.get() {
            return Err(reason);
        }
        let reason = if !authorized() {
            PollError::Stopped
        } else if !commits.is_idle() {
            PollError::Preempted
        } else {
            return Ok(());
        };
        cancelled.set(Some(reason));
        Err(reason)
    }
}

// Either desktop's exclusion markers or a file copy must stop the read.
// Only the console user can reliably see registered formats such as PNG.
fn ordinary_payload(
    eligible: Result<bool, InputError>,
    read: impl FnOnce() -> Result<(Option<ClipboardPayload>, u32), InputError>,
    expected: u32,
    current: impl FnOnce() -> u32,
    allowed: impl Fn() -> Result<(), PollError>,
) -> Result<(Option<SensitivePayload>, u32), PollError> {
    allowed()?;
    let result = match eligible {
        Ok(true) => read().map(|(data, seq)| (data.map(SensitivePayload), seq)),
        Ok(false) => Ok((None, expected)),
        Err(error) => Err(error),
    };
    allowed()?;
    // A delayed renderer may advance the number under the clipboard lock.
    // A copy made after the lock was released is never part of that read.
    if current() != result.as_ref().map_or(expected, |(_, seq)| *seq) {
        return Err(PollError::Changed);
    }
    result.map_err(read_error)
}

/// The sequence consumed by this attempt, and whether it queued any content.
#[allow(clippy::too_many_arguments)]
fn handle_send(
    bridge: &Win32ClipboardBridge,
    latest: &Arc<LatestClipboard>,
    shared: &SessionShared,
    snapshot: &watch::Receiver<Arc<SessionSnapshot>>,
    destination: Destination<'_>,
    clip_epoch: u64,
    display_epoch: u64,
    allow_images: bool,
    sequence: u32,
) -> Result<(u32, bool), PollError> {
    let is_auto = matches!(destination, Destination::Auto);
    let allowed = read_guard(&latest.commits, || {
        !shared.ended.load(Ordering::Acquire)
            && shared.allows_clipboard_send(clip_epoch)
            && (is_auto || snapshot.borrow().epoch == display_epoch)
            && on_default_desktop(snapshot)
    });
    allowed()?;
    if sequence == 0 || sequence != clipboard_sequence() {
        return Err(PollError::Changed);
    }
    if latest.already_published(sequence, Instant::now()) {
        return Ok((sequence, false));
    }
    let (payload, rendered) = ordinary_payload(
        bridge.may_share_at(sequence),
        || {
            let user = super::files::active_console_user()
                .map_err(|_| InputError::Clipboard("console unavailable".into()))?;
            crate::user_picker::read_shared_clipboard(&user, sequence, allow_images, &|| {
                allowed().is_ok()
            })
        },
        sequence,
        clipboard_sequence,
        &allowed,
    )?;
    let Some(mut payload) = payload else {
        return Ok((rendered, false));
    };
    let digest = clipboard_digest(&payload.0);
    let suppressed =
        latest
            .outbox()
            .echo
            .suppresses_read(sequence, rendered, digest, is_auto, Instant::now());
    if suppressed {
        if is_auto {
            latest.withdraw_older(digest);
        }
        return Ok((rendered, false));
    }
    let Some(frames) = encode_payload(&mut payload, allow_images) else {
        return Ok((rendered, false));
    };
    if rendered != clipboard_sequence() {
        return Err(PollError::Changed);
    }
    allowed()?;
    if frames
        .iter()
        .any(|wire| wire.len() > MAX_CLIPBOARD_TEXT_WIRE_BYTES)
    {
        return Err(PollError::Stopped);
    }
    let mut batch = OutboundClipBatch {
        clip_epoch,
        display_epoch,
        is_auto,
        frames,
        next: 0,
        record: None,
        reply: None,
    };
    match destination {
        Destination::Auto => latest.replace(batch, digest),
        Destination::Pull(permit, asked) => {
            let permit = permit.take().ok_or(PollError::Stopped)?;
            batch.record = Some(latest.outbox().record(latest, digest, false));
            batch.reply = Some(PullReply {
                refusals: shared.refusals.clone(),
                asked,
                written: false,
            });
            permit.send(batch);
        }
    }
    Ok((rendered, true))
}

pub(super) async fn watch_clipboard(worker: Arc<ClipboardWorker>, allow_images: bool) {
    tokio::select! {
        _ = worker.latest.forward(&worker.outbound) => (),
        _ = poll_clipboard(&worker,allow_images) => (),
    }
}

async fn poll_clipboard(worker: &ClipboardWorker, allow_images: bool) {
    let mut timer = tokio::time::interval(POLL_INTERVAL);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        let Some(shared) = worker.poll_session.upgrade() else {
            return;
        };
        if shared.clipboard_watch_epoch().is_none() {
            continue;
        }
        if worker.poll(allow_images) == Err(QueueError::Closed) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn delayed_file_path_cannot_overwrite_a_new_copy_after_timeout() {
        let (shared, dir) = super::super::session::clipboard_fixture();
        let (worker, mut jobs) = HeldJobs::worker(&shared);
        // Leave the job in the actual queue through the entire reply timeout.
        assert!(
            !worker
                .write_received_file_path(1, "old-path".into(), PathCopy::new(7, None))
                .await
        );
        let mut clipboard = String::from("new copy");
        let ClipJob::WriteInternalText { write, text, .. } = jobs.0.try_recv().unwrap() else {
            panic!("missing file path");
        };
        assert!(!write.pending());
        if write.try_start(7) {
            clipboard = text.to_string();
        }
        assert_eq!(clipboard, "new copy");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Content of the viewer was lost, and then the path of a file is to be copied.
    #[tokio::test]
    async fn a_file_path_makes_up_for_lost_content_only_if_it_is_written() {
        let (shared, dir) = super::super::session::clipboard_fixture();
        let (worker, mut jobs) = HeldJobs::worker(&shared);
        let commits = worker.commits().clone();
        let path = || worker.write_received_file_path(1, "path".into(), PathCopy::new(7, None));
        let full = async || {
            let slots: Vec<_> = std::iter::from_fn(|| worker.tx.try_reserve().ok()).collect();
            assert!(!slots.is_empty());
            assert!(!path().await);
        };
        full().await;
        assert!(!commits.would_paste_old(clipboard_sequence), "nothing lost");

        // Another program may copy something at the same moment.
        let lost = loop {
            let number = clipboard_sequence();
            worker.lost();
            if commits.would_paste_old(|| number) {
                break number;
            }
        };
        full().await;
        assert!(commits.is_idle());
        assert!(commits.would_paste_old(|| lost), "the queue was full");
        for ok in [false, true] {
            let acting = async {
                let Some(ClipJob::WriteInternalText { commit, reply, .. }) = jobs.0.recv().await
                else {
                    panic!("missing file path");
                };
                assert!(!commits.is_idle(), "the paste key waits for it");
                let _ = reply.send(ok);
                drop(commit);
            };
            let (copied, ()) = tokio::join!(path(), acting);
            assert_eq!(copied, ok);
            // Windows gives a new number only to what is written.
            let number = lost.wrapping_add(ok.into());
            assert_eq!(commits.would_paste_old(|| number), !ok, "{ok}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn file_path_commit_rechecks_sequence_and_revocation_with_the_clipboard_open() {
        for (before, now) in [(0, 0), (7, 8)] {
            let wait = PathWait::new(Duration::from_secs(5), PathCopy::new(before, None));
            assert!(!wait.0.try_start(now));
        }
        let copy = PathCopy::new(7, None);
        let wait = PathWait::new(Duration::from_secs(5), copy.clone());
        copy.cancel();
        assert!(!wait.0.try_start(7));
    }

    #[test]
    fn following_path_accepts_only_the_confirmed_write_it_overtook() {
        for (baseline, success, owned, now, allowed) in [
            (7, true, Some(8), 8, true),
            (7, true, Some(8), 9, false),
            (6, true, Some(8), 8, false),
            (7, true, None, 8, false),
            (7, false, Some(8), 8, false),
            (0, true, Some(8), 8, false),
        ] {
            let first = PathWait::new(Duration::from_secs(5), PathCopy::new(7, None));
            assert!(first.0.try_start(7));
            let pending = PathCopy::new(7, Some(first.0.copy.clone()));
            let last = PathCopy::new(baseline, Some(pending.clone()));
            assert!(!pending.pending());
            first.0.copy.published(
                7,
                &ClipboardWrite {
                    result: Ok(success),
                    sequence: owned,
                },
            );
            let wait = PathWait::new(Duration::from_secs(5), last);
            assert_eq!(wait.0.try_start(now), allowed);
        }
    }

    #[tokio::test]
    async fn file_path_write_obeys_deadline_and_caller_cancellation() {
        let expired = PathWait::new(Duration::ZERO, PathCopy::new(7, None));
        assert!(!expired.0.try_start(7));

        let wait = PathWait::new(Duration::from_secs(5), PathCopy::new(7, None));
        let write = wait.0.clone();
        assert!(write.pending());
        drop(wait);
        assert!(!write.try_start(7));

        let wait = PathWait::new(Duration::from_secs(5), PathCopy::new(7, None));
        let (tx, rx) = oneshot::channel();
        assert!(wait.0.try_start(7));
        tx.send(true).unwrap();
        assert!(wait.result(rx).await);
    }

    #[tokio::test]
    async fn started_file_path_write_returns_actual_result_after_deadline() {
        for success in [true, false] {
            let copy = PathCopy::new(7, None);
            let wait = PathWait::new(Duration::from_millis(500), copy.clone());
            let (tx, rx) = oneshot::channel();
            assert!(wait.0.try_start(7));
            copy.cancel();
            assert!(!wait.0.try_start(7));
            let deadline = wait.0.deadline;
            let (result, ()) = tokio::join!(wait.result(rx), async {
                tokio::time::sleep_until((deadline + Duration::from_millis(20)).into()).await;
                tx.send(success).unwrap();
            });
            assert_eq!(result, success);
        }
    }

    #[test]
    fn split_image_restarts_after_layout_ack_but_never_after_authority_change() {
        use tailnet_desk_protocol::{ClipboardImageAssembler, CLIPBOARD_IMAGE_CHUNK_BYTES};
        let (shared, dir, _console) = super::super::session::control_fixture();
        shared.set_share_clipboard(true);
        let layout = |epoch| {
            shared.apply_transition(
                epoch,
                DesktopKind::Default,
                false,
                false,
                true,
                Default::default(),
            );
        };
        layout(1);
        shared.ack_epoch(1, DesktopKind::Default, false);
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(CLIPBOARD_IMAGE_CHUNK_BYTES + 1, 7);
        let make_batch = |is_auto| OutboundClipBatch {
            clip_epoch: shared.clipboard_watch_epoch().unwrap(),
            display_epoch: shared.display_epoch(),
            is_auto,
            frames: encode_clipboard_image_chunks(7, 1, 1, &png)
                .unwrap()
                .into_iter()
                .map(Zeroizing::new)
                .collect(),
            next: 0,
            record: None,
            reply: None,
        };
        let mut viewer = ClipboardImageAssembler::new();
        let mut batch = make_batch(true);
        let mut manual = make_batch(false);
        let first = batch.next_on_desktop(&shared, true).unwrap().to_vec();
        assert!(viewer.push_wire_frame(&first).unwrap().is_none());
        assert!(batch.has_more());
        layout(2);
        viewer.clear();
        assert!(!batch.can_advance(&shared));
        assert!(batch.next_on_desktop(&shared, true).is_none());
        shared.ack_epoch(2, DesktopKind::Default, false);
        assert!(batch.can_advance(&shared));
        assert!(manual.next_on_desktop(&shared, true).is_none());
        assert!(!manual.has_more());
        let restarted = batch.next_on_desktop(&shared, true).unwrap();
        assert_eq!(restarted, first);
        assert!(viewer.push_wire_frame(restarted).unwrap().is_none());
        let last = batch.next_on_desktop(&shared, true).unwrap();
        let image = viewer.push_wire_frame(last).unwrap().unwrap();
        assert_eq!(image.png_bytes, png);
        assert!(!batch.has_more());

        let mut revoked = make_batch(true);
        assert!(revoked.next_on_desktop(&shared, true).is_some());
        shared.set_view_only(true);
        shared.set_view_only(false);
        assert!(revoked.next_on_desktop(&shared, true).is_none());
        assert!(!revoked.has_more());

        let mut private = make_batch(true);
        assert!(private.next_on_desktop(&shared, true).is_some());
        shared.privacy.set(true);
        assert!(private.next_on_desktop(&shared, true).is_none());
        shared.privacy.set(false);
        assert!(!private.has_more());

        let mut locked = make_batch(true);
        assert!(locked.next_on_desktop(&shared, true).is_some());
        shared.apply_transition(
            3,
            DesktopKind::Winlogon,
            true,
            true,
            true,
            Default::default(),
        );
        assert!(locked.can_advance(&shared));
        assert!(locked.next_on_desktop(&shared, false).is_none());
        assert!(!locked.has_more());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn clipboard_initial_ack_only_processes_new_copies() {
        use super::super::session::clipboard_fixture_with_desktop_state;

        for (first, layout, expected) in [
            (10, false, None),
            (11, false, Some(11)),
            (12, true, Some(12)),
        ] {
            let (shared, dir) = clipboard_fixture_with_desktop_state(true, true);
            let boundary = |epoch| {
                shared.apply_transition(
                    epoch,
                    DesktopKind::Default,
                    false,
                    false,
                    true,
                    Default::default(),
                );
            };
            let mut state = PollState::default();
            boundary(1);
            shared.ack_epoch_with(2, DesktopKind::Default, false, || panic!("stale ACK"));
            assert_eq!(state.active_epoch(&shared, || true), None);
            shared.ack_epoch_with(1, DesktopKind::Default, false, || 10);
            shared.ack_epoch_with(1, DesktopKind::Default, false, || panic!("duplicate ACK"));
            if layout {
                boundary(2);
                assert_eq!(state.active_epoch(&shared, || true), None);
                shared.ack_epoch_with(2, DesktopKind::Default, false, || panic!("layout ACK"));
            }
            let epoch = state.active_epoch(&shared, || true).unwrap();
            let mut sent = None;
            for _ in 0..2 {
                state
                    .run(
                        epoch,
                        || Some(first),
                        |seq| {
                            assert_eq!(sent.replace(seq), None);
                            Ok(seq)
                        },
                        |_| panic!("unexpected retry"),
                        &Counters::default(),
                    )
                    .unwrap();
            }
            assert_eq!(sent, expected);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn clipboard_initial_ack_survives_a_late_default_desktop_and_failed_first_bind() {
        use super::super::session::clipboard_fixture_with_desktop_state;

        for initial in [DesktopKind::Winlogon, DesktopKind::Default] {
            let (shared, dir) = clipboard_fixture_with_desktop_state(true, true);
            let mut state = PollState::default();
            shared.apply_transition(1, initial, true, false, true, Default::default());
            if initial == DesktopKind::Winlogon {
                shared.ack_epoch_with(1, initial, true, || panic!("locked desktop"));
            }
            shared.apply_transition(
                2,
                DesktopKind::Default,
                false,
                false,
                true,
                Default::default(),
            );
            shared.ack_epoch_with(1, initial, true, || panic!("obsolete grant"));
            shared.ack_epoch_with(2, DesktopKind::Default, false, || 55);
            assert_eq!(state.active_epoch(&shared, || false), None);
            let grant = state.active_epoch(&shared, || true).unwrap();
            assert!(state.observe(grant, 56));
            state.processed_seq = Some(56);
            assert_eq!(state.active_epoch(&shared, || true), Some(grant));
            assert!(!state.observe(grant, 56));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn clipboard_initial_ack_requires_a_stable_grant_and_nonzero_sequence() {
        use super::super::session::clipboard_fixture_with_desktop_state;

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Case {
            Disabled,
            Paused,
            Zero,
            ChangedDuringAck,
            RevokedAfterAck,
        }
        for case in [
            Case::Disabled,
            Case::Paused,
            Case::Zero,
            Case::ChangedDuringAck,
            Case::RevokedAfterAck,
        ] {
            let (shared, dir) = clipboard_fixture_with_desktop_state(true, case != Case::Disabled);
            shared.apply_transition(
                1,
                DesktopKind::Default,
                false,
                false,
                true,
                Default::default(),
            );
            if case == Case::Paused {
                shared.privacy.set(true);
            }
            shared.ack_epoch_with(1, DesktopKind::Default, false, || match case {
                Case::Disabled | Case::Paused => panic!("no grant"),
                Case::Zero => 0,
                Case::ChangedDuringAck => {
                    shared.privacy.invalidate_clipboard();
                    10
                }
                Case::RevokedAfterAck => 10,
            });
            if case == Case::RevokedAfterAck {
                shared.privacy.set(true);
            }
            shared.privacy.set(false);
            let mut state = PollState::default();
            if case == Case::Disabled {
                assert_eq!(state.active_epoch(&shared, || true), None);
            } else {
                let epoch = state.active_epoch(&shared, || true).unwrap();
                assert!(!state.observe(epoch, 11));
                assert!(state.observe(epoch, 12));
            }
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn layout_ack_preserves_clipboard_sequence_but_not_revoked_data() {
        let (shared, dir, _console) = super::super::session::control_fixture();
        shared.set_share_clipboard(true);
        let boundary = |epoch, desktop| {
            shared.apply_transition(epoch, desktop, true, false, true, Default::default());
        };
        let mut state = PollState::default();
        boundary(1, DesktopKind::Default);
        assert_eq!(state.active_epoch(&shared, || true), None);
        shared.ack_epoch(1, DesktopKind::Default, true);
        let first = state.active_epoch(&shared, || true).unwrap();
        assert!(!state.observe(first, 10));
        // Copy 11 arrives after the last tick but before the layout update.
        boundary(2, DesktopKind::Default);
        assert_eq!(state.active_epoch(&shared, || true), None);
        shared.ack_epoch(1, DesktopKind::Default, true);
        assert!(shared.is_held());
        shared.ack_epoch(2, DesktopKind::Default, true);
        assert_eq!(state.active_epoch(&shared, || true), Some(first));
        assert!(state.observe(first, 11));
        state.processed_seq = Some(11);
        boundary(3, DesktopKind::Default);
        assert_eq!(state.active_epoch(&shared, || true), None);
        shared.ack_epoch(3, DesktopKind::Default, true);
        assert_eq!(state.active_epoch(&shared, || true), Some(first));
        assert!(!state.observe(first, 11));
        boundary(5, DesktopKind::Winlogon);
        shared.ack_epoch(5, DesktopKind::Winlogon, true);
        boundary(6, DesktopKind::Default);
        shared.ack_epoch(6, DesktopKind::Default, true);
        let next = state.active_epoch(&shared, || true).unwrap();
        assert_ne!(first, next);
        assert!(!state.observe(next, 12));
        shared.set_view_only(true);
        shared.set_view_only(false);
        let restored = state.active_epoch(&shared, || true).unwrap();
        assert_ne!(next, restored);
        assert!(!state.observe(restored, 13));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn busy_and_changing_sequences_only_commit_the_stable_copy() {
        let mut state = PollState::default();
        assert!(!state.observe(3, 10));
        let counters = Counters::default();
        let mut samples = [11, 11, 12, 13].into_iter();
        let mut visits = 0;
        let mut waits = Vec::new();
        state
            .run(
                3,
                || samples.next(),
                |seq| {
                    visits += 1;
                    match visits {
                        1 => Err(PollError::Busy),
                        2 | 3 => Err(PollError::Changed),
                        _ => {
                            assert_eq!(seq, 13);
                            Ok(seq)
                        }
                    }
                },
                |d| waits.push(d),
                &counters,
            )
            .unwrap();
        assert_eq!(waits, [Duration::from_millis(150); 3]);
        assert_eq!(state.processed_seq, Some(13));
        assert!(!state.observe(3, 13));
        assert_eq!(counters.busy.load(Ordering::Relaxed), 1);
        assert_eq!(counters.changed.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn materializing_a_copy_does_not_echo_it_or_consume_the_next_copy() {
        let mut state = PollState::default();
        assert!(!state.observe(1, 40));
        let counters = Counters::default();
        let mut reads = Vec::new();
        for observed in [41, 42, 43] {
            state
                .run(
                    1,
                    || Some(observed),
                    |seq| {
                        reads.push(seq);
                        Ok(if seq == 41 { 42 } else { seq })
                    },
                    |_| panic!("unexpected retry"),
                    &counters,
                )
                .unwrap();
        }
        assert_eq!(reads, [41, 43]);

        let now = Instant::now();
        let mut echo = EchoSuppressor::default();
        echo.record_received(Some(41), [1; 32], now);
        for automatic in [false, true] {
            assert!(echo.suppresses_read(41, 42, [2; 32], automatic, now));
            assert!(!echo.suppresses_read(43, 43, [2; 32], automatic, now));
        }
    }

    #[test]
    fn a_fresh_copy_keeps_its_own_retry_budget_across_polls() {
        for becomes_readable in [true, false] {
            let mut state = PollState::default();
            assert!(!state.observe(1, 10));
            let counters = Counters::default();
            // Earlier copies change during the read. The last one is still
            // being published when it is sampled at the end of this poll.
            let fresh = 11 + MAX_RETRIES as u32;
            let mut samples = (11..fresh).chain(std::iter::repeat(fresh));
            let mut reads = 0;
            let mut sent = None;
            let mut poll = || {
                state.run(
                    1,
                    || samples.next(),
                    |seq| {
                        if seq != fresh {
                            return Err(PollError::Changed);
                        }
                        reads += 1;
                        if reads == 1 || !becomes_readable {
                            return Err(PollError::Busy);
                        }
                        assert_eq!(sent.replace(seq), None);
                        Ok(seq)
                    },
                    |_| {},
                    &counters,
                )
            };
            assert_eq!(poll(), Err(PollError::Busy));
            if becomes_readable {
                assert_eq!(poll(), Ok(()));
            } else {
                assert_eq!(poll(), Err(PollError::Busy));
            }
            assert_eq!(poll(), Ok(()));
            assert_eq!(sent, becomes_readable.then_some(fresh));
            assert_eq!(reads, if becomes_readable { 2 } else { MAX_RETRIES + 1 });
        }
    }

    #[test]
    fn retries_are_bounded_and_never_cross_a_permission_boundary() {
        let counters = Counters::default();
        let mut state = PollState::default();
        assert!(!state.observe(1, 1));
        let mut waits = 0;
        let result = state.run(
            1,
            || Some(2),
            |_| Err(PollError::Busy),
            |_| waits += 1,
            &counters,
        );
        assert_eq!(result, Err(PollError::Busy));
        assert_eq!(waits, 4);
        assert_eq!(state.processed_seq, None);
        assert!(!state.observe(1, 2));
        let mut samples = [Some(3), None].into_iter();
        assert_eq!(
            state.run(
                1,
                || samples.next().unwrap(),
                |_| Err(PollError::Busy),
                |_| {},
                &counters
            ),
            Err(PollError::Stopped)
        );
        assert!(!state.observe(2, 4));
        assert!(state.observe(2, 5));
        assert_eq!(
            state.run(
                2,
                || Some(5),
                |_| Err(PollError::Read),
                |_| panic!(),
                &counters
            ),
            Err(PollError::Read)
        );
        assert_eq!(state.processed_seq, None);
        assert_eq!(counters.read_failed.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn blocked_writer_delivers_only_the_latest_automatic_copy() {
        let slot = Arc::<LatestClipboard>::default();
        let (tx, mut rx) = mpsc::channel(1);
        let batch = |epoch| OutboundClipBatch {
            clip_epoch: epoch,
            display_epoch: 1,
            is_auto: true,
            frames: vec![Zeroizing::new(vec![1])],
            next: 1,
            record: None,
            reply: None,
        };
        tx.try_send(batch(0)).unwrap();
        slot.replace(batch(1), [1; 32]);
        tokio::select! {
            _=slot.forward(&tx)=>panic!(),
            _=async {
                tokio::task::yield_now().await;
                slot.replace(batch(2), [2;32]);
                assert!(!slot.outbox().echo.should_suppress_auto(3,[1;32],Instant::now()));
                slot.replace(batch(3), [1;32]);
                assert_eq!(rx.recv().await.unwrap().clip_epoch,0);
                let mut sent = rx.recv().await.unwrap();
                assert_eq!(sent.clip_epoch,3);
                sent.frame_written();
                drop(sent);
                assert!(slot.outbox().echo.should_suppress_auto(3,[1;32],Instant::now()));
                assert!(!slot.outbox().echo.should_suppress_auto(3,[2;32],Instant::now()));
                assert!(rx.is_empty());
            }=>()
        }
    }

    fn held_queue() -> (
        ClipboardWorker,
        mpsc::Receiver<ClipJob>,
        mpsc::Receiver<OutboundClipBatch>,
    ) {
        let (tx, rx) = mpsc::channel(8);
        let (outbound, receiver) = mpsc::channel(8);
        let worker = ClipboardWorker {
            poll_session: Default::default(),
            privacy: Arc::default(),
            tx,
            outbound,
            latest: Arc::default(),
            counters: Arc::default(),
            poll_slot: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        (worker, rx, receiver)
    }

    fn queue_image(worker: &ClipboardWorker, pressure: memory::Pressure) -> Result<(), QueueError> {
        // Admission is by permit, independent of PNG size. No large fixture or
        // native write is needed to exercise the worst-case queue occupancy.
        let image = tailnet_desk_input::ClipboardImageData {
            width: 1,
            height: 1,
            png_bytes: b"\x89PNG\r\n\x1a\n".to_vec(),
        };
        worker.receive_with_pressure(
            1,
            AskedAt::default(),
            true,
            ClipboardPayload::Image(image),
            || pressure,
        )
    }

    #[test]
    fn image_pressure_limits_pending_pngs_even_with_a_stalled_native_write() {
        use memory::Pressure::{Critical, Low, Normal};
        use tailnet_desk_protocol::MAX_CLIPBOARD_IMAGE_BYTES;
        for (pressure, waiting) in [(Normal, 8), (Low, 1), (Critical, 1)] {
            let (worker, mut rx, _outbound) = held_queue();
            queue_image(&worker, pressure).unwrap();
            let mut active = rx.try_recv().unwrap();
            active.dequeued();
            for _ in 0..waiting {
                queue_image(&worker, pressure).unwrap();
            }
            assert_eq!(queue_image(&worker, pressure), Err(QueueError::Full));
            assert_eq!(rx.len(), waiting);
            if pressure.is_low() {
                assert!((1 + rx.len()) * MAX_CLIPBOARD_IMAGE_BYTES <= 16 * 1024 * 1024);
            }
            assert_eq!(worker.counters.queue_full.load(Ordering::Relaxed), 1);
            // Closed wins even while the queue still holds its permits.
            rx.close();
            assert_eq!(queue_image(&worker, pressure), Err(QueueError::Closed));
            assert_eq!(worker.counters.queue_full.load(Ordering::Relaxed), 1);
            drop(active);
            drop(rx);
            assert!(worker.commits().is_idle());
            assert_eq!(worker.counters.queued_images.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn image_pressure_accounts_for_earlier_copies_and_a_failed_newer_paste() {
        use memory::Pressure::{Low, Normal};
        let (worker, mut rx, _outbound) = held_queue();
        // A change in pressure cannot evict an acknowledged job or allow the
        // clipboard contents preceding a refused image to be pasted instead.
        let lost = loop {
            let sequence = clipboard_sequence();
            queue_image(&worker, Normal).unwrap();
            queue_image(&worker, Normal).unwrap();
            assert_eq!(queue_image(&worker, Low), Err(QueueError::Full));
            for _ in 0..2 {
                let ClipJob::Receive { mut commit, .. } = rx.try_recv().unwrap() else {
                    panic!("expected an older image");
                };
                commit.written();
            }
            if clipboard_sequence() == sequence {
                break sequence;
            }
        };
        assert!(worker.commits().is_idle());
        assert!(worker.commits().would_paste_old(|| lost));
        queue_image(&worker, Low).unwrap();
        let ClipJob::Receive { mut commit, .. } = rx.try_recv().unwrap() else {
            panic!("expected the next image");
        };
        commit.written();
        drop(commit);
        assert!(!worker.commits().would_paste_old(|| lost));
    }

    #[tokio::test]
    async fn image_pressure_preserves_pull_path_and_new_text_in_fifo_order() {
        use memory::Pressure::Critical;
        let (worker, mut rx, _outbound) = held_queue();
        queue_image(&worker, Critical).unwrap();
        let asked = AskedAt {
            layout: 9,
            pauses: 1,
        };
        worker.serve_pull(3, asked, true).unwrap();
        let path = worker.write_received_file_path(3, "saved-path".into(), PathCopy::new(7, None));
        let drain = async {
            assert_eq!(queue_image(&worker, Critical), Err(QueueError::Full));
            worker
                .receive(3, asked, false, ClipboardPayload::Text("new".into()))
                .unwrap();
            let ClipJob::Receive { payload, .. } = rx.try_recv().unwrap() else {
                panic!("expected the first image");
            };
            assert!(matches!(&payload.0, ClipboardPayload::Image(_)));
            assert!(matches!(
                rx.try_recv(),
                Ok(ClipJob::ServePull { asked: mark, .. }) if mark == asked
            ));
            let ClipJob::WriteInternalText {
                text,
                reply,
                commit,
                ..
            } = rx.try_recv().unwrap()
            else {
                panic!("expected the saved path");
            };
            assert_eq!(text.as_str(), "saved-path");
            reply.send(true).unwrap();
            drop(commit);
            let ClipJob::Receive {
                payload,
                mut commit,
                ..
            } = rx.try_recv().unwrap()
            else {
                panic!("expected the newer text");
            };
            assert!(matches!(&payload.0, ClipboardPayload::Text(t) if t == "new"));
            commit.written();
        };
        let (copied, ()) = tokio::join!(biased; path, drain);
        assert!(copied);
        assert!(worker.commits().is_idle());
        assert!(!worker.commits().would_paste_old(clipboard_sequence));
    }

    #[test]
    fn stalled_poll_coalesces_and_explicit_requests_report_full_and_closed() {
        let (worker, mut rx, _receiver) = held_queue();
        let receive = || {
            let text = ClipboardPayload::Text("plain".into());
            worker.receive(1, AskedAt::default(), false, text)
        };
        let pull = || worker.serve_pull(1, AskedAt::default(), false);
        for _ in 0..32 {
            worker.poll(false).unwrap();
        }
        receive().unwrap();
        pull().unwrap();
        assert_eq!(rx.len(), 3);
        assert!(matches!(rx.try_recv(), Ok(ClipJob::Poll { .. })));
        assert!(matches!(rx.try_recv(), Ok(ClipJob::Receive { .. })));
        assert!(matches!(rx.try_recv(), Ok(ClipJob::ServePull { .. })));
        assert!(rx.is_empty());
        for _ in 0..8 {
            pull().unwrap();
        }
        assert_eq!(receive(), Err(QueueError::Full));
        assert_eq!(pull(), Err(QueueError::Full));
        assert_eq!(worker.poll(false), Err(QueueError::Full));
        assert_eq!(worker.counters.queue_full.load(Ordering::Relaxed), 3);
        // The dequeued and refused payloads no longer hold back any key press.
        assert!(worker.commits().is_idle());
        drop(rx.try_recv().unwrap());
        worker.poll(false).unwrap();
        assert_eq!(rx.len(), 8);
        drop(rx);
        assert_eq!(worker.poll(false), Err(QueueError::Closed));
        assert_eq!(receive(), Err(QueueError::Closed));
        assert_eq!(pull(), Err(QueueError::Closed));
    }

    #[test]
    fn automatic_and_manual_payloads_suppress_excluded_or_unreadable_copies() {
        assert!(ordinary_payload(Ok(false), || panic!(), 7, || 7, || Ok(()))
            .unwrap()
            .0
            .is_none());
        assert!(matches!(
            ordinary_payload(
                Err(InputError::Clipboard("invalid".into())),
                || panic!(),
                7,
                || 7,
                || Ok(()),
            ),
            Err(PollError::Read)
        ));
        assert!(matches!(
            ordinary_payload(Ok(true), || Ok((None, 7)), 7, || 8, || Ok(())),
            Err(PollError::Changed)
        ));
    }

    #[test]
    fn clipboard_permission_loss_stops_a_pending_console_read() {
        let (shared, dir) = connected_clipboard();
        let epoch = shared.clipboard_watch_epoch().unwrap();
        let commits = PendingCommits::default();
        let allowed = read_guard(&commits, || shared.allows_clipboard_send(epoch));
        let read = || {
            shared.privacy.set(true);
            shared.privacy.set(false);
            Ok((Some(ClipboardPayload::Text("old grant".into())), 7))
        };
        assert!(matches!(
            ordinary_payload(Ok(true), read, 7, || 7, &allowed),
            Err(PollError::Stopped)
        ));
        assert!(matches!(
            ordinary_payload(Ok(true), || panic!(), 7, || 7, allowed),
            Err(PollError::Stopped)
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn clipboard_write_preempts_a_slow_user_read_and_never_echoes_back() {
        let (shared, dir) = connected_clipboard();
        let (worker, mut jobs) = HeldJobs::worker(&shared);
        let epoch = shared.clipboard_watch_epoch().unwrap();
        let allowed = read_guard(worker.commits(), || shared.allows_clipboard_send(epoch));
        let read = || {
            worker
                .receive(
                    epoch,
                    shared.refusals.asked_now(),
                    false,
                    ClipboardPayload::Text("incoming".to_owned()),
                )
                .unwrap();
            Ok((Some(ClipboardPayload::Text("old".to_owned())), 7))
        };
        assert!(matches!(
            ordinary_payload(Ok(true), read, 7, || 7, &allowed),
            Err(PollError::Preempted)
        ));
        let ClipJob::Receive { mut commit, .. } = jobs.0.try_recv().unwrap() else {
            panic!("expected the pending paste");
        };
        commit.written();
        drop(commit);
        assert_eq!(allowed(), Err(PollError::Preempted));
        assert!(worker.commits().is_idle());
        let now = Instant::now();
        let mut outbox = worker.latest.outbox();
        outbox.echo.record_received(Some(8), [1; 32], now);
        outbox.echo.record_internal(Some(9), [2; 32], now);
        drop(outbox);
        assert!(worker.latest.already_published(8, now));
        assert!(!worker.latest.already_published(8, now + ECHO_TTL));
        assert!(worker.latest.already_published(9, now + ECHO_TTL));
        assert!(!worker.latest.already_published(10, now));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_cancelled_path_write_does_not_lose_the_copy_it_interrupted() {
        let commits = PendingCommits::default();
        let mut state = PollState::default();
        assert!(!state.observe(1, 6));
        let mut reads = 0;
        for _ in 0..3 {
            let allowed = read_guard(&commits, || true);
            let result = state.run(
                1,
                || Some(7),
                |seq| {
                    reads += 1;
                    let read = || {
                        if reads == 1 {
                            let cancelled_path = commits.begin_local();
                            assert_eq!(allowed(), Err(PollError::Preempted));
                            drop(cancelled_path);
                            return Err(InputError::Clipboard("cancelled".into()));
                        }
                        Ok((Some(ClipboardPayload::Text("fresh".into())), seq))
                    };
                    let (item, rendered) = ordinary_payload(Ok(true), read, seq, || seq, &allowed)?;
                    assert!(
                        matches!(item.unwrap().0, ClipboardPayload::Text(ref t) if t == "fresh")
                    );
                    Ok(rendered)
                },
                |_| panic!("a paste is waiting; do not sleep on the clipboard thread"),
                &Counters::default(),
            );
            if reads == 1 {
                assert_eq!(result, Err(PollError::Preempted));
                assert_eq!(
                    pull_answer(result.map(|_| true)),
                    Some(clipboard_answer::BUSY)
                );
            } else {
                result.unwrap();
            }
        }
        assert_eq!(reads, 2);
    }

    #[test]
    fn first_rendered_png_survives_its_own_number_change_but_not_a_new_copy() {
        let read = || {
            Ok((
                Some(ClipboardPayload::Image(
                    tailnet_desk_input::ClipboardImageData {
                        width: 1,
                        height: 1,
                        png_bytes: b"\x89PNG\r\n\x1a\n".to_vec(),
                    },
                )),
                11,
            ))
        };
        let (item, seq) = ordinary_payload(Ok(true), read, 10, || 11, || Ok(())).unwrap();
        assert_eq!(seq, 11);
        assert_eq!(encode_payload(&mut item.unwrap(), true).unwrap().len(), 1);
        assert!(matches!(
            ordinary_payload(Ok(true), read, 10, || 12, || Ok(())),
            Err(PollError::Changed)
        ));
    }

    #[test]
    fn ordinary_read_retries_busy_probe_or_payload_and_sends_once() {
        for probe_busy in [false, true] {
            let counters = Counters::default();
            let mut state = PollState::default();
            assert!(!state.observe(1, 6));
            let mut attempts = 0;
            let mut sent = Vec::new();
            for _ in 0..2 {
                state
                    .run(
                        1,
                        || Some(7),
                        |seq| {
                            attempts += 1;
                            let probe = if probe_busy && attempts == 1 {
                                Err(InputError::ClipboardBusy)
                            } else {
                                Ok(true)
                            };
                            if let (Some(mut data), _) = ordinary_payload(
                                probe,
                                || {
                                    if attempts == 1 {
                                        Err(InputError::ClipboardBusy)
                                    } else {
                                        Ok((Some(ClipboardPayload::Text("plain".into())), seq))
                                    }
                                },
                                seq,
                                || 7,
                                || Ok(()),
                            )? {
                                sent.extend(encode_payload(&mut data, false).unwrap());
                            }
                            Ok(seq)
                        },
                        |delay| assert_eq!(delay, RETRY_INTERVAL),
                        &counters,
                    )
                    .unwrap();
            }
            assert_eq!(attempts, 2);
            assert_eq!(sent.len(), 1);
            assert_eq!(state.processed_seq, Some(7));
            assert_eq!(counters.busy.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn a_manual_request_always_gets_an_answer() {
        let mut waits = 0;
        let mut results = vec![Ok(true), Err(PollError::Changed), Err(PollError::Busy)];
        let sent = serve(|| results.pop().unwrap(), |_| waits += 1);
        assert_eq!((pull_answer(sent), waits), (None, 2));
        let busy = serve(|| Err(PollError::Busy), |_| ());
        assert_eq!(pull_answer(busy), Some(clipboard_answer::BUSY));
        assert_eq!(pull_answer(Ok(false)), Some(clipboard_answer::NOTHING));
        assert_eq!(
            pull_answer(Err(PollError::Read)),
            Some(clipboard_answer::BUSY)
        );
        let stopped = serve(|| Err(PollError::Stopped), |_| panic!());
        assert_eq!(pull_answer(stopped), Some(clipboard_answer::REFUSED));
    }

    fn connected_clipboard() -> (SessionShared, std::path::PathBuf) {
        let (shared, dir) = super::super::session::clipboard_fixture();
        shared.apply_transition(
            1,
            DesktopKind::Default,
            false,
            false,
            true,
            Default::default(),
        );
        shared.ack_epoch_with(1, DesktopKind::Default, false, || 1);
        (shared, dir)
    }

    fn two_frames(shared: &SessionShared, is_auto: bool) -> OutboundClipBatch {
        OutboundClipBatch {
            clip_epoch: shared.clipboard_watch_epoch().unwrap(),
            display_epoch: shared.display_epoch(),
            is_auto,
            frames: vec![Zeroizing::new(vec![1]), Zeroizing::new(vec![2])],
            next: 0,
            record: None,
            reply: (!is_auto).then(|| PullReply {
                refusals: shared.refusals.clone(),
                asked: shared.refusals.asked_now(),
                written: false,
            }),
        }
    }

    #[test]
    fn publication_withdraws_waiting_queued_and_split_automatic_copies() {
        let (shared, dir) = connected_clipboard();
        for (source, sequence, success) in [
            (Publication::Viewer, Some(7), true),
            (Publication::Internal, Some(7), true),
            (Publication::Viewer, None, true),
            (Publication::Viewer, Some(7), false),
        ] {
            let latest = Arc::<LatestClipboard>::default();
            let queued = [2; 32];
            let incoming = [4; 32];
            latest.replace(two_frames(&shared, true), [1; 32]);
            let mut split = latest.take_pending().unwrap();
            assert!(split.next_on_desktop(&shared, true).is_some());
            split.frame_written();
            latest.replace(two_frames(&shared, true), queued);
            let mut waiting = latest.take_pending().unwrap();
            latest.replace(two_frames(&shared, true), [3; 32]);

            assert!(split.can_advance(&shared));
            latest.begin_write();
            assert!(!split.can_advance(&shared));
            assert!(split.next_on_desktop(&shared, true).is_none());
            assert!(split.has_more());
            let written = ClipboardWrite {
                sequence,
                result: if success {
                    Ok(true)
                } else {
                    Err(InputError::Clipboard("second format failed".into()))
                },
            };
            assert_eq!(
                latest.finish_write(&shared, source, incoming, written),
                success
            );
            assert!(latest.take_pending().is_none());
            for stale in [&mut split, &mut waiting] {
                assert!(stale.next_on_desktop(&shared, true).is_none());
                assert!(!stale.has_more());
            }
            let suppressed = || {
                latest
                    .outbox()
                    .echo
                    .should_suppress_auto(8, queued, Instant::now())
            };
            assert!(!suppressed());
            assert!(latest
                .outbox()
                .echo
                .should_suppress_pull(7, incoming, Instant::now()));

            // Recopy before the writer drops the old record for this same digest.
            latest.replace(two_frames(&shared, true), queued);
            let mut fresh = latest.take_pending().unwrap();
            drop(waiting);
            assert!(suppressed());
            assert!(fresh.next_on_desktop(&shared, true).is_some());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_failed_publication_resumes_the_automatic_copy_without_another_poll() {
        let (shared, dir) = connected_clipboard();
        let latest = Arc::<LatestClipboard>::default();
        let (tx, mut rx) = mpsc::channel(1);
        latest.replace(two_frames(&shared, true), [1; 32]);
        let incoming = [2; 32];
        let finish = |result| {
            latest.finish_write(
                &shared,
                Publication::Viewer,
                incoming,
                ClipboardWrite {
                    sequence: None,
                    result,
                },
            )
        };
        assert!(!finish(Ok(false)));
        latest.begin_write();
        tokio::select! {
            biased;
            _ = latest.forward(&tx) => panic!("writer stopped"),
            _ = async {
                // The forwarder has consumed the notification, but not the copy.
                assert!(rx.is_empty());
                assert!(!finish(Err(InputError::Clipboard("not emptied".into()))));
                tokio::task::yield_now().await;
                let mut batch = rx.try_recv().unwrap();
                assert!(batch.next_on_desktop(&shared, true).is_some());
                batch.frame_written();
                latest.begin_write();
                assert!(!batch.can_advance(&shared));
                assert!(!finish(Err(InputError::ClipboardBusy)));
                assert!(batch.can_advance(&shared));
                assert_eq!(batch.next_on_desktop(&shared, true), Some(&[2][..]));
                batch.frame_written();
            } => ()
        }
        assert!(!latest
            .outbox()
            .echo
            .should_suppress_pull(7, incoming, Instant::now()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn publication_does_not_withdraw_an_explicit_pull() {
        let (shared, dir) = connected_clipboard();
        let latest = Arc::<LatestClipboard>::default();
        let mut pull = two_frames(&shared, false);
        pull.record = Some(latest.outbox().record(&latest, [1; 32], false));
        assert!(pull.next_on_desktop(&shared, true).is_some());
        pull.frame_written();
        latest.begin_write();
        assert!(pull.can_advance(&shared));
        assert!(latest.finish_write(
            &shared,
            Publication::Internal,
            [2; 32],
            ClipboardWrite {
                sequence: Some(7),
                result: Ok(true),
            },
        ));
        assert_eq!(pull.next_on_desktop(&shared, true), Some(&[2][..]));
        pull.frame_written();
        drop(pull);
        assert_eq!(shared.refusals.take(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn content_that_was_asked_for_and_then_dropped_is_refused_once() {
        let (shared, dir) = connected_clipboard();
        let refusals = &shared.refusals;
        let content = || two_frames(&shared, false);
        let refused = Some(clipboard_answer::message(clipboard_answer::REFUSED));

        // All of it got through, so there is nothing to add.
        let mut sent = content();
        while sent.next_on_desktop(&shared, true).is_some() {
            sent.frame_written();
        }
        drop(sent);
        assert_eq!(refusals.take(), None);

        // The PC was locked, before or between its frames.
        for frames in [0, 1] {
            let mut locked = content();
            for _ in 0..frames {
                assert!(locked.next_on_desktop(&shared, true).is_some());
                locked.frame_written();
            }
            assert!(locked.next_on_desktop(&shared, false).is_none());
            assert!(!locked.has_more());
            drop(locked);
            assert_eq!(refusals.take(), refused);
            assert_eq!(refusals.take(), None);
        }

        // The monitor layout changed, and the viewer does not know that yet.
        let mut moved = content();
        shared.apply_transition(
            2,
            DesktopKind::Default,
            false,
            false,
            true,
            Default::default(),
        );
        shared.ack_epoch(2, DesktopKind::Default, false);
        assert!(moved.next_on_desktop(&shared, true).is_none());
        drop(moved);
        assert_eq!(refusals.take(), refused);
        assert_eq!(refusals.take(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_older_waiting_item_does_not_follow_the_current_one() {
        let latest = LatestClipboard::default();
        let batch = || OutboundClipBatch {
            clip_epoch: 0,
            display_epoch: 0,
            is_auto: true,
            frames: Vec::new(),
            next: 0,
            record: None,
            reply: None,
        };
        let waiting = || latest.outbox().pending.as_ref().map(|(_, d)| *d);
        latest.replace(batch(), [2; 32]);
        latest.withdraw_older([2; 32]);
        assert_eq!(waiting(), Some([2; 32]));
        latest.withdraw_older([1; 32]);
        assert_eq!(waiting(), None);
    }

    #[test]
    fn an_item_that_was_dropped_before_it_was_written_can_be_sent_again() {
        let latest = Arc::<LatestClipboard>::default();
        let item = [1; 32];
        let blocked = |digest| {
            latest
                .outbox()
                .echo
                .should_suppress_auto(3, digest, Instant::now())
        };
        let queued = |digest, is_auto| OutboundClipBatch {
            clip_epoch: 0,
            display_epoch: 0,
            is_auto,
            frames: vec![Zeroizing::new(vec![1]), Zeroizing::new(vec![2])],
            next: 0,
            record: Some(latest.outbox().record(&latest, digest, is_auto)),
            reply: None,
        };
        for is_auto in [true, false] {
            // Not a single frame, or only the first one, got through.
            for frames in [0, 1] {
                let mut batch = queued(item, is_auto);
                assert!(blocked(item));
                for _ in 0..frames {
                    batch.next += 1;
                    batch.frame_written();
                }
                drop(batch);
                assert!(!blocked(item));
            }
            // The remaining frames were wiped after a change of permission.
            let mut batch = queued(item, is_auto);
            batch.next = 1;
            batch.frames.clear();
            drop(batch);
            assert!(!blocked(item));

            let mut batch = queued(item, is_auto);
            batch.next = 2;
            batch.frame_written();
            drop(batch);
            assert!(blocked(item));
            latest.outbox().echo.forget_sent(item);
        }
        // An older item that is dropped late does not touch the current one.
        let older = queued([2; 32], true);
        let mut newer = queued(item, true);
        newer.next = 2;
        newer.frame_written();
        drop(older);
        drop(newer);
        assert!(blocked(item) && !blocked([2; 32]));
    }

    #[test]
    fn the_same_item_syncs_again_after_the_viewer_got_something_else() {
        let mut echo = EchoSuppressor::default();
        let (a, b) = ([1; 32], [2; 32]);
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        echo.record_sent(a, true, at(0));
        assert!(echo.should_suppress_auto(2, a, at(20)));
        echo.record_received(Some(3), b, at(21));
        assert!(echo.should_suppress_auto(3, b, at(22)), "no echo");
        assert!(echo.should_suppress_auto(4, b, at(22)), "no echo");
        assert!(!echo.should_suppress_auto(5, a, at(22)));
        echo.record_sent(a, true, at(22));
        assert!(!echo.should_suppress_auto(6, b, at(23)));
        assert!(echo.should_suppress_auto(3, b, at(23)));
        // Two items copied in turn on this PC.
        echo.record_sent([3; 32], true, at(24));
        assert!(!echo.should_suppress_auto(7, a, at(25)));
        echo.record_sent(a, false, at(25));
        assert!(!echo.should_suppress_auto(8, [3; 32], at(26)));
        assert!(echo.should_suppress_auto(9, a, at(26)));
    }

    #[test]
    fn echo_suppressor_normalizes_crlf_and_expires_after_ttl() {
        let mut echo = EchoSuppressor::default();
        let now = Instant::now();
        let d_lf = clipboard_digest(&ClipboardPayload::Text("hello\nworld".into()));
        let d_crlf = clipboard_digest(&ClipboardPayload::Text("hello\r\nworld".into()));
        assert_eq!(d_lf, d_crlf);

        echo.record_received(Some(42), d_lf, now);
        assert!(echo.should_suppress_auto(42, d_crlf, now + Duration::from_secs(1)));
        assert!(echo.should_suppress_auto(43, d_crlf, now + Duration::from_secs(1)));
        assert!(echo.should_suppress_pull(42, d_crlf, now + Duration::from_secs(1)));
        // After 15s TTL expires, same text may sync again.
        assert!(!echo.should_suppress_auto(43, d_crlf, now + Duration::from_secs(16)));

        // Auto-sent remembers last_auto_sent_digest even past TTL.
        let other = clipboard_digest(&ClipboardPayload::Text("second".into()));
        echo.record_sent(other, true, now);
        assert!(echo.should_suppress_auto(50, other, now + Duration::from_secs(20)));

        // Internal host paths stay suppressed across both auto-sync and manual pull,
        // even after ECHO_TTL, as long as the clipboard sequence stays unchanged.
        let path_digest = clipboard_digest(&ClipboardPayload::Text(
            r"C:\Users\dev\Downloads\TailnetDesk\clip.mp4".into(),
        ));
        echo.record_internal(Some(77), path_digest, now);
        assert!(echo.should_suppress_auto(77, path_digest, now + Duration::from_secs(60)));
        assert!(echo.should_suppress_pull(77, path_digest, now + Duration::from_secs(60)));
        assert!(echo.should_suppress_auto(78, path_digest, now + Duration::from_secs(1)));
        assert!(echo.should_suppress_pull(78, path_digest, now + Duration::from_secs(1)));
        // Once a later remote clipboard write advances the sequence, old internal sequence clears.
        echo.record_received(Some(79), d_lf, now + Duration::from_secs(61));
        assert!(!echo.should_suppress_pull(77, other, now + Duration::from_secs(62)));
    }

    #[test]
    fn view_only_and_mid_session_downgrade_stop_auto_sync_and_pull_immediately() {
        let (shared, dir) = super::super::session::clipboard_fixture();
        assert!(shared.options().share_clipboard_to_viewer);

        let ep0 = shared.clipboard_epoch();
        let mut poll = PollState::default();
        assert_eq!(poll.active_epoch(&shared, || true), Some(ep0));

        // Queue both an auto-sync batch and a pull reply batch while control is active.
        let latest = Arc::<LatestClipboard>::default();
        let asked = AskedAt {
            layout: 0,
            pauses: 0,
        };
        let mut auto_batch = OutboundClipBatch {
            clip_epoch: ep0,
            display_epoch: 0,
            is_auto: true,
            frames: vec![Zeroizing::new(vec![1]), Zeroizing::new(vec![2])],
            next: 0,
            record: Some(latest.outbox().record(&latest, [9; 32], true)),
            reply: None,
        };
        let mut pull_batch = OutboundClipBatch {
            clip_epoch: ep0,
            display_epoch: 0,
            is_auto: false,
            frames: vec![Zeroizing::new(vec![3]), Zeroizing::new(vec![4])],
            next: 0,
            record: Some(latest.outbox().record(&latest, [8; 32], false)),
            reply: Some(PullReply {
                refusals: shared.refusals.clone(),
                asked,
                written: false,
            }),
        };
        assert!(auto_batch.next_on_desktop(&shared, true).is_some());
        assert!(pull_batch.next_on_desktop(&shared, true).is_some());

        // Mid-session downgrade to view-only revokes the epoch and drops remaining frames.
        assert!(shared.set_view_only(true));
        assert!(shared.clipboard_epoch() > ep0);
        assert_eq!(poll.active_epoch(&shared, || true), None);
        assert!(auto_batch.next_on_desktop(&shared, true).is_none());
        assert!(!auto_batch.has_more());
        assert!(pull_batch.next_on_desktop(&shared, true).is_none());
        assert!(!pull_batch.has_more());
        drop(pull_batch);
        assert_eq!(
            shared.refusals.take(),
            Some(clipboard_answer::message(clipboard_answer::REFUSED))
        );

        // Even with the new epoch, handle_send rejects both Auto and Pull immediately.
        let bridge = Win32ClipboardBridge::new();
        let (_snap_tx, snap_rx) = watch::channel(Arc::new(SessionSnapshot::initial(vec![], false)));
        let (out_tx, _out_rx) = mpsc::channel(2);
        let mut permit = Some(out_tx.try_reserve_owned().unwrap());
        let ep1 = shared.clipboard_epoch();
        assert_eq!(
            handle_send(
                &bridge,
                &latest,
                &shared,
                &snap_rx,
                Destination::Auto,
                ep1,
                0,
                true,
                1,
            ),
            Err(PollError::Stopped)
        );
        assert_eq!(
            handle_send(
                &bridge,
                &latest,
                &shared,
                &snap_rx,
                Destination::Pull(&mut permit, asked),
                ep1,
                0,
                true,
                1,
            ),
            Err(PollError::Stopped)
        );

        // A view_only_capped session is also hard-blocked even if inner.view_only were false.
        let (base, dir2) = super::super::session::clipboard_fixture();
        let capped = base.with_access_limits(false, true);
        let mut poll_capped = PollState::default();
        assert_eq!(poll_capped.active_epoch(&capped, || true), None);
        assert!(!capped.allows_clipboard_send(capped.clipboard_epoch()));
        assert!(!capped.allows_clipboard_receive(capped.clipboard_epoch()));

        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(dir2);
    }
}
