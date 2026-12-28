use super::*;
use crate::manage::application::{recover, Update, FILES};

struct Bundle {
    _workspace: TempWorkspace,
    paths: ServicePaths,
    stage: PathBuf,
    backend: MockScmBackend,
    tx: MockInstallTxStore,
    diag: MockDiagStore,
}

impl Bundle {
    fn new(previously_running: Option<bool>, scenario: Scenario) -> Self {
        let workspace = TempWorkspace::new("bundle");
        let paths = ServicePaths::from_roots(
            workspace.path().join("Program Files"),
            workspace.path().join("ProgramData"),
        );
        let stage = paths.program_files.join("ns1234.tmp.tnd").join("app");
        fs::create_dir_all(&stage).unwrap();
        let mut backend = MockScmBackend::new(scenario, paths.exe.clone(), false);
        if let Some(was_running) = previously_running {
            fs::create_dir_all(&paths.service_dir).unwrap();
            fs::write(&paths.exe, b"old").unwrap();
            backend.record = Some(ServiceRecord {
                binary_path: paths.service_image_path(),
                start_name: "LocalSystem".into(),
                start_type: StartType::Demand,
                was_running,
            });
        }
        for name in FILES {
            if previously_running.is_some() {
                fs::write(paths.base.join(name), format!("1.1.0 {name}")).unwrap();
            }
            fs::write(stage.join(name), format!("1.4.0 {name}")).unwrap();
        }
        Self {
            _workspace: workspace,
            paths,
            stage,
            backend,
            tx: MockInstallTxStore::default(),
            diag: MockDiagStore::default(),
        }
    }

    fn restage(&mut self) {
        self.stage = self.paths.program_files.join("retry.tmp.tnd").join("app");
        fs::create_dir_all(&self.stage).unwrap();
        for name in FILES {
            fs::write(self.stage.join(name), format!("1.4.0 {name}")).unwrap();
        }
    }

    fn prepare(&mut self) -> Result<Update, ManageError> {
        Update::prepare(
            &self.paths,
            self.stage.clone(),
            &sha256_hex(b"1.4.0 tailnet-desk.exe"),
            &sha256_hex(b"new"),
            &mut self.diag,
            &mut self.tx,
            Some("upgrade"),
        )
    }

    fn preflight(&mut self, action: &str) -> Result<(), ManageError> {
        prepare_transaction_with(
            action,
            &mut self.backend,
            &mut self.tx,
            &mut self.diag,
            &self.paths,
            Some(1),
            Some("upgrade"),
            |_, _| Ok(()),
            |_| vec![],
            |_| Ok(RmQueryResult::default()),
            probe_file_delete_locked,
            false,
        )
    }

    fn install(&mut self, fail_policy: bool) -> Result<(), ManageError> {
        self.preflight("prepare-install")?;
        let update = self.prepare()?;
        self.install_prepared(update, fail_policy)
    }

    fn install_prepared(&mut self, update: Update, fail_policy: bool) -> Result<(), ManageError> {
        let mut policy = MockPolicyStore::new();
        policy.fail_policy_write = fail_policy;
        let replacement = self.stage.with_file_name("service.new");
        fs::write(&replacement, b"new").unwrap();
        install_transaction_with(
            &mut self.backend,
            &mut policy,
            &mut self.tx,
            &mut self.diag,
            &self.paths,
            fail_policy,
            Some("upgrade"),
            Some(update),
            |_| Ok(()),
            |dest| crate::manage::application::move_into_empty(&replacement, dest),
        )
    }

    fn assert_prepare_error(&mut self, target: &Path, code: i32) {
        let Err(error) = self.prepare() else {
            panic!("unsafe update accepted");
        };
        assert_eq!(error.exit_code(), code);
        let diag = self.diag.last.as_ref().unwrap();
        assert_eq!(diag.code, code);
        assert_eq!(diag.action, "install");
        assert_eq!(diag.target, target.to_string_lossy());
    }

    fn assert_version(&self, version: &str) {
        let service = if version == "1.1.0" { "old" } else { "new" };
        assert_eq!(fs::read_to_string(&self.paths.exe).unwrap(), service);
        self.assert_app_version(version);
        assert!(!self.paths.backup.exists());
    }

