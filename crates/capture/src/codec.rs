use super::{
    memory, CaptureError, EncodedFrame, QualityProfile, RawFrame, VideoCodec, VideoEncoder,
};
use flate2::{write::ZlibEncoder, Compression, Decompress, FlushDecompress, Status};
use std::io::{self, Write};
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
    split(frame, max_wire_bytes).map_err(|error| {
        if error.is_video_allocation_failure() {
            memory::allocation_failed();
            CaptureError::MemoryPressure
        } else {
            invalid(&error.to_string())
        }
    })
}

pub(super) fn image_len(width: u32, height: u32) -> Result<usize, CaptureError> {
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .filter(|&n| n > 0 && n <= isize::MAX as usize)
        .ok_or_else(|| invalid("invalid image dimensions"))
}

const TOO_LARGE: &str = "video frame exceeds protocol payload limit";

fn too_large(error: &CaptureError) -> bool {
    matches!(error, CaptureError::EncodeFailed(message) if message == TOO_LARGE)
}

/// Low bits of each colour that a picture over the payload limit gives up, tried
/// in this order. At 8K even pure noise fits with the last one.
const REDUCED_BITS: [u32; 3] = [2, 4, 6];

/// Drops the low `bits` of a colour, but keeps black and white exact.
fn reduce_colour(value: u8, bits: u32) -> u8 {
    let steps = 0xffu32 >> bits;
    ((u32::from(value) >> bits) * 255 / steps) as u8
}

// Match the v1 decoder before committing a new tile baseline.
const MAX_VIDEO_RECTS: usize = 1 << 16;
const MAX_VIDEO_DIM: u32 = 16_384;

// The v1 binary header is 34 bytes, followed by six u32 fields per rectangle.
fn payload_limit(count: usize, limit: usize) -> Result<usize, CaptureError> {
    if count > MAX_VIDEO_RECTS {
        return Err(invalid("too many video rectangles"));
    }
    count
        .checked_mul(24)
        .and_then(|table| table.checked_add(34))
        .and_then(|metadata| limit.checked_sub(metadata))
        .ok_or_else(|| invalid(TOO_LARGE))
}

fn reserve_block(payload: &mut Vec<u8>, bytes: usize, limit: usize) -> Result<(), CaptureError> {
    let required = payload
        .len()
        .checked_add(bytes)
        .filter(|&len| len <= limit)
        .ok_or_else(|| invalid(TOO_LARGE))?;
    if required > payload.capacity() {
        // Bound geometric growth by the remaining wire budget even for small tiles.
        let target = required
            .max(payload.capacity().saturating_mul(2))
            .min(limit);
        let additional = target - payload.len();
        memory::try_reserve(payload, additional)?;
    }
    Ok(())
}

