//! Dedicated capture thread and adaptive video/control wire writer for `--host-worker`.
use super::{
    clipboard::OutboundClipBatch,
    codec::{CodecControl, FAILED_H264, FAILED_HEVC, HOST_GPU_POLICY},
    display::PrivacyGate,
    refusals::AskedAt,
    session::{
        is_desktop_controllable, now_unix, write_wire_message, SessionShared, SessionSnapshot,
    },
};
use crate::picture_log::{PictureLog, SentPicture, Why};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};
use tailnet_desk_capture::{
    memory::{allocation_failed, pressure, Pressure},
    pipeline::{self, FrameSample, PipelineStats, StreamQuality},
    AdapterLuid, AdaptiveEncoder, CaptureError, CaptureSource, CrashCircuitBreaker, EncodedOutput,
    EncoderTier, GpuCapturedFrame, GpuDevice, GpuLadderEncoder, HevcSessionBudget,
    MultiMonitorCaptureManager, OutputCodec, PictureClock, PictureSource, RawFrame,
    SharedHevcSessionBudget, VideoEncoder,
};
use tailnet_desk_protocol::recovery::{FRAME_TIMEOUT, PICTURE_STALLED};
use tailnet_desk_protocol::{
    encode_video_frame, encode_wire_message, split_encoded_frame_chunks,
    split_encoded_frame_chunks_tagged, validate_codec_transition, validate_video_codec_negotiated,
    ControlCommand, DesktopKind, DisplayAvailability, EncodedFrame, ErrorCode, MonitorChangeCause,
    MonitorInfo, ProtocolError, QualityProfile, RemoteCursorShape, VideoCodec, WireMessage,
    FRAME_HEADER_LEN, MAX_ACTIVE_MONITORS, MAX_FRAME_PAYLOAD_BYTES,
};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::{mpsc, watch, Notify},
    time::timeout,
};

fn combined_video_epoch(snapshot_epoch: u64, media_epoch: u32) -> u64 {
    ((snapshot_epoch & 0xFFFF_FFFF) << 32) | u64::from(media_epoch)
}

fn output_to_encoded_frame(
    output: EncodedOutput,
    sequence: u64,
    monitor_id: u32,
    timestamp_ms: u64,
) -> EncodedFrame {
    match output {
        EncodedOutput::Bitstream(bs) => {
            let codec = match bs.codec {
                OutputCodec::Hevc => VideoCodec::HevcAnnexB,
                OutputCodec::H264 => VideoCodec::H264AnnexB,
            };
            EncodedFrame {
                sequence,
                monitor_id,
                width: bs.visible_width,
                height: bs.visible_height,
                timestamp_ms,
                codec,
                is_keyframe: bs.is_keyframe,
                rects: Vec::new(),
                payload: bs.payload,
            }
        }
        EncodedOutput::Tiles(mut tiles) => {
            tiles.sequence = sequence;
            tiles.monitor_id = monitor_id;
            tiles.timestamp_ms = timestamp_ms;
            tiles
        }
    }
}

/// Serializes an [`EncodedFrame`] produced by [`GpuLadderEncoder`]:
/// - Fail-closed against unnegotiated `VideoCodec::HevcAnnexB`
/// - Enforces codec transitions only on `is_keyframe == true`
/// - Uses `encode_video_frame` for single packets and monitor-tagged chunking
///   when a frame exceeds the wire budget.
fn serialize_ladder_frame(
    frame: &EncodedFrame,
    hevc_negotiated: bool,
    max_wire: usize,
    tagged: bool,
    last_codec: &mut Option<VideoCodec>,
) -> Result<Vec<Vec<u8>>, ProtocolError> {
    validate_video_codec_negotiated(frame.codec, hevc_negotiated)?;
    validate_codec_transition(*last_codec, frame.codec, frame.is_keyframe)?;
    let max_single = if tagged {
        max_wire.min(16 * 1024)
    } else {
        max_wire.min(FRAME_HEADER_LEN + MAX_FRAME_PAYLOAD_BYTES)
    };
    let wire_len = FRAME_HEADER_LEN
        .saturating_add(34)
        .saturating_add(frame.rects.len().saturating_mul(24))
        .saturating_add(frame.payload.len());
    let packets = if wire_len <= max_single {
        vec![encode_video_frame(frame, hevc_negotiated)?]
    } else if tagged {
        split_encoded_frame_chunks_tagged(frame, max_wire)?
    } else {
        split_encoded_frame_chunks(frame, max_wire)?
    };
    *last_codec = Some(frame.codec);
    Ok(packets)
}

/// A command for the capture thread, which may get to it much later.
pub(super) struct CaptureCommand {
    pub(super) command: ControlCommand,
    pub(super) asked: AskedAt,
}

pub(super) struct Boundary {
    pub(super) epoch: u64,
    /// The request this answers, if any.
    pub(super) asked: Option<AskedAt>,
    pub(super) ids: Vec<u32>,
    pub(super) cause: MonitorChangeCause,
    pub(super) code: Option<ErrorCode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CursorStateNotice {
    pub(super) epoch: u64,
    pub(super) monitor_id: u32,
    pub(super) baked_in_video: bool,
    pub(super) shape: RemoteCursorShape,
}

#[derive(Clone)]
pub(super) struct VideoBridge {
    pub(super) privacy: Arc<PrivacyGate>,
    pub(super) scope_held: Arc<AtomicBool>,
    pub(super) snapshot: watch::Sender<Arc<SessionSnapshot>>,
    pub(super) layouts: watch::Sender<Vec<MonitorInfo>>,
}

/// The monitors whose picture stands still for the viewer because they cannot be captured.
/// Nobody sees what input would do there.
#[derive(Clone, Default)]
pub(super) struct Unseen(Arc<watch::Sender<Screens>>);

#[derive(Default)]
pub(super) struct Screens {
    hidden: HashSet<u32>,
    /// One attempt failed, and no picture of it was sent since. That alone is common.
    failed_once: HashSet<u32>,
}

impl Unseen {
    pub(super) fn subscribe(&self) -> watch::Receiver<Screens> {
        self.0.subscribe()
    }

    pub(super) fn hide(&self, ids: &[u32]) {
        self.0.send_if_modified(|screens| {
            let known = screens.hidden.len();
            screens.hidden.extend(ids);
            screens.hidden.len() != known
        });
    }

    /// Returns whether the monitor is hidden now.
    fn failed(&self, id: u32) -> bool {
        self.0.send_if_modified(|screens| {
            !screens.failed_once.insert(id) && screens.hidden.insert(id)
        });
        self.0.borrow().hidden.contains(&id)
    }

    /// A whole picture was sent. It says nothing if it was `retired`: then it is from before
    /// the monitor was lost.
    pub(super) fn shown(&self, id: u32, retired: &AtomicBool) {
        self.0.send_if_modified(|screens| {
            if retired.load(Ordering::Acquire) {
                return false;
            }
            screens.failed_once.remove(&id);
            screens.hidden.remove(&id)
        });
    }

    /// `on`: the monitor that the viewer pointed at last, if any.
    pub(super) fn hides(&self, on: Option<u32>, active_ids: &[u32]) -> bool {
        let hidden = &self.0.borrow().hidden;
        match on.filter(|id| active_ids.contains(id)) {
            Some(id) => hidden.contains(&id),
            None => !active_ids.is_empty() && active_ids.iter().all(|id| hidden.contains(id)),
        }
    }
}

pub(super) struct CaptureTx {
    clock: PictureClock,
    pressure: Pressure,
    trim: Arc<Notify>,
    /// Shared with the reader, which lets no input through to these monitors.
    pub(super) unseen: Unseen,
    frames: mpsc::Sender<QueuedSnapshot>,
    boundaries: mpsc::Sender<Boundary>,
    cursor_states: mpsc::Sender<CursorStateNotice>,
    /// The shown cursor states have to be sent again as soon as there is room for all.
    repeat_cursor_states: bool,
}

impl CaptureTx {
    fn publish_cursor_states(
        &mut self,
        source: &impl CaptureSource,
        epoch: u64,
        active: &[u32],
        published: &mut HashMap<u32, (bool, RemoteCursorShape)>,
    ) {
        source.publish_cursor_changes(active, published, |monitor_id, baked_in_video, shape| {
            self.cursor_states
                .try_send(CursorStateNotice {
                    epoch,
                    monitor_id,
                    baked_in_video,
                    shape,
                })
                .is_ok()
        });
        if self.repeat_cursor_states {
            self.resend_cursor_states(epoch, published);
        }
    }

    /// A viewer that opens a window drops the shape that came before the window was ready.
    fn resend_cursor_states(
        &mut self,
        epoch: u64,
        published: &HashMap<u32, (bool, RemoteCursorShape)>,
    ) {
        self.repeat_cursor_states = self.cursor_states.capacity() < published.len();
        if self.repeat_cursor_states {
            return;
        }
        for (&monitor_id, &(baked_in_video, shape)) in published {
            let _ = self.cursor_states.try_send(CursorStateNotice {
                epoch,
                monitor_id,
                baked_in_video,
                shape,
            });
        }
    }
}

// The capture thread and writer can finish in either order. Drain the spare
// buffers after each side drops its last pictures, including on early returns.
struct ReleaseFrames;

impl Drop for ReleaseFrames {
    fn drop(&mut self) {
        tailnet_desk_capture::release_cached_frames();
    }
}

pub(super) struct WriterRx {
    clock: PictureClock,
    trim: Arc<Notify>,
    frames: mpsc::Receiver<QueuedSnapshot>,
    boundaries: mpsc::Receiver<Boundary>,
    cursor_states: mpsc::Receiver<CursorStateNotice>,
    _release: ReleaseFrames,
}

pub(super) fn video_channel() -> (CaptureTx, WriterRx) {
    let (frames, frame_rx) = mpsc::channel(MAX_ACTIVE_MONITORS);
    let clock = PictureClock::default();
    let (boundaries, boundary_rx) = mpsc::channel(16);
    let (cursor_states, cursor_state_rx) = mpsc::channel(16);
    let trim = Arc::new(Notify::new());
    (
        CaptureTx {
            clock: clock.clone(),
            pressure: Pressure::Normal,
            trim: trim.clone(),
            unseen: Unseen::default(),
            frames,
            boundaries,
            cursor_states,
            repeat_cursor_states: false,
        },
        WriterRx {
            clock,
            trim,
            frames: frame_rx,
            boundaries: boundary_rx,
            cursor_states: cursor_state_rx,
            _release: ReleaseFrames,
        },
    )
}

struct QueuedSnapshot {
    generation: u64,
    media_epoch: u32,
    epoch: u64,
    slot: FrameSlot,
    delivery: Arc<pipeline::FrameDelivery>,
}

enum CapturedFrame {
    Raw(RawFrame),
    Gpu {
        frame: GpuCapturedFrame,
        device: GpuDevice,
    },
}

fn coalesce_raw_dirty_rects(cur: &mut RawFrame, skipped_raw: Option<&RawFrame>) -> bool {
    match skipped_raw {
        Some(old) => {
            cur.include_skipped_damage(old);
            !cur.dirty_rects.is_empty()
        }
        // Coalescing a Raw frame over a skipped non-Raw (Gpu) frame breaks dirty-rect
        // continuity; force a full tile comparison so no cursor/desktop delta is missed.
        None => {
            cur.dirty_rects.clear();
            false
        }
    }
}

impl CapturedFrame {
    fn monitor_id(&self) -> u32 {
        match self {
            Self::Raw(raw) => raw.monitor_id,
            Self::Gpu { frame, .. } => frame.monitor_id,
        }
    }

    fn include_skipped_damage(&mut self, skipped: &Self) -> bool {
        match (self, skipped) {
            (Self::Raw(cur), Self::Raw(old)) => coalesce_raw_dirty_rects(cur, Some(old)),
            (Self::Raw(cur), Self::Gpu { .. }) => coalesce_raw_dirty_rects(cur, None),
            _ => false,
        }
    }
}

struct PendingFrame {
    idle_at: Option<Duration>,
    capture_us: u64,
    frame: CapturedFrame,
    key: bool,
    profile: QualityProfile,
    fps: u8,
    coalesced_span: u64,
    origin: Origin,
}

/// For the log only.
#[derive(Clone, Default)]
struct Origin {
    source: PictureSource,
    /// Why the picture was not read by the GPU.
    why: Why,
}

type FrameSlot = Arc<Mutex<Option<PendingFrame>>>;
type EncodedBatch = (u32, Vec<Vec<u8>>, FrameSample, SentPicture);

const READY_DEFER_TIMEOUT: Duration = Duration::from_secs(2);
const MEMORY_RECHECK: Duration = Duration::from_millis(250);
const RETRY_DELAY: Duration = Duration::from_millis(100);
const MAX_GPU_CAPTURE_FAILURES: u32 = 5;
const GPU_CAPTURE_PAUSE: Duration = Duration::from_secs(60);
/// Between two keyframes of a monitor that were only asked for.
const KEY_DISTANCE: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GpuDeviceIdentity {
    luid: AdapterLuid,
    generation: u64,
}

fn ladder_needs_replace(
    existing: Option<Option<GpuDeviceIdentity>>,
    next: Option<GpuDeviceIdentity>,
) -> bool {
    match existing {
        None => true,
        Some(existing_id) => next.is_some() && existing_id != next,
    }
}

fn is_recoverable_encode_error(err: &CaptureError) -> bool {
    matches!(
        err,
        CaptureError::AccessLost
            | CaptureError::DesktopSwitchAccessLost
            | CaptureError::DisplayModeChanged
            | CaptureError::NoActiveOutputs
            | CaptureError::MonitorNotFound(_)
            | CaptureError::UnsupportedDxgi(_)
            | CaptureError::UnsupportedFormat(_)
            | CaptureError::Backend(_)
            | CaptureError::TexturesUnavailable(_)
            | CaptureError::EncodeFailed(_)
            | CaptureError::NoHardwareEncoder { .. }
    )
}

#[derive(Default)]
struct FrameQueue {
    unchanged: bool,
    idle_at: Option<Duration>,
    generation: u64,
    media_epoch: u32,
    epoch: u64,
    pending: Vec<FrameSlot>,
    delivery: Arc<pipeline::FrameDelivery>,
}

impl Drop for FrameQueue {
    fn drop(&mut self) {
        self.delivery.retired.store(true, Ordering::Release);
        // A blocked channel can hold earlier keyframes as well as the latest picture.
        for slot in &self.pending {
            slot.lock().unwrap_or_else(|p| p.into_inner()).take();
        }
    }
}

impl FrameQueue {
    fn observe_unchanged(&mut self, now: Duration) -> bool {
        // Unencoded work is host delay, even when the desktop stands still.
        if let Some(slot) = self.pending.last() {
            if !slot.lock().is_ok_and(|frame| frame.is_none()) {
                return false;
            }
            // The single encoder takes slots in channel order.
            self.pending.clear();
        }
        // A single poll can miss a present even during continuous motion.
        let idle = self.unchanged;
        if idle {
            self.idle_at = Some(now);
        }
        self.unchanged = true;
        idle
    }

    fn can_coalesce(&self, id: u32) -> bool {
        self.pending.last().is_some_and(|slot| {
            slot.lock().is_ok_and(|current| {
                current
                    .as_ref()
                    .is_some_and(|old| !old.key && old.frame.monitor_id() == id)
            })
        })
    }

    fn push(
        &mut self,
        tx: &mpsc::Sender<QueuedSnapshot>,
        mut frame: PendingFrame,
    ) -> Result<bool, String> {
        self.unchanged = false;
        if let Some(slot) = self.pending.last() {
            let mut current = slot.lock().map_err(|_| "Frame slot unavailable")?;
            if let Some(old) = current.as_ref().filter(|old| !old.key) {
                frame.idle_at = old.idle_at;
                if frame.frame.include_skipped_damage(&old.frame) {
                    frame.coalesced_span = old.coalesced_span.saturating_add(1);
                } else {
                    frame.coalesced_span = 0;
                }
                *current = Some(frame);
                return Ok(true);
            }
        }
        // Keep the cutoff in the queue until the channel accepts this picture.
        frame.idle_at = self.idle_at;
        let slot = Arc::new(Mutex::new(Some(frame)));
        match tx.try_send(QueuedSnapshot {
            generation: self.generation,
            media_epoch: self.media_epoch,
            epoch: self.epoch,
            slot: slot.clone(),
            delivery: self.delivery.clone(),
        }) {
            Ok(()) => {
                self.idle_at = None;
                // Keep only slots still held by the channel or encoder.
                self.pending.retain(|prior| Arc::strong_count(prior) > 1);
                self.pending.push(slot);
            }
            // The encoder may take the coalescible slot during capture.
            Err(mpsc::error::TrySendError::Full(_)) => return Ok(false),
            Err(mpsc::error::TrySendError::Closed(_)) => return Err("Session ended".into()),
        }
        Ok(true)
    }
}

fn valid_selection(ids: &[u32], monitors: &[MonitorInfo]) -> bool {
    (1..=MAX_ACTIVE_MONITORS).contains(&ids.len())
        && ids
            .iter()
            .enumerate()
            .all(|(i, id)| !ids[..i].contains(id) && monitors.iter().any(|m| m.id == *id))
}

fn same_mode(old: &MonitorInfo, new: &MonitorInfo) -> bool {
    old.width == new.width && old.height == new.height
}

fn retained_ids(active: &[u32], old: &[MonitorInfo], live: &[MonitorInfo]) -> Vec<u32> {
    active
        .iter()
        .copied()
        .filter(|&id| {
            old.iter().any(|known| {
                known.id == id && live.iter().any(|m| m.id == id && same_mode(known, m))
            })
        })
        .collect()
}

/// GPU captures that failed in a row, by monitor. Such a monitor is captured with the
/// CPU for a while instead of showing nothing.
#[derive(Default)]
struct GpuCaptureFaults(HashMap<u32, (u32, Option<Instant>)>);

impl GpuCaptureFaults {
    fn paused(&self, id: u32, now: Instant) -> bool {
        let until = self.0.get(&id).and_then(|(_, until)| *until);
        until.is_some_and(|until| now < until)
    }

    /// Returns whether the monitor changes to the CPU now. After the pause the GPU gets
    /// one attempt, because the count stays until a capture succeeds.
    fn failed(&mut self, id: u32, now: Instant) -> bool {
        let (failures, until) = self.0.entry(id).or_default();
        *failures = failures.saturating_add(1);
        if *failures < MAX_GPU_CAPTURE_FAILURES {
            return false;
        }
        *until = Some(now + GPU_CAPTURE_PAUSE);
        true
    }

    /// The picture was captured, but neither the GPU nor the CPU could send it.
    fn pause(&mut self, id: u32, now: Instant) {
        let until = Some(now + GPU_CAPTURE_PAUSE);
        self.0.insert(id, (MAX_GPU_CAPTURE_FAILURES, until));
    }

    fn worked(&mut self, id: u32) {
        self.0.remove(&id);
    }
}

/// Keyframes for the viewer or an encoder. Many requests in a row are answered together, so
/// that they do not get around the frame rate. Until then the usual pictures go on.
#[derive(Default)]
struct AskedKeys {
    waiting: HashSet<u32>,
    last: HashMap<u32, Instant>,
}

impl AskedKeys {
    fn due(&mut self, active: &[u32], now: Instant) -> Vec<u32> {
        self.waiting.retain(|id| active.contains(id));
        self.last.retain(|id, _| active.contains(id));
        let due = |id: &u32| {
            let last = self.last.get(id);
            last.is_none_or(|at| now.saturating_duration_since(*at) >= KEY_DISTANCE)
        };
        self.waiting.iter().copied().filter(due).collect()
    }

    fn sent(&mut self, id: u32, now: Instant) {
        self.waiting.remove(&id);
        self.last.insert(id, now);
    }
}

struct CaptureLoop {
    source: MultiMonitorCaptureManager,
    output: CaptureTx,
    active: Vec<u32>,
    queues: HashMap<u32, FrameQueue>,
    keys: HashSet<u32>,
    asked: AskedKeys,
    retry: HashMap<u32, Instant>,
    /// Failed attempts in a row to reopen one of several monitors.
    retry_failures: HashMap<u32, u32>,
    gpu_faults: GpuCaptureFaults,
    changes: VecDeque<Instant>,
    epoch: u64,
    media_epoch: u32,
    ready: bool,
    ready_defer_since: Option<Instant>,
    layout: Vec<MonitorInfo>,
    desktop: DesktopKind,
    tagged: bool,
    allow_uac: bool,
    codec: Arc<CodecControl>,
    cursor_state_negotiated: bool,
    published_cursor: HashMap<u32, (bool, RemoteCursorShape)>,
    breaker: CrashCircuitBreaker,
}

impl CaptureLoop {
    // A throttled request can become due before the next 1 fps frame. Keys already
    // scheduled for capture must not cause immediate retries after a failed poll.
    fn next_wake(&self, next_round: Instant) -> Instant {
        self.asked
            .waiting
            .difference(&self.keys)
            .filter_map(|id| self.asked.last.get(id))
            .map(|last| *last + KEY_DISTANCE)
            .fold(next_round, Instant::min)
    }

    fn round_wait(&mut self, next_round: Instant, now: Instant) -> Duration {
        self.keys.extend(self.asked.due(&self.active, now));
        if self.output.pressure.is_low() {
            // A control wake may drain commands but cannot defeat the memory cap.
            next_round
                .saturating_duration_since(now)
                .min(MEMORY_RECHECK)
        } else if self.keys.is_empty() {
            self.next_wake(next_round).saturating_duration_since(now)
        } else {
            Duration::ZERO
        }
    }

    fn sync_cursor_states(&mut self) {
        if self.cursor_state_negotiated {
            self.output.publish_cursor_states(
                &self.source,
                self.epoch,
                &self.active,
                &mut self.published_cursor,
            );
        }
    }

    fn clear_cursor_states(&mut self) {
        if self.cursor_state_negotiated {
            self.output.publish_cursor_states(
                &self.source,
                self.epoch,
                &[],
                &mut self.published_cursor,
            );
        } else {
            self.published_cursor.clear();
        }
    }

    fn invalidate(&mut self, media_epoch: u32) {
        self.media_epoch = media_epoch;
        self.source
            .invalidate_epoch(combined_video_epoch(self.epoch, media_epoch));
        self.clear_cursor_states();
        self.ready = false;
        self.queues.clear();
        self.retry.clear();
        self.retry_failures.clear();
        self.keys.clear();
        self.keys.extend(&self.active);
    }

    /// Flushes stale queues, cached frames, and keyframes when `MediaGate`
    /// advances without tearing down healthy duplication sessions (`self.ready`).
    fn refresh_media_epoch(&mut self, media_epoch: u32) {
        self.media_epoch = media_epoch;
        self.source
            .invalidate_epoch(combined_video_epoch(self.epoch, media_epoch));
        self.clear_cursor_states();
        self.queues.clear();
        self.keys.extend(&self.active);
    }

    /// Retire unsent pictures once, not the duplication sessions or wire epoch.
    /// Return true on recovery so even a 1 fps stream resumes immediately.
    fn update_pressure(&mut self, level: Pressure) -> bool {
        let previous = std::mem::replace(&mut self.output.pressure, level);
        if level == previous {
            return false;
        }
        if level.is_critical() {
            self.refresh_media_epoch(self.media_epoch);
            self.output.unseen.hide(&self.active);
            self.output.trim.notify_one();
        } else if level < previous {
            self.queues.clear();
            self.keys.extend(&self.active);
        }
        level < previous
    }

    fn memory_failed(&mut self) {
        allocation_failed();
        self.update_pressure(Pressure::Critical);
    }

    fn transition(&mut self, state: &SessionSnapshot, media_epoch: u32) {
        self.epoch = state.epoch;
        self.media_epoch = media_epoch;
        self.ready_defer_since = None;
        self.source
            .invalidate_epoch(combined_video_epoch(self.epoch, media_epoch));
        self.clear_cursor_states();
        // Refresh packet epochs and request a baseline on a permissions-only
        // update, keeping the existing output duplication sessions alive.
        if self.layout == state.monitors
            && self.active == state.active_ids
            && self.desktop == state.desktop
            && self.allow_uac == state.allow_uac
        {
            self.queues.clear();
            self.keys.extend(&self.active);
            return;
        }
        self.desktop = state.desktop;
        self.source.set_expected_desktop(self.desktop);
        self.active.clone_from(&state.active_ids);
        self.layout.clone_from(&state.monitors);
        if self.allow_uac != state.allow_uac {
            self.allow_uac = state.allow_uac;
            self.source.set_allow_secure_desktop(self.allow_uac);
        }
        self.invalidate(media_epoch);
    }

    fn sync_snapshot_before_refresh(
        &mut self,
        bridge: &VideoBridge,
        deferred: &mut Option<CaptureCommand>,
        next_check: &mut Instant,
        start: Instant,
    ) -> Arc<SessionSnapshot> {
        let current = bridge.snapshot.borrow().clone();
        if self.epoch != current.epoch || self.allow_uac != current.allow_uac {
            self.transition(&current, bridge.privacy.media_epoch());
            *deferred = None;
            *next_check = start;
        }
        current
    }

    fn sync_snapshot_after_refresh(
        &mut self,
        bridge: &VideoBridge,
        deferred: &mut Option<CaptureCommand>,
        next_check: &mut Instant,
        held: &mut bool,
    ) {
        // `cap.refresh()` can spend 50-300ms opening DXGI duplication while the
        // desktop supervisor advances `snapshot.epoch` (e.g. 0 -> 1) and emits
        // `StateBarrier(1)`. Re-sync before draining commands so `Boundary`
        // carries the current epoch while preserving `cap.ready` on same layout.
        let latest = bridge.snapshot.borrow().clone();
        if self.epoch != latest.epoch || self.allow_uac != latest.allow_uac {
            self.transition(&latest, bridge.privacy.media_epoch());
            *deferred = None;
            if !self.ready {
                *next_check = Instant::now();
            }
            if !*held
                && (!is_desktop_controllable(latest.desktop, latest.allow_uac)
                    || bridge.scope_held.load(Ordering::Acquire)
                    || bridge.privacy.video_epoch_if_allowed().is_none())
            {
                self.invalidate(bridge.privacy.media_epoch());
                *held = true;
            }
        }
    }

