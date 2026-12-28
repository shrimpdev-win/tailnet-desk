use super::*;
use tailnet_desk_protocol::{decode_encoded_frame, encode_encoded_frame};

fn raw(w: u32, h: u32) -> RawFrame {
    let mut source = MockFrameSource::new(w, h);
    source.select_monitor(0).unwrap();
    source.capture_frame(1).unwrap().unwrap()
}

#[test]
fn raw_frame_drop_recycles_storage_and_copy_replaces_all_bytes() {
    let mut frame = raw(1, 1);
    let mut src = vec![17; MIN_BGRA];
    frame.bgra = take_bgra_copy(&src).unwrap();
    let ptr = frame.bgra.as_ptr();
    drop(frame);
    src.fill(42);
    let reused = take_bgra_copy(&src).unwrap();
    assert_eq!(reused.as_ptr(), ptr);
    assert!(reused == src);
}

#[test]
fn take_bgra_buf_reuses_pooled_storage_and_adjusts_length() {
    let mut pool = CpuBgraPool::default();
    let cap = 768 * 1024;
    let short = 700 * 1024;
    let buf = vec![0x5a; cap];
    let ptr = buf.as_ptr();
    pool.recycle(buf, memory::Pressure::Normal);

    let reused = resize_bgra_buf(pool.take(short), short).unwrap();
    assert_eq!(reused.as_ptr(), ptr);
    assert_eq!(reused.len(), short);

    pool.recycle(reused, memory::Pressure::Normal);
    let grown = resize_bgra_buf(pool.take(cap), cap).unwrap();
    assert_eq!(grown.as_ptr(), ptr);
    assert_eq!(grown.len(), cap);
    assert!(grown[short..].iter().all(|&b| b == 0));

    let fresh = resize_bgra_buf(pool.take(cap), cap).unwrap();
    assert_eq!(fresh.len(), cap);
    assert!(fresh.iter().all(|&b| b == 0));
}

#[test]
fn bgra_pool_trims_surplus_images_and_stops_caching_during_exhaustion() {
    use memory::Pressure::{Critical, Low, Normal};

    let mut pool = CpuBgraPool::default();
    let frame = 1920 * 1080 * 4;
    for _ in 0..3 {
        pool.recycle(Vec::with_capacity(frame), Normal);
    }
    let latest = pool.take(frame).unwrap();
    let ptr = latest.as_ptr();
    pool.recycle(latest, Low);
    assert_eq!(pool.0.len(), 2);
    let latest = pool.take(frame).unwrap();
    assert_eq!(latest.as_ptr(), ptr);
    pool.recycle(latest, Critical);
    assert_eq!(pool.0.len(), 1);
    let last = pool.take(frame).unwrap();
    pool.recycle(last, Critical);
    assert!(pool.0.is_empty());
    pool.recycle(Vec::with_capacity(frame), Normal);
    assert!(pool.take(frame).is_some());
}

#[test]
fn bgra_pool_reuses_alternating_resolutions() {
    let mut pool = CpuBgraPool::default();
    let sizes = [600 * 1024, 900 * 1024];
    let pointers = sizes.map(|len| {
        assert!(pool.take(len).is_none());
        let buf = Vec::with_capacity(len);
        let ptr = buf.as_ptr();
        pool.recycle(buf, memory::Pressure::Normal);
        ptr
    });
    for _ in 0..10 {
        for (len, ptr) in sizes.into_iter().zip(pointers) {
            let buf = pool.take(len).unwrap();
            assert_eq!(buf.as_ptr(), ptr);
            pool.recycle(buf, memory::Pressure::Normal);
        }
        assert_eq!(pool.0.len(), 2);
        assert!(pool.0.iter().map(Vec::capacity).sum::<usize>() <= POOL_BYTES);
    }
}

