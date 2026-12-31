use crate::{
    payload::{self, Failure, Progress},
    platform,
};
use rand::{rngs::OsRng, RngCore};
use serde::Deserialize;
use std::error::Error;
use tao::{
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    monitor::MonitorHandle,
    platform::{
        run_return::EventLoopExtRunReturn,
        windows::{IconExtWindows, MonitorHandleExtWindows, WindowExtWindows},
    },
    window::{Icon, Theme, WindowBuilder},
};
use wry::{NewWindowResponse, WebContext, WebViewBuilder, WebViewBuilderExtWindows};

const SIZE: LogicalSize<f64> = LogicalSize::new(480., 424.);
const INITIAL_CANCEL_EXIT: i32 = payload::CANCELLED;

#[derive(Deserialize, Debug)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Action {
    Close,
    Drag,
    Install {
        opt_in: bool,
        desktop_shortcut: bool,
    },
    Launch,
}

enum Update {
    User(Action),
    Stage(Progress),
    Finished(Result<i32, Failure>),
}

struct FinishGuard<F: FnOnce(Result<i32, Failure>)> {
    send: Option<F>,
}

impl<F: FnOnce(Result<i32, Failure>)> FinishGuard<F> {
    fn new(send: F) -> Self {
        Self { send: Some(send) }
    }

    fn finish(mut self, result: Result<i32, Failure>) {
        if let Some(send) = self.send.take() {
            send(result);
        }
    }
}

impl<F: FnOnce(Result<i32, Failure>)> Drop for FinishGuard<F> {
    fn drop(&mut self) {
        if let Some(send) = self.send.take() {
            send(Err(Failure::Wait));
        }
    }
}

