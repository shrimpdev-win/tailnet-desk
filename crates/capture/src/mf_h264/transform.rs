use super::{
    bitstream::Headers,
    failure,
    media::{self, Media},
    Format, Result,
};
use crate::{memory::Pressure, CaptureError};
use std::{
    mem::ManuallyDrop,
    time::{Duration, Instant},
};
use windows::{
    core::{Interface, VARIANT},
    Win32::{Foundation::E_NOTIMPL, Media::MediaFoundation::*},
};

fn pair(a: u32, b: u32) -> u64 {
    (u64::from(a) << 32) | u64::from(b)
}

/// Peak bitrate cap for `PeakConstrainedVBR` (1.5x mean bitrate, capped at 60 Mbps).
pub(crate) fn peak_max_bitrate(mean_bitrate: u32) -> u32 {
    ((u64::from(mean_bitrate) * 3) / 2).clamp(u64::from(mean_bitrate), 60_000_000) as u32
}

/// Compact VBV buffer (~250ms of mean bitrate, clamped to 64 KiB..2 MiB) to avoid
/// CBR-style filler bloat while preserving low-latency IDR headroom.
pub(crate) fn small_vbv_buffer_bytes(mean_bitrate: u32) -> u32 {
    (u64::from(mean_bitrate) / 32).clamp(64 * 1024, 2 * 1024 * 1024) as u32
}

/// Configures low-latency, B-frame-free `PeakConstrainedVBR` rate control on an
/// `ICodecAPI` instance, falling back cleanly to `CBR` if the driver rejects VBR.
/// Returns `true` when `PeakConstrainedVBR` was accepted.
pub(crate) fn configure_low_latency_rate_control(api: &ICodecAPI, bitrate: u32, fps: u32) -> bool {
    let max_bitrate = peak_max_bitrate(bitrate);
    let vbv_bytes = small_vbv_buffer_bytes(bitrate);
    let gop = fps.max(1).saturating_mul(2);
    // SAFETY: Every VARIANT is initialized with the documented ICodecAPI scalar type
    // and borrowed solely for the duration of SetValue.
    unsafe {
        let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
        let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32));
        let vbr_ok = api
            .SetValue(
                &CODECAPI_AVEncCommonRateControlMode,
                &VARIANT::from(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32),
            )
            .is_ok();
        if vbr_ok {
            let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bitrate));
            let _ = api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &VARIANT::from(max_bitrate));
            let _ = api.SetValue(&CODECAPI_AVEncCommonBufferSize, &VARIANT::from(vbv_bytes));
        } else {
            let _ = api.SetValue(
                &CODECAPI_AVEncCommonRateControlMode,
                &VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
            );
            let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bitrate));
            let _ = api.SetValue(&CODECAPI_AVEncCommonBufferSize, &VARIANT::from(vbv_bytes));
        }
        let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(gop));
        vbr_ok
    }
}

pub(crate) fn update_codec_api_rates(
    api: &ICodecAPI,
    old_bitrate: u32,
    new_bitrate: u32,
    old_fps: u32,
    new_fps: u32,
    peak_vbr: bool,
) -> bool {
    // SAFETY: All VARIANT values are UINT32 controls borrowed only by SetValue.
    unsafe {
        let applied = if old_bitrate == new_bitrate {
            true
        } else {
            let mean_ok = api
                .SetValue(
                    &CODECAPI_AVEncCommonMeanBitRate,
                    &VARIANT::from(new_bitrate),
                )
                .is_ok();
            if peak_vbr {
                let _ = api.SetValue(
                    &CODECAPI_AVEncCommonMaxBitRate,
                    &VARIANT::from(peak_max_bitrate(new_bitrate)),
                );
            }
            let _ = api.SetValue(
                &CODECAPI_AVEncCommonBufferSize,
                &VARIANT::from(small_vbv_buffer_bytes(new_bitrate)),
            );
            mean_ok
        };
        if old_fps != new_fps {
            let _ = api.SetValue(
                &CODECAPI_AVEncMPVGOPSize,
                &VARIANT::from(new_fps.max(1).saturating_mul(2)),
            );
        }
        applied
    }
}

