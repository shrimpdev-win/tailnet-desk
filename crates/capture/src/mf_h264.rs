//! Thread-affine Media Foundation transforms behind a Send handle.
mod bitstream;
mod media;
mod transform;

use super::{
    CaptureError, DirtyRectEncoder, EncodedFrame, HardwareEncoderInfo, QualityProfile, RawFrame,
    VideoCodec, VideoEncoder,
};
use media::Media;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender, SyncSender},
        Arc, LazyLock, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use transform::Transform;
use windows::{
    core::GUID,
    Win32::Media::MediaFoundation::{
        IMFActivate, MFT_FRIENDLY_NAME_Attribute, MFT_TRANSFORM_CLSID_Attribute,
    },
};

type Result<T> = std::result::Result<T, CaptureError>;
fn failure(s: &str) -> CaptureError {
    CaptureError::EncodeFailed(s.into())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Format {
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
}

impl Format {
    fn size(self) -> (u32, u32) {
        (self.width, self.height)
    }
}

struct Retry {
    size: (u32, u32),
    after: Instant,
    delay: Duration,
}

#[derive(Default)]
struct FailedSizes(VecDeque<Retry>);

impl FailedSizes {
    fn forget(&mut self, format: Format) -> Option<Retry> {
        let index = self.0.iter().position(|r| r.size == format.size())?;
        self.0.remove(index)
    }

    fn remember(&mut self, format: Format, now: Instant) {
        let delay = self.forget(format).map_or(Duration::from_secs(5), |old| {
            (old.delay * 2).min(Duration::from_secs(60))
        });
        if self.0.len() == 8 {
            self.0.pop_front();
        }
        self.0.push_back(Retry {
            size: format.size(),
            after: now + delay,
            delay,
        });
    }

    fn cooling_down(&self, format: Format, now: Instant) -> bool {
        self.0
            .iter()
            .any(|r| r.size == format.size() && now < r.after)
    }
}

struct Request {
    format: Format,
    nv12: Vec<u8>,
    force: bool,
    response: Sender<(Vec<u8>, Result<Picture>)>,
}
struct Picture {
    payload: Vec<u8>,
    idr: bool,
    hardware: bool,
}

fn vendor(object: &IMFActivate) -> Option<String> {
    let mut buf = [0u16; 512];
    // SAFETY: The name buffer and reported length belong to this call only.
    let mut n = 0;
    unsafe { object.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut n)) }.ok()?;
    let name = String::from_utf16_lossy(buf.get(..n as usize)?).to_ascii_lowercase();
    for (vendor, terms) in [
        ("NVIDIA", ["nvidia", "nvenc"]),
        ("Intel", ["intel", "qsv"]),
        ("AMD", ["amd", "amf"]),
    ] {
        if terms.iter().any(|term| name.contains(term)) {
            return Some(vendor.to_string());
        }
    }
    None
}

struct Candidate {
    object: IMFActivate,
    hardware: bool,
    failed: Arc<Mutex<FailedSizes>>,
}

// Share only failure records across worker generations, never COM objects.
#[derive(Default)]
struct HardwareSlot {
    clsid: Option<GUID>,
    failed: Arc<Mutex<FailedSizes>>,
}

type HardwareHistory = Arc<Mutex<Vec<HardwareSlot>>>;

fn enumerate(mf: &Media, history: &HardwareHistory) -> Result<Vec<Candidate>> {
    let mut candidates = Vec::new();
    for hardware in [true, false] {
        match mf.encoders(hardware) {
            Ok(list) => {
                for (index, object) in list.into_iter().enumerate() {
                    let failed = if hardware {
                        // SAFETY: Read the activation object's attributes on its MTA.
                        let clsid = unsafe { object.GetGUID(&MFT_TRANSFORM_CLSID_Attribute) }.ok();
                        let mut slots = history.lock().unwrap();
                        if index == slots.len() {
                            slots.push(HardwareSlot::default());
                        }
                        let slot = &mut slots[index];
                        if slot.clsid != clsid {
                            *slot = HardwareSlot {
                                clsid,
                                ..Default::default()
                            };
                        }
                        slot.failed.clone()
                    } else {
                        Default::default()
                    };
                    candidates.push(Candidate {
                        object,
                        hardware,
                        failed,
                    });
                }
            }
            Err(e) => tracing::debug!(%e,hardware,"H.264 enumeration failed"),
        }
    }
    if candidates.is_empty() {
        return Err(failure("No Media Foundation NV12/H.264 encoder"));
    }
    Ok(candidates)
}

