//! Administrator UAC policy and SYSTEM-scoped host storage under `%ProgramData%\TailnetDesk`.
use super::{desktop::is_elevated_admin_or_system, ServiceError};
mod remember;
pub(crate) mod watch;
pub use remember::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    net::Ipv4Addr,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tailnet_desk_protocol::ServiceHostOptions;
use tailnet_desk_tailnet::{fingerprint_from_der, PinCredential, TlsIdentity};
use windows::{
    core::{w, HSTRING, PCWSTR},
    Win32::{
        Foundation::{
            LocalFree, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND,
            GENERIC_WRITE, HANDLE, HLOCAL,
        },
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
                SetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            Cryptography::{
                CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
            },
            GetSecurityDescriptorDacl, GetSecurityDescriptorOwner, IsWellKnownSid,
            WinBuiltinAdministratorsSid, WinLocalSystemSid, ACL, DACL_SECURITY_INFORMATION,
            OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            PSID, SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            CreateDirectoryW, FileDispositionInfo, FileRenameInfo, GetFileAttributesW,
            GetFileInformationByHandle, SetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
            DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY,
            FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_SHARE_READ, FILE_SHARE_WRITE,
            INVALID_FILE_ATTRIBUTES, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
        },
        System::{
            Com::CoTaskMemFree,
            Registry::{
                RegCloseKey, RegCreateKeyExW, RegGetValueW, RegSetValueExW, HKEY,
                HKEY_LOCAL_MACHINE, KEY_SET_VALUE, KEY_WOW64_64KEY, REG_DWORD,
                REG_OPTION_NON_VOLATILE, RRF_RT_REG_DWORD, RRF_SUBKEY_WOW6464KEY,
            },
        },
        UI::Shell::{FOLDERID_ProgramData, SHGetKnownFolderPath, KF_FLAG_DEFAULT},
    },
};
use zeroize::{Zeroize, Zeroizing};

pub const SYSTEM_DIR_SDDL: &str = "O:SYG:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
const INSTALL_STATE_SUBKEY: PCWSTR = w!(r"SOFTWARE\TailnetDesk\InstallState");
const ALLOW_UAC_VALUE: PCWSTR = w!("AllowUacControl");

const HOST_KEY_FILE: &str = "host_key.dpapi";
const PIN_FILE: &str = "pin.json";
const CONFIG_FILE: &str = "host_config.json";
const DIAG_LOG_FILE: &str = "diag.log";
const MAX_DIAG_LOG_BYTES: u64 = 64 * 1024;
const KEEP_DIAG_LOG_BYTES: usize = 32 * 1024;
static DIAG_LOG_LOCK: Mutex<()> = Mutex::new(());

pub fn default_host_options() -> ServiceHostOptions {
    ServiceHostOptions {
        share_clipboard_to_viewer: true,
        auto_create_vdd_on_headless: false,
        allow_remote_vdd_control: false,
        cleanup_temp_vdd_on_disconnect: false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_host_options")]
    pub options: ServiceHostOptions,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            options: default_host_options(),
        }
    }
}

pub(crate) fn resolve_uac_policy(
    reg_value: Option<u32>,
    sas_fallback: impl FnOnce() -> bool,
) -> bool {
    match reg_value {
        Some(1) => true,
        Some(_) => false,
        None => sas_fallback(),
    }
}

fn legacy_consent(present: Option<u32>, prior: Option<u32>, sas: Option<u32>) -> bool {
    matches!(present, Some(0 | 1)) && matches!(prior, Some(0 | 2)) && prior.map(|v| v | 1) == sas
}

// Only a missing value permits migration. Deny malformed values and read failures.
fn read_policy_dword(key: PCWSTR, name: PCWSTR) -> Result<Option<u32>, ()> {
    let mut value = 0u32;
    let mut bytes = size_of_val(&value) as u32;
    // SAFETY: Callers supply static terminated strings and a DWORD-sized buffer.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key,
            name,
            RRF_RT_REG_DWORD | RRF_SUBKEY_WOW6464KEY,
            None,
            Some(std::ptr::addr_of_mut!(value).cast()),
            Some(&mut bytes),
        )
    };
    if matches!(status, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
        Ok(None)
    } else if status.is_err() || bytes != size_of::<u32>() as u32 {
        Err(())
    } else {
        Ok(Some(value))
    }
}

// A host worker is a dedicated process. Its capture, input and VDD threads
// all consult this policy. Overlapping teardown must never lift another
// console-only session's restriction.
static CONSOLE_SESSIONS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(crate) struct ConsoleSession;

impl ConsoleSession {
    pub(crate) fn restrict(scope: SettingsScope) -> Option<Self> {
        if scope == SettingsScope::Admin {
            return None;
        }
        CONSOLE_SESSIONS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Some(Self)
    }
}

