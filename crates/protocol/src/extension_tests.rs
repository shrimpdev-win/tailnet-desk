use super::*;

#[test]
fn reveal_requires_both_parents_and_explicit_offer() {
    let base = [EXT_DESKTOP_STATE.into(), EXT_FILE_TRANSFER.into()];
    for offered in [&base[..0], &base[..1], &base[1..], &base[..]] {
        let mut extra = vec![EXT_REMEMBER_DEVICE.into(), EXT_REMOTE_FILE_REVEAL.into()];
        restrict_file_extensions(offered, &mut extra);
        assert_eq!(
            extra.iter().any(|e| e == EXT_REMOTE_FILE_REVEAL),
            offered.len() == 2
        );
        assert_eq!(extra[0], EXT_REMEMBER_DEVICE);
        assert!(!extra.iter().any(|e| e == EXT_HOST_FILE_PICKER));
    }
}

#[test]
fn reveal_controls_are_bounded_post_auth_and_redacted() {
    let check = |msg: WireMessage, valid| {
        let raw = control(&serde_json::to_string(&msg).unwrap());
        assert_eq!(decode_wire_message(&raw).is_ok(), valid);
        assert!(decode_pre_auth_wire_message(&raw).is_err());
        let encoded = encode_wire_message(&msg);
        assert_eq!(encoded.is_ok(), valid);
        if valid {
            assert_eq!(encoded.unwrap(), raw);
            assert_eq!(decode_wire_message(&raw).unwrap().0, msg);
            assert!(!format!("{msg:?}").contains("private"));
        }
    };
    for (id, valid) in [
        ("private!".to_owned(), true),
        ("~".repeat(128), true),
        ("".into(), false),
        ("a b".into(), false),
        ("\u{e9}".into(), false),
        ("x".repeat(129), false),
    ] {
        check(
            WireMessage::RevealReceivedFile {
                transfer_id: id.clone(),
            },
            valid,
        );
        check(
            WireMessage::RevealReceivedFileResult {
                transfer_id: id,
                ok: true,
                reason: None,
            },
            valid,
        );
    }
    for (reason, valid) in [
        ("private reason".into(), true),
        (" ~".repeat(32), true),
        ("".into(), false),
        ("x".repeat(65), false),
        ("\x7f".into(), false),
        ("\n".into(), false),
        ("\u{e9}".into(), false),
    ] {
        check(
            WireMessage::RevealReceivedFileResult {
                transfer_id: "a".into(),
                ok: false,
                reason: Some(reason),
            },
            valid,
        );
    }
}

#[test]
fn reveal_reasons_never_forward_paths_or_arbitrary_text() {
    use transfer_reason::*;
    for code in [
        DESKTOP,
        USER,
        BUSY,
        DESTINATION,
        UNKNOWN,
        RATE_LIMITED,
        OPEN_FAILED,
    ] {
        assert_eq!(reveal_from_wire(Some(code)), code);
        assert_eq!(reveal_from_local(code), code);
    }
    assert_eq!(reveal_from_wire(None), OPEN_FAILED);
    for text in [r"C:\Users\private", "arbitrary OS error", WRITE] {
        assert_eq!(reveal_from_wire(Some(text)), OPEN_FAILED);
        assert_eq!(reveal_from_local(text), OPEN_FAILED);
    }
}

#[test]
fn hand_off_is_bounded_post_auth_redacted_and_needs_both_parents() {
    let base = [EXT_DESKTOP_STATE.into(), EXT_FILE_TRANSFER.into()];
    for offered in [&base[..0], &base[..1], &base[1..], &base[..]] {
        let mut extra = vec![EXT_REMOTE_FILE_HANDOFF.into()];
        restrict_file_extensions(offered, &mut extra);
        assert_eq!(extra.len(), usize::from(offered.len() == 2));
    }
    let drop = |norm_x, norm_y| FileHandOff::Drop {
        monitor_id: 2,
        norm_x,
        norm_y,
    };
    for (id, action, valid) in [
        ("private", FileHandOff::CopyPath, true),
        ("private", drop(0, 10_000), true),
        ("private", drop(10_001, 0), false),
        ("private", drop(0, u16::MAX), false),
        ("", FileHandOff::CopyPath, false),
        ("a b", drop(1, 1), false),
    ] {
        let msg = WireMessage::HandOffReceivedFile {
            transfer_id: id.into(),
            action,
        };
        let raw = control(&serde_json::to_string(&msg).unwrap());
        assert_eq!(decode_wire_message(&raw).is_ok(), valid);
        assert_eq!(encode_wire_message(&msg).is_ok(), valid);
        assert!(decode_pre_auth_wire_message(&raw).is_err());
        assert!(!format!("{msg:?}").contains("private"));
    }
    for (reason, valid) in [("x".repeat(64), true), ("x".repeat(65), false)] {
        let msg = WireMessage::HandOffReceivedFileResult {
            transfer_id: "private".into(),
            ok: false,
            reason: Some(reason),
        };
        assert_eq!(encode_wire_message(&msg).is_ok(), valid);
        assert!(!format!("{msg:?}").contains("private"));
    }
    use transfer_reason::*;
    for code in [DESKTOP, BUSY, FILE_MISSING, COPY_FAILED, NOT_DROPPED] {
        assert_eq!(hand_off_from_wire(Some(code)), code);
    }
    for other in [None, Some(r"C:\Users\private")] {
        assert_eq!(hand_off_from_wire(other), DROP_FAILED);
    }
}

fn control(json: &str) -> Vec<u8> {
    let mut wire = vec![0; FRAME_HEADER_LEN];
    wire.extend_from_slice(json.as_bytes());
    codec::header(&mut wire, FrameKind::Control);
    wire
}

