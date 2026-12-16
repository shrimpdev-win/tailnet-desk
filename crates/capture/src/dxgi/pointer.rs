use super::{CaptureError, CursorState, RectHint};
use windows::Win32::Graphics::Dxgi::*;

#[derive(Default)]
pub(super) struct Pointer {
    pub(super) position: Option<CursorState>,
    shape: Option<Shape>,
    previous: Option<RectHint>,
    last_capture_cursor: bool,
}

struct Shape {
    kind: DXGI_OUTDUPL_POINTER_SHAPE_TYPE,
    width: u32,
    height: u32,
    pitch: usize,
    data: Vec<u8>,
}

impl Shape {
    fn parse(info: DXGI_OUTDUPL_POINTER_SHAPE_INFO, data: Vec<u8>) -> Option<Self> {
        let kind = DXGI_OUTDUPL_POINTER_SHAPE_TYPE(info.Type as i32);
        let (height, min_pitch) = match kind {
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME if info.Height.is_multiple_of(2) => {
                (info.Height / 2, info.Width.div_ceil(8))
            }
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR
            | DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR => {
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

    fn fetch(duplication: &IDXGIOutputDuplication, bytes: u32) -> Result<Self, CaptureError> {
        if bytes > 16 * 1024 * 1024 {
            return Err(CaptureError::Backend("oversized DXGI cursor shape".into()));
        }
        let mut data = vec![0u8; bytes as usize];
        let mut used = 0;
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        // SAFETY: The caller holds the acquired frame. The buffer and both outputs are valid through this call.
        unsafe {
            duplication.GetFramePointerShape(
                bytes,
                data.as_mut_ptr().cast(),
                &mut used,
                &mut info,
            )?
        };
        data.truncate(used as usize);
        Self::parse(info, data)
            .ok_or_else(|| CaptureError::Backend("invalid DXGI cursor shape".into()))
    }

    fn blend(&self, x: usize, y: usize, bgr: &mut [u8]) {
        let line = y * self.pitch;
        if self.kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME {
            let mask = 0x80 >> (x % 8);
            let index = line + x / 8;
            let and = if self.data[index] & mask != 0 { 255 } else { 0 };
            let xor = if self.data[index + self.height as usize * self.pitch] & mask != 0 {
                255
            } else {
                0
            };
            for channel in bgr {
                *channel = (*channel & and) ^ xor;
            }
        } else {
            let offset = line + x * 4;
            let pixel = &self.data[offset..offset + 4];
            let alpha = u32::from(pixel[3]);
            for (channel, &src) in bgr.iter_mut().zip(pixel) {
                if self.kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR {
                    *channel = if alpha == 255 { *channel ^ src } else { src };
                } else {
                    *channel = ((u32::from(src) * alpha
                        + u32::from(*channel) * (255 - alpha)
                        + 127)
                        / 255) as u8;
                }
            }
        }
    }

    fn composite(
        &self,
        cursor: CursorState,
        width: u32,
        height: u32,
        pixels: &mut [u8],
    ) -> Option<RectHint> {
        // PointerPosition is the output-relative top-left of the bitmap, not its hotspot.
        let left = i64::from(cursor.x);
        let top = i64::from(cursor.y);
        let right = (left + i64::from(self.width)).min(i64::from(width));
        let bottom = (top + i64::from(self.height)).min(i64::from(height));
        let x0 = left.max(0);
        let y0 = top.max(0);
        if !cursor.visible || right <= x0 || bottom <= y0 {
            return None;
        }
        for y in y0..bottom {
            for x in x0..right {
                let offset = (y as usize * width as usize + x as usize) * 4;
                self.blend(
                    (x - left) as usize,
                    (y - top) as usize,
                    &mut pixels[offset..offset + 3],
                );
            }
        }
        Some(RectHint {
            x: x0 as u32,
            y: y0 as u32,
            width: (right - x0) as u32,
            height: (bottom - y0) as u32,
        })
    }
}

impl Pointer {
    pub(super) fn update(
        &mut self,
        duplication: &IDXGIOutputDuplication,
        info: &DXGI_OUTDUPL_FRAME_INFO,
    ) -> Result<(), CaptureError> {
        if info.LastMouseUpdateTime != 0 {
            let pointer = info.PointerPosition;
            self.position = Some(CursorState {
                x: pointer.Position.x,
                y: pointer.Position.y,
                visible: pointer.Visible.as_bool(),
            });
        }
        if info.PointerShapeBufferSize != 0 {
            self.shape = None;
            self.shape = Some(Shape::fetch(duplication, info.PointerShapeBufferSize)?);
        }
        Ok(())
    }

    pub(super) fn needs_refresh(&self, capture_cursor: bool) -> bool {
        if capture_cursor {
            !self.last_capture_cursor
                && self.shape.is_some()
                && self.position.is_some_and(|p| p.visible)
        } else {
            self.previous.is_some()
        }
    }

    pub(super) fn apply(
        &mut self,
        capture_cursor: bool,
        width: u32,
        height: u32,
        pixels: &mut [u8],
        dirty: &mut Vec<RectHint>,
    ) -> Option<CursorState> {
        let current = if capture_cursor {
            self.draw(width, height, pixels)
        } else {
            None
        };
        // The clean desktop replaces the last overlay exactly once when disabling capture.
        if let Some(old) = self
            .previous
            .filter(|r| r.x + r.width <= width && r.y + r.height <= height)
        {
            dirty.push(old);
        }
        if current != self.previous {
            dirty.extend(current);
        }
        self.previous = current;
        self.last_capture_cursor = capture_cursor;
        self.position.filter(|_| capture_cursor)
    }

    fn draw(&self, width: u32, height: u32, pixels: &mut [u8]) -> Option<RectHint> {
        // Always draw onto a fresh copy of the clean desktop, never into the cached image.
        self.shape
            .as_ref()
            .zip(self.position)
            .and_then(|(shape, position)| shape.composite(position, width, height, pixels))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(kind: u32, width: u32, height: u32, pitch: u32, data: Vec<u8>) -> Shape {
        Shape::parse(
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

    fn position(x: i32) -> CursorState {
        CursorState {
            x,
            y: 0,
            visible: true,
        }
    }

    #[test]
    fn monochrome_masks_use_both_planes_and_ignore_padding() {
        let shape = shape(1, 4, 2, 2, vec![0x30, 0xff, 0x50, 0xff]);
        let mut output = [0x25; 16];
        let area = shape.composite(position(0), 4, 1, &mut output).unwrap();
        assert_eq!(area.height, 1);
        assert_eq!(
            [output[0], output[4], output[8], output[12]],
            [0, 255, 0x25, 0xda]
        );
    }

    #[test]
    fn masked_color_replaces_or_xors_and_clips_at_output_edges() {
        let shape = shape(4, 2, 1, 8, vec![1, 2, 3, 0, 1, 2, 3, 255]);
        let mut output = [7; 8];
        shape.composite(position(0), 2, 1, &mut output).unwrap();
        assert_eq!(output, [1, 2, 3, 7, 6, 5, 4, 7]);
        let mut clipped = [7; 4];
        assert_eq!(
            shape
                .composite(position(-1), 1, 1, &mut clipped)
                .unwrap()
                .width,
            1
        );
        assert_eq!(clipped, [6, 5, 4, 7]);
        assert!(shape
            .composite(position(i32::MAX), 1, 1, &mut clipped)
            .is_none());
    }

    #[test]
    fn color_pointer_moves_then_hides_without_ghosts_or_double_drawing() {
        let mut cursor = Pointer {
            position: Some(position(0)),
            shape: Some(shape(2, 1, 1, 4, vec![255, 128, 0, 128])),
            ..Default::default()
        };
        let desktop = [0; 8];
        let mut output = desktop;
        let mut dirty = Vec::new();
        cursor.apply(true, 2, 1, &mut output, &mut dirty);
        assert_eq!(output, [128, 64, 0, 0, 0, 0, 0, 0]);
        assert_eq!(dirty.len(), 1);
        output = desktop;
        dirty.clear();
        cursor.position = Some(position(1));
        cursor.apply(true, 2, 1, &mut output, &mut dirty);
        assert_eq!(output, [0, 0, 0, 0, 128, 64, 0, 0]);
        assert_eq!((dirty[0].x, dirty[1].x), (0, 1));
        output = desktop;
        dirty.clear();
        cursor.position.as_mut().unwrap().visible = false;
        cursor.apply(true, 2, 1, &mut output, &mut dirty);
        assert_eq!(output, desktop);
        assert_eq!(dirty.len(), 1);
        assert_eq!(dirty[0].x, 1);
    }

    #[test]
    fn cached_snapshot_uses_clean_pixels_and_current_cursor_policy() {
        let mut pointer = Pointer {
            position: Some(position(1)),
            shape: Some(shape(2, 1, 1, 4, vec![1, 2, 3, 255])),
            ..Default::default()
        };
        let pixels = [7; 8];
        for (sequence, enabled) in [(2, true), (3, false), (4, true)] {
            let mut frame = super::super::CachedDesktop {
                size: (2, 1),
                pixels: &pixels,
                pointer: &mut pointer,
            }
            .snapshot(9, sequence, enabled)
            .unwrap();
            assert_eq!(
                (frame.monitor_id, frame.sequence, frame.stride),
                (9, sequence, 8)
            );
            assert_eq!(frame.cursor, enabled.then_some(position(1)));
            assert_eq!(
                frame.bgra,
                if enabled {
                    [7, 7, 7, 7, 1, 2, 3, 7]
                } else {
                    pixels
                }
            );
            assert_eq!(
                frame.dirty_rects,
                [RectHint {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 1
                }]
            );
            frame.bgra.fill(0);
        }
    }

    #[test]
    fn cursor_toggle_clears_once_and_restores_the_latest_position() {
        let mut source = super::super::DxgiFrameSource::new().unwrap();
        let mut pointer = Pointer {
            position: Some(position(0)),
            shape: Some(shape(2, 1, 1, 4, vec![1, 2, 3, 255])),
            ..Default::default()
        };
        let desktop = [7; 8];
        let mut output = desktop;
        let mut dirty = Vec::new();
        assert!(source.capture_cursor);
        assert_eq!(
            pointer.apply(source.capture_cursor, 2, 1, &mut output, &mut dirty),
            Some(position(0))
        );
        assert_eq!(output, [1, 2, 3, 7, 7, 7, 7, 7]);
        assert!(!pointer.needs_refresh(source.capture_cursor));

        source.set_capture_cursor(false);
        assert!(pointer.needs_refresh(source.capture_cursor));
        output = desktop;
        dirty.clear();
        assert_eq!(
            pointer.apply(source.capture_cursor, 2, 1, &mut output, &mut dirty),
            None
        );
        assert_eq!(output, desktop);
        assert_eq!(dirty.len(), 1);
        assert_eq!(dirty[0].x, 0);

        source.set_capture_cursor(false);
        pointer.position = Some(position(1));
        assert!(!pointer.needs_refresh(source.capture_cursor));
        dirty.clear();
        assert_eq!(
            pointer.apply(source.capture_cursor, 2, 1, &mut output, &mut dirty),
            None
        );
        assert_eq!(output, desktop);
        assert!(dirty.is_empty());

        source.set_capture_cursor(true);
        assert!(pointer.needs_refresh(source.capture_cursor));
        assert_eq!(
            pointer.apply(source.capture_cursor, 2, 1, &mut output, &mut dirty),
            Some(position(1))
        );
        assert_eq!(output, [7, 7, 7, 7, 1, 2, 3, 7]);
        assert_eq!(dirty.len(), 1);
        assert_eq!(dirty[0].x, 1);
        assert!(!pointer.needs_refresh(source.capture_cursor));
    }

    #[test]
    fn malformed_shape_dimensions_do_not_reach_compositor() {
        for (kind, width, height, pitch) in [
            (1, 1, 3, 1),
            (2, 2, 1, 4),
            (4, 4, 1, 16),
            (2, u32::MAX, 2, 4),
            (3, 1, 1, 4),
        ] {
            assert!(Shape::parse(
                DXGI_OUTDUPL_POINTER_SHAPE_INFO {
                    Type: kind,
                    Width: width,
                    Height: height,
                    Pitch: pitch,
                    ..Default::default()
                },
                vec![0; 4]
            )
            .is_none());
        }
    }
}
