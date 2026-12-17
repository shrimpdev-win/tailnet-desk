use super::{CaptureError, EncodedFrame, QualityProfile, RawFrame, VideoCodec, VideoEncoder};
use flate2::{write::ZlibEncoder, Compression, Decompress, FlushDecompress, Status};
use std::io::Write;
use tailnet_desk_protocol::{
    split_encoded_frame_chunks, split_encoded_frame_chunks_tagged, DirtyRect,
    MAX_ASSEMBLED_BYTES as MAX_ASSEMBLED, MAX_FRAME_PAYLOAD_BYTES,
};

fn invalid(msg: &str) -> CaptureError {
    CaptureError::EncodeFailed(msg.into())
}

pub(super) fn split_frame(
    frame: &EncodedFrame,
    max_wire_bytes: usize,
    tagged: bool,
) -> Result<Vec<Vec<u8>>, CaptureError> {
    let split = if tagged {
        split_encoded_frame_chunks_tagged
    } else {
        split_encoded_frame_chunks
    };
    split(frame, max_wire_bytes).map_err(|e| invalid(&e.to_string()))
}

pub(super) fn image_len(width: u32, height: u32) -> Result<usize, CaptureError> {
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .filter(|&n| n > 0 && n <= isize::MAX as usize)
        .ok_or_else(|| invalid("invalid image dimensions"))
}

// The v1 binary header is 34 bytes, followed by six u32 fields per rectangle.
fn check_wire_size(count: usize, bytes: usize, limit: usize) -> Result<(), CaptureError> {
    if count
        .saturating_mul(24)
        .saturating_add(34)
        .saturating_add(bytes)
        > limit
    {
        return Err(invalid("video frame exceeds protocol payload limit"));
    }
    Ok(())
}

// The caller validates the enclosing image, stride and rectangle before iterating.
fn rows(rect: &DirtyRect, stride: usize) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
    (rect.y..rect.y + rect.height).map(move |y| {
        let start = y as usize * stride + rect.x as usize * 4;
        start..start + rect.width as usize * 4
    })
}

// The wire format accepts rectangles of any size. Keep 64-pixel change
// detection, but avoid a separate zlib stream for every adjacent tile.
const STREAM_TILE: u32 = 64;
const BLOCK_WIDTH: u32 = 512;
const BLOCK_HEIGHT: u32 = 512;

pub struct DirtyRectEncoder {
    tile_size: u32,
    group_tiles: bool,
    use_zlib: bool,
    previous: Option<RawFrame>,
    compression: Compression,
}

impl DirtyRectEncoder {
    pub fn new(tile_size: u32, use_zlib: bool) -> Self {
        Self {
            tile_size: tile_size.max(1),
            group_tiles: false,
            use_zlib,
            previous: None,
            compression: Compression::fast(),
        }
    }

    pub(super) fn for_stream(tile_size: u32, use_zlib: bool) -> Self {
        Self {
            group_tiles: tile_size == STREAM_TILE,
            ..Self::new(tile_size, use_zlib)
        }
    }
}

impl VideoEncoder for DirtyRectEncoder {
    fn codec(&self) -> VideoCodec {
        if self.use_zlib {
            VideoCodec::DirtyRectBgraZlib
        } else {
            VideoCodec::DirtyRectBgraRaw
        }
    }

    fn set_profile(&mut self, profile: QualityProfile, target_fps: u8) {
        // Frame pacing belongs to the capture loop. Trade compression time for bandwidth here.
        self.compression = match profile {
            QualityProfile::LowBandwidth if target_fps <= 30 => Compression::default(),
            _ => Compression::fast(),
        };
    }

    fn encode(
        &mut self,
        frame: &RawFrame,
        force_keyframe: bool,
    ) -> Result<EncodedFrame, CaptureError> {
        let encoded = self.prepare(frame, force_keyframe, MAX_FRAME_PAYLOAD_BYTES)?;
        self.commit(frame, &encoded);
        Ok(encoded)
    }
}

impl DirtyRectEncoder {
    /// Return complete protocol packets. A failed split must not advance the delta base.
    pub fn encode_chunks(
        &mut self,
        frame: &RawFrame,
        force_keyframe: bool,
        max_wire_bytes: usize,
    ) -> Result<Vec<Vec<u8>>, CaptureError> {
        self.encode_chunks_tagged(frame, force_keyframe, max_wire_bytes, false)
    }