fn run(
    rx: Receiver<Request>,
    ready: Sender<Result<HardwareEncoderInfo>>,
    history: HardwareHistory,
) {
    // Rust drops these locals in reverse order. No MF object or buffer crosses the MTA.
    let mf = match Media::start() {
        Ok(mf) => mf,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let mut candidates = match enumerate(&mf, &history) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let hardware = candidates.iter().find(|c| c.hardware);
    let info = HardwareEncoderInfo {
        mf_h264_available: true,
        preferred_vendor: hardware.and_then(|c| vendor(&c.object).or_else(crate::display::vendor)),
        fallback_reason: hardware
            .is_none()
            .then(|| "Only a software H.264 transform was enumerated".into()),
    };
    if ready.send(Ok(info)).is_err() {
        return;
    }
    let mut active: Option<(usize, Transform)> = None;
    for job in rx {
        let mut result = None;
        if active
            .as_ref()
            .is_some_and(|(_, t)| t.format.size() != job.format.size())
        {
            active = None;
        }
        let current = active.as_ref().map_or(0, |(i, _)| *i);
        let software = active.is_some() && !candidates[current].hardware;
        let now = Instant::now();
        for (index, candidate) in candidates.iter_mut().enumerate() {
            // Keep a working hardware encoder. Software fallback must still
            // revisit earlier hardware candidates once their cooldown expires.
            if (index < current && !(software && candidate.hardware))
                || (candidate.hardware
                    && candidate
                        .failed
                        .lock()
                        .unwrap()
                        .cooling_down(job.format, now))
            {
                continue;
            }
            // Keep the software stream intact until a fresh transform has
            // actually produced its first verified IDR.
            let mut previous = None;
            if active.as_ref().is_none_or(|(i, _)| *i != index) {
                match Transform::new(&mf, &candidate.object, job.format) {
                    Ok(t) => previous = active.replace((index, t)),
                    Err(e) => {
                        tracing::debug!(%e,"MFT activation failed");
                        if candidate.hardware {
                            candidate
                                .failed
                                .lock()
                                .unwrap()
                                .remember(job.format, Instant::now());
                        }
                        result = Some(Err(e));
                        continue;
                    }
                }
            }
            let Some((_, encoder)) = &mut active else {
                break;
            };
            encoder.update_rates(job.format);
            match encoder.encode(&mf, &job.nv12, job.force) {
                Ok((payload, idr)) => {
                    if candidate.hardware {
                        candidate.failed.lock().unwrap().forget(job.format);
                    }
                    result = Some(Ok(Picture {
                        payload,
                        idr,
                        hardware: candidate.hardware,
                    }));
                    break;
                }
                Err(e) => {
                    tracing::debug!(%e,"MFT encoding failed");
                    if candidate.hardware {
                        candidate
                            .failed
                            .lock()
                            .unwrap()
                            .remember(job.format, Instant::now());
                    }
                    result = Some(Err(e));
                    active = previous;
                }
            }
        }
        let result = result.unwrap_or_else(|| Err(failure("No compatible H.264 transform")));
        if job.response.send((job.nv12, result)).is_err() {
            break;
        }
    }
}

// Include probes and async event readers in the process-wide ceiling.
const MAX_MF_WORKERS: usize = 16;
const MAX_ENCODER_WORKERS: usize = 2;
static LIVE_WORKERS: LazyLock<Arc<AtomicUsize>> = LazyLock::new(Default::default);

struct WorkerPermit(Arc<AtomicUsize>);

impl WorkerPermit {
    fn acquire(live: &Arc<AtomicUsize>, limit: usize) -> Result<Self> {
        let mut count = live.load(Ordering::Relaxed);
        while count < limit {
            match live.compare_exchange_weak(count, count + 1, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return Ok(Self(live.clone())),
                Err(actual) => count = actual,
            }
        }
        Err(failure("Media Foundation worker limit reached"))
    }
}

impl Drop for WorkerPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

// Dropped after the last request sender. Let the MTA finish releasing its
// transform and MF runtime before reuse or process exit, but bound driver stalls.
struct WorkerExit(Option<(thread::JoinHandle<()>, Receiver<()>)>);

impl WorkerExit {
    fn spawn(name: &str, run: impl FnOnce() + Send + 'static) -> Result<Self> {
        let permit = WorkerPermit::acquire(&LIVE_WORKERS, MAX_MF_WORKERS)?;
        let (tx, rx) = mpsc::channel();
        let worker = thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                // A detached, stalled worker must continue to occupy its slot.
                let _permit = permit;
                run();
                let _ = tx.send(());
            })
            .map_err(|e| failure(&e.to_string()))?;
        Ok(Self(Some((worker, rx))))
    }
}

