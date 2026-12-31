//! Host-wide peer access policy: a tailnet tag gate in both directions, plus
//! an inbound default and per-peer rules (`Trusted`, `AlwaysApprove`, `Blocked`).
//! Stored under the protected host store (`%ProgramData%\TailnetDesk` in service mode,
//! or the user host directory in local mode) and encrypted with principal-scoped DPAPI.
//! Any corruption, reparse-point tampering, or unreadable file fails closed.
use super::{
    dpapi_protect, dpapi_unprotect, reject_reparse_point, verify_handle_not_reparse, HostStore,
    OpenOptions, OpenOptionsExt, ServiceError, SettingsScope, FILE_FLAG_OPEN_REPARSE_POINT,
};
use serde::{Deserialize, Serialize};
use std::{
    net::Ipv4Addr,
    os::windows::fs::MetadataExt,
    time::{SystemTime, UNIX_EPOCH},
};
use tailnet_desk_protocol::{
    effective_inbound_policy, DefaultInboundPolicy, EffectiveInboundPolicy, ErrorCode,
    HostSettingsScope, PeerInboundPolicy, PeerInboundRule, PeerTagPolicy, WireMessage,
};
use tailnet_desk_tailnet::is_tailscale_ipv4;
use zeroize::Zeroizing;

pub(super) const FILE: &str = "peer-policy.bin";
const LOCK: &str = "peer-policy.lock";
// The marker is inside DPAPI. Older hosts accept unknown JSON fields, so a
// restriction must be unparseable as their entire JSON record.
const TAGGED_V1: &[u8] = b"TailnetDesk/peer-policy/v1\0";
const MAX_PEER_RULES: usize = 256;
const MAX_CIPHER_BYTES: usize = 256 * 1024;
const MAX_FIELD_BYTES: usize = 256;
const MAX_NAME_CHARS: usize = 128;

fn policy_unavailable() -> ServiceError {
    ServiceError::AccessDenied("Peer access policy unavailable".into())
}

/// The same answer for whatever is wrong with the file. One that is only busy stays known.
fn unread(error: ServiceError) -> ServiceError {
    if error.is_not_now() {
        error
    } else {
        policy_unavailable()
    }
}

fn valid_id(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && trimmed == value
        && value.len() <= MAX_FIELD_BYTES
        && !value.chars().any(char::is_control)
}

fn sanitize_peer_name(value: &str, fallback: &str) -> String {
    let cleaned: String = value
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(MAX_NAME_CHARS)
        .collect();
    let mut bounded = String::new();
    for ch in cleaned.chars() {
        if bounded.len() + ch.len_utf8() > 192 {
            break;
        }
        bounded.push(ch);
    }
    let bounded = bounded.trim();
    if bounded.is_empty() {
        fallback.chars().take(MAX_NAME_CHARS).collect()
    } else {
        bounded.to_owned()
    }
}

fn valid_peer_ip(value: &str) -> bool {
    value
        .parse::<Ipv4Addr>()
        .ok()
        .is_some_and(is_tailscale_ipv4)
}

fn now_unix() -> Result<u64, ServiceError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| policy_unavailable())
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRule {
    network: String,
    peer_id: String,
    peer_name: String,
    peer_ip: String,
    policy: PeerInboundPolicy,
    #[serde(default)]
    view_only_only: bool,
    updated_at_unix: u64,
}

impl StoredRule {
    fn is_valid(&self) -> bool {
        valid_id(&self.network)
            && valid_id(&self.peer_id)
            && !self.peer_name.trim().is_empty()
            && self.peer_name.len() <= MAX_FIELD_BYTES
            && !self.peer_name.chars().any(char::is_control)
            && valid_peer_ip(&self.peer_ip)
            && (self.policy != PeerInboundPolicy::Default || self.view_only_only)
    }

    fn into_summary(self) -> PeerInboundRule {
        PeerInboundRule {
            network: self.network,
            peer_id: self.peer_id,
            peer_name: self.peer_name,
            peer_ip: self.peer_ip,
            policy: self.policy,
            view_only_only: self.view_only_only,
            updated_at_unix: self.updated_at_unix,
        }
    }
}

// Borrow the existing rules on write, own them on read. Only this format
// predates default_policy. It must never accept a stray tag policy or version.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyBook<Rules> {
    rules: Rules,
    #[serde(default)]
    default_policy: DefaultInboundPolicy,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PeerPolicyBook {
    rules: Vec<StoredRule>,
    default_policy: DefaultInboundPolicy,
    peer_tag_policy: PeerTagPolicy,
    // Service only. A restriction can predate hosting and its first owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    peer_tag_owner: Option<SettingsScope>,
}

pub(super) struct PeerPolicySnapshot {
    pub(super) default: DefaultInboundPolicy,
    pub(super) tags: PeerTagPolicy,
    pub(super) rules: Vec<PeerInboundRule>,
    pub(super) claim_scope: HostSettingsScope,
}

impl PeerPolicyBook {
    fn claim_scope(&self, system: bool) -> HostSettingsScope {
        if system && self.tag_owner(system) == Some(SettingsScope::Admin) {
            HostSettingsScope::Admin
        } else {
            HostSettingsScope::User
        }
    }

    fn tag_owner(&self, system: bool) -> Option<SettingsScope> {
        // A system restriction without proof of ownership must never become
        // the next console user's. Per-user stores are already user-scoped.
        self.peer_tag_owner.or_else(|| {
            (system && self.peer_tag_policy.has_entries()).then_some(SettingsScope::Admin)
        })
    }

    fn decode(data: &[u8]) -> Result<Self, ServiceError> {
        let tagged = data.strip_prefix(TAGGED_V1);
        let json = tagged.unwrap_or(data);
        // Reject unknown markers and positional arrays. Neither is a legacy object.
        if !json.trim_ascii_start().starts_with(b"{") {
            return Err(policy_unavailable());
        }
        if tagged.is_some() {
            let book: Self = serde_json::from_slice(json).map_err(|_| policy_unavailable())?;
            if !book.peer_tag_policy.has_entries()
                || !book.peer_tag_policy.is_valid()
                || matches!(
                    book.peer_tag_owner,
                    Some(SettingsScope::LocalUser | SettingsScope::Unbound)
                )
            {
                return Err(policy_unavailable());
            }
            return Ok(book);
        }
        let legacy: LegacyBook<Vec<StoredRule>> =
            serde_json::from_slice(json).map_err(|_| policy_unavailable())?;
        Ok(Self {
            rules: legacy.rules,
            default_policy: legacy.default_policy,
            peer_tag_policy: PeerTagPolicy::default(),
            peer_tag_owner: None,
        })
    }

    fn encode(&self) -> Result<Zeroizing<Vec<u8>>, ServiceError> {
        let mut data = Zeroizing::new(Vec::new());
        if self.peer_tag_policy.has_entries() {
            data.extend_from_slice(TAGGED_V1);
            serde_json::to_writer(&mut *data, self)
        } else {
            let legacy = LegacyBook {
                rules: &self.rules,
                default_policy: self.default_policy,
            };
            serde_json::to_writer(&mut *data, &legacy)
        }
        .map_err(|_| policy_unavailable())?;
        Ok(data)
    }

    fn rule_and_cap(&self, network: &str, peer_id: &str) -> (PeerInboundPolicy, bool) {
        self.rules
            .iter()
            .find(|r| r.network == network && r.peer_id == peer_id)
            .map_or((PeerInboundPolicy::Default, false), |r| {
                (r.policy, r.view_only_only)
            })
    }

    fn effective(&self, network: &str, peer_id: &str) -> EffectiveInboundPolicy {
        let (rule, _) = self.rule_and_cap(network, peer_id);
        effective_inbound_policy(self.default_policy, rule)
    }

    /// Clearing a stale rule without an exact match clears that peer's rules
    /// across tailnets. Use the same scope to judge, commit and enforce it.
    fn change_network<'a>(
        &self,
        network: &'a str,
        peer_id: &str,
        policy: PeerInboundPolicy,
    ) -> &'a str {
        if policy == PeerInboundPolicy::Default
            && !self
                .rules
                .iter()
                .any(|r| r.peer_id == peer_id && r.network == network)
        {
            ""
        } else {
            network
        }
    }

    /// For an all-tailnet clear, any prior non-normal policy wins.
    fn effective_before_change(&self, network: &str, peer_id: &str) -> EffectiveInboundPolicy {
        if !network.is_empty() {
            return self.effective(network, peer_id);
        }
        let mut before = effective_inbound_policy(self.default_policy, PeerInboundPolicy::Default);
        for rule in self.rules.iter().filter(|r| r.peer_id == peer_id) {
            before = effective_inbound_policy(self.default_policy, rule.policy);
            if before != EffectiveInboundPolicy::Normal {
                break;
            }
        }
        before
    }
}

/// What a saved rule change still has to do to sessions and grants.
#[must_use]
pub struct PeerPolicyChange {
    /// The combined policy to enforce now, never the raw rule. Clearing a
    /// `Trusted` rule can block a peer.
    pub effective: EffectiveInboundPolicy,
    /// Remembered grants of this peer still have to go, because it may not use
    /// them any more. False if that is done already, as for a peer that may use
    /// them from now on.
    pub revoke: bool,
    all_networks: bool,
}

impl PeerPolicyChange {
    /// Scope for both worker enforcement and grant revocation. An empty
    /// network covers all tailnets, including a stale-network clear.
    pub fn affected_network<'a>(&self, requested: &'a str) -> &'a str {
        if self.all_networks {
            ""
        } else {
            requested
        }
    }
}

/// The single reply for a refused peer. It never says whether a rule, the
/// allowlist, or an unreadable policy was the reason, or whether the host is busy.
pub fn inbound_declined() -> WireMessage {
    WireMessage::Error {
        code: ErrorCode::PeerRejected,
        message: "Connection declined".into(),
    }
}

struct PeerPolicyLock {
    _lock: super::FileLock,
}

