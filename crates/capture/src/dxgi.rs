mod desktop;
mod pointer;

use super::{
    display,
    gpu::{
        bgra_pool::create_default_bgra_texture, device::enable_multithread_protection, AdapterLuid,
        BgraPool, ContextLockGuard, GpuCapturedFrame, GpuCursorCompositor, GpuDevice,
    },
    CaptureError, CursorState, FrameSource, MonitorInfo, PictureSource, RawFrame, ReadBy, RectHint,
};
use std::{
    cell::RefCell,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tailnet_desk_protocol::DesktopKind;
use windows::{
    core::{Error, Interface},
    Win32::{
        Foundation::{E_ACCESSDENIED, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, HMODULE, RECT},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::*,
            Dxgi::{Common::*, *},
        },
    },
};

impl From<Error> for CaptureError {
    fn from(error: Error) -> Self {
        let error = Self::classify_windows_error(error);
        if matches!(error, Self::MemoryPressure) {
            crate::memory::allocation_failed();
        }
        error
    }
}

impl CaptureError {
    fn classify_windows_error(error: Error) -> Self {
        match error.code() {
            DXGI_ERROR_ACCESS_LOST
            | DXGI_ERROR_ACCESS_DENIED
            | E_ACCESSDENIED
            | DXGI_ERROR_SESSION_DISCONNECTED => Self::DesktopSwitchAccessLost,
            DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_RESET => Self::AccessLost,
            DXGI_ERROR_MODE_CHANGE_IN_PROGRESS => Self::DisplayModeChanged,
            DXGI_ERROR_UNSUPPORTED => Self::UnsupportedDxgi(error.to_string()),
            // E_OUTOFMEMORY alone can mean VRAM. Only explicit Win32 system
            // shortages should stop other outputs from allocating as well.
            code if code != E_OUTOFMEMORY && memory_errors().contains(&code) => {
                Self::MemoryPressure
            }
            _ => Self::Backend(error.to_string()),
        }
    }
}

/// Marks a failed texture creation. Opening the device again would not help, but
/// a lost device or desktop keeps its own error.
pub(crate) fn texture_error(error: CaptureError) -> CaptureError {
    match error {
        CaptureError::Backend(message) => CaptureError::TexturesUnavailable(message),
        other => other,
    }
}

fn memory_errors() -> [windows::core::HRESULT; 4] {
    use windows::Win32::Foundation::{
        ERROR_COMMITMENT_LIMIT, ERROR_NOT_ENOUGH_MEMORY, ERROR_NO_SYSTEM_RESOURCES,
    };
    [
        E_OUTOFMEMORY,
        ERROR_NOT_ENOUGH_MEMORY.to_hresult(),
        ERROR_NO_SYSTEM_RESOURCES.to_hresult(),
        ERROR_COMMITMENT_LIMIT.to_hresult(),
    ]
}

/// Whether this message of Windows is about missing memory. Its words depend on the language.
pub(crate) fn no_memory(message: &str) -> bool {
    memory_errors()
        .iter()
        .any(|code| message.contains(&code.to_string()))
}

/// A failed CPU copy is not evidence that the GPU or its textures are broken.
pub(super) fn cpu_error(error: Error) -> CaptureError {
    if memory_errors().contains(&error.code()) {
        crate::memory::allocation_failed();
        CaptureError::MemoryPressure
    } else {
        error.into()
    }
}

/// After a switch from CPU to GPU capture, moves the last desktop image over.
/// The cursor could otherwise not be redrawn until the desktop itself changes.
/// If there is no room for it on the GPU, it stays where it is.
fn adopt_cpu_desktop(
    cpu: &mut Option<desktop::Desktop>,
    gpu: &mut Option<GpuDesktop>,
    copy: impl FnOnce(&ID3D11Texture2D) -> Result<GpuDesktop, CaptureError>,
) -> Result<(), CaptureError> {
    if let Some(desktop) = cpu.as_ref().filter(|_| gpu.is_none()) {
        *gpu = Some(copy(desktop.image()).map_err(texture_error)?);
        *cpu = None;
    }
    Ok(())
}

/// Whether the cached desktop images are still what the screen shows after `error`.
/// A frame that only moved the pointer has no newer image.
fn keeps_images(info: &DXGI_OUTDUPL_FRAME_INFO, error: &CaptureError) -> bool {
    info.LastPresentTime == 0 && matches!(error, CaptureError::TexturesUnavailable(_))
}

/// What came first from a new duplication. For the log.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
enum FirstImage {
    #[default]
    None,
    WithoutTime,
    Timed,
}

impl FirstImage {
    fn note(&mut self, last_present_time: i64, image: bool) {
        if last_present_time != 0 {
            *self = Self::Timed;
        } else if image && *self == Self::None {
            *self = Self::WithoutTime;
        }
    }
}

/// The desktop or the monitors changed: an open capture is no longer valid.
pub(super) fn layout_changed(error: &CaptureError) -> bool {
    matches!(
        error,
        CaptureError::DesktopSwitchAccessLost
            | CaptureError::DisplayModeChanged
            | CaptureError::NoActiveOutputs
            | CaptureError::MonitorNotFound(_)
    )
}

/// The image that was read, once its frame is released. Both can fail, and a lost desktop or
/// device or a changed display mode must not be hidden by the other error.
fn released<T>(
    read: Result<T, CaptureError>,
    release: Result<(), CaptureError>,
) -> Result<T, CaptureError> {
    let lost = |e: &CaptureError| layout_changed(e) || matches!(e, CaptureError::AccessLost);
    match (read, release) {
        (Err(read), Err(release)) if lost(&read) && !lost(&release) => Err(read),
        (_, Err(release)) => Err(release),
        (read, Ok(())) => read,
    }
}

fn required<T>(value: Option<T>) -> Result<T, CaptureError> {
    value.ok_or_else(|| CaptureError::Backend("DXGI returned a null resource".into()))
}

fn with_legacy_duplication<T>(
    modern: windows::core::Result<T>,
    legacy: impl FnOnce() -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    match modern {
        Err(e) if matches!(e.code(), E_NOINTERFACE | E_NOTIMPL | DXGI_ERROR_UNSUPPORTED) => {
            legacy()
        }
        other => other,
    }
}

// windows-rs marks these interfaces Send. Multithread protection is enabled via
// SetMultithreadProtected(TRUE), and short GPU command-enqueue ops are serialized
// across Rust threads through `gpu_device.lock_context()` (in-process Mutex only;
// never held across synchronous `Map` waits, `ReleaseFrame`, or MFT calls).
struct SessionGraphics {
    duplication: IDXGIOutputDuplication,
    gpu_device: Option<GpuDevice>,
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    adapter_luid: AdapterLuid,
    video_supported: bool,
    multithread_protected: bool,
    rotation: DXGI_MODE_ROTATION,
}

impl SessionGraphics {
    pub(super) fn lock_context(&self) -> Option<ContextLockGuard<'_>> {
        self.gpu_device.as_ref().map(GpuDevice::lock_context)
    }
}

struct GpuDesktop {
    native_width: u32,
    native_height: u32,
    /// Strictly private to the capture thread; never handed out in `GpuCapturedFrame`.
    clean_bgra: ID3D11Texture2D,
    /// Per-frame output BGRA pool (with non-blocking standalone fallback when saturated).
    bgra_pool: BgraPool,
    /// A present was copied into clean_bgra but no lease was available to send it.
    pending_output: bool,
    cursor_compositor: GpuCursorCompositor,
    cpu_snapshots_since: Option<Instant>,
}

impl GpuDesktop {
    fn create(device: &ID3D11Device, width: u32, height: u32) -> Result<Self, CaptureError> {
        // Private VRAM texture matching the acquired BGRA extents.
        let clean_bgra = create_default_bgra_texture(device, width, height)?;
        let mut bgra_pool = BgraPool::default();
        bgra_pool.ensure_size(device, width, height)?;
        Ok(Self {
            native_width: width,
            native_height: height,
            clean_bgra,
            bgra_pool,
            pending_output: false,
            cursor_compositor: GpuCursorCompositor::new(),
            cpu_snapshots_since: None,
        })
    }

    /// Takes over the last desktop image of CPU capture.
    fn from_texture(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        gpu: Option<&GpuDevice>,
        source: &ID3D11Texture2D,
    ) -> Result<Self, CaptureError> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: Live texture; desc is a valid out parameter.
        unsafe { source.GetDesc(&mut desc) };
        let desktop = Self::create(device, desc.Width, desc.Height)?;
        let _ctx = gpu.map(GpuDevice::lock_context);
        // SAFETY: Distinct, unmapped same-device BGRA textures of identical dimensions.
        unsafe { context.CopyResource(&desktop.clean_bgra, source) };
        Ok(desktop)
    }
}

struct Session {
    desktop: Option<desktop::Desktop>,
    gpu_desktop: Option<GpuDesktop>,
    graphics: SessionGraphics,
    pointer: pointer::Pointer,
    present_count: u64,
    first: FirstImage,
}

