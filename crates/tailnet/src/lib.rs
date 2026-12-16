use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

mod auth;
mod client;
mod firewall;
mod platform;
pub mod tls;
pub use auth::*;
pub use client::CliTailscaleClient;
pub use firewall::{installed_service_path, WindowsFirewallManager};
pub use tls::*;

pub const TAILNET_CIDR: &str = "100.64.0.0/10";
pub const QUAD100_IP: std::net::Ipv4Addr = std::net::Ipv4Addr::new(100, 100, 100, 100);
pub const FIREWALL_RULE_NAME: &str = "TailnetDesk-Remote-In";

#[derive(Debug, thiserror::Error)]
pub enum TailnetError {
    #[error(
        "forbidden bind address (only Tailscale 100.64.0.0/10 excluding Quad100 is allowed): {0}"
    )]
    ForbiddenBindAddress(std::net::SocketAddr),
    #[error("quad100 address 100.100.100.100 is forbidden")]
    Quad100Forbidden,
    #[error("tailscale cli not installed or unreachable: {0}")]
    TailscaleUnavailable(String),
    #[error("peer not verified in current tailnet: {0}")]
    PeerNotVerified(String),
    #[error("peer verification expired")]
    VerificationExpired,
    #[error("invalid pin policy: {0}")]
    InvalidPin(String),
    #[error("tls identity error: {0}")]
    Tls(String),
    #[error("firewall operation failed: {0}")]
    Firewall(String),
    #[error("parse error: {0}")]
    Parse(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConnectionKind {
    Direct,
    Derp,
    Offline,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerSummary {
    pub peer_id: String,
    pub host_name: String,
    pub dns_name: String,
    pub tailscale_ip: String,
    pub os: String,
    pub online: bool,
    pub connection_kind: ConnectionKind,
    pub latency_ms: Option<u32>,
    pub unattended_ready: bool,
    pub screen_locked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TailnetStatus {
    pub installed: bool,
    pub running: bool,
    pub tailnet_name: Option<String>,
    pub self_ip: Option<String>,
    #[serde(default)]
    pub self_peer_id: Option<String>,
    pub self_host_name: Option<String>,
    pub peers: Vec<PeerSummary>,
    pub warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifiedPeer {
    pub peer_id: String,
    pub tailnet_name: String,
    pub tailscale_ip: std::net::Ipv4Addr,
    pub host_name: String,
    pub dns_name: String,
    pub verified_at_unix: u64,
    pub ttl_secs: u64,
}

impl VerifiedPeer {
    pub fn is_expired(&self, now_unix: u64) -> bool {
        now_unix
            .checked_sub(self.verified_at_unix)
            .is_none_or(|age| age >= self.ttl_secs)
    }
}

pub trait TailscaleClient: Send + Sync {
    fn status(&self) -> Result<TailnetStatus, TailnetError>;
    fn verify_peer(&self, peer_ip: std::net::Ipv4Addr) -> Result<VerifiedPeer, TailnetError>;
    fn ping_peer(
        &self,
        peer_ip: std::net::Ipv4Addr,
    ) -> Result<(ConnectionKind, Option<u32>), TailnetError>;
}

pub trait FirewallManager: Send + Sync {
    fn enable_tailnet_rule(
        &self,
        local_ip: std::net::Ipv4Addr,
        port: u16,
    ) -> Result<(), TailnetError>;
    fn remove_tailnet_rule(&self) -> Result<(), TailnetError>;
    fn rule_exists(&self) -> Result<bool, TailnetError>;
}

pub fn is_tailscale_ipv4(ip: Ipv4Addr) -> bool {
    matches!(ip.octets(), [100, 64..=127, _, _]) && ip != QUAD100_IP
}

pub fn validate_bind_addr(addr: SocketAddr) -> Result<SocketAddr, TailnetError> {
    match addr.ip() {
        IpAddr::V4(QUAD100_IP) => Err(TailnetError::Quad100Forbidden),
        IpAddr::V4(ip) if is_tailscale_ipv4(ip) && addr.port() != 0 => Ok(addr),
        _ => Err(TailnetError::ForbiddenBindAddress(addr)),
    }
}

pub fn validate_tailscale_ip(ip: Ipv4Addr) -> Result<Ipv4Addr, TailnetError> {
    if ip == QUAD100_IP {
        return Err(TailnetError::Quad100Forbidden);
    }
    if is_tailscale_ipv4(ip) {
        Ok(ip)
    } else {
        Err(TailnetError::ForbiddenBindAddress(SocketAddr::from((
            ip, 0,
        ))))
    }
}

use validate_tailscale_ip as validate_ip;

#[cfg(test)]
mod tests;
