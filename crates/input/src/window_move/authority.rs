//! Establish the same interactive-user boundary in the GUI and service hosts.
use super::{Result, WindowMoveError::*};
use crate::scope::{
    active_default, process_token, token_integrity_rid, OwnedHandle, SECURITY_MANDATORY_MEDIUM_RID,
};
use windows::{
    core::PWSTR,
    Win32::{
        Foundation::{BOOL, ERROR_NO_TOKEN, E_ACCESSDENIED, HANDLE, LUID, WAIT_TIMEOUT},
        Security::{
            CheckTokenMembership, CreateRestrictedToken, CreateWellKnownSid, DuplicateToken,
            EqualSid, GetSidIdentifierAuthority, GetSidSubAuthority, GetSidSubAuthorityCount,
            GetTokenInformation, ImpersonateLoggedOnUser, IsValidSid, IsWellKnownSid,
            LookupPrivilegeValueW, RevertToSelf, SecurityIdentification, SecurityImpersonation,
            SetTokenInformation, TokenElevation, TokenElevationType, TokenElevationTypeDefault,
            TokenElevationTypeFull, TokenElevationTypeLimited, TokenHasRestrictions,
            TokenImpersonation, TokenImpersonationLevel, TokenIntegrityLevel, TokenLinkedToken,
            TokenPrimary, TokenPrivileges, TokenSessionId, TokenType, TokenUIAccess, TokenUser,
            WinAnonymousSid, WinBuiltinAdministratorsSid, WinHighLabelSid, WinLocalServiceSid,
            WinLocalSystemSid, WinLowLabelSid, WinMediumLabelSid, WinMediumPlusLabelSid,
            WinNetworkServiceSid, WinNullSid, WinUntrustedLabelSid, WinWorldSid,
            DISABLE_MAX_PRIVILEGE, LUA_TOKEN, PSID, SECURITY_MAX_SID_SIZE, SE_CHANGE_NOTIFY_NAME,
            SID_AND_ATTRIBUTES, TOKEN_ELEVATION_TYPE, TOKEN_INFORMATION_CLASS, TOKEN_LINKED_TOKEN,
            TOKEN_MANDATORY_LABEL, TOKEN_PRIVILEGES, TOKEN_QUERY, TOKEN_USER,
        },
        System::{
            RemoteDesktop::{
                ProcessIdToSessionId, WTSGetActiveConsoleSessionId, WTSQueryUserToken,
            },
            Threading::{
                GetCurrentProcess, GetCurrentProcessId, GetCurrentThread, GetProcessInformation,
                OpenProcess, OpenThreadToken, ProcessProtectionLevelInfo,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlacementHost {
    App,
    ConsoleService,
}

impl PlacementHost {
    fn check_window(self, integrity: Option<u32>, elevated: bool, ui_access: bool) -> Result<()> {
        const SECURITY_MANDATORY_HIGH_RID: u32 = 0x3000;
        let level = integrity.ok_or(Forbidden)?;
        // Only the active-console service already controls high-integrity apps.
        // Never treat UIAccess, SYSTEM integrity or an unknown label as a user app.
        if ui_access || level > SECURITY_MANDATORY_HIGH_RID {
            tracing::info!("Window move blocked: privileged UI or system integrity");
            return Err(Protected);
        }
        if self == Self::App && (elevated || level > SECURITY_MANDATORY_MEDIUM_RID) {
            tracing::info!("Window move blocked: elevated app without console service");
            return Err(Protected);
        }
        Ok(())
    }
}

fn same_user(session: u32, token: HANDLE) -> Result<PlacementHost> {
    let mut user = User::default();
    let mut owner = User::default();
    user.read(token)?;
    // SAFETY: The pseudo handle is borrowed. All token handles are query-only in use.
    let ours = process_token(unsafe { GetCurrentProcess() }).map_err(query_error)?;
    owner.read(ours.0)?;
    // SAFETY: Both queried SIDs are kept in their original buffers throughout.
    unsafe {
        if IsWellKnownSid(user.header.User.Sid, WinLocalSystemSid).as_bool() {
            tracing::info!("Window move blocked: system owner");
            return Err(Protected);
        }
        let host = if IsWellKnownSid(owner.header.User.Sid, WinLocalSystemSid).as_bool() {
            // A LocalSystem worker has a different user SID. Query the active console;
            // never borrow the target's token or impersonate the process being moved.
            let mut token = HANDLE::default();
            WTSQueryUserToken(session, &mut token).map_err(query_error)?;
            let console = OwnedHandle(token);
            if token_dword(console.0, TokenSessionId)? != session {
                return Err(Unavailable);
            }
            owner.read(console.0)?;
            if !is_interactive_user_sid(owner.header.User.Sid) {
                return Err(Forbidden);
            }
            PlacementHost::ConsoleService
        } else {
            PlacementHost::App
        };
        EqualSid(owner.header.User.Sid, user.header.User.Sid).map_err(|_| {
            tracing::info!("Window move blocked: different account");
            Protected
        })?;
        Ok(host)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConsoleTokenMode {
    Original,
    Linked,
    Restricted,
}

fn select_console_token_mode(
    elevated: bool,
    kind: TOKEN_ELEVATION_TYPE,
    admin_member: bool,
) -> Option<ConsoleTokenMode> {
    if !elevated && admin_member {
        Some(ConsoleTokenMode::Restricted)
    } else if kind == TokenElevationTypeFull {
        Some(ConsoleTokenMode::Linked)
    } else if elevated && kind == TokenElevationTypeDefault {
        Some(ConsoleTokenMode::Restricted)
    } else if !elevated && (kind == TokenElevationTypeDefault || kind == TokenElevationTypeLimited)
    {
        Some(ConsoleTokenMode::Original)
    } else {
        None
    }
}

fn current_process_is_local_system() -> Result<bool> {
    let mut owner = User::default();
    // SAFETY: The pseudo handle is borrowed and the SID buffer outlives the check.
    let ours = process_token(unsafe { GetCurrentProcess() }).map_err(query_error)?;
    owner.read(ours.0)?;
    // SAFETY: User::read verified the SID in owner's inline buffer.
    Ok(unsafe { IsWellKnownSid(owner.header.User.Sid, WinLocalSystemSid) }.as_bool())
}

fn is_interactive_user_sid(sid: PSID) -> bool {
    // SAFETY: Read-only Win32 SID validity and structure queries on a live SID.
    unsafe {
        if sid.0.is_null() || !IsValidSid(sid).as_bool() {
            return false;
        }
        for rejected in [
            WinLocalSystemSid,
            WinLocalServiceSid,
            WinNetworkServiceSid,
            WinAnonymousSid,
            WinNullSid,
            WinWorldSid,
            WinBuiltinAdministratorsSid,
        ] {
            if IsWellKnownSid(sid, rejected).as_bool() {
                return false;
            }
        }
        let authority = (*GetSidIdentifierAuthority(sid)).Value;
        let count = *GetSidSubAuthorityCount(sid);
        if count != 5 {
            return false;
        }
        let first = *GetSidSubAuthority(sid, 0);
        (authority == [0, 0, 0, 0, 0, 5] && first == 21)
            || (authority == [0, 0, 0, 0, 0, 12] && first == 1)
    }
}

fn token_dword(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> Result<u32> {
    let mut value = 0u32;
    let mut len = 0;
    // SAFETY: Each selected class writes a single DWORD (or 1-byte BOOLEAN for
    // TokenHasRestrictions into the zero-initialized u32 buffer).
    unsafe {
        GetTokenInformation(token, class, Some((&raw mut value).cast()), 4, &mut len)
            .map_err(query_error)?;
    }
    if len != 4 && !(class == TokenHasRestrictions && len == 1) {
        return Err(Forbidden);
    }
    Ok(value)
}

fn admin_sid(buffer: &mut [u32; 17]) -> Result<PSID> {
    let sid = PSID(buffer.as_mut_ptr().cast());
    let mut len = size_of_val(buffer) as u32;
    // SAFETY: WinBuiltinAdministratorsSid fits inside SECURITY_MAX_SID_SIZE (68 bytes).
    unsafe {
        CreateWellKnownSid(WinBuiltinAdministratorsSid, None, sid, &mut len)
            .map_err(query_error)?;
    }
    Ok(sid)
}

fn is_admin_member(token: HANDLE, duplicate: bool) -> Result<bool> {
    let mut buffer = [0u32; 17];
    let sid = admin_sid(&mut buffer)?;
    let mut member = BOOL::default();
    // SAFETY: CheckTokenMembership requires an impersonation token. Primary
    // tokens are duplicated at SecurityIdentification; live thread tokens are
    // already impersonation handles.
    unsafe {
        if duplicate {
            let mut dup = HANDLE::default();
            DuplicateToken(token, SecurityIdentification, &mut dup).map_err(query_error)?;
            let owned = OwnedHandle(dup);
            CheckTokenMembership(owned.0, sid, &mut member).map_err(query_error)?;
        } else {
            CheckTokenMembership(token, sid, &mut member).map_err(query_error)?;
        }
    }
    Ok(member.as_bool())
}

fn thread_is_impersonating() -> bool {
    let mut raw = HANDLE::default();
    // SAFETY: OpenAsSelf=true queries thread impersonation state without mutating it.
    match unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut raw) } {
        Ok(()) => {
            drop(OwnedHandle(raw));
            true
        }
        Err(error) => error.code() != ERROR_NO_TOKEN.to_hresult(),
    }
}

fn token_medium_or_lower(token: HANDLE) -> Result<bool> {
    let mut storage = [0usize; 32];
    let mut len = 0;
    // SAFETY: Aligned stack storage accommodates TOKEN_MANDATORY_LABEL + SID.
    unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(storage.as_mut_ptr().cast()),
            size_of_val(&storage) as u32,
            &mut len,
        )
        .map_err(query_error)?;
        if (len as usize) < size_of::<TOKEN_MANDATORY_LABEL>() {
            return Err(Forbidden);
        }
        let sid = (*storage.as_ptr().cast::<TOKEN_MANDATORY_LABEL>())
            .Label
            .Sid;
        if sid.0.is_null() || !IsValidSid(sid).as_bool() {
            return Err(Forbidden);
        }
        if [WinMediumLabelSid, WinLowLabelSid, WinUntrustedLabelSid]
            .iter()
            .any(|&level| IsWellKnownSid(sid, level).as_bool())
        {
            Ok(true)
        } else if IsWellKnownSid(sid, WinHighLabelSid).as_bool()
            || IsWellKnownSid(sid, WinMediumPlusLabelSid).as_bool()
        {
            Ok(false)
        } else {
            Err(Forbidden)
        }
    }
}

fn lower_restricted_copy_integrity(token: HANDLE) -> Result<()> {
    if token_medium_or_lower(token)? {
        return Ok(());
    }
    const SE_GROUP_INTEGRITY: u32 = 0x20;
    #[repr(C)]
    #[derive(Default)]
    struct MediumLabel {
        header: TOKEN_MANDATORY_LABEL,
        sid: [u32; 17],
    }
    let mut label = MediumLabel::default();
    let mut len = size_of_val(&label.sid) as u32;
    label.header.Label.Sid = PSID(label.sid.as_mut_ptr().cast());
    label.header.Label.Attributes = SE_GROUP_INTEGRITY;
    // SAFETY: Only called on a newly created restricted token copy. The SID
    // immediately follows the header in one aligned struct.
    unsafe {
        CreateWellKnownSid(WinMediumLabelSid, None, label.header.Label.Sid, &mut len)
            .map_err(query_error)?;
        SetTokenInformation(
            token,
            TokenIntegrityLevel,
            (&raw const label).cast(),
            size_of_val(&label.header) as u32 + len,
        )
        .map_err(query_error)?;
    }
    Ok(())
}

fn traversal_only(list: &TOKEN_PRIVILEGES, len: u32, traverse: LUID) -> bool {
    match list.PrivilegeCount {
        0 => len as usize >= size_of::<u32>(),
        1 => len as usize == size_of_val(list) && list.Privileges[0].Luid == traverse,
        _ => false,
    }
}

fn verify_filtered_privileges(token: HANDLE) -> Result<()> {
    if token_dword(token, TokenHasRestrictions)? == 0 {
        return Err(Forbidden);
    }
    let mut list = TOKEN_PRIVILEGES::default();
    let mut traverse = LUID::default();
    let mut len = 0;
    // SAFETY: Buffer fits at most one privilege; any larger privilege set fails
    // closed with ERROR_INSUFFICIENT_BUFFER.
    unsafe {
        GetTokenInformation(
            token,
            TokenPrivileges,
            Some((&raw mut list).cast()),
            size_of_val(&list) as u32,
            &mut len,
        )
        .map_err(|_| Forbidden)?;
        LookupPrivilegeValueW(None, SE_CHANGE_NOTIFY_NAME, &mut traverse).map_err(query_error)?;
    }
    if !traversal_only(&list, len, traverse) {
        return Err(Forbidden);
    }
    Ok(())
}

fn non_elevated_console_token(session: u32) -> Result<OwnedHandle> {
    let mut raw = HANDLE::default();
    // SAFETY: WTSQueryUserToken returns an owned primary token for the console session.
    let original = unsafe {
        WTSQueryUserToken(session, &mut raw).map_err(query_error)?;
        OwnedHandle(raw)
    };
    if token_dword(original.0, TokenSessionId)? != session
        || token_dword(original.0, TokenType)? != TokenPrimary.0 as u32
    {
        return Err(Forbidden);
    }
    let mut orig_user = User::default();
    orig_user.read(original.0)?;
    if !is_interactive_user_sid(orig_user.header.User.Sid) {
        return Err(Forbidden);
    }
    let elevated = token_dword(original.0, TokenElevation)? != 0;
    let kind = TOKEN_ELEVATION_TYPE(token_dword(original.0, TokenElevationType)? as i32);
    let member = is_admin_member(original.0, true)?;
    let mode = select_console_token_mode(elevated, kind, member).ok_or(Forbidden)?;

    let selected = match mode {
        ConsoleTokenMode::Original => original,
        ConsoleTokenMode::Linked => {
            let mut linked = TOKEN_LINKED_TOKEN::default();
            let mut len = 0;
            // SAFETY: Output receives an owned handle to the linked limited token.
            let owned = unsafe {
                GetTokenInformation(
                    original.0,
                    TokenLinkedToken,
                    Some((&raw mut linked).cast()),
                    size_of_val(&linked) as u32,
                    &mut len,
                )
                .map_err(query_error)?;
                OwnedHandle(linked.LinkedToken)
            };
            if len as usize != size_of_val(&linked) {
                return Err(Forbidden);
            }
            owned
        }
        ConsoleTokenMode::Restricted => {
            let mut buffer = [0u32; 17];
            let disabled = [SID_AND_ATTRIBUTES {
                Sid: admin_sid(&mut buffer)?,
                Attributes: 0,
            }];
            let mut restricted = HANDLE::default();
            // SAFETY: Produces a fresh least-privilege copy with Administrators
            // disabled and all privileges stripped.
            let owned = unsafe {
                CreateRestrictedToken(
                    original.0,
                    LUA_TOKEN | DISABLE_MAX_PRIVILEGE,
                    Some(&disabled),
                    None,
                    None,
                    &mut restricted,
                )
                .map_err(query_error)?;
                OwnedHandle(restricted)
            };
            lower_restricted_copy_integrity(owned.0)?;
            owned
        }
    };

    if token_dword(selected.0, TokenSessionId)? != session
        || token_dword(selected.0, TokenType)? != TokenPrimary.0 as u32
    {
        return Err(Forbidden);
    }
    let mut sel_user = User::default();
    sel_user.read(selected.0)?;
    // SAFETY: Both User buffers stay live for the SID comparison.
    let same_sid = unsafe {
        is_interactive_user_sid(sel_user.header.User.Sid)
            && EqualSid(orig_user.header.User.Sid, sel_user.header.User.Sid).is_ok()
    };
    if !same_sid
        || is_admin_member(selected.0, true)?
        || !token_medium_or_lower(selected.0)?
        || token_dword(selected.0, TokenUIAccess)? != 0
    {
        return Err(Forbidden);
    }
    let sel_elevated = token_dword(selected.0, TokenElevation)? != 0;
    if sel_elevated && mode != ConsoleTokenMode::Restricted {
        return Err(Forbidden);
    }
    if mode == ConsoleTokenMode::Restricted {
        verify_filtered_privileges(selected.0)?;
    }
    Ok(selected)
}

struct RevertGuard;

impl RevertGuard {
    fn enter(token: HANDLE) -> Result<Self> {
        // SAFETY: token is a verified, non-elevated console user primary token.
        unsafe { ImpersonateLoggedOnUser(token) }.map_err(query_error)?;
        Ok(Self)
    }
}

impl Drop for RevertGuard {
    fn drop(&mut self) {
        // SAFETY: Only constructed after ImpersonateLoggedOnUser succeeded.
        // Fail closed so the placement worker thread can never leak impersonation.
        if unsafe { RevertToSelf() }.is_err() {
            std::process::abort();
        }
    }
}

/// DCOM-activated processes (e.g. `explorer.exe /factory` folder windows opened
/// by apps and `ApplicationFrameHost.exe` UWP frames) grant `LocalSystem` only
/// `SYNCHRONIZE` (0x100000), omitting `PROCESS_QUERY_LIMITED_INFORMATION`
/// (0x1000), while granting the interactive console user full access. Without
/// adding `SeDebugPrivilege` to the service, temporarily impersonate a verified
/// non-elevated active-console-user token strictly for `OpenProcess` on the
/// dedicated placement thread, then immediately revert to `LocalSystem`.
fn open_process_as_console_user(pid: u32) -> Result<OwnedHandle> {
    if !current_process_is_local_system()? || thread_is_impersonating() {
        return Err(Forbidden);
    }
    if !active_default() {
        return Err(Unavailable);
    }
    let mut own_session = 0;
    // SAFETY: Read-only session queries on the current process and active console.
    // Avoid ProcessIdToSessionId(pid) before impersonation because it internally
    // requests PROCESS_QUERY_LIMITED_INFORMATION, which DCOM user processes deny to LocalSystem.
    let active = unsafe {
        ProcessIdToSessionId(GetCurrentProcessId(), &mut own_session).map_err(query_error)?;
        WTSGetActiveConsoleSessionId()
    };
    if active == 0 || active == u32::MAX || own_session != active {
        return Err(Unavailable);
    }
    let console_token = non_elevated_console_token(active)?;
    let process = {
        let _guard = RevertGuard::enter(console_token.0)?;
        let mut live_raw = HANDLE::default();
        // SAFETY: OpenAsSelf=true reads the thread token via LocalSystem so
        // restricted tokens cannot mask their own impersonation state.
        let live = unsafe {
            OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut live_raw)
                .map_err(query_error)?;
            OwnedHandle(live_raw)
        };
        if token_dword(live.0, TokenType)? != TokenImpersonation.0 as u32
            || token_dword(live.0, TokenImpersonationLevel)? != SecurityImpersonation.0 as u32
            || is_admin_member(live.0, false)?
            || unsafe { WTSGetActiveConsoleSessionId() } != active
        {
            return Err(Forbidden);
        }
        // SAFETY: Strictly query + synchronize rights under the non-elevated
        // console user token; RevertGuard restores LocalSystem immediately.
        OwnedHandle(
            unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    false,
                    pid,
                )
            }
            .map_err(query_error)?,
        )
    };
    let token = process_token(process.0).map_err(query_error)?;
    if token_dword(token.0, TokenSessionId)? != active {
        return Err(Unavailable);
    }
    if !active_default() || unsafe { WTSGetActiveConsoleSessionId() } != active {
        return Err(Unavailable);
    }
    Ok(process)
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
            let process = match OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            ) {
                Ok(handle) => OwnedHandle(handle),
                Err(error) if error.code() == E_ACCESSDENIED => open_process_as_console_user(pid)?,
                Err(error) => return Err(query_error(error)),
            };
            let mut info = PROCESS_PROTECTION_LEVEL_INFORMATION::default();
            GetProcessInformation(
                process.0,
                ProcessProtectionLevelInfo,
                (&raw mut info).cast(),
                size_of_val(&info) as u32,
            )
            .map_err(query_error)?;
            if info.ProtectionLevel != PROTECTION_LEVEL_NONE {
                tracing::info!("Window move blocked: protected process");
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
                tracing::info!("Window move blocked: system or security window");
                return Err(Protected);
            }
            Ok(Self { process })
        }
    }

    pub(super) fn check(&self) -> Result<()> {
        if !active_default() {
            return Err(Unavailable);
        }
        // SAFETY: Process/token handles are live, and each query writes a fixed-size value.
        unsafe {
            if WaitForSingleObject(self.process.0, 0) != WAIT_TIMEOUT {
                return Err(Changed);
            }
            let token = process_token(self.process.0).map_err(query_error)?;
            let session = token_dword(token.0, TokenSessionId)?;
            if session == 0 || session == u32::MAX || session != WTSGetActiveConsoleSessionId() {
                return Err(Unavailable);
            }
            let host = same_user(session, token.0)?;
            host.check_window(
                token_integrity_rid(token.0).map_err(query_error)?,
                host == PlacementHost::App && token_dword(token.0, TokenElevation)? != 0,
                token_dword(token.0, TokenUIAccess)? != 0,
            )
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
            if system {
                Err(Protected)
            } else {
                Ok(PlacementHost::App)
            }
        );
    }

    #[test]
    fn elevated_user_windows_require_the_console_service() {
        use PlacementHost::{App, ConsoleService};
        for (level, elevated) in [(0x2100, false), (0x3000, true), (0x2000, true)] {
            assert_eq!(
                App.check_window(Some(level), elevated, false),
                Err(Protected)
            );
            assert_eq!(
                ConsoleService.check_window(Some(level), elevated, false),
                Ok(())
            );
        }
        for host in [App, ConsoleService] {
            assert_eq!(host.check_window(Some(0x2000), false, false), Ok(()));
            assert_eq!(host.check_window(Some(0x2000), false, true), Err(Protected));
            assert_eq!(host.check_window(Some(0x4000), true, false), Err(Protected));
            assert_eq!(host.check_window(None, false, false), Err(Forbidden));
        }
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

    #[test]
    fn console_token_mode_routes_all_elevation_states_fail_closed() {
        assert_eq!(
            select_console_token_mode(false, TokenElevationTypeDefault, false),
            Some(ConsoleTokenMode::Original)
        );
        assert_eq!(
            select_console_token_mode(false, TokenElevationTypeLimited, false),
            Some(ConsoleTokenMode::Original)
        );
        assert_eq!(
            select_console_token_mode(true, TokenElevationTypeFull, true),
            Some(ConsoleTokenMode::Linked)
        );
        assert_eq!(
            select_console_token_mode(true, TokenElevationTypeFull, false),
            Some(ConsoleTokenMode::Linked)
        );
        assert_eq!(
            select_console_token_mode(false, TokenElevationTypeDefault, true),
            Some(ConsoleTokenMode::Restricted)
        );
        assert_eq!(
            select_console_token_mode(false, TokenElevationTypeLimited, true),
            Some(ConsoleTokenMode::Restricted)
        );
        assert_eq!(
            select_console_token_mode(true, TokenElevationTypeDefault, true),
            Some(ConsoleTokenMode::Restricted)
        );
        assert_eq!(
            select_console_token_mode(true, TokenElevationTypeDefault, false),
            Some(ConsoleTokenMode::Restricted)
        );
        // Unknown / inconsistent elevation types fail closed.
        assert_eq!(
            select_console_token_mode(true, TokenElevationTypeLimited, false),
            None
        );
        assert_eq!(
            select_console_token_mode(false, TOKEN_ELEVATION_TYPE(99), false),
            None
        );
    }

    #[test]
    fn interactive_user_sid_accepts_current_user_and_rejects_system_and_well_known_sids() {
        // SAFETY: Queries only well-known SIDs and the current test process's own token.
        unsafe {
            assert!(!is_interactive_user_sid(PSID::default()));
            for rejected in [
                WinLocalSystemSid,
                WinLocalServiceSid,
                WinNetworkServiceSid,
                WinAnonymousSid,
                WinNullSid,
                WinWorldSid,
                WinBuiltinAdministratorsSid,
            ] {
                let mut buf = [0u32; 17];
                let sid = PSID(buf.as_mut_ptr().cast());
                let mut len = size_of_val(&buf) as u32;
                CreateWellKnownSid(rejected, None, sid, &mut len).unwrap();
                assert!(!is_interactive_user_sid(sid), "must reject {rejected:?}");
            }
            let token = process_token(GetCurrentProcess()).unwrap();
            let mut own = User::default();
            own.read(token.0).unwrap();
            let is_system = IsWellKnownSid(own.header.User.Sid, WinLocalSystemSid).as_bool();
            assert_eq!(is_interactive_user_sid(own.header.User.Sid), !is_system);
        }
    }

    #[test]
    fn traversal_only_rejects_extra_or_truncated_privileges() {
        let traverse = LUID {
            LowPart: 23,
            HighPart: 0,
        };
        let mut list = TOKEN_PRIVILEGES::default();
        let len = size_of_val(&list) as u32;
        assert!(traversal_only(&list, 4, traverse));
        assert!(!traversal_only(&list, 0, traverse));
        list.PrivilegeCount = 1;
        assert!(!traversal_only(&list, len, traverse));
        list.Privileges[0].Luid = traverse;
        assert!(traversal_only(&list, len, traverse));
        assert!(!traversal_only(&list, len - 1, traverse));
        list.PrivilegeCount = 2;
        assert!(!traversal_only(&list, len, traverse));
    }

    #[test]
    fn non_system_process_never_runs_console_user_fallback() {
        if !current_process_is_local_system().unwrap() {
            assert_eq!(
                open_process_as_console_user(std::process::id()).err(),
                Some(Forbidden)
            );
        }
    }
}
