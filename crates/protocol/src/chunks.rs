use super::*;
use bytes::{Buf, BufMut};
use codec::{check_len, header, split_with_flags, VIDEO_HEADER};

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

pub const MAX_ASSEMBLED_BYTES: usize = 64 * 1024 * 1024;
// Only fragmented Video frames carry this envelope: sequence (u64), byte
// offset (u32), total length (u32), optional negotiated monitor ID (u32),
// then a slice of the v1 video payload.
const ENVELOPE: usize = 16;
const TAGGED_ENVELOPE: usize = ENVELOPE + 4;
const MAX_TAGGED_WIRE: usize = 16 * 1024;

fn invalid() -> ProtocolError {
    ProtocolError::Serialization("invalid video chunk sequence".into())
}

pub fn split_encoded_frame_chunks(
    frame: &EncodedFrame,
    max_chunk_wire_bytes: usize,
) -> Result<Vec<Vec<u8>>, ProtocolError> {
    split_video(frame, max_chunk_wire_bytes, false)
}

/// Use only after both sides negotiate multiMonitorStream.
pub fn split_encoded_frame_chunks_tagged(
    frame: &EncodedFrame,
    max_chunk_wire_bytes: usize,
) -> Result<Vec<Vec<u8>>, ProtocolError> {
    split_video(frame, max_chunk_wire_bytes.min(MAX_TAGGED_WIRE), true)
}

fn split_video(
    frame: &EncodedFrame,
    max_chunk_wire_bytes: usize,
    tagged: bool,
) -> Result<Vec<Vec<u8>>, ProtocolError> {
    let envelope = if tagged { TAGGED_ENVELOPE } else { ENVELOPE };
    let max = max_chunk_wire_bytes.min(FRAME_HEADER_LEN + MAX_FRAME_PAYLOAD_BYTES);
    let chunk = max
        .checked_sub(FRAME_HEADER_LEN + envelope)
        .filter(|n| *n > 0)
        .ok_or_else(invalid)?;
    let len = codec::video_len(frame, MAX_ASSEMBLED_BYTES)?;
    if FRAME_HEADER_LEN + len <= max {
        return Ok(vec![encode_encoded_frame(frame)?]);
    }
    let count = len.div_ceil(chunk);
    check_len(count, 65536)?;
    // Only the table needs staging. Copy payload bytes directly into their final chunks.
    let mut metadata = Vec::with_capacity(len - frame.payload.len());
    codec::put_video_metadata(&mut metadata, frame)?;
    let mut result = Vec::with_capacity(count);
    for index in 0..count {
        let start = index * chunk;
        let end = (start + chunk).min(len);
        let mut wire = Vec::with_capacity(FRAME_HEADER_LEN + envelope + end - start);
        wire.resize(FRAME_HEADER_LEN, 0);
        wire.put_u64(frame.sequence);
        wire.put_u32(start as u32);
        wire.put_u32(len as u32);
        if tagged {
            wire.put_u32(frame.monitor_id);
        }
        if start < metadata.len() {
            wire.extend_from_slice(&metadata[start..end.min(metadata.len())]);
        }
        if end > metadata.len() {
            wire.extend_from_slice(
                &frame.payload[start.saturating_sub(metadata.len())..end - metadata.len()],
            );
        }
        header(&mut wire, FrameKind::Video);
        wire[7] = FRAME_FLAG_CHUNKED;
        if tagged {
            wire[7] |= FRAME_FLAG_MONITOR_TAGGED;
        }
        if index + 1 == count {
            wire[7] |= FRAME_FLAG_CHUNK_LAST;
        }
        result.push(wire);
    }
    Ok(result)
}

fn video_packet(bytes: &[u8], tagged: bool) -> Result<(FrameHeader, &[u8]), ProtocolError> {
    let (h, input) = split_with_flags(bytes, tagged)?;
    if h.kind != FrameKind::Video || bytes.len() != FRAME_HEADER_LEN + input.len() {
        return Err(invalid());
    }
    Ok((h, input))
}

struct Partial {
    sequence: u64,
    total: usize,
    decoder: codec::VideoDecoder,
    received: usize,
    chunks: usize,
}

/// One ordered TLS stream, one in-flight frame. Any error discards partial data.
pub struct FrameChunkAssembler {
    limit: usize,
    pending: Option<Partial>,
}

