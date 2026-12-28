//! Dynamic `mfplat.dll` loader extended for GPU Zero-Copy (`MFTEnum2`,
//! `IMFDXGIDeviceManager`, `MFCreateDXGISurfaceBuffer`) without static DLL linkage.

use super::bitstream::OutputCodec;
use crate::{dxgi::cpu_error, gpu::AdapterLuid, mf_h264::WorkerExit, CaptureError};
use std::{
    ffi::c_void,
    ptr,
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    time::Instant,
};
use windows::{
    core::{s, w, Interface, GUID, HRESULT},
    Win32::{
        Foundation::{FreeLibrary, BOOL, HMODULE},
        Graphics::Direct3D11::ID3D11Texture2D,
        Media::MediaFoundation::*,
        System::{
            Com::{CoDecrementMTAUsage, CoIncrementMTAUsage, CoTaskMemFree, CO_MTA_USAGE_COOKIE},
            LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
        },
    },
};

fn failure(msg: &str) -> CaptureError {
    CaptureError::EncodeFailed(msg.into())
}

type StartupFn = unsafe extern "system" fn(u32, u32) -> HRESULT;
type ShutdownFn = unsafe extern "system" fn() -> HRESULT;
type EnumExFn = unsafe extern "system" fn(
    GUID,
    u32,
    *const MFT_REGISTER_TYPE_INFO,
    *const MFT_REGISTER_TYPE_INFO,
    *mut *mut Option<IMFActivate>,
    *mut u32,
) -> HRESULT;
type Enum2Fn = unsafe extern "system" fn(
    GUID,
    u32,
    *const MFT_REGISTER_TYPE_INFO,
    *const MFT_REGISTER_TYPE_INFO,
    *mut c_void,
    *mut *mut Option<IMFActivate>,
    *mut u32,
) -> HRESULT;
type CreateObjFn = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
type CreateAttributesFn = unsafe extern "system" fn(*mut *mut c_void, u32) -> HRESULT;
type CreateAlignedBufferFn = unsafe extern "system" fn(u32, u32, *mut *mut c_void) -> HRESULT;
type CreateDxgiDeviceManagerFn = unsafe extern "system" fn(*mut u32, *mut *mut c_void) -> HRESULT;
type CreateDxgiSurfaceBufferFn =
    unsafe extern "system" fn(*const GUID, *mut c_void, u32, BOOL, *mut *mut c_void) -> HRESULT;

struct ComApartment {
    cookie: CO_MTA_USAGE_COOKIE,
}

// SAFETY: The MTA usage cookie is a process-wide token, not thread-affine:
// `CoDecrementMTAUsage` may be called from any thread, and the immutable cookie
// is only released in `Drop`. This keeps the encoder (and `GpuDevice` / `MfRuntime`)
// movable and shareable across threads.
unsafe impl Send for ComApartment {}
unsafe impl Sync for ComApartment {}

impl ComApartment {
    fn enter_mta() -> Result<Self, CaptureError> {
        // Keep the process MTA alive for the lifetime of this runtime. Threads
        // that never initialized COM (e.g. tokio blocking workers) join the
        // implicit MTA, so Media Foundation calls work from whichever thread
        // currently owns the encoder; STA callers keep their apartment.
        // SAFETY: No preconditions; paired with CoDecrementMTAUsage in Drop.
        let cookie = unsafe { CoIncrementMTAUsage() }
            .map_err(|e| CaptureError::EncodeFailed(format!("CoIncrementMTAUsage failed: {e}")))?;
        Ok(Self { cookie })
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: Releases exactly the usage acquired in `enter_mta`.
        let _ = unsafe { CoDecrementMTAUsage(self.cookie) };
    }
}

struct MfLibrary(HMODULE);

// SAFETY: An HMODULE is an immutable process-wide module handle; `FreeLibrary`
// is only called once in `Drop`.
unsafe impl Send for MfLibrary {}
unsafe impl Sync for MfLibrary {}

impl Drop for MfLibrary {
    fn drop(&mut self) {
        // SAFETY: All MF interfaces and MFShutdown complete before library unload.
        let _ = unsafe { FreeLibrary(self.0) };
    }
}

/// Metadata + fresh `IMFActivate` handle returned by `MFTEnum2`.
pub(crate) struct MftCandidate {
    pub activate: IMFActivate,
    pub friendly_name: String,
}

/// AMD LUID contract (M0-S2):
/// - If the MFT advertises `MFT_ENUM_ADAPTER_LUID`, it MUST match the capture LUID.
/// - If the attribute is absent (`None`, as on AMD VCN), do NOT reject here;
///   verify downstream via `MF_SA_D3D11_AWARE == 1` + `MFT_MESSAGE_SET_D3D_MANAGER` + first IDR.
#[inline]
pub(crate) fn luid_matches_or_absent(
    candidate_luid: Option<AdapterLuid>,
    expected_luid: AdapterLuid,
) -> bool {
    candidate_luid.is_none_or(|reported| reported == expected_luid)
}

