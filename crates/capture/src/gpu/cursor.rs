//! GPU-side DXGI hardware pointer compositing onto owned BGRA textures.
//!
//! Solves the M0/Opus critical finding where GPU Zero-Copy bypassed CPU cursor
//! blending (`dxgi.rs:240-243`). Instead of reading back the entire frame, this
//! compositor copies only the clipped cursor bounding rectangle (~32x32..64x64)
//! into a small reusable `D3D11_USAGE_STAGING` patch, applies exact DXGI color,
//! masked-color XOR, and monochrome AND/XOR pointer blending (with full display
//! rotation support), and uploads only that small patch back onto the owned GPU
//! BGRA texture before `ID3D11VideoProcessorBlt`.

use super::device::GpuDevice;
use crate::{CaptureError, CursorState, RectHint};
use windows::Win32::Graphics::{
    Direct3D11::*,
    Dxgi::{
        Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_ROTATE180,
            DXGI_MODE_ROTATION_ROTATE270, DXGI_MODE_ROTATION_ROTATE90, DXGI_SAMPLE_DESC,
        },
        DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE,
        DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
        DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
    },
};

const MAX_CURSOR_PATCH_DIM: u32 = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerShapeKind {
    Monochrome,
    Color,
    MaskedColor,
}

impl PointerShapeKind {
    pub fn from_dxgi(kind: DXGI_OUTDUPL_POINTER_SHAPE_TYPE) -> Option<Self> {
        match kind {
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME => Some(Self::Monochrome),
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR => Some(Self::Color),
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR => Some(Self::MaskedColor),
            _ => None,
        }
    }
}

/// Parsed DXGI hardware pointer bitmap shared between CPU and GPU compositors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointerShapeData {
    pub kind: PointerShapeKind,
    pub width: u32,
    pub height: u32,
    pub pitch: usize,
    pub data: Vec<u8>,
}

impl PointerShapeData {
    /// Validates and constructs a pointer shape from DXGI metadata and bytes.
    pub fn from_dxgi(info: DXGI_OUTDUPL_POINTER_SHAPE_INFO, data: Vec<u8>) -> Option<Self> {
        let kind = PointerShapeKind::from_dxgi(DXGI_OUTDUPL_POINTER_SHAPE_TYPE(info.Type as i32))?;
        let (height, min_pitch) = match kind {
            PointerShapeKind::Monochrome if info.Height.is_multiple_of(2) => {
                (info.Height / 2, info.Width.div_ceil(8))
            }
            PointerShapeKind::Color | PointerShapeKind::MaskedColor => {
                (info.Height, info.Width.checked_mul(4)?)
            }
            _ => return None,
        };
        let pitch = info.Pitch as usize;
        if info.Width == 0
            || height == 0
            || info.Pitch < min_pitch
            || pitch.checked_mul(info.Height as usize)? > data.len()
        {
            return None;
        }
        Some(Self {
            kind,
            width: info.Width,
            height,
            pitch,
            data,
        })
    }

    /// Blends one pointer pixel `(sx, sy)` onto a destination `[B, G, R]` slice.
    #[inline]
    pub fn blend_bgr(&self, sx: usize, sy: usize, bgr: &mut [u8]) {
        let line = sy * self.pitch;
        match self.kind {
            PointerShapeKind::Monochrome => {
                let mask = 0x80u8 >> (sx % 8);
                let index = line + sx / 8;
                let and_byte = if self.data[index] & mask != 0 { 255 } else { 0 };
                let xor_byte = if self.data[index + self.height as usize * self.pitch] & mask != 0 {
                    255
                } else {
                    0
                };
                for channel in bgr {
                    *channel = (*channel & and_byte) ^ xor_byte;
                }
            }
            PointerShapeKind::MaskedColor => {
                let offset = line + sx * 4;
                let pixel = &self.data[offset..offset + 4];
                let xor_mask = pixel[3] == 255;
                for (channel, &src) in bgr.iter_mut().zip(pixel) {
                    *channel = if xor_mask { *channel ^ src } else { src };
                }
            }
            PointerShapeKind::Color => {
                let offset = line + sx * 4;
                let pixel = &self.data[offset..offset + 4];
                let alpha = u32::from(pixel[3]);
                for (channel, &src) in bgr.iter_mut().zip(pixel) {
                    *channel = ((u32::from(src) * alpha
                        + u32::from(*channel) * (255 - alpha)
                        + 127)
                        / 255) as u8;
                }
            }
        }
    }
}

