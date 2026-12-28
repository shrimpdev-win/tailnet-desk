use super::*;

// PNG decoding belongs to the input crate. Use deterministic transport bytes.
fn data(len: usize) -> Vec<u8> {
    let mut bytes = SIGNATURE.to_vec();
    bytes.resize(len, 0xa5);
    bytes
}

#[test]
fn binary_layout_roundtrip_and_redaction() {
    let png = data(2 * CLIPBOARD_IMAGE_CHUNK_BYTES + 17);
    let frames = encode_clipboard_image_chunks(99, 8192, 2048, &png).unwrap();
    assert_eq!(frames.len(), 3);
    let mut asm = ClipboardImageAssembler::new();
    for (i, frame) in frames.iter().enumerate() {
        assert!(is_clipboard_image_frame(frame));
        assert_eq!(&frame[..8], b"TNDK\x00\x01\x04\x00");
        assert_eq!(&frame[8..12], &((frame.len() - 12) as u32).to_be_bytes());
        assert_eq!(&frame[12..16], b"TCI1");
        assert_eq!(&frame[16..24], &99u64.to_be_bytes());
        assert_eq!(&frame[24..28], &8192u32.to_be_bytes());
        assert_eq!(&frame[28..32], &2048u32.to_be_bytes());
        assert_eq!(&frame[32..36], &(png.len() as u32).to_be_bytes());
        let offset = i * 131072;
        assert_eq!(&frame[36..40], &(offset as u32).to_be_bytes());
        assert_eq!(&frame[40..72], &Sha256::digest(&png)[..]);
        assert_eq!(&frame[72..], &png[offset..(offset + 131072).min(png.len())]);
        assert!(matches!(
            decode_wire_message(frame),
            Err(ProtocolError::InvalidFrameKind(4))
        ));
        assert!(decode_pre_auth_wire_message(frame).is_err());
        let result = asm.push_wire_frame(frame).unwrap();
        if i == 2 {
            let image = result.unwrap();
            assert_eq!(
                (image.sequence, image.width, image.height),
                (99, 8192, 2048)
            );
            assert_eq!(image.png_bytes, png);
            assert_eq!(
                format!("{image:?}"),
                "ClipboardImage { sequence: 99, width: 8192, height: 2048, len: 262161 }"
            );
        } else {
            assert!(result.is_none());
        }
    }
    assert!(asm.push_wire_frame(&frames[2]).is_err());
    let text = WireMessage::ClipboardText {
        sequence: 1,
        text: "TCI1".into(),
    };
    let wire = encode_wire_message(&text).unwrap();
    assert!(!is_clipboard_image_frame(&wire));
    assert_eq!(decode_wire_message(&wire).unwrap().0, text);
}

#[test]
fn maximum_image_uses_exactly_sixty_four_chunks() {
    let png = data(8 * 1024 * 1024);
    let frames = encode_clipboard_image_chunks(u64::MAX, 4096, 4096, &png).unwrap();
    assert_eq!(frames.len(), 64);
    let mut asm = ClipboardImageAssembler::new();
    for part in &frames[..63] {
        assert!(asm.push_wire_frame(part).unwrap().is_none());
    }
    let image = asm.push_wire_frame(&frames[63]).unwrap().unwrap();
    assert_eq!(image.sequence, u64::MAX);
    assert!(image.png_bytes == png);
}

#[test]
fn enforce_dimensions_size_and_png_signature_in_both_directions() {
    let mut asm = ClipboardImageAssembler::new();
    let good = encode_clipboard_image_chunks(1, 1, 1, SIGNATURE)
        .unwrap()
        .remove(0);
    for (w, h) in [
        (0, 1),
        (1, 0),
        (8193, 1),
        (1, 8193),
        (8192, 2049),
        (u32::MAX, u32::MAX),
    ] {
        assert!(encode_clipboard_image_chunks(1, w, h, SIGNATURE).is_err());
        let mut bad = good.clone();
        bad[24..28].copy_from_slice(&w.to_be_bytes());
        bad[28..32].copy_from_slice(&h.to_be_bytes());
        assert!(asm.push_wire_frame(&bad).is_err());
    }
    let too_big = data(MAX_CLIPBOARD_IMAGE_BYTES + 1);
    for bytes in [&[][..], &SIGNATURE[..7], b"notapng!", &too_big] {
        assert!(encode_clipboard_image_chunks(1, 1, 1, bytes).is_err());
    }
    for total in [0, 7, too_big.len() as u32, u32::MAX] {
        let mut bad = good.clone();
        bad[32..36].copy_from_slice(&total.to_be_bytes());
        assert!(asm.push_wire_frame(&bad).is_err());
    }
    let mut bad = good.clone();
    bad[72] ^= 1;
    let digest = Sha256::digest(&bad[72..]);
    bad[40..72].copy_from_slice(&digest);
    assert!(asm.push_wire_frame(&bad).is_err());
    let mut bad = good;
    bad[40] ^= 1;
    assert!(asm.push_wire_frame(&bad).is_err());
}

