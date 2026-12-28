use super::{CaptureError, CursorState, RawFrame, RectHint};
use crate::gpu::{CursorOverlay, PointerShapeData};
use windows::Win32::Graphics::Dxgi::*;

#[derive(Default)]
pub(super) struct Pointer {
    pub(super) position: Option<CursorState>,
    raw_hw_visible: Option<bool>,
    shape: Option<Shape>,
    shape_gen: u64,
    last_update_time: i64,
    /// When another monitor last showed the pointer.
    rival: Option<i64>,
    previous: Option<RectHint>,
    drawn_position: Option<CursorState>,
    drawn_shape_gen: u64,
    last_capture_cursor: bool,
}

struct Shape(PointerShapeData);

impl Shape {
    fn parse(info: DXGI_OUTDUPL_POINTER_SHAPE_INFO, data: Vec<u8>) -> Option<Self> {
        PointerShapeData::from_dxgi(info, data).map(Self)
    }

    fn fetch(duplication: &IDXGIOutputDuplication, bytes: u32) -> Result<Self, CaptureError> {
        if bytes > 16 * 1024 * 1024 {
            return Err(CaptureError::Backend("oversized DXGI cursor shape".into()));
        }
        let mut data = Vec::new();
        crate::memory::try_reserve(&mut data, bytes as usize)?;
        data.resize(bytes as usize, 0u8);
        let mut used = 0;
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        // SAFETY: The caller holds the acquired frame. The buffer and both outputs are valid through this call.
        unsafe {
            duplication.GetFramePointerShape(bytes, data.as_mut_ptr().cast(), &mut used, &mut info)
        }
        .map_err(super::cpu_error)?;
        data.truncate(used as usize);
        Self::parse(info, data)
            .ok_or_else(|| CaptureError::Backend("invalid DXGI cursor shape".into()))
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
        let right = (left + i64::from(self.0.width)).min(i64::from(width));
        let bottom = (top + i64::from(self.0.height)).min(i64::from(height));
        let x0 = left.max(0);
        let y0 = top.max(0);
        if !cursor.visible || right <= x0 || bottom <= y0 {
            return None;
        }
        for y in y0..bottom {
            for x in x0..right {
                let offset = (y as usize * width as usize + x as usize) * 4;
                self.0.blend_bgr(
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
    /// A white pointer of one pixel that is on the last picture already.
    #[cfg(test)]
    pub(super) fn drawn_at(x: i32, y: i32) -> Self {
        let position = Some(CursorState {
            x,
            y,
            visible: true,
        });
        Self {
            position,
            shape: Some(tests::shape(2, 1, 1, 4, vec![255; 4])),
            drawn_position: position,
            last_capture_cursor: true,
            ..Self::default()
        }
    }

    pub(super) fn update(
        &mut self,
        duplication: &IDXGIOutputDuplication,
        info: &DXGI_OUTDUPL_FRAME_INFO,
    ) -> Result<(), CaptureError> {
        self.update_with(info, |bytes| Shape::fetch(duplication, bytes))
    }

    fn update_with(
        &mut self,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        fetch_shape: impl FnOnce(u32) -> Result<Shape, CaptureError>,
    ) -> Result<(), CaptureError> {
        // Per DXGI docs, PointerPosition is only valid when LastMouseUpdateTime != 0.
        if info.LastMouseUpdateTime != 0 {
            let pointer = info.PointerPosition;
            let visible = pointer.Visible.as_bool();
            // The pointer has moved on to another monitor since: do not draw it here.
            let superseded = self.rival.is_some_and(|at| info.LastMouseUpdateTime <= at);
            self.position = Some(CursorState {
                x: pointer.Position.x,
                y: pointer.Position.y,
                visible: visible && !superseded,
            });
            self.raw_hw_visible = Some(visible);
            self.last_update_time = info.LastMouseUpdateTime;
        }
        if info.PointerShapeBufferSize != 0 {
            // Atomic replacement: preserve the previous valid shape if DXGI shape fetch fails.
            let fetched = fetch_shape(info.PointerShapeBufferSize)?;
            self.shape = Some(fetched);
            self.shape_gen = self.shape_gen.wrapping_add(1);
        }
        Ok(())
    }

    pub(super) fn needs_refresh(&self, capture_cursor: bool) -> bool {
        if !capture_cursor {
            return self.previous.is_some();
        }
        let visible = self.position.is_some_and(|p| p.visible);
        if !self.last_capture_cursor {
            return self.shape.is_some() && visible;
        }
        // Erase previously composited cursor once DXGI/multi-monitor hides it. A cursor
        // that only GDI has seen so far stays: nothing says that it has gone.
        if self.previous.is_some() && self.position.is_some_and(|p| !p.visible) {
            return true;
        }
        // Re-composite if pointer moved, reappeared, or shape changed without emitting a frame.
        self.shape.is_some()
            && visible
            && (self.position != self.drawn_position || self.shape_gen != self.drawn_shape_gen)
    }

    #[cfg(test)]
    pub(super) fn apply(
        &mut self,
        capture_cursor: bool,
        width: u32,
        height: u32,
        pixels: &mut [u8],
        dirty: &mut Vec<RectHint>,
    ) -> Option<CursorState> {
        self.apply_with_rect(capture_cursor, width, height, pixels, dirty)
            .0
    }

    pub(super) fn apply_with_rect(
        &mut self,
        capture_cursor: bool,
        width: u32,
        height: u32,
        pixels: &mut [u8],
        dirty: &mut Vec<RectHint>,
    ) -> (Option<CursorState>, Option<RectHint>) {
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
        if capture_cursor {
            self.drawn_position = self.position;
            self.drawn_shape_gen = self.shape_gen;
        } else {
            self.drawn_position = None;
        }
        (self.position.filter(|_| capture_cursor), current)
    }

    /// Composites the live pointer onto `pixels` for an out-of-band cached snapshot
    /// without mutating delta tracking (`previous`, `drawn_position`, `last_capture_cursor`).
    pub(super) fn preview(
        &self,
        capture_cursor: bool,
        width: u32,
        height: u32,
        pixels: &mut [u8],
    ) -> (Option<CursorState>, Option<RectHint>) {
        let current = if capture_cursor {
            self.draw(width, height, pixels)
        } else {
            None
        };
        (self.position.filter(|_| capture_cursor), current)
    }

    fn draw(&self, width: u32, height: u32, pixels: &mut [u8]) -> Option<RectHint> {
        // Always draw onto a fresh copy of the clean desktop, never into the cached image.
        self.shape
            .as_ref()
            .zip(self.position)
            .and_then(|(shape, position)| shape.composite(position, width, height, pixels))
    }

    pub(super) fn gpu_overlay(&self, capture_cursor: bool) -> Option<CursorOverlay<'_>> {
        if !capture_cursor {
            return None;
        }
        let shape = &self.shape.as_ref()?.0;
        let position = self.position?;
        position
            .visible
            .then_some(CursorOverlay { position, shape })
    }

    pub(super) fn record_gpu_frame(
        &mut self,
        capture_cursor: bool,
        drawn_rect: Option<RectHint>,
    ) -> Option<CursorState> {
        self.previous = drawn_rect;
        self.last_capture_cursor = capture_cursor;
        if capture_cursor {
            self.drawn_position = self.position;
            self.drawn_shape_gen = self.shape_gen;
        } else {
            self.drawn_position = None;
        }
        self.position.filter(|_| capture_cursor)
    }

    /// Records the cursor of a GDI image sent in place of a DXGI desktop. DXGI reports
    /// a cursor that is part of the desktop itself as hidden: nothing to redraw then.
    /// Before its first report the cursor counts as drawn, so that it can be erased.
    pub(super) fn record_gdi_frame(&mut self, capture_cursor: bool, drawn_rect: Option<RectHint>) {
        let hidden = self.position.is_some_and(|p| !p.visible);
        self.record_gpu_frame(capture_cursor, drawn_rect.filter(|_| !hidden));
    }

    /// Without a new image the viewer keeps the old one. A cursor that has to be erased
    /// from that is then still due.
    pub(super) fn settle_gdi_image(
        &mut self,
        capture_cursor: bool,
        image: Result<RawFrame, CaptureError>,
    ) -> Result<RawFrame, CaptureError> {
        let frame = image?;
        self.record_gdi_frame(capture_cursor, frame.cursor_rect);
        Ok(frame)
    }

    /// Forgets the overlay drawn on a discarded (previous-epoch) desktop image.
    /// Shape and position are kept: they describe the live pointer, not pixels.
    pub(super) fn forget_overlay(&mut self) {
        self.previous = None;
        self.drawn_position = None;
        self.last_capture_cursor = false;
    }

    /// Returns `(LastMouseUpdateTime, visible)` for cross-monitor pointer ownership tracking.
    pub(super) fn last_pointer_update(&self) -> Option<(i64, bool)> {
        let pos = self.position?;
        (self.last_update_time != 0).then_some((self.last_update_time, pos.visible))
    }

    /// Marks this output's cached cursor hidden when another monitor reported a newer
    /// visible DXGI pointer update, triggering an erase refresh on the next poll.
    pub(super) fn hide_for_other_monitor(&mut self) {
        if let Some(pos) = self.position.as_mut() {
            pos.visible = false;
        } else if let Some(drawn) = self.previous {
            // DXGI never reported the cursor that GDI drew here.
            self.position = Some(CursorState {
                x: drawn.x as i32,
                y: drawn.y as i32,
                visible: false,
            });
        }
    }

    pub(super) fn set_rival(&mut self, shown_at: Option<i64>) {
        self.rival = shown_at;
    }

    /// Unmutated hardware-overlay visibility reported directly by DXGI
    /// (`LastMouseUpdateTime != 0`). Never overwritten by cross-monitor
    /// `PointerOwnerTracker` overlay hiding.
    pub(super) fn raw_hw_visible(&self) -> Option<bool> {
        self.raw_hw_visible
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn shape(kind: u32, width: u32, height: u32, pitch: u32, data: Vec<u8>) -> Shape {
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
    fn a_gdi_image_leaves_only_later_pointer_changes_to_show() {
        let area = RectHint {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let mut cursor = Pointer {
            position: Some(position(0)),
            shape: Some(shape(2, 1, 1, 4, vec![255; 4])),
            ..Default::default()
        };
        assert!(cursor.needs_refresh(true));
        cursor.record_gdi_frame(true, Some(area));
        assert!(!cursor.needs_refresh(true));
        cursor.position = Some(position(1));
        assert!(cursor.needs_refresh(true));
        cursor.record_gdi_frame(true, Some(area));
        // Control mode removes the cursor once.
        assert!(cursor.needs_refresh(false));
        cursor.record_gdi_frame(false, None);
        assert!(!cursor.needs_refresh(false));

        // A software cursor is drawn by GDI, but DXGI keeps reporting it hidden.
        cursor.position = Some(CursorState {
            visible: false,
            ..position(1)
        });
        cursor.record_gdi_frame(true, Some(area));
        assert!(!cursor.needs_refresh(true));
    }

    #[test]
    fn a_cursor_that_only_gdi_has_drawn_is_erased_once_when_it_leaves() {
        let area = RectHint {
            x: 3,
            y: 4,
            width: 1,
            height: 1,
        };
        let hidden = CursorState {
            visible: false,
            ..position(0)
        };
        // DXGI reports that it left, or another monitor shows it, or control mode starts.
        for (reported, elsewhere) in [(true, false), (false, true), (false, false)] {
            let capture_cursor = reported || elsewhere;
            let mut pointer = Pointer::default();
            pointer.record_gdi_frame(true, Some(area));
            assert!(!pointer.needs_refresh(true), "it is still there");
            if reported {
                pointer.position = Some(hidden);
            }
            if elsewhere {
                pointer.hide_for_other_monitor();
            }
            assert!(pointer.needs_refresh(capture_cursor));
            pointer.record_gdi_frame(capture_cursor, None);
            assert!(!pointer.needs_refresh(capture_cursor));
        }

        // A cursor that was not drawn here leaves nothing to erase.
        let mut other = Pointer::default();
        other.record_gdi_frame(true, None);
        other.hide_for_other_monitor();
        assert!(other.position.is_none() && !other.needs_refresh(true));
    }

    #[test]
    fn a_cursor_stays_due_for_erasing_until_an_image_without_it_exists() {
        let area = RectHint {
            x: 3,
            y: 4,
            width: 1,
            height: 1,
        };
        let image = || RawFrame {
            sequence: 1,
            monitor_id: 0,
            width: 1,
            height: 1,
            stride: 4,
            timestamp_ms: 0,
            bgra: vec![0; 4],
            dirty_rects: Vec::new(),
            cursor: None,
            cursor_rect: None,
        };
        // Another monitor shows the cursor now, or control mode starts.
        for capture_cursor in [true, false] {
            let mut pointer = Pointer::default();
            pointer.record_gdi_frame(true, Some(area));
            if capture_cursor {
                pointer.hide_for_other_monitor();
            }
            for _ in 0..2 {
                let failed = Err(CaptureError::Backend("BitBlt".into()));
                assert!(pointer.settle_gdi_image(capture_cursor, failed).is_err());
                assert!(pointer.needs_refresh(capture_cursor));
            }
            pointer
                .settle_gdi_image(capture_cursor, Ok(image()))
                .unwrap();
            assert!(!pointer.needs_refresh(capture_cursor));
        }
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

    #[test]
    fn cached_snapshot_does_not_corrupt_pointer_previous_erase_rect() {
        let mut pointer = Pointer {
            position: Some(position(0)),
            shape: Some(shape(2, 1, 1, 4, vec![1, 2, 3, 255])),
            ..Default::default()
        };
        let desktop = [7; 8];
        let mut output = desktop;
        let mut dirty = Vec::new();
        assert_eq!(
            pointer.apply(true, 2, 1, &mut output, &mut dirty),
            Some(position(0))
        );
        assert_eq!(dirty.len(), 1);

        // An out-of-band cached snapshot with capture_cursor=false must NOT wipe pointer.previous.
        let snap = super::super::CachedDesktop {
            size: (2, 1),
            pixels: &desktop,
            pointer: &mut pointer,
        }
        .snapshot(9, 2, false)
        .unwrap();
        assert_eq!(snap.bgra, desktop);

        // Next live delta disabling cursor must still emit the erase dirty rect for x=0.
        output = desktop;
        dirty.clear();
        assert_eq!(pointer.apply(false, 2, 1, &mut output, &mut dirty), None);
        assert_eq!(
            dirty,
            vec![RectHint {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            }],
            "cached snapshot must never clear pointer.previous needed to erase the live cursor"
        );
    }

    #[test]
    fn pointer_hide_or_move_triggers_needs_refresh_while_capture_cursor_enabled() {
        let mut pointer = Pointer {
            position: Some(position(0)),
            shape: Some(shape(2, 1, 1, 4, vec![1, 2, 3, 255])),
            ..Default::default()
        };
        let mut output = [7; 8];
        let mut dirty = Vec::new();
        pointer.apply(true, 2, 1, &mut output, &mut dirty);
        assert!(!pointer.needs_refresh(true));

        // Pointer transitions to hidden (HW->SW or left monitor) without emitting a frame yet.
        pointer.position.as_mut().unwrap().visible = false;
        assert!(
            pointer.needs_refresh(true),
            "hiding a previously drawn cursor must request a refresh frame to erase it"
        );

        // Once erased, needs_refresh(true) settles back to false.
        output = [7; 8];
        dirty.clear();
        pointer.apply(true, 2, 1, &mut output, &mut dirty);
        assert_eq!(output, [7; 8]);
        assert!(!pointer.needs_refresh(true));

        // Moving to a new visible position also requests a refresh until drawn.
        pointer.position = Some(position(1));
        assert!(pointer.needs_refresh(true));
        pointer.apply(true, 2, 1, &mut output, &mut dirty);
        assert!(!pointer.needs_refresh(true));
    }

    #[test]
    fn shape_fetch_failure_preserves_prior_shape_and_zero_timestamp_keeps_position() {
        let mut pointer = Pointer {
            position: Some(position(1)),
            shape: Some(shape(2, 1, 1, 4, vec![9, 8, 7, 255])),
            last_update_time: 500,
            ..Default::default()
        };
        let info = DXGI_OUTDUPL_FRAME_INFO {
            LastMouseUpdateTime: 0,
            PointerPosition: DXGI_OUTDUPL_POINTER_POSITION {
                Position: windows::Win32::Foundation::POINT { x: 0, y: 0 },
                Visible: false.into(),
            },
            PointerShapeBufferSize: 16,
            ..Default::default()
        };
        let err = pointer.update_with(&info, |_| Err(CaptureError::Backend("transient".into())));
        assert!(err.is_err());
        assert_eq!(pointer.position, Some(position(1)));
        assert_eq!(pointer.last_pointer_update(), Some((500, true)));
        assert!(
            pointer.shape.is_some(),
            "failed shape fetch must never clear previously cached shape"
        );

        let mut output = [0; 8];
        let mut dirty = Vec::new();
        pointer.apply(true, 2, 1, &mut output, &mut dirty);
        assert_eq!(output, [0, 0, 0, 0, 9, 8, 7, 0]);
        assert!(!pointer.needs_refresh(true));

        // Successful shape update bumps shape_gen and requests refresh.
        let shape_info = DXGI_OUTDUPL_FRAME_INFO {
            PointerShapeBufferSize: 4,
            ..Default::default()
        };
        pointer
            .update_with(&shape_info, |_| Ok(shape(2, 1, 1, 4, vec![1, 2, 3, 255])))
            .unwrap();
        assert!(pointer.needs_refresh(true));
    }

    #[test]
    fn a_pointer_that_already_left_for_another_monitor_is_never_drawn() {
        let update = |time| DXGI_OUTDUPL_FRAME_INFO {
            LastMouseUpdateTime: time,
            PointerPosition: DXGI_OUTDUPL_POINTER_POSITION {
                Position: windows::Win32::Foundation::POINT { x: 0, y: 0 },
                Visible: true.into(),
            },
            ..Default::default()
        };
        let mut pointer = Pointer {
            shape: Some(shape(2, 1, 1, 4, vec![9, 8, 7, 255])),
            ..Default::default()
        };
        pointer.set_rival(Some(200));
        pointer
            .update_with(&update(100), |_| unreachable!())
            .unwrap();
        assert!(!pointer.needs_refresh(true));
        let mut pixels = [0; 4];
        pointer.apply(true, 1, 1, &mut pixels, &mut Vec::new());
        assert_eq!(pixels, [0; 4]);
        assert_eq!(pointer.raw_hw_visible(), Some(true));

        // It came back after that.
        pointer
            .update_with(&update(300), |_| unreachable!())
            .unwrap();
        pointer.apply(true, 1, 1, &mut pixels, &mut Vec::new());
        assert_eq!(pixels, [9, 8, 7, 0]);
    }

    #[test]
    fn raw_hw_visible_tracks_dxgi_updates_and_ignores_cross_monitor_overlay_hide() {
        let mut pointer = Pointer::default();
        assert_eq!(pointer.raw_hw_visible(), None);

        // Zero LastMouseUpdateTime must leave raw_hw_visible untouched.
        let zero_ts = DXGI_OUTDUPL_FRAME_INFO {
            LastMouseUpdateTime: 0,
            PointerPosition: DXGI_OUTDUPL_POINTER_POSITION {
                Position: windows::Win32::Foundation::POINT { x: 10, y: 20 },
                Visible: false.into(),
            },
            ..Default::default()
        };
        pointer.update_with(&zero_ts, |_| unreachable!()).unwrap();
        assert_eq!(pointer.raw_hw_visible(), None);

        // Real visible update sets raw_hw_visible = Some(true).
        let visible_info = DXGI_OUTDUPL_FRAME_INFO {
            LastMouseUpdateTime: 100,
            PointerPosition: DXGI_OUTDUPL_POINTER_POSITION {
                Position: windows::Win32::Foundation::POINT { x: 10, y: 20 },
                Visible: true.into(),
            },
            ..Default::default()
        };
        pointer
            .update_with(&visible_info, |_| unreachable!())
            .unwrap();
        assert_eq!(pointer.raw_hw_visible(), Some(true));

        // PointerOwnerTracker::hide_for_other_monitor hides position.visible, NEVER raw_hw_visible!
        pointer.hide_for_other_monitor();
        assert!(!pointer.position.unwrap().visible);
        assert_eq!(
            pointer.raw_hw_visible(),
            Some(true),
            "hide_for_other_monitor must not corrupt raw_hw_visible"
        );

        // Genuine DXGI hidden update transitions raw_hw_visible to Some(false).
        let hidden_info = DXGI_OUTDUPL_FRAME_INFO {
            LastMouseUpdateTime: 200,
            PointerPosition: DXGI_OUTDUPL_POINTER_POSITION {
                Position: windows::Win32::Foundation::POINT { x: 10, y: 20 },
                Visible: false.into(),
            },
            ..Default::default()
        };
        pointer
            .update_with(&hidden_info, |_| unreachable!())
            .unwrap();
        assert_eq!(pointer.raw_hw_visible(), Some(false));
    }
}
