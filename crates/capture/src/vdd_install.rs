//! Local, interactive MttVDD setup. No remote parameters or silent installation.
use crate::{probe_display_inventory, CaptureError, VirtualDisplayStatus};
use sha2::{Digest, Sha256};
use std::{
    ffi::c_void,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Component, PathBuf, Prefix},
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{w, HSTRING, PCWSTR},
    Win32::{
        Foundation::{HANDLE, RPC_E_CHANGED_MODE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Networking::WinHttp::*,
        Security::{
            Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG},
            WinTrust::*,
        },
        System::Com::{
            CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
        },
        UI::{
            Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS},
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    },
};

const URL: &str = "https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/download/26.12.3/VirtualDriverControl-2.0.1-x64.exe";
const SIZE: u64 = 111_205_792;
const SHA256: &str = "875b905fdc1b4b589f99bf96cdfa31cb3b813e7755738645326cee80e275f1cc";

fn error(reason: &str) -> CaptureError {
    CaptureError::Backend(format!("VDD setup: {reason}"))
}

fn endpoint(url: &str) -> Result<(&str, &str), CaptureError> {
    let (host, path) = url
        .strip_prefix("https://")
        .and_then(|s| s.split_once('/'))
        .ok_or_else(|| error("invalid HTTPS download URL"))?;
    if !matches!(
        host,
        "github.com" | "release-assets.githubusercontent.com" | "objects.githubusercontent.com"
    ) || path.is_empty()
        || path.starts_with('/')
        || path.contains(['\\', '#'])
        || !path.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(error("untrusted download redirect"));
    }
    Ok((host, &url[url.len() - path.len() - 1..]))
}

struct Internet(*mut c_void);
impl Internet {
    fn checked(raw: *mut c_void) -> Result<Self, CaptureError> {
        if raw.is_null() {
            return Err(error("WinHTTP handle creation failed"));
        }
        Ok(Self(raw))
    }

    fn status(&self) -> windows::core::Result<u32> {
        let mut code = 0_u32;
        let mut size = size_of::<u32>() as u32;
        // SAFETY: The numeric query writes at most one DWORD into code.
        unsafe {
            WinHttpQueryHeaders(
                self.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                None,
                Some((&mut code as *mut u32).cast()),
                &mut size,
                null_mut(),
            )?;
        }
        Ok(code)
    }