    fn assert_app_version(&self, version: &str) {
        for name in FILES {
            assert_eq!(
                fs::read_to_string(self.paths.base.join(name)).unwrap(),
                format!("{version} {name}")
            );
        }
        assert!(!self.paths.base.join(".tnd-update").exists());
    }
}

#[test]
fn upgrade_keeps_the_entire_old_install_on_failure_then_retries_in_place() {
    for running in [false, true] {
        for (scenario, fail_policy) in [
            (Scenario::Privs, false),
            (Scenario::Start, false),
            (Scenario::Success, true),
        ] {
            let mut bundle = Bundle::new(Some(running), scenario);
            let other = bundle.paths.base.join("personal.txt");
            fs::write(&other, b"mine").unwrap();
            assert!(bundle.install(fail_policy).is_err());
            bundle.assert_version("1.1.0");
            assert_eq!(bundle.backend.record.as_ref().unwrap().was_running, running);
            assert_eq!(bundle.backend.start_type, StartType::Demand);
            assert_eq!(fs::read(&other).unwrap(), b"mine");
            // NSIS supplies a fresh, isolated stage for the retry.
            bundle.restage();
            bundle.backend.scenario = Scenario::Success;
            bundle.install(false).unwrap();
            bundle.assert_version("1.4.0");
            assert!(bundle.backend.record.as_ref().unwrap().was_running);
            assert_eq!(fs::read(&other).unwrap(), b"mine");
        }
    }
}

#[test]
fn a_failed_first_install_leaves_no_unregistered_app_or_new_directories() {
    for (scenario, fail_policy) in [
        (Scenario::Create, false),
        (Scenario::Start, false),
        (Scenario::Success, true),
    ] {
        let mut bundle = Bundle::new(None, scenario);
        assert!(bundle.install(fail_policy).is_err());
        assert!(!bundle.paths.base.exists());
        assert_eq!(bundle.backend.created, scenario != Scenario::Create);
        assert_eq!(bundle.backend.deleted, bundle.backend.created);
    }
    let mut existing = Bundle::new(None, Scenario::Success);
    fs::create_dir_all(&existing.paths.service_dir).unwrap();
    let unrelated = existing.paths.base.join("notes.txt");
    fs::write(&unrelated, b"keep").unwrap();
    assert!(existing.install(true).is_err());
    assert!(existing.paths.service_dir.exists());
    assert_eq!(fs::read(unrelated).unwrap(), b"keep");
    for name in FILES {
        assert!(!existing.paths.base.join(name).exists());
    }
}

#[test]
fn an_empty_restart_manager_report_does_not_hide_locks_on_any_bundle_file() {
    for name in FILES {
        let mut bundle = Bundle::new(Some(true), Scenario::Success);
        let target = bundle.paths.base.join(name);
        let lock = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .open(&target)
            .unwrap();
        let error = bundle.install(false).unwrap_err();
        assert_eq!(error.exit_code(), EXIT_THIRD_PARTY_LOCK);
        let diag = bundle.diag.last.as_ref().unwrap();
        assert_eq!(diag.code, EXIT_THIRD_PARTY_LOCK);
        assert_eq!(diag.target, target.to_string_lossy());
        assert_eq!(diag.action, "prepare-install");
        assert!(!bundle.backend.calls.iter().any(|call| call == "snapshot"));
        assert!(bundle.backend.record.as_ref().unwrap().was_running);
        bundle.assert_version("1.1.0");

        drop(lock);
        bundle.install(false).unwrap();
        bundle.assert_version("1.4.0");
        assert!(bundle.diag.last.is_none());
    }
}

