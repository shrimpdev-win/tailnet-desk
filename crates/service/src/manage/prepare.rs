//! Safe pre-install/pre-remove preparation, read-only Restart Manager queries,
//! GUI SHA-256 verification, volatile `InstallTx` state tracking, `resume-service`
//! compensation, and HKLM `LastInstallDiag` handoff serialization.
//!
//! Security & safety invariants:
//! - Never calls `RmShutdown` (strictly read-only `RmStartSession`/`RmRegisterResources`/`RmGetList`).
//! - Never touches Tailscale services/processes or any third-party process.
//! - Only closes/terminates processes whose verified full Win32 image path matches
//!   `$PROGRAMFILES64\TailnetDesk\tailnet-desk.exe` in the caller's own session,
//!   retaining the verified process handle and creation timestamp through every check.
//! - Never writes secrets, tokens, PINs, or window titles to diagnostic JSON.

use super::{
    is_valid_sha256_hex,
    scm::{ServiceBackend, ServiceRunState, SCM_STOP_TIMEOUT},
    stage, ManageError, ServicePaths, EXIT_GUI_HASH_MISMATCH, EXIT_OTHER_SESSION_LOCK,
    EXIT_REBOOT_REQUIRED, EXIT_SERVICE_BACKUP_STATE, EXIT_SERVICE_STOP_TIMEOUT,
    EXIT_THIRD_PARTY_LOCK,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs::{File, OpenOptions},
    io,
    os::windows::{
        ffi::OsStringExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{w, HSTRING, PCWSTR, PWSTR},
    Win32::{
        Foundation::{
            CloseHandle, GetLastError, LocalFree, BOOL, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS,
            ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_DATA,
            ERROR_LOCK_VIOLATION, ERROR_MORE_DATA, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION,
            ERROR_SUCCESS, FILETIME, HANDLE, HLOCAL, HWND, LPARAM, WAIT_ABANDONED, WAIT_OBJECT_0,
            WAIT_TIMEOUT, WIN32_ERROR, WPARAM,
        },
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            CreateWellKnownSid, WinBuiltinAdministratorsSid, PSECURITY_DESCRIPTOR, PSID,
            SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, DELETE,
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE, FILE_SHARE_READ,
        },
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
                TH32CS_SNAPPROCESS,
            },
            Registry::{
                RegCloseKey, RegCreateKeyExW, RegDeleteKeyExW, RegDeleteValueW, RegOpenKeyExW,
                RegQueryValueExW, RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE,
                KEY_SET_VALUE, KEY_WOW64_64KEY, REG_CREATED_NEW_KEY, REG_CREATE_KEY_DISPOSITION,
                REG_DWORD, REG_OPTION_NON_VOLATILE, REG_OPTION_VOLATILE, REG_SZ, REG_VALUE_TYPE,
            },
            RemoteDesktop::ProcessIdToSessionId,
            RestartManager::{
                RmConsole, RmCritical, RmEndSession, RmExplorer, RmGetList, RmMainWindow,
                RmOtherWindow, RmRegisterResources, RmService, RmStartSession, RmUnknownApp,
                CCH_RM_SESSION_KEY, RM_APP_TYPE, RM_PROCESS_INFO,
            },
            Threading::{
                AddSIDToBoundaryDescriptor, ClosePrivateNamespace, CreateBoundaryDescriptorW,
                CreateMutexW, CreatePrivateNamespaceW, DeleteBoundaryDescriptor,
                GetCurrentProcessId, GetProcessTimes, OpenPrivateNamespaceW, OpenProcess,
                QueryFullProcessImageNameW, ReleaseMutex, TerminateProcess, WaitForSingleObject,
                PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
                PROCESS_TERMINATE,
            },
        },
        UI::WindowsAndMessaging::{
            EnumWindows, GetWindowThreadProcessId, PostMessageW, SendMessageTimeoutW,
            ENDSESSION_CLOSEAPP, SMTO_ABORTIFHUNG, WM_CLOSE, WM_ENDSESSION, WM_QUERYENDSESSION,
        },
    },
};

/// Admin/SYSTEM-only Win32 Private Namespace boundary for CLI-level serialization
/// (distinct from the parent NSIS boundary `TailnetDeskSetupBoundary` so parent-child
/// `ExecWait` never deadlocks, and immune to non-admin squatting because the kernel
/// requires `BUILTIN\Administrators` enabled in the caller's token).
pub const INSTALL_LOCK_BOUNDARY_NAME: &str = "TailnetDeskManageBoundary";
/// Leaf mutex name created inside the private namespace (distinct from NSIS's
/// `TailnetDeskSetupTx`).
pub const INSTALL_MUTEX_NAME: &str = "TailnetDeskManageCli";
pub const MAX_INSTALL_DIAG_BYTES: usize = 8 * 1024;

const TAILNET_DESK_REG_SUBKEY: PCWSTR = w!(r"SOFTWARE\TailnetDesk");
const INSTALL_TX_REG_SUBKEY: PCWSTR = w!(r"SOFTWARE\TailnetDesk\InstallTx");
pub const LAST_INSTALL_DIAG_VALUE: &str = "LastInstallDiag";
const TX_WAS_RUNNING_VALUE: &str = "WasRunning";
const TX_IMAGE_PATH_VALUE: &str = "ImagePath";
const TX_AUTO_RESUME_VALUE: &str = "AutoResumeAllowed";
const TX_STOP_TIMED_OUT_VALUE: &str = "StopTimedOut";
const TX_ID_VALUE: &str = "TxId";