    fn location(&self) -> Result<String, CaptureError> {
        let mut buf = [0_u16; 8192];
        let mut size = size_of_val(&buf) as u32;
        // SAFETY: Size is the byte capacity and the call is synchronous.
        unsafe {
            WinHttpQueryHeaders(
                self.0,
                WINHTTP_QUERY_LOCATION,
                None,
                Some(buf.as_mut_ptr().cast()),
                &mut size,
                null_mut(),
            )?;
        }
        String::from_utf16(&buf[..size as usize / 2]).map_err(|_| error("invalid redirect"))
    }
}
impl Drop for Internet {
    fn drop(&mut self) {
        // SAFETY: Only non-null, owned WinHTTP handles are stored.
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

fn append(out: &mut impl Write, total: &mut u64, bytes: &[u8]) -> Result<(), CaptureError> {
    let next = total
        .checked_add(bytes.len() as u64)
        .filter(|n| *n <= SIZE)
        .ok_or_else(|| error("download exceeds pinned size"))?;
    out.write_all(bytes)
        .map_err(|_| error("temporary file write failed"))?;
    *total = next;
    Ok(())
}

fn download(out: &mut File) -> Result<(), CaptureError> {
    let start = Instant::now();
    // SAFETY: The session is synchronous and lives until every request has closed.
    let session = unsafe {
        let handle = Internet::checked(WinHttpOpen(
            w!("TailnetDesk/VDD"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            None,
            None,
            0,
        ))?;
        WinHttpSetTimeouts(handle.0, 15_000, 15_000, 15_000, 30_000)?;
        handle
    };
    let mut url = URL.to_owned();
    for _ in 0..=3 {
        let (host, path) = endpoint(&url)?;
        let (host, path) = (HSTRING::from(host), HSTRING::from(path));
        // SAFETY: Parents, strings and option buffers outlive these synchronous calls.
        // Disable automatic redirects so no unapproved URL is contacted, even once.
        unsafe {
            let connection = Internet::checked(WinHttpConnect(session.0, &host, 443, 0))?;
            let request = Internet::checked(WinHttpOpenRequest(
                connection.0,
                w!("GET"),
                &path,
                None,
                None,
                null(),
                WINHTTP_FLAG_SECURE | WINHTTP_FLAG_ESCAPE_DISABLE_QUERY,
            ))?;
            let disable = WINHTTP_DISABLE_REDIRECTS
                | WINHTTP_DISABLE_AUTHENTICATION
                | WINHTTP_DISABLE_COOKIES;
            WinHttpSetOption(
                Some(request.0),
                WINHTTP_OPTION_DISABLE_FEATURE,
                Some(&disable.to_ne_bytes()),
            )?;
            WinHttpSetOption(
                Some(request.0),
                WINHTTP_OPTION_ENABLE_FEATURE,
                Some(&WINHTTP_ENABLE_SSL_REVOCATION.to_ne_bytes()),
            )?;
            WinHttpSendRequest(request.0, None, None, 0, 0, 0)?;
            WinHttpReceiveResponse(request.0, null_mut())?;
            match request.status()? {
                301 | 302 | 303 | 307 | 308 => {
                    url = request.location()?;
                    continue;
                }
                200 => {}
                _ => return Err(error("unexpected download status")),
            }
            let mut buf = [0_u8; 64 * 1024];
            let mut total = 0;
            loop {
                if start.elapsed() > Duration::from_secs(600) {
                    return Err(error("download timed out"));
                }
                let mut n = 0;
                WinHttpReadData(request.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut n)?;
                if n == 0 {
                    break;
                }
                append(out, &mut total, &buf[..n as usize])?;
            }
            if total != SIZE {
                return Err(error("incomplete download"));
            }
            return Ok(());
        }
    }
    Err(error("too many redirects"))
}

const STAGE_PREFIX: &str = "TailnetDesk-VDD-";
const STAGE_FILE: &str = "setup.exe";
const ERROR_SHARING_VIOLATION: i32 = 32;
const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_WRITE: u32 = 2;
const FILE_LIST_DIRECTORY: u32 = 1;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x00200000;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;

struct Temporary {
    path: PathBuf,
    directories: Vec<File>,
}

// Pin every directory on the path, not just the final file. A shell launch
// resolves the path again after Authenticode verification.
fn pin_directories(dir: &std::path::Path) -> Result<Vec<File>, CaptureError> {
    let mut components = dir.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Err(error("local temporary directory required"));
    };
    if !matches!(prefix.kind(), Prefix::Disk(_)) || components.next() != Some(Component::RootDir) {
        return Err(error("local temporary directory required"));
    }
    let mut path = PathBuf::from(prefix.as_os_str());
    path.push(r"\");
    let mut handles = Vec::new();
    for component in components {
        let Component::Normal(name) = component else {
            return Err(error("unsafe temporary directory"));
        };
        path.push(name);
        handles.push(pin_directory(&path)?);
    }
    Ok(handles)
}

fn pin_directory(path: &std::path::Path) -> Result<File, CaptureError> {
    let directory = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_| error("temporary directory unavailable"))?;
    let meta = directory
        .metadata()
        .map_err(|_| error("temporary directory unavailable"))?;
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(error("unsafe temporary directory"));
    }
    Ok(directory)
}

impl Temporary {
    fn create() -> Result<(Self, File), CaptureError> {
        let dir = std::env::temp_dir();
        let mut directories = pin_directories(&dir)?;
        let mut random = [0; 16];
        // SAFETY: System RNG with no caller-provided provider, fixed output slice.
        unsafe {
            BCryptGenRandom(None, &mut random, BCRYPT_USE_SYSTEM_PREFERRED_RNG).ok()?;
        }
        let stage = dir.join(format!(
            "{STAGE_PREFIX}{:032x}",
            u128::from_le_bytes(random)
        ));
        fs::create_dir(&stage).map_err(|_| error("temporary directory creation failed"))?;
        let stage_handle = pin_directory(&stage).inspect_err(|_| {
            let _ = fs::remove_dir(&stage);
        })?;
        let path = stage.join(STAGE_FILE);
        let writer = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(&path)
        {
            Ok(file) => file,
            Err(_) => {
                drop(stage_handle);
                let _ = fs::remove_dir(&stage);
                return Err(error("temporary file creation failed"));
            }
        };
        directories.push(stage_handle);
        Ok((Self { path, directories }, writer))
    }

