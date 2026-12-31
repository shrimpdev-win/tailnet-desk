use super::*;

#[test]
fn pre_auth_and_redaction() {
    let request = WireMessage::AuthRequest {
        mode: AuthMode::UnattendedPin,
        pin_or_token: Some("secret".into()),
        otp_code: None,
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
            totp_required_with_pin: false,
            one_time_code_active: false,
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
            otp_code: None,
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
        WireMessage::PointerPing {
            monitor_id: 2,
            norm_x: 1234,
            norm_y: 5678,
        },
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
    for (msg, kind) in msgs.into_iter().zip([1, 1, 1, 1, 1, 1, 3, 3, 4, 5, 5, 6]) {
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
        let mut current = frame.clone();
        current.codec = codec;
        if codec.is_annex_b() {
            current.rects.clear();
            // Keep the wire frame at 74 bytes so every tagged chunk limit [33..73] splits it.
            current.payload = (0..28u8).collect();
        }
        let mut assembler = FrameChunkAssembler::new(MAX_ASSEMBLED_BYTES);
        let chunks = split_encoded_frame_chunks(&current, FRAME_HEADER_LEN + 16 + 1).unwrap();
        for (index, chunk) in chunks.iter().enumerate() {
            let result = assembler.push_wire_frame(chunk).unwrap();
            assert_eq!(
                result.as_ref(),
                (index + 1 == chunks.len()).then_some(&current)
            );
        }
        let mut buf = encode_encoded_frame(&current).unwrap();
        assert_eq!(buf[6], 2);
        assert_eq!(&buf[12..20], &42u64.to_be_bytes());
        let payload_offset = if codec.is_annex_b() { 46 } else { 70 };
        assert_eq!(&buf[payload_offset..], &current.payload);
        let payload = encode_video_payload(&current).unwrap();
        assert_eq!(payload, buf[FRAME_HEADER_LEN..]);
        for limit in [33, 47, 61, 73] {
            let packets = split_encoded_frame_chunks_tagged(&current, limit).unwrap();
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
            (current.clone(), buf.len())
        );
        for i in 0..buf.len() {
            assert!(matches!(
                decode_encoded_frame(&buf[..i]),
                Err(ProtocolError::TruncatedFrame)
            ));
        }
        let bad_indices: &[usize] = if codec.is_annex_b() {
            &[40, 41, 42, 45]
        } else {
            &[40, 41, 42, 46, 62]
        };
        for &idx in bad_indices {
            let old = buf[idx];
            buf[idx] = if idx == 45 { 1 } else { 255 };
            assert!(decode_encoded_frame(&buf).is_err());
            buf[idx] = old;
        }
    }
    for (codec, allow_hevc) in [
        (VideoCodec::H264AnnexB, false),
        (VideoCodec::HevcAnnexB, true),
    ] {
        let mut invalid = frame.clone();
        invalid.codec = codec;
        assert!(encode_video_frame(&invalid, allow_hevc).is_err());
        assert!(encode_video_payload(&invalid).is_err());
        let mut wire = encode_encoded_frame(&frame).unwrap();
        wire[40] = codec.wire_code();
        assert!(decode_video_frame(&wire, allow_hevc).is_err());
        let mut assembler = FrameChunkAssembler::new(MAX_ASSEMBLED_BYTES).with_hevc(allow_hevc);
        assert!(assembler.push_wire_frame(&wire).is_err());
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
        settings_protection_supported: true,
    });
    ipc(ServiceIpcRequest::GetSettingsAccess);
    ipc(ServiceIpcRequest::GetSettingsProtection);
    ipc(ServiceIpcRequest::SetSettingsProtection {
        expected_revision: 3,
        remote: RemoteSettingsAccess::TrustedWithOtp,
        local: LocalSettingsAuth::PinAndTotp,
    });
    ipc(ServiceIpcRequest::UnlockSettings {
        pin: Some("123456".into()),
        otp: Some("654321".into()),
        pause: Some(7),
    });
    ipc(ServiceIpcRequest::LockSettings);
    ipc(ServiceIpcRequest::RecoverSettingsProtection {
        clear_credentials: true,
    });
    let access = SettingsAccessSnapshot {
        support: SettingsProtectionSupport::Supported,
        gate: SettingsGateState::AuthenticationRequired {
            pin: true,
            totp: true,
            remote_session: false,
        },
        mutate_gate: Some(SettingsGateState::Allowed),
        weaken_gate: Some(SettingsGateState::AuthenticationRequired {
            pin: true,
            totp: true,
            remote_session: false,
        }),
        policy: SettingsProtectionPolicy {
            schema_version: SETTINGS_PROTECTION_SCHEMA_VERSION,
            revision: 3,
            remote: RemoteSettingsAccess::TrustedWithOtp,
            local: LocalSettingsAuth::PinAndTotp,
        },
        local_auth_supported: true,
        lease_active: false,
        host_unix: Some(1_700_000_000),
    };
    ipc(ServiceIpcResponse::SettingsAccessResponse { access });
    ipc(ServiceIpcResponse::SettingsProtectionResponse {
        policy: access.policy,
        access,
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
        json!({"op":"unlockSettings","pin":"987654","otp":"987654"}),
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
                auto_lock_on_disconnect: false,
                host_disarm_at_unix: None,
                allow_ghost_pointer: true,
                ..
            },
            was: None,
            state: None,
        }
    ));
    assert!(ServiceHostOptions::default().allow_ghost_pointer);
    let checked = ServiceIpcRequest::SetHostOptions {
        options: ServiceHostOptions::default(),
        was: Some(ServiceHostOptions::default()),
        state: Some(u64::MAX),
    };
    let json = serde_json::to_value(&checked).unwrap();
    assert_eq!(json["op"], "setHostOptions");
    assert!(json.get("options").is_none());
    assert_eq!(json["checkedOptions"], json["was"]);
    assert_eq!(json["state"], u64::MAX);
    assert_eq!(
        serde_json::from_value::<ServiceIpcRequest>(json).unwrap(),
        checked
    );
    let updated = ServiceHostOptions {
        auto_lock_on_disconnect: true,
        host_disarm_at_unix: Some(1_800_000_000),
        allow_ghost_pointer: false,
        ..ServiceHostOptions::default()
    };
    let fields = serde_json::to_value(&updated).unwrap();
    assert_eq!(fields["autoLockOnDisconnect"], true);
    assert_eq!(fields["hostDisarmAtUnix"], 1_800_000_000);
    assert_eq!(fields["allowGhostPointer"], false);
    ipc(updated);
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
            },
            was: None,
            state: None,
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
fn security_dtos_use_camel_case_and_keep_secrets_out_of_debug() {
    use serde_json::json;
    let issued: OneTimeCodeIssued = serde_json::from_value(json!({
        "summary":{"id":"unique","hint":"**XY","viewOnly":true,
            "createdAtUnix":1234,"expiresAtUnix":3034},
        "code":"ABCD-23XY"
    }))
    .unwrap();
    let debug = format!("{issued:#?}");
    assert!(debug.contains("[REDACTED]") && !debug.contains("ABCD-23XY"));
    assert_eq!(serde_json::to_value(&issued).unwrap()["code"], "ABCD-23XY");
    ipc(issued);
    assert_eq!(TotpStatus::default().mode, UnattendedAuthMode::PinOnly);
    for (mode, name) in [
        (UnattendedAuthMode::PinOnly, "pinOnly"),
        (UnattendedAuthMode::TotpOnly, "totpOnly"),
        (UnattendedAuthMode::PinAndTotp, "pinAndTotp"),
    ] {
        let status = TotpStatus {
            configured: true,
            mode,
            updated_at_unix: Some(1234),
        };
        assert_eq!(
            serde_json::to_value(&status).unwrap(),
            json!({"configured":true,"mode":name,"updatedAtUnix":1234})
        );
        ipc(status);
    }
    for bucket in ["access", "alert"] {
        let mut entry: SecurityLogEntry = serde_json::from_value(json!({
            "id":4,"tsUnix":1234,"bucket":bucket,"event":"connected",
            "peerId":"private-id","peerName":"private-name","peerIp":"100.64.0.2",
            "detail":"private-detail","count":1
        }))
        .unwrap();
        assert_eq!((entry.last_seen_unix, &entry.session_id), (None, &None));
        let legacy = serde_json::to_value(&entry).unwrap();
        assert!(legacy.get("lastSeenUnix").is_none() && legacy.get("sessionId").is_none());
        entry.last_seen_unix = Some(1235);
        entry.session_id = Some("private-session".into());
        let wire = serde_json::to_value(&entry).unwrap();
        assert_eq!(wire["lastSeenUnix"], 1235);
        assert_eq!(wire["sessionId"], "private-session");
        let debug = format!("{entry:?}");
        assert!(!debug.contains("private-") && !debug.contains("100.64.0.2"));
        ipc(entry);
    }
    let summary: DiagSummary = serde_json::from_value(json!({
        "bytesUsed":512,"bytesCap":65536,"exportText":"diagnostic",
        "entries":[{"tsUnix":1234,"source":"svc","stage":"start",
                    "win32":5,"count":1,"rawCode":"5"}]
    }))
    .unwrap();
    assert_eq!(summary.entries[0].win32, Some(5));
    ipc(summary);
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

#[test]
fn peer_inbound_policy_ipc_round_trip_and_redaction() {
    let legacy: DeviceAccess =
        serde_json::from_value(serde_json::json!({"enabled": true, "devices": []})).unwrap();
    assert!(legacy.enabled && legacy.devices.is_empty() && legacy.peer_rules.is_empty());
    assert!(!legacy.peer_tag_policy_supported);
    assert_eq!(legacy.peer_tag_policy, PeerTagPolicy::default());
    let supported_off = DeviceAccess {
        peer_tag_policy_supported: true,
        ..legacy.clone()
    };
    let off = serde_json::to_value(&supported_off).unwrap();
    assert_eq!(off["peerTagPolicySupported"], true);
    assert_eq!(
        off["peerTagPolicy"],
        serde_json::json!({"network": "", "dnsSuffix": "", "tags": []})
    );
    ipc(supported_off);
    assert_eq!(
        legacy.default_inbound_policy,
        DefaultInboundPolicy::AllowAll
    );

    let rule = PeerInboundRule {
        network: "private.ts.net".into(),
        peer_id: "peer-secret-id".into(),
        peer_name: "OFFICE-PC".into(),
        peer_ip: "100.64.10.2".into(),
        policy: PeerInboundPolicy::AlwaysApprove,
        view_only_only: true,
        updated_at_unix: 1_700_000_000,
    };
    let access = DeviceAccess {
        enabled: true,
        devices: Vec::new(),
        peer_rules: vec![
            rule.clone(),
            PeerInboundRule {
                network: "other.ts.net".into(),
                policy: PeerInboundPolicy::Trusted,
                view_only_only: false,
                ..rule.clone()
            },
        ],
        default_inbound_policy: DefaultInboundPolicy::AllowlistOnly,
        peer_tag_policy_supported: true,
        peer_tag_policy: PeerTagPolicy {
            network: "private.ts.net".into(),
            dns_suffix: "hidden.ts.net".into(),
            tags: vec!["tag:office-pcs".into()],
            blocked_tags: vec!["tag:private-lab".into()],
            inactive_tags: vec!["tag:private-lab".into()],
            ..Default::default()
        },
    };
    let serialized = serde_json::to_value(&access).unwrap();
    let policy = &access.peer_tag_policy;
    let req = ServiceIpcRequest::SetPeerTagPolicy {
        policy: policy.clone(),
    };
    assert_eq!(
        serde_json::to_value(&req).unwrap(),
        serde_json::json!({"op": "setPeerTagPolicy", "policy": serialized["peerTagPolicy"]})
    );
    for debug in [
        format!("{policy:?}"),
        format!("{access:?}"),
        format!("{req:?}"),
    ] {
        assert!(
            !debug.contains("office-pcs")
                && !debug.contains("private-lab")
                && !debug.contains("private.ts.net")
                && !debug.contains("hidden.ts.net")
        );
    }
    ipc(req);
    assert_eq!(serialized["defaultInboundPolicy"], "allowlistOnly");
    assert_eq!(serialized["peerTagPolicySupported"], true);
    assert_eq!(serialized["peerTagPolicy"]["dnsSuffix"], "hidden.ts.net");
    assert_eq!(
        serialized["peerTagPolicy"]["inactiveTags"],
        serde_json::json!(["tag:private-lab"])
    );
    let rules = &serialized["peerRules"];
    assert_eq!(rules[0]["peerId"], rules[1]["peerId"]);
    assert_eq!(rules[0]["network"], "private.ts.net");
    assert_eq!(rules[0]["policy"], "alwaysApprove");
    assert_eq!(rules[0]["viewOnlyOnly"], true);
    assert_eq!(rules[1]["network"], "other.ts.net");
    assert_eq!(rules[1]["policy"], "trusted");
    let decoded: DeviceAccess = serde_json::from_value(serialized).unwrap();
    assert_eq!(decoded, access);
    let mut legacy_rule = serde_json::to_value(&rule).unwrap();
    legacy_rule.as_object_mut().unwrap().remove("viewOnlyOnly");
    legacy_rule.as_object_mut().unwrap().remove("network");
    let decoded_rule: PeerInboundRule = serde_json::from_value(legacy_rule.clone()).unwrap();
    assert!(decoded_rule.network.is_empty());
    assert!(!decoded_rule.view_only_only);
    assert_eq!(serde_json::to_value(decoded_rule).unwrap(), legacy_rule);
    let rule_debug = format!("{rule:?}");
    assert!(
        !rule_debug.contains("peer-secret-id")
            && !rule_debug.contains("OFFICE-PC")
            && !rule_debug.contains("private.ts.net")
    );

    for (policy, name) in [
        (DefaultInboundPolicy::AllowAll, "allowAll"),
        (DefaultInboundPolicy::AlwaysApprove, "alwaysApprove"),
        (DefaultInboundPolicy::AllowlistOnly, "allowlistOnly"),
    ] {
        let req = ServiceIpcRequest::SetDefaultInboundPolicy { policy };
        assert_eq!(
            serde_json::to_value(&req).unwrap(),
            serde_json::json!({"op": "setDefaultInboundPolicy", "policy": name})
        );
        ipc(req);
    }
    assert_eq!(
        serde_json::to_value(PeerInboundPolicy::Trusted).unwrap(),
        "trusted"
    );

    let req = ServiceIpcRequest::SetPeerInboundPolicy {
        network: "tailnet.ts.net".into(),
        peer_id: "peer-secret-id".into(),
        peer_name: "OFFICE-PC".into(),
        peer_ip: "100.64.10.2".into(),
        policy: PeerInboundPolicy::Blocked,
    };
    let req_debug = format!("{req:?}");
    assert!(
        req_debug.contains("Blocked")
            && !req_debug.contains("peer-secret-id")
            && !req_debug.contains("tailnet.ts.net")
    );
    let buf = encode_ipc_message(&req).unwrap();
    let (back, consumed) = decode_ipc_message::<ServiceIpcRequest>(&buf).unwrap();
    assert_eq!(consumed, buf.len());
    assert_eq!(back, req);
}

#[test]
fn peer_tag_policy_requires_a_canonical_exact_match_in_its_own_network() {
    let off = PeerTagPolicy::default();
    assert!(off.is_valid() && !off.is_restricted() && off.permits("", "", &[]));
    let policy = PeerTagPolicy {
        network: "office".into(),
        dns_suffix: "team-1.ts.net".into(),
        tags: vec!["tag:work".into(), "tag:pc-1".into()],
        ..Default::default()
    };
    let suffix = policy.dns_suffix.as_str();
    assert!(policy.is_valid() && policy.is_restricted());
    for allowed in &policy.tags {
        assert!(policy.permits(
            "office",
            "TEAM-1.TS.NET",
            &["tag:other".into(), allowed.clone()]
        ));
        assert!(!policy.permits("Office", suffix, std::slice::from_ref(allowed)));
    }
    for foreign in ["", "team-2.ts.net", "other.team-1.ts.net", "team-1.ts.net."] {
        assert!(!policy.permits("office", foreign, &policy.tags));
    }
    assert!(!policy.permits("office", suffix, &[]));
    for other in ["work", "tag:wo", "tag:work-2", "tag:WORK", "tag:*"] {
        assert!(!policy.permits("office", suffix, &[other.into()]));
    }
    for network in ["", " ", " office", "off\nice"] {
        let malformed = PeerTagPolicy {
            network: network.into(),
            ..policy.clone()
        };
        assert!(malformed.is_restricted() && !malformed.is_valid());
        assert!(!malformed.permits(network, suffix, &policy.tags));
    }
    let mut malformed = policy.clone();
    malformed.tags.clear();
    assert!(malformed.is_restricted() && !malformed.is_valid());
    assert!(!malformed.permits("office", suffix, &policy.tags));
    for bad in [
        "", "tag:", "tag:1", "tag:-a", "TAG:a", "tag:A", "tag:a_b", "tag:é", "tag:a ", "tag:work",
    ] {
        malformed.tags = vec!["tag:work".into(), bad.into()];
        assert!(!malformed.is_valid() && !malformed.permits("office", suffix, &policy.tags));
    }
    assert!(valid_peer_tag(&format!("tag:{}", "a".repeat(63))));
    assert!(!valid_peer_tag(&format!("tag:{}", "a".repeat(64))));
    malformed.tags = (0..32).map(|i| format!("tag:pc-{i}")).collect();
    assert!(malformed.is_valid());
    malformed.tags.push("tag:work".into());
    assert!(!malformed.is_valid() && !malformed.permits("office", suffix, &policy.tags));
}

#[test]
fn peer_tag_policy_never_treats_an_incomplete_scope_as_a_wildcard() {
    let old = serde_json::json!({"network": "office", "tags": ["tag:work"]});
    assert!(serde_json::from_value::<PeerTagPolicy>(old).is_err());
    let mut policy = PeerTagPolicy {
        network: "office".into(),
        dns_suffix: String::new(),
        tags: vec!["tag:work".into()],
        ..Default::default()
    };
    for suffix in [
        "",
        ".",
        ".net",
        "test.",
        "a..net",
        "TEST",
        "é",
        "a b",
        "*.ts.net",
        "x/y",
        "x\\y",
        "-bad",
        "bad-",
        "a.example_1",
    ] {
        policy.dns_suffix = suffix.into();
        assert!(policy.is_restricted() && !policy.is_valid());
        assert!(!policy.permits("office", suffix, &policy.tags));
    }
    assert!(valid_tag_dns_suffix("office"));
    assert!(valid_tag_dns_suffix("a1.b-2.3"));
    assert!(!valid_tag_dns_suffix(&"a".repeat(64)));
    let label = "a".repeat(63);
    let longest = format!("{label}.{label}.{label}.{}", "b".repeat(61));
    assert!(valid_tag_dns_suffix(&longest));
    assert!(!valid_tag_dns_suffix(&format!("{longest}b")));
    let suffix_only = PeerTagPolicy {
        dns_suffix: "team.ts.net".into(),
        ..Default::default()
    };
    assert!(suffix_only.is_restricted() && !suffix_only.is_valid());
}

#[test]
fn peer_tag_policy_loosens_only_when_admitting_new_peers() {
    let off = PeerTagPolicy::default();
    let prior = PeerTagPolicy {
        network: "office".into(),
        dns_suffix: "team.ts.net".into(),
        tags: vec!["tag:one".into(), "tag:two".into()],
        ..Default::default()
    };
    assert!(!prior.loosens(&off));
    assert!(off.loosens(&prior));
    let mut next = prior.clone();
    next.tags.reverse();
    assert!(!next.loosens(&prior));
    next.tags.pop();
    assert!(!next.loosens(&prior));
    assert!(prior.loosens(&next));
    next.network = "other".into();
    assert!(next.loosens(&prior));
    next.network = prior.network.clone();
    next.dns_suffix = "other.ts.net".into();
    assert!(next.loosens(&prior));
    next.dns_suffix = prior.dns_suffix.clone();
    next.tags[0] = "tag:three".into();
    assert!(next.loosens(&prior));
}

#[test]
fn peer_tag_policy_blocked_tags_win_and_disabled_preserves_rules() {
    let allow_and_deny = PeerTagPolicy {
        network: "office".into(),
        dns_suffix: "team.ts.net".into(),
        tags: vec!["tag:studio".into()],
        blocked_tags: vec!["tag:guest".into()],
        ..Default::default()
    };
    assert!(allow_and_deny.is_valid());
    assert!(allow_and_deny.has_entries());
    assert!(allow_and_deny.is_restricted());
    assert!(allow_and_deny.permits("office", "team.ts.net", &["tag:studio".into()]));
    // Deny always wins over allow on intersection peers.
    assert!(!allow_and_deny.permits(
        "office",
        "team.ts.net",
        &["tag:studio".into(), "tag:guest".into()]
    ));
    assert!(!allow_and_deny.permits("office", "team.ts.net", &["tag:other".into()]));

    // Deny-only policy permits untagged or other-tagged peers in the same tailnet,
    // while blocking peers carrying a blocked tag.
    let deny_only = PeerTagPolicy {
        network: "office".into(),
        dns_suffix: "team.ts.net".into(),
        tags: Vec::new(),
        blocked_tags: vec!["tag:guest".into()],
        ..Default::default()
    };
    assert!(deny_only.is_valid() && deny_only.is_restricted());
    assert!(deny_only.permits("office", "team.ts.net", &[]));
    assert!(deny_only.permits("office", "team.ts.net", &["tag:studio".into()]));
    assert!(!deny_only.permits("office", "team.ts.net", &["tag:guest".into()]));
    assert!(deny_only.loosens(&allow_and_deny));
    assert!(!allow_and_deny.loosens(&deny_only));

    // Overlap between allowed and blocked tags is invalid.
    let overlap = PeerTagPolicy {
        blocked_tags: vec!["tag:studio".into()],
        ..allow_and_deny.clone()
    };
    assert!(!overlap.is_valid());
    assert!(!overlap.permits("office", "team.ts.net", &["tag:studio".into()]));

    // Paused (`disabled: true`) keeps saved tags valid, permits all peers, and loosens active.
    let paused = PeerTagPolicy {
        disabled: true,
        ..allow_and_deny.clone()
    };
    assert!(paused.is_valid());
    assert!(paused.has_entries());
    assert!(!paused.is_restricted());
    assert!(paused.permits("other", "other.ts.net", &["tag:guest".into()]));
    assert!(paused.loosens(&allow_and_deny));
    assert!(!allow_and_deny.loosens(&paused));
    assert!(!paused.same_rules(&allow_and_deny));

    // Empty policy with `disabled: true` is non-canonical / invalid.
    let empty_disabled = PeerTagPolicy {
        disabled: true,
        ..Default::default()
    };
    assert!(!empty_disabled.is_valid());

    // Round-trip serialization preserves both blockedTags and disabled.
    let json = serde_json::to_value(&paused).unwrap();
    assert_eq!(json["blockedTags"], serde_json::json!(["tag:guest"]));
    assert_eq!(json["disabled"], true);
    let back: PeerTagPolicy = serde_json::from_value(json).unwrap();
    assert_eq!(back, paused);
}

#[test]
fn peer_tag_policy_inactive_registry_round_trips_without_changing_legacy_rules() {
    let mut wire = serde_json::json!({
        "network": "office", "dnsSuffix": "team.ts.net",
        "tags": ["tag:studio"], "blockedTags": ["tag:guest"]
    });
    let legacy: PeerTagPolicy = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(&legacy).unwrap(), wire);
    assert!(!legacy.permits("office", "team.ts.net", &[]));
    wire["inactiveTags"] = serde_json::json!([]);
    assert_eq!(
        serde_json::from_value::<PeerTagPolicy>(wire.clone()).unwrap(),
        legacy
    );

    wire["inactiveTags"] = serde_json::json!(["tag:guest", "tag:studio"]);
    let dormant: PeerTagPolicy = serde_json::from_value(wire.clone()).unwrap();
    assert!(dormant.is_valid() && dormant.has_entries());
    assert!(!dormant.disabled && !dormant.is_restricted());
    assert!(dormant.permits("other", "", &["tag:guest".into()]));
    assert_eq!(serde_json::to_value(&dormant).unwrap(), wire);
    assert!(!dormant.same_rules(&legacy));
    assert!(dormant.loosens(&legacy) && !legacy.loosens(&dormant));
    let mut reordered = dormant.clone();
    reordered.inactive_tags.reverse();
    assert!(reordered.same_rules(&dormant));
    reordered.disabled = true;
    assert!(!reordered.same_rules(&dormant));
    assert!(!reordered.loosens(&dormant) && !dormant.loosens(&reordered));
    std::mem::swap(&mut reordered.tags, &mut reordered.blocked_tags);
    reordered.disabled = false;
    assert!(!reordered.same_rules(&dormant));
    assert!(!reordered.loosens(&dormant) && !dormant.loosens(&reordered));
}

