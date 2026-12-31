//! Subscription acknowledgements bypass the bounded snapshot queue. A
//! per-subscription token invalidates only the removed output's old work.
use super::{
    negotiated,
    privacy::{self, PrivacyGate},
    SessionSnapshot,
};
use crate::{
    state::{SessionInfoDto, R},
    transport::{blocking, write},
};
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
    AdaptiveEncoder, CaptureError, CaptureSource, MultiMonitorCaptureManager, PictureClock,
    PictureSource, RawFrame, VideoEncoder,
};
use tailnet_desk_protocol::recovery::PICTURE_STALLED;
use tailnet_desk_protocol::*;
use tailnet_desk_service::{
    picture_log::{PictureLog, SentPicture, Why},
    query_active_input_desktop,
};
use tauri::AppHandle;
use tokio::{
    io::AsyncWrite,
    sync::{mpsc, watch, Notify},
};

#[cfg(test)]
fn ready_capture(output: CaptureOutput) -> Capture {
    use tailnet_desk_capture::{FrameSource, MockFrameSource};
    Capture {
        source: MultiMonitorCaptureManager::new().unwrap(),
        output,
        active: vec![0],
        queues: HashMap::from([(0, FrameQueue::default())]),
        keys: HashSet::new(),
        retry: HashMap::new(),
        retry_failures: HashMap::new(),
        changes: VecDeque::new(),
        epoch: 1,
        media_epoch: 0,
        ready: true,
        layout: MockFrameSource::new(8, 8).list_monitors().unwrap(),
        tagged: true,
        cursor_state_negotiated: false,
        published_cursor: HashMap::new(),
        failing: HashMap::new(),
    }
}

#[test]
fn full_ack_queue_defers_selection_without_charging_or_retiring_outputs() {
    let (output, mut input) = channel();
    let mut capture = ready_capture(output);
    let delivery = capture.queues[&0].delivery.clone();
    let slots: Vec<_> = (0..16)
        .map(|_| capture.reserve_boundary().unwrap().unwrap())
        .collect();
    let pending = capture.change(vec![0], true).unwrap().unwrap();
    assert!(capture.changes.is_empty());
    assert!(!delivery.retired.load(Ordering::Acquire));
    drop(slots);
    assert!(capture.change(pending, true).unwrap().is_none());
    assert_eq!(
        input.boundaries.try_recv().unwrap().cause,
        MonitorChangeCause::Applied
    );
    for _ in 0..16 {
        assert!(capture.change(vec![9], true).unwrap().is_none());
    }
    assert_eq!(capture.change(vec![9], true).unwrap(), Some(vec![9]));
    assert_eq!(
        input.boundaries.try_recv().unwrap().cause,
        MonitorChangeCause::Rejected
    );
    assert_eq!(capture.active, [0]);
    assert!(!delivery.retired.load(Ordering::Acquire));
    drop(input);
    assert!(capture.change(vec![0], true).is_err());
}

#[cfg(test)]
#[tokio::test]
async fn memory_pressure_discards_queued_pixels_once_and_resumes_with_a_keyframe() {
    use tailnet_desk_capture::{FrameSource, MockFrameSource};
    let (output, mut input) = channel();
    let mut capture = ready_capture(output);
    let mut source = MockFrameSource::new(8, 8);
    source.select_monitor(0).unwrap();
    let mut queue = |capture: &mut Capture| {
        let frame = PendingFrame {
            capture_us: 0,
            image: source.capture_frame(0).unwrap().unwrap(),
            key: capture.keys.contains(&0),
            profile: QualityProfile::SharpText,
            fps: 30,
            coalesced_span: 0,
            idle_at: None,
            source: PictureSource::default(),
        };
        assert!(capture.queue(0, 0, frame).unwrap());
    };
    capture.update_pressure(Pressure::Low);
    queue(&mut capture);
    let stale = input.frames.try_recv().unwrap();
    assert!(!stale.slot.lock().unwrap().as_ref().unwrap().key);

    capture.update_pressure(Pressure::Critical);
    assert!(stale.delivery.retired.load(Ordering::Acquire));
    assert!(stale.slot.lock().unwrap().is_none());
    assert!(capture.output.unseen.hides(None, &capture.active));
    let trimmed = async || {
        tokio::select! {
            biased;
            () = input.trim.notified() => true,
            () = std::future::ready(()) => false,
        }
    };
    assert!(trimmed().await);
    assert!(!capture.update_pressure(Pressure::Critical));
    assert!(!trimmed().await);
    assert!(capture.ready && capture.retry.is_empty());
    assert!(capture.update_pressure(Pressure::Normal));
    queue(&mut capture);
    let fresh = input.frames.try_recv().unwrap();
    assert!(!fresh.delivery.retired.load(Ordering::Acquire));
    let frame = fresh.slot.lock().unwrap().take().unwrap();
    assert!(frame.key);
    assert!(capture.output.unseen.hides(None, &capture.active));
}

#[cfg(test)]
mod tests;

struct Boundary {
    epoch: u64,
    ids: Vec<u32>,
    cause: MonitorChangeCause,
    code: Option<ErrorCode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CursorStateNotice {
    epoch: u64,
    monitor_id: u32,
    baked_in_video: bool,
    shape: RemoteCursorShape,
}

#[derive(Clone)]
pub(super) struct Bridge {
    pub privacy: Arc<PrivacyGate>,
    pub snapshot: watch::Sender<Arc<SessionSnapshot>>,
    pub layouts: watch::Sender<Vec<MonitorInfo>>,
    pub refresh: Arc<AtomicBool>,
}

pub(super) struct CaptureOutput {
    clock: PictureClock,
    pressure: Pressure,
    trim: Arc<Notify>,
    frames: mpsc::Sender<Snapshot>,
    boundaries: mpsc::Sender<Boundary>,
    cursor_states: mpsc::Sender<CursorStateNotice>,
    force_keys: Arc<Mutex<HashSet<u32>>>,
    /// Shared with the reader, which lets no input through to these screens.
    unseen: super::Unseen,
    thread: Arc<OnceLock<thread::Thread>>,
    waker: Arc<OnceLock<pipeline::PacerWaker>>,
}

impl CaptureOutput {
    pub(super) fn control_waker(&self) -> impl Fn() + Send + Sync + 'static {
        let thread = self.thread.clone();
        let waker = self.waker.clone();
        move || wake_capture(&thread, &waker)
    }

    fn publish_cursor_states(
        &self,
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
    }
}

// Either half can stop first. Release the spare buffers after its pictures.
struct ReleaseFrames;

impl Drop for ReleaseFrames {
    fn drop(&mut self) {
        tailnet_desk_capture::release_cached_frames();
    }
}

pub(super) struct WriteInput {
    clock: PictureClock,
    trim: Arc<Notify>,
    unseen: super::Unseen,
    privacy: Arc<PrivacyGate>,
    host: Option<(AppHandle, SessionInfoDto)>,
    cursor_state_negotiated: bool,
    frames: mpsc::Receiver<Snapshot>,
    boundaries: mpsc::Receiver<Boundary>,
    cursor_states: mpsc::Receiver<CursorStateNotice>,
    force_keys: Arc<Mutex<HashSet<u32>>>,
    // Drop after closing the frame receiver so capture sees shutdown on wake.
    wake: WakeCapture,
    _release: ReleaseFrames,
}

struct WakeCapture {
    thread: Arc<OnceLock<thread::Thread>>,
    waker: Arc<OnceLock<pipeline::PacerWaker>>,
}

fn wake_capture(thread: &OnceLock<thread::Thread>, waker: &OnceLock<pipeline::PacerWaker>) {
    if let Some(waker) = waker.get() {
        waker.wake();
    } else if let Some(thread) = thread.get() {
        thread.unpark();
    }
}

impl Drop for WakeCapture {
    fn drop(&mut self) {
        wake_capture(&self.thread, &self.waker);
    }
}

/// `input` lets nothing through to the screens that this output cannot capture.
pub(super) fn channel_for(input: &super::HostSessionGuard) -> (CaptureOutput, WriteInput) {
    channel_with(input.2.clone())
}

#[cfg(test)]
fn channel() -> (CaptureOutput, WriteInput) {
    channel_with(super::Unseen::default())
}