/// How long an encoder runs before a refused bitrate may replace it.
const RATE_RESTART_GAP: Duration = Duration::from_secs(5);
/// How often that is tried for one bitrate if the encoder cannot be replaced.
const RATE_RESTARTS: u32 = 3;

/// The bitrate that the driver works with, next to the one asked for.
pub(crate) struct LiveBitrate {
    applied: u32,
    wanted: u32,
    since: Instant,
    postponed: u32,
}

impl LiveBitrate {
    pub(crate) fn new(bitrate: u32, now: Instant) -> Self {
        Self {
            applied: bitrate,
            wanted: bitrate,
            since: now,
            postponed: 0,
        }
    }

    pub(crate) fn applied(&self) -> u32 {
        self.applied
    }

    pub(crate) fn record(&mut self, wanted: u32, accepted: bool) {
        if self.wanted != wanted {
            self.postponed = 0;
        }
        self.wanted = wanted;
        if accepted {
            self.applied = wanted;
        }
    }

    /// Only a new encoder can use the bitrate that the driver refused.
    pub(crate) fn needs_new_encoder(&self, now: Instant) -> bool {
        self.applied != self.wanted
            && self.postponed < RATE_RESTARTS
            && now.duration_since(self.since) >= RATE_RESTART_GAP
    }

