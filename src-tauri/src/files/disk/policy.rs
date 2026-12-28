//! Destination policy is stricter than the source-file policy. Check the raw
//! spelling before Path normalizes it, then verify the handles actually opened.
use super::{lock_existing_tree, File, OpenOptions, OpenOptionsExt, Path, PathBuf, Write, R};
use std::{fs, io::ErrorKind, os::windows::io::AsRawHandle};
use tailnet_desk_protocol::sanitize_transfer_filename;
use windows::{
    core::{GUID, PCWSTR},
    Win32::{
        Foundation::{ERROR_SHARING_VIOLATION, HANDLE},
        Storage::FileSystem::{
            FileIdInfo, GetDriveTypeW, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
            DELETE, FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_WRITE,
            FILE_ID_INFO, FILE_NAME_NORMALIZED,
        },
        System::Com::CoTaskMemFree,
        UI::Shell::{
            FOLDERID_CommonStartup, FOLDERID_ProgramData, FOLDERID_ProgramFiles,
            FOLDERID_ProgramFilesX86, FOLDERID_Startup, FOLDERID_Windows, SHGetKnownFolderPath,
            KF_FLAG_DONT_VERIFY,
        },
    },
};

pub(in crate::files) const UNAVAILABLE: &str =
    "[td:file.receiveDirUnavailable] Cannot use the selected download folder";
const INVALID: &str = "[td:file.receiveDirInvalid] Choose an existing local folder";
const PROTECTED: &str = "[td:file.receiveDirProtected] Choose a non-system folder";
// WinBase.h, also available with the optional WindowsProgramming bindings.
const DRIVE_FIXED: u32 = 3;

fn spelling(path: &Path) -> R<&str> {
    let raw = path.to_str().ok_or(INVALID)?;
    let bytes = raw.as_bytes();
    if bytes.len() < 4
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1..3] != *b":\\"
        || raw[3..]
            .split('\\')
            .any(|s| sanitize_transfer_filename(s).is_err())
    {
        return Err(INVALID.into());
    }
    Ok(raw)
}

fn fixed_drive(path: &Path) -> R<&str> {
    let raw = spelling(path)?;
    let drive = [u16::from(raw.as_bytes()[0]), 58, 92, 0];
    // SAFETY: GetDriveTypeW expects a terminated root including its trailing slash.
    if unsafe { GetDriveTypeW(PCWSTR(drive.as_ptr())) } != DRIVE_FIXED {
        return Err(INVALID.into());
    }
    Ok(&raw[..3])
}

