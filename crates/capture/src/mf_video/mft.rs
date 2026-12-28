//! Shared GPU Zero-Copy Media Foundation transform for H.264 and HEVC.
//!
//! Enforces:
//! - `MF_SA_D3D11_AWARE == 1`
//! - `MFT_MESSAGE_SET_D3D_MANAGER` bound to the capture adapter's `IMFDXGIDeviceManager`
//! - `PeakConstrainedVBR` + `MaxBitRate` + compact VBV buffer (safe CBR fallback)
//! - `MFCreateDXGISurfaceBuffer` Zero-Copy NV12 submission
//! - `MFT_MESSAGE_COMMAND_FLUSH` + async event drain + per-sample epoch verification
//!   so stale frames from a prior privacy/lock epoch are never emitted.

use super::{
    bitstream::{CodecHeaders, OutputCodec},
    media::{GpuEvents, MfRuntime, MftCandidate},
};
use crate::{
    gpu::Nv12TextureLease,
    mf_h264::{
        encoder_memory_error, read_output_sample, read_sequence_header,
        transform::{
            configure_low_latency_rate_control, update_codec_api_rates, LiveBitrate, SampleTimes,
        },
        LONGEST_STEP,
    },
    CaptureError,
};
use std::{
    collections::VecDeque,
    mem::ManuallyDrop,
    time::{Duration, Instant},
};
use windows::{
    core::{Interface, GUID, VARIANT},
    Win32::{
        Foundation::{E_INVALIDARG, E_NOTIMPL, SIZE},
        Media::MediaFoundation::*,
        System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER},
    },
};

fn failure(msg: &str) -> CaptureError {
    CaptureError::EncodeFailed(msg.into())
}

fn pair(a: u32, b: u32) -> u64 {
    (u64::from(a) << 32) | u64::from(b)
}

/// Custom `IMFSample` attribute tagging the privacy/session epoch on submitted frames.
const TAILNET_SAMPLE_EPOCH_ATTR: GUID = GUID::from_u128(0x9f3b_7c2e_8412_4e5a_9b6d_10a8_c7e3_4201);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GpuMftConfig {
    pub codec: OutputCodec,
    pub visible_width: u32,
    pub visible_height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    pub fps: u32,
    pub bitrate: u32,
}

impl GpuMftConfig {
    pub fn same_geometry(&self, other: &Self) -> bool {
        self.codec == other.codec
            && self.visible_width == other.visible_width
            && self.visible_height == other.visible_height
            && self.coded_width == other.coded_width
            && self.coded_height == other.coded_height
    }
}

/// Shuts the transform down the way it was created.
enum ActivationGuard {
    Activated(IMFActivate),
    Direct(Option<IMFShutdown>),
}

impl ActivationGuard {
    /// Whether dropping the guard ends a pending `GetEvent`, so the event
    /// thread can be joined.
    fn unblocks_events(&self) -> bool {
        !matches!(self, Self::Direct(None))
    }
}

impl Drop for ActivationGuard {
    fn drop(&mut self) {
        // SAFETY: Streaming calls have already ceased and transform has been flushed/detached.
        let _ = unsafe {
            match self {
                Self::Activated(activate) => activate.ShutdownObject(),
                Self::Direct(Some(shutdown)) => shutdown.Shutdown(),
                Self::Direct(None) => Ok(()),
            }
        };
    }
}