const INSTALL_LOCK_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)";
const INSTALL_LOCK_WAIT_MS: u32 = 5_000;
const GUI_GRACEFUL_TIMEOUT: Duration = Duration::from_secs(5);
const GUI_TERMINATE_WAIT_MS: u32 = 5_000;
const ORPHAN_SVC_WAIT: Duration = Duration::from_secs(2);
const RESUME_STOP_PENDING_WAIT: Duration = Duration::from_secs(8);
const RESUME_POLL_INTERVAL: Duration = Duration::from_millis(250);
const RM_MAX_MORE_DATA_RETRIES: usize = 5;
const RM_SETTLE_RETRY_DELAY: Duration = Duration::from_millis(250);
const RM_SETTLE_MAX_RETRIES: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagHolder {
    pub pid: u32,
    pub name: String,
    pub session_id: u32,
    pub app_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallDiag {
    pub code: i32,
    pub written_unix: u64,
    pub action: String,
    pub target: String,
    pub reboot_reasons: u32,
    pub holders: Vec<DiagHolder>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RmQueryResult {
    pub reboot_reasons: u32,
    pub holders: Vec<DiagHolder>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedProcess {
    pub pid: u32,
    pub session_id: Option<u32>,
}

// ---------- Volatile InstallTx store (HKLM\SOFTWARE\TailnetDesk\InstallTx) ----------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallTxRecord {
    pub was_running: bool,
    pub image_path: String,
    pub auto_resume_allowed: bool,
    pub stop_timed_out: bool,
    pub tx_id: Option<String>,
}

pub trait InstallTxStore {
    /// Reads the volatile `InstallTx` record.
    /// - `Ok(None)`: key genuinely absent (`ERROR_FILE_NOT_FOUND`).
    /// - `Err(err)`: key open error, corrupt/missing `ImagePath`, or value query error.
    ///   Callers must treat `Err` fail-closed (never overwrite ambiguous state or blindly resume).
    /// - `stop_timed_out` fails closed to `true` whenever `StopTimedOut` is missing, unreadable,
    ///   or anything other than explicit DWORD `0`.
    fn read_record(&self) -> Result<Option<InstallTxRecord>, ManageError>;

    fn read_was_running(
        &self,
        expected_image: &str,
        tx_id: Option<&str>,
    ) -> Result<bool, ManageError> {
        let Some(rec) = self.read_record()? else {
            return Ok(false);
        };
        if !rec.was_running || !rec.image_path.eq_ignore_ascii_case(expected_image) {
            return Ok(false);
        }
        Ok(match tx_id {
            Some(caller) => rec.tx_id.as_deref().is_none_or(|stored| stored == caller),
            None => true,
        })
    }

    /// Fail-closed check: returns `true` ONLY when an `InstallTx` record is readable for
    /// `expected_image` with `auto_resume_allowed == true`.
    fn is_auto_resume_allowed(&self, expected_image: &str) -> bool {
        matches!(
            self.read_record(),
            Ok(Some(r))
                if r.auto_resume_allowed && r.image_path.eq_ignore_ascii_case(expected_image)
        )
    }

    fn record_before_stop(
        &mut self,
        was_running: bool,
        image_path: &str,
        tx_id: Option<&str>,
    ) -> Result<(), ManageError>;

    fn set_auto_resume_allowed(
        &mut self,
        allowed: bool,
        image_path: &str,
        tx_id: Option<&str>,
    ) -> Result<(), ManageError>;

    /// Persists the indeterminate/timed-out stop flag (`StopTimedOut`).
    /// Callers must call `set_stop_timed_out(true)?` BEFORE sending `ControlService(STOP)`
    /// (aborting without sending STOP on error) and clear to `false` only after stop completes.
    fn set_stop_timed_out(&mut self, timed_out: bool) -> Result<(), ManageError>;

    fn clear(&mut self);
}

#[derive(Default)]
pub struct NoopInstallTxStore;

impl InstallTxStore for NoopInstallTxStore {
    fn read_record(&self) -> Result<Option<InstallTxRecord>, ManageError> {
        Ok(None)
    }
    fn record_before_stop(
        &mut self,
        _was_running: bool,
        _image_path: &str,
        _tx_id: Option<&str>,
    ) -> Result<(), ManageError> {
        Ok(())
    }
    fn set_auto_resume_allowed(
        &mut self,
        _allowed: bool,
        _image_path: &str,
        _tx_id: Option<&str>,
    ) -> Result<(), ManageError> {
        Ok(())
    }
    fn set_stop_timed_out(&mut self, _timed_out: bool) -> Result<(), ManageError> {
        Ok(())
    }
    fn clear(&mut self) {}
}

pub struct Win32InstallTxStore;

fn map_reg_err(context: &str, status: windows::Win32::Foundation::WIN32_ERROR) -> ManageError {
    if status == ERROR_ACCESS_DENIED {
        ManageError::access_or_policy(format!("{context} ({})", status.0))
    } else {
        ManageError::failed(format!("{context} ({})", status.0))
    }
}

fn read_reg_dword_result(
    key: HKEY,
    name: &str,
) -> Result<Option<u32>, windows::Win32::Foundation::WIN32_ERROR> {
    let wide = HSTRING::from(name);
    let mut ty = REG_VALUE_TYPE::default();
    let mut buf = [0u8; 4];
    let mut len = buf.len() as u32;
    // SAFETY: Queries a 4-byte DWORD value from an open HKEY.
    let status = unsafe {
        RegQueryValueExW(
            key,
            &wide,
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr()),
            Some(&mut len),
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status.is_err() {
        return Err(status);
    }
    if ty != REG_DWORD || len != 4 {
        return Err(ERROR_INVALID_DATA);
    }
    Ok(Some(u32::from_le_bytes(buf)))
}

fn read_reg_sz_result(
    key: HKEY,
    name: &str,
    max_bytes: u32,
) -> Result<Option<String>, windows::Win32::Foundation::WIN32_ERROR> {
    let wide = HSTRING::from(name);
    let mut ty = REG_VALUE_TYPE::default();
    let mut len = 0u32;
    // SAFETY: Probes value type and byte length first.
    let probe = unsafe { RegQueryValueExW(key, &wide, None, Some(&mut ty), None, Some(&mut len)) };
    if probe == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if probe.is_err() {
        return Err(probe);
    }
    if ty != REG_SZ || len == 0 || len > max_bytes || (len & 1) != 0 {
        return Err(ERROR_INVALID_DATA);
    }
    let mut units = vec![0u16; (len as usize) / 2];
    let mut byte_len = len;
    // SAFETY: `units` owns `byte_len` writable bytes.
    let read = unsafe {
        RegQueryValueExW(
            key,
            &wide,
            None,
            Some(&mut ty),
            Some(units.as_mut_ptr().cast::<u8>()),
            Some(&mut byte_len),
        )
    };
    if read.is_err() {
        return Err(read);
    }
    if ty != REG_SZ {
        return Err(ERROR_INVALID_DATA);
    }
    let valid_units = ((byte_len as usize) / 2).min(units.len());
    Ok(Some(utf16_nul_to_string(&units[..valid_units])))
}

fn write_reg_sz(
    key: HKEY,
    name: &str,
    value: &str,
) -> Result<(), windows::Win32::Foundation::WIN32_ERROR> {
    let wide_name = HSTRING::from(name);
    let units: Vec<u16> = value.encode_utf16().chain([0]).collect();
    // SAFETY: `units` is a valid NUL-terminated UTF-16 slice viewed as little-endian bytes.
    let bytes = unsafe {
        std::slice::from_raw_parts(units.as_ptr().cast::<u8>(), units.len() * size_of::<u16>())
    };
    let status = unsafe { RegSetValueExW(key, &wide_name, 0, REG_SZ, Some(bytes)) };
    if status.is_ok() {
        Ok(())
    } else {
        Err(status)
    }
}

fn ensure_non_volatile_parent() -> Result<(), ManageError> {
    let mut parent = HKEY::default();
    // SAFETY: Ensures `HKLM\SOFTWARE\TailnetDesk` is always created as non-volatile so
    // non-volatile siblings (`InstallState`) never collide with volatile `InstallTx`.
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            TAILNET_DESK_REG_SUBKEY,
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE | KEY_WOW64_64KEY,
            None,
            &mut parent,
            None,
        )
    };
    if status.is_err() {
        return Err(map_reg_err("cannot open TailnetDesk registry key", status));
    }
    unsafe {
        let _ = RegCloseKey(parent);
    }
    Ok(())
}

impl InstallTxStore for Win32InstallTxStore {
    fn read_record(&self) -> Result<Option<InstallTxRecord>, ManageError> {
        let mut handle = HKEY::default();
        // SAFETY: Opens volatile InstallTx key read-only; closed before return.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                INSTALL_TX_REG_SUBKEY,
                0,
                KEY_QUERY_VALUE | KEY_WOW64_64KEY,
                &mut handle,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status.is_err() {
            return Err(map_reg_err("cannot open InstallTx registry key", status));
        }

        let was_running_res = read_reg_dword_result(handle, TX_WAS_RUNNING_VALUE);
        let image_path_res = read_reg_sz_result(handle, TX_IMAGE_PATH_VALUE, 2048);
        let auto_resume_res = read_reg_dword_result(handle, TX_AUTO_RESUME_VALUE);
        let stop_timed_out_res = read_reg_dword_result(handle, TX_STOP_TIMED_OUT_VALUE);
        let tx_id_res = read_reg_sz_result(handle, TX_ID_VALUE, 256);
        unsafe {
            let _ = RegCloseKey(handle);
        }

        let image_path = match image_path_res {
            Ok(Some(path)) if !path.is_empty() => path,
            Ok(_) => {
                return Err(ManageError::failed(
                    "InstallTx registry key exists without valid ImagePath",
                ));
            }
            Err(err) => return Err(map_reg_err("cannot read InstallTx ImagePath", err)),
        };
        let was_running = match was_running_res {
            Ok(Some(1)) => true,
            Ok(Some(0) | None) => false,
            Ok(Some(_)) => {
                return Err(ManageError::failed(
                    "InstallTx WasRunning contains invalid DWORD value",
                ));
            }
            Err(err) => return Err(map_reg_err("cannot read InstallTx WasRunning", err)),
        };
        // Fail-closed: only explicit DWORD `1` permits automatic resume; query error aborts.
        let auto_resume_allowed = match auto_resume_res {
            Ok(Some(1)) => true,
            Ok(Some(_) | None) => false,
            Err(err) => {
                return Err(map_reg_err("cannot read InstallTx AutoResumeAllowed", err));
            }
        };
        // Fail-closed: only explicit DWORD `0` clears indeterminate stop status; missing,
        // non-zero, invalid, or unreadable values keep `stop_timed_out = true` so an initial
        // `RUNNING` observation never erases `InstallTx` prematurely.
        let stop_timed_out = stop_timed_out_res != Ok(Some(0));
        let tx_id = match tx_id_res {
            Ok(opt) => opt.filter(|s| !s.is_empty()),
            Err(err) => return Err(map_reg_err("cannot read InstallTx TxId", err)),
        };

        Ok(Some(InstallTxRecord {
            was_running,
            image_path,
            auto_resume_allowed,
            stop_timed_out,
            tx_id,
        }))
    }

    fn record_before_stop(
        &mut self,
        was_running: bool,
        image_path: &str,
        tx_id: Option<&str>,
    ) -> Result<(), ManageError> {
        // Distinguish genuine NotFound (`Ok(None)`) from read/open errors (`Err`).
        // If existing state is unreadable/ambiguous, abort BEFORE overwriting `AutoResumeAllowed`.
        let existing = self.read_record()?;
        let same_image = existing
            .as_ref()
            .is_some_and(|r| r.image_path.eq_ignore_ascii_case(image_path));
        let prior_running = same_image && existing.as_ref().is_some_and(|r| r.was_running);
        let prior_forbid = same_image && existing.as_ref().is_some_and(|r| !r.auto_resume_allowed);
        let prior_stop_timed_out =
            same_image && existing.as_ref().is_some_and(|r| r.stop_timed_out);
        let effective_running = was_running || prior_running;
        let effective_auto_resume = !prior_forbid;
        ensure_non_volatile_parent()?;

        let mut handle = HKEY::default();
        // SAFETY: Creates/opens volatile `InstallTx` key in 64-bit HKLM view; closed before return.
        let open = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                INSTALL_TX_REG_SUBKEY,
                0,
                None,
                REG_OPTION_VOLATILE,
                KEY_SET_VALUE | KEY_WOW64_64KEY,
                None,
                &mut handle,
                None,
            )
        };
        if open.is_err() {
            return Err(map_reg_err("cannot create volatile InstallTx key", open));
        }

        let dword_running = u32::from(effective_running).to_le_bytes();
        let dword_resume = u32::from(effective_auto_resume).to_le_bytes();
        let dword_timeout = u32::from(prior_stop_timed_out).to_le_bytes();
        let wide_running = HSTRING::from(TX_WAS_RUNNING_VALUE);
        let wide_resume = HSTRING::from(TX_AUTO_RESUME_VALUE);
        let wide_timeout = HSTRING::from(TX_STOP_TIMED_OUT_VALUE);
        // SAFETY: Writes DWORD and REG_SZ values then closes `handle`.
        let w1 =
            unsafe { RegSetValueExW(handle, &wide_running, 0, REG_DWORD, Some(&dword_running)) };
        let w2 = write_reg_sz(handle, TX_IMAGE_PATH_VALUE, image_path);
        let w3 = unsafe { RegSetValueExW(handle, &wide_resume, 0, REG_DWORD, Some(&dword_resume)) };
        let w4 = write_reg_sz(handle, TX_ID_VALUE, tx_id.unwrap_or(""));
        let w5 =
            unsafe { RegSetValueExW(handle, &wide_timeout, 0, REG_DWORD, Some(&dword_timeout)) };
        unsafe {
            let _ = RegCloseKey(handle);
        }
        if w1.is_err() {
            return Err(map_reg_err("cannot write InstallTx WasRunning", w1));
        }
        if let Err(err) = w2 {
            return Err(map_reg_err("cannot write InstallTx ImagePath", err));
        }
        if w3.is_err() {
            return Err(map_reg_err("cannot write InstallTx AutoResumeAllowed", w3));
        }
        if let Err(err) = w4 {
            return Err(map_reg_err("cannot write InstallTx TxId", err));
        }
        if w5.is_err() {
            return Err(map_reg_err("cannot write InstallTx StopTimedOut", w5));
        }
        Ok(())
    }

    fn set_auto_resume_allowed(
        &mut self,
        allowed: bool,
        image_path: &str,
        tx_id: Option<&str>,
    ) -> Result<(), ManageError> {
        ensure_non_volatile_parent()?;
        let mut handle = HKEY::default();
        let mut disposition = REG_CREATE_KEY_DISPOSITION::default();
        // SAFETY: Ensures volatile `InstallTx` key exists and persists `AutoResumeAllowed`
        // (returning any write failure so image replacement aborts fail-closed).
        let open = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                INSTALL_TX_REG_SUBKEY,
                0,
                None,
                REG_OPTION_VOLATILE,
                KEY_SET_VALUE | KEY_WOW64_64KEY,
                None,
                &mut handle,
                Some(&mut disposition),
            )
        };
        if open.is_err() {
            return Err(map_reg_err(
                "cannot open InstallTx to persist AutoResumeAllowed",
                open,
            ));
        }
        let created_new = disposition == REG_CREATED_NEW_KEY;
        let val = u32::from(allowed).to_le_bytes();
        let wide_resume = HSTRING::from(TX_AUTO_RESUME_VALUE);
        let w_resume = unsafe { RegSetValueExW(handle, &wide_resume, 0, REG_DWORD, Some(&val)) };
        let w_img = write_reg_sz(handle, TX_IMAGE_PATH_VALUE, image_path);
        let w_tx = if let Some(id) = tx_id {
            write_reg_sz(handle, TX_ID_VALUE, id)
        } else if created_new {
            write_reg_sz(handle, TX_ID_VALUE, "")
        } else {
            Ok(())
        };
        let w_running = if created_new {
            let zero = 0u32.to_le_bytes();
            let wide_running = HSTRING::from(TX_WAS_RUNNING_VALUE);
            unsafe { RegSetValueExW(handle, &wide_running, 0, REG_DWORD, Some(&zero)) }
        } else {
            ERROR_SUCCESS
        };
        let w_timeout = if created_new {
            let zero = 0u32.to_le_bytes();
            let wide_timeout = HSTRING::from(TX_STOP_TIMED_OUT_VALUE);
            unsafe { RegSetValueExW(handle, &wide_timeout, 0, REG_DWORD, Some(&zero)) }
        } else {
            ERROR_SUCCESS
        };
        unsafe {
            let _ = RegCloseKey(handle);
        }
        if w_resume.is_err() {
            return Err(map_reg_err(
                "cannot persist InstallTx AutoResumeAllowed",
                w_resume,
            ));
        }
        if let Err(err) = w_img {
            return Err(map_reg_err("cannot persist InstallTx ImagePath", err));
        }
        if let Err(err) = w_tx {
            return Err(map_reg_err("cannot persist InstallTx TxId", err));
        }
        if w_running.is_err() {
            return Err(map_reg_err(
                "cannot persist InstallTx WasRunning",
                w_running,
            ));
        }
        if w_timeout.is_err() {
            return Err(map_reg_err(
                "cannot persist InstallTx StopTimedOut",
                w_timeout,
            ));
        }
        Ok(())
    }

    fn set_stop_timed_out(&mut self, timed_out: bool) -> Result<(), ManageError> {
        let mut handle = HKEY::default();
        // SAFETY: Persists `StopTimedOut` on existing volatile `InstallTx` key and propagates errors.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                INSTALL_TX_REG_SUBKEY,
                0,
                KEY_SET_VALUE | KEY_WOW64_64KEY,
                &mut handle,
            )
        };
        if status.is_err() {
            return Err(map_reg_err(
                "cannot open InstallTx to persist StopTimedOut",
                status,
            ));
        }
        let val = u32::from(timed_out).to_le_bytes();
        let wide_timeout = HSTRING::from(TX_STOP_TIMED_OUT_VALUE);
        let w = unsafe { RegSetValueExW(handle, &wide_timeout, 0, REG_DWORD, Some(&val)) };
        unsafe {
            let _ = RegCloseKey(handle);
        }
        if w.is_err() {
            return Err(map_reg_err("cannot persist InstallTx StopTimedOut", w));
        }
        Ok(())
    }

    fn clear(&mut self) {
        // SAFETY: Removes volatile `InstallTx` subkey in 64-bit HKLM view (best-effort).
        unsafe {
            let _ = RegDeleteKeyExW(
                HKEY_LOCAL_MACHINE,
                INSTALL_TX_REG_SUBKEY,
                KEY_WOW64_64KEY.0,
                0,
            );
        }
    }
}