fn create_d3d11_device_for_capture(
    adapter: &IDXGIAdapter,
) -> Result<(ID3D11Device, ID3D11DeviceContext, bool), CaptureError> {
    let try_create = |flags: D3D11_CREATE_DEVICE_FLAG| {
        let mut device = None;
        let mut context = None;
        // SAFETY: Explicit adapter requires UNKNOWN driver type. Both outputs are writable.
        unsafe {
            D3D11CreateDevice(
                adapter,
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
        Ok::<_, CaptureError>((required(device)?, required(context)?))
    };

    match try_create(D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT) {
        Ok((device, context)) => Ok((device, context, true)),
        Err(CaptureError::MemoryPressure) => Err(CaptureError::MemoryPressure),
        Err(_) => {
            // Fall back to BGRA-only on legacy/software adapters that reject VIDEO_SUPPORT
            // (e.g. E_INVALIDARG / DXGI_ERROR_UNSUPPORTED on WARP), preserving CPU capture.
            let (device, context) = try_create(D3D11_CREATE_DEVICE_BGRA_SUPPORT)?;
            Ok((device, context, false))
        }
    }
}

impl Session {
    fn create(output: &display::Output, allow_secure_desktop: bool) -> Result<Self, CaptureError> {
        // Enumeration restores its caller's context. Duplication must use the same
        // physical pixels even in a DPI-unaware host or after switching threads.
        let _dpi = display::physical_dpi()?;
        let adapter: IDXGIAdapter = output.adapter.cast()?;
        let (device, context, video_supported) = create_d3d11_device_for_capture(&adapter)?;
        let multithread_protected = enable_multithread_protection(&device, &context);
        // SAFETY: Live DXGI adapter descriptor query for LUID binding.
        let adapter_luid = unsafe { output.adapter.GetDesc1() }
            .map(|d| AdapterLuid::from_luid(d.AdapterLuid))
            .unwrap_or_default();
        crate::gdi::sync_thread_to_input_desktop(allow_secure_desktop)?;
        // Request conversion to the single format supported by the readback and GPU paths.
        // SAFETY: Device and output belong to the same adapter and the format slice
        // remains live throughout the call.
        let duplication = unsafe {
            let modern = output.output.cast::<IDXGIOutput5>().and_then(|iface| {
                iface.DuplicateOutput1(&device, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM])
            });
            with_legacy_duplication(modern, || {
                output
                    .output
                    .cast::<IDXGIOutput1>()?
                    .DuplicateOutput(&device)
            })?
        };
        // SAFETY: The freshly created duplication owns the mode descriptor.
        let rotation = unsafe { duplication.GetDesc() }.Rotation;
        // Construct GpuDevice once per created ID3D11Device so `generation()` stays
        // stable across frames of this Session and advances on `OutputCapture::reopen()`.
        let gpu_device = match GpuDevice::from_existing(
            device.clone(),
            context.clone(),
            &output.adapter,
            video_supported,
        ) {
            Err(CaptureError::MemoryPressure) => return Err(CaptureError::MemoryPressure),
            result => result.ok(),
        };
        Ok(Self {
            graphics: SessionGraphics {
                duplication,
                context,
                device,
                gpu_device,
                adapter_luid,
                video_supported,
                multithread_protected,
                rotation,
            },
            desktop: None,
            gpu_desktop: None,
            pointer: pointer::Pointer::default(),
            present_count: 0,
            first: FirstImage::default(),
        })
    }

    fn gpu_device(&self) -> Option<GpuDevice> {
        self.graphics.gpu_device.clone()
    }

    fn acquire_gpu(
        &mut self,
        monitor_id: u32,
        sequence: u64,
        epoch: u64,
        timeout_ms: u32,
        capture_cursor: bool,
    ) -> Result<Option<GpuCapturedFrame>, CaptureError> {
        if let Some(desktop) = &mut self.gpu_desktop {
            desktop.cpu_snapshots_since = None;
        }
        // Pointer-only refresh is only possible on top of a desktop image acquired
        // in the current epoch: `invalidate_caches` drops `gpu_desktop`.
        let mut refresh = self.pointer.needs_refresh(capture_cursor);
        if refresh {
            self.adopt_cpu_desktop()?;
            refresh = self.gpu_desktop.is_some();
        }
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // SAFETY: No frame is outstanding, and both out parameters are live and exclusive.
        if let Err(error) = unsafe {
            self.graphics.duplication.AcquireNextFrame(
                if refresh {
                    0
                } else {
                    bounded_timeout(timeout_ms)
                },
                &mut info,
                &mut resource,
            )
        } {
            if error.code() == DXGI_ERROR_WAIT_TIMEOUT {
                if refresh {
                    return self
                        .compose_gpu_frame(monitor_id, sequence, epoch, capture_cursor)
                        .map(Some);
                }
                return Ok(None);
            }
            self.gpu_desktop = None;
            self.desktop = None;
            return Err(error.into());
        }
        let guard = Acquired::new(self.graphics.duplication.clone());
        let updated = self.read_gpu_before_release(resource, &info, capture_cursor || refresh);
        let release = guard.release();
        if release.is_err() || updated.as_ref().is_err_and(|e| !keeps_images(&info, e)) {
            self.gpu_desktop = None;
            self.desktop = None;
        }
        if !released(updated, release)? {
            return Ok(None);
        }
        self.compose_gpu_frame(monitor_id, sequence, epoch, capture_cursor)
            .map(Some)
    }

    /// Copies the acquired DXGI desktop texture into an owned GPU BGRA texture
    /// strictly BEFORE `ReleaseFrame`, with zero full-frame CPU readback.
    fn read_gpu_before_release(
        &mut self,
        resource: Option<IDXGIResource>,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        emit_pointer: bool,
    ) -> Result<bool, CaptureError> {
        self.first.note(info.LastPresentTime, resource.is_some());
        self.pointer.update(&self.graphics.duplication, info)?;
        if info.LastPresentTime != 0 {
            self.present_count = self.present_count.saturating_add(1);
        }
        if info.LastPresentTime == 0 && emit_pointer {
            self.adopt_cpu_desktop()?;
        }
        match desktop::frame_action(info, self.gpu_desktop.is_some(), emit_pointer) {
            desktop::FrameAction::Skip => Ok(false),
            desktop::FrameAction::Reuse => Ok(true),
            desktop::FrameAction::Update => {
                let source: ID3D11Texture2D = required(resource)?.cast()?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                // SAFETY: Valid acquired desktop texture.
                unsafe { source.GetDesc(&mut desc) };
                if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
                    return Err(CaptureError::UnsupportedFormat(format!(
                        "{:?}",
                        desc.Format
                    )));
                }
                // The new present supersedes any CPU staging image.
                self.desktop = None;
                let need_alloc = self
                    .gpu_desktop
                    .as_ref()
                    .is_none_or(|d| d.native_width != desc.Width || d.native_height != desc.Height);
                if need_alloc {
                    // The old size can no longer be presented. Reclaim its surfaces
                    // before allocating the replacement, not after it succeeds.
                    self.gpu_desktop = None;
                    self.gpu_desktop = Some(
                        GpuDesktop::create(&self.graphics.device, desc.Width, desc.Height)
                            .map_err(texture_error)?,
                    );
                }
                let gpu_desktop = required(self.gpu_desktop.as_ref())?;
                {
                    let _ctx = self.graphics.lock_context();
                    // SAFETY: Both textures are same-device BGRA of identical dimensions.
                    unsafe {
                        self.graphics
                            .context
                            .CopyResource(&gpu_desktop.clean_bgra, &source);
                    }
                }
                Ok(true)
            }
        }
    }

    fn compose_gpu_surface(
        &mut self,
        monitor_id: u32,
        sequence: u64,
        epoch: u64,
        capture_cursor: bool,
        mutate_pointer: bool,
    ) -> Result<GpuCapturedFrame, CaptureError> {
        let gpu_desktop = required(self.gpu_desktop.as_mut())?;
        let native_width = gpu_desktop.native_width;
        let native_height = gpu_desktop.native_height;
        let rotation = self.graphics.rotation;

        // Always lease an exclusive BGRA output slot (or standalone fallback) so
        // `clean_bgra` remains strictly private to the capture thread and in-flight
        // frames in the encoder are never overwritten.
        let lease = match gpu_desktop.bgra_pool.acquire_for_size(
            &self.graphics.device,
            native_width,
            native_height,
        ) {
            Err(CaptureError::OutputBusy) => {
                // A rejected preview is not sustained CPU use and must not retire
                // the pool. Only a live picture needs replay on the next poll.
                gpu_desktop.cpu_snapshots_since = None;
                gpu_desktop.pending_output |= mutate_pointer;
                return Err(CaptureError::OutputBusy);
            }
            result => result.map_err(texture_error)?,
        };
        let overlay = self.pointer.gpu_overlay(capture_cursor);

        // 1. If a cursor overlay is active, stage ONLY the tiny cursor patch from
        //    `clean_bgra` (eliminating any RAW hazard against full-frame CopyResource
        //    into `lease`) and run synchronous `Map(READ_WRITE)` + CPU blend + `Unmap`
        //    WITHOUT holding `context_lock` (`SetMultithreadProtected(TRUE)` guards D3D11).
        let prepared_patch = if let Some(overlay) = overlay {
            gpu_desktop.cursor_compositor.prepare_patch_from_source(
                &self.graphics.device,
                &self.graphics.context,
                self.graphics.gpu_device.as_ref(),
                &gpu_desktop.clean_bgra,
                native_width,
                native_height,
                rotation,
                overlay,
            )?
        } else {
            None
        };

        // 2. Under a brief, non-blocking GPU-enqueue-only `context_lock` (zero `Map`),
        //    enqueue the full-frame BGRA copy and overlay the blended cursor patch.
        {
            let _ctx = self.graphics.lock_context();
            // SAFETY: Identical VRAM BGRA textures on the same device.
            unsafe {
                self.graphics
                    .context
                    .CopyResource(lease.texture(), &gpu_desktop.clean_bgra);
            }
            if let Some(patch) = &prepared_patch {
                gpu_desktop.cursor_compositor.upload_prepared_patch(
                    &self.graphics.context,
                    lease.texture(),
                    patch,
                )?;
            }
        }
        let cursor_rect = prepared_patch.map(|patch| patch.upright);

        let cursor = if mutate_pointer {
            gpu_desktop.pending_output = false;
            self.pointer.record_gpu_frame(capture_cursor, cursor_rect)
        } else {
            self.pointer.position.filter(|_| capture_cursor)
        };
        let mut frame = GpuCapturedFrame::from_lease(
            monitor_id,
            sequence,
            epoch,
            rotation,
            self.graphics.adapter_luid,
            lease,
        );
        frame.timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        frame.cursor = cursor;
        frame.cursor_rect = cursor_rect;
        Ok(frame)
    }

    fn compose_gpu_frame(
        &mut self,
        monitor_id: u32,
        sequence: u64,
        epoch: u64,
        capture_cursor: bool,
    ) -> Result<GpuCapturedFrame, CaptureError> {
        self.compose_gpu_surface(monitor_id, sequence, epoch, capture_cursor, true)
    }

    fn snapshot_gpu(
        &mut self,
        monitor_id: u32,
        sequence: u64,
        epoch: u64,
        capture_cursor: bool,
    ) -> Result<Option<RawFrame>, CaptureError> {
        let Some(desktop) = &mut self.gpu_desktop else {
            return Ok(None);
        };
        if desktop.bgra_pool.pool_id().is_none()
            || crate::gpu::sustained_cpu_use(&mut desktop.cpu_snapshots_since, Instant::now())
        {
            // Repeated CPU keyframes of an unchanged desktop need only one
            // clean image, not the GPU output pool and a new readback each time.
            self.transfer_gpu_desktop()?;
            return self
                .cached()
                .map(|image| image.snapshot(monitor_id, sequence, capture_cursor))
                .transpose();
        }
        let gpu_frame =
            self.compose_gpu_surface(monitor_id, sequence, epoch, capture_cursor, false)?;
        self.readback_gpu_frame(&gpu_frame).map(Some)
    }

    /// The last desktop image as a GPU frame, for a keyframe while nothing changes. Only
    /// right after an acquisition that found nothing newer: then the screen still shows it.
    /// An image from before a pause or another desktop is gone, see `invalidate_caches`.
    fn kept_gpu_frame(
        &mut self,
        monitor_id: u32,
        sequence: u64,
        epoch: u64,
        capture_cursor: bool,
    ) -> Result<Option<GpuCapturedFrame>, CaptureError> {
        self.adopt_cpu_desktop()?;
        if self.gpu_desktop.is_none() {
            return Ok(None);
        }
        self.compose_gpu_frame(monitor_id, sequence, epoch, capture_cursor)
            .map(Some)
    }

    fn adopt_cpu_desktop(&mut self) -> Result<(), CaptureError> {
        let graphics = &self.graphics;
        adopt_cpu_desktop(&mut self.desktop, &mut self.gpu_desktop, |image| {
            GpuDesktop::from_texture(
                &graphics.device,
                &graphics.context,
                graphics.gpu_device.as_ref(),
                image,
            )
        })
    }

    /// `image` as a GPU frame. It is upright already, and the pointer stays as it is in there.
    /// So it never becomes `gpu_desktop`, on which the pointer would be drawn once more.
    fn upload(&self, image: &RawFrame, epoch: u64) -> Result<GpuCapturedFrame, CaptureError> {
        let row = u64::from(image.width) * 4;
        if image.width == 0
            || image.height == 0
            || u64::from(image.stride) < row
            || (image.bgra.len() as u64) < u64::from(image.stride) * u64::from(image.height)
        {
            return Err(CaptureError::Backend("incomplete image".into()));
        }
        let texture = create_default_bgra_texture(&self.graphics.device, image.width, image.height)
            .map_err(texture_error)?;
        {
            let _ctx = self.graphics.lock_context();
            // SAFETY: The texture has the size of the image, and all rows were checked above.
            unsafe {
                self.graphics.context.UpdateSubresource(
                    &texture,
                    0,
                    None,
                    image.bgra.as_ptr().cast(),
                    image.stride,
                    0,
                );
            }
        }
        let mut frame = GpuCapturedFrame::from_texture(
            image.monitor_id,
            image.sequence,
            epoch,
            DXGI_MODE_ROTATION_IDENTITY,
            self.graphics.adapter_luid,
            texture,
        );
        frame.timestamp_ms = image.timestamp_ms;
        frame.cursor = image.cursor;
        frame.cursor_rect = image.cursor_rect;
        Ok(frame)
    }

    /// [`Self::adopt_cpu_desktop`] for a switch from GPU to CPU capture.
    fn adopt_gpu_desktop(&mut self) -> Result<(), CaptureError> {
        if let Err(error) = self.transfer_gpu_desktop() {
            if matches!(error, CaptureError::MemoryPressure) {
                return Err(error);
            }
            tracing::debug!(%error, "GPU desktop image not read back");
        }
        Ok(())
    }

    fn transfer_gpu_desktop(&mut self) -> Result<(), CaptureError> {
        let Some(gpu) = self.gpu_desktop.as_mut().filter(|_| self.desktop.is_none()) else {
            return Ok(());
        };
        // Keep the only clean image until staging succeeds, but make room for
        // it first. Queued frames own their textures independently of the pool.
        gpu.bgra_pool.reset();
        gpu.cursor_compositor.reset();
        self.desktop = Some(desktop::Desktop::from_texture(
            &self.graphics.device,
            &self.graphics.context,
            self.graphics.gpu_device.as_ref(),
            self.graphics.rotation,
            &gpu.clean_bgra,
        )?);
        self.gpu_desktop = None;
        Ok(())
    }

    /// Drops every cached desktop image (CPU snapshot pixels and the GPU
    /// `clean_bgra` / `bgra_pool` state) and the last cursor overlay.
    ///
    /// Until DXGI presents a NEW desktop image (`LastPresentTime != 0`),
    /// pointer-only acquisitions map to `FrameAction::Skip` (`Ok(None)`),
    /// pointer refreshes are disabled, and cached snapshots return `None`.
    /// Frames already handed out keep their leased textures alive via `BgraLease`,
    /// while the next desktop update allocates a fresh `GpuDesktop` so they are
    /// never overwritten with or confused for new-epoch content.
    fn invalidate_caches(&mut self) {
        self.drop_images();
        self.pointer.forget_overlay();
    }

    fn drop_images(&mut self) {
        self.desktop = None;
        self.gpu_desktop = None;
        self.present_count = 0;
    }

    /// Keeps the duplication alive, but drops the cached DXGI images: a later DXGI delta
    /// must not diverge from the GDI image that is sent now.
    fn replace_images(
        &mut self,
        capture_cursor: bool,
        image: Result<RawFrame, CaptureError>,
    ) -> Result<RawFrame, CaptureError> {
        let frame = self.pointer.settle_gdi_image(capture_cursor, image)?;
        self.drop_images();
        Ok(frame)
    }

    /// Lazy full-frame staging readback used only when the 4-tier ladder falls
    /// back to CPU H.264 / DirtyRect Zlib (or `SharpText`).
    fn readback_gpu_frame(&self, frame: &GpuCapturedFrame) -> Result<RawFrame, CaptureError> {
        readback_bgra_texture(
            &self.graphics.device,
            &self.graphics.context,
            self.graphics.gpu_device.as_ref(),
            frame,
        )
    }

    fn acquire(
        &mut self,
        monitor_id: u32,
        sequence: u64,
        timeout_ms: u32,
        capture_cursor: bool,
    ) -> Result<Option<RawFrame>, CaptureError> {
        // Poll for a newer desktop on mode changes, even if the screen is idle.
        let mut refresh = self.pointer.needs_refresh(capture_cursor);
        if refresh {
            self.adopt_gpu_desktop()?;
            refresh = self.desktop.is_some();
        }
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // SAFETY: No frame is outstanding, and both out parameters are live and exclusive.
        if let Err(error) = unsafe {
            self.graphics.duplication.AcquireNextFrame(
                if refresh {
                    0
                } else {
                    bounded_timeout(timeout_ms)
                },
                &mut info,
                &mut resource,
            )
        } {
            if error.code() == DXGI_ERROR_WAIT_TIMEOUT {
                if refresh {
                    return self
                        .frame(monitor_id, sequence, capture_cursor, Vec::new())
                        .map(Some);
                }
                return Ok(None);
            }
            // A failed acquisition can invalidate the image even when the
            // driver reports a device error other than ACCESS_LOST.
            self.desktop = None;
            self.gpu_desktop = None;
            return Err(error.into());
        }
        let guard = Acquired::new(self.graphics.duplication.clone());
        let dirty = self.read(resource, &info, capture_cursor || refresh);
        let release = guard.release();
        if release.is_err() || dirty.is_err() {
            // Invalidating the baseline prevents the next delta from skipping a lost update.
            self.desktop = None;
            self.gpu_desktop = None;
        }
        released(dirty, release)?
            .map(|rects| self.frame(monitor_id, sequence, capture_cursor, rects))
            .transpose()
    }

    fn read(
        &mut self,
        resource: Option<IDXGIResource>,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        emit_pointer: bool,
    ) -> Result<Option<Vec<RectHint>>, CaptureError> {
        self.first.note(info.LastPresentTime, resource.is_some());
        // DXGI only supplies changed shapes. Keep tracking them for re-enabling capture.
        self.pointer.update(&self.graphics.duplication, info)?;
        if info.LastPresentTime != 0 {
            self.present_count = self.present_count.saturating_add(1);
        }
        if info.LastPresentTime == 0 && emit_pointer {
            self.adopt_gpu_desktop()?;
        }
        match desktop::frame_action(info, self.desktop.is_some(), emit_pointer) {
            desktop::FrameAction::Skip => Ok(None),
            desktop::FrameAction::Reuse => Ok(Some(Vec::new())),
            desktop::FrameAction::Update => {
                // A new present makes the old GPU image stale even if the CPU
                // staging allocation fails. Release it before that allocation.
                self.gpu_desktop = None;
                let hints =
                    desktop::Desktop::update(&mut self.desktop, &self.graphics, resource, info)?;
                Ok(Some(hints))
            }
        }
    }

    fn cached(&mut self) -> Option<CachedDesktop<'_>> {
        let desktop = self.desktop.as_ref()?;
        Some(CachedDesktop {
            size: desktop.dimensions(),
            pixels: &desktop.pixels,
            pointer: &mut self.pointer,
        })
    }

    fn frame(
        &mut self,
        monitor_id: u32,
        sequence: u64,
        capture_cursor: bool,
        dirty_rects: Vec<RectHint>,
    ) -> Result<RawFrame, CaptureError> {
        required(self.cached())?.compose(monitor_id, sequence, capture_cursor, dirty_rects)
    }
}

