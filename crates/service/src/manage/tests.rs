use super::{
    firewall::{
        is_owned_rule, is_reserved_rule_name, remove_desk_firewall_with, FirewallBackend,
        FirewallRuleInfo, FIREWALL_PORT, FIREWALL_RULE_NAME, LEGACY_FIREWALL_RULE_NAME,
    },
    host_dir::secure_host_directory,
    parse_manage_args,
    policy::{
        enable_service_policy, restore_service_policy, test_legacy_consent, PolicyStore,
        RegKeyKind, RegValue, ALLOW_UAC_VALUE_NAME, PRESENT_VALUE_NAME, PRIOR_VALUE_NAME,
        SAS_VALUE_NAME,
    },
    remove_service_transaction,
    scm::{
        encode_multi_sz, install_service, FailureActionEntry, FailureActionsSnapshot,
        ServiceBackend, ServiceRecord, ServiceSettingsSnapshot, StartType,
    },
    stage::{
        copy_verified_payload, open_verified_payload_with_policy, validate_stage_paths,
        validate_stage_sddl,
    },
    ManageAction, ManageCommand, ManageError, ServicePaths, EXIT_ERROR, EXIT_OK,
    EXIT_REBOOT_REQUIRED,
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
};
use windows::Win32::NetworkManagement::WindowsFirewall::{
    NET_FW_ACTION_ALLOW, NET_FW_ACTION_BLOCK, NET_FW_IP_PROTOCOL_TCP, NET_FW_IP_PROTOCOL_UDP,
    NET_FW_RULE_DIR_IN, NET_FW_RULE_DIR_OUT,
};

struct TempWorkspace(PathBuf);

impl TempWorkspace {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "tnd-manage-test-{label}-{:016x}",
            rand::random::<u64>()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    format!("{:X}", h.finalize())
}

// ---------- 1. CLI parser tests ----------

#[test]
fn cli_parser_accepts_valid_and_rejects_malformed_arguments() {
    let hash_lower = "a".repeat(64);
    let hash_upper = "A".repeat(64);
    let os = |items: &[&str]| -> Vec<OsString> { items.iter().map(OsString::from).collect() };

    assert_eq!(
        parse_manage_args(&os(&["install", "--expected-hash", &hash_lower])).unwrap(),
        ManageCommand {
            action: ManageAction::Install,
            expected_hash: hash_upper.clone(),
            opt_in: false,
        }
    );
    assert_eq!(
        parse_manage_args(&os(&[
            "install",
            "--expected-hash",
            &hash_upper,
            "--opt-in"
        ]))
        .unwrap(),
        ManageCommand {
            action: ManageAction::Install,
            expected_hash: hash_upper.clone(),
            opt_in: true,
        }
    );
    assert_eq!(
        parse_manage_args(&os(&[
            "install",
            "--opt-in",
            "--expected-hash",
            &hash_lower
        ]))
        .unwrap(),
        ManageCommand {
            action: ManageAction::Install,
            expected_hash: hash_upper.clone(),
            opt_in: true,
        }
    );
    assert_eq!(
        parse_manage_args(&os(&["remove", "--expected-hash", &hash_upper])).unwrap(),
        ManageCommand {
            action: ManageAction::Remove,
            expected_hash: hash_upper.clone(),
            opt_in: false,
        }
    );

    let short = "a".repeat(63);
    let non_hex = format!("{}g", "a".repeat(63));
    let invalid_cases: &[&[&str]] = &[
        &[],
        &["Install", "--expected-hash", &hash_upper],
        &["Remove", "--expected-hash", &hash_upper],
        &["repair", "--expected-hash", &hash_upper],
        &["install"],
        &["install", "--expected-hash"],
        &["install", "--expected-hash", &short],
        &["install", "--expected-hash", &non_hex],
        &[
            "install",
            "--expected-hash",
            &hash_upper,
            "--expected-hash",
            &hash_upper,
        ],
        &[
            "install",
            "--expected-hash",
            &hash_upper,
            "--opt-in",
            "--opt-in",
        ],
        &["remove", "--expected-hash", &hash_upper, "--opt-in"],
        &["install", "--expected-hash", &hash_upper, "-OptIn"],
        &["install", "--expected-hash", &hash_upper, "--extra"],
        &["install", "--expected-hash", &hash_upper, ""],
    ];
    for case in invalid_cases {
        assert!(parse_manage_args(&os(case)).is_err(), "accepted {case:?}");
    }
}

#[test]
fn manage_error_exit_codes_map_1072_to_3010() {
    assert_eq!(EXIT_OK, 0);
    assert_eq!(EXIT_ERROR, 1);
    assert_eq!(EXIT_REBOOT_REQUIRED, 3010);
    assert_eq!(ManageError::pending_deletion("busy").exit_code(), 3010);
    assert_eq!(ManageError::failed("other").exit_code(), 1);
}

// ---------- 2. Stage path & SDDL validation tests ----------