impl Drop for WorkerExit {
    fn drop(&mut self) {
        let Some((worker, finished)) = self.0.take() else {
            return;
        };
        if matches!(
            finished.recv_timeout(Duration::from_millis(250)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            tracing::warn!("Media Foundation encoder shutdown timed out");
            return;
        }
        let _ = worker.join();
    }
}

/// Hardware MFTs are preferred. A synchronous software MFT is tried on driver failure.
pub struct MfH264Encoder {
    requests: SyncSender<Request>,
    _worker: WorkerExit,
    info: HardwareEncoderInfo,
    fps: u32,
    profile: QualityProfile,
    previous: Option<(u64, u32, u32, u32)>,
    hardware: Option<bool>,
    nv12: Vec<u8>,
    response_timeout: Duration,
}

type WorkerMain =
    dyn Fn(Receiver<Request>, Sender<Result<HardwareEncoderInfo>>, HardwareHistory) + Send + Sync;

struct WorkerGroup {
    live: Arc<AtomicUsize>,
    history: HardwareHistory,
    run: Arc<WorkerMain>,
}

impl Default for WorkerGroup {
    fn default() -> Self {
        Self {
            live: Default::default(),
            history: Default::default(),
            run: Arc::new(run),
        }
    }
}

impl WorkerGroup {
    fn start(&self) -> Result<MfH264Encoder> {
        let permit = WorkerPermit::acquire(&self.live, MAX_ENCODER_WORKERS)?;
        let run = self.run.clone();
        let history = self.history.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let (ready, result) = mpsc::channel();
        // Locals drop in reverse order on initialization failure or timeout.
        // Disconnect the request channel before waiting for the worker.
        let worker = WorkerExit::spawn("tailnet-mf-h264", move || {
            let _permit = permit;
            run(rx, ready, history);
        })?;
        let requests = tx;
        let info = result
            .recv_timeout(Duration::from_secs(4))
            .map_err(|e| match e {
                mpsc::RecvTimeoutError::Timeout => {
                    failure("Media Foundation initialization timeout")
                }
                mpsc::RecvTimeoutError::Disconnected => {
                    failure("Media Foundation initialization disconnected")
                }
            })??;
        Ok(MfH264Encoder {
            requests,
            _worker: worker,
            info,
            fps: 30,
            profile: QualityProfile::Auto,
            previous: None,
            hardware: None,
            nv12: Vec::new(),
            response_timeout: Duration::from_secs(5),
        })
    }
}

impl MfH264Encoder {
    pub fn new() -> Result<Self> {
        WorkerGroup::default().start()
    }
    /// Enumeration reports candidates. Actual negotiation depends on the frame size and driver load.
    pub fn probe_hardware() -> HardwareEncoderInfo {
        match Self::new() {
            Ok(encoder) => encoder.info,
            Err(e) => HardwareEncoderInfo {
                mf_h264_available: false,
                preferred_vendor: None,
                fallback_reason: Some(e.to_string()),
            },
        }
    }
    /// Set only after the first complete access unit has been encoded.
    pub fn hardware_active(&self) -> Option<bool> {
        self.hardware
    }
}

enum EncodeError {
    Transform(CaptureError),
    Busy,
    Disconnected,
    Timeout,
}

impl From<CaptureError> for EncodeError {
    fn from(error: CaptureError) -> Self {
        Self::Transform(error)
    }
}

impl From<EncodeError> for CaptureError {
    fn from(error: EncodeError) -> Self {
        match error {
            EncodeError::Transform(error) => error,
            EncodeError::Busy => failure("MFT worker busy"),
            EncodeError::Disconnected => failure("MFT worker disconnected"),
            EncodeError::Timeout => failure("MFT worker response timeout"),
        }
    }
}

impl VideoEncoder for MfH264Encoder {
    fn codec(&self) -> VideoCodec {
        VideoCodec::H264AnnexB
    }
    fn set_profile(&mut self, profile: QualityProfile, target_fps: u8) {
        self.profile = profile;
        self.fps = u32::from(target_fps.clamp(1, 120));
    }
    fn encode(&mut self, frame: &RawFrame, force_keyframe: bool) -> Result<EncodedFrame> {
        self.encode_picture(frame, force_keyframe)
            .map_err(Into::into)
    }
}

impl MfH264Encoder {
    fn encode_picture(
        &mut self,
        frame: &RawFrame,
        force_keyframe: bool,
    ) -> std::result::Result<EncodedFrame, EncodeError> {
        let continuous = self.previous.is_some_and(|(seq, id, w, h)| {
            (seq.wrapping_add(1), id, w, h)
                == (frame.sequence, frame.monitor_id, frame.width, frame.height)
        });
        // Only a successful encode can establish the next incremental baseline.
        self.previous = None;
        let force = !continuous || force_keyframe;
        let (width, height) = bitstream::nv12_incremental(frame, &mut self.nv12, force)?;
        let divisor = if self.profile == QualityProfile::LowBandwidth {
            24
        } else {
            10
        };
        let bitrate = (u64::from(width) * u64::from(height) * u64::from(self.fps) / divisor)
            .clamp(300_000, 50_000_000) as u32;
        let format = Format {
            width,
            height,
            fps: self.fps,
            bitrate,
        };
        let (response, rx) = mpsc::channel();
        self.requests
            .try_send(Request {
                format,
                nv12: std::mem::take(&mut self.nv12),
                force,
                response,
            })
            .map_err(|e| match e {
                mpsc::TrySendError::Full(job) => {
                    self.nv12 = job.nv12;
                    EncodeError::Busy
                }
                mpsc::TrySendError::Disconnected(_) => EncodeError::Disconnected,
            })?;
        let (storage, picture) = rx
            .recv_timeout(self.response_timeout)
            .map_err(|e| match e {
                mpsc::RecvTimeoutError::Timeout => EncodeError::Timeout,
                mpsc::RecvTimeoutError::Disconnected => EncodeError::Disconnected,
            })?;
        self.nv12 = storage;
        let picture = picture?;
        if force && !picture.idr {
            return Err(failure("MFT did not produce a requested IDR").into());
        }
        self.hardware = Some(picture.hardware);
        self.previous = Some((frame.sequence, frame.monitor_id, frame.width, frame.height));
        Ok(EncodedFrame {
            sequence: frame.sequence,
            monitor_id: frame.monitor_id,
            width: frame.width,
            height: frame.height,
            timestamp_ms: frame.timestamp_ms,
            codec: self.codec(),
            is_keyframe: picture.idr,
            rects: Vec::new(),
            payload: picture.payload,
        })
    }
}

/// For peers that negotiated H.264 and dirty rectangles. SharpText always uses lossless tiles.
pub struct AdaptiveEncoder {
    video: Option<MfH264Encoder>,
    workers: Option<WorkerGroup>,
    restart: Option<(Instant, Duration)>,
    target_fps: u8,
    tiles: DirtyRectEncoder,
    profile: QualityProfile,
    reset: bool,
    fallback: Option<String>,
    retry: Option<(u32, u32, Instant)>,
}

impl Default for AdaptiveEncoder {
    fn default() -> Self {
        Self::new()
    }
}
impl AdaptiveEncoder {
    pub fn new() -> Self {
        Self::with_tiles(64, true)
    }
    pub fn with_tiles(tile_size: u32, use_zlib: bool) -> Self {
        let mut encoder = Self::new_tiles_only(tile_size, use_zlib);
        encoder.workers = Some(WorkerGroup::default());
        encoder.start_video();
        encoder
    }
    /// Start without initializing Media Foundation or reserving an encoder session.
    pub fn new_tiles_only(tile_size: u32, use_zlib: bool) -> Self {
        Self {
            video: None,
            workers: None,
            restart: None,
            target_fps: 30,
            tiles: DirtyRectEncoder::for_stream(tile_size, use_zlib),
            profile: QualityProfile::Auto,
            reset: true,
            fallback: None,
            retry: None,
        }
    }
    fn start_video(&mut self) {
        let Some(workers) = &self.workers else { return };
        match workers.start() {
            Ok(mut video) => {
                video.set_profile(self.profile, self.target_fps);
                self.video = Some(video);
                self.reset = true;
            }
            Err(error) => self.schedule_restart(error),
        }
    }

