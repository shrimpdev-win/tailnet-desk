#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::{
    ffi::{c_void, OsString},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tailnet_desk_service::{
    check_software_sas_policy, check_uac_control_policy, collect_local_service_snapshot, flush_log,
    install_global_manager, keep_log, manage::run_manage_cli, notify_power_resume,
    notify_session_change, prelogin::run_prelogin_cli, run_desktop_observer, run_host_worker,
    secure_dll_search, set_uac_control_policy, user_picker, HostManager, HostStore, ServiceError,
    ServiceIpcServer, SessionHelperLauncher, SERVICE_NAME,
};
use windows::{
    core::{HSTRING, PWSTR},
    Win32::{
        Foundation::{ERROR_CALL_NOT_IMPLEMENTED, ERROR_SERVICE_SPECIFIC_ERROR},
        Storage::FileSystem::{GetFileType, FILE_TYPE_UNKNOWN},
        System::{
            Console::{AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE},
            EventLog::*,
            RemoteDesktop::WTSSESSION_NOTIFICATION,
            Services::*,
        },
        UI::{
            HiDpi::{
                AreDpiAwarenessContextsEqual, GetThreadDpiAwarenessContext,
                SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            },
            WindowsAndMessaging::{
                PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, WTS_CONSOLE_CONNECT,
                WTS_CONSOLE_DISCONNECT, WTS_SESSION_LOGOFF, WTS_SESSION_LOGON,
            },
        },
    },
};

static STOP: AtomicBool = AtomicBool::new(false);
/// Windows asked for the stop. The service also sets `STOP` when it ends by itself.
static STOP_ASKED: AtomicBool = AtomicBool::new(false);
static STATUS_LOCK: Mutex<()> = Mutex::new(());
static STATUS_HANDLE: AtomicUsize = AtomicUsize::new(0);
static STATUS_CHECKPOINT: AtomicU32 = AtomicU32::new(0);
static STOPPED_REPORTED: AtomicBool = AtomicBool::new(false);

const START_WAIT_HINT_MS: u32 = 5_000;
const STOP_WAIT_HINT_MS: u32 = 10_000;
const STOP_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(1);

fn request_stop(stop: &AtomicBool) {
    stop.store(true, Ordering::Release);
    notify_session_change(0);
}

fn next_status_checkpoint(state: SERVICE_STATUS_CURRENT_STATE, counter: &AtomicU32) -> u32 {
    if matches!(state, SERVICE_START_PENDING | SERVICE_STOP_PENDING) {
        counter.fetch_add(1, Ordering::AcqRel).saturating_add(1)
    } else {
        counter.store(0, Ordering::Release);
        0
    }
}

fn build_service_status(
    state: SERVICE_STATUS_CURRENT_STATE,
    failure: u32,
    checkpoint: u32,
    wait_hint_ms: u32,
) -> SERVICE_STATUS {
    let pending = matches!(state, SERVICE_START_PENDING | SERVICE_STOP_PENDING);
    SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP
                | SERVICE_ACCEPT_SHUTDOWN
                | SERVICE_ACCEPT_PRESHUTDOWN
                | SERVICE_ACCEPT_SESSIONCHANGE
                | SERVICE_ACCEPT_POWEREVENT
        } else {
            0
        },
        dwWin32ExitCode: if failure != 0 {
            ERROR_SERVICE_SPECIFIC_ERROR.0
        } else {
            0
        },
        dwServiceSpecificExitCode: failure,
        dwCheckPoint: if pending { checkpoint } else { 0 },
        dwWaitHint: if pending { wait_hint_ms } else { 0 },
    }
}

fn report_service_status(
    handle: SERVICE_STATUS_HANDLE,
    state: SERVICE_STATUS_CURRENT_STATE,
    failure: u32,
    wait_hint_ms: u32,
) -> windows::core::Result<()> {
    let _guard = STATUS_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if STOPPED_REPORTED.load(Ordering::Acquire) && state != SERVICE_STOPPED {
        return Ok(());
    }
    let checkpoint = next_status_checkpoint(state, &STATUS_CHECKPOINT);
    let status = build_service_status(state, failure, checkpoint, wait_hint_ms);
    // SAFETY: SCM supplied the handle and copies status synchronously while STATUS_LOCK serializes updates.
    let res = unsafe { SetServiceStatus(handle, &status) };
    if state == SERVICE_STOPPED {
        STOPPED_REPORTED.store(true, Ordering::Release);
        STATUS_HANDLE.store(0, Ordering::Release);
    }
    res
}

