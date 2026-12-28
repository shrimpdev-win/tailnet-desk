//! G2 gate: bidirectional v1.1.0 <-> v1.2 socket E2E over real TCP loopback.
//!
//! Every byte that crosses the socket is produced and consumed by the codec of
//! the version that owns that end: the frozen v1.1.0 protocol snapshot
//! (`tailnet_desk_protocol_v110`, d38a601) or the current v1.2 protocol crate.

use std::time::Duration;
use tailnet_desk_g2_e2e::{frame_kind, new, old, read_frame, v110, v12, write_bytes};
use tokio::net::{TcpListener, TcpStream};

const CHUNK: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(20);

fn monitors_new() -> Vec<new::MonitorInfo> {
    vec![new::MonitorInfo {
        id: 0,
        name: "G2".into(),
        width: 1920,
        height: 1080,
        origin_x: 0,
        origin_y: 0,
        dpi_scale_percent: 100,
        is_primary: true,
        is_virtual: false,
    }]
}

fn monitors_old() -> Vec<old::MonitorInfo> {
    vec![old::MonitorInfo {
        id: 0,
        name: "G2".into(),
        width: 1920,
        height: 1080,
        origin_x: 0,
        origin_y: 0,
        dpi_scale_percent: 100,
        is_primary: true,
        is_virtual: false,
    }]
}

/// Deterministic Annex-B-looking payload (start code + NAL header + filler body).
fn annexb_payload(nal_header: &[u8], len: usize, seed: u8) -> Vec<u8> {
    let mut payload = vec![0, 0, 0, 1];
    payload.extend_from_slice(nal_header);
    payload.extend((0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) | 1));
    payload
}

fn new_frame(seq: u64, codec: new::VideoCodec, key: bool, payload: Vec<u8>) -> new::EncodedFrame {
    let data_len = payload.len() as u32;
    new::EncodedFrame {
        sequence: seq,
        monitor_id: 0,
        width: 1920,
        height: 1080,
        timestamp_ms: seq * 16,
        codec,
        is_keyframe: key,
        rects: vec![new::DirtyRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            data_offset: 0,
            data_len,
        }],
        payload,
    }
}

fn old_frame(seq: u64, key: bool, payload: Vec<u8>) -> old::EncodedFrame {
    let data_len = payload.len() as u32;
    old::EncodedFrame {
        sequence: seq,
        monitor_id: 0,
        width: 1920,
        height: 1080,
        timestamp_ms: seq * 16,
        codec: old::VideoCodec::H264AnnexB,
        is_keyframe: key,
        rects: vec![old::DirtyRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            data_offset: 0,
            data_len,
        }],
        payload,
    }
}

async fn send_new(stream: &mut TcpStream, msg: &new::WireMessage) {
    let bytes = new::encode_wire_message(msg).expect("v1.2 encode");
    write_bytes(stream, &bytes).await.expect("v1.2 write");
}

async fn send_old(stream: &mut TcpStream, msg: &old::WireMessage) {
    let bytes = old::encode_wire_message(msg).expect("v1.1.0 encode");
    write_bytes(stream, &bytes).await.expect("v1.1.0 write");
}

async fn recv_new_pre_auth(stream: &mut TcpStream) -> new::WireMessage {
    let frame = read_frame(stream).await.expect("read");
    new::decode_pre_auth_wire_message(&frame)
        .expect("v1.2 pre-auth decode")
        .0
}

async fn recv_old_pre_auth(stream: &mut TcpStream) -> old::WireMessage {
    let frame = read_frame(stream).await.expect("read");
    old::decode_pre_auth_wire_message(&frame)
        .expect("v1.1.0 pre-auth decode")
        .0
}

async fn recv_new(stream: &mut TcpStream) -> new::WireMessage {
    let frame = read_frame(stream).await.expect("read");
    new::decode_wire_message(&frame).expect("v1.2 decode").0
}

async fn recv_old(stream: &mut TcpStream) -> old::WireMessage {
    let frame = read_frame(stream).await.expect("read");
    old::decode_wire_message(&frame).expect("v1.1.0 decode").0
}

/// Sends a v1.2 host frame through the Fail-Closed negotiated encode path.
async fn host_send_new_video(stream: &mut TcpStream, frame: &new::EncodedFrame, hevc: bool) {
    new::validate_video_codec_negotiated(frame.codec, hevc).expect("negotiated codec");
    // The Fail-Closed single-frame encoder must agree with the gate.
    new::encode_video_frame(frame, hevc).expect("negotiated single-frame encode");
    for chunk in new::split_encoded_frame_chunks_tagged(frame, CHUNK).expect("v1.2 split") {
        write_bytes(stream, &chunk).await.expect("video write");
    }
}

async fn recv_old_video(
    stream: &mut TcpStream,
    assembler: &mut old::MultiMonitorChunkAssembler,
) -> old::EncodedFrame {
    loop {
        let frame = read_frame(stream).await.expect("read video");
        assert_eq!(frame_kind(&frame), 2, "expected a video frame");
        if let Some(done) = assembler
            .push_wire_frame(&frame)
            .expect("v1.1.0 video decode")
        {
            return done;
        }
    }
}

async fn recv_new_video(
    stream: &mut TcpStream,
    assembler: &mut new::MultiMonitorChunkAssembler,
) -> new::EncodedFrame {
    loop {
        let frame = read_frame(stream).await.expect("read video");
        assert_eq!(frame_kind(&frame), 2, "expected a video frame");
        if let Some(done) = assembler
            .push_wire_frame(&frame)
            .expect("v1.2 video decode")
        {
            return done;
        }
    }
}

fn split_new(selected: &[String]) -> (Vec<String>, Vec<String>) {
    selected
        .iter()
        .cloned()
        .partition(|e| !new::is_extra_extension(e))
}