impl HostStore {
    fn lock_peer_policy(&self) -> Result<PeerPolicyLock, ServiceError> {
        let _dir = self.pin_dir()?;
        let path = self.dir.join(LOCK);
        reject_reparse_point(&path)?;
        let file = OpenOptions::new()
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .map_err(|err| unread(super::io_error(err)))?;
        verify_handle_not_reparse(&file)?;
        if self.apply_system_dacl {
            super::verify_owner(&file)?;
        }
        let busy = || ServiceError::NotNow("the peer access policy is in use".into());
        let lock = super::FileLock::try_new(file).ok_or_else(busy)?;
        Ok(PeerPolicyLock { _lock: lock })
    }

    pub(super) fn peer_policy_stamp(&self) -> Result<Option<(u64, u64, u64)>, ServiceError> {
        match std::fs::symlink_metadata(self.dir.join(FILE)) {
            Ok(m)
                if m.is_file()
                    && m.file_attributes() & super::FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 =>
            {
                Ok(Some((m.creation_time(), m.last_write_time(), m.len())))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(unread(super::io_error(e))),
            Ok(_) => Err(policy_unavailable()),
        }
    }

    fn read_peer_policy_book(&self) -> Result<PeerPolicyBook, ServiceError> {
        let Some(mut cipher) = self
            .read_file_bounded(FILE, MAX_CIPHER_BYTES as u64)
            .map_err(unread)?
        else {
            return Ok(PeerPolicyBook::default());
        };
        let data = dpapi_unprotect(&mut cipher).map_err(unread)?;
        let book = PeerPolicyBook::decode(&data)?;
        if book.rules.len() > MAX_PEER_RULES {
            return Err(policy_unavailable());
        }
        for (idx, rule) in book.rules.iter().enumerate() {
            if !rule.is_valid() {
                return Err(policy_unavailable());
            }
            if book.rules[..idx]
                .iter()
                .any(|other| other.network == rule.network && other.peer_id == rule.peer_id)
            {
                return Err(policy_unavailable());
            }
        }
        Ok(book)
    }

    fn save_peer_policy_book(&self, book: &PeerPolicyBook) -> Result<(), ServiceError> {
        // A missing file means both unrestricted defaults, even without any rules.
        if book.rules.is_empty()
            && book.default_policy == DefaultInboundPolicy::AllowAll
            && !book.peer_tag_policy.has_entries()
        {
            self.remove_verified(FILE)
                .map_err(|_| policy_unavailable())?;
        } else {
            let mut data = book.encode()?;
            let protected = dpapi_protect(&mut data).map_err(|_| policy_unavailable())?;
            if protected.len() > MAX_CIPHER_BYTES {
                return Err(policy_unavailable());
            }
            self.write_atomic(FILE, &protected)
                .map_err(|_| policy_unavailable())?;
        }
        self.device_list
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        Ok(())
    }

    /// Fail-closed lookup of a peer's inbound policy for `(network, peer_id)`.
    pub fn peer_inbound_policy(
        &self,
        network: &str,
        peer_id: &str,
    ) -> Result<PeerInboundPolicy, ServiceError> {
        if !valid_id(network) || !valid_id(peer_id) {
            return Err(policy_unavailable());
        }
        let (rule, _) = self.read_peer_policy_book()?.rule_and_cap(network, peer_id);
        Ok(rule)
    }

    pub fn default_inbound_policy(&self) -> Result<DefaultInboundPolicy, ServiceError> {
        Ok(self.read_peer_policy_book()?.default_policy)
    }

    pub fn peer_tag_policy(&self) -> Result<PeerTagPolicy, ServiceError> {
        Ok(self.read_peer_policy_book()?.peer_tag_policy)
    }

    /// Recheck the restriction before accepting a confirmed option change.
    /// The cached display scope is never authority for a write.
    pub(crate) fn host_claim_scope(&self) -> Result<HostSettingsScope, ServiceError> {
        Ok(self
            .read_peer_policy_book()?
            .claim_scope(self.is_system_store()))
    }

    pub(crate) fn scoped_peer_tag_policy(
        &self,
    ) -> Result<(Option<SettingsScope>, PeerTagPolicy), ServiceError> {
        let book = self.read_peer_policy_book()?;
        Ok((book.tag_owner(self.is_system_store()), book.peer_tag_policy))
    }

    /// Grants do not establish tag membership. Leave them intact and check
    /// the current restriction at each use, including session recovery.
    pub fn change_peer_tag_policy(&self, policy: &PeerTagPolicy) -> Result<(), ServiceError> {
        self.save_peer_tag_policy(policy, None)
    }

    pub(crate) fn save_peer_tag_policy(
        &self,
        policy: &PeerTagPolicy,
        authorized: Option<(
            &crate::settings_access::SettingsGrant,
            Option<SettingsScope>,
        )>,
    ) -> Result<(), ServiceError> {
        if !policy.is_valid() {
            return Err(policy_unavailable());
        }
        let caller = self.write_scope()?;
        let _guard = self.lock_peer_policy()?;
        let mut book = self.read_peer_policy_book()?;
        // Check the actual record under the same lock that replaces it, even
        // on a no-op. An administrator editing a restriction keeps its owner.
        let system = self.is_system_store();
        let owner = book.tag_owner(system);
        // Only a gated tag edit may update a machine-wide registry. Never
        // change the request identity or transfer an existing owner's record.
        let shared = owner == Some(SettingsScope::Admin)
            && authorized.is_some()
            && matches!(caller, SettingsScope::Console(_));
        if caller != SettingsScope::Admin && !shared && owner.is_some_and(|owner| caller != owner) {
            return Err(policy_unavailable());
        }
        if book.peer_tag_policy.same_rules(policy) {
            return Ok(());
        }
        let inherited = authorized.and_then(|(_, host_owner)| host_owner);
        book.peer_tag_owner =
            (system && policy.has_entries()).then_some(owner.or(inherited).unwrap_or(caller));
        book.peer_tag_policy = policy.clone();
        self.save_peer_policy_book(&book)
    }

    /// A separate upper bound on access, even when the peer is trusted.
    /// An unreadable rule book must never grant control.
    pub fn peer_view_only(&self, network: &str, peer_id: &str) -> Result<bool, ServiceError> {
        if !valid_id(network) || !valid_id(peer_id) {
            return Err(policy_unavailable());
        }
        let (_, view_only) = self.read_peer_policy_book()?.rule_and_cap(network, peer_id);
        Ok(view_only)
    }

    /// A file attachment needs control and must satisfy both the inbound
    /// policy and the tag restriction from this same protected record.
    /// `None` denies the transfer. For `Some`, check the session's original
    /// authentication and fresh tag evidence against the returned policies.
    pub fn file_stream_policy(
        &self,
        network: &str,
        peer_id: &str,
    ) -> Option<(EffectiveInboundPolicy, PeerTagPolicy)> {
        if !valid_id(network) || !valid_id(peer_id) {
            return None;
        }
        let book = self.read_peer_policy_book().ok()?;
        let (rule, view_only) = book.rule_and_cap(network, peer_id);
        let inbound = effective_inbound_policy(book.default_policy, rule);
        (!view_only && inbound != EffectiveInboundPolicy::Blocked)
            .then_some((inbound, book.peer_tag_policy))
    }

    pub fn set_peer_view_only(
        &self,
        network: &str,
        peer_id: &str,
        peer_name: &str,
        peer_ip: &str,
        view_only_only: bool,
    ) -> Result<(), ServiceError> {
        if !valid_id(network) || !valid_id(peer_id) {
            return Err(policy_unavailable());
        }
        let _guard = self.lock_peer_policy()?;
        let mut book = self.read_peer_policy_book()?;
        let index = book
            .rules
            .iter()
            .position(|r| r.network == network && r.peer_id == peer_id);
        if let Some(i) = index {
            if !view_only_only && book.rules[i].policy == PeerInboundPolicy::Default {
                book.rules.remove(i);
            } else {
                let rule = &mut book.rules[i];
                rule.view_only_only = view_only_only;
                rule.updated_at_unix = now_unix()?;
            }
        } else if view_only_only {
            if book.rules.len() >= MAX_PEER_RULES || !valid_peer_ip(peer_ip) {
                return Err(policy_unavailable());
            }
            book.rules.push(StoredRule {
                network: network.to_owned(),
                peer_id: peer_id.to_owned(),
                peer_name: sanitize_peer_name(peer_name, peer_id),
                peer_ip: peer_ip.to_owned(),
                policy: PeerInboundPolicy::Default,
                view_only_only,
                updated_at_unix: now_unix()?,
            });
        } else {
            return Ok(());
        }
        self.save_peer_policy_book(&book)
    }

    pub fn set_default_inbound_policy(
        &self,
        policy: DefaultInboundPolicy,
    ) -> Result<(), ServiceError> {
        let _guard = self.lock_peer_policy()?;
        let mut book = self.read_peer_policy_book()?;
        book.default_policy = policy;
        self.save_peer_policy_book(&book)
    }

    /// Combine only the inbound default and the peer's own rule. This does not
    /// check membership; use [`Self::admit_inbound`] to admit a connection.
    pub fn effective_peer_inbound_policy(
        &self,
        network: &str,
        peer_id: &str,
    ) -> Result<EffectiveInboundPolicy, ServiceError> {
        if !valid_id(network) || !valid_id(peer_id) {
            return Err(policy_unavailable());
        }
        Ok(self.read_peer_policy_book()?.effective(network, peer_id))
    }

    /// Read both gates from the same protected record. Recovery distinguishes
    /// a revoked permission from a record it cannot read right now.
    pub(super) fn checked_admission(
        &self,
        network: &str,
        peer_id: &str,
        dns_suffix: &str,
        tags: &[String],
    ) -> Result<EffectiveInboundPolicy, ServiceError> {
        if !valid_id(network) || !valid_id(peer_id) {
            return Err(policy_unavailable());
        }
        let book = self.read_peer_policy_book()?;
        if !book.peer_tag_policy.permits(network, dns_suffix, tags) {
            return Ok(EffectiveInboundPolicy::Blocked);
        }
        Ok(book.effective(network, peer_id))
    }

    /// Gate for a verified peer. On `None`, send [`inbound_declined`] and
    /// stop, before any other check can reveal the state of this host.
    pub fn admit_inbound(
        &self,
        network: &str,
        peer_id: &str,
        dns_suffix: &str,
        tags: &[String],
    ) -> Option<EffectiveInboundPolicy> {
        self.checked_admission(network, peer_id, dns_suffix, tags)
            .ok()
            .filter(|policy| *policy != EffectiveInboundPolicy::Blocked)
    }

    /// Whether [`Self::change_peer_inbound_policy`] would give this peer more
    /// access under some host-wide default. Unknown counts as yes.
    pub fn loosens_peer_policy(
        &self,
        network: &str,
        peer_id: &str,
        policy: PeerInboundPolicy,
    ) -> bool {
        let Ok(book) = self.read_peer_policy_book() else {
            return true;
        };
        let network = book.change_network(network, peer_id, policy);
        book.rules
            .iter()
            .filter(|r| r.peer_id == peer_id && (network.is_empty() || r.network == network))
            .map(|r| r.policy.strictness())
            .max()
            .unwrap_or(PeerInboundPolicy::Default.strictness())
            > policy.strictness()
    }

    /// The default and rules only, for peers without live tag evidence.
    /// This does not establish admission.
    pub fn inbound_evaluator(
        &self,
    ) -> Result<impl Fn(&str, &str) -> EffectiveInboundPolicy, ServiceError> {
        let book = self.read_peer_policy_book()?;
        Ok(move |network: &str, peer_id: &str| book.effective(network, peer_id))
    }

    /// [`Self::set_peer_inbound_policy`], plus what the caller must enforce.
    pub fn change_peer_inbound_policy(
        &self,
        network: &str,
        peer_id: &str,
        peer_name: &str,
        peer_ip: &str,
        policy: PeerInboundPolicy,
    ) -> Result<PeerPolicyChange, ServiceError> {
        if !valid_id(peer_id) {
            return Err(policy_unavailable());
        }
        let clean_name = sanitize_peer_name(peer_name, peer_id);
        if policy == PeerInboundPolicy::Default {
            if !network.is_empty() && !valid_id(network) {
                return Err(policy_unavailable());
            }
        } else if !valid_id(network) || !valid_peer_ip(peer_ip) {
            return Err(policy_unavailable());
        }

        let updated_at_unix = now_unix()?;
        // One lock and one read cover `before`, the save, and `effective`, so no
        // other writer can slip in between them.
        let _guard = self.lock_peer_policy()?;
        let mut book = self.read_peer_policy_book()?;
        let network = book.change_network(network, peer_id, policy);
        let before = book.effective_before_change(network, peer_id);
        if policy == PeerInboundPolicy::Default {
            // Clearing an admission rule must not remove an independent view-only cap.
            book.rules.retain_mut(|r| {
                if r.peer_id != peer_id || (!network.is_empty() && r.network != network) {
                    return true;
                }
                r.policy = PeerInboundPolicy::Default;
                r.updated_at_unix = updated_at_unix;
                r.view_only_only
            });
        } else if let Some(existing) = book
            .rules
            .iter_mut()
            .find(|r| r.network == network && r.peer_id == peer_id)
        {
            existing.peer_name = clean_name;
            existing.peer_ip = peer_ip.to_owned();
            existing.policy = policy;
            existing.updated_at_unix = updated_at_unix;
        } else {
            if book.rules.len() >= MAX_PEER_RULES {
                return Err(policy_unavailable());
            }
            book.rules.push(StoredRule {
                network: network.to_owned(),
                peer_id: peer_id.to_owned(),
                peer_name: clean_name,
                peer_ip: peer_ip.to_owned(),
                policy,
                view_only_only: false,
                updated_at_unix,
            });
        }
        // With an empty `network` no rule matches, so the host-wide default decides.
        let effective = book.effective(network, peer_id);
        let relaxed =
            before != EffectiveInboundPolicy::Normal && effective == EffectiveInboundPolicy::Normal;
        if relaxed {
            // The strict policy still applies here. Were it relaxed first, a second
            // try would no longer know that an old grant is left. It also refuses
            // new grants until the save, so none has to be removed after that.
            self.revoke_remembered_for_peer_with_retry(network, peer_id)?;
        }
        self.save_peer_policy_book(&book)?;
        Ok(PeerPolicyChange {
            effective,
            all_networks: network.is_empty(),
            // A grant that outlived a failed revocation must not come back when
            // the peer is reset or trusted. An allowed peer keeps its grant.
            revoke: !relaxed
                && (policy == PeerInboundPolicy::Default
                    || effective != EffectiveInboundPolicy::Normal),
        })
    }

    /// Persist the host-wide default. For anything but `AllowAll`, callers must
    /// then enforce it on live sessions and, independently of the outcome,
    /// call [`Self::revoke_disallowed_remembered_with_retry`].
    pub fn change_default_inbound_policy(
        &self,
        policy: DefaultInboundPolicy,
    ) -> Result<(), ServiceError> {
        // Hold `peer-policy.lock` across the read, pre-relaxation grant revocation
        // (`peer-policy.lock` -> `remembered-host.lock`), and save, matching
        // `change_peer_inbound_policy`.
        let _guard = self.lock_peer_policy()?;
        let mut book = self.read_peer_policy_book()?;
        if policy == DefaultInboundPolicy::AllowAll
            && book.default_policy != DefaultInboundPolicy::AllowAll
        {
            // The strict policy still applies here: drop any grant that outlived
            // a failed revocation before it could become usable again.
            self.revoke_disallowed_remembered_with_retry()?;
        }
        book.default_policy = policy;
        self.save_peer_policy_book(&book)
    }

    pub fn peer_inbound_rules(&self) -> Result<Vec<PeerInboundRule>, ServiceError> {
        self.peer_policy_snapshot().map(|snapshot| snapshot.rules)
    }

    pub(super) fn peer_policy_snapshot(&self) -> Result<PeerPolicySnapshot, ServiceError> {
        let book = self.read_peer_policy_book()?;
        let claim_scope = book.claim_scope(self.is_system_store());
        let mut rules: Vec<_> = book
            .rules
            .into_iter()
            .map(StoredRule::into_summary)
            .collect();
        rules.sort_by(|a, b| {
            b.updated_at_unix
                .cmp(&a.updated_at_unix)
                .then_with(|| a.peer_id.cmp(&b.peer_id))
        });
        Ok(PeerPolicySnapshot {
            default: book.default_policy,
            tags: book.peer_tag_policy,
            rules,
            claim_scope,
        })
    }

    /// Persist a peer's host-wide inbound policy.
    /// Callers must enforce active session eviction immediately after persistence,
    /// then revoke remembered-device grants independently (so a busy or damaged
    /// grant book can never block terminating an active session).
    pub fn set_peer_inbound_policy(
        &self,
        network: &str,
        peer_id: &str,
        peer_name: &str,
        peer_ip: &str,
        policy: PeerInboundPolicy,
    ) -> Result<(), ServiceError> {
        self.change_peer_inbound_policy(network, peer_id, peer_name, peer_ip, policy)
            .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tailnet_desk_tailnet::VerifiedPeer;

    fn temp_store() -> (std::path::PathBuf, HostStore) {
        let dir = std::env::temp_dir().join(format!(
            "tailnet-desk-peer-policy-{:032x}",
            rand::random::<u128>()
        ));
        let store = HostStore::for_dir(dir.clone(), false);
        store.ensure_dir().unwrap();
        (dir, store)
    }

    #[test]
    fn the_host_state_fits_one_message_with_as_many_rules_as_can_be_stored() {
        let (dir, store) = temp_store();
        // Quotes take two bytes in JSON. Take the longest IDs that can still be saved.
        let saved = (0..=250).rev().step_by(10).find(|quotes| {
            let rules = (0..MAX_PEER_RULES).map(|i| StoredRule {
                network: "n".into(),
                peer_id: format!("{i:03}{}", "\"".repeat(*quotes)),
                peer_name: "\"".repeat(192),
                peer_ip: "100.101.102.103".into(),
                policy: PeerInboundPolicy::AlwaysApprove,
                view_only_only: true,
                updated_at_unix: now_unix().unwrap(),
            });
            let book = PeerPolicyBook {
                rules: rules.collect(),
                default_policy: DefaultInboundPolicy::AllowlistOnly,
                peer_tag_owner: None,
                peer_tag_policy: PeerTagPolicy {
                    network: "home.ts.net".into(),
                    dns_suffix: "home.ts.net".into(),
                    tags: (0..32).map(|i| format!("tag:a{i:062}")).collect(),
                    inactive_tags: (0..32).map(|i| format!("tag:a{i:062}")).collect(),
                    ..Default::default()
                },
            };
            store.save_peer_policy_book(&book).is_ok()
        });
        assert!(saved.is_some_and(|quotes| quotes > 100), "{saved:?}");
        let state = crate::host_manager::HostManager::new(store).get_host_snapshot();
        assert!(matches!(&state,
            tailnet_desk_protocol::ServiceIpcResponse::HostSnapshot { device_access: Some(a), .. }
            if a.peer_rules.len() == MAX_PEER_RULES));
        let size = tailnet_desk_protocol::encode_ipc_message(&state)
            .unwrap()
            .len();
        assert!(size > 200 * 1024, "{size}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn view_only_is_independent_of_admission_and_scoped_to_the_tailnet() {
        let (dir, store) = temp_store();
        let network = "home.ts.net";
        let peer = "peer-a";
        let ip = "100.64.1.10";
        let cap = |enabled| {
            store
                .set_peer_view_only(network, peer, "OFFICE", ip, enabled)
                .unwrap()
        };
        let policy = |value| {
            store
                .set_peer_inbound_policy(network, peer, "OFFICE", ip, value)
                .unwrap()
        };
        let check = |expected, capped: bool| {
            let reopened = HostStore::for_dir(dir.clone(), false);
            assert_eq!(
                reopened.peer_inbound_policy(network, peer).unwrap(),
                expected
            );
            assert_eq!(reopened.peer_view_only(network, peer).unwrap(), capped);
            assert!(!reopened.peer_view_only("elsewhere.ts.net", peer).unwrap());
            let rules = reopened.peer_inbound_rules().unwrap();
            if expected == PeerInboundPolicy::Default && !capped {
                assert!(rules.is_empty());
            } else {
                assert_eq!(rules.len(), 1);
                assert_eq!(rules[0].policy, expected);
                assert_eq!(rules[0].view_only_only, capped);
            }
        };
        assert!(store.set_peer_view_only("", peer, "PC", ip, true).is_err());
        assert!(store
            .set_peer_view_only(network, peer, "PC", "203.0.113.5", true)
            .is_err());
        cap(true);
        check(PeerInboundPolicy::Default, true);
        store
            .set_default_inbound_policy(DefaultInboundPolicy::AllowlistOnly)
            .unwrap();
        assert!(store.admit_inbound(network, peer, "", &[]).is_none());
        policy(PeerInboundPolicy::Trusted);
        check(PeerInboundPolicy::Trusted, true);
        assert_eq!(
            store.admit_inbound(network, peer, "", &[]),
            Some(EffectiveInboundPolicy::Normal)
        );
        cap(false);
        check(PeerInboundPolicy::Trusted, false);
        cap(true);
        policy(PeerInboundPolicy::Default);
        check(PeerInboundPolicy::Default, true);
        cap(false);
        check(PeerInboundPolicy::Default, false);
        assert!(store.admit_inbound(network, peer, "", &[]).is_none());
        store
            .set_default_inbound_policy(DefaultInboundPolicy::AllowAll)
            .unwrap();
        assert!(!dir.join(FILE).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn peer_policy_snapshot_keeps_same_id_rules_and_view_limits_on_their_own_tailnets() {
        let (dir, store) = temp_store();
        let now = 1_700_000_000;
        let home = viewer("peer-a", 10, now);
        let mut work = viewer("peer-a", 11, now);
        work.tailnet_name = "work.ts.net".into();
        let _ = rule(&store, &home, PeerInboundPolicy::Trusted);
        let _ = rule(&store, &work, PeerInboundPolicy::Blocked);
        store
            .set_peer_view_only(
                &home.tailnet_name,
                &home.peer_id,
                &home.host_name,
                &home.tailscale_ip.to_string(),
                true,
            )
            .unwrap();

        let reopened = HostStore::for_dir(dir.clone(), false);
        let rules = reopened.device_access(now).unwrap().peer_rules;
        assert_eq!(rules.len(), 2);
        let summary = |peer: &VerifiedPeer| {
            rules
                .iter()
                .find(|r| r.network == peer.tailnet_name && r.peer_id == peer.peer_id)
                .map(|r| (r.policy, r.view_only_only))
        };
        assert_eq!(summary(&home), Some((PeerInboundPolicy::Trusted, true)));
        assert_eq!(summary(&work), Some((PeerInboundPolicy::Blocked, false)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_policy_crud_validation_and_fail_closed() {
        let (dir, store) = temp_store();

        // Missing file defaults to Default and empty rules.
        assert_eq!(
            store.peer_inbound_policy("home.ts.net", "peer-a").unwrap(),
            PeerInboundPolicy::Default
        );
        assert!(store.peer_inbound_rules().unwrap().is_empty());

        // Set AlwaysApprove and Blocked across two peers.
        store
            .set_peer_inbound_policy(
                "home.ts.net",
                "peer-a",
                "OFFICE-PC",
                "100.64.1.10",
                PeerInboundPolicy::AlwaysApprove,
            )
            .unwrap();
        store
            .set_peer_inbound_policy(
                "home.ts.net",
                "peer-b",
                "GUEST-PC",
                "100.64.1.20",
                PeerInboundPolicy::Blocked,
            )
            .unwrap();

        assert_eq!(
            store.peer_inbound_policy("home.ts.net", "peer-a").unwrap(),
            PeerInboundPolicy::AlwaysApprove
        );
        assert_eq!(
            store.peer_inbound_policy("home.ts.net", "peer-b").unwrap(),
            PeerInboundPolicy::Blocked
        );
        // Network isolation: same peer_id on another tailnet stays Default.
        assert_eq!(
            store.peer_inbound_policy("other.ts.net", "peer-b").unwrap(),
            PeerInboundPolicy::Default
        );
        assert_eq!(store.peer_inbound_rules().unwrap().len(), 2);

        // Invalid IP (non-Tailscale or Quad100) rejected.
        assert!(store
            .set_peer_inbound_policy(
                "home.ts.net",
                "peer-c",
                "BAD-PC",
                "203.0.113.5",
                PeerInboundPolicy::Blocked,
            )
            .is_err());
        assert!(store
            .set_peer_inbound_policy(
                "home.ts.net",
                "peer-c",
                "QUAD100",
                "100.100.100.100",
                PeerInboundPolicy::Blocked,
            )
            .is_err());

        // Clear to Default removes rule.
        store
            .set_peer_inbound_policy("home.ts.net", "peer-a", "", "", PeerInboundPolicy::Default)
            .unwrap();
        assert_eq!(
            store.peer_inbound_policy("home.ts.net", "peer-a").unwrap(),
            PeerInboundPolicy::Default
        );
        assert_eq!(store.peer_inbound_rules().unwrap().len(), 1);

        // Corrupted file fails closed (never falls back to Default).
        std::fs::write(dir.join(FILE), b"corrupted-ciphertext").unwrap();
        assert!(store.peer_inbound_policy("home.ts.net", "peer-b").is_err());
        assert!(store.peer_inbound_policy("home.ts.net", "peer-a").is_err());
        assert!(store.peer_inbound_rules().is_err());
        assert!(store.device_access(1_700_000_000).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tightening_policy_revokes_remembered_grant_and_blocks_reenroll() {
        let (dir, store) = temp_store();
        let now = 1_700_000_000;
        let fp = "a".repeat(64);
        let peer_a = VerifiedPeer {
            peer_id: "peer-a".into(),
            tailnet_name: "home.ts.net".into(),
            tailscale_ip: "100.64.2.10".parse().unwrap(),
            host_name: "OFFICE-PC".into(),
            dns_name: "office-pc.home.ts.net".into(),
            tags: Vec::new(),
            tags_verified: true,
            verified_at_unix: now,
            ttl_secs: 300,
        };
        let peer_b = VerifiedPeer {
            peer_id: "peer-b".into(),
            tailnet_name: "home.ts.net".into(),
            tailscale_ip: "100.64.2.11".parse().unwrap(),
            host_name: "LAB-PC".into(),
            dns_name: "lab-pc.home.ts.net".into(),
            tags: Vec::new(),
            tags_verified: true,
            verified_at_unix: now,
            ttl_secs: 300,
        };

        store.set_remember_policy(true).unwrap();
        for peer in [&peer_a, &peer_b] {
            let attempt = crate::DeviceAttempt::prepare(
                store.clone(),
                peer,
                Some("host-self"),
                &fp,
                false,
                now,
            )
            .unwrap();
            let offer = attempt.offer(now).unwrap();
            let session = crate::DeviceSession::default();
            let secret = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
            assert!(offer
                .accept(&session, crate::device_digest(secret), now)
                .is_some());
        }
        assert_eq!(store.device_access(now).unwrap().devices.len(), 2);

        // Setting AlwaysApprove on peer_a + revoking grants revokes peer_a's grant,
        // keeps peer_b's grant, and blocks DeviceAttempt::prepare for peer_a.
        store
            .set_peer_inbound_policy(
                "home.ts.net",
                "peer-a",
                "OFFICE-PC",
                "100.64.2.10",
                PeerInboundPolicy::AlwaysApprove,
            )
            .unwrap();
        assert_eq!(
            store
                .revoke_remembered_for_peer_with_retry("home.ts.net", "peer-a")
                .unwrap(),
            1
        );
        let access = store.device_access(now).unwrap();
        assert_eq!(access.devices.len(), 1);
        assert_eq!(access.devices[0].peer_name, "LAB-PC");
        assert_eq!(access.peer_rules.len(), 1);
        assert_eq!(access.peer_rules[0].peer_id, "peer-a");
        assert_eq!(
            access.peer_rules[0].policy,
            PeerInboundPolicy::AlwaysApprove
        );

        assert!(crate::DeviceAttempt::prepare(
            store.clone(),
            &peer_a,
            Some("host-self"),
            &fp,
            false,
            now,
        )
        .is_none());
        assert!(crate::DeviceAttempt::prepare(
            store.clone(),
            &peer_b,
            Some("host-self"),
            &fp,
            false,
            now,
        )
        .is_some());

        // P1-2: A pending RememberOffer created when no grants existed must still be
        // invalidated by policy tightening even after toggling back to Default!
        let attempt_b = crate::DeviceAttempt::prepare(
            store.clone(),
            &peer_b,
            Some("host-self"),
            &fp,
            false,
            now,
        )
        .unwrap();
        let pending_offer = attempt_b.offer(now).unwrap();
        // Revoke peer_b's grant first so the book has 0 grants for peer_b.
        store
            .revoke_remembered_for_peer_with_retry("home.ts.net", "peer-b")
            .unwrap();
        // Re-prepare a fresh offer when 0 grants exist for peer_b.
        let attempt_b2 = crate::DeviceAttempt::prepare(
            store.clone(),
            &peer_b,
            Some("host-self"),
            &fp,
            false,
            now,
        )
        .unwrap();
        let pending_offer2 = attempt_b2.offer(now).unwrap();
        // Tighten -> revoke (0 grants removed, generation still rotates) -> revert to Default.
        store
            .set_peer_inbound_policy(
                "home.ts.net",
                "peer-b",
                "LAB-PC",
                "100.64.2.11",
                PeerInboundPolicy::AlwaysApprove,
            )
            .unwrap();
        assert_eq!(
            store
                .revoke_remembered_for_peer_with_retry("home.ts.net", "peer-b")
                .unwrap(),
            0
        );
        store
            .set_peer_inbound_policy("home.ts.net", "peer-b", "", "", PeerInboundPolicy::Default)
            .unwrap();
        let session = crate::DeviceSession::default();
        let secret = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        assert!(pending_offer
            .accept(&session, crate::device_digest(secret), now)
            .is_none());
        assert!(pending_offer2
            .accept(&session, crate::device_digest(secret), now)
            .is_none());

        // P2-2: Peer name with control chars or >256 UTF-8 bytes never blocks banning that peer.
        let weird_name = format!("\x07{}\n", "한".repeat(120));
        store
            .set_peer_inbound_policy(
                "home.ts.net",
                "peer-weird",
                &weird_name,
                "100.64.2.99",
                PeerInboundPolicy::Blocked,
            )
            .unwrap();
        let rules = store.peer_inbound_rules().unwrap();
        let weird_rule = rules.iter().find(|r| r.peer_id == "peer-weird").unwrap();
        assert!(
            weird_rule.peer_name.len() <= 192
                && !weird_rule.peer_name.chars().any(char::is_control)
        );

        // Oversized and duplicate policy files fail closed.
        let oversized = vec![0u8; MAX_CIPHER_BYTES + 1];
        std::fs::write(dir.join(FILE), &oversized).unwrap();
        assert!(store.peer_inbound_policy("home.ts.net", "peer-a").is_err());

        let dup_book = PeerPolicyBook {
            default_policy: DefaultInboundPolicy::AllowAll,
            peer_tag_policy: PeerTagPolicy::default(),
            peer_tag_owner: None,
            rules: vec![
                StoredRule {
                    network: "home.ts.net".into(),
                    peer_id: "dup".into(),
                    peer_name: "A".into(),
                    peer_ip: "100.64.1.1".into(),
                    policy: PeerInboundPolicy::Blocked,
                    view_only_only: false,
                    updated_at_unix: now,
                },
                StoredRule {
                    network: "home.ts.net".into(),
                    peer_id: "dup".into(),
                    peer_name: "A".into(),
                    peer_ip: "100.64.1.1".into(),
                    policy: PeerInboundPolicy::AlwaysApprove,
                    view_only_only: false,
                    updated_at_unix: now,
                },
            ],
        };
        let mut raw = dup_book.encode().unwrap();
        let cipher = dpapi_protect(&mut raw).unwrap();
        std::fs::write(dir.join(FILE), &cipher).unwrap();
        assert!(store.peer_inbound_policy("home.ts.net", "dup").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
    fn viewer(id: &str, octet: u8, now: u64) -> VerifiedPeer {
        VerifiedPeer {
            peer_id: id.into(),
            tailnet_name: "home.ts.net".into(),
            tailscale_ip: std::net::Ipv4Addr::new(100, 64, 2, octet),
            host_name: id.to_uppercase(),
            dns_name: format!("{id}.home.ts.net"),
            tags: Vec::new(),
            tags_verified: true,
            verified_at_unix: now,
            ttl_secs: 300,
        }
    }

    fn prepare(store: &HostStore, peer: &VerifiedPeer, now: u64) -> Option<crate::DeviceAttempt> {
        let fp = "a".repeat(64);
        crate::DeviceAttempt::prepare(store.clone(), peer, Some("host-self"), &fp, false, now)
    }

    const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn remember(store: &HostStore, peer: &VerifiedPeer, now: u64) {
        let offer = prepare(store, peer, now).unwrap().offer(now).unwrap();
        let session = crate::DeviceSession::default();
        assert!(offer
            .accept(&session, crate::device_digest(SECRET), now)
            .is_some());
    }

    fn rule(store: &HostStore, peer: &VerifiedPeer, policy: PeerInboundPolicy) -> PeerPolicyChange {
        store
            .change_peer_inbound_policy(
                &peer.tailnet_name,
                &peer.peer_id,
                &peer.host_name,
                &peer.tailscale_ip.to_string(),
                policy,
            )
            .unwrap()
    }

    #[test]
    fn strict_default_survives_without_rules_and_legacy_files_allow_all() {
        use DefaultInboundPolicy::{AllowAll, AllowlistOnly, AlwaysApprove};
        let (dir, store) = temp_store();
        assert_eq!(store.default_inbound_policy().unwrap(), AllowAll);
        for (policy, expected) in [
            (AlwaysApprove, EffectiveInboundPolicy::AlwaysApprove),
            (AllowlistOnly, EffectiveInboundPolicy::Blocked),
        ] {
            store.set_default_inbound_policy(policy).unwrap();
            assert!(dir.join(FILE).exists());
            // A new store instance, as after a restart.
            let reopened = HostStore::for_dir(dir.clone(), false);
            assert_eq!(reopened.default_inbound_policy().unwrap(), policy);
            assert_eq!(
                reopened
                    .effective_peer_inbound_policy("home.ts.net", "unknown")
                    .unwrap(),
                expected
            );
            let access = reopened.device_access(1_700_000_000).unwrap();
            assert_eq!(access.default_inbound_policy, policy);
            assert!(access.peer_rules.is_empty());
        }
        // Removing the last rule must not delete the file while the default is strict.
        let peer = viewer("peer-a", 10, 0);
        let _ = rule(&store, &peer, PeerInboundPolicy::Trusted);
        assert!(store
            .admit_inbound("home.ts.net", "peer-a", "", &[])
            .is_some());
        // Trust is bound to the tailnet it was granted on.
        assert!(store
            .admit_inbound("other.ts.net", "peer-a", "", &[])
            .is_none());
        let _ = rule(&store, &peer, PeerInboundPolicy::Default);
        assert!(store.peer_inbound_rules().unwrap().is_empty());
        assert_eq!(store.default_inbound_policy().unwrap(), AllowlistOnly);
        assert!(store
            .admit_inbound("home.ts.net", "peer-a", "", &[])
            .is_none());
        store.set_default_inbound_policy(AllowAll).unwrap();
        assert!(!dir.join(FILE).exists());

        // A file from before the default existed has rules only.
        let legacy = serde_json::json!({"rules": [{
            "network": "home.ts.net", "peer_id": "old", "peer_name": "OLD",
            "peer_ip": "100.64.1.1", "policy": "blocked", "updated_at_unix": 1
        }]});
        let mut raw = Zeroizing::new(serde_json::to_vec(&legacy).unwrap());
        std::fs::write(dir.join(FILE), dpapi_protect(&mut raw).unwrap()).unwrap();
        assert_eq!(store.default_inbound_policy().unwrap(), AllowAll);
        assert_eq!(store.peer_tag_policy().unwrap(), PeerTagPolicy::default());
        assert!(store.admit_inbound("home.ts.net", "old", "", &[]).is_none());
        assert!(!store.peer_view_only("home.ts.net", "old").unwrap());
        assert!(store.admit_inbound("home.ts.net", "new", "", &[]).is_some());

        // An unreadable file blocks everyone and cannot be relaxed.
        std::fs::write(dir.join(FILE), b"corrupted").unwrap();
        assert!(store.default_inbound_policy().is_err());
        assert!(store.admit_inbound("home.ts.net", "new", "", &[]).is_none());
        assert!(store.change_default_inbound_policy(AllowAll).is_err());
        assert!(store.admit_inbound("home.ts.net", "new", "", &[]).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn peer_tag_policy_fences_legacy_readers_while_tags_are_registered() {
        // Model the old reader: it ignored unknown fields, including any
        // restriction added as one more field to the old JSON object.
        #[derive(Deserialize)]
        struct OldBook {
            rules: Vec<StoredRule>,
            #[serde(default)]
            default_policy: DefaultInboundPolicy,
        }

        let (dir, store) = temp_store();
        let read_plain = || {
            let mut cipher = std::fs::read(dir.join(FILE)).unwrap();
            dpapi_unprotect(&mut cipher).unwrap()
        };
        let peer = viewer("peer-a", 10, 0);
        store
            .set_default_inbound_policy(DefaultInboundPolicy::AllowlistOnly)
            .unwrap();
        let _ = rule(&store, &peer, PeerInboundPolicy::Trusted);
        let original = read_plain();
        let old: OldBook = serde_json::from_slice(&original).unwrap();
        assert_eq!(old.default_policy, DefaultInboundPolicy::AllowlistOnly);
        assert_eq!(old.rules[0].policy, PeerInboundPolicy::Trusted);

        let policy = PeerTagPolicy {
            network: peer.tailnet_name.clone(),
            dns_suffix: peer.tag_dns_suffix().into(),
            tags: vec!["tag:office".into()],
            ..Default::default()
        };
        store.change_peer_tag_policy(&policy).unwrap();
        assert!(serde_json::from_slice::<OldBook>(&read_plain()).is_err());
        let reopened = HostStore::for_dir(dir.clone(), false);
        let access = reopened.device_access(1_700_000_000).unwrap();
        assert!(access.peer_tag_policy_supported);
        assert_eq!(access.peer_tag_policy, policy);
        assert_eq!(access.default_inbound_policy, old.default_policy);
        assert_eq!(access.peer_rules[0].policy, old.rules[0].policy);

        let mut dormant = policy;
        dormant.inactive_tags.clone_from(&dormant.tags);
        reopened.change_peer_tag_policy(&dormant).unwrap();
        assert!(serde_json::from_slice::<OldBook>(&read_plain()).is_err());
        assert_eq!(
            reopened
                .device_access(1_700_000_000)
                .unwrap()
                .peer_tag_policy,
            dormant
        );
        assert_eq!(store.peer_tag_policy().unwrap(), dormant);
        reopened
            .change_peer_tag_policy(&PeerTagPolicy::default())
            .unwrap();
        let restored = read_plain();
        assert!(original.as_slice() == restored.as_slice());
        let old: OldBook = serde_json::from_slice(&restored).unwrap();
        assert_eq!(old.default_policy, DefaultInboundPolicy::AllowlistOnly);
        assert_eq!(old.rules[0].policy, PeerInboundPolicy::Trusted);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_without_a_service_owner_cannot_be_claimed_by_the_console() {
        let (dir, store) = temp_store();
        let policy = PeerTagPolicy {
            network: "office".into(),
            dns_suffix: "office.ts.net".into(),
            tags: vec!["tag:staff".into()],
            ..Default::default()
        };
        let disabled = PeerTagPolicy::default();
        store.change_peer_tag_policy(&policy).unwrap();
        assert!(store.scoped_peer_tag_policy().unwrap().0.is_none());
        store.change_peer_tag_policy(&disabled).unwrap();
        store.change_peer_tag_policy(&policy).unwrap();

        // The same ownerless protected record in a service store is not
        // evidence that the currently logged-in account created it.
        let alice = SettingsScope::Console([1; 32]);
        let _service = crate::store::simulated::Service::start(Some(alice));
        let clear = || store.change_peer_tag_policy(&disabled);
        assert!(clear().is_err());
        assert!(alice.with_request(clear).is_err());
        assert!(alice
            .with_request(|| store.change_peer_tag_policy(&policy))
            .is_err());
        assert_eq!(store.peer_tag_policy().unwrap(), policy);
        SettingsScope::Admin.with_request(clear).unwrap();
        assert_eq!(store.peer_tag_policy().unwrap(), disabled);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_never_downgrades_an_unknown_or_incomplete_record() {
        let (dir, store) = temp_store();
        let unmarked = serde_json::to_vec(&PeerPolicyBook {
            peer_tag_policy: PeerTagPolicy {
                network: "home.ts.net".into(),
                dns_suffix: "home.ts.net".into(),
                tags: vec!["tag:office".into()],
                ..Default::default()
            },
            ..PeerPolicyBook::default()
        })
        .unwrap();
        let disabled = serde_json::to_vec(&PeerPolicyBook::default()).unwrap();
        let missing_suffix = serde_json::to_vec(&serde_json::json!({
            "rules": [],
            "default_policy": DefaultInboundPolicy::AllowAll,
            "peer_tag_policy": {"network": "home.ts.net", "tags": ["tag:office"]}
        }))
        .unwrap();
        let orphan = serde_json::to_vec(&serde_json::json!({
            "rules": [],
            "default_policy": DefaultInboundPolicy::AllowAll,
            "peer_tag_policy": {
                "network": "home.ts.net", "dnsSuffix": "home.ts.net", "tags": ["tag:office"],
                "inactiveTags": ["tag:unknown"], "disabled": true
            }
        }))
        .unwrap();
        for mut raw in [
            [b"TailnetDesk/peer-policy/v2\0".as_slice(), &unmarked].concat(),
            [TAGGED_V1, &orphan].concat(),
            [TAGGED_V1, &disabled].concat(),
            [TAGGED_V1, &missing_suffix].concat(),
            [TAGGED_V1, br#"{"rules":[]}"#].concat(),
            br#"{"rules":[],"version":2}"#.to_vec(),
            b"[[]]".to_vec(),
            unmarked,
        ] {
            std::fs::write(dir.join(FILE), dpapi_protect(&mut raw).unwrap()).unwrap();
            assert!(store.peer_tag_policy().is_err());
            assert!(store
                .admit_inbound(
                    "home.ts.net",
                    "peer-a",
                    "home.ts.net",
                    &["tag:office".into()]
                )
                .is_none());
            assert!(store
                .change_peer_tag_policy(&PeerTagPolicy::default())
                .is_err());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_survives_the_last_rule_and_never_grants_access() {
        use DefaultInboundPolicy::{AllowAll, AllowlistOnly, AlwaysApprove};
        use EffectiveInboundPolicy as Effective;
        let (dir, store) = temp_store();
        let now = 1_700_000_000;
        let peer = viewer("peer-a", 10, now);
        let policy = PeerTagPolicy {
            network: peer.tailnet_name.clone(),
            dns_suffix: peer.tag_dns_suffix().into(),
            tags: vec!["tag:office".into(), "tag:home".into()],
            ..Default::default()
        };
        let matches = ["tag:other".into(), "tag:home".into()];
        let admit = |tags: &[String]| {
            store.admit_inbound(
                &peer.tailnet_name,
                &peer.peer_id,
                peer.tag_dns_suffix(),
                tags,
            )
        };
        assert_eq!(admit(&[]), Some(Effective::Normal));
        assert_eq!(
            store.device_access(now).unwrap().peer_tag_policy,
            PeerTagPolicy::default()
        );
        store.change_peer_tag_policy(&policy).unwrap();
        assert_eq!(store.device_access(now).unwrap().peer_tag_policy, policy);
        assert_eq!(admit(&matches), Some(Effective::Normal));
        assert_eq!(admit(&[]), None);
        assert_eq!(admit(&["tag:home-office".into()]), None);
        assert_eq!(
            store.admit_inbound(
                "other.ts.net",
                &peer.peer_id,
                peer.tag_dns_suffix(),
                &matches
            ),
            None
        );
        for suffix in ["", "other.ts.net"] {
            assert_eq!(
                store.admit_inbound(&peer.tailnet_name, &peer.peer_id, suffix, &matches),
                None
            );
        }

        store.set_default_inbound_policy(AlwaysApprove).unwrap();
        assert_eq!(admit(&matches), Some(Effective::AlwaysApprove));
        store.set_default_inbound_policy(AllowlistOnly).unwrap();
        assert_eq!(admit(&matches), None);
        let _ = rule(&store, &peer, PeerInboundPolicy::Trusted);
        assert_eq!(admit(&matches), Some(Effective::Normal));
        assert_eq!(admit(&["tag:other".into()]), None);
        store.set_default_inbound_policy(AllowAll).unwrap();
        let _ = rule(&store, &peer, PeerInboundPolicy::Blocked);
        assert_eq!(admit(&matches), None);
        let _ = rule(&store, &peer, PeerInboundPolicy::Default);

        let reopened = HostStore::for_dir(dir.clone(), false);
        let access = reopened.device_access(now).unwrap();
        assert_eq!(access.peer_tag_policy, policy);
        assert_eq!(access.default_inbound_policy, AllowAll);
        assert!(access.peer_rules.is_empty());
        assert!(reopened
            .admit_inbound("home.ts.net", "peer-a", "home.ts.net", &[])
            .is_none());
        let protected = std::fs::read(dir.join(FILE)).unwrap();
        assert!(!String::from_utf8_lossy(&protected).contains("tag:office"));
        store
            .change_peer_tag_policy(&PeerTagPolicy::default())
            .unwrap();
        assert!(!dir.join(FILE).exists());
        assert_eq!(
            reopened.device_access(now).unwrap().peer_tag_policy,
            PeerTagPolicy::default()
        );
        assert_eq!(admit(&[]), Some(Effective::Normal));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_toggles_survive_restart_and_still_gate_trusted_peers() {
        let (dir, store) = temp_store();
        let now = 1_700_000_000;
        let peer = viewer("peer-a", 10, now);
        let mut policy = PeerTagPolicy {
            network: peer.tailnet_name.clone(),
            dns_suffix: peer.tag_dns_suffix().into(),
            tags: vec!["tag:office".into(), "tag:home".into()],
            blocked_tags: vec!["tag:guest".into()],
            inactive_tags: vec!["tag:home".into()],
            ..Default::default()
        };
        store
            .set_default_inbound_policy(DefaultInboundPolicy::AllowlistOnly)
            .unwrap();
        let _ = rule(&store, &peer, PeerInboundPolicy::Trusted);
        store.change_peer_tag_policy(&policy).unwrap();
        let reopened = HostStore::for_dir(dir.clone(), false);
        let admit = |tags: &[String]| {
            reopened.admit_inbound(
                &peer.tailnet_name,
                &peer.peer_id,
                peer.tag_evidence_suffix(),
                tags,
            )
        };
        let mixed = ["tag:guest".into(), "tag:office".into()];
        let normal = Some(EffectiveInboundPolicy::Normal);
        assert_eq!(reopened.device_access(now).unwrap().peer_tag_policy, policy);
        assert_eq!(admit(&["tag:office".into()]), normal);
        assert_eq!(admit(&["tag:home".into()]), None);
        assert_eq!(admit(&mixed), None);

        policy.inactive_tags.push("tag:office".into());
        store.change_peer_tag_policy(&policy).unwrap();
        assert_eq!(reopened.device_access(now).unwrap().peer_tag_policy, policy);
        assert_eq!(admit(&[]), normal);
        assert_eq!(admit(&mixed), None);
        policy.inactive_tags.push("tag:guest".into());
        store.change_peer_tag_policy(&policy).unwrap();
        assert_eq!(admit(&mixed), normal);
        assert!(reopened
            .admit_inbound(
                &peer.tailnet_name,
                "untrusted",
                peer.tag_evidence_suffix(),
                &mixed
            )
            .is_none());
        let _ = rule(&store, &peer, PeerInboundPolicy::Default);
        store
            .set_default_inbound_policy(DefaultInboundPolicy::AllowAll)
            .unwrap();
        let restarted = HostStore::for_dir(dir.clone(), false);
        assert_eq!(restarted.peer_tag_policy().unwrap(), policy);
        policy.inactive_tags.reverse();
        store.change_peer_tag_policy(&policy).unwrap();
        let saved = reopened.device_access(now).unwrap().peer_tag_policy;
        assert!(saved.same_rules(&policy));
        assert_ne!(saved.inactive_tags, policy.inactive_tags);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_cross_checks_trust_grants_blocks_approval_defaults_and_view_only() {
        use DefaultInboundPolicy as DefaultRule;
        use EffectiveInboundPolicy::{AlwaysApprove, Normal};
        use PeerInboundPolicy as Rule;

        let (dir, store) = temp_store();
        let now = 1_700_000_000;
        let mut trusted = viewer("trusted", 10, now);
        trusted.tags = vec!["tag:guest".into(), "tag:staff".into()];
        let mut blocked = viewer("blocked", 11, now);
        blocked.tags.push("tag:staff".into());
        let mut approval = viewer("approval", 12, now);
        approval.tags.push("tag:staff".into());
        let capped = viewer("capped", 13, now);
        let default_capped = viewer("default-capped", 14, now);
        let mut unlisted = viewer("unlisted", 15, now);
        unlisted.tags.push("tag:other".into());
        let mut unknown = trusted.clone();
        unknown.tags_verified = false;
        // A partially parsed list can still contain a matching tag.
        unknown.tags = vec!["tag:staff".into()];
        for (peer, mode) in [
            (&trusted, Rule::Trusted),
            (&blocked, Rule::Blocked),
            (&approval, Rule::AlwaysApprove),
            (&capped, Rule::Trusted),
        ] {
            let _ = rule(&store, peer, mode);
        }
        let network = &trusted.tailnet_name;
        let suffix = trusted.tag_evidence_suffix();
        for peer in [&capped, &default_capped] {
            store
                .set_peer_view_only(
                    network,
                    &peer.peer_id,
                    &peer.host_name,
                    &peer.tailscale_ip.to_string(),
                    true,
                )
                .unwrap();
        }
        store.set_remember_policy(true).unwrap();
        let sign_in = |peer| {
            remember(&store, peer, now);
            prepare(&store, peer, now)
                .unwrap()
                .verify(Some(SECRET), now)
                .unwrap()
        };
        let session = sign_in(&trusted);
        let other_session = sign_in(&unlisted);
        let mut gate = PeerTagPolicy {
            network: network.clone(),
            dns_suffix: suffix.into(),
            tags: vec!["tag:staff".into()],
            blocked_tags: vec!["tag:guest".into()],
            ..Default::default()
        };
        for (default, fallback, needs_approval) in [
            (DefaultRule::AllowAll, Some(Normal), Some(AlwaysApprove)),
            (
                DefaultRule::AlwaysApprove,
                Some(AlwaysApprove),
                Some(AlwaysApprove),
            ),
            (DefaultRule::AllowlistOnly, None, None),
        ] {
            store.change_default_inbound_policy(default).unwrap();
            // Tightening the default revokes the unlisted grant. Tag changes
            // alone must never revoke a grant or modify the device rules.
            store.revoke_disallowed_remembered_with_retry().unwrap();
            let before = store.device_access(now).unwrap();
            let can_remember = fallback == Some(Normal);
            assert_eq!(before.devices.len(), if can_remember { 2 } else { 1 });
            for (inactive, paused, mixed, unmatched, unknown_ok) in [
                (&[][..], false, false, false, false),
                (&[][..], true, true, true, true),
                (&[][..], false, false, false, false),
                (&["tag:guest"][..], false, true, false, false),
                (&["tag:staff", "tag:guest"][..], false, true, true, true),
                (&["tag:staff"][..], false, false, true, false),
                (&["tag:staff"][..], true, true, true, true),
                (&["tag:staff"][..], false, false, true, false),
                (&[][..], false, false, false, false),
            ] {
                gate.disabled = paused;
                gate.inactive_tags = inactive.iter().map(|tag| (*tag).into()).collect();
                store.change_peer_tag_policy(&gate).unwrap();
                let current = HostStore::for_dir(dir.clone(), false);
                let access = current.device_access(now).unwrap();
                assert_eq!(access.peer_tag_policy, gate);
                assert_eq!(access.default_inbound_policy, default);
                assert_eq!(access.peer_rules, before.peer_rules);
                assert!(access.devices == before.devices);
                let admit =
                    |id: &str, tags: &[String]| current.admit_inbound(network, id, suffix, tags);
                assert_eq!(admit("trusted", &[]), unmatched.then_some(Normal));
                for (peer, grant, expected) in [
                    (&trusted, &session, mixed),
                    (&unknown, &session, unknown_ok),
                    (&unlisted, &other_session, unmatched && can_remember),
                ] {
                    let evidence = peer.tag_evidence_suffix();
                    let allowed =
                        current.admit_inbound(network, &peer.peer_id, evidence, &peer.tags);
                    assert_eq!(allowed == Some(Normal), expected);
                    assert_eq!(grant.permits_resume_for(peer, now), expected);
                    let attempt = prepare(&current, peer, now);
                    assert_eq!(attempt.is_some(), expected);
                    if let Some(attempt) = attempt {
                        assert!(attempt.verify(Some(SECRET), now).is_some());
                    }
                }

                assert_eq!(admit("blocked", &blocked.tags), None);
                assert!(prepare(&current, &blocked, now).is_none());
                assert!(prepare(&current, &approval, now).is_none());
                for (id, admitted) in [
                    ("approval", needs_approval),
                    ("unlisted", fallback),
                    ("capped", Some(Normal)),
                    ("default-capped", fallback),
                ] {
                    assert_eq!(admit(id, &gate.tags), admitted);
                    // No prompt, even for AlwaysApprove, until the tag gate passes.
                    assert_eq!(admit(id, &unlisted.tags), admitted.filter(|_| unmatched));
                    assert_eq!(admit(id, &trusted.tags), admitted.filter(|_| mixed));
                }
                for id in ["capped", "default-capped"] {
                    assert!(current.peer_view_only(network, id).unwrap());
                    assert!(current.file_stream_policy(network, id).is_none());
                }
            }
            store
                .change_peer_tag_policy(&PeerTagPolicy::default())
                .unwrap();
            let cleared = HostStore::for_dir(dir.clone(), false);
            assert_eq!(cleared.device_access(now).unwrap(), before);
            assert!(session.permits_resume_for(&trusted, now));
            assert_eq!(
                other_session.permits_resume_for(&unlisted, now),
                can_remember
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peer_tag_policy_rechecks_cli_membership_after_restart_and_during_recovery() {
        use tailnet_desk_tailnet::CliTailscaleClient;
        let now = 1_700_000_000;
        let (dir, store) = temp_store();
        let verified = |tags: &[&str], at| {
            let status = serde_json::json!({
                "BackendState": "Running",
                "CurrentTailnet": {"Name":"office", "MagicDNSSuffix":"hq.ts.net"},
                "Self": {"ID":"host-self", "DNSName":"host.hq.ts.net.",
                         "TailscaleIPs":["100.64.2.1"], "Tags":["tag:ops"]},
                "Peer": {"a": {"ID":"peer-a", "HostName":"tag:ops", "DNSName":"a.hq.ts.net.",
                               "OS":"windows", "Online":true, "TailscaleIPs":["100.64.2.10"],
                               "Tags":tags, "AdvertiseTags":["tag:ops"]}}
            });
            CliTailscaleClient::verify_peer_from_status_json(
                &status.to_string(),
                "100.64.2.10".parse().unwrap(),
                at,
                60,
            )
            .unwrap()
        };
        let peer = verified(&["tag:dev", "tag:ops"], now);
        store.set_remember_policy(true).unwrap();
        store
            .set_default_inbound_policy(DefaultInboundPolicy::AllowlistOnly)
            .unwrap();
        let _ = rule(&store, &peer, PeerInboundPolicy::Trusted);
        store
            .change_peer_tag_policy(&PeerTagPolicy {
                network: "office".into(),
                dns_suffix: "hq.ts.net".into(),
                tags: vec!["tag:finance".into(), "tag:ops".into()],
                ..Default::default()
            })
            .unwrap();
        remember(&store, &peer, now);
        drop(store);

        let reopened = HostStore::for_dir(dir.clone(), false);
        let reconnect =
            |peer: &VerifiedPeer, at| prepare(&reopened, peer, at)?.verify(Some(SECRET), at);
        let session = reconnect(&verified(&["tag:finance"], now + 1), now + 1).unwrap();
        for tags in [&[][..], &["tag:ops-west"][..]] {
            let removed = verified(tags, now + 2);
            assert!(reconnect(&removed, now + 2).is_none());
            assert!(!session.permits_resume_for(&removed, now + 2));
        }
        let restored = verified(&["tag:ops"], now + 3);
        assert!(session.permits_resume_for(&restored, now + 3));
        assert!(!session.permits_resume_for(&restored, now + 63));
        let _ = rule(&reopened, &restored, PeerInboundPolicy::Blocked);
        assert!(!session.permits_resume_for(&restored, now + 4));
        assert!(reconnect(&restored, now + 4).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn peer_tag_policy_rejects_contended_writes_and_invalid_protected_settings() {
        let (dir, store) = temp_store();
        let mut policy = PeerTagPolicy {
            network: "home.ts.net".into(),
            dns_suffix: "home.ts.net".into(),
            tags: vec!["tag:private".into()],
            ..Default::default()
        };
        store.change_peer_tag_policy(&policy).unwrap();
        let other = HostStore::for_dir(dir.clone(), false);
        let locked = store.lock_peer_policy().unwrap();
        assert!(other
            .change_peer_tag_policy(&PeerTagPolicy::default())
            .is_err_and(|e| e.is_not_now()));
        drop(locked);
        assert_eq!(other.peer_tag_policy().unwrap(), policy);

        policy.network.clear();
        let error = store.change_peer_tag_policy(&policy).unwrap_err();
        assert!(!error.to_string().contains("tag:private"));
        assert!(other.peer_tag_policy().unwrap().is_restricted());
        let malformed = PeerPolicyBook {
            peer_tag_policy: policy.clone(),
            ..PeerPolicyBook::default()
        };
        let mut raw = malformed.encode().unwrap();
        std::fs::write(dir.join(FILE), dpapi_protect(&mut raw).unwrap()).unwrap();
        assert!(store.peer_tag_policy().is_err());
        assert!(store.device_access(1_700_000_000).is_err());
        assert!(store
            .admit_inbound("home.ts.net", "peer-a", "home.ts.net", &policy.tags)
            .is_none());
        assert!(store
            .change_peer_tag_policy(&PeerTagPolicy::default())
            .is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn changes_report_the_effective_policy_and_keep_grants_only_while_allowed() {
        use EffectiveInboundPolicy as Effective;
        let (dir, store) = temp_store();
        let peer = viewer("peer-a", 10, 0);
        // (default, effective policy after Trusted -> Default)
        for (default, after) in [
            (DefaultInboundPolicy::AllowAll, Effective::Normal),
            (
                DefaultInboundPolicy::AlwaysApprove,
                Effective::AlwaysApprove,
            ),
            (DefaultInboundPolicy::AllowlistOnly, Effective::Blocked),
        ] {
            store.set_default_inbound_policy(default).unwrap();
            let trusted = rule(&store, &peer, PeerInboundPolicy::Trusted);
            assert_eq!(trusted.effective, Effective::Normal);
            // Trusting an already allowed peer keeps its grant. Coming from a
            // stricter policy, an old grant is gone before the change is saved.
            assert!(!trusted.revoke);
            let cleared = rule(&store, &peer, PeerInboundPolicy::Default);
            assert_eq!(cleared.effective, after);
            assert!(cleared.revoke);
            // Clearing while the tailnet name is unknown gives the same answer.
            let _ = rule(&store, &peer, PeerInboundPolicy::Trusted);
            let offline = store
                .change_peer_inbound_policy("", "peer-a", "", "", PeerInboundPolicy::Default)
                .unwrap();
            assert_eq!(offline.effective, after);
            assert!(offline.revoke);
            assert!(store.peer_inbound_rules().unwrap().is_empty());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn relaxing_a_rule_leaves_no_grant_or_offer_to_remove_afterwards() {
        let (dir, store) = temp_store();
        let now = 1_700_000_000;
        let peer = viewer("peer-a", 10, now);
        store.set_remember_policy(true).unwrap();
        for relaxed in [PeerInboundPolicy::Trusted, PeerInboundPolicy::Default] {
            remember(&store, &peer, now);
            let prepared = prepare(&store, &peer, now).unwrap();
            let offered = prepare(&store, &peer, now).unwrap().offer(now).unwrap();
            // The caller did not get to remove the grant when it blocked the peer.
            assert!(rule(&store, &peer, PeerInboundPolicy::Blocked).revoke);
            assert!(prepare(&store, &peer, now).is_none());

            assert!(!rule(&store, &peer, relaxed).revoke);
            assert!(store.device_access(now).unwrap().devices.is_empty());
            assert!(prepared.offer(now).is_none());
            let session = crate::DeviceSession::default();
            let digest = crate::device_digest(SECRET);
            assert!(offered.accept(&session, digest, now).is_none());
            // What is remembered under the new rule may stay.
            remember(&store, &peer, now);
            assert_eq!(store.device_access(now).unwrap().devices.len(), 1);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_network_clear_retires_old_grants_before_relaxing_any_rule() {
        let (dir, store) = temp_store();
        let now = 1_700_000_000;
        let home = viewer("peer-a", 10, now);
        let mut work = viewer("peer-a", 11, now);
        work.tailnet_name = "work.ts.net".into();
        store.set_remember_policy(true).unwrap();
        for strict in [PeerInboundPolicy::Blocked, PeerInboundPolicy::AlwaysApprove] {
            remember(&store, &home, now);
            let offered = prepare(&store, &home, now).unwrap().offer(now).unwrap();
            // Simulate a saved restriction whose post-save revocation failed.
            assert!(rule(&store, &home, strict).revoke);
            let _ = rule(&store, &work, PeerInboundPolicy::Trusted);
            let exact = rule(&store, &work, PeerInboundPolicy::Default);
            assert_eq!(exact.affected_network("work.ts.net"), "work.ts.net");
            assert_eq!(
                store.peer_inbound_policy("home.ts.net", "peer-a").unwrap(),
                strict
            );
            assert_eq!(store.device_access(now).unwrap().devices.len(), 1);

            let stale = rule(&store, &work, PeerInboundPolicy::Default);
            assert_eq!(stale.affected_network("work.ts.net"), "");
            assert!(!stale.revoke);
            assert!(store.peer_inbound_rules().unwrap().is_empty());
            assert!(store.device_access(now).unwrap().devices.is_empty());
            let session = crate::DeviceSession::default();
            assert!(offered
                .accept(&session, crate::device_digest(SECRET), now)
                .is_none());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn policy_before_a_change_counts_every_rule_when_the_network_is_unknown() {
        use EffectiveInboundPolicy as Effective;
        let stored = |network: &str, policy| StoredRule {
            network: network.into(),
            peer_id: "peer-a".into(),
            peer_name: "OFFICE".into(),
            peer_ip: "100.64.1.10".into(),
            policy,
            view_only_only: false,
            updated_at_unix: 1,
        };
        let mut book = PeerPolicyBook {
            rules: vec![stored("home.ts.net", PeerInboundPolicy::Trusted)],
            default_policy: DefaultInboundPolicy::AllowlistOnly,
            peer_tag_policy: PeerTagPolicy::default(),
            peer_tag_owner: None,
        };
        assert_eq!(
            book.effective_before_change("", "peer-a"),
            Effective::Normal
        );
        assert_eq!(
            book.effective_before_change("", "peer-b"),
            Effective::Blocked
        );
        assert_eq!(
            book.effective_before_change("other.ts.net", "peer-a"),
            Effective::Blocked
        );
        book.rules
            .push(stored("other.ts.net", PeerInboundPolicy::Blocked));
        assert_eq!(
            book.effective_before_change("", "peer-a"),
            Effective::Blocked
        );
        assert_eq!(
            book.effective_before_change("home.ts.net", "peer-a"),
            Effective::Normal
        );
    }

    #[test]
    fn the_default_is_not_relaxed_while_a_refused_grant_is_left() {
        use DefaultInboundPolicy::{AllowAll, AllowlistOnly};
        let now = 1_700_000_000;
        let (dir, store) = temp_store();
        let peer = viewer("peer-a", 10, now);
        store.set_remember_policy(true).unwrap();
        remember(&store, &peer, now);
        store.change_default_inbound_policy(AllowlistOnly).unwrap();

        let held = store.invalidate_lock_for_test();
        assert!(store.change_default_inbound_policy(AllowAll).is_err());
        assert_eq!(store.default_inbound_policy().unwrap(), AllowlistOnly);
        drop(held);
        store.change_default_inbound_policy(AllowAll).unwrap();
        assert!(!prepare(&store, &peer, now).unwrap().can_reconnect());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn strict_default_revokes_only_untrusted_grants_and_never_revives_them() {
        let now = 1_700_000_000;
        for strict in [
            DefaultInboundPolicy::AlwaysApprove,
            DefaultInboundPolicy::AllowlistOnly,
        ] {
            let (dir, store) = temp_store();
            let trusted = viewer("peer-a", 10, now);
            let other = viewer("peer-b", 11, now);
            store.set_remember_policy(true).unwrap();
            remember(&store, &trusted, now);
            remember(&store, &other, now);
            let change = rule(&store, &trusted, PeerInboundPolicy::Trusted);
            assert!(!change.revoke);
            let attempt = prepare(&store, &other, now).unwrap();
            let pending = prepare(&store, &other, now).unwrap().offer(now).unwrap();

            store.change_default_inbound_policy(strict).unwrap();
            // Already unusable before the grants are revoked.
            assert!(attempt.verify(Some(SECRET), now).is_none());
            assert!(attempt.offer(now).is_none());
            assert!(prepare(&store, &other, now).is_none());
            assert!(prepare(&store, &trusted, now).unwrap().can_reconnect());

            // Revocation fails while the book is locked, and the grant survives.
            let guard = store.invalidate_lock_for_test();
            assert!(store.revoke_disallowed_remembered_with_retry().is_err());
            drop(guard);
            assert_eq!(store.device_access(now).unwrap().devices.len(), 2);

            // Relaxing again drops it before it could be used.
            store
                .change_default_inbound_policy(DefaultInboundPolicy::AllowAll)
                .unwrap();
            let access = store.device_access(now).unwrap();
            assert_eq!(access.devices.len(), 1);
            assert_eq!(access.devices[0].peer_name, "PEER-A");
            assert!(!prepare(&store, &other, now).unwrap().can_reconnect());
            let session = crate::DeviceSession::default();
            assert!(pending
                .accept(&session, crate::device_digest(SECRET), now)
                .is_none());

            // The normal path revokes the same set.
            remember(&store, &other, now);
            store.change_default_inbound_policy(strict).unwrap();
            assert_eq!(store.revoke_disallowed_remembered_with_retry().unwrap(), 1);
            assert_eq!(store.device_access(now).unwrap().devices.len(), 1);
            // Losing trust ends this grant too, even without a tailnet name.
            let cleared = store
                .change_peer_inbound_policy("", "peer-a", "", "", PeerInboundPolicy::Default)
                .unwrap();
            assert!(cleared.revoke && cleared.effective != EffectiveInboundPolicy::Normal);
            assert_eq!(
                store
                    .revoke_remembered_for_peer_with_retry("", "peer-a")
                    .unwrap(),
                1
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn change_default_inbound_policy_holds_peer_policy_lock_before_revoking_grants() {
        use DefaultInboundPolicy::{AllowAll, AllowlistOnly};
        let now = 1_700_000_000;
        let (dir, store) = temp_store();
        let peer = viewer("peer-a", 10, now);
        store.set_remember_policy(true).unwrap();
        remember(&store, &peer, now);
        store.change_default_inbound_policy(AllowlistOnly).unwrap();
        assert_eq!(store.device_access(now).unwrap().devices.len(), 1);

        // While another writer holds `peer-policy.lock`, relaxing the default must
        // fail immediately without revoking remembered grants or changing disk state.
        let other = HostStore::for_dir(dir.clone(), false);
        let locked = store.lock_peer_policy().unwrap();
        assert!(other
            .change_default_inbound_policy(AllowAll)
            .is_err_and(|e| e.is_not_now()));
        drop(locked);
        assert_eq!(store.default_inbound_policy().unwrap(), AllowlistOnly);
        assert_eq!(store.device_access(now).unwrap().devices.len(), 1);

        // Once the lock is released, relaxing atomically revokes leftover grants
        // under `peer-policy.lock` -> `remembered-host.lock` and saves `AllowAll`.
        other.change_default_inbound_policy(AllowAll).unwrap();
        assert_eq!(store.default_inbound_policy().unwrap(), AllowAll);
        assert!(store.device_access(now).unwrap().devices.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
