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
    // Reject both sides of the CGNAT boundary and all three RFC 1918 ranges.
    for ip in [
        IpAddr::from([100, 63, 255, 255]),
        IpAddr::from([100, 128, 0, 0]),
        IpAddr::from([198, 51, 100, 1]),
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::from([10, 0, 0, 1]),
        IpAddr::from([172, 15, 255, 255]),
        IpAddr::from([172, 16, 0, 1]),
        IpAddr::from([172, 31, 255, 255]),
        IpAddr::from([172, 32, 0, 0]),
        IpAddr::from([192, 168, 0, 1]),
        IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED),
        IpAddr::V6(Ipv4Addr::new(100, 64, 0, 1).to_ipv6_mapped()),
    ] {
        let addr = SocketAddr::new(ip, 41730);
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
    assert_eq!(peer.approval_window(9), None);
    assert_eq!(peer.approval_window(15), None);
    assert_eq!(
        peer.approval_window(14),
        Some(std::time::Duration::from_secs(1))
    );
    let long = VerifiedPeer {
        ttl_secs: u64::MAX,
        ..peer
    };
    assert_eq!(
        long.approval_window(10),
        Some(std::time::Duration::from_secs(30))
    );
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
fn peer_tag_history_does_not_revive_a_revoked_tag_or_extend_identity_expiry() {
    let ip = "100.64.0.2".parse().unwrap();
    let lookup = |time, tags: &str| {
        let json = STATUS.replace(
            r#""HostName":"peer""#,
            &format!(r#""HostName":"peer","Tags":[{tags}]"#),
        );
        CliTailscaleClient::verify_peer_from_status_json(&json, ip, time, 10).unwrap()
    };
    let mut history = TagHistory::default();
    let mut latest = lookup(10, r#""tag:shared","tag:branch""#);
    let mut delayed = lookup(10, r#""tag:shared","tag:old""#);
    history.constrain(&latest, &mut delayed);
    assert!(delayed.tags.is_empty() && !delayed.tags_verified);
    assert_eq!(delayed.tag_dns_suffix(), "example.ts.net");
    assert_eq!(delayed.tag_evidence_suffix(), "");
    for time in [9, 10] {
        let mut replay = lookup(time, "");
        history.constrain(&delayed, &mut replay);
        assert!(!replay.tags_verified);
    }
    history.invalidate(&mut latest, 13);
    assert!(latest.tags.is_empty() && !latest.tags_verified);
    assert!(!latest.is_expired(19));
    assert!(latest.is_expired(20));
    for time in [10, 12, 13] {
        let mut queued = lookup(time, r#""tag:branch""#);
        history.constrain(&latest, &mut queued);
        assert!(queued.tags.is_empty() && !queued.tags_verified);
    }
    let mut current = lookup(14, r#""tag:branch""#);
    history.constrain(&latest, &mut current);
    assert!(current.tags_verified);
    assert_eq!(current.tags, ["tag:branch"]);
}

#[test]
fn peer_tags_come_only_from_the_current_verified_node() {
    let ip = "100.64.0.2".parse().unwrap();
    let verify =
        |json: &str| CliTailscaleClient::verify_peer_from_status_json(json, ip, 10, 5).unwrap();
    let summary = |json: &str| {
        CliTailscaleClient::parse_status_json(json)
            .unwrap()
            .peers
            .remove(0)
    };
    let base = STATUS
        .replace("KeyExpiry", "Missing")
        .replace(r#""ID":"self""#, r#""ID":"self","Tags":["tag:self"]"#)
        .replace(
            r#""HostName":"peer""#,
            r#""HostName":"tag:host","AdvertiseTags":["tag:ad"]"#,
        );
    let tagged = base.replace(
        "true",
        r#"true,"Tags":["Tag:Work","tag:dev-1","tag:WORK","not-a-tag"," tag:dev","tag:1",
            "tag:bad_name","tag:Å","tag:*",null,{"tag":"tag:fake"}]"#,
    );
    let peer = verify(&tagged);
    let shown = summary(&tagged);
    assert_eq!(peer.tags, ["tag:dev-1", "tag:work"]);
    assert_eq!(shown.tags, peer.tags);
    assert!(!peer.tags_verified && !shown.tags_verified);
    assert!(!format!("{peer:?} {shown:?}").contains("tag:work"));

    let valid = base.replace("true", r#"true,"Tags":["Tag:Work","tag:dev-1","tag:WORK"]"#);
    let peer = verify(&valid);
    let shown = summary(&valid);
    assert!(peer.tags_verified && shown.tags_verified);
    assert_eq!(peer.tags, ["tag:dev-1", "tag:work"]);
    let mut credential = serde_json::to_value(&peer).unwrap();
    assert!(credential.get("tags").is_none());
    assert!(credential.get("tagsVerified").is_none());
    credential["tags"] = serde_json::json!(["tag:work"]);
    credential["tagsVerified"] = true.into();
    let restored: VerifiedPeer = serde_json::from_value(credential).unwrap();
    assert!(restored.tags.is_empty() && !restored.tags_verified);
    let restored: PeerSummary =
        serde_json::from_value(serde_json::to_value(&shown).unwrap()).unwrap();
    assert!(restored.tags.is_empty() && !restored.tags_verified);

    for untagged in [
        base.clone(),
        base.replace("true", r#"true,"Tags":null"#),
        base.replace("true", r#"true,"Tags":[]"#),
    ] {
        let peer = verify(&untagged);
        let shown = summary(&untagged);
        assert!(peer.tags.is_empty() && peer.tags_verified);
        assert!(shown.tags.is_empty() && shown.tags_verified);
    }
    let malformed = base.replace("true", r#"true,"Tags":"tag:work""#);
    assert!(!verify(&malformed).tags_verified);
    assert!(!summary(&malformed).tags_verified);
}

#[test]
fn peer_tag_scope_requires_the_verified_suffix_even_when_tailnet_names_match() {
    let policy = tailnet_desk_protocol::PeerTagPolicy {
        network: "office".into(),
        dns_suffix: "example.ts.net".into(),
        tags: vec!["tag:work".into()],
        ..Default::default()
    };
    let base = STATUS
        .replace("KeyExpiry", "Missing")
        .replace("true", r#"true,"Tags":["tag:work"]"#);
    for (suffix, allowed) in [("EXAMPLE.ts.NET", true), ("another.ts.net", false)] {
        let json = base.replace("example.ts.net", suffix);
        let status = CliTailscaleClient::parse_status_json(&json).unwrap();
        let mut peer = CliTailscaleClient::verify_peer_from_status_json(
            &json,
            "100.64.0.2".parse().unwrap(),
            10,
            5,
        )
        .unwrap();
        assert_eq!(peer.tag_dns_suffix(), suffix);
        assert_eq!(status.tailnet_name.as_deref(), Some("office"));
        let canonical = status.tag_dns_suffix.as_deref().unwrap();
        assert_eq!(canonical, suffix.to_ascii_lowercase());
        assert_eq!(
            policy.permits("office", canonical, &status.peers[0].tags),
            allowed
        );
        assert_eq!(
            policy.permits(&peer.tailnet_name, peer.tag_evidence_suffix(), &peer.tags),
            allowed
        );
        peer.dns_name.push('.');
        assert_eq!(peer.tag_dns_suffix(), "");
        peer.dns_name.clear();
        assert!(!policy.permits(&peer.tailnet_name, peer.tag_evidence_suffix(), &peer.tags));
        let mut wire = serde_json::to_value(&status).unwrap();
        assert_eq!(wire["tagDnsSuffix"], canonical);
        wire.as_object_mut().unwrap().remove("tagDnsSuffix");
        let legacy: TailnetStatus = serde_json::from_value(wire).unwrap();
        assert!(legacy.tag_dns_suffix.is_none());
    }
    for invalid in [
        base.replace("host.example.ts.net.", ""),
        base.replace("host.example", "host.other"),
        base.replace("CurrentTailnet", "MissingNetwork"),
        base.replace("Running", "Stopped"),
        base.replace("example.ts.net", "invalid..ts.net"),
        base.replace(r#""ID":"self""#, r#""ID":"self","Expired":true"#),
    ] {
        let status = CliTailscaleClient::parse_status_json(&invalid).unwrap();
        assert!(status.tag_dns_suffix.is_none());
        assert!(status.peers[0].tags.is_empty());
        assert!(!status.peers[0].tags_verified);
    }
}

#[test]
fn peer_tags_do_not_override_identity_checks_or_offline_status() {
    let base = STATUS
        .replace("KeyExpiry", "Missing")
        .replace("true", r#"true,"Tags":["tag:work"]"#);
    let ip = "100.64.0.2".parse().unwrap();
    let verify = |json: &str| CliTailscaleClient::verify_peer_from_status_json(json, ip, 10, 5);
    let listed = |json: &str| CliTailscaleClient::parse_status_json(json).unwrap().peers;
    let extra = base.replace(r#""100.64.0.2""#, r#""100.64.0.2","100.64.0.3""#);
    assert_eq!(verify(&extra).unwrap().tags, ["tag:work"]);
    assert_eq!(listed(&extra)[0].tags, ["tag:work"]);
    for invalid in [
        extra.replace("100.64.0.3", "100.64.0.2"),
        base.replace(r#""n1""#, r#""n\t1""#),
        base.replace(r#""self""#, r#""se\u007flf""#),
        base.replace("peer.example.ts.net.", "peer.example.ts.net.."),
        base.replace("host.example.ts.net.", "host.example.ts.net.."),
        base.replace(r#""example.ts.net""#, r#""example.ts.net..""#),
        base.replace("Running", "Stopped"),
        base.replace("peer.example", "peer.foreign"),
        base.replace("true", r#"true,"TailnetName":"other""#),
        base.replace("true", r#"true,"ShareeNode":true"#),
        base.replace("true", r#"true,"PrimaryRoutes":["10.0.0.0/8"]"#),
        base.replace("true", r#"true,"KeyExpiry":"invalid""#),
        base.replace("true", r#"true,"Expired":true"#),
        base.replace(
            r#""Peer":"#,
            r#""TailscaleIPs":["100.64.0.1","100.64.0.2"],"Peer":"#,
        ),
        base.replace(r#""nodekey:abc""#, r#""hidden":{"ID":"n1"},"nodekey:abc""#),
        base.replace(
            r#""nodekey:abc""#,
            r#""hidden":{"TailscaleIPs":["100.64.0.2"]},"nodekey:abc""#,
        ),
    ] {
        assert!(matches!(
            verify(&invalid),
            Err(TailnetError::PeerNotVerified(_))
        ));
        let peers = listed(&invalid);
        assert!(peers[0].tags.is_empty() && !peers[0].tags_verified);
    }
    let offline = base.replace("true", "false");
    assert!(matches!(
        verify(&offline),
        Err(TailnetError::PeerOffline { .. })
    ));
    let peers = listed(&offline);
    assert!(!peers[0].online && peers[0].tags_verified);
    assert_eq!(peers[0].tags, ["tag:work"]);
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
        STATUS.replace("2030", "1969"),
        STATUS.replace("2031", "1969"),
        STATUS.replace("2030", "bad"),
        STATUS.replace("2031", "bad"),
        STATUS.replace("2031", "0002"),
        STATUS.replace("100.64.0.1", "192.0.2.1"),
        STATUS.replace("true", r#"true,"ShareeNode":true"#),
        STATUS.replace("Running", "Stopped"),
        STATUS.replace("CurrentTailnet", "OldTailnet"),
        STATUS.replace("100.64.0.2", "100.64.0.3"),
        STATUS.replace("n1", ""),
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
fn allowed_ips_only_permits_peers_own_host_routes() {
    let ip = "100.64.0.2".parse().unwrap();
    let verify = |routes: &str| {
        let json = STATUS.replace("true", &format!(r#"true,"AllowedIPs":{routes}"#));
        CliTailscaleClient::verify_peer_from_status_json(&json, ip, 10, 5)
    };
    for allowed in [
        r#"[]"#,
        r#"["100.64.0.2/32","fd7a:115c:a1e0::1/128"]"#,
        r#"["100.64.0.2/32","fd7a:115c:a1e0:0:0:0:0:1/128"]"#,
    ] {
        assert!(verify(allowed).is_ok(), "{allowed}");
    }
    for rejected in [
        r#"["100.64.0.2/32","192.0.2.5/32"]"#,
        r#"["100.64.0.2/32","100.64.0.99/32"]"#,
        r#"["100.64.0.2/32","2001:db8::1/128"]"#,
        r#"["100.64.0.2/128"]"#,
        r#"["fd7a:115c:a1e0::1/32"]"#,
        r#"["bad/32"]"#,
    ] {
        assert!(
            matches!(verify(rejected), Err(TailnetError::PeerNotVerified(_))),
            "{rejected}"
        );
    }
}

#[test]
fn a_key_that_never_expires_is_limited_by_the_verification_alone() {
    let ip = "100.64.0.2".parse().unwrap();
    let verify = |json: &str| CliTailscaleClient::verify_peer_from_status_json(json, ip, 10, 5);
    let (local, peer) = (STATUS.find("2030").unwrap(), STATUS.find("2031").unwrap());
    let quoted = |at: usize| {
        let end = at + STATUS[at..].find('"').unwrap();
        STATUS[at..end].to_owned()
    };
    let (local, peer) = (quoted(local), quoted(peer));
    for json in [
        STATUS.replacen("KeyExpiry", "Missing", 1),
        STATUS.replace("KeyExpiry\":\"2031", "Missing\":\"2031"),
        STATUS.replace("KeyExpiry", "Missing"),
        STATUS.replace(&format!("\"{peer}\""), "null"),
        STATUS.replace(&local, "0001-01-01T00:00:00Z"),
        STATUS.replace(&peer, "0001-01-01T00:00:00Z"),
    ] {
        let verified = verify(&json).unwrap();
        assert_eq!((verified.peer_id.as_str(), verified.ttl_secs), ("n1", 5));
        assert!(verified.is_expired(15));
        // Every other reason to refuse still counts.
        for refused in [
            json.replace("true", r#"true,"Expired":true"#),
            json.replace("true", r#"true,"ShareeNode":true"#),
            json.replace("true", r#"true,"PrimaryRoutes":["10.0.0.0/8"]"#),
            json.replace("peer.example", "peer.badexample"),
        ] {
            assert!(matches!(
                verify(&refused),
                Err(TailnetError::PeerNotVerified(_))
            ));
        }
    }
}

#[test]
fn offline_is_still_denied_and_only_retryable_for_the_same_valid_node() {
    let verify = |json: &str| {
        CliTailscaleClient::verify_peer_from_status_json(json, "100.64.0.2".parse().unwrap(), 10, 5)
    };
    let prior = verify(STATUS).unwrap();
    let offline = STATUS.replace("true", "false");
    let err = verify(&offline).unwrap_err();
    assert!(err.is_offline_peer(&prior));
    for json in [
        offline.replace("n1", "n2"),
        offline.replace("office", "other"),
        offline.replace("2031", "1969"),
        offline.replace("false", r#"false,"ShareeNode":true"#),
        offline.replace("false", r#"false,"Expired":true"#),
        offline.replace("false", r#"false,"PrimaryRoutes":["203.0.113.0/24"]"#),
        offline.replace("peer.example", "peer.foreign"),
        offline.replace("100.64.0.2", "100.64.0.9"),
    ] {
        assert!(!verify(&json).unwrap_err().is_offline_peer(&prior));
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
fn repeated_locks_are_isolated_per_peer() {
    let mut l = AuthRateLimiter::new(1, 60, 900);
    assert_eq!(l.record_failure("a", 10), Some(900));
    assert_eq!(l.record_failure("a", 910), Some(1800));
    for i in 0..25 {
        l.record_failure(&format!("peer{i}"), 911);
    }
    // Failures from other peers must NEVER lock out an unrelated legitimate peer.
    assert_eq!(l.check_allowed("fresh", 912), Ok(()));
    assert_eq!(l.check_allowed("a", 912), Err(1798));
    // Clearing peer "a" unlocks only "a" while attackers remain locked.
    l.record_success("a");
    assert_eq!(l.check_allowed("a", 913), Ok(()));
    assert!(l.check_allowed("peer0", 913).is_err());
    l.prune(100_000);
    assert_eq!(l.check_allowed("peer0", 100_001), Ok(()));
}

#[test]
fn slow_drip_failures_lock_out_attacker_hourly_without_blocking_owner() {
    // Production config: 5 failures / 10 min, 15 min base lockout, 15 / hour per-peer cap.
    let mut l = AuthRateLimiter::new(5, 600, 900);
    let mut locked_at = None;
    for round in 0..4u64 {
        let base = 1_000 + round * 601;
        for attempt in 0..4u64 {
            let t = base + attempt;
            if let Some(delay) = l.record_failure("attacker", t) {
                locked_at = Some((t, delay));
                break;
            }
        }
        if locked_at.is_some() {
            break;
        }
    }
    let (lock_time, first_delay) =
        locked_at.expect("slow-drip attacker must hit per-peer hourly cap");
    assert_eq!(first_delay, 900);
    assert!(l.check_allowed("attacker", lock_time + 1).is_err());
    // Legitimate owner remains completely unaffected.
    assert_eq!(l.check_allowed("owner", lock_time + 1), Ok(()));
    // Once first hourly lockout expires, one more failure within the hour escalates backoff.
    assert_eq!(l.record_failure("attacker", lock_time + 900), Some(1800));
    assert_eq!(l.check_allowed("owner", lock_time + 900), Ok(()));
}

#[test]
fn rate_limiter_bounds_memory_without_locking_fresh_peers() {
    let mut l = AuthRateLimiter::new(5, 600, 900);
    for i in 0..1_200u64 {
        assert_eq!(l.record_failure(&format!("noise-{i}"), 1_000 + i), None);
    }
    assert_eq!(l.check_allowed("legit-owner", 2_500), Ok(()));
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

#[test]
fn verify_peer_pin_enforces_expiry_empty_id_lockout_and_reset() {
    let cred = PinCredential::from_pin("483927").unwrap();
    let mut limiter = AuthRateLimiter::new(2, 60, 30);
    let peer = VerifiedPeer {
        peer_id: "p1".into(),
        tailnet_name: "office".into(),
        tags: Vec::new(),
        tags_verified: true,
        tailscale_ip: Ipv4Addr::new(100, 64, 0, 2),
        host_name: "peer".into(),
        dns_name: "peer.example.ts.net.".into(),
        verified_at_unix: 100,
        ttl_secs: 50,
    };
    let empty = VerifiedPeer {
        peer_id: String::new(),
        ..peer.clone()
    };
    let overlong = "0".repeat(65);
    let mut verify = |p, pin, now| limiter.verify_peer_pin(p, &cred, pin, now);

    // Clock rollback, exact TTL expiry, and empty peer_id return Ok(false) without recording.
    assert_eq!(verify(&peer, "483927", 99), Ok(false));
    assert_eq!(verify(&peer, "483927", 150), Ok(false));
    assert_eq!(verify(&empty, "483927", 100), Ok(false));

    // One wrong PIN does not lock yet, and a valid PIN resets the failure counter.
    assert_eq!(verify(&peer, "948271", 100), Ok(false));
    assert_eq!(verify(&peer, "483927", 101), Ok(true));

    // Two consecutive failures trigger lockout; even the valid PIN stays blocked until expiry.
    assert_eq!(verify(&peer, &overlong, 102), Ok(false));
    assert_eq!(verify(&peer, &overlong, 103), Err(30));
    assert_eq!(verify(&peer, "483927", 105), Err(28));
    assert_eq!(verify(&peer, "483927", 132), Err(1));
    assert_eq!(verify(&peer, "483927", 133), Ok(true));
}
