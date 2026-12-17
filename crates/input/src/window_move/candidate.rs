//! Bind to one eligible top-level application window, never to a title or a cursor hit.
use super::{authority::Owner, watch::Watch, Result, WindowMoveError::*};
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED},
    UI::WindowsAndMessaging::{
        GetAncestor, GetClassNameW, GetDesktopWindow, GetForegroundWindow, GetGUIThreadInfo,
        GetShellWindow, GetWindowDisplayAffinity, GetWindowLongW, GetWindowTextW,
        GetWindowThreadProcessId, IsHungAppWindow, IsIconic, IsWindowVisible, SendMessageTimeoutW,
        GA_ROOTOWNER, GUITHREADINFO, GUI_INMENUMODE, GUI_INMOVESIZE, GUI_POPUPMENUMODE,
        GUI_SYSTEMMENUMODE, GWL_EXSTYLE, GWL_STYLE, SMTO_ABORTIFHUNG, SMTO_BLOCK, SMTO_ERRORONEXIT,
        WDA_NONE, WM_NULL, WS_CHILD, WS_DISABLED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_VISIBLE,
    },
};

#[derive(PartialEq, Eq)]
struct Identity {
    pid: u32,
    tid: u32,
}

impl Identity {
    fn read(hwnd: HWND) -> Result<Self> {
        let mut pid = 0;
        // SAFETY: HWND is borrowed. Invalid/destroyed windows return no owner.
        let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == 0 || tid == 0 {
            return Err(Changed);
        }
        Ok(Self { pid, tid })
    }
}

fn allowed_styles(style: u32, extended: u32) -> bool {
    // Frameless top-level applications need not have a standard Windows caption,
    // resize frame or system menu. Parent, ownership and foreground checks remain.
    style & WS_VISIBLE.0 != 0
        && style & (WS_CHILD | WS_DISABLED).0 == 0
        && extended & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE).0 == 0
}

fn shell_class(class: &str) -> bool {
    [
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
        "Progman",
        "WorkerW",
        "Windows.UI.Core.CoreWindow",
    ]
    .iter()
    .any(|name| name.eq_ignore_ascii_case(class))
}

fn unprotected(hwnd: HWND) -> Result<()> {
    let mut affinity = u32::MAX;
    let mut cloaked = 1u32;
    // SAFETY: Both queries write a single DWORD. Fail closed if either is unavailable.
    unsafe {
        GetWindowDisplayAffinity(hwnd, &mut affinity).map_err(|_| Failed)?;
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            size_of_val(&cloaked) as u32,
        )
        .map_err(|_| Failed)?;
    }
    if affinity != WDA_NONE.0 {
        Err(Protected)
    } else if cloaked != 0 {
        Err(NoWindow)
    } else {
        Ok(())
    }
}

