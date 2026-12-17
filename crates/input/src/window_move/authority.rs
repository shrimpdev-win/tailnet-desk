//! Establish the same interactive-user boundary in the GUI and service hosts.
use super::{Result, WindowMoveError::*};
use crate::scope::{active_default, process_token, token_elevated, OwnedHandle};
use windows::{
    core::PWSTR,
    Win32::{
        Foundation::{E_ACCESSDENIED, HANDLE, WAIT_TIMEOUT},
        Security::{
            EqualSid, GetTokenInformation, IsValidSid, IsWellKnownSid, TokenUIAccess, TokenUser,
            WinLocalSystemSid, SECURITY_MAX_SID_SIZE, TOKEN_USER,
        },
        System::{
            RemoteDesktop::{
                ProcessIdToSessionId, WTSGetActiveConsoleSessionId, WTSQueryUserToken,
            },
            Threading::{
                GetCurrentProcess, GetProcessInformation, OpenProcess, ProcessProtectionLevelInfo,
                QueryFullProcessImageNameW, WaitForSingleObject, PROCESS_NAME_WIN32,
                PROCESS_PROTECTION_LEVEL_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
                PROCESS_SYNCHRONIZE, PROTECTION_LEVEL_NONE,
            },
        },
    },
};

// A failed query cannot authorize an operation. Reserve Protected for a
// positive match, so a disappearing app is not described as a protected one.
fn query_error(error: windows::core::Error) -> super::WindowMoveError {
    if error.code() == E_ACCESSDENIED {
        Forbidden
    } else {
        Failed
    }
}

#[derive(Default)]
#[repr(C)]
struct User {
    header: TOKEN_USER,
    sid: [u32; SECURITY_MAX_SID_SIZE as usize / 4],
}

impl User {
    // TOKEN_USER's embedded pointer addresses this buffer. Do not move it after filling.
    fn read(&mut self, token: HANDLE) -> Result<()> {
        let mut len = 0;
        // SAFETY: The buffer includes space for the SID and outlives the comparison.
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(std::ptr::from_mut(self).cast()),
                size_of::<Self>() as u32,
                &mut len,
            )
            .map_err(query_error)?;
            if (len as usize) < size_of::<TOKEN_USER>()
                || self.header.User.Sid.0.is_null()
                || !IsValidSid(self.header.User.Sid).as_bool()
            {
                return Err(Failed);
            }
        }
        Ok(())
    }
}

fn same_user(session: u32, token: HANDLE) -> Result<()> {
    let mut user = User::default();
    let mut owner = User::default();
    user.read(token)?;
    // SAFETY: The pseudo handle is borrowed. All token handles are query-only in use.
    let ours = process_token(unsafe { GetCurrentProcess() }).map_err(query_error)?;
    owner.read(ours.0)?;
    // SAFETY: Both queried SIDs are kept in their original buffers throughout.
    unsafe {
        if IsWellKnownSid(user.header.User.Sid, WinLocalSystemSid).as_bool() {
            return Err(Protected);
        }
        if IsWellKnownSid(owner.header.User.Sid, WinLocalSystemSid).as_bool() {
            // A LocalSystem worker has a different user SID. Query the active console;
            // never borrow the target's token or impersonate the process being moved.
            let mut token = HANDLE::default();
            WTSQueryUserToken(session, &mut token).map_err(query_error)?;
            let console = OwnedHandle(token);
            owner.read(console.0)?;
        }
        EqualSid(owner.header.User.Sid, user.header.User.Sid).map_err(|_| Protected)
    }
}

fn excluded_image(path: &str) -> bool {
    let filename = path.rsplit('\\').next().unwrap_or_default();
    filename.is_empty()
        || [
            "tailnet-desk-svc.exe",
            "CredentialUIBroker.exe",
            "Consent.exe",
            "LockApp.exe",
            "LogonUI.exe",
            "ShellExperienceHost.exe",
            "StartMenuExperienceHost.exe",
            "SearchHost.exe",
            "TextInputHost.exe",
            "ShellHost.exe",
        ]
        .iter()
        .any(|name| filename.eq_ignore_ascii_case(name))
}