    fn check_contents(&self) -> Result<(), CaptureError> {
        let Some(parent) = self.path.parent() else {
            return Err(error("cannot inspect staging directory"));
        };
        let mut entries =
            fs::read_dir(parent).map_err(|_| error("cannot inspect staging directory"))?;
        if entries
            .next()
            .and_then(Result::ok)
            .map(|e| e.path())
            .as_ref()
            != Some(&self.path)
            || entries.next().is_some()
        {
            return Err(error("unexpected staging directory contents"));
        }
        Ok(())
    }

    fn lock(&self) -> Result<File, CaptureError> {
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&self.path)
            .map_err(|_| error("cannot secure downloaded file"))?;
        let meta = file
            .metadata()
            .map_err(|_| error("cannot read downloaded file"))?;
        if !meta.is_file()
            || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || meta.len() != SIZE
        {
            return Err(error("invalid downloaded file"));
        }
        Ok(file)
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        if fs::remove_file(&self.path).is_err() {
            tracing::warn!("VDD setup temporary file cleanup failed");
        }
        self.directories.pop();
        if self
            .path
            .parent()
            .is_none_or(|dir| fs::remove_dir(dir).is_err())
        {
            tracing::warn!("VDD setup temporary directory cleanup failed");
        }
    }
}

fn is_stage_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(STAGE_PREFIX))
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Deletes what earlier installations left in `dir`. Returns false if one still uses its
/// file, also when another run of the app started it.
fn remove_old_stages(dir: &std::path::Path) -> bool {
    let mut unused = true;
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let real = entry.metadata().is_ok_and(|meta| {
            meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
        });
        if !real || !is_stage_name(&entry.file_name()) {
            continue;
        }
        let file = entry.path().join(STAGE_FILE);
        // Windows refuses write access to a program that runs, and to a download.
        let opened = OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&file);
        if opened.is_err_and(|e| e.raw_os_error() == Some(ERROR_SHARING_VIOLATION)) {
            unused = false;
            continue;
        }
        let _ = fs::remove_file(&file);
        let _ = fs::remove_dir(entry.path());
    }
    unused
}

static INSTALLING: AtomicBool = AtomicBool::new(false);

/// Held as long as an installer of this process may run.
struct Installing;

impl Installing {
    fn begin() -> Option<Self> {
        if INSTALLING.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(Self)
    }
}

impl Drop for Installing {
    fn drop(&mut self) {
        INSTALLING.store(false, Ordering::Release);
    }
}

/// Keeps `owned` until an installer that outlived the wait has ended.
fn release_after<T: Send + 'static>(ended: impl FnOnce() + Send + 'static, owned: T) {
    let spawned = thread::Builder::new()
        .name("vdd-setup-cleanup".into())
        .spawn(move || {
            ended();
            drop(owned);
        });
    if let Err(reason) = spawned {
        tracing::warn!(%reason, "VDD setup files stay until the next installation");
    }
}

fn check_hash(mut file: impl Read, expected: &str) -> Result<(), CaptureError> {
    let mut digest = Sha256::new();
    io::copy(&mut file, &mut digest).map_err(|_| error("cannot hash downloaded file"))?;
    if format!("{:x}", digest.finalize()) != expected {
        return Err(error("SHA-256 mismatch"));
    }
    Ok(())
}

fn verify_signature(file: &File, path: PCWSTR) -> Result<(), CaptureError> {
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: path,
        hFile: HANDLE(file.as_raw_handle()),
        ..Default::default()
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_WHOLECHAIN,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut info },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT,
        ..Default::default()
    };
    let mut policy = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: The locked file and all pointers live across both calls, including errors.
    let code = unsafe {
        let result = WinVerifyTrustEx(None, &mut policy, &mut data);
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrustEx(None, &mut policy, &mut data);
        result
    };
    if code != 0 {
        return Err(error("Authenticode verification failed"));
    }
    Ok(())
}

