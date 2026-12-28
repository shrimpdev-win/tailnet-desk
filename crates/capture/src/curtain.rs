//! Local privacy windows. All HWNDs stay on the thread that created them.
use crate::gdi::require_default;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};
use tailnet_desk_protocol::MonitorInfo;
use windows::{
    core::{w, PCWSTR},
    Wdk::System::SystemServices::RtlGetVersion,
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM},
        Globalization::GetUserDefaultUILanguage,
        Graphics::Gdi::*,
        System::{LibraryLoader::GetModuleHandleW, SystemInformation::OSVERSIONINFOW},
        UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CurtainError {
    #[error("unsupportedOs")]
    UnsupportedOs,
    #[error("secureDesktop")]
    SecureDesktop,
    #[error("applyFailed")]
    ApplyFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurtainDismissal {
    LocalEscape,
    SecureDesktop,
    ApplyFailed,
}

type Result<T> = std::result::Result<T, CurtainError>;
type DesktopCheck = Arc<dyn Fn() -> bool + Send + Sync>;
type Update = (Vec<MonitorInfo>, mpsc::Sender<Result<()>>);

/// Synchronizes cross-thread `PostMessageW(ctrl.hwnd(), WM_APP, ...)` against
/// controller destruction so `wake()` never posts to a destroyed or recycled HWND.
#[derive(Clone, Default)]
struct ControlHandle(Arc<Mutex<Option<isize>>>);

impl ControlHandle {
    fn set(&self, hwnd: HWND) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(hwnd.0 as isize);
    }

    fn clear(&self) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    fn wake(&self) {
        let guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(raw) = *guard {
            // SAFETY: Holding `self.0` serializes `PostMessageW` before
            // `Controller::drop` clears the handle and calls `DestroyWindow`.
            // `PostMessageW` posts asynchronously to the controller HWND queue
            // without running WndProc or blocking, and unlike `PostThreadMessageW`
            // is not dropped during Win32 modal/DWM transitions.
            unsafe {
                let _ = PostMessageW(HWND(raw as *mut _), WM_APP, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// Tells the windows of one cover to close. It exists before they do, so that they are not
/// shown at all if the cover is cancelled first. Nothing here waits.
#[derive(Clone, Default)]
pub struct CloseRequest {
    marked: Arc<AtomicBool>,
    ctrl: ControlHandle,
}

impl CloseRequest {
    /// Only sets the mark, which is looked at before the windows are shown and on each `wake`.
    pub fn mark(&self) {
        self.marked.store(true, Ordering::Release);
    }

    pub fn is_marked(&self) -> bool {
        self.marked.load(Ordering::Acquire)
    }

    /// Has the windows look at the mark now, if there are any.
    pub fn wake(&self) {
        self.ctrl.wake();
    }
}

/// How long a new cover waits for the windows of the one before to close.
const OLD_WINDOWS: Duration = Duration::from_secs(2);

struct Worker {
    close: CloseRequest,
    updates: mpsc::Sender<Update>,
    handle: thread::JoinHandle<()>,
}

/// The owner can wrap this guard in a Mutex. Callbacks should post a notification
/// without waiting on that mutex. The thread of a disabled guard ends by itself.
pub struct HostPrivacyCurtain {
    worker: Option<Worker>,
    active: Arc<AtomicBool>,
    check: DesktopCheck,
}

impl Default for HostPrivacyCurtain {
    fn default() -> Self {
        Self::new()
    }
}

impl HostPrivacyCurtain {
    pub fn new() -> Self {
        Self::with_desktop_check(|| true)
    }

    /// Additional host policy, always ANDed with the local WinSta0/Default check.
    pub fn with_desktop_check(check: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            worker: None,
            active: Arc::default(),
            check: Arc::new(check),
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// Lock-free handle mirroring [`Self::is_active`] for snapshot/summary readers
    /// that must never wait on Win32 curtain window creation or teardown.
    pub fn active_flag(&self) -> Arc<AtomicBool> {
        self.active.clone()
    }

    pub fn enable(
        &mut self,
        rects: &[MonitorInfo],
        on_escape: impl FnOnce() + Send + 'static,
    ) -> Result<()> {
        self.enable_with_reason(rects, CloseRequest::default(), move |why| {
            if why == CurtainDismissal::LocalEscape {
                on_escape()
            }
        })
    }

    /// Makes new windows, which `close` can take down again at any time.
    pub fn enable_with_reason(
        &mut self,
        rects: &[MonitorInfo],
        close: CloseRequest,
        on_dismiss: impl FnOnce(CurtainDismissal) + Send + 'static,
    ) -> Result<()> {
        if !self.close_old() {
            return Err(CurtainError::ApplyFailed);
        }
        let active = self.active.clone();
        let check = self.check.clone();
        let rects = rects.to_vec();
        let (updates, rx) = mpsc::channel();
        let (ready, started) = mpsc::channel();
        let closing = close.clone();
        let handle = thread::Builder::new()
            .name("td-host-curtain".into())
            .spawn(move || {
                let result = run(&rects, rx, check, active, closing, &ready);
                match result {
                    Ok(Some(why)) => on_dismiss(why),
                    Err(e) => {
                        let _ = ready.send(Err(e));
                    }
                    Ok(None) => {}
                }
            })
            .map_err(|_| CurtainError::ApplyFailed)?;
        match started.recv().unwrap_or(Err(CurtainError::ApplyFailed)) {
            Ok(()) => {
                self.worker = Some(Worker {
                    close,
                    updates,
                    handle,
                });
                Ok(())
            }
            Err(e) => {
                let _ = handle.join();
                Err(e)
            }
        }
    }

    /// Fits the windows that are up. Fails if they are gone, and never makes new ones then.
    pub fn update_monitors(&mut self, rects: &[MonitorInfo]) -> Result<()> {
        let Some(worker) = self.worker.as_ref().filter(|_| self.is_active()) else {
            return Err(CurtainError::ApplyFailed);
        };
        let (reply, rx) = mpsc::channel();
        worker
            .updates
            .send((rects.to_vec(), reply))
            .map_err(|_| CurtainError::ApplyFailed)?;
        worker.close.wake();
        let result = rx.recv().unwrap_or(Err(CurtainError::ApplyFailed));
        if result.is_err() {
            self.disable();
        }
        result
    }

    /// Asks the windows to close. Does not wait for that.
    pub fn disable(&mut self) {
        if let Some(worker) = &self.worker {
            worker.close.mark();
            worker.close.wake();
        } else {
            self.active.store(false, Ordering::Release);
        }
    }

    /// Closes the windows and waits a short time until they are gone and have said why, if
    /// they closed by themselves. `false`: they are still there.
    pub fn close_old(&mut self) -> bool {
        self.disable();
        let end = Instant::now() + OLD_WINDOWS;
        while self
            .worker
            .as_ref()
            .is_some_and(|w| !w.handle.is_finished())
        {
            if Instant::now() >= end {
                tracing::warn!("the windows of an earlier cover are still closing");
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
        self.worker = None;
        true
    }

    /// As if the windows did not close until the answer is dropped.
    #[cfg(test)]
    pub(crate) fn hang_for_test(&mut self) -> mpsc::Sender<()> {
        let (hangs, end) = mpsc::channel::<()>();
        self.worker = Some(Worker {
            close: CloseRequest::default(),
            updates: mpsc::channel().0,
            handle: thread::spawn(move || {
                let _ = end.recv();
            }),
        });
        hangs
    }
}

// Can run while the session is locked, so it does not wait either.
impl Drop for HostPrivacyCurtain {
    fn drop(&mut self) {
        self.disable();
    }
}

trait Surface: Sized {
    fn hidden(rect: &MonitorInfo) -> Result<Self>;
    fn exclude(&self) -> Result<u32>;
    fn show(&self) -> Result<()>;
    fn raise(&self) -> Result<()>;
}

struct Screens<S> {
    windows: Vec<S>,
    active: Arc<AtomicBool>,
    close: CloseRequest,
}

impl<S> Drop for Screens<S> {
    fn drop(&mut self) {
        self.windows.clear();
        self.active.store(false, Ordering::Release);
    }
}

impl<S: Surface> Screens<S> {
    fn replace(&mut self, rects: &[MonitorInfo], check: &dyn Fn() -> bool) -> Result<()> {
        let result = self.prepare(rects, check);
        if result.is_err() {
            self.windows.clear();
            self.active.store(false, Ordering::Release);
        }
        result
    }

    fn prepare(&mut self, rects: &[MonitorInfo], check: &dyn Fn() -> bool) -> Result<()> {
        if !check() {
            return Err(CurtainError::SecureDesktop);
        }
        if rects.is_empty() {
            return Err(CurtainError::ApplyFailed);
        }
        // The old set stays up during layout changes. No replacement is shown
        // until verification succeeds for every monitor.
        let mut next = Vec::with_capacity(rects.len());
        for rect in rects {
            let window = S::hidden(rect)?;
            if window.exclude()? != WDA_EXCLUDEFROMCAPTURE.0 {
                return Err(CurtainError::UnsupportedOs);
            }
            next.push(window);
        }
        if !check() {
            return Err(CurtainError::SecureDesktop);
        }
        if self.close.is_marked() {
            return Err(CurtainError::ApplyFailed);
        }
        for window in &next {
            window.show()?;
        }
        self.windows = next;
        self.active.store(true, Ordering::Release);
        Ok(())
    }

    fn tick(&mut self, check: &dyn Fn() -> bool) -> Option<CurtainDismissal> {
        let reason = if !check() {
            CurtainDismissal::SecureDesktop
        } else if self.windows.iter().any(|w| w.raise().is_err()) {
            CurtainDismissal::ApplyFailed
        } else {
            return None;
        };
        self.windows.clear();
        self.active.store(false, Ordering::Release);
        Some(reason)
    }
}

struct Window(HWND);
impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: This non-Send owner is the creating thread's only owner.
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

const CLASS: PCWSTR = w!("TailnetDesk.HostPrivacyCurtain");

/// What the cover says to somebody at this PC, and a font of every Windows that has the
/// letters. The default font of a Windows in another language does not have them.
fn status(language: u16) -> (&'static str, PCWSTR) {
    // The low ten bits of a LANGID are the primary language.
    match language & 0x3ff {
        0x12 => (
            concat!(
                "TailnetDesk 원격 제어 중 · 화면 가리기 활성화됨\n",
                "해제하려면 Ctrl+Alt+Shift+Esc 또는 Ctrl+Alt+Del을 누르세요"
            ),
            w!("Malgun Gothic"),
        ),
        0x11 => (
            concat!(
                "TailnetDesk でリモート操作中 · 画面の目隠しがオンです\n",
                "解除するには Ctrl+Alt+Shift+Esc または Ctrl+Alt+Del を押してください"
            ),
            w!("Yu Gothic UI"),
        ),
        0x04 => (
            concat!(
                "TailnetDesk 正在远程控制本机 · 显示器已遮挡\n",
                "按 Ctrl+Alt+Shift+Esc 或 Ctrl+Alt+Del 解除"
            ),
            w!("Microsoft YaHei UI"),
        ),
        _ => (
            concat!(
                "This PC is being controlled with TailnetDesk · Monitor blanked\n",
                "Press Ctrl+Alt+Shift+Esc or Ctrl+Alt+Del to lift it"
            ),
            w!("Segoe UI"),
        ),
    }
}

fn status_font(name: PCWSTR, dpi: u32) -> HFONT {
    let height = -((15 * dpi.max(96) / 96) as i32);
    let charset = u32::from(DEFAULT_CHARSET.0);
    // SAFETY: The name is a static string. The caller deletes the font.
    unsafe { CreateFontW(height, 0, 0, 0, 400, 0, 0, 0, charset, 0, 0, 0, 0, name) }
}

/// Centers the text in `rect`.
fn draw_status(dc: HDC, mut rect: RECT, language: u16, dpi: u32) {
    let (text, font) = status(language);
    let mut text: Vec<_> = text.encode_utf16().collect();
    let font = status_font(font, dpi);
    // SAFETY: The caller lends the DC. The font is taken out of it before it is deleted, and
    // without one the DC keeps its default font.
    unsafe {
        let before = (!font.is_invalid()).then(|| SelectObject(dc, font));
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(96 | (104 << 8) | (118 << 16)));
        let mut measured = rect;
        let flags = DT_CENTER | DT_NOPREFIX | DT_WORDBREAK;
        DrawTextW(dc, &mut text, &mut measured, flags | DT_CALCRECT);
        rect.top = ((rect.bottom - measured.bottom) / 2).max(0);
        DrawTextW(dc, &mut text, &mut rect, flags);
        if let Some(before) = before {
            SelectObject(dc, before);
            let _ = DeleteObject(font);
        }
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: Win32 lends this HWND for dispatch. The paint DC is paired with
    // EndPaint, and the black brush is a borrowed stock object.
    unsafe {
        match message {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let mut rect = RECT::default();
                if GetClientRect(hwnd, &mut rect).is_ok() {
                    FillRect(dc, &rect, HBRUSH(GetStockObject(BLACK_BRUSH).0));
                    draw_status(dc, rect, GetUserDefaultUILanguage(), GetDpiForWindow(hwnd));
                }
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_CLOSE => LRESULT(0),
            _ => DefWindowProcW(hwnd, message, wp, lp),
        }
    }
}

fn instance() -> Result<HINSTANCE> {
    // SAFETY: The executable module is borrowed for the process lifetime.
    unsafe { GetModuleHandleW(None) }
        .map(Into::into)
        .map_err(|_| CurtainError::ApplyFailed)
}

impl Surface for Window {
    fn hidden(rect: &MonitorInfo) -> Result<Self> {
        let width = i32::try_from(rect.width).map_err(|_| CurtainError::ApplyFailed)?;
        let height = i32::try_from(rect.height).map_err(|_| CurtainError::ApplyFailed)?;
        if width == 0 || height == 0 {
            return Err(CurtainError::ApplyFailed);
        }
        let instance = instance()?;
        static REGISTERED: OnceLock<bool> = OnceLock::new();
        // SAFETY: Class name and procedure have static lifetime, and no window
        // becomes visible at creation time.
        unsafe {
            if !REGISTERED.get_or_init(|| {
                RegisterClassW(&WNDCLASSW {
                    hInstance: instance,
                    lpfnWndProc: Some(window_proc),
                    lpszClassName: CLASS,
                    hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                    ..Default::default()
                }) != 0
            }) {
                return Err(CurtainError::ApplyFailed);
            }
            CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW,
                CLASS,
                PCWSTR::null(),
                WS_POPUP,
                rect.origin_x,
                rect.origin_y,
                width,
                height,
                None,
                None,
                instance,
                None,
            )
            .map(Self)
            .map_err(|_| CurtainError::ApplyFailed)
        }
    }

    fn exclude(&self) -> Result<u32> {
        let mut affinity = 0;
        // SAFETY: This hidden, top-level, layered HWND is owned by this thread.
        unsafe {
            SetLayeredWindowAttributes(self.0, COLORREF(0), 255, LWA_ALPHA)
                .and_then(|_| SetWindowDisplayAffinity(self.0, WDA_EXCLUDEFROMCAPTURE))
                .and_then(|_| GetWindowDisplayAffinity(self.0, &mut affinity))
                .map_err(|_| CurtainError::UnsupportedOs)?;
        }
        Ok(affinity)
    }

    fn show(&self) -> Result<()> {
        // SAFETY: Screens verifies the entire set before entering this method.
        unsafe {
            let _ = ShowWindow(self.0, SW_SHOWNOACTIVATE);
            SetWindowPos(
                self.0,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE,
            )
            .map_err(|_| CurtainError::ApplyFailed)?;
            let _ = UpdateWindow(self.0);
        }
        Ok(())
    }

    fn raise(&self) -> Result<()> {
        // SAFETY: This live HWND belongs to the message-loop thread.
        unsafe {
            SetWindowPos(
                self.0,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            )
        }
        .map_err(|_| CurtainError::ApplyFailed)
    }
}

struct Controller {
    window: Window,
    handle: ControlHandle,
}

impl Controller {
    fn new(handle: ControlHandle) -> Result<Self> {
        let mut version = OSVERSIONINFOW {
            dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        // SAFETY: The version buffer has the required size. Set DPI before
        // creating any windows. The controller is message-only.
        unsafe {
            if RtlGetVersion(&mut version).is_err()
                || version.dwBuildNumber < 19041
                || SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
                    .is_invalid()
            {
                return Err(CurtainError::UnsupportedOs);
            }
            let window = Window(
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("STATIC"),
                    PCWSTR::null(),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    None,
                    instance()?,
                    None,
                )
                .map_err(|_| CurtainError::ApplyFailed)?,
            );
            handle.set(window.0);
            let ctrl = Self { window, handle };
            RegisterHotKey(
                ctrl.hwnd(),
                1,
                MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT,
                u32::from(VK_ESCAPE.0),
            )
            .map_err(|_| CurtainError::ApplyFailed)?;
            if SetTimer(ctrl.hwnd(), 1, 500, None) == 0 {
                return Err(CurtainError::ApplyFailed);
            }
            Ok(ctrl)
        }
    }
    fn hwnd(&self) -> HWND {
        self.window.0
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        // Clear the shared HWND handle before destroying the window so
        // cross-thread `PostMessageW` calls never race with `DestroyWindow`.
        self.handle.clear();
        // SAFETY: The controller window outlives its timer and hotkey.
        unsafe {
            let _ = KillTimer(self.hwnd(), 1);
            let _ = UnregisterHotKey(self.hwnd(), 1);
        }
    }
}

fn run(
    rects: &[MonitorInfo],
    updates: mpsc::Receiver<Update>,
    policy: DesktopCheck,
    active: Arc<AtomicBool>,
    close: CloseRequest,
    ready: &mpsc::Sender<Result<()>>,
) -> Result<Option<CurtainDismissal>> {
    if close.is_marked() {
        return Err(CurtainError::ApplyFailed);
    }
    let check = || policy() && require_default().is_ok();
    if !check() {
        return Err(CurtainError::SecureDesktop);
    }
    let ctrl = Controller::new(close.ctrl.clone())?;
    let mut screens = Screens::<Window> {
        windows: vec![],
        active,
        close: close.clone(),
    };
    screens.replace(rects, &check)?;
    // SAFETY: This thread owns the queue and all windows dispatched below.
    unsafe {
        ready.send(Ok(())).map_err(|_| CurtainError::ApplyFailed)?;
        loop {
            let mut message = MSG::default();
            if GetMessageW(&mut message, None, 0, 0).0 <= 0 {
                return Ok(Some(CurtainDismissal::ApplyFailed));
            }
            match message.message {
                WM_HOTKEY if message.hwnd == ctrl.hwnd() && message.wParam.0 == 1 => {
                    return Ok(Some(CurtainDismissal::LocalEscape))
                }
                WM_TIMER if message.hwnd == ctrl.hwnd() => {
                    if let Some(why) = screens.tick(&check) {
                        return Ok(Some(why));
                    }
                }
                WM_APP if message.hwnd == ctrl.hwnd() => {}
                _ => {
                    DispatchMessageW(&message);
                }
            }
            if close.is_marked() {
                return Ok(None);
            }
            loop {
                match updates.try_recv() {
                    Ok((rects, reply)) => {
                        let result = screens.replace(&rects, &check);
                        let _ = reply.send(result);
                        if result.is_err() {
                            return Ok(None);
                        }
                    }
                    Err(mpsc::TryRecvError::Disconnected) => return Ok(None),
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        static EVENTS:RefCell<Vec<(&'static str,u32)>>=const {RefCell::new(Vec::new())};
    }

    struct Fake(u32);

    impl Fake {
        fn record(&self, op: &'static str) {
            EVENTS.with_borrow_mut(|events| events.push((op, self.0)));
        }
    }

    fn events() -> Vec<(&'static str, u32)> {
        EVENTS.take()
    }

    impl Surface for Fake {
        fn hidden(rect: &MonitorInfo) -> Result<Self> {
            let window = Self(rect.id);
            window.record("hidden");
            Ok(window)
        }
        fn exclude(&self) -> Result<u32> {
            self.record("verify");
            match self.0 {
                2 => Ok(WDA_MONITOR.0),
                3 => Err(CurtainError::UnsupportedOs),
                _ => Ok(0x11),
            }
        }
        fn show(&self) -> Result<()> {
            self.record("show");
            Ok(())
        }
        fn raise(&self) -> Result<()> {
            self.record("raise");
            Ok(())
        }
    }
    impl Drop for Fake {
        fn drop(&mut self) {
            self.record("destroy");
        }
    }

    fn monitor(id: u32) -> MonitorInfo {
        MonitorInfo {
            id,
            name: String::new(),
            origin_x: -1280,
            origin_y: 0,
            width: 1280,
            height: 720,
            is_primary: false,
            is_virtual: false,
            dpi_scale_percent: 100,
        }
    }

    #[test]
    fn the_notice_can_be_read_in_every_language() {
        let mut seen = Vec::new();
        for language in [0x412, 0x411, 0x804, 0x404, 0x409, 0x407] {
            let (text, name) = status(language);
            assert!(text.contains("Ctrl+Alt+Shift+Esc") && text.contains("Ctrl+Alt+Del"));
            seen.push(text);
            let letters: Vec<u16> = text.encode_utf16().filter(|c| *c != 10).collect();
            // SAFETY: Each object is released after its last use, and the buffers are as long
            // as the text.
            unsafe {
                let dc = CreateCompatibleDC(None);
                let font = status_font(name, 144);
                let before = SelectObject(dc, font);
                let mut face = [0; 64];
                let length = GetTextFaceW(dc, Some(&mut face)) as usize;
                // Another font means that this Windows does not have the wanted one.
                let found = face[..length.saturating_sub(1)] == *name.as_wide();
                let mut glyphs = vec![0u16; letters.len()];
                GetGlyphIndicesW(
                    dc,
                    PCWSTR(letters.as_ptr()),
                    letters.len() as i32,
                    glyphs.as_mut_ptr(),
                    GGI_MARK_NONEXISTING_GLYPHS,
                );
                SelectObject(dc, before);
                let _ = DeleteObject(font);
                let _ = DeleteDC(dc);
                assert!(!found || !glyphs.contains(&0xffff), "{text}");
            }
        }
        assert_eq!(seen[2], seen[3]);
        assert_eq!(seen[4], seen[5], "any other language gets English");
        seen.dedup();
        assert_eq!(seen.len(), 4);
    }

    #[test]
    fn partial_affinity_failure_never_shows_a_window_and_removes_old_set() {
        for bad in [2, 3] {
            let mut screens = Screens::<Fake> {
                windows: vec![],
                active: Arc::default(),
                close: CloseRequest::default(),
            };
            screens.replace(&[monitor(4)], &|| true).unwrap();
            events();
            assert_eq!(
                screens.replace(&[monitor(1), monitor(bad)], &|| true),
                Err(CurtainError::UnsupportedOs)
            );
            assert!(!screens.active.load(Ordering::Acquire));
            let log = events();
            assert!(log.iter().all(|(action, _)| *action != "show"));
            for id in [1, bad, 4] {
                assert!(log.contains(&("destroy", id)));
            }
        }
    }

    #[test]
    fn verify_all_before_show_refresh_and_dismiss_on_desktop_loss() {
        let active = Arc::new(AtomicBool::new(false));
        let mut screens = Screens::<Fake> {
            windows: vec![],
            active: active.clone(),
            close: CloseRequest::default(),
        };
        screens
            .replace(&[monitor(0), monitor(1)], &|| true)
            .unwrap();
        assert!(active.load(Ordering::Acquire));
        assert_eq!(screens.tick(&|| true), None);
        assert_eq!(
            events(),
            [
                ("hidden", 0),
                ("verify", 0),
                ("hidden", 1),
                ("verify", 1),
                ("show", 0),
                ("show", 1),
                ("raise", 0),
                ("raise", 1)
            ]
        );
        assert_eq!(
            screens.tick(&|| false),
            Some(CurtainDismissal::SecureDesktop)
        );
        assert_eq!(events(), [("destroy", 0), ("destroy", 1)]);
        assert!(!active.load(Ordering::Acquire));
        screens.replace(&[monitor(4)], &|| true).unwrap();
        drop(screens);
        assert!(!active.load(Ordering::Acquire));
        assert_eq!(events().last(), Some(&("destroy", 4)));
    }

    #[test]
    fn second_desktop_check_prevents_show_after_switch() {
        let calls = std::cell::Cell::new(0);
        let mut screens = Screens::<Fake> {
            windows: vec![],
            active: Arc::default(),
            close: CloseRequest::default(),
        };
        assert_eq!(
            screens.replace(&[monitor(1)], &|| calls.replace(1) == 0),
            Err(CurtainError::SecureDesktop)
        );
        assert_eq!(events(), [("hidden", 1), ("verify", 1), ("destroy", 1)]);
    }

    /// Never opens a window: it refuses as soon as it is tried, which the flag tells.
    fn never_opens() -> (HostPrivacyCurtain, Arc<AtomicBool>) {
        let tried = Arc::new(AtomicBool::new(false));
        let seen = tried.clone();
        let curtain = HostPrivacyCurtain::with_desktop_check(move || {
            seen.store(true, Ordering::Release);
            false
        });
        (curtain, tried)
    }

    #[test]
    fn a_cover_that_was_cancelled_before_it_has_windows_never_shows_any() {
        // Before the first window, and right before they are shown.
        let (mut curtain, tried) = never_opens();
        let close = CloseRequest::default();
        close.mark();
        let made = curtain.enable_with_reason(&[monitor(1)], close, |_| panic!());
        assert_eq!(made, Err(CurtainError::ApplyFailed));
        assert!(!tried.load(Ordering::Acquire), "went on");
        let close = CloseRequest::default();
        let mut screens = Screens::<Fake> {
            windows: vec![],
            active: Arc::default(),
            close: close.clone(),
        };
        let checked = || {
            close.mark();
            true
        };
        assert_eq!(
            screens.replace(&[monitor(1)], &checked),
            Err(CurtainError::ApplyFailed)
        );
        assert_eq!(events(), [("hidden", 1), ("verify", 1), ("destroy", 1)]);
    }

    #[test]
    fn nothing_waits_long_for_windows_that_do_not_close() {
        let (go_on, hang) = mpsc::channel::<()>();
        let (mut curtain, tried) = never_opens();
        let close = CloseRequest::default();
        curtain.worker = Some(Worker {
            close: close.clone(),
            updates: mpsc::channel().0,
            handle: thread::spawn(move || {
                let _ = hang.recv();
            }),
        });
        curtain.active.store(true, Ordering::Release);
        let begun = Instant::now();
        curtain.disable();
        assert!(close.is_marked() && begun.elapsed() < Duration::from_secs(1));
        let made = curtain.enable_with_reason(&[monitor(1)], CloseRequest::default(), |_| {});
        assert_eq!(made, Err(CurtainError::ApplyFailed));
        assert!(!tried.load(Ordering::Acquire), "made new windows");
        let waited = begun.elapsed();
        assert!(
            waited >= OLD_WINDOWS && waited < OLD_WINDOWS * 3,
            "{waited:?}"
        );
        let begun = Instant::now();
        drop(curtain);
        assert!(
            begun.elapsed() < Duration::from_secs(1),
            "waited to be dropped"
        );
        drop(go_on);
    }

    #[test]
    fn refused_worker_start_disable_and_drop_are_idempotent() {
        let mut curtain = HostPrivacyCurtain::with_desktop_check(|| false);
        let active_flag = curtain.active_flag();
        assert!(!active_flag.load(Ordering::Acquire));
        assert_eq!(
            curtain.enable(&[monitor(1)], || panic!()),
            Err(CurtainError::SecureDesktop)
        );
        assert!(!curtain.is_active());
        assert!(!active_flag.load(Ordering::Acquire));
        curtain.disable();
        assert!(curtain.update_monitors(&[]).is_err(), "fitted nothing");
        curtain.disable();
        drop(curtain);
    }

    #[test]
    fn controller_hwnd_post_message_wakes_immediately_and_clears_on_drop() {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let thread = thread::spawn(move || {
            let ctrl = match Controller::new(ControlHandle::default()) {
                Ok(ctrl) => ctrl,
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let handle = ctrl.handle.clone();
            let _ = ready_tx.send(Ok(handle));
            let mut msg = MSG::default();
            // SAFETY: Thread owns its controller HWND and message queue.
            let got_app = unsafe {
                loop {
                    if GetMessageW(&mut msg, None, 0, 0).0 <= 0 {
                        break false;
                    }
                    if msg.message == WM_APP && msg.hwnd == ctrl.hwnd() {
                        break true;
                    }
                    DispatchMessageW(&msg);
                }
            };
            drop(ctrl);
            let _ = done_tx.send(got_app);
        });

        let handle = match ready_rx.recv().unwrap() {
            Ok(h) => h,
            Err(CurtainError::UnsupportedOs) => return,
            Err(e) => panic!("unexpected controller init failure: {e}"),
        };
        let started = Instant::now();
        handle.wake();
        let got_app = done_rx.recv_timeout(Duration::from_millis(250)).unwrap();
        assert!(
            got_app,
            "WM_APP must wake controller GetMessageW via PostMessageW"
        );
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "PostMessageW wake must not stall waiting for 500ms WM_TIMER"
        );
        thread.join().unwrap();
        assert!(
            handle.0.lock().unwrap().is_none(),
            "Controller::drop must clear the shared HWND before DestroyWindow"
        );
        // Calling wake after Controller::drop must be a safe no-op.
        handle.wake();
    }
}