#[test]
fn live_path_errors_after_preflight_are_not_staged_payload_mismatches() {
    let mut running = Bundle::new(Some(true), Scenario::Success);
    fs::create_dir(&running.paths.backup).unwrap();
    let error = running.preflight("prepare-install").unwrap_err();
    assert_eq!(error.exit_code(), EXIT_SERVICE_BACKUP_STATE);
    assert_eq!(
        running.diag.last.as_ref().unwrap().target,
        running.paths.backup.to_string_lossy()
    );
    assert!(running.backend.record.as_ref().unwrap().was_running);
    assert!(!running.backend.calls.iter().any(|call| call == "stop"));

    for backup_only in [false, true] {
        let mut bundle = Bundle::new(Some(true), Scenario::Success);
        bundle.preflight("prepare-install").unwrap();
        fs::remove_file(&bundle.paths.exe).unwrap();
        let target = if backup_only {
            bundle.paths.backup.clone()
        } else {
            bundle.paths.exe.clone()
        };
        fs::create_dir(&target).unwrap();
        bundle.assert_prepare_error(&target, EXIT_SERVICE_BACKUP_STATE);
        assert!(!bundle.tx.record.as_ref().unwrap().auto_resume_allowed);
        assert!(target.is_dir());
    }

    let mut bundle = Bundle::new(Some(true), Scenario::Success);
    bundle.preflight("prepare-install").unwrap();
    let uninstaller = bundle.paths.base.join("uninstall.exe");
    let lock = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&uninstaller)
        .unwrap();
    bundle.assert_prepare_error(&uninstaller, EXIT_THIRD_PARTY_LOCK);
    drop(lock);
    let staged = bundle.stage.join("LICENSE");
    fs::write(&staged, b"").unwrap();
    bundle.assert_prepare_error(&staged, EXIT_GUI_HASH_MISMATCH);
    assert!(bundle.tx.record.as_ref().unwrap().auto_resume_allowed);
    fs::write(staged, b"1.4.0 LICENSE").unwrap();
    let live = bundle.paths.base.join("LICENSE");
    let link = bundle.paths.program_files.join("alias");
    fs::hard_link(&live, &link).unwrap();
    bundle.assert_prepare_error(&live, EXIT_SERVICE_BACKUP_STATE);
    assert_eq!(fs::read(&link).unwrap(), b"1.1.0 LICENSE");
    fs::remove_file(link).unwrap();
    fs::write(&live, b"").unwrap();
    bundle.assert_prepare_error(&live, EXIT_SERVICE_BACKUP_STATE);
    assert!(!bundle.tx.record.as_ref().unwrap().auto_resume_allowed);
}

#[test]
fn pending_journal_blocks_both_resume_and_lock_compensation_even_after_a_write_failure() {
    for fail_write in [false, true] {
        let mut bundle = Bundle::new(Some(true), Scenario::Success);
        bundle.preflight("prepare-install").unwrap();
        bundle.prepare().unwrap().publish(&bundle.paths).unwrap();
        bundle.restage();
        let pending = bundle.paths.base.join(".tnd-update");
        bundle.tx.fail_auto_resume_write = fail_write;
        bundle.assert_prepare_error(&pending, EXIT_SERVICE_BACKUP_STATE);
        assert_eq!(
            bundle.tx.record.as_ref().unwrap().auto_resume_allowed,
            fail_write
        );
        resume_service_with(
            &mut bundle.backend,
            &mut bundle.tx,
            &bundle.paths,
            Some("upgrade"),
        )
        .unwrap();
        assert!(!bundle.backend.record.as_ref().unwrap().was_running);

        bundle.tx.fail_auto_resume_write = false;
        let lock = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .open(bundle.paths.base.join("uninstall.exe"))
            .unwrap();
        let error = bundle.preflight("prepare-remove").unwrap_err();
        assert_eq!(error.exit_code(), EXIT_THIRD_PARTY_LOCK);
        assert!(!bundle.backend.record.as_ref().unwrap().was_running);
        assert!(!bundle.tx.record.as_ref().unwrap().auto_resume_allowed);
        assert!(pending.is_dir());
        drop(lock);
        bundle.preflight("prepare-remove").unwrap();
        bundle.assert_version("1.1.0");
    }
}