impl Drop for ConsoleSession {
    fn drop(&mut self) {
        CONSOLE_SESSIONS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

pub fn check_uac_control_policy() -> bool {
    if CONSOLE_SESSIONS.load(std::sync::atomic::Ordering::Acquire) != 0 {
        return false;
    }
    let Ok(explicit) = read_policy_dword(INSTALL_STATE_SUBKEY, ALLOW_UAC_VALUE) else {
        return false;
    };
    resolve_uac_policy(explicit, || {
        // Match the installer's Test-LegacyConsent, never system SAS alone.
        legacy_consent(
            read_policy_dword(INSTALL_STATE_SUBKEY, w!("Present"))
                .ok()
                .flatten(),
            read_policy_dword(INSTALL_STATE_SUBKEY, w!("Prior"))
                .ok()
                .flatten(),
            read_policy_dword(
                w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System"),
                w!("SoftwareSASGeneration"),
            )
            .ok()
            .flatten(),
        )
    })
}

pub fn set_uac_control_policy(enabled: bool) -> Result<(), ServiceError> {
    if !is_elevated_admin_or_system() {
        return Err(ServiceError::AccessDenied(
            "administrator elevation required to change UAC control policy".into(),
        ));
    }
    let dword = u32::from(enabled);
    let data = dword.to_le_bytes();
    let mut key = HKEY::default();
    // SAFETY: Static NUL-terminated UTF-16 names and a 4-byte DWORD payload.
    // The key handle is closed before returning on every path.
    unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            INSTALL_STATE_SUBKEY,
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE | KEY_WOW64_64KEY,
            None,
            &mut key,
            None,
        )
        .ok()?;
        let write = RegSetValueExW(key, ALLOW_UAC_VALUE, 0, REG_DWORD, Some(&data));
        let _ = RegCloseKey(key);
        write.ok()?;
    }
    Ok(())
}

pub fn program_data_storage_dir() -> Result<PathBuf, ServiceError> {
    // SAFETY: SHGetKnownFolderPath returns a CoTaskMem-allocated UTF-16 path
    // that must be freed with CoTaskMemFree.
    let base = unsafe {
        let ptr = SHGetKnownFolderPath(&FOLDERID_ProgramData, KF_FLAG_DEFAULT, None)?;
        let text = ptr.to_string();
        CoTaskMemFree(Some(ptr.0.cast()));
        text.map_err(|_| ServiceError::Win32("invalid ProgramData path".into()))?
    };
    if base.is_empty() {
        return Err(ServiceError::Win32("empty ProgramData path".into()));
    }
    Ok(PathBuf::from(base).join("TailnetDesk"))
}

/// Append one strictly bounded, non-PII diagnostic line to `%ProgramData%\TailnetDesk\diag.log`.
/// Only writes when running as `SYSTEM` and the directory already exists with a trusted owner.
/// All I/O errors are ignored so diagnostics never disrupt service operations.
pub(crate) fn append_diag_line(line: &str) {
    if !super::is_running_as_system() {
        return;
    }
    if let Ok(dir) = program_data_storage_dir() {
        let _ = append_diag_line_in(&dir, true, line);
    }
}

pub(crate) fn append_diag_line_in(
    dir: &Path,
    require_system_owner: bool,
    line: &str,
) -> Result<(), ServiceError> {
    if line.is_empty() || line.len() > 2048 || !line.ends_with('\n') {
        return Err(ServiceError::Win32("invalid diag line".into()));
    }
    let _guard = DIAG_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(parent) = dir.parent() {
        reject_reparse_point(parent)?;
    }
    reject_reparse_point(dir)?;
    // Pin the existing storage directory without creating it or mutating its ACL.
    let dir_handle = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY.0 | READ_CONTROL.0 | FILE_READ_ATTRIBUTES.0)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(dir)
        .map_err(io_error)?;
    verify_handle(&dir_handle, true)?;
    if require_system_owner {
        verify_owner(&dir_handle)?;
    }
    let path = dir.join(DIAG_LOG_FILE);
    reject_reparse_point(&path)?;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(&path)
        .map_err(io_error)?;
    verify_handle(&file, false)?;
    if require_system_owner {
        verify_owner(&file)?;
    }
    let len = file.metadata().map_err(io_error)?.len();
    let incoming = line.as_bytes();
    if len.saturating_add(incoming.len() as u64) > MAX_DIAG_LOG_BYTES {
        let keep_from = len.saturating_sub(KEEP_DIAG_LOG_BYTES as u64);
        file.seek(SeekFrom::Start(keep_from)).map_err(io_error)?;
        let mut buf = Vec::with_capacity(KEEP_DIAG_LOG_BYTES);
        (&file)
            .take(KEEP_DIAG_LOG_BYTES as u64)
            .read_to_end(&mut buf)
            .map_err(io_error)?;
        let tail = buf
            .iter()
            .position(|&b| b == b'\n')
            .map_or(&[][..], |idx| &buf[idx + 1..]);
        file.seek(SeekFrom::Start(0)).map_err(io_error)?;
        file.write_all(tail).map_err(io_error)?;
        file.write_all(incoming).map_err(io_error)?;
        file.set_len((tail.len() + incoming.len()) as u64)
            .map_err(io_error)?;
    } else {
        file.seek(SeekFrom::End(0)).map_err(io_error)?;
        file.write_all(incoming).map_err(io_error)?;
    }
    Ok(())
}

pub(crate) fn reject_reparse_point(path: &Path) -> Result<(), ServiceError> {
    let wide = HSTRING::from(path.as_os_str());
    // SAFETY: GetFileAttributesW borrows the NUL-terminated path.
    let attrs = unsafe { GetFileAttributesW(&wide) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return Ok(());
    }
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(ServiceError::AccessDenied("reparse point rejected".into()));
    }
    Ok(())
}

fn verify_handle_not_reparse(file: &File) -> Result<(), ServiceError> {
    verify_handle(file, false)
}