/// Activates the encoder, or creates it from its registered class when
/// `ActivateObject` refuses it with `E_INVALIDARG`. Windows can refuse every AMD
/// encoder that way while the driver still encodes. The D3D11 checks, the
/// adapter binding and the first IDR are verified the same way afterwards.
fn create_transform(
    candidate: &MftCandidate,
) -> Result<(IMFTransform, ActivationGuard), CaptureError> {
    // SAFETY: Fresh IMFActivate obtained from a per-session MFTEnum2 call.
    let refused = match unsafe { candidate.activate.ActivateObject::<IMFTransform>() } {
        Ok(mft) => return Ok((mft, ActivationGuard::Activated(candidate.activate.clone()))),
        Err(err) if err.code() == E_INVALIDARG => err,
        Err(err) => return Err(err.into()),
    };
    // SAFETY: The class ID comes from the enumerated hardware encoder, and
    // `MfRuntime` keeps the process MTA alive.
    let created = unsafe {
        candidate
            .activate
            .GetGUID(&MFT_TRANSFORM_CLSID_Attribute)
            .and_then(|clsid| {
                CoCreateInstance::<_, IMFTransform>(&clsid, None, CLSCTX_INPROC_SERVER)
            })
    };
    match created {
        Ok(mft) => {
            tracing::warn!(
                name = %candidate.friendly_name,
                "ActivateObject refused the encoder; created it directly"
            );
            let shutdown = mft.cast::<IMFShutdown>().ok();
            Ok((mft, ActivationGuard::Direct(shutdown)))
        }
        Err(err) => {
            tracing::debug!(%err, name = %candidate.friendly_name, "Direct encoder creation failed");
            let error = CaptureError::from(err);
            if encoder_memory_error(&error) {
                return Err(error);
            }
            Err(refused.into())
        }
    }
}

#[derive(Debug, PartialEq)]
enum Action {
    Read,
    Prime,
    Drain,
    Complete,
}

fn startup_action(first: bool, primed: usize, draining: bool, credits: u32) -> Option<Action> {
    if !first || draining || credits == 0 {
        return None;
    }
    Some(if primed < 2 {
        Action::Prime
    } else {
        Action::Drain
    })
}

fn build_media_type(
    mf: &MfRuntime,
    cfg: GpuMftConfig,
    encoded: bool,
) -> Result<IMFMediaType, CaptureError> {
    let ty = mf.media_type()?;
    let subtype = if encoded {
        match cfg.codec {
            OutputCodec::H264 => MFVideoFormat_H264,
            OutputCodec::Hevc => MFVideoFormat_HEVC,
        }
    } else {
        MFVideoFormat_NV12
    };
    // SAFETY: Setting standard MF video attributes on a freshly allocated IMFMediaType.
    unsafe {
        ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        ty.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        ty.SetUINT64(&MF_MT_FRAME_SIZE, pair(cfg.coded_width, cfg.coded_height))?;
        ty.SetUINT64(&MF_MT_FRAME_RATE, pair(cfg.fps.max(1), 1))?;
        ty.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        ty.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        ty.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        ty.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        ty.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        ty.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;

        if cfg.visible_width != cfg.coded_width || cfg.visible_height != cfg.coded_height {
            let aperture = MFVideoArea {
                OffsetX: MFOffset { fract: 0, value: 0 },
                OffsetY: MFOffset { fract: 0, value: 0 },
                Area: SIZE {
                    cx: cfg.visible_width as i32,
                    cy: cfg.visible_height as i32,
                },
            };
            let bytes = std::slice::from_raw_parts(
                (&aperture as *const MFVideoArea).cast::<u8>(),
                size_of::<MFVideoArea>(),
            );
            let _ = ty.SetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes);
        }

        if encoded {
            ty.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate)?;
            let profile = match cfg.codec {
                OutputCodec::H264 => eAVEncH264VProfile_Main.0 as u32,
                OutputCodec::Hevc => eAVEncH265VProfile_Main_420_8.0 as u32,
            };
            ty.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
        }
    }
    Ok(ty)
}

#[derive(Default)]
struct GpuSampleTimes {
    samples: SampleTimes,
    previous: Option<Duration>,
}

impl GpuSampleTimes {
    fn flush(&mut self) {
        // Discard the gap, but never reuse a timestamp on the same transform.
        self.previous = None;
    }

    /// Return timestamp and duration in 100 ns units. The last sample already
    /// advertised its duration, so a faster new rate cannot shorten that sample.
    fn next(&mut self, time: Option<Duration>, fps: u32) -> (i64, i64) {
        let duration = (10_000_000 / i64::from(fps.max(1))).max(1);
        let previous = std::mem::replace(&mut self.previous, time);
        let ts = match (previous, time) {
            (Some(before), Some(now)) => {
                let passed = now.saturating_sub(before).min(LONGEST_STEP);
                self.samples
                    .next((passed.as_nanos() / 100) as i64, duration)
            }
            _ => self.samples.next_fixed(duration),
        };
        (ts, duration)
    }
}

