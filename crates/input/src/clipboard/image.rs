//! Bounded clipboard image conversions. No Win32 handles are held during codec work.
use super::{
    ClipboardImageData, InputError, MAX_CLIPBOARD_DIB_BYTES, MAX_CLIPBOARD_IMAGE_BYTES,
    MAX_CLIPBOARD_IMAGE_DIM, MAX_CLIPBOARD_IMAGE_PIXELS,
};
use png::{BitDepth, ColorType, Decoder, Encoder, Limits, Transformations};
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

struct Rgba {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

/// Returns the end of IEND as well, since GlobalSize may include allocation padding.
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
    // Expand backwards in the output allocation so large RGB images need no second canvas.
    if frame.color_type != ColorType::Rgba {
        for i in (0..len / 4).rev() {
            let rgba = match frame.color_type {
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
    }
    Ok((
        Rgba {
            width,
            height,
            pixels,
        },
        cursor.position() as usize,
    ))
}

pub(super) fn verified_png(mut bytes: Vec<u8>) -> Result<ClipboardImageData, InputError> {
    let (image, end) = decode_png(&bytes)?;
    bytes.truncate(end);
    Ok(ClipboardImageData {
        width: image.width,
        height: image.height,
        png_bytes: bytes,
    })
}

pub(super) fn png_to_dib(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), InputError> {
    let (image, end) = decode_png(bytes)?;
    if end != bytes.len() {
        return Err(invalid());
    }
    let Rgba {
        width,
        height,
        pixels,
    } = image;
    let mut dib = vec![0; INFO + pixels.len()];
    dib[..4].copy_from_slice(&(INFO as u32).to_le_bytes());
    dib[4..8].copy_from_slice(&width.to_le_bytes());
    dib[8..12].copy_from_slice(&height.to_le_bytes());
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&32u16.to_le_bytes());
    dib[20..24].copy_from_slice(&(pixels.len() as u32).to_le_bytes());
    let stride = width as usize * 4;
    for (src, dst) in pixels
        .chunks_exact(stride)
        .rev()
        .zip(dib[INFO..].chunks_exact_mut(stride))
    {
        for (rgba, bgrx) in src
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst.as_chunks_mut::<4>().0)
        {
            let a = u32::from(rgba[3]);
            let white = |v: u8| ((u32::from(v) * a + 255 * (255 - a) + 127) / 255) as u8;
            bgrx.copy_from_slice(&[white(rgba[2]), white(rgba[1]), white(rgba[0]), 255]);
        }
    }
    Ok((width, height, dib))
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

fn decode_dib(bytes: &[u8]) -> Result<Rgba, InputError> {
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
    let mut pixels = Vec::with_capacity(len);
    for y in 0..height as usize {
        let src_y = if signed_height < 0 {
            y
        } else {
            height as usize - 1 - y
        };
        let start = src_y * stride;
        for px in bits[start..start + row].chunks_exact(pixel_bytes) {
            let rgba = if let Some(([red, green, blue], alpha)) = masks {
                let value = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
                [
                    red.extract(value),
                    green.extract(value),
                    blue.extract(value),
                    alpha.map_or(255, |a| a.extract(value)),
                ]
            } else {
                [px[2], px[1], px[0], 255]
            };
            pixels.extend_from_slice(&rgba);
        }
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
    let Rgba {
        width,
        height,
        pixels,
    } = decode_dib(bytes)?;
    let mut output = PngBuffer::default();
    let mut encoder = Encoder::new(&mut output, width, height);
    encoder.set_color(ColorType::Rgba);
    encoder.set_depth(BitDepth::Eight);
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