/// Borrowed cursor state + shape to composite onto a GPU frame.
#[derive(Clone, Copy)]
pub struct CursorOverlay<'a> {
    pub position: CursorState,
    pub shape: &'a PointerShapeData,
}

/// Returns upright `(width, height)` corresponding to a native texture and DXGI rotation.
pub fn upright_dimensions(
    native_width: u32,
    native_height: u32,
    rotation: DXGI_MODE_ROTATION,
) -> (u32, u32) {
    match rotation {
        DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270 => (native_height, native_width),
        _ => (native_width, native_height),
    }
}

/// Maps an upright desktop pixel `(dx, dy)` inversely to its native unrotated
/// texture coordinate `(nx, ny)` prior to `VideoProcessorSetStreamRotation`.
#[inline]
pub fn upright_to_native(
    dx: u32,
    dy: u32,
    native_width: u32,
    native_height: u32,
    rotation: DXGI_MODE_ROTATION,
) -> (u32, u32) {
    match rotation {
        // Forward ROTATE90: (nx, ny) -> (native_height - 1 - ny, nx)
        DXGI_MODE_ROTATION_ROTATE90 => (dy, native_height - 1 - dx),
        // Forward ROTATE180: (nx, ny) -> (native_width - 1 - nx, native_height - 1 - ny)
        DXGI_MODE_ROTATION_ROTATE180 => (native_width - 1 - dx, native_height - 1 - dy),
        // Forward ROTATE270: (nx, ny) -> (ny, native_width - 1 - nx)
        DXGI_MODE_ROTATION_ROTATE270 => (native_width - 1 - dy, dx),
        _ => (dx, dy),
    }
}

/// Computes the clipped upright cursor rect and corresponding native-texture bounding box.
pub fn cursor_bounds(
    native_width: u32,
    native_height: u32,
    rotation: DXGI_MODE_ROTATION,
    overlay: CursorOverlay<'_>,
) -> Option<(RectHint, D3D11_BOX)> {
    if !overlay.position.visible || native_width == 0 || native_height == 0 {
        return None;
    }
    let (up_w, up_h) = upright_dimensions(native_width, native_height, rotation);
    let left = i64::from(overlay.position.x);
    let top = i64::from(overlay.position.y);
    let right = (left + i64::from(overlay.shape.width)).min(i64::from(up_w));
    let bottom = (top + i64::from(overlay.shape.height)).min(i64::from(up_h));
    let x0 = left.max(0);
    let y0 = top.max(0);
    if right <= x0 || bottom <= y0 {
        return None;
    }
    let upright = RectHint {
        x: x0 as u32,
        y: y0 as u32,
        width: (right - x0) as u32,
        height: (bottom - y0) as u32,
    };
    let (nx0, ny0) = upright_to_native(upright.x, upright.y, native_width, native_height, rotation);
    let (nx1, ny1) = upright_to_native(
        upright.x + upright.width - 1,
        upright.y + upright.height - 1,
        native_width,
        native_height,
        rotation,
    );
    let native_box = D3D11_BOX {
        left: nx0.min(nx1),
        top: ny0.min(ny1),
        front: 0,
        right: nx0.max(nx1) + 1,
        bottom: ny0.max(ny1) + 1,
        back: 1,
    };
    Some((upright, native_box))
}

