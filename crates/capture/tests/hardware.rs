use std::{
    sync::{Mutex, MutexGuard},
    time::Instant,
};

/// DXGI allows at most one `IDXGIOutputDuplication` per output per process.
/// Serializing live hardware tests avoids spurious `E_INVALIDARG` collisions when
/// `cargo test --test hardware -- --ignored` runs with multiple test threads.
static DXGI_TEST_LOCK: Mutex<()> = Mutex::new(());

fn lock_dxgi_test() -> MutexGuard<'static, ()> {
    DXGI_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
use tailnet_desk_capture::{
    decode_dirty_rect_frame, detect_virtual_display, h264_nal_type, hevc_nal_type,
    probe_gpu_capabilities, BgraPool, BreakerRole, CaptureError, CircuitBreakerConfig,
    CrashCircuitBreaker, CursorOverlay, CursorState, DirtyRectEncoder, DxgiFrameSource,
    EncodedOutput, EncoderTier, FrameSource, GpuCapturedFrame, GpuCursorCompositor, GpuDevice,
    GpuLadderEncoder, GpuMftSession, GpuVendor, HevcVendorPolicy, MfH264Encoder,
    MultiMonitorCaptureManager, Nv12TexturePool, Nv12VideoProcessor, OutputCodec, PointerShapeData,
    PointerShapeKind, RawFrame, RectHint, VideoEncoder, DEFAULT_BGRA_POOL_SIZE,
    DEFAULT_NV12_POOL_SIZE, H264_NAL_FILLER, HEVC_NAL_FILLER,
};
use windows::core::Interface;
use windows::Win32::Graphics::{
    Direct3D11::*,
    Dxgi::Common::{
        DXGI_FORMAT_NV12, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_ROTATE90,
        DXGI_SAMPLE_DESC,
    },
};

#[test]
#[ignore = "requires active Windows displays and reads desktop frames into memory"]
fn dxgi_reopen() {
    let _dxgi_guard = lock_dxgi_test();
    let mut source = DxgiFrameSource::new().unwrap();
    let vdd = detect_virtual_display();
    let hardware = MfH264Encoder::probe_hardware();
    let monitors = source.list_monitors().unwrap();
    println!(
        "Usable outputs={}, DXGI count={}, vendor={:?}",
        vdd.display_count,
        monitors.len(),
        hardware.preferred_vendor
    );
    assert_eq!(vdd.display_count as usize, monitors.len());
    assert_eq!(vdd.headless_detected, monitors.is_empty());
    let monitor = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .expect("no active DXGI monitor");
    source.select_monitor(monitor.id).unwrap();
    for seq in 1..=2 {
        if seq == 2 {
            assert!(source.list_monitors().unwrap().contains(monitor));
            source.recover().unwrap();
        }
        assert!(source.snapshot_cached_frame().is_none());
        let frame = source.capture_frame(1500).unwrap().expect("timeout");
        assert_eq!(frame.sequence, seq);
        assert_eq!(frame.monitor_id, monitor.id);
        assert_eq!((frame.width, frame.height), (monitor.width, monitor.height));
        assert_eq!(
            frame.bgra.len(),
            frame.stride as usize * frame.height as usize
        );
        assert!(frame
            .dirty_rects
            .iter()
            .all(|r| r.x + r.width <= frame.width && r.y + r.height <= frame.height));
        if seq == 2 {
            let snapshot = source.snapshot_cached_frame().unwrap();
            assert_eq!(snapshot.sequence, seq + 1);
            assert_eq!(snapshot.monitor_id, frame.monitor_id);
            assert_eq!(snapshot.bgra, frame.bgra);
            assert_eq!(snapshot.cursor, frame.cursor);
        }
    }

    drop(source);
    let mut manager = MultiMonitorCaptureManager::new().unwrap();
    let ids: Vec<_> = manager
        .list_monitors()
        .unwrap()
        .iter()
        .take(4)
        .map(|m| m.id)
        .collect();
    assert_eq!(manager.set_active_monitors(&ids).unwrap(), ids);
    manager.set_view_only(false);
    for &id in &ids {
        let frame = manager.capture_monitor(id, 1000).unwrap().expect("timeout");
        assert_eq!(frame.monitor_id, id);
        assert_eq!(frame.cursor, None);
        let snapshot = manager.snapshot_cached_frame(id).unwrap();
        assert_eq!(snapshot.sequence, 2);
        assert_eq!(snapshot.bgra, frame.bgra);
    }
    assert!(manager.set_active_monitors(&[u32::MAX]).is_err());
    assert_eq!(manager.active_monitor_ids(), ids);
    manager.recover_monitor(ids[0]).unwrap();
    assert!(manager.snapshot_cached_frame(ids[0]).is_none());
    for &id in &ids[1..] {
        assert_eq!(manager.snapshot_cached_frame(id).unwrap().sequence, 3);
    }
    assert_eq!(
        manager
            .capture_next(ids[0], 1000)
            .unwrap()
            .unwrap()
            .sequence,
        3
    );
}

fn split_annex_b_nals(bytes: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut start = None;
    let mut i = 0;
    while i + 3 <= bytes.len() {
        let sc = if i + 4 <= bytes.len() && bytes[i..i + 4] == [0, 0, 0, 1] {
            Some(4)
        } else if bytes[i..i + 3] == [0, 0, 1] {
            Some(3)
        } else {
            None
        };
        if let Some(len) = sc {
            if let Some(s) = start {
                nals.push(&bytes[s..i]);
            }
            start = Some(i + len);
            i += len;
        } else {
            i += 1;
        }
    }
    if let Some(s) = start {
        if s < bytes.len() {
            nals.push(&bytes[s..]);
        }
    }
    nals
}

fn readback_nv12_luma(
    gpu: &GpuDevice,
    nv12_tex: &ID3D11Texture2D,
    coded_w: u32,
    coded_h: u32,
) -> Vec<u8> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: coded_w,
        Height: coded_h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut staging = None;
    unsafe {
        gpu.device()
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .unwrap();
    }
    let staging = staging.unwrap();
    unsafe {
        gpu.context().CopyResource(&staging, nv12_tex);
    }
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        gpu.context()
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .unwrap();
    }
    let pitch = mapped.RowPitch as usize;
    let mut y_plane = vec![0u8; (coded_w * coded_h) as usize];
    for row in 0..coded_h as usize {
        let src = unsafe {
            std::slice::from_raw_parts(mapped.pData.cast::<u8>().add(row * pitch), coded_w as usize)
        };
        y_plane[row * coded_w as usize..(row + 1) * coded_w as usize].copy_from_slice(src);
    }
    unsafe { gpu.context().Unmap(&staging, 0) };
    y_plane
}

fn fill_bgra_texture(gpu: &GpuDevice, tex: &ID3D11Texture2D, w: u32, _h: u32, bgra: &[u8]) {
    unsafe {
        gpu.context()
            .UpdateSubresource(tex, 0, None, bgra.as_ptr().cast(), w * 4, 0);
    }
}

#[test]
#[ignore = "requires an active Windows display on a hardware GPU"]
fn gpu_probe_device_opens_while_this_process_captures_the_primary_output() {
    let mut session = tailnet_desk_capture::MultiMonitorCaptureManager::new().unwrap();
    let monitors = session.list_monitors().unwrap();
    let primary = monitors
        .iter()
        .find(|m| m.is_primary)
        .unwrap_or(&monitors[0]);
    session.set_active_monitors(&[primary.id]).unwrap();
    assert!(session.gpu_device(primary.id).is_some());

    // DXGI refuses a second duplication here, which used to fail every probe
    // for as long as a session was streaming.
    let mut probe = tailnet_desk_capture::MultiMonitorCaptureManager::new().unwrap();
    let device = probe.primary_gpu_device().unwrap();
    assert!(device.video_supported() && device.multithread_protected());
}

