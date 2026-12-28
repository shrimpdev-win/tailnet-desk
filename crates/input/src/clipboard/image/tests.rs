use super::*;

fn dib(header: usize, width: i32, height: i32, bpp: u16, compression: u32, bits: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0; header];
    bytes[0..4].copy_from_slice(&(header as u32).to_le_bytes());
    bytes[4..8].copy_from_slice(&width.to_le_bytes());
    bytes[8..12].copy_from_slice(&height.to_le_bytes());
    bytes[12..14].copy_from_slice(&1u16.to_le_bytes());
    bytes[14..16].copy_from_slice(&bpp.to_le_bytes());
    bytes[16..20].copy_from_slice(&compression.to_le_bytes());
    bytes.extend_from_slice(bits);
    bytes
}

fn png_sample(color: ColorType, depth: BitDepth, width: u32, height: u32, data: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = Encoder::new(&mut bytes, width, height);
    encoder.set_color(color);
    encoder.set_depth(depth);
    if color == ColorType::Indexed {
        encoder.set_palette(vec![55, 66, 77, 99, 88, 77]);
        encoder.set_trns(vec![100, 0]);
    }
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(data).unwrap();
    writer.finish().unwrap();
    bytes
}

#[test]
fn bottom_up_rgb24_ignores_row_padding() {
    let data = dib(INFO, 1, 2, 24, BI_RGB, &[3, 2, 1, 77, 6, 5, 4, 88]);
    let decoded = decode_dib(&data).unwrap();
    assert_eq!((decoded.width, decoded.height), (1, 2));
    assert_eq!(decoded.pixels, [4, 5, 6, 255, 1, 2, 3, 255]);
    let png = dib_to_png(&data).unwrap();
    assert_eq!(decode_png(&png.png_bytes).unwrap().0.pixels, decoded.pixels);
}

#[test]
fn top_down_bgrx_is_opaque_even_for_zero_reserved_bytes() {
    let data = dib(INFO, 1, -2, 32, BI_RGB, &[3, 2, 1, 0, 6, 5, 4, 9]);
    assert_eq!(
        decode_dib(&data).unwrap().pixels,
        [1, 2, 3, 255, 4, 5, 6, 255]
    );
}

fn masked_dib(header: usize, masks: &[u32], pixel: u32) -> Vec<u8> {
    let mut bytes = dib(header, 1, -1, 32, BI_BITFIELDS, &[]);
    if header == INFO {
        bytes.resize(INFO + 12, 0);
    }
    for (offset, mask) in (40..).step_by(4).zip(masks) {
        bytes[offset..offset + 4].copy_from_slice(&mask.to_le_bytes());
    }
    bytes.extend_from_slice(&pixel.to_le_bytes());
    bytes
}

#[test]
fn embedded_masks_preserve_rgba_and_external_masks_scale_channels() {
    for header in [V4, V5] {
        let data = masked_dib(header, &[0xff, 0xff00, 0xff0000, 0xff000000], 0x80112233);
        let png = dib_to_png(&data).unwrap();
        assert_eq!(
            decode_png(&png.png_bytes).unwrap().0.pixels,
            [0x33, 0x22, 0x11, 0x80]
        );
    }
    let data = masked_dib(
        INFO,
        &[0x3ff00000, 0xffc00, 0x3ff],
        (1023 << 20) | (512 << 10),
    );
    assert_eq!(decode_dib(&data).unwrap().pixels, [255, 128, 0, 255]);
}

fn windows_bitmap_v5(duplicate: bool) -> Vec<u8> {
    let mut data = dib(V5, 4, 2, 32, BI_BITFIELDS, &[]);
    data[20..24].copy_from_slice(&32u32.to_le_bytes());
    for (at, mask) in [(40, 0xff0000u32), (44, 0xff00), (48, 0xff)] {
        data[at..at + 4].copy_from_slice(&mask.to_le_bytes());
    }
    if duplicate {
        data.extend_from_within(40..52);
    }
    // The bottom row really does begin with the three mask values.
    data.extend_from_within(40..52);
    data.extend_from_slice(&[83, 168, 220, 255]);
    data.extend_from_slice(&[172, 87, 35, 255, 1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255]);
    data
}

