use super::*;
use serde_json::json;

fn control_frame(json: &str) -> Vec<u8> {
    let mut wire = vec![0; FRAME_HEADER_LEN];
    wire.extend_from_slice(json.as_bytes());
    codec::header(&mut wire, FrameKind::Control);
    wire
}

fn sample_hevc_frame(sequence: u64, monitor_id: u32, is_keyframe: bool) -> EncodedFrame {
    EncodedFrame {
        sequence,
        monitor_id,
        width: 1920,
        height: 1080,
        timestamp_ms: 12_345,
        codec: VideoCodec::HevcAnnexB,
        is_keyframe,
        rects: Vec::new(),
        payload: vec![0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01],
    }
}

#[test]
fn plan_a_extensions_are_strictly_extra_only_and_listed_in_all_extra_extensions() {
    assert_eq!(EXT_VIDEO_HEVC, "videoHevc");
    assert_eq!(EXT_AUDIO_OPUS, "audioOpus");
    assert_eq!(EXT_QUIC_TRANSPORT, "quicTransport");
    assert!(ALL_EXTRA_EXTENSIONS.len() <= 16);

    for ext in [
        EXT_REMEMBER_DEVICE,
        EXT_MOVE_WINDOW,
        EXT_MOVE_FOREGROUND_WINDOW,
        EXT_HOST_FILE_PICKER,
        EXT_REMOTE_FILE_REVEAL,
        EXT_REMOTE_FILE_HANDOFF,
        EXT_DISPLAY_MODE,
        EXT_HOST_CURTAIN,
        EXT_HOST_PRIVACY_PAUSE,
        EXT_VIDEO_HEVC,
        EXT_AUDIO_OPUS,
        EXT_QUIC_TRANSPORT,
        EXT_HOST_CURSOR_STATE,
        EXT_SUPPRESS_EDGE_SNAP,
    ] {
        assert!(ALL_EXTRA_EXTENSIONS.contains(&ext), "missing {ext}");
        assert!(is_extra_extension(ext));
    }
    assert!(!ALL_EXTRA_EXTENSIONS.contains(&EXT_FILE_PULL));
    assert!(is_extra_extension(EXT_FILE_PULL));

    // No duplicates in ALL_EXTRA_EXTENSIONS.
    for (i, ext) in ALL_EXTRA_EXTENSIONS.iter().enumerate() {
        assert!(!ALL_EXTRA_EXTENSIONS[..i].contains(ext), "duplicate {ext}");
    }

    // None of the 8 legacy base extensions may appear in ALL_EXTRA_EXTENSIONS.
    for base in [
        EXT_MULTI_MONITOR_STREAM,
        EXT_DESKTOP_STATE,
        EXT_VIRTUAL_DISPLAY,
        EXT_SESSION_RESUME,
        EXT_CLIPBOARD_SYNC,
        EXT_CLIPBOARD_IMAGE,
        EXT_FILE_TRANSFER,
        EXT_QUICK_ACTION_CHORD,
    ] {
        assert!(!is_extra_extension(base), "base ext in extra list: {base}");
    }

    // Base `extensions` strictly forbids Plan A 3 extensions in both directions
    // for both Hello and HelloAck.
    for template in [
        json!({
            "type": "hello",
            "protocolVersion": 1,
            "clientName": "viewer",
            "peerId": "p1",
            "capabilities": ["h264AnnexB"],
            "extensions": [],
            "extraExtensions": []
        }),
        json!({
            "type": "helloAck",
            "protocolVersion": 1,
            "hostName": "host",
            "hostFingerprintSha256": "fp",
            "authModes": ["hostApprovalPopup"],
            "monitors": [],
            "activeDesktop": "default",
            "extensions": [],
            "extraExtensions": []
        }),
    ] {
        // The full base and extra catalogs fit together in one handshake.
        let mut valid_all = template.clone();
        valid_all["extensions"] = json!([
            EXT_MULTI_MONITOR_STREAM,
            EXT_DESKTOP_STATE,
            EXT_VIRTUAL_DISPLAY,
            EXT_SESSION_RESUME,
            EXT_CLIPBOARD_SYNC,
            EXT_CLIPBOARD_IMAGE,
            EXT_FILE_TRANSFER,
            EXT_QUICK_ACTION_CHORD
        ]);
        valid_all["extraExtensions"] = json!(ALL_EXTRA_EXTENSIONS);
        let msg: WireMessage = serde_json::from_value(valid_all.clone()).unwrap();
        let wire = encode_wire_message(&msg).unwrap();
        assert_eq!(decode_pre_auth_wire_message(&wire).unwrap().0, msg);

        // Placing any extra-only extension into base `extensions` is rejected both
        // on encode and decode (including pre-auth).
        for forbidden in [
            EXT_VIDEO_HEVC,
            EXT_AUDIO_OPUS,
            EXT_QUIC_TRANSPORT,
            EXT_HOST_CURSOR_STATE,
            EXT_SUPPRESS_EDGE_SNAP,
        ] {
            let mut bad = template.clone();
            bad["extensions"] = json!([forbidden]);
            let raw = control_frame(&bad.to_string());
            let bad_msg: WireMessage = serde_json::from_value(bad).unwrap();
            assert!(encode_wire_message(&bad_msg).is_err(), "{forbidden}");
            assert!(decode_wire_message(&raw).is_err(), "{forbidden}");
            assert!(decode_pre_auth_wire_message(&raw).is_err(), "{forbidden}");
        }
    }
}

