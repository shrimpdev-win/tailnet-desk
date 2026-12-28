//! Hidden WebView2 using the shipped viewer assets and Tauri's real IPC.
//! Register no peer discovery, host bridge, tray, storage or input sender.
use super::*;
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::PathBuf,
    sync::{mpsc, Arc, Mutex},
    time::Duration,
};
use tailnet_desk_protocol::DesktopKind;
use tauri::Emitter;
use windows::Win32::{
    Foundation::HWND,
    Graphics::Dwm::{
        DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_CLOAK, DWMWA_USE_IMMERSIVE_DARK_MODE,
    },
    UI::WindowsAndMessaging::{ShowWindow, SW_HIDE, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE},
};

const LABEL: &str = "viewer-s-w1";
const FILE_NAME: &str = "drop fixture.txt";
const FILE_BODY: &[u8] = b"synthetic viewer file";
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
    phase = 'monitor controls masked on held desktop';
    const visible = el => el.checkVisibility({ visibilityProperty: true });
    if (Array.from(document.querySelectorAll('.pane-badge, .ptag-toggle')).some(visible)) throw Error();
    phase = 'monitor removed after first subscription ACK';
    await invoke('check_startup_race');
    phase = 'ownership';
    const initial = await ipc.getSessionInfo('s', 2);
    if (initial.epoch !== 11 || initial.controllable || initial.windowMonitors.join() !== '2,0') throw Error();
    if (!await ipc.getSessionInfo('s', 1).then(() => false, () => true)) throw Error();
    phase = 'viewer metrics scope';
    const metrics = await ipc.getViewerMetrics('s', 2);
    if (metrics.rttMs !== null || metrics.queueP95Us !== null || metrics.powerSaving) throw Error();
    if (!await ipc.getViewerMetrics('s', 1).then(() => false, () => true) ||
        !await ipc.getViewerMetrics('race', null).then(() => false, () => true)) throw Error();
    phase = 'copied file approvals denied on held desktop';
    const declined = async command => {
      try { await command; } catch (error) { return String(error).startsWith('[td:clipboardFiles.changed]'); }
      return false;
    };
    if (!await declined(ipc.prepareCopiedFiles('s')) || !await declined(ipc.sendCopiedFiles('s', 'expired'))) throw Error();
    await ipc.discardCopiedFiles('s', 'expired');
    phase = 'move permissions';
    const outcome = await ipc.invoke('window_move', { sessionId: 's', operation: { kind: 'inspect', sourceId: 2 } });
    if (outcome.code !== 'forbidden') throw Error();
    phase = 'resume split desktop';
    await invoke('resume_fixture', { viewOnly: true, singleMonitor: false });
    await wait(() => viewerState().display === 'ready' && viewerState().winIds.join() === '0,2');
    phase = 'collapsed monitor controls from native preferences';
    const handle = TD.$('.pane[data-mon="2"] .ptag-toggle');
    if (!handle || handle.ariaExpanded !== 'false') throw Error();
    const controls = document.getElementById(handle.getAttribute('aria-controls'));
    if (!controls || !controls.inert || visible(controls)) throw Error();
    phase = 'monitor handle shows on approach';
    const centerY = el => {
      const rect = el.getBoundingClientRect();
      return rect.top + rect.height / 2;
    };
    document.dispatchEvent(new PointerEvent('pointermove', {
      clientX: handle.getBoundingClientRect().right + 8, clientY: centerY(handle),
      pointerType: 'mouse', pointerId: 1, isPrimary: true
    }));
    await wait(() => visible(handle) && !handle.inert);
    const foldedY = centerY(handle);
    phase = 'monitor drawer opens on click';
    handle.click();
    if (handle.ariaExpanded !== 'true' || controls.inert || !visible(controls)) throw Error();
    phase = 'monitor drawer stayed at its native handle position';
    if (Math.abs(centerY(controls) - foldedY) > 0.5) throw Error();
    phase = 'switch to a single monitor';
    await invoke('resume_fixture', { viewOnly: true, singleMonitor: true });
    await wait(() => viewerState().display === 'ready' && viewerState().winIds.join() === '0');
    const next = await ipc.getSessionInfo('s', 0);
    if (!next.viewOnly || next.epoch !== 13 || viewerState().activeMid !== 0 || viewerState().canInput) throw Error();
    phase = 'toolbar commands';
    if (TD.$('.pane-badge:not([hidden]), .ptag-toggle, #b-help')) throw Error();
    if (TD.$('#tb').inert) TD.$('#handle').click();
    TD.$('#b-custom').click();
    if (TD.$('#cpop').hidden || !TD.$('#handle').inert || TD.$('#cpop [role="checkbox"]')) throw Error();
    if (!TD.$('.cp-row[data-item="file"] .cp-visibility')) throw Error();
    TD.$('.cp-it[data-v="file"]').click();
    if (TD.$('#fcard').hidden || TD.$('#file-sent').hidden || TD.$('#file-received').hidden ||
        !TD.$('#file-send').disabled) throw Error();
    phase = 'file manager with collapsed toolbar';
    await invoke('resume_fixture', { viewOnly: false, singleMonitor: true });
    await wait(() => !TD.$('#file-send').disabled);
    const card = TD.$('#fcard');
    let closed = false;
    const observer = new MutationObserver(changes => {
      if (changes.some(change => change.oldValue === null)) closed = true;
    });
    observer.observe(card, { attributeFilter: ['hidden'], attributeOldValue: true });
    const open = () => !closed && !card.hidden && card.checkVisibility() && !card.closest('[inert]');
    if (!TD.$('#tb').inert) TD.$('#b-collapse').click();
    window.dispatchEvent(new Event('blur'));
    if (!TD.$('#tb').inert || !open()) throw Error();
    await wait(() => {
      const { left, bottom } = card.getBoundingClientRect();
      return left >= 0 && left <= 24 && bottom <= innerHeight && innerHeight - bottom <= 24;
    });
    phase = 'remote pointer must not dismiss the file manager';
    const canvas = TD.$('canvas.rc');
    const pointer = (type, x, buttons) => canvas.dispatchEvent(new PointerEvent(type, {
      bubbles: true, clientX: x, clientY: 100, buttons, pointerType: 'mouse', pointerId: 1, isPrimary: true
    }));
    pointer('pointerdown', 280, 1);
    pointer('pointermove', 350, 1);
    pointer('pointerup', 350, 0);
    if (!open() || TD.$('#file-received').ariaSelected !== 'true') throw Error();
    TD.$('#file-sent').click();
    if (TD.$('#sent-panel').hidden || !open()) throw Error();
    phase = 'native drag enter';
    const rect = card.getBoundingClientRect();
    const position = { x: Math.round((rect.left + rect.width / 2) * devicePixelRatio),
                       y: Math.round((rect.top + rect.height / 2) * devicePixelRatio) };
    await invoke('drag_fixture', { position, dropping: false });
    await wait(() => card.classList.contains('drop-ready'));
    if (!open() || !TD.$('#drop').hidden) throw Error();
    phase = 'native drop and file offer';
    const [id, path] = await invoke('drag_fixture', { position, dropping: true });
    await wait(() => !card.classList.contains('drop-ready') && TD.$('#received-list .fbar'));
    const row = TD.$('#received-list .frow');
    if (TD.$('#file-received').ariaSelected !== 'true') throw Error();
    if (!open() || row.dataset.tid !== id || row.querySelector('.fr-name').textContent !== 'drop fixture.txt') throw Error();
    phase = 'single-use drop permission';
    const denied = await ipc.sendFileToPeer('s', path).then(() => false,
      e => ipc.rawErr(e).startsWith('Drop a local file into this window'));
    if (!denied || (await ipc.listSessionTransfers('s')).length !== 1) throw Error();
    phase = 'file manager after cancellation';
    if (!await ipc.cancelFileTransfer(id)) throw Error();
    await wait(() => TD.$('#received-list .frow.cancelled'));
    if (!open()) throw Error();
    phase = 'file manager shows the actual receive failure';
    const [nextId] = await invoke('drag_fixture', { position, dropping: true });
    if (nextId === id) throw Error();
    await invoke('decline_fixture', { transferId: nextId });
    const expected = ipc.errText('Download unavailable');
    await wait(() => TD.$('#received-list .frow.failed .fr-meta')?.textContent.includes(expected));
    if (!open() || TD.$('#received-list .frow.failed').dataset.tid !== nextId) throw Error();
    observer.disconnect();
    TD.$('#bd-hide').click();
    if (!card.hidden) throw Error();
    phase = 'toolbar help';
    if (TD.$('#tb').inert) TD.$('#handle').click();
    TD.$('#b-custom').click();
    TD.$('.cp-help').click();
    if (TD.$('#hpop').hidden) throw Error();
    phase = 'dark and light captions';
    const root = document.documentElement;
    await wait(() => root.dataset.theme === 'dark');
    for (const theme of ['dark', 'light', 'dark', 'system']) {
      phase = 'native title ' + theme;
      await invoke('set_fixture_theme', { theme });
      await wait(() => root.dataset.themePref === theme && (theme === 'system' || root.dataset.theme === theme));
      const [nativeDark, immersive] = await invoke('read_fixture_caption');
      if (theme !== 'system' && !matchMedia('(forced-colors: active)').matches) {
        if (nativeDark !== (theme === 'dark') || (immersive !== null && nativeDark !== immersive)) throw Error();
      }
    }
    phase = 'minimized and restored stream';
    await invoke('check_minimize_restore');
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
async fn check_minimize_restore(window: WebviewWindow, state: State<'_, AppState>) -> R<()> {
    let (tx, mut peer) = tokio::sync::mpsc::channel(4);
    {
        let mut inner = state.lock()?;
        let s = inner.session("s")?;
        s.display_acked_epoch = s.display_epoch;
        s.sender = Some(tx);
    }
    let show = |mode| -> R<()> {
        let handle = window.hwnd().map_err(|e| e.to_string())?.0 as isize;
        window
            .run_on_main_thread(move || {
                // SAFETY: Only the test window is managed. DWM cloaks it before
                // changing its show state; neither operation activates the window.
                unsafe {
                    let hwnd = HWND(handle as *mut _);
                    if mode == SW_SHOWMINNOACTIVE {
                        let cloak = 1u32;
                        DwmSetWindowAttribute(
                            hwnd,
                            DWMWA_CLOAK,
                            std::ptr::from_ref(&cloak).cast(),
                            size_of::<u32>() as u32,
                        )
                        .expect("cloak the isolated test window");
                    }
                    let _ = ShowWindow(hwnd, mode);
                }
            })
            .map_err(|e| e.to_string())
    };
    for (mode, expected) in [(SW_SHOWMINNOACTIVE, 1), (SW_SHOWNOACTIVATE, 60)] {
        let start = std::time::Instant::now();
        show(mode)?;
        // This isolated session has no socket supervisor. Drive the same retry
        // tick without simulating the native window notifications themselves.
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        let received = tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                tokio::select! {
                    message = peer.recv() => return Ok::<_, String>(message),
                    _ = tick.tick() => state.lock()?.session("s")?.retry_keyframe(),
                }
            }
        })
        .await
        .map_err(|_| format!("Timed out waiting for {expected} FPS"))??;
        if expected == 1 && start.elapsed() < Duration::from_secs(3) {
            return Err("Power saving started before the grace period".into());
        }
        if !matches!(received, Some(WireMessage::SessionControl(ControlCommand::SetQuality { target_fps, .. })) if target_fps == expected)
        {
            return Err(format!("Missing window quality change to {expected} FPS"));
        }
    }
    show(SW_HIDE)?;
    if !matches!(
        peer.try_recv(),
        Ok(WireMessage::SessionControl(ControlCommand::RequestKeyframe))
    ) {
        return Err("Missing refresh after restore".into());
    }
    Ok(())
}

