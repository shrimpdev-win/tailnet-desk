//! D3D11 device wrapper with video support, multithread protection, and adapter LUID tracking.

use crate::{
    gpu::{bgra_pool::create_default_bgra_texture, GpuCapturedFrame},
    mf_video::media::MfRuntime,
    CaptureError, RawFrame,
};
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex, MutexGuard, OnceLock,
};
use windows::{
    core::{IUnknown, Interface},
    Win32::{
        Foundation::{HMODULE, LUID},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::*,
            Dxgi::{IDXGIAdapter, IDXGIAdapter1, DXGI_ADAPTER_FLAG_SOFTWARE},
        },
        Media::MediaFoundation::IMFDXGIDeviceManager,
    },
};

/// Stable Windows DXGI adapter locally unique identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdapterLuid {
    pub high: i32,
    pub low: u32,
}

impl AdapterLuid {
    pub const fn new(high: i32, low: u32) -> Self {
        Self { high, low }
    }

    pub const fn from_luid(luid: LUID) -> Self {
        Self {
            high: luid.HighPart,
            low: luid.LowPart,
        }
    }

    pub const fn to_luid(self) -> LUID {
        LUID {
            LowPart: self.low,
            HighPart: self.high,
        }
    }

    /// Packs `(HighPart, LowPart)` in the exact little-endian `UINT64` layout
    /// used by `MFT_ENUM_ADAPTER_LUID`.
    pub const fn as_u64(self) -> u64 {
        ((self.high as u32 as u64) << 32) | (self.low as u64)
    }

    /// Unpacks the little-endian `UINT64` layout returned by `MFT_ENUM_ADAPTER_LUID`.
    pub const fn from_u64(packed: u64) -> Self {
        Self {
            high: (packed >> 32) as u32 as i32,
            low: packed as u32,
        }
    }
}

impl std::fmt::Display for AdapterLuid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "0x{:016x}", self.as_u64())
    }
}

/// GPU PCI vendor classification used for verified HEVC advertisement policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GpuVendor {
    Amd,
    Nvidia,
    Intel,
    Other(u32),
}

impl GpuVendor {
    pub const fn from_pci_id(vendor_id: u32) -> Self {
        match vendor_id {
            0x1002 => Self::Amd,
            0x10de => Self::Nvidia,
            0x8086 => Self::Intel,
            other => Self::Other(other),
        }
    }

    pub const fn as_str(self) -> Option<&'static str> {
        match self {
            Self::Amd => Some("AMD"),
            Self::Nvidia => Some("NVIDIA"),
            Self::Intel => Some("Intel"),
            Self::Other(_) => None,
        }
    }

    /// Phase 1 (v1.2) policy: only hardware-verified vendors advertise HEVC by default.
    /// Currently AMD (Radeon VCN) has passed M0-S2/S3 end-to-end hardware verification;
    /// NVIDIA and Intel remain opt-in until cross-verified on real hardware.
    pub const fn is_hevc_verified_default(self) -> bool {
        matches!(self, Self::Amd)
    }
}

/// Enables D3D11 immediate-context multithread protection required when sharing
/// a D3D11 device with `IMFDXGIDeviceManager` / Media Foundation async MFT threads.
///
/// Note: `ID3D11Multithread` shares the exact same COM IID
/// (`9b7e4e00-342c-4106-a19f-4f2704f689f0`) and vtable as `ID3D10Multithread`.
pub(crate) fn enable_multithread_protection(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
) -> bool {
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        // SAFETY: Setting multithread protection is thread-safe on the owning device.
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
            return mt.GetMultithreadProtected().as_bool();
        }
    }
    if let Ok(mt) = context.cast::<ID3D11Multithread>() {
        // SAFETY: Same underlying multithread interface on the immediate context.
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
            return mt.GetMultithreadProtected().as_bool();
        }
    }
    false
}

static NEXT_DEVICE_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_device_generation() -> u64 {
    NEXT_DEVICE_GENERATION.fetch_add(1, Ordering::Relaxed)
}

