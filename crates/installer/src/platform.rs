use rand::{rngs::OsRng, RngCore};
use std::{
    error::Error,
    ffi::{c_void, OsString},
    fs::{self, File, OpenOptions},
    io,
    os::windows::{
        ffi::OsStringExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
    process::Command,
    thread,
    time::Duration,
};
use windows::{
    core::{w, GUID, HSTRING},
    Win32::{
        Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL, HWND, RECT},
        Globalization::GetUserDefaultUILanguage,
        Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND},
        Security::{
            GetLengthSid, GetTokenInformation, IsWellKnownSid, TokenElevation, TokenElevationType,
            TokenHasRestrictions, TokenIntegrityLevel, TokenUser, WinHighLabelSid,
            WinMediumLabelSid, SECURITY_ATTRIBUTES, TOKEN_ELEVATION, TOKEN_INFORMATION_CLASS,
            TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER,
        },
        System::{
            Com::CoTaskMemFree,
            Threading::{
                GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
        UI::{
            Shell::{
                FOLDERID_ProgramFiles, FOLDERID_Windows, SHGetKnownFolderPath, KF_FLAG_DEFAULT,
            },
            WindowsAndMessaging::{
                GetShellWindow, GetWindowThreadProcessId, MessageBoxW, MB_ICONERROR, MB_OK,
            },
        },
    },
};

#[repr(C)]
#[derive(Default)]
struct MonitorInfo {
    size: u32,
    monitor: RECT,
    work: RECT,
    flags: u32,
}

// Only these APIs are outside the workspace windows feature set.
#[link(name = "user32")]
extern "system" {
    fn GetMonitorInfoW(monitor: isize, info: *mut MonitorInfo) -> i32;
}

#[link(name = "advapi32")]
extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        s: *const u16,
        revision: u32,
        result: *mut *mut c_void,
        size: *mut u32,
    ) -> i32;
}
#[link(name = "kernel32")]
extern "system" {
    fn CreateDirectoryW(name: *const u16, security: *const SECURITY_ATTRIBUTES) -> i32;
    fn GetSystemWindowsDirectoryW(buffer: *mut u16, size: u32) -> u32;
    fn GetFileInformationByHandleEx(file: HANDLE, class: i32, data: *mut c_void, size: u32) -> i32;
    fn SetFileInformationByHandle(file: HANDLE, class: i32, data: *const c_void, size: u32) -> i32;
}

const FILE_READ_ATTRIBUTES: u32 = 0x80;
const FILE_LIST_DIRECTORY: u32 = 1;
const DELETE: u32 = 0x10000;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x00200000;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_WRITE: u32 = 2;
const FILE_SHARE_DELETE: u32 = 4;

fn unsafe_path() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "untrusted setup path")
}

pub fn elevated() -> io::Result<bool> {
    let mut token = HANDLE::default();
    let mut elevation = TOKEN_ELEVATION::default();
    let mut len = 0;
    // SAFETY: Query only this process and close the owned token even on error.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let result = GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        let _ = CloseHandle(token);
        result?;
    }
    Ok(elevation.TokenIsElevated != 0)
}

fn windows_directory() -> io::Result<PathBuf> {
    // Do not inherit TEMP, TMP, or SystemRoot from the caller.
    let mut buf = [0u16; 32768];
    // SAFETY: The count is in UTF-16 units. Reject failure and truncation.
    let n = unsafe { GetSystemWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return Err(unsafe_path());
    }
    Ok(PathBuf::from(OsString::from_wide(&buf[..n])))
}

pub fn system_directory() -> io::Result<PathBuf> {
    Ok(windows_directory()?.join("System32"))
}

fn system_temp() -> io::Result<PathBuf> {
    Ok(windows_directory()?.join("Temp"))
}

// FILE_ID_INFO includes the volume, so IDs on different volumes cannot collide.
#[repr(C)]
#[derive(Default, PartialEq, Eq, Clone, Copy)]
struct FileId {
    volume: u64,
    id: [u8; 16],
}