#[test]
fn stage_path_validation_requires_direct_program_files_tmp_tnd_child() {
    let pf = Path::new(r"C:\Program Files");
    let valid = Path::new(r"C:\Program Files\nsA1B2.tmp.tnd\tailnet-desk-svc.exe");
    assert_eq!(
        validate_stage_paths(valid, pf).unwrap(),
        PathBuf::from(r"C:\Program Files\nsA1B2.tmp.tnd")
    );
    let valid_case = Path::new(r"c:\program files\NS9999.TMP.TND\TAILNET-DESK-SVC.EXE");
    assert_eq!(
        validate_stage_paths(valid_case, pf).unwrap(),
        PathBuf::from(r"c:\program files\NS9999.TMP.TND")
    );

    let temp_exe = std::env::temp_dir()
        .join("ns1234.tmp.tnd")
        .join("tailnet-desk-svc.exe");
    assert!(validate_stage_paths(&temp_exe, pf).is_err());

    let rejected = [
        r"C:\Program Files\ns1234.tnd\tailnet-desk-svc.exe",
        r"C:\Program Files\.tmp.tnd\tailnet-desk-svc.exe",
        r"C:\Program Files\ns1234.tmp.tnd\other.exe",
        r"C:\Program Files\sub\ns1234.tmp.tnd\tailnet-desk-svc.exe",
        r"C:\Program Files\ns1234.tmp.tnd\sub\tailnet-desk-svc.exe",
        r"C:\Program Files\tailnet-desk-svc.exe",
        r"C:\Program Files\..\Windows\ns1234.tmp.tnd\tailnet-desk-svc.exe",
        r"\\server\share\ns1234.tmp.tnd\tailnet-desk-svc.exe",
        r"ns1234.tmp.tnd\tailnet-desk-svc.exe",
    ];
    for candidate in rejected {
        assert!(
            validate_stage_paths(Path::new(candidate), pf).is_err(),
            "accepted invalid stage path: {candidate}"
        );
    }
}

