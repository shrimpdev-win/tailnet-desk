//! Load mfplat only on demand. N/KN installations may not have it at process start.
use super::{bitstream::copy_bytes, failure, Result, WorkerExit};
use crate::{dxgi::cpu_error, CaptureError};
use std::{
    ffi::c_void,
    ptr,
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    time::Instant,
};
use windows::{
    core::{s, w, GUID, HRESULT},
    Win32::{
        Foundation::{FreeLibrary, HMODULE},
        Media::MediaFoundation::*,
        System::{
            Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED},
            LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
        },
    },
};

type Startup = unsafe extern "system" fn(u32, u32) -> HRESULT;
type Shutdown = unsafe extern "system" fn() -> HRESULT;
type Enumerate = unsafe extern "system" fn(
    GUID,
    u32,
    *const MFT_REGISTER_TYPE_INFO,
    *const MFT_REGISTER_TYPE_INFO,
    *mut *mut Option<IMFActivate>,
    *mut u32,
) -> HRESULT;
type Create = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
type Buffer = unsafe extern "system" fn(u32, u32, *mut *mut c_void) -> HRESULT;

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: This guard never leaves the thread that successfully initialized the MTA.
        unsafe { CoUninitialize() }
    }
}

struct Library(HMODULE);
impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: All transform interfaces have been released and MFShutdown has returned.
        let _ = unsafe { FreeLibrary(self.0) };
    }
}

pub(super) struct Media {
    shutdown: Shutdown,
    enumerate: Enumerate,
    create_type: Create,
    create_sample: Create,
    create_buffer: Buffer,
    _library: Library,
    _apartment: Apartment,
}

impl Media {
    pub fn start() -> Result<Self> {
        // SAFETY: The encoder owns a new MTA thread. No other apartment exists on it.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        let apartment = Apartment;
        // SAFETY: Fixed DLL name, only system32 is searched.
        let library = Library(
            unsafe { LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .map_err(|_| {
                    failure(
                        "Media Foundation unavailable. Install Media Feature Pack on Windows N/KN.",
                    )
                })?,
        );
        macro_rules! symbol {
            ($name:literal, $ty:ty) => {{
                // SAFETY: Every named export below is paired with its exact mfapi.h system ABI.
                // The Library field keeps all symbols loaded through MFShutdown.
                unsafe {
                    let proc = GetProcAddress(library.0, s!($name))
                        .ok_or_else(|| failure(concat!("Missing ", $name)))?;
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(proc)
                }
            }};
        }
        let startup = symbol!("MFStartup", Startup);
        let shutdown = symbol!("MFShutdown", Shutdown);
        let enumerate = symbol!("MFTEnumEx", Enumerate);
        let create_type = symbol!("MFCreateMediaType", Create);
        let create_sample = symbol!("MFCreateSample", Create);
        let create_buffer = symbol!("MFCreateAlignedMemoryBuffer", Buffer);
        // SAFETY: Startup and shutdown are paired on this non-MF worker thread.
        unsafe { startup(MF_VERSION, MFSTARTUP_FULL).ok() }.map_err(cpu_error)?;
        Ok(Self {
            shutdown,
            enumerate,
            create_type,
            create_sample,
            create_buffer,
            _library: library,
            _apartment: apartment,
        })
    }

    pub fn encoders(&self, hardware: bool) -> Result<Vec<IMFActivate>> {
        let kind = if hardware {
            MFT_ENUM_FLAG_HARDWARE
        } else {
            MFT_ENUM_FLAG_SYNCMFT
        };
        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let mut items = ptr::null_mut();
        let mut count = 0;
        // SAFETY: Both filter structs and out parameters are valid throughout enumeration.
        unsafe {
            (self.enumerate)(
                MFT_CATEGORY_VIDEO_ENCODER,
                (kind | MFT_ENUM_FLAG_SORTANDFILTER).0 as u32,
                &input,
                &output,
                &mut items,
                &mut count,
            )
            .ok()?
        };
        if items.is_null() {
            return Ok(Vec::new());
        }
        // SAFETY: MFTEnumEx returns count owned interface references in a CoTaskMem array.
        // Move each reference out exactly once, then free only the enclosing array.
        let items_owned = unsafe {
            let entries = std::slice::from_raw_parts_mut(items, count as usize);
            let result = entries.iter_mut().filter_map(Option::take).collect();
            CoTaskMemFree(Some(items.cast()));
            result
        };
        Ok(items_owned)
    }

    pub fn media_type(&self) -> Result<IMFMediaType> {
        let mut result: Option<IMFMediaType> = None;
        // SAFETY: windows-rs uses the nullable COM pointer ABI for Option<IMFMediaType>.
        unsafe { (self.create_type)(ptr::from_mut(&mut result).cast()).ok()? };
        result.ok_or_else(|| failure("missing media type"))
    }

    pub fn sample(&self, bytes: u32, alignment: u32) -> Result<IMFSample> {
        crate::memory::check_allocation(bytes as usize)?;
        let mut sample: Option<IMFSample> = None;
        let mut buffer: Option<IMFMediaBuffer> = None;
        // SAFETY: The two output slots accept the corresponding owned COM pointers.
        unsafe {
            (self.create_sample)(ptr::from_mut(&mut sample).cast())
                .ok()
                .map_err(cpu_error)?;
            (self.create_buffer)(bytes, alignment, ptr::from_mut(&mut buffer).cast())
                .ok()
                .map_err(cpu_error)?;
        }
        let sample = sample.ok_or_else(|| failure("missing MF sample"))?;
        let buffer = buffer.ok_or_else(|| failure("missing MF buffer"))?;
        // SAFETY: AddBuffer retains its own reference for the lifetime of the sample.
        unsafe { sample.AddBuffer(&buffer)? };
        Ok(sample)
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        #[cfg(test)]
        super::live_stage("calling MFShutdown");
        // SAFETY: A Media exists only after successful startup, before library and apartment drop.
        let _ = unsafe { (self.shutdown)() };
        #[cfg(test)]
        super::live_stage("MFShutdown returned");
    }
}

struct Locked<'a>(&'a IMFMediaBuffer);
impl Drop for Locked<'_> {
    fn drop(&mut self) {
        // SAFETY: This guard corresponds to exactly one successful Lock.
        let _ = unsafe { self.0.Unlock() };
    }
}