#[test]
fn v11_and_v12_auth_frames_keep_their_bytes_and_default_new_fields() {
    assert_eq!(PROTOCOL_VERSION, 1);
    for ack in [
        r#"{"type":"helloAck","protocolVersion":1,"hostName":"host","hostFingerprintSha256":"fp","authModes":["unattendedPin"],"monitors":[],"activeDesktop":"default"}"#,
        r#"{"type":"helloAck","protocolVersion":1,"hostName":"host","hostFingerprintSha256":"fp","authModes":["rememberedDevice"],"monitors":[],"activeDesktop":"default","extensions":["desktopState"],"extraExtensions":["rememberDevice","videoHevc"]}"#,
    ] {
        let wire = control(ack);
        let (msg, n) = decode_pre_auth_wire_message(&wire).unwrap();
        assert_eq!(n, wire.len());
        assert!(matches!(
            msg,
            WireMessage::HelloAck {
                totp_required_with_pin: false,
                one_time_code_active: false,
                ..
            }
        ));
        assert_eq!(encode_wire_message(&msg).unwrap(), wire);
    }
    let wire = control(
        r#"{"type":"authRequest","mode":"unattendedPin","pinOrToken":"test","requesterLabel":"viewer"}"#,
    );
    let (msg, _) = decode_pre_auth_wire_message(&wire).unwrap();
    assert!(matches!(
        msg,
        WireMessage::AuthRequest { otp_code: None, .. }
    ));
    assert_eq!(encode_wire_message(&msg).unwrap(), wire);
}

#[test]
fn v13_capabilities_use_extra_slots_and_otp_advertisement_requires_negotiation() {
    use serde_json::json;
    assert_eq!(EXT_GHOST_POINTER, "ghostPointer");
    assert_eq!(EXT_AUTH_TOTP_OTC, "authTotpOtc");
    assert_eq!(ALL_EXTRA_EXTENSIONS.len(), 16);
    for ext in [EXT_GHOST_POINTER, EXT_AUTH_TOTP_OTC] {
        assert!(is_extra_extension(ext));
        let hello = json!({"type":"hello","protocolVersion":1,"clientName":"viewer",
            "peerId":"n1","capabilities":[],"extensions":[ext]});
        assert!(decode_pre_auth_wire_message(&control(&hello.to_string())).is_err());
        assert!(encode_wire_message(&serde_json::from_value(hello).unwrap()).is_err());
        assert!(!is_resume_extensions_compatible(
            &[],
            &[ext.to_owned()],
            &[],
            &[]
        ));
    }
    for (mode, pin, active) in [
        ("totpOnly", false, false),
        ("oneTimeCode", false, false),
        ("unattendedPin", true, false),
        ("hostApprovalPopup", false, true),
        ("unattendedPin", true, true),
    ] {
        let mut ack = json!({"type":"helloAck","protocolVersion":1,"hostName":"host",
            "hostFingerprintSha256":"fp","authModes":[mode],"monitors":[],
            "activeDesktop":"default","totpRequiredWithPin":pin,"oneTimeCodeActive":active,
            "extraExtensions":[EXT_GHOST_POINTER]});
        assert!(decode_pre_auth_wire_message(&control(&ack.to_string())).is_err());
        ack["extraExtensions"] = json!(ALL_EXTRA_EXTENSIONS);
        let (msg, _) = decode_pre_auth_wire_message(&control(&ack.to_string())).unwrap();
        let bytes = encode_wire_message(&msg).unwrap();
        assert_eq!(decode_pre_auth_wire_message(&bytes).unwrap().0, msg);
    }
}

#[test]
fn otp_is_optional_exactly_six_ascii_digits_and_redacted() {
    for (code, valid) in [
        ("000007", true),
        ("123456", true),
        ("", false),
        ("12345", false),
        ("1234567", false),
        ("12-456", false),
        ("12345 ", false),
        ("１２", false), // Six bytes, but not ASCII digits.
        ("１２３４５６", false),
    ] {
        let request = WireMessage::AuthRequest {
            mode: AuthMode::UnattendedPin,
            pin_or_token: Some("private-pin".into()),
            otp_code: Some(code.into()),
            requester_label: "viewer".into(),
        };
        let raw = control(&serde_json::to_string(&request).unwrap());
        assert_eq!(encode_wire_message(&request).is_ok(), valid);
        assert_eq!(decode_wire_message(&raw).is_ok(), valid);
        assert_eq!(decode_pre_auth_wire_message(&raw).is_ok(), valid);
        if valid {
            assert_eq!(serde_json::to_value(&request).unwrap()["otpCode"], code);
            let debug = format!("{request:#?}");
            assert!(!debug.contains("private-pin") && !debug.contains(code));
            assert_eq!(debug.matches("[REDACTED]").count(), 2);
        }
    }
    for (mode, token, otp) in [
        (AuthMode::TotpOnly, None, Some("000007".into())),
        (AuthMode::OneTimeCode, Some("A2BC-DE3F".into()), None),
    ] {
        let request = WireMessage::AuthRequest {
            mode,
            pin_or_token: token,
            otp_code: otp,
            requester_label: String::new(),
        };
        let wire = encode_wire_message(&request).unwrap();
        assert_eq!(decode_pre_auth_wire_message(&wire).unwrap().0, request);
        let debug = format!("{request:?}");
        assert!(!debug.contains("A2BC-DE3F") && !debug.contains("000007"));
    }
}

#[test]
fn pointer_ping_is_post_auth_control_with_bounded_coordinates() {
    for (x, y, valid) in [
        (0, 10_000, true),
        (10_000, 0, true),
        (10_000, 10_000, true),
        (10_001, 0, false),
        (0, 10_001, false),
        (u16::MAX, u16::MAX, false),
    ] {
        let msg = WireMessage::PointerPing {
            monitor_id: 9,
            norm_x: x,
            norm_y: y,
        };
        let json = serde_json::json!({"type":"pointerPing","monitorId":9,"normX":x,"normY":y});
        let mut raw = control(&json.to_string());
        assert_eq!(decode_wire_message(&raw).is_ok(), valid);
        assert!(decode_pre_auth_wire_message(&raw).is_err());
        raw[6] = FrameKind::Input as u8;
        assert!(decode_wire_message(&raw).is_err());
        let encoded = encode_wire_message(&msg);
        assert_eq!(encoded.is_ok(), valid);
        if let Ok(bytes) = encoded {
            assert_eq!(bytes[6], FrameKind::Control as u8);
            assert_eq!(decode_wire_message(&bytes).unwrap().0, msg);
        }
    }
}