// Vec's Write implementation grows infallibly. Bound compressed output while
// zlib writes it, before it can exceed the remaining wire budget.
#[derive(Default)]
struct CompressedBlock {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for CompressedBlock {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        reserve_block(&mut self.bytes, data.len(), self.limit).map_err(|error| match error {
            CaptureError::MemoryPressure => io::ErrorKind::OutOfMemory,
            _ => io::ErrorKind::FileTooLarge,
        })?;
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn compression_error(error: io::Error) -> CaptureError {
    match error.kind() {
        io::ErrorKind::OutOfMemory => CaptureError::MemoryPressure,
        io::ErrorKind::FileTooLarge => invalid(TOO_LARGE),
        _ => invalid(&error.to_string()),
    }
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

// Returns true iff every pixel of `target` is covered by the union of `hints`.
fn rect_covered_by_hints(target: crate::RectHint, hints: &[crate::RectHint]) -> bool {
    if target.width == 0 || target.height == 0 {
        return true;
    }
    let Some(tx2) = target.x.checked_add(target.width) else {
        return false;
    };
    let Some(ty2) = target.y.checked_add(target.height) else {
        return false;
    };
    if hints.iter().any(|h| {
        let hx2 = h.x.saturating_add(h.width);
        let hy2 = h.y.saturating_add(h.height);
        h.x <= target.x && h.y <= target.y && hx2 >= tx2 && hy2 >= ty2
    }) {
        return true;
    }
    let mut remaining = vec![(target.x, target.y, tx2, ty2)];
    for h in hints {
        let (hx1, hy1) = (h.x, h.y);
        let (hx2, hy2) = (h.x.saturating_add(h.width), h.y.saturating_add(h.height));
        let mut next = Vec::with_capacity(remaining.len());
        for (rx1, ry1, rx2, ry2) in remaining {
            let ix1 = rx1.max(hx1);
            let iy1 = ry1.max(hy1);
            let ix2 = rx2.min(hx2);
            let iy2 = ry2.min(hy2);
            if ix1 >= ix2 || iy1 >= iy2 {
                next.push((rx1, ry1, rx2, ry2));
                continue;
            }
            if ry1 < iy1 {
                next.push((rx1, ry1, rx2, iy1));
            }
            if iy2 < ry2 {
                next.push((rx1, iy2, rx2, ry2));
            }
            if rx1 < ix1 {
                next.push((rx1, iy1, ix1, iy2));
            }
            if ix2 < rx2 {
                next.push((ix2, iy1, rx2, iy2));
            }
        }
        if next.is_empty() {
            return true;
        }
        if next.len() > 256 {
            return false;
        }
        remaining = next;
    }
    remaining.is_empty()
}

// DXGI supplies both the erased and newly composited pointer bounds. A
// discontinuity or incomplete metadata from another source needs a full diff.
fn usable_hints(old: &RawFrame, frame: &RawFrame) -> bool {
    let hints = &frame.dirty_rects;
    if hints.is_empty()
        || hints.len() > 4096
        || frame.sequence != old.sequence.wrapping_add(1)
        || hints.iter().any(|r| {
            r.width == 0
                || r.height == 0
                || r.x.checked_add(r.width).is_none_or(|x| x > frame.width)
                || r.y.checked_add(r.height).is_none_or(|y| y > frame.height)
        })
    {
        return false;
    }
    [
        (old.cursor, old.cursor_rect),
        (frame.cursor, frame.cursor_rect),
    ]
    .into_iter()
    .all(|(cursor, rect)| {
        if let Some(rect) = rect {
            return rect_covered_by_hints(rect, hints);
        }
        let Some(p) = cursor else {
            return true;
        };
        if !p.visible {
            return true;
        }
        let (x, y) = (p.x.max(0) as u32, p.y.max(0) as u32);
        x >= frame.width || y >= frame.height
    })
}

pub struct DirtyRectEncoder {
    tile_size: u32,
    group_tiles: bool,
    use_zlib: bool,
    previous: Option<RawFrame>,
    compression: Compression,
    compressor: Option<ZlibEncoder<CompressedBlock>>,
    dirty: Vec<bool>,
    above: Vec<usize>,
}

impl DirtyRectEncoder {
    pub(super) fn discard_baseline(&mut self) {
        self.previous = None;
        self.compressor = None;
    }

    fn with_memory_recovery<T>(
        &mut self,
        encode: impl FnOnce(&mut Self) -> Result<T, CaptureError>,
    ) -> Result<T, CaptureError> {
        let result = encode(self);
        if matches!(result, Err(CaptureError::MemoryPressure)) {
            // The next damage hints may omit pixels of this skipped frame.
            self.discard_baseline();
        }
        result
    }

    #[cfg(test)]
    pub(super) fn has_baseline(&self) -> bool {
        self.previous.is_some()
    }

    pub fn new(tile_size: u32, use_zlib: bool) -> Self {
        Self {
            tile_size: tile_size.max(1),
            group_tiles: false,
            use_zlib,
            previous: None,
            compression: Compression::fast(),
            compressor: None,
            dirty: Vec::new(),
            above: Vec::new(),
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
        let compression = match profile {
            QualityProfile::LowBandwidth if target_fps <= 30 => Compression::default(),
            _ => Compression::fast(),
        };
        if compression != self.compression {
            self.compression = compression;
            self.compressor = None;
        }
    }

    fn encode(
        &mut self,
        frame: &RawFrame,
        force_keyframe: bool,
    ) -> Result<EncodedFrame, CaptureError> {
        self.with_memory_recovery(|encoder| {
            let encoded = encoder.prepare(frame, force_keyframe, MAX_FRAME_PAYLOAD_BYTES)?;
            encoder.commit(frame, &encoded)?;
            Ok(encoded)
        })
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

    /// Encodes a chunk-capable tile frame using the full `MAX_ASSEMBLED` (64 MiB)
    /// protocol assembly budget (used by `GpuLadderEncoder` CPU fallback before
    /// chunking onto the wire).
    pub(super) fn encode_assembled(
        &mut self,
        frame: &RawFrame,
        force_keyframe: bool,
    ) -> Result<EncodedFrame, CaptureError> {
        self.with_memory_recovery(|encoder| {
            let encoded = encoder.prepare_to_fit(frame, force_keyframe, MAX_ASSEMBLED)?;
            encoder.commit(frame, &encoded)?;
            Ok(encoded)
        })
    }

    pub(super) fn encode_chunks_tagged(
        &mut self,
        frame: &RawFrame,
        force_keyframe: bool,
        max_wire_bytes: usize,
        tagged: bool,
    ) -> Result<Vec<Vec<u8>>, CaptureError> {
        self.with_memory_recovery(|encoder| {
            let encoded = encoder.prepare_to_fit(frame, force_keyframe, MAX_ASSEMBLED)?;
            let chunks = split_frame(&encoded, max_wire_bytes, tagged)?;
            encoder.commit(frame, &encoded)?;
            Ok(chunks)
        })
    }

    /// The same picture would be over the limit every time, so sending nothing
    /// means a frozen viewer. Such a picture goes out with fewer colours instead.
    /// Its parts are exact again as soon as they change.
    fn prepare_to_fit(
        &mut self,
        frame: &RawFrame,
        force_keyframe: bool,
        limit: usize,
    ) -> Result<EncodedFrame, CaptureError> {
        let mut result = self.prepare(frame, force_keyframe, limit);
        for bits in REDUCED_BITS {
            // Fewer colours only help where the picture is compressed.
            if !self.use_zlib || !result.as_ref().is_err_and(too_large) {
                break;
            }
            tracing::debug!(
                monitor_id = frame.monitor_id,
                bits,
                "picture over the payload limit; sending fewer colours"
            );
            result = self.prepare_reduced(frame, force_keyframe, limit, bits);
        }
        result
    }

    fn prepare(
        &mut self,
        frame: &RawFrame,
        force_keyframe: bool,
        limit: usize,
    ) -> Result<EncodedFrame, CaptureError> {
        self.prepare_reduced(frame, force_keyframe, limit, 0)
    }

    fn prepare_reduced(
        &mut self,
        frame: &RawFrame,
        force_keyframe: bool,
        limit: usize,
        reduced_bits: u32,
    ) -> Result<EncodedFrame, CaptureError> {
        let (width, height, stride) = (frame.width, frame.height, frame.stride as usize);
        let row_bytes = image_len(width, 1)?;
        if width > MAX_VIDEO_DIM || !(1..=MAX_VIDEO_DIM).contains(&height) {
            return Err(invalid("invalid video dimensions"));
        }
        if stride < row_bytes
            || stride
                .checked_mul(height as usize)
                .is_none_or(|n| n > frame.bgra.len())
        {
            return Err(invalid("invalid BGRA stride or buffer"));
        }
        let is_keyframe = force_keyframe
            || self.previous.as_ref().is_none_or(|old| {
                (old.monitor_id, old.width, old.height) != (frame.monitor_id, width, height)
            });
        let mut rects = self.regions(frame, is_keyframe, limit)?;
        let mut payload = Vec::new();
        // All regions are known, so reserve space for the entire table up front.
        let max_payload = payload_limit(rects.len(), limit)?;
        let mut reduced = Vec::new();
        for rect in &mut rects {
            rect.data_offset = payload.len() as u32;
            if self.use_zlib {
                // Borrow rows directly. A failed write drops the unfinished stream.
                let mut writer = self.compressor.take().unwrap_or_else(|| {
                    ZlibEncoder::new(CompressedBlock::default(), self.compression)
                });
                writer.get_mut().limit = max_payload - payload.len();
                for row in rows(rect, stride) {
                    let mut row = &frame.bgra[row];
                    if reduced_bits != 0 {
                        reduced.clear();
                        memory::try_reserve(&mut reduced, row.len())?;
                        reduced.extend_from_slice(row);
                        for pixel in reduced.as_chunks_mut::<4>().0 {
                            for colour in &mut pixel[..3] {
                                *colour = reduce_colour(*colour, reduced_bits);
                            }
                        }
                        row = &reduced;
                    }
                    writer.write_all(row).map_err(compression_error)?;
                }
                // Reset ends one independent stream. Return its empty buffer to
                // the next stream, even when this was the last block in a frame.
                let mut compressed = writer
                    .reset(CompressedBlock::default())
                    .map_err(compression_error)?;
                reserve_block(&mut payload, compressed.bytes.len(), max_payload)?;
                payload.extend_from_slice(&compressed.bytes);
                compressed.bytes.clear();
                *writer.get_mut() = compressed;
                self.compressor = Some(writer);
            } else {
                reserve_block(
                    &mut payload,
                    image_len(rect.width, rect.height)?,
                    max_payload,
                )?;
                for row in rows(rect, stride) {
                    payload.extend_from_slice(&frame.bgra[row]);
                }
            }
            rect.data_len = (payload.len() - rect.data_offset as usize) as u32;
        }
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
        &mut self,
        frame: &RawFrame,
        is_keyframe: bool,
        limit: usize,
    ) -> Result<Vec<DirtyRect>, CaptureError> {
        let (width, height, stride) = (frame.width, frame.height, frame.stride as usize);
        let previous = self.previous.as_ref().filter(|_| !is_keyframe);
        let hinted = previous.is_some_and(|old| usable_hints(old, frame));
        // Every tile is known to be dirty on a keyframe. Emit blocks directly.
        let (step_x, step_y) = if self.group_tiles && previous.is_none() {
            (BLOCK_WIDTH, BLOCK_HEIGHT)
        } else {
            (self.tile_size, self.tile_size)
        };
        let merge = self.group_tiles && previous.is_some();
        let columns = width.div_ceil(step_x) as usize;
        let above = &mut self.above;
        above.clear();
        if merge {
            memory::try_reserve(above, columns)?;
            above.resize(columns, usize::MAX);
        }
        let dirty = &mut self.dirty;
        if previous.is_some() {
            let additional = columns.saturating_sub(dirty.len());
            memory::try_reserve(dirty, additional)?;
            dirty.resize(columns, false);
        }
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
            payload_limit(rects.len() + 1, limit)?;
            rects.try_reserve(1).map_err(|_| {
                memory::allocation_failed();
                CaptureError::MemoryPressure
            })?;
            rects.push(span);
            Ok(())
        };
        for y in (0..height).step_by(step_y as usize) {
            let h = step_y.min(height - y);
            if let Some(old) = previous {
                // Mark each candidate tile once, even for overlapping move,
                // dirty and pointer rectangles. Compare only visible bytes.
                dirty.fill(!hinted);
                if hinted {
                    for r in &frame.dirty_rects {
                        if r.y < y + h && r.y + r.height > y {
                            let start = (r.x / step_x) as usize;
                            let end = (r.x + r.width).div_ceil(step_x) as usize;
                            dirty[start..end].fill(true);
                        }
                    }
                }
                for (tx, candidate) in dirty.iter_mut().enumerate() {
                    if !*candidate {
                        continue;
                    }
                    let x = tx as u32 * step_x;
                    let offset = x as usize * 4;
                    let bytes = step_x.min(width - x) as usize * 4;
                    *candidate = (y as usize..(y + h) as usize).any(|row| {
                        let a = row * stride + offset;
                        let b = row * old.stride as usize + offset;
                        frame.bgra[a..a + bytes] != old.bgra[b..b + bytes]
                    });
                }
            }
            let mut run: Option<DirtyRect> = None;
            for (tx, x) in (0..width).step_by(step_x as usize).enumerate() {
                if previous.is_some() && !dirty[tx] {
                    continue;
                }
                let tile = DirtyRect {
                    x,
                    y,
                    width: step_x.min(width - x),
                    height: h,
                    data_offset: 0,
                    data_len: 0,
                };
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

    fn commit(&mut self, frame: &RawFrame, encoded: &EncodedFrame) -> Result<(), CaptureError> {
        if let Some(old) = self.previous.as_mut().filter(|_| !encoded.is_keyframe) {
            old.sequence = frame.sequence;
            old.cursor = frame.cursor;
            old.cursor_rect = frame.cursor_rect;
            for rect in &encoded.rects {
                for (a, b) in rows(rect, frame.stride as usize).zip(rows(rect, old.stride as usize))
                {
                    old.bgra[b].copy_from_slice(&frame.bgra[a]);
                }
            }
            return Ok(());
        }

        // Only the validated rows and cursor state are needed for future comparisons.
        let pixels = &frame.bgra[..frame.stride as usize * frame.height as usize];
        let bgra = match self.previous.as_mut() {
            Some(old) if old.bgra.capacity() >= pixels.len() => {
                let mut reused = std::mem::take(&mut old.bgra);
                reused.clear();
                reused.extend_from_slice(pixels);
                reused
            }
            _ => crate::take_bgra_copy(pixels)?,
        };
        self.previous = Some(RawFrame {
            sequence: frame.sequence,
            monitor_id: frame.monitor_id,
            width: frame.width,
            height: frame.height,
            stride: frame.stride,
            timestamp_ms: frame.timestamp_ms,
            bgra,
            dirty_rects: Vec::new(),
            cursor: frame.cursor,
            cursor_rect: frame.cursor_rect,
        });
        Ok(())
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
    if frame.payload.len() > payload_limit(frame.rects.len(), MAX_ASSEMBLED)? {
        return Err(invalid(TOO_LARGE));
    }
    let mut inflater = match frame.codec {
        VideoCodec::DirtyRectBgraRaw => None,
        VideoCodec::DirtyRectBgraZlib => Some(Decompress::new(true)),
        VideoCodec::H264AnnexB => return Err(CaptureError::UnsupportedFormat("H.264".into())),
        VideoCodec::HevcAnnexB => return Err(CaptureError::UnsupportedFormat("HEVC".into())),
    };
    let stride = canvas_width as usize * 4;
    let mut decoded = Vec::new();
    let mut decoded_bytes = 0usize;
    let mut coverage = Vec::new();
    if frame.is_keyframe {
        memory::try_reserve(&mut coverage, len / 4)?;
        coverage.resize(len / 4, false);
    }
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
        let start = decoded_bytes;
        decoded_bytes = start
            .checked_add(bytes)
            .filter(|&n| n <= len)
            .ok_or_else(|| invalid("decoded rectangles exceed canvas budget"))?;
        if let Some(inflater) = &mut inflater {
            // One extra byte distinguishes a complete stream from oversized output.
            reserve_block(&mut decoded, bytes + 1, len + 1)?;
            decoded.resize(decoded_bytes + 1, 0);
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
            decoded.truncate(decoded_bytes);
        } else if input.len() != bytes {
            return Err(invalid("incorrect raw tile length"));
        }
        if frame.is_keyframe {
            for row in rows(rect, stride) {
                let span = &mut coverage[row.start / 4..row.end / 4];
                if span.contains(&true) {
                    return Err(invalid("overlapping keyframe tiles"));
                }
                span.fill(true);
            }
        }
    }
    if frame.is_keyframe && decoded_bytes != len {
        return Err(invalid("incomplete keyframe"));
    }
    // Raw tiles already have validated storage. Avoid a second full-screen copy.
    let mut offset = 0;
    for rect in &frame.rects {
        let source = if inflater.is_some() {
            &decoded
        } else {
            offset = rect.data_offset as usize;
            &frame.payload
        };
        for row in rows(rect, stride) {
            let end = offset + row.len();
            canvas_bgra[row].copy_from_slice(&source[offset..end]);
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
            cursor_rect: None,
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
    fn tile_budget_includes_the_full_table_and_preserves_the_last_good_frame() {
        for zlib in [false, true] {
            let mut encoder = DirtyRectEncoder::new(16, zlib);
            let initial = image(48, 16, 5);
            encoder.encode(&initial, false).unwrap();
            let mut next = initial.clone();
            next.sequence += 1;
            let mut seed = 42_u32;
            for byte in &mut next.bgra {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                *byte = (seed >> 24) as u8;
            }
            let expected = encoder.prepare(&next, true, MAX_ASSEMBLED).unwrap();
            assert_eq!(expected.rects.len(), 3);
            let exact = 34 + 3 * 24 + expected.payload.len();
            assert_eq!(encoder.prepare(&next, true, exact).unwrap(), expected);
            assert!(encoder.prepare(&next, false, exact - 1).is_err());
            let previous = encoder.previous.as_ref().unwrap();
            assert_eq!(previous.sequence, initial.sequence);
            assert_eq!(previous.bgra, initial.bgra);
            let key = encoder.encode(&next, true).unwrap();
            assert_eq!(key, expected);
            verify(&key, &mut vec![0; next.bgra.len()], &next);
            assert!(encoder.encode(&next, false).unwrap().rects.is_empty());
        }
    }

    #[test]
    fn a_picture_over_the_payload_limit_is_sent_with_fewer_colours() {
        for bits in REDUCED_BITS {
            assert_eq!([0, 255].map(|v| reduce_colour(v, bits)), [0, 255]);
        }
        let mut noise = image(256, 256, 0);
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        for pixel in noise.bgra.as_chunks_mut::<4>().0 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let [b, g, r, ..] = x.to_le_bytes();
            *pixel = [b, g, r, 255];
        }
        let mut encoder = DirtyRectEncoder::for_stream(64, true);
        let exact = encoder.prepare(&noise, true, MAX_ASSEMBLED).unwrap();
        let full = 34 + exact.rects.len() * 24 + exact.payload.len();
        // A picture that fits is not touched.
        assert_eq!(encoder.prepare_to_fit(&noise, true, full).unwrap(), exact);

        let mut sizes = Vec::new();
        for limit in [full - 1, full * 3 / 4, full / 2] {
            assert!(too_large(
                &encoder.prepare(&noise, true, limit).unwrap_err()
            ));
            let key = encoder.prepare_to_fit(&noise, true, limit).unwrap();
            assert!(34 + key.rects.len() * 24 + key.payload.len() <= limit);
            let mut canvas = vec![0; noise.bgra.len()];
            decode_dirty_rect_frame(&key, &mut canvas, 256, 256).unwrap();
            assert!(canvas
                .iter()
                .zip(&noise.bgra)
                .all(|(shown, real)| shown.abs_diff(*real) < 64));
            assert!(canvas.iter().skip(3).step_by(4).all(|alpha| *alpha == 255));
            sizes.push(key.payload.len());
            encoder.commit(&noise, &key).unwrap();
        }
        assert!(sizes.is_sorted_by(|a, b| a > b), "{sizes:?}");
        // The picture is accepted: nothing is sent again while it stays.
        let next = encoder.prepare_to_fit(&noise, false, full / 2).unwrap();
        assert!(next.rects.is_empty());
        // Other errors and hopeless limits still fail.
        assert!(encoder.prepare_to_fit(&noise, true, 1000).is_err());
    }

    #[test]
    fn tile_geometry_limits_preserve_the_last_accepted_baseline() {
        let mut encoder = DirtyRectEncoder::new(1, false);
        let initial = image(256, 256, 0);
        let key = encoder.encode(&initial, false).unwrap();
        assert_eq!(key.rects.len(), MAX_VIDEO_RECTS);
        verify(&key, &mut vec![0; initial.bgra.len()], &initial);
        for oversized in [
            image(257, 256, 0),
            image(MAX_VIDEO_DIM + 1, 1, 0),
            image(1, MAX_VIDEO_DIM + 1, 0),
        ] {
            assert!(encoder.encode(&oversized, false).is_err());
            assert_eq!(encoder.previous.as_ref().unwrap().bgra, initial.bgra);
        }
        assert!(encoder.encode(&initial, false).unwrap().rects.is_empty());
    }

    #[test]
    fn failed_reservations_do_not_grow_the_payload() {
        let mut payload = vec![1, 2, 3];
        let capacity = payload.capacity();
        for (bytes, limit) in [(2, 4), (usize::MAX, usize::MAX)] {
            assert!(too_large(
                &reserve_block(&mut payload, bytes, limit).unwrap_err()
            ));
            assert_eq!(payload.capacity(), capacity);
            assert_eq!(payload, [1, 2, 3]);
        }
        assert!(payload_limit(usize::MAX, usize::MAX).is_err());
    }

    #[test]
    fn memory_pressure_retries_with_a_complete_picture_despite_sparse_damage() {
        let mut encoder = DirtyRectEncoder::new(16, true);
        let mut frame = image(32, 1, 0);
        let mut canvas = vec![0; frame.bgra.len()];
        verify(&encoder.encode(&frame, false).unwrap(), &mut canvas, &frame);

        // Exceed Vec's addressable size without trying to exhaust system memory.
        let mut payload = vec![1, 2, 3];
        let capacity = payload.capacity();
        let failure = encoder
            .with_memory_recovery(|_| reserve_block(&mut payload, isize::MAX as usize, usize::MAX));
        assert!(matches!(failure, Err(CaptureError::MemoryPressure)));
        assert_eq!(payload.capacity(), capacity);
        assert_eq!(payload, [1, 2, 3]);
        frame.sequence += 1;
        frame.bgra[0] ^= 1;
        frame.dirty_rects.push(crate::RectHint {
            x: 16,
            y: 0,
            width: 1,
            height: 1,
        });
        let retry = encoder.encode(&frame, false).unwrap();
        assert!(retry.is_keyframe);
        verify(&retry, &mut canvas, &frame);
        assert!(encoder.encode(&frame, false).unwrap().rects.is_empty());
    }

    #[test]
    fn raw_tiles_use_their_own_payload_offsets() {
        let frame = image(2, 1, 0);
        let mut encoded = DirtyRectEncoder::new(1, false)
            .encode(&frame, true)
            .unwrap();
        encoded.rects.swap(0, 1);
        let mut canvas = [0; 8];
        decode_dirty_rect_frame(&encoded, &mut canvas, 2, 1).unwrap();
        assert_eq!(canvas.as_slice(), frame.bgra);
    }

    #[test]
    fn sparse_hints_cover_coalesced_deltas_and_reuse_key_storage() {
        use crate::RectHint;
        let mut encoder = DirtyRectEncoder::for_stream(64, true);
        let mut f = image(257, 130, 3);
        let mut canvas = vec![0; image_len(f.width, f.height).unwrap()];
        verify(&encoder.encode(&f, false).unwrap(), &mut canvas, &f);
        let ptr = encoder.previous.as_ref().unwrap().bgra.as_ptr();
        f.sequence += 1;
        f.dirty_rects = vec![RectHint {
            x: 63,
            y: 63,
            width: 2,
            height: 2,
        }];
        f.bgra[(63 * f.stride + 63 * 4) as usize] ^= 1;
        f.bgra[(64 * f.stride + 64 * 4) as usize] ^= 1;
        let skipped = f.clone();
        f.sequence += 1;
        f.dirty_rects = vec![RectHint {
            x: 256,
            y: 129,
            width: 1,
            height: 1,
        }];
        f.bgra[(129 * f.stride + 256 * 4) as usize] ^= 1;
        f.include_skipped_damage(&skipped);
        // Host assigns contiguous wire sequence numbers after coalescing.
        f.sequence -= 1;
        assert!(usable_hints(encoder.previous.as_ref().unwrap(), &f));
        let delta = encoder.encode(&f, false).unwrap();
        assert_eq!(delta.rects.len(), 3);
        verify(&delta, &mut canvas, &f);
        verify(&encoder.encode(&f, true).unwrap(), &mut canvas, &f);
        assert_eq!(ptr, encoder.previous.as_ref().unwrap().bgra.as_ptr());
    }

    #[test]
    fn missing_pointer_bounds_invalid_hints_and_gaps_trigger_full_comparison() {
        use crate::{CursorState, RectHint};
        let mut encoder = DirtyRectEncoder::new(16, false);
        let mut f = image(65, 32, 0);
        let mut canvas = vec![0; f.bgra.len()];
        f.cursor = Some(CursorState {
            x: 0,
            y: 0,
            visible: true,
        });
        verify(&encoder.encode(&f, false).unwrap(), &mut canvas, &f);
        let hint = RectHint {
            x: 64,
            y: 0,
            width: 1,
            height: 1,
        };
        for (step, damage) in [
            (1, hint),
            (
                1,
                RectHint {
                    x: u32::MAX,
                    ..hint
                },
            ),
            (2, hint),
        ] {
            f.cursor = None;
            f.sequence += step;
            f.dirty_rects = vec![damage];
            f.bgra[0] ^= 1;
            assert!(!usable_hints(encoder.previous.as_ref().unwrap(), &f));
            verify(&encoder.encode(&f, false).unwrap(), &mut canvas, &f);
        }
    }

    #[test]
    fn last_row_changes_reuse_zlib_storage_across_frames_until_the_level_changes() {
        let mut encoder = DirtyRectEncoder::for_stream(64, true);
        let mut f = image(129, 130, 3);
        let mut canvas = vec![0; image_len(f.width, f.height).unwrap()];
        verify(&encoder.encode(&f, false).unwrap(), &mut canvas, &f);
        let buffer = encoder
            .compressor
            .as_ref()
            .unwrap()
            .get_ref()
            .bytes
            .as_ptr();
        encoder.set_profile(QualityProfile::Balanced, 60);
        // Opposite corners of the first band, then the final partial band.
        for (x, y) in [(0, 0), (128, 63), (128, 129)] {
            f.bgra[(y * f.stride + x * 4 + 3) as usize] ^= 1;
        }
        let delta = encoder.encode(&f, false).unwrap();
        assert_eq!(
            delta
                .rects
                .iter()
                .map(|r| (r.x, r.y, r.width, r.height))
                .collect::<Vec<_>>(),
            [(0, 0, 64, 64), (128, 0, 1, 64), (128, 128, 1, 2)]
        );
        verify(&delta, &mut canvas, &f);
        assert!(encoder.encode(&f, false).unwrap().rects.is_empty());
        assert_eq!(
            encoder
                .compressor
                .as_ref()
                .unwrap()
                .get_ref()
                .bytes
                .as_ptr(),
            buffer
        );
        encoder.set_profile(QualityProfile::LowBandwidth, 30);
        assert!(encoder.compressor.is_none());
        verify(&encoder.encode(&f, true).unwrap(), &mut canvas, &f);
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
            .unwrap()
            .packets;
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
            .unwrap()
            .packets;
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

    #[test]
    fn usable_hints_rejects_partial_cursor_bbox_coverage_across_tile_boundary() {
        use crate::{CursorState, RectHint};

        let mut encoder = DirtyRectEncoder::for_stream(64, false);
        let mut f1 = image(128, 128, 0);
        let clean = f1.bgra.clone();
        // Paint a 16x16 cursor at (62..78, 62..78) spanning all 4 64px tiles.
        for y in 62..78u32 {
            for x in 62..78u32 {
                let off = (y * f1.stride + x * 4) as usize;
                f1.bgra[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        f1.cursor = Some(CursorState {
            x: 62,
            y: 62,
            visible: true,
        });
        let mut canvas = vec![0u8; f1.bgra.len()];
        verify(&encoder.encode(&f1, false).unwrap(), &mut canvas, &f1);

        // Next frame erases the cursor back to clean background, but dirty_rects only touches
        // the top-left corner (62, 62) in tile (0,0) and misses tiles (1,0), (0,1), (1,1).
        let mut f2 = f1.clone();
        f2.sequence += 1;
        f2.bgra = clean;
        f2.cursor = None;
        f2.dirty_rects = vec![RectHint {
            x: 60,
            y: 60,
            width: 4,
            height: 4,
        }];
        assert!(
            !usable_hints(encoder.previous.as_ref().unwrap(), &f2),
            "single-pixel top-left hint must not bypass full cursor bounding-box diff"
        );
        let delta = encoder.encode(&f2, false).unwrap();
        verify(&delta, &mut canvas, &f2);

        // Explicit cursor_rect must also reject partial coverage and accept full union coverage.
        let mut f3 = f2.clone();
        f3.sequence += 1;
        f3.cursor = Some(CursorState {
            x: 62,
            y: 62,
            visible: true,
        });
        f3.cursor_rect = Some(RectHint {
            x: 62,
            y: 62,
            width: 16,
            height: 16,
        });
        f3.dirty_rects = vec![RectHint {
            x: 62,
            y: 62,
            width: 8,
            height: 16,
        }];
        assert!(!usable_hints(encoder.previous.as_ref().unwrap(), &f3));
        f3.dirty_rects.push(RectHint {
            x: 70,
            y: 62,
            width: 8,
            height: 16,
        });
        assert!(usable_hints(encoder.previous.as_ref().unwrap(), &f3));
    }

    #[test]
    fn decode_dirty_rect_frame_rejects_adversarial_inputs_without_mutating_canvas() {
        let zlib = |bytes: &[u8]| {
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
            enc.write_all(bytes).unwrap();
            enc.finish().unwrap()
        };
        let frame = |codec, width, height, is_keyframe, rects, payload| EncodedFrame {
            sequence: 1,
            monitor_id: 1,
            width,
            height,
            timestamp_ms: 1,
            codec,
            is_keyframe,
            rects,
            payload,
        };
        let tile = |x, y, width, height, data_offset, data_len| DirtyRect {
            x,
            y,
            width,
            height,
            data_offset,
            data_len,
        };

        let sentinel = [0xA5u8; 8];
        let mut canvas = sentinel;

        // Dimension mismatch and short canvas buffer.
        let valid_raw = frame(
            VideoCodec::DirtyRectBgraRaw,
            2,
            1,
            true,
            vec![tile(0, 0, 2, 1, 0, 8)],
            vec![1; 8],
        );
        assert!(decode_dirty_rect_frame(&valid_raw, &mut canvas, 1, 1).is_err());
        assert!(decode_dirty_rect_frame(&valid_raw, &mut canvas[..4], 2, 1).is_err());
        assert_eq!(canvas, sentinel);

        // Non-tile codecs return UnsupportedFormat.
        for codec in [VideoCodec::H264AnnexB, VideoCodec::HevcAnnexB] {
            let unsupported = frame(codec, 2, 1, true, Vec::new(), Vec::new());
            assert!(matches!(
                decode_dirty_rect_frame(&unsupported, &mut canvas, 2, 1),
                Err(CaptureError::UnsupportedFormat(_))
            ));
        }

        // Oversized zlib output (5 bytes for 1x1=4-byte tile) and trailing garbage after stream.
        let five_bytes = zlib(&[1, 2, 3, 4, 5]);
        let mut trailing = zlib(&[1, 2, 3, 4]);
        trailing.push(0x00);

        let bad_cases = [
            // Out-of-bounds rectangle and u32 addition overflow.
            frame(
                VideoCodec::DirtyRectBgraRaw,
                2,
                1,
                false,
                vec![tile(2, 0, 1, 1, 0, 4)],
                vec![1; 4],
            ),
            frame(
                VideoCodec::DirtyRectBgraRaw,
                2,
                1,
                false,
                vec![tile(u32::MAX, 0, 1, 1, 0, 4)],
                vec![1; 4],
            ),
            // Payload offset overflow and truncated payload.
            frame(
                VideoCodec::DirtyRectBgraRaw,
                2,
                1,
                false,
                vec![tile(0, 0, 1, 1, u32::MAX, 4)],
                vec![1; 4],
            ),
            frame(
                VideoCodec::DirtyRectBgraRaw,
                2,
                1,
                false,
                vec![tile(0, 0, 1, 1, 0, 4)],
                vec![1; 3],
            ),
            // Wrong raw tile length.
            frame(
                VideoCodec::DirtyRectBgraRaw,
                2,
                1,
                false,
                vec![tile(0, 0, 1, 1, 0, 3)],
                vec![1; 4],
            ),
            // Zlib bomb (decompressed length > tile bytes) and trailing bytes.
            frame(
                VideoCodec::DirtyRectBgraZlib,
                2,
                1,
                false,
                vec![tile(0, 0, 1, 1, 0, five_bytes.len() as u32)],
                five_bytes,
            ),
            frame(
                VideoCodec::DirtyRectBgraZlib,
                2,
                1,
                false,
                vec![tile(0, 0, 1, 1, 0, trailing.len() as u32)],
                trailing,
            ),
            // Overlapping keyframe tiles and incomplete keyframe.
            frame(
                VideoCodec::DirtyRectBgraRaw,
                2,
                1,
                true,
                vec![tile(0, 0, 1, 1, 0, 4), tile(0, 0, 1, 1, 4, 4)],
                vec![7; 8],
            ),
            frame(
                VideoCodec::DirtyRectBgraRaw,
                2,
                1,
                true,
                vec![tile(0, 0, 1, 1, 0, 4)],
                vec![7; 4],
            ),
            // Delta rectangles exceeding total canvas byte budget.
            frame(
                VideoCodec::DirtyRectBgraRaw,
                2,
                1,
                false,
                vec![tile(0, 0, 2, 1, 0, 8), tile(0, 0, 1, 1, 8, 4)],
                vec![9; 12],
            ),
        ];
        for bad in &bad_cases {
            assert!(decode_dirty_rect_frame(bad, &mut canvas, 2, 1).is_err());
            assert_eq!(canvas, sentinel);
        }
    }
}