// ShellExecuteExW is required for the process handle. The windows-rs binding
// requires Win32_System_Registry, which is outside this crate's feature set.
#[repr(C)]
#[derive(Default)]
struct ShellExecuteInfo {
    size: u32,
    mask: u32,
    hwnd: HANDLE,
    verb: *const u16,
    file: *const u16,
    parameters: *const u16,
    directory: *const u16,
    show: i32,
    instance: HANDLE,
    id_list: *mut c_void,
    class: *const u16,
    class_key: HANDLE,
    hot_key: u32,
    icon: HANDLE,
    process: HANDLE,
}

#[link(name = "shell32")]
extern "system" {
    fn ShellExecuteExW(info: *mut ShellExecuteInfo) -> i32;
}
#[link(name = "kernel32")]
extern "system" {
    fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
    fn WaitForSingleObject(handle: HANDLE, timeout_ms: u32) -> u32;
    fn GetExitCodeProcess(handle: HANDLE, exit_code: *mut u32) -> i32;
}

const INSTALLER_WAIT_MS: u32 = 10 * 60 * 1000;
const INFINITE: u32 = u32::MAX;

fn wait_for_installer(
    wait: impl FnOnce(u32) -> u32,
    exit_code: impl FnOnce() -> Option<u32>,
) -> Result<(), CaptureError> {
    let status = wait(INSTALLER_WAIT_MS);
    if status == WAIT_TIMEOUT.0 {
        return Err(CaptureError::VddInstallTimeout);
    }
    if status != WAIT_OBJECT_0.0 {
        return Err(error("installer completion unavailable"));
    }
    match exit_code() {
        Some(0) => Ok(()),
        Some(code) => Err(error(&format!("installer exited with code {code}"))),
        None => Err(error("installer exit code unavailable")),
    }
}

fn system_directory() -> Result<HSTRING, CaptureError> {
    let mut buf = [0u16; 32768];
    // SAFETY: The length is in UTF-16 units. Reject failures and truncation.
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return Err(error("system directory unavailable"));
    }
    Ok(HSTRING::from_wide(&buf[..n])?)
}

fn run(path: PCWSTR) -> Result<OwnedHandle, CaptureError> {
    let directory = system_directory()?;
    let mut info = ShellExecuteInfo {
        size: size_of::<ShellExecuteInfo>() as u32,
        mask: SEE_MASK_NOASYNC | SEE_MASK_NOCLOSEPROCESS,
        verb: w!("runas").0,
        file: path.0,
        directory: directory.as_ptr(),
        show: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: Balance COM on this thread only when CoInitializeEx succeeded
    // (never on RPC_E_CHANGED_MODE), and consume the owned process handle
    // only after a successful synchronous ShellExecuteExW with a live path.
    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let needs_uninit = if hr == RPC_E_CHANGED_MODE {
            false
        } else {
            hr.ok()?;
            true
        };
        let launched = ShellExecuteExW(&mut info);
        let status = io::Error::last_os_error();
        if needs_uninit {
            CoUninitialize();
        }
        if launched == 0 {
            return Err(error(&format!("launch cancelled or failed ({status})")));
        }
        if info.process.is_invalid() {
            return Err(error("installer handle unavailable"));
        }
        Ok(OwnedHandle::from_raw_handle(info.process.0))
    }
}

fn wait(process: &OwnedHandle, ms: u32) -> u32 {
    // SAFETY: The borrowed process handle stays open during the call.
    unsafe { WaitForSingleObject(HANDLE(process.as_raw_handle()), ms) }
}

fn exit_code(process: &OwnedHandle) -> Option<u32> {
    let mut exit = 0;
    // SAFETY: The borrowed process handle stays open and the output is a valid u32.
    let read = unsafe { GetExitCodeProcess(HANDLE(process.as_raw_handle()), &mut exit) };
    (read != 0).then_some(exit)
}

