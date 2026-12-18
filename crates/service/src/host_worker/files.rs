//! Viewer-to-host file receive engine for the service host.
//!
//! Security invariants:
//! - Strictly `DesktopKind::Default` and `!view_only` only (never writes on `Winlogon`/UAC).
//! - Known folder resolution passes the active console session's verified non-elevated user
//!   token handle directly to `SHGetKnownFolderPath` outside impersonation; every directory/file
//!   open, creation, write, rename, and delete impersonates that verified user token
//!   (`WTSQueryUserToken` + `ImpersonateLoggedOnUser` + fail-closed `RevertToSelf` RAII guard).
//! - Rejects reparse points on every path component, writes to a `CREATE_NEW` `.part` file
//!   with `FILE_FLAG_OPEN_REPARSE_POINT`, verifies full SHA-256 before atomic `FileRenameInfo`
//!   publication (never overwriting existing files), and removes `.part` on any failure/cancel.
mod console;
mod reveal;
mod selection;
pub(super) use reveal::handle_reveal_received_file;
use reveal::CompletedReceive;
pub use selection::serve_local_selection;

use super::{
    constant_time_eq, random_hex_128,
    session::{now_unix, read_packet, SessionShared, SessionSnapshot},
};
use crate::console_desktop;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write},
    net::Ipv4Addr,
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, OwnedHandle},
    },
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tailnet_desk_protocol::{
    decode_file_chunk, sanitize_transfer_filename, transfer_reason, DesktopKind, WireMessage,
    EXT_FILE_TRANSFER, FILE_CHUNK_SIZE, MAX_FILE_TRANSFER_BYTES,
};
use tailnet_desk_tailnet::{TailnetTlsStream, VerifiedPeer};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{timeout, Instant},
};
use windows::{
    core::{GUID, PCWSTR},
    Win32::{
        Foundation::{GetLastError, BOOLEAN, HANDLE},
        Security::{ImpersonateLoggedOnUser, RevertToSelf},
        Storage::FileSystem::{
            FileDispositionInfo, FileIdInfo, FileRenameInfo, GetDriveTypeW,
            GetFileInformationByHandle, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
            SetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, DELETE,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_WRITE, FILE_ID_INFO, FILE_NAME_NORMALIZED,
            FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_SHARE_READ, FILE_SHARE_WRITE,
            FILE_TRAVERSE,
        },
        System::Com::CoTaskMemFree,
        UI::Shell::{
            FOLDERID_CommonStartup, FOLDERID_Downloads, FOLDERID_ProgramData,
            FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86, FOLDERID_Startup, FOLDERID_Windows,
            SHGetKnownFolderPath, KF_FLAG_DONT_VERIFY,
        },
    },
};
use zeroize::Zeroizing;

const MAX_CONCURRENT_RECEIVES: usize = 2;
const ATTACH_EXPIRY: Duration = Duration::from_secs(30);
const STREAM_IDLE: Duration = Duration::from_secs(30);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(3);
const DRIVE_FIXED: u32 = 3;

static PUBLISH_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileError {
    pub(super) reason: String,
    pub(super) diag: Option<String>,
    pending_diag: Option<(&'static str, u32)>,
}

impl FileError {
    pub(super) fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            diag: None,
            pending_diag: None,
        }
    }

    pub(super) fn with_diag(reason: impl Into<String>, diag: Option<String>) -> Self {
        Self {
            reason: reason.into(),
            diag: transfer_reason::sanitize_diag(diag.as_deref()),
            pending_diag: None,
        }
    }

    fn recorded(reason: impl Into<String>, stage: &'static str, win32: u32) -> Self {
        let diag = crate::helper::console_user::record_file_diag(stage, win32);
        Self {
            reason: reason.into(),
            diag,
            pending_diag: None,
        }
    }

    fn stage(reason: impl Into<String>, stage: &'static str, win32: u32) -> Self {
        Self {
            reason: reason.into(),
            diag: transfer_reason::sanitize_diag(Some(&format!("{stage}:{win32}"))),
            pending_diag: Some((stage, win32)),
        }
    }

    fn flush_diag(mut self) -> Self {
        if let Some((stage, win32)) = self.pending_diag.take() {
            let _ = crate::helper::console_user::record_file_diag(stage, win32);
        }
        self
    }
}

impl From<&'static str> for FileError {
    fn from(reason: &'static str) -> Self {
        Self::new(reason)
    }
}

impl From<String> for FileError {
    fn from(reason: String) -> Self {
        Self::new(reason)
    }
}

fn io_win32(err: &std::io::Error) -> u32 {
    err.raw_os_error()
        .and_then(|code| u32::try_from(code).ok())
        .unwrap_or(0)
}

struct RevertGuard;

impl RevertGuard {
    fn enter(token: HANDLE) -> Result<Self, FileError> {
        // SAFETY: token is a live non-elevated console user token.
        unsafe { ImpersonateLoggedOnUser(token) }.map_err(|err| {
            let mut check = crate::helper::console_user::Check::new(
                "files",
                crate::current_session().unwrap_or(u32::MAX),
            );
            let _ = check.inspect(token);
            check.warn("impersonate", Some(&err));
            FileError::with_diag("Console user impersonation unavailable", check.last_diag())
        })?;
        Ok(Self)
    }
}

impl Drop for RevertGuard {
    fn drop(&mut self) {
        // SAFETY: Only constructed after ImpersonateLoggedOnUser succeeded.
        // Fail closed so a worker thread never leaks impersonated identity.
        if unsafe { RevertToSelf() }.is_err() {
            std::process::abort();
        }
    }
}

#[derive(Clone)]
pub(crate) enum FileActor {
    ConsoleUser(Arc<OwnedHandle>),
    #[cfg(test)]
    CurrentProcessForTest(PathBuf),
}

impl FileActor {
    fn query_active_console_user() -> Result<Self, FileError> {
        console::query().map(|token| Self::ConsoleUser(Arc::new(token)))
    }

    fn token_handle(&self) -> Option<HANDLE> {
        match self {
            Self::ConsoleUser(token) => Some(HANDLE(token.as_raw_handle())),
            #[cfg(test)]
            Self::CurrentProcessForTest(_) => None,
        }
    }

    fn with_context<T>(
        &self,
        action: impl FnOnce() -> Result<T, FileError>,
    ) -> Result<T, FileError> {
        let result = match self {
            Self::ConsoleUser(token) => {
                let _guard = RevertGuard::enter(HANDLE(token.as_raw_handle()))?;
                action()
            }
            #[cfg(test)]
            Self::CurrentProcessForTest(_) => action(),
        };
        // Flush any impersonated stage diagnostic after RevertGuard restores SYSTEM.
        result.map_err(FileError::flush_diag)
    }

    fn resolve_downloads_base(&self) -> Result<PathBuf, FileError> {
        match self {
            Self::ConsoleUser(token) => {
                let raw = HANDLE(token.as_raw_handle());
                // SAFETY: SHGetKnownFolderPath resolves the target user's Downloads folder
                // directly from their verified non-elevated token handle (outside thread
                // impersonation) and returns a CoTaskMem-allocated path.
                let path_str = unsafe {
                    // Resolve even if Downloads was deleted. Creation below happens only
                    // under the user token after all existing parents have been checked.
                    let ptr = SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DONT_VERIFY, raw)
                        .map_err(|err| {
                        FileError::recorded(
                            "User Downloads folder unavailable",
                            "known_downloads",
                            crate::helper::console_user::win32_code(Some(&err)),
                        )
                    })?;
                    let text = ptr.to_string();
                    CoTaskMemFree(Some(ptr.0.cast()));
                    text.map_err(|_| {
                        FileError::recorded("Invalid Downloads path", "downloads_utf", 0)
                    })?
                };
                if path_str.is_empty() {
                    return Err(FileError::recorded(
                        "Empty Downloads path",
                        "downloads_empty",
                        0,
                    ));
                }
                Ok(PathBuf::from(path_str))
            }
            #[cfg(test)]
            Self::CurrentProcessForTest(dir) => Ok(dir.clone()),
        }
    }
}

fn is_reparse_meta(meta: &fs::Metadata) -> bool {
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
}

fn check_handle_not_reparse(file: &File) -> Result<BY_HANDLE_FILE_INFORMATION, FileError> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file handle is open and valid.
    unsafe {
        GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info).map_err(|err| {
            FileError::stage(
                "Cannot inspect file handle",
                "handle_info",
                crate::helper::console_user::win32_code(Some(&err)),
            )
        })?;
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(FileError::stage(
            "Reparse point rejected",
            "reparse_handle",
            0,
        ));
    }
    Ok(info)
}

fn validate_local_path(path: &Path) -> Result<(), FileError> {
    let mut parts = path.components();
    if !matches!(
        parts.next(),
        Some(Component::Prefix(p))
            if matches!(
                p.kind(),
                std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)
            )
    ) || parts.next() != Some(Component::RootDir)
        || !parts
            .all(|c| matches!(c, Component::Normal(name) if !name.to_string_lossy().contains(':')))
    {
        return Err(FileError::stage(
            "Local directory path required",
            "local_path",
            0,
        ));
    }
    Ok(())
}

