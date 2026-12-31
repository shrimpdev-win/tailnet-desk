//! Native Windows service installer/uninstaller transaction (`--manage-service`).
//!
//! Replaces the legacy PowerShell `service.ps1` script with pure Win32 APIs so
//! installation, upgrades, preparation, GUI verification, compensation resume,
//! and uninstallation execute without console popups while preserving every
//! staging, ACL, SCM rollback, policy, and firewall invariant.

mod application;
pub mod firewall;
pub mod host_dir;
pub mod policy;
pub mod prepare;
pub mod scm;
pub mod stage;

#[cfg(test)]
mod tests;

use prepare::{DiagStore, InstallDiag, InstallTxStore, Win32DiagStore, Win32InstallTxStore};
use std::{
    ffi::OsString,
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};
use windows::{
    core::{HSTRING, PCWSTR},
    Win32::{
        Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION},
        System::EventLog::{
            DeregisterEventSource, RegisterEventSourceW, ReportEventW, EVENTLOG_ERROR_TYPE,
            EVENTLOG_WARNING_TYPE,
        },
        UI::Shell::{FOLDERID_LocalAppData, FOLDERID_RoamingAppData},
    },
};

pub const EXIT_OK: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
pub const EXIT_THIRD_PARTY_LOCK: i32 = 40;
pub const EXIT_OTHER_SESSION_LOCK: i32 = 41;
pub const EXIT_SERVICE_STOP_TIMEOUT: i32 = 42;
pub const EXIT_SERVICE_BACKUP_STATE: i32 = 43;
pub const EXIT_GUI_HASH_MISMATCH: i32 = 44;
pub const EXIT_ACCESS_OR_POLICY: i32 = 45;
/// The data that the user wanted to delete could not be deleted.
pub const EXIT_DATA_REMAINS: i32 = 47;
pub const EXIT_REBOOT_REQUIRED: i32 = 3010;

/// Bundle identifier of the app. Tauri names its data folders after it.
const APP_ID: &str = "win.shrimpdev.tailnetdesk";

#[derive(Debug, thiserror::Error)]
pub enum ManageError {
    #[error("{0}")]
    ThirdPartyLock(String),
    #[error("{0}")]
    OtherSessionLock(String),
    #[error("{0}")]
    ServiceStopTimeout(String),
    #[error("{0}")]
    ServiceBackupState(String),
    #[error("{0}")]
    GuiHashMismatch(String),
    #[error("{0}")]
    AccessOrPolicy(String),
    #[error("{0}")]
    DataRemains(String),
    #[error("SCM 1072: pending deletion ({0})")]
    PendingDeletion(String),
    #[error("{0}")]
    Failed(String),
}

impl ManageError {
    pub fn failed(detail: impl Into<String>) -> Self {
        Self::Failed(detail.into())
    }

    pub fn third_party_lock(detail: impl Into<String>) -> Self {
        Self::ThirdPartyLock(detail.into())
    }

    pub fn other_session_lock(detail: impl Into<String>) -> Self {
        Self::OtherSessionLock(detail.into())
    }

    pub fn service_stop_timeout(detail: impl Into<String>) -> Self {
        Self::ServiceStopTimeout(detail.into())
    }

    pub fn service_backup_state(detail: impl Into<String>) -> Self {
        Self::ServiceBackupState(detail.into())
    }

    pub fn gui_hash_mismatch(detail: impl Into<String>) -> Self {
        Self::GuiHashMismatch(detail.into())
    }

    pub fn access_or_policy(detail: impl Into<String>) -> Self {
        Self::AccessOrPolicy(detail.into())
    }

    pub fn pending_deletion(detail: impl Into<String>) -> Self {
        Self::PendingDeletion(detail.into())
    }

    pub fn is_pending_deletion(&self) -> bool {
        matches!(self, Self::PendingDeletion(_))
    }