impl FileId {
    fn read(file: &File, directory: bool) -> io::Result<Self> {
        let meta = file.metadata()?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || (directory && !meta.is_dir())
            || (!directory && !meta.is_file())
        {
            return Err(unsafe_path());
        }
        const FILE_ID_INFO: i32 = 18;
        let mut id = Self::default();
        // SAFETY: FILE_ID_INFO is a 64-bit volume serial followed by a 128-bit file ID.
        if unsafe {
            GetFileInformationByHandleEx(
                HANDLE(file.as_raw_handle()),
                FILE_ID_INFO,
                (&raw mut id).cast(),
                size_of::<Self>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(id)
    }

    fn check(self, file: &File, directory: bool) -> io::Result<()> {
        if self != Self::read(file, directory)? {
            return Err(unsafe_path());
        }
        Ok(())
    }
}

fn delete_by_handle(file: &File) -> io::Result<()> {
    const FILE_DISPOSITION_INFO: i32 = 4;
    let delete = 1u8;
    // SAFETY: FILE_DISPOSITION_INFO contains one BOOLEAN. The verified handle
    // has DELETE access and stays open until the disposition has been set.
    if unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FILE_DISPOSITION_INFO,
            (&raw const delete).cast(),
            size_of_val(&delete) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

struct PinnedDir {
    path: PathBuf,
    handle: File,
    id: FileId,
}

impl PinnedDir {
    fn open(path: &Path, access: u32, share: u32) -> io::Result<File> {
        OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | access)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | share)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
    }

    fn pin(path: PathBuf, owned: bool) -> io::Result<Self> {
        // Attribute-only handles do not participate in share access checks.
        let access = if owned { DELETE } else { FILE_LIST_DIRECTORY };
        let handle = Self::open(&path, access, 0)?;
        let id = FileId::read(&handle, true)?;
        Ok(Self { path, handle, id })
    }

    fn check(&self) -> io::Result<()> {
        // The original handle still denies rename/delete. Reopen by name to
        // check what a subsequent path-based operation would actually see.
        let current = Self::open(&self.path, 0, FILE_SHARE_DELETE)?;
        self.id.check(&current, true)
    }

    fn ancestors(root: &Path) -> io::Result<Vec<Self>> {
        let mut parts = root.components();
        let Some(Component::Prefix(prefix)) = parts.next() else {
            return Err(unsafe_path());
        };
        if !matches!(prefix.kind(), Prefix::Disk(_)) || parts.next() != Some(Component::RootDir) {
            return Err(unsafe_path());
        }
        let mut path = PathBuf::from(prefix.as_os_str());
        path.push(r"\");
        let mut pins = vec![Self::pin(path.clone(), false)?];
        for part in parts {
            let Component::Normal(name) = part else {
                return Err(unsafe_path());
            };
            path.push(name);
            pins.push(Self::pin(path.clone(), false)?);
        }
        Ok(pins)
    }
}

pub struct TempDir {
    ancestors: Vec<PinnedDir>,
    dir: PinnedDir,
    payload: Option<FileId>,
    cleanup: bool,
}

impl TempDir {
    pub fn webview() -> io::Result<Self> {
        // WebView2's sandboxed children need the normal inherited profile ACL,
        // even when the user explicitly started the wizard as administrator.
        Self::create(std::env::temp_dir(), "TailnetDeskSetup-wv2", false)
    }

    pub fn staging() -> io::Result<Self> {
        Self::protected("TailnetDeskSetup")
    }

    pub fn runtime() -> io::Result<Self> {
        Self::protected("TailnetDeskRun")
    }

    fn protected(prefix: &str) -> io::Result<Self> {
        if !elevated()? {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Self::create(system_temp()?, prefix, true)
    }

    fn create(root: PathBuf, prefix: &str, staging: bool) -> io::Result<Self> {
        let ancestors = PinnedDir::ancestors(&root)?;
        let mut random = [0; 16];
        OsRng
            .try_fill_bytes(&mut random)
            .map_err(io::Error::other)?;
        let path = root.join(format!("{prefix}-{:032x}", u128::from_ne_bytes(random)));
        if !staging {
            fs::create_dir(&path)?;
        } else {
            let name = HSTRING::from(path.as_os_str());
            // SAFETY: Windows copies the protected descriptor during creation.
            // Never reuse a directory and never follow a pre-existing link.
            unsafe {
                let mut attrs = SECURITY_ATTRIBUTES {
                    nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                    ..Default::default()
                };
                if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    w!("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)").as_ptr(),
                    1,
                    &mut attrs.lpSecurityDescriptor,
                    std::ptr::null_mut(),
                ) == 0
                {
                    return Err(io::Error::last_os_error());
                }
                let created = CreateDirectoryW(name.as_ptr(), &attrs);
                let error = io::Error::last_os_error();
                let _ = LocalFree(HLOCAL(attrs.lpSecurityDescriptor));
                if created == 0 {
                    return Err(error);
                }
            }
        }
        let dir = PinnedDir::pin(path, true)?;
        Ok(Self {
            ancestors,
            dir,
            payload: None,
            cleanup: true,
        })
    }

    pub fn path(&self) -> &Path {
        &self.dir.path
    }

    pub fn payload_path(&self) -> PathBuf {
        self.path().join("payload.exe")
    }

    fn check_dirs(&self) -> io::Result<()> {
        for parent in &self.ancestors {
            parent.check()?;
        }
        self.dir.check()
    }

    pub fn create_payload(&mut self) -> io::Result<File> {
        self.cleanup = false;
        self.check_dirs()?;
        let writer = OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.payload_path())?;
        self.payload = Some(FileId::read(&writer, false)?);
        self.cleanup = true;
        Ok(writer)
    }

    fn checked_payload(&self, deleting: bool) -> io::Result<File> {
        let mut opts = OpenOptions::new();
        if deleting {
            opts.access_mode(FILE_READ_ATTRIBUTES | DELETE);
        } else {
            opts.read(true);
        }
        let file = opts
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.payload_path())?;
        self.payload.ok_or_else(unsafe_path)?.check(&file, false)?;
        Ok(file)
    }

