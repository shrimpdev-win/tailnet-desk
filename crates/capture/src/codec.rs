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

pub struct DirtyRectEncoder {
    tile_size: u32,
    use_zlib: bool,
    previous: Option<RawFrame>,
    compression: Compression,
}

impl DirtyRectEncoder {
    pub fn new(tile_size: u32, use_zlib: bool) -> Self {
        Self {
            tile_size: tile_size.max(1),
            use_zlib,
            previous: None,
            compression: Compression::fast(),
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
        let mut payload = Vec::new();
        let mut rects = Vec::new();
        let mut tile = Vec::new();
        let mut compressor = None;
        let mut compressed = Vec::new();
        let step = self.tile_size as usize;
        for y in (0..height).step_by(step) {
            for x in (0..width).step_by(step) {
                let mut rect = DirtyRect {
                    x,
                    y,
                    width: self.tile_size.min(width - x),
                    height: self.tile_size.min(height - y),
                    data_offset: payload.len() as u32,
                    data_len: 0,
                };
                // Move rectangles and cursor-only updates make dirty hints insufficient on their own.
                if previous.is_some_and(|old| {
                    rows(&rect, stride)
                        .zip(rows(&rect, old.stride as usize))
                        .all(|(a, b)| frame.bgra[a] == old.bgra[b])
                }) {
                    continue;
                }
                if self.use_zlib {
                    tile.clear();
                    for row in rows(&rect, stride) {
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
                    for row in rows(&rect, stride) {
                        payload.extend_from_slice(&frame.bgra[row]);
                    }
                }
                check_wire_size(rects.len() + 1, payload.len(), limit)?;
                rect.data_len = (payload.len() - rect.data_offset as usize) as u32;
                rects.push(rect);
            }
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
