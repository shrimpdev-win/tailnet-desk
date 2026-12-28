mod actions;
mod autostart;
mod clipboard;
mod commands;
mod device_access;
mod diag_export;
mod display;
mod files;
mod focus;
mod native_theme;
mod owner_check;
mod preferences;
mod prelogin;
mod settings_access;
mod single_instance;
pub mod state;
mod update_check;
mod viewer;
mod webview_guard;
mod window_icon;
mod window_move;

mod host;
mod storage;
mod text;
mod transport;
use host::bridge::{Click, HostOffer, Hoster, PrivacyOffer};
use state::AppState;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicIsize, Ordering},
        mpsc::SyncSender,
        Mutex, OnceLock, PoisonError,
    },
};
use tauri::{
    menu::{Menu, MenuItem},
    tray::{TrayIcon, TrayIconBuilder},
    AppHandle, Emitter, Manager, RunEvent, WebviewWindowBuilder, Wry,
};
use text::Lang;

static BYPASS_CLOSE_TO_TRAY: AtomicBool = AtomicBool::new(false);
static MAIN_APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);
static MAIN_ORIG_WNDPROC: AtomicIsize = AtomicIsize::new(0);

fn should_hide_to_tray(close_to_tray: bool, bypass_close_to_tray: bool) -> bool {
    close_to_tray && !bypass_close_to_tray
}

#[cfg(windows)]
fn handle_end_session_message(
    message: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    on_end_session: impl FnOnce(),
    wait_for_cleanup: impl FnOnce(),
    flush_log: impl FnOnce(),
    request_exit: impl FnOnce(),
) -> Option<windows::Win32::Foundation::LRESULT> {
    use windows::Win32::{
        Foundation::LRESULT,
        UI::WindowsAndMessaging::{WM_ENDSESSION, WM_QUERYENDSESSION},
    };
    match message {
        // Consent to graceful shutdown (Restart Manager ENDSESSION_CLOSEAPP / OS logoff).
        WM_QUERYENDSESSION => Some(LRESULT(1)),
        // Only tear down when session end is confirmed (`wparam != 0`), never when cancelled.
        WM_ENDSESSION if wparam.0 != 0 => {
            on_end_session();
            // Windows may end the app as soon as this returns, before `RunEvent::Exit`.
            wait_for_cleanup();
            flush_log();
            request_exit();
            Some(LRESULT(0))
        }
        _ => None,
    }
}

#[cfg(windows)]
unsafe extern "system" fn main_end_session_wndproc(
    hwnd: windows::Win32::Foundation::HWND,
    message: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, DefWindowProcW, SetWindowLongPtrW, GWLP_WNDPROC, WM_NCDESTROY, WNDPROC,
    };

    let end = || {
        host::privacy::begin_session_end();
        BYPASS_CLOSE_TO_TRAY.store(true, Ordering::Release);
        if let Some(app) = MAIN_APP_HANDLE.get() {
            app.state::<AppState>().shutdown_all_sessions();
        }
    };
    if let Some(result) = handle_end_session_message(
        message,
        wparam,
        end,
        display::wait_for_cleanup,
        tailnet_desk_service::flush_log,
        || {
            if let Some(app) = MAIN_APP_HANDLE.get() {
                app.exit(0);
            }
        },
    ) {
        return result;
    }

    let prev = if message == WM_NCDESTROY {
        let orig = MAIN_ORIG_WNDPROC.swap(0, Ordering::AcqRel);
        MAIN_HWND.store(0, Ordering::Release);
        if orig != 0 {
            // SAFETY: Restoring Tao's original wndproc during WM_NCDESTROY before forwarding.
            unsafe {
                let _ = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, orig);
            }
        }
        orig
    } else {
        MAIN_ORIG_WNDPROC.load(Ordering::Acquire)
    };

    if prev != 0 {
        // SAFETY: `prev` is the valid original window procedure returned by SetWindowLongPtrW.
        let proc: WNDPROC = unsafe { std::mem::transmute::<isize, WNDPROC>(prev) };
        unsafe { CallWindowProcW(proc, hwnd, message, wparam, lparam) }
    } else {
        // SAFETY: Fallback to default OS window processing if no original proc is stored.
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }
}

