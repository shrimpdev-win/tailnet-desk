use super::*;
use sha2::{Digest, Sha256};

#[test]
fn bind_boundaries() {
    for ip in [
        "100.64.0.0",
        "100.127.255.255",
        "100.100.100.99",
        "100.100.100.101",
    ] {
        let addr = SocketAddr::new(ip.parse().unwrap(), 41730);
        assert!(is_tailscale_ipv4(ip.parse().unwrap()));
        assert_eq!(validate_bind_addr(addr).unwrap(), addr);
    }
    assert!(matches!(
        validate_bind_addr((QUAD100_IP, 41730).into()),
        Err(TailnetError::Quad100Forbidden)
    ));
    assert!(matches!(
        validate_tailscale_ip(QUAD100_IP),
        Err(TailnetError::Quad100Forbidden)
    ));
    assert!(matches!(
        validate_bind_addr("100.64.0.1:0".parse().unwrap()),
        Err(TailnetError::ForbiddenBindAddress(_))
    ));
    for ip in [
        "100.63.255.255",
        "100.128.0.0",
        "198.51.100.1",
        "0.0.0.0",
        "127.0.0.1",
        "10.0.0.1",
        "172.15.255.255",
        "172.32.0.0",
        "172.16.0.1",
        "172.31.255.255",
        "::",
        "::ffff:100.64.0.1",
    ] {
        let addr = SocketAddr::new(ip.parse().unwrap(), 41730);
        assert!(
            matches!(validate_bind_addr(addr),Err(TailnetError::ForbiddenBindAddress(v)) if v==addr)
        );
    }
}

const STATUS: &str = r#"{
    "BackendState":"Running","CurrentTailnet":{"Name":"office","MagicDNSSuffix":"example.ts.net"},
    "Self":{"ID":"self","KeyExpiry":"2030-01-01T00:00:00Z","HostName":"host","DNSName":"host.example.ts.net.","TailscaleIPs":["100.64.0.1"]},
    "Peer":{"nodekey:abc":{"ID":"n1","KeyExpiry":"2031-02-01T00:00:00Z","HostName":"peer","DNSName":"peer.example.ts.net.","OS":"windows",
        "Online":true,"TailscaleIPs":["fd7a:115c:a1e0::1","100.64.0.2"],"CurAddr":"192.0.2.1:1","Relay":"sea"}}
}"#;

#[test]
fn self_peer_id_is_stable_across_address_changes_and_optional_for_legacy() {
    for json in [
        STATUS.to_owned(),
        STATUS.replace("100.64.0.1", "100.88.4.2"),
    ] {
        let status = CliTailscaleClient::parse_status_json(&json).unwrap();
        assert_eq!(status.self_peer_id.as_deref(), Some("self"));
        let mut saved = serde_json::to_value(&status).unwrap();
        assert_eq!(saved["selfPeerId"], "self");
        saved.as_object_mut().unwrap().remove("selfPeerId");
        assert_eq!(
            serde_json::from_value::<TailnetStatus>(saved)
                .unwrap()
                .self_peer_id,
            None
        );
    }
    for json in [
        STATUS.replace("Self", "Missing"),
        STATUS.replacen("ID", "Missing", 1),
        STATUS.replace("self", "  "),
    ] {
        assert_eq!(
            CliTailscaleClient::parse_status_json(&json)
                .unwrap()
                .self_peer_id,
            None
        );
    }
}

#[test]
fn windows_list_filter_does_not_hide_identity_collisions() {
    let mut status: serde_json::Value = serde_json::from_str(STATUS).unwrap();
    let sample = status["Peer"]["nodekey:abc"].clone();
    for (i, os) in [
        "Windows",
        "linux",
        "android",
        "macOS",
        "iOS",
        "",
        " windows ",
    ]
    .iter()
    .enumerate()
    {
        let mut node = sample.clone();
        node["ID"] = format!("other{i}").into();
        node["OS"] = (*os).into();
        node["Online"] = (i != 0).into();
        node["TailscaleIPs"] = serde_json::json!([format!("100.64.0.{}", i + 3)]);
        status["Peer"][format!("other{i}")] = node;
    }
    status["Peer"]["missing"] = serde_json::json!({"ID":"unknown","TailscaleIPs":["100.64.0.99"]});
    let peers = CliTailscaleClient::parse_status_json(&status.to_string())
        .unwrap()
        .peers;
    assert_eq!(peers.len(), 2);
    assert!(peers.iter().any(|p| p.os == "windows" && p.online));
    assert!(peers
        .iter()
        .any(|p| p.os == "Windows" && !p.online && p.connection_kind == ConnectionKind::Offline));
    let verify = |json: &serde_json::Value| {
        CliTailscaleClient::verify_peer_from_status_json(
            &json.to_string(),
            "100.64.0.2".parse().unwrap(),
            10,
            5,
        )
    };
    assert!(verify(&status).is_ok());
    for key in ["TailscaleIPs", "ID"] {
        let mut duplicate = status.clone();
        duplicate["Peer"]["other1"][key] = sample[key].clone();
        assert!(matches!(
            verify(&duplicate),
            Err(TailnetError::PeerNotVerified(_))
        ));
    }
}

