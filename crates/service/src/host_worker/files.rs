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
mod leftovers;
mod motw;
mod reveal;
mod selection;
use reveal::CompletedReceive;
pub(super) use reveal::{handle_hand_off, handle_reveal_received_file, HandOff};
pub use selection::serve_local_selection;

use super::{
    clipboard::{ClipboardWorker, PathCopy},
    constant_time_eq, random_hex_128,
    session::{now_unix, read_packet, Packet, SessionShared, SessionSnapshot},
};
use crate::console_desktop;
use crate::partial_files;
use crate::worker_ipc::WorkerReceive;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File, OpenOptions},
    future::Future,
    io::{ErrorKind, Write},
    net::Ipv4Addr,
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, OwnedHandle},
    },
    path::{Component, Path, PathBuf},
    sync::{atomic::AtomicBool, Arc, Mutex, MutexGuard},
    time::Duration,
};
use tailnet_desk_input::clipboard_sequence;
use tailnet_desk_protocol::{
    decode_file_chunk_ref, sanitize_transfer_filename, transfer_reason, DesktopKind, WireMessage,
    EXT_FILE_TRANSFER, FILE_CHUNK_SIZE, MAX_FILE_TRANSFER_BYTES,
};
use tailnet_desk_tailnet::{CliTailscaleClient, TailnetTlsStream, TailscaleClient, VerifiedPeer};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{timeout, Instant},
};
use windows::{
    core::{GUID, PCWSTR},
    Win32::{
        Foundation::{GetLastError, HANDLE},
        Security::{ImpersonateLoggedOnUser, RevertToSelf},
        Storage::FileSystem::{
            FileIdInfo, FileRenameInfo, GetDriveTypeW, GetFileInformationByHandle,
            GetFileInformationByHandleEx, GetFinalPathNameByHandleW, SetFileInformationByHandle,
            BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_WRITE,
            FILE_ID_INFO, FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_RENAME_INFO,
            FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE,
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
// Bound the active tasks plus those waiting for clipboard or control queue capacity.
const MAX_TRACKED_RECEIVES: usize = 32;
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

pub(super) fn active_console_user() -> Result<OwnedHandle, FileError> {
    console::query()
}

impl FileActor {
    fn query_active_console_user() -> Result<Self, FileError> {
        active_console_user().map(|token| Self::ConsoleUser(Arc::new(token)))
    }

    fn console_token(&self) -> Option<&OwnedHandle> {
        match self {
            Self::ConsoleUser(token) => Some(token),
            #[cfg(test)]
            Self::CurrentProcessForTest(_) => None,
        }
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
                sanitize_transfer_filename(&numbered_file_name(stem, ext, n))
                    .map_err(|_| "Invalid collision name")?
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

/// The start of `text` that fits into this many characters and UTF-16 units.
fn fitting(text: &str, chars: usize, units: usize) -> &str {
    let mut used = 0;
    let end = text.char_indices().enumerate().find(|(count, (_, ch))| {
        used += ch.len_utf16();
        *count == chars || used > units
    });
    end.map_or(text, |(_, (index, _))| &text[..index])
}

/// Adds a number to a name that is taken. A name that gets too long loses the end of its
/// stem first, and the end of its extension only if one character of the stem is left.
/// Used for every received file, also for those that the app receives itself.
pub fn numbered_file_name(stem: &str, ext: &str, n: u32) -> String {
    let mark = format!(" ({n})");
    // The mark is plain ASCII, so its characters, units and bytes are the same number.
    let (chars, units) = (200 - mark.len(), 255 - mark.len());
    let first = stem.chars().next().map_or(0, char::len_utf16);
    let ext = fitting(ext, chars - 1, units - first).trim_end_matches(['.', ' ']);
    let stem = fitting(
        stem,
        chars - ext.chars().count(),
        units - ext.encode_utf16().count(),
    );
    format!("{stem}{mark}{ext}")
}

pub(crate) struct PartialFile {
    downloads: VerifiedDownloads,
    part_path: PathBuf,
    file: Option<File>,
    hash: Sha256,
    written: u64,
    expected: u64,
    published: bool,
    // After the file, so that the entry goes only when the file is closed.
    note: Option<leftovers::Note>,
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
                .attributes(partial_files::UNTOUCHED)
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
                note: None,
            },
            saved,
        ))
    }

    /// Lets the next start remove the file if this process ends in the middle.
    fn noted(mut self, store: &crate::store::HostStore) -> Self {
        let file = self.file.as_ref();
        self.note = file
            .and_then(|f| leftovers::Note::new(store, &self.part_path, f, &self.downloads.actor));
        self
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
            // Without the prefix Windows refuses a path of more than 259 characters here.
            // `final_path` has removed it.
            let mut wide: Vec<u16> = r"\\?\".encode_utf16().collect();
            wide.extend(dest.as_os_str().encode_wide());
            let name_len = wide.len() * size_of::<u16>();
            let size = size_of::<FILE_RENAME_INFO>() + name_len;
            // Zeroed ReplaceIfExists ensures we never overwrite an existing file.
            let mut record =
                vec![FILE_RENAME_INFO::default(); size.div_ceil(size_of::<FILE_RENAME_INFO>())];
            record[0].FileNameLength = name_len as u32;
            let base = record.as_mut_ptr().cast::<u8>();

            partial_files::complete(file).map_err(|e| {
                FileError::stage("Cannot write partial file", "complete_part", io_win32(&e))
            })?;
            motw::write_zone_identifier(file)?;
            begin_commit()?;

            // SAFETY: record is aligned for FILE_RENAME_INFO and sized to hold the full
            // UTF-16 destination path + NUL terminator.
            unsafe {
                let target = base
                    .add(std::mem::offset_of!(FILE_RENAME_INFO, FileName))
                    .cast::<u16>();
                std::ptr::copy_nonoverlapping(wide.as_ptr(), target, wide.len());
                target.add(wide.len()).write(0);
                // A refusal here would delete the complete, verified file.
                crate::store::while_busy(|| {
                    SetFileInformationByHandle(
                        HANDLE(file.as_raw_handle()),
                        FileRenameInfo,
                        base.cast(),
                        size as u32,
                    )
                })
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
    partial_files::delete(file)
        .map_err(|e| FileError::stage("Partial cleanup failed", "mark_delete", io_win32(&e)))
}

impl Drop for PartialFile {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        let result = self.downloads.actor.with_context(|| {
            let file = self.file.take();
            file.as_ref().map_or(Ok(()), mark_for_deletion)
        });
        if result.is_err() {
            // Once the handle is closed, the path or the file can belong to somebody else.
            // The next start looks at that before it removes the file.
            tracing::warn!("partial cleanup incomplete");
            if let Some(note) = &mut self.note {
                note.left = true;
            }
        }
    }
}

struct PendingTransfer {
    instance_id: u64,
    session_id: String,
    scope_held: Arc<AtomicBool>,
    peer_id: String,
    tailnet_name: String,
    peer_ip: Ipv4Addr,
    token_digest: Option<Zeroizing<[u8; 32]>>,
    expires_at: Instant,
    attach_tx: Option<oneshot::Sender<TailnetTlsStream>>,
    cancel_tx: watch::Sender<bool>,
    sealed: bool,
    copy_cancelled: bool,
    recorded: bool,
    session_ended: bool,
}

impl PendingTransfer {
    fn awaiting_attachment(&self) -> bool {
        self.token_digest.is_some()
            && self.attach_tx.as_ref().is_some_and(|tx| !tx.is_closed())
            && !self.sealed
            && !self.session_ended
            && !*self.cancel_tx.borrow()
            && Instant::now() < self.expires_at
    }

    fn request_cancel(&mut self) {
        self.token_digest.take();
        if self.sealed {
            // A committed file stays saved. Its optional clipboard write is still revocable.
            self.copy_cancelled = true;
        } else {
            let _ = self.cancel_tx.send_replace(true);
        }
    }
}

/// This exact transfer and transport authenticated the auxiliary socket. A
/// lookup can outlive either, and a competing socket can consume the token.
pub(super) struct PendingAttachment<'a> {
    registry: &'a FileTransferRegistry,
    transfer_id: &'a str,
    instance_id: u64,
    pub(super) scope_held: Arc<AtomicBool>,
}

impl PendingAttachment<'_> {
    fn with_pending<T>(&self, action: impl FnOnce(&mut PendingTransfer) -> T) -> Option<T> {
        let mut state = self.registry.lock();
        let entry = state.active.get_mut(self.transfer_id)?;
        (entry.instance_id == self.instance_id && entry.awaiting_attachment())
            .then(|| action(entry))
    }

    /// The worker lock is already held. Only mutate the in-memory evidence
    /// here; no worker lock acquisition, policy reads or teardown under this lock.
    pub(super) fn publish(&self, update: impl FnOnce()) -> bool {
        self.with_pending(|_| update()).is_some()
    }

    pub(super) fn claim(self) -> Option<oneshot::Sender<TailnetTlsStream>> {
        self.with_pending(|entry| {
            entry.token_digest.take();
            entry.attach_tx.take()
        })?
    }
}

#[derive(Default, Clone)]
pub(crate) struct FileTransferRegistry {
    state: Arc<Mutex<RegistryState>>,
}

