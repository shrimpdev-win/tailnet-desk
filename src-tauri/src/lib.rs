mod actions;
mod autostart;
mod clipboard;
mod commands;
mod device_access;
mod display;
mod files;
mod native_theme;
pub mod state;
mod viewer;
mod window_icon;
mod window_move;

mod host;
mod storage;
mod transport;
use state::AppState;
use tauri::{
    menu::{Menu, MenuItem},
    tray::{TrayIcon, TrayIconBuilder},
    AppHandle, Manager, RunEvent, Wry,
};

pub(crate) fn apply_window_icon(window: &tauri::WebviewWindow) {
    let target = window.clone();
    let _ = window.run_on_main_thread(move || {
        if let Ok(hwnd) = target.hwnd() {
            window_icon::apply(windows::Win32::Foundation::HWND(hwnd.0));
        }
    });
}

struct HostStatus {
    item: MenuItem<Wry>,
    menu: Menu<Wry>,
    privacy: MenuItem<Wry>,
    icon: TrayIcon<Wry>,
}

fn tray_text(peer: Option<&str>, enabled: bool, waiting: bool, paused: bool) -> (String, String) {
    if let Some(name) = peer {
        // Windows treats '&' as a menu accelerator and limits tooltip length.
        let name: String = name.chars().filter(|c| !c.is_control()).take(50).collect();
        let status = if waiting {
            "재연결 대기"
        } else {
            "원격 제어 중"
        };
        let shield = if paused { " · 화면 가림" } else { "" };
        let label = format!("{status} ({name}{shield})");
        return (
            format!("TailnetDesk · {label}"),
            format!("{} · 끊기", label.replace('&', "&&")),
        );
    }
    let label = if enabled {
        "원격 허용 켜짐 · 끄기"
    } else {
        "원격 허용 꺼짐"
    };
    ("TailnetDesk".into(), label.into())
}

fn shutdown(app: &AppHandle) {
    app.state::<AppState>().shutdown_all_sessions();
    app.exit(0);
}

fn update_tray(app: &AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let state = handle.state::<AppState>();
        let (mut tooltip, label, hosting, paused) = match state.lock() {
            Ok(s) => {
                let session = s
                    .service_host
                    .as_ref()
                    .and_then(host::bridge::Snapshot::session_info);
                let session = if s.service_host.is_some() {
                    session.as_ref()
                } else {
                    s.host_session()
                };
                let paused = session.is_some_and(|v| v.privacy_paused);
                let (tooltip, label) = tray_text(
                    session.map(|v| v.peer_name.as_str()),
                    s.config().enabled,
                    session.is_some_and(|v| v.state == "reconnecting"),
                    paused,
                );
                (tooltip, label, session.is_some(), paused)
            }
            Err(_) => return,
        };
        if hosting && state.transfers.has_active_receive() {
            tooltip.push_str(" · 파일 수신 중");
        }
        if let Some(status) = handle.try_state::<HostStatus>() {
            let visible = status.menu.get("privacy").is_some();
            if hosting {
                let _ = status.privacy.set_text(if paused {
                    "클라이언트 화면 다시 보이기"
                } else {
                    "클라이언트 화면 가리기"
                });
                if !visible {
                    let _ = status.menu.insert(&status.privacy, 1);
                }
            } else if visible {
                let _ = status.menu.remove(&status.privacy);
            }
            let _ = status.item.set_text(label);
            let _ = status.icon.set_tooltip(Some(tooltip));
        }
    });
}

fn setup_tray(app: &mut tauri::App) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "창 열기", true, None::<&str>)?;
    let privacy = MenuItem::with_id(app, "privacy", "클라이언트 화면 가리기", true, None::<&str>)?;
    let status = MenuItem::with_id(app, "host", "원격 허용 꺼짐", true, None::<&str>)?;
    let exit = MenuItem::with_id(app, "exit", "종료", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &status, &exit])?;
    let mut tray = TrayIconBuilder::new().menu(&menu).tooltip("TailnetDesk");
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    let icon = tray
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.unminimize();
                    let _ = window.set_focus();
                }
            }
            "privacy" => {
                let handle = app.clone();
                tauri::async_runtime::spawn_blocking(move || host::bridge::privacy(&handle, None));
            }
            "host" => {
                let handle = app.clone();
                tauri::async_runtime::spawn_blocking(move || host::bridge::tray_action(&handle));
            }
            "exit" => shutdown(app),
            _ => {}
        })
        .build(app)?;
    app.manage(HostStatus {
        item: status,
        icon,
        privacy,
        menu,
    });
    Ok(())
}

