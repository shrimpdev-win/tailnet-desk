//! Common checks for console file access and the shell picker. Diagnostics never
//! include account names, SIDs, paths, raw handles or platform error strings.
use std::{
    cell::{Cell, RefCell},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    time::{SystemTime, UNIX_EPOCH},
};
use windows::{
    core::{Error, HSTRING, PWSTR},
    Win32::{
        Foundation::{LocalFree, BOOL, ERROR_NO_TOKEN, HANDLE, HLOCAL, LUID},
        Security::{
            Authorization::ConvertSidToStringSidW, CheckTokenMembership, CreateWellKnownSid,
            DuplicateToken, GetTokenInformation, IsWellKnownSid, LookupPrivilegeValueW,
            SecurityIdentification, SetTokenInformation, TokenElevation, TokenElevationType,
            TokenHasRestrictions, TokenIntegrityLevel, TokenPrimary, TokenPrivileges,
            TokenSessionId, TokenType, TokenUIAccess, TokenUser, WinBuiltinAdministratorsSid,
            WinHighLabelSid, WinLowLabelSid, WinMediumLabelSid, WinMediumPlusLabelSid,
            WinUntrustedLabelSid, PSID, SE_CHANGE_NOTIFY_NAME, TOKEN_ELEVATION_TYPE,
            TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_PRIVILEGES, TOKEN_QUERY,
            TOKEN_USER,
        },
        System::{
            Diagnostics::Debug::OutputDebugStringW,
            Threading::{GetCurrentThread, OpenThreadToken},
        },
    },
};

thread_local! {
    static QUIET: Cell<bool> = const { Cell::new(false) };
}

/// For somebody who tries again and again, and logs the reason itself. The errors carry it.
pub(crate) fn quietly<T>(action: impl FnOnce() -> T) -> T {
    QUIET.set(true);
    let result = action();
    QUIET.set(false);
    result
}

const DENIED: &str = "Non-elevated console user unavailable";
type Checked<T> = Result<T, &'static str>;

pub(crate) struct User {
    pub sid: String,
    pub elevated: bool,
    pub kind: TOKEN_ELEVATION_TYPE,
    pub member: bool,
}

pub(crate) struct Check {
    source: &'static str,
    session: u32,
    elevated: Option<bool>,
    kind: Option<i32>,
    member: Option<bool>,
    last_diag: Cell<Option<(&'static str, u32)>>,
    pending_diag: RefCell<Vec<String>>,
}

pub(crate) fn win32_code(error: Option<&Error>) -> u32 {
    let hr = error.map_or(0, |e| e.code().0 as u32);
    if hr >> 16 == 0x8007 {
        hr & 0xffff
    } else {
        hr
    }
}

fn is_thread_impersonating() -> bool {
    let mut raw = HANDLE::default();
    // SAFETY: OpenAsSelf=true checks for a thread token using the process
    // identity for access evaluation without touching impersonation state.
    match unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut raw) } {
        Ok(()) => {
            // SAFETY: raw is an owned handle returned by OpenThreadToken.
            drop(unsafe { OwnedHandle::from_raw_handle(raw.0) });
            true
        }
        Err(error) => error.code() != ERROR_NO_TOKEN.to_hresult(),
    }
}

pub(crate) fn format_diag_line(
    source: &'static str,
    stage: &'static str,
    session: u32,
    win32: u32,
    elevated: i32,
    kind: i32,
    member: i32,
) -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let build = crate::BUILD_SHA;
    format!(
        "ts={ts} build={build} source={source} stage={stage} session={session} win32={win32} elevated={elevated} kind={kind} member={member}\n"
    )
}

pub(crate) fn record_file_diag(stage: &'static str, win32: u32) -> Option<String> {
    let diag =
        tailnet_desk_protocol::transfer_reason::sanitize_diag(Some(&format!("{stage}:{win32}")));
    if QUIET.get() {
        return diag;
    }
    let session = crate::current_session().unwrap_or(u32::MAX);
    tracing::warn!(
        source = "files",
        stage,
        session,
        win32,
        "Console file operation failed"
    );
    let debug = HSTRING::from(format!(
        "TailnetDesk files source=files stage={stage} session={session} win32={win32}\n"
    ));
    // SAFETY: The terminated UTF-16 string remains live through this call.
    unsafe { OutputDebugStringW(&debug) };
    if !is_thread_impersonating() {
        let line = format_diag_line("files", stage, session, win32, -1, -1, -1);
        crate::store::append_diag_line(&line);
    }
    diag
}

impl Drop for Check {
    fn drop(&mut self) {
        let lines = self.pending_diag.get_mut();
        if lines.is_empty() || is_thread_impersonating() {
            return;
        }
        for line in lines.drain(..) {
            crate::store::append_diag_line(&line);
        }
    }
}

impl Check {
    pub(crate) fn new(source: &'static str, session: u32) -> Self {
        Self {
            source,
            session,
            elevated: None,
            kind: None,
            member: None,
            last_diag: Cell::new(None),
            pending_diag: RefCell::new(Vec::new()),
        }
    }

