use serde::{Deserialize, Serialize};
use tailnet_desk_protocol::{DesktopKind, PIPE_NAME};
mod caller;
mod desktop;
mod helper;
mod host_manager;
mod host_worker;
pub mod manage;
pub use helper::{
    notify_power_resume, notify_session_change, run_desktop_observer, SessionHelperLauncher,
};
pub use host_manager::{install_global_manager, HostManager};
pub use host_worker::{run_host_worker, serve_local_selection};
mod pipe;
mod requests;
mod store;
pub mod user_picker;
pub mod window_move;
mod worker_ipc;
pub use desktop::*;
pub use pipe::{ServiceIpcClient, ServiceIpcServer};
pub use store::{
    check_uac_control_policy, device_digest, set_uac_control_policy, DeviceAttempt, DeviceAuth,
    DeviceChangeGuard, DeviceSession, HostConfig, HostStore, RememberOffer,
};

pub const SERVICE_NAME: &str = "TailnetDeskSvc";
pub const SERVICE_DISPLAY_NAME: &str = "TailnetDesk Remote Desktop Service";
pub const BUILD_SHA: &str = env!("TND_BUILD_SHA");

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error("first instance denied: service pipe name may be occupied")]
    PipeSquatted,
    #[error("invalid windows SID: {0}")]
    InvalidSid(String),
    #[error("named pipe io error: {0}")]
    PipeIo(String),
    #[error("access denied: {0}")]
    AccessDenied(String),
    #[error("SoftwareSASGeneration policy is not enabled for services")]
    SasPolicyDisabled,
    #[error("win32 error: {0}")]
    Win32(String),
    #[error("protocol error: {0}")]
    Protocol(#[from] tailnet_desk_protocol::ProtocolError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipeSecurityConfig {
    pub allow_system: bool,
    pub allow_administrators: bool,
    pub allowed_user_sid: Option<String>,
}

impl Default for PipeSecurityConfig {
    fn default() -> Self {
        Self {
            allow_system: true,
            allow_administrators: true,
            allowed_user_sid: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceStatusSnapshot {
    pub running_as_system: bool,
    pub active_session_id: u32,
    pub active_desktop: DesktopKind,
    pub sas_policy_enabled: bool,
    pub pipe_name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_sha: Option<String>,
}

pub fn collect_local_service_snapshot() -> ServiceStatusSnapshot {
    ServiceStatusSnapshot {
        running_as_system: is_running_as_system(),
        active_session_id: query_active_console_session_id(),
        active_desktop: helper::reported_desktop(),
        sas_policy_enabled: check_software_sas_policy().unwrap_or(false),
        pipe_name: PIPE_NAME.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        build_sha: Some(BUILD_SHA.to_owned()),
    }
}

pub fn validate_sid(sid: &str) -> Result<(), ServiceError> {
    let invalid = || ServiceError::InvalidSid(sid.to_owned());
    let mut parts = sid
        .strip_prefix("S-1-5-21-")
        .or_else(|| sid.strip_prefix("S-1-12-1-"))
        .ok_or_else(invalid)?
        .split('-');
    for _ in 0..4 {
        let part = parts.next().ok_or_else(invalid)?;
        if part.is_empty()
            || part.len() > 10
            || (part.len() > 1 && part.starts_with('0'))
            || !part.bytes().all(|b| b.is_ascii_digit())
            || part.parse::<u32>().is_err()
        {
            return Err(invalid());
        }
    }
    if parts.next().is_some() {
        return Err(invalid());
    }
    Ok(())
}

// Generic read/write without FILE_CREATE_PIPE_INSTANCE.
const CLIENT_ACCESS: u32 = 0x0012019B;

pub fn build_pipe_sddl(cfg: &PipeSecurityConfig) -> Result<String, ServiceError> {
    let mut sddl = String::from("D:P");
    if cfg.allow_system {
        sddl.push_str("(A;;GA;;;SY)");
    }
    if cfg.allow_administrators {
        sddl.push_str("(A;;GA;;;BA)");
    }
    if let Some(sid) = &cfg.allowed_user_sid {
        validate_sid(sid)?;
        sddl.push_str(&format!("(A;;0x{CLIENT_ACCESS:08X};;;{sid})"));
    }
    if sddl == "D:P" {
        return Err(ServiceError::AccessDenied("empty pipe allowlist".into()));
    }
    Ok(sddl)
}

#[cfg(test)]
mod tests;