#[test]
fn display_extensions_need_what_they_are_built_on() {
    let needs = [
        EXT_DESKTOP_STATE,
        EXT_MULTI_MONITOR_STREAM,
        EXT_VIRTUAL_DISPLAY,
    ];
    let offered = [
        EXT_DISPLAY_MODE,
        EXT_HOST_CURTAIN,
        EXT_HOST_PRIVACY_PAUSE,
        EXT_REMEMBER_DEVICE,
    ];
    for mask in 0..8 {
        let base: Vec<String> = (0..3)
            .filter(|i| mask & (1 << i) != 0)
            .map(|i| needs[i].to_owned())
            .collect();
        let mut shared = base.clone();
        shared.retain(|e| mask & 3 == 3 || e != EXT_VIRTUAL_DISPLAY);
        assert_eq!(shared_base_extensions(&needs, &base), shared);
        let mut extra = offered.map(str::to_owned).to_vec();
        restrict_display_extensions(&base, &mut extra);
        let desktop = mask & 1 != 0;
        let kept = [mask == 7, desktop, desktop, true];
        for (name, kept) in offered.into_iter().zip(kept) {
            assert_eq!(extra.iter().any(|e| e == name), kept, "{name} {base:?}");
        }
    }
}

#[test]
fn media_extension_dependencies_and_session_resume_rules() {
    let mut extra = vec![
        EXT_REMEMBER_DEVICE.into(),
        EXT_VIDEO_HEVC.into(),
        EXT_AUDIO_OPUS.into(),
        EXT_QUIC_TRANSPORT.into(),
    ];
    restrict_media_extensions(&[], &mut extra);
    assert_eq!(
        extra,
        vec![
            EXT_REMEMBER_DEVICE.to_owned(),
            EXT_QUIC_TRANSPORT.to_owned()
        ]
    );

    let mut extra_with_desktop = vec![
        EXT_REMEMBER_DEVICE.into(),
        EXT_VIDEO_HEVC.into(),
        EXT_AUDIO_OPUS.into(),
        EXT_QUIC_TRANSPORT.into(),
    ];
    restrict_media_extensions(&[EXT_DESKTOP_STATE.into()], &mut extra_with_desktop);
    assert_eq!(extra_with_desktop.len(), 4);

    let orig_base = vec![EXT_DESKTOP_STATE.into(), EXT_SESSION_RESUME.into()];
    let orig_extra = vec![
        EXT_REMEMBER_DEVICE.into(),
        EXT_HOST_PRIVACY_PAUSE.into(),
        EXT_VIDEO_HEVC.into(),
        EXT_QUIC_TRANSPORT.into(),
    ];
    // Exact match passes.
    assert!(is_resume_extensions_compatible(
        &orig_base,
        &orig_extra,
        &orig_base,
        &orig_extra
    ));
    // Shrinking media extensions passes (e.g. QUIC or HEVC dropped during grace).
    assert!(is_resume_extensions_compatible(
        &orig_base,
        &orig_extra,
        &orig_base,
        &[EXT_REMEMBER_DEVICE.into(), EXT_HOST_PRIVACY_PAUSE.into()]
    ));
    assert!(is_resume_extensions_compatible(
        &orig_base,
        &orig_extra,
        &orig_base,
        &[
            EXT_REMEMBER_DEVICE.into(),
            EXT_HOST_PRIVACY_PAUSE.into(),
            EXT_QUIC_TRANSPORT.into(),
            EXT_VIDEO_HEVC.into(),
        ]
    ));
    // Adding a media extension on resume fails.
    assert!(!is_resume_extensions_compatible(
        &orig_base,
        &orig_extra,
        &orig_base,
        &[
            EXT_REMEMBER_DEVICE.into(),
            EXT_HOST_PRIVACY_PAUSE.into(),
            EXT_VIDEO_HEVC.into(),
            EXT_AUDIO_OPUS.into(),
        ]
    ));
    // Duplicate media extension on resume fails.
    assert!(!is_resume_extensions_compatible(
        &orig_base,
        &orig_extra,
        &orig_base,
        &[
            EXT_REMEMBER_DEVICE.into(),
            EXT_HOST_PRIVACY_PAUSE.into(),
            EXT_VIDEO_HEVC.into(),
            EXT_VIDEO_HEVC.into(),
        ]
    ));
    // Dropping or reordering non-media security/base extensions fails.
    assert!(!is_resume_extensions_compatible(
        &orig_base,
        &orig_extra,
        &orig_base,
        &[EXT_HOST_PRIVACY_PAUSE.into(), EXT_REMEMBER_DEVICE.into()]
    ));
    assert!(!is_resume_extensions_compatible(
        &orig_base,
        &orig_extra,
        &[EXT_SESSION_RESUME.into(), EXT_DESKTOP_STATE.into()],
        &orig_extra
    ));
}