#[test]
fn handshake_omits_empty_extensions_and_enforces_limits_in_both_directions() {
    for json in [
        r#"{"type":"hello","protocolVersion":1,"clientName":"old","peerId":"n1","capabilities":["multiMonitor"]}"#,
        r#"{"type":"helloAck","protocolVersion":1,"hostName":"old","hostFingerprintSha256":"fp","authModes":[],"monitors":[],"activeDesktop":"default"}"#,
    ] {
        let bytes = control(json);
        let (msg, n) = decode_pre_auth_wire_message(&bytes).unwrap();
        assert_eq!(n, bytes.len());
        assert_eq!(encode_wire_message(&msg).unwrap(), bytes);
        let mut sample: serde_json::Value = serde_json::from_str(json).unwrap();
        for (values, valid) in [
            (
                vec![
                    EXT_FILE_TRANSFER,
                    EXT_MULTI_MONITOR_STREAM,
                    EXT_QUICK_ACTION_CHORD,
                    EXT_CLIPBOARD_IMAGE,
                    EXT_CLIPBOARD_SYNC,
                    EXT_SESSION_RESUME,
                    "future",
                ],
                true,
            ),
            (
                vec![
                    "a",
                    "b",
                    "c",
                    "d",
                    "e",
                    "f",
                    "g",
                    "01234567890123456789012345678901",
                ],
                true,
            ),
            (vec!["a", "b", "c", "d", "e", "f", "g", "h", "i"], false),
            (vec!["a", "b", "c", "d", "e", "f", "g", "a"], false),
            (vec![""], false),
            (vec!["a", "a"], false),
            (vec!["\n"], false),
            (vec!["한글"], false),
            (vec!["012345678901234567890123456789012"], false),
        ] {
            sample["extensions"] = serde_json::json!(values);
            // Construct the inbound frame independently of the outbound validator.
            let wire = control(&sample.to_string());
            let message: WireMessage = serde_json::from_value(sample.clone()).unwrap();
            let encoded = encode_wire_message(&message);
            assert_eq!(encoded.is_ok(), valid);
            assert_eq!(decode_wire_message(&wire).is_ok(), valid);
            assert_eq!(decode_pre_auth_wire_message(&wire).is_ok(), valid);
            if let Ok(bytes) = encoded {
                assert_eq!(decode_pre_auth_wire_message(&bytes).unwrap().0, message);
            }
        }
        sample["extensions"] = serde_json::json!(["a", "b", "c", "d", "e", "f", "g", "h"]);
        let mut full = (1..16).map(|n| n.to_string()).collect::<Vec<_>>();
        full.push(EXT_FILE_PULL.into());
        full[0] = EXT_REMOTE_FILE_REVEAL.into();
        for (extra, valid) in [
            (full.clone(), true),
            (vec![EXT_REMOTE_FILE_REVEAL.into(); 2], false),
            ([full, vec!["17".into()]].concat(), false),
            (vec!["a".into()], false),
            (vec!["x".into(), "x".into()], false),
            (vec!["".into()], false),
            (vec!["a b".into()], false),
            (vec!["한".into()], false),
            (vec![".".repeat(33)], false),
        ] {
            sample["extraExtensions"] = serde_json::json!(extra);
            let wire = control(&sample.to_string());
            let message = serde_json::from_value(sample.clone()).unwrap();
            assert_eq!(encode_wire_message(&message).is_ok(), valid);
            assert_eq!(decode_pre_auth_wire_message(&wire).is_ok(), valid);
        }
    }
}

#[test]
fn host_file_picker_is_control_only_and_does_not_accept_paths() {
    let id = "0a".repeat(16);
    let secret = "c3".repeat(32);
    for (transfer_id, token, valid) in [
        (id.clone(), secret.clone(), true),
        ("C:\\users\\file.txt".into(), secret.clone(), false),
        (id.clone(), "bad".into(), false),
        (id.clone(), "z".repeat(64), false),
        ("f".repeat(33), secret.clone(), false),
    ] {
        let message = WireMessage::HostFilePick { transfer_id, token };
        let bytes = control(&serde_json::to_string(&message).unwrap());
        assert_eq!(encode_wire_message(&message).is_ok(), valid);
        assert_eq!(decode_wire_message(&bytes).is_ok(), valid);
        assert!(decode_pre_auth_wire_message(&bytes).is_err());
        let debug = format!("{message:?}");
        assert!(!debug.contains(&secret) && !debug.contains(&id));
    }
}

#[test]
fn legacy_file_pull_validates_both_directions_and_redacts_names() {
    let check = |msg: WireMessage, kind, valid| {
        let mut bytes = control(&serde_json::to_string(&msg).unwrap());
        codec::header(&mut bytes, kind);
        assert_eq!(encode_wire_message(&msg).is_ok(), valid);
        assert_eq!(decode_wire_message(&bytes).is_ok(), valid);
        assert!(decode_pre_auth_wire_message(&bytes).is_err());
        if valid {
            assert_eq!(encode_wire_message(&msg).unwrap(), bytes);
            assert_eq!(decode_wire_message(&bytes).unwrap().0, msg);
        }
    };
    let entry = ClipboardFileEntry {
        item_id: 1,
        file_name: "비공개.txt".into(),
        size_bytes: 99,
        blocked: Some(ClipboardFileBlock::TooLarge),
    };
    assert_eq!(serde_json::to_value(&entry).unwrap()["blocked"], "tooLarge");
    assert!(!format!("{entry:?}").contains(&entry.file_name));
    let batch = |id: &str, files| WireMessage::ClipboardFiles {
        batch_id: id.into(),
        files,
    };
    let msg = batch("b", vec![entry.clone()]);
    assert!(!format!("{msg:?}").contains(&entry.file_name));
    check(msg, FrameKind::Clipboard, true);
    check(batch("b", vec![]), FrameKind::Clipboard, true);
    check(batch("", vec![]), FrameKind::Clipboard, false);
    check(
        batch("b", vec![entry.clone(); 2]),
        FrameKind::Clipboard,
        false,
    );
    for n in [32, 33] {
        let files = (0..n)
            .map(|item_id| ClipboardFileEntry {
                item_id,
                blocked: None,
                ..entry.clone()
            })
            .collect();
        check(batch("b", files), FrameKind::Clipboard, n == 32);
    }
    for name in [
        "",
        "a/b",
        "a\\b",
        "a\n",
        &"한".repeat(256),
        &"한".repeat(255),
    ] {
        check(
            batch(
                "b",
                vec![ClipboardFileEntry {
                    file_name: name.into(),
                    ..entry.clone()
                }],
            ),
            FrameKind::Clipboard,
            name.chars().count() == 255,
        );
    }
    for (transfer, batch, valid) in [("t", "b", true), ("", "b", false), ("t", "/", false)] {
        check(
            WireMessage::FilePullRequest {
                transfer_id: transfer.into(),
                batch_id: batch.into(),
                item_id: 1,
            },
            FrameKind::Control,
            valid,
        );
    }
}

