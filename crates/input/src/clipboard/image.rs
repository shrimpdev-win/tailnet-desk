//! Bounded clipboard image conversions. No Win32 handles are held during codec work.
use super::{
    ClipboardImageData, ImageFormat, InputError, MAX_CLIPBOARD_DIB_BYTES,
    MAX_CLIPBOARD_IMAGE_BYTES, MAX_CLIPBOARD_IMAGE_DIM, MAX_CLIPBOARD_IMAGE_PIXELS,
};
use png::{BitDepth, ColorType, Compression, Decoder, Encoder, Limits, Transformations};
use std::io::{self, Cursor, Write};
use zeroize::{Zeroize, Zeroizing};

#[cfg(test)]
mod tests;

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const INFO: usize = 40;
const V4: usize = 108;
const V5: usize = 124;

fn invalid() -> InputError {
    InputError::Clipboard("invalid or unsupported clipboard image".into())
}

fn too_large() -> InputError {
    InputError::Clipboard("clipboard image exceeds size limit".into())
}

fn buffer(capacity: usize) -> Result<Vec<u8>, InputError> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(capacity)
        .map_err(|_| InputError::ClipboardMemory)?;
    Ok(bytes)
}

fn copy_bytes(source: &[u8]) -> Result<Vec<u8>, InputError> {
    let mut bytes = buffer(source.len())?;
    bytes.extend_from_slice(source);
    Ok(bytes)
}

/// Keep only the PNG stream or the validated DIB pixel array while the clipboard is unlocked.
pub(super) enum Snapshot {
    Png(Vec<u8>),
    Dib(Dib),
}

impl Snapshot {
    pub(super) fn copy(format: ImageFormat, bytes: &[u8]) -> Result<Self, InputError> {
        match format {
            ImageFormat::Png | ImageFormat::MimePng => {
                copy_bytes(complete_png_prefix(bytes)?).map(Self::Png)
            }
            ImageFormat::DibV5 | ImageFormat::Dib => copy_dib(bytes).map(Self::Dib),
        }
    }

    pub(super) fn decode(self) -> Result<ClipboardImageData, InputError> {
        match self {
            Self::Png(bytes) => verified_png(bytes),
            Self::Dib(dib) => PngBuffer::default().encode(dib),
        }
    }
}

fn rgba_len(width: u32, height: u32) -> Result<usize, InputError> {
    let pixels = u64::from(width) * u64::from(height);
    if !(1..=MAX_CLIPBOARD_IMAGE_DIM).contains(&width)
        || !(1..=MAX_CLIPBOARD_IMAGE_DIM).contains(&height)
        || pixels > MAX_CLIPBOARD_IMAGE_PIXELS
    {
        return Err(too_large());
    }
    Ok((pixels * 4) as usize)
}