#[test]
fn hevc_wire_code_4_enforces_fail_closed_negotiation_and_chunking() {
    assert_eq!(VideoCodec::HevcAnnexB.wire_code(), 4);
    assert_eq!(VideoCodec::from_wire_code(4), Some(VideoCodec::HevcAnnexB));
    assert_eq!(VideoCodec::from_wire_code(5), None);
    assert!(VideoCodec::HevcAnnexB.is_annex_b());
    assert!(VideoCodec::H264AnnexB.is_annex_b());
    assert!(!VideoCodec::DirtyRectBgraRaw.is_annex_b());
    assert!(!VideoCodec::DirtyRectBgraZlib.is_annex_b());

    let frame = sample_hevc_frame(7, 2, true);

    // Outbound Fail-Closed when not negotiated.
    assert!(encode_video_frame(&frame, false).is_err());

    // Outbound succeeds when negotiated; wire byte 40 (header 12 + offset 28) is 4.
    let wire = encode_video_frame(&frame, true).unwrap();
    assert_eq!(wire[FRAME_HEADER_LEN + 28], 4);

    // Inbound Fail-Closed by default and when hevc_negotiated == false.
    assert!(decode_encoded_frame(&wire).is_err());
    assert!(decode_video_frame(&wire, false).is_err());
    assert!(decode_video_payload(&wire[FRAME_HEADER_LEN..]).is_err());
    assert!(decode_video_payload_negotiated(&wire[FRAME_HEADER_LEN..], false).is_err());

    // Inbound succeeds when negotiated.
    assert_eq!(
        decode_video_frame(&wire, true).unwrap(),
        (frame.clone(), wire.len())
    );
    assert_eq!(
        decode_video_payload_negotiated(&wire[FRAME_HEADER_LEN..], true).unwrap(),
        frame
    );

    // Unnegotiated chunk assemblers reject HEVC (both unchunked and fragmented).
    let chunks = split_encoded_frame_chunks(&frame, FRAME_HEADER_LEN + 16 + 10).unwrap();
    assert!(chunks.len() > 1);
    let mut unneg_single = FrameChunkAssembler::new(MAX_ASSEMBLED_BYTES);
    assert!(unneg_single.push_wire_frame(&wire).is_err());
    let mut err_seen = false;
    for c in &chunks {
        if unneg_single.push_wire_frame(c).is_err() {
            err_seen = true;
            break;
        }
    }
    assert!(
        err_seen,
        "unnegotiated FrameChunkAssembler must reject chunked HEVC"
    );

    // Negotiated FrameChunkAssembler reassembles chunked HEVC cleanly.
    let mut neg_single = FrameChunkAssembler::new(MAX_ASSEMBLED_BYTES).with_hevc(true);
    let mut assembled = None;
    for c in &chunks {
        assembled = neg_single.push_wire_frame(c).unwrap();
    }
    assert_eq!(assembled, Some(frame.clone()));

    // MultiMonitorChunkAssembler: Fail-Closed by default, succeeds with `.with_hevc(true)`.
    let tagged = split_encoded_frame_chunks_tagged(&frame, FRAME_HEADER_LEN + 20 + 12).unwrap();
    assert!(tagged.len() > 1);
    let mut unneg_multi = MultiMonitorChunkAssembler::default();
    assert!(unneg_multi.push_wire_frame(&wire).is_err());
    let mut multi_err = false;
    for c in &tagged {
        if unneg_multi.push_wire_frame(c).is_err() {
            multi_err = true;
            break;
        }
    }
    assert!(
        multi_err,
        "unnegotiated MultiMonitorChunkAssembler must reject HEVC"
    );

    let mut neg_multi = MultiMonitorChunkAssembler::default().with_hevc(true);
    let mut out = None;
    for c in &tagged {
        out = neg_multi.push_wire_frame(c).unwrap();
    }
    assert_eq!(out, Some(frame));

    // Codec transition validation: switching on delta is ProtocolError; keyframe OK.
    assert!(validate_codec_transition(None, VideoCodec::HevcAnnexB, false).is_ok());
    assert!(
        validate_codec_transition(Some(VideoCodec::HevcAnnexB), VideoCodec::HevcAnnexB, false)
            .is_ok()
    );
    assert!(
        validate_codec_transition(Some(VideoCodec::HevcAnnexB), VideoCodec::H264AnnexB, false)
            .is_err()
    );
    assert!(
        validate_codec_transition(Some(VideoCodec::HevcAnnexB), VideoCodec::H264AnnexB, true)
            .is_ok()
    );
}