fn literal(value: &str) -> String {
    serde_json::to_string(value)
        .expect("strings are serializable")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn update_script(stage: &str, code: i32, diag: &str) -> String {
    format!(
        "window.setupUpdate({}, {code}, {})",
        literal(stage),
        literal(diag)
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Outcome {
    stage: &'static str,
    code: i32,
    installed: bool,
    read_diag: bool,
}

fn classify_result(result: Result<i32, Failure>) -> Outcome {
    const MISSING: i32 = Failure::Missing.code();
    const INTEGRITY: i32 = Failure::Integrity.code();
    const EXTRACT: i32 = Failure::Extract.code();
    const START: i32 = Failure::Start.code();

    let code = result.unwrap_or_else(Failure::code);
    let installed = matches!(result, Ok(0));
    let (stage, read_diag) = match result {
        Ok(0) => ("done", false),
        Ok(payload::REBOOT) => ("reboot", true),
        Ok(payload::CANCELLED) => ("cancelled", false),
        Ok(payload::THIRD_PARTY_LOCK) => ("locked", true),
        Ok(payload::OTHER_SESSION_LOCK) => ("otherSession", true),
        Ok(payload::SERVICE_STOP_TIMEOUT) => ("serviceStopTimeout", true),
        Ok(payload::SERVICE_BACKUP_STATE) => ("serviceBackupError", true),
        Ok(payload::GUI_HASH_MISMATCH) => ("guiHashMismatch", true),
        Ok(payload::ACCESS_OR_POLICY) => ("accessError", true),
        Ok(payload::NEWER_INSTALLED) => ("newerInstalled", false),
        Ok(payload::MSI_INSTALLED) => ("msiInstalled", false),
        Err(Failure::Missing) | Ok(MISSING) => ("missing", false),
        Err(Failure::Integrity) | Ok(INTEGRITY) => ("integrity", false),
        Err(Failure::Extract) | Ok(EXTRACT) => ("extract", false),
        Err(Failure::Start) | Ok(START) => ("startError", false),
        _ => ("failed", false),
    };
    Outcome {
        stage,
        code,
        installed,
        read_diag,
    }
}

fn html(language: &str, path: &str) -> Result<String, rand::Error> {
    let mut bytes = [0u8; 16];
    OsRng.try_fill_bytes(&mut bytes)?;
    let nonce = format!("{:032x}", u128::from_be_bytes(bytes));
    Ok(include_str!("wizard.html")
        .replace("__NONCE__", &nonce)
        .replace("__CSS__", include_str!("wizard.css"))
        .replace("__JS__", include_str!("wizard.js"))
        .replace("__LANG__", &literal(language))
        .replace("__VERSION__", &literal(env!("CARGO_PKG_VERSION")))
        .replace("__PATH__", &literal(path)))
}

// WebView2 reports NavigateToString as either about:blank or an HTML data URL.
// Only the first navigation, initiated by with_html, may load a document.
fn initial_document() -> impl Fn(String) -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    let pending = AtomicBool::new(true);
    move |url| {
        pending.swap(false, Ordering::Relaxed)
            && (url == "about:blank" || url.starts_with("data:text/html;charset=utf-8"))
    }
}

fn work_area(monitor: &MonitorHandle) -> (PhysicalPosition<i32>, PhysicalSize<u32>) {
    match platform::work_area(monitor.hmonitor()) {
        Some(area) => (
            PhysicalPosition::new(area.left, area.top),
            PhysicalSize::new(
                (area.right - area.left) as u32,
                (area.bottom - area.top) as u32,
            ),
        ),
        None => (monitor.position(), monitor.size()),
    }
}

/// The window in physical pixels. On a low screen with a high scale it is smaller as a whole, so that
/// the buttons at its bottom stay on the screen; `syncDpi` of the page follows.
fn fit(area: PhysicalSize<u32>, scale: f64) -> PhysicalSize<u32> {
    let size: PhysicalSize<f64> = SIZE.to_physical(scale);
    let part = (f64::from(area.width) / size.width)
        .min(f64::from(area.height) / size.height)
        .min(1.);
    PhysicalSize::new(
        (size.width * part).round() as u32,
        (size.height * part).round() as u32,
    )
}

pub fn run() -> Result<i32, Box<dyn Error>> {
    let path = platform::install_dir().ok_or("Program Files unavailable")?;
    let profile = platform::TempDir::webview()?;
    let mut events = EventLoopBuilder::<Update>::with_user_event().build();
    let window = WindowBuilder::new()
        .with_title("TailnetDesk")
        .with_window_icon(Icon::from_resource(32512, None).ok())
        .with_inner_size(SIZE)
        .with_decorations(false)
        .with_resizable(false)
        .with_maximizable(false)
        .with_visible(false)
        .build(&events)?;
    if let Some(monitor) = window
        .current_monitor()
        .or_else(|| events.primary_monitor())
    {
        let (origin, area) = work_area(&monitor);
        let size = fit(area, monitor.scale_factor());
        window.set_outer_position(PhysicalPosition::new(
            origin.x + area.width.saturating_sub(size.width) as i32 / 2,
            origin.y + area.height.saturating_sub(size.height) as i32 / 2,
        ));
        window.set_inner_size(size);
    } else {
        window.set_inner_size(SIZE);
    }
    platform::round_window(window.hwnd());
    let mut context = WebContext::new(Some(profile.path().to_owned()));
    let sender = events.create_proxy();
    let view = WebViewBuilder::new_with_web_context(&mut context)
        .with_html(html(platform::system_language(), &path.to_string_lossy())?)
        .with_background_color(match window.theme() {
            Theme::Dark => (20, 22, 26, 255),
            _ => (247, 248, 250, 255),
        })
        .with_devtools(false)
        .with_browser_extensions_enabled(false)
        .with_hotkeys_zoom(false)
        .with_browser_accelerator_keys(false)
        .with_default_context_menus(false)
        .with_navigation_handler(initial_document())
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
        .with_ipc_handler(move |ipc| {
            if ipc.body().len() <= 256 {
                if let Ok(action) = serde_json::from_str::<Action>(ipc.body()) {
                    let _ = sender.send_event(Update::User(action));
                }
            }
        })
        .build(&window)?;
    window.set_visible(true);
    let mut busy = false;
    let mut installed = false;
    let mut exit = INITIAL_CANCEL_EXIT;
    let mut attempt_started_unix = 0u64;
    let notify = |stage: &str, code: i32, diag: &str| {
        let _ = view.evaluate_script(&update_script(stage, code, diag));
    };
    let mut worker = None;
    let updates = events.create_proxy();
    events.run_return(|event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event:
                    WindowEvent::ScaleFactorChanged {
                        scale_factor,
                        new_inner_size,
                        ..
                    },
                ..
            } => {
                // Tao applies the suggested physical size after this callback.
                let size = window
                    .current_monitor()
                    .map_or(SIZE.to_physical(scale_factor), |monitor| {
                        fit(work_area(&monitor).1, scale_factor)
                    });
                *new_inner_size = size;
                window.set_inner_size(size);
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            }
            | Event::UserEvent(Update::User(Action::Close))
                if !busy =>
            {
                *flow = ControlFlow::Exit
            }
            Event::UserEvent(Update::User(Action::Drag)) => {
                let _ = window.drag_window();
            }
            Event::UserEvent(Update::User(Action::Launch)) if installed && exit == 0 => {
                if platform::launch() {
                    *flow = ControlFlow::Exit;
                } else {
                    notify("launchError", 0, "");
                }
            }
            Event::UserEvent(Update::User(Action::Install {
                opt_in,
                desktop_shortcut,
            })) if !busy && !installed => {
                busy = true;
                attempt_started_unix = payload::current_unix_secs().saturating_sub(2);
                notify("verify", 0, "");
                let proxy = updates.clone();
                let options = payload::Options {
                    opt_in,
                    desktop_shortcut,
                };
                match std::thread::Builder::new()
                    .name("setup".into())
                    .spawn(move || {
                        let finish_proxy = proxy.clone();
                        let guard = FinishGuard::new(move |result| {
                            let _ = finish_proxy.send_event(Update::Finished(result));
                        });
                        let result = payload::install(options, |p| {
                            let _ = proxy.send_event(Update::Stage(p));
                        });
                        guard.finish(result);
                    }) {
                    Ok(handle) => worker = Some(handle),
                    Err(_) => {
                        busy = false;
                        exit = 1603;
                        notify("failed", exit, "");
                    }
                }
            }
            Event::UserEvent(Update::Stage(phase)) => notify(
                match phase {
                    Progress::Installing => "installing",
                    Progress::Service => "service",
                },
                0,
                "",
            ),
            Event::UserEvent(Update::Finished(result)) => {
                if let Some(handle) = worker.take() {
                    let _ = handle.join();
                }
                busy = false;
                let outcome = classify_result(result);
                exit = outcome.code;
                installed = outcome.installed;
                let diag = if outcome.read_diag {
                    payload::read_install_diag(outcome.code, attempt_started_unix)
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                notify(outcome.stage, outcome.code, &diag);
            }
            _ => {}
        }
    });
    if let Some(handle) = worker {
        let _ = handle.join();
    }
    drop(view);
    drop(context);
    drop(window);
    drop(events);
    drop(profile);
    Ok(exit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_fits_the_work_area_and_is_full_size_wherever_it_can_be() {
        for (area, scale, expected) in [
            ((1366, 728), 1., (480, 424)),
            ((1366, 708), 1.5, (720, 636)),
            ((1920, 1040), 2., (960, 848)),
            ((1366, 848), 2., (960, 848)),
            // 768 px high at 200 %: without and with the taskbar.
            ((1366, 768), 2., (869, 768)),
            ((1366, 672), 2., (761, 672)),
            ((400, 2000), 1., (400, 353)),
        ] {
            let size = fit(PhysicalSize::new(area.0, area.1), scale);
            assert_eq!((size.width, size.height), expected, "{area:?} at {scale}");
        }
    }

    #[test]
    fn only_the_embedded_initial_navigation_is_allowed() {
        for first in ["about:blank", "data:text/html;charset=utf-8;base64,WA=="] {
            let allow = initial_document();
            assert!(allow(first.into()));
            assert!(!allow(first.into()));
            assert!(!allow("https://example.org/".into()));
        }
        for blocked in [
            "file:///setup",
            "https://example.org/",
            "javascript:alert(1)",
        ] {
            assert!(!initial_document()(blocked.into()));
        }
    }

    #[test]
    #[ignore = "requires an interactive Windows session and WebView2 Runtime"]
    fn native_webview_profile_loads_choices() {
        use std::time::{Duration, Instant};
        use tao::platform::windows::EventLoopBuilderExtWindows;

        let profile = platform::TempDir::webview().unwrap();
        let path = profile.path().to_owned();
        let mut events = EventLoopBuilder::<bool>::with_user_event()
            .with_any_thread(true)
            .build();
        let window = WindowBuilder::new()
            .with_visible(false)
            .with_decorations(false)
            .with_resizable(false)
            .with_inner_size(SIZE)
            .build(&events)
            .unwrap();
        window.set_inner_size(SIZE);
        let mut context = WebContext::new(Some(path.clone()));
        let sender = events.create_proxy();
        let page = html("ko", "TailnetDesk").unwrap().replace(
            "</script>",
            r#"
            const bounds = document.body.getBoundingClientRect();
            window.ipc.postMessage(
                Math.abs(bounds.width - innerWidth) <= 1 &&
                Math.abs(bounds.height - innerHeight) <= 1 &&
                !document.getElementById('choices').hidden &&
                !document.getElementById('consent').checked &&
                !document.getElementById('shortcut').checked &&
                document.getElementById('autoLaunch').checked &&
                document.getElementById('primary').textContent === '설치'
                ? 'ready' : 'invalid');
            </script>"#,
        );
        let view = WebViewBuilder::new_with_web_context(&mut context)
            .with_html(page)
            .with_navigation_handler(initial_document())
            .with_ipc_handler(move |ipc| {
                let _ = sender.send_event(ipc.body() == "ready");
            })
            .build(&window)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(35);
        let mut ready = false;
        events.run_return(|event, _, flow| {
            if let Event::UserEvent(ok) = event {
                ready = ok;
                *flow = ControlFlow::Exit;
            } else if Instant::now() >= deadline {
                *flow = ControlFlow::Exit;
            } else {
                *flow = ControlFlow::WaitUntil(deadline);
            }
        });
        drop(view);
        drop(context);
        drop(window);
        drop(events);
        drop(profile);
        assert!(ready, "WebView2 did not report a usable choices screen");
        assert!(!path.exists());
    }

    #[test]
    fn document_nonce_is_fresh_and_bound_to_both_embedded_blocks() {
        let page = html("ko", "TailnetDesk").unwrap();
        let other = html("ko", "TailnetDesk").unwrap();
        let nonce = page
            .split_once("script-src 'nonce-")
            .unwrap()
            .1
            .split_once('\'')
            .unwrap()
            .0;
        assert_eq!(nonce.len(), 32);
        assert!(nonce.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(!other.contains(nonce));
        assert!(page.contains(&format!("style-src 'nonce-{nonce}'")));
        for tag in ["style", "script"] {
            assert_eq!(
                page.matches(&format!("<{tag} nonce=\"{nonce}\">")).count(),
                1
            );
        }
        assert_eq!(page.matches(nonce).count(), 4);
        assert!(!page.contains("unsafe-inline"));
        assert!(!page.contains("__NONCE__"));
    }

    #[test]
    fn html_and_js_literals_never_interpolate_markup() {
        let attack = "</script><script>&\\\"\n\u{2028}\u{2029}";
        let value = literal(attack);
        assert_eq!(serde_json::from_str::<String>(&value).unwrap(), attack);
        assert!(!value.contains(['<', '>', '&', '\n', '\u{2028}', '\u{2029}']));
        let page = html("ko", attack).unwrap();
        assert_eq!(page.matches("</script>").count(), 1);
        assert!(page.contains(&value));
        assert!(!page.contains("__PATH__"));
    }
    #[test]
    fn remote_uac_requires_opt_in() {
        let page = html("en", "TailnetDesk").unwrap();
        let input = page
            .split_once(r#"<input id="consent""#)
            .unwrap()
            .1
            .split('>')
            .next()
            .unwrap();
        assert!(!input.contains("checked"));
        let js = include_str!("wizard.js");
        for expected in [
            "기본으로 꺼져 있습니다",
            "off by default",
            "默认关闭",
            "既定でオフです",
        ] {
            assert!(js.contains(expected), "missing opt-in wording: {expected}");
        }
        for stale in ["기본으로 켜져", "on by default", "默认开启", "既定で有効"] {
            assert!(!js.contains(stale), "stale default-on wording: {stale}");
        }
    }

    #[test]
    fn only_typed_choices_cross_ipc() {
        assert!(matches!(
            serde_json::from_str::<Action>(
                r#"{"action":"install","optIn":true,"desktopShortcut":false}"#
            ),
            Ok(Action::Install {
                opt_in: true,
                desktop_shortcut: false
            })
        ));
        for input in [
            r#"{"action":"install"}"#,
            r#"{"action":"install","optIn":false,"desktopShortcut":true,"args":"/S"}"#,
            r#"{"action":"exec"}"#,
        ] {
            assert!(serde_json::from_str::<Action>(input).is_err());
        }
    }

    #[test]
    fn exit_codes_map_to_expected_stages_and_reboot_is_never_installed() {
        assert_eq!(INITIAL_CANCEL_EXIT, payload::CANCELLED);
        assert_eq!(INITIAL_CANCEL_EXIT, 1223);

        let cases = [
            (Ok(0), "done", 0, true, false),
            (Ok(1), "failed", 1, false, false),
            (Ok(2), "failed", 2, false, false),
            (Ok(payload::THIRD_PARTY_LOCK), "locked", 40, false, true),
            (
                Ok(payload::OTHER_SESSION_LOCK),
                "otherSession",
                41,
                false,
                true,
            ),
            (
                Ok(payload::SERVICE_STOP_TIMEOUT),
                "serviceStopTimeout",
                42,
                false,
                true,
            ),
            (
                Ok(payload::SERVICE_BACKUP_STATE),
                "serviceBackupError",
                43,
                false,
                true,
            ),
            (
                Ok(payload::GUI_HASH_MISMATCH),
                "guiHashMismatch",
                44,
                false,
                true,
            ),
            (
                Ok(payload::ACCESS_OR_POLICY),
                "accessError",
                45,
                false,
                true,
            ),
            (
                Ok(payload::NEWER_INSTALLED),
                "newerInstalled",
                46,
                false,
                false,
            ),
            (
                Ok(payload::MSI_INSTALLED),
                "msiInstalled",
                1638,
                false,
                false,
            ),
            (Ok(payload::CANCELLED), "cancelled", 1223, false, false),
            (Err(Failure::Missing), "missing", 1619, false, false),
            (Ok(1619), "missing", 1619, false, false),
            (Ok(payload::REBOOT), "reboot", 3010, false, true),
            (Err(Failure::Integrity), "integrity", 23, false, false),
            (Ok(23), "integrity", 23, false, false),
            (Err(Failure::Extract), "extract", 110, false, false),
            (Ok(110), "extract", 110, false, false),
            (Err(Failure::Start), "startError", 193, false, false),
            (Ok(193), "startError", 193, false, false),
            (Err(Failure::Wait), "failed", 1603, false, false),
            (Ok(1603), "failed", 1603, false, false),
        ];
        for (input, stage, code, installed, read_diag) in cases {
            let outcome = classify_result(input);
            assert_eq!(outcome.stage, stage, "stage mismatch for {input:?}");
            assert_eq!(outcome.code, code, "code mismatch for {input:?}");
            assert_eq!(
                outcome.installed, installed,
                "installed mismatch for {input:?}"
            );
            assert_eq!(
                outcome.read_diag, read_diag,
                "read_diag mismatch for {input:?}"
            );
        }

        // Explicitly assert 3010 is pending/retryable, not installed or done.
        let reboot = classify_result(Ok(3010));
        assert_eq!(reboot.stage, "reboot");
        assert!(!reboot.installed);
    }

    #[test]
    fn update_script_safely_escapes_diag_payload() {
        let hostile = r#"evil.exe"); alert(1); </script>&<>"#;
        let script = update_script("locked", 40, hostile);
        assert!(script.starts_with(r#"window.setupUpdate("locked", 40, ""#));
        assert!(script.ends_with(")"));
        assert!(!script.contains("</script>"));
        assert!(!script.contains(['<', '>', '&']));
        let diag_json = script
            .strip_prefix(r#"window.setupUpdate("locked", 40, "#)
            .unwrap()
            .strip_suffix(')')
            .unwrap();
        assert_eq!(serde_json::from_str::<String>(diag_json).unwrap(), hostile);
    }

    #[test]
    fn wizard_script_keeps_reboot_out_of_success_and_defines_all_error_stages() {
        let js = include_str!("wizard.js");
        assert!(js.contains("const success = stage === 'done';"));
        assert!(!js.contains("stage === 'done' || stage === 'reboot'"));
        assert!(!js.contains("innerHTML"));
        assert!(!js.contains("outerHTML"));
        for key in [
            "pending",
            "reboot",
            "holders",
            "locked",
            "otherSession",
            "serviceStopTimeout",
            "serviceBackupError",
            "guiHashMismatch",
            "accessError",
            "newerInstalled",
            "msiInstalled",
        ] {
            assert!(
                js.contains(&format!("{key}:")),
                "wizard.js missing localized key {key}"
            );
        }
    }

    #[test]
    fn finish_guard_delivers_result_once_and_reports_panic_as_wait_failure() {
        let (tx, rx) = std::sync::mpsc::channel();
        let guard = FinishGuard::new(move |result| {
            let _ = tx.send(result);
        });
        guard.finish(Ok(0));
        assert_eq!(rx.try_recv(), Ok(Ok(0)));
        assert!(rx.try_recv().is_err());

        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _guard = FinishGuard::new(move |result| {
                let _ = tx.send(result);
            });
            panic!("simulated setup panic");
        });
        assert!(handle.join().is_err());
        assert_eq!(rx.try_recv(), Ok(Err(Failure::Wait)));
        assert!(rx.try_recv().is_err());
    }
}
