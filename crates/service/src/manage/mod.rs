//! Native Windows service installer/uninstaller transaction (`--manage-service`).
//!
//! Replaces the legacy PowerShell `service.ps1` script with pure Win32 APIs so
//! installation, upgrades, and uninstallation execute without console popups
//! while preserving every staging, ACL, SCM rollback, policy, and firewall
//! invariant.

pub mod firewall;
pub mod host_dir;
pub mod policy;
pub mod scm;
pub mod stage;

#[cfg(test)]
mod tests;

use scm::ServiceBackend;
use std::{
    ffi::OsString,
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};
use windows::Win32::Foundation::ERROR_SHARING_VIOLATION;

pub const EXIT_OK: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
pub const EXIT_REBOOT_REQUIRED: i32 = 3010;

#[derive(Debug, thiserror::Error)]
pub enum ManageError {
    #[error("SCM 1072: pending deletion ({0})")]
    PendingDeletion(String),
    #[error("{0}")]
    Failed(String),
}

impl ManageError {
    pub fn failed(detail: impl Into<String>) -> Self {
        Self::Failed(detail.into())
    }

    pub fn pending_deletion(detail: impl Into<String>) -> Self {
        Self::PendingDeletion(detail.into())
    }

    pub fn is_pending_deletion(&self) -> bool {
        matches!(self, Self::PendingDeletion(_))
    }

    pub fn exit_code(&self) -> i32 {
        match self {
            Self::PendingDeletion(_) => EXIT_REBOOT_REQUIRED,
            Self::Failed(_) => EXIT_ERROR,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManageAction {
    Install,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManageCommand {
    pub action: ManageAction,
    pub expected_hash: String,
    pub opt_in: bool,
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
    pub fn from_roots(program_files: PathBuf, program_data: PathBuf) -> Self {
        let base = program_files.join("TailnetDesk");
        let service_dir = base.join("Service");
        let exe = service_dir.join("tailnet-desk-svc.exe");
        let backup = service_dir.join("tailnet-desk-svc.exe.previous");
        let legacy_app = base.join("tailnet-desk.exe");
        let host_dir = program_data.join("TailnetDesk");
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

pub fn parse_manage_args(args: &[OsString]) -> Result<ManageCommand, ManageError> {
    let mut iter = args.iter();
    let action = match iter.next().and_then(|s| s.to_str()) {
        Some("install") => ManageAction::Install,
        Some("remove") => ManageAction::Remove,
        _ => return Err(ManageError::failed("expected 'install' or 'remove' action")),
    };

    let mut expected_hash: Option<String> = None;
    let mut opt_in = false;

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
            "--opt-in" => {
                if action != ManageAction::Install {
                    return Err(ManageError::failed("--opt-in is only valid for install"));
                }
                if opt_in {
                    return Err(ManageError::failed("duplicate --opt-in flag"));
                }
                opt_in = true;
            }
            _ => return Err(ManageError::failed("unexpected --manage-service argument")),
        }
    }

    let expected_hash =
        expected_hash.ok_or_else(|| ManageError::failed("missing required --expected-hash"))?;

    Ok(ManageCommand {
        action,
        expected_hash,
        opt_in,
    })
}

pub fn run_manage_cli(args: &[OsString]) -> i32 {
    match run_manage_cli_inner(args) {
        Ok(()) => EXIT_OK,
        Err(err) => err.exit_code(),
    }
}

fn run_manage_cli_inner(args: &[OsString]) -> Result<(), ManageError> {
    let cmd = parse_manage_args(args)?;

    if !cfg!(target_pointer_width = "64") {
        return Err(ManageError::failed("64-bit process required"));
    }
    if !crate::desktop::is_elevated_admin_or_system() {
        return Err(ManageError::failed(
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
        PathBuf::new()
    };
    let paths = ServicePaths::from_roots(program_files, program_data);

    stage::check_service_paths_not_reparse(&paths)?;

    let mut scm_backend = scm::Win32ServiceBackend::open(cmd.action == ManageAction::Install)?;
    let mut policy_store = policy::Win32PolicyStore;

    match cmd.action {
        ManageAction::Install => {
            let prior = scm_backend.query_service_record(&paths.service_image_path())?;
            let opt_in =
                if prior.is_some() && !cmd.opt_in && policy::test_legacy_consent(&policy_store)? {
                    true
                } else {
                    cmd.opt_in
                };
            host_dir::secure_host_directory(&paths.host_dir)?;
            scm::install_service(
                &mut scm_backend,
                &mut policy_store,
                &paths,
                prior.as_ref(),
                opt_in,
                |dest| stage::copy_verified_payload(&mut locked_payload, dest),
            )
        }
        ManageAction::Remove => {
            let mut fw_backend = firewall::ComFirewallBackend;
            remove_service_transaction(&mut scm_backend, &mut policy_store, &mut fw_backend, &paths)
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
        scm_backend.stop_service()?;
        scm_backend.delete_service()?;
    }
    policy::restore_service_policy(policy_store)?;
    let allowed_owned = paths.firewall_allowed_programs();
    let allowed_refs: Vec<&str> = allowed_owned.iter().map(String::as_str).collect();
    firewall::remove_desk_firewall_with(fw_backend, &allowed_refs)?;

    delete_file_if_exists_with_retry(&paths.exe)?;
    delete_file_if_exists_with_retry(&paths.backup)?;

    remove_dir_if_empty_non_reparse(&paths.service_dir)?;
    remove_dir_if_empty_non_reparse(&paths.base)?;
    Ok(())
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
    let mut entries = fs::read_dir(dir)
        .map_err(|e| ManageError::failed(format!("failed to inspect directory: {e}")))?;
    if entries.next().is_none() {
        match fs::remove_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(ManageError::failed(format!(
                    "failed to remove empty directory: {e}"
                )));
            }
        }
    }
    Ok(())
}