/// On-demand Media Foundation runtime for GPU Zero-Copy encoding.
pub(crate) struct MfRuntime {
    shutdown: ShutdownFn,
    enum_ex: EnumExFn,
    enum2: Option<Enum2Fn>,
    create_attributes: Option<CreateAttributesFn>,
    create_type: CreateObjFn,
    create_sample: CreateObjFn,
    create_aligned_buffer: CreateAlignedBufferFn,
    create_dxgi_manager: CreateDxgiDeviceManagerFn,
    create_dxgi_surface_buffer: CreateDxgiSurfaceBufferFn,
    _library: MfLibrary,
    _apartment: ComApartment,
}

impl MfRuntime {
    pub fn start() -> Result<Self, CaptureError> {
        let apartment = ComApartment::enter_mta()?;
        // SAFETY: Fixed system DLL loaded exclusively from System32.
        let library = MfLibrary(
            unsafe { LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .map_err(|_| {
                    failure(
                        "Media Foundation unavailable. Install Media Feature Pack on Windows N/KN.",
                    )
                })?,
        );
        macro_rules! required_sym {
            ($name:literal, $ty:ty) => {{
                // SAFETY: Every export matches its exact mfapi.h Windows x64 ABI and
                // remains loaded for the lifetime of `_library`.
                unsafe {
                    let proc = GetProcAddress(library.0, s!($name))
                        .ok_or_else(|| failure(concat!("Missing mfplat export ", $name)))?;
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(proc)
                }
            }};
        }
        macro_rules! optional_sym {
            ($name:literal, $ty:ty) => {{
                // SAFETY: Optional modern export checked for null before transmuting.
                unsafe {
                    GetProcAddress(library.0, s!($name)).map(|proc| {
                        std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(proc)
                    })
                }
            }};
        }

        let startup = required_sym!("MFStartup", StartupFn);
        let shutdown = required_sym!("MFShutdown", ShutdownFn);
        let enum_ex = required_sym!("MFTEnumEx", EnumExFn);
        let enum2 = optional_sym!("MFTEnum2", Enum2Fn);
        let create_attributes = optional_sym!("MFCreateAttributes", CreateAttributesFn);
        let create_type = required_sym!("MFCreateMediaType", CreateObjFn);
        let create_sample = required_sym!("MFCreateSample", CreateObjFn);
        let create_aligned_buffer =
            required_sym!("MFCreateAlignedMemoryBuffer", CreateAlignedBufferFn);
        let create_dxgi_manager =
            required_sym!("MFCreateDXGIDeviceManager", CreateDxgiDeviceManagerFn);
        let create_dxgi_surface_buffer =
            required_sym!("MFCreateDXGISurfaceBuffer", CreateDxgiSurfaceBufferFn);

        // SAFETY: Paired with MFShutdown in Drop.
        unsafe { startup(MF_VERSION, MFSTARTUP_FULL).ok() }.map_err(cpu_error)?;
        Ok(Self {
            shutdown,
            enum_ex,
            enum2,
            create_attributes,
            create_type,
            create_sample,
            create_aligned_buffer,
            create_dxgi_manager,
            create_dxgi_surface_buffer,
            _library: library,
            _apartment: apartment,
        })
    }

    pub fn media_type(&self) -> Result<IMFMediaType, CaptureError> {
        let mut result: Option<IMFMediaType> = None;
        // SAFETY: windows-rs Option<Interface> uses nullable COM pointer ABI.
        unsafe { (self.create_type)(ptr::from_mut(&mut result).cast()).ok()? };
        result.ok_or_else(|| failure("MFCreateMediaType returned null"))
    }

    pub fn aligned_sample(&self, bytes: u32, alignment: u32) -> Result<IMFSample, CaptureError> {
        crate::memory::check_allocation(bytes as usize)?;
        let mut sample: Option<IMFSample> = None;
        let mut buffer: Option<IMFMediaBuffer> = None;
        // SAFETY: Local out slots receive freshly created owned COM references.
        unsafe {
            (self.create_sample)(ptr::from_mut(&mut sample).cast())
                .ok()
                .map_err(cpu_error)?;
            (self.create_aligned_buffer)(bytes, alignment, ptr::from_mut(&mut buffer).cast())
                .ok()
                .map_err(cpu_error)?;
        }
        let sample = sample.ok_or_else(|| failure("MFCreateSample returned null"))?;
        let buffer = buffer.ok_or_else(|| failure("MFCreateAlignedMemoryBuffer returned null"))?;
        // SAFETY: AddBuffer retains a reference to buffer inside sample.
        unsafe { sample.AddBuffer(&buffer)? };
        Ok(sample)
    }

    /// Creates an unbound `IMFDXGIDeviceManager` + reset token via
    /// `MFCreateDXGIDeviceManager`. The caller binds it once via `ResetDevice`.
    pub fn create_unbound_dxgi_device_manager(
        &self,
    ) -> Result<(IMFDXGIDeviceManager, u32), CaptureError> {
        let mut token = 0u32;
        let mut manager: Option<IMFDXGIDeviceManager> = None;
        // SAFETY: Both out parameters are live and valid.
        unsafe {
            (self.create_dxgi_manager)(&mut token, ptr::from_mut(&mut manager).cast()).ok()?;
        }
        let manager = manager.ok_or_else(|| failure("MFCreateDXGIDeviceManager returned null"))?;
        Ok((manager, token))
    }

    /// Wraps a GPU NV12 `ID3D11Texture2D` in an `IMFSample` via `MFCreateDXGISurfaceBuffer`
    /// with zero CPU copy.
    pub fn create_dxgi_sample(
        &self,
        texture: &ID3D11Texture2D,
        fallback_byte_len: u32,
    ) -> Result<IMFSample, CaptureError> {
        let mut sample: Option<IMFSample> = None;
        let mut buffer: Option<IMFMediaBuffer> = None;
        // SAFETY: Texture is a valid D3D11 NV12 texture; IID matches ID3D11Texture2D.
        unsafe {
            (self.create_sample)(ptr::from_mut(&mut sample).cast())
                .ok()
                .map_err(cpu_error)?;
            (self.create_dxgi_surface_buffer)(
                &ID3D11Texture2D::IID,
                texture.as_raw(),
                0,
                BOOL(0),
                ptr::from_mut(&mut buffer).cast(),
            )
            .ok()?;
        }
        let sample = sample.ok_or_else(|| failure("MFCreateSample returned null"))?;
        let buffer = buffer.ok_or_else(|| failure("MFCreateDXGISurfaceBuffer returned null"))?;
        // Inform MFT of valid contiguous NV12 payload length (required by AMD/Intel HW MFTs).
        let length = buffer
            .cast::<IMF2DBuffer>()
            .ok()
            .and_then(|b2d| {
                // SAFETY: Valid IMF2DBuffer queried from the DXGI surface buffer.
                unsafe { b2d.GetContiguousLength() }.ok()
            })
            .filter(|&len| len > 0)
            .unwrap_or(fallback_byte_len);
        // SAFETY: Setting current length on the newly created DXGI surface buffer.
        unsafe {
            let _ = buffer.SetCurrentLength(length);
            sample.AddBuffer(&buffer)?;
        }
        Ok(sample)
    }

    /// Enumerates hardware video encoders via a **fresh** `MFTEnum2` call per session
    /// (preventing COM singleton aliasing across sessions), excludes CLSID-less AppX
    /// encoders, and enforces the AMD LUID verification contract.
    pub fn enumerate_hardware_encoders(
        &self,
        codec: OutputCodec,
        adapter_luid: AdapterLuid,
    ) -> Result<Vec<MftCandidate>, CaptureError> {
        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: match codec {
                OutputCodec::H264 => MFVideoFormat_H264,
                OutputCodec::Hevc => MFVideoFormat_HEVC,
            },
        };
        let flags = (MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER).0 as u32;
        let mut items = ptr::null_mut();
        let mut count = 0u32;

        let attrs = self.create_luid_attributes(adapter_luid)?;
        // SAFETY: Input/output type descriptors and out-pointers stay valid through enumeration.
        let enum_res = unsafe {
            if let (Some(enum2), Some(attrs)) = (self.enum2, attrs.as_ref()) {
                enum2(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    flags,
                    &input,
                    &output,
                    attrs.as_raw(),
                    &mut items,
                    &mut count,
                )
            } else {
                (self.enum_ex)(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    flags,
                    &input,
                    &output,
                    &mut items,
                    &mut count,
                )
            }
        };
        enum_res.ok()?;
        if items.is_null() {
            return Ok(Vec::new());
        }
        // SAFETY: MFTEnum2/MFTEnumEx returns `count` owned IMFActivate references in a CoTaskMem buffer.
        let raw_activates: Vec<IMFActivate> = unsafe {
            let entries = std::slice::from_raw_parts_mut(items, count as usize);
            let list = entries.iter_mut().filter_map(Option::take).collect();
            CoTaskMemFree(Some(items.cast()));
            list
        };

        let mut candidates = Vec::with_capacity(raw_activates.len());
        for activate in raw_activates {
            // Exclude CLSID-less AppX encoders (e.g. `HEVCVideoExtensionEncoder`).
            // SAFETY: Reading attributes from a live IMFActivate on this thread.
            let Ok(_clsid) = (unsafe { activate.GetGUID(&MFT_TRANSFORM_CLSID_Attribute) }) else {
                let name = friendly_name(&activate);
                tracing::debug!(codec = codec.as_str(), name, "Skipping CLSID-less AppX MFT");
                continue;
            };
            // SAFETY: Querying optional adapter LUID attribute.
            let reported_luid = unsafe { activate.GetUINT64(&MFT_ENUM_ADAPTER_LUID) }
                .ok()
                .map(AdapterLuid::from_u64);
            if !luid_matches_or_absent(reported_luid, adapter_luid) {
                tracing::debug!(
                    codec = codec.as_str(),
                    expected = %adapter_luid,
                    reported = ?reported_luid,
                    "Skipping HW MFT bound to a different adapter LUID"
                );
                continue;
            }
            candidates.push(MftCandidate {
                friendly_name: friendly_name(&activate),
                activate,
            });
        }
        Ok(candidates)
    }

