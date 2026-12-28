use super::*;

const IP: Ipv4Addr = Ipv4Addr::new(100, 64, 1, 1);
const OLD: Ipv4Addr = Ipv4Addr::new(100, 64, 1, 2);
const OWNER: &str = "TailnetDesk-v1-0123456789abcdef0123456789abcdef";

fn owned(ip: Ipv4Addr, alias: &str) -> Rule {
    Rule {
        name: FIREWALL_RULE_NAME.into(),
        owner: OWNER.into(),
        program: "service".into(),
        local: ip.to_string(),
        remote: TAILNET_CIDR.into(),
        port: "41730".into(),
        remote_port: "*".into(),
        protocol: 6,
        profile: i32::MAX,
        direction: 1,
        action: 1,
        enabled: true,
        alias: alias.into(),
    }
}

#[test]
fn reject_endpoints_and_foreign_rules() {
    let m = WindowsFirewallManager::new();
    assert!(matches!(
        m.remove_tailnet_rule_at(QUAD100_IP),
        Err(TailnetError::Quad100Forbidden)
    ));
    for (ip, port) in [
        (Ipv4Addr::LOCALHOST, 41730),
        (QUAD100_IP, 41730),
        (IP, 3389),
    ] {
        assert!(m.enable_tailnet_rule(ip, port).is_err());
    }
    assert!(apply(IP, "service", "Tailscale 2", |op| {
        assert!(matches!(op, Operation::Query));
        Err(failure("ambiguous rule"))
    })
    .is_err());
}

#[test]
fn singleton_addresses_only() {
    let mut rule = owned(IP, "Tailscale");
    for local in [
        format!("{IP}/255.255.255.255"),
        format!("{IP}-{IP}"),
        format!("{IP}/32"),
    ] {
        rule.local = local;
        assert!(rule.matches(IP, "service", "TAILSCALE"));
    }
    for local in [
        format!("{IP}-{OLD}"),
        format!("{IP},{OLD}"),
        format!("{IP}/31"),
    ] {
        rule.local = local;
        assert!(!rule.matches(IP, "service", "Tailscale"));
    }
}

#[test]
#[ignore = "requires a live Tailscale adapter and an installed TailnetDesk rule"]
fn installed_rule_read_only() {
    let start = std::time::Instant::now();
    let rule = execute(Operation::Query).unwrap().unwrap();
    eprintln!("COM enumeration took {:?}", start.elapsed());
    let ip = rule.local_ip().unwrap();
    let alias = CliTailscaleClient::new().validate_local_ip(ip).unwrap();
    let exe = listener_path().unwrap();
    let exe = exe.to_string_lossy();
    assert!(rule.removable(ip, &exe, &alias).unwrap());
    for mode in [Removal::Revoke(Some(ip)), Removal::Replace] {
        let mut checked = false;
        remove_checked(&rule, &exe, mode, &mut |op| {
            match op {
                Operation::Remove(owner, Some(original)) => {
                    assert!(original == &rule && owner == rule.owner);
                    native::dry_run_removal(original)?;
                    checked = true;
                }
                Operation::Query if checked => (),
                _ => panic!("unexpected dry-run operation"),
            }
            Ok(None)
        })
        .unwrap();
        assert!(checked);
    }
}

