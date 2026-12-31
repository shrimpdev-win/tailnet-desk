//! Local, interactive MttVDD setup. No remote parameters or silent installation.
//!
//! Security invariants:
//! - The vendor installer (`VirtualDriverControl-2.0.1-x64.exe`) is NEVER downloaded into
//!   user-writable `%TEMP%` and NEVER launched elevated from `%TEMP%`.
//! - Actual download, verification (exact size + SHA-256 + Authenticode), and execution run
//!   ONLY when already elevated, inside `%ProgramData%\TailnetDesk\vdd-stage\TailnetDesk-VDD-<random>`
//!   protected by an explicit `SY`/`BA`-only protected DACL (`D:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)`)
//!   with every ancestor pinned and verified reparse-point-free.
//! - Non-elevated callers must elevate the trusted installed `TailnetDesk` binary with
//!   `--install-vdd` via `install_mtt_vdd_via_elevated_helper`, which validates that the
//!   target executable and its parent directory are on a fixed local drive outside `%TEMP%`,
//!   free of reparse points and extra hardlinks, and owned/writable only by trusted
//!   system/administrator principals.
use crate::{probe_display_inventory, CaptureError, VirtualDisplayStatus};
use sha2::{Digest, Sha256};
use std::{
    ffi::{c_void, OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{w, HSTRING, PCWSTR, PWSTR},
    Win32::{
        Foundation::{
            CloseHandle, GetLastError, LocalFree, BOOL, ERROR_ALREADY_EXISTS, ERROR_CANCELLED,
            GENERIC_ALL, GENERIC_WRITE, HANDLE, HLOCAL, RPC_E_CHANGED_MODE, WAIT_OBJECT_0,
            WAIT_TIMEOUT,
        },
        Networking::WinHttp::*,
        Security::{
            AclSizeInformation, CheckTokenMembership, CreateWellKnownSid,
            Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG},
            EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorControl,
            GetSecurityDescriptorDacl, GetSecurityDescriptorOwner, GetTokenInformation,
            IsWellKnownSid, TokenElevation, TokenUser, WinBuiltinAdministratorsSid,
            WinCreatorOwnerSid, WinLocalSystemSid,
            WinTrust::*,
            ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION,
            INHERIT_ONLY_ACE, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
            SECURITY_ATTRIBUTES, SE_DACL_PROTECTED, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER,
        },
        System::{
            Com::{
                CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
                COINIT_DISABLE_OLE1DDE,
            },
            SystemInformation::GetSystemDirectoryW,
            Threading::{
                CreateProcessW, GetCurrentProcess, GetExitCodeProcess, OpenProcessToken,
                WaitForSingleObject, CREATE_UNICODE_ENVIRONMENT, INFINITE, PROCESS_INFORMATION,
                STARTF_USESHOWWINDOW, STARTUPINFOW,
            },
        },
        UI::{
            Shell::{
                FOLDERID_ProgramData, SHGetKnownFolderPath, KF_FLAG_DEFAULT, SEE_MASK_FLAG_NO_UI,
                SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS,
            },
            WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL},
        },
    },
};

pub const VDD_INSTALL_ARG: &str = "--install-vdd";
pub const VDD_EXIT_OK: i32 = 0;
pub const VDD_EXIT_FAILED: i32 = 1;
pub const VDD_EXIT_TIMEOUT: i32 = 2;
pub const VDD_EXIT_NOT_ELEVATED: i32 = 3;

const URL: &str = "https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/download/26.12.3/VirtualDriverControl-2.0.1-x64.exe";
const SIZE: u64 = 111_205_792;
const SHA256: &str = "875b905fdc1b4b589f99bf96cdfa31cb3b813e7755738645326cee80e275f1cc";

const PROGRAM_DATA_SUBDIR: &str = "TailnetDesk";
const STAGE_ROOT_SUBDIR: &str = "vdd-stage";
const STAGE_PREFIX: &str = "TailnetDesk-VDD-";
const STAGE_FILE: &str = "setup.exe";
const STAGE_TEMP_SUBDIR: &str = "tmp";

const PROTECTED_STAGE_SDDL_ADMIN: &str = "O:BAG:BAD:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)";
const PROTECTED_STAGE_SDDL_SYSTEM: &str = "O:SYG:SYD:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)";
const TRUSTED_INSTALLER_SID: &str =
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

const SDDL_REVISION_1: u32 = 1;
const SE_FILE_OBJECT: u32 = 1;
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;

const ERROR_SHARING_VIOLATION: i32 = 32;
const DRIVE_FIXED: u32 = 3;
const FILE_NAME_NORMALIZED: u32 = 0;
const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_WRITE: u32 = 2;
const FILE_LIST_DIRECTORY: u32 = 1;
const FILE_READ_DATA: u32 = 1;
const FILE_WRITE_DATA: u32 = 2;
const FILE_APPEND_DATA: u32 = 4;
const FILE_WRITE_EA: u32 = 0x10;
const FILE_DELETE_CHILD: u32 = 0x40;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
const DELETE_ACCESS: u32 = 0x0001_0000;
const READ_CONTROL: u32 = 0x0002_0000;
const WRITE_DAC: u32 = 0x0004_0000;
const WRITE_OWNER: u32 = 0x0008_0000;
const MAXIMUM_ALLOWED_MASK: u32 = 0x0200_0000;

const WRITE_ACCESS_MASK: u32 = FILE_WRITE_DATA
    | FILE_APPEND_DATA
    | FILE_WRITE_EA
    | FILE_WRITE_ATTRIBUTES
    | FILE_DELETE_CHILD
    | DELETE_ACCESS
    | WRITE_DAC
    | WRITE_OWNER
    | GENERIC_WRITE.0
    | GENERIC_ALL.0
    | MAXIMUM_ALLOWED_MASK;

const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

const INSTALLER_WAIT_MS: u32 = 10 * 60 * 1000;
/// Covers download (up to 10m) + verification + interactive setup (up to 10m) in the elevated child.
const ELEVATED_HELPER_WAIT_MS: u32 = 21 * 60 * 1000;
const MAX_CLEANUP_DEPTH: usize = 32;

#[repr(C)]
#[derive(Default)]
struct ByHandleFileInformation {
    file_attributes: u32,
    creation_time_low: u32,
    creation_time_high: u32,
    last_access_time_low: u32,
    last_access_time_high: u32,
    last_write_time_low: u32,
    last_write_time_high: u32,
    volume_serial_number: u32,
    file_size_high: u32,
    file_size_low: u32,
    number_of_links: u32,
    file_index_high: u32,
    file_index_low: u32,
}

// ShellExecuteExW is required for the process handle. The windows-rs binding
// requires Win32_System_Registry, which is outside this crate's feature set.
#[repr(C)]
#[derive(Default)]
struct ShellExecuteInfo {
    size: u32,
    mask: u32,
    hwnd: HANDLE,
    verb: *const u16,
    file: *const u16,
    parameters: *const u16,
    directory: *const u16,
    show: i32,
    instance: HANDLE,
    id_list: *mut c_void,
    class: *const u16,
    class_key: HANDLE,
    hot_key: u32,
    icon: HANDLE,
    process: HANDLE,
}

#[link(name = "shell32")]
extern "system" {
    fn ShellExecuteExW(info: *mut ShellExecuteInfo) -> i32;
}

#[link(name = "advapi32")]
extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        string_security_descriptor: *const u16,
        string_sd_revision: u32,
        security_descriptor: *mut PSECURITY_DESCRIPTOR,
        security_descriptor_size: *mut u32,
    ) -> i32;

    fn ConvertStringSidToSidW(string_sid: *const u16, sid: *mut PSID) -> i32;

    fn GetSecurityInfo(
        handle: HANDLE,
        object_type: u32,
        security_info: u32,
        owner: *mut PSID,
        group: *mut PSID,
        dacl: *mut *mut ACL,
        sacl: *mut *mut ACL,
        security_descriptor: *mut PSECURITY_DESCRIPTOR,
    ) -> u32;
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateDirectoryW(
        path_name: *const u16,
        security_attributes: *const SECURITY_ATTRIBUTES,
    ) -> i32;

    fn GetDriveTypeW(root_path_name: *const u16) -> u32;

    fn GetFinalPathNameByHandleW(
        file: HANDLE,
        file_path: *mut u16,
        file_path_len: u32,
        flags: u32,
    ) -> u32;

    fn GetFileInformationByHandle(file: HANDLE, info: *mut ByHandleFileInformation) -> i32;

    fn GetTempPathW(buffer_len: u32, buffer: *mut u16) -> u32;

    fn SetFileAttributesW(file_name: *const u16, file_attributes: u32) -> i32;
}

fn error(reason: &str) -> CaptureError {
    CaptureError::Backend(format!("VDD setup: {reason}"))
}

fn is_running_as_system() -> bool {
    let mut raw_token = HANDLE::default();
    // SAFETY: Opens the current process token for read-only inspection and closes it via OwnedHandle.
    let token = unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token).is_err() {
            return false;
        }
        OwnedHandle::from_raw_handle(raw_token.0)
    };
    let mut needed = 0u32;
    // SAFETY: First call queries required buffer size for TokenUser.
    let _ = unsafe {
        GetTokenInformation(
            HANDLE(token.as_raw_handle()),
            TokenUser,
            None,
            0,
            &mut needed,
        )
    };
    if needed == 0 {
        return false;
    }
    let mut buf = vec![0u64; (needed as usize).div_ceil(size_of::<u64>())];
    // SAFETY: `buf` is aligned for TOKEN_USER and sized to at least `needed` bytes.
    unsafe {
        if GetTokenInformation(
            HANDLE(token.as_raw_handle()),
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            (buf.len() * size_of::<u64>()) as u32,
            &mut needed,
        )
        .is_err()
        {
            return false;
        }
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        IsWellKnownSid(user.User.Sid, WinLocalSystemSid).as_bool()
    }
}