    fn drain_paused_commands(
        &mut self,
        commands: &mut mpsc::Receiver<CaptureCommand>,
        deferred: &mut Option<CaptureCommand>,
        quality: &mut StreamQuality,
    ) {
        while let Some(cmd) = deferred.take().or_else(|| commands.try_recv().ok()) {
            match cmd.command {
                // The viewer may never see a short pause and then waits for this answer.
                // The send loop drops it if the viewer did see the pause.
                ControlCommand::SetActiveMonitors { .. }
                    if self.tagged && !self.active.is_empty() =>
                {
                    match self.reserve_boundary() {
                        Ok(Some(slot)) => {
                            slot.send(Boundary {
                                epoch: self.epoch,
                                asked: Some(cmd.asked),
                                ids: self.active.clone(),
                                cause: MonitorChangeCause::Rejected,
                                code: Some(ErrorCode::Unauthorized),
                            });
                        }
                        Ok(None) => {
                            *deferred = Some(cmd);
                            return;
                        }
                        Err(_) => return,
                    }
                }
                ControlCommand::SetViewOnly { view_only } => {
                    self.source.set_view_only(view_only);
                    if view_only {
                        self.clear_cursor_states();
                    }
                }
                ControlCommand::SetQuality {
                    profile,
                    target_fps,
                } => quality.choose(profile, target_fps),
                _ => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn drain_commands(
        &mut self,
        commands: &mut mpsc::Receiver<CaptureCommand>,
        deferred: &mut Option<CaptureCommand>,
        mut held: bool,
        quality: &mut StreamQuality,
        bridge: &VideoBridge,
        start: Instant,
        next_check: &mut Instant,
    ) -> Result<(), String> {
        // Retry a parked selection at most once per tick. A legacy viewer has
        // already switched locally and gets no ACK: during memory pressure its
        // latest choice can replace the parked one without blocking controls.
        let mut next = deferred.take();
        while let Some(CaptureCommand { command, asked }) =
            next.take().or_else(|| commands.try_recv().ok())
        {
            match command {
                ControlCommand::SetActiveMonitors { monitor_ids } => {
                    self.sync_snapshot_after_refresh(bridge, deferred, next_check, &mut held);
                    *deferred =
                        self.change(monitor_ids, asked, held)?
                            .map(|monitor_ids| CaptureCommand {
                                command: ControlCommand::SetActiveMonitors { monitor_ids },
                                asked,
                            });
                    if deferred.is_some() && (self.tagged || !self.output.pressure.is_critical()) {
                        break;
                    }
                    continue;
                }
                ControlCommand::SelectMonitor { monitor_id } => {
                    next = Some(CaptureCommand {
                        command: ControlCommand::SetActiveMonitors {
                            monitor_ids: vec![monitor_id],
                        },
                        asked,
                    });
                    continue;
                }
                ControlCommand::SetQuality {
                    profile,
                    target_fps,
                } => quality.choose(profile, target_fps),
                ControlCommand::SetViewOnly { view_only } => {
                    self.source.set_view_only(view_only);
                    if view_only {
                        self.clear_cursor_states();
                    }
                }
                ControlCommand::RequestKeyframe => {
                    if !bridge.scope_held.load(Ordering::Acquire) {
                        tailnet_desk_input::wake_console_display(self.allow_uac);
                    }
                    // Healthy outputs only need a new baseline.
                    if !self.ready || self.active.is_empty() || !self.retry.is_empty() {
                        *next_check = start;
                    }
                    // A failed one keeps its time: opening it holds up the others.
                    self.output
                        .resend_cursor_states(self.epoch, &self.published_cursor);
                    self.asked.waiting.extend(&self.active);
                    continue;
                }
                _ => return Err("Unexpected capture command".into()),
            }
            self.keys.extend(self.active.iter().copied());
        }
        Ok(())
    }

    fn reserve_boundary(&self) -> Result<Option<mpsc::OwnedPermit<Boundary>>, String> {
        match self.output.boundaries.clone().try_reserve_owned() {
            Ok(slot) => Ok(Some(slot)),
            Err(mpsc::error::TrySendError::Full(_)) => Ok(None),
            Err(mpsc::error::TrySendError::Closed(_)) => Err("Session ended".into()),
        }
    }

    fn boundary(
        &mut self,
        slot: mpsc::OwnedPermit<Boundary>,
        asked: Option<AskedAt>,
        ids: Vec<u32>,
        cause: MonitorChangeCause,
        code: Option<ErrorCode>,
    ) {
        self.queues.retain(|id, _| ids.contains(id));
        self.retry.retain(|id, _| ids.contains(id));
        self.retry_failures.retain(|id, _| ids.contains(id));
        self.gpu_faults.0.retain(|id, _| ids.contains(id));
        self.keys.retain(|id| ids.contains(id));
        for (index, &id) in ids.iter().enumerate() {
            if !self.active.contains(&id) || (index == 0) != (self.active.first() == Some(&id)) {
                self.keys.insert(id);
            }
        }
        self.active = ids.clone();
        self.sync_cursor_states();
        slot.send(Boundary {
            epoch: self.epoch,
            asked,
            ids,
            cause,
            code,
        });
    }

    // Return the selection for retry without changing the active outputs.
    fn change(
        &mut self,
        ids: Vec<u32>,
        asked: AskedAt,
        held: bool,
    ) -> Result<Option<Vec<u32>>, String> {
        if self.active.is_empty() {
            self.ready_defer_since = None;
            // Only the layout notification can represent zero outputs.
            return Ok(None);
        }
        let valid = valid_selection(&ids, &self.layout);
        let unchanged = self.active == ids && (self.retry_failures.is_empty() || !self.tagged);
        let ready = self.ready && (unchanged || !self.output.pressure.is_critical());
        if !ready {
            if !self.tagged && valid {
                // Legacy viewers cannot receive a rejection during recovery.
                return Ok(Some(ids));
            }
            // Defer valid monitor selections while capture is initializing or
            // recovering from DXGI ACCESS_LOST on a live desktop, instead of
            // spuriously rejecting with CaptureUnavailable.
            if !held && valid {
                let since = *self.ready_defer_since.get_or_insert_with(Instant::now);
                if since.elapsed() < READY_DEFER_TIMEOUT {
                    return Ok(Some(ids));
                }
            }
        }
        self.ready_defer_since = None;
        let Some(slot) = self.reserve_boundary()? else {
            return Ok(Some(ids));
        };
        let now = Instant::now();
        self.changes
            .retain(|&at| now.duration_since(at) < Duration::from_secs(1));
        let error = if self.tagged && self.changes.len() >= 4 {
            ErrorCode::RateLimited
        } else {
            if self.tagged {
                self.changes.push_back(now);
            }
            if !valid {
                ErrorCode::ProtocolMismatch
            } else if ready && (unchanged || self.open_all(&ids)) {
                self.boundary(slot, Some(asked), ids, MonitorChangeCause::Applied, None);
                return Ok(None);
            } else {
                ErrorCode::CaptureUnavailable
            }
        };
        if !self.tagged {
            if error == ErrorCode::CaptureUnavailable && self.output.pressure.is_critical() {
                return Ok(Some(ids));
            }
            return Err("Monitor unavailable".into());
        }
        self.boundary(
            slot,
            Some(asked),
            self.active.clone(),
            MonitorChangeCause::Rejected,
            Some(error),
        );
        Ok(None)
    }

    fn open_all(&mut self, ids: &[u32]) -> bool {
        if let Err(err) = self.source.set_active_monitors(ids) {
            if matches!(err, CaptureError::MemoryPressure) {
                self.memory_failed();
            }
            return false;
        }
        self.reopened();
        true
    }

    /// The monitors that were waiting for another attempt are open now.
    fn reopened(&mut self) {
        for (id, _) in self.retry_failures.drain() {
            self.retry.remove(&id);
            self.keys.insert(id);
        }
    }

    fn refresh(
        &mut self,
        bridge: &VideoBridge,
        dynamic: bool,
        force: &mut bool,
    ) -> Result<(), String> {
        let result = self.reopen(bridge, dynamic, force);
        if !self.ready {
            self.output.unseen.hide(&self.active);
        }
        result
    }

    fn reopen(
        &mut self,
        bridge: &VideoBridge,
        dynamic: bool,
        force: &mut bool,
    ) -> Result<(), String> {
        // Re-sync capture thread to active input desktop (Default or Winlogon if allow_uac).
        self.source.set_allow_secure_desktop(self.allow_uac);
        let live = match self.source.refresh_monitors() {
            Ok(live) => live,
            Err(CaptureError::NoActiveOutputs) => vec![],
            Err(CaptureError::MemoryPressure) => {
                self.memory_failed();
                return Ok(());
            }
            Err(_) => return Ok(()),
        };
        if *force || *bridge.layouts.borrow() != live {
            bridge.layouts.send_replace(live.clone());
            *force = false;
        }
        if dynamic && self.layout != live {
            self.invalidate(bridge.privacy.media_epoch());
            return Ok(());
        }
        if !dynamic {
            let retained = retained_ids(&self.active, &self.layout, &live);
            if retained.is_empty() {
                return Err("No subscribed monitor available".into());
            }
            if retained != self.active {
                // Suspend polling detached outputs until the writer has room.
                self.ready = false;
                let Some(slot) = self.reserve_boundary()? else {
                    return Ok(());
                };
                self.boundary(slot, None, retained, MonitorChangeCause::Removed, None);
            }
            self.layout
                .retain(|old| live.iter().any(|m| m.id == old.id && same_mode(old, m)));
        }
        if self.ready || self.active.is_empty() || self.output.pressure.is_critical() {
            return Ok(());
        }
        let retained = self.source.active_monitor_ids();
        match self.source.resume_active_monitors(&self.active) {
            Ok(failed) => self.resume(&retained, &failed),
            Err(CaptureError::MemoryPressure) => self.memory_failed(),
            Err(_) => {}
        }
        Ok(())
    }

    /// Streams every reopened monitor. The `failed` ones are retried on their own.
    fn resume(&mut self, retained: &[u32], failed: &[u32]) {
        self.ready = true;
        self.ready_defer_since = None;
        for id in self.active.clone() {
            if failed.contains(&id) {
                self.hide(id);
                self.retry_later(id);
            } else if retained.contains(&id) {
                self.retry.insert(id, Instant::now());
            }
            self.keys.insert(id);
        }
    }

    /// Such a monitor needs a new picture, and with the GPU it would only fail again.
    fn pictures_failed(&mut self, failed: &FailedPictures, now: Instant) {
        let failed = std::mem::take(&mut *failed.lock().unwrap_or_else(|p| p.into_inner()));
        for (id, gpu) in failed {
            if gpu {
                self.gpu_faults.pause(id, now);
            }
            self.asked.waiting.insert(id);
        }
    }

    /// What is still on its way to the viewer is from before.
    fn hide(&mut self, id: u32) {
        self.queues.remove(&id);
        self.output.unseen.hide(&[id]);
    }

    /// The capture of an open monitor failed. It is opened again soon.
    fn capture_failed(&mut self, id: u32) {
        if let Some(queue) = self.queues.get_mut(&id) {
            queue.unchanged = false;
        }
        if self.output.unseen.failed(id) {
            self.hide(id);
        }
        self.retry
            .insert(id, Instant::now() + Duration::from_millis(100));
    }

    /// Opening a capture blocks this thread, so a monitor that keeps failing is tried
    /// less and less often while others are streaming.
    fn retry_later(&mut self, id: u32) {
        let failures = self.retry_failures.entry(id).or_default();
        let shift = if self.active.len() > 1 { *failures } else { 0 };
        *failures = failures.saturating_add(1);
        let delay = RETRY_DELAY * (1 << shift.min(5));
        self.retry.insert(id, Instant::now() + delay);
    }

    fn poll(
        &mut self,
        id: u32,
        profile: QualityProfile,
        fps: u8,
        privacy: &PrivacyGate,
        generation: u64,
    ) -> Result<bool, String> {
        if self.output.frames.capacity() == 0
            && !self.queues.get(&id).is_some_and(|q| q.can_coalesce(id))
        {
            return Ok(false);
        }
        if let Some(&not_before) = self.retry.get(&id) {
            if Instant::now() < not_before {
                return Ok(false);
            }
            if let Err(err) = self.source.recover_monitor(id) {
                if matches!(err, CaptureError::MemoryPressure) {
                    self.memory_failed();
                } else {
                    self.hide(id);
                    self.retry_later(id);
                }
                return Ok(false);
            }
            self.retry.remove(&id);
            self.retry_failures.remove(&id);
            self.keys.insert(id);
        }
        if !privacy.permits(generation) {
            return Ok(false);
        }
        let Some(media_epoch) = privacy.video_epoch_if_allowed() else {
            return Ok(false);
        };
        if media_epoch != self.media_epoch {
            self.refresh_media_epoch(media_epoch);
            return Ok(false);
        }
        let started = Instant::now();
        let key = self.keys.contains(&id);
        let wait_ms = if self.active.len() == 1 { 16 } else { 0 };
        let no_gpu = if profile == QualityProfile::SharpText {
            Some("sharpText")
        } else if !self.codec.gpu_path_open(&self.breaker) {
            Some("gpuPathClosed")
        } else if !self.breaker.allow_gpu() {
            Some("gpuLocked")
        } else if self.gpu_faults.paused(id, started) {
            Some("gpuCaptureFailing")
        } else {
            None
        };
        let gpu_device = if no_gpu.is_none() {
            self.source
                .gpu_device(id)
                .filter(GpuDevice::video_supported)
        } else {
            None
        };
        let on_gpu = gpu_device.is_some();
        let mut why = Why::new(no_gpu.unwrap_or("noGpuCapture"));
        let mut captured: Option<CapturedFrame> = None;
        let mut unchanged = || {
            if !key && privacy.allow_video_for_epoch(media_epoch) && privacy.permits(generation) {
                if let Some(queue) = self.queues.get_mut(&id) {
                    if queue.generation == generation
                        && queue.media_epoch == media_epoch
                        && queue.epoch == self.epoch
                        && queue.observe_unchanged(self.output.clock.time())
                        && pipeline::FrameDelivery::take_refresh(
                            &mut queue.delivery,
                            started,
                            profile,
                            fps,
                        )
                    {
                        // Capture a fresh keyframe on the next regular poll.
                        self.keys.insert(id);
                    }
                }
            }
            Ok(false)
        };
        if let Some(device) = gpu_device {
            match self
                .source
                .capture_monitor_gpu(id, if key { 0 } else { wait_ms }, key)
            {
                Ok(Some(gpu_frame)) => {
                    self.gpu_faults.worked(id);
                    why = Why::default();
                    captured = Some(CapturedFrame::Gpu {
                        frame: gpu_frame,
                        device,
                    });
                }
                Ok(None) if !key => return unchanged(),
                // A leased surface isn't a missing picture. Leave the key
                // pending for the next round instead of allocating a CPU copy.
                Err(CaptureError::OutputBusy) => return Ok(false),
                // No image since the last pause: capture RawFrame below.
                Ok(None) => why = Why::new("noKeptImage"),
                Err(CaptureError::MemoryPressure) => {
                    self.memory_failed();
                    return Ok(false);
                }
                Err(err @ CaptureError::UnsupportedDxgi(_)) => {
                    why = Why::new("gpuCaptureRefused");
                    why.error = err.code();
                }
                Err(
                    CaptureError::DesktopSwitchAccessLost
                    | CaptureError::DisplayModeChanged
                    | CaptureError::NoActiveOutputs
                    | CaptureError::MonitorNotFound(_),
                ) => {
                    self.invalidate(privacy.media_epoch());
                    return Ok(false);
                }
                Err(err) => {
                    if self.gpu_faults.failed(id, Instant::now()) {
                        tracing::warn!(monitor = id, %err, "GPU capture keeps failing; using the CPU for now");
                    }
                    self.capture_failed(id);
                    return Ok(false);
                }
            }
        }
        let frame = if let Some(gpu) = captured {
            gpu
        } else {
            let captured = if key {
                self.source.capture_keyframe(id, wait_ms)
            } else {
                self.source.capture_next(id, wait_ms)
            };
            let image = match captured {
                Ok(Some(image)) => image,
                Ok(None) => return unchanged(),
                Err(CaptureError::MemoryPressure) => {
                    self.memory_failed();
                    return Ok(false);
                }
                Err(
                    CaptureError::DesktopSwitchAccessLost
                    | CaptureError::DisplayModeChanged
                    | CaptureError::NoActiveOutputs
                    | CaptureError::MonitorNotFound(_),
                ) => {
                    self.invalidate(privacy.media_epoch());
                    return Ok(false);
                }
                Err(_) => {
                    self.capture_failed(id);
                    return Ok(false);
                }
            };
            // Nothing has moved here since the start or the last pause. The other monitors
            // are sent by the GPU encoder, and this picture can be as well.
            match on_gpu.then(|| self.source.upload(&image)).flatten() {
                Some((frame, device)) => CapturedFrame::Gpu { frame, device },
                None => CapturedFrame::Raw(image),
            }
        };
        // The capture manager guards the desktop before and after acquisition.
        let capture_us = started.elapsed().as_micros() as u64;
        let (frame_monitor_id, frame_width, frame_height) = match &frame {
            CapturedFrame::Raw(img) => (img.monitor_id, img.width, img.height),
            CapturedFrame::Gpu { frame, .. } => (frame.monitor_id, frame.width, frame.height),
        };
        if frame_monitor_id != id
            || !self
                .layout
                .iter()
                .any(|m| m.id == id && m.width == frame_width && m.height == frame_height)
        {
            self.invalidate(privacy.media_epoch());
            return Ok(false);
        }
        // MediaGate checkpoint 1 (immediately after capture).
        if !privacy.allow_video_for_epoch(media_epoch) || !privacy.permits(generation) {
            return Ok(false);
        }
        let source = self.source.picture_source(id);
        if let (Some(paused), Some("noGpuCapture")) = (source.gpu_paused, why.reason) {
            why = Why::new(paused);
        } else if source.first_without_time && why.reason == Some("noKeptImage") {
            why = Why::new("firstImageWithoutTime");
        }
        let queued = self
            .queues
            .entry(id)
            .or_insert_with(|| FrameQueue {
                generation,
                media_epoch,
                epoch: self.epoch,
                pending: Vec::new(),
                unchanged: false,
                idle_at: None,
                delivery: Arc::default(),
            })
            .push(
                &self.output.frames,
                PendingFrame {
                    capture_us,
                    frame,
                    key,
                    profile,
                    fps,
                    coalesced_span: 0,
                    idle_at: None,
                    origin: Origin { source, why },
                },
            )?;
        if queued {
            self.keys.remove(&id);
            if key {
                self.asked.sent(id, started);
            }
        } else {
            // A skipped acquisition breaks the next delta's damage chain.
            self.keys.insert(id);
        }
        Ok(queued)
    }
}

pub(super) struct CaptureParams {
    pub(super) view_only: bool,
    pub(super) allow_uac: bool,
    pub(super) h264: bool,
    pub(super) codec: Arc<CodecControl>,
    pub(super) cursor_state_negotiated: bool,
    pub(super) breaker: CrashCircuitBreaker,
    pub(super) tagged: bool,
    pub(super) dynamic: bool,
}

/// Monitors whose last picture could not be encoded, and whether that was up to the GPU.
type FailedPictures = Arc<Mutex<HashMap<u32, bool>>>;

#[derive(Clone)]
pub(super) struct CaptureRefresh {
    requested: Arc<AtomicBool>,
    force: Arc<AtomicBool>,
    keyframe: Arc<AtomicBool>,
    failed: FailedPictures,
    thread: thread::Thread,
    waker: Arc<OnceLock<pipeline::PacerWaker>>,
}

impl CaptureRefresh {
    #[cfg(test)]
    pub(super) fn for_test() -> Self {
        Self {
            requested: Arc::default(),
            force: Arc::default(),
            keyframe: Arc::default(),
            failed: Arc::default(),
            thread: thread::current(),
            waker: Arc::default(),
        }
    }

    pub(super) fn force_layout(&self) {
        self.force.store(true, Ordering::Release);
        self.request();
    }

    pub(super) fn request_keyframe(&self) {
        self.keyframe.store(true, Ordering::Release);
        self.wake();
    }

    fn picture_failed(&self, id: u32, gpu: bool) {
        let mut failed = self.failed.lock().unwrap_or_else(|p| p.into_inner());
        failed.insert(id, gpu);
        drop(failed);
        self.wake();
    }

    pub(super) fn request(&self) {
        self.requested.store(true, Ordering::Release);
        self.wake();
    }

    pub(super) fn wake(&self) {
        if let Some(waker) = self.waker.get() {
            waker.wake();
        }
        self.thread.unpark();
    }
}

/// Spawns capture on a dedicated OS thread so `SetThreadDesktop` never collides with
/// Tokio worker threads or Win32 clipboard message windows.
pub(super) fn spawn_capture_thread(
    mut source: MultiMonitorCaptureManager,
    params: CaptureParams,
    mut commands: mpsc::Receiver<CaptureCommand>,
    output: CaptureTx,
    bridge: VideoBridge,
) -> Result<CaptureRefresh, String> {
    let requested = Arc::new(AtomicBool::new(false));
    let refresh = requested.clone();
    let force_layout = Arc::<AtomicBool>::default();
    let forced = force_layout.clone();
    let keyframe_flag = Arc::<AtomicBool>::default();
    let keyframe = keyframe_flag.clone();
    let failed_pictures = FailedPictures::default();
    let failed = failed_pictures.clone();
    let waker = Arc::new(OnceLock::new());
    let capture_waker = waker.clone();
    let handle = thread::Builder::new()
        .name("svc-host-capture".into())
        .spawn(move || {
            let _release = ReleaseFrames;
            let pacer = pipeline::FramePacer::new();
            let _ = capture_waker.set(pacer.waker());
            source.set_view_only(params.view_only);
            source.set_allow_secure_desktop(params.allow_uac);
            let initial = bridge.snapshot.borrow().clone();
            let initial_media_epoch = bridge.privacy.media_epoch();
            source.set_expected_desktop(initial.desktop);
            source.invalidate_epoch(combined_video_epoch(initial.epoch, initial_media_epoch));
            let mut cap = CaptureLoop {
                source,
                output,
                active: initial.active_ids.clone(),
                queues: HashMap::new(),
                keys: HashSet::new(),
                asked: AskedKeys::default(),
                retry: HashMap::new(),
                retry_failures: HashMap::new(),
                gpu_faults: GpuCaptureFaults::default(),
                changes: VecDeque::new(),
                epoch: initial.epoch,
                media_epoch: initial_media_epoch,
                ready: false,
                ready_defer_since: None,
                layout: initial.monitors.clone(),
                desktop: initial.desktop,
                tagged: params.tagged,
                allow_uac: params.allow_uac,
                codec: params.codec,
                cursor_state_negotiated: params.cursor_state_negotiated,
                published_cursor: HashMap::new(),
                breaker: params.breaker,
            };
            let mut next_check = Instant::now();
            let mut quality =
                StreamQuality::new(QualityProfile::Auto, 60, params.tagged, next_check);
            let mut held = false;
            let mut force = initial.monitors.is_empty();
            let mut cursor = 0usize;
            let mut deferred = None;
            let mut generation = bridge.privacy.generation();
            let mut next_round = Instant::now();

            while !cap.output.frames.is_closed() {
                let start = Instant::now();
                if cap.update_pressure(pressure()) {
                    next_round = start;
                    next_check = start;
                }
                let live_media_epoch = bridge.privacy.media_epoch();
                if live_media_epoch != cap.media_epoch {
                    cap.refresh_media_epoch(live_media_epoch);
                }
                if !bridge.privacy.permits(generation) {
                    if !held || generation != bridge.privacy.generation() {
                        cap.invalidate(bridge.privacy.media_epoch());
                        next_check = start;
                        generation = bridge.privacy.generation();
                        held = true;
                    }
                    if bridge.privacy.paused() {
                        // Drain control backpressure without touching the capture backend.
                        // SetViewOnly and SetQuality remain legal while the viewer is paused.
                        cap.drain_paused_commands(&mut commands, &mut deferred, &mut quality);
                        pacer.wait(Duration::from_millis(50));
                        continue;
                    }
                }
                let current = cap.sync_snapshot_before_refresh(
                    &bridge,
                    &mut deferred,
                    &mut next_check,
                    start,
                );
                let live_desktop =
                    crate::query_active_input_desktop().unwrap_or(DesktopKind::Unknown);
                let controllable_now = !bridge.scope_held.load(Ordering::Acquire)
                    && bridge.privacy.video_epoch_if_allowed().is_some()
                    && live_desktop == current.desktop
                    && is_desktop_controllable(live_desktop, current.allow_uac);
                if !controllable_now {
                    if !held {
                        cap.invalidate(bridge.privacy.media_epoch());
                        next_check = start;
                        held = true;
                    }
                } else {
                    if held {
                        held = false;
                        next_check = start;
                    }
                    if refresh.swap(false, Ordering::AcqRel) || start >= next_check {
                        force |= forced.swap(false, Ordering::AcqRel);
                        if cap.refresh(&bridge, params.dynamic, &mut force).is_err() {
                            break;
                        }
                        next_check = Instant::now()
                            + if cap.ready || cap.output.pressure.is_critical() {
                                Duration::from_secs(1)
                            } else {
                                RETRY_DELAY
                            };
                    }
                }
                cap.sync_snapshot_after_refresh(&bridge, &mut deferred, &mut next_check, &mut held);

                if keyframe.swap(false, Ordering::AcqRel) {
                    cap.asked.waiting.extend(&cap.active);
                }
                cap.pictures_failed(&failed, start);

                if cap
                    .drain_commands(
                        &mut commands,
                        &mut deferred,
                        held,
                        &mut quality,
                        &bridge,
                        start,
                        &mut next_check,
                    )
                    .is_err()
                {
                    return;
                }

                let level = cap.output.pressure;
                if level.is_critical() {
                    pacer.wait(MEMORY_RECHECK);
                    continue;
                }
                let early = cap.round_wait(next_round, Instant::now());
                if held || !cap.ready || cap.active.is_empty() {
                    let wait = if !held && !cap.ready && next_check <= Instant::now() {
                        Duration::ZERO
                    } else if !held && !cap.ready && deferred.is_some() {
                        next_check
                            .saturating_duration_since(Instant::now())
                            .min(Duration::from_millis(25))
                    } else {
                        Duration::from_millis(50)
                    };
                    if !wait.is_zero() {
                        pacer.wait(wait);
                    }
                    continue;
                }

                if !early.is_zero() {
                    pacer.wait(early);
                    continue;
                }

                let (profile, fps) = match quality.frame_settings(start) {
                    Ok(settings) => settings,
                    Err(delay) => {
                        pacer.wait(delay);
                        continue;
                    }
                };
                let fps = level.cap_fps(fps);
                let outputs = cap.active.len();
                let profile = pipeline::profile(params.h264, profile);
                let mut produced = false;
                for offset in 0..outputs {
                    if !cap.ready
                        || cap.output.pressure.is_critical()
                        || !bridge.privacy.permits(generation)
                        || bridge.scope_held.load(Ordering::Acquire)
                        || bridge.snapshot.borrow().epoch != cap.epoch
                    {
                        break;
                    }
                    let id = cap.active[(cursor + offset) % outputs];
                    match cap.poll(id, profile, fps, &bridge.privacy, generation) {
                        Ok(queued) => {
                            produced |= queued;
                            // Evaluate cursor shape and baked-state transitions after EVERY poll,
                            // including `Ok(false)` (e.g. WM_EXITSIZEMOVE Present=0,
                            // PtrVis=true frames that skip video emission).
                            cap.sync_cursor_states();
                        }
                        Err(_) => return,
                    }
                    if !cap.ready {
                        next_check = start;
                    }
                }
                cursor = (cursor + 1) % outputs;
                let delay = pipeline::capture_delay(
                    outputs,
                    produced || level.is_low(),
                    fps,
                    start.elapsed(),
                );
                next_round = Instant::now() + delay;
                let delay = if cap.output.pressure.is_low() {
                    delay.min(MEMORY_RECHECK)
                } else {
                    cap.next_wake(next_round)
                        .saturating_duration_since(Instant::now())
                };
                if !delay.is_zero() {
                    pacer.wait(delay);
                }
            }
        })
        .map_err(|_| "Capture thread unavailable".to_owned())?;
    Ok(CaptureRefresh {
        force: force_layout,
        requested,
        keyframe: keyframe_flag,
        failed: failed_pictures,
        thread: handle.thread().clone(),
        waker,
    })
}

struct Encoders {
    epoch: u64,
    combined_epoch: u64,
    hevc_negotiated: bool,
    h264_supported: bool,
    breaker: CrashCircuitBreaker,
    codec_control: Arc<CodecControl>,
    shared_budget: SharedHevcSessionBudget,
    /// Plain v1.1 path: `videoHevc` is not negotiated, or the host GPU has not
    /// been verified yet ([`CodecControl::gpu_path_open`]).
    encoders: HashMap<u32, (bool, AdaptiveEncoder, u64)>,
    /// Plan A HEVC/H.264 GPU ladder path (`videoHevc` negotiated and verified).
    gpu_ladders: HashMap<u32, (Option<GpuDeviceIdentity>, GpuLadderEncoder)>,
    last_wire_codec: HashMap<u32, VideoCodec>,
    last_promotion: u64,
    monitor_locked_hevc: HashSet<u32>,
    monitor_locked_h264: HashSet<u32>,
    force_keyframe: HashSet<u32>,
    sequences: HashMap<u32, u64>,
    last_capture_source: HashMap<u32, (u64, bool)>,
    clock: PictureClock,
    refresh: Option<CaptureRefresh>,
    trim: Option<Arc<Notify>>,
}

impl Default for Encoders {
    fn default() -> Self {
        Self::new(
            false,
            true,
            CrashCircuitBreaker::in_memory(tailnet_desk_capture::CircuitBreakerConfig::default()),
            Arc::new(CodecControl::new(false, None, Instant::now())),
        )
    }
}

impl Encoders {
    fn new(
        hevc_negotiated: bool,
        h264_supported: bool,
        breaker: CrashCircuitBreaker,
        codec_control: Arc<CodecControl>,
    ) -> Self {
        Self {
            epoch: 0,
            combined_epoch: 0,
            hevc_negotiated,
            h264_supported,
            breaker,
            codec_control,
            shared_budget: Arc::new(Mutex::new(HevcSessionBudget::default())),
            encoders: HashMap::new(),
            gpu_ladders: HashMap::new(),
            last_wire_codec: HashMap::new(),
            last_promotion: 0,
            monitor_locked_hevc: HashSet::new(),
            monitor_locked_h264: HashSet::new(),
            force_keyframe: HashSet::new(),
            sequences: HashMap::new(),
            last_capture_source: HashMap::new(),
            clock: PictureClock::default(),
            refresh: None,
            trim: None,
        }
    }

    fn with_refresh(mut self, refresh: Option<CaptureRefresh>) -> Self {
        self.refresh = refresh;
        self
    }

    async fn trim_memory(&mut self) -> Result<(), String> {
        self.last_capture_source.clear();
        for (_, encoder, _) in self.encoders.values_mut() {
            encoder.trim_memory();
        }
        if !self.gpu_ladders.is_empty() {
            // Retiring an idle MFT may block on its driver. Keep TLS/control live.
            let mut ladders = std::mem::take(&mut self.gpu_ladders);
            self.gpu_ladders = tokio::task::spawn_blocking(move || {
                for (_, ladder) in ladders.values_mut() {
                    ladder.trim_memory();
                }
                ladders
            })
            .await
            .map_err(|_| "Encoder cleanup stopped".to_owned())?;
        }
        Ok(())
    }

    // Resource exhaustion says nothing about device or codec health. Keep
    // the sequence, viewer locks and cooldowns, but not a delta dependency.
    fn skipped_for_memory(&mut self, id: u32) {
        self.force_keyframe.insert(id);
        if let Some(refresh) = &self.refresh {
            refresh.request_keyframe();
        }
    }

    /// `gpu`: the GPU had captured the picture.
    fn recover_after_encode_error(&mut self, monitor_id: u32, gpu: bool, err: &CaptureError) {
        tracing::warn!(
            monitor_id,
            %err,
            "transient encode/readback failure; dropping frame and resetting monitor encoder"
        );
        self.encoders.remove(&monitor_id);
        self.gpu_ladders.remove(&monitor_id);
        self.last_capture_source.remove(&monitor_id);
        self.force_keyframe.insert(monitor_id);
        if let Some(refresh) = &self.refresh {
            // A lost device is opened again anyway.
            let gpu = gpu && !matches!(err, CaptureError::AccessLost);
            refresh.picture_failed(monitor_id, gpu);
        }
    }
}

struct PacketBatch {
    monitor_id: u32,
    generation: u64,
    media_epoch: u32,
    sample: FrameSample,
    picture: SentPicture,
    epoch: u64,
    delivery: Arc<pipeline::FrameDelivery>,
    sent_any: bool,
    packets: std::vec::IntoIter<Vec<u8>>,
}

impl PacketBatch {
    // Only an already-started transfer may outlive a queue retirement.
    fn into_pending(self) -> Option<Self> {
        (!self.delivery.retired.load(Ordering::Acquire)).then_some(self)
    }

    fn next(&mut self, epoch: u64) -> Option<Vec<u8>> {
        if self.epoch != epoch || (!self.sent_any && self.delivery.retired.load(Ordering::Acquire))
        {
            None
        } else {
            self.packets.next()
        }
    }

    fn mark_sent(&mut self) {
        self.sent_any = true;
    }
}

impl Encoders {
    async fn align(
        &mut self,
        snapshot: Arc<SessionSnapshot>,
        media_epoch: u32,
    ) -> Result<(), String> {
        let reset = self.epoch != snapshot.epoch;
        let target_combined = combined_video_epoch(snapshot.epoch, media_epoch);
        let flush = self.combined_epoch != target_combined;
        if reset {
            self.epoch = snapshot.epoch;
            self.sequences.clear();
            self.last_capture_source.clear();
            self.last_wire_codec.clear();
        } else {
            self.last_capture_source
                .retain(|id, _| snapshot.active_ids.contains(id));
        }
        if flush {
            self.combined_epoch = target_combined;
        }
        let legacy_work = !self.encoders.is_empty()
            && (reset
                || !self
                    .encoders
                    .keys()
                    .all(|id| snapshot.active_ids.contains(id)));
        let ladder_work = !self.gpu_ladders.is_empty()
            && (reset
                || flush
                || !self
                    .gpu_ladders
                    .keys()
                    .all(|id| snapshot.active_ids.contains(id)));
        if !legacy_work && !ladder_work {
            return Ok(());
        }

        // Retiring or flushing an MF encoder can wait on its driver thread.
        // Finish cleanup off the TLS event loop.
        let mut encoders = std::mem::take(&mut self.encoders);
        let mut gpu_ladders = std::mem::take(&mut self.gpu_ladders);
        let active_ids = snapshot.active_ids.clone();
        let (encoders, gpu_ladders) = tokio::task::spawn_blocking(move || {
            encoders.retain(|id, _| !reset && active_ids.contains(id));
            gpu_ladders.retain(|id, _| active_ids.contains(id));
            if flush || reset {
                for (_, ladder) in gpu_ladders.values_mut() {
                    ladder.flush_epoch(target_combined);
                }
            }
            (encoders, gpu_ladders)
        })
        .await
        .map_err(|_| "Encoder cleanup stopped".to_owned())?;
        self.encoders = encoders;
        self.gpu_ladders = gpu_ladders;
        self.last_wire_codec
            .retain(|id, _| snapshot.active_ids.contains(id));
        Ok(())
    }

    async fn next(
        &mut self,
        source: &mut mpsc::Receiver<QueuedSnapshot>,
        tagged: bool,
        mut state: watch::Receiver<Arc<SessionSnapshot>>,
        privacy: &Arc<PrivacyGate>,
    ) -> Result<PacketBatch, String> {
        let mut media_changes = privacy.subscribe_media();
        loop {
            let current = state.borrow_and_update().clone();
            let cur_media_epoch = *media_changes.borrow_and_update();
            self.align(current, cur_media_epoch).await?;
            let QueuedSnapshot {
                generation,
                media_epoch,
                epoch,
                slot,
                delivery,
            } = tokio::select! {
                biased;
                changed = state.changed() => {
                    changed.map_err(|_| "Session ended")?;
                    continue;
                }
                changed = media_changes.changed() => {
                    changed.map_err(|_| "Session ended")?;
                    continue;
                }
                () = async {
                    match &self.trim {
                        Some(trim) => trim.notified().await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.trim_memory().await?;
                    continue;
                }
                frame = source.recv() => frame.ok_or_else(|| "Capture ended".to_owned())?,
            };
            if state.has_changed().map_err(|_| "Session ended")?
                || media_changes.has_changed().map_err(|_| "Session ended")?
            {
                let current = state.borrow_and_update().clone();
                let cur_media_epoch = *media_changes.borrow_and_update();
                self.align(current, cur_media_epoch).await?;
            }
            if !privacy.allow_video_for_epoch(media_epoch)
                || !privacy.permits(generation)
                || epoch != self.epoch
                || delivery.retired.load(Ordering::Acquire)
            {
                continue;
            }
            let gate = privacy.clone();
            let mut encoders = std::mem::take(self);
            let (next, packets) = tokio::task::spawn_blocking(move || {
                let packets = (gate.allow_video_for_epoch(media_epoch) && gate.permits(generation))
                    .then(|| encoders.encode(slot, tagged))
                    .filter(|_| {
                        // MediaGate checkpoint 2 (immediately after encode).
                        gate.allow_video_for_epoch(media_epoch) && gate.permits(generation)
                    });
                (encoders, packets)
            })
            .await
            .map_err(|_| "Encoder task stopped".to_owned())?;
            *self = next;
            if !privacy.allow_video_for_epoch(media_epoch)
                || !privacy.permits(generation)
                || epoch != state.borrow().epoch
                || delivery.retired.load(Ordering::Acquire)
            {
                continue;
            }
            let Some(packets) = packets else { continue };
            let Some((monitor_id, packets, sample, picture)) = packets? else {
                continue;
            };
            if packets.is_empty() {
                return Err("Empty encoded frame".into());
            }
            return Ok(PacketBatch {
                monitor_id,
                generation,
                media_epoch,
                sample,
                picture,
                epoch,
                delivery,
                sent_any: false,
                packets: packets.into_iter(),
            });
        }
    }

    fn encode(&mut self, slot: FrameSlot, tagged: bool) -> Result<Option<EncodedBatch>, String> {
        let frame = slot
            .lock()
            .map_err(|_| "Frame slot unavailable")?
            .take()
            .ok_or("Missing frame")?;
        let started = Instant::now();
        let id = frame.frame.monitor_id();
        if pressure().is_critical() {
            self.skipped_for_memory(id);
            return Ok(None);
        }
        let size = match &frame.frame {
            CapturedFrame::Raw(raw) => (raw.width, raw.height),
            CapturedFrame::Gpu { frame, .. } => (frame.width, frame.height),
        };
        let Origin { source, mut why } = frame.origin;
        let interactive_auto = tagged && frame.profile == QualityProfile::Auto && frame.fps >= 20;
        let max_wire = if tagged {
            16 * 1024
        } else {
            MAX_FRAME_PAYLOAD_BYTES
        };

        if !self.codec_control.gpu_path_open(&self.breaker) {
            let CapturedFrame::Raw(mut raw) = frame.frame else {
                return Err("GPU frame on non-HEVC session".into());
            };
            // Always 0 without videoHevc: only such viewers report failures.
            let failures = self.codec_control.take_monitor_failures(id);
            if failures & FAILED_HEVC != 0 {
                self.monitor_locked_hevc.insert(id);
            }
            if failures & FAILED_H264 != 0 {
                self.monitor_locked_h264.insert(id);
            }
            let use_video = frame.profile != QualityProfile::SharpText
                && !self.monitor_locked_h264.contains(&id);
            if self
                .encoders
                .get(&id)
                .is_some_and(|(was_video, ..)| *was_video != use_video)
            {
                self.encoders.remove(&id);
                self.last_capture_source.remove(&id);
            }
            // Always take the request: a requested keyframe answers it as well.
            let forced = self.force_keyframe.remove(&id);
            let force_key = frame.key || forced;
            let (_, encoder, previous_epoch) = self.encoders.entry(id).or_insert_with(|| {
                (
                    use_video,
                    if use_video {
                        AdaptiveEncoder::new()
                    } else {
                        AdaptiveEncoder::new_tiles_only(64, true)
                    },
                    self.combined_epoch,
                )
            });
            let capture_seq = raw.sequence;
            if let Some(&(prev_seq, prev_is_raw)) = self.last_capture_source.get(&id) {
                if !prev_is_raw
                    || capture_seq != prev_seq.wrapping_add(1).wrapping_add(frame.coalesced_span)
                {
                    raw.dirty_rects.clear();
                }
            }
            let next_seq = *self.sequences.entry(id).or_default() + 1;
            raw.sequence = next_seq;
            encoder.set_profile(frame.profile, frame.fps.clamp(1, 60));
            // Without tags a picture is one packet. A larger one could take too long to send.
            if tagged {
                let now = self.clock.time();
                // The first picture after a pause has no elapsed work to charge.
                let since_idle = if *previous_epoch != self.combined_epoch {
                    *previous_epoch = self.combined_epoch;
                    Some(Duration::ZERO)
                } else {
                    frame.idle_at.map(|at| now.saturating_sub(at))
                };
                encoder.advance_time(now, since_idle);
            }
            let batch = match encoder.encode_chunks_tagged(&raw, force_key, max_wire, tagged) {
                Ok(batch) => batch,
                Err(CaptureError::StaleEpoch { .. }) => return Ok(None),
                Err(CaptureError::MemoryPressure) => {
                    allocation_failed();
                    self.skipped_for_memory(id);
                    return Ok(None);
                }
                Err(err) if is_recoverable_encode_error(&err) => {
                    self.recover_after_encode_error(id, false, &err);
                    return Ok(None);
                }
                Err(err) => return Err(err.to_string()),
            };
            *self.sequences.entry(id).or_default() = next_seq;
            self.last_capture_source.insert(id, (capture_seq, true));
            let wire_codec = encoder.codec();
            let codec = match wire_codec {
                VideoCodec::H264AnnexB => "h264-cpu",
                _ => "tiles",
            };
            if codec == "tiles" && use_video {
                why = Why::new("h264Unavailable");
            }
            let picture = SentPicture {
                size,
                source,
                codec,
                why,
            };
            let sample = FrameSample {
                capture_us: frame.capture_us,
                encode_us: started.elapsed().as_micros() as u64,
                wire_bytes: 0,
                auto_video: interactive_auto && !force_key && batch.h264_delta,
            };
            return Ok(Some((id, batch.packets, sample, picture)));
        }

        // First ladder frame after H.264: the new ladder starts with a keyframe.
        self.encoders.remove(&id);

        // Negotiated videoHevc session: per-monitor GpuLadderEncoder with shared
        // HevcSessionBudget, fail-closed HEVC serialization, and keyframe-only
        // wire codec transitions.
        let gpu_dev = match &frame.frame {
            CapturedFrame::Gpu { device, .. } => Some(device.clone()),
            CapturedFrame::Raw(_) => None,
        };
        let gpu_id = gpu_dev.as_ref().map(|d| GpuDeviceIdentity {
            luid: d.adapter_luid(),
            generation: d.generation(),
        });
        let needs_replace = ladder_needs_replace(
            self.gpu_ladders.get(&id).map(|(existing, _)| *existing),
            gpu_id,
        );
        let forced = self.force_keyframe.remove(&id);
        let mut force_key = frame.key || forced;
        if needs_replace {
            let mut ladder = GpuLadderEncoder::new(gpu_dev, HOST_GPU_POLICY, self.breaker.clone());
            ladder.set_shared_session_budget(self.shared_budget.clone());
            ladder.flush_epoch(self.combined_epoch);
            self.gpu_ladders.insert(id, (gpu_id, ladder));
            force_key = true;
        }
        let (_, ladder) = self.gpu_ladders.get_mut(&id).expect("ladder inserted");

        // Propagate host-side 10s / 2-monitor HEVC budget exhaustion to session state.
        if self
            .shared_budget
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_session_downgraded()
        {
            self.codec_control.downgrade_session();
        }

        let view = self.codec_control.view();
        if self.last_promotion != view.promotion {
            // Explicit promotion applies to the whole session, including
            // monitors whose encoder was replaced or temporarily retired.
            self.last_promotion = view.promotion;
            self.monitor_locked_hevc.clear();
        }
        let failures = self.codec_control.take_monitor_failures(id);
        if failures & FAILED_HEVC != 0 {
            self.monitor_locked_hevc.insert(id);
            ladder.report_viewer_codec_failure(OutputCodec::Hevc);
        }
        if failures & FAILED_H264 != 0 {
            self.monitor_locked_h264.insert(id);
            ladder.report_viewer_codec_failure(OutputCodec::H264);
        }

        let allow_hevc = view.hevc && !self.monitor_locked_hevc.contains(&id);
        let allow_h264 = self.h264_supported && !self.monitor_locked_h264.contains(&id);
        ladder.set_viewer_codecs(allow_hevc, allow_h264);
        ladder.set_profile(frame.profile, frame.fps.clamp(1, 60));
        if tagged {
            let now = self.clock.time();
            ladder.advance_time(now, frame.idle_at.map(|at| now.saturating_sub(at)));
        }

        let next_seq = *self.sequences.entry(id).or_default() + 1;
        let (capture_seq, is_raw, timestamp_ms, encode_res) = match frame.frame {
            CapturedFrame::Gpu {
                frame: mut gpu_frame,
                device,
            } => {
                let capture_seq = gpu_frame.sequence;
                gpu_frame.sequence = next_seq;
                let ts = gpu_frame.timestamp_ms;
                let res = ladder.encode_gpu_frame(
                    &gpu_frame,
                    || device.readback_bgra(&gpu_frame),
                    force_key,
                );
                (capture_seq, false, ts, res)
            }
            CapturedFrame::Raw(mut raw) => {
                let capture_seq = raw.sequence;
                if let Some(&(prev_seq, prev_is_raw)) = self.last_capture_source.get(&id) {
                    if !prev_is_raw
                        || capture_seq
                            != prev_seq.wrapping_add(1).wrapping_add(frame.coalesced_span)
                    {
                        raw.dirty_rects.clear();
                    }
                }
                raw.sequence = next_seq;
                let ts = raw.timestamp_ms;
                let res = ladder.encode_raw_frame(&raw, force_key);
                (capture_seq, true, ts, res)
            }
        };

        if self
            .shared_budget
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_session_downgraded()
        {
            self.codec_control.downgrade_session();
        }

        let output = match encode_res {
            Ok(out) => out,
            Err(CaptureError::StaleEpoch { .. }) => return Ok(None),
            Err(CaptureError::MemoryPressure) => {
                allocation_failed();
                self.skipped_for_memory(id);
                return Ok(None);
            }
            Err(err) if is_recoverable_encode_error(&err) => {
                self.recover_after_encode_error(id, !is_raw, &err);
                return Ok(None);
            }
            Err(err) => return Err(err.to_string()),
        };

        let encoded = output_to_encoded_frame(output, next_seq, id, timestamp_ms);
        let mut prev = self.last_wire_codec.get(&id).copied();
        let packets = match serialize_ladder_frame(
            &encoded,
            self.hevc_negotiated,
            max_wire,
            tagged,
            &mut prev,
        ) {
            Ok(packets) => packets,
            Err(err) if err.is_video_allocation_failure() => {
                allocation_failed();
                self.skipped_for_memory(id);
                return Ok(None);
            }
            Err(err) => return Err(err.to_string()),
        };
        *self.sequences.entry(id).or_default() = next_seq;
        self.last_capture_source.insert(id, (capture_seq, is_raw));
        self.last_wire_codec.insert(id, encoded.codec);

        if !is_raw {
            if let Some((reason, error)) = ladder.below_hevc() {
                why = Why::new(reason);
                why.error = error;
                if reason == "sessionH264" && self.monitor_locked_hevc.contains(&id) {
                    why = Why::new("viewerCannotDecode");
                }
            }
        }
        let codec = match ladder.active_tier() {
            EncoderTier::GpuHevc => "hevc-gpu",
            EncoderTier::GpuH264 => "h264-gpu",
            EncoderTier::CpuH264 => "h264-cpu",
            EncoderTier::DirtyRectZlib => "tiles",
        };
        if codec == "tiles" && frame.profile != QualityProfile::SharpText {
            why = Why::new("h264Unavailable");
        }
        let picture = SentPicture {
            size,
            source,
            codec,
            why,
        };

        let sample = FrameSample {
            capture_us: frame.capture_us,
            encode_us: started.elapsed().as_micros() as u64,
            wire_bytes: 0,
            auto_video: interactive_auto
                && !force_key
                && !encoded.is_keyframe
                && encoded.codec == VideoCodec::H264AnnexB,
        };
        Ok(Some((id, packets, sample, picture)))
    }
}

/// Writes one complete framed payload while re-checking `is_permitted` on every
/// `poll_write` and waking immediately on `changes`.
///
/// Shared by both the service `--host-worker` and the in-app fallback host so
/// partial frame cancellation obeys identical framing invariants everywhere:
/// - If permission is revoked before any byte reaches the writer (`offset == 0`),
///   returns `Ok(false)` so the caller cleanly discards the frame.
/// - If permission is revoked mid-frame (`offset > 0`), returns
///   `Err("Frame send failed")` so the transport is torn down immediately
///   instead of splicing another frame onto a truncated TNDK payload.
///
/// `may_begin` counts only until the first byte is out. A frame that has begun is finished.
pub async fn write_gated_frame<T: Send + Sync>(
    writer: &mut (impl AsyncWrite + Unpin),
    bytes: &[u8],
    changes: &mut watch::Receiver<T>,
    is_permitted: impl Fn() -> bool,
    may_begin: impl Fn() -> bool,
    flush: bool,
) -> Result<bool, String> {
    let mut offset = 0;
    timeout(Duration::from_secs(5), async {
        while offset < bytes.len() {
            let permitted = || is_permitted() && (offset > 0 || may_begin());
            if !permitted() {
                return if offset == 0 {
                    Ok(false)
                } else {
                    Err(PICTURE_STALLED.into())
                };
            }
            let chunk = &bytes[offset..];
            let len = tokio::select! {
                biased;
                changed = changes.changed() => match changed {
                    Ok(()) => continue,
                    Err(_) => {
                        return if offset == 0 {
                            Ok(false)
                        } else {
                            Err(PICTURE_STALLED.into())
                        };
                    }
                },
                // Re-check permission immediately before handing bytes to the
                // socket so a gate transition that races the watch wake still
                // drops (offset == 0) or aborts (offset > 0) without writing.
                result = std::future::poll_fn(|cx| {
                    if !permitted() {
                        return std::task::Poll::Ready(None);
                    }
                    std::pin::Pin::new(&mut *writer).poll_write(cx, chunk).map(Some)
                }) => match result {
                    Some(result) => result.map_err(|_| PICTURE_STALLED)?,
                    None => continue,
                },
            };
            if len == 0 {
                return Err(PICTURE_STALLED.into());
            }
            offset += len;
        }
        if flush {
            writer.flush().await.map_err(|_| PICTURE_STALLED)?;
        }
        Ok(true)
    })
    .await
    .map_err(|_| FRAME_TIMEOUT.to_owned())?
}

// A suspended write must recheck authority when the socket becomes writable.
// Never splice a control message into a partially sent wire frame: close that
// transport and use the normal (still paused) resume path instead.
#[allow(clippy::too_many_arguments)]
async fn write_private_frame_with_watch(
    writer: &mut (impl AsyncWrite + Unpin),
    bytes: &[u8],
    gate: &PrivacyGate,
    changes: &mut watch::Receiver<u32>,
    generation: u64,
    media_epoch: Option<u32>,
    may_begin: impl Fn() -> bool,
    flush: bool,
) -> Result<bool, String> {
    // Discard prior transitions before entering `write_gated_frame`; the check
    // below inspects the live gate immediately before any byte is written.
    changes.borrow_and_update();
    write_gated_frame(
        writer,
        bytes,
        changes,
        || {
            // MediaGate checkpoint 3 (immediately before socket write).
            gate.permits(generation) && media_epoch.is_none_or(|ep| gate.allow_video_for_epoch(ep))
        },
        may_begin,
        flush,
    )
    .await
}

#[cfg(test)]
async fn write_private_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    bytes: &[u8],
    gate: &PrivacyGate,
    generation: u64,
    media_epoch: Option<u32>,
    flush: bool,
) -> Result<bool, String> {
    let mut changes = gate.subscribe_media();
    write_private_frame_with_watch(
        writer,
        bytes,
        gate,
        &mut changes,
        generation,
        media_epoch,
        || true,
        flush,
    )
    .await
}

/// Keeps same-epoch policy-only `MonitorLayoutChanged` notices synchronized with
/// the latest live `snapshot.active_ids` so a queued/deferred policy notice never
/// overwrites a viewer's active multi-monitor subscription back to `[primary]`.
fn refresh_policy_layout_active_ids(
    message: &mut WireMessage,
    cur: &SessionSnapshot,
    announced: u64,
) {
    if let WireMessage::MonitorLayoutChanged {
        epoch,
        availability: DisplayAvailability::Ready,
        monitors,
        active_ids,
        ..
    } = message
    {
        if *epoch <= announced
            && *epoch == cur.epoch
            && *monitors == cur.monitors
            && !cur.active_ids.is_empty()
        {
            *active_ids = cur.active_ids.clone();
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn write_session_packets(
    writer: &mut (impl AsyncWrite + Unpin),
    mut input: WriterRx,
    mut responses: mpsc::Receiver<WireMessage>,
    shared: Arc<SessionShared>,
    snapshot: watch::Sender<Arc<SessionSnapshot>>,
    tagged: bool,
    h264: bool,
    mut clipboard: mpsc::Receiver<OutboundClipBatch>,
    refresh: Option<CaptureRefresh>,
) -> Result<(), String> {
    fn abandon_pending(
        pending: &mut Option<PacketBatch>,
        tagged: bool,
        orphaned_monitors: &mut HashSet<u32>,
        orphaned_untagged: &mut bool,
    ) {
        if let Some(batch) = pending.take() {
            if batch.sent_any {
                if tagged {
                    orphaned_monitors.insert(batch.monitor_id);
                } else {
                    *orphaned_untagged = true;
                }
            }
        }
    }

    // Reserve before encoding: at most one batch is ahead of the writer,
    // even when a single TLS write is blocked for the entire frame budget.
    let (tx, mut encoded_next) = mpsc::channel(1);
    let clock = input.clock;
    let encode = async {
        let mut encoders = Encoders::new(
            shared.codec.hevc_negotiated(),
            h264,
            shared.breaker(),
            shared.codec.clone(),
        )
        .with_refresh(refresh);
        encoders.clock = clock.clone();
        encoders.trim = Some(input.trim.clone());
        loop {
            // The writer may be blocked partway through a large picture.
            let permit = tokio::select! {
                biased;
                () = input.trim.notified() => {
                    if let Err(err) = encoders.trim_memory().await {
                        let _ = tx.send(Err(err)).await;
                        break;
                    }
                    continue;
                }
                result = clock.stand_still(tx.reserve()) => match result {
                    Ok(permit) => permit,
                    Err(_) => break,
                },
            };
            let batch = encoders
                .next(
                    &mut input.frames,
                    tagged,
                    snapshot.subscribe(),
                    &shared.privacy,
                )
                .await;
            let failed = batch.is_err();
            permit.send(batch);
            if failed {
                break;
            }
        }
    };
    let send = async {
        let mut stats = PipelineStats::default();
        let mut pictures = PictureLog::default();
        let mut beat = tokio::time::interval(Duration::from_secs(3));
        beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_clip = false;
        let mut clipboard_closed = false;
        let mut cursor_states_closed = false;
        let mut pending_clip: Option<OutboundClipBatch> = None;
        let mut media_changes = shared.privacy.subscribe_media();
        let mut announced = 0u64;

        let mut pending: Option<PacketBatch> = None;
        let mut deferred_policy_layout: Option<WireMessage> = None;
        let mut orphaned_monitors: HashSet<u32> = HashSet::new();
        let mut orphaned_untagged = false;
        let mut privacy = shared.privacy.subscribe();
        let mut curtain = shared.curtain.connect();
        let mut announced_generation = 0;
        if shared.privacy.generation() != 0 {
            privacy.mark_changed();
        }
        loop {
            tokio::select! {
                biased;
                _ = privacy.changed() => {
                    announced_generation = *privacy.borrow_and_update();
                    pending_clip = None;
                    let cur = snapshot.borrow().clone();
                    if let Some(message) = shared.privacy_message(&cur) {
                        // A viewer without the pause message starts over only when it loses the
                        // desktop, not when it gets it back.
                        let back = matches!(
                            message,
                            WireMessage::DesktopStateChanged { controllable: true, .. }
                        );
                        let cut_off = orphaned_untagged
                            || !orphaned_monitors.is_empty()
                            || pending.as_ref().is_some_and(|batch| batch.sent_any);
                        if back && cut_off {
                            // The pause ended before the viewer heard of it.
                            shared.refusals.telling_pause(true);
                            shared.refusals.telling_layout(cur.epoch);
                            write_wire_message(
                                writer,
                                WireMessage::DesktopStateChanged {
                                    desktop: DesktopKind::ScreenSaver,
                                    controllable: false,
                                    epoch: cur.epoch,
                                    uipi_blocked: false,
                                },
                            )
                            .await?;
                        }
                        shared.refusals.telling_pause(match &message {
                            WireMessage::HostPrivacyState { paused, .. } => *paused,
                            // A legacy viewer hears of a pause as a desktop it may not see.
                            WireMessage::DesktopStateChanged { epoch, desktop, .. } => {
                                shared.refusals.telling_layout(*epoch);
                                *desktop == DesktopKind::ScreenSaver
                                    && cur.desktop != DesktopKind::ScreenSaver
                            }
                            _ => false,
                        });
                        write_wire_message(writer, message).await?;
                        pending = None;
                        orphaned_monitors.clear();
                        orphaned_untagged = false;
                        if !shared.privacy.paused() && !shared.has_ext(super::EXT_HOST_PRIVACY_PAUSE)
                            && is_desktop_controllable(cur.desktop,cur.allow_uac) {
                            write_wire_message(writer, WireMessage::StateBarrier { epoch: cur.epoch }).await?;
                        }
                    } else {
                        abandon_pending(
                            &mut pending,
                            tagged,
                            &mut orphaned_monitors,
                            &mut orphaned_untagged,
                        );
                    }
                }
                _ = curtain.changed(), if shared.has_ext(super::EXT_HOST_CURTAIN) => {
                    let notice = curtain.borrow_and_update().clone();
                    if let Some(message) = notice {
                        write_wire_message(writer, message).await?;
                    }
                }
                _ = beat.tick() => {
                    write_wire_message(
                        writer,
                        WireMessage::Pong {
                            timestamp_ms: now_unix() * 1000,
                        },
                    )
                    .await?;
                }
                // Re-evaluate the clipboard receive guard after a display ACK.
                _ = shared.clipboard_ready.notified() => continue,
                // Before the responses, so that an answer goes out ahead of a new layout. The viewer
                // forgets its request when it learns of one, and the answer names no request: it
                // would refuse the next one instead.
                refusal = shared.refusals.next() => write_wire_message(writer, refusal).await?,
                message = responses.recv() => {
                    let mut message = message.ok_or_else(|| "Session ended".to_owned())?;
                    if matches!(message, WireMessage::HostCurtainState { .. }) {
                        shared.curtain.reconcile(&mut message);
                    }
                    // A legacy viewer must never receive a real desktop grant over the shield.
                    if shared.privacy.paused() && !shared.has_ext(super::EXT_HOST_PRIVACY_PAUSE)
                        && matches!(message, WireMessage::DesktopStateChanged { .. } | WireMessage::StateBarrier { .. }) {
                        continue;
                    }
                    let same_epoch_policy_layout = matches!(
                        &message,
                        WireMessage::MonitorLayoutChanged {
                            epoch,
                            availability: DisplayAvailability::Ready,
                            ..
                        } if *epoch <= announced
                    );
                    if same_epoch_policy_layout && pending.as_ref().is_some_and(|b| b.sent_any) {
                        // Keep only the latest same-epoch policy-only layout update until
                        // the in-flight multi-chunk frame finishes so neither new viewers
                        // (policy_only -> no assembler reset) nor legacy viewers (reset on
                        // every MonitorLayoutChanged) observe a split chunk sequence.
                        deferred_policy_layout = Some(message);
                        continue;
                    }
                    let resets_assemblers = match &message {
                        WireMessage::MonitorLayoutChanged {
                            epoch,
                            availability,
                            ..
                        } => *epoch > announced || *availability != DisplayAvailability::Ready,
                        WireMessage::HostPrivacyState { .. } => true,
                        WireMessage::DesktopStateChanged {
                            epoch,
                            controllable,
                            ..
                        } => *epoch > announced || !*controllable,
                        _ => false,
                    };
                    let supersedes_deferred_layout = match &message {
                        WireMessage::MonitorLayoutChanged { .. } => true,
                        WireMessage::DesktopStateChanged { epoch, desktop, .. } => {
                            *epoch > announced || *desktop != DesktopKind::Default
                        }
                        WireMessage::StateBarrier { epoch } => *epoch > announced,
                        _ => false,
                    };
                    if supersedes_deferred_layout {
                        deferred_policy_layout = None;
                    }
                    refresh_policy_layout_active_ids(&mut message, &snapshot.borrow(), announced);
                    if let WireMessage::DesktopStateChanged { epoch, .. }
                        | WireMessage::MonitorLayoutChanged { epoch, .. }
                        | WireMessage::StateBarrier { epoch } = &message
                    {
                        announced = announced.max(*epoch);
                        shared.refusals.telling_layout(*epoch);
                    }
                    write_wire_message(writer, message).await?;
                    if resets_assemblers {
                        pending = None;
                        orphaned_monitors.clear();
                        orphaned_untagged = false;
                    }
                }
                _ = std::future::ready(()),
                    if deferred_policy_layout.is_some()
                        && pending.as_ref().is_none_or(|b| !b.sent_any) =>
                {
                    if let Some(mut message) = deferred_policy_layout.take() {
                        let stale = matches!(
                            &message,
                            WireMessage::MonitorLayoutChanged { epoch, .. } if *epoch < announced
                        );
                        if !stale {
                            refresh_policy_layout_active_ids(
                                &mut message,
                                &snapshot.borrow(),
                                announced,
                            );
                            write_wire_message(writer, message).await?;
                        }
                    }
                }
                // The viewer waits only five seconds for this answer, and the rest of a large
                // picture can take longer. A tagged picture may be interrupted: the viewer
                // keeps what it has of a monitor that stays, and forgets one that does not.
                // A layout notice that waits for the picture gets the new list when it is sent.
                boundary = input.boundaries.recv(),
                    if tagged || pending.as_ref().is_none_or(|b| !b.sent_any) =>
                {
                    let Boundary { epoch, asked, ids, cause, code } =
                        boundary.ok_or_else(|| "Capture ended".to_owned())?;
                    let cur = snapshot.borrow().clone();
                    if epoch < announced || epoch != cur.epoch {
                        continue;
                    }
                    // The capture side may have answered long after the request.
                    if cause == MonitorChangeCause::Rejected
                        && asked.is_some_and(|asked| !shared.refusals.wanted(asked))
                    {
                        continue;
                    }
                    if tagged {
                        write_wire_message(
                            writer,
                            WireMessage::ActiveMonitors {
                                monitor_ids: ids.clone(),
                                cause,
                                code,
                            },
                        )
                        .await?;
                    }
                    if cause != MonitorChangeCause::Rejected {
                        orphaned_monitors.retain(|mid| ids.contains(mid));
                        if tagged {
                            pending.take_if(|batch| !ids.contains(&batch.monitor_id));
                        }
                    }
                    if epoch == snapshot.borrow().epoch && cause != MonitorChangeCause::Rejected {
                        shared.apply_subscription(epoch, ids.clone(), &snapshot);
                    }
                }
                notice = input.cursor_states.recv(),
                    if !cursor_states_closed
                        && shared.has_ext(super::EXT_HOST_CURSOR_STATE)
                        && pending.as_ref().is_none_or(|b| !b.sent_any) =>
                {
                    let Some(CursorStateNotice {
                        epoch,
                        monitor_id,
                        baked_in_video,
                        shape,
                    }) = notice
                    else {
                        cursor_states_closed = true;
                        continue;
                    };
                    let cur = snapshot.borrow().clone();
                    if epoch < announced || epoch != cur.epoch {
                        continue;
                    }
                    if !shared.privacy.permits(announced_generation)
                        || shared.scope_held()
                        || !is_desktop_controllable(cur.desktop, cur.allow_uac)
                    {
                        continue;
                    }
                    if (baked_in_video || shape != RemoteCursorShape::Default)
                        && (shared.is_view_only() || !cur.active_ids.contains(&monitor_id))
                    {
                        continue;
                    }
                    let bytes = encode_wire_message(&WireMessage::HostCursorState {
                        monitor_id,
                        baked_in_video,
                        shape: Some(shape),
                    })
                    .map_err(|_| "Cannot encode message".to_owned())?;
                    // Dropped if sharing stops while it waits. Its end clears the shown states,
                    // so they are sent anew afterwards.
                    write_private_frame_with_watch(
                        writer,
                        &bytes,
                        &shared.privacy,
                        &mut media_changes,
                        announced_generation,
                        shared.privacy.video_epoch_if_allowed(),
                        || true,
                        true,
                    )
                    .await?;
                }
                batch = encoded_next.recv(), if pending.is_none() => {
                    pending = batch.ok_or("Encoder stopped")??.into_pending();
                }
                clip = async {
                    match pending_clip.take() {
                        Some(batch) => Some(batch),
                        None => clipboard.recv().await,
                    }
                }, if !clipboard_closed
                    && (!last_clip || pending.is_none())
                    && pending_clip.as_ref().is_none_or(|batch| batch.can_advance(&shared)) => {
                    let Some(mut batch) = clip else {
                        clipboard_closed = true;
                        continue;
                    };
                    let desktop = snapshot.borrow().desktop;
                    if let Some(bytes) = batch.next_wire(&shared, desktop) {
                        let written = clock
                            .stand_still(write_private_frame_with_watch(
                                writer,
                                bytes,
                                &shared.privacy,
                                &mut media_changes,
                                announced_generation,
                                None,
                                || true,
                                true,
                            ))
                            .await?;
                        if written {
                            batch.frame_written();
                        }
                    }
                    if batch.has_more() {
                        pending_clip = Some(batch);
                    }
                    last_clip = true;
                }
                _ = std::future::ready(()), if pending.is_some() => {
                    let cur = snapshot.borrow().clone();
                    if !shared.privacy.permits(announced_generation)
                        || shared.scope_held()
                        || !is_desktop_controllable(cur.desktop, cur.allow_uac)
                        || cur.epoch < announced
                        || cur.active_ids.is_empty()
                    {
                        abandon_pending(
                            &mut pending,
                            tagged,
                            &mut orphaned_monitors,
                            &mut orphaned_untagged,
                        );
                        continue;
                    }
                    let batch = pending.as_mut().expect("guarded by pending.is_some()");
                    if batch.generation != announced_generation
                        || !shared.privacy.allow_video_for_epoch(batch.media_epoch)
                    {
                        abandon_pending(
                            &mut pending,
                            tagged,
                            &mut orphaned_monitors,
                            &mut orphaned_untagged,
                        );
                        continue;
                    }
                    if !batch.sent_any {
                        let needs_reset = if tagged {
                            orphaned_monitors.contains(&batch.monitor_id)
                        } else {
                            orphaned_untagged
                        };
                        if needs_reset {
                            return Err("Frame send failed".into());
                        }
                    }
                    let Some(packet) = batch.next(cur.epoch) else {
                        abandon_pending(
                            &mut pending,
                            tagged,
                            &mut orphaned_monitors,
                            &mut orphaned_untagged,
                        );
                        continue;
                    };
                    let written = clock
                        .stand_still(write_private_frame_with_watch(
                            writer,
                            &packet,
                            &shared.privacy,
                            &mut media_changes,
                            batch.generation,
                            Some(batch.media_epoch),
                            || batch.sent_any || !batch.delivery.retired.load(Ordering::Acquire),
                            false,
                        ))
                        .await?;
                    if !written {
                        abandon_pending(
                            &mut pending,
                            tagged,
                            &mut orphaned_monitors,
                            &mut orphaned_untagged,
                        );
                        continue;
                    }
                    batch.mark_sent();
                    batch.sample.wire_bytes += packet.len() as u64;
                    if batch.packets.len() == 0 {
                        let now = Instant::now();
                        batch.delivery.written(now, batch.picture.size, batch.sample);
                        stats.record(batch.sample);
                        pictures.keep(|id| cur.monitors.iter().any(|m| m.id == id));
                        pictures.sent(batch.monitor_id, now, &batch.picture);
                        shared.unseen.shown(batch.monitor_id, &batch.delivery.retired);
                        pending = None;
                    }
                    last_clip = false;
                }
            }
        }
    };
    tokio::pin!(send);
    tokio::select! {
        biased;
        () = encode => send.await,
        result = &mut send => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tailnet_desk_capture::{
        CircuitBreakerConfig, EncodedBitstream, FrameSource, MockFrameSource, RectHint,
    };

    fn open_test_gate() -> Arc<PrivacyGate> {
        let gate = Arc::<PrivacyGate>::default();
        gate.activate_session(DesktopKind::Default, false);
        gate
    }

    #[test]
    fn wake_preserves_explicit_refresh_without_requesting_enumeration() {
        let refresh = CaptureRefresh::for_test();
        refresh.wake();
        assert!(!refresh.requested.load(Ordering::Acquire));
        refresh.request();
        refresh.wake();
        assert!(refresh.requested.load(Ordering::Acquire));
        refresh.request_keyframe();
        assert!(refresh.keyframe.load(Ordering::Acquire));
    }

    #[test]
    fn full_boundaries_defer_changes_without_retiring_or_charging() {
        let (output, mut input) = video_channel();
        let mut cap = CaptureLoop {
            source: MultiMonitorCaptureManager::new().unwrap(),
            output,
            active: vec![0],
            queues: HashMap::from([(0, FrameQueue::default())]),
            keys: HashSet::new(),
            asked: AskedKeys::default(),
            retry: HashMap::new(),
            retry_failures: HashMap::new(),
            gpu_faults: GpuCaptureFaults::default(),
            changes: VecDeque::new(),
            epoch: 1,
            media_epoch: 1,
            ready: true,
            ready_defer_since: None,
            layout: MockFrameSource::new(8, 8).list_monitors().unwrap(),
            desktop: DesktopKind::Default,
            tagged: true,
            allow_uac: false,
            codec: Arc::new(CodecControl::new(false, None, Instant::now())),
            cursor_state_negotiated: false,
            published_cursor: HashMap::new(),
            breaker: CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
        };
        let delivery = cap.queues[&0].delivery.clone();
        let slots: Vec<_> = (0..16)
            .map(|_| cap.reserve_boundary().unwrap().unwrap())
            .collect();
        let pending = cap
            .change(vec![0], AskedAt::default(), false)
            .unwrap()
            .unwrap();
        assert_eq!(
            cap.change(vec![99], AskedAt::default(), false).unwrap(),
            Some(vec![99])
        );
        assert!(cap.changes.is_empty());
        assert_eq!(cap.active, [0]);
        assert!(!delivery.retired.load(Ordering::Acquire));
        drop(slots);
        assert_eq!(
            cap.change(pending, AskedAt::default(), false).unwrap(),
            None
        );
        assert_eq!(
            cap.change(vec![99], AskedAt::default(), false).unwrap(),
            None
        );
        let applied = input.boundaries.try_recv().unwrap();
        assert_eq!(applied.cause, MonitorChangeCause::Applied);
        assert_eq!(applied.ids, [0]);
        let rejected = input.boundaries.try_recv().unwrap();
        assert_eq!(rejected.cause, MonitorChangeCause::Rejected);
        assert_eq!(rejected.code, Some(ErrorCode::ProtocolMismatch));
        assert_eq!(rejected.ids, [0]);
        assert!(!delivery.retired.load(Ordering::Acquire));
        drop(input);
        assert!(cap.change(vec![0], AskedAt::default(), false).is_err());
    }

    fn command(command: ControlCommand) -> CaptureCommand {
        CaptureCommand {
            command,
            asked: AskedAt::default(),
        }
    }

    fn pending(sequence: u64, key: bool) -> PendingFrame {
        let mut source = MockFrameSource::new(16, 16);
        source.select_monitor(0).unwrap();
        let mut image = source.capture_frame(0).unwrap().unwrap();
        image.sequence = sequence;
        image.dirty_rects = vec![RectHint {
            x: sequence as u32,
            y: 0,
            width: 1,
            height: 1,
        }];
        PendingFrame {
            frame: CapturedFrame::Raw(image),
            key,
            capture_us: 8,
            profile: QualityProfile::SharpText,
            fps: 30,
            coalesced_span: 0,
            idle_at: None,
            origin: Origin::default(),
        }
    }

    #[test]
    fn hevc_vendor_opt_in_keeps_both_negotiation_and_runtime_codec_gates() {
        use tailnet_desk_capture::GpuVendor;

        for vendor in [GpuVendor::Amd, GpuVendor::Nvidia, GpuVendor::Intel] {
            assert!(HOST_GPU_POLICY.allows_vendor(vendor));
            assert!(HOST_GPU_POLICY.allows_gpu_h264(vendor));
        }
        let basic = GpuVendor::Other(0x1414);
        assert!(!HOST_GPU_POLICY.allows_vendor(basic));
        assert!(!HOST_GPU_POLICY.allows_gpu_h264(basic));

        // Without videoHevc, including when host opt-in is off, use the
        // existing v1.1 encoder. No GPU HEVC ladder is even constructed.
        let slot = |sequence| Arc::new(Mutex::new(Some(pending(sequence, true))));
        let mut legacy = Encoders::default();
        assert!(legacy.encode(slot(1), true).unwrap().is_some());
        assert!(legacy.gpu_ladders.is_empty());

        let control =
            Arc::new(CodecControl::new(true, None, Instant::now()).with_host_verified(|| true));
        let mut encoders = Encoders::new(
            true,
            true,
            CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
            control.clone(),
        );
        assert!(encoders.encode(slot(1), true).unwrap().is_some());
        assert_eq!(encoders.gpu_ladders[&0].1.viewer_codecs(), (true, true));
        control.downgrade_session();
        assert!(encoders.encode(slot(2), true).unwrap().is_some());
        assert_eq!(encoders.gpu_ladders[&0].1.viewer_codecs(), (false, true));
    }

    #[test]
    fn unverified_host_serves_h264_and_upgrades_the_same_session_with_a_keyframe() {
        use tailnet_desk_protocol::{decode_video_frame, CodecFailReason};
        static VERIFIED: AtomicBool = AtomicBool::new(false);

        let now = Instant::now();
        let control = Arc::new(
            CodecControl::new(true, None, now)
                .with_host_verified(|| VERIFIED.load(Ordering::Acquire)),
        );
        let mut encoders = Encoders::new(
            true,
            true,
            CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
            control.clone(),
        );
        let slot = |seq, key| Arc::new(Mutex::new(Some(pending(seq, key))));
        for seq in 1..=2 {
            assert!(encoders
                .encode(slot(seq, seq == 1), true)
                .unwrap()
                .is_some());
        }
        assert!(
            encoders.gpu_ladders.is_empty(),
            "no GPU work while unverified"
        );
        // A viewer that cannot decode H.264 either still gets lossless tiles.
        control.on_feedback(now, 0, VideoCodec::H264AnnexB, CodecFailReason::DecodeError);
        assert!(encoders.encode(slot(3, false), true).unwrap().is_some());
        assert!(encoders.monitor_locked_h264.contains(&0));

        VERIFIED.store(true, Ordering::Release);
        let (_, packets, ..) = encoders.encode(slot(4, false), true).unwrap().unwrap();
        let (frame, _) = decode_video_frame(&packets[0], true).unwrap();
        assert!(frame.is_keyframe, "the encoder switch must be decodable");
        assert_eq!(frame.sequence, 4);
        assert!(encoders.encoders.is_empty());
        assert_eq!(encoders.gpu_ladders[&0].1.viewer_codecs(), (true, false));
    }

    #[test]
    fn explicit_hevc_retry_unlocks_monitors_even_when_the_ladder_is_recreated() {
        use tailnet_desk_protocol::{CodecFailReason, PreferenceOutcome, VideoCodecPreference};

        let now = Instant::now();
        let control = Arc::new(CodecControl::new(true, None, now).with_host_verified(|| true));
        let mut encoders = Encoders::new(
            true,
            true,
            CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
            control.clone(),
        );
        let slot = |seq| Arc::new(Mutex::new(Some(pending(seq, true))));
        control.on_feedback(now, 0, VideoCodec::HevcAnnexB, CodecFailReason::DecodeError);
        assert_eq!(
            control.on_preference(now, VideoCodecPreference::H264),
            Some(PreferenceOutcome::Applied)
        );
        encoders.encode(slot(1), true).unwrap();
        assert!(encoders.monitor_locked_hevc.contains(&0));
        assert_eq!(encoders.gpu_ladders[&0].1.viewer_codecs(), (false, true));

        encoders.gpu_ladders.remove(&0);
        assert_eq!(
            control.on_preference(now + Duration::from_secs(61), VideoCodecPreference::Hevc),
            Some(PreferenceOutcome::Applied)
        );
        encoders.encode(slot(2), true).unwrap();
        assert!(encoders.monitor_locked_hevc.is_empty());
        assert_eq!(encoders.gpu_ladders[&0].1.viewer_codecs(), (true, true));
    }

    #[test]
    fn picture_idle_media_epoch_rebases_the_live_encoder_without_forcing_a_key() {
        let mut encoders = Encoders::default();
        let mut assembler = tailnet_desk_protocol::MultiMonitorChunkAssembler::default();
        for sequence in 1..=3 {
            encoders.combined_epoch = combined_video_epoch(0, if sequence == 1 { 1 } else { 3 });
            let slot = Arc::new(Mutex::new(Some(pending(sequence, sequence == 1))));
            let (id, packets, ..) = encoders.encode(slot, true).unwrap().unwrap();
            assert_eq!(encoders.encoders[&id].2, encoders.combined_epoch);
            let mut frame = None;
            for packet in packets {
                frame = assembler.push_wire_frame(&packet).unwrap();
            }
            assert_eq!(frame.unwrap().is_keyframe, sequence == 1);
        }
    }

    #[test]
    fn picture_idle_survives_refusal_and_replacement_once() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut q = FrameQueue::default();
        let start = Duration::ZERO;
        let idle = Duration::from_secs(5);
        assert!(!q.observe_unchanged(start));
        assert!(q.push(&tx, pending(1, true)).unwrap());
        assert!(!q.observe_unchanged(start));
        assert!(!q.observe_unchanged(idle));
        assert!(!q.unchanged);
        assert!(!q.push(&tx, pending(2, false)).unwrap());
        let take = |rx: &mut mpsc::Receiver<QueuedSnapshot>| {
            let slot = rx.try_recv().unwrap().slot;
            let frame = slot.lock().unwrap().take().unwrap();
            frame.idle_at
        };
        assert_eq!(take(&mut rx), None);
        assert!(!q.observe_unchanged(start));
        assert!(q.observe_unchanged(idle));
        let permit = tx.try_reserve().unwrap();
        assert!(!q.push(&tx, pending(2, false)).unwrap());
        drop(permit);
        assert!(q.push(&tx, pending(3, false)).unwrap());
        assert!(!q.observe_unchanged(Duration::from_secs(6)));
        assert!(!q.observe_unchanged(Duration::from_secs(7)));
        assert!(q.push(&tx, pending(4, false)).unwrap());
        assert_eq!(take(&mut rx), Some(idle));
        assert!(q.push(&tx, pending(5, false)).unwrap());
        assert!(!q.observe_unchanged(Duration::from_secs(8)));
        assert!(!q.observe_unchanged(Duration::from_secs(9)));
        assert!(q.push(&tx, pending(6, false)).unwrap());
        assert_eq!(take(&mut rx), None);
    }

    #[test]
    fn saturated_queue_replaces_only_its_own_pending_delta_and_keeps_damage() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut q = FrameQueue::default();
        assert!(q.push(&tx, pending(1, false)).unwrap());
        assert_eq!(tx.capacity(), 0);
        assert!(q.can_coalesce(0));
        assert!(!q.can_coalesce(1));
        assert!(q.push(&tx, pending(2, false)).unwrap());
        let slot = rx.try_recv().unwrap().slot;
        let CapturedFrame::Raw(latest) = slot.lock().unwrap().take().unwrap().frame else {
            panic!("expected Raw frame");
        };
        assert_eq!(latest.sequence, 2);
        assert_eq!(latest.dirty_rects.len(), 2);
        assert!(!q.can_coalesce(0));
        assert!(q.push(&tx, pending(3, true)).unwrap());
        assert!(!q.can_coalesce(0));
        assert!(!q.push(&tx, pending(4, false)).unwrap());
        assert!(
            rx.try_recv()
                .unwrap()
                .slot
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .key
        );
    }

    #[tokio::test]
    async fn privacy_discards_stale_capture_and_stops_blocked_writes() {
        use tokio::io::AsyncReadExt;
        let gate = open_test_gate();
        let initial_media_epoch = gate.media_epoch();
        let (tx, mut rx) = mpsc::channel(2);
        let mut q = FrameQueue {
            generation: gate.generation(),
            media_epoch: initial_media_epoch,
            epoch: 0,
            pending: Vec::new(),
            unchanged: false,
            idle_at: None,
            delivery: Arc::default(),
        };
        assert!(q.push(&tx, pending(1, true)).unwrap());
        gate.set(true);
        let (state, _) = watch::channel(Arc::new(SessionSnapshot::initial(
            MockFrameSource::new(16, 16).list_monitors().unwrap(),
            false,
        )));
        let mut encoders = Encoders::default();
        let (mut out, mut reader) = tokio::io::duplex(1);
        assert!(
            !write_private_frame(&mut out, b"x", &gate, 0, Some(initial_media_epoch), false)
                .await
                .unwrap()
        );
        gate.set(false);
        assert!(
            !write_private_frame(&mut out, b"x", &gate, 0, Some(initial_media_epoch), false)
                .await
                .unwrap()
        );
        let resumed_media_epoch = gate.media_epoch();
        let mut fresh = FrameQueue {
            generation: gate.generation(),
            media_epoch: resumed_media_epoch,
            epoch: 0,
            pending: Vec::new(),
            unchanged: false,
            idle_at: None,
            delivery: Arc::default(),
        };
        fresh.push(&tx, pending(2, true)).unwrap();
        let batch = encoders
            .next(&mut rx, true, state.subscribe(), &gate)
            .await
            .unwrap();
        assert_eq!(batch.generation, gate.generation());
        assert_eq!(batch.media_epoch, resumed_media_epoch);
        assert_eq!(encoders.sequences[&0], 1);
        out.write_all(b"a").await.unwrap();
        let (sent, ()) = tokio::join!(biased;
            write_private_frame(&mut out, b"b", &gate, gate.generation(), Some(resumed_media_epoch), false),
            async { gate.set(true); }
        );
        assert_eq!(sent, Ok(false));
        drop(out);
        let mut received = vec![];
        reader.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, b"a");
    }

    #[tokio::test]
    async fn winlogon_transition_blocks_pre_write_and_flushes_gpu_ladder_epoch() {
        use tokio::io::AsyncReadExt;
        let gate = open_test_gate();
        let ep1 = gate.media_epoch();
        let (mut out, mut reader) = tokio::io::duplex(1);
        out.write_all(b"a").await.unwrap();
        // Transition to Winlogon without UAC while a write is blocked: MediaGate
        // wakes write_private_frame and rejects the write without leaking bytes.
        let (sent, ()) = tokio::join!(biased;
            write_private_frame(&mut out, b"b", &gate, gate.generation(), Some(ep1), false),
            async { gate.sync_desktop(DesktopKind::Winlogon, false, false); }
        );
        assert_eq!(sent, Ok(false));
        drop(out);
        let mut received = vec![];
        reader.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, b"a");

        // On a negotiated HEVC session, MediaGate transition flushes GpuLadderEncoder epoch.
        let gate = open_test_gate();
        let (tx, mut rx) = mpsc::channel(2);
        let snap = Arc::new(SessionSnapshot::initial(
            MockFrameSource::new(16, 16).list_monitors().unwrap(),
            false,
        ));
        let (state, _) = watch::channel(snap.clone());
        let codec_ctrl =
            Arc::new(CodecControl::new(true, None, Instant::now()).with_host_verified(|| true));
        let mut encoders = Encoders::new(
            true,
            true,
            CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
            codec_ctrl,
        );
        let ep_before = gate.media_epoch();
        let mut q1 = FrameQueue {
            generation: gate.generation(),
            media_epoch: ep_before,
            epoch: 0,
            pending: Vec::new(),
            unchanged: false,
            idle_at: None,
            delivery: Arc::default(),
        };
        q1.push(&tx, pending(1, true)).unwrap();
        let _b1 = encoders
            .next(&mut rx, true, state.subscribe(), &gate)
            .await
            .unwrap();
        let ladder_epoch_before = encoders.gpu_ladders[&0].1.epoch();
        assert_eq!(ladder_epoch_before, combined_video_epoch(0, ep_before));

        // Simulate Winlogon -> back to Default: epoch advances, old queued frame is
        // discarded and GpuLadderEncoder::flush_epoch is invoked on the new epoch.
        gate.sync_desktop(DesktopKind::Winlogon, false, false);
        let ep_after = gate.sync_desktop(DesktopKind::Default, false, false);
        assert!(ep_after > ep_before);
        let mut stale_q = FrameQueue {
            generation: gate.generation(),
            media_epoch: ep_before,
            epoch: 0,
            pending: Vec::new(),
            unchanged: false,
            idle_at: None,
            delivery: Arc::default(),
        };
        stale_q.push(&tx, pending(2, true)).unwrap();
        let mut fresh_q = FrameQueue {
            generation: gate.generation(),
            media_epoch: ep_after,
            epoch: 0,
            pending: Vec::new(),
            unchanged: false,
            idle_at: None,
            delivery: Arc::default(),
        };
        fresh_q.push(&tx, pending(3, false)).unwrap();
        let b2 = encoders
            .next(&mut rx, true, state.subscribe(), &gate)
            .await
            .unwrap();
        assert_eq!(b2.media_epoch, ep_after);
        assert_eq!(
            encoders.gpu_ladders[&0].1.epoch(),
            combined_video_epoch(0, ep_after)
        );
        // Stale frame #2 was discarded, so monitor 0 sequence advanced only once (1 -> 2).
        assert_eq!(encoders.sequences[&0], 2);
    }

    #[tokio::test]
    async fn paused_reconnect_announces_privacy_before_any_pixels() {
        use super::super::session::{clipboard_fixture, read_packet};
        use tailnet_desk_protocol::{
            decode_wire_message, EXT_DESKTOP_STATE, EXT_HOST_PRIVACY_PAUSE,
        };
        let (mut shared, dir) = clipboard_fixture();
        shared
            .extensions
            .extend([EXT_DESKTOP_STATE.into(), EXT_HOST_PRIVACY_PAUSE.into()]);
        let shared = Arc::new(shared);
        shared.privacy.set(true);
        let (tx, rx) = video_channel();
        let mut q = FrameQueue::default();
        q.push(&tx.frames, pending(1, true)).unwrap();
        let (state, _) = watch::channel(Arc::new(SessionSnapshot::initial(
            MockFrameSource::new(16, 16).list_monitors().unwrap(),
            false,
        )));
        let (_responses, responses) = mpsc::channel(1);
        let (_clips, clips) = mpsc::channel(1);
        let (mut out, mut reader) = tokio::io::duplex(4096);
        let run = write_session_packets(
            &mut out,
            rx,
            responses,
            shared.clone(),
            state,
            true,
            true,
            clips,
            None,
        );
        let check = async {
            let wire = read_packet(&mut reader, 4096).await.unwrap();
            assert!(matches!(
                decode_wire_message(&wire).unwrap().0,
                WireMessage::HostPrivacyState { paused: true, .. }
            ));
            shared.privacy.set(false);
            loop {
                let wire = read_packet(&mut reader, 4096).await.unwrap();
                match decode_wire_message(&wire).unwrap().0 {
                    WireMessage::Pong { .. } => continue,
                    WireMessage::HostPrivacyState { paused: false, .. } => break,
                    _ => panic!("Unexpected data during pause"),
                }
            }
        };
        tokio::select! {
            result=run=>panic!("Writer stopped: {result:?}"),
            result=timeout(Duration::from_secs(2),check)=>result.unwrap(),
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn lookahead_keeps_capture_measurement_and_obeys_epoch_and_retirement() {
        let gate = open_test_gate();
        let (tx, mut rx) = mpsc::channel(1);
        let mut q = FrameQueue {
            generation: gate.generation(),
            media_epoch: gate.media_epoch(),
            epoch: 0,
            pending: Vec::new(),
            unchanged: false,
            idle_at: None,
            delivery: Arc::default(),
        };
        let (state, _) = watch::channel(Arc::new(SessionSnapshot::initial(
            MockFrameSource::new(16, 16).list_monitors().unwrap(),
            false,
        )));
        let mut encoders = Encoders::default();
        assert!(q.push(&tx, pending(1, true)).unwrap());
        let mut batch = encoders
            .next(&mut rx, true, state.subscribe(), &gate)
            .await
            .unwrap();
        assert_eq!(batch.sample.capture_us, 8);
        assert!(batch.next(1).is_none());
        drop(q);
        assert!(batch.next(0).is_none());
        assert!(batch.into_pending().is_none());
        // Non-HEVC sessions use the legacy AdaptiveEncoder path exclusively.
        assert!(encoders.gpu_ladders.is_empty());
        assert!(encoders.encoders.contains_key(&0));
    }

    #[test]
    fn ladder_mapping_fail_closed_hevc_and_keyframe_only_codec_transitions() {
        use tailnet_desk_protocol::decode_video_frame;
        let hevc_bs = EncodedOutput::Bitstream(EncodedBitstream {
            codec: OutputCodec::Hevc,
            is_keyframe: true,
            payload: vec![0, 0, 0, 1, 0x40, 0x01, 0xAA],
            visible_width: 1920,
            visible_height: 1080,
            coded_width: 1920,
            coded_height: 1088,
            epoch: 3,
            hardware: true,
        });
        let hevc_frame = output_to_encoded_frame(hevc_bs, 7, 2, 1234);
        assert_eq!(hevc_frame.codec, VideoCodec::HevcAnnexB);
        assert_eq!(hevc_frame.width, 1920);
        assert_eq!(hevc_frame.height, 1080);
        assert!(hevc_frame.is_keyframe);

        // Fail-Closed: unnegotiated session rejects HevcAnnexB.
        let mut last = None;
        assert!(serialize_ladder_frame(&hevc_frame, false, 16 * 1024, true, &mut last).is_err());
        assert_eq!(last, None);

        // Negotiated session emits HevcAnnexB decodable only with hevc_negotiated=true.
        let packets =
            serialize_ladder_frame(&hevc_frame, true, 16 * 1024, true, &mut last).unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(last, Some(VideoCodec::HevcAnnexB));
        assert!(decode_video_frame(&packets[0], false).is_err());
        let (decoded, _) = decode_video_frame(&packets[0], true).unwrap();
        assert_eq!(decoded.codec, VideoCodec::HevcAnnexB);
        assert_eq!(decoded.sequence, 7);

        // Codec transition on a non-keyframe MUST be rejected.
        let h264_delta = output_to_encoded_frame(
            EncodedOutput::Bitstream(EncodedBitstream {
                codec: OutputCodec::H264,
                is_keyframe: false,
                payload: vec![0, 0, 0, 1, 0x41, 0xBB],
                visible_width: 1920,
                visible_height: 1080,
                coded_width: 1920,
                coded_height: 1088,
                epoch: 3,
                hardware: true,
            }),
            8,
            2,
            1250,
        );
        assert!(serialize_ladder_frame(&h264_delta, true, 16 * 1024, true, &mut last).is_err());
        assert_eq!(last, Some(VideoCodec::HevcAnnexB));

        // Same transition on a keyframe succeeds.
        let mut h264_key = h264_delta;
        h264_key.is_keyframe = true;
        let packets = serialize_ladder_frame(&h264_key, true, 16 * 1024, true, &mut last).unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(last, Some(VideoCodec::H264AnnexB));
    }

    #[test]
    fn shared_hevc_budget_exhaustion_downgrades_session_codec_control() {
        let codec_ctrl =
            Arc::new(CodecControl::new(true, None, Instant::now()).with_host_verified(|| true));
        let mut encoders = Encoders::new(
            true,
            true,
            CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
            codec_ctrl.clone(),
        );
        // Simulate 2 distinct monitors exhausting HEVC within 10s in shared budget.
        let now = Instant::now();
        {
            let mut budget = encoders.shared_budget.lock().unwrap();
            assert!(!budget.record_resource_exhaustion(0, now));
            assert!(budget.record_resource_exhaustion(1, now + Duration::from_secs(2)));
        }
        // Encoding the next frame observes the downgraded shared budget and pins
        // session CodecControl (and ResumeTicket state) to H.264.
        let mut p = pending(1, true);
        p.fps = 120; // also exercises 60fps clamp path
        let slot = Arc::new(Mutex::new(Some(p)));
        let out = encoders.encode(slot, true).unwrap();
        assert!(out.is_some());
        assert!(!codec_ctrl.hevc_allowed());
        assert!(codec_ctrl.resume_state().hevc_locked_out);
        assert_eq!(encoders.gpu_ladders[&0].1.viewer_codecs(), (false, true));
    }

    /// Mock writer that accepts at most `first_chunk` bytes on its first poll
    /// (simulating a partial TNDK frame write when `first_chunk > 0`, or an
    /// immediately blocked socket when `first_chunk == 0`), then parks until
    /// woken so a concurrent epoch/privacy transition can be triggered mid-frame.
    struct PartialThenParkWriter {
        first_chunk: usize,
        written: Vec<u8>,
        polls: usize,
        parked: Arc<Mutex<Option<std::task::Waker>>>,
    }

    impl AsyncWrite for PartialThenParkWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.polls += 1;
            if self.polls == 1 && self.first_chunk > 0 {
                let n = self.first_chunk.min(buf.len());
                self.written.extend_from_slice(&buf[..n]);
                return std::task::Poll::Ready(Ok(n));
            }
            if (self.first_chunk == 0 && self.polls == 1)
                || (self.first_chunk > 0 && self.polls == 2)
            {
                *self.parked.lock().unwrap() = Some(cx.waker().clone());
                return std::task::Poll::Pending;
            }
            self.written.extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn service_write_private_frame_aborts_transport_on_partial_write_during_epoch_or_privacy_switch(
    ) {
        use tailnet_desk_protocol::recovery::is_transient_error;
        let frame = EncodedFrame {
            sequence: 1,
            monitor_id: 0,
            width: 16,
            height: 16,
            timestamp_ms: 100,
            codec: VideoCodec::H264AnnexB,
            is_keyframe: true,
            rects: vec![],
            payload: vec![0, 0, 0, 1, 0x65, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x11],
        };
        let wire = encode_video_frame(&frame, false).unwrap();
        assert!(wire.len() > 24);

        // 1) offset == 0 when epoch advances (Winlogon without UAC): cleanly drops frame, 0 bytes written.
        let gate = open_test_gate();
        let gen0 = gate.generation();
        let ep0 = gate.media_epoch();
        let parked = Arc::new(Mutex::new(None));
        let mut writer = PartialThenParkWriter {
            first_chunk: 0,
            written: Vec::new(),
            polls: 0,
            parked: parked.clone(),
        };
        let (res, ()) = tokio::join!(biased;
            write_private_frame(&mut writer, &wire, &gate, gen0, Some(ep0), true),
            async {
                while parked.lock().unwrap().is_none() {
                    tokio::task::yield_now().await;
                }
                gate.sync_desktop(DesktopKind::Winlogon, false, false);
                parked.lock().unwrap().take().unwrap().wake();
            }
        );
        assert_eq!(res, Ok(false));
        assert!(writer.written.is_empty());

        // 2) offset > 0 during privacy pause, desktop/epoch transition, and media close:
        //    MUST return transient Err("Frame send failed") so the transport closes
        //    immediately instead of emitting truncated/spliced TNDK framing.
        for mode in ["privacy_pause", "epoch_transition", "close_media"] {
            let gate = open_test_gate();
            let gen_cur = gate.generation();
            let ep_cur = gate.media_epoch();
            let parked = Arc::new(Mutex::new(None));
            let partial_len = 20usize;
            let mut writer = PartialThenParkWriter {
                first_chunk: partial_len,
                written: Vec::new(),
                polls: 0,
                parked: parked.clone(),
            };
            let (res, ()) = tokio::join!(biased;
                write_private_frame(&mut writer, &wire, &gate, gen_cur, Some(ep_cur), true),
                async {
                    while parked.lock().unwrap().is_none() {
                        tokio::task::yield_now().await;
                    }
                    match mode {
                        "privacy_pause" => gate.set(true),
                        "epoch_transition" => {
                            gate.sync_desktop(DesktopKind::Winlogon, false, false);
                        }
                        "close_media" => {
                            gate.close_media();
                        }
                        _ => unreachable!(),
                    }
                    parked.lock().unwrap().take().unwrap().wake();
                }
            );
            let err = res.expect_err("partial frame write must fail transport on gate switch");
            assert_eq!(err, "Frame send failed", "mode={mode}");
            assert!(
                is_transient_error(&err),
                "mode={mode} must trigger clean resume"
            );
            assert_eq!(
                writer.written,
                &wire[..partial_len],
                "mode={mode}: zero post-transition bytes may reach the socket"
            );
        }
    }

    #[tokio::test]
    async fn write_gated_frame_exits_immediately_when_watch_sender_drops() {
        let payload = b"TNDK-test-gated-frame-payload-0123456789";

        // 1) offset == 0: dropping watch::Sender returns Ok(false) immediately (no 5s spin).
        let (tx, mut rx) = watch::channel(0u32);
        let parked = Arc::new(Mutex::new(None));
        let mut writer = PartialThenParkWriter {
            first_chunk: 0,
            written: Vec::new(),
            polls: 0,
            parked: parked.clone(),
        };
        let (res, ()) = timeout(Duration::from_millis(500), async {
            tokio::join!(biased;
                write_gated_frame(&mut writer, payload, &mut rx, || true, || true, true),
                async {
                    while parked.lock().unwrap().is_none() {
                        tokio::task::yield_now().await;
                    }
                    drop(tx);
                }
            )
        })
        .await
        .expect("dropped watch sender must not spin until 5s timeout");
        assert_eq!(res, Ok(false));
        assert!(writer.written.is_empty());

        // 2) offset > 0: dropping watch::Sender returns Err("Frame send failed") immediately.
        let (tx, mut rx) = watch::channel(0u32);
        let parked = Arc::new(Mutex::new(None));
        let partial_len = 16usize;
        let mut writer = PartialThenParkWriter {
            first_chunk: partial_len,
            written: Vec::new(),
            polls: 0,
            parked: parked.clone(),
        };
        let (res, ()) = timeout(Duration::from_millis(500), async {
            tokio::join!(biased;
                write_gated_frame(&mut writer, payload, &mut rx, || true, || true, true),
                async {
                    while parked.lock().unwrap().is_none() {
                        tokio::task::yield_now().await;
                    }
                    drop(tx);
                }
            )
        })
        .await
        .expect("dropped watch sender must not spin on partial write");
        assert_eq!(res, Err("Frame send failed".into()));
        assert_eq!(writer.written, &payload[..partial_len]);
    }

    #[test]
    fn gpu_device_generation_change_on_same_luid_triggers_ladder_replacement() {
        let luid = AdapterLuid::new(0, 0x10d85);
        let gen1 = Some(GpuDeviceIdentity {
            luid,
            generation: 1,
        });
        let gen2 = Some(GpuDeviceIdentity {
            luid,
            generation: 2,
        });
        assert!(ladder_needs_replace(None, None));
        assert!(ladder_needs_replace(None, gen1));
        assert!(ladder_needs_replace(Some(None), gen1));
        assert!(!ladder_needs_replace(Some(gen1), gen1));
        // Raw fallback frame on an existing GPU ladder must not tear down the GPU ladder.
        assert!(!ladder_needs_replace(Some(gen1), None));
        // DXGI reopen() on the SAME AdapterLuid with a new ID3D11Device generation MUST replace!
        assert!(
            ladder_needs_replace(Some(gen1), gen2),
            "same AdapterLuid with bumped GpuDevice generation must replace GpuLadderEncoder"
        );
    }

    #[test]
    fn recoverable_encode_errors_drop_frame_reset_encoder_and_request_keyframe() {
        for err in [
            CaptureError::AccessLost,
            CaptureError::DesktopSwitchAccessLost,
            CaptureError::DisplayModeChanged,
            CaptureError::Backend("GPU frame texture belongs to a different D3D11 device".into()),
            CaptureError::EncodeFailed("transient MFT error".into()),
        ] {
            assert!(is_recoverable_encode_error(&err), "must recover from {err}");
        }

        // Exercise both legacy and HEVC ladder paths with an invalid frame (bad stride/buffer)
        // that triggers `CaptureError::EncodeFailed` inside the encoder.
        for hevc in [false, true] {
            let refresh = CaptureRefresh::for_test();
            let control =
                Arc::new(CodecControl::new(hevc, None, Instant::now()).with_host_verified(|| true));
            let mut encoders = Encoders::new(
                hevc,
                true,
                CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
                control,
            )
            .with_refresh(Some(refresh.clone()));

            // 1) Seed healthy encoder on frame 1.
            let ok1 = Arc::new(Mutex::new(Some(pending(1, true))));
            assert!(encoders.encode(ok1, true).unwrap().is_some());
            assert_eq!(encoders.sequences[&0], 1);

            // 2) Inject malformed RawFrame -> CaptureError::EncodeFailed must be absorbed
            //    as Ok(None) (not fatal Err), reset the monitor encoder, preserve sequence=1,
            //    and ask for a new picture of this monitor only.
            let mut bad = pending(2, false);
            if let CapturedFrame::Raw(ref mut raw) = bad.frame {
                raw.bgra.clear(); // invalid buffer -> CaptureError::EncodeFailed
            }
            let bad_slot = Arc::new(Mutex::new(Some(bad)));
            assert!(
                encoders.encode(bad_slot, true).unwrap().is_none(),
                "recoverable encode error must drop frame without failing session (hevc={hevc})"
            );
            assert_eq!(
                encoders.sequences[&0], 1,
                "failed frame must not advance wire sequence"
            );
            assert!(encoders.force_keyframe.contains(&0));
            assert!(!refresh.keyframe.load(Ordering::Acquire));
            let failed = refresh.failed.lock().unwrap().clone();
            assert_eq!(failed, HashMap::from([(0, false)]));
            if hevc {
                assert!(!encoders.gpu_ladders.contains_key(&0));
            } else {
                assert!(!encoders.encoders.contains_key(&0));
            }

            // 3) Next valid frame (even marked delta key=false) recovers cleanly as sequence=2.
            let ok2 = Arc::new(Mutex::new(Some(pending(3, false))));
            assert!(encoders.encode(ok2, true).unwrap().is_some());
            assert_eq!(encoders.sequences[&0], 2);
            assert!(!encoders.force_keyframe.contains(&0));
        }
    }

    #[test]
    fn keyframes_that_are_asked_for_in_a_row_are_joined() {
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        let both = [1, 2];
        let mut asked = AskedKeys::default();
        asked.waiting.extend(both);
        let mut first = asked.due(&both, now);
        first.sort_unstable();
        assert_eq!(first, both, "nobody waits for the first one");
        asked.sent(1, now);
        asked.sent(2, at(200));
        let sent = |asked: &mut AskedKeys, ms| {
            asked.waiting.extend(both);
            asked.due(&both, at(ms))
        };
        for ms in 0..250 {
            assert!(sent(&mut asked, ms).is_empty());
        }
        assert_eq!(sent(&mut asked, 250), [1]);
        asked.sent(1, at(250));
        // The request is not forgotten when nobody asks again.
        assert!(asked.due(&both, at(449)).is_empty());
        assert_eq!(asked.due(&both, at(450)), [2]);
        asked.sent(2, at(450));
        assert!(asked.due(&both, at(900)).is_empty());
        // A monitor that is not shown any more leaves nothing behind.
        asked.waiting.insert(2);
        assert!(asked.due(&[1], at(900)).is_empty());
        assert!(asked.waiting.is_empty());
        assert_eq!(asked.last.len(), 1);
    }

    #[test]
    fn a_picture_that_cannot_be_sent_pauses_the_gpu_of_its_monitor() {
        let refresh = CaptureRefresh::for_test();
        let mut encoders = Encoders::default().with_refresh(Some(refresh.clone()));
        let full = CaptureError::TexturesUnavailable("test".into());
        encoders.recover_after_encode_error(1, true, &full);
        encoders.recover_after_encode_error(2, false, &full);
        encoders.recover_after_encode_error(3, true, &CaptureError::AccessLost);
        assert!(!refresh.keyframe.load(Ordering::Acquire));

        let (output, _input) = video_channel();
        let mut cap = CaptureLoop {
            source: MultiMonitorCaptureManager::new().unwrap(),
            output,
            active: vec![0, 1, 2, 3],
            queues: HashMap::new(),
            keys: HashSet::new(),
            asked: AskedKeys::default(),
            retry: HashMap::new(),
            retry_failures: HashMap::new(),
            gpu_faults: GpuCaptureFaults::default(),
            changes: VecDeque::new(),
            epoch: 1,
            media_epoch: 1,
            ready: true,
            ready_defer_since: None,
            layout: Vec::new(),
            desktop: DesktopKind::Default,
            tagged: true,
            allow_uac: false,
            codec: Arc::new(CodecControl::new(true, None, Instant::now())),
            cursor_state_negotiated: false,
            published_cursor: HashMap::new(),
            breaker: CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
        };
        let now = Instant::now();
        cap.pictures_failed(&refresh.failed, now);
        let paused = |cap: &CaptureLoop, at| [0, 1, 2, 3].map(|id| cap.gpu_faults.paused(id, at));
        assert_eq!(paused(&cap, now), [false, true, false, false]);
        assert_eq!(paused(&cap, now + GPU_CAPTURE_PAUSE), [false; 4]);
        assert_eq!(cap.asked.waiting, HashSet::from([1, 2, 3]));
        assert!(refresh.failed.lock().unwrap().is_empty());
    }

    #[test]
    fn one_keyframe_is_enough_after_an_encode_error() {
        let encode = |encoders: &mut Encoders, sequence, key| {
            let mut frame = pending(sequence, key);
            frame.profile = QualityProfile::SharpText;
            let slot = Arc::new(Mutex::new(Some(frame)));
            let (_, packets, ..) = encoders.encode(slot, false).unwrap().unwrap();
            let (frame, _) = tailnet_desk_protocol::decode_encoded_frame(&packets[0]).unwrap();
            frame.is_keyframe
        };
        for hevc in [false, true] {
            let control =
                Arc::new(CodecControl::new(hevc, None, Instant::now()).with_host_verified(|| true));
            let mut encoders = Encoders::new(
                hevc,
                true,
                CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
                control,
            );
            assert!(encode(&mut encoders, 1, true));
            encoders.recover_after_encode_error(
                0,
                false,
                &CaptureError::EncodeFailed("test".into()),
            );
            // The capture loop answers the recovery with a keyframe of its own.
            assert!(encode(&mut encoders, 2, true));
            assert!(
                !encode(&mut encoders, 3, false),
                "a second full picture (hevc={hevc})"
            );
        }
    }

    #[tokio::test]
    async fn multi_chunk_tagged_frame_completes_after_queue_retirement_without_corrupting_viewer() {
        use super::super::session::{clipboard_fixture, read_packet};
        use tailnet_desk_protocol::{MultiMonitorChunkAssembler, EXT_MULTI_MONITOR_STREAM};

        let (mut shared, dir) = clipboard_fixture();
        shared.extensions.push(EXT_MULTI_MONITOR_STREAM.into());
        let shared = Arc::new(shared);
        let monitors = MockFrameSource::new(256, 256).list_monitors().unwrap();
        let (state, _) = watch::channel(Arc::new(SessionSnapshot::initial(monitors, false)));
        let (tx, rx) = video_channel();
        let (_resp_tx, resp_rx) = mpsc::channel(4);
        let (_clip_tx, clip_rx) = mpsc::channel(1);

        // Build an incompressible >32 KiB RawFrame so tagged 16 KiB chunking produces >= 3 chunks.
        let make_noisy_frame = |seq: u64, seed: u64| {
            let (w, h) = (160u32, 160u32);
            let mut bgra = vec![0u8; (w * h * 4) as usize];
            let mut x = seed ^ 0x9e37_79b9_7f4a_7c15;
            for chunk in bgra.as_chunks_mut::<8>().0 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                chunk.copy_from_slice(&x.to_le_bytes());
            }
            PendingFrame {
                capture_us: 10,
                frame: CapturedFrame::Raw(RawFrame {
                    sequence: seq,
                    monitor_id: 0,
                    width: w,
                    height: h,
                    stride: w * 4,
                    timestamp_ms: seq,
                    bgra,
                    dirty_rects: vec![],
                    cursor: None,
                    cursor_rect: None,
                }),
                key: true,
                profile: QualityProfile::SharpText,
                fps: 30,
                coalesced_span: 0,
                idle_at: None,
                origin: Origin::default(),
            }
        };

        // Unit check on PacketBatch::next directly: once chunk 0 is marked sent,
        // retiring the FrameQueue must NOT abandon chunks 1..K-1.
        let gate = open_test_gate();
        let (ftx, mut frx) = mpsc::channel(2);
        let mut q = FrameQueue {
            generation: gate.generation(),
            media_epoch: gate.media_epoch(),
            epoch: 0,
            pending: Vec::new(),
            unchanged: false,
            idle_at: None,
            delivery: Arc::default(),
        };
        assert!(q.push(&ftx, make_noisy_frame(1, 11)).unwrap());
        let mut encoders = Encoders::default();
        let mut batch = encoders
            .next(&mut frx, true, state.subscribe(), &gate)
            .await
            .unwrap();
        assert!(
            batch.packets.len() >= 3,
            "noisy frame must span multiple 16 KiB chunks (got {})",
            batch.packets.len()
        );
        let mut assembler = MultiMonitorChunkAssembler::default();
        let chunk0 = batch.next(0).expect("chunk 0");
        batch.mark_sent();
        assert!(assembler.push_wire_frame(&chunk0).unwrap().is_none());
        // Simulate CaptureLoop::invalidate() retiring the queue mid-frame!
        drop(q);
        let mut assembled = None;
        while let Some(chunk) = batch.next(0) {
            batch.mark_sent();
            if let Some(frame) = assembler.push_wire_frame(&chunk).unwrap() {
                assembled = Some(frame);
            }
        }
        let frame1 = assembled.expect("viewer must assemble complete frame 1 after retirement");
        assert_eq!(frame1.sequence, 1);

        // Next frame on a fresh queue must assemble cleanly with NO invalid sequence error.
        let mut q2 = FrameQueue {
            generation: gate.generation(),
            media_epoch: gate.media_epoch(),
            epoch: 0,
            pending: Vec::new(),
            unchanged: false,
            idle_at: None,
            delivery: Arc::default(),
        };
        assert!(q2.push(&ftx, make_noisy_frame(2, 22)).unwrap());
        let mut batch2 = encoders
            .next(&mut frx, true, state.subscribe(), &gate)
            .await
            .unwrap();
        let mut assembled2 = None;
        while let Some(chunk) = batch2.next(0) {
            batch2.mark_sent();
            if let Some(frame) = assembler.push_wire_frame(&chunk).unwrap() {
                assembled2 = Some(frame);
            }
        }
        assert_eq!(
            assembled2.expect("frame 2 must assemble cleanly").sequence,
            2
        );

        // Also verify write_session_packets degrades clipboard cleanly when clipboard sender drops.
        drop(_clip_tx);
        let mut live_q = FrameQueue {
            generation: shared.privacy.generation(),
            media_epoch: shared.privacy.media_epoch(),
            epoch: 0,
            pending: Vec::new(),
            unchanged: false,
            idle_at: None,
            delivery: Arc::default(),
        };
        assert!(live_q.push(&tx.frames, make_noisy_frame(3, 33)).unwrap());
        let (mut out, mut reader) = tokio::io::duplex(256 * 1024);
        let writer_task = write_session_packets(
            &mut out,
            rx,
            resp_rx,
            shared.clone(),
            state,
            true,
            true,
            clip_rx,
            None,
        );
        let read_one_frame = async {
            let mut asm = MultiMonitorChunkAssembler::default();
            loop {
                let wire = read_packet(&mut reader, 64 * 1024).await.unwrap();
                if wire[6] == tailnet_desk_protocol::FrameKind::Video as u8 {
                    if let Some(frame) = asm.push_wire_frame(&wire).unwrap() {
                        return frame;
                    }
                }
            }
        };
        let frame = tokio::select! {
            res = writer_task => panic!("write_session_packets must stay alive after clipboard drop: {res:?}"),
            res = timeout(Duration::from_secs(2), read_one_frame) => res.unwrap(),
        };
        assert_eq!(frame.sequence, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn refresh_media_epoch_preserves_ready_and_tagged_change_defers_while_not_ready() {
        let (output, mut input) = video_channel();
        let monitors = vec![
            MonitorInfo {
                id: 0,
                name: "DISPLAY1".into(),
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
                is_primary: true,
                is_virtual: false,
                dpi_scale_percent: 100,
            },
            MonitorInfo {
                id: 1,
                name: "DISPLAY2".into(),
                origin_x: 1920,
                origin_y: 0,
                width: 1920,
                height: 1080,
                is_primary: false,
                is_virtual: false,
                dpi_scale_percent: 100,
            },
        ];
        let mut cap = CaptureLoop {
            source: MultiMonitorCaptureManager::new().unwrap(),
            output,
            active: vec![0],
            queues: HashMap::from([(0, FrameQueue::default())]),
            keys: HashSet::new(),
            asked: AskedKeys::default(),
            retry: HashMap::new(),
            retry_failures: HashMap::new(),
            gpu_faults: GpuCaptureFaults::default(),
            changes: VecDeque::new(),
            epoch: 1,
            media_epoch: 1,
            ready: true,
            ready_defer_since: None,
            layout: monitors,
            desktop: DesktopKind::Default,
            tagged: true,
            allow_uac: false,
            codec: Arc::new(CodecControl::new(false, None, Instant::now())),
            cursor_state_negotiated: false,
            published_cursor: HashMap::new(),
            breaker: CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
        };

        // 1) refresh_media_epoch flushes queues/keys and advances media_epoch
        //    WITHOUT wiping `ready = false`.
        let delivery = cap.queues[&0].delivery.clone();
        cap.refresh_media_epoch(2);
        assert!(cap.ready, "refresh_media_epoch must preserve cap.ready");
        assert_eq!(cap.media_epoch, 2);
        assert!(cap.queues.is_empty());
        assert!(delivery.retired.load(Ordering::Acquire));
        assert!(cap.keys.contains(&0));

        // 2) While `!ready` on a live desktop (`held == false`), a valid multi-monitor
        //    request `[0, 1]` on a `tagged == true` session MUST defer (`Ok(Some)`)
        //    rather than immediately rejecting with `CaptureUnavailable`.
        cap.invalidate(3);
        assert!(!cap.ready);
        assert_eq!(
            cap.change(vec![0, 1], AskedAt::default(), false).unwrap(),
            Some(vec![0, 1])
        );
        assert!(
            input.boundaries.try_recv().is_err(),
            "deferred change must not emit CaptureUnavailable rejection"
        );
        assert!(
            cap.changes.is_empty(),
            "deferred change must not consume rate-limit budget"
        );

        // 3) Invalid monitor ID still rejects immediately with ProtocolMismatch.
        assert_eq!(
            cap.change(vec![0, 99], AskedAt::default(), false).unwrap(),
            None
        );
        let rejected = input.boundaries.try_recv().unwrap();
        assert_eq!(rejected.cause, MonitorChangeCause::Rejected);
        assert_eq!(rejected.code, Some(ErrorCode::ProtocolMismatch));

        // 4) Held desktop rejects immediately with CaptureUnavailable instead of deferring.
        assert_eq!(
            cap.change(vec![0, 1], AskedAt::default(), true).unwrap(),
            None
        );
        let rejected = input.boundaries.try_recv().unwrap();
        assert_eq!(rejected.cause, MonitorChangeCause::Rejected);
        assert_eq!(rejected.code, Some(ErrorCode::CaptureUnavailable));

        // 5) Deferral expires after READY_DEFER_TIMEOUT if capture genuinely stays stuck.
        cap.ready_defer_since =
            Some(Instant::now() - READY_DEFER_TIMEOUT - Duration::from_millis(10));
        assert_eq!(
            cap.change(vec![0, 1], AskedAt::default(), false).unwrap(),
            None
        );
        let rejected = input.boundaries.try_recv().unwrap();
        assert_eq!(rejected.cause, MonitorChangeCause::Rejected);
        assert_eq!(rejected.code, Some(ErrorCode::CaptureUnavailable));
    }

    #[test]
    fn an_8k_monitor_is_accepted_in_every_position() {
        let screen = MockFrameSource::new(1920, 1080).list_monitors().unwrap()[0].clone();
        let layout = vec![
            MonitorInfo {
                id: 0,
                ..screen.clone()
            },
            MonitorInfo {
                id: 1,
                width: 7680,
                height: 4320,
                ..screen
            },
        ];
        for ids in [vec![0, 1], vec![1, 0]] {
            let (output, mut input) = video_channel();
            let mut cap = CaptureLoop {
                source: MultiMonitorCaptureManager::new().unwrap(),
                output,
                // Already open, so the test needs no real monitor.
                active: ids.clone(),
                queues: HashMap::new(),
                keys: HashSet::new(),
                asked: AskedKeys::default(),
                retry: HashMap::new(),
                retry_failures: HashMap::new(),
                gpu_faults: GpuCaptureFaults::default(),
                changes: VecDeque::new(),
                epoch: 1,
                media_epoch: 1,
                ready: false,
                ready_defer_since: None,
                layout: layout.clone(),
                desktop: DesktopKind::Default,
                tagged: true,
                allow_uac: false,
                codec: Arc::new(CodecControl::new(false, None, Instant::now())),
                cursor_state_negotiated: false,
                published_cursor: HashMap::new(),
                breaker: CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
            };
            let change =
                |cap: &mut CaptureLoop| cap.change(ids.clone(), AskedAt::default(), false).unwrap();
            assert_eq!(
                change(&mut cap),
                Some(ids.clone()),
                "it waits for the capture"
            );
            cap.ready = true;
            assert_eq!(change(&mut cap), None);
            let answer = input.boundaries.try_recv().unwrap();
            assert_eq!(answer.cause, MonitorChangeCause::Applied);
            assert_eq!(answer.ids, ids);
        }
    }

    #[test]
    fn a_monitor_whose_gpu_capture_keeps_failing_uses_the_cpu_for_a_while() {
        let mut faults = GpuCaptureFaults::default();
        let now = Instant::now();
        // A few failures between good frames change nothing.
        for _ in 0..3 {
            for _ in 1..MAX_GPU_CAPTURE_FAILURES {
                assert!(!faults.failed(0, now));
            }
            faults.worked(0);
        }
        for _ in 1..MAX_GPU_CAPTURE_FAILURES {
            assert!(!faults.failed(0, now) && !faults.paused(0, now));
        }
        assert!(faults.failed(0, now) && faults.paused(0, now));
        assert!(!faults.paused(1, now), "the other monitor keeps the GPU");
        // One attempt follows the pause, and only a good frame clears the count.
        let later = now + GPU_CAPTURE_PAUSE;
        assert!(!faults.paused(0, later));
        assert!(faults.failed(0, later) && faults.paused(0, later));
        faults.worked(0);
        assert!(!faults.paused(0, later) && !faults.failed(0, later));
    }

    /// `active` monitors that are never opened, for the commands alone.
    fn closed_loop(active: Vec<u32>, output: CaptureTx) -> (CaptureLoop, VideoBridge) {
        let monitors = MockFrameSource::new(16, 16).list_monitors().unwrap();
        let initial = SessionSnapshot::initial(monitors.clone(), false);
        let bridge = VideoBridge {
            privacy: open_test_gate(),
            // Held, so that the request does not wake the display of this PC.
            scope_held: Arc::new(AtomicBool::new(true)),
            snapshot: watch::channel(Arc::new(initial)).0,
            layouts: watch::channel(monitors.clone()).0,
        };
        let cap = CaptureLoop {
            source: MultiMonitorCaptureManager::new().unwrap(),
            output,
            active,
            queues: HashMap::new(),
            keys: HashSet::new(),
            asked: AskedKeys::default(),
            retry: HashMap::new(),
            retry_failures: HashMap::new(),
            gpu_faults: GpuCaptureFaults::default(),
            changes: VecDeque::new(),
            epoch: 3,
            media_epoch: 1,
            ready: true,
            ready_defer_since: None,
            layout: monitors,
            desktop: DesktopKind::Default,
            tagged: true,
            allow_uac: false,
            codec: Arc::new(CodecControl::new(false, None, Instant::now())),
            cursor_state_negotiated: true,
            published_cursor: HashMap::new(),
            breaker: CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
        };
        (cap, bridge)
    }

    #[test]
    fn memory_pressure_legacy_selection_does_not_block_later_controls() {
        let (output, mut input) = video_channel();
        let (mut cap, bridge) = closed_loop(vec![0], output);
        cap.tagged = false;
        cap.layout.push(MonitorInfo {
            id: 1,
            is_primary: false,
            ..cap.layout[0].clone()
        });
        let snapshot = SessionSnapshot::initial(cap.layout.clone(), false);
        cap.epoch = snapshot.epoch;
        bridge.snapshot.send_replace(Arc::new(snapshot));
        cap.update_pressure(Pressure::Critical);

        let (tx, mut rx) = mpsc::channel(3);
        let start = Instant::now();
        let mut next_check = start;
        let mut quality = StreamQuality::new(QualityProfile::Auto, 60, cap.tagged, start);
        let mut deferred = None;
        for (monitor_id, target_fps) in [(1, 24), (0, 12)] {
            for cmd in [
                ControlCommand::SelectMonitor { monitor_id },
                ControlCommand::SetQuality {
                    profile: QualityProfile::Balanced,
                    target_fps,
                },
                ControlCommand::SetViewOnly { view_only: true },
            ] {
                tx.try_send(command(cmd)).ok().unwrap();
            }
            cap.drain_commands(
                &mut rx,
                &mut deferred,
                false,
                &mut quality,
                &bridge,
                start,
                &mut next_check,
            )
            .unwrap();
            assert_eq!(
                quality.frame_settings(start),
                Ok((QualityProfile::Balanced, target_fps))
            );
            assert!(rx.is_empty());
            assert_eq!(cap.active, [0]);
            if monitor_id == 1 {
                assert!(deferred.is_some());
                assert!(input.boundaries.is_empty());
            }
        }

        // Returning to the still-open monitor cancels the obsolete switch.
        assert!(deferred.is_none());
        let applied = input.boundaries.try_recv().unwrap();
        assert_eq!(applied.cause, MonitorChangeCause::Applied);
        assert_eq!(applied.ids, [0]);
        assert!(input.boundaries.is_empty());
    }

    #[test]
    fn memory_pressure_caps_key_requests_and_retires_only_unstarted_pictures() {
        let (output, mut input) = video_channel();
        let (mut cap, _) = closed_loop(vec![0], output);
        let now = Instant::now();
        let deadline = now + Duration::from_millis(100);
        cap.keys.insert(0);
        cap.update_pressure(Pressure::Low);
        assert_eq!(cap.round_wait(deadline, now), deadline - now);
        cap.keys.clear();
        let queue = cap.queues.entry(0).or_default();
        assert!(queue.push(&cap.output.frames, pending(1, false)).unwrap());
        let waiting = input.frames.try_recv().unwrap();
        let batch = || PacketBatch {
            monitor_id: 0,
            generation: 0,
            media_epoch: cap.media_epoch,
            sample: FrameSample::default(),
            picture: SentPicture {
                size: (16, 16),
                source: PictureSource::default(),
                codec: "tiles",
                why: Why::default(),
            },
            epoch: cap.epoch,
            delivery: waiting.delivery.clone(),
            sent_any: false,
            packets: vec![vec![1], vec![2]].into_iter(),
        };
        let mut started = batch();
        let unsent = batch();
        assert_eq!(started.next(cap.epoch), Some(vec![1]));
        started.mark_sent();

        let epochs = (cap.epoch, cap.media_epoch);
        cap.update_pressure(Pressure::Critical);
        assert!(waiting.slot.lock().unwrap().is_none());
        assert!(unsent.into_pending().is_none());
        assert_eq!(started.next(cap.epoch), Some(vec![2]));
        cap.output.unseen.shown(0, &started.delivery.retired);
        assert!(cap.output.unseen.hides(None, &cap.active));
        assert!(cap.ready && cap.retry.is_empty() && cap.gpu_faults.0.is_empty());
        assert!(!cap.update_pressure(Pressure::Critical));
        assert!(cap.update_pressure(Pressure::Low));
        assert!(cap.keys.remove(&0));
        assert!(cap.update_pressure(Pressure::Normal));
        assert_eq!(cap.round_wait(deadline, now), Duration::ZERO);
        assert_eq!((cap.epoch, cap.media_epoch), epochs);
    }

    #[test]
    fn pressure_releases_queued_keys_and_deltas_before_the_recovery_picture() {
        for level in [Pressure::Critical, Pressure::Normal] {
            let (output, mut input) = video_channel();
            let (mut cap, _) = closed_loop(vec![0], output);
            cap.update_pressure(Pressure::Low);
            let queue = cap.queues.entry(0).or_default();
            let tx = &cap.output.frames;
            assert!(queue.push(tx, pending(1, true)).expect("queue key"));
            assert!(queue.push(tx, pending(2, false)).expect("queue delta"));
            assert!(queue.push(tx, pending(3, false)).expect("replace delta"));

            cap.update_pressure(level);
            for _ in 0..2 {
                let stale = input.frames.try_recv().expect("retired snapshot");
                assert!(stale.delivery.retired.load(Ordering::Acquire));
                assert!(stale.slot.lock().expect("retired slot").is_none());
            }
            if level == Pressure::Critical {
                cap.keys.clear();
                assert!(cap.update_pressure(Pressure::Normal));
            }
            let recovery = pending(4, cap.keys.contains(&0));
            let queue = cap.queues.entry(0).or_default();
            assert!(queue.push(&cap.output.frames, recovery).expect("resume"));
            let fresh = input.frames.try_recv().expect("recovery snapshot");
            assert!(!fresh.delivery.retired.load(Ordering::Acquire));
            let picture = fresh
                .slot
                .lock()
                .expect("recovery slot")
                .take()
                .expect("picture");
            assert!(picture.key);
            let CapturedFrame::Raw(raw) = picture.frame else {
                panic!("expected raw picture");
            };
            assert_eq!(raw.sequence, 4);
        }
    }

    #[tokio::test]
    async fn memory_pressure_skips_a_frame_without_poisoning_the_ladder_or_wire_sequence() {
        for hevc in [false, true] {
            let refresh = CaptureRefresh::for_test();
            let control =
                Arc::new(CodecControl::new(hevc, None, Instant::now()).with_host_verified(|| true));
            let mut encoders = Encoders::new(
                hevc,
                true,
                CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
                control,
            )
            .with_refresh(Some(refresh.clone()));
            let encode = |encoders: &mut Encoders, seq, key| {
                let slot = Arc::new(Mutex::new(Some(pending(seq, key))));
                let (_, packets, ..) = encoders.encode(slot, false).unwrap().unwrap();
                tailnet_desk_protocol::decode_encoded_frame(&packets[0])
                    .unwrap()
                    .0
            };
            assert_eq!(encode(&mut encoders, 1, true).sequence, 1);
            encoders.skipped_for_memory(0);
            encoders.trim_memory().await.unwrap();
            assert!(refresh.keyframe.load(Ordering::Acquire));
            assert!(refresh.failed.lock().unwrap().is_empty());
            assert_eq!(encoders.gpu_ladders.contains_key(&0), hevc);
            assert_eq!(encoders.encoders.contains_key(&0), !hevc);
            let fresh = encode(&mut encoders, 3, false);
            assert!(fresh.is_keyframe);
            assert_eq!(fresh.sequence, 2);
        }
    }

    #[test]
    fn set_quality_releases_the_first_frame_wait_and_requests_a_keyframe() {
        let (output, _input) = video_channel();
        let (mut cap, bridge) = closed_loop(vec![0], output);
        let start = Instant::now();
        let mut next_check = start;
        let mut quality = StreamQuality::new(QualityProfile::Auto, 60, cap.tagged, start);
        assert!(quality.frame_settings(start).is_err());
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(command(ControlCommand::SetQuality {
            profile: QualityProfile::Balanced,
            target_fps: 30,
        }))
        .ok()
        .unwrap();
        cap.drain_commands(
            &mut rx,
            &mut None,
            false,
            &mut quality,
            &bridge,
            start,
            &mut next_check,
        )
        .unwrap();
        assert_eq!(
            quality.frame_settings(start),
            Ok((QualityProfile::Balanced, 30))
        );
        assert!(cap.keys.contains(&0));
    }

    #[test]
    fn set_quality_resumes_before_the_old_one_fps_deadline() {
        let (output, _input) = video_channel();
        let (mut cap, bridge) = closed_loop(vec![0, 1], output);
        let start = Instant::now();
        let mut quality = StreamQuality::new(QualityProfile::Balanced, 1, false, start);
        assert_eq!(
            quality.frame_settings(start),
            Ok((QualityProfile::Balanced, 1))
        );
        let next_round = start + Duration::from_secs(1);
        let now = start + Duration::from_millis(10);
        assert_eq!(cap.round_wait(next_round, now), next_round - now);

        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(command(ControlCommand::SetQuality {
            profile: QualityProfile::SharpText,
            target_fps: 30,
        }))
        .ok()
        .unwrap();
        let mut next_check = next_round;
        cap.drain_commands(
            &mut rx,
            &mut None,
            false,
            &mut quality,
            &bridge,
            now,
            &mut next_check,
        )
        .unwrap();
        assert_eq!(cap.round_wait(next_round, now), Duration::ZERO);
        assert_eq!(cap.keys, HashSet::from([0, 1]));
        assert_eq!(
            quality.frame_settings(now),
            Ok((QualityProfile::SharpText, 30))
        );
    }

    #[test]
    fn throttled_keyframe_wakes_at_the_limit_before_the_one_fps_deadline() {
        let (output, _input) = video_channel();
        let (mut cap, bridge) = closed_loop(vec![0], output);
        let start = Instant::now();
        let next_round = start + Duration::from_secs(1);
        cap.asked.sent(0, start);
        ask_for_a_keyframe(&mut cap, &bridge);
        let due = start + KEY_DISTANCE;
        let tick = Duration::from_millis(1);
        assert_eq!(cap.round_wait(next_round, due - tick), tick);
        assert!(cap.keys.is_empty());
        assert_eq!(cap.next_wake(start + tick), start + tick);
        assert_eq!(cap.round_wait(next_round, due), Duration::ZERO);
        assert!(cap.keys.contains(&0));
        assert_eq!(cap.next_wake(next_round), next_round);
    }

    fn ask_for_a_keyframe(cap: &mut CaptureLoop, bridge: &VideoBridge) {
        let (cmd_tx, mut cmd_rx) = mpsc::channel(1);
        cmd_tx
            .try_send(command(ControlCommand::RequestKeyframe))
            .ok()
            .unwrap();
        let start = Instant::now();
        cap.drain_commands(
            &mut cmd_rx,
            &mut None,
            false,
            &mut StreamQuality::new(QualityProfile::Auto, 60, cap.tagged, start),
            bridge,
            start,
            &mut start.clone(),
        )
        .unwrap();
    }

    /// A viewer that misses a picture asks several times a second. Each time the capture
    /// of the failed monitors was opened at once, and the others had to wait for it.
    #[test]
    fn a_keyframe_request_does_not_open_a_failed_monitor_earlier() {
        let (output, _input) = video_channel();
        let (mut cap, bridge) = closed_loop(vec![0, 1, 2], output);
        for _ in 0..4 {
            cap.retry_later(1);
        }
        cap.capture_failed(2);
        let due = cap.retry.clone();
        assert_eq!(due.len(), 2);
        for _ in 0..3 {
            ask_for_a_keyframe(&mut cap, &bridge);
        }
        assert_eq!(cap.retry, due);
        // The request itself is not forgotten.
        assert_eq!(cap.asked.waiting, HashSet::from([0, 1, 2]));
    }

    #[test]
    fn a_keyframe_request_sends_the_cursor_shape_again() {
        let (output, mut input) = video_channel();
        let shown = (false, RemoteCursorShape::EwResize);
        let (mut cap, bridge) = closed_loop(vec![0], output);
        cap.published_cursor.insert(0, shown);
        ask_for_a_keyframe(&mut cap, &bridge);
        assert_eq!(
            input.cursor_states.try_recv().ok(),
            Some(CursorStateNotice {
                epoch: 3,
                monitor_id: 0,
                baked_in_video: shown.0,
                shape: shown.1,
            })
        );
        // It still counts as shown, so its end is reported as well.
        assert_eq!(cap.published_cursor, HashMap::from([(0, shown)]));
    }

    /// The socket takes a cursor state only after `parked` was woken.
    struct SlowForCursorStates {
        written: Arc<Mutex<Vec<WireMessage>>>,
        parked: Arc<Mutex<Option<std::task::Waker>>>,
        seen: bool,
        notify: Arc<tokio::sync::Notify>,
    }

    impl AsyncWrite for SlowForCursorStates {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let message = tailnet_desk_protocol::decode_wire_message(buf).unwrap().0;
            let mut parked = self.parked.lock().unwrap();
            // The writer may be polled again before `parked` was woken.
            if matches!(message, WireMessage::HostCursorState { .. })
                && (!self.seen || parked.is_some())
            {
                *parked = Some(cx.waker().clone());
                drop(parked);
                self.seen = true;
                self.notify.notify_one();
                return std::task::Poll::Pending;
            }
            drop(parked);
            self.written.lock().unwrap().push(message);
            self.notify.notify_one();
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn a_waiting_picture_of_a_monitor_that_was_left_is_not_sent() {
        let gate = open_test_gate();
        let (state, _) = watch::channel(Arc::new(SessionSnapshot::initial(
            MockFrameSource::new(160, 160).list_monitors().unwrap(),
            false,
        )));
        for tagged in [true, false] {
            for begun in [false, true] {
                let (tx, mut rx) = mpsc::channel(1);
                let mut q = FrameQueue {
                    generation: gate.generation(),
                    media_epoch: gate.media_epoch(),
                    epoch: 0,
                    pending: Vec::new(),
                    unchanged: false,
                    idle_at: None,
                    delivery: Arc::default(),
                };
                assert!(q.push(&tx, noisy_raw_pending(1, 11)).unwrap());
                let mut encoders = Encoders::default();
                let mut batch = encoders
                    .next(&mut rx, tagged, state.subscribe(), &gate)
                    .await
                    .unwrap()
                    .into_pending()
                    .unwrap();
                batch.packets = vec![vec![1], vec![2]].into_iter();
                if begun {
                    assert_eq!(batch.next(0), Some(vec![1]));
                    batch.mark_sent();
                }
                // The viewer chose another monitor while the picture waited.
                drop(q);
                // The rest of one that has begun still goes out, or the viewer cannot read on.
                assert_eq!(batch.next(0).is_some(), begun, "tagged: {tagged}");
            }
        }
    }

    #[tokio::test]
    async fn a_cursor_state_that_waits_for_the_socket_is_dropped_when_sharing_is_paused() {
        use super::super::session::clipboard_fixture;
        use tailnet_desk_protocol::{EXT_HOST_CURSOR_STATE, EXT_HOST_PRIVACY_PAUSE};

        let (mut shared, dir) = clipboard_fixture();
        shared
            .extensions
            .extend([EXT_HOST_CURSOR_STATE.into(), EXT_HOST_PRIVACY_PAUSE.into()]);
        let shared = Arc::new(shared);
        let monitors = MockFrameSource::new(16, 16).list_monitors().unwrap();
        let (state, _) = watch::channel(Arc::new(SessionSnapshot::initial(monitors, false)));
        let (tx, rx) = video_channel();
        let (_resp_tx, resp_rx) = mpsc::channel(1);
        let (_clip_tx, clip_rx) = mpsc::channel(1);
        tx.cursor_states
            .try_send(CursorStateNotice {
                epoch: 0,
                monitor_id: 0,
                baked_in_video: false,
                shape: RemoteCursorShape::EwResize,
            })
            .unwrap();
        let written = Arc::new(Mutex::new(Vec::new()));
        let parked = Arc::new(Mutex::new(None::<std::task::Waker>));
        let notify = Arc::new(tokio::sync::Notify::new());
        let mut writer = SlowForCursorStates {
            written: written.clone(),
            parked: parked.clone(),
            seen: false,
            notify: notify.clone(),
        };
        let pause = async {
            while parked.lock().unwrap().is_none() {
                notify.notified().await;
            }
            shared.privacy.set(true);
            parked.lock().unwrap().take().unwrap().wake();
            while !written
                .lock()
                .unwrap()
                .iter()
                .any(|m| matches!(m, WireMessage::HostPrivacyState { paused: true, .. }))
            {
                notify.notified().await;
            }
        };
        tokio::select! {
            res = write_session_packets(
                &mut writer, rx, resp_rx, shared.clone(), state, true, false, clip_rx, None,
            ) => panic!("writer stopped unexpectedly: {res:?}"),
            res = timeout(Duration::from_secs(5), pause) => res.unwrap(),
        }
        assert!(!written
            .lock()
            .unwrap()
            .iter()
            .any(|m| matches!(m, WireMessage::HostCursorState { .. })));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_monitor_that_cannot_be_reopened_leaves_the_others_streaming() {
        let (output, _input) = video_channel();
        let mut cap = CaptureLoop {
            source: MultiMonitorCaptureManager::new().unwrap(),
            output,
            active: vec![0, 1],
            queues: HashMap::new(),
            keys: HashSet::new(),
            asked: AskedKeys::default(),
            retry: HashMap::new(),
            retry_failures: HashMap::new(),
            gpu_faults: GpuCaptureFaults::default(),
            changes: VecDeque::new(),
            epoch: 1,
            media_epoch: 1,
            ready: false,
            ready_defer_since: None,
            layout: Vec::new(),
            desktop: DesktopKind::Default,
            tagged: true,
            allow_uac: false,
            codec: Arc::new(CodecControl::new(false, None, Instant::now())),
            cursor_state_negotiated: false,
            published_cursor: HashMap::new(),
            breaker: CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
        };
        cap.resume(&[0, 1], &[1]);
        assert!(cap.ready);
        assert_eq!(cap.keys, HashSet::from([0, 1]));
        assert!(cap.retry[&0] <= Instant::now());
        assert!(cap.retry[&1] > Instant::now());

        // Each failed attempt waits longer, up to a limit.
        let mut last = Duration::ZERO;
        for _ in 0..40 {
            cap.retry_later(1);
            let wait = cap.retry[&1].saturating_duration_since(Instant::now());
            assert!(wait + Duration::from_millis(50) > last, "{wait:?} {last:?}");
            assert!(wait <= RETRY_DELAY * 32);
            last = wait;
        }
        assert!(last > RETRY_DELAY * 16);
        // The only monitor has nothing to disturb and is tried at the usual pace.
        cap.active = vec![1];
        cap.retry_later(1);
        assert!(cap.retry[&1] <= Instant::now() + RETRY_DELAY);
        cap.invalidate(2);
        assert!(!cap.ready && cap.retry_failures.is_empty());
    }

    #[test]
    fn a_monitor_without_a_picture_is_hidden_until_a_new_one_was_sent() {
        // No PC has these monitors, so they cannot be opened.
        let ids = [900_001, 900_002];
        let screen = MockFrameSource::new(160, 160).list_monitors().unwrap()[0].clone();
        let layout: Vec<_> = ids
            .iter()
            .map(|&id| MonitorInfo {
                id,
                ..screen.clone()
            })
            .collect();
        let bridge = VideoBridge {
            privacy: open_test_gate(),
            scope_held: Arc::default(),
            snapshot: watch::channel(Arc::new(SessionSnapshot::initial(layout.clone(), false))).0,
            layouts: watch::channel(layout.clone()).0,
        };
        let (output, _input) = video_channel();
        let unseen = output.unseen.clone();
        let mut cap = CaptureLoop {
            source: MultiMonitorCaptureManager::new().unwrap(),
            output,
            active: ids.to_vec(),
            queues: HashMap::new(),
            keys: HashSet::new(),
            asked: AskedKeys::default(),
            retry: HashMap::from([(ids[1], Instant::now())]),
            retry_failures: HashMap::new(),
            gpu_faults: GpuCaptureFaults::default(),
            changes: VecDeque::new(),
            epoch: 1,
            media_epoch: bridge.privacy.media_epoch(),
            ready: true,
            ready_defer_since: None,
            layout,
            desktop: DesktopKind::Default,
            tagged: true,
            allow_uac: false,
            codec: Arc::new(CodecControl::new(false, None, Instant::now())),
            cursor_state_negotiated: false,
            published_cursor: HashMap::new(),
            breaker: CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
        };
        let hidden = || ids.map(|id| unseen.hides(Some(id), &ids));
        let on_its_way = |cap: &mut CaptureLoop, id| {
            let queue = FrameQueue::default();
            let delivery = queue.delivery.clone();
            cap.queues.insert(id, queue);
            delivery
        };
        assert_eq!(hidden(), [false, false]);

        // One of them cannot be opened again. An older picture of it may still arrive.
        let old = on_its_way(&mut cap, ids[1]);
        let generation = bridge.privacy.generation();
        let poll = |cap: &mut CaptureLoop, id| {
            let produced = cap.poll(
                id,
                QualityProfile::Balanced,
                30,
                &bridge.privacy,
                generation,
            );
            assert_eq!(produced, Ok(false));
        };
        poll(&mut cap, ids[1]);
        assert_eq!(hidden(), [false, true]);
        unseen.shown(ids[1], &old.retired);
        assert_eq!(hidden(), [false, true]);
        let new = on_its_way(&mut cap, ids[1]);
        unseen.shown(ids[1], &new.retired);
        assert_eq!(hidden(), [false, false]);

        // The same if it is told while the others are opened.
        let old = on_its_way(&mut cap, ids[0]);
        cap.resume(&[], &[ids[0]]);
        unseen.shown(ids[0], &old.retired);
        assert_eq!(hidden(), [true, false]);
        unseen.shown(ids[0], &new.retired);

        // A capture that fails once is nothing new, but not again without a picture.
        cap.capture_failed(ids[0]);
        assert_eq!(hidden(), [false, false]);
        unseen.shown(ids[0], &new.retired);
        cap.capture_failed(ids[0]);
        assert_eq!(hidden(), [false, false]);
        cap.capture_failed(ids[0]);
        assert_eq!(hidden(), [true, false]);
        unseen.shown(ids[0], &new.retired);

        // Nothing can be captured at all.
        cap.ready = false;
        cap.refresh(&bridge, true, &mut false).unwrap();
        assert!(!cap.ready);
        assert_eq!(hidden(), [true, true]);

        // Before the first move the keyboard belongs to whatever can be seen.
        assert!(unseen.hides(None, &ids) && !unseen.hides(None, &[]));
        unseen.shown(ids[0], &AtomicBool::new(false));
        assert!(!unseen.hides(None, &ids) && !unseen.hides(Some(ids[1]), &ids[..1]));
    }

    #[test]
    fn choosing_a_closed_monitor_again_is_not_confirmed_until_it_opens() {
        let (output, mut input) = video_channel();
        // No PC has these monitors, so they cannot be opened.
        let ids = vec![900_001, 900_002];
        let screen = MockFrameSource::new(160, 160).list_monitors().unwrap()[0].clone();
        let layout = ids
            .iter()
            .map(|&id| MonitorInfo {
                id,
                ..screen.clone()
            })
            .collect();
        let mut cap = CaptureLoop {
            source: MultiMonitorCaptureManager::new().unwrap(),
            output,
            active: ids.clone(),
            queues: HashMap::new(),
            keys: HashSet::new(),
            asked: AskedKeys::default(),
            retry: HashMap::new(),
            retry_failures: HashMap::new(),
            gpu_faults: GpuCaptureFaults::default(),
            changes: VecDeque::new(),
            epoch: 1,
            media_epoch: 1,
            ready: true,
            ready_defer_since: None,
            layout,
            desktop: DesktopKind::Default,
            tagged: true,
            allow_uac: false,
            codec: Arc::new(CodecControl::new(false, None, Instant::now())),
            cursor_state_negotiated: false,
            published_cursor: HashMap::new(),
            breaker: CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
        };
        let answer = |cap: &mut CaptureLoop, input: &mut WriterRx| {
            assert_eq!(cap.change(ids.clone(), AskedAt::default(), false), Ok(None));
            let answer = input.boundaries.try_recv().unwrap();
            assert_eq!(answer.ids, ids);
            (answer.cause, answer.code)
        };
        let applied = (MonitorChangeCause::Applied, None);
        assert_eq!(answer(&mut cap, &mut input), applied);

        cap.retry_later(ids[1]);
        let refused = (
            MonitorChangeCause::Rejected,
            Some(ErrorCode::CaptureUnavailable),
        );
        assert_eq!(answer(&mut cap, &mut input), refused);
        assert!(cap.retry.contains_key(&ids[1]), "it is still tried");

        cap.tagged = false;
        assert_eq!(answer(&mut cap, &mut input), applied);
        cap.tagged = true;
        cap.keys.clear();
        cap.reopened();
        assert_eq!(cap.keys, HashSet::from([ids[1]]));
        assert!(cap.retry.is_empty());
        assert_eq!(answer(&mut cap, &mut input), applied);
    }

    struct PacketRecorderWriter<F> {
        raw: Vec<u8>,
        packets: Arc<Mutex<Vec<Vec<u8>>>>,
        video_chunks: usize,
        on_first_video_chunk: Option<F>,
        notify: Arc<tokio::sync::Notify>,
    }

    impl<F: FnOnce() + Unpin> AsyncWrite for PacketRecorderWriter<F> {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.raw.extend_from_slice(buf);
            let mut extracted = false;
            while self.raw.len() >= FRAME_HEADER_LEN {
                let len = u32::from_be_bytes([self.raw[8], self.raw[9], self.raw[10], self.raw[11]])
                    as usize;
                let total = FRAME_HEADER_LEN + len;
                if self.raw.len() < total {
                    break;
                }
                let packet: Vec<u8> = self.raw.drain(..total).collect();
                let is_video = packet[6] == tailnet_desk_protocol::FrameKind::Video as u8;
                self.packets.lock().unwrap().push(packet);
                extracted = true;
                if is_video {
                    self.video_chunks += 1;
                    if self.video_chunks == 1 {
                        if let Some(cb) = self.on_first_video_chunk.take() {
                            cb();
                        }
                    }
                }
            }
            if extracted {
                self.notify.notify_waiters();
            }
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    fn noisy_raw_pending(seq: u64, seed: u64) -> PendingFrame {
        let (w, h) = (160u32, 160u32);
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        let mut x = seed ^ 0x9e37_79b9_7f4a_7c15;
        for chunk in bgra.as_chunks_mut::<8>().0 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            chunk.copy_from_slice(&x.to_le_bytes());
        }
        PendingFrame {
            capture_us: 10,
            frame: CapturedFrame::Raw(RawFrame {
                sequence: seq,
                monitor_id: 0,
                width: w,
                height: h,
                stride: w * 4,
                timestamp_ms: seq,
                bgra,
                dirty_rects: vec![],
                cursor: None,
                cursor_rect: None,
            }),
            key: true,
            profile: QualityProfile::SharpText,
            fps: 30,
            coalesced_span: 0,
            idle_at: None,
            origin: Origin::default(),
        }
    }

    #[test]
    fn a_picture_that_the_cpu_had_to_read_names_the_reason() {
        for verified in [(|| false) as fn() -> bool, || true] {
            let breaker = CrashCircuitBreaker::in_memory(Default::default());
            let codec = CodecControl::new(true, None, Instant::now()).with_host_verified(verified);
            let mut encoders = Encoders::new(true, true, breaker, Arc::new(codec));
            let lines = crate::log_file::logged(|| {
                let mut log = PictureLog::default();
                for seq in 1..4 {
                    let mut frame = noisy_raw_pending(seq, seq);
                    frame.origin.source.read = tailnet_desk_capture::ReadBy::Gdi;
                    frame.origin.why = Why::new("noKeptImage");
                    let slot = Arc::new(Mutex::new(Some(frame)));
                    let (id, .., picture) = encoders.encode(slot, true).unwrap().unwrap();
                    log.sent(id, Instant::now(), &picture);
                }
            });
            let said = "monitor=0 width=160 height=160 gpu=unknown read=gdi codec=tiles \
                        reason=noKeptImage";
            let mut pictures = lines.iter().filter(|l| l.contains("picture of a monitor"));
            let line = pictures.next().unwrap().trim_end();
            assert!(line.ends_with(said), "{line}");
            assert_eq!(pictures.next(), None);
        }
    }

    fn policy_layout_msg(
        epoch: u64,
        monitors: &[MonitorInfo],
        availability: DisplayAvailability,
        can_add_virtual: bool,
        reason: Option<&str>,
    ) -> WireMessage {
        WireMessage::MonitorLayoutChanged {
            epoch,
            monitors: monitors.to_vec(),
            active_ids: if availability == DisplayAvailability::Ready {
                monitors.iter().map(|m| m.id).collect()
            } else {
                vec![]
            },
            availability,
            managed_ids: vec![],
            can_add_virtual,
            vdd_unavailable_reason: reason.map(str::to_owned),
            can_remove_virtual: false,
        }
    }

    #[tokio::test]
    async fn a_monitor_change_is_answered_in_the_middle_of_a_large_picture() {
        use super::super::session::clipboard_fixture;
        use tailnet_desk_protocol::{
            decode_wire_message, FrameKind, MultiMonitorChunkAssembler, EXT_MULTI_MONITOR_STREAM,
        };

        // The picture of monitor 0 is cut off if it leaves, and finished if it stays.
        // A layout notice may be waiting for the end of that picture.
        for (ids, notice) in [
            (vec![1], false),
            (vec![1, 0], false),
            (vec![1], true),
            (vec![1, 0], true),
        ] {
            let (mut shared, dir) = clipboard_fixture();
            shared.extensions.push(EXT_MULTI_MONITOR_STREAM.into());
            let shared = Arc::new(shared);
            let mut monitors = MockFrameSource::new(160, 160).list_monitors().unwrap();
            monitors.push(MonitorInfo {
                id: 1,
                ..monitors[0].clone()
            });
            let layout = policy_layout_msg(0, &monitors, DisplayAvailability::Ready, true, None);
            let mut initial = SessionSnapshot::initial(monitors, false);
            initial.active_ids = vec![0];
            let (state, _) = watch::channel(Arc::new(initial));
            let (tx, rx) = video_channel();
            let (resp_tx, resp_rx) = mpsc::channel(8);
            let layouts = resp_tx.clone();
            let (_clip_tx, clip_rx) = mpsc::channel(1);
            let queue = || FrameQueue {
                generation: shared.privacy.generation(),
                media_epoch: shared.privacy.media_epoch(),
                epoch: 0,
                pending: Vec::new(),
                unchanged: false,
                idle_at: None,
                delivery: Arc::default(),
            };
            let frame = |id, sequence| {
                let mut frame = noisy_raw_pending(sequence, sequence * 101);
                if let CapturedFrame::Raw(raw) = &mut frame.frame {
                    raw.monitor_id = id;
                }
                frame
            };
            let (mut first, mut second) = (queue(), queue());
            assert!(first.push(&tx.frames, frame(0, 1)).unwrap());

            let packets = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
            let notify = Arc::new(tokio::sync::Notify::new());
            let boundaries = tx.boundaries.clone();
            let chosen = ids.clone();
            let mut writer = PacketRecorderWriter {
                raw: Vec::new(),
                packets: packets.clone(),
                video_chunks: 0,
                on_first_video_chunk: Some(move || {
                    let change = Boundary {
                        epoch: 0,
                        asked: Some(AskedAt::default()),
                        ids: chosen,
                        cause: MonitorChangeCause::Applied,
                        code: None,
                    };
                    if notice {
                        layouts.try_send(layout).unwrap();
                    }
                    assert!(boundaries.try_send(change).is_ok());
                }),
                notify: notify.clone(),
            };
            // Behaves like a released viewer and returns what it was shown.
            let watch = |captured: &[Vec<u8>]| {
                let mut viewer = MultiMonitorChunkAssembler::default();
                let (mut subscribed, mut shown) = (vec![0], Vec::new());
                let mut chunks_before_answer = None;
                let mut listed = None;
                for (index, packet) in captured.iter().enumerate() {
                    if packet[6] == FrameKind::Video as u8 {
                        if let Some(frame) = viewer.push_wire_frame(packet).unwrap() {
                            assert!(subscribed.contains(&frame.monitor_id));
                            shown.push(frame.monitor_id);
                        }
                        continue;
                    }
                    match decode_wire_message(packet).unwrap().0 {
                        WireMessage::ActiveMonitors { monitor_ids, .. } => {
                            for id in subscribed.iter().filter(|id| !monitor_ids.contains(id)) {
                                viewer.remove_monitor(*id);
                            }
                            subscribed = monitor_ids;
                            let is_video = |p: &&Vec<u8>| p[6] == FrameKind::Video as u8;
                            chunks_before_answer =
                                Some(captured[..index].iter().filter(is_video).count());
                        }
                        // Older viewers drop unfinished pictures here.
                        WireMessage::MonitorLayoutChanged { active_ids, .. } => {
                            viewer = MultiMonitorChunkAssembler::default();
                            listed = Some(active_ids);
                        }
                        _ => {}
                    }
                }
                (shown, chunks_before_answer, listed)
            };
            let last_shown = async {
                loop {
                    let seen = watch(&packets.lock().unwrap());
                    if seen.0.last() == Some(&1) {
                        return seen;
                    }
                    notify.notified().await;
                }
            };
            assert!(second.push(&tx.frames, frame(1, 2)).unwrap());
            let (shown, before, listed) = tokio::select! {
                res = write_session_packets(
                    &mut writer, rx, resp_rx, shared.clone(), state, true, true, clip_rx, None,
                ) => panic!("writer unexpectedly stopped: {res:?}"),
                seen = timeout(Duration::from_secs(3), last_shown) => seen.unwrap(),
            };
            assert_eq!(before, Some(1), "the answer had to wait for the picture");
            assert_eq!(listed, notice.then(|| ids.clone()));
            assert_eq!(
                shown,
                if ids.contains(&0) {
                    vec![0, 1]
                } else {
                    vec![1]
                }
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_refused_clipboard_request_is_answered_before_a_new_layout_or_not_at_all() {
        use super::super::session::clipboard_fixture;
        use tailnet_desk_protocol::{clipboard_answer, decode_wire_message, EXT_DESKTOP_STATE};

        let (mut shared, dir) = clipboard_fixture();
        shared.extensions.push(EXT_DESKTOP_STATE.into());
        let shared = Arc::new(shared);
        let policy = Default::default();
        shared.apply_transition(1, DesktopKind::Default, false, false, true, policy);
        let monitors = MockFrameSource::new(160, 160).list_monitors().unwrap();
        let (state, _) = watch::channel(Arc::new(SessionSnapshot::initial(monitors, false)));
        let (_tx, rx) = video_channel();
        // No room for anything else until the send loop takes this.
        let (resp_tx, resp_rx) = mpsc::channel(1);
        let new_layout = WireMessage::DesktopStateChanged {
            desktop: DesktopKind::Default,
            controllable: true,
            epoch: 1,
            uipi_blocked: false,
        };
        let marker = WireMessage::Pong { timestamp_ms: 7 };
        let refused = clipboard_answer::message(clipboard_answer::REFUSED);
        resp_tx.try_send(new_layout.clone()).unwrap();
        let old = shared.refusals.asked_now();
        shared.refusals.pull(old, clipboard_answer::REFUSED);

        let (_clip_tx, clip_rx) = mpsc::channel(1);
        let packets = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let mut writer = PacketRecorderWriter {
            raw: Vec::new(),
            packets: packets.clone(),
            video_chunks: 0,
            on_first_video_chunk: None::<fn()>,
            notify: notify.clone(),
        };
        let sent = || -> Vec<WireMessage> {
            let packets = packets.lock().unwrap();
            packets
                .iter()
                .map(|packet| decode_wire_message(packet).unwrap().0)
                .filter(|m| !matches!(m, WireMessage::Pong { timestamp_ms } if *timestamp_ms != 7))
                .collect()
        };
        let until = |count: usize| {
            let (sent, notify) = (&sent, &notify);
            async move {
                while sent().len() < count {
                    notify.notified().await;
                }
            }
        };
        let steps = async {
            until(2).await;
            // The viewer has forgotten this request. It may have made another one.
            shared.refusals.pull(old, clipboard_answer::REFUSED);
            resp_tx.send(marker.clone()).await.unwrap();
            until(3).await;
            shared.refusals.acknowledged(1);
            let new = shared.refusals.asked_now();
            shared.refusals.pull(new, clipboard_answer::REFUSED);
            until(4).await;
        };
        tokio::select! {
            res = write_session_packets(
                &mut writer, rx, resp_rx, shared.clone(), state, true, true, clip_rx, None,
            ) => panic!("writer unexpectedly stopped: {res:?}"),
            res = timeout(Duration::from_secs(3), steps) => res.unwrap(),
        }
        assert_eq!(sent(), [refused.clone(), new_layout, marker, refused]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_refusal_from_before_a_pause_never_meets_the_next_request() {
        use super::super::session::clipboard_fixture;
        use tailnet_desk_protocol::{
            clipboard_answer, decode_wire_message, EXT_DESKTOP_STATE, EXT_HOST_PRIVACY_PAUSE,
            EXT_MULTI_MONITOR_STREAM,
        };

        // A viewer may be too old to know of a pause, and a pause may be too short to be told.
        for (knows_pause, told) in [(true, true), (true, false), (false, true), (false, false)] {
            let (mut shared, dir) = clipboard_fixture();
            shared
                .extensions
                .extend([EXT_DESKTOP_STATE, EXT_MULTI_MONITOR_STREAM].map(str::to_owned));
            if knows_pause {
                shared.extensions.push(EXT_HOST_PRIVACY_PAUSE.into());
            }
            let shared = Arc::new(shared);
            let monitors = MockFrameSource::new(160, 160).list_monitors().unwrap();
            let (state, _) = watch::channel(Arc::new(SessionSnapshot::initial(monitors, false)));
            let (tx, rx) = video_channel();
            let (resp_tx, resp_rx) = mpsc::channel(8);
            let (_clip_tx, clip_rx) = mpsc::channel(1);
            let packets = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
            let notify = Arc::new(tokio::sync::Notify::new());
            let mut writer = PacketRecorderWriter {
                raw: Vec::new(),
                packets: packets.clone(),
                video_chunks: 0,
                on_first_video_chunk: None::<fn()>,
                notify: notify.clone(),
            };
            let sent = || -> Vec<WireMessage> {
                let packets = packets.lock().unwrap();
                packets
                    .iter()
                    .map(|packet| decode_wire_message(packet).unwrap().0)
                    .filter(
                        |m| !matches!(m, WireMessage::Pong { timestamp_ms } if *timestamp_ms != 7),
                    )
                    .collect()
            };
            let until = |count: usize| {
                let (sent, notify) = (&sent, &notify);
                async move {
                    while sent().len() < count {
                        notify.notified().await;
                    }
                }
            };
            let rejected = |code| WireMessage::ActiveMonitors {
                monitor_ids: vec![0],
                cause: MonitorChangeCause::Rejected,
                code: Some(code),
            };
            // A clipboard request, a monitor change the reader refuses, and one the capture
            // side refuses.
            let refuse = |asked| {
                shared.refusals.pull(asked, clipboard_answer::REFUSED);
                let reply = rejected(ErrorCode::Unauthorized);
                shared.refusals.monitors(asked, reply);
                let late = Boundary {
                    epoch: 0,
                    asked: Some(asked),
                    ids: vec![0],
                    cause: MonitorChangeCause::Rejected,
                    code: Some(ErrorCode::RateLimited),
                };
                assert!(tx.boundaries.try_send(late).is_ok());
            };
            let answers = [
                clipboard_answer::message(clipboard_answer::REFUSED),
                rejected(ErrorCode::Unauthorized),
                rejected(ErrorCode::RateLimited),
            ];
            let marker = WireMessage::Pong { timestamp_ms: 7 };
            // An old viewer gets a barrier after the desktop is back.
            let resumed = if knows_pause { 1 } else { 2 };

            let old = shared.refusals.asked_now();
            shared.privacy.set(true);
            let steps = async {
                let mut count = resumed;
                if told {
                    until(1).await;
                    let during = shared.refusals.asked_now();
                    shared.privacy.set(false);
                    count += 1;
                    until(count).await;
                    for asked in [old, during] {
                        refuse(asked);
                        resp_tx.send(marker.clone()).await.unwrap();
                        count += 1;
                        until(count).await;
                        assert_eq!(sent().last(), Some(&marker), "{knows_pause}");
                    }
                    refuse(shared.refusals.asked_now());
                } else {
                    until(resumed).await;
                }
                until(count + answers.len()).await;
                count
            };
            if !told {
                shared.privacy.set(false);
                refuse(old);
            }
            let before = tokio::select! {
                res = write_session_packets(
                    &mut writer, rx, resp_rx, shared.clone(), state, true, true, clip_rx, None,
                ) => panic!("writer unexpectedly stopped: {res:?}"),
                res = timeout(Duration::from_secs(3), steps) => {
                    res.unwrap_or_else(|_| panic!("{knows_pause} {told}: {:?}", sent()))
                }
            };
            assert_eq!(sent()[before..], answers, "{knows_pause} {told}");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn an_old_viewer_can_read_on_after_a_pause_that_it_did_not_hear_of() {
        use super::super::session::clipboard_fixture;
        use tailnet_desk_protocol::{
            decode_wire_message, FrameKind, MultiMonitorChunkAssembler, EXT_DESKTOP_STATE,
            EXT_MULTI_MONITOR_STREAM,
        };

        let (mut shared, dir) = clipboard_fixture();
        shared
            .extensions
            .extend([EXT_DESKTOP_STATE, EXT_MULTI_MONITOR_STREAM].map(str::to_owned));
        let shared = Arc::new(shared);
        let monitors = MockFrameSource::new(160, 160).list_monitors().unwrap();
        let (state, _) = watch::channel(Arc::new(SessionSnapshot::initial(monitors, false)));
        let (tx, rx) = video_channel();
        let (_resp_tx, resp_rx) = mpsc::channel(8);
        let (_clip_tx, clip_rx) = mpsc::channel(1);
        let queue = |shared: &SessionShared| FrameQueue {
            generation: shared.privacy.generation(),
            media_epoch: shared.privacy.media_epoch(),
            epoch: 0,
            pending: Vec::new(),
            unchanged: false,
            idle_at: None,
            delivery: Arc::default(),
        };
        let mut before = queue(&shared);
        assert!(before.push(&tx.frames, noisy_raw_pending(1, 101)).unwrap());

        let packets = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let after = Arc::new(Mutex::new(None));
        let (paused, frames, kept) = (shared.clone(), tx.frames.clone(), after.clone());
        let mut writer = PacketRecorderWriter {
            raw: Vec::new(),
            packets: packets.clone(),
            video_chunks: 0,
            // The pause begins and ends while the first piece of a picture is written.
            on_first_video_chunk: Some(move || {
                paused.privacy.set(true);
                paused.privacy.set(false);
                let mut q = queue(&paused);
                assert!(q.push(&frames, noisy_raw_pending(2, 202)).unwrap());
                *kept.lock().unwrap() = Some(q);
            }),
            notify: notify.clone(),
        };
        let next_picture = async {
            loop {
                {
                    let mut viewer = MultiMonitorChunkAssembler::default();
                    for packet in packets.lock().unwrap().iter() {
                        if packet[6] == FrameKind::Video as u8 {
                            if viewer.push_wire_frame(packet).unwrap().is_some() {
                                return;
                            }
                        } else if matches!(
                            decode_wire_message(packet).unwrap().0,
                            WireMessage::DesktopStateChanged {
                                controllable: false,
                                ..
                            }
                        ) {
                            viewer = MultiMonitorChunkAssembler::default();
                        }
                    }
                }
                notify.notified().await;
            }
        };
        tokio::select! {
            res = write_session_packets(
                &mut writer, rx, resp_rx, shared.clone(), state, true, true, clip_rx, None,
            ) => panic!("writer unexpectedly stopped: {res:?}"),
            res = timeout(Duration::from_secs(3), next_picture) => res.unwrap(),
        }
        // The desktop is back at the end.
        let last = packets
            .lock()
            .unwrap()
            .iter()
            .filter(|packet| packet[6] != FrameKind::Video as u8)
            .filter_map(|packet| match decode_wire_message(packet).unwrap().0 {
                WireMessage::DesktopStateChanged { controllable, .. } => Some(controllable),
                _ => None,
            })
            .next_back();
        assert_eq!(last, Some(true));
        drop((before, after));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn same_epoch_policy_layout_defers_until_multichunk_frame_finishes_for_new_and_legacy_viewers(
    ) {
        use super::super::session::clipboard_fixture;
        use tailnet_desk_protocol::{
            decode_wire_message, FrameKind, MultiMonitorChunkAssembler, EXT_DESKTOP_STATE,
            EXT_MULTI_MONITOR_STREAM, EXT_VIRTUAL_DISPLAY,
        };

        let (mut shared, dir) = clipboard_fixture();
        shared.extensions.extend([
            EXT_DESKTOP_STATE.into(),
            EXT_MULTI_MONITOR_STREAM.into(),
            EXT_VIRTUAL_DISPLAY.into(),
        ]);
        let shared = Arc::new(shared);
        let monitors = MockFrameSource::new(160, 160).list_monitors().unwrap();
        let (state, _) =
            watch::channel(Arc::new(SessionSnapshot::initial(monitors.clone(), false)));
        let (tx, rx) = video_channel();
        let (resp_tx, resp_rx) = mpsc::channel(8);
        let (_clip_tx, clip_rx) = mpsc::channel(1);

        let mut q = FrameQueue {
            generation: shared.privacy.generation(),
            media_epoch: shared.privacy.media_epoch(),
            epoch: 0,
            pending: Vec::new(),
            unchanged: false,
            idle_at: None,
            delivery: Arc::default(),
        };
        assert!(q.push(&tx.frames, noisy_raw_pending(1, 101)).unwrap());
        assert!(q.push(&tx.frames, noisy_raw_pending(2, 202)).unwrap());

        let packets = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let inject_tx = resp_tx.clone();
        let inject_monitors = monitors.clone();
        let mut writer = PacketRecorderWriter {
            raw: Vec::new(),
            packets: packets.clone(),
            video_chunks: 0,
            on_first_video_chunk: Some(move || {
                // Inject two same-epoch policy-only layout updates mid-frame right after chunk 0:
                // the writer must defer until chunk K-1 completes and keep only the latest one.
                inject_tx
                    .try_send(policy_layout_msg(
                        0,
                        &inject_monitors,
                        DisplayAvailability::Ready,
                        false,
                        Some("policyDisabled"),
                    ))
                    .unwrap();
                inject_tx
                    .try_send(policy_layout_msg(
                        0,
                        &inject_monitors,
                        DisplayAvailability::Ready,
                        true,
                        None,
                    ))
                    .unwrap();
            }),
            notify: notify.clone(),
        };

        let wait_two_frames = async {
            loop {
                {
                    let captured = packets.lock().unwrap();
                    let mut asm = MultiMonitorChunkAssembler::default();
                    let mut done = 0usize;
                    for pkt in captured.iter() {
                        if pkt[6] == FrameKind::Video as u8
                            && asm.push_wire_frame(pkt).unwrap().is_some()
                        {
                            done += 1;
                        }
                    }
                    if done >= 2 {
                        return;
                    }
                }
                notify.notified().await;
            }
        };

        tokio::select! {
            res = write_session_packets(
                &mut writer,
                rx,
                resp_rx,
                shared.clone(),
                state,
                true,
                true,
                clip_rx,
                None,
            ) => panic!("writer unexpectedly stopped: {res:?}"),
            res = timeout(Duration::from_secs(3), wait_two_frames) => res.unwrap(),
        }

        let captured = packets.lock().unwrap().clone();
        // Verify BOTH new viewers (policy_only -> no assembler reset) AND legacy v1.1/v1.2.0
        // viewers (unconditional assembler reset on every MonitorLayoutChanged) decode both
        // multi-chunk frames cleanly with zero `invalid video chunk sequence` errors.
        for legacy_reset_on_every_layout in [false, true] {
            let mut asm = MultiMonitorChunkAssembler::default();
            let mut completed_seqs = Vec::new();
            let mut layouts = Vec::new();
            let mut video_chunk_count = 0usize;
            for pkt in &captured {
                match pkt[6] {
                    k if k == FrameKind::Video as u8 => {
                        video_chunk_count += 1;
                        if let Some(frame) = asm.push_wire_frame(pkt).unwrap_or_else(|e| {
                            panic!("legacy={legacy_reset_on_every_layout}: viewer chunk error: {e}")
                        }) {
                            completed_seqs.push(frame.sequence);
                        }
                    }
                    k if k == FrameKind::Control as u8 => {
                        if let WireMessage::MonitorLayoutChanged {
                            epoch,
                            availability,
                            can_add_virtual,
                            ..
                        } = decode_wire_message(pkt).unwrap().0
                        {
                            if legacy_reset_on_every_layout
                                || epoch > 0
                                || availability != DisplayAvailability::Ready
                            {
                                asm = MultiMonitorChunkAssembler::default();
                            }
                            layouts.push((completed_seqs.len(), can_add_virtual));
                        }
                    }
                    _ => {}
                }
            }
            assert!(
                video_chunk_count >= 6,
                "expected >= 2 multi-chunk frames (>= 6 chunks, got {video_chunk_count})"
            );
            assert_eq!(completed_seqs, vec![1, 2]);
            // Only the latest deferred policy update is emitted, strictly between frame 1 and 2.
            assert_eq!(layouts, vec![(1, true)]);
        }

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn urgent_layout_and_epoch_preempt_multichunk_frame_and_drop_stale_deferred_policy() {
        use super::super::session::clipboard_fixture;
        use tailnet_desk_protocol::{
            decode_wire_message, FrameKind, MultiMonitorChunkAssembler, EXT_DESKTOP_STATE,
            EXT_MULTI_MONITOR_STREAM, EXT_VIRTUAL_DISPLAY,
        };

        let (mut shared, dir) = clipboard_fixture();
        shared.extensions.extend([
            EXT_DESKTOP_STATE.into(),
            EXT_MULTI_MONITOR_STREAM.into(),
            EXT_VIRTUAL_DISPLAY.into(),
        ]);
        let shared = Arc::new(shared);
        let monitors = MockFrameSource::new(160, 160).list_monitors().unwrap();
        let (state, _) =
            watch::channel(Arc::new(SessionSnapshot::initial(monitors.clone(), false)));
        let (tx, rx) = video_channel();
        let (resp_tx, resp_rx) = mpsc::channel(8);
        let (_clip_tx, clip_rx) = mpsc::channel(1);

        let mut q0 = FrameQueue {
            generation: shared.privacy.generation(),
            media_epoch: shared.privacy.media_epoch(),
            epoch: 0,
            pending: Vec::new(),
            unchanged: false,
            idle_at: None,
            delivery: Arc::default(),
        };
        assert!(q0.push(&tx.frames, noisy_raw_pending(1, 303)).unwrap());

        let packets = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let inject_tx = resp_tx.clone();
        let inject_monitors = monitors.clone();
        let state_for_cb = state.clone();
        let frames_tx = tx.frames.clone();
        let shared_for_cb = shared.clone();
        let q1_holder: Arc<Mutex<Option<FrameQueue>>> = Arc::new(Mutex::new(None));
        let q1_for_cb = q1_holder.clone();

        let mut writer = PacketRecorderWriter {
            raw: Vec::new(),
            packets: packets.clone(),
            video_chunks: 0,
            on_first_video_chunk: Some(move || {
                // First, a same-epoch policy-only layout arrives mid-frame (deferred).
                inject_tx
                    .try_send(policy_layout_msg(
                        0,
                        &inject_monitors,
                        DisplayAvailability::Ready,
                        true,
                        None,
                    ))
                    .unwrap();
                // Immediately superseded by an urgent epoch-1 transition
                // (DesktopStateChanged + MonitorLayoutChanged + StateBarrier).
                inject_tx
                    .try_send(WireMessage::DesktopStateChanged {
                        desktop: DesktopKind::Default,
                        controllable: true,
                        epoch: 1,
                        uipi_blocked: false,
                    })
                    .unwrap();
                inject_tx
                    .try_send(policy_layout_msg(
                        1,
                        &inject_monitors,
                        DisplayAvailability::Ready,
                        false,
                        Some("policyDisabled"),
                    ))
                    .unwrap();
                inject_tx
                    .try_send(WireMessage::StateBarrier { epoch: 1 })
                    .unwrap();
                let mut next_snap = SessionSnapshot::initial(inject_monitors, false);
                next_snap.epoch = 1;
                state_for_cb.send_replace(Arc::new(next_snap));
                let mut q1 = FrameQueue {
                    generation: shared_for_cb.privacy.generation(),
                    media_epoch: shared_for_cb.privacy.media_epoch(),
                    epoch: 1,
                    pending: Vec::new(),
                    unchanged: false,
                    idle_at: None,
                    delivery: Arc::default(),
                };
                assert!(q1.push(&frames_tx, noisy_raw_pending(2, 404)).unwrap());
                *q1_for_cb.lock().unwrap() = Some(q1);
            }),
            notify: notify.clone(),
        };

        let wait_epoch1_frame = async {
            loop {
                {
                    let captured = packets.lock().unwrap();
                    let mut asm = MultiMonitorChunkAssembler::default();
                    let mut saw_barrier = false;
                    for pkt in captured.iter() {
                        match pkt[6] {
                            k if k == FrameKind::Control as u8 => {
                                match decode_wire_message(pkt).unwrap().0 {
                                    WireMessage::DesktopStateChanged { epoch: 1, .. } => {
                                        asm = MultiMonitorChunkAssembler::default();
                                    }
                                    WireMessage::StateBarrier { epoch: 1 } => {
                                        saw_barrier = true;
                                    }
                                    _ => {}
                                }
                            }
                            k if k == FrameKind::Video as u8
                                && saw_barrier
                                && asm.push_wire_frame(pkt).unwrap().is_some() =>
                            {
                                return;
                            }
                            _ => {}
                        }
                    }
                }
                notify.notified().await;
            }
        };

        tokio::select! {
            res = write_session_packets(
                &mut writer,
                rx,
                resp_rx,
                shared.clone(),
                state,
                true,
                true,
                clip_rx,
                None,
            ) => panic!("writer unexpectedly stopped: {res:?}"),
            res = timeout(Duration::from_secs(3), wait_epoch1_frame) => res.unwrap(),
        }
        drop(q1_holder);

        let captured = packets.lock().unwrap().clone();
        let mut events = Vec::new();
        let mut asm = MultiMonitorChunkAssembler::default();
        let mut pre_transition_chunks = 0usize;
        let mut post_transition_frames = 0usize;
        let mut transitioned = false;
        for pkt in &captured {
            match pkt[6] {
                k if k == FrameKind::Video as u8 => {
                    if !transitioned {
                        pre_transition_chunks += 1;
                    }
                    if asm.push_wire_frame(pkt).unwrap().is_some() && transitioned {
                        post_transition_frames += 1;
                    }
                }
                k if k == FrameKind::Control as u8 => {
                    let msg = decode_wire_message(pkt).unwrap().0;
                    match msg {
                        WireMessage::DesktopStateChanged { epoch, .. } => {
                            transitioned = true;
                            asm = MultiMonitorChunkAssembler::default();
                            events.push(format!("desktop:{epoch}"));
                        }
                        WireMessage::MonitorLayoutChanged {
                            epoch,
                            can_add_virtual,
                            ..
                        } => {
                            events.push(format!("layout:{epoch}:{can_add_virtual}"));
                        }
                        WireMessage::StateBarrier { epoch } => {
                            events.push(format!("barrier:{epoch}"));
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        // Urgent DesktopStateChanged(1) preempted after chunk 0 (did not wait for epoch-0 chunks 1..K-1),
        // discarded the stale deferred epoch-0 policy layout, and emitted epoch-1 transition in exact order.
        assert_eq!(pre_transition_chunks, 1);
        assert_eq!(events, vec!["desktop:1", "layout:1:false", "barrier:1"]);
        assert_eq!(post_transition_frames, 1);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn same_epoch_policy_layout_refreshes_stale_active_ids_from_live_snapshot() {
        use super::super::session::clipboard_fixture;
        use tailnet_desk_protocol::{
            decode_wire_message, FrameKind, EXT_DESKTOP_STATE, EXT_MULTI_MONITOR_STREAM,
            EXT_VIRTUAL_DISPLAY,
        };

        let (mut shared, dir) = clipboard_fixture();
        shared.extensions.extend([
            EXT_DESKTOP_STATE.into(),
            EXT_MULTI_MONITOR_STREAM.into(),
            EXT_VIRTUAL_DISPLAY.into(),
        ]);
        let shared = Arc::new(shared);
        let mut monitors = MockFrameSource::new(160, 160).list_monitors().unwrap();
        monitors.push(MonitorInfo {
            id: 1,
            name: "VDD-2".into(),
            is_primary: false,
            origin_x: 160,
            ..monitors[0].clone()
        });
        let mut live = SessionSnapshot::initial(monitors.clone(), false);
        live.epoch = 1;
        live.active_ids = vec![0, 1];
        let (state, _) = watch::channel(Arc::new(live));
        let (tx, rx) = video_channel();
        let (resp_tx, resp_rx) = mpsc::channel(8);
        let (_clip_tx, clip_rx) = mpsc::channel(1);

        // Seed announced=1, then send a stale same-epoch policy layout with active_ids=[0]
        // both immediately and deferred behind a multi-chunk frame.
        resp_tx
            .send(WireMessage::DesktopStateChanged {
                epoch: 1,
                desktop: DesktopKind::Default,
                controllable: true,
                uipi_blocked: false,
            })
            .await
            .unwrap();
        resp_tx
            .send(WireMessage::MonitorLayoutChanged {
                epoch: 1,
                monitors: monitors.clone(),
                active_ids: vec![0],
                availability: DisplayAvailability::Ready,
                managed_ids: vec![],
                can_add_virtual: true,
                vdd_unavailable_reason: None,
                can_remove_virtual: false,
            })
            .await
            .unwrap();

        let mut q = FrameQueue {
            generation: shared.privacy.generation(),
            media_epoch: shared.privacy.media_epoch(),
            epoch: 1,
            pending: Vec::new(),
            unchanged: false,
            idle_at: None,
            delivery: Arc::default(),
        };
        assert!(q.push(&tx.frames, noisy_raw_pending(1, 707)).unwrap());

        let packets = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let inject_tx = resp_tx.clone();
        let inject_monitors = monitors.clone();
        let mut writer = PacketRecorderWriter {
            raw: Vec::new(),
            packets: packets.clone(),
            video_chunks: 0,
            on_first_video_chunk: Some(move || {
                inject_tx
                    .try_send(WireMessage::MonitorLayoutChanged {
                        epoch: 1,
                        monitors: inject_monitors,
                        active_ids: vec![0],
                        availability: DisplayAvailability::Ready,
                        managed_ids: vec![1],
                        can_add_virtual: true,
                        vdd_unavailable_reason: None,
                        can_remove_virtual: true,
                    })
                    .unwrap();
            }),
            notify: notify.clone(),
        };

        let wait_two_layouts = async {
            loop {
                {
                    let captured = packets.lock().unwrap();
                    let count = captured
                        .iter()
                        .filter(|p| {
                            p[6] == FrameKind::Control as u8
                                && matches!(
                                    decode_wire_message(p).ok().map(|(m, _)| m),
                                    Some(WireMessage::MonitorLayoutChanged { .. })
                                )
                        })
                        .count();
                    if count >= 2 {
                        return;
                    }
                }
                notify.notified().await;
            }
        };

        tokio::select! {
            res = write_session_packets(
                &mut writer,
                rx,
                resp_rx,
                shared.clone(),
                state,
                true,
                true,
                clip_rx,
                None,
            ) => panic!("writer unexpectedly stopped: {res:?}"),
            res = timeout(Duration::from_secs(3), wait_two_layouts) => res.unwrap(),
        }

        let layouts: Vec<Vec<u32>> = packets
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p[6] == FrameKind::Control as u8)
            .filter_map(|p| match decode_wire_message(p).ok()?.0 {
                WireMessage::MonitorLayoutChanged { active_ids, .. } => Some(active_ids),
                _ => None,
            })
            .collect();
        assert_eq!(
            layouts,
            vec![vec![0, 1], vec![0, 1]],
            "both immediate and deferred same-epoch policy layouts must refresh active_ids from live snapshot"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn capture_sequence_gap_triggers_full_tile_diff_without_leaving_ghost_pixels() {
        use tailnet_desk_capture::{decode_dirty_rect_frame, RectHint};
        use tailnet_desk_protocol::MultiMonitorChunkAssembler;

        let (w, h) = (128u32, 128u32);
        let bg = [10u8, 20, 30, 255].repeat((w * h) as usize);
        let mut bg_with_cursor = bg.clone();
        // Paint a white cursor pixel at (4, 4) in tile (0,0).
        bg_with_cursor[(4 * w as usize + 4) * 4..(4 * w as usize + 4) * 4 + 4]
            .copy_from_slice(&[255, 255, 255, 255]);

        let mut pool = Encoders::default();

        let slot1 = Arc::new(Mutex::new(Some(PendingFrame {
            capture_us: 1,
            frame: CapturedFrame::Raw(RawFrame {
                sequence: 10,
                monitor_id: 0,
                width: w,
                height: h,
                stride: w * 4,
                timestamp_ms: 1,
                bgra: bg_with_cursor,
                dirty_rects: vec![],
                cursor: None,
                cursor_rect: None,
            }),
            key: true,
            profile: QualityProfile::SharpText,
            fps: 60,
            coalesced_span: 0,
            idle_at: None,
            origin: Origin::default(),
        })));
        let (_, pkts1, ..) = pool.encode(slot1, true).unwrap().unwrap();
        let mut asm = MultiMonitorChunkAssembler::default();
        let mut frame1 = None;
        for p in pkts1 {
            frame1 = asm.push_wire_frame(&p).unwrap();
        }
        let mut canvas = vec![0u8; (w * h * 4) as usize];
        decode_dirty_rect_frame(&frame1.unwrap(), &mut canvas, w, h).unwrap();
        assert_eq!(
            &canvas[(4 * w as usize + 4) * 4..(4 * w as usize + 4) * 4 + 3],
            &[255, 255, 255]
        );

        // Frame seq=11 was lost/unmerged; frame seq=12 arrives with (4,4) restored to clean bg,
        // while dirty_rects only covers a small change at (100,100) from frame 12.
        let mut bg_next = bg.clone();
        bg_next[(100 * w as usize + 100) * 4..(100 * w as usize + 100) * 4 + 4]
            .copy_from_slice(&[99, 88, 77, 255]);
        let slot3 = Arc::new(Mutex::new(Some(PendingFrame {
            capture_us: 1,
            frame: CapturedFrame::Raw(RawFrame {
                sequence: 12,
                monitor_id: 0,
                width: w,
                height: h,
                stride: w * 4,
                timestamp_ms: 3,
                bgra: bg_next,
                dirty_rects: vec![RectHint {
                    x: 100,
                    y: 100,
                    width: 4,
                    height: 4,
                }],
                cursor: None,
                cursor_rect: None,
            }),
            key: false,
            profile: QualityProfile::SharpText,
            fps: 60,
            coalesced_span: 0,
            idle_at: None,
            origin: Origin::default(),
        })));
        let (_, pkts3, ..) = pool.encode(slot3, true).unwrap().unwrap();
        let mut frame3 = None;
        for p in pkts3 {
            frame3 = asm.push_wire_frame(&p).unwrap();
        }
        decode_dirty_rect_frame(&frame3.unwrap(), &mut canvas, w, h).unwrap();
        assert_eq!(
            &canvas[(4 * w as usize + 4) * 4..(4 * w as usize + 4) * 4 + 3],
            &[10, 20, 30],
            "capture sequence gap (10 -> 12) must clear stale dirty hints and erase old pixel at (4,4)"
        );
    }

    #[test]
    fn coalescing_raw_over_gpu_clears_stale_dirty_rects_and_valid_raw_coalesce_tracks_span() {
        // 1. Coalescing a Raw frame over a skipped Gpu frame (None) clears dirty_rects.
        let CapturedFrame::Raw(mut cur) = pending(2, false).frame else {
            panic!("expected raw frame");
        };
        assert!(!cur.dirty_rects.is_empty());
        assert!(!coalesce_raw_dirty_rects(&mut cur, None));
        assert!(
            cur.dirty_rects.is_empty(),
            "coalescing Raw over a skipped Gpu frame must clear dirty_rects for a full diff"
        );

        // 2. Coalescing contiguous Raw frames increments coalesced_span so Encoders::encode
        //    recognizes capture sequence continuity (10 -> skipped 11 -> 12 with span=1).
        let (tx, mut rx) = mpsc::channel(2);
        let mut queue = FrameQueue::default();
        assert!(queue.push(&tx, pending(11, false)).unwrap());
        assert!(queue.push(&tx, pending(12, false)).unwrap());
        let queued = rx.try_recv().unwrap();
        let merged = queued.slot.lock().unwrap().take().unwrap();
        assert_eq!(merged.coalesced_span, 1);
        let CapturedFrame::Raw(raw) = merged.frame else {
            panic!("expected raw frame");
        };
        assert_eq!(raw.sequence, 12);
        assert_eq!(raw.dirty_rects.len(), 2);
    }

    #[tokio::test]
    async fn post_refresh_epoch_advance_emits_current_epoch_boundary_and_clears_stale_deferred() {
        let monitors = MockFrameSource::new(16, 16).list_monitors().unwrap();
        let initial = SessionSnapshot::initial(monitors.clone(), false);
        assert_eq!(initial.epoch, 0);
        let (snapshot_tx, _) = watch::channel(Arc::new(initial.clone()));
        let (layouts_tx, _) = watch::channel(monitors.clone());
        let gate = open_test_gate();
        let bridge = VideoBridge {
            privacy: gate.clone(),
            scope_held: Arc::new(AtomicBool::new(false)),
            snapshot: snapshot_tx.clone(),
            layouts: layouts_tx,
        };
        let (output, mut input) = video_channel();
        let mut cap = CaptureLoop {
            source: MultiMonitorCaptureManager::new().unwrap(),
            output,
            active: vec![0],
            queues: HashMap::new(),
            keys: HashSet::new(),
            asked: AskedKeys::default(),
            retry: HashMap::new(),
            retry_failures: HashMap::new(),
            gpu_faults: GpuCaptureFaults::default(),
            changes: VecDeque::new(),
            epoch: 0,
            media_epoch: gate.media_epoch(),
            ready: false,
            ready_defer_since: None,
            layout: monitors.clone(),
            desktop: DesktopKind::Default,
            tagged: true,
            allow_uac: false,
            codec: Arc::new(CodecControl::new(false, None, Instant::now())),
            cursor_state_negotiated: false,
            published_cursor: HashMap::new(),
            breaker: CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
        };

        let start = Instant::now();
        let mut next_check = start;
        let mut deferred = None;
        let mut held = false;
        let mut quality = StreamQuality::new(QualityProfile::Balanced, 30, cap.tagged, start);

        // 1. Pre-refresh sync observes epoch=0.
        let _ = cap.sync_snapshot_before_refresh(&bridge, &mut deferred, &mut next_check, start);
        assert_eq!(cap.epoch, 0);

        // 2. Simulate slow DXGI refresh completing (cap.ready = true) while
        //    run_desktop_supervisor concurrently advances snapshot epoch 0 -> 1
        //    with the same layout and queues SetActiveMonitors([0]) from viewer.
        cap.ready = true;
        let mut epoch1 = initial.clone();
        epoch1.epoch = 1;
        snapshot_tx.send_replace(Arc::new(epoch1.clone()));

        let (cmd_tx, mut cmd_rx) = mpsc::channel(4);
        cmd_tx
            .try_send(command(ControlCommand::SetActiveMonitors {
                monitor_ids: vec![0],
            }))
            .ok()
            .unwrap();

        // 3. Post-refresh sync + drain commands must emit Boundary at epoch=1 (NOT stale epoch=0)
        //    while keeping cap.ready == true for the same layout!
        cap.sync_snapshot_after_refresh(&bridge, &mut deferred, &mut next_check, &mut held);
        cap.drain_commands(
            &mut cmd_rx,
            &mut deferred,
            held,
            &mut quality,
            &bridge,
            start,
            &mut next_check,
        )
        .unwrap();

        let boundary = input
            .boundaries
            .try_recv()
            .expect("SetActiveMonitors must emit a Boundary");
        assert_eq!(
            boundary.epoch, 1,
            "Boundary after post-refresh epoch 0->1 advance must carry epoch=1, not stale epoch=0"
        );
        assert_eq!(boundary.cause, MonitorChangeCause::Applied);
        assert!(
            cap.ready,
            "same-layout epoch 0->1 sync must preserve cap.ready without reopening DXGI"
        );

        // 4. Stale deferred SetActiveMonitors from epoch=1 must be discarded on epoch 1->2 advance.
        cap.ready = false;
        cap.ready_defer_since = Some(Instant::now() - Duration::from_secs(5));
        deferred = Some(command(ControlCommand::SetActiveMonitors {
            monitor_ids: vec![0],
        }));
        let mut epoch2 = epoch1;
        epoch2.epoch = 2;
        snapshot_tx.send_replace(Arc::new(epoch2));
        let _ = cap.sync_snapshot_before_refresh(&bridge, &mut deferred, &mut next_check, start);
        assert!(
            deferred.is_none(),
            "stale deferred SetActiveMonitors from prior epoch must be cleared on epoch transition"
        );
        assert!(
            cap.ready_defer_since.is_none(),
            "stale ready_defer_since deadline must be cleared on epoch transition"
        );
    }

    #[tokio::test]
    async fn host_cursor_state_emits_only_when_negotiated_and_never_splices_mid_chunk() {
        use super::super::session::clipboard_fixture;
        use tailnet_desk_protocol::{
            decode_wire_message, FrameKind, MultiMonitorChunkAssembler, EXT_DESKTOP_STATE,
            EXT_HOST_CURSOR_STATE, EXT_MULTI_MONITOR_STREAM,
        };

        // Part A: Suppress non-default shapes in unnegotiated and view-only sessions.
        // Uses a trailing lower-priority video frame sentinel (encoded_next is strictly lower priority
        // than cursor_states in `biased; select!`) so deleting the negotiation guard deterministically FAILS!
        for view_only in [false, true] {
            let (mut shared, dir) = clipboard_fixture();
            shared
                .extensions
                .extend([EXT_DESKTOP_STATE.into(), EXT_MULTI_MONITOR_STREAM.into()]);
            if view_only {
                shared.extensions.push(EXT_HOST_CURSOR_STATE.into());
                assert!(shared.set_view_only(true));
            }
            let shared = Arc::new(shared);
            assert!(!shared.is_held());
            assert_eq!(shared.is_view_only(), view_only);
            let monitors = MockFrameSource::new(64, 64).list_monitors().unwrap();
            let mut snap = SessionSnapshot::initial(monitors, false);
            snap.epoch = 1;
            let (state, _) = watch::channel(Arc::new(snap));
            let (tx, rx) = video_channel();
            let (resp_tx, resp_rx) = mpsc::channel(8);
            let (_clip_tx, clip_rx) = mpsc::channel(1);

            resp_tx
                .try_send(WireMessage::StateBarrier { epoch: 1 })
                .unwrap();
            tx.cursor_states
                .try_send(CursorStateNotice {
                    epoch: 1,
                    monitor_id: 0,
                    baked_in_video: false,
                    shape: RemoteCursorShape::EwResize,
                })
                .unwrap();
            let mut q = FrameQueue {
                generation: shared.privacy.generation(),
                media_epoch: shared.privacy.media_epoch(),
                epoch: 1,
                pending: Vec::new(),
                unchanged: false,
                idle_at: None,
                delivery: Arc::default(),
            };
            assert!(q.push(&tx.frames, pending(1, true)).unwrap());
            // The whole picture lets input through to its monitor again.
            shared.unseen.hide(&[0]);

            let packets = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
            let notify = Arc::new(tokio::sync::Notify::new());
            let mut writer = PacketRecorderWriter::<fn()> {
                raw: Vec::new(),
                packets: packets.clone(),
                video_chunks: 0,
                on_first_video_chunk: None,
                notify: notify.clone(),
            };
            // Wait until the LOWER-PRIORITY trailing video frame has actually been written!
            let wait_trailing_video = async {
                loop {
                    if packets
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|p| p[6] == FrameKind::Video as u8)
                    {
                        break;
                    }
                    notify.notified().await;
                }
                while shared.unseen.hides(Some(0), &[0]) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::select! {
                res = write_session_packets(
                    &mut writer,
                    rx,
                    resp_rx,
                    shared.clone(),
                    state,
                    true,
                    false,
                    clip_rx,
                    None,
                ) => panic!("writer stopped unexpectedly: {res:?}"),
                res = timeout(Duration::from_secs(3), wait_trailing_video) => res.unwrap(),
            }
            let saw_cursor_state = packets.lock().unwrap().iter().any(|p| {
                p[6] == FrameKind::Control as u8
                    && matches!(
                        decode_wire_message(p).ok().map(|(m, _)| m),
                        Some(WireMessage::HostCursorState { .. })
                    )
            });
            assert!(
                !saw_cursor_state,
                "unexpected shape in suppressed session (view_only={view_only})"
            );
            let _ = std::fs::remove_dir_all(dir);
        }

        // Part B: Negotiated session emits transitions strictly between complete video frames,
        // drops stale-epoch notices, and handles closed cursor_states channel without spinning.
        {
            let (mut shared, dir) = clipboard_fixture();
            shared.extensions.extend([
                EXT_DESKTOP_STATE.into(),
                EXT_MULTI_MONITOR_STREAM.into(),
                EXT_HOST_CURSOR_STATE.into(),
            ]);
            let shared = Arc::new(shared);
            assert!(!shared.is_held() && !shared.is_view_only());
            let monitors = MockFrameSource::new(160, 160).list_monitors().unwrap();
            let mut snap = SessionSnapshot::initial(monitors, false);
            snap.epoch = 1;
            let (state, _) = watch::channel(Arc::new(snap));
            let (tx, rx) = video_channel();
            let (resp_tx, resp_rx) = mpsc::channel(8);
            let (_clip_tx, clip_rx) = mpsc::channel(1);

            resp_tx
                .try_send(WireMessage::StateBarrier { epoch: 1 })
                .unwrap();
            let mut q = FrameQueue {
                generation: shared.privacy.generation(),
                media_epoch: shared.privacy.media_epoch(),
                epoch: 1,
                pending: Vec::new(),
                unchanged: false,
                idle_at: None,
                delivery: Arc::default(),
            };
            assert!(q.push(&tx.frames, noisy_raw_pending(1, 909)).unwrap());

            let packets = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
            let notify = Arc::new(tokio::sync::Notify::new());
            let cursor_tx = tx.cursor_states.clone();
            let mut writer = PacketRecorderWriter {
                raw: Vec::new(),
                packets: packets.clone(),
                video_chunks: 0,
                on_first_video_chunk: Some(move || {
                    // Stale epoch=0 notice must be dropped.
                    cursor_tx
                        .try_send(CursorStateNotice {
                            epoch: 0,
                            monitor_id: 0,
                            baked_in_video: true,
                            shape: RemoteCursorShape::EwResize,
                        })
                        .unwrap();
                    // Unsubscribed monitor=99 shape-only notice must be dropped.
                    cursor_tx
                        .try_send(CursorStateNotice {
                            epoch: 1,
                            monitor_id: 99,
                            baked_in_video: false,
                            shape: RemoteCursorShape::EwResize,
                        })
                        .unwrap();
                    // Valid transitions injected mid-chunk must wait until all video chunks finish.
                    cursor_tx
                        .try_send(CursorStateNotice {
                            epoch: 1,
                            monitor_id: 0,
                            baked_in_video: true,
                            shape: RemoteCursorShape::EwResize,
                        })
                        .unwrap();
                    cursor_tx
                        .try_send(CursorStateNotice {
                            epoch: 1,
                            monitor_id: 0,
                            baked_in_video: false,
                            shape: RemoteCursorShape::Default,
                        })
                        .unwrap();
                }),
                notify: notify.clone(),
            };

            let wait_cursor_states = async {
                loop {
                    let count = packets
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|p| {
                            p[6] == FrameKind::Control as u8
                                && matches!(
                                    decode_wire_message(p).ok().map(|(m, _)| m),
                                    Some(WireMessage::HostCursorState { .. })
                                )
                        })
                        .count();
                    if count >= 2 {
                        return;
                    }
                    notify.notified().await;
                }
            };
            tokio::select! {
                res = write_session_packets(
                    &mut writer,
                    rx,
                    resp_rx,
                    shared.clone(),
                    state,
                    true,
                    false,
                    clip_rx,
                    None,
                ) => panic!("writer stopped unexpectedly: {res:?}"),
                res = timeout(Duration::from_secs(3), wait_cursor_states) => res.unwrap(),
            }

            let mut asm = MultiMonitorChunkAssembler::default();
            let mut completed_frames = 0usize;
            let mut video_chunks = 0usize;
            let mut events = Vec::new();
            for p in packets.lock().unwrap().iter() {
                if p[6] == FrameKind::Video as u8 {
                    video_chunks += 1;
                    if asm.push_wire_frame(p).unwrap().is_some() {
                        completed_frames += 1;
                    }
                } else if p[6] == FrameKind::Control as u8 {
                    if let WireMessage::HostCursorState {
                        monitor_id,
                        baked_in_video,
                        shape,
                    } = decode_wire_message(p).unwrap().0
                    {
                        events.push((completed_frames, monitor_id, baked_in_video, shape));
                    }
                }
            }
            assert!(
                video_chunks >= 3,
                "expected multi-chunk video frame (>= 3 chunks, got {video_chunks})"
            );
            assert_eq!(completed_frames, 1);
            assert_eq!(
                events,
                vec![(1, 0, true, Some(RemoteCursorShape::EwResize)), (1, 0, false, Some(RemoteCursorShape::Default))],
                "HostCursorState must be emitted strictly after multi-chunk frame completes and filter stale/invalid notices"
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn idle_cursor_polls_emit_resize_and_reset_once_without_video() {
        struct Idle(RemoteCursorShape);
        impl CaptureSource for Idle {
            fn cursor_baked(&self, _: u32) -> bool {
                false
            }
            fn cursor_shape(&self, _: u32) -> RemoteCursorShape {
                self.0
            }
        }

        let (mut output, mut input) = video_channel();
        let mut published = HashMap::new();
        for shape in [RemoteCursorShape::EwResize, RemoteCursorShape::Default] {
            for _ in 0..2 {
                output.publish_cursor_states(&Idle(shape), 3, &[0], &mut published);
            }
            assert_eq!(
                input.cursor_states.try_recv().unwrap(),
                CursorStateNotice {
                    epoch: 3,
                    monitor_id: 0,
                    baked_in_video: false,
                    shape,
                }
            );
            assert!(input.cursor_states.try_recv().is_err());
        }
        assert!(published.is_empty());

        // A shape that has to be sent again but finds no room is not forgotten.
        let shown = Idle(RemoteCursorShape::EwResize);
        output.publish_cursor_states(&shown, 3, &[0], &mut published);
        let notice = input.cursor_states.try_recv().unwrap();
        while output.cursor_states.try_send(notice).is_ok() {}
        output.resend_cursor_states(3, &published);
        while input.cursor_states.try_recv().is_ok() {}
        for expected in [Some(notice), None] {
            output.publish_cursor_states(&shown, 3, &[0], &mut published);
            assert_eq!(input.cursor_states.try_recv().ok(), expected);
        }
    }

    #[test]
    fn paused_command_drain_preserves_set_quality_and_clears_baked_on_view_only() {
        let monitors = MockFrameSource::new(16, 16).list_monitors().unwrap();
        let (output, mut input) = video_channel();
        let mut cap = CaptureLoop {
            source: MultiMonitorCaptureManager::new().unwrap(),
            output,
            active: vec![0],
            queues: HashMap::new(),
            keys: HashSet::new(),
            asked: AskedKeys::default(),
            retry: HashMap::new(),
            retry_failures: HashMap::new(),
            gpu_faults: GpuCaptureFaults::default(),
            changes: VecDeque::new(),
            epoch: 2,
            media_epoch: 1,
            ready: false,
            ready_defer_since: None,
            layout: monitors,
            desktop: DesktopKind::Default,
            tagged: true,
            allow_uac: false,
            codec: Arc::new(CodecControl::new(false, None, Instant::now())),
            cursor_state_negotiated: true,
            published_cursor: HashMap::from([(0, (true, RemoteCursorShape::EwResize))]),
            breaker: CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
        };
        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        cmd_tx
            .try_send(command(ControlCommand::SetQuality {
                profile: QualityProfile::SharpText,
                target_fps: 24,
            }))
            .ok()
            .unwrap();
        cmd_tx
            .try_send(command(ControlCommand::SetActiveMonitors {
                monitor_ids: vec![0],
            }))
            .ok()
            .unwrap();
        cmd_tx
            .try_send(command(ControlCommand::SetViewOnly { view_only: true }))
            .ok()
            .unwrap();

        let start = Instant::now();
        let mut quality = StreamQuality::new(QualityProfile::Auto, 60, cap.tagged, start);
        assert!(quality.frame_settings(start).is_err());
        // One request waited from before the pause, one arrives during it, and there is
        // room for a single answer.
        let earlier = AskedAt {
            layout: 1,
            pauses: 0,
        };
        let mut deferred = Some(CaptureCommand {
            command: ControlCommand::SetActiveMonitors {
                monitor_ids: vec![1],
            },
            asked: earlier,
        });
        let mut room = Vec::new();
        while let Ok(slot) = cap.output.boundaries.clone().try_reserve_owned() {
            room.push(slot);
        }
        room.pop();
        cap.drain_paused_commands(&mut cmd_rx, &mut deferred, &mut quality);
        assert!(deferred.is_some(), "an answer without room must wait");
        assert_eq!(
            quality.frame_settings(start),
            Ok((QualityProfile::SharpText, 24))
        );
        room.clear();
        cap.drain_paused_commands(&mut cmd_rx, &mut deferred, &mut quality);
        assert!(deferred.is_none());
        assert_eq!(
            quality.frame_settings(start),
            Ok((QualityProfile::SharpText, 24))
        );
        assert!(cap.published_cursor.is_empty());
        assert_eq!(
            input.cursor_states.try_recv().ok(),
            Some(CursorStateNotice {
                epoch: 2,
                monitor_id: 0,
                baked_in_video: false,
                shape: RemoteCursorShape::Default,
            })
        );
        for asked in [earlier, AskedAt::default()] {
            let answer = input
                .boundaries
                .try_recv()
                .expect("each request is answered");
            assert_eq!((answer.epoch, answer.ids), (2, vec![0]));
            assert_eq!(answer.asked, Some(asked), "it answers an older request");
            assert_eq!(answer.cause, MonitorChangeCause::Rejected);
            assert_eq!(answer.code, Some(ErrorCode::Unauthorized));
        }
        assert!(input.boundaries.try_recv().is_err());
        assert_eq!(cap.active, [0], "nothing may be switched while paused");
    }
}
