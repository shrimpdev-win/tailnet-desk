//! D3D11 `ID3D11VideoProcessorBlt` BGRA -> NV12 converter.
//!
//! Converts owned GPU BGRA textures to BT.709 limited-range progressive NV12
//! surfaces with hardware stream rotation and even-dimension padding for odd
//! monitor resolutions (avoiding `E_INVALIDARG` on `DXGI_FORMAT_NV12`).

use super::{
    cursor::upright_dimensions,
    device::GpuDevice,
    pool::{validate_nv12_extent, Nv12TextureLease},
    GpuCapturedFrame,
};
use crate::CaptureError;
use std::{
    mem::ManuallyDrop,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, Weak,
    },
};
use windows::{
    core::Interface,
    Win32::{
        Foundation::RECT,
        Graphics::{
            Direct3D11::*,
            Dxgi::Common::{
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709, DXGI_MODE_ROTATION,
                DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270,
                DXGI_MODE_ROTATION_ROTATE90, DXGI_RATIONAL,
            },
        },
    },
};

/// Visible display extent and even-aligned NV12 coded extent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameExtent {
    pub visible_width: u32,
    pub visible_height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
}

impl FrameExtent {
    /// Computes upright visible dimensions (accounting for DXGI rotation) and
    /// rounds up odd dimensions to even NV12 coded extents.
    pub fn from_native(
        native_width: u32,
        native_height: u32,
        rotation: DXGI_MODE_ROTATION,
    ) -> Result<Self, CaptureError> {
        if native_width == 0 || native_height == 0 {
            return Err(CaptureError::EncodeFailed(format!(
                "invalid native surface size: {native_width}x{native_height}"
            )));
        }
        let (visible_width, visible_height) =
            upright_dimensions(native_width, native_height, rotation);
        let coded_width = visible_width.next_multiple_of(2);
        let coded_height = visible_height.next_multiple_of(2);
        validate_nv12_extent(coded_width, coded_height)?;
        Ok(Self {
            visible_width,
            visible_height,
            coded_width,
            coded_height,
        })
    }

    pub const fn is_padded(self) -> bool {
        self.coded_width != self.visible_width || self.coded_height != self.visible_height
    }
}

