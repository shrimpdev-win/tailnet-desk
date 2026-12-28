use super::{DesktopKind, ServiceError};
use std::{
    mem::size_of_val,
    time::{Duration, Instant},
};
use windows::{
    core::{s, w},
    Win32::{
        Foundation::{
            CloseHandle, FreeLibrary, BOOL, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, HANDLE,
        },
        Security::{
            CheckTokenMembership, CreateWellKnownSid, GetTokenInformation, IsWellKnownSid,
            TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid, PSID, TOKEN_QUERY,
            TOKEN_USER,
        },
        System::{
            LibraryLoader::{
                GetProcAddress, LoadLibraryExW, SetDefaultDllDirectories,
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            },
            Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_SUBKEY_WOW6464KEY},
            RemoteDesktop::{
                ProcessIdToSessionId, WTSEnumerateSessionsW, WTSFreeMemory,
                WTSGetActiveConsoleSessionId, WTS_CURRENT_SERVER_HANDLE,
            },
            StationsAndDesktops::{
                CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_READOBJECTS,
                UOI_NAME,
            },
            Threading::{GetCurrentProcess, GetCurrentProcessId, OpenProcessToken},
        },
        UI::WindowsAndMessaging::{GetSystemMetrics, SM_SHUTTINGDOWN},
    },
};

impl From<windows::core::Error> for ServiceError {
    fn from(e: windows::core::Error) -> Self {
        Self::Win32(e.to_string())
    }
}

pub fn query_active_input_desktop() -> Result<DesktopKind, ServiceError> {
    #[cfg(test)]
    if let Some(desktop) = SIMULATED_DESKTOP.get() {
        return Ok(desktop);
    }
    let mut name = [0u16; 256];
    // SAFETY: The handle is closed exactly once, before propagating any query
    // error. The output buffer is writable and its size is passed in bytes.
    unsafe {
        let desk = OpenInputDesktop(Default::default(), false, DESKTOP_READOBJECTS)?;
        let result = GetUserObjectInformationW(
            HANDLE(desk.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            None,
        );
        CloseDesktop(desk)?;
        result?;
    }
    Ok(classify_desktop(&name))
}

fn classify_desktop(name: &[u16]) -> DesktopKind {
    let end = name.iter().position(|c| *c == 0).unwrap_or(name.len());
    let matches = |expected: &[u8]| {
        end == expected.len()
            && name[..end]
                .iter()
                .zip(expected)
                .all(|(&unit, byte)| unit <= 0x7f && (unit as u8).eq_ignore_ascii_case(byte))
    };
    if matches(b"Default") {
        DesktopKind::Default
    } else if matches(b"Winlogon") {
        DesktopKind::Winlogon
    } else if matches(b"ScreenSaver") || matches(b"screen-saver") {
        DesktopKind::ScreenSaver
    } else {
        DesktopKind::Unknown
    }
}

#[test]
fn desktop_classification_is_exact_and_never_guesses_default() {
    use DesktopKind::*;
    for (name, expected) in [
        ("DEFAULT\0garbage", Default),
        ("dEfAuLt", Default),
        ("wINloGOn", Winlogon),
        ("Winlogon", Winlogon),
        ("ScreenSaver", ScreenSaver),
        ("screen-SAVER", ScreenSaver),
        ("", Unknown),
        ("Default ", Unknown),
        ("Winlogon2", Unknown),
        ("Defaul", Unknown),
        ("ScreenSaverExtra", Unknown),
        ("screen-saver2", Unknown),
        ("screen saver", Unknown),
        ("Other", Unknown),
        ("\u{144}efault", Unknown), // Low byte alone would match 'D'.
    ] {
        assert_eq!(
            classify_desktop(&name.encode_utf16().collect::<Vec<_>>()),
            expected
        );
    }
    assert_eq!(classify_desktop(&[0xd800]), Unknown);
}

pub fn query_active_console_session_id() -> u32 {
    // SAFETY: No pointer parameters. The no-session sentinel is preserved.
    unsafe { WTSGetActiveConsoleSessionId() }
}

pub(crate) fn is_system_shutting_down() -> bool {
    // SAFETY: This read-only metric takes no pointers.
    unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) != 0 }
}

pub fn check_software_sas_policy() -> Result<bool, ServiceError> {
    let mut value = 0u32;
    let mut bytes = size_of_val(&value) as u32;
    // SAFETY: Both strings are terminated and the requested type matches the buffer.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System"),
            w!("SoftwareSASGeneration"),
            RRF_RT_REG_DWORD | RRF_SUBKEY_WOW6464KEY,
            None,
            Some(std::ptr::addr_of_mut!(value).cast()),
            Some(&mut bytes),
        )
    };
    if matches!(status, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
        return Ok(false);
    }
    status.ok()?;
    Ok(matches!(value, 1 | 3))
}

pub fn secure_dll_search() -> Result<(), ServiceError> {
    // SAFETY: This process uses only system DLLs for delayed loading.
    unsafe {
        SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)?;
    }
    Ok(())
}

pub(crate) fn current_session() -> Option<u32> {
    let mut session = 0;
    // SAFETY: The session output pointer is valid for the current process query.
    unsafe {
        ProcessIdToSessionId(GetCurrentProcessId(), &mut session).ok()?;
    }
    Some(session)
}

