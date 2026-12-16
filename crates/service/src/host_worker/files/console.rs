//! Select and validate a non-elevated token before any console file access.
use super::RevertGuard;
use crate::{current_session, live_console, query_active_console_session_id};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows::Win32::{
    Foundation::{BOOL, HANDLE},
    Security::{
        CheckTokenMembership, CreateRestrictedToken, CreateWellKnownSid, GetLengthSid,
        GetTokenInformation, IsWellKnownSid, TokenElevation, TokenElevationType,
        TokenElevationTypeDefault, TokenElevationTypeFull, TokenLinkedToken, TokenSessionId,
        TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid, DISABLE_MAX_PRIVILEGE,
        LUA_TOKEN, PSID, SID_AND_ATTRIBUTES, TOKEN_ELEVATION, TOKEN_ELEVATION_TYPE,
        TOKEN_LINKED_TOKEN, TOKEN_USER,
    },
    System::RemoteDesktop::WTSQueryUserToken,
};

const DENIED: &str = "Non-elevated console user unavailable";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Selection {
    Original,
    Linked,
    Restricted,
}

fn select(system: bool, elevated: bool, kind: TOKEN_ELEVATION_TYPE) -> Option<Selection> {
    if system {
        None
    } else if !elevated {
        Some(Selection::Original)
    } else if kind == TokenElevationTypeFull {
        Some(Selection::Linked)
    } else if kind == TokenElevationTypeDefault {
        Some(Selection::Restricted)
    } else {
        None
    }
}

struct Identity {
    sid: Vec<u8>,
    session: u32,
    system: bool,
    elevated: bool,
}

impl Identity {
    fn permits(&self, candidate: &Self, session: u32) -> bool {
        !self.system
            && !candidate.system
            && !candidate.elevated
            && self.session == session
            && candidate.session == session
            && self.sid == candidate.sid
    }
}

fn identity(token: HANDLE) -> Result<Identity, String> {
    let mut storage = [0usize; 64];
    let mut session = 0u32;
    let mut elevation = TOKEN_ELEVATION::default();
    let mut len = 0;
    // SAFETY: TokenUser returns an aligned TOKEN_USER followed by its SID. Copy
    // the SID while the buffer is alive. Both fixed-size queries check lengths.
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(storage.as_mut_ptr().cast()),
            size_of_val(&storage) as u32,
            &mut len,
        )
        .map_err(|_| DENIED)?;
        let user = &*storage.as_ptr().cast::<TOKEN_USER>();
        let sid = user.User.Sid;
        let system = IsWellKnownSid(sid, WinLocalSystemSid).as_bool();
        if system {
            return Err(DENIED.into());
        }
        let sid =
            std::slice::from_raw_parts(sid.0.cast::<u8>(), GetLengthSid(sid) as usize).to_vec();
        GetTokenInformation(
            token,
            TokenSessionId,
            Some(std::ptr::addr_of_mut!(session).cast()),
            size_of_val(&session) as u32,
            &mut len,
        )
        .map_err(|_| DENIED)?;
        if len as usize != size_of_val(&session) {
            return Err(DENIED.into());
        }
        GetTokenInformation(
            token,
            TokenElevation,
            Some(std::ptr::addr_of_mut!(elevation).cast()),
            size_of_val(&elevation) as u32,
            &mut len,
        )
        .map_err(|_| DENIED)?;
        if len as usize != size_of_val(&elevation) {
            return Err(DENIED.into());
        }
        Ok(Identity {
            sid,
            session,
            system,
            elevated: elevation.TokenIsElevated != 0,
        })
    }
}

fn elevation_kind(token: HANDLE) -> Result<TOKEN_ELEVATION_TYPE, String> {
    let mut kind = TokenElevationTypeDefault;
    let mut len = 0;
    // SAFETY: The output is exactly one TOKEN_ELEVATION_TYPE.
    unsafe {
        GetTokenInformation(
            token,
            TokenElevationType,
            Some(std::ptr::addr_of_mut!(kind).cast()),
            size_of_val(&kind) as u32,
            &mut len,
        )
        .map_err(|_| DENIED)?;
    }
    if len as usize != size_of_val(&kind) {
        return Err(DENIED.into());
    }
    Ok(kind)
}