#[test]
fn reject_self_by_address_or_identity() {
    let base: serde_json::Value = serde_json::from_str(STATUS).unwrap();
    let mut same_id = base.clone();
    same_id["Peer"]["nodekey:abc"]["ID"] = base["Self"]["ID"].clone();
    let mut secondary = base.clone();
    secondary["TailscaleIPs"] = serde_json::json!(["100.64.0.1", "100.64.0.2"]);
    for (status, ip) in [
        (&base, "127.0.0.1"),
        (&base, "127.10.0.2"),
        (&base, "100.64.0.1"),
        (&same_id, "100.64.0.2"),
        (&secondary, "100.64.0.2"),
    ] {
        assert!(matches!(
            CliTailscaleClient::verify_peer_from_status_json(
                &status.to_string(),
                ip.parse().unwrap(),
                10,
                5
            ),
            Err(TailnetError::PeerNotVerified(_))
        ));
    }
}

#[test]
fn status_and_ttl() {
    let status = CliTailscaleClient::parse_status_json(STATUS).unwrap();
    assert_eq!(status.self_ip.as_deref(), Some("100.64.0.1"));
    assert_eq!(status.peers[0].connection_kind, ConnectionKind::Direct);
    assert_eq!(status.peers[0].tailscale_ip, "100.64.0.2");
    let ip = "100.64.0.2".parse().unwrap();
    let peer = CliTailscaleClient::verify_peer_from_status_json(STATUS, ip, 10, 5).unwrap();
    assert_eq!(peer.peer_id, "n1");
    assert!(!peer.is_expired(14));
    assert!(peer.is_expired(15));
    assert!(peer.is_expired(9));
    assert!(matches!(
        CliTailscaleClient::verify_peer_from_status_json(STATUS, ip, 10, 0),
        Err(TailnetError::VerificationExpired)
    ));
    assert!(CliTailscaleClient::parse_status_json("broken").is_err());
    assert!(
        !CliTailscaleClient::parse_status_json(
            r#"{"CurrentTailnet":null,"Peer":null,"Self":null}"#
        )
        .unwrap()
        .running
    );
}