pub(crate) fn to_vp_rotation(
    rotation: DXGI_MODE_ROTATION,
) -> (bool, D3D11_VIDEO_PROCESSOR_ROTATION) {
    match rotation {
        DXGI_MODE_ROTATION_ROTATE90 => (true, D3D11_VIDEO_PROCESSOR_ROTATION_90),
        DXGI_MODE_ROTATION_ROTATE180 => (true, D3D11_VIDEO_PROCESSOR_ROTATION_180),
        DXGI_MODE_ROTATION_ROTATE270 => (true, D3D11_VIDEO_PROCESSOR_ROTATION_270),
        _ => (false, D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ProcessorKey {
    native_width: u32,
    native_height: u32,
    coded_width: u32,
    coded_height: u32,
    rotation: i32,
}

// A new output pool or input enumerator invalidates every slot at once, even
// when creating its first view fails. Don't pin the previous generation on error.
pub(super) struct SlotViews<V> {
    owner: Option<u64>,
    slots: Vec<Option<V>>,
}

impl<V> Default for SlotViews<V> {
    fn default() -> Self {
        Self {
            owner: None,
            slots: Vec::new(),
        }
    }
}

impl<V> SlotViews<V> {
    fn get_or_create<E>(
        &mut self,
        owner: u64,
        slot: usize,
        create: impl FnOnce() -> Result<V, E>,
    ) -> Result<&V, E> {
        if self.owner != Some(owner) {
            self.slots.clear();
            self.owner = Some(owner);
        }
        if self.slots.len() <= slot {
            self.slots.resize_with(slot + 1, || None);
        }
        let entry = &mut self.slots[slot];
        match entry {
            Some(view) => Ok(view),
            None => Ok(entry.insert(create()?)),
        }
    }
}

type InputViews<V> = Mutex<SlotViews<V>>;
pub(super) type BgraInputViews = InputViews<ID3D11VideoProcessorInputView>;

// The pool owns the views, not the encoder. A processor can outlive a discarded
// desktop indefinitely, even if it never receives another GPU frame.
struct ProcessorInputs<V> {
    id: u64,
    pool: Weak<InputViews<V>>,
}

impl<V> ProcessorInputs<V> {
    fn new() -> Self {
        // An enumerator's COM address can be reused after a processor reset.
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            pool: Weak::new(),
        }
    }

    fn release(&self) {
        if let Some(pool) = self.pool.upgrade() {
            let mut views = pool.lock().unwrap_or_else(|e| e.into_inner());
            if views.owner == Some(self.id) {
                views.slots.clear();
            }
        }
    }

    fn view<E>(
        &mut self,
        slot: Option<(&Weak<InputViews<V>>, usize)>,
        create: impl FnOnce() -> Result<V, E>,
    ) -> Result<V, E>
    where
        V: Clone,
    {
        let Some((generation, index)) = slot else {
            return create();
        };
        let Some(pool) = generation.upgrade() else {
            // A queued frame still owns this one texture, not the retired pool.
            return create();
        };
        if !self.pool.ptr_eq(generation) {
            self.release();
            self.pool = generation.clone();
        }
        let mut views = pool.lock().unwrap_or_else(|e| e.into_inner());
        views.get_or_create(self.id, index, create).cloned()
    }
}

impl<V> Drop for ProcessorInputs<V> {
    fn drop(&mut self) {
        self.release();
    }
}

struct BgraInput<'a> {
    texture: &'a ID3D11Texture2D,
    slot: Option<(&'a Weak<BgraInputViews>, usize)>,
    native_width: u32,
    native_height: u32,
    rotation: DXGI_MODE_ROTATION,
}

struct CachedProcessor {
    key: ProcessorKey,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    output_views: SlotViews<ID3D11VideoProcessorOutputView>,
    input_views: ProcessorInputs<ID3D11VideoProcessorInputView>,
}

struct ProcessorCore {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    video_context1: Option<ID3D11VideoContext1>,
    context: ID3D11DeviceContext,
    cached: Option<CachedProcessor>,
    frame_index: u32,
}

/// GPU BGRA -> NV12 converter backed by `ID3D11VideoDevice` / `ID3D11VideoContext`.
///
/// Field drop order ensures all D3D11 video interfaces (`core`) release before
/// `gpu_device` drops its shared device / `IMFDXGIDeviceManager` reference.
pub struct Nv12VideoProcessor {
    core: ProcessorCore,
    gpu_device: Option<GpuDevice>,
}

impl Nv12VideoProcessor {
    pub fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Result<Self, CaptureError> {
        let video_device: ID3D11VideoDevice = device.cast().map_err(|err| {
            CaptureError::UnsupportedDxgi(format!(
                "D3D11 device does not expose ID3D11VideoDevice: {err}"
            ))
        })?;
        let video_context: ID3D11VideoContext = context.cast().map_err(|err| {
            CaptureError::UnsupportedDxgi(format!(
                "D3D11 context does not expose ID3D11VideoContext: {err}"
            ))
        })?;
        let video_context1 = context.cast::<ID3D11VideoContext1>().ok();
        Ok(Self {
            core: ProcessorCore {
                video_device,
                video_context,
                video_context1,
                context: context.clone(),
                cached: None,
                frame_index: 0,
            },
            gpu_device: None,
        })
    }

    /// Creates a video processor bound to `gpu_device` so every
    /// [`Self::convert_bgra_to_nv12`] call automatically holds
    /// [`GpuDevice::lock_context`] around `CreateVideoProcessorInputView`,
    /// `VideoProcessorBlt`, and `ID3D11DeviceContext::Flush` before returning.
    pub fn for_gpu_device(gpu_device: &GpuDevice) -> Result<Self, CaptureError> {
        let mut this = Self::new(gpu_device.device(), gpu_device.context())?;
        this.gpu_device = Some(gpu_device.clone());
        Ok(this)
    }

    pub fn uses_video_context1_colorspace(&self) -> bool {
        self.core.video_context1.is_some()
    }

    pub fn reset(&mut self) {
        self.core.cached = None;
        self.core.frame_index = 0;
    }

    /// Converts `bgra_texture` to NV12 inside `nv12_lease`, applying rotation and
    /// BT.709 studio-range conversion on the GPU, then flushes the immediate
    /// command buffer before releasing [`GpuDevice::lock_context`].
    pub fn convert_bgra_to_nv12(
        &mut self,
        bgra_texture: &ID3D11Texture2D,
        native_width: u32,
        native_height: u32,
        rotation: DXGI_MODE_ROTATION,
        nv12_lease: &Nv12TextureLease,
    ) -> Result<FrameExtent, CaptureError> {
        self.convert_bgra_with_slot(
            BgraInput {
                texture: bgra_texture,
                slot: None,
                native_width,
                native_height,
                rotation,
            },
            nv12_lease,
        )
    }

    /// Converts a [`GpuCapturedFrame`] to NV12 inside `nv12_lease`, reusing cached
    /// `ID3D11VideoProcessorInputView` handles for pooled BGRA textures to avoid
    /// per-frame D3D11 view creation.
    pub fn convert_frame_to_nv12(
        &mut self,
        frame: &GpuCapturedFrame,
        nv12_lease: &Nv12TextureLease,
    ) -> Result<FrameExtent, CaptureError> {
        self.convert_bgra_with_slot(
            BgraInput {
                texture: &frame.bgra_texture,
                slot: bgra_cache_slot(frame),
                native_width: frame.native_width,
                native_height: frame.native_height,
                rotation: frame.rotation,
            },
            nv12_lease,
        )
    }

    fn convert_bgra_with_slot(
        &mut self,
        input: BgraInput<'_>,
        nv12_lease: &Nv12TextureLease,
    ) -> Result<FrameExtent, CaptureError> {
        let extent =
            FrameExtent::from_native(input.native_width, input.native_height, input.rotation)?;
        if nv12_lease.coded_width() != extent.coded_width
            || nv12_lease.coded_height() != extent.coded_height
        {
            return Err(CaptureError::EncodeFailed(format!(
                "NV12 pool texture {}x{} does not match expected coded extent {}x{}",
                nv12_lease.coded_width(),
                nv12_lease.coded_height(),
                extent.coded_width,
                extent.coded_height
            )));
        }

        // Hold the lightweight in-process GPU context mutex strictly around
        // immediate-context state setup, view creation, VideoProcessorBlt, and Flush
        // (microseconds of command enqueue, zero CPU stalls, never blocks on MFT).
        let _ctx = self.gpu_device.as_ref().map(GpuDevice::lock_context);
        self.core
            .convert_bgra_to_nv12_locked(input, extent, nv12_lease)?;
        Ok(extent)
    }
}

impl ProcessorCore {
    fn ensure_processor(
        &mut self,
        native_width: u32,
        native_height: u32,
        extent: FrameExtent,
        rotation: DXGI_MODE_ROTATION,
    ) -> Result<&mut CachedProcessor, CaptureError> {
        let key = ProcessorKey {
            native_width,
            native_height,
            coded_width: extent.coded_width,
            coded_height: extent.coded_height,
            rotation: rotation.0,
        };
        let recreate = self.cached.as_ref().is_none_or(|c| c.key != key);
        if recreate {
            self.cached = None;
            let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                InputWidth: native_width,
                InputHeight: native_height,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                OutputWidth: extent.coded_width,
                OutputHeight: extent.coded_height,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            // SAFETY: Valid content descriptor on the live video device.
            let enumerator = unsafe { self.video_device.CreateVideoProcessorEnumerator(&content) }
                .map_err(|e| {
                    CaptureError::Backend(format!("CreateVideoProcessorEnumerator: {e}"))
                })?;
            let processor = unsafe { self.video_device.CreateVideoProcessor(&enumerator, 0) }
                .map_err(|e| CaptureError::Backend(format!("CreateVideoProcessor: {e}")))?;

            self.configure_static_state(&processor, native_width, native_height, extent, rotation);
            self.cached = Some(CachedProcessor {
                key,
                enumerator,
                processor,
                output_views: SlotViews::default(),
                input_views: ProcessorInputs::new(),
            });
        }
        Ok(self.cached.as_mut().expect("processor cached"))
    }

    fn configure_static_state(
        &self,
        processor: &ID3D11VideoProcessor,
        native_width: u32,
        native_height: u32,
        extent: FrameExtent,
        rotation: DXGI_MODE_ROTATION,
    ) {
        let src_rect = RECT {
            left: 0,
            top: 0,
            right: native_width as i32,
            bottom: native_height as i32,
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: extent.visible_width as i32,
            bottom: extent.visible_height as i32,
        };
        let target_rect = RECT {
            left: 0,
            top: 0,
            right: extent.coded_width as i32,
            bottom: extent.coded_height as i32,
        };
        let bg_color = D3D11_VIDEO_COLOR {
            Anonymous: D3D11_VIDEO_COLOR_0 {
                RGBA: D3D11_VIDEO_COLOR_RGBA {
                    R: 0.0,
                    G: 0.0,
                    B: 0.0,
                    A: 1.0,
                },
            },
        };
        let (rot_enable, vp_rot) = to_vp_rotation(rotation);

        // SAFETY: All rects/colors are valid stack values and `processor` is live on this context.
        unsafe {
            self.video_context.VideoProcessorSetStreamFrameFormat(
                processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            self.video_context
                .VideoProcessorSetStreamAutoProcessingMode(processor, 0, false);
            self.video_context.VideoProcessorSetStreamSourceRect(
                processor,
                0,
                true,
                Some(&src_rect),
            );
            self.video_context
                .VideoProcessorSetStreamDestRect(processor, 0, true, Some(&dst_rect));
            self.video_context.VideoProcessorSetOutputTargetRect(
                processor,
                true,
                Some(&target_rect),
            );
            self.video_context
                .VideoProcessorSetOutputBackgroundColor(processor, false, &bg_color);
            self.video_context
                .VideoProcessorSetStreamRotation(processor, 0, rot_enable, vp_rot);

            if let Some(vc1) = &self.video_context1 {
                vc1.VideoProcessorSetStreamColorSpace1(
                    processor,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                vc1.VideoProcessorSetOutputColorSpace1(
                    processor,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                );
            } else {
                // Fallback D3D11.0 bitfield:
                // bit 0: Usage (0=Playback), bit 1: RGB_Range (0=Full),
                // bit 2: YCbCr_Matrix (1=BT.709), bits 4..5: Nominal_Range (1=16..235).
                let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
                let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (1 << 2) | (1 << 4),
                };
                self.video_context
                    .VideoProcessorSetStreamColorSpace(processor, 0, &in_cs);
                self.video_context
                    .VideoProcessorSetOutputColorSpace(processor, &out_cs);
            }
        }
    }

    fn convert_bgra_to_nv12_locked(
        &mut self,
        input: BgraInput<'_>,
        extent: FrameExtent,
        nv12_lease: &Nv12TextureLease,
    ) -> Result<(), CaptureError> {
        let video_device = self.video_device.clone();
        let video_context = self.video_context.clone();
        let frame_index = self.frame_index;
        self.frame_index = self.frame_index.wrapping_add(1);

        let cached = self.ensure_processor(
            input.native_width,
            input.native_height,
            extent,
            input.rotation,
        )?;
        let enumerator = &cached.enumerator;

        // Obtain or cache output view for this NV12 pool slot.
        let out_view = cached.output_views.get_or_create(
            nv12_lease.pool_id(),
            nv12_lease.slot_index(),
            || create_output_view(&video_device, enumerator, nv12_lease.texture()),
        )?;

        // Reuse cached input views for pooled BGRA slots; fallback/standalone
        // textures still use a transient per-call view.
        let create = || create_input_view(&video_device, enumerator, input.texture);
        let in_view = cached.input_views.view(input.slot, create)?;

        let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: ManuallyDrop::new(Some(in_view)),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        }];

        // SAFETY: Both views belong to `cached.enumerator` on this device; `ManuallyDrop::take`
        // releases `pInputSurface` unconditionally whether `VideoProcessorBlt` succeeds or fails.
        let blt_result = unsafe {
            let res =
                video_context.VideoProcessorBlt(&cached.processor, out_view, frame_index, &streams);
            drop(ManuallyDrop::take(&mut streams[0].pInputSurface));
            drop(ManuallyDrop::take(&mut streams[0].pInputSurfaceRight));
            res
        };
        blt_result.map_err(|e| CaptureError::Backend(format!("VideoProcessorBlt: {e}")))?;

        // Flush the immediate command buffer BEFORE releasing the context lock and
        // handing the NV12 surface to an async Media Foundation MFT.
        // SAFETY: Immediate context is live on this device.
        unsafe { self.context.Flush() };
        Ok(())
    }
}

fn bgra_cache_slot(frame: &GpuCapturedFrame) -> Option<(&Weak<BgraInputViews>, usize)> {
    let lease = frame.bgra_lease()?;
    if lease.texture().as_raw() != frame.bgra_texture.as_raw() {
        return None;
    }
    lease.input_slot()
}

fn create_output_view(
    video_device: &ID3D11VideoDevice,
    enumerator: &ID3D11VideoProcessorEnumerator,
    texture: &ID3D11Texture2D,
) -> Result<ID3D11VideoProcessorOutputView, CaptureError> {
    let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
        },
    };
    let out_resource: ID3D11Resource = texture.cast()?;
    let mut out_view = None;
    // SAFETY: Output texture is a valid NV12 render-target texture on this device.
    unsafe {
        video_device.CreateVideoProcessorOutputView(
            &out_resource,
            enumerator,
            &out_desc,
            Some(&mut out_view),
        )
    }
    .map_err(|e| CaptureError::Backend(format!("CreateVideoProcessorOutputView: {e}")))?;
    out_view
        .ok_or_else(|| CaptureError::Backend("CreateVideoProcessorOutputView returned null".into()))
}

