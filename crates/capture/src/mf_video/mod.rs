//! Shared GPU Zero-Copy H.264 / HEVC Media Foundation encoder, 4-tier downgrade
//! ladder, `(LUID, codec, width, height)` failure cooldown, and verified-vendor
//! HEVC advertisement policy.

pub mod bitstream;
pub(crate) mod media;
mod mft;

pub use bitstream::{HevcHeaders, OutputCodec};

use crate::{
    circuit_breaker::{AttemptGuard, CrashCircuitBreaker},
    gpu::{
        AdapterLuid, FrameExtent, GpuCapturedFrame, GpuDevice, GpuVendor, Nv12TextureLease,
        Nv12TexturePool, Nv12VideoProcessor, DEFAULT_NV12_POOL_SIZE,
    },
    memory::{self, Pressure},
    mf_h264::{encoder_memory_error, host_commit_limit, EncoderTrial, WorkerGroup},
    CaptureError, DirtyRectEncoder, MfH264Encoder, RawFrame, VideoEncoder,
};
use media::MfRuntime;
use mft::{GpuMftConfig, GpuMftTransform};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tailnet_desk_protocol::{EncodedFrame, QualityProfile};
use windows::Win32::{
    Graphics::Dxgi::Common::DXGI_MODE_ROTATION_IDENTITY,
    Media::MediaFoundation::IMFDXGIDeviceManager,
};

/// Encoded H.264 or HEVC Annex-B access unit returned by the GPU/CPU video path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedBitstream {
    pub codec: OutputCodec,
    pub is_keyframe: bool,
    pub payload: Vec<u8>,
    pub visible_width: u32,
    pub visible_height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    pub epoch: u64,
    pub hardware: bool,
}

/// Unified result emitted by the 4-tier video ladder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodedOutput {
    Bitstream(EncodedBitstream),
    Tiles(EncodedFrame),
}

/// 4-tier host video downgrade ladder (`PLAN_A_DETAILED_DESIGN.md` §4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EncoderTier {
    GpuHevc,
    GpuH264,
    CpuH264,
    DirtyRectZlib,
}

/// Vendor HEVC advertisement policy (`M0_VERIFICATION_REPORT.md` Gate G5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HevcVendorPolicy {
    /// Default safe policy: advertise HEVC only on hardware-verified vendors (AMD).
    /// NVIDIA and Intel remain non-advertised until explicit probe opt-in.
    #[default]
    VerifiedOnly,
    /// Explicit opt-in: allow any GPU vendor that passes runtime LUID + first-IDR verification.
    AllowProbedVendors,
    /// Force HEVC off regardless of vendor.
    Disabled,
}

impl HevcVendorPolicy {
    /// Whether GPU HEVC may be advertised/used on `vendor`.
    pub const fn allows_vendor(self, vendor: GpuVendor) -> bool {
        match self {
            Self::VerifiedOnly => vendor.is_hevc_verified_default(),
            Self::AllowProbedVendors => !matches!(vendor, GpuVendor::Other(0x1414)),
            Self::Disabled => false,
        }
    }

    /// Whether the GPU Zero-Copy H.264 tier may be used on `vendor`.
    ///
    /// Fail-closed: unverified vendors (NVIDIA / Intel / Other) drop to CPU
    /// H.264 / DirtyRect tiles under the default policy. `Disabled` only turns
    /// HEVC off and keeps the verified-vendor GPU H.264 rule.
    pub const fn allows_gpu_h264(self, vendor: GpuVendor) -> bool {
        match self {
            Self::VerifiedOnly | Self::Disabled => vendor.is_hevc_verified_default(),
            Self::AllowProbedVendors => !matches!(vendor, GpuVendor::Other(0x1414)),
        }
    }
}

/// Cooldown key scoped to `(adapter LUID, codec, width, height)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FailureKey {
    pub adapter_luid: AdapterLuid,
    pub codec: OutputCodec,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy)]
struct CooldownEntry {
    key: FailureKey,
    retry_after: Instant,
    delay: Duration,
}

/// Exponential failure cooldown (`5s -> 10s -> 20s -> 40s -> 60s`) per `(LUID, codec, w, h)`.
#[derive(Debug, Default)]
pub struct FailureCooldown {
    entries: VecDeque<CooldownEntry>,
}

const MAX_COOLDOWN_ENTRIES: usize = 32;
const INITIAL_COOLDOWN: Duration = Duration::from_secs(5);
const MAX_COOLDOWN: Duration = Duration::from_secs(60);

impl FailureCooldown {
    pub fn forget(&mut self, key: FailureKey) -> Option<Duration> {
        let idx = self.entries.iter().position(|e| e.key == key)?;
        Some(self.entries.remove(idx)?.delay)
    }

    pub fn remember(&mut self, key: FailureKey, now: Instant) -> Duration {
        let delay = self
            .forget(key)
            .map_or(INITIAL_COOLDOWN, |prev| (prev * 2).min(MAX_COOLDOWN));
        if self.entries.len() >= MAX_COOLDOWN_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(CooldownEntry {
            key,
            retry_after: now + delay,
            delay,
        });
        delay
    }

    pub fn is_cooling_down(&self, key: FailureKey, now: Instant) -> bool {
        self.entries
            .iter()
            .any(|e| e.key == key && now < e.retry_after)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Multi-monitor HEVC resource-exhaustion tracker (`PLAN_A_DETAILED_DESIGN.md` §4.2):
/// if 2+ distinct monitors fail HEVC due to resource exhaustion within 10 seconds,
/// downgrade the entire session to H.264 to prevent multi-monitor thrashing.
#[derive(Debug, Default)]
pub struct HevcSessionBudget {
    recent_monitor_failures: HashMap<u32, Instant>,
    session_hevc_downgraded: bool,
    /// What the last of these failures lacked.
    lacks: Option<&'static str>,
}

const MULTI_MONITOR_FAILURE_WINDOW: Duration = Duration::from_secs(10);

impl HevcSessionBudget {
    pub fn is_session_downgraded(&self) -> bool {
        self.session_hevc_downgraded
    }

    /// Records a resource-exhaustion HEVC failure for `monitor_id`.
    /// Returns `true` if the whole session should now downgrade to H.264.
    pub fn record_resource_exhaustion(&mut self, monitor_id: u32, now: Instant) -> bool {
        self.recent_monitor_failures
            .retain(|_, ts| now.saturating_duration_since(*ts) <= MULTI_MONITOR_FAILURE_WINDOW);
        self.recent_monitor_failures.insert(monitor_id, now);
        if self.recent_monitor_failures.len() >= 2 {
            self.session_hevc_downgraded = true;
        }
        self.session_hevc_downgraded
    }

    pub fn reset(&mut self) {
        self.recent_monitor_failures.clear();
        self.session_hevc_downgraded = false;
        self.lacks = None;
    }
}

/// Session-wide HEVC budget shared by every monitor's [`GpuLadderEncoder`] so
/// the "2 distinct monitors within 10 s" downgrade applies to the whole session.
pub type SharedHevcSessionBudget = Arc<Mutex<HevcSessionBudget>>;

const POOL_EXHAUSTED: &str = "NV12 texture pool exhausted";

/// Whether the GPU encoder ran out of memory or sessions, as opposed to a missing
/// capability or a lost device. The words of Windows depend on its language, the number
/// that every message ends with does not.
fn is_resource_exhaustion(err: &CaptureError) -> bool {
    missing_resource(err).is_some()
}

/// What it ran out of, in the word for the log. Only a lack of memory is called that.
fn missing_resource(err: &CaptureError) -> Option<&'static str> {
    use windows::Win32::Media::MediaFoundation::MF_E_HW_MFT_FAILED_START_STREAMING;
    if encoder_memory_error(err) {
        return Some("noEncoderMemory");
    }
    let (CaptureError::EncodeFailed(msg) | CaptureError::Backend(msg)) = err else {
        return None;
    };
    let busy = msg.contains(&MF_E_HW_MFT_FAILED_START_STREAMING.to_string());
    (busy || msg == POOL_EXHAUSTED).then_some("encoderBusy")
}

/// Bitstream continuity gate: a decoder can only switch encoder/codec (tier)
/// on a keyframe, and the first output after an epoch flush must be a keyframe.
#[derive(Debug, Default, Clone, Copy)]
struct OutputContinuity {
    last_tier: Option<EncoderTier>,
}

impl OutputContinuity {
    fn needs_keyframe(&self, tier: EncoderTier) -> bool {
        self.last_tier != Some(tier)
    }

    fn admit(&mut self, tier: EncoderTier, is_keyframe: bool) -> Result<(), CaptureError> {
        if self.needs_keyframe(tier) && !is_keyframe {
            return Err(CaptureError::EncodeFailed(format!(
                "refusing non-keyframe {tier:?} output after {:?}",
                self.last_tier
            )));
        }
        self.last_tier = Some(tier);
        Ok(())
    }

    fn reset(&mut self) {
        self.last_tier = None;
    }
}

/// Hardware GPU capability probe report produced by [`probe_gpu_capabilities`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuProbeReport {
    pub adapter_luid: AdapterLuid,
    pub vendor: GpuVendor,
    pub adapter_name: String,
    pub gpu_h264_verified: bool,
    pub gpu_hevc_verified: bool,
    /// A successful adapter-specific enumeration found no HEVC encoder.
    /// Startup, device, activation and encode errors remain inconclusive.
    #[serde(default)]
    pub no_hevc_encoder: bool,
    pub advertise_hevc: bool,
    pub first_h264_idr_bytes: Option<usize>,
    pub first_hevc_idr_bytes: Option<usize>,
    pub reason: Option<String>,
}

impl GpuMftConfig {
    fn new(codec: OutputCodec, extent: FrameExtent, fps: u32, bitrate: u32) -> Self {
        Self {
            codec,
            visible_width: extent.visible_width,
            visible_height: extent.visible_height,
            coded_width: extent.coded_width,
            coded_height: extent.coded_height,
            fps: fps.max(1),
            bitrate,
        }
    }
}

/// Reusable GPU Zero-Copy MFT session bound to a single [`GpuDevice`].
///
/// Always uses a fresh `MFTEnum2` call when activating each transform (preventing
/// COM singleton aliasing), shares the single `IMFDXGIDeviceManager` owned by
/// `gpu_device` (never calling competing `ResetDevice`s on the same D3D11 device),
/// and tracks epoch flushes cleanly.
///
/// Field drop order is critical: `active` (MFT + async event thread) MUST drop
/// before `device_manager` and `_gpu_device`, which MUST drop before `mf`
/// (`MFShutdown` / `FreeLibrary`).
pub struct GpuMftSession {
    active: Option<GpuMftTransform>,
    device_manager: IMFDXGIDeviceManager,
    _gpu_device: GpuDevice,
    adapter_luid: AdapterLuid,
    epoch: u64,
    mf: MfRuntime,
}

// SAFETY: `IMFDXGIDeviceManager` and the MTA-activated `GpuMftTransform`
// (`IMFTransform` / `ICodecAPI` / `IMFActivate`) are free-threaded / MTA-agile
// COM objects (not bound to an STA thread). `MfRuntime` keeps the process MTA
// alive via `CoIncrementMTAUsage` (a process-wide cookie, not thread-bound
// `CoInitializeEx`), and the bound D3D11 device has `SetMultithreadProtected(TRUE)`
// (enforced in `GpuMftSession::new`). `GpuMftSession` is not `Sync`: all calls
// go through `&mut self`, so only one thread uses the transform at a time.
unsafe impl Send for GpuMftSession {}

impl GpuMftSession {
    pub fn new(gpu_device: &GpuDevice) -> Result<Self, CaptureError> {
        if !gpu_device.video_supported() {
            return Err(CaptureError::UnsupportedDxgi(
                "D3D11 device lacks D3D11_CREATE_DEVICE_VIDEO_SUPPORT".into(),
            ));
        }
        if !gpu_device.multithread_protected() {
            return Err(CaptureError::Backend(
                "D3D11 device lacks multithread protection".into(),
            ));
        }
        let mf = MfRuntime::start()?;
        let device_manager = gpu_device.dxgi_device_manager()?;
        Ok(Self {
            mf,
            device_manager,
            _gpu_device: gpu_device.clone(),
            adapter_luid: gpu_device.adapter_luid(),
            active: None,
            epoch: 0,
        })
    }

    pub fn adapter_luid(&self) -> AdapterLuid {
        self.adapter_luid
    }

    pub fn active_codec(&self) -> Option<OutputCodec> {
        self.active.as_ref().map(|t| t.config.codec)
    }

    pub fn active_encoder_name(&self) -> Option<&str> {
        self.active.as_ref().map(|t| t.friendly_name.as_str())
    }