impl FrameChunkAssembler {
    pub fn new(max_assembled_bytes: usize) -> Self {
        Self {
            limit: max_assembled_bytes.min(MAX_ASSEMBLED_BYTES),
            pending: None,
        }
    }
    pub fn push_wire_frame(
        &mut self,
        wire_bytes: &[u8],
    ) -> Result<Option<EncodedFrame>, ProtocolError> {
        let pending = self.pending.take();
        let (h, input) = video_packet(wire_bytes, false)?;
        self.push_parts(pending, h, input, None)
    }

    fn push_parts(
        &mut self,
        pending: Option<Partial>,
        h: FrameHeader,
        mut input: &[u8],
        tag: Option<u32>,
    ) -> Result<Option<EncodedFrame>, ProtocolError> {
        if h.flags == 0 {
            if pending.is_some() {
                return Err(invalid());
            }
            check_len(input.len(), self.limit)?;
            return decode_video_payload(input).map(Some);
        }
        let envelope = if tag.is_some() {
            TAGGED_ENVELOPE
        } else {
            ENVELOPE
        };
        if input.len() <= envelope {
            return Err(ProtocolError::TruncatedFrame);
        }
        let sequence = input.get_u64();
        let offset = input.get_u32() as usize;
        let total = input.get_u32() as usize;
        if tag.is_some() {
            input.advance(4);
        }
        check_len(total, self.limit)?;
        let last = h.flags & FRAME_FLAG_CHUNK_LAST != 0;
        let end = offset.checked_add(input.len()).ok_or_else(invalid)?;
        if total < VIDEO_HEADER || end > total || last != (end == total) || (offset == 0 && last) {
            return Err(invalid());
        }
        let mut part = match pending {
            Some(part) => part,
            None => Partial {
                sequence,
                total,
                decoder: codec::VideoDecoder::new(total)?,
                received: 0,
                chunks: 0,
            },
        };
        if part.sequence != sequence
            || part.total != total
            || offset != part.received
            || part.chunks >= 65536
        {
            return Err(invalid());
        }
        part.chunks += 1;
        part.decoder.append(input)?;
        part.received = end;
        if !last {
            self.pending = Some(part);
            return Ok(None);
        }
        let frame = part.decoder.finish()?;
        if frame.sequence != sequence || tag.is_some_and(|id| frame.monitor_id != id) {
            return Err(invalid());
        }
        Ok(Some(frame))
    }
}

struct MonitorSlot {
    assembler: FrameChunkAssembler,
    last_sequence: Option<u64>,
    last_progress: Instant,
}

/// Negotiated video only. Keep a slot until explicit unsubscription so the
/// four-monitor limit also covers complete, unfragmented frames.
pub struct MultiMonitorChunkAssembler {
    limit: usize,
    slots: HashMap<u32, MonitorSlot>,
}

impl Default for MultiMonitorChunkAssembler {
    fn default() -> Self {
        Self::new(MAX_ASSEMBLED_BYTES)
    }
}

impl MultiMonitorChunkAssembler {
    pub fn new(max_assembled_bytes: usize) -> Self {
        Self {
            limit: max_assembled_bytes.min(MAX_ASSEMBLED_BYTES),
            slots: HashMap::new(),
        }
    }
    pub fn remove_monitor(&mut self, monitor_id: u32) {
        self.slots.remove(&monitor_id);
    }
    pub fn clear(&mut self) {
        self.slots.clear();
    }
    pub fn push_wire_frame(
        &mut self,
        wire_bytes: &[u8],
    ) -> Result<Option<EncodedFrame>, ProtocolError> {
        self.push_at(wire_bytes, Instant::now())
    }