#[test]
fn migrate_gui_rule_even_when_interface_is_unchanged() {
    let exe = listener_path().unwrap();
    assert_eq!(exe, installed_service_path().unwrap());
    assert!(exe.ends_with(r"TailnetDesk\Service\tailnet-desk-svc.exe"));
    let exe = exe.to_string_lossy();
    let mut old = owned(IP, "Tailscale");
    old.program = legacy_listener_path()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(!old.matches(IP, &exe, "Tailscale"));
    let mut current = Some(old.clone());
    apply(IP, &exe, "Tailscale", |op| {
        match op {
            Operation::Query => return Ok(current.clone()),
            Operation::Remove(OWNER, Some(snapshot)) if snapshot == &old => {
                assert!(current.take() == Some(old.clone()));
            }
            Operation::Add(ip, token, alias) => {
                assert!(current.is_none());
                current = Some(Rule {
                    owner: token.into(),
                    program: exe.to_string(),
                    ..owned(ip, alias)
                });
            }
            _ => panic!("unexpected migration step"),
        }
        Ok(None)
    })
    .unwrap();
    assert!(current.unwrap().matches(IP, &exe, "Tailscale"));
    let mut removed = false;
    remove_checked(&old, &exe, Removal::Revoke(Some(IP)), &mut |op| {
        match op {
            Operation::Remove(OWNER, Some(snapshot)) if snapshot == &old => removed = true,
            Operation::Query if removed => (),
            _ => panic!("unexpected revocation step"),
        }
        Ok(None)
    })
    .unwrap();
    assert!(removed);
    for bad in [
        Rule {
            program: format!("{}.bak", old.program),
            ..old.clone()
        },
        Rule {
            remote: "Any".into(),
            ..old.clone()
        },
        Rule {
            owner: "foreign".into(),
            ..old.clone()
        },
        Rule {
            port: "80".into(),
            ..old.clone()
        },
    ] {
        for mode in [Removal::Revoke(Some(IP)), Removal::Replace] {
            assert!(remove_checked(&bad, &exe, mode, &mut |_| panic!(
                "foreign rule reached backend"
            ))
            .is_err());
        }
    }
}

#[test]
fn failed_add_never_removes_a_different_owner() {
    let mut assigned = String::new();
    let result = apply(IP, "app", "Tailscale", |op| match op {
        Operation::Query => Ok(None),
        Operation::Add(_, token, _) => {
            assigned = token.to_owned();
            Err(failure("interrupted"))
        }
        Operation::Remove(token, _) => {
            assert_eq!(token, assigned);
            Err(failure("ownership changed"))
        }
    });
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("rollback could not be verified"));
}

#[test]
fn renamed_alias_is_literal_and_case_insensitive() {
    let mut queries = 0;
    apply(IP, "SERVICE", "Tailscale 2", |op| {
        assert!(matches!(op, Operation::Query));
        queries += 1;
        Ok(Some(owned(IP, "tAiLsCaLe 2")))
    })
    .unwrap();
    assert_eq!(queries, 1);
    for alias in [
        "",
        "Any",
        "Tailscale *",
        "Tailscale ?",
        "Tailscale [1]",
        "Tailscale '",
        "Tailscale \"",
        "Tailscale \0",
        "Tailscale\n2",
        "Tailscale,Ethernet",
    ] {
        assert!(apply(IP, "service", alias, |_| panic!(
            "invalid alias reached backend"
        ))
        .is_err());
        let bad = owned(OLD, alias);
        assert!(apply(IP, "service", "Tailscale 2", |op| {
            assert!(matches!(op, Operation::Query));
            Ok(Some(bad.clone()))
        })
        .is_err());
    }
}

#[test]
fn stale_ip_or_alias_replaced_and_only_the_new_attempt_rolled_back() {
    for initial in [
        None,
        Some(owned(OLD, "Tailscale 2")),
        Some(owned(IP, "Tailscale")),
        Some(owned(OLD, "Tailscale 3")),
        Some(owned(OLD, "회사 터널")),
    ] {
        for fail in [false, true] {
            let mut current = initial.clone();
            let mut removed = Vec::new();
            let mut created = String::new();
            let result = apply(IP, "service", "Tailscale 2", |op| {
                match op {
                    Operation::Query => return Ok(current.clone()),
                    Operation::Add(ip, owner, alias) => {
                        assert!(current.is_none() && created.is_empty());
                        assert_eq!((ip, alias), (IP, "Tailscale 2"));
                        assert_ne!(owner, OWNER);
                        created = owner.to_owned();
                        let mut new = owned(ip, alias);
                        new.owner = created.clone();
                        if fail {
                            new.remote = "Any".into();
                        }
                        current = Some(new);
                    }
                    Operation::Remove(owner, _) => {
                        assert_eq!(current.take().unwrap().owner, owner);
                        removed.push(owner.to_owned());
                    }
                }
                Ok(None)
            });
            assert_eq!(result.is_err(), fail);
            assert!(!created.is_empty());
            let mut expected = Vec::new();
            if initial.is_some() {
                expected.push(OWNER.to_owned());
            }
            if fail {
                expected.push(created);
            }
            assert_eq!(removed, expected);
            assert_eq!(current.is_none(), fail);
        }
    }
}