#[test]
fn bgra_pool_bounds_count_bytes_and_evicts_oldest() {
    let mut pool = CpuBgraPool::default();
    let normal = memory::Pressure::Normal;
    pool.recycle(Vec::with_capacity(MIN_BGRA - 1), normal);
    pool.recycle(Vec::with_capacity(MAX_BGRA + 1), normal);
    assert!(pool.0.is_empty());
    pool.recycle(Vec::with_capacity(MIN_BGRA * 5 / 4), normal);
    assert!(pool.take(MIN_BGRA).is_some());
    pool.recycle(Vec::with_capacity(MIN_BGRA * 5 / 4 + 1), normal);
    assert!(pool.take(MIN_BGRA).is_none());
    assert_eq!(pool.0.len(), 1);
    for _ in 0..POOL_COUNT {
        pool.recycle(Vec::with_capacity(MIN_BGRA), normal);
    }
    assert_eq!(pool.0.len(), POOL_COUNT);
    assert!(pool.0.iter().all(|b| b.capacity() == MIN_BGRA));
    pool.recycle(Vec::with_capacity(MAX_BGRA), normal);
    pool.recycle(Vec::with_capacity(MAX_BGRA), normal);
    assert_eq!(pool.0.iter().map(Vec::capacity).sum::<usize>(), POOL_BYTES);
    pool.recycle(Vec::with_capacity(MIN_BGRA), normal);
    assert_eq!(pool.0.len(), 2);
    assert_eq!(pool.0[0].capacity(), MAX_BGRA);
    assert_eq!(pool.0[1].capacity(), MIN_BGRA);
}

#[test]
fn tiles_only_tagged_streams_interleave_with_the_same_sequence() {
    use tailnet_desk_protocol::MultiMonitorChunkAssembler;

    let mut a = raw(32, 24);
    let mut b = a.clone();
    a.monitor_id = 5;
    b.monitor_id = 9;
    b.bgra.fill(17);
    let mut first = AdaptiveEncoder::new_tiles_only(8, false);
    let mut second = AdaptiveEncoder::new_tiles_only(8, true);
    second.set_profile(QualityProfile::Balanced, 30);
    assert_eq!(first.codec(), VideoCodec::DirtyRectBgraRaw);
    assert_eq!(second.codec(), VideoCodec::DirtyRectBgraZlib);
    assert!(second.fallback_reason().is_none());
    let mut assembler = MultiMonitorChunkAssembler::default();
    let mut canvases = [vec![0; a.bgra.len()], vec![0; b.bgra.len()]];
    for key in [true, false] {
        if !key {
            a.sequence += 1;
            b.sequence += 1;
            a.bgra[0] ^= 1;
            b.bgra[32] ^= 2;
            // A rejected split must leave the previous tile baseline intact.
            assert!(second.encode_chunks_tagged(&b, false, 32, true).is_err());
        }
        let streams = [
            first.encode_chunks_tagged(&a, false, 64, true).unwrap(),
            second.encode_chunks_tagged(&b, false, 64, true).unwrap(),
        ]
        .map(|batch| {
            assert!(!batch.h264_delta);
            batch.packets
        });
        let mut complete = [false; 2];
        for part in 0..streams[0].len().max(streams[1].len()) {
            for (i, expected) in [&a, &b].into_iter().enumerate() {
                let Some(packet) = streams[i].get(part) else {
                    continue;
                };
                let last = part + 1 == streams[i].len();
                assert!(packet.len() <= 64);
                assert_eq!(packet[7], if last { 0x07 } else { 0x05 });
                assert_eq!(&packet[28..32], &expected.monitor_id.to_be_bytes());
                let frame = assembler.push_wire_frame(packet).unwrap();
                assert_eq!(frame.is_some(), last);
                if let Some(frame) = frame {
                    assert_eq!(frame.monitor_id, expected.monitor_id);
                    assert_eq!(frame.sequence, expected.sequence);
                    assert_eq!(frame.is_keyframe, key);
                    decode_dirty_rect_frame(
                        &frame,
                        &mut canvases[i],
                        expected.width,
                        expected.height,
                    )
                    .unwrap();
                    assert_eq!(canvases[i], expected.bgra);
                    complete[i] = true;
                }
            }
        }
        assert_eq!(complete, [true, true]);
    }
}

