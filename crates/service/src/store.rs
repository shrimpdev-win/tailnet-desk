//! Administrator UAC policy and SYSTEM-scoped host storage under `%ProgramData%\TailnetDesk`.
use super::{desktop::is_elevated_admin_or_system, ServiceError};
pub(crate) mod growth;
pub(crate) mod partials;
mod peer_policy;
mod reconnect;
mod remember;
pub(crate) mod security_log;
pub(crate) mod totp_otc;
pub(crate) mod watch;
pub use peer_policy::{inbound_declined, PeerPolicyChange};
pub(crate) use reconnect::automatic as reconnects_by_itself;
pub use reconnect::{is_reconnect_client_name, reconnect_client_name};
pub use remember::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{Read, Seek, SeekFrom, Write},
    net::Ipv4Addr,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Arc, Mutex},
    time::{Duration, Instant},
};
use tailnet_desk_protocol::{DiagEntry, DiagSummary, ServiceHostOptions};
use tailnet_desk_tailnet::{fingerprint_from_der, PinCredential, TlsIdentity};
use windows::{
    core::{w, HSTRING, PCWSTR},
    Win32::{
        Foundation::{
            LocalFree, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND,
            ERROR_LOCK_VIOLATION, ERROR_NOT_ENOUGH_MEMORY, ERROR_NO_SYSTEM_RESOURCES,
            ERROR_OUTOFMEMORY, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION,
            ERROR_UNSUPPORTED_TYPE, GENERIC_WRITE, HANDLE, HLOCAL, WIN32_ERROR,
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
            FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, INVALID_FILE_ATTRIBUTES, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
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
// Host options and PINs have fixed fields. The generated certificate has one
// validated DNS name and IPv4 address; even 128 disconnect digests with u64
// deadlines take under 16 KiB. Leave room for JSON and DPAPI envelopes.
const MAX_HOST_RECORD_BYTES: u64 = 64 * 1024;
pub(crate) const READ_TRIES: u32 = 5;
const READ_RETRY: Duration = Duration::from_millis(50);
/// A change holds its lock for some milliseconds.
const LOCK_WAIT: Duration = Duration::from_secs(5);
const LOCK_RETRY: Duration = Duration::from_millis(10);
pub(crate) const BUSY_TRIES: u32 = 11;
const BUSY_RETRY: Duration = Duration::from_millis(30);
/// All that `write_atomic` saves.
const SAVED_FILES: [&str; 12] = [
    HOST_KEY_FILE,
    PIN_FILE,
    CONFIG_FILE,
    growth::FILE,
    growth::REVOKED,
    partials::FILE,
    peer_policy::FILE,
    reconnect::FILE,
    remember::FILE,
    remember::RETIRED,
    security_log::FILE,
    totp_otc::FILE,
];
const DIAG_LOG_FILE: &str = "diag.log";
const SERVICE_LOG_FILE: &str = "service.log";
const APP_LOG_FILE: &str = "app.log";
const MAX_DIAG_LOG_BYTES: u64 = 64 * 1024;
const KEEP_DIAG_LOG_BYTES: usize = 32 * 1024;
const DIAG_READ_CAP: usize = 16 * 1024;
const DIAG_DEFAULT_ENTRIES: usize = 20;
const DIAG_WINDOW: Duration = Duration::from_secs(60);
const MAX_DIAG_KEYS: usize = 64;
static DIAG_FLOOD: Mutex<Vec<DiagBurst>> = Mutex::new(Vec::new());
static DIAG_LOG_LOCK: Mutex<()> = Mutex::new(());

pub fn default_host_options() -> ServiceHostOptions {
    ServiceHostOptions {
        share_clipboard_to_viewer: false,
        auto_create_vdd_on_headless: false,
        allow_remote_vdd_control: false,
        cleanup_temp_vdd_on_disconnect: false,
        allow_uac_control: false,
        allow_host_curtain: false,
        allow_hevc: false,
        auto_lock_on_disconnect: false,
        host_disarm_at_unix: None,
        allow_ghost_pointer: true,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum PreLoginOrigin {
    Admin,
    Console([u8; 32]),
}

impl std::fmt::Debug for PreLoginOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Admin => f.write_str("Admin"),
            Self::Console(_) => f.write_str("Console([REDACTED])"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub pre_login_access_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pre_login_origin: Option<PreLoginOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pre_login_prev_uac: Option<bool>,
    #[serde(default = "default_host_options")]
    pub options: ServiceHostOptions,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            pre_login_access_enabled: false,
            pre_login_origin: None,
            pre_login_prev_uac: None,
            options: default_host_options(),
        }
    }
}

/// `stored` is the choice in the settings. It counts while the registry has none, because an
/// old uninstaller deleted that one. A read that failed says nothing, so it gives no access.
fn resolve_uac_policy(reg_value: Result<Option<u32>, ()>, stored: bool) -> bool {
    match reg_value {
        Ok(Some(value)) => value == 1,
        Ok(None) => stored,
        Err(()) => false,
    }
}

// A value of another type is there, and it does not say "on".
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
    } else if status == ERROR_UNSUPPORTED_TYPE {
        Ok(Some(0))
    } else if status.is_err() || bytes != size_of::<u32>() as u32 {
        Err(())
    } else {
        Ok(Some(value))
    }
}

fn uac_control_value() -> Result<Option<u32>, ()> {
    #[cfg(test)]
    if let Some(value) = simulated::uac_control() {
        return value;
    }
    read_policy_dword(INSTALL_STATE_SUBKEY, ALLOW_UAC_VALUE)
}

/// For whoever does not know the settings. Everybody else needs `uac_control_in_force`.
pub fn check_uac_control_policy() -> bool {
    uac_control_in_force(false)
}

/// `stored` is the choice in the settings.
pub(crate) fn uac_control_in_force(stored: bool) -> bool {
    resolve_uac_policy(uac_control_value(), stored)
}

/// Whether the choice was never made, or was deleted. An error means that nobody knows.
pub(crate) fn uac_control_is_missing() -> Result<bool, ()> {
    uac_control_value().map(|value| value.is_none())
}

pub fn set_uac_control_policy(enabled: bool) -> Result<(), ServiceError> {
    #[cfg(test)]
    if simulated::uac_control().is_some() {
        return simulated::set_uac_control(enabled);
    }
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
        let write = crate::caller::still_asked().and_then(|()| {
            RegSetValueExW(key, ALLOW_UAC_VALUE, 0, REG_DWORD, Some(&data)).ok()?;
            Ok(())
        });
        let _ = RegCloseKey(key);
        write?;
    }
    crate::caller::begun();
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

struct DiagBurst {
    started: Instant,
    // Only suppressed occurrences. The first one is already on disk.
    pending: DiagEntry,
}

fn diag_label(value: &str) -> Option<String> {
    (1..=32).contains(&value.len()).then_some(())?;
    value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        .then(|| value.to_ascii_lowercase())
}

fn parse_diag(line: &str) -> Option<DiagEntry> {
    let mut entry = DiagEntry {
        count: 1,
        ..Default::default()
    };
    for token in line.split_ascii_whitespace() {
        let Some((key, value)) = token.split_once('=') else {
            continue;
        };
        match key {
            "ts" => entry.ts_unix = value.parse().ok()?,
            "source" => entry.source = diag_label(value)?,
            "stage" => entry.stage = diag_label(value)?,
            "win32" => entry.win32 = Some(value.parse().ok()?),
            "count" => entry.count = value.parse::<u32>().ok()?.max(1),
            _ => {}
        }
    }
    if entry.source.is_empty() || entry.stage.is_empty() {
        return None;
    }
    entry.raw_code = match entry.win32 {
        Some(code) => format!("{}:{code}", entry.stage),
        None => entry.stage.clone(),
    };
    Some(entry)
}

fn same_diag(a: &DiagEntry, b: &DiagEntry) -> bool {
    a.source == b.source && a.stage == b.stage && a.win32 == b.win32
}

fn diag_line(entry: &DiagEntry, source: &str, stage: &str) -> String {
    let mut text = format!("ts={} source={source} stage={stage}", entry.ts_unix);
    if let Some(win32) = entry.win32 {
        text.push_str(&format!(" win32={win32}"));
    }
    text.push_str(&format!(" count={}\n", entry.count));
    text
}

fn drain_diag(bursts: &mut Vec<DiagBurst>, now: Option<Instant>) -> Vec<String> {
    let mut lines = Vec::new();
    bursts.retain(|burst| {
        if now.is_some_and(|t| t.saturating_duration_since(burst.started) < DIAG_WINDOW) {
            return true;
        }
        let p = &burst.pending;
        if p.count != 0 {
            lines.push(diag_line(p, &p.source, &p.stage));
        }
        false
    });
    lines
}

// No filesystem calls, known-folder lookups or log file locks on a repeat.
// A fixed window also bounds disk writes if all 64 keys are being flooded.
fn record_diag(bursts: &mut Vec<DiagBurst>, line: &str, now: Instant) -> Vec<String> {
    if line.len() > 2048 || !line.ends_with('\n') || line[..line.len() - 1].contains(['\r', '\n']) {
        return Vec::new();
    }
    let Some(mut entry) = parse_diag(line) else {
        return Vec::new();
    };
    if let Some(burst) = bursts.iter_mut().find(|b| same_diag(&b.pending, &entry)) {
        let p = &mut burst.pending;
        p.ts_unix = entry.ts_unix;
        p.count = p.count.saturating_add(1);
        if now.saturating_duration_since(burst.started) < DIAG_WINDOW {
            return Vec::new();
        }
        // Fold the boundary occurrence into one line, then start a fresh window.
        let summary = diag_line(p, &p.source, &p.stage);
        p.count = 0;
        burst.started = now;
        let mut ready = drain_diag(bursts, Some(now));
        ready.push(summary);
        return ready;
    }
    let mut ready = drain_diag(bursts, Some(now));
    if bursts.len() < MAX_DIAG_KEYS {
        entry.count = 0;
        bursts.push(DiagBurst {
            started: now,
            pending: entry,
        });
        ready.push(line.to_owned());
    }
    ready
}

// Both flush and snapshot take the memory lock, then the file lock, and
// release the memory lock before I/O. A reader sees each count exactly once.
fn commit_diag_batch(
    bursts: &Mutex<Vec<DiagBurst>>,
    event: Option<(&str, Instant)>,
    write: impl FnOnce(Vec<String>),
) {
    let mut memory = bursts.lock().unwrap_or_else(|e| e.into_inner());
    let lines = match event {
        Some((line, now)) => record_diag(&mut memory, line, now),
        None => drain_diag(&mut memory, None),
    };
    if lines.is_empty() {
        return;
    }
    let _file = DIAG_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    drop(memory);
    write(lines);
}

fn write_diag_batch(lines: Vec<String>) {
    if let Ok(dir) = program_data_storage_dir() {
        for line in lines {
            let _ = append_diag_line_in(&dir, true, &line);
        }
    }
}

/// Append one strictly bounded, non-PII diagnostic line to `%ProgramData%\TailnetDesk\diag.log`.
/// Only writes when running as `SYSTEM` and the directory already exists with a trusted owner.
/// All I/O errors are ignored so diagnostics never disrupt service operations.
pub(crate) fn append_diag_line(line: &str) {
    if !super::is_running_as_system() {
        return;
    }
    commit_diag_batch(&DIAG_FLOOD, Some((line, Instant::now())), write_diag_batch);
}

/// Like `append_diag_line`, for the log that nothing reads or exports.
pub(crate) fn append_log_line(line: &str) {
    if let Ok(dir) = program_data_storage_dir() {
        let _ = append_line_in(&dir, SERVICE_LOG_FILE, true, line);
    }
}

/// The same for the app, which writes as its user into the folder of its own settings.
pub(crate) fn append_app_log_line(dir: &Path, line: &str) {
    let _ = append_line_in(dir, APP_LOG_FILE, false, line);
}

impl HostStore {
    /// Writes the repeats that were only counted so far. Call it before the process ends.
    pub fn flush_diag_log() {
        if super::is_running_as_system() {
            commit_diag_batch(&DIAG_FLOOD, None, write_diag_batch);
        }
    }

    pub fn read_diag_summary(&self) -> Result<DiagSummary, ServiceError> {
        if self.is_system_store() {
            read_diag_summary()
        } else {
            read_diag_summary_in(&self.dir, DIAG_READ_CAP, DIAG_DEFAULT_ENTRIES)
        }
    }
}

// Called with DIAG_LOG_LOCK held for the entire batch.
fn append_diag_line_in(
    dir: &Path,
    require_system_owner: bool,
    line: &str,
) -> Result<(), ServiceError> {
    append_line_in(dir, DIAG_LOG_FILE, require_system_owner, line)
}

fn append_line_in(
    dir: &Path,
    name: &str,
    require_system_owner: bool,
    line: &str,
) -> Result<(), ServiceError> {
    if line.is_empty() || line.len() > 2048 || !line.ends_with('\n') {
        return Err(ServiceError::Win32("invalid diag line".into()));
    }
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
    let path = dir.join(name);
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
    // The service and its worker write the same file. Closing it ends the lock.
    wait_for_lock(|| file.try_lock())?;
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

// A valid-looking ASCII word can still be an account name. Export only
// identifiers used by diagnostic producers, never the original input line.
fn export_diag(entry: &DiagEntry) -> String {
    let source = match entry.source.as_str() {
        s @ ("candidate" | "console" | "file_owner" | "files" | "observer" | "picker"
        | "picker_launch" | "worker" | "service") => s,
        _ => "unknown",
    };
    let stage = match entry.stage.as_str() {
        s @ ("active_user"
        | "admin_candidate"
        | "admin_group"
        | "admin_membership"
        | "console_changed"
        | "console_session"
        | "copy_for_membership"
        | "effective_admin"
        | "elevation"
        | "elevation_kind"
        | "environment"
        | "filtered"
        | "high_integrity"
        | "impersonate"
        | "inactive_session"
        | "integrity"
        | "launch_as_user"
        | "linked"
        | "linked_size"
        | "lower_integrity"
        | "medium_label"
        | "non_primary"
        | "not_interactive"
        | "observer_elevated"
        | "primary"
        | "privileged_ui"
        | "privileges"
        | "query_console"
        | "query_process"
        | "query_thread"
        | "restrict"
        | "session_changed"
        | "sid_encoding"
        | "thread_token"
        | "traverse"
        | "ui_access"
        | "unexpected_impersonation"
        | "unexpected_integrity"
        | "unexpected_privilege"
        | "unfiltered"
        | "unknown_elevation"
        | "user"
        | "user_or_access_changed"
        | "user_sid"
        | "wrong_session"
        | "open"
        | "read"
        | "write") => s,
        _ => "unknown",
    };
    diag_line(entry, source, stage)
}

fn summarize_diag(bytes_used: u64, mut entries: Vec<DiagEntry>, limit: usize) -> DiagSummary {
    // Flushed summaries can arrive out of order. Preserve reverse file order
    // for equal timestamps, and apply the entry limit only after sorting.
    entries.sort_by_key(|e| std::cmp::Reverse(e.ts_unix));
    let mut summary = DiagSummary {
        bytes_used,
        bytes_cap: MAX_DIAG_LOG_BYTES,
        ..Default::default()
    };
    for entry in entries {
        if let Some(previous) = summary.entries.iter_mut().find(|p| same_diag(p, &entry)) {
            previous.count = previous.count.saturating_add(entry.count);
        } else if summary.entries.len() < limit {
            summary.entries.push(entry);
        }
    }
    summary.export_text = summary.entries.iter().map(export_diag).collect();
    summary
}

// Called with DIAG_LOG_LOCK held. Do not call pin_dir, which can create the
// directory or update its DACL.
fn read_diag_tail(
    dir: &Path,
    max_read_bytes: usize,
) -> Result<(u64, Vec<DiagEntry>), ServiceError> {
    for component in dir.ancestors() {
        reject_reparse_point(component)?;
    }
    let dir_handle = match OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY.0 | FILE_READ_ATTRIBUTES.0)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(dir)
    {
        Ok(handle) => handle,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, Vec::new())),
        Err(e) => return Err(io_error(e)),
    };
    verify_handle(&dir_handle, true)?;
    let path = dir.join(DIAG_LOG_FILE);
    reject_reparse_point(&path)?;
    let mut file = match OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, Vec::new())),
        Err(e) => return Err(io_error(e)),
    };
    verify_handle_not_reparse(&file)?;
    wait_for_lock(|| file.try_lock_shared())?;
    let len = file.metadata().map_err(io_error)?.len();
    let size = len.min(max_read_bytes.min(DIAG_READ_CAP) as u64);
    let mut tail = Vec::with_capacity(size as usize);
    file.seek(SeekFrom::Start(len - size)).map_err(io_error)?;
    file.take(size).read_to_end(&mut tail).map_err(io_error)?;
    let mut lines = tail.split_inclusive(|b| *b == b'\n');
    if len > size && !tail.starts_with(b"ts=") {
        lines.next(); // Discard a partial oldest record without reading before the cap.
    }
    let newest = lines.rev().filter_map(|line| {
        if !line.ends_with(b"\n") || line.len() > 2048 {
            return None;
        }
        parse_diag(std::str::from_utf8(line).ok()?)
    });
    Ok((len, newest.collect()))
}

