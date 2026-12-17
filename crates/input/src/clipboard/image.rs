//! Bounded clipboard image conversions. No Win32 handles are held during codec work.
use super::{
    ClipboardImageData, InputError, MAX_CLIPBOARD_DIB_BYTES, MAX_CLIPBOARD_IMAGE_BYTES,
    MAX_CLIPBOARD_IMAGE_DIM, MAX_CLIPBOARD_IMAGE_PIXELS,
};
use png::{BitDepth, ColorType, Compression, Decoder, Encoder, Limits, Transformations};
use std::io::{self, Cursor, Write};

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
    let mut pixels = vec![0; len];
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

/// Validate a clipboard PNG stream without allocating a full decoded frame canvas,
/// then trim any trailing HGLOBAL allocation padding after IEND.
pub(super) fn verified_png(mut bytes: Vec<u8>) -> Result<ClipboardImageData, InputError> {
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
    bytes.truncate(end);
    Ok(ClipboardImageData {
        width,
        height,
        png_bytes: bytes,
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
        let mut dib = vec![0; len];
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

struct DecodedDib {
    width: u32,
    height: u32,
    color: ColorType,
    pixels: Vec<u8>,
}

fn decode_dib_pixels(bytes: &[u8]) -> Result<DecodedDib, InputError> {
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
    let len = rgba_len(width, height)?;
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
    let end = offset.checked_add(size).ok_or_else(invalid)?;
    let bits = bytes.get(offset..end).ok_or_else(invalid)?;
    let declared = dword(20) as usize;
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
    let pixel_count = (width as usize) * (height as usize);
    if let Some(([red, green, blue], Some(alpha))) = masks {
        let mut pixels = Vec::with_capacity(len);
        let mut all_opaque = true;
        for y in 0..height as usize {
            let src_y = if signed_height < 0 {
                y
            } else {
                height as usize - 1 - y
            };
            let start = src_y * stride;
            for px in bits[start..start + row].chunks_exact(pixel_bytes) {
                let value = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
                let a = alpha.extract(value);
                all_opaque &= a == 255;
                pixels.extend_from_slice(&[
                    red.extract(value),
                    green.extract(value),
                    blue.extract(value),
                    a,
                ]);
            }
        }
        let color = if all_opaque {
            for i in 0..pixel_count {
                pixels[i * 3] = pixels[i * 4];
                pixels[i * 3 + 1] = pixels[i * 4 + 1];
                pixels[i * 3 + 2] = pixels[i * 4 + 2];
            }
            pixels.truncate(pixel_count * 3);
            ColorType::Rgb
        } else {
            ColorType::Rgba
        };
        return Ok(DecodedDib {
            width,
            height,
            color,
            pixels,
        });
    }

    // No alpha channel: decode directly into compact 3-byte RGB for faster, smaller PNG output.
    let mut pixels = Vec::with_capacity(pixel_count * 3);
    for y in 0..height as usize {
        let src_y = if signed_height < 0 {
            y
        } else {
            height as usize - 1 - y
        };
        let start = src_y * stride;
        for px in bits[start..start + row].chunks_exact(pixel_bytes) {
            let rgb = if let Some(([red, green, blue], None)) = masks {
                let value = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
                [
                    red.extract(value),
                    green.extract(value),
                    blue.extract(value),
                ]
            } else {
                [px[2], px[1], px[0]]
            };
            pixels.extend_from_slice(&rgb);
        }
    }
    Ok(DecodedDib {
        width,
        height,
        color: ColorType::Rgb,
        pixels,
    })
}

#[cfg(test)]
fn decode_dib(bytes: &[u8]) -> Result<Rgba, InputError> {
    let DecodedDib {
        width,
        height,
        color,
        mut pixels,
    } = decode_dib_pixels(bytes)?;
    if color == ColorType::Rgb {
        let count = (width as usize) * (height as usize);
        pixels.resize(count * 4, 255);
        expand_to_rgba_in_place(&mut pixels, ColorType::Rgb)?;
    }
    Ok(Rgba {
        width,
        height,
        pixels,
    })
}

// Bound the compressed output as it is produced, even for high-entropy input.
#[derive(Default)]
struct PngBuffer(Vec<u8>);
impl Write for PngBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES - self.0.len() {
            return Err(io::Error::other("PNG size limit exceeded"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn dib_to_png(bytes: &[u8]) -> Result<ClipboardImageData, InputError> {
    let DecodedDib {
        width,
        height,
        color,
        pixels,
    } = decode_dib_pixels(bytes)?;
    let mut output = PngBuffer::default();
    let mut encoder = Encoder::new(&mut output, width, height);
    encoder.set_color(color);
    encoder.set_depth(BitDepth::Eight);
    encoder.set_compression(Compression::Fast);
    let mut writer = encoder.write_header().map_err(|_| invalid())?;
    let mut stream = writer.stream_writer().map_err(|_| invalid())?;
    stream.write_all(&pixels).map_err(|_| too_large())?;
    stream.finish().map_err(|_| too_large())?;
    writer.finish().map_err(|_| too_large())?;
    Ok(ClipboardImageData {
        width,
        height,
        png_bytes: output.0,
    })
}