#[test]
fn clipboard_bitmap_v5_with_or_without_repeated_masks_keeps_every_pixel() {
    for duplicate in [true, false] {
        let png = dib_to_png(&windows_bitmap_v5(duplicate)).unwrap();
        assert_eq!(
            decode_png(&png.png_bytes).unwrap().0.pixels,
            [
                35, 87, 172, 255, 3, 2, 1, 255, 6, 5, 4, 255, 9, 8, 7, 255, 255, 0, 0, 255, 0, 255,
                0, 255, 0, 0, 255, 255, 220, 168, 83, 255,
            ]
        );
    }
}

#[test]
fn native_v5_with_alpha_or_an_embedded_profile_keeps_mask_colored_pixels() {
    let mut data = windows_bitmap_v5(false);
    let end = data.len() as u32;
    data.extend_from_slice(&[0; 12]);
    data[52..56].copy_from_slice(&0xff000000u32.to_le_bytes());
    let pixels = decode_dib(&data).unwrap().pixels;
    assert_eq!(&pixels[..4], &[35, 87, 172, 255]);
    assert_eq!(&pixels[16..20], &[255, 0, 0, 0]);
    data[52..56].fill(0);
    data[112..116].copy_from_slice(&end.to_le_bytes());
    data[116..120].copy_from_slice(&12u32.to_le_bytes());
    let pixels = decode_dib(&data).unwrap().pixels;
    assert_eq!(&pixels[..4], &[35, 87, 172, 255]);
    assert_eq!(&pixels[16..20], &[255, 0, 0, 255]);
}

#[test]
fn dib_rejects_truncation_overflow_bad_masks_and_invalid_metadata() {
    let valid = masked_dib(INFO, &[0xff, 0xff00, 0xff0000], 0);
    for len in 0..valid.len() {
        assert!(decode_dib(&valid[..len]).is_err());
    }
    for (width, height) in [
        (0, 1),
        (-1, 1),
        (1, 0),
        (1, i32::MIN),
        (i32::MAX, 1),
        (8192, 8192),
    ] {
        assert!(decode_dib(&dib(INFO, width, height, 32, BI_RGB, &[0; 4])).is_err());
    }
    for (bpp, mode) in [(24, BI_BITFIELDS), (16, BI_RGB), (32, 1), (0, BI_RGB)] {
        assert!(decode_dib(&dib(INFO, 1, -1, bpp, mode, &[0; 16])).is_err());
    }
    for (offset, value) in [
        (0, 39u32),
        (0, 125),
        (12, 0),
        (20, 3),
        (20, u32::MAX),
        (32, u32::MAX),
    ] {
        let mut data = dib(INFO, 1, 1, 32, BI_RGB, &[0; 4]);
        data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        assert!(decode_dib(&data).is_err());
    }
    for masks in [[0, 2, 4, 8], [3, 2, 4, 8], [5, 2, 8, 0], [1, 2, 4, 1]] {
        assert!(decode_dib(&masked_dib(V5, &masks, 0)).is_err());
    }
    let mut profile = dib(V5, 1, 1, 32, BI_RGB, &[0; 4]);
    profile[116..120].copy_from_slice(&4u32.to_le_bytes());
    assert!(decode_dib(&profile).is_err());
}

#[test]
fn opaque_png_dib_png_roundtrip_preserves_every_pixel() {
    let expected = [1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255];
    let bytes = png_sample(ColorType::Rgba, BitDepth::Eight, 2, 2, &expected);
    let (w, h, data) = png_to_dib(&bytes).unwrap();
    assert_eq!((w, h), (2, 2));
    assert_eq!(data.len(), INFO + 16);
    assert_eq!(&data[INFO..INFO + 4], &[9, 8, 7, 255]);
    assert_eq!(decode_dib(&data).unwrap().pixels, expected);
    let result = dib_to_png(&data).unwrap();
    assert_eq!((result.width, result.height), (w, h));
    assert_eq!(decode_png(&result.png_bytes).unwrap().0.pixels, expected);
}

