//! Dedicated capture thread and adaptive video/control wire writer for `--host-worker`.
use super::{
    clipboard::OutboundClipBatch,
    session::{
        is_desktop_controllable, now_unix, write_raw_frame, write_wire_message, SessionShared,
        SessionSnapshot,
    },
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use tailnet_desk_capture::{
    AdaptiveEncoder, CaptureError, MultiMonitorCaptureManager, RawFrame, VideoEncoder,
};
use tailnet_desk_protocol::{
    ControlCommand, DesktopKind, ErrorCode, MonitorChangeCause, MonitorInfo, QualityProfile,
    WireMessage, MAX_ACTIVE_MONITORS, MAX_ASSEMBLED_BYTES, MAX_FRAME_PAYLOAD_BYTES,
};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::{mpsc, watch},
    time::timeout,
};

pub(super) struct Boundary {
    pub(super) epoch: u64,
    pub(super) ids: Vec<u32>,
    pub(super) cause: MonitorChangeCause,
    pub(super) code: Option<ErrorCode>,
}

#[derive(Clone)]
pub(super) struct VideoBridge {
    pub(super) snapshot: watch::Sender<Arc<SessionSnapshot>>,
    pub(super) layouts: watch::Sender<Vec<MonitorInfo>>,
}

pub(super) struct CaptureTx {
    frames: mpsc::Sender<QueuedSnapshot>,
    boundaries: mpsc::Sender<Boundary>,
}

pub(super) struct WriterRx {
    frames: mpsc::Receiver<QueuedSnapshot>,
    boundaries: mpsc::Receiver<Boundary>,
}

pub(super) fn video_channel() -> (CaptureTx, WriterRx) {
    let (frames, frame_rx) = mpsc::channel(MAX_ACTIVE_MONITORS);
    let (boundaries, boundary_rx) = mpsc::channel(16);
    (
        CaptureTx { frames, boundaries },
        WriterRx {
            frames: frame_rx,
            boundaries: boundary_rx,
        },
    )
}

struct QueuedSnapshot {
    epoch: u64,
    slot: FrameSlot,
    retired: Arc<AtomicBool>,
}

struct PendingFrame {
    image: RawFrame,
    key: bool,
    profile: QualityProfile,
    fps: u8,
}

type FrameSlot = Arc<Mutex<Option<PendingFrame>>>;

#[derive(Default)]
struct FrameQueue {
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
    fn push(
        &mut self,
        tx: &mpsc::Sender<QueuedSnapshot>,
        frame: PendingFrame,
    ) -> Result<(), String> {
        if let Some(slot) = &self.pending {
            let mut current = slot.lock().map_err(|_| "Frame slot unavailable")?;
            if current.as_ref().is_some_and(|old| !old.key) {
                *current = Some(frame);
                return Ok(());
            }
        }
        let slot = Arc::new(Mutex::new(Some(frame)));
        tx.try_send(QueuedSnapshot {
            epoch: self.epoch,
            slot: slot.clone(),
            retired: self.retired.clone(),
        })
        .map_err(|_| "Session ended".to_owned())?;
        self.pending = Some(slot);
        Ok(())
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

struct CaptureLoop {
    source: MultiMonitorCaptureManager,
    output: CaptureTx,
    active: Vec<u32>,
    queues: HashMap<u32, FrameQueue>,
    keys: HashSet<u32>,
    retry: HashMap<u32, Instant>,
    changes: VecDeque<Instant>,
    epoch: u64,
    ready: bool,
    layout: Vec<MonitorInfo>,
    desktop: DesktopKind,
    tagged: bool,
    allow_uac: bool,
}

impl CaptureLoop {
    fn invalidate(&mut self) {
        self.ready = false;
        self.queues.clear();
        self.retry.clear();
        self.keys.clear();
        self.keys.extend(&self.active);
    }

    fn transition(&mut self, state: &SessionSnapshot) {
        self.epoch = state.epoch;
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
        self.active.clone_from(&state.active_ids);
        self.layout.clone_from(&state.monitors);
        if self.allow_uac != state.allow_uac {
            self.allow_uac = state.allow_uac;
            self.source.set_allow_secure_desktop(self.allow_uac);
        }
        self.invalidate();
    }

    fn boundary(
        &mut self,
        ids: Vec<u32>,
        cause: MonitorChangeCause,
        code: Option<ErrorCode>,
    ) -> Result<(), String> {
        self.queues.retain(|id, _| ids.contains(id));
        self.retry.retain(|id, _| ids.contains(id));
        self.keys.retain(|id| ids.contains(id));
        for (index, &id) in ids.iter().enumerate() {
            if !self.active.contains(&id) || (index == 0) != (self.active.first() == Some(&id)) {
                self.keys.insert(id);
            }
        }
        self.active = ids.clone();
        self.output
            .boundaries
            .try_send(Boundary {
                epoch: self.epoch,
                ids,
                cause,
                code,
            })
            .map_err(|_| "Session ended".to_owned())
    }

    fn change(&mut self, ids: Vec<u32>) -> Result<(), String> {
        if self.active.is_empty() || (!self.tagged && !self.ready) {
            return Ok(());
        }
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
                return self.boundary(ids, MonitorChangeCause::Applied, None);
            } else {
                ErrorCode::CaptureUnavailable
            }
        };
        if !self.tagged {
            return Err("Monitor unavailable".into());
        }
        self.boundary(
            self.active.clone(),
            MonitorChangeCause::Rejected,
            Some(error),
        )
    }

