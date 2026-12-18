//! Default-desktop-only clipboard bridge for `--host-worker`.
//! Runs Win32 clipboard operations on a dedicated OS thread that stays on `winsta0\default`
//! and pauses completely on `Winlogon` (even when UAC control is enabled).
use super::session::{SessionShared, SessionSnapshot};
use crate::query_active_input_desktop;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use tailnet_desk_input::{
    attach_thread_to_default_desktop, clipboard_digest, clipboard_sequence, release_thread_desktop,
    ClipboardPayload, InputError, Win32ClipboardBridge, MAX_CLIPBOARD_UTF8_BYTES,
};
use tailnet_desk_protocol::{
    encode_clipboard_image_chunks, encode_wire_message, DesktopKind, WireMessage,
    MAX_CLIPBOARD_TEXT_WIRE_BYTES,
};
use tokio::sync::{mpsc, watch};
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
        });
    }

    fn matches(&self, sequence: Option<u32>, digest: [u8; 32], now: Instant) -> bool {
        self.0.iter().any(|item| {
            now.saturating_duration_since(item.at) < ECHO_TTL
                && (item.digest == digest || (sequence.is_some() && sequence == item.sequence))
        })
    }
}

/// Echo suppression ring buffer (recent 8 digests, 15s TTL + last auto-sent digest).
#[derive(Default)]
pub(crate) struct EchoSuppressor {
    received: DigestRing,
    sent: DigestRing,
    last_auto_sent: Option<[u8; 32]>,
}

impl EchoSuppressor {
    pub(crate) fn record_received(
        &mut self,
        sequence: Option<u32>,
        digest: [u8; 32],
        now: Instant,
    ) {
        self.received.remember(sequence, digest, now);
    }

    pub(crate) fn record_sent(&mut self, digest: [u8; 32], is_auto: bool, now: Instant) {
        self.sent.remember(None, digest, now);
        if is_auto {
            self.last_auto_sent = Some(digest);
        }
    }

    pub(crate) fn should_suppress_auto(
        &self,
        sequence: u32,
        digest: [u8; 32],
        now: Instant,
    ) -> bool {
        self.received.matches(Some(sequence), digest, now)
            || self.sent.matches(None, digest, now)
            || self.last_auto_sent == Some(digest)
    }

    pub(crate) fn should_suppress_pull(
        &self,
        sequence: u32,
        digest: [u8; 32],
        now: Instant,
    ) -> bool {
        self.received.matches(Some(sequence), digest, now)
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
}

impl OutboundClipBatch {
    pub(super) fn has_more(&self) -> bool {
        self.next < self.frames.len()
    }

