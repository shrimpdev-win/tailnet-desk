use super::{
    bitstream::Headers,
    failure,
    media::{self, Media},
    Format, Result,
};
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
        // SAFETY: The activation object remains alive until all streaming calls finish.
        let _ = unsafe { self.0.ShutdownObject() };
    }
}

pub(super) struct Transform {
    mft: IMFTransform,
    codec: Option<ICodecAPI>,
    input: u32,
    output: u32,
    input_credits: u32,
    next_time: i64,
    require_idr: bool,
    headers: Headers,
    pub format: Format,
    // Shut down the generator before joining its blocking event thread.
    _activation: Activation,
    events: Option<media::Events>,
}

impl Transform {
    pub fn new(mf: &Media, object: &IMFActivate, format: Format) -> Result<Self> {
        // SAFETY: The enumerated H.264 encoder is activated in this worker's MTA.
        let mft: IMFTransform = unsafe { object.ActivateObject()? };
        let activation = Activation(object.clone());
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
        if let Some(api) = &codec {
            // SAFETY: The API borrows each correctly typed variant only for SetValue.
            // Driver-specific optional controls are best effort; IDRs are verified on output.
            unsafe {
                for (key, value) in [
                    (CODECAPI_AVLowLatencyMode, VARIANT::from(true)),
                    (CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32)),
                    (
                        CODECAPI_AVEncCommonRateControlMode,
                        VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
                    ),
                    (CODECAPI_AVEncMPVGOPSize, VARIANT::from(format.fps * 2)),
                ] {
                    let _ = api.SetValue(&key, &value);
                }
            }
        }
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
            input,
            output,
            input_credits: 0,
            next_time: 0,
            require_idr: true,
            headers: Headers::default(),
            format,
            _activation: activation,
        };
        this.refresh_headers();
        Ok(this)
    }

    fn refresh_headers(&mut self) {
        // SAFETY: Blob size is bounded and GetBlob receives a slice of exactly that capacity.
        unsafe {
            let Ok(ty) = self.mft.GetOutputCurrentType(self.output) else {
                return;
            };
            let Ok(n) = ty.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) else {
                return;
            };
            if n == 0 || n > 65536 {
                return;
            }
            let mut blob = vec![0; n as usize];
            if ty
                .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None)
                .is_ok()
            {
                let _ = self.headers.sequence(&blob);
            }
        }
    }

    pub(super) fn update_rates(&mut self, format: Format) {
        if self.format == format {
            return;
        }
        debug_assert_eq!(self.format.size(), format.size());
        // Sample timestamps and durations follow the requested FPS immediately.
        // A driver may not allow changes to the live output type.
        let mut applied = false;
        if let Some(api) = &self.codec {
            // SAFETY: All values are UINT32 controls borrowed only by SetValue.
            unsafe {
                applied = self.format.bitrate == format.bitrate
                    || api
                        .SetValue(
                            &CODECAPI_AVEncCommonMeanBitRate,
                            &VARIANT::from(format.bitrate),
                        )
                        .is_ok();
                if self.format.fps != format.fps {
                    let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(format.fps * 2));
                }
            }
        }
        self.format = format;
        if !applied {
            // SAFETY: Negotiate a copy of the current output type on the same stream.
            let result = unsafe { self.mft.GetOutputCurrentType(self.output) }
                .and_then(|ty| self.set_rates(&ty));
            if let Err(e) = result {
                tracing::debug!(%e, "MFT retained its previous bitrate until renegotiation");
            } else {
                self.refresh_headers();
            }
        }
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
                    self.submit(mf, nv12, true, deadline)?;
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
                        let bytes = media::read_buffer(&sample)?;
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
                    self.refresh_headers();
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

    fn submit(&mut self, mf: &Media, nv12: &[u8], force: bool, deadline: Instant) -> Result<()> {
        self.wait_input(deadline)?;
        let mut info = MFT_INPUT_STREAM_INFO::default();
        // SAFETY: info is writable and the input stream is configured for NV12.
        unsafe { self.mft.GetInputStreamInfo(self.input, &mut info)? };
        let size = nv12.len() as u32;
        // Some AMD MFTs request a BGRA-sized allocation even for a negotiated NV12 input.
        // Capacity follows cbSize, while SetCurrentLength reports only valid NV12 bytes.
        if info.cbSize > 256 * 1024 * 1024 {
            return Err(failure("excessive MFT input capacity"));
        }
        let sample = mf.sample(size.max(info.cbSize), info.cbAlignment)?;
        // SAFETY: Media::sample attaches one buffer at index zero.
        let buffer = unsafe { sample.GetBufferByIndex(0)? };
        media::write_buffer(&buffer, nv12)?;
        let duration = 10_000_000 / i64::from(self.format.fps);
        let first = self.next_time == 0;
        // SAFETY: Input memory is unlocked and owned by the sample; the MFT retains it if needed.
        unsafe {
            if force && !first {
                if let Some(api) = &self.codec {
                    let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
                }
            }
            sample.SetSampleTime(self.next_time)?;
            sample.SetSampleDuration(duration)?;
            self.mft.ProcessInput(self.input, &sample, 0)?;
        }
        self.next_time += duration;
        Ok(())
    }

    pub fn encode(&mut self, mf: &Media, nv12: &[u8], force: bool) -> Result<(Vec<u8>, bool)> {
        let deadline = Instant::now() + Duration::from_millis(750);
        let require_idr = std::mem::take(&mut self.require_idr) || force;
        verified_picture(require_idr, || {
            let first = self.next_time == 0;
            self.submit(mf, nv12, require_idr, deadline)?;
            let data = self.receive(mf, nv12, first, deadline)?;
            if require_idr {
                self.refresh_headers();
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
