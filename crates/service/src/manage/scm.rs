//! Pure Win32 Service Control Manager (SCM) lifecycle and transactional upgrade rollback.

use super::{
    delete_file_if_exists_with_retry, move_file_with_retry, policy,
    prepare::{InstallTxStore, NoopInstallTxStore},
    stage, ManageError, ServicePaths,
};
use crate::{SERVICE_DISPLAY_NAME, SERVICE_NAME};
use std::{
    fs::{self, OpenOptions},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{HSTRING, PWSTR},
    Win32::{
        Foundation::{
            CloseHandle, LocalFree, ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER,
            ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_CANNOT_ACCEPT_CTRL,
            ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_MARKED_FOR_DELETE,
            ERROR_SERVICE_NOT_ACTIVE, ERROR_SERVICE_REQUEST_TIMEOUT, HANDLE, HLOCAL, WAIT_TIMEOUT,
        },
        Security::{
            Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
            OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        },
        Storage::FileSystem::{
            GetFileInformationByHandle, MoveFileExW, BY_HANDLE_FILE_INFORMATION, DELETE,
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, MOVEFILE_DELAY_UNTIL_REBOOT,
            READ_CONTROL,
        },
        System::{
            Services::{
                ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
                CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceConfig2W,
                QueryServiceConfigW, QueryServiceStatusEx, StartServiceW, QUERY_SERVICE_CONFIGW,
                SC_ACTION, SC_ACTION_RESTART, SC_ACTION_TYPE, SC_HANDLE, SC_MANAGER_CONNECT,
                SC_MANAGER_CREATE_SERVICE, SC_STATUS_PROCESS_INFO, SERVICE_ALL_ACCESS,
                SERVICE_AUTO_START, SERVICE_CHANGE_CONFIG, SERVICE_CONFIG,
                SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
                SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO, SERVICE_CONTROL_STOP,
                SERVICE_DEMAND_START, SERVICE_DISABLED, SERVICE_ERROR_NORMAL,
                SERVICE_FAILURE_ACTIONSW, SERVICE_FAILURE_ACTIONS_FLAG, SERVICE_NO_CHANGE,
                SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS, SERVICE_REQUIRED_PRIVILEGES_INFOW,
                SERVICE_RUNNING, SERVICE_START, SERVICE_START_TYPE, SERVICE_STATUS,
                SERVICE_STATUS_PROCESS, SERVICE_STOP, SERVICE_STOPPED, SERVICE_STOP_PENDING,
                SERVICE_WIN32_OWN_PROCESS,
            },
            Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
        },
    },
};

pub const SERVICE_REQUIRED_PRIVILEGES: &[&str] = &[
    "SeTcbPrivilege",
    "SeAssignPrimaryTokenPrivilege",
    "SeIncreaseQuotaPrivilege",
    "SeChangeNotifyPrivilege",
    "SeImpersonatePrivilege",
];

pub const SERVICE_FAILURE_RESET_SECS: u32 = 86_400;
pub const SERVICE_FAILURE_ACTIONS: &[FailureActionEntry] = &[
    FailureActionEntry {
        action_type: SC_ACTION_RESTART.0 as u32,
        delay_ms: 5_000,
    },
    FailureActionEntry {
        action_type: SC_ACTION_RESTART.0 as u32,
        delay_ms: 10_000,
    },
    FailureActionEntry {
        action_type: SC_ACTION_RESTART.0 as u32,
        delay_ms: 30_000,
    },
    // Windows repeats the last one for ever. An error that stays must not keep the PC busy,
    // and one that goes away must not need somebody at this PC.
    FailureActionEntry {
        action_type: SC_ACTION_RESTART.0 as u32,
        delay_ms: 300_000,
    },
];

#[cfg(test)]
#[test]
fn repeated_failures_keep_restarting_the_service_but_slowly() {
    let restart = SC_ACTION_RESTART.0 as u32;
    assert!(SERVICE_FAILURE_ACTIONS
        .iter()
        .all(|a| a.action_type == restart));
    assert_eq!(SERVICE_FAILURE_ACTIONS.last().unwrap().delay_ms, 300_000);
}

const SCM_POLL_TIMEOUT: Duration = Duration::from_secs(10);
// One deadline for service and child exit. A pending display change can need
// both its driver deadline and a separate interval to remove the new screen.
pub const SCM_STOP_TIMEOUT: Duration = Duration::from_secs(30);
const SCM_POLL_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartType {
    Auto,
    Demand,
    Disabled,
    Other(u32),
}

impl StartType {
    fn from_win32(raw: SERVICE_START_TYPE) -> Self {
        if raw == SERVICE_AUTO_START {
            Self::Auto
        } else if raw == SERVICE_DEMAND_START {
            Self::Demand
        } else if raw == SERVICE_DISABLED {
            Self::Disabled
        } else {
            Self::Other(raw.0)
        }
    }

