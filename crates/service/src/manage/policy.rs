//! 64-bit registry management for `SoftwareSASGeneration` and `InstallState`.

use super::ManageError;
use windows::{
    core::{w, HSTRING, PCWSTR},
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND},
        System::Registry::{
            RegCloseKey, RegCreateKeyExW, RegDeleteKeyExW, RegDeleteValueW, RegOpenKeyExW,
            RegQueryValueExW, RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE,
            KEY_SET_VALUE, KEY_WOW64_64KEY, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_VALUE_TYPE,
        },
    },
};

const POLICY_SUBKEY: PCWSTR = w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System");
const INSTALL_STATE_SUBKEY: PCWSTR = w!(r"SOFTWARE\TailnetDesk\InstallState");
pub const SAS_VALUE_NAME: &str = "SoftwareSASGeneration";
pub const PRESENT_VALUE_NAME: &str = "Present";
pub const PRIOR_VALUE_NAME: &str = "Prior";
pub const ALLOW_UAC_VALUE_NAME: &str = "AllowUacControl";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegValue {
    Dword(u32),
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegKeyKind {
    Policy,
    InstallState,
}

impl RegKeyKind {
    fn subkey(self) -> PCWSTR {
        match self {
            Self::Policy => POLICY_SUBKEY,
            Self::InstallState => INSTALL_STATE_SUBKEY,
        }
    }
}

pub trait PolicyStore {
    fn key_exists(&self, key: RegKeyKind) -> Result<bool, ManageError>;
    fn ensure_key(&mut self, key: RegKeyKind) -> Result<(), ManageError>;
    fn delete_key(&mut self, key: RegKeyKind) -> Result<(), ManageError>;
    fn get_value(&self, key: RegKeyKind, name: &str) -> Result<Option<RegValue>, ManageError>;
    fn set_dword(&mut self, key: RegKeyKind, name: &str, value: u32) -> Result<(), ManageError>;
    fn delete_value(&mut self, key: RegKeyKind, name: &str) -> Result<(), ManageError>;
}

pub struct Win32PolicyStore;

impl PolicyStore for Win32PolicyStore {
    fn key_exists(&self, key: RegKeyKind) -> Result<bool, ManageError> {
        let mut handle = HKEY::default();
        // SAFETY: Static NUL-terminated subkey; handle closed immediately if opened.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                key.subkey(),
                0,
                KEY_QUERY_VALUE | KEY_WOW64_64KEY,
                &mut handle,
            )
        };
        if matches!(status, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
            return Ok(false);
        }
        if status.is_err() {
            return Err(ManageError::failed(format!(
                "cannot check registry key ({})",
                status.0
            )));
        }
        // SAFETY: Close handle opened above.
        unsafe {
            let _ = RegCloseKey(handle);
        }
        Ok(true)
    }

    fn ensure_key(&mut self, key: RegKeyKind) -> Result<(), ManageError> {
        let mut handle = HKEY::default();
        // SAFETY: Static NUL-terminated subkey; handle closed immediately if created/opened.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                key.subkey(),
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
            return Err(ManageError::failed(format!(
                "cannot create registry key ({})",
                status.0
            )));
        }
        // SAFETY: Close handle opened above.
        unsafe {
            let _ = RegCloseKey(handle);
        }
        Ok(())
    }

    fn delete_key(&mut self, key: RegKeyKind) -> Result<(), ManageError> {
        if key != RegKeyKind::InstallState {
            return Err(ManageError::failed("refusing to delete system policy key"));
        }
        // SAFETY: Deletes only the leaf `SOFTWARE\TailnetDesk\InstallState` subkey in 64-bit view.
        let status =
            unsafe { RegDeleteKeyExW(HKEY_LOCAL_MACHINE, key.subkey(), KEY_WOW64_64KEY.0, 0) };
        if matches!(status, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
            return Ok(());
        }
        if status.is_err() {
            return Err(ManageError::failed(format!(
                "cannot delete InstallState key ({})",
                status.0
            )));
        }
        Ok(())
    }

    fn get_value(&self, key: RegKeyKind, name: &str) -> Result<Option<RegValue>, ManageError> {
        let mut handle = HKEY::default();
        // SAFETY: Static NUL-terminated subkey; closed before returning.
        let open = unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                key.subkey(),
                0,
                KEY_QUERY_VALUE | KEY_WOW64_64KEY,
                &mut handle,
            )
        };
        if matches!(open, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
            return Ok(None);
        }
        if open.is_err() {
            return Err(ManageError::failed(format!(
                "cannot open registry key ({})",
                open.0
            )));
        }

        let wide_name = HSTRING::from(name);
        let mut ty = REG_VALUE_TYPE::default();
        let mut len = 0u32;
        // SAFETY: Query type and byte length first; handle closed before exit.
        let probe = unsafe {
            RegQueryValueExW(
                handle,
                &wide_name,
                None,
                Some(&mut ty),
                None,
                Some(&mut len),
            )
        };
        if matches!(probe, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
            unsafe {
                let _ = RegCloseKey(handle);
            }
            return Ok(None);
        }
        if probe.is_err() {
            unsafe {
                let _ = RegCloseKey(handle);
            }
            return Err(ManageError::failed(format!(
                "cannot query registry value ({})",
                probe.0
            )));
        }

        if ty != REG_DWORD || len != size_of::<u32>() as u32 {
            unsafe {
                let _ = RegCloseKey(handle);
            }
            return Ok(Some(RegValue::Other));
        }

        let mut buf = [0u8; 4];
        let mut buf_len = buf.len() as u32;
        // SAFETY: buf holds a 4-byte DWORD; handle closed immediately after.
        let read = unsafe {
            RegQueryValueExW(
                handle,
                &wide_name,
                None,
                Some(&mut ty),
                Some(buf.as_mut_ptr()),
                Some(&mut buf_len),
            )
        };
        unsafe {
            let _ = RegCloseKey(handle);
        }
        if read.is_err() {
            return Err(ManageError::failed(format!(
                "cannot read registry DWORD ({})",
                read.0
            )));
        }
        if ty != REG_DWORD || buf_len != 4 {
            return Ok(Some(RegValue::Other));
        }
        Ok(Some(RegValue::Dword(u32::from_le_bytes(buf))))
    }

    fn set_dword(&mut self, key: RegKeyKind, name: &str, value: u32) -> Result<(), ManageError> {
        let mut handle = HKEY::default();
        // SAFETY: Static NUL-terminated subkey; handle closed before returning.
        let open = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                key.subkey(),
                0,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE | KEY_WOW64_64KEY,
                None,
                &mut handle,
                None,
            )
        };
        if open.is_err() {
            return Err(ManageError::failed(format!(
                "cannot open registry key for write ({})",
                open.0
            )));
        }
        let data = value.to_le_bytes();
        let wide_name = HSTRING::from(name);
        // SAFETY: 4-byte DWORD payload; handle closed immediately after.
        let write = unsafe { RegSetValueExW(handle, &wide_name, 0, REG_DWORD, Some(&data)) };
        unsafe {
            let _ = RegCloseKey(handle);
        }
        if write.is_err() {
            return Err(ManageError::failed(format!(
                "cannot write registry DWORD ({})",
                write.0
            )));
        }
        Ok(())
    }

    fn delete_value(&mut self, key: RegKeyKind, name: &str) -> Result<(), ManageError> {
        let mut handle = HKEY::default();
        // SAFETY: Static NUL-terminated subkey; handle closed before returning.
        let open = unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                key.subkey(),
                0,
                KEY_SET_VALUE | KEY_WOW64_64KEY,
                &mut handle,
            )
        };
        if matches!(open, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
            return Ok(());
        }
        if open.is_err() {
            return Err(ManageError::failed(format!(
                "cannot open registry key for delete ({})",
                open.0
            )));
        }
        let wide_name = HSTRING::from(name);
        // SAFETY: handle is open with KEY_SET_VALUE and closed immediately after.
        let del = unsafe { RegDeleteValueW(handle, &wide_name) };
        unsafe {
            let _ = RegCloseKey(handle);
        }
        if matches!(del, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
            return Ok(());
        }
        if del.is_err() {
            return Err(ManageError::failed(format!(
                "cannot delete registry value ({})",
                del.0
            )));
        }
        Ok(())
    }
}