    fn refresh(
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
            Err(_) => return Ok(()),
        };
        if *force || *bridge.layouts.borrow() != live {
            bridge.layouts.send_replace(live.clone());
            *force = false;
        }
        if dynamic && self.layout != live {
            self.invalidate();
            return Ok(());
        }
        if !dynamic {
            let retained = retained_ids(&self.active, &self.layout, &live);
            if retained.is_empty() {
                return Err("No subscribed monitor available".into());
            }
            self.layout
                .retain(|old| live.iter().any(|m| m.id == old.id && same_mode(old, m)));
            if retained != self.active {
                self.ready = false;
                self.boundary(retained, MonitorChangeCause::Removed, None)?;
            }
        }
        if self.ready || self.active.is_empty() {
            return Ok(());
        }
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

    fn poll(&mut self, id: u32, profile: QualityProfile, fps: u8) -> Result<(), String> {
        if self.output.frames.capacity() == 0 {
            return Ok(());
        }
        if let Some(&not_before) = self.retry.get(&id) {
            if Instant::now() < not_before {
                return Ok(());
            }
            if self.source.recover_monitor(id).is_err() {
                self.retry
                    .insert(id, Instant::now() + Duration::from_millis(100));
                return Ok(());
            }
            self.retry.remove(&id);
            self.keys.insert(id);
        }
        let key = self.keys.contains(&id);
        let cached = if key {
            self.source.snapshot_or_gdi_frame(id).ok()
        } else {
            None
        };
        let image = if let Some(image) = cached {
            image
        } else {
            let wait_ms = if self.active.len() == 1 { 16 } else { 0 };
            match self.source.capture_next(id, wait_ms) {
                Ok(Some(image)) => image,
                Ok(None) => return Ok(()),
                Err(
                    CaptureError::DesktopSwitchAccessLost
                    | CaptureError::DisplayModeChanged
                    | CaptureError::NoActiveOutputs
                    | CaptureError::MonitorNotFound(_),
                ) => {
                    self.invalidate();
                    return Ok(());
                }
                Err(_) => {
                    self.retry
                        .insert(id, Instant::now() + Duration::from_millis(100));
                    return Ok(());
                }
            }
        };
        let live_desktop = crate::query_active_input_desktop().unwrap_or(DesktopKind::Unknown);
        if live_desktop != self.desktop
            || !is_desktop_controllable(live_desktop, self.allow_uac)
            || image.monitor_id != id
            || !self
                .layout
                .iter()
                .any(|m| m.id == id && m.width == image.width && m.height == image.height)
        {
            self.invalidate();
            return Ok(());
        }
        self.queues
            .entry(id)
            .or_insert_with(|| FrameQueue {
                epoch: self.epoch,
                pending: None,
                retired: Arc::default(),
            })
            .push(
                &self.output.frames,
                PendingFrame {
                    image,
                    key,
                    profile,
                    fps,
                },
            )?;
        self.keys.remove(&id);
        Ok(())
    }
}

