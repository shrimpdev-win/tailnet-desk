use super::*;
use std::{
    collections::{BTreeMap, HashMap},
    net::Ipv6Addr,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnattendedPolicy {
    Always,
    Never,
    UserDecides,
}

pub fn parse_unattended_policy(raw: Option<&str>) -> Option<UnattendedPolicy> {
    let value = raw?.trim();
    if value.eq_ignore_ascii_case("always") {
        Some(UnattendedPolicy::Always)
    } else if value.eq_ignore_ascii_case("never") {
        Some(UnattendedPolicy::Never)
    } else if value.eq_ignore_ascii_case("user-decides") {
        Some(UnattendedPolicy::UserDecides)
    } else {
        None
    }
}

/// Parses `tailscale.exe debug prefs` JSON for `"ForceDaemon"`.
/// Go serializes `ForceDaemon` with `omitempty`, so an absent field means `false`.
/// Rejects non-object JSON payloads (arrays, primitives, null) and non-boolean values.
pub fn parse_force_daemon_json(json: &str) -> Result<bool, TailnetError> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|e| TailnetError::Parse(e.to_string()))?;
    let map = value
        .as_object()
        .ok_or_else(|| TailnetError::Parse("expected JSON object for debug prefs".into()))?;
    match map.get("ForceDaemon") {
        None => Ok(false),
        Some(serde_json::Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(TailnetError::Parse(
            "expected boolean ForceDaemon field".into(),
        )),
    }
}

/// Combines primary GPO policy (`HKLM\SOFTWARE\Policies\Tailscale\UnattendedMode`),
/// fallback Tailscale policy (`HKLM\SOFTWARE\Tailscale IPN\UnattendedMode`), and the
/// parsed `ForceDaemon` preference into a unified `TailscaleUnattendedState`.
pub fn resolve_unattended_state(
    primary_policy: Option<&str>,
    fallback_policy: Option<&str>,
    force_daemon: Option<bool>,
) -> TailscaleUnattendedState {
    let policy = parse_unattended_policy(primary_policy)
        .or_else(|| parse_unattended_policy(fallback_policy));
    match policy {
        Some(UnattendedPolicy::Always) => TailscaleUnattendedState::EnabledByPolicy,
        Some(UnattendedPolicy::Never) => TailscaleUnattendedState::BlockedByPolicy,
        Some(UnattendedPolicy::UserDecides) | None => match force_daemon {
            Some(true) => TailscaleUnattendedState::Enabled,
            Some(false) => TailscaleUnattendedState::Disabled,
            None => TailscaleUnattendedState::Unavailable,
        },
    }
}

pub fn detect_tailscale_unattended() -> TailscaleUnattendedState {
    CliTailscaleClient::new().unattended_state()
}

pub fn enable_tailscale_unattended() -> Result<TailscaleUnattendedState, TailnetError> {
    CliTailscaleClient::new().enable_unattended()
}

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
    #[serde(default, deserialize_with = "node_tags")]
    tags: NodeTags,
}

#[derive(Default)]
struct NodeTags {
    names: Vec<String>,
    malformed: bool,
}

// Go omits Tags or writes null for untagged nodes. A malformed field may
// still contain displayable names but cannot prove absence of a blocked tag.
fn node_tags<'de, D: serde::Deserializer<'de>>(d: D) -> Result<NodeTags, D::Error> {
    use serde_json::Value;
    let mut tags = NodeTags::default();
    match Value::deserialize(d)? {
        Value::Null => {}
        Value::Array(values) => {
            for value in values {
                if let Value::String(mut tag) = value {
                    tag.make_ascii_lowercase();
                    if tailnet_desk_protocol::valid_peer_tag(&tag) {
                        tags.names.push(tag);
                        continue;
                    }
                }
                tags.malformed = true;
            }
            tags.names.sort_unstable();
            tags.names.dedup();
        }
        _ => tags.malformed = true,
    }
    Ok(tags)
}

/// Display-only node key expiry for [`PeerSummary`]. Peer verification keeps
/// using the stricter [`Node::expires`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct KeyExpiry {
    unix: Option<u64>,
    expires_in_secs: Option<u64>,
    expired: bool,
}