#[test]
fn restricted_remote_ports_prevent_replacement_and_revocation() {
    for remote_port in ["443", "1024-65535", "80,443", "Any,443", "Any", "*,443"] {
        let mut rule = owned(OLD, "회사 터널");
        rule.remote_port = remote_port.into();
        assert!(!rule.matches(OLD, "service", &rule.alias));
        let mut removals = 0;
        let mut additions = 0;
        let result = apply(IP, "service", "Tailscale 2", |op| {
            match op {
                Operation::Query => return Ok(Some(rule.clone())),
                Operation::Remove(_, _) => removals += 1,
                Operation::Add(..) => additions += 1,
            }
            Ok(None)
        });
        assert!(result.is_err());
        assert_eq!((removals, additions), (0, 0));
        assert!(
            remove_checked(&rule, "service", Removal::Revoke(Some(OLD)), &mut |_| {
                panic!("restricted rule reached removal backend")
            })
            .is_err()
        );
    }
}

#[test]
fn localized_alias_can_be_revoked_offline_only_for_the_saved_ip() {
    let mut rule = owned(OLD, "회사 터널");
    rule.remote_port.clear();
    assert!(remove_checked(
        &rule,
        "service",
        Removal::Revoke(Some(IP)),
        &mut |_| panic!()
    )
    .is_err());
    let mut removed = Vec::new();
    remove_checked(&rule, "service", Removal::Revoke(Some(OLD)), &mut |op| {
        match op {
            Operation::Remove(owner, _) => removed.push(owner.to_owned()),
            Operation::Query => assert_eq!(removed, [OWNER]),
            Operation::Add(..) => panic!(),
        }
        Ok(None)
    })
    .unwrap();
    assert_eq!(removed, [OWNER]);
}

#[test]
fn never_replace_a_rule_with_other_changes() {
    let old = owned(OLD, "Tailscale");
    for rule in [
        Rule {
            owner: OWNER.to_uppercase(),
            ..old.clone()
        },
        Rule {
            owner: format!("{OWNER}0"),
            ..old.clone()
        },
        Rule {
            owner: OWNER.replace('a', "A"),
            ..old.clone()
        },
        Rule {
            owner: "TailnetDesk-v1-ABCDEF0123456789abcdef0123456789".into(),
            ..old.clone()
        },
        Rule {
            program: "foreign".into(),
            ..old.clone()
        },
        Rule {
            local: "127.0.0.1".into(),
            ..old.clone()
        },
        Rule {
            local: "*".into(),
            ..old.clone()
        },
        Rule {
            local: QUAD100_IP.to_string(),
            ..old.clone()
        },
        Rule {
            local: format!("{OLD}/24"),
            ..old.clone()
        },
        Rule {
            remote: "Any".into(),
            ..old.clone()
        },
        Rule {
            port: "41731".into(),
            ..old.clone()
        },
        Rule {
            protocol: 17,
            ..old.clone()
        },
        Rule {
            profile: 4,
            ..old.clone()
        },
        Rule {
            direction: 2,
            ..old.clone()
        },
        Rule {
            action: 0,
            ..old.clone()
        },
        Rule {
            enabled: false,
            ..old.clone()
        },
    ] {
        // The rule is left alone in any case. Only what is said about it differs.
        let refusal = if rule.owner == OWNER {
            failure(FIREWALL_OWN_RULE_CHANGED)
        } else {
            foreign()
        };
        assert!(refusal.to_string().contains("foreign"));
        let is_refused = |answer: Result<(), TailnetError>| {
            assert_eq!(answer.unwrap_err().to_string(), refusal.to_string());
        };
        is_refused(apply(IP, "service", "Tailscale 2", |op| {
            assert!(matches!(op, Operation::Query));
            Ok(Some(rule.clone()))
        }));
        is_refused(remove_checked(
            &rule,
            "service",
            Removal::Revoke(Some(OLD)),
            &mut |_| panic!(),
        ));
        is_refused(
            existing_rule_info_with("service", |_| Ok(Some(rule.clone())), |_| panic!()).map(drop),
        );
        is_refused(rule.local_ip().and_then(|ip| {
            let live = checked_live(&rule, ip, "service", "Tailscale");
            live.map(drop)
        }));
    }
    // This one is whole. It only belongs to another adapter.
    let refusal = checked_live(&old, OLD, "service", "Tailscale 2").unwrap_err();
    assert_eq!(refusal.to_string(), foreign().to_string());
    assert_eq!(
        checked_live(&old, OLD, "service", "Tailscale").unwrap(),
        OLD
    );
}

