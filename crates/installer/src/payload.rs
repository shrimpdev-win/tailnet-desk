use crate::{
    elevation,
    platform::{self, install_dir, TempDir},
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs,
    io::{self, Write},
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::ERROR_SUCCESS,
        System::{
            Registry::{
                RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ,
                KEY_WOW64_64KEY, REG_SZ, REG_VALUE_TYPE,
            },
            Threading::GetCurrentProcessId,
        },
    },
};

include!(concat!(env!("OUT_DIR"), "/payload.rs"));

static PAYLOAD: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/payload.bin"));

pub const THIRD_PARTY_LOCK: i32 = 40;
pub const OTHER_SESSION_LOCK: i32 = 41;
pub const SERVICE_STOP_TIMEOUT: i32 = 42;
pub const SERVICE_BACKUP_STATE: i32 = 43;
pub const GUI_HASH_MISMATCH: i32 = 44;
pub const ACCESS_OR_POLICY: i32 = 45;
pub const NEWER_INSTALLED: i32 = 46;
pub const MSI_INSTALLED: i32 = 1638;
pub const REBOOT: i32 = 3010;
pub const CANCELLED: i32 = 1223;

const WORKER: &str = "--elevated-install";
const OPT_IN: &str = "/TND_OPTIN=1";
const DESKTOP: &str = "/TND_DESKTOP=1";

const MAX_DIAG_BYTES: usize = 8 * 1024;
const MAX_DIAG_UTF16_BYTES: usize = (MAX_DIAG_BYTES + 1) * 2;
const MAX_DIAG_HOLDERS: usize = 4;
const MAX_DIAG_CHARS: usize = 220;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Missing,
    InvalidArgs,
    NotElevated,
    Extract,
    Integrity,
    Start,
    Wait,
}