#[cfg(windows)]
fn install_end_session_hook(window: &tauri::WebviewWindow) {
    let _ = MAIN_APP_HANDLE.set(window.app_handle().clone());
    let target = window.clone();
    let _ = window.run_on_main_thread(move || {
        use windows::Win32::{
            Foundation::HWND,
            UI::WindowsAndMessaging::{SetWindowLongPtrW, GWLP_WNDPROC},
        };
        let Ok(raw_hwnd) = target.hwnd() else { return };
        let hwnd_val = raw_hwnd.0 as isize;
        if hwnd_val == 0 || MAIN_HWND.swap(hwnd_val, Ordering::AcqRel) == hwnd_val {
            return;
        }
        // SAFETY: Subclassing our own live top-level HWND on its owning UI thread.
        let prev = unsafe {
            SetWindowLongPtrW(
                HWND(raw_hwnd.0),
                GWLP_WNDPROC,
                main_end_session_wndproc as *const () as isize,
            )
        };
        if prev != 0 {
            MAIN_ORIG_WNDPROC.store(prev, Ordering::Release);
        } else {
            MAIN_HWND.store(0, Ordering::Release);
        }
    });
}

pub(crate) fn apply_window_icon(window: &tauri::WebviewWindow) {
    let target = window.clone();
    let _ = window.run_on_main_thread(move || {
        if let Ok(hwnd) = target.hwnd() {
            window_icon::apply(windows::Win32::Foundation::HWND(hwnd.0));
        }
    });
}

/// Native setup shared by the first main window and its replacement.
pub(crate) fn prepare_main(window: &tauri::WebviewWindow) {
    apply_window_icon(window);
    #[cfg(windows)]
    install_end_session_hook(window);
    webview_guard::watch(window);
}

struct HostStatus {
    open: MenuItem<Wry>,
    exit: MenuItem<Wry>,
    /// What the label of the item offers.
    offer: Mutex<HostOffer>,
    /// What the privacy item offers.
    privacy_offer: Mutex<PrivacyOffer>,
    item: MenuItem<Wry>,
    menu: Menu<Wry>,
    privacy: MenuItem<Wry>,
    icon: TrayIcon<Wry>,
}

/// Changes the label of a tray item. Setting it does not report that Windows refused it,
/// so the item is read again. It goes on offering what it did before only if the old label
/// is still there. If nobody knows what it says, it offers `unsure`, which must be right
/// below any label.
fn relabel<T>(
    offer: &Mutex<T>,
    next: T,
    unsure: T,
    label: &str,
    read: impl Fn() -> tauri::Result<String>,
    set: impl FnOnce(&str) -> tauri::Result<()>,
) {
    let before = read().ok();
    let done = set(label);
    let after = read().ok();
    let mut offer = offer.lock().unwrap_or_else(PoisonError::into_inner);
    if after.as_deref() == Some(label) {
        *offer = next;
        return;
    }
    tracing::warn!(error = ?done.err(), "tray label not changed");
    if after.is_none() || after != before {
        *offer = unsure;
    }
}

/// The tooltip, and the label of the host item with what it offers. `peer` is the name of
/// the connected PC and its session, and `enabled` who hosts. `unchecked` means that this is
/// only what was known last.
fn tray_text(
    lang: Lang,
    peer: Option<(&str, &str)>,
    enabled: Option<Hoster>,
    waiting: bool,
    view_only: bool,
    paused: bool,
    unchecked: bool,
) -> (String, String, HostOffer) {
    if unchecked {
        let status = lang.pick(text::UNCHECKED);
        let (action, offer) = match peer {
            Some((_, session_id)) => (
                Some(text::END_REMOTE),
                HostOffer::EndSession {
                    session_id: session_id.into(),
                },
            ),
            None => match enabled {
                Some(hoster) => (Some(text::TURN_OFF), HostOffer::TurnOff(hoster)),
                None => (None, HostOffer::Nothing),
            },
        };
        let label = match action {
            Some(action) => format!("{status} · {}", lang.pick(action)),
            None => status.into(),
        };
        return (format!("TailnetDesk · {status}"), label, offer);
    }
    if let Some((name, session_id)) = peer {
        // Windows treats '&' as a menu accelerator and limits tooltip length.
        let name: String = name.chars().filter(|c| !c.is_control()).take(50).collect();
        let status = lang.pick(if waiting {
            text::RECONNECTING
        } else if view_only {
            text::VIEWED
        } else {
            text::CONTROLLED
        });
        let shield = if paused {
            format!(" · {}", lang.pick(text::HIDDEN))
        } else {
            String::new()
        };
        let label = format!("{status} ({name}{shield})");
        return (
            format!("TailnetDesk · {label}"),
            format!(
                "{} · {}",
                label.replace('&', "&&"),
                lang.pick(text::DISCONNECT)
            ),
            HostOffer::EndSession {
                session_id: session_id.into(),
            },
        );
    }
    let (label, offer) = match enabled {
        Some(hoster) => (text::HOSTING_ON, HostOffer::TurnOff(hoster)),
        None => (text::HOSTING_OFF, HostOffer::Nothing),
    };
    ("TailnetDesk".into(), lang.pick(label).into(), offer)
}

