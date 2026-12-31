//! Bind to one eligible top-level application window, never to a title or a cursor hit.
use super::{authority::Owner, geometry::Placement, watch::Watch, Result, WindowMoveError::*};
use std::cell::Cell;
use windows::Win32::{
    Foundation::{
        GetLastError, SetLastError, ERROR_SUCCESS, ERROR_TIMEOUT, HWND, LPARAM, RECT, WPARAM,
    },
    Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED},
    UI::Input::KeyboardAndMouse::IsWindowEnabled,
    UI::WindowsAndMessaging::{
        GetAncestor, GetClassNameW, GetClientRect, GetDesktopWindow, GetForegroundWindow,
        GetGUIThreadInfo, GetShellWindow, GetSystemMetrics, GetWindow, GetWindowDisplayAffinity,
        GetWindowLongW, GetWindowTextW, GetWindowThreadProcessId, IsHungAppWindow, IsIconic,
        IsWindowVisible, SendMessageTimeoutW, GA_ROOT, GA_ROOTOWNER, GUITHREADINFO, GUI_INMENUMODE,
        GUI_INMOVESIZE, GUI_POPUPMENUMODE, GUI_SYSTEMMENUMODE, GWL_EXSTYLE, GWL_STYLE, GW_OWNER,
        SMTO_ABORTIFHUNG, SMTO_BLOCK, SMTO_ERRORONEXIT, SM_CXSMICON, SM_CYSMICON, WDA_NONE,
        WM_NULL, WS_CHILD, WS_DISABLED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
        WS_VISIBLE,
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
        && extended & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT).0 == 0
}

fn excluded_class(class: &[u16]) -> bool {
    [
        "#32768", // System menu
        "ComboLBox",
        "tooltips_class32",
        "SysShadow",
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
        "Progman",
        "WorkerW",
        "Windows.UI.Core.CoreWindow",
    ]
    .iter()
    .any(|name| {
        name.len() == class.len()
            && name
                .bytes()
                .zip(class)
                .all(|(a, &b)| u8::try_from(b).is_ok_and(|b| a.eq_ignore_ascii_case(&b)))
    })
}

fn application_frame(hwnd: HWND) -> Result<()> {
    let mut class = [0u16; 256];
    // SAFETY: Read the window class, never the owner's title or content.
    unsafe {
        let n = GetClassNameW(hwnd, &mut class);
        if n <= 0
            || hwnd == GetDesktopWindow()
            || hwnd == GetShellWindow()
            || excluded_class(&class[..n as usize])
        {
            return Err(NoWindow);
        }
    }
    Ok(())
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
        tracing::info!("Window move blocked: capture restriction");
        Err(Protected)
    } else if cloaked != 0 {
        Err(NoWindow)
    } else {
        Ok(())
    }
}

// A modal dialog can disable its owner. Snapshot each link's state so a
// modality change invalidates the selection without ever targeting the owner.
#[derive(Default, PartialEq, Eq)]
struct FrameOwners {
    handles: [HWND; 8],
    disabled_mask: u8,
}