/// Windows starts the service again after a code other than 0. It must stay stopped
/// when an update or the user stopped it, even if something failed on the way.
fn exit_code(result: &Result<(), ServiceError>, stop_asked: bool) -> u32 {
    match result {
        Ok(()) => 0,
        _ if stop_asked => 0,
        Err(ServiceError::PipeSquatted) => 5,
        Err(_) => 1,
    }
}

fn is_stop_control(code: u32) -> bool {
    matches!(
        code,
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN | SERVICE_CONTROL_PRESHUTDOWN
    )
}

// Drop inside the scope, before it joins even a partially started monitor pair.
struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        request_stop(self.0);
    }
}

// Signals the outer checkpoint worker on both normal return and panic unwind so
// `outer` scope join can never deadlock when an inner monitor panics.
struct SetOnDrop<'a>(&'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// `data` is the SCM's session-change payload, valid only during the callback.
unsafe fn notified_session(event: u32, data: *const c_void) -> Option<u32> {
    if data.is_null()
        || !matches!(
            event,
            WTS_SESSION_LOGOFF | WTS_SESSION_LOGON | WTS_CONSOLE_DISCONNECT | WTS_CONSOLE_CONNECT
        )
    {
        return None;
    }
    // SAFETY: Read just the leading cbSize before relying on the rest of the SCM buffer.
    let size = unsafe { data.cast::<u32>().read_unaligned() };
    if size < size_of::<WTSSESSION_NOTIFICATION>() as u32 {
        return None;
    }
    // SAFETY: cbSize covers both fields. Never retain a pointer into the SCM buffer.
    let notice = unsafe { data.cast::<WTSSESSION_NOTIFICATION>().read_unaligned() };
    // The console may have detached already. Only the originating worker's
    // receipt can prove that this exact session was the physical console.
    (!matches!(notice.dwSessionId, 0 | u32::MAX)).then_some(notice.dwSessionId)
}

