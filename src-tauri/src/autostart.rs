//! Per-user startup. Never use argv[0], PATH or a caller-supplied executable.
use crate::state::R;
use std::path::{Path, PathBuf};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS},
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

/// A registry value as it is, whoever wrote it.
#[derive(Debug, Clone, PartialEq)]
struct Value {
    kind: REG_VALUE_TYPE,
    data: Vec<u8>,
}

/// `HKEY_CURRENT_USER`. Tests use a hive of their own.
struct Root(HKEY);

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
    fn open(root: &Root, path: PCWSTR, access: REG_SAM_FLAGS) -> R<Option<Self>> {
        let mut key = HKEY::default();
        // SAFETY: All callers use static, terminated paths and a valid out pointer.
        match unsafe { RegOpenKeyExW(root.0, path, 0, access | KEY_WOW64_64KEY, &mut key) } {
            ERROR_SUCCESS => Ok(Some(Self(key))),
            ERROR_FILE_NOT_FOUND => Ok(None),
            _ => Err(UNAVAILABLE.into()),
        }
    }

    fn create_run(root: &Root) -> R<Self> {
        let mut key = HKEY::default();
        // SAFETY: Only the fixed Run key of the live root may be created.
        unsafe {
            RegCreateKeyExW(
                root.0,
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

fn read(root: &Root, path: PCWSTR) -> R<Option<Value>> {
    let Some(key) = Key::open(root, path, KEY_QUERY_VALUE)? else {
        return Ok(None);
    };
    let mut data = vec![0u8; 1024];
    loop {
        let mut size = data.len() as u32;
        let mut kind = REG_VALUE_TYPE::default();
        // SAFETY: The buffer size is in bytes.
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
            ERROR_SUCCESS => {
                data.truncate(size as usize);
                return Ok(Some(Value { kind, data }));
            }
            // `size` is what it needs now. It always grows, so this ends.
            ERROR_MORE_DATA if size as usize > data.len() => data.resize(size as usize, 0),
            ERROR_FILE_NOT_FOUND => return Ok(None),
            _ => return Err(UNAVAILABLE.into()),
        }
    }
}

fn disabled_by_windows(root: &Root) -> R<bool> {
    // Task Manager can disable a Run item without deleting it. Never edit its approval.
    match read(root, APPROVED)? {
        None => Ok(false),
        Some(value) if value.kind == REG_BINARY => Ok(matches!(value.data.first(), Some(3 | 7))),
        Some(_) => Err(UNAVAILABLE.into()),
    }
}

pub(crate) fn is_auto_start_enabled() -> bool {
    let root = Root(HKEY_CURRENT_USER);
    read(&root, RUN).ok().flatten().is_some_and(|value| {
        value.kind == REG_SZ
            && executable().is_ok_and(|exe| matches_command(&value.data, &exe))
            && matches!(disabled_by_windows(&root), Ok(false))
    })
}

fn write(root: &Root, value: Option<&Value>) -> R<()> {
    if let Some(value) = value {
        let key = Key::create_run(root)?;
        // SAFETY: The value is passed as a bounded byte slice.
        unsafe { RegSetValueExW(key.0, NAME, 0, value.kind, Some(&value.data)) }
            .ok()
            .map_err(|_| UNAVAILABLE)?;
    } else if let Some(key) = Key::open(root, RUN, KEY_SET_VALUE)? {
        // SAFETY: Delete only our value, never the containing key.
        match unsafe { RegDeleteValueW(key.0, NAME) } {
            ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => {}
            _ => return Err(UNAVAILABLE.into()),
        }
    }
    Ok(())
}

pub(crate) fn change<T>(enabled: bool, persist: impl FnOnce() -> R<T>) -> R<T> {
    let root = Root(HKEY_CURRENT_USER);
    let next = if enabled {
        let data = reg_sz(&command(&executable()?));
        if disabled_by_windows(&root)? {
            return Err(
                "[td:autostart.disabled] Enable TailnetDesk in Windows Startup apps".into(),
            );
        }
        Some(Value { kind: REG_SZ, data })
    } else {
        None
    };
    replace(&root, next, persist)
}

/// The value has our name, so it is replaced whatever another program made of it.
fn replace<T>(root: &Root, next: Option<Value>, persist: impl FnOnce() -> R<T>) -> R<T> {
    let previous = read(root, RUN)?;
    if previous == next {
        return persist();
    }
    write(root, next.as_ref())?;
    let result = persist();
    // Preserve an intervening edit made by another process.
    if result.is_err() && read(root, RUN)? == next {
        write(root, previous.as_ref())?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::HSTRING;

    #[test]
    fn a_value_of_another_type_or_length_can_be_replaced_and_put_back() {
        let dir = std::env::temp_dir().join(format!("tnd-hive-{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&dir).unwrap();
        // A registry file that only this test sees. The startup of this PC stays as it is.
        let mut hive = HKEY::default();
        let file = HSTRING::from(dir.join("test.hiv").as_os_str());
        // SAFETY: The path outlives the call, and `hive` takes the new handle.
        unsafe { RegLoadAppKeyW(&file, &mut hive, KEY_ALL_ACCESS.0, 0, 0) }
            .ok()
            .unwrap();
        let hive = Key(hive);
        let root = Root(hive.0);

        let on = Value {
            kind: REG_SZ,
            data: reg_sz("on"),
        };
        for (kind, length) in [(REG_EXPAND_SZ, 8), (REG_DWORD, 4), (REG_SZ, 5000)] {
            // Windows adds the end of a text when it is missing.
            let mut data = vec![1; length];
            data[length - 2..].fill(0);
            let odd = Value { kind, data };
            for next in [Some(on.clone()), None] {
                write(&root, Some(&odd)).unwrap();
                // The preferences were not saved, so the old value comes back.
                let failed: R<()> = replace(&root, next.clone(), || Err("disk full".into()));
                assert_eq!(failed.unwrap_err(), "disk full");
                assert_eq!(read(&root, RUN).unwrap().as_ref(), Some(&odd));
                replace(&root, next.clone(), || Ok(())).unwrap();
                assert_eq!(read(&root, RUN).unwrap(), next);
            }
        }
        drop(hive);
        // Windows may still hold the file for a moment.
        let _ = std::fs::remove_dir_all(dir);
    }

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