    pub fn active_peak_vbr(&self) -> Option<bool> {
        self.active.as_ref().map(GpuMftTransform::is_peak_vbr)
    }

    /// Flushes the active MFT and drains pending async events for a new epoch.
    pub fn flush_for_epoch(&mut self, new_epoch: u64) -> Result<(), CaptureError> {
        self.epoch = new_epoch;
        if let Some(transform) = &mut self.active {
            transform.flush_for_epoch(new_epoch)?;
        }
        Ok(())
    }

    /// Tells whether only a new transform can use this bitrate. The caller guards its start
    /// like every other start, and calls `restart_for_rate` then.
    fn update_rates(&mut self, requested: &GpuMftConfig) -> Result<bool, CaptureError> {
        let Some(transform) = &mut self.active else {
            return Ok(false);
        };
        if !transform.config.same_geometry(requested) {
            return Ok(false);
        }
        transform.update_rates(requested.fps, requested.bitrate)?;
        Ok(transform.needs_restart())
    }

    /// Drops the transform, or keeps it for a while if the start of another one is refused.
    fn restart_for_rate(&mut self, allowed: bool) {
        if allowed {
            tracing::info!("GPU encoder restarts for a bitrate that it refused");
            self.active = None;
        } else if let Some(transform) = &mut self.active {
            transform.postpone_restart();
        }
    }

    /// Drops the active transform so the next frame activates a fresh MFT.
    pub fn reset_transform(&mut self) {
        self.active = None;
    }

    /// Encodes one GPU NV12 texture lease with the requested codec (H.264 or HEVC).
    #[allow(clippy::too_many_arguments)]
    pub fn encode_nv12(
        &mut self,
        codec: OutputCodec,
        extent: FrameExtent,
        fps: u32,
        bitrate: u32,
        lease: &Nv12TextureLease,
        epoch: u64,
        force_idr: bool,
    ) -> Result<EncodedBitstream, CaptureError> {
        let cfg = GpuMftConfig::new(codec, extent, fps, bitrate);
        self.encode_at(cfg, lease, epoch, force_idr, None)
    }

    fn encode_at(
        &mut self,
        cfg: GpuMftConfig,
        lease: &Nv12TextureLease,
        epoch: u64,
        force_idr: bool,
        time: Option<Duration>,
    ) -> Result<EncodedBitstream, CaptureError> {
        if epoch < self.epoch {
            return Err(CaptureError::StaleEpoch {
                frame_epoch: epoch,
                current_epoch: self.epoch,
            });
        }
        if lease.epoch() != epoch {
            return Err(CaptureError::StaleEpoch {
                frame_epoch: lease.epoch(),
                current_epoch: epoch,
            });
        }
        let codec = cfg.codec;

        let reuse = self
            .active
            .as_ref()
            .is_some_and(|t| t.config.same_geometry(&cfg));

        if reuse {
            let transform = self.active.as_mut().expect("active transform");
            let encoded = transform
                .update_rates(cfg.fps, cfg.bitrate)
                .and_then(|()| transform.encode_nv12(&self.mf, lease, epoch, force_idr, time));
            match encoded {
                Ok((payload, is_keyframe)) => {
                    self.epoch = epoch;
                    return Ok(EncodedBitstream {
                        codec,
                        is_keyframe,
                        payload,
                        visible_width: cfg.visible_width,
                        visible_height: cfg.visible_height,
                        coded_width: cfg.coded_width,
                        coded_height: cfg.coded_height,
                        epoch,
                        hardware: true,
                    });
                }
                Err(err @ CaptureError::StaleEpoch { .. }) => {
                    return Err(err);
                }
                Err(err) => {
                    // Discard unhealthy transform before propagating error to ladder/cooldown.
                    self.active = None;
                    return Err(err);
                }
            }
        }

        // Fresh MFTEnum2 per session/reconfiguration (prevents COM singleton aliasing).
        self.active = None;
        let t_enum = Instant::now();
        let candidates = self
            .mf
            .enumerate_hardware_encoders(codec, self.adapter_luid)?;
        tracing::debug!(
            codec = codec.as_str(),
            count = candidates.len(),
            enum_ms = t_enum.elapsed().as_millis(),
            "Enumerated GPU MFT candidates"
        );
        if candidates.is_empty() {
            return Err(CaptureError::NoHardwareEncoder {
                codec,
                adapter_luid: self.adapter_luid,
            });
        }

        let mut last_err = None;
        for candidate in &candidates {
            match GpuMftTransform::activate(&self.mf, candidate, &self.device_manager, cfg, epoch) {
                Ok(mut transform) => {
                    // Verify first real IDR output on the selected device before committing.
                    match transform.encode_nv12(&self.mf, lease, epoch, true, time) {
                        Ok((payload, is_keyframe)) if is_keyframe => {
                            self.epoch = epoch;
                            self.active = Some(transform);
                            return Ok(EncodedBitstream {
                                codec,
                                is_keyframe: true,
                                payload,
                                visible_width: cfg.visible_width,
                                visible_height: cfg.visible_height,
                                coded_width: cfg.coded_width,
                                coded_height: cfg.coded_height,
                                epoch,
                                hardware: true,
                            });
                        }
                        Ok(_) => {
                            last_err = Some(CaptureError::EncodeFailed(
                                "GPU MFT failed first-IDR verification".into(),
                            ));
                        }
                        Err(err) => {
                            tracing::debug!(
                                %err,
                                name = %candidate.friendly_name,
                                codec = codec.as_str(),
                                "GPU MFT first-IDR verification failed"
                            );
                            last_err = Some(err);
                        }
                    }
                }
                Err(err) => {
                    tracing::debug!(
                        %err,
                        name = %candidate.friendly_name,
                        codec = codec.as_str(),
                        "GPU MFT candidate rejected"
                    );
                    last_err = Some(err);
                }
            }
            if last_err.as_ref().is_some_and(encoder_memory_error) {
                break;
            }
        }

        Err(last_err.unwrap_or_else(|| {
            CaptureError::EncodeFailed(format!(
                "All hardware {} MFT candidates failed",
                codec.as_str()
            ))
        }))
    }
}

/// Computes target bitrate for a given codec, coded resolution, FPS, and quality profile.
/// HEVC achieves equivalent visual quality at ~70% of H.264 bitrate.
pub fn target_bitrate(
    codec: OutputCodec,
    coded_width: u32,
    coded_height: u32,
    fps: u32,
    profile: QualityProfile,
) -> u32 {
    let base_divisor: u64 = match profile {
        QualityProfile::LowBandwidth => 24,
        _ => 10,
    };
    let h264_bps = (u64::from(coded_width) * u64::from(coded_height) * u64::from(fps.max(1))
        / base_divisor)
        .clamp(300_000, 50_000_000);
    let bps = match codec {
        OutputCodec::H264 => h264_bps,
        OutputCodec::Hevc => (h264_bps * 7 / 10).clamp(250_000, 35_000_000),
    };
    bps as u32
}

fn probe_interrupted(err: &CaptureError) -> bool {
    matches!(
        err,
        CaptureError::AccessLost
            | CaptureError::DesktopSwitchAccessLost
            | CaptureError::DisplayModeChanged
            | CaptureError::NoActiveOutputs
            | CaptureError::StaleEpoch { .. }
    )
}

// A missing codec or interrupted desktop is not a driver crash. The in-flight
// marker is still armed throughout every MFT call and survives a fatal crash.
fn finish_probe_error(guard: AttemptGuard, err: &CaptureError) {
    if probe_interrupted(err)
        || matches!(err, CaptureError::NoHardwareEncoder { .. })
        || is_resource_exhaustion(err)
    {
        guard.disarm();
    } else {
        guard.mark_failed(err.to_string());
    }
}

/// Settles one codec of the capability probe. No picture depends on a probe and
/// its caller retries with backoff, so an error the driver *returns* is not
/// charged: two codecs failing once would otherwise trip the breaker and lock
/// every new session out of HEVC. A crash is still counted, because the
/// in-flight marker stays on disk until this point. A success clears nothing
/// either: an encoder can pass at 720p and still crash at the real size.
fn settle_probe_attempt(
    guard: AttemptGuard,
    result: Result<EncodedBitstream, CaptureError>,
) -> Result<usize, CaptureError> {
    guard.disarm();
    match result {
        Ok(bs) if bs.is_keyframe && !bs.payload.is_empty() => Ok(bs.payload.len()),
        Ok(_) => Err(CaptureError::EncodeFailed(
            "GPU probe did not produce an IDR".into(),
        )),
        Err(err) => Err(err),
    }
}

// Match GpuMftSession's transform reuse test. The guard ends at the first
// verified IDR, including on resolution/codec switches. A running transform
// never arms the disk marker, even for a periodic or requested keyframe.
// `replace` asks for a new transform in place of a running one, which goes on when the
// attempt is refused. `encode` learns whether it starts a transform.
fn guarded_gpu_encode(
    breaker: &CrashCircuitBreaker,
    adapter_luid: u64,
    active: Option<GpuMftConfig>,
    requested: GpuMftConfig,
    replace: bool,
    encode: impl FnOnce(bool) -> Result<EncodedBitstream, CaptureError>,
) -> Result<EncodedBitstream, CaptureError> {
    let running = active.is_some_and(|cfg| cfg.same_geometry(&requested));
    if running && !replace {
        return encode(false);
    }
    let Some(guard) = breaker.begin_gpu_attempt(requested.codec.as_str(), adapter_luid) else {
        if running {
            return encode(false);
        }
        return Err(CaptureError::EncodeFailed(
            "GPU circuit breaker refused the attempt".into(),
        ));
    };
    match encode(true) {
        Ok(bs) if bs.is_keyframe && !bs.payload.is_empty() => {
            guard.mark_healthy();
            Ok(bs)
        }
        Ok(_) => {
            let msg = "GPU encoder did not produce a first IDR";
            guard.mark_failed(msg);
            Err(CaptureError::EncodeFailed(msg.into()))
        }
        Err(err) => {
            finish_probe_error(guard, &err);
            Err(err)
        }
    }
}