#[tauri::command]
fn set_fixture_theme(app: AppHandle, state: State<'_, AppState>, theme: String) {
    // No settings are written. Broadcast the same event as the launcher.
    let prefs = {
        let mut inner = state.lock().unwrap();
        inner.prefs.theme = theme;
        inner.window_preferences(LABEL)
    };
    crate::native_theme::refresh(&app).unwrap();
    app.emit("tailnet://ui-preferences-changed", prefs).unwrap();
}

#[tauri::command]
fn read_fixture_caption(window: WebviewWindow) -> (bool, Option<bool>) {
    let native_dark = window.theme().unwrap() == tauri::Theme::Dark;
    let hwnd = window.hwnd().unwrap();
    let mut dark = 0_u32;
    // SAFETY: The window is alive and the output is a writable Win32 BOOL.
    let result = unsafe {
        DwmGetWindowAttribute(
            HWND(hwnd.0),
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            std::ptr::from_mut(&mut dark).cast(),
            size_of::<u32>() as u32,
        )
    };
    let immersive = result.is_ok().then_some(dark != 0);
    println!("WebView2 dark title bar: native={native_dark}, DWM={immersive:?}");
    (native_dark, immersive)
}

#[tauri::command]
fn resume_fixture(
    app: AppHandle,
    state: State<'_, AppState>,
    view_only: bool,
    single_monitor: bool,
) {
    let info = {
        let mut inner = state.lock().unwrap();
        let s = inner.session("s").unwrap();
        s.display_epoch += 1;
        s.info.view_only = view_only;
        s.viewer_desktop(DesktopKind::Default, true, false);
        if single_monitor {
            s.install_windows(WindowMonitors::from([(LABEL.into(), vec![0])]), vec![0]);
        }
        s.info.clone()
    };
    session_changed(&app, &info);
}