// Borrow only CPU data. A keyframe request must never block on GPU acquisition.
struct CachedDesktop<'a> {
    size: (u32, u32),
    pixels: &'a [u8],
    pointer: &'a mut pointer::Pointer,
}

impl CachedDesktop<'_> {
    fn snapshot(
        self,
        id: u32,
        sequence: u64,
        capture_cursor: bool,
    ) -> Result<RawFrame, CaptureError> {
        let (width, height) = self.size;
        let stride = width
            .checked_mul(4)
            .ok_or_else(|| CaptureError::Backend("invalid pitch".into()))?;
        let mut bgra = crate::take_bgra_copy(self.pixels)?;
        let (cursor, cursor_rect) = self
            .pointer
            .preview(capture_cursor, width, height, &mut bgra);
        Ok(RawFrame {
            sequence,
            monitor_id: id,
            width,
            height,
            stride,
            timestamp_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            bgra,
            dirty_rects: vec![RectHint {
                x: 0,
                y: 0,
                width,
                height,
            }],
            cursor,
            cursor_rect,
        })
    }

    fn compose(
        self,
        monitor_id: u32,
        sequence: u64,
        capture_cursor: bool,
        mut dirty_rects: Vec<RectHint>,
    ) -> Result<RawFrame, CaptureError> {
        let (width, height) = self.size;
        let stride = width
            .checked_mul(4)
            .ok_or_else(|| CaptureError::Backend("invalid pitch".into()))?;
        // RawFrame owns a packed image. The clean desktop survives cursor-only updates.
        let mut bgra = crate::take_bgra_copy(self.pixels)?;
        let (cursor, cursor_rect) = self.pointer.apply_with_rect(
            capture_cursor,
            width,
            height,
            &mut bgra,
            &mut dirty_rects,
        );
        Ok(RawFrame {
            sequence,
            monitor_id,
            width,
            height,
            stride,
            timestamp_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            bgra,
            dirty_rects,
            cursor,
            cursor_rect,
        })
    }
}
/// Full-frame staging readback of a GPU BGRA frame into an upright [`RawFrame`].
///
/// `device`/`context` must own `frame.bgra_texture` (checked by
/// [`GpuDevice::readback_bgra`]). Immediate-context `CopyResource` is serialized
/// via `gpu_device.lock_context()` when provided; `Map`/`Unmap` and the CPU row
/// copy loop run outside `context_lock` on a private staging texture.
pub(crate) fn readback_bgra_texture(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    gpu_device: Option<&GpuDevice>,
    frame: &GpuCapturedFrame,
) -> Result<RawFrame, CaptureError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: frame.native_width,
        Height: frame.native_height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut source_desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: Live texture; desc is a valid out parameter.
    unsafe { frame.bgra_texture.GetDesc(&mut source_desc) };
    if (source_desc.Width, source_desc.Height, source_desc.Format)
        != (
            frame.native_width,
            frame.native_height,
            DXGI_FORMAT_B8G8R8A8_UNORM,
        )
    {
        return Err(CaptureError::Backend(
            "GPU frame metadata does not match its BGRA texture".into(),
        ));
    }
    let mut staging = None;
    // SAFETY: Valid staging readback descriptor matching the GPU texture.
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .map_err(|error| texture_error(error.into()))?;
    }
    let staging = required(staging)?;
    let surface = Surface {
        width: frame.native_width,
        height: frame.native_height,
        rotation: frame.rotation,
    };
    let (up_w, up_h) = surface.dimensions();
    let len = crate::codec::image_len(up_w, up_h)?;
    let row_bytes = crate::codec::image_len(frame.native_width, 1)?;
    let mut bgra = crate::take_bgra_buf(len)?;
    {
        let _ctx = gpu_device.map(GpuDevice::lock_context);
        // SAFETY: Distinct same-device BGRA textures of identical dimensions.
        unsafe {
            context.CopyResource(&staging, &frame.bgra_texture);
        }
    }
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: `staging` is a fresh private CPU-readable texture and is unmapped;
    // `SetMultithreadProtected(TRUE)` guards D3D11 Map/Unmap without holding
    // `context_lock` across the GPU wait or full-frame CPU copy loop.
    unsafe {
        context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(cpu_error)?;
    }
    {
        let _guard = Mapping(context, &staging);
        let pitch = mapped.RowPitch as usize;
        if mapped.pData.is_null()
            || pitch < row_bytes
            || pitch
                .checked_mul(frame.native_height as usize)
                .is_none_or(|n| n > isize::MAX as usize)
        {
            return Err(CaptureError::Backend(
                "invalid GPU readback staging map".into(),
            ));
        }
        for y in 0..frame.native_height {
            let offset = y as usize * pitch;
            // SAFETY: Valid mapped row within `[0..native_height * pitch)`.
            let row = unsafe {
                std::slice::from_raw_parts(mapped.pData.cast::<u8>().add(offset), row_bytes)
            };
            surface.copy_row(0, y, row, &mut bgra);
        }
    }
    let stride = up_w
        .checked_mul(4)
        .ok_or_else(|| CaptureError::Backend("invalid readback stride".into()))?;
    Ok(RawFrame {
        sequence: frame.sequence,
        monitor_id: frame.monitor_id,
        width: up_w,
        height: up_h,
        stride,
        timestamp_ms: frame.timestamp_ms,
        bgra,
        dirty_rects: vec![RectHint {
            x: 0,
            y: 0,
            width: up_w,
            height: up_h,
        }],
        cursor: frame.cursor,
        cursor_rect: frame.cursor_rect,
    })
}

fn bounded_timeout(timeout_ms: u32) -> u32 {
    timeout_ms.min(1000)
}

struct Mapping<'a>(&'a ID3D11DeviceContext, &'a ID3D11Texture2D);
impl Drop for Mapping<'_> {
    fn drop(&mut self) {
        // SAFETY: Guard created only after a successful Map of subresource zero. No row escapes.
        unsafe { self.0.Unmap(self.1, 0) };
    }
}

struct Acquired(Option<IDXGIOutputDuplication>);
impl Acquired {
    fn new(duplication: IDXGIOutputDuplication) -> Self {
        Self(Some(duplication))
    }

    fn release(mut self) -> Result<(), CaptureError> {
        let duplication = required(self.0.take())?;
        // SAFETY: Taking the interface consumes the only outstanding acquisition.
        // `ReleaseFrame()` is an `IDXGIOutputDuplication` call and does not need `context_lock`.
        unsafe { duplication.ReleaseFrame()? };
        Ok(())
    }
}
impl Drop for Acquired {
    fn drop(&mut self) {
        if let Some(duplication) = self.0.take() {
            // SAFETY: Unwinding before explicit release leaves the acquired frame outstanding.
            let _ = unsafe { duplication.ReleaseFrame() };
        }
    }
}
#[derive(Clone, Copy)]
struct Surface {
    width: u32,
    height: u32,
    rotation: DXGI_MODE_ROTATION,
}
impl Surface {
    fn dimensions(self) -> (u32, u32) {
        match self.rotation {
            DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270 => (self.height, self.width),
            _ => (self.width, self.height),
        }
    }

    fn point(self, x: u32, y: u32) -> (u32, u32) {
        match self.rotation {
            DXGI_MODE_ROTATION_ROTATE90 => (self.height - 1 - y, x),
            DXGI_MODE_ROTATION_ROTATE180 => (self.width - 1 - x, self.height - 1 - y),
            DXGI_MODE_ROTATION_ROTATE270 => (y, self.width - 1 - x),
            _ => (x, y),
        }
    }

    fn copy_row(self, left: u32, y: u32, row: &[u8], dest: &mut [u8]) {
        if self.rotation == DXGI_MODE_ROTATION_IDENTITY
            || self.rotation == DXGI_MODE_ROTATION_UNSPECIFIED
        {
            let start = (y as usize * self.width as usize + left as usize) * 4;
            dest[start..start + row.len()].copy_from_slice(row);
        } else {
            let (width, _) = self.dimensions();
            for (x, pixel) in row.as_chunks::<4>().0.iter().enumerate() {
                let (dx, dy) = self.point(left + x as u32, y);
                let offset = (dy as usize * width as usize + dx as usize) * 4;
                dest[offset..offset + 4].copy_from_slice(pixel);
            }
        }
    }

    fn hint(self, r: RECT) -> Option<RectHint> {
        if r.left < 0
            || r.top < 0
            || r.right <= r.left
            || r.bottom <= r.top
            || r.right as u32 > self.width
            || r.bottom as u32 > self.height
        {
            return None;
        }
        let (x1, y1) = self.point(r.left as u32, r.top as u32);
        let (x2, y2) = self.point(r.right as u32 - 1, r.bottom as u32 - 1);
        Some(RectHint {
            x: x1.min(x2),
            y: y1.min(y2),
            width: x1.abs_diff(x2) + 1,
            height: y1.abs_diff(y2) + 1,
        })
    }
}

pub(super) struct CursorBakedObservation<'a> {
    pub(super) dxgi_active: bool,
    pub(super) present_count: u64,
    pub(super) raw_hw_visible: Option<bool>,
    pub(super) monitor: Option<&'a MonitorInfo>,
}

/// A lost duplication keeps its sequence but never its pixels or pointer state.
#[derive(Default)]
pub(super) struct OutputCapture {
    session: Option<Session>,
    initial: FirstFrame,
    fallback: Option<crate::gdi::GdiCapture>,
    monitor: Option<MonitorInfo>,
    unsupported: bool,
    suspended: bool,
    sequence: u64,
    allow_secure_desktop: bool,
    winlogon_fallback: bool,
    dxgi_retry: Option<Instant>,
    /// Errors of DXGI since its last image. Survives `close()`/`reopen()`: opening it anew
    /// is what follows the first one.
    dxgi_failures: u8,
    /// Last GDI image taken only because the cursor moved.
    cursor_snapshot: Option<Instant>,
    /// GPU capture could not create its textures. Until then only CPU capture is
    /// used. Survives `close()`/`reopen()`: a new device has no more memory.
    gpu_retry: Option<Instant>,
    /// Why it rests until then, for the log.
    gpu_paused_for: &'static str,
    /// Media epoch stamped onto GPU frames; survives `close()`/`reopen()`.
    epoch: u64,
    read: ReadBy,
}

const DXGI_RETRY_INTERVAL: Duration = Duration::from_secs(3);
const GPU_RETRY_INTERVAL: Duration = Duration::from_secs(10);
/// Same pace as continuous GDI capture of the desktop.
const CURSOR_SNAPSHOT_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Default)]
struct FirstFrame {
    waits: u8,
    waited_ms: u32,
    sent: bool,
}

impl FirstFrame {
    fn timeout(&self, requested: u32) -> u32 {
        if self.sent {
            requested
        } else {
            requested.min(120u32.saturating_sub(self.waited_ms))
        }
    }

    fn needs_snapshot(&mut self, waited_ms: u32) -> bool {
        if self.sent {
            return false;
        }
        self.waits = self.waits.saturating_add(1);
        self.waited_ms = self.waited_ms.saturating_add(waited_ms);
        self.waits >= 3 || self.waited_ms >= 120
    }
}

fn persistent_unsupported<T>(
    mut duplicate: impl FnMut() -> Result<T, CaptureError>,
) -> Result<Option<T>, CaptureError> {
    // Retry only the specific unsupported-mode error. Never fall back on desktop denial.
    match duplicate() {
        Err(CaptureError::UnsupportedDxgi(_)) => match duplicate() {
            Err(CaptureError::UnsupportedDxgi(_)) => Ok(None),
            other => other.map(Some),
        },
        other => other.map(Some),
    }
}

impl OutputCapture {
    fn needs_gdi(&self, error: &CaptureError) -> bool {
        // An acquired texture with the wrong format cannot be read on this session,
        // nor can any without a texture to copy it to.
        matches!(
            error,
            CaptureError::UnsupportedFormat(_) | CaptureError::TexturesUnavailable(_)
        ) || (self.unsupported && matches!(error, CaptureError::UnsupportedDxgi(_)))
    }

    /// The first image came from GDI and DXGI has presented none since. Without a
    /// desktop to draw on, a moved cursor needs another GDI image.
    fn cursor_needs_snapshot(&self, cached: bool, moved: bool, now: Instant) -> bool {
        self.initial.sent
            && !cached
            && moved
            && self
                .cursor_snapshot
                .is_none_or(|at| now.saturating_duration_since(at) >= CURSOR_SNAPSHOT_INTERVAL)
    }

    pub(super) fn open_with_policy(
        output: display::Output,
        allow_secure_desktop: bool,
    ) -> Result<Self, CaptureError> {
        let mut capture = Self {
            allow_secure_desktop,
            ..Default::default()
        };
        capture.reopen(output)?;
        Ok(capture)
    }

    pub(super) fn set_allow_secure_desktop(&mut self, allow: bool) {
        self.allow_secure_desktop = allow;
        if let Some(gdi) = self.fallback.as_mut() {
            gdi.set_allow_secure_desktop(allow);
        }
    }

    #[cfg(test)]
    pub(super) fn allow_secure_desktop(&self) -> bool {
        self.allow_secure_desktop
    }

    pub(super) fn needs_dxgi_resume(&self) -> bool {
        self.resume_due(Instant::now())
    }

    fn resume_due(&self, now: Instant) -> bool {
        self.winlogon_fallback || self.dxgi_retry.is_some_and(|deadline| now >= deadline)
    }

    pub(super) fn matches(&self, m: &MonitorInfo) -> bool {
        (self.session.is_some() || self.fallback.is_some()) && self.monitor.as_ref() == Some(m)
    }

    pub(super) fn close(&mut self) {
        self.session = None;
        self.initial = FirstFrame::default();
        self.fallback = None;
        self.unsupported = false;
        self.winlogon_fallback = false;
        self.dxgi_retry = None;
    }

    pub(super) fn suspend(&mut self) {
        self.close();
        self.suspended = true;
    }

    pub(super) fn suspended(&self) -> bool {
        self.suspended
    }