#[test]
fn reject_unverified_nodes() {
    for json in [
        STATUS.replace("Self", "Missing"),
        STATUS.replace("\"self\"", "\"\""),
        STATUS.replace("office", "  "),
        STATUS.replace("host.example.ts.net.", ""),
        STATUS.replace("true", r#"true,"PrimaryRoutes":["10.0.0.0/8"]"#),
        STATUS.replace("true", r#"true,"AllowedIPs":["0.0.0.0/0"]"#),
        STATUS.replacen("KeyExpiry", "Missing", 1),
        STATUS.replace("\"KeyExpiry\":\"2031", "\"Missing\":\"2031"),
        STATUS.replace("KeyExpiry", "Missing"),
        STATUS.replace("2030", "1969"),
        STATUS.replace("2031", "1969"),
        STATUS.replace("2030", "bad"),
        STATUS.replace("100.64.0.1", "10.0.0.1"),
        STATUS.replace("true", r#"true,"ShareeNode":true"#),
        STATUS.replace("Running", "Stopped"),
        STATUS.replace("CurrentTailnet", "OldTailnet"),
        STATUS.replace("100.64.0.2", "100.64.0.3"),
        STATUS.replace("n1", ""),
        STATUS.replace("true", "false"),
        STATUS.replace("peer.example", "peer.badexample"),
        STATUS.replace("host.example", "host.other"),
        STATUS.replace("true", r#"true,"Expired":true"#),
        STATUS.replace("true", r#"true,"TailnetName":"other""#),
        STATUS.replace(
            r#""nodekey:abc""#,
            r#""dup":{"TailscaleIPs":["100.64.0.2"]},"nodekey:abc""#,
        ),
    ] {
        assert!(matches!(
            CliTailscaleClient::verify_peer_from_status_json(
                &json,
                "100.64.0.2".parse().unwrap(),
                10,
                5
            ),
            Err(TailnetError::PeerNotVerified(_))
        ));
    }
}

#[test]
fn sliding_window_lockout_and_success() {
    let mut limiter = AuthRateLimiter::new(2, 10, 30);
    assert_eq!(limiter.record_failure("a", 1), None);
    assert_eq!(limiter.record_failure("a", 11), None);
    assert_eq!(limiter.record_failure("a", 19), Some(30));
    assert_eq!(limiter.check_allowed("a", 20), Err(29));
    assert_eq!(limiter.record_failure("a", 48), Some(1));
    assert_eq!(limiter.check_allowed("b", 20), Ok(()));
    assert_eq!(limiter.check_allowed("a", 49), Ok(()));
    assert_eq!(limiter.record_failure("a", 50), None);
    limiter.record_success("a");
    assert_eq!(limiter.record_failure("a", 51), None);
}

#[test]
fn pin_policy_and_hash() {
    for pin in [
        "",
        "000000",
        "123456",
        "111111",
        "654321",
        "121212",
        "012345",
        "345678",
        "123123",
        "12345",
        "abcdef",
        "1234 5",
        "１２３４５６",
    ] {
        assert!(PinCredential::from_pin(pin).is_err());
    }
    let credential = PinCredential::from_pin("483927").unwrap();
    let saved = serde_json::to_string(&credential).unwrap();
    assert!(!saved.contains("483927"));
    let restored: PinCredential = serde_json::from_str(&saved).unwrap();
    assert!(restored.verify("483927"));
    assert!(!restored.verify("012346"));
    assert!(!restored.verify("notpin"));
    assert_ne!(restored, PinCredential::from_pin("483927").unwrap());
}

#[test]
fn certificate_and_pinning() {
    let ip = Ipv4Addr::new(100, 64, 0, 1);
    let id = TlsIdentity::generate_self_signed("host.example", ip).unwrap();
    assert_eq!(
        id.fingerprint_sha256,
        format!("{:x}", Sha256::digest(&id.cert_der))
    );
    assert!(id.cert_der.windows(4).any(|v| v == ip.octets()));
    assert!(id.cert_der.windows(12).any(|v| v == b"host.example"));
    assert!(!id.key_der.is_empty());
    assert!(TlsIdentity::generate_self_signed("host", QUAD100_IP).is_err());
    let mut store = TofuFingerprintStore::new();
    let fp = &id.fingerprint_sha256;
    assert_eq!(store.check_or_trust("n", fp), TofuDecision::TrustedNew);
    assert_eq!(
        store.check_or_trust("n", &"f".repeat(64)),
        TofuDecision::FingerprintMismatch
    );
    assert_eq!(store.check_or_trust("n", fp), TofuDecision::VerifiedMatch);
    assert!(store.revoke("n"));
    assert!(!store.revoke("n"));
}
#[test]
fn repeated_locks_and_global_window() {
    let mut l = AuthRateLimiter::new(1, 60, 900);
    assert_eq!(l.record_failure("a", 10), Some(900));
    assert_eq!(l.record_failure("a", 910), Some(1800));
    for i in 0..18 {
        l.record_failure(&format!("peer{i}"), 911);
    }
    assert_eq!(l.check_allowed("fresh", 912), Err(2698));
    l.record_success("a");
    assert!(l.check_allowed("a", 913).is_err());
    l.prune(100_000);
    assert!(l.check_allowed("a", 100_001).is_ok());
}

#[test]
fn trust_requires_explicit_commit() {
    let mut store = TofuFingerprintStore::new();
    let fp = "ab".repeat(32);
    assert_eq!(
        store.inspect_fingerprint("peer", &fp),
        TofuDecision::TrustedNew
    );
    assert_eq!(
        store.inspect_fingerprint("peer", "bad"),
        TofuDecision::FingerprintMismatch
    );
    assert_eq!(
        store.inspect_fingerprint("peer", &"cd".repeat(32)),
        TofuDecision::TrustedNew
    );
    assert_eq!(
        store.trust_fingerprint("peer", &fp),
        TofuDecision::TrustedNew
    );
    let saved = serde_json::to_vec(&store).unwrap();
    let mut restored: TofuFingerprintStore = serde_json::from_slice(&saved).unwrap();
    assert_eq!(
        restored.trust_fingerprint("peer", &"cd".repeat(32)),
        TofuDecision::FingerprintMismatch
    );
    assert_eq!(
        restored.inspect_fingerprint("peer", &["AB"; 32].join(":")),
        TofuDecision::VerifiedMatch
    );
}