#[test]
fn wide_dib_preserves_alpha_across_rows_without_copying_the_profile() {
    let width = MAX_CLIPBOARD_IMAGE_DIM as usize;
    let mut data = dib(V5, width as i32, 2, 32, BI_BITFIELDS, &[]);
    for (offset, mask) in (40..)
        .step_by(4)
        .zip([0xffu32, 0xff00, 0xff0000, 0xff000000])
    {
        data[offset..offset + 4].copy_from_slice(&mask.to_le_bytes());
    }
    data.resize(V5 + 2 * width * 4, 0);
    data[V5..V5 + 4].copy_from_slice(&[1, 2, 3, 0]);
    let end = data.len();
    data[end - 4..].copy_from_slice(&[4, 5, 6, 255]);
    data[112..116].copy_from_slice(&(end as u32).to_le_bytes());
    data[116..120].copy_from_slice(&65536u32.to_le_bytes());
    data.resize(end + 65536, 0);
    let snapshot = Snapshot::copy(ImageFormat::DibV5, &data).unwrap();
    let Snapshot::Dib(copied) = &snapshot else {
        unreachable!()
    };
    assert_eq!(copied.bits.len(), 2 * width * 4);
    let png = snapshot.decode().unwrap();
    let pixels = decode_png(&png.png_bytes).unwrap().0.pixels;
    assert_eq!(
        &pixels[width * 4 - 4..width * 4 + 4],
        &[4, 5, 6, 255, 1, 2, 3, 0]
    );
}

#[test]
fn png_preparation_rejects_bad_sizes_and_recovers_after_allocation_failure() {
    let png = png_sample(ColorType::Rgb, BitDepth::Eight, 1, 1, &[1, 2, 3]);
    let mut huge = png.clone();
    huge[16..20].copy_from_slice(&MAX_CLIPBOARD_IMAGE_DIM.to_be_bytes());
    huge[20..24].copy_from_slice(&MAX_CLIPBOARD_IMAGE_DIM.to_be_bytes());
    assert!(Snapshot::copy(ImageFormat::Png, &huge).is_err());
    assert!(write_png_as_dib::<()>(&png[..png.len() - 1], |_, _| {
        panic!("truncated PNG reached the DIB allocator")
    })
    .is_err());

    let failed = write_png_as_dib(&png, |_, _| buffer(usize::MAX));
    assert!(matches!(failed, Err(InputError::ClipboardMemory)));
    let (_, _, dib) = png_to_dib(&png).unwrap();
    let mut output = PngBuffer::default();
    assert!(output.grow_to(usize::MAX).is_err());
    assert!(matches!(
        output.encode(copy_dib(&dib).unwrap()),
        Err(InputError::ClipboardMemory)
    ));
    let recovered = dib_to_png(&dib).unwrap();
    assert_eq!(
        decode_png(&recovered.png_bytes).unwrap().0.pixels,
        [1, 2, 3, 255]
    );
}