// ---------- Diagnostic handoff store (HKLM\SOFTWARE\TailnetDesk\LastInstallDiag) ----------

pub trait DiagStore {
    fn write_diag(&mut self, diag: &InstallDiag) -> bool;
    fn clear_diag(&mut self);
}

pub struct Win32DiagStore;

impl DiagStore for Win32DiagStore {
    fn write_diag(&mut self, diag: &InstallDiag) -> bool {
        let Ok(json) = encode_install_diag_string(diag) else {
            return false;
        };
        let mut handle = HKEY::default();
        // SAFETY: Admin/SYSTEM-writable, standard-user-readable HKLM key (`KEY_WOW64_64KEY`).
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                TAILNET_DESK_REG_SUBKEY,
                0,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE | KEY_WOW64_64KEY,
                None,
                &mut handle,
                None,
            )
        };
        if status.is_err() {
            return false;
        }
        let wrote = write_reg_sz(handle, LAST_INSTALL_DIAG_VALUE, &json).is_ok();
        unsafe {
            let _ = RegCloseKey(handle);
        }
        wrote
    }

    fn clear_diag(&mut self) {
        let mut handle = HKEY::default();
        // SAFETY: Deletes only `LastInstallDiag` value under `HKLM\SOFTWARE\TailnetDesk`.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                TAILNET_DESK_REG_SUBKEY,
                0,
                KEY_SET_VALUE | KEY_WOW64_64KEY,
                &mut handle,
            )
        };
        if status.is_err() {
            return;
        }
        let wide_name = HSTRING::from(LAST_INSTALL_DIAG_VALUE);
        unsafe {
            let _ = RegDeleteValueW(handle, &wide_name);
            let _ = RegCloseKey(handle);
        }
    }
}

// ---------- CLI Serialization Mutex (Admin-bound Win32 Private Namespace) ----------

static NEXT_LOCK_ALIAS_SEQ: AtomicU64 = AtomicU64::new(1);

struct BoundaryGuard(HANDLE);

impl Drop for BoundaryGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Handle was created by `CreateBoundaryDescriptorW` and is still owned.
            unsafe {
                DeleteBoundaryDescriptor(self.0);
            }
        }
    }
}

struct PrivateNamespaceGuard(HANDLE);

impl Drop for PrivateNamespaceGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // Close without `PRIVATE_NAMESPACE_FLAG_DESTROY` so other live admin holders/waiters
            // keep sharing the same namespace until the last handle closes.
            // SAFETY: Handle was created or opened by `CreatePrivateNamespaceW`/`OpenPrivateNamespaceW`.
            unsafe {
                let _ = ClosePrivateNamespace(self.0, 0);
            }
        }
    }
}

struct LocalSdGuard(PSECURITY_DESCRIPTOR);

impl Drop for LocalSdGuard {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            // SAFETY: Descriptor was allocated via `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
            unsafe {
                let _ = LocalFree(HLOCAL(self.0 .0));
            }
        }
    }
}

/// CLI serialization guard backed by an Admin-bound Win32 Private Namespace mutex.
///
/// Drop order is critical: `Drop::drop` releases mutex ownership first, then `handle`
/// closes the mutex kernel handle, and finally `_namespace` closes the private namespace
/// handle without destroying it while any peer still holds a handle.
pub struct InstallLockGuard {
    handle: OwnedHandle,
    _namespace: PrivateNamespaceGuard,
    held: bool,
}

impl Drop for InstallLockGuard {
    fn drop(&mut self) {
        if self.held {
            // SAFETY: We acquired ownership of this mutex handle in `acquire_private_lock`.
            unsafe {
                let _ = ReleaseMutex(HANDLE(self.handle.as_raw_handle()));
            }
        }
    }
}

fn map_lock_win32_err(context: &str, err: WIN32_ERROR) -> ManageError {
    if err == ERROR_ACCESS_DENIED {
        ManageError::access_or_policy(format!("{context} ({})", err.0))
    } else {
        ManageError::service_stop_timeout(format!("{context} ({})", err.0))
    }
}

pub fn acquire_install_lock() -> Result<InstallLockGuard, ManageError> {
    // Both elevated Administrators and LocalSystem carry `BUILTIN\Administrators`
    // enabled in their tokens; standard users and unelevated split-token admins do not.
    let mut sid_buf = [0u32; 17];
    let mut sid_size = size_of_val(&sid_buf) as u32;
    let admin_sid = PSID(sid_buf.as_mut_ptr().cast());
    // SAFETY: `sid_buf` is 4-byte aligned and 68 bytes (`SECURITY_MAX_SID_SIZE`).
    unsafe {
        CreateWellKnownSid(WinBuiltinAdministratorsSid, None, admin_sid, &mut sid_size).map_err(
            |e| ManageError::access_or_policy(format!("cannot build administrator SID: {e}")),
        )?;
    }
    acquire_private_lock(
        INSTALL_LOCK_BOUNDARY_NAME,
        INSTALL_MUTEX_NAME,
        admin_sid,
        INSTALL_LOCK_WAIT_MS,
        true,
    )
}

