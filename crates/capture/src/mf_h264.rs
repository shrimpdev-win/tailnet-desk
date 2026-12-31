//! Thread-affine Media Foundation transforms behind a Send handle.
pub(crate) mod bitstream;
mod media;
pub(crate) mod transform;

pub use bitstream::{
    h264_nal_type, hevc_nal_type, is_h264_filler_nal, is_hevc_filler_nal,
    strip_h264_filler_annex_b, strip_hevc_filler_annex_b, H264_NAL_FILLER, HEVC_NAL_FILLER,
};

use super::{
    CaptureError, DirtyRectEncoder, EncodedFrame, HardwareEncoderInfo, QualityProfile, RawFrame,
    VideoCodec, VideoEncoder,
};
use media::Media;
pub(crate) use media::{read_output_sample, read_sequence_header};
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
    core::{GUID, HRESULT},
    Win32::Media::MediaFoundation::{
        IMFActivate, MFT_FRIENDLY_NAME_Attribute, MFT_TRANSFORM_CLSID_Attribute,
    },
};

type Result<T> = std::result::Result<T, CaptureError>;
fn failure(s: &str) -> CaptureError {
    CaptureError::EncodeFailed(s.into())
}

fn lock_or_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// With the number that the messages of Windows end with, to recognise a lack of memory.
pub(crate) fn no_thread(err: &std::io::Error) -> CaptureError {
    let code = err.raw_os_error().unwrap_or_default().cast_unsigned();
    failure(&format!("{err} ({})", HRESULT::from_win32(code)))
}

pub(crate) fn encoder_memory_error(error: &CaptureError) -> bool {
    match error {
        CaptureError::MemoryPressure => true,
        CaptureError::Backend(msg) | CaptureError::EncodeFailed(msg) => crate::dxgi::no_memory(msg),
        _ => false,
    }
}

// A GPU-side E_OUTOFMEMORY can mean VRAM, not host RAM. A Windows commit
// limit, in contrast, is a host failure even when returned by the driver.
pub(crate) fn host_commit_limit(err: &CaptureError) -> bool {
    use windows::Win32::Foundation::ERROR_COMMITMENT_LIMIT;
    matches!(err, CaptureError::Backend(msg) | CaptureError::EncodeFailed(msg)
        if msg.contains(&ERROR_COMMITMENT_LIMIT.to_hresult().to_string()))
}

