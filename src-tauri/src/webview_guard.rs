//! Replace windows whose WebView2 process died.
//!
//! Sessions live in this process and keep sending heartbeats without any page,
//! so a dead WebView2 used to leave a black viewer while the host still showed a
//! live connection. Neither Tauri nor wry reports the failure on Windows. A page
//! cannot be reloaded once its browser process is gone, so rebuild the window and
//! hand it the running session. Disconnect only when that keeps failing.
use crate::state::{AppState, R};
use std::{
    collections::{BTreeSet, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};
use tailnet_desk_capture::memory::{self, Pressure};
use tauri::{AppHandle, Manager, WebviewWindow, WebviewWindowBuilder, WindowEvent};
use webview2_com::{
    Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_PROCESS_FAILED_KIND, COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
    },
    ProcessFailedEventHandler,
};
use windows::{
    core::HSTRING,
    Win32::{
        Foundation::{HWND, RO_E_CLOSED, RPC_E_DISCONNECTED},
        Globalization::GetUserDefaultUILanguage,
        UI::WindowsAndMessaging::{
            GetWindowPlacement, IsIconic, IsWindowVisible, MessageBoxW, SetWindowPlacement,
            ShowWindow, MB_ICONERROR, MB_OK, MB_SETFOREGROUND, SW_HIDE, SW_SHOWMINNOACTIVE,
            WINDOWPLACEMENT, WPF_RESTORETOMAXIMIZED,
        },
    },
};

const MAIN: &str = "main";
/// One browser process serves every window. Collect all of their reports first.
const SETTLE: Duration = Duration::from_millis(500);
const RETRY_DELAY: Duration = Duration::from_secs(3);
/// Limit total memory backoff while a session may be active behind a dead page.
const PRESSURE_LIMIT: Duration = Duration::from_secs(30);
const MAX_ATTEMPTS: usize = 5;
const ATTEMPT_WINDOW: Duration = Duration::from_secs(120);
const CLOSE_WAIT: Duration = Duration::from_secs(5);

struct Recovery {
    failed: BTreeSet<String>,
    running: bool,
    attempts: VecDeque<Instant>,
    pressure_since: Option<Instant>,
    pressure_waited: Duration,
}

static RECOVERY: Mutex<Recovery> = Mutex::new(Recovery {
    failed: BTreeSet::new(),
    running: false,
    attempts: VecDeque::new(),
    pressure_since: None,
    pressure_waited: Duration::ZERO,
});

fn recovery() -> MutexGuard<'static, Recovery> {
    RECOVERY.lock().unwrap_or_else(|e| e.into_inner())
}

impl Recovery {
    /// Returns true when the caller must start the recovery task.
    fn report(&mut self, label: &str) -> bool {
        self.failed.insert(label.to_owned());
        !std::mem::replace(&mut self.running, true)
    }

    fn next(&mut self, now: Instant, pressure: Pressure) -> Next {
        if self.failed.is_empty() {
            self.running = false;
            self.pressure_since = None;
            self.pressure_waited = Duration::ZERO;
            return Next::Done;
        }
        self.attempts
            .retain(|at| now.saturating_duration_since(*at) < ATTEMPT_WINDOW);
        if self.attempts.len() >= MAX_ATTEMPTS {
            return Next::GiveUp;
        }
        // Count only time actually deferred, not normal retries or controller
        // creation. A brief recovery must not renew the budget on each dip.
        let waiting = self
            .pressure_since
            .map_or(Duration::ZERO, |at| now.saturating_duration_since(at));
        if pressure.is_low() {
            if self.pressure_waited + waiting >= PRESSURE_LIMIT {
                return Next::GiveUp;
            }
            let delay = Duration::from_secs(2 * (self.attempts.len() as u64 + 1).min(4));
            if pressure.is_critical() || waiting < delay {
                self.pressure_since.get_or_insert(now);
                return Next::Wait;
            }
        }
        self.pressure_waited += waiting;
        self.pressure_since = None;
        self.attempts.push_back(now);
        Next::Replace(std::mem::take(&mut self.failed))
    }
}

#[derive(Debug, PartialEq)]
enum Next {
    Done,
    Wait,
    Replace(BTreeSet<String>),
    GiveUp,
}

/// Replacing the only window must not end the app.
pub(crate) fn replacing() -> bool {
    recovery().running
}

// WebView2 restarts its GPU and utility processes itself, and an unresponsive
// page may still recover.
fn page_lost(kind: COREWEBVIEW2_PROCESS_FAILED_KIND) -> bool {
    kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
        || kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
}