fn is_token_elevated() -> bool {
    let mut raw_token = HANDLE::default();
    // SAFETY: Opens current process token for query only and closes via OwnedHandle.
    let token = unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token).is_err() {
            return false;
        }
        OwnedHandle::from_raw_handle(raw_token.0)
    };
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    // SAFETY: Output buffer matches TOKEN_ELEVATION.
    unsafe {
        GetTokenInformation(
            HANDLE(token.as_raw_handle()),
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
        .is_ok()
            && elevation.TokenIsElevated != 0
    }
}

fn is_builtin_admin_member() -> bool {
    let mut is_member = BOOL::default();
    let mut buffer = [0u32; 17];
    let mut size = size_of_val(&buffer) as u32;
    let group = PSID(buffer.as_mut_ptr().cast());
    // SAFETY: `group` is aligned and writable; CheckTokenMembership(None, ...) checks the
    // effective process token (ignoring deny-only split-token admin groups).
    unsafe {
        CreateWellKnownSid(WinBuiltinAdministratorsSid, None, group, &mut size)
            .and_then(|_| CheckTokenMembership(None, group, &mut is_member))
            .is_ok()
            && is_member.as_bool()
    }
}

/// Returns true only when the current process runs as LocalSystem or as an elevated Administrator.
pub fn is_process_elevated() -> bool {
    is_running_as_system() || (is_token_elevated() && is_builtin_admin_member())
}

fn protected_stage_sddl() -> &'static str {
    if is_running_as_system() {
        PROTECTED_STAGE_SDDL_SYSTEM
    } else {
        PROTECTED_STAGE_SDDL_ADMIN
    }
}

struct OwnedSd(PSECURITY_DESCRIPTOR);

impl OwnedSd {
    fn from_sddl(sddl: &str) -> Result<Self, CaptureError> {
        let wide = HSTRING::from(sddl);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: Allocates `sd` via LocalAlloc on success; freed in Drop.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            )
        };
        if ok == 0 || sd.0.is_null() {
            return Err(error("security descriptor creation failed"));
        }
        Ok(Self(sd))
    }

    fn from_handle(handle: HANDLE) -> Result<Self, CaptureError> {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: Allocates `sd` via LocalAlloc on ERROR_SUCCESS; freed in Drop.
        let code = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION.0 | DACL_SECURITY_INFORMATION.0,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                &mut sd,
            )
        };
        if code != 0 || sd.0.is_null() {
            return Err(error("cannot inspect directory security descriptor"));
        }
        Ok(Self(sd))
    }
}

impl Drop for OwnedSd {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            // SAFETY: `self.0` was allocated by Windows via LocalAlloc.
            unsafe {
                let _ = LocalFree(HLOCAL(self.0 .0));
            }
        }
    }
}

fn is_admin_or_system_sid(sid: PSID) -> bool {
    if sid.0.is_null() {
        return false;
    }
    // SAFETY: Caller supplies a non-null SID pointer inside a live security descriptor.
    unsafe {
        IsWellKnownSid(sid, WinLocalSystemSid).as_bool()
            || IsWellKnownSid(sid, WinBuiltinAdministratorsSid).as_bool()
    }
}

fn is_trusted_installer_sid(sid: PSID) -> bool {
    if sid.0.is_null() {
        return false;
    }
    let wide = HSTRING::from(TRUSTED_INSTALLER_SID);
    let mut ti_sid = PSID::default();
    // SAFETY: `ti_sid` is allocated by ConvertStringSidToSidW and freed with LocalFree.
    unsafe {
        if ConvertStringSidToSidW(wide.as_ptr(), &mut ti_sid) == 0 || ti_sid.0.is_null() {
            return false;
        }
        let equal = EqualSid(sid, ti_sid).is_ok();
        let _ = LocalFree(HLOCAL(ti_sid.0));
        equal
    }
}

fn is_trusted_binary_sid(sid: PSID) -> bool {
    is_admin_or_system_sid(sid) || is_trusted_installer_sid(sid)
}

fn is_creator_owner_sid(sid: PSID) -> bool {
    if sid.0.is_null() {
        return false;
    }
    // SAFETY: Caller supplies a non-null SID pointer inside a live security descriptor.
    unsafe { IsWellKnownSid(sid, WinCreatorOwnerSid).as_bool() }
}

/// Validates that `sd` represents a strictly protected Admin/SYSTEM-only directory:
/// - Owner is `SY` or `BA`
/// - DACL is present, non-null, and protected (`SE_DACL_PROTECTED`)
/// - Every `ACCESS_ALLOWED` ACE grants access ONLY to `SY` or `BA` (no Users/Everyone/CreatorOwner)
fn validate_admin_only_sd(sd: PSECURITY_DESCRIPTOR) -> Result<(), CaptureError> {
    if sd.0.is_null() {
        return Err(error("unprotected staging directory"));
    }
    let mut control = 0u16;
    let mut revision = 0u32;
    // SAFETY: `sd` is a valid security descriptor owned by the caller.
    unsafe {
        GetSecurityDescriptorControl(sd, &mut control, &mut revision)
            .map_err(|_| error("unprotected staging directory"))?;
    }
    if control & SE_DACL_PROTECTED.0 == 0 {
        return Err(error("staging directory DACL is not protected"));
    }

    let mut owner = PSID::default();
    let mut defaulted = BOOL::default();
    // SAFETY: `owner` borrows `sd`.
    unsafe {
        GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted)
            .map_err(|_| error("unprotected staging directory"))?;
    }
    if !is_admin_or_system_sid(owner) {
        return Err(error("untrusted staging directory owner"));
    }

    let mut dacl_present = BOOL::default();
    let mut dacl: *mut ACL = null_mut();
    // SAFETY: `dacl` borrows `sd`.
    unsafe {
        GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl, &mut defaulted)
            .map_err(|_| error("unprotected staging directory"))?;
    }
    if !dacl_present.as_bool() || dacl.is_null() {
        return Err(error("missing staging directory DACL"));
    }

    let mut info = ACL_SIZE_INFORMATION::default();
    // SAFETY: `dacl` is non-null and `info` is sized to ACL_SIZE_INFORMATION.
    unsafe {
        GetAclInformation(
            dacl,
            (&raw mut info).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
        .map_err(|_| error("invalid staging directory DACL"))?;
    }

    for index in 0..info.AceCount {
        let mut ace_ptr: *mut c_void = null_mut();
        // SAFETY: `index < info.AceCount`; `ace_ptr` points inside `dacl`.
        unsafe {
            GetAce(dacl, index, &mut ace_ptr)
                .map_err(|_| error("invalid staging directory DACL"))?;
            if ace_ptr.is_null() {
                return Err(error("invalid staging directory DACL"));
            }
            let header = &*ace_ptr.cast::<ACE_HEADER>();
            match header.AceType {
                ACCESS_DENIED_ACE_TYPE => {}
                ACCESS_ALLOWED_ACE_TYPE => {
                    let ace = &*ace_ptr.cast::<ACCESS_ALLOWED_ACE>();
                    let sid = PSID((&raw const ace.SidStart).cast_mut().cast());
                    if !is_admin_or_system_sid(sid) {
                        return Err(error("staging directory grants non-admin access"));
                    }
                }
                _ => return Err(error("unsupported staging directory ACE")),
            }
        }
    }
    Ok(())
}

/// Validates that an installed executable or its containing directory cannot be written to or
/// altered by non-admin users (accepting standard `Program Files` inherited RX ACEs).
fn validate_trusted_exe_sd(
    sd: PSECURITY_DESCRIPTOR,
    allow_inherit_only_creator_owner: bool,
) -> Result<(), CaptureError> {
    if sd.0.is_null() {
        return Err(error("untrusted executable security descriptor"));
    }
    let mut owner = PSID::default();
    let mut defaulted = BOOL::default();
    // SAFETY: `owner` borrows `sd`.
    unsafe {
        GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted)
            .map_err(|_| error("untrusted executable owner"))?;
    }
    if !is_trusted_binary_sid(owner) {
        return Err(error("untrusted executable owner"));
    }

    let mut dacl_present = BOOL::default();
    let mut dacl: *mut ACL = null_mut();
    // SAFETY: `dacl` borrows `sd`.
    unsafe {
        GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl, &mut defaulted)
            .map_err(|_| error("untrusted executable DACL"))?;
    }
    if !dacl_present.as_bool() || dacl.is_null() {
        return Err(error("missing executable DACL"));
    }

    let mut info = ACL_SIZE_INFORMATION::default();
    // SAFETY: `dacl` is non-null and `info` is sized to ACL_SIZE_INFORMATION.
    unsafe {
        GetAclInformation(
            dacl,
            (&raw mut info).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
        .map_err(|_| error("invalid executable DACL"))?;
    }

    for index in 0..info.AceCount {
        let mut ace_ptr: *mut c_void = null_mut();
        // SAFETY: `index < info.AceCount`; `ace_ptr` points inside `dacl`.
        unsafe {
            GetAce(dacl, index, &mut ace_ptr).map_err(|_| error("invalid executable DACL"))?;
            if ace_ptr.is_null() {
                return Err(error("invalid executable DACL"));
            }
            let header = &*ace_ptr.cast::<ACE_HEADER>();
            match header.AceType {
                ACCESS_DENIED_ACE_TYPE => {}
                ACCESS_ALLOWED_ACE_TYPE => {
                    let ace = &*ace_ptr.cast::<ACCESS_ALLOWED_ACE>();
                    if ace.Mask & WRITE_ACCESS_MASK != 0 {
                        let sid = PSID((&raw const ace.SidStart).cast_mut().cast());
                        let inherit_only = (ace.Header.AceFlags & INHERIT_ONLY_ACE.0 as u8) != 0;
                        let allowed = is_trusted_binary_sid(sid)
                            || (allow_inherit_only_creator_owner
                                && inherit_only
                                && is_creator_owner_sid(sid));
                        if !allowed {
                            return Err(error("executable location is user-writable"));
                        }
                    }
                }
                _ => return Err(error("unsupported executable ACE")),
            }
        }
    }
    Ok(())
}