fn frame_owners(hwnd: HWND, pid: u32) -> Result<FrameOwners> {
    // SAFETY: Read-only queries. GA_ROOT excludes child controls, whereas
    // GA_ROOTOWNER also walks the ownership chain of independent windows.
    unsafe {
        if GetAncestor(hwnd, GA_ROOT) != hwnd {
            return Err(NoWindow);
        }
        let root = GetAncestor(hwnd, GA_ROOTOWNER);
        let mut owners = FrameOwners::default();
        if root == hwnd {
            return Ok(owners);
        }
        if root.is_invalid() {
            return Err(Changed);
        }
        let mut parent = hwnd;
        // Reject cycles and deep transient chains without allocating on each poll.
        for index in 0..owners.handles.len() {
            let owner = GetWindow(parent, GW_OWNER).map_err(|_| Changed)?;
            if owner == hwnd
                || owners.handles[..index].contains(&owner)
                || Identity::read(owner)?.pid != pid
            {
                return Err(NoWindow);
            }
            application_frame(owner)?;
            unprotected(owner)?;
            owners.handles[index] = owner;
            if !IsWindowEnabled(owner).as_bool() {
                owners.disabled_mask |= 1 << index;
            }
            if owner == root {
                return Ok(owners);
            }
            parent = owner;
        }
        Err(NoWindow)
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
    owners: FrameOwners,
    owner: Owner,
    watch: Watch,
    /// Where our own move has put the window, and how far it may be from there.
    settled: Cell<Option<(Placement, i32)>>,
    #[cfg(test)]
    private_desktop: bool,
}

/// An app may adjust its window a little after our move, and Windows may report the move
/// itself late. Undo accepts such a position, so it must not end the selection either.
fn in_place(settled: Option<(Placement, i32)>, now: impl FnOnce() -> Result<Placement>) -> bool {
    settled.is_some_and(|(at, tolerance)| now().is_ok_and(|now| now.matches(at, tolerance)))
}

impl Candidate {
    pub(super) fn current() -> Result<Self> {
        // SAFETY: The OS owns this handle. Never acquire focus or attach input queues.
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.is_invalid() {
            return Err(NoWindow);
        }
        let candidate = Self::bind(hwnd)?;
        candidate.check(true)?;
        Ok(candidate)
    }

    fn bind(hwnd: HWND) -> Result<Self> {
        let identity = Identity::read(hwnd)?;
        let watch = Watch::new(hwnd, identity.pid, identity.tid)?;
        let owner = Owner::open(identity.pid)?;
        let owners = frame_owners(hwnd, identity.pid)?;
        Ok(Self {
            hwnd,
            identity,
            owners,
            owner,
            watch,
            settled: Cell::new(None),
            #[cfg(test)]
            private_desktop: false,
        })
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

    pub(super) fn settle(&self, at: Placement, tolerance: i32) {
        self.settled.set(Some((at, tolerance)));
    }

    fn is_foreground(&self) -> bool {
        #[cfg(test)]
        if self.private_desktop {
            // An isolated desktop cannot own the interactive foreground. Query
            // the active HWND of its one GUI queue without switching desktops.
            let mut gui = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            // SAFETY: Query the verified test thread into an initialized structure.
            return unsafe { GetGUIThreadInfo(self.identity.tid, &mut gui) }.is_ok()
                && gui.hwndActive == self.hwnd;
        }
        // SAFETY: Query only. A different foreground window never becomes the target.
        unsafe { GetForegroundWindow() == self.hwnd }
    }

    pub(super) fn poll(&self, moving: bool, require_foreground: bool) -> Result<()> {
        self.watch
            .poll(|| moving || in_place(self.settled.get(), || Placement::read(self.hwnd)))?;
        if Identity::read(self.hwnd)? != self.identity
            || frame_owners(self.hwnd, self.identity.pid)? != self.owners
            || ((require_foreground || self.owners.disabled_mask != 0) && !self.is_foreground())
        {
            return Err(Changed);
        }
        Ok(())
    }

    pub(super) fn check(&self, require_foreground: bool) -> Result<()> {
        if self.responsive(false, require_foreground)? {
            Ok(())
        } else {
            Err(Unavailable)
        }
    }

    // Only a timeout of the read-only probe is transient during placement.
    // Destruction, interactive moves, loss of authority or a hung app are final.
    pub(super) fn responsive(&self, moving: bool, require_foreground: bool) -> Result<bool> {
        self.poll(moving, require_foreground)?;
        self.owner.check()?;
        let hwnd = self.hwnd;
        self.validate_frame()?;
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: Read-only queries on borrowed window handles. Do not probe the
        // responsiveness of a process until the interactive-user checks have passed.
        let responded = unsafe {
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
            if IsHungAppWindow(hwnd).as_bool() {
                return Err(Unavailable);
            }
            SetLastError(ERROR_SUCCESS);
            let responded = SendMessageTimeoutW(
                hwnd,
                WM_NULL,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_BLOCK | SMTO_ERRORONEXIT,
                100,
                None,
            )
            .0 != 0;
            if !responded && GetLastError() != ERROR_TIMEOUT {
                return Err(Unavailable);
            }
            responded
        };
        self.before_write(moving, require_foreground)?;
        Ok(responded)
    }

    fn validate_frame(&self) -> Result<()> {
        let hwnd = self.hwnd;
        // SAFETY: Only the selected HWND is queried. In particular, do not
        // substitute the parent frame of a menu, tool or inactive child.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
                || !allowed_styles(
                    GetWindowLongW(hwnd, GWL_STYLE) as u32,
                    GetWindowLongW(hwnd, GWL_EXSTYLE) as u32,
                )
            {
                return Err(NoWindow);
            }
            // Visible helper popups can be just a pixel. A separate app
            // window needs room for at least one small system icon.
            if !self.owners.handles[0].is_invalid() {
                let mut client = RECT::default();
                GetClientRect(hwnd, &mut client).map_err(|_| Changed)?;
                if client.right < GetSystemMetrics(SM_CXSMICON)
                    || client.bottom < GetSystemMetrics(SM_CYSMICON)
                {
                    return Err(NoWindow);
                }
            }
        }
        application_frame(hwnd)?;
        unprotected(hwnd)
    }

    pub(super) fn before_write(&self, moving: bool, require_foreground: bool) -> Result<()> {
        // Ownership, modality and protection can change while the owner
        // repaints or Windows resolves the destination monitor.
        self.validate_frame()?;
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
            watch.poll(|| true).unwrap();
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
        while watch.poll(|| false).is_ok() && std::time::Instant::now() < stop {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(watch.poll(|| false), Err(Changed));
    }

    #[test]
    fn a_small_adjustment_or_a_late_report_of_our_move_keeps_undo() {
        use windows::Win32::Foundation::RECT;
        let at = |left, right| Placement {
            rect: RECT {
                left,
                top: 40,
                right,
                bottom: 840,
            },
            restore: None,
        };
        let settled = Some((at(1920, 3120), 2));
        for now in [at(1920, 3120), at(1921, 3122)] {
            assert!(in_place(settled, || Ok(now)));
        }
        for now in [at(1923, 3123), at(1920, 3000), at(0, 1200)] {
            assert!(!in_place(settled, || Ok(now)));
        }
        // Nor may the selection move before our own move, or be minimized or closed after it.
        assert!(!in_place(None, || Ok(at(1920, 3120))));
        assert!(!in_place(settled, || Err(Changed)));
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
        for flag in [WS_EX_TOOLWINDOW, WS_EX_NOACTIVATE, WS_EX_TRANSPARENT] {
            assert!(!allowed_styles((WS_VISIBLE | WS_CAPTION).0, flag.0));
        }
        assert!(allowed_styles(WS_VISIBLE.0, 0));
        assert!(!allowed_styles(0, 0));
        let excluded = |name: &str| excluded_class(&name.encode_utf16().collect::<Vec<_>>());
        for class in [
            "Shell_SecondaryTrayWnd",
            "WorkerW",
            "#32768",
            "ComboLBox",
            "TOOLTIPS_CLASS32",
            "SysShadow",
        ] {
            assert!(excluded(class));
        }
        assert!(!excluded("CabinetWClass"));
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