fn sanitized(text: &[u16]) -> String {
    String::from_utf16_lossy(text)
        .chars()
        .filter(|c| !matches!(c, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'))
        .map(|c| if c.is_control() || matches!(c,'\u{2028}' | '\u{2029}') { ' ' } else { c })
        .take(256)
        .collect::<String>().trim().to_owned()
}

pub(super) struct Candidate {
    pub(super) hwnd: HWND,
    identity: Identity,
    owner: Owner,
    watch: Watch,
}

impl Candidate {
    pub(super) fn current() -> Result<Self> {
        // SAFETY: The OS owns this handle. Never acquire focus or attach input queues.
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.is_invalid() {
            return Err(NoWindow);
        }
        let identity = Identity::read(hwnd)?;
        let watch = Watch::new(hwnd, identity.pid, identity.tid)?;
        let owner = Owner::open(identity.pid)?;
        let candidate = Self {
            hwnd,
            identity,
            owner,
            watch,
        };
        candidate.check(true)?;
        Ok(candidate)
    }

    pub(super) fn title(&self) -> String {
        // GetWindowTextW sends synchronous WM_GETTEXT within our process. Avoid
        // blocking the placement worker or re-entering the GUI host's event loop.
        if self.identity.pid == std::process::id() {
            return "TailnetDesk".to_owned();
        }
        let mut title = [0u16; 513];
        // SAFETY: Only a different, authorized process's top-level caption is queried.
        let n = unsafe { GetWindowTextW(self.hwnd, &mut title) }.max(0) as usize;
        sanitized(&title[..n])
    }

    pub(super) fn poll(&self, moving: bool, require_foreground: bool) -> Result<()> {
        self.watch.poll(moving)?;
        if Identity::read(self.hwnd)? != self.identity
            // SAFETY: Query only. A different foreground window never becomes the target.
            || (require_foreground && unsafe { GetForegroundWindow() } != self.hwnd)
        {
            return Err(Changed);
        }
        Ok(())
    }

    pub(super) fn check(&self, require_foreground: bool) -> Result<()> {
        self.validate(false, require_foreground)
    }

    // WinEvent can deliver our own location change after GetWindowRect has
    // already observed the new frame. Keep destruction and manual moves fatal.
    pub(super) fn validate(&self, moving: bool, require_foreground: bool) -> Result<()> {
        self.poll(moving, require_foreground)?;
        self.owner.check()?;
        let hwnd = self.hwnd;
        let mut class = [0u16; 256];
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: Read-only queries on borrowed window handles. Do not probe the
        // responsiveness of a process until the interactive-user checks have passed.
        unsafe {
            if hwnd == GetDesktopWindow()
                || hwnd == GetShellWindow()
                || GetAncestor(hwnd, GA_ROOTOWNER) != hwnd
                || !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
                || !allowed_styles(
                    GetWindowLongW(hwnd, GWL_STYLE) as u32,
                    GetWindowLongW(hwnd, GWL_EXSTYLE) as u32,
                )
            {
                return Err(NoWindow);
            }
            let n = GetClassNameW(hwnd, &mut class);
            if n <= 0 || shell_class(&String::from_utf16_lossy(&class[..n as usize])) {
                return Err(NoWindow);
            }
            unprotected(hwnd)?;
            GetGUIThreadInfo(self.identity.tid, &mut gui).map_err(|_| Failed)?;
            if (gui.flags
                & (GUI_INMOVESIZE | GUI_INMENUMODE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE))
                .0
                != 0
                || !gui.hwndCapture.is_invalid()
                || !gui.hwndMoveSize.is_invalid()
            {
                return Err(Changed);
            }
            if IsHungAppWindow(hwnd).as_bool()
                || SendMessageTimeoutW(
                    hwnd,
                    WM_NULL,
                    WPARAM(0),
                    LPARAM(0),
                    SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
                    100,
                    None,
                )
                .0 == 0
            {
                return Err(Unavailable);
            }
        }
        self.before_write(moving, require_foreground)
    }

    pub(super) fn before_write(&self, moving: bool, require_foreground: bool) -> Result<()> {
        // Both a responsiveness probe and monitor resolution can take time. Repeat
        // the privacy, lifetime and foreground checks after either operation.
        unprotected(self.hwnd)?;
        self.poll(moving, require_foreground)
    }
}

#[cfg(test)]
mod desktop;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires the interactive Windows console and DWM; uses only a never-shown test window"]
    fn isolated_hidden_frame_placement_and_protection() {
        verify_hidden_frame(false);
        verify_hidden_frame(true);
    }

    fn verify_hidden_frame(maximized: bool) {
        use super::super::{
            geometry::{connected_screens, Placement, Screen},
            position, Desktop, Location,
        };
        use windows::{
            core::w,
            Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE,
                WDA_MONITOR, WS_MAXIMIZE, WS_OVERLAPPEDWINDOW,
            },
        };

        struct Hidden(HWND);
        impl Drop for Hidden {
            fn drop(&mut self) {
                // SAFETY: Only the owning test thread ever destroys this window.
                let _ = unsafe { DestroyWindow(self.0) };
            }
        }

        let _desktop = Desktop;
        crate::scope::attach_placement_thread().unwrap();
        let _dpi = crate::win32::physical_dpi().unwrap();
        // SAFETY: The built-in STATIC control needs no user data. It is created
        // without WS_VISIBLE and can neither activate nor receive user input.
        let frame = Hidden(unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("test"),
                if maximized {
                    WS_OVERLAPPEDWINDOW | WS_MAXIMIZE
                } else {
                    WS_OVERLAPPEDWINDOW
                },
                10,
                10,
                420,
                320,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        });
        let hwnd = frame.0;
        let identity = Identity::read(hwnd).unwrap();
        assert_eq!(identity.pid, std::process::id());
        let owner = Owner::open(identity.pid).unwrap();
        // SAFETY: Read only our own token. An elevated test runner still has
        // to fail the same integrity check imposed on other applications.
        let token = crate::scope::process_token(unsafe {
            windows::Win32::System::Threading::GetCurrentProcess()
        })
        .unwrap();
        let elevated = crate::scope::token_elevated(token.0).unwrap();
        assert_eq!(
            owner.check(),
            if elevated { Err(Protected) } else { Ok(()) }
        );
        let watch = Watch::new(hwnd, identity.pid, identity.tid).unwrap();
        let before = Placement::read(hwnd).unwrap();
        assert_eq!(before.restore.is_some(), maximized);
        let screens = connected_screens();
        let location = Location::capture(&screens, hwnd).unwrap();
        let source = location.screen;
        assert!(source.contains(hwnd));
        let mut count = 0;
        for monitor in &screens {
            let dest = Screen::resolve(monitor).unwrap();
            if dest == source && screens.len() > 1 {
                continue;
            }
            let mut target = before.mapped(source, dest).unwrap().rect;
            if dest == source && !maximized {
                target.left += 35;
                target.right += 35;
            }
            position(hwnd, target).unwrap();
            let actual = Placement::read(hwnd).unwrap();
            assert_eq!(actual.rect, target);
            assert_eq!(actual.restore.is_some(), maximized);
            assert!(dest.contains(hwnd));
            assert!(dest.fits(actual));
            assert_eq!(
                Location::capture(&screens, hwnd).unwrap().display.id,
                monitor.id
            );
            if dest != source {
                assert!(matches!(
                    Location::capture(std::slice::from_ref(&location.display), hwnd),
                    Err(WrongMonitor)
                ));
            }
            position(hwnd, before.rect).unwrap();
            assert_eq!(Placement::read(hwnd).unwrap().rect, before.rect);
            assert_eq!(Placement::read(hwnd).unwrap().restore.is_some(), maximized);
            assert!(source.contains(hwnd));
            assert_eq!(
                Location::capture(&screens, hwnd).unwrap().display.id,
                location.display.id
            );
            watch.poll(true).unwrap();
            count += 1;
        }
        assert!(count > 0);
        eprintln!(
            "Verified {count} hidden-window round trips on {} displays (maximized={maximized})",
            screens.len()
        );
        unprotected(hwnd).unwrap();
        // SAFETY: Display affinity changes apply solely to the never-shown test frame.
        unsafe {
            for affinity in [WDA_MONITOR, WDA_EXCLUDEFROMCAPTURE] {
                SetWindowDisplayAffinity(hwnd, affinity).unwrap();
                assert_eq!(unprotected(hwnd), Err(Protected));
            }
            SetWindowDisplayAffinity(hwnd, WDA_NONE).unwrap();
            assert!(!IsWindowVisible(hwnd).as_bool());
        }
        drop(frame);
        assert!(matches!(Identity::read(hwnd), Err(Changed)));
        let stop = std::time::Instant::now() + std::time::Duration::from_millis(500);
        while watch.poll(false).is_ok() && std::time::Instant::now() < stop {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(watch.poll(false), Err(Changed));
    }

    #[test]
    fn plain_application_frames_only() {
        use windows::Win32::UI::WindowsAndMessaging::{WS_CAPTION, WS_POPUP, WS_THICKFRAME};
        assert!(allowed_styles((WS_VISIBLE | WS_CAPTION).0, 0));
        assert!(allowed_styles((WS_VISIBLE | WS_THICKFRAME).0, 0));
        assert!(allowed_styles((WS_VISIBLE | WS_POPUP).0, 0));
        for flag in [WS_CHILD, WS_DISABLED] {
            assert!(!allowed_styles((WS_VISIBLE | WS_CAPTION | flag).0, 0));
        }
        for flag in [WS_EX_TOOLWINDOW, WS_EX_NOACTIVATE] {
            assert!(!allowed_styles((WS_VISIBLE | WS_CAPTION).0, flag.0));
        }
        assert!(allowed_styles(WS_VISIBLE.0, 0));
        assert!(!allowed_styles(0, 0));
        assert!(shell_class("Shell_SecondaryTrayWnd"));
        assert!(shell_class("WorkerW"));
        assert!(!shell_class("CabinetWClass"));
    }

    #[test]
    fn titles_are_bounded_single_line_and_strip_direction_overrides() {
        let title = "  문서\r\n이름\u{202e}.txt\u{2067}\u{200b} "
            .encode_utf16()
            .collect::<Vec<_>>();
        assert_eq!(sanitized(&title), "문서  이름.txt");
        let title = "🔒".repeat(300).encode_utf16().collect::<Vec<_>>();
        assert_eq!(sanitized(&title), "🔒".repeat(256));
        assert!(sanitized(&[0, 1, 2]).is_empty());
    }
}