fn system_allocation_error(error: CaptureError) -> CaptureError {
    if !matches!(error, CaptureError::MemoryPressure) && encoder_memory_error(&error) {
        crate::memory::allocation_failed();
        return CaptureError::MemoryPressure;
    }
    error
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

/// Some hardware MFTs budget bits by negotiated FPS, ignoring sample timestamps.
#[derive(Default)]
struct OutputCadence {
    target: u32,
    fps: u32,
    recent: [Duration; 2],
}

impl OutputCadence {
    fn picture(&mut self, mut format: Format, passed: Duration) -> Format {
        if self.target != format.fps || passed.is_zero() {
            *self = Self {
                target: format.fps,
                fps: format.fps,
                recent: [Duration::ZERO; 2],
            };
        }
        let [older, previous] = self.recent;
        self.recent = [previous, passed];
        let shortest = passed.min(previous).min(older);
        // Recover on the first faster frame, allowing 25% jitter around a slow rate.
        if passed * self.fps < Duration::from_millis(750) {
            self.fps = self.target;
        }
        // Only re-budget after three consecutive intervals at least twice as long.
        // Round up to keep the requested bits per second, not a larger bitrate.
        if shortest * self.fps >= Duration::from_secs(2) {
            self.fps = 1_000_000_000_u128.div_ceil(shortest.as_nanos()) as u32;
        }
        format.fps = self.fps;
        format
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

/// More time than this gives a picture no more room.
pub(crate) const LONGEST_STEP: Duration = Duration::from_millis(500);

const ACTIVATION_GRACE: Duration = Duration::from_millis(500);

// Only the duration of ActivateObject is eligible for a handoff. A spare
// borrows the buffer until its first picture proves it can take over.
struct PendingActivation {
    since: Instant,
    buffer: Arc<Mutex<Option<Vec<u8>>>>,
    failed: Arc<Mutex<FailedSizes>>,
}

type Reply = (Vec<u8>, Result<Picture>);

enum Progress {
    Activating(PendingActivation),
    Done(Reply),
}

struct Response(Sender<Progress>);

impl Response {
    fn send(self, reply: Reply) -> std::result::Result<(), ()> {
        self.0.send(Progress::Done(reply)).map_err(|_| ())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Startup {
    Cold,
    Established,
    Superseded,
}

struct Request {
    format: Format,
    nv12: Vec<u8>,
    force: bool,
    /// Since the picture before, by a `PictureClock`.
    passed: Duration,
    response: Response,
    startup: Startup,
}

impl Request {
    fn activate<T>(&mut self, failed: &Arc<Mutex<FailedSizes>>, call: impl FnOnce() -> T) -> T {
        // The receiver owns the unsubmitted picture, even while the notification
        // is still queued. A stalled driver must not pin it after cancellation.
        let buffer = Arc::new(Mutex::new(Some(std::mem::take(&mut self.nv12))));
        let pending = Arc::downgrade(&buffer);
        let _ = self
            .response
            .0
            .send(Progress::Activating(PendingActivation {
                since: Instant::now(),
                buffer,
                failed: failed.clone(),
            }));
        let result = call();
        let storage = pending
            .upgrade()
            .and_then(|buffer| lock_or_recover(&buffer).take());
        if let Some(storage) = storage {
            self.nv12 = storage;
        } else {
            self.startup = Startup::Superseded;
        }
        result
    }
}

struct Picture {
    payload: Vec<u8>,
    idr: bool,
    hardware: bool,
    /// Which of the transforms that this worker has started made it.
    transform: u64,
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

impl Candidate {
    fn failed(&self, format: Format, error: CaptureError) -> CaptureError {
        if self.hardware {
            lock_or_recover(&self.failed).remember(format, Instant::now());
            if !host_commit_limit(&error) {
                return error;
            }
        }
        system_allocation_error(error)
    }
}

// Share only failure records across worker generations, never COM objects.
#[derive(Default)]
struct HardwareSlot {
    clsid: Option<GUID>,
    failed: Arc<Mutex<FailedSizes>>,
}

type HardwareHistory = Arc<Mutex<Vec<HardwareSlot>>>;

// A blocked COM call cannot report its own timeout. Leave a breadcrumb before
// each startup stage so --nocapture also identifies a detached worker.
#[cfg(test)]
fn live_stage(stage: impl std::fmt::Display) {
    eprintln!("H.264 worker {:?} {stage}", thread::current().id());
}

enum WorkerMode {
    Normal(HardwareHistory),
    Recovery,
}

impl WorkerMode {
    // The list is fixed for the worker's lifetime, including format changes.
    // Recovery must enumerate software successfully before signalling readiness.
    fn sources(&self) -> &'static [bool] {
        match self {
            Self::Normal(_) => &[true, false],
            Self::Recovery => &[false],
        }
    }
}

fn enumerate(mf: &Media, mode: &WorkerMode) -> Result<Vec<Candidate>> {
    let mut candidates = Vec::new();
    for &hardware in mode.sources() {
        match mf.encoders(hardware) {
            Ok(list) => {
                for (index, object) in list.into_iter().enumerate() {
                    let failed = if let (true, WorkerMode::Normal(history)) = (hardware, mode) {
                        // SAFETY: Read the activation object's attributes on its MTA.
                        let clsid = unsafe { object.GetGUID(&MFT_TRANSFORM_CLSID_Attribute) }.ok();
                        let mut slots = lock_or_recover(history);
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
            Err(e) if encoder_memory_error(&e) => return Err(system_allocation_error(e)),
            Err(e) => tracing::debug!(%e,hardware,"H.264 enumeration failed"),
        }
    }
    if candidates.is_empty() {
        return Err(failure("No Media Foundation NV12/H.264 encoder"));
    }
    Ok(candidates)
}

fn run(rx: Receiver<Request>, ready: Sender<Result<HardwareEncoderInfo>>, mode: WorkerMode) {
    // Rust drops these locals in reverse order. No MF object or buffer crosses the MTA.
    #[cfg(test)]
    live_stage("starting Media Foundation");
    let mf = match Media::start() {
        Ok(mf) => mf,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    #[cfg(test)]
    live_stage("enumerating transforms");
    let mut candidates = match enumerate(&mf, &mode) {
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
    let mut active: Option<(usize, u64, Transform)> = None;
    let mut cadence = OutputCadence::default();
    let mut started = 0;
    for mut job in rx {
        let mut result: Option<Result<Picture>> = None;
        if active
            .as_ref()
            .is_some_and(|(_, _, t)| t.format.size() != job.format.size())
        {
            active = None;
        }
        let current = active.as_ref().map_or(0, |(i, ..)| *i);
        let software = active.is_some() && !candidates[current].hardware;
        let revisit_hardware = software && !crate::memory::pressure().is_low();
        let now = Instant::now();
        for (index, candidate) in candidates.iter_mut().enumerate() {
            if let Some(Err(error)) = &result {
                if matches!(error, CaptureError::MemoryPressure) {
                    break;
                }
                if candidate.hardware && encoder_memory_error(error) {
                    continue;
                }
            }
            // Keep a working hardware encoder. Software fallback must still
            // revisit earlier hardware candidates once their cooldown expires.
            if (index < current && !(revisit_hardware && candidate.hardware))
                || (candidate.hardware
                    && lock_or_recover(&candidate.failed).cooling_down(job.format, now))
            {
                continue;
            }
            if let Some((active_index, _, encoder)) = &mut active {
                if *active_index == index {
                    let format = if candidate.hardware {
                        cadence.picture(job.format, job.passed)
                    } else {
                        job.format
                    };
                    if let Err(error) = encoder.update_rates(format) {
                        result = Some(Err(error));
                        active = None;
                        break;
                    }
                    // A hardware driver can crash at every start, and this path does not guard
                    // against that. Its encoder goes on with the bitrate that it has.
                    if !candidate.hardware && encoder.needs_restart() {
                        tracing::info!("H.264 encoder restarts for a bitrate that it refused");
                        // The same activation object cannot hold two encoders.
                        active = None;
                    }
                }
            }
            // Keep the software stream intact until a fresh transform has
            // actually produced its first verified IDR.
            let mut previous = None;
            if active.as_ref().is_none_or(|(i, ..)| *i != index) {
                #[cfg(test)]
                live_stage(format_args!(
                    "candidate={index} hardware={} size={:?} activating",
                    candidate.hardware,
                    job.format.size()
                ));
                let setup = Transform::new(&mf, candidate, &mut job);
                if job.startup == Startup::Superseded {
                    // The caller cancelled this request or handed it to a replacement.
                    return;
                }
                match setup {
                    Ok(t) => {
                        #[cfg(test)]
                        live_stage(format_args!("candidate={index} encoding first picture"));
                        started += 1;
                        cadence = OutputCadence::default();
                        previous = active.replace((index, started, t));
                    }
                    Err(e) => {
                        tracing::debug!(%e,"MFT activation failed");
                        #[cfg(test)]
                        live_stage(format_args!("candidate={index} setup failed: {e}"));
                        result = Some(Err(candidate.failed(job.format, e)));
                        continue;
                    }
                }
            }
            let Some((_, transform, encoder)) = &mut active else {
                break;
            };
            match encoder.encode(&mf, &job.nv12, job.force, job.passed) {
                Ok((payload, idr)) => {
                    if candidate.hardware {
                        lock_or_recover(&candidate.failed).forget(job.format);
                    }
                    result = Some(Ok(Picture {
                        payload,
                        idr,
                        hardware: candidate.hardware,
                        transform: *transform,
                    }));
                    break;
                }
                Err(e) => {
                    tracing::debug!(%e,"MFT encoding failed");
                    #[cfg(test)]
                    live_stage(format_args!(
                        "candidate={index} encode failed, releasing: {e}"
                    ));
                    result = Some(Err(candidate.failed(job.format, e)));
                    active = previous;
                }
            }
        }
        let result = result.unwrap_or_else(|| Err(failure("No compatible H.264 transform")));
        if job.response.send((job.nv12, result)).is_err() {
            break;
        }
    }
    #[cfg(test)]
    live_stage("releasing transforms and Media Foundation");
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
pub(crate) struct WorkerExit(Option<(thread::JoinHandle<()>, Receiver<()>)>);

impl WorkerExit {
    // Keep both permits on the worker until it finishes COM cleanup without
    // charging a shutdown wait to the current frame's response deadline.
    fn detach(&mut self) {
        self.0 = None;
    }

    pub(crate) fn spawn(name: &str, run: impl FnOnce() + Send + 'static) -> Result<Self> {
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
            .map_err(|e| system_allocation_error(no_thread(&e)))?;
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
            #[cfg(test)]
            eprintln!("MF worker {:?} shutdown timed out", worker.thread().id());
            return;
        }
        let _ = worker.join();
    }
}

/// Hardware MFTs are preferred. A synchronous software MFT is tried on driver failure.
pub struct MfH264Encoder {
    requests: SyncSender<Request>,
    _worker: WorkerExit,
    group: WorkerGroup,
    info: HardwareEncoderInfo,
    fps: u32,
    profile: QualityProfile,
    previous: Option<(u64, u32, u32, u32)>,
    hardware: Option<bool>,
    transform: Option<u64>,
    nv12: Vec<u8>,
    response_timeout: Duration,
    /// See `set_time`, and what it was at the last picture.
    time: Duration,
    last: Option<Duration>,
}

type WorkerMain =
    dyn Fn(Receiver<Request>, Sender<Result<HardwareEncoderInfo>>, WorkerMode) + Send + Sync;

/// Replacement encoders of one stream share the worker limit and failure records.
#[derive(Clone)]
pub(crate) struct WorkerGroup {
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
    pub(crate) fn start(&self) -> Result<MfH264Encoder> {
        self.start_before(None)
    }

    fn start_before(&self, spare: Option<(Instant, &PendingActivation)>) -> Result<MfH264Encoder> {
        let permit = WorkerPermit::acquire(&self.live, MAX_ENCODER_WORKERS)?;
        let run = self.run.clone();
        // Resetting the media epoch drops the encoder, not a driver still
        // blocked in ActivateObject. Never spend the last slot of this stream
        // on another hardware activation with no room for a fallback.
        let mode = if spare.is_some() || self.live.load(Ordering::Relaxed) == MAX_ENCODER_WORKERS {
            WorkerMode::Recovery
        } else {
            WorkerMode::Normal(self.history.clone())
        };
        let (tx, rx) = mpsc::sync_channel(1);
        let (ready, result) = mpsc::channel();
        // Locals drop in reverse order on initialization failure or timeout.
        // Disconnect the request channel before waiting for the worker.
        let mut worker = WorkerExit::spawn("tailnet-mf-h264", move || {
            let _permit = permit;
            run(rx, ready, mode);
        })?;
        let requests = tx;
        let init = Duration::from_secs(4);
        let ready = if let Some((deadline, stall)) = spare {
            let end = deadline.min(Instant::now() + init);
            // Only a spare races an in-flight activation. Wake immediately on
            // readiness and bound the delay if hardware reclaimed the buffer.
            loop {
                let left = end.saturating_duration_since(Instant::now());
                if left.is_zero() || lock_or_recover(&stall.buffer).is_none() {
                    worker.detach();
                    return Err(failure("Software H.264 startup expired or superseded"));
                }
                match result.recv_timeout(left.min(Duration::from_millis(10))) {
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Ok(Ok(info)) => break Ok(Ok(info)),
                    other => {
                        worker.detach();
                        break other;
                    }
                }
            }
        } else {
            result.recv_timeout(init)
        };
        let info = ready.map_err(|e| match e {
            mpsc::RecvTimeoutError::Timeout => failure("Media Foundation initialization timeout"),
            mpsc::RecvTimeoutError::Disconnected => {
                failure("Media Foundation initialization disconnected")
            }
        })??;
        Ok(MfH264Encoder {
            requests,
            _worker: worker,
            group: self.clone(),
            info,
            fps: 30,
            profile: QualityProfile::Auto,
            previous: None,
            hardware: None,
            transform: None,
            nv12: Vec::new(),
            response_timeout: Duration::from_secs(5),
            time: Duration::ZERO,
            last: None,
        })
    }

    /// Starts an encoder in the background and has it encode pictures of this size.
    pub(crate) fn try_out(
        &self,
        size: (u32, u32),
        profile: QualityProfile,
        fps: u8,
    ) -> Result<EncoderTrial> {
        let group = self.clone();
        let (tx, result) = mpsc::channel();
        thread::Builder::new()
            .name("tailnet-h264-trial".into())
            .spawn(move || {
                // A failed encoder, or one that nobody waits for, ends in this thread too.
                let _ = tx.send(group.start().and_then(|mut encoder| {
                    encoder.set_profile(profile, fps);
                    encoder.encode_black(size)?;
                    Ok(encoder)
                }));
            })
            .map_err(|e| system_allocation_error(no_thread(&e)))?;
        Ok(EncoderTrial { size, result })
    }
}

/// An encoder that is being tried out. A driver in trouble can take seconds to answer,
/// and the thread that encodes serves every monitor.
pub(crate) struct EncoderTrial {
    size: (u32, u32),
    result: Receiver<Result<MfH264Encoder>>,
}

impl EncoderTrial {
    pub(crate) fn size(&self) -> (u32, u32) {
        self.size
    }

    /// `None` while the trial is running.
    pub(crate) fn poll(&self) -> Option<Result<MfH264Encoder>> {
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(failure("encoder trial stopped"))),
        }
    }
}

#[cfg(test)]
impl EncoderTrial {
    pub(crate) fn wait(&self) -> Result<MfH264Encoder> {
        self.result.recv().unwrap()
    }

    pub(crate) fn finished(size: (u32, u32), encoder: Result<MfH264Encoder>) -> Self {
        let (tx, result) = mpsc::channel();
        assert!(tx.send(encoder).is_ok());
        Self { size, result }
    }
}

#[cfg(test)]
impl WorkerGroup {
    /// Encoders that start and encode only while `working` is set. They do not start
    /// before `gate` is free.
    pub(crate) fn mock(working: Arc<std::sync::atomic::AtomicBool>, gate: Arc<Mutex<()>>) -> Self {
        Self {
            run: Arc::new(move |rx: Receiver<Request>, ready: Sender<_>, _| {
                drop(gate.lock().unwrap());
                let check = || {
                    working
                        .load(Ordering::Relaxed)
                        .then_some(())
                        .ok_or_else(|| failure("mock"))
                };
                let _ = ready.send(check().map(|()| HardwareEncoderInfo {
                    mf_h264_available: true,
                    preferred_vendor: None,
                    fallback_reason: None,
                }));
                for job in rx {
                    let picture = check().map(|()| Picture {
                        payload: vec![1; 128],
                        idr: job.force,
                        hardware: false,
                        transform: 1,
                    });
                    let _ = job.response.send((job.nv12, picture));
                }
            }),
            ..Self::default()
        }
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
    /// The time of the next picture by a `PictureClock`. A busy PC makes fewer pictures than
    /// asked for, and each gets more room then. Without it all come at the asked rate.
    pub(crate) fn set_time(&mut self, time: Duration) {
        self.time = time;
    }

    pub(crate) fn reset_elapsed(&mut self) {
        self.last = None;
    }

    pub(crate) fn discard_scratch(&mut self) {
        self.nv12 = Vec::new();
        self.previous = None;
        self.reset_elapsed();
    }

    #[cfg(test)]
    pub(crate) fn last_picture_time(&self) -> Option<Duration> {
        self.last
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
    /// Shows that pictures of this size can be encoded. The next one starts a new stream.
    ///
    /// A driver starts with a key picture on its own. It has to be asked for every later
    /// one, and the first real picture is a later one. So it has to pass that here as well.
    fn encode_black(&mut self, (width, height): (u32, u32)) -> Result<()> {
        self.previous = None;
        let (width, height) = bitstream::black_nv12(width, height, &mut self.nv12)?;
        let mut last = None;
        // The second picture may come from another encoder, which is new then.
        for _ in 0..3 {
            self.encode_nv12(width, height, true)?;
            if last == self.transform {
                // The first real picture does not come after these.
                self.last = None;
                return Ok(());
            }
            last = self.transform;
        }
        Err(failure("MFT changed during the trial"))
    }

    fn receive(
        &mut self,
        rx: Receiver<Progress>,
        format: Format,
        grace: Duration,
    ) -> std::result::Result<Reply, EncodeError> {
        let deadline = Instant::now() + self.response_timeout;
        let mut pending: Option<PendingActivation> = None;
        let mut wake = deadline;
        loop {
            match rx.recv_timeout(wake.saturating_duration_since(Instant::now())) {
                Ok(Progress::Done(reply)) => return Ok(reply),
                Ok(Progress::Activating(next)) => {
                    wake = deadline.min(next.since + grace);
                    pending = Some(next);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(EncodeError::Disconnected),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if Instant::now() >= deadline {
                        if let Some(stall) = pending {
                            // Race a returning activation under the same handoff lock.
                            // Only an unclaimed picture means activation itself stalled.
                            if lock_or_recover(&stall.buffer).take().is_some() {
                                lock_or_recover(&stall.failed).remember(format, Instant::now());
                            }
                        }
                        return Err(EncodeError::Timeout);
                    }
                    // Attempt one spare per activation, retaining the failure
                    // record until the original returns or the deadline passes.
                    wake = deadline;
                    let Some(stall) = pending.as_ref() else {
                        continue;
                    };
                    if lock_or_recover(&stall.buffer).is_none() {
                        continue;
                    }
                    // Keep the original viable if either permit or MF startup fails.
                    let mut replacement = match self.group.start_before(Some((deadline, stall))) {
                        Ok(worker) => worker,
                        Err(e) => {
                            tracing::debug!(%e, "H.264 software fallback unavailable");
                            continue;
                        }
                    };
                    let mut buffer = lock_or_recover(&stall.buffer);
                    if Instant::now() >= deadline {
                        replacement._worker.detach();
                        continue;
                    }
                    let Some(nv12) = buffer.take() else {
                        replacement._worker.detach();
                        continue;
                    };
                    let (response, next) = mpsc::channel();
                    let retry = Request {
                        format,
                        nv12,
                        force: true,
                        passed: Duration::ZERO,
                        response: Response(response),
                        startup: Startup::Cold,
                    };
                    if let Err(e) = replacement.requests.try_send(retry) {
                        let job = match e {
                            mpsc::TrySendError::Full(job)
                            | mpsc::TrySendError::Disconnected(job) => job,
                        };
                        *buffer = Some(job.nv12);
                        replacement._worker.detach();
                        continue;
                    }
                    // This request's buffer lock is the handoff gate. If ActivateObject
                    // returns during the trial, hardware waits here for the same NV12
                    // storage. Neither the software worker nor its MFT uses this lock.
                    let left = deadline.saturating_duration_since(Instant::now());
                    let reply = match next.recv_timeout(left) {
                        Ok(Progress::Done((storage, result))) => {
                            let usable = |p: &Picture| p.idr && !p.payload.is_empty();
                            if !result.as_ref().is_ok_and(usable) {
                                match &result {
                                    Err(e) => tracing::debug!(%e, "H.264 software trial failed"),
                                    Ok(_) => tracing::debug!("H.264 software trial lacked an IDR"),
                                }
                                *buffer = Some(storage);
                                replacement._worker.detach();
                                continue;
                            }
                            Ok((storage, result))
                        }
                        Ok(Progress::Activating(_)) => unreachable!("software-only spare"),
                        Err(mpsc::RecvTimeoutError::Timeout) => Err(EncodeError::Timeout),
                        Err(mpsc::RecvTimeoutError::Disconnected) => Err(EncodeError::Disconnected),
                    };
                    // The spare either produced an IDR or lost the buffer. In both
                    // cases the original worker can no longer finish this request.
                    drop(buffer);
                    lock_or_recover(&stall.failed).remember(format, Instant::now());
                    self._worker.detach();
                    if reply.is_err() {
                        replacement._worker.detach();
                    } else {
                        self.requests = replacement.requests;
                        self._worker = replacement._worker;
                        self.info = replacement.info;
                    }
                    return reply;
                }
            }
        }
    }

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
        let picture = self.encode_nv12(width, height, force)?;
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

    fn encode_nv12(
        &mut self,
        width: u32,
        height: u32,
        force: bool,
    ) -> std::result::Result<Picture, EncodeError> {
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
        let before = self.last.replace(self.time).unwrap_or(self.time);
        self.requests
            .try_send(Request {
                format,
                nv12: std::mem::take(&mut self.nv12),
                force,
                passed: self.time.saturating_sub(before).min(LONGEST_STEP),
                response: Response(response),
                startup: if self.transform.is_none() {
                    Startup::Cold
                } else {
                    Startup::Established
                },
            })
            .map_err(|e| match e {
                mpsc::TrySendError::Full(job) => {
                    self.nv12 = job.nv12;
                    EncodeError::Busy
                }
                mpsc::TrySendError::Disconnected(_) => EncodeError::Disconnected,
            })?;
        let (storage, picture) = self.receive(rx, format, ACTIVATION_GRACE)?;
        self.nv12 = storage;
        let picture = picture?;
        if force && !picture.idr {
            return Err(failure("MFT did not produce a requested IDR").into());
        }
        self.hardware = Some(picture.hardware);
        self.transform = Some(picture.transform);
        Ok(picture)
    }
}

/// Metadata for the picture actually emitted, not the caller's keyframe request.
pub struct EncodedChunks {
    pub packets: Vec<Vec<u8>>,
    pub h264_delta: bool,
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
    time: crate::picture_clock::PictureTime,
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
            time: Default::default(),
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

    /// Release cached images without bypassing a worker's restart delay.
    pub fn trim_memory(&mut self) {
        self.tiles.discard_baseline();
        if let Some(video) = &mut self.video {
            video.discard_scratch();
        }
        self.reset = true;
    }

    /// See `MfH264Encoder::set_time`.
    pub fn set_time(&mut self, time: Duration) {
        self.time.set(time);
    }

    /// Both the reading and the interval since idle must use the same picture clock.
    pub fn advance_time(&mut self, reading: Duration, since_idle: Option<Duration>) {
        self.time.advance(reading, since_idle);
    }

    fn try_video(&mut self, frame: &RawFrame, force: bool) -> Result<Option<EncodedFrame>> {
        let encoded = self.try_video_picture(frame, force)?;
        if encoded.is_none() {
            if let Some(video) = &mut self.video {
                video.reset_elapsed();
            }
        }
        Ok(encoded)
    }

    fn try_video_picture(&mut self, frame: &RawFrame, force: bool) -> Result<Option<EncodedFrame>> {
        if self.profile == QualityProfile::SharpText {
            return Ok(None);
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
            return Ok(None);
        }
        let Some(video) = self.video.as_mut() else {
            return Ok(None);
        };
        video.set_time(self.time.adjusted.unwrap_or_default());
        Ok(
            match video.encode_picture(frame, force || self.reset || self.retry.is_some()) {
                Ok(output) => {
                    self.reset = false;
                    let restarted = self.restart.take().is_some();
                    if self.retry.take().is_some()
                        || restarted
                        || video.hardware_active() == Some(true)
                    {
                        self.fallback = None;
                    }
                    if video.hardware_active() == Some(false) && self.fallback.is_none() {
                        self.fallback = Some("Software H.264 encoder in use".into());
                    }
                    Some(output)
                }
                Err(EncodeError::Transform(CaptureError::MemoryPressure)) => {
                    self.schedule_restart(CaptureError::MemoryPressure);
                    self.trim_memory();
                    return Err(CaptureError::MemoryPressure);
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
            },
        )
    }

    pub fn encode_chunks(
        &mut self,
        frame: &RawFrame,
        force_keyframe: bool,
        max_wire_bytes: usize,
    ) -> Result<Vec<Vec<u8>>> {
        self.encode_chunks_tagged(frame, force_keyframe, max_wire_bytes, false)
            .map(|batch| batch.packets)
    }

    /// Use monitor-tagged fragmentation only for peers that negotiated it.
    pub fn encode_chunks_tagged(
        &mut self,
        frame: &RawFrame,
        force_keyframe: bool,
        max_wire_bytes: usize,
        tagged: bool,
    ) -> Result<EncodedChunks> {
        if let Some(encoded) = self.try_video(frame, force_keyframe)? {
            let packets = super::codec::split_frame(&encoded, max_wire_bytes, tagged);
            self.reset = packets.is_err();
            if packets.is_ok() && encoded.is_keyframe {
                self.tiles.discard_baseline();
            }
            return Ok(EncodedChunks {
                packets: packets?,
                h264_delta: !encoded.is_keyframe,
            });
        }
        let chunks = self.tiles.encode_chunks_tagged(
            frame,
            force_keyframe || self.reset,
            max_wire_bytes,
            tagged,
        )?;
        self.reset = false;
        Ok(EncodedChunks {
            packets: chunks,
            h264_delta: false,
        })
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
        if let Some(encoded) = self.try_video(frame, force_keyframe)? {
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

    #[test]
    fn sustained_slow_pictures_share_the_same_bitrate_and_recover_without_a_burst() {
        let format = Format {
            width: 1280,
            height: 720,
            fps: 60,
            bitrate: 5_529_600,
        };
        let mut cadence = OutputCadence::default();
        let mut fps = |ms| {
            let output = cadence.picture(format, Duration::from_millis(ms));
            assert_eq!(output.bitrate, format.bitrate);
            output.fps
        };
        assert_eq!([16, 500, 500, 16].map(&mut fps), [60; 4]);
        assert_eq!([500, 500, 500, 490].map(&mut fps), [60, 60, 2, 2]);
        assert_eq!([16, 200, 200, 200].map(&mut fps), [60, 60, 60, 5]);
        assert_eq!([0, 500, 500].map(&mut fps), [60; 3]);
        let changed = Format { fps: 30, ..format };
        assert_eq!(cadence.picture(changed, LONGEST_STEP).fps, 30);
    }

    #[test]
    fn picture_idle_cpu_timing() {
        let mut monitors = [(); 2].map(|_| AdaptiveEncoder::new_tiles_only(64, true));
        crate::picture_clock::check_idle_timing(|id, reading, since_idle| {
            monitors[id].advance_time(reading, since_idle);
            monitors[id].time.adjusted
        });
        monitors[0].set_time(Duration::from_secs(7));
        assert_eq!(monitors[0].time.adjusted, Some(Duration::from_secs(7)));
    }

    fn frame() -> RawFrame {
        let mut source = MockFrameSource::new(640, 480);
        source.select_monitor(0).unwrap();
        source.capture_frame(1).unwrap().unwrap()
    }

    #[test]
    fn the_encoder_learns_how_much_time_a_picture_took() {
        let (seen, passed) = mpsc::channel();
        let mut encoder = mock_adaptive(move |rx, ready, _| {
            ready.send(Ok(mock_info())).unwrap();
            for job in rx {
                seen.send(job.passed.as_millis()).unwrap();
                let picture = Picture {
                    payload: vec![1],
                    idr: job.force,
                    hardware: false,
                    transform: 1,
                };
                job.response.send((job.nv12, Ok(picture))).unwrap();
            }
        });
        let mut frame = frame();
        for ms in [5_000, 5_016, 5_266, 5_266, 65_266, 100] {
            encoder.set_time(Duration::from_millis(ms));
            encoder.encode(&frame, false).unwrap();
            frame.sequence += 1;
        }
        // Resume the same stream without charging a pause or forcing an IDR.
        encoder.advance_time(Duration::from_secs(90), Some(Duration::ZERO));
        assert!(!encoder.encode(&frame, false).unwrap().is_keyframe);
        frame.sequence += 1;
        encoder.advance_time(Duration::from_millis(90_200), None);
        encoder.encode(&frame, false).unwrap();
        frame.sequence += 1;
        encoder.set_profile(QualityProfile::SharpText, 60);
        encoder.advance_time(Duration::from_secs(95), None);
        assert_eq!(
            encoder.encode(&frame, false).unwrap().codec,
            VideoCodec::DirtyRectBgraZlib
        );
        frame.sequence += 1;
        encoder.set_profile(QualityProfile::Auto, 60);
        encoder.advance_time(Duration::from_secs(100), None);
        encoder.encode(&frame, false).unwrap();
        frame.sequence += 1;
        encoder.advance_time(Duration::from_millis(100_150), None);
        encoder.encode(&frame, false).unwrap();
        let passed: Vec<_> = passed.try_iter().collect();
        assert_eq!(passed, [0, 16, 250, 0, 500, 0, 0, 200, 0, 150]);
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
        run: impl Fn(Receiver<Request>, Sender<Result<HardwareEncoderInfo>>, WorkerMode)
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
        _: WorkerMode,
    ) {
        ready.send(Ok(mock_info())).unwrap();
        for job in rx {
            let picture = Picture {
                payload: vec![1; 128],
                idr: job.force,
                hardware: true,
                transform: 1,
            };
            job.response.send((job.nv12, Ok(picture))).unwrap();
        }
    }

    #[test]
    fn a_trial_asks_for_a_second_key_picture_of_the_same_encoder() {
        // Which encoder makes each picture, and which picture is not the key picture that
        // was asked for.
        for (transforms, delta, pictures) in [
            (&[1, 1][..], None, Some(2)),
            (&[1, 1], Some(1), None),
            // Another one took over, which can be hardware as well.
            (&[1, 2, 2], None, Some(3)),
            (&[1, 2, 2], Some(2), None),
            (&[1, 2, 3], None, None),
        ] {
            let (seen, requests) = mpsc::channel();
            let seen = Mutex::new(seen);
            let made = transforms.to_vec();
            let group = WorkerGroup {
                run: Arc::new(move |rx: Receiver<Request>, ready: Sender<_>, _| {
                    ready.send(Ok(mock_info())).unwrap();
                    for (index, job) in rx.into_iter().enumerate() {
                        seen.lock().unwrap().send(job.force).unwrap();
                        let picture = Picture {
                            payload: vec![1],
                            idr: job.force && delta != Some(index),
                            hardware: true,
                            transform: made.get(index).copied().unwrap_or(9),
                        };
                        job.response.send((job.nv12, Ok(picture))).unwrap();
                    }
                }),
                ..WorkerGroup::default()
            };
            let trial = group.try_out((16, 16), QualityProfile::Auto, 30).unwrap();
            let result = trial.wait();
            assert_eq!(
                result.is_ok(),
                pictures.is_some(),
                "{transforms:?} {delta:?}"
            );
            if let Some(pictures) = pictures {
                let asked: Vec<bool> = requests.try_iter().collect();
                assert_eq!(asked, vec![true; pictures]);
                // The first real picture starts the stream of the viewer.
                assert!(result.unwrap().encode(&frame(), false).unwrap().is_keyframe);
            }
        }
    }

    #[test]
    fn hardware_returning_during_spare_startup_keeps_the_first_picture() {
        original_keeps_picture(false);
    }

    #[test]
    fn no_software_candidates_leaves_nv12_with_hardware() {
        original_keeps_picture(true);
    }

    fn original_keeps_picture(no_software: bool) {
        let (resume, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        let (released, disconnected) = mpsc::channel();
        let mut adaptive = mock_adaptive(move |rx, ready, mode| {
            if matches!(mode, WorkerMode::Recovery) {
                assert_eq!(mode.sources(), &[false]);
                if no_software {
                    ready.send(Err(failure("no software MFT"))).unwrap();
                } else {
                    // Hold readiness until the caller abandons the spare.
                    resume.send(()).unwrap();
                }
                assert!(matches!(
                    rx.recv_timeout(Duration::from_secs(2)),
                    Err(mpsc::RecvTimeoutError::Disconnected)
                ));
                released.send(()).unwrap();
                if no_software {
                    resume.send(()).unwrap();
                }
                return;
            }
            ready.send(Ok(mock_info())).unwrap();
            let mut job = rx.recv().unwrap();
            let failed = Arc::new(Mutex::new(FailedSizes::default()));
            job.activate(&failed, || {
                wait.lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            });
            assert!(!job.nv12.is_empty());
            let picture = Picture {
                payload: vec![9],
                idr: true,
                hardware: true,
                transform: 1,
            };
            job.response.send((job.nv12, Ok(picture))).unwrap();
        });
        let encoder = adaptive.video.as_mut().unwrap();
        assert_eq!(encoder.encode(&frame(), false).unwrap().payload, vec![9]);
        assert_eq!(encoder.hardware_active(), Some(true));
        disconnected.recv_timeout(Duration::from_secs(3)).unwrap();
    }

    #[test]
    fn rejected_software_handoff_returns_the_picture_to_slow_hardware() {
        for (software_error, hardware_error) in [(true, false), (false, false), (true, true)] {
            let (resume, wait) = mpsc::channel();
            let wait = Mutex::new(wait);
            let failed = Arc::new(Mutex::new(FailedSizes::default()));
            let record = failed.clone();
            let mut adaptive = mock_adaptive(move |rx, ready, mode| {
                ready.send(Ok(mock_info())).unwrap();
                let mut job = rx.recv().unwrap();
                if matches!(mode, WorkerMode::Recovery) {
                    // Hardware finishes activation while software owns the buffer.
                    resume.send(()).unwrap();
                    let result = if software_error {
                        Err(failure("software rejected this size"))
                    } else {
                        Ok(Picture {
                            payload: vec![7],
                            idr: false,
                            hardware: false,
                            transform: 1,
                        })
                    };
                    job.response.send((job.nv12, result)).unwrap();
                    return;
                }
                let storage = job.nv12.as_ptr();
                job.activate(&record, || {
                    wait.lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                });
                assert!(job.startup == Startup::Cold);
                assert_eq!(job.nv12.as_ptr(), storage);
                let picture = |idr| Picture {
                    payload: vec![9],
                    idr,
                    hardware: true,
                    transform: 1,
                };
                let first = if hardware_error {
                    Err(failure("hardware failed"))
                } else {
                    Ok(picture(true))
                };
                job.response.send((job.nv12, first)).unwrap();
                let next = rx.recv().unwrap();
                assert_eq!(next.force, hardware_error);
                assert_eq!(next.nv12.as_ptr(), storage);
                next.response
                    .send((next.nv12, Ok(picture(next.force))))
                    .unwrap();
            });

            let encoder = adaptive.video.as_mut().unwrap();
            let mut raw = frame();
            let first = encoder.encode(&raw, false);
            if hardware_error {
                assert!(matches!(
                    first,
                    Err(CaptureError::EncodeFailed(reason)) if reason == "hardware failed"
                ));
                assert_eq!(encoder.hardware_active(), None);
            } else {
                let first = first.unwrap();
                assert!(first.is_keyframe);
                assert_eq!(first.payload, [9]);
                assert_eq!(encoder.hardware_active(), Some(true));
            }
            assert!(!encoder.nv12.is_empty());
            assert!(failed.lock().unwrap().0.is_empty());
            raw.sequence += 1;
            let next = encoder.encode(&raw, false).unwrap();
            assert_eq!(next.is_keyframe, hardware_error);
            assert_eq!(encoder.hardware_active(), Some(true));
        }
    }

    #[test]
    fn stalled_cold_activation_transfers_nv12_and_ignores_late_completion() {
        let gate = Arc::new(Mutex::new(()));
        let hold = gate.lock().unwrap();
        let blocked = gate.clone();
        let (late, completion) = mpsc::channel();
        let failed = Arc::new(Mutex::new(FailedSizes::default()));
        let record = failed.clone();
        let original = AtomicUsize::new(0);
        let recoveries = AtomicUsize::new(0);
        let mut adaptive = mock_adaptive(move |rx, ready, mode| {
            ready.send(Ok(mock_info())).unwrap();
            let mut job = rx.recv().unwrap();
            if matches!(mode, WorkerMode::Normal(_)) {
                assert_eq!(mode.sources(), &[true, false]);
                assert!(job.startup == Startup::Cold);
                assert_eq!(
                    original.swap(job.nv12.as_ptr() as usize, Ordering::SeqCst),
                    0
                );
                job.activate(&record, || drop(blocked.lock().unwrap()));
                late.send(job.startup == Startup::Superseded && job.nv12.is_empty())
                    .unwrap();
                return;
            }
            assert_eq!(mode.sources(), &[false]);
            assert!(job.force);
            let picture = |idr| Picture {
                payload: vec![7],
                idr,
                hardware: false,
                transform: 1,
            };
            if recoveries.fetch_add(1, Ordering::Relaxed) != 0 {
                // The first picture after an epoch reset uses fresh storage.
                assert!(!job.nv12.is_empty());
                job.response.send((job.nv12, Ok(picture(true)))).unwrap();
                return;
            }
            assert_eq!(job.nv12.as_ptr() as usize, original.load(Ordering::SeqCst));
            job.response.send((job.nv12, Ok(picture(true)))).unwrap();
            let next = rx.recv().unwrap();
            assert!(!next.force);
            let result = Ok(picture(next.force));
            next.response.send((next.nv12, result)).unwrap();
            let resized = rx.recv().unwrap();
            assert!(resized.startup == Startup::Established && resized.force);
            assert_ne!(resized.format.size(), job.format.size());
            assert_eq!(mode.sources(), &[false]);
            resized
                .response
                .send((resized.nv12, Ok(picture(true))))
                .unwrap();
        });
        let mut encoder = adaptive.video.take().unwrap();
        let mut raw = frame();
        let first = encoder.encode(&raw, false).unwrap();
        assert!(first.is_keyframe);
        assert_eq!(encoder.hardware_active(), Some(false));
        assert!(!encoder.nv12.is_empty());
        assert_eq!(encoder.group.live.load(Ordering::Relaxed), 2);
        assert_eq!(failed.lock().unwrap().0.len(), 1);
        assert!(encoder.group.start().is_err());
        failed.lock().unwrap().0.front_mut().unwrap().after = Instant::now();
        raw.sequence += 1;
        let next = encoder.encode(&raw, false).unwrap();
        assert_eq!(next.sequence, raw.sequence);
        assert!(!next.is_keyframe);
        assert_eq!(encoder.hardware_active(), Some(false));
        let mut source = MockFrameSource::new(320, 240);
        source.select_monitor(0).unwrap();
        let mut resized = source.capture_frame(1).unwrap().unwrap();
        resized.sequence = raw.sequence + 1;
        assert!(encoder.encode(&resized, false).unwrap().is_keyframe);
        assert_eq!(encoder.hardware_active(), Some(false));

        // A lock/unlock drops the working transform while the first worker
        // is still inside the driver, even after its size cooldown expired.
        drop(encoder);
        let mut resumed = adaptive.workers.as_ref().unwrap().start().unwrap();
        let picture = resumed.encode(&resized, false).unwrap();
        assert!(picture.is_keyframe);
        assert_eq!(resumed.hardware_active(), Some(false));
        drop(hold);
        assert!(completion.recv_timeout(Duration::from_secs(5)).unwrap());
    }

    #[test]
    fn a_disconnected_software_trial_reports_the_lost_request() {
        let (requests, _jobs) = mpsc::sync_channel(1);
        let mut encoder = mock_video(requests);
        encoder.group.run = Arc::new(|rx, ready, mode| {
            assert!(matches!(mode, WorkerMode::Recovery));
            ready.send(Ok(mock_info())).unwrap();
            drop(rx.recv().unwrap());
        });
        let (tx, rx) = mpsc::channel();
        let failed = Arc::new(Mutex::new(FailedSizes::default()));
        let format = Format {
            width: 640,
            height: 480,
            fps: 30,
            bitrate: 900_000,
        };
        tx.send(Progress::Activating(PendingActivation {
            since: Instant::now(),
            buffer: Arc::new(Mutex::new(Some(vec![42]))),
            failed: failed.clone(),
        }))
        .unwrap();
        assert!(matches!(
            encoder.receive(rx, format, Duration::ZERO),
            Err(EncodeError::Disconnected)
        ));
        assert!(failed.lock().unwrap().cooling_down(format, Instant::now()));
        assert_eq!(encoder.hardware_active(), None);
    }

    #[test]
    fn cold_activation_releases_only_unsubmitted_pictures_on_cancel() {
        enum CancelAt {
            Queued,
            Activating,
            Claimed,
        }
        for stage in [CancelAt::Queued, CancelAt::Activating, CancelAt::Claimed] {
            let (requests, _jobs) = mpsc::sync_channel(1);
            let mut encoder = mock_video(requests);
            let live = &encoder.group.live;
            let _first = WorkerPermit::acquire(live, MAX_ENCODER_WORKERS).unwrap();
            let _second = WorkerPermit::acquire(live, MAX_ENCODER_WORKERS).unwrap();
            let (tx, rx) = mpsc::channel();
            let failed = Arc::new(Mutex::new(FailedSizes::default()));
            let format = Format {
                width: 640,
                height: 480,
                fps: 30,
                bitrate: 900_000,
            };
            let mut job = Request {
                format,
                nv12: vec![42],
                force: true,
                passed: Duration::ZERO,
                response: Response(tx),
                startup: Startup::Cold,
            };
            encoder.response_timeout = Duration::from_millis(50);
            let mut timeout = |rx| {
                assert!(matches!(
                    encoder.receive(rx, format, Duration::ZERO),
                    Err(EncodeError::Timeout)
                ));
            };
            match stage {
                CancelAt::Queued => job.activate(&failed, || drop(rx)),
                CancelAt::Activating => job.activate(&failed, || timeout(rx)),
                CancelAt::Claimed => {
                    job.activate(&failed, || {});
                    timeout(rx);
                }
            }
            if matches!(stage, CancelAt::Claimed) {
                assert!(job.startup == Startup::Cold);
                assert_eq!(job.nv12, [42]);
            } else {
                assert!(job.startup == Startup::Superseded && job.nv12.is_empty());
            }
            assert_eq!(
                failed.lock().unwrap().cooling_down(format, Instant::now()),
                matches!(stage, CancelAt::Activating)
            );
            assert_eq!(encoder.group.live.load(Ordering::Relaxed), 2);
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
        let batch = encoder
            .encode_chunks_tagged(&raw, false, 1024, true)
            .unwrap();
        assert!(!batch.h264_delta);
        let (key, _) = tailnet_desk_protocol::decode_encoded_frame(&batch.packets[0]).unwrap();
        assert_eq!(key.codec, VideoCodec::H264AnnexB);
        assert!(key.is_keyframe && !encoder.tiles.has_baseline());
        encoder.set_profile(QualityProfile::SharpText, 30);
        assert!(encoder.encode(&raw, false).unwrap().is_keyframe);
    }

    #[test]
    fn memory_pressure_drops_one_picture_and_keeps_restart_backoff_across_trim() {
        let starts = Arc::new(AtomicUsize::new(0));
        let count = starts.clone();
        let mut encoder = mock_adaptive(move |rx, ready, mode| {
            if count.fetch_add(1, Ordering::Relaxed) != 0 {
                return mock_success(rx, ready, mode);
            }
            ready.send(Ok(mock_info())).unwrap();
            let job = rx.recv().unwrap();
            job.response
                .send((job.nv12, Err(CaptureError::MemoryPressure)))
                .unwrap();
        });
        let mut raw = frame();
        assert!(matches!(
            encoder.encode(&raw, false),
            Err(CaptureError::MemoryPressure)
        ));
        encoder.trim_memory();
        let tiles = encoder.encode(&raw, false).unwrap();
        assert!(tiles.is_keyframe);
        assert_ne!(tiles.codec, VideoCodec::H264AnnexB);
        assert_eq!(starts.load(Ordering::Relaxed), 1);

        encoder.restart.as_mut().unwrap().0 = Instant::now();
        raw.sequence += 1;
        let resumed = encoder.encode(&raw, false).unwrap();
        assert_eq!(resumed.codec, VideoCodec::H264AnnexB);
        assert!(resumed.is_keyframe);
        encoder.trim_memory();
        raw.sequence += 1;
        assert!(encoder.encode(&raw, false).unwrap().is_keyframe);
        assert_eq!(starts.load(Ordering::Relaxed), 2);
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
            group: WorkerGroup::default(),
            info: mock_info(),
            fps: 30,
            profile: QualityProfile::Auto,
            previous: None,
            hardware: None,
            transform: None,
            nv12: Vec::new(),
            response_timeout: Duration::from_secs(5),
            time: Duration::ZERO,
            last: None,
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
                        transform: 1,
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
                        transform: 1,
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
                            // A periodic IDR can be emitted without a request.
                            idr: request.force || force.len() == 5,
                            hardware: true,
                            transform: 1,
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
        for seq in 1..=5 {
            let mut raw = source.capture_frame(0).unwrap().unwrap();
            raw.monitor_id = 8;
            let packets =
                encoder.encode_chunks_tagged(&raw, false, if seq == 2 { 32 } else { 80 }, true);
            if seq == 2 {
                assert!(packets.is_err());
                continue;
            }
            let batch = packets.unwrap();
            assert_eq!(batch.packets[0][7], 0x05);
            let mut output = None;
            for packet in batch.packets {
                output = assembler.push_wire_frame(&packet).unwrap();
            }
            let frame = output.unwrap();
            assert_eq!((frame.sequence, frame.monitor_id), (seq, 8));
            assert_eq!(frame.codec, VideoCodec::H264AnnexB);
            assert_eq!(frame.is_keyframe, seq != 4);
            assert_eq!(batch.h264_delta, !frame.is_keyframe);
            assert_eq!(frame.payload, [42; 128]);
        }
        drop(encoder);
        assert_eq!(worker.join().unwrap(), [true, false, true, false, false]);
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

    // Count sessions across both live tests, including when either runs alone.
    fn live_session() -> usize {
        static SESSIONS: AtomicUsize = AtomicUsize::new(0);
        SESSIONS.fetch_add(1, Ordering::Relaxed) + 1
    }

    #[test]
    #[ignore = "requires Windows Media Foundation and a working NV12/H.264 encoder"]
    fn live_pictures_of_a_busy_pc_stay_large_enough() {
        // New text in every picture, two pictures a second although 60 are asked for.
        let (width, height) = (1280u32, 720u32);
        let text = |n: u64| {
            let mut seed = n + 7;
            let mut bgra = vec![245u8; (width * height * 4) as usize];
            for pixel in bgra.as_chunks_mut::<4>().0 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                if seed.is_multiple_of(3) {
                    pixel.fill(30);
                }
            }
            RawFrame {
                sequence: n,
                width,
                height,
                stride: width * 4,
                bgra,
                dirty_rects: vec![crate::RectHint {
                    x: 0,
                    y: 0,
                    width,
                    height,
                }],
                ..frame()
            }
        };
        let last_sizes = |step: Duration| {
            let session = live_session();
            eprintln!("H.264 session={session} step={step:?} starting");
            let mut encoder = AdaptiveEncoder::new();
            encoder.set_profile(QualityProfile::Balanced, 60);
            let sizes = (1..=20).map(|n| {
                encoder.set_time(step * n as u32);
                let picture = encoder.encode(&text(n), false).unwrap_or_else(|e| {
                    panic!("session={session} step={step:?} frame={n} encode failed: {e}")
                });
                assert_eq!(
                    picture.codec,
                    VideoCodec::H264AnnexB,
                    "session={session} step={step:?} frame={n} fallback={:?}",
                    encoder.fallback_reason()
                );
                if n == 1 {
                    eprintln!(
                        "H.264 session={session} first picture hardware={:?}",
                        encoder
                            .video
                            .as_ref()
                            .and_then(MfH264Encoder::hardware_active)
                    );
                }
                picture.payload.len()
            });
            sizes.skip(16).sum::<usize>() / 4
        };
        let (on_time, busy) = (
            last_sizes(Duration::from_millis(16)),
            last_sizes(Duration::from_millis(500)),
        );
        println!("bytes per picture: 60 a second {on_time}, 2 a second {busy}");
        // Noise like this cannot get smaller than the first of them.
        assert!(busy > on_time * 3, "{on_time} {busy}");
    }

    #[test]
    #[ignore = "requires Windows Media Foundation and a working NV12/H.264 encoder"]
    fn live_mft_annex_b() {
        let session = live_session();
        eprintln!("H.264 session={session} Annex B starting");
        let mut encoder = MfH264Encoder::new()
            .unwrap_or_else(|e| panic!("session={session} startup failed: {e}"));
        let mut raw = frame();
        for seq in 1..=4 {
            raw.sequence = seq;
            if seq == 2 {
                encoder.set_profile(QualityProfile::LowBandwidth, 24);
            }
            raw.bgra[0] = seq as u8;
            let force = seq == 3;
            let packet = encoder
                .encode(&raw, force)
                .unwrap_or_else(|e| panic!("session={session} frame={seq} encode failed: {e}"));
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
        let mut check_keyframe = |raw: &RawFrame| {
            let seq = raw.sequence;
            let packet = encoder
                .encode(raw, false)
                .unwrap_or_else(|e| panic!("session={session} frame={seq} encode failed: {e}"));
            assert!(packet.is_keyframe, "session={session} frame={seq}");
        };
        check_keyframe(&raw);
        raw.sequence = 6;
        raw.width = 320;
        raw.height = 240;
        check_keyframe(&raw);
    }
}