// ---------------------------------------------------------------------------
// G2-A: v1.1.0 viewer  ->  v1.2 host (HEVC-capable, AMD-verified host)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn g2a_v110_viewer_against_v12_host_session_video_and_resume() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let host = tokio::spawn(async move {
        // ---- initial session ----
        let (mut s, _) = listener.accept().await.unwrap();
        let new::WireMessage::Hello {
            capabilities,
            extensions,
            extra_extensions,
            ..
        } = recv_new_pre_auth(&mut s).await
        else {
            panic!("expected Hello");
        };
        let h264 = capabilities.contains(&new::Capability::H264AnnexB);
        let (base, extra) = v12::host_negotiate(&extensions, &extra_extensions, h264, true);
        assert!(!extra.iter().any(|e| e == new::EXT_VIDEO_HEVC));
        let hevc = extra.iter().any(|e| e == new::EXT_VIDEO_HEVC);
        send_new(
            &mut s,
            &new::WireMessage::HelloAck {
                protocol_version: new::PROTOCOL_VERSION,
                host_name: "g2-host-v12".into(),
                host_fingerprint_sha256: "ab".repeat(32),
                auth_modes: vec![new::AuthMode::UnattendedPin],
                monitors: monitors_new(),
                active_desktop: new::DesktopKind::Default,
                extensions: base.clone(),
                extra_extensions: extra.clone(),
                totp_required_with_pin: false,
                one_time_code_active: false,
            },
        )
        .await;
        let new::WireMessage::AuthRequest { mode, .. } = recv_new_pre_auth(&mut s).await else {
            panic!("expected AuthRequest");
        };
        assert_eq!(mode, new::AuthMode::UnattendedPin);
        let token = "T".repeat(43);
        send_new(
            &mut s,
            &new::WireMessage::AuthResponse {
                status: new::AuthStatus::Accepted,
                session_id: Some("g2-session".into()),
                retry_after_secs: None,
                reason: None,
                resume_token: Some(token.clone()),
                remember_until_unix: None,
            },
        )
        .await;
        // Fail-Closed: HEVC can never be serialized for a v1.1.0 viewer.
        let hevc_frame = new_frame(
            99,
            new::VideoCodec::HevcAnnexB,
            true,
            annexb_payload(&[0x40, 0x01], 64, 1),
        );
        assert!(new::encode_video_frame(&hevc_frame, hevc).is_err());
        assert!(new::validate_video_codec_negotiated(hevc_frame.codec, hevc).is_err());
        // H.264: one chunked IDR + two deltas.
        let frames = [
            new_frame(
                1,
                new::VideoCodec::H264AnnexB,
                true,
                annexb_payload(&[0x65], 200_000, 7),
            ),
            new_frame(
                2,
                new::VideoCodec::H264AnnexB,
                false,
                annexb_payload(&[0x41], 9_000, 8),
            ),
            new_frame(
                3,
                new::VideoCodec::H264AnnexB,
                false,
                annexb_payload(&[0x41], 70_000, 9),
            ),
        ];
        for f in &frames {
            host_send_new_video(&mut s, f, hevc).await;
        }
        let new::WireMessage::SessionControl(new::ControlCommand::SetQuality {
            target_fps, ..
        }) = recv_new(&mut s).await
        else {
            panic!("expected SetQuality from v1.1.0 viewer");
        };
        assert_eq!(target_fps, 60);
        drop(s);

        // ---- SessionResume reconnect ----
        let (mut s, _) = listener.accept().await.unwrap();
        let new::WireMessage::Hello {
            capabilities,
            extensions: r_base,
            extra_extensions: r_extra,
            ..
        } = recv_new_pre_auth(&mut s).await
        else {
            panic!("expected resume Hello");
        };
        let h264 = capabilities.contains(&new::Capability::H264AnnexB);
        let (nb, ne) = v12::host_negotiate(&r_base, &r_extra, h264, true);
        assert!(new::is_resume_extensions_compatible(
            &base, &extra, &nb, &ne
        ));
        send_new(
            &mut s,
            &new::WireMessage::HelloAck {
                protocol_version: new::PROTOCOL_VERSION,
                host_name: "g2-host-v12".into(),
                host_fingerprint_sha256: "ab".repeat(32),
                auth_modes: vec![new::AuthMode::SessionResume, new::AuthMode::UnattendedPin],
                monitors: monitors_new(),
                active_desktop: new::DesktopKind::Default,
                extensions: nb,
                extra_extensions: ne,
                totp_required_with_pin: false,
                one_time_code_active: false,
            },
        )
        .await;
        let new::WireMessage::AuthRequest {
            mode, pin_or_token, ..
        } = recv_new_pre_auth(&mut s).await
        else {
            panic!("expected resume AuthRequest");
        };
        assert_eq!(mode, new::AuthMode::SessionResume);
        assert_eq!(pin_or_token.as_deref(), Some(token.as_str()));
        send_new(
            &mut s,
            &new::WireMessage::AuthResponse {
                status: new::AuthStatus::Accepted,
                session_id: Some("g2-session".into()),
                retry_after_secs: None,
                reason: None,
                resume_token: Some("U".repeat(43)),
                remember_until_unix: None,
            },
        )
        .await;
        let resumed_key = new_frame(
            4,
            new::VideoCodec::H264AnnexB,
            true,
            annexb_payload(&[0x65], 150_000, 3),
        );
        host_send_new_video(&mut s, &resumed_key, hevc).await;
        (frames, resumed_key)
    });

    let viewer = tokio::spawn(async move {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let ext = v110::viewer_extensions();
        let extra = v110::viewer_extra_extensions();
        let caps = vec![
            old::Capability::DirtyRectBgra,
            old::Capability::DirtyRectZlib,
            old::Capability::ClipboardText,
            old::Capability::MultiMonitor,
            old::Capability::H264AnnexB,
        ];
        send_old(
            &mut s,
            &old::WireMessage::Hello {
                protocol_version: old::PROTOCOL_VERSION,
                client_name: "TailnetDesk".into(),
                peer_id: String::new(),
                capabilities: caps.clone(),
                extensions: ext,
                extra_extensions: extra,
            },
        )
        .await;
        let old::WireMessage::HelloAck {
            protocol_version,
            active_desktop,
            extensions: offered,
            extra_extensions: offered_extra,
            ..
        } = recv_old(&mut s).await
        else {
            panic!("v1.1.0 viewer expected HelloAck");
        };
        assert_eq!(protocol_version, old::PROTOCOL_VERSION);
        assert_eq!(active_desktop, old::DesktopKind::Default);
        assert!(
            offered.len() <= 8,
            "base extensions overflowed v1.1.0 slots"
        );
        assert!(!offered_extra.iter().any(|e| e == "videoHevc"));
        let allowed = v110::viewer_negotiate(&offered, &offered_extra);
        let selected: Vec<String> = offered
            .iter()
            .chain(offered_extra.iter())
            .filter(|e| allowed.contains(e))
            .cloned()
            .collect();
        assert!(selected.iter().any(|e| e == old::EXT_SESSION_RESUME));
        assert!(selected.iter().any(|e| e == old::EXT_MULTI_MONITOR_STREAM));
        send_old(
            &mut s,
            &old::WireMessage::AuthRequest {
                mode: old::AuthMode::UnattendedPin,
                pin_or_token: Some("123456".into()),
                requester_label: String::new(),
            },
        )
        .await;
        let old::WireMessage::AuthResponse {
            status,
            resume_token,
            ..
        } = recv_old(&mut s).await
        else {
            panic!("expected AuthResponse");
        };
        assert_eq!(status, old::AuthStatus::Accepted);
        let token = resume_token.expect("resume token");
        let mut asm = old::MultiMonitorChunkAssembler::new(old::MAX_ASSEMBLED_BYTES);
        let mut received = Vec::new();
        for _ in 0..3 {
            received.push(recv_old_video(&mut s, &mut asm).await);
        }
        send_old(
            &mut s,
            &old::WireMessage::SessionControl(old::ControlCommand::SetQuality {
                profile: old::QualityProfile::Balanced,
                target_fps: 60,
            }),
        )
        .await;
        drop(s);

        // v1.1.0 resume: re-offer the negotiated split, require exact echo.
        let (r_ext, r_extra) = v110::viewer_split(&selected);
        let mut s = TcpStream::connect(addr).await.unwrap();
        send_old(
            &mut s,
            &old::WireMessage::Hello {
                protocol_version: old::PROTOCOL_VERSION,
                client_name: "TailnetDesk".into(),
                peer_id: String::new(),
                capabilities: caps,
                extensions: r_ext.clone(),
                extra_extensions: r_extra.clone(),
            },
        )
        .await;
        let old::WireMessage::HelloAck {
            auth_modes,
            extensions: offered,
            extra_extensions: extra,
            ..
        } = recv_old(&mut s).await
        else {
            panic!("expected resume HelloAck");
        };
        // Exact v1.1.0 `reconnect.rs` binding check.
        assert!(auth_modes.contains(&old::AuthMode::SessionResume));
        assert_eq!(offered, r_ext, "Resume binding changed (base)");
        assert_eq!(extra, r_extra, "Resume binding changed (extra)");
        send_old(
            &mut s,
            &old::WireMessage::AuthRequest {
                mode: old::AuthMode::SessionResume,
                pin_or_token: Some(token),
                requester_label: String::new(),
            },
        )
        .await;
        let old::WireMessage::AuthResponse { status, .. } = recv_old(&mut s).await else {
            panic!("expected resume AuthResponse");
        };
        assert_eq!(status, old::AuthStatus::Accepted);
        let resumed = recv_old_video(&mut s, &mut asm).await;
        (received, resumed)
    });

    let (host, viewer) = tokio::time::timeout(TIMEOUT, async { (host.await, viewer.await) })
        .await
        .expect("G2-A timed out");
    let (sent, sent_resume) = host.expect("host task");
    let (received, received_resume) = viewer.expect("viewer task");
    for (tx, rx) in sent.iter().zip(&received) {
        assert_eq!(rx.sequence, tx.sequence);
        assert_eq!(rx.codec, old::VideoCodec::H264AnnexB);
        assert_eq!(rx.is_keyframe, tx.is_keyframe);
        assert_eq!(rx.payload, tx.payload, "H.264 payload altered on the wire");
    }
    assert_eq!(received_resume.payload, sent_resume.payload);
    assert!(received_resume.is_keyframe);
}