/// Active GPU Zero-Copy Media Foundation transform (H.264 or HEVC).
pub(crate) struct GpuMftTransform {
    mft: IMFTransform,
    codec_api: Option<ICodecAPI>,
    peak_vbr: bool,
    input_stream: u32,
    output_stream: u32,
    input_credits: u32,
    times: GpuSampleTimes,
    picture_time: Option<Duration>,
    first_frame_pending: bool,
    require_idr: bool,
    current_epoch: u64,
    in_flight_epochs: VecDeque<(i64, u64)>,
    headers: CodecHeaders,
    pub config: GpuMftConfig,
    bitrate: LiveBitrate,
    pub friendly_name: String,
    // Drop order: `events` stops/joins AFTER `_activation` shuts the MFT down
    // only if `_activation` drops first! Wait: Rust drops fields in DECLARATION order.
    // Declaring `_activation` BEFORE `events` ensures that shutdown unblocks
    // `IMFMediaEventGenerator::GetEvent` before `GpuEvents` joins its thread.
    _activation: ActivationGuard,
    events: Option<GpuEvents>,
}

impl GpuMftTransform {
    pub fn activate(
        mf: &MfRuntime,
        candidate: &MftCandidate,
        device_manager: &IMFDXGIDeviceManager,
        config: GpuMftConfig,
        initial_epoch: u64,
    ) -> Result<Self, CaptureError> {
        let (mft, activation) = create_transform(candidate)?;

        let mut inputs = [0u32];
        let mut outputs = [0u32];
        let mut event_gen = None;

        // SAFETY: Inspecting and configuring attributes on the newly activated MFT.
        unsafe {
            let attrs = mft.GetAttributes().map_err(|err| {
                CaptureError::EncodeFailed(format!("GPU MFT missing attributes: {err}"))
            })?;
            // Mandatory D3D11-aware gate per AMD LUID verification contract.
            let d3d11_aware = attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0);
            if d3d11_aware == 0 {
                return Err(failure("MFT is not MF_SA_D3D11_AWARE"));
            }
            if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                if !activation.unblocks_events() {
                    return Err(failure("asynchronous MFT cannot be shut down"));
                }
                event_gen = Some(mft.cast::<IMFMediaEventGenerator>()?);
            }
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);

            // Bind capture adapter's IMFDXGIDeviceManager to the MFT.
            mft.ProcessMessage(
                MFT_MESSAGE_SET_D3D_MANAGER,
                device_manager.as_raw() as usize,
            )
            .map_err(|err| {
                CaptureError::EncodeFailed(format!(
                    "MFT_MESSAGE_SET_D3D_MANAGER failed for {}: {err}",
                    candidate.friendly_name
                ))
            })?;

            if let Err(err) = mft.GetStreamIDs(&mut inputs, &mut outputs) {
                if err.code() != E_NOTIMPL {
                    return Err(err.into());
                }
            }
        }

        let codec_api = mft.cast::<ICodecAPI>().ok();
        let peak_vbr = codec_api
            .as_ref()
            .is_some_and(|api| configure_low_latency_rate_control(api, config.bitrate, config.fps));

        let (input_stream, output_stream) = (inputs[0], outputs[0]);
        let out_type = build_media_type(mf, config, true)?;
        let in_type = build_media_type(mf, config, false)?;

        // SAFETY: Set output type before input type (required by H.264/HEVC MFTs), then begin streaming.
        unsafe {
            mft.SetOutputType(output_stream, &out_type, 0)?;
            mft.SetInputType(input_stream, &in_type, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }

        let events = event_gen.map(GpuEvents::start).transpose()?;
        let mut this = Self {
            mft,
            codec_api,
            peak_vbr,
            input_stream,
            output_stream,
            input_credits: 0,
            times: GpuSampleTimes::default(),
            picture_time: None,
            first_frame_pending: true,
            require_idr: true,
            current_epoch: initial_epoch,
            in_flight_epochs: VecDeque::with_capacity(8),
            headers: CodecHeaders::new(config.codec),
            config,
            bitrate: LiveBitrate::new(config.bitrate, Instant::now()),
            friendly_name: candidate.friendly_name.clone(),
            _activation: activation,
            events,
        };
        this.refresh_headers()?;
        Ok(this)
    }

    pub fn is_peak_vbr(&self) -> bool {
        self.peak_vbr
    }

    pub(super) fn reset_elapsed(&mut self) {
        self.times.flush();
    }

    /// Flushes the MFT and drains pending async events on a privacy/lock epoch boundary,
    /// forcing a fresh IDR on the next frame and preventing cross-epoch leakage.
    pub fn flush_for_epoch(&mut self, new_epoch: u64) -> Result<(), CaptureError> {
        self.current_epoch = new_epoch;
        self.times.flush();
        self.in_flight_epochs.clear();
        self.input_credits = 0;
        self.require_idr = true;
        self.first_frame_pending = true;
        // SAFETY: Flushing the live MFT discards queued samples from the previous epoch.
        unsafe {
            self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
        }
        if let Some(events) = &self.events {
            let drained = events.drain_pending();
            if drained > 0 {
                tracing::debug!(
                    epoch = new_epoch,
                    drained,
                    codec = self.config.codec.as_str(),
                    "Drained stale GPU MFT async events after epoch flush"
                );
            }
        }
        // SAFETY: Restart streaming cleanly for the new epoch.
        unsafe {
            self.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        Ok(())
    }

    pub fn update_rates(&mut self, new_fps: u32, new_bitrate: u32) -> Result<(), CaptureError> {
        let new_fps = new_fps.max(1);
        if self.config.fps == new_fps && self.config.bitrate == new_bitrate {
            return Ok(());
        }
        let mut applied = self.codec_api.as_ref().is_some_and(|api| {
            update_codec_api_rates(
                api,
                self.bitrate.applied(),
                new_bitrate,
                self.config.fps,
                new_fps,
                self.peak_vbr,
            )
        });
        self.config.fps = new_fps;
        self.config.bitrate = new_bitrate;
        if !applied {
            // SAFETY: Best-effort output media-type update if live ICodecAPI update was rejected.
            let res = unsafe { self.mft.GetOutputCurrentType(self.output_stream) }.and_then(
                |ty| unsafe {
                    ty.SetUINT32(&MF_MT_AVG_BITRATE, new_bitrate)?;
                    ty.SetUINT64(&MF_MT_FRAME_RATE, pair(new_fps, 1))?;
                    self.mft.SetOutputType(self.output_stream, &ty, 0)
                },
            );
            if res.is_ok() {
                applied = true;
                self.refresh_headers()?;
            }
        }
        self.bitrate.record(new_bitrate, applied);
        Ok(())
    }

    pub fn needs_restart(&self) -> bool {
        self.bitrate.needs_new_encoder(Instant::now())
    }

    pub fn postpone_restart(&mut self) {
        self.bitrate.postpone(Instant::now());
    }

    /// Encodes one GPU NV12 texture lease with zero CPU readback.
    ///
    /// Automatically flushes the MFT if `epoch > self.current_epoch`.
    /// Rejects older epochs, mismatched lease epochs, and any output sample
    /// whose recorded epoch does not match `epoch`.
    pub fn encode_nv12(
        &mut self,
        mf: &MfRuntime,
        lease: &Nv12TextureLease,
        epoch: u64,
        force_idr: bool,
        time: Option<Duration>,
    ) -> Result<(Vec<u8>, bool), CaptureError> {
        if epoch < self.current_epoch {
            return Err(CaptureError::StaleEpoch {
                frame_epoch: epoch,
                current_epoch: self.current_epoch,
            });
        }
        if lease.epoch() != epoch {
            return Err(CaptureError::StaleEpoch {
                frame_epoch: lease.epoch(),
                current_epoch: epoch,
            });
        }
        if epoch > self.current_epoch {
            self.flush_for_epoch(epoch)?;
        }
        // Priming and IDR retries submit the same picture. Count its elapsed time once.
        self.picture_time = time;
        let deadline = Instant::now() + Duration::from_millis(1200);
        let require_idr = std::mem::take(&mut self.require_idr) || force_idr;

        for _ in 0..2 {
            let first = self.first_frame_pending;
            self.submit_dxgi(mf, lease, epoch, require_idr, deadline)?;
            let raw = self.receive(mf, lease, epoch, first, deadline)?;
            self.first_frame_pending = false;
            if require_idr {
                self.refresh_headers()?;
            }
            let (normalized, is_idr) = self.headers.packet(&raw, false)?;
            if !require_idr || is_idr {
                return Ok((normalized, is_idr));
            }
        }
        self.require_idr = true;
        Err(failure("GPU MFT ignored repeated IDR requests"))
    }

    fn refresh_headers(&mut self) -> Result<(), CaptureError> {
        read_sequence_header(&self.mft, self.output_stream, |bytes| {
            self.headers.sequence(bytes)
        })
    }

    fn wait_input(&mut self, deadline: Instant) -> Result<(), CaptureError> {
        if self.events.is_none() {
            return Ok(());
        }
        while self.input_credits == 0 {
            let kind = self
                .events
                .as_ref()
                .expect("checked above")
                .until(deadline)?
                .ok_or_else(|| failure("GPU MFT input timed out"))?;
            if kind == METransformNeedInput.0 as u32 {
                self.input_credits += 1;
            } else if kind == METransformHaveOutput.0 as u32 {
                // Drain unexpected/stale output rather than leaking cross-epoch pictures.
                self.discard_stale_output()?;
            }
        }
        self.input_credits -= 1;
        Ok(())
    }

    fn discard_stale_output(&mut self) -> Result<(), CaptureError> {
        let mut output = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: self.output_stream,
            pSample: ManuallyDrop::new(None),
            ..Default::default()
        }];
        let mut status = 0u32;
        // SAFETY: Best-effort discard of a single unexpected output sample.
        unsafe {
            let _ = self.mft.ProcessOutput(0, &mut output, &mut status);
            drop(ManuallyDrop::take(&mut output[0].pEvents));
            drop(ManuallyDrop::take(&mut output[0].pSample));
        }
        Ok(())
    }

    fn wait_output(
        &mut self,
        deadline: Instant,
        draining: bool,
        first: bool,
        primed: usize,
    ) -> Result<Action, CaptureError> {
        let Some(events) = &self.events else {
            return Ok(Action::Read);
        };
        let grace = Instant::now() + Duration::from_millis(16);
        loop {
            let startup = startup_action(first, primed, draining, self.input_credits);
            let until = if startup.is_some() {
                grace.min(deadline)
            } else {
                deadline
            };
            let Some(kind) = events.until(until)? else {
                return startup
                    .filter(|_| until < deadline)
                    .ok_or_else(|| failure("GPU MFT output timed out"));
            };
            if kind == METransformHaveOutput.0 as u32 {
                return Ok(Action::Read);
            }
            if kind == METransformNeedInput.0 as u32 {
                self.input_credits = self.input_credits.saturating_add(1);
            } else if draining && kind == METransformDrainComplete.0 as u32 {
                return Ok(Action::Complete);
            }
        }
    }

    fn output_sample(&self, mf: &MfRuntime) -> Result<Option<IMFSample>, CaptureError> {
        // SAFETY: Output stream ID was negotiated on this transform.
        let info = unsafe { self.mft.GetOutputStreamInfo(self.output_stream)? };
        let provided =
            (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
        if info.dwFlags & provided != 0 {
            return Ok(None);
        }
        if info.cbSize as usize > tailnet_desk_protocol::MAX_FRAME_PAYLOAD_BYTES {
            return Err(failure("GPU MFT output buffer exceeds protocol limit"));
        }
        Ok(Some(
            mf.aligned_sample(info.cbSize.max(4096), info.cbAlignment)?,
        ))
    }

    fn submit_dxgi(
        &mut self,
        mf: &MfRuntime,
        lease: &Nv12TextureLease,
        epoch: u64,
        force_idr: bool,
        deadline: Instant,
    ) -> Result<(), CaptureError> {
        self.wait_input(deadline)?;
        let fallback_len = self
            .config
            .coded_width
            .saturating_mul(self.config.coded_height)
            .saturating_mul(3)
            / 2;
        let sample = mf.create_dxgi_sample(lease.texture(), fallback_len)?;
        let (ts, duration) = self.times.next(self.picture_time, self.config.fps);
        let first = self.first_frame_pending;

        // SAFETY: Sample wraps our leased NV12 D3D11 texture with epoch & timestamp metadata.
        unsafe {
            if force_idr && !first {
                if let Some(api) = &self.codec_api {
                    let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
                }
            }
            let _ = sample.SetUINT64(&TAILNET_SAMPLE_EPOCH_ATTR, epoch);
            sample.SetSampleTime(ts)?;
            sample.SetSampleDuration(duration)?;
            self.mft.ProcessInput(self.input_stream, &sample, 0)?;
        }
        if self.in_flight_epochs.len() >= 16 {
            self.in_flight_epochs.pop_front();
        }
        self.in_flight_epochs.push_back((ts, epoch));
        Ok(())
    }

    fn sample_matches_epoch(&mut self, sample: &IMFSample, expected_epoch: u64) -> bool {
        // 1. Check direct custom attribute if the MFT propagated it.
        // SAFETY: Optional attribute lookup on completed output sample.
        if let Ok(attr_epoch) = unsafe { sample.GetUINT64(&TAILNET_SAMPLE_EPOCH_ATTR) } {
            return attr_epoch == expected_epoch;
        }
        // 2. Match sample timestamp against our submitted `(ts, epoch)` FIFO.
        // SAFETY: Standard timestamp lookup on completed output sample.
        if let Ok(ts) = unsafe { sample.GetSampleTime() } {
            if let Some(pos) = self.in_flight_epochs.iter().position(|&(t, _)| t == ts) {
                let (_, recorded_epoch) = self.in_flight_epochs.remove(pos).unwrap();
                return recorded_epoch == expected_epoch;
            }
            // If `in_flight_epochs` was cleared on an epoch flush, any sample with an
            // untracked timestamp belongs to an older epoch and must be discarded.
            return false;
        }
        // Fallback: if neither attribute nor timestamp exists, accept only when we have
        // an in-flight entry for the current epoch.
        self.in_flight_epochs
            .pop_front()
            .is_some_and(|(_, recorded)| recorded == expected_epoch)
    }

    fn receive(
        &mut self,
        mf: &MfRuntime,
        lease: &Nv12TextureLease,
        epoch: u64,
        first: bool,
        deadline: Instant,
    ) -> Result<Vec<u8>, CaptureError> {
        let mut draining = false;
        let mut drained_picture = None;
        let mut primed = 0usize;
        let expected_subtype = match self.config.codec {
            OutputCodec::H264 => MFVideoFormat_H264,
            OutputCodec::Hevc => MFVideoFormat_HEVC,
        };

        for _ in 0..16 {
            match self.wait_output(deadline, draining, first, primed)? {
                Action::Prime => {
                    self.submit_dxgi(mf, lease, epoch, true, deadline)?;
                    primed += 1;
                    continue;
                }
                Action::Drain => {
                    // SAFETY: Requesting MFT drain during startup priming.
                    unsafe { self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)? };
                    draining = true;
                    continue;
                }
                Action::Complete => {
                    self.input_credits = 0;
                    // SAFETY: Restart streaming after drain completion.
                    unsafe {
                        self.mft
                            .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
                    }
                    return drained_picture
                        .ok_or_else(|| failure("GPU MFT drained without output"));
                }
                Action::Read => {}
            }

            let mut output = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.output_stream,
                pSample: ManuallyDrop::new(self.output_sample(mf)?),
                ..Default::default()
            }];
            let mut status = 0u32;
            // SAFETY: Single output stream buffer; both COM references taken once on all paths.
            let (result, sample) = unsafe {
                let res = self.mft.ProcessOutput(0, &mut output, &mut status);
                drop(ManuallyDrop::take(&mut output[0].pEvents));
                (res, ManuallyDrop::take(&mut output[0].pSample))
            };

            match result {
                Ok(()) => {
                    if let Some(sample) = sample {
                        if !self.sample_matches_epoch(&sample, epoch) {
                            tracing::debug!(
                                epoch,
                                codec = self.config.codec.as_str(),
                                "Discarded cross-epoch GPU MFT output sample"
                            );
                            continue;
                        }
                        if primed > 0 && !draining {
                            // SAFETY: Drain duplicate startup prime copies so they never shift PTS.
                            unsafe { self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)? };
                            draining = true;
                        }
                        if drained_picture.is_some() {
                            if primed == 0 {
                                return Err(failure(
                                    "unexpected extra GPU MFT output while draining",
                                ));
                            }
                            self.require_idr = true;
                            continue;
                        }
                        let bytes = read_output_sample(&sample)?;
                        if !draining {
                            return Ok(bytes);
                        }
                        drained_picture = Some(bytes);
                    }
                }
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // SAFETY: Renegotiate matching output subtype advertised by the same MFT.
                    unsafe {
                        let ty = self.mft.GetOutputAvailableType(self.output_stream, 0)?;
                        if ty.GetGUID(&MF_MT_SUBTYPE)? != expected_subtype {
                            return Err(failure("unexpected GPU MFT output subtype change"));
                        }
                        ty.SetUINT32(&MF_MT_AVG_BITRATE, self.config.bitrate)?;
                        ty.SetUINT64(&MF_MT_FRAME_RATE, pair(self.config.fps.max(1), 1))?;
                        self.mft.SetOutputType(self.output_stream, &ty, 0)?;
                    }
                    self.bitrate.record(self.config.bitrate, true);
                    self.refresh_headers()?;
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    if draining && self.events.is_none() {
                        return drained_picture
                            .ok_or_else(|| failure("GPU MFT drained without output"));
                    }
                    if self.events.is_none() {
                        // SAFETY: Synchronous MFT drain fallback.
                        unsafe { self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)? };
                        draining = true;
                    }
                }
                Err(err) => return Err(err.into()),
            }
        }
        Err(failure("GPU MFT did not produce a complete picture"))
    }
}