/// Read an existing tail only. A missing log is empty, even on a fresh system.
pub fn read_diag_summary_in(
    dir: &Path,
    max_read_bytes: usize,
    max_entries: usize,
) -> Result<DiagSummary, ServiceError> {
    let guard = DIAG_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (len, entries) = read_diag_tail(dir, max_read_bytes)?;
    drop(guard);
    Ok(summarize_diag(len, entries, max_entries))
}

pub fn read_diag_summary() -> Result<DiagSummary, ServiceError> {
    read_live_diag_summary(&program_data_storage_dir()?, &DIAG_FLOOD)
}

fn read_live_diag_summary(
    dir: &Path,
    bursts: &Mutex<Vec<DiagBurst>>,
) -> Result<DiagSummary, ServiceError> {
    // Include suppressed repeats without flushing them or opening a write handle.
    let memory = bursts.lock().unwrap_or_else(|e| e.into_inner());
    let mut pending: Vec<_> = memory
        .iter()
        .filter(|b| b.pending.count > 0)
        .map(|b| b.pending.clone())
        .collect();
    let file = DIAG_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    drop(memory);
    let (len, disk) = read_diag_tail(dir, DIAG_READ_CAP)?;
    drop(file);
    pending.extend(disk);
    Ok(summarize_diag(len, pending, DIAG_DEFAULT_ENTRIES))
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
    verify_handle(file, false).map(|_| ())
}

