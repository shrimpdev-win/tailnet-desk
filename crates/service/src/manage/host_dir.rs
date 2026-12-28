//! Protected `%ProgramData%\TailnetDesk` storage directory creation and ACL hardening.

use super::{is_io_access_denied, stage, ManageError};
use crate::store::SYSTEM_DIR_SDDL;
use std::{
    fs::OpenOptions,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
};
use windows::{
    core::{w, GUID, HSTRING},
    Win32::{
        Foundation::{
            CloseHandle, GetLastError, LocalFree, BOOL, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS,
            ERROR_NOT_ALL_ASSIGNED, ERROR_SUCCESS, HANDLE, HLOCAL, LUID,
        },
        Security::{
            AdjustTokenPrivileges,
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
                SetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            GetSecurityDescriptorDacl, GetSecurityDescriptorGroup, GetSecurityDescriptorOwner,
            IsWellKnownSid, LookupPrivilegeValueW, WinBuiltinAdministratorsSid, WinLocalSystemSid,
            ACL, DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION, LUID_AND_ATTRIBUTES,
            OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            PSID, SECURITY_ATTRIBUTES, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES,
            TOKEN_PRIVILEGES, TOKEN_QUERY,
        },
        Storage::FileSystem::{
            CreateDirectoryW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
        },
        System::{
            Com::CoTaskMemFree,
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
        UI::Shell::{FOLDERID_ProgramData, SHGetKnownFolderPath, KF_FLAG_DEFAULT},
    },
};

const INITIAL_HOST_DIR_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

pub(super) fn known_folder(id: &GUID) -> Result<PathBuf, ManageError> {
    // SAFETY: SHGetKnownFolderPath allocates a UTF-16 string freed via CoTaskMemFree.
    let raw = unsafe {
        let ptr = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None)
            .map_err(|e| ManageError::failed(format!("Invalid known folder: {e}")))?;
        let text = ptr.to_string();
        CoTaskMemFree(Some(ptr.0.cast()));
        text.map_err(|_| ManageError::failed("Invalid known folder"))?
    };
    if raw.is_empty() {
        return Err(ManageError::failed("Invalid known folder"));
    }
    Ok(PathBuf::from(raw))
}

pub fn program_data_dir() -> Result<PathBuf, ManageError> {
    let path = known_folder(&FOLDERID_ProgramData)?;
    stage::ensure_existing_dir_not_reparse(&path)
        .map_err(|_| ManageError::failed("Invalid ProgramData root"))?;
    Ok(path)
}

struct RestorePrivilegeGuard {
    token: HANDLE,
    previous: TOKEN_PRIVILEGES,
    restored: bool,
}