#[test]
fn resume_preserves_legacy_auth_and_redacts_both_secrets() {
    let old = control(
        r#"{"type":"authResponse","status":"accepted","sessionId":"private-session","retryAfterSecs":null,"reason":null}"#,
    );
    let (mut response, _) = decode_pre_auth_wire_message(&old).unwrap();
    assert_eq!(encode_wire_message(&response).unwrap(), old);
    let WireMessage::AuthResponse { resume_token, .. } = &mut response else {
        panic!()
    };
    assert!(resume_token.is_none());
    *resume_token = Some("private-ticket".into());
    let encoded = encode_wire_message(&response).unwrap();
    assert_eq!(decode_pre_auth_wire_message(&encoded).unwrap().0, response);
    let debug = format!("{response:?}");
    assert_eq!(debug.matches("[REDACTED]").count(), 2);
    assert!(!debug.contains("private-"));
    let mut json = serde_json::to_value(&response).unwrap();
    assert_eq!(json["resumeToken"], "private-ticket");
    for (status, ticket) in [
        ("rejected", "ticket"),
        ("accepted", ""),
        ("accepted", &"x".repeat(1025)),
    ] {
        json["status"] = status.into();
        json["resumeToken"] = ticket.into();
        assert!(decode_pre_auth_wire_message(&control(&json.to_string())).is_err());
    }
}

#[test]
fn resume_mode_requires_an_advertised_extension_and_clipboard_is_post_auth() {
    let request = WireMessage::AuthRequest {
        mode: AuthMode::SessionResume,
        pin_or_token: Some("private-ticket".into()),
        otp_code: None,
        requester_label: "viewer".into(),
    };
    assert_eq!(
        serde_json::to_value(&request).unwrap()["mode"],
        "sessionResume"
    );
    assert!(!format!("{request:?}").contains("private-ticket"));
    let wire = encode_wire_message(&request).unwrap();
    assert_eq!(decode_pre_auth_wire_message(&wire).unwrap().0, request);
    for advertised in [false, true] {
        let ack = WireMessage::HelloAck {
            protocol_version: PROTOCOL_VERSION,
            host_name: "host".into(),
            host_fingerprint_sha256: "fp".into(),
            auth_modes: vec![AuthMode::SessionResume],
            totp_required_with_pin: false,
            one_time_code_active: false,
            monitors: vec![],
            active_desktop: DesktopKind::Default,
            extra_extensions: Vec::new(),
            extensions: if advertised {
                vec![EXT_SESSION_RESUME.into()]
            } else {
                vec![]
            },
        };
        let raw = control(&serde_json::to_string(&ack).unwrap());
        assert_eq!(decode_pre_auth_wire_message(&raw).is_ok(), advertised);
    }
    let msg = WireMessage::SessionControl(ControlCommand::RequestClipboard);
    let wire = encode_wire_message(&msg).unwrap();
    assert_eq!(
        serde_json::to_value(&msg).unwrap()["kind"],
        "requestClipboard"
    );
    assert_eq!(decode_wire_message(&wire).unwrap().0, msg);
    assert!(decode_pre_auth_wire_message(&wire).is_err());
}

fn chord(keys: &[(u16, bool)]) -> Vec<KeyChordStep> {
    let downs = keys.iter().map(|&(scancode, extended)| KeyChordStep {
        scancode,
        extended,
        pressed: true,
        virtual_key: None,
    });
    downs
        .clone()
        .chain(downs.rev().map(|s| KeyChordStep {
            pressed: false,
            ..s
        }))
        .collect()
}

#[test]
fn edge_snap_preserves_legacy_mouse_frames_and_encodes_only_requests() {
    assert_eq!(EXT_SUPPRESS_EDGE_SNAP, "suppressEdgeSnap");
    for (requested, json) in [
        (
            false,
            r#"{"type":"input","kind":"mouseButton","button":"left","pressed":true}"#,
        ),
        (
            true,
            r#"{"type":"input","kind":"mouseButton","button":"left","pressed":true,"suppressEdgeSnap":true}"#,
        ),
    ] {
        let mut wire = control(json);
        wire[6] = FrameKind::Input as u8;
        let msg = WireMessage::Input(InputEvent::MouseButton {
            button: MouseButtonKind::Left,
            pressed: true,
            suppress_edge_snap: requested,
        });
        assert_eq!(decode_wire_message(&wire).unwrap().0, msg);
        assert_eq!(encode_wire_message(&msg).unwrap(), wire);
    }
}

#[test]
fn edge_snap_requires_a_request_and_a_negotiated_left_press() {
    use MouseButtonKind::*;
    for (button, pressed, requested, negotiated, allowed) in [
        (Left, true, true, true, true),
        (Left, true, false, true, false),
        (Left, true, true, false, false),
        (Left, false, true, true, false),
        (Right, true, true, true, false),
        (Middle, true, true, true, false),
        (X1, true, true, true, false),
        (X2, true, true, true, false),
    ] {
        let event = |suppress_edge_snap| InputEvent::MouseButton {
            button,
            pressed,
            suppress_edge_snap,
        };
        let mut input = event(requested);
        input.restrict_edge_snap(negotiated);
        assert_eq!(input, event(allowed));
    }
}