fn final_path(file: &File) -> R<PathBuf> {
    let mut buf = vec![0u16; 32768];
    // SAFETY: The directory or file and the UTF-16 output slice are live for this call.
    let n = unsafe {
        GetFinalPathNameByHandleW(HANDLE(file.as_raw_handle()), &mut buf, FILE_NAME_NORMALIZED)
    } as usize;
    if n == 0 || n >= buf.len() {
        return Err(UNAVAILABLE.into());
    }
    let raw = String::from_utf16(&buf[..n]).map_err(|_| UNAVAILABLE)?;
    Ok(PathBuf::from(raw.strip_prefix(r"\\?\").ok_or(INVALID)?))
}

pub(super) fn identity(file: &File) -> R<FILE_ID_INFO> {
    let mut value = FILE_ID_INFO::default();
    // SAFETY: FileIdInfo takes exactly FILE_ID_INFO, allocated here as an output buffer.
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(file.as_raw_handle()),
            FileIdInfo,
            std::ptr::from_mut(&mut value).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .map_err(|_| UNAVAILABLE)?;
    if value.FileId.Identifier == [0; 16] {
        return Err(UNAVAILABLE.into());
    }
    Ok(value)
}

pub(in crate::files) fn known_folder(id: &GUID) -> R<PathBuf> {
    // SAFETY: Use the current user's known folders, and free the shell-owned
    // allocation even when its contents cannot be represented as UTF-8.
    unsafe {
        let raw = SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY, None).map_err(|_| UNAVAILABLE)?;
        let path = raw.to_string();
        CoTaskMemFree(Some(raw.0.cast()));
        path.map(PathBuf::from).map_err(|_| UNAVAILABLE.into())
    }
}

fn folded(path: &Path) -> PathBuf {
    let raw = path.as_os_str().to_string_lossy();
    PathBuf::from(raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_uppercase())
}

fn protected_paths() -> R<Vec<PathBuf>> {
    let mut paths = [
        FOLDERID_Windows,
        FOLDERID_ProgramFiles,
        FOLDERID_ProgramFilesX86,
        FOLDERID_ProgramData,
        FOLDERID_Startup,
        FOLDERID_CommonStartup,
    ]
    .iter()
    .map(known_folder)
    .collect::<R<Vec<_>>>()?;
    for key in [
        "SystemRoot",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "ProgramData",
    ] {
        if let Some(path) = std::env::var_os(key) {
            paths.push(path.into());
        }
    }
    let exe = std::env::current_exe().map_err(|_| UNAVAILABLE)?;
    paths.push(exe.parent().ok_or(UNAVAILABLE)?.to_owned());
    Ok(paths)
}

fn check_protected(path: &Path, actual: &Path, locks: &[File]) -> R<()> {
    let supplied = folded(path);
    let resolved = folded(actual);
    let ids = locks.iter().map(identity).collect::<R<Vec<_>>>()?;
    for denied in protected_paths()? {
        let prefix = folded(&denied);
        if supplied.starts_with(&prefix) || resolved.starts_with(&prefix) {
            return Err(PROTECTED.into());
        }
        // Handle short names and drive aliases without opening redirected
        // network folders or following junctions on the selected path.
        let name = prefix.to_str().ok_or(UNAVAILABLE)?;
        if name.as_bytes().get(1..3) == Some(b":\\") {
            let root = [u16::from(name.as_bytes()[0]), 58, 92, 0];
            // SAFETY: The local drive root is a terminated UTF-16 string.
            if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } == DRIVE_FIXED {
                if let Ok(file) = super::lock_directory(&denied) {
                    if ids.contains(&identity(&file)?) {
                        return Err(PROTECTED.into());
                    }
                }
            }
        }
    }
    Ok(())
}

// An absent Windows Downloads folder may be created as one leaf only.
// Pin its existing parent chain and apply the destination policy first.
pub(super) fn pin_service_parent(path: &Path) -> R<Vec<File>> {
    let drive = fixed_drive(path)?;
    let parent = path.parent().ok_or(INVALID)?;
    let locks = lock_existing_tree(parent)?.ok_or(UNAVAILABLE)?;
    let actual_parent = final_path(locks.last().ok_or(UNAVAILABLE)?)?;
    if folded(&final_path(locks.first().ok_or(UNAVAILABLE)?)?) != folded(Path::new(drive)) {
        return Err(INVALID.into());
    }
    check_protected(
        path,
        &actual_parent.join(path.file_name().ok_or(INVALID)?),
        &locks,
    )?;
    Ok(locks)
}

// A redirected Windows Downloads folder can be a drive itself. Pin that
// volume solely as the parent of the dedicated service inbox. Never return
// a Root for the drive, or allow it as a user-selected destination.
pub(super) fn pin_service_drive(target: &Path) -> R<File> {
    let drive = Path::new(fixed_drive(target)?);
    if target != drive.join("TailnetDesk") {
        return Err(INVALID.into());
    }
    let volume = super::lock_directory(drive)?;
    if folded(&final_path(&volume)?) != folded(drive) {
        return Err(INVALID.into());
    }
    check_protected(target, target, std::slice::from_ref(&volume))?;
    Ok(volume)
}

#[derive(Clone, PartialEq, Eq)]
pub(in crate::files) struct Root {
    pub path: PathBuf,
    id: FILE_ID_INFO,
}

impl Root {
    pub(super) fn open(path: &Path) -> R<(Self, Vec<File>)> {
        Self::if_present(path)?.ok_or_else(|| UNAVAILABLE.into())
    }

    pub(super) fn if_present(path: &Path) -> R<Option<(Self, Vec<File>)>> {
        let drive = fixed_drive(path)?;
        let Some(locks) = lock_existing_tree(path).map_err(|_| UNAVAILABLE)? else {
            return Ok(None);
        };
        let volume = locks.first().ok_or(UNAVAILABLE)?;
        let root = locks.last().ok_or(UNAVAILABLE)?;
        if folded(&final_path(volume)?) != folded(Path::new(drive)) {
            return Err(INVALID.into());
        }
        let actual = final_path(root)?;
        let normalized = spelling(&actual)?;
        if !normalized[..3].eq_ignore_ascii_case(drive) {
            return Err(INVALID.into());
        }
        check_protected(path, &actual, &locks)?;
        let id = identity(root)?;
        if id.VolumeSerialNumber != identity(volume)?.VolumeSerialNumber {
            return Err(INVALID.into());
        }
        Ok(Some((
            Self {
                path: path.to_owned(),
                id,
            },
            locks,
        )))
    }

    pub(super) fn recheck(&self) -> R<Vec<File>> {
        let (now, locks) = Self::open(&self.path)?;
        if now != *self {
            return Err(UNAVAILABLE.into());
        }
        Ok(locks)
    }

    pub(super) fn check_partial(&self, file: &File) -> R<()> {
        let locks = self.recheck()?;
        let parent = final_path(locks.last().ok_or(UNAVAILABLE)?)?;
        if final_path(file)?.parent() != Some(parent.as_path()) {
            return Err(UNAVAILABLE.into());
        }
        Ok(())
    }

    pub(in crate::files) fn probe(&self) -> R<()> {
        let path = self
            .path
            .join(format!("{}.tmp", crate::files::random_hex()));
        let mut file = OpenOptions::new()
            .write(true)
            .access_mode(FILE_GENERIC_WRITE.0 | DELETE.0)
            .create_new(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&path)
            .map_err(|_| UNAVAILABLE)?;
        file.write_all(b"TND")
            .and_then(|()| file.sync_all())
            .map_err(|_| UNAVAILABLE)?;
        drop(file);
        wait_until_gone(&path)
    }
}

/// A deleted file keeps its name while anything else has it open, which is common for a
/// moment after it was written. That says nothing about the folder.
fn wait_until_gone(path: &Path) -> R<()> {
    crate::storage::while_busy(|| match fs::symlink_metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => Err(ERROR_SHARING_VIOLATION.to_hresult().into()),
    })
    .map_err(|_| UNAVAILABLE.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_ambiguous_paths_before_normalization() {
        for path in [
            "",
            r"C:\",
            r"C:relative",
            r"\\host\share\dir",
            r"\\?\C:\dir",
            r"\\.\C:\dir",
            r"C:\a:stream",
            r"C:\a\..\dir",
            r"C:\.\dir",
            r"C:\dir.",
            r"C:\dir ",
            r"C:\COM1\dir",
            r"C:/dir",
            r"C:\a\\b",
        ] {
            assert!(spelling(Path::new(path)).is_err());
        }
        assert!(spelling(Path::new(r"D:\수신 폴더\문서")).is_ok());
        assert!(!folded(Path::new(r"C:\WindowsOld")).starts_with(folded(Path::new(r"c:\WINDOWS"))));
    }

    #[test]
    fn a_folder_is_not_refused_because_the_test_file_is_open_for_a_moment() {
        use crate::storage::refused;
        let path = std::env::temp_dir().join(format!("tnd-{}.tmp", crate::files::random_hex()));
        let deleted_but_open = || {
            let file = OpenOptions::new()
                .write(true)
                .access_mode(FILE_GENERIC_WRITE.0 | DELETE.0)
                .create_new(true)
                .share_mode(0)
                .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0)
                .open(&path)
                .unwrap();
            // Looking at the attributes is always allowed.
            let other = OpenOptions::new().access_mode(0x80).open(&path).unwrap();
            drop(file);
            other
        };
        let other = deleted_but_open();
        refused::then(move || drop(other));
        assert_eq!(wait_until_gone(&path), Ok(()));
        assert!(!refused::is_waiting());

        // A file that stays is still a reason to refuse the folder.
        let other = deleted_but_open();
        assert_eq!(wait_until_gone(&path), Err(UNAVAILABLE.into()));
        drop(other);
        assert_eq!(wait_until_gone(&path), Ok(()));
    }

    #[test]
    fn rejects_install_directory_without_a_write_probe() {
        let exe = std::env::current_exe().unwrap();
        assert!(Root::open(exe.parent().unwrap()).is_err());
    }
}