    pub(super) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Starts media epoch `epoch`: drops every cached desktop image (CPU and
    /// GPU) so neither cached snapshots nor pointer-only refreshes can replay
    /// a previous-epoch screen, and re-arms first-frame handling so an idle
    /// desktop still receives a FRESH snapshot (DXGI present or GDI) instead.
    /// The duplication itself is kept; sequence numbers continue.
    pub(super) fn invalidate_epoch(&mut self, epoch: u64) {
        self.epoch = epoch;
        if let Some(session) = self.session.as_mut() {
            session.invalidate_caches();
        }
        if let Some(gdi) = self.fallback.as_mut() {
            gdi.reset_throttle();
        }
        self.initial = FirstFrame::default();
    }

    /// DXGI could not be tried again. GDI capture that still works goes on, and
    /// the next try is one interval away.
    pub(super) fn keep_fallback(
        &mut self,
        error: CaptureError,
        now: Instant,
    ) -> Result<(), CaptureError> {
        if self.dxgi_retry.is_none()
            || layout_changed(&error)
            || matches!(error, CaptureError::MemoryPressure)
        {
            return Err(error);
        }
        tracing::debug!(%error, "DXGI still unavailable; GDI capture continues");
        self.dxgi_retry = Some(now + DXGI_RETRY_INTERVAL);
        Ok(())
    }

    fn enter_gdi_after_error(
        &mut self,
        winlogon: bool,
        error: &CaptureError,
    ) -> Result<(), CaptureError> {
        // CPU staging can run out of memory too. Notify the encoder before
        // enter_gdi closes the session and drops our handle to its device.
        if matches!(
            error,
            CaptureError::TexturesUnavailable(message) | CaptureError::Backend(message)
                if no_memory(message)
        ) {
            if let Some(device) = self.session.as_ref().and_then(Session::gpu_device) {
                device.set_capture_memory_pressure(true);
            }
        }
        self.enter_gdi(winlogon)
    }

    fn enter_gdi(&mut self, winlogon: bool) -> Result<(), CaptureError> {
        self.close();
        let monitor = self.monitor.clone().ok_or(CaptureError::NoActiveOutputs)?;
        self.fallback = Some(crate::gdi::GdiCapture::open_with_policy(
            monitor,
            self.allow_secure_desktop,
        )?);
        self.winlogon_fallback = winlogon;
        if !winlogon {
            self.dxgi_retry = Some(Instant::now() + DXGI_RETRY_INTERVAL);
        }
        self.suspended = false;
        Ok(())
    }

    pub(super) fn reopen(&mut self, output: display::Output) -> Result<(), CaptureError> {
        if self.dxgi_retry.is_some()
            && self.matches(&output.info)
            && crate::gdi::sync_thread_to_input_desktop(self.allow_secure_desktop)?
                == DesktopKind::Default
        {
            // One probe per interval. Preserve the working GDI surface in unsupported modes.
            match Session::create(&output, self.allow_secure_desktop) {
                Ok(session) => {
                    self.close();
                    self.session = Some(session);
                }
                Err(error) => return self.keep_fallback(error, Instant::now()),
            }
            return Ok(());
        }
        // DXGI permits only one duplication per process on this output.
        self.close();
        self.monitor = Some(output.info.clone());
        let desktop = crate::gdi::sync_thread_to_input_desktop(self.allow_secure_desktop)?;
        if self.allow_secure_desktop && desktop == DesktopKind::Winlogon {
            return self.enter_gdi(true);
        }
        let allow = self.allow_secure_desktop;
        self.session = match persistent_unsupported(|| Session::create(&output, allow)) {
            Ok(session) => session,
            Err(
                CaptureError::DesktopSwitchAccessLost
                | CaptureError::UnsupportedDxgi(_)
                | CaptureError::Backend(_),
            ) if self.allow_secure_desktop
                && crate::gdi::sync_thread_to_input_desktop(true).ok()
                    == Some(DesktopKind::Winlogon) =>
            {
                return self.enter_gdi(true);
            }
            Err(error) => return Err(error),
        };
        if self.session.is_none() {
            return self.enter_gdi(false);
        }
        self.suspended = false;
        Ok(())
    }

    /// `key`: the image that is still on the screen will do as well.
    pub(super) fn capture(
        &mut self,
        id: u32,
        timeout_ms: u32,
        capture_cursor: bool,
        key: bool,
    ) -> Result<Option<RawFrame>, CaptureError> {
        let desktop = crate::gdi::sync_thread_to_input_desktop(self.allow_secure_desktop)?;
        self.acquire_cpu(id, timeout_ms, capture_cursor, key, desktop)
    }

    fn acquire_cpu(
        &mut self,
        id: u32,
        timeout_ms: u32,
        capture_cursor: bool,
        key: bool,
        desktop: DesktopKind,
    ) -> Result<Option<RawFrame>, CaptureError> {
        // A window can have asked meanwhile not to be captured. So the kept image is only for
        // a screen that has not changed since.
        let newest = match self.newest(id, timeout_ms, capture_cursor, desktop) {
            Err(CaptureError::OutputBusy) if !key => return Ok(None),
            result => result?,
        };
        if newest.is_some() || !key || desktop != DesktopKind::Default {
            return Ok(newest);
        }
        self.kept(id, capture_cursor)
    }

    fn kept(&mut self, id: u32, capture_cursor: bool) -> Result<Option<RawFrame>, CaptureError> {
        let frame = self.snapshot(id, capture_cursor)?;
        if frame.is_some() {
            self.read = ReadBy::Snapshot;
        }
        Ok(frame)
    }

    fn newest(
        &mut self,
        id: u32,
        timeout_ms: u32,
        capture_cursor: bool,
        desktop: DesktopKind,
    ) -> Result<Option<RawFrame>, CaptureError> {
        let next = self.sequence.wrapping_add(1);
        if self.allow_secure_desktop && desktop == DesktopKind::Winlogon && !self.winlogon_fallback
        {
            self.enter_gdi(true)?;
        }
        self.read = ReadBy::Unknown;
        let result = if let Some(gdi) = self.fallback.as_mut() {
            gdi.capture(next, capture_cursor)
        } else {
            let session = self.session.as_mut().ok_or(CaptureError::AccessLost)?;
            let wait = self.initial.timeout(timeout_ms);
            // The first acquisition can be pointer-only and take almost no time.
            // Release it and spend only the remaining first-frame budget on a present.
            let deadline = (wait > 0 && session.desktop.is_none() && !self.initial.sent)
                .then(|| Instant::now() + Duration::from_millis(wait.into()));
            let mut remaining = wait;
            let result = loop {
                let result = session.acquire(id, next, remaining, capture_cursor);
                let Some(deadline) = deadline else {
                    break result;
                };
                remaining = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u32;
                if !matches!(result, Ok(None)) || remaining == 0 {
                    break result;
                }
            };
            match result {
                Err(CaptureError::MemoryPressure) => {
                    // DXGI may have consumed a present whose CPU copy we could not deliver.
                    // Take a full image next, even on an idle screen, on the same duplication.
                    session.invalidate_caches();
                    self.initial = FirstFrame::default();
                    return Err(CaptureError::MemoryPressure);
                }
                Ok(None) if session.desktop.is_none() && self.initial.needs_snapshot(wait) => {
                    self.force_snapshot(id, capture_cursor).map(Some)
                }
                Ok(None)
                    if {
                        let cached = session.desktop.is_some();
                        let moved = session.pointer.needs_refresh(capture_cursor);
                        self.cursor_needs_snapshot(cached, moved, Instant::now())
                    } =>
                {
                    self.cursor_snapshot = Some(Instant::now());
                    // Only the cursor is late. A failure must not end the capture.
                    match self.force_snapshot(id, capture_cursor) {
                        Err(error @ (CaptureError::MemoryPressure | CaptureError::OutputBusy)) => {
                            Err(error)
                        }
                        other => Ok(other.ok()),
                    }
                }
                Err(error)
                    if self.allow_secure_desktop
                        && matches!(
                            error,
                            CaptureError::AccessLost
                                | CaptureError::DesktopSwitchAccessLost
                                | CaptureError::UnsupportedDxgi(_)
                                | CaptureError::UnsupportedFormat(_)
                                | CaptureError::TexturesUnavailable(_)
                                | CaptureError::Backend(_)
                        )
                        && crate::gdi::sync_thread_to_input_desktop(true).ok()
                            == Some(DesktopKind::Winlogon) =>
                {
                    self.enter_gdi_after_error(true, &error)?;
                    self.fallback
                        .as_mut()
                        .ok_or(CaptureError::AccessLost)?
                        .capture(next, capture_cursor)
                }
                Err(error) if self.needs_gdi(&error) => {
                    self.enter_gdi_after_error(false, &error)?;
                    return Ok(None);
                }
                Err(CaptureError::UnsupportedDxgi(_)) => {
                    self.unsupported = true;
                    return Ok(None);
                }
                // For example a pointer that the driver describes wrongly each time. GDI must
                // not get around a lost desktop, device or monitor.
                Err(error)
                    if !layout_changed(&error) && !matches!(error, CaptureError::AccessLost) =>
                {
                    self.unsupported = false;
                    self.dxgi_failures = self.dxgi_failures.saturating_add(1);
                    match self.dxgi_failures {
                        // The caller opens the capture anew.
                        1 => return Err(error),
                        2 => tracing::warn!(monitor_id = id, %error, "DXGI fails again; using GDI"),
                        _ => tracing::debug!(monitor_id = id, %error, "DXGI still fails"),
                    }
                    self.enter_gdi_after_error(false, &error)?;
                    return Ok(None);
                }
                other => {
                    self.unsupported = false;
                    other
                }
            }
        };
        match &result {
            Ok(Some(frame)) => {
                if self
                    .monitor
                    .as_ref()
                    .is_some_and(|m| m.width != frame.width || m.height != frame.height)
                {
                    self.close();
                    return Err(CaptureError::DisplayModeChanged);
                }
                self.sequence = frame.sequence;
                self.initial.sent = true;
                if self.read == ReadBy::Unknown {
                    self.read = match self.fallback {
                        Some(_) => ReadBy::Gdi,
                        None => ReadBy::Cpu,
                    };
                    if self.read == ReadBy::Cpu {
                        self.dxgi_failures = 0;
                    }
                }
            }
            Err(
                CaptureError::AccessLost
                | CaptureError::DesktopSwitchAccessLost
                | CaptureError::DisplayModeChanged,
            ) => self.close(),
            _ => {}
        }
        result
    }

    pub(super) fn gpu_device(&self) -> Option<GpuDevice> {
        if self.gpu_paused(Instant::now()) {
            return None;
        }
        self.session.as_ref().and_then(Session::gpu_device)
    }

    /// Puts an image that the CPU has read on the GPU of the monitor, for its encoder.
    /// `None` leaves it to the CPU.
    pub(super) fn upload(&mut self, image: &RawFrame) -> Option<(GpuCapturedFrame, GpuDevice)> {
        let device = self.gpu_device().filter(GpuDevice::video_supported)?;
        let session = self.session.as_ref();
        let session = session.filter(|s| s.graphics.multithread_protected)?;
        let done = session.upload(image, self.epoch);
        match self.settle_gpu_capture(image.monitor_id, done, Instant::now()) {
            Ok(frame) => {
                self.gpu_resumed();
                Some((frame, device))
            }
            Err(error) => {
                tracing::debug!(monitor_id = image.monitor_id, %error, "image not put on the GPU");
                None
            }
        }
    }

    pub(super) fn picture_source(&self) -> PictureSource {
        let gpu = self.session.as_ref().and_then(Session::gpu_device);
        PictureSource {
            read: self.read,
            vendor: gpu.map(|gpu| gpu.vendor()),
            gpu_paused: self
                .gpu_paused(Instant::now())
                .then_some(self.gpu_paused_for),
            first_without_time: self
                .session
                .as_ref()
                .is_some_and(|s| s.first == FirstImage::WithoutTime),
        }
    }

    fn gpu_paused(&self, now: Instant) -> bool {
        self.gpu_retry.is_some_and(|at| now < at)
    }

    // A timeout without a present says nothing about available texture memory.
    fn gpu_resumed(&mut self) {
        if self.gpu_retry.take().is_some() {
            if let Some(device) = self.session.as_ref().and_then(Session::gpu_device) {
                device.set_capture_memory_pressure(false);
            }
        }
    }

    /// Hands this output to CPU capture for a while and frees its GPU textures.
    fn pause_gpu(&mut self, now: Instant, message: &str) {
        self.gpu_retry = Some(now + GPU_RETRY_INTERVAL);
        let pressure = no_memory(message);
        self.gpu_paused_for = if pressure {
            "noGpuMemory"
        } else {
            "gpuTextureFailed"
        };
        if let Some(session) = self.session.as_mut() {
            if let Some(device) = &session.graphics.gpu_device {
                device.set_capture_memory_pressure(pressure);
            }
            if session.desktop.is_some() {
                // CPU capture goes on from the image it still has.
                session.gpu_desktop = None;
                return;
            }
            session.invalidate_caches();
        }
        // The acquired desktop is lost. Wait briefly for another, then use GDI.
        self.initial = FirstFrame::default();
    }

    /// `key`: the image that is still on the screen will do as well.
    pub(super) fn capture_gpu(
        &mut self,
        id: u32,
        timeout_ms: u32,
        capture_cursor: bool,
        key: bool,
    ) -> Result<Option<GpuCapturedFrame>, CaptureError> {
        let desktop = crate::gdi::sync_thread_to_input_desktop(self.allow_secure_desktop)?;
        if self.allow_secure_desktop && desktop == DesktopKind::Winlogon {
            return Err(CaptureError::DesktopSwitchAccessLost);
        }
        self.acquire_gpu(id, timeout_ms, capture_cursor, key)
    }

    fn acquire_gpu(
        &mut self,
        id: u32,
        timeout_ms: u32,
        capture_cursor: bool,
        key: bool,
    ) -> Result<Option<GpuCapturedFrame>, CaptureError> {
        let next = self.sequence.wrapping_add(1);
        let session = self.session.as_mut().ok_or(CaptureError::AccessLost)?;
        if self.gpu_retry.is_some_and(|at| Instant::now() < at)
            || !session.graphics.video_supported
            || !session.graphics.multithread_protected
        {
            return Err(CaptureError::UnsupportedDxgi(
                "DXGI capture session does not support GPU video zero-copy".into(),
            ));
        }
        let mut result = session.acquire_gpu(id, next, self.epoch, timeout_ms, capture_cursor);
        // Always poll first: a newer present replaces the unsent one, and an
        // epoch change or lost duplication drops its pending image altogether.
        if matches!(result, Ok(None))
            && (key
                || session
                    .gpu_desktop
                    .as_ref()
                    .is_some_and(|d| d.pending_output))
        {
            result = session.kept_gpu_frame(id, next, self.epoch, capture_cursor);
        }
        if !key && matches!(result, Err(CaptureError::OutputBusy)) {
            return Ok(None);
        }
        let cached = session.gpu_desktop.is_some();
        let moved = session.pointer.needs_refresh(capture_cursor);
        let result = self.settle_gpu_capture(id, result, Instant::now());
        if matches!(result, Ok(None)) && self.cursor_needs_snapshot(cached, moved, Instant::now()) {
            // Only `capture` can send a GDI image.
            return Err(CaptureError::UnsupportedDxgi(
                "no GPU desktop image to draw the cursor on".into(),
            ));
        }
        match &result {
            Ok(Some(frame)) => {
                if self
                    .monitor
                    .as_ref()
                    .is_some_and(|m| m.width != frame.width || m.height != frame.height)
                {
                    self.close();
                    return Err(CaptureError::DisplayModeChanged);
                }
                self.sequence = frame.sequence;
                self.initial.sent = true;
                self.read = ReadBy::Gpu;
                self.dxgi_failures = 0;
                self.gpu_resumed();
            }
            Err(
                CaptureError::AccessLost
                | CaptureError::DesktopSwitchAccessLost
                | CaptureError::DisplayModeChanged,
            ) => self.close(),
            _ => {}
        }
        result
    }

    /// Without memory for its textures the GPU is left alone for a while. The caller takes the
    /// error for "use the CPU".
    fn settle_gpu_capture<T>(
        &mut self,
        id: u32,
        result: Result<T, CaptureError>,
        now: Instant,
    ) -> Result<T, CaptureError> {
        match result {
            Err(CaptureError::MemoryPressure) => {
                self.initial = FirstFrame::default();
                Err(CaptureError::MemoryPressure)
            }
            Err(CaptureError::TexturesUnavailable(message)) => {
                tracing::warn!(monitor_id = id, %message, "GPU capture paused; using CPU capture");
                self.pause_gpu(now, &message);
                Err(CaptureError::UnsupportedDxgi(message))
            }
            result => result,
        }
    }

    pub(super) fn readback_gpu_frame(
        &self,
        frame: &GpuCapturedFrame,
    ) -> Result<RawFrame, CaptureError> {
        let session = self.session.as_ref().ok_or(CaptureError::AccessLost)?;
        session.readback_gpu_frame(frame)
    }

    pub(super) fn last_pointer_update(&self) -> Option<(i64, bool)> {
        self.session
            .as_ref()
            .and_then(|session| session.pointer.last_pointer_update())
    }

    /// Call before a capture: `shown_at` is when another monitor last showed the pointer.
    pub(super) fn set_pointer_rival(&mut self, shown_at: Option<i64>) {
        if let Some(session) = self.session.as_mut() {
            session.pointer.set_rival(shown_at);
        }
    }

    pub(super) fn clear_remote_pointer(&mut self) {
        if let Some(session) = self.session.as_mut() {
            session.pointer.hide_for_other_monitor();
        }
    }

    pub(super) fn cursor_baked_observation(&self) -> CursorBakedObservation<'_> {
        let (dxgi_active, present_count, raw_hw_visible) = match &self.session {
            Some(session) if !self.suspended && self.fallback.is_none() => (
                true,
                session.present_count,
                session.pointer.raw_hw_visible(),
            ),
            _ => (false, 0, None),
        };
        CursorBakedObservation {
            dxgi_active,
            present_count,
            raw_hw_visible,
            monitor: self.monitor.as_ref(),
        }
    }

