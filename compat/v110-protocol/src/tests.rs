use super::*;

#[test]
fn pre_auth_and_redaction() {
    let request = WireMessage::AuthRequest {
        mode: AuthMode::UnattendedPin,
        pin_or_token: Some("secret".into()),
        requester_label: "viewer".into(),
    };
    let mut wire = encode_wire_message(&request).unwrap();
    assert_eq!(decode_pre_auth_wire_message(&wire).unwrap().0, request);
    for flags in [1, 2, 3, 4, 128] {
        wire[7] = flags;
        assert!(decode_wire_message(&wire).is_err());
    }
    wire[7] = 0;
    wire[8..12].copy_from_slice(&65537u32.to_be_bytes());
    assert!(matches!(
        decode_pre_auth_wire_message(&wire[..12]),
        Err(ProtocolError::PayloadTooLarge { max: 65536, .. })
    ));
    let clipboard = WireMessage::ClipboardText {
        text: "secret".into(),
        sequence: 1,
    };
    for msg in [
        &clipboard,
        &WireMessage::SessionControl(ControlCommand::SendSas),
        &WireMessage::Ping { timestamp_ms: 1 },
    ] {
        assert!(decode_pre_auth_wire_message(&encode_wire_message(msg).unwrap()).is_err());
    }
    for msg in [
        request,
        clipboard,
        WireMessage::AuthResponse {
            status: AuthStatus::Accepted,
            session_id: Some("secret".into()),
            resume_token: Some("secret-ticket".into()),
            remember_until_unix: None,
            retry_after_secs: None,
            reason: None,
        },
    ] {
        let debug = format!("{msg:?}");
        assert!(debug.contains("[REDACTED]") && !debug.contains("secret"));
    }
}

#[test]
fn chunks_4k_order_and_limits() {
    let frame = EncodedFrame {
        sequence: 66,
        monitor_id: 1,
        width: 3840,
        height: 2160,
        timestamp_ms: 1,
        codec: VideoCodec::DirtyRectBgraRaw,
        is_keyframe: true,
        rects: vec![DirtyRect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2160,
            data_offset: 0,
            data_len: 33177600,
        }],
        payload: vec![42; 33177600],
    };
    let parts = split_encoded_frame_chunks(&frame, MAX_FRAME_PAYLOAD_BYTES).unwrap();
    assert_eq!(parts.len(), 2);
    assert!(parts.iter().all(|p| p.len() <= MAX_FRAME_PAYLOAD_BYTES));
    let mut a = FrameChunkAssembler::new(usize::MAX);
    assert!(a.push_wire_frame(&parts[1]).is_err());
    assert!(a.push_wire_frame(&parts[0]).unwrap().is_none());
    assert!(a.push_wire_frame(&parts[0]).is_err());
    let mut bad = parts[0][..32].to_vec();
    bad[8..12].copy_from_slice(&20u32.to_be_bytes());
    bad[24..28].copy_from_slice(&((MAX_ASSEMBLED_BYTES + 1) as u32).to_be_bytes());
    assert!(matches!(
        a.push_wire_frame(&bad),
        Err(ProtocolError::PayloadTooLarge { .. })
    ));
    assert!(FrameChunkAssembler::new(32)
        .push_wire_frame(&parts[0])
        .is_err());
    assert!(a.push_wire_frame(&parts[0]).unwrap().is_none());
    assert_eq!(a.push_wire_frame(&parts[1]).unwrap().unwrap(), frame);
}