    fn create_luid_attributes(
        &self,
        adapter_luid: AdapterLuid,
    ) -> Result<Option<IMFAttributes>, CaptureError> {
        let Some(create) = self.create_attributes else {
            return Ok(None);
        };
        let mut attrs: Option<IMFAttributes> = None;
        // SAFETY: Valid out pointer for freshly created IMFAttributes store.
        unsafe { create(ptr::from_mut(&mut attrs).cast(), 1).ok()? };
        if let Some(attrs) = attrs {
            // SAFETY: Setting UINT64 MFT_ENUM_ADAPTER_LUID on our local attribute store.
            unsafe { attrs.SetUINT64(&MFT_ENUM_ADAPTER_LUID, adapter_luid.as_u64())? };
            return Ok(Some(attrs));
        }
        Ok(None)
    }
}

impl Drop for MfRuntime {
    fn drop(&mut self) {
        // SAFETY: Paired with successful MFStartup before unloading mfplat.dll.
        let _ = unsafe { (self.shutdown)() };
    }
}

fn friendly_name(activate: &IMFActivate) -> String {
    let mut buf = [0u16; 256];
    let mut len = 0u32;
    // SAFETY: Buffer and length out-slot belong strictly to this call.
    if unsafe { activate.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut len)) }.is_ok()
    {
        if let Some(slice) = buf.get(..len as usize) {
            return String::from_utf16_lossy(slice);
        }
    }
    String::new()
}