pub(super) struct CaptureParams {
    pub(super) view_only: bool,
    pub(super) allow_uac: bool,
    pub(super) h264: bool,
    pub(super) tagged: bool,
    pub(super) dynamic: bool,
}

#[derive(Clone)]
pub(super) struct CaptureRefresh {
    requested: Arc<AtomicBool>,
    thread: thread::Thread,
}

impl CaptureRefresh {
    #[cfg(test)]
    pub(super) fn for_test() -> Self {
        Self {
            requested: Arc::default(),
            thread: thread::current(),
        }
    }

    pub(super) fn request(&self) {
        self.requested.store(true, Ordering::Release);
        self.thread.unpark();
    }
}

/// Spawns capture on a dedicated OS thread so `SetThreadDesktop` never collides with
/// Tokio worker threads or Win32 clipboard message windows.
pub(super) fn spawn_capture_thread(
    mut source: MultiMonitorCaptureManager,
    params: CaptureParams,
    mut commands: mpsc::Receiver<ControlCommand>,
    output: CaptureTx,
    bridge: VideoBridge,
) -> Result<CaptureRefresh, String> {
    let requested = Arc::new(AtomicBool::new(false));
    let refresh = requested.clone();
    let handle = thread::Builder::new()
        .name("svc-host-capture".into())
        .spawn(move || {
            source.set_view_only(params.view_only);
            source.set_allow_secure_desktop(params.allow_uac);
            let initial = bridge.snapshot.borrow().clone();
            let mut cap = CaptureLoop {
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
                desktop: initial.desktop,
                tagged: params.tagged,
                allow_uac: params.allow_uac,
            };
            let mut quality = QualityProfile::Auto;
            let mut fps = 60u8;
            let mut next_check = Instant::now();
            let mut held = false;
            let mut force = initial.monitors.is_empty();
            let mut cursor = 0usize;

            while !cap.output.frames.is_closed() {
                let start = Instant::now();
                let current = bridge.snapshot.borrow().clone();
                if cap.epoch != current.epoch || cap.allow_uac != current.allow_uac {
                    cap.transition(&current);
                    next_check = start;
                }
                let live_desktop =
                    crate::query_active_input_desktop().unwrap_or(DesktopKind::Unknown);
                let controllable_now = live_desktop == current.desktop
                    && is_desktop_controllable(live_desktop, current.allow_uac);
                if !controllable_now {
                    if !held {
                        cap.invalidate();
                        held = true;
                    }
                } else {
                    if held {
                        held = false;
                        force = true;
                        next_check = start;
                    }
                    if refresh.swap(false, Ordering::AcqRel) || start >= next_check {
                        if cap.refresh(&bridge, params.dynamic, &mut force).is_err() {
                            break;
                        }
                        next_check = Instant::now()
                            + Duration::from_millis(if cap.ready { 1000 } else { 100 });
                    }
                }

                while let Ok(command) = commands.try_recv() {
                    match command {
                        ControlCommand::SetActiveMonitors { monitor_ids } => {
                            if cap.change(monitor_ids).is_err() {
                                return;
                            }
                            continue;
                        }
                        ControlCommand::SelectMonitor { monitor_id } => {
                            if cap.change(vec![monitor_id]).is_err() {
                                return;
                            }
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
                            cap.source.set_view_only(view_only);
                        }
                        ControlCommand::RequestKeyframe => {
                            tailnet_desk_input::wake_console_display(cap.allow_uac);
                            next_check = start;
                            for deadline in cap.retry.values_mut() {
                                *deadline = start;
                            }
                        }
                        _ => return,
                    }
                    cap.keys.extend(cap.active.iter().copied());
                }

                if held || !cap.ready || cap.active.is_empty() {
                    thread::park_timeout(Duration::from_millis(50));
                    continue;
                }

                for _ in 0..cap.active.len() {
                    if !cap.ready
                        || cap.output.frames.capacity() == 0
                        || bridge.snapshot.borrow().epoch != cap.epoch
                    {
                        break;
                    }
                    let index = cursor % cap.active.len();
                    cursor = index + 1;
                    let id = cap.active[index];
                    let profile = if params.h264 && index == 0 {
                        quality
                    } else {
                        QualityProfile::SharpText
                    };
                    if cap.poll(id, profile, fps).is_err() {
                        return;
                    }
                    if !cap.ready {
                        next_check = Instant::now() + Duration::from_millis(100);
                    }
                }

                let frame_budget = Duration::from_secs(1) / u32::from(fps.max(1));
                let sleep_for = frame_budget.saturating_sub(start.elapsed());
                if !sleep_for.is_zero() {
                    thread::park_timeout(sleep_for);
                }
            }
        })
        .map_err(|_| "Capture thread unavailable".to_owned())?;
    Ok(CaptureRefresh {
        requested,
        thread: handle.thread().clone(),
    })
}