fn fixed_drive_root(path: &Path) -> Result<String, FileError> {
    validate_local_path(path)?;
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return Err(FileError::stage(
            "Local directory path required",
            "local_path",
            0,
        ));
    };
    let letter = match prefix.kind() {
        std::path::Prefix::Disk(b) | std::path::Prefix::VerbatimDisk(b)
            if b.is_ascii_alphabetic() =>
        {
            b.to_ascii_uppercase()
        }
        _ => {
            return Err(FileError::stage(
                "Local directory path required",
                "local_path",
                0,
            ))
        }
    };
    let drive = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: GetDriveTypeW expects a NUL-terminated drive root with trailing backslash.
    let drive_type = unsafe { GetDriveTypeW(PCWSTR(drive.as_ptr())) };
    if drive_type != DRIVE_FIXED {
        return Err(FileError::stage(
            "Fixed local drive required",
            "drive_type",
            drive_type,
        ));
    }
    Ok(format!("{}:\\", char::from(letter)))
}

fn final_path(file: &File) -> Result<PathBuf, FileError> {
    let mut buf = vec![0u16; 32768];
    // SAFETY: The handle and UTF-16 output slice remain valid for the duration of this call.
    let n = unsafe {
        GetFinalPathNameByHandleW(HANDLE(file.as_raw_handle()), &mut buf, FILE_NAME_NORMALIZED)
    } as usize;
    if n == 0 || n >= buf.len() {
        // SAFETY: Retrieves the thread's last Win32 error code immediately after failure.
        let win32 = if n == 0 {
            unsafe { GetLastError().0 }
        } else {
            0
        };
        return Err(FileError::stage(
            "Cannot resolve destination final path",
            "final_path",
            win32,
        ));
    }
    let raw = String::from_utf16(&buf[..n]).map_err(|_| {
        FileError::stage("Cannot decode destination final path", "final_path_utf", 0)
    })?;
    let stripped = raw
        .strip_prefix(r"\\?\")
        .ok_or_else(|| FileError::stage("Local directory path required", "final_path_prefix", 0))?;
    let resolved = PathBuf::from(stripped);
    fixed_drive_root(&resolved)?;
    Ok(resolved)
}

fn file_id(file: &File) -> Result<FILE_ID_INFO, FileError> {
    let mut value = FILE_ID_INFO::default();
    // SAFETY: FileIdInfo writes exactly one FILE_ID_INFO structure.
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(file.as_raw_handle()),
            FileIdInfo,
            std::ptr::from_mut(&mut value).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .map_err(|err| {
        FileError::stage(
            "Cannot inspect destination identity",
            "file_id",
            crate::helper::console_user::win32_code(Some(&err)),
        )
    })?;
    if value.FileId.Identifier == [0; 16] {
        return Err(FileError::stage(
            "Cannot inspect destination identity",
            "file_id_zero",
            0,
        ));
    }
    Ok(value)
}

fn folded(path: &Path) -> PathBuf {
    let raw = path.as_os_str().to_string_lossy();
    PathBuf::from(raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_uppercase())
}

fn known_folder(
    id: &GUID,
    token: Option<HANDLE>,
    stage: &'static str,
) -> Result<PathBuf, FileError> {
    // SAFETY: SHGetKnownFolderPath returns a CoTaskMem-allocated path freed immediately.
    unsafe {
        let raw = SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY, token.unwrap_or_default())
            .map_err(|err| {
                FileError::recorded(
                    "Protected folder lookup unavailable",
                    stage,
                    crate::helper::console_user::win32_code(Some(&err)),
                )
            })?;
        let path = raw.to_string();
        CoTaskMemFree(Some(raw.0.cast()));
        path.map(PathBuf::from).map_err(|_| {
            FileError::recorded("Protected folder lookup unavailable", "known_folder_utf", 0)
        })
    }
}

fn protected_paths(user_token: Option<HANDLE>) -> Result<Vec<PathBuf>, FileError> {
    let mut paths = [
        (FOLDERID_Windows, None, "known_windows"),
        (FOLDERID_ProgramFiles, None, "known_program_files"),
        (FOLDERID_ProgramFilesX86, None, "known_program_files_wow"),
        (FOLDERID_ProgramData, None, "known_program_data"),
        (FOLDERID_CommonStartup, None, "known_common_startup"),
        (FOLDERID_Startup, user_token, "known_startup"),
    ]
    .iter()
    .map(|(id, token, stage)| known_folder(id, *token, stage))
    .collect::<Result<Vec<_>, _>>()?;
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
    let exe = std::env::current_exe().map_err(|err| {
        FileError::recorded(
            "Install directory unavailable",
            "current_exe",
            io_win32(&err),
        )
    })?;
    paths.push(
        exe.parent()
            .ok_or_else(|| FileError::recorded("Install directory unavailable", "exe_parent", 0))?
            .to_owned(),
    );
    Ok(paths)
}