/// Return the file size from the same handle check; directory callers ignore it.
fn verify_handle(file: &File, directory: bool) -> Result<u64, ServiceError> {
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
    Ok((u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow))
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

/// Windows asks another process for the key. These errors are about that or about memory.
/// Damaged data never gives them, but a key that is gone does not differ from damage.
fn undecrypted(error: windows::core::Error) -> ServiceError {
    let passing = [
        ERROR_NOT_ENOUGH_MEMORY,
        ERROR_OUTOFMEMORY,
        ERROR_NO_SYSTEM_RESOURCES,
        // RPC_S_SERVER_UNAVAILABLE, RPC_S_SERVER_TOO_BUSY, RPC_S_OUT_OF_RESOURCES,
        // RPC_S_CALL_FAILED and RPC_S_CALL_FAILED_DNE.
        WIN32_ERROR(1722),
        WIN32_ERROR(1723),
        WIN32_ERROR(1721),
        WIN32_ERROR(1726),
        WIN32_ERROR(1727),
    ];
    if passing.iter().any(|e| e.to_hresult() == error.code()) {
        ServiceError::NotNow(format!("Windows cannot decrypt now: {error}"))
    } else {
        error.into()
    }
}

impl ServiceError {
    /// Such data must never be replaced as if it were damaged.
    pub fn is_not_now(&self) -> bool {
        matches!(self, Self::NotNow(_))
    }
}

fn dpapi_transform(input: &mut [u8], encrypt: bool) -> Result<Zeroizing<Vec<u8>>, ServiceError> {
    let blob = CRYPT_INTEGER_BLOB {
        cbData: input
            .len()
            .try_into()
            .map_err(|_| ServiceError::Win32("invalid DPAPI buffer length".into()))?,
        pbData: input.as_mut_ptr(),
    };
    #[cfg(test)]
    if !encrypt {
        if let Some(error) = refused::to_decrypt() {
            return Err(undecrypted(error));
        }
    }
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
            )
            .map_err(undecrypted)?;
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

/// A lock on a file that ends with this value. Closing the file alone also ends it, but
/// Windows does not say when: on a busy PC the next one could still find it locked.
struct FileLock(File);

impl FileLock {
    fn try_new(file: File) -> Option<Self> {
        file.try_lock().ok()?;
        Some(Self(file))
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Why a stored file could not be read or saved, for the app to show. The error of Windows
/// itself is only logged.
pub const STORED_FILE_IN_USE: &str = "a stored file is in use";

fn is_held(error: &std::io::Error) -> bool {
    [ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION]
        .iter()
        .any(|held| error.raw_os_error() == Some(held.0 as i32))
}

/// A file that another program holds and a missing right both make a rename fail with "Access
/// is denied". Only opening the old file tells them apart.
fn replace_error(error: windows::core::Error, path: &Path) -> ServiceError {
    let held = OpenOptions::new()
        .access_mode(DELETE.0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .is_err_and(|error| is_held(&error));
    if !held {
        return error.into();
    }
    tracing::warn!(%error, "a stored file is held by another program");
    ServiceError::Win32(STORED_FILE_IN_USE.into())
}

/// Whoever waits here can hold what others need to turn hosting off. So this ends, whatever
/// the process with the lock does.
fn wait_for_lock(try_lock: impl Fn() -> Result<(), TryLockError>) -> Result<(), ServiceError> {
    wait_for_lock_within(LOCK_WAIT, try_lock)
}

fn wait_for_lock_within(
    timeout: Duration,
    try_lock: impl Fn() -> Result<(), TryLockError>,
) -> Result<(), ServiceError> {
    let started = Instant::now();
    loop {
        match try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::Error(error)) => return Err(io_error(error)),
            Err(TryLockError::WouldBlock) if started.elapsed() < timeout => {
                std::thread::sleep(LOCK_RETRY);
            }
            Err(TryLockError::WouldBlock) => {
                return Err(ServiceError::NotNow(STORED_FILE_IN_USE.into()));
            }
        }
    }
}

/// For the files of the store and their locks. A file that has to exist and does not is no
/// matter of time.
fn io_error(error: std::io::Error) -> ServiceError {
    if is_held(&error) {
        tracing::warn!(%error, "a stored file is held by another program");
        ServiceError::NotNow(STORED_FILE_IN_USE.into())
    } else if error.kind() == std::io::ErrorKind::NotFound {
        ServiceError::Win32(error.to_string())
    } else {
        ServiceError::NotNow(error.to_string())
    }
}

/// Reads a setting again if that fails: a save or a virus scan can hold the file
/// for a moment.
pub(crate) fn retry_read<T>(
    mut read: impl FnMut() -> Result<T, ServiceError>,
) -> Result<T, ServiceError> {
    for _ in 1..READ_TRIES {
        if let Ok(value) = read() {
            return Ok(value);
        }
        #[cfg(test)]
        refused::report();
        std::thread::sleep(READ_RETRY);
    }
    let last = read();
    #[cfg(test)]
    if last.is_err() {
        refused::report();
    }
    last
}

/// Repeats a rename for up to 300 ms while Windows refuses it because another
/// process has the old file or the folder open. Every other error is final.
pub(crate) fn while_busy<T>(
    mut rename: impl FnMut() -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    for _ in 1..BUSY_TRIES {
        match rename() {
            // Windows reports it as either of these two errors.
            Err(e)
                if [ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION]
                    .iter()
                    .any(|busy| e.code() == busy.to_hresult()) =>
            {
                #[cfg(test)]
                refused::report();
                std::thread::sleep(BUSY_RETRY);
            }
            result => return result,
        }
    }
    rename()
}

/// Lets a test close its handle after a certain refusal, whatever the timing.
#[cfg(test)]
pub(crate) mod refused {
    use std::cell::RefCell;

    thread_local! {
        static NEXT: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    pub(crate) fn then(run: impl FnOnce() + 'static) {
        NEXT.set(Some(Box::new(run)));
    }

    /// Runs it at the refusal with this number, counted from 1.
    pub(crate) fn after(count: u32, run: impl FnOnce() + 'static) {
        if count <= 1 {
            then(run);
        } else {
            then(move || after(count - 1, run));
        }
    }

    thread_local! {
        static DECRYPT: std::cell::Cell<Option<(u32, u32, u32)>> = const { std::cell::Cell::new(None) };
    }

    /// Lets Windows fail with `code` that many times to decrypt something.
    pub(crate) fn decrypting(times: u32, code: u32) {
        decrypting_after(0, times, code);
    }

    /// The same, but the first `skip` times still succeed.
    pub(crate) fn decrypting_after(skip: u32, times: u32, code: u32) {
        DECRYPT.set(Some((skip, times, code)));
    }

    /// Lets everything succeed again. Returns whether something was refused since then.
    pub(crate) fn decrypting_again(times: u32) -> bool {
        DECRYPT
            .take()
            .is_none_or(|(skip, left, _)| skip == 0 && left < times)
    }

    thread_local! {
        static LOOK: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
    }

    /// Lets one look for the mark of an unfinished device reset fail, after `skip` that work.
    /// `None` stops that. Returns whether it was still to come.
    pub(crate) fn looking_after(skip: Option<u32>) -> bool {
        LOOK.replace(skip).is_some()
    }

    pub(super) fn to_look() -> bool {
        let left = LOOK.get();
        LOOK.set(left.and_then(|n| n.checked_sub(1)));
        left == Some(0)
    }

    pub(super) fn to_decrypt() -> Option<windows::core::Error> {
        let (skip, left, code) = DECRYPT.get()?;
        if skip > 0 {
            DECRYPT.set(Some((skip - 1, left, code)));
            return None;
        }
        DECRYPT.set((left > 1).then_some((0, left - 1, code)));
        Some(super::WIN32_ERROR(code).to_hresult().into())
    }

    pub(crate) fn is_waiting() -> bool {
        NEXT.with_borrow(Option::is_some)
    }

    pub(super) fn report() {
        if let Some(run) = NEXT.take() {
            run();
        }
    }
}

fn dispose(file: &File) -> windows::core::Result<()> {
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

fn replace(file: &File, path: &Path) -> windows::core::Result<()> {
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

/// Lets a unit test act as the service for several Windows accounts, while all
/// file I/O stays in the temporary user store.
#[cfg(test)]
pub(crate) mod simulated {
    use super::{ServiceError, SettingsScope};
    use std::cell::Cell;

    thread_local! {
        static CONSOLE: Cell<Option<Option<SettingsScope>>> = const { Cell::new(None) };
        static UAC_CONTROL: Cell<Option<Option<u32>>> = const { Cell::new(None) };
        static READ_ONLY: Cell<bool> = const { Cell::new(false) };
        static UNREADABLE: Cell<bool> = const { Cell::new(false) };
    }

    /// Stands in for the registry value of UAC control on this thread.
    pub(crate) struct UacControl;

    impl UacControl {
        pub(crate) fn start(value: Option<u32>) -> Self {
            UAC_CONTROL.set(Some(value));
            Self
        }

        pub(crate) fn value(&self) -> Option<u32> {
            UAC_CONTROL.get().flatten()
        }

        pub(crate) fn read_only(&self, on: bool) {
            READ_ONLY.set(on);
        }

        pub(crate) fn unreadable(&self, on: bool) {
            UNREADABLE.set(on);
        }
    }

    impl Drop for UacControl {
        fn drop(&mut self) {
            UAC_CONTROL.set(None);
            READ_ONLY.set(false);
            UNREADABLE.set(false);
        }
    }

    pub(super) fn uac_control() -> Option<Result<Option<u32>, ()>> {
        let value = UAC_CONTROL.get()?;
        Some(if UNREADABLE.get() { Err(()) } else { Ok(value) })
    }

    pub(super) fn set_uac_control(enabled: bool) -> Result<(), ServiceError> {
        if READ_ONLY.get() {
            return Err(ServiceError::Win32("read only".into()));
        }
        UAC_CONTROL.set(Some(Some(enabled.into())));
        Ok(())
    }

    pub(crate) struct Service(Option<Option<SettingsScope>>);

    impl Service {
        /// `active` is the account at the console, `None` at the sign-in screen.
        pub(crate) fn start(active: Option<SettingsScope>) -> Self {
            Self(CONSOLE.replace(Some(active)))
        }

        pub(crate) fn switch(&self, active: Option<SettingsScope>) {
            CONSOLE.set(Some(active));
        }
    }

    impl Drop for Service {
        fn drop(&mut self) {
            CONSOLE.set(self.0);
        }
    }

    pub(super) fn console() -> Option<Option<SettingsScope>> {
        CONSOLE.get()
    }
}

impl SettingsScope {
    pub(crate) fn console(sid: &str) -> Option<Self> {
        remember::console_hash(sid).map(Self::Console)
    }

    pub(crate) fn active_console() -> Option<Self> {
        #[cfg(test)]
        if let Some(active) = simulated::console() {
            return active;
        }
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

// Unlike legacy host settings, new records never accept plaintext or migrate it.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProtectedRecord<T> {
    purpose: String,
    value: T,
}

struct RecordLock {
    _lock: FileLock,
    _dir: Arc<File>,
}

// Only a verified, readable record can be known to be oversized. Recovery
// may replace corrupt data, never a file that could not be opened or read.
enum RecordBytes {
    Complete(Vec<u8>),
    Oversized,
}

impl RecordBytes {
    fn read(reader: impl Read, size: u64, limit: u64) -> Result<Self, ServiceError> {
        if size > limit {
            return Ok(Self::Oversized);
        }
        // The same file can grow after the handle check. Never parse a prefix.
        let mut buf = Vec::new();
        reader
            .take(limit.saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(io_error)?;
        if buf.len() as u64 > limit {
            Ok(Self::Oversized)
        } else {
            Ok(Self::Complete(buf))
        }
    }

    fn into_bytes(self) -> Result<Vec<u8>, ServiceError> {
        match self {
            Self::Complete(bytes) => Ok(bytes),
            Self::Oversized => Err(ServiceError::AccessDenied(
                "oversized storage record".into(),
            )),
        }
    }
}

#[derive(Clone, Debug)]
pub struct HostStore {
    dir: PathBuf,
    apply_system_dacl: bool,
    system_dir: Arc<std::sync::OnceLock<Arc<File>>>,
    device_list: Arc<Mutex<Option<remember::DeviceList>>>,
    /// A failed change could not put the remembered devices back.
    devices_lost: Arc<AtomicBool>,
    disconnected: Arc<Mutex<reconnect::RecentDisconnects>>,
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
            devices_lost: Arc::default(),
            disconnected: Arc::default(),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Only the service itself writes to the registry, and no test to that of this PC.
    pub(crate) fn writes_uac_policy(&self) -> bool {
        #[cfg(test)]
        if simulated::uac_control().is_some() {
            return self.is_system_store();
        }
        self.is_system_store() && crate::is_running_as_system()
    }

    pub(crate) fn is_system_store(&self) -> bool {
        #[cfg(test)]
        if simulated::console().is_some() {
            return true;
        }
        self.apply_system_dacl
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
        self.read_file_bounded(name, MAX_HOST_RECORD_BYTES)
    }

    fn read_file_bounded(&self, name: &str, limit: u64) -> Result<Option<Vec<u8>>, ServiceError> {
        self.read_record(name, limit)?
            .map(RecordBytes::into_bytes)
            .transpose()
    }

    fn read_record(&self, name: &str, limit: u64) -> Result<Option<RecordBytes>, ServiceError> {
        let _dir = self.pin_dir()?;
        let path = self.dir.join(name);
        reject_reparse_point(&path)?;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
        let file = match options.open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_error(e)),
        };
        let size = verify_handle(&file, false)?;
        if self.apply_system_dacl {
            verify_owner(&file)?;
        }
        RecordBytes::read(file, size, limit).map(Some)
    }

    // Lock a separate file: replacing the data file must not release the lock.
    // Keep both the directory and the lock path pinned until the commit finishes.
    fn lock_record(&self, lock_name: &str) -> Result<RecordLock, ServiceError> {
        self.lock_record_within(lock_name, LOCK_WAIT)
    }

    fn lock_record_within(
        &self,
        lock_name: &str,
        timeout: Duration,
    ) -> Result<RecordLock, ServiceError> {
        let dir = self.pin_dir()?;
        let path = self.dir.join(lock_name);
        reject_reparse_point(&path)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path)
            .map_err(io_error)?;
        verify_handle_not_reparse(&file)?;
        if self.apply_system_dacl {
            verify_owner(&file)?;
        }
        wait_for_lock_within(timeout, || file.try_lock())?;
        Ok(RecordLock {
            _lock: FileLock(file),
            _dir: dir,
        })
    }

    fn load_protected<T: serde::de::DeserializeOwned + Default>(
        &self,
        name: &str,
        max_bytes: usize,
    ) -> Result<T, ServiceError> {
        let Some(mut cipher) = self.read_file_bounded(name, max_bytes as u64)? else {
            return Ok(T::default());
        };
        let invalid = || ServiceError::AccessDenied("invalid protected record".into());
        let plain =
            dpapi_unprotect(&mut cipher).map_err(
                |err| {
                    if err.is_not_now() {
                        err
                    } else {
                        invalid()
                    }
                },
            )?;
        let record: ProtectedRecord<T> = serde_json::from_slice(&plain).map_err(|_| invalid())?;
        if record.purpose != name {
            return Err(invalid());
        }
        Ok(record.value)
    }

    fn save_protected<T: Serialize>(
        &self,
        name: &str,
        value: &T,
        max_bytes: usize,
    ) -> Result<(), ServiceError> {
        let mut plain = Zeroizing::new(Vec::with_capacity(max_bytes));
        serde_json::to_writer(
            &mut *plain,
            &ProtectedRecord {
                purpose: name.to_owned(),
                value,
            },
        )
        .map_err(|_| ServiceError::Win32("record serialization failed".into()))?;
        let cipher = dpapi_protect(&mut plain)?;
        if cipher.len() > max_bytes {
            return Err(ServiceError::AccessDenied(
                "oversized protected record".into(),
            ));
        }
        self.write_atomic(name, &cipher)
    }

    fn write_atomic(&self, name: &str, bytes: &[u8]) -> Result<(), ServiceError> {
        #[cfg(test)]
        assert!(
            SAVED_FILES.contains(&name) || name == "another.bin",
            "{name}"
        );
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
            // The disk can have been slow up to here.
            let ready = || reject_reparse_point(&path).and_then(|()| crate::caller::still_asked());
            while_busy(|| match ready() {
                Ok(()) => replace(&file, &path).map(Ok),
                Err(e) => Ok(Err(e)),
            })
            .map_err(|error| replace_error(error, &path))??;
            crate::caller::begun();
            Ok(())
        })();
        if result.is_err() {
            // What stays is removed at the next start.
            if let Err(err) = while_busy(|| dispose(&file)) {
                tracing::warn!(%err, "a settings file that was not used could not be removed");
            }
        }
        result
    }

    /// Removes what is left of a save that was cut off. A file that is still being written
    /// cannot be opened, so it stays.
    fn remove_left_files(&self) {
        let Ok(files) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for name in files.flatten().map(|file| file.file_name()) {
            let Some(name) = name.to_str() else {
                continue;
            };
            let left = name
                .strip_suffix(".tmp")
                .and_then(|name| name.rsplit_once('.'))
                .is_some_and(|(name, id)| {
                    SAVED_FILES.contains(&name)
                        && id.len() == 32
                        && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                });
            if left {
                if let Err(err) = self.remove_verified(name) {
                    tracing::warn!(%err, "the rest of an earlier save could not be removed");
                }
            }
        }
    }

    fn remove_verified(&self, name: &str) -> Result<(), ServiceError> {
        let _dir = self.pin_dir()?;
        if let Some(file) = self.open_to_move(name)? {
            crate::caller::still_asked()?;
            dispose(&file)?;
            crate::caller::begun();
        }
        Ok(())
    }

    /// Renames a record, replacing `to`. A missing record is not an error.
    fn rename_verified(&self, name: &str, to: &str) -> Result<(), ServiceError> {
        let _dir = self.pin_dir()?;
        let to = self.dir.join(to);
        reject_reparse_point(&to)?;
        if let Some(file) = self.open_to_move(name)? {
            crate::caller::still_asked()?;
            replace(&file, &to)?;
            crate::caller::begun();
        }
        Ok(())
    }

    // The caller keeps the directory pinned.
    fn open_to_move(&self, name: &str) -> Result<Option<File>, ServiceError> {
        let path = self.dir.join(name);
        reject_reparse_point(&path)?;
        let file = match OpenOptions::new()
            .access_mode(DELETE.0 | READ_CONTROL.0 | FILE_READ_ATTRIBUTES.0)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_error(e)),
        };
        verify_handle_not_reparse(&file)?;
        if self.apply_system_dacl {
            verify_owner(&file)?;
        }
        Ok(Some(file))
    }

    pub(crate) fn write_scope(&self) -> Result<SettingsScope, ServiceError> {
        if !self.is_system_store() {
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
        if self.is_system_store() {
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
        self.decode_settings(name, self.read_file(name)?, unbound)
    }

    fn decode_settings<T: serde::de::DeserializeOwned + Serialize>(
        &self,
        name: &str,
        bytes: Option<Vec<u8>>,
        unbound: impl FnOnce(&T),
    ) -> Result<Option<(SettingsScope, T)>, ServiceError> {
        let Some(bytes) = bytes else {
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
            SettingsScope::LocalUser => !self.is_system_store(),
            SettingsScope::Admin | SettingsScope::Console(_) => self.is_system_store(),
            SettingsScope::Unbound => false,
        };
        if !valid && matches!(scope, SettingsScope::Unbound | SettingsScope::LocalUser) {
            unbound(&value);
        }
        Ok(valid.then_some((scope, value)))
    }

    // Inspect legacy state once during startup. An upgrade notice never
    // supplies the configuration or credential used for authentication.
    // No configuration means that it could not be read, not that there is none.
    pub(crate) fn startup_config(
        &self,
    ) -> (Option<HostConfig>, tailnet_desk_protocol::HostRecovery) {
        self.remove_left_files();
        let mut recovery = tailnet_desk_protocol::HostRecovery::default();
        let config = retry_read(|| self.try_startup_config(&mut recovery)).ok();
        let _ =
            self.load_settings_with_notice(PIN_FILE, |_: &PinCredential| recovery.reset_pin = true);
        (config, recovery)
    }

    pub(crate) fn try_startup_config(
        &self,
        recovery: &mut tailnet_desk_protocol::HostRecovery,
    ) -> Result<HostConfig, ServiceError> {
        let mut config = self
            .load_settings_with_notice(CONFIG_FILE, |cfg: &HostConfig| {
                recovery.enable_host = cfg.enabled
            })?
            .map(|(_, cfg)| cfg)
            .unwrap_or_default();
        // Hosting was being turned off when this reset was left behind.
        if self.device_reset_pending()? {
            config.enabled = false;
        }
        Ok(config)
    }

    pub fn load_config(&self) -> Result<HostConfig, ServiceError> {
        // Session zero must keep supervising an enabled host across logins.
        // The interactive worker checks its scope before serving any desktop.
        Ok(self
            .scoped_config()?
            .map(|(_, cfg)| cfg)
            .unwrap_or_default())
    }

    /// Why the settings could not be read just now.
    pub(crate) fn config_unread(&self) -> ServiceError {
        let held = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(self.dir.join(CONFIG_FILE))
            .is_err_and(|error| is_held(&error));
        let reason = if held {
            STORED_FILE_IN_USE
        } else {
            "failed to read host configuration"
        };
        ServiceError::NotNow(reason.into())
    }

    pub(crate) fn scoped_config(
        &self,
    ) -> Result<Option<(SettingsScope, HostConfig)>, ServiceError> {
        self.load_settings(CONFIG_FILE)
    }

    /// Settings that are nobody's never turn hosting on, but a start offers that again while
    /// they say "on". They stay nobody's.
    pub(crate) fn turn_off_unowned(&self) -> Result<(), ServiceError> {
        let mut on = None;
        self.load_settings_with_notice(CONFIG_FILE, |cfg: &HostConfig| {
            on = cfg.enabled.then(|| cfg.clone());
        })?;
        let Some(mut cfg) = on else { return Ok(()) };
        cfg.enabled = false;
        self.save_config_in_scope(SettingsScope::Unbound, &cfg)
    }

    pub fn save_config(&self, config: &HostConfig) -> Result<(), ServiceError> {
        self.save_settings(CONFIG_FILE, config, self.write_scope()?)
    }

    pub(crate) fn save_config_in_scope(
        &self,
        scope: SettingsScope,
        config: &HostConfig,
    ) -> Result<(), ServiceError> {
        self.save_settings(CONFIG_FILE, config, scope)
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

    /// Like `scoped_pin`. After an error `was_read` tells a damaged PIN from one that could
    /// not be read or decrypted at that time. Only the same attempt can: the file may be free
    /// a moment later.
    pub(crate) fn read_pin(
        &self,
        was_read: &mut bool,
    ) -> Result<Option<(SettingsScope, PinCredential)>, ServiceError> {
        *was_read = false;
        let pin = self
            .read_record(PIN_FILE, MAX_HOST_RECORD_BYTES)?
            .map(RecordBytes::into_bytes)
            .transpose()
            .and_then(|bytes| self.decode_settings(PIN_FILE, bytes, |_| {}));
        *was_read = !pin.as_ref().is_err_and(ServiceError::is_not_now);
        pin
    }

    pub fn has_pin(&self) -> bool {
        self.load_pin().ok().flatten().is_some()
    }

    /// Distinguishes missing PIN (`Ok(false)`) from unreadable/corrupted store (`Err`).
    pub fn has_pin_checked(&self) -> Result<bool, ServiceError> {
        Ok(self.load_pin()?.is_some())
    }

    /// Verifies a raw PIN against the active-scope credential without conflating
    /// storage errors with wrong credentials.
    pub fn verify_pin_for_settings(&self, raw_pin: &str) -> Result<bool, ServiceError> {
        Ok(self.load_pin()?.is_some_and(|cred| cred.verify(raw_pin)))
    }

    pub fn save_pin(&self, credential: &PinCredential) -> Result<(), ServiceError> {
        self.save_settings(PIN_FILE, credential, self.write_scope()?)
    }

    pub(crate) fn save_pin_in_scope(
        &self,
        scope: SettingsScope,
        credential: &PinCredential,
    ) -> Result<(), ServiceError> {
        self.save_settings(PIN_FILE, credential, scope)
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
        // The service and its worker can both get here right after the installation.
        let _lock = self.lock_record("host-identity.lock")?;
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
    fn oversized_storage_records_are_rejected_before_reading_or_after_growth() {
        let limit = MAX_HOST_RECORD_BYTES;
        // Model a multi-terabyte record without reserving disk space.
        let mut stream = std::io::Cursor::new(b"{}");
        assert!(matches!(
            RecordBytes::read(&mut stream, 1_u64 << 42, limit).unwrap(),
            RecordBytes::Oversized
        ));
        assert_eq!(stream.position(), 0);

        let mut growing = std::io::Cursor::new(vec![b' '; limit as usize + 8]);
        assert!(matches!(
            RecordBytes::read(&mut growing, limit, limit).unwrap(),
            RecordBytes::Oversized
        ));
        assert_eq!(growing.position(), limit + 1);
    }

    #[test]
    fn oversized_host_settings_never_migrate_or_replace_the_original() {
        let (dir, store) = temp_store("oversized");
        store.ensure_dir().unwrap();
        let path = dir.join(CONFIG_FILE);
        let mut config = br#"{"enabled":true}"#.to_vec();
        config.resize(MAX_HOST_RECORD_BYTES as usize + 1, b' ');
        fs::write(&path, &config).unwrap();
        assert!(store.load_config().is_err());
        assert_eq!(fs::read(&path).unwrap(), config);
        config.pop();
        fs::write(&path, &config).unwrap();
        assert!(store.load_config().unwrap().enabled);

        let pin = dir.join(PIN_FILE);
        let mut data = serde_json::to_vec(&PinCredential::from_pin("849271").unwrap()).unwrap();
        data.resize(MAX_HOST_RECORD_BYTES as usize + 1, b' ');
        fs::write(&pin, &data).unwrap();
        let mut was_read = false;
        assert!(store.read_pin(&mut was_read).is_err() && was_read);
        assert!(!store.has_pin());
        let held = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&pin)
            .unwrap();
        assert!(store.read_pin(&mut was_read).is_err() && !was_read);
        drop(held);
        assert_eq!(fs::read(&pin).unwrap(), data);

        let key = dir.join(HOST_KEY_FILE);
        let mut plain = serde_json::to_vec(&(vec![1_u8; 40_000], vec![2_u8; 32])).unwrap();
        let cipher = dpapi_protect(&mut plain).unwrap();
        assert!(cipher.len() as u64 > MAX_HOST_RECORD_BYTES);
        fs::write(&key, &cipher).unwrap();
        assert!(store
            .load_or_create_identity("office", Ipv4Addr::new(100, 64, 1, 10))
            .is_err());
        assert_eq!(fs::read(&key).unwrap(), cipher);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_stored_file_that_is_busy_is_told_from_a_damaged_one() {
        type Read = fn(&HostStore) -> Result<(), ServiceError>;
        let files: [(&str, Read); 9] = [
            (CONFIG_FILE, |s| s.load_config().map(drop)),
            (PIN_FILE, |s| s.has_pin_checked().map(drop)),
            (totp_otc::FILE, |s| s.totp_status().map(drop)),
            ("totp-otc.lock", |s| s.totp_status().map(drop)),
            (remember::FILE, |s| s.device_access(1).map(drop)),
            ("remembered-host.lock", |s| {
                s.invalidate_device_grants().map(drop)
            }),
            (security_log::FILE, |s| s.read_security_log(1).map(drop)),
            (peer_policy::FILE, |s| s.default_inbound_policy().map(drop)),
            ("peer-policy.lock", |s| {
                s.set_default_inbound_policy(tailnet_desk_protocol::DefaultInboundPolicy::AllowAll)
            }),
        ];
        for (name, read) in files {
            let (dir, store) = temp_store("busy");
            read(&store).unwrap();
            let lock = name.ends_with(".lock");
            if !lock {
                std::fs::write(dir.join(name), b"damaged").unwrap();
                let damaged = read(&store).unwrap_err();
                assert!(!damaged.is_not_now(), "{name}: {damaged}");
            }
            let held = OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(dir.join(name))
                .unwrap();
            let busy = read(&store).unwrap_err();
            assert!(busy.is_not_now(), "{name}: {busy}");
            drop(held);
            assert_eq!(read(&store).is_ok(), lock, "{name}");
            std::fs::remove_dir_all(dir).unwrap();
        }
        assert!(!io_error(std::io::ErrorKind::NotFound.into()).is_not_now());
    }

    #[test]
    fn the_start_removes_what_is_left_of_a_save_but_nothing_else() {
        let dir = std::env::temp_dir().join(format!("tnd-left-{:016x}", rand::random::<u64>()));
        let store = HostStore::for_dir(dir.clone(), false);
        store.save_config(&HostConfig::default()).unwrap();
        let file = |name: &str, id: &str| dir.join(format!("{name}.{id}.tmp"));
        let (left, written) = ("0123456789abcdef".repeat(2), "f".repeat(32));
        let others = [
            dir.join("notes.tmp"),
            file(CONFIG_FILE, &left[1..]),
            file(CONFIG_FILE, &format!("{left}0")),
            file(CONFIG_FILE, &"x".repeat(32)),
            file(CONFIG_FILE, &"ABCDEF0123456789".repeat(2)),
            file("notes", &left),
        ];
        for path in &others {
            fs::write(path, b"cut off").unwrap();
        }
        for name in SAVED_FILES {
            fs::write(file(name, &left), b"cut off").unwrap();
        }
        // Another process is just saving.
        let busy = OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(file(PIN_FILE, &written))
            .unwrap();
        assert!(store.startup_config().0.is_some());
        for name in SAVED_FILES {
            assert!(!file(name, &left).exists(), "{name}");
        }
        assert!(others.iter().all(|path| path.exists()));
        assert!(file(PIN_FILE, &written).exists());
        assert!(dir.join(CONFIG_FILE).exists());
        drop(busy);
        store.startup_config();
        assert!(!file(PIN_FILE, &written).exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn uac_policy_defaults_enabled_when_missing_and_honors_explicit_dword() {
        for stored in [false, true] {
            assert_eq!(resolve_uac_policy(Ok(None), stored), stored);
            assert!(resolve_uac_policy(Ok(Some(1)), stored));
            assert!(!resolve_uac_policy(Ok(Some(0)), stored));
            assert!(!resolve_uac_policy(Ok(Some(2)), stored));
            assert!(!resolve_uac_policy(Ok(Some(u32::MAX)), stored));
            assert!(!resolve_uac_policy(Err(()), stored));
        }
        // Text instead of a number, as every Windows has it.
        let windows = w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
        assert_eq!(read_policy_dword(windows, w!("ProductName")), Ok(Some(0)));
        assert_eq!(read_policy_dword(windows, w!("TailnetDesk")), Ok(None));
    }

    #[test]
    fn two_processes_that_create_the_identity_end_up_with_the_same_one() {
        let ip = Ipv4Addr::new(100, 64, 0, 9);
        let (dir, store) = temp_store("identity-race");
        let (other_dir, other) = temp_store("identity-first");
        let first = other.load_or_create_identity("first", ip).unwrap();
        let lock = store.lock_record("host-identity.lock").unwrap();
        let second = std::thread::spawn({
            let store = HostStore::for_dir(dir.clone(), false);
            move || store.load_or_create_identity("second", ip).unwrap()
        });
        // It has found no file by now. The first process is still at work.
        std::thread::sleep(std::time::Duration::from_millis(300));
        fs::copy(other_dir.join(HOST_KEY_FILE), dir.join(HOST_KEY_FILE)).unwrap();
        drop(lock);
        let second = second.join().unwrap();
        assert_eq!(second.fingerprint_sha256, first.fingerprint_sha256);
        assert_eq!(
            store.load_fingerprint(),
            Some(first.fingerprint_sha256.clone())
        );
        for dir in [dir, other_dir] {
            let _ = fs::remove_dir_all(dir);
        }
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
        assert!(!default_cfg.options.share_clipboard_to_viewer);
        assert!(!default_cfg.options.auto_create_vdd_on_headless);
        assert!(!default_cfg.options.allow_remote_vdd_control);
        assert!(!default_cfg.options.cleanup_temp_vdd_on_disconnect);
        assert!(!default_cfg.options.allow_uac_control);
        assert!(!default_cfg.options.allow_host_curtain);
        assert!(!default_cfg.options.allow_hevc);
        assert!(!default_cfg.options.auto_lock_on_disconnect);
        assert_eq!(default_cfg.options.host_disarm_at_unix, None);
        assert!(default_cfg.options.allow_ghost_pointer);

        let updated = HostConfig {
            enabled: true,
            pre_login_access_enabled: false,
            pre_login_origin: None,
            pre_login_prev_uac: None,
            options: ServiceHostOptions {
                share_clipboard_to_viewer: true,
                auto_create_vdd_on_headless: true,
                allow_remote_vdd_control: true,
                cleanup_temp_vdd_on_disconnect: true,
                allow_uac_control: true,
                allow_host_curtain: true,
                allow_hevc: true,
                auto_lock_on_disconnect: true,
                host_disarm_at_unix: Some(1_800_000_000),
                allow_ghost_pointer: false,
            },
        };
        store.save_config(&updated).unwrap();
        assert_eq!(store.load_config().unwrap(), updated);

        // Legacy host_config.json without allowUacControl/allowHevc upgrades with UAC on and HEVC off.
        fs::write(
            dir.join(CONFIG_FILE),
            br#"{"enabled":true,"options":{"shareClipboardToViewer":true,"autoCreateVddOnHeadless":false,"allowRemoteVddControl":false,"cleanupTempVddOnDisconnect":false}}"#,
        )
        .unwrap();
        let upgraded = store.load_config().unwrap();
        assert!(upgraded.enabled);
        assert!(upgraded.options.allow_uac_control);
        assert!(!upgraded.options.allow_host_curtain);
        assert!(!upgraded.options.allow_hevc);
        assert!(!upgraded.options.auto_lock_on_disconnect);
        assert_eq!(upgraded.options.host_disarm_at_unix, None);
        assert!(upgraded.options.allow_ghost_pointer);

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
    fn uac_control_policy_defaults_off_and_preserves_explicit_opt_in() {
        // Fresh/unset registry defaults to OFF when settings are unknown or OFF,
        // while preserving explicit opt-in from stored config.
        let unset = simulated::UacControl::start(None);
        assert!(!check_uac_control_policy());
        assert!(!uac_control_in_force(false));
        assert!(uac_control_in_force(true));
        drop(unset);

        // Explicit HKLM AllowUacControl = 1 stays enabled.
        let enabled = simulated::UacControl::start(Some(1));
        assert!(check_uac_control_policy());
        assert!(uac_control_in_force(false));
        assert!(uac_control_in_force(true));
        drop(enabled);

        // Explicit HKLM AllowUacControl = 0 stays disabled.
        let disabled = simulated::UacControl::start(Some(0));
        assert!(!check_uac_control_policy());
        assert!(!uac_control_in_force(false));
        assert!(!uac_control_in_force(true));
        drop(disabled);

        // Unreadable registry fails closed.
        let unreadable = simulated::UacControl::start(None);
        unreadable.unreadable(true);
        assert!(!check_uac_control_policy());
        assert!(!uac_control_in_force(true));
        drop(unreadable);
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
            pre_login_access_enabled: false,
            pre_login_origin: None,
            pre_login_prev_uac: None,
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
    fn a_save_waits_for_a_brief_reader_but_not_forever() {
        let (dir, store) = temp_store("busy");
        store.save_config(&HostConfig::default()).unwrap();
        let hold = || {
            OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
                .open(dir.join(CONFIG_FILE))
                .unwrap()
        };
        let next = HostConfig {
            enabled: true,
            ..Default::default()
        };
        let reader = hold();
        refused::then(move || drop(reader));
        store.save_config(&next).unwrap();
        assert!(!refused::is_waiting());
        assert!(store.load_config().unwrap().enabled);

        let reader = hold();
        let failed = store.save_config(&HostConfig::default()).unwrap_err();
        assert_eq!(
            failed.to_string(),
            format!("win32 error: {STORED_FILE_IN_USE}")
        );
        drop(reader);
        // Windows gives the same error for a file that nobody holds.
        let denied = replace_error(ERROR_ACCESS_DENIED.into(), &dir.join(CONFIG_FILE));
        assert!(!denied.to_string().contains(STORED_FILE_IN_USE));
        assert!(store.load_config().unwrap().enabled);
        // A failed save leaves no temporary file behind.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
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
            assert!(read_diag_summary_in(&link, DIAG_READ_CAP, 20).is_err());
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
    fn diag_flood_ten_thousand_calls_do_one_write_until_flush() {
        let (dir, store) = temp_store("diag-flood");
        store.ensure_dir().unwrap();
        let start = Instant::now();
        let bursts = Mutex::new(Vec::new());
        let mut writes = 0;
        for i in 0..10_000 {
            let line = if i % 2 == 0 {
                "ts=10 source=Console stage=admin_membership win32=005 session=1\n"
            } else {
                "ts=11 session=2 source=console win32=5 stage=ADMIN_MEMBERSHIP\n"
            };
            commit_diag_batch(
                &bursts,
                Some((line, start + Duration::from_millis(i))),
                |batch| {
                    assert_eq!(batch.len(), 1);
                    append_diag_line_in(&dir, false, &batch[0]).unwrap();
                    writes += 1;
                },
            );
        }
        assert_eq!(writes, 1);
        assert_eq!(bursts.lock().unwrap_or_else(|e| e.into_inner()).len(), 1);
        let disk = store.read_diag_summary().unwrap();
        assert_eq!(disk.entries[0].count, 1);
        let live = read_live_diag_summary(&dir, &bursts).unwrap();
        assert_eq!(live.entries[0].count, 10_000);
        commit_diag_batch(&bursts, None, |lines| {
            assert_eq!(lines.len(), 1);
            assert!(lines[0].ends_with(" count=9999\n"));
            append_diag_line_in(&dir, false, &lines[0]).unwrap();
        });
        commit_diag_batch(&bursts, None, |_| panic!("double flush"));
        let summary = read_diag_summary_in(&dir, usize::MAX, 20).unwrap();
        assert_eq!(summary.entries, live.entries);
        assert_eq!(summary.entries[0].raw_code, "admin_membership:5");
        assert_eq!(summary.bytes_cap, MAX_DIAG_LOG_BYTES);
        assert_eq!(
            fs::read_to_string(dir.join(DIAG_LOG_FILE))
                .unwrap()
                .lines()
                .count(),
            2
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn diag_rollover_keeps_live_and_flushed_counts_consistent() {
        let (dir, store) = temp_store("diag-snapshot");
        store.ensure_dir().unwrap();
        let now = Instant::now();
        let bursts = Mutex::new(Vec::new());
        let line = "ts=1 source=console stage=admin_membership win32=5\n";
        commit_diag_batch(&bursts, Some((line, now)), |batch| {
            append_diag_line_in(&dir, false, &batch[0]).unwrap();
        });
        commit_diag_batch(&bursts, Some((line, now)), |_| panic!("unexpected write"));
        std::thread::scope(|s| {
            let mut reader = None;
            commit_diag_batch(&bursts, Some((line, now + DIAG_WINDOW)), |batch| {
                // This callback holds the file lock. A repeat can still update
                // the in-memory count while the earlier batch is being written.
                assert!(bursts.try_lock().is_ok());
                commit_diag_batch(&bursts, Some((line, now + DIAG_WINDOW)), |_| {
                    panic!("repeat tried to write")
                });
                reader = Some(s.spawn(|| read_live_diag_summary(&dir, &bursts).unwrap()));
                append_diag_line_in(&dir, false, &batch[0]).unwrap();
            });
            let summary = reader.unwrap().join().unwrap();
            assert_eq!(summary.entries[0].count, 4);
        });
        assert_eq!(store.read_diag_summary().unwrap().entries[0].count, 3);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn diag_windows_have_a_hard_key_limit_and_flush_other_stale_counts() {
        let now = Instant::now();
        let mut bursts = Vec::new();
        let line = |i| format!("ts=1 stage=query_console source=observer win32={i}\n");
        for i in 0..MAX_DIAG_KEYS {
            assert_eq!(record_diag(&mut bursts, &line(i), now).len(), 1);
        }
        assert!(record_diag(&mut bursts, &line(70), now).is_empty());
        assert_eq!(bursts.len(), MAX_DIAG_KEYS);
        for i in [1, 2] {
            assert!(record_diag(&mut bursts, &line(i), now + Duration::from_secs(59)).is_empty());
        }
        let boundary = record_diag(&mut bursts, &line(2), now + DIAG_WINDOW);
        assert_eq!(boundary.len(), 2);
        assert!(boundary[0].ends_with("win32=1 count=1\n"));
        assert!(boundary[1].ends_with("win32=2 count=2\n"));
        assert_eq!(bursts.len(), 1);
        assert_eq!(
            record_diag(&mut bursts, &line(70), now + DIAG_WINDOW).len(),
            1
        );
        assert!(record_diag(&mut bursts, "source=test stage=test\nbad\n", now).is_empty());
    }

    #[test]
    fn diag_summary_is_tail_bounded_read_only_and_does_not_export_free_text() {
        let (dir, store) = temp_store("diag-summary");
        assert!(store.read_diag_summary().unwrap().entries.is_empty());
        assert!(!dir.exists());
        store.ensure_dir().unwrap();
        let path = dir.join(DIAG_LOG_FILE);
        assert_eq!(store.read_diag_summary().unwrap().bytes_used, 0);
        assert!(!path.exists());
        let mut log = String::from("ts=1 source=files stage=read win32=300\n");
        log.push_str(&"x".repeat(DIAG_READ_CAP));
        log.push_str("\nts=2 source=files stage=read win32=5 count=3\n");
        log.push_str(
            "ts=3 source=alice stage=bob path=C:\\Users\\alice ip=100.64.1.77 pin=654321\n",
        );
        log.push_str("ts=4 source=files stage=read win32=5 user=alice count=2\n");
        log.push_str("ts=5 source=100.64.1.77 stage=654321 win32=5\n");
        log.push_str("ts=6 source=files stage=C:\\Users\\alice win32=3\n");
        fs::write(&path, log.as_bytes()).unwrap();
        let summary = read_diag_summary_in(&dir, usize::MAX, 20).unwrap();
        assert_eq!(summary.bytes_used, log.len() as u64);
        assert_eq!(summary.entries.len(), 2);
        assert_eq!(summary.entries[0].ts_unix, 4);
        assert_eq!(summary.entries[0].count, 5);
        assert_eq!(summary.entries[1].win32, None);
        assert!(summary
            .export_text
            .contains("source=files stage=read win32=5 count=5"));
        for forbidden in [
            "alice",
            "bob",
            "100.64.1.77",
            "654321",
            "C:\\",
            "pin=",
            "win32=300",
        ] {
            assert!(!summary.export_text.contains(forbidden));
        }
        assert!(read_diag_summary_in(&dir, 1, 20)
            .unwrap()
            .entries
            .is_empty());
        assert!(read_diag_summary_in(&dir, DIAG_READ_CAP, 0)
            .unwrap()
            .entries
            .is_empty());
        assert_eq!(
            read_diag_summary_in(&dir, DIAG_READ_CAP, 1)
                .unwrap()
                .entries[0]
                .count,
            5
        );
        assert_eq!(fs::read_to_string(path).unwrap(), log);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn diag_summary_limits_entries_only_after_combining_in_memory_counts() {
        let (dir, store) = temp_store("diag-merge");
        store.ensure_dir().unwrap();
        // The oldest key was flushed last. Disk order must not override its timestamp.
        let log: String = (0..=20)
            .rev()
            .map(|n| format!("ts={n} source=files stage=open win32={n}\n"))
            .collect();
        fs::write(dir.join(DIAG_LOG_FILE), log).unwrap();
        let disk = store.read_diag_summary().unwrap();
        assert_eq!(disk.entries.len(), 20);
        assert_eq!(disk.entries[0].ts_unix, 20);
        assert_eq!(disk.entries[19].ts_unix, 1);
        let pending = parse_diag("ts=21 source=files stage=open win32=0").unwrap();
        let bursts = Mutex::new(vec![DiagBurst {
            started: Instant::now(),
            pending,
        }]);
        let live = read_live_diag_summary(&dir, &bursts).unwrap();
        assert_eq!(live.entries.len(), 20);
        assert_eq!(live.entries[0].win32, Some(0));
        assert_eq!(live.entries[0].count, 2);
        assert_eq!(live.entries[1].win32, Some(20));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_diag_log_that_stays_locked_is_waited_for_only_so_long() {
        let line = "ts=1 source=files stage=read win32=0\n";
        let (dir, store) = temp_store("diag-locked");
        store.ensure_dir().unwrap();
        append_diag_line_in(&dir, false, line).unwrap();
        let mut open = OpenOptions::new();
        let open = open.read(true).write(true);
        let held = open.open(dir.join(DIAG_LOG_FILE)).unwrap();
        held.lock().unwrap();
        let (done, answers) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            for write in [false, true] {
                let (done, dir) = (done.clone(), &dir);
                scope.spawn(move || {
                    let answer = if write {
                        append_diag_line_in(dir, false, line)
                    } else {
                        read_diag_tail(dir, DIAG_READ_CAP).map(drop)
                    };
                    let _ = done.send(answer.err());
                });
            }
            let answers = [(); 2].map(|()| answers.recv_timeout(Duration::from_secs(30)));
            // Nothing may wait any more before a failed check ends this test.
            held.unlock().unwrap();
            for answer in answers {
                assert!(answer.unwrap().unwrap().is_not_now());
            }
        });
        let (_, entries) = read_diag_tail(&dir, DIAG_READ_CAP).unwrap();
        assert_eq!(entries.len(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn two_processes_write_the_diag_log_one_after_the_other() {
        const LINES: usize = 150;
        let (dir, store) = temp_store("diag-shared");
        store.ensure_dir().unwrap();
        // The lock inside a process is not taken here, as between two processes.
        std::thread::scope(|scope| {
            for writer in 0..4 {
                let dir = &dir;
                scope.spawn(move || {
                    for i in 0..LINES {
                        let line = format!("ts={i} source=files stage=read win32={writer}\n");
                        append_diag_line_in(dir, false, &line).unwrap();
                        read_diag_tail(dir, DIAG_READ_CAP).unwrap();
                    }
                });
            }
        });
        let log = fs::read_to_string(dir.join(DIAG_LOG_FILE)).unwrap();
        assert_eq!(log.lines().filter_map(parse_diag).count(), 4 * LINES);
        fs::remove_dir_all(dir).unwrap();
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
        assert!(read_diag_summary_in(&dir, DIAG_READ_CAP, 20).is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"keep");

        let _ = fs::remove_dir_all(&dir);
    }
}