#[test]
fn peer_tag_policy_rejects_invalid_inactive_sets_even_while_paused() {
    let mut policy = PeerTagPolicy {
        network: "office".into(),
        dns_suffix: "team.ts.net".into(),
        tags: vec!["tag:studio".into()],
        blocked_tags: vec!["tag:guest".into()],
        ..Default::default()
    };
    for inactive in [
        vec!["tag:missing".into()],
        vec!["tag:STUDIO".into()],
        vec!["tag:guest".into(), "tag:guest".into()],
    ] {
        policy.inactive_tags = inactive;
        for disabled in [false, true] {
            policy.disabled = disabled;
            assert!(!policy.is_valid() && policy.is_restricted());
            assert!(!policy.permits("office", "team.ts.net", &policy.tags));
        }
    }
    let orphan = PeerTagPolicy {
        inactive_tags: vec!["tag:guest".into()],
        ..Default::default()
    };
    assert!(orphan.has_entries() && !orphan.is_valid() && !orphan.permits("", "", &[]));

    policy.tags = (0..31).map(|i| format!("tag:pc-{i}")).collect();
    policy.inactive_tags.clone_from(&policy.tags);
    policy.inactive_tags.push("tag:guest".into());
    assert!(policy.is_valid());
    policy.blocked_tags.push("tag:extra".into());
    assert!(!policy.is_valid());
}