    pub(super) fn snapshot(
        &mut self,
        id: u32,
        capture_cursor: bool,
    ) -> Result<Option<RawFrame>, CaptureError> {
        let next_seq = self.sequence.wrapping_add(1);
        let epoch = self.epoch;
        let Some(session) = self.session.as_mut() else {
            return Ok(None);
        };
        let frame = if let Some(cached) = session.cached() {
            Some(cached.snapshot(id, next_seq, capture_cursor)?)
        } else {
            let frame = session.snapshot_gpu(id, next_seq, epoch, capture_cursor);
            self.settle_gpu_snapshot(id, frame, Instant::now())?
        };
        if let Some(frame) = &frame {
            self.sequence = frame.sequence;
        }
        Ok(frame)
    }

    /// A snapshot that fails is taken with GDI. Without memory for its textures the GPU
    /// would fail again right after that.
    fn settle_gpu_snapshot(
        &mut self,
        id: u32,
        result: Result<Option<RawFrame>, CaptureError>,
        now: Instant,
    ) -> Result<Option<RawFrame>, CaptureError> {
        match result {
            Ok(frame) => Ok(frame),
            Err(error @ (CaptureError::MemoryPressure | CaptureError::OutputBusy)) => Err(error),
            Err(CaptureError::TexturesUnavailable(message)) => {
                tracing::warn!(monitor_id = id, %message, "GPU snapshot failed; using CPU capture");
                self.pause_gpu(now, &message);
                Ok(None)
            }
            Err(error) => {
                tracing::debug!(monitor_id = id, %error, "GPU snapshot failed");
                Ok(None)
            }
        }
    }

    pub(super) fn force_snapshot(
        &mut self,
        id: u32,
        capture_cursor: bool,
    ) -> Result<RawFrame, CaptureError> {
        let desktop = crate::sync_thread_to_input_desktop(self.allow_secure_desktop)?;
        if desktop == DesktopKind::Default {
            if let Some(frame) = self.kept(id, capture_cursor)? {
                return Ok(frame);
            }
        } else if !self.winlogon_fallback {
            self.enter_gdi(true)?;
        }
        let monitor = self
            .monitor
            .as_ref()
            .filter(|m| m.id == id)
            .ok_or(CaptureError::MonitorNotFound(id))?;
        let mut once;
        let gdi = if let Some(gdi) = self.fallback.as_mut() {
            gdi
        } else {
            once = crate::gdi::GdiCapture::open_with_policy(
                monitor.clone(),
                self.allow_secure_desktop,
            )?;
            &mut once
        };
        let image = gdi.snapshot(self.sequence.wrapping_add(1), capture_cursor);
        let frame = match self.session.as_mut() {
            Some(session) => session.replace_images(capture_cursor, image)?,
            None => image?,
        };
        self.read = ReadBy::Gdi;
        self.sequence = frame.sequence;
        self.initial.sent = true;
        Ok(frame)
    }
}

pub struct DxgiFrameSource {
    ids: RefCell<display::OutputIds>,
    selected: Option<u32>,
    capture: OutputCapture,
    capture_cursor: bool,
}

impl DxgiFrameSource {
    pub fn new() -> Result<Self, CaptureError> {
        Ok(Self {
            ids: RefCell::default(),
            selected: None,
            capture: OutputCapture::default(),
            capture_cursor: true,
        })
    }

    /// Controls compositing of the separate DXGI pointer. Enabled by default.
    /// Disable this when the viewer displays its own local cursor.
    pub fn set_capture_cursor(&mut self, enabled: bool) {
        self.capture_cursor = enabled;
    }

    /// Starts media epoch `epoch` (privacy pause, desktop switch, lock, session
    /// change). Cached CPU/GPU desktop images are discarded: until DXGI
    /// presents a new desktop image, [`Self::snapshot_cached_frame`] returns
    /// `None` and pointer-only updates yield `Ok(None)`. Subsequent
    /// [`GpuCapturedFrame`]s carry `epoch`.
    pub fn invalidate_epoch(&mut self, epoch: u64) {
        self.capture.invalidate_epoch(epoch);
    }

    /// Media epoch stamped on newly captured GPU frames.
    pub fn epoch(&self) -> u64 {
        self.capture.epoch()
    }

    fn on_default<T>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> Result<T, CaptureError>,
    ) -> Result<T, CaptureError> {
        let result = crate::gdi::guarded(crate::gdi::require_default, || operation(self));
        if matches!(result, Err(CaptureError::DesktopSwitchAccessLost)) {
            self.capture.suspend();
        }
        result
    }

    fn open_monitor(&mut self, monitor_id: u32) -> Result<(), CaptureError> {
        let output = self
            .ids
            .borrow_mut()
            .outputs()?
            .into_iter()
            .find(|o| o.info.id == monitor_id)
            .ok_or(CaptureError::MonitorNotFound(monitor_id))?;
        self.selected = Some(monitor_id);
        self.capture.reopen(output)
    }

    /// Copy the current output's last valid desktop without waiting for a present.
    pub fn snapshot_cached_frame(&mut self) -> Option<RawFrame> {
        let id = self.selected?;
        if !self.ids.borrow().contains(id) {
            self.capture.close();
            return None;
        }
        self.on_default(|source| source.capture.snapshot(id, source.capture_cursor))
            .ok()
            .flatten()
    }

    /// Returns the multithread-protected D3D11 [`GpuDevice`] for the currently
    /// selected monitor's DXGI capture session (if video zero-copy is active).
    pub fn gpu_device(&self) -> Option<GpuDevice> {
        self.capture.gpu_device()
    }

    /// Acquires a GPU-resident BGRA texture (with DXGI hardware pointer composited)
    /// without performing a full-frame CPU staging readback.
    pub fn capture_gpu_frame(
        &mut self,
        timeout_ms: u32,
    ) -> Result<Option<GpuCapturedFrame>, CaptureError> {
        let id = self.selected.ok_or(CaptureError::NoMonitorSelected)?;
        if !self.ids.borrow().contains(id) {
            self.capture.close();
            return Err(CaptureError::MonitorNotFound(id));
        }
        self.on_default(|source| {
            if source.capture.suspended() || source.capture.needs_dxgi_resume() {
                source.open_monitor(id)?;
            }
            source
                .capture
                .capture_gpu(id, timeout_ms, source.capture_cursor, false)
        })
    }

    /// Performs a lazy CPU staging readback of a [`GpuCapturedFrame`] for fallback
    /// encoders (`MfH264Encoder` CPU path or `DirtyRectEncoder`).
    pub fn readback_gpu_frame(&self, frame: &GpuCapturedFrame) -> Result<RawFrame, CaptureError> {
        self.capture.readback_gpu_frame(frame)
    }
}