/// Blends the cursor overlay directly into a mapped BGRA patch whose top-left
/// corresponds to `(native_box.left, native_box.top)` of the native texture.
pub fn composite_patch_in_place(
    patch_bgra: &mut [u8],
    patch_pitch: usize,
    native_width: u32,
    native_height: u32,
    rotation: DXGI_MODE_ROTATION,
    overlay: CursorOverlay<'_>,
) -> Option<RectHint> {
    let (upright, native_box) = cursor_bounds(native_width, native_height, rotation, overlay)?;
    let box_w = native_box.right - native_box.left;
    let box_h = native_box.bottom - native_box.top;
    if patch_pitch < box_w as usize * 4
        || patch_pitch.checked_mul(box_h as usize)? > patch_bgra.len()
    {
        return None;
    }
    let left = i64::from(overlay.position.x);
    let top = i64::from(overlay.position.y);
    for dy in upright.y..upright.y + upright.height {
        let sy = (i64::from(dy) - top) as usize;
        for dx in upright.x..upright.x + upright.width {
            let sx = (i64::from(dx) - left) as usize;
            let (nx, ny) = upright_to_native(dx, dy, native_width, native_height, rotation);
            let px = (nx - native_box.left) as usize;
            let py = (ny - native_box.top) as usize;
            let offset = py * patch_pitch + px * 4;
            overlay
                .shape
                .blend_bgr(sx, sy, &mut patch_bgra[offset..offset + 3]);
        }
    }
    Some(upright)
}

struct PatchMapGuard<'a>(&'a ID3D11DeviceContext, &'a ID3D11Texture2D);
impl Drop for PatchMapGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: Created strictly after a successful Map on subresource 0.
        unsafe { self.0.Unmap(self.1, 0) };
    }
}

/// Coordinates of a composited cursor patch currently resident in
/// [`GpuCursorCompositor`]'s private staging texture, ready to be uploaded
/// onto a leased destination BGRA texture via
/// [`GpuCursorCompositor::upload_prepared_patch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreparedCursorPatch {
    pub upright: RectHint,
    native_box: D3D11_BOX,
}

/// Without memory for the patch, the output is handed to CPU capture for a while.
fn new_staging(
    create: impl FnOnce(&mut Option<ID3D11Texture2D>) -> windows::core::Result<()>,
) -> Result<ID3D11Texture2D, CaptureError> {
    let mut texture = None;
    create(&mut texture)
        .map_err(CaptureError::from)
        .and_then(|()| {
            texture.ok_or_else(|| {
                CaptureError::Backend("CreateTexture2D(cursor staging) returned null".into())
            })
        })
        .map_err(crate::dxgi::texture_error)
}

/// Reusable GPU cursor-region staging compositor for owned BGRA textures.
#[derive(Default)]
pub struct GpuCursorCompositor {
    staging: Option<(u32, u32, ID3D11Texture2D)>,
}