/// Runs a real end-to-end GPU Zero-Copy capability probe on `gpu_device`:
/// `BGRA -> ID3D11VideoProcessorBlt(NV12) -> IMFDXGIDeviceManager -> MFT first IDR`.
///
/// Honors `policy` (default AMD-only HEVC advertisement) and `breaker` (disables
/// GPU probing when tripped by prior crashes).
pub fn probe_gpu_capabilities(
    gpu_device: &GpuDevice,
    policy: HevcVendorPolicy,
    breaker: &CrashCircuitBreaker,
) -> GpuProbeReport {
    let vendor = gpu_device.vendor();
    let adapter_luid = gpu_device.adapter_luid();
    let adapter_name = gpu_device.adapter_name().to_string();

    let mut report = GpuProbeReport {
        adapter_luid,
        vendor,
        adapter_name,
        gpu_h264_verified: false,
        gpu_hevc_verified: false,
        no_hevc_encoder: false,
        advertise_hevc: false,
        first_h264_idr_bytes: None,
        first_hevc_idr_bytes: None,
        reason: None,
    };

    if !breaker.allow_gpu() {
        report.reason = Some(
            breaker
                .status()
                .trip_reason
                .unwrap_or_else(|| "GPU circuit breaker tripped".into()),
        );
        return report;
    }

    // Fail-closed vendor gate: never touch GPU MFTs of unverified vendors by default.
    if !policy.allows_gpu_h264(vendor) {
        report.reason = Some(format!(
            "GPU encoding not enabled by default for unverified vendor {vendor:?}"
        ));
        return report;
    }

    let (probe_w, probe_h) = (1280u32, 720u32);
    let bgra = match gpu_device.create_owned_bgra_texture(probe_w, probe_h) {
        Ok(tex) => tex,
        Err(err) => {
            report.reason = Some(err.to_string());
            return report;
        }
    };
    let mut processor = match Nv12VideoProcessor::for_gpu_device(gpu_device) {
        Ok(vp) => vp,
        Err(err) => {
            report.reason = Some(err.to_string());
            return report;
        }
    };
    let mut pool = Nv12TexturePool::new(DEFAULT_NV12_POOL_SIZE);
    if let Err(err) = pool.ensure_size(gpu_device.device(), probe_w, probe_h) {
        report.reason = Some(err.to_string());
        return report;
    }
    let Some(lease) = pool.acquire(1) else {
        report.reason = Some("NV12 pool exhausted during probe".into());
        return report;
    };
    let extent = match processor.convert_bgra_to_nv12(
        &bgra,
        probe_w,
        probe_h,
        DXGI_MODE_ROTATION_IDENTITY,
        &lease,
    ) {
        Ok(ext) => ext,
        Err(err) => {
            report.reason = Some(err.to_string());
            return report;
        }
    };

    // MF startup and the DXGI manager are common to both codecs. A failed
    // setup ends this probe and drops the guard cleanly, without charging
    // the breaker twice for one unavailable device.
    let probe_codec = |report: &mut GpuProbeReport, codec, bitrate| {
        let mut session = GpuMftSession::new(gpu_device)
            .inspect_err(|err| report.reason = Some(err.to_string()))
            .ok()?;
        let result = session.encode_nv12(codec, extent, 60, bitrate, &lease, 1, true);
        // MF can surface an opaque encoder failure for a DXGI reset. Stop
        // before either codec can charge a lost device to the crash breaker.
        gpu_device
            .check_device_removed()
            .inspect_err(|err| report.reason = Some(err.to_string()))
            .ok()?;
        Some(result)
    };

    // Probe GPU H.264 with a fresh session.
    if let Some(guard) = breaker.begin_gpu_attempt("h264", adapter_luid.as_u64()) {
        let Some(result) = probe_codec(&mut report, OutputCodec::H264, 4_000_000) else {
            return report;
        };
        match settle_probe_attempt(guard, result) {
            Ok(idr_bytes) => {
                report.gpu_h264_verified = true;
                report.first_h264_idr_bytes = Some(idr_bytes);
            }
            Err(err) => {
                report.reason = Some(err.to_string());
                if probe_interrupted(&err) || encoder_memory_error(&err) {
                    return report;
                }
            }
        }
    }

    // Probe GPU HEVC only if policy and breaker allow it.
    if policy == HevcVendorPolicy::Disabled {
        if report.reason.is_none() {
            report.reason = Some("HEVC disabled by policy".into());
        }
        return report;
    }
    if !policy.allows_vendor(vendor) {
        if report.reason.is_none() {
            report.reason = Some(format!(
                "HEVC not advertised by default for unverified vendor {vendor:?}"
            ));
        }
        return report;
    }
    if !breaker.allow_hevc() {
        report.reason = Some("HEVC disabled by circuit breaker".into());
        return report;
    }

    if let Some(guard) = breaker.begin_gpu_attempt("hevc", adapter_luid.as_u64()) {
        let Some(result) = probe_codec(&mut report, OutputCodec::Hevc, 4_000_000) else {
            return report;
        };
        match settle_probe_attempt(guard, result) {
            Ok(idr_bytes) => {
                report.gpu_hevc_verified = true;
                report.advertise_hevc = true;
                report.first_hevc_idr_bytes = Some(idr_bytes);
            }
            Err(err) => {
                report.no_hevc_encoder = matches!(err, CaptureError::NoHardwareEncoder { .. });
                if report.reason.is_none() {
                    report.reason = Some(err.to_string());
                }
            }
        }
    }

    report
}

/// Complete 4-tier host video encoder ladder:
/// `GPU HEVC -> GPU H.264 -> CPU H.264 (MfH264Encoder) -> DirtyRect Zlib`.
///
/// Fail-closed defaults:
/// - viewer HEVC is OFF until [`Self::set_viewer_codecs`] enables it for a
///   session that actually negotiated `videoHevc`;
/// - GPU tiers only run on verified vendors ([`HevcVendorPolicy::allows_gpu_h264`]).
///
/// Bitstream invariants:
/// - every encoder/codec (tier) switch, and the first output after
///   [`Self::flush_epoch`], is a keyframe (enforced by an output gate, not
///   just requested);
/// - frames and outputs tagged with an older media epoch are discarded
///   ([`CaptureError::StaleEpoch`]).
///
/// The encoder is `Send` so it can move between threads (e.g. tokio
/// `spawn_blocking`); it is not `Sync` and must be driven by one thread at a time.
///
/// Field drop order ensures `gpu_session`, `processor`, and `nv12_pool` release
/// all COM references before `gpu_device` drops.
pub struct GpuLadderEncoder {
    gpu_session: Option<GpuMftSession>,
    processor: Option<Nv12VideoProcessor>,
    nv12_pool: Nv12TexturePool,
    gpu_device: Option<GpuDevice>,
    cpu_since: Option<Instant>,
    cpu_h264: Option<MfH264Encoder>,
    /// Untagged streams keep the fixed sample cadence.
    time: crate::picture_clock::PictureTime,
    cpu_workers: WorkerGroup,
    /// Failures of `cpu_h264`, which does not belong to an adapter.
    cpu_cooldown: FailureCooldown,
    /// `cpu_h264` failed and has not worked since: its replacement is tried out first.
    cpu_suspect: bool,
    cpu_trial: Option<EncoderTrial>,
    tiles: DirtyRectEncoder,
    cooldown: FailureCooldown,
    /// The number of the last error of the HEVC encoder.
    hevc_error: Option<String>,
    circuit_breaker: CrashCircuitBreaker,
    hevc_policy: HevcVendorPolicy,
    session_budget: SharedHevcSessionBudget,
    viewer_hevc_allowed: bool,
    viewer_h264_allowed: bool,
    profile: QualityProfile,
    target_fps: u8,
    epoch: u64,
    active_tier: EncoderTier,
    force_next_idr: bool,
    continuity: OutputContinuity,
}

impl GpuLadderEncoder {
    pub fn new(
        gpu_device: Option<GpuDevice>,
        hevc_policy: HevcVendorPolicy,
        circuit_breaker: CrashCircuitBreaker,
    ) -> Self {
        Self {
            gpu_device,
            processor: None,
            nv12_pool: Nv12TexturePool::new(DEFAULT_NV12_POOL_SIZE),
            gpu_session: None,
            cpu_since: None,
            cpu_h264: None,
            time: Default::default(),
            cpu_workers: WorkerGroup::default(),
            cpu_cooldown: FailureCooldown::default(),
            cpu_suspect: false,
            cpu_trial: None,
            tiles: DirtyRectEncoder::for_stream(64, true),
            cooldown: FailureCooldown::default(),
            hevc_error: None,
            circuit_breaker,
            hevc_policy,
            session_budget: SharedHevcSessionBudget::default(),
            // Fail-closed: HEVC requires explicit opt-in after negotiation.
            viewer_hevc_allowed: false,
            viewer_h264_allowed: true,
            profile: QualityProfile::Auto,
            target_fps: 60,
            epoch: 0,
            active_tier: EncoderTier::DirtyRectZlib,
            force_next_idr: true,
            continuity: OutputContinuity::default(),
        }
    }

    pub fn active_tier(&self) -> EncoderTier {
        self.active_tier
    }

    /// Current media epoch (see [`Self::flush_epoch`]).
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Whether the negotiated viewer session currently accepts HEVC / H.264.
    pub fn viewer_codecs(&self) -> (bool, bool) {
        (self.viewer_hevc_allowed, self.viewer_h264_allowed)
    }

    pub fn set_profile(&mut self, profile: QualityProfile, target_fps: u8) {
        let clamped_fps = target_fps.clamp(1, 60);
        if self.profile != profile {
            self.force_next_idr = true;
        }
        self.profile = profile;
        self.target_fps = clamped_fps;
        self.tiles.set_profile(profile, clamped_fps);
        if let Some(cpu) = &mut self.cpu_h264 {
            cpu.set_profile(profile, clamped_fps);
        }
    }

    /// Picture clock reading shared by the GPU and CPU paths.
    pub fn set_time(&mut self, time: Duration) {
        self.time.set(time);
    }

    /// Both the reading and the interval since idle must use the same picture clock.
    pub fn advance_time(&mut self, reading: Duration, since_idle: Option<Duration>) {
        self.time.advance(reading, since_idle);
    }

    /// Configures whether the negotiated viewer session accepts HEVC / H.264.
    /// Any change forces an IDR; a resulting codec switch is keyframe-gated.
    pub fn set_viewer_codecs(&mut self, hevc: bool, h264: bool) {
        if self.viewer_hevc_allowed != hevc || self.viewer_h264_allowed != h264 {
            self.force_next_idr = true;
        }
        self.viewer_hevc_allowed = hevc;
        self.viewer_h264_allowed = h264;
    }

    /// Handles viewer-side `VideoCodecFeedback`: locks out the failing wire codec
    /// for the rest of the session (prevents flapping) and forces an IDR on the
    /// next lower codec.
    pub fn report_viewer_codec_failure(&mut self, codec: OutputCodec) {
        match codec {
            OutputCodec::Hevc => {
                self.viewer_hevc_allowed = false;
                if self
                    .gpu_session
                    .as_ref()
                    .and_then(GpuMftSession::active_codec)
                    == Some(OutputCodec::Hevc)
                {
                    if let Some(s) = &mut self.gpu_session {
                        s.reset_transform();
                    }
                }
            }
            OutputCodec::H264 => {
                self.viewer_h264_allowed = false;
                self.retire_gpu_encoder();
                self.cpu_h264 = None;
                self.cpu_trial = None;
            }
        }
        self.force_next_idr = true;
    }

    /// Locks this ladder's (possibly shared) [`HevcSessionBudget`].
    pub fn session_budget_mut(&mut self) -> MutexGuard<'_, HevcSessionBudget> {
        self.session_budget
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Returns the shared budget handle (clone it into other monitors' ladders).
    pub fn shared_session_budget(&self) -> SharedHevcSessionBudget {
        Arc::clone(&self.session_budget)
    }

    /// Replaces the budget with a session-wide shared one so resource exhaustion
    /// on 2+ monitors within 10 s downgrades every monitor to H.264.
    pub fn set_shared_session_budget(&mut self, budget: SharedHevcSessionBudget) {
        self.session_budget = budget;
        self.force_next_idr = true;
    }

    fn budget_downgraded(&self) -> bool {
        self.session_budget
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_session_downgraded()
    }

    /// Starts media epoch `new_epoch` (privacy pause / desktop switch / lock):
    /// flushes the GPU MFT (dropping the session if the flush fails), drops the
    /// NV12 pool generation and the VideoProcessor (recreated on demand),
    /// recreates the CPU H.264 encoder, discards the tile baseline, and forces
    /// the next output to be a keyframe tagged with `new_epoch`.
    pub fn flush_epoch(&mut self, new_epoch: u64) {
        self.epoch = new_epoch;
        self.force_next_idr = true;
        self.continuity.reset();
        if let Some(session) = &mut self.gpu_session {
            if let Err(err) = session.flush_for_epoch(new_epoch) {
                tracing::debug!(%err, "GPU MFT epoch flush failed; resetting session");
                self.gpu_session = None;
            }
        }
        self.release_conversion_surfaces();
        // The CPU MFT may buffer previous-epoch pictures internally.
        self.cpu_h264 = None;
        self.cpu_cooldown.clear();
        self.tiles.discard_baseline();
    }

    /// Release idle encoders and full-frame caches without losing failure cooldowns.
    /// Keep a working zero-copy stream; reading it back would require more host RAM.
    pub fn trim_memory(&mut self) {
        self.cpu_trial = None;
        if self.active_tier == EncoderTier::CpuH264 {
            if let Some(cpu) = &mut self.cpu_h264 {
                cpu.discard_scratch();
            }
        } else {
            self.cpu_h264 = None;
        }
        if !matches!(
            self.active_tier,
            EncoderTier::GpuHevc | EncoderTier::GpuH264
        ) {
            self.retire_gpu_encoder();
        }
        self.tiles.discard_baseline();
        self.force_next_idr = true;
        self.continuity.reset();
    }

    // CPU capture can take over without a new device or media epoch. Drop the
    // views before their pool; any in-flight samples retain their own textures.
    fn release_conversion_surfaces(&mut self) {
        self.processor = None;
        self.nv12_pool.reset();
    }

    fn retire_gpu_encoder(&mut self) {
        // Normal session teardown flushes the MFT and shuts down its event
        // reader. Do not reset the continuity of an already-running CPU stream.
        self.gpu_session = None;
        self.release_conversion_surfaces();
        self.cpu_since = None;
        self.force_next_idr |= matches!(
            self.active_tier,
            EncoderTier::GpuHevc | EncoderTier::GpuH264
        );
    }

    fn prepare_cpu_fallback(&mut self, now: Instant) {
        if self.gpu_session.is_none() && self.processor.is_none() {
            return;
        }
        if self.gpu_session.is_none()
            || !self.circuit_breaker.allow_gpu()
            || crate::memory::pressure().is_low()
            || self
                .gpu_device
                .as_ref()
                .is_some_and(GpuDevice::capture_memory_pressure)
            || crate::gpu::sustained_cpu_use(&mut self.cpu_since, now)
        {
            self.retire_gpu_encoder();
        }
    }

    fn record_gpu_failure(
        &mut self,
        key: FailureKey,
        monitor: u32,
        err: &CaptureError,
        now: Instant,
        pressure: Pressure,
    ) -> Result<(), CaptureError> {
        let commit_limit = host_commit_limit(err);
        let host_oom = matches!(err, CaptureError::MemoryPressure) || commit_limit;
        let memory_error = encoder_memory_error(err);
        self.cooldown.remember(key, now);
        // Before the NV12 pool exists both codecs would issue exactly the same
        // allocation. Once it exists, a hardware MFT failure may be codec-specific.
        if host_oom || (self.nv12_pool.dimensions().is_none() && memory_error) {
            let other = FailureKey {
                codec: match key.codec {
                    OutputCodec::Hevc => OutputCodec::H264,
                    OutputCodec::H264 => OutputCodec::Hevc,
                },
                ..key
            };
            if !self.cooldown.is_cooling_down(other, now) {
                self.cooldown.remember(other, now);
            }
        }
        if host_oom {
            if commit_limit {
                memory::allocation_failed();
            }
            self.retire_gpu_encoder();
            self.trim_memory();
            return Err(CaptureError::MemoryPressure);
        }

        self.note_failure(key.codec, err);
        // Don't lock the whole session out of HEVC on an ambiguous allocation
        // failure while Windows is short of RAM. Keep the per-size retry delay.
        if key.codec == OutputCodec::Hevc
            && !(memory_error && pressure.is_low())
            && is_resource_exhaustion(err)
            && self
                .session_budget_mut()
                .record_resource_exhaustion(monitor, now)
        {
            tracing::warn!(
                monitor,
                "HEVC resource exhaustion on 2+ monitors; session downgraded to H.264"
            );
        }
        self.gpu_session = None;
        self.force_next_idr = true;
        Ok(())
    }

    /// The GPU encoder for H.264 comes after the one for HEVC and says nothing about it.
    fn note_failure(&mut self, codec: OutputCodec, err: &CaptureError) {
        if codec == OutputCodec::Hevc {
            self.hevc_error = err.code();
            if let Some(lacks) = missing_resource(err) {
                self.session_budget_mut().lacks = Some(lacks);
            }
        }
    }

    /// What the encoders of this session ran out of, if it was changed to H.264 for that.
    fn exhausted(&self) -> Option<&'static str> {
        let budget = self.session_budget.lock();
        let budget = budget.unwrap_or_else(|e| e.into_inner());
        let down = budget.is_session_downgraded();
        down.then(|| budget.lacks.unwrap_or("encoderBusy"))
    }

