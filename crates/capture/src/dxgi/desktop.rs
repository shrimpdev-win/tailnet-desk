use super::{required, CaptureError, Mapping, RectHint, Surface};
use crate::{codec::image_len, gpu::GpuDevice, memory};
use windows::core::Interface;
use windows::Win32::{
    Foundation::RECT,
    Graphics::{
        Direct3D11::*,
        Dxgi::{
            Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION},
            *,
        },
    },
};

const MAX_METADATA: u32 = 4 * 1024 * 1024;

pub(super) struct Desktop {
    desc: D3D11_TEXTURE2D_DESC,
    staging: ID3D11Texture2D,
    metadata: Metadata,
    surface: Surface,
    pub(super) pixels: Vec<u8>,
}

fn readback_desc(source: &ID3D11Texture2D) -> D3D11_TEXTURE2D_DESC {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: Source is a live texture and desc is a valid out parameter.
    unsafe { source.GetDesc(&mut desc) };
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    desc.BindFlags = 0;
    desc.MiscFlags = 0;
    desc
}

fn texture(
    device: &ID3D11Device,
    desc: &D3D11_TEXTURE2D_DESC,
) -> Result<ID3D11Texture2D, CaptureError> {
    let mut staging = None;
    // SAFETY: desc is a readback descriptor for the acquired desktop texture on this device.
    unsafe { device.CreateTexture2D(desc, None, Some(&mut staging)) }
        .map_err(|error| super::texture_error(error.into()))?;
    required(staging)
}

#[derive(Default)]
struct Metadata {
    moves: Vec<DXGI_OUTDUPL_MOVE_RECT>,
    dirty: Vec<RECT>,
}