unsafe extern "system" fn control(
    code: u32,
    event: u32,
    data: *mut c_void,
    _ctx: *mut c_void,
) -> u32 {
    match code {
        _ if is_stop_control(code) => {
            STOP_ASKED.store(true, Ordering::Release);
            request_stop(&STOP);
            let raw = STATUS_HANDLE.load(Ordering::Acquire);
            if raw != 0 {
                let _ = report_service_status(
                    SERVICE_STATUS_HANDLE(raw as *mut c_void),
                    SERVICE_STOP_PENDING,
                    0,
                    STOP_WAIT_HINT_MS,
                );
            }
            0
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            let arrived = Instant::now();
            // SAFETY: Only this SCM control supplies a WTSSESSION_NOTIFICATION.
            let session = unsafe { notified_session(event, data) };
            notify_session_change(event);
            if let Some(session) = session {
                HostManager::observe_scm_console(event, session, arrived);
            } else {
                HostManager::cancel_scm_logoff();
            }
            0
        }
        SERVICE_CONTROL_POWEREVENT => {
            if matches!(
                event,
                PBT_APMSUSPEND | PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND
            ) {
                HostManager::cancel_scm_logoff();
            }
            if matches!(event, PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND) {
                notify_power_resume();
            }
            0
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        _ => ERROR_CALL_NOT_IMPLEMENTED.0,
    }
}

unsafe extern "system" fn service_main(_count: u32, _args: *mut PWSTR) {
    // SAFETY: The callback has static lifetime and does not use a context.
    let Ok(handle) = (unsafe {
        RegisterServiceCtrlHandlerExW(&HSTRING::from(SERVICE_NAME), Some(control), None)
    }) else {
        return;
    };
    STOP.store(false, Ordering::Release);
    STOP_ASKED.store(false, Ordering::Release);
    STOPPED_REPORTED.store(false, Ordering::Release);
    STATUS_CHECKPOINT.store(0, Ordering::Release);
    STATUS_HANDLE.store(handle.0 as usize, Ordering::Release);

    let report = |state, failure: u32| {
        let wait_hint = if state == SERVICE_STOP_PENDING {
            STOP_WAIT_HINT_MS
        } else {
            START_WAIT_HINT_MS
        };
        report_service_status(handle, state, failure, wait_hint)
    };
    let run = || -> Result<(), tailnet_desk_service::ServiceError> {
        report(SERVICE_START_PENDING, 0)?;
        let manager = Arc::new(HostManager::system_default()?);
        // Before anybody can ask for the options or change them.
        manager.keep_uac_control_off();
        install_global_manager(manager.clone());
        // A session change or resume since the registration found no manager.
        notify_session_change(0);
        let mut server = ServiceIpcServer::console_server()?;
        let shutdown_complete = AtomicBool::new(false);
        std::thread::scope(|outer| {
            let _complete = SetOnDrop(&shutdown_complete);
            let _checkpoint_worker = std::thread::Builder::new()
                .name("svc-stop-checkpoint".into())
                .spawn_scoped(outer, || {
                    let mut last_tick = Instant::now();
                    while !shutdown_complete.load(Ordering::Acquire) {
                        if STOP.load(Ordering::Acquire)
                            && last_tick.elapsed() >= STOP_CHECKPOINT_INTERVAL
                        {
                            let raw = STATUS_HANDLE.load(Ordering::Acquire);
                            if raw != 0 {
                                let _ = report_service_status(
                                    SERVICE_STATUS_HANDLE(raw as *mut c_void),
                                    SERVICE_STOP_PENDING,
                                    0,
                                    STOP_WAIT_HINT_MS,
                                );
                            }
                            last_tick = Instant::now();
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                });
            std::thread::scope(|scope| {
                let _shutdown = StopOnDrop(&STOP);
                std::thread::Builder::new()
                    .name("svc-helper-monitor".into())
                    .spawn_scoped(scope, || SessionHelperLauncher::monitor(&STOP))
                    .map_err(|e| ServiceError::Win32(format!("helper monitor: {e}")))?;
                std::thread::Builder::new()
                    .name("svc-host-monitor".into())
                    .spawn_scoped(scope, || manager.monitor(&STOP))
                    .map_err(|e| ServiceError::Win32(format!("host monitor: {e}")))?;
                report(SERVICE_RUNNING, 0)?;
                let result = server.serve_until(&STOP);
                // Report progress before joining the monitor that drains the worker.
                report(SERVICE_STOP_PENDING, 0)?;
                result
            })
        })
    };
    let result = std::panic::catch_unwind(run)
        .unwrap_or_else(|_| Err(ServiceError::Win32("service thread panicked".into())));
    if let Err(e) = &result {
        tracing::error!(error=%e,"service failed");
        if matches!(e, ServiceError::PipeSquatted) {
            // SAFETY: The source remains registered until ReportEventW has copied the message.
            unsafe {
                if let Ok(source) = RegisterEventSourceW(None, &HSTRING::from(SERVICE_NAME)) {
                    let _=ReportEventW(source,EVENTLOG_ERROR_TYPE,0,5,None,0,Some(&[windows::core::w!("First service pipe instance denied (5). Check for a conflicting server.")]),None);
                    let _ = DeregisterEventSource(source);
                }
            }
        }
    }
    HostStore::flush_diag_log();
    flush_log();
    let code = exit_code(&result, STOP_ASKED.load(Ordering::Acquire));
    let _ = report(SERVICE_STOPPED, code);
}

#[test]
fn growth_logoff_keeps_the_original_scm_session_even_during_detach() {
    let mut notice = WTSSESSION_NOTIFICATION {
        cbSize: size_of::<WTSSESSION_NOTIFICATION>() as u32,
        dwSessionId: 4,
    };
    let read = |event, notice: &WTSSESSION_NOTIFICATION| {
        // SAFETY: The complete notification lives throughout the call.
        unsafe { notified_session(event, std::ptr::from_ref(notice).cast()) }
    };
    for event in [
        WTS_SESSION_LOGOFF,
        WTS_SESSION_LOGON,
        WTS_CONSOLE_DISCONNECT,
        WTS_CONSOLE_CONNECT,
    ] {
        assert_eq!(read(event, &notice), Some(4));
    }
    for event in [0, 3, 4, 7, 8, 9] {
        assert_eq!(read(event, &notice), None);
    }
    for invalid in [0, u32::MAX] {
        notice.dwSessionId = invalid;
        assert_eq!(read(WTS_SESSION_LOGOFF, &notice), None);
    }
    let short = size_of::<u32>() as u32;
    // SAFETY: The short payload contains exactly its advertised size field.
    unsafe {
        assert_eq!(notified_session(WTS_SESSION_LOGOFF, std::ptr::null()), None);
        assert_eq!(
            notified_session(WTS_SESSION_LOGOFF, std::ptr::from_ref(&short).cast()),
            None
        );
    }
}

#[test]
fn stop_upgrade_and_both_windows_shutdown_notifications_stop_the_monitor() {
    for code in [
        SERVICE_CONTROL_STOP,
        SERVICE_CONTROL_SHUTDOWN,
        SERVICE_CONTROL_PRESHUTDOWN,
    ] {
        assert!(is_stop_control(code));
    }
    assert!(!is_stop_control(SERVICE_CONTROL_SESSIONCHANGE));
    assert!(!is_stop_control(SERVICE_CONTROL_POWEREVENT));
}

#[test]
fn only_a_stop_that_nobody_asked_for_starts_the_service_again() {
    let failed = || Err(ServiceError::Win32("failed".into()));
    assert_eq!(exit_code(&Ok(()), false), 0);
    assert_eq!(exit_code(&failed(), false), 1);
    assert_eq!(exit_code(&Err(ServiceError::PipeSquatted), false), 5);
    assert_eq!(exit_code(&failed(), true), 0);
}

#[test]
fn partial_monitor_start_signals_stop_before_join() {
    let stop = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        let _shutdown = StopOnDrop(&stop);
        std::thread::Builder::new().spawn_scoped(scope, || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !stop.load(Ordering::Acquire) {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        })?;
        Err::<(), _>(std::io::Error::other("second monitor failed"))
    });
    assert!(result.is_err());
    assert!(stop.load(Ordering::Acquire));
}

#[test]
fn pending_checkpoints_increment_and_reset_on_steady_states() {
    let counter = AtomicU32::new(0);
    assert_eq!(next_status_checkpoint(SERVICE_START_PENDING, &counter), 1);
    assert_eq!(next_status_checkpoint(SERVICE_RUNNING, &counter), 0);
    assert_eq!(next_status_checkpoint(SERVICE_STOP_PENDING, &counter), 1);
    assert_eq!(next_status_checkpoint(SERVICE_STOP_PENDING, &counter), 2);
    assert_eq!(next_status_checkpoint(SERVICE_STOP_PENDING, &counter), 3);
    let stop_status = build_service_status(SERVICE_STOP_PENDING, 0, 3, STOP_WAIT_HINT_MS);
    assert_eq!(stop_status.dwCheckPoint, 3);
    assert_eq!(stop_status.dwWaitHint, STOP_WAIT_HINT_MS);
    assert_eq!(stop_status.dwControlsAccepted, 0);
    assert_eq!(next_status_checkpoint(SERVICE_STOPPED, &counter), 0);
}

#[test]
fn monitor_panic_releases_checkpoint_worker_without_deadlock() {
    let shutdown_complete = AtomicBool::new(false);
    let started = Instant::now();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        std::thread::scope(|outer| {
            let _complete = SetOnDrop(&shutdown_complete);
            std::thread::Builder::new()
                .name("test-checkpoint".into())
                .spawn_scoped(outer, || {
                    while !shutdown_complete.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                })
                .unwrap();
            std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, || {
                        panic!("simulated monitor thread panic");
                    })
                    .unwrap();
            });
        });
    }));
    assert!(
        result.is_err(),
        "outer catch_unwind must observe monitor panic"
    );
    assert!(shutdown_complete.load(Ordering::Acquire));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "checkpoint thread must exit promptly on panic unwind"
    );
}