    pub fn lock_payload(&mut self) -> io::Result<File> {
        // An identity failure permanently disarms cleanup, even if the old
        // path is restored before Drop.
        self.cleanup = false;
        self.check_dirs()?;
        let file = self.checked_payload(false)?;
        self.cleanup = true;
        Ok(file)
    }

    fn remove_payload(&self) -> io::Result<()> {
        // Payload staging never needs recursive deletion. Delete only the
        // original image, by handle.
        match self.checked_payload(true) {
            Ok(file) => delete_by_handle(&file),
            // Deleted in an earlier round.
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn remove_profile_contents(&self) -> io::Result<()> {
        // Keep the root pinned while removing its children. Never recursively
        // remove the root by name after releasing its no-delete-share handle.
        for entry in fs::read_dir(self.path())? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(unsafe_path());
            }
            if meta.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if !self.cleanup {
            return;
        }
        // A busy WebView2 browser can retain profile files for several seconds
        // after the controller closes. A virus scan can hold the payload, and the
        // folder with it, for a moment. Return once cleanup succeeds.
        let staged = self.payload.is_some();
        for _ in 0..if staged { 20 } else { 150 } {
            if self.check_dirs().is_err() {
                return;
            }
            let emptied = if staged {
                self.remove_payload()
            } else {
                self.remove_profile_contents()
            };
            match emptied.and_then(|_| delete_by_handle(&self.dir.handle)) {
                Ok(()) => return,
                Err(e) if e.kind() == io::ErrorKind::InvalidData => return,
                Err(_) => thread::sleep(Duration::from_millis(100)),
            }
        }
    }
}

pub fn language(id: u16) -> &'static str {
    match id & 0x3ff {
        0x12 => "ko",
        0x04 => "zh",
        0x11 => "ja",
        _ => "en",
    }
}