impl Node {
    /// Seconds until the node key expires. A key without expiry gets `u64::MAX`, so
    /// only the lifetime of the verification itself limits it.
    fn expires(&self, now: u64) -> Option<u64> {
        /// `0001-01-01T00:00:00Z`, how Go writes a time that was never set.
        const GO_ZERO_TIME: i64 = -62_135_596_800;
        if self.expired
            || self.id.is_empty()
            || self.id.trim() != self.id
            || self.id.chars().any(char::is_control)
        {
            return None;
        }
        // Tailscale leaves the field out when key expiry is disabled, as it is for
        // servers and tagged devices. Everything else has to be a date in the future.
        let Some(raw) = self.key_expiry.as_deref() else {
            return Some(u64::MAX);
        };
        let expiry =
            time::OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc3339)
                .ok()?
                .unix_timestamp();
        if expiry == GO_ZERO_TIME {
            return Some(u64::MAX);
        }
        u64::try_from(expiry)
            .ok()?
            .checked_sub(now)
            .filter(|v| *v > 0)
    }

    /// `None` when key expiry is disabled: Tailscale omits `KeyExpiry` or
    /// reports the Go zero date (`0001-01-01T00:00:00Z`), which like every
    /// other pre-epoch or malformed value has no positive unix timestamp.
    fn key_expiry_unix(&self) -> Option<u64> {
        let expiry = time::OffsetDateTime::parse(
            self.key_expiry.as_deref()?,
            &time::format_description::well_known::Rfc3339,
        )
        .ok()?
        .unix_timestamp();
        u64::try_from(expiry).ok().filter(|ts| *ts > 0)
    }

    /// `now` is `None` only when the system clock predates the unix epoch; no
    /// remaining lifetime is reported then.
    fn key_expiry(&self, now: Option<u64>) -> KeyExpiry {
        let unix = self.key_expiry_unix();
        let remaining = unix
            .zip(now)
            .map(|(expiry, now)| expiry.saturating_sub(now));
        let expired = self.expired || remaining == Some(0);
        KeyExpiry {
            unix,
            expires_in_secs: remaining.filter(|_| !expired),
            expired,
        }
    }
    fn is_own_host_route(&self, cidr: &str) -> bool {
        let addr = if let Some(ip) = cidr.strip_suffix("/32") {
            ip.parse::<Ipv4Addr>().ok().map(IpAddr::V4)
        } else if let Some(ip) = cidr.strip_suffix("/128") {
            ip.parse::<Ipv6Addr>().ok().map(IpAddr::V6)
        } else {
            None
        };
        addr.is_some_and(|ip| self.ips.as_deref().is_some_and(|ips| ips.contains(&ip)))
    }

    fn routes_subnet(&self) -> bool {
        self.primary_routes.as_ref().is_some_and(|v| !v.is_empty())
            || self
                .allowed_ips
                .iter()
                .flatten()
                .any(|cidr| !self.is_own_host_route(cidr))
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

fn without_root_dot(dns: &str) -> &str {
    dns.strip_suffix('.').unwrap_or(dns)
}

pub(super) fn domain(dns: &str) -> Option<&str> {
    without_root_dot(dns)
        .split_once('.')
        .filter(|(host, domain)| !host.is_empty() && !domain.is_empty() && !domain.ends_with('.'))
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

    /// Shared by authenticated connections and the display-only tag filter.
    /// Callers also verify the local identity and a unique peer ID/address.
    fn peer_ttl(&self, peer: &Node, ip: Ipv4Addr, network: &Network, now: u64) -> Option<u64> {
        let local = self.local.as_ref()?;
        if peer.id == local.id
            || peer.sharee_node
            || peer.routes_subnet()
            // Reject every advertised local address, including secondary addresses.
            || local
                .ips
                .iter()
                .chain(&self.ips)
                .any(|ips| ips.contains(&IpAddr::V4(ip)))
            || !self.same_network(peer, network)
        {
            return None;
        }
        peer.expires(now)
    }

    fn tag_dns_suffix(&self, now: u64) -> Option<String> {
        self.verified_local(now)?;
        let suffix = domain(&self.local.as_ref()?.dns)?.to_ascii_lowercase();
        tailnet_desk_protocol::valid_tag_dns_suffix(&suffix).then_some(suffix)
    }

    /// Count all identities before filtering on OS. A collision with a hidden
    /// node invalidates the evidence just as it would during socket verification.
    fn summary_tags(
        &self,
        verified_at: Option<u64>,
    ) -> impl Fn(&Node, Ipv4Addr) -> (Vec<String>, bool) + '_ {
        // A block-only rule needs positive evidence even on an untagged tailnet.
        let scope = self.network().zip(verified_at);
        let mut ids = HashMap::<&str, usize>::new();
        let mut ips = HashMap::<Ipv4Addr, usize>::new();
        if scope.is_some() {
            for peer in self.nodes() {
                *ids.entry(&peer.id).or_default() += 1;
                for ip in peer.ips.iter().flatten() {
                    if let IpAddr::V4(ip) = ip {
                        *ips.entry(*ip).or_default() += 1;
                    }
                }
            }
        }
        move |peer: &Node, ip: Ipv4Addr| {
            if ids.get(peer.id.as_str()) == Some(&1)
                && ips.get(&ip) == Some(&1)
                && scope
                    .is_some_and(|(network, now)| self.peer_ttl(peer, ip, network, now).is_some())
            {
                (peer.tags.names.clone(), !peer.tags.malformed)
            } else {
                (Vec::new(), false)
            }
        }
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
            .unwrap_or(&network.name);
        let suffix = without_root_dot(suffix);
        let matches = |dns: &str| domain(dns).is_some_and(|d| d.eq_ignore_ascii_case(suffix));
        matches(&peer.dns)
            && (local.is_empty() || matches(local))
            && (self.suffix.is_empty()
                || suffix.eq_ignore_ascii_case(without_root_dot(&self.suffix)))
    }
}