fn verify_handle(file: &File, directory: bool) -> Result<(), ServiceError> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: The handle is live for the duration of the query.
    unsafe {
        GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info)?;
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0) != directory
        || (!directory && info.nNumberOfLinks != 1)
    {
        return Err(ServiceError::AccessDenied(
            "invalid or linked storage object".into(),
        ));
    }
    Ok(())
}

fn with_sddl_descriptor<T>(
    sddl: &str,
    action: impl FnOnce(PSECURITY_DESCRIPTOR) -> Result<T, ServiceError>,
) -> Result<T, ServiceError> {
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: ConvertStringSecurityDescriptorToSecurityDescriptorW allocates sd via LocalAlloc.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(sddl),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )?;
        let result = action(sd);
        let _ = LocalFree(HLOCAL(sd.0));
        result
    }
}

fn verify_owner(file: &File) -> Result<(), ServiceError> {
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let mut owner = PSID::default();
    // SAFETY: The SID belongs to the returned descriptor until LocalFree.
    let trusted = unsafe {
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
        .ok()?;
        let trusted = !owner.0.is_null()
            && (IsWellKnownSid(owner, WinLocalSystemSid).as_bool()
                || IsWellKnownSid(owner, WinBuiltinAdministratorsSid).as_bool());
        let _ = LocalFree(HLOCAL(sd.0));
        trusted
    };
    if !trusted {
        return Err(ServiceError::AccessDenied("untrusted storage owner".into()));
    }
    Ok(())
}

fn apply_protected_dir_dacl(file: &File, sddl: &str) -> Result<(), ServiceError> {
    with_sddl_descriptor(sddl, |sd| {
        let mut present = windows::Win32::Foundation::BOOL::default();
        let mut defaulted = windows::Win32::Foundation::BOOL::default();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        // SAFETY: sd is a valid self-relative descriptor returned by SDDL conversion.
        // The extracted DACL pointer remains valid until sd is freed after this closure.
        unsafe {
            GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted)?;
            if !present.as_bool() || dacl.is_null() {
                return Err(ServiceError::AccessDenied("missing protected DACL".into()));
            }
            let mut owner = PSID::default();
            GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted)?;
            if owner.0.is_null() {
                return Err(ServiceError::AccessDenied("missing storage owner".into()));
            }
            SetSecurityInfo(
                HANDLE(file.as_raw_handle()),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION
                    | DACL_SECURITY_INFORMATION
                    | PROTECTED_DACL_SECURITY_INFORMATION,
                owner,
                None,
                Some(dacl),
                None,
            )
            .ok()?;
        }
        Ok(())
    })
}

fn ensure_secure_dir(path: &Path, apply_system_dacl: bool) -> Result<File, ServiceError> {
    if let Some(parent) = path.parent() {
        reject_reparse_point(parent)?;
    }
    let wide = HSTRING::from(path.as_os_str());
    // SAFETY: GetFileAttributesW borrows wide.
    let attrs = unsafe { GetFileAttributesW(&wide) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        if apply_system_dacl {
            with_sddl_descriptor(SYSTEM_DIR_SDDL, |sd| {
                let sa = SECURITY_ATTRIBUTES {
                    nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: sd.0,
                    bInheritHandle: false.into(),
                };
                // SAFETY: sa borrows sd for the duration of CreateDirectoryW.
                match unsafe { CreateDirectoryW(&wide, Some(&sa)) } {
                    Ok(()) => Ok(()),
                    Err(e) if e.code() == ERROR_ALREADY_EXISTS.to_hresult() => Ok(()),
                    Err(e) => Err(e.into()),
                }
            })?;
        } else {
            fs::create_dir_all(path).map_err(|e| ServiceError::Win32(e.to_string()))?;
        }
    } else if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 || attrs & FILE_ATTRIBUTE_DIRECTORY.0 == 0
    {
        return Err(ServiceError::AccessDenied(
            "storage directory is invalid or redirected".into(),
        ));
    }
    // FILE_LIST_DIRECTORY participates in share checks. Deny rename/delete
    // until all child operations using this path have completed.
    let mut access = FILE_LIST_DIRECTORY.0 | READ_CONTROL.0 | FILE_READ_ATTRIBUTES.0;
    if apply_system_dacl {
        access |= WRITE_DAC.0 | WRITE_OWNER.0;
    }
    let dir = OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .map_err(io_error)?;
    verify_handle(&dir, true)?;
    if apply_system_dacl {
        verify_owner(&dir)?;
        apply_protected_dir_dacl(&dir, SYSTEM_DIR_SDDL)?;
    }
    Ok(dir)
}

/// DPAPI encrypt/decrypt under the calling account scope (LocalSystem when running as service).
/// Never uses `CRYPTPROTECT_LOCAL_MACHINE`, so non-SYSTEM local users cannot decrypt.
pub(crate) fn dpapi_protect(plaintext: &mut [u8]) -> Result<Vec<u8>, ServiceError> {
    dpapi_transform(plaintext, true).map(|z| z.to_vec())
}

pub(crate) fn dpapi_unprotect(ciphertext: &mut [u8]) -> Result<Zeroizing<Vec<u8>>, ServiceError> {
    dpapi_transform(ciphertext, false)
}

