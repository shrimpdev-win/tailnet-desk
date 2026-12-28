use serde::{Deserialize, Serialize};
use tailnet_desk_protocol::{DesktopKind, SecurityLogBucket, SecurityLogEntry, PIPE_NAME};
mod caller;
pub mod clipboard_commit;
mod desktop;
pub mod file_drag;
mod helper;
mod host_manager;
mod host_worker;
mod host_writer;
mod listening;
mod log_file;
pub mod manage;
pub mod partial_files;
pub mod pointed;
pub mod prelogin;
pub use helper::{
    notify_power_resume, notify_session_change, run_desktop_observer, SessionHelperLauncher,
};
pub use host_manager::{install_global_manager, HostManager, STATE_CHANGED_MSG};
pub use host_worker::{
    host_hevc_advertisable, host_hevc_effective, negotiate_host_hello_extensions,
    numbered_file_name, run_host_worker, serve_local_selection, write_gated_frame,
};
pub use host_writer::{HostSessionWriter, HostStop};
pub use listening::Listening;
pub use log_file::{flush_log, keep_app_log, keep_log};
pub mod picture_log;
mod pipe;
mod pipe_io;
mod requests;
mod settings_access;
pub use settings_access::{
    apply_change, classify_host_options_diff, classify_request, options_both_allow,
};
pub mod shortcut;
mod store;
pub mod user_picker;
pub mod window_move;
mod worker_ipc;
pub use desktop::*;
pub use pipe::{ServiceIpcClient, ServiceIpcServer};
pub use store::totp_otc::UnattendedAccess;
pub use store::{
    check_uac_control_policy, device_digest, inbound_declined, is_reconnect_client_name,
    reconnect_client_name, set_uac_control_policy, DeviceAttempt, DeviceAuth, DeviceChangeGuard,
    DeviceSession, HostConfig, HostStore, PeerPolicyChange, RememberOffer, STORED_FILE_IN_USE,
};

pub const SERVICE_NAME: &str = "TailnetDeskSvc";
pub const SERVICE_DISPLAY_NAME: &str = "TailnetDesk Remote Desktop Service";
pub const BUILD_SHA: &str = env!("TND_BUILD_SHA");

pub(crate) fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl HostStore {
    // Keep credentials, client labels and raw errors out of audit events. Only
    // verified peer metadata or the target of a local policy edit belongs here.
    pub(crate) fn audit(
        &self,
        bucket: SecurityLogBucket,
        event: &'static str,
        peer: Option<(&str, &str, &str)>,
        detail: &'static str,
    ) {
        self.audit_with_session(bucket, event, peer, detail, None);
    }

    pub(crate) fn audit_with_session(
        &self,
        bucket: SecurityLogBucket,
        event: &'static str,
        peer: Option<(&str, &str, &str)>,
        detail: &'static str,
        session_id: Option<&str>,
    ) {
        let (id, name, ip) = peer.unwrap_or_default();
        let clean = |value: &str, limit| {
            value[..value.floor_char_boundary(limit)]
                .chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
        };
        let entry = SecurityLogEntry {
            id: 0,
            ts_unix: now_unix(),
            last_seen_unix: None,
            session_id: session_id.map(|id| clean(id, 128)),
            bucket,
            event: event.into(),
            peer_id: clean(id, 256),
            peer_name: clean(name, 192),
            peer_ip: ip
                .parse::<std::net::Ipv4Addr>()
                .map(|v| v.to_string())
                .unwrap_or_default(),
            detail: detail.into(),
            count: 1,
        };
        if self.append_security_log(entry).is_err() {
            tracing::warn!(event, "Could not save host security event");
        }
    }
}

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
    /// A stored file cannot be read or decrypted now, although nothing is wrong with it. It is
    /// neither missing nor damaged, so nothing may be concluded from it or saved over it.
    #[error("win32 error: {0}")]
    NotNow(String),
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
    /// Whether Windows reports the service as running or starting. `None` if it does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_runs: Option<bool>,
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
        service_runs: None,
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
