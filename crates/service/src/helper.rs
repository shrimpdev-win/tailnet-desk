//! The desktop observer reports telemetry only. Neither authorization nor SAS relies on it.
pub(crate) mod console_user;

use super::{
    caller, console_desktop, current_session, is_running_as_system, live_console,
    query_active_console_session_id, DesktopKind, ServiceError,
};
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    thread,
    time::Duration,
};
use windows::{
    core::{HSTRING, PWSTR},
    Win32::{
        Foundation::{
            GetLastError, LocalFree, ERROR_ALREADY_EXISTS, HANDLE, HLOCAL, WAIT_OBJECT_0,
            WAIT_TIMEOUT,
        },
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        },
        System::{
            Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
            JobObjects::*,
            RemoteDesktop::WTSQueryUserToken,
            Threading::*,
        },
    },
};

pub(super) static EPOCH: AtomicU64 = AtomicU64::new(0);
static DEFAULT_SESSION: AtomicU32 = AtomicU32::new(0);
const TICK: Duration = Duration::from_millis(100);

pub fn notify_session_change(event: u32) {
    EPOCH.fetch_add(1, Ordering::AcqRel);
    DEFAULT_SESSION.store(0, Ordering::Release);
    if let Some(manager) = super::host_manager::global_manager() {
        // Windows lock, logoff, console disconnect, and user switch invalidate local settings leases.
        manager.invalidate_local_settings_leases();
        // Logon, logoff, lock and unlock only invalidate the user helper;
        // still wake a running worker's listener retry loop on logon/unlock or when no worker is live.
        if !matches!(event, 6 | 7) || !manager.has_live_worker() {
            manager.request_listener_wake();
        }
    }
}

pub fn notify_power_resume() {
    if let Some(manager) = super::host_manager::global_manager() {
        manager.request_listener_wake();
    }
}

pub(super) fn reported_desktop() -> DesktopKind {
    let session = query_active_console_session_id();
    if current_session() == Some(0)
        && session != 0
        && session != u32::MAX
        && DEFAULT_SESSION.load(Ordering::Acquire) == session
    {
        DesktopKind::Default
    } else {
        console_desktop()
    }
}

fn denied() -> ServiceError {
    ServiceError::AccessDenied("interactive user observation unavailable".into())
}
fn raw(h: &OwnedHandle) -> HANDLE {
    HANDLE(h.as_raw_handle())
}
fn event_name(nonce: u128) -> HSTRING {
    HSTRING::from(format!(r"Global\TailnetDesk.Default.{nonce:032x}"))
}

fn signal(sid: &str, nonce: u128) -> Result<OwnedHandle, ServiceError> {
    super::validate_sid(sid)?;
    let sddl = HSTRING::from(format!("D:P(A;;GA;;;SY)(A;;0x2;;;{sid})"));
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: The event copies the ACL. Preserve last error before freeing it.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &sddl,
            SDDL_REVISION_1,
            &mut sd,
            None,
        )?;
        let attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let result = CreateEventW(Some(&attrs), false, false, &event_name(nonce));
        let existed = GetLastError() == ERROR_ALREADY_EXISTS;
        let _ = LocalFree(HLOCAL(sd.0));
        let event = OwnedHandle::from_raw_handle(result?.0);
        if existed {
            return Err(denied());
        }
        Ok(event)
    }
}

// Only accept a non-elevated token from the logged-in user. No token is
// duplicated, retargeted, or transferred from the service account.
fn user_token(session: u32) -> Result<OwnedHandle, ServiceError> {
    let mut check = console_user::Check::new("observer", session);
    let mut token = HANDLE::default();
    // SAFETY: WTS returns one owned handle for the requested session.
    unsafe {
        WTSQueryUserToken(session, &mut token).inspect_err(|error| {
            check.warn("query_console", Some(error));
        })?;
        let user = OwnedHandle::from_raw_handle(token.0);
        if check.elevated(token).map_err(|_| denied())? {
            let _ = check.inspect(token);
            check.warn("observer_elevated", None);
            return Err(denied());
        }
        Ok(user)
    }
}

struct Observer {
    _job: OwnedHandle,
    child: OwnedHandle,
    event: OwnedHandle,
}