impl RestorePrivilegeGuard {
    fn enable() -> Result<Self, ManageError> {
        let mut token = HANDLE::default();
        // SAFETY: OpenProcessToken opens our own process token; closed on drop or error.
        unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            )
            .map_err(|e| {
                if e.code() == ERROR_ACCESS_DENIED.to_hresult() {
                    ManageError::access_or_policy(format!("cannot open process token: {e}"))
                } else {
                    ManageError::failed(format!("cannot open process token: {e}"))
                }
            })?;
        }

        let mut luid = LUID::default();
        // SAFETY: Static NUL-terminated privilege name.
        let lookup = unsafe { LookupPrivilegeValueW(None, w!("SeRestorePrivilege"), &mut luid) };
        if let Err(err) = lookup {
            // SAFETY: Close owned token handle on early failure.
            unsafe {
                let _ = CloseHandle(token);
            }
            return Err(ManageError::failed(format!(
                "cannot lookup SeRestorePrivilege: {err}"
            )));
        }

        let desired = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        let mut previous = TOKEN_PRIVILEGES::default();
        let mut return_len = 0u32;
        // SAFETY: Both structs have exact size `size_of::<TOKEN_PRIVILEGES>()`.
        // AdjustTokenPrivileges may return Ok with ERROR_NOT_ALL_ASSIGNED in GetLastError.
        let adjust = unsafe {
            AdjustTokenPrivileges(
                token,
                false,
                Some(&desired),
                size_of::<TOKEN_PRIVILEGES>() as u32,
                Some(&mut previous),
                Some(&mut return_len),
            )
        };
        // SAFETY: Read thread-local error immediately after AdjustTokenPrivileges.
        let last_err = unsafe { GetLastError() };
        if adjust.is_err() || last_err != ERROR_SUCCESS {
            // SAFETY: Close owned token handle on failure.
            unsafe {
                let _ = CloseHandle(token);
            }
            if matches!(last_err, ERROR_ACCESS_DENIED | ERROR_NOT_ALL_ASSIGNED) {
                return Err(ManageError::access_or_policy(format!(
                    "cannot enable SeRestorePrivilege ({})",
                    last_err.0
                )));
            }
            return Err(ManageError::failed(format!(
                "cannot enable SeRestorePrivilege ({})",
                last_err.0
            )));
        }

        Ok(Self {
            token,
            previous,
            restored: false,
        })
    }

    fn restore(mut self) -> Result<(), ManageError> {
        let result = self.restore_inner();
        self.restored = true;
        result
    }

    fn restore_inner(&mut self) -> Result<(), ManageError> {
        let mut ignored = TOKEN_PRIVILEGES::default();
        let mut needed = 0u32;
        // SAFETY: Restore previously captured TOKEN_PRIVILEGES state on owned token.
        unsafe {
            AdjustTokenPrivileges(
                self.token,
                false,
                Some(&self.previous),
                size_of::<TOKEN_PRIVILEGES>() as u32,
                Some(&mut ignored),
                Some(&mut needed),
            )
            .map_err(|e| ManageError::failed(format!("cannot restore SeRestorePrivilege: {e}")))?;
        }
        Ok(())
    }
}

impl Drop for RestorePrivilegeGuard {
    fn drop(&mut self) {
        if !self.restored {
            let _ = self.restore_inner();
        }
        // SAFETY: Close owned token handle exactly once.
        unsafe {
            let _ = CloseHandle(self.token);
        }
    }
}