#[tauri::command]
async fn check_startup_race(app: AppHandle, state: State<'_, AppState>) -> R<()> {
    let mut startup = session();
    let (sender, mut peer) = tokio::sync::mpsc::channel(8);
    startup.info.session_id = "race".into();
    startup.sender = Some(sender);
    startup.viewer_desktop(DesktopKind::Default, true, false);
    state.lock()?.viewers.insert("race".into(), startup);

    let acknowledge = async {
        while let Some(message) = peer.recv().await {
            if let WireMessage::SessionControl(ControlCommand::SetActiveMonitors { monitor_ids }) =
                message
            {
                // Reproduce the packet reader receiving a topology change before
                // the window task can acquire the lock to commit its first layout.
                let mut inner = state.lock()?;
                let s = inner.session("race")?;
                s.apply_subscription(monitor_ids.clone())?;
                s.change
                    .take()
                    .ok_or("No pending layout")?
                    .send(Ok(monitor_ids))
                    .map_err(|_| "Lost layout response")?;
                s.info.monitors.retain(|m| m.id == 0);
                reconcile_layout(s, &[0]);
                return Ok::<_, String>(());
            }
        }
        Err("Missing subscription".into())
    };
    let (result, ack) = tokio::join!(
        change(&app, "main", "race", Change::Open(Some(vec![0, 1]))),
        tokio::time::timeout(Duration::from_secs(5), acknowledge)
    );
    ack.map_err(|_| "Missing subscription")??;
    let mut inner = state.lock()?;
    let s = inner.session("race")?;
    if result.is_ok() || s.info.state != "connected" || !s.window_monitors.is_empty() {
        return Err("Stale layout must leave the first viewer available for retry".into());
    }
    let retry = plan(s, "main", Change::Open(None))?;
    if retry.windows.len() != 1 || !retry.windows.values().any(|ids| ids.as_slice() == [0]) {
        return Err("Default monitor unavailable".into());
    }
    inner.viewers.remove("race");
    Ok(())
}