// ---------------------------------------------------------------------------
// G2-B: v1.2 viewer (advertises videoHevc)  ->  v1.1.0 host
// ---------------------------------------------------------------------------

#[tokio::test]
async fn g2b_v12_hevc_viewer_against_v110_host_ignores_hevc_and_resumes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let host = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        // v1.1.0 host must accept a Hello whose extra_extensions carry videoHevc.
        let old::WireMessage::Hello {
            extensions,
            extra_extensions,
            ..
        } = recv_old_pre_auth(&mut s).await
        else {
            panic!("v1.1.0 host expected Hello");
        };
        assert!(extra_extensions.iter().any(|e| e == "videoHevc"));
        let base = v110::host_negotiate_extensions(&extensions);
        let extra = v110::host_negotiate_extra(&base, &extra_extensions);
        assert!(!extra.iter().any(|e| e == "videoHevc"));
        send_old(
            &mut s,
            &old::WireMessage::HelloAck {
                protocol_version: old::PROTOCOL_VERSION,
                host_name: "g2-host-v110".into(),
                host_fingerprint_sha256: "cd".repeat(32),
                auth_modes: vec![old::AuthMode::UnattendedPin],
                monitors: monitors_old(),
                active_desktop: old::DesktopKind::Default,
                extensions: base.clone(),
                extra_extensions: extra.clone(),
            },
        )
        .await;
        let old::WireMessage::AuthRequest { .. } = recv_old_pre_auth(&mut s).await else {
            panic!("expected AuthRequest");
        };
        send_old(
            &mut s,
            &old::WireMessage::AuthResponse {
                status: old::AuthStatus::Accepted,
                session_id: Some("g2b".into()),
                retry_after_secs: None,
                reason: None,
                resume_token: Some("R".repeat(43)),
                remember_until_unix: None,
            },
        )
        .await;
        let frames = [
            old_frame(1, true, annexb_payload(&[0x65], 180_000, 5)),
            old_frame(2, false, annexb_payload(&[0x41], 4_000, 6)),
        ];
        for f in &frames {
            for chunk in old::split_encoded_frame_chunks_tagged(f, CHUNK).unwrap() {
                write_bytes(&mut s, &chunk).await.unwrap();
            }
        }
        // The v1.2 viewer's next control message must be decodable by v1.1.0.
        let old::WireMessage::SessionControl(old::ControlCommand::RequestKeyframe) =
            recv_old(&mut s).await
        else {
            panic!("expected RequestKeyframe decodable by v1.1.0");
        };
        drop(s);

        // Resume.
        let (mut s, _) = listener.accept().await.unwrap();
        let old::WireMessage::Hello {
            client_name,
            extensions: r_base,
            extra_extensions: r_extra,
            ..
        } = recv_old_pre_auth(&mut s).await
        else {
            panic!("expected resume Hello");
        };
        assert_eq!(
            client_name,
            tailnet_desk_service::reconnect_client_name("g2b")
        );
        let nb = v110::host_negotiate_extensions(&r_base);
        let ne = v110::host_negotiate_extra(&nb, &r_extra);
        assert_eq!((nb.clone(), ne.clone()), (base.clone(), extra.clone()));
        send_old(
            &mut s,
            &old::WireMessage::HelloAck {
                protocol_version: old::PROTOCOL_VERSION,
                host_name: "g2-host-v110".into(),
                host_fingerprint_sha256: "cd".repeat(32),
                auth_modes: vec![old::AuthMode::SessionResume],
                monitors: monitors_old(),
                active_desktop: old::DesktopKind::Default,
                extensions: nb,
                extra_extensions: ne,
            },
        )
        .await;
        let old::WireMessage::AuthRequest { mode, .. } = recv_old_pre_auth(&mut s).await else {
            panic!("expected resume AuthRequest");
        };
        assert_eq!(mode, old::AuthMode::SessionResume);
        send_old(
            &mut s,
            &old::WireMessage::AuthResponse {
                status: old::AuthStatus::Accepted,
                session_id: Some("g2b".into()),
                retry_after_secs: None,
                reason: None,
                resume_token: Some("S".repeat(43)),
                remember_until_unix: None,
            },
        )
        .await;
        let key = old_frame(3, true, annexb_payload(&[0x65], 90_000, 4));
        for chunk in old::split_encoded_frame_chunks_tagged(&key, CHUNK).unwrap() {
            write_bytes(&mut s, &chunk).await.unwrap();
        }
        (frames.map(|f| f.payload), key.payload)
    });

    let viewer = tokio::spawn(async move {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let base_adv = v12::viewer_extensions();
        let extra_adv = v12::viewer_extra_extensions(true);
        assert!(extra_adv.iter().any(|e| e == new::EXT_VIDEO_HEVC));
        send_new(
            &mut s,
            &new::WireMessage::Hello {
                protocol_version: new::PROTOCOL_VERSION,
                client_name: "TailnetDesk".into(),
                peer_id: String::new(),
                capabilities: vec![
                    new::Capability::DirtyRectBgra,
                    new::Capability::DirtyRectZlib,
                    new::Capability::ClipboardText,
                    new::Capability::MultiMonitor,
                    new::Capability::H264AnnexB,
                ],
                extensions: base_adv.clone(),
                extra_extensions: extra_adv.clone(),
            },
        )
        .await;
        let new::WireMessage::HelloAck {
            extensions: offered,
            extra_extensions: offered_extra,
            ..
        } = recv_new(&mut s).await
        else {
            panic!("expected HelloAck");
        };
        let (base, extra) = v12::viewer_accept(&offered, &offered_extra, &extra_adv);
        let hevc = extra.iter().any(|e| e == new::EXT_VIDEO_HEVC);
        assert!(!hevc, "v1.1.0 host must never negotiate videoHevc");
        // A v1.1.0 host cannot parse the Plan A feedback message: it must stay gated.
        let feedback = new::WireMessage::VideoCodecFeedback {
            monitor_id: 0,
            failed_codec: new::VideoCodec::H264AnnexB,
            reason: new::CodecFailReason::DecodeError,
            last_good_seq: 0,
        };
        let bytes = new::encode_wire_message(&feedback).unwrap();
        assert!(old::decode_wire_message(&bytes).is_err());
        send_new(
            &mut s,
            &new::WireMessage::AuthRequest {
                mode: new::AuthMode::UnattendedPin,
                pin_or_token: Some("123456".into()),
                requester_label: String::new(),
                otp_code: None,
            },
        )
        .await;
        let new::WireMessage::AuthResponse {
            status,
            resume_token,
            ..
        } = recv_new(&mut s).await
        else {
            panic!("expected AuthResponse");
        };
        assert_eq!(status, new::AuthStatus::Accepted);
        let mut asm =
            new::MultiMonitorChunkAssembler::new(new::MAX_ASSEMBLED_BYTES).with_hevc(hevc);
        let mut payloads = Vec::new();
        for _ in 0..2 {
            let f = recv_new_video(&mut s, &mut asm).await;
            assert_eq!(f.codec, new::VideoCodec::H264AnnexB);
            payloads.push(f.payload);
        }
        send_new(
            &mut s,
            &new::WireMessage::SessionControl(new::ControlCommand::RequestKeyframe),
        )
        .await;
        drop(s);

        // Resume with the negotiated split; v1.2 viewer validates with the shared contract.
        let mut s = TcpStream::connect(addr).await.unwrap();
        send_new(
            &mut s,
            &new::WireMessage::Hello {
                protocol_version: new::PROTOCOL_VERSION,
                client_name: tailnet_desk_service::reconnect_client_name("g2b"),
                peer_id: String::new(),
                capabilities: vec![
                    new::Capability::DirtyRectBgra,
                    new::Capability::DirtyRectZlib,
                    new::Capability::ClipboardText,
                    new::Capability::MultiMonitor,
                    new::Capability::H264AnnexB,
                ],
                extensions: base.clone(),
                extra_extensions: extra.clone(),
            },
        )
        .await;
        let new::WireMessage::HelloAck {
            extensions: rb,
            extra_extensions: re,
            ..
        } = recv_new(&mut s).await
        else {
            panic!("expected resume HelloAck");
        };
        assert!(new::is_resume_extensions_compatible(
            &base, &extra, &rb, &re
        ));
        send_new(
            &mut s,
            &new::WireMessage::AuthRequest {
                mode: new::AuthMode::SessionResume,
                pin_or_token: resume_token,
                requester_label: String::new(),
                otp_code: None,
            },
        )
        .await;
        let new::WireMessage::AuthResponse { status, .. } = recv_new(&mut s).await else {
            panic!("expected resume AuthResponse");
        };
        assert_eq!(status, new::AuthStatus::Accepted);
        let key = recv_new_video(&mut s, &mut asm).await;
        assert!(key.is_keyframe);
        (payloads, key.payload)
    });

    let (host, viewer) = tokio::time::timeout(TIMEOUT, async { (host.await, viewer.await) })
        .await
        .expect("G2-B timed out");
    let (sent, sent_key) = host.expect("host task");
    let (received, received_key) = viewer.expect("viewer task");
    assert_eq!(received, sent.to_vec());
    assert_eq!(received_key, sent_key);
}