pub(crate) fn live_console(id: u32) -> bool {
    if id == 0 || id == u32::MAX || id != query_active_console_session_id() {
        return false;
    }
    let mut sessions = std::ptr::null_mut();
    let mut count = 0;
    // SAFETY: The WTS array is inspected only on success, then freed once.
    unsafe {
        if WTSEnumerateSessionsW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut sessions, &mut count)
            .is_err()
            || sessions.is_null()
        {
            return false;
        }
        let live = std::slice::from_raw_parts(sessions, count as usize)
            .iter()
            .any(|entry| entry.SessionId == id);
        WTSFreeMemory(sessions.cast());
        live
    }
}

#[cfg(test)]
thread_local! {
    /// Lets a unit test act on a desktop that it cannot bring up.
    pub(crate) static SIMULATED_DESKTOP: std::cell::Cell<Option<DesktopKind>> =
        const { std::cell::Cell::new(None) };
}

/// Return the input desktop only for the active physical console session.
pub fn console_desktop() -> DesktopKind {
    #[cfg(test)]
    if let Some(desktop) = SIMULATED_DESKTOP.get() {
        return desktop;
    }
    let active = query_active_console_session_id();
    if active == 0 || active == u32::MAX || current_session() != Some(active) {
        return DesktopKind::Unknown;
    }
    query_active_input_desktop().unwrap_or(DesktopKind::Unknown)
}

#[derive(Debug, PartialEq, Eq)]
pub enum SasObservation {
    TransitionConfirmed,
    AlreadyWinlogon,
    Unobservable,
    SessionChanged,
    TimedOut,
}

pub fn observe_sas(as_user: bool) -> Result<SasObservation, ServiceError> {
    let active = query_active_console_session_id();
    if !live_console(active) {
        return Err(ServiceError::AccessDenied("no active console".into()));
    }
    let before = console_desktop();
    send_sas(as_user)?;
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        if active != query_active_console_session_id() {
            return Ok(SasObservation::SessionChanged);
        }
        match before {
            DesktopKind::Unknown => return Ok(SasObservation::Unobservable),
            DesktopKind::Winlogon => return Ok(SasObservation::AlreadyWinlogon),
            _ => {}
        }
        if console_desktop() == DesktopKind::Winlogon && active == query_active_console_session_id()
        {
            return Ok(SasObservation::TransitionConfirmed);
        }
        if Instant::now() >= until {
            return Ok(SasObservation::TimedOut);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn send_sas(as_user: bool) -> Result<(), ServiceError> {
    if !check_software_sas_policy()? {
        return Err(ServiceError::SasPolicyDisabled);
    }

    // SAFETY: Load only the system DLL using System32 search. SendSAS is declared
    // VOID WINAPI SendSAS(BOOL) in sas.h and is called before unloading.
    unsafe {
        let module = LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
        let result = if let Some(proc) = GetProcAddress(module, s!("SendSAS")) {
            let send: unsafe extern "system" fn(BOOL) = std::mem::transmute(proc);
            send(as_user.into());
            Ok(())
        } else {
            Err(ServiceError::Win32("SendSAS export missing".into()))
        };
        FreeLibrary(module)?;
        result
    }
}

pub fn is_running_as_system() -> bool {
    with_token_user(|user| {
        // SAFETY: The process token SID is live for the duration of this call.
        unsafe { IsWellKnownSid(user.User.Sid, WinLocalSystemSid).as_bool() }
    })
    .unwrap_or(false)
}

pub fn is_elevated_admin_or_system() -> bool {
    if is_running_as_system() {
        return true;
    }
    let mut is_member = BOOL::default();
    let mut buffer = [0u32; 17];
    let mut size = size_of_val(&buffer) as u32;
    let group = PSID(buffer.as_mut_ptr().cast());
    // SAFETY: group is aligned and writable. CheckTokenMembership(None, ...)
    // checks the current process effective token, ignoring deny-only groups.
    unsafe {
        CreateWellKnownSid(WinBuiltinAdministratorsSid, None, group, &mut size)
            .and_then(|_| CheckTokenMembership(None, group, &mut is_member))
            .is_ok()
            && is_member.as_bool()
    }
}

pub(super) fn with_token_user<T>(
    inspect: impl FnOnce(&TOKEN_USER) -> T,
) -> Result<T, ServiceError> {
    let mut token = HANDLE::default();
    // SAFETY: token receives a new query-only handle.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
    }
    // SAFETY: The query consumes and closes the newly opened handle.
    unsafe { inspect_token(token, inspect) }
}

// The caller transfers ownership of one valid token handle.
pub(crate) unsafe fn inspect_token<T>(
    token: HANDLE,
    inspect: impl FnOnce(&TOKEN_USER) -> T,
) -> Result<T, ServiceError> {
    let mut len = 0;
    let mut storage = [0usize; 64];
    // SAFETY: On success TOKEN_USER and the SID it references reside in storage.
    unsafe {
        let result = GetTokenInformation(
            token,
            TokenUser,
            Some(storage.as_mut_ptr().cast()),
            size_of_val(&storage) as u32,
            &mut len,
        );
        let _ = CloseHandle(token);
        result?;
        let user = &*storage.as_ptr().cast::<TOKEN_USER>();
        Ok(inspect(user))
    }
}