#[cfg(test)]
struct Rgba {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

fn expand_to_rgba_in_place(pixels: &mut [u8], color_type: ColorType) -> Result<(), InputError> {
    if color_type == ColorType::Rgba {
        return Ok(());
    }
    let len = pixels.len();
    // Expand backwards in the output allocation so large RGB images need no second canvas.
    for i in (0..len / 4).rev() {
        let rgba = match color_type {
            ColorType::Rgb => [pixels[i * 3], pixels[i * 3 + 1], pixels[i * 3 + 2], 255],
            ColorType::Grayscale => [pixels[i], pixels[i], pixels[i], 255],
            ColorType::GrayscaleAlpha => [
                pixels[i * 2],
                pixels[i * 2],
                pixels[i * 2],
                pixels[i * 2 + 1],
            ],
            _ => return Err(invalid()),
        };
        pixels[i * 4..i * 4 + 4].copy_from_slice(&rgba);
    }
    Ok(())
}

fn rgba_to_bgrx_on_white(rgba: [u8; 4]) -> [u8; 4] {
    let a = u32::from(rgba[3]);
    let white = |v: u8| ((u32::from(v) * a + 255 * (255 - a) + 127) / 255) as u8;
    [white(rgba[2]), white(rgba[1]), white(rgba[0]), 255]
}

fn flip_rgba_to_bgrx_in_place(pixels: &mut [u8], width: usize, height: usize) {
    let stride = width * 4;
    let half = height / 2;
    let (top_half, rest) = pixels.split_at_mut(half * stride);
    let (middle, bottom_half) = rest.split_at_mut((height % 2) * stride);
    for (top_row, bot_row) in top_half
        .chunks_exact_mut(stride)
        .zip(bottom_half.chunks_exact_mut(stride).rev())
    {
        for (top_px, bot_px) in top_row
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(bot_row.as_chunks_mut::<4>().0.iter_mut())
        {
            let new_bot = rgba_to_bgrx_on_white(*top_px);
            let new_top = rgba_to_bgrx_on_white(*bot_px);
            *top_px = new_top;
            *bot_px = new_bot;
        }
    }
    for px in middle.as_chunks_mut::<4>().0.iter_mut() {
        *px = rgba_to_bgrx_on_white(*px);
    }
}

/// Returns the end of IEND as well, since GlobalSize may include allocation padding.
#[cfg(test)]
fn decode_png(bytes: &[u8]) -> Result<(Rgba, usize), InputError> {
    if bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return Err(too_large());
    }
    let mut cursor = Cursor::new(bytes);
    let mut decoder = Decoder::new_with_limits(
        &mut cursor,
        Limits {
            bytes: 64 * 1024 * 1024,
        },
    );
    decoder.ignore_checksums(false);
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_transformations(Transformations::normalize_to_color8());
    let header = decoder.read_header_info().map_err(|_| invalid())?;
    let (width, height) = (header.width, header.height);
    let len = rgba_len(width, height)?;
    let mut reader = decoder.read_info().map_err(|_| invalid())?;
    if reader.info().animation_control.is_some()
        || reader.output_buffer_size().is_none_or(|n| n > len)
    {
        return Err(invalid());
    }
    let mut pixels = buffer(len)?;
    pixels.resize(len, 0);
    let frame = reader.next_frame(&mut pixels).map_err(|_| invalid())?;
    reader.finish().map_err(|_| invalid())?;
    drop(reader);
    if (frame.width, frame.height, frame.bit_depth) != (width, height, BitDepth::Eight) {
        return Err(invalid());
    }
    expand_to_rgba_in_place(&mut pixels, frame.color_type)?;
    Ok((
        Rgba {
            width,
            height,
            pixels,
        },
        cursor.position() as usize,
    ))
}

/// Check the dimensions and locate IEND before copying any allocation padding.
/// Full codec and CRC checks run after unlock.
fn complete_png_prefix(bytes: &[u8]) -> Result<&[u8], InputError> {
    let mut rest = bytes
        .strip_prefix(b"\x89PNG\r\n\x1a\n")
        .ok_or_else(invalid)?;
    let (width, header) = rest
        .strip_prefix(b"\0\0\0\rIHDR")
        .and_then(|data| data.split_first_chunk::<4>())
        .ok_or_else(invalid)?;
    let height = header.first_chunk::<4>().ok_or_else(invalid)?;
    rgba_len(u32::from_be_bytes(*width), u32::from_be_bytes(*height))?;
    loop {
        let (length, chunk) = rest.split_first_chunk::<4>().ok_or_else(invalid)?;
        let (kind, data) = chunk.split_first_chunk::<4>().ok_or_else(invalid)?;
        let len = u32::from_be_bytes(*length) as usize;
        rest = data
            .get(len..)
            .and_then(|crc| crc.get(4..))
            .ok_or_else(invalid)?;
        if kind == b"IEND" {
            if len != 0 {
                return Err(invalid());
            }
            return Ok(&bytes[..bytes.len() - rest.len()]);
        }
    }
}

/// Validate a clipboard PNG stream without allocating a full decoded frame canvas,
/// then trim any trailing HGLOBAL allocation padding after IEND.
pub(super) fn verified_png(bytes: Vec<u8>) -> Result<ClipboardImageData, InputError> {
    let mut bytes = Zeroizing::new(bytes);
    if bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return Err(too_large());
    }
    let mut cursor = Cursor::new(bytes.as_slice());
    let (width, height) = {
        let mut decoder = Decoder::new_with_limits(
            &mut cursor,
            Limits {
                bytes: 64 * 1024 * 1024,
            },
        );
        decoder.ignore_checksums(false);
        decoder.set_ignore_text_chunk(true);
        decoder.set_ignore_iccp_chunk(true);
        decoder.set_transformations(Transformations::normalize_to_color8());
        let header = decoder.read_header_info().map_err(|_| invalid())?;
        let (width, height) = (header.width, header.height);
        let len = rgba_len(width, height)?;
        let mut reader = decoder.read_info().map_err(|_| invalid())?;
        if reader.info().animation_control.is_some()
            || reader.output_buffer_size().is_none_or(|n| n > len)
        {
            return Err(invalid());
        }
        let (color_type, bit_depth) = reader.output_color_type();
        if bit_depth != BitDepth::Eight
            || !matches!(
                color_type,
                ColorType::Rgba | ColorType::Rgb | ColorType::Grayscale | ColorType::GrayscaleAlpha
            )
        {
            return Err(invalid());
        }
        while reader
            .next_interlaced_row()
            .map_err(|_| invalid())?
            .is_some()
        {}
        reader.finish().map_err(|_| invalid())?;
        (width, height)
    };
    let end = cursor.position() as usize;
    bytes[end..].zeroize();
    bytes.truncate(end);
    Ok(ClipboardImageData {
        width,
        height,
        png_bytes: std::mem::take(&mut *bytes),
    })
}