pub fn write_buffer(buffer: &IMFMediaBuffer, bytes: &[u8]) -> Result<()> {
    let (mut data, mut capacity) = (ptr::null_mut(), 0);
    // SAFETY: Valid out parameters receive an exclusive pointer and writable capacity.
    unsafe { buffer.Lock(&mut data, Some(&mut capacity), None) }.map_err(cpu_error)?;
    let lock = Locked(buffer);
    if data.is_null() || bytes.len() > capacity as usize {
        return Err(failure("invalid input buffer"));
    }
    // SAFETY: Newly allocated MF memory does not overlap bytes and is still locked.
    unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len()) };
    drop(lock);
    // SAFETY: Length was checked against capacity and fits u32.
    unsafe { buffer.SetCurrentLength(bytes.len() as u32)? };
    Ok(())
}

// Some MFTs provide only in-band parameter sets. A missing or unrecognized
// optional blob is harmless, but an allocation failure must stop this picture.
pub(crate) fn read_sequence_header(
    mft: &IMFTransform,
    output: u32,
    parse: impl FnOnce(&[u8]) -> Result<()>,
) -> Result<()> {
    // SAFETY: The negotiated stream is live; GetBlob receives exactly the bounded size.
    unsafe {
        let Ok(ty) = mft.GetOutputCurrentType(output) else {
            return Ok(());
        };
        let Ok(len @ 1..=65_536) = ty.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) else {
            return Ok(());
        };
        let mut blob = Vec::new();
        crate::memory::try_reserve(&mut blob, len as usize)?;
        blob.resize(len as usize, 0);
        if ty
            .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None)
            .is_ok()
        {
            if let Err(err @ CaptureError::MemoryPressure) = parse(&blob) {
                return Err(err);
            }
        }
    }
    Ok(())
}

pub(crate) fn read_output_sample(sample: &IMFSample) -> Result<Vec<u8>> {
    let (mut data, mut length, mut capacity) = (ptr::null_mut(), 0, 0);
    // SAFETY: The completed sample is held until copying finishes.
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }.map_err(cpu_error)?;
    // SAFETY: Lock writes only to the local pointer and length slots.
    unsafe { buffer.Lock(&mut data, Some(&mut capacity), Some(&mut length)) }.map_err(cpu_error)?;
    let _lock = Locked(&buffer);
    if data.is_null()
        || length == 0
        || length > capacity
        || length as usize > tailnet_desk_protocol::MAX_FRAME_PAYLOAD_BYTES - 34
    {
        return Err(failure("invalid encoded video output length"));
    }
    // SAFETY: Copy exactly the initialized prefix before releasing the lock.
    copy_bytes(unsafe { std::slice::from_raw_parts(data, length as usize) })
}

// SAFETY: This private wrapper only moves the event interface from the encoder's MTA
// to another thread in the same MTA. Only the event thread calls GetEvent.
struct EventSource(IMFMediaEventGenerator);
unsafe impl Send for EventSource {}

impl EventSource {
    fn run(self, tx: &SyncSender<Result<u32>>) -> Result<()> {
        // Retain the MF runtime in case a stalled driver outlives the encoder.
        let _mf = Media::start()?;
        let source = self.0;
        loop {
            // SAFETY: The interface is live in this MTA. ShutdownObject releases a
            // pending blocking GetEvent when the parent transform is retired.
            let kind = unsafe {
                let event = source.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))?;
                event.GetStatus()?.ok()?;
                event.GetType()?
            };
            if kind == MEError.0 as u32 {
                return Err(failure("MFT reported a stream error"));
            }
            if tx.send(Ok(kind)).is_err() {
                return Ok(());
            }
        }
    }
}

pub(super) struct Events {
    rx: Receiver<Result<u32>>,
    // Disconnect the receiver before joining a potentially blocked sender.
    _worker: WorkerExit,
}

impl Events {
    pub fn start(generator: IMFMediaEventGenerator) -> Result<Self> {
        let source = EventSource(generator);
        let (tx, rx) = mpsc::sync_channel(16);
        let worker = WorkerExit::spawn("tailnet-mf-events", move || {
            if let Err(e) = source.run(&tx) {
                let _ = tx.send(Err(e));
            }
        })?;
        Ok(Self {
            rx,
            _worker: worker,
        })
    }

    pub fn until(&self, deadline: Instant) -> Result<Option<u32>> {
        match self
            .rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(event) => event.map(Some),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(failure("MFT event thread stopped")),
        }
    }
}