// SAFETY: Moves IMFMediaEventGenerator solely to its dedicated MTA event reader thread.
struct EventSource(IMFMediaEventGenerator);
unsafe impl Send for EventSource {}

impl EventSource {
    fn run(self, tx: &SyncSender<Result<u32, CaptureError>>) -> Result<(), CaptureError> {
        let _mf = MfRuntime::start()?;
        let source = self.0;
        loop {
            // SAFETY: Live event generator in MTA; ShutdownObject unblocks GetEvent.
            let kind = unsafe {
                let event = source.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))?;
                event.GetStatus()?.ok()?;
                event.GetType()?
            };
            if kind == MEError.0 as u32 {
                return Err(failure("GPU MFT reported MEError"));
            }
            if tx.send(Ok(kind)).is_err() {
                return Ok(());
            }
        }
    }
}

pub(crate) struct GpuEvents {
    rx: Receiver<Result<u32, CaptureError>>,
    _worker: WorkerExit,
}

impl GpuEvents {
    pub fn start(generator: IMFMediaEventGenerator) -> Result<Self, CaptureError> {
        let source = EventSource(generator);
        let (tx, rx) = mpsc::sync_channel(32);
        let worker = WorkerExit::spawn("tailnet-gpu-mft-events", move || {
            if let Err(err) = source.run(&tx) {
                let _ = tx.send(Err(err));
            }
        })?;
        Ok(Self {
            rx,
            _worker: worker,
        })
    }

    pub fn until(&self, deadline: Instant) -> Result<Option<u32>, CaptureError> {
        match self
            .rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(event) => event.map(Some),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(failure("GPU MFT event thread stopped")),
        }
    }

    /// Immediately discards all queued async MFT events left over from a prior epoch.
    pub fn drain_pending(&self) -> usize {
        let mut drained = 0usize;
        while self.rx.try_recv().is_ok() {
            drained += 1;
        }
        drained
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amd_luid_contract_enforces_match_when_present_and_allows_absent() {
        let capture = AdapterLuid::new(0, 0x10d85);
        let other = AdapterLuid::new(0, 0xdead_beef);

        assert!(luid_matches_or_absent(Some(capture), capture));
        assert!(!luid_matches_or_absent(Some(other), capture));
        // AMD VCN omits MFT_ENUM_ADAPTER_LUID -> must NOT be rejected at enumeration.
        assert!(luid_matches_or_absent(None, capture));
    }
}