struct ReceiveOwner {
    instance_id: u64,
    session_id: String,
}

#[derive(Default)]
struct RegistryState {
    last_instance: u64,
    active: HashMap<String, PendingTransfer>,
    // A queued terminal reply still names this ID, but no longer needs a receive slot.
    replying: HashMap<String, ReceiveOwner>,
    // A slower, older receive must not supersede a newer successful path request.
    latest_copy: u64,
    // An explicit request has its own order but expires with the original receive.
    copying: Option<(ReceiveOwner, PathCopy)>,
    completed: VecDeque<CompletedReceive>,
    // Notifications survive disconnect briefly, independently of reveal authority.
    recent_receives: VecDeque<(Instant, WorkerReceive)>,
    reveal_times: HashMap<String, VecDeque<Instant>>,
}

impl RegistryState {
    fn next_instance(&mut self) -> Option<u64> {
        self.last_instance = self.last_instance.checked_add(1)?;
        Some(self.last_instance)
    }

    fn start_copy(&mut self, receive: u64, request: u64, sequence: u32) -> Option<PathCopy> {
        // A record can expire while waiting for reply capacity. Check it before
        // withdrawing the current grant, under the same lock as eviction.
        let record = self
            .completed
            .iter()
            .rev()
            .find(|r| r.instance_id == receive)?;
        let previous = self.copying.take().and_then(|(owner, copy)| {
            if owner.session_id == record.session_id {
                Some(copy)
            } else {
                copy.cancel();
                None
            }
        });
        let copy = PathCopy::new(sequence, previous);
        let owner = ReceiveOwner {
            instance_id: receive,
            session_id: record.session_id.clone(),
        };
        self.latest_copy = request;
        self.copying = Some((owner, copy.clone()));
        Some(copy)
    }

    fn cancel_copy(&mut self, session_id: Option<&str>) {
        if let Some((_, copy)) = self
            .copying
            .take_if(|(owner, _)| session_id.is_none_or(|id| owner.session_id == id))
        {
            copy.cancel();
        }
    }
}

pub(crate) struct RegisteredTransfer {
    slot: ReceiveSlot,
    pub(crate) attach_rx: oneshot::Receiver<TailnetTlsStream>,
    pub(crate) cancel_rx: watch::Receiver<bool>,
}

impl RegisteredTransfer {
    fn into_reply(self) -> ReceiveReply {
        self.slot.into_reply(false)
    }
}

struct ReceiveReply {
    slot: ReceiveSlot,
    cancelled: bool,
    copy: Option<PathCopy>,
}

// Only the async owner releases the reservation. A detached disk task keeps
// the instance number, never the slot itself.
struct ReceiveSlot {
    registry: FileTransferRegistry,
    transfer_id: String,
    instance_id: u64,
}

impl ReceiveSlot {
    fn take_active(&self, state: &mut RegistryState) -> Option<(String, PendingTransfer)> {
        if state.active.get(&self.transfer_id)?.instance_id != self.instance_id {
            return None;
        }
        state.active.remove_entry(&self.transfer_id)
    }

    // Move cancellation authority from the file to the optional path write under one lock.
    fn into_reply(self, wants_copy: bool) -> ReceiveReply {
        let mut state = self.registry.lock();
        let (id, entry) = self
            .take_active(&mut state)
            .expect("only the slot owner can retire a receive");
        let cancelled = *entry.cancel_tx.borrow();
        let copy = if wants_copy
            && entry.recorded
            && !entry.copy_cancelled
            && !entry.session_ended
            && self.instance_id > state.latest_copy
        {
            // Sample before the previous owner can retire. This query never opens the clipboard.
            state.start_copy(self.instance_id, self.instance_id, clipboard_sequence())
        } else {
            None
        };
        state.replying.insert(
            id,
            ReceiveOwner {
                instance_id: self.instance_id,
                session_id: entry.session_id,
            },
        );
        drop(state);
        ReceiveReply {
            slot: self,
            cancelled,
            copy,
        }
    }
}

