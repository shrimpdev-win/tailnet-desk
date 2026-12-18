#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::{
    ffi::{c_void, OsString},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tailnet_desk_service::{
    check_software_sas_policy, check_uac_control_policy, collect_local_service_snapshot,
    install_global_manager, manage::run_manage_cli, notify_power_resume, notify_session_change,
    run_desktop_observer, run_host_worker, secure_dll_search, set_uac_control_policy, HostManager,
    ServiceError, ServiceIpcServer, SessionHelperLauncher, SERVICE_NAME,
};
use windows::{
    core::{HSTRING, PWSTR},
    Win32::{
        Foundation::{ERROR_CALL_NOT_IMPLEMENTED, ERROR_SERVICE_SPECIFIC_ERROR},
        Storage::FileSystem::{GetFileType, FILE_TYPE_UNKNOWN},
        System::{
            Console::{AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE},
            EventLog::*,
            Services::*,
        },
        UI::HiDpi::{
            AreDpiAwarenessContextsEqual, GetThreadDpiAwarenessContext,
            SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        },
    },
};

static STOP: AtomicBool = AtomicBool::new(false);

fn request_stop(stop: &AtomicBool) {
    stop.store(true, Ordering::Release);
    notify_session_change(0);
}

// Drop inside the scope, before it joins even a partially started monitor pair.
struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        request_stop(self.0);
    }
}

unsafe extern "system" fn control(
    code: u32,
    event: u32,
    _data: *mut c_void,
    _ctx: *mut c_void,
) -> u32 {
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            request_stop(&STOP);
            0
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            notify_session_change(event);
            0
        }
        SERVICE_CONTROL_POWEREVENT => {
            // PBT_APMRESUMEAUTOMATIC / PBT_APMRESUMESUSPEND.
            if matches!(event, 18 | 7) {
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
    let report = |state, failure: u32| {
        let pending = matches!(state, SERVICE_START_PENDING | SERVICE_STOP_PENDING);
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: if state == SERVICE_RUNNING {
                SERVICE_ACCEPT_STOP
                    | SERVICE_ACCEPT_SHUTDOWN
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
            dwCheckPoint: u32::from(pending),
            dwWaitHint: if pending { 5000 } else { 0 },
        };
        // SAFETY: SCM supplied the handle and copies status synchronously.
        unsafe { SetServiceStatus(handle, &status) }
    };
    let run = || -> Result<(), tailnet_desk_service::ServiceError> {
        report(SERVICE_START_PENDING, 0)?;
        let manager = Arc::new(HostManager::system_default()?);
        install_global_manager(manager.clone());
        let mut server = ServiceIpcServer::console_server()?;
        let result = std::thread::scope(|scope| {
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
            server.serve_until(&STOP)
        });
        report(SERVICE_STOP_PENDING, 0)?;
        result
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
    let code = match result {
        Ok(()) => 0,
        Err(ServiceError::PipeSquatted) => 5,
        Err(_) => 1,
    };
    let _ = report(SERVICE_STOPPED, code);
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
    secure_dll_search()?;
    match std::env::args().nth(1).as_deref() {
        Some("--manage-service") => {
            let args: Vec<OsString> = std::env::args_os().skip(2).collect();
            std::process::exit(run_manage_cli(&args));
        }
        Some("--helper") => {
            run_desktop_observer(&std::env::args().nth(2).ok_or("missing observer ID")?)?
        }
        Some("--pick-file") => {
            enable_physical_coordinates();
            let mut args = std::env::args_os().skip(2);
            let nonce = args.next().ok_or("missing picker ID")?;
            if args.next().is_some() {
                return Err("invalid picker arguments".into());
            }
            tailnet_desk_service::user_picker::run_picker(
                nonce.to_str().ok_or("invalid picker ID")?,
            )?;
        }
        Some("--host-worker") => {
            enable_physical_coordinates();
            run_host_worker(&std::env::args().nth(2).ok_or("missing worker nonce")?)?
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