// ---------------------------------------------------------------------------
// G2-C: v1.2 viewer <-> v1.2 host with videoHevc negotiated (AMD host)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn g2c_v12_pair_negotiates_hevc_switches_on_keyframes_and_resumes_with_shrink() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let host = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let new::WireMessage::Hello {
            capabilities,
            extensions,
            extra_extensions,
            ..
        } = recv_new_pre_auth(&mut s).await
        else {
            panic!("expected Hello");
        };
        let h264 = capabilities.contains(&new::Capability::H264AnnexB);
        let (base, extra) = v12::host_negotiate(&extensions, &extra_extensions, h264, true);
        let hevc = extra.iter().any(|e| e == new::EXT_VIDEO_HEVC);
        assert!(hevc);
        send_new(
            &mut s,
            &new::WireMessage::HelloAck {
                protocol_version: new::PROTOCOL_VERSION,
                host_name: "g2-host-v12".into(),
                host_fingerprint_sha256: "ef".repeat(32),
                auth_modes: vec![new::AuthMode::UnattendedPin],
                monitors: monitors_new(),
                active_desktop: new::DesktopKind::Default,
                extensions: base.clone(),
                extra_extensions: extra.clone(),
                totp_required_with_pin: false,
                one_time_code_active: false,
            },
        )
        .await;
        let _ = recv_new_pre_auth(&mut s).await;
        send_new(
            &mut s,
            &new::WireMessage::AuthResponse {
                status: new::AuthStatus::Accepted,
                session_id: Some("g2c".into()),
                retry_after_secs: None,
                reason: None,
                resume_token: Some("V".repeat(43)),
                remember_until_unix: None,
            },
        )
        .await;
        let hevc_idr = new_frame(
            1,
            new::VideoCodec::HevcAnnexB,
            true,
            annexb_payload(&[0x26, 0x01], 120_000, 2),
        );
        let hevc_p = new_frame(
            2,
            new::VideoCodec::HevcAnnexB,
            false,
            annexb_payload(&[0x02, 0x01], 6_000, 3),
        );
        let h264_delta = new_frame(
            3,
            new::VideoCodec::H264AnnexB,
            false,
            annexb_payload(&[0x41], 10, 4),
        );
        let h264_idr = new_frame(
            3,
            new::VideoCodec::H264AnnexB,
            true,
            annexb_payload(&[0x65], 80_000, 4),
        );
        let mut last = None;
        for f in [&hevc_idr, &hevc_p] {
            new::validate_codec_transition(last, f.codec, f.is_keyframe).unwrap();
            host_send_new_video(&mut s, f, hevc).await;
            last = Some(f.codec);
        }
        // Downgrade requested by the viewer.
        let new::WireMessage::VideoCodecFeedback {
            failed_codec,
            reason,
            ..
        } = recv_new(&mut s).await
        else {
            panic!("expected VideoCodecFeedback");
        };
        let mut limiter = new::VideoCodecFeedbackLimiter::new();
        let decision =
            limiter.record_inbound_at(std::time::Instant::now(), hevc, 0, failed_codec, reason);
        assert_eq!(decision, new::FeedbackDecision::AcceptMonitor);
        // Codec switch must not happen on a delta frame.
        assert!(
            new::validate_codec_transition(last, h264_delta.codec, h264_delta.is_keyframe).is_err()
        );
        new::validate_codec_transition(last, h264_idr.codec, h264_idr.is_keyframe).unwrap();
        host_send_new_video(&mut s, &h264_idr, hevc).await;
        drop(s);

        // Resume after the host lost HEVC (e.g. breaker tripped): media shrink.
        let (mut s, _) = listener.accept().await.unwrap();
        let new::WireMessage::Hello {
            capabilities,
            extensions: rb,
            extra_extensions: re,
            ..
        } = recv_new_pre_auth(&mut s).await
        else {
            panic!("expected resume Hello");
        };
        let h264 = capabilities.contains(&new::Capability::H264AnnexB);
        let (nb, ne) = v12::host_negotiate(&rb, &re, h264, false);
        assert!(new::is_resume_extensions_compatible(
            &base, &extra, &nb, &ne
        ));
        // Expansion is never allowed across resume.
        assert!(!new::is_resume_extensions_compatible(
            &nb, &ne, &base, &extra
        ));
        send_new(
            &mut s,
            &new::WireMessage::HelloAck {
                protocol_version: new::PROTOCOL_VERSION,
                host_name: "g2-host-v12".into(),
                host_fingerprint_sha256: "ef".repeat(32),
                auth_modes: vec![new::AuthMode::SessionResume],
                monitors: monitors_new(),
                active_desktop: new::DesktopKind::Default,
                extensions: nb,
                extra_extensions: ne.clone(),
                totp_required_with_pin: false,
                one_time_code_active: false,
            },
        )
        .await;
        let _ = recv_new_pre_auth(&mut s).await;
        send_new(
            &mut s,
            &new::WireMessage::AuthResponse {
                status: new::AuthStatus::Accepted,
                session_id: Some("g2c".into()),
                retry_after_secs: None,
                reason: None,
                resume_token: Some("W".repeat(43)),
                remember_until_unix: None,
            },
        )
        .await;
        let hevc_after = ne.iter().any(|e| e == new::EXT_VIDEO_HEVC);
        assert!(!hevc_after);
        let resumed_hevc = new_frame(
            4,
            new::VideoCodec::HevcAnnexB,
            true,
            annexb_payload(&[0x26, 0x01], 100, 9),
        );
        assert!(new::encode_video_frame(&resumed_hevc, hevc_after).is_err());
        let key = new_frame(
            4,
            new::VideoCodec::H264AnnexB,
            true,
            annexb_payload(&[0x65], 50_000, 1),
        );
        host_send_new_video(&mut s, &key, hevc_after).await;
        (vec![hevc_idr, hevc_p, h264_idr], key)
    });

    let viewer = tokio::spawn(async move {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let extra_adv = v12::viewer_extra_extensions(true);
        let caps = vec![
            new::Capability::DirtyRectBgra,
            new::Capability::DirtyRectZlib,
            new::Capability::ClipboardText,
            new::Capability::MultiMonitor,
            new::Capability::H264AnnexB,
            new::Capability::ViewOnly,
        ];
        send_new(
            &mut s,
            &new::WireMessage::Hello {
                protocol_version: new::PROTOCOL_VERSION,
                client_name: "TailnetDesk".into(),
                peer_id: String::new(),
                capabilities: caps.clone(),
                extensions: v12::viewer_extensions(),
                extra_extensions: extra_adv.clone(),
            },
        )
        .await;
        let new::WireMessage::HelloAck {
            extensions: ob,
            extra_extensions: oe,
            ..
        } = recv_new(&mut s).await
        else {
            panic!("expected HelloAck");
        };
        let (base, extra) = v12::viewer_accept(&ob, &oe, &extra_adv);
        let hevc = extra.iter().any(|e| e == new::EXT_VIDEO_HEVC);
        assert!(hevc);
        send_new(
            &mut s,
            &new::WireMessage::AuthRequest {
                mode: new::AuthMode::HostApprovalPopup,
                pin_or_token: None,
                requester_label: String::new(),
                otp_code: None,
            },
        )
        .await;
        let new::WireMessage::AuthResponse { resume_token, .. } = recv_new(&mut s).await else {
            panic!("expected AuthResponse");
        };
        let mut asm =
            new::MultiMonitorChunkAssembler::new(new::MAX_ASSEMBLED_BYTES).with_hevc(hevc);
        let mut got = vec![
            recv_new_video(&mut s, &mut asm).await,
            recv_new_video(&mut s, &mut asm).await,
        ];
        assert_eq!(got[0].codec, new::VideoCodec::HevcAnnexB);
        // Even a view-only session reports decoder failure (downgrade only).
        let mut out = new::VideoCodecFeedbackLimiter::new();
        assert!(out.allow_outbound_at(std::time::Instant::now(), 0));
        send_new(
            &mut s,
            &new::WireMessage::VideoCodecFeedback {
                monitor_id: 0,
                failed_codec: new::VideoCodec::HevcAnnexB,
                reason: new::CodecFailReason::DecodeError,
                last_good_seq: 2,
            },
        )
        .await;
        got.push(recv_new_video(&mut s, &mut asm).await);
        drop(s);

        let (rb, re) = split_new(&base.iter().chain(extra.iter()).cloned().collect::<Vec<_>>());
        let mut s = TcpStream::connect(addr).await.unwrap();
        send_new(
            &mut s,
            &new::WireMessage::Hello {
                protocol_version: new::PROTOCOL_VERSION,
                client_name: "TailnetDesk".into(),
                peer_id: String::new(),
                capabilities: caps,
                extensions: rb.clone(),
                extra_extensions: re.clone(),
            },
        )
        .await;
        let new::WireMessage::HelloAck {
            extensions: nb,
            extra_extensions: ne,
            ..
        } = recv_new(&mut s).await
        else {
            panic!("expected resume HelloAck");
        };
        assert!(new::is_resume_extensions_compatible(&rb, &re, &nb, &ne));
        let hevc_after = ne.iter().any(|e| e == new::EXT_VIDEO_HEVC);
        asm.set_hevc_allowed(hevc_after);
        send_new(
            &mut s,
            &new::WireMessage::AuthRequest {
                mode: new::AuthMode::SessionResume,
                pin_or_token: resume_token,
                requester_label: String::new(),
                otp_code: None,
            },
        )
        .await;
        let _ = recv_new(&mut s).await;
        let key = recv_new_video(&mut s, &mut asm).await;
        (got, key)
    });

    let (host, viewer) = tokio::time::timeout(TIMEOUT, async { (host.await, viewer.await) })
        .await
        .expect("G2-C timed out");
    let (sent, sent_key) = host.expect("host task");
    let (got, got_key) = viewer.expect("viewer task");
    assert_eq!(got, sent);
    assert_eq!(got_key, sent_key);
}