    pub(super) fn can_advance(&self, shared: &SessionShared) -> bool {
        let (epoch, paused, _) = shared.clipboard_watch_state();
        !paused || epoch != Some(self.clip_epoch)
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
        if !live_default
            || epoch != Some(self.clip_epoch)
            || (!self.is_auto && self.display_epoch != display)
        {
            self.frames.clear();
            return None;
        }
        // A transition can begin after the writer evaluated its select guard.
        if paused || !self.has_more() {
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
    pending: Mutex<Option<(OutboundClipBatch, [u8; 32])>>,
    echo: Mutex<EchoSuppressor>,
    ready: tokio::sync::Notify,
}

impl LatestClipboard {
    fn replace(&self, batch: OutboundClipBatch, digest: [u8; 32]) {
        let old = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace((batch, digest));
        self.ready.notify_one();
        // Wipe the superseded batch outside the slot lock.
        drop(old);
    }

    async fn forward(&self, outbound: &mpsc::Sender<OutboundClipBatch>) {
        loop {
            self.ready.notified().await;
            // Reserve first so a slow socket cannot pin an obsolete auto copy.
            let Ok(permit) = outbound.reserve().await else {
                return;
            };
            let pending = self
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some((batch, digest)) = pending {
                permit.send(batch);
                self.echo
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .record_sent(digest, true, Instant::now());
            }
        }
    }
}

enum Destination<'a> {
    Auto(&'a LatestClipboard),
    Pull(mpsc::OwnedPermit<OutboundClipBatch>),
}

enum ClipJob {
    Receive {
        clip_epoch: u64,
        allow_images: bool,
        payload: SensitivePayload,
    },
    ServePull {
        permit: mpsc::OwnedPermit<OutboundClipBatch>,
        clip_epoch: u64,
        display_epoch: u64,
        allow_images: bool,
    },
    Poll {
        allow_images: bool,
        _slot: tokio::sync::OwnedSemaphorePermit,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum QueueError {
    Full,
    Closed,
}

#[derive(Default)]
struct Counters {
    queue_full: AtomicU64,
    desktop_unavailable: AtomicU64,
    busy: AtomicU64,
    changed: AtomicU64,
    read_failed: AtomicU64,
}

const RETRY_INTERVAL: Duration = Duration::from_millis(150);
const MAX_RETRIES: usize = 4;

#[derive(Default)]
struct PollState {
    epoch: Option<u64>,
    observed_seq: Option<u32>,
    processed_seq: Option<u32>,
    skipped_seq: Option<u32>,
}

#[derive(Debug, PartialEq, Eq)]
enum PollError {
    Busy,
    Changed,
    Read,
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
    fn active_epoch(&mut self, shared: &SessionShared) -> Option<u64> {
        let (epoch, paused, _) = shared.clipboard_watch_state();
        if epoch.is_none() || epoch != self.epoch {
            *self = Self::default();
        }
        epoch.filter(|_| !paused)
    }

    // A baseline, an exhausted read, and a successful read are distinct.
    fn observe(&mut self, epoch: u64, seq: u32) -> bool {
        if self.epoch != Some(epoch) {
            *self = Self {
                epoch: Some(epoch),
                observed_seq: Some(seq),
                skipped_seq: Some(seq),
                ..Self::default()
            };
            return false;
        }
        if self.observed_seq != Some(seq) {
            self.observed_seq = Some(seq);
            self.skipped_seq = None;
        }
        self.processed_seq != Some(seq) && self.skipped_seq != Some(seq)
    }

    fn run(
        &mut self,
        epoch: u64,
        mut sample: impl FnMut() -> Option<u32>,
        mut process: impl FnMut(u32) -> Result<(), PollError>,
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
                Ok(()) => {
                    self.processed_seq = Some(seq);
                    return Ok(());
                }
                Err(PollError::Stopped) => return Err(PollError::Stopped),
                Err(error) => {
                    let counter = match error {
                        PollError::Busy => &counters.busy,
                        PollError::Changed => &counters.changed,
                        _ => &counters.read_failed,
                    };
                    counter.fetch_add(1, Ordering::Relaxed);
                    if attempt == MAX_RETRIES
                        || !matches!(error, PollError::Busy | PollError::Changed)
                    {
                        self.skipped_seq = Some(seq);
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
        while let Some(job) = rx.blocking_recv() {
            if !self.bind() {
                if !on_default_desktop(&self.snapshot) {
                    state = PollState::default();
                }
                continue;
            }
            match job {
                ClipJob::Receive {
                    clip_epoch,
                    allow_images,
                    payload,
                } => {
                    handle_receive(
                        &self.bridge,
                        &self.latest.echo,
                        &self.shared,
                        &self.snapshot,
                        clip_epoch,
                        allow_images,
                        payload,
                    );
                }
                ClipJob::ServePull {
                    permit,
                    clip_epoch,
                    display_epoch,
                    allow_images,
                } => {
                    let _ = handle_send(
                        &self.bridge,
                        &self.latest.echo,
                        &self.shared,
                        &self.snapshot,
                        Destination::Pull(permit),
                        clip_epoch,
                        display_epoch,
                        allow_images,
                        clipboard_sequence(),
                    );
                }
                ClipJob::Poll { allow_images, .. } => {
                    // The next observed permission epoch resets the baseline. A layout
                    // pause alone must leave the last observation and retries intact.
                    let Some(epoch) = state.active_epoch(&self.shared) else {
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

    fn process(&self, epoch: u64, seq: u32, allow_images: bool) -> Result<(), PollError> {
        if self.shared.clipboard_watch_epoch() != Some(epoch) {
            return Err(PollError::Stopped);
        }
        let display_epoch = self.snapshot.borrow().epoch;
        handle_send(
            &self.bridge,
            &self.latest.echo,
            &self.shared,
            &self.snapshot,
            Destination::Auto(&self.latest),
            epoch,
            display_epoch,
            allow_images,
            seq,
        )
    }
}

pub(super) struct ClipboardWorker {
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
            privacy: shared.privacy.clone(),
            tx,
            latest,
            outbound,
            counters,
            poll_slot: Arc::new(tokio::sync::Semaphore::new(1)),
        })
    }

    fn enqueue(&self, job: ClipJob) -> Result<(), QueueError> {
        self.tx.try_send(job).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => {
                self.counters.queue_full.fetch_add(1, Ordering::Relaxed);
                QueueError::Full
            }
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
        allow_images: bool,
        payload: ClipboardPayload,
    ) -> Result<(), QueueError> {
        if self.privacy.paused() {
            return Ok(());
        }
        self.enqueue(ClipJob::Receive {
            clip_epoch,
            allow_images,
            payload: SensitivePayload(payload),
        })
    }

    pub(super) fn serve_pull(
        &self,
        clip_epoch: u64,
        display_epoch: u64,
        allow_images: bool,
    ) -> Result<(), QueueError> {
        if self.privacy.paused() {
            return Ok(());
        }
        // Explicit pulls are never overwritten. Report pressure at admission.
        let permit = self
            .outbound
            .clone()
            .try_reserve_owned()
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => {
                    self.counters.queue_full.fetch_add(1, Ordering::Relaxed);
                    QueueError::Full
                }
                mpsc::error::TrySendError::Closed(_) => QueueError::Closed,
            })?;
        self.enqueue(ClipJob::ServePull {
            permit,
            clip_epoch,
            display_epoch,
            allow_images,
        })
    }
}

fn on_default_desktop(snapshot: &watch::Receiver<Arc<SessionSnapshot>>) -> bool {
    snapshot.borrow().desktop == DesktopKind::Default
        && query_active_input_desktop().ok() == Some(DesktopKind::Default)
}

fn handle_receive(
    bridge: &Win32ClipboardBridge,
    echo: &Mutex<EchoSuppressor>,
    shared: &SessionShared,
    snapshot: &watch::Receiver<Arc<SessionSnapshot>>,
    clip_epoch: u64,
    allow_images: bool,
    payload: SensitivePayload,
) {
    if !on_default_desktop(snapshot) || !shared.allows_clipboard_receive(clip_epoch) {
        return;
    }
    let digest = clipboard_digest(&payload.0);
    let before = clipboard_sequence();
    let mut committed = false;
    let allow = || {
        if on_default_desktop(snapshot) && shared.allows_clipboard_receive(clip_epoch) {
            echo.lock()
                .unwrap_or_else(|e| e.into_inner())
                .record_received(None, digest, Instant::now());
            committed = true;
            true
        } else {
            false
        }
    };
    let result = match &payload.0 {
        ClipboardPayload::Text(text) => bridge.write_text_if(text, allow),
        ClipboardPayload::Image(img) if allow_images => {
            if img.png_bytes.get(16..20) != Some(&img.width.to_be_bytes())
                || img.png_bytes.get(20..24) != Some(&img.height.to_be_bytes())
            {
                return;
            }
            bridge
                .write_image_if(&img.png_bytes, allow)
                .map(|dims| dims.is_some())
        }
        ClipboardPayload::Image(_) => return,
    };
    if !committed {
        return;
    }
    let after = clipboard_sequence();
    if result.is_ok() || after != before {
        echo.lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_received(Some(after), digest, Instant::now());
    }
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

// Auto sync and manual requests both suppress secondary formats on file copies.
// The input bridge also checks CF_HDROP while holding the same open as the payload.
fn ordinary_payload<T>(
    drop: Result<Option<T>, InputError>,
    read: impl FnOnce() -> Result<Option<ClipboardPayload>, InputError>,
    expected: u32,
    current: impl FnOnce() -> u32,
) -> Result<Option<SensitivePayload>, PollError> {
    let result = match drop {
        Ok(None) => read().map(|data| data.map(SensitivePayload)),
        Ok(Some(_)) => Ok(None),
        Err(error) => Err(error),
    };
    if current() != expected {
        return Err(PollError::Changed);
    }
    result.map_err(read_error)
}

#[allow(clippy::too_many_arguments)]
fn handle_send(
    bridge: &Win32ClipboardBridge,
    echo: &Mutex<EchoSuppressor>,
    shared: &SessionShared,
    snapshot: &watch::Receiver<Arc<SessionSnapshot>>,
    destination: Destination<'_>,
    clip_epoch: u64,
    display_epoch: u64,
    allow_images: bool,
    sequence: u32,
) -> Result<(), PollError> {
    let is_auto = matches!(destination, Destination::Auto(_));
    if !on_default_desktop(snapshot) || (!is_auto && snapshot.borrow().epoch != display_epoch) {
        return Err(PollError::Stopped);
    }
    if !shared.allows_clipboard_send(clip_epoch) {
        return Err(PollError::Stopped);
    }
    if sequence == 0 || sequence != clipboard_sequence() {
        return Err(PollError::Changed);
    }
    let mut payload = {
        let Some(data) = ordinary_payload(
            bridge.read_file_drop(),
            || bridge.read_clipboard(),
            sequence,
            clipboard_sequence,
        )?
        else {
            return Ok(());
        };
        data
    };
    let digest = clipboard_digest(&payload.0);
    let now = Instant::now();
    {
        let guard = echo.lock().unwrap_or_else(|e| e.into_inner());
        let suppressed = if is_auto {
            guard.should_suppress_auto(sequence, digest, now)
        } else {
            guard.should_suppress_pull(sequence, digest, now)
        };
        if suppressed {
            return Ok(());
        }
    }
    let Some(frames) = encode_payload(&mut payload, allow_images) else {
        return Ok(());
    };
    if sequence != clipboard_sequence() {
        return Err(PollError::Changed);
    }
    if !on_default_desktop(snapshot) || !shared.allows_clipboard_send(clip_epoch) {
        return Err(PollError::Stopped);
    }
    if frames
        .iter()
        .any(|wire| wire.len() > MAX_CLIPBOARD_TEXT_WIRE_BYTES)
    {
        return Err(PollError::Stopped);
    }
    let batch = OutboundClipBatch {
        clip_epoch,
        display_epoch,
        is_auto,
        frames,
        next: 0,
    };
    match destination {
        Destination::Auto(slot) => slot.replace(batch, digest),
        Destination::Pull(permit) => {
            permit.send(batch);
            echo.lock().unwrap_or_else(|e| e.into_inner()).record_sent(
                digest,
                false,
                Instant::now(),
            );
        }
    }
    Ok(())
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
        if worker.poll(allow_images) == Err(QueueError::Closed) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_image_restarts_after_layout_ack_but_never_after_authority_change() {
        use super::super::session::clipboard_fixture;
        use tailnet_desk_protocol::{ClipboardImageAssembler, CLIPBOARD_IMAGE_CHUNK_BYTES};
        let (shared, dir) = clipboard_fixture();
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
    fn layout_ack_preserves_clipboard_sequence_but_not_revoked_data() {
        use super::super::session::clipboard_fixture;
        let (shared, dir) = clipboard_fixture();
        let boundary = |epoch, desktop| {
            shared.apply_transition(epoch, desktop, true, false, true, Default::default());
        };
        let mut state = PollState::default();
        boundary(1, DesktopKind::Default);
        assert_eq!(state.active_epoch(&shared), None);
        shared.ack_epoch(1, DesktopKind::Default, true);
        let first = state.active_epoch(&shared).unwrap();
        assert!(!state.observe(first, 10));
        // Copy 11 arrives after the last tick but before the layout update.
        boundary(2, DesktopKind::Default);
        assert_eq!(state.active_epoch(&shared), None);
        shared.ack_epoch(1, DesktopKind::Default, true);
        assert!(shared.is_held());
        shared.ack_epoch(2, DesktopKind::Default, true);
        assert_eq!(state.active_epoch(&shared), Some(first));
        assert!(state.observe(first, 11));
        state.processed_seq = Some(11);
        boundary(3, DesktopKind::Default);
        assert_eq!(state.active_epoch(&shared), None);
        shared.ack_epoch(3, DesktopKind::Default, true);
        assert_eq!(state.active_epoch(&shared), Some(first));
        assert!(!state.observe(first, 11));
        boundary(5, DesktopKind::Winlogon);
        shared.ack_epoch(5, DesktopKind::Winlogon, true);
        boundary(6, DesktopKind::Default);
        shared.ack_epoch(6, DesktopKind::Default, true);
        let next = state.active_epoch(&shared).unwrap();
        assert_ne!(first, next);
        assert!(!state.observe(next, 12));
        shared.set_view_only(true);
        shared.set_view_only(false);
        let restored = state.active_epoch(&shared).unwrap();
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
                            Ok(())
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
        let slot = LatestClipboard::default();
        let (tx, mut rx) = mpsc::channel(1);
        let batch = |epoch| OutboundClipBatch {
            clip_epoch: epoch,
            display_epoch: 1,
            is_auto: true,
            frames: vec![],
            next: 0,
        };
        tx.try_send(batch(0)).unwrap();
        slot.replace(batch(1), [1; 32]);
        tokio::select! {
            _=slot.forward(&tx)=>panic!(),
            _=async {
                tokio::task::yield_now().await;
                slot.replace(batch(2), [2;32]);
                assert!(!slot.echo.lock().unwrap().should_suppress_auto(3,[1;32],Instant::now()));
                slot.replace(batch(3), [1;32]);
                assert_eq!(rx.recv().await.unwrap().clip_epoch,0);
                assert_eq!(rx.recv().await.unwrap().clip_epoch,3);
                assert!(slot.echo.lock().unwrap().should_suppress_auto(3,[1;32],Instant::now()));
                assert!(!slot.echo.lock().unwrap().should_suppress_auto(3,[2;32],Instant::now()));
                assert!(rx.is_empty());
            }=>()
        }
    }

    #[test]
    fn stalled_poll_coalesces_and_explicit_requests_report_full_and_closed() {
        let (tx, mut rx) = mpsc::channel(8);
        let (outbound, _receiver) = mpsc::channel(8);
        let worker = ClipboardWorker {
            privacy: Arc::default(),
            tx,
            outbound,
            latest: Arc::default(),
            counters: Arc::default(),
            poll_slot: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        let receive = || worker.receive(1, false, ClipboardPayload::Text("plain".into()));
        for _ in 0..32 {
            worker.poll(false).unwrap();
        }
        receive().unwrap();
        worker.serve_pull(1, 3, false).unwrap();
        assert_eq!(rx.len(), 3);
        assert!(matches!(rx.try_recv(), Ok(ClipJob::Poll { .. })));
        assert!(matches!(rx.try_recv(), Ok(ClipJob::Receive { .. })));
        assert!(matches!(rx.try_recv(), Ok(ClipJob::ServePull { .. })));
        assert!(rx.is_empty());
        for _ in 0..8 {
            worker.serve_pull(1, 3, false).unwrap();
        }
        assert_eq!(receive(), Err(QueueError::Full));
        assert_eq!(worker.serve_pull(1, 3, false), Err(QueueError::Full));
        assert_eq!(worker.poll(false), Err(QueueError::Full));
        assert_eq!(worker.counters.queue_full.load(Ordering::Relaxed), 3);
        drop(rx.try_recv().unwrap());
        worker.poll(false).unwrap();
        assert_eq!(rx.len(), 8);
        drop(rx);
        assert_eq!(worker.poll(false), Err(QueueError::Closed));
        assert_eq!(receive(), Err(QueueError::Closed));
        assert_eq!(worker.serve_pull(1, 3, false), Err(QueueError::Closed));
    }

    #[test]
    fn automatic_and_manual_payloads_suppress_file_drops_and_parse_failures() {
        for drop in [Some(vec!["item.txt"]), Some(vec![])] {
            assert!(ordinary_payload(Ok(drop), || panic!(), 7, || 7)
                .unwrap()
                .is_none());
        }
        assert!(matches!(
            ordinary_payload::<()>(
                Err(InputError::Clipboard("invalid".into())),
                || panic!(),
                7,
                || 7
            ),
            Err(PollError::Read)
        ));
        assert!(matches!(
            ordinary_payload::<()>(Ok(None), || Ok(None), 7, || 8),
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
                                Ok(None::<()>)
                            };
                            if let Some(mut data) = ordinary_payload(
                                probe,
                                || {
                                    if attempts == 1 {
                                        Err(InputError::ClipboardBusy)
                                    } else {
                                        Ok(Some(ClipboardPayload::Text("plain".into())))
                                    }
                                },
                                seq,
                                || 7,
                            )? {
                                sent.extend(encode_payload(&mut data, false).unwrap());
                            }
                            Ok(())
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
    }
}