#[test]
fn all_wire_variants_round_trip_and_consume_one_frame() {
    let msgs = [
        WireMessage::Hello {
            protocol_version: 1,
            client_name: "viewer".into(),
            peer_id: "n1".into(),
            capabilities: vec![Capability::DirtyRectZlib],
            extensions: Vec::new(),
            extra_extensions: Vec::new(),
        },
        WireMessage::HelloAck {
            protocol_version: 1,
            host_name: "host".into(),
            host_fingerprint_sha256: "fp".into(),
            auth_modes: vec![AuthMode::HostApprovalPopup],
            monitors: vec![MonitorInfo {
                id: 1,
                name: "left".into(),
                width: 1920,
                height: 1080,
                origin_x: -1920,
                origin_y: 0,
                dpi_scale_percent: 125,
                is_primary: false,
                is_virtual: false,
            }],
            active_desktop: DesktopKind::Default,
            extensions: Vec::new(),
            extra_extensions: Vec::new(),
        },
        WireMessage::AuthRequest {
            mode: AuthMode::UnattendedPin,
            pin_or_token: Some("test".into()),
            requester_label: "test".into(),
        },
        WireMessage::AuthResponse {
            status: AuthStatus::RateLimited,
            session_id: None,
            resume_token: None,
            remember_until_unix: None,
            retry_after_secs: Some(5),
            reason: None,
        },
        WireMessage::SessionControl(ControlCommand::SetQuality {
            profile: QualityProfile::Balanced,
            target_fps: 60,
        }),
        WireMessage::Input(InputEvent::MouseMove {
            monitor_id: 2,
            norm_x: 0.5,
            norm_y: 1.0,
        }),
        WireMessage::Input(InputEvent::ReleaseAllKeys),
        WireMessage::ClipboardText {
            text: "한글".into(),
            sequence: u64::MAX,
        },
        WireMessage::Ping { timestamp_ms: 7 },
        WireMessage::Pong { timestamp_ms: 8 },
        WireMessage::Error {
            code: ErrorCode::Unauthorized,
            message: "error".into(),
        },
    ];
    for (msg, kind) in msgs.into_iter().zip([1, 1, 1, 1, 1, 3, 3, 4, 5, 5, 6]) {
        let mut buf = encode_wire_message(&msg).unwrap();
        let len = buf.len();
        assert_eq!(&buf[..6], b"TNDK\x00\x01");
        assert_eq!(&buf[6..8], &[kind, 0]);
        assert_eq!(&buf[8..12], &((len - 12) as u32).to_be_bytes());
        for i in 0..len {
            assert!(matches!(
                decode_wire_message(&buf[..i]),
                Err(ProtocolError::TruncatedFrame)
            ));
        }
        buf.extend_from_within(..);
        assert_eq!(decode_wire_message(&buf).unwrap(), (msg, len));
    }
}

#[test]
fn invalid_headers_and_mismatched_kinds() {
    let mut buf = encode_wire_message(&WireMessage::Ping { timestamp_ms: 1 }).unwrap();
    assert!(std::str::from_utf8(&buf[12..])
        .unwrap()
        .contains("timestampMs"));
    buf[0] = 0;
    assert!(matches!(
        decode_wire_message(&buf),
        Err(ProtocolError::InvalidMagic)
    ));
    buf[0] = b'T';
    buf[5] = 2;
    assert!(matches!(
        decode_wire_message(&buf),
        Err(ProtocolError::UnsupportedVersion(2))
    ));
    buf[5] = 1;
    for k in [0, 1, 2, 255] {
        buf[6] = k;
        assert!(matches!(
            decode_wire_message(&buf),
            Err(ProtocolError::InvalidFrameKind(_))
        ));
    }
    buf[6] = 1;
    buf[8..12].copy_from_slice(&((MAX_FRAME_PAYLOAD_BYTES + 1) as u32).to_be_bytes());
    assert!(matches!(
        decode_wire_message(&buf),
        Err(ProtocolError::PayloadTooLarge { .. })
    ));
}