fn enable_physical_coordinates() {
    let context = DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2;
    // SAFETY: Called on the initial thread before creating windows or worker threads.
    // The embedded manifest normally sets the process default before main.
    unsafe {
        if !AreDpiAwarenessContextsEqual(GetThreadDpiAwarenessContext(), context).as_bool() {
            if let Err(error) = SetProcessDpiAwarenessContext(context) {
                tracing::warn!(code = error.code().0, "process DPI context unavailable");
            }
        }
    }
}

fn attach_parent_console_if_needed() {
    // Only attach for interactive diagnostic CLI invocations when stdout is not
    // redirected to a pipe or file. Never allocate a new console window.
    // SAFETY: GetStdHandle, GetFileType, and AttachConsole operate on process handles.
    unsafe {
        let should_attach = match GetStdHandle(STD_OUTPUT_HANDLE) {
            Ok(handle) if !handle.is_invalid() => GetFileType(handle) == FILE_TYPE_UNKNOWN,
            _ => true,
        };
        if should_attach {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let command = std::env::args_os().nth(1);
    let mode = command.as_ref().and_then(|arg| arg.to_str());
    // The desktop probes the pinned binary before UAC. Do not initialize
    // the service, attach a console, open logs or touch any settings.
    if mode == Some("--supports-elevated-ipc") {
        use tailnet_desk_service::prelogin::{ELEVATED_IPC_SUPPORTED, PRELOGIN_EXIT_INVALID_ARGS};
        std::process::exit(if std::env::args_os().nth(2).is_none() {
            ELEVATED_IPC_SUPPORTED
        } else {
            PRELOGIN_EXIT_INVALID_ARGS
        });
    }
    secure_dll_search()?;
    match mode {
        Some("--manage-service") => {
            let args: Vec<OsString> = std::env::args_os().skip(2).collect();
            std::process::exit(run_manage_cli(&args));
        }
        Some("--configure-prelogin") | Some("--enable-tailscale-unattended") => {
            let args: Vec<OsString> = std::env::args_os().skip(1).collect();
            std::process::exit(run_prelogin_cli(&args));
        }
        Some("--configure-firewall") => {
            let args: Vec<OsString> = std::env::args_os().skip(1).collect();
            std::process::exit(tailnet_desk_service::prelogin::run_firewall_cli(&args));
        }
        Some("--recover-settings-protection") | Some("--set-settings-protection") => {
            let args: Vec<OsString> = std::env::args_os().skip(1).collect();
            std::process::exit(tailnet_desk_service::prelogin::run_settings_protection_cli(
                &args,
            ));
        }
        Some("--set-host-option") => {
            let args: Vec<OsString> = std::env::args_os().skip(1).collect();
            std::process::exit(tailnet_desk_service::prelogin::run_host_option_cli(&args));
        }
        Some("--elevated-ipc") => {
            let args: Vec<OsString> = std::env::args_os().skip(1).collect();
            std::process::exit(tailnet_desk_service::prelogin::run_elevated_ipc_cli(&args));
        }
        Some("--helper") => {
            run_desktop_observer(&std::env::args().nth(2).ok_or("missing observer ID")?)?
        }
        Some(mode @ ("--pick-file" | "--drop-file" | "--read-shared-clipboard")) => {
            enable_physical_coordinates();
            let mut args = std::env::args_os().skip(2);
            let nonce = args.next().ok_or("missing picker ID")?;
            if args.next().is_some() {
                return Err("invalid picker arguments".into());
            }
            let nonce = nonce.to_str().ok_or("invalid picker ID")?;
            match mode {
                "--drop-file" => user_picker::run_drop(nonce)?,
                "--read-shared-clipboard" => user_picker::run_read_shared_clipboard(nonce)?,
                _ => user_picker::run_picker(nonce)?,
            }
        }
        Some("--host-worker") => {
            keep_log("worker");
            enable_physical_coordinates();
            let ended = run_host_worker(&std::env::args().nth(2).ok_or("missing worker nonce")?);
            flush_log();
            ended?
        }
        Some("--set-uac-control") => {
            attach_parent_console_if_needed();
            let enabled = match std::env::args().nth(2).as_deref() {
                Some("on") => true,
                Some("off") => false,
                _ => return Err("usage: tailnet-desk-svc --set-uac-control on|off".into()),
            };
            set_uac_control_policy(enabled)?;
            println!("AllowUacControl updated: {}", check_uac_control_policy());
        }
        Some("--status") => {
            attach_parent_console_if_needed();
            println!(
                "{}",
                serde_json::to_string(&collect_local_service_snapshot())?
            );
        }
        Some("--check-sas") => {
            attach_parent_console_if_needed();
            println!(
                "SoftwareSASGeneration enabled: {}",
                check_software_sas_policy()?
            );
        }
        Some("--service") => {
            keep_log("service");
            let mut name: Vec<u16> = SERVICE_NAME.encode_utf16().chain([0]).collect();
            let table = [
                SERVICE_TABLE_ENTRYW {
                    lpServiceName: PWSTR(name.as_mut_ptr()),
                    lpServiceProc: Some(service_main),
                },
                SERVICE_TABLE_ENTRYW::default(),
            ];
            // SAFETY: The null-terminated table and mutable UTF-16 service name
            // remain live until the dispatcher returns.
            unsafe {
                StartServiceCtrlDispatcherW(table.as_ptr())?;
            }
        }
        _ => return Err(
            "usage: tailnet-desk-svc --status | --check-sas | --set-uac-control on|off | --service"
                .into(),
        ),
    }
    Ok(())
}
