use super::{
    delete_app_data,
    firewall::{
        is_owned_rule, is_reserved_rule_name, remove_desk_firewall_with, FirewallBackend,
        FirewallRuleInfo, FIREWALL_PORT, FIREWALL_RULE_NAME, LEGACY_FIREWALL_RULE_NAME,
    },
    host_dir::secure_host_directory,
    install_transaction_with, parse_manage_args,
    policy::{
        enable_service_policy, keep_legacy_consent, restore_service_policy, test_legacy_consent,
        PolicyStore, RegKeyKind, RegValue, ALLOW_UAC_VALUE_NAME, PRESENT_VALUE_NAME,
        PRIOR_VALUE_NAME, SAS_VALUE_NAME,
    },
    prepare::{
        acquire_install_lock, acquire_private_lock, classify_lock_holders, encode_install_diag,
        encode_install_diag_string, normalize_win32_path, prepare_transaction_with,
        prepare_transaction_with_resume_wait, probe_file_delete_locked, query_rm_holders_readonly,
        resume_service_with, resume_service_with_wait, verify_gui_binary_with, DiagHolder,
        DiagStore, InstallDiag, InstallTxRecord, InstallTxStore, RmQueryResult,
        INSTALL_LOCK_BOUNDARY_NAME, INSTALL_MUTEX_NAME, MAX_INSTALL_DIAG_BYTES,
    },
    remove_service_transaction,
    scm::{
        encode_multi_sz, install_service, FailureActionEntry, FailureActionsSnapshot,
        ServiceBackend, ServiceRecord, ServiceRunState, ServiceSettingsSnapshot, StartType,
    },
    stage::{
        copy_verified_payload, open_verified_payload_with_policy, pin_and_verify_stage_dir,
        validate_stage_paths, validate_stage_sddl,
    },
    ManageAction, ManageCommand, ManageError, ServicePaths, EXIT_ACCESS_OR_POLICY,
    EXIT_DATA_REMAINS, EXIT_ERROR, EXIT_GUI_HASH_MISMATCH, EXIT_OK, EXIT_OTHER_SESSION_LOCK,
    EXIT_REBOOT_REQUIRED, EXIT_SERVICE_BACKUP_STATE, EXIT_SERVICE_STOP_TIMEOUT,
    EXIT_THIRD_PARTY_LOCK,
};
use sha2::{Digest, Sha256};
use std::{
    cell::Cell,
    collections::{BTreeMap, VecDeque},
    ffi::OsString,
    fs::{self, File, OpenOptions},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::Duration,
};
use windows::Win32::{
    NetworkManagement::WindowsFirewall::{
        NET_FW_ACTION_ALLOW, NET_FW_ACTION_BLOCK, NET_FW_IP_PROTOCOL_TCP, NET_FW_IP_PROTOCOL_UDP,
        NET_FW_RULE_DIR_IN, NET_FW_RULE_DIR_OUT,
    },
    Security::{CreateWellKnownSid, GetLengthSid, WinAuthenticatedUserSid, PSID},
    Storage::FileSystem::FILE_SHARE_READ,
};

mod bundled_install;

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
    let gui_lower = "b".repeat(64);
    let gui_upper = "B".repeat(64);
    let os = |items: &[&str]| -> Vec<OsString> { items.iter().map(OsString::from).collect() };

    assert_eq!(
        parse_manage_args(&os(&[
            "install",
            "--expected-hash",
            &hash_upper,
            "--opt-in",
            "--tx-id",
            "tx_42-abc",
            "--gui-hash",
            &gui_lower,
        ]))
        .unwrap(),
        ManageCommand {
            action: ManageAction::Install,
            expected_hash: hash_upper.clone(),
            gui_hash: Some(gui_upper.clone()),
            tx_id: Some("tx_42-abc".into()),
            opt_in: true,
            pc_settings: false,
        }
    );
    assert_eq!(
        parse_manage_args(&os(&["remove", "--expected-hash", &hash_upper])).unwrap(),
        ManageCommand {
            action: ManageAction::Remove,
            expected_hash: hash_upper.clone(),
            gui_hash: None,
            tx_id: None,
            opt_in: false,
            pc_settings: false,
        }
    );
    assert_eq!(
        parse_manage_args(&os(&[
            "prepare-install",
            "--expected-hash",
            &hash_lower,
            "--tx-id",
            "123456"
        ]))
        .unwrap(),
        ManageCommand {
            action: ManageAction::PrepareInstall,
            expected_hash: hash_upper.clone(),
            gui_hash: None,
            tx_id: Some("123456".into()),
            opt_in: false,
            pc_settings: false,
        }
    );
    assert_eq!(
        parse_manage_args(&os(&["prepare-remove", "--expected-hash", &hash_upper])).unwrap(),
        ManageCommand {
            action: ManageAction::PrepareRemove,
            expected_hash: hash_upper.clone(),
            gui_hash: None,
            tx_id: None,
            opt_in: false,
            pc_settings: false,
        }
    );
    assert_eq!(
        parse_manage_args(&os(&[
            "install",
            "--expected-hash",
            &hash_lower,
            "--gui-hash",
            &gui_lower
        ]))
        .unwrap(),
        ManageCommand {
            action: ManageAction::Install,
            expected_hash: hash_upper.clone(),
            gui_hash: Some(gui_upper.clone()),
            tx_id: None,
            opt_in: false,
            pc_settings: false,
        }
    );
    assert_eq!(
        parse_manage_args(&os(&[
            "install",
            "--gui-hash",
            &gui_upper,
            "--expected-hash",
            &hash_upper,
            "--tx-id",
            "run1"
        ]))
        .unwrap(),
        ManageCommand {
            action: ManageAction::Install,
            expected_hash: hash_upper.clone(),
            gui_hash: Some(gui_upper.clone()),
            tx_id: Some("run1".into()),
            opt_in: false,
            pc_settings: false,
        }
    );
    assert_eq!(
        parse_manage_args(&os(&[
            "resume-service",
            "--expected-hash",
            &hash_lower,
            "--tx-id",
            "run2"
        ]))
        .unwrap(),
        ManageCommand {
            action: ManageAction::ResumeService,
            expected_hash: hash_upper.clone(),
            gui_hash: None,
            tx_id: Some("run2".into()),
            opt_in: false,
            pc_settings: false,
        }
    );

    let short = "a".repeat(63);
    let non_hex = format!("{}g", "a".repeat(63));
    let long_tx = "x".repeat(65);
    let invalid_cases: &[&[&str]] = &[
        &[],
        &["Install", "--expected-hash", &hash_upper],
        &["Remove", "--expected-hash", &hash_upper],
        &["repair", "--expected-hash", &hash_upper],
        &["install"],
        &["install", "--expected-hash"],
        &["install", "--expected-hash", &short],
        &["install", "--expected-hash", &non_hex],
        &["install", "--expected-hash", &hash_upper, "--tx-id"],
        &["install", "--expected-hash", &hash_upper, "--tx-id", ""],
        &[
            "install",
            "--expected-hash",
            &hash_upper,
            "--tx-id",
            &long_tx,
        ],
        &[
            "install",
            "--expected-hash",
            &hash_upper,
            "--tx-id",
            "bad/id",
        ],
        &[
            "install",
            "--expected-hash",
            &hash_upper,
            "--tx-id",
            "a",
            "--tx-id",
            "b",
        ],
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
        &[
            "prepare-install",
            "--expected-hash",
            &hash_upper,
            "--opt-in",
        ],
        &[
            "prepare-remove",
            "--expected-hash",
            &hash_upper,
            "--gui-hash",
            &gui_upper,
        ],
        &["resume-service", "--expected-hash", &hash_upper, "--opt-in"],
        &[
            "resume-service",
            "--expected-hash",
            &hash_upper,
            "--gui-hash",
            &gui_upper,
        ],
        &["install", "--expected-hash", &hash_upper],
        &["install", "--expected-hash", &hash_upper, "--gui-hash"],
        &[
            "install",
            "--expected-hash",
            &hash_upper,
            "--gui-hash",
            &short,
        ],
        &[
            "install",
            "--expected-hash",
            &hash_upper,
            "--gui-hash",
            &non_hex,
        ],
        &[
            "install",
            "--expected-hash",
            &hash_upper,
            "--gui-hash",
            &gui_upper,
            "--gui-hash",
            &gui_upper,
        ],
        &[
            "install",
            "--expected-hash",
            &hash_upper,
            "--gui-hash",
            &gui_upper,
            "--opt-in",
            "--opt-in",
        ],
        &[
            "remove",
            "--expected-hash",
            &hash_upper,
            "--gui-hash",
            &gui_upper,
        ],
        &["install", "--expected-hash", &hash_upper, "-OptIn"],
        &["install", "--expected-hash", &hash_upper, "--extra"],
        &["install", "--expected-hash", &hash_upper, ""],
    ];
    for case in invalid_cases {
        assert!(parse_manage_args(&os(case)).is_err(), "accepted {case:?}");
    }
}

#[test]
fn manage_error_exit_codes_map_contract_codes() {
    assert_eq!(EXIT_OK, 0);
    assert_eq!(EXIT_ERROR, 1);
    assert_eq!(EXIT_THIRD_PARTY_LOCK, 40);
    assert_eq!(EXIT_OTHER_SESSION_LOCK, 41);
    assert_eq!(EXIT_SERVICE_STOP_TIMEOUT, 42);
    assert_eq!(EXIT_SERVICE_BACKUP_STATE, 43);
    assert_eq!(EXIT_GUI_HASH_MISMATCH, 44);
    assert_eq!(EXIT_ACCESS_OR_POLICY, 45);
    assert_eq!(EXIT_REBOOT_REQUIRED, 3010);

    assert_eq!(ManageError::third_party_lock("av").exit_code(), 40);
    assert_eq!(ManageError::other_session_lock("s2").exit_code(), 41);
    assert_eq!(
        ManageError::service_stop_timeout("stopping").exit_code(),
        42
    );
    assert_eq!(ManageError::service_backup_state("bak").exit_code(), 43);
    assert_eq!(ManageError::gui_hash_mismatch("sha").exit_code(), 44);
    assert_eq!(ManageError::access_or_policy("acl").exit_code(), 45);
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
        enable_service_policy(&mut store, false).unwrap();
        // Second call must be idempotent.
        enable_service_policy(&mut store, false).unwrap();
        // Fresh SAS opt-in enables Ctrl+Alt+Del without silently turning on UAC control,
        // and prevents future upgrades from treating it as a legacy UAC consent.
        assert_eq!(
            store.state.get(ALLOW_UAC_VALUE_NAME),
            Some(&RegValue::Dword(0))
        );
        assert!(!test_legacy_consent(&store).unwrap());
        assert_eq!(
            store.policy.get(SAS_VALUE_NAME),
            Some(&RegValue::Dword(prior.unwrap_or(0) | 1))
        );
        restore_service_policy(&mut store).unwrap();
        assert_eq!(store.state.len(), 1);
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
    assert!(enable_service_policy(&mut bad_val, false)
        .unwrap_err()
        .to_string()
        .contains("Unknown policy value"));

    let mut bad_kind = MockPolicyStore::new();
    bad_kind
        .policy
        .insert(SAS_VALUE_NAME.into(), RegValue::Other);
    assert!(enable_service_policy(&mut bad_kind, false)
        .unwrap_err()
        .to_string()
        .contains("Unknown policy type"));
}

#[test]
fn a_new_consent_turns_on_a_policy_that_an_administrator_turned_off() {
    // Consent was given over "missing", then an administrator set the value to `off`.
    for off in [0u32, 2] {
        let mut store = MockPolicyStore::new();
        enable_service_policy(&mut store, false).unwrap();
        store
            .policy
            .insert(SAS_VALUE_NAME.into(), RegValue::Dword(off));
        store
            .state
            .insert(ALLOW_UAC_VALUE_NAME.into(), RegValue::Dword(0));
        // An update without the choice never takes the old consent over.
        assert!(!test_legacy_consent(&store).unwrap());
        store.state.remove(ALLOW_UAC_VALUE_NAME);
        assert!(!test_legacy_consent(&store).unwrap());
        store
            .state
            .insert(ALLOW_UAC_VALUE_NAME.into(), RegValue::Dword(0));

        // A write error leaves the policy and the earlier record as they were.
        let before = store.state.clone();
        store.fail_policy_write = true;
        assert!(enable_service_policy(&mut store, false).is_err());
        assert_eq!(store.state, before);
        assert_eq!(
            store.policy.get(SAS_VALUE_NAME),
            Some(&RegValue::Dword(off))
        );
        store.fail_policy_write = false;

        enable_service_policy(&mut store, false).unwrap();
        assert_eq!(
            store.policy.get(SAS_VALUE_NAME),
            Some(&RegValue::Dword(off | 1))
        );
        // The UAC choice made in the app stays.
        assert_eq!(
            store.state.get(ALLOW_UAC_VALUE_NAME),
            Some(&RegValue::Dword(0))
        );
        // Removal goes back to what the administrator had set, not to "missing".
        restore_service_policy(&mut store).unwrap();
        assert_eq!(
            store.policy.get(SAS_VALUE_NAME),
            Some(&RegValue::Dword(off))
        );
    }
}

