use crate::{
    payload::{self, Failure, Progress, REBOOT},
    platform,
};
use rand::{rngs::OsRng, RngCore};
use serde::Deserialize;
use std::error::Error;
use tao::{
    dpi::{LogicalSize, PhysicalPosition},
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    platform::{
        run_return::EventLoopExtRunReturn,
        windows::{IconExtWindows, WindowExtWindows},
    },
    window::{Icon, Theme, WindowBuilder},
};
use wry::{NewWindowResponse, WebContext, WebViewBuilder, WebViewBuilderExtWindows};

const SIZE: LogicalSize<f64> = LogicalSize::new(480., 336.);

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

fn literal(value: &str) -> String {
    serde_json::to_string(value)
        .expect("strings are serializable")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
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
        let origin = monitor.position();
        let screen = monitor.size();
        let size = window.outer_size();
        window.set_outer_position(PhysicalPosition::new(
            origin.x + screen.width.saturating_sub(size.width) as i32 / 2,
            origin.y + screen.height.saturating_sub(size.height) as i32 / 2,
        ));
    }
    window.set_inner_size(SIZE);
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
    let mut exit = 1602;
    let notify = |stage: &str, code: i32| {
        let _ = view.evaluate_script(&format!("window.setupUpdate({}, {code})", literal(stage)));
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
                *new_inner_size = SIZE.to_physical(scale_factor);
                window.set_inner_size(SIZE);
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
                    notify("launchError", 0);
                }
            }
            Event::UserEvent(Update::User(Action::Install {
                opt_in,
                desktop_shortcut,
            })) if !busy && !installed => {
                busy = true;
                notify("verify", 0);
                let proxy = updates.clone();
                let options = payload::Options {
                    opt_in,
                    desktop_shortcut,
                };
                match std::thread::Builder::new()
                    .name("setup".into())
                    .spawn(move || {
                        let result = payload::install(options, |p| {
                            let _ = proxy.send_event(Update::Stage(p));
                        });
                        let _ = proxy.send_event(Update::Finished(result));
                    }) {
                    Ok(handle) => worker = Some(handle),
                    Err(_) => {
                        busy = false;
                        exit = 1603;
                        notify("failed", exit);
                    }
                }
            }
            Event::UserEvent(Update::Stage(phase)) => notify(
                match phase {
                    Progress::Installing => "installing",
                    Progress::Service => "service",
                },
                0,
            ),
            Event::UserEvent(Update::Finished(result)) => {
                busy = false;
                exit = result.unwrap_or_else(Failure::code);
                installed = matches!(result, Ok(0 | REBOOT));
                notify(
                    match result {
                        Ok(0) => "done",
                        Ok(REBOOT) => "reboot",
                        Ok(payload::CANCELLED) => "cancelled",
                        Err(Failure::Missing) => "missing",
                        Err(Failure::Integrity) => "integrity",
                        Err(Failure::Extract) => "extract",
                        Err(Failure::Start) => "startError",
                        _ => "failed",
                    },
                    exit,
                );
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
}
