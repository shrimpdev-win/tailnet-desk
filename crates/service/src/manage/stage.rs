//! Stage path, security descriptor, reparse-point, and SHA-256 payload checks.

use super::{is_io_access_denied, is_valid_sha256_hex, ManageError, ServicePaths};
use sha2::{Digest, Sha256};
use std::{
    ffi::c_void,
    fs::{File, OpenOptions},
    io::{self, Seek, SeekFrom},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Component, Path, PathBuf, Prefix},
};
use windows::{
    core::{w, HSTRING},
    Win32::{
        Foundation::{
            GetLastError, LocalFree, BOOL, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND,
            ERROR_PATH_NOT_FOUND, GENERIC_ALL, GENERIC_WRITE, HANDLE, HLOCAL,
        },
        Security::{
            AclSizeInformation,
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW,
                GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorDacl,
            GetSecurityDescriptorOwner, IsWellKnownSid, WinBuiltinAdministratorsSid,
            WinCreatorOwnerSid, WinLocalSystemSid, ACCESS_ALLOWED_ACE, ACE_HEADER, ACL,
            ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION, INHERIT_ONLY_ACE,
            OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        },
        Storage::FileSystem::{
            GetFileAttributesW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, DELETE,
            FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_DELETE_CHILD, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_READ,
            FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA,
            INVALID_FILE_ATTRIBUTES, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
        },
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath, KF_FLAG_DEFAULT},
    },
};

const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;
const MAXIMUM_ALLOWED_MASK: u32 = 0x0200_0000;

const STAGE_WRITE_MASK: u32 = FILE_WRITE_DATA.0
    | FILE_APPEND_DATA.0
    | FILE_WRITE_EA.0
    | FILE_WRITE_ATTRIBUTES.0
    | FILE_DELETE_CHILD.0
    | DELETE.0
    | WRITE_DAC.0
    | WRITE_OWNER.0
    | GENERIC_WRITE.0
    | GENERIC_ALL.0
    | MAXIMUM_ALLOWED_MASK;

pub fn program_files_dir() -> Result<PathBuf, ManageError> {
    // SAFETY: SHGetKnownFolderPath allocates a UTF-16 buffer freed by CoTaskMemFree.
    let raw = unsafe {
        let ptr = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None)
            .map_err(|e| ManageError::failed(format!("cannot resolve Program Files: {e}")))?;
        let text = ptr.to_string();
        CoTaskMemFree(Some(ptr.0.cast()));
        text.map_err(|_| ManageError::failed("invalid Program Files path"))?
    };
    if raw.is_empty() {
        return Err(ManageError::failed("empty Program Files path"));
    }
    let path = PathBuf::from(raw);
    ensure_existing_dir_not_reparse(&path)?;
    Ok(path)
}

pub fn reject_reparse_point_path(path: &Path) -> Result<(), ManageError> {
    let wide = HSTRING::from(path.as_os_str());
    // SAFETY: GetFileAttributesW reads the NUL-terminated UTF-16 path.
    let attrs = unsafe { GetFileAttributesW(&wide) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        // SAFETY: GetLastError reads the thread-local error set by GetFileAttributesW.
        let err = unsafe { GetLastError() };
        if matches!(err, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
            return Ok(());
        }
        if err == ERROR_ACCESS_DENIED {
            return Err(ManageError::access_or_policy(format!(
                "access denied inspecting path attributes ({})",
                err.0
            )));
        }
        return Err(ManageError::failed(format!(
            "cannot inspect path attributes ({})",
            err.0
        )));
    }
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(ManageError::access_or_policy(
            "Refusing a redirected service path",
        ));
    }
    Ok(())
}

pub fn ensure_existing_dir_not_reparse(path: &Path) -> Result<(), ManageError> {
    let wide = HSTRING::from(path.as_os_str());
    // SAFETY: GetFileAttributesW reads the NUL-terminated UTF-16 path.
    let attrs = unsafe { GetFileAttributesW(&wide) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return Err(ManageError::failed("required directory missing"));
    }
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 || attrs & FILE_ATTRIBUTE_DIRECTORY.0 == 0 {
        return Err(ManageError::access_or_policy(
            "Refusing a redirected service path",
        ));
    }
    Ok(())
}