impl FrameSource for DxgiFrameSource {
    fn list_monitors(&self) -> Result<Vec<MonitorInfo>, CaptureError> {
        Ok(self
            .ids
            .borrow_mut()
            .outputs()?
            .into_iter()
            .map(|o| o.info)
            .collect())
    }
    fn select_monitor(&mut self, monitor_id: u32) -> Result<(), CaptureError> {
        self.on_default(|source| source.open_monitor(monitor_id))
    }
    fn capture_frame(&mut self, timeout_ms: u32) -> Result<Option<RawFrame>, CaptureError> {
        let id = self.selected.ok_or(CaptureError::NoMonitorSelected)?;
        if !self.ids.borrow().contains(id) {
            self.capture.close();
            return Err(CaptureError::MonitorNotFound(id));
        }
        self.on_default(|source| {
            if source.capture.suspended() || source.capture.needs_dxgi_resume() {
                source.open_monitor(id)?;
            }
            source
                .capture
                .capture(id, timeout_ms, source.capture_cursor, false)
        })
    }
    fn recover(&mut self) -> Result<(), CaptureError> {
        self.capture.close();
        let id = self.selected.ok_or(CaptureError::NoMonitorSelected)?;
        self.select_monitor(id)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::{collections::VecDeque, ffi::c_void, rc::Rc};
    use windows::core::{IUnknown_Vtbl, GUID, HRESULT};

    #[test]
    fn the_number_of_a_windows_error_is_found_in_every_language() {
        let refused = CaptureError::from(Error::from_hresult(DXGI_ERROR_UNSUPPORTED));
        assert_eq!(refused.code().as_deref(), Some("0x887A0004"));
        let encoder = CaptureError::EncodeFailed("Zu wenig Speicher ü (0x8007000E)".into());
        assert_eq!(encoder.code().as_deref(), Some("0x8007000E"));
        assert!(no_memory("commit limit (0x800705AF)"));
        for text in ["no number", "0x12", "0xnothingüü"] {
            assert_eq!(CaptureError::Backend(text.into()).code(), None, "{text}");
        }
    }

    #[test]
    fn only_the_first_image_counts_as_one_without_a_time() {
        let after = |seen: &[(i64, bool)]| {
            let mut first = FirstImage::default();
            seen.iter()
                .for_each(|(time, image)| first.note(*time, *image));
            first
        };
        assert_eq!(after(&[(0, false)]), FirstImage::None);
        assert_eq!(after(&[(0, true), (0, true)]), FirstImage::WithoutTime);
        assert_eq!(after(&[(0, true), (7, true)]), FirstImage::Timed);
        // The pointer moved later on.
        assert_eq!(after(&[(7, true), (0, true)]), FirstImage::Timed);
    }

    #[test]
    fn legacy_duplication_only_retries_missing_or_unsupported_modern_api() {
        for code in [E_NOINTERFACE, E_NOTIMPL, DXGI_ERROR_UNSUPPORTED] {
            let result = with_legacy_duplication(Err(Error::from_hresult(code)), || Ok(42));
            assert_eq!(result.unwrap(), 42);
        }
        for code in [
            E_ACCESSDENIED,
            DXGI_ERROR_ACCESS_DENIED,
            DXGI_ERROR_ACCESS_LOST,
            DXGI_ERROR_MODE_CHANGE_IN_PROGRESS,
            DXGI_ERROR_SESSION_DISCONNECTED,
        ] {
            let result = with_legacy_duplication::<()>(Err(Error::from_hresult(code)), || {
                panic!("desktop, access and mode errors must propagate")
            });
            assert_eq!(result.unwrap_err().code(), code);
        }
        assert_eq!(with_legacy_duplication(Ok(1), || panic!()).unwrap(), 1);
    }

    #[test]
    fn unsupported_fallback_retries_only_after_backoff_and_close_cancels_it() {
        let now = Instant::now();
        let mut capture = OutputCapture {
            dxgi_retry: Some(now + DXGI_RETRY_INTERVAL),
            sequence: 17,
            ..Default::default()
        };
        assert!(!capture.resume_due(now));
        assert!(!capture.resume_due(now + DXGI_RETRY_INTERVAL - Duration::from_millis(1)));
        assert!(capture.resume_due(now + DXGI_RETRY_INTERVAL));
        capture.close();
        assert!(!capture.resume_due(now + DXGI_RETRY_INTERVAL));
        assert_eq!(capture.sequence, 17);
    }

    #[test]
    fn idle_output_requests_one_snapshot_until_reopened() {
        let mut capture = OutputCapture::default();
        assert_eq!(capture.initial.timeout(500), 120);
        assert_eq!(capture.initial.timeout(0), 0);
        assert!(!capture.initial.needs_snapshot(0));
        assert!(!capture.initial.needs_snapshot(0));
        assert!(capture.initial.needs_snapshot(0));
        capture.initial.sent = true;
        assert!(!capture.initial.needs_snapshot(0));
        assert_eq!(capture.initial.timeout(500), 500);
        capture.close();
        assert!(!capture.initial.sent);
        assert_eq!(capture.initial.waits, 0);
        assert!(!capture.initial.needs_snapshot(90));
        assert_eq!(capture.initial.timeout(1000), 30);
        assert!(capture.initial.needs_snapshot(30));
    }

    #[test]
    fn desktop_loss_resets_fallback_history_but_keeps_sequence() {
        let mut capture = OutputCapture {
            unsupported: true,
            winlogon_fallback: true,
            allow_secure_desktop: true,
            sequence: 31,
            ..Default::default()
        };
        assert!(capture.needs_dxgi_resume());
        capture.suspend();
        assert!(capture.suspended());
        assert!(!capture.unsupported);
        assert!(!capture.needs_dxgi_resume());
        assert!(capture.allow_secure_desktop());
        assert!(capture.snapshot(0, true).unwrap().is_none());
        assert_eq!(capture.sequence, 31);
    }

    #[test]
    fn rotation_keeps_hints_aligned_with_pixels() {
        for (rotation, expected) in [
            (DXGI_MODE_ROTATION_IDENTITY, [1, 2, 3, 4, 5, 6]),
            (DXGI_MODE_ROTATION_ROTATE90, [4, 1, 5, 2, 6, 3]),
            (DXGI_MODE_ROTATION_ROTATE180, [6, 5, 4, 3, 2, 1]),
            (DXGI_MODE_ROTATION_ROTATE270, [3, 6, 2, 5, 1, 4]),
        ] {
            let surface = Surface {
                width: 3,
                height: 2,
                rotation,
            };
            let mut dest = [0; 24];
            surface.copy_row(0, 0, &[1, 2, 3].map(|n| [n; 4]).concat(), &mut dest);
            surface.copy_row(0, 1, &[4, 5, 6].map(|n| [n; 4]).concat(), &mut dest);
            assert_eq!(dest, expected.map(|n| [n; 4]).concat().as_slice());
            let hint = surface
                .hint(RECT {
                    left: 1,
                    top: 1,
                    right: 3,
                    bottom: 2,
                })
                .unwrap();
            let (width, _) = surface.dimensions();
            assert_eq!(hint.width * hint.height, 2);
            surface.copy_row(1, 1, &[8; 8], &mut dest);
            for y in hint.y..hint.y + hint.height {
                for x in hint.x..hint.x + hint.width {
                    assert!(expected[(y * width + x) as usize] >= 5);
                    assert_eq!(dest[(y * width + x) as usize * 4], 8);
                }
            }
        }
    }

    #[test]
    fn acquisition_timeout_is_finite_and_preserves_polling() {
        assert_eq!(bounded_timeout(0), 0);
        assert_eq!(bounded_timeout(500), 500);
        assert_eq!(bounded_timeout(1000), 1000);
        assert_eq!(bounded_timeout(u32::MAX), 1000);
    }

    #[test]
    fn unsupported_texture_selects_gdi_immediately_without_masking_access_loss() {
        let mut capture = OutputCapture::default();
        let format = CaptureError::UnsupportedFormat("R10G10B10A2_UNORM".into());
        let unsupported = CaptureError::UnsupportedDxgi("test".into());
        assert!(capture.needs_gdi(&format));
        assert!(capture.needs_gdi(&CaptureError::TexturesUnavailable("test".into())));
        assert!(!capture.needs_gdi(&unsupported));
        capture.unsupported = true;
        assert!(capture.needs_gdi(&unsupported));
        assert!(!capture.needs_gdi(&CaptureError::DesktopSwitchAccessLost));
        assert!(!capture.needs_gdi(&CaptureError::DisplayModeChanged));
    }

    #[test]
    fn only_persistent_unsupported_selects_gdi() {
        let mut calls = 0;
        assert!(persistent_unsupported::<()>(|| {
            calls += 1;
            Err(CaptureError::UnsupportedDxgi("test".into()))
        })
        .unwrap()
        .is_none());
        assert_eq!(calls, 2);
        for (code, expected) in [
            (DXGI_ERROR_ACCESS_LOST, true),
            (E_ACCESSDENIED, true),
            (DXGI_ERROR_SESSION_DISCONNECTED, true),
            (DXGI_ERROR_MODE_CHANGE_IN_PROGRESS, false),
        ] {
            let mut count = 0;
            let error = persistent_unsupported::<()>(|| {
                count += 1;
                Err(Error::from_hresult(if count == 1 {
                    DXGI_ERROR_UNSUPPORTED
                } else {
                    code
                })
                .into())
            })
            .unwrap_err();
            assert_eq!(
                matches!(error, CaptureError::DesktopSwitchAccessLost),
                expected
            );
            if !expected {
                assert!(matches!(error, CaptureError::DisplayModeChanged));
            }
        }
    }
    #[test]
    fn access_lost_is_distinguished_from_other_errors() {
        for code in [DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET] {
            assert!(matches!(
                CaptureError::from(Error::from_hresult(code)),
                CaptureError::AccessLost
            ));
        }
        assert!(matches!(
            CaptureError::from(Error::from_hresult(DXGI_ERROR_ACCESS_LOST)),
            CaptureError::DesktopSwitchAccessLost
        ));
        assert!(matches!(
            CaptureError::from(Error::from_hresult(DXGI_ERROR_NOT_FOUND)),
            CaptureError::Backend(_)
        ));
        let mut source = DxgiFrameSource::new().unwrap();
        assert!(matches!(
            source.capture_frame(1),
            Err(CaptureError::NoMonitorSelected)
        ));
        assert!(matches!(
            source.recover(),
            Err(CaptureError::NoMonitorSelected)
        ));
    }

    #[test]
    fn invalidate_epoch_updates_epoch_resets_initial_and_blocks_pointer_only_reuse() {
        let mut capture = OutputCapture {
            sequence: 42,
            ..Default::default()
        };
        capture.initial.sent = true;
        capture.invalidate_epoch(9);
        assert_eq!(capture.epoch(), 9);
        assert_eq!(capture.sequence, 42);
        assert!(!capture.initial.sent);
        assert!(capture.snapshot(0, true).unwrap().is_none());

        // Without a cached desktop (cleared by invalidate_epoch), a pointer-only
        // DXGI frame (LastPresentTime == 0) must be skipped, never reused.
        let pointer_only = DXGI_OUTDUPL_FRAME_INFO {
            LastPresentTime: 0,
            LastMouseUpdateTime: 1234,
            ..Default::default()
        };
        assert!(matches!(
            desktop::frame_action(&pointer_only, false, true),
            desktop::FrameAction::Skip
        ));
        assert!(matches!(
            desktop::frame_action(&pointer_only, true, true),
            desktop::FrameAction::Reuse
        ));

        // Pointer overlay amnesia prevents cursor-off refresh from re-emitting stale frames.
        let mut ptr = pointer::Pointer::default();
        ptr.record_gpu_frame(
            true,
            Some(RectHint {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
            }),
        );
        assert!(ptr.needs_refresh(false));
        ptr.forget_overlay();
        assert!(!ptr.needs_refresh(false));

        let mut source = DxgiFrameSource::new().unwrap();
        assert_eq!(source.epoch(), 0);
        source.invalidate_epoch(11);
        assert_eq!(source.epoch(), 11);
        assert!(source.snapshot_cached_frame().is_none());
    }

    #[test]
    fn a_cursor_without_a_desktop_image_asks_for_gdi_at_a_limited_rate() {
        let now = Instant::now();
        let mut capture = OutputCapture::default();
        // The first image has its own wait.
        assert!(!capture.cursor_needs_snapshot(false, true, now));
        capture.initial.sent = true;
        assert!(capture.cursor_needs_snapshot(false, true, now));
        assert!(!capture.cursor_needs_snapshot(false, false, now));
        assert!(!capture.cursor_needs_snapshot(true, true, now));
        capture.cursor_snapshot = Some(now);
        assert!(!capture.cursor_needs_snapshot(false, true, now));
        assert!(capture.cursor_needs_snapshot(false, true, now + CURSOR_SNAPSHOT_INTERVAL));
    }

    #[test]
    fn system_commit_failure_does_not_switch_to_another_capture_device() {
        use windows::Win32::Foundation::{ERROR_COMMITMENT_LIMIT, ERROR_NOT_ENOUGH_MEMORY};

        let mut capture = OutputCapture::default();
        let now = Instant::now();
        for code in [ERROR_COMMITMENT_LIMIT, ERROR_NOT_ENOUGH_MEMORY] {
            let error =
                CaptureError::classify_windows_error(Error::from_hresult(code.to_hresult()));
            let error = texture_error(error);
            assert!(!capture.needs_gdi(&error));
            assert!(matches!(
                capture.settle_gpu_capture::<()>(1, Err(error), now),
                Err(CaptureError::MemoryPressure)
            ));
            assert!(!capture.gpu_paused(now));
        }
    }

    #[test]
    fn missing_gpu_memory_hands_the_output_to_cpu_capture_for_a_while() {
        use windows::Win32::Foundation::E_OUTOFMEMORY;
        let texture = |code| texture_error(Error::from_hresult(code).into());
        assert!(matches!(
            texture(E_OUTOFMEMORY),
            CaptureError::TexturesUnavailable(_)
        ));
        assert!(matches!(
            texture(DXGI_ERROR_DEVICE_REMOVED),
            CaptureError::AccessLost
        ));

        let now = Instant::now();
        let mut capture = OutputCapture::default();
        capture.initial.sent = true;
        assert!(!capture.gpu_paused(now));
        capture.pause_gpu(now, "test");
        assert!(capture.gpu_paused(now));
        assert!(!capture.initial.sent, "the lost image is taken again");
        // A new device must not start the same attempt at once.
        capture.close();
        assert!(capture.gpu_paused(now + GPU_RETRY_INTERVAL - Duration::from_millis(1)));
        assert!(!capture.gpu_paused(now + GPU_RETRY_INTERVAL));
    }

    #[test]
    fn a_gpu_capture_without_memory_changes_to_the_cpu_and_comes_back_later() {
        let now = Instant::now();
        let mut capture = OutputCapture::default();
        assert!(matches!(capture.settle_gpu_capture(1, Ok(7), now), Ok(7)));
        let lost = capture.settle_gpu_capture::<()>(1, Err(CaptureError::AccessLost), now);
        assert!(matches!(lost, Err(CaptureError::AccessLost)));
        assert!(!capture.gpu_paused(now));
        // Again after each pause, for as long as the memory is missing.
        for round in 0..3 {
            let now = now + GPU_RETRY_INTERVAL * round;
            assert!(!capture.gpu_paused(now));
            let missing = Err(CaptureError::TexturesUnavailable("test".into()));
            let answer = capture.settle_gpu_capture::<()>(1, missing, now);
            assert!(matches!(answer, Err(CaptureError::UnsupportedDxgi(_))));
            assert!(capture.gpu_paused(now));
        }
    }

    #[test]
    fn a_snapshot_without_gpu_memory_pauses_the_gpu_as_well() {
        use windows::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY};
        let now = Instant::now();
        let mut capture = OutputCapture::default();
        for result in [
            Ok(None),
            Err(CaptureError::AccessLost),
            Err(CaptureError::Backend("test".into())),
        ] {
            assert!(capture
                .settle_gpu_snapshot(1, result, now)
                .unwrap()
                .is_none());
            assert!(!capture.gpu_paused(now));
        }
        assert!(matches!(
            capture.settle_gpu_snapshot(1, Err(CaptureError::MemoryPressure), now),
            Err(CaptureError::MemoryPressure)
        ));
        assert_eq!(capture.picture_source().gpu_paused, None);
        for (code, reason) in [
            (E_INVALIDARG, "gpuTextureFailed"),
            (E_OUTOFMEMORY, "noGpuMemory"),
        ] {
            let missing = texture_error(windows::core::Error::from(code).into());
            assert!(capture
                .settle_gpu_snapshot(1, Err(missing), now)
                .unwrap()
                .is_none());
            assert!(capture.gpu_paused(now));
            assert!(!capture.gpu_paused(now + GPU_RETRY_INTERVAL));
            assert_eq!(capture.picture_source().gpu_paused, Some(reason));
        }
    }

    #[test]
    fn a_cpu_desktop_image_survives_missing_gpu_memory() {
        use windows::Win32::Foundation::E_OUTOFMEMORY;
        let Some(gpu) = crate::gpu::device::warp_device_for_tests(false) else {
            eprintln!("WARP unavailable; skipping");
            return;
        };
        let (device, context) = (gpu.device(), gpu.context());
        let source = GpuDesktop::create(device, 3, 2).unwrap();
        let mut cpu = desktop::Desktop::from_texture(
            device,
            context,
            Some(&gpu),
            DXGI_MODE_ROTATION_IDENTITY,
            &source.clean_bgra,
        )
        .ok();
        let mut moved = None;
        let error = adopt_cpu_desktop(&mut cpu, &mut moved, |_| {
            Err(Error::from_hresult(E_OUTOFMEMORY).into())
        })
        .unwrap_err();
        assert!(cpu.is_some() && moved.is_none());

        // The capture loop pauses the GPU for this error. The image is lost only if the
        // frame brought a newer one.
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        assert!(keeps_images(&info, &error));
        assert!(!keeps_images(&info, &CaptureError::AccessLost));
        info.LastPresentTime = 1;
        assert!(!keeps_images(&info, &error));

        adopt_cpu_desktop(&mut cpu, &mut moved, |image| {
            GpuDesktop::from_texture(device, context, Some(&gpu), image)
        })
        .unwrap();
        assert!(cpu.is_none() && moved.is_some());
    }

    #[test]
    fn a_failed_dxgi_probe_keeps_gdi_capture_running() {
        let now = Instant::now();
        let mut capture = OutputCapture {
            dxgi_retry: Some(now),
            ..Default::default()
        };
        for error in [
            CaptureError::UnsupportedDxgi("test".into()),
            CaptureError::Backend("test".into()),
            CaptureError::AccessLost,
        ] {
            capture.dxgi_retry = Some(now);
            assert!(capture.resume_due(now));
            capture.keep_fallback(error, now).unwrap();
            assert!(!capture.resume_due(now));
            assert!(capture.resume_due(now + DXGI_RETRY_INTERVAL));
        }
        for error in [
            CaptureError::DesktopSwitchAccessLost,
            CaptureError::DisplayModeChanged,
            CaptureError::MonitorNotFound(1),
        ] {
            assert!(capture.keep_fallback(error, now).is_err());
        }
        // Without GDI capture there is nothing to keep.
        capture.close();
        assert!(capture
            .keep_fallback(CaptureError::AccessLost, now)
            .is_err());
    }