impl Drop for GpuMftTransform {
    fn drop(&mut self) {
        // SAFETY: Flush and end streaming before `_activation` shuts the MFT down.
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }
}

#[cfg(test)]
mod gpu_sample_times {
    use super::{Duration, GpuSampleTimes};

    #[test]
    fn busy_host_stalls_and_repeated_submissions() {
        let mut times = GpuSampleTimes::default();
        let mut submit = |ms| times.next(Some(Duration::from_millis(ms)), 20);
        assert_eq!(submit(1000), (0, 500_000));
        assert_eq!(submit(1200), (2_000_000, 500_000));
        // A retry or a frozen network clock advances only one nominal sample.
        assert_eq!(submit(1200), (2_500_000, 500_000));
        assert_eq!(submit(1400), (4_000_000, 500_000));
        assert_eq!(submit(9000), (9_000_000, 500_000));
        assert_eq!(submit(9050), (9_500_000, 500_000));
    }

    #[test]
    fn flush_keeps_unique_timestamps_but_restart_starts_at_zero() {
        let mut times = GpuSampleTimes::default();
        let start = Some(Duration::ZERO);
        assert_eq!(times.next(start, 10), (0, 1_000_000));
        assert_eq!(times.next(start, 10), (1_000_000, 1_000_000));
        times.flush();
        let later = Some(Duration::from_secs(90));
        assert_eq!(times.next(later, 10), (2_000_000, 1_000_000));
        let next = Some(Duration::from_millis(90_250));
        assert_eq!(times.next(next, 10), (4_500_000, 1_000_000));
        let mut restarted = GpuSampleTimes::default();
        assert_eq!(restarted.next(next, 10), (0, 1_000_000));
    }

    #[test]
    fn rate_changes_preserve_the_previous_sample_duration() {
        for time in [None, Some(Duration::ZERO)] {
            let mut times = GpuSampleTimes::default();
            assert_eq!(times.next(time, 60), (0, 166_666));
            assert_eq!(times.next(time, 10), (166_666, 1_000_000));
            assert_eq!(times.next(time, 60), (1_166_666, 166_666));
            assert_eq!(times.next(time, 60), (1_333_332, 166_666));
        }
    }
}