struct DropFixture {
    file: PathBuf,
    peer: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<WireMessage>>,
}

#[tauri::command]
fn decline_fixture(app: AppHandle, transfer_id: String) -> R<()> {
    crate::files::handle(
        &app,
        "s",
        WireMessage::FileAccept {
            transfer_id,
            accepted: false,
            saved_name: None,
            reason: Some(tailnet_desk_protocol::transfer_reason::DESTINATION.into()),
            diag: None,
        },
    )
}

#[tauri::command]
async fn drag_fixture(
    window: WebviewWindow,
    fixture: State<'_, DropFixture>,
    position: tauri::PhysicalPosition<f64>,
    dropping: bool,
) -> R<Option<(String, PathBuf)>> {
    // Mirror Tauri's labeled WebviewWindow events. Only Rust chooses the file.
    let paths = std::slice::from_ref(&fixture.file);
    let event = if dropping {
        crate::files::record_drop(&window.state::<AppState>(), window.label(), paths);
        "tauri://drag-drop"
    } else {
        "tauri://drag-enter"
    };
    window
        .emit_to(
            window.label(),
            event,
            serde_json::json!({ "paths": paths, "position": position }),
        )
        .map_err(|err| err.to_string())?;
    if !dropping {
        return Ok(None);
    }
    // The in-memory peer never accepts an offer, so no TLS connection starts.
    let mut peer = fixture.peer.lock().await;
    let offer = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            match peer.recv().await {
                Some(WireMessage::FileCancel { .. }) => continue,
                message => return message,
            }
        }
    })
    .await
    .map_err(|_| "Timed out waiting for a file offer")?;
    match offer {
        Some(WireMessage::FileOffer {
            transfer_id,
            file_name,
            size_bytes,
            sha256_hex,
            ..
        }) if file_name == FILE_NAME
            && size_bytes == FILE_BODY.len() as u64
            && sha256_hex == format!("{:x}", Sha256::digest(FILE_BODY)) =>
        {
            Ok(Some((transfer_id, fixture.file.clone())))
        }
        _ => Err("Unexpected file offer".into()),
    }
}