    fn schedule_restart(&mut self, error: CaptureError) {
        self.video = None;
        self.retry = None;
        self.fallback = Some(error.to_string());
        // A resize must not bypass worker backoff. Only a successful picture
        // resets the delay, even if initialization itself succeeds.
        let delay = self.restart.map_or(Duration::from_secs(5), |(_, delay)| {
            (delay * 2).min(Duration::from_secs(60))
        });
        self.restart = Some((Instant::now() + delay, delay));
    }
    pub fn fallback_reason(&self) -> Option<&str> {
        self.fallback.as_deref()
    }

    fn try_video(&mut self, frame: &RawFrame, force: bool) -> Option<EncodedFrame> {
        if self.profile == QualityProfile::SharpText {
            return None;
        }
        if self.video.is_none()
            && self
                .restart
                .is_some_and(|(until, _)| Instant::now() >= until)
        {
            self.start_video();
        }
        if self.retry.is_some_and(|(w, h, until)| {
            (w, h) == (frame.width, frame.height) && Instant::now() < until
        }) {
            return None;
        }
        let video = self.video.as_mut()?;
        match video.encode_picture(frame, force || self.reset || self.retry.is_some()) {
            Ok(output) => {
                self.reset = false;
                let restarted = self.restart.take().is_some();
                if self.retry.take().is_some() || restarted || video.hardware_active() == Some(true)
                {
                    self.fallback = None;
                }
                if video.hardware_active() == Some(false) && self.fallback.is_none() {
                    self.fallback = Some("Software H.264 encoder in use".into());
                }
                Some(output)
            }
            Err(e @ (EncodeError::Disconnected | EncodeError::Timeout)) => {
                self.reset |= self.retry.is_none();
                self.schedule_restart(e.into());
                None
            }
            Err(e) => {
                let delay = match e {
                    EncodeError::Busy => Duration::from_millis(250),
                    _ => Duration::from_secs(5),
                };
                self.fallback = Some(CaptureError::from(e).to_string());
                // Keep the worker and its failed hardware cache across a tile fallback.
                // A size change may be supported immediately by a different MFT.
                self.reset |= self.retry.is_none();
                self.retry = Some((frame.width, frame.height, Instant::now() + delay));
                None
            }
        }
    }