/// Decode a PNG and write its bottom-up BGRX DIB directly into a caller-allocated buffer
/// (e.g. a locked HGLOBAL) in-place, avoiding duplicate full-image intermediate buffers.
pub(super) fn write_png_as_dib<T>(
    bytes: &[u8],
    create_buffer: impl FnOnce(
        usize,
        &mut dyn FnMut(&mut [u8]) -> Result<(), InputError>,
    ) -> Result<T, InputError>,
) -> Result<(u32, u32, T), InputError> {
    if bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return Err(too_large());
    }
    if complete_png_prefix(bytes)?.len() != bytes.len() {
        return Err(invalid());
    }
    let mut cursor = Cursor::new(bytes);
    let (width, height, output) = {
        let mut decoder = Decoder::new_with_limits(
            &mut cursor,
            Limits {
                bytes: 64 * 1024 * 1024,
            },
        );
        decoder.ignore_checksums(false);
        decoder.set_ignore_text_chunk(true);
        decoder.set_ignore_iccp_chunk(true);
        decoder.set_transformations(Transformations::normalize_to_color8());
        let header = decoder.read_header_info().map_err(|_| invalid())?;
        let (width, height) = (header.width, header.height);
        let len = rgba_len(width, height)?;
        let reader = decoder.read_info().map_err(|_| invalid())?;
        if reader.info().animation_control.is_some()
            || reader.output_buffer_size().is_none_or(|n| n > len)
        {
            return Err(invalid());
        }
        let mut reader = Some(reader);
        let output = create_buffer(INFO + len, &mut |dib| {
            if dib.len() != INFO + len {
                return Err(invalid());
            }
            let mut reader = reader.take().ok_or_else(invalid)?;
            dib[..INFO].fill(0);
            dib[..4].copy_from_slice(&(INFO as u32).to_le_bytes());
            dib[4..8].copy_from_slice(&width.to_le_bytes());
            dib[8..12].copy_from_slice(&height.to_le_bytes());
            dib[12..14].copy_from_slice(&1u16.to_le_bytes());
            dib[14..16].copy_from_slice(&32u16.to_le_bytes());
            dib[20..24].copy_from_slice(&(len as u32).to_le_bytes());
            let frame = reader.next_frame(&mut dib[INFO..]).map_err(|_| invalid())?;
            reader.finish().map_err(|_| invalid())?;
            if (frame.width, frame.height, frame.bit_depth) != (width, height, BitDepth::Eight) {
                return Err(invalid());
            }
            expand_to_rgba_in_place(&mut dib[INFO..], frame.color_type)?;
            flip_rgba_to_bgrx_in_place(&mut dib[INFO..], width as usize, height as usize);
            Ok(())
        })?;
        if reader.is_some() {
            return Err(invalid());
        }
        (width, height, output)
    };
    if cursor.position() as usize != bytes.len() {
        return Err(invalid());
    }
    Ok((width, height, output))
}

#[cfg(test)]
pub(super) fn png_to_dib(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), InputError> {
    write_png_as_dib(bytes, |len, fill| {
        let mut dib = buffer(len)?;
        dib.resize(len, 0);
        fill(&mut dib)?;
        Ok(dib)
    })
}

#[derive(Clone, Copy)]
struct Channel {
    shift: u32,
    max: u32,
}

impl Channel {
    fn parse(mask: u32, used: &mut u32) -> Result<Self, InputError> {
        if mask == 0 || mask & *used != 0 {
            return Err(invalid());
        }
        let shift = mask.trailing_zeros();
        let max = mask >> shift;
        if max & max.wrapping_add(1) != 0 {
            return Err(invalid());
        }
        *used |= mask;
        Ok(Self { shift, max })
    }