#[test]
fn png_allocation_bound_must_include_the_entire_iend() {
    let mut png = png_sample(ColorType::Rgb, BitDepth::Eight, 1, 1, &[1, 2, 3]);
    let end = png.len();
    png.extend_from_slice(b"padding");
    assert_eq!(complete_png_prefix(&png).unwrap(), &png[..end]);
    assert_eq!(complete_png_prefix(&png[..end]).unwrap(), &png[..end]);
    for bound in end - 12..end {
        assert!(complete_png_prefix(&png[..bound]).is_err());
    }
    // A byte pattern inside a chunk is not a terminator, even with a valid IEND CRC.
    png[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
    assert!(complete_png_prefix(&png).is_err());
}

#[test]
fn png_keeps_transparency_but_dib_is_composited_on_white() {
    let bytes = png_sample(
        ColorType::Rgba,
        BitDepth::Eight,
        2,
        1,
        &[17, 34, 51, 0, 255, 0, 127, 128],
    );
    let mut padded = bytes.clone();
    padded.extend_from_slice(&[123, 45, 67]);
    assert!(png_to_dib(&padded).is_err());
    assert_eq!(verified_png(padded).unwrap().png_bytes, bytes);
    let (_, _, data) = png_to_dib(&bytes).unwrap();
    assert_eq!(
        decode_dib(&data).unwrap().pixels,
        [255, 255, 255, 255, 255, 127, 191, 255]
    );
}

#[test]
fn expands_grayscale_rgb_palette_and_sixteen_bit_png() {
    for (color, depth, input, expected) in [
        (
            ColorType::Grayscale,
            BitDepth::One,
            &[0x80][..],
            [255, 255, 255, 255, 0, 0, 0, 255],
        ),
        (
            ColorType::GrayscaleAlpha,
            BitDepth::Eight,
            &[5, 7, 10, 13],
            [5, 5, 5, 7, 10, 10, 10, 13],
        ),
        (
            ColorType::Rgb,
            BitDepth::Eight,
            &[1, 2, 3, 4, 5, 6],
            [1, 2, 3, 255, 4, 5, 6, 255],
        ),
        (
            ColorType::Indexed,
            BitDepth::Eight,
            &[1, 0],
            [99, 88, 77, 0, 55, 66, 77, 100],
        ),
        (
            ColorType::Grayscale,
            BitDepth::Sixteen,
            &[5, 0, 10, 0],
            [5, 5, 5, 255, 10, 10, 10, 255],
        ),
    ] {
        let bytes = png_sample(color, depth, 2, 1, input);
        assert_eq!(decode_png(&bytes).unwrap().0.pixels, expected);
    }
}

#[test]
fn oversized_or_incomplete_png_is_rejected_before_publication() {
    assert!(decode_png(&vec![0; MAX_CLIPBOARD_IMAGE_BYTES + 1]).is_err());
    assert_eq!(rgba_len(8192, 2048).unwrap(), 64 * 1024 * 1024);
    for (w, h) in [(20000, 20000), (8193, 1), (1, 8193), (8192, 2049)] {
        // A valid IHDR with no IDAT must fail the dimension gate before read_info.
        let mut bomb = Vec::new();
        Encoder::new(&mut bomb, w, h)
            .write_header()
            .unwrap()
            .finish()
            .unwrap();
        assert!(
            matches!(decode_png(&bomb), Err(InputError::Clipboard(reason)) if reason == "clipboard image exceeds size limit")
        );
    }
    let mut valid = png_sample(ColorType::Rgba, BitDepth::Eight, 1, 1, &[1, 2, 3, 4]);
    for len in 0..valid.len() {
        assert!(decode_png(&valid[..len]).is_err());
    }
    valid[41] ^= 1;
    assert!(decode_png(&valid).is_err());
}

#[test]
fn compressed_output_is_capped_before_extending_the_buffer() {
    let mut output = PngBuffer {
        bytes: vec![0; MAX_CLIPBOARD_IMAGE_BYTES - 1],
        ..Default::default()
    };
    output.write_all(&[1]).unwrap();
    assert_eq!(
        output.write_all(&[2]).unwrap_err().kind(),
        io::ErrorKind::FileTooLarge
    );
    assert_eq!(output.bytes.len(), MAX_CLIPBOARD_IMAGE_BYTES);
    assert!(output.bytes.capacity() <= MAX_CLIPBOARD_IMAGE_BYTES);
}

#[test]
fn captures_with_an_unused_alpha_channel_stay_visible() {
    for header in [V4, V5] {
        let data = masked_dib(header, &[0xff, 0xff00, 0xff0000, 0xff000000], 0x00112233);
        let png = dib_to_png(&data).unwrap();
        let pixels = [0x33, 0x22, 0x11, 255];
        assert_eq!(decode_png(&png.png_bytes).unwrap().0.pixels, pixels);
        let (_, _, preview) = png_to_dib(&png.png_bytes).unwrap();
        assert_eq!(decode_dib(&preview).unwrap().pixels, pixels);
    }
}

#[test]
fn opaque_dibs_encode_as_rgb_while_translucent_dibv5_keeps_rgba() {
    let header_color = |png_bytes: &[u8]| {
        let mut decoder = Decoder::new(Cursor::new(png_bytes));
        decoder.read_header_info().unwrap().color_type
    };

    // 24-bit BI_RGB -> ColorType::Rgb
    let rgb24 = dib(INFO, 2, 1, 24, BI_RGB, &[3, 2, 1, 6, 5, 4, 0, 0]);
    let png24 = dib_to_png(&rgb24).unwrap();
    assert_eq!(header_color(&png24.png_bytes), ColorType::Rgb);
    assert_eq!(
        decode_png(&png24.png_bytes).unwrap().0.pixels,
        [1, 2, 3, 255, 4, 5, 6, 255]
    );

    // 32-bit BI_RGB (unused alpha byte) -> ColorType::Rgb
    let bgrx32 = dib(INFO, 1, -2, 32, BI_RGB, &[3, 2, 1, 0, 6, 5, 4, 0]);
    let png32 = dib_to_png(&bgrx32).unwrap();
    assert_eq!(header_color(&png32.png_bytes), ColorType::Rgb);
    assert_eq!(
        decode_png(&png32.png_bytes).unwrap().0.pixels,
        [1, 2, 3, 255, 4, 5, 6, 255]
    );

    // CF_DIBV5 with alpha mask where every pixel is opaque (0xff) -> compacted to ColorType::Rgb
    let v5_opaque = masked_dib(V5, &[0xff, 0xff00, 0xff0000, 0xff000000], 0xff112233);
    let png_v5_opaque = dib_to_png(&v5_opaque).unwrap();
    assert_eq!(header_color(&png_v5_opaque.png_bytes), ColorType::Rgb);
    assert_eq!(
        decode_png(&png_v5_opaque.png_bytes).unwrap().0.pixels,
        [0x33, 0x22, 0x11, 255]
    );

    // CF_DIBV5 with actual translucency -> keeps ColorType::Rgba
    let v5_alpha = masked_dib(V5, &[0xff, 0xff00, 0xff0000, 0xff000000], 0x80112233);
    let png_v5_alpha = dib_to_png(&v5_alpha).unwrap();
    assert_eq!(header_color(&png_v5_alpha.png_bytes), ColorType::Rgba);
    assert_eq!(
        decode_png(&png_v5_alpha.png_bytes).unwrap().0.pixels,
        [0x33, 0x22, 0x11, 0x80]
    );
}

#[test]
fn in_place_png_to_dib_preserves_odd_and_even_row_order_and_compositing() {
    // 2x3 image (odd height) tests both swapped top/bottom pairs and middle row in-place.
    let pixels = [
        // row 0 (top): pure red, half-transparent green
        255, 0, 0, 255, 0, 255, 0, 128, // row 1 (middle): pure blue, fully transparent
        0, 0, 255, 255, 10, 20, 30, 0, // row 2 (bottom): yellow, gray
        255, 255, 0, 255, 100, 110, 120, 255,
    ];
    let png = png_sample(ColorType::Rgba, BitDepth::Eight, 2, 3, &pixels);
    let (w, h, dib_bytes) = png_to_dib(&png).unwrap();
    assert_eq!((w, h), (2, 3));
    assert_eq!(
        decode_dib(&dib_bytes).unwrap().pixels,
        [
            255, 0, 0, 255, 127, 255, 127, 255, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 0,
            255, 100, 110, 120, 255,
        ]
    );
}