fn dpapi_transform(input: &mut [u8], encrypt: bool) -> Result<Zeroizing<Vec<u8>>, ServiceError> {
    let blob = CRYPT_INTEGER_BLOB {
        cbData: input
            .len()
            .try_into()
            .map_err(|_| ServiceError::Win32("invalid DPAPI buffer length".into()))?,
        pbData: input.as_mut_ptr(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: DPAPI borrows input and allocates output via LocalAlloc. We copy,
    // zeroize the OS buffer, and release it with LocalFree on every path.
    unsafe {
        if encrypt {
            CryptProtectData(
                &blob,
                PCWSTR::null(),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )?;
        } else {
            CryptUnprotectData(
                &blob,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )?;
        }
        if output.pbData.is_null() {
            return Err(ServiceError::Win32("empty DPAPI output".into()));
        }
        let slice = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let copied = Zeroizing::new(slice.to_vec());
        slice.zeroize();
        let _ = LocalFree(HLOCAL(output.pbData.cast()));
        Ok(copied)
    }
}

fn io_error(error: std::io::Error) -> ServiceError {
    ServiceError::Win32(error.to_string())
}

fn dispose(file: &File) -> Result<(), ServiceError> {
    let info = FILE_DISPOSITION_INFO {
        DeleteFile: true.into(),
    };
    // SAFETY: The verified file is open with DELETE access.
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            (&raw const info).cast(),
            size_of_val(&info) as u32,
        )?;
    }
    Ok(())
}

