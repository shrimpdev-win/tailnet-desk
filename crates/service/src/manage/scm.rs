//! Pure Win32 Service Control Manager (SCM) lifecycle and transactional upgrade rollback.

use super::{
    delete_file_if_exists_with_retry, move_file_with_retry, policy, stage, ManageError,
    ServicePaths,
};
use crate::{SERVICE_DISPLAY_NAME, SERVICE_NAME};
use std::{
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{HSTRING, PWSTR},
    Win32::{
        Foundation::{
            CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_SERVICE_ALREADY_RUNNING,
            ERROR_SERVICE_CANNOT_ACCEPT_CTRL, ERROR_SERVICE_DOES_NOT_EXIST,
            ERROR_SERVICE_MARKED_FOR_DELETE, ERROR_SERVICE_NOT_ACTIVE,
        },
        Storage::FileSystem::DELETE,
        System::{
            Services::{
                ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
                CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceConfig2W,
                QueryServiceConfigW, QueryServiceStatusEx, StartServiceW, QUERY_SERVICE_CONFIGW,
                SC_ACTION, SC_ACTION_RESTART, SC_ACTION_TYPE, SC_HANDLE, SC_MANAGER_CONNECT,
                SC_MANAGER_CREATE_SERVICE, SC_STATUS_PROCESS_INFO, SERVICE_ALL_ACCESS,
                SERVICE_AUTO_START, SERVICE_CHANGE_CONFIG, SERVICE_CONFIG,
                SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO,
                SERVICE_CONTROL_STOP, SERVICE_DEMAND_START, SERVICE_DISABLED, SERVICE_ERROR_NORMAL,
                SERVICE_FAILURE_ACTIONSW, SERVICE_NO_CHANGE, SERVICE_QUERY_CONFIG,
                SERVICE_QUERY_STATUS, SERVICE_REQUIRED_PRIVILEGES_INFOW, SERVICE_RUNNING,
                SERVICE_START, SERVICE_START_TYPE, SERVICE_STATUS, SERVICE_STATUS_PROCESS,
                SERVICE_STOP, SERVICE_STOPPED, SERVICE_WIN32_OWN_PROCESS,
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
];

const SCM_POLL_TIMEOUT: Duration = Duration::from_secs(10);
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
    ) -> Result<(), ManageError>;
    fn stop_service(&mut self) -> Result<(), ManageError>;
    fn start_service(&mut self) -> Result<(), ManageError>;
    fn delete_service(&mut self) -> Result<(), ManageError>;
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
    } else {
        ManageError::failed(format!("{context}: {err}"))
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
}

impl Win32ServiceBackend {
    pub fn open(allow_create: bool) -> Result<Self, ManageError> {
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
        })
    }

    fn open_service(&self, access: u32) -> Result<OwnedScHandle, windows::core::Error> {
        // SAFETY: scm handle is live; returned handle is wrapped immediately in OwnedScHandle.
        unsafe { OpenServiceW(self.scm.raw(), &self.service_name, access) }.map(OwnedScHandle)
    }
}