    fn push_at(
        &mut self,
        wire_bytes: &[u8],
        now: Instant,
    ) -> Result<Option<EncodedFrame>, ProtocolError> {
        if self.slots.values().any(|s| {
            s.assembler.pending.is_some()
                && now.saturating_duration_since(s.last_progress) >= Duration::from_secs(5)
        }) {
            self.clear();
            return Err(ProtocolError::Serialization(
                "video assembly timed out".into(),
            ));
        }
        check_len(wire_bytes.len(), MAX_TAGGED_WIRE)?;
        let (h, input) = video_packet(wire_bytes, true)?;
        // An unfragmented frame contains its own ID at offset 8. Every
        // fragmented packet repeats it at offset 16, even for tiny pieces.
        let mut prefix = input;
        let tagged = h.flags != 0;
        if (tagged && prefix.len() <= TAGGED_ENVELOPE) || (!tagged && prefix.len() < VIDEO_HEADER) {
            return Err(ProtocolError::TruncatedFrame);
        }
        let sequence = prefix.get_u64();
        if tagged {
            prefix.advance(8);
        }
        let id = prefix.get_u32();
        if !self.slots.contains_key(&id) && self.slots.len() >= MAX_ACTIVE_MONITORS {
            return Err(invalid());
        }

        // Charge the declared body against the budget without allocating it.
        // Recomputing over <=4 entries also accounts for completion and errors.
        let other: usize = self
            .slots
            .iter()
            .filter(|(key, _)| **key != id)
            .filter_map(|(_, slot)| slot.assembler.pending.as_ref().map(|p| p.total))
            .sum();
        let remaining = self.limit.checked_sub(other).ok_or_else(invalid)?;
        let slot = self.slots.entry(id).or_insert_with(|| MonitorSlot {
            assembler: FrameChunkAssembler::new(remaining),
            last_sequence: None,
            last_progress: now,
        });
        if slot.last_sequence.is_some_and(|last| sequence <= last) {
            slot.assembler.pending = None;
            return Err(invalid());
        }
        let assembler = &mut slot.assembler;
        assembler.limit = remaining;
        let pending = assembler.pending.take();
        match assembler.push_parts(pending, h, input, Some(id)) {
            Ok(Some(frame)) => {
                slot.last_sequence = Some(frame.sequence);
                Ok(Some(frame))
            }
            Err(error) => {
                if slot.last_sequence.is_none() {
                    self.slots.remove(&id);
                }
                Err(error)
            }
            Ok(None) => {
                slot.last_progress = now;
                Ok(None)
            }
        }
    }
}

#[cfg(test)]
#[test]
fn tiny_tagged_chunk_does_not_allocate_the_declared_frame() {
    let max_rects = (MAX_ASSEMBLED_BYTES - VIDEO_HEADER) / codec::RECT_SIZE;
    for count in [0, max_rects] {
        let mut wire = vec![0; FRAME_HEADER_LEN];
        wire.put_u64(1);
        wire.put_u32(0);
        wire.put_u32(MAX_ASSEMBLED_BYTES as u32);
        wire.put_u32(7);
        wire.put_u64(1);
        wire.put_u32(7);
        wire.put_u32(1);
        wire.put_u32(1);
        wire.put_u64(0);
        wire.extend_from_slice(&[1, 1]);
        wire.put_u32(count as u32);
        wire.push(0);
        header(&mut wire, FrameKind::Video);
        wire[7] = FRAME_FLAG_CHUNKED | FRAME_FLAG_MONITOR_TAGGED;
        assert_eq!(wire.len(), 67);
        let mut multi = MultiMonitorChunkAssembler::default();
        assert!(multi.push_wire_frame(&wire).unwrap().is_none());
        let part = multi.slots[&7].assembler.pending.as_ref().unwrap();
        let (rects, payload) = part.decoder.capacities();
        assert!(rects <= 1024 && payload <= 256 * 1024);
    }
}

#[cfg(test)]
#[test]
fn stalled_monitor_releases_all_reservations() {
    let mut wire = vec![0; FRAME_HEADER_LEN];
    wire.put_u64(1);
    wire.put_u32(0);
    wire.put_u32(MAX_ASSEMBLED_BYTES as u32);
    wire.put_u32(1);
    wire.push(0);
    header(&mut wire, FrameKind::Video);
    wire[7] = FRAME_FLAG_CHUNKED | FRAME_FLAG_MONITOR_TAGGED;
    let mut multi = MultiMonitorChunkAssembler::default();
    let start = Instant::now();
    assert!(multi.push_at(&wire, start).unwrap().is_none());
    wire[28..32].copy_from_slice(&2u32.to_be_bytes());
    assert!(multi
        .push_at(&wire, start + Duration::from_secs(5))
        .is_err());
    assert!(multi.slots.is_empty());
    assert!(multi
        .push_at(&wire, start + Duration::from_secs(6))
        .unwrap()
        .is_none());
}