    pub(super) fn encode_chunks_tagged(
        &mut self,
        frame: &RawFrame,
        force_keyframe: bool,
        max_wire_bytes: usize,
        tagged: bool,
    ) -> Result<Vec<Vec<u8>>, CaptureError> {
        let encoded = self.prepare(frame, force_keyframe, MAX_ASSEMBLED)?;
        let chunks = split_frame(&encoded, max_wire_bytes, tagged)?;
        self.commit(frame, &encoded);
        Ok(chunks)
    }

    fn prepare(
        &self,
        frame: &RawFrame,
        force_keyframe: bool,
        limit: usize,
    ) -> Result<EncodedFrame, CaptureError> {
        let (width, height, stride) = (frame.width, frame.height, frame.stride as usize);
        let row_bytes = image_len(width, 1)?;
        if height == 0
            || stride < row_bytes
            || stride
                .checked_mul(height as usize)
                .is_none_or(|n| n > frame.bgra.len())
        {
            return Err(invalid("invalid BGRA stride or buffer"));
        }
        let previous = self.previous.as_ref().filter(|old| {
            !force_keyframe
                && (old.monitor_id, old.width, old.height) == (frame.monitor_id, width, height)
        });
        let mut rects = self.regions(frame, previous, limit)?;
        let mut payload = Vec::new();
        let mut tile = Vec::new();
        let mut compressor = None;
        let mut compressed = Vec::new();
        let count = rects.len();
        for rect in &mut rects {
            rect.data_offset = payload.len() as u32;
            if self.use_zlib {
                tile.clear();
                tile.reserve(image_len(rect.width, rect.height)?);
                for row in rows(rect, stride) {
                    tile.extend_from_slice(&frame.bgra[row]);
                }
                let writer = compressor
                    .get_or_insert_with(|| ZlibEncoder::new(Vec::new(), self.compression));
                writer
                    .write_all(&tile)
                    .map_err(|e| invalid(&e.to_string()))?;
                // Reset ends one independent stream while retaining the compressor's workspace.
                compressed = writer
                    .reset(std::mem::take(&mut compressed))
                    .map_err(|e| invalid(&e.to_string()))?;
                payload.extend_from_slice(&compressed);
                compressed.clear();
            } else {
                for row in rows(rect, stride) {
                    payload.extend_from_slice(&frame.bgra[row]);
                }
            }
            check_wire_size(count, payload.len(), limit)?;
            rect.data_len = (payload.len() - rect.data_offset as usize) as u32;
        }
        let is_keyframe = previous.is_none();
        Ok(EncodedFrame {
            sequence: frame.sequence,
            monitor_id: frame.monitor_id,
            width,
            height,
            timestamp_ms: frame.timestamp_ms,
            codec: self.codec(),
            is_keyframe,
            rects,
            payload,
        })
    }