    fn extract(self, value: u32) -> u8 {
        let component = u64::from((value >> self.shift) & self.max);
        let max = u64::from(self.max);
        ((component * 255 + max / 2) / max) as u8
    }
}

pub(super) struct Dib {
    width: u32,
    height: u32,
    top_down: bool,
    pixel_bytes: usize,
    stride: usize,
    masks: Option<([Channel; 3], Option<Channel>)>,
    bits: Vec<u8>,
}

fn copy_dib(bytes: &[u8]) -> Result<Dib, InputError> {
    if bytes.len() > MAX_CLIPBOARD_DIB_BYTES {
        return Err(too_large());
    }
    if bytes.len() < INFO {
        return Err(invalid());
    }
    // Each field below is in the checked base header, extended header or external mask table.
    let word = |n: usize| u16::from_le_bytes([bytes[n], bytes[n + 1]]);
    let dword = |n: usize| u32::from_le_bytes([bytes[n], bytes[n + 1], bytes[n + 2], bytes[n + 3]]);
    let header = dword(0) as usize;
    let width = dword(4) as i32;
    let signed_height = dword(8) as i32;
    let height = signed_height.checked_abs().ok_or_else(invalid)? as u32;
    if !matches!(header, INFO | V4 | V5)
        || header > bytes.len()
        || word(12) != 1
        || width <= 0
        || height == 0
    {
        return Err(invalid());
    }
    let width = width as u32;
    rgba_len(width, height)?;
    let bpp = word(14);
    let compression = dword(16);
    if !matches!((bpp, compression), (24 | 32, BI_RGB) | (32, BI_BITFIELDS)) {
        return Err(invalid());
    }
    let external = header == INFO && compression == BI_BITFIELDS;
    let table = header + if external { 12 } else { 0 };
    let palette_bytes = (dword(32) as usize).checked_mul(4).ok_or_else(invalid)?;
    let offset = table.checked_add(palette_bytes).ok_or_else(invalid)?;
    // Dimensions and bit depth are already capped, including on 32-bit targets.
    let pixel_bytes = usize::from(bpp / 8);
    let row = width as usize * pixel_bytes;
    let stride = (row + 3) & !3;
    let size = stride * height as usize;
    let declared = dword(20) as usize;
    // Windows can synthesize a V5 DIB from a clipboard bitmap by copying the
    // old three DWORD masks after the extended header as well as into it.
    // Treat those 12 bytes as masks only for this exact packed layout: the
    // first three *real* pixels can also be red, green and blue.
    let repeated_masks = header == V5
        && compression == BI_BITFIELDS
        && signed_height > 0
        && palette_bytes == 0
        && dword(52) == 0
        && dword(112) == 0
        && dword(116) == 0
        && declared == size
        && bytes.len() == V5 + 12 + size
        && bytes[V5..V5 + 12] == bytes[40..52];
    let offset = if repeated_masks { V5 + 12 } else { offset };
    let end = offset.checked_add(size).ok_or_else(invalid)?;
    let bits = bytes.get(offset..end).ok_or_else(invalid)?;
    if declared != 0 && (declared < size || declared > bytes.len() - offset) {
        return Err(invalid());
    }
    if header == V5 && dword(116) != 0 {
        // Packed DIB profiles follow the pixels. Never dereference linked profile names.
        let profile = dword(112) as usize;
        if profile < end
            || profile
                .checked_add(dword(116) as usize)
                .is_none_or(|n| n > bytes.len())
        {
            return Err(invalid());
        }
    }
    let masks = if compression == BI_BITFIELDS {
        let mut used = 0;
        let rgb = [
            Channel::parse(dword(40), &mut used)?,
            Channel::parse(dword(44), &mut used)?,
            Channel::parse(dword(48), &mut used)?,
        ];
        let alpha = if header >= V4 && dword(52) != 0 {
            Some(Channel::parse(dword(52), &mut used)?)
        } else {
            None
        };
        Some((rgb, alpha))
    } else {
        None
    };
    Ok(Dib {
        width,
        height,
        top_down: signed_height < 0,
        pixel_bytes,
        stride,
        masks,
        bits: copy_bytes(bits)?,
    })
}

