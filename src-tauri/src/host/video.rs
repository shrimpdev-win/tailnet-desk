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
    pipeline::{self, FrameSample, PipelineStats},
    AdaptiveEncoder, CaptureError, MultiMonitorCaptureManager, RawFrame, VideoEncoder,
};
use tailnet_desk_protocol::*;
use tailnet_desk_service::query_active_input_desktop;
use tauri::AppHandle;
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::{mpsc, watch},
    time::timeout,
};

#[test]
fn full_ack_queue_defers_selection_without_charging_or_retiring_outputs() {
    use tailnet_desk_capture::{FrameSource, MockFrameSource};
    let (output, mut input) = channel();
    let mut capture = Capture {
        source: MultiMonitorCaptureManager::new().unwrap(),
        output,
        active: vec![0],
        queues: HashMap::from([(0, FrameQueue::default())]),
        keys: HashSet::new(),
        retry: HashMap::new(),
        changes: VecDeque::new(),
        epoch: 1,
        ready: true,
        layout: MockFrameSource::new(8, 8).list_monitors().unwrap(),
        tagged: true,
    };
    let retired = capture.queues[&0].retired.clone();
    let slots: Vec<_> = (0..16)
        .map(|_| capture.reserve_boundary().unwrap().unwrap())
        .collect();
    let pending = capture.change(vec![0]).unwrap().unwrap();
    assert!(capture.changes.is_empty());
    assert!(!retired.load(Ordering::Acquire));
    drop(slots);
    assert!(capture.change(pending).unwrap().is_none());
    assert_eq!(
        input.boundaries.try_recv().unwrap().cause,
        MonitorChangeCause::Applied
    );
    for _ in 0..16 {
        assert!(capture.change(vec![9]).unwrap().is_none());
    }
    assert_eq!(capture.change(vec![9]).unwrap(), Some(vec![9]));
    assert_eq!(
        input.boundaries.try_recv().unwrap().cause,
        MonitorChangeCause::Rejected
    );
    assert_eq!(capture.active, [0]);
    assert!(!retired.load(Ordering::Acquire));
    drop(input);
    assert!(capture.change(vec![0]).is_err());
}

#[cfg(test)]
mod tests;

struct Boundary {
    epoch: u64,
    ids: Vec<u32>,
    cause: MonitorChangeCause,
    code: Option<ErrorCode>,
}

#[derive(Clone)]
pub(super) struct Bridge {
    pub privacy: Arc<PrivacyGate>,
    pub snapshot: watch::Sender<Arc<SessionSnapshot>>,
    pub layouts: watch::Sender<Vec<MonitorInfo>>,
    pub refresh: Arc<AtomicBool>,
}

pub(super) struct CaptureOutput {
    frames: mpsc::Sender<Snapshot>,
    boundaries: mpsc::Sender<Boundary>,
    thread: Arc<OnceLock<thread::Thread>>,
    waker: Arc<OnceLock<pipeline::PacerWaker>>,
}