pub(crate) fn acquire_private_lock(
    boundary_name: &str,
    mutex_leaf_name: &str,
    required_sid: PSID,
    wait_ms: u32,
    protect_admin_dacl: bool,
) -> Result<InstallLockGuard, ManageError> {
    let wide_boundary = HSTRING::from(boundary_name);
    // SAFETY: Creates a boundary descriptor wrapped immediately in `BoundaryGuard`.
    let raw_boundary = unsafe { CreateBoundaryDescriptorW(&wide_boundary, 0) };
    if raw_boundary.is_invalid() {
        let err = unsafe { GetLastError() };
        return Err(map_lock_win32_err(
            "cannot create install lock boundary descriptor",
            err,
        ));
    }
    let mut boundary = BoundaryGuard(raw_boundary);
    // SAFETY: `AddSIDToBoundaryDescriptor` may reallocate and update `boundary.0`.
    unsafe {
        AddSIDToBoundaryDescriptor(&mut boundary.0, required_sid).map_err(|e| {
            ManageError::access_or_policy(format!("cannot bind install lock boundary SID: {e}"))
        })?;
    }

    let sd_guard = if protect_admin_dacl {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `LocalSdGuard` ensures `sd` is freed on every exit path.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(INSTALL_LOCK_SDDL),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .map_err(|e| {
                ManageError::service_stop_timeout(format!("cannot build install lock ACL: {e}"))
            })?;
        }
        Some(LocalSdGuard(sd))
    } else {
        None
    };

    let sa = sd_guard.as_ref().map(|sd| SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0 .0,
        bInheritHandle: false.into(),
    });
    let sa_ptr = sa.as_ref().map(|s| s as *const SECURITY_ATTRIBUTES);

    // `lpAliasPrefix` is strictly process-local; the kernel identifies the shared private
    // namespace solely by the boundary descriptor. Using a unique per-call alias avoids
    // `ERROR_DUP_NAME` when two threads in the same process open the same boundary.
    let alias = format!(
        "TndManageNs{}",
        NEXT_LOCK_ALIAS_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let wide_alias = HSTRING::from(&alias);

    let mut ns_handle = HANDLE::default();
    for attempt in 0..8 {
        // SAFETY: `sa_ptr` and `boundary.0` remain valid across the call.
        let created = unsafe { CreatePrivateNamespaceW(sa_ptr, boundary.0 .0, &wide_alias) };
        if !created.is_invalid() {
            ns_handle = created;
            break;
        }
        // SAFETY: Reads last Win32 error immediately after failed CreatePrivateNamespaceW.
        let err = unsafe { GetLastError() };
        if err == ERROR_ALREADY_EXISTS {
            // SAFETY: `boundary.0` and `wide_alias` remain valid across the call.
            let opened = unsafe { OpenPrivateNamespaceW(boundary.0 .0, &wide_alias) };
            if !opened.is_invalid() {
                ns_handle = opened;
                break;
            }
            // SAFETY: Reads last Win32 error immediately after failed OpenPrivateNamespaceW.
            let open_err = unsafe { GetLastError() };
            if matches!(open_err, ERROR_PATH_NOT_FOUND | ERROR_FILE_NOT_FOUND) && attempt < 7 {
                thread::sleep(Duration::from_millis(15));
                continue;
            }
            return Err(map_lock_win32_err(
                "cannot open install lock private namespace",
                open_err,
            ));
        }
        return Err(map_lock_win32_err(
            "cannot create install lock private namespace",
            err,
        ));
    }
    if ns_handle.is_invalid() {
        return Err(ManageError::service_stop_timeout(
            "cannot acquire install lock private namespace",
        ));
    }
    let namespace = PrivateNamespaceGuard(ns_handle);

    let full_mutex_name = format!(r"{alias}\{mutex_leaf_name}");
    let wide_mutex = HSTRING::from(&full_mutex_name);
    // SAFETY: Private namespace alias is active while `namespace` is live.
    let raw_mutex = unsafe { CreateMutexW(sa_ptr, false, &wide_mutex) }.map_err(|e| {
        if e.code() == ERROR_ACCESS_DENIED.to_hresult() {
            ManageError::access_or_policy(format!("cannot create install lock mutex: {e}"))
        } else {
            ManageError::service_stop_timeout(format!("cannot create install lock mutex: {e}"))
        }
    })?;

    // SAFETY: `raw_mutex` is a valid mutex handle owned by this guard.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw_mutex.0) };

    // SAFETY: `handle` stays live throughout WaitForSingleObject.
    let wait = unsafe { WaitForSingleObject(HANDLE(handle.as_raw_handle()), wait_ms) };
    if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
        Ok(InstallLockGuard {
            handle,
            _namespace: namespace,
            held: true,
        })
    } else {
        Err(ManageError::service_stop_timeout(
            "Another TailnetDesk installation or removal is already in progress",
        ))
    }
}

// ---------- Path normalization & Process Discovery ----------

/// Normalizes a Win32 path for exact case-insensitive comparison, stripping any
/// extended-length `\\?\` prefix and normalizing separators.
pub fn normalize_win32_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('/', "\\");
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(unc) = raw.strip_prefix(r"\\?\unc\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw
    };
    stripped.trim_end_matches('\\').to_lowercase()
}

fn utf16_nul_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn sanitize_diag_text(input: &str, max_chars: usize) -> String {
    input
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{200B}'..='\u{200F}'
                        | '\u{2028}'..='\u{202F}'
                        | '\u{2060}'..='\u{206F}'
                        | '\u{FEFF}'
                )
        })
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn query_process_image_path(handle: HANDLE) -> Option<PathBuf> {
    let mut cap = 512usize;
    for _ in 0..4 {
        let mut buf = vec![0u16; cap];
        let mut len = buf.len() as u32;
        // SAFETY: `buf` has writable length `len` UTF-16 units.
        match unsafe {
            QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
        } {
            Ok(()) => {
                let actual = (len as usize).min(buf.len());
                return Some(PathBuf::from(OsString::from_wide(&buf[..actual])));
            }
            Err(err) if err.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {
                cap = cap.saturating_mul(2).min(32_768);
            }
            Err(_) => return None,
        }
    }
    None
}

fn query_process_creation_time(handle: HANDLE) -> Option<u64> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: `handle` is live and has PROCESS_QUERY_LIMITED_INFORMATION.
    unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user).ok()? };
    Some(((creation.dwHighDateTime as u64) << 32) | (creation.dwLowDateTime as u64))
}

fn is_process_alive(handle: HANDLE) -> bool {
    // SAFETY: Zero-timeout poll on live process handle with PROCESS_SYNCHRONIZE.
    unsafe { WaitForSingleObject(handle, 0) == WAIT_TIMEOUT }
}

fn query_pid_image_path(pid: u32) -> Option<PathBuf> {
    // SAFETY: Opens a query-only handle to `pid` and closes it immediately.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let path = query_process_image_path(handle);
    unsafe {
        let _ = CloseHandle(handle);
    }
    path
}

fn query_pid_session(pid: u32) -> Option<u32> {
    let mut sid = 0u32;
    // SAFETY: `sid` is a valid out pointer for ProcessIdToSessionId.
    unsafe { ProcessIdToSessionId(pid, &mut sid).ok()? };
    Some(sid)
}

fn snapshot_exe_names() -> HashMap<u32, String> {
    let mut map = HashMap::new();
    // SAFETY: ToolHelp32 snapshot handle is wrapped in OwnedHandle and closed on drop.
    let Ok(raw_snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return map;
    };
    let snap = unsafe { OwnedHandle::from_raw_handle(raw_snap.0) };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: `entry.dwSize` is initialized to `size_of::<PROCESSENTRY32W>()`.
    if unsafe { Process32FirstW(HANDLE(snap.as_raw_handle()), &mut entry) }.is_ok() {
        loop {
            let name = utf16_nul_to_string(&entry.szExeFile);
            if !name.is_empty() {
                map.insert(entry.th32ProcessID, name);
            }
            if unsafe { Process32NextW(HANDLE(snap.as_raw_handle()), &mut entry) }.is_err() {
                break;
            }
        }
    }
    map
}

/// Finds running processes whose full Win32 image path matches `target_exe`
/// (excluding the current process).
pub fn find_processes_by_exact_image(target_exe: &Path) -> Vec<MatchedProcess> {
    let Some(expected_file) = target_exe.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    let expected_norm = normalize_win32_path(target_exe);
    let self_pid = unsafe { GetCurrentProcessId() };

    let Ok(raw_snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return Vec::new();
    };
    // SAFETY: `raw_snap` is a valid snapshot handle owned for this function.
    let snap = unsafe { OwnedHandle::from_raw_handle(raw_snap.0) };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };

    let mut matches = Vec::new();
    // SAFETY: `entry.dwSize` is initialized before calling Process32FirstW/NextW.
    if unsafe { Process32FirstW(HANDLE(snap.as_raw_handle()), &mut entry) }.is_ok() {
        loop {
            let pid = entry.th32ProcessID;
            if pid != 0 && pid != self_pid {
                let exe_name = utf16_nul_to_string(&entry.szExeFile);
                if exe_name.eq_ignore_ascii_case(expected_file) {
                    if let Some(actual_path) = query_pid_image_path(pid) {
                        if normalize_win32_path(&actual_path) == expected_norm {
                            matches.push(MatchedProcess {
                                pid,
                                session_id: query_pid_session(pid),
                            });
                        }
                    }
                }
            }
            if unsafe { Process32NextW(HANDLE(snap.as_raw_handle()), &mut entry) }.is_err() {
                break;
            }
        }
    }
    matches
}

/// Waits until all processes executing `target_exe` (such as `tailnet-desk-svc.exe`
/// main service and `--helper` / `--host-worker` children) exit, or fails with
/// `EXIT_SERVICE_STOP_TIMEOUT` (42) on deadline expiry.
pub fn wait_for_image_processes_exit(
    target_exe: &Path,
    deadline: Instant,
) -> Result<(), ManageError> {
    loop {
        let running = find_processes_by_exact_image(target_exe);
        if running.is_empty() {
            return Ok(());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(ManageError::service_stop_timeout(
                "Timed out waiting for service child processes to exit",
            ));
        }
        let slice_ms = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(250))
            .as_millis() as u32;
        let first_pid = running[0].pid;
        // SAFETY: Best-effort SYNCHRONIZE wait on the matched PID; handle always closed.
        let waited = unsafe {
            if let Ok(proc_handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, first_pid) {
                let _ = WaitForSingleObject(proc_handle, slice_ms.max(1));
                let _ = CloseHandle(proc_handle);
                true
            } else {
                false
            }
        };
        if !waited {
            thread::sleep(Duration::from_millis(100));
        }
    }
}

// ---------- Hardened Graceful + Verified-Instance GUI Closure ----------

struct VerifiedGuiInstance {
    pid: u32,
    handle: OwnedHandle,
    can_terminate: bool,
    creation_time: u64,
}

impl VerifiedGuiInstance {
    fn raw(&self) -> HANDLE {
        HANDLE(self.handle.as_raw_handle())
    }

    fn verify_live_same_instance(&self, expected_norm: &str, my_session: Option<u32>) -> bool {
        is_process_alive(self.raw())
            && query_process_creation_time(self.raw()) == Some(self.creation_time)
            && query_pid_session(self.pid) == my_session
            && query_process_image_path(self.raw())
                .is_some_and(|p| normalize_win32_path(&p) == expected_norm)
    }
}

struct EnumWindowsState {
    target_pids: HashSet<u32>,
    hwnds: Vec<(HWND, u32)>,
}