pub fn check_service_paths_not_reparse(paths: &ServicePaths) -> Result<(), ManageError> {
    ensure_existing_dir_not_reparse(&paths.program_files)?;
    for entry in [&paths.base, &paths.service_dir, &paths.exe, &paths.backup] {
        reject_reparse_point_path(entry)?;
    }
    Ok(())
}

fn normalized_disk_components(path: &Path) -> Result<Vec<String>, ManageError> {
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return Err(ManageError::failed("Unexpected service staging path"));
    };
    if !matches!(prefix.kind(), Prefix::Disk(_)) || parts.next() != Some(Component::RootDir) {
        return Err(ManageError::failed("Unexpected service staging path"));
    }
    let mut out = vec![prefix.as_os_str().to_string_lossy().to_lowercase()];
    for part in parts {
        match part {
            Component::Normal(name) => out.push(name.to_string_lossy().to_lowercase()),
            _ => return Err(ManageError::failed("Unexpected service staging path")),
        }
    }
    Ok(out)
}

/// Validates that `exe_path` is `<program_files>\<name>.tmp.tnd\tailnet-desk-svc.exe`
/// with no extra nesting or traversal, and returns the staging directory path.
pub fn validate_stage_paths(exe_path: &Path, program_files: &Path) -> Result<PathBuf, ManageError> {
    let pf_parts = normalized_disk_components(program_files)?;
    let exe_parts = normalized_disk_components(exe_path)?;
    if exe_parts.len() != pf_parts.len() + 2 {
        return Err(ManageError::failed("Unexpected service staging path"));
    }
    if exe_parts[..pf_parts.len()] != pf_parts[..] {
        return Err(ManageError::failed("Unexpected service staging path"));
    }
    let stage_name = &exe_parts[pf_parts.len()];
    let exe_name = &exe_parts[pf_parts.len() + 1];
    if exe_name != "tailnet-desk-svc.exe" {
        return Err(ManageError::failed("Unexpected service staging executable"));
    }
    let suffix = ".tmp.tnd";
    if stage_name.len() <= suffix.len() || !stage_name.ends_with(suffix) {
        return Err(ManageError::failed("Unexpected service staging path"));
    }
    let stage_dir = exe_path
        .parent()
        .ok_or_else(|| ManageError::failed("Unexpected service staging path"))?;
    Ok(stage_dir.to_path_buf())
}

fn is_trusted_installer_sid(sid: PSID) -> bool {
    let mut ti_sid = PSID::default();
    // SAFETY: ConvertStringSidToSidW allocates ti_sid via LocalAlloc; always freed via LocalFree.
    unsafe {
        if ConvertStringSidToSidW(
            w!("S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464"),
            &mut ti_sid,
        )
        .is_err()
        {
            return false;
        }
        let equal = EqualSid(sid, ti_sid).is_ok();
        let _ = LocalFree(HLOCAL(ti_sid.0));
        equal
    }
}

pub(crate) fn is_trusted_stage_sid(sid: PSID) -> bool {
    if sid.0.is_null() {
        return false;
    }
    // SAFETY: sid is a non-null Windows SID pointer valid for the duration of this check.
    unsafe {
        IsWellKnownSid(sid, WinLocalSystemSid).as_bool()
            || IsWellKnownSid(sid, WinBuiltinAdministratorsSid).as_bool()
            || is_trusted_installer_sid(sid)
    }
}

fn is_creator_owner_sid(sid: PSID) -> bool {
    if sid.0.is_null() {
        return false;
    }
    // SAFETY: sid is a non-null Windows SID pointer.
    unsafe { IsWellKnownSid(sid, WinCreatorOwnerSid).as_bool() }
}