/// Launch the pinned x64 vendor tool with the normal Windows elevation prompt.
/// Call only on a blocking worker after an explicit local user action.
pub fn install_mtt_vdd() -> Result<VirtualDisplayStatus, CaptureError> {
    if !cfg!(target_arch = "x86_64") {
        return Err(error("installer requires x64"));
    }
    // Two installers at once could damage the display driver.
    let installing = Installing::begin().ok_or(CaptureError::VddInstallTimeout)?;
    if !remove_old_stages(&std::env::temp_dir()) {
        return Err(CaptureError::VddInstallTimeout);
    }
    let (temp, mut writer) = Temporary::create()?;
    let result = download(&mut writer);
    drop(writer);
    result?;
    // Hash the exact, read-locked file that WinTrust and the shell will use.
    // Deny write and delete sharing throughout launch and the bounded wait.
    let mut file = temp.lock()?;
    check_hash(&file, SHA256)?;
    file.rewind()
        .map_err(|_| error("cannot read downloaded file"))?;
    let wide = HSTRING::from(temp.path.as_os_str());
    let path = PCWSTR(wide.as_ptr());
    verify_signature(&file, path)?;
    temp.check_contents()?;
    let process = run(path)?;
    let result = wait_for_installer(|ms| wait(&process, ms), || exit_code(&process));
    if matches!(result, Err(CaptureError::VddInstallTimeout)) {
        // Do not kill an elevated installer that may be updating the active display
        // driver. Its files can only go once it has ended.
        let ended = move || {
            wait(&process, INFINITE);
        };
        release_after(ended, (file, temp, installing));
        return Err(CaptureError::VddInstallTimeout);
    }
    result?;
    drop(file);
    drop(temp);
    Ok(probe_display_inventory())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installer_timeout_and_wait_failure_never_query_an_active_process() {
        let err = wait_for_installer(
            |ms| {
                assert_eq!(ms, 600_000);
                WAIT_TIMEOUT.0
            },
            || panic!("unexpected exit query"),
        )
        .unwrap_err();
        assert!(matches!(err, CaptureError::VddInstallTimeout));
        assert_eq!(
            err.to_string(),
            "[td:vdd.installTimeout] Installer is still running after 10 minutes"
        );
        let failed = wait_for_installer(
            |_| windows::Win32::Foundation::WAIT_FAILED.0,
            || panic!("unexpected exit query"),
        )
        .unwrap_err();
        assert!(failed.to_string().contains("completion unavailable"));
        assert!(!failed.to_string().contains("[td:vdd.installTimeout]"));
    }

    #[test]
    fn only_a_signaled_installer_with_zero_exit_code_succeeds() {
        for code in [None, Some(1), Some(0)] {
            assert_eq!(
                wait_for_installer(|_| WAIT_OBJECT_0.0, || code).is_ok(),
                code == Some(0)
            );
        }
    }

    #[test]
    fn a_second_installation_waits_for_the_end_of_the_first() {
        let installing = Installing::begin().unwrap();
        assert!(Installing::begin().is_none());
        let (temp, writer) = Temporary::create().unwrap();
        let stage = temp.path.parent().unwrap().to_owned();
        let (end, ended) = std::sync::mpsc::channel::<()>();
        // The wait is over, but the installer still runs.
        release_after(
            move || {
                let _ = ended.recv();
            },
            (writer, temp, installing),
        );
        assert!(Installing::begin().is_none() && stage.exists());
        drop(end);
        let limit = Instant::now() + Duration::from_secs(20);
        while Installing::begin().is_none() {
            assert!(Instant::now() < limit, "never released");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!stage.exists());
    }

    #[test]
    fn old_stages_are_removed_unless_an_installer_still_uses_them() {
        let (temp, writer) = Temporary::create().unwrap();
        drop(writer);
        let dir = temp.path.parent().unwrap();
        let stage = |id: char| {
            let stage = dir.join(format!("{STAGE_PREFIX}{}", id.to_string().repeat(32)));
            fs::create_dir(&stage).unwrap();
            fs::write(stage.join(STAGE_FILE), b"x").unwrap();
            stage
        };
        let (old, used) = (stage('a'), stage('b'));
        let other = dir.join(format!("{STAGE_PREFIX}notes"));
        fs::create_dir(&other).unwrap();
        let running = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(used.join(STAGE_FILE))
            .unwrap();
        assert!(!remove_old_stages(dir));
        assert!(!old.exists() && used.join(STAGE_FILE).exists());
        drop(running);
        assert!(remove_old_stages(dir));
        assert!(!used.exists() && other.exists());
        // This is how Windows answers for a program that runs.
        let this = std::env::current_exe().unwrap();
        let refused = OpenOptions::new().write(true).open(this).unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(ERROR_SHARING_VIOLATION));
        fs::remove_dir(other).unwrap();
    }

    #[test]
    fn redirects_require_a_pinned_https_origin() {
        assert_eq!(endpoint(URL).unwrap().0, "github.com");
        let cdn = "https://release-assets.githubusercontent.com/file?sig=abc%2Fdef";
        assert_eq!(endpoint(cdn).unwrap().1, "/file?sig=abc%2Fdef");
        for invalid in [
            "http://github.com/path",
            "https://github.com.invalid/path",
            "https://user@github.com/path",
            "https://github.com:8080/path",
            "https://github.com//path",
            "https://github.com/path\0",
            "https://github.com/path#fragment",
            "https://github.com/path\r\nHost: example.com",
            "https://github.com/path\\more",
            "/path",
        ] {
            assert!(endpoint(invalid).is_err());
        }
    }

    #[test]
    fn oversized_chunk_is_rejected_before_writing() {
        let mut total = SIZE - 2;
        let mut bytes = Vec::new();
        assert!(append(&mut bytes, &mut total, b"abc").is_err());
        assert!(bytes.is_empty());
        append(&mut bytes, &mut total, b"ab").unwrap();
        assert_eq!(total, SIZE);
        assert!(append(&mut bytes, &mut total, b"c").is_err());
        assert_eq!(bytes, b"ab");
    }

    #[test]
    fn hash_is_checked_on_the_actual_content() {
        let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        check_hash(&b"abc"[..], hash).unwrap();
        assert!(check_hash(&b"abb"[..], hash).is_err());
        assert!(check_hash(&b"abc"[..], SHA256).is_err());
    }

    #[test]
    fn staging_refuses_unc_device_and_relative_paths() {
        for path in [r"\\server\temp", r"\\?\C:\temp", r"C:temp", r".\temp"] {
            assert!(pin_directories(path.as_ref()).is_err());
        }
    }

    #[test]
    fn isolated_stage_rejects_siblings_and_uses_system_working_directory() {
        let (a, writer) = Temporary::create().unwrap();
        let (b, other) = Temporary::create().unwrap();
        let stage = a.path.parent().unwrap().to_owned();
        assert_eq!(stage.parent().unwrap(), std::env::temp_dir());
        assert_ne!(stage, b.path.parent().unwrap());
        assert!(system_directory()
            .unwrap()
            .to_string_lossy()
            .to_lowercase()
            .ends_with(r"\system32"));
        a.check_contents().unwrap();
        let sibling = stage.join("unexpected.dll");
        fs::write(&sibling, []).unwrap();
        assert!(a.check_contents().is_err());
        fs::remove_file(sibling).unwrap();
        drop((writer, other, a, b));
        assert!(!stage.exists());
    }

    #[test]
    fn temporary_file_is_exclusive_and_cleaned_after_failure() {
        let (temp, writer) = Temporary::create().unwrap();
        let path = temp.path.clone();
        assert!(OpenOptions::new().write(true).open(&path).is_err());
        drop(writer);
        assert!(temp.lock().is_err());
        drop(temp);
        assert!(!path.exists());
    }

    #[test]
    #[ignore = "Downloads the pinned 111 MB release and checks Authenticode without launching it"]
    fn release_verifies_without_launching() {
        let (temp, mut writer) = Temporary::create().unwrap();
        let path = temp.path.clone();
        let result = download(&mut writer);
        drop(writer);
        result.unwrap();
        let mut file = temp.lock().unwrap();
        assert!(OpenOptions::new().write(true).open(&path).is_err());
        check_hash(&file, SHA256).unwrap();
        file.rewind().unwrap();
        let wide = HSTRING::from(path.as_os_str());
        verify_signature(&file, PCWSTR(wide.as_ptr())).unwrap();
        drop(file);
        drop(temp);
        assert!(!path.exists());
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn shell_structure_matches_windows_x64_abi() {
        assert_eq!(size_of::<ShellExecuteInfo>(), 112);
        assert_eq!(std::mem::offset_of!(ShellExecuteInfo, process), 104);
    }
}
