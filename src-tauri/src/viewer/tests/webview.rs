//! Hidden WebView2 using the shipped viewer assets and Tauri's real IPC.
//! Register no peer discovery, host bridge, tray, storage or input sender.
use super::*;
use std::{
    fs,
    sync::{mpsc, Arc, Mutex},
    time::Duration,
};
use tailnet_desk_protocol::DesktopKind;

const LABEL: &str = "viewer-s-w1";
const SCRIPT: &str = r#"
window.addEventListener('DOMContentLoaded', async () => {
  const invoke = window.__TAURI_INTERNALS__.invoke;
  const wait = async check => {
    for (let i = 0; i < 40; ++i) {
      if (check()) return;
      await new Promise(resolve => setTimeout(resolve, 100));
    }
    throw Error();
  };
  let phase = 'load';
  try {
    await wait(() => window.TD?.viewerState?.().display === 'desktopHeld');
    const { ipc, viewerState } = TD;
    const state = viewerState();
    if (!ipc.isTauri || state.canInput || state.activeMid !== 2 || state.winIds.join() !== '0,2') throw Error();
    phase = 'ownership';
    const initial = await ipc.getSessionInfo('s', 2);
    if (initial.epoch !== 11 || initial.controllable || initial.windowMonitors.join() !== '2,0') throw Error();
    if (!await ipc.getSessionInfo('s', 1).then(() => false, () => true)) throw Error();
    phase = 'move permissions';
    const outcome = await ipc.invoke('window_move', { sessionId: 's', operation: { kind: 'inspect', sourceId: 2 } });
    if (outcome.code !== 'forbidden') throw Error();
    phase = 'resume';
    await invoke('resume_fixture');
    await wait(() => viewerState().display === 'ready' && viewerState().winIds.join() === '0');
    const next = await ipc.getSessionInfo('s', 0);
    if (!next.viewOnly || next.epoch !== 12 || viewerState().activeMid !== 0 || viewerState().canInput) throw Error();
    phase = 'passed';
  } finally {
    await invoke('finish_fixture', { phase });
  }
}, { once: true });
"#;

type Verdict = Arc<Mutex<Option<String>>>;

#[tauri::command]
fn finish_fixture(window: WebviewWindow, verdict: State<'_, Verdict>, phase: String) {
    *verdict.lock().unwrap() = Some(phase);
    // Destroy the last window before leaving the event loop so WebView2
    // releases its data directory even when no page was ever shown.
    window.destroy().unwrap();
}

#[tauri::command]
fn resume_fixture(app: AppHandle, state: State<'_, AppState>) {
    let info = {
        let mut inner = state.lock().unwrap();
        let s = inner.session("s").unwrap();
        s.display_epoch = 12;
        s.info.view_only = true;
        s.viewer_desktop(DesktopKind::Default, true, false);
        s.install_windows(WindowMonitors::from([(LABEL.into(), vec![0])]), vec![0]);
        s.info.clone()
    };
    session_changed(&app, &info);
}

#[test]
#[ignore = "requires an interactive Windows console and WebView2, uses synthetic session data"]
fn isolated_viewer_webview_uses_native_snapshots() {
    let mut context = tauri::generate_context!();
    context.config_mut().app.windows.clear();
    let state = AppState::default();
    let mut s = session();
    s.display_epoch = 11;
    s.viewer_desktop(DesktopKind::Default, false, true);
    s.install_windows(
        WindowMonitors::from([(LABEL.into(), vec![2, 0])]),
        vec![2, 0],
    );
    state.lock().unwrap().viewers.insert("s".into(), s);

    let root = std::env::temp_dir().canonicalize().unwrap();
    let folder = root.join(format!(
        "TailnetDesk-WebViewTest-{:032x}",
        rand::random::<u128>()
    ));
    fs::create_dir(&folder).unwrap();
    let profile = folder.clone();
    let verdict = Verdict::default();
    let app = tauri::Builder::default()
        .any_thread()
        .manage(state)
        .manage(verdict.clone())
        .invoke_handler(tauri::generate_handler![
            crate::commands::get_ui_preferences,
            crate::viewer::get_session_info,
            crate::viewer::poll_viewer_frame,
            crate::window_move::window_move,
            resume_fixture,
            finish_fixture
        ])
        .setup(move |app| {
            WebviewWindowBuilder::new(
                app,
                LABEL,
                WebviewUrl::App("viewer.html?sessionId=s&monitorId=2".into()),
            )
            .data_directory(profile)
            .visible(false)
            .focused(false)
            .skip_taskbar(true)
            .inner_size(960., 640.)
            .initialization_script(SCRIPT)
            .build()?;
            Ok(())
        })
        .build(context)
        .unwrap();
    let watchdog = app.handle().clone();
    let (stop, wait) = mpsc::channel();
    let timer = std::thread::spawn(move || {
        if wait.recv_timeout(Duration::from_secs(90)).is_err() {
            watchdog.exit(1);
        }
    });
    let status = app.run_return(|_, _| {});
    let _ = stop.send(());
    timer.join().unwrap();
    // WebView2 can briefly retain handles after the event loop has exited.
    for _ in 0..100 {
        let path = folder.canonicalize().unwrap();
        assert_eq!(path, folder);
        assert_eq!(path.parent(), Some(root.as_path()));
        if fs::remove_dir_all(path).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        !folder.exists(),
        "Temporary WebView2 profile still in use, last phase {:?}",
        verdict.lock().unwrap()
    );
    assert_eq!(status, 0, "WebView2 did not report the fixture result");
    assert_eq!(verdict.lock().unwrap().as_deref(), Some("passed"));
}