fn verify_handle_admin_only_sd(file: &File) -> Result<(), CaptureError> {
    let sd = OwnedSd::from_handle(HANDLE(file.as_raw_handle()))?;
    validate_admin_only_sd(sd.0)
}

fn verify_handle_trusted_exe_sd(
    file: &File,
    allow_inherit_only_creator_owner: bool,
) -> Result<(), CaptureError> {
    let sd = OwnedSd::from_handle(HANDLE(file.as_raw_handle()))?;
    validate_trusted_exe_sd(sd.0, allow_inherit_only_creator_owner)
}

fn create_directory_with_sddl(
    path: &Path,
    sddl: &str,
    allow_existing: bool,
) -> Result<(), CaptureError> {
    let sd = OwnedSd::from_sddl(sddl)?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0 .0,
        bInheritHandle: false.into(),
    };
    let wide = HSTRING::from(path.as_os_str());
    // SAFETY: `wide` and `sa` (with `sd`) live across the synchronous `CreateDirectoryW` call.
    let created = unsafe { CreateDirectoryW(wide.as_ptr(), &sa) };
    if created != 0 {
        return Ok(());
    }
    // SAFETY: Reads last error immediately after `CreateDirectoryW` failure.
    let err = unsafe { GetLastError() };
    if allow_existing && err == ERROR_ALREADY_EXISTS {
        return Ok(());
    }
    Err(error("protected staging directory creation failed"))
}

fn endpoint(url: &str) -> Result<(&str, &str), CaptureError> {
    let (host, path) = url
        .strip_prefix("https://")
        .and_then(|s| s.split_once('/'))
        .ok_or_else(|| error("invalid HTTPS download URL"))?;
    if !matches!(
        host,
        "github.com" | "release-assets.githubusercontent.com" | "objects.githubusercontent.com"
    ) || path.is_empty()
        || path.starts_with('/')
        || path.contains(['\\', '#'])
        || !path.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(error("untrusted download redirect"));
    }
    Ok((host, &url[url.len() - path.len() - 1..]))
}

struct Internet(*mut c_void);
impl Internet {
    fn checked(raw: *mut c_void) -> Result<Self, CaptureError> {
        if raw.is_null() {
            return Err(error("WinHTTP handle creation failed"));
        }
        Ok(Self(raw))
    }

    fn status(&self) -> windows::core::Result<u32> {
        let mut code = 0_u32;
        let mut size = size_of::<u32>() as u32;
        // SAFETY: The numeric query writes at most one DWORD into code.
        unsafe {
            WinHttpQueryHeaders(
                self.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                None,
                Some((&mut code as *mut u32).cast()),
                &mut size,
                null_mut(),
            )?;
        }
        Ok(code)
    }

    fn location(&self) -> Result<String, CaptureError> {
        let mut buf = [0_u16; 8192];
        let mut size = size_of_val(&buf) as u32;
        // SAFETY: Size is the byte capacity and the call is synchronous.
        unsafe {
            WinHttpQueryHeaders(
                self.0,
                WINHTTP_QUERY_LOCATION,
                None,
                Some(buf.as_mut_ptr().cast()),
                &mut size,
                null_mut(),
            )?;
        }
        String::from_utf16(&buf[..size as usize / 2]).map_err(|_| error("invalid redirect"))
    }
}
impl Drop for Internet {
    fn drop(&mut self) {
        // SAFETY: Only non-null, owned WinHTTP handles are stored.
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

fn append(out: &mut impl Write, total: &mut u64, bytes: &[u8]) -> Result<(), CaptureError> {
    let next = total
        .checked_add(bytes.len() as u64)
        .filter(|n| *n <= SIZE)
        .ok_or_else(|| error("download exceeds pinned size"))?;
    out.write_all(bytes)
        .map_err(|_| error("staging file write failed"))?;
    *total = next;
    Ok(())
}

fn download(out: &mut File) -> Result<(), CaptureError> {
    let start = Instant::now();
    // SAFETY: The session is synchronous and lives until every request has closed.
    let session = unsafe {
        let handle = Internet::checked(WinHttpOpen(
            w!("TailnetDesk/VDD"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            None,
            None,
            0,
        ))?;
        WinHttpSetTimeouts(handle.0, 15_000, 15_000, 15_000, 30_000)?;
        handle
    };
    let mut url = URL.to_owned();
    for _ in 0..=3 {
        let (host, path) = endpoint(&url)?;
        let (host, path) = (HSTRING::from(host), HSTRING::from(path));
        // SAFETY: Parents, strings and option buffers outlive these synchronous calls.
        // Disable automatic redirects so no unapproved URL is contacted, even once.
        unsafe {
            let connection = Internet::checked(WinHttpConnect(session.0, &host, 443, 0))?;
            let request = Internet::checked(WinHttpOpenRequest(
                connection.0,
                w!("GET"),
                &path,
                None,
                None,
                null(),
                WINHTTP_FLAG_SECURE | WINHTTP_FLAG_ESCAPE_DISABLE_QUERY,
            ))?;
            let disable = WINHTTP_DISABLE_REDIRECTS
                | WINHTTP_DISABLE_AUTHENTICATION
                | WINHTTP_DISABLE_COOKIES;
            WinHttpSetOption(
                Some(request.0),
                WINHTTP_OPTION_DISABLE_FEATURE,
                Some(&disable.to_ne_bytes()),
            )?;
            WinHttpSetOption(
                Some(request.0),
                WINHTTP_OPTION_ENABLE_FEATURE,
                Some(&WINHTTP_ENABLE_SSL_REVOCATION.to_ne_bytes()),
            )?;
            WinHttpSendRequest(request.0, None, None, 0, 0, 0)?;
            WinHttpReceiveResponse(request.0, null_mut())?;
            match request.status()? {
                301 | 302 | 303 | 307 | 308 => {
                    url = request.location()?;
                    continue;
                }
                200 => {}
                _ => return Err(error("unexpected download status")),
            }
            let mut buf = [0_u8; 64 * 1024];
            let mut total = 0;
            loop {
                if start.elapsed() > Duration::from_secs(600) {
                    return Err(error("download timed out"));
                }
                let mut n = 0;
                WinHttpReadData(request.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut n)?;
                if n == 0 {
                    break;
                }
                append(out, &mut total, &buf[..n as usize])?;
            }
            if total != SIZE {
                return Err(error("incomplete download"));
            }
            return Ok(());
        }
    }
    Err(error("too many redirects"))
}

fn folded(path: &Path) -> PathBuf {
    let raw = path.as_os_str().to_string_lossy();
    PathBuf::from(raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_uppercase())
}

fn require_fixed_disk_path(path: &Path) -> Result<char, CaptureError> {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Err(error("local fixed drive path required"));
    };
    let letter = match prefix.kind() {
        Prefix::Disk(b) if b.is_ascii_alphabetic() => b.to_ascii_uppercase(),
        _ => return Err(error("local fixed drive path required")),
    };
    if components.next() != Some(Component::RootDir) {
        return Err(error("local fixed drive path required"));
    }
    for component in components {
        match component {
            Component::Normal(name) if !name.to_string_lossy().contains(':') => {}
            _ => return Err(error("unsafe path component")),
        }
    }
    let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: `root` is a NUL-terminated drive root with trailing backslash.
    if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED {
        return Err(error("fixed local drive required"));
    }
    Ok(char::from(letter))
}

fn final_path(file: &File) -> Result<PathBuf, CaptureError> {
    let mut buf = vec![0u16; 32768];
    // SAFETY: `file` is open and `buf` is writable for the synchronous call.
    let n = unsafe {
        GetFinalPathNameByHandleW(
            HANDLE(file.as_raw_handle()),
            buf.as_mut_ptr(),
            buf.len() as u32,
            FILE_NAME_NORMALIZED,
        )
    } as usize;
    if n == 0 || n >= buf.len() {
        return Err(error("cannot resolve final path"));
    }
    let raw = String::from_utf16(&buf[..n]).map_err(|_| error("invalid final path"))?;
    let stripped = raw
        .strip_prefix(r"\\?\")
        .ok_or_else(|| error("local fixed drive path required"))?;
    let resolved = PathBuf::from(stripped);
    require_fixed_disk_path(&resolved)?;
    Ok(resolved)
}

fn file_info(file: &File) -> Result<ByHandleFileInformation, CaptureError> {
    let mut info = ByHandleFileInformation::default();
    // SAFETY: `file` is open and `info` matches BY_HANDLE_FILE_INFORMATION.
    if unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) } == 0 {
        return Err(error("cannot inspect handle information"));
    }
    Ok(info)
}

fn windows_temp_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![std::env::temp_dir()];
    let mut buf = [0u16; 32768];
    // SAFETY: `buf` is writable with capacity `buf.len()` UTF-16 units.
    let n = unsafe { GetTempPathW(buf.len() as u32, buf.as_mut_ptr()) } as usize;
    if n > 0 && n < buf.len() {
        if let Ok(path) = String::from_utf16(&buf[..n]) {
            dirs.push(PathBuf::from(path));
        }
    }
    dirs
}