#[test]
fn binary_video_round_trip_and_bounds() {
    let mut frame = EncodedFrame {
        sequence: 42,
        monitor_id: 7,
        width: 2,
        height: 1,
        timestamp_ms: u64::MAX,
        codec: VideoCodec::DirtyRectBgraRaw,
        is_keyframe: true,
        rects: vec![DirtyRect {
            x: 1,
            y: 0,
            width: 1,
            height: 1,
            data_offset: 0,
            data_len: 4,
        }],
        payload: vec![0, 255, 0, 3],
    };
    for codec in [
        VideoCodec::DirtyRectBgraRaw,
        VideoCodec::DirtyRectBgraZlib,
        VideoCodec::H264AnnexB,
    ] {
        frame.codec = codec;
        let mut assembler = FrameChunkAssembler::new(MAX_ASSEMBLED_BYTES);
        let chunks = split_encoded_frame_chunks(&frame, FRAME_HEADER_LEN + 16 + 1).unwrap();
        for (index, chunk) in chunks.iter().enumerate() {
            let result = assembler.push_wire_frame(chunk).unwrap();
            assert_eq!(
                result.as_ref(),
                (index + 1 == chunks.len()).then_some(&frame)
            );
        }
        let mut buf = encode_encoded_frame(&frame).unwrap();
        assert_eq!(buf[6], 2);
        assert_eq!(&buf[12..20], &42u64.to_be_bytes());
        assert_eq!(&buf[70..], &frame.payload);
        let payload = encode_video_payload(&frame).unwrap();
        assert_eq!(payload, buf[FRAME_HEADER_LEN..]);
        for limit in [33, 47, 61, 73] {
            let packets = split_encoded_frame_chunks_tagged(&frame, limit).unwrap();
            let mut joined = Vec::new();
            for packet in packets {
                let h = decode_frame_header_with_flags(&packet, true).unwrap();
                assert_eq!(h.flags & !FRAME_FLAG_KNOWN_MASK, 0);
                assert!(decode_frame_header(&packet).is_err());
                assert!(packet.len() <= limit);
                joined.extend_from_slice(&packet[FRAME_HEADER_LEN + 20..]);
            }
            assert_eq!(joined, payload);
        }
        assert_eq!(
            decode_encoded_frame(&buf).unwrap(),
            (frame.clone(), buf.len())
        );
        for i in 0..buf.len() {
            assert!(matches!(
                decode_encoded_frame(&buf[..i]),
                Err(ProtocolError::TruncatedFrame)
            ));
        }
        for idx in [40, 41, 42, 46, 62] {
            let old = buf[idx];
            buf[idx] = 255;
            assert!(decode_encoded_frame(&buf).is_err());
            buf[idx] = old;
        }
    }
    frame.rects[0].data_offset = u32::MAX;
    assert!(encode_encoded_frame(&frame).is_err());
    frame.rects.clear();
    frame.payload.resize(MAX_FRAME_PAYLOAD_BYTES - 33, 0);
    assert!(matches!(
        encode_encoded_frame(&frame),
        Err(ProtocolError::PayloadTooLarge { .. })
    ));
}

fn ipc<T: Serialize + serde::de::DeserializeOwned + std::fmt::Debug + PartialEq>(msg: T) {
    let mut buf = encode_ipc_message(&msg).unwrap();
    let n = buf.len();
    assert_eq!(&buf[..4], &((n - 4) as u32).to_be_bytes());
    for i in 0..n {
        assert!(matches!(
            decode_ipc_message::<T>(&buf[..i]),
            Err(ProtocolError::TruncatedFrame)
        ));
    }
    buf.extend_from_within(..);
    assert_eq!(decode_ipc_message::<T>(&buf).unwrap(), (msg, n));
}

#[test]
fn ipc_requests_and_responses() {
    ipc(ServiceIpcRequest::GetStatus);
    ipc(ServiceIpcRequest::QueryDesktop);
    ipc(ServiceIpcRequest::SendSas {
        session_id: Some(2),
    });
    ipc(ServiceIpcRequest::ConfigureFirewall {
        port: DEFAULT_PORT,
        interface_ip: "100.64.0.1".into(),
        enable: true,
    });
    ipc(ServiceIpcResponse::Status {
        running_as_system: true,
        active_session_id: 2,
        active_desktop: DesktopKind::Winlogon,
        sas_policy_enabled: true,
        allow_uac_control: false,
        version: "v".into(),
        build_sha: Some("a095299".into()),
    });
    ipc(ServiceIpcResponse::DesktopState {
        active_session_id: 1,
        desktop: DesktopKind::Default,
    });
    ipc(ServiceIpcResponse::Ack {
        ok: true,
        detail: String::new(),
    });
    ipc(ServiceIpcResponse::Error {
        code: ErrorCode::Internal,
        message: "test".into(),
    });
}