#[test]
fn peer_tag_policy_toggles_only_compare_effective_allow_and_block_sets() {
    let registered = PeerTagPolicy {
        network: "office".into(),
        dns_suffix: "team.ts.net".into(),
        tags: vec!["tag:ops".into(), "tag:desk".into()],
        blocked_tags: vec!["tag:guest".into()],
        inactive_tags: vec!["tag:desk".into()],
        ..Default::default()
    };
    let permits =
        |policy: &PeerTagPolicy, tags: &[String]| policy.permits("office", "team.ts.net", tags);
    let mixed = ["tag:ops".into(), "tag:guest".into()];
    assert!(permits(&registered, &["tag:ops".into()]));
    assert!(!permits(&registered, &["tag:desk".into()]));
    assert!(!permits(&registered, &mixed));
    let mut next = registered.clone();
    next.inactive_tags.clear();
    assert!(permits(&next, &["tag:desk".into()]));
    assert!(next.loosens(&registered) && !registered.loosens(&next));

    next.inactive_tags = vec!["tag:desk".into(), "tag:guest".into()];
    assert!(permits(&next, &mixed) && !permits(&next, &[]));
    assert!(next.loosens(&registered) && !registered.loosens(&next));
    next.inactive_tags.clone_from(&next.tags);
    assert!(permits(&next, &[]) && !permits(&next, &mixed));
    assert!(!next.permits("other", "team.ts.net", &[]));
    assert!(!next.permits("office", "", &[]));
    assert!(next.loosens(&registered) && !registered.loosens(&next));
    let mut dormant = next.clone();
    dormant.inactive_tags.push("tag:guest".into());
    assert!(dormant.loosens(&next) && !next.loosens(&dormant));
    assert!(!dormant.is_restricted() && permits(&dormant, &mixed));
}

