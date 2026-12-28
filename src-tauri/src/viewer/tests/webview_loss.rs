//! Kill a real WebView2 and check that the windows return with the same session.
//! A separate identifier keeps the browser process away from an installed app.
use super::*;
use std::{
    process::Command,
    sync::mpsc,
    time::{Duration, Instant},
};
use webview2_com::CoTaskMemPWSTR;

const WAIT: Duration = Duration::from_secs(30);

fn wait_for<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < deadline, "Timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn browser_pid(app: &AppHandle, label: &str) -> Option<u32> {
    let (tx, rx) = mpsc::channel();
    app.get_webview_window(label)?
        .with_webview(move |webview| {
            let mut pid = 0;
            // SAFETY: Runs on the UI thread. A dead controller only returns an error.
            let read = unsafe {
                webview
                    .controller()
                    .CoreWebView2()
                    .and_then(|core| core.BrowserProcessId(&mut pid))
            };
            let _ = tx.send(read.is_ok().then_some(pid));
        })
        .ok()?;
    rx.recv_timeout(Duration::from_secs(5))
        .ok()?
        .filter(|pid| *pid != 0)
}

/// The page answers only when its renderer is alive and the app scripts ran.
fn page_ready(app: &AppHandle, label: &str) -> Option<()> {
    let (tx, rx) = mpsc::channel();
    app.get_webview_window(label)?
        .eval_with_callback("!!window.TD?.ipc?.isTauri", move |value| {
            let _ = tx.send(value);
        })
        .ok()?;
    (rx.recv_timeout(Duration::from_secs(1)).ok()? == "true").then_some(())
}

fn owner(app: &AppHandle) -> Option<(String, Vec<u32>)> {
    let state = app.state::<AppState>();
    let inner = state.lock().ok()?;
    let windows = &inner.viewer("s").ok()?.window_monitors;
    assert_eq!(windows.len(), 1);
    windows.iter().next().map(|(k, v)| (k.clone(), v.clone()))
}

fn crash_page(app: &AppHandle, label: &str) {
    app.get_webview_window(label)
        .unwrap()
        .with_webview(|webview| {
            let method = CoTaskMemPWSTR::from("Page.crash");
            let args = CoTaskMemPWSTR::from("{}");
            // SAFETY: Both strings outlive the call, which copies them.
            unsafe {
                let core = webview.controller().CoreWebView2().unwrap();
                let _ = core.CallDevToolsProtocolMethod(
                    *method.as_ref().as_pcwstr(),
                    *args.as_ref().as_pcwstr(),
                    None,
                );
            }
        })
        .unwrap();
}

fn exercise(app: &AppHandle, first: &str) {
    wait_for("the first pages", || {
        page_ready(app, "main").and_then(|()| page_ready(app, first))
    });
    let old_pid = browser_pid(app, first).unwrap();
    assert_eq!(browser_pid(app, "main"), Some(old_pid));

    let place = |label: &str| {
        let window = app.get_webview_window(label).unwrap();
        (
            window.outer_position().unwrap(),
            window.outer_size().unwrap(),
        )
    };
    let moved = tauri::PhysicalPosition::new(123, 145);
    let window = app.get_webview_window(first).unwrap();
    window.set_size(tauri::PhysicalSize::new(910, 620)).unwrap();
    window.set_position(moved).unwrap();
    let before = wait_for("the moved viewer", || {
        Some(place(first)).filter(|(position, _)| *position == moved)
    });

    // This is the reported failure: the shared browser process disappears.
    let killed = Command::new("taskkill")
        .args(["/F", "/PID", &old_pid.to_string()])
        .output()
        .unwrap();
    assert!(killed.status.success(), "{killed:?}");
    let second = wait_for("a replacement viewer", || {
        let (label, _) = owner(app)?;
        (label != first && app.get_webview_window(first).is_none()).then_some(label)
    });
    wait_for("the replacement pages", || {
        page_ready(app, "main").and_then(|()| page_ready(app, &second))
    });
    let new_pid = browser_pid(app, &second).unwrap();
    assert_ne!(new_pid, old_pid);
    assert_eq!(browser_pid(app, "main"), Some(new_pid));
    assert_eq!(
        owner(app).unwrap().1,
        [2, 0],
        "the monitors must not change"
    );
    assert_eq!(place(&second), before, "the window must not move");
    wait_for("the recovery to finish", || {
        (!crate::webview_guard::replacing()).then_some(())
    });

    // Only the crashed page is replaced while the browser process survives.
    crash_page(app, &second);
    let third = wait_for("a viewer after a page crash", || {
        let (label, _) = owner(app)?;
        (label != second && app.get_webview_window(&second).is_none()).then_some(label)
    });
    wait_for("the page after a crash", || page_ready(app, &third));
    assert_eq!(browser_pid(app, &third), Some(new_pid));
    assert_eq!(owner(app).unwrap().1, [2, 0]);
    let state = app.state::<AppState>();
    let inner = state.lock().unwrap();
    let session = inner.viewer("s").unwrap();
    assert_eq!(session.info.state, "connected");
    assert!(session.sender.as_ref().is_some_and(|tx| !tx.is_closed()));
}

#[test]
#[ignore = "requires an interactive Windows console and WebView2, kills its own WebView2 process"]
fn windows_and_session_survive_a_dead_webview() {
    let mut context = tauri::generate_context!();
    let identifier = format!("TailnetDesk-WebViewLoss-{:032x}", rand::random::<u128>());
    context.config_mut().identifier.clone_from(&identifier);
    for window in &mut context.config_mut().app.windows {
        window.visible = false;
        window.focus = false;
        window.skip_taskbar = true;
    }
    let state = AppState::default();
    let mut s = session();
    let (sender, _peer) = tokio::sync::mpsc::channel(256);
    s.sender = Some(sender);
    let first = s.allocate_window().unwrap();
    s.install_windows(
        WindowMonitors::from([(first.clone(), vec![2, 0])]),
        vec![2, 0],
    );
    state.lock().unwrap().viewers.insert("s".into(), s);

    let label = first.clone();
    let app = tauri::Builder::default()
        .any_thread()
        .manage(state)
        .on_window_event(|window, event| {
            // Same close handling as the app: an owned window would end the session.
            if matches!(event, tauri::WindowEvent::Destroyed) && window.label() != "main" {
                destroyed(window.app_handle(), window.label());
            }
        })
        .invoke_handler(tauri::generate_handler![
            crate::commands::get_ui_preferences,
            crate::viewer::get_session_info,
            crate::viewer::poll_viewer_frame,
        ])
        .setup(move |app| {
            crate::prepare_main(&app.get_webview_window("main").unwrap());
            build(app.handle(), "s", &label)?;
            Ok(())
        })
        .build(context)
        .unwrap();
    let folder = app.path().app_local_data_dir().unwrap();
    assert!(folder.ends_with(&identifier));

    let handle = app.handle().clone();
    let driver = std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            exercise(&handle, &first);
        }));
        // Destroy the windows first so WebView2 releases its data directory.
        for window in handle.webview_windows().into_values() {
            let _ = window.destroy();
        }
        std::thread::sleep(Duration::from_millis(500));
        handle.exit(i32::from(result.is_err()));
        result
    });
    let status = app.run_return(crate::handle_run_event);
    let result = driver.join().unwrap();
    // WebView2 can briefly retain handles after the event loop has exited.
    for _ in 0..300 {
        if !folder.exists() || std::fs::remove_dir_all(&folder).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
    assert_eq!(status, 0);
    assert!(!folder.exists(), "Temporary WebView2 profile still in use");
}