fn check_protected(
    supplied: &Path,
    actual: &Path,
    locks: &[File],
    protected: &[PathBuf],
) -> Result<(), FileError> {
    let supplied_folded = folded(supplied);
    let actual_folded = folded(actual);
    let ids = locks.iter().map(file_id).collect::<Result<Vec<_>, _>>()?;
    for denied in protected {
        let prefix = folded(denied);
        if supplied_folded.starts_with(&prefix) || actual_folded.starts_with(&prefix) {
            return Err(FileError::stage(
                "Protected system folder rejected",
                "protected_dir",
                0,
            ));
        }
        if ids.is_empty() {
            continue;
        }
        // Catch 8.3 short names or drive aliases without following reparse points.
        let Some(name) = prefix.to_str() else {
            continue;
        };
        if name.as_bytes().get(1..3) == Some(b":\\") {
            let root = [
                u16::from(name.as_bytes()[0]),
                u16::from(b':'),
                u16::from(b'\\'),
                0,
            ];
            // SAFETY: Local drive root is a NUL-terminated UTF-16 string.
            if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } == DRIVE_FIXED {
                if let Ok(file) = lock_directory(denied) {
                    if let Ok(denied_id) = file_id(&file) {
                        if ids.contains(&denied_id) {
                            return Err(FileError::stage(
                                "Protected system folder rejected",
                                "protected_dir_id",
                                0,
                            ));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn open_or_create_dir(dir: &Path) -> Result<File, FileError> {
    match fs::symlink_metadata(dir) {
        Ok(_) => lock_directory(dir),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if dir.parent().is_some() {
                match fs::create_dir(dir) {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                    Err(e) => {
                        return Err(FileError::stage(
                            "Cannot create downloads folder",
                            "create_dir",
                            io_win32(&e),
                        ))
                    }
                }
            }
            lock_directory(dir)
        }
        Err(e) => Err(FileError::stage(
            "Cannot inspect destination directory",
            "stat_dir",
            io_win32(&e),
        )),
    }
}

fn lock_directory(path: &Path) -> Result<File, FileError> {
    let dir = OpenOptions::new()
        // An attributes-only handle does not deny directory renames on Windows.
        .access_mode(FILE_READ_ATTRIBUTES.0 | FILE_TRAVERSE.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
        .open(path)
        .map_err(|e| {
            FileError::stage(
                "Cannot open destination directory",
                "open_dir",
                io_win32(&e),
            )
        })?;
    let meta = dir.metadata().map_err(|e| {
        FileError::stage(
            "Cannot inspect destination directory",
            "dir_meta",
            io_win32(&e),
        )
    })?;
    if !meta.is_dir() || is_reparse_meta(&meta) {
        return Err(FileError::stage(
            "Destination directory is redirected or invalid",
            "reparse_dir",
            0,
        ));
    }
    check_handle_not_reparse(&dir)?;
    Ok(dir)
}

struct VerifiedDownloads {
    actor: FileActor,
    dir_path: PathBuf,
    final_dir_path: PathBuf,
    _locks: Vec<File>,
}

impl VerifiedDownloads {
    fn open(actor: FileActor) -> Result<Self, FileError> {
        // Resolve known folders outside impersonation by passing the verified
        // non-elevated user token directly to SHGetKnownFolderPath.
        let base = actor.resolve_downloads_base()?;
        let drive = fixed_drive_root(&base).map_err(FileError::flush_diag)?;
        let target = base.join("TailnetDesk");
        let protected = protected_paths(actor.token_handle())?;
        // Reject protected system and install directories before opening or creating leaves.
        check_protected(&base, &base, &[], &protected).map_err(FileError::flush_diag)?;
        check_protected(&target, &target, &[], &protected).map_err(FileError::flush_diag)?;
        let (dir_path, final_dir_path, locks) = actor.with_context(|| {
            // Pin parents before creating either leaf, then open the result without
            // following reparse points. Do not synthesize missing profile ancestors.
            let mut locks = Vec::new();
            let ancestors: Vec<_> = base.ancestors().skip(1).collect();
            for ancestor in ancestors.into_iter().rev() {
                locks.push(lock_directory(ancestor)?);
            }
            if let (Some(volume), Some(parent_lock)) = (locks.first(), locks.last()) {
                if folded(&final_path(volume)?) != folded(Path::new(&drive)) {
                    return Err(FileError::stage(
                        "Fixed local drive required",
                        "volume_mismatch",
                        0,
                    ));
                }
                let actual_parent = final_path(parent_lock)?;
                if fixed_drive_root(&actual_parent)? != drive {
                    return Err(FileError::stage(
                        "Fixed local drive required",
                        "parent_drive",
                        0,
                    ));
                }
                let candidate_base = actual_parent.join(base.file_name().ok_or_else(|| {
                    FileError::stage("Local directory path required", "base_name", 0)
                })?);
                check_protected(&base, &candidate_base, &locks, &protected)?;
                check_protected(
                    &target,
                    &candidate_base.join("TailnetDesk"),
                    &locks,
                    &protected,
                )?;
            }

            locks.push(open_or_create_dir(&base)?);
            let volume_id = file_id(locks.first().ok_or_else(|| {
                FileError::stage("Cannot open destination directory", "missing_volume", 0)
            })?)?;
            if folded(&final_path(locks.first().unwrap())?) != folded(Path::new(&drive)) {
                return Err(FileError::stage(
                    "Fixed local drive required",
                    "volume_mismatch",
                    0,
                ));
            }
            let actual_base = final_path(locks.last().unwrap())?;
            if fixed_drive_root(&actual_base)? != drive
                || file_id(locks.last().unwrap())?.VolumeSerialNumber
                    != volume_id.VolumeSerialNumber
            {
                return Err(FileError::stage(
                    "Fixed local drive required",
                    "base_volume",
                    0,
                ));
            }
            check_protected(&base, &actual_base, &locks, &protected)?;
            check_protected(
                &target,
                &actual_base.join("TailnetDesk"),
                &locks,
                &protected,
            )?;

            locks.push(open_or_create_dir(&target)?);
            let actual_target = final_path(locks.last().unwrap())?;
            if fixed_drive_root(&actual_target)? != drive
                || file_id(locks.last().unwrap())?.VolumeSerialNumber
                    != volume_id.VolumeSerialNumber
                || actual_target
                    .parent()
                    .is_none_or(|p| folded(p) != folded(&actual_base))
            {
                return Err(FileError::stage(
                    "Fixed local drive required",
                    "target_volume",
                    0,
                ));
            }
            check_protected(&target, &actual_target, &locks, &protected)?;
            Ok((target, actual_target, locks))
        })?;
        Ok(Self {
            actor,
            dir_path,
            final_dir_path,
            _locks: locks,
        })
    }

    fn available_name(&self, original: &str) -> Result<String, FileError> {
        let safe = sanitize_transfer_filename(original).map_err(|_| "Unsafe file name")?;
        let path = Path::new(&safe);
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or("Invalid file name")?;
        let ext = &safe[stem.len()..];
        for n in 0..=9999 {
            let candidate = if n == 0 {
                safe.clone()
            } else {
                let suffix = format!(" ({n}){ext}");
                let mut utf16 = suffix.encode_utf16().count();
                let count = 200usize.saturating_sub(suffix.chars().count());
                let base: String = stem
                    .chars()
                    .take(count)
                    .take_while(|ch| {
                        utf16 += ch.len_utf16();
                        utf16 <= 255
                    })
                    .collect();
                let built = format!("{base}{suffix}");
                sanitize_transfer_filename(&built).map_err(|_| "Invalid collision name")?
            };
            match fs::symlink_metadata(self.final_dir_path.join(&candidate)) {
                Ok(_) => continue,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(candidate),
                Err(e) => {
                    return Err(FileError::stage(
                        "Cannot inspect destination file",
                        "stat_dest",
                        io_win32(&e),
                    ))
                }
            }
        }
        Err(FileError::stage(
            "Too many files with this name",
            "collision_limit",
            0,
        ))
    }
}

pub(crate) struct PartialFile {
    downloads: VerifiedDownloads,
    part_path: PathBuf,
    file: Option<File>,
    hash: Sha256,
    written: u64,
    expected: u64,
    published: bool,
}

fn verify_partial_in_dir(file: &File, expected_dir: &Path) -> Result<(), FileError> {
    check_handle_not_reparse(file)?;
    if final_path(file)?
        .parent()
        .is_none_or(|p| folded(p) != folded(expected_dir))
    {
        return Err(FileError::stage(
            "Partial file location changed",
            "part_parent",
            0,
        ));
    }
    Ok(())
}

impl PartialFile {
    pub(crate) fn create(
        actor: FileActor,
        file_name: &str,
        expected: u64,
    ) -> Result<(Self, String), FileError> {
        if expected > MAX_FILE_TRANSFER_BYTES {
            return Err("File too large".into());
        }
        sanitize_transfer_filename(file_name).map_err(|_| "Unsafe file name")?;
        let downloads = VerifiedDownloads::open(actor)?;
        let (file, part_path, saved) = downloads.actor.with_context(|| {
            let saved = downloads.available_name(file_name)?;
            let part_path = downloads
                .final_dir_path
                .join(format!("{}.part", random_hex_128()));
            let file = OpenOptions::new()
                .write(true)
                .access_mode(FILE_GENERIC_WRITE.0 | FILE_READ_ATTRIBUTES.0 | DELETE.0)
                .create_new(true)
                .share_mode(0)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
                .open(&part_path)
                .map_err(|e| {
                    FileError::stage("Cannot create partial file", "create_part", io_win32(&e))
                })?;
            if let Err(err) = verify_partial_in_dir(&file, &downloads.final_dir_path) {
                let _ = mark_for_deletion(&file);
                return Err(err);
            }
            Ok((file, part_path, saved))
        })?;
        Ok((
            Self {
                downloads,
                part_path,
                file: Some(file),
                hash: Sha256::new(),
                written: 0,
                expected,
                published: false,
            },
            saved,
        ))
    }

    pub(crate) fn append(&mut self, offset: u64, data: &[u8]) -> Result<(), FileError> {
        if data.is_empty()
            || offset != self.written
            || data.len() as u64 > self.expected.saturating_sub(self.written)
        {
            return Err("Invalid file chunk".into());
        }
        let file = self.file.as_mut().ok_or("Partial file closed")?;
        self.downloads.actor.with_context(|| {
            file.write_all(data).map_err(|e| {
                FileError::stage("Cannot write partial file", "write_part", io_win32(&e))
            })
        })?;
        self.hash.update(data);
        self.written += data.len() as u64;
        Ok(())
    }

    pub(crate) fn verify(&self, expected_sha256_hex: &str) -> Result<(), FileError> {
        let actual = format!("{:x}", self.hash.clone().finalize());
        let expected_lower = expected_sha256_hex.to_ascii_lowercase();
        if self.written != self.expected
            || !constant_time_eq(actual.as_bytes(), expected_lower.as_bytes())
        {
            return Err("File size or SHA-256 mismatch".into());
        }
        let file = self.file.as_ref().ok_or("Partial file closed")?;
        self.downloads.actor.with_context(|| {
            file.sync_all().map_err(|e| {
                FileError::stage("Cannot flush partial file", "sync_part", io_win32(&e))
            })
        })
    }

    pub(crate) fn publish(
        mut self,
        file_name: &str,
        begin_commit: impl FnOnce() -> Result<(), FileError>,
    ) -> Result<String, FileError> {
        let _publish_guard = PUBLISH_LOCK.lock().map_err(|_| "Downloads unavailable")?;
        let file = self.file.as_ref().ok_or("Partial file closed")?;
        let saved = self.downloads.actor.with_context(|| {
            // Re-verify destination directory and partial handle are not reparse points
            // and still resolve to the exact verified final directory.
            let dir_recheck = lock_directory(&self.downloads.dir_path)?;
            if folded(&final_path(&dir_recheck)?) != folded(&self.downloads.final_dir_path) {
                return Err(FileError::stage(
                    "Destination directory changed",
                    "dest_dir_changed",
                    0,
                ));
            }
            verify_partial_in_dir(file, &self.downloads.final_dir_path)?;
            let saved = self.downloads.available_name(file_name)?;
            let dest = self.downloads.final_dir_path.join(&saved);
            let wide: Vec<u16> = dest.as_os_str().encode_wide().collect();
            let name_len = wide.len() * size_of::<u16>();
            let size = size_of::<FILE_RENAME_INFO>() + name_len;
            // Zeroed ReplaceIfExists ensures we never overwrite an existing file.
            let mut record =
                vec![FILE_RENAME_INFO::default(); size.div_ceil(size_of::<FILE_RENAME_INFO>())];
            record[0].FileNameLength = name_len as u32;
            let base = record.as_mut_ptr().cast::<u8>();

            begin_commit()?;

            // SAFETY: record is aligned for FILE_RENAME_INFO and sized to hold the full
            // UTF-16 destination path + NUL terminator.
            unsafe {
                let target = base
                    .add(std::mem::offset_of!(FILE_RENAME_INFO, FileName))
                    .cast::<u16>();
                std::ptr::copy_nonoverlapping(wide.as_ptr(), target, wide.len());
                target.add(wide.len()).write(0);
                SetFileInformationByHandle(
                    HANDLE(file.as_raw_handle()),
                    FileRenameInfo,
                    base.cast(),
                    size as u32,
                )
            }
            .map_err(|err| {
                FileError::stage(
                    "Cannot publish received file",
                    "publish_rename",
                    crate::helper::console_user::win32_code(Some(&err)),
                )
            })?;
            Ok(saved)
        })?;
        self.published = true;
        Ok(saved)
    }

    #[cfg(test)]
    fn part_path(&self) -> &Path {
        &self.part_path
    }
}

fn mark_for_deletion(file: &File) -> Result<(), FileError> {
    let info = FILE_DISPOSITION_INFO {
        DeleteFile: BOOLEAN(1),
    };
    // SAFETY: The open file grants DELETE. The disposition is applied to this handle only.
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            std::ptr::from_ref(&info).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    }
    .map_err(|err| {
        FileError::stage(
            "Partial cleanup failed",
            "mark_delete",
            crate::helper::console_user::win32_code(Some(&err)),
        )
    })
}

fn delete_matching_partial(path: &Path, expected: FileIdentity) -> Result<(), FileError> {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0 | DELETE.0)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .map_err(|_| "Partial unavailable")?;
    if FileIdentity::from_handle(&file)? != expected {
        return Err("Partial identity changed".into());
    }
    // Do not resolve the path a second time after verifying the reopened handle.
    mark_for_deletion(&file)
}

impl Drop for PartialFile {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        let result = self.downloads.actor.with_context(|| {
            let Some(file) = self.file.take() else {
                return Ok(());
            };
            if mark_for_deletion(&file).is_ok() {
                return Ok(());
            }
            let expected = FileIdentity::from_handle(&file)?;
            drop(file);
            delete_matching_partial(&self.part_path, expected)
        });
        if result.is_err() {
            tracing::warn!("partial cleanup incomplete");
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    volume: u32,
    high: u32,
    low: u32,
}

impl FileIdentity {
    fn from_handle(file: &File) -> Result<Self, FileError> {
        let info = check_handle_not_reparse(file)?;
        Ok(Self {
            volume: info.dwVolumeSerialNumber,
            high: info.nFileIndexHigh,
            low: info.nFileIndexLow,
        })
    }
}

struct PendingTransfer {
    instance_id: u64,
    session_id: String,
    peer_id: String,
    tailnet_name: String,
    peer_ip: Ipv4Addr,
    token_digest: Option<Zeroizing<[u8; 32]>>,
    expires_at: Instant,
    attach_tx: Option<oneshot::Sender<TailnetTlsStream>>,
    cancel_tx: watch::Sender<bool>,
    sealed: bool,
    session_ended: bool,
}

impl PendingTransfer {
    fn request_cancel(&mut self) {
        self.token_digest.take();
        if !self.sealed {
            let _ = self.cancel_tx.send_replace(true);
        }
    }
}

#[derive(Default, Clone)]
pub(crate) struct FileTransferRegistry {
    state: Arc<Mutex<RegistryState>>,
}

#[derive(Default)]
struct RegistryState {
    last_instance: u64,
    active: HashMap<String, PendingTransfer>,
    completed: VecDeque<CompletedReceive>,
    reveal_times: HashMap<String, VecDeque<Instant>>,
}

pub(crate) struct RegisteredTransfer {
    slot: ReceiveSlot,
    pub(crate) attach_rx: oneshot::Receiver<TailnetTlsStream>,
    pub(crate) cancel_rx: watch::Receiver<bool>,
}

// Only the async owner releases the reservation. A detached disk task keeps
// the instance number, never the slot itself.
struct ReceiveSlot {
    registry: FileTransferRegistry,
    transfer_id: String,
    instance_id: u64,
}

impl Drop for ReceiveSlot {
    fn drop(&mut self) {
        let active = &mut self.registry.lock().active;
        if active
            .get(&self.transfer_id)
            .is_some_and(|e| e.instance_id == self.instance_id)
        {
            active.remove(&self.transfer_id);
        }
    }
}

impl FileTransferRegistry {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, RegistryState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn register(
        &self,
        session_id: &str,
        peer: &VerifiedPeer,
        transfer_id: String,
        token: Zeroizing<String>,
    ) -> Result<RegisteredTransfer, String> {
        let mut state = self.lock();
        let now = Instant::now();
        // Keep cancelled IDs reserved until their owning task has released them.
        if state.active.len() >= MAX_CONCURRENT_RECEIVES || state.active.contains_key(&transfer_id)
        {
            return Err("File transfer busy".into());
        }
        let instance_id = state
            .last_instance
            .checked_add(1)
            .ok_or_else(|| "Transfer instance limit reached".to_owned())?;
        state.last_instance = instance_id;
        let (attach_tx, attach_rx) = oneshot::channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let token_digest = Zeroizing::new(<[u8; 32]>::from(Sha256::digest(token.as_bytes())));
        state.active.insert(
            transfer_id.clone(),
            PendingTransfer {
                instance_id,
                session_id: session_id.to_owned(),
                peer_id: peer.peer_id.clone(),
                tailnet_name: peer.tailnet_name.clone(),
                peer_ip: peer.tailscale_ip,
                token_digest: Some(token_digest),
                expires_at: now + ATTACH_EXPIRY,
                attach_tx: Some(attach_tx),
                cancel_tx,
                sealed: false,
                session_ended: false,
            },
        );
        Ok(RegisteredTransfer {
            slot: ReceiveSlot {
                registry: self.clone(),
                transfer_id,
                instance_id,
            },
            attach_rx,
            cancel_rx,
        })
    }

    fn claim_attach(
        &self,
        session_id: &str,
        transfer_id: &str,
        token: &str,
        peer: &VerifiedPeer,
        desktop_default: bool,
    ) -> Result<oneshot::Sender<TailnetTlsStream>, String> {
        if !desktop_default || peer.is_expired(now_unix()) {
            return Err("File stream not allowed in current desktop state".into());
        }
        let active = &mut self.lock().active;
        let entry = active
            .get_mut(transfer_id)
            .ok_or_else(|| "Unknown transfer".to_owned())?;
        if entry.session_id != session_id
            || entry.peer_id != peer.peer_id
            || entry.tailnet_name != peer.tailnet_name
            || entry.peer_ip != peer.tailscale_ip
            || entry.sealed
            || *entry.cancel_tx.borrow()
            || Instant::now() >= entry.expires_at
        {
            return Err("Unauthorized or expired file stream".into());
        }
        let supplied_digest = Zeroizing::new(<[u8; 32]>::from(Sha256::digest(token.as_bytes())));
        let valid_token = entry
            .token_digest
            .as_ref()
            .is_some_and(|expected| constant_time_eq(&expected[..], &supplied_digest[..]));
        if !valid_token {
            return Err("Invalid file transfer token".into());
        }
        // Single-use: consume token digest immediately upon first valid attach.
        entry.token_digest.take();
        entry
            .attach_tx
            .take()
            .ok_or_else(|| "Stream already attached".to_owned())
    }

    /// Validates peer identity, desktop/session state, expiry, and constant-time one-use token,
    /// then delivers the auxiliary TLS stream to the waiting receive task.
    pub(crate) fn attach_stream(
        &self,
        session_id: &str,
        transfer_id: &str,
        token: &str,
        peer: &VerifiedPeer,
        desktop_default: bool,
        stream: TailnetTlsStream,
    ) -> Result<(), String> {
        let tx = self.claim_attach(session_id, transfer_id, token, peer, desktop_default)?;
        tx.send(stream)
            .map_err(|_| "File receive task already ended".to_owned())
    }

    pub(super) fn has_receive(&self, session_id: &str, transfer_id: &str) -> bool {
        self.lock()
            .active
            .get(transfer_id)
            .is_some_and(|entry| entry.session_id == session_id)
    }

    pub(crate) fn cancel_transfer(&self, session_id: &str, transfer_id: &str) {
        let active = &mut self.lock().active;
        if let Some(entry) = active
            .get_mut(transfer_id)
            .filter(|e| e.session_id == session_id)
        {
            entry.request_cancel();
        }
    }

    pub(crate) fn cancel_session(&self, session_id: &str) {
        let mut state = self.lock();
        state.completed.retain(|e| e.session_id != session_id);
        state.reveal_times.remove(session_id);
        for entry in state
            .active
            .values_mut()
            .filter(|e| e.session_id == session_id)
        {
            entry.session_ended = true;
            entry.request_cancel();
        }
    }

    pub(crate) fn cancel_all(&self) {
        let mut state = self.lock();
        state.completed.clear();
        state.reveal_times.clear();
        for entry in state.active.values_mut() {
            entry.session_ended = true;
            entry.request_cancel();
        }
    }

    fn begin_commit(
        &self,
        session_id: &str,
        transfer_id: &str,
        instance_id: u64,
    ) -> Result<(), String> {
        let active = &mut self.lock().active;
        let entry = active
            .get_mut(transfer_id)
            .filter(|e| e.session_id == session_id && e.instance_id == instance_id)
            .ok_or_else(|| "Transfer missing".to_owned())?;
        if entry.sealed || *entry.cancel_tx.borrow() {
            return Err("Cancelled".into());
        }
        entry.sealed = true;
        Ok(())
    }

    fn is_cancelled(&self, transfer_id: &str, instance_id: u64) -> bool {
        self.lock()
            .active
            .get(transfer_id)
            .is_none_or(|e| e.instance_id != instance_id || *e.cancel_tx.borrow())
    }
}

pub(crate) fn validate_file_offer(
    offer: &IncomingOffer,
    desktop: DesktopKind,
    view_only: bool,
    held: bool,
) -> Result<String, String> {
    if desktop != DesktopKind::Default || view_only || held {
        return Err("File receive requires unlocked Default desktop and control permission".into());
    }
    if offer.transfer_id.is_empty()
        || offer.transfer_id.len() > 128
        || !offer.transfer_id.bytes().all(|b| b.is_ascii_graphic())
        || offer.token.len() < 32
        || offer.token.len() > 128
        || !offer.token.bytes().all(|b| b.is_ascii_graphic())
        || offer.sha256_hex.len() != 64
        || !offer.sha256_hex.bytes().all(|b| b.is_ascii_hexdigit())
        || offer.size_bytes > MAX_FILE_TRANSFER_BYTES
    {
        return Err("Invalid file offer metadata".into());
    }
    sanitize_transfer_filename(&offer.file_name).map_err(|_| "Unsafe file name".to_owned())
}

async fn send_control(tx: &mpsc::Sender<WireMessage>, message: WireMessage) -> Result<(), String> {
    timeout(CONTROL_TIMEOUT, tx.send(message))
        .await
        .map_err(|_| "File control queue timed out".to_owned())?
        .map_err(|_| "File control channel closed".to_owned())
}

async fn accept_and_attach(
    slot: &ReceiveSlot,
    responses: &mpsc::Sender<WireMessage>,
    initial_saved: String,
    attach_rx: oneshot::Receiver<TailnetTlsStream>,
    accepted_sent: &mut bool,
) -> Result<TailnetTlsStream, String> {
    send_control(
        responses,
        WireMessage::FileAccept {
            transfer_id: slot.transfer_id.clone(),
            accepted: true,
            reason: None,
            saved_name: Some(initial_saved),
            diag: None,
        },
    )
    .await?;
    *accepted_sent = true;
    timeout(ATTACH_EXPIRY, attach_rx)
        .await
        .map_err(|_| "File stream attach timed out".to_owned())?
        .map_err(|_| "File stream attach cancelled".to_owned())
}

async fn read_file_chunk(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
) -> Result<(u64, Vec<u8>), String> {
    let wire = timeout(STREAM_IDLE, read_packet(stream, FILE_CHUNK_SIZE * 2 + 8))
        .await
        .map_err(|_| "File stream read timeout".to_owned())??;
    let (offset, bytes, consumed) =
        decode_file_chunk(&wire).map_err(|_| "Invalid file chunk frame".to_owned())?;
    if consumed != wire.len() {
        return Err("Trailing file chunk data".into());
    }
    Ok((offset, bytes))
}

fn receive_permitted(
    shared: &SessionShared,
    snapshot: &watch::Receiver<Arc<SessionSnapshot>>,
) -> bool {
    shared.has_ext(EXT_FILE_TRANSFER)
        && !shared.is_view_only()
        && !shared.is_held()
        && snapshot.borrow().desktop == DesktopKind::Default
        && console_desktop() == DesktopKind::Default
}

/// A picker request only reserves a one-use, peer-bound auxiliary stream. It
/// contains no path. Only the attached stream can initiate the local dialog.
pub(super) fn handle_host_pick(
    transfer_id: String,
    token: Zeroizing<String>,
    shared: Arc<SessionShared>,
    mut snapshot: watch::Receiver<Arc<SessionSnapshot>>,
    responses: mpsc::Sender<WireMessage>,
) {
    let epoch = snapshot.borrow().epoch;
    let generation = shared.privacy.generation();
    let allowed = shared.has_ext(tailnet_desk_protocol::EXT_HOST_FILE_PICKER)
        && shared.has_ext(tailnet_desk_protocol::EXT_DESKTOP_STATE)
        && receive_permitted(&shared, &snapshot);
    let reg = if allowed {
        shared.file_registry().register(
            &shared.session_id,
            &shared.peer,
            transfer_id.clone(),
            token,
        )
    } else {
        Err(transfer_reason::DESKTOP.into())
    };
    let RegisteredTransfer {
        slot,
        attach_rx,
        mut cancel_rx,
    } = match reg {
        Ok(reg) => reg,
        Err(_) => {
            let _ = responses.try_send(WireMessage::FileAccept {
                transfer_id,
                accepted: false,
                reason: Some(
                    if allowed {
                        transfer_reason::BUSY
                    } else {
                        transfer_reason::DESKTOP
                    }
                    .into(),
                ),
                saved_name: None,
                diag: None,
            });
            return;
        }
    };
    if !shared.privacy.permits(generation) {
        shared.cancel_file_transfer(&transfer_id);
        return;
    }
    tokio::spawn(async move {
        // The slot and its cancellation channel remain live throughout the dialog and I/O.
        let _slot = slot;
        let starting = snapshot.clone();
        let revoked = async {
            loop {
                tokio::select! {
                    change = snapshot.changed() => if change.is_err() { break; },
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
                if snapshot.borrow().epoch != epoch || !receive_permitted(&shared, &snapshot) {
                    break;
                }
            }
        };
        let picker = async {
            send_control(
                &responses,
                WireMessage::FileAccept {
                    transfer_id: transfer_id.clone(),
                    accepted: true,
                    reason: None,
                    saved_name: None,
                    diag: None,
                },
            )
            .await?;
            let stream = timeout(ATTACH_EXPIRY, attach_rx)
                .await
                .map_err(|_| "File stream attach timed out")?
                .map_err(|_| "File stream attach cancelled")?;
            if starting.borrow().epoch != epoch || !receive_permitted(&shared, &starting) {
                return Err("Receive not permitted".to_owned());
            }
            selection::serve_service_selection(stream, transfer_id.clone()).await
        };
        tokio::select! {
            biased;
            _ = cancel_rx.wait_for(|v| *v) => return,
            _ = responses.closed() => return,
            _ = revoked => (),
            _ = picker => return,
        }
        let _ = responses.try_send(WireMessage::FileCancel {
            transfer_id,
            reason: "Cancelled".into(),
        });
    });
}

pub(super) struct IncomingOffer {
    pub(super) transfer_id: String,
    pub(super) file_name: String,
    pub(super) size_bytes: u64,
    pub(super) sha256_hex: String,
    pub(super) token: Zeroizing<String>,
}

/// Admits a `WireMessage::FileOffer` from the main control loop without blocking it.
pub(super) fn handle_file_offer(
    offer: IncomingOffer,
    shared: Arc<SessionShared>,
    snapshot: watch::Receiver<Arc<SessionSnapshot>>,
    responses: mpsc::Sender<WireMessage>,
    registry: FileTransferRegistry,
) {
    let current_desktop = snapshot.borrow().desktop;
    let live_default = console_desktop() == DesktopKind::Default;
    let effective_desktop = if live_default {
        current_desktop
    } else {
        DesktopKind::Unknown
    };
    let generation = shared.privacy.generation();
    let validated = validate_file_offer(
        &offer,
        effective_desktop,
        shared.is_view_only(),
        shared.is_held(),
    );
    let safe_name = match validated {
        Ok(name) => name,
        Err(_) => {
            let _ = responses.try_send(WireMessage::FileAccept {
                transfer_id: offer.transfer_id,
                accepted: false,
                reason: Some(
                    if effective_desktop != DesktopKind::Default
                        || shared.is_view_only()
                        || shared.is_held()
                    {
                        transfer_reason::DESKTOP
                    } else {
                        transfer_reason::METADATA
                    }
                    .into(),
                ),
                saved_name: None,
                diag: None,
            });
            return;
        }
    };
    let registered = match registry.register(
        &shared.session_id,
        &shared.peer,
        offer.transfer_id.clone(),
        offer.token,
    ) {
        Ok(reg) => reg,
        Err(_) => {
            let _ = responses.try_send(WireMessage::FileAccept {
                transfer_id: offer.transfer_id,
                accepted: false,
                reason: Some(transfer_reason::BUSY.into()),
                saved_name: None,
                diag: None,
            });
            return;
        }
    };

    if !shared.privacy.permits(generation) {
        shared.cancel_file_transfer(&offer.transfer_id);
        return;
    }
    tokio::spawn(async move {
        let RegisteredTransfer {
            slot,
            attach_rx,
            mut cancel_rx,
        } = registered;
        let transfer_id = &slot.transfer_id;
        let mut accepted_sent = false;
        let result = tokio::select! {
            biased;
            _ = cancel_rx.wait_for(|v| *v) => Err(FileError::new("Cancelled")),
            res = run_receive_transfer(
                &slot,
                &safe_name,
                offer.size_bytes,
                &offer.sha256_hex,
                attach_rx,
                &shared,
                &snapshot,
                &responses,
                &mut accepted_sent,
            ) => res,
        };
        let cancelled = registry.is_cancelled(transfer_id, slot.instance_id);
        let saved = result.is_ok();
        let notice = match result {
            Ok(saved_name) => WireMessage::FileComplete {
                transfer_id: transfer_id.clone(),
                ok: true,
                saved_path_label: Some(saved_name),
                reason: None,
                diag: None,
            },
            Err(_) if cancelled => WireMessage::FileCancel {
                transfer_id: transfer_id.clone(),
                reason: "Cancelled".into(),
            },
            Err(error) if !accepted_sent => WireMessage::FileAccept {
                transfer_id: transfer_id.clone(),
                accepted: false,
                reason: Some(transfer_reason::from_local(&error.reason, false).into()),
                saved_name: None,
                diag: transfer_reason::sanitize_diag(error.diag.as_deref()),
            },
            Err(error) => WireMessage::FileComplete {
                transfer_id: transfer_id.clone(),
                ok: false,
                saved_path_label: None,
                reason: Some(transfer_reason::from_local(&error.reason, true).into()),
                diag: transfer_reason::sanitize_diag(error.diag.as_deref()),
            },
        };
        // A failed approval must not hold the slot for a second queue timeout.
        let delivered = if accepted_sent {
            send_control(&responses, notice).await.is_ok()
        } else {
            responses.try_send(notice).is_ok()
        };
        if !delivered {
            tracing::warn!(
                saved,
                accepted_sent,
                "File transfer notification not queued"
            );
        }
    });
}

// A closed producer means cancellation, including for an empty transfer.
// Only an explicit Finish can authorize verification and publication.
enum DiskWrite {
    Chunk(u64, Vec<u8>),
    Finish,
}

fn consume_writes(
    mut rx: mpsc::Receiver<DiskWrite>,
    mut append: impl FnMut(u64, &[u8]) -> Result<(), FileError>,
) -> Result<(), FileError> {
    while let Some(write) = rx.blocking_recv() {
        match write {
            DiskWrite::Chunk(offset, bytes) => append(offset, &bytes)?,
            DiskWrite::Finish => return Ok(()),
        }
    }
    Err("Transfer stopped".into())
}

#[allow(clippy::too_many_arguments)]
async fn run_receive_transfer(
    slot: &ReceiveSlot,
    safe_name: &str,
    size_bytes: u64,
    sha256_hex: &str,
    attach_rx: oneshot::Receiver<TailnetTlsStream>,
    shared: &Arc<SessionShared>,
    snapshot: &watch::Receiver<Arc<SessionSnapshot>>,
    responses: &mpsc::Sender<WireMessage>,
    accepted_sent: &mut bool,
) -> Result<String, FileError> {
    let transfer_id = &slot.transfer_id;
    let instance_id = slot.instance_id;
    let registry = &slot.registry;
    if !receive_permitted(shared, snapshot) {
        return Err("Receive not permitted".into());
    }
    let (ready, init) = oneshot::channel();
    let (tx, rx) = mpsc::channel(4);
    let name = safe_name.to_owned();
    let hash = sha256_hex.to_owned();
    let owner = shared.clone();
    let desktop = snapshot.clone();
    let transfers = registry.clone();
    let id = transfer_id.to_owned();
    let worker = tokio::task::spawn_blocking(move || -> Result<_, FileError> {
        let check = || -> Result<(), FileError> {
            if receive_permitted(&owner, &desktop) && !transfers.is_cancelled(&id, instance_id) {
                Ok(())
            } else {
                Err("Receive cancelled".into())
            }
        };
        check()?;
        let actor = FileActor::query_active_console_user()?;
        let (mut partial, saved) = PartialFile::create(actor, &name, size_bytes)?;
        ready.send(saved).map_err(|_| "Transfer stopped")?;
        consume_writes(rx, |offset, bytes| {
            check()?;
            partial.append(offset, bytes)
        })?;
        check()?;
        partial.verify(&hash)?;
        let dir = &partial.downloads;
        let user_sid = dir.actor.user_sid()?;
        let (path, final_path) = (dir.dir_path.clone(), dir.final_dir_path.clone());
        let saved = partial.publish(&name, || {
            check()?;
            transfers
                .begin_commit(&owner.session_id, &id, instance_id)
                .map_err(FileError::from)
        })?;
        Ok((path, final_path, saved, user_sid))
    });

    let feed = async {
        // If the writer stopped, propagate its original disk error via try_join.
        let Ok(saved) = init.await else {
            return Ok::<_, FileError>(());
        };
        if !receive_permitted(shared, snapshot) || registry.is_cancelled(transfer_id, instance_id) {
            return Err("Receive cancelled".into());
        }
        let mut stream =
            accept_and_attach(slot, responses, saved, attach_rx, accepted_sent).await?;
        let mut received = 0;
        while received < size_bytes {
            let (offset, bytes) = read_file_chunk(&mut stream).await?;
            let n = bytes.len() as u64;
            if offset != received || n == 0 || n > size_bytes - received {
                return Err("Invalid file chunk".into());
            }
            if tx.send(DiskWrite::Chunk(offset, bytes)).await.is_err() {
                return Ok(());
            }
            received += n;
        }
        let _ = tx.send(DiskWrite::Finish).await;
        Ok(())
    };
    let ((), (dir_path, final_dir_path, saved, user_sid)) = tokio::try_join!(feed, async {
        worker
            .await
            .map_err(|_| FileError::new("File worker stopped"))?
    })?;
    registry.record_completed(CompletedReceive {
        session_id: shared.session_id.clone(),
        peer_id: shared.peer.peer_id.clone(),
        transfer_id: transfer_id.clone(),
        instance_id,
        dir_path,
        final_dir_path,
        saved_name: saved.clone(),
        user_sid,
    });
    Ok(saved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disk_worker_preserves_order_and_requires_explicit_finish() {
        for finish in [true, false] {
            let (tx, rx) = mpsc::channel(2);
            let writer = tokio::task::spawn_blocking(move || {
                let mut received = Vec::new();
                consume_writes(rx, |offset, data| {
                    assert_eq!(offset as usize, received.len());
                    received.extend_from_slice(data);
                    Ok(())
                })?;
                Ok::<_, FileError>(received)
            });
            for i in 0..32 {
                tx.send(DiskWrite::Chunk(i, vec![i as u8])).await.unwrap();
            }
            if finish {
                tx.send(DiskWrite::Finish).await.unwrap();
            }
            drop(tx);
            let result = writer.await.unwrap();
            if finish {
                assert_eq!(result.unwrap(), (0..32).collect::<Vec<_>>());
            } else {
                assert!(result.is_err());
            }
        }
    }

    pub(super) fn temp_actor(tag: &str) -> (PathBuf, FileActor) {
        let dir = std::env::temp_dir().join(format!(
            "tnd-svc-files-{tag}-{:016x}",
            rand::random::<u64>()
        ));
        fs::create_dir_all(&dir).unwrap();
        (dir.clone(), FileActor::CurrentProcessForTest(dir))
    }

    pub(super) fn sample_peer() -> VerifiedPeer {
        VerifiedPeer {
            peer_id: "viewer-peer".into(),
            tailnet_name: "office.ts.net".into(),
            tailscale_ip: Ipv4Addr::new(100, 64, 0, 15),
            host_name: "laptop".into(),
            dns_name: "laptop.office.ts.net".into(),
            verified_at_unix: now_unix(),
            ttl_secs: 300,
        }
    }

    #[test]
    fn creates_missing_downloads_and_pins_it_for_both_file_types() {
        let (root, _) = temp_actor("missing-downloads");
        let base = root.join("Downloads");
        let actor = FileActor::CurrentProcessForTest(base.clone());
        let payload = b"synthetic transfer fixture";
        let digest = format!("{:x}", Sha256::digest(payload));
        for name in [
            "질문리스트 10개.txt",
            "TailnetDesk_1.0.0_x64-setup-modern.exe",
        ] {
            let (mut part, saved) =
                PartialFile::create(actor.clone(), name, payload.len() as u64).unwrap();
            assert_eq!(saved, name);
            assert!(fs::rename(&base, root.join("moved")).is_err());
            part.append(0, payload).unwrap();
            part.verify(&digest).unwrap();
            assert_eq!(part.publish(name, || Ok(())).unwrap(), name);
            assert_eq!(
                fs::read(base.join("TailnetDesk").join(name)).unwrap(),
                payload
            );
        }
        fs::rename(&base, root.join("moved")).unwrap();
        let nested = FileActor::CurrentProcessForTest(root.join("absent").join("Downloads"));
        assert!(VerifiedDownloads::open(nested).is_err());
        assert!(!root.join("absent").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn partial_cleanup_only_deletes_the_original_file() {
        let (dir, actor) = temp_actor("cleanup-identity");
        let path = dir.join("test.part");
        let saved = dir.join("original.part");
        actor
            .with_context(|| {
                fs::write(&path, b"old").unwrap();
                let id = FileIdentity::from_handle(&File::open(&path).unwrap())?;
                fs::rename(&path, &saved).unwrap();
                fs::write(&path, b"new").unwrap();
                assert!(delete_matching_partial(&path, id).is_err());
                assert_eq!(fs::read(&path).unwrap(), b"new");
                delete_matching_partial(&saved, id)?;
                assert!(!saved.exists());
                Ok(())
            })
            .unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn lock_without_desktop_state_revokes_pending_and_attached_receives() {
        let (dir, _) = temp_actor("lock");
        let worker = Arc::new(super::super::WorkerState::new(
            crate::store::HostStore::for_dir(dir.clone(), false),
        ));
        let shared = SessionShared::new(
            "s".into(),
            sample_peer(),
            vec![EXT_FILE_TRANSFER.into()],
            false,
            worker,
            Arc::default(),
        );
        let registry = shared.file_registry();
        let token = Zeroizing::new("a".repeat(64));
        let waiting = registry
            .register("s", &shared.peer, "waiting".into(), token.clone())
            .unwrap();
        let active = registry
            .register("s", &shared.peer, "active".into(), token.clone())
            .unwrap();
        let _attached = registry
            .claim_attach("s", "active", &token, &shared.peer, true)
            .unwrap();
        shared.observe_file_desktop(DesktopKind::Winlogon);
        shared.observe_file_desktop(DesktopKind::Default);
        assert!(!shared.allows_clipboard_receive(0));
        assert!(*waiting.cancel_rx.borrow() && *active.cancel_rx.borrow());
        assert!(registry
            .claim_attach("s", "waiting", &token, &shared.peer, true)
            .is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn winlogon_and_view_only_and_unsafe_offers_are_rejected() {
        let valid_hash = "a".repeat(64);
        let valid_token = "t".repeat(64);
        let make_offer = |name: &str, size: u64, tok: &str| IncomingOffer {
            transfer_id: "tx-1".into(),
            file_name: name.into(),
            size_bytes: size,
            sha256_hex: valid_hash.clone(),
            token: Zeroizing::new(tok.into()),
        };

        // Default + control allowed succeeds.
        assert_eq!(
            validate_file_offer(
                &make_offer("report.pdf", 1024, &valid_token),
                DesktopKind::Default,
                false,
                false,
            )
            .unwrap(),
            "report.pdf"
        );

        // Winlogon / ScreenSaver / Unknown strictly rejected (zero writes on UAC!).
        for desktop in [
            DesktopKind::Winlogon,
            DesktopKind::ScreenSaver,
            DesktopKind::Unknown,
        ] {
            assert!(validate_file_offer(
                &make_offer("report.pdf", 1024, &valid_token),
                desktop,
                false,
                false,
            )
            .is_err());
        }

        // view_only and desktop_held rejected.
        assert!(validate_file_offer(
            &make_offer("report.pdf", 1024, &valid_token),
            DesktopKind::Default,
            true,
            false,
        )
        .is_err());
        assert!(validate_file_offer(
            &make_offer("report.pdf", 1024, &valid_token),
            DesktopKind::Default,
            false,
            true,
        )
        .is_err());

        // Path traversal, ADS, reserved names, oversized, short token rejected.
        for bad_name in [
            "../evil.exe",
            r"..\evil.exe",
            r"C:\Windows\evil.exe",
            "CON.txt",
            "doc.txt:ads",
            "trailing.",
        ] {
            assert!(validate_file_offer(
                &make_offer(bad_name, 10, &valid_token),
                DesktopKind::Default,
                false,
                false,
            )
            .is_err());
        }
        assert!(validate_file_offer(
            &make_offer("huge.bin", MAX_FILE_TRANSFER_BYTES + 1, &valid_token),
            DesktopKind::Default,
            false,
            false,
        )
        .is_err());
        assert!(validate_file_offer(
            &make_offer("short.bin", 10, "too-short"),
            DesktopKind::Default,
            false,
            false,
        )
        .is_err());
    }

    #[test]
    fn partial_file_verifies_sha256_commits_with_collision_suffix_and_cleans_up_on_mismatch() {
        let (dir, actor) = temp_actor("commit");
        let payload = b"hello tailnetdesk service file transfer";
        let expected_hash = format!("{:x}", Sha256::digest(payload));

        // First commit saves as report.txt.
        let (mut p1, saved1) =
            PartialFile::create(actor.clone(), "report.txt", payload.len() as u64).unwrap();
        assert_eq!(saved1, "report.txt");
        let part1 = p1.part_path().to_path_buf();
        assert!(part1.exists());
        p1.append(0, &payload[..10]).unwrap();
        p1.append(10, &payload[10..]).unwrap();
        p1.verify(&expected_hash).unwrap();
        let final1 = p1.publish("report.txt", || Ok(())).unwrap();
        assert_eq!(final1, "report.txt");
        assert!(!part1.exists());
        assert_eq!(
            fs::read(dir.join("TailnetDesk").join("report.txt")).unwrap(),
            payload
        );

        // Second commit with same filename gets collision suffix "report (1).txt".
        let (mut p2, saved2) =
            PartialFile::create(actor.clone(), "report.txt", payload.len() as u64).unwrap();
        assert_eq!(saved2, "report (1).txt");
        p2.append(0, payload).unwrap();
        p2.verify(&expected_hash).unwrap();
        let final2 = p2.publish("report.txt", || Ok(())).unwrap();
        assert_eq!(final2, "report (1).txt");
        assert_eq!(
            fs::read(dir.join("TailnetDesk").join("report (1).txt")).unwrap(),
            payload
        );

        // Hash mismatch cleans up `.part` on drop and leaves no final file.
        let (mut p3, _) =
            PartialFile::create(actor.clone(), "bad.bin", payload.len() as u64).unwrap();
        let part3 = p3.part_path().to_path_buf();
        p3.append(0, payload).unwrap();
        assert!(p3.verify(&"0".repeat(64)).is_err());
        assert!(part3.exists());
        drop(p3);
        assert!(!part3.exists());
        assert!(!dir.join("TailnetDesk").join("bad.bin").exists());

        // Wrong offset / oversized chunk rejected.
        let (mut p4, _) = PartialFile::create(actor, "offset.bin", 4).unwrap();
        let part4 = p4.part_path().to_path_buf();
        assert!(p4.append(1, b"ab").is_err());
        assert!(p4.append(0, b"abcde").is_err());
        assert!(p4.append(0, b"").is_err());
        drop(p4);
        assert!(!part4.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reparse_point_downloads_folder_is_rejected() {
        let base = std::env::temp_dir().join(format!(
            "tnd-svc-file-reparse-{:016x}",
            rand::random::<u64>()
        ));
        let real = base.join("real");
        let downloads = base.join("downloads");
        let link = downloads.join("TailnetDesk");
        fs::create_dir_all(&real).unwrap();
        fs::create_dir_all(&downloads).unwrap();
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
            let actor = FileActor::CurrentProcessForTest(downloads.clone());
            assert!(PartialFile::create(actor, "ok.txt", 4).is_err());
            let _ = fs::remove_dir(&link);
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn cancelled_disk_task_cannot_publish_after_transfer_id_reuse() {
        let (dir, actor) = temp_actor("reuse");
        let reg = FileTransferRegistry::new();
        let register = || {
            reg.register(
                "s",
                &sample_peer(),
                "tx".into(),
                Zeroizing::new("x".repeat(64)),
            )
            .unwrap()
        };
        let first = register();
        let stale = first.slot.instance_id;
        let (mut old, _) = PartialFile::create(actor.clone(), "file.txt", 3).unwrap();
        let part = old.part_path().to_owned();
        old.append(0, b"old").unwrap();
        old.verify(&format!("{:x}", Sha256::digest(b"old")))
            .unwrap();

        // Reproduce cancellation after verification, before the blocking task publishes.
        reg.cancel_transfer("s", "tx");
        drop(first);
        let second = register();
        let current = second.slot.instance_id;
        assert!(current > stale);
        assert!(old
            .publish("file.txt", || {
                reg.begin_commit("s", "tx", stale).map_err(FileError::from)
            })
            .is_err());
        let final_path = dir.join("TailnetDesk").join("file.txt");
        assert!(!part.exists() && !final_path.exists());
        assert!(reg.begin_commit("other", "tx", current).is_err());
        assert!(reg.begin_commit("s", "other", current).is_err());
        assert!(reg.is_cancelled("tx", stale));
        assert!(!reg.is_cancelled("tx", current));

        let (mut new, _) = PartialFile::create(actor, "file.txt", 3).unwrap();
        new.append(0, b"new").unwrap();
        new.verify(&format!("{:x}", Sha256::digest(b"new")))
            .unwrap();
        new.publish("file.txt", || {
            reg.begin_commit("s", "tx", current)
                .map_err(FileError::from)
        })
        .unwrap();
        assert_eq!(fs::read(final_path).unwrap(), b"new");
        assert!(reg.begin_commit("s", "tx", current).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    async fn check_failed_approval(closed: bool) {
        let (dir, actor) = temp_actor("approval");
        let reg = FileTransferRegistry::new();
        let (tx, mut rx) = mpsc::channel(1);
        if closed {
            rx.close();
        } else {
            tx.try_send(WireMessage::Pong { timestamp_ms: 1 }).unwrap();
        }
        let mut accepted_sent = false;
        let (partial, name) = PartialFile::create(actor, "queued.txt", 3).unwrap();
        let path = partial.part_path().to_owned();
        let attempt = async {
            let registered = reg.register(
                "s",
                &sample_peer(),
                "tx".into(),
                Zeroizing::new("x".repeat(64)),
            )?;
            let _partial = partial;
            accept_and_attach(
                &registered.slot,
                &tx,
                name,
                registered.attach_rx,
                &mut accepted_sent,
            )
            .await
        };
        let limit = if closed {
            Duration::from_secs(1)
        } else {
            CONTROL_TIMEOUT + Duration::from_secs(2)
        };
        let result = timeout(limit, attempt)
            .await
            .expect("must not wait for attach");
        assert_eq!(
            result.err().as_deref(),
            Some(if closed {
                "File control channel closed"
            } else {
                "File control queue timed out"
            })
        );
        assert!(!accepted_sent);
        assert!(!reg.has_receive("s", "tx"));
        assert!(!path.exists());
        if !closed {
            assert!(matches!(rx.try_recv(), Ok(WireMessage::Pong { .. })));
        }
        assert!(rx.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn full_control_queue_aborts_approval_and_releases_receive() {
        check_failed_approval(false).await;
    }

    #[tokio::test]
    async fn closed_control_channel_aborts_approval_and_releases_receive() {
        check_failed_approval(true).await;
    }

    #[test]
    fn registry_enforces_max_concurrent_single_use_token_and_peer_binding() {
        let reg = FileTransferRegistry::new();
        let peer = sample_peer();
        let token1 = Zeroizing::new("a".repeat(64));
        let token2 = Zeroizing::new("b".repeat(64));
        let token3 = Zeroizing::new("c".repeat(64));

        let r1 = reg
            .register("sess-1", &peer, "tx-1".into(), token1.clone())
            .unwrap();
        let r2 = reg
            .register("sess-1", &peer, "tx-2".into(), token2.clone())
            .unwrap();
        // Max concurrent receives = 2 -> third is rejected.
        assert!(reg
            .register("sess-1", &peer, "tx-3".into(), token3)
            .is_err());

        // Check cancel_session marks all pending entries cancelled.
        reg.cancel_session("sess-1");
        assert!(reg.is_cancelled("tx-1", r1.slot.instance_id));
        assert!(reg.is_cancelled("tx-2", r2.slot.instance_id));
        assert!(reg
            .begin_commit("sess-1", "tx-1", r1.slot.instance_id)
            .is_err());

        drop(r1);
        drop(r2);

        // Fresh registration verifies peer binding, desktop binding, expiry, and single-use claim.
        let r3 = reg
            .register("sess-2", &peer, "tx-single".into(), token1.clone())
            .unwrap();
        // Wrong desktop (Winlogon) rejected.
        assert!(reg
            .claim_attach("sess-2", "tx-single", &token1, &peer, false)
            .is_err());
        // Wrong session_id rejected.
        assert!(reg
            .claim_attach("sess-other", "tx-single", &token1, &peer, true)
            .is_err());
        // Wrong peer_id rejected.
        let mut wrong_peer = peer.clone();
        wrong_peer.peer_id = "attacker".into();
        assert!(reg
            .claim_attach("sess-2", "tx-single", &token1, &wrong_peer, true)
            .is_err());
        // Wrong peer_ip rejected.
        let mut wrong_ip = peer.clone();
        wrong_ip.tailscale_ip = Ipv4Addr::new(100, 64, 0, 99);
        assert!(reg
            .claim_attach("sess-2", "tx-single", &token1, &wrong_ip, true)
            .is_err());
        // Wrong token rejected.
        assert!(reg
            .claim_attach("sess-2", "tx-single", &token2, &peer, true)
            .is_err());
        // Valid first claim succeeds.
        assert!(reg
            .claim_attach("sess-2", "tx-single", &token1, &peer, true)
            .is_ok());
        // Single-use: second claim with the exact same valid token is rejected!
        assert!(reg
            .claim_attach("sess-2", "tx-single", &token1, &peer, true)
            .is_err());
        drop(r3);

        // Expired transfer claim is rejected.
        let r4 = reg
            .register("sess-3", &peer, "tx-expired".into(), token1.clone())
            .unwrap();
        {
            let active = &mut reg.lock().active;
            active.get_mut("tx-expired").unwrap().expires_at =
                Instant::now() - Duration::from_secs(1);
        }
        assert!(reg
            .claim_attach("sess-3", "tx-expired", &token1, &peer, true)
            .is_err());
        drop(r4);
    }

    #[test]
    fn verified_downloads_rejects_protected_install_and_non_fixed_paths() {
        let exe_dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_owned();
        let install_inbox = exe_dir.join("TailnetDesk");
        let existed_before = install_inbox.exists();
        assert!(
            VerifiedDownloads::open(FileActor::CurrentProcessForTest(exe_dir.clone())).is_err()
        );
        assert_eq!(install_inbox.exists(), existed_before);

        for protected in protected_paths(None).unwrap() {
            assert!(
                VerifiedDownloads::open(FileActor::CurrentProcessForTest(protected.clone()))
                    .is_err(),
                "expected protected path rejection for {protected:?}"
            );
        }
        // Network/UNC, relative, and non-drive paths are rejected by fixed_drive_root.
        for bad in [
            Path::new(r"\\server\share\downloads"),
            Path::new(r"relative\downloads"),
            Path::new(r"C:\a:stream\downloads"),
        ] {
            assert!(fixed_drive_root(bad).is_err());
        }
        // Component-based comparison must not reject sibling names like WindowsOld.
        assert!(!folded(Path::new(r"C:\WindowsOld")).starts_with(folded(Path::new(r"c:\WINDOWS"))));
    }

    #[test]
    fn partial_parent_verification_rejects_mismatched_dir_and_token_hash_rejects_variable_lengths()
    {
        let (dir_a, _) = temp_actor("parent-a");
        let (dir_b, _) = temp_actor("parent-b");
        let file_path = dir_a.join("probe.part");
        let file = OpenOptions::new()
            .write(true)
            .access_mode(FILE_GENERIC_WRITE.0 | FILE_READ_ATTRIBUTES.0 | DELETE.0)
            .create_new(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&file_path)
            .unwrap();
        let actual_a = final_path(&lock_directory(&dir_a).unwrap()).unwrap();
        let actual_b = final_path(&lock_directory(&dir_b).unwrap()).unwrap();
        assert!(verify_partial_in_dir(&file, &actual_a).is_ok());
        assert!(verify_partial_in_dir(&file, &actual_b).is_err());
        mark_for_deletion(&file).unwrap();
        drop(file);
        assert!(!file_path.exists());
        let _ = fs::remove_dir_all(&dir_a);
        let _ = fs::remove_dir_all(&dir_b);

        // Variable-length wrong tokens are hashed to fixed 32 bytes before constant-time comparison.
        let reg = FileTransferRegistry::new();
        let peer = sample_peer();
        let secret = Zeroizing::new("k".repeat(48));
        let _slot = reg
            .register("sess-len", &peer, "tx-len".into(), secret.clone())
            .unwrap();
        for bad in [
            "",
            "short",
            &"k".repeat(47),
            &"k".repeat(49),
            &"x".repeat(96),
        ] {
            assert!(reg
                .claim_attach("sess-len", "tx-len", bad, &peer, true)
                .is_err());
        }
        assert!(reg
            .claim_attach("sess-len", "tx-len", &secret, &peer, true)
            .is_ok());
    }

    #[test]
    fn known_folder_resolution_runs_outside_impersonation_and_records_safe_diag() {
        use std::os::windows::io::FromRawHandle;
        use windows::Win32::{
            Security::{TOKEN_DUPLICATE, TOKEN_IMPERSONATE, TOKEN_QUERY},
            System::Threading::{GetCurrentProcess, OpenProcessToken},
        };

        // Verify protected directory rejection carries a bounded diagnostic code.
        let exe_dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_owned();
        let err = VerifiedDownloads::open(FileActor::CurrentProcessForTest(exe_dir))
            .err()
            .unwrap();
        assert_eq!(err.reason, "Protected system folder rejected");
        assert_eq!(err.diag.as_deref(), Some("protected_dir:0"));

        // Verify SHGetKnownFolderPath with an explicit process token handle works outside
        // impersonation for both Downloads and Startup (skip only when running as SYSTEM).
        if !crate::is_running_as_system() {
            let mut raw = HANDLE::default();
            // SAFETY: Opens the current test process token with query/impersonate rights.
            let owned = unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_QUERY | TOKEN_IMPERSONATE | TOKEN_DUPLICATE,
                    &mut raw,
                )
                .unwrap();
                OwnedHandle::from_raw_handle(raw.0)
            };
            let actor = FileActor::ConsoleUser(Arc::new(owned));
            let base = actor.resolve_downloads_base().unwrap();
            assert!(!base.as_os_str().is_empty());
            let protected = protected_paths(actor.token_handle()).unwrap();
            assert!(!protected.is_empty());
        }
    }
}