    pub(crate) fn last_diag(&self) -> Option<String> {
        let (stage, win32) = self.last_diag.get()?;
        tailnet_desk_protocol::transfer_reason::sanitize_diag(Some(&format!("{stage}:{win32}")))
    }

    pub(crate) fn warn(&self, stage: &'static str, error: Option<&Error>) -> &'static str {
        // A zero code indicates a failed invariant. Preserve non-Win32 HRESULTs.
        let win32 = win32_code(error);
        let session = self.session;
        let source = self.source;
        let elevated = self.elevated.map_or(-1, i32::from);
        let kind = self.kind.unwrap_or(-1);
        let member = self.member.map_or(-1, i32::from);
        self.last_diag.set(Some((stage, win32)));
        if QUIET.get() {
            return DENIED;
        }
        tracing::warn!(
            source,
            stage,
            session,
            win32,
            elevated,
            kind,
            member,
            "Console user check failed"
        );
        // The installed worker may run without a tracing subscriber. Unknown
        // values are -1. Both labels are fixed at the call site.
        let message = HSTRING::from(format!(
            "TailnetDesk console source={source} stage={stage} session={session} win32={win32} elevated={elevated} kind={kind} member={member}\n"
        ));
        // SAFETY: The terminated UTF-16 string remains live through this call.
        unsafe { OutputDebugStringW(&message) };
        let line = format_diag_line(source, stage, session, win32, elevated, kind, member);
        if is_thread_impersonating() {
            let mut pending = self.pending_diag.borrow_mut();
            if pending.len() < 8 {
                pending.push(line);
            }
        } else {
            crate::store::append_diag_line(&line);
        }
        DENIED
    }

    fn dword(
        &self,
        handle: HANDLE,
        class: TOKEN_INFORMATION_CLASS,
        stage: &'static str,
    ) -> Checked<u32> {
        let mut value = 0u32;
        let mut len = 0;
        // SAFETY: Each selected class is a DWORD, a 32-bit enum or a single
        // DWORD field. GetTokenInformation is bounded by the provided size.
        unsafe { GetTokenInformation(handle, class, Some((&raw mut value).cast()), 4, &mut len) }
            .map_err(|e| self.warn(stage, Some(&e)))?;
        // TokenHasRestrictions is documented as a DWORD but Windows can
        // return one BOOLEAN byte here. The remaining bytes start at zero.
        if len != 4 && !(class == TokenHasRestrictions && len == 1) {
            return Err(self.warn(stage, None));
        }
        Ok(value)
    }

    pub(super) fn elevated(&mut self, handle: HANDLE) -> Checked<bool> {
        let elevated = self.dword(handle, TokenElevation, "elevation")? != 0;
        self.elevated = Some(elevated);
        Ok(elevated)
    }

    pub(crate) fn admin(&self, buffer: &mut [u32; 17]) -> Checked<PSID> {
        let sid = PSID(buffer.as_mut_ptr().cast());
        let mut len = size_of_val(buffer) as u32;
        // SAFETY: A well-known SID fits in SECURITY_MAX_SID_SIZE (68 bytes).
        unsafe { CreateWellKnownSid(WinBuiltinAdministratorsSid, None, sid, &mut len) }
            .map_err(|e| self.warn("admin_group", Some(&e)))?;
        Ok(sid)
    }

    pub(crate) fn membership(&mut self, handle: Option<HANDLE>) -> Checked<bool> {
        self.member = None;
        let mut buffer = [0u32; 17];
        let sid = self.admin(&mut buffer)?;
        let mut member = BOOL::default();
        // SAFETY: CheckTokenMembership requires an impersonation handle. Never
        // assume the original user's privileges to inspect group membership.
        // None is used only while impersonating an already verified candidate;
        // OpenThreadToken(..., OpenAsSelf = true) performs the token-object
        // access check using the process identity (SYSTEM) while returning the
        // thread's impersonation token handle so CheckTokenMembership evaluates
        // the impersonated user's effective group membership.
        unsafe {
            let owned = if let Some(handle) = handle {
                let mut raw = HANDLE::default();
                DuplicateToken(handle, SecurityIdentification, &mut raw)
                    .map_err(|e| self.warn("copy_for_membership", Some(&e)))?;
                OwnedHandle::from_raw_handle(raw.0)
            } else {
                let mut raw = HANDLE::default();
                OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut raw)
                    .map_err(|e| self.warn("thread_token", Some(&e)))?;
                OwnedHandle::from_raw_handle(raw.0)
            };
            CheckTokenMembership(HANDLE(owned.as_raw_handle()), sid, &mut member)
                .map_err(|e| self.warn("admin_membership", Some(&e)))?;
        }
        self.member = Some(member.as_bool());
        Ok(member.as_bool())
    }

