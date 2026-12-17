use super::{required, CaptureError, Mapping, RectHint, Surface};
use crate::codec::image_len;
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::{
    Foundation::RECT,
    Graphics::{
        Direct3D11::*,
        Dxgi::{Common::DXGI_FORMAT_B8G8R8A8_UNORM, *},
    },
};

const MAX_METADATA: u32 = 4 * 1024 * 1024;

pub(super) struct Desktop {
    desc: D3D11_TEXTURE2D_DESC,
    staging: ID3D11Texture2D,
    metadata: Metadata,
    last_full: Instant,
    surface: Surface,
    pub(super) pixels: Vec<u8>,
}

fn texture(
    device: &ID3D11Device,
    desc: &D3D11_TEXTURE2D_DESC,
) -> Result<ID3D11Texture2D, CaptureError> {
    let mut staging = None;
    // SAFETY: desc is a readback descriptor for the acquired desktop texture on this device.
    unsafe { device.CreateTexture2D(desc, None, Some(&mut staging))? };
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

    fn prepare(&mut self, bytes: u32) {
        self.moves.resize(
            (bytes as usize).div_ceil(size_of::<DXGI_OUTDUPL_MOVE_RECT>()),
            Default::default(),
        );
        self.dirty.resize(
            (bytes as usize).div_ceil(size_of::<RECT>()),
            Default::default(),
        );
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
        self.prepare(bytes);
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

impl Desktop {
    pub(super) fn dimensions(&self) -> (u32, u32) {
        self.surface.dimensions()
    }

    pub(super) fn update(
        cache: &mut Option<Self>,
        session: &super::SessionGraphics,
        resource: Option<IDXGIResource>,
        info: &DXGI_OUTDUPL_FRAME_INFO,
    ) -> Result<Vec<RectHint>, CaptureError> {
        let source: ID3D11Texture2D = required(resource)?.cast()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: Source is the acquired desktop texture and desc is a valid out parameter.
        unsafe { source.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(CaptureError::UnsupportedFormat(format!(
                "{:?}",
                desc.Format
            )));
        }
        desc.Usage = D3D11_USAGE_STAGING;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.BindFlags = 0;
        desc.MiscFlags = 0;
        let new_surface = cache.as_ref().is_none_or(|old| old.desc != desc);
        if new_surface {
            let surface = Surface {
                width: desc.Width,
                height: desc.Height,
                rotation: session.rotation,
            };
            let len = image_len(desc.Width, desc.Height)?;
            *cache = Some(Self {
                desc,
                staging: texture(&session.device, &desc)?,
                metadata: Metadata::default(),
                last_full: Instant::now(),
                surface,
                pixels: vec![0; len],
            });
        }
        let desktop = required(cache.as_mut())?;
        let full = new_surface
            || (info.AccumulatedFrames > 1
                && desktop.last_full.elapsed() >= Duration::from_secs(1));
        let partial = !full
            && desktop.metadata.read(
                &session.duplication,
                desktop.surface,
                info.TotalMetadataBufferSize,
            )?;
        desktop.copy(&session.context, &source, partial)
    }

    fn copy(
        &mut self,
        context: &ID3D11DeviceContext,
        source: &ID3D11Texture2D,
        partial: bool,
    ) -> Result<Vec<RectHint>, CaptureError> {
        // Map and Unmap complete before the next acquire, so one texture suffices.
        let staging = &self.staging;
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
            self.last_full = Instant::now();
            self.metadata.moves.clear();
            self.metadata.dirty.clear();
            self.metadata.dirty.push(RECT {
                left: 0,
                top: 0,
                right: self.surface.width as i32,
                bottom: self.surface.height as i32,
            });
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: The chosen staging buffer supports CPU reads and is currently unmapped.
        unsafe { context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))? };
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
        // Reserve room for both cursor bounds in the outgoing frame.
        let mut hints =
            Vec::with_capacity(self.metadata.moves.len() + self.metadata.dirty.len() + 2);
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
        metadata.prepare(4096);
        let original = (metadata.moves.as_ptr(), metadata.dirty.as_ptr());
        metadata.moves.clear();
        metadata.dirty.truncate(1);
        for bytes in [128, 4096] {
            metadata.prepare(bytes);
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
}