#[test]
fn offline_removal_requires_saved_ip_and_exact_program_and_scope() {
    let mut rule = owned(OLD, "Tailscale 2");
    rule.local = format!("{OLD}/32");
    rule.remote = "100.64.0.0/255.192.0.0".into();
    for (ip, exe) in [(IP, "service"), (OLD, "foreign")] {
        assert!(remove_checked(&rule, exe, Removal::Revoke(Some(ip)), &mut |_| panic!()).is_err());
    }
    let mut removed = false;
    remove_checked(&rule, "service", Removal::Revoke(Some(OLD)), &mut |op| {
        match op {
            Operation::Remove(token, _) => {
                assert_eq!(token, OWNER);
                removed = true;
            }
            Operation::Query => assert!(removed),
            Operation::Add(..) => panic!(),
        }
        Ok(None)
    })
    .unwrap();
    assert!(removed);
    rule.alias = "Tailscale *".into();
    assert!(remove_checked(
        &rule,
        "service",
        Removal::Revoke(Some(OLD)),
        &mut |_| panic!()
    )
    .is_err());
}

#[test]
fn a_removal_never_begins_late() {
    let rule = owned(OLD, "Tailscale");
    let remove = |waited: Duration| {
        let mut current = Some(rule.clone());
        let started = Instant::now().checked_sub(waited).unwrap();
        let answer = revoke(started, "service", Some(OLD), |op| {
            match op {
                Operation::Query => return Ok(current.clone()),
                Operation::Remove(OWNER, Some(_)) => current = None,
                _ => panic!(),
            }
            Ok(None)
        });
        (answer.map_err(|err| err.to_string()), current.is_none())
    };
    assert_eq!(remove(Duration::ZERO), (Ok(()), true));
    let (late, removed) = remove(PRE_APPLY_BUDGET);
    assert!(late.unwrap_err().contains("timed out before apply"));
    assert!(!removed);
    // There is nothing to change.
    let started = Instant::now().checked_sub(PRE_APPLY_BUDGET).unwrap();
    revoke(started, "service", None, |_| Ok(None)).unwrap();
    // What a change has added itself is always taken back.
    let mut run = in_time(started, |_| Ok(None));
    assert!(run(Operation::Remove(OWNER, None)).is_ok());
}

#[test]
fn a_change_that_still_runs_is_named_and_stops_the_next_one() {
    let lock = Mutex::new(());
    let running = rule_lock(&lock).unwrap();
    let refused = rule_lock(&lock).unwrap_err().to_string();
    assert!(refused.contains(FIREWALL_BUSY), "{refused}");
    drop(running);
    std::thread::scope(|scope| {
        let ended = scope.spawn(|| {
            let _running = rule_lock(&lock).unwrap();
            panic!("a change that ended in a panic");
        });
        assert!(ended.join().is_err());
    });
    assert!(rule_lock(&lock).is_ok());
}

