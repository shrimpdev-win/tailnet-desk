//! Select and validate a non-elevated user before any console file access.
use super::{FileError, RevertGuard};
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

pub(super) fn query() -> Result<OwnedHandle, FileError> {
    let session = query_active_console_session_id();
    let mut check = Check::new("console", session);
    let fail =
        |check: &Check, reason: &'static str| FileError::with_diag(reason, check.last_diag());
    if !live_console(session) || current_session() != Some(session) {
        let reason = check.warn("inactive_session", None);
        return Err(fail(&check, reason));
    }
    let mut raw = HANDLE::default();
    // SAFETY: WTS returns an owned handle to the indicated session.
    let original = unsafe {
        WTSQueryUserToken(session, &mut raw)
            .map_err(|e| fail(&check, check.warn("query_console", Some(&e))))?;
        OwnedHandle::from_raw_handle(raw.0)
    };
    let user = check.inspect(raw).map_err(|r| fail(&check, r))?;
    let selection = select(&user).ok_or_else(|| {
        let reason = check.warn("unknown_elevation", None);
        fail(&check, reason)
    })?;
    let selected = candidate(original, selection, &check).map_err(|r| fail(&check, r))?;
    let handle = HANDLE(selected.as_raw_handle());
    let mut check = Check::new("candidate", session);
    let selected_user = check.inspect(handle).map_err(|r| fail(&check, r))?;
    if !same_user(&user, &selected_user, selection) {
        let reason = check.warn("user_or_access_changed", None);
        return Err(fail(&check, reason));
    }
    check
        .verify(handle, selection == Selection::Restricted)
        .map_err(|r| fail(&check, r))?;
    // Confirm the effective impersonation before any directory or file access.
    let effective_admin = {
        let _guard = RevertGuard::enter(handle)?;
        check.membership(None).map_err(|r| fail(&check, r))
    }?;
    if effective_admin {
        let reason = check.warn("effective_admin", None);
        return Err(fail(&check, reason));
    }
    if query_active_console_session_id() != session {
        let reason = check.warn("session_changed", None);
        return Err(fail(&check, reason));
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

    #[test]
    fn impersonated_membership_check_uses_open_as_self_and_avoids_access_denied() {
        use windows::{
            core::{HSTRING, PWSTR},
            Win32::{
                Foundation::{LocalFree, BOOL, ERROR_ACCESS_DENIED, HLOCAL},
                Security::{
                    Authorization::{
                        ConvertSidToStringSidW,
                        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
                    },
                    CheckTokenMembership, CreateWellKnownSid, SetKernelObjectSecurity, TokenUser,
                    WinWorldSid, DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
                    TOKEN_ACCESS_MASK, TOKEN_USER,
                },
                Storage::FileSystem::WRITE_DAC,
                System::Threading::{GetCurrentThread, OpenThreadToken},
            },
        };

        let session = current_session().unwrap();
        let mut proc_raw = HANDLE::default();
        // SAFETY: Opens the current process token for query/duplication only.
        let proc_token = unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ADJUST_DEFAULT,
                &mut proc_raw,
            )
            .unwrap();
            OwnedHandle::from_raw_handle(proc_raw.0)
        };

        // Read the current process owner SID so we can grant access exclusively
        // to the process identity (and SYSTEM) on the impersonated thread token DACL,
        // reproducing the exact SYSTEM-created thread token access semantics without
        // requiring LocalSystem or administrator elevation.
        let owner_sid = unsafe {
            let mut storage = [0usize; 64];
            let mut len = 0;
            GetTokenInformation(
                HANDLE(proc_token.as_raw_handle()),
                TokenUser,
                Some(storage.as_mut_ptr().cast()),
                size_of_val(&storage) as u32,
                &mut len,
            )
            .unwrap();
            let user = &*storage.as_ptr().cast::<TOKEN_USER>();
            let mut text = PWSTR::null();
            ConvertSidToStringSidW(user.User.Sid, &mut text).unwrap();
            let sid = text.to_string().unwrap();
            let _ = LocalFree(HLOCAL(text.0.cast()));
            sid
        };

        // Build a restricted token with Administrators disabled and SidsToRestrict = [WinWorldSid].
        // Because WinWorldSid is absent from the thread token's DACL below,
        // OpenThreadToken(..., OpenAsSelf = FALSE) (called internally by
        // CheckTokenMembership(NULL, ...)) fails with ERROR_ACCESS_DENIED (5),
        // while OpenThreadToken(..., OpenAsSelf = TRUE) succeeds via the process identity.
        let mut check = Check::new("regression", session);
        let mut admin_buf = [0u32; 17];
        let admin_sid = check.admin(&mut admin_buf).unwrap();
        let mut world_buf = [0u32; 17];
        let world_sid = PSID(world_buf.as_mut_ptr().cast());
        let mut world_len = size_of_val(&world_buf) as u32;
        // SAFETY: Both SID buffers are aligned and sized to SECURITY_MAX_SID_SIZE.
        let restricted = unsafe {
            CreateWellKnownSid(WinWorldSid, None, world_sid, &mut world_len).unwrap();
            let disabled = [SID_AND_ATTRIBUTES {
                Sid: admin_sid,
                Attributes: 0,
            }];
            let restricting = [SID_AND_ATTRIBUTES {
                Sid: world_sid,
                Attributes: 0,
            }];
            let mut raw = HANDLE::default();
            CreateRestrictedToken(
                HANDLE(proc_token.as_raw_handle()),
                LUA_TOKEN | DISABLE_MAX_PRIVILEGE,
                Some(&disabled),
                None,
                Some(&restricting),
                &mut raw,
            )
            .unwrap();
            OwnedHandle::from_raw_handle(raw.0)
        };

        // Outside impersonation, check.membership(None) must fail closed.
        assert!(check.membership(None).is_err());
        assert!(check
            .last_diag()
            .as_deref()
            .is_some_and(|d| d.starts_with("thread_token:")));

        // Build the security descriptor BEFORE impersonating so SDDL conversion
        // does not run under the restricted token.
        let sddl = if owner_sid == "S-1-5-18" {
            "D:P(A;;GA;;;SY)".to_owned()
        } else {
            format!("D:P(A;;GA;;;SY)(A;;GA;;;{owner_sid})")
        };
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: Valid SDDL string converted to a LocalAlloc security descriptor.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(sddl),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .unwrap();
        }

        // Impersonate the restricted token via RevertGuard::enter and lock the
        // thread token object's DACL to process-owner + SYSTEM only (no WinWorldSid).
        let handle = HANDLE(restricted.as_raw_handle());
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = RevertGuard::enter(handle).unwrap();
            // SAFETY: Modifies only the current test thread's temporary impersonation token DACL.
            unsafe {
                let mut thread_tok_raw = HANDLE::default();
                OpenThreadToken(
                    GetCurrentThread(),
                    TOKEN_ACCESS_MASK(WRITE_DAC.0),
                    true,
                    &mut thread_tok_raw,
                )
                .unwrap();
                let thread_tok = OwnedHandle::from_raw_handle(thread_tok_raw.0);
                SetKernelObjectSecurity(
                    HANDLE(thread_tok.as_raw_handle()),
                    DACL_SECURITY_INFORMATION,
                    sd,
                )
                .unwrap();

                // Prove the exact live bug reproduces: CheckTokenMembership(NULL, ...)
                // fails with ERROR_ACCESS_DENIED (5) because it uses OpenAsSelf = FALSE.
                let mut legacy_member = BOOL::default();
                let legacy_err =
                    CheckTokenMembership(HANDLE::default(), admin_sid, &mut legacy_member)
                        .expect_err("CheckTokenMembership(NULL) must fail with err 5");
                assert_eq!(legacy_err.code(), ERROR_ACCESS_DENIED.to_hresult());
            }

            // Prove the fix works end-to-end: check.membership(None) opens the thread
            // token with OpenAsSelf = TRUE and evaluates the impersonated token cleanly.
            assert_eq!(check.membership(None), Ok(false));
        }));
        // SAFETY: sd was allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe {
            let _ = LocalFree(HLOCAL(sd.0));
        }
        if let Err(payload) = outcome {
            std::panic::resume_unwind(payload);
        }

        // After RevertGuard drops, the thread is no longer impersonating and
        // check.membership(None) must fail closed again.
        assert!(check.membership(None).is_err());
    }
}