#[test]
fn stage_sddl_validation_enforces_trusted_owner_and_no_non_admin_write() {
    let ti = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

    // Trusted owners with protected SY/BA DACL pass; untrusted owners fail.
    for (owner, ok) in [
        ("BA", true),
        ("SY", true),
        (ti, true),
        ("BU", false),
        ("WD", false),
        ("S-1-5-21-1000-2000-3000-1001", false),
    ] {
        let sddl = format!("O:{owner}D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
        assert_eq!(
            validate_stage_sddl(&sddl).is_ok(),
            ok,
            "owner decision wrong for {owner}"
        );
    }

    // Real Windows Program Files SDDL (inherited RX for Users/AppContainers + IO CreatorOwner).
    let program_files_sddl = format!(
        "O:{ti}G:{ti}D:PAI\
        (A;OICIIO;GA;;;CO)\
        (A;OICIIO;GA;;;SY)(A;;0x1301bf;;;SY)\
        (A;OICIIO;GA;;;BA)(A;;0x1301bf;;;BA)\
        (A;OICIIO;GXGR;;;BU)(A;;0x1200a9;;;BU)\
        (A;CIIO;GA;;;{ti})(A;;FA;;;{ti})\
        (A;;0x1200a9;;;AC)(A;OICIIO;GXGR;;;AC)\
        (A;;0x1200a9;;;S-1-15-2-2)(A;OICIIO;GXGR;;;S-1-15-2-2)"
    );
    assert!(validate_stage_sddl(&program_files_sddl).is_ok());

    // Inherited child under Program Files created by elevated admin.
    let child_sddl = format!(
        "O:BAG:SYD:AI\
        (A;ID;FA;;;BA)\
        (A;OICIIO;GA;;;CO)\
        (A;OICIID;FA;;;SY)\
        (A;OICIID;FA;;;BA)\
        (A;OICIID;0x1200a9;;;BU)\
        (A;CIID;FA;;;{ti})\
        (D;;FA;;;WD)"
    );
    assert!(validate_stage_sddl(&child_sddl).is_ok());

    // NULL / absent DACL must be rejected.
    assert!(validate_stage_sddl("O:BA").is_err());
    assert!(validate_stage_sddl("O:BAD:NO_ACCESS_CONTROL").is_err());

    // CreatorOwner WITHOUT INHERIT_ONLY_ACE granting write must be rejected.
    assert!(validate_stage_sddl("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;;GA;;;CO)").is_err());

    // Every write/delete/DAC/owner/generic/max-allowed bit granted to non-admins must fail.
    let bad_aces = [
        "(A;;0x00000002;;;BU)", // FILE_WRITE_DATA
        "(A;;0x00000004;;;BU)", // FILE_APPEND_DATA
        "(A;;0x00000010;;;BU)", // FILE_WRITE_EA
        "(A;;0x00000040;;;BU)", // FILE_DELETE_CHILD
        "(A;;0x00000100;;;BU)", // FILE_WRITE_ATTRIBUTES
        "(A;;SD;;;BU)",         // DELETE
        "(A;;WD;;;BU)",         // WRITE_DAC
        "(A;;WO;;;BU)",         // WRITE_OWNER
        "(A;;GW;;;AU)",         // GENERIC_WRITE
        "(A;;GA;;;WD)",         // GENERIC_ALL
        "(A;;0x02000000;;;BU)", // MAXIMUM_ALLOWED
        "(A;OICIIO;FA;;;BU)",   // Inherit-only write for Users
        "(A;;FA;;;S-1-5-21-1000-2000-3000-1001)",
    ];
    for ace in bad_aces {
        let sddl = format!("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA){ace}");
        assert!(
            validate_stage_sddl(&sddl).is_err(),
            "accepted dangerous ACE: {ace}"
        );
    }
}

// ---------- 3. Real payload lock, SHA-256, and host dir owner tests ----------

#[test]
fn payload_lock_blocks_concurrent_writes_and_verifies_sha256() {
    let ws = TempWorkspace::new("payload");
    let src = ws.path().join("tailnet-desk-svc.exe");
    let dst = ws.path().join("installed.exe");
    let data = b"tailnet-desk-native-service-fixture-bytes";
    fs::write(&src, data).unwrap();
    let expected = sha256_hex(data);

    let mut locked =
        open_verified_payload_with_policy(&src, &expected.to_lowercase(), false).unwrap();
    // Concurrent write or delete must be rejected while handle is held.
    assert!(OpenOptions::new().write(true).open(&src).is_err());
    assert!(fs::remove_file(&src).is_err());

    copy_verified_payload(&mut locked, &dst).unwrap();
    assert_eq!(fs::read(&dst).unwrap(), data);
    // create_new refuses overwrite of an existing target.
    assert!(copy_verified_payload(&mut locked, &dst).is_err());
    drop(locked);

    // Once released, write access works again.
    assert!(OpenOptions::new().write(true).open(&src).is_ok());

    // Hash mismatch rejected.
    let bad = "0".repeat(64);
    assert!(open_verified_payload_with_policy(&src, &bad, false).is_err());

    // Empty file rejected.
    let empty = ws.path().join("empty.exe");
    fs::write(&empty, b"").unwrap();
    assert!(open_verified_payload_with_policy(&empty, &sha256_hex(b""), false).is_err());

    // Directory rejected.
    let dir = ws.path().join("subdir");
    fs::create_dir(&dir).unwrap();
    assert!(open_verified_payload_with_policy(&dir, &expected, false).is_err());
}

#[test]
fn host_dir_rejects_non_admin_owner_when_unprivileged() {
    if crate::desktop::is_elevated_admin_or_system() {
        return;
    }
    let ws = TempWorkspace::new("hostdir");
    let target = ws.path().join("TailnetDesk");
    fs::create_dir(&target).unwrap();
    let err = secure_host_directory(&target).unwrap_err();
    assert!(
        err.to_string().contains("Untrusted host storage owner"),
        "unexpected error: {err}"
    );
}

// ---------- 4. Registry policy & consent tests ----------

#[derive(Default)]
struct MockPolicyStore {
    policy_exists: bool,
    policy: BTreeMap<String, RegValue>,
    state_exists: bool,
    state: BTreeMap<String, RegValue>,
    fail_policy_write: bool,
}

impl MockPolicyStore {
    fn new() -> Self {
        Self {
            policy_exists: true,
            ..Self::default()
        }
    }
}

impl PolicyStore for MockPolicyStore {
    fn key_exists(&self, key: RegKeyKind) -> Result<bool, ManageError> {
        Ok(match key {
            RegKeyKind::Policy => self.policy_exists,
            RegKeyKind::InstallState => self.state_exists,
        })
    }

    fn ensure_key(&mut self, key: RegKeyKind) -> Result<(), ManageError> {
        match key {
            RegKeyKind::Policy => self.policy_exists = true,
            RegKeyKind::InstallState => self.state_exists = true,
        }
        Ok(())
    }

    fn delete_key(&mut self, key: RegKeyKind) -> Result<(), ManageError> {
        match key {
            RegKeyKind::Policy => {
                self.policy_exists = false;
                self.policy.clear();
            }
            RegKeyKind::InstallState => {
                self.state_exists = false;
                self.state.clear();
            }
        }
        Ok(())
    }

    fn get_value(&self, key: RegKeyKind, name: &str) -> Result<Option<RegValue>, ManageError> {
        let map = match key {
            RegKeyKind::Policy if self.policy_exists => &self.policy,
            RegKeyKind::InstallState if self.state_exists => &self.state,
            _ => return Ok(None),
        };
        Ok(map.get(name).cloned())
    }

    fn set_dword(&mut self, key: RegKeyKind, name: &str, value: u32) -> Result<(), ManageError> {
        match key {
            RegKeyKind::Policy => {
                if self.fail_policy_write {
                    return Err(ManageError::failed("Simulated policy write error"));
                }
                self.policy_exists = true;
                self.policy.insert(name.to_owned(), RegValue::Dword(value));
            }
            RegKeyKind::InstallState => {
                self.state_exists = true;
                self.state.insert(name.to_owned(), RegValue::Dword(value));
            }
        }
        Ok(())
    }

    fn delete_value(&mut self, key: RegKeyKind, name: &str) -> Result<(), ManageError> {
        match key {
            RegKeyKind::Policy => {
                self.policy.remove(name);
            }
            RegKeyKind::InstallState => {
                self.state.remove(name);
            }
        }
        Ok(())
    }
}

#[test]
fn policy_opt_in_roundtrip_idempotency_and_validation() {
    for prior in [None, Some(0u32), Some(1), Some(2), Some(3)] {
        let mut store = MockPolicyStore::new();
        if let Some(v) = prior {
            store
                .policy
                .insert(SAS_VALUE_NAME.into(), RegValue::Dword(v));
        }
        enable_service_policy(&mut store).unwrap();
        // Second call must be idempotent.
        enable_service_policy(&mut store).unwrap();
        assert_eq!(
            store.state.get(ALLOW_UAC_VALUE_NAME),
            Some(&RegValue::Dword(1))
        );
        assert_eq!(
            store.policy.get(SAS_VALUE_NAME),
            Some(&RegValue::Dword(prior.unwrap_or(0) | 1))
        );
        restore_service_policy(&mut store).unwrap();
        assert!(!store.state_exists);
        assert_eq!(
            store.policy.get(SAS_VALUE_NAME).cloned(),
            prior.map(RegValue::Dword)
        );
    }

    // Invalid value and invalid kind fail closed.
    let mut bad_val = MockPolicyStore::new();
    bad_val
        .policy
        .insert(SAS_VALUE_NAME.into(), RegValue::Dword(4));
    assert!(enable_service_policy(&mut bad_val)
        .unwrap_err()
        .to_string()
        .contains("Unknown policy value"));

    let mut bad_kind = MockPolicyStore::new();
    bad_kind
        .policy
        .insert(SAS_VALUE_NAME.into(), RegValue::Other);
    assert!(enable_service_policy(&mut bad_kind)
        .unwrap_err()
        .to_string()
        .contains("Unknown policy type"));
}

#[test]
fn policy_legacy_consent_uac_preservation_rollback_and_tamper_detection() {
    // Admin SAS alone is not application consent.
    let mut store = MockPolicyStore::new();
    store
        .policy
        .insert(SAS_VALUE_NAME.into(), RegValue::Dword(1));
    assert!(!test_legacy_consent(&store).unwrap());

    // Explicit opt-out survives updates.
    store.state_exists = true;
    store
        .state
        .insert(PRESENT_VALUE_NAME.into(), RegValue::Dword(1));
    store
        .state
        .insert(PRIOR_VALUE_NAME.into(), RegValue::Dword(0));
    store
        .state
        .insert(ALLOW_UAC_VALUE_NAME.into(), RegValue::Dword(0));
    assert!(!test_legacy_consent(&store).unwrap());

    // Externally changed policy does not trigger legacy migration.
    store.state.remove(ALLOW_UAC_VALUE_NAME);
    store
        .state
        .insert(PRIOR_VALUE_NAME.into(), RegValue::Dword(2));
    assert!(!test_legacy_consent(&store).unwrap());

    // Genuine legacy opt-in triggers one-shot migration and restores cleanly.
    store
        .state
        .insert(PRIOR_VALUE_NAME.into(), RegValue::Dword(0));
    assert!(test_legacy_consent(&store).unwrap());
    enable_service_policy(&mut store).unwrap();
    assert_eq!(
        store.state.get(ALLOW_UAC_VALUE_NAME),
        Some(&RegValue::Dword(1))
    );
    assert!(!test_legacy_consent(&store).unwrap());
    restore_service_policy(&mut store).unwrap();
    assert_eq!(store.policy.get(SAS_VALUE_NAME), Some(&RegValue::Dword(0)));
    assert!(!store.state_exists);

    // Existing AllowUacControl-only marker (from app Settings toggle) preserves explicit value.
    for explicit_uac in [0u32, 1] {
        let mut s = MockPolicyStore::new();
        s.policy.insert(SAS_VALUE_NAME.into(), RegValue::Dword(0));
        s.state_exists = true;
        s.state
            .insert(ALLOW_UAC_VALUE_NAME.into(), RegValue::Dword(explicit_uac));
        enable_service_policy(&mut s).unwrap();
        assert_eq!(s.policy.get(SAS_VALUE_NAME), Some(&RegValue::Dword(1)));
        assert_eq!(
            s.state.get(ALLOW_UAC_VALUE_NAME),
            Some(&RegValue::Dword(explicit_uac))
        );
        assert_eq!(s.state.get(PRIOR_VALUE_NAME), Some(&RegValue::Dword(0)));
        assert_eq!(s.state.get(PRESENT_VALUE_NAME), Some(&RegValue::Dword(1)));
        restore_service_policy(&mut s).unwrap();
        assert!(!s.state_exists);
        assert_eq!(s.policy.get(SAS_VALUE_NAME), Some(&RegValue::Dword(0)));
    }

    // Failed SAS write against existing AllowUacControl-only marker rolls back only Present/Prior.
    let mut partial = MockPolicyStore::new();
    partial
        .policy
        .insert(SAS_VALUE_NAME.into(), RegValue::Dword(0));
    partial.state_exists = true;
    partial
        .state
        .insert(ALLOW_UAC_VALUE_NAME.into(), RegValue::Dword(0));
    partial.fail_policy_write = true;
    assert!(enable_service_policy(&mut partial).is_err());
    assert!(partial.state_exists);
    assert_eq!(
        partial.state.get(ALLOW_UAC_VALUE_NAME),
        Some(&RegValue::Dword(0))
    );
    assert!(!partial.state.contains_key(PRIOR_VALUE_NAME));
    assert!(!partial.state.contains_key(PRESENT_VALUE_NAME));

    // Failed SAS write without pre-existing InstallState deletes the newly created marker.
    let mut fresh_fail = MockPolicyStore::new();
    fresh_fail
        .policy
        .insert(SAS_VALUE_NAME.into(), RegValue::Dword(0));
    fresh_fail.fail_policy_write = true;
    assert!(enable_service_policy(&mut fresh_fail).is_err());
    assert!(!fresh_fail.state_exists);

    // Real external tampering with existing Present/Prior marker throws.
    let mut tampered = MockPolicyStore::new();
    tampered
        .policy
        .insert(SAS_VALUE_NAME.into(), RegValue::Dword(0));
    tampered.state_exists = true;
    tampered
        .state
        .insert(PRESENT_VALUE_NAME.into(), RegValue::Dword(1));
    tampered
        .state
        .insert(PRIOR_VALUE_NAME.into(), RegValue::Dword(0));
    assert!(enable_service_policy(&mut tampered)
        .unwrap_err()
        .to_string()
        .contains("Policy changed externally"));

    // External admin change after opt-in is preserved on restore.
    let mut admin_override = MockPolicyStore::new();
    admin_override
        .policy
        .insert(SAS_VALUE_NAME.into(), RegValue::Dword(0));
    enable_service_policy(&mut admin_override).unwrap();
    admin_override
        .policy
        .insert(SAS_VALUE_NAME.into(), RegValue::Dword(3));
    restore_service_policy(&mut admin_override).unwrap();
    assert!(!admin_override.state_exists);
    assert_eq!(
        admin_override.policy.get(SAS_VALUE_NAME),
        Some(&RegValue::Dword(3))
    );

    // AllowUacControl-only marker (no Present/Prior) does not touch admin SAS on restore.
    let mut uac_only = MockPolicyStore::new();
    uac_only
        .policy
        .insert(SAS_VALUE_NAME.into(), RegValue::Dword(1));
    uac_only.state_exists = true;
    uac_only
        .state
        .insert(ALLOW_UAC_VALUE_NAME.into(), RegValue::Dword(0));
    restore_service_policy(&mut uac_only).unwrap();
    assert!(!uac_only.state_exists);
    assert_eq!(
        uac_only.policy.get(SAS_VALUE_NAME),
        Some(&RegValue::Dword(1))
    );
}

// ---------- 5. Firewall ownership & removal tests ----------

struct MockFirewallBackend {
    rules: Vec<FirewallRuleInfo>,
    removed: Vec<String>,
    sticky: bool,
}

impl FirewallBackend for MockFirewallBackend {
    fn list_matching_rules(&mut self) -> Result<Vec<FirewallRuleInfo>, ManageError> {
        Ok(self.rules.clone())
    }

    fn remove_rule(&mut self, name: &str) -> Result<(), ManageError> {
        self.removed.push(name.to_owned());
        if !self.sticky {
            self.rules.retain(|r| r.name != name);
        }
        Ok(())
    }
}

fn owned_rule(program: &str) -> FirewallRuleInfo {
    FirewallRuleInfo {
        name: FIREWALL_RULE_NAME.into(),
        description: format!("TailnetDesk-v1-{}", "a".repeat(32)),
        application_name: program.into(),
        direction: NET_FW_RULE_DIR_IN.0,
        action: NET_FW_ACTION_ALLOW.0,
        protocol: NET_FW_IP_PROTOCOL_TCP.0,
        local_ports: FIREWALL_PORT.into(),
        remote_ports: "*".into(),
        remote_addresses: "100.64.0.0/10".into(),
    }
}

#[test]
fn firewall_ownership_predicates_and_removal_verification() {
    let svc_exe = r"C:\Program Files\TailnetDesk\Service\tailnet-desk-svc.exe";
    let app_exe = r"C:\Program Files\TailnetDesk\tailnet-desk.exe";
    let allowed = [svc_exe, app_exe];

    assert!(is_reserved_rule_name(FIREWALL_RULE_NAME));
    assert!(is_reserved_rule_name(LEGACY_FIREWALL_RULE_NAME));
    assert!(is_reserved_rule_name("tailnetdesk-remote-in"));
    assert!(!is_reserved_rule_name("OtherRule"));

    // Absent rule succeeds silently.
    let mut absent = MockFirewallBackend {
        rules: vec![],
        removed: vec![],
        sticky: false,
    };
    remove_desk_firewall_with(&mut absent, &allowed).unwrap();
    assert!(absent.removed.is_empty());

    // Owned svc & legacy exe, CIDR & mask, "*" & "" remote_ports all pass.
    for program in [svc_exe, app_exe, &svc_exe.to_uppercase()] {
        for remote in ["100.64.0.0/10", "100.64.0.0/255.192.0.0"] {
            for rport in ["*", ""] {
                let mut rule = owned_rule(program);
                rule.remote_addresses = remote.into();
                rule.remote_ports = rport.into();
                assert!(is_owned_rule(&rule, &allowed));
                let mut backend = MockFirewallBackend {
                    rules: vec![rule],
                    removed: vec![],
                    sticky: false,
                };
                remove_desk_firewall_with(&mut backend, &allowed).unwrap();
                assert_eq!(backend.removed, vec![FIREWALL_RULE_NAME]);
            }
        }
    }

    // Foreign mutations must all be preserved.
    let foreign_cases: Vec<FirewallRuleInfo> = vec![
        {
            let mut r = owned_rule(svc_exe);
            r.application_name = r"C:\Program Files\TailnetDesk\other.exe".into();
            r
        },
        {
            let mut r = owned_rule(svc_exe);
            r.local_ports = "41731".into();
            r
        },
        {
            let mut r = owned_rule(svc_exe);
            r.remote_ports = "80".into();
            r
        },
        {
            let mut r = owned_rule(svc_exe);
            r.remote_addresses = "*".into();
            r
        },
        {
            let mut r = owned_rule(svc_exe);
            r.direction = NET_FW_RULE_DIR_OUT.0;
            r
        },
        {
            let mut r = owned_rule(svc_exe);
            r.action = NET_FW_ACTION_BLOCK.0;
            r
        },
        {
            let mut r = owned_rule(svc_exe);
            r.protocol = NET_FW_IP_PROTOCOL_UDP.0;
            r
        },
        {
            let mut r = owned_rule(svc_exe);
            r.description = format!("TailnetDesk-v1-{}", "A".repeat(32));
            r
        },
        {
            let mut r = owned_rule(svc_exe);
            r.description = "foreign".into();
            r
        },
        {
            let mut r = owned_rule(svc_exe);
            r.name = LEGACY_FIREWALL_RULE_NAME.into();
            r
        },
        {
            let mut r = owned_rule(svc_exe);
            r.name = "tailnetdesk-remote-in".into();
            r
        },
    ];

    for bad in foreign_cases {
        let mut backend = MockFirewallBackend {
            rules: vec![bad],
            removed: vec![],
            sticky: false,
        };
        let err = remove_desk_firewall_with(&mut backend, &allowed).unwrap_err();
        assert!(err.to_string().starts_with("Ambiguous"));
        assert!(backend.removed.is_empty());
    }

    // Duplicate rules must be rejected without removing either.
    let mut dup = MockFirewallBackend {
        rules: vec![owned_rule(svc_exe), owned_rule(app_exe)],
        removed: vec![],
        sticky: false,
    };
    assert!(remove_desk_firewall_with(&mut dup, &allowed)
        .unwrap_err()
        .to_string()
        .starts_with("Ambiguous"));
    assert!(dup.removed.is_empty());

    // Post-remove verification detects a sticky rule.
    let mut sticky = MockFirewallBackend {
        rules: vec![owned_rule(svc_exe)],
        removed: vec![],
        sticky: true,
    };
    assert!(remove_desk_firewall_with(&mut sticky, &allowed)
        .unwrap_err()
        .to_string()
        .contains("still present"));
}

// ---------- 6. SCM install, 12 upgrade rollback scenarios, 3010, and uninstall tests ----------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Snapshot,
    Copy,
    Privs,
    Failure,
    Start,
    Empty,
    Stopped,
    Success,
    Mode,
    Settings,
    Both,
    Restart,
    PendingDeleteOnStop,
    PendingDeleteOnRestore,
}

