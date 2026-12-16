use super::{
    bitstream::Headers,
    failure,
    media::{self, Media},
    Format, Result,
};
use std::{
    mem::ManuallyDrop,
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{Interface, VARIANT},
    Win32::{Foundation::E_NOTIMPL, Media::MediaFoundation::*},
};

fn pair(a: u32, b: u32) -> u64 {
    (u64::from(a) << 32) | u64::from(b)
}

fn media_type(mf: &Media, format: Format, encoded: bool) -> Result<IMFMediaType> {
    let ty = mf.media_type()?;
    let Format {
        width,
        height,
        fps,
        bitrate,
        ..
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
    events: Option<IMFMediaEventGenerator>,
    codec: Option<ICodecAPI>,
    input: u32,
    output: u32,
    input_credits: u32,
    output_credits: u32,
    next_time: i64,
    discontinuity: bool,
    headers: Headers,
    pub format: Format,
    _activation: Activation,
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
            events,
            codec,
            input,
            output,
            input_credits: 0,
            output_credits: 0,
            next_time: 0,
            discontinuity: false,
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

    fn wait_credit(&mut self, input: bool, deadline: Instant) -> Result<()> {
        let Some(events) = &self.events else {
            return Ok(());
        };
        loop {
            let credit = if input {
                &mut self.input_credits
            } else {
                &mut self.output_credits
            };
            if *credit > 0 {
                *credit -= 1;
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(failure("MFT event timed out"));
            }
            // SAFETY: GetEvent is nonblocking. All calls and credits belong to one async MFT.
            let event = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => event,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            // SAFETY: The owned event remains live for both queries.
            let kind = unsafe {
                event.GetStatus()?.ok()?;
                event.GetType()?
            };
            if kind == METransformNeedInput.0 as u32 {
                self.input_credits = self.input_credits.saturating_add(1);
            } else if kind == METransformHaveOutput.0 as u32 {
                self.output_credits = self.output_credits.saturating_add(1);
            } else if kind == MEError.0 as u32 {
                return Err(failure("MFT reported a stream error"));
            }
        }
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

    fn receive(&mut self, mf: &Media, deadline: Instant) -> Result<Vec<u8>> {
        let mut draining = false;
        let mut drained_picture = None;
        for _ in 0..6 {
            self.wait_credit(false, deadline)?;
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
                        let bytes = media::read_buffer(&sample)?;
                        if !draining {
                            return Ok(bytes);
                        }
                        if drained_picture.replace(bytes).is_some() {
                            return Err(failure("unexpected extra picture while draining"));
                        }
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // SAFETY: Renegotiate only an H.264 media type advertised by the same MFT.
                    unsafe {
                        let ty = self.mft.GetOutputAvailableType(self.output, 0)?;
                        if ty.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_H264 {
                            return Err(failure("unexpected MFT format change"));
                        }
                        self.mft.SetOutputType(self.output, &ty, 0)?;
                    }
                    self.refresh_headers();
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    // A synchronous encoder can delay its first picture. Drain it rather than
                    // attributing that output to a later RawFrame's sequence.
                    if draining {
                        self.discontinuity = true;
                        return drained_picture
                            .ok_or_else(|| failure("MFT drained without output"));
                    }
                    if self.events.is_none() {
                        // SAFETY: No more samples are submitted before the pending picture is read.
                        unsafe {
                            self.mft
                                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, self.input as usize)?
                        };
                        draining = true;
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(failure("MFT did not produce a complete picture"))
    }

    pub fn encode(&mut self, mf: &Media, nv12: &[u8], force: bool) -> Result<(Vec<u8>, bool)> {
        let deadline = Instant::now() + Duration::from_millis(750);
        self.wait_credit(true, deadline)?;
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
            if self.discontinuity {
                sample.SetUINT32(&MFSampleExtension_Discontinuity, 1)?;
                self.discontinuity = false;
            }
            self.mft.ProcessInput(self.input, &sample, 0)?;
        }
        self.next_time += duration;
        let data = self.receive(mf, deadline)?;
        if force || first {
            self.refresh_headers();
        }
        self.headers.packet(&data, force || first)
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