impl Drop for ReceiveSlot {
    fn drop(&mut self) {
        let mut state = self.registry.lock();
        if self.take_active(&mut state).is_none()
            && state
                .replying
                .get(&self.transfer_id)
                .is_some_and(|owner| owner.instance_id == self.instance_id)
        {
            state.replying.remove(&self.transfer_id);
            if state.latest_copy == self.instance_id {
                state.cancel_copy(None);
            }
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

    #[cfg(test)]
    pub(crate) fn register(
        &self,
        session_id: &str,
        peer: &VerifiedPeer,
        transfer_id: String,
        token: Zeroizing<String>,
    ) -> Result<RegisteredTransfer, String> {
        self.register_on(session_id, peer, Arc::default(), transfer_id, token)
    }

    pub(super) fn register_on(
        &self,
        session_id: &str,
        peer: &VerifiedPeer,
        scope_held: Arc<AtomicBool>,
        transfer_id: String,
        token: Zeroizing<String>,
    ) -> Result<RegisteredTransfer, String> {
        let mut state = self.lock();
        let now = Instant::now();
        // Keep cancelled IDs reserved until their owning task has released them.
        if state.active.len() >= MAX_CONCURRENT_RECEIVES
            || state.active.len() + state.replying.len() >= MAX_TRACKED_RECEIVES
            || state.active.contains_key(&transfer_id)
            || state.replying.contains_key(&transfer_id)
        {
            return Err("File transfer busy".into());
        }
        let instance_id = state
            .next_instance()
            .ok_or_else(|| "Transfer instance limit reached".to_owned())?;
        let (attach_tx, attach_rx) = oneshot::channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let token_digest = Zeroizing::new(<[u8; 32]>::from(Sha256::digest(token.as_bytes())));
        state.active.insert(
            transfer_id.clone(),
            PendingTransfer {
                instance_id,
                session_id: session_id.to_owned(),
                scope_held,
                peer_id: peer.peer_id.clone(),
                tailnet_name: peer.tailnet_name.clone(),
                peer_ip: peer.tailscale_ip,
                token_digest: Some(token_digest),
                expires_at: now + ATTACH_EXPIRY,
                attach_tx: Some(attach_tx),
                cancel_tx,
                sealed: false,
                copy_cancelled: false,
                recorded: false,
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

    pub(super) fn pending_attachment<'a>(
        &'a self,
        session_id: &str,
        transfer_id: &'a str,
        token: &str,
        peer: &VerifiedPeer,
    ) -> Option<PendingAttachment<'a>> {
        if peer.is_expired(now_unix()) {
            return None;
        }
        let digest = Zeroizing::new(<[u8; 32]>::from(Sha256::digest(token.as_bytes())));
        let state = self.lock();
        let entry = state.active.get(transfer_id)?;
        if entry.session_id != session_id
            || entry.peer_id != peer.peer_id
            || entry.tailnet_name != peer.tailnet_name
            || entry.peer_ip != peer.tailscale_ip
            || !entry.awaiting_attachment()
            || !constant_time_eq(&entry.token_digest.as_ref()?[..], &digest[..])
        {
            return None;
        }
        Some(PendingAttachment {
            registry: self,
            transfer_id,
            instance_id: entry.instance_id,
            scope_held: entry.scope_held.clone(),
        })
    }

    #[cfg(test)]
    fn claim_attach(
        &self,
        session_id: &str,
        transfer_id: &str,
        token: &str,
        peer: &VerifiedPeer,
        desktop_default: bool,
    ) -> Result<oneshot::Sender<TailnetTlsStream>, String> {
        self.pending_attachment(session_id, transfer_id, token, peer)
            .filter(|_| desktop_default)
            .and_then(PendingAttachment::claim)
            .ok_or_else(|| "Unauthorized or expired file stream".into())
    }

    // A legacy pull refusal must not cancel the receive while its final reply is pending.
    pub(super) fn has_receive(&self, session_id: &str, transfer_id: &str) -> bool {
        let state = self.lock();
        state
            .active
            .get(transfer_id)
            .is_some_and(|entry| entry.session_id == session_id)
            || state
                .replying
                .get(transfer_id)
                .is_some_and(|owner| owner.session_id == session_id)
    }

    // Order an explicit copy with offers before asynchronous target verification begins.
    fn hand_off_copy(&self, receive: u64, sequence: u32) -> Option<PathCopy> {
        let mut state = self.lock();
        let request = state.next_instance()?;
        state.start_copy(receive, request, sequence)
    }

    pub(crate) fn cancel_transfer(&self, session_id: &str, transfer_id: &str) {
        let mut state = self.lock();
        if let Some(entry) = state
            .active
            .get_mut(transfer_id)
            .filter(|e| e.session_id == session_id)
        {
            entry.request_cancel();
        } else if state
            .replying
            .get(transfer_id)
            .is_some_and(|owner| owner.instance_id == state.latest_copy)
        {
            state.cancel_copy(Some(session_id));
        }
    }

    /// Stops running transfers while the session is paused. Files that already
    /// arrived stay known, and so does the limit on opening their folders.
    pub(crate) fn cancel_session(&self, session_id: &str) {
        let mut state = self.lock();
        state.cancel_copy(Some(session_id));
        for entry in state
            .active
            .values_mut()
            .filter(|e| e.session_id == session_id)
        {
            entry.request_cancel();
        }
    }

    pub(crate) fn end_session(&self, session_id: &str) {
        let mut state = self.lock();
        state.cancel_copy(Some(session_id));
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
        state.cancel_copy(None);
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

fn file_refusal(transfer_id: String, reason: &'static str) -> WireMessage {
    WireMessage::FileAccept {
        transfer_id,
        accepted: false,
        reason: Some(reason.into()),
        saved_name: None,
        diag: None,
    }
}

pub(super) async fn refuse_file(
    responses: &mpsc::Sender<WireMessage>,
    transfer_id: String,
    reason: &'static str,
) -> Result<(), String> {
    responses
        .send(file_refusal(transfer_id, reason))
        .await
        .map_err(|_| "Session ended".into())
}

async fn registered_or_refuse(
    shared: &SessionShared,
    generation: u64,
    responses: &mpsc::Sender<WireMessage>,
    transfer_id: &str,
    registration: Result<RegisteredTransfer, String>,
) -> Result<Option<RegisteredTransfer>, String> {
    let permitted = shared.privacy.permits(generation);
    let _reply_id = match registration {
        Ok(registered) if permitted => return Ok(Some(registered)),
        Ok(registered) => Some(registered.into_reply()),
        Err(_) => None,
    };
    let reason = if permitted {
        transfer_reason::BUSY
    } else {
        transfer_reason::DESKTOP
    };
    refuse_file(responses, transfer_id.into(), reason).await?;
    Ok(None)
}

async fn accept_and_attach(
    slot: &ReceiveSlot,
    responses: &mpsc::Sender<WireMessage>,
    initial_saved: String,
    attach_rx: oneshot::Receiver<TailnetTlsStream>,
    accepted_sent: &mut bool,
    permitted: impl FnOnce() -> bool,
) -> Result<TailnetTlsStream, String> {
    let permit = timeout(CONTROL_TIMEOUT, responses.reserve())
        .await
        .map_err(|_| "File control queue timed out".to_owned())?
        .map_err(|_| "File control channel closed".to_owned())?;
    if !permitted() {
        return Err("Receive not permitted".into());
    }
    permit.send(WireMessage::FileAccept {
        transfer_id: slot.transfer_id.clone(),
        accepted: true,
        reason: None,
        saved_name: Some(initial_saved),
        diag: None,
    });
    *accepted_sent = true;
    timeout(ATTACH_EXPIRY, attach_rx)
        .await
        .map_err(|_| "File stream attach timed out".to_owned())?
        .map_err(|_| "File stream attach cancelled".to_owned())
}

fn receive_permitted(
    shared: &SessionShared,
    snapshot: &watch::Receiver<Arc<SessionSnapshot>>,
) -> bool {
    shared.has_ext(EXT_FILE_TRANSFER)
        && !shared.is_view_only()
        && !shared.files_held()
        && snapshot.borrow().desktop == DesktopKind::Default
        && console_desktop() == DesktopKind::Default
}

// An offer precedes the separately verified attachment. Don't create a partial
// file or disclose a collision name based on the session's original tags.
fn offer_tags_permitted(
    shared: &SessionShared,
    instance_id: u64,
    verify: impl FnOnce(Ipv4Addr) -> Option<VerifiedPeer>,
) -> bool {
    let Some(policy) = shared.file_policy() else {
        return false;
    };
    let required = policy.is_restricted();
    let mut checked = if required {
        verify(shared.peer.tailscale_ip)
    } else {
        None
    };
    if !shared.with_file_slot(|active| {
        // A cancelled blocking task can outlive its slot, even on the same
        // transport. Keep worker -> registry lock order through publication.
        let registry = shared.file_registry();
        let state = registry.lock();
        if !state.active.values().any(|entry| {
            entry.instance_id == instance_id
                && Arc::ptr_eq(&entry.scope_held, &active.scope_held)
                && if entry.attach_tx.is_some() {
                    entry.awaiting_attachment()
                } else {
                    !entry.sealed && !entry.session_ended && !*entry.cancel_tx.borrow()
                }
        }) {
            return false;
        }
        if !required {
            return true;
        }
        let now = now_unix();
        let Some(fresh) = checked
            .as_mut()
            .filter(|p| super::same_peer(&active.peer, p) && !p.is_expired(now))
        else {
            active.tag_history.invalidate(&mut active.peer, now);
            return false;
        };
        if fresh.verified_at_unix < shared.peer.verified_at_unix {
            return false;
        }
        // Publish even a loss of membership. If a newer renewal won the
        // race, neither its tags nor the offer's can stand in for the other.
        active.publish_peer(fresh);
        super::permits_tags(&policy, fresh) && super::permits_tags(&policy, &active.peer)
    }) {
        return false;
    }
    // A policy edit concurrent with the lookup either saw the new evidence
    // or is reflected in this read. A skipped lookup cannot prove membership.
    shared.live_file_policy().is_some_and(|current| {
        !current.is_restricted()
            || checked
                .as_ref()
                .is_some_and(|peer| super::permits_tags(&current, peer))
    })
}

async fn picker_tags_permitted(shared: &Arc<SessionShared>, instance_id: u64) -> bool {
    let owner = shared.clone();
    tokio::task::spawn_blocking(move || {
        offer_tags_permitted(&owner, instance_id, |ip| {
            CliTailscaleClient::new().verify_peer(ip).ok()
        })
    })
    .await
    .unwrap_or(false)
}

async fn approve_host_pick(
    mut registered: RegisteredTransfer,
    shared: &SessionShared,
    snapshot: &watch::Receiver<Arc<SessionSnapshot>>,
    responses: &mpsc::Sender<WireMessage>,
    generation: u64,
    check_tags: impl Future<Output = bool>,
) -> Result<Option<RegisteredTransfer>, String> {
    // Keep the original place in the response queue even if approval becomes a refusal.
    let reserve = responses.reserve();
    tokio::pin!(reserve);
    let mut privacy = shared.privacy.subscribe();
    let available = tokio::select! {
        biased;
        _ = registered.cancel_rx.wait_for(|v| *v) => None,
        _ = privacy.wait_for(|_| !shared.privacy.permits(generation)) => None,
        result = &mut reserve => Some(result.map_err(|_| "Session ended")?),
    };
    let tags_ok = available.is_some()
        && tokio::select! {
            biased;
            _ = registered.cancel_rx.wait_for(|v| *v) => false,
            _ = privacy.wait_for(|_| !shared.privacy.permits(generation)) => false,
            _ = responses.closed() => false,
            allowed = check_tags => allowed,
        };
    let cancelled = *registered.cancel_rx.borrow();
    let permit = match available {
        Some(permit)
            if tags_ok
                && !cancelled
                && shared.privacy.permits(generation)
                && !shared.is_held()
                && receive_permitted(shared, snapshot) =>
        {
            permit
        }
        pending => {
            let reply = registered.into_reply();
            let permit = match pending {
                Some(permit) => permit,
                None => reserve.await.map_err(|_| "Session ended")?,
            };
            permit.send(file_refusal(
                reply.slot.transfer_id.clone(),
                transfer_reason::DESKTOP,
            ));
            return Ok(None);
        }
    };
    permit.send(WireMessage::FileAccept {
        transfer_id: registered.slot.transfer_id.clone(),
        accepted: true,
        reason: None,
        saved_name: None,
        diag: None,
    });
    Ok(Some(registered))
}

/// A picker request only reserves a one-use, peer-bound auxiliary stream. It
/// contains no path. Only the attached stream can initiate the local dialog.
pub(super) async fn handle_host_pick(
    transfer_id: String,
    token: Zeroizing<String>,
    shared: Arc<SessionShared>,
    mut snapshot: watch::Receiver<Arc<SessionSnapshot>>,
    responses: mpsc::Sender<WireMessage>,
    generation: u64,
) -> Result<(), String> {
    if !shared.has_ext(tailnet_desk_protocol::EXT_HOST_FILE_PICKER)
        || !shared.has_ext(tailnet_desk_protocol::EXT_DESKTOP_STATE)
        || !shared.privacy.permits(generation)
        || !receive_permitted(&shared, &snapshot)
    {
        drop(token);
        return refuse_file(&responses, transfer_id, transfer_reason::DESKTOP).await;
    }
    let registration = shared.file_registry().register_on(
        &shared.session_id,
        &shared.peer,
        shared.scope_held.clone(),
        transfer_id.clone(),
        token,
    );
    let Some(registered) =
        registered_or_refuse(&shared, generation, &responses, &transfer_id, registration).await?
    else {
        return Ok(());
    };
    let instance_id = registered.slot.instance_id;
    let Some(registered) = approve_host_pick(
        registered,
        &shared,
        &snapshot,
        &responses,
        generation,
        picker_tags_permitted(&shared, instance_id),
    )
    .await?
    else {
        return Ok(());
    };
    let RegisteredTransfer {
        slot,
        attach_rx,
        mut cancel_rx,
    } = registered;
    tokio::spawn(async move {
        let starting = snapshot.clone();
        let revoked = async {
            loop {
                tokio::select! {
                    change = snapshot.changed() => if change.is_err() { break; },
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
                if !shared.privacy.permits(generation) || !receive_permitted(&shared, &snapshot) {
                    break;
                }
            }
        };
        let picker = async {
            let stream = timeout(ATTACH_EXPIRY, attach_rx)
                .await
                .map_err(|_| "File stream attach timed out")?
                .map_err(|_| "File stream attach cancelled")?;
            if !shared.privacy.permits(generation) || !receive_permitted(&shared, &starting) {
                return Err("Receive not permitted".to_owned());
            }
            selection::serve_service_selection(stream, transfer_id.clone(), || async {
                picker_tags_permitted(&shared, instance_id).await
                    && shared.privacy.permits(generation)
                    && receive_permitted(&shared, &starting)
            })
            .await
        };
        tokio::select! {
            biased;
            _ = cancel_rx.wait_for(|v| *v) => return,
            _ = responses.closed() => return,
            _ = revoked => (),
            _ = picker => return,
        }
        drop(cancel_rx);
        let _reply = slot.into_reply(false);
        let _ = responses
            .send(WireMessage::FileCancel {
                transfer_id,
                reason: "Cancelled".into(),
            })
            .await;
    });
    Ok(())
}

pub(super) struct IncomingOffer {
    pub(super) transfer_id: String,
    pub(super) file_name: String,
    pub(super) size_bytes: u64,
    pub(super) sha256_hex: String,
    pub(super) token: Zeroizing<String>,
    pub(super) copy_path_to_clipboard: bool,
}

/// Admit the offer in stream order and leave disk I/O to the transfer task.
pub(super) async fn handle_file_offer(
    offer: IncomingOffer,
    shared: Arc<SessionShared>,
    snapshot: watch::Receiver<Arc<SessionSnapshot>>,
    responses: mpsc::Sender<WireMessage>,
    generation: u64,
    clipboard: Arc<ClipboardWorker>,
) -> Result<(), String> {
    let desktop = snapshot.borrow().desktop;
    let held = shared.files_held() || !shared.privacy.permits(generation);
    let view_only = shared.is_view_only();
    let default = desktop == DesktopKind::Default && console_desktop() == DesktopKind::Default;
    if held || view_only || !default {
        drop(offer.token);
        return refuse_file(&responses, offer.transfer_id, transfer_reason::DESKTOP).await;
    }
    let safe_name = match validate_file_offer(&offer, desktop, view_only, held) {
        Ok(name) => name,
        Err(_) => {
            drop(offer.token);
            return refuse_file(&responses, offer.transfer_id, transfer_reason::METADATA).await;
        }
    };
    let registry = shared.file_registry();
    let registration = registry.register_on(
        &shared.session_id,
        &shared.peer,
        shared.scope_held.clone(),
        offer.transfer_id.clone(),
        offer.token,
    );
    let Some(registered) = registered_or_refuse(
        &shared,
        generation,
        &responses,
        &offer.transfer_id,
        registration,
    )
    .await?
    else {
        return Ok(());
    };
    tokio::spawn(async move {
        let RegisteredTransfer {
            slot,
            attach_rx,
            mut cancel_rx,
        } = registered;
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
                generation,
            ) => res,
        };
        drop(cancel_rx);
        let transfer_id = offer.transfer_id;
        let saved = result.is_ok();
        let mut reply = slot.into_reply(saved && offer.copy_path_to_clipboard);
        let notice = match result {
            Ok(saved) => {
                let epoch = (reply.copy.as_ref().is_some_and(PathCopy::pending)
                    && shared.privacy.permits(generation)
                    && receive_permitted(&shared, &snapshot))
                .then(|| shared.clipboard_epoch());
                reply.completed(transfer_id, saved, &clipboard, epoch).await
            }
            Err(_)
                if !accepted_sent
                    && (!shared.privacy.permits(generation)
                        || !receive_permitted(&shared, &snapshot)) =>
            {
                file_refusal(transfer_id, transfer_reason::DESKTOP)
            }
            Err(_) if reply.cancelled => WireMessage::FileCancel {
                transfer_id,
                reason: "Cancelled".into(),
            },
            Err(error) if !accepted_sent => WireMessage::FileAccept {
                transfer_id,
                accepted: false,
                reason: Some(transfer_reason::from_local(&error.reason, false).into()),
                saved_name: None,
                diag: transfer_reason::sanitize_diag(error.diag.as_deref()),
            },
            Err(error) => WireMessage::FileComplete {
                transfer_id,
                ok: false,
                saved_path_label: None,
                reason: Some(transfer_reason::from_local(&error.reason, true).into()),
                diag: transfer_reason::sanitize_diag(error.diag.as_deref()),
                path_copied: false,
            },
        };
        if !reply.queue(&responses, notice, accepted_sent).await {
            tracing::warn!(
                saved,
                accepted_sent,
                "File transfer notification not queued"
            );
        }
    });
    Ok(())
}

impl ReceiveReply {
    async fn completed(
        &mut self,
        transfer_id: String,
        (saved_name, path): (String, PathBuf),
        clipboard: &ClipboardWorker,
        epoch: Option<u64>,
    ) -> WireMessage {
        let path_copied = match (self.copy.take(), epoch, path.to_str()) {
            (Some(copy), Some(epoch), Some(raw)) => {
                let clean = raw.strip_prefix(r"\\?\").unwrap_or(raw);
                // Once writing starts, wait for the actual result before reporting FileComplete.
                clipboard
                    .write_received_file_path(epoch, clean.to_owned(), copy)
                    .await
            }
            _ => false,
        };
        WireMessage::FileComplete {
            transfer_id,
            ok: true,
            saved_path_label: Some(saved_name),
            reason: None,
            diag: None,
            path_copied,
        }
    }

    async fn queue(
        self,
        responses: &mpsc::Sender<WireMessage>,
        notice: WireMessage,
        accepted_sent: bool,
    ) -> bool {
        // Keep the ID until delivery. An admission failure must reach the viewer even
        // if approval itself timed out; accepted transfers keep their completion deadline.
        if !accepted_sent {
            return responses.send(notice).await.is_ok();
        }
        matches!(
            timeout(CONTROL_TIMEOUT, responses.send(notice)).await,
            Ok(Ok(()))
        )
    }
}

/// Removes what the last run was still receiving for the user who is here now or signs in next.
pub(super) fn remove_leftovers(store: &crate::store::HostStore) {
    leftovers::sweep_later(store);
}

// A closed producer means cancellation, including for an empty transfer.
// Only an explicit Finish can authorize verification and publication.
enum DiskWrite {
    Chunk {
        offset: u64,
        wire: Packet,
        payload_start: usize,
    },
    Finish,
}

async fn receive_chunks(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
    size_bytes: u64,
    tx: mpsc::Sender<DiskWrite>,
) -> Result<(), FileError> {
    let mut received = 0;
    while received < size_bytes {
        let wire = timeout(STREAM_IDLE, read_packet(stream, FILE_CHUNK_SIZE * 2 + 8))
            .await
            .map_err(|_| "File stream read timeout")??;
        let (offset, bytes, consumed) =
            decode_file_chunk_ref(&wire).map_err(|_| "Invalid file chunk frame")?;
        if consumed != wire.len() {
            return Err("Trailing file chunk data".into());
        }
        let n = bytes.len() as u64;
        if offset != received || n == 0 || n > size_bytes - received {
            return Err("Invalid file chunk".into());
        }
        // Transfer the packet to the writer, not a second copy of its payload.
        let chunk = DiskWrite::Chunk {
            offset,
            payload_start: consumed - bytes.len(),
            wire,
        };
        if tx.send(chunk).await.is_err() {
            return Ok(());
        }
        received += n;
    }
    let _ = tx.send(DiskWrite::Finish).await;
    Ok(())
}

fn consume_writes(
    mut rx: mpsc::Receiver<DiskWrite>,
    mut append: impl FnMut(u64, &[u8]) -> Result<(), FileError>,
) -> Result<(), FileError> {
    while let Some(write) = rx.blocking_recv() {
        match write {
            DiskWrite::Chunk {
                offset,
                wire,
                payload_start,
            } => append(offset, &wire[payload_start..])?,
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
    generation: u64,
) -> Result<(String, PathBuf), FileError> {
    let transfer_id = &slot.transfer_id;
    let instance_id = slot.instance_id;
    let registry = &slot.registry;
    if !shared.privacy.permits(generation) || !receive_permitted(shared, snapshot) {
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
        let store = owner.store();
        if !offer_tags_permitted(&owner, instance_id, |ip| {
            CliTailscaleClient::new().verify_peer(ip).ok()
        }) {
            return Err("Receive not permitted".into());
        }
        check()?;
        let actor = FileActor::query_active_console_user()?;
        // The tries after the start of the worker may be over.
        leftovers::sweep_later(store);
        let (partial, saved) = PartialFile::create(actor, &name, size_bytes)?;
        let mut partial = partial.noted(store);
        ready.send(saved).map_err(|_| "Transfer stopped")?;
        consume_writes(rx, |offset, bytes| {
            check()?;
            partial.append(offset, bytes)
        })?;
        check()?;
        partial.verify(&hash)?;
        let dir = &partial.downloads;
        let owner_identity = dir.actor.owner_identity()?;
        let (path, final_path) = (dir.dir_path.clone(), dir.final_dir_path.clone());
        let saved = partial.publish(&name, || {
            check()?;
            transfers
                .begin_commit(&owner.session_id, &id, instance_id)
                .map_err(FileError::from)
        })?;
        Ok((path, final_path, saved, owner_identity))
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
            accept_and_attach(slot, responses, saved, attach_rx, accepted_sent, || {
                shared.privacy.permits(generation)
                    && receive_permitted(shared, snapshot)
                    && !registry.is_cancelled(transfer_id, instance_id)
            })
            .await?;
        receive_chunks(&mut stream, size_bytes, tx).await
    };
    let ((), (dir_path, final_dir_path, saved, identity)) = tokio::try_join!(feed, async {
        worker
            .await
            .map_err(|_| FileError::new("File worker stopped"))?
    })?;
    let saved_path = final_dir_path.join(&saved);
    let (user_sid, windows_session) = identity.unzip();
    let record = CompletedReceive {
        session_id: shared.session_id.clone(),
        peer_id: shared.peer.peer_id.clone(),
        transfer_id: transfer_id.clone(),
        instance_id,
        dir_path,
        final_dir_path,
        saved_name: saved.clone(),
        user_sid,
    };
    registry.record_completed(record, windows_session, size_bytes);
    Ok((saved, saved_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tailnet_desk_protocol::{encode_file_chunk, encode_wire_message, AuthMode, PeerTagPolicy};

    #[tokio::test]
    async fn file_registration_refuses_stale_and_busy_once_under_backpressure() {
        let (shared, dir) = super::super::session::clipboard_fixture();
        let registry = shared.file_registry();
        let register = || {
            registry.register(
                &shared.session_id,
                &shared.peer,
                "request".into(),
                Zeroizing::new("a".repeat(64)),
            )
        };
        for stale in [true, false] {
            let existing = (!stale).then(|| register().unwrap());
            let generation = shared.privacy.generation();
            let registration = register();
            assert_eq!(registration.is_ok(), stale);
            if stale {
                shared.privacy.set(true);
                shared.privacy.set(false);
            }
            let (tx, mut rx) = mpsc::channel(1);
            tx.send(WireMessage::Pong { timestamp_ms: 1 })
                .await
                .unwrap();
            let admission = registered_or_refuse(&shared, generation, &tx, "request", registration);
            tokio::pin!(admission);
            tokio::select! {
                biased;
                _ = &mut admission => panic!("refusal must wait for capacity"),
                _ = std::future::ready(()) => {}
            }
            assert!(registry.has_receive(&shared.session_id, "request"));
            assert!(!registry.has_receive("other", "request"));
            assert!(matches!(rx.try_recv(), Ok(WireMessage::Pong { .. })));
            assert!(admission.await.unwrap().is_none());
            assert_eq!(registry.has_receive(&shared.session_id, "request"), !stale);
            let reason = if stale {
                transfer_reason::DESKTOP
            } else {
                transfer_reason::BUSY
            };
            assert_eq!(
                rx.try_recv().unwrap(),
                WireMessage::FileAccept {
                    transfer_id: "request".into(),
                    accepted: false,
                    reason: Some(reason.into()),
                    saved_name: None,
                    diag: None,
                }
            );
            assert!(rx.is_empty());
            if let Some(existing) = existing {
                assert!(!*existing.cancel_rx.borrow());
            }
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn terminal_file_notices_release_capacity_without_reusing_a_pending_id() {
        let registry = FileTransferRegistry::new();
        let peer = sample_peer();
        let register =
            |id: &str| registry.register("s", &peer, id.into(), Zeroizing::new("x".repeat(64)));
        let active = register("active").unwrap();
        for accepted in [false, true] {
            let slot = register("file").unwrap().slot;
            let stale = slot.instance_id;
            let (tx, mut rx) = mpsc::channel(1);
            tx.try_send(WireMessage::Pong { timestamp_ms: 1 }).unwrap();
            let notice = if accepted {
                WireMessage::FileCancel {
                    transfer_id: "file".into(),
                    reason: "Cancelled".into(),
                }
            } else {
                file_refusal("file".into(), transfer_reason::DESKTOP)
            };
            let queued = slot.into_reply(false).queue(&tx, notice.clone(), accepted);
            tokio::pin!(queued);
            tokio::select! {
                biased;
                _ = &mut queued => panic!("notice must wait for capacity"),
                _ = std::future::ready(()) => {}
            }
            assert!(registry.has_receive("s", "file"));
            assert!(!registry.has_receive("other", "file"));
            assert!(register("file").is_err());
            let next = register("next").unwrap();
            assert!(register("overflow").is_err());
            registry.cancel_transfer("s", "file");
            assert!(!*active.cancel_rx.borrow() && !*next.cancel_rx.borrow());
            drop(next);
            assert!(matches!(rx.try_recv(), Ok(WireMessage::Pong { .. })));
            assert!(queued.await);
            assert!(!registry.has_receive("s", "file"));
            assert_eq!(rx.try_recv().unwrap(), notice);
            assert!(rx.is_empty());
            let fresh = Zeroizing::new("y".repeat(64));
            let replacement = registry
                .register("s", &peer, "file".into(), fresh.clone())
                .unwrap();
            assert!(registry.is_cancelled("file", stale));
            assert!(registry.begin_commit("s", "file", stale).is_err());
            assert!(registry
                .claim_attach("s", "file", &"x".repeat(64), &peer, true)
                .is_err());
            assert!(registry
                .claim_attach("s", "file", &fresh, &peer, true)
                .is_ok());
            assert!(!*replacement.cancel_rx.borrow());
        }
    }

    fn saved_receive(registry: &FileTransferRegistry, id: &str) -> RegisteredTransfer {
        let peer = sample_peer();
        let receive = registry
            .register("s", &peer, id.into(), Zeroizing::new("x".repeat(64)))
            .unwrap();
        let instance_id = receive.slot.instance_id;
        registry.begin_commit("s", id, instance_id).unwrap();
        registry.record_completed(
            CompletedReceive {
                session_id: "s".into(),
                peer_id: peer.peer_id,
                transfer_id: id.into(),
                instance_id,
                dir_path: PathBuf::new(),
                final_dir_path: PathBuf::new(),
                saved_name: "saved.txt".into(),
                user_sid: None,
            },
            None,
            1,
        );
        receive
    }

    #[tokio::test]
    async fn saved_file_releases_capacity_during_path_copy_and_blocked_completion() {
        let (shared, dir) = super::super::session::clipboard_fixture();
        let (clipboard, jobs) = super::super::clipboard::HeldJobs::worker(&shared);
        let registry = shared.file_registry();
        let register = |id: &str| {
            registry.register("s", &shared.peer, id.into(), Zeroizing::new("x".repeat(64)))
        };
        let active = register("active").unwrap();
        let mut reply = saved_receive(&registry, "saved").slot.into_reply(true);
        let copy = reply.copy.clone().unwrap();
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(WireMessage::Pong { timestamp_ms: 1 }).unwrap();
        let finish = async {
            let notice = reply
                .completed(
                    "saved".into(),
                    ("saved.txt".into(), PathBuf::from(r"C:\saved.txt")),
                    &clipboard,
                    Some(shared.clipboard_epoch()),
                )
                .await;
            reply.queue(&tx, notice, true).await
        };
        tokio::pin!(finish);
        tokio::select! {
            biased;
            _ = &mut finish => panic!("the clipboard job has not answered"),
            _ = std::future::ready(()) => {}
        }
        assert!(!clipboard.commits().is_idle());
        assert!(registry.has_receive("s", "saved"));
        assert!(!registry.has_receive("other", "saved"));
        assert!(register("saved").is_err());
        let next = register("next").unwrap();
        assert!(register("overflow").is_err());
        registry.cancel_transfer("other", "saved");
        assert!(copy.pending());
        registry.cancel_transfer("s", "saved");
        assert!(!copy.pending());
        assert!(!*next.cancel_rx.borrow() && !*active.cancel_rx.borrow());
        drop(next);
        drop(jobs);
        tokio::select! {
            biased;
            _ = &mut finish => panic!("completion must wait for the writer"),
            _ = std::future::ready(()) => {}
        }
        assert!(clipboard.commits().is_idle());
        assert!(registry.has_receive("s", "saved"));
        assert!(register("saved").is_err());
        let following = register("following").unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            WireMessage::Pong { timestamp_ms: 1 }
        );
        assert!(finish.await);
        assert!(!registry.has_receive("s", "saved"));
        assert_eq!(
            rx.try_recv().unwrap(),
            WireMessage::FileComplete {
                transfer_id: "saved".into(),
                ok: true,
                saved_path_label: Some("saved.txt".into()),
                reason: None,
                diag: None,
                path_copied: false,
            }
        );
        assert!(rx.is_empty());
        drop(following);
        assert!(register("saved").is_ok());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cancellation_after_sealing_withdraws_only_the_saved_path() {
        let registry = FileTransferRegistry::new();
        let saved = saved_receive(&registry, "saved");
        registry.cancel_transfer("s", "saved");
        assert!(!*saved.cancel_rx.borrow());
        let reply = saved.slot.into_reply(true);
        assert!(!reply.cancelled);
        assert!(reply.copy.is_none());
    }

    #[test]
    fn newer_saved_path_survives_late_completion_and_cancellation_of_older_receives() {
        let registry = FileTransferRegistry::new();
        let older = saved_receive(&registry, "older");
        let current = saved_receive(&registry, "current").slot.into_reply(true);
        let late = older.slot.into_reply(true);
        assert!(late.copy.is_none());
        registry.cancel_transfer("s", "older");
        assert!(current.copy.as_ref().unwrap().pending());

        let newer = saved_receive(&registry, "newer").slot.into_reply(true);
        assert!(!current.copy.as_ref().unwrap().pending());
        registry.cancel_transfer("s", "current");
        drop(current);
        registry.cancel_session("other");
        assert!(newer.copy.as_ref().unwrap().pending());
        registry.end_session("s");
        assert!(!newer.copy.as_ref().unwrap().pending());
    }

    #[test]
    fn explicit_path_and_automatic_copies_follow_request_order_not_io_completion() {
        let registry = FileTransferRegistry::new();
        let slow = saved_receive(&registry, "slow");
        let pending = saved_receive(&registry, "pending").slot.into_reply(true);
        let manual = registry.hand_off_copy(pending.slot.instance_id, 7).unwrap();
        assert!(!pending.copy.as_ref().unwrap().pending());
        assert!(slow.slot.into_reply(true).copy.is_none());
        registry.cancel_transfer("s", "pending");
        drop(pending);
        assert!(manual.pending());

        let newer = saved_receive(&registry, "newer").slot.into_reply(true);
        assert!(!manual.pending());
        assert!(newer.copy.as_ref().unwrap().pending());
        let last = registry.hand_off_copy(newer.slot.instance_id, 8).unwrap();
        assert!(!newer.copy.as_ref().unwrap().pending());
        drop(newer);
        assert!(last.pending());
        registry.cancel_session("s");
        assert!(!last.pending());
    }

    #[tokio::test]
    async fn stalled_refusals_are_bounded_and_aborting_one_releases_its_id() {
        let registry = FileTransferRegistry::new();
        let peer = sample_peer();
        let register =
            |id: String| registry.register("s", &peer, id, Zeroizing::new("x".repeat(64)));
        let (tx, _rx) = mpsc::channel(1);
        tx.try_send(WireMessage::Pong { timestamp_ms: 1 }).unwrap();
        let mut blocked = Vec::new();
        for n in 0..MAX_TRACKED_RECEIVES {
            let id = n.to_string();
            let reply = register(id.clone()).unwrap().into_reply();
            let notice = file_refusal(id, transfer_reason::DESKTOP);
            let mut wait = Box::pin(reply.queue(&tx, notice, false));
            tokio::select! {
                biased;
                _ = &mut wait => panic!("refusal must wait for capacity"),
                _ = std::future::ready(()) => {}
            }
            blocked.push(wait);
        }
        assert!(register("overflow".into()).is_err());
        drop(blocked.pop());
        assert!(register((MAX_TRACKED_RECEIVES - 1).to_string()).is_ok());
        assert!(register("0".into()).is_err());
    }

    #[tokio::test]
    async fn revoked_pick_releases_attachment_and_keeps_its_response_order() {
        let (shared, dir) = super::super::session::clipboard_fixture();
        let registry = shared.file_registry();
        let (_layout, snapshot) = watch::channel(Arc::new(SessionSnapshot::initial(vec![], false)));
        let token = Zeroizing::new("a".repeat(64));
        let register = |id: &str| {
            registry.register(&shared.session_id, &shared.peer, id.into(), token.clone())
        };
        let active = register("active").unwrap();
        for pause in [true, false] {
            let picker = register("picker").unwrap();
            let attachment = registry
                .claim_attach(&shared.session_id, "picker", &token, &shared.peer, true)
                .unwrap();
            let (tx, mut rx) = mpsc::channel(1);
            tx.try_send(WireMessage::Pong { timestamp_ms: 1 }).unwrap();
            let approval = approve_host_pick(
                picker,
                &shared,
                &snapshot,
                &tx,
                shared.privacy.generation(),
                std::future::ready(true),
            );
            tokio::pin!(approval);
            tokio::select! {
                biased;
                _ = &mut approval => panic!("approval must wait for capacity"),
                _ = std::future::ready(()) => {}
            }
            assert!(register("next").is_err());
            let later = tx.send(WireMessage::Pong { timestamp_ms: 2 });
            tokio::pin!(later);
            tokio::select! {
                biased;
                _ = &mut later => panic!("later reply must also wait"),
                _ = std::future::ready(()) => {}
            }
            if pause {
                shared.privacy.set(true);
                shared.privacy.set(false);
            } else {
                shared.cancel_file_transfer("picker");
            }
            tokio::select! {
                biased;
                _ = &mut approval => panic!("refusal must wait for capacity"),
                _ = std::future::ready(()) => {}
            }
            assert!(attachment.is_closed());
            assert!(register("picker").is_err());
            let next = register("next").unwrap();
            shared.cancel_file_transfer("picker");
            assert!(!*next.cancel_rx.borrow() && !*active.cancel_rx.borrow());
            assert_eq!(
                rx.try_recv().unwrap(),
                WireMessage::Pong { timestamp_ms: 1 }
            );
            tokio::select! {
                biased;
                result = &mut approval => assert!(result.unwrap().is_none()),
                _ = std::future::ready(()) => panic!("refusal lost its queue position"),
            }
            assert_eq!(
                rx.try_recv().unwrap(),
                file_refusal("picker".into(), transfer_reason::DESKTOP)
            );
            later.await.unwrap();
            assert_eq!(
                rx.try_recv().unwrap(),
                WireMessage::Pong { timestamp_ms: 2 }
            );
            assert!(rx.is_empty());
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cancelling_a_picker_during_tag_verification_releases_its_stream_and_slot() {
        let (shared, dir) = super::super::session::clipboard_fixture();
        let registry = shared.file_registry();
        let (_layout, snapshot) = watch::channel(Arc::new(SessionSnapshot::initial(vec![], false)));
        let token = Zeroizing::new("a".repeat(64));
        let register = || {
            registry.register(
                &shared.session_id,
                &shared.peer,
                "picker".into(),
                token.clone(),
            )
        };
        let picker = register().unwrap();
        let attachment = registry
            .claim_attach(&shared.session_id, "picker", &token, &shared.peer, true)
            .unwrap();
        let (tx, mut rx) = mpsc::channel(1);
        let approval = approve_host_pick(
            picker,
            &shared,
            &snapshot,
            &tx,
            shared.privacy.generation(),
            std::future::pending(),
        );
        tokio::pin!(approval);
        tokio::select! {
            biased;
            _ = &mut approval => panic!("approval did not wait for tag verification"),
            _ = std::future::ready(()) => {}
        }
        assert!(rx.is_empty());
        shared.cancel_file_transfer("picker");
        tokio::select! {
            biased;
            result = &mut approval => assert!(result.unwrap().is_none()),
            _ = std::future::ready(()) => panic!("cancellation waited on tag verification"),
        }
        assert!(attachment.is_closed());
        assert_eq!(
            rx.try_recv().unwrap(),
            file_refusal("picker".into(), transfer_reason::DESKTOP)
        );
        assert!(register().is_ok());
        let _ = fs::remove_dir_all(dir);
    }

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
            let mut wire = Vec::new();
            for i in 0..32 {
                wire.extend(encode_file_chunk(i, &[i as u8]).unwrap());
            }
            let expected = if finish { 32 } else { 33 };
            let read = receive_chunks(&mut wire.as_slice(), expected, tx).await;
            assert_eq!(read.is_ok(), finish);
            let result = writer.await.unwrap();
            if finish {
                assert_eq!(result.unwrap(), (0..32).collect::<Vec<_>>());
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[tokio::test]
    async fn receive_chunks_writes_the_short_last_payload_and_stops_at_the_offered_size() {
        let first = vec![0xab; FILE_CHUNK_SIZE];
        let mut wire = encode_file_chunk(0, &first).unwrap();
        wire.extend(encode_file_chunk(first.len() as u64, b"end").unwrap());
        let trailing = encode_file_chunk(0, b"next").unwrap();
        wire.extend_from_slice(&trailing);
        let mut stream = wire.as_slice();
        let (tx, rx) = mpsc::channel(3);
        receive_chunks(&mut stream, first.len() as u64 + 3, tx)
            .await
            .unwrap();
        assert_eq!(stream, trailing);
        tokio::task::spawn_blocking(move || {
            let mut written = 0;
            consume_writes(rx, |offset, payload| {
                assert_eq!(offset, written);
                if offset == 0 {
                    assert_eq!(payload, first);
                } else {
                    assert_eq!(payload, b"end");
                }
                written += payload.len() as u64;
                Ok(())
            })
            .unwrap();
            assert_eq!(written, FILE_CHUNK_SIZE as u64 + 3);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn receive_chunks_rejects_malformed_frames_and_invalid_extents_before_writing() {
        let mut truncated = encode_file_chunk(0, b"x").unwrap();
        truncated.pop();
        let control = encode_wire_message(&WireMessage::Pong { timestamp_ms: 1 }).unwrap();
        for (wire, reason) in [
            (truncated, "Truncated frame"),
            (control, "Invalid file chunk frame"),
            (encode_file_chunk(1, b"x").unwrap(), "Invalid file chunk"),
            (encode_file_chunk(0, b"xy").unwrap(), "Invalid file chunk"),
        ] {
            let (tx, rx) = mpsc::channel(2);
            let error = receive_chunks(&mut wire.as_slice(), 1, tx)
                .await
                .unwrap_err();
            assert_eq!(error.reason, reason);
            assert!(rx.is_empty());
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
            tags: vec![],
            tags_verified: true,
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
            copy_path_to_clipboard: false,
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
        assert!(gone(&part1));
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
        assert!(gone(&part3));
        assert!(!dir.join("TailnetDesk").join("bad.bin").exists());

        // Wrong offset / oversized chunk rejected.
        let (mut p4, _) = PartialFile::create(actor, "offset.bin", 4).unwrap();
        let part4 = p4.part_path().to_path_buf();
        assert!(p4.append(1, b"ab").is_err());
        assert!(p4.append(0, b"abcde").is_err());
        assert!(p4.append(0, b"").is_err());
        drop(p4);
        assert!(gone(&part4));

        let _ = fs::remove_dir_all(&dir);
    }

    /// A deleted file keeps its name until every program has closed it. A file
    /// that was never deleted still fails the test.
    pub(super) fn gone(path: &Path) -> bool {
        (0..100).any(|_| {
            let gone = fs::symlink_metadata(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
            if !gone {
                std::thread::sleep(Duration::from_millis(20));
            }
            gone
        })
    }

    #[test]
    fn a_deleted_partial_keeps_its_name_only_while_another_program_has_it_open() {
        let (dir, actor) = temp_actor("held-part");
        let (partial, _) = PartialFile::create(actor, "held.bin", 4).unwrap();
        let part = partial.part_path().to_path_buf();
        // Opening only the attributes is allowed although the part is not shared.
        let other = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES.0)
            .open(&part)
            .unwrap();
        drop(partial);
        assert!(part.exists());
        assert!(File::open(&part).is_err());
        drop(other);
        assert!(gone(&part));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_received_file_survives_a_folder_that_is_busy_for_a_moment() {
        use crate::store::refused;
        let (dir, actor) = temp_actor("busy-folder");
        let folder = dir.join("TailnetDesk");
        let received = || {
            let (mut part, _) = PartialFile::create(actor.clone(), "report.txt", 4).unwrap();
            part.append(0, b"data").unwrap();
            part.verify(&format!("{:x}", Sha256::digest(b"data")))
                .unwrap();
            part
        };
        // Without write sharing nobody else can add a name to the folder.
        let hold = || {
            OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ.0)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
                .open(&folder)
                .unwrap()
        };
        let part = received();
        let other = hold();
        refused::then(move || drop(other));
        assert_eq!(part.publish("report.txt", || Ok(())).unwrap(), "report.txt");
        assert!(!refused::is_waiting());
        assert_eq!(fs::read(folder.join("report.txt")).unwrap(), b"data");

        // It does not wait forever, and a failure still leaves nothing behind.
        let part = received();
        let other = hold();
        assert!(part.publish("report.txt", || Ok(())).is_err());
        drop(other);
        assert!((0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            fs::read_dir(&folder).unwrap().count() == 1
        }));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_taken_name_with_a_very_long_extension_still_gets_a_number() {
        // The whole path gets longer than 259 characters with most of these names.
        let (dir, actor) = temp_actor("long-extension");
        let folder = dir.join("TailnetDesk");
        let long = |stem: &str, ch: &str, count| format!("{stem}.{}", ch.repeat(count));
        for name in [
            long("a", "x", 198),
            long("보고서", "x", 196),
            // Two UTF-16 units each, so this one is at the other limit.
            long("😀", "😀", 126),
            // The cut must not leave a space at the end.
            format!("a.{} {}", "x".repeat(192), "y".repeat(5)),
            // An ordinary extension stays whole, and only the stem gets shorter.
            format!("{}.txt", "b".repeat(196)),
        ] {
            let receive = |expected: &str| {
                let (partial, saved) = PartialFile::create(actor.clone(), &name, 0).unwrap();
                assert_eq!(partial.publish(&name, || Ok(())).unwrap(), saved);
                assert!(folder.join(&saved).exists(), "{expected}");
                saved
            };
            assert_eq!(receive("first"), name);
            let saved = receive("second");
            assert_ne!(saved, name);
            let (stem, rest) = saved.split_once(" (1)").unwrap();
            assert!(!stem.is_empty() && name.starts_with(stem), "{saved}");
            assert!(rest.starts_with('.') && name.contains(rest), "{saved}");
            assert_eq!(saved.ends_with(".txt"), name.ends_with(".txt"));
        }
        assert_eq!(numbered_file_name("파일", ".bin", 12), "파일 (12).bin");
        assert_eq!(numbered_file_name(".hidden", "", 1), ".hidden (1)");
        fs::remove_dir_all(dir).unwrap();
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
        assert!(!final_path.exists());
        assert!(gone(&part));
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
                || true,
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
        assert!(gone(&path));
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

    pub(super) fn file_session(
        mode: AuthMode,
    ) -> (PathBuf, Arc<super::super::WorkerState>, SessionShared) {
        use super::super::tests::{temp_worker_state, ticketed_session};
        let (dir, state) = temp_worker_state("file-offer");
        let mut peer = sample_peer();
        peer.tags.push("tag:office".into());
        peer.verified_at_unix -= 10;
        let (shared, _) = ticketed_session(
            &state,
            &peer,
            mode,
            vec![
                EXT_FILE_TRANSFER.into(),
                tailnet_desk_protocol::EXT_REMOTE_FILE_REVEAL.into(),
                tailnet_desk_protocol::EXT_REMOTE_FILE_HANDOFF.into(),
            ],
        );
        (dir, state, shared.with_auth_context(mode, false))
    }

    fn register_offer(shared: &SessionShared) -> RegisteredTransfer {
        shared
            .file_registry()
            .register_on(
                &shared.session_id,
                &shared.peer,
                shared.scope_held.clone(),
                "offer".into(),
                Zeroizing::new("a".repeat(64)),
            )
            .unwrap()
    }

    fn office_policy() -> PeerTagPolicy {
        PeerTagPolicy {
            network: "office.ts.net".into(),
            dns_suffix: "office.ts.net".into(),
            tags: vec!["tag:office".into()],
            ..Default::default()
        }
    }

    #[test]
    fn file_offer_rejects_lost_tags_or_a_reassigned_tailnet_address() {
        let mut peer = sample_peer();
        peer.tags.push("tag:office".into());
        for invalid in [
            None,
            Some(VerifiedPeer {
                dns_name: "laptop.other.ts.net".into(),
                ..peer.clone()
            }),
            Some(VerifiedPeer {
                peer_id: "other".into(),
                ..peer.clone()
            }),
            Some(VerifiedPeer {
                ttl_secs: 0,
                ..peer.clone()
            }),
        ] {
            let (dir, state, shared) = file_session(AuthMode::UnattendedPin);
            let offer = register_offer(&shared);
            let key = offer.slot.instance_id;
            let no_lookup = || offer_tags_permitted(&shared, key, |_| panic!("unexpected CLI"));
            assert!(no_lookup());
            state
                .store
                .change_peer_tag_policy(&office_policy())
                .unwrap();
            let mut current = shared.peer.clone();
            current.verified_at_unix += 1;
            assert!(offer_tags_permitted(&shared, key, |_| Some(
                current.clone()
            )));
            assert!(!offer_tags_permitted(&shared, key, |_| invalid));
            assert!(shared.live_file_policy().is_none());
            // An in-flight success predating the failure cannot restore proof.
            current.verified_at_unix += 1;
            assert!(!offer_tags_permitted(&shared, key, |_| Some(current)));
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn peer_tag_policy_file_offer_publishes_tag_loss_and_conflicting_answers() {
        let (dir, state, shared) = file_session(AuthMode::HostApprovalPopup);
        let offer = register_offer(&shared);
        let admit = |peer| offer_tags_permitted(&shared, offer.slot.instance_id, |_| Some(peer));
        let mut policy = office_policy();
        state.store.change_peer_tag_policy(&policy).unwrap();
        let mut untagged = shared.peer.clone();
        untagged.verified_at_unix += 1;
        untagged.tags.clear();
        assert!(!admit(untagged.clone()));
        assert!(shared.live_file_policy().is_none());
        assert!(!admit(shared.peer.clone()));

        policy.inactive_tags.clone_from(&policy.tags);
        policy.blocked_tags.push("tag:guest".into());
        state.store.change_peer_tag_policy(&policy).unwrap();
        assert!(admit(untagged.clone()));
        let mut conflicting = untagged.clone();
        conflicting.tags.push("tag:office".into());
        assert!(!admit(conflicting));
        assert!(shared.live_file_policy().is_none());
        assert!(!admit(untagged.clone()));
        untagged.verified_at_unix += 1;
        assert!(admit(untagged.clone()));
        untagged.invalidate_tags();
        assert!(!admit(untagged));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn peer_tag_policy_file_offer_rechecks_both_proofs_after_a_concurrent_renewal() {
        let (dir, state, shared) = file_session(AuthMode::HostApprovalPopup);
        let offer = register_offer(&shared);
        let mut both = office_policy();
        both.tags.push("tag:lab".into());
        for excluded in [Some("tag:lab"), Some("tag:office"), None] {
            state.store.change_peer_tag_policy(&both).unwrap();
            let allowed = offer_tags_permitted(&shared, offer.slot.instance_id, |_| {
                let mut renewed = shared.peer.clone();
                renewed.verified_at_unix += 2;
                renewed.tags = vec!["tag:lab".into()];
                assert!(state.record_peer_check(&shared, Some(&mut renewed), now_unix()));
                let mut policy = both.clone();
                policy.inactive_tags.extend(excluded.map(str::to_owned));
                state.store.change_peer_tag_policy(&policy).unwrap();
                let mut fresh = shared.peer.clone();
                fresh.verified_at_unix += 1;
                Some(fresh)
            });
            assert_eq!(allowed, excluded.is_none());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn peer_tag_policy_file_offer_cannot_publish_after_cancellation_or_transport_replacement() {
        let (dir, state, shared) = file_session(AuthMode::UnattendedPin);
        state
            .store
            .change_peer_tag_policy(&office_policy())
            .unwrap();
        let offer = register_offer(&shared);
        assert!(!offer_tags_permitted(
            &shared,
            offer.slot.instance_id,
            |_| {
                shared.cancel_file_transfer("offer");
                None
            }
        ));
        assert!(shared.live_file_policy().is_some());
        drop(offer);
        let offer = register_offer(&shared);
        let old = offer.slot.instance_id;
        drop(offer);
        let replacement = register_offer(&shared);
        assert!(!offer_tags_permitted(&shared, old, |_| None));
        assert!(shared.live_file_policy().is_some());
        let replaced_key = replacement.slot.instance_id;
        assert!(!offer_tags_permitted(&shared, replaced_key, |_| {
            let mut inner = state.inner.lock().unwrap();
            inner.active.as_mut().unwrap().scope_held = Arc::default();
            None
        }));
        let inner = state.inner.lock().unwrap();
        assert_eq!(inner.active.as_ref().unwrap().peer, shared.peer);
        drop(inner);
        assert!(shared.live_file_policy().is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn peer_tag_policy_paused_files_reject_revocation_and_expired_node_proof() {
        use super::super::tests::remember_active_device;
        for revoke in [true, false] {
            let (dir, state, shared) = file_session(AuthMode::RememberedDevice);
            let devices = remember_active_device(&state, now_unix(), false);
            let shared = shared.with_devices(devices, None);
            let mut policy = office_policy();
            policy.inactive_tags.clone_from(&policy.tags);
            state.store.change_peer_tag_policy(&policy).unwrap();
            let offer = register_offer(&shared);
            let allowed = |expected| {
                assert_eq!(shared.live_file_policy().is_some(), expected);
                assert_eq!(
                    offer_tags_permitted(&shared, offer.slot.instance_id, |_| panic!(
                        "unexpected CLI"
                    )),
                    expected
                );
                assert_eq!(
                    state
                        .file_stream_scope(&shared.session_id, &shared.peer)
                        .is_some(),
                    expected
                );
                assert_eq!(state.record_peer_check(&shared, None, now_unix()), expected);
            };
            allowed(true);
            if revoke {
                let id = &state.store.device_access(now_unix()).unwrap().devices[0].id;
                state.store.revoke_remembered_device(id).unwrap();
            } else {
                state
                    .inner
                    .lock()
                    .unwrap()
                    .active
                    .as_mut()
                    .unwrap()
                    .peer
                    .ttl_secs = 0;
            }
            allowed(false);
            state.finish_session(&shared.session_id);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn peer_tag_policy_paused_file_offers_and_actions_obey_per_pc_rules() {
        use super::super::tests::{set_cap, set_rule};
        use tailnet_desk_protocol::PeerInboundPolicy;
        for mode in [AuthMode::UnattendedPin, AuthMode::HostApprovalPopup] {
            let (dir, state, shared) = file_session(mode);
            let offer = register_offer(&shared);
            let session = &shared.peer;
            let store = shared.store();
            let mut policy = office_policy();
            policy.inactive_tags.clone_from(&policy.tags);
            store.change_peer_tag_policy(&policy).unwrap();
            let key = offer.slot.instance_id;
            let no_lookup = || offer_tags_permitted(&shared, key, |_| panic!("unexpected CLI"));
            for (rule, allowed) in [
                (PeerInboundPolicy::Blocked, false),
                (
                    PeerInboundPolicy::AlwaysApprove,
                    mode == AuthMode::HostApprovalPopup,
                ),
                (PeerInboundPolicy::Trusted, true),
            ] {
                set_rule(&state, session, rule);
                assert_eq!(no_lookup(), allowed);
                assert_eq!(shared.live_file_policy().is_some(), allowed);
            }
            for capped in [true, false] {
                set_cap(&state, session, capped);
                assert_eq!(no_lookup(), !capped);
                assert_eq!(shared.live_file_policy().is_some(), !capped);
            }
            assert!(state.record_peer_check(&shared, None, now_unix()));
            assert!(no_lookup());
            policy.blocked_tags.push("tag:guest".into());
            store.change_peer_tag_policy(&policy).unwrap();
            assert!(shared.live_file_policy().is_none());
            assert!(!offer_tags_permitted(&shared, key, |_| Some(
                session.clone()
            )));
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn peer_tag_policy_expired_consumed_or_replaced_attachment_cannot_publish() {
        let registry = FileTransferRegistry::new();
        let peer = sample_peer();
        let register = || {
            registry
                .register("s", &peer, "file".into(), Zeroizing::new("token".into()))
                .unwrap()
        };
        let check = || {
            registry
                .pending_attachment("s", "file", "token", &peer)
                .unwrap()
        };
        let pending = register();
        let expired = check();
        registry.lock().active.get_mut("file").unwrap().expires_at = Instant::now();
        assert!(!expired.publish(|| panic!("expired attachment")));
        assert!(expired.claim().is_none());
        drop(pending);

        let pending = register();
        let replaced = check();
        drop(pending);
        let _next = register();
        assert!(!replaced.publish(|| panic!("reused transfer ID")));
        assert!(replaced.claim().is_none());
        let duplicate = check();
        let _claimed = check().claim().unwrap();
        assert!(!duplicate.publish(|| panic!("token already consumed")));
        assert!(duplicate.claim().is_none());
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
        assert!(gone(&file_path));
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

    #[test]
    fn published_files_carry_mark_of_the_web_zone_identifier_atomically() {
        let (dir, actor) = temp_actor("motw-publish");
        let folder = dir.join("TailnetDesk");
        let cases: &[(&str, &[u8])] = &[
            ("setup.exe", b"MZ-payload"),
            ("empty.lnk", b""),
            ("보고서.docx", b"office-doc"),
        ];
        for &(name, payload) in cases {
            let (mut partial, _) =
                PartialFile::create(actor.clone(), name, payload.len() as u64).unwrap();
            if !payload.is_empty() {
                partial.append(0, payload).unwrap();
            }
            partial
                .verify(&format!("{:x}", Sha256::digest(payload)))
                .unwrap();
            let saved = partial.publish(name, || Ok(())).unwrap();
            let published = folder.join(&saved);
            assert_eq!(fs::read(&published).unwrap(), payload);
            assert_eq!(
                motw::tests::read_zone_identifier(&published).unwrap(),
                motw::ZONE_IDENTIFIER_DATA
            );
        }

        // Collision-numbered and >260-char paths also retain MOTW across rename.
        let (mut dup, _) = PartialFile::create(actor.clone(), "setup.exe", 4).unwrap();
        dup.append(0, b"dup!").unwrap();
        dup.verify(&format!("{:x}", Sha256::digest(b"dup!")))
            .unwrap();
        let saved_dup = dup.publish("setup.exe", || Ok(())).unwrap();
        assert_eq!(saved_dup, "setup (1).exe");
        assert_eq!(
            motw::tests::read_zone_identifier(&folder.join(&saved_dup)).unwrap(),
            motw::ZONE_IDENTIFIER_DATA
        );

        let long_name = format!("{}.exe", "m".repeat(196));
        let (mut long_part, _) = PartialFile::create(actor, &long_name, 3).unwrap();
        long_part.append(0, b"lng").unwrap();
        long_part
            .verify(&format!("{:x}", Sha256::digest(b"lng")))
            .unwrap();
        let saved_long = long_part.publish(&long_name, || Ok(())).unwrap();
        assert_eq!(
            motw::tests::read_zone_identifier(&folder.join(&saved_long)).unwrap(),
            motw::ZONE_IDENTIFIER_DATA
        );

        fs::remove_dir_all(&dir).unwrap();
    }
}