fn is_under_any_dir(candidate: &Path, roots: &[PathBuf]) -> bool {
    let candidate_folded = folded(candidate);
    roots.iter().any(|root| {
        let root_folded = folded(root);
        !root_folded.as_os_str().is_empty() && candidate_folded.starts_with(&root_folded)
    })
}

fn program_data_dir() -> Result<PathBuf, CaptureError> {
    // SAFETY: SHGetKnownFolderPath returns a CoTaskMem-allocated path freed immediately.
    let raw = unsafe {
        let ptr = SHGetKnownFolderPath(&FOLDERID_ProgramData, KF_FLAG_DEFAULT, None)
            .map_err(|_| error("ProgramData folder unavailable"))?;
        let text = ptr.to_string();
        CoTaskMemFree(Some(ptr.0.cast()));
        text.map_err(|_| error("invalid ProgramData path"))?
    };
    if raw.is_empty() {
        return Err(error("ProgramData folder unavailable"));
    }
    let path = PathBuf::from(raw);
    require_fixed_disk_path(&path)?;
    Ok(path)
}

/// Returns the Admin/SYSTEM-only staging root (`%ProgramData%\TailnetDesk\vdd-stage`).
/// Never resolves to or under `%TEMP%`.
fn vdd_stage_root() -> Result<PathBuf, CaptureError> {
    let root = program_data_dir()?
        .join(PROGRAM_DATA_SUBDIR)
        .join(STAGE_ROOT_SUBDIR);
    if is_under_any_dir(&root, &windows_temp_dirs()) {
        return Err(error(
            "staging directory must not be inside temporary folder",
        ));
    }
    Ok(root)
}

// Pin every directory on the path, not just the final file. Execution resolves
// the path again after Authenticode verification.
fn pin_directories(dir: &Path) -> Result<Vec<File>, CaptureError> {
    require_fixed_disk_path(dir)?;
    let mut components = dir.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Err(error("local staging directory required"));
    };
    if !matches!(prefix.kind(), Prefix::Disk(_)) || components.next() != Some(Component::RootDir) {
        return Err(error("local staging directory required"));
    }
    let mut path = PathBuf::from(prefix.as_os_str());
    path.push(r"\");
    let mut handles = Vec::new();
    for component in components {
        let Component::Normal(name) = component else {
            return Err(error("unsafe staging directory"));
        };
        path.push(name);
        handles.push(pin_directory(&path)?);
    }
    Ok(handles)
}

fn pin_directory(path: &Path) -> Result<File, CaptureError> {
    let directory = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | READ_CONTROL)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_| error("staging directory unavailable"))?;
    let info = file_info(&directory)?;
    if info.file_attributes & FILE_ATTRIBUTE_DIRECTORY == 0
        || info.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(error("unsafe staging directory"));
    }
    Ok(directory)
}

fn ensure_protected_dir(
    path: &Path,
    expected_parent: &Path,
    sddl: &str,
    allow_existing: bool,
) -> Result<File, CaptureError> {
    create_directory_with_sddl(path, sddl, allow_existing)?;
    let handle = pin_directory(path)?;
    let resolved = final_path(&handle)?;
    if resolved
        .parent()
        .is_none_or(|parent| folded(parent) != folded(expected_parent))
    {
        return Err(error("staging directory parent mismatch"));
    }
    verify_handle_admin_only_sd(&handle)?;
    Ok(handle)
}

fn ensure_protected_stage_root() -> Result<(PathBuf, Vec<File>), CaptureError> {
    let expected_root = vdd_stage_root()?;
    let program_data = expected_root
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| error("ProgramData folder unavailable"))?;
    let mut locks = pin_directories(program_data)?;
    let resolved_pd = locks
        .last()
        .map(final_path)
        .transpose()?
        .ok_or_else(|| error("ProgramData folder unavailable"))?;
    let sddl = protected_stage_sddl();

    let app_dir = resolved_pd.join(PROGRAM_DATA_SUBDIR);
    let app_lock = ensure_protected_dir(&app_dir, &resolved_pd, sddl, true)?;
    let resolved_app = final_path(&app_lock)?;
    locks.push(app_lock);

    let stage_root = resolved_app.join(STAGE_ROOT_SUBDIR);
    let stage_lock = ensure_protected_dir(&stage_root, &resolved_app, sddl, true)?;
    let resolved_stage = final_path(&stage_lock)?;
    if is_under_any_dir(&resolved_stage, &windows_temp_dirs()) {
        return Err(error(
            "staging directory must not be inside temporary folder",
        ));
    }
    locks.push(stage_lock);
    Ok((resolved_stage, locks))
}

/// Safely removes a directory tree without ever traversing reparse points.
fn remove_dir_tree_no_reparse(dir: &Path, depth: usize) {
    if depth > MAX_CLEANUP_DEPTH {
        return;
    }
    let Ok(handle) = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dir)
    else {
        return;
    };
    let Ok(info) = file_info(&handle) else {
        return;
    };
    if info.file_attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return;
    }
    if info.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        drop(handle);
        let _ = fs::remove_dir(dir);
        return;
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let attrs = meta.file_attributes();
            if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
                    let _ = fs::remove_dir(&path);
                } else {
                    let _ = fs::remove_file(&path);
                }
            } else if meta.is_dir() {
                remove_dir_tree_no_reparse(&path, depth + 1);
            } else {
                if attrs & FILE_ATTRIBUTE_READONLY != 0 {
                    let cleared = attrs & !FILE_ATTRIBUTE_READONLY;
                    let next = if cleared == 0 {
                        FILE_ATTRIBUTE_NORMAL
                    } else {
                        cleared
                    };
                    let wide = HSTRING::from(path.as_os_str());
                    // SAFETY: `wide` is NUL-terminated; `path` was verified not a reparse point.
                    unsafe {
                        let _ = SetFileAttributesW(wide.as_ptr(), next);
                    }
                }
                let _ = fs::remove_file(&path);
            }
        }
    }
    drop(handle);
    let _ = fs::remove_dir(dir);
}

struct Stage {
    path: PathBuf,
    child_temp: Option<(PathBuf, File)>,
    directories: Vec<File>,
}

impl Stage {
    fn create_protected(
        stage_root: &Path,
        mut directories: Vec<File>,
    ) -> Result<(Self, File), CaptureError> {
        let mut random = [0u8; 16];
        // SAFETY: System RNG with no caller-provided provider, fixed output slice.
        unsafe {
            BCryptGenRandom(None, &mut random, BCRYPT_USE_SYSTEM_PREFERRED_RNG).ok()?;
        }
        let stage_dir = stage_root.join(format!(
            "{STAGE_PREFIX}{:032x}",
            u128::from_le_bytes(random)
        ));
        let sddl = protected_stage_sddl();
        let stage_handle = ensure_protected_dir(&stage_dir, stage_root, sddl, false)?;
        let path = stage_dir.join(STAGE_FILE);
        let writer = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)
        {
            Ok(file) => file,
            Err(_) => {
                drop(stage_handle);
                let _ = fs::remove_dir(&stage_dir);
                return Err(error("staging file creation failed"));
            }
        };
        directories.push(stage_handle);
        Ok((
            Self {
                path,
                child_temp: None,
                directories,
            },
            writer,
        ))
    }

    #[cfg(test)]
    fn create_in_for_test(base_dir: &Path) -> Result<(Self, File), CaptureError> {
        let mut directories = pin_directories(base_dir)?;
        let mut random = [0u8; 16];
        // SAFETY: System RNG with no caller-provided provider, fixed output slice.
        unsafe {
            BCryptGenRandom(None, &mut random, BCRYPT_USE_SYSTEM_PREFERRED_RNG).ok()?;
        }
        let stage_dir = base_dir.join(format!(
            "{STAGE_PREFIX}{:032x}",
            u128::from_le_bytes(random)
        ));
        fs::create_dir(&stage_dir).map_err(|_| error("staging directory creation failed"))?;
        let stage_handle = pin_directory(&stage_dir).inspect_err(|_| {
            let _ = fs::remove_dir(&stage_dir);
        })?;
        let path = stage_dir.join(STAGE_FILE);
        let writer = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)
        {
            Ok(file) => file,
            Err(_) => {
                drop(stage_handle);
                let _ = fs::remove_dir(&stage_dir);
                return Err(error("staging file creation failed"));
            }
        };
        directories.push(stage_handle);
        Ok((
            Self {
                path,
                child_temp: None,
                directories,
            },
            writer,
        ))
    }

    fn create_protected_child_temp(&mut self) -> Result<PathBuf, CaptureError> {
        let stage_dir = self
            .path
            .parent()
            .ok_or_else(|| error("cannot inspect staging directory"))?;
        let tmp_dir = stage_dir.join(STAGE_TEMP_SUBDIR);
        let tmp_lock = ensure_protected_dir(&tmp_dir, stage_dir, protected_stage_sddl(), false)?;
        let resolved = final_path(&tmp_lock)?;
        self.child_temp = Some((resolved.clone(), tmp_lock));
        Ok(resolved)
    }

    fn check_contents(&self) -> Result<(), CaptureError> {
        let Some(parent) = self.path.parent() else {
            return Err(error("cannot inspect staging directory"));
        };
        let mut entries =
            fs::read_dir(parent).map_err(|_| error("cannot inspect staging directory"))?;
        if entries
            .next()
            .and_then(Result::ok)
            .map(|e| e.path())
            .as_ref()
            != Some(&self.path)
            || entries.next().is_some()
        {
            return Err(error("unexpected staging directory contents"));
        }
        Ok(())
    }

    fn lock(&self) -> Result<File, CaptureError> {
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&self.path)
            .map_err(|_| error("cannot secure downloaded file"))?;
        let info = file_info(&file)?;
        let size = (u64::from(info.file_size_high) << 32) | u64::from(info.file_size_low);
        if info.file_attributes & FILE_ATTRIBUTE_DIRECTORY != 0
            || info.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || info.number_of_links != 1
            || size != SIZE
        {
            return Err(error("invalid downloaded file"));
        }
        Ok(file)
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if let Some((tmp, lock)) = self.child_temp.take() {
            // Release the handle pinning `tmp` before removing the subtree.
            drop(lock);
            remove_dir_tree_no_reparse(&tmp, 0);
        }
        if fs::remove_file(&self.path).is_err() {
            tracing::warn!("VDD setup staging file cleanup failed");
        }
        self.directories.pop();
        if self
            .path
            .parent()
            .is_none_or(|dir| fs::remove_dir(dir).is_err())
        {
            tracing::warn!("VDD setup staging directory cleanup failed");
        }
    }
}