pub fn system_language() -> &'static str {
    // SAFETY: GetUserDefaultUILanguage takes no parameters.
    language(unsafe { GetUserDefaultUILanguage() })
}

fn folder(id: &GUID) -> Option<PathBuf> {
    // SAFETY: The shell allocation is copied before release.
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let path = p.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(p.0.cast()));
        path.filter(|p| p.is_absolute())
    }
}

pub fn install_dir() -> Option<PathBuf> {
    Some(folder(&FOLDERID_ProgramFiles)?.join("TailnetDesk"))
}

/// The part of a monitor that the taskbar leaves free, in physical pixels.
pub fn work_area(monitor: isize) -> Option<RECT> {
    let mut info = MonitorInfo {
        size: size_of::<MonitorInfo>() as u32,
        ..Default::default()
    };
    // SAFETY: The structure has the layout and the size that the call expects. An invalid monitor only fails.
    let known = unsafe { GetMonitorInfoW(monitor, &mut info) } != 0;
    (known && info.work.right > info.work.left && info.work.bottom > info.work.top)
        .then_some(info.work)
}

pub fn round_window(raw: isize) {
    // SAFETY: The window is live and the attribute takes one preference value.
    unsafe {
        let _ = DwmSetWindowAttribute(
            HWND(raw as _),
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &DWMWCP_ROUND as *const _ as *const c_void,
            size_of_val(&DWMWCP_ROUND) as u32,
        );
    }
}

/// How the desktop of the signed-in user runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shell {
    Medium,
    /// UAC is off, or this is the built-in Administrator: every app there is elevated.
    /// The wizard has the same account and the same rights.
    Elevated,
    Unknown,
}

/// Aligned for every token structure.
type TokenBuffer = [u64; 32];

/// Windows writes a structure whose SID pointer leads into `buf` itself. So the caller
/// owns the buffer and must neither move nor copy it while it uses the SID.
///
/// # Safety
/// `token` must be a live token handle with `TOKEN_QUERY`.
unsafe fn token_info(
    token: HANDLE,
    class: TOKEN_INFORMATION_CLASS,
    buf: &mut TokenBuffer,
) -> windows::core::Result<()> {
    // Windows takes `TokenElevation` only with exactly the size of its number.
    let size = if class == TokenElevation {
        size_of::<TOKEN_ELEVATION>()
    } else {
        size_of_val(buf)
    };
    let mut len = 0;
    GetTokenInformation(
        token,
        class,
        Some(buf.as_mut_ptr().cast()),
        size as u32,
        &mut len,
    )
}

/// What decides how much an app may do that starts with this token.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Rights {
    account: Vec<u8>,
    medium: bool,
    high: bool,
    elevation: [u64; 2],
    /// Privileges or groups were taken away.
    filtered: bool,
}

