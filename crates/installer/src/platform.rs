use rand::{rngs::OsRng, RngCore};
use std::{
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
        Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL, HWND},
        Globalization::GetUserDefaultUILanguage,
        Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND},
        Security::{
            GetTokenInformation, IsWellKnownSid, TokenElevation, TokenIntegrityLevel,
            WinMediumLabelSid, SECURITY_ATTRIBUTES, TOKEN_ELEVATION, TOKEN_MANDATORY_LABEL,
            TOKEN_QUERY,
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

// Only these APIs are outside the workspace windows feature set.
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
        // after the controller closes. Return immediately once cleanup succeeds.
        for _ in 0..150 {
            if self.check_dirs().is_err() {
                return;
            }
            if self.payload.is_some() {
                // Payload staging never needs recursive deletion. Delete only
                // the original image and the empty directory, both by handle.
                let Ok(file) = self.checked_payload(true) else {
                    return;
                };
                if delete_by_handle(&file).is_ok() {
                    drop(file);
                    let _ = delete_by_handle(&self.dir.handle);
                }
                return;
            }
            match self
                .remove_profile_contents()
                .and_then(|_| delete_by_handle(&self.dir.handle))
            {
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

fn medium_shell() -> windows::core::Result<bool> {
    // SAFETY: Only query the interactive shell. Close both handles even on
    // query failure. The aligned buffer owns the SID for the duration of use.
    unsafe {
        let mut pid = 0;
        let hwnd = GetShellWindow();
        if hwnd.is_invalid() || GetWindowThreadProcessId(hwnd, Some(&mut pid)) == 0 || pid == 0 {
            return Ok(false);
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
        let mut token = HANDLE::default();
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token);
        let _ = CloseHandle(process);
        opened?;
        let mut buf = [0u64; 32];
        let mut len = 0;
        let result = GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buf.as_mut_ptr().cast()),
            size_of_val(&buf) as u32,
            &mut len,
        );
        let _ = CloseHandle(token);
        result?;
        let label = &*buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
        Ok(IsWellKnownSid(label.Label.Sid, WinMediumLabelSid).as_bool())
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
    match elevated() {
        Ok(false) => return Command::new(app).current_dir(dir).spawn().is_ok(),
        Ok(true) if medium_shell().unwrap_or(false) => {}
        _ => return false,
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

pub fn unavailable() {
    let text = match system_language() {
        "ko" => "설치 화면을 열 수 없습니다. WebView2 런타임과 임시 폴더 권한을 확인하세요.",
        "zh" => "无法打开安装窗口。请检查 WebView2 运行时和临时文件夹权限。",
        "ja" => {
            "セットアップを開けません。WebView2 ランタイムと一時フォルダーの権限をご確認ください。"
        }
        _ => "Cannot open setup. Check the WebView2 Runtime and temporary folder permissions.",
    };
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
    assert!(!root.exists());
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
