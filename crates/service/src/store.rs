//! Administrator UAC policy and SYSTEM-scoped host storage under `%ProgramData%\TailnetDesk`.
use super::{desktop::is_elevated_admin_or_system, ServiceError};
mod remember;
pub use remember::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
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
            LocalFree, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, HANDLE,
            HLOCAL,
        },
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW,
                SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            Cryptography::{
                CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
            },
            GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION,
            PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            CreateDirectoryW, GetFileAttributesW, GetFileInformationByHandle, MoveFileExW,
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_FLAG_OPEN_REPARSE_POINT, INVALID_FILE_ATTRIBUTES, MOVEFILE_REPLACE_EXISTING,
            MOVEFILE_WRITE_THROUGH,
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

pub const SYSTEM_DIR_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
const INSTALL_STATE_SUBKEY: PCWSTR = w!(r"SOFTWARE\TailnetDesk\InstallState");
const ALLOW_UAC_VALUE: PCWSTR = w!("AllowUacControl");

const HOST_KEY_FILE: &str = "host_key.dpapi";
const PIN_FILE: &str = "pin.json";
const CONFIG_FILE: &str = "host_config.json";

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

pub fn check_uac_control_policy() -> bool {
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
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: The handle is live for the duration of the query.
    unsafe {
        GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info)?;
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(ServiceError::AccessDenied("reparse point rejected".into()));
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

fn apply_protected_dir_dacl(path: &Path, sddl: &str) -> Result<(), ServiceError> {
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
            SetNamedSecurityInfoW(
                &HSTRING::from(path.as_os_str()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(dacl),
                None,
            )
            .ok()?;
        }
        Ok(())
    })
}

fn ensure_secure_dir(path: &Path, apply_system_dacl: bool) -> Result<(), ServiceError> {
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
    reject_reparse_point(path)?;
    if apply_system_dacl {
        apply_protected_dir_dacl(path, SYSTEM_DIR_SDDL)?;
    }
    Ok(())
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

#[derive(Clone, Debug)]
pub struct HostStore {
    dir: PathBuf,
    apply_system_dacl: bool,
    device_list: Arc<Mutex<Option<remember::DeviceList>>>,
}

impl HostStore {
    pub fn system_default() -> Result<Self, ServiceError> {
        Ok(Self::for_dir(program_data_storage_dir()?, true))
    }

    pub fn for_dir(dir: PathBuf, apply_system_dacl: bool) -> Self {
        Self {
            dir,
            apply_system_dacl,
            device_list: Arc::default(),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn ensure_dir(&self) -> Result<(), ServiceError> {
        ensure_secure_dir(&self.dir, self.apply_system_dacl)
    }

    fn read_file(&self, name: &str) -> Result<Option<Vec<u8>>, ServiceError> {
        reject_reparse_point(&self.dir)?;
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
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)
            .map_err(|e| ServiceError::Win32(e.to_string()))?;
        Ok(Some(buf))
    }

    fn write_atomic(&self, name: &str, bytes: &[u8]) -> Result<(), ServiceError> {
        self.ensure_dir()?;
        let path = self.dir.join(name);
        reject_reparse_point(&path)?;
        let tmp = self
            .dir
            .join(format!("{name}.{:032x}.tmp", rand::random::<u128>()));
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
        let mut file = options
            .open(&tmp)
            .map_err(|e| ServiceError::Win32(e.to_string()))?;
        let write_result = verify_handle_not_reparse(&file)
            .and_then(|()| {
                file.write_all(bytes)
                    .map_err(|e| ServiceError::Win32(e.to_string()))
            })
            .and_then(|()| {
                file.sync_all()
                    .map_err(|e| ServiceError::Win32(e.to_string()))
            });
        drop(file);
        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        reject_reparse_point(&path)?;
        // SAFETY: Both paths reside in the same verified directory.
        let moved = unsafe {
            MoveFileExW(
                &HSTRING::from(tmp.as_os_str()),
                &HSTRING::from(path.as_os_str()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if let Err(err) = moved {
            let _ = fs::remove_file(&tmp);
            return Err(err.into());
        }
        Ok(())
    }

    pub fn load_config(&self) -> Result<HostConfig, ServiceError> {
        let Some(bytes) = self.read_file(CONFIG_FILE)? else {
            return Ok(HostConfig::default());
        };
        serde_json::from_slice(&bytes)
            .map_err(|_| ServiceError::Win32("invalid host_config.json".into()))
    }

    pub fn save_config(&self, config: &HostConfig) -> Result<(), ServiceError> {
        let bytes = serde_json::to_vec_pretty(config)
            .map_err(|_| ServiceError::Win32("config serialization failed".into()))?;
        self.write_atomic(CONFIG_FILE, &bytes)
    }

    pub fn load_pin(&self) -> Result<Option<PinCredential>, ServiceError> {
        let Some(bytes) = self.read_file(PIN_FILE)? else {
            return Ok(None);
        };
        let bytes = Zeroizing::new(bytes);
        let cred: PinCredential = serde_json::from_slice(&bytes)
            .map_err(|_| ServiceError::Win32("invalid pin.json".into()))?;
        Ok(Some(cred))
    }

    pub fn has_pin(&self) -> bool {
        self.load_pin().ok().flatten().is_some()
    }

    pub fn save_pin(&self, credential: &PinCredential) -> Result<(), ServiceError> {
        let bytes = Zeroizing::new(
            serde_json::to_vec(credential)
                .map_err(|_| ServiceError::Win32("PIN serialization failed".into()))?,
        );
        self.write_atomic(PIN_FILE, &bytes)
    }

    pub fn clear_pin(&self) -> Result<(), ServiceError> {
        reject_reparse_point(&self.dir)?;
        let path = self.dir.join(PIN_FILE);
        reject_reparse_point(&path)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(ServiceError::Win32(e.to_string())),
        }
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
        assert!(SYSTEM_DIR_SDDL.starts_with("D:P"));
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
}