struct SharedMfDxgiManager {
    // Field drop order is critical:
    // 1. `manager` releases its COM ref while `_mf` keeps `mfplat.dll` + MFStartup alive.
    // 2. `_mf` calls `MFShutdown`, `FreeLibrary`, and `CoDecrementMTAUsage`.
    manager: IMFDXGIDeviceManager,
    _reset_token: u32,
    _mf: MfRuntime,
}

// SAFETY: `IMFDXGIDeviceManager` is free-threaded (shared across Media Foundation
// async MFT threads); `_mf` is `Send + Sync`.
unsafe impl Send for SharedMfDxgiManager {}
unsafe impl Sync for SharedMfDxgiManager {}

/// Short-scoped RAII guard serializing in-process D3D11 immediate-context and
/// `ID3D11VideoContext` command-submission calls across Rust threads (`Mutex`).
///
/// Concurrency with Media Foundation async MFT threads is handled natively by
/// D3D11's `ID3D10Multithread::SetMultithreadProtected(TRUE)` rather than
/// `IMFDXGIDeviceManager::LockDevice(fBlock = TRUE)`, avoiding multi-millisecond
/// capture/compositor lock convoys behind MFT encode steps.
///
/// **Deadlock & latency prevention invariant**: never hold this guard across
/// `IDXGIOutputDuplication::AcquireNextFrame` / `ReleaseFrame`, synchronous
/// GPU-stalling `ID3D11DeviceContext::Map` calls, or Media Foundation MFT calls
/// (`ProcessInput`, `ProcessOutput`, `ProcessMessage`, `GetEvent`).
pub struct ContextLockGuard<'a> {
    _mutex: MutexGuard<'a, ()>,
}

impl ContextLockGuard<'_> {
    /// Always returns `false`: [`GpuDevice::lock_context`] holds only the
    /// lightweight in-process immediate-context mutex and intentionally does not
    /// block on `IMFDXGIDeviceManager::LockDevice`.
    pub const fn mf_locked(&self) -> bool {
        false
    }
}

struct GpuDeviceInner {
    // Field drop order is critical:
    // `mf_manager` closes its handle and releases `IMFDXGIDeviceManager` BEFORE
    // `context` and `device` drop their D3D11 COM references.
    mf_manager: OnceLock<SharedMfDxgiManager>,
    mf_init: Mutex<()>,
    context_lock: Mutex<()>,
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    adapter_luid: AdapterLuid,
    vendor_id: u32,
    adapter_name: String,
    video_supported: bool,
    multithread_protected: bool,
    generation: u64,
    capture_memory_pressure: AtomicBool,
}

/// Owned or shared D3D11 device bound to a specific DXGI capture adapter LUID.
///
/// All clones of a `GpuDevice` share the exact same immediate-context lock and
/// lazily initialized `IMFDXGIDeviceManager`.
#[derive(Clone)]
pub struct GpuDevice {
    inner: Arc<GpuDeviceInner>,
}