#[test]
fn reject_malformed_framing_and_empty_or_oversized_chunks() {
    let good = encode_clipboard_image_chunks(1, 1, 1, SIGNATURE)
        .unwrap()
        .remove(0);
    let mut asm = ClipboardImageAssembler::new();
    for n in 0..good.len() {
        assert!(!is_clipboard_image_frame(&good[..n]));
        assert!(asm.push_wire_frame(&good[..n]).is_err());
    }
    for i in [0, 5, 6, 7, 11, 12] {
        let mut bad = good.clone();
        bad[i] ^= 1;
        assert!(!is_clipboard_image_frame(&bad));
        assert!(asm.push_wire_frame(&bad).is_err());
    }
    let mut bad = good;
    bad.push(0);
    assert!(!is_clipboard_image_frame(&bad));
    codec::header(&mut bad, FrameKind::Clipboard);
    assert!(asm.push_wire_frame(&bad).is_err());
    for len in [16, 71, 72, 72 + CLIPBOARD_IMAGE_CHUNK_BYTES + 1] {
        bad[32..36].copy_from_slice(&(MAX_CLIPBOARD_IMAGE_BYTES as u32).to_be_bytes());
        let mut malformed = bad.clone();
        malformed.resize(len, 0);
        codec::header(&mut malformed, FrameKind::Clipboard);
        assert!(is_clipboard_image_frame(&malformed));
        assert!(asm.push_wire_frame(&malformed).is_err());
    }
}

#[test]
fn reject_out_of_order_inconsistent_and_corrupted_continuations() {
    let parts =
        encode_clipboard_image_chunks(1, 2, 3, &data(CLIPBOARD_IMAGE_CHUNK_BYTES + 20)).unwrap();
    let mut asm = ClipboardImageAssembler::new();
    assert!(asm.push_wire_frame(&parts[1]).is_err());
    asm.push_wire_frame(&parts[0]).unwrap();
    assert!(asm.push_wire_frame(&parts[0]).is_err());
    for index in [23, 27, 31, 35, 39, 40, 73] {
        asm.push_wire_frame(&parts[0]).unwrap();
        let mut bad = parts[1].clone();
        bad[index] ^= 1;
        assert!(asm.push_wire_frame(&bad).is_err());
        assert!(asm.push_wire_frame(&parts[1]).is_err());
    }
}

#[test]
fn only_one_sequence_and_a_fixed_ten_second_deadline() {
    let a =
        encode_clipboard_image_chunks(1, 2, 3, &data(2 * CLIPBOARD_IMAGE_CHUNK_BYTES + 1)).unwrap();
    let b = encode_clipboard_image_chunks(2, 7, 9, SIGNATURE).unwrap();
    let mut asm = ClipboardImageAssembler::new();
    let start = Instant::now();
    asm.push_at(&a[0], start).unwrap();
    asm.push_at(&a[1], start + Duration::from_secs(9)).unwrap();
    assert!(asm.push_at(&a[2], start + Duration::from_secs(10)).is_err());
    asm.push_wire_frame(&a[0]).unwrap();
    assert_eq!(asm.push_wire_frame(&b[0]).unwrap().unwrap().sequence, 2);
    assert!(asm.push_wire_frame(&a[1]).is_err());
    asm.push_wire_frame(&a[0]).unwrap();
    asm.clear();
    assert!(asm.push_wire_frame(&a[1]).is_err());
}