    /// Why the last GPU frame was not sent as HEVC, and the number of the error.
    pub fn below_hevc(&self) -> Option<(&'static str, Option<String>)> {
        let vendor = self.gpu_device.as_ref()?.vendor();
        let reason = if self.active_tier == EncoderTier::GpuHevc {
            return None;
        } else if self.profile == QualityProfile::SharpText {
            "sharpText"
        } else if !self.circuit_breaker.allow_gpu() {
            "gpuLocked"
        } else if !self.viewer_hevc_allowed {
            "sessionH264"
        } else if !self.hevc_policy.allows_vendor(vendor) {
            "vendorNotAllowed"
        } else if !self.circuit_breaker.allow_hevc() {
            "hevcLocked"
        } else if let Some(lacks) = self.exhausted() {
            lacks
        } else {
            return Some(("encoderFailed", self.hevc_error.clone()));
        };
        Some((reason, None))
    }

    fn hevc_tier_allowed(&self, vendor: GpuVendor) -> bool {
        self.viewer_hevc_allowed
            && self.hevc_policy.allows_vendor(vendor)
            && self.circuit_breaker.allow_hevc()
            && !self.budget_downgraded()
    }

    fn gpu_h264_tier_allowed(&self, vendor: GpuVendor) -> bool {
        self.viewer_h264_allowed && self.hevc_policy.allows_gpu_h264(vendor)
    }

    /// Returns the preferred next tier given current policy, breaker, viewer support,
    /// quality profile, session budget, and cooldown state.
    pub fn select_preferred_tier(
        &self,
        adapter_luid: AdapterLuid,
        vendor: GpuVendor,
        width: u32,
        height: u32,
        now: Instant,
    ) -> EncoderTier {
        if self.profile == QualityProfile::SharpText {
            return EncoderTier::DirtyRectZlib;
        }
        let has_gpu = self
            .gpu_device
            .as_ref()
            .is_some_and(|d| d.video_supported());
        if has_gpu && self.circuit_breaker.allow_gpu() {
            let cooling = |codec| {
                self.cooldown.is_cooling_down(
                    FailureKey {
                        adapter_luid,
                        codec,
                        width,
                        height,
                    },
                    now,
                )
            };
            if self.hevc_tier_allowed(vendor) && !cooling(OutputCodec::Hevc) {
                return EncoderTier::GpuHevc;
            }
            if self.gpu_h264_tier_allowed(vendor) && !cooling(OutputCodec::H264) {
                return EncoderTier::GpuH264;
            }
        }
        if self.viewer_h264_allowed {
            EncoderTier::CpuH264
        } else {
            EncoderTier::DirtyRectZlib
        }
    }

    /// Older-epoch frames are rejected; a newer epoch implicitly flushes.
    fn admit_frame_epoch(&mut self, frame_epoch: u64) -> Result<(), CaptureError> {
        match frame_epoch.cmp(&self.epoch) {
            std::cmp::Ordering::Less => Err(CaptureError::StaleEpoch {
                frame_epoch,
                current_epoch: self.epoch,
            }),
            std::cmp::Ordering::Greater => {
                self.flush_epoch(frame_epoch);
                Ok(())
            }
            std::cmp::Ordering::Equal => Ok(()),
        }
    }

    fn admit_bitstream(
        &mut self,
        tier: EncoderTier,
        bs: EncodedBitstream,
    ) -> Result<EncodedBitstream, CaptureError> {
        if bs.epoch != self.epoch {
            return Err(CaptureError::StaleEpoch {
                frame_epoch: bs.epoch,
                current_epoch: self.epoch,
            });
        }
        self.continuity.admit(tier, bs.is_keyframe)?;
        Ok(bs)
    }

    fn needs_keyframe(&self, force: bool, tier: EncoderTier) -> bool {
        force || self.active_tier != tier || self.continuity.needs_keyframe(tier)
    }

    fn activate_tier(&mut self, tier: EncoderTier) {
        if tier != EncoderTier::CpuH264
            && (self.cpu_h264.is_some() || self.cpu_trial.is_some())
            && crate::memory::pressure().is_low()
        {
            self.cpu_h264 = None;
            self.cpu_trial = None;
        }
        // A retained transform must not charge pictures sent by another tier.
        let previous = std::mem::replace(&mut self.active_tier, tier);
        if previous == tier {
            return;
        }
        if previous == EncoderTier::CpuH264 {
            if let Some(cpu) = &mut self.cpu_h264 {
                cpu.reset_elapsed();
            }
        }
        if matches!(tier, EncoderTier::CpuH264 | EncoderTier::DirtyRectZlib) {
            if let Some(active) = self.gpu_session.as_mut().and_then(|s| s.active.as_mut()) {
                active.reset_elapsed();
            }
        }
    }

    /// Encodes a GPU-captured frame through the 4-tier ladder.
    /// `fallback_raw` is invoked lazily ONLY when falling back to CPU H.264 or DirtyRect Zlib
    /// (e.g. `|| gpu_device.readback_bgra(&frame)`).
    ///
    /// Returns [`CaptureError::StaleEpoch`] for frames captured before the
    /// current epoch; callers must drop them.
    pub fn encode_gpu_frame(
        &mut self,
        frame: &GpuCapturedFrame,
        fallback_raw: impl FnOnce() -> Result<RawFrame, CaptureError>,
        force_keyframe: bool,
    ) -> Result<EncodedOutput, CaptureError> {
        self.admit_frame_epoch(frame.epoch)?;
        let force = force_keyframe || self.force_next_idr;
        let now = Instant::now();

        if self.profile != QualityProfile::SharpText {
            if let Some(gpu_dev) = self.gpu_device.clone() {
                if gpu_dev.video_supported() && self.circuit_breaker.allow_gpu() {
                    let vendor = gpu_dev.vendor();
                    let try_codecs = [
                        (
                            OutputCodec::Hevc,
                            EncoderTier::GpuHevc,
                            self.hevc_tier_allowed(vendor),
                        ),
                        (
                            OutputCodec::H264,
                            EncoderTier::GpuH264,
                            self.gpu_h264_tier_allowed(vendor),
                        ),
                    ];
                    for (codec, tier, allowed) in try_codecs {
                        if !allowed {
                            continue;
                        }
                        let key = FailureKey {
                            adapter_luid: frame.adapter_luid,
                            codec,
                            width: frame.width,
                            height: frame.height,
                        };
                        if self.cooldown.is_cooling_down(key, now) {
                            continue;
                        }
                        let need_key = self.needs_keyframe(force, tier);
                        let result = self
                            .try_gpu_codec(&gpu_dev, frame, codec, need_key)
                            .and_then(|bs| self.admit_bitstream(tier, bs));
                        match result {
                            Ok(bs) => {
                                self.cooldown.forget(key);
                                self.cpu_since = None;
                                self.activate_tier(tier);
                                self.force_next_idr = force && !bs.is_keyframe;
                                if bs.is_keyframe {
                                    self.tiles.discard_baseline();
                                }
                                return Ok(EncodedOutput::Bitstream(bs));
                            }
                            Err(err @ CaptureError::StaleEpoch { .. }) => return Err(err),
                            Err(err) => {
                                self.record_gpu_failure(
                                    key,
                                    frame.monitor_id,
                                    &err,
                                    Instant::now(),
                                    memory::pressure(),
                                )?;
                                tracing::warn!(
                                    %err,
                                    codec = codec.as_str(),
                                    luid = %frame.adapter_luid,
                                    "GPU encode tier failed; cooling down and falling down ladder"
                                );
                            }
                        }
                    }
                }
            }
        }

        // Reuse the conversion pool between GPU codecs and across a transient
        // CPU picture, but make room for staging under memory pressure.
        self.prepare_cpu_fallback(now);
        // Staging and the upright CPU copy coexist. Check their combined cost
        // before asking D3D for the first one, including on cooldown frames.
        let bytes = crate::codec::image_len(frame.native_width, frame.native_height)?;
        let raw = memory::check_allocation(bytes * 2)
            .and_then(|()| fallback_raw())
            .inspect_err(|error| {
                if matches!(
                    error,
                    CaptureError::TexturesUnavailable(_) | CaptureError::AccessLost
                ) || crate::dxgi::layout_changed(error)
                    || is_resource_exhaustion(error)
                {
                    self.retire_gpu_encoder();
                }
            })?;
        let force = force || self.force_next_idr;
        self.encode_cpu_fallback(&raw, force)
    }

    /// Encodes a CPU [`RawFrame`] when GPU capture is unavailable (GDI /
    /// Winlogon fallback, DXGI without video support): CPU H.264 -> DirtyRect tiles.
    /// Outputs carry the current epoch; tier switches are keyframe-gated.
    pub fn encode_raw_frame(
        &mut self,
        raw: &RawFrame,
        force_keyframe: bool,
    ) -> Result<EncodedOutput, CaptureError> {
        self.prepare_cpu_fallback(Instant::now());
        let force = force_keyframe || self.force_next_idr;
        self.encode_cpu_fallback(raw, force)
    }

