use super::{
    desktop::inspect_token, query_active_console_session_id, settings_access::AccessChange,
    store::SettingsScope, PipeSecurityConfig, ServiceError,
};
use std::{cell::RefCell, fs::File, os::windows::io::AsRawHandle};
use tailnet_desk_protocol::ServiceIpcRequest;
use windows::{
    core::PWSTR,
    Win32::{
        Foundation::{CloseHandle, LocalFree, BOOL, HANDLE, HLOCAL},
        Security::{
            Authorization::ConvertSidToStringSidW, CheckTokenMembership, CreateWellKnownSid,
            GetTokenInformation, RevertToSelf, TokenSessionId, WinBuiltinAdministratorsSid, PSID,
            TOKEN_QUERY, TOKEN_USER,
        },
        System::{
            Pipes::{GetNamedPipeClientSessionId, ImpersonateNamedPipeClient, PeekNamedPipe},
            RemoteDesktop::WTSQueryUserToken,
            Threading::{GetCurrentThread, OpenThreadToken},
        },
    },
};

pub(crate) struct Caller {
    pub(crate) sid: String,
    pub(crate) session: u32,
    pub(crate) admin: bool,
}

/// Whoever sent the request that this thread carries out.
struct Asker {
    waits: Box<dyn Fn() -> bool>,
    /// Something is stored already, so the rest of the change is made as well.
    begun: bool,
    /// The change takes access away, but not only that.
    mixed: bool,
}

thread_local! {
    static ASKER: RefCell<Option<Asker>> = const { RefCell::new(None) };
}

/// Carries out a change that is only stored while `waits` says that its caller is still there.
/// A caller that gave up has been told that the change failed.
pub(crate) fn while_asked<T>(waits: impl Fn() -> bool + 'static, change: impl FnOnce() -> T) -> T {
    struct Forget;
    impl Drop for Forget {
        fn drop(&mut self) {
            ASKER.set(None);
        }
    }
    ASKER.set(Some(Asker {
        waits: Box::new(waits),
        begun: false,
        mixed: false,
    }));
    let _forget = Forget;
    change()
}

/// The request has waited for its turn. What it wrote before that decides nothing.
pub(crate) fn turn_came() {
    ASKER.with_borrow_mut(|asker| {
        if let Some(asker) = asker {
            asker.begun = false;
        }
    });
}

/// Ask this right before the first thing is stored, not before what prepares it. Always
/// allowed outside of a request.
pub(crate) fn still_asked() -> Result<(), ServiceError> {
    ASKER.with_borrow(|asker| match asker {
        Some(asker) if !asker.begun && !(asker.waits)() => {
            if asker.mixed {
                tracing::warn!(
                    "nobody waited for a change of the settings any more, so the stricter \
                     ones among them were not stored either"
                );
            }
            Err(ServiceError::PipeIo(
                "the caller no longer waits for the change".into(),
            ))
        }
        _ => Ok(()),
    })
}

/// Something of the change is stored now. The rest follows, or this is taken back.
pub(crate) fn begun() {
    ASKER.with_borrow_mut(|asker| {
        if let Some(asker) = asker {
            asker.begun = true;
        }
    });
}

/// Say what the change does once that is known, before anything of it is stored. One that
/// only takes access away is made however late it is.
pub(crate) fn changes_access(change: AccessChange) {
    match change {
        AccessChange::Narrower => ASKER.set(None),
        AccessChange::Mixed => ASKER.with_borrow_mut(|asker| {
            if let Some(asker) = asker {
                asker.mixed = true;
            }
        }),
        AccessChange::Other => {}
    }
}

/// A client closes its end once it gives up.
pub(crate) fn client_waits(pipe: &File) -> bool {
    // SAFETY: The handle is live, and every output is optional.
    unsafe { PeekNamedPipe(HANDLE(pipe.as_raw_handle()), None, 0, None, None, None) }.is_ok()
}

fn denied() -> ServiceError {
    ServiceError::AccessDenied("unverified pipe client".into())
}

impl Caller {
    pub(crate) fn authorize(
        &self,
        security: &PipeSecurityConfig,
        active: u32,
        req: &ServiceIpcRequest,
    ) -> Result<SettingsScope, ServiceError> {
        if self.sid == "S-1-5-18" && security.allow_system {
            return Ok(SettingsScope::Admin);
        }
        if self.session != active || active == 0 || active == u32::MAX {
            return Err(denied());
        }
        if self.admin && security.allow_administrators {
            return Ok(SettingsScope::Admin);
        }
        if security.allowed_user_sid.as_ref() == Some(&self.sid)
            && crate::settings_access::console_user_allowed(req)
        {
            return SettingsScope::console(&self.sid).ok_or_else(denied);
        }
        Err(denied())
    }
}

fn sid(user: &TOKEN_USER) -> Result<String, ServiceError> {
    let mut ptr = PWSTR::null();
    // SAFETY: The token storage remains live until the string is copied.
    unsafe {
        ConvertSidToStringSidW(user.User.Sid, &mut ptr)?;
        let text = ptr.to_string();
        let _ = LocalFree(HLOCAL(ptr.0.cast()));
        text.map_err(|_| denied())
    }
}

pub(crate) fn active_user_sid() -> Option<String> {
    let active = query_active_console_session_id();
    if active == 0 || active == u32::MAX {
        return None;
    }
    let mut token = HANDLE::default();
    // SAFETY: WTS returns an owned token. inspect_token closes it on all paths.
    let value = unsafe {
        WTSQueryUserToken(active, &mut token).ok()?;
        inspect_token(token, sid).ok()?.ok()?
    };
    super::validate_sid(&value).ok()?;
    (query_active_console_session_id() == active).then_some(value)
}