fn channel_with(unseen: super::Unseen) -> (CaptureOutput, WriteInput) {
    let (frames, frame_rx) = mpsc::channel(MAX_ACTIVE_MONITORS);
    let clock = PictureClock::default();
    let (boundaries, boundary_rx) = mpsc::channel(16);
    let (cursor_states, cursor_state_rx) = mpsc::channel(16);
    let force_keys = Arc::new(Mutex::new(HashSet::new()));
    let thread = Arc::new(OnceLock::new());
    let waker = Arc::new(OnceLock::new());
    let trim = Arc::new(Notify::new());
    (
        CaptureOutput {
            clock: clock.clone(),
            pressure: Pressure::Normal,
            trim: trim.clone(),
            frames,
            boundaries,
            cursor_states,
            force_keys: force_keys.clone(),
            unseen: unseen.clone(),
            thread: thread.clone(),
            waker: waker.clone(),
        },
        WriteInput {
            clock,
            trim,
            unseen,
            // Fail-closed until `host_write` installs the session's gate.
            privacy: Arc::default(),
            host: None,
            cursor_state_negotiated: false,
            frames: frame_rx,
            boundaries: boundary_rx,
            cursor_states: cursor_state_rx,
            force_keys,
            wake: WakeCapture { thread, waker },
            _release: ReleaseFrames,
        },
    )
}

struct Snapshot {
    generation: u64,
    epoch: u64,
    slot: FrameSlot,
    delivery: Arc<pipeline::FrameDelivery>,
}

struct PendingFrame {
    idle_at: Option<Duration>,
    capture_us: u64,
    image: RawFrame,
    key: bool,
    profile: QualityProfile,
    fps: u8,
    coalesced_span: u64,
    /// For the log only.
    source: PictureSource,
}

// Replace only unencoded snapshots. Dropping an encoded delta would invalidate
// the next dirty-rect comparison or H.264 reference frame.
type FrameSlot = Arc<Mutex<Option<PendingFrame>>>;
#[derive(Default)]
struct FrameQueue {
    unchanged: bool,
    idle_at: Option<Duration>,
    generation: u64,
    epoch: u64,
    pending: Option<FrameSlot>,
    delivery: Arc<pipeline::FrameDelivery>,
}

impl Drop for FrameQueue {
    fn drop(&mut self) {
        self.delivery.retired.store(true, Ordering::Release);
        // A blocked writer may keep the retired slot in the channel.
        if let Some(slot) = &self.pending {
            slot.lock().unwrap_or_else(|p| p.into_inner()).take();
        }
    }
}

impl FrameQueue {
    fn observe_unchanged(&mut self, now: Duration) -> bool {
        // Unencoded work is host delay, even when the desktop stands still.
        if let Some(slot) = &self.pending {
            if !slot.lock().is_ok_and(|frame| frame.is_none()) {
                return false;
            }
            self.pending = None;
        }
        // A single poll can miss a present even during continuous motion.
        let consecutive = self.unchanged;
        if consecutive {
            self.idle_at = Some(now);
        }
        self.unchanged = true;
        consecutive
    }

    fn can_coalesce(&self, id: u32) -> bool {
        self.pending.as_ref().is_some_and(|slot| {
            slot.lock().is_ok_and(|current| {
                current
                    .as_ref()
                    .is_some_and(|old| !old.key && old.image.monitor_id == id)
            })
        })
    }