#[test]
fn effective_inbound_policy_matrix_is_exact_and_ranks_are_monotonic() {
    use DefaultInboundPolicy as Host;
    use EffectiveInboundPolicy as Effective;
    use PeerInboundPolicy as Peer;
    let matrix = [
        (Host::AllowAll, Peer::Default, Effective::Normal),
        (Host::AllowAll, Peer::Trusted, Effective::Normal),
        (
            Host::AllowAll,
            Peer::AlwaysApprove,
            Effective::AlwaysApprove,
        ),
        (Host::AllowAll, Peer::Blocked, Effective::Blocked),
        (Host::AlwaysApprove, Peer::Default, Effective::AlwaysApprove),
        (Host::AlwaysApprove, Peer::Trusted, Effective::Normal),
        (
            Host::AlwaysApprove,
            Peer::AlwaysApprove,
            Effective::AlwaysApprove,
        ),
        (Host::AlwaysApprove, Peer::Blocked, Effective::Blocked),
        (Host::AllowlistOnly, Peer::Default, Effective::Blocked),
        (Host::AllowlistOnly, Peer::Trusted, Effective::Normal),
        (Host::AllowlistOnly, Peer::AlwaysApprove, Effective::Blocked),
        (Host::AllowlistOnly, Peer::Blocked, Effective::Blocked),
    ];
    for (host, peer, expected) in matrix {
        assert_eq!(
            effective_inbound_policy(host, peer),
            expected,
            "{host:?} x {peer:?}"
        );
    }
    // Mirroring relies on this: a higher rank never loosens the combined policy.
    let level = |effective| match effective {
        Effective::Normal => 0,
        Effective::AlwaysApprove => 1,
        Effective::Blocked => 2,
    };
    for (host_a, peer_a, a) in matrix {
        for (host_b, peer_b, b) in matrix {
            if host_a.strictness() >= host_b.strictness()
                && peer_a.strictness() >= peer_b.strictness()
            {
                assert!(
                    level(a) >= level(b),
                    "{host_a:?}/{peer_a:?} vs {host_b:?}/{peer_b:?}"
                );
            }
        }
    }
}