#[test]
fn set_video_codec_and_video_codec_feedback_round_trip_and_validate() {
    for (pref, expected_json) in [
        (VideoCodecPreference::Auto, "auto"),
        (VideoCodecPreference::Hevc, "hevc"),
        (VideoCodecPreference::H264, "h264"),
    ] {
        let msg = WireMessage::SessionControl(ControlCommand::SetVideoCodec { preference: pref });
        let value = serde_json::to_value(&msg).unwrap();
        assert_eq!(value["type"], "sessionControl");
        assert_eq!(value["kind"], "setVideoCodec");
        assert_eq!(value["preference"], expected_json);
        let wire = encode_wire_message(&msg).unwrap();
        assert_eq!(wire[6], FrameKind::Control as u8);
        assert_eq!(decode_wire_message(&wire).unwrap(), (msg, wire.len()));
        assert!(decode_pre_auth_wire_message(&wire).is_err());
    }
    // Unknown codec preference fails deserialization.
    let bad_pref =
        control_frame(r#"{"type":"sessionControl","kind":"setVideoCodec","preference":"av1"}"#);
    assert!(decode_wire_message(&bad_pref).is_err());

    // Valid VideoCodecFeedback variants (HevcAnnexB & H264AnnexB).
    for codec in [VideoCodec::HevcAnnexB, VideoCodec::H264AnnexB] {
        for reason in [
            CodecFailReason::Unsupported,
            CodecFailReason::DecodeError,
            CodecFailReason::HardwareUnavailable,
            CodecFailReason::ResourceExhausted,
            CodecFailReason::Timeout,
        ] {
            let msg = WireMessage::VideoCodecFeedback {
                monitor_id: 2,
                failed_codec: codec,
                reason,
                last_good_seq: 99,
            };
            let wire = encode_wire_message(&msg).unwrap();
            assert_eq!(wire[6], FrameKind::Control as u8);
            assert_eq!(
                decode_wire_message(&wire).unwrap(),
                (msg.clone(), wire.len())
            );
            assert!(decode_pre_auth_wire_message(&wire).is_err());
            let dbg = format!("{msg:?}");
            assert!(dbg.contains("VideoCodecFeedback"));
        }
    }

    // Tile codecs are rejected in VideoCodecFeedback on both encode and decode.
    for tile in [VideoCodec::DirtyRectBgraRaw, VideoCodec::DirtyRectBgraZlib] {
        let bad = WireMessage::VideoCodecFeedback {
            monitor_id: 1,
            failed_codec: tile,
            reason: CodecFailReason::DecodeError,
            last_good_seq: 0,
        };
        assert!(encode_wire_message(&bad).is_err());
        let raw = control_frame(&serde_json::to_string(&bad).unwrap());
        assert!(decode_wire_message(&raw).is_err());
        assert!(decode_pre_auth_wire_message(&raw).is_err());
    }
}

#[test]
fn host_cursor_state_wire_contract_and_extra_extension_compat() {
    assert_eq!(EXT_HOST_CURSOR_STATE, "hostCursorState");
    assert_eq!(ALL_EXTRA_EXTENSIONS.len(), 16);
    assert!(ALL_EXTRA_EXTENSIONS.len() <= 16);
    assert!(is_extra_extension(EXT_HOST_CURSOR_STATE));
    assert!(!MEDIA_EXTRA_EXTENSIONS.contains(&EXT_HOST_CURSOR_STATE));

    for (monitor_id, baked_in_video) in [(0, false), (0, true), (3, true), (u32::MAX, false)] {
        let msg = WireMessage::HostCursorState {
            monitor_id,
            baked_in_video,
            shape: None,
        };
        let value = serde_json::to_value(&msg).unwrap();
        assert_eq!(
            value,
            json!({
                "type": "hostCursorState",
                "monitorId": monitor_id,
                "bakedInVideo": baked_in_video,
            })
        );
        let wire = encode_wire_message(&msg).unwrap();
        assert_eq!(wire[6], FrameKind::Control as u8);
        assert_eq!(
            decode_wire_message(&wire).unwrap(),
            (msg.clone(), wire.len())
        );
        // Strictly post-auth only.
        assert!(decode_pre_auth_wire_message(&wire).is_err());
        let dbg = format!("{msg:?}");
        assert!(dbg.contains("HostCursorState"));
    }

    // SessionResume requires non-media extra extension `hostCursorState` to stay invariant.
    let base = vec![EXT_DESKTOP_STATE.into(), EXT_SESSION_RESUME.into()];
    let with_cursor = vec![EXT_HOST_CURSOR_STATE.into(), EXT_VIDEO_HEVC.into()];
    let with_cursor_no_hevc = vec![EXT_HOST_CURSOR_STATE.into()];
    let without_cursor = vec![EXT_VIDEO_HEVC.into()];
    assert!(is_resume_extensions_compatible(
        &base,
        &with_cursor,
        &base,
        &with_cursor_no_hevc
    ));
    assert!(!is_resume_extensions_compatible(
        &base,
        &with_cursor,
        &base,
        &without_cursor
    ));
    assert!(!is_resume_extensions_compatible(
        &base,
        &without_cursor,
        &base,
        &with_cursor
    ));
}

#[test]
fn host_cursor_shape_is_optional_and_round_trips_in_camel_case() {
    let legacy = json!({"type":"hostCursorState","monitorId":3,"bakedInVideo":false});
    assert_eq!(
        serde_json::from_value::<WireMessage>(legacy).unwrap(),
        WireMessage::HostCursorState {
            monitor_id: 3,
            baked_in_video: false,
            shape: None
        }
    );
    let msg = WireMessage::HostCursorState {
        monitor_id: 3,
        baked_in_video: false,
        shape: Some(RemoteCursorShape::EwResize),
    };
    assert_eq!(serde_json::to_value(&msg).unwrap()["shape"], "ewResize");
    assert!(format!("{msg:?}").contains("EwResize"));
    let wire = encode_wire_message(&msg).unwrap();
    assert_eq!(decode_wire_message(&wire).unwrap(), (msg, wire.len()));
    assert!(decode_pre_auth_wire_message(&wire).is_err());
}