// ---------------------------------------------------------------------------
// Static wire facts behind the gate.
// ---------------------------------------------------------------------------

#[test]
fn g2_static_hevc_frames_are_rejected_by_v110_and_by_unnegotiated_v12() {
    let hevc = new_frame(
        1,
        new::VideoCodec::HevcAnnexB,
        true,
        annexb_payload(&[0x26, 0x01], 1000, 1),
    );
    // Only a negotiated encoder can produce it at all.
    assert!(new::encode_video_frame(&hevc, false).is_err());
    let wire = new::encode_video_frame(&hevc, true).unwrap();
    // A v1.1.0 viewer rejects codec byte 4 instead of mis-decoding it.
    assert!(old::decode_encoded_frame(&wire).is_err());
    // An unnegotiated v1.2 viewer is Fail-Closed too.
    assert!(new::decode_video_frame(&wire, false).is_err());
    assert_eq!(new::decode_video_frame(&wire, true).unwrap().0, hevc);
    // H.264 frames are byte-identical across versions.
    let h264 = new_frame(
        2,
        new::VideoCodec::H264AnnexB,
        true,
        annexb_payload(&[0x65], 1000, 2),
    );
    let wire_new = new::encode_encoded_frame(&h264).unwrap();
    let old_equiv = old_frame(2, true, h264.payload.clone());
    assert_eq!(wire_new, old::encode_encoded_frame(&old_equiv).unwrap());
}