pub(super) struct WriteInput {
    privacy: Arc<PrivacyGate>,
    host: Option<(AppHandle, SessionInfoDto)>,
    frames: mpsc::Receiver<Snapshot>,
    boundaries: mpsc::Receiver<Boundary>,
    // Drop after closing the frame receiver so capture sees shutdown on wake.
    wake: WakeCapture,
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

pub(super) fn channel() -> (CaptureOutput, WriteInput) {
    let (frames, frame_rx) = mpsc::channel(MAX_ACTIVE_MONITORS);
    let (boundaries, boundary_rx) = mpsc::channel(16);
    let thread = Arc::new(OnceLock::new());
    let waker = Arc::new(OnceLock::new());
    (
        CaptureOutput {
            frames,
            boundaries,
            thread: thread.clone(),
            waker: waker.clone(),
        },
        WriteInput {
            privacy: Arc::default(),
            host: None,
            frames: frame_rx,
            boundaries: boundary_rx,
            wake: WakeCapture { thread, waker },
        },
    )
}

struct Snapshot {
    generation: u64,
    epoch: u64,
    slot: FrameSlot,
    retired: Arc<AtomicBool>,
}

struct PendingFrame {
    capture_us: u64,
    image: RawFrame,
    key: bool,
    profile: QualityProfile,
    fps: u8,
}

// Replace only unencoded snapshots. Dropping an encoded delta would invalidate
// the next dirty-rect comparison or H.264 reference frame.
type FrameSlot = Arc<Mutex<Option<PendingFrame>>>;
#[derive(Default)]
struct FrameQueue {
    generation: u64,
    epoch: u64,
    pending: Option<FrameSlot>,
    retired: Arc<AtomicBool>,
}

impl Drop for FrameQueue {
    fn drop(&mut self) {
        self.retired.store(true, Ordering::Release);
    }
}

impl FrameQueue {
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
        if let Some(slot) = &self.pending {
            let mut current = slot.lock().map_err(|_| "Frame slot unavailable")?;
            if let Some(old) = current.as_ref().filter(|old| !old.key) {
                frame.image.include_skipped_damage(&old.image);
                *current = Some(frame);
                return Ok(true);
            }
        }
        let slot = Arc::new(Mutex::new(Some(frame)));
        match tx.try_send(Snapshot {
            generation: self.generation,
            epoch: self.epoch,
            slot: slot.clone(),
            retired: self.retired.clone(),
        }) {
            Ok(()) => self.pending = Some(slot),
            // The encoder may take the coalescible slot during capture.
            Err(mpsc::error::TrySendError::Full(_)) => return Ok(false),
            Err(mpsc::error::TrySendError::Closed(_)) => return Err("Session ended".into()),
        }
        Ok(true)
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

// Budget even the fallback codec before admitting another screen. The
// 64x64 tiles each carry a rectangle and an independent zlib envelope.
fn tiles_fit(ids: &[u32], monitors: &[MonitorInfo]) -> bool {
    ids.iter().skip(1).all(|id| {
        monitors.iter().find(|m| m.id == *id).is_some_and(|m| {
            let (w, h) = (u64::from(m.width), u64::from(m.height));
            let tiles = w.div_ceil(64) * h.div_ceil(64);
            let bytes = w.saturating_mul(h).saturating_mul(4);
            bytes.saturating_add(tiles * (24 + 128)).saturating_add(34)
                <= MAX_ASSEMBLED_BYTES as u64
        })
    })
}

struct Capture {
    source: MultiMonitorCaptureManager,
    output: CaptureOutput,
    active: Vec<u32>,
    queues: HashMap<u32, FrameQueue>,
    keys: HashSet<u32>,
    retry: HashMap<u32, Instant>,
    changes: VecDeque<Instant>,
    epoch: u64,
    ready: bool,
    layout: Vec<MonitorInfo>,
    tagged: bool,
}

impl Capture {
    fn invalidate(&mut self) {
        self.ready = false;
        self.queues.clear();
        self.retry.clear();
        self.keys.clear();
        self.keys.extend(&self.active);
    }

    fn transition(&mut self, state: &SessionSnapshot) {
        self.epoch = state.epoch;
        self.active.clone_from(&state.active_ids);
        self.layout.clone_from(&state.monitors);
        self.invalidate();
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
        self.keys.retain(|id| ids.contains(id));
        for (index, &id) in ids.iter().enumerate() {
            if !self.active.contains(&id) || (index == 0) != (self.active.first() == Some(&id)) {
                self.keys.insert(id);
            }
        }
        self.active = ids.clone();
        slot.send(Boundary {
            epoch: self.epoch,
            ids,
            cause,
            code,
        });
    }

