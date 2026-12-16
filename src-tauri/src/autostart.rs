//! Per-user startup. Never use argv[0], PATH or a caller-supplied executable.
use crate::state::R;
use std::path::{Path, PathBuf};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
        System::{Com::CoTaskMemFree, Registry::*},
        UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath, KF_FLAG_DEFAULT},
    },
};

const RUN: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const APPROVED: PCWSTR =
    w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run");
const NAME: PCWSTR = w!("TailnetDesk");
const UNAVAILABLE: &str = "[td:autostart.failed] Windows startup settings unavailable";
const NOT_INSTALLED: &str =
    "[td:autostart.notInstalled] Installed TailnetDesk executable not found";
pub(crate) const MINIMIZED: &str = "--minimized";

fn executable() -> R<PathBuf> {
    // SAFETY: Copy the shell-owned string before releasing its COM allocation.
    let path = unsafe {
        let value = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None)
            .map_err(|_| NOT_INSTALLED)?;
        let result = value.to_string();
        CoTaskMemFree(Some(value.0.cast()));
        PathBuf::from(result.map_err(|_| NOT_INSTALLED)?)
    };
    let exe = path.join(r"TailnetDesk\tailnet-desk.exe");
    if !exe.is_absolute() || !exe.is_file() {
        return Err(NOT_INSTALLED.into());
    }
    Ok(exe)
}

fn command(exe: &Path) -> String {
    format!("\"{}\" {MINIMIZED}", exe.display())
}

fn reg_sz(value: &str) -> Vec<u8> {
    value
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn matches_command(bytes: &[u8], exe: &Path) -> bool {
    let (pairs, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return false;
    }
    let units: Vec<_> = pairs.iter().copied().map(u16::from_le_bytes).collect();
    String::from_utf16(&units).is_ok_and(|s| {
        s.strip_suffix('\0')
            .is_some_and(|line| line.eq_ignore_ascii_case(&command(exe)))
    })
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: Each successful open transfers exactly one handle to Key.
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

impl Key {
    fn open(path: PCWSTR, access: REG_SAM_FLAGS) -> R<Option<Self>> {
        let mut key = HKEY::default();
        // SAFETY: All callers use static, terminated paths and a valid out pointer.
        match unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                path,
                0,
                access | KEY_WOW64_64KEY,
                &mut key,
            )
        } {
            ERROR_SUCCESS => Ok(Some(Self(key))),
            ERROR_FILE_NOT_FOUND => Ok(None),
            _ => Err(UNAVAILABLE.into()),
        }
    }

    fn create_run() -> R<Self> {
        let mut key = HKEY::default();
        // SAFETY: Only the fixed current-user Run key may be created.
        unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                RUN,
                0,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE | KEY_WOW64_64KEY,
                None,
                &mut key,
                None,
            )
            .ok()
            .map_err(|_| UNAVAILABLE)?;
        }
        Ok(Self(key))
    }
}

fn read(path: PCWSTR, expected: REG_VALUE_TYPE) -> R<Option<Vec<u8>>> {
    let Some(key) = Key::open(path, KEY_QUERY_VALUE)? else {
        return Ok(None);
    };
    let mut data = vec![0u8; 1024];
    let mut size = data.len() as u32;
    let mut kind = REG_VALUE_TYPE::default();
    // SAFETY: The buffer size is in bytes. Reject oversized or wrong-type values.
    match unsafe {
        RegQueryValueExW(
            key.0,
            NAME,
            None,
            Some(&mut kind),
            Some(data.as_mut_ptr()),
            Some(&mut size),
        )
    } {
        ERROR_SUCCESS if kind == expected => {
            data.truncate(size as usize);
            Ok(Some(data))
        }
        ERROR_FILE_NOT_FOUND => Ok(None),
        _ => Err(UNAVAILABLE.into()),
    }
}

fn disabled_by_windows() -> R<bool> {
    // Task Manager can disable a Run item without deleting it. Never edit its approval.
    Ok(read(APPROVED, REG_BINARY)?.is_some_and(|data| matches!(data.first(), Some(3 | 7))))
}

pub(crate) fn is_auto_start_enabled() -> bool {
    read(RUN, REG_SZ).ok().flatten().is_some_and(|bytes| {
        executable().is_ok_and(|exe| matches_command(&bytes, &exe))
            && matches!(disabled_by_windows(), Ok(false))
    })
}

fn write(value: Option<&[u8]>) -> R<()> {
    if let Some(value) = value {
        let key = Key::create_run()?;
        // SAFETY: A terminated UTF-16 string is passed as a bounded byte slice.
        unsafe { RegSetValueExW(key.0, NAME, 0, REG_SZ, Some(value)) }
            .ok()
            .map_err(|_| UNAVAILABLE)?;
    } else if let Some(key) = Key::open(RUN, KEY_SET_VALUE)? {
        // SAFETY: Delete only our value, never the containing key.
        match unsafe { RegDeleteValueW(key.0, NAME) } {
            ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => {}
            _ => return Err(UNAVAILABLE.into()),
        }
    }
    Ok(())
}

pub(crate) fn change<T>(enabled: bool, persist: impl FnOnce() -> R<T>) -> R<T> {
    let next = if enabled {
        let value = reg_sz(&command(&executable()?));
        if disabled_by_windows()? {
            return Err(
                "[td:autostart.disabled] Enable TailnetDesk in Windows Startup apps".into(),
            );
        }
        Some(value)
    } else {
        None
    };
    let previous = read(RUN, REG_SZ)?;
    if previous == next {
        return persist();
    }
    write(next.as_deref())?;
    let result = persist();
    // Preserve an intervening edit made by another process.
    if result.is_err() && read(RUN, REG_SZ)? == next {
        write(previous.as_deref())?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_requires_quoted_installed_path_and_exact_argument() {
        let exe = Path::new(r"C:\Program Files\TailnetDesk\tailnet-desk.exe");
        let line = command(exe);
        assert_eq!(
            line,
            r#""C:\Program Files\TailnetDesk\tailnet-desk.exe" --minimized"#
        );
        let bytes = reg_sz(&line);
        assert!(matches_command(&bytes, exe));
        assert!(!matches_command(&bytes[..bytes.len() - 1], exe));
        assert!(!matches_command(&bytes[..bytes.len() - 2], exe));
        assert!(!matches_command(&reg_sz(&line.replace('"', "")), exe));
        assert!(!matches_command(&reg_sz(&format!("{line} --other")), exe));
        assert!(!matches_command(
            &bytes,
            Path::new(r"C:\other\tailnet-desk.exe")
        ));
    }
}