    pub fn encode_chunks(
        &mut self,
        frame: &RawFrame,
        force_keyframe: bool,
        max_wire_bytes: usize,
    ) -> Result<Vec<Vec<u8>>> {
        self.encode_chunks_tagged(frame, force_keyframe, max_wire_bytes, false)
    }

    /// Use monitor-tagged fragmentation only for peers that negotiated it.
    pub fn encode_chunks_tagged(
        &mut self,
        frame: &RawFrame,
        force_keyframe: bool,
        max_wire_bytes: usize,
        tagged: bool,
    ) -> Result<Vec<Vec<u8>>> {
        if let Some(encoded) = self.try_video(frame, force_keyframe) {
            let packets = super::codec::split_frame(&encoded, max_wire_bytes, tagged);
            self.reset = packets.is_err();
            if packets.is_ok() && encoded.is_keyframe {
                self.tiles.discard_baseline();
            }
            return packets;
        }
        let chunks = self.tiles.encode_chunks_tagged(
            frame,
            force_keyframe || self.reset,
            max_wire_bytes,
            tagged,
        )?;
        self.reset = false;
        Ok(chunks)
    }
}
impl VideoEncoder for AdaptiveEncoder {
    fn codec(&self) -> VideoCodec {
        if self.video.is_some() && self.retry.is_none() && self.profile != QualityProfile::SharpText
        {
            VideoCodec::H264AnnexB
        } else {
            self.tiles.codec()
        }
    }
    fn set_profile(&mut self, profile: QualityProfile, target_fps: u8) {
        let old = self.codec();
        self.profile = profile;
        self.target_fps = target_fps;
        self.tiles.set_profile(profile, target_fps);
        if let Some(video) = &mut self.video {
            video.set_profile(profile, target_fps);
        }
        self.reset |= self.codec() != old;
    }
    fn encode(&mut self, frame: &RawFrame, force_keyframe: bool) -> Result<EncodedFrame> {
        if let Some(encoded) = self.try_video(frame, force_keyframe) {
            if encoded.is_keyframe {
                self.tiles.discard_baseline();
            }
            return Ok(encoded);
        }
        let output = self.tiles.encode(frame, force_keyframe || self.reset)?;
        self.reset = false;
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FrameSource, MockFrameSource};

    fn frame() -> RawFrame {
        let mut source = MockFrameSource::new(640, 480);
        source.select_monitor(0).unwrap();
        source.capture_frame(1).unwrap().unwrap()
    }

    #[test]
    fn missing_media_pack_and_sharp_text_use_tiles() {
        let mut encoder = mock_adaptive(|_, ready, _| {
            let _ = ready.send(Err(failure("no MF")));
        });
        let frame = frame();
        let key = encoder.encode(&frame, false).unwrap();
        assert_eq!(key.codec, VideoCodec::DirtyRectBgraZlib);
        assert!(key.is_keyframe && encoder.fallback_reason().is_some());
        assert_eq!(key.rects.len(), 2);
        assert!(encoder.encode(&frame, false).unwrap().rects.is_empty());
        encoder.set_profile(QualityProfile::SharpText, 60);
        assert_eq!(encoder.codec(), VideoCodec::DirtyRectBgraZlib);
        let workers = encoder.workers.as_mut().unwrap();
        assert_eq!(workers.live.load(Ordering::Relaxed), 0);
        workers.run = Arc::new(mock_success);
        encoder.restart.as_mut().unwrap().0 = Instant::now();
        assert!(encoder.encode(&frame, false).unwrap().rects.is_empty());
        assert!(encoder.video.is_none());
        encoder.set_profile(QualityProfile::LowBandwidth, 24);
        let output = encoder.encode(&frame, false).unwrap();
        assert!(output.is_keyframe);
        assert_eq!(output.codec, VideoCodec::H264AnnexB);
        assert_eq!(encoder.video.as_ref().unwrap().fps, 24);
        assert_eq!(
            encoder.video.as_ref().unwrap().profile,
            QualityProfile::LowBandwidth
        );
        assert!(encoder.fallback_reason().is_none());
    }

    fn mock_adaptive(
        run: impl Fn(Receiver<Request>, Sender<Result<HardwareEncoderInfo>>, HardwareHistory)
            + Send
            + Sync
            + 'static,
    ) -> AdaptiveEncoder {
        let mut encoder = AdaptiveEncoder::new_tiles_only(64, true);
        encoder.workers = Some(WorkerGroup {
            run: Arc::new(run),
            ..WorkerGroup::default()
        });
        encoder.start_video();
        encoder
    }