// A renderer and its browser can both report the same loss. Retire the
// controller, not its label: a replacement main window reuses that label.
struct ControllerWatch {
    label: String,
    retired: AtomicBool,
}

impl ControllerWatch {
    fn new(label: &str) -> Self {
        Self {
            label: label.to_owned(),
            retired: AtomicBool::new(false),
        }
    }

    fn take_loss(&self, kind: COREWEBVIEW2_PROCESS_FAILED_KIND) -> Option<&str> {
        self.take_if(page_lost(kind))
    }

    fn registration_loss(&self, code: i32) -> Option<&str> {
        // The browser may have exited before the handler was installed. A
        // subscription error alone does not prove the controller is dead.
        self.take_if(code == RO_E_CLOSED.0 || code == RPC_E_DISCONNECTED.0)
    }

    fn take_if(&self, lost: bool) -> Option<&str> {
        (lost && !self.retired.swap(true, Ordering::Relaxed)).then_some(self.label.as_str())
    }

    fn window_event(&self, event: &WindowEvent) {
        if matches!(event, WindowEvent::Destroyed) {
            self.retired.store(true, Ordering::Relaxed);
        }
    }
}

pub(crate) fn watch(window: &WebviewWindow) {
    let app = window.app_handle().clone();
    let controller = Arc::new(ControllerWatch::new(window.label()));
    let lifetime = Arc::clone(&controller);
    window.on_window_event(move |event| lifetime.window_event(event));
    let result = window.with_webview(move |webview| {
        let watched = Arc::clone(&controller);
        let handle = app.clone();
        let handler = ProcessFailedEventHandler::create(Box::new(move |_, args| {
            let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
            if let Some(args) = args {
                // SAFETY: WebView2 keeps the event arguments alive during the callback.
                unsafe { args.ProcessFailedKind(&mut kind)? };
                if let Some(label) = watched.take_loss(kind) {
                    tracing::warn!(label, kind = kind.0, "WebView2 process exited");
                    failed(&handle, label);
                }
            }
            Ok(())
        }));
        let mut token = 0;
        // SAFETY: Tauri runs this on the UI thread that owns the live controller.
        let added = unsafe {
            webview
                .controller()
                .CoreWebView2()
                .and_then(|core| core.add_ProcessFailed(&handler, &mut token))
        };
        if let Err(err) = added {
            tracing::warn!(%err, "WebView2 failure reports unavailable");
            if let Some(label) = controller.registration_loss(err.code().0) {
                failed(&app, label);
            }
        }
    });
    if let Err(err) = result {
        tracing::warn!(%err, "WebView2 failure reports unavailable");
    }
}

fn failed(app: &AppHandle, label: &str) {
    if recovery().report(label) {
        tauri::async_runtime::spawn(recover(app.clone()));
    }
}

async fn recover(app: AppHandle) {
    // Keep the launcher placement across attempts: its old window is gone after the first.
    let mut launcher = None;
    loop {
        tokio::time::sleep(SETTLE).await;
        let pressure = memory::pressure();
        let next = recovery().next(Instant::now(), pressure);
        let mut labels = match next {
            Next::Done => return,
            Next::Wait => continue,
            Next::GiveUp => break,
            Next::Replace(labels) => labels,
        };
        let mut retry = false;
        while let Some(label) = labels.pop_first() {
            let result = if label == MAIN {
                replace_main(&app, &mut launcher).await
            } else {
                crate::viewer::replace_window(&app, &label).await
            };
            if let Err(err) = result {
                tracing::warn!(label, %err, "Could not replace a window after WebView2 exited");
                recovery().failed.insert(label);
                retry = true;
            }
            // A shared browser may have left several controllers to rebuild.
            if !labels.is_empty() && memory::pressure().is_critical() {
                recovery().failed.append(&mut labels);
                break;
            }
        }
        if retry && !memory::pressure().is_low() {
            tokio::time::sleep(RETRY_DELAY).await;
        }
    }
    give_up(&app).await;
}