#[test]
#[ignore = "requires an interactive Windows console and WebView2, uses synthetic session data"]
fn isolated_viewer_webview_uses_native_snapshots() {
    let mut context = tauri::generate_context!();
    context.config_mut().app.windows.clear();
    let state = AppState::default();
    let mut s = session();
    let (sender, peer) = tokio::sync::mpsc::channel(4);
    s.sender = Some(sender);
    s.endpoint = Some((([127, 0, 0, 1], 0).into(), "fixture".into()));
    s.display_epoch = 11;
    // A blocked elevated window on an otherwise accessible desktop is not a held desktop.
    s.viewer_desktop(DesktopKind::Default, false, false);
    s.install_windows(
        WindowMonitors::from([(LABEL.into(), vec![2, 0])]),
        vec![2, 0],
    );
    {
        let mut inner = state.lock().unwrap();
        inner.prefs.theme = "dark".into();
        inner.prefs.monitor_bar_collapsed = true;
        inner.viewers.insert("s".into(), s);
    }

    let root = std::env::temp_dir().canonicalize().unwrap();
    let folder = root.join(format!(
        "TailnetDesk-WebViewTest-{:032x}",
        rand::random::<u128>()
    ));
    fs::create_dir(&folder).unwrap();
    let profile = folder.join("profile");
    fs::create_dir(&profile).unwrap();
    let file = folder.join(FILE_NAME);
    fs::write(&file, FILE_BODY).unwrap();
    let verdict = Verdict::default();
    let app = tauri::Builder::default()
        .any_thread()
        .manage(state.clone())
        .manage(DropFixture {
            file,
            peer: tokio::sync::Mutex::new(peer),
        })
        .manage(verdict.clone())
        .on_window_event(|window, event| {
            if matches!(
                event,
                tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Moved(_)
            ) {
                visibility_changed(window);
            }
        })
        .invoke_handler(tauri::generate_handler![
            crate::commands::get_ui_preferences,
            crate::viewer::get_session_info,
            crate::viewer::get_viewer_metrics,
            crate::viewer::poll_viewer_frame,
            crate::window_move::window_move,
            crate::files::list_session_transfers,
            crate::files::send_file_to_peer,
            crate::files::copied::prepare_copied_files,
            crate::files::copied::send_copied_files,
            crate::files::copied::discard_copied_files,
            crate::files::cancel_file_transfer,
            check_startup_race,
            check_minimize_restore,
            drag_fixture,
            decline_fixture,
            set_fixture_theme,
            read_fixture_caption,
            resume_fixture,
            finish_fixture
        ])
        .setup(move |app| {
            WebviewWindowBuilder::new(
                app,
                LABEL,
                WebviewUrl::App("viewer.html?sessionId=s&monitorId=2".into()),
            )
            .theme(crate::native_theme::preferred("dark"))
            .data_directory(profile)
            .visible(false)
            .focused(false)
            .skip_taskbar(true)
            .inner_size(960., 640.)
            .initialization_script(SCRIPT)
            .build()?;
            crate::native_theme::refresh(app.handle())?;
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
    state.transfers.stop_session("s");
    let _ = stop.send(());
    timer.join().unwrap();
    // WebView2 can briefly retain handles after the event loop has exited.
    let mut last_error = None;
    for _ in 0..450 {
        let path = folder.canonicalize().unwrap();
        assert_eq!(path, folder);
        assert_eq!(path.parent(), Some(root.as_path()));
        match fs::remove_dir_all(path) {
            Ok(()) => break,
            Err(e) => last_error = Some(e),
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        !folder.exists(),
        "Temporary WebView2 profile still in use ({last_error:?}), last phase {:?}",
        verdict.lock().unwrap()
    );
    assert_eq!(status, 0, "WebView2 did not report the fixture result");
    assert_eq!(verdict.lock().unwrap().as_deref(), Some("passed"));
}