/// `AllowUacControl` is missing for "on". Whatever else is there means off, see
/// `store::check_uac_control_policy`, and stays off after the next installation.
#[test]
fn a_removal_that_keeps_the_data_keeps_the_uac_choice() {
    for choice in [
        RegValue::Dword(0),
        RegValue::Dword(1),
        RegValue::Dword(7),
        RegValue::Other,
    ] {
        for consent in [false, true] {
            let mut store = MockPolicyStore::new();
            if consent {
                enable_service_policy(&mut store, false).unwrap();
            }
            store.state_exists = true;
            store
                .state
                .insert(ALLOW_UAC_VALUE_NAME.into(), choice.clone());
            restore_service_policy(&mut store).unwrap();
            // The Windows policy goes back in any case.
            assert_eq!(store.policy.get(SAS_VALUE_NAME), None);
            assert!(!store.state.contains_key(PRESENT_VALUE_NAME));
            assert!(!store.state.contains_key(PRIOR_VALUE_NAME));

            // The next installation leaves it alone, with the consent for the policy too.
            assert!(!test_legacy_consent(&store).unwrap());
            enable_service_policy(&mut store, false).unwrap();
            assert_eq!(store.state.get(ALLOW_UAC_VALUE_NAME), Some(&choice));
        }
    }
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
    keep_legacy_consent(&mut store, false).unwrap();
    assert_eq!(
        store.state.get(ALLOW_UAC_VALUE_NAME),
        Some(&RegValue::Dword(1))
    );
    assert!(!test_legacy_consent(&store).unwrap());
    restore_service_policy(&mut store).unwrap();
    assert_eq!(store.policy.get(SAS_VALUE_NAME), Some(&RegValue::Dword(0)));
    assert_eq!(store.state.len(), 1);

    // Nothing but the marker of an old version: no empty key stays.
    store.state.clear();
    store
        .state
        .insert(PRIOR_VALUE_NAME.into(), RegValue::Dword(0));
    restore_service_policy(&mut store).unwrap();
    assert!(!store.state_exists);

    // Existing AllowUacControl-only marker (from app Settings toggle) preserves explicit value.
    for explicit_uac in [0u32, 1] {
        let mut s = MockPolicyStore::new();
        s.policy.insert(SAS_VALUE_NAME.into(), RegValue::Dword(0));
        s.state_exists = true;
        s.state
            .insert(ALLOW_UAC_VALUE_NAME.into(), RegValue::Dword(explicit_uac));
        enable_service_policy(&mut s, false).unwrap();
        assert_eq!(s.policy.get(SAS_VALUE_NAME), Some(&RegValue::Dword(1)));
        assert_eq!(
            s.state.get(ALLOW_UAC_VALUE_NAME),
            Some(&RegValue::Dword(explicit_uac))
        );
        assert_eq!(s.state.get(PRIOR_VALUE_NAME), Some(&RegValue::Dword(0)));
        assert_eq!(s.state.get(PRESENT_VALUE_NAME), Some(&RegValue::Dword(1)));
        restore_service_policy(&mut s).unwrap();
        assert_eq!(s.state.len(), 1);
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
    assert!(enable_service_policy(&mut partial, false).is_err());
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
    assert!(enable_service_policy(&mut fresh_fail, false).is_err());
    assert!(!fresh_fail.state_exists);

    // External admin change after opt-in is preserved on restore.
    let mut admin_override = MockPolicyStore::new();
    admin_override
        .policy
        .insert(SAS_VALUE_NAME.into(), RegValue::Dword(0));
    enable_service_policy(&mut admin_override, false).unwrap();
    admin_override
        .policy
        .insert(SAS_VALUE_NAME.into(), RegValue::Dword(3));
    restore_service_policy(&mut admin_override).unwrap();
    assert_eq!(admin_override.state.len(), 1);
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
    assert_eq!(
        uac_only.state.get(ALLOW_UAC_VALUE_NAME),
        Some(&RegValue::Dword(0))
    );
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

struct UnreadableFirewall;

impl FirewallBackend for UnreadableFirewall {
    fn list_matching_rules(&mut self) -> Result<Vec<FirewallRuleInfo>, ManageError> {
        Err(ManageError::failed("firewall rules open failed"))
    }

    fn remove_rule(&mut self, _: &str) -> Result<(), ManageError> {
        panic!("nothing was listed")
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

    // The older name and any case are ours too, if everything else matches.
    for name in [LEGACY_FIREWALL_RULE_NAME, "tailnetdesk-remote-in"] {
        let mut rule = owned_rule(svc_exe);
        rule.name = name.into();
        let mut backend = MockFirewallBackend {
            rules: vec![rule],
            removed: vec![],
            sticky: false,
        };
        remove_desk_firewall_with(&mut backend, &allowed).unwrap();
        assert_eq!(backend.removed, vec![name]);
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
    Create,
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
    PendingDeleteOnProbe,
    StopTimeoutPending,
    StopTimeoutStillRunning,
}

struct MockScmBackend {
    scenario: Scenario,
    exe_path: PathBuf,
    calls: Vec<String>,
    privs: Vec<u16>,
    actions: Vec<FailureActionEntry>,
    original_actions: Vec<FailureActionEntry>,
    on_error_stop: bool,
    start_type: StartType,
    created: bool,
    deleted: bool,
    record: Option<ServiceRecord>,
    /// Remaining `query_service_run_state()` polls that report `StopPending` before `Stopped`.
    stop_pending_polls: usize,
    /// Optional explicit sequence of `ServiceRunState` observations popped on each poll.
    run_state_sequence: VecDeque<ServiceRunState>,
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
            on_error_stop: false,
            start_type: StartType::Demand,
            created: false,
            deleted: false,
            record: None,
            stop_pending_polls: 0,
            run_state_sequence: VecDeque::new(),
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

    fn probe_pending_deletion(&mut self) -> Result<(), ManageError> {
        self.calls.push("probe".into());
        if self.scenario == Scenario::PendingDeleteOnProbe {
            return Err(ManageError::pending_deletion("probe"));
        }
        Ok(())
    }

    fn query_service_run_state(&mut self) -> Result<Option<ServiceRunState>, ManageError> {
        if self.scenario == Scenario::PendingDeleteOnProbe {
            return Err(ManageError::pending_deletion("run_state"));
        }
        if let Some(next) = self.run_state_sequence.pop_front() {
            if let Some(ref mut rec) = self.record {
                rec.was_running = next == ServiceRunState::Running;
            }
            return Ok(Some(next));
        }
        let Some(rec) = &self.record else {
            return Ok(None);
        };
        if self.stop_pending_polls > 0 {
            self.stop_pending_polls -= 1;
            return Ok(Some(ServiceRunState::StopPending));
        }
        Ok(Some(if rec.was_running {
            ServiceRunState::Running
        } else {
            ServiceRunState::Stopped
        }))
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
                on_error_stop: self.on_error_stop,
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
            self.on_error_stop = snapshot.failure_actions.on_error_stop;
        }
        Ok(())
    }

    fn create_service(&mut self, _image_path: &str) -> Result<(), ManageError> {
        self.calls.push("create".into());
        if self.scenario == Scenario::Create {
            return Err(ManageError::failed("Simulated registration failure"));
        }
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
        on_error_stop: bool,
    ) -> Result<(), ManageError> {
        self.calls.push("failure".into());
        self.actions = actions.to_vec();
        self.on_error_stop = on_error_stop;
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
        if self.scenario == Scenario::StopTimeoutPending {
            if let Some(ref mut rec) = self.record {
                rec.was_running = false;
            }
            return Err(ManageError::service_stop_timeout(
                "Timed out waiting for Stopped",
            ));
        }
        if self.scenario == Scenario::StopTimeoutStillRunning {
            // Simulates `ControlService(STOP)` timing out before the service even leaves RUNNING.
            return Err(ManageError::service_stop_timeout(
                "Timed out waiting for stop control acknowledgment",
            ));
        }
        if let Some(ref mut rec) = self.record {
            rec.was_running = false;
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
        if let Some(ref mut rec) = self.record {
            rec.was_running = true;
        }
        Ok(())
    }

    fn delete_service(&mut self) -> Result<(), ManageError> {
        self.calls.push("delete".into());
        self.deleted = true;
        self.record = None;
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
                assert!(!backend.on_error_stop);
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
            assert!(!backend.on_error_stop);
        } else {
            assert_eq!(backend.calls.last().unwrap(), "start");
            assert_ne!(backend.privs, encode_multi_sz(&["OldPriv"]));
            assert_eq!(backend.actions.len(), 4);
            assert!(backend.on_error_stop);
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
        Some(&RegValue::Dword(0))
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

    // P0-5: previous service without existing binary self-recovers cleanly with verified payload.
    let prev = ServiceRecord {
        binary_path: paths2.service_image_path(),
        start_name: "LocalSystem".into(),
        start_type: StartType::Auto,
        was_running: true,
    };
    let mut backend3 = MockScmBackend::new(Scenario::Success, paths2.exe.clone(), false);
    install_service(
        &mut backend3,
        &mut policy2,
        &paths2,
        Some(&prev),
        false,
        |dest| fs::write(dest, b"recovered").map_err(|e| ManageError::failed(e.to_string())),
    )
    .unwrap();
    assert_eq!(fs::read_to_string(&paths2.exe).unwrap(), "recovered");
    assert_eq!(
        backend3.calls,
        vec!["snapshot", "stop", "Automatic", "privs", "failure", "start"]
    );

    // P0-5: self-recovery failure removes failed binary and does not restart a missing old image.
    fs::remove_file(&paths2.exe).unwrap();
    let mut backend_rec_fail = MockScmBackend::new(Scenario::Start, paths2.exe.clone(), false);
    let rec_err = install_service(
        &mut backend_rec_fail,
        &mut policy2,
        &paths2,
        Some(&prev),
        false,
        |dest| fs::write(dest, b"new").map_err(|e| ManageError::failed(e.to_string())),
    )
    .unwrap_err();
    assert!(rec_err.to_string().contains("Simulated start failure"));
    assert!(!paths2.exe.exists());
    assert_eq!(backend_rec_fail.calls.last().unwrap(), "restore");

    // P0-5 / P1-B: when !had_file and a sole surviving .previous exists, preserve it across
    // failed copy/start so rollback restores it to exe (without auto-restarting an untrusted file).
    fs::create_dir_all(&paths2.service_dir).unwrap();
    fs::write(&paths2.backup, b"sole-previous-image").unwrap();
    let mut backend_preserve_fail = MockScmBackend::new(Scenario::Start, paths2.exe.clone(), false);
    let preserve_err = install_service(
        &mut backend_preserve_fail,
        &mut policy2,
        &paths2,
        Some(&prev),
        false,
        |dest| fs::write(dest, b"new").map_err(|e| ManageError::failed(e.to_string())),
    )
    .unwrap_err();
    assert!(preserve_err.to_string().contains("Simulated start failure"));
    assert_eq!(
        fs::read_to_string(&paths2.exe).unwrap(),
        "sole-previous-image"
    );
    assert!(!paths2.backup.exists());

    // When !had_file and a sole surviving .previous exists and self-recovery SUCCEEDS,
    // the backup is cleaned up AFTER commit.
    fs::remove_file(&paths2.exe).unwrap();
    fs::write(&paths2.backup, b"sole-previous-image").unwrap();
    let mut backend_preserve_ok = MockScmBackend::new(Scenario::Success, paths2.exe.clone(), false);
    install_service(
        &mut backend_preserve_ok,
        &mut policy2,
        &paths2,
        Some(&prev),
        false,
        |dest| fs::write(dest, b"recovered-v2").map_err(|e| ManageError::failed(e.to_string())),
    )
    .unwrap();
    assert_eq!(fs::read_to_string(&paths2.exe).unwrap(), "recovered-v2");
    assert!(!paths2.backup.exists());

    // P0-5: leftover .previous recovery backup file is safely replaced during upgrade when exe exists.
    fs::write(&paths2.exe, b"old").unwrap();
    fs::write(&paths2.backup, b"stale").unwrap();
    let mut backend4 = MockScmBackend::new(Scenario::Success, paths2.exe.clone(), false);
    install_service(
        &mut backend4,
        &mut policy2,
        &paths2,
        Some(&prev),
        false,
        |dest| fs::write(dest, b"new").map_err(|e| ManageError::failed(e.to_string())),
    )
    .unwrap();
    assert_eq!(fs::read_to_string(&paths2.exe).unwrap(), "new");
    assert!(!paths2.backup.exists());

    // P0-5: invalid non-file .previous directory returns EXIT_SERVICE_BACKUP_STATE (43).
    fs::create_dir(&paths2.backup).unwrap();
    let mut backend5 = MockScmBackend::new(Scenario::Success, paths2.exe.clone(), false);
    let bak_err = install_service(
        &mut backend5,
        &mut policy2,
        &paths2,
        Some(&prev),
        false,
        |_| Ok(()),
    )
    .unwrap_err();
    assert_eq!(bak_err.exit_code(), EXIT_SERVICE_BACKUP_STATE);
    assert!(backend5.calls.is_empty());
    fs::remove_dir(&paths2.backup).unwrap();
}

#[test]
fn post_commit_backup_delete_failure_succeeds_without_rollback() {
    let ws = TempWorkspace::new("post-commit-bak");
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
    let mut backend = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    let mut policy = MockPolicyStore::new();
    let mut held_backup: Option<File> = None;

    let res = install_service(
        &mut backend,
        &mut policy,
        &paths,
        Some(&prev),
        false,
        |dest| {
            // Hold paths.backup open without FILE_SHARE_DELETE so post-commit deletion fails.
            let lock = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ.0)
                .open(&paths.backup)
                .unwrap();
            held_backup = Some(lock);
            fs::write(dest, b"new").map_err(|e| ManageError::failed(e.to_string()))
        },
    );

    assert!(
        res.is_ok(),
        "post-commit backup delete failure must not fail install: {res:?}"
    );
    assert_eq!(fs::read_to_string(&paths.exe).unwrap(), "new");
    assert_eq!(backend.calls.last().unwrap(), "start");
    drop(held_backup);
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

fn delete_data_command(pc_settings: bool) -> ManageCommand {
    let hash = "a".repeat(64);
    let mut args = vec!["delete-data", "--expected-hash", &hash];
    if pc_settings {
        args.push("--pc-settings");
    }
    parse_manage_args(&args.iter().map(OsString::from).collect::<Vec<_>>()).unwrap()
}

/// From the arguments of the uninstaller to the folders that are gone afterwards.
#[test]
fn the_folder_in_program_data_needs_the_flag_and_must_be_ours() {
    let ws = TempWorkspace::new("delete-args");
    let (pf, pd) = (ws.path().join("pf"), ws.path().join("pd"));
    let account = [ws.path().join("roaming"), ws.path().join("local")];
    let paths = ServicePaths::from_roots(pf, pd);
    let ours: fn(&Path) -> Result<(), ManageError> = |_| Ok(());
    let real: fn(&Path) -> Result<(), ManageError> = |dir| pin_and_verify_stage_dir(dir).map(drop);
    // This test made the folder, so its account may write there: not the one of the service.
    for (flag, verify, code, pc_stays, account_stays) in [
        (false, ours, EXIT_OK, true, false),
        (true, ours, EXIT_OK, false, false),
        (true, real, EXIT_DATA_REMAINS, true, true),
        (false, real, EXIT_OK, true, false),
    ] {
        for dir in account.iter().chain([&paths.host_dir]) {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("data.json"), b"{}").unwrap();
        }
        let mut choice = MockPolicyStore::new();
        choice.state_exists = true;
        let result = delete_app_data(
            &delete_data_command(flag),
            &mut MockScmBackend::new(Scenario::Success, paths.exe.clone(), false),
            &mut choice,
            &paths,
            &account,
            verify,
        );
        assert_eq!(result.map_or_else(|e| e.exit_code(), |()| EXIT_OK), code);
        assert_eq!(paths.host_dir.join("data.json").exists(), pc_stays);
        assert_eq!(choice.state_exists, pc_stays);
        for dir in &account {
            assert_eq!(dir.join("data.json").exists(), account_stays);
        }
    }
    // The folder as the service and the installer make it passes the same check.
    validate_stage_sddl(crate::store::SYSTEM_DIR_SDDL).unwrap();
}

#[test]
fn data_goes_last_and_never_through_links() {
    let ws = TempWorkspace::new("uninstall-data");
    let pf = ws.path().join("pf");
    let pd = ws.path().join("pd");
    let outside = ws.path().join("outside");
    for dir in [&pf, &pd, &outside] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(outside.join("keep.txt"), b"keep").unwrap();
    fs::create_dir_all(pd.join("Other")).unwrap();
    let paths = ServicePaths::from_roots(pf.clone(), pd.clone());
    let junction = |link: &Path| {
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(&outside)
            .output()
            .unwrap();
        assert!(made.status.success());
    };
    // The settings of the PC include the UAC choice in the registry.
    let choice = std::cell::RefCell::new(MockPolicyStore::new());
    choice.borrow_mut().state_exists = true;
    let delete = |paths: &ServicePaths, exists: bool| {
        let mut backend = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
        backend.record = exists.then(|| ServiceRecord {
            binary_path: paths.service_image_path(),
            start_name: "LocalSystem".into(),
            start_type: StartType::Auto,
            was_running: false,
        });
        delete_app_data(
            &delete_data_command(true),
            &mut backend,
            &mut *choice.borrow_mut(),
            paths,
            &[pd.join("Never made")],
            |_| Ok(()),
        )
    };

    fs::create_dir_all(paths.host_dir.join("audit")).unwrap();
    fs::write(paths.host_dir.join("host.json"), b"{}").unwrap();
    fs::write(paths.host_dir.join("audit").join("a.log"), b"log").unwrap();
    junction(&paths.host_dir.join("link"));

    // The removal itself never touches the data.
    remove_service_transaction(
        &mut MockScmBackend::new(Scenario::Success, paths.exe.clone(), false),
        &mut MockPolicyStore::new(),
        &mut MockFirewallBackend {
            rules: vec![],
            removed: vec![],
            sticky: false,
        },
        &paths,
    )
    .unwrap();
    assert!(paths.host_dir.join("host.json").exists());

    // While the service or a program is still there, nothing is deleted.
    let refused = |exists: bool| {
        assert_eq!(
            delete(&paths, exists).unwrap_err().exit_code(),
            EXIT_DATA_REMAINS
        );
        assert!(paths.host_dir.join("host.json").exists());
    };
    refused(true);
    for program in [&paths.exe, &paths.legacy_app] {
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        fs::write(program, b"exe").unwrap();
        refused(false);
        fs::remove_file(program).unwrap();
    }

    // A file in use is reported instead of claiming that the data is gone.
    let held = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(paths.host_dir.join("host.json"))
        .unwrap();
    assert_eq!(
        delete(&paths, false).unwrap_err().exit_code(),
        EXIT_DATA_REMAINS
    );
    drop(held);
    assert!(choice.borrow().state_exists);

    // The folder goes, the folder behind the link and its neighbours stay.
    delete(&paths, false).unwrap();
    assert!(!choice.borrow().state_exists);
    assert!(!paths.host_dir.exists());
    assert!(outside.join("keep.txt").exists() && pd.join("Other").exists());
    // Nothing left to delete is fine too.
    delete(&paths, false).unwrap();

    // The folder itself is a link: refused.
    junction(&paths.host_dir);
    assert_eq!(
        delete(&paths, false).unwrap_err().exit_code(),
        EXIT_DATA_REMAINS
    );
    assert!(outside.join("keep.txt").exists());
    fs::remove_dir(&paths.host_dir).unwrap();

    // An unknown folder never becomes a relative path.
    let unknown = ServicePaths::from_roots(pf, PathBuf::new());
    assert_eq!(
        delete(&unknown, false).unwrap_err().exit_code(),
        EXIT_DATA_REMAINS
    );
}

#[test]
fn app_data_folders_are_fixed_and_carry_the_bundle_identifier() {
    let config: serde_json::Value =
        serde_json::from_str(include_str!("../../../../src-tauri/tauri.conf.json")).unwrap();
    assert_eq!(config["identifier"], super::APP_ID);
    // Only reads the paths. Deleting them is tested in a temporary folder above.
    let dirs = super::app_data_dirs().unwrap();
    let names: Vec<_> = dirs.iter().map(|d| d.file_name().unwrap()).collect();
    assert_eq!(names, [super::APP_ID, super::APP_ID]);
    assert!(dirs.iter().all(|d| d.is_absolute()) && dirs[0] != dirs[1]);
}

#[test]
fn the_settings_of_the_pc_need_their_own_flag() {
    let hash = "a".repeat(64);
    let parse =
        |items: &[&str]| parse_manage_args(&items.iter().map(OsString::from).collect::<Vec<_>>());
    let app_only = parse(&["delete-data", "--expected-hash", &hash]).unwrap();
    assert_eq!(app_only.action, ManageAction::DeleteData);
    assert!(!app_only.pc_settings);
    let all = ["delete-data", "--expected-hash", &hash, "--pc-settings"];
    assert!(parse(&all).unwrap().pc_settings);
    assert!(parse(&[&all[..], &["--pc-settings"]].concat()).is_err());
    for action in [
        "install",
        "remove",
        "prepare-install",
        "prepare-remove",
        "resume-service",
    ] {
        assert!(parse(&[action, "--expected-hash", &hash, "--pc-settings"]).is_err());
    }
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
    fs::write(paths.stale_backup_path(), b"stale-bak").unwrap();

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
    enable_service_policy(&mut policy, false).unwrap();
    let mut fw = MockFirewallBackend {
        rules: vec![owned_rule(&paths.exe.to_string_lossy())],
        removed: vec![],
        sticky: false,
    };

    remove_service_transaction(&mut scm, &mut policy, &mut fw, &paths).unwrap();
    assert_eq!(scm.calls, vec!["query", "probe", "stop", "delete"]);
    assert_eq!(policy.state.len(), 1);
    assert_eq!(policy.policy.get(SAS_VALUE_NAME), Some(&RegValue::Dword(0)));
    assert_eq!(fw.removed, vec![FIREWALL_RULE_NAME]);
    assert!(!paths.exe.exists());
    assert!(!paths.backup.exists());
    assert!(!paths.stale_backup_path().exists());
    assert!(!paths.service_dir.exists());
    assert!(!paths.base.exists());

    // A rule that someone edited stays, and does not leave half an installation.
    fs::create_dir_all(&paths.service_dir).unwrap();
    fs::write(&paths.exe, b"svc").unwrap();
    let mut edited = owned_rule(&paths.exe.to_string_lossy());
    edited.remote_addresses = "*".into();
    let mut kept = MockFirewallBackend {
        rules: vec![edited],
        removed: vec![],
        sticky: false,
    };
    let mut gone = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    remove_service_transaction(&mut gone, &mut policy, &mut kept, &paths).unwrap();
    assert!(kept.removed.is_empty() && kept.rules.len() == 1);
    assert!(!paths.exe.exists() && !paths.base.exists());

    // Nor does our own rule that would not go, or a firewall that is switched off.
    fs::create_dir_all(&paths.service_dir).unwrap();
    fs::write(&paths.exe, b"svc").unwrap();
    let mut stuck = MockFirewallBackend {
        rules: vec![owned_rule(&paths.exe.to_string_lossy())],
        removed: vec![],
        sticky: true,
    };
    remove_service_transaction(&mut gone, &mut policy, &mut stuck, &paths).unwrap();
    assert_eq!(stuck.removed, vec![FIREWALL_RULE_NAME]);
    assert!(!paths.exe.exists() && !paths.base.exists());

    fs::create_dir_all(&paths.service_dir).unwrap();
    fs::write(&paths.exe, b"svc").unwrap();
    remove_service_transaction(&mut gone, &mut policy, &mut UnreadableFirewall, &paths).unwrap();
    assert!(!paths.exe.exists() && !paths.base.exists());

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

// ---------- 7. P0-1/P0-2/P0-3/P0-4/P1-C prepare, resume, verify-gui, and diag tests ----------

#[derive(Default)]
struct MockInstallTxStore {
    record: Option<InstallTxRecord>,
    clear_count: usize,
    read_calls: Cell<usize>,
    /// When `Some(n)`, the 1-based `n`-th `read_record()` call returns a registry read error.
    fail_read_on_call: Option<usize>,
    /// When `true`, every `read_record()` call fails with an error.
    fail_all_reads: bool,
    /// When `true`, simulates `StopTimedOut` value read failure (fails closed to `true`).
    fail_stop_timed_out_read: bool,
    fail_auto_resume_write: bool,
    fail_stop_timed_out_write: bool,
}

impl InstallTxStore for MockInstallTxStore {
    fn read_record(&self) -> Result<Option<InstallTxRecord>, ManageError> {
        let call_num = self.read_calls.get() + 1;
        self.read_calls.set(call_num);
        if self.fail_all_reads || self.fail_read_on_call == Some(call_num) {
            return Err(ManageError::access_or_policy(format!(
                "Simulated InstallTx read failure on call #{call_num}"
            )));
        }
        Ok(self.record.clone().map(|mut rec| {
            if self.fail_stop_timed_out_read {
                // Mirrors Win32InstallTxStore: unreadable/missing `StopTimedOut` fails closed.
                rec.stop_timed_out = true;
            }
            rec
        }))
    }

    fn record_before_stop(
        &mut self,
        was_running: bool,
        image_path: &str,
        tx_id: Option<&str>,
    ) -> Result<(), ManageError> {
        // Mirror Win32InstallTxStore: distinguish genuine NotFound from read errors via
        // `self.read_record()?` and abort before overwriting an ambiguous existing record.
        let existing = self.read_record()?;
        let same_image = existing
            .as_ref()
            .is_some_and(|r| r.image_path.eq_ignore_ascii_case(image_path));
        let prior_running = same_image && existing.as_ref().is_some_and(|r| r.was_running);
        let prior_forbid = same_image && existing.as_ref().is_some_and(|r| !r.auto_resume_allowed);
        let prior_stop_timed_out =
            same_image && existing.as_ref().is_some_and(|r| r.stop_timed_out);
        self.record = Some(InstallTxRecord {
            was_running: was_running || prior_running,
            image_path: image_path.to_owned(),
            auto_resume_allowed: !prior_forbid,
            stop_timed_out: prior_stop_timed_out,
            tx_id: tx_id.map(str::to_owned),
        });
        Ok(())
    }

    fn set_auto_resume_allowed(
        &mut self,
        allowed: bool,
        image_path: &str,
        tx_id: Option<&str>,
    ) -> Result<(), ManageError> {
        if self.fail_auto_resume_write {
            return Err(ManageError::access_or_policy(
                "Simulated InstallTx AutoResumeAllowed write failure",
            ));
        }
        if let Some(ref mut rec) = self.record {
            rec.auto_resume_allowed = allowed;
            rec.image_path = image_path.to_owned();
            if let Some(id) = tx_id {
                rec.tx_id = Some(id.to_owned());
            }
        } else {
            self.record = Some(InstallTxRecord {
                was_running: false,
                image_path: image_path.to_owned(),
                auto_resume_allowed: allowed,
                stop_timed_out: false,
                tx_id: tx_id.map(str::to_owned),
            });
        }
        Ok(())
    }

    fn set_stop_timed_out(&mut self, timed_out: bool) -> Result<(), ManageError> {
        if self.fail_stop_timed_out_write {
            return Err(ManageError::access_or_policy(
                "Simulated InstallTx StopTimedOut write failure",
            ));
        }
        let Some(ref mut rec) = self.record else {
            return Err(ManageError::failed(
                "InstallTx key missing when updating StopTimedOut",
            ));
        };
        rec.stop_timed_out = timed_out;
        Ok(())
    }

    fn clear(&mut self) {
        self.record = None;
        self.clear_count += 1;
    }
}

#[derive(Default)]
struct MockDiagStore {
    last: Option<InstallDiag>,
    clear_count: usize,
}

impl DiagStore for MockDiagStore {
    fn write_diag(&mut self, diag: &InstallDiag) -> bool {
        self.last = Some(diag.clone());
        true
    }

    fn clear_diag(&mut self) {
        self.last = None;
        self.clear_count += 1;
    }
}

#[test]
fn verify_gui_checks_hash_absence_directory_and_writes_code_44_diag() {
    let ws = TempWorkspace::new("verify-gui");
    let pf = ws.path().join("pf");
    let pd = ws.path().join("pd");
    fs::create_dir_all(&pf).unwrap();
    fs::create_dir_all(&pd).unwrap();
    let paths = ServicePaths::from_roots(pf, pd);
    fs::create_dir_all(&paths.base).unwrap();

    let mut diag_store = MockDiagStore::default();
    let data = b"tailnet-desk-gui-binary-fixture";
    let expected = sha256_hex(data);

    // 1. Missing GUI binary returns 44 and writes diag JSON with code 44 and writtenUnix.
    let err = verify_gui_binary_with(&paths.legacy_app, &expected, &mut diag_store).unwrap_err();
    assert_eq!(err.exit_code(), EXIT_GUI_HASH_MISMATCH);
    let diag = diag_store.last.as_ref().unwrap();
    assert_eq!(diag.code, EXIT_GUI_HASH_MISMATCH);
    assert!(diag.written_unix > 0);
    assert_eq!(diag.action, "verify-gui");
    assert_eq!(diag.target, paths.legacy_app.to_string_lossy());

    // 2. Hash mismatch returns 44 and records diag JSON.
    fs::write(&paths.legacy_app, b"old-locked-gui-binary").unwrap();
    let err2 = verify_gui_binary_with(&paths.legacy_app, &expected, &mut diag_store).unwrap_err();
    assert_eq!(err2.exit_code(), EXIT_GUI_HASH_MISMATCH);
    assert_eq!(
        diag_store.last.as_ref().unwrap().code,
        EXIT_GUI_HASH_MISMATCH
    );

    // 3. Matching SHA-256 (case-insensitive) succeeds and clears stale diag.
    fs::write(&paths.legacy_app, data).unwrap();
    verify_gui_binary_with(&paths.legacy_app, &expected.to_lowercase(), &mut diag_store).unwrap();
    assert!(diag_store.last.is_none());

    // 4. Directory in place of tailnet-desk.exe returns 44.
    fs::remove_file(&paths.legacy_app).unwrap();
    fs::create_dir(&paths.legacy_app).unwrap();
    let err3 = verify_gui_binary_with(&paths.legacy_app, &expected, &mut diag_store).unwrap_err();
    assert_eq!(err3.exit_code(), EXIT_GUI_HASH_MISMATCH);
    assert_eq!(
        diag_store.last.as_ref().unwrap().code,
        EXIT_GUI_HASH_MISMATCH
    );
    fs::remove_dir(&paths.legacy_app).unwrap();
}

#[test]
fn diag_json_schema_matches_contract_and_enforces_8kib_utf16_and_utf8_cap() {
    let sample = InstallDiag {
        code: EXIT_THIRD_PARTY_LOCK,
        written_unix: 1_766_370_000,
        action: "prepare-install".into(),
        target: r"C:\Program Files\TailnetDesk\tailnet-desk.exe".into(),
        reboot_reasons: 16,
        holders: vec![DiagHolder {
            pid: 1234,
            name: "MsMpEng.exe".into(),
            session_id: 0,
            app_type: "Critical".into(),
        }],
    };
    let text = encode_install_diag_string(&sample).unwrap();
    let bytes = encode_install_diag(&sample).unwrap();
    assert!(bytes.len() <= MAX_INSTALL_DIAG_BYTES);
    assert!((text.encode_utf16().count() + 1) * 2 <= MAX_INSTALL_DIAG_BYTES);
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["code"], 40);
    assert_eq!(v["writtenUnix"], 1_766_370_000);
    assert_eq!(v["action"], "prepare-install");
    assert_eq!(
        v["target"],
        r"C:\Program Files\TailnetDesk\tailnet-desk.exe"
    );
    assert_eq!(v["rebootReasons"], 16);
    assert_eq!(v["holders"][0]["pid"], 1234);
    assert_eq!(v["holders"][0]["name"], "MsMpEng.exe");
    assert_eq!(v["holders"][0]["sessionId"], 0);
    assert_eq!(v["holders"][0]["appType"], "Critical");

    // Control and bidi characters are stripped and huge holder lists stay <= 8 KiB (UTF-16 & UTF-8).
    let bloated = InstallDiag {
        code: EXIT_OTHER_SESSION_LOCK,
        written_unix: 1_766_370_001,
        action: "prepare\r\n-remove".into(),
        target: "C:\\Program Files\\TailnetDesk\\tailnet-desk.exe\0".into(),
        reboot_reasons: 16,
        holders: (0..200)
            .map(|i| DiagHolder {
                pid: i,
                name: format!("app-\x07-\u{202E}-{i}-{}", "x".repeat(120)),
                session_id: 2,
                app_type: "MainWindow".into(),
            })
            .collect(),
    };
    let encoded_str = encode_install_diag_string(&bloated).unwrap();
    assert!(encoded_str.len() <= MAX_INSTALL_DIAG_BYTES);
    assert!((encoded_str.encode_utf16().count() + 1) * 2 <= MAX_INSTALL_DIAG_BYTES);
    let parsed: InstallDiag = serde_json::from_str(&encoded_str).unwrap();
    assert_eq!(parsed.action, "prepare-remove");
    assert!(!parsed.target.contains('\0'));
    assert!(parsed.holders.len() <= 32);
    assert!(parsed
        .holders
        .iter()
        .all(|h| !h.name.contains('\x07') && !h.name.contains('\u{202E}')));
}

#[test]
fn classify_lock_holders_separates_session0_and_unknown_from_other_user_sessions() {
    assert_eq!(classify_lock_holders(Some(1), &[]), None);

    let defender_s0 = DiagHolder {
        pid: 1234,
        name: "MsMpEng.exe".into(),
        session_id: 0,
        app_type: "Critical".into(),
    };
    let explorer_s1 = DiagHolder {
        pid: 5678,
        name: "explorer.exe".into(),
        session_id: 1,
        app_type: "Explorer".into(),
    };
    let gui_s2 = DiagHolder {
        pid: 9999,
        name: "tailnet-desk.exe".into(),
        session_id: 2,
        app_type: "MainWindow".into(),
    };
    let unknown_session = DiagHolder {
        pid: 7777,
        name: "tailnet-desk.exe".into(),
        session_id: u32::MAX,
        app_type: "MainWindow".into(),
    };

    // Session 0 AV service when caller is in Session 1 => third-party lock (40).
    assert_eq!(
        classify_lock_holders(Some(1), std::slice::from_ref(&defender_s0)),
        Some(EXIT_THIRD_PARTY_LOCK)
    );
    // Unknown session (`u32::MAX`) => classified as 40, never misclassified as other-session 41.
    assert_eq!(
        classify_lock_holders(Some(1), std::slice::from_ref(&unknown_session)),
        Some(EXIT_THIRD_PARTY_LOCK)
    );
    // Unknown caller session (`None`) => classified as 40.
    assert_eq!(
        classify_lock_holders(None, std::slice::from_ref(&gui_s2)),
        Some(EXIT_THIRD_PARTY_LOCK)
    );
    // Same-session third-party app => 40.
    assert_eq!(
        classify_lock_holders(Some(1), std::slice::from_ref(&explorer_s1)),
        Some(EXIT_THIRD_PARTY_LOCK)
    );
    // Another interactive user session (Session 2 while caller is Session 1) => 41.
    assert_eq!(
        classify_lock_holders(Some(1), std::slice::from_ref(&gui_s2)),
        Some(EXIT_OTHER_SESSION_LOCK)
    );
    // Mixed Session 0 service + Session 2 user => 41 takes precedence.
    assert_eq!(
        classify_lock_holders(Some(1), &[defender_s0.clone(), gui_s2]),
        Some(EXIT_OTHER_SESSION_LOCK)
    );
    // SYSTEM silent install in Session 0 encountering interactive user in Session 1 => 41.
    assert_eq!(
        classify_lock_holders(Some(0), &[explorer_s1]),
        Some(EXIT_OTHER_SESSION_LOCK)
    );
    // SYSTEM silent install encountering Session 0 service => 40.
    assert_eq!(
        classify_lock_holders(Some(0), &[defender_s0]),
        Some(EXIT_THIRD_PARTY_LOCK)
    );
}

#[test]
fn prepare_transaction_compensates_running_service_and_handles_rm_fallback() {
    let ws = TempWorkspace::new("prepare-tx");
    let pf = ws.path().join("pf");
    let pd = ws.path().join("pd");
    fs::create_dir_all(&pf).unwrap();
    fs::create_dir_all(&pd).unwrap();
    let paths = ServicePaths::from_roots(pf, pd);
    fs::create_dir_all(&paths.service_dir).unwrap();
    fs::write(&paths.exe, b"old").unwrap();

    let running_record = ServiceRecord {
        binary_path: paths.service_image_path(),
        start_name: "LocalSystem".into(),
        start_type: StartType::Auto,
        was_running: true,
    };
    let stopped_record = ServiceRecord {
        was_running: false,
        ..running_record.clone()
    };

    // 1. Pre-detected SCM 1072 returns 3010 immediately WITHOUT stopping or starting.
    let mut scm_1072 =
        MockScmBackend::new(Scenario::PendingDeleteOnProbe, paths.exe.clone(), false);
    scm_1072.record = Some(running_record.clone());
    let mut tx_1072 = MockInstallTxStore::default();
    let mut diag_1072 = MockDiagStore::default();
    let err = prepare_transaction_with(
        "prepare-install",
        &mut scm_1072,
        &mut tx_1072,
        &mut diag_1072,
        &paths,
        Some(1),
        Some("tx1"),
        |_, _| Ok(()),
        |_| vec![],
        |_| Ok(RmQueryResult::default()),
        |_| Ok(false),
        false,
    )
    .unwrap_err();
    assert_eq!(err.exit_code(), EXIT_REBOOT_REQUIRED);
    assert_eq!(scm_1072.calls, vec!["query", "probe"]);
    assert!(tx_1072.record.is_none());

    // 2. Service child wait timeout returns 42 and attempts to restart previously running service.
    let mut scm_child = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    scm_child.record = Some(running_record.clone());
    let mut tx_child = MockInstallTxStore::default();
    let mut diag_child = MockDiagStore::default();
    let err = prepare_transaction_with(
        "prepare-install",
        &mut scm_child,
        &mut tx_child,
        &mut diag_child,
        &paths,
        Some(1),
        Some("tx2"),
        |_, _| Err(ManageError::service_stop_timeout("child timeout")),
        |_| vec![],
        |_| Ok(RmQueryResult::default()),
        |_| Ok(false),
        false,
    )
    .unwrap_err();
    assert_eq!(err.exit_code(), EXIT_SERVICE_STOP_TIMEOUT);
    assert_eq!(
        scm_child.calls,
        vec!["query", "probe", "stop", "query", "probe", "start"]
    );
    assert!(scm_child.record.as_ref().unwrap().was_running);

    // 3. Third-party lock (40) restarts previously running service and records diag.
    let mut scm_tp = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    scm_tp.record = Some(running_record.clone());
    let mut tx_tp = MockInstallTxStore::default();
    let mut diag_tp = MockDiagStore::default();
    let err = prepare_transaction_with(
        "prepare-install",
        &mut scm_tp,
        &mut tx_tp,
        &mut diag_tp,
        &paths,
        Some(1),
        Some("tx3"),
        |_, _| Ok(()),
        |_| vec![],
        |target| {
            if target == paths.legacy_app {
                Ok(RmQueryResult {
                    reboot_reasons: 16,
                    holders: vec![DiagHolder {
                        pid: 1234,
                        name: "MsMpEng.exe".into(),
                        session_id: 0,
                        app_type: "Critical".into(),
                    }],
                })
            } else {
                Ok(RmQueryResult::default())
            }
        },
        |_| Ok(false),
        false,
    )
    .unwrap_err();
    assert_eq!(err.exit_code(), EXIT_THIRD_PARTY_LOCK);
    assert!(scm_tp.calls.contains(&"start".to_owned()));
    assert!(scm_tp.record.as_ref().unwrap().was_running);
    assert!(
        tx_tp.record.is_none(),
        "InstallTx cleared once restart succeeded"
    );
    let diag = diag_tp.last.as_ref().unwrap();
    assert_eq!(diag.code, EXIT_THIRD_PARTY_LOCK);
    assert_eq!(diag.reboot_reasons, 16);
    assert_eq!(diag.holders[0].name, "MsMpEng.exe");

    // 4. Originally STOPPED service failing with 40 does NOT call start_service.
    let mut scm_stopped = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    scm_stopped.record = Some(stopped_record.clone());
    let mut tx_stopped = MockInstallTxStore::default();
    let mut diag_stopped = MockDiagStore::default();
    let err = prepare_transaction_with(
        "prepare-install",
        &mut scm_stopped,
        &mut tx_stopped,
        &mut diag_stopped,
        &paths,
        Some(1),
        Some("tx4"),
        |_, _| Ok(()),
        |_| vec![],
        |_| {
            Ok(RmQueryResult {
                reboot_reasons: 0,
                holders: vec![DiagHolder {
                    pid: 1234,
                    name: "MsMpEng.exe".into(),
                    session_id: 0,
                    app_type: "Critical".into(),
                }],
            })
        },
        |_| Ok(false),
        false,
    )
    .unwrap_err();
    assert_eq!(err.exit_code(), EXIT_THIRD_PARTY_LOCK);
    assert_eq!(scm_stopped.calls, vec!["query", "probe", "stop"]);
    assert!(!scm_stopped.record.as_ref().unwrap().was_running);

    // 5. Other-session lock (41) sorts other-session holder FIRST and restarts running service.
    let mut scm_os = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    scm_os.record = Some(running_record.clone());
    let mut tx_os = MockInstallTxStore::default();
    let mut diag_os_store = MockDiagStore::default();
    let err = prepare_transaction_with(
        "prepare-remove",
        &mut scm_os,
        &mut tx_os,
        &mut diag_os_store,
        &paths,
        Some(1),
        Some("tx5"),
        |_, _| Ok(()),
        |_| vec![],
        |target| {
            if target == paths.legacy_app {
                Ok(RmQueryResult {
                    reboot_reasons: 16,
                    holders: vec![
                        DiagHolder {
                            pid: 100,
                            name: "MsMpEng.exe".into(),
                            session_id: 0,
                            app_type: "Critical".into(),
                        },
                        DiagHolder {
                            pid: 4321,
                            name: "tailnet-desk.exe".into(),
                            session_id: 2,
                            app_type: "MainWindow".into(),
                        },
                    ],
                })
            } else {
                Ok(RmQueryResult::default())
            }
        },
        |_| Ok(false),
        false,
    )
    .unwrap_err();
    assert_eq!(err.exit_code(), EXIT_OTHER_SESSION_LOCK);
    assert!(scm_os.calls.contains(&"start".to_owned()));
    let diag_os = diag_os_store.last.as_ref().unwrap();
    assert_eq!(diag_os.code, EXIT_OTHER_SESSION_LOCK);
    assert_eq!(
        diag_os.holders[0].session_id, 2,
        "other-session holder must be prioritized first"
    );

    // 6. RM API error falls back to DELETE lock probe: unlocked => Ok(()), locked => 40 + restart.
    let mut scm_rm_ok = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    scm_rm_ok.record = Some(running_record.clone());
    let mut tx_rm_ok = MockInstallTxStore::default();
    let mut diag_rm_ok = MockDiagStore::default();
    prepare_transaction_with(
        "prepare-install",
        &mut scm_rm_ok,
        &mut tx_rm_ok,
        &mut diag_rm_ok,
        &paths,
        Some(1),
        Some("tx6"),
        |_, _| Ok(()),
        |_| vec![],
        |_| Err(ManageError::failed("RmStartSession failed (351)")),
        |_| Ok(false),
        false,
    )
    .unwrap();
    assert!(tx_rm_ok
        .read_was_running(&paths.service_image_path(), Some("tx6"))
        .unwrap());

    let mut scm_rm_lock = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    scm_rm_lock.record = Some(running_record.clone());
    let mut tx_rm_lock = MockInstallTxStore::default();
    let mut diag_rm_lock = MockDiagStore::default();
    let err_rm_lock = prepare_transaction_with(
        "prepare-install",
        &mut scm_rm_lock,
        &mut tx_rm_lock,
        &mut diag_rm_lock,
        &paths,
        Some(1),
        Some("tx7"),
        |_, _| Ok(()),
        |_| vec![],
        |_| Err(ManageError::failed("RmStartSession failed (351)")),
        |target| Ok(target == paths.legacy_app),
        false,
    )
    .unwrap_err();
    assert_eq!(err_rm_lock.exit_code(), EXIT_THIRD_PARTY_LOCK);
    assert!(scm_rm_lock.calls.contains(&"start".to_owned()));
    assert!(scm_rm_lock.record.as_ref().unwrap().was_running);

    // 7. Clean prepare (0 holders) clears stale diag and retains InstallTx for install/resume.
    let mut scm_ok = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    scm_ok.record = Some(running_record);
    let mut tx_ok = MockInstallTxStore::default();
    let mut diag_ok = MockDiagStore {
        last: Some(InstallDiag {
            code: 40,
            written_unix: 1,
            action: "prepare-install".into(),
            target: String::new(),
            reboot_reasons: 0,
            holders: vec![],
        }),
        clear_count: 0,
    };
    prepare_transaction_with(
        "prepare-install",
        &mut scm_ok,
        &mut tx_ok,
        &mut diag_ok,
        &paths,
        Some(1),
        Some("tx8"),
        |_, _| Ok(()),
        |_| vec![],
        |_| Ok(RmQueryResult::default()),
        |_| Ok(false),
        false,
    )
    .unwrap();
    assert!(diag_ok.last.is_none());
    assert!(!scm_ok.record.as_ref().unwrap().was_running);
    assert!(tx_ok
        .read_was_running(&paths.service_image_path(), Some("tx8"))
        .unwrap());
}

#[test]
fn prepare_to_install_rollback_and_resume_service_never_leave_running_service_stopped() {
    let ws = TempWorkspace::new("prepare-install-e2e");
    let pf = ws.path().join("pf");
    let pd = ws.path().join("pd");
    fs::create_dir_all(&pf).unwrap();
    fs::create_dir_all(&pd).unwrap();
    let paths = ServicePaths::from_roots(pf, pd);
    fs::create_dir_all(&paths.service_dir).unwrap();
    fs::write(&paths.exe, b"old").unwrap();

    let running_record = ServiceRecord {
        binary_path: paths.service_image_path(),
        start_name: "LocalSystem".into(),
        start_type: StartType::Auto,
        was_running: true,
    };

    // Case A: prepare succeeds (service becomes STOPPED) -> install fails on new start ->
    // rollback restores "old" AND restarts service using persisted InstallTx.was_running!
    let mut scm = MockScmBackend::new(Scenario::Start, paths.exe.clone(), false);
    scm.record = Some(running_record.clone());
    let mut tx = MockInstallTxStore::default();
    let mut diag = MockDiagStore::default();
    let mut policy = MockPolicyStore::new();

    prepare_transaction_with(
        "prepare-install",
        &mut scm,
        &mut tx,
        &mut diag,
        &paths,
        Some(1),
        Some("attempt-A"),
        |_, _| Ok(()),
        |_| vec![],
        |_| Ok(RmQueryResult::default()),
        |_| Ok(false),
        false,
    )
    .unwrap();
    assert!(
        !scm.record.as_ref().unwrap().was_running,
        "mock stop must transition service to STOPPED"
    );
    assert!(tx
        .read_was_running(&paths.service_image_path(), Some("attempt-A"))
        .unwrap());

    let err = install_transaction_with(
        &mut scm,
        &mut policy,
        &mut tx,
        &mut diag,
        &paths,
        false,
        Some("attempt-A"),
        None,
        |_| Ok(()),
        |dest| fs::write(dest, b"new").map_err(|e| ManageError::failed(e.to_string())),
    )
    .unwrap_err();
    assert!(err.to_string().contains("Simulated start failure"));
    assert_eq!(fs::read_to_string(&paths.exe).unwrap(), "old");
    assert!(
        scm.record.as_ref().unwrap().was_running,
        "rollback must restart previously running service even though prepare stopped it"
    );
    assert!(
        tx.record.is_none(),
        "InstallTx cleared once rollback restarted"
    );

    // Case B: prepare succeeds -> pre-tx install error (secure_host_dir fails) -> restarts service.
    let mut scm_pre = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    scm_pre.record = Some(running_record.clone());
    let mut tx_pre = MockInstallTxStore::default();
    let mut diag_pre = MockDiagStore::default();
    prepare_transaction_with(
        "prepare-install",
        &mut scm_pre,
        &mut tx_pre,
        &mut diag_pre,
        &paths,
        Some(1),
        Some("attempt-B"),
        |_, _| Ok(()),
        |_| vec![],
        |_| Ok(RmQueryResult::default()),
        |_| Ok(false),
        false,
    )
    .unwrap();
    assert!(!scm_pre.record.as_ref().unwrap().was_running);
    let pre_err = install_transaction_with(
        &mut scm_pre,
        &mut policy,
        &mut tx_pre,
        &mut diag_pre,
        &paths,
        false,
        Some("attempt-B"),
        None,
        |_| Err(ManageError::access_or_policy("ACL denied")),
        |_| Ok(()),
    )
    .unwrap_err();
    assert_eq!(pre_err.exit_code(), EXIT_ACCESS_OR_POLICY);
    assert!(
        scm_pre.record.as_ref().unwrap().was_running,
        "pre-tx install failure must restart service stopped by prepare"
    );

    // Case C: prepare succeeds -> verify-gui fails (44) -> NSIS .onInstFailed calls resume-service ->
    // service restarts, InstallTx clears, and code-44 LastInstallDiag stays intact!
    let mut scm_res = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    scm_res.record = Some(running_record.clone());
    let mut tx_res = MockInstallTxStore::default();
    let mut diag_res = MockDiagStore::default();
    prepare_transaction_with(
        "prepare-install",
        &mut scm_res,
        &mut tx_res,
        &mut diag_res,
        &paths,
        Some(1),
        Some("attempt-C"),
        |_, _| Ok(()),
        |_| vec![],
        |_| Ok(RmQueryResult::default()),
        |_| Ok(false),
        false,
    )
    .unwrap();
    let gui_err =
        verify_gui_binary_with(&paths.legacy_app, &"A".repeat(64), &mut diag_res).unwrap_err();
    assert_eq!(gui_err.exit_code(), EXIT_GUI_HASH_MISMATCH);
    assert!(!scm_res.record.as_ref().unwrap().was_running);

    resume_service_with(&mut scm_res, &mut tx_res, &paths, Some("attempt-C")).unwrap();
    assert!(
        scm_res.record.as_ref().unwrap().was_running,
        "resume-service must restart stopped service"
    );
    assert!(tx_res.record.is_none());
    assert_eq!(
        diag_res.last.as_ref().unwrap().code,
        EXIT_GUI_HASH_MISMATCH,
        "resume-service must preserve LastInstallDiag"
    );

    // Case D: resume-service skips restart when SCM is pending deletion (1072).
    let mut scm_1072 =
        MockScmBackend::new(Scenario::PendingDeleteOnProbe, paths.exe.clone(), false);
    scm_1072.record = Some(ServiceRecord {
        was_running: false,
        ..running_record
    });
    let mut tx_1072 = MockInstallTxStore::default();
    tx_1072
        .record_before_stop(true, &paths.service_image_path(), Some("attempt-D"))
        .unwrap();
    resume_service_with(&mut scm_1072, &mut tx_1072, &paths, Some("attempt-D")).unwrap();
    assert!(!scm_1072.calls.contains(&"start".to_owned()));
    assert!(tx_1072.record.is_none());
}

/// One policy for the installation and for somebody else who changes it meanwhile.
struct SharedPolicy<'a>(&'a std::cell::RefCell<MockPolicyStore>);

impl PolicyStore for SharedPolicy<'_> {
    fn key_exists(&self, key: RegKeyKind) -> Result<bool, ManageError> {
        self.0.borrow().key_exists(key)
    }
    fn ensure_key(&mut self, key: RegKeyKind) -> Result<(), ManageError> {
        self.0.borrow_mut().ensure_key(key)
    }
    fn delete_key(&mut self, key: RegKeyKind) -> Result<(), ManageError> {
        self.0.borrow_mut().delete_key(key)
    }
    fn get_value(&self, key: RegKeyKind, name: &str) -> Result<Option<RegValue>, ManageError> {
        self.0.borrow().get_value(key, name)
    }
    fn set_dword(&mut self, key: RegKeyKind, name: &str, value: u32) -> Result<(), ManageError> {
        self.0.borrow_mut().set_dword(key, name, value)
    }
    fn delete_value(&mut self, key: RegKeyKind, name: &str) -> Result<(), ManageError> {
        self.0.borrow_mut().delete_value(key, name)
    }
}

#[test]
fn an_upgrade_keeps_the_uac_choice_and_an_old_consent_never_turns_the_policy_on() {
    for (asked, turned_off, uac) in [
        (false, false, None),
        (false, true, None),
        (true, true, None),
        (false, false, Some(0)),
        (false, true, Some(0)),
        (true, true, Some(0)),
    ] {
        let ws = TempWorkspace::new("old-consent");
        let paths = ServicePaths::from_roots(ws.path().join("pf"), ws.path().join("pd"));
        fs::create_dir_all(&paths.service_dir).unwrap();
        fs::write(&paths.exe, b"old").unwrap();

        // An earlier setup was allowed to turn the policy on.
        let policy = std::cell::RefCell::new(MockPolicyStore::new());
        {
            let mut store = policy.borrow_mut();
            store
                .policy
                .insert(SAS_VALUE_NAME.into(), RegValue::Dword(1));
            store.state_exists = true;
            for (name, value) in [
                (PRESENT_VALUE_NAME, Some(1)),
                (PRIOR_VALUE_NAME, Some(0)),
                (ALLOW_UAC_VALUE_NAME, uac),
            ] {
                if let Some(value) = value {
                    store.state.insert(name.into(), RegValue::Dword(value));
                }
            }
        }
        let mut backend = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
        backend.record = Some(ServiceRecord {
            binary_path: paths.service_image_path(),
            start_name: "LocalSystem".into(),
            start_type: StartType::Auto,
            was_running: true,
        });
        install_transaction_with(
            &mut backend,
            &mut SharedPolicy(&policy),
            &mut MockInstallTxStore::default(),
            &mut MockDiagStore::default(),
            &paths,
            asked,
            Some("tx-consent"),
            None,
            |_| Ok(()),
            |dest| {
                if turned_off {
                    policy
                        .borrow_mut()
                        .policy
                        .insert(SAS_VALUE_NAME.into(), RegValue::Dword(0));
                }
                fs::write(dest, b"new").map_err(|e| ManageError::failed(e.to_string()))
            },
        )
        .unwrap();

        let store = policy.borrow();
        assert_eq!(
            store.policy.get(SAS_VALUE_NAME),
            Some(&RegValue::Dword(u32::from(asked || !turned_off)))
        );
        // The old consent stands for UAC control, unless the app has turned that off since.
        assert_eq!(
            store.state.get(ALLOW_UAC_VALUE_NAME),
            Some(&RegValue::Dword(uac.unwrap_or(1)))
        );
    }
}

/// The value can be gone while the file is there: some versions deleted it when removed.
#[test]
fn a_consent_never_overrules_a_choice_that_only_the_settings_hold() {
    for (update, asked, has_file) in [
        // A new installation, and one over an earlier consent, with and without a new one.
        (false, true, false),
        (false, true, true),
        (true, true, false),
        (true, true, true),
        (true, false, false),
        (true, false, true),
    ] {
        let ws = TempWorkspace::new("settings-choice");
        let paths = ServicePaths::from_roots(ws.path().join("pf"), ws.path().join("pd"));
        fs::create_dir_all(&paths.service_dir).unwrap();
        fs::create_dir_all(&paths.host_dir).unwrap();
        if has_file {
            fs::write(paths.host_dir.join("host_config.json"), b"off").unwrap();
        }
        let mut policy = MockPolicyStore::new();
        let mut backend = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
        if update {
            fs::write(&paths.exe, b"old").unwrap();
            backend.record = Some(ServiceRecord {
                binary_path: paths.service_image_path(),
                start_name: "LocalSystem".into(),
                start_type: StartType::Auto,
                was_running: true,
            });
            enable_service_policy(&mut policy, false).unwrap();
            policy.state.remove(ALLOW_UAC_VALUE_NAME);
        }
        install_transaction_with(
            &mut backend,
            &mut policy,
            &mut MockInstallTxStore::default(),
            &mut MockDiagStore::default(),
            &paths,
            asked,
            Some("tx-settings"),
            None,
            |_| Ok(()),
            |dest| fs::write(dest, b"new").map_err(|e| ManageError::failed(e.to_string())),
        )
        .unwrap();
        let row = format!("{update} {asked} {has_file}");
        let choice = (!has_file).then_some(RegValue::Dword(u32::from(update)));
        assert_eq!(
            policy.state.get(ALLOW_UAC_VALUE_NAME),
            choice.as_ref(),
            "{row}"
        );
        // The consent for Ctrl+Alt+Del itself counts all the same.
        let sas = policy.policy.get(SAS_VALUE_NAME);
        assert_eq!(sas, Some(&RegValue::Dword(1)), "{row}");
    }
}

#[test]
fn withheld_or_failed_recovery_blocks_resume_service_from_restarting() {
    let ws = TempWorkspace::new("resume-withheld");
    let pf = ws.path().join("pf");
    let pd = ws.path().join("pd");
    fs::create_dir_all(&pf).unwrap();
    fs::create_dir_all(&pd).unwrap();
    let paths = ServicePaths::from_roots(pf, pd);
    fs::create_dir_all(&paths.service_dir).unwrap();
    fs::write(&paths.exe, b"old").unwrap();

    let running_record = ServiceRecord {
        binary_path: paths.service_image_path(),
        start_name: "LocalSystem".into(),
        start_type: StartType::Auto,
        was_running: true,
    };

    // 1. Settings restore failure during rollback withholds restart and blocks resume-service.
    let mut scm_set = MockScmBackend::new(Scenario::Settings, paths.exe.clone(), false);
    scm_set.record = Some(running_record.clone());
    let mut tx_set = MockInstallTxStore::default();
    let mut diag_set = MockDiagStore::default();
    let mut policy_set = MockPolicyStore::new();
    policy_set
        .policy
        .insert(SAS_VALUE_NAME.into(), RegValue::Dword(0));
    policy_set.fail_policy_write = true;

    prepare_transaction_with(
        "prepare-install",
        &mut scm_set,
        &mut tx_set,
        &mut diag_set,
        &paths,
        Some(1),
        Some("tx-set"),
        |_, _| Ok(()),
        |_| vec![],
        |_| Ok(RmQueryResult::default()),
        |_| Ok(false),
        false,
    )
    .unwrap();
    let err = install_transaction_with(
        &mut scm_set,
        &mut policy_set,
        &mut tx_set,
        &mut diag_set,
        &paths,
        true,
        Some("tx-set"),
        None,
        |_| Ok(()),
        |dest| fs::write(dest, b"new").map_err(|e| ManageError::failed(e.to_string())),
    )
    .unwrap_err();
    assert!(err.to_string().contains("Automatic restart withheld"));
    assert!(
        !tx_set.is_auto_resume_allowed(&paths.service_image_path()),
        "AutoResumeAllowed must stay false when settings rollback withheld restart"
    );

    let starts_before = scm_set
        .calls
        .iter()
        .filter(|c| c.as_str() == "start")
        .count();
    resume_service_with(&mut scm_set, &mut tx_set, &paths, Some("tx-set")).unwrap();
    let starts_after = scm_set
        .calls
        .iter()
        .filter(|c| c.as_str() == "start")
        .count();
    assert_eq!(
        starts_before, starts_after,
        "resume-service must not restart when settings rollback withheld restart"
    );

    // 2. Simulated mid-copy crash by Attempt A leaving AutoResumeAllowed == false:
    //    - Attempt A's resume-service: 0 starts, prohibition preserved.
    //    - Retry Attempt B failing prepare with 40: 0 starts, prohibition STILL preserved.
    //    - Retry Attempt B2 passing prepare then failing verify-gui (44) -> resume-service: 0 starts!
    //    - Retry Attempt C succeeding install: commits RUNNING and clears InstallTx!
    let mut scm_crash = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    scm_crash.record = Some(ServiceRecord {
        was_running: false,
        ..running_record.clone()
    });
    let mut tx_crash = MockInstallTxStore::default();
    tx_crash
        .record_before_stop(true, &paths.service_image_path(), Some("tx-crash-A"))
        .unwrap();
    tx_crash
        .set_auto_resume_allowed(false, &paths.service_image_path(), Some("tx-crash-A"))
        .unwrap();

    // 2a. Same-ID resume-service does not start and preserves prohibition.
    resume_service_with(&mut scm_crash, &mut tx_crash, &paths, Some("tx-crash-A")).unwrap();
    assert!(!scm_crash.calls.contains(&"start".to_owned()));
    assert!(!tx_crash.is_auto_resume_allowed(&paths.service_image_path()));
    assert!(tx_crash.record.is_some());

    // 2b. Retry Attempt B hits 40 in prepare: MUST preserve prohibition and perform 0 starts!
    let mut diag_b = MockDiagStore::default();
    let err_b = prepare_transaction_with(
        "prepare-install",
        &mut scm_crash,
        &mut tx_crash,
        &mut diag_b,
        &paths,
        Some(1),
        Some("tx-retry-B"),
        |_, _| Ok(()),
        |_| vec![],
        |_| {
            Ok(RmQueryResult {
                reboot_reasons: 0,
                holders: vec![DiagHolder {
                    pid: 1234,
                    name: "MsMpEng.exe".into(),
                    session_id: 0,
                    app_type: "Critical".into(),
                }],
            })
        },
        |_| Ok(false),
        false,
    )
    .unwrap_err();
    assert_eq!(err_b.exit_code(), EXIT_THIRD_PARTY_LOCK);
    assert!(
        !scm_crash.calls.contains(&"start".to_owned()),
        "retry B prepare failure must NOT restart unrecovered crashed service"
    );
    assert!(!tx_crash.is_auto_resume_allowed(&paths.service_image_path()));

    // 2c. Retry Attempt B2 passes prepare, fails verify-gui (44), then calls resume-service: 0 starts!
    prepare_transaction_with(
        "prepare-install",
        &mut scm_crash,
        &mut tx_crash,
        &mut diag_b,
        &paths,
        Some(1),
        Some("tx-retry-B2"),
        |_, _| Ok(()),
        |_| vec![],
        |_| Ok(RmQueryResult::default()),
        |_| Ok(false),
        false,
    )
    .unwrap();
    let gui_err =
        verify_gui_binary_with(&paths.legacy_app, &"A".repeat(64), &mut diag_b).unwrap_err();
    assert_eq!(gui_err.exit_code(), EXIT_GUI_HASH_MISMATCH);
    resume_service_with(&mut scm_crash, &mut tx_crash, &paths, Some("tx-retry-B2")).unwrap();
    assert!(
        !scm_crash.calls.contains(&"start".to_owned()),
        "retry B2 resume-service must NOT restart unrecovered crashed service"
    );
    assert!(!tx_crash.is_auto_resume_allowed(&paths.service_image_path()));

    // 2d. Retry Attempt C completes full install -> commits RUNNING and clears InstallTx!
    let mut policy_c = MockPolicyStore::new();
    install_transaction_with(
        &mut scm_crash,
        &mut policy_c,
        &mut tx_crash,
        &mut diag_b,
        &paths,
        false,
        Some("tx-retry-B2"),
        None,
        |_| Ok(()),
        |dest| fs::write(dest, b"recovered-new").map_err(|e| ManageError::failed(e.to_string())),
    )
    .unwrap();
    assert!(tx_crash.record.is_none());
    assert!(scm_crash.record.as_ref().unwrap().was_running);

    // 3. Image recovery failure (43, locked new exe) keeps AutoResumeAllowed=false and blocks resume.
    fs::write(&paths.exe, b"old").unwrap();
    let mut scm_img = MockScmBackend::new(Scenario::Start, paths.exe.clone(), false);
    scm_img.record = Some(running_record.clone());
    let mut tx_img = MockInstallTxStore::default();
    let mut diag_img = MockDiagStore::default();
    let mut policy_ok = MockPolicyStore::new();
    prepare_transaction_with(
        "prepare-install",
        &mut scm_img,
        &mut tx_img,
        &mut diag_img,
        &paths,
        Some(1),
        Some("tx-img43"),
        |_, _| Ok(()),
        |_| vec![],
        |_| Ok(RmQueryResult::default()),
        |_| Ok(false),
        false,
    )
    .unwrap();
    let mut held_new_exe: Option<File> = None;
    let img_err = install_transaction_with(
        &mut scm_img,
        &mut policy_ok,
        &mut tx_img,
        &mut diag_img,
        &paths,
        false,
        Some("tx-img43"),
        None,
        |_| Ok(()),
        |dest| {
            fs::write(dest, b"new").map_err(|e| ManageError::failed(e.to_string()))?;
            // Lock new exe without FILE_SHARE_DELETE so rollback delete fails with 43.
            held_new_exe = Some(
                OpenOptions::new()
                    .read(true)
                    .share_mode(FILE_SHARE_READ.0)
                    .open(dest)
                    .unwrap(),
            );
            Ok(())
        },
    )
    .unwrap_err();
    assert_eq!(img_err.exit_code(), EXIT_SERVICE_BACKUP_STATE);
    assert!(!tx_img.is_auto_resume_allowed(&paths.service_image_path()));
    drop(held_new_exe);
    let img_starts_before = scm_img
        .calls
        .iter()
        .filter(|c| c.as_str() == "start")
        .count();
    resume_service_with(&mut scm_img, &mut tx_img, &paths, Some("tx-img43")).unwrap();
    let img_starts_after = scm_img
        .calls
        .iter()
        .filter(|c| c.as_str() == "start")
        .count();
    assert_eq!(
        img_starts_before, img_starts_after,
        "resume-service must not restart unrecovered image after 43"
    );

    // 4. Write failure on `set_auto_resume_allowed(false)` aborts BEFORE moving or copying any file!
    let _ = fs::remove_file(&paths.backup);
    fs::write(&paths.exe, b"old-untouched").unwrap();
    let mut scm_wf = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    scm_wf.record = Some(ServiceRecord {
        was_running: false,
        ..running_record
    });
    let mut tx_wf = MockInstallTxStore::default();
    tx_wf
        .record_before_stop(true, &paths.service_image_path(), Some("tx-wf"))
        .unwrap();
    tx_wf.fail_auto_resume_write = true;
    let mut diag_wf = MockDiagStore::default();
    let mut copy_invoked = false;
    let wf_err = install_transaction_with(
        &mut scm_wf,
        &mut policy_ok,
        &mut tx_wf,
        &mut diag_wf,
        &paths,
        false,
        Some("tx-wf"),
        None,
        |_| Ok(()),
        |dest| {
            copy_invoked = true;
            fs::write(dest, b"should-not-write").map_err(|e| ManageError::failed(e.to_string()))
        },
    )
    .unwrap_err();
    assert_eq!(wf_err.exit_code(), EXIT_ACCESS_OR_POLICY);
    assert!(
        !copy_invoked,
        "copy_payload must never run if AutoResumeAllowed=0 write fails"
    );
    assert_eq!(fs::read_to_string(&paths.exe).unwrap(), "old-untouched");
    assert!(!paths.backup.exists());
}

#[test]
fn unusable_backup_before_image_mutation_restarts_the_original_service() {
    for locked_file in [true, false] {
        let ws = TempWorkspace::new("backup-untouched");
        let pf = ws.path().join("pf");
        let pd = ws.path().join("pd");
        fs::create_dir_all(&pf).unwrap();
        fs::create_dir_all(&pd).unwrap();
        let paths = ServicePaths::from_roots(pf, pd);
        fs::create_dir_all(&paths.service_dir).unwrap();
        fs::write(&paths.exe, b"old").unwrap();
        let held = if locked_file {
            fs::write(&paths.backup, b"stale").unwrap();
            // No FILE_SHARE_DELETE: neither deleting nor renaming can succeed.
            Some(
                OpenOptions::new()
                    .read(true)
                    .share_mode(FILE_SHARE_READ.0)
                    .open(&paths.backup)
                    .unwrap(),
            )
        } else {
            fs::create_dir(&paths.backup).unwrap();
            None
        };

        let image = paths.service_image_path();
        for forbidden_before in [false, true] {
            // `prepare-install` has already stopped the service.
            let mut scm = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
            scm.record = Some(ServiceRecord {
                binary_path: image.clone(),
                start_name: "LocalSystem".into(),
                start_type: StartType::Auto,
                was_running: false,
            });
            let mut tx = MockInstallTxStore::default();
            tx.record_before_stop(true, &image, Some("tx-bak")).unwrap();
            if forbidden_before {
                tx.set_auto_resume_allowed(false, &image, Some("tx-bak"))
                    .unwrap();
            }
            let err = install_transaction_with(
                &mut scm,
                &mut MockPolicyStore::new(),
                &mut tx,
                &mut MockDiagStore::default(),
                &paths,
                false,
                Some("tx-bak"),
                None,
                |_| Ok(()),
                |_| panic!("the payload must not be copied"),
            )
            .unwrap_err();
            assert_eq!(err.exit_code(), EXIT_SERVICE_BACKUP_STATE);
            assert_eq!(fs::read_to_string(&paths.exe).unwrap(), "old");
            // An earlier crash's prohibition still wins.
            assert_eq!(scm.calls.contains(&"start".to_owned()), !forbidden_before);
            assert_eq!(tx.record.is_some(), forbidden_before);
        }
        drop(held);
    }
}

#[test]
fn stop_timeout_delayed_running_to_stop_pending_to_stopped_preserves_and_resumes() {
    let ws = TempWorkspace::new("stop-delayed-42");
    let pf = ws.path().join("pf");
    let pd = ws.path().join("pd");
    fs::create_dir_all(&pf).unwrap();
    fs::create_dir_all(&pd).unwrap();
    let paths = ServicePaths::from_roots(pf, pd);
    fs::create_dir_all(&paths.service_dir).unwrap();
    fs::write(&paths.exe, b"old").unwrap();

    // 1. ControlService(STOP) times out (42) while SCM still initially reports RUNNING.
    //    `prepare` MUST mark `StopTimedOut = true` and MUST NOT clear `InstallTx` on RUNNING!
    let mut scm = MockScmBackend::new(Scenario::StopTimeoutStillRunning, paths.exe.clone(), false);
    scm.record = Some(ServiceRecord {
        binary_path: paths.service_image_path(),
        start_name: "LocalSystem".into(),
        start_type: StartType::Auto,
        was_running: true,
    });
    let mut tx = MockInstallTxStore::default();
    let mut diag = MockDiagStore::default();

    let err = prepare_transaction_with_resume_wait(
        "prepare-install",
        &mut scm,
        &mut tx,
        &mut diag,
        &paths,
        Some(1),
        Some("tx-delayed"),
        |_, _| Ok(()),
        |_| vec![],
        |_| Ok(RmQueryResult::default()),
        |_| Ok(false),
        false,
        Duration::from_millis(20),
        Duration::from_millis(5),
    )
    .unwrap_err();
    assert_eq!(err.exit_code(), EXIT_SERVICE_STOP_TIMEOUT);
    assert!(!scm.calls.contains(&"start".to_owned()));
    let stored = tx
        .record
        .as_ref()
        .expect("InstallTx must survive initial RUNNING observation after stop timeout 42");
    assert!(stored.was_running);
    assert!(stored.stop_timed_out);

    // 2. First resume-service still observes only RUNNING (delayed STOP still in flight) ->
    //    MUST NOT clear InstallTx prematurely!
    resume_service_with_wait(
        &mut scm,
        &mut tx,
        &paths,
        Some("tx-delayed"),
        Duration::from_millis(15),
        Duration::from_millis(5),
    )
    .unwrap();
    assert!(!scm.calls.contains(&"start".to_owned()));
    assert!(tx.record.is_some());

    // 3. Delayed STOP now takes effect: RUNNING -> STOP_PENDING -> STOP_PENDING -> STOPPED.
    //    resume-service waits through the transition, calls start_service(), confirms RUNNING,
    //    and clears InstallTx ONLY after the restart succeeds!
    scm.scenario = Scenario::Success;
    scm.run_state_sequence = VecDeque::from([
        ServiceRunState::Running,
        ServiceRunState::StopPending,
        ServiceRunState::StopPending,
        ServiceRunState::Stopped,
    ]);
    resume_service_with_wait(
        &mut scm,
        &mut tx,
        &paths,
        Some("tx-delayed"),
        Duration::from_millis(500),
        Duration::from_millis(5),
    )
    .unwrap();
    assert!(scm.calls.contains(&"start".to_owned()));
    assert!(scm.record.as_ref().unwrap().was_running);
    assert!(tx.record.is_none());
}

#[test]
fn stop_pending_after_42_preserves_install_tx_and_resumes_once_stopped() {
    let ws = TempWorkspace::new("stop-pending-42");
    let pf = ws.path().join("pf");
    let pd = ws.path().join("pd");
    fs::create_dir_all(&pf).unwrap();
    fs::create_dir_all(&pd).unwrap();
    let paths = ServicePaths::from_roots(pf, pd);
    fs::create_dir_all(&paths.service_dir).unwrap();
    fs::write(&paths.exe, b"old").unwrap();

    let running_record = ServiceRecord {
        binary_path: paths.service_image_path(),
        start_name: "LocalSystem".into(),
        start_type: StartType::Auto,
        was_running: true,
    };

    // 1. Stop times out (42) while service stays STOP_PENDING beyond the wait window ->
    // InstallTx MUST remain intact so a subsequent resume-service / retry can still recover.
    let mut scm = MockScmBackend::new(Scenario::StopTimeoutPending, paths.exe.clone(), false);
    scm.record = Some(running_record);
    scm.stop_pending_polls = 100;
    let mut tx = MockInstallTxStore::default();
    let mut diag = MockDiagStore::default();

    let err = prepare_transaction_with_resume_wait(
        "prepare-install",
        &mut scm,
        &mut tx,
        &mut diag,
        &paths,
        Some(1),
        Some("tx-42"),
        |_, _| Ok(()),
        |_| vec![],
        |_| Ok(RmQueryResult::default()),
        |_| Ok(false),
        false,
        Duration::from_millis(20),
        Duration::from_millis(5),
    )
    .unwrap_err();
    assert_eq!(err.exit_code(), EXIT_SERVICE_STOP_TIMEOUT);
    assert!(!scm.calls.contains(&"start".to_owned()));
    assert!(
        tx.read_was_running(&paths.service_image_path(), Some("tx-42"))
            .unwrap(),
        "InstallTx must be preserved while service is still STOP_PENDING"
    );

    // 2. First resume-service call still sees STOP_PENDING -> preserves InstallTx.
    resume_service_with_wait(
        &mut scm,
        &mut tx,
        &paths,
        Some("tx-42"),
        Duration::from_millis(15),
        Duration::from_millis(5),
    )
    .unwrap();
    assert!(!scm.calls.contains(&"start".to_owned()));
    assert!(tx.record.is_some());

    // 3. Service finishes transitioning STOP_PENDING -> STOPPED after 2 polls ->
    // resume-service starts it, confirms RUNNING, and clears InstallTx!
    scm.scenario = Scenario::Success;
    scm.stop_pending_polls = 2;
    resume_service_with_wait(
        &mut scm,
        &mut tx,
        &paths,
        Some("tx-42"),
        Duration::from_millis(500),
        Duration::from_millis(5),
    )
    .unwrap();
    assert!(scm.calls.contains(&"start".to_owned()));
    assert!(scm.record.as_ref().unwrap().was_running);
    assert!(tx.record.is_none());
}

#[test]
fn tx_id_isolates_concurrent_or_stale_resume_service_attempts() {
    let ws = TempWorkspace::new("tx-id-isolation");
    let pf = ws.path().join("pf");
    let pd = ws.path().join("pd");
    fs::create_dir_all(&pf).unwrap();
    fs::create_dir_all(&pd).unwrap();
    let paths = ServicePaths::from_roots(pf, pd);
    fs::create_dir_all(&paths.service_dir).unwrap();
    fs::write(&paths.exe, b"old").unwrap();

    let mut scm = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    scm.record = Some(ServiceRecord {
        binary_path: paths.service_image_path(),
        start_name: "LocalSystem".into(),
        start_type: StartType::Auto,
        was_running: false,
    });
    let mut tx = MockInstallTxStore::default();
    tx.record_before_stop(true, &paths.service_image_path(), Some("tx-newer"))
        .unwrap();

    // A stale window from `tx-older` MUST NOT restart the service or clear `tx-newer`'s record.
    resume_service_with(&mut scm, &mut tx, &paths, Some("tx-older")).unwrap();
    assert!(scm.calls.is_empty());
    assert_eq!(
        tx.record.as_ref().and_then(|r| r.tx_id.as_deref()),
        Some("tx-newer")
    );

    // Matching `tx-newer` DOES restart the service and clears InstallTx.
    resume_service_with(&mut scm, &mut tx, &paths, Some("tx-newer")).unwrap();
    assert!(scm.calls.contains(&"start".to_owned()));
    assert!(scm.record.as_ref().unwrap().was_running);
    assert!(tx.record.is_none());
}

#[test]
fn win32_install_lock_and_readonly_rm_query_work_live() {
    // CLI lock uses an Admin-bound private namespace distinct from parent NSIS
    // (`TailnetDeskSetupBoundary` / `TailnetDeskSetupTx`) and never uses `Global\`.
    assert_eq!(INSTALL_LOCK_BOUNDARY_NAME, "TailnetDeskManageBoundary");
    assert_eq!(INSTALL_MUTEX_NAME, "TailnetDeskManageCli");
    assert!(!INSTALL_MUTEX_NAME.starts_with(r"Global\"));

    // Path normalization strips extended prefix and lowercases.
    assert_eq!(
        normalize_win32_path(Path::new(
            r"\\?\C:\Program Files\TailnetDesk\tailnet-desk.exe"
        )),
        normalize_win32_path(Path::new(r"c:/program files/TailnetDesk/tailnet-desk.exe"))
    );

    // Non-admin processes cannot pre-create or squat the Admin-bound private namespace.
    if !crate::desktop::is_elevated_admin_or_system() {
        let err = acquire_install_lock()
            .err()
            .expect("non-admin must be denied access to Admin-bound install lock namespace");
        assert_eq!(err.exit_code(), EXIT_ACCESS_OR_POLICY);
    }

    // Clone the current user's SID bytes (4-byte aligned via Vec<u32>) so we can exercise
    // the exact Win32 Private Namespace lock path live without elevation.
    let user_sid_words: Vec<u32> = crate::desktop::with_token_user(|user| {
        // SAFETY: `user.User.Sid` is valid for the duration of `with_token_user`.
        unsafe {
            let len = GetLengthSid(user.User.Sid) as usize;
            let mut words = vec![0u32; len.div_ceil(size_of::<u32>())];
            std::ptr::copy_nonoverlapping(
                user.User.Sid.0.cast::<u8>(),
                words.as_mut_ptr().cast::<u8>(),
                len,
            );
            words
        }
    })
    .unwrap();
    let user_psid = |words: &[u32]| PSID(words.as_ptr().cast_mut().cast());

    let boundary = format!("TailnetDeskTestBoundary-{:016x}", rand::random::<u64>());
    let guard = acquire_private_lock(
        &boundary,
        INSTALL_MUTEX_NAME,
        user_psid(&user_sid_words),
        500,
        false,
    )
    .unwrap();

    // Contention within the SAME boundary + SID returns EXIT_SERVICE_STOP_TIMEOUT (42).
    let boundary_child = boundary.clone();
    let sid_child = user_sid_words.clone();
    let err = std::thread::spawn(move || {
        acquire_private_lock(
            &boundary_child,
            INSTALL_MUTEX_NAME,
            PSID(sid_child.as_ptr().cast_mut().cast()),
            50,
            false,
        )
        .err()
    })
    .join()
    .unwrap()
    .expect("second holder must time out while first lock is held");
    assert_eq!(err.exit_code(), EXIT_SERVICE_STOP_TIMEOUT);

    // A private namespace with the SAME boundary name and SAME mutex name but a DIFFERENT
    // SID (`WinAuthenticatedUserSid`) lives in an isolated kernel namespace and never collides.
    let mut auth_sid_buf = [0u32; 17];
    let mut auth_sid_size = size_of_val(&auth_sid_buf) as u32;
    let auth_sid = PSID(auth_sid_buf.as_mut_ptr().cast());
    unsafe {
        CreateWellKnownSid(WinAuthenticatedUserSid, None, auth_sid, &mut auth_sid_size).unwrap();
    }
    let isolated_guard =
        acquire_private_lock(&boundary, INSTALL_MUTEX_NAME, auth_sid, 100, false).unwrap();
    drop(isolated_guard);

    drop(guard);
    // Re-acquiring succeeds once released.
    let _guard2 = acquire_private_lock(
        &boundary,
        INSTALL_MUTEX_NAME,
        user_psid(&user_sid_words),
        500,
        false,
    )
    .unwrap();

    // Real read-only Restart Manager query and fallback DELETE probe work live.
    let ws = TempWorkspace::new("rm-live");
    let sample = ws.path().join("sample.bin");
    fs::write(&sample, b"hello").unwrap();
    let rm = query_rm_holders_readonly(&sample).unwrap();
    assert!(rm.holders.is_empty());
    assert!(!probe_file_delete_locked(&sample).unwrap());

    // Holding FILE_SHARE_READ without FILE_SHARE_DELETE is detected as locked by fallback probe.
    let lock_handle = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(&sample)
        .unwrap();
    assert!(probe_file_delete_locked(&sample).unwrap());
    drop(lock_handle);
}

#[test]
fn record_before_stop_read_failure_preserves_forbid_and_blocks_restart() {
    let ws = TempWorkspace::new("tx-read-err-forbid");
    let pf = ws.path().join("pf");
    let pd = ws.path().join("pd");
    fs::create_dir_all(&pf).unwrap();
    fs::create_dir_all(&pd).unwrap();
    let paths = ServicePaths::from_roots(pf, pd);
    fs::create_dir_all(&paths.service_dir).unwrap();
    fs::write(&paths.exe, b"old").unwrap();

    // 1. Attempt A crashed mid-mutation leaving WasRunning=1, AutoResumeAllowed=0.
    //    Retry B's prepare reads InstallTx on call #1 (succeeds), then the 2nd read inside
    //    `record_before_stop()` fails transiently: MUST abort before overwriting AutoResumeAllowed=1,
    //    keep Attempt A's prohibition intact, and execute 0 stops / 0 starts.
    let mut scm = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    scm.record = Some(ServiceRecord {
        binary_path: paths.service_image_path(),
        start_name: "LocalSystem".into(),
        start_type: StartType::Auto,
        was_running: false,
    });
    let mut tx = MockInstallTxStore::default();
    tx.record_before_stop(true, &paths.service_image_path(), Some("tx-crash-A"))
        .unwrap();
    tx.set_auto_resume_allowed(false, &paths.service_image_path(), Some("tx-crash-A"))
        .unwrap();
    tx.read_calls.set(0);
    tx.fail_read_on_call = Some(2);
    let mut diag = MockDiagStore::default();

    let err = prepare_transaction_with(
        "prepare-install",
        &mut scm,
        &mut tx,
        &mut diag,
        &paths,
        Some(1),
        Some("tx-retry-B"),
        |_, _| Ok(()),
        |_| vec![],
        |_| {
            Ok(RmQueryResult {
                reboot_reasons: 0,
                holders: vec![DiagHolder {
                    pid: 9001,
                    session_id: 1,
                    name: "ThirdParty.exe".into(),
                    app_type: "OtherWindow".into(),
                }],
            })
        },
        |_| Ok(false),
        false,
    )
    .unwrap_err();
    assert_eq!(err.exit_code(), EXIT_ACCESS_OR_POLICY);
    assert!(
        !scm.calls.contains(&"stop".to_owned()),
        "prepare must abort before stopping when record_before_stop read fails"
    );
    assert!(
        !scm.calls.contains(&"start".to_owned()),
        "prepare must never restart when existing AutoResumeAllowed could not be verified"
    );
    tx.fail_read_on_call = None;
    let preserved = tx
        .record
        .as_ref()
        .expect("Attempt A InstallTx must remain intact");
    assert!(!preserved.auto_resume_allowed);
    assert!(preserved.was_running);
    assert_eq!(preserved.tx_id.as_deref(), Some("tx-crash-A"));

    // 2. When `resume-service` hits a read error on InstallTx, it must neither restart nor clear.
    tx.fail_all_reads = true;
    let clears_before = tx.clear_count;
    resume_service_with(&mut scm, &mut tx, &paths, Some("tx-crash-A")).unwrap();
    assert!(!scm.calls.contains(&"start".to_owned()));
    assert_eq!(tx.clear_count, clears_before);
    assert!(tx.record.is_some());
    tx.fail_all_reads = false;

    // 3. Same 2nd-read transient failure inside `install_transaction_with` -> `record_before_stop()`
    //    must abort without calling stop/start/copy and without clearing Attempt A's prohibition.
    let mut scm_inst = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    scm_inst.record = Some(ServiceRecord {
        binary_path: paths.service_image_path(),
        start_name: "LocalSystem".into(),
        start_type: StartType::Auto,
        was_running: false,
    });
    let mut policy = MockPolicyStore::new();
    let mut diag_inst = MockDiagStore::default();
    tx.read_calls.set(0);
    tx.fail_read_on_call = Some(2);
    let mut copy_invoked = false;
    let inst_err = install_transaction_with(
        &mut scm_inst,
        &mut policy,
        &mut tx,
        &mut diag_inst,
        &paths,
        false,
        Some("tx-crash-A"),
        None,
        |_| Ok(()),
        |dest| {
            copy_invoked = true;
            fs::write(dest, b"new").map_err(|e| ManageError::failed(e.to_string()))
        },
    )
    .unwrap_err();
    assert_eq!(inst_err.exit_code(), EXIT_ACCESS_OR_POLICY);
    assert!(!copy_invoked);
    assert!(!scm_inst.calls.contains(&"stop".to_owned()));
    assert!(!scm_inst.calls.contains(&"start".to_owned()));
    tx.fail_read_on_call = None;
    assert!(!tx.record.as_ref().unwrap().auto_resume_allowed);
}

#[test]
fn stop_timed_out_prewrite_failure_aborts_stop_and_read_failure_preserves_install_tx() {
    let ws = TempWorkspace::new("stop-flag-io-err");
    let pf = ws.path().join("pf");
    let pd = ws.path().join("pd");
    fs::create_dir_all(&pf).unwrap();
    fs::create_dir_all(&pd).unwrap();
    let paths = ServicePaths::from_roots(pf, pd);
    fs::create_dir_all(&paths.service_dir).unwrap();
    fs::write(&paths.exe, b"old").unwrap();

    let running_record = ServiceRecord {
        binary_path: paths.service_image_path(),
        start_name: "LocalSystem".into(),
        start_type: StartType::Auto,
        was_running: true,
    };

    // 1. Pre-write failure on `set_stop_timed_out(true)` in `prepare` aborts BEFORE sending STOP.
    let mut scm_prep = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    scm_prep.record = Some(running_record.clone());
    let mut tx_prep = MockInstallTxStore {
        fail_stop_timed_out_write: true,
        ..MockInstallTxStore::default()
    };
    let mut diag_prep = MockDiagStore::default();
    let prep_err = prepare_transaction_with_resume_wait(
        "prepare-install",
        &mut scm_prep,
        &mut tx_prep,
        &mut diag_prep,
        &paths,
        Some(1),
        Some("tx-prewrite-fail"),
        |_, _| Ok(()),
        |_| vec![],
        |_| Ok(RmQueryResult::default()),
        |_| Ok(false),
        false,
        Duration::from_millis(20),
        Duration::from_millis(5),
    )
    .unwrap_err();
    assert_eq!(prep_err.exit_code(), EXIT_ACCESS_OR_POLICY);
    assert!(
        !scm_prep.calls.contains(&"stop".to_owned()),
        "ControlService(STOP) must never be sent if pre-writing StopTimedOut fails"
    );
    assert!(!scm_prep.calls.contains(&"start".to_owned()));

    // 2. Pre-write failure on `set_stop_timed_out(true)` in standalone `install` also aborts
    //    BEFORE sending STOP or mutating files.
    let mut scm_inst = MockScmBackend::new(Scenario::Success, paths.exe.clone(), false);
    scm_inst.record = Some(running_record.clone());
    let mut tx_inst = MockInstallTxStore {
        fail_stop_timed_out_write: true,
        ..MockInstallTxStore::default()
    };
    let mut diag_inst = MockDiagStore::default();
    let mut policy_inst = MockPolicyStore::new();
    let mut copy_invoked = false;
    let inst_err = install_transaction_with(
        &mut scm_inst,
        &mut policy_inst,
        &mut tx_inst,
        &mut diag_inst,
        &paths,
        false,
        Some("tx-inst-prewrite"),
        None,
        |_| Ok(()),
        |dest| {
            copy_invoked = true;
            fs::write(dest, b"new").map_err(|e| ManageError::failed(e.to_string()))
        },
    )
    .unwrap_err();
    assert_eq!(inst_err.exit_code(), EXIT_ACCESS_OR_POLICY);
    assert!(!scm_inst.calls.contains(&"stop".to_owned()));
    assert!(!scm_inst.calls.contains(&"start".to_owned()));
    assert!(!copy_invoked);
    assert_eq!(fs::read_to_string(&paths.exe).unwrap(), "old");

    // 3. Even if `StopTimedOut` value read fails (missing/unreadable in registry -> fails closed
    //    to `true`) and subsequent flag writes also fail, initial RUNNING MUST preserve InstallTx,
    //    and InstallTx is deleted ONLY after delayed RUNNING -> STOP_PENDING -> STOPPED + restart!
    let mut scm_rd =
        MockScmBackend::new(Scenario::StopTimeoutStillRunning, paths.exe.clone(), false);
    scm_rd.record = Some(running_record);
    let mut tx_rd = MockInstallTxStore::default();
    let mut diag_rd = MockDiagStore::default();
    let err42 = prepare_transaction_with_resume_wait(
        "prepare-install",
        &mut scm_rd,
        &mut tx_rd,
        &mut diag_rd,
        &paths,
        Some(1),
        Some("tx-flag-rd-err"),
        |_, _| Ok(()),
        |_| vec![],
        |_| Ok(RmQueryResult::default()),
        |_| Ok(false),
        false,
        Duration::from_millis(20),
        Duration::from_millis(5),
    )
    .unwrap_err();
    assert_eq!(err42.exit_code(), EXIT_SERVICE_STOP_TIMEOUT);
    assert!(
        tx_rd
            .record
            .as_ref()
            .expect("InstallTx preserved")
            .stop_timed_out,
        "StopTimedOut=1 must already be persisted before STOP ran"
    );

    // Simulate the stored flag becoming unreadable (or missing -> fail-closed `true`) and
    // any further flag writes failing.
    tx_rd.record.as_mut().unwrap().stop_timed_out = false;
    tx_rd.fail_stop_timed_out_read = true;
    tx_rd.fail_stop_timed_out_write = true;

    // Initial RUNNING poll while StopTimedOut read fails MUST preserve InstallTx!
    resume_service_with_wait(
        &mut scm_rd,
        &mut tx_rd,
        &paths,
        Some("tx-flag-rd-err"),
        Duration::from_millis(15),
        Duration::from_millis(5),
    )
    .unwrap();
    assert!(!scm_rd.calls.contains(&"start".to_owned()));
    assert!(
        tx_rd.record.is_some(),
        "StopTimedOut read failure must fail closed and preserve InstallTx on initial RUNNING"
    );

    // Delayed RUNNING -> STOP_PENDING -> STOP_PENDING -> STOPPED arrives -> resume-service
    // restarts the service, confirms RUNNING, and ONLY THEN deletes InstallTx!
    scm_rd.scenario = Scenario::Success;
    scm_rd.run_state_sequence = VecDeque::from([
        ServiceRunState::Running,
        ServiceRunState::StopPending,
        ServiceRunState::StopPending,
        ServiceRunState::Stopped,
    ]);
    resume_service_with_wait(
        &mut scm_rd,
        &mut tx_rd,
        &paths,
        Some("tx-flag-rd-err"),
        Duration::from_millis(500),
        Duration::from_millis(5),
    )
    .unwrap();
    assert!(scm_rd.calls.contains(&"start".to_owned()));
    assert!(scm_rd.record.as_ref().unwrap().was_running);
    assert!(tx_rd.record.is_none());
}