fn is_stage_name(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(STAGE_PREFIX))
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Deletes what earlier elevated installations left inside the verified protected `vdd-stage`
/// directory. Never called on `%TEMP%`. Returns false if an installer is still running.
fn remove_old_stages(dir: &Path) -> bool {
    let mut unused = true;
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let real = entry.metadata().is_ok_and(|meta| {
            meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
        });
        if !real || !is_stage_name(&entry.file_name()) {
            continue;
        }
        let stage_dir = entry.path();
        let file = stage_dir.join(STAGE_FILE);
        // Windows refuses write access to a program that runs, and to a download.
        let opened = OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&file);
        if opened.is_err_and(|e| e.raw_os_error() == Some(ERROR_SHARING_VIOLATION)) {
            unused = false;
            continue;
        }
        let tmp = stage_dir.join(STAGE_TEMP_SUBDIR);
        if tmp.exists() {
            remove_dir_tree_no_reparse(&tmp, 0);
        }
        if fs::symlink_metadata(&file)
            .is_ok_and(|meta| meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
        {
            let _ = fs::remove_file(&file);
        }
        let _ = fs::remove_dir(&stage_dir);
    }
    unused
}

static INSTALLING: AtomicBool = AtomicBool::new(false);

/// Held as long as an installer of this process may run.
struct Installing;

impl Installing {
    fn begin() -> Option<Self> {
        if INSTALLING.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(Self)
    }
}

impl Drop for Installing {
    fn drop(&mut self) {
        INSTALLING.store(false, Ordering::Release);
    }
}

/// Keeps `owned` until an installer that outlived the wait has ended.
fn release_after<T: Send + 'static>(ended: impl FnOnce() + Send + 'static, owned: T) {
    let spawned = thread::Builder::new()
        .name("vdd-setup-cleanup".into())
        .spawn(move || {
            ended();
            drop(owned);
        });
    if let Err(reason) = spawned {
        tracing::warn!(%reason, "VDD setup files stay until the next installation");
    }
}

fn check_hash(mut file: impl Read, expected: &str) -> Result<(), CaptureError> {
    let mut digest = Sha256::new();
    io::copy(&mut file, &mut digest).map_err(|_| error("cannot hash downloaded file"))?;
    if format!("{:x}", digest.finalize()) != expected {
        return Err(error("SHA-256 mismatch"));
    }
    Ok(())
}

fn verify_signature(file: &File, path: PCWSTR) -> Result<(), CaptureError> {
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: path,
        hFile: HANDLE(file.as_raw_handle()),
        ..Default::default()
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_WHOLECHAIN,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut info },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT,
        ..Default::default()
    };
    let mut policy = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: The locked file and all pointers live across both calls, including errors.
    let code = unsafe {
        let result = WinVerifyTrustEx(None, &mut policy, &mut data);
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrustEx(None, &mut policy, &mut data);
        result
    };
    if code != 0 {
        return Err(error("Authenticode verification failed"));
    }
    Ok(())
}

fn wait_for_installer(
    wait: impl FnOnce(u32) -> u32,
    exit_code: impl FnOnce() -> Option<u32>,
) -> Result<(), CaptureError> {
    let status = wait(INSTALLER_WAIT_MS);
    if status == WAIT_TIMEOUT.0 {
        return Err(CaptureError::VddInstallTimeout);
    }
    if status != WAIT_OBJECT_0.0 {
        return Err(error("installer completion unavailable"));
    }
    match exit_code() {
        Some(0) => Ok(()),
        Some(code) => Err(error(&format!("installer exited with code {code}"))),
        None => Err(error("installer exit code unavailable")),
    }
}

fn wait_for_elevated_helper(
    wait: impl FnOnce(u32) -> u32,
    exit_code: impl FnOnce() -> Option<u32>,
) -> Result<(), CaptureError> {
    let status = wait(ELEVATED_HELPER_WAIT_MS);
    if status == WAIT_TIMEOUT.0 {
        return Err(CaptureError::VddInstallTimeout);
    }
    if status != WAIT_OBJECT_0.0 {
        return Err(error("elevated helper completion unavailable"));
    }
    match exit_code() {
        Some(code) if code == VDD_EXIT_OK as u32 => Ok(()),
        Some(code) if code == VDD_EXIT_TIMEOUT as u32 => Err(CaptureError::VddInstallTimeout),
        Some(code) if code == VDD_EXIT_NOT_ELEVATED as u32 => {
            Err(error("administrator elevation required"))
        }
        Some(code) => Err(error(&format!("installer exited with code {code}"))),
        None => Err(error("elevated helper exit code unavailable")),
    }
}

fn system_directory_path() -> Result<PathBuf, CaptureError> {
    let mut buf = [0u16; 32768];
    // SAFETY: The length is in UTF-16 units. Reject failures and truncation.
    let n = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
    if n == 0 || n >= buf.len() {
        return Err(error("system directory unavailable"));
    }
    let raw = String::from_utf16(&buf[..n]).map_err(|_| error("system directory unavailable"))?;
    Ok(PathBuf::from(raw))
}

fn system_directory() -> Result<HSTRING, CaptureError> {
    Ok(HSTRING::from(system_directory_path()?.as_os_str()))
}

fn is_stripped_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "TEMP"
            | "TMP"
            | "PATH"
            | "DOTNET_STARTUP_HOOKS"
            | "COR_ENABLE_PROFILING"
            | "CORECLR_ENABLE_PROFILING"
            | "COR_PROFILER"
            | "COR_PROFILER_PATH"
            | "COR_PROFILER_PATH_32"
            | "COR_PROFILER_PATH_64"
            | "CORECLR_PROFILER"
            | "CORECLR_PROFILER_PATH"
            | "CORECLR_PROFILER_PATH_32"
            | "CORECLR_PROFILER_PATH_64"
            | "NODE_OPTIONS"
    ) || upper.starts_with("COMPLUS_")
        || upper.starts_with("WEBVIEW2_")
        || upper.starts_with("PYTHON")
}

/// Builds a double-NUL-terminated UTF-16 environment block for `CreateProcessW` that pins
/// `TEMP`/`TMP` to the Admin/SYSTEM-only stage temp folder, resets `PATH` to Windows system
/// directories, and strips runtime profiler/hook overrides.
fn build_sanitized_env_block(
    base: impl IntoIterator<Item = (OsString, OsString)>,
    stage_tmp: &Path,
    system32: &Path,
) -> Vec<u16> {
    let mut entries: Vec<(OsString, OsString)> = base
        .into_iter()
        .filter(|(k, v)| {
            let Some(ks) = k.to_str() else {
                return false;
            };
            !ks.is_empty()
                && !ks.contains(['=', '\0'])
                && !v.encode_wide().any(|u| u == 0)
                && !is_stripped_env_key(ks)
        })
        .collect();

    let safe_path = if let Some(win_dir) = system32.parent() {
        format!(
            "{};{};{};{}",
            system32.display(),
            win_dir.display(),
            system32.join("Wbem").display(),
            system32.join(r"WindowsPowerShell\v1.0").display()
        )
    } else {
        system32.display().to_string()
    };

    entries.push((OsString::from("PATH"), OsString::from(safe_path)));
    entries.push((OsString::from("TEMP"), stage_tmp.as_os_str().to_owned()));
    entries.push((OsString::from("TMP"), stage_tmp.as_os_str().to_owned()));
    entries.sort_by(|a, b| {
        a.0.to_string_lossy()
            .to_ascii_uppercase()
            .cmp(&b.0.to_string_lossy().to_ascii_uppercase())
    });

    let mut block = Vec::new();
    for (k, v) in entries {
        block.extend(k.encode_wide());
        block.push(u16::from(b'='));
        block.extend(v.encode_wide());
        block.push(0);
    }
    block.push(0);
    block
}