    pub fn exit_code(&self) -> i32 {
        match self {
            Self::ThirdPartyLock(_) => EXIT_THIRD_PARTY_LOCK,
            Self::OtherSessionLock(_) => EXIT_OTHER_SESSION_LOCK,
            Self::ServiceStopTimeout(_) => EXIT_SERVICE_STOP_TIMEOUT,
            Self::ServiceBackupState(_) => EXIT_SERVICE_BACKUP_STATE,
            Self::GuiHashMismatch(_) => EXIT_GUI_HASH_MISMATCH,
            Self::AccessOrPolicy(_) => EXIT_ACCESS_OR_POLICY,
            Self::DataRemains(_) => EXIT_DATA_REMAINS,
            Self::PendingDeletion(_) => EXIT_REBOOT_REQUIRED,
            Self::Failed(_) => EXIT_ERROR,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManageAction {
    Install,
    Remove,
    PrepareInstall,
    PrepareRemove,
    ResumeService,
    /// The last step of a removal that the user wants to include the data.
    DeleteData,
}

impl ManageAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Remove => "remove",
            Self::PrepareInstall => "prepare-install",
            Self::PrepareRemove => "prepare-remove",
            Self::ResumeService => "resume-service",
            Self::DeleteData => "delete-data",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManageCommand {
    pub action: ManageAction,
    pub expected_hash: String,
    pub gui_hash: Option<String>,
    pub tx_id: Option<String>,
    pub opt_in: bool,
    /// `delete-data` only: the settings of this PC too, see `delete_app_data`.
    pub pc_settings: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServicePaths {
    pub program_files: PathBuf,
    pub base: PathBuf,
    pub service_dir: PathBuf,
    pub exe: PathBuf,
    pub backup: PathBuf,
    pub legacy_app: PathBuf,
    pub program_data: PathBuf,
    pub host_dir: PathBuf,
}

impl ServicePaths {
    /// Whether the service has settings from before. If that is unknown, they count as there.
    fn has_settings(&self) -> bool {
        let found = std::fs::symlink_metadata(self.host_dir.join("host_config.json"));
        !found.is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    }

    pub fn from_roots(program_files: PathBuf, program_data: PathBuf) -> Self {
        let base = program_files.join("TailnetDesk");
        let service_dir = base.join("Service");
        let exe = service_dir.join("tailnet-desk-svc.exe");
        let backup = service_dir.join("tailnet-desk-svc.exe.previous");
        let legacy_app = base.join("tailnet-desk.exe");
        let host_dir = if program_data.as_os_str().is_empty() {
            PathBuf::new()
        } else {
            program_data.join("TailnetDesk")
        };
        Self {
            program_files,
            base,
            service_dir,
            exe,
            backup,
            legacy_app,
            program_data,
            host_dir,
        }
    }

    pub fn service_image_path(&self) -> String {
        format!("\"{}\" --service", self.exe.display())
    }

    pub fn stale_backup_path(&self) -> PathBuf {
        self.backup.with_extension("previous.stale")
    }

    pub fn firewall_allowed_programs(&self) -> [String; 2] {
        [
            self.exe.to_string_lossy().into_owned(),
            self.legacy_app.to_string_lossy().into_owned(),
        ]
    }
}

pub fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn is_valid_tx_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub fn parse_manage_args(args: &[OsString]) -> Result<ManageCommand, ManageError> {
    let mut iter = args.iter();
    let action = match iter.next().and_then(|s| s.to_str()) {
        Some("install") => ManageAction::Install,
        Some("remove") => ManageAction::Remove,
        Some("prepare-install") => ManageAction::PrepareInstall,
        Some("prepare-remove") => ManageAction::PrepareRemove,
        Some("resume-service") => ManageAction::ResumeService,
        Some("delete-data") => ManageAction::DeleteData,
        _ => {
            return Err(ManageError::failed(
                "expected 'install', 'remove', 'prepare-install', 'prepare-remove', 'resume-service', or 'delete-data' action",
            ))
        }
    };

    let mut expected_hash: Option<String> = None;
    let mut gui_hash: Option<String> = None;
    let mut tx_id: Option<String> = None;
    let mut opt_in = false;
    let mut pc_settings = false;

    while let Some(raw) = iter.next() {
        let Some(flag) = raw.to_str() else {
            return Err(ManageError::failed("invalid non-UTF-8 argument"));
        };
        match flag {
            "--expected-hash" => {
                if expected_hash.is_some() {
                    return Err(ManageError::failed("duplicate --expected-hash flag"));
                }
                let Some(val) = iter.next().and_then(|s| s.to_str()) else {
                    return Err(ManageError::failed("missing --expected-hash value"));
                };
                if !is_valid_sha256_hex(val) {
                    return Err(ManageError::failed("invalid --expected-hash format"));
                }
                expected_hash = Some(val.to_ascii_uppercase());
            }
            "--gui-hash" => {
                if action != ManageAction::Install {
                    return Err(ManageError::failed("--gui-hash is only valid for install"));
                }
                if gui_hash.is_some() {
                    return Err(ManageError::failed("duplicate --gui-hash flag"));
                }
                let Some(val) = iter.next().and_then(|s| s.to_str()) else {
                    return Err(ManageError::failed("missing --gui-hash value"));
                };
                if !is_valid_sha256_hex(val) {
                    return Err(ManageError::failed("invalid --gui-hash format"));
                }
                gui_hash = Some(val.to_ascii_uppercase());
            }
            "--tx-id" => {
                if tx_id.is_some() {
                    return Err(ManageError::failed("duplicate --tx-id flag"));
                }
                let Some(val) = iter.next().and_then(|s| s.to_str()) else {
                    return Err(ManageError::failed("missing --tx-id value"));
                };
                if !is_valid_tx_id(val) {
                    return Err(ManageError::failed("invalid --tx-id format"));
                }
                tx_id = Some(val.to_owned());
            }
            "--opt-in" => {
                if action != ManageAction::Install {
                    return Err(ManageError::failed("--opt-in is only valid for install"));
                }
                if opt_in {
                    return Err(ManageError::failed("duplicate --opt-in flag"));
                }
                opt_in = true;
            }
            "--pc-settings" => {
                if action != ManageAction::DeleteData {
                    return Err(ManageError::failed(
                        "--pc-settings is only valid for delete-data",
                    ));
                }
                if pc_settings {
                    return Err(ManageError::failed("duplicate --pc-settings flag"));
                }
                pc_settings = true;
            }
            _ => return Err(ManageError::failed("unexpected --manage-service argument")),
        }
    }

    let expected_hash =
        expected_hash.ok_or_else(|| ManageError::failed("missing required --expected-hash"))?;

    if action == ManageAction::Install && gui_hash.is_none() {
        return Err(ManageError::failed("missing required --gui-hash"));
    }

    Ok(ManageCommand {
        action,
        expected_hash,
        gui_hash,
        tx_id,
        opt_in,
        pc_settings,
    })
}

fn known_action_label(args: &[OsString]) -> &'static str {
    match args.first().and_then(|s| s.to_str()) {
        Some("install") => "install",
        Some("remove") => "remove",
        Some("prepare-install") => "prepare-install",
        Some("prepare-remove") => "prepare-remove",
        Some("resume-service") => "resume-service",
        Some("delete-data") => "delete-data",
        _ => "unknown",
    }
}

fn report_manage_event(action: &str, code: i32, detail: &str) {
    let clean_detail: String = detail
        .chars()
        .filter(|c| !c.is_control())
        .take(240)
        .collect();
    let entry =
        format!("TailnetDesk manage-service [{action}] exited with code {code}: {clean_detail}");
    let wide_entry = HSTRING::from(entry);
    let event_type = match code {
        EXIT_THIRD_PARTY_LOCK | EXIT_OTHER_SESSION_LOCK | EXIT_REBOOT_REQUIRED => {
            EVENTLOG_WARNING_TYPE
        }
        _ => EVENTLOG_ERROR_TYPE,
    };
    let strings = [PCWSTR(wide_entry.as_ptr())];
    // SAFETY: Source handle and wide string remain valid across ReportEventW and are deregistered immediately.
    unsafe {
        if let Ok(source) = RegisterEventSourceW(None, &HSTRING::from(crate::SERVICE_NAME)) {
            let _ = ReportEventW(
                source,
                event_type,
                0,
                code.unsigned_abs(),
                None,
                0,
                Some(&strings),
                None,
            );
            let _ = DeregisterEventSource(source);
        }
    }
}

pub fn run_manage_cli(args: &[OsString]) -> i32 {
    match run_manage_cli_inner(args) {
        Ok(()) => EXIT_OK,
        Err(err) => {
            let code = err.exit_code();
            report_manage_event(known_action_label(args), code, &err.to_string());
            code
        }
    }
}

/// Coordinates `install` with volatile `InstallTx` state so `was_running` captured
/// before `prepare-install` stopped the service survives across process boundaries
/// and is compensated safely without ever bypassing withheld restarts or image errors.
#[allow(clippy::too_many_arguments)]
fn install_transaction_with<S, P, T, D, H, C>(
    scm_backend: &mut S,
    policy_store: &mut P,
    tx_store: &mut T,
    diag_store: &mut D,
    paths: &ServicePaths,
    opt_in: bool,
    tx_id: Option<&str>,
    application: Option<application::Update>,
    mut secure_host_dir: H,
    copy_payload: C,
) -> Result<(), ManageError>
where
    S: scm::ServiceBackend,
    P: policy::PolicyStore,
    T: InstallTxStore,
    D: DiagStore,
    H: FnMut(&Path) -> Result<(), ManageError>,
    C: FnMut(&Path) -> Result<(), ManageError>,
{
    let expected_image = paths.service_image_path();
    let mut prior = scm_backend.query_service_record(&expected_image)?;
    let scm_was_running = prior.as_ref().is_some_and(|p| p.was_running);
    let tx_was_running = tx_store.read_was_running(&expected_image, tx_id)?;
    let stopped_by_prepare = tx_was_running && !scm_was_running;
    if let Some(ref mut rec) = prior {
        rec.was_running |= tx_was_running;
        if rec.was_running {
            tx_store.record_before_stop(true, &expected_image, tx_id)?;
        }
    }

    let pre_tx_res = (|| -> Result<(), ManageError> {
        // Preserve genuine legacy consent on upgrades (whether or not `--opt-in` is
        // passed), while fresh SAS opt-in installs never implicitly enable UAC control.
        if prior.is_some() {
            policy::keep_legacy_consent(policy_store, paths.has_settings())?;
        }
        secure_host_dir(&paths.host_dir)
    })();

    if let Err(err) = pre_tx_res {
        let code = err.exit_code();
        if code == EXIT_REBOOT_REQUIRED {
            tx_store.clear();
        } else if code == EXIT_SERVICE_BACKUP_STATE {
            let _ = tx_store.set_auto_resume_allowed(false, &expected_image, tx_id);
        } else if stopped_by_prepare
            && tx_store.is_auto_resume_allowed(&expected_image)
            && prior.as_ref().is_some_and(|p| p.was_running)
            && prepare::can_resume_image(paths)
        {
            match scm_backend.start_service() {
                Ok(()) => tx_store.clear(),
                Err(restart_err) => {
                    tracing::warn!(
                        error = %restart_err,
                        "service restart after pre-install error failed"
                    );
                }
            }
        }
        diag_store.write_diag(&InstallDiag {
            code,
            written_unix: crate::now_unix(),
            action: "install".to_owned(),
            target: paths.exe.to_string_lossy().into_owned(),
            reboot_reasons: 0,
            holders: Vec::new(),
        });
        return Err(err);
    }

    // The NSIS process stays outside the app directory. On a first install
    // we can therefore remove the empty directories this attempt created.
    let new_base = !paths.base.exists();
    let new_service_dir = !paths.service_dir.exists();
    match scm::install_service_with_prepare_state(
        scm_backend,
        policy_store,
        tx_store,
        paths,
        prior.as_ref(),
        opt_in,
        stopped_by_prepare,
        tx_id,
        application,
        copy_payload,
    ) {
        Ok(()) => {
            tx_store.clear();
            diag_store.clear_diag();
            Ok(())
        }
        Err(err) => {
            for (created, dir) in [
                (new_service_dir, &paths.service_dir),
                (new_base, &paths.base),
            ] {
                if created {
                    if let Err(error) = remove_dir_if_empty_non_reparse(dir) {
                        tracing::warn!(%error, "cannot remove empty setup directory");
                    }
                }
            }
            diag_store.write_diag(&InstallDiag {
                code: err.exit_code(),
                written_unix: crate::now_unix(),
                action: "install".to_owned(),
                target: paths.exe.to_string_lossy().into_owned(),
                reboot_reasons: 0,
                holders: Vec::new(),
            });
            Err(err)
        }
    }
}

fn run_manage_cli_inner(args: &[OsString]) -> Result<(), ManageError> {
    let cmd = parse_manage_args(args)?;

    if !cfg!(target_pointer_width = "64") {
        return Err(ManageError::failed("64-bit process required"));
    }
    if !crate::desktop::is_elevated_admin_or_system() {
        return Err(ManageError::access_or_policy(
            "administrator or SYSTEM elevation required",
        ));
    }

    let program_files = stage::program_files_dir()?;
    let current_exe = std::env::current_exe()
        .map_err(|e| ManageError::failed(format!("cannot resolve current executable: {e}")))?;
    let stage_dir = stage::validate_stage_paths(&current_exe, &program_files)?;
    let _pinned_stage = stage::pin_and_verify_stage_dir(&stage_dir)?;
    let mut locked_payload = stage::open_verified_payload(&current_exe, &cmd.expected_hash)?;

    let program_data = if cmd.action == ManageAction::Install {
        host_dir::program_data_dir()?
    } else {
        host_dir::program_data_dir().unwrap_or_default()
    };
    let paths = ServicePaths::from_roots(program_files, program_data);

    stage::check_service_paths_not_reparse(&paths)?;

    // Serialize all manage CLI actions inside the Admin-bound private namespace
    // `TailnetDeskManageBoundary\TailnetDeskManageCli` (distinct from parent NSIS
    // `TailnetDeskSetupBoundary\TailnetDeskSetupTx` so parent-child ExecWait never deadlocks).
    let _lock = match prepare::acquire_install_lock() {
        Ok(guard) => guard,
        Err(err) if cmd.action == ManageAction::ResumeService => {
            tracing::warn!(error = %err, "resume-service could not acquire CLI lock");
            return Ok(());
        }
        Err(err) => return Err(err),
    };

    let _pinned_base = if matches!(
        cmd.action,
        ManageAction::PrepareInstall | ManageAction::PrepareRemove | ManageAction::Install
    ) && paths.base.exists()
    {
        Some(stage::pin_and_verify_stage_dir(&paths.base)?)
    } else {
        None
    };

    match cmd.action {
        ManageAction::PrepareInstall | ManageAction::PrepareRemove => {
            let mut scm_backend =
                scm::Win32ServiceBackend::open_with_exe(false, Some(paths.exe.clone()))?;
            prepare::run_prepare(
                cmd.action.as_str(),
                &mut scm_backend,
                &paths,
                cmd.tx_id.as_deref(),
            )
        }
        ManageAction::ResumeService => {
            let Ok(mut scm_backend) =
                scm::Win32ServiceBackend::open_with_exe(false, Some(paths.exe.clone()))
            else {
                tracing::warn!("resume-service could not open SCM");
                return Ok(());
            };
            let mut tx_store = Win32InstallTxStore;
            prepare::resume_service_with(
                &mut scm_backend,
                &mut tx_store,
                &paths,
                cmd.tx_id.as_deref(),
            )
        }
        ManageAction::Install => {
            let mut scm_backend =
                scm::Win32ServiceBackend::open_with_exe(true, Some(paths.exe.clone()))?;
            let mut policy_store = policy::Win32PolicyStore;
            let mut tx_store = Win32InstallTxStore;
            let mut diag_store = Win32DiagStore;
            let staged = stage_dir.join("app");
            let pinned = stage::pin_and_verify_stage_dir(&staged)?;
            let application = application::Update::prepare(
                &paths,
                staged,
                cmd.gui_hash.as_deref().expect("required by the parser"),
                &cmd.expected_hash,
                &mut diag_store,
                &mut tx_store,
                cmd.tx_id.as_deref(),
            )?;
            // The complete directory is renamed on publication.
            drop(pinned);

            // Finish copying and flushing before moving the old service image.
            // An interrupted copy must never look like a live service on retry.
            let replacement = stage_dir.join("service.new");
            stage::copy_verified_payload(&mut locked_payload, &replacement)?;
            install_transaction_with(
                &mut scm_backend,
                &mut policy_store,
                &mut tx_store,
                &mut diag_store,
                &paths,
                cmd.opt_in,
                cmd.tx_id.as_deref(),
                Some(application),
                host_dir::secure_host_directory,
                |dest| application::move_into_empty(&replacement, dest),
            )
        }
        ManageAction::Remove => {
            let mut scm_backend =
                scm::Win32ServiceBackend::open_with_exe(false, Some(paths.exe.clone()))?;
            let mut policy_store = policy::Win32PolicyStore;
            let mut fw_backend = firewall::ComFirewallBackend;
            let mut tx_store = Win32InstallTxStore;
            let mut diag_store = Win32DiagStore;
            match remove_service_transaction(
                &mut scm_backend,
                &mut policy_store,
                &mut fw_backend,
                &paths,
            ) {
                Ok(()) => {
                    tx_store.clear();
                    diag_store.clear_diag();
                    Ok(())
                }
                Err(err) => {
                    diag_store.write_diag(&InstallDiag {
                        code: err.exit_code(),
                        written_unix: crate::now_unix(),
                        action: "remove".to_owned(),
                        target: paths.exe.to_string_lossy().into_owned(),
                        reboot_reasons: 0,
                        holders: Vec::new(),
                    });
                    Err(err)
                }
            }
        }
        ManageAction::DeleteData => {
            let mut scm_backend =
                scm::Win32ServiceBackend::open_with_exe(false, Some(paths.exe.clone()))?;
            delete_app_data(
                &cmd,
                &mut scm_backend,
                &mut policy::Win32PolicyStore,
                &paths,
                &app_data_dirs()?,
                |dir| stage::pin_and_verify_stage_dir(dir).map(drop),
            )
        }
    }
}

pub fn remove_service_transaction<S, P, F>(
    scm_backend: &mut S,
    policy_store: &mut P,
    fw_backend: &mut F,
    paths: &ServicePaths,
) -> Result<(), ManageError>
where
    S: scm::ServiceBackend,
    P: policy::PolicyStore,
    F: firewall::FirewallBackend,
{
    stage::check_service_paths_not_reparse(paths)?;
    let prior = scm_backend.query_service_record(&paths.service_image_path())?;
    if prior.is_some() {
        scm_backend.probe_pending_deletion()?;
        scm_backend.stop_service()?;
        scm_backend.delete_service()?;
    }
    policy::restore_service_policy(policy_store)?;
    let allowed_owned = paths.firewall_allowed_programs();
    let allowed_refs: Vec<&str> = allowed_owned.iter().map(String::as_str).collect();
    // The service is gone by now: stopping here would leave half an installation, and
    // while the firewall is off or unreadable every further try would end the same way.
    // A rule that stays lets nothing in, because its program is deleted next.
    if let Err(err) = firewall::remove_desk_firewall_with(fw_backend, &allowed_refs) {
        tracing::warn!(%err, "firewall rule left in place");
    }

    delete_file_if_exists_with_retry(&paths.exe)?;
    delete_file_if_exists_with_retry(&paths.backup)?;
    delete_file_if_exists_with_retry(&paths.stale_backup_path())?;

    remove_dir_if_empty_non_reparse(&paths.service_dir)?;
    remove_dir_if_empty_non_reparse(&paths.base)?;
    Ok(())
}

/// The data cannot come back, so it goes only when nothing can use it any more: after the
/// service and the app. With `--pc-settings` the folder of the service goes too, and the one
/// setting that is in the registry. `verify_host_dir`: only administrators own and write it.
pub fn delete_app_data<S: scm::ServiceBackend, P: policy::PolicyStore>(
    cmd: &ManageCommand,
    scm_backend: &mut S,
    policy_store: &mut P,
    paths: &ServicePaths,
    account_dirs: &[PathBuf],
    verify_host_dir: impl Fn(&Path) -> Result<(), ManageError>,
) -> Result<(), ManageError> {
    if paths.exe.exists()
        || paths.legacy_app.exists()
        || scm_backend
            .query_service_record(&paths.service_image_path())
            .map_err(|e| ManageError::DataRemains(e.to_string()))?
            .is_some()
    {
        return Err(ManageError::DataRemains(
            "TailnetDesk is still there".into(),
        ));
    }
    let host_dir = cmd.pc_settings.then_some(&paths.host_dir);
    if let Some(dir) = host_dir.filter(|dir| dir.try_exists().unwrap_or(true)) {
        verify_host_dir(dir).map_err(|e| {
            ManageError::DataRemains(format!("not the data folder of the service: {e}"))
        })?;
    }
    for dir in host_dir.into_iter().chain(account_dirs) {
        delete_data_dir(dir)?;
    }
    if cmd.pc_settings {
        policy::forget_uac_choice(policy_store)
            .map_err(|e| ManageError::DataRemains(e.to_string()))?;
    }
    Ok(())
}

/// The app folders of the account that this process runs as. Folders of other accounts are
/// not looked for.
fn app_data_dirs() -> Result<Vec<PathBuf>, ManageError> {
    [&FOLDERID_RoamingAppData, &FOLDERID_LocalAppData]
        .into_iter()
        .map(|folder| {
            host_dir::known_folder(folder)
                .map(|dir| dir.join(APP_ID))
                .map_err(|e| ManageError::DataRemains(e.to_string()))
        })
        .collect()
}

/// `remove_dir_all` deletes a link inside the folder as a link and never enters it; the
/// folder itself must not be one.
fn delete_data_dir(dir: &Path) -> Result<(), ManageError> {
    let remains = |detail: String| ManageError::DataRemains(detail);
    if !dir.is_absolute() {
        return Err(remains("Invalid data folder".into()));
    }
    stage::reject_reparse_point_path(dir).map_err(|e| remains(e.to_string()))?;
    // The WebView2 processes of a closed app hold its folder for a few seconds.
    for attempt in 0..100 {
        match fs::remove_dir_all(dir) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err) if attempt == 99 => {
                return Err(remains(format!("failed to delete app data: {err}")));
            }
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
    Ok(())
}

pub(crate) fn is_io_access_denied(err: &io::Error) -> bool {
    err.raw_os_error() == Some(ERROR_ACCESS_DENIED.0 as i32)
        || err.kind() == ErrorKind::PermissionDenied
}

pub(crate) fn is_transient_sharing_error(err: &io::Error) -> bool {
    err.raw_os_error() == Some(ERROR_SHARING_VIOLATION.0 as i32)
        || err.kind() == ErrorKind::PermissionDenied
}

pub(crate) fn move_file_with_retry(from: &Path, to: &Path) -> Result<(), ManageError> {
    stage::reject_reparse_point_path(from)?;
    stage::reject_reparse_point_path(to)?;
    let mut last_err = None;
    for attempt in 0..25 {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) if is_transient_sharing_error(&err) && attempt < 24 => {
                last_err = Some(err);
                thread::sleep(Duration::from_millis(100));
            }
            Err(err) => {
                if err.raw_os_error() == Some(ERROR_SHARING_VIOLATION.0 as i32) {
                    return Err(ManageError::third_party_lock(format!(
                        "file is locked during rename: {err}"
                    )));
                }
                if is_io_access_denied(&err) {
                    return Err(ManageError::access_or_policy(format!(
                        "failed to rename file: {err}"
                    )));
                }
                return Err(ManageError::failed(format!("failed to rename file: {err}")));
            }
        }
    }
    Err(ManageError::failed(format!(
        "failed to rename file after retries: {}",
        last_err.map_or_else(|| "unknown error".into(), |e| e.to_string())
    )))
}

pub(crate) fn delete_file_if_exists_with_retry(path: &Path) -> Result<(), ManageError> {
    stage::reject_reparse_point_path(path)?;
    let mut last_err = None;
    for attempt in 0..25 {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err) if is_transient_sharing_error(&err) && attempt < 24 => {
                last_err = Some(err);
                thread::sleep(Duration::from_millis(100));
            }
            Err(err) => {
                if is_io_access_denied(&err) {
                    return Err(ManageError::access_or_policy(format!(
                        "failed to delete file: {err}"
                    )));
                }
                return Err(ManageError::failed(format!("failed to delete file: {err}")));
            }
        }
    }
    Err(ManageError::failed(format!(
        "failed to delete file after retries: {}",
        last_err.map_or_else(|| "unknown error".into(), |e| e.to_string())
    )))
}

pub(crate) fn remove_dir_if_empty_non_reparse(dir: &Path) -> Result<(), ManageError> {
    if !dir.exists() {
        return Ok(());
    }
    stage::ensure_existing_dir_not_reparse(dir)?;
    let mut entries = fs::read_dir(dir).map_err(|e| {
        if is_io_access_denied(&e) {
            ManageError::access_or_policy(format!("failed to inspect directory: {e}"))
        } else {
            ManageError::failed(format!("failed to inspect directory: {e}"))
        }
    })?;
    if entries.next().is_none() {
        match fs::remove_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                if is_io_access_denied(&e) {
                    return Err(ManageError::access_or_policy(format!(
                        "failed to remove empty directory: {e}"
                    )));
                }
                return Err(ManageError::failed(format!(
                    "failed to remove empty directory: {e}"
                )));
            }
        }
    }
    Ok(())
}