#[test]
fn stale_removal_must_be_confirmed_before_add() {
    let mut removed = false;
    let result = apply(IP, "service", "Tailscale", |op| match op {
        Operation::Query => Ok(Some(owned(OLD, "Tailscale"))),
        Operation::Remove(token, _) => {
            assert_eq!(token, OWNER);
            removed = true;
            Ok(None)
        }
        Operation::Add(..) => panic!(),
    });
    assert!(removed && result.is_err());
}

#[test]
fn existing_rule_ip_requires_independent_tailscale_adapter_evidence() {
    // Missing rule returns Ok(None).
    assert_eq!(
        existing_rule_ip_with("service", |_| Ok(None), |_| panic!("unused")).unwrap(),
        None
    );

    // Owned rule on a Tailscale-named interface is accepted offline.
    assert_eq!(
        existing_rule_ip_with(
            "service",
            |_| Ok(Some(owned(OLD, "Tailscale 2"))),
            |_| Err(TailnetError::TailscaleUnavailable("offline".into())),
        )
        .unwrap(),
        Some(OLD)
    );

    // Owned rule on a non-Tailscale interface (e.g. Ethernet) with no matching adapter
    // MUST be rejected as foreign (never treated as self-authorizing).
    assert!(existing_rule_ip_with(
        "service",
        |_| Ok(Some(owned(OLD, "Ethernet"))),
        |_| Err(TailnetError::TailscaleUnavailable("offline".into())),
    )
    .is_err());

    // Localized alias IS accepted when independent adapter lookup confirms the match.
    assert_eq!(
        existing_rule_ip_with(
            "service",
            |_| Ok(Some(owned(OLD, "회사 터널"))),
            |ip| {
                assert_eq!(ip, OLD);
                Ok("회사 터널".into())
            },
        )
        .unwrap(),
        Some(OLD)
    );

    // Without an adapter to ask, a localized alias proves nothing.
    assert!(existing_rule_ip_with(
        "service",
        |_| Ok(Some(owned(OLD, "회사 터널"))),
        |_| Err(TailnetError::TailscaleUnavailable("offline".into())),
    )
    .is_err());

    // CS-R-001: existing_rule_info_with distinguishes current service exe from legacy GUI exe.
    let svc_exe = listener_path().unwrap().to_string_lossy().into_owned();
    let legacy_exe = legacy_listener_path()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let mut svc_rule = owned(OLD, "Tailscale");
    svc_rule.program = svc_exe.clone();
    let svc_info = existing_rule_info_with(
        &svc_exe,
        |_| Ok(Some(svc_rule.clone())),
        |_| Err(TailnetError::TailscaleUnavailable("offline".into())),
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        svc_info,
        ExistingFirewallRule {
            ip: OLD,
            matches_service_exe: true,
        }
    );
    // The address is on another adapter now, so the rule lets nobody in there. It is still
    // ours and can be removed.
    for (now, matches_service_exe) in [("Tailscale 2", false), ("tailscale", true)] {
        let info =
            existing_rule_info_with(&svc_exe, |_| Ok(Some(svc_rule.clone())), |_| Ok(now.into()));
        let expected = ExistingFirewallRule {
            ip: OLD,
            matches_service_exe,
        };
        assert_eq!(info.unwrap(), Some(expected), "{now}");
    }
    let mut legacy_rule = owned(OLD, "Tailscale");
    legacy_rule.program = legacy_exe;
    let legacy_info = existing_rule_info_with(
        &svc_exe,
        |_| Ok(Some(legacy_rule.clone())),
        |_| Err(TailnetError::TailscaleUnavailable("offline".into())),
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        legacy_info,
        ExistingFirewallRule {
            ip: OLD,
            matches_service_exe: false,
        }
    );
}