    fn mock_info() -> HardwareEncoderInfo {
        HardwareEncoderInfo {
            mf_h264_available: true,
            preferred_vendor: None,
            fallback_reason: None,
        }
    }

    fn mock_success(
        rx: Receiver<Request>,
        ready: Sender<Result<HardwareEncoderInfo>>,
        _: HardwareHistory,
    ) {
        ready.send(Ok(mock_info())).unwrap();
        for job in rx {
            let picture = Picture {
                payload: vec![1; 128],
                idr: job.force,
                hardware: true,
            };
            job.response.send((job.nv12, Ok(picture))).unwrap();
        }
    }

    #[test]
    fn stalled_workers_hold_permits_after_timeout_and_recover_with_idr() {
        let gate = Arc::new(Mutex::new(()));
        let hold = gate.lock().unwrap();
        let blocked = gate.clone();
        let (late, results) = mpsc::channel();
        let mut encoder = mock_adaptive(move |rx, ready, _| {
            ready.send(Ok(mock_info())).unwrap();
            let job = rx.recv().unwrap();
            let _guard = blocked.lock().unwrap();
            let rejected = job.response.send((job.nv12, Err(failure("late")))).is_err();
            late.send(rejected).unwrap();
        });
        let live = encoder.workers.as_ref().unwrap().live.clone();
        let raw = frame();
        for i in 1..=MAX_ENCODER_WORKERS {
            if i > 1 {
                encoder.start_video();
            }
            encoder.video.as_mut().unwrap().response_timeout = Duration::ZERO;
            assert_eq!(
                encoder.encode(&raw, false).unwrap().codec,
                VideoCodec::DirtyRectBgraZlib
            );
            assert!(encoder.video.is_none());
            assert!(encoder.fallback_reason().unwrap().contains("timeout"));
            assert_eq!(live.load(Ordering::Relaxed), i);
        }
        encoder.workers.as_mut().unwrap().run = Arc::new(mock_success);
        for seconds in [20, 40, 60, 60] {
            encoder.restart.as_mut().unwrap().0 = Instant::now();
            assert!(encoder.encode(&raw, false).unwrap().rects.is_empty());
            assert_eq!(encoder.restart.unwrap().1, Duration::from_secs(seconds));
            assert!(encoder.fallback_reason().unwrap().contains("worker limit"));
            assert_eq!(live.load(Ordering::Relaxed), MAX_ENCODER_WORKERS);
        }
        drop(hold);
        for _ in 0..MAX_ENCODER_WORKERS {
            assert!(results.recv_timeout(Duration::from_secs(5)).unwrap());
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while live.load(Ordering::Relaxed) > 0 {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        assert!(encoder.encode(&raw, false).unwrap().rects.is_empty());
        encoder.restart.as_mut().unwrap().0 = Instant::now();
        let restored = encoder.encode(&raw, false).unwrap();
        assert_eq!(restored.codec, VideoCodec::H264AnnexB);
        assert!(restored.is_keyframe && encoder.restart.is_none());
        assert!(!encoder.tiles.has_baseline());
        drop(encoder);
        assert_eq!(live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn disconnected_reply_restarts_and_discards_tiles_only_after_successful_split() {
        let mut encoder = mock_adaptive(|rx, ready, _| {
            ready.send(Ok(mock_info())).unwrap();
            drop(rx.recv().unwrap());
        });
        let raw = frame();
        assert!(encoder.encode(&raw, false).unwrap().is_keyframe);
        assert!(encoder.video.is_none() && encoder.tiles.has_baseline());
        assert!(encoder.fallback_reason().unwrap().contains("disconnected"));
        let workers = encoder.workers.as_mut().unwrap();
        assert_eq!(workers.live.load(Ordering::Relaxed), 0);
        workers.run = Arc::new(mock_success);
        encoder.restart.as_mut().unwrap().0 = Instant::now();
        assert!(encoder.encode_chunks_tagged(&raw, false, 32, true).is_err());
        assert!(encoder.tiles.has_baseline());
        let packets = encoder
            .encode_chunks_tagged(&raw, false, 1024, true)
            .unwrap();
        let (key, _) = tailnet_desk_protocol::decode_encoded_frame(&packets[0]).unwrap();
        assert_eq!(key.codec, VideoCodec::H264AnnexB);
        assert!(key.is_keyframe && !encoder.tiles.has_baseline());
        encoder.set_profile(QualityProfile::SharpText, 30);
        assert!(encoder.encode(&raw, false).unwrap().is_keyframe);
    }

    #[test]
    fn busy_queue_keeps_the_worker_and_nv12_storage() {
        let (requests, _rx) = mpsc::sync_channel(0);
        let mut encoder = with_mock_video(mock_video(requests), false);
        assert!(encoder.encode(&frame(), false).unwrap().is_keyframe);
        assert!(encoder.fallback_reason().unwrap().contains("busy"));
        assert!(!encoder.video.as_ref().unwrap().nv12.is_empty());
        assert!(encoder.restart.is_none());
    }

    fn with_mock_video(video: MfH264Encoder, use_zlib: bool) -> AdaptiveEncoder {
        AdaptiveEncoder {
            video: Some(video),
            ..AdaptiveEncoder::new_tiles_only(64, use_zlib)
        }
    }

    fn mock_video(requests: SyncSender<Request>) -> MfH264Encoder {
        MfH264Encoder {
            requests,
            _worker: WorkerExit(None),
            info: mock_info(),
            fps: 30,
            profile: QualityProfile::Auto,
            previous: None,
            hardware: None,
            nv12: Vec::new(),
            response_timeout: Duration::from_secs(5),
        }
    }

    #[test]
    fn failed_hardware_sizes_retry_with_bounded_backoff_and_ignore_rate_changes() {
        let mut failures = FailedSizes::default();
        let now = Instant::now();
        let format = Format {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate: 8_000_000,
        };
        failures.remember(format, now);
        assert!(failures.cooling_down(
            Format {
                fps: 30,
                bitrate: 4_000_000,
                ..format
            },
            now
        ));
        assert!(!failures.cooling_down(
            Format {
                height: 1200,
                ..format
            },
            now
        ));
        let mut probe = now;
        for seconds in [5, 10, 20, 40, 60, 60] {
            probe += Duration::from_secs(seconds);
            assert!(failures.cooling_down(format, probe - Duration::from_millis(1)));
            assert!(!failures.cooling_down(format, probe));
            failures.remember(format, probe);
        }
        assert_eq!(failures.0.len(), 1);
        failures.forget(format);
        assert!(!failures.cooling_down(format, probe));
        failures.remember(format, probe);
        assert!(!failures.cooling_down(format, probe + Duration::from_secs(5)));
        for width in (2..=16).step_by(2) {
            failures.remember(Format { width, ..format }, probe);
        }
        assert!(!failures.cooling_down(format, probe));
        assert_eq!(failures.0.len(), 8);
    }

    #[test]
    fn incremental_history_requires_a_successful_contiguous_picture() {
        let (requests, rx) = mpsc::sync_channel::<Request>(1);
        let worker = thread::spawn(move || {
            for (index, mut job) in rx.into_iter().enumerate() {
                let result = if index == 1 {
                    assert!(!job.force);
                    job.nv12.fill(0);
                    Err(failure("transform failed"))
                } else {
                    Ok(Picture {
                        payload: vec![1],
                        idr: job.force,
                        hardware: true,
                    })
                };
                job.response.send((job.nv12, result)).unwrap();
            }
        });
        let mut encoder = mock_video(requests);
        let mut source = MockFrameSource::new(16, 4);
        source.select_monitor(0).unwrap();
        let mut raw = source.capture_frame(0).unwrap().unwrap();
        raw.dirty_rects[0].width = 1;
        raw.dirty_rects[0].height = 1;
        for (sequence, monitor, force, idr) in [
            (u64::MAX, 1, false, true),
            (0, 1, false, false),
            (1, 1, false, true),
            (2, 1, false, false),
            (4, 1, false, true),
            (5, 2, false, true),
            (6, 2, true, true),
        ] {
            raw.sequence = sequence;
            raw.monitor_id = monitor;
            if idr {
                raw.bgra.fill(sequence as u8);
            } else {
                raw.bgra[0] ^= 255;
            }
            let encoded = encoder.encode(&raw, force);
            if sequence == 0 {
                assert!(encoded.is_err());
                assert!(encoder.previous.is_none());
                continue;
            }
            assert_eq!(encoded.unwrap().is_keyframe, idr);
            let mut full = Vec::new();
            bitstream::nv12(&raw, &mut full).unwrap();
            assert_eq!(encoder.nv12, full);
        }
        drop(encoder);
        worker.join().unwrap();
    }

    #[test]
    fn fallback_reuses_nv12_storage_and_restores_video_with_an_idr() {
        let (requests, rx) = mpsc::sync_channel::<Request>(1);
        let worker = thread::spawn(move || {
            let first = rx.recv().unwrap();
            let ptr = first.nv12.as_ptr();
            first
                .response
                .send((first.nv12, Err(failure("missing IDR"))))
                .unwrap();
            let retry = rx.recv().unwrap();
            assert_eq!(retry.nv12.as_ptr(), ptr);
            assert!(retry.force);
            retry
                .response
                .send((
                    retry.nv12,
                    Ok(Picture {
                        payload: vec![1],
                        idr: true,
                        hardware: true,
                    }),
                ))
                .unwrap();
        });
        let mut encoder = with_mock_video(mock_video(requests), false);
        let mut raw = frame();
        let baseline = encoder.encode(&raw, false).unwrap();
        assert_eq!(baseline.codec, VideoCodec::DirtyRectBgraRaw);
        assert!(baseline.is_keyframe);
        raw.sequence += 1;
        assert!(encoder.encode(&raw, false).unwrap().rects.is_empty());
        encoder.retry.as_mut().unwrap().2 = Instant::now();
        raw.sequence += 1;
        let restored = encoder.encode(&raw, false).unwrap();
        assert_eq!(restored.codec, VideoCodec::H264AnnexB);
        assert!(restored.is_keyframe);
        assert!(!encoder.tiles.has_baseline());
        assert_eq!(encoder.fallback_reason(), None);
        worker.join().unwrap();
    }

    #[test]
    fn tagged_video_split_failure_requests_a_fresh_idr() {
        let (requests, rx) = mpsc::sync_channel::<Request>(1);
        let worker = thread::spawn(move || {
            let mut force = Vec::new();
            for request in rx {
                force.push(request.force);
                request
                    .response
                    .send((
                        request.nv12,
                        Ok(Picture {
                            payload: vec![42; 128],
                            idr: request.force,
                            hardware: true,
                        }),
                    ))
                    .unwrap();
            }
            force
        });
        let video = mock_video(requests);
        let mut encoder = with_mock_video(video, true);
        let mut source = MockFrameSource::new(16, 16);
        source.select_monitor(0).unwrap();
        let mut assembler = tailnet_desk_protocol::MultiMonitorChunkAssembler::default();
        for seq in 1..=3 {
            let mut raw = source.capture_frame(0).unwrap().unwrap();
            raw.monitor_id = 8;
            let packets =
                encoder.encode_chunks_tagged(&raw, false, if seq == 2 { 32 } else { 80 }, true);
            if seq == 2 {
                assert!(packets.is_err());
                continue;
            }
            let packets = packets.unwrap();
            assert_eq!(packets[0][7], 0x05);
            let mut output = None;
            for packet in packets {
                output = assembler.push_wire_frame(&packet).unwrap();
            }
            let frame = output.unwrap();
            assert_eq!((frame.sequence, frame.monitor_id), (seq, 8));
            assert_eq!(frame.codec, VideoCodec::H264AnnexB);
            assert!(frame.is_keyframe);
            assert_eq!(frame.payload, [42; 128]);
        }
        drop(encoder);
        assert_eq!(worker.join().unwrap(), [true, false, true]);
    }

    #[test]
    fn sharp_text_bypasses_video_and_driver_failure_restarts_tile_history() {
        let (requests, rx) = mpsc::sync_channel(1);
        let video = mock_video(requests);
        let mut encoder = with_mock_video(video, false);
        let raw = frame();
        encoder.set_profile(QualityProfile::SharpText, 60);
        assert!(encoder.encode(&raw, false).unwrap().is_keyframe);
        assert!(encoder.encode(&raw, false).unwrap().rects.is_empty());
        assert!(rx.try_recv().is_err());
        assert!(encoder.fallback_reason().is_none());
        drop(rx);
        encoder.set_profile(QualityProfile::Balanced, 45);
        assert_eq!(encoder.codec(), VideoCodec::H264AnnexB);
        let packet = encoder.encode(&raw, false).unwrap();
        assert!(packet.is_keyframe);
        assert_eq!(packet.codec, VideoCodec::DirtyRectBgraRaw);
        assert!(encoder.fallback_reason().is_some());
        assert!(encoder.encode(&raw, false).unwrap().rects.is_empty());
    }

    #[test]
    #[ignore = "requires Windows Media Foundation and a working NV12/H.264 encoder"]
    fn live_mft_annex_b() {
        let mut encoder = MfH264Encoder::new().unwrap();
        let mut raw = frame();
        for seq in 1..=4 {
            raw.sequence = seq;
            if seq == 2 {
                encoder.set_profile(QualityProfile::LowBandwidth, 24);
            }
            raw.bgra[0] = seq as u8;
            let force = seq == 3;
            let packet = encoder.encode(&raw, force).unwrap();
            assert_eq!(packet.codec, VideoCodec::H264AnnexB);
            assert!(packet.payload.starts_with(&[0, 0, 0, 1]));
            if seq == 1 || force {
                assert!(packet.is_keyframe);
            }
            println!(
                "H.264 seq={seq} hardware={:?} bytes={} idr={}",
                encoder.hardware_active(),
                packet.payload.len(),
                packet.is_keyframe
            );
        }
        raw.sequence = 5;
        raw.monitor_id += 1;
        assert!(encoder.encode(&raw, false).unwrap().is_keyframe);
        raw.sequence = 6;
        raw.width = 320;
        raw.height = 240;
        assert!(encoder.encode(&raw, false).unwrap().is_keyframe);
    }
}