    fn regions(
        &self,
        frame: &RawFrame,
        previous: Option<&RawFrame>,
        limit: usize,
    ) -> Result<Vec<DirtyRect>, CaptureError> {
        let (width, height, stride) = (frame.width, frame.height, frame.stride as usize);
        // Every tile is known to be dirty on a keyframe. Emit blocks directly.
        let (step_x, step_y) = if self.group_tiles && previous.is_none() {
            (BLOCK_WIDTH, BLOCK_HEIGHT)
        } else {
            (self.tile_size, self.tile_size)
        };
        let merge = self.group_tiles && previous.is_some();
        let mut above = if merge {
            vec![usize::MAX; width.div_ceil(step_x) as usize]
        } else {
            Vec::new()
        };
        let mut rects: Vec<DirtyRect> = Vec::new();
        let mut append = |span: DirtyRect| -> Result<(), CaptureError> {
            // Vertical merging requires an identical horizontal run immediately
            // above. A hole or mismatched width always starts a fresh rectangle.
            if let Some(index) = above.get_mut((span.x / step_x) as usize) {
                if let Some(prior) = rects.get_mut(*index) {
                    if prior.y + prior.height == span.y
                        && prior.width == span.width
                        && prior.height + span.height <= BLOCK_HEIGHT
                    {
                        prior.height += span.height;
                        return Ok(());
                    }
                }
                *index = rects.len();
            }
            check_wire_size(rects.len() + 1, 0, limit)?;
            rects.push(span);
            Ok(())
        };
        for y in (0..height).step_by(step_y as usize) {
            let h = step_y.min(height - y);
            if let Some(old) = previous.filter(|old| merge && old.stride == frame.stride) {
                // Skip unchanged bands with one contiguous comparison. Different
                // padding only causes a fallback to the exact per-pixel checks.
                let band = y as usize * stride..(y + h) as usize * stride;
                if frame.bgra[band.clone()] == old.bgra[band] {
                    continue;
                }
            }
            let mut run: Option<DirtyRect> = None;
            for x in (0..width).step_by(step_x as usize) {
                let tile = DirtyRect {
                    x,
                    y,
                    width: step_x.min(width - x),
                    height: h,
                    data_offset: 0,
                    data_len: 0,
                };
                // Cursor-only updates and move rectangles can escape dirty hints.
                if previous.is_some_and(|old| {
                    rows(&tile, stride)
                        .zip(rows(&tile, old.stride as usize))
                        .all(|(a, b)| frame.bgra[a] == old.bgra[b])
                }) {
                    continue;
                }
                if !merge {
                    append(tile)?;
                    continue;
                }
                if let Some(span) = &mut run {
                    if span.x + span.width == x && span.width + tile.width <= BLOCK_WIDTH {
                        span.width += tile.width;
                        continue;
                    }
                }
                if let Some(span) = run.replace(tile) {
                    append(span)?;
                }
            }
            if let Some(span) = run {
                append(span)?;
            }
        }
        Ok(rects)
    }

    fn commit(&mut self, frame: &RawFrame, encoded: &EncodedFrame) {
        if let Some(old) = self.previous.as_mut().filter(|_| !encoded.is_keyframe) {
            for rect in &encoded.rects {
                for (a, b) in rows(rect, frame.stride as usize).zip(rows(rect, old.stride as usize))
                {
                    old.bgra[b].copy_from_slice(&frame.bgra[a]);
                }
            }
        } else {
            self.previous = Some(frame.clone());
        }
    }
}