struct MockScmBackend {
    scenario: Scenario,
    exe_path: PathBuf,
    calls: Vec<String>,
    privs: Vec<u16>,
    actions: Vec<FailureActionEntry>,
    original_actions: Vec<FailureActionEntry>,
    start_type: StartType,
    created: bool,
    deleted: bool,
    record: Option<ServiceRecord>,
}

impl MockScmBackend {
    fn new(scenario: Scenario, exe_path: PathBuf, empty_actions: bool) -> Self {
        let original_actions = if empty_actions {
            vec![]
        } else {
            vec![FailureActionEntry {
                action_type: 1,
                delay_ms: 1000,
            }]
        };
        Self {
            scenario,
            exe_path,
            calls: Vec::new(),
            privs: encode_multi_sz(&["OldPriv"]),
            actions: original_actions.clone(),
            original_actions,
            start_type: StartType::Demand,
            created: false,
            deleted: false,
            record: None,
        }
    }
}

impl ServiceBackend for MockScmBackend {
    fn query_service_record(
        &mut self,
        _expected_image: &str,
    ) -> Result<Option<ServiceRecord>, ManageError> {
        self.calls.push("query".into());
        Ok(self.record.clone())
    }

    fn save_service_settings(&mut self) -> Result<ServiceSettingsSnapshot, ManageError> {
        self.calls.push("snapshot".into());
        if self.scenario == Scenario::Snapshot {
            return Err(ManageError::failed("Simulated snapshot failure"));
        }
        Ok(ServiceSettingsSnapshot {
            required_privileges: self.privs.clone(),
            failure_actions: FailureActionsSnapshot {
                reset_period: 3600,
                reboot_msg: None,
                command: None,
                actions: self.actions.clone(),
            },
        })
    }