impl Metadata {
    fn regions(&self) -> impl Iterator<Item = RECT> + '_ {
        // Read move destinations from the completed GPU image before the dirty regions.
        self.moves
            .iter()
            .map(|m| m.DestinationRect)
            .chain(self.dirty.iter().copied())
    }

    fn prepare(&mut self, bytes: u32) -> Result<(), CaptureError> {
        fn fit<T: Clone + Default>(buf: &mut Vec<T>, bytes: u32) -> Result<(), CaptureError> {
            let len = (bytes as usize).div_ceil(size_of::<T>());
            let additional = len.saturating_sub(buf.len());
            memory::try_reserve(buf, additional)?;
            buf.resize(len, T::default());
            Ok(())
        }
        fit(&mut self.moves, bytes)?;
        fit(&mut self.dirty, bytes)
    }

    fn valid(&self, surface: Surface) -> bool {
        !(self.moves.is_empty() && self.dirty.is_empty())
            && self.regions().all(|rect| surface.hint(rect).is_some())
    }

    fn read(
        &mut self,
        duplication: &IDXGIOutputDuplication,
        surface: Surface,
        bytes: u32,
    ) -> Result<bool, CaptureError> {
        if bytes == 0 || bytes > MAX_METADATA {
            return Ok(false);
        }
        self.prepare(bytes)?;
        let (mut move_size, mut dirty_size) = (0, 0);
        // SAFETY: The frame remains acquired and each aligned vector covers the entire metadata budget.
        let status = unsafe {
            duplication
                .GetFrameMoveRects(bytes, self.moves.as_mut_ptr(), &mut move_size)
                .and_then(|()| {
                    duplication.GetFrameDirtyRects(bytes, self.dirty.as_mut_ptr(), &mut dirty_size)
                })
        };
        if let Err(e) = status {
            if matches!(
                e.code(),
                DXGI_ERROR_ACCESS_LOST
                    | DXGI_ERROR_ACCESS_DENIED
                    | windows::Win32::Foundation::E_ACCESSDENIED
                    | DXGI_ERROR_MODE_CHANGE_IN_PROGRESS
            ) {
                return Err(e.into());
            }
            return Ok(false);
        }
        if move_size.checked_add(dirty_size) != Some(bytes)
            || !(move_size as usize).is_multiple_of(size_of::<DXGI_OUTDUPL_MOVE_RECT>())
            || !(dirty_size as usize).is_multiple_of(size_of::<RECT>())
        {
            return Ok(false);
        }
        self.moves
            .truncate(move_size as usize / size_of::<DXGI_OUTDUPL_MOVE_RECT>());
        self.dirty.truncate(dirty_size as usize / size_of::<RECT>());
        Ok(self.valid(surface))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum FrameAction {
    Update,
    Reuse,
    Skip,
}

pub(super) fn frame_action(
    info: &DXGI_OUTDUPL_FRAME_INFO,
    cached: bool,
    emit_pointer: bool,
) -> FrameAction {
    // A pointer-only acquisition has no valid desktop to establish a baseline.
    if info.LastPresentTime != 0 {
        FrameAction::Update
    } else if cached && emit_pointer {
        FrameAction::Reuse
    } else {
        FrameAction::Skip
    }
}

pub(super) fn needs_full_copy(new_surface: bool, accumulated_frames: u32) -> bool {
    // When DXGI accumulates multiple desktop presents into one acquisition,
    // dirty/move metadata can omit intermediate updates (including software-cursor
    // transitions); copy the full desktop surface immediately.
    new_surface || accumulated_frames > 1
}

impl Desktop {
    pub(super) fn dimensions(&self) -> (u32, u32) {
        self.surface.dimensions()
    }

    fn new(
        device: &ID3D11Device,
        desc: D3D11_TEXTURE2D_DESC,
        rotation: DXGI_MODE_ROTATION,
    ) -> Result<Self, CaptureError> {
        Ok(Self {
            desc,
            staging: texture(device, &desc)?,
            metadata: Metadata::default(),
            surface: Surface {
                width: desc.Width,
                height: desc.Height,
                rotation,
            },
            pixels: crate::take_bgra_buf(image_len(desc.Width, desc.Height)?)?,
        })
    }

    /// Takes over the last desktop image of GPU capture.
    pub(super) fn from_texture(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        gpu: Option<&GpuDevice>,
        rotation: DXGI_MODE_ROTATION,
        source: &ID3D11Texture2D,
    ) -> Result<Self, CaptureError> {
        let mut desktop = Self::new(device, readback_desc(source), rotation)?;
        desktop.copy(context, gpu, source, false)?;
        Ok(desktop)
    }

    /// The whole desktop in native orientation. Partial updates accumulate here.
    pub(super) fn image(&self) -> &ID3D11Texture2D {
        &self.staging
    }

    pub(super) fn update(
        cache: &mut Option<Self>,
        session: &super::SessionGraphics,
        resource: Option<IDXGIResource>,
        info: &DXGI_OUTDUPL_FRAME_INFO,
    ) -> Result<Vec<RectHint>, CaptureError> {
        let source: ID3D11Texture2D = required(resource)?.cast()?;
        let desc = readback_desc(&source);
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(CaptureError::UnsupportedFormat(format!(
                "{:?}",
                desc.Format
            )));
        }
        let new_surface = cache.as_ref().is_none_or(|old| old.desc != desc);
        if new_surface {
            *cache = Some(Self::new(&session.device, desc, session.rotation)?);
        }
        let desktop = required(cache.as_mut())?;
        let full = needs_full_copy(new_surface, info.AccumulatedFrames);
        let partial = !full
            && desktop.metadata.read(
                &session.duplication,
                desktop.surface,
                info.TotalMetadataBufferSize,
            )?;
        desktop.copy(
            &session.context,
            session.gpu_device.as_ref(),
            &source,
            partial,
        )
    }

    fn copy(
        &mut self,
        context: &ID3D11DeviceContext,
        gpu: Option<&GpuDevice>,
        source: &ID3D11Texture2D,
        partial: bool,
    ) -> Result<Vec<RectHint>, CaptureError> {
        // Map and Unmap complete before the next acquire, so one texture suffices.
        let staging = &self.staging;
        {
            let _ctx = gpu.map(GpuDevice::lock_context);
            if partial {
                for rect in self.metadata.regions() {
                    let area = D3D11_BOX {
                        left: rect.left as u32,
                        top: rect.top as u32,
                        front: 0,
                        right: rect.right as u32,
                        bottom: rect.bottom as u32,
                        back: 1,
                    };
                    // SAFETY: Each source box was checked by Surface::hint. The distinct destination has identical extents.
                    unsafe {
                        context.CopySubresourceRegion(
                            staging,
                            0,
                            area.left,
                            area.top,
                            0,
                            source,
                            0,
                            Some(&area),
                        )
                    };
                }
            } else {
                // SAFETY: Resources are distinct and have matching dimensions and formats.
                unsafe { context.CopyResource(staging, source) };
            }
        }
        if !partial {
            self.metadata.moves.clear();
            self.metadata.dirty.clear();
            memory::try_reserve(&mut self.metadata.dirty, 1)?;
            self.metadata.dirty.push(RECT {
                left: 0,
                top: 0,
                right: self.surface.width as i32,
                bottom: self.surface.height as i32,
            });
        }
        // Reserve both cursor bounds as well, before taking the mapping.
        let mut hints = Vec::new();
        memory::try_reserve(
            &mut hints,
            self.metadata.moves.len() + self.metadata.dirty.len() + 2,
        )?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: The staging buffer is private to the capture thread, supports CPU reads,
        // and is currently unmapped; `SetMultithreadProtected(TRUE)` guards D3D11 Map/Unmap
        // without holding `context_lock` across the GPU wait or CPU row copy loop.
        unsafe { context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
            .map_err(super::cpu_error)?;
        let _mapping = Mapping(context, staging);
        let pitch = mapped.RowPitch as usize;
        let row_len = image_len(self.surface.width, 1)?;
        if mapped.pData.is_null()
            || pitch < row_len
            || pitch
                .checked_mul(self.surface.height as usize)
                .is_none_or(|len| len > isize::MAX as usize)
        {
            return Err(CaptureError::Backend("invalid mapped resource".into()));
        }
        for rect in self.metadata.regions() {
            let hint = self
                .surface
                .hint(rect)
                .ok_or_else(|| CaptureError::Backend("invalid copy rectangle".into()))?;
            let bytes = (rect.right - rect.left) as usize * 4;
            for y in rect.top as u32..rect.bottom as u32 {
                let start = y as usize * pitch + rect.left as usize * 4;
                // SAFETY: Only copied portions are initialized. Read neither padding nor untouched pixels.
                let row = unsafe {
                    std::slice::from_raw_parts(mapped.pData.cast::<u8>().add(start), bytes)
                };
                self.surface
                    .copy_row(rect.left as u32, y, row, &mut self.pixels);
            }
            hints.push(hint);
        }
        Ok(hints)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_MODE_ROTATION_IDENTITY;

    #[test]
    fn metadata_buffers_survive_smaller_frames_and_regrowth() {
        let mut metadata = Metadata::default();
        metadata.prepare(4096).unwrap();
        let original = (metadata.moves.as_ptr(), metadata.dirty.as_ptr());
        metadata.moves.clear();
        metadata.dirty.truncate(1);
        for bytes in [128, 4096] {
            metadata.prepare(bytes).unwrap();
            assert_eq!(original, (metadata.moves.as_ptr(), metadata.dirty.as_ptr()));
            assert!(size_of_val(metadata.moves.as_slice()) >= bytes as usize);
            assert!(size_of_val(metadata.dirty.as_slice()) >= bytes as usize);
        }
    }

    #[test]
    fn pointer_only_frames_never_establish_a_baseline() {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        assert_eq!(frame_action(&info, true, false), FrameAction::Skip);
        assert_eq!(frame_action(&info, true, true), FrameAction::Reuse);
        for enabled in [false, true] {
            info.LastPresentTime = 0;
            assert_eq!(frame_action(&info, false, enabled), FrameAction::Skip);
            info.LastPresentTime = 1;
            assert_eq!(frame_action(&info, false, enabled), FrameAction::Update);
            assert_eq!(frame_action(&info, true, enabled), FrameAction::Update);
        }
    }

    #[test]
    fn move_destinations_precede_dirty_updates_and_invalid_metadata_forces_full_copy() {
        let surface = Surface {
            width: 3,
            height: 2,
            rotation: DXGI_MODE_ROTATION_IDENTITY,
        };
        let moved = RECT {
            left: 1,
            top: 0,
            right: 3,
            bottom: 1,
        };
        let dirty = RECT {
            left: 0,
            top: 0,
            right: 1,
            bottom: 1,
        };
        let moves = vec![DXGI_OUTDUPL_MOVE_RECT {
            DestinationRect: moved,
            ..Default::default()
        }];
        let mut metadata = Metadata {
            moves,
            dirty: vec![dirty],
        };
        assert!(metadata.valid(surface));
        let rects: Vec<_> = metadata.regions().collect();
        assert_eq!(rects, [moved, dirty]);
        let mut desktop = [1, 2, 3, 4, 5, 6].map(|n| [n; 4]).concat();
        for r in rects {
            let updated = [9, 1, 2].map(|n| [n; 4]).concat();
            surface.copy_row(
                r.left as u32,
                0,
                &updated[r.left as usize * 4..r.right as usize * 4],
                &mut desktop,
            );
        }
        assert_eq!(desktop, [9, 1, 2, 4, 5, 6].map(|n| [n; 4]).concat());
        metadata.dirty[0].right = 4;
        assert!(!metadata.valid(surface));
        assert!(!Metadata::default().valid(surface));
    }

    #[test]
    fn accumulated_frames_force_full_copy_immediately() {
        assert!(needs_full_copy(true, 0));
        assert!(needs_full_copy(true, 1));
        assert!(!needs_full_copy(false, 0));
        assert!(!needs_full_copy(false, 1));
        assert!(needs_full_copy(false, 2));
        assert!(needs_full_copy(false, u32::MAX));
    }
}