    fn try_gpu_codec(
        &mut self,
        gpu_dev: &GpuDevice,
        frame: &GpuCapturedFrame,
        codec: OutputCodec,
        force_idr: bool,
    ) -> Result<EncodedBitstream, CaptureError> {
        if frame.epoch != self.epoch {
            return Err(CaptureError::StaleEpoch {
                frame_epoch: frame.epoch,
                current_epoch: self.epoch,
            });
        }
        gpu_dev.check_device_removed()?;
        let extent =
            FrameExtent::from_native(frame.native_width, frame.native_height, frame.rotation)?;

        if self
            .nv12_pool
            .dimensions()
            .is_some_and(|size| size != (extent.coded_width, extent.coded_height))
        {
            self.release_conversion_surfaces();
        }
        if self.processor.is_none() {
            self.processor = Some(Nv12VideoProcessor::for_gpu_device(gpu_dev)?);
        }
        self.nv12_pool
            .ensure_size(gpu_dev.device(), extent.coded_width, extent.coded_height)?;
        let lease = self
            .nv12_pool
            .acquire(self.epoch)
            .ok_or_else(|| CaptureError::EncodeFailed(POOL_EXHAUSTED.into()))?;
        if lease.epoch() != self.epoch {
            return Err(CaptureError::StaleEpoch {
                frame_epoch: lease.epoch(),
                current_epoch: self.epoch,
            });
        }
        let processor = self.processor.as_mut().expect("processor initialized");
        processor.convert_frame_to_nv12(frame, &lease)?;

        let fps = u32::from(self.target_fps.max(1));
        let bitrate = target_bitrate(
            codec,
            extent.coded_width,
            extent.coded_height,
            fps,
            self.profile,
        );
        let requested = GpuMftConfig::new(codec, extent, fps, bitrate);
        let replace = match &mut self.gpu_session {
            Some(session) => session.update_rates(&requested)?,
            None => false,
        };
        let active = self
            .gpu_session
            .as_ref()
            .and_then(|s| s.active.as_ref())
            .map(|t| t.config);
        guarded_gpu_encode(
            &self.circuit_breaker,
            gpu_dev.adapter_luid().as_u64(),
            active,
            requested,
            replace,
            |starting| {
                if self.gpu_session.is_none() {
                    self.gpu_session = Some(GpuMftSession::new(gpu_dev)?);
                }
                let session = self.gpu_session.as_mut().expect("gpu session initialized");
                if replace {
                    session.restart_for_rate(starting);
                }
                session.encode_at(requested, &lease, self.epoch, force_idr, self.time.adjusted)
            },
        )
    }

    /// The delay before the next attempt.
    fn cpu_h264_failed(&mut self, key: FailureKey) -> Duration {
        self.cpu_h264 = None;
        self.cpu_suspect = true;
        self.cpu_cooldown.remember(key, Instant::now())
    }

    /// `None` while a new encoder is being tried out. Tiles are sent until then.
    fn start_cpu_h264(&mut self, size: (u32, u32)) -> Result<Option<MfH264Encoder>, CaptureError> {
        let mut encoder = if self.cpu_suspect {
            // A trial for a size that is gone says nothing about this one.
            let trial = match self.cpu_trial.take() {
                Some(trial) if trial.size() == size => trial,
                // Don't start a second full-frame encoder alongside tiles under pressure.
                _ if crate::memory::pressure().is_low() => return Ok(None),
                _ => self
                    .cpu_workers
                    .try_out(size, self.profile, self.target_fps)?,
            };
            let Some(result) = trial.poll() else {
                self.cpu_trial = Some(trial);
                return Ok(None);
            };
            result?
        } else {
            self.cpu_workers.start()?
        };
        encoder.set_profile(self.profile, self.target_fps);
        Ok(Some(encoder))
    }