unsafe extern "system" fn collect_matching_windows(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if lparam.0 == 0 {
        return BOOL(0);
    }
    // SAFETY: Caller passes a valid mutable pointer to `EnumWindowsState` for the duration of EnumWindows.
    let state = unsafe { &mut *(lparam.0 as *mut EnumWindowsState) };
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if state.target_pids.contains(&pid) {
        state.hwnds.push((hwnd, pid));
    }
    BOOL(1)
}

fn hwnd_still_owned_by(hwnd: HWND, expected_pid: u32) -> bool {
    let mut current_pid = 0u32;
    // SAFETY: Queries thread/process owner of `hwnd`; returns 0 if `hwnd` is no longer valid.
    let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut current_pid)) };
    tid != 0 && current_pid == expected_pid
}

fn send_graceful_close_verified(
    instances: &[VerifiedGuiInstance],
    expected_norm: &str,
    my_session: Option<u32>,
    deadline: Instant,
) {
    let by_pid: HashMap<u32, &VerifiedGuiInstance> =
        instances.iter().map(|inst| (inst.pid, inst)).collect();
    let mut state = EnumWindowsState {
        target_pids: by_pid.keys().copied().collect(),
        hwnds: Vec::new(),
    };
    // SAFETY: `state` stays alive on stack until EnumWindows returns.
    unsafe {
        let _ = EnumWindows(
            Some(collect_matching_windows),
            LPARAM((&raw mut state) as isize),
        );
    }

    for (hwnd, expected_pid) in state.hwnds {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let Some(inst) = by_pid.get(&expected_pid) else {
            continue;
        };
        if !inst.verify_live_same_instance(expected_norm, my_session)
            || !hwnd_still_owned_by(hwnd, expected_pid)
        {
            continue;
        }

        let per_call_ms = remaining.min(Duration::from_millis(500)).as_millis().max(1) as u32;
        let mut consent = 0usize;
        // SAFETY: Bounded synchronous WM_QUERYENDSESSION; only sends WM_ENDSESSION(TRUE)
        // when the verified window explicitly consented (`consent != 0`).
        let queried = unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_QUERYENDSESSION,
                WPARAM(0),
                LPARAM(ENDSESSION_CLOSEAPP as isize),
                SMTO_ABORTIFHUNG,
                per_call_ms,
                Some(&mut consent),
            )
        };
        if queried.0 != 0 && consent != 0 {
            let rem2 = deadline.saturating_duration_since(Instant::now());
            if !rem2.is_zero()
                && inst.verify_live_same_instance(expected_norm, my_session)
                && hwnd_still_owned_by(hwnd, expected_pid)
            {
                let end_ms = rem2.min(Duration::from_millis(500)).as_millis().max(1) as u32;
                unsafe {
                    let _ = SendMessageTimeoutW(
                        hwnd,
                        WM_ENDSESSION,
                        WPARAM(1),
                        LPARAM(ENDSESSION_CLOSEAPP as isize),
                        SMTO_ABORTIFHUNG,
                        end_ms,
                        None,
                    );
                }
            }
        }
        if inst.verify_live_same_instance(expected_norm, my_session)
            && hwnd_still_owned_by(hwnd, expected_pid)
        {
            unsafe {
                let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// Gracefully closes verified `$PROGRAMFILES64\TailnetDesk\tailnet-desk.exe` processes
/// in the caller's session under a single shared 5-second grace deadline, retaining the
/// original verified process handles and creation times so PID/HWND reuse cannot happen
/// and only graced instances are terminated if they fail to exit.
///
/// Never touches other sessions or any non-TailnetDesk executable.
/// Returns any remaining verified `tailnet-desk.exe` processes (such as those in other
/// sessions or instances that could not be opened/terminated).
pub fn close_verified_gui_processes(gui_exe: &Path) -> Vec<DiagHolder> {
    let expected_norm = normalize_win32_path(gui_exe);
    let my_session = crate::desktop::current_session();
    let deadline = Instant::now() + GUI_GRACEFUL_TIMEOUT;

    let initial = find_processes_by_exact_image(gui_exe);
    if initial.is_empty() {
        return Vec::new();
    }

    // Pin verified same-session instances immediately so PIDs cannot be recycled while open.
    let mut graced: Vec<VerifiedGuiInstance> = Vec::new();
    for proc_info in initial
        .into_iter()
        .filter(|p| my_session.is_some() && p.session_id == my_session)
    {
        // SAFETY: Opened handles are immediately wrapped in OwnedHandle and verified.
        let opened = unsafe {
            match OpenProcess(
                PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                proc_info.pid,
            ) {
                Ok(h) => Some((OwnedHandle::from_raw_handle(h.0), true)),
                Err(_) => OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    false,
                    proc_info.pid,
                )
                .ok()
                .map(|h| (OwnedHandle::from_raw_handle(h.0), false)),
            }
        };
        if let Some((handle, can_terminate)) = opened {
            let raw = HANDLE(handle.as_raw_handle());
            let path_ok = query_process_image_path(raw)
                .is_some_and(|p| normalize_win32_path(&p) == expected_norm);
            let session_ok = query_pid_session(proc_info.pid) == my_session;
            if let Some(creation_time) = query_process_creation_time(raw) {
                if path_ok && session_ok && is_process_alive(raw) {
                    graced.push(VerifiedGuiInstance {
                        pid: proc_info.pid,
                        handle,
                        can_terminate,
                        creation_time,
                    });
                }
            }
        }
    }

    if !graced.is_empty() {
        send_graceful_close_verified(&graced, &expected_norm, my_session, deadline);

        while Instant::now() < deadline {
            if graced.iter().all(|inst| !is_process_alive(inst.raw())) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }

        // Terminate ONLY graced instances that are still alive, still verified to the exact
        // same creation timestamp, image path, and session.
        for inst in &graced {
            if inst.can_terminate && inst.verify_live_same_instance(&expected_norm, my_session) {
                // SAFETY: Exact pinned handle verified above; waits for kernel teardown.
                unsafe {
                    let _ = TerminateProcess(inst.raw(), 0);
                    let _ = WaitForSingleObject(inst.raw(), GUI_TERMINATE_WAIT_MS);
                }
            }
        }
    }
    drop(graced);

    // Report any remaining verified `tailnet-desk.exe` (e.g. another user session).
    find_processes_by_exact_image(gui_exe)
        .into_iter()
        .map(|p| DiagHolder {
            pid: p.pid,
            name: "tailnet-desk.exe".to_owned(),
            session_id: p.session_id.unwrap_or(u32::MAX),
            app_type: "MainWindow".to_owned(),
        })
        .collect()
}

// ---------- Read-Only Restart Manager & Fallback File Lock Probe ----------

struct RmSessionGuard(u32);

impl Drop for RmSessionGuard {
    fn drop(&mut self) {
        // SAFETY: Ends the session opened by RmStartSession.
        unsafe {
            let _ = RmEndSession(self.0);
        }
    }
}

pub fn rm_app_type_label(app_type: RM_APP_TYPE) -> &'static str {
    if app_type == RmUnknownApp {
        "Unknown"
    } else if app_type == RmMainWindow {
        "MainWindow"
    } else if app_type == RmOtherWindow {
        "OtherWindow"
    } else if app_type == RmService {
        "Service"
    } else if app_type == RmExplorer {
        "Explorer"
    } else if app_type == RmConsole {
        "Console"
    } else if app_type == RmCritical {
        "Critical"
    } else {
        "Unknown"
    }
}

/// Strictly read-only Windows Restart Manager query for a single file path.
/// Never calls `RmShutdown`. Retries `ERROR_MORE_DATA` up to 5 times.
pub fn query_rm_holders_readonly(target_path: &Path) -> Result<RmQueryResult, ManageError> {
    if !target_path.exists() {
        return Ok(RmQueryResult::default());
    }

    let mut session_handle = 0u32;
    let mut session_key = [0u16; (CCH_RM_SESSION_KEY as usize) + 1];
    // SAFETY: `session_key` has space for CCH_RM_SESSION_KEY + NUL terminator.
    let start_err =
        unsafe { RmStartSession(&mut session_handle, 0, PWSTR(session_key.as_mut_ptr())) };
    if start_err != ERROR_SUCCESS {
        return Err(ManageError::failed(format!(
            "RmStartSession failed ({})",
            start_err.0
        )));
    }
    let session = RmSessionGuard(session_handle);

    let wide_path = HSTRING::from(target_path.as_os_str());
    let files = [PCWSTR(wide_path.as_ptr())];
    // SAFETY: `wide_path` outlives `files` and `RmRegisterResources`.
    let reg_err = unsafe { RmRegisterResources(session.0, Some(&files), None, None) };
    if reg_err != ERROR_SUCCESS {
        return Err(ManageError::failed(format!(
            "RmRegisterResources failed ({})",
            reg_err.0
        )));
    }

    let mut proc_info_needed = 0u32;
    let mut proc_info_count: u32;
    let mut reboot_reasons = 0u32;
    let mut buffer: Vec<RM_PROCESS_INFO> = Vec::new();
    let mut completed = false;

    for _ in 0..=RM_MAX_MORE_DATA_RETRIES {
        proc_info_count = buffer.len() as u32;
        let ptr = if buffer.is_empty() {
            None
        } else {
            Some(buffer.as_mut_ptr())
        };
        // SAFETY: `buffer` has capacity `proc_info_count` elements.
        let list_err = unsafe {
            RmGetList(
                session.0,
                &mut proc_info_needed,
                &mut proc_info_count,
                ptr,
                &mut reboot_reasons,
            )
        };
        if list_err == ERROR_SUCCESS {
            buffer.truncate(proc_info_count as usize);
            completed = true;
            break;
        }
        if list_err == ERROR_MORE_DATA {
            let next_len = (proc_info_needed as usize).saturating_add(8);
            buffer.resize(next_len, RM_PROCESS_INFO::default());
            continue;
        }
        return Err(ManageError::failed(format!(
            "RmGetList failed ({})",
            list_err.0
        )));
    }

    if !completed {
        return Err(ManageError::failed(
            "Restart Manager holder list exceeded retry limit",
        ));
    }

    let self_pid = unsafe { GetCurrentProcessId() };
    let exe_names = if buffer.is_empty() {
        HashMap::new()
    } else {
        snapshot_exe_names()
    };

    let mut holders = Vec::new();
    let mut seen = HashSet::new();
    for info in &buffer {
        let pid = info.Process.dwProcessId;
        if pid == 0 || pid == self_pid || !seen.insert(pid) {
            continue;
        }
        // Prefer executable image basename over RM strAppName to avoid leaking window titles.
        let name = query_pid_image_path(pid)
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .or_else(|| exe_names.get(&pid).cloned())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let svc = utf16_nul_to_string(&info.strServiceShortName);
                (!svc.is_empty()).then_some(svc)
            })
            .or_else(|| {
                let app = utf16_nul_to_string(&info.strAppName);
                (!app.is_empty()).then_some(app)
            })
            .unwrap_or_else(|| format!("PID-{pid}"));
        let safe_name = sanitize_diag_text(&name, 64);
        holders.push(DiagHolder {
            pid,
            name: if safe_name.is_empty() {
                format!("PID-{pid}")
            } else {
                safe_name
            },
            session_id: info.TSSessionId,
            app_type: rm_app_type_label(info.ApplicationType).to_owned(),
        });
    }

    Ok(RmQueryResult {
        reboot_reasons,
        holders,
    })
}