#[test]
fn untagged_adaptive_output_matches_legacy_chunks() {
    let image = raw(24, 12);
    let mut encoder = AdaptiveEncoder::new_tiles_only(4, false);
    let legacy = DirtyRectEncoder::new(4, false)
        .encode_chunks(&image, true, 80)
        .unwrap();
    assert_eq!(legacy[0][7], 1);
    assert_eq!(legacy.last().unwrap()[7], 3);
    assert_eq!(
        encoder
            .encode_chunks_tagged(&image, true, 80, false)
            .unwrap()
            .packets,
        legacy
    );
    assert_eq!(encoder.encode_chunks(&image, true, 80).unwrap(), legacy);
}

fn round_trip(frame: &EncodedFrame, canvas: &mut [u8], expected: &[u8]) {
    let wire = encode_encoded_frame(frame).unwrap();
    let (parsed, used) = decode_encoded_frame(&wire).unwrap();
    assert_eq!(used, wire.len());
    assert_eq!(&parsed, frame);
    decode_dirty_rect_frame(&parsed, canvas, frame.width, frame.height).unwrap();
    assert_eq!(canvas, expected);
}

#[test]
fn wire_round_trip_key_delta_unchanged_resize_and_monitor_switch() {
    for zlib in [false, true] {
        let mut enc = DirtyRectEncoder::new(4, zlib);
        enc.set_profile(QualityProfile::LowBandwidth, 20);
        let mut f = raw(9, 7);
        let mut canvas = vec![0; f.bgra.len()];
        let key = enc.encode(&f, false).unwrap();
        assert!(key.is_keyframe);
        assert_eq!(key.rects.len(), 6);
        assert_eq!(
            key.codec,
            if zlib {
                VideoCodec::DirtyRectBgraZlib
            } else {
                VideoCodec::DirtyRectBgraRaw
            }
        );
        round_trip(&key, &mut canvas, &f.bgra);
        f.sequence += 1;
        f.dirty_rects.clear();
        *f.bgra.last_mut().unwrap() ^= 1;
        let delta = enc.encode(&f, false).unwrap();
        assert!(!delta.is_keyframe);
        assert_eq!(delta.rects.len(), 1);
        let r = delta.rects[0];
        assert_eq!((r.x, r.y, r.width, r.height), (8, 4, 1, 3));
        round_trip(&delta, &mut canvas, &f.bgra);
        let still = enc.encode(&f, false).unwrap();
        assert!(!still.is_keyframe);
        assert!(still.rects.is_empty() && still.payload.is_empty());
        round_trip(&still, &mut canvas, &f.bgra);
        let forced = enc.encode(&f, true).unwrap();
        assert!(forced.is_keyframe);
        round_trip(&forced, &mut canvas, &f.bgra);
        f.monitor_id = 1;
        assert!(enc.encode(&f, false).unwrap().is_keyframe);
        let mut resized = raw(3, 6);
        resized.monitor_id = 1;
        let key = enc.encode(&resized, false).unwrap();
        assert!(key.is_keyframe);
        round_trip(&key, &mut vec![0; resized.bgra.len()], &resized.bgra);
    }
}

#[test]
fn padding_is_not_encoded_and_invalid_frames_do_not_advance_history() {
    let mut f = raw(3, 2);
    let expected = f.bgra.clone();
    f.stride = 16;
    f.bgra = expected
        .as_chunks::<12>()
        .0
        .iter()
        .flat_map(|row| row.iter().copied().chain([99; 4]))
        .collect();
    let mut enc = DirtyRectEncoder::new(2, false);
    round_trip(&enc.encode(&f, false).unwrap(), &mut [0; 24], &expected);
    f.bgra[13] = 88;
    assert!(enc.encode(&f, false).unwrap().rects.is_empty());
    f.stride = 11;
    assert!(enc.encode(&f, false).is_err());
    f.stride = u32::MAX;
    assert!(enc.encode(&f, false).is_err());
    assert!(enc.encode(&raw(3, 2), false).unwrap().rects.is_empty());
}