impl GpuCursorCompositor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.staging = None;
    }

    fn ensure_staging(
        &mut self,
        device: &ID3D11Device,
        width: u32,
        height: u32,
    ) -> Result<&ID3D11Texture2D, CaptureError> {
        let need_alloc = self
            .staging
            .as_ref()
            .is_none_or(|(w, h, _)| *w < width || *h < height);
        if need_alloc {
            let alloc_w = width.clamp(64, MAX_CURSOR_PATCH_DIM);
            let alloc_h = height.clamp(64, MAX_CURSOR_PATCH_DIM);
            let desc = D3D11_TEXTURE2D_DESC {
                Width: alloc_w,
                Height: alloc_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: (D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0) as u32,
                MiscFlags: 0,
            };
            let tex = new_staging(|tex| {
                // SAFETY: Valid small BGRA staging descriptor and live out pointer.
                unsafe { device.CreateTexture2D(&desc, None, Some(tex)) }
            })?;
            self.staging = Some((alloc_w, alloc_h, tex));
        }
        Ok(&self.staging.as_ref().expect("staging just ensured").2)
    }

    /// Stage 1 of split GPU cursor compositing: copies ONLY the tiny clipped
    /// cursor bounding box from `source` (e.g. `clean_bgra`, avoiding a RAW GPU
    /// hazard on a full-frame `CopyResource` to the output lease) into the
    /// compositor's private staging patch under a brief `gpu_device.lock_context()`,
    /// then drops the context lock BEFORE synchronous `Map(READ_WRITE)` + CPU
    /// pointer blending + `Unmap`.
    ///
    /// Pair with [`Self::upload_prepared_patch`] inside the subsequent short
    /// GPU-enqueue-only `lock_context()` alongside `CopyResource(lease, source)`.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_patch_from_source(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        gpu_device: Option<&GpuDevice>,
        source: &ID3D11Texture2D,
        native_width: u32,
        native_height: u32,
        rotation: DXGI_MODE_ROTATION,
        overlay: CursorOverlay<'_>,
    ) -> Result<Option<PreparedCursorPatch>, CaptureError> {
        let Some((upright, native_box)) =
            cursor_bounds(native_width, native_height, rotation, overlay)
        else {
            return Ok(None);
        };
        let box_w = native_box.right - native_box.left;
        let box_h = native_box.bottom - native_box.top;
        if box_w > MAX_CURSOR_PATCH_DIM || box_h > MAX_CURSOR_PATCH_DIM {
            return Err(CaptureError::Backend(format!(
                "oversized GPU cursor patch: {box_w}x{box_h}"
            )));
        }
        let mut source_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: Valid live source texture; `source_desc` is an exclusive local out-param.
        unsafe { source.GetDesc(&mut source_desc) };
        if source_desc.Width < native_box.right || source_desc.Height < native_box.bottom {
            return Err(CaptureError::Backend(format!(
                "cursor source texture {}x{} smaller than patch box {}..{}x{}..{}",
                source_desc.Width,
                source_desc.Height,
                native_box.left,
                native_box.right,
                native_box.top,
                native_box.bottom
            )));
        }
        let staging = self.ensure_staging(device, box_w, box_h)?;

        // 1. Copy only the tiny cursor bounding box from GPU VRAM -> staging
        //    under a brief GPU-enqueue-only context lock.
        {
            let _ctx = gpu_device.map(GpuDevice::lock_context);
            // SAFETY: `native_box` is verified within `source` extents and `staging`
            // is at least `box_w x box_h`.
            unsafe {
                context.CopySubresourceRegion(staging, 0, 0, 0, 0, source, 0, Some(&native_box));
            }
        }

        // 2. Map the capture thread's private staging patch for read-write and
        //    blend exact cursor pixels WITHOUT holding `context_lock`. D3D11's
        //    `SetMultithreadProtected(TRUE)` guards `Map`/`Unmap` safely without
        //    blocking concurrent `VideoProcessorBlt` command submission.
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `staging` was created with D3D11_USAGE_STAGING + READ|WRITE and is unmapped.
        unsafe { context.Map(staging, 0, D3D11_MAP_READ_WRITE, 0, Some(&mut mapped))? };
        {
            let _guard = PatchMapGuard(context, staging);
            let pitch = mapped.RowPitch as usize;
            let patch_len = pitch
                .checked_mul(box_h as usize)
                .ok_or_else(|| CaptureError::Backend("cursor staging pitch overflow".into()))?;
            if mapped.pData.is_null() || pitch < box_w as usize * 4 {
                return Err(CaptureError::Backend(
                    "invalid mapped cursor staging".into(),
                ));
            }
            // SAFETY: `mapped.pData` is valid and exclusively mapped for `patch_len` bytes.
            let slice =
                unsafe { std::slice::from_raw_parts_mut(mapped.pData.cast::<u8>(), patch_len) };
            let drawn = composite_patch_in_place(
                slice,
                pitch,
                native_width,
                native_height,
                rotation,
                overlay,
            );
            debug_assert_eq!(drawn, Some(upright));
        }

        Ok(Some(PreparedCursorPatch {
            upright,
            native_box,
        }))
    }

    /// Stage 2 of split GPU cursor compositing: uploads the tiny blended cursor
    /// patch from the private staging texture onto `target`.
    ///
    /// Call under the same short GPU-enqueue-only `context_lock` right after
    /// `CopyResource(target, clean_bgra)` so the full-frame copy and cursor
    /// patch overlay are strictly ordered in the immediate command buffer with
    /// zero CPU stalls.
    pub fn upload_prepared_patch(
        &self,
        context: &ID3D11DeviceContext,
        target: &ID3D11Texture2D,
        patch: &PreparedCursorPatch,
    ) -> Result<(), CaptureError> {
        let box_w = patch.native_box.right - patch.native_box.left;
        let box_h = patch.native_box.bottom - patch.native_box.top;
        let Some((alloc_w, alloc_h, staging)) = self.staging.as_ref() else {
            return Err(CaptureError::Backend(
                "cursor staging texture missing before upload".into(),
            ));
        };
        if *alloc_w < box_w || *alloc_h < box_h {
            return Err(CaptureError::Backend(format!(
                "cursor staging {}x{} smaller than prepared patch {}x{}",
                alloc_w, alloc_h, box_w, box_h
            )));
        }
        let mut target_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: Valid live target texture; `target_desc` is an exclusive local out-param.
        unsafe { target.GetDesc(&mut target_desc) };
        if target_desc.Width < patch.native_box.right
            || target_desc.Height < patch.native_box.bottom
        {
            return Err(CaptureError::Backend(format!(
                "cursor target texture {}x{} smaller than patch box {}..{}x{}..{}",
                target_desc.Width,
                target_desc.Height,
                patch.native_box.left,
                patch.native_box.right,
                patch.native_box.top,
                patch.native_box.bottom
            )));
        }
        let patch_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: box_w,
            bottom: box_h,
            back: 1,
        };
        // SAFETY: `patch_box` fits within `staging` and destination coordinates fit within `target`.
        unsafe {
            context.CopySubresourceRegion(
                target,
                0,
                patch.native_box.left,
                patch.native_box.top,
                0,
                staging,
                0,
                Some(&patch_box),
            );
        }
        Ok(())
    }

    /// Composites `overlay` directly onto `target` (an owned GPU BGRA texture)
    /// touching only the cursor's clipped bounding box.
    #[allow(clippy::too_many_arguments)]
    pub fn composite_onto_texture(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        target: &ID3D11Texture2D,
        native_width: u32,
        native_height: u32,
        rotation: DXGI_MODE_ROTATION,
        overlay: CursorOverlay<'_>,
    ) -> Result<Option<RectHint>, CaptureError> {
        let Some(patch) = self.prepare_patch_from_source(
            device,
            context,
            None,
            target,
            native_width,
            native_height,
            rotation,
            overlay,
        )?
        else {
            return Ok(None);
        };
        self.upload_prepared_patch(context, target, &patch)?;
        Ok(Some(patch.upright))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_MODE_ROTATION_IDENTITY;

    fn make_shape(
        kind: u32,
        width: u32,
        height: u32,
        pitch: u32,
        data: Vec<u8>,
    ) -> PointerShapeData {
        PointerShapeData::from_dxgi(
            DXGI_OUTDUPL_POINTER_SHAPE_INFO {
                Type: kind,
                Width: width,
                Height: height,
                Pitch: pitch,
                ..Default::default()
            },
            data,
        )
        .unwrap()
    }

    #[test]
    fn color_masked_and_monochrome_xor_blend_identically_to_dxgi_spec() {
        // Color 50% alpha: src=[200, 100, 50, 128] over bg=[20, 40, 60, 255]
        let color = make_shape(2, 1, 1, 4, vec![200, 100, 50, 128]);
        let mut patch = vec![20, 40, 60, 255];
        let r = composite_patch_in_place(
            &mut patch,
            4,
            10,
            10,
            DXGI_MODE_ROTATION_IDENTITY,
            CursorOverlay {
                position: CursorState {
                    x: 3,
                    y: 4,
                    visible: true,
                },
                shape: &color,
            },
        )
        .unwrap();
        assert_eq!(
            r,
            RectHint {
                x: 3,
                y: 4,
                width: 1,
                height: 1
            }
        );
        assert_eq!(
            patch,
            [
                ((200u32 * 128 + 20 * 127 + 127) / 255) as u8,
                ((100u32 * 128 + 40 * 127 + 127) / 255) as u8,
                ((50u32 * 128 + 60 * 127 + 127) / 255) as u8,
                255
            ]
        );

        // Masked color: pixel 0 replaces (a=0), pixel 1 XORs (a=255)
        let masked = make_shape(4, 2, 1, 8, vec![10, 20, 30, 0, 0x0f, 0xf0, 0xaa, 255]);
        let mut patch2 = vec![0x55, 0x55, 0x55, 255, 0x55, 0x55, 0x55, 255];
        composite_patch_in_place(
            &mut patch2,
            8,
            8,
            8,
            DXGI_MODE_ROTATION_IDENTITY,
            CursorOverlay {
                position: CursorState {
                    x: 0,
                    y: 0,
                    visible: true,
                },
                shape: &masked,
            },
        )
        .unwrap();
        assert_eq!(
            patch2,
            [10, 20, 30, 255, 0x55 ^ 0x0f, 0x55 ^ 0xf0, 0x55 ^ 0xaa, 255]
        );

        // Monochrome AND + XOR: 4 pixels = (0,0)->black, (0,1)->white, (1,0)->keep, (1,1)->invert
        // AND bits: 0011_0000 = 0x30; XOR bits: 0101_0000 = 0x50
        let mono = make_shape(1, 4, 2, 1, vec![0x30, 0x50]);
        let mut patch3 = [0x25u8; 16];
        composite_patch_in_place(
            &mut patch3,
            16,
            4,
            4,
            DXGI_MODE_ROTATION_IDENTITY,
            CursorOverlay {
                position: CursorState {
                    x: 0,
                    y: 0,
                    visible: true,
                },
                shape: &mono,
            },
        )
        .unwrap();
        assert_eq!(
            [patch3[0], patch3[4], patch3[8], patch3[12]],
            [0x00, 0xff, 0x25, 0x25 ^ 0xff]
        );
    }

    #[test]
    fn rotated_cursor_maps_inversely_and_restores_upright_under_forward_rotation() {
        let shape = make_shape(
            2,
            2,
            1,
            8,
            vec![10, 20, 30, 255, 40, 50, 60, 255], // two distinct opaque pixels
        );
        let native_w = 6u32;
        let native_h = 4u32;
        for rotation in [
            DXGI_MODE_ROTATION_IDENTITY,
            DXGI_MODE_ROTATION_ROTATE90,
            DXGI_MODE_ROTATION_ROTATE180,
            DXGI_MODE_ROTATION_ROTATE270,
        ] {
            let overlay = CursorOverlay {
                position: CursorState {
                    x: 1,
                    y: 2,
                    visible: true,
                },
                shape: &shape,
            };
            let (upright, nbox) = cursor_bounds(native_w, native_h, rotation, overlay).unwrap();
            assert_eq!(
                upright,
                RectHint {
                    x: 1,
                    y: 2,
                    width: 2,
                    height: 1
                }
            );
            let box_w = (nbox.right - nbox.left) as usize;
            let box_h = (nbox.bottom - nbox.top) as usize;
            let mut patch = vec![0u8; box_w * box_h * 4];
            composite_patch_in_place(&mut patch, box_w * 4, native_w, native_h, rotation, overlay)
                .unwrap();

            // Place patch back into a full native texture and apply forward rotation;
            // verify the cursor lands at upright (1,2) and (2,2) in exact pixel order!
            let mut native = vec![0u8; (native_w * native_h * 4) as usize];
            for py in 0..box_h {
                for px in 0..box_w {
                    let nx = nbox.left as usize + px;
                    let ny = nbox.top as usize + py;
                    let dst = (ny * native_w as usize + nx) * 4;
                    let src = (py * box_w + px) * 4;
                    native[dst..dst + 4].copy_from_slice(&patch[src..src + 4]);
                }
            }
            let (up_w, up_h) = upright_dimensions(native_w, native_h, rotation);
            let mut upright_img = vec![0u8; (up_w * up_h * 4) as usize];
            for ny in 0..native_h {
                for nx in 0..native_w {
                    let (dx, dy) = match rotation {
                        DXGI_MODE_ROTATION_ROTATE90 => (native_h - 1 - ny, nx),
                        DXGI_MODE_ROTATION_ROTATE180 => (native_w - 1 - nx, native_h - 1 - ny),
                        DXGI_MODE_ROTATION_ROTATE270 => (ny, native_w - 1 - nx),
                        _ => (nx, ny),
                    };
                    let src = (ny * native_w + nx) as usize * 4;
                    let dst = (dy * up_w + dx) as usize * 4;
                    upright_img[dst..dst + 4].copy_from_slice(&native[src..src + 4]);
                }
            }
            let p0 = (2 * up_w + 1) as usize * 4;
            let p1 = (2 * up_w + 2) as usize * 4;
            assert_eq!(&upright_img[p0..p0 + 3], &[10, 20, 30], "rot={rotation:?}");
            assert_eq!(&upright_img[p1..p1 + 3], &[40, 50, 60], "rot={rotation:?}");
        }
    }

    #[test]
    fn invisible_or_offscreen_cursor_returns_none() {
        let shape = make_shape(2, 4, 4, 16, vec![255; 64]);
        for pos in [
            CursorState {
                x: 0,
                y: 0,
                visible: false,
            },
            CursorState {
                x: -4,
                y: 0,
                visible: true,
            },
            CursorState {
                x: 100,
                y: 0,
                visible: true,
            },
            CursorState {
                x: 0,
                y: 100,
                visible: true,
            },
        ] {
            assert!(cursor_bounds(
                100,
                100,
                DXGI_MODE_ROTATION_IDENTITY,
                CursorOverlay {
                    position: pos,
                    shape: &shape,
                }
            )
            .is_none());
        }
    }

    #[test]
    fn a_cursor_patch_without_memory_is_reported_as_missing_textures() {
        use windows::Win32::{
            Foundation::E_OUTOFMEMORY, Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED,
        };
        let failed = |code: windows::core::HRESULT| new_staging(|_| Err(code.into())).unwrap_err();
        assert!(matches!(
            failed(E_OUTOFMEMORY),
            CaptureError::TexturesUnavailable(_)
        ));
        assert!(matches!(
            failed(DXGI_ERROR_DEVICE_REMOVED),
            CaptureError::AccessLost
        ));
    }

    #[test]
    fn split_prepare_and_upload_leaves_clean_source_untouched_and_composites_target() {
        use crate::gpu::{
            device::{test_frame, warp_device_for_tests},
            GpuCapturedFrame,
        };

        let Some(gpu) = warp_device_for_tests(false) else {
            eprintln!("WARP unavailable; skipping");
            return;
        };
        let (w, h) = (16u32, 16u32);
        let bg = [20u8, 40, 60, 255].repeat((w * h) as usize);
        let clean_frame = test_frame(&gpu, w, h, DXGI_MODE_ROTATION_IDENTITY, 1, &bg);
        let target_tex = gpu.create_owned_bgra_texture(w, h).unwrap();

        let color_cursor = make_shape(2, 4, 4, 16, [200u8, 100, 50, 255].repeat(16));
        let mut compositor = GpuCursorCompositor::new();
        let patch = compositor
            .prepare_patch_from_source(
                gpu.device(),
                gpu.context(),
                Some(&gpu),
                &clean_frame.bgra_texture,
                w,
                h,
                DXGI_MODE_ROTATION_IDENTITY,
                CursorOverlay {
                    position: CursorState {
                        x: 6,
                        y: 5,
                        visible: true,
                    },
                    shape: &color_cursor,
                },
            )
            .unwrap()
            .expect("visible cursor patch");
        assert_eq!(
            patch.upright,
            RectHint {
                x: 6,
                y: 5,
                width: 4,
                height: 4,
            }
        );

        {
            let _ctx = gpu.lock_context();
            // SAFETY: Identical 16x16 BGRA textures on the same device.
            unsafe {
                gpu.context()
                    .CopyResource(&target_tex, &clean_frame.bgra_texture);
            }
            compositor
                .upload_prepared_patch(gpu.context(), &target_tex, &patch)
                .unwrap();
        }

        // Source clean_bgra must remain completely unmodified.
        let clean_raw = gpu.readback_bgra(&clean_frame).unwrap();
        assert_eq!(clean_raw.bgra, bg);

        // Target lease texture must have background outside cursor and cursor inside (6..10, 5..9).
        let target_frame = GpuCapturedFrame::from_texture(
            0,
            2,
            1,
            DXGI_MODE_ROTATION_IDENTITY,
            gpu.adapter_luid(),
            target_tex,
        );
        let target_raw = gpu.readback_bgra(&target_frame).unwrap();
        for y in 0..h {
            for x in 0..w {
                let off = (y * w + x) as usize * 4;
                let expected = if (6..10).contains(&x) && (5..9).contains(&y) {
                    [200, 100, 50, 255]
                } else {
                    [20, 40, 60, 255]
                };
                assert_eq!(&target_raw.bgra[off..off + 4], &expected, "pixel ({x},{y})");
            }
        }
    }
}