    fn restore_service_settings(
        &mut self,
        snapshot: &ServiceSettingsSnapshot,
        restore_privileges: bool,
        restore_actions: bool,
    ) -> Result<(), ManageError> {
        self.calls.push("restore".into());
        if self.scenario == Scenario::PendingDeleteOnRestore {
            return Err(ManageError::pending_deletion("restore"));
        }
        if matches!(self.scenario, Scenario::Settings | Scenario::Both) {
            return Err(ManageError::failed("Simulated settings failure"));
        }
        if restore_privileges {
            self.privs = snapshot.required_privileges.clone();
        }
        if restore_actions {
            self.actions = snapshot.failure_actions.actions.clone();
        }
        Ok(())
    }

    fn create_service(&mut self, _image_path: &str) -> Result<(), ManageError> {
        self.calls.push("create".into());
        self.created = true;
        Ok(())
    }

    fn set_start_type(&mut self, start_type: StartType) -> Result<(), ManageError> {
        let label = match start_type {
            StartType::Auto => "Automatic",
            StartType::Demand => "Manual",
            StartType::Disabled => "Disabled",
            StartType::Other(_) => "Other",
        };
        self.calls.push(label.into());
        if start_type == StartType::Demand
            && matches!(self.scenario, Scenario::Mode | Scenario::Both)
        {
            return Err(ManageError::failed("Simulated startup type failure"));
        }
        self.start_type = start_type;
        Ok(())
    }