    fn push(&mut self, tx: &mpsc::Sender<Snapshot>, mut frame: PendingFrame) -> R<bool> {
        self.unchanged = false;
        if let Some(slot) = &self.pending {
            let mut current = slot.lock().map_err(|_| "Frame slot unavailable")?;
            if let Some(old) = current.as_ref().filter(|old| !old.key) {
                frame.idle_at = old.idle_at;
                frame.image.include_skipped_damage(&old.image);
                if !frame.image.dirty_rects.is_empty() {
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
        match tx.try_send(Snapshot {
            generation: self.generation,
            epoch: self.epoch,
            slot: slot.clone(),
            delivery: self.delivery.clone(),
        }) {
            Ok(()) => {
                self.idle_at = None;
                self.pending = Some(slot);
            }
            // The encoder may take the coalescible slot during capture.
            Err(mpsc::error::TrySendError::Full(_)) => return Ok(false),
            Err(mpsc::error::TrySendError::Closed(_)) => return Err("Session ended".into()),
        }
        Ok(true)
    }
}

#[cfg(test)]
#[test]
fn picture_idle_pending_replacements_keep_the_original_cutoff() {
    use tailnet_desk_capture::FrameSource;
    let mut source = tailnet_desk_capture::MockFrameSource::new(8, 8);
    source.select_monitor(0).unwrap();
    let (tx, mut rx) = mpsc::channel(1);
    let mut queue = FrameQueue::default();
    let mut frame = || PendingFrame {
        capture_us: 0,
        image: source.capture_frame(0).unwrap().unwrap(),
        key: false,
        profile: QualityProfile::Auto,
        fps: 60,
        coalesced_span: 0,
        idle_at: None,
        source: PictureSource::default(),
    };
    for cutoff in [None, Some(Duration::from_secs(5))] {
        if let Some(at) = cutoff {
            assert!(!queue.observe_unchanged(Duration::ZERO));
            assert!(queue.observe_unchanged(at));
            let permit = tx.try_reserve().unwrap();
            assert!(!queue.push(&tx, frame()).unwrap());
            drop(permit);
        }
        assert!(queue.push(&tx, frame()).unwrap());
        assert!(!queue.observe_unchanged(Duration::from_secs(6)));
        assert!(!queue.observe_unchanged(Duration::from_secs(7)));
        assert!(!queue.unchanged);
        assert!(queue.push(&tx, frame()).unwrap());
        let slot = rx.try_recv().unwrap().slot;
        assert_eq!(slot.lock().unwrap().take().unwrap().idle_at, cutoff);
    }
}

#[cfg(test)]
#[test]
fn backpressure_keeps_keyframes_and_only_the_latest_unencoded_delta() {
    let (tx, mut rx) = mpsc::channel(1);
    let mut queue = FrameQueue::default();
    use tailnet_desk_capture::FrameSource;
    let mut source = tailnet_desk_capture::MockFrameSource::new(8, 8);
    source.select_monitor(0).unwrap();
    let mut push = |key| {
        let image = source.capture_frame(0).unwrap().unwrap();
        let sequence = image.sequence;
        queue
            .push(
                &tx,
                PendingFrame {
                    capture_us: 0,
                    image,
                    key,
                    profile: QualityProfile::Auto,
                    fps: 60,
                    coalesced_span: 0,
                    idle_at: None,
                    source: PictureSource::default(),
                },
            )
            .unwrap();
        sequence
    };
    let first = push(true);
    let key = rx.try_recv().unwrap().slot;
    push(false);
    push(false);
    let newest = push(false);
    assert_eq!(key.lock().unwrap().take().unwrap().image.sequence, first);
    let latest = rx.try_recv().unwrap().slot;
    assert_eq!(
        latest.lock().unwrap().take().unwrap().image.sequence,
        newest
    );
    assert!(rx.try_recv().is_err());
    push(false);
    let forced = push(true);
    let key = rx.try_recv().unwrap().slot;
    push(false);
    let protected = key.lock().unwrap().take().unwrap();
    assert!(protected.key);
    assert_eq!(protected.image.sequence, forced);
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

fn combined_video_epoch(snapshot_epoch: u64, media_epoch: u32) -> u64 {
    ((snapshot_epoch & 0xFFFF_FFFF) << 32) | u64::from(media_epoch)
}

/// Most capture errors are over by then.
const RETRY_DELAY: Duration = Duration::from_millis(100);
/// The same after the first failure to open it again.
const REOPEN_DELAY: Duration = Duration::from_millis(500);
const MEMORY_RECHECK: Duration = Duration::from_millis(250);

struct Capture {
    source: MultiMonitorCaptureManager,
    output: CaptureOutput,
    active: Vec<u32>,
    queues: HashMap<u32, FrameQueue>,
    keys: HashSet<u32>,
    retry: HashMap<u32, Instant>,
    /// Since when a screen could not be captured. Opening it again proves nothing, only a
    /// picture does.
    failing: HashMap<u32, Instant>,
    /// Failed attempts in a row to reopen one of several monitors.
    retry_failures: HashMap<u32, u32>,
    changes: VecDeque<Instant>,
    epoch: u64,
    media_epoch: u32,
    ready: bool,
    layout: Vec<MonitorInfo>,
    tagged: bool,
    cursor_state_negotiated: bool,
    published_cursor: HashMap<u32, (bool, RemoteCursorShape)>,
}

impl Capture {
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

    /// A viewer that opens a window drops the shape that came before the window was ready.
    fn resend_cursor_states(&self) {
        for (&monitor_id, &(baked_in_video, shape)) in &self.published_cursor {
            let _ = self.output.cursor_states.try_send(CursorStateNotice {
                epoch: self.epoch,
                monitor_id,
                baked_in_video,
                shape,
            });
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

    // Retire queued pre-epoch frames, cached capture snapshots, and request
    // fresh keyframes without tearing down a healthy capture session.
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
            self.output.unseen.add(&self.active);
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
        let keep_ready = self.ready
            && state.desktop == DesktopKind::Default
            && self.layout == state.monitors
            && self.active == state.active_ids;
        self.epoch = state.epoch;
        self.active.clone_from(&state.active_ids);
        self.layout.clone_from(&state.monitors);
        self.clear_cursor_states();
        if keep_ready {
            self.refresh_media_epoch(media_epoch);
        } else {
            self.invalidate(media_epoch);
        }
    }

    fn sync_snapshot_before_refresh(
        &mut self,
        bridge: &Bridge,
        deferred: &mut Option<ControlCommand>,
        deferred_since: &mut Option<Instant>,
        next_check: &mut Instant,
        start: Instant,
    ) -> Arc<SessionSnapshot> {
        let current = bridge.snapshot.borrow().clone();
        if self.epoch != current.epoch {
            self.transition(&current, bridge.privacy.media_epoch());
            *deferred = None;
            *deferred_since = None;
            if !self.ready {
                *next_check = start;
            }
        }
        current
    }

    fn sync_snapshot_after_refresh(
        &mut self,
        bridge: &Bridge,
        deferred: &mut Option<ControlCommand>,
        deferred_since: &mut Option<Instant>,
        next_check: &mut Instant,
        held: &mut bool,
    ) {
        // Re-sync after `capture.refresh()` so a `StateBarrier(1)` epoch bump
        // during slow DXGI initialization does not emit a stale `epoch=0` Boundary.
        let latest = bridge.snapshot.borrow().clone();
        if self.epoch != latest.epoch {
            self.transition(&latest, bridge.privacy.media_epoch());
            *deferred = None;
            *deferred_since = None;
            if !self.ready {
                *next_check = Instant::now();
            }
            if latest.desktop != DesktopKind::Default && !*held {
                self.invalidate(bridge.privacy.media_epoch());
                *held = true;
            }
        }
    }

    fn drain_paused_commands(
        &mut self,
        commands: &mut mpsc::Receiver<ControlCommand>,
        deferred: &mut Option<ControlCommand>,
        quality: &mut StreamQuality,
    ) {
        while let Some(cmd) = deferred.take().or_else(|| commands.try_recv().ok()) {
            match cmd {
                // The viewer may never see a short pause and then waits for this answer.
                // One that did see it expects a late answer and ignores it.
                ControlCommand::SetActiveMonitors { .. }
                    if self.tagged && !self.active.is_empty() =>
                {
                    match self.reserve_boundary() {
                        Ok(Some(slot)) => {
                            slot.send(Boundary {
                                epoch: self.epoch,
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
        bridge: &Bridge,
        commands: &mut mpsc::Receiver<ControlCommand>,
        deferred: &mut Option<ControlCommand>,
        deferred_since: &mut Option<Instant>,
        mut held: bool,
        next_check: &mut Instant,
        quality: &mut StreamQuality,
    ) -> R<()> {
        // Retry a parked selection at most once per tick. A legacy viewer has
        // already switched locally and gets no ACK: during memory pressure its
        // latest choice can replace the parked one without blocking controls.
        let mut next = deferred.take();
        while let Some(command) = next.take().or_else(|| commands.try_recv().ok()) {
            match command {
                ControlCommand::SetActiveMonitors { monitor_ids } => {
                    self.sync_snapshot_after_refresh(
                        bridge,
                        deferred,
                        deferred_since,
                        next_check,
                        &mut held,
                    );
                    let defer = !held
                        && deferred_since
                            .is_none_or(|since| since.elapsed() < Duration::from_secs(2));
                    if let Some(ids) = self.change(monitor_ids, defer)? {
                        deferred_since.get_or_insert_with(Instant::now);
                        *deferred = Some(ControlCommand::SetActiveMonitors { monitor_ids: ids });
                        if self.tagged || !self.output.pressure.is_critical() {
                            break;
                        }
                    } else {
                        *deferred = None;
                        *deferred_since = None;
                    }
                    continue;
                }
                ControlCommand::SelectMonitor { monitor_id } => {
                    next = Some(ControlCommand::SetActiveMonitors {
                        monitor_ids: vec![monitor_id],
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
                    // Not in a test: it would act on the display of this PC.
                    if !cfg!(test) {
                        tailnet_desk_input::wake_console_display(false);
                    }
                    self.resend_cursor_states();
                }
                _ => return Err("Unexpected capture command".into()),
            }
            self.keys.extend(self.active.iter().copied());
        }
        Ok(())
    }

    fn reserve_boundary(&self) -> R<Option<mpsc::OwnedPermit<Boundary>>> {
        match self.output.boundaries.clone().try_reserve_owned() {
            Ok(slot) => Ok(Some(slot)),
            Err(mpsc::error::TrySendError::Full(_)) => Ok(None),
            Err(mpsc::error::TrySendError::Closed(_)) => Err("Session ended".into()),
        }
    }

    fn boundary(
        &mut self,
        slot: mpsc::OwnedPermit<Boundary>,
        ids: Vec<u32>,
        cause: MonitorChangeCause,
        code: Option<ErrorCode>,
    ) {
        // Retained monitors keep their reference frames and in-flight chunks.
        self.queues.retain(|id, _| ids.contains(id));
        self.retry.retain(|id, _| ids.contains(id));
        self.failing.retain(|id, _| ids.contains(id));
        self.retry_failures.retain(|id, _| ids.contains(id));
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
            ids,
            cause,
            code,
        });
    }

    // Return the selection for retry without changing the active outputs.
    fn change(&mut self, ids: Vec<u32>, defer_until_ready: bool) -> R<Option<Vec<u32>>> {
        if self.active.is_empty() {
            // An empty layout has its own notification. ActiveMonitors
            // cannot represent zero outputs.
            return Ok(None);
        }
        // Keep valid selections queued during startup/recovery (for both legacy
        // and multi-monitor streams) instead of immediately failing with
        // CaptureUnavailable while DXGI is reopening.
        let valid = valid_selection(&ids, &self.layout);
        let unchanged = self.active == ids;
        let ready = self.ready && (unchanged || !self.output.pressure.is_critical());
        if !ready && valid && (!self.tagged || defer_until_ready) {
            return Ok(Some(ids));
        }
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
                self.boundary(slot, ids, MonitorChangeCause::Applied, None);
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
            self.active.clone(),
            MonitorChangeCause::Rejected,
            Some(error),
        );
        Ok(None)
    }

    fn open_all(&mut self, ids: &[u32]) -> bool {
        match self.source.set_active_monitors(ids) {
            Ok(_) => true,
            Err(CaptureError::MemoryPressure) => {
                self.memory_failed();
                false
            }
            Err(_) => false,
        }
    }

    fn refresh(&mut self, bridge: &Bridge, dynamic: bool, force: &mut bool) -> R<()> {
        let result = self.reopen(bridge, dynamic, force);
        if !self.ready {
            self.queues.clear();
            self.output.unseen.add(&self.active);
        }
        result
    }

    fn reopen(&mut self, bridge: &Bridge, dynamic: bool, force: &mut bool) -> R<()> {
        let live = match self.source.refresh_monitors() {
            Ok(live) => live,
            Err(CaptureError::NoActiveOutputs) => vec![],
            Err(CaptureError::MemoryPressure) => {
                self.memory_failed();
                return Ok(());
            }
            // A transient enumeration failure is not evidence of removal.
            Err(_) => return Ok(()),
        };
        if *force || *bridge.layouts.borrow() != live {
            bridge.layouts.send_replace(live.clone());
            *force = false;
        }
        if dynamic && self.layout != live {
            // Never capture a changed mode under an old wire epoch. The host
            // validates and publishes the new snapshot after the layout notice.
            self.invalidate(self.media_epoch);
            return Ok(());
        }
        if !dynamic {
            let retained = retained_ids(&self.active, &self.layout, &live);
            if retained.is_empty() {
                return Err("No subscribed monitor available".into());
            }
            if retained != self.active {
                self.ready = false;
                let Some(slot) = self.reserve_boundary()? else {
                    return Ok(());
                };
                self.boundary(slot, retained, MonitorChangeCause::Removed, None);
            }
            self.layout
                .retain(|old| live.iter().any(|m| m.id == old.id && same_mode(old, m)));
        }
        if self.ready || self.active.is_empty() || self.output.pressure.is_critical() {
            return Ok(());
        }
        // Keep this manager's output ID registry. Recreate retained duplication
        // devices too: even an unchanged mode loses its cache after a hold.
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
        for id in self.active.clone() {
            if failed.contains(&id) {
                self.stays_closed(id);
            } else if retained.contains(&id) {
                self.retry.insert(id, Instant::now());
            }
            self.keys.insert(id);
        }
    }

    fn hide(&mut self, id: u32) {
        self.queues.remove(&id);
        self.keys.insert(id);
        self.output.unseen.add(&[id]);
    }

    /// `id` could not be opened, so the viewer does not see it as it is.
    fn stays_closed(&mut self, id: u32) {
        self.failing.entry(id).or_insert_with(Instant::now);
        self.hide(id);
        self.retry_later(id);
    }

    /// Opening a capture blocks this thread, so a monitor that keeps failing is tried
    /// less and less often while others are streaming.
    fn retry_later(&mut self, id: u32) {
        let failures = self.retry_failures.entry(id).or_default();
        let shift = if self.active.len() > 1 { *failures } else { 0 };
        *failures = failures.saturating_add(1);
        let delay = REOPEN_DELAY * (1 << shift.min(3));
        self.retry.insert(id, Instant::now() + delay);
    }

    /// There is no new picture of `id` because of an error.
    fn failed(&mut self, id: u32) {
        if let Some(queue) = self.queues.get_mut(&id) {
            queue.unchanged = false;
        }
        let since = *self.failing.entry(id).or_insert_with(Instant::now);
        if since.elapsed() >= RETRY_DELAY {
            self.hide(id);
        }
    }

    fn poll(
        &mut self,
        id: u32,
        profile: QualityProfile,
        fps: u8,
        privacy: &PrivacyGate,
        generation: u64,
    ) -> R<bool> {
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
                    self.stays_closed(id);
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
        let started = Instant::now();
        let key = self.keys.contains(&id);
        let wait_ms = if self.active.len() == 1 { 16 } else { 0 };
        let captured = if key {
            self.source.capture_keyframe(id, wait_ms)
        } else {
            self.source.capture_next(id, wait_ms)
        };
        let image = match captured {
            Ok(Some(image)) => image,
            Ok(None) => {
                // Only right if the picture before this one is on show.
                if self.failing.contains_key(&id) {
                    self.failed(id);
                } else if !key && privacy.permits(generation) {
                    if let Some(queue) = self.queues.get_mut(&id) {
                        if queue.generation == generation
                            && queue.epoch == self.epoch
                            && queue.observe_unchanged(self.output.clock.time())
                            && pipeline::FrameDelivery::take_refresh(
                                &mut queue.delivery,
                                started,
                                profile,
                                fps,
                            )
                        {
                            // Capture fresh pixels through the normal gates on the next tick.
                            self.keys.insert(id);
                        }
                    }
                }
                return Ok(false);
            }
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
                self.failed(id);
                self.invalidate(self.media_epoch);
                return Ok(false);
            }
            Err(_) => {
                self.failed(id);
                self.retry.insert(id, Instant::now() + RETRY_DELAY);
                return Ok(false);
            }
        };
        // The capture manager guards the desktop before and after acquisition.
        let capture_us = started.elapsed().as_micros() as u64;
        if image.monitor_id != id
            || !self
                .layout
                .iter()
                .any(|m| m.id == id && m.width == image.width && m.height == image.height)
        {
            // A changed mode requires a new geometry negotiation. Do not send
            // the new pixels before refresh can detach the affected output.
            self.failed(id);
            self.invalidate(self.media_epoch);
            return Ok(false);
        }
        if !privacy.permits(generation) {
            return Ok(false);
        }
        let frame = PendingFrame {
            capture_us,
            image,
            key,
            profile,
            fps,
            coalesced_span: 0,
            idle_at: None,
            source: self.source.picture_source(id),
        };
        self.queue(id, generation, frame)
    }

    fn queue(&mut self, id: u32, generation: u64, frame: PendingFrame) -> R<bool> {
        let queued = self
            .queues
            .entry(id)
            .or_insert_with(|| FrameQueue {
                generation,
                epoch: self.epoch,
                pending: None,
                unchanged: false,
                idle_at: None,
                delivery: Arc::default(),
            })
            .push(&self.output.frames, frame)?;
        if queued {
            self.keys.remove(&id);
            self.failing.remove(&id);
        } else {
            // A skipped acquisition breaks the next delta's damage chain.
            self.keys.insert(id);
        }
        Ok(queued)
    }
}

pub(super) fn capture(
    mut source: MultiMonitorCaptureManager,
    info: SessionInfoDto,
    mut commands: mpsc::Receiver<ControlCommand>,
    output: CaptureOutput,
    video: bool,
    bridge: Bridge,
) -> R<()> {
    let _release = ReleaseFrames;
    let pacer = pipeline::FramePacer::new();
    let _ = output.waker.set(pacer.waker());
    let _ = output.thread.set(thread::current());
    source.set_view_only(info.view_only);
    let initial = bridge.snapshot.borrow().clone();
    let initial_media_epoch = bridge.privacy.media_epoch();
    source.invalidate_epoch(combined_video_epoch(initial.epoch, initial_media_epoch));
    let dynamic = negotiated(&info, EXT_VIRTUAL_DISPLAY);
    let mut capture = Capture {
        source,
        output,
        active: initial.active_ids.clone(),
        queues: HashMap::new(),
        keys: HashSet::new(),
        retry: HashMap::new(),
        retry_failures: HashMap::new(),
        changes: VecDeque::new(),
        epoch: initial.epoch,
        media_epoch: initial_media_epoch,
        ready: false,
        layout: initial.monitors.clone(),
        tagged: negotiated(&info, EXT_MULTI_MONITOR_STREAM),
        cursor_state_negotiated: negotiated(&info, EXT_HOST_CURSOR_STATE),
        published_cursor: HashMap::new(),
        failing: HashMap::new(),
    };
    let mut next_check = Instant::now();
    let mut next_round = next_check;
    let mut quality = StreamQuality::new(info.quality, info.target_fps, capture.tagged, next_check);
    let mut held = false;
    let mut force = initial.monitors.is_empty();
    let mut cursor = 0;
    let mut deferred = None;
    let mut deferred_since: Option<Instant> = None;
    let mut generation = bridge.privacy.generation();
    while !capture.output.frames.is_closed() {
        let start = Instant::now();
        if capture.update_pressure(pressure()) {
            next_round = start;
            next_check = start;
        }
        if !bridge.privacy.permits(generation) {
            match bridge.privacy.video_epoch_if_allowed() {
                Some(media_epoch) => {
                    if capture.ready && !held {
                        capture.refresh_media_epoch(media_epoch);
                    } else {
                        capture.invalidate(media_epoch);
                        next_check = Instant::now();
                    }
                    generation = bridge.privacy.generation_for_epoch(media_epoch);
                }
                None => {
                    let next = bridge.privacy.generation();
                    let media_epoch = bridge.privacy.media_epoch();
                    if !held || generation != next {
                        capture.invalidate(media_epoch);
                        held = true;
                        next_check = Instant::now();
                        generation = next;
                    }
                    // Keep control backpressure from blocking Ping or Disconnect while preserving SetQuality.
                    deferred_since = None;
                    capture.drain_paused_commands(&mut commands, &mut deferred, &mut quality);
                    pacer.wait(Duration::from_millis(50));
                    continue;
                }
            }
        }
        let current = capture.sync_snapshot_before_refresh(
            &bridge,
            &mut deferred,
            &mut deferred_since,
            &mut next_check,
            start,
        );
        if current.desktop != DesktopKind::Default
            || query_active_input_desktop().ok() != Some(DesktopKind::Default)
        {
            if !held {
                capture.invalidate(bridge.privacy.media_epoch());
                held = true;
                next_check = start;
            }
        } else {
            if held {
                held = false;
                force = true;
                next_check = start;
            }
            if bridge.refresh.swap(false, Ordering::AcqRel) {
                force = true;
                next_check = start;
            }
            if start >= next_check {
                capture.refresh(&bridge, dynamic, &mut force)?;
                next_check = Instant::now()
                    + if capture.ready || capture.output.pressure.is_critical() {
                        Duration::from_secs(1)
                    } else {
                        Duration::from_millis(300)
                    };
            }
        }
        capture.sync_snapshot_after_refresh(
            &bridge,
            &mut deferred,
            &mut deferred_since,
            &mut next_check,
            &mut held,
        );
        capture.drain_commands(
            &bridge,
            &mut commands,
            &mut deferred,
            &mut deferred_since,
            held,
            &mut next_check,
            &mut quality,
        )?;
        let level = capture.output.pressure;
        if level.is_critical() {
            pacer.wait(MEMORY_RECHECK);
            continue;
        }
        // A control wake still drains commands, but cannot bypass the memory cap.
        if level.is_low() && start < next_round {
            pacer.wait(
                next_round
                    .saturating_duration_since(Instant::now())
                    .min(MEMORY_RECHECK),
            );
            continue;
        }
        if held || !capture.ready || capture.active.is_empty() {
            pacer.wait(Duration::from_millis(50));
            continue;
        }
        if let Ok(mut forced) = capture.output.force_keys.lock() {
            for id in forced.drain() {
                if capture.active.contains(&id) {
                    capture.keys.insert(id);
                }
            }
        }
        let outputs = capture.active.len();
        let (profile, fps) = match quality.frame_settings(start) {
            Ok(settings) => settings,
            Err(delay) => {
                pacer.wait(delay);
                continue;
            }
        };
        let fps = level.cap_fps(fps);
        let profile = pipeline::profile(video, profile);
        let mut produced = false;
        for offset in 0..outputs {
            if !capture.ready
                || capture.output.pressure.is_critical()
                || bridge.snapshot.borrow().epoch != capture.epoch
            {
                break;
            }
            let id = capture.active[(cursor + offset) % outputs];
            produced |= capture.poll(id, profile, fps, &bridge.privacy, generation)?;
            capture.sync_cursor_states();
            if !capture.ready {
                next_check = Instant::now() + Duration::from_millis(100);
            }
        }
        cursor = (cursor + 1) % outputs;
        let delay =
            pipeline::capture_delay(outputs, produced || level.is_low(), fps, start.elapsed());
        if capture.output.pressure.is_low() {
            next_round = Instant::now() + delay;
            pacer.wait(delay.min(MEMORY_RECHECK));
        } else if !delay.is_zero() {
            pacer.wait(delay);
        }
    }
    Ok(())
}

/// Failures in a row after which the viewer is told, about three seconds in.
const STALLED_AFTER: u32 = 7;

/// An encoder that keeps failing. Each attempt creates one, which is expensive.
#[derive(Default)]
struct Stall {
    failures: u32,
    // No frame is encoded until then.
    retry_at: Option<tokio::time::Instant>,
}

impl Stall {
    // The first retry is immediate, because most failures are over at once.
    fn failed(&mut self) {
        self.failures = self.failures.saturating_add(1);
        self.retry_at = self.failures.checked_sub(2).map(|n| {
            let delay = Duration::from_millis(100 << n.min(6)).min(Duration::from_secs(5));
            tokio::time::Instant::now() + delay
        });
    }
}

#[derive(Default)]
struct Encoders {
    epoch: u64,
    encoders: HashMap<u32, (bool, AdaptiveEncoder, u64)>,
    sequences: HashMap<u32, u64>,
    last_capture_seq: HashMap<u32, u64>,
    force_key: HashSet<u32>,
    stalls: HashMap<u32, Stall>,
    // Notified once when a stall gets long.
    stalled: Arc<Notify>,
    clock: PictureClock,
    trim: Option<Arc<Notify>>,
}

fn is_recoverable_encode_error(err: &CaptureError) -> bool {
    matches!(
        err,
        CaptureError::AccessLost
            | CaptureError::DesktopSwitchAccessLost
            | CaptureError::DisplayModeChanged
            | CaptureError::Backend(_)
            | CaptureError::EncodeFailed(_)
            | CaptureError::NoHardwareEncoder { .. }
            | CaptureError::StaleEpoch { .. }
    )
}

enum EncodeOutcome {
    Packets {
        monitor_id: u32,
        packets: Vec<Vec<u8>>,
        sample: FrameSample,
        picture: SentPicture,
    },
    Dropped(u32),
    MemoryPressure(u32),
    // Waits for the next attempt. The key frame is requested then.
    Skipped,
}

struct PacketBatch {
    monitor_id: u32,
    generation: u64,
    sample: FrameSample,
    picture: SentPicture,
    epoch: u64,
    delivery: Arc<pipeline::FrameDelivery>,
    sent_any: bool,
    packets: std::vec::IntoIter<Vec<u8>>,
}

impl PacketBatch {
    // Without tags the viewer has a single assembler for all monitors.
    fn stream(&self, tagged: bool) -> u32 {
        if tagged {
            self.monitor_id
        } else {
            0
        }
    }

    // Do not start a frame whose capture queue was already retired.
    fn into_pending(self) -> Option<Self> {
        (!self.delivery.retired.load(Ordering::Acquire)).then_some(self)
    }

    fn next(&mut self, tagged: bool, epoch: u64, active_ids: &[u32]) -> Option<Vec<u8>> {
        // A wire epoch reset or ActiveMonitors removal resets the viewer's
        // chunk assembler. Without either, never abandon chunks 1..K-1 of an
        // already-started multi-chunk frame solely because `retired` flipped
        // during DXGI invalidation.
        if self.epoch != epoch
            || (tagged && !active_ids.contains(&self.monitor_id))
            || (!self.sent_any && self.delivery.retired.load(Ordering::Acquire))
        {
            None
        } else {
            let packet = self.packets.next()?;
            self.sent_any = true;
            Some(packet)
        }
    }
}

impl Encoders {
    fn trim_memory(&mut self) {
        self.last_capture_seq.clear();
        for (_, encoder, _) in self.encoders.values_mut() {
            encoder.trim_memory();
        }
    }

    async fn align(&mut self, snapshot: Arc<SessionSnapshot>) -> Result<(), String> {
        let reset = self.epoch != snapshot.epoch;
        if reset {
            self.epoch = snapshot.epoch;
            self.sequences.clear();
            self.last_capture_seq.clear();
            self.force_key.clear();
            self.stalls.clear();
        } else {
            self.last_capture_seq
                .retain(|id, _| snapshot.active_ids.contains(id));
            self.force_key.retain(|id| snapshot.active_ids.contains(id));
            self.stalls.retain(|id, _| snapshot.active_ids.contains(id));
        }
        if self.encoders.is_empty()
            || (!reset
                && self
                    .encoders
                    .keys()
                    .all(|id| snapshot.active_ids.contains(id)))
        {
            return Ok(());
        }

        // Retiring an MF encoder can wait on its driver thread. Finish cleanup
        // before allocating replacement GPU sessions, off the TLS event loop.
        let mut encoders = std::mem::take(&mut self.encoders);
        self.encoders = tokio::task::spawn_blocking(move || {
            encoders.retain(|id, _| !reset && snapshot.active_ids.contains(id));
            encoders
        })
        .await
        .map_err(|_| "Encoder cleanup stopped".to_owned())?;
        Ok(())
    }

    async fn next(
        &mut self,
        source: &mut mpsc::Receiver<Snapshot>,
        tagged: bool,
        mut state: watch::Receiver<Arc<SessionSnapshot>>,
        privacy: &Arc<PrivacyGate>,
        force_keys: &Arc<Mutex<HashSet<u32>>>,
        wake: &WakeCapture,
    ) -> R<PacketBatch> {
        loop {
            let current = state.borrow_and_update().clone();
            self.align(current).await?;
            let retry_at = self.stalls.values().filter_map(|s| s.retry_at).min();
            let Snapshot {
                generation,
                epoch,
                slot,
                delivery,
            } = tokio::select! {
                biased;
                changed = state.changed() => {
                    changed.map_err(|_| "Session ended")?;
                    continue;
                }
                () = async {
                    match retry_at {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => {
                    let now = tokio::time::Instant::now();
                    if let Ok(mut keys) = force_keys.lock() {
                        for (id, stall) in &mut self.stalls {
                            if stall.retry_at.is_some_and(|at| at <= now) {
                                stall.retry_at = None;
                                keys.insert(*id);
                            }
                        }
                    }
                    wake_capture(&wake.thread, &wake.waker);
                    continue;
                }
                () = async {
                    match &self.trim {
                        Some(trim) => trim.notified().await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.trim_memory();
                    continue;
                }
                frame = source.recv() => frame.ok_or("Capture ended")?,
            };
            if state.has_changed().map_err(|_| "Session ended")? {
                let current = state.borrow_and_update().clone();
                self.align(current).await?;
            }
            if !privacy.permits(generation)
                || epoch != self.epoch
                || delivery.retired.load(Ordering::Acquire)
            {
                continue;
            }
            let mut encoders = std::mem::take(self);
            let gate = privacy.clone();
            let (next, outcome) = blocking(move || {
                let outcome = gate
                    .permits(generation)
                    .then(|| encoders.encode(slot, tagged, generation));
                Ok((encoders, outcome))
            })
            .await?;
            *self = next;
            if !privacy.permits(generation)
                || epoch != state.borrow().epoch
                || delivery.retired.load(Ordering::Acquire)
            {
                continue;
            }
            let Some(outcome) = outcome else { continue };
            match outcome? {
                EncodeOutcome::Skipped => {}
                EncodeOutcome::MemoryPressure(monitor_id) => {
                    // This is not an encoder stall. Keep its retry state and wake
                    // capture to retire the rest of this picture generation.
                    if let Ok(mut keys) = force_keys.lock() {
                        keys.insert(monitor_id);
                    }
                    wake_capture(&wake.thread, &wake.waker);
                }
                EncodeOutcome::Dropped(monitor_id) => {
                    let stall = self.stalls.entry(monitor_id).or_default();
                    stall.failed();
                    if stall.failures == STALLED_AFTER {
                        self.stalled.notify_one();
                    }
                    if stall.retry_at.is_some() {
                        continue;
                    }
                    if let Ok(mut keys) = force_keys.lock() {
                        keys.insert(monitor_id);
                    }
                    wake_capture(&wake.thread, &wake.waker);
                    continue;
                }
                EncodeOutcome::Packets {
                    monitor_id,
                    packets,
                    sample,
                    picture,
                } => {
                    return Ok(PacketBatch {
                        monitor_id,
                        generation,
                        sample,
                        picture,
                        epoch,
                        delivery,
                        sent_any: false,
                        packets: packets.into_iter(),
                    });
                }
            }
        }
    }
    fn encode(&mut self, slot: FrameSlot, tagged: bool, generation: u64) -> R<EncodeOutcome> {
        let mut frame = slot
            .lock()
            .map_err(|_| "Frame slot unavailable")?
            .take()
            .ok_or("Missing frame")?;
        let started = Instant::now();
        let id = frame.image.monitor_id;
        if pressure().is_critical() {
            self.force_key.insert(id);
            return Ok(EncodeOutcome::MemoryPressure(id));
        }
        if self.stalls.get(&id).is_some_and(|s| s.retry_at.is_some()) {
            return Ok(EncodeOutcome::Skipped);
        }
        let video = frame.profile != QualityProfile::SharpText;
        // Drop an old encoder before requesting any replacement GPU resources.
        if self
            .encoders
            .get(&id)
            .is_some_and(|(using_video, ..)| *using_video != video)
        {
            self.encoders.remove(&id);
            self.last_capture_seq.remove(&id);
        }
        let (_, encoder, previous_epoch) = self.encoders.entry(id).or_insert_with(|| {
            (
                video,
                if video {
                    AdaptiveEncoder::new()
                } else {
                    AdaptiveEncoder::new_tiles_only(64, true)
                },
                generation,
            )
        });
        let force_key = self.force_key.remove(&id);
        let key = frame.key || force_key;
        let capture_seq = frame.image.sequence;
        if let Some(&prev_seq) = self.last_capture_seq.get(&id) {
            if capture_seq != prev_seq.wrapping_add(1).wrapping_add(frame.coalesced_span) {
                frame.image.dirty_rects.clear();
            }
        }
        let next_sequence = self.sequences.get(&id).copied().unwrap_or(0) + 1;
        frame.image.sequence = next_sequence;
        encoder.set_profile(frame.profile, frame.fps);
        // Without tags a picture is one packet. A larger one could take too long to send.
        if tagged {
            let now = self.clock.time();
            // The first picture after a pause has no elapsed work to charge.
            let since_idle = if *previous_epoch != generation {
                *previous_epoch = generation;
                Some(Duration::ZERO)
            } else {
                frame.idle_at.map(|at| now.saturating_sub(at))
            };
            encoder.advance_time(now, since_idle);
        }
        let max = if tagged {
            16 * 1024
        } else {
            MAX_FRAME_PAYLOAD_BYTES
        };
        let batch = match encoder.encode_chunks_tagged(&frame.image, key, max, tagged) {
            Ok(batch) if !batch.packets.is_empty() => batch,
            Ok(_) => {
                tracing::warn!(
                    monitor_id = id,
                    "dropping empty encoded frame; requesting keyframe"
                );
                self.encoders.remove(&id);
                self.last_capture_seq.remove(&id);
                self.force_key.insert(id);
                return Ok(EncodeOutcome::Dropped(id));
            }
            Err(CaptureError::MemoryPressure) => {
                allocation_failed();
                self.force_key.insert(id);
                return Ok(EncodeOutcome::MemoryPressure(id));
            }
            Err(err) if is_recoverable_encode_error(&err) => {
                tracing::warn!(
                    monitor_id = id,
                    error = %err,
                    "dropping frame after transient encoder error; requesting keyframe"
                );
                self.encoders.remove(&id);
                self.last_capture_seq.remove(&id);
                self.force_key.insert(id);
                return Ok(EncodeOutcome::Dropped(id));
            }
            Err(err) => return Err(err.to_string()),
        };
        self.stalls.remove(&id);
        *self.sequences.entry(id).or_default() = next_sequence;
        self.last_capture_seq.insert(id, capture_seq);
        let encoded_codec = encoder.codec();
        let (codec, reason) = match (video, encoded_codec) {
            (false, _) => ("tiles", "sharpText"),
            // This host never uses the GPU ladder.
            (_, VideoCodec::H264AnnexB) => ("h264-cpu", "hostInApp"),
            _ => ("tiles", "h264Unavailable"),
        };
        let picture = SentPicture {
            size: (frame.image.width, frame.image.height),
            source: frame.source,
            codec,
            why: Why::new(reason),
        };
        let sample = FrameSample {
            capture_us: frame.capture_us,
            encode_us: started.elapsed().as_micros() as u64,
            wire_bytes: 0,
            auto_video: batch.h264_delta
                && tagged
                && frame.profile == QualityProfile::Auto
                && frame.fps >= 20
                && !key,
        };
        Ok(EncodeOutcome::Packets {
            monitor_id: id,
            packets: batch.packets,
            sample,
            picture,
        })
    }
}

pub(super) async fn host_write(
    writer: &mut (impl AsyncWrite + Unpin),
    mut input: WriteInput,
    responses: mpsc::Receiver<WireMessage>,
    bridge: Bridge,
    app: &AppHandle,
    info: &SessionInfoDto,
    clipboard: crate::clipboard::Frames,
) -> R<()> {
    input.privacy = bridge.privacy.clone();
    input.cursor_state_negotiated = negotiated(info, EXT_HOST_CURSOR_STATE);
    input.host = Some((app.clone(), info.clone()));
    let tagged = negotiated(info, EXT_MULTI_MONITOR_STREAM);
    let thread = input.wake.thread.clone();
    let waker = input.wake.waker.clone();
    let packets = write_packets(
        writer,
        input,
        responses,
        &bridge.snapshot,
        tagged,
        clipboard,
        |epoch, ids| {
            use tauri::Manager;
            let state = app.state::<crate::state::AppState>();
            super::apply_subscription(&state, &info.session_id, epoch, ids, &bridge.snapshot)
        },
    );
    tokio::pin!(packets);
    // The session's reader and display manager set the shared refresh flag
    // in the same select as this writer. Forward their wakes even when TLS
    // is pending, without adding a polling timer to the idle session.
    std::future::poll_fn(|cx| {
        if bridge.privacy.video_epoch_if_allowed().is_some()
            && bridge.refresh.load(Ordering::Acquire)
        {
            wake_capture(&thread, &waker);
        }
        std::future::Future::poll(packets.as_mut(), cx)
    })
    .await
}

// A suspended write must recheck authority when the socket becomes writable.
// Never splice a control message into a partially sent wire frame: close that
// transport and use the normal (still paused) resume path instead.
async fn write_private_frame_with_watch(
    writer: &mut (impl AsyncWrite + Unpin),
    bytes: &[u8],
    gate: &PrivacyGate,
    changes: &mut watch::Receiver<u64>,
    generation: u64,
    may_begin: impl Fn() -> bool,
    flush: bool,
) -> Result<bool, String> {
    let Some(epoch) = gate.epoch_for_generation(generation) else {
        return Ok(false);
    };
    changes.borrow_and_update();
    tailnet_desk_service::write_gated_frame(
        writer,
        bytes,
        changes,
        || gate.allow_video_for_epoch(epoch),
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
    may_begin: impl Fn() -> bool,
    flush: bool,
) -> Result<bool, String> {
    let mut changes = gate.subscribe();
    write_private_frame_with_watch(
        writer,
        bytes,
        gate,
        &mut changes,
        generation,
        may_begin,
        flush,
    )
    .await
}

/// Whether the normal desktop is shown, with the screens of `epoch` if one is given. The
/// desktop can change while the socket takes nothing, and only the snapshot tells.
fn still_shown(snapshot: &watch::Sender<Arc<SessionSnapshot>>, epoch: Option<u64>) -> bool {
    let current = snapshot.borrow();
    current.desktop == DesktopKind::Default && epoch.is_none_or(|epoch| current.epoch == epoch)
}

async fn write_clipboard_with_watch(
    writer: &mut (impl AsyncWrite + Unpin),
    bytes: &[u8],
    gate: &PrivacyGate,
    changes: &mut watch::Receiver<u64>,
    generation: u64,
    snapshot: &watch::Sender<Arc<SessionSnapshot>>,
) -> Result<bool, String> {
    let may_begin = || still_shown(snapshot, None);
    write_private_frame_with_watch(writer, bytes, gate, changes, generation, may_begin, true).await
}

#[cfg(test)]
async fn write_clipboard(
    writer: &mut (impl AsyncWrite + Unpin),
    bytes: &[u8],
    gate: &PrivacyGate,
    generation: u64,
    snapshot: &watch::Sender<Arc<SessionSnapshot>>,
) -> Result<bool, String> {
    let mut changes = gate.subscribe();
    write_clipboard_with_watch(writer, bytes, gate, &mut changes, generation, snapshot).await
}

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

/// Gives up a picture. If its first part is out, the viewer still waits for the rest and
/// would take the next picture of that stream for it, so `cut_off` remembers the stream.
fn abandon(pending: &mut Option<PacketBatch>, tagged: bool, cut_off: &mut HashSet<u32>) {
    if let Some(batch) = pending.take().filter(|batch| batch.sent_any) {
        cut_off.insert(batch.stream(tagged));
    }
}

/// What tells the viewer about a pause or its end. If it starts over, nothing is cut off.
fn pause_messages(
    info: &SessionInfoDto,
    current: &SessionSnapshot,
    paused: bool,
    cut_off: &mut HashSet<u32>,
) -> Vec<WireMessage> {
    let mut messages = Vec::new();
    let Some(message) = privacy::privacy_message(info, current, paused) else {
        return messages;
    };
    // A viewer without the pause message starts over only when it loses the desktop, not
    // when it gets it back.
    let starts_over = matches!(
        message,
        WireMessage::HostPrivacyState { .. }
            | WireMessage::DesktopStateChanged {
                controllable: false,
                uipi_blocked: false,
                ..
            }
    );
    if !starts_over && !cut_off.is_empty() {
        // The pause ended before the viewer heard of it.
        messages.extend(privacy::privacy_message(info, current, true));
    }
    cut_off.clear();
    messages.push(message);
    let legacy = !negotiated(info, EXT_HOST_PRIVACY_PAUSE);
    if legacy && !paused && current.desktop == DesktopKind::Default {
        messages.push(WireMessage::StateBarrier {
            epoch: current.epoch,
        });
    }
    messages
}

/// How often to look whether the viewer has confirmed the layout.
const BOUNDARY_RETRY: Duration = Duration::from_millis(20);

/// `waiting` could not be applied yet and stays ahead of later ones. True: it waited.
async fn next_boundary(
    boundaries: &mut mpsc::Receiver<Boundary>,
    waiting: &mut Option<(Boundary, tokio::time::Instant)>,
) -> Option<(Boundary, bool)> {
    if let Some((_, retry_at)) = waiting {
        tokio::time::sleep_until(*retry_at).await;
        return waiting.take().map(|(boundary, _)| (boundary, true));
    }
    boundaries.recv().await.map(|boundary| (boundary, false))
}

// `apply` returns false while the viewer still has to confirm the current layout.
async fn write_packets(
    writer: &mut (impl AsyncWrite + Unpin),
    mut input: WriteInput,
    mut responses: mpsc::Receiver<WireMessage>,
    snapshot: &watch::Sender<Arc<SessionSnapshot>>,
    tagged: bool,
    mut clipboard: crate::clipboard::Frames,
    apply: impl Fn(u64, Vec<u32>) -> R<bool>,
) -> R<()> {
    // Reserve before encoding: at most one batch is ahead of the writer,
    // even when a single TLS write is blocked for the entire frame budget.
    let (tx, mut encoded_next) = mpsc::channel(1);
    let stalled = Arc::new(Notify::new());
    let clock = input.clock;
    let encode = async {
        let mut encoders = Encoders {
            stalled: stalled.clone(),
            clock: clock.clone(),
            trim: Some(input.trim.clone()),
            ..Default::default()
        };
        loop {
            // The writer may be blocked partway through a large picture.
            let permit = tokio::select! {
                biased;
                () = input.trim.notified() => {
                    encoders.trim_memory();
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
                    &input.privacy,
                    &input.force_keys,
                    &input.wake,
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
        let mut log = PictureLog::default();
        let mut beat = tokio::time::interval(Duration::from_secs(3));
        beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_clip = false;
        let mut cursor_states_closed = false;
        let mut announced = 0;
        let gate = &input.privacy;
        let mut changes = gate.subscribe();
        let mut frame_changes = gate.subscribe();
        let mut announced_generation = 0;
        if gate.generation() != 0 {
            changes.mark_changed();
        }
        let legacy = input
            .host
            .as_ref()
            .is_some_and(|(_, info)| !negotiated(info, EXT_HOST_PRIVACY_PAUSE));
        let mut pending: Option<PacketBatch> = None;
        let mut deferred_policy_layout: Option<WireMessage> = None;
        let mut deferred_elevation: Option<WireMessage> = None;
        let mut waiting = None;
        // Streams of which the viewer has only the first part of a picture.
        let mut cut_off = HashSet::new();
        loop {
            // A boundary can interrupt both encoding and a tagged transfer,
            // but never an individual packet write. Retained output chunks
            // resume after the acknowledgement without resetting the codec.
            tokio::select! {
                biased;
                _ = changes.changed() => {
                    announced_generation = *changes.borrow_and_update();
                    abandon(&mut pending, tagged, &mut cut_off);
                    wake_capture(&input.wake.thread, &input.wake.waker);
                    let current = snapshot.borrow().clone();
                    if let Some((app, initial)) = &input.host {
                        use tauri::Manager;
                        let live = app.state::<crate::state::AppState>()
                            .info(&initial.session_id)?.ok_or("Session ended")?;
                        for message in pause_messages(&live, &current, gate.paused(), &mut cut_off) {
                            write(writer, message).await?;
                        }
                    }
                }
                _ = beat.tick() => {
                    write(writer, WireMessage::Pong { timestamp_ms: crate::state::now_unix()? * 1000 }).await?;
                }
                message = responses.recv() => {
                    let mut message = message.ok_or("Session ended")?;
                    if matches!(message, WireMessage::HostCurtainState { .. }) {
                        if let Some((app, info)) = &input.host {
                            privacy::publish_curtain(app, &info.session_id, &mut message)?;
                        }
                    }
                    if gate.paused() && legacy && matches!(message,
                        WireMessage::DesktopStateChanged { .. } | WireMessage::StateBarrier { .. }) {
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
                        // Defer same-epoch policy-only layout updates until the current
                        // in-flight multi-chunk frame finishes so both new viewers and
                        // legacy viewers (which reset chunk assemblers on every
                        // MonitorLayoutChanged) stay immune to chunk sequence desync.
                        deferred_policy_layout = Some(message);
                        continue;
                    }
                    // An elevated window coming or going changes input, not the picture.
                    let elevation = matches!(
                        &message,
                        WireMessage::DesktopStateChanged {
                            epoch,
                            desktop: DesktopKind::Default,
                            controllable,
                            uipi_blocked,
                        } if *epoch <= announced && (*controllable || *uipi_blocked)
                    );
                    if elevation && pending.as_ref().is_some_and(|b| b.sent_any) {
                        deferred_elevation = Some(message);
                        continue;
                    }
                    if matches!(message, WireMessage::DesktopStateChanged { .. }) {
                        deferred_elevation = None;
                    }
                    let resets_assemblers = !elevation && match &message {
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
                        | WireMessage::StateBarrier { epoch } = &message {
                        announced = announced.max(*epoch);
                    }
                    write(writer, message).await?;
                    if resets_assemblers {
                        pending = None;
                        cut_off.clear();
                    }
                }
                _ = std::future::ready(()),
                    if deferred_elevation.is_some()
                        && pending.as_ref().is_none_or(|b| !b.sent_any) =>
                {
                    if let Some(message) = deferred_elevation.take() {
                        write(writer, message).await?;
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
                            write(writer, message).await?;
                        }
                    }
                }
                // A viewer that waits for this gives up after a while, so it does not wait for
                // the end of a large picture, and neither for a notice that does. That one is
                // sent with the monitors that are chosen by then.
                boundary = next_boundary(&mut input.boundaries, &mut waiting), if tagged || (pending.is_none() && deferred_policy_layout.is_none()) => {
                    let (Boundary { epoch, ids, cause, code }, waited) =
                        boundary.ok_or("Capture ended")?;
                    if epoch < announced || epoch != snapshot.borrow().epoch {
                        continue;
                    }
                    // Tell the viewer only about a selection that is in effect.
                    if cause != MonitorChangeCause::Rejected && !apply(epoch, ids.clone())? {
                        let retry_at = tokio::time::Instant::now() + BOUNDARY_RETRY;
                        waiting = Some((Boundary { epoch, ids, cause, code }, retry_at));
                        continue;
                    }
                    if waited {
                        // The first picture of a new screen was dropped meanwhile.
                        if let Ok(mut keys) = input.force_keys.lock() {
                            keys.extend(&ids);
                        }
                        wake_capture(&input.wake.thread, &input.wake.waker);
                    }
                    if tagged {
                        write(writer, WireMessage::ActiveMonitors {
                            monitor_ids: ids.clone(), cause, code,
                        }).await?;
                        // The viewer forgets what it has of a monitor that leaves.
                        if cause != MonitorChangeCause::Rejected {
                            pending.take_if(|batch| !ids.contains(&batch.monitor_id));
                            cut_off.retain(|id| ids.contains(id));
                        }
                    }
                }
                notice = input.cursor_states.recv(),
                    if !cursor_states_closed
                        && input.cursor_state_negotiated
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
                    let current = snapshot.borrow().clone();
                    if epoch < announced || epoch != current.epoch {
                        continue;
                    }
                    if !gate.permits(announced_generation)
                        || current.desktop != DesktopKind::Default
                    {
                        continue;
                    }
                    if (baked_in_video || shape != RemoteCursorShape::Default) && !current.active_ids.contains(&monitor_id) {
                        continue;
                    }
                    write(
                        writer,
                        WireMessage::HostCursorState {
                            monitor_id,
                            baked_in_video,
                            shape: Some(shape),
                        },
                    )
                    .await?;
                }
                () = stalled.notified() => {
                    write(writer, WireMessage::Error {
                        code: ErrorCode::Internal,
                        message: PICTURE_STALLED.into(),
                    }).await?;
                }
                batch = encoded_next.recv(), if pending.is_none() => {
                    pending = batch.ok_or("Encoder stopped")??.into_pending();
                }
                // One clipboard chunk per turn when video is also ready.
                // Control replies and the heartbeat take priority over both.
                chunk = clipboard.recv(), if !last_clip || pending.is_none() => {
                    let Some(bytes) = chunk.ok_or("Session ended")?.into_wire() else {continue};
                    if bytes.len() <= MAX_CLIPBOARD_TEXT_WIRE_BYTES {
                        clock
                            .stand_still(write_clipboard_with_watch(
                                writer,
                                &bytes,
                                gate,
                                &mut frame_changes,
                                announced_generation,
                                snapshot,
                            ))
                            .await?;
                    }
                    last_clip = true;
                }
                _ = std::future::ready(()), if pending.is_some() => {
                    let current = snapshot.borrow().clone();
                    if !gate.permits(announced_generation) || current.desktop != DesktopKind::Default || current.epoch < announced || current.active_ids.is_empty() {
                        abandon(&mut pending, tagged, &mut cut_off);
                        continue;
                    }
                    let batch = pending.as_mut().expect("guarded by pending.is_some()");
                    let begun = batch.sent_any;
                    if !begun && cut_off.contains(&batch.stream(tagged)) {
                        // Nothing else would tell the viewer to start over.
                        return Err(PICTURE_STALLED.into());
                    }
                    let Some(packet) = batch.next(tagged, current.epoch, &current.active_ids) else {
                        abandon(&mut pending, tagged, &mut cut_off);
                        continue;
                    };
                    let may_begin = || {
                        still_shown(snapshot, Some(current.epoch))
                            && (begun || !batch.delivery.retired.load(Ordering::Acquire))
                    };
                    let written = clock
                        .stand_still(write_private_frame_with_watch(
                            writer,
                            &packet,
                            gate,
                            &mut frame_changes,
                            batch.generation,
                            may_begin,
                            false,
                        ))
                        .await?;
                    if !written {
                        batch.sent_any = begun;
                        abandon(&mut pending, tagged, &mut cut_off);
                        continue;
                    }
                    batch.sample.wire_bytes += packet.len() as u64;
                    if batch.packets.len() == 0 {
                        let now = Instant::now();
                        stats.record(batch.sample);
                        batch.delivery.written(now, batch.picture.size, batch.sample);
                        log.keep(|id| current.monitors.iter().any(|m| m.id == id));
                        log.sent(batch.monitor_id, now, &batch.picture);
                        // The layout or privacy generation can change while TLS waits.
                        let live = snapshot.borrow();
                        if live.epoch == batch.epoch
                            && live.desktop == DesktopKind::Default
                            && live.active_ids.contains(&batch.monitor_id)
                            && gate.permits(batch.generation)
                        {
                            input.unseen.shown(batch.monitor_id, &batch.delivery.retired);
                        }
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
#[test]
fn tagged_tiles_keep_separate_reference_frames_and_sequences() {
    use tailnet_desk_capture::{FrameSource, MockFrameSource};
    let mut source = MockFrameSource::new(32, 32);
    source.select_monitor(0).unwrap();
    let mut encoders = Encoders::default();
    let mut assembler = MultiMonitorChunkAssembler::default();
    for (id, sequence) in [(0, 1), (7, 1), (0, 2), (7, 2)] {
        let mut image = source.capture_frame(0).unwrap().unwrap();
        image.monitor_id = id;
        let slot = Arc::new(Mutex::new(Some(PendingFrame {
            capture_us: 0,
            image,
            key: sequence == 1,
            profile: QualityProfile::SharpText,
            fps: 30,
            coalesced_span: 0,
            idle_at: None,
            source: PictureSource::default(),
        })));
        // Both monitors resume independently, without a timing-induced keyframe.
        let generation = sequence - 1;
        let outcome = encoders.encode(slot, true, generation).unwrap();
        let EncodeOutcome::Packets { packets, .. } = outcome else {
            panic!("expected encoded packets");
        };
        assert_eq!(encoders.encoders[&id].2, generation);
        let mut frame = None;
        for packet in packets {
            frame = assembler.push_wire_frame(&packet).unwrap();
        }
        let frame = frame.unwrap();
        assert_eq!((frame.monitor_id, frame.sequence), (id, sequence));
        assert_eq!(frame.is_keyframe, sequence == 1);
    }
}

#[cfg(test)]
#[test]
fn selection_must_be_nonempty_unique_advertised_and_bounded() {
    use tailnet_desk_capture::FrameSource;
    let mut monitors = tailnet_desk_capture::MockFrameSource::new(8, 8)
        .list_monitors()
        .unwrap();
    for id in 1..5 {
        monitors.push(MonitorInfo {
            id,
            ..monitors[0].clone()
        });
    }
    assert!(valid_selection(&[0, 1, 2, 3], &monitors));
    for ids in [&[][..], &[3, 3], &[0, 1, 2, 3, 4], &[12]] {
        assert!(!valid_selection(ids, &monitors));
    }
}

#[cfg(test)]
#[test]
fn boundary_bypasses_full_video_queue_and_retires_only_removed_streams() {
    use tailnet_desk_capture::{FrameSource, MockFrameSource};
    let (output, mut input) = channel();
    let mut source = MockFrameSource::new(8, 8);
    source.select_monitor(0).unwrap();
    let mut capture = Capture {
        source: MultiMonitorCaptureManager::new().unwrap(),
        output,
        active: vec![0, 1, 2, 3],
        queues: HashMap::new(),
        keys: HashSet::new(),
        retry: HashMap::new(),
        retry_failures: HashMap::new(),
        changes: VecDeque::new(),
        epoch: 0,
        media_epoch: 0,
        ready: true,
        layout: Vec::new(),
        tagged: true,
        cursor_state_negotiated: false,
        published_cursor: HashMap::new(),
        failing: HashMap::new(),
    };
    for &id in &capture.active {
        let mut image = source.capture_frame(0).unwrap().unwrap();
        image.monitor_id = id;
        capture
            .queues
            .entry(id)
            .or_default()
            .push(
                &capture.output.frames,
                PendingFrame {
                    capture_us: 0,
                    image,
                    key: true,
                    profile: QualityProfile::SharpText,
                    fps: 30,
                    coalesced_span: 0,
                    idle_at: None,
                    source: PictureSource::default(),
                },
            )
            .unwrap();
    }
    assert_eq!(capture.output.frames.capacity(), 0);
    let mut batches: Vec<_> = capture
        .active
        .iter()
        .map(|&id| PacketBatch {
            monitor_id: id,
            generation: 0,
            sample: FrameSample::default(),
            picture: SentPicture {
                size: (1, 1),
                source: PictureSource::default(),
                codec: "tiles",
                why: Why::default(),
            },
            epoch: 0,
            delivery: capture.queues[&id].delivery.clone(),
            sent_any: false,
            packets: vec![vec![1], vec![2]].into_iter(),
        })
        .collect();
    for batch in &mut batches {
        assert_eq!(batch.next(true, 0, &[0, 1, 2, 3]), Some(vec![1]));
    }
    let slot = capture.reserve_boundary().unwrap().unwrap();
    capture.boundary(slot, vec![1, 3], MonitorChangeCause::Applied, None);
    let active = input.boundaries.try_recv().unwrap().ids;
    assert_eq!(active, [1, 3]);
    assert_eq!(capture.output.frames.capacity(), 0);
    assert_eq!(batches[0].next(true, 0, &active), None);
    assert_eq!(batches[1].next(true, 0, &active), Some(vec![2]));
    assert_eq!(batches[2].next(false, 0, &active), Some(vec![2]));
    assert_eq!(batches[3].next(true, 0, &active), Some(vec![2]));
    assert!(input
        .frames
        .try_recv()
        .unwrap()
        .delivery
        .retired
        .load(Ordering::Acquire));
}