fn replace(file: &File, path: &Path) -> Result<(), ServiceError> {
    use std::os::windows::ffi::OsStrExt;
    let name: Vec<_> = path.as_os_str().encode_wide().collect();
    let bytes = size_of_val(name.as_slice());
    let size = size_of::<FILE_RENAME_INFO>() + bytes;
    let mut buf = vec![0usize; size.div_ceil(size_of::<usize>())];
    // SAFETY: The zeroed allocation is pointer-aligned and includes a trailing
    // UTF-16 array. FileNameLength excludes its terminator. The parent is pinned.
    unsafe {
        let info = buf.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        (*info).Anonymous.ReplaceIfExists = true.into();
        (*info).FileNameLength = bytes as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            (&raw mut (*info).FileName).cast(),
            name.len(),
        );
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileRenameInfo,
            info.cast(),
            size as u32,
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum SettingsScope {
    LocalUser,
    Admin,
    Console([u8; 32]),
    // Pre-upgrade SYSTEM files have no proof of the requesting account.
    Unbound,
}

tokio::task_local! {
    // sync_scope restores the previous identity on return or unwind.
    static REQUEST_SCOPE: SettingsScope;
}

impl SettingsScope {
    pub(crate) fn console(sid: &str) -> Option<Self> {
        remember::console_hash(sid).map(Self::Console)
    }

    pub(crate) fn active_console() -> Option<Self> {
        Self::console(&crate::caller::active_user_sid()?)
    }

    pub(crate) fn with_request<T>(self, dispatch: impl FnOnce() -> T) -> T {
        REQUEST_SCOPE.sync_scope(self, dispatch)
    }
}

#[derive(Serialize, Deserialize)]
struct Settings<T> {
    scope: SettingsScope,
    purpose: String,
    value: T,
}

#[derive(Clone, Debug)]
pub struct HostStore {
    dir: PathBuf,
    apply_system_dacl: bool,
    system_dir: Arc<std::sync::OnceLock<Arc<File>>>,
    device_list: Arc<Mutex<Option<remember::DeviceList>>>,
}

impl HostStore {
    pub fn system_default() -> Result<Self, ServiceError> {
        let store = Self::for_dir(program_data_storage_dir()?, true);
        store.ensure_dir()?;
        // Migrate legacy PINs before accepting IPC, even if hosting is off.
        // A damaged credential stays disabled and can be replaced by an admin.
        if store.load_pin().is_err() {
            tracing::warn!("unattended host access code unavailable");
        }
        Ok(store)
    }

    pub fn for_dir(dir: PathBuf, apply_system_dacl: bool) -> Self {
        Self {
            dir,
            apply_system_dacl,
            system_dir: Arc::default(),
            device_list: Arc::default(),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn ensure_dir(&self) -> Result<(), ServiceError> {
        self.pin_dir().map(drop)
    }

    fn pin_dir(&self) -> Result<Arc<File>, ServiceError> {
        if !self.apply_system_dacl {
            return ensure_secure_dir(&self.dir, false).map(Arc::new);
        }
        // Keep the verified ProgramData directory pinned for the lifetime
        // of the store. Do not propagate its ACL on every device lookup.
        if let Some(dir) = self.system_dir.get() {
            return Ok(dir.clone());
        }
        let dir = Arc::new(ensure_secure_dir(&self.dir, true)?);
        Ok(self.system_dir.get_or_init(|| dir).clone())
    }

    fn read_file(&self, name: &str) -> Result<Option<Vec<u8>>, ServiceError> {
        let _dir = self.pin_dir()?;
        let path = self.dir.join(name);
        reject_reparse_point(&path)?;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
        let mut file = match options.open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(ServiceError::Win32(e.to_string())),
        };
        verify_handle_not_reparse(&file)?;
        if self.apply_system_dacl {
            verify_owner(&file)?;
        }
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)
            .map_err(|e| ServiceError::Win32(e.to_string()))?;
        Ok(Some(buf))
    }

    fn write_atomic(&self, name: &str, bytes: &[u8]) -> Result<(), ServiceError> {
        let _dir = self.pin_dir()?;
        let path = self.dir.join(name);
        reject_reparse_point(&path)?;
        let tmp = self
            .dir
            .join(format!("{name}.{:032x}.tmp", rand::random::<u128>()));
        let mut file = OpenOptions::new()
            .write(true)
            .access_mode(GENERIC_WRITE.0 | DELETE.0)
            .share_mode(0)
            .create_new(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(tmp)
            .map_err(io_error)?;
        verify_handle_not_reparse(&file)?;
        let result = (|| {
            file.write_all(bytes).map_err(io_error)?;
            file.sync_all().map_err(io_error)?;
            reject_reparse_point(&path)?;
            replace(&file, &path)
        })();
        if result.is_err() {
            let _ = dispose(&file);
        }
        result
    }

    fn remove_verified(&self, name: &str) -> Result<(), ServiceError> {
        let _dir = self.pin_dir()?;
        let path = self.dir.join(name);
        reject_reparse_point(&path)?;
        let file = match OpenOptions::new()
            .access_mode(DELETE.0 | READ_CONTROL.0 | FILE_READ_ATTRIBUTES.0)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io_error(e)),
        };
        verify_handle_not_reparse(&file)?;
        if self.apply_system_dacl {
            verify_owner(&file)?;
        }
        dispose(&file)
    }

    pub(crate) fn write_scope(&self) -> Result<SettingsScope, ServiceError> {
        if !self.apply_system_dacl {
            return Ok(SettingsScope::LocalUser);
        }
        match REQUEST_SCOPE.try_with(|scope| *scope) {
            Ok(scope @ (SettingsScope::Admin | SettingsScope::Console(_))) => Ok(scope),
            _ => Err(ServiceError::AccessDenied(
                "missing settings principal".into(),
            )),
        }
    }

    fn legacy_scope(&self) -> SettingsScope {
        if self.apply_system_dacl {
            SettingsScope::Unbound
        } else {
            SettingsScope::LocalUser
        }
    }

    fn save_settings<T: Serialize>(
        &self,
        name: &str,
        value: &T,
        scope: SettingsScope,
    ) -> Result<(), ServiceError> {
        let mut plain = Zeroizing::new(
            serde_json::to_vec(&Settings {
                scope,
                purpose: name.to_owned(),
                value,
            })
            .map_err(|_| ServiceError::Win32("settings serialization failed".into()))?,
        );
        self.write_atomic(name, &dpapi_protect(&mut plain)?)
    }

    fn load_settings<T: serde::de::DeserializeOwned + Serialize>(
        &self,
        name: &str,
    ) -> Result<Option<(SettingsScope, T)>, ServiceError> {
        self.load_settings_with_notice(name, |_| {})
    }

    fn load_settings_with_notice<T: serde::de::DeserializeOwned + Serialize>(
        &self,
        name: &str,
        unbound: impl FnOnce(&T),
    ) -> Result<Option<(SettingsScope, T)>, ServiceError> {
        let Some(bytes) = self.read_file(name)? else {
            return Ok(None);
        };
        let mut bytes = Zeroizing::new(bytes);
        let invalid = || ServiceError::AccessDenied(format!("invalid {name}"));
        let (scope, value) = if bytes.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{') {
            // Legacy SYSTEM settings could have been written on behalf of
            // any console user. Encrypt them without granting admin authority.
            let value: T = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            let scope = self.legacy_scope();
            self.save_settings(name, &value, scope)?;
            (scope, value)
        } else {
            let plain = dpapi_unprotect(&mut bytes)?;
            let settings: Settings<T> = serde_json::from_slice(&plain).map_err(|_| invalid())?;
            if settings.purpose != name {
                return Err(invalid());
            }
            (settings.scope, settings.value)
        };
        let valid = match scope {
            SettingsScope::LocalUser => !self.apply_system_dacl,
            SettingsScope::Admin | SettingsScope::Console(_) => self.apply_system_dacl,
            SettingsScope::Unbound => false,
        };
        if !valid && matches!(scope, SettingsScope::Unbound | SettingsScope::LocalUser) {
            unbound(&value);
        }
        Ok(valid.then_some((scope, value)))
    }

    // Inspect legacy state once during startup. An upgrade notice never
    // supplies the configuration or credential used for authentication.
    pub(crate) fn startup_config(&self) -> (HostConfig, tailnet_desk_protocol::HostRecovery) {
        let mut recovery = tailnet_desk_protocol::HostRecovery::default();
        let config = self
            .load_settings_with_notice(CONFIG_FILE, |cfg: &HostConfig| {
                recovery.enable_host = cfg.enabled
            })
            .ok()
            .flatten()
            .map(|(_, cfg)| cfg)
            .unwrap_or_default();
        let _ =
            self.load_settings_with_notice(PIN_FILE, |_: &PinCredential| recovery.reset_pin = true);
        (config, recovery)
    }

    pub fn load_config(&self) -> Result<HostConfig, ServiceError> {
        // Session zero must keep supervising an enabled host across logins.
        // The interactive worker checks its scope before serving any desktop.
        Ok(self
            .scoped_config()?
            .map(|(_, cfg)| cfg)
            .unwrap_or_default())
    }

    pub(crate) fn scoped_config(
        &self,
    ) -> Result<Option<(SettingsScope, HostConfig)>, ServiceError> {
        self.load_settings(CONFIG_FILE)
    }

    pub fn save_config(&self, config: &HostConfig) -> Result<(), ServiceError> {
        self.save_settings(CONFIG_FILE, config, self.write_scope()?)
    }

    pub fn load_pin(&self) -> Result<Option<PinCredential>, ServiceError> {
        Ok(self.scoped_pin()?.and_then(|(scope, pin)| {
            if matches!(scope, SettingsScope::Console(_))
                && Some(scope) != SettingsScope::active_console()
            {
                return None;
            }
            Some(pin)
        }))
    }

    pub(crate) fn scoped_pin(
        &self,
    ) -> Result<Option<(SettingsScope, PinCredential)>, ServiceError> {
        self.load_settings(PIN_FILE)
    }

    pub fn has_pin(&self) -> bool {
        self.load_pin().ok().flatten().is_some()
    }

    pub fn save_pin(&self, credential: &PinCredential) -> Result<(), ServiceError> {
        self.save_settings(PIN_FILE, credential, self.write_scope()?)
    }

    pub fn clear_pin(&self) -> Result<(), ServiceError> {
        self.remove_verified(PIN_FILE)
    }

    pub fn load_identity(&self) -> Result<Option<TlsIdentity>, ServiceError> {
        let Some(mut stored) = self.read_file(HOST_KEY_FILE)? else {
            return Ok(None);
        };
        let plain = dpapi_unprotect(&mut stored)?;
        stored.zeroize();
        let (cert_der, key_der): (Vec<u8>, Vec<u8>) = serde_json::from_slice(&plain)
            .map_err(|_| ServiceError::Win32("invalid host key blob".into()))?;
        let fingerprint_sha256 = fingerprint_from_der(&cert_der);
        Ok(Some(TlsIdentity {
            cert_der,
            key_der,
            fingerprint_sha256,
        }))
    }

    pub fn load_fingerprint(&self) -> Option<String> {
        self.load_identity()
            .ok()
            .flatten()
            .map(|id| id.fingerprint_sha256.clone())
    }

    pub fn load_or_create_identity(
        &self,
        host_name: &str,
        tailscale_ip: Ipv4Addr,
    ) -> Result<TlsIdentity, ServiceError> {
        if let Some(existing) = self.load_identity()? {
            return Ok(existing);
        }
        let generated = TlsIdentity::generate_self_signed(host_name, tailscale_ip)
            .or_else(|_| TlsIdentity::generate_self_signed("tailnet-desk", tailscale_ip))
            .map_err(|e| ServiceError::Win32(e.to_string()))?;
        let mut plain = Zeroizing::new(
            serde_json::to_vec(&(&generated.cert_der, &generated.key_der))
                .map_err(|_| ServiceError::Win32("key serialization failed".into()))?,
        );
        let protected = dpapi_protect(&mut plain)?;
        self.write_atomic(HOST_KEY_FILE, &protected)?;
        // Verify fingerprint calculation consistency.
        debug_assert_eq!(
            generated.fingerprint_sha256,
            format!("{:x}", Sha256::digest(&generated.cert_der))
        );
        Ok(generated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(tag: &str) -> (PathBuf, HostStore) {
        let dir = std::env::temp_dir().join(format!(
            "tnd-svc-store-{tag}-{:016x}",
            rand::random::<u64>()
        ));
        (dir.clone(), HostStore::for_dir(dir, false))
    }

    #[test]
    fn external_sas_without_matching_legacy_consent_is_denied() {
        for (prior, sas) in [(0, 1), (2, 3)] {
            let valid = || legacy_consent(Some(1), Some(prior), Some(sas));
            assert!(resolve_uac_policy(None, valid));
            assert!(!resolve_uac_policy(Some(0), valid));
            assert!(!legacy_consent(None, None, Some(sas)));
            assert!(!legacy_consent(None, Some(prior), Some(sas)));
            assert!(!legacy_consent(Some(1), None, Some(sas)));
            assert!(!legacy_consent(Some(1), Some(prior), Some(sas ^ 2)));
            assert!(!legacy_consent(Some(2), Some(prior), Some(sas)));
            assert!(!legacy_consent(Some(1), Some(sas), Some(sas)));
        }
        assert!(legacy_consent(Some(0), Some(0), Some(1)));
    }

    #[test]
    fn uac_policy_resolution_honors_explicit_dword_and_sas_fallback() {
        assert!(resolve_uac_policy(Some(1), || false));
        assert!(!resolve_uac_policy(Some(0), || true));
        assert!(!resolve_uac_policy(Some(2), || true));
        assert!(resolve_uac_policy(None, || true));
        assert!(!resolve_uac_policy(None, || false));
    }

    #[test]
    fn system_dir_sddl_is_protected_and_valid_for_windows() {
        assert!(SYSTEM_DIR_SDDL.starts_with("O:SYG:SYD:P"));
        assert!(SYSTEM_DIR_SDDL.contains("(A;OICI;FA;;;SY)"));
        assert!(SYSTEM_DIR_SDDL.contains("(A;OICI;FA;;;BA)"));
        for forbidden in ["WD", "AU", "IU", "BU"] {
            assert!(!SYSTEM_DIR_SDDL.contains(forbidden));
        }
        with_sddl_descriptor(SYSTEM_DIR_SDDL, |sd| {
            assert!(!sd.0.is_null());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn dpapi_and_identity_round_trip_preserves_fingerprint() {
        let (dir, store) = temp_store("dpapi");
        let mut sample = b"tailnet-desk-secret-material".to_vec();
        let mut encrypted = dpapi_protect(&mut sample).unwrap();
        assert_ne!(encrypted.as_slice(), sample.as_slice());
        let decrypted = dpapi_unprotect(&mut encrypted).unwrap();
        assert_eq!(decrypted.as_slice(), sample.as_slice());

        assert!(store.load_identity().unwrap().is_none());
        let ip = Ipv4Addr::new(100, 64, 1, 10);
        let first = store.load_or_create_identity("workstation", ip).unwrap();
        let second = store.load_or_create_identity("other-host", ip).unwrap();
        assert_eq!(first.fingerprint_sha256, second.fingerprint_sha256);
        assert_eq!(first.cert_der, second.cert_der);
        assert_eq!(first.key_der, second.key_der);
        assert_eq!(
            store.load_fingerprint().as_deref(),
            Some(first.fingerprint_sha256.as_str())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_config_and_pin_persist_atomically() {
        let (dir, store) = temp_store("cfg");
        let default_cfg = store.load_config().unwrap();
        assert!(!default_cfg.enabled);
        assert!(default_cfg.options.share_clipboard_to_viewer);
        assert!(!default_cfg.options.auto_create_vdd_on_headless);
        assert!(!default_cfg.options.allow_remote_vdd_control);
        assert!(!default_cfg.options.cleanup_temp_vdd_on_disconnect);

        let updated = HostConfig {
            enabled: true,
            options: ServiceHostOptions {
                share_clipboard_to_viewer: false,
                auto_create_vdd_on_headless: true,
                allow_remote_vdd_control: true,
                cleanup_temp_vdd_on_disconnect: true,
            },
        };
        store.save_config(&updated).unwrap();
        assert_eq!(store.load_config().unwrap(), updated);

        assert!(!store.has_pin());
        let cred = PinCredential::from_pin("849271").unwrap();
        store.save_pin(&cred).unwrap();
        assert!(store.has_pin());
        let loaded = store.load_pin().unwrap().unwrap();
        assert!(loaded.verify("849271"));
        assert!(!loaded.verify("111111"));

        store.clear_pin().unwrap();
        assert!(!store.has_pin());
        // Clearing an absent PIN is idempotent.
        store.clear_pin().unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unverified_legacy_settings_never_receive_machine_authority() {
        let system = HostStore::for_dir(PathBuf::new(), true);
        assert!(system.write_scope().is_err());
        assert!(SettingsScope::Admin
            .with_request(|| matches!(system.write_scope(), Ok(SettingsScope::Admin))));
        assert!(matches!(system.legacy_scope(), SettingsScope::Unbound));
        let local = HostStore::for_dir(PathBuf::new(), false);
        assert!(local.write_scope().unwrap() == local.legacy_scope());
    }

    #[test]
    fn unbound_upgrade_notices_persist_until_explicit_recovery() {
        let (dir, store) = temp_store("unbound");
        store.ensure_dir().unwrap();
        let old = HostConfig {
            enabled: true,
            options: ServiceHostOptions {
                allow_remote_vdd_control: true,
                ..Default::default()
            },
        };
        store
            .save_settings(CONFIG_FILE, &old, SettingsScope::Unbound)
            .unwrap();
        store
            .save_settings(
                PIN_FILE,
                &PinCredential::from_pin("849271").unwrap(),
                SettingsScope::Unbound,
            )
            .unwrap();
        let manager = crate::HostManager::new(store.clone());
        let notice = || {
            let tailnet_desk_protocol::ServiceIpcResponse::HostSnapshot { recovery, .. } =
                manager.get_host_snapshot()
            else {
                panic!()
            };
            recovery
        };
        assert_eq!(store.load_config().unwrap(), HostConfig::default());
        assert!(store.scoped_pin().unwrap().is_none());
        assert!(notice().enable_host && notice().reset_pin);
        assert!(
            manager.set_host_enabled(true)
                == tailnet_desk_protocol::ServiceIpcResponse::Ack {
                    ok: true,
                    detail: "host enabled".to_owned()
                }
        );
        assert!(
            !store
                .load_config()
                .unwrap()
                .options
                .allow_remote_vdd_control
        );
        assert!(!notice().enable_host && notice().reset_pin);
        assert!(matches!(
            manager.set_unattended_pin(false, None),
            tailnet_desk_protocol::ServiceIpcResponse::Ack { ok: true, .. }
        ));
        assert!(notice().is_empty());
        assert!(store.startup_config().1.is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn overlapping_console_sessions_cannot_reenable_secure_desktop() {
        let console = SettingsScope::Console([1; 32]);
        assert!(ConsoleSession::restrict(SettingsScope::Admin).is_none());
        let first = ConsoleSession::restrict(console).unwrap();
        let second = ConsoleSession::restrict(console).unwrap();
        assert!(!check_uac_control_policy());
        drop(first);
        assert_eq!(
            CONSOLE_SESSIONS.load(std::sync::atomic::Ordering::Acquire),
            1
        );
        assert!(!check_uac_control_policy());
        drop(second);
        assert_eq!(
            CONSOLE_SESSIONS.load(std::sync::atomic::Ordering::Acquire),
            0
        );
    }

    #[test]
    fn request_scope_is_isolated_and_restored_for_split_tokens() {
        let system = HostStore::for_dir(PathBuf::new(), true);
        let a = SettingsScope::console("S-1-5-21-11-22-33-44").unwrap();
        let b = SettingsScope::console("S-1-5-21-11-22-33-45").unwrap();
        assert!(a != b);
        a.with_request(|| {
            assert!(system.write_scope().unwrap() == a);
            b.with_request(|| assert!(system.write_scope().unwrap() == b));
            std::thread::scope(|s| {
                s.spawn(|| assert!(system.write_scope().is_err()));
            });
            assert!(system.write_scope().unwrap() == a);
        });
        assert!(system.write_scope().is_err());
    }

    #[test]
    fn settings_migrate_once_and_reject_tampering_or_another_scope() {
        let (dir, store) = temp_store("legacy");
        store.ensure_dir().unwrap();
        let pin = PinCredential::from_pin("849271").unwrap();
        let cfg = HostConfig {
            enabled: true,
            ..Default::default()
        };
        fs::write(dir.join(PIN_FILE), serde_json::to_vec(&pin).unwrap()).unwrap();
        fs::write(dir.join(CONFIG_FILE), serde_json::to_vec(&cfg).unwrap()).unwrap();
        assert_eq!(store.load_pin().unwrap().as_ref(), Some(&pin));
        assert_eq!(store.load_config().unwrap(), cfg);
        for name in [PIN_FILE, CONFIG_FILE] {
            let mut data = fs::read(dir.join(name)).unwrap();
            assert!(serde_json::from_slice::<serde_json::Value>(&data).is_err());
            assert!(dpapi_unprotect(&mut data).is_ok());
            let mid = data.len() / 2;
            data[mid] ^= 1;
            fs::write(dir.join(name), data).unwrap();
        }
        assert!(store.load_pin().is_err());
        assert!(store.load_config().is_err());
        for scope in [
            SettingsScope::Admin,
            SettingsScope::Unbound,
            SettingsScope::Console([7; 32]),
        ] {
            store.save_settings(PIN_FILE, &pin, scope).unwrap();
            store.save_settings(CONFIG_FILE, &cfg, scope).unwrap();
            assert!(!store.has_pin());
            assert!(!store.load_config().unwrap().enabled);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn user_owned_directory_cannot_be_adopted_as_a_service_store() {
        let (dir, local) = temp_store("owner");
        let handle = local.pin_dir().unwrap();
        if !is_elevated_admin_or_system() {
            assert!(matches!(
                verify_owner(&handle),
                Err(ServiceError::AccessDenied(_))
            ));
            let system = HostStore::for_dir(dir.clone(), true);
            fs::write(dir.join(CONFIG_FILE), br#"{"enabled":true}"#).unwrap();
            assert!(system.load_config().is_err());
            assert!(system.clear_pin().is_err());
        }
        assert!(fs::rename(&dir, dir.with_extension("moved")).is_err());
        drop(handle);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn linked_file_cannot_be_loaded_or_removed() {
        let (dir, store) = temp_store("linked");
        store.ensure_dir().unwrap();
        let original = dir.join("original");
        fs::write(&original, b"keep").unwrap();
        fs::hard_link(&original, dir.join(PIN_FILE)).unwrap();
        assert!(store.read_file(PIN_FILE).is_err());
        assert!(store.clear_pin().is_err());
        assert_eq!(fs::read(&original).unwrap(), b"keep");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reparse_point_junction_is_rejected() {
        let base =
            std::env::temp_dir().join(format!("tnd-svc-reparse-{:016x}", rand::random::<u64>()));
        let real = base.join("real");
        let link = base.join("link");
        fs::create_dir_all(&real).unwrap();
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                link.to_str().unwrap(),
                real.to_str().unwrap(),
            ])
            .output();
        if status.is_ok_and(|out| out.status.success()) {
            assert!(matches!(
                reject_reparse_point(&link),
                Err(ServiceError::AccessDenied(_))
            ));
            let store = HostStore::for_dir(link.clone(), false);
            assert!(matches!(
                store.ensure_dir(),
                Err(ServiceError::AccessDenied(_))
            ));
            assert!(matches!(
                store.save_config(&HostConfig::default()),
                Err(ServiceError::AccessDenied(_))
            ));
            let _ = fs::remove_dir(&link);
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn diag_log_is_bounded_preserves_recent_lines_and_rejects_missing_or_linked_files() {
        let (dir, store) = temp_store("diag");
        let sample = "ts=1 build=abc1234 source=console stage=admin_membership session=1 win32=5 elevated=0 kind=3 member=-1\n";
        // Non-existent directory must not be created by diag logging.
        assert!(append_diag_line_in(&dir, false, sample).is_err());
        assert!(!dir.exists());

        store.ensure_dir().unwrap();
        // Write > 64 KiB across numbered lines to trigger bounded tail-truncation.
        for i in 0..900u32 {
            let line = format!(
                "ts={i} build=abc1234 source=console stage=admin_membership session=1 win32=5 elevated=0 kind=3 member=-1\n"
            );
            append_diag_line_in(&dir, false, &line).unwrap();
        }
        let log_path = dir.join(DIAG_LOG_FILE);
        let content = fs::read_to_string(&log_path).unwrap();
        assert!(content.len() as u64 <= MAX_DIAG_LOG_BYTES);
        assert!(content.ends_with("ts=899 build=abc1234 source=console stage=admin_membership session=1 win32=5 elevated=0 kind=3 member=-1\n"));
        assert!(content.lines().all(|l| l.starts_with("ts=")));

        // Hardlinked diag.log must be rejected.
        let outside = dir.join("decoy.txt");
        fs::write(&outside, b"keep").unwrap();
        fs::remove_file(&log_path).unwrap();
        fs::hard_link(&outside, &log_path).unwrap();
        assert!(append_diag_line_in(&dir, false, sample).is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"keep");

        let _ = fs::remove_dir_all(&dir);
    }
}