/// Validates a security descriptor for the Program Files staging directory.
///
/// Accepts both explicitly protected `SY`/`BA` descriptors and directories
/// inheriting the standard `Program Files` ACL (`Users: RX`, `CreatorOwner: IO`).
/// Rejects untrusted owners, NULL/absent DACLs, unsupported ACE types, and any
/// write/delete/DAC/owner/generic-write/all permission granted to non-admin SIDs.
pub fn validate_stage_sd(sd: PSECURITY_DESCRIPTOR) -> Result<(), ManageError> {
    if sd.0.is_null() {
        return Err(ManageError::access_or_policy(
            "Unprotected service staging directory",
        ));
    }
    let mut owner = PSID::default();
    let mut owner_defaulted = BOOL::default();
    // SAFETY: sd is a valid Windows security descriptor supplied by the caller.
    unsafe {
        GetSecurityDescriptorOwner(sd, &mut owner, &mut owner_defaulted)
            .map_err(|_| ManageError::access_or_policy("Unprotected service staging directory"))?;
    }
    if !is_trusted_stage_sid(owner) {
        return Err(ManageError::access_or_policy(
            "Unprotected service staging directory",
        ));
    }

    let mut dacl_present = BOOL::default();
    let mut dacl_defaulted = BOOL::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: sd is valid and dacl receives an internal pointer into sd.
    unsafe {
        GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl, &mut dacl_defaulted)
            .map_err(|_| ManageError::access_or_policy("Unprotected service staging directory"))?;
    }
    if !dacl_present.as_bool() || dacl.is_null() {
        return Err(ManageError::access_or_policy(
            "Unprotected service staging directory",
        ));
    }

    let mut info = ACL_SIZE_INFORMATION::default();
    // SAFETY: dacl is non-null and info is sized to ACL_SIZE_INFORMATION.
    unsafe {
        GetAclInformation(
            dacl,
            (&raw mut info).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
        .map_err(|_| ManageError::access_or_policy("Invalid service staging permissions"))?;
    }

    for index in 0..info.AceCount {
        let mut ace_ptr: *mut c_void = std::ptr::null_mut();
        // SAFETY: index < AceCount; ace_ptr points inside dacl.
        unsafe {
            GetAce(dacl, index, &mut ace_ptr).map_err(|_| {
                ManageError::access_or_policy("Invalid service staging permissions")
            })?;
            if ace_ptr.is_null() {
                return Err(ManageError::access_or_policy(
                    "Invalid service staging permissions",
                ));
            }
            let header = &*ace_ptr.cast::<ACE_HEADER>();
            match header.AceType {
                ACCESS_DENIED_ACE_TYPE => {}
                ACCESS_ALLOWED_ACE_TYPE => {
                    let ace = &*ace_ptr.cast::<ACCESS_ALLOWED_ACE>();
                    if ace.Mask & STAGE_WRITE_MASK != 0 {
                        let sid = PSID((&raw const ace.SidStart).cast_mut().cast());
                        let inherit_only = (ace.Header.AceFlags & INHERIT_ONLY_ACE.0 as u8) != 0;
                        let allowed = is_trusted_stage_sid(sid)
                            || (inherit_only && is_creator_owner_sid(sid));
                        if !allowed {
                            return Err(ManageError::access_or_policy(
                                "Invalid service staging permissions",
                            ));
                        }
                    }
                }
                _ => {
                    return Err(ManageError::access_or_policy(
                        "Invalid service staging permissions",
                    ));
                }
            }
        }
    }

    Ok(())
}

/// Converts an SDDL string and runs [`validate_stage_sd`] against it.
pub fn validate_stage_sddl(sddl: &str) -> Result<(), ManageError> {
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: sd is allocated via LocalAlloc and freed before returning.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(sddl),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .map_err(|_| ManageError::failed("Invalid SDDL"))?;
        let result = validate_stage_sd(sd);
        let _ = LocalFree(HLOCAL(sd.0));
        result
    }
}

/// Pins the staging directory open (denying delete/rename while held), verifies
/// it is a real non-reparse directory, and validates its owner + DACL.
pub fn pin_and_verify_stage_dir(stage_dir: &Path) -> Result<File, ManageError> {
    reject_reparse_point_path(stage_dir)?;
    let dir = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY.0 | READ_CONTROL.0 | FILE_READ_ATTRIBUTES.0)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(stage_dir)
        .map_err(|e| {
            if is_io_access_denied(&e) {
                ManageError::access_or_policy(format!("cannot open staging directory: {e}"))
            } else {
                ManageError::failed(format!("cannot open staging directory: {e}"))
            }
        })?;

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: dir handle is live for the duration of the query.
    unsafe {
        GetFileInformationByHandle(HANDLE(dir.as_raw_handle()), &mut info)
            .map_err(|e| ManageError::failed(format!("cannot inspect staging directory: {e}")))?;
    }
    if (info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_REPARSE_POINT.0))
        != FILE_ATTRIBUTE_DIRECTORY.0
    {
        return Err(ManageError::failed("Unexpected service staging path"));
    }

    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: GetSecurityInfo allocates sd via LocalAlloc; always freed via LocalFree.
    unsafe {
        GetSecurityInfo(
            HANDLE(dir.as_raw_handle()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            None,
            None,
            None,
            None,
            Some(&mut sd),
        )
        .ok()
        .map_err(|_| ManageError::failed("Unprotected service staging directory"))?;
        let result = validate_stage_sd(sd);
        let _ = LocalFree(HLOCAL(sd.0));
        result?;
    }

    Ok(dir)
}