#[test]
fn g2_restart_and_intentional_disconnect_use_byte_identical_v110_control_frames() {
    for reason in [new::HOST_RESTARTING, "Host disconnected"] {
        let current = new::WireMessage::SessionControl(new::ControlCommand::Disconnect {
            reason: reason.into(),
        });
        let legacy = old::WireMessage::SessionControl(old::ControlCommand::Disconnect {
            reason: reason.into(),
        });
        let bytes = new::encode_wire_message(&current).unwrap();
        assert_eq!(bytes, old::encode_wire_message(&legacy).unwrap());
        assert_eq!(old::decode_wire_message(&bytes).unwrap().0, legacy);
        assert_eq!(new::decode_wire_message(&bytes).unwrap().0, current);
    }
}

#[test]
fn g2_static_v12_hello_with_hevc_is_accepted_by_v110_validation() {
    let hello = new::WireMessage::Hello {
        protocol_version: new::PROTOCOL_VERSION,
        client_name: "TailnetDesk".into(),
        peer_id: String::new(),
        capabilities: vec![new::Capability::H264AnnexB, new::Capability::ViewOnly],
        extensions: v12::viewer_extensions(),
        extra_extensions: v12::viewer_extra_extensions(true),
    };
    let bytes = new::encode_wire_message(&hello).unwrap();
    let (decoded, _) = old::decode_pre_auth_wire_message(&bytes).expect("v1.1.0 accepts");
    let old::WireMessage::Hello {
        extra_extensions, ..
    } = decoded
    else {
        panic!("not a Hello");
    };
    assert_eq!(extra_extensions.len(), 9);
    // And a v1.1.0 host's negotiation never echoes it.
    let base = v110::host_negotiate_extensions(&v12::viewer_extensions());
    assert!(!v110::host_negotiate_extra(&base, &extra_extensions)
        .iter()
        .any(|e| e == "videoHevc"));
    // v1.2 host without a verified GPU never advertises it either.
    let (_, extra) = v12::host_negotiate(
        &v12::viewer_extensions(),
        &v12::viewer_extra_extensions(true),
        true,
        false,
    );
    assert!(!extra.iter().any(|e| e == new::EXT_VIDEO_HEVC));
    // ... nor to a viewer lacking H.264 or desktopState.
    let (_, extra) = v12::host_negotiate(
        &v12::viewer_extensions(),
        &v12::viewer_extra_extensions(true),
        false,
        true,
    );
    assert!(!extra.iter().any(|e| e == new::EXT_VIDEO_HEVC));
    let no_desktop: Vec<String> = v12::viewer_extensions()
        .into_iter()
        .filter(|e| e != new::EXT_DESKTOP_STATE)
        .collect();
    let (_, extra) =
        v12::host_negotiate(&no_desktop, &v12::viewer_extra_extensions(true), true, true);
    assert!(!extra.iter().any(|e| e == new::EXT_VIDEO_HEVC));
}

// ---------------------------------------------------------------------------
// G2-D (M4): Runtime allow_hevc kill switch — default OFF vs opt-in ON -> OFF
// ---------------------------------------------------------------------------