const DEFAULT_CLI_TIMEOUT: Duration = Duration::from_secs(5);

pub struct CliTailscaleClient {
    executable: Option<PathBuf>,
    timeout: Duration,
}

fn cli_error(error: std::io::Error) -> TailnetError {
    if error.kind() == std::io::ErrorKind::TimedOut {
        TailnetError::TailscaleTimeout
    } else {
        TailnetError::TailscaleUnavailable(error.to_string())
    }
}

impl Default for CliTailscaleClient {
    fn default() -> Self {
        Self::new()
    }
}

impl CliTailscaleClient {
    pub fn new() -> Self {
        let executable = [platform::program_files(), platform::program_files_x86()]
            .into_iter()
            .flatten()
            .map(|dir| dir.join(r"Tailscale\tailscale.exe"))
            .find(|file| file.is_file());
        Self {
            executable,
            timeout: DEFAULT_CLI_TIMEOUT,
        }
    }

    /// Replaces the default five second limit for each CLI query.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Returns true when a `tailscale.exe` binary exists in a trusted Windows
    /// Program Files location (before Authenticode verification).
    pub fn has_executable(&self) -> bool {
        self.executable.is_some()
    }

    fn verified_executable(&self) -> Result<&Path, TailnetError> {
        let path = self
            .executable
            .as_deref()
            .ok_or_else(|| TailnetError::TailscaleUnavailable("tailscale.exe not found".into()))?;
        if !platform::signed_by_tailscale(path) {
            return Err(TailnetError::TailscaleUnavailable(
                "invalid Tailscale publisher".into(),
            ));
        }
        Ok(path)
    }

    fn run(&self, args: &[&str]) -> Result<String, TailnetError> {
        self.run_with_timeout(args, self.timeout)
    }

    fn run_with_timeout(&self, args: &[&str], timeout: Duration) -> Result<String, TailnetError> {
        let path = self.verified_executable()?;
        let output = platform::run_with_timeout(Command::new(path).args(args), timeout)
            .map_err(cli_error)?;
        String::from_utf8(output).map_err(|e| TailnetError::Parse(e.to_string()))
    }

    /// Detects whether Tailscale Windows Unattended Mode is active via registry policies
    /// and signed `tailscale.exe debug prefs`.
    pub fn unattended_state(&self) -> TailscaleUnattendedState {
        if self.verified_executable().is_err() {
            return TailscaleUnattendedState::Unavailable;
        }
        let (primary, fallback) = platform::read_unattended_registry_policies();
        let policy = parse_unattended_policy(primary.as_deref())
            .or_else(|| parse_unattended_policy(fallback.as_deref()));
        if matches!(
            policy,
            Some(UnattendedPolicy::Always | UnattendedPolicy::Never)
        ) {
            return resolve_unattended_state(primary.as_deref(), fallback.as_deref(), None);
        }
        let force_daemon = self
            .run(&["debug", "prefs"])
            .ok()
            .and_then(|json| parse_force_daemon_json(&json).ok());
        resolve_unattended_state(primary.as_deref(), fallback.as_deref(), force_daemon)
    }