fn shutdown(app: &AppHandle) {
    BYPASS_CLOSE_TO_TRAY.store(true, Ordering::Release);
    app.state::<AppState>().shutdown_all_sessions();
    app.exit(0);
}

/// What the tray has to show.
struct TrayView {
    lang: Lang,
    tooltip: String,
    label: String,
    offer: HostOffer,
    hosting: bool,
    privacy: Option<PrivacyOffer>,
}

/// This runs on the main thread, so it only takes what is known already.
fn tray_of(s: &state::Inner) -> TrayView {
    let lang = Lang::of(&s.prefs.language);
    let session = s
        .service_host
        .as_ref()
        .and_then(host::bridge::Snapshot::session_info);
    let session = if s.service_host.is_some() {
        session.as_ref()
    } else {
        s.host_session()
    };
    let unchecked = s.connection_unchecked();
    let service_runs = s.service_runs == Some(true);
    // While the connection is unchecked the last known "off" proves nothing: remote access
    // can have been turned on since.
    let enabled = match (&s.service_host, &s.host) {
        (None, Some(host)) => Some(Hoster::App {
            generation: host.generation,
        }),
        _ => (s.config().enabled || (unchecked && service_runs)).then_some(Hoster::Service),
    };
    let (tooltip, mut label, mut offer) = tray_text(
        lang,
        session.map(|v| (v.peer_name.as_str(), v.session_id.as_str())),
        enabled,
        session.is_some_and(|v| v.state == "reconnecting"),
        session.is_some_and(|v| v.view_only),
        session.is_some_and(|v| v.privacy_paused),
        unchecked,
    );
    // The service runs, but nothing has been read yet. So the label says neither on nor off.
    if offer == HostOffer::Nothing && s.service_host.is_none() && service_runs && !unchecked {
        label = lang.pick(text::TURN_OFF).into();
        offer = HostOffer::TurnOff(Hoster::Service);
    }
    TrayView {
        lang,
        tooltip,
        label,
        offer,
        hosting: session.is_some(),
        privacy: match PrivacyOffer::of(session, unchecked) {
            Some(PrivacyOffer::Resume { .. }) if s.resuming > 0 => Some(PrivacyOffer::Pause),
            offer => offer,
        },
    }
}

fn update_tray(app: &AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let state = handle.state::<AppState>();
        let TrayView {
            lang,
            mut tooltip,
            label,
            offer,
            hosting,
            privacy,
        } = match state.lock() {
            Ok(s) => tray_of(&s),
            Err(_) => return,
        };
        if hosting && state.transfers.has_active_receive() {
            tooltip.push_str(" · ");
            tooltip.push_str(lang.pick(text::RECEIVING));
        }
        if let Some(status) = handle.try_state::<HostStatus>() {
            let visible = status.menu.get("privacy").is_some();
            if let Some(offer) = privacy {
                let label = match offer {
                    PrivacyOffer::Pause => text::PAUSE,
                    PrivacyOffer::Resume { .. } => text::RESUME,
                };
                // A pause only takes access away.
                relabel(
                    &status.privacy_offer,
                    offer,
                    PrivacyOffer::Pause,
                    lang.pick(label),
                    || status.privacy.text(),
                    |label| status.privacy.set_text(label),
                );
                if !visible {
                    let _ = status.menu.insert(&status.privacy, 1);
                }
            } else if visible {
                let _ = status.menu.remove(&status.privacy);
            }
            let _ = status.open.set_text(lang.pick(text::OPEN));
            let _ = status.exit.set_text(lang.pick(text::EXIT));
            relabel(
                &status.offer,
                offer,
                HostOffer::Nothing,
                &label,
                || status.item.text(),
                |label| status.item.set_text(label),
            );
            let _ = status.icon.set_tooltip(Some(tooltip));
        }
    });
}

