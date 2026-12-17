use super::{
    desktop::inspect_token, query_active_console_session_id, PipeSecurityConfig, ServiceError,
};
use tailnet_desk_protocol::{ServiceIpcRequest, DEFAULT_PORT};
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
            Pipes::{GetNamedPipeClientSessionId, ImpersonateNamedPipeClient},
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

fn denied() -> ServiceError {
    ServiceError::AccessDenied("unverified pipe client".into())
}

impl Caller {
    // Session admission and machine policy are separate. Every pipe dispatch
    // must pass both, even when the SID is explicitly listed in the pipe DACL.
    pub(crate) fn authorize_dispatch(
        &self,
        security: &PipeSecurityConfig,
        active: u32,
        req: &ServiceIpcRequest,
    ) -> Result<(), ServiceError> {
        self.authorize(security, active, req)?;
        if matches!(
            req,
            ServiceIpcRequest::ConfigureFirewall { .. }
                | ServiceIpcRequest::SetHostEnabled { .. }
                | ServiceIpcRequest::SetUnattendedPin { .. }
                | ServiceIpcRequest::SetHostOptions { .. }
                | ServiceIpcRequest::SetRememberPolicy { .. }
                | ServiceIpcRequest::RevokeRememberedDevice { .. }
                | ServiceIpcRequest::SendSas { .. }
        ) && !(self.admin
            && (security.allow_administrators || (security.allow_system && self.sid == "S-1-5-18")))
        {
            return Err(denied());
        }
        Ok(())
    }

    pub(crate) fn authorize(
        &self,
        security: &PipeSecurityConfig,
        active: u32,
        req: &ServiceIpcRequest,
    ) -> Result<(), ServiceError> {
        if self.sid == "S-1-5-18" && security.allow_system {
            return Ok(());
        }
        if self.session != active || active == 0 || active == u32::MAX {
            return Err(denied());
        }
        if self.admin && security.allow_administrators {
            return Ok(());
        }
        if security.allowed_user_sid.as_ref() == Some(&self.sid)
            && matches!(
                req,
                ServiceIpcRequest::GetStatus
                    | ServiceIpcRequest::QueryDesktop
                    | ServiceIpcRequest::GetHostSnapshot
                    | ServiceIpcRequest::SetHostEnabled { .. }
                    | ServiceIpcRequest::SetUnattendedPin { .. }
                    | ServiceIpcRequest::SetRememberPolicy { .. }
                    | ServiceIpcRequest::RevokeRememberedDevice { .. }
                    | ServiceIpcRequest::RespondApproval { .. }
                    | ServiceIpcRequest::DisconnectHostSession
                    | ServiceIpcRequest::SetHostOptions { .. }
                    | ServiceIpcRequest::ConfigureFirewall {
                        port: DEFAULT_PORT,
                        ..
                    }
            )
        {
            return Ok(());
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

#[test]
fn machine_changes_require_enabled_admin_membership_at_dispatch() {
    use ServiceIpcRequest::*;
    let mut user = Caller {
        sid: "S-1-5-21-11-22-33-44".into(),
        session: 1,
        admin: false,
    };
    let mut cfg = PipeSecurityConfig {
        allowed_user_sid: Some(user.sid.clone()),
        ..Default::default()
    };
    for request in [
        ConfigureFirewall {
            port: DEFAULT_PORT,
            interface_ip: "100.64.0.1".into(),
            enable: true,
        },
        SetHostEnabled { enabled: true },
        SetUnattendedPin {
            enabled: false,
            pin: None,
        },
        SetHostOptions {
            options: super::store::default_host_options(),
        },
        SetRememberPolicy { enabled: true },
        RevokeRememberedDevice { id: "id".into() },
        SendSas { session_id: None },
    ] {
        user.admin = false;
        assert!(user.authorize_dispatch(&cfg, 1, &GetHostSnapshot).is_ok());
        assert!(user.authorize_dispatch(&cfg, 1, &request).is_err());
        user.admin = true;
        assert!(user.authorize_dispatch(&cfg, 1, &request).is_ok());
        assert!(user.authorize_dispatch(&cfg, 2, &request).is_err());
        cfg.allow_administrators = false;
        assert!(user.authorize_dispatch(&cfg, 1, &request).is_err());
        cfg.allow_administrators = true;
    }
}