#[tokio::test]
async fn g2d_hevc_runtime_kill_switch_default_off_and_opt_in_on_wire_e2e() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let host = tokio::spawn(async move {
        // ---- Connection 1: Default HostConfig (allow_hevc = false) on verified GPU ----
        // Even with gpu_hevc_verified = true (AMD 780M), videoHevc MUST NOT be advertised.
        let default_cfg = tailnet_desk_service::HostConfig::default();
        assert!(!default_cfg.options.allow_hevc);
        let (mut s, _) = listener.accept().await.unwrap();
        let new::WireMessage::Hello {
            capabilities,
            extensions,
            extra_extensions,
            ..
        } = recv_new_pre_auth(&mut s).await
        else {
            panic!("expected default-OFF Hello");
        };
        let h264 = capabilities.contains(&new::Capability::H264AnnexB);
        let (base_off, extra_off) = v12::host_negotiate_with_options(
            &extensions,
            &extra_extensions,
            h264,
            &default_cfg.options,
            true, // GPU verified
        );
        let hevc_off = extra_off.iter().any(|e| e == new::EXT_VIDEO_HEVC);
        assert!(
            !hevc_off,
            "Default HostConfig (allow_hevc=false) must never advertise videoHevc"
        );
        send_new(
            &mut s,
            &new::WireMessage::HelloAck {
                protocol_version: new::PROTOCOL_VERSION,
                host_name: "g2-host-killswitch".into(),
                host_fingerprint_sha256: "11".repeat(32),
                auth_modes: vec![new::AuthMode::UnattendedPin],
                monitors: monitors_new(),
                active_desktop: new::DesktopKind::Default,
                extensions: base_off,
                extra_extensions: extra_off,
                totp_required_with_pin: false,
                one_time_code_active: false,
            },
        )
        .await;
        let _ = recv_new_pre_auth(&mut s).await;
        send_new(
            &mut s,
            &new::WireMessage::AuthResponse {
                status: new::AuthStatus::Accepted,
                session_id: Some("g2d-off".into()),
                retry_after_secs: None,
                reason: None,
                resume_token: None,
                remember_until_unix: None,
            },
        )
        .await;
        let blocked_hevc = new_frame(
            1,
            new::VideoCodec::HevcAnnexB,
            true,
            annexb_payload(&[0x26, 0x01], 64, 1),
        );
        assert!(new::encode_video_frame(&blocked_hevc, hevc_off).is_err());
        let h264_default = new_frame(
            1,
            new::VideoCodec::H264AnnexB,
            true,
            annexb_payload(&[0x65], 40_000, 2),
        );
        host_send_new_video(&mut s, &h264_default, hevc_off).await;
        drop(s);

        // ---- Connection 2: Admin opt-in allow_hevc = true on verified GPU ----
        let mut opt_in_cfg = tailnet_desk_service::HostConfig::default();
        opt_in_cfg.options.allow_hevc = true;
        let (mut s, _) = listener.accept().await.unwrap();
        let new::WireMessage::Hello {
            capabilities,
            extensions,
            extra_extensions,
            ..
        } = recv_new_pre_auth(&mut s).await
        else {
            panic!("expected opt-in Hello");
        };
        let h264 = capabilities.contains(&new::Capability::H264AnnexB);
        let (base_on, extra_on) = v12::host_negotiate_with_options(
            &extensions,
            &extra_extensions,
            h264,
            &opt_in_cfg.options,
            true, // GPU verified
        );
        let hevc_on = extra_on.iter().any(|e| e == new::EXT_VIDEO_HEVC);
        assert!(
            hevc_on,
            "Opt-in allow_hevc=true with verified GPU must advertise videoHevc"
        );
        send_new(
            &mut s,
            &new::WireMessage::HelloAck {
                protocol_version: new::PROTOCOL_VERSION,
                host_name: "g2-host-killswitch".into(),
                host_fingerprint_sha256: "11".repeat(32),
                auth_modes: vec![new::AuthMode::UnattendedPin],
                monitors: monitors_new(),
                active_desktop: new::DesktopKind::Default,
                extensions: base_on.clone(),
                extra_extensions: extra_on.clone(),
                totp_required_with_pin: false,
                one_time_code_active: false,
            },
        )
        .await;
        let _ = recv_new_pre_auth(&mut s).await;
        send_new(
            &mut s,
            &new::WireMessage::AuthResponse {
                status: new::AuthStatus::Accepted,
                session_id: Some("g2d-on".into()),
                retry_after_secs: None,
                reason: None,
                resume_token: Some("K".repeat(43)),
                remember_until_unix: None,
            },
        )
        .await;
        let hevc_idr = new_frame(
            1,
            new::VideoCodec::HevcAnnexB,
            true,
            annexb_payload(&[0x26, 0x01], 60_000, 3),
        );
        host_send_new_video(&mut s, &hevc_idr, hevc_on).await;
        drop(s);

        // ---- Connection 3 (SessionResume): Admin toggles allow_hevc true -> false ----
        opt_in_cfg.options.allow_hevc = false;
        let (mut s, _) = listener.accept().await.unwrap();
        let new::WireMessage::Hello {
            capabilities,
            extensions: rb,
            extra_extensions: re,
            ..
        } = recv_new_pre_auth(&mut s).await
        else {
            panic!("expected resume Hello");
        };
        let h264 = capabilities.contains(&new::Capability::H264AnnexB);
        let (nb, ne) = v12::host_negotiate_with_options(
            &rb,
            &re,
            h264,
            &opt_in_cfg.options,
            true, // GPU still verified, but runtime kill switch is now OFF
        );
        assert!(!ne.iter().any(|e| e == new::EXT_VIDEO_HEVC));
        assert!(new::is_resume_extensions_compatible(
            &base_on, &extra_on, &nb, &ne
        ));
        send_new(
            &mut s,
            &new::WireMessage::HelloAck {
                protocol_version: new::PROTOCOL_VERSION,
                host_name: "g2-host-killswitch".into(),
                host_fingerprint_sha256: "11".repeat(32),
                auth_modes: vec![new::AuthMode::SessionResume],
                monitors: monitors_new(),
                active_desktop: new::DesktopKind::Default,
                extensions: nb,
                extra_extensions: ne.clone(),
                totp_required_with_pin: false,
                one_time_code_active: false,
            },
        )
        .await;
        let _ = recv_new_pre_auth(&mut s).await;
        send_new(
            &mut s,
            &new::WireMessage::AuthResponse {
                status: new::AuthStatus::Accepted,
                session_id: Some("g2d-on".into()),
                retry_after_secs: None,
                reason: None,
                resume_token: Some("L".repeat(43)),
                remember_until_unix: None,
            },
        )
        .await;
        let hevc_resumed = ne.iter().any(|e| e == new::EXT_VIDEO_HEVC);
        assert!(!hevc_resumed);
        assert!(new::encode_video_frame(&hevc_idr, hevc_resumed).is_err());
        let h264_resumed = new_frame(
            2,
            new::VideoCodec::H264AnnexB,
            true,
            annexb_payload(&[0x65], 45_000, 4),
        );
        host_send_new_video(&mut s, &h264_resumed, hevc_resumed).await;
        (h264_default, hevc_idr, h264_resumed)
    });

    let viewer = tokio::spawn(async move {
        let caps = vec![
            new::Capability::DirtyRectBgra,
            new::Capability::DirtyRectZlib,
            new::Capability::ClipboardText,
            new::Capability::MultiMonitor,
            new::Capability::H264AnnexB,
        ];
        let extra_adv = v12::viewer_extra_extensions(true);

        // 1) Default OFF connection receives H.264 only (no videoHevc negotiated).
        let mut s = TcpStream::connect(addr).await.unwrap();
        send_new(
            &mut s,
            &new::WireMessage::Hello {
                protocol_version: new::PROTOCOL_VERSION,
                client_name: "TailnetDesk".into(),
                peer_id: String::new(),
                capabilities: caps.clone(),
                extensions: v12::viewer_extensions(),
                extra_extensions: extra_adv.clone(),
            },
        )
        .await;
        let new::WireMessage::HelloAck {
            extensions: ob,
            extra_extensions: oe,
            ..
        } = recv_new(&mut s).await
        else {
            panic!("expected default-OFF HelloAck");
        };
        let (_, extra_off) = v12::viewer_accept(&ob, &oe, &extra_adv);
        assert!(!extra_off.iter().any(|e| e == new::EXT_VIDEO_HEVC));
        send_new(
            &mut s,
            &new::WireMessage::AuthRequest {
                mode: new::AuthMode::UnattendedPin,
                pin_or_token: Some("123456".into()),
                requester_label: String::new(),
                otp_code: None,
            },
        )
        .await;
        let _ = recv_new(&mut s).await;
        let mut asm_off =
            new::MultiMonitorChunkAssembler::new(new::MAX_ASSEMBLED_BYTES).with_hevc(false);
        let f_off = recv_new_video(&mut s, &mut asm_off).await;
        assert_eq!(f_off.codec, new::VideoCodec::H264AnnexB);
        drop(s);

        // 2) Opt-in ON connection negotiates videoHevc and decodes HEVC IDR.
        let mut s = TcpStream::connect(addr).await.unwrap();
        send_new(
            &mut s,
            &new::WireMessage::Hello {
                protocol_version: new::PROTOCOL_VERSION,
                client_name: "TailnetDesk".into(),
                peer_id: String::new(),
                capabilities: caps.clone(),
                extensions: v12::viewer_extensions(),
                extra_extensions: extra_adv.clone(),
            },
        )
        .await;
        let new::WireMessage::HelloAck {
            extensions: ob,
            extra_extensions: oe,
            ..
        } = recv_new(&mut s).await
        else {
            panic!("expected opt-in HelloAck");
        };
        let (base_on, extra_on) = v12::viewer_accept(&ob, &oe, &extra_adv);
        assert!(extra_on.iter().any(|e| e == new::EXT_VIDEO_HEVC));
        send_new(
            &mut s,
            &new::WireMessage::AuthRequest {
                mode: new::AuthMode::UnattendedPin,
                pin_or_token: Some("123456".into()),
                requester_label: String::new(),
                otp_code: None,
            },
        )
        .await;
        let new::WireMessage::AuthResponse { resume_token, .. } = recv_new(&mut s).await else {
            panic!("expected opt-in AuthResponse");
        };
        let mut asm_on =
            new::MultiMonitorChunkAssembler::new(new::MAX_ASSEMBLED_BYTES).with_hevc(true);
        let f_hevc = recv_new_video(&mut s, &mut asm_on).await;
        assert_eq!(f_hevc.codec, new::VideoCodec::HevcAnnexB);
        drop(s);

        // 3) SessionResume after host toggles allow_hevc -> false shrinks videoHevc and receives H.264.
        let (rb, re) = split_new(
            &base_on
                .iter()
                .chain(extra_on.iter())
                .cloned()
                .collect::<Vec<_>>(),
        );
        let mut s = TcpStream::connect(addr).await.unwrap();
        send_new(
            &mut s,
            &new::WireMessage::Hello {
                protocol_version: new::PROTOCOL_VERSION,
                client_name: "TailnetDesk".into(),
                peer_id: String::new(),
                capabilities: caps,
                extensions: rb.clone(),
                extra_extensions: re.clone(),
            },
        )
        .await;
        let new::WireMessage::HelloAck {
            extensions: nb,
            extra_extensions: ne,
            ..
        } = recv_new(&mut s).await
        else {
            panic!("expected resume HelloAck");
        };
        assert!(new::is_resume_extensions_compatible(&rb, &re, &nb, &ne));
        assert!(!ne.iter().any(|e| e == new::EXT_VIDEO_HEVC));
        asm_on.set_hevc_allowed(false);
        send_new(
            &mut s,
            &new::WireMessage::AuthRequest {
                mode: new::AuthMode::SessionResume,
                pin_or_token: resume_token,
                requester_label: String::new(),
                otp_code: None,
            },
        )
        .await;
        let _ = recv_new(&mut s).await;
        let f_resumed = recv_new_video(&mut s, &mut asm_on).await;
        assert_eq!(f_resumed.codec, new::VideoCodec::H264AnnexB);
        (f_off, f_hevc, f_resumed)
    });

    let (host, viewer) = tokio::time::timeout(TIMEOUT, async { (host.await, viewer.await) })
        .await
        .expect("G2-D timed out");
    let (h_off, h_hevc, h_resumed) = host.expect("host task");
    let (v_off, v_hevc, v_resumed) = viewer.expect("viewer task");
    assert_eq!(v_off, h_off);
    assert_eq!(v_hevc, h_hevc);
    assert_eq!(v_resumed, h_resumed);
}