fn show_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// Show in the main window what went wrong without it, such as in the tray menu.
pub(crate) fn report(app: &AppHandle, done: state::R<()>) {
    if let Err(error) = done {
        tracing::warn!(%error, "reported in the main window");
        show_main(app);
        let _ = app.emit_to(
            "main",
            "tailnet://service-alert",
            serde_json::json!({ "level": "error", "message": error }),
        );
    }
}

fn setup_tray(app: &mut tauri::App) -> tauri::Result<()> {
    let language = app
        .state::<AppState>()
        .lock()
        .map(|s| s.prefs.language.clone());
    let lang = Lang::of(&language.unwrap_or_default());
    let item = |id: &str, label| MenuItem::with_id(app, id, lang.pick(label), true, None::<&str>);
    let open = item("open", text::OPEN)?;
    let privacy = item("privacy", text::PAUSE)?;
    // Nothing has been read yet, so the item must not offer anything.
    let (_, label, offer) = tray_text(lang, None, None, false, false, false, false);
    let status = MenuItem::with_id(app, "host", label, true, None::<&str>)?;
    let exit = item("exit", text::EXIT)?;
    let menu = Menu::with_items(app, &[&open, &status, &exit])?;
    let mut tray = TrayIconBuilder::new().menu(&menu).tooltip("TailnetDesk");
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    let icon = tray
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_main(app),
            "privacy" => {
                let handle = app.clone();
                let offer = app.try_state::<HostStatus>().map(|s| {
                    s.privacy_offer
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone()
                });
                let Some(click) = Click::new(offer.unwrap_or_default(), &app.state::<AppState>())
                else {
                    return;
                };
                tauri::async_runtime::spawn_blocking(move || {
                    let done = host::bridge::privacy(&handle, &click).map(drop);
                    report(&handle, done);
                });
            }
            "host" => {
                let handle = app.clone();
                let offer = app
                    .try_state::<HostStatus>()
                    .map(|s| {
                        s.offer
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .clone()
                    })
                    .unwrap_or_default();
                tauri::async_runtime::spawn_blocking(move || {
                    let done = host::bridge::tray_action(&handle, &offer);
                    report(&handle, done);
                });
            }
            "exit" => shutdown(app),
            _ => {}
        })
        .build(app)?;
    app.manage(HostStatus {
        open,
        exit,
        offer: Mutex::new(offer),
        privacy_offer: Mutex::default(),
        item: status,
        icon,
        privacy,
        menu,
    });
    Ok(())
}

/// The settings are not read yet, so this speaks the language of Windows.
fn tell_running_elsewhere() {
    let text = Lang::of("system").pick(text::RUNS_ELSEWHERE);
    message(
        text,
        windows::Win32::UI::WindowsAndMessaging::MB_ICONINFORMATION,
    );
}

fn message(text: &str, icon: windows::Win32::UI::WindowsAndMessaging::MESSAGEBOX_STYLE) {
    use windows::{
        core::HSTRING,
        Win32::{
            Foundation::HWND,
            UI::WindowsAndMessaging::{MessageBoxW, MB_OK, MB_SETFOREGROUND},
        },
    };
    // SAFETY: Both strings outlive the modal call and there is no owner window.
    unsafe {
        MessageBoxW(
            HWND::default(),
            &HSTRING::from(text),
            &HSTRING::from("TailnetDesk"),
            MB_OK | icon | MB_SETFOREGROUND,
        );
    }
}

