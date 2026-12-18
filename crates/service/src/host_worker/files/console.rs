//! Select and validate a non-elevated user before any console file access.
use super::RevertGuard;
use crate::{
    current_session,
    helper::console_user::{Check, User},
    live_console, query_active_console_session_id,
};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows::Win32::{
    Foundation::HANDLE,
    Security::{
        CreateRestrictedToken, GetTokenInformation, TokenElevationTypeDefault,
        TokenElevationTypeFull, TokenElevationTypeLimited, TokenLinkedToken, DISABLE_MAX_PRIVILEGE,
        LUA_TOKEN, SID_AND_ATTRIBUTES, TOKEN_LINKED_TOKEN,
    },
    System::RemoteDesktop::WTSQueryUserToken,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Selection {
    Original,
    Linked,
    Restricted,
}

fn select(user: &User) -> Option<Selection> {
    // Check the enabled group separately. Some configurations expose an
    // active administrator group even without an elevation flag.
    if !user.elevated && user.member {
        Some(Selection::Restricted)
    } else if user.kind == TokenElevationTypeFull {
        Some(Selection::Linked)
    } else if user.elevated && user.kind == TokenElevationTypeDefault {
        Some(Selection::Restricted)
    } else if !user.elevated
        && (user.kind == TokenElevationTypeDefault || user.kind == TokenElevationTypeLimited)
    {
        Some(Selection::Original)
    } else {
        None
    }
}

fn candidate(
    original: OwnedHandle,
    selection: Selection,
    check: &Check,
) -> Result<OwnedHandle, &'static str> {
    let raw = HANDLE(original.as_raw_handle());
    // SAFETY: The input and admin SID buffer remain live. Both successful calls
    // return a new handle whose ownership is transferred exactly once.
    unsafe {
        match selection {
            Selection::Original => Ok(original),
            Selection::Linked => {
                let mut linked = TOKEN_LINKED_TOKEN::default();
                let mut len = 0;
                GetTokenInformation(
                    raw,
                    TokenLinkedToken,
                    Some((&raw mut linked).cast()),
                    size_of_val(&linked) as u32,
                    &mut len,
                )
                .map_err(|e| check.warn("linked", Some(&e)))?;
                let owned = OwnedHandle::from_raw_handle(linked.LinkedToken.0);
                if len as usize != size_of_val(&linked) {
                    return Err(check.warn("linked_size", None));
                }
                Ok(owned)
            }
            Selection::Restricted => {
                let mut buffer = [0u32; 17];
                let disabled = [SID_AND_ATTRIBUTES {
                    Sid: check.admin(&mut buffer)?,
                    Attributes: 0,
                }];
                let mut restricted = HANDLE::default();
                CreateRestrictedToken(
                    raw,
                    LUA_TOKEN | DISABLE_MAX_PRIVILEGE,
                    Some(&disabled),
                    None,
                    None,
                    &mut restricted,
                )
                .map_err(|e| check.warn("restrict", Some(&e)))?;
                let owned = OwnedHandle::from_raw_handle(restricted.0);
                check.lower_copy(restricted)?;
                Ok(owned)
            }
        }
    }
}

fn same_user(user: &User, selected: &User, selection: Selection) -> bool {
    user.sid == selected.sid
        && !selected.member
        && (!selected.elevated || selection == Selection::Restricted)
}

pub(super) fn query() -> Result<OwnedHandle, String> {
    let session = query_active_console_session_id();
    let mut check = Check::new("console", session);
    if !live_console(session) || current_session() != Some(session) {
        return Err(check.warn("inactive_session", None).into());
    }
    let mut raw = HANDLE::default();
    // SAFETY: WTS returns an owned handle to the indicated session.
    let original = unsafe {
        WTSQueryUserToken(session, &mut raw).map_err(|e| check.warn("query_console", Some(&e)))?;
        OwnedHandle::from_raw_handle(raw.0)
    };
    let user = check.inspect(raw)?;
    let selection = select(&user).ok_or_else(|| check.warn("unknown_elevation", None))?;
    let selected = candidate(original, selection, &check)?;
    let handle = HANDLE(selected.as_raw_handle());
    let mut check = Check::new("candidate", session);
    let selected_user = check.inspect(handle)?;
    if !same_user(&user, &selected_user, selection) {
        return Err(check.warn("user_or_access_changed", None).into());
    }
    check.verify(handle, selection == Selection::Restricted)?;
    // Confirm the effective impersonation before any directory or file access.
    {
        let _guard = RevertGuard::enter(handle)?;
        if check.membership(None)? {
            return Err(check.warn("effective_admin", None).into());
        }
    }
    if query_active_console_session_id() != session {
        return Err(check.warn("session_changed", None).into());
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::{
        Security::{TOKEN_ADJUST_DEFAULT, TOKEN_DUPLICATE, TOKEN_QUERY},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    fn account() -> User {
        User {
            sid: "caller".to_owned(),
            elevated: false,
            kind: TokenElevationTypeDefault,
            member: false,
        }
    }

    #[test]
    fn routes_enabled_admin_even_when_elevation_bit_is_clear() {
        let mut user = account();
        assert_eq!(select(&user), Some(Selection::Original));
        user.member = true;
        assert_eq!(select(&user), Some(Selection::Restricted));
        user.elevated = true;
        assert_eq!(select(&user), Some(Selection::Restricted));
        user.kind = TokenElevationTypeFull;
        assert_eq!(select(&user), Some(Selection::Linked));
        user.kind = TokenElevationTypeLimited;
        assert_eq!(select(&user), None);
        user.elevated = false;
        assert_eq!(select(&user), Some(Selection::Restricted));
        user.member = false;
        assert_eq!(select(&user), Some(Selection::Original));
    }

    #[test]
    fn candidate_must_match_and_cannot_retain_enabled_administrators() {
        let user = account();
        let mut other = account();
        assert!(same_user(&user, &other, Selection::Original));
        other.elevated = true;
        assert!(!same_user(&user, &other, Selection::Original));
        assert!(!same_user(&user, &other, Selection::Linked));
        assert!(same_user(&user, &other, Selection::Restricted));
        other.member = true;
        assert!(!same_user(&user, &other, Selection::Restricted));
        other.member = false;
        other.sid = "different".to_owned();
        assert!(!same_user(&user, &other, Selection::Restricted));
    }

    #[test]
    fn restricted_copy_keeps_session_and_drops_privileges() {
        let session = current_session().unwrap();
        let mut raw = HANDLE::default();
        // SAFETY: Only the caller's own process is opened. The test never
        // installs a thread context, launches a process, or modifies the input.
        let original = unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ADJUST_DEFAULT,
                &mut raw,
            )
            .unwrap();
            OwnedHandle::from_raw_handle(raw.0)
        };
        let mut check = Check::new("test", session);
        if crate::is_running_as_system() {
            assert!(check.inspect(raw).is_err());
            return;
        }
        let user = check.inspect(raw).unwrap();
        let copy = candidate(original, Selection::Restricted, &check).unwrap();
        let handle = HANDLE(copy.as_raw_handle());
        let mut check = Check::new("test_copy", session);
        let selected = check.inspect(handle).unwrap();
        assert!(same_user(&user, &selected, Selection::Restricted));
        check.verify(handle, true).unwrap();
        assert!(Check::new("wrong_session", session.wrapping_add(1))
            .inspect(handle)
            .is_err());
    }
}