/// Opens the staged executable with `FILE_SHARE_READ` (denying write/delete),
/// verifies non-reparse / single-link / non-empty / trusted owner, checks SHA-256
/// against `expected_hash`, and rewinds to byte 0 for zero-TOCTOU copying.
pub fn open_verified_payload(exe_path: &Path, expected_hash: &str) -> Result<File, ManageError> {
    open_verified_payload_with_policy(exe_path, expected_hash, true)
}

pub(crate) fn open_verified_payload_with_policy(
    exe_path: &Path,
    expected_hash: &str,
    require_trusted_owner: bool,
) -> Result<File, ManageError> {
    if !is_valid_sha256_hex(expected_hash) {
        return Err(ManageError::failed("Invalid expected hash"));
    }
    reject_reparse_point_path(exe_path)?;
    let mut file = OpenOptions::new()
        .access_mode(FILE_READ_DATA.0 | FILE_READ_ATTRIBUTES.0 | READ_CONTROL.0)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(exe_path)
        .map_err(|e| {
            if is_io_access_denied(&e) {
                ManageError::access_or_policy(format!("cannot open service payload: {e}"))
            } else {
                ManageError::failed(format!("cannot open service payload: {e}"))
            }
        })?;

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file handle is live for the duration of the query.
    unsafe {
        GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info)
            .map_err(|e| ManageError::failed(format!("cannot inspect service payload: {e}")))?;
    }
    let size = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
    if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_DIRECTORY.0) != 0
        || info.nNumberOfLinks != 1
    {
        return Err(ManageError::access_or_policy(
            "Refusing a redirected service payload",
        ));
    }
    if size == 0 {
        return Err(ManageError::failed("Service payload is empty"));
    }

    if require_trusted_owner {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let mut owner = PSID::default();
        // SAFETY: owner points inside sd until LocalFree.
        unsafe {
            GetSecurityInfo(
                HANDLE(file.as_raw_handle()),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                Some(&mut owner),
                None,
                None,
                None,
                Some(&mut sd),
            )
            .ok()
            .map_err(|_| ManageError::access_or_policy("Untrusted service payload owner"))?;
            let trusted = is_trusted_stage_sid(owner);
            let _ = LocalFree(HLOCAL(sd.0));
            if !trusted {
                return Err(ManageError::access_or_policy(
                    "Untrusted service payload owner",
                ));
            }
        }
    }

    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher)
        .map_err(|e| ManageError::failed(format!("cannot hash service payload: {e}")))?;
    let actual_hex = format!("{:X}", hasher.finalize());
    if !actual_hex.eq_ignore_ascii_case(expected_hash) {
        return Err(ManageError::failed("Service payload hash mismatch"));
    }

    file.seek(SeekFrom::Start(0))
        .map_err(|e| ManageError::failed(format!("cannot rewind service payload: {e}")))?;
    Ok(file)
}

/// Copies the already-opened, hash-verified payload directly to `dest` via
/// `create_new` + `share_mode(0)` + `FILE_FLAG_OPEN_REPARSE_POINT` + `sync_all`.
pub fn copy_verified_payload(source: &mut File, dest: &Path) -> Result<(), ManageError> {
    if let Some(parent) = dest.parent() {
        reject_reparse_point_path(parent)?;
    }
    reject_reparse_point_path(dest)?;
    source
        .seek(SeekFrom::Start(0))
        .map_err(|e| ManageError::failed(format!("cannot rewind service payload: {e}")))?;
    let mut target = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(dest)
        .map_err(|e| {
            if is_io_access_denied(&e) {
                ManageError::access_or_policy(format!("cannot create service binary: {e}"))
            } else {
                ManageError::failed(format!("cannot create service binary: {e}"))
            }
        })?;
    io::copy(source, &mut target)
        .map_err(|e| ManageError::failed(format!("cannot write service binary: {e}")))?;
    target
        .sync_all()
        .map_err(|e| ManageError::failed(format!("cannot flush service binary: {e}")))?;
    Ok(())
}