#[derive(Default)]
struct Encoders {
    epoch: u64,
    encoders: HashMap<u32, (bool, AdaptiveEncoder)>,
    sequences: HashMap<u32, u64>,
}

struct PacketBatch {
    epoch: u64,
    retired: Arc<AtomicBool>,
    packets: std::vec::IntoIter<Vec<u8>>,
}

impl PacketBatch {
    fn next(&mut self, tagged: bool, epoch: u64) -> Option<Vec<u8>> {
        if self.epoch != epoch || (tagged && self.retired.load(Ordering::Acquire)) {
            None
        } else {
            self.packets.next()
        }
    }
}

impl Encoders {
    fn align(&mut self, snapshot: &SessionSnapshot) {
        if self.epoch != snapshot.epoch {
            self.epoch = snapshot.epoch;
            self.encoders.clear();
            self.sequences.clear();
        } else {
            self.encoders
                .retain(|id, _| snapshot.active_ids.contains(id));
        }
    }

    async fn next(
        &mut self,
        source: &mut mpsc::Receiver<QueuedSnapshot>,
        tagged: bool,
        mut state: watch::Receiver<Arc<SessionSnapshot>>,
    ) -> Result<PacketBatch, String> {
        loop {
            self.align(&state.borrow_and_update());
            let QueuedSnapshot {
                epoch,
                slot,
                retired,
            } = tokio::select! {
                biased;
                _ = state.changed() => continue,
                frame = source.recv() => frame.ok_or_else(|| "Capture ended".to_owned())?,
            };
            self.align(&state.borrow());
            if epoch != self.epoch || retired.load(Ordering::Acquire) {
                continue;
            }
            let mut encoders = std::mem::take(self);
            let (next, packets) = tokio::task::spawn_blocking(move || {
                let packets = encoders.encode(slot, tagged);
                (encoders, packets)
            })
            .await
            .map_err(|_| "Encoder task stopped".to_owned())?;
            *self = next;
            if epoch != state.borrow().epoch || retired.load(Ordering::Acquire) {
                continue;
            }
            let packets = packets?;
            if packets.is_empty() {
                return Err("Empty encoded frame".into());
            }
            return Ok(PacketBatch {
                epoch,
                retired,
                packets: packets.into_iter(),
            });
        }
    }