    fn encode_cpu_fallback(
        &mut self,
        raw: &RawFrame,
        force: bool,
    ) -> Result<EncodedOutput, CaptureError> {
        if self.profile != QualityProfile::SharpText && self.viewer_h264_allowed {
            let key = FailureKey {
                adapter_luid: AdapterLuid::new(0, 0),
                codec: OutputCodec::H264,
                width: raw.width,
                height: raw.height,
            };
            let cooling = self.cpu_cooldown.is_cooling_down(key, Instant::now());
            if self.cpu_h264.is_none() && !cooling {
                match self.start_cpu_h264((raw.width, raw.height)) {
                    Ok(encoder) => self.cpu_h264 = encoder,
                    Err(err) => {
                        let delay = self.cpu_h264_failed(key);
                        if matches!(err, CaptureError::MemoryPressure) {
                            self.trim_memory();
                            return Err(err);
                        }
                        tracing::debug!(%err, ?delay, "CPU MfH264Encoder unavailable; falling back to tiles");
                    }
                }
            }
            let tier = EncoderTier::CpuH264;
            let need_key = self.needs_keyframe(force, tier);
            let time = self.time.adjusted.unwrap_or_default();
            let encoded = self.cpu_h264.as_mut().filter(|_| !cooling).map(|cpu| {
                cpu.set_time(time);
                cpu.encode(raw, need_key)
                    .map(|frame| (frame, cpu.hardware_active().unwrap_or(false)))
            });
            match encoded {
                Some(Ok((encoded, hardware))) => {
                    let bs = EncodedBitstream {
                        codec: OutputCodec::H264,
                        is_keyframe: encoded.is_keyframe,
                        visible_width: encoded.width,
                        visible_height: encoded.height,
                        coded_width: encoded.width.next_multiple_of(2),
                        coded_height: encoded.height.next_multiple_of(2),
                        payload: encoded.payload,
                        epoch: self.epoch,
                        hardware,
                    };
                    match self.admit_bitstream(tier, bs) {
                        Ok(bs) => {
                            self.cpu_cooldown.forget(key);
                            self.cpu_suspect = false;
                            self.activate_tier(tier);
                            self.force_next_idr = force && !bs.is_keyframe;
                            if bs.is_keyframe {
                                self.tiles.discard_baseline();
                            }
                            return Ok(EncodedOutput::Bitstream(bs));
                        }
                        Err(err) => {
                            let delay = self.cpu_h264_failed(key);
                            tracing::debug!(%err, ?delay, "CPU H.264 output rejected by continuity gate; falling back to DirtyRect Zlib");
                        }
                    }
                }
                Some(Err(err)) => {
                    let delay = self.cpu_h264_failed(key);
                    if matches!(err, CaptureError::MemoryPressure) {
                        self.trim_memory();
                        return Err(err);
                    }
                    tracing::debug!(%err, ?delay, "CPU H.264 tier failed; falling back to DirtyRect Zlib");
                }
                None => {}
            }
        }

        let tier = EncoderTier::DirtyRectZlib;
        let need_key = self.needs_keyframe(force, tier);
        let tiles = self.tiles.encode_assembled(raw, need_key)?;
        self.continuity.admit(tier, tiles.is_keyframe)?;
        self.activate_tier(tier);
        self.force_next_idr = force && !tiles.is_keyframe;
        Ok(EncodedOutput::Tiles(tiles))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::circuit_breaker::CircuitBreakerConfig;

    #[test]
    fn picture_idle_gpu_timing() {
        let mut monitors = [(); 2].map(|_| {
            let cb = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
            GpuLadderEncoder::new(None, HevcVendorPolicy::VerifiedOnly, cb)
        });
        assert_eq!(monitors[0].time.adjusted, None);
        crate::picture_clock::check_idle_timing(|id, reading, since_idle| {
            monitors[id].advance_time(reading, since_idle);
            monitors[id].time.adjusted
        });
        monitors[0].set_time(Duration::from_secs(7));
        assert_eq!(monitors[0].time.adjusted, Some(Duration::from_secs(7)));
    }

    #[test]
    fn gpu_attempt_marker_covers_only_transform_startup_through_first_idr() {
        use crate::circuit_breaker::{BreakerRole, CircuitBreakerState};

        let dir = std::env::temp_dir().join(format!("tnd-mft-guard-{}", std::process::id()));
        let role = BreakerRole::ServiceWorker;
        let path = dir.join(role.marker_file_name());
        let breaker = CrashCircuitBreaker::open_in_dir(&dir, role).unwrap();
        let armed = || {
            let state: CircuitBreakerState =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            state.in_flight.is_some()
        };
        let extent = FrameExtent::from_native(1280, 720, DXGI_MODE_ROTATION_IDENTITY).unwrap();
        let cfg = GpuMftConfig::new(OutputCodec::Hevc, extent, 60, 4_000_000);
        let try_encode = |active, requested: GpuMftConfig, replace, key, starting| {
            guarded_gpu_encode(&breaker, 1, active, requested, replace, |starts| {
                assert_eq!(starts, starting);
                assert!(path.is_dir() || armed() == starting);
                Ok(EncodedBitstream {
                    codec: requested.codec,
                    is_keyframe: key,
                    payload: vec![1],
                    visible_width: requested.visible_width,
                    visible_height: requested.visible_height,
                    coded_width: requested.coded_width,
                    coded_height: requested.coded_height,
                    epoch: 1,
                    hardware: true,
                })
            })
        };
        let encode =
            |active, requested, key, starting| try_encode(active, requested, false, key, starting);
        encode(None, cfg, true, true).unwrap();
        assert!(!armed());
        for key in [false, false, true, false] {
            encode(Some(cfg), GpuMftConfig { fps: 30, ..cfg }, key, false).unwrap();
            assert!(!armed());
        }
        // Even if a reboot cuts off the steady-state stream with no teardown,
        // the newly opened process sees no failed GPU attempt.
        let restarted = CrashCircuitBreaker::open_in_dir(&dir, role).unwrap();
        assert_eq!(restarted.status().consecutive_failures, 0);

        let extent = FrameExtent::from_native(1920, 1080, DXGI_MODE_ROTATION_IDENTITY).unwrap();
        let resized = GpuMftConfig::new(OutputCodec::Hevc, extent, 60, 4_000_000);
        encode(Some(cfg), resized, true, true).unwrap();
        assert!(!armed());
        let switched = GpuMftConfig {
            codec: OutputCodec::H264,
            ..resized
        };
        assert!(encode(Some(resized), switched, false, true).is_err());
        assert!(!armed());
        assert_eq!(breaker.status().consecutive_failures, 1);
        let result = guarded_gpu_encode(&breaker, 1, None, cfg, false, |_| {
            Err(CaptureError::DisplayModeChanged)
        });
        assert!(result.is_err());
        assert!(!armed());
        assert_eq!(breaker.status().consecutive_failures, 1);

        // A running transform is replaced under the same guard.
        try_encode(Some(cfg), cfg, true, true, true).unwrap();
        assert!(!armed());
        // It goes on while the marker of another one cannot be written.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        try_encode(Some(cfg), cfg, true, false, false).unwrap();
        assert!(encode(None, cfg, true, true).is_err());
        std::fs::remove_dir(&path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn probe_success_does_not_reset_consecutive_hevc_failures() {
        let breaker = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
        let idr = EncodedBitstream {
            codec: OutputCodec::Hevc,
            is_keyframe: true,
            payload: vec![1],
            visible_width: 1280,
            visible_height: 720,
            coded_width: 1280,
            coded_height: 720,
            epoch: 1,
            hardware: true,
        };
        for failures in 1..=breaker.status().failure_threshold {
            for codec in ["h264", "hevc"] {
                let guard = breaker.begin_gpu_attempt(codec, 1).unwrap();
                settle_probe_attempt(guard, Ok(idr.clone())).unwrap();
                assert!(breaker.state_snapshot().in_flight.is_none());
            }

            let hevc = breaker.begin_gpu_attempt("hevc", 1).unwrap();
            finish_probe_error(hevc, &CaptureError::EncodeFailed("invalid IDR".into()));
            assert_eq!(breaker.status().consecutive_failures, failures);
        }
        assert!(!breaker.allow_hevc());
        assert!(breaker.begin_gpu_attempt("hevc", 1).is_none());
    }

    #[test]
    fn interrupted_gpu_probes_preserve_the_breaker_for_fatal_encoder_failures() {
        let breaker = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
        for err in [
            CaptureError::AccessLost,
            CaptureError::DesktopSwitchAccessLost,
            CaptureError::DisplayModeChanged,
            CaptureError::NoActiveOutputs,
            CaptureError::NoHardwareEncoder {
                codec: OutputCodec::Hevc,
                adapter_luid: AdapterLuid::new(0, 1),
            },
            CaptureError::Backend("0x8007000E".into()),
            CaptureError::MemoryPressure,
        ] {
            let guard = breaker.begin_gpu_attempt("hevc", 1).unwrap();
            finish_probe_error(guard, &err);
            assert!(breaker.state_snapshot().in_flight.is_none());
            assert_eq!(breaker.status().consecutive_failures, 0);
        }
        for _ in 0..breaker.status().failure_threshold {
            let guard = breaker.begin_gpu_attempt("hevc", 1).unwrap();
            finish_probe_error(guard, &CaptureError::EncodeFailed("invalid IDR".into()));
        }
        assert!(!breaker.allow_hevc());
        assert!(breaker.begin_gpu_attempt("hevc", 1).is_none());
    }

    #[test]
    fn one_failed_probe_of_both_codecs_does_not_lock_new_sessions_out_of_hevc() {
        // Same threshold and cooldown as the service host.
        let breaker = CrashCircuitBreaker::in_memory(CircuitBreakerConfig {
            failure_threshold: 2,
            cooldown_secs: Some(300),
            environment_fingerprint: None,
        });
        let not_an_idr = EncodedBitstream {
            codec: OutputCodec::Hevc,
            is_keyframe: false,
            payload: vec![1],
            visible_width: 1280,
            visible_height: 720,
            coded_width: 1280,
            coded_height: 720,
            epoch: 1,
            hardware: true,
        };
        // ActivateObject on the AMD encoder returned this for both codecs.
        let refused = || Err(CaptureError::Backend("0x80070057".into()));
        for result in [refused(), refused(), Ok(not_an_idr)] {
            let guard = breaker.begin_gpu_attempt("hevc", 1).unwrap();
            assert!(breaker.state_snapshot().in_flight.is_some());
            assert!(settle_probe_attempt(guard, result).is_err());
            assert!(breaker.state_snapshot().in_flight.is_none());
        }
        assert_eq!(breaker.status().consecutive_failures, 0);
        assert!(breaker.allow_gpu() && breaker.allow_hevc());
    }

    #[test]
    fn shared_memory_failure_cools_both_codecs_without_permanent_downgrade() {
        let key = FailureKey {
            adapter_luid: AdapterLuid::new(0, 1),
            codec: OutputCodec::Hevc,
            width: 3840,
            height: 2160,
        };
        let h264 = FailureKey {
            codec: OutputCodec::H264,
            ..key
        };
        let now = Instant::now();
        for error in [
            CaptureError::MemoryPressure,
            CaptureError::Backend("CreateTexture2D (0x8007000E)".into()),
        ] {
            let breaker = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
            let mut ladder = GpuLadderEncoder::new(None, HevcVendorPolicy::VerifiedOnly, breaker);
            let result = ladder.record_gpu_failure(key, 1, &error, now, Pressure::Normal);
            if matches!(error, CaptureError::MemoryPressure) {
                assert!(matches!(result, Err(CaptureError::MemoryPressure)));
            } else {
                result.unwrap();
            }
            ladder.trim_memory();
            for codec in [key, h264] {
                assert!(ladder.cooldown.is_cooling_down(codec, now));
                assert!(!ladder
                    .cooldown
                    .is_cooling_down(codec, now + INITIAL_COOLDOWN));
            }
            assert!(!ladder.budget_downgraded());
        }
        let breaker = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
        let mut ladder = GpuLadderEncoder::new(None, HevcVendorPolicy::VerifiedOnly, breaker);
        ladder
            .record_gpu_failure(key, 1, &CaptureError::AccessLost, now, Pressure::Normal)
            .unwrap();
        assert!(!ladder.cooldown.is_cooling_down(h264, now));
    }

    #[test]
    fn host_pressure_does_not_permanently_downgrade_hevc_on_two_monitors() {
        let oom = CaptureError::Backend("ProcessInput (0x8007000E)".into());
        let busy = CaptureError::Backend("ProcessInput (0xC00D3704)".into());
        assert!(!host_commit_limit(&oom));
        assert!(host_commit_limit(&CaptureError::Backend(
            "ProcessInput (0x800705AF)".into()
        )));
        for (error, pressure, downgrade) in [
            (&oom, Pressure::Critical, false),
            (&oom, Pressure::Low, false),
            (&oom, Pressure::Normal, true),
            (&busy, Pressure::Low, true),
        ] {
            let budget = SharedHevcSessionBudget::default();
            let now = Instant::now();
            for monitor in 1..=2 {
                let breaker = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
                let mut ladder =
                    GpuLadderEncoder::new(None, HevcVendorPolicy::VerifiedOnly, breaker);
                ladder.set_shared_session_budget(budget.clone());
                let key = FailureKey {
                    adapter_luid: AdapterLuid::new(0, 1),
                    codec: OutputCodec::Hevc,
                    width: 3840,
                    height: 2160,
                };
                ladder
                    .record_gpu_failure(key, monitor, error, now, pressure)
                    .unwrap();
                assert!(ladder.cooldown.is_cooling_down(key, now));
                assert_eq!(ladder.budget_downgraded(), monitor == 2 && downgrade);
            }
        }
    }

    #[test]
    fn failure_cooldown_keys_by_luid_codec_width_height_with_5s_to_60s_backoff() {
        let mut cd = FailureCooldown::default();
        let now = Instant::now();
        let k1 = FailureKey {
            adapter_luid: AdapterLuid::new(0, 0x10d85),
            codec: OutputCodec::Hevc,
            width: 1920,
            height: 1080,
        };
        let k_h264 = FailureKey {
            codec: OutputCodec::H264,
            ..k1
        };
        let k_luid = FailureKey {
            adapter_luid: AdapterLuid::new(0, 0x20000),
            ..k1
        };
        let k_size = FailureKey {
            width: 3840,
            height: 2160,
            ..k1
        };

        assert_eq!(cd.remember(k1, now), Duration::from_secs(5));
        assert!(cd.is_cooling_down(k1, now + Duration::from_secs(4)));
        assert!(!cd.is_cooling_down(k_h264, now));
        assert!(!cd.is_cooling_down(k_luid, now));
        assert!(!cd.is_cooling_down(k_size, now));

        let mut t = now;
        for expected in [10u64, 20, 40, 60, 60] {
            t += Duration::from_secs(expected);
            let delay = cd.remember(k1, t);
            assert_eq!(delay, Duration::from_secs(expected));
        }

        cd.forget(k1);
        assert!(!cd.is_cooling_down(k1, t));
        assert_eq!(cd.remember(k1, t), Duration::from_secs(5));
    }

    #[test]
    fn vendor_policy_defaults_to_amd_only_and_supports_explicit_opt_in() {
        let default_policy = HevcVendorPolicy::default();
        assert_eq!(default_policy, HevcVendorPolicy::VerifiedOnly);
        assert!(default_policy.allows_vendor(GpuVendor::Amd));
        assert!(!default_policy.allows_vendor(GpuVendor::Nvidia));
        assert!(!default_policy.allows_vendor(GpuVendor::Intel));
        assert!(!default_policy.allows_vendor(GpuVendor::Other(0x9999)));

        assert!(HevcVendorPolicy::AllowProbedVendors.allows_vendor(GpuVendor::Amd));
        assert!(HevcVendorPolicy::AllowProbedVendors.allows_vendor(GpuVendor::Nvidia));
        assert!(HevcVendorPolicy::AllowProbedVendors.allows_vendor(GpuVendor::Intel));
        assert!(!HevcVendorPolicy::AllowProbedVendors.allows_vendor(GpuVendor::Other(0x1414)));

        assert!(!HevcVendorPolicy::Disabled.allows_vendor(GpuVendor::Amd));

        // GPU H.264 tier: AMD only by default, explicit opt-in for others.
        assert!(default_policy.allows_gpu_h264(GpuVendor::Amd));
        assert!(!default_policy.allows_gpu_h264(GpuVendor::Nvidia));
        assert!(!default_policy.allows_gpu_h264(GpuVendor::Intel));
        assert!(!default_policy.allows_gpu_h264(GpuVendor::Other(0x9999)));
        assert!(HevcVendorPolicy::AllowProbedVendors.allows_gpu_h264(GpuVendor::Nvidia));
        assert!(HevcVendorPolicy::AllowProbedVendors.allows_gpu_h264(GpuVendor::Intel));
        assert!(!HevcVendorPolicy::AllowProbedVendors.allows_gpu_h264(GpuVendor::Other(0x1414)));
        assert!(HevcVendorPolicy::Disabled.allows_gpu_h264(GpuVendor::Amd));
        assert!(!HevcVendorPolicy::Disabled.allows_gpu_h264(GpuVendor::Nvidia));
    }

    #[test]
    fn multi_monitor_resource_exhaustion_downgrades_session_on_two_distinct_monitors_within_10s() {
        let mut budget = HevcSessionBudget::default();
        let t0 = Instant::now();
        // Same monitor failing twice does not trigger session-wide downgrade.
        assert!(!budget.record_resource_exhaustion(0, t0));
        assert!(!budget.record_resource_exhaustion(0, t0 + Duration::from_secs(2)));
        assert!(!budget.is_session_downgraded());

        // Second monitor failing outside the 10s window expires monitor 0.
        assert!(!budget.record_resource_exhaustion(1, t0 + Duration::from_secs(15)));
        assert!(!budget.is_session_downgraded());

        // Third monitor failing within 10s of monitor 1 triggers session downgrade.
        assert!(budget.record_resource_exhaustion(2, t0 + Duration::from_secs(20)));
        assert!(budget.is_session_downgraded());
    }

    #[test]
    fn ladder_respects_circuit_breaker_sharp_text_and_viewer_codec_feedback() {
        let cb = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
        let mut ladder = GpuLadderEncoder::new(None, HevcVendorPolicy::VerifiedOnly, cb.clone());
        let luid = AdapterLuid::new(0, 0x10d85);
        let now = Instant::now();

        // Without GPU device, ladder selects CpuH264.
        assert_eq!(
            ladder.select_preferred_tier(luid, GpuVendor::Amd, 1920, 1080, now),
            EncoderTier::CpuH264
        );

        // SharpText always selects DirtyRectZlib.
        ladder.set_profile(QualityProfile::SharpText, 60);
        assert_eq!(
            ladder.select_preferred_tier(luid, GpuVendor::Amd, 1920, 1080, now),
            EncoderTier::DirtyRectZlib
        );

        // Viewer H.264 failure locks out H.264 completely -> DirtyRectZlib.
        ladder.set_profile(QualityProfile::Balanced, 60);
        ladder.report_viewer_codec_failure(OutputCodec::H264);
        assert_eq!(
            ladder.select_preferred_tier(luid, GpuVendor::Amd, 1920, 1080, now),
            EncoderTier::DirtyRectZlib
        );
    }

    const fn assert_send<T: Send>() {}

    #[test]
    fn ladder_and_gpu_frames_are_send_for_spawn_blocking() {
        const _: () = assert_send::<GpuLadderEncoder>();
        const _: () = assert_send::<GpuCapturedFrame>();
        const _: () = assert_send::<EncodedOutput>();
        const _: () = assert_send::<SharedHevcSessionBudget>();
        let ladder = GpuLadderEncoder::new(
            None,
            HevcVendorPolicy::VerifiedOnly,
            CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
        );
        let ladder = std::thread::spawn(move || ladder).join().unwrap();
        assert_eq!(ladder.epoch(), 0);
    }

    fn raw_frame(sequence: u64, shade: u8) -> RawFrame {
        let (width, height) = (128u32, 96u32);
        RawFrame {
            sequence,
            monitor_id: 0,
            width,
            height,
            stride: width * 4,
            timestamp_ms: sequence * 16,
            bgra: [shade, shade.wrapping_add(40), 90, 255].repeat((width * height) as usize),
            dirty_rects: Vec::new(),
            cursor: None,
            cursor_rect: None,
        }
    }

    fn kind(out: &EncodedOutput) -> (Option<OutputCodec>, bool) {
        match out {
            EncodedOutput::Bitstream(bs) => (Some(bs.codec), bs.is_keyframe),
            EncodedOutput::Tiles(t) => (None, t.is_keyframe),
        }
    }

    #[test]
    fn ladder_defaults_fail_closed_hevc_and_unverified_vendor_gpu_tiers() {
        let cb = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
        let luid = AdapterLuid::new(0, 1);
        let now = Instant::now();
        let Some(gpu) = crate::gpu::device::warp_device_for_tests(true) else {
            eprintln!("WARP unavailable; skipping");
            return;
        };
        let mut ladder = GpuLadderEncoder::new(
            Some(gpu.clone()),
            HevcVendorPolicy::VerifiedOnly,
            cb.clone(),
        );
        assert_eq!(
            ladder.viewer_codecs(),
            (false, true),
            "HEVC must default off"
        );
        let tier = |l: &GpuLadderEncoder, v| l.select_preferred_tier(luid, v, 1920, 1080, now);

        // Default (viewer HEVC off): AMD -> GPU H.264; unverified vendors -> CPU H.264.
        assert_eq!(tier(&ladder, GpuVendor::Amd), EncoderTier::GpuH264);
        for vendor in [
            GpuVendor::Nvidia,
            GpuVendor::Intel,
            GpuVendor::Other(0x5143),
        ] {
            assert_eq!(tier(&ladder, vendor), EncoderTier::CpuH264, "{vendor:?}");
        }
        ladder.set_viewer_codecs(true, true);
        assert_eq!(tier(&ladder, GpuVendor::Amd), EncoderTier::GpuHevc);
        assert_eq!(tier(&ladder, GpuVendor::Nvidia), EncoderTier::CpuH264);
        assert_eq!(tier(&ladder, GpuVendor::Intel), EncoderTier::CpuH264);

        // Explicit opt-in enables probed vendors.
        let mut opt_in =
            GpuLadderEncoder::new(Some(gpu), HevcVendorPolicy::AllowProbedVendors, cb.clone());
        for vendor in [GpuVendor::Amd, GpuVendor::Nvidia, GpuVendor::Intel] {
            assert_eq!(tier(&opt_in, vendor), EncoderTier::GpuH264);
        }
        opt_in.set_viewer_codecs(true, true);
        for vendor in [GpuVendor::Amd, GpuVendor::Nvidia, GpuVendor::Intel] {
            assert_eq!(tier(&opt_in, vendor), EncoderTier::GpuHevc);
        }
        assert_eq!(
            tier(&opt_in, GpuVendor::Other(0x1414)),
            EncoderTier::CpuH264
        );

        // Session-wide budget: 2 monitors exhausting HEVC within 10 s downgrade
        // every ladder sharing the budget to H.264.
        opt_in.set_shared_session_budget(ladder.shared_session_budget());
        assert!(!ladder
            .session_budget_mut()
            .record_resource_exhaustion(0, now));
        assert_eq!(tier(&opt_in, GpuVendor::Amd), EncoderTier::GpuHevc);
        assert!(ladder
            .session_budget_mut()
            .record_resource_exhaustion(1, now + Duration::from_secs(1)));
        assert_eq!(tier(&ladder, GpuVendor::Amd), EncoderTier::GpuH264);
        assert_eq!(tier(&opt_in, GpuVendor::Amd), EncoderTier::GpuH264);
    }

    #[test]
    fn the_ladder_says_why_a_gpu_picture_is_not_hevc() {
        let Some(gpu) = crate::gpu::device::warp_device_for_tests(true) else {
            eprintln!("WARP unavailable; skipping");
            return;
        };
        let frame =
            crate::gpu::device::test_frame(&gpu, 2, 2, DXGI_MODE_ROTATION_IDENTITY, 0, &[9; 16]);
        let ladder = |policy| {
            let breaker = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
            GpuLadderEncoder::new(Some(gpu.clone()), policy, breaker)
        };
        let reason = |ladder: &mut GpuLadderEncoder| {
            // No encoder of Windows is started for this: tiles are enough here.
            ladder
                .encode_gpu_frame(&frame, || gpu.readback_bgra(&frame), false)
                .unwrap();
            ladder.below_hevc().unwrap()
        };
        let mut strict = ladder(HevcVendorPolicy::VerifiedOnly);
        strict.set_viewer_codecs(false, false);
        assert_eq!(reason(&mut strict), ("sessionH264", None));
        strict.set_viewer_codecs(true, false);
        assert_eq!(reason(&mut strict), ("vendorNotAllowed", None));
        strict.set_profile(QualityProfile::SharpText, 60);
        assert_eq!(reason(&mut strict), ("sharpText", None));
        let failed = |code: u32| CaptureError::EncodeFailed(format!("encoder (0x{code:08X})"));
        strict.note_failure(OutputCodec::Hevc, &failed(0x8007_0005));
        strict.note_failure(OutputCodec::H264, &failed(0x8007_000E));
        assert_eq!(strict.hevc_error.as_deref(), Some("0x80070005"));
        // Two monitors within 10 seconds, and the third one asks.
        let busy = windows::Win32::Media::MediaFoundation::MF_E_HW_MFT_FAILED_START_STREAMING;
        for (code, word) in [
            (0x8007_000E, "noEncoderMemory"),
            (busy.0 as u32, "encoderBusy"),
        ] {
            let mut first = ladder(HevcVendorPolicy::AllowProbedVendors);
            let mut third = ladder(HevcVendorPolicy::AllowProbedVendors);
            third.set_shared_session_budget(first.shared_session_budget());
            first.note_failure(OutputCodec::Hevc, &failed(code));
            // Says nothing about what was missing.
            first.note_failure(OutputCodec::Hevc, &failed(0x8000_4005));
            for monitor in 0..2 {
                let mut budget = first.session_budget_mut();
                budget.record_resource_exhaustion(monitor, Instant::now());
            }
            assert_eq!(third.exhausted(), Some(word));
        }
    }

    #[test]
    fn output_continuity_gate_requires_keyframe_on_tier_switch_and_after_reset() {
        let mut gate = OutputContinuity::default();
        assert!(gate.admit(EncoderTier::GpuHevc, false).is_err());
        gate.admit(EncoderTier::GpuHevc, true).unwrap();
        gate.admit(EncoderTier::GpuHevc, false).unwrap();
        // HEVC -> H.264 (codec switch) must be a keyframe.
        assert!(gate.admit(EncoderTier::GpuH264, false).is_err());
        gate.admit(EncoderTier::GpuH264, true).unwrap();
        // Same codec but different encoder (GPU -> CPU H.264) also needs a keyframe.
        assert!(gate.admit(EncoderTier::CpuH264, false).is_err());
        gate.admit(EncoderTier::CpuH264, true).unwrap();
        assert!(gate.admit(EncoderTier::GpuH264, false).is_err());
        gate.admit(EncoderTier::GpuH264, true).unwrap();
        assert!(gate.admit(EncoderTier::DirtyRectZlib, false).is_err());
        gate.admit(EncoderTier::DirtyRectZlib, true).unwrap();
        gate.reset();
        assert!(gate.admit(EncoderTier::DirtyRectZlib, false).is_err());
    }

    #[test]
    fn codec_changes_only_happen_on_keyframes_through_raw_ladder() {
        let cb = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
        let mut ladder = GpuLadderEncoder::new(None, HevcVendorPolicy::VerifiedOnly, cb);
        let mut last: Option<Option<OutputCodec>> = None;
        let mut switches = 0;
        for seq in 1..=12u64 {
            // Toggle viewer H.264 support every 3 frames: H.264 <-> tiles.
            let h264 = (seq - 1) / 3 % 2 == 0;
            ladder.set_viewer_codecs(false, h264);
            let out = ladder
                .encode_raw_frame(&raw_frame(seq, seq as u8 * 9), false)
                .unwrap();
            let (codec, key) = kind(&out);
            if last != Some(codec) {
                assert!(
                    key,
                    "frame {seq}: codec change {last:?} -> {codec:?} without keyframe"
                );
                switches += 1;
            }
            if let EncodedOutput::Bitstream(bs) = &out {
                assert_eq!(bs.codec, OutputCodec::H264);
                assert_eq!(bs.epoch, 0);
            }
            last = Some(codec);
        }
        assert!(switches >= 1);
    }

    #[test]
    fn gpu_retirement_preserves_the_running_cpu_stream() {
        for h264 in [true, false] {
            let cb = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
            let mut ladder = GpuLadderEncoder::new(None, HevcVendorPolicy::VerifiedOnly, cb);
            ladder.cpu_workers = WorkerGroup::mock(
                Arc::new(std::sync::atomic::AtomicBool::new(true)),
                Arc::new(Mutex::new(())),
            );
            ladder.set_viewer_codecs(false, h264);
            let codec = h264.then_some(OutputCodec::H264);
            let first = ladder.encode_raw_frame(&raw_frame(1, 10), false).unwrap();
            assert_eq!(kind(&first), (codec, true));
            ladder.retire_gpu_encoder();
            let next = ladder.encode_raw_frame(&raw_frame(2, 10), false).unwrap();
            assert_eq!(kind(&next), (codec, false));
        }
    }

    #[test]
    fn picture_idle_ladder_reuses_cpu_after_tiles_without_the_gap() {
        let cb = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
        let mut ladder = GpuLadderEncoder::new(None, HevcVendorPolicy::VerifiedOnly, cb);
        ladder.cpu_workers = WorkerGroup::mock(
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
            Arc::new(Mutex::new(())),
        );
        let mut encode = |seq, ms, profile| {
            ladder.set_profile(profile, 60);
            ladder.advance_time(Duration::from_millis(ms), None);
            let output = ladder.encode_raw_frame(&raw_frame(seq, 1), false).unwrap();
            let last = ladder.cpu_h264.as_ref().unwrap().last_picture_time();
            (kind(&output), last)
        };
        let video = QualityProfile::Auto;
        let h264 = Some(OutputCodec::H264);
        assert_eq!(encode(1, 0, video), ((h264, true), Some(Duration::ZERO)));
        assert_eq!(
            encode(2, 5000, QualityProfile::SharpText),
            ((None, true), None)
        );
        assert_eq!(encode(3, 9000, video).0, (h264, true));
        assert_eq!(encode(4, 9200, video).0, (h264, false));
    }

    #[test]
    fn memory_trim_resumes_on_keyframes_without_forgetting_a_failed_cpu_trial() {
        let cb = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
        let mut ladder = GpuLadderEncoder::new(None, HevcVendorPolicy::VerifiedOnly, cb);
        ladder.cpu_workers = WorkerGroup::mock(
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
            Arc::new(Mutex::new(())),
        );
        let encode = |ladder: &mut GpuLadderEncoder, seq| {
            kind(&ladder.encode_raw_frame(&raw_frame(seq, 1), false).unwrap())
        };
        let h264 = Some(OutputCodec::H264);
        assert_eq!(encode(&mut ladder, 1), (h264, true));
        assert_eq!(encode(&mut ladder, 2), (h264, false));
        ladder.trim_memory();
        assert_eq!(encode(&mut ladder, 3), (h264, true));

        let raw = raw_frame(4, 1);
        ladder.cpu_h264 = None;
        ladder.cpu_suspect = true;
        ladder.cpu_trial = Some(EncoderTrial::finished(
            (raw.width, raw.height),
            Err(CaptureError::MemoryPressure),
        ));
        assert!(matches!(
            ladder.encode_raw_frame(&raw, false),
            Err(CaptureError::MemoryPressure)
        ));
        ladder.trim_memory();
        assert_eq!(encode(&mut ladder, 5), (None, true));
        assert_eq!(encode(&mut ladder, 6), (None, false));
        assert!(ladder.cpu_trial.is_none());
    }

    #[test]
    fn a_failed_cpu_h264_encoder_is_tried_again_after_a_growing_delay() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let working = Arc::new(AtomicBool::new(true));
        let gate = Arc::new(Mutex::new(()));
        let cb = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
        let mut ladder = GpuLadderEncoder::new(None, HevcVendorPolicy::VerifiedOnly, cb);
        ladder.cpu_workers = WorkerGroup::mock(working.clone(), gate.clone());
        let mut seq = 0;
        let mut encode = |ladder: &mut GpuLadderEncoder| {
            seq += 1;
            kind(
                &ladder
                    .encode_raw_frame(&raw_frame(seq, seq as u8), false)
                    .unwrap(),
            )
        };
        // Ends the delay, and returns once the trial that starts then has a result.
        let expire = |ladder: &mut GpuLadderEncoder, encode: &mut dyn FnMut(&mut _) -> _| {
            ladder.cpu_cooldown.entries[0].retry_after = Instant::now();
            let delay = ladder.cpu_cooldown.entries[0].delay;
            let stalled = gate.lock().unwrap();
            for _ in 0..3 {
                assert_eq!(encode(ladder), (None, false), "tiles go on");
                assert_eq!(ladder.cpu_cooldown.entries[0].delay, delay);
            }
            drop(stalled);
            let trial = ladder.cpu_trial.take().expect("a trial is running");
            let result = trial.wait();
            ladder.cpu_trial = Some(EncoderTrial::finished(trial.size(), result));
        };
        let h264 = Some(OutputCodec::H264);
        assert_eq!(encode(&mut ladder), (h264, true));
        assert_eq!(encode(&mut ladder), (h264, false));

        // First the running encoder fails, then its replacements do not start.
        working.store(false, Ordering::Relaxed);
        for seconds in [5, 10, 20] {
            assert_eq!(encode(&mut ladder).0, None);
            let delay = ladder.cpu_cooldown.entries[0].delay;
            assert_eq!(delay, Duration::from_secs(seconds));
            expire(&mut ladder, &mut encode);
        }
        encode(&mut ladder);
        working.store(true, Ordering::Relaxed);
        assert_eq!(encode(&mut ladder).0, None, "not before the delay is over");
        expire(&mut ladder, &mut encode);
        assert_eq!(encode(&mut ladder), (h264, true));
        assert_eq!(encode(&mut ladder), (h264, false));
        assert!(ladder.cpu_cooldown.entries.is_empty() && !ladder.cpu_suspect);
    }

    #[test]
    fn a_new_epoch_does_not_wait_for_a_cpu_h264_encoder_that_failed() {
        use std::sync::atomic::AtomicBool;
        let gate = Arc::new(Mutex::new(()));
        let cb = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
        let mut ladder = GpuLadderEncoder::new(None, HevcVendorPolicy::VerifiedOnly, cb);
        ladder.cpu_workers = WorkerGroup::mock(Arc::new(AtomicBool::new(false)), gate.clone());
        let tiles = ladder.encode_raw_frame(&raw_frame(1, 1), false).unwrap();
        assert_eq!(kind(&tiles), (None, true));
        ladder.flush_epoch(1);
        let _stalled = gate.lock().unwrap();
        let tiles = ladder.encode_raw_frame(&raw_frame(2, 1), false).unwrap();
        assert_eq!(kind(&tiles), (None, true));
        assert!(ladder.cpu_trial.is_some() && ladder.cpu_cooldown.entries.is_empty());
    }

    #[test]
    fn flush_epoch_forces_keyframe_tagged_with_new_epoch() {
        let cb = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
        let mut ladder = GpuLadderEncoder::new(None, HevcVendorPolicy::VerifiedOnly, cb);
        for force_tiles in [false, true] {
            if force_tiles {
                ladder.set_viewer_codecs(false, false);
            }
            ladder.encode_raw_frame(&raw_frame(1, 10), false).unwrap();
            ladder.encode_raw_frame(&raw_frame(2, 10), false).unwrap();
            let epoch = ladder.epoch() + 3;
            ladder.flush_epoch(epoch);
            assert_eq!(ladder.epoch(), epoch);
            let out = ladder.encode_raw_frame(&raw_frame(3, 10), false).unwrap();
            assert!(kind(&out).1, "first output after flush must be a keyframe");
            if let EncodedOutput::Bitstream(bs) = &out {
                assert_eq!(bs.epoch, epoch);
            }
        }
    }

    #[test]
    #[ignore = "requires D3D11 and working GPU and system-memory H.264 MFTs"]
    fn synthetic_gpu_pool_replacement_and_cpu_fallback_in_one_epoch() {
        let gpu = crate::MultiMonitorCaptureManager::new()
            .unwrap()
            .primary_gpu_device()
            .unwrap();
        let breaker = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
        let mut ladder = GpuLadderEncoder::new(
            Some(gpu.clone()),
            HevcVendorPolicy::AllowProbedVendors,
            breaker,
        );
        // Keep negotiation fixed. Neither a codec change nor the caller should
        // force a keyframe when returning to the retained GPU transform.
        ladder.set_viewer_codecs(false, true);
        let mut pool = crate::BgraPool::default();
        let frame = |pool: &mut crate::BgraPool, sequence, shade| {
            let (w, h) = (640, 360);
            let lease = pool.acquire_for_size(gpu.device(), w, h).unwrap();
            let pixels = [shade, 50u8, 90, 255].repeat((w * h) as usize);
            let _ctx = gpu.lock_context();
            // SAFETY: Synthetic pixels cover every BGRA row of this exclusive slot.
            unsafe {
                gpu.context().UpdateSubresource(
                    lease.texture(),
                    0,
                    None,
                    pixels.as_ptr().cast(),
                    w * 4,
                    0,
                );
            }
            GpuCapturedFrame::from_lease(
                0,
                sequence,
                1,
                DXGI_MODE_ROTATION_IDENTITY,
                gpu.adapter_luid(),
                lease,
            )
        };
        let encode = |ladder: &mut GpuLadderEncoder, frame: &GpuCapturedFrame| {
            if frame.sequence != 1 {
                assert_eq!(ladder.active_tier(), EncoderTier::CpuH264);
                assert!(!ladder.force_next_idr);
            }
            let output = ladder
                .encode_gpu_frame(frame, || panic!("unexpected CPU fallback"), false)
                .unwrap();
            assert_eq!(kind(&output), (Some(OutputCodec::H264), true));
            assert_eq!(ladder.active_tier(), EncoderTier::GpuH264);
            ladder.nv12_pool.pool_id().unwrap()
        };
        let cpu = |ladder: &mut GpuLadderEncoder, raw: &RawFrame| {
            assert!(!ladder.force_next_idr);
            let output = ladder.encode_raw_frame(raw, false).unwrap();
            assert_eq!(kind(&output), (Some(OutputCodec::H264), true));
            assert_eq!(ladder.active_tier(), EncoderTier::CpuH264);
        };

        let queued = frame(&mut pool, 1, 20);
        let first = encode(&mut ladder, &queued);
        pool.reset();
        let mut raw = gpu.readback_bgra(&queued).unwrap();
        assert_eq!(raw.bgra[0], 20);
        raw.sequence = 2;
        raw.dirty_rects.clear();
        cpu(&mut ladder, &raw);
        assert!(ladder
            .gpu_session
            .as_ref()
            .is_some_and(|session| session.active.is_some()));
        assert!(ladder.processor.is_some());
        assert_eq!(ladder.nv12_pool.pool_id(), Some(first));

        // A transient CPU picture does not force an MFT restart or a fresh
        // NV12 pool, even when capture has created a new BGRA generation.
        let mut current = frame(&mut pool, 3, 80);
        assert_eq!(encode(&mut ladder, &current), first);
        assert!(ladder.cpu_since.is_none());
        raw = gpu.readback_bgra(&current).unwrap();
        raw.dirty_rects.clear();
        assert_eq!(raw.bgra[0], 80);
        assert_eq!(gpu.readback_bgra(&queued).unwrap().bgra[0], 20);
        drop(queued);

        let released = |ladder: &GpuLadderEncoder| {
            assert!(ladder.gpu_session.is_none() && ladder.processor.is_none());
            assert!(ladder.nv12_pool.pool_id().is_none());
        };
        raw.sequence = 4;
        cpu(&mut ladder, &raw);
        let until = ladder.cpu_since.unwrap() + crate::gpu::CPU_FALLBACK_GRACE;
        ladder.prepare_cpu_fallback(until - Duration::from_millis(1));
        assert_eq!(ladder.nv12_pool.pool_id(), Some(first));
        // Age only the start time; the next raw picture must drive retirement.
        ladder.cpu_since = Some(Instant::now() - crate::gpu::CPU_FALLBACK_GRACE);
        raw.sequence = 5;
        let next = ladder.encode_raw_frame(&raw, false).unwrap();
        assert_eq!(kind(&next).0, Some(OutputCodec::H264));
        assert_eq!(ladder.active_tier(), EncoderTier::CpuH264);
        released(&ladder);

        // A capture allocation failure cannot wait for the normal grace period.
        current.sequence = 6;
        assert_ne!(encode(&mut ladder, &current), first);
        gpu.set_capture_memory_pressure(true);
        raw.sequence = 7;
        cpu(&mut ladder, &raw);
        released(&ladder);
        gpu.set_capture_memory_pressure(false);

        current.sequence = 8;
        encode(&mut ladder, &current);

        // A readback failure during cooldown ends this ladder, not the epoch
        // used for the successful GPU/CPU/GPU transitions above.
        let key = FailureKey {
            adapter_luid: current.adapter_luid,
            codec: OutputCodec::H264,
            width: current.width,
            height: current.height,
        };
        ladder.cooldown.remember(key, Instant::now());
        current.sequence = 9;
        let result = ladder.encode_gpu_frame(&current, || Err(CaptureError::AccessLost), false);
        assert!(matches!(result, Err(CaptureError::AccessLost)));
        released(&ladder);
    }

    #[test]
    fn stale_epoch_gpu_frames_are_discarded_and_newer_epochs_flush() {
        use windows::Win32::Graphics::Dxgi::Common::DXGI_MODE_ROTATION_IDENTITY;
        let Some(gpu) = crate::gpu::device::warp_device_for_tests(false) else {
            eprintln!("WARP unavailable; skipping");
            return;
        };
        let cb = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
        let mut ladder = GpuLadderEncoder::new(None, HevcVendorPolicy::VerifiedOnly, cb);
        ladder.set_viewer_codecs(false, false);
        ladder.flush_epoch(5);
        let pixels = [30u8, 60, 90, 255].repeat(64 * 32);
        let old =
            crate::gpu::device::test_frame(&gpu, 64, 32, DXGI_MODE_ROTATION_IDENTITY, 4, &pixels);
        let mut readback_called = false;
        let err = ladder
            .encode_gpu_frame(
                &old,
                || {
                    readback_called = true;
                    gpu.readback_bgra(&old)
                },
                false,
            )
            .unwrap_err();
        assert!(matches!(
            err,
            CaptureError::StaleEpoch {
                frame_epoch: 4,
                current_epoch: 5
            }
        ));
        assert!(
            !readback_called,
            "stale frames must never be read back or encoded"
        );

        let current =
            crate::gpu::device::test_frame(&gpu, 64, 32, DXGI_MODE_ROTATION_IDENTITY, 5, &pixels);
        let out = ladder
            .encode_gpu_frame(&current, || gpu.readback_bgra(&current), false)
            .unwrap();
        assert!(kind(&out).1);
        let out = ladder
            .encode_gpu_frame(&current, || gpu.readback_bgra(&current), false)
            .unwrap();
        assert!(!kind(&out).1, "unchanged frame in same epoch is a delta");

        let newer =
            crate::gpu::device::test_frame(&gpu, 64, 32, DXGI_MODE_ROTATION_IDENTITY, 6, &pixels);
        let out = ladder
            .encode_gpu_frame(&newer, || gpu.readback_bgra(&newer), false)
            .unwrap();
        assert_eq!(ladder.epoch(), 6);
        assert!(
            kind(&out).1,
            "newer epoch implicitly flushes and forces a keyframe"
        );
        assert!(ladder
            .encode_gpu_frame(&current, || gpu.readback_bgra(&current), false)
            .is_err());
    }

    #[test]
    fn resource_exhaustion_is_known_by_the_number_in_every_language() {
        use windows::Win32::Foundation::{E_FAIL, E_OUTOFMEMORY};
        // As it is written on this PC, whatever its language.
        let written = |code| format!("ProcessInput failed: {}", windows::core::Error::from(code));
        for message in [
            written(E_OUTOFMEMORY),
            "ProcessInput failed: 메모리 리소스가 부족합니다. (0x8007000E)".into(),
            "시스템 리소스가 부족합니다. (0x800705AA)".into(),
            "(0x80070008)".into(),
            "(0x800705AF)".into(),
            "(0xC00D3704)".into(),
            POOL_EXHAUSTED.into(),
        ] {
            assert!(
                is_resource_exhaustion(&CaptureError::EncodeFailed(message.clone())),
                "{message}"
            );
            assert!(is_resource_exhaustion(&CaptureError::Backend(message)));
        }
        let no_memory = std::io::Error::from_raw_os_error(8);
        assert!(is_resource_exhaustion(&crate::mf_h264::no_thread(
            &no_memory
        )));
        for message in [
            written(E_FAIL),
            "No hardware hevc MFT available for adapter 0x1".into(),
            "insufficient output buffer, too many samples".into(),
        ] {
            assert!(
                !is_resource_exhaustion(&CaptureError::EncodeFailed(message.clone())),
                "{message}"
            );
        }
        assert!(!is_resource_exhaustion(&CaptureError::AccessLost));
    }

    #[test]
    fn cpu_tile_fallback_uses_64_mib_assembled_limit_not_single_packet_cap() {
        use tailnet_desk_protocol::MAX_FRAME_PAYLOAD_BYTES;

        // 2560x1800 incompressible pseudo-random BGRA exceeds MAX_FRAME_PAYLOAD_BYTES (16 MiB)
        // even after zlib compression, while fitting well inside MAX_ASSEMBLED_BYTES (64 MiB).
        let (width, height) = (2560u32, 1800u32);
        let len = (width as usize) * (height as usize) * 4;
        let mut bgra = vec![0u8; len];
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        for chunk in bgra.as_chunks_mut::<8>().0 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            chunk.copy_from_slice(&state.to_le_bytes());
        }
        let raw = RawFrame {
            sequence: 1,
            monitor_id: 0,
            width,
            height,
            stride: width * 4,
            timestamp_ms: 1,
            bgra,
            dirty_rects: vec![],
            cursor: None,
            cursor_rect: None,
        };
        // Sanity check: single-packet `VideoEncoder::encode` rejects this frame at 16 MiB.
        let mut single = DirtyRectEncoder::for_stream(64, true);
        assert!(single.encode(&raw, true).is_err());

        // `GpuLadderEncoder` CPU fallback (SharpText / DirtyRectZlib) must succeed using 64 MiB.
        let cb = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
        let mut ladder = GpuLadderEncoder::new(None, HevcVendorPolicy::VerifiedOnly, cb);
        ladder.set_profile(QualityProfile::SharpText, 30);
        let out = ladder
            .encode_raw_frame(&raw, true)
            .expect("DirtyRect CPU fallback must use MAX_ASSEMBLED (64 MiB) limit");
        let EncodedOutput::Tiles(tiles) = out else {
            panic!("expected DirtyRect tiles output");
        };
        assert!(tiles.is_keyframe);
        assert!(
            tiles.payload.len() > MAX_FRAME_PAYLOAD_BYTES,
            "test fixture should exercise payload > MAX_FRAME_PAYLOAD_BYTES (got {} bytes)",
            tiles.payload.len()
        );
    }
}