#[test]
fn service_host_ipc_compatibility_and_redaction() {
    use serde_json::json;
    for request in [
        json!({"op":"getHostSnapshot"}),
        json!({"op":"setHostEnabled","enabled":true}),
        json!({"op":"respondApproval","requestId":"r","allow":false}),
        json!({"op":"disconnectHostSession"}),
        json!({"op":"setHostOptions","options":{"shareClipboardToViewer":true,"autoCreateVddOnHeadless":false,"allowRemoteVddControl":true,"cleanupTempVddOnDisconnect":true,"allowUacControl":true}}),
        json!({"op":"setUnattendedPin","enabled":true,"pin":"987654"}),
        json!({"op":"sendSas","sessionId":987654}),
    ] {
        let msg: ServiceIpcRequest = serde_json::from_value(request.clone()).unwrap();
        assert_eq!(serde_json::to_value(&msg).unwrap(), request);
        let debug = format!("{msg:?}");
        assert!(!debug.contains("987654"));
        if request.get("pin").is_some() || request.get("sessionId").is_some() {
            assert!(debug.contains("[REDACTED]"));
        }
        ipc(msg);
    }
    // Legacy SetHostOptions JSON lacking allowUacControl defaults to true.
    let legacy_opts: ServiceIpcRequest = serde_json::from_value(json!({
        "op":"setHostOptions",
        "options":{"shareClipboardToViewer":true,"autoCreateVddOnHeadless":false,"allowRemoteVddControl":false,"cleanupTempVddOnDisconnect":false}
    })).unwrap();
    assert!(matches!(
        legacy_opts,
        ServiceIpcRequest::SetHostOptions {
            options: ServiceHostOptions {
                allow_uac_control: true,
                ..
            }
        }
    ));
    let explicit_off: ServiceIpcRequest = serde_json::from_value(json!({
        "op":"setHostOptions",
        "options":{"shareClipboardToViewer":true,"autoCreateVddOnHeadless":false,"allowRemoteVddControl":false,"cleanupTempVddOnDisconnect":false,"allowUacControl":false}
    })).unwrap();
    assert!(matches!(
        explicit_off,
        ServiceIpcRequest::SetHostOptions {
            options: ServiceHostOptions {
                allow_uac_control: false,
                ..
            }
        }
    ));
    let status: ServiceIpcResponse = serde_json::from_value(json!({"op":"status","runningAsSystem":true,"activeSessionId":987654,"activeDesktop":"default","sasPolicyEnabled":false,"version":"0.5.0"})).unwrap();
    assert!(matches!(
        status,
        ServiceIpcResponse::Status {
            allow_uac_control: false,
            ..
        }
    ));
    let snapshot: ServiceIpcResponse = serde_json::from_value(json!({
        "op":"hostSnapshot","enabled":true,"bindIp":null,"port":1234,
        "unattendedPinConfigured":true,"hostFingerprintSha256":null,"allowUacControl":false,
        "activeSession":{"sessionId":"987654","peerId":"p","peerName":"name","peerIp":"100.64.1.2",
        "state":"active","viewOnly":true,"activeDesktop":"default","uacControlActive":false},
        "pendingApprovals":[{"peerId":"p","peerName":"name","peerIp":"100.64.1.2","requestId":"r","requestedAtUnix":1}]
    })).unwrap();
    for msg in [
        status,
        snapshot,
        ServiceIpcResponse::DesktopState {
            active_session_id: 987654,
            desktop: DesktopKind::Default,
        },
    ] {
        let debug = format!("{msg:#?}");
        assert!(debug.contains("[REDACTED]") && !debug.contains("987654"));
        ipc(msg);
    }
}

#[test]
fn ipc_size_boundary() {
    let exact = "a".repeat(MAX_IPC_MESSAGE_BYTES - 2);
    let buf = encode_ipc_message(&exact).unwrap();
    assert_eq!(decode_ipc_message::<String>(&buf).unwrap().0, exact);
    assert!(matches!(
        encode_ipc_message(&(exact + "b")),
        Err(ProtocolError::PayloadTooLarge { .. })
    ));
    assert!(matches!(
        decode_ipc_message::<String>(&u32::MAX.to_be_bytes()),
        Err(ProtocolError::PayloadTooLarge { .. })
    ));
}