    #[test]
    fn a_desktop_image_moves_between_cpu_and_gpu_capture_unchanged() {
        let Some(gpu) = crate::gpu::device::warp_device_for_tests(false) else {
            eprintln!("WARP unavailable; skipping");
            return;
        };
        let (device, context) = (gpu.device(), gpu.context());
        let native: Vec<u8> = (1..=6u8).flat_map(|n| [n; 4]).collect();
        let source = GpuDesktop::create(device, 3, 2).unwrap();
        // SAFETY: The texture is 3x2 BGRA and the packed rows cover it.
        unsafe {
            context.UpdateSubresource(&source.clean_bgra, 0, None, native.as_ptr().cast(), 12, 0);
        }
        for (rotation, size, expected) in [
            (DXGI_MODE_ROTATION_IDENTITY, (3, 2), [1, 2, 3, 4, 5, 6]),
            (DXGI_MODE_ROTATION_ROTATE90, (2, 3), [4, 1, 5, 2, 6, 3]),
        ] {
            let expected = expected.map(|n: u8| [n; 4]).concat();
            let read = |texture| {
                desktop::Desktop::from_texture(device, context, Some(&gpu), rotation, texture)
            };
            let cpu = read(&source.clean_bgra).unwrap();
            assert_eq!(cpu.dimensions(), size);
            assert_eq!(cpu.pixels, expected);
            let back = GpuDesktop::from_texture(device, context, Some(&gpu), cpu.image()).unwrap();
            assert_eq!((back.native_width, back.native_height), (3, 2));
            assert_eq!(read(&back.clean_bgra).unwrap().pixels, expected);
        }
    }

    /// A duplication that hands out `images` one after the other. Then the screen does not
    /// change any more. It is never freed.
    #[repr(C)]
    struct Presents {
        calls: *const IDXGIOutputDuplication_Vtbl,
        images: Images,
        /// Each look brings a pointer shape that is not a valid one. These are the answers to
        /// the question for the shape and to the release of the frame.
        broken: Option<(HRESULT, HRESULT)>,
    }
    pub(crate) type Images = Rc<RefCell<VecDeque<windows::core::Result<ID3D11Texture2D>>>>;

    impl Presents {
        fn duplication(
            images: Images,
            broken: Option<(HRESULT, HRESULT)>,
        ) -> IDXGIOutputDuplication {
            unsafe extern "system" fn query(
                _: *mut c_void,
                _: *const GUID,
                found: *mut *mut c_void,
            ) -> HRESULT {
                // SAFETY: The caller passes a live pointer for the result.
                unsafe { *found = std::ptr::null_mut() };
                E_NOINTERFACE
            }
            unsafe extern "system" fn count(_: *mut c_void) -> u32 {
                1
            }
            unsafe extern "system" fn acquire(
                this: *mut c_void,
                _: u32,
                info: *mut DXGI_OUTDUPL_FRAME_INFO,
                resource: *mut *mut c_void,
            ) -> HRESULT {
                // SAFETY: `duplication` made this object, and nobody frees it.
                let this = unsafe { &*this.cast::<Presents>() };
                // SAFETY: The caller passes live outputs.
                unsafe {
                    (*info).PointerShapeBufferSize = if this.broken.is_some() { 64 } else { 0 }
                };
                match this.images.borrow_mut().pop_front() {
                    None if this.broken.is_some() => HRESULT(0),
                    None => DXGI_ERROR_WAIT_TIMEOUT,
                    Some(Err(error)) => error.code(),
                    Some(Ok(image)) => {
                        // SAFETY: The caller passes live outputs and takes over the image.
                        unsafe {
                            (*info).LastPresentTime = 1;
                            *resource = image.cast::<IDXGIResource>().unwrap().into_raw();
                        }
                        HRESULT(0)
                    }
                }
            }
            unsafe extern "system" fn release(this: *mut c_void) -> HRESULT {
                // SAFETY: `duplication` made this object, and nobody frees it.
                let this = unsafe { &*this.cast::<Presents>() };
                this.broken.map_or(HRESULT(0), |(_, release)| release)
            }
            unsafe extern "system" fn desc(_: *mut c_void, _: *mut DXGI_OUTDUPL_DESC) {}
            unsafe extern "system" fn set(
                _: *mut c_void,
                _: *const GUID,
                _: u32,
                _: *const c_void,
            ) -> HRESULT {
                E_NOTIMPL
            }
            unsafe extern "system" fn set_interface(
                _: *mut c_void,
                _: *const GUID,
                _: *mut c_void,
            ) -> HRESULT {
                E_NOTIMPL
            }
            unsafe extern "system" fn get(
                _: *mut c_void,
                _: *const GUID,
                _: *mut u32,
                _: *mut c_void,
            ) -> HRESULT {
                E_NOTIMPL
            }
            unsafe extern "system" fn dirty(
                _: *mut c_void,
                _: u32,
                _: *mut RECT,
                _: *mut u32,
            ) -> HRESULT {
                E_NOTIMPL
            }
            unsafe extern "system" fn moved(
                _: *mut c_void,
                _: u32,
                _: *mut DXGI_OUTDUPL_MOVE_RECT,
                _: *mut u32,
            ) -> HRESULT {
                E_NOTIMPL
            }
            unsafe extern "system" fn shape(
                this: *mut c_void,
                _: u32,
                _: *mut c_void,
                used: *mut u32,
                _: *mut DXGI_OUTDUPL_POINTER_SHAPE_INFO,
            ) -> HRESULT {
                // SAFETY: The caller passes a live pointer for the size.
                unsafe { *used = 0 };
                // SAFETY: `duplication` made this object, and nobody frees it.
                let this = unsafe { &*this.cast::<Presents>() };
                this.broken.map_or(HRESULT(0), |(shape, _)| shape)
            }
            unsafe extern "system" fn map(_: *mut c_void, _: *mut DXGI_MAPPED_RECT) -> HRESULT {
                E_NOTIMPL
            }
            static CALLS: IDXGIOutputDuplication_Vtbl = IDXGIOutputDuplication_Vtbl {
                base__: IDXGIObject_Vtbl {
                    base__: IUnknown_Vtbl {
                        QueryInterface: query,
                        AddRef: count,
                        Release: count,
                    },
                    SetPrivateData: set,
                    SetPrivateDataInterface: set_interface,
                    GetPrivateData: get,
                    GetParent: query,
                },
                GetDesc: desc,
                AcquireNextFrame: acquire,
                GetFrameDirtyRects: dirty,
                GetFrameMoveRects: moved,
                GetFramePointerShape: shape,
                MapDesktopSurface: map,
                UnMapDesktopSurface: release,
                ReleaseFrame: release,
            };
            let made = Box::into_raw(Box::new(Self {
                calls: &CALLS,
                images,
                broken,
            }));
            // SAFETY: The object starts with its table and lives until the process ends.
            unsafe { IDXGIOutputDuplication::from_raw(made.cast()) }
        }
    }

    fn present(gpu: &GpuDevice, screen: &Images, (width, height): (u32, u32), shade: u8) {
        let image = GpuDesktop::create(gpu.device(), width, height)
            .unwrap()
            .clean_bgra;
        let pixels = vec![shade; (width * height * 4) as usize];
        // SAFETY: The texture is BGRA of this size and the packed rows cover it.
        unsafe {
            let pixels = pixels.as_ptr().cast();
            gpu.context()
                .UpdateSubresource(&image, 0, None, pixels, width * 4, 0);
        }
        screen.borrow_mut().push_back(Ok(image));
    }

    /// Epoch 5, and nothing was shown yet.
    fn capture_of(gpu: &GpuDevice, screen: &Images, rotation: DXGI_MODE_ROTATION) -> OutputCapture {
        let session = Session {
            desktop: None,
            gpu_desktop: None,
            graphics: SessionGraphics {
                duplication: Presents::duplication(screen.clone(), None),
                gpu_device: Some(gpu.clone()),
                context: gpu.context().clone(),
                device: gpu.device().clone(),
                adapter_luid: AdapterLuid::default(),
                video_supported: true,
                multithread_protected: true,
                rotation,
            },
            pointer: pointer::Pointer::default(),
            present_count: 0,
            first: FirstImage::default(),
        };
        OutputCapture {
            session: Some(session),
            epoch: 5,
            ..Default::default()
        }
    }

    /// A monitor whose driver never has a valid pointer shape.
    pub(crate) fn capture_with_a_broken_pointer(
        gpu: &GpuDevice,
        monitor: Option<MonitorInfo>,
    ) -> OutputCapture {
        let screen = Images::default();
        let mut capture = capture_of(gpu, &screen, DXGI_MODE_ROTATION_IDENTITY);
        let session = capture.session.as_mut().unwrap();
        session.graphics.duplication =
            Presents::duplication(screen, Some((HRESULT(0), HRESULT(0))));
        capture.monitor = monitor;
        capture
    }

