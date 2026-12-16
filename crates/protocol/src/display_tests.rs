use super::*;
use serde_json::{json, Value};

fn wire(value: &Value) -> Vec<u8> {
    let mut bytes = vec![0; FRAME_HEADER_LEN];
    bytes.extend(serde_json::to_vec(value).unwrap());
    codec::header(&mut bytes, FrameKind::Control);
    bytes
}

fn check(value: Value, valid: bool) {
    let msg: WireMessage = serde_json::from_value(value.clone()).unwrap();
    let bytes = wire(&value);
    assert_eq!(encode_wire_message(&msg).is_ok(), valid, "{value}");
    let read = decode_wire_message(&bytes);
    assert_eq!(read.is_ok(), valid, "{value}");
    assert!(decode_pre_auth_wire_message(&bytes).is_err());
    if valid {
        assert_eq!(read.unwrap(), (msg.clone(), bytes.len()));
        let encoded = encode_wire_message(&msg).unwrap();
        assert_eq!(
            decode_frame_header(&encoded).unwrap().kind,
            FrameKind::Control
        );
        assert_eq!(decode_wire_message(&encoded).unwrap().0, msg);
    }
}

#[test]
fn control_defaults_and_legacy_handshakes() {
    let all = [
        EXT_MULTI_MONITOR_STREAM,
        EXT_QUICK_ACTION_CHORD,
        EXT_FILE_TRANSFER,
        EXT_CLIPBOARD_IMAGE,
        EXT_CLIPBOARD_SYNC,
        EXT_SESSION_RESUME,
        EXT_DESKTOP_STATE,
        EXT_VIRTUAL_DISPLAY,
    ];
    for mut v in [
        json!({"type":"hello","protocolVersion":1,"clientName":"a","peerId":"","capabilities":[]}),
        json!({"type":"helloAck","protocolVersion":1,"hostName":"a","hostFingerprintSha256":"fp",
            "authModes":[],"monitors":[],"activeDesktop":"default"}),
    ] {
        v["extensions"] = json!(all);
        let bytes = wire(&v);
        let (msg, used) = decode_pre_auth_wire_message(&bytes).unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(serde_json::to_value(msg).unwrap(), v);
        v["extensions"].as_array_mut().unwrap().push(json!("ninth"));
        assert!(decode_pre_auth_wire_message(&wire(&v)).is_err());
    }
    for ty in ["ackState", "stateBarrier"] {
        check(json!({"type":ty,"epoch":u64::MAX}), true);
    }
    let state =
        json!({"type":"desktopStateChanged","epoch":0,"desktop":"winlogon","controllable":false});
    assert!(matches!(
        decode_wire_message(&wire(&state)).unwrap().0,
        WireMessage::DesktopStateChanged {
            uipi_blocked: false,
            ..
        }
    ));
    check(state, true);
    for (desktop, blocked, valid) in [
        ("winlogon", false, true),
        ("winlogon", true, false),
        ("default", true, false),
        ("screenSaver", false, false),
    ] {
        check(
            json!({"type":"desktopStateChanged","epoch":1,"desktop":desktop,"controllable":true,"uipiBlocked":blocked}),
            valid,
        );
    }
    check(
        json!({"type":"desktopStateChanged","epoch":2,"desktop":"default","controllable":false,"uipiBlocked":true}),
        true,
    );
    check(
        json!({"type":"desktopStateChanged","epoch":1,"desktop":"unknown","controllable":true}),
        false,
    );
    for (v, s) in [
        (VddDriverState::NotInstalled, "notInstalled"),
        (VddDriverState::Ready, "ready"),
        (VddDriverState::RestartRequired, "restartRequired"),
        (VddDriverState::EnumerationError, "enumerationError"),
    ] {
        assert_eq!(serde_json::to_value(v).unwrap(), json!(s));
    }
}