pub fn run() {
    let mut context = tauri::generate_context!();
    // Set visibility before Tauri creates the window, avoiding a flash at sign-in.
    if std::env::args_os().any(|a| a == autostart::MINIMIZED) {
        if let Some(main) = context
            .config_mut()
            .app
            .windows
            .iter_mut()
            .find(|w| w.label == "main")
        {
            main.visible = false;
            main.focus = false;
        }
    }
    tauri::Builder::default()
        .manage(AppState::default())
        .setup(|app| {
            let mut prefs = storage::preferences(&storage::directory(app.handle())?);
            prefs.auto_start_with_windows = autostart::is_auto_start_enabled();
            viewer::magnet::MAGNETIC_SNAP
                .store(prefs.magnetic_snap, std::sync::atomic::Ordering::Release);
            app.state::<AppState>().lock()?.prefs = prefs;
            native_theme::refresh(app.handle())?;
            if let Some(main) = app.get_webview_window("main") {
                apply_window_icon(&main);
            }
            setup_tray(app)?;
            host::bridge::start(app.handle().clone());
            Ok(())
        })
        .on_window_event(|window, event| match event {
            tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Drop { paths, .. }) => {
                files::record_drop(&window.state::<AppState>(), window.label(), paths);
            }
            tauri::WindowEvent::Focused(true) if window.label().starts_with("viewer-") => {
                viewer::focused(window.app_handle(), window.label());
            }
            tauri::WindowEvent::Focused(false) if window.label().starts_with("viewer-") => {
                viewer::blur(window.app_handle(), window.label());
            }
            tauri::WindowEvent::Destroyed if window.label().starts_with("viewer-") => {
                viewer::destroyed(window.app_handle(), window.label());
            }
            tauri::WindowEvent::CloseRequested { api, .. } if window.label() == "main" => {
                let state = window.state::<AppState>();
                if state.lock().is_ok_and(|s| s.prefs.close_to_tray) {
                    api.prevent_close();
                    let _ = window.hide();
                } else {
                    shutdown(window.app_handle());
                }
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_app_state,
            commands::cancel_connect,
            commands::get_pending_approvals,
            commands::set_peer_alias,
            commands::set_peer_hidden,
            commands::set_hidden_peers,
            commands::set_magnetic_snap,
            commands::set_toolbar_click_only,
            commands::set_auto_start,
            commands::set_allow_uac_control,
            display::install_virtual_display,
            display::add_virtual_monitor,
            display::remove_virtual_monitor,
            files::pick_file_receive_dir,
            files::set_file_receive_dir,
            files::pick_and_send_files,
            files::host_pick::request_host_file,
            files::list_session_transfers,
            files::inbox::viewer_inbox,
            files::inbox::open_viewer_inbox,
            commands::refresh_peers,
            commands::ping_peer,
            commands::set_host_enabled,
            commands::set_unattended_pin,
            commands::respond_approval,
            device_access::get_device_access,
            device_access::set_remember_policy,
            device_access::revoke_remembered_device,
            device_access::remember_device,
            device_access::forget_device,
            commands::connect_peer,
            commands::disconnect_session,
            commands::disconnect_host_session,
            commands::set_host_privacy_paused,
            commands::set_allow_host_curtain,
            display::list_remote_display_modes,
            display::set_remote_display_mode,
            display::confirm_remote_display_mode,
            display::revert_remote_display_mode,
            display::set_remote_host_curtain,
            commands::send_session_control,
            commands::send_session_input,
            commands::sync_clipboard,
            clipboard::clipboard_push,
            clipboard::clipboard_pull,
            clipboard::set_clipboard_sync,
            commands::get_service_status,
            commands::get_virtual_display_status,
            viewer::open_viewer_window,
            viewer::close_viewer_window,
            viewer::get_session_info,
            viewer::poll_viewer_frame,
            viewer::set_session_monitors,
            viewer::set_window_monitors,
            actions::get_quick_actions,
            actions::save_quick_actions,
            actions::run_quick_action,
            window_move::window_move,
            storage::trust_peer_fingerprint,
            storage::revoke_peer_fingerprint,
            files::send_file_to_peer,
            files::cancel_file_transfer,
            files::open_downloads_folder,
            files::open_transfer_folder,
            files::reveal_remote_transfer,
            files::copy_transfer_path,
            commands::set_host_firewall,
            commands::get_ui_preferences,
            commands::update_ui_preferences,
            commands::update_viewer_toolbar,
        ])
        .build(context)
        .expect("Failed to initialize TailnetDesk")
        .run(|app, event| {
            if let RunEvent::Exit = event {
                app.state::<AppState>().shutdown_all_sessions();
            }
        });
}