    // Return the original selection on backpressure. The capture loop keeps
    // polling retained outputs while this command stays ahead of later controls.
    fn change(&mut self, ids: Vec<u32>) -> R<Option<Vec<u32>>> {
        if self.active.is_empty() {
            // An empty layout has its own notification. ActiveMonitors
            // cannot represent zero outputs.
            return Ok(None);
        }
        // Legacy peers cannot receive a rejection. Keep their selection
        // queued during recovery, including a pending removal notification.
        if !self.tagged && !self.ready {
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
            if !valid_selection(&ids, &self.layout) {
                ErrorCode::ProtocolMismatch
            } else if self.ready
                && tiles_fit(&ids, &self.layout)
                && (self.active == ids || self.source.set_active_monitors(&ids).is_ok())
            {
                self.boundary(slot, ids, MonitorChangeCause::Applied, None);
                return Ok(None);
            } else {
                ErrorCode::CaptureUnavailable
            }
        };
        if !self.tagged {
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

    fn refresh(&mut self, bridge: &Bridge, dynamic: bool, force: &mut bool) -> R<()> {
        let live = match self.source.refresh_monitors() {
            Ok(live) => live,
            Err(CaptureError::NoActiveOutputs) => vec![],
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
            self.invalidate();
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
        if self.ready || self.active.is_empty() {
            return Ok(());
        }
        // Keep this manager's output ID registry. Recreate retained duplication
        // devices too: even an unchanged mode loses its cache after a hold.
        let retained = self.source.active_monitor_ids();
        if self.source.set_active_monitors(&self.active).is_err() {
            return Ok(());
        }
        self.ready = true;
        for &id in &self.active {
            if retained.contains(&id) {
                self.retry.insert(id, Instant::now());
            }
            self.keys.insert(id);
        }
        Ok(())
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
            if self.source.recover_monitor(id).is_err() {
                self.retry
                    .insert(id, Instant::now() + Duration::from_millis(500));
                return Ok(false);
            }
            self.retry.remove(&id);
            self.keys.insert(id);
        }
        if !privacy.permits(generation) {
            return Ok(false);
        }
        let started = Instant::now();
        let key = self.keys.contains(&id);
        let cached = if key {
            self.source.snapshot_or_gdi_frame(id).ok()
        } else {
            None
        };
        let image = if let Some(image) = cached {
            image
        } else {
            if !privacy.permits(generation) {
                return Ok(false);
            }
            let wait_ms = if self.active.len() == 1 { 16 } else { 0 };
            match self.source.capture_next(id, wait_ms) {
                Ok(Some(image)) => image,
                Ok(None) => return Ok(false),
                Err(
                    CaptureError::DesktopSwitchAccessLost
                    | CaptureError::DisplayModeChanged
                    | CaptureError::NoActiveOutputs
                    | CaptureError::MonitorNotFound(_),
                ) => {
                    self.invalidate();
                    return Ok(false);
                }
                Err(_) => {
                    self.retry
                        .insert(id, Instant::now() + Duration::from_millis(100));
                    return Ok(false);
                }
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
            self.invalidate();
            return Ok(false);
        }
        if !privacy.permits(generation) {
            return Ok(false);
        }
        let queued = self
            .queues
            .entry(id)
            .or_insert_with(|| FrameQueue {
                generation,
                epoch: self.epoch,
                pending: None,
                retired: Arc::default(),
            })
            .push(
                &self.output.frames,
                PendingFrame {
                    capture_us,
                    image,
                    key,
                    profile,
                    fps,
                },
            )?;
        if queued {
            self.keys.remove(&id);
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
    let pacer = pipeline::FramePacer::new();
    let _ = output.waker.set(pacer.waker());
    let _ = output.thread.set(thread::current());
    source.set_view_only(info.view_only);
    let initial = bridge.snapshot.borrow().clone();
    let dynamic = negotiated(&info, EXT_VIRTUAL_DISPLAY);
    let mut capture = Capture {
        source,
        output,
        active: initial.active_ids.clone(),
        queues: HashMap::new(),
        keys: HashSet::new(),
        retry: HashMap::new(),
        changes: VecDeque::new(),
        epoch: initial.epoch,
        ready: false,
        layout: initial.monitors.clone(),
        tagged: negotiated(&info, EXT_MULTI_MONITOR_STREAM),
    };
    let mut quality = info.quality;
    let mut fps = info.target_fps.clamp(1, 60);
    let mut next_check = Instant::now();
    let mut held = false;
    let mut force = initial.monitors.is_empty();
    let mut cursor = 0;
    let mut deferred = None;
    let mut generation = bridge.privacy.generation();
    while !capture.output.frames.is_closed() {
        if !bridge.privacy.permits(generation) {
            if !held || generation != bridge.privacy.generation() {
                capture.invalidate();
                held = true;
                generation = bridge.privacy.generation();
            }
            if bridge.privacy.paused() {
                // Keep control backpressure from blocking Ping or Disconnect.
                deferred = None;
                while let Ok(cmd) = commands.try_recv() {
                    if let ControlCommand::SetViewOnly { view_only } = cmd {
                        capture.source.set_view_only(view_only);
                    }
                }
                pacer.wait(Duration::from_millis(50));
                continue;
            }
        }
        let start = Instant::now();
        let current = bridge.snapshot.borrow().clone();
        if capture.epoch != current.epoch {
            capture.transition(&current);
            next_check = start;
        }
        if current.desktop != DesktopKind::Default
            || query_active_input_desktop().ok() != Some(DesktopKind::Default)
        {
            if !held {
                capture.invalidate();
                held = true;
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
                next_check =
                    Instant::now() + Duration::from_millis(if capture.ready { 1000 } else { 300 });
            }
        }
        while let Some(command) = deferred.take().or_else(|| commands.try_recv().ok()) {
            match command {
                ControlCommand::SetActiveMonitors { monitor_ids } => {
                    if let Some(ids) = capture.change(monitor_ids)? {
                        deferred = Some(ControlCommand::SetActiveMonitors { monitor_ids: ids });
                        break;
                    }
                    continue;
                }
                ControlCommand::SelectMonitor { monitor_id } => {
                    deferred = Some(ControlCommand::SetActiveMonitors {
                        monitor_ids: vec![monitor_id],
                    });
                    continue;
                }
                ControlCommand::SetQuality {
                    profile,
                    target_fps,
                } => {
                    quality = profile;
                    fps = target_fps.clamp(1, 60);
                }
                ControlCommand::SetViewOnly { view_only } => {
                    capture.source.set_view_only(view_only)
                }
                ControlCommand::RequestKeyframe => tailnet_desk_input::wake_console_display(false),
                _ => return Err("Unexpected capture command".into()),
            }
            capture.keys.extend(capture.active.iter().copied());
        }
        if held || !capture.ready || capture.active.is_empty() {
            pacer.wait(Duration::from_millis(50));
            continue;
        }
        let outputs = capture.active.len();
        let profile = pipeline::profile(video, quality);
        let mut produced = false;
        for offset in 0..outputs {
            if !capture.ready || bridge.snapshot.borrow().epoch != capture.epoch {
                break;
            }
            let id = capture.active[(cursor + offset) % outputs];
            produced |= capture.poll(id, profile, fps, &bridge.privacy, generation)?;
            if !capture.ready {
                next_check = Instant::now() + Duration::from_millis(100);
            }
        }
        cursor = (cursor + 1) % outputs;
        let delay = pipeline::capture_delay(outputs, produced, fps, start.elapsed());
        if !delay.is_zero() {
            pacer.wait(delay);
        }
    }
    Ok(())
}

#[derive(Default)]
struct Encoders {
    epoch: u64,
    encoders: HashMap<u32, (bool, AdaptiveEncoder)>,
    sequences: HashMap<u32, u64>,
}

struct PacketBatch {
    generation: u64,
    sample: FrameSample,
    epoch: u64,
    retired: Arc<AtomicBool>,
    packets: std::vec::IntoIter<Vec<u8>>,
}

impl PacketBatch {
    // Only an already-started legacy transfer may outlive its subscription.
    fn into_pending(self) -> Option<Self> {
        (!self.retired.load(Ordering::Acquire)).then_some(self)
    }

    fn next(&mut self, tagged: bool, epoch: u64) -> Option<Vec<u8>> {
        // A layout/desktop boundary retires all old partial frames. Ordinary
        // subscriptions may discard chunks only on a tagged stream.
        if self.epoch != epoch || (tagged && self.retired.load(Ordering::Acquire)) {
            None
        } else {
            self.packets.next()
        }
    }
}

impl Encoders {
    async fn align(&mut self, snapshot: Arc<SessionSnapshot>) -> Result<(), String> {
        let reset = self.epoch != snapshot.epoch;
        if reset {
            self.epoch = snapshot.epoch;
            self.sequences.clear();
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
    ) -> R<PacketBatch> {
        loop {
            let current = state.borrow_and_update().clone();
            self.align(current).await?;
            let Snapshot {
                generation,
                epoch,
                slot,
                retired,
            } = tokio::select! {
                biased;
                changed = state.changed() => {
                    changed.map_err(|_| "Session ended")?;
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
                || retired.load(Ordering::Acquire)
            {
                continue;
            }
            let mut encoders = std::mem::take(self);
            let gate = privacy.clone();
            let (next, packets) = blocking(move || {
                let packets = gate
                    .permits(generation)
                    .then(|| encoders.encode(slot, tagged));
                Ok((encoders, packets))
            })
            .await?;
            *self = next;
            if !privacy.permits(generation)
                || epoch != state.borrow().epoch
                || retired.load(Ordering::Acquire)
            {
                continue;
            }
            let Some(packets) = packets else { continue };
            let (packets, sample) = packets?;
            if packets.is_empty() {
                return Err("Empty encoded frame".into());
            }
            return Ok(PacketBatch {
                generation,
                sample,
                epoch,
                retired,
                packets: packets.into_iter(),
            });
        }
    }
    fn encode(&mut self, slot: FrameSlot, tagged: bool) -> R<(Vec<Vec<u8>>, FrameSample)> {
        let mut frame = slot
            .lock()
            .map_err(|_| "Frame slot unavailable")?
            .take()
            .ok_or("Missing frame")?;
        let started = Instant::now();
        let id = frame.image.monitor_id;
        let video = frame.profile != QualityProfile::SharpText;
        // Drop an old encoder before requesting any replacement GPU resources.
        if self
            .encoders
            .get(&id)
            .is_some_and(|(using_video, _)| *using_video != video)
        {
            self.encoders.remove(&id);
        }
        let (_, encoder) = self.encoders.entry(id).or_insert_with(|| {
            (
                video,
                if video {
                    AdaptiveEncoder::new()
                } else {
                    AdaptiveEncoder::new_tiles_only(64, true)
                },
            )
        });
        let sequence = self.sequences.entry(id).or_default();
        *sequence += 1;
        frame.image.sequence = *sequence;
        encoder.set_profile(frame.profile, frame.fps);
        let max = if tagged {
            16 * 1024
        } else {
            MAX_FRAME_PAYLOAD_BYTES
        };
        let packets = encoder
            .encode_chunks_tagged(&frame.image, frame.key, max, tagged)
            .map_err(|e| e.to_string())?;
        let sample = FrameSample {
            capture_us: frame.capture_us,
            encode_us: started.elapsed().as_micros() as u64,
            wire_bytes: 0,
        };
        Ok((packets, sample))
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
        |epoch, ids| super::apply_subscription(app, &info.session_id, epoch, ids, &bridge.snapshot),
    );
    tokio::pin!(packets);
    // The session's reader and display manager set the shared refresh flag
    // in the same select as this writer. Forward their wakes even when TLS
    // is pending, without adding a polling timer to the idle session.
    std::future::poll_fn(|cx| {
        if !bridge.privacy.paused() && bridge.refresh.load(Ordering::Acquire) {
            wake_capture(&thread, &waker);
        }
        std::future::Future::poll(packets.as_mut(), cx)
    })
    .await
}

// A suspended write must recheck authority when the socket becomes writable.
// Never splice a control message into a partially sent wire frame: close that
// transport and use the normal (still paused) resume path instead.
async fn write_private_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    bytes: &[u8],
    gate: &PrivacyGate,
    generation: u64,
    flush: bool,
) -> Result<bool, String> {
    let mut changes = gate.subscribe();
    let mut offset = 0;
    timeout(Duration::from_secs(5), async {
        while offset < bytes.len() {
            if !gate.permits(generation) {
                return if offset == 0 {
                    Ok(false)
                } else {
                    Err("Frame send failed".into())
                };
            }
            let len = tokio::select! {
                biased;
                _ = changes.changed() => continue,
                result = writer.write(&bytes[offset..]) => result.map_err(|_| "Frame send failed")?,
            };
            if len == 0 {
                return Err("Frame send failed".into());
            }
            offset += len;
        }
        if flush {
            writer.flush().await.map_err(|_| "Frame send failed")?;
        }
        Ok(true)
    })
    .await
    .map_err(|_| "Frame timeout".to_owned())?
}

async fn write_packets(
    writer: &mut (impl AsyncWrite + Unpin),
    mut input: WriteInput,
    mut responses: mpsc::Receiver<WireMessage>,
    snapshot: &watch::Sender<Arc<SessionSnapshot>>,
    tagged: bool,
    mut clipboard: crate::clipboard::Frames,
    apply: impl Fn(u64, Vec<u32>) -> R<()>,
) -> R<()> {
    // Reserve before encoding: at most one batch is ahead of the writer,
    // even when a single TLS write is blocked for the entire frame budget.
    let (tx, mut encoded_next) = mpsc::channel(1);
    let encode = async {
        let mut encoders = Encoders::default();
        while let Ok(permit) = tx.reserve().await {
            let batch = encoders
                .next(
                    &mut input.frames,
                    tagged,
                    snapshot.subscribe(),
                    &input.privacy,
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
        let mut beat = tokio::time::interval(Duration::from_secs(3));
        beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_clip = false;
        let mut announced = 0;
        let gate = &input.privacy;
        let mut changes = gate.subscribe();
        let mut announced_generation = 0;
        if gate.generation() != 0 {
            changes.mark_changed();
        }
        let legacy = input
            .host
            .as_ref()
            .is_some_and(|(_, info)| !negotiated(info, EXT_HOST_PRIVACY_PAUSE));
        let mut pending: Option<PacketBatch> = None;
        loop {
            // A boundary can interrupt both encoding and a tagged transfer,
            // but never an individual packet write. Retained output chunks
            // resume after the acknowledgement without resetting the codec.
            tokio::select! {
                biased;
                _ = changes.changed() => {
                    announced_generation = *changes.borrow_and_update();
                    pending = None;
                    wake_capture(&input.wake.thread, &input.wake.waker);
                    let current = snapshot.borrow().clone();
                    if let Some((app, initial)) = &input.host {
                        use tauri::Manager;
                        let live = app.state::<crate::state::AppState>()
                            .info(&initial.session_id)?.ok_or("Session ended")?;
                        if let Some(message) = privacy::privacy_message(&live, &current, gate.paused()) {
                            write(writer, message).await?;
                            if legacy && !gate.paused() && current.desktop == DesktopKind::Default {
                                write(writer, WireMessage::StateBarrier { epoch: current.epoch }).await?;
                            }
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
                    if let WireMessage::DesktopStateChanged { epoch, .. }
                        | WireMessage::MonitorLayoutChanged { epoch, .. }
                        | WireMessage::StateBarrier { epoch } = &message {
                        announced = announced.max(*epoch);
                    }
                    write(writer, message).await?;
                }
                boundary = input.boundaries.recv(), if tagged || pending.is_none() => {
                    let Boundary { epoch, ids, cause, code } = boundary.ok_or("Capture ended")?;
                    if epoch < announced || epoch != snapshot.borrow().epoch {
                        continue;
                    }
                    if tagged {
                        write(writer, WireMessage::ActiveMonitors {
                            monitor_ids: ids.clone(), cause, code,
                        }).await?;
                    }
                    if epoch == snapshot.borrow().epoch && cause != MonitorChangeCause::Rejected {
                        apply(epoch, ids)?;
                    }
                }
                batch = encoded_next.recv(), if pending.is_none() => {
                    pending = batch.ok_or("Encoder stopped")??.into_pending();
                }
                // One clipboard chunk per turn when video is also ready.
                // Control replies and the heartbeat take priority over both.
                chunk = clipboard.recv(), if !last_clip || pending.is_none() => {
                    let Some(bytes) = chunk.ok_or("Session ended")?.into_wire() else {continue};
                    if snapshot.borrow().desktop == DesktopKind::Default
                        && bytes.len() <= MAX_CLIPBOARD_TEXT_WIRE_BYTES {
                        write_private_frame(writer, &bytes, gate, announced_generation, true).await?;
                    }
                    last_clip = true;
                }
                _ = std::future::ready(()), if pending.is_some() => {
                    let current = snapshot.borrow().clone();
                    if !gate.permits(announced_generation) || current.desktop != DesktopKind::Default || current.epoch < announced || current.active_ids.is_empty() {
                        pending = None;
                        continue;
                    }
                    let batch = pending.as_mut().expect("guarded by pending.is_some()");
                    let Some(packet) = batch.next(tagged, current.epoch) else {
                        pending = None;
                        continue;
                    };
                    if !write_private_frame(writer, &packet, gate, batch.generation, false).await? {
                        pending = None;
                        continue;
                    }
                    batch.sample.wire_bytes += packet.len() as u64;
                    if batch.packets.len() == 0 {
                        stats.record(batch.sample);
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
        })));
        let (packets, _) = encoders.encode(slot, true).unwrap();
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
    monitors[1].width = 3840;
    monitors[1].height = 2160;
    assert!(tiles_fit(&[0, 1], &monitors));
    monitors[1].width = 7680;
    monitors[1].height = 4320;
    assert!(!tiles_fit(&[0, 1], &monitors));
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
        changes: VecDeque::new(),
        epoch: 0,
        ready: true,
        layout: Vec::new(),
        tagged: true,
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
                },
            )
            .unwrap();
    }
    assert_eq!(capture.output.frames.capacity(), 0);
    let mut batches: Vec<_> = capture
        .active
        .iter()
        .map(|id| PacketBatch {
            generation: 0,
            sample: FrameSample::default(),
            epoch: 0,
            retired: capture.queues[id].retired.clone(),
            packets: vec![vec![1], vec![2]].into_iter(),
        })
        .collect();
    for batch in &mut batches {
        assert_eq!(batch.next(true, 0), Some(vec![1]));
    }
    let slot = capture.reserve_boundary().unwrap().unwrap();
    capture.boundary(slot, vec![1, 3], MonitorChangeCause::Applied, None);
    assert_eq!(input.boundaries.try_recv().unwrap().ids, [1, 3]);
    assert_eq!(capture.output.frames.capacity(), 0);
    assert_eq!(batches[0].next(true, 0), None);
    assert_eq!(batches[1].next(true, 0), Some(vec![2]));
    assert_eq!(batches[2].next(false, 0), Some(vec![2]));
    assert_eq!(batches[3].next(true, 0), Some(vec![2]));
    assert!(input
        .frames
        .try_recv()
        .unwrap()
        .retired
        .load(Ordering::Acquire));
}