#[test]
fn chord_limits_and_secure_attention() {
    let valid = chord(&[(0x5b, true), (0x20, false)]);
    assert!(!is_forbidden_key_chord(&valid));
    let msg = WireMessage::Input(InputEvent::KeyChord {
        steps: valid.clone(),
    });
    let wire = encode_wire_message(&msg).unwrap();
    assert_eq!(decode_wire_message(&wire).unwrap().0, msg);
    assert_eq!(wire[6], FrameKind::Input as u8);
    assert!(!format!("{msg:?}").contains("scancode"));
    assert!(is_forbidden_key_chord(&[]));
    assert!(is_forbidden_key_chord(&[valid[0]; 17]));
    let mut wrong = valid.clone();
    wrong.swap(2, 3);
    assert!(is_forbidden_key_chord(&wrong));
    let max = chord(&[
        (0x1d, false),
        (0x1d, true),
        (0x38, false),
        (0x38, true),
        (0x2a, false),
        (0x36, false),
        (0x5b, true),
        (0x20, false),
    ]);
    assert_eq!(max.len(), MAX_KEY_CHORD_STEPS);
    assert!(!is_forbidden_key_chord(&max));
    for extended in [false, true] {
        let cad = chord(&[(0x38, extended), (0x1d, extended), (0x53, extended)]);
        assert!(is_forbidden_key_chord(&cad));
        let mut vk = chord(&[(0x1d, true), (0x38, false), (0x20, false)]);
        for s in &mut vk[2..4] {
            s.virtual_key = Some(0x2e);
        }
        assert!(is_forbidden_key_chord(&vk));
    }
    let too_many = serde_json::json!({"kind":"keyChord","steps":vec![valid[0];17]});
    assert!(serde_json::from_value::<InputEvent>(too_many).is_err());
}

#[test]
fn safe_filename_is_a_single_unchanged_component() {
    for bad in [
        "",
        " ",
        ".",
        "..",
        "a..b",
        "../file",
        r"p\q",
        "a/b",
        "c:readme",
        "x:stream",
        "\0file",
        "a\nb",
        "a\u{7f}b",
        "a?b",
        "a<b",
        "a>b",
        "a*b",
        r#"a"b"#,
        "a|b",
        "name.",
        "file ",
        "con",
        "CON.txt",
        "Aux",
        "NUL.jpg",
        "PRn.TXT",
        "con .log",
        "COM1.exe",
        "Lpt9",
        "COM¹.zip",
        "LPT².t",
        "CONIN$",
        "CONOUT$.log",
        "doc\u{202e}exe.txt",
        &"a".repeat(201),
    ] {
        assert!(sanitize_transfer_filename(bad).is_err(), "{bad:?}");
    }
    for i in 1..=9 {
        for prefix in ["cOm", "LpT"] {
            assert!(sanitize_transfer_filename(&format!("{prefix}{i}.file.txt")).is_err());
        }
    }
    for good in [
        "자료 (1).zip",
        "COM10.txt",
        "auxiliary",
        ".config",
        "a.b.c",
        &"가".repeat(200),
    ] {
        assert_eq!(sanitize_transfer_filename(good).unwrap(), good);
    }
}

#[test]
fn file_chunk_header_limits_and_consumption() {
    let offset = MAX_FILE_TRANSFER_BYTES - MAX_FILE_CHUNK_BYTES as u64;
    let data = vec![0xab; MAX_FILE_CHUNK_BYTES];
    let mut bytes = encode_file_chunk(offset, &data).unwrap();
    let n = bytes.len();
    assert_eq!(&bytes[..8], b"TNDK\x00\x01\x07\x00");
    assert_eq!(&bytes[12..20], &offset.to_be_bytes());
    assert_eq!(&bytes[20..], data);
    assert!(decode_file_chunk(&bytes[..n - 1]).is_err());
    assert!(decode_wire_message(&bytes).is_err());
    assert!(decode_pre_auth_wire_message(&bytes).is_err());
    bytes.extend_from_within(..);
    assert_eq!(decode_file_chunk(&bytes).unwrap(), (offset, data, n));
    bytes[7] = FRAME_FLAG_CHUNKED;
    assert!(decode_file_chunk(&bytes).is_err());
    bytes[7] = 0;
    bytes[12..20].copy_from_slice(&u64::MAX.to_be_bytes());
    assert!(decode_file_chunk(&bytes).is_err());
    bytes[8..12].copy_from_slice(&((MAX_FILE_CHUNK_BYTES + 9) as u32).to_be_bytes());
    assert!(matches!(
        decode_file_chunk(&bytes[..12]),
        Err(ProtocolError::PayloadTooLarge { .. })
    ));
    assert!(encode_file_chunk(0, &[]).is_err());
    assert!(encode_file_chunk(0, &vec![0; MAX_FILE_CHUNK_BYTES + 1]).is_err());
    assert!(encode_file_chunk(MAX_FILE_TRANSFER_BYTES, &[0]).is_err());
    assert!(encode_file_chunk(u64::MAX, &[0]).is_err());
    assert!(decode_file_chunk(&control("{}")).is_err());
}

#[test]
fn decode_file_chunk_ref_borrows_wire_slice_without_copying() {
    let payload = [0x42u8; 64];
    let mut wire = encode_file_chunk(128, &payload).unwrap();
    let frame_len = wire.len();
    wire.extend_from_slice(&[0xff; 8]);
    let (offset, slice, consumed) = decode_file_chunk_ref(&wire).unwrap();
    assert_eq!((offset, slice, consumed), (128, &payload[..], frame_len));
    assert_eq!(slice.as_ptr(), wire[FRAME_HEADER_LEN + 8..].as_ptr());
    assert!(decode_file_chunk_ref(&wire[..FRAME_HEADER_LEN + 7]).is_err());
}