struct Revert;
impl Drop for Revert {
    fn drop(&mut self) {
        // SAFETY: This guard is created only after successful impersonation.
        if unsafe { RevertToSelf() }.is_err() {
            std::process::abort();
        }
    }
}

pub(crate) fn identify(pipe: HANDLE) -> Result<Caller, ServiceError> {
    let mut session = 0;
    let mut token = HANDLE::default();
    // SAFETY: The caller owns this pipe and has just read one complete message.
    // No asynchronous suspension or handler dispatch occurs while impersonating.
    unsafe {
        GetNamedPipeClientSessionId(pipe, &mut session)?;
        ImpersonateNamedPipeClient(pipe)?;
        let revert = Revert;
        OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token)?;
        drop(revert);
    }
    let mut admin = BOOL::default();
    let mut token_session = 0u32;
    let mut bytes = 0;
    let mut buffer = [0u32; 17];
    let mut size = size_of_val(&buffer) as u32;
    let group = PSID(buffer.as_mut_ptr().cast());
    // SAFETY: group is aligned and writable. CheckTokenMembership ignores
    // deny-only groups. TokenSessionId is a single DWORD, checked against WTS.
    let verified = unsafe {
        CreateWellKnownSid(WinBuiltinAdministratorsSid, None, group, &mut size)
            .and_then(|_| CheckTokenMembership(token, group, &mut admin))
            .and_then(|_| {
                GetTokenInformation(
                    token,
                    TokenSessionId,
                    Some(std::ptr::addr_of_mut!(token_session).cast()),
                    4,
                    &mut bytes,
                )
            })
    };
    if verified.is_err() || bytes != 4 || token_session != session {
        // SAFETY: The token is still owned by this function.
        unsafe {
            let _ = CloseHandle(token);
        }
        return Err(denied());
    }
    // SAFETY: Transfer ownership of the query token for the final SID lookup.
    let sid = unsafe { inspect_token(token, sid)?? };
    Ok(Caller {
        sid,
        session,
        admin: admin.as_bool(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn privacy_requires_the_disconnect_principal() {
        let user = "S-1-5-21-11-22-33-44";
        let other = "S-1-5-21-11-22-33-99";
        let security = PipeSecurityConfig {
            allowed_user_sid: Some(user.into()),
            ..Default::default()
        };
        for (sid, session, admin, allowed) in [
            (user, 3, false, true),
            (user, 2, false, false),
            (other, 3, false, false),
            (other, 3, true, true),
            (other, 2, true, false),
            ("S-1-5-18", 0, false, true),
        ] {
            let caller = Caller {
                sid: sid.into(),
                session,
                admin,
            };
            let disconnect = caller
                .authorize(
                    &security,
                    3,
                    &ServiceIpcRequest::DisconnectHostSession { session_id: None },
                )
                .ok();
            for paused in [true, false] {
                let scope = caller
                    .authorize(
                        &security,
                        3,
                        &ServiceIpcRequest::SetHostPrivacyPaused {
                            paused,
                            session_id: None,
                            pause: None,
                        },
                    )
                    .ok();
                assert_eq!(scope.is_some(), allowed);
                assert!(scope == disconnect);
            }
        }
    }

    #[test]
    fn set_pre_login_access_requires_admin_or_system_and_denies_console_user() {
        let user = "S-1-5-21-11-22-33-44";
        let security = PipeSecurityConfig {
            allowed_user_sid: Some(user.into()),
            ..Default::default()
        };
        let non_admin = Caller {
            sid: user.into(),
            session: 3,
            admin: false,
        };
        let admin = Caller {
            sid: user.into(),
            session: 3,
            admin: true,
        };
        let system = Caller {
            sid: "S-1-5-18".into(),
            session: 0,
            admin: false,
        };
        for enabled in [true, false] {
            let req = ServiceIpcRequest::SetPreLoginAccess {
                enabled,
                state: None,
            };
            assert!(non_admin.authorize(&security, 3, &req).is_err());
            assert!(admin.authorize(&security, 3, &req).ok() == Some(SettingsScope::Admin));
            assert!(system.authorize(&security, 3, &req).ok() == Some(SettingsScope::Admin));
        }
        // Read-only status refresh is allowed for the active console user.
        assert!(non_admin
            .authorize(&security, 3, &ServiceIpcRequest::RefreshPreLoginStatus)
            .is_ok());
    }

    #[test]
    fn hevc_and_curtain_permissions_require_active_console_admin_or_system() {
        let user = "S-1-5-21-11-22-33-44";
        let other = "S-1-5-21-11-22-33-99";
        let security = PipeSecurityConfig {
            allowed_user_sid: Some(user.into()),
            ..Default::default()
        };
        for (sid, session, admin, allowed) in [
            (user, 3, false, true),
            (user, 2, false, false),
            (other, 3, false, false),
            (other, 3, true, true),
            (other, 2, true, false),
            ("S-1-5-18", 0, false, true),
        ] {
            let caller = Caller {
                sid: sid.into(),
                session,
                admin,
            };
            for enabled in [true, false] {
                for req in [
                    ServiceIpcRequest::SetAllowHevc { enabled },
                    ServiceIpcRequest::SetAllowHostCurtain { enabled },
                ] {
                    let res = caller.authorize(&security, 3, &req);
                    assert_eq!(
                        res.is_ok(),
                        allowed,
                        "{req:?} sid={sid} session={session} admin={admin}"
                    );
                }
            }
        }
    }
}