fn launch(session: u32) -> Result<Observer, ServiceError> {
    let exe = tailnet_desk_tailnet::installed_service_path().map_err(|_| denied())?;
    let path = exe.to_str().ok_or_else(denied)?;
    if !std::env::current_exe()
        .map_err(|_| denied())?
        .to_string_lossy()
        .eq_ignore_ascii_case(path)
        || !live_console(session)
    {
        return Err(denied());
    }
    let sid = caller::active_user_sid().ok_or_else(|| {
        console_user::Check::new("observer", session).warn("active_user", None);
        denied()
    })?;
    let user = user_token(session)?;
    let nonce = rand::random::<u128>();
    let event = signal(&sid, nonce)?;
    let mut command: Vec<u16> = format!("\"{path}\" --helper {nonce:032x}")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut desktop: Vec<u16> = r"winsta0\default".encode_utf16().chain([0]).collect();
    let start = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    let mut env = std::ptr::null_mut();
    let dir = HSTRING::from(exe.parent().ok_or_else(denied)?.as_os_str());
    // SAFETY: The child receives no inherited handles and starts suspended.
    // Its command, desktop and environment stay live through creation.
    unsafe {
        let job = OwnedHandle::from_raw_handle(CreateJobObjectW(None, None)?.0);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            raw(&job),
            JobObjectExtendedLimitInformation,
            std::ptr::addr_of!(limits).cast(),
            size_of_val(&limits) as u32,
        )?;
        if session != query_active_console_session_id() || caller::active_user_sid() != Some(sid) {
            return Err(denied());
        }
        CreateEnvironmentBlock(&mut env, raw(&user), false)?;
        let spawned = CreateProcessAsUserW(
            raw(&user),
            &HSTRING::from(path),
            PWSTR(command.as_mut_ptr()),
            None,
            None,
            false,
            CREATE_NO_WINDOW | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
            Some(env),
            &dir,
            &start,
            &mut info,
        );
        let _ = DestroyEnvironmentBlock(env);
        spawned?;
        let child = OwnedHandle::from_raw_handle(info.hProcess.0);
        let thread = OwnedHandle::from_raw_handle(info.hThread.0);
        if let Err(e) = AssignProcessToJobObject(raw(&job), raw(&child)) {
            let _ = TerminateProcess(raw(&child), 1);
            return Err(e.into());
        }
        if ResumeThread(raw(&thread)) == u32::MAX {
            return Err(denied());
        }
        Ok(Observer {
            _job: job,
            child,
            event,
        })
    }
}

pub struct SessionHelperLauncher;
impl SessionHelperLauncher {
    pub fn monitor(stop: &AtomicBool) {
        if !is_running_as_system() || current_session() != Some(0) {
            return;
        }
        while !stop.load(Ordering::Acquire) {
            let generation = EPOCH.load(Ordering::Acquire);
            let session = query_active_console_session_id();
            if session == 0 || session == u32::MAX {
                thread::sleep(TICK);
                continue;
            }
            if let Ok(observer) = launch(session) {
                while !stop.load(Ordering::Acquire)
                    && generation == EPOCH.load(Ordering::Acquire)
                    && session == query_active_console_session_id()
                {
                    // SAFETY: The job, event and process are owned for both waits.
                    let state = unsafe { WaitForSingleObject(raw(&observer.event), 200) };
                    if unsafe { WaitForSingleObject(raw(&observer.child), 0) } != WAIT_TIMEOUT {
                        break;
                    }
                    DEFAULT_SESSION.store(
                        if state == WAIT_OBJECT_0 { session } else { 0 },
                        Ordering::Release,
                    );
                    if state != WAIT_OBJECT_0 && state != WAIT_TIMEOUT {
                        break;
                    }
                }
                DEFAULT_SESSION.store(0, Ordering::Release);
            }
            for _ in 0..30 {
                if stop.load(Ordering::Acquire) || generation != EPOCH.load(Ordering::Acquire) {
                    break;
                }
                thread::sleep(TICK);
            }
        }
    }
}

pub fn run_desktop_observer(value: &str) -> Result<(), ServiceError> {
    let session = current_session().ok_or_else(denied)?;
    if value.len() != 32
        || !value.bytes().all(|b| b.is_ascii_hexdigit())
        || is_running_as_system()
        || !live_console(session)
    {
        return Err(denied());
    }
    let nonce = u128::from_str_radix(value, 16).map_err(|_| denied())?;
    // SAFETY: The observer is permitted only to signal this per-launch event.
    let event = unsafe {
        OwnedHandle::from_raw_handle(OpenEventW(EVENT_MODIFY_STATE, false, &event_name(nonce))?.0)
    };
    while session == query_active_console_session_id() {
        if console_desktop() == DesktopKind::Default {
            // SAFETY: The event handle remains owned until the loop exits.
            unsafe {
                SetEvent(raw(&event))?;
            }
        }
        thread::sleep(TICK);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observer_nonce_event_name_and_sid_sddl_validation_fail_closed() {
        assert_eq!(
            event_name(0),
            HSTRING::from(r"Global\TailnetDesk.Default.00000000000000000000000000000000")
        );
        assert_eq!(
            event_name(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210),
            HSTRING::from(r"Global\TailnetDesk.Default.0123456789abcdeffedcba9876543210")
        );

        // SDDL injection or non-user SIDs fail in validate_sid before any Win32 object is created.
        for bad_sid in [
            "",
            "WD",
            "S-1-5-18",
            "S-1-5-21-1-2-3)(A;;GA;;;WD",
            "S-1-5-21-1-2-3-1000\0",
        ] {
            assert!(
                matches!(signal(bad_sid, 1), Err(ServiceError::InvalidSid(_))),
                "{bad_sid:?}"
            );
        }

        // Nonce must be exactly 32 ASCII hex characters.
        let short = "a".repeat(31);
        let long = "a".repeat(33);
        let bad_char = format!("{}g", "0".repeat(31));
        let non_ascii = format!("{}é", "0".repeat(30));
        let with_space = format!(" {}", "0".repeat(31));
        for bad_nonce in [&short, &long, &bad_char, &non_ascii, &with_space] {
            assert!(
                matches!(
                    run_desktop_observer(bad_nonce),
                    Err(ServiceError::AccessDenied(_))
                ),
                "{bad_nonce:?}"
            );
        }
    }
}