/// Decode one independent zlib stream per tile. Validate all tiles before updating the canvas.
pub fn decode_dirty_rect_frame(
    frame: &EncodedFrame,
    canvas_bgra: &mut [u8],
    canvas_width: u32,
    canvas_height: u32,
) -> Result<(), CaptureError> {
    let len = image_len(canvas_width, canvas_height)?;
    if (frame.width, frame.height) != (canvas_width, canvas_height) || canvas_bgra.len() < len {
        return Err(invalid("canvas dimensions do not match frame"));
    }
    check_wire_size(frame.rects.len(), frame.payload.len(), MAX_ASSEMBLED)?;
    let mut inflater = match frame.codec {
        VideoCodec::DirtyRectBgraRaw => None,
        VideoCodec::DirtyRectBgraZlib => Some(Decompress::new(true)),
        VideoCodec::H264AnnexB => return Err(CaptureError::UnsupportedFormat("H.264".into())),
    };
    let stride = canvas_width as usize * 4;
    let mut decoded = Vec::new();
    let mut coverage = frame.is_keyframe.then(|| vec![false; len / 4]);
    for rect in &frame.rects {
        if rect
            .x
            .checked_add(rect.width)
            .is_none_or(|end| end > canvas_width)
            || rect
                .y
                .checked_add(rect.height)
                .is_none_or(|end| end > canvas_height)
        {
            return Err(invalid("rectangle exceeds canvas"));
        }
        let bytes = image_len(rect.width, rect.height)?;
        let end = rect
            .data_offset
            .checked_add(rect.data_len)
            .ok_or_else(|| invalid("payload offset overflow"))?;
        let input = frame
            .payload
            .get(rect.data_offset as usize..end as usize)
            .ok_or_else(|| invalid("truncated rectangle payload"))?;
        let start = decoded.len();
        let next = start
            .checked_add(bytes)
            .filter(|&n| n <= len)
            .ok_or_else(|| invalid("decoded rectangles exceed canvas budget"))?;
        if let Some(inflater) = &mut inflater {
            // One extra byte distinguishes a complete stream from oversized output.
            decoded.resize(next + 1, 0);
            inflater.reset(true);
            let status = inflater
                .decompress(input, &mut decoded[start..], FlushDecompress::Finish)
                .map_err(|e| invalid(&e.to_string()))?;
            if status != Status::StreamEnd
                || inflater.total_in() != input.len() as u64
                || inflater.total_out() != bytes as u64
            {
                return Err(invalid("invalid zlib tile length or stream"));
            }
            decoded.truncate(next);
        } else {
            if input.len() != bytes {
                return Err(invalid("incorrect raw tile length"));
            }
            decoded.extend_from_slice(input);
        }
        if let Some(seen) = &mut coverage {
            for row in rows(rect, stride) {
                let span = &mut seen[row.start / 4..row.end / 4];
                if span.contains(&true) {
                    return Err(invalid("overlapping keyframe tiles"));
                }
                span.fill(true);
            }
        }
    }
    if frame.is_keyframe && decoded.len() != len {
        return Err(invalid("incomplete keyframe"));
    }
    let mut offset = 0;
    for rect in &frame.rects {
        for row in rows(rect, stride) {
            let end = offset + row.len();
            canvas_bgra[row].copy_from_slice(&decoded[offset..end]);
            offset = end;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AdaptiveEncoder;
    use tailnet_desk_protocol::{
        decode_encoded_frame, encode_encoded_frame, MultiMonitorChunkAssembler,
    };

    fn image(width: u32, height: u32, padding: u32) -> RawFrame {
        let stride = width * 4 + padding;
        let mut bgra = vec![0; (stride * height) as usize];
        for (y, line) in bgra.chunks_exact_mut(stride as usize).enumerate() {
            for (x, pixel) in line.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                *pixel = [x as u8, y as u8, 42, 255];
            }
        }
        RawFrame {
            monitor_id: 2,
            sequence: 1,
            timestamp_ms: 10,
            width,
            height,
            stride,
            bgra,
            dirty_rects: Vec::new(),
            cursor: None,
        }
    }

    fn verify(frame: &EncodedFrame, canvas: &mut [u8], raw: &RawFrame) {
        let wire = encode_encoded_frame(frame).unwrap();
        let (packet, used) = decode_encoded_frame(&wire).unwrap();
        assert_eq!(used, wire.len());
        assert_eq!(&packet, frame);
        let mut offset = 0;
        for r in &packet.rects {
            assert!(r.width <= BLOCK_WIDTH && r.height <= BLOCK_HEIGHT);
            assert_eq!(r.data_offset, offset);
            offset += r.data_len;
        }
        assert_eq!(offset as usize, packet.payload.len());
        decode_dirty_rect_frame(&packet, canvas, raw.width, raw.height).unwrap();
        let bytes = raw.width as usize * 4;
        for (pixels, row) in canvas
            .chunks_exact(bytes)
            .zip(raw.bgra.chunks_exact(raw.stride as usize))
        {
            assert_eq!(pixels, &row[..bytes]);
        }
    }

    #[test]
    fn streaming_blocks_preserve_pixels_across_stride_and_keyframe_changes() {
        for zlib in [false, true] {
            let mut encoder = AdaptiveEncoder::new_tiles_only(64, zlib);
            let mut f = image(1027, 579, 3);
            let mut canvas = vec![0; image_len(f.width, f.height).unwrap()];
            let key = encoder.encode(&f, false).unwrap();
            assert!(key.is_keyframe);
            assert_eq!(
                key.rects.len() as u32,
                f.width.div_ceil(BLOCK_WIDTH) * f.height.div_ceil(BLOCK_HEIGHT)
            );
            verify(&key, &mut canvas, &f);
            let legacy = DirtyRectEncoder::new(64, zlib).encode(&f, true).unwrap();
            assert_eq!(legacy.rects.len(), 170);
            assert!(key.rects.len() < legacy.rects.len());
            f.bgra[f.width as usize * 4] = 99;
            assert!(encoder.encode(&f, false).unwrap().rects.is_empty());
            f = image(f.width, f.height, 0);
            assert!(encoder.encode(&f, false).unwrap().rects.is_empty());
            f.bgra.fill(7);
            let delta = encoder.encode(&f, false).unwrap();
            assert!(!delta.is_keyframe);
            assert_eq!(delta.rects.len(), key.rects.len());
            verify(&delta, &mut canvas, &f);
            assert!(encoder.encode(&f, false).unwrap().rects.is_empty());
            let reset = encoder.encode(&f, true).unwrap();
            assert!(reset.is_keyframe);
            verify(&reset, &mut canvas, &f);
            f.monitor_id += 1;
            assert!(encoder.encode(&f, false).unwrap().is_keyframe);
            let mut resized = image(230, 333, 1);
            resized.monitor_id = f.monitor_id;
            assert!(encoder.encode(&resized, false).unwrap().is_keyframe);
        }
    }

    #[test]
    fn streaming_deltas_cover_only_dirty_tiles_and_retry_failed_splits() {
        let mut encoder = AdaptiveEncoder::new_tiles_only(64, true);
        let mut f = image(13 * 64 + 3, 7 * 64 + 9, 1);
        let mut canvas = vec![0; image_len(f.width, f.height).unwrap()];
        assert!(encoder.encode_chunks_tagged(&f, false, 32, true).is_err());
        let key = encoder.encode(&f, false).unwrap();
        assert!(key.is_keyframe);
        verify(&key, &mut canvas, &f);
        f.sequence += 1;
        // Vertical and horizontal neighbors, holes, a long run and a partial bottom-right tile.
        let mut dirty = vec![
            (1, 0),
            (2, 0),
            (1, 1),
            (2, 1),
            (4, 1),
            (4, 2),
            (4, 4),
            (7, 3),
            (8, 3),
            (7, 4),
            (13, 7),
        ];
        dirty.extend((0..12).map(|x| (x, 6)));
        for &(x, y) in &dirty {
            f.bgra[((y * 64) * f.stride + x * 64 * 4) as usize] ^= 1;
        }
        assert!(encoder.encode_chunks_tagged(&f, false, 32, true).is_err());
        let packets = encoder
            .encode_chunks_tagged(&f, false, 16 * 1024, true)
            .unwrap();
        assert!(packets.len() > 1);
        let mut assembler = MultiMonitorChunkAssembler::default();
        let mut complete = None;
        for packet in packets {
            assert!(packet.len() <= 16 * 1024);
            complete = assembler.push_wire_frame(&packet).unwrap();
        }
        let delta = complete.unwrap();
        assert!(!delta.is_keyframe);
        verify(&delta, &mut canvas, &f);
        let mut sent = vec![];
        for r in &delta.rects {
            for y in (r.y..r.y + r.height).step_by(64) {
                for x in (r.x..r.x + r.width).step_by(64) {
                    sent.push((x / 64, y / 64));
                }
            }
        }
        sent.sort_unstable();
        dirty.sort_unstable();
        assert_eq!(sent, dirty);
        assert!(delta
            .rects
            .iter()
            .any(|r| r.width == 128 && r.height == 128));
        assert!(encoder.encode(&f, false).unwrap().rects.is_empty());
    }

    #[test]
    fn streaming_raw_blocks_span_wire_packets_without_advancing_on_oversize() {
        // A 2048-square raw frame fills the payload cap before headers are added.
        let mut f = image(2048, 2048, 0);
        let mut encoder = AdaptiveEncoder::new_tiles_only(64, false);
        assert!(encoder.encode(&f, false).is_err());
        let mut assembler = MultiMonitorChunkAssembler::default();
        let mut complete = None;
        let packets = encoder
            .encode_chunks_tagged(&f, false, 16 * 1024, true)
            .unwrap();
        assert!(packets.len() > 1024);
        for packet in packets {
            assert!(packet.len() <= 16 * 1024);
            complete = assembler.push_wire_frame(&packet).unwrap();
        }
        let key = complete.unwrap();
        assert!(key.is_keyframe);
        assert_eq!(key.rects.len(), 16);
        assert_eq!(key.payload.len(), MAX_FRAME_PAYLOAD_BYTES);
        let mut canvas = vec![0; f.bgra.len()];
        decode_dirty_rect_frame(&key, &mut canvas, f.width, f.height).unwrap();
        assert!(canvas == f.bgra);
        f.bgra[3] = 1;
        let delta = encoder.encode(&f, false).unwrap();
        assert!(!delta.is_keyframe);
        assert_eq!(delta.rects.len(), 1);
        assert_eq!(delta.payload.len(), 64 * 64 * 4);
        verify(&delta, &mut canvas, &f);
    }
}