#[test]
fn extension_control_roundtrips_and_redaction() {
    let transfer_id = "xfer".to_string();
    let token = "secret-token".to_string();
    let session_id = "secret-session".to_string();
    let messages = [
        WireMessage::FileOffer {
            transfer_id: transfer_id.clone(),
            file_name: "notes.txt".into(),
            size_bytes: 123,
            sha256_hex: "ab".repeat(32),
            token: token.clone(),
            copy_path_to_clipboard: false,
        },
        WireMessage::FileStreamAttach {
            transfer_id: transfer_id.clone(),
            session_id: session_id.clone(),
            token: token.clone(),
        },
        WireMessage::FileOffer {
            transfer_id: transfer_id.clone(),
            file_name: "clip.mp4".into(),
            size_bytes: 456,
            sha256_hex: "cd".repeat(32),
            token: token.clone(),
            copy_path_to_clipboard: true,
        },
        WireMessage::FileAccept {
            transfer_id: transfer_id.clone(),
            accepted: true,
            reason: None,
            saved_name: Some("notes.txt".into()),
            diag: None,
        },
        WireMessage::FileAccept {
            transfer_id: transfer_id.clone(),
            accepted: false,
            reason: Some(transfer_reason::USER.into()),
            saved_name: None,
            diag: Some("admin_membership:5".into()),
        },
        WireMessage::FileComplete {
            transfer_id: transfer_id.clone(),
            ok: true,
            saved_path_label: None,
            reason: None,
            diag: None,
            path_copied: false,
        },
        WireMessage::FileComplete {
            transfer_id: transfer_id.clone(),
            ok: true,
            saved_path_label: Some("clip.mp4".into()),
            reason: None,
            diag: None,
            path_copied: true,
        },
        WireMessage::FileComplete {
            transfer_id: transfer_id.clone(),
            ok: false,
            saved_path_label: None,
            reason: Some(transfer_reason::WRITE.into()),
            diag: Some("write_part:112".into()),
            path_copied: false,
        },
        WireMessage::FileCancel {
            transfer_id,
            reason: "cancelled".into(),
        },
        WireMessage::SessionControl(ControlCommand::SetActiveMonitors {
            monitor_ids: vec![2, 4],
        }),
        WireMessage::ActiveMonitors {
            monitor_ids: vec![2, 4],
            cause: MonitorChangeCause::Applied,
            code: None,
        },
        WireMessage::ActiveMonitors {
            monitor_ids: vec![2],
            cause: MonitorChangeCause::Rejected,
            code: Some(ErrorCode::CaptureUnavailable),
        },
        WireMessage::ActiveMonitors {
            monitor_ids: vec![2],
            cause: MonitorChangeCause::Removed,
            code: None,
        },
    ];
    for (i, msg) in messages.iter().enumerate() {
        let bytes = encode_wire_message(msg).unwrap();
        assert_eq!(bytes[6], FrameKind::Control as u8);
        assert_eq!(&decode_wire_message(&bytes).unwrap().0, msg);
        assert_eq!(decode_pre_auth_wire_message(&bytes).is_ok(), i == 1);
        let debug = format!("{msg:?}");
        assert!(!debug.contains(&token) && !debug.contains(&session_id));
        if i < 2 {
            assert_eq!(debug.matches("[REDACTED]").count(), i + 1);
        }
    }
    for ids in [vec![], vec![2, 2], vec![1, 2, 3, 4, 5]] {
        let request = WireMessage::SessionControl(ControlCommand::SetActiveMonitors {
            monitor_ids: ids.clone(),
        });
        assert!(encode_wire_message(&request).is_err());
        // A peer can submit a bad list. Let the host send a rejection and
        // preserve its old subscription, but never accept such a state reply.
        let raw = control(&serde_json::to_string(&request).unwrap());
        assert_eq!(decode_wire_message(&raw).unwrap().0, request);
        let reply = WireMessage::ActiveMonitors {
            monitor_ids: ids,
            cause: MonitorChangeCause::Applied,
            code: None,
        };
        assert!(decode_wire_message(&control(&serde_json::to_string(&reply).unwrap())).is_err());
    }
    assert!(decode_pre_auth_wire_message(&control(
        r#"{"type":"fileStreamAttach","sessionId":"s","transferId":"id","token":""}"#
    ))
    .is_err());
}

fn video(monitor_id: u32) -> EncodedFrame {
    EncodedFrame {
        sequence: 1,
        monitor_id,
        width: 8,
        height: 8,
        timestamp_ms: 0,
        codec: VideoCodec::DirtyRectBgraRaw,
        is_keyframe: true,
        rects: vec![DirtyRect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
            data_offset: 0,
            data_len: 256,
        }],
        payload: vec![monitor_id as u8; 256],
    }
}

#[test]
fn stale_sequence_discards_partial_frame_and_allows_clean_restart() {
    for stale in [0, 1] {
        let mut multi = MultiMonitorChunkAssembler::default();
        let mut frame = video(7);
        let first = encode_encoded_frame(&frame).unwrap();
        assert_eq!(multi.push_wire_frame(&first).unwrap(), Some(frame.clone()));
        frame.sequence = 2;
        let parts = split_encoded_frame_chunks_tagged(&frame, 200).unwrap();
        assert!(multi.push_wire_frame(&parts[0]).unwrap().is_none());
        let mut replay = first.clone();
        replay[FRAME_HEADER_LEN..FRAME_HEADER_LEN + 8].copy_from_slice(&u64::to_be_bytes(stale));
        assert!(multi.push_wire_frame(&replay).is_err());
        assert!(multi.push_wire_frame(&parts[0]).unwrap().is_none());
        assert_eq!(multi.push_wire_frame(&parts[1]).unwrap(), Some(frame));
    }
}