#[test]
#[ignore = "requires active Windows GPU and D3D11 video processor"]
fn gpu_nv12_cursor_and_rotation_zero_copy() {
    let _dxgi_guard = lock_dxgi_test();
    let mut source = DxgiFrameSource::new().unwrap();
    let monitors = source.list_monitors().unwrap();
    let monitor = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .expect("no active DXGI monitor");
    source.select_monitor(monitor.id).unwrap();

    let gpu = source
        .gpu_device()
        .expect("DXGI session should expose GpuDevice");
    assert!(
        gpu.video_supported(),
        "D3D11_CREATE_DEVICE_VIDEO_SUPPORT must be active"
    );
    assert!(
        gpu.multithread_protected(),
        "SetMultithreadProtected(TRUE) must be active"
    );
    println!(
        "GpuDevice: name={:?}, vendor={:?}, luid={}",
        gpu.adapter_name(),
        gpu.vendor(),
        gpu.adapter_luid()
    );

    // 1. GPU cursor compositing (Color + Monochrome XOR + MaskedColor XOR) -> NV12 VideoProcessorBlt.
    let (w, h) = (640u32, 360u32);
    let bgra_tex = gpu.create_owned_bgra_texture(w, h).unwrap();
    let dark_bg: Vec<u8> = [24u8, 24, 24, 255].repeat((w * h) as usize);
    fill_bgra_texture(&gpu, &bgra_tex, w, h, &dark_bg);

    let mut compositor = GpuCursorCompositor::new();
    let color_cursor = PointerShapeData {
        kind: PointerShapeKind::Color,
        width: 16,
        height: 16,
        pitch: 16 * 4,
        data: [255u8, 255, 255, 255].repeat(16 * 16),
    };
    let mono_cursor = PointerShapeData {
        kind: PointerShapeKind::Monochrome,
        width: 16,
        height: 16,
        pitch: 2,
        // AND = 0xff (keep bg), XOR = 0xff (invert 24 -> 231 bright!)
        data: vec![0xffu8; 2 * 16 * 2],
    };
    let masked_cursor = PointerShapeData {
        kind: PointerShapeKind::MaskedColor,
        width: 16,
        height: 16,
        pitch: 16 * 4,
        // Alpha = 255 -> XOR with 0xff => 24 ^ 255 = 231 bright!
        data: [255u8, 255, 255, 255].repeat(16 * 16),
    };

    let t0 = Instant::now();
    for (x, shape) in [
        (40i32, &color_cursor),
        (120, &mono_cursor),
        (200, &masked_cursor),
    ] {
        let rect = compositor
            .composite_onto_texture(
                gpu.device(),
                gpu.context(),
                &bgra_tex,
                w,
                h,
                DXGI_MODE_ROTATION_IDENTITY,
                CursorOverlay {
                    position: CursorState {
                        x,
                        y: 40,
                        visible: true,
                    },
                    shape,
                },
            )
            .unwrap()
            .expect("cursor rect should be drawn");
        assert_eq!(
            (rect.x, rect.y, rect.width, rect.height),
            (x as u32, 40, 16, 16)
        );
    }
    let cursor_us = t0.elapsed().as_micros();

    let mut pool = Nv12TexturePool::new(DEFAULT_NV12_POOL_SIZE);
    pool.ensure_size(gpu.device(), w, h).unwrap();
    // Verify 3-slot lease discipline: 3 leases succeed, 4th blocked until drop.
    let lease0 = pool.acquire(1).unwrap();
    let lease1 = pool.acquire(1).unwrap();
    let lease2 = pool.acquire(1).unwrap();
    assert!(pool.acquire(1).is_none());
    drop(lease2);
    drop(lease1);

    let mut vp = Nv12VideoProcessor::new(gpu.device(), gpu.context()).unwrap();
    let extent = vp
        .convert_bgra_to_nv12(&bgra_tex, w, h, DXGI_MODE_ROTATION_IDENTITY, &lease0)
        .unwrap();
    assert_eq!((extent.coded_width, extent.coded_height), (w, h));

    let y_plane = readback_nv12_luma(&gpu, lease0.texture(), w, h);
    let y_at = |x: usize, y: usize| y_plane[y * w as usize + x];
    let bg_y = y_at(10, 10);
    let color_y = y_at(48, 48);
    let mono_y = y_at(128, 48);
    let masked_y = y_at(208, 48);
    println!(
        "GPU cursor NV12 luma: bg={bg_y}, color={color_y}, mono_xor={mono_y}, masked_xor={masked_y} (3 cursors composited in {cursor_us} us)"
    );
    assert!(bg_y < 60, "expected dark background Y < 60, got {bg_y}");
    assert!(
        color_y > 190,
        "expected bright color cursor Y > 190, got {color_y}"
    );
    assert!(
        mono_y > 180,
        "expected bright monochrome XOR cursor Y > 180, got {mono_y}"
    );
    assert!(
        masked_y > 180,
        "expected bright masked XOR cursor Y > 180, got {masked_y}"
    );
    drop(lease0);

    // 2. Odd resolution 1919x1079 -> even-aligned 1920x1080 NV12 conversion (no E_INVALIDARG).
    let odd_tex = gpu.create_owned_bgra_texture(1919, 1079).unwrap();
    pool.ensure_size(gpu.device(), 1920, 1080).unwrap();
    let odd_lease = pool.acquire(2).unwrap();
    let odd_extent = vp
        .convert_bgra_to_nv12(
            &odd_tex,
            1919,
            1079,
            DXGI_MODE_ROTATION_IDENTITY,
            &odd_lease,
        )
        .unwrap();
    assert_eq!(
        (
            odd_extent.visible_width,
            odd_extent.visible_height,
            odd_extent.coded_width,
            odd_extent.coded_height
        ),
        (1919, 1079, 1920, 1080)
    );
    assert!(odd_extent.is_padded());
    drop(odd_lease);

    // 3. Hardware stream rotation (ROTATE90: native 320x180 -> upright 180x320).
    let (nw, nh) = (320u32, 180u32);
    let rot_tex = gpu.create_owned_bgra_texture(nw, nh).unwrap();
    let mut rot_bgra = [16u8, 16, 16, 255].repeat((nw * nh) as usize);
    for y in 0..24usize {
        for x in 0..24usize {
            let off = (y * nw as usize + x) * 4;
            rot_bgra[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
        }
    }
    fill_bgra_texture(&gpu, &rot_tex, nw, nh, &rot_bgra);
    pool.ensure_size(gpu.device(), nh, nw).unwrap();
    let rot_lease = pool.acquire(3).unwrap();
    let rot_extent = vp
        .convert_bgra_to_nv12(&rot_tex, nw, nh, DXGI_MODE_ROTATION_ROTATE90, &rot_lease)
        .unwrap();
    assert_eq!((rot_extent.coded_width, rot_extent.coded_height), (nh, nw));
    let rot_y = readback_nv12_luma(&gpu, rot_lease.texture(), nh, nw);
    // Top-left (0..24, 0..24) rotated 90 deg CW lands at top-right (nh-24..nh, 0..24).
    let top_right_y = rot_y[8 * nh as usize + (nh as usize - 10)];
    let top_left_y = rot_y[8 * nh as usize + 8];
    println!("GPU ROTATE90 luma: top_right={top_right_y}, top_left={top_left_y}");
    assert!(
        top_right_y > 190,
        "expected rotated bright corner at top-right, got {top_right_y}"
    );
    assert!(
        top_left_y < 60,
        "expected dark top-left after ROTATE90, got {top_left_y}"
    );
}

#[test]
#[ignore = "requires a live AMD, NVIDIA or Intel output with hardware H.264 and HEVC MFTs"]
fn probed_vendor_hardware_obeys_hevc_negotiation_on_synthetic_frames() {
    let _dxgi_guard = lock_dxgi_test();
    use std::fs;
    use tailnet_desk_capture::CircuitBreakerState;

    let mut source = MultiMonitorCaptureManager::new().unwrap();
    let monitors = source.list_monitors().unwrap();
    let id = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .expect("active DXGI output required")
        .id;
    source.set_active_monitors(&[id]).unwrap();
    let gpu = source.gpu_device(id).expect("live D3D11 device required");
    let policy = HevcVendorPolicy::AllowProbedVendors;
    let dir = std::env::temp_dir().join(format!("tnd-synthetic-mft-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let role = BreakerRole::ServiceWorker;
    let marker = dir.join(role.marker_file_name());
    let breaker = CrashCircuitBreaker::open_in_dir(&dir, role).unwrap();
    let assert_clean = || {
        let disk: CircuitBreakerState =
            serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
        assert!(disk.in_flight.is_none());
        assert_eq!(disk.consecutive_failures, 0);
        assert_eq!(disk, breaker.state_snapshot());
    };
    let report = probe_gpu_capabilities(&gpu, policy, &breaker);
    println!("Probed adapter: {report:?}");
    assert_eq!(report.adapter_luid, gpu.adapter_luid());
    assert!(report.gpu_h264_verified && report.first_h264_idr_bytes.is_some_and(|n| n > 0));
    assert!(report.gpu_hevc_verified && report.first_hevc_idr_bytes.is_some_and(|n| n > 0));
    assert!(report.advertise_hevc && !report.no_hevc_encoder);
    assert_clean();

    // Exercise the selected device without acquiring a single desktop frame.
    let (width, height) = (1280, 720);
    let texture = gpu.create_owned_bgra_texture(width, height).unwrap();
    let fill = [40u8, 80, 120, 255].repeat((width * height) as usize);
    fill_bgra_texture(&gpu, &texture, width, height, &fill);
    let mut frame = GpuCapturedFrame::from_texture(
        id,
        0,
        1,
        DXGI_MODE_ROTATION_IDENTITY,
        gpu.adapter_luid(),
        texture,
    );
    let mut ladder = GpuLadderEncoder::new(Some(gpu), policy, breaker.clone());
    for (allowed, codec, tier) in [
        (false, OutputCodec::H264, EncoderTier::GpuH264),
        (true, OutputCodec::Hevc, EncoderTier::GpuHevc),
        (false, OutputCodec::H264, EncoderTier::GpuH264),
    ] {
        frame.sequence += 1;
        frame.timestamp_ms += 17;
        ladder.set_viewer_codecs(allowed, true);
        let output = ladder
            .encode_gpu_frame(&frame, || panic!("unexpected CPU fallback"), false)
            .unwrap();
        let EncodedOutput::Bitstream(bs) = output else {
            panic!("expected hardware encoder output");
        };
        assert_eq!(ladder.active_tier(), tier);
        assert_eq!(bs.codec, codec);
        assert!(bs.hardware && bs.is_keyframe && !bs.payload.is_empty());
        assert_clean();

        // Keep the transform alive. Even requested IDRs must not re-arm the marker.
        let modified = fs::metadata(&marker).unwrap().modified().unwrap();
        for request_key in [false, false, true, false] {
            frame.sequence += 1;
            frame.timestamp_ms += 17;
            let output = ladder
                .encode_gpu_frame(&frame, || panic!("unexpected CPU fallback"), request_key)
                .unwrap();
            let EncodedOutput::Bitstream(bs) = output else {
                panic!("expected steady-state hardware output");
            };
            assert_eq!(bs.codec, codec);
            assert!(bs.hardware && !bs.payload.is_empty());
            if request_key {
                assert!(bs.is_keyframe);
            }
            assert_clean();
            assert_eq!(fs::metadata(&marker).unwrap().modified().unwrap(), modified);
        }
    }
    fs::remove_file(marker).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[test]
#[ignore = "requires active Windows GPU and Media Foundation HW H.264/HEVC MFT"]
fn gpu_hevc_and_h264_mft_zero_copy_and_epoch_flush() {
    let _dxgi_guard = lock_dxgi_test();
    let mut source = DxgiFrameSource::new().unwrap();
    let monitors = source.list_monitors().unwrap();
    let monitor = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .expect("no active DXGI monitor");
    source.select_monitor(monitor.id).unwrap();
    let gpu = source.gpu_device().expect("GpuDevice required");

    // 1. Probe capabilities with default AMD-verified vendor policy.
    let breaker = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
    let probe = probe_gpu_capabilities(&gpu, HevcVendorPolicy::VerifiedOnly, &breaker);
    println!("GpuProbeReport: {probe:?}");
    if gpu.vendor() == GpuVendor::Amd {
        assert!(
            probe.gpu_h264_verified,
            "GPU H.264 probe should succeed on AMD"
        );
        assert!(probe.gpu_hevc_verified, "AMD GPU HEVC probe should succeed");
        assert!(
            probe.advertise_hevc,
            "AMD should advertise HEVC under VerifiedOnly policy"
        );
    } else {
        assert!(
            !probe.gpu_h264_verified,
            "unverified vendors must not probe GPU MFTs"
        );
        assert!(!probe.advertise_hevc);
    }

    // 2. Encode 1080p60 IDR + static P-frames on GPU HEVC & GPU H.264 and verify 0 Filler NALs.
    let (w, h) = (1920u32, 1080u32);
    let bgra_tex = gpu.create_owned_bgra_texture(w, h).unwrap();
    let pattern: Vec<u8> = [40u8, 80, 120, 255].repeat((w * h) as usize);
    fill_bgra_texture(&gpu, &bgra_tex, w, h, &pattern);
    let mut pool = Nv12TexturePool::new(DEFAULT_NV12_POOL_SIZE);
    pool.ensure_size(gpu.device(), w, h).unwrap();
    let lease = pool.acquire(1).unwrap();
    let mut vp = Nv12VideoProcessor::new(gpu.device(), gpu.context()).unwrap();
    let extent = vp
        .convert_bgra_to_nv12(&bgra_tex, w, h, DXGI_MODE_ROTATION_IDENTITY, &lease)
        .unwrap();

    for codec in [OutputCodec::Hevc, OutputCodec::H264] {
        let mut session = GpuMftSession::new(&gpu).unwrap();
        let t0 = Instant::now();
        let idr = session
            .encode_nv12(codec, extent, 60, 8_000_000, &lease, 1, true)
            .unwrap();
        let idr_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let t1 = Instant::now();
        let p_frame = session
            .encode_nv12(codec, extent, 60, 8_000_000, &lease, 1, false)
            .unwrap();
        let p_ms = t1.elapsed().as_secs_f64() * 1000.0;

        let idr_nals = split_annex_b_nals(&idr.payload);
        let p_nals = split_annex_b_nals(&p_frame.payload);
        assert!(idr.is_keyframe);
        assert_eq!(idr.codec, codec);
        assert!(idr.hardware);

        match codec {
            OutputCodec::Hevc => {
                let types: Vec<u8> = idr_nals.iter().filter_map(|u| hevc_nal_type(u)).collect();
                let p_types: Vec<u8> = p_nals.iter().filter_map(|u| hevc_nal_type(u)).collect();
                println!(
                    "GPU HEVC ({:?}, peak_vbr={:?}): IDR={}B ({idr_ms:.2}ms) nals={types:?}, P={}B ({p_ms:.2}ms) nals={p_types:?}",
                    session.active_encoder_name(),
                    session.active_peak_vbr(),
                    idr.payload.len(),
                    p_frame.payload.len()
                );
                assert!(types.contains(&32) && types.contains(&33) && types.contains(&34));
                assert!(types.contains(&19) || types.contains(&20));
                assert!(
                    !types.contains(&HEVC_NAL_FILLER),
                    "HEVC IDR must have 0 Filler NALs"
                );
                assert!(
                    !p_types.contains(&HEVC_NAL_FILLER),
                    "HEVC P-frame must have 0 Filler NALs"
                );
            }
            OutputCodec::H264 => {
                let types: Vec<u8> = idr_nals.iter().filter_map(|u| h264_nal_type(u)).collect();
                let p_types: Vec<u8> = p_nals.iter().filter_map(|u| h264_nal_type(u)).collect();
                println!(
                    "GPU H.264 ({:?}, peak_vbr={:?}): IDR={}B ({idr_ms:.2}ms) nals={types:?}, P={}B ({p_ms:.2}ms) nals={p_types:?}",
                    session.active_encoder_name(),
                    session.active_peak_vbr(),
                    idr.payload.len(),
                    p_frame.payload.len()
                );
                assert!(types.contains(&7) && types.contains(&8) && types.contains(&5));
                assert!(
                    !types.contains(&H264_NAL_FILLER),
                    "H.264 IDR must have 0 Filler NALs"
                );
                assert!(
                    !p_types.contains(&H264_NAL_FILLER),
                    "H.264 P-frame must have 0 Filler NALs"
                );
            }
        }
        assert!(
            p_frame.payload.len() < 4096,
            "Static 1080p60 P-frame should be compact under PeakConstrainedVBR (got {}B)",
            p_frame.payload.len()
        );

        // 3. Epoch flush must reject stale epoch-1 lease and emit a fresh IDR tagged with epoch=2.
        session.flush_for_epoch(2).unwrap();
        let stale = session.encode_nv12(codec, extent, 60, 8_000_000, &lease, 2, false);
        assert!(
            matches!(
                stale,
                Err(CaptureError::StaleEpoch {
                    frame_epoch: 1,
                    current_epoch: 2
                })
            ),
            "stale epoch-1 NV12 lease must be rejected after flush_for_epoch(2): {stale:?}"
        );
        let stale_epoch_call = session.encode_nv12(codec, extent, 60, 8_000_000, &lease, 1, false);
        assert!(matches!(
            stale_epoch_call,
            Err(CaptureError::StaleEpoch {
                frame_epoch: 1,
                current_epoch: 2
            })
        ));
        let mut pool2 = Nv12TexturePool::new(DEFAULT_NV12_POOL_SIZE);
        pool2.ensure_size(gpu.device(), w, h).unwrap();
        let lease2 = pool2.acquire(2).unwrap();
        vp.convert_bgra_to_nv12(&bgra_tex, w, h, DXGI_MODE_ROTATION_IDENTITY, &lease2)
            .unwrap();
        let after_flush = session
            .encode_nv12(codec, extent, 60, 8_000_000, &lease2, 2, false)
            .unwrap();
        assert_eq!(after_flush.epoch, 2);
        assert!(
            after_flush.is_keyframe,
            "First frame after epoch flush must be IDR"
        );
    }

    // 4. Two concurrent fresh MFTEnum2 HEVC sessions must both emit IDR (no COM singleton aliasing).
    let mut s_a = GpuMftSession::new(&gpu).unwrap();
    let mut s_b = GpuMftSession::new(&gpu).unwrap();
    let idr_a = s_a
        .encode_nv12(OutputCodec::Hevc, extent, 60, 8_000_000, &lease, 1, true)
        .unwrap();
    let idr_b = s_b
        .encode_nv12(OutputCodec::Hevc, extent, 60, 8_000_000, &lease, 1, true)
        .unwrap();
    assert!(idr_a.is_keyframe && idr_b.is_keyframe);
    drop(s_a);
    drop(s_b);

    // 5. Existing MfH264Encoder with PeakConstrainedVBR + Filler stripping must emit 0 Filler NALs.
    let t_mf = Instant::now();
    let mut cpu_mf = MfH264Encoder::new().unwrap();
    println!(
        "MfH264Encoder::new() took {:.2}ms",
        t_mf.elapsed().as_secs_f64() * 1000.0
    );
    let mut raw = RawFrame {
        sequence: 1,
        monitor_id: 0,
        width: 640,
        height: 480,
        stride: 640 * 4,
        timestamp_ms: 1,
        bgra: [50u8, 60, 70, 255].repeat(640 * 480),
        dirty_rects: Vec::new(),
        cursor: None,
        cursor_rect: None,
    };
    let t_h0 = Instant::now();
    let h0 = match cpu_mf.encode(&raw, true) {
        Ok(f) => f,
        Err(e) => panic!(
            "MfH264Encoder IDR failed after {:.2}ms: {e}",
            t_h0.elapsed().as_secs_f64() * 1000.0
        ),
    };
    println!(
        "MfH264Encoder IDR took {:.2}ms (hw={:?})",
        t_h0.elapsed().as_secs_f64() * 1000.0,
        cpu_mf.hardware_active()
    );
    raw.sequence = 2;
    let h1 = cpu_mf.encode(&raw, false).unwrap();
    let h0_nals: Vec<u8> = split_annex_b_nals(&h0.payload)
        .iter()
        .filter_map(|u| h264_nal_type(u))
        .collect();
    let h1_nals: Vec<u8> = split_annex_b_nals(&h1.payload)
        .iter()
        .filter_map(|u| h264_nal_type(u))
        .collect();
    println!(
        "Legacy MfH264Encoder PeakConstrainedVBR: IDR={}B nals={h0_nals:?}, P={}B nals={h1_nals:?}",
        h0.payload.len(),
        h1.payload.len()
    );
    assert!(!h0_nals.contains(&H264_NAL_FILLER));
    assert!(!h1_nals.contains(&H264_NAL_FILLER));
    assert!(h1.payload.len() < 4096);

    // 6. Live desktop capture_gpu_frame + GpuLadderEncoder end-to-end.
    let mut ladder = GpuLadderEncoder::new(
        Some(gpu.clone()),
        HevcVendorPolicy::VerifiedOnly,
        CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
    );
    // Fail-closed default: HEVC only after explicit negotiation.
    ladder.set_viewer_codecs(true, true);
    let mut gpu_frame = None;
    for _ in 0..5 {
        if let Some(f) = source.capture_gpu_frame(300).unwrap() {
            gpu_frame = Some(f);
            break;
        }
    }
    if let Some(frame) = gpu_frame {
        let out = ladder
            .encode_gpu_frame(&frame, || source.readback_gpu_frame(&frame), true)
            .unwrap();
        match out {
            EncodedOutput::Bitstream(bs) => {
                println!(
                    "Live GpuLadderEncoder: tier={:?}, codec={:?}, {}x{}, {}B, idr={}, cursor={:?}",
                    ladder.active_tier(),
                    bs.codec,
                    bs.visible_width,
                    bs.visible_height,
                    bs.payload.len(),
                    bs.is_keyframe,
                    frame.cursor
                );
                assert!(bs.is_keyframe);
                assert!(bs.hardware);
                if gpu.vendor() == GpuVendor::Amd {
                    assert_eq!(ladder.active_tier(), EncoderTier::GpuHevc);
                    assert_eq!(bs.codec, OutputCodec::Hevc);
                }
            }
            EncodedOutput::Tiles(_) => panic!("expected GPU bitstream on live desktop frame"),
        }
    } else {
        println!("Live desktop had no present during 1.5s window (idle screen); synthetic GPU tests verified all paths");
    }

    // 7. Cross-thread Send (`spawn_blocking` pattern) + codec switch keyframe guarantee + GpuDevice::readback_bgra.
    if gpu.vendor() == GpuVendor::Amd {
        let mut syn_frame = GpuCapturedFrame::from_texture(
            0,
            1,
            10,
            DXGI_MODE_ROTATION_IDENTITY,
            gpu.adapter_luid(),
            bgra_tex.clone(),
        );
        syn_frame.timestamp_ms = 100;
        let mut moved_ladder = GpuLadderEncoder::new(
            Some(gpu.clone()),
            HevcVendorPolicy::VerifiedOnly,
            CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
        );
        // Fail-closed default: HEVC off -> starts on GPU H.264 on AMD.
        assert_eq!(moved_ladder.viewer_codecs(), (false, true));
        let gpu_bg = gpu.clone();
        let frame_bg = syn_frame.clone();
        std::thread::spawn(move || {
            // 1) Default GPU H.264 IDR
            let out0 = moved_ladder
                .encode_gpu_frame(&frame_bg, || gpu_bg.readback_bgra(&frame_bg), false)
                .unwrap();
            let EncodedOutput::Bitstream(bs0) = out0 else {
                panic!("expected GPU H.264 bitstream");
            };
            assert_eq!(bs0.codec, OutputCodec::H264);
            assert!(bs0.is_keyframe);
            assert_eq!(bs0.epoch, 10);

            // 2) Enable HEVC -> codec switch MUST occur on a keyframe (IDR)
            moved_ladder.set_viewer_codecs(true, true);
            let out1 = moved_ladder
                .encode_gpu_frame(&frame_bg, || gpu_bg.readback_bgra(&frame_bg), false)
                .unwrap();
            let EncodedOutput::Bitstream(bs1) = out1 else {
                panic!("expected GPU HEVC bitstream");
            };
            assert_eq!(bs1.codec, OutputCodec::Hevc);
            assert!(bs1.is_keyframe, "H.264 -> HEVC switch must emit IDR");

            // 3) Disable HEVC -> downgrade back to GPU H.264 MUST occur on a keyframe (IDR)
            moved_ladder.set_viewer_codecs(false, true);
            let out2 = moved_ladder
                .encode_gpu_frame(&frame_bg, || gpu_bg.readback_bgra(&frame_bg), false)
                .unwrap();
            let EncodedOutput::Bitstream(bs2) = out2 else {
                panic!("expected GPU H.264 bitstream after HEVC off");
            };
            assert_eq!(bs2.codec, OutputCodec::H264);
            assert!(bs2.is_keyframe, "HEVC -> H.264 downgrade must emit IDR");

            // 4) Independent readback_bgra on encoder thread without capture source
            let rb = gpu_bg.readback_bgra(&frame_bg).unwrap();
            assert_eq!((rb.width, rb.height), (w, h));
            assert_eq!(&rb.bgra[..4], &[40, 80, 120, 255]);
        })
        .join()
        .unwrap();
    }
}

/// The first picture of every monitor, without waiting for one on which something moves.
#[test]
#[ignore = "requires active Windows displays and reads desktop frames into memory"]
fn the_first_picture_of_a_still_monitor_fits_the_gpu_encoder() {
    let _dxgi_guard = lock_dxgi_test();
    let mut source = MultiMonitorCaptureManager::new().unwrap();
    let monitors = source.list_monitors().unwrap();
    let ids: Vec<_> = monitors.iter().take(4).map(|m| m.id).collect();
    source.set_active_monitors(&ids).unwrap();
    source.invalidate_epoch(3);
    for monitor in &monitors[..ids.len()] {
        let raw = source.snapshot_or_gdi_frame(monitor.id).unwrap();
        println!(
            "monitor {}: {:?}",
            monitor.id,
            source.picture_source(monitor.id)
        );
        let Some((frame, gpu)) = source.upload(&raw) else {
            println!("monitor {}: no video on its GPU", monitor.id);
            continue;
        };
        let mut ladder = GpuLadderEncoder::new(
            Some(gpu.clone()),
            HevcVendorPolicy::VerifiedOnly,
            CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
        );
        ladder.set_viewer_codecs(true, true);
        let sent = ladder
            .encode_gpu_frame(&frame, || gpu.readback_bgra(&frame), true)
            .unwrap();
        println!("monitor {}: {:?}", monitor.id, ladder.active_tier());
        if gpu.vendor() == GpuVendor::Amd {
            let EncodedOutput::Bitstream(sent) = sent else {
                panic!("tiles");
            };
            assert_eq!(ladder.active_tier(), EncoderTier::GpuHevc);
            assert!(sent.is_keyframe && sent.hardware);
            assert_eq!(
                (sent.visible_width, sent.visible_height, sent.epoch),
                (monitor.width, monitor.height, 3)
            );
            // What the GPU reads on the screen later goes on without a new start.
            if let Ok(Some(next)) = source.capture_monitor_gpu(monitor.id, 300, false) {
                let next = ladder
                    .encode_gpu_frame(&next, || gpu.readback_bgra(&next), false)
                    .unwrap();
                let EncodedOutput::Bitstream(next) = next else {
                    panic!("tiles");
                };
                println!("monitor {}: then keyframe={}", monitor.id, next.is_keyframe);
                assert!(!next.is_keyframe);
            }
        }
    }
}

#[test]
#[ignore = "requires active Windows GPU and DXGI displays"]
fn epoch_invalidation_discards_cached_textures_and_stale_frames() {
    let _dxgi_guard = lock_dxgi_test();
    let mut source = DxgiFrameSource::new().unwrap();
    let monitors = source.list_monitors().unwrap();
    let monitor = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .expect("no active DXGI monitor");
    source.select_monitor(monitor.id).unwrap();
    let gpu = source.gpu_device().expect("GpuDevice required");

    // 1. CPU capture -> cached snapshot exists -> invalidate_epoch(2) clears it immediately.
    let _ = source.capture_frame(1000).unwrap();
    source.invalidate_epoch(2);
    assert_eq!(source.epoch(), 2);
    assert!(
        source.snapshot_cached_frame().is_none(),
        "snapshot_cached_frame must return None after invalidate_epoch"
    );

    // 2. GPU capture (if desktop presents during probe) -> invalidate_epoch(3) discards
    //    GPU clean/composited textures so pointer-only refresh cannot replay old texture.
    let mut live_e2 = None;
    for _ in 0..3 {
        if let Some(f) = source.capture_gpu_frame(200).unwrap() {
            live_e2 = Some(f);
            break;
        }
    }
    if let Some(old_frame) = live_e2 {
        assert_eq!(old_frame.epoch, 2);
        let old_ptr = old_frame.bgra_texture.as_raw();
        source.invalidate_epoch(3);
        assert_eq!(source.epoch(), 3);
        assert!(source.snapshot_cached_frame().is_none());
        // Toggling cursor must NOT trigger a pointer-only refresh using old clean_bgra.
        source.set_capture_cursor(false);
        if let Some(next_frame) = source.capture_gpu_frame(0).unwrap() {
            assert_eq!(next_frame.epoch, 3);
            assert_ne!(
                next_frame.bgra_texture.as_raw(),
                old_ptr,
                "post-invalidation frame must never reuse previous-epoch GPU texture"
            );
        }
    }

    // 3. Synthetic end-to-end GpuLadderEncoder::flush_epoch on real AMD GPU:
    //    encode epoch 1 (IDR + P), flush_epoch(2) (MFT flush + NV12 pool reset + VP recreate),
    //    verify epoch-1 frame is rejected without readback, and epoch-2 emits fresh IDR.
    let (w, h) = (1280u32, 720u32);
    let tex1 = gpu.create_owned_bgra_texture(w, h).unwrap();
    let tex2 = gpu.create_owned_bgra_texture(w, h).unwrap();
    fill_bgra_texture(
        &gpu,
        &tex1,
        w,
        h,
        &[20u8, 30, 40, 255].repeat((w * h) as usize),
    );
    fill_bgra_texture(
        &gpu,
        &tex2,
        w,
        h,
        &[180u8, 190, 200, 255].repeat((w * h) as usize),
    );
    let mut frame_e1 = GpuCapturedFrame::from_texture(
        monitor.id,
        1,
        1,
        DXGI_MODE_ROTATION_IDENTITY,
        gpu.adapter_luid(),
        tex1,
    );
    frame_e1.timestamp_ms = 1;
    let mut frame_e2 = GpuCapturedFrame::from_texture(
        monitor.id,
        2,
        2,
        DXGI_MODE_ROTATION_IDENTITY,
        gpu.adapter_luid(),
        tex2,
    );
    frame_e2.timestamp_ms = 1;

    let mut ladder = GpuLadderEncoder::new(
        Some(gpu.clone()),
        HevcVendorPolicy::VerifiedOnly,
        CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default()),
    );
    ladder.set_viewer_codecs(true, true);
    let out1 = ladder
        .encode_gpu_frame(&frame_e1, || gpu.readback_bgra(&frame_e1), false)
        .unwrap();
    let EncodedOutput::Bitstream(bs1) = out1 else {
        panic!("expected bitstream");
    };
    assert_eq!(bs1.epoch, 1);
    assert!(bs1.is_keyframe);
    let out1_p = ladder
        .encode_gpu_frame(&frame_e1, || gpu.readback_bgra(&frame_e1), false)
        .unwrap();
    assert!(matches!(out1_p, EncodedOutput::Bitstream(_)));

    ladder.flush_epoch(2);
    let mut fallback_ran = false;
    let err = ladder
        .encode_gpu_frame(
            &frame_e1,
            || {
                fallback_ran = true;
                gpu.readback_bgra(&frame_e1)
            },
            false,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        CaptureError::StaleEpoch {
            frame_epoch: 1,
            current_epoch: 2
        }
    ));
    assert!(
        !fallback_ran,
        "stale epoch frame must be discarded before readback"
    );

    let out2 = ladder
        .encode_gpu_frame(&frame_e2, || gpu.readback_bgra(&frame_e2), false)
        .unwrap();
    let EncodedOutput::Bitstream(bs2) = out2 else {
        panic!("expected bitstream after flush_epoch");
    };
    assert_eq!(bs2.epoch, 2);
    assert!(
        bs2.is_keyframe,
        "first output after flush_epoch must be IDR"
    );
    if gpu.vendor() == GpuVendor::Amd {
        assert_eq!(bs2.codec, OutputCodec::Hevc);
    }

    // 4. MultiMonitorCaptureManager::invalidate_epoch clears all active monitors.
    drop(source);
    let mut mgr = MultiMonitorCaptureManager::new().unwrap();
    let ids: Vec<u32> = mgr
        .list_monitors()
        .unwrap()
        .iter()
        .take(4)
        .map(|m| m.id)
        .collect();
    mgr.set_active_monitors(&ids).unwrap();
    for &id in &ids {
        let _ = mgr.capture_monitor(id, 500).unwrap();
    }
    mgr.invalidate_epoch(9);
    assert_eq!(mgr.epoch(), 9);
    for &id in &ids {
        assert!(
            mgr.snapshot_cached_frame(id).is_none(),
            "monitor {id} cached frame must be cleared by invalidate_epoch"
        );
    }
    println!(
        "Epoch invalidation HW check passed on {} ({} monitors)",
        gpu.adapter_name(),
        ids.len()
    );
}

#[test]
#[ignore = "requires active Windows GPU and filesystem junction support"]
fn circuit_breaker_open_in_dir_reparse_rejection_and_clean_shutdown_hw() {
    let _dxgi_guard = lock_dxgi_test();
    let root = std::env::temp_dir().join(format!("tailnet_desk_hw_breaker_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let safe_dir = root.join("acl_store");
    let real_target = root.join("real_target");
    let junction_dir = root.join("junction_store");
    std::fs::create_dir_all(&safe_dir).unwrap();
    std::fs::create_dir_all(&real_target).unwrap();

    struct DirCleanup(std::path::PathBuf);
    impl Drop for DirCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = DirCleanup(root.clone());

    // 1. Reparse point / junction rejection.
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&junction_dir)
        .arg(&real_target)
        .output()
        .unwrap();
    assert!(status.status.success(), "mklink /J failed");
    assert!(
        CrashCircuitBreaker::open_in_dir(&junction_dir, BreakerRole::ServiceWorker).is_err(),
        "open_in_dir must reject junction directory"
    );
    assert!(!real_target.join("gpu_breaker_service.json").exists());

    // 2. Real GPU probe guarded by ServiceWorker marker + distinct InAppHost marker.
    let mut source = DxgiFrameSource::new().unwrap();
    let monitors = source.list_monitors().unwrap();
    let monitor = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .expect("no active DXGI monitor");
    source.select_monitor(monitor.id).unwrap();
    let gpu = source.gpu_device().expect("GpuDevice required");

    let svc_cb = CrashCircuitBreaker::open_in_dir(&safe_dir, BreakerRole::ServiceWorker).unwrap();
    let inapp_cb = CrashCircuitBreaker::open_in_dir(&safe_dir, BreakerRole::InAppHost).unwrap();
    let probe = probe_gpu_capabilities(&gpu, HevcVendorPolicy::VerifiedOnly, &svc_cb);
    if gpu.vendor() == GpuVendor::Amd {
        assert!(probe.gpu_hevc_verified && probe.advertise_hevc);
        assert!(safe_dir.join("gpu_breaker_service.json").is_file());
    }

    // 3. Clean shutdown clears residual in_flight without counting a crash.
    std::mem::forget(
        svc_cb
            .begin_gpu_attempt("hevc", gpu.adapter_luid().as_u64())
            .unwrap(),
    );
    svc_cb.mark_clean_shutdown();
    let svc_reopened =
        CrashCircuitBreaker::open_in_dir(&safe_dir, BreakerRole::ServiceWorker).unwrap();
    assert_eq!(svc_reopened.status().consecutive_failures, 0);
    assert!(svc_reopened.allow_gpu());

    // 4. Two hard crashes trip ServiceWorker breaker, drop ladder to CPU fallback,
    //    while InAppHost role remains unaffected.
    std::mem::forget(
        svc_reopened
            .begin_gpu_attempt("hevc", gpu.adapter_luid().as_u64())
            .unwrap(),
    );
    let svc_boot2 =
        CrashCircuitBreaker::open_in_dir(&safe_dir, BreakerRole::ServiceWorker).unwrap();
    assert_eq!(svc_boot2.status().consecutive_failures, 1);
    std::mem::forget(
        svc_boot2
            .begin_gpu_attempt("hevc", gpu.adapter_luid().as_u64())
            .unwrap(),
    );
    let svc_tripped =
        CrashCircuitBreaker::open_in_dir(&safe_dir, BreakerRole::ServiceWorker).unwrap();
    assert!(!svc_tripped.allow_gpu());
    assert!(!svc_tripped.allow_hevc());
    assert!(
        inapp_cb.allow_gpu(),
        "InAppHost marker must be isolated from ServiceWorker"
    );

    let blocked_probe = probe_gpu_capabilities(&gpu, HevcVendorPolicy::VerifiedOnly, &svc_tripped);
    assert!(!blocked_probe.gpu_h264_verified);
    assert!(!blocked_probe.gpu_hevc_verified);
    assert!(!blocked_probe.advertise_hevc);

    let (w, h) = (320u32, 180u32);
    let tex = gpu.create_owned_bgra_texture(w, h).unwrap();
    fill_bgra_texture(
        &gpu,
        &tex,
        w,
        h,
        &[80u8, 90, 100, 255].repeat((w * h) as usize),
    );
    let mut frame = GpuCapturedFrame::from_texture(
        monitor.id,
        1,
        1,
        DXGI_MODE_ROTATION_IDENTITY,
        gpu.adapter_luid(),
        tex,
    );
    frame.timestamp_ms = 1;
    let mut ladder = GpuLadderEncoder::new(
        Some(gpu.clone()),
        HevcVendorPolicy::VerifiedOnly,
        svc_tripped,
    );
    ladder.set_viewer_codecs(true, true);
    let out = ladder
        .encode_gpu_frame(&frame, || gpu.readback_bgra(&frame), true)
        .unwrap();
    assert!(
        matches!(
            ladder.active_tier(),
            EncoderTier::CpuH264 | EncoderTier::DirtyRectZlib
        ),
        "tripped circuit breaker must force CPU fallback, got {:?}",
        ladder.active_tier()
    );
    assert!(matches!(
        out,
        EncodedOutput::Bitstream(_) | EncodedOutput::Tiles(_)
    ));
    println!(
        "Circuit breaker HW check passed: tripped ladder fell back to {:?}",
        ladder.active_tier()
    );
}

#[test]
#[ignore = "requires active Windows GPU and Media Foundation HW H.264/HEVC MFT"]
fn gpu_concurrent_bgra_pool_and_mft_encode_stress() {
    let _dxgi_guard = lock_dxgi_test();
    use std::{
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc, Condvar, Mutex,
        },
        time::Duration,
    };
    use windows::core::IUnknown;

    struct StopOnDrop(Arc<AtomicBool>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    let mut source = DxgiFrameSource::new().unwrap();
    let monitors = source.list_monitors().unwrap();
    let monitor = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .expect("no active DXGI monitor");
    source.select_monitor(monitor.id).unwrap();
    let gpu = source.gpu_device().expect("GpuDevice required");
    assert!(gpu.video_supported());
    assert!(gpu.multithread_protected());

    // If the live desktop presents during a brief probe, confirm capture_gpu_frame
    // attaches a pooled BgraLease rather than returning clean_bgra directly.
    for _ in 0..3 {
        if let Some(live) = source.capture_gpu_frame(150).unwrap() {
            assert!(
                live.bgra_lease().is_some_and(|l| l.is_pooled()),
                "live capture_gpu_frame must hand out a pooled BgraLease"
            );
            break;
        }
    }

    let (w, h) = (1920u32, 1080u32);
    let mailbox: Arc<(Mutex<Option<GpuCapturedFrame>>, Condvar)> =
        Arc::new((Mutex::new(None), Condvar::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let encoding_active = Arc::new(AtomicBool::new(false));
    let _stop_on_drop = StopOnDrop(Arc::clone(&stop));
    let produced = Arc::new(AtomicUsize::new(0));
    let fallbacks = Arc::new(AtomicUsize::new(0));

    // Pre-populate 4 distinct 1080p BGRA source textures so Thread 1 hammers GPU->GPU
    // CopyResource + split cursor compositing continuously (simulating active 60+ FPS
    // window drags without CPU allocation overhead).
    let sources: Vec<ID3D11Texture2D> = [
        [20u8, 40, 180, 255],
        [40, 180, 60, 255],
        [200, 90, 30, 255],
        [140, 50, 200, 255],
    ]
    .into_iter()
    .map(|px| {
        let tex = gpu.create_owned_bgra_texture(w, h).unwrap();
        let buf = px.repeat((w * h) as usize);
        let _ctx = gpu.lock_context();
        fill_bgra_texture(&gpu, &tex, w, h, &buf);
        tex
    })
    .collect();

    // Thread 1: high-rate capture producer mirroring production `read_gpu_before_release`
    // + `compose_gpu_frame` (CopyResource(clean_bgra, src) -> split cursor patch from
    // `clean_bgra` with Map outside `context_lock` -> CopyResource(lease, clean_bgra) +
    // upload_prepared_patch under brief `context_lock`) while Thread 2 concurrently runs
    // VideoProcessorBlt + live MFT H.264/HEVC encoding on the exact same `GpuDevice`.
    let gpu_prod = gpu.clone();
    let mailbox_prod = Arc::clone(&mailbox);
    let stop_prod = Arc::clone(&stop);
    let encoding_active_prod = Arc::clone(&encoding_active);
    let produced_prod = Arc::clone(&produced);
    let fallbacks_prod = Arc::clone(&fallbacks);
    let monitor_id = monitor.id;
    let producer = std::thread::spawn(move || {
        let clean_bgra = gpu_prod.create_owned_bgra_texture(w, h).unwrap();
        let clean_ptr = clean_bgra.as_raw() as usize;
        let mut bgra_pool = BgraPool::new(DEFAULT_BGRA_POOL_SIZE);
        bgra_pool.ensure_size(gpu_prod.device(), w, h).unwrap();
        let mut cursor_compositor = GpuCursorCompositor::new();
        let cursor_shape = PointerShapeData {
            kind: PointerShapeKind::Color,
            width: 32,
            height: 32,
            pitch: 32 * 4,
            data: [255u8, 255, 255, 255].repeat(32 * 32),
        };

        let mut seq = 0u64;
        let mut active_capture_us: Vec<u64> = Vec::with_capacity(512);
        while !stop_prod.load(Ordering::Acquire) {
            seq += 1;
            let src = &sources[(seq as usize) % sources.len()];
            let frame_start = Instant::now();

            // 1. Acquire step: CopyResource(clean_bgra, src) under brief context lock.
            {
                let _ctx = gpu_prod.lock_context();
                // SAFETY: Same-device 1080p BGRA textures serialized under context_lock.
                unsafe {
                    gpu_prod.context().CopyResource(&clean_bgra, src);
                }
            }

            let lease = bgra_pool.acquire(gpu_prod.device()).unwrap();
            assert_ne!(
                lease.texture().as_raw() as usize,
                clean_ptr,
                "clean_bgra must never be handed out"
            );
            if lease.is_fallback() {
                fallbacks_prod.fetch_add(1, Ordering::Relaxed);
            }

            let cursor_x = ((seq * 13) % u64::from(w - 32)) as i32;
            let cursor_y = ((seq * 7) % u64::from(h - 32)) as i32;

            // 2. Stage cursor patch from `clean_bgra` and blend via Map(READ_WRITE)
            //    WITHOUT holding `context_lock`.
            let prepared_patch = cursor_compositor
                .prepare_patch_from_source(
                    gpu_prod.device(),
                    gpu_prod.context(),
                    Some(&gpu_prod),
                    &clean_bgra,
                    w,
                    h,
                    DXGI_MODE_ROTATION_IDENTITY,
                    CursorOverlay {
                        position: CursorState {
                            x: cursor_x,
                            y: cursor_y,
                            visible: true,
                        },
                        shape: &cursor_shape,
                    },
                )
                .unwrap()
                .expect("visible cursor patch");

            // 3. Brief GPU-enqueue-only `context_lock` (zero Map): copy full frame
            //    into lease and overlay the prepared cursor patch.
            {
                let _ctx = gpu_prod.lock_context();
                // SAFETY: Same-device 1080p BGRA textures serialized under context_lock.
                unsafe {
                    gpu_prod
                        .context()
                        .CopyResource(lease.texture(), &clean_bgra);
                }
                cursor_compositor
                    .upload_prepared_patch(gpu_prod.context(), lease.texture(), &prepared_patch)
                    .unwrap();
            }

            let frame_us = frame_start.elapsed().as_micros() as u64;
            if encoding_active_prod.load(Ordering::Acquire) {
                active_capture_us.push(frame_us);
            }

            let mut frame = GpuCapturedFrame::from_lease(
                monitor_id,
                seq,
                1,
                DXGI_MODE_ROTATION_IDENTITY,
                gpu_prod.adapter_luid(),
                lease,
            );
            frame.cursor_rect = Some(prepared_patch.upright);

            let (lock, cvar) = &*mailbox_prod;
            let mut slot = lock.lock().unwrap();
            *slot = Some(frame);
            cvar.notify_one();
            drop(slot);

            produced_prod.fetch_add(1, Ordering::Relaxed);
            std::thread::yield_now();
        }
        // Clear any final unconsumed mailbox frame and verify every pool slot returned.
        {
            let (lock, _) = &*mailbox_prod;
            *lock.lock().unwrap() = None;
        }
        assert_eq!(
            bgra_pool.in_use_count(),
            0,
            "all BGRA pool slots must return once consumer & mailbox drop"
        );
        active_capture_us
    });

    // Thread 2: VideoProcessorBlt (with Flush under lock_context) + live HW H.264 & HEVC MFTs
    // + periodic readback_bgra on the EXACT SAME GpuDevice & shared IMFDXGIDeviceManager.
    let started = Instant::now();
    let mut vp = Nv12VideoProcessor::for_gpu_device(&gpu).unwrap();
    let mut nv12_pool = Nv12TexturePool::new(DEFAULT_NV12_POOL_SIZE);
    nv12_pool.ensure_size(gpu.device(), w, h).unwrap();

    let codecs = if gpu.vendor() == GpuVendor::Amd {
        vec![OutputCodec::H264, OutputCodec::Hevc]
    } else {
        vec![OutputCodec::H264, OutputCodec::H264]
    };
    const FRAMES_PER_CODEC: usize = 60;
    let mut total_encoded = 0usize;
    let mut total_readbacks = 0usize;
    let mut total_bytes = 0usize;
    let mut total_vp_us = 0u64;
    let mut total_encode_us = 0u64;
    let mut first_mgr_ptr: Option<usize> = None;

    encoding_active.store(true, Ordering::Release);
    for codec in codecs {
        let mut session = GpuMftSession::new(&gpu).unwrap();
        assert!(gpu.has_dxgi_device_manager());
        assert!(
            !gpu.lock_context().mf_locked(),
            "lock_context() must never acquire IMFDXGIDeviceManager::LockDevice"
        );
        let mgr = gpu.dxgi_device_manager().unwrap();
        let mgr_unk: IUnknown = mgr.cast().unwrap();
        let mgr_ptr = mgr_unk.as_raw() as usize;
        if let Some(prev) = first_mgr_ptr {
            assert_eq!(
                mgr_ptr, prev,
                "all GpuMftSessions on the same GpuDevice must share one IMFDXGIDeviceManager"
            );
        } else {
            first_mgr_ptr = Some(mgr_ptr);
        }

        for i in 0..FRAMES_PER_CODEC {
            let frame = {
                let (lock, cvar) = &*mailbox;
                let guard = lock.lock().unwrap();
                let (mut guard, timeout) = cvar
                    .wait_timeout_while(guard, Duration::from_secs(5), |slot| slot.is_none())
                    .unwrap();
                assert!(
                    !timeout.timed_out(),
                    "deadlock or producer stall waiting for BGRA frame {i} ({codec:?})"
                );
                guard.take().unwrap()
            };

            let nv12_lease = nv12_pool.acquire(1).expect("NV12 slot available");
            let vp_start = Instant::now();
            let extent = vp
                .convert_bgra_to_nv12(
                    &frame.bgra_texture,
                    frame.native_width,
                    frame.native_height,
                    frame.rotation,
                    &nv12_lease,
                )
                .unwrap();
            total_vp_us += vp_start.elapsed().as_micros() as u64;

            if i % 15 == 0 {
                let rb = gpu.readback_bgra(&frame).unwrap();
                assert_eq!((rb.width, rb.height), (w, h));
                let rect = frame.cursor_rect.expect("cursor_rect attached");
                let px_off =
                    ((rect.y + 8) as usize * rb.width as usize + (rect.x + 8) as usize) * 4;
                assert_eq!(
                    &rb.bgra[px_off..px_off + 3],
                    &[255, 255, 255],
                    "composited white cursor must be present on leased BGRA frame"
                );
                total_readbacks += 1;
            }

            let enc_start = Instant::now();
            let bs = session
                .encode_nv12(codec, extent, 60, 8_000_000, &nv12_lease, 1, i == 0)
                .unwrap();
            total_encode_us += enc_start.elapsed().as_micros() as u64;
            assert!(!bs.payload.is_empty());
            assert!(bs.hardware);
            if i == 0 {
                assert!(bs.is_keyframe, "first {codec:?} frame must be IDR");
            }
            total_encoded += 1;
            total_bytes += bs.payload.len();
            // Dropping `nv12_lease` and `frame` releases both pools cleanly.
        }
    }
    encoding_active.store(false, Ordering::Release);

    stop.store(true, Ordering::Release);
    let mut active_capture_us = producer.join().expect("producer thread panicked");
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let total_produced = produced.load(Ordering::Acquire);
    let total_fallbacks = fallbacks.load(Ordering::Acquire);
    assert_eq!(total_encoded, FRAMES_PER_CODEC * 2);
    assert!(total_produced >= total_encoded);
    assert!(
        !active_capture_us.is_empty(),
        "producer must capture frames while MFT is actively encoding"
    );

    active_capture_us.sort_unstable();
    let sample_count = active_capture_us.len();
    let avg_cap_ms =
        (active_capture_us.iter().copied().sum::<u64>() as f64 / sample_count as f64) / 1000.0;
    let p50_cap_ms = active_capture_us[sample_count / 2] as f64 / 1000.0;
    let p95_cap_ms = active_capture_us[(sample_count * 95) / 100] as f64 / 1000.0;
    let max_cap_ms = *active_capture_us.last().unwrap() as f64 / 1000.0;
    let avg_vp_ms = (total_vp_us as f64 / total_encoded as f64) / 1000.0;
    let avg_enc_ms = (total_encode_us as f64 / total_encoded as f64) / 1000.0;

    println!(
        "Concurrent 1080p GPU stress passed on {}: encoded={} frames (H.264+HEVC, {} bytes, avg_vp={:.2}ms, avg_enc={:.2}ms), produced={} BGRA frames (active_samples={}, fallbacks={}), capture+cursor avg={:.2}ms p50={:.2}ms p95={:.2}ms max={:.2}ms, readbacks={}, elapsed={:.1}ms",
        gpu.adapter_name(),
        total_encoded,
        total_bytes,
        avg_vp_ms,
        avg_enc_ms,
        total_produced,
        sample_count,
        total_fallbacks,
        avg_cap_ms,
        p50_cap_ms,
        p95_cap_ms,
        max_cap_ms,
        total_readbacks,
        elapsed_ms
    );
    assert!(
        avg_cap_ms < 10.0,
        "average capture+cursor latency during concurrent MFT encode must stay well under 10ms (got {avg_cap_ms:.2}ms, p95={p95_cap_ms:.2}ms, max={max_cap_ms:.2}ms)"
    );
}

#[test]
#[ignore = "requires active Windows GPU (e.g. AMD Radeon 780M) for pixel-level cursor ghost verification"]
fn gpu_cursor_move_hide_and_bgra_pool_reuse_leaves_zero_ghost_pixels() {
    let _dxgi_guard = lock_dxgi_test();
    let mut source = DxgiFrameSource::new().unwrap();
    let monitors = source.list_monitors().unwrap();
    let monitor = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .expect("no active DXGI monitor");
    source.select_monitor(monitor.id).unwrap();
    let gpu = source
        .gpu_device()
        .expect("DXGI session should expose GpuDevice");

    let (w, h) = (640u32, 360u32);
    let bg_px = [24u8, 48, 72, 255];
    let bg_bgr = [24u8, 48, 72];
    let inv_bgr = [24u8 ^ 255, 48 ^ 255, 72 ^ 255];
    let white_bgr = [255u8, 255, 255];
    let clean_bgra_bytes: Vec<u8> = bg_px.repeat((w * h) as usize);

    let clean_bgra = gpu.create_owned_bgra_texture(w, h).unwrap();
    fill_bgra_texture(&gpu, &clean_bgra, w, h, &clean_bgra_bytes);

    let mut bgra_pool = BgraPool::default();
    bgra_pool.ensure_size(gpu.device(), w, h).unwrap();
    let mut nv12_pool = Nv12TexturePool::new(DEFAULT_NV12_POOL_SIZE);
    nv12_pool.ensure_size(gpu.device(), w, h).unwrap();
    let mut vp = Nv12VideoProcessor::new(gpu.device(), gpu.context()).unwrap();
    let mut compositor = GpuCursorCompositor::new();

    let color_cursor = PointerShapeData {
        kind: PointerShapeKind::Color,
        width: 16,
        height: 16,
        pitch: 16 * 4,
        data: [255u8, 255, 255, 255].repeat(16 * 16),
    };
    let mono_cursor = PointerShapeData {
        kind: PointerShapeKind::Monochrome,
        width: 16,
        height: 16,
        pitch: 2,
        data: vec![0xffu8; 2 * 16 * 2],
    };
    let masked_cursor = PointerShapeData {
        kind: PointerShapeKind::MaskedColor,
        width: 16,
        height: 16,
        pitch: 16 * 4,
        data: [255u8, 255, 255, 255].repeat(16 * 16),
    };

    // 8 sequential frames = 2 full BgraPool (4-slot) rotations + >2 Nv12TexturePool rotations.
    // Exercises A -> B -> hide -> C -> D (reusing slot 0 that held A) -> hide (reusing slot 1
    // that held B) -> A (reusing slot 2) -> B (reusing slot 3).
    type CursorSpec<'a> = (i32, i32, &'a PointerShapeData, [u8; 3]);
    let steps: [(Option<CursorSpec<'_>>, usize, usize); 8] = [
        (Some((40, 40, &color_cursor, white_bgr)), 0, 0),
        (Some((200, 120, &color_cursor, white_bgr)), 1, 1),
        (None, 2, 2),
        (Some((360, 200, &mono_cursor, inv_bgr)), 3, 0),
        (Some((500, 280, &color_cursor, white_bgr)), 0, 1),
        (None, 1, 2),
        (Some((40, 40, &masked_cursor, inv_bgr)), 2, 0),
        (Some((200, 120, &color_cursor, white_bgr)), 3, 1),
    ];

    let mut tile_encoder = DirtyRectEncoder::new(64, true);
    let mut decoded_canvas = vec![0u8; (w * h * 4) as usize];
    let mut prev_rect: Option<RectHint> = None;

    for (idx, (spec, expected_bgra_slot, expected_nv12_slot)) in steps.into_iter().enumerate() {
        let lease = bgra_pool.acquire(gpu.device()).unwrap();
        assert_eq!(
            lease.slot_index(),
            Some(expected_bgra_slot),
            "BgraPool must rotate slots round-robin on step {idx}"
        );

        let prepared = if let Some((x, y, shape, _)) = spec {
            compositor
                .prepare_patch_from_source(
                    gpu.device(),
                    gpu.context(),
                    Some(&gpu),
                    &clean_bgra,
                    w,
                    h,
                    DXGI_MODE_ROTATION_IDENTITY,
                    CursorOverlay {
                        position: CursorState {
                            x,
                            y,
                            visible: true,
                        },
                        shape,
                    },
                )
                .unwrap()
        } else {
            None
        };

        {
            let _ctx = gpu.lock_context();
            unsafe {
                gpu.context().CopyResource(lease.texture(), &clean_bgra);
            }
            if let Some(patch) = &prepared {
                compositor
                    .upload_prepared_patch(gpu.context(), lease.texture(), patch)
                    .unwrap();
            }
        }

        let cursor_rect = prepared.map(|p| p.upright);
        let mut gpu_frame = GpuCapturedFrame::from_lease(
            monitor.id,
            idx as u64 + 1,
            1,
            DXGI_MODE_ROTATION_IDENTITY,
            gpu.adapter_luid(),
            lease,
        );
        gpu_frame.cursor = spec.map(|(x, y, _, _)| CursorState {
            x,
            y,
            visible: true,
        });
        gpu_frame.cursor_rect = cursor_rect;

        // 1. Verify leased BGRA texture has ZERO ghost pixels anywhere outside active cursor rect.
        let mut raw = gpu.readback_bgra(&gpu_frame).unwrap();
        assert_eq!(raw.cursor_rect, cursor_rect);
        let expected_rect = spec.map(|(x, y, _, _)| RectHint {
            x: x as u32,
            y: y as u32,
            width: 16,
            height: 16,
        });
        assert_eq!(cursor_rect, expected_rect);

        let mut ghost_pixels = 0usize;
        let mut cursor_mismatches = 0usize;
        for py in 0..h {
            for px in 0..w {
                let off = (py as usize * w as usize + px as usize) * 4;
                let got = &raw.bgra[off..off + 3];
                let in_cursor = expected_rect.is_some_and(|r| {
                    px >= r.x && px < r.x + r.width && py >= r.y && py < r.y + r.height
                });
                if in_cursor {
                    let want = spec.unwrap().3;
                    if got != want {
                        cursor_mismatches += 1;
                    }
                } else if got != bg_bgr {
                    ghost_pixels += 1;
                }
            }
        }
        assert_eq!(
            ghost_pixels, 0,
            "step {idx}: BGRA output must have 0 ghost pixels outside active cursor"
        );
        assert_eq!(
            cursor_mismatches, 0,
            "step {idx}: active cursor rect must match exact blended pixels"
        );

        // 2. Verify NV12 VideoProcessorBlt output on round-robin NV12 pool has no stale cursor luma.
        let nv12_lease = nv12_pool.acquire(1).expect("NV12 slot available");
        assert_eq!(
            nv12_lease.slot_index(),
            expected_nv12_slot,
            "Nv12TexturePool must rotate slots round-robin on step {idx}"
        );
        vp.convert_bgra_to_nv12(
            &gpu_frame.bgra_texture,
            w,
            h,
            DXGI_MODE_ROTATION_IDENTITY,
            &nv12_lease,
        )
        .unwrap();
        let y_plane = readback_nv12_luma(&gpu, nv12_lease.texture(), w, h);
        let luma_at = |x: u32, y: u32| y_plane[(y * w + x) as usize];
        if let Some(old) = prev_rect {
            if expected_rect != Some(old) {
                let old_y = luma_at(old.x + 8, old.y + 8);
                assert!(
                    old_y < 80,
                    "step {idx}: previous cursor center ({},{}) left bright NV12 ghost luma={old_y}",
                    old.x + 8,
                    old.y + 8
                );
            }
        }
        if let Some(cur) = expected_rect {
            let cur_y = luma_at(cur.x + 8, cur.y + 8);
            assert!(
                cur_y > 160,
                "step {idx}: active cursor center ({},{}) must be bright in NV12, got luma={cur_y}",
                cur.x + 8,
                cur.y + 8
            );
        }

        // 3. Verify DirtyRectEncoder with sparse cursor erase+draw dirty hints leaves 0 ghosts on viewer canvas.
        let mut hints = Vec::new();
        if let Some(old) = prev_rect {
            hints.push(old);
        }
        if let Some(cur) = cursor_rect {
            hints.push(cur);
        }
        if !hints.is_empty() {
            raw.dirty_rects = hints;
        }
        let encoded = tile_encoder.encode(&raw, idx == 0).unwrap();
        decode_dirty_rect_frame(&encoded, &mut decoded_canvas, w, h).unwrap();
        assert_eq!(
            decoded_canvas, raw.bgra,
            "step {idx}: decoded viewer canvas diverged from clean GPU frame (cursor ghost detected)"
        );

        prev_rect = cursor_rect;
        drop(nv12_lease);
        drop(gpu_frame);
    }

    // 4. Verify private `clean_bgra` was NEVER contaminated across all 8 cursor frames.
    let clean_check = GpuCapturedFrame::from_texture(
        monitor.id,
        99,
        1,
        DXGI_MODE_ROTATION_IDENTITY,
        gpu.adapter_luid(),
        clean_bgra,
    );
    let clean_raw = gpu.readback_bgra(&clean_check).unwrap();
    assert_eq!(
        clean_raw.bgra, clean_bgra_bytes,
        "clean_bgra must remain completely uncontaminated after 8 GPU cursor compositions"
    );
    println!(
        "AMD/GPU pixel cursor ghost check passed on {}: 8 frames (2 full BgraPool + Nv12TexturePool rotations), 0 ghost pixels, clean_bgra pristine",
        gpu.adapter_name()
    );
}

#[test]
#[ignore = "requires active Windows displays and live DXGI duplication"]
fn live_dxgi_cursor_baked_probe_captures_cleanly_in_control_and_view_only_modes() {
    let _dxgi_guard = lock_dxgi_test();
    let mut manager = MultiMonitorCaptureManager::new().unwrap();
    let monitors = manager.list_monitors().unwrap();
    let primary = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .expect("at least one active DXGI output required");
    let ids: Vec<u32> = monitors.iter().take(4).map(|m| m.id).collect();
    manager.set_active_monitors(&ids).unwrap();

    // Verify Win32 physical-DPI cursor probe is callable on the live interactive desktop
    // without logging sensitive screen coordinates.
    assert!(
        tailnet_desk_capture::Win32CursorSample::query_live().is_some(),
        "Win32CursorSample::query_live must succeed on an active desktop"
    );

    // 1. Control mode (!view_only): real DXGI capture succeeds on primary with no overlay cursor.
    manager.set_view_only(false);
    let control_frame = manager
        .capture_monitor(primary.id, 1500)
        .unwrap()
        .expect("control-mode DXGI capture should deliver an initial frame");
    assert_eq!(control_frame.monitor_id, primary.id);
    assert_eq!(control_frame.cursor, None);
    let control_baked_total = ids
        .iter()
        .filter(|&&id| {
            // Poll non-primary outputs non-blockingly and require Ok(..) (no swallowed errors).
            if id != primary.id {
                manager.capture_monitor(id, 0).unwrap();
            }
            manager.cursor_baked(id)
        })
        .count();
    assert!(
        control_baked_total <= 1,
        "at most one monitor may own the live cursor, got {control_baked_total}"
    );

    // 2. View-only mode: real DXGI capture succeeds without errors and reports baked=false.
    manager.set_view_only(true);
    for &id in &ids {
        manager.capture_monitor(id, 0).unwrap();
        assert!(
            !manager.cursor_baked(id),
            "view_only=true must report cursor_baked=false on monitor {id}"
        );
    }

    println!(
        "Live DXGI cursor baked probe passed across {} outputs (primary_id={})",
        ids.len(),
        primary.id
    );
}