    fn to_win32(self) -> SERVICE_START_TYPE {
        match self {
            Self::Auto => SERVICE_AUTO_START,
            Self::Demand => SERVICE_DEMAND_START,
            Self::Disabled => SERVICE_DISABLED,
            Self::Other(v) => SERVICE_START_TYPE(v),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceRunState {
    Running,
    Stopped,
    StopPending,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceRecord {
    pub binary_path: String,
    pub start_name: String,
    pub start_type: StartType,
    pub was_running: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FailureActionEntry {
    pub action_type: u32,
    pub delay_ms: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureActionsSnapshot {
    pub reset_period: u32,
    pub reboot_msg: Option<Vec<u16>>,
    pub command: Option<Vec<u16>>,
    pub actions: Vec<FailureActionEntry>,
    /// Whether they also run when the service stops by itself with an error code.
    pub on_error_stop: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceSettingsSnapshot {
    /// Double-NUL-terminated UTF-16 `MULTI_SZ` buffer. An empty list is `[0, 0]`.
    pub required_privileges: Vec<u16>,
    pub failure_actions: FailureActionsSnapshot,
}

pub trait ServiceBackend {
    fn query_service_record(
        &mut self,
        expected_image: &str,
    ) -> Result<Option<ServiceRecord>, ManageError>;
    /// Non-polling variant used by `prepare` / `resume-service` so the very first
    /// `ERROR_SERVICE_MARKED_FOR_DELETE` (1072) returns `3010` immediately without
    /// waiting 10 seconds.
    fn query_service_record_immediate(
        &mut self,
        expected_image: &str,
    ) -> Result<Option<ServiceRecord>, ManageError> {
        self.query_service_record(expected_image)
    }
    fn probe_pending_deletion(&mut self) -> Result<(), ManageError> {
        Ok(())
    }
    fn query_service_run_state(&mut self) -> Result<Option<ServiceRunState>, ManageError> {
        Ok(Some(ServiceRunState::Stopped))
    }
    fn save_service_settings(&mut self) -> Result<ServiceSettingsSnapshot, ManageError>;
    fn restore_service_settings(
        &mut self,
        snapshot: &ServiceSettingsSnapshot,
        restore_privileges: bool,
        restore_actions: bool,
    ) -> Result<(), ManageError>;
    fn create_service(&mut self, image_path: &str) -> Result<(), ManageError>;
    fn set_start_type(&mut self, start_type: StartType) -> Result<(), ManageError>;
    fn set_required_privileges(&mut self, privileges: &[&str]) -> Result<(), ManageError>;
    fn set_failure_actions(
        &mut self,
        reset_period: u32,
        actions: &[FailureActionEntry],
        on_error_stop: bool,
    ) -> Result<(), ManageError>;
    fn stop_service(&mut self) -> Result<(), ManageError>;
    fn start_service(&mut self) -> Result<(), ManageError>;
    fn delete_service(&mut self) -> Result<(), ManageError>;
}

fn set_failure_flag(service: SC_HANDLE, on_error_stop: bool) -> windows::core::Result<()> {
    let info = SERVICE_FAILURE_ACTIONS_FLAG {
        fFailureActionsOnNonCrashFailures: on_error_stop.into(),
    };
    // SAFETY: `info` lives through ChangeServiceConfig2W.
    unsafe {
        ChangeServiceConfig2W(
            service,
            SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
            Some((&raw const info).cast()),
        )
    }
}

struct OwnedScHandle(SC_HANDLE);

impl OwnedScHandle {
    fn raw(&self) -> SC_HANDLE {
        self.0
    }
}

impl Drop for OwnedScHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Handle was returned by OpenSCManagerW, OpenServiceW, or CreateServiceW.
            unsafe {
                let _ = CloseServiceHandle(self.0);
            }
        }
    }
}

fn map_scm_error(context: &str, err: windows::core::Error) -> ManageError {
    if err.code() == ERROR_SERVICE_MARKED_FOR_DELETE.to_hresult() {
        ManageError::pending_deletion(context)
    } else if err.code() == ERROR_SERVICE_REQUEST_TIMEOUT.to_hresult() {
        ManageError::service_stop_timeout(format!("{context}: {err}"))
    } else if err.code() == ERROR_ACCESS_DENIED.to_hresult() {
        ManageError::access_or_policy(format!("{context}: {err}"))
    } else {
        ManageError::failed(format!("{context}: {err}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopControlOutcome {
    Sent,
    AlreadyStopped,
    CannotAcceptNow,
}

/// Sends `SERVICE_CONTROL_STOP` on an isolated helper thread bounded by `deadline`
/// so a wedged SCM RPC (which otherwise blocks up to 30s) returns `42` on time.
fn send_stop_control_bounded(deadline: Instant) -> Result<StopControlOutcome, ManageError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(ManageError::service_stop_timeout(
            "Timed out before sending stop control to service",
        ));
    }

    let (tx, rx) = mpsc::channel();
    let _ = thread::Builder::new()
        .name("scm-stop-ctrl".into())
        .spawn(move || {
            let outcome = (|| -> Result<StopControlOutcome, ManageError> {
                // SAFETY: Dedicated SCM + service handles opened and closed on this thread.
                let scm = unsafe { OpenSCManagerW(None, None, SC_MANAGER_CONNECT) }
                    .map(OwnedScHandle)
                    .map_err(|e| map_scm_error("OpenSCManagerW stop control failed", e))?;
                let svc = match unsafe {
                    OpenServiceW(scm.raw(), &HSTRING::from(SERVICE_NAME), SERVICE_STOP)
                } {
                    Ok(h) => OwnedScHandle(h),
                    Err(err) if err.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => {
                        return Ok(StopControlOutcome::AlreadyStopped);
                    }
                    Err(err) => return Err(map_scm_error("OpenServiceW stop control failed", err)),
                };
                let mut ctrl_status = SERVICE_STATUS::default();
                match unsafe { ControlService(svc.raw(), SERVICE_CONTROL_STOP, &mut ctrl_status) } {
                    Ok(()) => Ok(StopControlOutcome::Sent),
                    Err(err) if err.code() == ERROR_SERVICE_MARKED_FOR_DELETE.to_hresult() => {
                        Err(ManageError::pending_deletion("stop service"))
                    }
                    Err(err) if err.code() == ERROR_SERVICE_REQUEST_TIMEOUT.to_hresult() => {
                        Err(ManageError::service_stop_timeout(
                            "Service did not respond to stop control in time",
                        ))
                    }
                    Err(err) if err.code() == ERROR_SERVICE_NOT_ACTIVE.to_hresult() => {
                        Ok(StopControlOutcome::AlreadyStopped)
                    }
                    Err(err) if err.code() == ERROR_SERVICE_CANNOT_ACCEPT_CTRL.to_hresult() => {
                        Ok(StopControlOutcome::CannotAcceptNow)
                    }
                    Err(err) => Err(map_scm_error("ControlService stop failed", err)),
                }
            })();
            let _ = tx.send(outcome);
        });

    match rx.recv_timeout(remaining) {
        Ok(result) => result,
        Err(_) => Err(ManageError::service_stop_timeout(
            "Timed out waiting for stop control acknowledgment",
        )),
    }
}

fn read_wide_nul_bounded(ptr: PWSTR, buf_start: usize, buf_end: usize) -> Option<Vec<u16>> {
    if ptr.0.is_null() {
        return None;
    }
    let addr = ptr.0 as usize;
    if addr < buf_start || addr >= buf_end || (addr & 1) != 0 {
        return None;
    }
    let max_units = (buf_end - addr) / 2;
    let mut out = Vec::new();
    // SAFETY: Bounded inside the caller's live buffer [buf_start, buf_end).
    unsafe {
        for i in 0..max_units {
            let unit = *ptr.0.add(i);
            out.push(unit);
            if unit == 0 {
                return Some(out);
            }
        }
    }
    out.push(0);
    Some(out)
}

fn read_wide_string_bounded(ptr: PWSTR, buf_start: usize, buf_end: usize) -> String {
    let Some(mut units) = read_wide_nul_bounded(ptr, buf_start, buf_end) else {
        return String::new();
    };
    if units.last() == Some(&0) {
        units.pop();
    }
    String::from_utf16_lossy(&units)
}

fn read_multi_sz_bounded(ptr: PWSTR, buf_start: usize, buf_end: usize) -> Vec<u16> {
    if ptr.0.is_null() {
        return vec![0, 0];
    }
    let addr = ptr.0 as usize;
    if addr < buf_start || addr >= buf_end || (addr & 1) != 0 {
        return vec![0, 0];
    }
    let max_units = (buf_end - addr) / 2;
    if max_units == 0 {
        return vec![0, 0];
    }
    // SAFETY: Bounded within [buf_start, buf_end).
    unsafe {
        if *ptr.0 == 0 {
            return vec![0, 0];
        }
        let mut out = Vec::new();
        let mut i = 0;
        while i < max_units {
            let unit = *ptr.0.add(i);
            out.push(unit);
            if unit == 0 && i + 1 < max_units && *ptr.0.add(i + 1) == 0 {
                out.push(0);
                return out;
            }
            i += 1;
        }
        if out.last() != Some(&0) {
            out.push(0);
        }
        out.push(0);
        out
    }
}

pub(crate) fn encode_multi_sz(entries: &[&str]) -> Vec<u16> {
    if entries.is_empty() {
        return vec![0, 0];
    }
    let mut buf = Vec::new();
    for entry in entries {
        buf.extend(entry.encode_utf16());
        buf.push(0);
    }
    buf.push(0);
    buf
}

fn query_config2_buffer(
    service: SC_HANDLE,
    level: SERVICE_CONFIG,
) -> Result<Vec<usize>, ManageError> {
    let mut needed = 0u32;
    // SAFETY: Probe call with empty buffer returns required byte size.
    let probe = unsafe { QueryServiceConfig2W(service, level, None, &mut needed) };
    if let Err(err) = probe {
        if err.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult() {
            return Err(map_scm_error("QueryServiceConfig2W probe failed", err));
        }
    }
    let alloc_bytes = (needed as usize).max(size_of::<usize>());
    let words = alloc_bytes.div_ceil(size_of::<usize>());
    let mut aligned = vec![0usize; words];
    let byte_slice =
        // SAFETY: aligned owns `words * size_of::<usize>()` writable bytes.
        unsafe { std::slice::from_raw_parts_mut(aligned.as_mut_ptr().cast::<u8>(), words * size_of::<usize>()) };
    // SAFETY: Filled buffer is pointer-aligned and large enough for `needed` bytes.
    unsafe {
        QueryServiceConfig2W(service, level, Some(byte_slice), &mut needed)
            .map_err(|e| map_scm_error("QueryServiceConfig2W failed", e))?;
    }
    Ok(aligned)
}

fn query_status_process(service: SC_HANDLE) -> Result<SERVICE_STATUS_PROCESS, ManageError> {
    let mut status = SERVICE_STATUS_PROCESS::default();
    let mut needed = 0u32;
    // SAFETY: status has exact size for SC_STATUS_PROCESS_INFO.
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(
            (&raw mut status).cast::<u8>(),
            size_of::<SERVICE_STATUS_PROCESS>(),
        )
    };
    unsafe {
        QueryServiceStatusEx(service, SC_STATUS_PROCESS_INFO, Some(bytes), &mut needed)
            .map_err(|e| map_scm_error("QueryServiceStatusEx failed", e))?;
    }
    Ok(status)
}

pub struct Win32ServiceBackend {
    scm: OwnedScHandle,
    service_name: HSTRING,
    service_exe: Option<PathBuf>,
}

impl Win32ServiceBackend {
    pub fn open(allow_create: bool) -> Result<Self, ManageError> {
        Self::open_with_exe(allow_create, None)
    }

    pub fn open_with_exe(
        allow_create: bool,
        service_exe: Option<PathBuf>,
    ) -> Result<Self, ManageError> {
        let access = if allow_create {
            SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE
        } else {
            SC_MANAGER_CONNECT
        };
        // SAFETY: Opens local machine SCM; handle owned by OwnedScHandle.
        let handle = unsafe { OpenSCManagerW(None, None, access) }
            .map_err(|e| map_scm_error("OpenSCManagerW failed", e))?;
        Ok(Self {
            scm: OwnedScHandle(handle),
            service_name: HSTRING::from(SERVICE_NAME),
            service_exe,
        })
    }

    fn open_service(&self, access: u32) -> Result<OwnedScHandle, windows::core::Error> {
        // SAFETY: scm handle is live; returned handle is wrapped immediately in OwnedScHandle.
        unsafe { OpenServiceW(self.scm.raw(), &self.service_name, access) }.map(OwnedScHandle)
    }

    fn query_service_record_inner(
        &self,
        expected_image: &str,
        poll_on_pending_delete: bool,
    ) -> Result<Option<ServiceRecord>, ManageError> {
        let start = Instant::now();
        loop {
            let service = match self.open_service(SERVICE_QUERY_CONFIG | SERVICE_QUERY_STATUS) {
                Ok(handle) => handle,
                Err(err) if err.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => {
                    return Ok(None);
                }
                Err(err) if err.code() == ERROR_SERVICE_MARKED_FOR_DELETE.to_hresult() => {
                    if !poll_on_pending_delete || start.elapsed() >= SCM_POLL_TIMEOUT {
                        return Err(ManageError::pending_deletion("query service"));
                    }
                    thread::sleep(SCM_POLL_INTERVAL);
                    continue;
                }
                Err(err) => return Err(map_scm_error("OpenServiceW query failed", err)),
            };

            let mut needed = 0u32;
            // SAFETY: Probe call determines required QUERY_SERVICE_CONFIGW buffer size.
            let probe = unsafe { QueryServiceConfigW(service.raw(), None, 0, &mut needed) };
            if let Err(err) = probe {
                if err.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult() {
                    if err.code() == ERROR_SERVICE_MARKED_FOR_DELETE.to_hresult() {
                        drop(service);
                        if !poll_on_pending_delete || start.elapsed() >= SCM_POLL_TIMEOUT {
                            return Err(ManageError::pending_deletion("QueryServiceConfigW"));
                        }
                        thread::sleep(SCM_POLL_INTERVAL);
                        continue;
                    }
                    return Err(map_scm_error("QueryServiceConfigW probe failed", err));
                }
            }
            let alloc_bytes = (needed as usize).max(size_of::<QUERY_SERVICE_CONFIGW>());
            let words = alloc_bytes.div_ceil(size_of::<usize>());
            let mut aligned = vec![0usize; words];
            let byte_len = words * size_of::<usize>();
            // SAFETY: aligned buffer is pointer-aligned with `byte_len` writable bytes.
            unsafe {
                QueryServiceConfigW(
                    service.raw(),
                    Some(aligned.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>()),
                    byte_len as u32,
                    &mut needed,
                )
                .map_err(|e| map_scm_error("QueryServiceConfigW failed", e))?;
            }
            let buf_start = aligned.as_ptr() as usize;
            let buf_end = buf_start + byte_len;
            // SAFETY: Buffer starts with QUERY_SERVICE_CONFIGW filled by SCM.
            let cfg = unsafe { &*aligned.as_ptr().cast::<QUERY_SERVICE_CONFIGW>() };
            let binary_path = read_wide_string_bounded(cfg.lpBinaryPathName, buf_start, buf_end);
            let start_name = read_wide_string_bounded(cfg.lpServiceStartName, buf_start, buf_end);
            let start_type = StartType::from_win32(cfg.dwStartType);
            let status = query_status_process(service.raw())?;

            if !binary_path.eq_ignore_ascii_case(expected_image)
                || !start_name.eq_ignore_ascii_case("LocalSystem")
            {
                return Err(ManageError::access_or_policy(
                    "Unexpected service owner or path",
                ));
            }

            return Ok(Some(ServiceRecord {
                binary_path,
                start_name,
                start_type,
                was_running: status.dwCurrentState == SERVICE_RUNNING,
            }));
        }
    }
}

impl ServiceBackend for Win32ServiceBackend {
    fn query_service_record(
        &mut self,
        expected_image: &str,
    ) -> Result<Option<ServiceRecord>, ManageError> {
        self.query_service_record_inner(expected_image, true)
    }

    fn query_service_record_immediate(
        &mut self,
        expected_image: &str,
    ) -> Result<Option<ServiceRecord>, ManageError> {
        self.query_service_record_inner(expected_image, false)
    }

    fn probe_pending_deletion(&mut self) -> Result<(), ManageError> {
        let service = match self.open_service(SERVICE_CHANGE_CONFIG) {
            Ok(handle) => handle,
            Err(err) if err.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => {
                return Ok(());
            }
            Err(err) if err.code() == ERROR_SERVICE_MARKED_FOR_DELETE.to_hresult() => {
                return Err(ManageError::pending_deletion("probe service state"));
            }
            Err(err) => return Err(map_scm_error("OpenServiceW probe failed", err)),
        };

        // SAFETY: Passing SERVICE_NO_CHANGE / None for all fields performs a non-mutating
        // SCM check that immediately returns ERROR_SERVICE_MARKED_FOR_DELETE (1072) if
        // the service is pending deletion.
        unsafe {
            ChangeServiceConfigW(
                service.raw(),
                windows::Win32::System::Services::ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
                SERVICE_START_TYPE(SERVICE_NO_CHANGE),
                windows::Win32::System::Services::SERVICE_ERROR(SERVICE_NO_CHANGE),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
        }
        .map_err(|e| map_scm_error("probe service state failed", e))
    }

    fn query_service_run_state(&mut self) -> Result<Option<ServiceRunState>, ManageError> {
        let service = match self.open_service(SERVICE_QUERY_STATUS) {
            Ok(handle) => handle,
            Err(err) if err.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => {
                return Ok(None);
            }
            Err(err) if err.code() == ERROR_SERVICE_MARKED_FOR_DELETE.to_hresult() => {
                return Err(ManageError::pending_deletion("query service run state"));
            }
            Err(err) => return Err(map_scm_error("OpenServiceW status failed", err)),
        };
        let status = query_status_process(service.raw())?;
        let state = if status.dwCurrentState == SERVICE_RUNNING {
            ServiceRunState::Running
        } else if status.dwCurrentState == SERVICE_STOPPED {
            ServiceRunState::Stopped
        } else if status.dwCurrentState == SERVICE_STOP_PENDING {
            ServiceRunState::StopPending
        } else {
            ServiceRunState::Other
        };
        Ok(Some(state))
    }

    fn save_service_settings(&mut self) -> Result<ServiceSettingsSnapshot, ManageError> {
        let service = self
            .open_service(SERVICE_QUERY_CONFIG)
            .map_err(|e| map_scm_error("OpenServiceW snapshot failed", e))?;

        let priv_buf =
            query_config2_buffer(service.raw(), SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO)?;
        let priv_start = priv_buf.as_ptr() as usize;
        let priv_end = priv_start + priv_buf.len() * size_of::<usize>();
        // SAFETY: Buffer starts with SERVICE_REQUIRED_PRIVILEGES_INFOW.
        let priv_info = unsafe {
            &*priv_buf
                .as_ptr()
                .cast::<SERVICE_REQUIRED_PRIVILEGES_INFOW>()
        };
        let required_privileges =
            read_multi_sz_bounded(priv_info.pmszRequiredPrivileges, priv_start, priv_end);

        let fail_buf = query_config2_buffer(service.raw(), SERVICE_CONFIG_FAILURE_ACTIONS)?;
        let fail_start = fail_buf.as_ptr() as usize;
        let fail_end = fail_start + fail_buf.len() * size_of::<usize>();
        // SAFETY: Buffer starts with SERVICE_FAILURE_ACTIONSW.
        let fail_info = unsafe { &*fail_buf.as_ptr().cast::<SERVICE_FAILURE_ACTIONSW>() };
        let reboot_msg = read_wide_nul_bounded(fail_info.lpRebootMsg, fail_start, fail_end);
        let command = read_wide_nul_bounded(fail_info.lpCommand, fail_start, fail_end);
        let mut actions = Vec::new();
        if fail_info.cActions > 0 && !fail_info.lpsaActions.is_null() {
            let array_start = fail_info.lpsaActions as usize;
            let count = fail_info.cActions as usize;
            let array_bytes = count.saturating_mul(size_of::<SC_ACTION>());
            if array_start >= fail_start && array_start.saturating_add(array_bytes) <= fail_end {
                // SAFETY: Array lies entirely inside `fail_buf`.
                let slice = unsafe { std::slice::from_raw_parts(fail_info.lpsaActions, count) };
                for item in slice {
                    actions.push(FailureActionEntry {
                        action_type: item.Type.0 as u32,
                        delay_ms: item.Delay,
                    });
                }
            }
        }

        let flag_buf = query_config2_buffer(service.raw(), SERVICE_CONFIG_FAILURE_ACTIONS_FLAG)?;
        // SAFETY: Buffer starts with SERVICE_FAILURE_ACTIONS_FLAG.
        let flag = unsafe { &*flag_buf.as_ptr().cast::<SERVICE_FAILURE_ACTIONS_FLAG>() };

        Ok(ServiceSettingsSnapshot {
            required_privileges,
            failure_actions: FailureActionsSnapshot {
                reset_period: fail_info.dwResetPeriod,
                reboot_msg,
                command,
                actions,
                on_error_stop: flag.fFailureActionsOnNonCrashFailures.as_bool(),
            },
        })
    }

    fn restore_service_settings(
        &mut self,
        snapshot: &ServiceSettingsSnapshot,
        restore_privileges: bool,
        restore_actions: bool,
    ) -> Result<(), ManageError> {
        let service = self
            .open_service(SERVICE_CHANGE_CONFIG | SERVICE_START)
            .map_err(|e| map_scm_error("OpenServiceW restore failed", e))?;

        let mut first_err: Option<ManageError> = None;

        if restore_privileges {
            let mut privs = if snapshot.required_privileges.len() < 2 {
                vec![0u16, 0u16]
            } else {
                snapshot.required_privileges.clone()
            };
            let info = SERVICE_REQUIRED_PRIVILEGES_INFOW {
                pmszRequiredPrivileges: PWSTR(privs.as_mut_ptr()),
            };
            // SAFETY: info and privs remain live for the duration of ChangeServiceConfig2W.
            if let Err(err) = unsafe {
                ChangeServiceConfig2W(
                    service.raw(),
                    SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO,
                    Some((&raw const info).cast()),
                )
            } {
                first_err = Some(map_scm_error("restore required privileges failed", err));
            }
        }

        if restore_actions {
            let mut reboot_buf = snapshot.failure_actions.reboot_msg.clone();
            let mut cmd_buf = snapshot.failure_actions.command.clone();
            let mut sc_actions: Vec<SC_ACTION> = snapshot
                .failure_actions
                .actions
                .iter()
                .map(|a| SC_ACTION {
                    Type: SC_ACTION_TYPE(a.action_type as i32),
                    Delay: a.delay_ms,
                })
                .collect();
            // A NULL `lpsaActions` pointer tells SCM "leave unchanged".
            // A non-NULL pointer with `cActions == 0` clears the action list.
            let mut dummy = SC_ACTION::default();
            let actions_ptr = if sc_actions.is_empty() {
                &raw mut dummy
            } else {
                sc_actions.as_mut_ptr()
            };
            let info = SERVICE_FAILURE_ACTIONSW {
                dwResetPeriod: snapshot.failure_actions.reset_period,
                lpRebootMsg: reboot_buf
                    .as_mut()
                    .map_or(PWSTR::null(), |b| PWSTR(b.as_mut_ptr())),
                lpCommand: cmd_buf
                    .as_mut()
                    .map_or(PWSTR::null(), |b| PWSTR(b.as_mut_ptr())),
                cActions: sc_actions.len() as u32,
                lpsaActions: actions_ptr,
            };
            // SAFETY: All referenced buffers remain live throughout ChangeServiceConfig2W.
            let restored = unsafe {
                ChangeServiceConfig2W(
                    service.raw(),
                    SERVICE_CONFIG_FAILURE_ACTIONS,
                    Some((&raw const info).cast()),
                )
            };
            let flag = set_failure_flag(service.raw(), snapshot.failure_actions.on_error_stop);
            if let Err(err) = restored.and(flag) {
                let mapped = map_scm_error("restore failure actions failed", err);
                if first_err.is_none() || mapped.is_pending_deletion() {
                    first_err = Some(mapped);
                }
            }
        }

        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn create_service(&mut self, image_path: &str) -> Result<(), ManageError> {
        let display = HSTRING::from(SERVICE_DISPLAY_NAME);
        let binary = HSTRING::from(image_path);
        // SAFETY: LocalSystem is selected when lpServiceStartName is None.
        // The returned handle is immediately wrapped and closed on scope exit.
        let _service = unsafe {
            CreateServiceW(
                self.scm.raw(),
                &self.service_name,
                &display,
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                &binary,
                None,
                None,
                None,
                None,
                None,
            )
        }
        .map(OwnedScHandle)
        .map_err(|e| map_scm_error("CreateServiceW failed", e))?;
        Ok(())
    }

    fn set_start_type(&mut self, start_type: StartType) -> Result<(), ManageError> {
        let service = self
            .open_service(SERVICE_CHANGE_CONFIG)
            .map_err(|e| map_scm_error("OpenServiceW change config failed", e))?;
        // SAFETY: Only dwStartType is updated; all other fields use SERVICE_NO_CHANGE / None.
        unsafe {
            ChangeServiceConfigW(
                service.raw(),
                windows::Win32::System::Services::ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
                start_type.to_win32(),
                windows::Win32::System::Services::SERVICE_ERROR(SERVICE_NO_CHANGE),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
        }
        .map_err(|e| map_scm_error("ChangeServiceConfigW failed", e))
    }

    fn set_required_privileges(&mut self, privileges: &[&str]) -> Result<(), ManageError> {
        let service = self
            .open_service(SERVICE_CHANGE_CONFIG)
            .map_err(|e| map_scm_error("OpenServiceW privs failed", e))?;
        let mut multi = encode_multi_sz(privileges);
        let info = SERVICE_REQUIRED_PRIVILEGES_INFOW {
            pmszRequiredPrivileges: PWSTR(multi.as_mut_ptr()),
        };
        // SAFETY: `multi` and `info` live through ChangeServiceConfig2W.
        unsafe {
            ChangeServiceConfig2W(
                service.raw(),
                SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO,
                Some((&raw const info).cast()),
            )
        }
        .map_err(|e| map_scm_error("set required privileges failed", e))
    }

    fn set_failure_actions(
        &mut self,
        reset_period: u32,
        actions: &[FailureActionEntry],
        on_error_stop: bool,
    ) -> Result<(), ManageError> {
        let service = self
            .open_service(SERVICE_CHANGE_CONFIG | SERVICE_START)
            .map_err(|e| map_scm_error("OpenServiceW failure actions failed", e))?;
        let mut sc_actions: Vec<SC_ACTION> = actions
            .iter()
            .map(|a| SC_ACTION {
                Type: SC_ACTION_TYPE(a.action_type as i32),
                Delay: a.delay_ms,
            })
            .collect();
        let mut dummy = SC_ACTION::default();
        let actions_ptr = if sc_actions.is_empty() {
            &raw mut dummy
        } else {
            sc_actions.as_mut_ptr()
        };
        let info = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: reset_period,
            lpRebootMsg: PWSTR::null(),
            lpCommand: PWSTR::null(),
            cActions: sc_actions.len() as u32,
            lpsaActions: actions_ptr,
        };
        // SAFETY: `sc_actions` and `info` live through ChangeServiceConfig2W.
        unsafe {
            ChangeServiceConfig2W(
                service.raw(),
                SERVICE_CONFIG_FAILURE_ACTIONS,
                Some((&raw const info).cast()),
            )
        }
        .and_then(|()| set_failure_flag(service.raw(), on_error_stop))
        .map_err(|e| map_scm_error("set failure actions failed", e))
    }

    fn stop_service(&mut self) -> Result<(), ManageError> {
        let deadline = Instant::now() + SCM_STOP_TIMEOUT;
        let service = self
            .open_service(SERVICE_STOP | SERVICE_QUERY_STATUS)
            .map_err(|e| map_scm_error("OpenServiceW stop failed", e))?;

        let mut observed_pid = query_status_process(service.raw())
            .ok()
            .map(|s| s.dwProcessId)
            .unwrap_or(0);

        let initial_outcome = send_stop_control_bounded(deadline)?;
        let mut retried_after_start = initial_outcome != StopControlOutcome::CannotAcceptNow;

        loop {
            let status = query_status_process(service.raw())?;
            if status.dwProcessId != 0 {
                observed_pid = status.dwProcessId;
            }
            if status.dwCurrentState == SERVICE_STOPPED {
                break;
            }
            // If STOP was initially rejected during SERVICE_START_PENDING, re-issue once
            // when the service reaches SERVICE_RUNNING within the same deadline.
            if status.dwCurrentState == SERVICE_RUNNING && !retried_after_start {
                retried_after_start = true;
                let _ = send_stop_control_bounded(deadline)?;
            }
            if Instant::now() >= deadline {
                return Err(ManageError::service_stop_timeout(
                    "Timed out waiting for Stopped",
                ));
            }
            thread::sleep(SCM_POLL_INTERVAL);
        }

        // Wait for the stopped service process to terminate so image file locks release.
        if observed_pid != 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            // SAFETY: SYNCHRONIZE wait on the exited service PID; handle always closed.
            let timed_out = unsafe {
                if let Ok(proc_handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, observed_pid) {
                    let wait = WaitForSingleObject(proc_handle, remaining.as_millis() as u32);
                    let _ = CloseHandle(proc_handle);
                    wait == WAIT_TIMEOUT
                } else {
                    false
                }
            };
            if timed_out {
                return Err(ManageError::service_stop_timeout(
                    "Timed out waiting for service process exit",
                ));
            }
        }

        // Also wait for any remaining child processes (`--helper`, `--host-worker`)
        // executing from the installed service image path within the same deadline.
        if let Some(service_exe) = &self.service_exe {
            super::prepare::wait_for_image_processes_exit(service_exe, deadline)?;
        }

        Ok(())
    }

    fn start_service(&mut self) -> Result<(), ManageError> {
        let service = self
            .open_service(SERVICE_START | SERVICE_QUERY_STATUS)
            .map_err(|e| map_scm_error("OpenServiceW start failed", e))?;

        // SAFETY: Starts the service with no extra arguments.
        if let Err(err) = unsafe { StartServiceW(service.raw(), None) } {
            if err.code() == ERROR_SERVICE_MARKED_FOR_DELETE.to_hresult() {
                return Err(ManageError::pending_deletion("start service"));
            }
            if err.code() != ERROR_SERVICE_ALREADY_RUNNING.to_hresult() {
                return Err(map_scm_error("StartServiceW failed", err));
            }
        }

        let start = Instant::now();
        loop {
            let status = query_status_process(service.raw())?;
            if status.dwCurrentState == SERVICE_RUNNING {
                return Ok(());
            }
            if start.elapsed() >= SCM_POLL_TIMEOUT {
                return Err(ManageError::failed("Timed out waiting for Running"));
            }
            thread::sleep(SCM_POLL_INTERVAL);
        }
    }

    fn delete_service(&mut self) -> Result<(), ManageError> {
        match self.open_service(DELETE.0) {
            Ok(service) => {
                // SAFETY: Marks the service for deletion and closes the handle immediately.
                let del_res = unsafe { DeleteService(service.raw()) };
                drop(service);
                if let Err(err) = del_res {
                    if err.code() != ERROR_SERVICE_DOES_NOT_EXIST.to_hresult()
                        && err.code() != ERROR_SERVICE_MARKED_FOR_DELETE.to_hresult()
                    {
                        return Err(map_scm_error("DeleteService failed", err));
                    }
                }
            }
            Err(err) if err.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => return Ok(()),
            Err(err) if err.code() == ERROR_SERVICE_MARKED_FOR_DELETE.to_hresult() => {}
            Err(err) => return Err(map_scm_error("OpenServiceW delete failed", err)),
        }

        let start = Instant::now();
        loop {
            match self.open_service(SERVICE_QUERY_STATUS) {
                Ok(handle) => {
                    // Close immediately so we never prolong pending deletion.
                    drop(handle);
                }
                Err(err) if err.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => {
                    return Ok(());
                }
                Err(err) if err.code() == ERROR_SERVICE_MARKED_FOR_DELETE.to_hresult() => {}
                Err(err) => return Err(map_scm_error("verify service deletion failed", err)),
            }
            if start.elapsed() >= SCM_POLL_TIMEOUT {
                return Err(ManageError::pending_deletion("service still present"));
            }
            thread::sleep(SCM_POLL_INTERVAL);
        }
    }
}

pub(crate) fn schedule_delete_on_reboot(path: &Path) -> bool {
    if stage::reject_reparse_point_path(path).is_err() {
        return false;
    }
    let wide = HSTRING::from(path.as_os_str());
    // SAFETY: Marks a verified non-reparse file for deletion on next reboot.
    unsafe { MoveFileExW(&wide, None, MOVEFILE_DELAY_UNTIL_REBOOT).is_ok() }
}

/// Checks that a restored `.previous` image is a regular, non-reparse, single-link,
/// non-empty file owned by a trusted principal (`LocalSystem`, `Administrators`, or
/// `TrustedInstaller`) before automatically starting it after a self-recovery rollback.
fn is_trusted_service_image(path: &Path) -> bool {
    let Ok(file) = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0 | READ_CONTROL.0)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_DELETE.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
    else {
        return false;
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` handle stays live for the metadata and owner queries.
    if unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.is_err() {
        return false;
    }
    let size = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
    if size == 0
        || info.nNumberOfLinks != 1
        || info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_DIRECTORY.0)
            != 0
    {
        return false;
    }
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let mut owner = PSID::default();
    unsafe {
        if GetSecurityInfo(
            HANDLE(file.as_raw_handle()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut sd),
        )
        .is_err()
        {
            return false;
        }
        let trusted = stage::is_trusted_stage_sid(owner);
        let _ = LocalFree(HLOCAL(sd.0));
        trusted
    }
}

fn clear_stale_backup(backup: &Path) -> Result<(), ManageError> {
    stage::reject_reparse_point_path(backup)?;
    if !backup.is_file() {
        return Err(ManageError::service_backup_state(
            "Previous service recovery backup path is not a regular file",
        ));
    }
    if delete_file_if_exists_with_retry(backup).is_ok() {
        return Ok(());
    }
    // Try parking a locked stale backup beside it and scheduling reboot cleanup so the
    // canonical `.previous` slot is free for the current upgrade's rollback image.
    let stale = backup.with_extension("previous.stale");
    stage::reject_reparse_point_path(&stale)?;
    let _ = delete_file_if_exists_with_retry(&stale);
    if move_file_with_retry(backup, &stale).is_ok() {
        let delayed = schedule_delete_on_reboot(&stale);
        tracing::warn!(
            delayed_cleanup = delayed,
            "moved locked recovery backup aside for deferred cleanup"
        );
        return Ok(());
    }
    Err(ManageError::service_backup_state(
        "Previous service recovery backup is locked and cannot be replaced",
    ))
}

/// Transactional install / in-place upgrade mirroring `service.ps1:Install-DeskService`.
pub fn install_service<S, P, C>(
    backend: &mut S,
    policy_store: &mut P,
    paths: &ServicePaths,
    previous: Option<&ServiceRecord>,
    opt_in: bool,
    copy_payload: C,
) -> Result<(), ManageError>
where
    S: ServiceBackend,
    P: policy::PolicyStore,
    C: FnMut(&Path) -> Result<(), ManageError>,
{
    let mut noop_tx = NoopInstallTxStore;
    install_service_with_prepare_state(
        backend,
        policy_store,
        &mut noop_tx,
        paths,
        previous,
        opt_in,
        false,
        None,
        None,
        copy_payload,
    )
}

/// Same as [`install_service`], coordinating volatile `InstallTx` `AutoResumeAllowed`
/// transitions so `.onInstFailed` (`resume-service`) and subsequent retries can NEVER
/// restart an unrecovered, untrusted, or settings-withheld service after image mutation begins.
#[allow(clippy::too_many_arguments)]
pub(super) fn install_service_with_prepare_state<S, P, T, C>(
    backend: &mut S,
    policy_store: &mut P,
    tx_store: &mut T,
    paths: &ServicePaths,
    previous: Option<&ServiceRecord>,
    opt_in: bool,
    stopped_by_prepare: bool,
    tx_id: Option<&str>,
    mut application: Option<super::application::Update>,
    mut copy_payload: C,
) -> Result<(), ManageError>
where
    S: ServiceBackend,
    P: policy::PolicyStore,
    T: InstallTxStore,
    C: FnMut(&Path) -> Result<(), ManageError>,
{
    let expected_image = paths.service_image_path();
    let prior_tx = tx_store.read_record()?;
    let prior_auto_resume_forbidden = prior_tx.as_ref().is_some_and(|r| {
        !r.auto_resume_allowed && r.image_path.eq_ignore_ascii_case(&expected_image)
    });
    let prior_stop_timed_out = prior_tx
        .as_ref()
        .is_some_and(|r| r.stop_timed_out && r.image_path.eq_ignore_ascii_case(&expected_image));

    stage::check_service_paths_not_reparse(paths)?;
    if paths.exe.exists() && !paths.exe.is_file() {
        let _ = tx_store.set_auto_resume_allowed(false, &expected_image, tx_id);
        return Err(ManageError::service_backup_state(
            "Service binary path is occupied by a non-file",
        ));
    }
    let had_file = paths.exe.is_file();

    // Nothing has been moved or copied yet, so the original service is still intact:
    // bring it back if prepare stopped it. Auto-resume is only forbidden further down,
    // right before the image is touched.
    let restart_untouched_if_prepared = |backend: &mut S, tx_store: &mut T, err: &ManageError| {
        if err.is_pending_deletion() {
            tx_store.clear();
            return;
        }
        if stopped_by_prepare
            && !prior_auto_resume_forbidden
            && tx_store.is_auto_resume_allowed(&expected_image)
            && previous.is_some_and(|p| p.was_running)
            && had_file
            && super::prepare::can_resume_image(paths)
        {
            match backend.start_service() {
                Ok(()) => tx_store.clear(),
                Err(restart_err) => {
                    tracing::warn!(
                        error = %restart_err,
                        "service restart after pre-transaction install error failed"
                    );
                }
            }
        }
    };

    let had_existing_backup = if paths.backup.exists() {
        stage::reject_reparse_point_path(&paths.backup)?;
        if !paths.backup.is_file() {
            let err = ManageError::service_backup_state(
                "Previous service recovery backup path is not a regular file",
            );
            restart_untouched_if_prepared(backend, tx_store, &err);
            return Err(err);
        }
        true
    } else {
        false
    };

    if previous.is_some() && !had_file {
        tracing::warn!(
            preserved_backup = had_existing_backup,
            "existing service binary missing; recovering with verified payload"
        );
    }

    // Only clear a stale `.previous` before copying when `had_file == true` (so the
    // canonical `.previous` slot is free for the live `exe`). When `!had_file`, keep
    // any surviving `.previous` intact until the new service commits so a copy/start
    // failure can still restore it.
    if had_file && had_existing_backup {
        if let Err(err) = clear_stale_backup(&paths.backup) {
            restart_untouched_if_prepared(backend, tx_store, &err);
            return Err(err);
        }
    }

    if let Err(err) = fs::create_dir_all(&paths.service_dir)
        .map_err(|e| ManageError::failed(format!("cannot create Service directory: {e}")))
        .and_then(|()| stage::ensure_existing_dir_not_reparse(&paths.base))
        .and_then(|()| stage::ensure_existing_dir_not_reparse(&paths.service_dir))
    {
        restart_untouched_if_prepared(backend, tx_store, &err);
        return Err(err);
    }

    // A failed snapshot must leave the running service and its image untouched.
    let settings = if previous.is_some() {
        match backend.save_service_settings() {
            Ok(snap) => Some(snap),
            Err(err) => {
                restart_untouched_if_prepared(backend, tx_store, &err);
                return Err(err);
            }
        }
    } else {
        None
    };

    let mut created = false;
    let mut replaced = false;
    let mut stop_called = false;
    let mut privileges_changed = false;
    let mut actions_changed = false;

    let tx_res = (|| -> Result<(), ManageError> {
        if let Some(prev) = previous {
            if prev.was_running {
                // Pre-write indeterminate stop state BEFORE sending ControlService(STOP);
                // if persisting fails, abort immediately without sending STOP or mutating files.
                tx_store.set_stop_timed_out(true)?;
            }
            stop_called = true;
            backend.stop_service()?;
            if prev.was_running {
                // Confirmed STOPPED; clear indeterminate marker (error remains fail-closed).
                let _ = tx_store.set_stop_timed_out(false);
            }
            // Fail-closed: persist `AutoResumeAllowed = 0` BEFORE moving or copying any
            // binary or modifying SCM settings. If persisting fails, abort without mutations.
            tx_store.set_auto_resume_allowed(false, &expected_image, tx_id)?;
        }
        if had_file {
            move_file_with_retry(&paths.exe, &paths.backup)?;
        }
        replaced = true;
        copy_payload(&paths.exe)?;
        if previous.is_none() {
            backend.create_service(&expected_image)?;
            created = true;
        } else {
            backend.set_start_type(StartType::Auto)?;
        }
        privileges_changed = true;
        backend.set_required_privileges(SERVICE_REQUIRED_PRIVILEGES)?;
        actions_changed = true;
        backend.set_failure_actions(SERVICE_FAILURE_RESET_SECS, SERVICE_FAILURE_ACTIONS, true)?;
        backend.start_service()?;
        if let Some(app) = &mut application {
            app.publish(paths)?;
            if opt_in {
                return policy::enable_service_policy_then(
                    policy_store,
                    paths.has_settings(),
                    || app.commit(paths),
                );
            }
            app.commit(paths)?;
        } else if opt_in {
            policy::enable_service_policy(policy_store, paths.has_settings())?;
        }
        Ok(())
    })();

    if let Err(failure) = tx_res {
        let mut pending_deletion = failure.is_pending_deletion();
        let mut restored_surviving_backup = false;

        if replaced {
            // Never restore configuration or restart against an unverified image.
            let img_recovery = (|| -> Result<(), ManageError> {
                if previous.is_some() || created {
                    backend.stop_service()?;
                }
                if created {
                    backend.delete_service()?;
                }
                delete_file_if_exists_with_retry(&paths.exe)?;
                if had_file {
                    move_file_with_retry(&paths.backup, &paths.exe)?;
                } else if had_existing_backup && paths.backup.is_file() {
                    move_file_with_retry(&paths.backup, &paths.exe)?;
                    restored_surviving_backup = true;
                }
                Ok(())
            })();
            if let Err(img_err) = img_recovery {
                pending_deletion |= img_err.is_pending_deletion();
                // Image recovery failed: keep `AutoResumeAllowed = 0` persisted in InstallTx
                // so neither `.onInstFailed` nor any subsequent retry auto-restarts unrecovered state.
                if pending_deletion {
                    tx_store.clear();
                } else {
                    let _ = tx_store.set_auto_resume_allowed(false, &expected_image, tx_id);
                }
                let detail = format!("{failure}. Rollback failed during image recovery: {img_err}");
                return Err(if pending_deletion {
                    ManageError::pending_deletion(detail)
                } else {
                    ManageError::service_backup_state(detail)
                });
            }
        }

        let app_failure = application
            .as_ref()
            .and_then(|app| app.rollback(paths).err());
        if let Some(prev) = previous {
            let mut rollback_errors = Vec::new();
            let mut config_restored = true;
            if let Err(err) = backend.set_start_type(prev.start_type) {
                pending_deletion |= err.is_pending_deletion();
                config_restored = false;
                rollback_errors.push(format!("startup type: {err}"));
            }
            let mut can_restart = true;
            if privileges_changed || actions_changed {
                if let Some(snap) = settings.as_ref() {
                    if let Err(err) =
                        backend.restore_service_settings(snap, privileges_changed, actions_changed)
                    {
                        pending_deletion |= err.is_pending_deletion();
                        can_restart = false;
                        config_restored = false;
                        rollback_errors.push(format!(
                            "service settings: {err}. Automatic restart withheld"
                        ));
                    }
                }
            }
            if let Some(error) = app_failure {
                let _ = tx_store.set_auto_resume_allowed(false, &expected_image, tx_id);
                let detail = format!("{failure}. Application rollback incomplete: {error}");
                return Err(if pending_deletion {
                    ManageError::pending_deletion(detail)
                } else {
                    ManageError::service_backup_state(detail)
                });
            }
            let image_trustworthy =
                had_file || (restored_surviving_backup && is_trusted_service_image(&paths.exe));
            let stop_timed_out_before_replace =
                !replaced && failure.exit_code() == super::EXIT_SERVICE_STOP_TIMEOUT;
            let never_stopped_service = !replaced && !stop_called && !stopped_by_prepare;
            if stop_timed_out_before_replace {
                // Stop control timed out before any image/SCM mutation; `StopTimedOut = 1`
                // was already pre-written before sending STOP so `.onInstFailed`
                // (`resume-service`) can wait out the delayed STOP.
            } else if never_stopped_service {
                if pending_deletion
                    || (!prior_auto_resume_forbidden && !prior_stop_timed_out && config_restored)
                {
                    tx_store.clear();
                } else if prior_auto_resume_forbidden {
                    let _ = tx_store.set_auto_resume_allowed(false, &expected_image, tx_id);
                }
            } else if can_restart
                && !prior_auto_resume_forbidden
                && image_trustworthy
                && prev.was_running
                && !pending_deletion
                && super::prepare::can_resume_image(paths)
            {
                if config_restored {
                    let _ = tx_store.set_auto_resume_allowed(true, &expected_image, tx_id);
                }
                match backend.start_service() {
                    Ok(()) => tx_store.clear(),
                    Err(err) => {
                        pending_deletion |= err.is_pending_deletion();
                        if pending_deletion {
                            tx_store.clear();
                        } else if !config_restored {
                            let _ = tx_store.set_auto_resume_allowed(false, &expected_image, tx_id);
                        }
                        rollback_errors.push(format!("restart: {err}"));
                    }
                }
            } else if pending_deletion
                || (!prev.was_running
                    && !prior_auto_resume_forbidden
                    && !prior_stop_timed_out
                    && config_restored)
            {
                tx_store.clear();
            } else {
                // Restart intentionally withheld (prior crash prohibition, settings restore
                // failure, or untrusted/missing image): keep `AutoResumeAllowed = 0` persisted
                // across `.onInstFailed` and subsequent retries until a clean install commits.
                let _ = tx_store.set_auto_resume_allowed(false, &expected_image, tx_id);
            }
            if !rollback_errors.is_empty() {
                let detail = format!(
                    "{failure}. Rollback incomplete. {}",
                    rollback_errors.join(" | ")
                );
                return Err(if pending_deletion {
                    ManageError::pending_deletion(detail)
                } else {
                    ManageError::failed(detail)
                });
            }
        } else {
            tx_store.clear();
            if let Some(error) = app_failure {
                return Err(ManageError::service_backup_state(format!(
                    "{failure}. Application rollback incomplete: {error}"
                )));
            }
        }

        return Err(failure);
    }

    // Commit boundary: the new service binary is already running and configured.
    // Never fail or roll back if deleting the `.previous` backup hits a transient lock;
    // schedule reboot cleanup and return Ok(()).
    if had_file || had_existing_backup {
        if let Err(err) = delete_file_if_exists_with_retry(&paths.backup) {
            let delayed = schedule_delete_on_reboot(&paths.backup);
            tracing::warn!(
                delayed_cleanup = delayed,
                error = %err,
                "post-commit backup cleanup deferred"
            );
        }
    }
    Ok(())
}
