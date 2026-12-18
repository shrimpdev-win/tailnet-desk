//! Local privacy windows. All HWNDs stay on the thread that created them.
use crate::gdi::require_default;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, OnceLock,
    },
    thread,
};
use tailnet_desk_protocol::MonitorInfo;
use windows::{
    core::{w, PCWSTR},
    Wdk::System::SystemServices::RtlGetVersion,
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::*,
        System::{
            LibraryLoader::GetModuleHandleW, SystemInformation::OSVERSIONINFOW,
            Threading::GetCurrentThreadId,
        },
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

struct Worker {
    thread_id: u32,
    updates: mpsc::Sender<Update>,
    handle: thread::JoinHandle<()>,
}

impl Worker {
    fn wake(thread_id: u32) {
        // SAFETY: No data or pointers cross the message queue. The timer also
        // polls the channel if a post fails during shutdown.
        unsafe {
            let _ = PostThreadMessageW(thread_id, WM_APP, WPARAM(0), LPARAM(0));
        }
    }
    fn stop(self) {
        drop(self.updates);
        if !self.handle.is_finished() {
            Self::wake(self.thread_id);
        }
        if self.handle.thread().id() != thread::current().id() {
            let _ = self.handle.join();
        }
    }
}

/// The owner can wrap this guard in a Mutex. Callbacks should post a notification
/// without waiting on that mutex. A disabled guard owns no thread or hotkey.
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

    pub fn enable(
        &mut self,
        rects: &[MonitorInfo],
        on_escape: impl FnOnce() + Send + 'static,
    ) -> Result<()> {
        self.enable_with_reason(rects, move |why| {
            if why == CurtainDismissal::LocalEscape {
                on_escape()
            }
        })
    }

    pub fn enable_with_reason(
        &mut self,
        rects: &[MonitorInfo],
        on_dismiss: impl FnOnce(CurtainDismissal) + Send + 'static,
    ) -> Result<()> {
        if self.is_active() {
            return self.update_monitors(rects);
        }
        self.disable();
        let active = self.active.clone();
        let check = self.check.clone();
        let rects = rects.to_vec();
        let (updates, rx) = mpsc::channel();
        let (ready, started) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("td-host-curtain".into())
            .spawn(move || {
                let result = run(&rects, rx, check, active, &ready);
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
            Ok(thread_id) => {
                self.worker = Some(Worker {
                    thread_id,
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

    pub fn update_monitors(&mut self, rects: &[MonitorInfo]) -> Result<()> {
        if !self.is_active() {
            return Ok(());
        }
        let Some(worker) = &self.worker else {
            return Err(CurtainError::ApplyFailed);
        };
        let (reply, rx) = mpsc::channel();
        worker
            .updates
            .send((rects.to_vec(), reply))
            .map_err(|_| CurtainError::ApplyFailed)?;
        Worker::wake(worker.thread_id);
        let result = rx.recv().unwrap_or(Err(CurtainError::ApplyFailed));
        if result.is_err() {
            self.disable();
        }
        result
    }

    pub fn disable(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.stop();
        }
        self.active.store(false, Ordering::Release);
    }
}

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
const STATUS: &str = concat!(
    "TailnetDesk 원격 제어 중 · 화면 가리기 활성화됨\n",
    "해제하려면 Ctrl+Alt+Shift+Esc 또는 Ctrl+Alt+Del을 누르세요"
);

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
                    SetBkMode(dc, TRANSPARENT);
                    SetTextColor(dc, COLORREF(96 | (104 << 8) | (118 << 16)));
                    let mut text: Vec<_> = STATUS.encode_utf16().collect();
                    let mut measured = rect;
                    let flags = DT_CENTER | DT_NOPREFIX | DT_WORDBREAK;
                    DrawTextW(dc, &mut text, &mut measured, flags | DT_CALCRECT);
                    rect.top = ((rect.bottom - measured.bottom) / 2).max(0);
                    DrawTextW(dc, &mut text, &mut rect, flags);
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

struct Controller(Window);
impl Controller {
    fn new() -> Result<Self> {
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
            let ctrl = Self(Window(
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
            ));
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
        self.0 .0
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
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
    ready: &mpsc::Sender<Result<u32>>,
) -> Result<Option<CurtainDismissal>> {
    let check = || policy() && require_default().is_ok();
    if !check() {
        return Err(CurtainError::SecureDesktop);
    }
    let ctrl = Controller::new()?;
    let mut screens = Screens::<Window> {
        windows: vec![],
        active,
    };
    screens.replace(rects, &check)?;
    // SAFETY: This thread owns the queue and all windows dispatched below.
    unsafe {
        ready
            .send(Ok(GetCurrentThreadId()))
            .map_err(|_| CurtainError::ApplyFailed)?;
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
                WM_APP => {}
                _ => {
                    DispatchMessageW(&message);
                }
            }
            match updates.try_recv() {
                Ok((rects, reply)) => {
                    let result = screens.replace(&rects, &check);
                    let _ = reply.send(result);
                    if result.is_err() {
                        return Ok(None);
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => return Ok(None),
                Err(mpsc::TryRecvError::Empty) => {}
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
    fn partial_affinity_failure_never_shows_a_window_and_removes_old_set() {
        for bad in [2, 3] {
            let mut screens = Screens::<Fake> {
                windows: vec![],
                active: Arc::default(),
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
        };
        assert_eq!(
            screens.replace(&[monitor(1)], &|| calls.replace(1) == 0),
            Err(CurtainError::SecureDesktop)
        );
        assert_eq!(events(), [("hidden", 1), ("verify", 1), ("destroy", 1)]);
    }

    #[test]
    fn refused_worker_start_disable_and_drop_are_idempotent() {
        let mut curtain = HostPrivacyCurtain::with_desktop_check(|| false);
        assert_eq!(
            curtain.enable(&[monitor(1)], || panic!()),
            Err(CurtainError::SecureDesktop)
        );
        assert!(!curtain.is_active());
        curtain.disable();
        curtain.update_monitors(&[]).unwrap();
        curtain.disable();
        drop(curtain);
    }
}