    /// The encoder could not be replaced now and goes on for the same time again, or until
    /// it is to use another bitrate.
    pub(crate) fn postpone(&mut self, now: Instant) {
        self.since = now;
        self.postponed += 1;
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

fn verified_picture(
    require_idr: bool,
    mut encode: impl FnMut() -> Result<(Vec<u8>, bool)>,
) -> Result<(Vec<u8>, bool)> {
    // Some drivers apply ForceKeyFrame one input late. Never forward a predicted
    // frame in place of a required IDR, even when switching from lossless tiles.
    for _ in 0..2 {
        let (packet, idr) = encode()?;
        if !require_idr || idr {
            return Ok((packet, idr));
        }
    }
    Err(failure("MFT ignored repeated IDR requests"))
}

fn input_capacity(nv12: u32, requested: u32, pressure: Pressure) -> Result<u32> {
    if requested > 256 * 1024 * 1024 {
        return Err(failure("excessive MFT input capacity"));
    }
    // One full 8K NV12 input fits in 64 MiB. Some MFTs ask for BGRA-sized
    // buffers instead and can retain multiple samples while priming.
    let bytes = nv12.max(requested);
    if pressure.is_critical() && bytes > 64 * 1024 * 1024 {
        return Err(CaptureError::MemoryPressure);
    }
    Ok(bytes)
}

#[test]
fn memory_pressure_limits_oversized_native_samples_until_recovery() {
    let nv12 = 8192 * 4320 * 3 / 2;
    let bgra = 8192 * 4320 * 4;
    assert_eq!(input_capacity(nv12, 0, Pressure::Low).unwrap(), nv12);
    assert!(matches!(
        input_capacity(nv12, bgra, Pressure::Critical),
        Err(CaptureError::MemoryPressure)
    ));
    assert_eq!(input_capacity(nv12, bgra, Pressure::Low).unwrap(), bgra);
    assert_eq!(input_capacity(nv12, bgra, Pressure::Normal).unwrap(), bgra);
    assert!(matches!(
        input_capacity(nv12, u32::MAX, Pressure::Low),
        Err(CaptureError::EncodeFailed(_))
    ));
}

fn media_type(mf: &Media, format: Format, encoded: bool) -> Result<IMFMediaType> {
    let ty = mf.media_type()?;
    let Format {
        width,
        height,
        fps,
        bitrate,
    } = format;
    // SAFETY: Newly created media type. The packed ratios and sizes follow MF's UINT64 layout.
    unsafe {
        ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        ty.SetGUID(
            &MF_MT_SUBTYPE,
            if encoded {
                &MFVideoFormat_H264
            } else {
                &MFVideoFormat_NV12
            },
        )?;
        ty.SetUINT64(&MF_MT_FRAME_SIZE, pair(width, height))?;
        ty.SetUINT64(&MF_MT_FRAME_RATE, pair(fps, 1))?;
        ty.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        ty.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        ty.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        ty.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        ty.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        ty.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        if encoded {
            ty.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            ty.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;
        } else {
            ty.SetUINT32(&MF_MT_DEFAULT_STRIDE, width)?;
            ty.SetUINT32(&MF_MT_SAMPLE_SIZE, width * height * 3 / 2)?;
            ty.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
            ty.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        }
    }
    Ok(ty)
}

struct Activation(IMFActivate);
impl Drop for Activation {
    fn drop(&mut self) {
        #[cfg(test)]
        super::live_stage("calling ShutdownObject");
        // SAFETY: The activation object remains alive until all streaming calls finish.
        let _ = unsafe { self.0.ShutdownObject() };
        #[cfg(test)]
        super::live_stage("ShutdownObject returned");
    }
}

/// When each picture is shown, in units of 100 ns. The bitrate counts by these times and not
/// by the number of pictures.
#[derive(Default)]
pub(crate) struct SampleTimes {
    last: Option<i64>,
    previous_duration: i64,
    /// How far they are ahead of the clock, because two pictures came close together.
    ahead: i64,
}

impl SampleTimes {
    /// Keep timestamps unique across a flush without carrying over clock drift.
    pub(crate) fn next_fixed(&mut self, duration: i64) -> i64 {
        self.ahead = 0;
        self.next(self.previous_duration, duration)
    }

    /// The previous sample's advertised duration sets the minimum step across FPS changes.
    pub(crate) fn next(&mut self, passed: i64, duration: i64) -> i64 {
        let usual = std::mem::replace(&mut self.previous_duration, duration);
        let Some(last) = self.last else {
            self.last = Some(0);
            return 0;
        };
        let due = passed.saturating_sub(self.ahead);
        let step = due.max(usual);
        self.ahead = step.saturating_sub(due).min(usual);
        let time = last.saturating_add(step);
        self.last = Some(time);
        time
    }
}

#[cfg(test)]
#[test]
fn sample_times_follow_the_clock_of_a_busy_pc() {
    let times = |passed: &[i64]| -> Vec<i64> {
        let mut times = SampleTimes::default();
        passed.iter().map(|ms| times.next(*ms, 16)).collect()
    };
    assert_eq!(times(&[0, 500, 500, 500]), [0, 500, 1000, 1500]);
    // At the asked rate, or if the clock stands still because of the network.
    assert_eq!(times(&[0, 16, 16, 16]), [0, 16, 32, 48]);
    assert_eq!(times(&[0, 0, 0, 0]), [0, 16, 32, 48]);
    // Uneven pictures do not add up: 990 ms have passed, and the last one came early.
    let uneven: Vec<i64> = [25, 8].repeat(30);
    assert_eq!(times(&[&[0], &uneven[..]].concat())[60], 990 + 8);
    // A slow network before is no debt that takes long to pay.
    let mut late = vec![0; 100];
    late.push(500);
    let late = times(&late);
    assert_eq!(late[100] - late[99], 500 - 16);
    // The rate that is asked for can change.
    let mut changed = SampleTimes::default();
    changed.next(0, 100);
    assert_eq!([changed.next(100, 100), changed.next(100, 16)], [100, 200]);
}

#[cfg(test)]
#[test]
fn sample_times_respect_advertised_duration_across_fps_changes() {
    let slow = 10_000_000 / 10;
    let fast = 10_000_000 / 60;
    for passed in [0, fast] {
        let mut times = SampleTimes::default();
        assert_eq!(times.next(0, slow), 0);
        assert_eq!(times.next(passed, fast), slow);
        assert_eq!(times.next(0, slow), slow + fast);
        assert_eq!(times.next(0, fast), 2 * slow + fast);
    }
}

pub(super) struct Transform {
    mft: IMFTransform,
    codec: Option<ICodecAPI>,
    peak_vbr: bool,
    input: u32,
    output: u32,
    input_credits: u32,
    times: SampleTimes,
    require_idr: bool,
    headers: Headers,
    pub format: Format,
    bitrate: LiveBitrate,
    // Shut down the generator before joining its blocking event thread.
    _activation: Activation,
    events: Option<media::Events>,
}

impl Transform {
    pub(super) fn new(
        mf: &Media,
        candidate: &super::Candidate,
        job: &mut super::Request,
    ) -> Result<Self> {
        let object = &candidate.object;
        let format = job.format;
        // SAFETY: The enumerated H.264 encoder is activated in this worker's MTA.
        let activate = || unsafe { object.ActivateObject::<IMFTransform>() };
        let mft = if candidate.hardware && job.startup == super::Startup::Cold {
            job.activate(&candidate.failed, activate)?
        } else {
            activate()?
        };
        let activation = Activation(object.clone());
        if job.startup == super::Startup::Superseded {
            return Err(failure("H.264 activation superseded"));
        }
        #[cfg(test)]
        super::live_stage("ActivateObject succeeded, configuring transform");
        let mut inputs = [0];
        let mut outputs = [0];
        let mut events = None;
        // SAFETY: Attributes and stream ID slots are local to this transform and worker.
        unsafe {
            if let Ok(attrs) = mft.GetAttributes() {
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                    events = Some(mft.cast()?);
                }
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            if let Err(e) = mft.GetStreamIDs(&mut inputs, &mut outputs) {
                if e.code() != E_NOTIMPL {
                    return Err(e.into());
                }
            }
        }
        let codec = mft.cast::<ICodecAPI>().ok();
        let peak_vbr = codec
            .as_ref()
            .is_some_and(|api| configure_low_latency_rate_control(api, format.bitrate, format.fps));
        let (input, output) = (inputs[0], outputs[0]);
        let out_type = media_type(mf, format, true)?;
        let in_type = media_type(mf, format, false)?;
        // SAFETY: Both media types are held for negotiation. H.264 requires output first.
        unsafe {
            mft.SetOutputType(output, &out_type, 0)?;
            mft.SetInputType(input, &in_type, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        let mut this = Self {
            mft,
            events: events.map(media::Events::start).transpose()?,
            codec,
            peak_vbr,
            input,
            output,
            input_credits: 0,
            times: SampleTimes::default(),
            require_idr: true,
            headers: Headers::default(),
            format,
            bitrate: LiveBitrate::new(format.bitrate, Instant::now()),
            _activation: activation,
        };
        this.refresh_headers()?;
        Ok(this)
    }

    fn refresh_headers(&mut self) -> Result<()> {
        media::read_sequence_header(&self.mft, self.output, |bytes| self.headers.sequence(bytes))
    }

    pub(super) fn update_rates(&mut self, format: Format) -> Result<()> {
        if self.format == format {
            return Ok(());
        }
        debug_assert_eq!(self.format.size(), format.size());
        // The new FPS applies to the next sample's duration.
        // A driver may not allow changes to the live output type.
        let mut applied = false;
        if let Some(api) = &self.codec {
            applied = update_codec_api_rates(
                api,
                self.bitrate.applied(),
                format.bitrate,
                self.format.fps,
                format.fps,
                self.peak_vbr,
            );
        }
        // CodecAPI updates GOP length, not the nominal frame rate used for rate control.
        let fps_changed = self.format.fps != format.fps;
        self.format = format;
        if !applied || fps_changed {
            // SAFETY: Negotiate a copy of the current output type on the same stream.
            let result = unsafe { self.mft.GetOutputCurrentType(self.output) }
                .and_then(|ty| self.set_rates(&ty));
            if let Err(e) = result {
                tracing::debug!(%e, "MFT declined the live output type change");
            } else {
                applied = true;
                self.require_idr |= fps_changed;
                self.refresh_headers()?;
            }
        }
        self.bitrate.record(format.bitrate, applied);
        Ok(())
    }

    pub(super) fn needs_restart(&self) -> bool {
        self.bitrate.needs_new_encoder(Instant::now())
    }

    fn set_rates(&self, ty: &IMFMediaType) -> windows::core::Result<()> {
        // SAFETY: Both attributes use the negotiated H.264 media type layout.
        unsafe {
            ty.SetUINT32(&MF_MT_AVG_BITRATE, self.format.bitrate)?;
            ty.SetUINT64(&MF_MT_FRAME_RATE, pair(self.format.fps, 1))?;
            self.mft.SetOutputType(self.output, ty, 0)
        }
    }

    fn wait_input(&mut self, deadline: Instant) -> Result<()> {
        let Some(events) = &self.events else {
            return Ok(());
        };
        while self.input_credits == 0 {
            let kind = events
                .until(deadline)?
                .ok_or_else(|| failure("MFT input timed out"))?;
            if kind == METransformNeedInput.0 as u32 {
                self.input_credits += 1;
            } else if kind == METransformHaveOutput.0 as u32 {
                return Err(failure("MFT produced a stale picture"));
            }
        }
        self.input_credits -= 1;
        Ok(())
    }

    fn wait_output(
        &mut self,
        deadline: Instant,
        draining: bool,
        first: bool,
        primed: usize,
    ) -> Result<Action> {
        let Some(events) = &self.events else {
            return Ok(Action::Read);
        };
        // NeedInput is speculative. Only startup may need duplicate inputs.
        // During steady encoding wait for HaveOutput up to the picture deadline;
        // draining because another input is allowed resets a healthy, busy MFT.
        let grace = Instant::now() + Duration::from_millis(12);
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
                    .ok_or_else(|| failure("MFT output timed out"));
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

    fn drain(&self) -> Result<()> {
        // SAFETY: The drain command has no stream parameter. No input is
        // submitted until the pending pictures have been consumed.
        unsafe { self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)? };
        Ok(())
    }

    fn output_sample(&self, mf: &Media) -> Result<Option<IMFSample>> {
        // SAFETY: The output stream ID belongs to the negotiated encoder.
        let info = unsafe { self.mft.GetOutputStreamInfo(self.output)? };
        let provided =
            (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
        if info.dwFlags & provided != 0 {
            return Ok(None);
        }
        if info.cbSize as usize > tailnet_desk_protocol::MAX_FRAME_PAYLOAD_BYTES {
            return Err(failure("MFT buffer exceeds packet limit"));
        }
        Ok(Some(mf.sample(info.cbSize.max(4096), info.cbAlignment)?))
    }

    fn receive(
        &mut self,
        mf: &Media,
        nv12: &[u8],
        first: bool,
        deadline: Instant,
    ) -> Result<Vec<u8>> {
        let mut draining = false;
        let mut drained_picture = None;
        let mut primed = 0;
        for _ in 0..12 {
            match self.wait_output(deadline, draining, first, primed)? {
                Action::Prime => {
                    self.submit(mf, nv12, true, Duration::ZERO, deadline)?;
                    primed += 1;
                    continue;
                }
                Action::Drain => {
                    self.drain()?;
                    draining = true;
                    continue;
                }
                Action::Complete => {
                    self.input_credits = 0;
                    // SAFETY: DrainComplete ends the previous input cycle.
                    unsafe {
                        self.mft
                            .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?
                    };
                    return drained_picture.ok_or_else(|| failure("MFT drained without output"));
                }
                Action::Read => {}
            }
            let mut output = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.output,
                pSample: ManuallyDrop::new(self.output_sample(mf)?),
                ..Default::default()
            }];
            let mut status = 0;
            // SAFETY: One output buffer for one stream. Take both COM references once on every HRESULT.
            let (result, sample) = unsafe {
                let result = self.mft.ProcessOutput(0, &mut output, &mut status);
                drop(ManuallyDrop::take(&mut output[0].pEvents));
                (result, ManuallyDrop::take(&mut output[0].pSample))
            };
            match result {
                Ok(()) => {
                    if let Some(sample) = sample {
                        if primed > 0 && !draining {
                            // Do not label a warm-up copy as the next captured frame.
                            self.drain()?;
                            draining = true;
                        }
                        if drained_picture.is_some() {
                            if primed == 0 {
                                return Err(failure("unexpected extra picture while draining"));
                            }
                            // Later pictures may reference a discarded duplicate.
                            self.require_idr = true;
                            continue;
                        }
                        let bytes = media::read_output_sample(&sample)?;
                        if !draining {
                            return Ok(bytes);
                        }
                        drained_picture = Some(bytes);
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // SAFETY: Renegotiate only an H.264 media type advertised by the same MFT.
                    unsafe {
                        let ty = self.mft.GetOutputAvailableType(self.output, 0)?;
                        if ty.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_H264 {
                            return Err(failure("unexpected MFT format change"));
                        }
                        self.set_rates(&ty)?;
                    }
                    self.bitrate.record(self.format.bitrate, true);
                    self.refresh_headers()?;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    // A synchronous encoder can delay its first picture. Drain it rather than
                    // attributing that output to a later RawFrame's sequence.
                    if draining && self.events.is_none() {
                        return drained_picture
                            .ok_or_else(|| failure("MFT drained without output"));
                    }
                    if self.events.is_none() {
                        self.drain()?;
                        draining = true;
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(failure("MFT did not produce a complete picture"))
    }

    /// `passed`: since the picture before.
    fn submit(
        &mut self,
        mf: &Media,
        nv12: &[u8],
        force: bool,
        passed: Duration,
        deadline: Instant,
    ) -> Result<()> {
        self.wait_input(deadline)?;
        let mut info = MFT_INPUT_STREAM_INFO::default();
        // SAFETY: info is writable and the input stream is configured for NV12.
        unsafe { self.mft.GetInputStreamInfo(self.input, &mut info)? };
        let size = nv12.len() as u32;
        // Some AMD MFTs request a BGRA-sized allocation even for a negotiated NV12 input.
        // Capacity follows cbSize, while SetCurrentLength reports only valid NV12 bytes.
        let capacity = input_capacity(size, info.cbSize, crate::memory::pressure())?;
        let sample = mf.sample(capacity, info.cbAlignment)?;
        // SAFETY: Media::sample attaches one buffer at index zero.
        let buffer = unsafe { sample.GetBufferByIndex(0)? };
        media::write_buffer(&buffer, nv12)?;
        let duration = 10_000_000 / i64::from(self.format.fps);
        let first = self.times.last.is_none();
        let passed = i64::try_from(passed.as_nanos() / 100).unwrap_or(i64::MAX);
        let time = self.times.next(passed, duration);
        // SAFETY: Input memory is unlocked and owned by the sample; the MFT retains it if needed.
        unsafe {
            if force && !first {
                if let Some(api) = &self.codec {
                    let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
                }
            }
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(duration)?;
            self.mft.ProcessInput(self.input, &sample, 0)?;
        }
        Ok(())
    }

    pub fn encode(
        &mut self,
        mf: &Media,
        nv12: &[u8],
        force: bool,
        mut passed: Duration,
    ) -> Result<(Vec<u8>, bool)> {
        let deadline = Instant::now() + Duration::from_millis(750);
        let require_idr = std::mem::take(&mut self.require_idr) || force;
        verified_picture(require_idr, || {
            let first = self.times.last.is_none();
            let passed = std::mem::take(&mut passed); // once, also if the picture is made twice
            self.submit(mf, nv12, require_idr, passed, deadline)?;
            #[cfg(test)]
            if first {
                super::live_stage("first input submitted, receiving output");
            }
            let data = self.receive(mf, nv12, first, deadline)?;
            #[cfg(test)]
            if first {
                super::live_stage("first output received, checking bitstream");
            }
            if require_idr {
                self.refresh_headers()?;
            }
            self.headers.packet(&data, false)
        })
    }
}

impl Drop for Transform {
    fn drop(&mut self) {
        // SAFETY: No outstanding calls. Release streaming resources before ShutdownObject.
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_bitrate_is_not_taken_for_applied_and_asks_for_a_new_encoder() {
        let start = Instant::now();
        let later = start + RATE_RESTART_GAP;
        let mut bitrate = LiveBitrate::new(8_000_000, start);
        assert!(!bitrate.needs_new_encoder(later));
        bitrate.record(6_000_000, true);
        assert_eq!(bitrate.applied(), 6_000_000);
        assert!(!bitrate.needs_new_encoder(later));
        bitrate.record(1_000_000, false);
        assert_eq!(bitrate.applied(), 6_000_000);
        // A viewer that changes its settings quickly does not restart it every time.
        assert!(!bitrate.needs_new_encoder(start));
        assert!(bitrate.needs_new_encoder(later));
        bitrate.postpone(later);
        assert!(!bitrate.needs_new_encoder(later));
        assert!(bitrate.needs_new_encoder(later + RATE_RESTART_GAP));
        // Back to the bitrate that the encoder still uses.
        bitrate.record(6_000_000, true);
        assert!(!bitrate.needs_new_encoder(later));
    }

    #[test]
    fn an_encoder_that_can_never_be_replaced_is_left_alone_until_the_next_bitrate() {
        let mut now = Instant::now();
        let mut bitrate = LiveBitrate::new(8_000_000, now);
        for wanted in [1_000_000, 2_000_000] {
            let mut tries = 0;
            for _ in 0..20 {
                now += RATE_RESTART_GAP;
                // Every picture asks for it again.
                bitrate.record(wanted, false);
                if bitrate.needs_new_encoder(now) {
                    tries += 1;
                    bitrate.postpone(now);
                }
            }
            assert_eq!(tries, RATE_RESTARTS);
        }
    }

    #[test]
    fn startup_can_prime_twice_but_never_duplicates_steady_frames() {
        assert_eq!(startup_action(true, 0, false, 1), Some(Action::Prime));
        assert_eq!(startup_action(true, 1, false, 1), Some(Action::Prime));
        assert_eq!(startup_action(true, 2, false, 1), Some(Action::Drain));
        assert_eq!(startup_action(true, 0, false, 0), None);
        assert_eq!(startup_action(true, 2, true, 2), None);
        assert_eq!(startup_action(false, 0, false, 1), None);
        assert_eq!(startup_action(false, 0, false, u32::MAX), None);
    }

    #[test]
    fn requested_idr_retries_once_and_never_forwards_a_delta() {
        let mut count = 0;
        let picture = verified_picture(true, || {
            count += 1;
            Ok((vec![count], count == 2))
        })
        .unwrap();
        assert_eq!(picture, (vec![2], true));
        count = 0;
        assert!(verified_picture(true, || {
            count += 1;
            Ok((vec![], false))
        })
        .is_err());
        assert_eq!(count, 2);
        assert_eq!(
            verified_picture(false, || Ok((vec![3], false))).unwrap(),
            (vec![3], false)
        );
    }
}