    /// Enables Tailscale Unattended Mode using the Authenticode-verified `tailscale.exe`
    /// directly without a shell, then re-verifies `ForceDaemon == true`.
    /// Intended for elevated Administrator or LocalSystem callers.
    pub fn enable_unattended(&self) -> Result<TailscaleUnattendedState, TailnetError> {
        let _ = self.verified_executable()?;
        let (primary, fallback) = platform::read_unattended_registry_policies();
        match parse_unattended_policy(primary.as_deref())
            .or_else(|| parse_unattended_policy(fallback.as_deref()))
        {
            Some(UnattendedPolicy::Never) => {
                return Err(TailnetError::PolicyBlocked(
                    "Tailscale UnattendedMode policy is set to never".into(),
                ));
            }
            Some(UnattendedPolicy::Always) => {
                return Ok(TailscaleUnattendedState::EnabledByPolicy);
            }
            Some(UnattendedPolicy::UserDecides) | None => {}
        }
        if self
            .run(&["debug", "prefs"])
            .ok()
            .and_then(|json| parse_force_daemon_json(&json).ok())
            == Some(true)
        {
            return Ok(TailscaleUnattendedState::Enabled);
        }
        let _ = self.run_with_timeout(&["set", "--unattended"], Duration::from_secs(10))?;
        for attempt in 0..4 {
            if attempt > 0 {
                thread::sleep(Duration::from_millis(150));
            }
            let (p, f) = platform::read_unattended_registry_policies();
            match parse_unattended_policy(p.as_deref())
                .or_else(|| parse_unattended_policy(f.as_deref()))
            {
                Some(UnattendedPolicy::Never) => {
                    return Err(TailnetError::PolicyBlocked(
                        "Tailscale UnattendedMode policy is set to never".into(),
                    ));
                }
                Some(UnattendedPolicy::Always) => {
                    return Ok(TailscaleUnattendedState::EnabledByPolicy);
                }
                Some(UnattendedPolicy::UserDecides) | None => {}
            }
            if let Ok(json) = self.run(&["debug", "prefs"]) {
                if parse_force_daemon_json(&json).ok() == Some(true) {
                    return Ok(TailscaleUnattendedState::Enabled);
                }
            }
        }
        Err(TailnetError::TailscaleUnavailable(
            "Tailscale ForceDaemon did not become true after enabling unattended mode".into(),
        ))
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
        Ok(Self::summarize_at(status, Some(now)))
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
        let peer =
            Self::verify_status_peer(&status, remote, now, VERIFICATION_TTL.as_secs(), Some(own))?;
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
        let peer =
            Self::verify_status_peer(&status, peer_ip, now, VERIFICATION_TTL.as_secs(), None)?;
        let local_id = status.local.map(|node| node.id).filter(|id| !id.is_empty());
        Ok((peer, local_id))
    }

    pub fn parse_status_json(json: &str) -> Result<TailnetStatus, TailnetError> {
        Ok(Self::summarize(Status::parse(json)?))
    }

    fn summarize(status: Status) -> TailnetStatus {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|elapsed| elapsed.as_secs());
        Self::summarize_at(status, now)
    }

    fn summarize_at(status: Status, now: Option<u64>) -> TailnetStatus {
        let tag_dns_suffix = now.and_then(|now| status.tag_dns_suffix(now));
        let tags = status.summary_tags(now.filter(|_| tag_dns_suffix.is_some()));
        let peers = status
            .nodes()
            .filter(|n| n.os.eq_ignore_ascii_case("windows"))
            .filter_map(move |n| {
                let ip = ipv4(&n.ips)?;
                let key = n.key_expiry(now);
                let online = n.online && !n.expired && !key.expired;
                let connection_kind = if !online {
                    ConnectionKind::Offline
                } else if !n.cur_addr.is_empty() {
                    ConnectionKind::Direct
                } else if !n.relay.is_empty() {
                    ConnectionKind::Derp
                } else {
                    ConnectionKind::Unknown
                };
                let (tags, tags_verified) = tags(n, ip);
                Some(PeerSummary {
                    peer_id: n.id.clone(),
                    tags,
                    tags_verified,
                    host_name: n.host_name.clone(),
                    dns_name: n.dns.clone(),
                    tailscale_ip: ip.to_string(),
                    os: n.os.clone(),
                    online,
                    connection_kind,
                    latency_ms: None,
                    // Pre-auth privacy invariant: the unauthenticated tailnet
                    // listing never reveals unattended or lock state.
                    unattended_ready: false,
                    screen_locked: false,
                    key_expiry_unix: key.unix,
                    key_expires_in_secs: key.expires_in_secs,
                    key_expired: key.expired,
                })
            })
            .collect();
        TailnetStatus {
            installed: true,
            running: status.running(),
            tailnet_name: status.network().map(|n| n.name.clone()),
            tag_dns_suffix,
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
        let network = status.network().ok_or_else(denied)?;
        // Count address occurrences, not just nodes, as the tag summary does.
        let mut matching = status.nodes().flat_map(|peer| {
            peer.ips
                .iter()
                .flatten()
                .filter_map(move |ip| (*ip == IpAddr::V4(peer_ip)).then_some(peer))
        });
        let peer = matching.next().ok_or_else(denied)?;
        if matching.next().is_some() || status.nodes().filter(|n| n.id == peer.id).count() != 1 {
            return Err(denied());
        }
        let (local_ip, local_ttl) = status.verified_local(now_unix).ok_or_else(denied)?;
        if bound_ip.is_some_and(|ip| ip != local_ip) {
            return Err(denied());
        }
        let peer_ttl = status
            .peer_ttl(peer, peer_ip, network, now_unix)
            .ok_or_else(denied)?;
        let ttl_secs = ttl_secs.min(local_ttl).min(peer_ttl);
        // Keep missing, ambiguous, foreign and expired identities terminal,
        // even if Tailscale also reports them as offline.
        if !peer.online {
            return Err(TailnetError::PeerOffline {
                peer_id: peer.id.clone(),
                tailnet_name: network.name.clone(),
                ip: peer_ip,
            });
        }
        Ok(VerifiedPeer {
            peer_id: peer.id.clone(),
            tailnet_name: network.name.clone(),
            tags: peer.tags.names.clone(),
            tags_verified: !peer.tags.malformed,
            tailscale_ip: peer_ip,
            host_name: peer.host_name.clone(),
            dns_name: peer.dns.clone(),
            verified_at_unix: now_unix,
            ttl_secs,
        })
    }
    fn parse_display_status_output(success: bool, stdout: &[u8]) -> TailnetStatus {
        let offline = TailnetStatus {
            installed: true,
            running: false,
            tailnet_name: None,
            tag_dns_suffix: None,
            self_ip: None,
            self_peer_id: None,
            self_host_name: None,
            peers: Vec::new(),
            warning: None,
        };
        let Ok(json) = std::str::from_utf8(stdout) else {
            return offline;
        };
        let Ok(parsed) = Status::parse(json) else {
            return offline;
        };
        // Never trust a non-zero exit claiming BackendState == "Running".
        if !success && parsed.running() {
            return offline;
        }
        Self::summarize(parsed)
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
        let path = self.verified_executable()?;
        let (success, bytes) = platform::run_with_timeout_output(
            Command::new(path).args(["status", "--json"]),
            self.timeout,
        )
        .map_err(cli_error)?;
        if success {
            let json = String::from_utf8(bytes).map_err(|e| TailnetError::Parse(e.to_string()))?;
            Self::parse_status_json(&json)
        } else {
            Ok(Self::parse_display_status_output(false, &bytes))
        }
    }

    fn verify_peer(&self, peer_ip: Ipv4Addr) -> Result<VerifiedPeer, TailnetError> {
        self.verify_peer_with_local_id(peer_ip)
            .map(|(peer, _)| peer)
    }

    fn ping_peer(&self, peer_ip: Ipv4Addr) -> Result<(ConnectionKind, Option<u32>), TailnetError> {
        validate_ip(peer_ip)?;
        parse_ping(&self.run(&ping_args(&peer_ip.to_string()))?)
    }
}