#[test]
fn incremental_video_growth_accepts_large_tables_and_payloads() {
    // 241 × 17 tiles fill the canvas with exactly 4097 rectangles.
    const COLS: u32 = 241;
    const ROWS: u32 = 17;
    let mut frame = video(7);
    let tile = frame.rects[0];
    frame.width = COLS * tile.width;
    frame.height = ROWS * tile.height;
    frame.rects = (0..COLS * ROWS)
        .map(|i| DirtyRect {
            x: (i % COLS) * tile.width,
            y: (i / COLS) * tile.height,
            data_offset: i * tile.data_len,
            ..tile
        })
        .collect();
    frame
        .payload
        .resize(frame.rects.len() * tile.data_len as usize, 42);
    assert_eq!(frame.rects.len(), 4097);
    assert!(frame.payload.len() > 1024 * 1024);

    let mut multi = MultiMonitorChunkAssembler::default();
    let mut decoded = None;
    for chunk in split_encoded_frame_chunks_tagged(&frame, 4096).unwrap() {
        decoded = multi.push_wire_frame(&chunk).unwrap();
    }
    assert_eq!(decoded, Some(frame));
}

#[test]
fn tagged_chunks_interleave_equal_sequences_and_preserve_legacy() {
    let a = video(7);
    let b = video(9);
    let one = split_encoded_frame_chunks_tagged(&a, 40).unwrap();
    let two = split_encoded_frame_chunks_tagged(&b, 40).unwrap();
    let mut multi = MultiMonitorChunkAssembler::default();
    let mut old = FrameChunkAssembler::new(MAX_ASSEMBLED_BYTES);
    assert!(old.push_wire_frame(&one[0]).is_err());
    assert!(multi
        .push_wire_frame(&split_encoded_frame_chunks(&a, 40).unwrap()[0])
        .is_err());
    for (i, (x, y)) in one.iter().zip(&two).enumerate() {
        let last = i + 1 == one.len();
        assert_eq!(x[7], if last { 7 } else { 5 });
        assert_eq!(&x[12..20], &1u64.to_be_bytes());
        assert_eq!(&x[20..24], &((i * 8) as u32).to_be_bytes());
        assert_eq!(&x[24..28], &314u32.to_be_bytes());
        assert_eq!(&x[28..32], &7u32.to_be_bytes());
        assert_eq!(
            multi.push_wire_frame(y).unwrap().as_ref(),
            last.then_some(&b)
        );
        assert_eq!(
            multi.push_wire_frame(x).unwrap().as_ref(),
            last.then_some(&a)
        );
    }
    assert!(multi.push_wire_frame(&one[0]).is_err());
    let plain = encode_encoded_frame(&video(12)).unwrap();
    assert_eq!(multi.push_wire_frame(&plain).unwrap(), Some(video(12)));
}

#[test]
fn tagged_reservations_end_on_completion_and_removal_is_scoped() {
    let (a, b) = (video(11), video(12));
    let mut multi = MultiMonitorChunkAssembler::new(2 * 314);
    let one = split_encoded_frame_chunks_tagged(&a, 200).unwrap();
    let two = split_encoded_frame_chunks_tagged(&b, 200).unwrap();
    multi.push_wire_frame(&one[0]).unwrap();
    multi.push_wire_frame(&two[0]).unwrap();
    multi.remove_monitor(11);
    assert!(multi.push_wire_frame(&one[1]).is_err());
    assert_eq!(multi.push_wire_frame(&two[1]).unwrap(), Some(b));
    let mut next = video(13);
    next.payload.resize(400, 1);
    let wire = split_encoded_frame_chunks_tagged(&next, usize::MAX).unwrap();
    assert_eq!(wire[0][7], 0);
    assert_eq!(multi.push_wire_frame(&wire[0]).unwrap(), Some(next));
}

#[test]
fn global_reservation_and_subscription_limits() {
    let mut multi = MultiMonitorChunkAssembler::new(usize::MAX);
    // Only one byte of the video header arrives, so no large allocation is needed.
    let first = |id, total: u32| {
        let mut wire = split_encoded_frame_chunks_tagged(&video(id), 33)
            .unwrap()
            .remove(0);
        wire[24..28].copy_from_slice(&total.to_be_bytes());
        wire
    };
    let half = MAX_ASSEMBLED_BYTES as u32 / 2;
    for id in 1..=2 {
        assert!(multi.push_wire_frame(&first(id, half)).unwrap().is_none());
    }
    assert!(matches!(
        multi.push_wire_frame(&first(3, 34)),
        Err(ProtocolError::PayloadTooLarge { .. })
    ));
    assert!(multi
        .push_wire_frame(&encode_encoded_frame(&video(3)).unwrap())
        .is_err());
    multi.remove_monitor(1);
    assert!(multi.push_wire_frame(&first(3, half)).unwrap().is_none());
    multi.clear();
    assert!(multi.push_wire_frame(&first(1, half * 2 + 1)).is_err());
    for id in 1..=4 {
        multi.push_wire_frame(&first(id, 100)).unwrap();
    }
    assert!(multi.push_wire_frame(&first(5, 100)).is_err());
    multi.remove_monitor(2);
    assert!(multi.push_wire_frame(&first(5, 100)).unwrap().is_none());
}

#[test]
fn tagged_chunks_reject_bad_offsets_flags_and_monitor_mismatch() {
    let parts = split_encoded_frame_chunks_tagged(&video(1), 200).unwrap();
    let mut multi = MultiMonitorChunkAssembler::default();
    assert!(multi.push_wire_frame(&parts[1]).is_err());
    for flag in [1, 2, 3, 4, 6, 8, 0x85] {
        let mut bad = parts[0].clone();
        bad[7] = flag;
        assert!(multi.push_wire_frame(&bad).is_err());
    }
    let mut bad = parts[0].clone();
    bad[40..44].copy_from_slice(&2u32.to_be_bytes());
    multi.push_wire_frame(&bad).unwrap();
    assert!(multi.push_wire_frame(&parts[1]).is_err());
    multi.push_wire_frame(&parts[0]).unwrap();
    assert!(multi.push_wire_frame(&parts[0]).is_err());
    assert!(multi.push_wire_frame(&parts[1]).is_err());
}