/// # Safety
/// `token` must be a live token handle with `TOKEN_QUERY`.
unsafe fn rights(token: HANDLE) -> windows::core::Result<Rights> {
    let number = |class| {
        let mut buf: TokenBuffer = [0; 32];
        token_info(token, class, &mut buf).map(|()| buf[0])
    };
    // The buffers stay in place while the SIDs in them are used.
    let mut label: TokenBuffer = [0; 32];
    let mut user: TokenBuffer = [0; 32];
    token_info(token, TokenIntegrityLevel, &mut label)?;
    token_info(token, TokenUser, &mut user)?;
    let label = (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
    let user = (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
    let more = || -> windows::core::Result<[u64; 3]> {
        Ok([
            number(TokenElevation)?,
            number(TokenElevationType)?,
            number(TokenHasRestrictions)?,
        ])
    };
    // Only an elevated desktop needs these. Unknown ones count as filtered there, and a
    // normal desktop starts the app without them.
    let [elevated, kind, filtered] = more().unwrap_or([0, 0, 1]);
    Ok(Rights {
        account: std::slice::from_raw_parts(user.0.cast::<u8>(), GetLengthSid(user) as usize)
            .to_vec(),
        medium: IsWellKnownSid(label, WinMediumLabelSid).as_bool(),
        high: IsWellKnownSid(label, WinHighLabelSid).as_bool(),
        elevation: [elevated, kind],
        filtered: filtered != 0,
    })
}

/// An app that the wizard starts itself must not get more than the desktop has.
fn desktop(shell: &Rights, own: &Rights) -> Shell {
    if shell.medium {
        Shell::Medium
    } else if shell.high && !shell.filtered && shell == own {
        Shell::Elevated
    } else {
        Shell::Unknown
    }
}

fn shell() -> windows::core::Result<Shell> {
    // SAFETY: Only query the interactive shell and this process. Close every handle even
    // on query failure.
    unsafe {
        let mut pid = 0;
        let hwnd = GetShellWindow();
        if hwnd.is_invalid() || GetWindowThreadProcessId(hwnd, Some(&mut pid)) == 0 || pid == 0 {
            return Ok(Shell::Unknown);
        }
        let read = |process: HANDLE| -> windows::core::Result<Rights> {
            let mut token = HANDLE::default();
            OpenProcessToken(process, TOKEN_QUERY, &mut token)?;
            let rights = rights(token);
            let _ = CloseHandle(token);
            rights
        };
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
        let shell = read(process);
        let _ = CloseHandle(process);
        Ok(desktop(&shell?, &read(GetCurrentProcess())?))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Launch {
    Direct,
    ThroughShell,
}

/// Never an elevated app on a normal desktop, and never when the desktop is unknown.
fn launch_route(elevated: bool, shell: Shell) -> Option<Launch> {
    match (elevated, shell) {
        (false, _) | (true, Shell::Elevated) => Some(Launch::Direct),
        (true, Shell::Medium) => Some(Launch::ThroughShell),
        (true, Shell::Unknown) => None,
    }
}

pub fn launch() -> bool {
    let Some(dir) = install_dir() else {
        return false;
    };
    let app = dir.join("tailnet-desk.exe");
    if !app.is_file() {
        return false;
    }
    let Ok(elevated) = elevated() else {
        return false;
    };
    match launch_route(elevated, shell().unwrap_or(Shell::Unknown)) {
        Some(Launch::Direct) => return Command::new(app).current_dir(dir).spawn().is_ok(),
        Some(Launch::ThroughShell) => {}
        None => return false,
    }
    // Only a manually elevated wizard must delegate to the user's shell.
    let Some(root) = folder(&FOLDERID_Windows) else {
        return false;
    };
    Command::new(root.join("explorer.exe"))
        .current_dir(root)
        .arg(app)
        .spawn()
        .is_ok()
}

/// `PinnedDir::ancestors` refuses a temporary folder behind a link or on the network.
fn is_folder_error(error: &(dyn Error + 'static)) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::InvalidData)
}

fn folder_text(language: &str, temp: &Path) -> String {
    let text = match language {
        "ko" => "임시 폴더가 다른 위치로 연결되어 있거나 네트워크에 있어 설치를 시작할 수 없습니다. TEMP와 TMP 환경 변수를 이 PC의 일반 폴더로 바꾼 뒤 다시 실행하세요.",
        "zh" => "临时文件夹链接到其他位置或位于网络上，因此无法开始安装。请将 TEMP 和 TMP 环境变量改为此电脑上的普通文件夹，然后重新运行。",
        "ja" => "一時フォルダーが別の場所へのリンクか、ネットワーク上にあるため、セットアップを開始できません。TEMP と TMP の環境変数をこの PC の通常のフォルダーに変更してから、もう一度実行してください。",
        _ => "Setup cannot start because the temporary folder is a link to another place or is on the network. Set the TEMP and TMP environment variables to a normal folder on this PC, then run setup again.",
    };
    format!("{text}\n\n{}", temp.display())
}

pub fn unavailable(error: &(dyn Error + 'static)) {
    if is_folder_error(error) {
        return error_box(&folder_text(system_language(), &std::env::temp_dir()));
    }
    error_box(match system_language() {
        "ko" => "설치 화면을 열 수 없습니다. WebView2 런타임과 임시 폴더 권한을 확인하세요.",
        "zh" => "无法打开安装窗口。请检查 WebView2 运行时和临时文件夹权限。",
        "ja" => {
            "セットアップを開けません。WebView2 ランタイムと一時フォルダーの権限をご確認ください。"
        }
        _ => "Cannot open setup. Check the WebView2 Runtime and temporary folder permissions.",
    });
}

fn error_box(text: &str) {
    // SAFETY: Both strings remain live throughout the modal call.
    unsafe {
        let _ = MessageBoxW(
            None,
            &HSTRING::from(text),
            w!("TailnetDesk"),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[test]
fn elevated_wizard_launches_directly_only_on_an_elevated_desktop() {
    for shell in [Shell::Medium, Shell::Elevated, Shell::Unknown] {
        assert_eq!(launch_route(false, shell), Some(Launch::Direct));
    }
    assert_eq!(launch_route(true, Shell::Elevated), Some(Launch::Direct));
    assert_eq!(
        launch_route(true, Shell::Medium),
        Some(Launch::ThroughShell)
    );
    assert_eq!(launch_route(true, Shell::Unknown), None);
}

#[test]
fn only_a_desktop_with_the_same_unfiltered_rights_counts_as_elevated() {
    let own = Rights {
        account: vec![1],
        medium: false,
        high: true,
        elevation: [1, 1],
        filtered: false,
    };
    let but = |change: fn(&mut Rights)| {
        let mut rights = own.clone();
        change(&mut rights);
        rights
    };
    assert_eq!(desktop(&own, &own), Shell::Elevated);
    for other in [
        but(|r| r.account = vec![2]),
        but(|r| r.high = false),
        but(|r| r.elevation = [0, 1]),
        but(|r| r.elevation = [1, 2]),
        but(|r| r.filtered = true),
    ] {
        assert_eq!(desktop(&other, &own), Shell::Unknown, "{other:?}");
        assert_eq!(desktop(&own, &other), Shell::Unknown, "{other:?}");
    }
    let filtered = but(|r| r.filtered = true);
    assert_eq!(desktop(&filtered, &filtered), Shell::Unknown);
    let medium = but(|r| (r.medium, r.high) = (true, false));
    assert_eq!(desktop(&medium, &own), Shell::Medium);
}

#[test]
fn the_rights_come_from_the_real_tokens() {
    use windows::Win32::Security::{CreateRestrictedToken, DISABLE_MAX_PRIVILEGE, TOKEN_DUPLICATE};
    // SAFETY: Only reads the token of this process and a filtered copy of it.
    unsafe {
        let (mut token, mut copy) = (HANDLE::default(), HANDLE::default());
        let access = TOKEN_QUERY | TOKEN_DUPLICATE;
        OpenProcessToken(GetCurrentProcess(), access, &mut token).unwrap();
        CreateRestrictedToken(token, DISABLE_MAX_PRIVILEGE, None, None, None, &mut copy).unwrap();
        let (own, cut) = (rights(token).unwrap(), rights(copy).unwrap());
        CloseHandle(copy).unwrap();
        CloseHandle(token).unwrap();
        assert_eq!(own.elevation[0] != 0, elevated().unwrap());
        // Windows knows no type 0: that is what stays if the query fails.
        assert!(own.elevation[1] != 0 && cut.elevation[1] != 0);
        assert!(cut.filtered);
        assert_eq!((&cut.account, cut.high), (&own.account, own.high));
        assert_ne!(desktop(&cut, &own), Shell::Elevated);
        // No desktop at all, or a wizard without full rights: never "elevated".
        if GetShellWindow().is_invalid() || !own.high || own.filtered {
            assert_ne!(shell().unwrap(), Shell::Elevated);
        } else {
            shell().unwrap();
        }
    }
}

#[test]
fn a_token_sid_lies_in_the_buffer_of_the_caller() {
    // SAFETY: Only reads the token of this process; the buffers stay in place.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).unwrap();
        let mut user: TokenBuffer = [0; 32];
        let mut label: TokenBuffer = [0; 32];
        token_info(token, TokenUser, &mut user).unwrap();
        token_info(token, TokenIntegrityLevel, &mut label).unwrap();
        CloseHandle(token).unwrap();
        for (buf, sid) in [
            (&user, (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid),
            (
                &label,
                (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid,
            ),
        ] {
            assert!(buf.as_ptr_range().contains(&sid.0.cast_const().cast()));
        }
    }
}

#[test]
fn a_linked_or_remote_temporary_folder_is_named_as_the_cause() {
    // Not a TempDir: that one keeps its folder locked against being opened as a parent.
    let base = std::env::temp_dir().join(format!("tnd-setup-link-{:016x}", OsRng.next_u64()));
    let (real, link) = (base.join("real"), base.join("link"));
    fs::create_dir_all(&real).unwrap();
    assert!(Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .args([&link, &real])
        .output()
        .unwrap()
        .status
        .success());
    let create = |root: &Path| -> Box<dyn Error> {
        TempDir::create(root.to_owned(), "test", false)
            .err()
            .unwrap()
            .into()
    };
    assert!(is_folder_error(create(&link).as_ref()));
    assert!(is_folder_error(create(&link.join("below")).as_ref()));
    assert!(is_folder_error(
        create(Path::new(r"\\server\share\temp")).as_ref()
    ));
    // Anything else keeps the general text.
    assert!(!is_folder_error(create(&real.join("missing")).as_ref()));
    let other: Box<dyn Error> = "Program Files unavailable".into();
    assert!(!is_folder_error(other.as_ref()));
    fs::remove_dir(&link).unwrap();
    fs::remove_dir_all(&base).unwrap();

    let texts = ["ko", "en", "zh", "ja"].map(|l| folder_text(l, &link));
    for (i, text) in texts.iter().enumerate() {
        assert!(text.contains("TEMP") && text.ends_with(&link.display().to_string()));
        assert!(!texts[..i].contains(text));
    }
}

#[test]
fn webview_profile_cleanup_and_isolation() {
    let one = TempDir::webview().unwrap();
    let two = TempDir::webview().unwrap();
    assert_eq!(one.path().parent().unwrap(), std::env::temp_dir());
    let path = one.path().to_owned();
    assert_ne!(path, two.path());
    fs::create_dir(path.join("profile")).unwrap();
    fs::write(path.join("profile").join("data"), b"preview").unwrap();
    drop(one);
    assert!(!path.exists());
    assert!(two.path().is_dir());
}

#[test]
fn system_temp_and_local_ancestors_only() {
    assert_eq!(
        system_temp().unwrap(),
        folder(&FOLDERID_Windows).unwrap().join("Temp")
    );
    for path in [
        r"relative",
        r"C:temp",
        r"\\remote\temp",
        r"\\?\C:\Temp",
        r"C:\..\Temp",
    ] {
        assert!(PinnedDir::ancestors(Path::new(path)).is_err());
    }
    if !elevated().unwrap() {
        assert!(
            matches!(TempDir::staging(), Err(e) if e.kind() == io::ErrorKind::PermissionDenied)
        );
    }
    // Legacy Windows user profiles have an existing junction at this path.
    if let Some(home) = std::env::var_os("USERPROFILE") {
        let link = PathBuf::from(home).join("Application Data");
        if fs::symlink_metadata(&link)
            .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
        {
            assert!(PinnedDir::ancestors(&link).is_err());
        }
    }
}

#[test]
fn staged_payload_stays_locked_and_is_removed_by_identity() {
    let mut dir = TempDir::webview().unwrap();
    let root = dir.path().to_owned();
    let path = dir.payload_path();
    drop(dir.create_payload().unwrap());
    let image = dir.lock_payload().unwrap();
    let launch_guard = dir.lock_payload().unwrap();
    assert!(OpenOptions::new().write(true).open(&path).is_err());
    assert!(fs::remove_file(&path).is_err());
    assert!(fs::rename(&root, root.with_extension("other")).is_err());
    drop((image, launch_guard, dir));
    assert!(gone(&root));
}

/// A deleted folder keeps its name until every program has closed it. A folder
/// that was never deleted still fails the test.
#[cfg(test)]
fn gone(path: &Path) -> bool {
    (0..100).any(|_| {
        let gone = !path.exists();
        if !gone {
            thread::sleep(Duration::from_millis(20));
        }
        gone
    })
}

#[test]
fn a_payload_that_is_open_elsewhere_for_a_moment_leaves_no_folder() {
    let mut dir = TempDir::webview().unwrap();
    let root = dir.path().to_owned();
    drop(dir.create_payload().unwrap());
    let other = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .open(dir.payload_path())
        .unwrap();
    let holder = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        drop(other);
    });
    drop(dir);
    holder.join().unwrap();
    assert!(gone(&root));
}

#[test]
fn payload_replacement_stops_launch_and_cleanup_independently() {
    for check_launch in [true, false] {
        let mut dir = TempDir::webview().unwrap();
        let root = dir.path().to_owned();
        let original = root.join("original");
        let path = dir.payload_path();
        drop(dir.create_payload().unwrap());
        fs::rename(&path, &original).unwrap();
        fs::write(&path, []).unwrap();
        if check_launch {
            assert_eq!(
                dir.lock_payload().unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        drop(dir);
        assert!(path.exists() && original.exists());
        fs::remove_file(&path).unwrap();
        fs::remove_file(&original).unwrap();
        fs::remove_dir(&root).unwrap();
    }
}

#[test]
fn changed_ancestor_or_profile_id_disarms_recursive_cleanup() {
    for parent in [true, false] {
        let mut dir = TempDir::webview().unwrap();
        let root = dir.path().to_owned();
        let marker = root.join("data");
        fs::write(&marker, b"keep").unwrap();
        let pin = if parent {
            dir.ancestors.last_mut().unwrap()
        } else {
            &mut dir.dir
        };
        pin.id.id[0] ^= 1;
        assert!(dir.check_dirs().is_err());
        drop(dir);
        assert_eq!(fs::read(&marker).unwrap(), b"keep");
        fs::remove_file(marker).unwrap();
        fs::remove_dir(root).unwrap();
    }
}

#[test]
fn staged_directory_works_as_process_working_directory() {
    const EXPECTED: &str = "TND_TEST_EXPECTED_WORKING_DIR";
    if let Some(expected) = std::env::var_os(EXPECTED) {
        assert_eq!(std::env::current_dir().unwrap(), PathBuf::from(expected));
        return;
    }
    let dir = TempDir::webview().unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "platform::staged_directory_works_as_process_working_directory",
        ])
        .current_dir(dir.path())
        .env(EXPECTED, dir.path())
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stdout)
    );
}

#[test]
fn language_uses_primary_langid() {
    for (id, code) in [
        (0x0412, "ko"),
        (0x0409, "en"),
        (0x0804, "zh"),
        (0x0404, "zh"),
        (0x0411, "ja"),
        (0x0407, "en"),
    ] {
        assert_eq!(language(id), code);
    }
}