impl GpuDevice {
    /// Creates a D3D11 device with `BGRA_SUPPORT | VIDEO_SUPPORT` and
    /// `ID3D10Multithread::SetMultithreadProtected(TRUE)` on the specified adapter.
    pub fn create_for_adapter(adapter: &IDXGIAdapter1) -> Result<Self, CaptureError> {
        // SAFETY: Valid DXGI adapter queried for immutable hardware metadata.
        let desc = unsafe { adapter.GetDesc1()? };
        if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0
            || (desc.VendorId == 0x1414 && desc.DeviceId == 0x8c)
        {
            return Err(CaptureError::UnsupportedDxgi(
                "software/WARP adapter does not support GPU video zero-copy".into(),
            ));
        }

        let adapter_base: IDXGIAdapter = adapter.cast()?;
        let mut device = None;
        let mut context = None;
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        // SAFETY: Explicit adapter requires D3D_DRIVER_TYPE_UNKNOWN; out pointers are valid.
        unsafe {
            D3D11CreateDevice(
                &adapter_base,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                flags,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
        let device = device.ok_or_else(|| {
            CaptureError::Backend("D3D11CreateDevice returned null device".into())
        })?;
        let context = context.ok_or_else(|| {
            CaptureError::Backend("D3D11CreateDevice returned null immediate context".into())
        })?;
        let multithread_protected = enable_multithread_protection(&device, &context);
        if !multithread_protected {
            return Err(CaptureError::Backend(
                "Failed to enable ID3D10Multithread protection on D3D11 device".into(),
            ));
        }
        Ok(Self {
            inner: Arc::new(GpuDeviceInner {
                mf_manager: OnceLock::new(),
                mf_init: Mutex::new(()),
                context_lock: Mutex::new(()),
                context,
                device,
                adapter_luid: AdapterLuid::from_luid(desc.AdapterLuid),
                vendor_id: desc.VendorId,
                adapter_name: wide_string(&desc.Description),
                video_supported: true,
                multithread_protected,
                generation: next_device_generation(),
                capture_memory_pressure: AtomicBool::new(false),
            }),
        })
    }

    /// Wraps an already-created DXGI capture D3D11 device, ensuring multithread
    /// protection is enabled before sharing it with Media Foundation.
    pub fn from_existing(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        adapter: &IDXGIAdapter1,
        video_supported: bool,
    ) -> Result<Self, CaptureError> {
        // SAFETY: Adapter descriptor query on live COM interface.
        let desc = unsafe { adapter.GetDesc1()? };
        let multithread_protected = enable_multithread_protection(&device, &context);
        Ok(Self {
            inner: Arc::new(GpuDeviceInner {
                mf_manager: OnceLock::new(),
                mf_init: Mutex::new(()),
                context_lock: Mutex::new(()),
                context,
                device,
                adapter_luid: AdapterLuid::from_luid(desc.AdapterLuid),
                vendor_id: desc.VendorId,
                adapter_name: wide_string(&desc.Description),
                video_supported,
                multithread_protected,
                generation: next_device_generation(),
                capture_memory_pressure: AtomicBool::new(false),
            }),
        })
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.inner.device
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.inner.context
    }

    pub fn adapter_luid(&self) -> AdapterLuid {
        self.inner.adapter_luid
    }

    /// Monotonic generation incremented for every newly constructed `ID3D11Device`.
    /// Clones of the same `GpuDevice` keep the same generation, whereas a DXGI
    /// `reopen()` on the same `AdapterLuid` yields a strictly newer generation.
    pub fn generation(&self) -> u64 {
        self.inner.generation
    }

    // A raw frame doesn't carry a GPU handle. The ladder may still be using
    // this exact device while DXGI has temporarily stopped allocating on it.
    pub(crate) fn set_capture_memory_pressure(&self, pressure: bool) {
        self.inner
            .capture_memory_pressure
            .store(pressure, Ordering::Relaxed);
    }

    pub(crate) fn capture_memory_pressure(&self) -> bool {
        self.inner.capture_memory_pressure.load(Ordering::Relaxed)
    }

    pub fn vendor_id(&self) -> u32 {
        self.inner.vendor_id
    }

    pub fn vendor(&self) -> GpuVendor {
        GpuVendor::from_pci_id(self.inner.vendor_id)
    }

    pub fn adapter_name(&self) -> &str {
        &self.inner.adapter_name
    }

    pub fn video_supported(&self) -> bool {
        self.inner.video_supported
    }

    pub fn multithread_protected(&self) -> bool {
        self.inner.multithread_protected
    }

    /// Returns `true` once the single shared `IMFDXGIDeviceManager` has been
    /// lazily attached to this [`GpuDevice`].
    pub fn has_dxgi_device_manager(&self) -> bool {
        self.inner.mf_manager.get().is_some()
    }

    /// Lazily initializes (once per `GpuDevice`) and returns the single shared
    /// `IMFDXGIDeviceManager` bound to this `ID3D11Device`.
    ///
    /// Every `GpuMftSession` on this `GpuDevice` shares this manager rather than
    /// creating competing managers that repeatedly invoke `ResetDevice`.
    /// Callers retaining the returned interface should also retain a `GpuDevice`
    /// clone (or an active Media Foundation runtime) until it is released.
    pub fn dxgi_device_manager(&self) -> Result<IMFDXGIDeviceManager, CaptureError> {
        if let Some(shared) = self.inner.mf_manager.get() {
            return Ok(shared.manager.clone());
        }
        if !self.inner.multithread_protected {
            return Err(CaptureError::Backend(
                "D3D11 device lacks multithread protection".into(),
            ));
        }
        let _init = self
            .inner
            .mf_init
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(shared) = self.inner.mf_manager.get() {
            return Ok(shared.manager.clone());
        }

        let mf = MfRuntime::start()?;
        let (manager, reset_token) = mf.create_unbound_dxgi_device_manager()?;

        // Acquire `context_lock` briefly while attaching so any in-flight pre-MF
        // immediate-context operation finishes before `ResetDevice` + `OnceLock::set`.
        let _ctx = self
            .inner
            .context_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // SAFETY: `self.inner.device` is multithread-protected and serialized
        // against in-process immediate-context calls during one-time attachment.
        unsafe { manager.ResetDevice(&self.inner.device, reset_token)? };
        let cloned = manager.clone();
        let shared = SharedMfDxgiManager {
            manager,
            _reset_token: reset_token,
            _mf: mf,
        };
        let _ = self.inner.mf_manager.set(shared);
        Ok(cloned)
    }

    /// Acquires a short-scoped RAII lock serializing in-process immediate-context
    /// D3D11 and `ID3D11VideoContext` command-submission calls across Rust threads.
    ///
    /// Concurrency with Media Foundation async MFT threads is handled natively by
    /// `ID3D10Multithread::SetMultithreadProtected(TRUE)` rather than blocking on
    /// `IMFDXGIDeviceManager::LockDevice`.
    ///
    /// Never hold the returned guard across `AcquireNextFrame`/`ReleaseFrame`,
    /// synchronous GPU-stalling `Map` calls, or Media Foundation MFT calls
    /// (`ProcessInput`, `ProcessOutput`, `ProcessMessage`, `GetEvent`).
    pub fn lock_context(&self) -> ContextLockGuard<'_> {
        let mutex = self
            .inner
            .context_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ContextLockGuard { _mutex: mutex }
    }

    /// Verifies the D3D11 device has not been removed/reset (TDR or driver upgrade).
    pub fn check_device_removed(&self) -> Result<(), CaptureError> {
        // SAFETY: Querying removed reason on a live ID3D11Device.
        unsafe { self.inner.device.GetDeviceRemovedReason() }.map_err(|err| {
            tracing::warn!(%err, luid = %self.inner.adapter_luid, "D3D11 device removed");
            CaptureError::AccessLost
        })
    }

    /// Lazy full-frame CPU readback of a [`GpuCapturedFrame`] through a fresh
    /// `D3D11_USAGE_STAGING` texture, applying the DXGI rotation so the result
    /// is upright. Usable from the encoder thread without the capture source
    /// (serialized via [`Self::lock_context`]). Rejects textures owned by a
    /// different D3D11 device.
    pub fn readback_bgra(&self, frame: &GpuCapturedFrame) -> Result<RawFrame, CaptureError> {
        self.ensure_owns_texture(&frame.bgra_texture)?;
        crate::dxgi::readback_bgra_texture(
            &self.inner.device,
            &self.inner.context,
            Some(self),
            frame,
        )
    }

    fn ensure_owns_texture(
        &self,
        texture: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    ) -> Result<(), CaptureError> {
        // SAFETY: GetDevice on a live device child returns an AddRef'd owner device.
        let owner = unsafe { texture.GetDevice() }?;
        // COM identity: compare canonical IUnknown pointers.
        let owner: IUnknown = owner.cast()?;
        let ours: IUnknown = self.inner.device.cast()?;
        if owner.as_raw() != ours.as_raw() {
            return Err(CaptureError::Backend(
                "GPU frame texture belongs to a different D3D11 device".into(),
            ));
        }
        Ok(())
    }

    /// Allocates a GPU-default BGRA `ID3D11Texture2D` suitable as an owned copy of
    /// an acquired DXGI frame and as input to `ID3D11VideoProcessorBlt`.
    pub fn create_owned_bgra_texture(
        &self,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D, CaptureError> {
        create_default_bgra_texture(&self.inner.device, width, height)
    }
}

fn wide_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Test-only WARP (software) D3D11 device wrapped as a [`GpuDevice`].
/// `video_supported` only sets the reported flag (no real video engine).
#[cfg(test)]
pub(crate) fn warp_device_for_tests(video_supported: bool) -> Option<GpuDevice> {
    use windows::Win32::Graphics::{Direct3D::D3D_DRIVER_TYPE_WARP, Dxgi::IDXGIDevice};
    let mut device = None;
    let mut context = None;
    // SAFETY: WARP needs no adapter; out pointers are live locals.
    unsafe {
        D3D11CreateDevice(
            None::<&IDXGIAdapter>,
            D3D_DRIVER_TYPE_WARP,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .ok()?;
    }
    let device: ID3D11Device = device?;
    let context = context?;
    let dxgi: IDXGIDevice = device.cast().ok()?;
    // SAFETY: Live DXGI device.
    let adapter: IDXGIAdapter1 = unsafe { dxgi.GetAdapter() }.ok()?.cast().ok()?;
    GpuDevice::from_existing(device, context, &adapter, video_supported).ok()
}

/// Test-only GPU frame filled with `bgra` (native, pre-rotation layout).
#[cfg(test)]
pub(crate) fn test_frame(
    gpu: &GpuDevice,
    native_width: u32,
    native_height: u32,
    rotation: windows::Win32::Graphics::Dxgi::Common::DXGI_MODE_ROTATION,
    epoch: u64,
    bgra: &[u8],
) -> GpuCapturedFrame {
    let texture = gpu
        .create_owned_bgra_texture(native_width, native_height)
        .unwrap();
    {
        let _ctx = gpu.lock_context();
        // SAFETY: `bgra` covers native_height rows of native_width * 4 bytes.
        unsafe {
            gpu.context().UpdateSubresource(
                &texture,
                0,
                None,
                bgra.as_ptr().cast(),
                native_width * 4,
                0,
            );
        }
    }
    GpuCapturedFrame::from_texture(0, 1, epoch, rotation, gpu.adapter_luid(), texture)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapter_luid_round_trips_signed_and_packed_u64() {
        for (high, low, packed) in [
            (0i32, 0x0001_0d85u32, 0x0000_0000_0001_0d85u64),
            (1, 0xdead_beef, 0x0000_0001_dead_beef),
            (-1, 0x1234_5678, 0xffff_ffff_1234_5678),
        ] {
            let luid = AdapterLuid::new(high, low);
            assert_eq!(luid.as_u64(), packed);
            assert_eq!(AdapterLuid::from_u64(packed), luid);
            let win = luid.to_luid();
            assert_eq!(AdapterLuid::from_luid(win), luid);
        }
    }

    #[test]
    fn default_hevc_vendor_policy_restricts_to_verified_vendors() {
        assert!(GpuVendor::from_pci_id(0x1002).is_hevc_verified_default());
        assert_eq!(GpuVendor::from_pci_id(0x1002).as_str(), Some("AMD"));
        assert!(!GpuVendor::from_pci_id(0x10de).is_hevc_verified_default());
        assert_eq!(GpuVendor::from_pci_id(0x10de).as_str(), Some("NVIDIA"));
        assert!(!GpuVendor::from_pci_id(0x8086).is_hevc_verified_default());
        assert_eq!(GpuVendor::from_pci_id(0x8086).as_str(), Some("Intel"));
        assert!(!GpuVendor::from_pci_id(0x1414).is_hevc_verified_default());
        assert_eq!(GpuVendor::from_pci_id(0x1414).as_str(), None);
    }

    #[test]
    fn readback_bgra_is_upright_and_rejects_foreign_device_textures() {
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_ROTATE90,
        };
        let Some(gpu) = warp_device_for_tests(false) else {
            eprintln!("WARP unavailable; skipping");
            return;
        };
        // Native 3x2: pixel value = index + 1 (in every channel).
        let native: Vec<u8> = (1..=6u8).flat_map(|n| [n; 4]).collect();
        let frame = test_frame(&gpu, 3, 2, DXGI_MODE_ROTATION_IDENTITY, 4, &native);
        let raw = gpu.readback_bgra(&frame).unwrap();
        assert_eq!((raw.width, raw.height, raw.stride), (3, 2, 12));
        assert_eq!(raw.bgra, native);
        assert_eq!(raw.dirty_rects.len(), 1);

        let rotated = test_frame(&gpu, 3, 2, DXGI_MODE_ROTATION_ROTATE90, 4, &native);
        let raw = gpu.readback_bgra(&rotated).unwrap();
        assert_eq!((raw.width, raw.height), (2, 3));
        let firsts: Vec<u8> = raw.bgra.chunks(4).map(|p| p[0]).collect();
        assert_eq!(firsts, [4, 1, 5, 2, 6, 3]);

        // Encoder thread readback (device is multithread protected).
        let gpu2 = gpu.clone();
        let moved = frame.clone();
        let raw = std::thread::spawn(move || gpu2.readback_bgra(&moved).map(|r| r.bgra.clone()))
            .join()
            .unwrap()
            .unwrap();
        assert_eq!(raw, native);

        let other = warp_device_for_tests(false).unwrap();
        assert!(other.readback_bgra(&frame).is_err());
        // Distinct ID3D11Device instances on the same adapter get strictly increasing generations,
        // while clones preserve the exact same generation.
        assert_eq!(gpu.generation(), gpu.clone().generation());
        assert_eq!(gpu.adapter_luid(), other.adapter_luid());
        assert!(other.generation() > gpu.generation());
    }

    #[test]
    fn gpu_device_shares_single_dxgi_device_manager_and_serializes_lock_context() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Barrier,
        };

        let Some(gpu) = warp_device_for_tests(false) else {
            eprintln!("WARP unavailable; skipping");
            return;
        };

        // Lazy initialization: no IMFDXGIDeviceManager before first request.
        assert!(!gpu.has_dxgi_device_manager());
        {
            let guard = gpu.lock_context();
            assert!(!guard.mf_locked());
        }

        // First attachment creates ONE manager; repeated calls across clones & threads
        // return the exact same COM IUnknown identity.
        let mgr1 = gpu.dxgi_device_manager().unwrap();
        assert!(gpu.has_dxgi_device_manager());
        let mgr2 = gpu.clone().dxgi_device_manager().unwrap();
        let gpu_bg = gpu.clone();
        let mgr3_ptr = std::thread::spawn(move || {
            let m = gpu_bg.dxgi_device_manager().unwrap();
            let unk: IUnknown = m.cast().unwrap();
            unk.as_raw() as usize
        })
        .join()
        .unwrap();

        let unk1: IUnknown = mgr1.cast().unwrap();
        let unk2: IUnknown = mgr2.cast().unwrap();
        assert_eq!(unk1.as_raw(), unk2.as_raw());
        assert_eq!(unk1.as_raw() as usize, mgr3_ptr);

        // Distinct GpuDevice instances get their own distinct IMFDXGIDeviceManager.
        let other = warp_device_for_tests(false).unwrap();
        let other_mgr = other.dxgi_device_manager().unwrap();
        let other_unk: IUnknown = other_mgr.cast().unwrap();
        assert_ne!(unk1.as_raw(), other_unk.as_raw());

        // Even after `dxgi_device_manager()` is attached, `lock_context()` must NOT
        // block on `IMFDXGIDeviceManager::LockDevice` (prevents multi-millisecond
        // lock convoys behind MFT encode steps). Verify directly while a simulated
        // MFT thread holds `LockDevice` on the shared manager.
        {
            let guard = gpu.lock_context();
            assert!(!guard.mf_locked());
        }
        {
            use std::sync::mpsc;
            let (locked_tx, locked_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let gpu_mft = gpu.clone();
            let holder = std::thread::spawn(move || {
                let mgr = gpu_mft.dxgi_device_manager().unwrap();
                // SAFETY: Valid bound DXGI device manager.
                let handle = unsafe { mgr.OpenDeviceHandle() }.unwrap();
                let mut raw_dev: *mut std::ffi::c_void = std::ptr::null_mut();
                // SAFETY: Valid handle opened on `mgr`.
                unsafe {
                    mgr.LockDevice(handle, &ID3D11Device::IID, &mut raw_dev, true)
                        .unwrap();
                }
                let locked_dev =
                    (!raw_dev.is_null()).then(|| unsafe { ID3D11Device::from_raw(raw_dev) });
                locked_tx.send(()).unwrap();
                let _ = release_rx.recv();
                drop(locked_dev);
                // SAFETY: Matches the successful `LockDevice` and `OpenDeviceHandle` above.
                unsafe {
                    let _ = mgr.UnlockDevice(handle, false);
                    let _ = mgr.CloseDeviceHandle(handle);
                }
            });
            locked_rx.recv().unwrap();
            let start = std::time::Instant::now();
            let guard = gpu.lock_context();
            assert!(!guard.mf_locked());
            assert!(
                start.elapsed() < std::time::Duration::from_millis(50),
                "lock_context() must not block behind IMFDXGIDeviceManager::LockDevice"
            );
            drop(guard);
            release_tx.send(()).unwrap();
            holder.join().unwrap();
        }

        // Concurrent threads hammering `lock_context()` + immediate-context CopyResource
        // must be strictly mutually exclusive with zero deadlocks.
        const THREADS: usize = 4;
        const ITERS: usize = 40;
        let barrier = Arc::new(Barrier::new(THREADS));
        let active = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::with_capacity(THREADS);
        for _ in 0..THREADS {
            let gpu_t = gpu.clone();
            let barrier_t = Arc::clone(&barrier);
            let active_t = Arc::clone(&active);
            let max_t = Arc::clone(&max_concurrent);
            let done_t = Arc::clone(&completed);
            handles.push(std::thread::spawn(move || {
                let src = gpu_t.create_owned_bgra_texture(64, 64).unwrap();
                let dst = gpu_t.create_owned_bgra_texture(64, 64).unwrap();
                barrier_t.wait();
                for _ in 0..ITERS {
                    let guard = gpu_t.lock_context();
                    assert!(!guard.mf_locked());
                    let cur = active_t.fetch_add(1, Ordering::SeqCst) + 1;
                    max_t.fetch_max(cur, Ordering::SeqCst);
                    assert_eq!(cur, 1, "lock_context() must strictly serialize callers");
                    // SAFETY: Same-device 64x64 BGRA textures serialized under lock_context().
                    unsafe {
                        gpu_t.context().CopyResource(&dst, &src);
                        gpu_t.context().Flush();
                    }
                    std::thread::yield_now();
                    active_t.fetch_sub(1, Ordering::SeqCst);
                    drop(guard);
                    done_t.fetch_add(1, Ordering::Relaxed);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(completed.load(Ordering::SeqCst), THREADS * ITERS);
        assert_eq!(max_concurrent.load(Ordering::SeqCst), 1);
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }
}