#[test]
fn a_v110_app_reads_a_snapshot_that_says_why_nothing_is_received() {
    let sent = new::ServiceIpcResponse::HostSnapshot {
        enabled: true,
        bind_ip: None,
        port: new::DEFAULT_PORT,
        unattended_pin_configured: true,
        host_fingerprint_sha256: None,
        allow_uac_control: true,
        allow_host_curtain: false,
        allow_hevc: false,
        active_session: None,
        pending_approvals: Vec::new(),
        recent_receives: vec![new::ServiceReceiveNotice {
            id: "receipt".into(),
            saved_name: "received.txt".into(),
            size_bytes: 7,
            expires_at_tick: Some(u32::MAX),
        }],
        device_access: None,
        recovery: Default::default(),
        pre_login_access_enabled: false,
        settings_scope: Default::default(),
        tailscale_unattended: Default::default(),
        auto_lock_on_disconnect: false,
        host_disarm_at_unix: None,
        allow_ghost_pointer: true,
        totp_status: None,
        one_time_code_count: 0,
        settings_access: None,
        options: None,
        state: None,
        checked_host_options: true,
        not_receiving: Some(new::HostNotReceiving::Port),
    };
    let bytes = new::encode_ipc_message(&sent).unwrap();
    let field = br#""notReceiving":"port""#;
    assert!(bytes.windows(field.len()).any(|part| part == field));
    let (read, len) = old::decode_ipc_message::<old::ServiceIpcResponse>(&bytes).unwrap();
    assert_eq!(len, bytes.len());
    let old::ServiceIpcResponse::HostSnapshot {
        enabled: true,
        bind_ip: None,
        port: new::DEFAULT_PORT,
        unattended_pin_configured: true,
        ..
    } = read
    else {
        panic!("not the snapshot that was sent: {read:?}");
    };
}