fn ping_args(ip: &str) -> [&str; 6] {
    // By default an answer over a relay counts as a failure, because no direct path was found.
    let relay_is_fine = "--until-direct=false";
    ["ping", "-c", "1", relay_is_fine, "--timeout=3s", ip]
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
        assert!(missing_client().verified_local_status().is_err());
    }

    #[test]
    fn a_ping_over_a_relay_is_no_failure() {
        let args = ping_args("100.64.0.2");
        assert!(args.contains(&"--until-direct=false"));
        assert_eq!(args.last(), Some(&"100.64.0.2"));
        let relayed = "pong from peer (100.64.0.2) via DERP(tok) in 42ms\n";
        assert_eq!(
            parse_ping(relayed).unwrap(),
            (ConnectionKind::Derp, Some(42))
        );
    }

    fn missing_client() -> CliTailscaleClient {
        CliTailscaleClient {
            executable: None,
            timeout: DEFAULT_CLI_TIMEOUT,
        }
    }

    #[test]
    fn only_a_missed_deadline_is_reported_as_a_timeout() {
        // `ping` waits a second between echoes, well past this deadline.
        let slow = platform::run_with_timeout(
            Command::new("ping").args(["-n", "5", "127.0.0.1"]),
            Duration::from_millis(100),
        );
        assert!(matches!(
            cli_error(slow.unwrap_err()),
            TailnetError::TailscaleTimeout
        ));
        let failed = platform::run_with_timeout(
            Command::new("cmd").args(["/c", "exit 1"]),
            Duration::from_secs(30),
        );
        assert!(matches!(
            cli_error(failed.unwrap_err()),
            TailnetError::TailscaleUnavailable(_)
        ));
    }

    /// 2030-01-01T00:00:00Z.
    const EXPIRY_2030: u64 = 1_893_456_000;

    fn summarized_peers(peers: &str, now: Option<u64>) -> Vec<PeerSummary> {
        let json = format!(
            r#"{{"BackendState":"Running","CurrentTailnet":{{"Name":"example.test"}},
            "Self":{{"ID":"local","DNSName":"host.example.test.",
                    "TailscaleIPs":["100.64.0.1"],"KeyExpiry":"2030-01-01T00:00:00Z"}},
            "Peer":{{{peers}}}}}"#
        );
        CliTailscaleClient::summarize_at(Status::parse(&json).unwrap(), now).peers
    }

    fn peer_json(key: &str, last_octet: u8, extra: &str) -> String {
        format!(
            r#""{key}":{{"ID":"{key}","HostName":"{key}","DNSName":"{key}.example.test.",
            "OS":"windows","Online":true,"TailscaleIPs":["100.64.0.{last_octet}"]{extra}}}"#
        )
    }

    fn key_state(peer: &PeerSummary) -> (Option<u64>, Option<u64>, bool) {
        (
            peer.key_expiry_unix,
            peer.key_expires_in_secs,
            peer.key_expired,
        )
    }

    #[test]
    fn key_expiry_disabled_reports_no_timestamp_and_not_expired() {
        let peers = summarized_peers(
            &[
                peer_json("a-omitted", 2, ""),
                peer_json("b-zero-date", 3, r#","KeyExpiry":"0001-01-01T00:00:00Z""#),
                peer_json("c-null", 4, r#","KeyExpiry":null"#),
                peer_json("d-epoch", 5, r#","KeyExpiry":"1970-01-01T00:00:00Z""#),
                peer_json("e-malformed", 6, r#","KeyExpiry":"not-a-date""#),
            ]
            .join(","),
            Some(EXPIRY_2030 - 100),
        );
        assert_eq!(peers.len(), 5);
        for peer in &peers {
            assert_eq!(key_state(peer), (None, None, false), "{}", peer.peer_id);
            assert!(peer.online);
        }
    }

    #[test]
    fn a_peer_whose_key_has_expired_is_not_online() {
        let peer = peer_json("a", 2, r#","KeyExpiry":"2030-01-01T00:00:00Z""#);
        for (now, online) in [
            (Some(EXPIRY_2030 - 1), true),
            (Some(EXPIRY_2030 + 1), false),
            // Without a clock, only Tailscale knows.
            (None, true),
        ] {
            let peers = summarized_peers(&peer, now);
            assert_eq!(peers[0].online, online, "{now:?}");
            assert_eq!(
                peers[0].connection_kind == ConnectionKind::Offline,
                !online,
                "{now:?}"
            );
        }
    }

    #[test]
    fn key_expiry_in_the_future_reports_timestamp_and_remaining_seconds() {
        let peers = summarized_peers(
            &[
                peer_json("a-utc", 2, r#","KeyExpiry":"2030-01-01T00:00:00Z""#),
                peer_json(
                    "b-offset-fraction",
                    3,
                    r#","KeyExpiry":"2030-01-01T09:00:00.123456789+09:00""#,
                ),
                peer_json(
                    "c-explicit-flag",
                    4,
                    r#","KeyExpiry":"2030-01-01T00:00:00Z","Expired":false"#,
                ),
            ]
            .join(","),
            Some(EXPIRY_2030 - 3_600),
        );
        assert_eq!(peers.len(), 3);
        for peer in &peers {
            assert_eq!(
                key_state(peer),
                (Some(EXPIRY_2030), Some(3_600), false),
                "{}",
                peer.peer_id
            );
        }
        // One second before expiry is still "expiring soon", not expired.
        let last_second = summarized_peers(
            &peer_json("a", 2, r#","KeyExpiry":"2030-01-01T00:00:00Z""#),
            Some(EXPIRY_2030 - 1),
        );
        assert_eq!(
            key_state(&last_second[0]),
            (Some(EXPIRY_2030), Some(1), false)
        );
    }

    #[test]
    fn key_expiry_expired_reports_flag_without_remaining_seconds() {
        let expiry = r#","KeyExpiry":"2030-01-01T00:00:00Z""#;
        let peers = summarized_peers(
            &[
                // Tailscale flagged the key although the local clock lags behind.
                peer_json(
                    "a-flagged-future",
                    2,
                    &format!(r#"{expiry},"Expired":true"#),
                ),
                peer_json("b-flagged-no-expiry", 3, r#","Expired":true"#),
                peer_json(
                    "c-flagged-zero-date",
                    4,
                    r#","KeyExpiry":"0001-01-01T00:00:00Z","Expired":true"#,
                ),
            ]
            .join(","),
            Some(EXPIRY_2030 - 3_600),
        );
        assert_eq!(key_state(&peers[0]), (Some(EXPIRY_2030), None, true));
        assert_eq!(key_state(&peers[1]), (None, None, true));
        assert_eq!(key_state(&peers[2]), (None, None, true));
        assert!(peers.iter().all(|peer| !peer.online));
        assert!(peers
            .iter()
            .all(|peer| peer.connection_kind == ConnectionKind::Offline));

        // Expiry already reached or passed without Tailscale's flag.
        for now in [EXPIRY_2030, EXPIRY_2030 + 1, u64::MAX] {
            let past = summarized_peers(&peer_json("a", 2, expiry), Some(now));
            assert_eq!(
                key_state(&past[0]),
                (Some(EXPIRY_2030), None, true),
                "{now}"
            );
        }
    }

    #[test]
    fn key_expiry_without_a_usable_clock_reports_no_remaining_seconds() {
        let peers = summarized_peers(
            &[
                peer_json("a-valid", 2, r#","KeyExpiry":"2030-01-01T00:00:00Z""#),
                peer_json("b-flagged", 3, r#","Expired":true"#),
            ]
            .join(","),
            None,
        );
        assert_eq!(key_state(&peers[0]), (Some(EXPIRY_2030), None, false));
        assert_eq!(key_state(&peers[1]), (None, None, true));
    }

    #[test]
    fn key_expiry_never_weakens_the_pre_auth_privacy_invariant_and_keeps_wire_names() {
        let peers = summarized_peers(
            &[
                peer_json("a-disabled", 2, ""),
                peer_json("b-valid", 3, r#","KeyExpiry":"2030-01-01T00:00:00Z""#),
                peer_json("c-expired", 4, r#","Expired":true"#),
            ]
            .join(","),
            Some(EXPIRY_2030 - 60),
        );
        assert_eq!(peers.len(), 3);
        assert!(peers
            .iter()
            .all(|peer| !peer.unattended_ready && !peer.screen_locked));

        let wire = serde_json::to_value(&peers[1]).unwrap();
        assert_eq!(wire["keyExpiryUnix"], EXPIRY_2030);
        assert_eq!(wire["keyExpiresInSecs"], 60);
        assert_eq!(wire["keyExpired"], false);
        assert_eq!(wire["unattendedReady"], false);
        assert_eq!(wire["screenLocked"], false);
        let restored: PeerSummary = serde_json::from_value(wire.clone()).unwrap();
        assert!(peers[1].tags_verified && !restored.tags_verified);
        assert_eq!(serde_json::to_value(restored).unwrap(), wire);

        // Summaries written before these fields existed still deserialize.
        let mut legacy = wire;
        for field in ["keyExpiryUnix", "keyExpiresInSecs", "keyExpired"] {
            legacy.as_object_mut().unwrap().remove(field);
        }
        let legacy: PeerSummary = serde_json::from_value(legacy).unwrap();
        assert_eq!(key_state(&legacy), (None, None, false));

        // The public parser uses the live clock but the same classification.
        let live = CliTailscaleClient::parse_status_json(
            r#"{"Peer":{"a":{"ID":"a","OS":"windows","TailscaleIPs":["100.64.0.2"],
                "KeyExpiry":"2001-01-01T00:00:00Z"}}}"#,
        )
        .unwrap();
        assert_eq!(key_state(&live.peers[0]), (Some(978_307_200), None, true));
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

    #[test]
    fn parse_ping_covers_microseconds_relays_multiline_and_invalid_latencies() {
        use ConnectionKind::{Derp, Direct, Unknown};
        for (output, expected) in [
            (
                "pong from pc via 1.2.3.4:1234 in 499\u{00b5}s",
                (Direct, Some(0)),
            ),
            (
                "pong from pc via 1.2.3.4:1234 in 500\u{00b5}s",
                (Direct, Some(1)),
            ),
            (
                "pong from pc via 1.2.3.4:1234 in 1500\u{00b5}s",
                (Direct, Some(2)),
            ),
            ("pong from pc via 1.2.3.4:1234 in 0ms", (Direct, Some(0))),
            (
                "pong from pc via peer-relay(1.2.3.4:5678) in 8ms",
                (Unknown, Some(8)),
            ),
            ("pong from pc in 4ms", (Unknown, Some(4))),
            (
                "pong from pc via DERP(nrt) peer-relay in 9ms",
                (Derp, Some(9)),
            ),
            (
                "pong from pc via DERP(sea) in 50ms\npong from pc via 1.2.3.4:1234 in 3ms\nDone.",
                (Direct, Some(3)),
            ),
            ("pong from pc via 1.2.3.4:1234 in NaNms", (Direct, None)),
            ("pong from pc via 1.2.3.4:1234 in infms", (Direct, None)),
            ("pong from pc via 1.2.3.4:1234 in -1ms", (Direct, None)),
            (
                "pong from pc via 1.2.3.4:1234 in 5000000000ms",
                (Direct, None),
            ),
            ("pong from pc via 1.2.3.4:1234 in 10ns", (Direct, None)),
        ] {
            assert_eq!(parse_ping(output).unwrap(), expected, "{output}");
        }
        assert!(parse_ping("no pong line here\nstill nothing").is_err());
        assert!(ping_args("100.64.0.2").contains(&"--until-direct=false"));
    }

    #[test]
    fn force_daemon_json_parsing_handles_true_false_omitted_and_invalid() {
        assert!(parse_force_daemon_json(
            r#"{"ForceDaemon":true,"ControlURL":"https://controlplane.tailscale.com"}"#
        )
        .unwrap());
        assert!(!parse_force_daemon_json(r#"{"ForceDaemon":false}"#).unwrap());
        // Go omitempty omits ForceDaemon when false.
        assert!(
            !parse_force_daemon_json(r#"{"ControlURL":"https://controlplane.tailscale.com"}"#)
                .unwrap()
        );
        assert!(!parse_force_daemon_json(r#"{}"#).unwrap());
        assert!(parse_force_daemon_json("not json").is_err());
        assert!(parse_force_daemon_json(r#"{"ForceDaemon":"true"}"#).is_err());
        assert!(parse_force_daemon_json("[]").is_err());
    }

    #[test]
    fn unattended_policy_and_prefs_resolution_matrix() {
        use TailscaleUnattendedState::*;
        assert_eq!(
            parse_unattended_policy(Some(" always ")),
            Some(UnattendedPolicy::Always)
        );
        assert_eq!(
            parse_unattended_policy(Some("NEVER")),
            Some(UnattendedPolicy::Never)
        );
        assert_eq!(
            parse_unattended_policy(Some("User-Decides")),
            Some(UnattendedPolicy::UserDecides)
        );
        assert_eq!(parse_unattended_policy(Some("invalid")), None);
        assert_eq!(parse_unattended_policy(None), None);

        // Primary GPO policy takes precedence over fallback and prefs.
        assert_eq!(
            resolve_unattended_state(Some("always"), Some("never"), Some(false)),
            EnabledByPolicy
        );
        assert_eq!(
            resolve_unattended_state(Some("never"), Some("always"), Some(true)),
            BlockedByPolicy
        );
        assert_eq!(
            resolve_unattended_state(Some("user-decides"), Some("never"), Some(true)),
            Enabled
        );
        assert_eq!(
            resolve_unattended_state(Some("user-decides"), Some("always"), Some(false)),
            Disabled
        );
        assert_eq!(
            resolve_unattended_state(Some("user-decides"), Some("always"), None),
            Unavailable
        );

        // Fallback HKLM\SOFTWARE\Tailscale IPN\UnattendedMode applies when primary is absent/unknown.
        assert_eq!(
            resolve_unattended_state(None, Some("always"), Some(false)),
            EnabledByPolicy
        );
        assert_eq!(
            resolve_unattended_state(Some("unknown"), Some("never"), Some(true)),
            BlockedByPolicy
        );
        assert_eq!(
            resolve_unattended_state(None, Some("user-decides"), Some(true)),
            Enabled
        );
        assert_eq!(resolve_unattended_state(None, None, Some(false)), Disabled);
        assert_eq!(resolve_unattended_state(None, None, None), Unavailable);
    }

    #[test]
    fn missing_tailscale_executable_reports_unavailable_and_refuses_enable() {
        let client = missing_client();
        assert!(!client.has_executable());
        assert_eq!(
            client.unattended_state(),
            TailscaleUnattendedState::Unavailable
        );
        assert!(matches!(
            client.enable_unattended(),
            Err(TailnetError::TailscaleUnavailable(_))
        ));
    }

    #[test]
    fn display_status_distinguishes_stopped_from_uninstalled_and_fails_closed_on_nonzero_running() {
        let stopped = CliTailscaleClient::parse_display_status_output(
            false,
            br#"{"BackendState":"Stopped","Health":["Tailscale is stopped."]}"#,
        );
        assert!(stopped.installed);
        assert!(!stopped.running);
        assert_eq!(stopped.warning.as_deref(), Some("Tailscale is stopped."));

        // A non-zero exit claiming BackendState == "Running" must never be trusted as online.
        let forged_running = CliTailscaleClient::parse_display_status_output(
            false,
            br#"{"BackendState":"Running","CurrentTailnet":{"Name":"example.test"}}"#,
        );
        assert!(forged_running.installed);
        assert!(!forged_running.running);
        assert!(forged_running.tailnet_name.is_none());

        // Non-JSON daemon failure output still preserves installed = true, running = false.
        let daemon_down = CliTailscaleClient::parse_display_status_output(
            false,
            b"failed to connect to local tailscaled",
        );
        assert!(daemon_down.installed);
        assert!(!daemon_down.running);
    }
}