fn create_input_view(
    video_device: &ID3D11VideoDevice,
    enumerator: &ID3D11VideoProcessorEnumerator,
    texture: &ID3D11Texture2D,
) -> Result<ID3D11VideoProcessorInputView, CaptureError> {
    let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
        FourCC: 0,
        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPIV {
                MipSlice: 0,
                ArraySlice: 0,
            },
        },
    };
    let in_resource: ID3D11Resource = texture.cast()?;
    let mut in_view = None;
    // SAFETY: Input BGRA texture belongs to the same D3D11 device.
    unsafe {
        video_device.CreateVideoProcessorInputView(
            &in_resource,
            enumerator,
            &in_desc,
            Some(&mut in_view),
        )
    }
    .map_err(|e| CaptureError::Backend(format!("CreateVideoProcessorInputView: {e}")))?;
    in_view
        .ok_or_else(|| CaptureError::Backend("CreateVideoProcessorInputView returned null".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED,
    };

    #[test]
    fn frame_extent_pads_odd_resolutions_and_swaps_for_90_270_rotation() {
        let odd = FrameExtent::from_native(1919, 1079, DXGI_MODE_ROTATION_IDENTITY).unwrap();
        assert_eq!(
            odd,
            FrameExtent {
                visible_width: 1919,
                visible_height: 1079,
                coded_width: 1920,
                coded_height: 1080,
            }
        );
        assert!(odd.is_padded());

        let even = FrameExtent::from_native(1920, 1080, DXGI_MODE_ROTATION_IDENTITY).unwrap();
        assert!(!even.is_padded());
        assert_eq!((even.coded_width, even.coded_height), (1920, 1080));

        let portrait = FrameExtent::from_native(1920, 1080, DXGI_MODE_ROTATION_ROTATE90).unwrap();
        assert_eq!(
            portrait,
            FrameExtent {
                visible_width: 1080,
                visible_height: 1920,
                coded_width: 1080,
                coded_height: 1920,
            }
        );

        let portrait_odd =
            FrameExtent::from_native(1919, 1079, DXGI_MODE_ROTATION_ROTATE270).unwrap();
        assert_eq!(
            portrait_odd,
            FrameExtent {
                visible_width: 1079,
                visible_height: 1919,
                coded_width: 1080,
                coded_height: 1920,
            }
        );
        assert!(portrait_odd.is_padded());
    }

    #[test]
    fn rotation_mapping_covers_all_dxgi_modes() {
        assert_eq!(
            to_vp_rotation(DXGI_MODE_ROTATION_IDENTITY),
            (false, D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY)
        );
        assert_eq!(
            to_vp_rotation(DXGI_MODE_ROTATION_UNSPECIFIED),
            (false, D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY)
        );
        assert_eq!(
            to_vp_rotation(DXGI_MODE_ROTATION_ROTATE90),
            (true, D3D11_VIDEO_PROCESSOR_ROTATION_90)
        );
        assert_eq!(
            to_vp_rotation(DXGI_MODE_ROTATION_ROTATE180),
            (true, D3D11_VIDEO_PROCESSOR_ROTATION_180)
        );
        assert_eq!(
            to_vp_rotation(DXGI_MODE_ROTATION_ROTATE270),
            (true, D3D11_VIDEO_PROCESSOR_ROTATION_270)
        );
    }

    #[test]
    fn failed_output_view_replacement_releases_every_old_slot() {
        let mut cache = SlotViews::default();
        let surface = Arc::new(1);
        let old = Arc::downgrade(&surface);
        for slot in [0, 2] {
            cache
                .get_or_create(10, slot, || Ok::<_, u8>(surface.clone()))
                .unwrap();
        }
        drop(surface);
        assert!(old.upgrade().is_some());
        assert_eq!(cache.get_or_create(11, 0, || Err(7)), Err(7));
        assert!(old.upgrade().is_none());
        let new = cache.get_or_create(11, 2, || Ok::<_, u8>(Arc::new(2)));
        assert_eq!(**new.unwrap(), 2);
    }

    #[test]
    fn retired_bgra_pool_releases_views_without_another_encode() {
        let pool = Arc::new(Mutex::new(SlotViews::default()));
        let generation = Arc::downgrade(&pool);
        let mut processor = ProcessorInputs::new();
        let render = |shade| Ok::<_, ()>(Arc::new(shade));
        let slot = Some((&generation, 0));
        let frame = processor.view(slot, || render(10)).unwrap();
        let cached = Arc::downgrade(&frame);
        drop(frame);
        assert_eq!(*processor.view(slot, || render(20)).unwrap(), 10);
        assert_eq!(*processor.view(None, || render(30)).unwrap(), 30);
        assert!(cached.upgrade().is_some());
        drop(pool);
        assert!(cached.upgrade().is_none());

        // A late lease still converts, but cannot repopulate the dead pool or
        // displace a view belonging to the replacement pool's same slot.
        let next = Arc::new(Mutex::new(SlotViews::default()));
        let next_generation = Arc::downgrade(&next);
        let new_slot = Some((&next_generation, 0));
        assert_eq!(*processor.view(new_slot, || render(40)).unwrap(), 40);
        assert_eq!(*processor.view(slot, || render(50)).unwrap(), 50);
        assert_eq!(*processor.view(new_slot, || render(60)).unwrap(), 40);
    }

    #[test]
    fn replacing_a_processor_releases_only_its_own_views() {
        let pool = Arc::new(Mutex::new(SlotViews::default()));
        let generation = Arc::downgrade(&pool);
        let slot = Some((&generation, 1));
        let mut first = ProcessorInputs::new();
        let mut second = ProcessorInputs::new();
        let render = |shade| Ok::<_, ()>(Arc::new(shade));
        let old = Arc::downgrade(&first.view(slot, || render(1)).unwrap());
        let current = Arc::downgrade(&second.view(slot, || render(2)).unwrap());
        assert!(old.upgrade().is_none());
        drop(first);
        assert_eq!(*current.upgrade().unwrap(), 2);
        drop(second);
        assert!(current.upgrade().is_none());
    }

    #[test]
    fn bgra_cache_slot_uses_pooled_leases_only() {
        use crate::gpu::{bgra_pool::BgraPool, device::warp_device_for_tests};

        let Some(gpu) = warp_device_for_tests(false) else {
            return;
        };
        let mut pool = BgraPool::new(1);
        let pooled = pool.acquire_for_size(gpu.device(), 64, 64).unwrap();
        let expected = pooled.input_slot().unwrap().0.clone();

        let fallback = pool
            .acquire_with_pressure(gpu.device(), || crate::memory::Pressure::Normal)
            .unwrap();
        assert!(fallback.is_fallback());

        let luid = gpu.adapter_luid();
        let rot = DXGI_MODE_ROTATION_IDENTITY;
        let mut pooled_frame = GpuCapturedFrame::from_lease(0, 1, 1, rot, luid, pooled);
        let (pool_views, slot) = bgra_cache_slot(&pooled_frame).unwrap();
        assert!(pool_views.ptr_eq(&expected));
        assert_eq!(slot, 0);

        let fallback_frame = GpuCapturedFrame::from_lease(0, 2, 1, rot, luid, fallback);
        assert!(bgra_cache_slot(&fallback_frame).is_none());

        let standalone_tex = gpu.create_owned_bgra_texture(64, 64).unwrap();
        let standalone = GpuCapturedFrame::from_texture(0, 3, 1, rot, luid, standalone_tex.clone());
        assert!(bgra_cache_slot(&standalone).is_none());

        // If `bgra_texture` diverges from the attached lease, do not key off the lease slot.
        pooled_frame.bgra_texture = standalone_tex;
        assert!(bgra_cache_slot(&pooled_frame).is_none());
    }
}