    fn set_required_privileges(&mut self, privileges: &[&str]) -> Result<(), ManageError> {
        self.calls.push("privs".into());
        self.privs = encode_multi_sz(privileges);
        if self.scenario == Scenario::Privs {
            return Err(ManageError::failed("Simulated configuration failure"));
        }
        Ok(())
    }

    fn set_failure_actions(
        &mut self,
        _reset_period: u32,
        actions: &[FailureActionEntry],
    ) -> Result<(), ManageError> {
        self.calls.push("failure".into());
        self.actions = actions.to_vec();
        if self.scenario == Scenario::Failure {
            return Err(ManageError::failed("Simulated configuration failure"));
        }
        Ok(())
    }

    fn stop_service(&mut self) -> Result<(), ManageError> {
        self.calls.push("stop".into());
        if self.scenario == Scenario::PendingDeleteOnStop {
            return Err(ManageError::pending_deletion("stop"));
        }
        Ok(())
    }

    fn start_service(&mut self) -> Result<(), ManageError> {
        self.calls.push("start".into());
        let content = fs::read_to_string(&self.exe_path).unwrap_or_default();
        if content == "old"
            && (self.privs != encode_multi_sz(&["OldPriv"])
                || self.actions != self.original_actions)
        {
            return Err(ManageError::failed(
                "Restarted before configuration restore",
            ));
        }
        if self.scenario == Scenario::Start && content == "new" {
            return Err(ManageError::failed("Simulated start failure"));
        }
        if self.scenario == Scenario::Restart && content == "old" {
            return Err(ManageError::failed("Simulated restart failure"));
        }
        Ok(())
    }

    fn delete_service(&mut self) -> Result<(), ManageError> {
        self.calls.push("delete".into());
        self.deleted = true;
        Ok(())
    }
}