fn run_elevated_setup(setup_exe: &Path, stage_tmp: &Path) -> Result<OwnedHandle, CaptureError> {
    let sys32 = system_directory_path()?;
    let app = HSTRING::from(setup_exe.as_os_str());
    let mut cmdline: Vec<u16> = format!("\"{}\"", setup_exe.display())
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let cwd = HSTRING::from(sys32.as_os_str());
    let env_block = build_sanitized_env_block(std::env::vars_os(), stage_tmp, &sys32);

    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: SW_SHOWNORMAL.0 as u16,
        ..Default::default()
    };
    let mut proc_info = PROCESS_INFORMATION::default();

    // SAFETY: All string, command-line, and UTF-16 environment buffers remain live across
    // `CreateProcessW`. On success, both returned handles are owned and `hThread` is closed immediately.
    unsafe {
        CreateProcessW(
            PCWSTR(app.as_ptr()),
            PWSTR(cmdline.as_mut_ptr()),
            None,
            None,
            false,
            CREATE_UNICODE_ENVIRONMENT,
            Some(env_block.as_ptr().cast()),
            PCWSTR(cwd.as_ptr()),
            &startup,
            &mut proc_info,
        )
        .map_err(|err| error(&format!("launch failed ({err})")))?;
        if !proc_info.hThread.is_invalid() {
            let _ = CloseHandle(proc_info.hThread);
        }
        if proc_info.hProcess.is_invalid() {
            return Err(error("installer handle unavailable"));
        }
        Ok(OwnedHandle::from_raw_handle(proc_info.hProcess.0))
    }
}

struct PinnedElevationExe {
    path: PathBuf,
    _handles: Vec<File>,
}

fn verify_trusted_elevation_exe(
    exe: &Path,
    require_trusted_acl: bool,
) -> Result<PinnedElevationExe, CaptureError> {
    require_fixed_disk_path(exe)?;
    if is_under_any_dir(exe, &windows_temp_dirs()) {
        return Err(error("refusing elevated launch from temporary directory"));
    }
    let parent = exe
        .parent()
        .ok_or_else(|| error("executable parent directory unavailable"))?;
    let mut handles = pin_directories(parent)?;
    let parent_handle = handles
        .last()
        .ok_or_else(|| error("executable parent directory unavailable"))?;
    let resolved_parent = final_path(parent_handle)?;

    let file = OpenOptions::new()
        .access_mode(FILE_READ_DATA | FILE_READ_ATTRIBUTES | READ_CONTROL)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(exe)
        .map_err(|_| error("executable unavailable for elevation"))?;
    let info = file_info(&file)?;
    if info.file_attributes & FILE_ATTRIBUTE_DIRECTORY != 0
        || info.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || info.number_of_links != 1
    {
        return Err(error("invalid or linked executable"));
    }
    let resolved_exe = final_path(&file)?;
    if is_under_any_dir(&resolved_exe, &windows_temp_dirs()) {
        return Err(error("refusing elevated launch from temporary directory"));
    }
    if resolved_exe
        .parent()
        .is_none_or(|p| folded(p) != folded(&resolved_parent))
    {
        return Err(error("executable location changed"));
    }
    if require_trusted_acl {
        verify_handle_trusted_exe_sd(parent_handle, true)?;
        verify_handle_trusted_exe_sd(&file, false)?;
    }
    handles.push(file);
    Ok(PinnedElevationExe {
        path: resolved_exe,
        _handles: handles,
    })
}

fn launch_elevated_self(exe: &Path) -> Result<OwnedHandle, CaptureError> {
    let exe_owned = exe.to_path_buf();
    let directory = system_directory()?;
    // Run ShellExecuteExW on a fresh STA thread so COM apartment state never clashes
    // with Tokio blocking threads.
    let joined = thread::Builder::new()
        .name("vdd-uac-elevate".into())
        .spawn(move || {
            let file_w = HSTRING::from(exe_owned.as_os_str());
            let params_w = HSTRING::from(VDD_INSTALL_ARG);
            let mut info = ShellExecuteInfo {
                size: size_of::<ShellExecuteInfo>() as u32,
                mask: SEE_MASK_NOASYNC | SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI,
                verb: w!("runas").0,
                file: file_w.as_ptr(),
                parameters: params_w.as_ptr(),
                directory: directory.as_ptr(),
                show: SW_HIDE.0,
                ..Default::default()
            };
            // SAFETY: Fresh STA apartment; all buffers remain valid through ShellExecuteExW.
            unsafe {
                let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
                let needs_uninit = if hr == RPC_E_CHANGED_MODE {
                    false
                } else {
                    hr.ok().map_err(|_| error("COM initialization failed"))?;
                    true
                };
                let launched = ShellExecuteExW(&mut info);
                let status = io::Error::last_os_error();
                if needs_uninit {
                    CoUninitialize();
                }
                if launched == 0 {
                    if status.raw_os_error() == Some(ERROR_CANCELLED.0 as i32) {
                        return Err(error("elevation cancelled by user"));
                    }
                    return Err(error(&format!("launch cancelled or failed ({status})")));
                }
                if info.process.is_invalid() {
                    return Err(error("elevated helper handle unavailable"));
                }
                Ok(OwnedHandle::from_raw_handle(info.process.0))
            }
        })
        .map_err(|_| error("failed to start elevation thread"))?
        .join();
    joined.unwrap_or_else(|_| Err(error("elevation thread failed")))
}

fn wait(process: &OwnedHandle, ms: u32) -> u32 {
    // SAFETY: The borrowed process handle stays open during the call.
    unsafe { WaitForSingleObject(HANDLE(process.as_raw_handle()), ms) }.0
}

fn exit_code(process: &OwnedHandle) -> Option<u32> {
    let mut exit = 0;
    // SAFETY: The borrowed process handle stays open and the output is a valid u32.
    unsafe { GetExitCodeProcess(HANDLE(process.as_raw_handle()), &mut exit) }
        .ok()
        .map(|()| exit)
}

/// Runs the pinned x64 vendor installer inside an Admin/SYSTEM-only staging directory under
/// `%ProgramData%\TailnetDesk\vdd-stage`. Refuses to run unless the process is already elevated.
pub fn install_mtt_vdd_elevated() -> Result<VirtualDisplayStatus, CaptureError> {
    if !cfg!(target_arch = "x86_64") {
        return Err(error("installer requires x64"));
    }
    if !is_process_elevated() {
        return Err(error("administrator elevation required"));
    }
    // Two installers at once could damage the display driver.
    let installing = Installing::begin().ok_or(CaptureError::VddInstallTimeout)?;
    let (stage_root, parent_locks) = ensure_protected_stage_root()?;
    if !remove_old_stages(&stage_root) {
        return Err(CaptureError::VddInstallTimeout);
    }
    let (mut stage, mut writer) = Stage::create_protected(&stage_root, parent_locks)?;
    let result = download(&mut writer);
    drop(writer);
    result?;
    // Hash the exact, read-locked file that WinTrust and CreateProcessW will use.
    // Deny write and delete sharing throughout launch and the bounded wait.
    let mut file = stage.lock()?;
    check_hash(&file, SHA256)?;
    file.rewind()
        .map_err(|_| error("cannot read downloaded file"))?;
    let wide = HSTRING::from(stage.path.as_os_str());
    let path = PCWSTR(wide.as_ptr());
    verify_signature(&file, path)?;
    stage.check_contents()?;
    let child_tmp = stage.create_protected_child_temp()?;
    let process = run_elevated_setup(&stage.path, &child_tmp)?;
    let result = wait_for_installer(|ms| wait(&process, ms), || exit_code(&process));
    if matches!(result, Err(CaptureError::VddInstallTimeout)) {
        // Do not kill an elevated installer that may be updating the active display
        // driver. Its files can only go once it has ended.
        let ended = move || {
            wait(&process, INFINITE);
        };
        release_after(ended, (file, stage, installing));
        return Err(CaptureError::VddInstallTimeout);
    }
    result?;
    drop(file);
    drop(stage);
    Ok(probe_display_inventory())
}

/// Elevates the verified installed `exe` with `--install-vdd` when not yet elevated, or runs
/// [`install_mtt_vdd_elevated`] directly when already elevated. Never stages or launches from `%TEMP%`.
pub fn install_mtt_vdd_via_elevated_helper(
    exe: &Path,
) -> Result<VirtualDisplayStatus, CaptureError> {
    if !cfg!(target_arch = "x86_64") {
        return Err(error("installer requires x64"));
    }
    if is_process_elevated() {
        return install_mtt_vdd_elevated();
    }
    // Validate and pin the target executable before acquiring the global installation guard so
    // untrusted/invalid paths fail fast even while another installation is in flight.
    let pinned = verify_trusted_elevation_exe(exe, true)?;
    let installing = Installing::begin().ok_or(CaptureError::VddInstallTimeout)?;
    let process = match launch_elevated_self(&pinned.path) {
        Ok(process) => process,
        Err(err) => {
            drop(pinned);
            return Err(err);
        }
    };
    let result = wait_for_elevated_helper(|ms| wait(&process, ms), || exit_code(&process));
    if matches!(result, Err(CaptureError::VddInstallTimeout)) {
        let ended = move || {
            wait(&process, INFINITE);
        };
        release_after(ended, (pinned, installing));
        return Err(CaptureError::VddInstallTimeout);
    }
    drop(pinned);
    result?;
    Ok(probe_display_inventory())
}