#[test]
fn malformed_rects_fail_atomically() {
    for zlib in [false, true] {
        let frame = DirtyRectEncoder::new(2, zlib)
            .encode(&raw(4, 2), false)
            .unwrap();
        for case in 0..13 {
            let mut bad = frame.clone();
            let second = &mut bad.rects[1];
            match case {
                0 => second.width = u32::MAX,
                1 => second.height = u32::MAX,
                2 => second.x = 3,
                3 => second.y = 1,
                4 => second.width = 0,
                5 => second.data_offset = u32::MAX,
                6 => second.data_len = u32::MAX,
                7 => second.data_len -= 1,
                8 => {
                    second.data_len += 1;
                    bad.payload.push(0);
                }
                9 => {
                    bad.payload.pop();
                }
                10 => second.x = 0,
                11 => {
                    bad.rects.pop();
                }
                _ => bad.codec = VideoCodec::H264AnnexB,
            }
            let mut canvas = [42; 32];
            assert!(
                decode_dirty_rect_frame(&bad, &mut canvas, 4, 2).is_err(),
                "case {case}"
            );
            assert_eq!(canvas, [42; 32]);
        }
        assert!(decode_dirty_rect_frame(&frame, &mut [0; 31], 4, 2).is_err());
        assert!(decode_dirty_rect_frame(&frame, &mut [0; 32], 2, 4).is_err());
        assert!(decode_dirty_rect_frame(&frame, &mut [], u32::MAX, u32::MAX).is_err());
    }
}

#[test]
fn compressed_data_cannot_expand_past_declared_tile() {
    let mut frame = DirtyRectEncoder::new(64, true)
        .encode(&raw(64, 64), false)
        .unwrap();
    frame.is_keyframe = false;
    frame.rects[0].width = 1;
    frame.rects[0].height = 1;
    let mut canvas = vec![42; 64 * 64 * 4];
    assert!(decode_dirty_rect_frame(&frame, &mut canvas, 64, 64).is_err());
    assert!(canvas.iter().all(|&v| v == 42));
}

#[test]
fn mock_access_lost_blocks_until_recovery() {
    let mut source = MockFrameSource::new(8, 4);
    assert!(matches!(
        source.capture_frame(0),
        Err(CaptureError::NoMonitorSelected)
    ));
    assert!(matches!(
        source.select_monitor(99),
        Err(CaptureError::MonitorNotFound(99))
    ));
    source
        .select_monitor(source.list_monitors().unwrap()[0].id)
        .unwrap();
    let first = source.capture_frame(0).unwrap().unwrap();
    assert_eq!(first.bgra, raw(8, 4).bgra);
    source.simulate_access_lost();
    for _ in 0..2 {
        assert!(matches!(
            source.capture_frame(1),
            Err(CaptureError::AccessLost)
        ));
    }
    source.recover().unwrap();
    assert_eq!(source.recovery_count(), 1);
    let next = source.capture_frame(1).unwrap().unwrap();
    assert_eq!(next.sequence, first.sequence + 1);
    assert_ne!(next.bgra, first.bgra);
}

#[test]
fn over_budget_keyframe_does_not_replace_history() {
    let mut encoder = DirtyRectEncoder::new(64, false);
    let small = raw(2, 2);
    encoder.encode(&small, false).unwrap();
    let oversized = RawFrame {
        width: 2048,
        height: 2048,
        stride: 8192,
        bgra: vec![0; 2048 * 2048 * 4],
        dirty_rects: Vec::new(),
        ..small.clone()
    };
    assert!(matches!(
        encoder.encode(&oversized, false),
        Err(CaptureError::EncodeFailed(_))
    ));
    let unchanged = encoder.encode(&small, false).unwrap();
    assert!(!unchanged.is_keyframe);
    assert!(unchanged.rects.is_empty());
}