/// Only a previous TailnetDesk opt-in owns a restore baseline without an
/// explicit `AllowUacControl` value. An administrator's system-wide SAS policy
/// alone never grants this application UAC control.
pub fn test_legacy_consent(store: &impl PolicyStore) -> Result<bool, ManageError> {
    if !store.key_exists(RegKeyKind::InstallState)? {
        return Ok(false);
    }
    if store
        .get_value(RegKeyKind::InstallState, ALLOW_UAC_VALUE_NAME)?
        .is_some()
    {
        return Ok(false);
    }
    let Some(RegValue::Dword(prior)) =
        store.get_value(RegKeyKind::InstallState, PRIOR_VALUE_NAME)?
    else {
        return Ok(false);
    };
    let Some(RegValue::Dword(present)) =
        store.get_value(RegKeyKind::InstallState, PRESENT_VALUE_NAME)?
    else {
        return Ok(false);
    };
    if !matches!(prior, 0 | 2) || !matches!(present, 0 | 1) {
        return Ok(false);
    }
    Ok(store.get_value(RegKeyKind::Policy, SAS_VALUE_NAME)? == Some(RegValue::Dword(prior | 1)))
}

pub fn enable_service_policy(store: &mut impl PolicyStore) -> Result<(), ManageError> {
    let (present, prior) = match store.get_value(RegKeyKind::Policy, SAS_VALUE_NAME)? {
        None => (false, 0u32),
        Some(RegValue::Dword(v)) if matches!(v, 0..=3) => (true, v),
        Some(RegValue::Dword(_)) => return Err(ManageError::failed("Unknown policy value")),
        Some(RegValue::Other) => return Err(ManageError::failed("Unknown policy type")),
    };

    let has_marker = store.key_exists(RegKeyKind::InstallState)?;
    let has_prior_marker = has_marker
        && (store
            .get_value(RegKeyKind::InstallState, PRIOR_VALUE_NAME)?
            .is_some()
            || store
                .get_value(RegKeyKind::InstallState, PRESENT_VALUE_NAME)?
                .is_some());
    let has_explicit_uac = has_marker
        && store
            .get_value(RegKeyKind::InstallState, ALLOW_UAC_VALUE_NAME)?
            .is_some();

    if (prior & 1) != 0 {
        // SAS may already be enabled by an administrator or a prior installation.
        if !has_marker {
            store.ensure_key(RegKeyKind::InstallState)?;
        }
        if !has_explicit_uac {
            if let Err(err) = store.set_dword(RegKeyKind::InstallState, ALLOW_UAC_VALUE_NAME, 1) {
                if !has_marker {
                    let _ = store.delete_key(RegKeyKind::InstallState);
                }
                return Err(err);
            }
        }
        return Ok(());
    }

    if has_prior_marker {
        return Err(ManageError::failed("Policy changed externally"));
    }

    if !has_marker {
        store.ensure_key(RegKeyKind::InstallState)?;
    }

    let mut wrote_present = false;
    let mut wrote_prior = false;
    let mut wrote_uac = false;

    let write_res = (|| -> Result<(), ManageError> {
        store.set_dword(
            RegKeyKind::InstallState,
            PRESENT_VALUE_NAME,
            u32::from(present),
        )?;
        wrote_present = true;
        store.set_dword(RegKeyKind::InstallState, PRIOR_VALUE_NAME, prior)?;
        wrote_prior = true;
        if !has_explicit_uac {
            store.set_dword(RegKeyKind::InstallState, ALLOW_UAC_VALUE_NAME, 1)?;
            wrote_uac = true;
        }
        store.set_dword(RegKeyKind::Policy, SAS_VALUE_NAME, prior | 1)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        if !has_marker {
            let _ = store.delete_key(RegKeyKind::InstallState);
        } else {
            if wrote_present {
                let _ = store.delete_value(RegKeyKind::InstallState, PRESENT_VALUE_NAME);
            }
            if wrote_prior {
                let _ = store.delete_value(RegKeyKind::InstallState, PRIOR_VALUE_NAME);
            }
            if wrote_uac {
                let _ = store.delete_value(RegKeyKind::InstallState, ALLOW_UAC_VALUE_NAME);
            }
        }
        return Err(err);
    }

    Ok(())
}

pub fn restore_service_policy(store: &mut impl PolicyStore) -> Result<(), ManageError> {
    if !store.key_exists(RegKeyKind::InstallState)? {
        return Ok(());
    }
    let prior_val = store.get_value(RegKeyKind::InstallState, PRIOR_VALUE_NAME)?;
    let present_val = store.get_value(RegKeyKind::InstallState, PRESENT_VALUE_NAME)?;
    if prior_val.is_none() && present_val.is_none() {
        // Only the application policy was written; SAS belongs to the administrator.
        store.delete_key(RegKeyKind::InstallState)?;
        return Ok(());
    }

    if let (Some(RegValue::Dword(prior)), Some(RegValue::Dword(present))) = (prior_val, present_val)
    {
        if store.get_value(RegKeyKind::Policy, SAS_VALUE_NAME)? == Some(RegValue::Dword(prior | 1))
        {
            if present != 0 {
                store.set_dword(RegKeyKind::Policy, SAS_VALUE_NAME, prior)?;
            } else {
                store.delete_value(RegKeyKind::Policy, SAS_VALUE_NAME)?;
            }
        }
    }

    store.delete_key(RegKeyKind::InstallState)?;
    Ok(())
}