/// Two-phase creation and hardening of `%ProgramData%\TailnetDesk`:
/// 1. Create with private `BA`/`SY` DACL (works as elevated admin without `SeRestorePrivilege`).
/// 2. Open with `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT`, verify real
///    non-reparse directory and trusted owner (`LocalSystem` or `BuiltinAdministrators`).
/// 3. Enable `SeRestorePrivilege` and apply `SYSTEM_DIR_SDDL`
///    (`O:SYG:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)`) with `PROTECTED_DACL_SECURITY_INFORMATION`.
pub fn secure_host_directory(path: &Path) -> Result<(), ManageError> {
    if let Some(parent) = path.parent() {
        stage::reject_reparse_point_path(parent)?;
    }
    let wide = HSTRING::from(path.as_os_str());

    // Phase 1: Create with a private ACL before enabling SeRestorePrivilege.
    {
        let mut init_sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: init_sd is freed via LocalFree before leaving this scope.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(INITIAL_HOST_DIR_SDDL),
                SDDL_REVISION_1,
                &mut init_sd,
                None,
            )
            .map_err(|e| ManageError::failed(format!("cannot build initial host dir SDDL: {e}")))?;
            let sa = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: init_sd.0,
                bInheritHandle: false.into(),
            };
            let created = CreateDirectoryW(&wide, Some(&sa));
            let _ = LocalFree(HLOCAL(init_sd.0));
            match created {
                Ok(()) => {}
                Err(e) if e.code() == ERROR_ALREADY_EXISTS.to_hresult() => {}
                Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                    return Err(ManageError::access_or_policy(format!(
                        "cannot create host storage directory: {e}"
                    )));
                }
                Err(e) => {
                    return Err(ManageError::failed(format!(
                        "cannot create host storage directory: {e}"
                    )));
                }
            }
        }
    }

    // Phase 2: Open handle directly without following reparse points and verify type + owner.
    let dir = OpenOptions::new()
        .access_mode(
            READ_CONTROL.0
                | WRITE_DAC.0
                | WRITE_OWNER.0
                | FILE_LIST_DIRECTORY.0
                | FILE_READ_ATTRIBUTES.0,
        )
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .map_err(|e| {
            if is_io_access_denied(&e) {
                ManageError::access_or_policy(format!("cannot open host storage directory: {e}"))
            } else {
                ManageError::failed(format!("cannot open host storage directory: {e}"))
            }
        })?;

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: dir handle is live for the duration of the query.
    unsafe {
        GetFileInformationByHandle(HANDLE(dir.as_raw_handle()), &mut info)
            .map_err(|e| ManageError::failed(format!("cannot inspect host storage: {e}")))?;
    }
    if (info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_REPARSE_POINT.0))
        != FILE_ATTRIBUTE_DIRECTORY.0
    {
        return Err(ManageError::access_or_policy("Redirected host storage"));
    }

    let mut current_sd = PSECURITY_DESCRIPTOR::default();
    let mut current_owner = PSID::default();
    // SAFETY: current_owner points into current_sd until LocalFree.
    unsafe {
        GetSecurityInfo(
            HANDLE(dir.as_raw_handle()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut current_owner),
            None,
            None,
            None,
            Some(&mut current_sd),
        )
        .ok()
        .map_err(|e| {
            ManageError::access_or_policy(format!("cannot query host storage owner: {e}"))
        })?;
        let trusted = !current_owner.0.is_null()
            && (IsWellKnownSid(current_owner, WinLocalSystemSid).as_bool()
                || IsWellKnownSid(current_owner, WinBuiltinAdministratorsSid).as_bool());
        let _ = LocalFree(HLOCAL(current_sd.0));
        if !trusted {
            return Err(ManageError::access_or_policy(
                "Untrusted host storage owner",
            ));
        }
    }

    // Phase 3: Enable SeRestorePrivilege and set SYSTEM owner, group, and protected DACL.
    let mut target_sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: target_sd is allocated via LocalAlloc and freed before returning.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(SYSTEM_DIR_SDDL),
            SDDL_REVISION_1,
            &mut target_sd,
            None,
        )
        .map_err(|e| ManageError::failed(format!("cannot build host storage SDDL: {e}")))?;

        let result = (|| -> Result<(), ManageError> {
            let mut owner = PSID::default();
            let mut group = PSID::default();
            let mut dacl: *mut ACL = std::ptr::null_mut();
            let mut present = BOOL::default();
            let mut defaulted = BOOL::default();

            GetSecurityDescriptorOwner(target_sd, &mut owner, &mut defaulted)
                .map_err(|e| ManageError::failed(format!("missing target owner: {e}")))?;
            GetSecurityDescriptorGroup(target_sd, &mut group, &mut defaulted)
                .map_err(|e| ManageError::failed(format!("missing target group: {e}")))?;
            GetSecurityDescriptorDacl(target_sd, &mut present, &mut dacl, &mut defaulted)
                .map_err(|e| ManageError::failed(format!("missing target DACL: {e}")))?;
            if owner.0.is_null() || group.0.is_null() || !present.as_bool() || dacl.is_null() {
                return Err(ManageError::failed("incomplete host storage descriptor"));
            }

            let guard = RestorePrivilegeGuard::enable()?;
            let set_res = SetSecurityInfo(
                HANDLE(dir.as_raw_handle()),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION
                    | GROUP_SECURITY_INFORMATION
                    | DACL_SECURITY_INFORMATION
                    | PROTECTED_DACL_SECURITY_INFORMATION,
                owner,
                group,
                Some(dacl),
                None,
            )
            .ok()
            .map_err(|e| {
                ManageError::access_or_policy(format!("cannot set host storage ACL: {e}"))
            });
            let restore_res = guard.restore();
            set_res?;
            restore_res
        })();

        let _ = LocalFree(HLOCAL(target_sd.0));
        result
    }
}