/// A successful Restart Manager query can still miss a sharing violation.
/// Request the access needed to hash and rename, without deleting anything.
pub fn probe_file_delete_locked(target_path: &Path) -> Result<bool, ManageError> {
    if !target_path.exists() {
        return Ok(false);
    }
    stage::reject_reparse_point_path(target_path)?;
    match OpenOptions::new()
        .access_mode(DELETE.0 | FILE_READ_DATA.0)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_DELETE.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(target_path)
    {
        Ok(_handle) => Ok(false),
        Err(err)
            if matches!(
                err.raw_os_error(),
                Some(code) if code == ERROR_FILE_NOT_FOUND.0 as i32 || code == ERROR_PATH_NOT_FOUND.0 as i32
            ) =>
        {
            Ok(false)
        }
        Err(err) if err.raw_os_error() == Some(ERROR_SHARING_VIOLATION.0 as i32) => Ok(true),
        Err(err)
            if err.raw_os_error() == Some(ERROR_ACCESS_DENIED.0 as i32)
                || err.kind() == io::ErrorKind::PermissionDenied =>
        {
            Err(ManageError::access_or_policy(format!(
                "access denied probing file lock: {err}"
            )))
        }
        Err(_) => Ok(true),
    }
}

pub fn is_other_user_session(my_session: Option<u32>, holder_session: u32) -> bool {
    holder_session != 0
        && holder_session != u32::MAX
        && my_session.is_some_and(|mine| mine != holder_session)
}

/// Classifies non-empty lock holders into `EXIT_OTHER_SESSION_LOCK` (41) vs
/// `EXIT_THIRD_PARTY_LOCK` (40). Session 0 services (such as `MsMpEng.exe`) and
/// unknown sessions (`u32::MAX`) are classified as `40`, not interactive other-user
/// sessions (`41`).
pub fn classify_lock_holders(my_session: Option<u32>, holders: &[DiagHolder]) -> Option<i32> {
    if holders.is_empty() {
        return None;
    }
    if holders
        .iter()
        .any(|h| is_other_user_session(my_session, h.session_id))
    {
        Some(EXIT_OTHER_SESSION_LOCK)
    } else {
        Some(EXIT_THIRD_PARTY_LOCK)
    }
}

/// Serializes an [`InstallDiag`] into compact UTF-8 JSON guaranteed to stay within
/// [`MAX_INSTALL_DIAG_BYTES`] (8 KiB) in both UTF-8 and UTF-16LE `REG_SZ` storage.
pub fn encode_install_diag_string(diag: &InstallDiag) -> Result<String, ManageError> {
    let mut clean = InstallDiag {
        code: diag.code,
        written_unix: diag.written_unix,
        action: sanitize_diag_text(&diag.action, 48),
        target: sanitize_diag_text(&diag.target, 512),
        reboot_reasons: diag.reboot_reasons,
        holders: diag
            .holders
            .iter()
            .take(32)
            .map(|h| DiagHolder {
                pid: h.pid,
                name: sanitize_diag_text(&h.name, 64),
                session_id: h.session_id,
                app_type: sanitize_diag_text(&h.app_type, 32),
            })
            .collect(),
    };

    let fits = |text: &str| {
        text.len() <= MAX_INSTALL_DIAG_BYTES
            && (text.encode_utf16().count() + 1) * size_of::<u16>() <= MAX_INSTALL_DIAG_BYTES
    };

    loop {
        let text = serde_json::to_string(&clean)
            .map_err(|e| ManageError::failed(format!("cannot serialize diagnostic JSON: {e}")))?;
        if fits(&text) {
            return Ok(text);
        }
        if clean.holders.is_empty() {
            let next_len = clean.target.chars().count() / 2;
            clean.target = clean.target.chars().take(next_len).collect();
            let retry = serde_json::to_string(&clean).map_err(|e| {
                ManageError::failed(format!("cannot serialize diagnostic JSON: {e}"))
            })?;
            if fits(&retry) {
                return Ok(retry);
            }
            return Err(ManageError::failed("diagnostic payload exceeds 8 KiB"));
        }
        clean.holders.pop();
    }
}

pub fn encode_install_diag(diag: &InstallDiag) -> Result<Vec<u8>, ManageError> {
    encode_install_diag_string(diag).map(String::into_bytes)
}

pub fn write_install_diag(diag: &InstallDiag) -> bool {
    Win32DiagStore.write_diag(diag)
}

pub fn clear_install_diag() {
    Win32DiagStore.clear_diag();
}

pub(super) fn write_file_diag(store: &mut impl DiagStore, action: &str, target: &Path, code: i32) {
    store.write_diag(&InstallDiag {
        code,
        written_unix: crate::now_unix(),
        action: action.to_owned(),
        target: target.to_string_lossy().into_owned(),
        reboot_reasons: 0,
        holders: Vec::new(),
    });
}

// ---------- Installed and staged file verification ----------

pub(super) fn file_read_error(error: io::Error) -> ManageError {
    let locked = [ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION]
        .iter()
        .any(|code| error.raw_os_error() == Some(code.0 as i32));
    if locked {
        ManageError::third_party_lock(format!("file is in use: {error}"))
    } else {
        ManageError::service_backup_state(format!("cannot read file: {error}"))
    }
}