#[test]
fn a_failed_image_restore_recovers_only_with_the_original_backup_then_retries() {
    for same_image in [false, true] {
        let mut bundle = Bundle::new(Some(true), Scenario::Success);
        if same_image {
            fs::write(&bundle.paths.exe, b"new").unwrap();
        }
        bundle.preflight("prepare-install").unwrap();
        let update = bundle.prepare().unwrap();
        let detached = bundle.stage.with_file_name("detached.previous");
        let mut policy = MockPolicyStore::new();
        policy.fail_policy_write = true;
        let error = install_transaction_with(
            &mut bundle.backend,
            &mut policy,
            &mut bundle.tx,
            &mut bundle.diag,
            &bundle.paths,
            true,
            Some("upgrade"),
            Some(update),
            |_| Ok(()),
            |dest| {
                // Make the actual rollback rename fail after deleting the new image.
                fs::rename(&bundle.paths.backup, &detached).unwrap();
                fs::write(dest, b"new").unwrap();
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(error.exit_code(), EXIT_SERVICE_BACKUP_STATE);
        assert!(!bundle.paths.exe.exists());
        assert!(!bundle.backend.record.as_ref().unwrap().was_running);
        assert!(!bundle.tx.record.as_ref().unwrap().auto_resume_allowed);
        let pending = bundle.paths.base.join(".tnd-update");
        assert!(pending.is_dir());

        // A replacement in the backup slot must never select roll-forward.
        let wrong = if same_image { b"old" } else { b"new" };
        fs::write(&bundle.paths.backup, wrong).unwrap();
        let error = bundle.preflight("prepare-remove").unwrap_err();
        assert_eq!(error.exit_code(), EXIT_SERVICE_BACKUP_STATE);
        let diag = bundle.diag.last.as_ref().unwrap();
        assert_eq!(diag.action, "prepare-remove");
        assert_eq!(diag.code, EXIT_SERVICE_BACKUP_STATE);
        assert_eq!(diag.target, pending.to_string_lossy());
        assert_eq!(fs::read(&bundle.paths.backup).unwrap(), wrong);
        assert_eq!(
            fs::read(&bundle.paths.legacy_app).unwrap(),
            b"1.4.0 tailnet-desk.exe"
        );

        fs::remove_file(&bundle.paths.backup).unwrap();
        fs::rename(&detached, &bundle.paths.backup).unwrap();
        bundle.preflight("prepare-install").unwrap();
        bundle.assert_app_version("1.1.0");
        assert!(!bundle.paths.exe.exists());
        assert!(bundle.paths.backup.is_file());
        assert!(!bundle.backend.record.as_ref().unwrap().was_running);
        assert!(bundle.diag.last.is_none());

        bundle.restage();
        bundle.install(false).unwrap();
        bundle.assert_version("1.4.0");
        assert!(bundle.backend.record.as_ref().unwrap().was_running);
        assert!(bundle.tx.record.is_none());
    }
}

#[test]
fn a_locked_uninstaller_rolls_back_already_published_files() {
    let mut bundle = Bundle::new(Some(true), Scenario::Success);
    bundle.preflight("prepare-install").unwrap();
    let update = bundle.prepare().unwrap();
    // Acquire the lock late so this still exercises rollback after publication.
    let _lock = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(bundle.paths.base.join("uninstall.exe"))
        .unwrap();
    let error = bundle.install_prepared(update, false).unwrap_err();
    assert_eq!(error.exit_code(), EXIT_THIRD_PARTY_LOCK);
    bundle.assert_version("1.1.0");
    assert!(bundle.backend.record.as_ref().unwrap().was_running);
}

#[test]
fn an_interrupted_file_swap_follows_the_verified_service_generation() {
    for forward in [false, true] {
        for completed in 0..FILES.len() {
            let mut bundle = Bundle::new(Some(true), Scenario::Success);
            let _prepared = bundle.prepare().unwrap();
            let pending = bundle.paths.base.join(".tnd-update");
            fs::rename(&bundle.stage, &pending).unwrap();
            for (index, name) in FILES.iter().enumerate().take(completed + 1) {
                let live = bundle.paths.base.join(name);
                fs::rename(&live, pending.join(format!("{name}.previous"))).unwrap();
                if index < completed {
                    fs::rename(pending.join(name), &live).unwrap();
                }
            }
            if forward {
                fs::write(&bundle.paths.exe, b"new").unwrap();
            }
            recover(&bundle.paths).unwrap();
            recover(&bundle.paths).unwrap();
            bundle.assert_version(if forward { "1.4.0" } else { "1.1.0" });
        }
    }
}

#[test]
fn an_interrupted_repair_keeps_undoing_even_with_the_same_service_image() {
    let mut bundle = Bundle::new(Some(false), Scenario::Success);
    fs::write(&bundle.paths.exe, b"new").unwrap();
    let mut update = bundle.prepare().unwrap();
    update.publish(&bundle.paths).unwrap();
    let pending = bundle.paths.base.join(".tnd-update");
    fs::rename(&bundle.paths.legacy_app, pending.join("tailnet-desk.exe")).unwrap();
    recover(&bundle.paths).unwrap();
    bundle.assert_app_version("1.1.0");
    assert_eq!(fs::read(&bundle.paths.exe).unwrap(), b"new");
}

#[test]
fn repair_commit_failure_keeps_undo_and_restores_the_exact_policy_baseline() {
    for prior in [None, Some(0), Some(1), Some(2)] {
        let mut bundle = Bundle::new(Some(false), Scenario::Success);
        fs::write(&bundle.paths.exe, b"new").unwrap();
        let mut update = bundle.prepare().unwrap();
        update.publish(&bundle.paths).unwrap();
        let conflict = bundle.paths.base.join(".tnd-update/application.json");
        fs::create_dir(&conflict).unwrap();
        let mut policy = MockPolicyStore::new();
        if let Some(value) = prior {
            policy
                .policy
                .insert(SAS_VALUE_NAME.into(), RegValue::Dword(value));
        }
        let error = crate::manage::policy::enable_service_policy_then(&mut policy, false, || {
            update.commit(&bundle.paths)
        })
        .unwrap_err();
        assert_eq!(error.exit_code(), EXIT_SERVICE_BACKUP_STATE);
        assert_eq!(
            policy.policy.get(SAS_VALUE_NAME).cloned(),
            prior.map(RegValue::Dword)
        );
        assert!(!policy.state_exists);
        fs::remove_dir(conflict).unwrap();
        recover(&bundle.paths).unwrap();
        bundle.assert_app_version("1.1.0");
    }
}

#[test]
fn a_committed_same_image_repair_survives_deferred_cleanup() {
    let mut bundle = Bundle::new(Some(false), Scenario::Success);
    fs::write(&bundle.paths.exe, b"new").unwrap();
    let mut update = bundle.prepare().unwrap();
    update.publish(&bundle.paths).unwrap();
    let saved = bundle.paths.base.join(".tnd-update/LICENSE.previous");
    fs::write(&saved, b"unknown").unwrap();
    update.commit(&bundle.paths).unwrap();
    assert_eq!(fs::read(&saved).unwrap(), b"unknown");
    fs::write(saved, b"1.1.0 LICENSE").unwrap();
    recover(&bundle.paths).unwrap();
    bundle.assert_version("1.4.0");
}

#[test]
fn bad_payloads_and_foreign_recovery_files_are_never_installed_or_erased() {
    let mut bundle = Bundle::new(Some(true), Scenario::Success);
    let gui = bundle.stage.join("tailnet-desk.exe");
    fs::write(&gui, b"damaged").unwrap();
    assert!(matches!(
        bundle.prepare(),
        Err(ManageError::GuiHashMismatch(_))
    ));
    bundle.assert_version("1.1.0");
    fs::write(&gui, b"1.4.0 tailnet-desk.exe").unwrap();
    let alias = bundle.paths.program_files.join("other.exe");
    fs::hard_link(&gui, &alias).unwrap();
    assert!(matches!(
        bundle.prepare(),
        Err(ManageError::GuiHashMismatch(_))
    ));
    fs::remove_file(alias).unwrap();
    let mut update = bundle.prepare().unwrap();
    update.publish(&bundle.paths).unwrap();
    let pending = bundle.paths.base.join(".tnd-update");
    let saved = pending.join("tailnet-desk.exe.previous");
    fs::write(&saved, b"not a backup").unwrap();
    assert!(recover(&bundle.paths).is_err());
    assert_eq!(fs::read(&saved).unwrap(), b"not a backup");
    assert!(pending.join("application.json").is_file());
    assert_eq!(
        fs::read(&bundle.paths.legacy_app).unwrap(),
        b"1.4.0 tailnet-desk.exe"
    );
    fs::write(&saved, b"1.1.0 tailnet-desk.exe").unwrap();
    recover(&bundle.paths).unwrap();
    bundle.assert_version("1.1.0");
}