/// Keep the original process object alive, and reject its successor even if a PID is reused.
pub(super) struct Owner {
    process: OwnedHandle,
    pid: u32,
}

impl Owner {
    pub(super) fn open(pid: u32) -> Result<Self> {
        // SAFETY: No process mutation rights are requested. Query the image identity and
        // protection level before any possible read of a window title.
        unsafe {
            // A GUI host can itself own the selected app. Run the same identity,
            // elevation and desktop checks for an in-process window as for any app.
            if pid == 0 {
                return Err(Protected);
            }
            let process = OwnedHandle(
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    false,
                    pid,
                )
                .map_err(query_error)?,
            );
            let mut info = PROCESS_PROTECTION_LEVEL_INFORMATION::default();
            GetProcessInformation(
                process.0,
                ProcessProtectionLevelInfo,
                (&raw mut info).cast(),
                size_of_val(&info) as u32,
            )
            .map_err(query_error)?;
            if info.ProtectionLevel != PROTECTION_LEVEL_NONE {
                return Err(Protected);
            }
            let mut image = [0u16; 1024];
            let mut len = image.len() as u32;
            QueryFullProcessImageNameW(
                process.0,
                PROCESS_NAME_WIN32,
                PWSTR(image.as_mut_ptr()),
                &mut len,
            )
            .map_err(query_error)?;
            if excluded_image(&String::from_utf16_lossy(&image[..len as usize])) {
                return Err(Protected);
            }
            Ok(Self { process, pid })
        }
    }

    pub(super) fn check(&self) -> Result<()> {
        if !active_default() {
            return Err(Unavailable);
        }
        let mut session = 0;
        let mut ui_access = 0u32;
        let mut len = 0;
        // SAFETY: Process/token handles are live, and each query writes a fixed-size value.
        unsafe {
            if WaitForSingleObject(self.process.0, 0) != WAIT_TIMEOUT {
                return Err(Changed);
            }
            ProcessIdToSessionId(self.pid, &mut session).map_err(query_error)?;
            if session == 0 || session == u32::MAX || session != WTSGetActiveConsoleSessionId() {
                return Err(Unavailable);
            }
            let token = process_token(self.process.0).map_err(query_error)?;
            GetTokenInformation(
                token.0,
                TokenUIAccess,
                Some((&raw mut ui_access).cast()),
                size_of_val(&ui_access) as u32,
                &mut len,
            )
            .map_err(query_error)?;
            if len as usize != size_of_val(&ui_access) {
                return Err(Failed);
            }
            if ui_access != 0 || token_elevated(token.0).map_err(query_error)? {
                return Err(Protected);
            }
            same_user(session, token.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_sid_query_never_accepts_system_as_the_target() {
        // SAFETY: Only the current test process's own primary token is queried.
        let token = process_token(unsafe { GetCurrentProcess() }).unwrap();
        let mut own = User::default();
        own.read(token.0).unwrap();
        // SAFETY: User::read validated the SID, whose backing storage is still live.
        let system = unsafe { IsWellKnownSid(own.header.User.Sid, WinLocalSystemSid) }.as_bool();
        assert_eq!(
            same_user(0, token.0),
            if system { Err(Protected) } else { Ok(()) }
        );
    }

    #[test]
    fn query_failures_never_classify_a_window_as_protected() {
        use windows::Win32::Foundation::E_FAIL;
        assert_eq!(query_error(E_ACCESSDENIED.into()), Forbidden);
        assert_eq!(query_error(E_FAIL.into()), Failed);
    }

    #[test]
    fn ordinary_gui_host_is_eligible_but_service_and_secure_processes_are_not() {
        assert!(Owner::open(std::process::id()).is_ok());
        assert!(matches!(Owner::open(0), Err(Protected)));
        assert!(!excluded_image(r"Z:\bin\Tailnet-Desk.exe"));
        assert!(!excluded_image("TAILNETDESK.EXE"));
        for path in ["TAILNET-DESK-SVC.EXE", "LockApp.exe", "consent.exe"] {
            assert!(excluded_image(path));
        }
        assert!(!excluded_image(r"Z:\bin\editor.exe"));
        assert!(!excluded_image(r"Z:\tailnet-desk.exe\editor.exe"));
    }
}