#[test]
fn upgrade_rollback_covers_all_twelve_scenarios_from_legacy_suite() {
    let all = [
        Scenario::Snapshot,
        Scenario::Copy,
        Scenario::Privs,
        Scenario::Failure,
        Scenario::Start,
        Scenario::Empty,
        Scenario::Stopped,
        Scenario::Success,
        Scenario::Mode,
        Scenario::Settings,
        Scenario::Both,
        Scenario::Restart,
    ];

    for scenario in all {
        let ws = TempWorkspace::new("rollback");
        let pf = ws.path().join("pf");
        let pd = ws.path().join("pd");
        fs::create_dir_all(&pf).unwrap();
        fs::create_dir_all(&pd).unwrap();
        let paths = ServicePaths::from_roots(pf, pd);
        fs::create_dir_all(&paths.service_dir).unwrap();
        fs::write(&paths.exe, b"old").unwrap();

        let previous = ServiceRecord {
            binary_path: paths.service_image_path(),
            start_name: "LocalSystem".into(),
            start_type: StartType::Demand,
            was_running: scenario != Scenario::Stopped,
        };
        let mut backend =
            MockScmBackend::new(scenario, paths.exe.clone(), scenario == Scenario::Empty);
        let mut policy = MockPolicyStore::new();
        policy
            .policy
            .insert(SAS_VALUE_NAME.into(), RegValue::Dword(0));
        let rollback_case = matches!(
            scenario,
            Scenario::Mode | Scenario::Settings | Scenario::Both | Scenario::Restart
        );
        let opt_in = matches!(scenario, Scenario::Empty | Scenario::Stopped) || rollback_case;
        if opt_in {
            policy.fail_policy_write = true;
        }

        let res = install_service(
            &mut backend,
            &mut policy,
            &paths,
            Some(&previous),
            opt_in,
            |dest| {
                if scenario == Scenario::Copy {
                    return Err(ManageError::failed("Simulated copy failure"));
                }
                fs::write(dest, b"new").map_err(|e| ManageError::failed(format!("copy error: {e}")))
            },
        );

        let expected_content = if scenario == Scenario::Success {
            "new"
        } else {
            "old"
        };
        assert_eq!(res.is_err(), expected_content == "old");
        assert_eq!(fs::read_to_string(&paths.exe).unwrap(), expected_content);
        assert!(!paths.backup.exists());
        assert_eq!(backend.calls[0], "snapshot");
        assert!(!backend.created);
        assert!(!backend.deleted);

        let message = res
            .as_ref()
            .err()
            .map_or_else(String::new, ToString::to_string);

        if scenario == Scenario::Snapshot {
            assert_eq!(backend.calls, vec!["snapshot"]);
        } else if rollback_case {
            let mut expected_calls = vec![
                "snapshot",
                "stop",
                "Automatic",
                "privs",
                "failure",
                "start",
                "stop",
                "Manual",
                "restore",
            ];
            if matches!(scenario, Scenario::Settings | Scenario::Both) {
                assert!(
                    message.contains("Simulated settings failure")
                        && message.contains("Automatic restart withheld"),
                    "missing settings withhold message: {message}"
                );
            } else {
                expected_calls.push("start");
                assert_eq!(backend.privs, encode_multi_sz(&["OldPriv"]));
                assert_eq!(backend.actions, backend.original_actions);
            }
            assert_eq!(backend.calls, expected_calls);
            assert!(message.contains("Simulated policy write error"));
            assert!(message.contains("Rollback incomplete"));
            if matches!(scenario, Scenario::Mode | Scenario::Both) {
                assert!(message.contains("Simulated startup type failure"));
            }
            if scenario == Scenario::Restart {
                assert!(message.contains("Simulated restart failure"));
            }
        } else if res.is_err() {
            let expected_last = if previous.was_running {
                "start"
            } else {
                "restore"
            };
            assert_eq!(backend.calls.last().unwrap(), expected_last);
            assert!(backend.calls.contains(&"Manual".to_owned()));
            assert_eq!(backend.privs, encode_multi_sz(&["OldPriv"]));
            assert_eq!(backend.actions, backend.original_actions);
        } else {
            assert_eq!(backend.calls.last().unwrap(), "start");
            assert_ne!(backend.privs, encode_multi_sz(&["OldPriv"]));
            assert_eq!(backend.actions.len(), 3);
        }
    }
}

#[test]
fn fresh_install_success_and_failure_rollback_and_prechecks() {
    // Fresh install success (with opt-in).
    let ws = TempWorkspace::new("fresh");
    let pf = ws.path().join("pf");
    let pd = ws.path().join("pd");
    fs::create_dir_all(&pf).unwrap();
    fs::create_dir_all(&pd).unwrap();
    let paths = ServicePaths::from_roots(pf, pd);

    let mut backend = MockScmBackend::new(Scenario::Success, paths.exe.clone(), true);
    let mut policy = MockPolicyStore::new();
    policy
        .policy
        .insert(SAS_VALUE_NAME.into(), RegValue::Dword(0));

    install_service(&mut backend, &mut policy, &paths, None, true, |dest| {
        fs::write(dest, b"new").map_err(|e| ManageError::failed(e.to_string()))
    })
    .unwrap();
    assert!(backend.created && !backend.deleted);
    assert_eq!(fs::read_to_string(&paths.exe).unwrap(), "new");
    assert_eq!(policy.policy.get(SAS_VALUE_NAME), Some(&RegValue::Dword(1)));
    assert_eq!(
        policy.state.get(ALLOW_UAC_VALUE_NAME),
        Some(&RegValue::Dword(1))
    );

    // Fresh install failure rolls back created service and binary.
    let ws2 = TempWorkspace::new("fresh-fail");
    let pf2 = ws2.path().join("pf");
    let pd2 = ws2.path().join("pd");
    fs::create_dir_all(&pf2).unwrap();
    fs::create_dir_all(&pd2).unwrap();
    let paths2 = ServicePaths::from_roots(pf2, pd2);

    let mut backend2 = MockScmBackend::new(Scenario::Start, paths2.exe.clone(), true);
    let mut policy2 = MockPolicyStore::new();
    let err = install_service(&mut backend2, &mut policy2, &paths2, None, false, |dest| {
        fs::write(dest, b"new").map_err(|e| ManageError::failed(e.to_string()))
    })
    .unwrap_err();
    assert!(err.to_string().contains("Simulated start failure"));
    assert!(backend2.created && backend2.deleted);
    assert!(!paths2.exe.exists());
    assert_eq!(
        backend2.calls,
        vec!["create", "privs", "failure", "start", "stop", "delete"]
    );

    // Precheck: previous service without existing binary fails cleanly.
    let prev = ServiceRecord {
        binary_path: paths2.service_image_path(),
        start_name: "LocalSystem".into(),
        start_type: StartType::Auto,
        was_running: true,
    };
    let mut backend3 = MockScmBackend::new(Scenario::Success, paths2.exe.clone(), false);
    assert!(install_service(
        &mut backend3,
        &mut policy2,
        &paths2,
        Some(&prev),
        false,
        |_| Ok(())
    )
    .unwrap_err()
    .to_string()
    .contains("Missing previous service binary"));
    assert!(backend3.calls.is_empty());

    // Precheck: leftover .previous recovery backup fails cleanly.
    fs::create_dir_all(&paths2.service_dir).unwrap();
    fs::write(&paths2.exe, b"old").unwrap();
    fs::write(&paths2.backup, b"stale").unwrap();
    assert!(install_service(
        &mut backend3,
        &mut policy2,
        &paths2,
        Some(&prev),
        false,
        |_| Ok(())
    )
    .unwrap_err()
    .to_string()
    .contains("recovery backup"));
    assert!(backend3.calls.is_empty());
}