fn open_regular_non_reparse(path: &Path) -> Result<File, ManageError> {
    if let Some(parent) = path.parent() {
        stage::reject_reparse_point_path(parent)?;
    }
    stage::reject_reparse_point_path(path)?;

    let file = OpenOptions::new()
        .access_mode(FILE_READ_DATA.0 | FILE_READ_ATTRIBUTES.0)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_DELETE.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .map_err(file_read_error)?;

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` handle stays live for the query.
    unsafe {
        GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info).map_err(|e| {
            ManageError::service_backup_state(format!("cannot inspect installed file: {e}"))
        })?;
    }
    let size = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
    if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_DIRECTORY.0) != 0
        || info.nNumberOfLinks != 1
    {
        return Err(ManageError::service_backup_state(
            "Refusing a redirected or multi-linked file",
        ));
    }
    if size == 0 {
        return Err(ManageError::service_backup_state("file is empty"));
    }
    Ok(file)
}

pub(super) fn sha256_regular_non_reparse(path: &Path) -> Result<String, ManageError> {
    let mut file = open_regular_non_reparse(path)?;
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher).map_err(file_read_error)?;
    Ok(format!("{:X}", hasher.finalize()))
}

/// Verifies the staged GUI exists, is not a reparse
/// point, and matches `expected_gui_hash` (64 hex chars, case-insensitive).
/// On mismatch, absence, or reparse point, writes `LastInstallDiag` (`code: 44`)
/// and returns `EXIT_GUI_HASH_MISMATCH` (44).
pub fn verify_gui_binary_with<D: DiagStore>(
    gui_exe: &Path,
    expected_gui_hash: &str,
    diag_store: &mut D,
) -> Result<(), ManageError> {
    if !is_valid_sha256_hex(expected_gui_hash) {
        return Err(ManageError::failed("Invalid expected GUI hash"));
    }
    let verify_result = sha256_regular_non_reparse(gui_exe)
        .map_err(|error| ManageError::gui_hash_mismatch(error.to_string()))
        .and_then(|actual| {
            if actual.eq_ignore_ascii_case(expected_gui_hash) {
                Ok(())
            } else {
                Err(ManageError::gui_hash_mismatch(
                    "Staged tailnet-desk.exe SHA-256 mismatch",
                ))
            }
        });

    match verify_result {
        Ok(()) => {
            diag_store.clear_diag();
            Ok(())
        }
        Err(err) => {
            let rm = query_rm_holders_readonly(gui_exe).unwrap_or_default();
            let diag = InstallDiag {
                code: EXIT_GUI_HASH_MISMATCH,
                written_unix: crate::now_unix(),
                action: "verify-gui".to_owned(),
                target: gui_exe.to_string_lossy().into_owned(),
                reboot_reasons: rm.reboot_reasons,
                holders: rm.holders,
            };
            diag_store.write_diag(&diag);
            Err(err)
        }
    }
}

// ---------- Prepare & Resume Transactions ----------

fn merge_rm_for_targets<'a, Q, P>(
    targets: impl Iterator<Item = &'a PathBuf>,
    query_rm: &mut Q,
    probe_lock: &mut P,
    fallback_holders: &[DiagHolder],
) -> Result<(Option<&'a Path>, RmQueryResult), ManageError>
where
    Q: FnMut(&Path) -> Result<RmQueryResult, ManageError>,
    P: FnMut(&Path) -> Result<bool, ManageError>,
{
    let mut merged = RmQueryResult::default();
    let mut seen_pids = HashSet::new();
    let mut locked_target = None;

    for target in targets {
        let mut res = query_rm(target).unwrap_or_else(|error| {
            tracing::warn!(%error, "Restart Manager unavailable; using file lock probe");
            RmQueryResult::default()
        });
        if res.holders.is_empty() && probe_lock(target)? {
            res.holders.push(DiagHolder {
                pid: 0,
                name: "unknown".to_owned(),
                session_id: 0,
                app_type: "Unknown".to_owned(),
            });
        }
        merged.reboot_reasons |= res.reboot_reasons;
        if !res.holders.is_empty() && locked_target.is_none() {
            locked_target = Some(target.as_path());
        }
        for holder in res.holders {
            if seen_pids.insert(holder.pid) {
                merged.holders.push(holder);
            }
        }
    }

    for holder in fallback_holders {
        if seen_pids.insert(holder.pid) {
            merged.holders.push(holder.clone());
        }
    }

    Ok((locked_target, merged))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeOutcome {
    /// Service is confirmed `SERVICE_RUNNING`.
    ConfirmedRunning,
    /// Service is absent (`1060`), pending deletion (`1072`), or its binary is missing/redirected.
    TerminalSkip,
    /// Service stayed `STOP_PENDING` beyond the wait budget or `start_service` failed transiently;
    /// callers must keep `InstallTx` so recovery is not lost.
    StillPendingOrFailed,
}

// The volatile InstallTx flag may be stale after a crash or failed registry
// write. Never compensate while an application generation remains unresolved.
pub(super) fn can_resume_image(paths: &ServicePaths) -> bool {
    matches!(super::application::has_pending(paths), Ok(false))
        && open_regular_non_reparse(&paths.exe).is_ok()
}

/// Attempts to safely resume a service whose binary and settings are verified intact.
/// - If `stop_timed_out == false`: an observed `Running` state is immediately confirmed;
///   `StopPending` waits up to `stop_pending_wait` for `Stopped` before calling `start_service`.
/// - If `stop_timed_out == true` (e.g. a detached `ControlService(STOP)` timed out
///   and may still deliver a delayed `RUNNING -> STOP_PENDING -> STOPPED` transition):
///   an initial `Running` observation NEVER clears `InstallTx`; we poll across
///   `stop_pending_wait` so if the delayed `STOP` arrives (`StopPending -> Stopped` or
///   `Stopped`), we restart and confirm `RUNNING`, and if the stop outcome remains
///   unconfirmed (`Running` or `StopPending` at deadline), we preserve `InstallTx`.
pub fn attempt_safe_service_resume<S: ServiceBackend>(
    scm_backend: &mut S,
    paths: &ServicePaths,
    stop_timed_out: bool,
    stop_pending_wait: Duration,
    poll_interval: Duration,
) -> ResumeOutcome {
    if !paths.exe.is_file() || stage::reject_reparse_point_path(&paths.exe).is_err() {
        tracing::warn!("skipping service resume because service binary is missing or redirected");
        return ResumeOutcome::TerminalSkip;
    }
    if !can_resume_image(paths) {
        tracing::warn!("deferring service resume until file recovery is complete");
        return ResumeOutcome::StillPendingOrFailed;
    }

    let expected_image = paths.service_image_path();
    let record = match scm_backend.query_service_record_immediate(&expected_image) {
        Ok(Some(rec)) => rec,
        Ok(None) => return ResumeOutcome::TerminalSkip,
        Err(err) if err.is_pending_deletion() => return ResumeOutcome::TerminalSkip,
        Err(err) => {
            tracing::warn!(error = %err, "deferring service resume due to SCM query failure");
            return ResumeOutcome::StillPendingOrFailed;
        }
    };

    if let Err(err) = scm_backend.probe_pending_deletion() {
        if err.is_pending_deletion() {
            return ResumeOutcome::TerminalSkip;
        }
        tracing::warn!(error = %err, "deferring service resume due to SCM probe failure");
        return ResumeOutcome::StillPendingOrFailed;
    }

    if record.was_running && !stop_timed_out {
        return ResumeOutcome::ConfirmedRunning;
    }

    let deadline = Instant::now() + stop_pending_wait;
    let mut saw_stop_pending = false;
    loop {
        match scm_backend.query_service_run_state() {
            Ok(Some(ServiceRunState::Running)) => {
                if !stop_timed_out {
                    return ResumeOutcome::ConfirmedRunning;
                }
                if saw_stop_pending {
                    // Transitioned StopPending -> Running (stop aborted/recovered externally).
                    return ResumeOutcome::ConfirmedRunning;
                }
                // Delayed ControlService(STOP) may still arrive shortly; keep watching until
                // deadline and never clear InstallTx based on an unconfirmed initial Running.
                if Instant::now() >= deadline {
                    tracing::warn!(
                        "stop control outcome still unconfirmed after timeout; preserving InstallTx"
                    );
                    return ResumeOutcome::StillPendingOrFailed;
                }
                if !poll_interval.is_zero() {
                    thread::sleep(poll_interval);
                }
            }
            Ok(None) => return ResumeOutcome::TerminalSkip,
            Err(err) if err.is_pending_deletion() => return ResumeOutcome::TerminalSkip,
            Ok(Some(ServiceRunState::StopPending)) => {
                saw_stop_pending = true;
                if Instant::now() >= deadline {
                    tracing::warn!("service remained stop-pending; preserving InstallTx");
                    return ResumeOutcome::StillPendingOrFailed;
                }
                if !poll_interval.is_zero() {
                    thread::sleep(poll_interval);
                }
            }
            Ok(Some(ServiceRunState::Stopped | ServiceRunState::Other)) => break,
            Err(err) => {
                tracing::warn!(error = %err, "service state poll failed during resume");
                return ResumeOutcome::StillPendingOrFailed;
            }
        }
    }

    match scm_backend.start_service() {
        Ok(()) => ResumeOutcome::ConfirmedRunning,
        Err(err) if err.is_pending_deletion() => ResumeOutcome::TerminalSkip,
        Err(err) => {
            tracing::warn!(error = %err, "service resume start failed; preserving InstallTx");
            ResumeOutcome::StillPendingOrFailed
        }
    }
}

/// Core testable `prepare-install` / `prepare-remove` transaction with:
/// - Immediate 1072 detection without 10s retry or stopping the service
/// - Volatile `InstallTx` persistence before stopping (including `AutoResumeAllowed` and `TxId`)
/// - One `SCM_STOP_TIMEOUT` budget across service stop and child exit
/// - Automatic service restart compensation if any post-stop step fails (waiting briefly
///   through `STOP_PENDING` and preserving `InstallTx` unless `RUNNING`/terminal confirmed)
/// - RM API failure fallback via non-destructive `DELETE` lock probe
/// - Up to 3s (12 x 250ms) transient AV scan settle re-check
/// - HKLM `LastInstallDiag` recording with other-session priority sorting
#[allow(clippy::too_many_arguments)]
pub fn prepare_transaction_with<S, T, D, W, G, Q, P>(
    action_label: &str,
    scm_backend: &mut S,
    tx_store: &mut T,
    diag_store: &mut D,
    paths: &ServicePaths,
    my_session: Option<u32>,
    tx_id: Option<&str>,
    wait_svc_children: W,
    close_gui: G,
    query_rm: Q,
    probe_lock: P,
    settle_retry: bool,
) -> Result<(), ManageError>
where
    S: ServiceBackend,
    T: InstallTxStore,
    D: DiagStore,
    W: FnMut(&Path, Duration) -> Result<(), ManageError>,
    G: FnMut(&Path) -> Vec<DiagHolder>,
    Q: FnMut(&Path) -> Result<RmQueryResult, ManageError>,
    P: FnMut(&Path) -> Result<bool, ManageError>,
{
    prepare_transaction_with_resume_wait(
        action_label,
        scm_backend,
        tx_store,
        diag_store,
        paths,
        my_session,
        tx_id,
        wait_svc_children,
        close_gui,
        query_rm,
        probe_lock,
        settle_retry,
        RESUME_STOP_PENDING_WAIT,
        RESUME_POLL_INTERVAL,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_transaction_with_resume_wait<S, T, D, W, G, Q, P>(
    action_label: &str,
    scm_backend: &mut S,
    tx_store: &mut T,
    diag_store: &mut D,
    paths: &ServicePaths,
    my_session: Option<u32>,
    tx_id: Option<&str>,
    mut wait_svc_children: W,
    mut close_gui: G,
    mut query_rm: Q,
    mut probe_lock: P,
    settle_retry: bool,
    stop_pending_wait: Duration,
    poll_interval: Duration,
) -> Result<(), ManageError>
where
    S: ServiceBackend,
    T: InstallTxStore,
    D: DiagStore,
    W: FnMut(&Path, Duration) -> Result<(), ManageError>,
    G: FnMut(&Path) -> Vec<DiagHolder>,
    Q: FnMut(&Path) -> Result<RmQueryResult, ManageError>,
    P: FnMut(&Path) -> Result<bool, ManageError>,
{
    stage::check_service_paths_not_reparse(paths)?;
    stage::reject_reparse_point_path(&paths.legacy_app)?;

    // 1. Pre-check SCM state and 1072 pending deletion immediately BEFORE stopping anything.
    let expected_image = paths.service_image_path();
    let prior = match scm_backend.query_service_record_immediate(&expected_image) {
        Ok(record) => record,
        Err(err) => {
            if err.is_pending_deletion() {
                diag_store.write_diag(&InstallDiag {
                    code: EXIT_REBOOT_REQUIRED,
                    written_unix: crate::now_unix(),
                    action: action_label.to_owned(),
                    target: paths.exe.to_string_lossy().into_owned(),
                    reboot_reasons: 0,
                    holders: Vec::new(),
                });
            }
            return Err(err);
        }
    };

    if prior.is_some() {
        if let Err(err) = scm_backend.probe_pending_deletion() {
            if err.is_pending_deletion() {
                diag_store.write_diag(&InstallDiag {
                    code: EXIT_REBOOT_REQUIRED,
                    written_unix: crate::now_unix(),
                    action: action_label.to_owned(),
                    target: paths.exe.to_string_lossy().into_owned(),
                    reboot_reasons: 0,
                    holders: Vec::new(),
                });
            }
            return Err(err);
        }
    }

    // A directory in the backup slot is not a lock. Reject it before
    // stopping a healthy service or asking Restart Manager about a directory.
    if paths.backup.is_dir() {
        write_file_diag(
            diag_store,
            action_label,
            &paths.backup,
            EXIT_SERVICE_BACKUP_STATE,
        );
        return Err(ManageError::service_backup_state(
            "Service recovery backup path is occupied by a directory",
        ));
    }

    let prior_tx = tx_store.read_record()?;
    let prior_tx_running = prior_tx
        .as_ref()
        .is_some_and(|r| r.was_running && r.image_path.eq_ignore_ascii_case(&expected_image));
    let was_running = prior
        .as_ref()
        .is_some_and(|p| p.was_running || prior_tx_running);
    if prior.is_some() {
        tx_store.record_before_stop(was_running, &expected_image, tx_id)?;
    }

    // 2..4. Stop service, close own GUI, and run read-only lock scan.
    let mut stop_sent = false;
    let prep_result = (|| -> Result<(), ManageError> {
        // A lock or timeout can end prepare before recovery runs. Fence off
        // automatic restarts before stopping anything, even after a reboot.
        let pending = super::application::has_pending(paths).inspect_err(|error| {
            write_file_diag(
                diag_store,
                action_label,
                &paths.base.join(super::application::PENDING),
                error.exit_code(),
            );
        })?;
        if pending {
            tx_store.set_auto_resume_allowed(false, &expected_image, tx_id)?;
        }
        if prior.is_some() {
            // Pre-write indeterminate stop state BEFORE sending ControlService(STOP);
            // if persisting fails, abort immediately without sending STOP.
            tx_store.set_stop_timed_out(true)?;
            stop_sent = true;
            let stop_started = Instant::now();
            if let Err(err) = scm_backend.stop_service() {
                let code = err.exit_code();
                if code == EXIT_SERVICE_STOP_TIMEOUT || code == EXIT_REBOOT_REQUIRED {
                    diag_store.write_diag(&InstallDiag {
                        code,
                        written_unix: crate::now_unix(),
                        action: action_label.to_owned(),
                        target: paths.exe.to_string_lossy().into_owned(),
                        reboot_reasons: 0,
                        holders: Vec::new(),
                    });
                }
                return Err(err);
            }
            let remaining_budget = SCM_STOP_TIMEOUT.saturating_sub(stop_started.elapsed());
            if let Err(err) = wait_svc_children(&paths.exe, remaining_budget) {
                diag_store.write_diag(&InstallDiag {
                    code: err.exit_code(),
                    written_unix: crate::now_unix(),
                    action: action_label.to_owned(),
                    target: paths.exe.to_string_lossy().into_owned(),
                    reboot_reasons: 0,
                    holders: Vec::new(),
                });
                return Err(err);
            }
            // Stop and child-process drain both confirmed; clear indeterminate marker.
            // If clearing fails, leaving `StopTimedOut = 1` remains fail-closed.
            let _ = tx_store.set_stop_timed_out(false);
        } else {
            let _ = wait_svc_children(&paths.exe, ORPHAN_SVC_WAIT);
        }

        // 3. Close verified same-session `$INSTDIR\tailnet-desk.exe` only.
        let fallback_gui_holders = close_gui(&paths.legacy_app);

        // 4. Check the entire bundle before changing any service image.
        let app_files = super::application::FILES.map(|name| paths.base.join(name));
        let targets = app_files.iter().rev().chain([&paths.exe]);
        for target in targets.clone() {
            stage::reject_reparse_point_path(target)?;
            if target.is_dir() {
                write_file_diag(diag_store, action_label, target, EXIT_SERVICE_BACKUP_STATE);
                return Err(ManageError::service_backup_state(
                    "Installed file path is occupied by a directory",
                ));
            }
        }
        let mut scan = || {
            merge_rm_for_targets(
                targets.clone(),
                &mut query_rm,
                &mut probe_lock,
                &fallback_gui_holders,
            )
        };
        let (mut locked_target, mut rm_res) = scan()?;

        if settle_retry && !rm_res.holders.is_empty() && fallback_gui_holders.is_empty() {
            for _ in 0..RM_SETTLE_MAX_RETRIES {
                thread::sleep(RM_SETTLE_RETRY_DELAY);
                (locked_target, rm_res) = scan()?;
                if rm_res.holders.is_empty() {
                    break;
                }
            }
        }

        if let Some(code) = classify_lock_holders(my_session, &rm_res.holders) {
            if code == EXIT_OTHER_SESSION_LOCK {
                rm_res
                    .holders
                    .sort_by_key(|h| !is_other_user_session(my_session, h.session_id));
            }
            diag_store.write_diag(&InstallDiag {
                code,
                written_unix: crate::now_unix(),
                action: action_label.to_owned(),
                target: locked_target
                    .unwrap_or(&paths.legacy_app)
                    .to_string_lossy()
                    .into_owned(),
                reboot_reasons: rm_res.reboot_reasons,
                holders: rm_res.holders,
            });
            if code == EXIT_OTHER_SESSION_LOCK {
                return Err(ManageError::other_session_lock(
                    "Target file is locked by another Windows user session",
                ));
            }
            return Err(ManageError::third_party_lock(
                "Target file is locked by a third-party process",
            ));
        }

        // A previous process may have died between publishing two files.
        // Neither installation nor removal may discard its recovery copies.
        if let Err(error) = super::application::recover(paths) {
            write_file_diag(
                diag_store,
                action_label,
                &paths.base.join(super::application::PENDING),
                EXIT_SERVICE_BACKUP_STATE,
            );
            return Err(ManageError::service_backup_state(error.to_string()));
        }
        diag_store.clear_diag();
        Ok(())
    })();

    // P0-1 compensation: never leave a previously running remote service STOPPED when prepare aborts,
    // UNLESS a prior crashed mutation left `AutoResumeAllowed == false` (unresolved recovery state).
    // `StopTimedOut = 1` was pre-written before sending STOP and cleared only after stop confirmed,
    // so an unconfirmed initial `RUNNING` poll never erases `InstallTx` before a delayed STOP lands.
    if let Err(ref err) = prep_result {
        let code = err.exit_code();
        if code == EXIT_REBOOT_REQUIRED {
            tx_store.clear();
        } else if code == EXIT_SERVICE_BACKUP_STATE {
            let _ = tx_store.set_auto_resume_allowed(false, &expected_image, tx_id);
        } else if was_running && prior.is_some() {
            if !tx_store.is_auto_resume_allowed(&expected_image) {
                tracing::warn!(
                    "skipping prepare compensation restart because InstallTx forbids or cannot verify auto-resume"
                );
            } else {
                let stop_timed_out = code == EXIT_SERVICE_STOP_TIMEOUT
                    || match tx_store.read_record() {
                        Ok(Some(r)) => r.stop_timed_out,
                        Ok(None) => false,
                        Err(_) => true,
                    };
                if !stop_sent && !stop_timed_out && prior.as_ref().is_some_and(|p| p.was_running) {
                    if prior_tx.is_none() {
                        tx_store.clear();
                    }
                } else {
                    match attempt_safe_service_resume(
                        scm_backend,
                        paths,
                        stop_timed_out,
                        stop_pending_wait,
                        poll_interval,
                    ) {
                        ResumeOutcome::ConfirmedRunning | ResumeOutcome::TerminalSkip => {
                            tx_store.clear();
                        }
                        ResumeOutcome::StillPendingOrFailed => {}
                    }
                }
            }
        }
    }

    prep_result
}

/// Compensation action (`--manage-service resume-service [--tx-id <id>]`) called
/// from NSIS `.onInstFailed` / `un.onUninstFailed` so any failure after `prepare`
/// restarts a previously running service ONLY when:
/// - `InstallTx.tx_id` matches `--tx-id` (if provided; prevents cross-attempt interference),
/// - `InstallTx.auto_resume_allowed` is true (blocks restarting unrecovered/withheld states),
/// - the service binary and SCM record are intact and not pending deletion.
pub fn resume_service_with<S, T>(
    scm_backend: &mut S,
    tx_store: &mut T,
    paths: &ServicePaths,
    tx_id: Option<&str>,
) -> Result<(), ManageError>
where
    S: ServiceBackend,
    T: InstallTxStore,
{
    resume_service_with_wait(
        scm_backend,
        tx_store,
        paths,
        tx_id,
        RESUME_STOP_PENDING_WAIT,
        RESUME_POLL_INTERVAL,
    )
}

pub(crate) fn resume_service_with_wait<S, T>(
    scm_backend: &mut S,
    tx_store: &mut T,
    paths: &ServicePaths,
    tx_id: Option<&str>,
    stop_pending_wait: Duration,
    poll_interval: Duration,
) -> Result<(), ManageError>
where
    S: ServiceBackend,
    T: InstallTxStore,
{
    let stored = match tx_store.read_record() {
        Ok(Some(rec)) => rec,
        Ok(None) => return Ok(()),
        Err(err) => {
            tracing::warn!(
                error = %err,
                "skipping resume-service because InstallTx could not be read; preserving record"
            );
            return Ok(());
        }
    };

    // Attempt isolation: when `--tx-id` is supplied, never interfere with another attempt's InstallTx.
    if let Some(caller_id) = tx_id {
        if stored.tx_id.as_deref() != Some(caller_id) {
            tracing::warn!("skipping resume-service because InstallTx belongs to another attempt");
            return Ok(());
        }
    }

    // Never auto-resume if a prior crash/withhold forbade auto-resume; keep the prohibition
    // intact in InstallTx so subsequent retries also refuse blind restarts until a clean
    // `install` commits `SERVICE_RUNNING`.
    if !stored.auto_resume_allowed {
        tracing::warn!("skipping resume-service because auto-resume was withheld after failure");
        return Ok(());
    }

    let expected_image = paths.service_image_path();
    if !stored.was_running || !stored.image_path.eq_ignore_ascii_case(&expected_image) {
        tx_store.clear();
        return Ok(());
    }

    match attempt_safe_service_resume(
        scm_backend,
        paths,
        stored.stop_timed_out,
        stop_pending_wait,
        poll_interval,
    ) {
        ResumeOutcome::ConfirmedRunning | ResumeOutcome::TerminalSkip => tx_store.clear(),
        ResumeOutcome::StillPendingOrFailed => {}
    }
    Ok(())
}

/// Production entrypoint for `prepare-install` and `prepare-remove`.
pub fn run_prepare<S: ServiceBackend>(
    action_label: &str,
    scm_backend: &mut S,
    paths: &ServicePaths,
    tx_id: Option<&str>,
) -> Result<(), ManageError> {
    let mut tx_store = Win32InstallTxStore;
    let mut diag_store = Win32DiagStore;
    prepare_transaction_with(
        action_label,
        scm_backend,
        &mut tx_store,
        &mut diag_store,
        paths,
        crate::desktop::current_session(),
        tx_id,
        |svc_exe, budget| wait_for_image_processes_exit(svc_exe, Instant::now() + budget),
        close_verified_gui_processes,
        query_rm_holders_readonly,
        probe_file_delete_locked,
        true,
    )
}