async fn replace_main(app: &AppHandle, placement: &mut Option<Placement>) -> R<()> {
    if let Some(old) = app.get_webview_window(MAIN) {
        placement.get_or_insert_with(|| Placement::of(&old));
        old.destroy().map_err(|e| e.to_string())?;
        // The label is free only after the event loop has handled WM_DESTROY.
        let deadline = Instant::now() + CLOSE_WAIT;
        while app.get_webview_window(MAIN).is_some() {
            if Instant::now() >= deadline {
                return Err("The old window did not close".into());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let mut config = app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == MAIN)
        .cloned()
        .ok_or("Main window is not configured")?;
    config.visible = false;
    config.focus = false;
    let window = WebviewWindowBuilder::from_config(app, &config)
        .and_then(WebviewWindowBuilder::build)
        .map_err(|e| e.to_string())?;
    crate::prepare_main(&window);
    if let Some(saved) = launcher_after_build(placement, crate::native_theme::refresh(app)) {
        saved.apply(&window);
    }
    Ok(())
}

// The new controller is live. Failing to queue a theme update must neither
// leave its window hidden nor make a retry destroy it.
fn launcher_after_build(
    placement: &mut Option<Placement>,
    theme: tauri::Result<()>,
) -> Option<Placement> {
    if let Err(err) = theme {
        tracing::warn!(%err, "Could not refresh the replacement window theme");
    }
    placement.take()
}

/// Without any page the user can neither see nor end a session, so end them all.
async fn give_up(app: &AppHandle) {
    tracing::error!("WebView2 keeps failing, closing the app");
    let (ids, language) = app
        .state::<AppState>()
        .lock()
        .map(|s| {
            let ids: Vec<_> = s.viewers.keys().cloned().collect();
            (ids, s.prefs.language.clone())
        })
        .unwrap_or_default();
    for id in ids {
        crate::commands::finish(app, &id);
    }
    app.state::<AppState>().shutdown_all_sessions();
    let _ = tauri::async_runtime::spawn_blocking(move || {
        // SAFETY: The call takes no parameters.
        let text = closing_text(&language, unsafe { GetUserDefaultUILanguage() });
        // SAFETY: Both strings outlive the modal call and there is no owner window.
        unsafe {
            MessageBoxW(
                HWND::default(),
                &HSTRING::from(text),
                &HSTRING::from("TailnetDesk"),
                MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
            )
        }
    })
    .await;
    crate::shutdown(app);
}

fn closing_text(preference: &str, system: u16) -> &'static str {
    // The low ten bits of a LANGID are the primary language.
    let language = match (preference, system & 0x3ff) {
        ("system", 0x12) => "ko",
        ("system", 0x04) => "zh",
        ("system", 0x11) => "ja",
        (chosen, _) => chosen,
    };
    match language {
        "ko" => "화면을 표시하는 WebView2가 계속 종료되어 원격 연결을 끊고 앱을 닫습니다.\n\nPC의 메모리가 부족할 수 있습니다. 사용하지 않는 프로그램을 닫은 뒤 TailnetDesk를 다시 실행하세요.",
        "zh" => "用于显示画面的 WebView2 反复退出，因此将断开远程连接并关闭应用。\n\n电脑内存可能不足。请关闭不使用的程序，然后重新启动 TailnetDesk。",
        "ja" => "画面を表示する WebView2 が繰り返し終了するため、リモート接続を切断してアプリを閉じます。\n\nPC のメモリが不足している可能性があります。使用していないプログラムを閉じてから TailnetDesk を再起動してください。",
        _ => "WebView2, which draws the screen, keeps stopping. TailnetDesk will disconnect and close.\n\nThis PC may be low on memory. Close programs you are not using, then start TailnetDesk again.",
    }
}

#[derive(Debug, PartialEq)]
enum Presentation {
    Hidden,
    Minimized { restore_fullscreen: bool },
    Visible,
}

/// Where the user left a window, so its replacement appears in the same place.
#[derive(Default)]
pub(crate) struct Placement {
    native: Option<WINDOWPLACEMENT>,
    visible: bool,
    focused: bool,
    maximized: bool,
    minimized: bool,
    fullscreen: bool,
}

impl Placement {
    pub(crate) fn of(window: &WebviewWindow) -> Self {
        let native = window.hwnd().ok().and_then(|hwnd| {
            let mut value = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            // SAFETY: The output is a correctly sized stack value. A stale handle only fails.
            unsafe { GetWindowPlacement(HWND(hwnd.0), &mut value) }
                .ok()
                .map(|()| value)
        });
        Self {
            native,
            visible: window.is_visible().unwrap_or(true),
            focused: window.is_focused().unwrap_or(false),
            maximized: window.is_maximized().unwrap_or(false),
            minimized: window.is_minimized().unwrap_or(false),
            fullscreen: window.is_fullscreen().unwrap_or(false),
        }
    }

    fn presentation(&self) -> Presentation {
        if !self.visible {
            Presentation::Hidden
        } else if self.minimized {
            Presentation::Minimized {
                restore_fullscreen: self.fullscreen,
            }
        } else {
            Presentation::Visible
        }
    }

    fn minimized_placement(&self) -> Option<WINDOWPLACEMENT> {
        let mut native = self.native?;
        native.showCmd = SW_SHOWMINNOACTIVE.0 as u32;
        if self.maximized {
            native.flags |= WPF_RESTORETOMAXIMIZED;
        }
        Some(native)
    }

    pub(crate) fn apply(self, window: &WebviewWindow) {
        let presentation = self.presentation();
        if let Presentation::Minimized { restore_fullscreen } = presentation {
            // A normal show, even briefly, can wake the stream and steal focus.
            let replacement = window.clone();
            let result = window.run_on_main_thread(move || {
                let Ok(handle) = replacement.hwnd() else {
                    return;
                };
                let hwnd = HWND(handle.0);
                let placed = self.minimized_placement().is_some_and(|native| {
                    // SAFETY: The replacement owns this handle on the UI thread.
                    unsafe { SetWindowPlacement(hwnd, &native) }.is_ok()
                });
                if !placed {
                    // SAFETY: Show the same live window minimized even without saved geometry.
                    let _ = unsafe { ShowWindow(hwnd, SW_SHOWMINNOACTIVE) };
                }
                if restore_fullscreen {
                    fullscreen_on_restore(&replacement);
                }
            });
            if let Err(err) = result {
                tracing::warn!(%err, "Could not minimize the replacement window");
            }
            return;
        }
        if let (Some(mut native), Ok(hwnd)) = (self.native, window.hwnd()) {
            native.showCmd = SW_HIDE.0 as u32;
            // SAFETY: The placement is a valid copy and a stale handle only fails.
            let _ = unsafe { SetWindowPlacement(HWND(hwnd.0), &native) };
        }
        if presentation == Presentation::Hidden {
            return;
        }
        let _ = window.show();
        if self.maximized {
            let _ = window.maximize();
        }
        if self.fullscreen {
            let _ = window.set_fullscreen(true);
        }
        if self.focused {
            let _ = window.set_focus();
        }
    }
}

// Only this replacement may consume the restore. Release it before changing
// fullscreen (which can itself resize the window), or when closed while iconic.
fn fullscreen_on_restore(window: &WebviewWindow) {
    let pending = Mutex::new(Some(window.clone()));
    window.on_window_event(move |event| {
        let target = {
            let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
            take_restored(&mut pending, event, |window| {
                window.hwnd().is_ok_and(|handle| {
                    let hwnd = HWND(handle.0);
                    // SAFETY: Query the event window synchronously on its owner thread.
                    unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() }
                })
            })
        };
        if let Some(window) = target {
            let _ = window.set_fullscreen(true);
        }
    });
}