#[test]
fn split_failure_does_not_consume_dirty_tiles() {
    use tailnet_desk_protocol::{FrameChunkAssembler, MAX_ASSEMBLED_BYTES};
    let mut encoder = DirtyRectEncoder::new(8, false);
    let mut f = raw(16, 16);
    encoder.encode(&f, false).unwrap();
    f.sequence += 1;
    f.bgra[1] ^= 255;
    assert!(encoder.encode_chunks(&f, false, 12).is_err());
    let packets = encoder.encode_chunks(&f, false, 512).unwrap();
    assert_eq!(packets.len(), 1);
    let delta = FrameChunkAssembler::new(MAX_ASSEMBLED_BYTES)
        .push_wire_frame(&packets[0])
        .unwrap()
        .unwrap();
    assert_eq!(delta.rects.len(), 1);
    assert!(!delta.is_keyframe);
    assert!(encoder.encode(&f, false).unwrap().rects.is_empty());
}

#[test]
fn malformed_tile_mutations_preserve_canvas_on_error() {
    let mut seed = 0x7368_7269u32;
    let mut next = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        seed
    };
    for zlib in [false, true] {
        let valid = DirtyRectEncoder::new(4, zlib)
            .encode(&raw(8, 8), false)
            .unwrap();
        for _ in 0..5000 {
            let mut frame = valid.clone();
            let rect = &mut frame.rects[(next() >> 30) as usize];
            let n = next();
            match next() % 9 {
                0 => rect.x = n,
                1 => rect.y = n,
                2 => rect.width = n,
                3 => rect.height = n,
                4 => rect.data_offset = n,
                5 => rect.data_len = n,
                6 => frame.payload.truncate(n as usize % valid.payload.len()),
                7 => frame.payload[n as usize % valid.payload.len()] ^= 0x80,
                _ => frame.rects.push(*frame.rects.last().unwrap()),
            }
            let mut canvas = [37; 256];
            if decode_dirty_rect_frame(&frame, &mut canvas, 8, 8).is_err() {
                assert_eq!(canvas, [37; 256]);
            }
        }
    }
}

#[test]
fn four_k_raw_and_incompressible_zlib_reassemble_losslessly() {
    use tailnet_desk_protocol::{
        FrameChunkAssembler, MAX_ASSEMBLED_BYTES, MAX_FRAME_PAYLOAD_BYTES,
    };
    let mut f = RawFrame {
        width: 3840,
        height: 2160,
        stride: 3840 * 4,
        bgra: vec![0; 3840 * 2160 * 4],
        dirty_rects: Vec::new(),
        ..raw(1, 1)
    };
    let mut seed = 0x691a_45acu32;
    for pixel in f.bgra.as_chunks_mut::<4>().0 {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        *pixel = seed.to_le_bytes();
    }
    for zlib in [false, true] {
        let mut encoder = DirtyRectEncoder::new(64, zlib);
        let packets = encoder
            .encode_chunks(&f, false, MAX_FRAME_PAYLOAD_BYTES)
            .unwrap();
        assert!(packets.len() >= 2);
        let mut assembler = FrameChunkAssembler::new(MAX_ASSEMBLED_BYTES);
        let total = packets.len();
        let mut assembled = None;
        for (i, packet) in packets.into_iter().enumerate() {
            assert!(packet.len() <= MAX_FRAME_PAYLOAD_BYTES);
            assembled = assembler.push_wire_frame(&packet).unwrap();
            assert_eq!(assembled.is_some(), i + 1 == total);
        }
        let encoded = assembled.unwrap();
        assert!(encoded.is_keyframe);
        assert_eq!(encoded.rects.len(), 2040);
        assert_eq!(encoded.sequence, f.sequence);
        assert!(encoded.payload.len() > MAX_FRAME_PAYLOAD_BYTES);
        let mut canvas = vec![0; f.bgra.len()];
        decode_dirty_rect_frame(&encoded, &mut canvas, f.width, f.height).unwrap();
        assert!(canvas == f.bgra);
        assert!(encoder.encode(&f, false).unwrap().rects.is_empty());
    }
}
