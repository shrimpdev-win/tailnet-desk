use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

mod auth;
mod client;
mod firewall;
mod monitor;
mod platform;
pub mod tls;
pub use auth::*;
pub use client::{
    detect_tailscale_unattended, enable_tailscale_unattended, parse_force_daemon_json,
    parse_unattended_policy, resolve_unattended_state, CliTailscaleClient, UnattendedPolicy,
};
pub use firewall::{
    installed_service_path, ExistingFirewallRule, WindowsFirewallManager, FIREWALL_BUSY,
    FIREWALL_OWN_RULE_CHANGED,
};
pub use monitor::watch_local_status;
pub use tailnet_desk_protocol::TailscaleUnattendedState;
pub use tls::*;

pub const TAILNET_CIDR: &str = "100.64.0.0/10";
pub const QUAD100_IP: std::net::Ipv4Addr = std::net::Ipv4Addr::new(100, 100, 100, 100);
pub const FIREWALL_RULE_NAME: &str = "TailnetDesk-Remote-In";
/// How long one successful verification stays usable. While the CLI is only too
/// slow to answer, a live session may lean on its last result for this long.
pub const VERIFICATION_TTL: std::time::Duration = std::time::Duration::from_secs(300);
/// For periodic checks that nobody waits on. A PC under full load can take more
/// than the default five seconds just to start `tailscale.exe`.
pub const BACKGROUND_CLI_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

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
    /// The CLI gave no answer in time. This says nothing about the tailnet.
    #[error("tailscale cli timed out")]
    TailscaleTimeout,
    #[error("tailscale policy blocks this operation: {0}")]
    PolicyBlocked(String),
    #[error("peer not verified in current tailnet: {0}")]
    PeerNotVerified(String),
    #[error("peer is offline")]
    PeerOffline {
        peer_id: String,
        tailnet_name: String,
        ip: Ipv4Addr,
    },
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

impl TailnetError {
    /// An offline node is never usable for authentication. Only its previous
    /// owner may treat this specific failure as a reason to wait for it.
    pub fn is_offline_peer(&self, prior: &VerifiedPeer) -> bool {
        matches!(self, Self::PeerOffline { peer_id, tailnet_name, ip }
            if peer_id == &prior.peer_id && tailnet_name == &prior.tailnet_name
                && *ip == prior.tailscale_ip)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConnectionKind {
    Direct,
    Derp,
    Offline,
    Unknown,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerSummary {
    pub peer_id: String,
    /// Display only. A saved or externally supplied summary cannot attest tags.
    #[serde(skip_deserializing, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Only a live, unambiguous status can attest that a node has *no* tags.
    #[serde(skip)]
    pub tags_verified: bool,
    pub host_name: String,
    pub dns_name: String,
    pub tailscale_ip: String,
    pub os: String,
    pub online: bool,
    pub connection_kind: ConnectionKind,
    pub latency_ms: Option<u32>,
    pub unattended_ready: bool,
    pub screen_locked: bool,
    /// Unix timestamp of the node key expiry. `None` when key expiry is
    /// disabled for the node (Tailscale omits `KeyExpiry` or reports the Go
    /// zero date) or the value is not a valid post-epoch RFC 3339 instant.
    #[serde(default)]
    pub key_expiry_unix: Option<u64>,
    /// Seconds until the node key expires. Only set while the key is still
    /// valid and has a known expiry in the future.
    #[serde(default)]
    pub key_expires_in_secs: Option<u64>,
    /// The node key has expired (reported by Tailscale or already in the past).
    #[serde(default)]
    pub key_expired: bool,
}

impl std::fmt::Debug for PeerSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerSummary")
            .field("online", &self.online)
            .field("connection_kind", &self.connection_kind)
            .field("key_expired", &self.key_expired)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TailnetStatus {
    pub installed: bool,
    pub running: bool,
    pub tailnet_name: Option<String>,
    /// Canonical suffix of the verified local node, not a display-name fallback.
    #[serde(default)]
    pub tag_dns_suffix: Option<String>,
    pub self_ip: Option<String>,
    #[serde(default)]
    pub self_peer_id: Option<String>,
    pub self_host_name: Option<String>,
    pub peers: Vec<PeerSummary>,
    pub warning: Option<String>,
}

impl std::fmt::Debug for TailnetStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TailnetStatus")
            .field("installed", &self.installed)
            .field("running", &self.running)
            .field("peer_count", &self.peers.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifiedPeer {
    pub peer_id: String,
    pub tailnet_name: String,
    /// Evidence from this verification only, never a credential or wire claim.
    #[serde(skip)]
    pub tags: Vec<String>,
    #[serde(skip)]
    pub tags_verified: bool,
    pub tailscale_ip: std::net::Ipv4Addr,
    pub host_name: String,
    pub dns_name: String,
    pub verified_at_unix: u64,
    pub ttl_secs: u64,
}

impl std::fmt::Debug for VerifiedPeer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedPeer")
            .field("verified_at_unix", &self.verified_at_unix)
            .field("ttl_secs", &self.ttl_secs)
            .finish_non_exhaustive()
    }
}

impl VerifiedPeer {
    /// The socket verification matched this DNS name against the local tailnet.
    /// Keep its case here; the policy compares ASCII labels case-insensitively.
    pub fn tag_dns_suffix(&self) -> &str {
        client::domain(&self.dns_name).unwrap_or_default()
    }

    /// A missing scope cannot satisfy even a block-only policy. Keep the
    /// identity suffix above intact for comparisons across a failed lookup.
    pub fn tag_evidence_suffix(&self) -> &str {
        if self.tags_verified {
            self.tag_dns_suffix()
        } else {
            ""
        }
    }

    pub fn invalidate_tags(&mut self) {
        self.tags.clear();
        self.tags_verified = false;
    }

    pub fn is_expired(&self, now_unix: u64) -> bool {
        now_unix
            .checked_sub(self.verified_at_unix)
            .is_none_or(|age| age >= self.ttl_secs)
    }

    /// Bound a new approval at admission. The caller starts a monotonic timer
    /// once; neither a subsequent wall-clock change nor resume grace extends it.
    pub fn approval_window(&self, now_unix: u64) -> Option<std::time::Duration> {
        if self.is_expired(now_unix) {
            return None;
        }
        let remaining = self.ttl_secs - (now_unix - self.verified_at_unix);
        Some(std::time::Duration::from_secs(remaining.min(30)))
    }
}

/// Per live connection, never serialized. The identity's original TTL may
/// survive a slow lookup on an unrestricted connection; its tags cannot.
#[derive(Clone, Copy, Default)]
pub struct TagHistory {
    unavailable_through: Option<u64>,
}

impl TagHistory {
    pub fn invalidate(&mut self, peer: &mut VerifiedPeer, now: u64) {
        peer.invalidate_tags();
        self.unavailable_through = self.unavailable_through.max(Some(now));
    }

    /// Call after checking identity, before publishing a concurrent lookup.
    /// Within a single clock tick, an intersection can lose a block and a
    /// union can add an allow. Only a newer sample can resolve disagreement.
    pub fn constrain(&self, prior: &VerifiedPeer, incoming: &mut VerifiedPeer) {
        let at = incoming.verified_at_unix;
        if at == prior.verified_at_unix {
            incoming.ttl_secs = incoming.ttl_secs.min(prior.ttl_secs);
        }
        if !incoming.tags_verified
            || self.unavailable_through.is_some_and(|end| at <= end)
            || (at <= prior.verified_at_unix && !prior.tags_verified)
            || (at == prior.verified_at_unix && incoming.tags != prior.tags)
        {
            incoming.invalidate_tags();
        }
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