#[test]
fn device_proof_requires_negotiation_and_enrollment_is_post_auth_only() {
    for (legacy, extra, expected) in [
        (vec![], vec![], false),
        (vec![EXT_REMEMBER_DEVICE.to_owned()], vec![], false),
        (vec![], vec![EXT_REMEMBER_DEVICE.to_owned()], true),
    ] {
        let ack = WireMessage::HelloAck {
            protocol_version: PROTOCOL_VERSION,
            host_name: "host".into(),
            host_fingerprint_sha256: "fp".into(),
            auth_modes: vec![AuthMode::HostApprovalPopup, AuthMode::RememberedDevice],
            totp_required_with_pin: false,
            one_time_code_active: false,
            monitors: vec![],
            active_desktop: DesktopKind::Default,
            extra_extensions: extra,
            extensions: legacy,
        };
        let encoded = encode_wire_message(&ack).unwrap();
        assert_eq!(decode_pre_auth_wire_message(&encoded).is_ok(), expected);
    }
    for (proof, accepted) in [
        (Some("a".repeat(64)), true),
        (Some("a".repeat(63)), false),
        (Some("x".repeat(64)), false),
        (None, false),
    ] {
        let request = WireMessage::AuthRequest {
            mode: AuthMode::RememberedDevice,
            pin_or_token: proof,
            otp_code: None,
            requester_label: String::new(),
        };
        let bytes = encode_wire_message(&request).unwrap();
        assert_eq!(decode_pre_auth_wire_message(&bytes).is_ok(), accepted);
        assert!(!format!("{request:?}").contains("aaaa"));
    }
    for msg in [
        WireMessage::RememberDevice { digest: [234; 32] },
        WireMessage::RememberDeviceResult {
            expires_at_unix: Some(999),
        },
    ] {
        let bytes = encode_wire_message(&msg).unwrap();
        assert!(decode_pre_auth_wire_message(&bytes).is_err());
        assert_eq!(decode_wire_message(&bytes).unwrap().0, msg);
        assert!(!format!("{msg:?}").contains("234"));
    }
    let rejected = WireMessage::AuthResponse {
        status: AuthStatus::Rejected,
        session_id: None,
        retry_after_secs: None,
        reason: None,
        resume_token: None,
        remember_until_unix: Some(100),
    };
    assert!(decode_pre_auth_wire_message(&encode_wire_message(&rejected).unwrap()).is_err());
}

#[test]
fn file_transfer_diag_field_is_optional_and_backwards_compatible() {
    let legacy_accept = r#"{"type":"fileAccept","transferId":"t1","accepted":false,"reason":"File receive user unavailable","savedName":null}"#;
    let decoded: WireMessage = serde_json::from_str(legacy_accept).unwrap();
    assert_eq!(
        decoded,
        WireMessage::FileAccept {
            transfer_id: "t1".into(),
            accepted: false,
            reason: Some(transfer_reason::USER.into()),
            saved_name: None,
            diag: None,
        }
    );
    let reencoded = serde_json::to_string(&decoded).unwrap();
    assert!(!reencoded.contains("diag"));

    let with_diag = WireMessage::FileAccept {
        transfer_id: "t1".into(),
        accepted: false,
        reason: Some(transfer_reason::USER.into()),
        saved_name: None,
        diag: Some("admin_membership:5".into()),
    };
    let json = serde_json::to_string(&with_diag).unwrap();
    assert!(json.contains(r#""diag":"admin_membership:5""#));
    assert_eq!(
        serde_json::from_str::<WireMessage>(&json).unwrap(),
        with_diag
    );

    let legacy_complete = r#"{"type":"fileComplete","transferId":"t2","ok":false,"savedPathLabel":null,"reason":"Download failed"}"#;
    let decoded: WireMessage = serde_json::from_str(legacy_complete).unwrap();
    assert_eq!(
        decoded,
        WireMessage::FileComplete {
            transfer_id: "t2".into(),
            ok: false,
            saved_path_label: None,
            reason: Some(transfer_reason::WRITE.into()),
            diag: None,
            path_copied: false,
        }
    );
    let encoded = serde_json::to_string(&decoded).unwrap();
    assert!(!encoded.contains("diag"));
    assert!(!encoded.contains("pathCopied"));

    let legacy_offer = r#"{"type":"fileOffer","transferId":"t3","fileName":"clip.mp4","sizeBytes":42,"sha256Hex":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","token":"secret-token-value-1234567890123456"}"#;
    let decoded_offer: WireMessage = serde_json::from_str(legacy_offer).unwrap();
    assert_eq!(
        decoded_offer,
        WireMessage::FileOffer {
            transfer_id: "t3".into(),
            file_name: "clip.mp4".into(),
            size_bytes: 42,
            sha256_hex: "a".repeat(64),
            token: "secret-token-value-1234567890123456".into(),
            copy_path_to_clipboard: false,
        }
    );
    assert!(!serde_json::to_string(&decoded_offer)
        .unwrap()
        .contains("copyPathToClipboard"));
}

#[test]
fn clipboard_files_rejects_bidi_control_characters() {
    let make = |file_name: &str| WireMessage::ClipboardFiles {
        batch_id: "b1".into(),
        files: vec![ClipboardFileEntry {
            item_id: 1,
            file_name: file_name.into(),
            size_bytes: 12,
            blocked: None,
        }],
    };
    for bad in [
        "report\u{202a}.txt",
        "report\u{202e}fdp.exe",
        "report\u{2066}pdf\u{2069}.exe",
    ] {
        let msg = make(bad);
        let mut wire = control(&serde_json::to_string(&msg).unwrap());
        codec::header(&mut wire, FrameKind::Clipboard);
        assert!(encode_wire_message(&msg).is_err(), "{bad:?}");
        assert!(decode_wire_message(&wire).is_err(), "{bad:?}");
    }
    let good = make("보고서_2026.pdf");
    let wire = encode_wire_message(&good).unwrap();
    assert_eq!(decode_wire_message(&wire).unwrap().0, good);
}