    fn encode(&mut self, slot: FrameSlot, tagged: bool) -> Result<Vec<Vec<u8>>, String> {
        let mut frame = slot
            .lock()
            .map_err(|_| "Frame slot unavailable")?
            .take()
            .ok_or("Missing frame")?;
        let id = frame.image.monitor_id;
        let use_video = frame.profile != QualityProfile::SharpText;
        if self
            .encoders
            .get(&id)
            .is_some_and(|(was_video, _)| *was_video != use_video)
        {
            self.encoders.remove(&id);
        }
        let (_, encoder) = self.encoders.entry(id).or_insert_with(|| {
            (
                use_video,
                if use_video {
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
        let max_wire = if tagged {
            16 * 1024
        } else {
            MAX_FRAME_PAYLOAD_BYTES
        };
        encoder
            .encode_chunks_tagged(&frame.image, frame.key, max_wire, tagged)
            .map_err(|e| e.to_string())
    }
}

pub(super) async fn write_session_packets(
    writer: &mut (impl AsyncWrite + Unpin),
    mut input: WriterRx,
    mut responses: mpsc::Receiver<WireMessage>,
    shared: Arc<SessionShared>,
    snapshot: watch::Sender<Arc<SessionSnapshot>>,
    tagged: bool,
    mut clipboard: mpsc::Receiver<OutboundClipBatch>,
) -> Result<(), String> {
    let mut encoders = Encoders::default();
    let mut beat = tokio::time::interval(Duration::from_secs(3));
    beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_clip = false;
    let mut pending_clip: Option<OutboundClipBatch> = None;
    let mut announced = 0u64;

    loop {
        let next = encoders.next(&mut input.frames, tagged, snapshot.subscribe());
        tokio::pin!(next);
        let mut pending: Option<PacketBatch> = None;
        loop {
            tokio::select! {
                biased;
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
                message = responses.recv() => {
                    let message = message.ok_or_else(|| "Session ended".to_owned())?;
                    if let WireMessage::DesktopStateChanged { epoch, .. }
                        | WireMessage::MonitorLayoutChanged { epoch, .. }
                        | WireMessage::StateBarrier { epoch } = &message
                    {
                        announced = announced.max(*epoch);
                    }
                    write_wire_message(writer, message).await?;
                }
                boundary = input.boundaries.recv(), if tagged || pending.is_none() => {
                    let Boundary { epoch, ids, cause, code } =
                        boundary.ok_or_else(|| "Capture ended".to_owned())?;
                    let cur = snapshot.borrow().clone();
                    if epoch < announced || epoch != cur.epoch {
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
                    if epoch == snapshot.borrow().epoch && cause != MonitorChangeCause::Rejected {
                        shared.apply_subscription(epoch, ids.clone(), &snapshot);
                    }
                }
                batch = &mut next, if pending.is_none() => {
                    pending = Some(batch?);
                }
                clip = async {
                    match pending_clip.take() {
                        Some(batch) => Some(batch),
                        None => clipboard.recv().await,
                    }
                }, if (!last_clip || pending.is_none())
                    && pending_clip.as_ref().is_none_or(|batch| batch.can_advance(&shared)) => {
                    let Some(mut batch) = clip else {
                        return Err("Session ended".into());
                    };
                    let desktop = snapshot.borrow().desktop;
                    if let Some(bytes) = batch.next_wire(&shared, desktop) {
                        write_raw_frame(writer, bytes).await?;
                    }
                    if batch.has_more() {
                        pending_clip = Some(batch);
                    }
                    last_clip = true;
                }
                _ = std::future::ready(()), if pending.is_some() => {
                    let cur = snapshot.borrow().clone();
                    if !is_desktop_controllable(cur.desktop, cur.allow_uac)
                        || cur.epoch < announced
                        || cur.active_ids.is_empty()
                    {
                        break;
                    }
                    let Some(packet) = pending.as_mut().and_then(|p| p.next(tagged, cur.epoch)) else {
                        break;
                    };
                    timeout(Duration::from_secs(5), writer.write_all(&packet))
                        .await
                        .map_err(|_| "Frame timeout".to_owned())?
                        .map_err(|_| "Frame send failed".to_owned())?;
                    last_clip = false;
                }
            }
        }
    }
}
