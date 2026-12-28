use super::*;
use bytes::{Buf, BufMut};
use sha2::{Digest, Sha256};
use std::{
    fmt,
    time::{Duration, Instant},
};

const ENVELOPE: usize = 60;
const SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const ASSEMBLY_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, PartialEq, Eq)]
pub struct ClipboardImage {
    pub sequence: u64,
    pub width: u32,
    pub height: u32,
    pub png_bytes: Vec<u8>,
}

impl fmt::Debug for ClipboardImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClipboardImage")
            .field("sequence", &self.sequence)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("len", &self.png_bytes.len())
            .finish()
    }
}

fn invalid() -> ProtocolError {
    ProtocolError::Serialization("invalid clipboard image chunk".into())
}

fn validate(width: u32, height: u32, total: usize) -> Result<(), ProtocolError> {
    codec::check_len(total, MAX_CLIPBOARD_IMAGE_BYTES)?;
    if total < SIGNATURE.len()
        || !(1..=MAX_CLIPBOARD_IMAGE_DIM).contains(&width)
        || !(1..=MAX_CLIPBOARD_IMAGE_DIM).contains(&height)
        || u64::from(width) * u64::from(height) > MAX_CLIPBOARD_IMAGE_PIXELS
    {
        return Err(invalid());
    }
    Ok(())
}

fn split_clipboard_image_body(wire_bytes: &[u8]) -> Option<&[u8]> {
    let (h, body) = codec::split(wire_bytes).ok()?;
    (h.kind == FrameKind::Clipboard
        && h.flags == 0
        && wire_bytes.len() == FRAME_HEADER_LEN + body.len()
        && body.starts_with(&CLIPBOARD_IMAGE_MAGIC))
    .then_some(body)
}

// Classify a single framed packet. Malformed TCI1 bodies still belong to the
// binary decoder, never the JSON clipboard path.
pub fn is_clipboard_image_frame(wire_bytes: &[u8]) -> bool {
    split_clipboard_image_body(wire_bytes).is_some()
}

pub fn encode_clipboard_image_chunks(
    sequence: u64,
    width: u32,
    height: u32,
    png_bytes: &[u8],
) -> Result<Vec<Vec<u8>>, ProtocolError> {
    validate(width, height, png_bytes.len())?;
    if !png_bytes.starts_with(SIGNATURE) {
        return Err(invalid());
    }
    let digest = Sha256::digest(png_bytes);
    let chunks = png_bytes.chunks(CLIPBOARD_IMAGE_CHUNK_BYTES);
    let mut frames = Vec::with_capacity(chunks.len());
    for (index, data) in chunks.enumerate() {
        let mut wire = Vec::with_capacity(FRAME_HEADER_LEN + ENVELOPE + data.len());
        wire.resize(FRAME_HEADER_LEN, 0);
        wire.put_slice(&CLIPBOARD_IMAGE_MAGIC);
        wire.put_u64(sequence);
        wire.put_u32(width);
        wire.put_u32(height);
        wire.put_u32(png_bytes.len() as u32);
        wire.put_u32((index * CLIPBOARD_IMAGE_CHUNK_BYTES) as u32);
        wire.put_slice(&digest);
        wire.put_slice(data);
        codec::header(&mut wire, FrameKind::Clipboard);
        frames.push(wire);
    }
    Ok(frames)
}

struct Pending {
    started: Instant,
    image: ClipboardImage,
    total: usize,
    digest: [u8; 32],
}

/// Use one assembler per authenticated direction. Clear on disconnect.
#[derive(Default)]
pub struct ClipboardImageAssembler {
    pending: Option<Pending>,
}

impl ClipboardImageAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.pending = None;
    }

    pub fn push_wire_frame(
        &mut self,
        wire_bytes: &[u8],
    ) -> Result<Option<ClipboardImage>, ProtocolError> {
        self.push_at(wire_bytes, Instant::now())
    }

    fn push_at(
        &mut self,
        wire: &[u8],
        now: Instant,
    ) -> Result<Option<ClipboardImage>, ProtocolError> {
        // Any invalid continuation discards the partial image. The deadline
        // is fixed at the first fragment, independent of later traffic.
        let pending = self
            .pending
            .take()
            .filter(|p| now.duration_since(p.started) < ASSEMBLY_TIMEOUT);
        let Some(mut body) = split_clipboard_image_body(wire) else {
            return Err(invalid());
        };
        if body.len() <= ENVELOPE {
            return Err(invalid());
        }
        body.advance(CLIPBOARD_IMAGE_MAGIC.len());
        let sequence = body.get_u64();
        let width = body.get_u32();
        let height = body.get_u32();
        let total = body.get_u32() as usize;
        let offset = body.get_u32() as usize;
        let mut digest = [0; 32];
        body.copy_to_slice(&mut digest);
        validate(width, height, total)?;
        codec::check_len(body.len(), CLIPBOARD_IMAGE_CHUNK_BYTES)?;
        if offset.checked_add(body.len()).is_none_or(|end| end > total) {
            return Err(invalid());
        }

        let mut state = match pending {
            Some(p) if p.image.sequence == sequence => p,
            _ if offset == 0 => {
                let prefix = body.len().min(SIGNATURE.len());
                if body[..prefix] != SIGNATURE[..prefix] {
                    return Err(invalid());
                }
                let mut png_bytes = Vec::new();
                png_bytes.try_reserve_exact(total).map_err(|_| invalid())?;
                Pending {
                    started: now,
                    image: ClipboardImage {
                        sequence,
                        width,
                        height,
                        png_bytes,
                    },
                    total,
                    digest,
                }
            }
            _ => return Err(invalid()),
        };
        let image = &mut state.image;
        if image.png_bytes.len() != offset
            || image.width != width
            || image.height != height
            || state.total != total
            || state.digest != digest
        {
            return Err(invalid());
        }
        image.png_bytes.extend_from_slice(body);
        let prefix = image.png_bytes.len().min(SIGNATURE.len());
        if image.png_bytes[..prefix] != SIGNATURE[..prefix] {
            return Err(invalid());
        }
        if image.png_bytes.len() < total {
            self.pending = Some(state);
            return Ok(None);
        }
        if Sha256::digest(&image.png_bytes)[..] != digest {
            return Err(invalid());
        }
        Ok(Some(state.image))
    }
}

#[cfg(test)]
mod tests;