/// Without a window there is no other place to say it, so this also speaks up when the app
/// starts with Windows. The settings may be what could not be read.
fn tell_start_failed(error: &dyn std::fmt::Display) {
    tracing::error!(%error, "could not start");
    let text = start_failed_text(Lang::of("system"), error);
    let icon = windows::Win32::UI::WindowsAndMessaging::MB_ICONERROR;
    // On a thread of its own, so that no window of this thread runs meanwhile.
    let _ = std::thread::spawn(move || message(&text, icon)).join();
}

fn start_failed_text(lang: Lang, error: &dyn std::fmt::Display) -> String {
    format!("{}\n\n({error})", lang.pick(text::START_FAILED))
}

/// The main window, as [`start`] will create it. Tauri itself would create it before `start`
/// and end the app with a panic when that fails.
fn configure_main(config: &mut tauri::Config, minimized: bool) {
    let Some(main) = config.app.windows.iter_mut().find(|w| w.label == "main") else {
        return;
    };
    main.create = false;
    // Set visibility before the window is created, avoiding a flash at sign-in.
    if minimized {
        main.visible = false;
        main.focus = false;
    }
}

fn start(
    app: &mut tauri::App,
    show_requests: Option<single_instance::ShowRequests>,
    log_folder: &SyncSender<PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = app.config().app.windows.iter().find(|w| w.label == "main");
    let config = config.ok_or("Main window is not configured")?.clone();
    app.state::<AppState>().lock()?.elevated = tailnet_desk_service::is_elevated_admin_or_system();
    let dir = storage::directory(app.handle())?;
    let _ = log_folder.try_send(dir.clone());
    let main = WebviewWindowBuilder::from_config(app.handle(), &config)?.build()?;
    files::remove_leftovers(&dir);
    let mut prefs = storage::preferences(&dir);
    prefs.auto_start_with_windows = autostart::is_auto_start_enabled();
    {
        let state = app.state::<AppState>();
        let mut inner = state.lock()?;
        inner.commit_preferences(&prefs);
        commands::recall_firewall(&mut inner, &dir);
    }
    native_theme::refresh(app.handle())?;
    prepare_main(&main);
    setup_tray(app)?;
    if let Some(requests) = show_requests {
        let handle = app.handle().clone();
        requests.listen(move || show_main(&handle));
    }
    host::bridge::start(app.handle().clone());
    // The store is DPAPI-protected disk state: read it off the UI thread.
    tauri::async_runtime::spawn(host::security::load_at_start(app.handle().clone()));
    Ok(())
}