#[test]
fn settings_gate_fields_reach_the_ui_in_camel_case() {
    let json = |gate: &SettingsGateState| serde_json::to_value(gate).unwrap();
    let auth = SettingsGateState::AuthenticationRequired {
        pin: true,
        totp: false,
        remote_session: true,
    };
    let blocked = SettingsGateState::BlockedByRemote { can_pause: true };
    assert_eq!(
        json(&auth),
        serde_json::json!({
            "state": "authenticationRequired", "pin": true, "totp": false, "remoteSession": true
        })
    );
    assert_eq!(
        json(&blocked),
        serde_json::json!({ "state": "blockedByRemote", "canPause": true })
    );
    // A service from before the rename still parses.
    for (old, gate) in [
        (
            r#"{"state":"authenticationRequired","pin":true,"totp":false,"remote_session":true}"#,
            auth,
        ),
        (r#"{"state":"blockedByRemote","can_pause":true}"#, blocked),
    ] {
        assert_eq!(
            serde_json::from_str::<SettingsGateState>(old).unwrap(),
            gate
        );
    }
}

#[test]
fn monitor_physical_point_enforces_bounds_rounding_and_overflow() {
    let monitor = |origin_x, origin_y, width, height| MonitorInfo {
        id: 1,
        name: "DISPLAY1".into(),
        width,
        height,
        origin_x,
        origin_y,
        dpi_scale_percent: 100,
        is_primary: true,
        is_virtual: false,
    };

    // Inclusive endpoints never spill onto an adjacent monitor.
    let primary = monitor(0, 0, 1920, 1080);
    assert_eq!(primary.physical_point(0, 0), Some((0, 0)));
    assert_eq!(primary.physical_point(10_000, 10_000), Some((1919, 1079)));
    assert_eq!(primary.physical_point(10_001, 0), None);
    assert_eq!(primary.physical_point(0, 10_001), None);
    assert_eq!(primary.physical_point(u16::MAX, u16::MAX), None);

    // Half-up rounding (+5_000) and minimal 1x1 monitor.
    let hundred = monitor(0, 0, 100, 100);
    assert_eq!(hundred.physical_point(5_000, 5_000), Some((50, 50)));
    assert_eq!(hundred.physical_point(50, 51), Some((0, 1)));
    let tiny = monitor(10, -20, 1, 1);
    assert_eq!(tiny.physical_point(0, 0), Some((10, -20)));
    assert_eq!(tiny.physical_point(10_000, 10_000), Some((10, -20)));

    // Zero dimensions are rejected even at normalized origin.
    assert_eq!(monitor(0, 0, 0, 1080).physical_point(0, 0), None);
    assert_eq!(monitor(0, 0, 1920, 0).physical_point(0, 0), None);

    // Negative monitor origin stays strictly within [origin, origin + size - 1].
    let left = monitor(-1920, -1080, 1920, 1080);
    assert_eq!(left.physical_point(0, 0), Some((-1920, -1080)));
    assert_eq!(left.physical_point(5_000, 5_000), Some((-960, -540)));
    assert_eq!(left.physical_point(10_000, 10_000), Some((-1, -1)));

    // Full u32 span from i32::MIN uses 64-bit intermediate math without overflowing.
    let wide = monitor(i32::MIN, i32::MIN, u32::MAX, u32::MAX);
    assert_eq!(
        wide.physical_point(10_000, 10_000),
        Some((i32::MAX - 1, i32::MAX - 1))
    );

    // Positive overflow past i32::MAX is rejected cleanly.
    let edge_x = monitor(i32::MAX, 0, 2, 2);
    assert_eq!(edge_x.physical_point(0, 0), Some((i32::MAX, 0)));
    assert_eq!(edge_x.physical_point(10_000, 0), None);
    let edge_y = monitor(0, i32::MAX, 2, 2);
    assert_eq!(edge_y.physical_point(0, 0), Some((0, i32::MAX)));
    assert_eq!(edge_y.physical_point(0, 10_000), None);
}
