use super::*;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct Status {
    backend_state: String,
    current_tailnet: Option<Network>,
    #[serde(rename = "MagicDNSSuffix")]
    suffix: String,
    #[serde(rename = "Self")]
    local: Option<Node>,
    #[serde(rename = "TailscaleIPs")]
    ips: Option<Vec<IpAddr>>,
    peer: Option<BTreeMap<String, Node>>,
    health: Option<Vec<String>>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct Network {
    name: String,
    #[serde(rename = "MagicDNSSuffix")]
    suffix: String,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct Node {
    #[serde(rename = "ID")]
    id: String,
    host_name: String,
    #[serde(rename = "DNSName")]
    dns: String,
    #[serde(rename = "TailscaleIPs")]
    ips: Option<Vec<IpAddr>>,
    #[serde(rename = "OS")]
    os: String,
    online: bool,
    expired: bool,
    key_expiry: Option<String>,
    sharee_node: bool,
    primary_routes: Option<Vec<String>>,
    #[serde(rename = "AllowedIPs")]
    allowed_ips: Option<Vec<String>>,
    cur_addr: String,
    relay: String,
    tailnet_name: Option<String>,
}

impl Node {
    fn expires(&self, now: u64) -> Option<u64> {
        if self.expired || self.id.trim().is_empty() || self.id.trim() != self.id {
            return None;
        }
        let expiry = time::OffsetDateTime::parse(
            self.key_expiry.as_deref()?,
            &time::format_description::well_known::Rfc3339,
        )
        .ok()?
        .unix_timestamp();
        u64::try_from(expiry)
            .ok()?
            .checked_sub(now)
            .filter(|v| *v > 0)
    }
    fn routes_subnet(&self) -> bool {
        self.primary_routes.as_ref().is_some_and(|v| !v.is_empty())
            || self
                .allowed_ips
                .iter()
                .flatten()
                .any(|ip| !ip.ends_with("/32") && !ip.ends_with("/128"))
    }
}

fn ipv4(ips: &Option<Vec<IpAddr>>) -> Option<Ipv4Addr> {
    ips.as_ref()?.iter().find_map(|ip| match ip {
        IpAddr::V4(addr) if is_tailscale_ipv4(*addr) => Some(*addr),
        _ => None,
    })
}

fn validate_peer_ip(ip: Ipv4Addr) -> Result<(), TailnetError> {
    if ip.is_loopback() {
        return Err(TailnetError::PeerNotVerified(ip.to_string()));
    }
    validate_ip(ip).map(|_| ())
}

fn domain(dns: &str) -> Option<&str> {
    dns.trim_end_matches('.')
        .split_once('.')
        .filter(|(host, domain)| !host.is_empty() && !domain.is_empty())
        .map(|(_, domain)| domain)
}

impl Status {
    fn parse(json: &str) -> Result<Self, TailnetError> {
        serde_json::from_str(json).map_err(|e| TailnetError::Parse(e.to_string()))
    }

    fn network(&self) -> Option<&Network> {
        self.current_tailnet
            .as_ref()
            .filter(|n| !n.name.trim().is_empty())
    }

    fn running(&self) -> bool {
        self.backend_state == "Running"
    }

    fn local_ip(&self) -> Option<Ipv4Addr> {
        self.local
            .as_ref()
            .and_then(|n| ipv4(&n.ips))
            .or_else(|| ipv4(&self.ips))
    }

    fn verified_local(&self, now: u64) -> Option<(Ipv4Addr, u64)> {
        let node = self.local.as_ref()?;
        let network = self.network()?;
        let ip = ipv4(&node.ips)?;
        if !self.running()
            || !self.same_network(node, network)
            || node.ips.as_ref()?.iter().filter(|ip| ip.is_ipv4()).count() != 1
            || self
                .ips
                .as_ref()
                .is_some_and(|v| !v.contains(&IpAddr::V4(ip)))
            || self.nodes().any(|peer| {
                peer.id == node.id
                    || peer
                        .ips
                        .as_ref()
                        .is_some_and(|v| v.contains(&IpAddr::V4(ip)))
            })
        {
            return None;
        }
        Some((ip, node.expires(now)?))
    }

    fn nodes(&self) -> impl Iterator<Item = &Node> {
        self.peer.iter().flat_map(|peers| peers.values())
    }

    fn same_network(&self, peer: &Node, network: &Network) -> bool {
        if peer
            .tailnet_name
            .as_ref()
            .is_some_and(|n| n != &network.name)
        {
            return false;
        }
        let local = self
            .local
            .as_ref()
            .map(|n| n.dns.as_str())
            .unwrap_or_default();
        let suffix = [network.suffix.as_str(), self.suffix.as_str()]
            .into_iter()
            .find(|s| !s.is_empty())
            .or_else(|| domain(local))
            .unwrap_or(&network.name)
            .trim_end_matches('.');
        let matches = |dns: &str| domain(dns).is_some_and(|d| d.eq_ignore_ascii_case(suffix));
        matches(&peer.dns)
            && (local.is_empty() || matches(local))
            && (self.suffix.is_empty()
                || suffix.eq_ignore_ascii_case(self.suffix.trim_end_matches('.')))
    }
}

pub struct CliTailscaleClient {
    executable: Option<PathBuf>,
}

impl Default for CliTailscaleClient {
    fn default() -> Self {
        Self::new()
    }
}

impl CliTailscaleClient {
    pub fn new() -> Self {
        let executable = platform::program_files()
            .map(|dir| dir.join(r"Tailscale\tailscale.exe"))
            .filter(|file| file.is_file());
        Self { executable }
    }

    fn run(&self, args: &[&str]) -> Result<String, TailnetError> {
        let path = self
            .executable
            .as_ref()
            .ok_or_else(|| TailnetError::TailscaleUnavailable("tailscale.exe not found".into()))?;
        if !platform::signed_by_tailscale(path) {
            return Err(TailnetError::TailscaleUnavailable(
                "invalid Tailscale publisher".into(),
            ));
        }
        let output = platform::run(Command::new(path).args(args))
            .map_err(|e| TailnetError::TailscaleUnavailable(e.to_string()))?;
        String::from_utf8(output).map_err(|e| TailnetError::Parse(e.to_string()))
    }

    fn current_status(&self) -> Result<(Status, u64), TailnetError> {
        let json = self.run(&["status", "--json"])?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| TailnetError::VerificationExpired)?
            .as_secs();
        Ok((Status::parse(&json)?, now))
    }

    /// Verify the local identity and adapter against the same fresh snapshot.
    pub fn verified_local_status(&self) -> Result<TailnetStatus, TailnetError> {
        let (status, now) = self.current_status()?;
        Self::check_local_status(status, now, platform::adapter)
    }

    fn check_local_status(
        status: Status,
        now: u64,
        adapter: impl FnOnce(Ipv4Addr) -> Result<String, TailnetError>,
    ) -> Result<TailnetStatus, TailnetError> {
        let (ip, _) = status.verified_local(now).ok_or_else(|| {
            TailnetError::TailscaleUnavailable("Self or key expiry mismatch".into())
        })?;
        validate_tailscale_ip(ip)?;
        adapter(ip)?;
        Ok(Self::summarize(status))
    }

    pub fn validate_local_ip(&self, own: Ipv4Addr) -> Result<String, TailnetError> {
        validate_tailscale_ip(own)?;
        let (status, now) = self.current_status()?;
        if status.verified_local(now).map(|(ip, _)| ip) != Some(own) {
            return Err(TailnetError::TailscaleUnavailable(
                "Self or key expiry mismatch".into(),
            ));
        }
        platform::adapter(own)
    }
    pub(crate) fn verified_connection(
        &self,
        own: Ipv4Addr,
        remote: Ipv4Addr,
    ) -> Result<VerifiedPeer, TailnetError> {
        validate_tailscale_ip(own)?;
        validate_peer_ip(remote)?;
        if own == remote {
            return Err(TailnetError::PeerNotVerified(remote.to_string()));
        }
        let (status, now) = self.current_status()?;
        let peer = Self::verify_status_peer(&status, remote, now, 300, Some(own))?;
        platform::adapter(own)?;
        Ok(peer)
    }

    /// Both identities must come from the same verified status snapshot.
    pub fn verify_peer_with_local_id(
        &self,
        peer_ip: Ipv4Addr,
    ) -> Result<(VerifiedPeer, Option<String>), TailnetError> {
        validate_peer_ip(peer_ip)?;
        let (status, now) = self.current_status()?;
        let peer = Self::verify_status_peer(&status, peer_ip, now, 300, None)?;
        let local_id = status.local.map(|node| node.id).filter(|id| !id.is_empty());
        Ok((peer, local_id))
    }

    pub fn parse_status_json(json: &str) -> Result<TailnetStatus, TailnetError> {
        Ok(Self::summarize(Status::parse(json)?))
    }

    fn summarize(status: Status) -> TailnetStatus {
        let peers = status
            .nodes()
            .filter(|n| n.os.eq_ignore_ascii_case("windows"))
            .filter_map(|n| {
                let ip = ipv4(&n.ips)?;
                let online = n.online && !n.expired;
                let connection_kind = if !online {
                    ConnectionKind::Offline
                } else if !n.cur_addr.is_empty() {
                    ConnectionKind::Direct
                } else if !n.relay.is_empty() {
                    ConnectionKind::Derp
                } else {
                    ConnectionKind::Unknown
                };
                Some(PeerSummary {
                    peer_id: n.id.clone(),
                    host_name: n.host_name.clone(),
                    dns_name: n.dns.clone(),
                    tailscale_ip: ip.to_string(),
                    os: n.os.clone(),
                    online,
                    connection_kind,
                    latency_ms: None,
                    unattended_ready: false,
                    screen_locked: false,
                })
            })
            .collect();
        TailnetStatus {
            installed: true,
            running: status.running(),
            tailnet_name: status.network().map(|n| n.name.clone()),
            self_ip: status.local_ip().map(|ip| ip.to_string()),
            self_peer_id: status
                .local
                .as_ref()
                .map(|n| n.id.as_str())
                .filter(|id| {
                    !id.is_empty() && id.trim() == *id && !id.chars().any(char::is_control)
                })
                .map(str::to_owned),
            self_host_name: status.local.map(|n| n.host_name),
            peers,
            warning: status
                .health
                .filter(|v| !v.is_empty())
                .map(|v| v.join(", ")),
        }
    }

    pub fn verify_peer_from_status_json(
        json: &str,
        peer_ip: Ipv4Addr,
        now_unix: u64,
        ttl_secs: u64,
    ) -> Result<VerifiedPeer, TailnetError> {
        validate_peer_ip(peer_ip)?;
        if ttl_secs == 0 {
            return Err(TailnetError::VerificationExpired);
        }
        Self::verify_status_peer(&Status::parse(json)?, peer_ip, now_unix, ttl_secs, None)
    }

    fn verify_status_peer(
        status: &Status,
        peer_ip: Ipv4Addr,
        now_unix: u64,
        ttl_secs: u64,
        bound_ip: Option<Ipv4Addr>,
    ) -> Result<VerifiedPeer, TailnetError> {
        let denied = || TailnetError::PeerNotVerified(peer_ip.to_string());
        let local = status.local.as_ref().ok_or_else(denied)?;
        // Reject every advertised local address, including secondary addresses.
        if local
            .ips
            .iter()
            .chain(&status.ips)
            .any(|ips| ips.contains(&IpAddr::V4(peer_ip)))
        {
            return Err(denied());
        }
        let network = status.network().ok_or_else(denied)?;
        let mut matching = status.nodes().filter(|n| {
            n.ips
                .as_ref()
                .is_some_and(|v| v.contains(&IpAddr::V4(peer_ip)))
        });
        let peer = matching.next().ok_or_else(denied)?;
        if peer.id == local.id
            || matching.next().is_some()
            || !peer.online
            || peer.sharee_node
            || peer.routes_subnet()
            || peer.expired
            || peer.id.trim().is_empty()
            || !status.same_network(peer, network)
            || status.nodes().filter(|n| n.id == peer.id).count() != 1
        {
            return Err(denied());
        }
        let (local_ip, local_ttl) = status.verified_local(now_unix).ok_or_else(denied)?;
        if bound_ip.is_some_and(|ip| ip != local_ip) {
            return Err(denied());
        }
        let ttl_secs = ttl_secs
            .min(local_ttl)
            .min(peer.expires(now_unix).ok_or_else(denied)?);
        Ok(VerifiedPeer {
            peer_id: peer.id.clone(),
            tailnet_name: network.name.clone(),
            tailscale_ip: peer_ip,
            host_name: peer.host_name.clone(),
            dns_name: peer.dns.clone(),
            verified_at_unix: now_unix,
            ttl_secs,
        })
    }
}

fn parse_ping(output: &str) -> Result<(ConnectionKind, Option<u32>), TailnetError> {
    let line = output
        .lines()
        .rev()
        .find(|line| line.contains("pong from "))
        .ok_or_else(|| TailnetError::Parse("missing pong".into()))?;
    let kind = if line.contains("DERP(") {
        ConnectionKind::Derp
    } else if line.contains(" via ") && !line.contains("peer-relay") {
        ConnectionKind::Direct
    } else {
        ConnectionKind::Unknown
    };
    let latency = line.split_whitespace().last().and_then(|word| {
        let (number, scale) = if let Some(ms) = word.strip_suffix("ms") {
            (ms, 1.0)
        } else if let Some(us) = word.strip_suffix("µs") {
            (us, 0.001)
        } else {
            (word.strip_suffix('s')?, 1000.0)
        };
        let value = number.parse::<f64>().ok()? * scale;
        (value.is_finite() && (0.0..=u32::MAX as f64).contains(&value))
            .then(|| value.round() as u32)
    });
    Ok((kind, latency))
}

impl TailscaleClient for CliTailscaleClient {
    fn status(&self) -> Result<TailnetStatus, TailnetError> {
        Self::parse_status_json(&self.run(&["status", "--json"])?)
    }

    fn verify_peer(&self, peer_ip: Ipv4Addr) -> Result<VerifiedPeer, TailnetError> {
        self.verify_peer_with_local_id(peer_ip)
            .map(|(peer, _)| peer)
    }

    fn ping_peer(&self, peer_ip: Ipv4Addr) -> Result<(ConnectionKind, Option<u32>), TailnetError> {
        validate_ip(peer_ip)?;
        parse_ping(&self.run(&["ping", "-c", "1", "--timeout=3s", &peer_ip.to_string()])?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_scope_checks_the_same_snapshot_and_adapter() {
        let snapshot = || {
            Status::parse(
                r#"{
            "BackendState":"Running","CurrentTailnet":{"Name":"example.test"},
            "Self":{"ID":"local","DNSName":"host.example.test.",
                    "TailscaleIPs":["100.64.0.1"],"KeyExpiry":"2030-01-01T00:00:00Z"}
        }"#,
            )
            .unwrap()
        };
        let result = CliTailscaleClient::check_local_status(snapshot(), 1, |ip| {
            assert_eq!(ip, Ipv4Addr::new(100, 64, 0, 1));
            Ok("Tailscale".into())
        })
        .unwrap();
        assert_eq!(result.self_ip.as_deref(), Some("100.64.0.1"));
        assert_eq!(result.self_peer_id.as_deref(), Some("local"));
        assert_eq!(result.tailnet_name.as_deref(), Some("example.test"));
        assert!(CliTailscaleClient::check_local_status(snapshot(), 1, |_| {
            Err(TailnetError::TailscaleUnavailable("No adapter".into()))
        })
        .is_err());
        let mut conflict = snapshot();
        conflict.peer = Some(BTreeMap::from([(
            "peer".into(),
            Node {
                id: "other".into(),
                ips: conflict.local.as_ref().unwrap().ips.clone(),
                ..Node::default()
            },
        )]));
        for (status, now) in [(snapshot(), u64::MAX), (conflict, 1)] {
            assert!(
                CliTailscaleClient::check_local_status(status, now, |_| unreachable!()).is_err()
            );
        }
        assert!(CliTailscaleClient { executable: None }
            .verified_local_status()
            .is_err());
    }
    #[test]
    fn ping_formats() {
        assert_eq!(
            parse_ping("pong from laptop via DERP(sea) in 12ms").unwrap(),
            (ConnectionKind::Derp, Some(12))
        );
        assert_eq!(
            parse_ping("pong from pc via 1.2.3.4:1234 in 1.5s").unwrap(),
            (ConnectionKind::Direct, Some(1500))
        );
        assert!(parse_ping("timeout").is_err());
    }
}