fn take_restored<T>(
    pending: &mut Option<T>,
    event: &WindowEvent,
    restored: impl FnOnce(&T) -> bool,
) -> Option<T> {
    if matches!(event, WindowEvent::Destroyed) {
        *pending = None;
    } else if matches!(event, WindowEvent::Resized(_) | WindowEvent::Focused(true))
        && pending.as_ref().is_some_and(restored)
    {
        return pending.take();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED,
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
    };

    fn idle() -> Recovery {
        Recovery {
            failed: BTreeSet::new(),
            running: false,
            attempts: VecDeque::new(),
            pressure_since: None,
            pressure_waited: Duration::ZERO,
        }
    }

    #[test]
    fn theme_dispatch_failure_still_restores_the_original_launcher() {
        let mut saved = Some(Placement {
            visible: true,
            focused: true,
            ..Default::default()
        });
        let restored = launcher_after_build(&mut saved, Err(tauri::Error::WindowNotFound)).unwrap();
        assert_eq!(restored.presentation(), Presentation::Visible);
        assert!(restored.focused);
        assert!(saved.is_none());
    }

    #[test]
    fn minimized_fullscreen_defers_only_visible_minimized_windows() {
        for fullscreen in [false, true] {
            for maximized in [false, true] {
                let mut placement = Placement {
                    minimized: true,
                    focused: true,
                    maximized,
                    fullscreen,
                    ..Default::default()
                };
                assert_eq!(placement.presentation(), Presentation::Hidden);
                placement.visible = true;
                assert_eq!(
                    placement.presentation(),
                    Presentation::Minimized {
                        restore_fullscreen: fullscreen
                    }
                );
                placement.minimized = false;
                assert_eq!(placement.presentation(), Presentation::Visible);
            }
        }
    }

    #[test]
    fn minimized_fullscreen_preserves_native_restore_placement_without_activation() {
        let mut native = WINDOWPLACEMENT::default();
        native.rcNormalPosition.left = -1600;
        let placement = Placement {
            native: Some(native),
            visible: true,
            minimized: true,
            maximized: true,
            fullscreen: true,
            ..Default::default()
        };
        let saved = placement.minimized_placement().unwrap();
        assert_eq!(saved.showCmd, SW_SHOWMINNOACTIVE.0 as u32);
        assert_eq!(saved.rcNormalPosition.left, -1600);
        assert_eq!(saved.flags, WPF_RESTORETOMAXIMIZED);
    }

    #[test]
    fn minimized_fullscreen_restores_once_on_resize_or_focus() {
        let resized = WindowEvent::Resized(tauri::PhysicalSize::new(1280, 800));
        for event in [&resized, &WindowEvent::Focused(true)] {
            let mut pending = Some(7);
            assert_eq!(take_restored(&mut pending, event, |_| false), None);
            assert_eq!(
                take_restored(&mut pending, &WindowEvent::Focused(false), |_| true),
                None
            );
            assert_eq!(take_restored(&mut pending, event, |_| true), Some(7));
            assert_eq!(take_restored(&mut pending, event, |_| unreachable!()), None);
        }
    }

    #[test]
    fn minimized_fullscreen_destroy_cancels_without_querying_the_window() {
        let mut pending = Some(7);
        let _ = take_restored(&mut pending, &WindowEvent::Destroyed, |_| unreachable!());
        assert!(pending.is_none());
    }

    #[test]
    fn only_a_lost_page_needs_a_new_window() {
        assert!(page_lost(
            COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
        ));
        assert!(page_lost(
            COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
        ));
        assert!(!page_lost(
            COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED
        ));
        assert!(!page_lost(
            COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE
        ));
    }

    #[test]
    fn only_a_closed_or_disconnected_controller_needs_recovery_during_registration() {
        let other = windows::Win32::Foundation::E_FAIL;
        for code in [RO_E_CLOSED, RPC_E_DISCONNECTED] {
            let controller = ControllerWatch::new(MAIN);
            assert_eq!(controller.registration_loss(other.0), None);
            assert_eq!(controller.registration_loss(code.0), Some(MAIN));
            assert_eq!(controller.registration_loss(code.0), None);
        }
    }

    #[test]
    fn a_second_exit_after_the_batch_was_taken_cannot_replace_main_again() {
        let old = ControllerWatch::new(MAIN);
        let browser = COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED;
        let renderer = COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED;
        let mut r = idle();
        let now = Instant::now();
        assert_eq!(
            old.take_loss(COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED),
            None
        );
        assert!(r.report(old.take_loss(renderer).unwrap()));
        assert!(matches!(r.next(now, Pressure::Normal), Next::Replace(_)));
        assert_eq!(old.take_loss(browser), None);
        assert_eq!(r.next(now, Pressure::Normal), Next::Done);
        assert!(r.report(ControllerWatch::new(MAIN).take_loss(browser).unwrap()));
    }

    #[test]
    fn a_closed_controller_cannot_report_a_late_loss_for_its_replacement() {
        let old = ControllerWatch::new(MAIN);
        old.window_event(&WindowEvent::Destroyed);
        let current = ControllerWatch::new(MAIN);
        let exit = COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED;
        assert_eq!(old.take_loss(exit), None);
        assert_eq!(current.take_loss(exit), Some(MAIN));
    }

    #[test]
    fn one_browser_exit_replaces_every_window_once() {
        let mut r = idle();
        assert!(r.report("main"));
        assert!(!r.report("viewer-s-w1"));
        assert!(!r.report("viewer-s-w1"));
        let now = Instant::now();
        assert_eq!(
            r.next(now, Pressure::Normal),
            Next::Replace(["main".to_owned(), "viewer-s-w1".to_owned()].into())
        );
        assert!(r.running);
        assert_eq!(r.next(now, Pressure::Normal), Next::Done);
        assert!(!r.running);
        assert!(r.report("main"), "a later exit starts a new recovery");
    }

    #[test]
    fn critical_pressure_preserves_the_batch_and_attempts_until_memory_recovers() {
        let mut r = idle();
        let start = Instant::now();
        assert!(r.report("main"));
        for poll in 0..20 {
            assert_eq!(
                r.next(start + SETTLE * poll, Pressure::Critical),
                Next::Wait
            );
            assert!(!r.report("viewer-s-w1"));
        }
        assert!(r.attempts.is_empty());
        let resumed = start + SETTLE * 20;
        assert_eq!(
            r.next(resumed, Pressure::Normal),
            Next::Replace(["main".to_owned(), "viewer-s-w1".to_owned()].into())
        );
        assert_eq!(r.next(resumed, Pressure::Critical), Next::Done);
        assert!(r.report("main"));
        assert_eq!(
            r.next(start + PRESSURE_LIMIT, Pressure::Critical),
            Next::Wait
        );
    }

    #[test]
    fn low_memory_spaces_retries_without_delaying_a_return_to_normal() {
        let mut r = idle();
        let start = Instant::now();
        r.report("main");
        assert_eq!(r.next(start, Pressure::Low), Next::Wait);
        let first = start + Duration::from_secs(2);
        assert!(matches!(r.next(first, Pressure::Low), Next::Replace(_)));
        r.report("main");
        let retry = first + Duration::from_secs(2);
        assert_eq!(r.next(retry, Pressure::Low), Next::Wait);
        assert!(matches!(r.next(retry, Pressure::Normal), Next::Replace(_)));
    }

    #[test]
    fn a_brief_memory_dip_does_not_expire_a_later_normal_retry() {
        let mut r = idle();
        let start = Instant::now();
        r.report(MAIN);
        assert_eq!(r.next(start, Pressure::Low), Next::Wait);
        assert!(matches!(
            r.next(start + SETTLE, Pressure::Normal),
            Next::Replace(_)
        ));
        r.report(MAIN);
        assert!(matches!(
            r.next(start + PRESSURE_LIMIT, Pressure::Normal),
            Next::Replace(_)
        ));
    }

    #[test]
    fn recurring_pressure_cannot_renew_the_blind_wait_budget() {
        let mut r = idle();
        let start = Instant::now();
        r.report(MAIN);
        assert_eq!(r.next(start, Pressure::Critical), Next::Wait);
        let resumed = start + PRESSURE_LIMIT - SETTLE;
        assert!(matches!(
            r.next(resumed, Pressure::Normal),
            Next::Replace(_)
        ));
        r.report(MAIN);
        let again = resumed + Duration::from_secs(3);
        assert_eq!(r.next(again, Pressure::Critical), Next::Wait);
        assert_eq!(r.next(again + SETTLE, Pressure::Critical), Next::GiveUp);
    }

    #[test]
    fn more_exit_reports_cannot_extend_the_blind_session_deadline() {
        let mut r = idle();
        let start = Instant::now();
        r.report("viewer-s-w1");
        assert_eq!(r.next(start, Pressure::Critical), Next::Wait);
        let last = start + PRESSURE_LIMIT - SETTLE;
        assert_eq!(r.next(last, Pressure::Critical), Next::Wait);
        assert!(!r.report("main"));
        assert_eq!(r.next(last + SETTLE, Pressure::Critical), Next::GiveUp);
        assert!(r.running);
    }

    #[test]
    fn the_closing_message_follows_the_chosen_or_windows_language() {
        assert!(closing_text("system", 0x0412).contains("다시 실행하세요"));
        assert!(closing_text("system", 0x0804).contains("重新启动"));
        assert!(closing_text("system", 0x0411).contains("再起動"));
        assert!(closing_text("system", 0x0407).contains("start TailnetDesk again"));
        assert!(closing_text("en", 0x0412).contains("start TailnetDesk again"));
        assert!(closing_text("ja", 0x0412).contains("再起動"));
    }

    #[test]
    fn repeated_failures_give_up_but_old_ones_are_forgotten() {
        let mut r = idle();
        let start = Instant::now();
        for _ in 0..MAX_ATTEMPTS {
            r.report("main");
            assert!(matches!(r.next(start, Pressure::Normal), Next::Replace(_)));
        }
        r.report("main");
        assert_eq!(r.next(start, Pressure::Normal), Next::GiveUp);
        assert_eq!(r.next(start, Pressure::Critical), Next::GiveUp);
        assert!(r.running, "windows stay protected until the app exits");
        assert!(matches!(
            r.next(start + ATTEMPT_WINDOW, Pressure::Normal),
            Next::Replace(_)
        ));
    }
}