    /// The first error is returned, so that the capture is opened anew and one bad frame does not
    /// cost the GPU. If only keyframes went on to GDI after that, the next ordinary picture would
    /// fail and hide the keyframe while it is still being encoded.
    #[test]
    fn dxgi_that_fails_again_leaves_the_monitor_to_gdi() {
        let Some(gpu) = crate::gpu::device::warp_device_for_tests(true) else {
            eprintln!("WARP unavailable; skipping");
            return;
        };
        let look = |capture: &mut OutputCapture, key| {
            capture.acquire_cpu(1, 0, true, key, DesktopKind::Default)
        };
        let broken_pointer = |result: Result<Option<RawFrame>, CaptureError>| {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("invalid DXGI cursor shape"), "{error}");
        };
        // What `recover_monitor` does: a new session for the same output.
        let reopen = |capture: &mut OutputCapture| {
            capture.close();
            capture.session = capture_with_a_broken_pointer(&gpu, None).session;
        };
        for (first, again) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut capture = capture_with_a_broken_pointer(&gpu, None);
            broken_pointer(look(&mut capture, first));
            // An image of the CPU or the GPU in between: it was only one bad frame.
            for on_gpu in [false, true] {
                let screen = Images::default();
                present(&gpu, &screen, (2, 2), 10);
                let healthy = capture_of(&gpu, &screen, DXGI_MODE_ROTATION_IDENTITY);
                capture.close();
                capture.session = healthy.session;
                if on_gpu {
                    assert!(capture.acquire_gpu(1, 0, true, false).unwrap().is_some());
                } else {
                    assert!(look(&mut capture, false).unwrap().is_some());
                }
                reopen(&mut capture);
                broken_pointer(look(&mut capture, first));
            }
            reopen(&mut capture);
            // This test has no monitor that GDI could read.
            let gdi = look(&mut capture, again);
            assert!(matches!(gdi, Err(CaptureError::NoActiveOutputs)));
            assert!(capture.session.is_none());
            // The same after the probe that `DXGI_RETRY_INTERVAL` allows.
            reopen(&mut capture);
            let gdi = look(&mut capture, again);
            assert!(matches!(gdi, Err(CaptureError::NoActiveOutputs)));
        }
        // GDI never gets around a lost desktop or device, however often it is lost.
        for (code, desktop) in [
            (DXGI_ERROR_ACCESS_LOST, true),
            (DXGI_ERROR_DEVICE_REMOVED, false),
        ] {
            let mut capture = OutputCapture {
                dxgi_failures: 1,
                ..Default::default()
            };
            for key in [false, true, false, true] {
                let screen = Images::default();
                screen.borrow_mut().push_back(Err(code.into()));
                capture.session = capture_of(&gpu, &screen, DXGI_MODE_ROTATION_IDENTITY).session;
                match look(&mut capture, key) {
                    Err(CaptureError::DesktopSwitchAccessLost) if desktop => {}
                    Err(CaptureError::AccessLost) if !desktop => {}
                    other => panic!("{other:?}"),
                }
                assert!(capture.fallback.is_none());
            }
        }
    }

    /// The graphics card is gone while a frame is read, and so the release of the frame fails
    /// as well, with an error that says nothing.
    #[test]
    fn a_failed_release_does_not_hide_a_lost_device() {
        let Some(gpu) = crate::gpu::device::warp_device_for_tests(true) else {
            eprintln!("WARP unavailable; skipping");
            return;
        };
        let (ok, vague) = (HRESULT(0), E_NOTIMPL);
        let (gone, locked) = (DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_ACCESS_LOST);
        type Check = fn(&CaptureError) -> bool;
        let device: Check = |e| matches!(e, CaptureError::AccessLost);
        let desktop: Check = |e| matches!(e, CaptureError::DesktopSwitchAccessLost);
        let other: Check = |e| matches!(e, CaptureError::Backend(_));
        for (shape, release, expected) in [
            (gone, vague, device),
            (locked, vague, desktop),
            (vague, gone, device),
            (vague, locked, desktop),
            (gone, ok, device),
            (ok, locked, desktop),
            (vague, vague, other),
        ] {
            for on_gpu in [false, true] {
                let mut capture = capture_with_a_broken_pointer(&gpu, None);
                let session = capture.session.as_mut().unwrap();
                session.graphics.duplication =
                    Presents::duplication(Images::default(), Some((shape, release)));
                let error = if on_gpu {
                    capture.acquire_gpu(1, 0, true, false).err()
                } else {
                    let desktop = DesktopKind::Default;
                    capture.acquire_cpu(1, 0, true, false, desktop).err()
                };
                let error = error.unwrap();
                assert!(expected(&error), "{shape:?} {release:?} {on_gpu}: {error}");
            }
        }
    }

    /// The connection starts with a turned monitor on which nothing moves. Its first image
    /// comes from GDI, with the pointer in it.
    #[test]
    fn a_picture_that_the_cpu_read_goes_to_the_gpu_but_is_not_kept() {
        let Some(gpu) = crate::gpu::device::warp_device_for_tests(true) else {
            eprintln!("WARP unavailable; skipping");
            return;
        };
        let screen = Images::default();
        let mut capture = capture_of(&gpu, &screen, DXGI_MODE_ROTATION_ROTATE90);
        let pointer = CursorState {
            x: 1,
            y: 1,
            visible: true,
        };
        // Upright, 3x2, and every row ends with four bytes that are no picture.
        let row = |pixels: [u8; 3]| {
            let mut row: Vec<u8> = pixels.iter().flat_map(|p| [*p; 4]).collect();
            row.extend([77; 4]);
            row
        };
        let image = RawFrame {
            sequence: 9,
            monitor_id: 1,
            width: 3,
            height: 2,
            stride: 16,
            timestamp_ms: 4,
            bgra: [row([1, 2, 3]), row([4, 255, 6])].concat(),
            dirty_rects: Vec::new(),
            cursor: Some(pointer),
            cursor_rect: None,
        };
        let from_gdi = |capture: &mut OutputCapture| {
            assert!(capture.acquire_gpu(1, 0, true, true).unwrap().is_none());
            let session = capture.session.as_mut().unwrap();
            session.replace_images(true, Ok(image.clone())).unwrap()
        };
        let read = from_gdi(&mut capture);
        let (sent, device) = capture.upload(&read).unwrap();
        assert_eq!((sent.monitor_id, sent.sequence, sent.epoch), (1, 9, 5));
        assert_eq!((sent.width, sent.height), (3, 2));
        assert_eq!((sent.timestamp_ms, sent.cursor), (4, read.cursor));
        let pixels = |frame: &GpuCapturedFrame| {
            let image = device.readback_bgra(frame).unwrap();
            assert_eq!((image.width, image.height), (3, 2));
            let row = |y: u32| (y * image.stride) as usize;
            let pixels = |y| image.bgra[row(y)..].iter().step_by(4).take(3).copied();
            pixels(0).chain(pixels(1)).collect::<Vec<u8>>()
        };
        assert_eq!(pixels(&sent), [1, 2, 3, 4, 255, 6]);
        // The next keyframe does not find it, so no pointer is ever drawn on it.
        assert!(capture.acquire_gpu(1, 0, true, true).unwrap().is_none());
        // Something moves: the image of the screen alone, without the pointer of before.
        present(&gpu, &screen, (2, 3), 20);
        let moved = capture.acquire_gpu(1, 0, true, false).unwrap().unwrap();
        assert_eq!(pixels(&moved), [20; 6]);
        // After a pause it is the same again, in the new epoch.
        capture.invalidate_epoch(6);
        let read = from_gdi(&mut capture);
        assert_eq!(capture.upload(&read).unwrap().0.epoch, 6);

        // The CPU sends what does not fit, and everything while the GPU has no memory.
        for spoil in [
            |i: &mut RawFrame| i.stride = 8,
            |i: &mut RawFrame| i.height = 3,
            |i: &mut RawFrame| i.height = 0,
        ] {
            let mut wrong = read.clone();
            spoil(&mut wrong);
            assert!(capture.upload(&wrong).is_none());
        }
        assert!(capture.upload(&read).is_some());
        capture.pause_gpu(Instant::now(), "test");
        assert!(capture.upload(&read).is_none());
    }

    #[test]
    fn cpu_snapshots_keep_the_clean_image_but_retire_an_unused_gpu_pool() {
        let Some(gpu) = crate::gpu::device::warp_device_for_tests(true) else {
            eprintln!("WARP unavailable; skipping");
            return;
        };
        let screen = Images::default();
        let mut capture = capture_of(&gpu, &screen, DXGI_MODE_ROTATION_IDENTITY);
        present(&gpu, &screen, (3, 2), 20);
        let queued = capture.acquire_gpu(1, 0, false, false).unwrap().unwrap();
        let pool = queued.bgra_lease().unwrap().pool_id().unwrap();
        let snapshot = |capture: &mut OutputCapture| {
            assert_eq!(capture.snapshot(1, false).unwrap().unwrap().bgra, [20; 24]);
        };
        let age = |capture: &mut OutputCapture| {
            let session = capture.session.as_mut().unwrap();
            let desktop = session.gpu_desktop.as_mut().unwrap();
            assert_eq!(desktop.bgra_pool.pool_id(), Some(pool));
            desktop.cpu_snapshots_since = Some(Instant::now() - crate::gpu::CPU_FALLBACK_GRACE);
        };
        snapshot(&mut capture);
        age(&mut capture);
        // A normal GPU poll, even with no present, ends the CPU-only interval.
        assert!(capture.acquire_gpu(1, 0, false, false).unwrap().is_none());
        snapshot(&mut capture);
        age(&mut capture);
        snapshot(&mut capture);
        let session = capture.session.as_ref().unwrap();
        assert!(session.gpu_desktop.is_none() && session.desktop.is_some());
        snapshot(&mut capture);
        let resumed = capture.acquire_gpu(1, 0, false, true).unwrap().unwrap();
        assert_ne!(resumed.bgra_lease().unwrap().pool_id(), Some(pool));
        for frame in [queued, resumed] {
            assert_eq!(capture.readback_gpu_frame(&frame).unwrap().bgra, [20; 24]);
        }
    }

    #[test]
    fn cpu_staging_oom_reaches_the_encoder_before_gdi_closes_dxgi() {
        use windows::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY};
        let Some(gpu) = crate::gpu::device::warp_device_for_tests(true) else {
            eprintln!("WARP unavailable; skipping");
            return;
        };
        let screen = Images::default();
        for code in [E_INVALIDARG, E_OUTOFMEMORY] {
            let mut capture = capture_of(&gpu, &screen, DXGI_MODE_ROTATION_IDENTITY);
            let held = capture.gpu_device().unwrap();
            let error = texture_error(Error::from_hresult(code).into());
            // No real monitor: the handoff stops before opening GDI.
            let result = capture.enter_gdi_after_error(false, &error);
            assert!(matches!(result, Err(CaptureError::NoActiveOutputs)));
            assert!(capture.session.is_none());
            assert_eq!(held.capture_memory_pressure(), code == E_OUTOFMEMORY);
        }
    }

    #[test]
    fn only_memory_pressure_signals_the_shared_encoder_until_capture_resumes() {
        use windows::Win32::Foundation::E_OUTOFMEMORY;
        let Some(gpu) = crate::gpu::device::warp_device_for_tests(true) else {
            eprintln!("WARP unavailable; skipping");
            return;
        };
        let screen = Images::default();
        let mut capture = capture_of(&gpu, &screen, DXGI_MODE_ROTATION_IDENTITY);
        let now = Instant::now();
        capture.pause_gpu(now, "unsupported texture");
        assert!(!gpu.capture_memory_pressure());
        let retry = now + GPU_RETRY_INTERVAL;
        let missing = texture_error(Error::from_hresult(E_OUTOFMEMORY).into());
        let result = capture.settle_gpu_capture::<()>(1, Err(missing), retry);
        assert!(matches!(result, Err(CaptureError::UnsupportedDxgi(_))));
        assert!(gpu.capture_memory_pressure());
        capture.gpu_retry = Some(Instant::now());
        assert!(capture.acquire_gpu(1, 0, false, false).unwrap().is_none());
        assert!(gpu.capture_memory_pressure());
        present(&gpu, &screen, (3, 2), 20);
        assert!(capture.acquire_gpu(1, 0, false, false).unwrap().is_some());
        assert!(!gpu.capture_memory_pressure());
    }

    #[test]
    fn a_busy_gpu_replays_the_last_present_once_without_readback_or_downgrade() {
        let Some(gpu) = crate::gpu::device::warp_device_for_tests(true) else {
            eprintln!("WARP unavailable; skipping");
            return;
        };
        let screen = Images::default();
        let mut capture = capture_of(&gpu, &screen, DXGI_MODE_ROTATION_IDENTITY);
        let show = |shade| present(&gpu, &screen, (2, 2), shade);
        let mut held = Vec::new();
        for _ in 0..crate::gpu::DEFAULT_BGRA_POOL_SIZE {
            show(10);
            held.push(capture.acquire_gpu(1, 0, false, false).unwrap().unwrap());
        }
        let desktop = capture
            .session
            .as_ref()
            .unwrap()
            .gpu_desktop
            .as_ref()
            .unwrap();
        let spill = desktop
            .bgra_pool
            .acquire_with_pressure(gpu.device(), || crate::memory::Pressure::Normal)
            .unwrap();
        let sequence = capture.sequence;
        for shade in [20, 30] {
            show(shade);
            assert!(capture.acquire_gpu(1, 0, false, false).unwrap().is_none());
        }
        assert_eq!(capture.sequence, sequence);
        assert_eq!(capture.gpu_device().unwrap().generation(), gpu.generation());
        assert!(!gpu.capture_memory_pressure());

        drop(held.pop());
        // No further present. The newest clean picture is still owed to the viewer.
        let last = capture.acquire_gpu(1, 0, false, false).unwrap().unwrap();
        assert_eq!(last.sequence, sequence + 1);
        assert_eq!(capture.readback_gpu_frame(&last).unwrap().bgra, [30; 16]);
        drop(last);
        assert!(capture.acquire_gpu(1, 0, false, false).unwrap().is_none());

        show(35);
        let next = capture.acquire_gpu(1, 0, false, false).unwrap().unwrap();
        show(40);
        assert!(capture.acquire_gpu(1, 0, false, false).unwrap().is_none());
        // The key caller must distinguish congestion from "no desktop yet":
        // only the latter should fall through to CPU capture.
        assert!(matches!(
            capture.acquire_gpu(1, 0, false, true),
            Err(CaptureError::OutputBusy)
        ));
        assert!(matches!(
            capture.snapshot(1, false),
            Err(CaptureError::OutputBusy)
        ));
        assert!(capture.session.as_ref().unwrap().desktop.is_none());
        assert_eq!(capture.sequence, next.sequence);
        capture.invalidate_epoch(6);
        drop(next);
        drop(spill);
        assert!(capture.acquire_gpu(1, 0, false, false).unwrap().is_none());
        assert!(capture.acquire_gpu(1, 0, false, true).unwrap().is_none());
    }

    /// The CPU took over here, and with it H.264, until something moved on the monitor.
    #[test]
    fn a_keyframe_of_a_still_screen_comes_from_the_gpu() {
        let Some(gpu) = crate::gpu::device::warp_device_for_tests(true) else {
            eprintln!("WARP unavailable; skipping");
            return;
        };
        let screen = Images::default();
        let show = |shade: u8| present(&gpu, &screen, (2, 2), shade);
        let mut capture = capture_of(&gpu, &screen, DXGI_MODE_ROTATION_IDENTITY);
        // (shade, sequence, epoch) of the image that is sent
        let look = |capture: &mut OutputCapture, key| {
            let frame = capture.acquire_gpu(1, 0, false, key)?;
            Ok::<_, CaptureError>(frame.map(|frame| {
                let image = capture.readback_gpu_frame(&frame).unwrap();
                (image.bgra[0], frame.sequence, frame.epoch)
            }))
        };
        // Nothing was shown yet.
        assert_eq!(look(&mut capture, true).unwrap(), None);
        show(10);
        assert_eq!(look(&mut capture, false).unwrap(), Some((10, 1, 5)));
        assert_eq!(look(&mut capture, false).unwrap(), None);
        assert_eq!(look(&mut capture, true).unwrap(), Some((10, 2, 5)));
        assert_eq!(look(&mut capture, true).unwrap(), Some((10, 3, 5)));
        // What the screen shows now goes first.
        show(20);
        assert_eq!(look(&mut capture, true).unwrap(), Some((20, 4, 5)));
        // The CPU has the image, for example with sharp text. The same goes for it.
        let read = |capture: &mut OutputCapture, key| {
            let desktop = DesktopKind::Default;
            let image = capture.acquire_cpu(1, 0, false, key, desktop).unwrap();
            image.map(|image| (image.bgra[0], image.sequence))
        };
        assert_eq!(read(&mut capture, false), None);
        assert_eq!(read(&mut capture, true), Some((20, 5)));
        show(25);
        assert_eq!(read(&mut capture, true), Some((25, 6)));
        assert!(capture.session.as_ref().unwrap().gpu_desktop.is_none());
        assert_eq!(read(&mut capture, true), Some((25, 7)));
        assert_eq!(look(&mut capture, true).unwrap(), Some((25, 8, 5)));
        // Nothing from before a pause or another desktop comes out again.
        capture.invalidate_epoch(6);
        assert_eq!(look(&mut capture, true).unwrap(), None);
        show(30);
        assert_eq!(look(&mut capture, true).unwrap(), Some((30, 9, 6)));
        // A kept image that the GPU cannot send counts as a failure, and nobody tries it twice.
        let session = capture.session.as_mut().unwrap();
        session.pointer = pointer::Pointer::drawn_at(1, 1);
        session.gpu_desktop.as_mut().unwrap().clean_bgra =
            gpu.create_owned_bgra_texture(1, 1).unwrap();
        let broken = capture.acquire_gpu(1, 0, true, true);
        assert!(matches!(broken, Err(CaptureError::Backend(_))));
        assert_eq!(capture.sequence, 9);
        // No memory: the CPU has its turn.
        capture.pause_gpu(Instant::now(), "test");
        let paused = look(&mut capture, true);
        assert!(matches!(paused, Err(CaptureError::UnsupportedDxgi(_))));
        // The device is lost, and its images with it.
        capture.gpu_retry = None;
        show(40);
        assert!(look(&mut capture, true).unwrap().is_some());
        let removed = Err(DXGI_ERROR_DEVICE_REMOVED.into());
        screen.borrow_mut().push_back(removed);
        let lost = look(&mut capture, true);
        assert!(matches!(lost, Err(CaptureError::AccessLost)));
        assert!(capture.session.is_none());
    }

    #[test]
    fn readback_bgra_texture_preserves_cursor_rect_on_warp_device() {
        let Some(gpu) = crate::gpu::device::warp_device_for_tests(false) else {
            eprintln!("WARP unavailable; skipping");
            return;
        };
        let tex = gpu.create_owned_bgra_texture(16, 16).unwrap();
        let rect = RectHint {
            x: 2,
            y: 3,
            width: 8,
            height: 8,
        };
        let mut frame = GpuCapturedFrame::from_texture(
            1,
            7,
            2,
            DXGI_MODE_ROTATION_IDENTITY,
            gpu.adapter_luid(),
            tex,
        );
        frame.cursor = Some(CursorState {
            x: 2,
            y: 3,
            visible: true,
        });
        frame.cursor_rect = Some(rect);
        let raw = gpu.readback_bgra(&frame).unwrap();
        assert_eq!(raw.cursor, frame.cursor);
        assert_eq!(raw.cursor_rect, Some(rect));
        assert_eq!(
            raw.dirty_rects,
            vec![RectHint {
                x: 0,
                y: 0,
                width: 16,
                height: 16,
            }]
        );
    }
}