pub fn run() {
    let minimized = std::env::args_os().any(|a| a == autostart::MINIMIZED);
    let log_folder = tailnet_desk_service::keep_app_log();
    // Before anything reads or writes the settings files. The claim stays with
    // this thread until the process ends.
    let claim = match single_instance::start(minimized) {
        Some(single_instance::Start::Running) => return,
        Some(single_instance::Start::Elsewhere) => {
            // Starting with Windows stays quiet.
            if !minimized {
                tell_running_elsewhere();
            }
            return;
        }
        Some(single_instance::Start::First(claim)) => Some(claim),
        None => None,
    };
    let show_requests = claim.as_ref().and_then(|claim| claim.show_requests());
    let mut context = tauri::generate_context!();
    configure_main(context.config_mut(), minimized);
    let app = tauri::Builder::default()
        .manage(AppState::default())
        .setup(move |app| {
            // An error returned from here would be a panic as well.
            if let Err(error) = start(app, show_requests, &log_folder) {
                if let Some(main) = app.get_webview_window("main") {
                    let _ = main.hide();
                }
                tell_start_failed(&error);
                app.handle().exit(1);
            }
            Ok(())
        })
        .on_window_event(|window, event| match event {
            tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Drop { paths, .. }) => {
                files::record_drop(&window.state::<AppState>(), window.label(), paths);
            }
            #[cfg(windows)]
            tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Moved(_)
                if window.label().starts_with("viewer-") =>
            {
                viewer::visibility_changed(window);
            }
            tauri::WindowEvent::Focused(true) if window.label().starts_with("viewer-") => {
                #[cfg(windows)]
                viewer::visibility_changed(window);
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
                let close_to_tray = state.lock().is_ok_and(|s| s.prefs.close_to_tray);
                if should_hide_to_tray(close_to_tray, BYPASS_CLOSE_TO_TRAY.load(Ordering::Acquire))
                {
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
            commands::acknowledge_service_receipt,
            commands::cancel_connect,
            commands::get_pending_approvals,
            commands::set_peer_alias,
            commands::set_peer_hidden,
            commands::set_hidden_peers,
            commands::set_peer_locked,
            commands::set_magnetic_snap,
            commands::set_toolbar_click_only,
            commands::set_monitor_bar_collapsed,
            commands::set_auto_copy_sent_file_path,
            commands::set_auto_start,
            commands::set_allow_uac_control,
            prelogin::get_pre_login_status,
            prelogin::set_pre_login_access,
            prelogin::enable_tailscale_unattended,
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
            device_access::set_peer_inbound_policy,
            device_access::set_default_inbound_policy,
            device_access::set_peer_tag_policy,
            device_access::remember_device,
            device_access::forget_device,
            commands::connect_peer,
            commands::disconnect_session,
            commands::disconnect_host_session,
            commands::set_host_privacy_paused,
            commands::set_allow_host_curtain,
            commands::set_host_option,
            commands::set_allow_hevc,
            display::list_remote_display_modes,
            display::set_remote_display_mode,
            display::confirm_remote_display_mode,
            display::revert_remote_display_mode,
            display::set_remote_host_curtain,
            commands::send_session_control,
            commands::set_video_codec,
            commands::report_video_codec_fallback,
            commands::send_session_input,
            viewer::set_viewer_drag_regions,
            viewer::send_viewer_drag,
            clipboard::copy_text,
            clipboard::clipboard_sync_for_paste,
            clipboard::clipboard_push,
            clipboard::clipboard_pull,
            clipboard::set_clipboard_sync,
            commands::get_service_status,
            commands::get_virtual_display_status,
            viewer::open_viewer_window,
            viewer::close_viewer_window,
            viewer::get_session_info,
            viewer::get_viewer_metrics,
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
            files::copied::prepare_copied_files,
            files::copied::send_copied_files,
            files::copied::discard_copied_files,
            files::cancel_file_transfer,
            files::open_downloads_folder,
            files::open_transfer_folder,
            files::reveal_remote_transfer,
            files::copy_transfer_path,
            files::copy_remote_transfer_path,
            files::drop_remote_transfer,
            files::drag_transfer_out,
            commands::set_host_firewall,
            commands::get_ui_preferences,
            commands::update_ui_preferences,
            commands::update_viewer_toolbar,
            commands::check_for_update,
            commands::open_update_download_page,
            commands::set_auto_lock_on_disconnect,
            commands::set_host_disarm_at,
            commands::set_allow_ghost_pointer,
            device_access::set_peer_view_only,
            commands::get_security_log,
            commands::clear_security_log,
            commands::get_diag_summary,
            commands::export_diag_summary_txt,
            commands::get_totp_status,
            commands::start_totp_setup,
            commands::confirm_totp_setup,
            commands::set_unattended_auth_mode,
            commands::disable_totp,
            commands::issue_one_time_code,
            commands::list_one_time_codes,
            commands::revoke_one_time_code,
            commands::send_pointer_ping,
            settings_access::get_settings_access,
            settings_access::get_settings_protection,
            settings_access::set_settings_protection,
            settings_access::unlock_settings,
            settings_access::lock_settings,
            settings_access::recover_settings_protection,
        ])
        .build(context);
    match app {
        Ok(app) => app.run(handle_run_event),
        Err(error) => {
            tell_start_failed(&error);
            tailnet_desk_service::flush_log();
            std::process::exit(1);
        }
    }
}

fn handle_run_event(app: &AppHandle, event: RunEvent) {
    match event {
        // The last window closed only to be replaced. Explicit exits carry a code.
        RunEvent::ExitRequested {
            code: None, api, ..
        } if webview_guard::replacing() => api.prevent_exit(),
        RunEvent::ExitRequested { .. } => {
            BYPASS_CLOSE_TO_TRAY.store(true, Ordering::Release);
            app.state::<AppState>().shutdown_all_sessions();
        }
        RunEvent::Exit => {
            app.state::<AppState>().shutdown_all_sessions();
            display::wait_for_cleanup();
            host::releases::before_exit();
            tailnet_desk_service::flush_log();
        }
        _ => {}
    }
}

#[cfg(test)]
mod start_tests {
    use super::*;

    /// "Reconnect" in a viewer continues in the launcher, which may be behind other windows.
    #[test]
    fn only_the_launcher_may_come_to_the_front() {
        let focus = "core:window:allow-set-focus";
        let file = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        let launcher = file(include_str!("../capabilities/launcher-chrome.json"));
        assert_eq!(launcher["windows"], serde_json::json!(["main"]));
        let list = |file: &serde_json::Value| file["permissions"].as_array().unwrap().clone();
        assert!(list(&launcher).contains(&focus.into()));
        for shared in [
            include_str!("../capabilities/default.json"),
            include_str!("../capabilities/windows.json"),
        ] {
            assert!(!list(&file(shared)).contains(&focus.into()));
        }
    }

    #[test]
    fn a_failed_start_is_ours_to_report() {
        let mut config = tauri::Config::default();
        for label in ["main", "other"] {
            config.app.windows.push(tauri::utils::config::WindowConfig {
                label: label.into(),
                ..Default::default()
            });
        }
        configure_main(&mut config, false);
        let [main, other] = &config.app.windows[..] else {
            panic!("two windows");
        };
        // Tauri panics when it cannot create one of its own.
        assert!(!main.create && main.visible && main.focus);
        assert!(other.create);
        configure_main(&mut config, true);
        let main = &config.app.windows[0];
        assert!(!main.create && !main.visible && !main.focus);

        for lang in [Lang::Ko, Lang::En, Lang::Zh, Lang::Ja] {
            let text = start_failed_text(lang, &"no WebView2");
            assert!(text.starts_with(lang.pick(text::START_FAILED)));
            assert!(text.ends_with("(no WebView2)"), "the reason is told");
        }
    }
}

#[cfg(test)]
mod tray_tests {
    use super::*;

    #[test]
    fn a_label_that_may_have_changed_unseen_offers_only_what_is_right_below_any() {
        fn check<T: Clone + PartialEq + std::fmt::Debug>(old: T, next: T, unsure: T) {
            let failed = || tauri::Error::from(std::io::Error::other("refused"));
            // What the item reads before and after, whether Windows reported a failure, and
            // what the item offers then.
            for (before, after, refused, expected) in [
                (Some("old"), Some("new"), false, &next),
                (None, Some("new"), false, &next),
                (Some("old"), Some("new"), true, &next),
                (Some("old"), Some("old"), false, &old),
                (Some("old"), Some("old"), true, &old),
                (Some("old"), None, false, &unsure),
                (Some("old"), None, true, &unsure),
                (Some("old"), Some("ne"), false, &unsure),
                (None, Some("old"), false, &unsure),
                (None, None, false, &unsure),
            ] {
                let offer = Mutex::new(old.clone());
                let shown = std::cell::Cell::new(before);
                relabel(
                    &offer,
                    next.clone(),
                    unsure.clone(),
                    "new",
                    || shown.get().map(str::to_owned).ok_or_else(failed),
                    |_| {
                        shown.set(after);
                        if refused {
                            Err(failed())
                        } else {
                            Ok(())
                        }
                    },
                );
                let offer = offer.into_inner().unwrap();
                assert_eq!(&offer, expected, "{before:?} {after:?} {refused}");
            }
        }
        let session_id = || "s".to_owned();
        let resume = PrivacyOffer::Resume {
            session_id: session_id(),
            pause: Some(3),
        };
        let end = HostOffer::EndSession {
            session_id: session_id(),
        };
        // The label may say "resume" or "pause" by now.
        check(resume.clone(), PrivacyOffer::Pause, PrivacyOffer::Pause);
        check(PrivacyOffer::Pause, resume, PrivacyOffer::Pause);
        let turn_off = HostOffer::TurnOff(Hoster::Service);
        check(end.clone(), turn_off.clone(), HostOffer::Nothing);
        check(turn_off, end, HostOffer::Nothing);
    }

    #[test]
    fn each_label_of_the_host_item_offers_what_it_says() {
        let hoster = Hoster::App { generation: 7 };
        let on_offer = || HostOffer::TurnOff(hoster);
        for lang in [Lang::Ko, Lang::En, Lang::Zh, Lang::Ja] {
            let read = |peer, enabled: bool| {
                let enabled = enabled.then_some(hoster);
                let (_, label, offer) = tray_text(lang, peer, enabled, false, false, false, false);
                (label, offer)
            };
            // Also the label before the first status has been read.
            let (off, on) = (lang.pick(text::HOSTING_OFF), lang.pick(text::HOSTING_ON));
            assert_eq!(read(None, false), (off.into(), HostOffer::Nothing));
            assert_eq!(read(None, true), (on.into(), on_offer()));
            for enabled in [true, false] {
                let (label, offer) = read(Some(("PC", "s")), enabled);
                assert!(label.ends_with(lang.pick(text::DISCONNECT)));
                let session_id = "s".into();
                assert_eq!(offer, HostOffer::EndSession { session_id });
            }
            // Nobody knows who is connected, so no name is given and nothing is called off.
            let unchecked = lang.pick(text::UNCHECKED);
            let with = |action| format!("{unchecked} · {}", lang.pick(action));
            let end = HostOffer::EndSession {
                session_id: "s".into(),
            };
            for (peer, enabled, expected, offers) in [
                (Some(("PC", "s")), true, with(text::END_REMOTE), end),
                (None, true, with(text::TURN_OFF), on_offer()),
                (None, false, unchecked.into(), HostOffer::Nothing),
            ] {
                let enabled = enabled.then_some(hoster);
                let (tip, label, offer) = tray_text(lang, peer, enabled, true, true, true, true);
                assert_eq!(tip, format!("TailnetDesk · {unchecked}"));
                assert_eq!((label, offer), (expected, offers));
            }
        }
    }
}

#[cfg(test)]
mod shutdown_tests {
    use super::*;

    #[test]
    fn normal_close_respects_close_to_tray_while_session_end_bypasses_it() {
        assert!(should_hide_to_tray(true, false));
        assert!(!should_hide_to_tray(false, false));
        assert!(!should_hide_to_tray(true, true));
        assert!(!should_hide_to_tray(false, true));
    }

    #[cfg(windows)]
    #[test]
    fn wm_queryendsession_consents_and_confirmed_wm_endsession_triggers_shutdown() {
        use windows::Win32::{
            Foundation::{LRESULT, WPARAM},
            UI::WindowsAndMessaging::{WM_CLOSE, WM_ENDSESSION, WM_QUERYENDSESSION},
        };

        let ended = std::cell::RefCell::new(Vec::new());
        let send = |message, wparam| {
            let end = || ended.borrow_mut().push("shutdown");
            let wait = || ended.borrow_mut().push("wait");
            let flush = || ended.borrow_mut().push("flush");
            let exit = || ended.borrow_mut().push("exit");
            handle_end_session_message(message, wparam, end, wait, flush, exit)
        };
        assert_eq!(send(WM_QUERYENDSESSION, WPARAM(0)), Some(LRESULT(1)));
        assert!(
            ended.borrow().is_empty(),
            "WM_QUERYENDSESSION must not shut down prematurely"
        );

        // Cancelled session end (wparam = 0) must not trigger shutdown.
        assert_eq!(send(WM_ENDSESSION, WPARAM(0)), None);
        assert!(ended.borrow().is_empty());

        // Unrelated message (WM_CLOSE) falls through to normal CloseRequested handling.
        assert_eq!(send(WM_CLOSE, WPARAM(0)), None);
        assert!(ended.borrow().is_empty());

        // Confirmed session end (wparam = 1, e.g. ENDSESSION_CLOSEAPP) triggers graceful shutdown.
        assert_eq!(send(WM_ENDSESSION, WPARAM(1)), Some(LRESULT(0)));
        // Once this has returned, Windows may end the process.
        assert_eq!(*ended.borrow(), ["shutdown", "wait", "flush", "exit"]);
    }
}