impl Dib {
    // GDI captures can declare alpha and leave every alpha byte at zero. Treat those
    // as opaque, but retain transparency even if it begins on the last scanline.
    fn alpha(&self) -> Option<Channel> {
        let (_, alpha) = self.masks?;
        let alpha = alpha?;
        let mut all_opaque = true;
        let mut any_alpha = false;
        // Only 32-bit bitfields can carry alpha, so there is no row padding.
        for px in self.bits.as_chunks::<4>().0 {
            let a = alpha.extract(u32::from_le_bytes(*px));
            all_opaque &= a == 255;
            any_alpha |= a != 0;
            if !all_opaque && any_alpha {
                return Some(alpha);
            }
        }
        None
    }

    // Stream one row at a time rather than retaining a second 48–64 MiB canvas.
    fn write_rows(&self, alpha: Option<Channel>, out: &mut impl Write) -> Result<(), InputError> {
        let width = self.width as usize;
        let height = self.height as usize;
        let mut line = buffer(width * if alpha.is_some() { 4 } else { 3 })?;
        for y in 0..height {
            let src_y = if self.top_down { y } else { height - 1 - y };
            let start = src_y * self.stride;
            let row = &self.bits[start..start + width * self.pixel_bytes];
            line.clear();
            for px in row.chunks_exact(self.pixel_bytes) {
                if let Some(([red, green, blue], _)) = self.masks {
                    let value = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
                    line.extend_from_slice(&[
                        red.extract(value),
                        green.extract(value),
                        blue.extract(value),
                    ]);
                    if let Some(alpha) = alpha {
                        line.push(alpha.extract(value));
                    }
                } else {
                    line.extend_from_slice(&[px[2], px[1], px[0]]);
                }
            }
            out.write_all(&line).map_err(|error| match error.kind() {
                io::ErrorKind::OutOfMemory => InputError::ClipboardMemory,
                _ => too_large(),
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
fn decode_dib(bytes: &[u8]) -> Result<Rgba, InputError> {
    let dib = copy_dib(bytes)?;
    let len = rgba_len(dib.width, dib.height)?;
    let mut pixels = buffer(len)?;
    let alpha = dib.alpha();
    dib.write_rows(alpha, &mut pixels)?;
    if alpha.is_none() {
        pixels.resize(len, 255);
        expand_to_rgba_in_place(&mut pixels, ColorType::Rgb)?;
    }
    Ok(Rgba {
        width: dib.width,
        height: dib.height,
        pixels,
    })
}

// Bound the compressed output as it is produced, even for high-entropy input.
#[derive(Default)]
struct PngBuffer {
    bytes: Vec<u8>,
    // The encoder wraps sink errors, including those while finishing the last chunk.
    allocation_failed: bool,
}

impl PngBuffer {
    fn grow_to(&mut self, target: usize) -> io::Result<()> {
        self.bytes
            .try_reserve_exact(target - self.bytes.len())
            .map_err(|_| {
                self.allocation_failed = true;
                io::ErrorKind::OutOfMemory.into()
            })
    }

    fn encode(mut self, dib: Dib) -> Result<ClipboardImageData, InputError> {
        let (width, height) = (dib.width, dib.height);
        let result = encode_dib(dib, &mut self);
        if self.allocation_failed {
            return Err(InputError::ClipboardMemory);
        }
        result?;
        Ok(ClipboardImageData {
            width,
            height,
            png_bytes: self.bytes,
        })
    }
}

impl Write for PngBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.allocation_failed {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        if bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES - self.bytes.len() {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let needed = self.bytes.len() + bytes.len();
        if needed > self.bytes.capacity() {
            // Amortize small encoder writes without doubling past the wire limit.
            let target = (self.bytes.capacity() * 2).clamp(needed, MAX_CLIPBOARD_IMAGE_BYTES);
            self.grow_to(target)?;
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
pub(super) fn dib_to_png(bytes: &[u8]) -> Result<ClipboardImageData, InputError> {
    Snapshot::copy(ImageFormat::Dib, bytes)?.decode()
}

fn encode_dib(dib: Dib, output: &mut PngBuffer) -> Result<(), InputError> {
    let alpha = dib.alpha();
    let color = if alpha.is_some() {
        ColorType::Rgba
    } else {
        ColorType::Rgb
    };
    let mut encoder = Encoder::new(output, dib.width, dib.height);
    encoder.set_color(color);
    encoder.set_depth(BitDepth::Eight);
    encoder.set_compression(Compression::Fast);
    let mut writer = encoder.write_header().map_err(|_| invalid())?;
    let mut stream = writer.stream_writer().map_err(|_| invalid())?;
    dib.write_rows(alpha, &mut stream)?;
    drop(dib);
    stream.finish().map_err(|_| too_large())?;
    writer.finish().map_err(|_| too_large())
}