impl ServiceBackend for Win32ServiceBackend {
    fn query_service_record(
        &mut self,
        expected_image: &str,
    ) -> Result<Option<ServiceRecord>, ManageError> {
        let start = Instant::now();
        loop {
            let service = match self.open_service(SERVICE_QUERY_CONFIG | SERVICE_QUERY_STATUS) {
                Ok(handle) => handle,
                Err(err) if err.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => {
                    return Ok(None);
                }
                Err(err) if err.code() == ERROR_SERVICE_MARKED_FOR_DELETE.to_hresult() => {
                    if start.elapsed() >= SCM_POLL_TIMEOUT {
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
                        if start.elapsed() >= SCM_POLL_TIMEOUT {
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
                return Err(ManageError::failed("Unexpected service owner or path"));
            }

            return Ok(Some(ServiceRecord {
                binary_path,
                start_name,
                start_type,
                was_running: status.dwCurrentState == SERVICE_RUNNING,
            }));
        }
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

        Ok(ServiceSettingsSnapshot {
            required_privileges,
            failure_actions: FailureActionsSnapshot {
                reset_period: fail_info.dwResetPeriod,
                reboot_msg,
                command,
                actions,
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
            if let Err(err) = unsafe {
                ChangeServiceConfig2W(
                    service.raw(),
                    SERVICE_CONFIG_FAILURE_ACTIONS,
                    Some((&raw const info).cast()),
                )
            } {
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
        .map_err(|e| map_scm_error("set failure actions failed", e))
    }

    fn stop_service(&mut self) -> Result<(), ManageError> {
        let service = self
            .open_service(SERVICE_STOP | SERVICE_QUERY_STATUS)
            .map_err(|e| map_scm_error("OpenServiceW stop failed", e))?;

        let start = Instant::now();
        let mut observed_pid = query_status_process(service.raw())
            .ok()
            .map(|s| s.dwProcessId)
            .unwrap_or(0);

        let mut ctrl_status = SERVICE_STATUS::default();
        // SAFETY: Sends SERVICE_CONTROL_STOP and inspects returned Win32 error code.
        if let Err(err) =
            unsafe { ControlService(service.raw(), SERVICE_CONTROL_STOP, &mut ctrl_status) }
        {
            if err.code() == ERROR_SERVICE_MARKED_FOR_DELETE.to_hresult() {
                return Err(ManageError::pending_deletion("stop service"));
            }
            if err.code() != ERROR_SERVICE_CANNOT_ACCEPT_CTRL.to_hresult()
                && err.code() != ERROR_SERVICE_NOT_ACTIVE.to_hresult()
            {
                return Err(map_scm_error("ControlService stop failed", err));
            }
        }

        loop {
            let status = query_status_process(service.raw())?;
            if status.dwProcessId != 0 {
                observed_pid = status.dwProcessId;
            }
            if status.dwCurrentState == SERVICE_STOPPED {
                break;
            }
            if start.elapsed() >= SCM_POLL_TIMEOUT {
                return Err(ManageError::failed("Timed out waiting for Stopped"));
            }
            thread::sleep(SCM_POLL_INTERVAL);
        }

        // Wait for the stopped service process to terminate so image file locks release.
        if observed_pid != 0 {
            let remaining = SCM_POLL_TIMEOUT.saturating_sub(start.elapsed());
            if !remaining.is_zero() {
                // SAFETY: Best-effort SYNCHRONIZE wait on the exited service PID; handle always closed.
                unsafe {
                    if let Ok(proc_handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, observed_pid) {
                        let _ = WaitForSingleObject(proc_handle, remaining.as_millis() as u32);
                        let _ = CloseHandle(proc_handle);
                    }
                }
            }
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

/// Transactional install / in-place upgrade mirroring `service.ps1:Install-DeskService`.
pub fn install_service<S, P, C>(
    backend: &mut S,
    policy_store: &mut P,
    paths: &ServicePaths,
    previous: Option<&ServiceRecord>,
    opt_in: bool,
    mut copy_payload: C,
) -> Result<(), ManageError>
where
    S: ServiceBackend,
    P: policy::PolicyStore,
    C: FnMut(&Path) -> Result<(), ManageError>,
{
    let had_file = paths.exe.is_file();
    if previous.is_some() && !had_file {
        return Err(ManageError::failed("Missing previous service binary"));
    }
    if paths.backup.exists() {
        return Err(ManageError::failed(
            "Resolve the previous recovery backup first",
        ));
    }

    fs::create_dir_all(&paths.service_dir)
        .map_err(|e| ManageError::failed(format!("cannot create Service directory: {e}")))?;
    stage::ensure_existing_dir_not_reparse(&paths.base)?;
    stage::ensure_existing_dir_not_reparse(&paths.service_dir)?;

    // A failed snapshot must leave the running service and its image untouched.
    let settings = if previous.is_some() {
        Some(backend.save_service_settings()?)
    } else {
        None
    };

    let mut created = false;
    let mut replaced = false;
    let mut privileges_changed = false;
    let mut actions_changed = false;

    let tx_res = (|| -> Result<(), ManageError> {
        if previous.is_some() {
            backend.stop_service()?;
        }
        if had_file {
            move_file_with_retry(&paths.exe, &paths.backup)?;
        }
        replaced = true;
        copy_payload(&paths.exe)?;
        if previous.is_none() {
            backend.create_service(&paths.service_image_path())?;
            created = true;
        } else {
            backend.set_start_type(StartType::Auto)?;
        }
        privileges_changed = true;
        backend.set_required_privileges(SERVICE_REQUIRED_PRIVILEGES)?;
        actions_changed = true;
        backend.set_failure_actions(SERVICE_FAILURE_RESET_SECS, SERVICE_FAILURE_ACTIONS)?;
        backend.start_service()?;
        if opt_in {
            policy::enable_service_policy(policy_store)?;
        }
        Ok(())
    })();

    if let Err(failure) = tx_res {
        let mut pending_deletion = failure.is_pending_deletion();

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
                }
                Ok(())
            })();
            if let Err(img_err) = img_recovery {
                pending_deletion |= img_err.is_pending_deletion();
                let detail = format!("{failure}. Rollback failed during image recovery: {img_err}");
                return Err(if pending_deletion {
                    ManageError::pending_deletion(detail)
                } else {
                    ManageError::failed(detail)
                });
            }
        }

        if let Some(prev) = previous {
            let mut rollback_errors = Vec::new();
            if let Err(err) = backend.set_start_type(prev.start_type) {
                pending_deletion |= err.is_pending_deletion();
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
                        rollback_errors.push(format!(
                            "service settings: {err}. Automatic restart withheld"
                        ));
                    }
                }
            }
            if can_restart && prev.was_running {
                if let Err(err) = backend.start_service() {
                    pending_deletion |= err.is_pending_deletion();
                    rollback_errors.push(format!("restart: {err}"));
                }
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
        }

        return Err(failure);
    }

    if had_file {
        delete_file_if_exists_with_retry(&paths.backup)?;
    }
    Ok(())
}