fn candidate(
    original: OwnedHandle,
    selection: Selection,
    admin: PSID,
) -> Result<OwnedHandle, String> {
    let raw = HANDLE(original.as_raw_handle());
    // SAFETY: The input and the caller's admin SID buffer remain live. Both
    // successful calls return a new handle whose ownership is transferred once.
    unsafe {
        match selection {
            Selection::Original => Ok(original),
            Selection::Linked => {
                let mut linked = TOKEN_LINKED_TOKEN::default();
                let mut len = 0;
                GetTokenInformation(
                    raw,
                    TokenLinkedToken,
                    Some(std::ptr::addr_of_mut!(linked).cast()),
                    size_of_val(&linked) as u32,
                    &mut len,
                )
                .map_err(|_| DENIED)?;
                let owned = OwnedHandle::from_raw_handle(linked.LinkedToken.0);
                if len as usize != size_of_val(&linked) {
                    return Err(DENIED.into());
                }
                Ok(owned)
            }
            Selection::Restricted => {
                let mut restricted = HANDLE::default();
                let disabled = [SID_AND_ATTRIBUTES {
                    Sid: admin,
                    Attributes: 0,
                }];
                CreateRestrictedToken(
                    raw,
                    LUA_TOKEN | DISABLE_MAX_PRIVILEGE,
                    Some(&disabled),
                    None,
                    None,
                    &mut restricted,
                )
                .map_err(|_| DENIED)?;
                Ok(OwnedHandle::from_raw_handle(restricted.0))
            }
        }
    }
}

pub(super) fn query() -> Result<OwnedHandle, String> {
    let session = query_active_console_session_id();
    if !live_console(session) || current_session() != Some(session) {
        return Err(DENIED.into());
    }
    let mut raw = HANDLE::default();
    // SAFETY: WTS returns an owned handle to the indicated session.
    let original = unsafe {
        WTSQueryUserToken(session, &mut raw).map_err(|_| DENIED)?;
        OwnedHandle::from_raw_handle(raw.0)
    };
    let user = identity(raw)?;
    let kind = if user.elevated {
        elevation_kind(raw)?
    } else {
        TokenElevationTypeDefault
    };
    let selection = select(user.system, user.elevated, kind).ok_or(DENIED)?;
    let mut buffer = [0u32; 17];
    let mut len = size_of_val(&buffer) as u32;
    let admin = PSID(buffer.as_mut_ptr().cast());
    // SAFETY: The aligned buffer stays alive until all SID checks finish.
    unsafe { CreateWellKnownSid(WinBuiltinAdministratorsSid, None, admin, &mut len) }
        .map_err(|_| DENIED)?;
    let selected = candidate(original, selection, admin)?;
    let handle = HANDLE(selected.as_raw_handle());
    if !user.permits(&identity(handle)?, session) || query_active_console_session_id() != session {
        return Err(DENIED.into());
    }
    // Confirm the effective impersonation does not have an enabled admin group.
    {
        let _guard = RevertGuard::enter(handle)?;
        let mut member = BOOL::default();
        // SAFETY: None queries the thread's effective token under the guard.
        unsafe { CheckTokenMembership(None, admin, &mut member) }.map_err(|_| DENIED)?;
        if member.as_bool() {
            return Err(DENIED.into());
        }
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Security::TokenElevationTypeLimited;

    #[test]
    fn selects_only_known_non_system_console_token_routes() {
        for kind in [
            TokenElevationTypeDefault,
            TokenElevationTypeFull,
            TokenElevationTypeLimited,
        ] {
            assert_eq!(select(true, false, kind), None);
            assert_eq!(select(true, true, kind), None);
            assert_eq!(select(false, false, kind), Some(Selection::Original));
        }
        assert_eq!(
            select(false, true, TokenElevationTypeFull),
            Some(Selection::Linked)
        );
        assert_eq!(
            select(false, true, TokenElevationTypeDefault),
            Some(Selection::Restricted)
        );
        assert_eq!(select(false, true, TokenElevationTypeLimited), None);
    }

    #[test]
    fn candidate_must_be_non_elevated_same_user_and_same_console() {
        let user = Identity {
            sid: vec![1],
            session: 7,
            system: false,
            elevated: true,
        };
        let mut candidate = Identity {
            sid: vec![1],
            session: 7,
            system: false,
            elevated: false,
        };
        assert!(user.permits(&candidate, 7));
        assert!(!user.permits(&candidate, 8));
        candidate.elevated = true;
        assert!(!user.permits(&candidate, 7));
        candidate.elevated = false;
        candidate.system = true;
        assert!(!user.permits(&candidate, 7));
        candidate.system = false;
        candidate.session = 8;
        assert!(!user.permits(&candidate, 7));
        candidate.session = 7;
        candidate.sid = vec![2];
        assert!(!user.permits(&candidate, 7));
    }
}