impl Failure {
    pub const fn code(self) -> i32 {
        match self {
            Self::Missing => 1619,
            Self::InvalidArgs => 87,
            Self::NotElevated => 740,
            Self::Extract => 110,
            Self::Integrity => 23,
            Self::Start => 193,
            Self::Wait => 1603,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Progress {
    Installing,
    Service,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    pub opt_in: bool,
    pub desktop_shortcut: bool,
}

impl Options {
    fn parse(args: &[OsString]) -> Result<Self, Failure> {
        let mut options = Self::default();
        for arg in args {
            match arg.to_str() {
                Some(OPT_IN) if !options.opt_in => options.opt_in = true,
                Some(DESKTOP) if !options.desktop_shortcut => options.desktop_shortcut = true,
                _ => return Err(Failure::InvalidArgs),
            }
        }
        Ok(options)
    }

    fn flags(self) -> impl Iterator<Item = &'static str> {
        [
            self.opt_in.then_some(OPT_IN),
            self.desktop_shortcut.then_some(DESKTOP),
        ]
        .into_iter()
        .flatten()
    }

    pub fn worker_args(self) -> String {
        std::iter::once(WORKER)
            .chain(self.flags())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

pub fn headless(args: &[OsString]) -> Option<Result<i32, Failure>> {
    if args.iter().any(|a| a == WORKER) {
        // An internal invocation never prompts again, even if started directly.
        if args[0] != WORKER {
            return Some(Err(Failure::InvalidArgs));
        }
        return Some(Options::parse(&args[1..]).and_then(|options| {
            if !platform::elevated().map_err(|_| Failure::Start)? {
                return Err(Failure::NotElevated);
            }
            run(options, |_| {})
        }));
    }
    let silent = |arg: &OsString| arg == "/S" || arg == "--silent";
    if !args.iter().any(silent) {
        return None;
    }
    let flags: Vec<_> = args.iter().filter(|a| !silent(a)).cloned().collect();
    Some(Options::parse(&flags).and_then(|options| install(options, |_| {})))
}

pub fn install(options: Options, progress: impl Fn(Progress)) -> Result<i32, Failure> {
    if !HAS_PAYLOAD {
        return Err(Failure::Missing);
    }
    if platform::elevated().map_err(|_| Failure::Start)? {
        return run(options, progress);
    }
    let service_path = service_binary_path();
    let previous = file_modified(service_path.as_deref());
    let Some(worker) = elevation::start(options)? else {
        return Ok(CANCELLED);
    };
    progress(Progress::Installing);
    wait(&worker, service_path.as_deref(), previous, progress)
}

fn service_binary_path() -> Option<PathBuf> {
    Some(install_dir()?.join(r"Service\tailnet-desk-svc.exe"))
}

fn file_modified(path: Option<&Path>) -> Option<SystemTime> {
    fs::metadata(path?).ok()?.modified().ok()
}

fn wait(
    process: &impl AsRawHandle,
    service_path: Option<&Path>,
    previous: Option<SystemTime>,
    progress: impl Fn(Progress),
) -> Result<i32, Failure> {
    let mut changed = false;
    loop {
        if let Some(code) = elevation::try_exit(process)? {
            return Ok(code);
        }
        if !changed && file_modified(service_path).is_some_and(|t| Some(t) != previous) {
            progress(Progress::Service);
            changed = true;
        }
    }
}

fn verify(mut input: impl io::Read, hash: &str) -> Result<(), Failure> {
    let mut sha = Sha256::new();
    io::copy(&mut input, &mut sha).map_err(|_| Failure::Extract)?;
    if format!("{:x}", sha.finalize()) != hash {
        return Err(Failure::Integrity);
    }
    Ok(())
}

fn payload_command(dir: &TempDir, runtime: &TempDir, options: Options) -> Command {
    let mut command = Command::new(dir.payload_path());
    command
        .current_dir(dir.path())
        .env("TEMP", runtime.path())
        .env("TMP", runtime.path())
        .arg("/S")
        // The file was verified above and stays locked. Its own check shows a window on a slow
        // PC, even with /S.
        .arg("/NCRC")
        .args(options.flags());
    command
}

fn run(options: Options, progress: impl Fn(Progress)) -> Result<i32, Failure> {
    if !HAS_PAYLOAD {
        return Err(Failure::Missing);
    }
    let mut dir = TempDir::staging().map_err(|_| Failure::Extract)?;
    {
        let mut file = dir.create_payload().map_err(|_| Failure::Extract)?;
        file.write_all(PAYLOAD)
            .and_then(|_| file.sync_all())
            .map_err(|_| Failure::Extract)?;
    }
    // Keep the verified file open without write/delete sharing across launch.
    let mut image = dir.lock_payload().map_err(|_| Failure::Integrity)?;
    verify(&mut image, PAYLOAD_SHA256)?;
    progress(Progress::Installing);
    let service_path = service_binary_path();
    let previous = file_modified(service_path.as_deref());
    let runtime = TempDir::runtime().map_err(|_| Failure::Extract)?;
    let mut command = payload_command(&dir, &runtime, options);
    // Check the full path after callbacks, immediately before CreateProcess.
    let launch_guard = dir.lock_payload().map_err(|_| Failure::Integrity)?;
    let child = command.spawn().map_err(|_| Failure::Start)?;
    drop(launch_guard);
    let result = wait(&child, service_path.as_deref(), previous, progress);
    drop(image);
    result
}

pub fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstallDiag {
    code: i32,
    written_unix: u64,
    #[serde(default)]
    holders: Vec<DiagHolder>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiagHolder {
    pid: u32,
    #[serde(default)]
    name: String,
    #[serde(default, rename = "sessionId")]
    session: Option<u32>,
}

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        // SAFETY: The guard exclusively owns a valid HKEY returned by RegOpenKeyExW.
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn read_reg_sz_value(root: HKEY, subkey: PCWSTR, value_name: PCWSTR) -> Option<String> {
    let mut key = HKEY::default();
    // SAFETY: subkey is NUL-terminated; key is closed by RegKeyGuard on all exit paths.
    let status = unsafe { RegOpenKeyExW(root, subkey, 0, KEY_READ | KEY_WOW64_64KEY, &mut key) };
    if status != ERROR_SUCCESS {
        return None;
    }
    let _guard = RegKeyGuard(key);

    let mut value_type = REG_VALUE_TYPE::default();
    let mut byte_len = 0u32;
    // SAFETY: Querying size and type only with None data buffer.
    let status = unsafe {
        RegQueryValueExW(
            key,
            value_name,
            None,
            Some(&mut value_type),
            None,
            Some(&mut byte_len),
        )
    };
    if status != ERROR_SUCCESS
        || value_type != REG_SZ
        || byte_len == 0
        || !byte_len.is_multiple_of(2)
        || (byte_len as usize) > MAX_DIAG_UTF16_BYTES
    {
        return None;
    }

    let mut words = vec![0u16; (byte_len as usize) / 2];
    let mut actual_len = byte_len;
    // SAFETY: words has length byte_len bytes and u16 alignment.
    let status = unsafe {
        RegQueryValueExW(
            key,
            value_name,
            None,
            Some(&mut value_type),
            Some(words.as_mut_ptr().cast()),
            Some(&mut actual_len),
        )
    };
    if status != ERROR_SUCCESS
        || value_type != REG_SZ
        || actual_len == 0
        || actual_len > byte_len
        || !actual_len.is_multiple_of(2)
    {
        return None;
    }
    words.truncate((actual_len as usize) / 2);
    while words.last() == Some(&0) {
        words.pop();
    }
    String::from_utf16(&words).ok()
}

#[link(name = "kernel32")]
extern "system" {
    fn ProcessIdToSessionId(dwprocessid: u32, psessionid: *mut u32) -> i32;
}

fn current_session_id() -> Option<u32> {
    let mut sid = 0u32;
    // SAFETY: Queries only the calling process ID into an initialized stack u32.
    let ok = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut sid) };
    (ok != 0).then_some(sid)
}

fn is_other_user_session(session: Option<u32>, current_session: Option<u32>) -> bool {
    let Some(sid) = session else {
        return false;
    };
    if sid == 0 || sid == u32::MAX {
        return false;
    }
    current_session != Some(sid)
}

fn sanitize_diag_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_space = true;
    for ch in raw.chars() {
        if ch.is_control()
            || matches!(
                ch,
                '\u{200B}'..='\u{200F}'
                    | '\u{2028}'..='\u{202F}'
                    | '\u{2060}'..='\u{206F}'
                    | '\u{FEFF}'
            )
        {
            continue;
        }
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(ch);
            last_space = false;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

fn truncate_chars(text: String, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text;
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn parse_and_format_diag_with_session(
    bytes: &[u8],
    expected_code: i32,
    attempt_started_unix: u64,
    current_session: Option<u32>,
) -> Option<String> {
    if bytes.len() > MAX_DIAG_BYTES {
        return None;
    }
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let diag: InstallDiag = serde_json::from_slice(body).ok()?;
    if diag.code != expected_code || diag.written_unix < attempt_started_unix {
        return None;
    }
    let mut holders = diag.holders;
    if expected_code == OTHER_SESSION_LOCK {
        holders.sort_by_key(|h| usize::from(!is_other_user_session(h.session, current_session)));
    }
    let mut seen = Vec::new();
    let mut items = Vec::new();
    let mut extra = 0usize;
    for holder in holders {
        let name = sanitize_diag_name(&holder.name);
        if name.is_empty() && holder.pid == 0 {
            continue;
        }
        let session = holder.session.filter(|&sid| sid != u32::MAX);
        let key = (holder.pid, name.clone(), session);
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        if items.len() < MAX_DIAG_HOLDERS {
            let entry = if expected_code == OTHER_SESSION_LOCK {
                match (name.is_empty(), session) {
                    (false, Some(sid)) => format!("{name} (PID {}, Session {sid})", holder.pid),
                    (false, None) => format!("{name} (PID {})", holder.pid),
                    (true, Some(sid)) => format!("PID {} (Session {sid})", holder.pid),
                    (true, None) => format!("PID {}", holder.pid),
                }
            } else if name.is_empty() {
                format!("PID {}", holder.pid)
            } else {
                format!("{name} (PID {})", holder.pid)
            };
            items.push(entry);
        } else {
            extra += 1;
        }
    }
    if items.is_empty() {
        return None;
    }
    let mut summary = items.join(", ");
    if extra > 0 {
        summary.push_str(&format!(" (+{extra})"));
    }
    Some(truncate_chars(summary, MAX_DIAG_CHARS))
}

fn parse_and_format_diag(
    bytes: &[u8],
    expected_code: i32,
    attempt_started_unix: u64,
) -> Option<String> {
    parse_and_format_diag_with_session(
        bytes,
        expected_code,
        attempt_started_unix,
        current_session_id(),
    )
}

pub fn read_install_diag(expected_code: i32, attempt_started_unix: u64) -> Option<String> {
    let json = read_reg_sz_value(
        HKEY_LOCAL_MACHINE,
        w!(r"SOFTWARE\TailnetDesk"),
        w!("LastInstallDiag"),
    )?;
    parse_and_format_diag(json.as_bytes(), expected_code, attempt_started_unix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_overrides_both_temp_variables_in_a_separate_directory() {
        let image = TempDir::webview().unwrap();
        let runtime = if platform::elevated().unwrap() {
            TempDir::runtime().unwrap()
        } else {
            assert!(TempDir::runtime().is_err());
            TempDir::webview().unwrap()
        };
        let path = runtime.path().to_owned();
        assert_ne!(image.path(), path);
        let cmd = payload_command(&image, &runtime, Options::default());
        // Without the second one, a slow PC shows a window during a silent installation.
        let args: Vec<_> = cmd.get_args().take(2).collect();
        assert_eq!(args, ["/S", "/NCRC"]);
        for key in ["TEMP", "TMP"] {
            assert!(cmd
                .get_envs()
                .any(|(k, v)| k == key && v == Some(path.as_os_str())));
        }
        fs::write(path.join("test.tmp"), b"test").unwrap();
        drop(runtime);
        assert!(!path.exists());
    }

    #[test]
    fn exact_bytes_and_embedded_digest() {
        let expected = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        verify(&b"abc"[..], expected).unwrap();
        assert_eq!(verify(&b"abd"[..], expected), Err(Failure::Integrity));
        assert_eq!(HAS_PAYLOAD, !PAYLOAD.is_empty());
        if HAS_PAYLOAD {
            verify(PAYLOAD, PAYLOAD_SHA256).unwrap();
        } else {
            assert_eq!(run(Options::default(), |_| panic!()), Err(Failure::Missing));
        }
    }

    #[test]
    fn worker_exit_codes_are_preserved() {
        const CODE: &str = "TND_TEST_WORKER_EXIT";
        if let Ok(code) = std::env::var(CODE) {
            std::process::exit(code.parse().unwrap());
        }
        for expected in [0, REBOOT, CANCELLED, 1603, 259] {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "payload::tests::worker_exit_codes_are_preserved"])
                .env(CODE, expected.to_string())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let forwarded = wait(&child, None, None, |_| {});
            assert_eq!(child.wait().unwrap().code(), Some(expected));
            assert_eq!(forwarded, Ok(expected));
        }
    }

    #[test]
    fn only_fixed_flags_cross_elevation_boundary() {
        for opt_in in [false, true] {
            for desktop_shortcut in [false, true] {
                let options = Options {
                    opt_in,
                    desktop_shortcut,
                };
                let line = options.worker_args();
                let args: Vec<_> = line.split(' ').map(OsString::from).collect();
                assert_eq!(args[0], WORKER);
                assert_eq!(Options::parse(&args[1..]), Ok(options));
                assert_eq!(line.contains(OPT_IN), opt_in);
                assert_eq!(line.contains(DESKTOP), desktop_shortcut);
            }
        }
        for bad in ["/S", "--silent", WORKER, "/D=C:\\other", "/TND_OPTIN=0", ""] {
            assert_eq!(
                headless(&[WORKER.into(), bad.into()]),
                Some(Err(Failure::InvalidArgs))
            );
        }
        assert_eq!(
            headless(&[WORKER.into(), OPT_IN.into(), OPT_IN.into()]),
            Some(Err(Failure::InvalidArgs))
        );
        assert_eq!(
            headless(&["/S".into(), WORKER.into()]),
            Some(Err(Failure::InvalidArgs))
        );
        assert_eq!(headless(&[]), None);
        if !platform::elevated().unwrap() {
            assert_eq!(headless(&[WORKER.into()]), Some(Err(Failure::NotElevated)));
        }
        if !HAS_PAYLOAD {
            for silent in ["/S", "--silent"] {
                assert_eq!(
                    headless(&[silent.into(), OPT_IN.into()]),
                    Some(Err(Failure::Missing))
                );
            }
        }
    }

    #[test]
    fn missing_failure_code_does_not_collide_with_nsis_abort() {
        assert_eq!(Failure::Missing.code(), 1619);
        assert_ne!(Failure::Missing.code(), 2);
        assert_eq!(THIRD_PARTY_LOCK, 40);
        assert_eq!(OTHER_SESSION_LOCK, 41);
        assert_eq!(SERVICE_STOP_TIMEOUT, 42);
        assert_eq!(SERVICE_BACKUP_STATE, 43);
        assert_eq!(GUI_HASH_MISMATCH, 44);
        assert_eq!(ACCESS_OR_POLICY, 45);
        assert_eq!(CANCELLED, 1223);
        assert_eq!(REBOOT, 3010);
    }

    #[test]
    fn parse_and_format_diag_validates_freshness_code_and_size() {
        const STARTED: u64 = 1_766_370_000;
        let fresh = br#"{
            "code": 40,
            "writtenUnix": 1766370000,
            "action": "prepare-install",
            "target": "C:\\Program Files\\TailnetDesk\\tailnet-desk.exe",
            "rebootReasons": 16,
            "holders": [
                { "pid": 1234, "name": "MsMpEng.exe", "sessionId": 0, "appType": "Critical" },
                { "pid": 5678, "name": "explorer.exe", "sessionId": 1, "appType": "Explorer" }
            ]
        }"#;
        assert_eq!(
            parse_and_format_diag(fresh, THIRD_PARTY_LOCK, STARTED).as_deref(),
            Some("MsMpEng.exe (PID 1234), explorer.exe (PID 5678)")
        );

        // Freshness check: older writtenUnix must be rejected.
        assert_eq!(
            parse_and_format_diag(fresh, THIRD_PARTY_LOCK, STARTED + 1),
            None
        );

        // Missing writtenUnix must be rejected.
        let missing_ts = br#"{"code":40,"holders":[{"pid":1,"name":"a.exe"}]}"#;
        assert_eq!(parse_and_format_diag(missing_ts, THIRD_PARTY_LOCK, 0), None);

        // Code mismatch must be rejected.
        assert_eq!(
            parse_and_format_diag(fresh, OTHER_SESSION_LOCK, STARTED),
            None
        );
        assert_eq!(parse_and_format_diag(fresh, REBOOT, STARTED), None);

        // Empty holders -> None.
        let empty = br#"{"code":44,"writtenUnix":1766370005,"holders":[]}"#;
        assert_eq!(
            parse_and_format_diag(empty, GUI_HASH_MISMATCH, STARTED),
            None
        );

        // Invalid JSON -> None.
        assert_eq!(
            parse_and_format_diag(b"{not valid json", THIRD_PARTY_LOCK, STARTED),
            None
        );

        // Oversized (> 8 KiB) -> None.
        let padding = "A".repeat(MAX_DIAG_BYTES);
        let huge = format!(
            r#"{{"code":40,"writtenUnix":1766370005,"holders":[{{"pid":1,"name":"{padding}"}}]}}"#
        );
        assert!(huge.len() > MAX_DIAG_BYTES);
        assert_eq!(
            parse_and_format_diag(huge.as_bytes(), THIRD_PARTY_LOCK, STARTED),
            None
        );
    }

    #[test]
    fn parse_and_format_diag_prioritizes_other_sessions_and_sanitizes() {
        const STARTED: u64 = 1_766_370_000;

        // Code 41 prioritizes other user sessions ahead of session 0, current session, and unknown.
        let multi_session = br#"{
            "code": 41,
            "writtenUnix": 1766370010,
            "holders": [
                { "pid": 100, "name": "MsMpEng.exe", "sessionId": 0 },
                { "pid": 200, "name": "cur1.exe", "sessionId": 1 },
                { "pid": 201, "name": "cur2.exe", "sessionId": 1 },
                { "pid": 202, "name": "cur3.exe", "sessionId": 1 },
                { "pid": 203, "name": "unknown.exe", "sessionId": 4294967295 },
                { "pid": 900, "name": "tailnet-desk.exe", "sessionId": 2 }
            ]
        }"#;
        let ordered =
            parse_and_format_diag_with_session(multi_session, OTHER_SESSION_LOCK, STARTED, Some(1))
                .unwrap();
        assert!(
            ordered.starts_with("tailnet-desk.exe (PID 900, Session 2)"),
            "expected other session first, got: {ordered}"
        );
        assert!(ordered.ends_with(" (+2)"));

        // Unknown sessionId (u32::MAX) must not render as "Session 4294967295".
        let unknown_sid = br#"{
            "code": 41,
            "writtenUnix": 1766370010,
            "holders": [
                { "pid": 203, "name": "unknown.exe", "sessionId": 4294967295 }
            ]
        }"#;
        assert_eq!(
            parse_and_format_diag_with_session(unknown_sid, OTHER_SESSION_LOCK, STARTED, Some(1),)
                .as_deref(),
            Some("unknown.exe (PID 203)")
        );

        // Control chars, bidi overrides, duplicates, and >4 holders.
        let dirty = b"{\
            \"code\": 40,\
            \"writtenUnix\": 1766370010,\
            \"holders\": [\
                {\"pid\": 10, \"name\": \"bad\\u0000\\r\\n\\t\\u001b\\u202eapp.exe\"},\
                {\"pid\": 10, \"name\": \"bad\\u0000\\r\\n\\t\\u001b\\u202eapp.exe\"},\
                {\"pid\": 20, \"name\": \"two.exe\"},\
                {\"pid\": 30, \"name\": \"three.exe\"},\
                {\"pid\": 40, \"name\": \"four.exe\"},\
                {\"pid\": 50, \"name\": \"five.exe\"},\
                {\"pid\": 60, \"name\": \"six.exe\"}\
            ]\
        }";
        let summary = parse_and_format_diag(dirty, THIRD_PARTY_LOCK, STARTED).unwrap();
        assert!(!summary.chars().any(char::is_control));
        assert!(!summary.contains('\u{202e}'));
        assert_eq!(
            summary,
            "badapp.exe (PID 10), two.exe (PID 20), three.exe (PID 30), four.exe (PID 40) (+2)"
        );
        assert!(!summary.contains("five.exe"));

        // > 220 chars summary is capped to <= 220 chars.
        let long_name = "ProcessName".repeat(30);
        let payload = format!(
            r#"{{"code":40,"writtenUnix":1766370010,"holders":[{{"pid":99,"name":"{long_name}"}}]}}"#
        );
        let capped = parse_and_format_diag(payload.as_bytes(), THIRD_PARTY_LOCK, STARTED).unwrap();
        assert!(capped.chars().count() <= MAX_DIAG_CHARS);
        assert!(capped.ends_with('…'));
    }

    #[test]
    fn registry_reader_reads_hklm_reg_sz_without_elevation_and_rejects_non_sz() {
        // Real read-only HKLM REG_SZ read works for standard users via KEY_READ | KEY_WOW64_64KEY.
        let product = read_reg_sz_value(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
            w!("ProductName"),
        );
        assert!(product.is_some_and(|s| !s.is_empty()));

        // Missing value returns None.
        assert_eq!(
            read_reg_sz_value(
                HKEY_LOCAL_MACHINE,
                w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
                w!("TailnetDeskNonExistentValue"),
            ),
            None
        );

        // Non-REG_SZ value (DWORD InstallDate) is rejected.
        assert_eq!(
            read_reg_sz_value(
                HKEY_LOCAL_MACHINE,
                w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
                w!("InstallDate"),
            ),
            None
        );

        // ProcessIdToSessionId succeeds on the current Windows process.
        assert!(current_session_id().is_some());

        // Future timestamp guarantees stale HKLM diag (if any) is never returned.
        assert_eq!(read_install_diag(THIRD_PARTY_LOCK, u64::MAX), None);
    }
}