#[test]
fn pending_deletion_1072_propagates_to_exit_3010_across_rollback() {
    let ws = TempWorkspace::new("pending");
    let pf = ws.path().join("pf");
    let pd = ws.path().join("pd");
    fs::create_dir_all(&pf).unwrap();
    fs::create_dir_all(&pd).unwrap();
    let paths = ServicePaths::from_roots(pf, pd);
    fs::create_dir_all(&paths.service_dir).unwrap();
    fs::write(&paths.exe, b"old").unwrap();

    let prev = ServiceRecord {
        binary_path: paths.service_image_path(),
        start_name: "LocalSystem".into(),
        start_type: StartType::Auto,
        was_running: true,
    };

    // Pending deletion during stop maps to 3010.
    let mut b1 = MockScmBackend::new(Scenario::PendingDeleteOnStop, paths.exe.clone(), false);
    let mut p1 = MockPolicyStore::new();
    let err1 =
        install_service(&mut b1, &mut p1, &paths, Some(&prev), false, |_| Ok(())).unwrap_err();
    assert_eq!(err1.exit_code(), EXIT_REBOOT_REQUIRED);

    // Pending deletion during rollback restore also maps to 3010.
    let mut b2 = MockScmBackend::new(Scenario::PendingDeleteOnRestore, paths.exe.clone(), false);
    let mut p2 = MockPolicyStore::new();
    p2.policy.insert(SAS_VALUE_NAME.into(), RegValue::Dword(0));
    p2.fail_policy_write = true;
    let err2 = install_service(&mut b2, &mut p2, &paths, Some(&prev), true, |dest| {
        fs::write(dest, b"new").map_err(|e| ManageError::failed(e.to_string()))
    })
    .unwrap_err();
    assert_eq!(err2.exit_code(), EXIT_REBOOT_REQUIRED);
    assert_eq!(fs::read_to_string(&paths.exe).unwrap(), "old");
}

#[test]
fn uninstall_cleans_service_policy_firewall_and_empty_dirs_only() {
    let ws = TempWorkspace::new("uninstall");
    let pf = ws.path().join("pf");
    let pd = ws.path().join("pd");
    fs::create_dir_all(&pf).unwrap();
    fs::create_dir_all(&pd).unwrap();
    let paths = ServicePaths::from_roots(pf, pd);
    fs::create_dir_all(&paths.service_dir).unwrap();
    fs::write(&paths.exe, b"svc").unwrap();
    fs::write(&paths.backup, b"bak").unwrap();

    let mut scm = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    scm.record = Some(ServiceRecord {
        binary_path: paths.service_image_path(),
        start_name: "LocalSystem".into(),
        start_type: StartType::Auto,
        was_running: true,
    });
    let mut policy = MockPolicyStore::new();
    policy
        .policy
        .insert(SAS_VALUE_NAME.into(), RegValue::Dword(0));
    enable_service_policy(&mut policy).unwrap();
    let mut fw = MockFirewallBackend {
        rules: vec![owned_rule(&paths.exe.to_string_lossy())],
        removed: vec![],
        sticky: false,
    };

    remove_service_transaction(&mut scm, &mut policy, &mut fw, &paths).unwrap();
    assert_eq!(scm.calls, vec!["query", "stop", "delete"]);
    assert!(!policy.state_exists);
    assert_eq!(policy.policy.get(SAS_VALUE_NAME), Some(&RegValue::Dword(0)));
    assert_eq!(fw.removed, vec![FIREWALL_RULE_NAME]);
    assert!(!paths.exe.exists());
    assert!(!paths.backup.exists());
    assert!(!paths.service_dir.exists());
    assert!(!paths.base.exists());

    // When service is already absent and base dir has another file, base dir is preserved.
    fs::create_dir_all(&paths.service_dir).unwrap();
    let user_file = paths.base.join("keep.txt");
    fs::write(&user_file, b"keep").unwrap();
    let mut scm2 = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    let mut fw2 = MockFirewallBackend {
        rules: vec![],
        removed: vec![],
        sticky: false,
    };
    remove_service_transaction(&mut scm2, &mut policy, &mut fw2, &paths).unwrap();
    assert_eq!(scm2.calls, vec!["query"]);
    assert!(!paths.service_dir.exists());
    assert!(paths.base.exists());
    assert!(user_file.exists());
}