/// Direct entry point requiring elevation; refuses non-elevated execution so `%TEMP%` is never used.
pub fn install_mtt_vdd() -> Result<VirtualDisplayStatus, CaptureError> {
    install_mtt_vdd_elevated()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes unit tests that acquire the process-global `INSTALLING` flag.
    static INSTALLING_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct TestRoot(PathBuf);
    impl TestRoot {
        fn new(label: &str) -> Self {
            let mut random = [0u8; 8];
            // SAFETY: System RNG with fixed slice.
            unsafe {
                BCryptGenRandom(None, &mut random, BCRYPT_USE_SYSTEM_PREFERRED_RNG)
                    .ok()
                    .unwrap();
            }
            let dir = std::env::temp_dir().join(format!(
                "tnd-vdd-test-{label}-{:016x}",
                u64::from_le_bytes(random)
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TestRoot {
        fn drop(&mut self) {
            remove_dir_tree_no_reparse(&self.0, 0);
        }
    }

    #[test]
    fn staging_root_is_under_program_data_and_never_in_temp() {
        let root = vdd_stage_root().unwrap();
        let pd = program_data_dir().unwrap();
        assert_eq!(root, pd.join(PROGRAM_DATA_SUBDIR).join(STAGE_ROOT_SUBDIR));
        assert!(!is_under_any_dir(&root, &windows_temp_dirs()));
        assert!(is_under_any_dir(
            &std::env::temp_dir().join("TailnetDesk-VDD-test"),
            &windows_temp_dirs()
        ));
    }

    #[test]
    fn protected_stage_sddl_enforces_admin_and_system_only_protected_dacl() {
        for valid in [
            PROTECTED_STAGE_SDDL_ADMIN,
            PROTECTED_STAGE_SDDL_SYSTEM,
            "O:SYG:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
        ] {
            let sd = OwnedSd::from_sddl(valid).unwrap();
            assert!(
                validate_admin_only_sd(sd.0).is_ok(),
                "expected valid SDDL to pass: {valid}"
            );
        }

        for invalid in [
            // Missing protected flag (`D:` instead of `D:P`)
            "O:BAG:BAD:(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)",
            // NULL DACL
            "O:BAG:BAD:NO_ACCESS_CONTROL",
            // Users read access must be rejected on stage dir
            "O:BAG:BAD:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)(A;OICI;GR;;;BU)",
            // Everyone access
            "O:BAG:BAD:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)(A;OICI;GA;;;WD)",
            // Authenticated Users
            "O:BAG:BAD:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)(A;OICI;GX;;;AU)",
            // Creator Owner
            "O:BAG:BAD:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)(A;OICIIO;GA;;;CO)",
            // Non-admin owner
            "O:BUG:BUD:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)",
        ] {
            let sd = OwnedSd::from_sddl(invalid).unwrap();
            assert!(
                validate_admin_only_sd(sd.0).is_err(),
                "expected insecure SDDL to be rejected: {invalid}"
            );
        }
    }

    #[test]
    fn trusted_exe_sd_accepts_program_files_and_rejects_user_writable_dirs() {
        // Real Windows Program Files directory ACL (Users RX + Inherit-Only CreatorOwner).
        let pf_dir = "O:S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464\
                      D:(A;OICI;FA;;;S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464)\
                      (A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)(A;OICIIO;GA;;;CO)";
        let sd = OwnedSd::from_sddl(pf_dir).unwrap();
        assert!(validate_trusted_exe_sd(sd.0, true).is_ok());

        // File in Program Files (no CO IO ACE on file itself).
        let pf_file = "O:BAD:(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x1200a9;;;BU)";
        let sd_file = OwnedSd::from_sddl(pf_file).unwrap();
        assert!(validate_trusted_exe_sd(sd_file.0, false).is_ok());

        // Non-admin write / delete / WRITE_DAC or untrusted owner must be rejected.
        for bad in [
            "O:BAD:(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1201bf;;;BU)",
            "O:BAD:(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;WD;;;AU)",
            "O:BAD:(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;GW;;;WD)",
            "O:BUD:(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
            "O:BAD:NO_ACCESS_CONTROL",
        ] {
            let sd = OwnedSd::from_sddl(bad).unwrap();
            assert!(
                validate_trusted_exe_sd(sd.0, true).is_err(),
                "expected untrusted exe SD to fail: {bad}"
            );
        }
    }

    #[test]
    fn create_directory_with_sddl_round_trips_protected_dacl_on_ntfs() {
        // Test the actual CreateDirectoryW + GetSecurityInfo + GetSecurityDescriptorControl path
        // on NTFS using a protected DACL for the test sandbox directory.
        let root = TestRoot::new("sddl-ntfs");
        let target = root.0.join("protected-sub");
        // Built-in Administrators + Interactive/Users test? Use current user via `PS` isn't
        // universally available; `D:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)(A;OICI;GA;;;AU)` succeeds
        // unprivileged, sets SE_DACL_PROTECTED on NTFS, and must be REJECTED by validate_admin_only_sd
        // because AU is non-admin (proving GetSecurityInfo reads real NTFS ACEs!).
        create_directory_with_sddl(
            &target,
            "D:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)(A;OICI;GA;;;AU)",
            false,
        )
        .unwrap();
        let handle = pin_directory(&target).unwrap();
        let sd = OwnedSd::from_handle(HANDLE(handle.as_raw_handle())).unwrap();
        let mut control = 0u16;
        let mut revision = 0u32;
        // SAFETY: `sd.0` is live.
        unsafe {
            GetSecurityDescriptorControl(sd.0, &mut control, &mut revision).unwrap();
        }
        assert_ne!(
            control & SE_DACL_PROTECTED.0,
            0,
            "NTFS directory must preserve SE_DACL_PROTECTED"
        );
        // Must reject because AU + non-admin owner are present.
        assert!(validate_admin_only_sd(sd.0).is_err());
    }

    #[test]
    fn non_elevated_path_refuses_direct_install_and_temp_elevation_targets() {
        // Refuses any elevation target inside %TEMP%, even when ACL check is relaxed.
        let root = TestRoot::new("temp-exe");
        let fake_exe = root.0.join("tailnet-desk.exe");
        fs::write(&fake_exe, b"MZ").unwrap();
        let err = verify_trusted_elevation_exe(&fake_exe, false)
            .err()
            .unwrap();
        assert!(err.to_string().contains("temporary directory"));

        // Non-elevated process calling install_mtt_vdd() / install_mtt_vdd_elevated()
        // fails closed immediately without touching %TEMP%.
        if !is_process_elevated() {
            let err = install_mtt_vdd().unwrap_err();
            assert!(err.to_string().contains("administrator elevation required"));
            let err2 = install_mtt_vdd_via_elevated_helper(&fake_exe).unwrap_err();
            assert!(err2.to_string().contains("temporary directory"));
        }
    }

    #[test]
    fn elevated_helper_rejects_temp_exe_even_while_installation_is_active() {
        let _lock = INSTALLING_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let root = TestRoot::new("temp-while-installing");
        let fake_exe = root.0.join("tailnet-desk.exe");
        fs::write(&fake_exe, b"MZ").unwrap();

        let _installing = Installing::begin().unwrap();
        assert!(Installing::begin().is_none());

        if !is_process_elevated() {
            let err = install_mtt_vdd_via_elevated_helper(&fake_exe).unwrap_err();
            assert!(
                err.to_string().contains("temporary directory"),
                "expected temporary directory error while Installing is held, got: {err}"
            );
            // Rejected validation must not clear the in-flight installation guard.
            assert!(Installing::begin().is_none());
        }
    }

    #[test]
    fn sanitized_env_block_pins_temp_and_path_and_strips_injection_vars() {
        let base = vec![
            (
                OsString::from("TEMP"),
                OsString::from(r"C:\Users\alice\Temp"),
            ),
            (OsString::from("tmp"), OsString::from(r"C:\Users\alice\Tmp")),
            (
                OsString::from("PATH"),
                OsString::from(r"C:\evil;C:\Windows"),
            ),
            (
                OsString::from("DOTNET_STARTUP_HOOKS"),
                OsString::from(r"C:\evil.dll"),
            ),
            (OsString::from("COR_ENABLE_PROFILING"), OsString::from("1")),
            (
                OsString::from("WEBVIEW2_BROWSER_EXECUTABLE_FOLDER"),
                OsString::from(r"C:\evil"),
            ),
            (OsString::from("SYSTEMROOT"), OsString::from(r"C:\Windows")),
        ];
        let stage_tmp = Path::new(r"C:\ProgramData\TailnetDesk\vdd-stage\TailnetDesk-VDD-0\tmp");
        let sys32 = Path::new(r"C:\Windows\System32");
        let block = build_sanitized_env_block(base, stage_tmp, sys32);
        assert!(block.ends_with(&[0, 0]));
        let decoded = String::from_utf16(&block[..block.len() - 2]).unwrap();
        let vars: Vec<&str> = decoded.split('\0').collect();
        assert!(vars.contains(&r"TEMP=C:\ProgramData\TailnetDesk\vdd-stage\TailnetDesk-VDD-0\tmp"));
        assert!(vars.contains(&r"TMP=C:\ProgramData\TailnetDesk\vdd-stage\TailnetDesk-VDD-0\tmp"));
        assert!(vars.contains(&r"SYSTEMROOT=C:\Windows"));
        assert!(vars
            .iter()
            .any(|v| v.starts_with(r"PATH=C:\Windows\System32;C:\Windows;")));
        assert!(!vars
            .iter()
            .any(|v| v.contains("alice") || v.contains("evil")));
    }

    #[test]
    fn installer_timeout_and_wait_failure_never_query_an_active_process() {
        let err = wait_for_installer(
            |ms| {
                assert_eq!(ms, 600_000);
                WAIT_TIMEOUT.0
            },
            || panic!("unexpected exit query"),
        )
        .unwrap_err();
        assert!(matches!(err, CaptureError::VddInstallTimeout));
        assert_eq!(
            err.to_string(),
            "[td:vdd.installTimeout] Installer is still running after 10 minutes"
        );
        let failed = wait_for_installer(
            |_| windows::Win32::Foundation::WAIT_FAILED.0,
            || panic!("unexpected exit query"),
        )
        .unwrap_err();
        assert!(failed.to_string().contains("completion unavailable"));
        assert!(!failed.to_string().contains("[td:vdd.installTimeout]"));
    }

    #[test]
    fn elevated_helper_exit_codes_map_cleanly() {
        assert!(wait_for_elevated_helper(|_| WAIT_OBJECT_0.0, || Some(VDD_EXIT_OK as u32)).is_ok());
        assert!(matches!(
            wait_for_elevated_helper(|_| WAIT_OBJECT_0.0, || Some(VDD_EXIT_TIMEOUT as u32)),
            Err(CaptureError::VddInstallTimeout)
        ));
        assert!(wait_for_elevated_helper(
            |_| WAIT_OBJECT_0.0,
            || Some(VDD_EXIT_NOT_ELEVATED as u32)
        )
        .unwrap_err()
        .to_string()
        .contains("administrator elevation required"));
        assert!(
            wait_for_elevated_helper(|_| WAIT_OBJECT_0.0, || Some(VDD_EXIT_FAILED as u32)).is_err()
        );
        assert!(matches!(
            wait_for_elevated_helper(|_| WAIT_TIMEOUT.0, || panic!("unexpected exit query")),
            Err(CaptureError::VddInstallTimeout)
        ));
    }

    #[test]
    fn only_a_signaled_installer_with_zero_exit_code_succeeds() {
        for code in [None, Some(1), Some(0)] {
            assert_eq!(
                wait_for_installer(|_| WAIT_OBJECT_0.0, || code).is_ok(),
                code == Some(0)
            );
        }
    }

    #[test]
    fn a_second_installation_waits_for_the_end_of_the_first() {
        let _lock = INSTALLING_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let root = TestRoot::new("second-wait");
        let installing = Installing::begin().unwrap();
        assert!(Installing::begin().is_none());
        let (stage, writer) = Stage::create_in_for_test(&root.0).unwrap();
        let stage_dir = stage.path.parent().unwrap().to_owned();
        let (end, ended) = std::sync::mpsc::channel::<()>();
        // The wait is over, but the installer still runs.
        release_after(
            move || {
                let _ = ended.recv();
            },
            (writer, stage, installing),
        );
        assert!(Installing::begin().is_none() && stage_dir.exists());
        drop(end);
        let limit = Instant::now() + Duration::from_secs(20);
        while Installing::begin().is_none() {
            assert!(Instant::now() < limit, "never released");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!stage_dir.exists());
    }

    #[test]
    fn old_stages_are_removed_including_tmp_unless_an_installer_still_uses_them() {
        let root = TestRoot::new("old-stages");
        let stage = |id: char| {
            let dir = root
                .0
                .join(format!("{STAGE_PREFIX}{}", id.to_string().repeat(32)));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join(STAGE_FILE), b"x").unwrap();
            let tmp = dir.join(STAGE_TEMP_SUBDIR);
            fs::create_dir(&tmp).unwrap();
            fs::write(tmp.join("extracted.tmp"), b"payload").unwrap();
            dir
        };
        let (old, used) = (stage('a'), stage('b'));
        let other = root.0.join(format!("{STAGE_PREFIX}notes"));
        fs::create_dir(&other).unwrap();
        let running = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(used.join(STAGE_FILE))
            .unwrap();
        assert!(!remove_old_stages(&root.0));
        assert!(!old.exists() && used.join(STAGE_FILE).exists());
        drop(running);
        assert!(remove_old_stages(&root.0));
        assert!(!used.exists() && other.exists());
        // This is how Windows answers for a program that runs.
        let this = std::env::current_exe().unwrap();
        let refused = OpenOptions::new().write(true).open(this).unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(ERROR_SHARING_VIOLATION));
    }

    #[test]
    fn redirects_require_a_pinned_https_origin() {
        assert_eq!(endpoint(URL).unwrap().0, "github.com");
        let cdn = "https://release-assets.githubusercontent.com/file?sig=abc%2Fdef";
        assert_eq!(endpoint(cdn).unwrap().1, "/file?sig=abc%2Fdef");
        for invalid in [
            "http://github.com/path",
            "https://github.com.invalid/path",
            "https://user@github.com/path",
            "https://github.com:8080/path",
            "https://github.com//path",
            "https://github.com/path\0",
            "https://github.com/path#fragment",
            "https://github.com/path\r\nHost: example.com",
            "https://github.com/path\\more",
            "/path",
        ] {
            assert!(endpoint(invalid).is_err());
        }
    }

    #[test]
    fn oversized_chunk_is_rejected_before_writing() {
        let mut total = SIZE - 2;
        let mut bytes = Vec::new();
        assert!(append(&mut bytes, &mut total, b"abc").is_err());
        assert!(bytes.is_empty());
        append(&mut bytes, &mut total, b"ab").unwrap();
        assert_eq!(total, SIZE);
        assert!(append(&mut bytes, &mut total, b"c").is_err());
        assert_eq!(bytes, b"ab");
    }

    #[test]
    fn hash_is_checked_on_the_actual_content() {
        let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        check_hash(&b"abc"[..], hash).unwrap();
        assert!(check_hash(&b"abb"[..], hash).is_err());
        assert!(check_hash(&b"abc"[..], SHA256).is_err());
    }

    #[test]
    fn staging_refuses_unc_device_and_relative_paths() {
        for path in [
            r"\\server\temp",
            r"\\?\C:\temp",
            r"C:temp",
            r".\temp",
            r"C:\a:stream\dir",
        ] {
            assert!(pin_directories(path.as_ref()).is_err());
        }
    }

    #[test]
    fn reparse_point_directory_is_rejected() {
        let root = TestRoot::new("reparse");
        let target = root.0.join("real");
        let junction = root.0.join("link");
        fs::create_dir(&target).unwrap();
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                junction.to_str().unwrap(),
                target.to_str().unwrap(),
            ])
            .output();
        if status.is_ok_and(|out| out.status.success()) {
            assert!(pin_directories(&junction).is_err());
            let _ = fs::remove_dir(&junction);
        }
    }

    #[test]
    fn isolated_stage_rejects_siblings_and_uses_system_working_directory() {
        let root = TestRoot::new("isolated");
        let (a, writer) = Stage::create_in_for_test(&root.0).unwrap();
        let (b, other) = Stage::create_in_for_test(&root.0).unwrap();
        let stage = a.path.parent().unwrap().to_owned();
        assert_eq!(stage.parent().unwrap(), root.0);
        assert_ne!(stage, b.path.parent().unwrap());
        assert!(system_directory()
            .unwrap()
            .to_string_lossy()
            .to_lowercase()
            .ends_with(r"\system32"));
        a.check_contents().unwrap();
        let sibling = stage.join("unexpected.dll");
        fs::write(&sibling, []).unwrap();
        assert!(a.check_contents().is_err());
        fs::remove_file(sibling).unwrap();
        drop((writer, other, a, b));
        assert!(!stage.exists());
    }

    #[test]
    fn staging_file_is_exclusive_and_cleaned_after_failure() {
        let root = TestRoot::new("exclusive");
        let (stage, writer) = Stage::create_in_for_test(&root.0).unwrap();
        let path = stage.path.clone();
        assert!(OpenOptions::new().write(true).open(&path).is_err());
        drop(writer);
        assert!(stage.lock().is_err());
        drop(stage);
        assert!(!path.exists());
    }

    #[test]
    #[ignore = "Downloads the pinned 111 MB release and checks Authenticode without launching it"]
    fn release_verifies_without_launching() {
        let root = TestRoot::new("release-verify");
        let (stage, mut writer) = Stage::create_in_for_test(&root.0).unwrap();
        let path = stage.path.clone();
        let result = download(&mut writer);
        drop(writer);
        result.unwrap();
        let mut file = stage.lock().unwrap();
        assert!(OpenOptions::new().write(true).open(&path).is_err());
        check_hash(&file, SHA256).unwrap();
        file.rewind().unwrap();
        let wide = HSTRING::from(path.as_os_str());
        verify_signature(&file, PCWSTR(wide.as_ptr())).unwrap();
        drop(file);
        drop(stage);
        assert!(!path.exists());
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn win32_structures_match_windows_x64_abi() {
        assert_eq!(size_of::<ShellExecuteInfo>(), 112);
        assert_eq!(std::mem::offset_of!(ShellExecuteInfo, process), 104);
        assert_eq!(size_of::<ByHandleFileInformation>(), 52);
        assert_eq!(
            std::mem::offset_of!(ByHandleFileInformation, number_of_links),
            40
        );
    }
}