#[test]
fn layout_bounds_and_zero_output() {
    let mut v = json!({"type":"monitorLayoutChanged","epoch":1,"monitors":[],"activeIds":[],"availability":"waitingDisplay"});
    for reason in [
        "notInstalled",
        "policyDisabled",
        "noFreeSlot",
        "restartRequired",
        "enumerationError",
        "",
        "other",
        "é",
        &"x".repeat(65),
    ] {
        let mut layout = v.clone();
        layout["vddUnavailableReason"] = json!(reason);
        check(
            layout,
            !matches!(reason, "" | "other" | "é") && reason.len() <= 64,
        );
    }
    check(v.clone(), true);
    assert!(matches!(decode_wire_message(&wire(&v)).unwrap().0,
        WireMessage::MonitorLayoutChanged{managed_ids,can_add_virtual:false,can_remove_virtual:false,..} if managed_ids.is_empty()));
    v["availability"] = json!("desktopHeld");
    check(v.clone(), true);
    v["availability"] = json!("ready");
    check(v.clone(), false);
    let displays: Vec<_> = (0..65)
        .map(|id| {
            json!({"id":id,"name":"private-display","width":1920,"height":1080,
        "originX":-600,"originY":0,"dpiScalePercent":100,"isPrimary":id==0,"isVirtual":true})
        })
        .collect();
    v["monitors"] = json!(displays[..64]);
    let mut waiting = v.clone();
    waiting["availability"] = json!("waitingDisplay");
    check(waiting, false);
    v["activeIds"] = json!([0, 1, 2, 3]);
    v["managedIds"] = json!([0, 1, 2, 3, 4, 5, 6, 7]);
    v["canAddVirtual"] = json!(true);
    v["canRemoveVirtual"] = json!(true);
    check(v.clone(), true);
    assert!(!format!("{:?}", decode_wire_message(&wire(&v)).unwrap().0).contains("private-display"));
    for (k, bad) in [
        ("activeIds", json!([0, 1, 2, 3, 4])),
        ("activeIds", json!([0, 0])),
        ("managedIds", json!([0, 1, 2, 3, 4, 5, 6, 7, 8])),
        ("managedIds", json!([64])),
        ("monitors", json!(displays)),
    ] {
        let mut malformed = v.clone();
        malformed[k] = bad;
        check(malformed, false);
    }
    v["monitors"][1]["id"] = json!(0);
    check(v, false);
}

#[test]
fn virtual_requests_and_results_are_bounded_on_both_paths() {
    let add = json!({"type":"addVirtualMonitor","expectedEpoch":42,"requestId":"x".repeat(64),
        "width":640,"height":480,"refreshHz":24});
    check(add.clone(), true);
    check(
        json!({"type":"addVirtualMonitor","expectedEpoch":0,"requestId":"test_1-a.b",
        "width":7680,"height":4320,"refreshHz":240}),
        true,
    );
    for (field, bad) in [
        ("width", 639),
        ("width", 7681),
        ("height", 479),
        ("height", 4321),
        ("refreshHz", 23),
        ("refreshHz", 241),
    ] {
        let mut v = add.clone();
        v[field] = json!(bad);
        check(v, false);
    }
    let result = json!({"type":"virtualDisplayResult","requestId":"x","ok":true});
    assert_eq!(
        serde_json::to_value(decode_wire_message(&wire(&result)).unwrap().0).unwrap(),
        result
    );
    for mut v in [
        add,
        json!({"type":"removeVirtualMonitor","expectedEpoch":1,"requestId":"x","monitorId":0}),
        result,
    ] {
        check(v.clone(), true);
        for bad in ["", "bad id", "id/1", "id\n", "한", &"a".repeat(65)] {
            v["requestId"] = json!(bad);
            check(v.clone(), false);
        }
    }
    for len in [64, 65] {
        check(
            json!({"type":"virtualDisplayResult","requestId":"x","ok":false,"code":"A".repeat(len)}),
            len == 64,
        );
    }
}