    pub(crate) fn inspect(&mut self, handle: HANDLE) -> Checked<User> {
        if self.dword(handle, TokenSessionId, "console_session")? != self.session {
            return Err(self.warn("wrong_session", None));
        }
        if self.dword(handle, TokenType, "primary")? != TokenPrimary.0 as u32 {
            return Err(self.warn("non_primary", None));
        }
        let elevated = self.elevated(handle)?;
        let kind =
            TOKEN_ELEVATION_TYPE(self.dword(handle, TokenElevationType, "elevation_kind")? as i32);
        self.kind = Some(kind.0);
        let member = self.membership(Some(handle))?;
        let mut storage = [0usize; 64];
        let mut len = 0;
        // SAFETY: The aligned TOKEN_USER and SID share storage. The converted
        // string is copied before LocalFree, including on decoding failure.
        let sid = unsafe {
            GetTokenInformation(
                handle,
                TokenUser,
                Some(storage.as_mut_ptr().cast()),
                size_of_val(&storage) as u32,
                &mut len,
            )
            .map_err(|e| self.warn("user", Some(&e)))?;
            let user = &*storage.as_ptr().cast::<TOKEN_USER>();
            let mut text = PWSTR::null();
            ConvertSidToStringSidW(user.User.Sid, &mut text)
                .map_err(|e| self.warn("user_sid", Some(&e)))?;
            let value = text.to_string();
            let _ = LocalFree(HLOCAL(text.0.cast()));
            value.map_err(|_| self.warn("sid_encoding", None))?
        };
        // Reject LocalSystem and service accounts even before selecting a route.
        crate::validate_sid(&sid).map_err(|_| self.warn("not_interactive", None))?;
        Ok(User {
            sid,
            elevated,
            kind,
            member,
        })
    }

    fn medium_or_lower(&self, handle: HANDLE) -> Checked<bool> {
        let mut storage = [0usize; 32];
        let mut len = 0;
        // SAFETY: The aligned label and its mandatory SID fit in storage.
        unsafe {
            GetTokenInformation(
                handle,
                TokenIntegrityLevel,
                Some(storage.as_mut_ptr().cast()),
                size_of_val(&storage) as u32,
                &mut len,
            )
            .map_err(|e| self.warn("integrity", Some(&e)))?;
            let sid = (*storage.as_ptr().cast::<TOKEN_MANDATORY_LABEL>())
                .Label
                .Sid;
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
                Err(self.warn("unexpected_integrity", None))
            }
        }
    }

    /// Only called for our own fresh restricted copy. Never relabel the
    /// original console handle or increase the integrity of a lower label.
    pub(crate) fn lower_copy(&self, handle: HANDLE) -> Checked<()> {
        if self.medium_or_lower(handle)? {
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
        // SAFETY: The SID follows the header in one aligned allocation, and
        // the reported length covers the label and the initialized SID bytes.
        unsafe {
            CreateWellKnownSid(WinMediumLabelSid, None, label.header.Label.Sid, &mut len)
                .map_err(|e| self.warn("medium_label", Some(&e)))?;
            SetTokenInformation(
                handle,
                TokenIntegrityLevel,
                (&raw const label).cast(),
                size_of_val(&label.header) as u32 + len,
            )
            .map_err(|e| self.warn("lower_integrity", Some(&e)))?;
        }
        Ok(())
    }

    pub(crate) fn verify(&self, handle: HANDLE, filtered: bool) -> Checked<()> {
        if self.member != Some(false) {
            return Err(self.warn("admin_candidate", None));
        }
        if !self.medium_or_lower(handle)? {
            return Err(self.warn("high_integrity", None));
        }
        if self.dword(handle, TokenUIAccess, "ui_access")? != 0 {
            return Err(self.warn("privileged_ui", None));
        }
        if !filtered && self.elevated == Some(false) {
            return Ok(());
        }
        // On some systems a filtered copy retains the elevation bit. Require
        // proof of filtering and deletion of all privileges except traversal.
        if self.dword(handle, TokenHasRestrictions, "filtered")? == 0 {
            return Err(self.warn("unfiltered", None));
        }
        let mut list = TOKEN_PRIVILEGES::default();
        let mut traverse = LUID::default();
        let mut len = 0;
        // SAFETY: This type fits exactly one privilege. Larger sets fail closed
        // with ERROR_INSUFFICIENT_BUFFER. Disabled extras also remain forbidden.
        unsafe {
            GetTokenInformation(
                handle,
                TokenPrivileges,
                Some((&raw mut list).cast()),
                size_of_val(&list) as u32,
                &mut len,
            )
            .map_err(|e| self.warn("privileges", Some(&e)))?;
            LookupPrivilegeValueW(None, SE_CHANGE_NOTIFY_NAME, &mut traverse)
                .map_err(|e| self.warn("traverse", Some(&e)))?;
        }
        if !traversal_only(&list, len, traverse) {
            return Err(self.warn("unexpected_privilege", None));
        }
        Ok(())
    }
}

fn traversal_only(list: &TOKEN_PRIVILEGES, len: u32, traverse: LUID) -> bool {
    match list.PrivilegeCount {
        0 => len as usize >= size_of::<u32>(),
        1 => len as usize == size_of_val(list) && list.Privileges[0].Luid == traverse,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_rejects_additional_disabled_or_truncated_privileges() {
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
}
