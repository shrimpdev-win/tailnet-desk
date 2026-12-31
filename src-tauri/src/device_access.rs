//! The launcher sees only policy, opaque revocation IDs, permissions and expiry.
//! The random proof never crosses IPC, enters preferences or becomes a PIN.
use crate::{
    commands::{host_changed, main_only},
    host::bridge,
    state::{now_unix, AppState, Session, ShownTailnetDto, R},
    storage,
};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fmt::Write,
    fs,
    future::Future,
    io::{ErrorKind, Read},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::Duration,
};
use tailnet_desk_protocol::{
    AuthMode, DefaultInboundPolicy, DesktopKind, DeviceAccess, EffectiveInboundPolicy,
    PeerInboundPolicy, PeerInboundRule, PeerTagPolicy, ServiceIpcRequest, ServiceIpcResponse,
    WireMessage, DEVICE_GRANT_TTL_SECS, EXT_DESKTOP_STATE, EXT_REMEMBER_DEVICE,
};
use tailnet_desk_service::{
    device_digest, DeviceSession, HostStore, PeerPolicyChange, ServiceError,
};
use tailnet_desk_tailnet::{
    CliTailscaleClient, TailnetStatus, TailscaleClient, VerifiedPeer, BACKGROUND_CLI_TIMEOUT,
};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{timeout_at, Instant},
};
use windows::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
};
use zeroize::{Zeroize, Zeroizing};

pub(crate) const REAUTHENTICATE: &str =
    "[td:auth.rememberExpired] Device access unavailable. Authenticate again.";
const UNAVAILABLE: &str = "[td:auth.rememberUnavailable] Device access unavailable";
const POLICY_UNAVAILABLE: &str = "[td:peer.policyUnavailable] Peer access policy unavailable";
pub(crate) const TAG_POLICY_UNAVAILABLE: &str = "Peer tag policy unavailable";
pub(crate) const TAG_NOT_ALLOWED: &str = "Peer tag not allowed";
pub(crate) const VIEW_ONLY_KEPT: &str =
    "[td:peer.viewOnlyKept] The restriction was made in another tailnet and still applies there";
const CLOCK_SKEW_SECS: u64 = 60;
// A queued message may go stale, but verification has its own deadline. After
// dispatch a service host may use its full background CLI budget before replying.
const CONSENT_WAIT: Duration = Duration::from_secs(4);
// The viewer can need service reads on both sides of its CLI lookup.
const CONSENT_CHECK_WAIT: Duration = BACKGROUND_CLI_TIMEOUT;
const CONSENT_REPLY_WAIT: Duration = BACKGROUND_CLI_TIMEOUT.saturating_add(CONSENT_WAIT);
const INITIAL_DESKTOP_WAIT: Duration = Duration::from_secs(1);
const WINDOWS_SIGN_IN_WAIT: Duration = Duration::from_secs(15 * 60);
const MAX_CREDENTIAL_BYTES: u64 = 8192;
// One pending grant per pin. Forgetting cancels a pending write even if the host
// accepts it later. Never hold this lock while waiting for a network response.
static VIEWER_STORE: LazyLock<Mutex<ViewerStore>> = LazyLock::new(Mutex::default);

#[derive(Default)]
struct ViewerStore {
    pending: BTreeMap<PathBuf, PathBuf>,
    displayed: BTreeMap<PathBuf, CredentialDisplay>,
}

struct CredentialDisplay {
    viewer_key: String,
    file: FileStamp,
    pin: FileStamp,
    view_only: bool,
    expires_at_unix: u64,
}

#[derive(PartialEq, Eq)]
struct FileStamp(u64, u64, u64);

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let m = fs::symlink_metadata(path).ok()?;
    (m.is_file() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0)
        .then(|| FileStamp(m.creation_time(), m.last_write_time(), m.len()))
}

#[derive(Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeviceAccessDto {
    host: Option<DeviceAccess>,
    remembered: Vec<SavedDevice>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SavedDevice {
    id: String,
    peer_id: String,
    peer_name: String,
    view_only: bool,
    expires_at_unix: u64,
}

pub(crate) fn local_store(app: &AppHandle) -> R<HostStore> {
    // Preserve the user host's display cache between launcher snapshots.
    static LOCAL: Mutex<Option<HostStore>> = Mutex::new(None);
    let dir = storage::directory(app)?;
    let mut local = LOCAL.lock().map_err(|_| UNAVAILABLE)?;
    if let Some(store) = local.as_ref().filter(|store| store.dir() == dir) {
        return Ok(store.clone());
    }
    let store = HostStore::for_dir(dir, false);
    *local = Some(store.clone());
    Ok(store)
}

fn local_tag_policy(app: &AppHandle) -> R<PeerTagPolicy> {
    local_store(app)
        .map_err(|_| TAG_POLICY_UNAVAILABLE)?
        .peer_tag_policy()
        .map_err(|_| TAG_POLICY_UNAVAILABLE.into())
}

/// Keep only the status of a fresh service reply across the bridge lock. The
/// display cache may still contain an old policy when a file could not be read.
pub(crate) enum ServiceTagCheck {
    Current,
    Legacy,
    Refused(&'static str),
}

impl ServiceTagCheck {
    fn read(access: &DeviceAccess) -> Self {
        if !access.peer_tag_policy.is_valid() {
            Self::Refused(TAG_POLICY_UNAVAILABLE)
        } else if access.peer_tag_policy_supported {
            Self::Current
        } else if access.peer_tag_policy.has_entries() {
            Self::Refused(bridge::SERVICE_OUTDATED)
        } else {
            Self::Legacy
        }
    }

    pub(crate) fn observed(response: &ServiceIpcResponse) -> Self {
        match response {
            ServiceIpcResponse::HostSnapshot {
                device_access: Some(access),
                ..
            } => Self::read(access),
            _ => Self::Refused(TAG_POLICY_UNAVAILABLE),
        }
    }

    /// A legacy service omits the policy. Its deserialized empty default must
    /// not override a restriction left by the in-app host or a newer service.
    pub(crate) fn check(self, local: impl FnOnce() -> R<PeerTagPolicy>) -> R<()> {
        match self {
            Self::Current => Ok(()),
            Self::Legacy if local()?.is_restricted() => Err(bridge::SERVICE_OUTDATED.into()),
            Self::Legacy => Ok(()),
            Self::Refused(error) => Err(error.into()),
        }
    }

    pub(crate) fn enforce(self, app: &AppHandle, changed: Option<&PeerTagPolicy>) -> R<()> {
        if self.check(|| local_tag_policy(app)).is_err() {
            enforce_peer_tag_policy(app, None)
        } else if let Some(policy) = changed {
            enforce_peer_tag_policy(app, Some(policy))
        } else {
            Ok(())
        }
    }
}

fn checked_service_access(
    access: Option<DeviceAccess>,
    local: impl FnOnce() -> R<PeerTagPolicy>,
) -> R<DeviceAccess> {
    let access = access.ok_or(TAG_POLICY_UNAVAILABLE)?;
    ServiceTagCheck::read(&access).check(local)?;
    Ok(access)
}

fn current_tag_policy(
    answer: R<Option<ServiceIpcResponse>>,
    local: impl FnOnce() -> R<PeerTagPolicy>,
) -> R<PeerTagPolicy> {
    match answer {
        Ok(None) => local(),
        Ok(Some(ServiceIpcResponse::HostSnapshot { device_access, .. })) => {
            Ok(checked_service_access(device_access.map(|access| *access), local)?.peer_tag_policy)
        }
        _ => Err(TAG_POLICY_UNAVAILABLE.into()),
    }
}

/// Blocking, outside the session lock. Never authorize from the display cache.
/// Only an absent or stopped service makes the local store authoritative.
pub(crate) fn peer_tag_policy(app: &AppHandle) -> R<PeerTagPolicy> {
    current_tag_policy(
        bridge::query(app, ServiceIpcRequest::GetHostSnapshot),
        || local_tag_policy(app),
    )
}

pub(crate) fn check_peer_tags(policy: &PeerTagPolicy, peer: &VerifiedPeer, now: u64) -> R<()> {
    if policy.is_restricted()
        && (peer.peer_id.is_empty()
            || peer.is_expired(now)
            || !policy.permits(&peer.tailnet_name, peer.tag_evidence_suffix(), &peer.tags))
    {
        return Err(TAG_NOT_ALLOWED.into());
    }
    Ok(())
}

pub(crate) fn require_peer_tags(app: &AppHandle, peer: &VerifiedPeer) -> R<()> {
    let policy = peer_tag_policy(app)?;
    check_peer_tags(
        &policy,
        peer,
        now_unix().map_err(|_| TAG_POLICY_UNAVAILABLE)?,
    )
}

pub(crate) fn snapshot(
    app: &AppHandle,
    shown: &mut ShownTailnetDto,
    service: R<Option<(bridge::Snapshot, bool)>>,
) -> DeviceAccessDto {
    let Ok(now) = now_unix() else {
        crate::commands::restrict_peer_list(shown, None);
        return DeviceAccessDto::default();
    };
    let host = match service {
        Ok(Some((snapshot, _))) => {
            checked_service_access(snapshot.device_access, || local_tag_policy(app)).ok()
        }
        Ok(None) => local_store(app)
            .ok()
            .and_then(|s| s.device_access(now).ok())
            .inspect(|access| {
                crate::host::security::settle_lost_devices(&app.state::<AppState>(), access)
            }),
        Err(_) => None,
    };
    // The remembered viewer list must not disclose a peer hidden from discovery.
    crate::commands::restrict_peer_list(shown, host.as_ref().map(|h| &h.peer_tag_policy));
    let remembered = storage::directory(app)
        .map(|dir| saved_devices(&dir, &shown.status, now))
        .unwrap_or_default();
    DeviceAccessDto { host, remembered }
}

/// Fail-closed policy lookup for a verified peer of the in-app host.
pub(crate) fn admit_inbound(
    app: &AppHandle,
    peer: &VerifiedPeer,
) -> Option<EffectiveInboundPolicy> {
    let suffix = if peer.is_expired(now_unix().ok()?) {
        ""
    } else {
        peer.tag_evidence_suffix()
    };
    local_store(app)
        .ok()?
        .admit_inbound(&peer.tailnet_name, &peer.peer_id, suffix, &peer.tags)
}

/// The owner limits this peer to viewing on the in-app host. An unreadable
/// rule book never grants control.
pub(crate) fn peer_view_only(app: &AppHandle, peer: &VerifiedPeer) -> bool {
    local_store(app).ok().is_none_or(|store| {
        store
            .peer_view_only(&peer.tailnet_name, &peer.peer_id)
            .unwrap_or(true)
    })
}

/// Strictness of the in-app host's rule for this peer. An empty `network` means
/// the tailnet is unknown, so the strictest rule of the peer counts.
fn local_strictness(local: &HostStore, network: &str, peer_id: &str) -> Option<u8> {
    if !network.is_empty() {
        let policy = local.peer_inbound_policy(network, peer_id).ok()?;
        return Some(policy.strictness());
    }
    let rules = local.peer_inbound_rules().ok()?;
    let strictest = rules
        .iter()
        .filter(|r| r.peer_id == peer_id)
        .map(|r| r.policy.strictness())
        .max();
    Some(strictest.unwrap_or(PeerInboundPolicy::Default.strictness()))
}

/// Whether `policy` would loosen the rule a connected peer has now. A rule that
/// cannot be read counts as blocked, so it is never loosened.
fn loosens_own_policy(
    local: Option<&HostStore>,
    active_network: Option<&str>,
    network: &str,
    peer_id: &str,
    policy: PeerInboundPolicy,
) -> bool {
    // Never let a viewer choose the scope in which its own rule is compared.
    // Without an exact rule, resetting to Default can affect other tailnets.
    policy != PeerInboundPolicy::Blocked
        && (network.is_empty()
            || active_network != Some(network)
            || local.is_none_or(|store| store.loosens_peer_policy(network, peer_id, policy)))
}

/// Only explicit trust on the connected tailnet exempts a viewer from this
/// ceiling. A view-only cap never grants permission to weaken the default.
fn loosens_default_policy(
    local: Option<&HostStore>,
    network: Option<&str>,
    peer_id: &str,
    policy: DefaultInboundPolicy,
) -> bool {
    let current = local
        .and_then(|store| store.default_inbound_policy().ok())
        .unwrap_or(DefaultInboundPolicy::AllowlistOnly);
    policy.strictness() < current.strictness()
        && !local.zip(network).is_some_and(|(store, network)| {
            store
                .peer_inbound_policy(network, peer_id)
                .is_ok_and(|rule| rule == PeerInboundPolicy::Trusted)
        })
}

/// Forget the devices that a saved rule no longer lets sign in by themselves. A grant
/// that stays behind would still open a session, so this never fails quietly.
fn revoke_for_change(
    store: &HostStore,
    change: &PeerPolicyChange,
    network: &str,
    peer_id: &str,
) -> R<()> {
    if change.revoke {
        store
            .revoke_remembered_for_peer_with_retry(change.affected_network(network), peer_id)
            .map_err(|_| POLICY_UNAVAILABLE)?;
    }
    Ok(())
}

/// Keep the in-app host, which takes over when the service stops, as strict as
/// the service. P1-4: the service may have saved a policy and then failed (worker
/// timeout, grant revocation), so a stricter policy is mirrored even when `ok` is
/// false. A relaxed one never is.
fn mirror_service_peer_policy(
    local: &HostStore,
    ok: bool,
    network: &str,
    peer_id: &str,
    peer_name: &str,
    peer_ip: &str,
    policy: PeerInboundPolicy,
) -> R<()> {
    // An unreadable store already blocks everyone.
    let tightens = local_strictness(local, network, peer_id)
        .is_some_and(|current| policy.strictness() > current)
        || policy == PeerInboundPolicy::Blocked;
    if !ok && !tightens {
        return Ok(());
    }
    match local.change_peer_inbound_policy(network, peer_id, peer_name, peer_ip, policy) {
        Ok(change) => revoke_for_change(local, &change, network, peer_id),
        Err(_) if tightens => Err(POLICY_UNAVAILABLE.into()),
        Err(_) => Ok(()),
    }
}

/// [`mirror_service_peer_policy`] for the host-wide default.
fn mirror_service_default_policy(
    local: &HostStore,
    ok: bool,
    policy: DefaultInboundPolicy,
) -> R<()> {
    let tightens = local
        .default_inbound_policy()
        .is_ok_and(|current| policy.strictness() > current.strictness());
    if !ok && !tightens {
        return Ok(());
    }
    match local.change_default_inbound_policy(policy) {
        Ok(()) => {
            if policy != DefaultInboundPolicy::AllowAll {
                local
                    .revoke_disallowed_remembered_with_retry()
                    .map_err(|_| POLICY_UNAVAILABLE)?;
            }
            Ok(())
        }
        Err(_) if policy != DefaultInboundPolicy::AllowAll => Err(POLICY_UNAVAILABLE.into()),
        Err(_) => Ok(()),
    }
}

/// A service can acknowledge a no-op without rewriting the order of the tags.
fn same_tag_policy(saved: &PeerTagPolicy, requested: &PeerTagPolicy) -> bool {
    saved.is_valid() && saved.same_rules(requested)
}

/// A lost reply can follow a successful write. Only a confirmed, matching
/// read-back may broaden the shadow policy, including switching networks.
fn mirror_service_tag_policy(
    local: &HostStore,
    ok: bool,
    requested: &PeerTagPolicy,
    reported: Option<&PeerTagPolicy>,
) -> R<()> {
    let confirmed = ok && reported.is_some_and(|saved| same_tag_policy(saved, requested));
    let policy = reported.unwrap_or(requested);
    // Unrestricted is not the same as empty: a paused or fully inactive
    // registry must survive a failed clear, replacement or stale read-back.
    // Only a strict tightening can be shadowed without confirmation.
    let tighten = if !confirmed && policy.is_restricted() {
        let prior = local
            .peer_tag_policy()
            .map_err(|_| TAG_POLICY_UNAVAILABLE)?;
        (!prior.has_entries() || prior.is_restricted())
            && !policy.loosens(&prior)
            && prior.loosens(policy)
    } else {
        false
    };
    if confirmed || tighten {
        local
            .change_peer_tag_policy(policy)
            .map_err(|_| TAG_POLICY_UNAVAILABLE)?;
    }
    if !confirmed {
        return Err(TAG_POLICY_UNAVAILABLE.into());
    }
    Ok(())
}

fn mirror_service_policy(
    app: &AppHandle,
    ok: bool,
    request: &ServiceIpcRequest,
    access: Option<&DeviceAccess>,
) -> R<()> {
    match request {
        ServiceIpcRequest::SetPeerTagPolicy { policy } => {
            let reported = access
                .filter(|a| a.peer_tag_policy_supported && a.peer_tag_policy.is_valid())
                .map(|a| &a.peer_tag_policy);
            let result = local_store(app)
                .map_err(|_| TAG_POLICY_UNAVAILABLE.to_owned())
                .and_then(|store| mirror_service_tag_policy(&store, ok, policy, reported));
            // The request is not proof of what the service saved. A lost reply
            // to a clear or replacement must not leave existing sessions open.
            if reported.is_none() {
                let enforced = enforce_peer_tag_policy(app, None);
                host_changed(app);
                enforced?;
            }
            result
        }
        ServiceIpcRequest::SetPeerInboundPolicy {
            network,
            peer_id,
            peer_name,
            peer_ip,
            policy,
        } => match local_store(app) {
            Ok(local) => mirror_service_peer_policy(
                &local, ok, network, peer_id, peer_name, peer_ip, *policy,
            ),
            Err(_) if *policy == PeerInboundPolicy::Blocked => Err(POLICY_UNAVAILABLE.into()),
            Err(_) => Ok(()),
        },
        ServiceIpcRequest::SetDefaultInboundPolicy { policy } => match local_store(app) {
            Ok(local) => mirror_service_default_policy(&local, ok, *policy),
            Err(_) if *policy != DefaultInboundPolicy::AllowAll => Err(POLICY_UNAVAILABLE.into()),
            Err(_) => Ok(()),
        },
        // A restriction is mirrored even if the service then failed. Lifting one
        // is mirrored only once the service has confirmed it.
        ServiceIpcRequest::SetPeerViewOnly {
            network,
            peer_id,
            peer_name,
            peer_ip,
            view_only_only,
        } if ok || *view_only_only => {
            let mirrored = local_store(app).ok().is_some_and(|local| {
                local
                    .set_peer_view_only(network, peer_id, peer_name, peer_ip, *view_only_only)
                    .is_ok()
            });
            if mirrored || !*view_only_only {
                Ok(())
            } else {
                Err(POLICY_UNAVAILABLE.into())
            }
        }
        _ => Ok(()),
    }
}

fn enforce_peer_tag_policy(app: &AppHandle, policy: Option<&PeerTagPolicy>) -> R<()> {
    let state = app.state::<AppState>();
    state.settings_access.invalidate_leases();
    let ended = match policy {
        Some(policy) => state.enforce_peer_tag_policy(policy),
        None => state.enforce_unavailable_peer_tags(),
    };
    if let Some(info) = ended.map_err(|_| TAG_POLICY_UNAVAILABLE)? {
        crate::commands::session_changed(app, &info);
        crate::host::security::disarm_if_due(app);
    }
    Ok(())
}

/// Apply the saved policy to the in-app host now. An unreadable one evicts everyone.
fn enforce_local_policy(app: &AppHandle, store: &HostStore) -> R<()> {
    let state = app.state::<AppState>();
    let evicted = match store.inbound_evaluator() {
        Ok(policy_of) => state.enforce_inbound_policy(policy_of),
        Err(_) => state.enforce_inbound_policy(|_, _| EffectiveInboundPolicy::Blocked),
    };
    if let Some(info) = evicted.map_err(|_| POLICY_UNAVAILABLE)? {
        crate::commands::session_changed(app, &info);
        crate::host::security::disarm_if_due(app);
    }
    Ok(())
}

/// A saved grant does not prove tag membership. Check the peer of this
/// connection, not the evidence that was current when the grant was issued.
pub(crate) fn device_permission(devices: &DeviceSession, peer: &VerifiedPeer) -> Option<bool> {
    devices.resume_permission_for(peer, now_unix().ok()?)
}

/// Another sign-in can hold the list for a moment. Retry only an unreadable
/// list, never a definitive refusal. Without an answer nobody is admitted.
pub(crate) fn device_permitted(devices: &DeviceSession, peer: &VerifiedPeer) -> bool {
    const TRIES: usize = 5;
    (0..TRIES).find_map(|attempt| {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(15));
        }
        device_permission(devices, peer)
    }) == Some(true)
}

/// End the hosted session, connected or waiting, whose remembered device is not on
/// the saved list any more. Save the list first: a session that opens after this
/// looks at it itself. An error means that the session stays, but that it is not
/// known whether it may.
pub(crate) fn end_revoked_session(
    state: &AppState,
    store: &HostStore,
) -> R<Option<crate::state::SessionInfoDto>> {
    const TRIES: usize = 10;
    let (session_id, devices) = {
        let inner = state.lock()?;
        let Some(session) = inner.incoming.as_ref() else {
            return Ok(None);
        };
        (session.info.session_id.clone(), session.devices.clone())
    };
    // Explicit revocation only. An expired grant or changed tags do not mean
    // the owner removed a device; admission and live peer checks run separately.
    let revoked = (0..TRIES).find_map(|attempt| {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(50));
        }
        devices.grant_revoked()
    });
    match revoked {
        Some(true) => state.disconnect_host_if(Some(store), |s| s.info.session_id == session_id),
        Some(false) => Ok(None),
        None => Err(UNAVAILABLE.into()),
    }
}

fn enforce_device_list(app: &AppHandle, store: &HostStore) -> R<()> {
    let check = |app: &AppHandle, store: &HostStore| {
        let ended = end_revoked_session(&app.state::<AppState>(), store)?;
        if let Some(info) = ended {
            crate::commands::session_changed(app, &info);
            crate::host::security::disarm_if_due(app);
        }
        R::Ok(())
    };
    if check(app, store).is_ok() {
        return Ok(());
    }
    // The change is saved. Look until it is known whether it concerns this session.
    tracing::warn!("the device list is busy, so the hosted session is checked again");
    let (app, store) = (app.clone(), store.clone());
    std::thread::Builder::new()
        .name("td-device-check".into())
        .spawn(move || {
            while check(&app, &store).is_err() {
                std::thread::sleep(Duration::from_secs(1));
            }
        })
        .map(drop)
        .map_err(|_| UNAVAILABLE.into())
}

/// Saves the rule for a peer. It is logged as soon as it is saved, whether or not it can be
/// enforced then, in the words of the service.
fn save_peer_policy(
    store: &HostStore,
    network: &str,
    (peer_id, peer_name, peer_ip): (&str, &str, &str),
    policy: PeerInboundPolicy,
) -> Result<PeerPolicyChange, ServiceError> {
    let change = store.change_peer_inbound_policy(network, peer_id, peer_name, peer_ip, policy)?;
    crate::host::security::audit_access(
        store,
        "peerPolicyChanged",
        Some((peer_id, peer_name, peer_ip)),
        match change.effective {
            EffectiveInboundPolicy::Normal => "normal",
            EffectiveInboundPolicy::AlwaysApprove => "alwaysApprove",
            EffectiveInboundPolicy::Blocked => "blocked",
        },
    );
    Ok(change)
}

/// The same for the policy of all other peers.
fn save_default_policy(
    store: &HostStore,
    policy: DefaultInboundPolicy,
) -> Result<(), ServiceError> {
    store.change_default_inbound_policy(policy)?;
    let detail = if policy == DefaultInboundPolicy::AllowAll {
        "allowAll"
    } else {
        "restricted"
    };
    crate::host::security::audit_access(store, "defaultPolicyChanged", None, detail);
    Ok(())
}

fn view_only_rules(rules: &[PeerInboundRule], peer_id: &str) -> usize {
    let limited = |rule: &&PeerInboundRule| rule.view_only_only && rule.peer_id == peer_id;
    rules.iter().filter(limited).count()
}

/// Lifting a view-only limit only looks for a rule of the current tailnet, and finding none
/// is no error. `before`: how many of these rules the peer had, if that is known.
fn limit_was_kept(before: Option<usize>, rules: &[PeerInboundRule], peer_id: &str) -> bool {
    let after = view_only_rules(rules, peer_id);
    after > 0 && before.is_none_or(|before| after >= before)
}

/// The peer of a request to lift its view-only limit.
fn lifted_peer(request: &ServiceIpcRequest) -> Option<&str> {
    match request {
        ServiceIpcRequest::SetPeerViewOnly {
            peer_id,
            view_only_only: false,
            ..
        } => Some(peer_id),
        _ => None,
    }
}

/// A reconnecting viewer can return under the same permissions. As in the
/// service, neither a settings lease nor a trusted peer rule lifts this ceiling.
fn tag_change_escalates(
    incoming: Option<&Session>,
    prior: &PeerTagPolicy,
    policy: &PeerTagPolicy,
) -> bool {
    incoming.is_some_and(|session| {
        !session.info.privacy_paused
            && (policy.loosens(prior)
                || (policy.is_restricted()
                    && session.peer.as_ref().is_none_or(|peer| {
                        peer.tailnet_name != policy.network
                            || !policy
                                .dns_suffix
                                .eq_ignore_ascii_case(peer.tag_evidence_suffix())
                    })))
    })
}

/// Invariant I11 (in-app mode): an active unpaused remote peer (including during
/// its 30s reconnect grace window) can never escalate its own policy, lift its
/// view-only cap, or loosen the host-wide default unless explicitly trusted.
fn policy_change_escalates(
    incoming: Option<&Session>,
    store: Option<&HostStore>,
    request: &ServiceIpcRequest,
) -> bool {
    let Some(inc) = incoming.filter(|s| {
        crate::settings_access::is_active_remote_state(&s.info.state) && !s.info.privacy_paused
    }) else {
        return false;
    };
    match request {
        ServiceIpcRequest::SetPeerInboundPolicy {
            network,
            peer_id,
            policy,
            ..
        } if *peer_id == inc.info.peer_id => loosens_own_policy(
            store,
            inc.peer.as_ref().map(|p| p.tailnet_name.as_str()),
            network,
            peer_id,
            *policy,
        ),
        ServiceIpcRequest::SetPeerViewOnly {
            peer_id,
            view_only_only: false,
            ..
        } => *peer_id == inc.info.peer_id,
        ServiceIpcRequest::SetDefaultInboundPolicy { policy } => loosens_default_policy(
            store,
            inc.peer.as_ref().map(|p| p.tailnet_name.as_str()),
            &inc.info.peer_id,
            *policy,
        ),
        _ => false,
    }
}

/// An acknowledgement may have raced another console. Never mirror a grant
/// or report success unless the fresh snapshot still shows this exact change.
fn policy_reported(request: &ServiceIpcRequest, access: &DeviceAccess) -> bool {
    match request {
        ServiceIpcRequest::SetRememberPolicy { enabled } => access.enabled == *enabled,
        ServiceIpcRequest::RevokeRememberedDevice { id } => {
            !access.devices.iter().any(|device| &device.id == id)
        }
        ServiceIpcRequest::SetDefaultInboundPolicy { policy } => {
            access.default_inbound_policy == *policy
        }
        ServiceIpcRequest::SetPeerInboundPolicy {
            network,
            peer_id,
            policy,
            ..
        } => {
            let mut rules = access.peer_rules.iter().filter(|rule| {
                &rule.peer_id == peer_id && (network.is_empty() || &rule.network == network)
            });
            if *policy == PeerInboundPolicy::Default {
                // A separate view-only cap can keep a rule after a reset.
                rules.all(|rule| rule.policy == PeerInboundPolicy::Default)
            } else {
                rules.any(|rule| rule.policy == *policy)
            }
        }
        ServiceIpcRequest::SetPeerViewOnly {
            network,
            peer_id,
            view_only_only,
            ..
        } => {
            access.peer_rules.iter().any(|rule| {
                &rule.network == network && &rule.peer_id == peer_id && rule.view_only_only
            }) == *view_only_only
        }
        // The tag mirror checks the entire registry, including inactive entries.
        ServiceIpcRequest::SetPeerTagPolicy { .. } => true,
        _ => false,
    }
}

fn mutate_policy(app: &AppHandle, request: ServiceIpcRequest) -> R<DeviceAccess> {
    let err_msg = match &request {
        ServiceIpcRequest::SetPeerTagPolicy { .. } => TAG_POLICY_UNAVAILABLE,
        ServiceIpcRequest::SetPeerInboundPolicy { .. }
        | ServiceIpcRequest::SetDefaultInboundPolicy { .. }
        | ServiceIpcRequest::SetPeerViewOnly { .. } => POLICY_UNAVAILABLE,
        _ => UNAVAILABLE,
    };
    let before = lifted_peer(&request).and_then(|peer_id| {
        let state = app.state::<AppState>();
        let inner = state.lock().ok()?;
        let known = inner.service_host.as_ref()?.device_access.as_ref()?;
        Some(view_only_rules(&known.peer_rules, peer_id))
    });
    let mut submitted = false;
    let service = match bridge::run_action(app, &request, || submitted = true) {
        Ok(result) => result,
        Err(error) => {
            // The service may have saved the policy before the pipe failed. A refusal
            // saved nothing, so mirroring it would apply a change that was denied.
            if submitted && !bridge::refused_before_saving(&error) {
                let _ = mirror_service_policy(app, false, &request, None);
            }
            return Err(error);
        }
    };
    if let Some((snapshot, ok)) = service {
        let access = snapshot.device_access.as_ref();
        if let (true, Some(id), Some(access)) = (ok, lifted_peer(&request), access) {
            if limit_was_kept(before, &access.peer_rules, id) {
                return Err(VIEW_ONLY_KEPT.into());
            }
        }
        let confirmed = ok && access.is_some_and(|seen| policy_reported(&request, seen));
        mirror_service_policy(app, confirmed, &request, access)?;
        return snapshot
            .device_access
            .filter(|_| confirmed)
            .ok_or_else(|| err_msg.into());
    }
    let op = tailnet_desk_service::classify_request(&request);
    let state = app.state::<AppState>();
    let store = local_store(app).map_err(|_| err_msg)?;
    if let ServiceIpcRequest::SetPeerTagPolicy { policy } = &request {
        let authorize = || {
            let prior = store.peer_tag_policy().map_err(|_| err_msg)?;
            let scope = {
                let inner = state.lock()?;
                if inner.service_host.is_some() {
                    return Err(bridge::STATE_CHANGED.into());
                }
                if tag_change_escalates(inner.incoming.as_ref(), &prior, policy) {
                    drop(inner);
                    crate::settings_access::record_remote_refusal(app);
                    return Err(crate::settings_access::SETTINGS_LOCKED.into());
                }
                inner.incoming.as_ref().map(|session| {
                    let info = &session.info;
                    (
                        info.session_id.clone(),
                        info.state.clone(),
                        info.privacy_paused,
                        info.pause,
                    )
                })
            };
            state.settings_access.authorize(app, op)?;
            Ok((prior, scope))
        };
        validate_tag_binding(policy, authorize, || {
            CliTailscaleClient::new().verified_local_status().ok()
        })?;
        // A service may have started during the CLI call, before the next poll.
        if bridge::is_service_running()? {
            return Err(bridge::STATE_CHANGED.into());
        }
        store.change_peer_tag_policy(policy).map_err(|_| err_msg)?;
        state.settings_access.invalidate_leases();
        let enforced = enforce_peer_tag_policy(app, Some(policy));
        crate::host::security::audit_access(
            &store,
            "peerTagPolicyChanged",
            None,
            if policy.is_restricted() {
                "restricted"
            } else {
                "disabled"
            },
        );
        host_changed(app);
        enforced?;
        let saved = store.device_access(now_unix()?).map_err(|_| err_msg)?;
        if !same_tag_policy(&saved.peer_tag_policy, policy) {
            return Err(err_msg.into());
        }
        return Ok(saved);
    }
    state.settings_access.authorize(app, op)?;
    // Invariant I11 (in-app mode): an active unpaused remote peer cannot escalate its own policy.
    let escalates = {
        let inner = state.lock()?;
        policy_change_escalates(inner.incoming.as_ref(), Some(&store), &request)
    };
    if escalates {
        crate::settings_access::record_remote_refusal(app);
        return Err(crate::settings_access::SETTINGS_LOCKED.into());
    }
    state.settings_access.invalidate_leases();
    match request {
        ServiceIpcRequest::SetRememberPolicy { enabled } => {
            store.set_remember_policy(enabled).map_err(|_| err_msg)?;
            if !enabled {
                enforce_device_list(app, &store)?;
            }
        }
        ServiceIpcRequest::RevokeRememberedDevice { id } => {
            store.revoke_remembered_device(&id).map_err(|_| err_msg)?;
            enforce_device_list(app, &store)?;
        }
        ServiceIpcRequest::SetPeerInboundPolicy {
            network,
            peer_id,
            peer_name,
            peer_ip,
            policy,
        } => {
            let peer = (peer_id.as_str(), peer_name.as_str(), peer_ip.as_str());
            let change = save_peer_policy(&store, &network, peer, policy).map_err(|_| err_msg)?;
            // P0-1: Always evict active sessions, resume tickets and pending approvals
            // immediately after persistence, before attempting grant revocation.
            let enforced = enforce_local_policy(app, &store);
            let revoked = revoke_for_change(&store, &change, &network, &peer_id);
            host_changed(app);
            enforced?;
            revoked?;
        }
        ServiceIpcRequest::SetDefaultInboundPolicy { policy } => {
            save_default_policy(&store, policy).map_err(|_| err_msg)?;
            let enforced = enforce_local_policy(app, &store);
            let revoked = policy == DefaultInboundPolicy::AllowAll
                || store.revoke_disallowed_remembered_with_retry().is_ok();
            host_changed(app);
            enforced?;
            if !revoked {
                return Err(err_msg.into());
            }
        }
        ServiceIpcRequest::SetPeerViewOnly {
            network,
            peer_id,
            peer_name,
            peer_ip,
            view_only_only,
        } => {
            let peer = (peer_id.as_str(), peer_name.as_str(), peer_ip.as_str());
            save_view_only(&store, &network, peer, view_only_only)?;
            crate::host::security::audit(
                app,
                tailnet_desk_protocol::SecurityLogBucket::Access,
                "peerViewOnlyChanged",
                Some((&peer_id, &peer_name, &peer_ip)),
                if view_only_only {
                    "enabled"
                } else {
                    "disabled"
                },
            );
            if view_only_only {
                // Persisted first: a session that reconnects now is already limited.
                let ended = app
                    .state::<AppState>()
                    .enforce_peer_view_only(&network, &peer_id)
                    .map_err(|_| err_msg)?;
                if let Some(info) = ended {
                    crate::commands::session_changed(app, &info);
                    crate::host::security::disarm_if_due(app);
                }
            }
        }
        _ => return Err(err_msg.into()),
    }
    host_changed(app);
    store.device_access(now_unix()?).map_err(|_| err_msg.into())
}

/// `peer` is `(id, name, ip)`.
fn save_view_only(
    store: &HostStore,
    network: &str,
    peer: (&str, &str, &str),
    limit: bool,
) -> R<()> {
    let rules = || store.peer_inbound_rules().map_err(|_| POLICY_UNAVAILABLE);
    let (id, name, ip) = peer;
    let before = if limit {
        None
    } else {
        let saved = rules()?;
        let count = view_only_rules(&saved, id);
        if count > 0
            && !saved
                .iter()
                .any(|rule| rule.peer_id == id && rule.network == network && rule.view_only_only)
        {
            return Err(VIEW_ONLY_KEPT.into());
        }
        Some(count)
    };
    store
        .set_peer_view_only(network, id, name, ip, limit)
        .map_err(|_| POLICY_UNAVAILABLE)?;
    if !limit && limit_was_kept(before, &rules()?, id) {
        return Err(VIEW_ONLY_KEPT.into());
    }
    Ok(())
}

/// As in the service, do not probe a tailnet before authorization. A probe
/// runs without holding session locks, so recheck the gate and its scope.
fn validate_tag_binding<T: PartialEq>(
    policy: &PeerTagPolicy,
    mut authorize: impl FnMut() -> R<(PeerTagPolicy, T)>,
    status: impl FnOnce() -> Option<TailnetStatus>,
) -> R<()> {
    let (prior, before) = authorize()?;
    // A paused or all-inactive registry may stay offline in its original
    // tailnet, but binding even an inactive registry to a new one needs proof.
    let needs_network = policy.is_restricted()
        || (policy.has_entries()
            && (policy.network != prior.network || policy.dns_suffix != prior.dns_suffix));
    if !needs_network {
        return Ok(());
    }
    if status().is_none_or(|current| {
        !current.running
            || current.tailnet_name.as_deref() != Some(policy.network.as_str())
            || current.tag_dns_suffix.as_deref() != Some(policy.dns_suffix.as_str())
    }) {
        return Err(bridge::STATE_CHANGED.into());
    }
    let (current, after) = authorize()?;
    if before != after || !current.same_rules(&prior) {
        return Err(bridge::STATE_CHANGED.into());
    }
    Ok(())
}

#[tauri::command]
pub(crate) async fn set_peer_tag_policy(
    app: AppHandle,
    window: WebviewWindow,
    policy: PeerTagPolicy,
) -> R<DeviceAccess> {
    crate::transport::blocking(move || {
        main_only(&window)?;
        // Keep each service change and its local shadow write in the same
        // order, even when two IPC calls overlap.
        static CHANGES: Mutex<()> = Mutex::new(());
        let _change = CHANGES.lock().map_err(|_| TAG_POLICY_UNAVAILABLE)?;
        if !policy.is_valid() {
            return Err("Invalid peer tag policy".into());
        }
        // Each host verifies its own network after checking the settings gate.
        mutate_policy(&app, ServiceIpcRequest::SetPeerTagPolicy { policy })
    })
    .await
}

#[tauri::command]
pub(crate) async fn set_default_inbound_policy(
    app: AppHandle,
    window: WebviewWindow,
    policy: DefaultInboundPolicy,
) -> R<DeviceAccess> {
    crate::transport::blocking(move || {
        main_only(&window)?;
        mutate_policy(&app, ServiceIpcRequest::SetDefaultInboundPolicy { policy })
    })
    .await
}

#[tauri::command]
pub(crate) async fn set_peer_inbound_policy(
    app: AppHandle,
    window: WebviewWindow,
    peer_id: String,
    policy: PeerInboundPolicy,
) -> R<DeviceAccess> {
    crate::transport::blocking(move || {
        main_only(&window)?;
        let peer_id = peer_id.trim().to_owned();
        if peer_id.is_empty() || peer_id.len() > 256 || peer_id.chars().any(char::is_control) {
            return Err(POLICY_UNAVAILABLE.into());
        }
        let (network, peer_name, peer_ip) = if policy == PeerInboundPolicy::Default {
            let network = CliTailscaleClient::new()
                .status()
                .ok()
                .filter(|s| s.running)
                .and_then(|s| s.tailnet_name)
                .unwrap_or_default();
            (network, String::new(), String::new())
        } else {
            let status = CliTailscaleClient::new()
                .status()
                .map_err(|_| POLICY_UNAVAILABLE)?;
            if !status.running || status.self_peer_id.as_deref() == Some(peer_id.as_str()) {
                return Err(POLICY_UNAVAILABLE.into());
            }
            let network = status
                .tailnet_name
                .filter(|n| !n.trim().is_empty())
                .ok_or(POLICY_UNAVAILABLE)?;
            let peer = status
                .peers
                .iter()
                .find(|p| p.peer_id == peer_id)
                .ok_or(POLICY_UNAVAILABLE)?;
            let name = if peer.host_name.trim().is_empty() {
                peer.peer_id.clone()
            } else {
                peer.host_name.clone()
            };
            (network, name, peer.tailscale_ip.clone())
        };
        mutate_policy(
            &app,
            ServiceIpcRequest::SetPeerInboundPolicy {
                network,
                peer_id,
                peer_name,
                peer_ip,
                policy,
            },
        )
    })
    .await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PeerViewOnlyResult {
    device_access: DeviceAccess,
    /// A session in which this peer had control was ended by the restriction.
    ended_session: bool,
}

/// The session in which `peer_id` currently controls this PC, if any.
fn controlling_session(app: &AppHandle, peer_id: &str) -> Option<String> {
    let state = app.state::<AppState>();
    let inner = state.lock().ok()?;
    let controls = |peer: &str, view_only: bool| peer == peer_id && !view_only;
    match &inner.service_host {
        Some(snapshot) => snapshot
            .session
            .as_ref()
            .filter(|s| controls(&s.peer_id, s.view_only))
            .map(|s| s.session_id.clone()),
        None => inner
            .host_session()
            .filter(|s| controls(&s.peer_id, s.view_only))
            .map(|s| s.session_id.clone()),
    }
}

fn hosted_session_id(app: &AppHandle) -> Option<String> {
    let state = app.state::<AppState>();
    let inner = state.lock().ok()?;
    match &inner.service_host {
        Some(snapshot) => snapshot.session.as_ref().map(|s| s.session_id.clone()),
        None => inner.host_session().map(|s| s.session_id.clone()),
    }
}

/// Limit a peer to viewing, or lift that limit. It is a ceiling on top of the
/// inbound policy: it never grants access and combines with every tier.
#[tauri::command]
pub(crate) async fn set_peer_view_only(
    app: AppHandle,
    window: WebviewWindow,
    peer_id: String,
    view_only_only: bool,
) -> R<PeerViewOnlyResult> {
    crate::transport::blocking(move || {
        main_only(&window)?;
        let peer_id = peer_id.trim().to_owned();
        if peer_id.is_empty() || peer_id.len() > 256 || peer_id.chars().any(char::is_control) {
            return Err(POLICY_UNAVAILABLE.into());
        }
        // The rule is keyed by tailnet, so even lifting it needs the current one.
        let status = CliTailscaleClient::new()
            .status()
            .map_err(|_| POLICY_UNAVAILABLE)?;
        if !status.running || status.self_peer_id.as_deref() == Some(peer_id.as_str()) {
            return Err(POLICY_UNAVAILABLE.into());
        }
        let network = status
            .tailnet_name
            .filter(|n| !n.trim().is_empty())
            .ok_or(POLICY_UNAVAILABLE)?;
        let (peer_name, peer_ip) = match status.peers.iter().find(|p| p.peer_id == peer_id) {
            Some(peer) if peer.host_name.trim().is_empty() => {
                (peer.peer_id.clone(), peer.tailscale_ip.clone())
            }
            Some(peer) => (peer.host_name.clone(), peer.tailscale_ip.clone()),
            // A new restriction needs a verified peer. An old one can always go.
            None if view_only_only => return Err(POLICY_UNAVAILABLE.into()),
            None => Default::default(),
        };
        let controlling = controlling_session(&app, &peer_id).filter(|_| view_only_only);
        let device_access = mutate_policy(
            &app,
            ServiceIpcRequest::SetPeerViewOnly {
                network,
                peer_id,
                peer_name,
                peer_ip,
                view_only_only,
            },
        )?;
        let ended_session =
            controlling.is_some_and(|id| hosted_session_id(&app).as_ref() != Some(&id));
        Ok(PeerViewOnlyResult {
            device_access,
            ended_session,
        })
    })
    .await
}

#[tauri::command]
pub(crate) async fn set_remember_policy(
    app: AppHandle,
    window: WebviewWindow,
    enabled: bool,
) -> R<DeviceAccess> {
    crate::transport::blocking(move || {
        main_only(&window)?;
        mutate_policy(&app, ServiceIpcRequest::SetRememberPolicy { enabled })
    })
    .await
}

#[tauri::command]
pub(crate) async fn revoke_remembered_device(
    app: AppHandle,
    window: WebviewWindow,
    id: String,
) -> R<DeviceAccess> {
    crate::transport::blocking(move || {
        main_only(&window)?;
        if id.len() != 32 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(UNAVAILABLE.into());
        }
        mutate_policy(&app, ServiceIpcRequest::RevokeRememberedDevice { id })
    })
    .await
}

#[derive(Serialize, Deserialize)]
struct Credential {
    host_key: String,
    viewer_key: String,
    fingerprint: String,
    view_only: bool,
    expires_at_unix: u64,
    proof: String,
}

impl Drop for Credential {
    fn drop(&mut self) {
        self.proof.zeroize();
    }
}

fn reasonable_expiry(now: u64, until: u64) -> bool {
    until > now && until - now <= DEVICE_GRANT_TTL_SECS
}

// Only tolerate skew when receiving a fresh offer. The host must echo its
// original deadline. Consent, reconnects and disk reads cannot refresh it.
fn offer_deadline(now: u64, host_until: u64) -> Option<u64> {
    let limit = now.checked_add(DEVICE_GRANT_TTL_SECS)?;
    (host_until > now && host_until <= limit.saturating_add(CLOCK_SKEW_SECS))
        .then_some(host_until.min(limit))
}

fn read_record(path: &Path, replacing: bool) -> R<Option<Vec<u8>>> {
    // Check delete access up front so a locked destination fails before the
    // host receives a replacement digest. Never follow a reparse point.
    let mut options = fs::OpenOptions::new();
    options
        .access_mode(FILE_GENERIC_READ.0 | if replacing { DELETE.0 } else { 0 })
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(UNAVAILABLE.into()),
    };
    let meta = file.metadata().map_err(|_| UNAVAILABLE)?;
    if !meta.is_file()
        || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
        || (replacing && meta.permissions().readonly())
        || meta.len() > MAX_CREDENTIAL_BYTES
    {
        return Err(UNAVAILABLE.into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_CREDENTIAL_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| UNAVAILABLE)?;
    if bytes.len() as u64 > MAX_CREDENTIAL_BYTES {
        return Err(UNAVAILABLE.into());
    }
    Ok(Some(bytes))
}

impl Credential {
    fn generate(offer: ViewerOffer) -> R<Self> {
        let mut bytes = Zeroizing::new([0u8; 32]);
        OsRng.try_fill_bytes(&mut *bytes).map_err(|_| UNAVAILABLE)?;
        let mut proof = String::with_capacity(64);
        for byte in bytes.iter() {
            write!(&mut proof, "{byte:02x}").map_err(|_| UNAVAILABLE)?;
        }
        Ok(Self {
            host_key: offer.target.host_key,
            viewer_key: offer.target.viewer_key,
            fingerprint: offer.target.fingerprint,
            view_only: offer.target.view_only,
            expires_at_unix: offer.expires_at_unix,
            proof,
        })
    }

    fn load(pin: &Path, host_key: &str, viewer_key: &str, now: u64) -> Option<Self> {
        let _gate = VIEWER_STORE.lock().ok()?;
        Self::load_locked(pin, host_key, viewer_key, now)
    }

    fn load_locked(pin: &Path, host_key: &str, viewer_key: &str, now: u64) -> Option<Self> {
        let mut cipher = read_record(&pin.with_extension("remember"), false).ok()??;
        let plain = storage::protect(&mut cipher, false).ok()?;
        let value: Self = serde_json::from_slice(&plain).ok()?;
        (value.host_key == host_key
            && value.viewer_key == viewer_key
            && reasonable_expiry(now, value.expires_at_unix)
            && value.proof.len() == 64
            && value.proof.bytes().all(|b| b.is_ascii_hexdigit())
            && fs::read_to_string(pin).ok()? == value.fingerprint)
            .then_some(value)
    }

    fn prepare(&self, dir: &Path, host_until: u64, now: u64) -> R<PreparedCredential> {
        if !reasonable_expiry(now, self.expires_at_unix)
            || host_until < self.expires_at_unix
            || host_until - self.expires_at_unix > CLOCK_SKEW_SECS
        {
            return Err(UNAVAILABLE.into());
        }
        let mut plain = Zeroizing::new(serde_json::to_vec(self).map_err(|_| UNAVAILABLE)?);
        let cipher = storage::protect(&mut plain, true).map_err(|_| UNAVAILABLE)?;
        let pin = dir.join(format!("peer-{}.sha256", self.host_key));
        let mut store = VIEWER_STORE.lock().map_err(|_| UNAVAILABLE)?;
        if store.pending.contains_key(&pin)
            || fs::read_to_string(&pin).map_err(|_| UNAVAILABLE)? != self.fingerprint
        {
            return Err(UNAVAILABLE.into());
        }
        let previous = read_record(&pin.with_extension("remember"), true)?;
        let pending = pin.with_extension(format!("{:032x}.pending", rand::random::<u128>()));
        // save() flushes the ciphertext and performs a same-directory rename.
        // The prior record remains the only active one until the host confirms.
        storage::save(&pending, &cipher).map_err(|_| UNAVAILABLE)?;
        store.pending.insert(pin.clone(), pending.clone());
        drop(store);
        let prepared = PreparedCredential {
            pin,
            pending,
            previous,
            cipher,
            fingerprint: self.fingerprint.clone(),
            expires_at_unix: self.expires_at_unix,
            host_until,
            view_only: self.view_only,
        };
        let mut disk = read_record(&prepared.pending, true)?.ok_or(UNAVAILABLE)?;
        if disk != *prepared.cipher
            || storage::protect(&mut disk, false).map_err(|_| UNAVAILABLE)? != plain
        {
            return Err(UNAVAILABLE.into());
        }
        Ok(prepared)
    }
}

struct PreparedCredential {
    pin: PathBuf,
    pending: PathBuf,
    previous: Option<Vec<u8>>,
    cipher: Zeroizing<Vec<u8>>,
    fingerprint: String,
    expires_at_unix: u64,
    host_until: u64,
    view_only: bool,
}

impl PreparedCredential {
    // Winlogon has no host deadline until the grant is actually issued. We
    // still stage and verify the protected proof *before* sending the digest.
    // If the exchange crossed a second boundary, seal the confirmed deadline
    // into the same staging file before the usual checked atomic replacement.
    fn commit_deferred(mut self, accepted: Option<u64>, now: u64) -> R<u64> {
        let expires = accepted
            .filter(|&end| reasonable_expiry(now, end))
            .ok_or(UNAVAILABLE)?;
        if expires != self.expires_at_unix {
            let mut bytes = read_record(&self.pending, true)?.ok_or(UNAVAILABLE)?;
            if bytes != *self.cipher {
                return Err(UNAVAILABLE.into());
            }
            let plain = storage::protect(&mut bytes, false).map_err(|_| UNAVAILABLE)?;
            let mut credential: Credential =
                serde_json::from_slice(&plain).map_err(|_| UNAVAILABLE)?;
            credential.expires_at_unix = expires;
            let mut data =
                Zeroizing::new(serde_json::to_vec(&credential).map_err(|_| UNAVAILABLE)?);
            self.cipher = storage::protect(&mut data, true).map_err(|_| UNAVAILABLE)?;
            storage::save(&self.pending, &self.cipher).map_err(|_| UNAVAILABLE)?;
            self.expires_at_unix = expires;
            self.host_until = expires;
        }
        self.commit(accepted, now)
    }

    fn commit(self, accepted: Option<u64>, now: u64) -> R<u64> {
        let mut store = VIEWER_STORE.lock().map_err(|_| UNAVAILABLE)?;
        let path = self.pin.with_extension("remember");
        if accepted != Some(self.host_until)
            || !reasonable_expiry(now, self.expires_at_unix)
            || store.pending.get(&self.pin) != Some(&self.pending)
            || fs::read_to_string(&self.pin).map_err(|_| UNAVAILABLE)? != self.fingerprint
            || read_record(&path, true)? != self.previous
            || read_record(&self.pending, true)?.as_deref() != Some(self.cipher.as_slice())
        {
            return Err(UNAVAILABLE.into());
        }
        // The previous ciphertext stays intact if the atomic replacement fails.
        storage::replace(&self.pending, &path).map_err(|_| UNAVAILABLE)?;
        store.displayed.remove(&self.pin);
        Ok(self.expires_at_unix)
    }
}

impl Drop for PreparedCredential {
    fn drop(&mut self) {
        if let Ok(mut store) = VIEWER_STORE.lock() {
            if store.pending.get(&self.pin) == Some(&self.pending) {
                store.pending.remove(&self.pin);
            }
        }
        // On success the pending path has already been renamed.
        let _ = fs::remove_file(&self.pending);
    }
}

fn saved_devices(dir: &Path, status: &TailnetStatus, now: u64) -> Vec<SavedDevice> {
    // Evict missing peers on each refresh. Acquire the credential gate one peer
    // at a time so a large tailnet cannot stall an unrelated approval.
    let Ok(mut previous) = VIEWER_STORE
        .lock()
        .map(|mut store| std::mem::take(&mut store.displayed))
    else {
        return Vec::new();
    };
    if !status.running {
        return Vec::new();
    }
    let (Some(network), Some(local)) = (
        status.tailnet_name.as_deref(),
        status.self_peer_id.as_deref(),
    ) else {
        return Vec::new();
    };
    let viewer_key = storage::key(network, local);
    status
        .peers
        .iter()
        .filter_map(|peer| {
            let id = storage::key(network, &peer.peer_id);
            let pin = dir.join(format!("peer-{id}.sha256"));
            let mut store = VIEWER_STORE.lock().ok()?;
            let file = file_stamp(&pin.with_extension("remember"))?;
            let pin_stamp = file_stamp(&pin)?;
            let display = match previous.remove(&pin).filter(|v| {
                v.viewer_key == viewer_key
                    && v.file == file
                    && v.pin == pin_stamp
                    && reasonable_expiry(now, v.expires_at_unix)
            }) {
                Some(cached) => cached,
                None => {
                    let credential = Credential::load_locked(&pin, &id, &viewer_key, now)?;
                    CredentialDisplay {
                        viewer_key: viewer_key.clone(),
                        file,
                        pin: pin_stamp,
                        view_only: credential.view_only,
                        expires_at_unix: credential.expires_at_unix,
                    }
                }
            };
            let item = SavedDevice {
                id,
                peer_id: peer.peer_id.clone(),
                peer_name: peer.host_name.clone(),
                view_only: display.view_only,
                expires_at_unix: display.expires_at_unix,
            };
            store.displayed.insert(pin, display);
            Some(item)
        })
        .collect()
}

pub(crate) fn remove_for_pin(pin: &Path) -> R<bool> {
    let mut store = VIEWER_STORE.lock().map_err(|_| UNAVAILABLE)?;
    store.pending.remove(pin);
    store.displayed.remove(pin);
    match fs::remove_file(pin.with_extension("remember")) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(UNAVAILABLE.into()),
    }
}

#[tauri::command]
pub(crate) async fn forget_device(app: AppHandle, window: WebviewWindow, id: String) -> R<bool> {
    crate::transport::blocking(move || {
        main_only(&window)?;
        if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(UNAVAILABLE.into());
        }
        cancel_enrollment(&app.state::<AppState>(), &id)?;
        remove_for_pin(&storage::directory(&app)?.join(format!("peer-{id}.sha256")))
    })
    .await
}

// A deferred consent has no staging file until Windows sign-in. Forgetting
// the previous grant must also retire that in-memory consent.
fn cancel_enrollment(state: &AppState, host_key: &str) -> R<()> {
    for session in state.lock()?.viewers.values_mut() {
        if session
            .peer
            .as_ref()
            .is_some_and(|peer| storage::key(&peer.tailnet_name, &peer.peer_id) == host_key)
        {
            session.remember.cancel_offer();
        }
    }
    Ok(())
}

pub(crate) fn proof(
    pin: &Path,
    peer: &VerifiedPeer,
    local_id: Option<&str>,
    fingerprint: &str,
    view_only: bool,
    now: u64,
) -> R<(Zeroizing<String>, bool)> {
    let host_key = storage::key(&peer.tailnet_name, &peer.peer_id);
    let viewer_key = storage::key(&peer.tailnet_name, local_id.ok_or(REAUTHENTICATE)?);
    let mut credential = Credential::load(pin, &host_key, &viewer_key, now)
        .filter(|v| v.fingerprint == fingerprint && (!v.view_only || view_only))
        .ok_or(REAUTHENTICATE)?;
    Ok((
        Zeroizing::new(std::mem::take(&mut credential.proof)),
        credential.view_only,
    ))
}

struct ViewerTarget {
    host_key: String,
    viewer_key: String,
    fingerprint: String,
    view_only: bool,
}

struct ViewerOffer {
    target: ViewerTarget,
    host_until: u64,
    expires_at_unix: u64,
}

// The launcher can consent either before or after the first desktop packet.
// A one-shot reply also covers an unlock that beats the IPC call.
struct DeferredViewerOffer {
    target: ViewerTarget,
    deadline: tokio::time::Instant,
    unlocked: Option<oneshot::Receiver<bool>>,
}

struct UnlockNotice {
    saw_winlogon: bool,
    ack_epoch: Option<u64>,
    reply: oneshot::Sender<bool>,
}

#[derive(Default)]
pub(crate) struct ViewerAccess {
    pub view_only: bool,
    cancelled: bool,
    offer: Option<ViewerOffer>,
    deferred: Option<DeferredViewerOffer>,
    unlock: Option<UnlockNotice>,
    pending: Option<PendingConsent>,
}

#[derive(Clone, Copy)]
enum ConsentProgress {
    Queued(Instant),
    Checking(Instant),
    Sent(Instant),
    Complete(Option<u64>),
}

struct PendingConsent {
    reply: watch::Sender<ConsentProgress>,
    sender: mpsc::Sender<WireMessage>,
    digest: [u8; 32],
    pin: PathBuf,
    staging: PathBuf,
    view_only: bool,
}

impl PendingConsent {
    fn current(&self, view_only: bool, deadline: Instant) -> bool {
        self.view_only == view_only
            && !self.reply.is_closed()
            && VIEWER_STORE
                .lock()
                .is_ok_and(|store| store.pending.get(&self.pin) == Some(&self.staging))
            && Instant::now() < deadline
    }

    fn begin_check(&self, view_only: bool) -> Option<Instant> {
        let ConsentProgress::Queued(deadline) = *self.reply.borrow() else {
            return None;
        };
        if !self.current(view_only, deadline) {
            return None;
        }
        let until = Instant::now() + CONSENT_CHECK_WAIT;
        self.reply.send(ConsentProgress::Checking(until)).ok()?;
        Some(until)
    }

    fn dispatch(&self, view_only: bool) -> bool {
        let ConsentProgress::Checking(until) = *self.reply.borrow() else {
            return false;
        };
        self.current(view_only, until)
            && self
                .reply
                .send(ConsentProgress::Sent(Instant::now() + CONSENT_REPLY_WAIT))
                .is_ok()
    }
}

async fn consent_result(mut progress: watch::Receiver<ConsentProgress>) -> Option<u64> {
    loop {
        let deadline = match *progress.borrow_and_update() {
            ConsentProgress::Queued(end)
            | ConsentProgress::Checking(end)
            | ConsentProgress::Sent(end) => end,
            ConsentProgress::Complete(expires) => return expires,
        };
        timeout_at(deadline, progress.changed()).await.ok()?.ok()?;
    }
}

// A clipboard or file message ahead of consent can outlive the waiting UI.
// Only a live staging file starts verification. Bound the lookup outside the
// state lock and check the same request again before rotating the host grant.
pub(crate) async fn dispatch<F: Future<Output = R<()>>>(
    state: &AppState,
    id: &str,
    digest: &[u8; 32],
    verify: impl FnOnce(VerifiedPeer) -> F,
) -> R<bool> {
    let (peer, until, transport) = {
        let mut inner = state.lock()?;
        let session = inner.viewers.get_mut(id).ok_or(UNAVAILABLE)?;
        let Some(pending) = session
            .remember
            .pending
            .as_ref()
            .filter(|p| &p.digest == digest)
        else {
            return Ok(false);
        };
        let until = if eligible(session)
            && !session.info.privacy_paused
            && same_transport(session, &pending.sender)
        {
            pending.begin_check(session.info.view_only)
        } else {
            None
        };
        let Some(until) = until else {
            session.remember.pending = None;
            return Ok(false);
        };
        (
            session.peer.clone().ok_or("Missing peer")?,
            until,
            pending.sender.downgrade(),
        )
    };
    let checked = timeout_at(until, verify(peer)).await;
    let mut inner = state.lock()?;
    let (Some(session), Some(transport)) = (inner.viewers.get_mut(id), transport.upgrade()) else {
        return Ok(false);
    };
    let active = same_transport(session, &transport);
    // Only advance or retire this offer. The launcher may have stopped waiting
    // or replaced it while the peer lookup was in progress.
    if let Some(pending) = session.remember.pending.as_ref().filter(|p| {
        &p.digest == digest
            && p.sender.same_channel(&transport)
            && matches!(*p.reply.borrow(), ConsentProgress::Checking(end) if end == until)
    }) {
        if active
            && matches!(checked, Ok(Ok(())))
            && eligible(session)
            && !session.info.privacy_paused
            && pending.dispatch(session.info.view_only)
        {
            return Ok(true);
        }
        session.remember.pending = None;
    }
    // A verification refusal belongs to the transport, not the consent waiter.
    // Neither an elapsed timer nor a result from a previous connection is one.
    match checked {
        Ok(Err(error)) if active => Err(error),
        _ => Ok(false),
    }
}

impl ViewerAccess {
    pub(crate) fn set_offer(
        &mut self,
        mode: AuthMode,
        peer: &VerifiedPeer,
        local_id: Option<&str>,
        fingerprint: &str,
        host_until: Option<u64>,
        view_only: bool,
    ) {
        let Some(local) = local_id else { return };
        if !matches!(
            mode,
            AuthMode::UnattendedPin | AuthMode::TotpOnly | AuthMode::HostApprovalPopup
        ) {
            return;
        }
        let target = ViewerTarget {
            host_key: storage::key(&peer.tailnet_name, &peer.peer_id),
            viewer_key: storage::key(&peer.tailnet_name, local),
            fingerprint: fingerprint.to_owned(),
            view_only,
        };
        if let Some(host_until) = host_until {
            let Some(expires_at_unix) = now_unix()
                .ok()
                .and_then(|now| offer_deadline(now, host_until))
            else {
                return;
            };
            self.view_only |= mode == AuthMode::HostApprovalPopup && view_only;
            self.offer = Some(ViewerOffer {
                target,
                host_until,
                expires_at_unix,
            });
        } else if mode != AuthMode::HostApprovalPopup {
            let (reply, unlocked) = oneshot::channel();
            self.unlock = Some(UnlockNotice {
                saw_winlogon: false,
                ack_epoch: None,
                reply,
            });
            self.deferred = Some(DeferredViewerOffer {
                target,
                deadline: tokio::time::Instant::now() + WINDOWS_SIGN_IN_WAIT,
                unlocked: Some(unlocked),
            });
        }
    }

    // HelloAck always says Default. Only the first real desktop can establish
    // a Winlogon origin. A later lock cannot turn a denied PIN offer into one.
    pub(crate) fn observe_desktop(&mut self, desktop: DesktopKind) {
        let Some(notice) = &mut self.unlock else {
            return;
        };
        notice.ack_epoch = None;
        if notice.saw_winlogon {
            return;
        }
        if desktop == DesktopKind::Winlogon {
            notice.saw_winlogon = true;
        } else if let Some(notice) = self.unlock.take() {
            self.deferred = None;
            let _ = notice.reply.send(false);
        }
    }

    pub(crate) fn has_offer(&self) -> bool {
        self.offer.is_some()
    }

    pub(crate) fn complete(&mut self, expires_at_unix: Option<u64>) {
        if let Some(pending) = self.pending.take() {
            let progress = *pending.reply.borrow();
            if matches!(progress, ConsentProgress::Sent(end) if Instant::now() < end) {
                let _ = pending
                    .reply
                    .send(ConsentProgress::Complete(expires_at_unix));
            }
        }
    }

    pub(crate) fn cancel_offer(&mut self) {
        self.cancelled = true;
        self.offer = None;
        self.deferred = None;
        self.unlock = None;
        self.pending = None;
    }
}

// Queue AckState first. The service rejects (and consumes) consent while
// held, including the interval between DesktopStateChanged and its barrier.
pub(crate) fn after_desktop_ack(session: &mut Session) {
    if eligible(session) {
        if let Some(notice) = &mut session.remember.unlock {
            notice.ack_epoch = Some(session.display_epoch);
        }
        resume_enrollment(session);
    }
}

// The privacy extension can resume sharing without another desktop barrier.
pub(crate) fn resume_enrollment(session: &mut Session) {
    if eligible(session) && !session.info.privacy_paused {
        if let Some(notice) = session
            .remember
            .unlock
            .take_if(|n| n.saw_winlogon && n.ack_epoch == Some(session.display_epoch))
        {
            let _ = notice.reply.send(true);
        }
    }
}

fn eligible(session: &Session) -> bool {
    session.info.state == "connected"
        && !session.remember.cancelled
        && session.info.active_desktop == DesktopKind::Default
        && !session.desktop_held.get()
        && !session.info.uipi_blocked
        && session
            .info
            .capabilities
            .iter()
            .any(|ext| ext == EXT_REMEMBER_DEVICE)
}

#[tauri::command]
pub(crate) fn get_device_access(
    state: State<'_, AppState>,
    window: WebviewWindow,
    session_id: String,
) -> R<Option<u64>> {
    main_only(&window)?;
    let inner = state.lock()?;
    let session = inner.viewer(&session_id)?;
    Ok(session
        .remember
        .offer
        .as_ref()
        .filter(|_| eligible(session))
        .map(|a| a.expires_at_unix))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum RememberResult {
    PendingUnlock,
    #[serde(untagged)]
    ExpiresAt(u64),
}

#[tauri::command]
pub(crate) async fn remember_device(
    app: AppHandle,
    state: State<'_, AppState>,
    window: WebviewWindow,
    session_id: String,
    remember: bool,
) -> R<Option<RememberResult>> {
    main_only(&window)?;
    let (offer, sender) = {
        let mut inner = state.lock()?;
        let session = inner.viewers.get_mut(&session_id).ok_or(UNAVAILABLE)?;
        if !remember {
            session.remember.cancel_offer();
            return Ok(None);
        }
        let sender = session.sender.clone().ok_or(UNAVAILABLE)?;
        if let Some(offer) = session.remember.offer.take() {
            if !eligible(session) || offer.target.view_only != session.info.view_only {
                return Err(UNAVAILABLE.into());
            }
            (offer, sender)
        } else {
            let Some((deadline, unlocked)) = arm_deferred(session) else {
                return Ok(None);
            };
            let state = state.inner().clone();
            let peer_id = session.info.peer_id.clone();
            tauri::async_runtime::spawn(async move {
                let handle = app.clone();
                if let Ok(expires) = enroll_after_sign_in(
                    &state,
                    &session_id,
                    &sender,
                    deadline,
                    unlocked,
                    move || storage::directory(&handle),
                )
                .await
                {
                    let _ = app.emit_to(
                        "main",
                        "tailnet://device-remembered",
                        serde_json::json!({
                            "sessionId": session_id, "peerId": peer_id, "expiresAtUnix": expires
                        }),
                    );
                }
            });
            return Ok(Some(RememberResult::PendingUnlock));
        }
    };
    exchange(&state, &session_id, &sender, offer, false, move || {
        storage::directory(&app)
    })
    .await
    .map(|expires| Some(RememberResult::ExpiresAt(expires)))
}

fn arm_deferred(session: &mut Session) -> Option<(tokio::time::Instant, oneshot::Receiver<bool>)> {
    let offer = session.remember.deferred.as_mut()?;
    if session.info.state != "connected"
        || session.info.view_only != offer.target.view_only
        || ![EXT_REMEMBER_DEVICE, EXT_DESKTOP_STATE]
            .into_iter()
            .all(|name| session.info.capabilities.iter().any(|ext| ext == name))
    {
        session.remember.cancel_offer();
        return None;
    }
    Some((offer.deadline, offer.unlocked.take()?))
}

fn same_transport(session: &Session, sender: &mpsc::Sender<WireMessage>) -> bool {
    session.info.state == "connected"
        && session
            .sender
            .as_ref()
            .is_some_and(|tx| tx.same_channel(sender))
}

// Only a live request can notify the launcher. Denial or timeout on that
// transport returns None. A cancellation, disconnect or resume ends silently.
async fn enroll_after_sign_in(
    state: &AppState,
    session_id: &str,
    sender: &mpsc::Sender<WireMessage>,
    deadline: tokio::time::Instant,
    mut unlocked: oneshot::Receiver<bool>,
    directory: impl FnOnce() -> R<PathBuf> + Send + 'static,
) -> R<Option<u64>> {
    // A service host announces its desktop right after AuthResponse. Other
    // hosts may send only changes. Never wait 15 minutes for a silent host or
    // interpret a later lock as the origin of this PIN authentication.
    let first = deadline.min(tokio::time::Instant::now() + INITIAL_DESKTOP_WAIT);
    let mut outcome = timeout_at(first, &mut unlocked).await;
    if outcome.is_err() && first < deadline {
        let awaiting_initial = {
            let inner = state.lock()?;
            let session = inner.viewer(session_id)?;
            if !same_transport(session, sender) || session.remember.cancelled {
                return Err(UNAVAILABLE.into());
            }
            session
                .remember
                .unlock
                .as_ref()
                .is_some_and(|n| !n.saw_winlogon)
        };
        // When the sender has already been taken, the result may have arrived
        // between the timeout and the session lock. Read it from the channel.
        if !awaiting_initial {
            outcome = timeout_at(deadline, unlocked).await;
        }
    }
    let ready = match outcome {
        Ok(Ok(ready)) => ready,
        Ok(Err(_)) => return Err(UNAVAILABLE.into()),
        Err(_) => false,
    };
    let expires = if let Some(offer) = take_unlocked(state, session_id, sender, ready) {
        exchange(state, session_id, sender, offer, true, directory)
            .await
            .ok()
    } else {
        None
    };
    let inner = state.lock()?;
    let session = inner.viewer(session_id)?;
    if session.remember.cancelled || !same_transport(session, sender) {
        return Err(UNAVAILABLE.into());
    }
    Ok(expires)
}

fn take_unlocked(
    state: &AppState,
    id: &str,
    sender: &mpsc::Sender<WireMessage>,
    ready: bool,
) -> Option<ViewerOffer> {
    let mut inner = state.lock().ok()?;
    let session = inner.viewers.get_mut(id)?;
    if !same_transport(session, sender) {
        return None;
    }
    let offer = session.remember.deferred.take()?;
    session.remember.unlock = None;
    if !ready
        || tokio::time::Instant::now() > offer.deadline
        || !eligible(session)
        || session.info.privacy_paused
        || session.info.view_only != offer.target.view_only
    {
        return None;
    }
    let provisional = now_unix().ok()?.checked_add(DEVICE_GRANT_TTL_SECS)?;
    Some(ViewerOffer {
        target: offer.target,
        host_until: provisional,
        expires_at_unix: provisional,
    })
}

async fn exchange(
    state: &AppState,
    session_id: &str,
    sender: &mpsc::Sender<WireMessage>,
    offer: ViewerOffer,
    deferred: bool,
    directory: impl FnOnce() -> R<PathBuf> + Send + 'static,
) -> R<u64> {
    // DPAPI and disk operations must finish before the host can replace a
    // grant. Do not hold the session lock while doing blocking I/O.
    let (prepared, digest) = crate::transport::blocking(move || {
        let dir = directory().map_err(|_| UNAVAILABLE)?;
        let host_until = offer.host_until;
        let credential = Credential::generate(offer)?;
        let prepared = credential.prepare(&dir, host_until, now_unix()?)?;
        Ok((prepared, device_digest(&credential.proof)))
    })
    .await?;
    let current = |session: &Session| {
        eligible(session)
            && same_transport(session, sender)
            && session.info.view_only == prepared.view_only
            && (!deferred || !session.info.privacy_paused)
    };
    let receiver = {
        let mut inner = state.lock()?;
        let session = inner.viewers.get_mut(session_id).ok_or(UNAVAILABLE)?;
        if !current(session)
            || !reasonable_expiry(now_unix()?, prepared.expires_at_unix)
            || VIEWER_STORE
                .lock()
                .map_err(|_| UNAVAILABLE)?
                .pending
                .get(&prepared.pin)
                != Some(&prepared.pending)
        {
            return Err(UNAVAILABLE.into());
        }
        let (reply, receiver) =
            watch::channel(ConsentProgress::Queued(Instant::now() + CONSENT_WAIT));
        sender
            .try_send(WireMessage::RememberDevice { digest })
            .map_err(|_| UNAVAILABLE)?;
        session.remember.pending = Some(PendingConsent {
            reply,
            sender: sender.clone(),
            pin: prepared.pin.clone(),
            staging: prepared.pending.clone(),
            digest,
            view_only: prepared.view_only,
        });
        receiver
    };
    let result = consent_result(receiver).await;
    let expires = {
        let mut inner = state.lock()?;
        let session = inner.viewers.get_mut(session_id).ok_or(UNAVAILABLE)?;
        session
            .remember
            .pending
            .take_if(|p| p.staging == prepared.pending);
        let Some(expires) = result else {
            return Err(UNAVAILABLE.into());
        };
        // A deferred deadline is new here, so the host's clock may be a little ahead.
        let expires = if deferred {
            offer_deadline(now_unix()?, expires)
        } else {
            Some(expires).filter(|&end| end == prepared.host_until)
        };
        let Some(expires) = expires.filter(|_| current(session)) else {
            return Err(UNAVAILABLE.into());
        };
        session.remember.view_only |= prepared.view_only;
        expires
    };
    crate::transport::blocking(move || {
        if deferred {
            prepared.commit_deferred(Some(expires), now_unix()?)
        } else {
            prepared.commit(Some(expires), now_unix()?)
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tailnet_desk_service::DeviceAttempt;
    use tailnet_desk_tailnet::{ConnectionKind, PeerSummary};
    use tokio::time::timeout;

    fn test_peer() -> VerifiedPeer {
        VerifiedPeer {
            peer_id: "host".into(),
            tailnet_name: "example.test".into(),
            tags: vec![],
            tags_verified: true,
            tailscale_ip: "100.64.1.2".parse().unwrap(),
            host_name: "Example".into(),
            dns_name: "host.example.ts.net".into(),
            verified_at_unix: now_unix().unwrap(),
            ttl_secs: 300,
        }
    }

    fn test_status() -> TailnetStatus {
        let p = test_peer();
        TailnetStatus {
            installed: true,
            running: true,
            tag_dns_suffix: Some(p.tag_dns_suffix().into()),
            tailnet_name: Some(p.tailnet_name),
            self_ip: Some("100.64.1.1".into()),
            self_peer_id: Some("viewer".into()),
            self_host_name: Some("Viewer".into()),
            peers: vec![PeerSummary {
                peer_id: p.peer_id,
                tags: p.tags,
                tags_verified: p.tags_verified,
                host_name: p.host_name,
                dns_name: p.dns_name,
                tailscale_ip: p.tailscale_ip.to_string(),
                os: "Windows".into(),
                online: true,
                connection_kind: ConnectionKind::Direct,
                latency_ms: None,
                unattended_ready: false,
                screen_locked: false,
                key_expiry_unix: None,
                key_expires_in_secs: None,
                key_expired: false,
            }],
            warning: None,
        }
    }

    struct TestStore {
        dir: PathBuf,
        pin: PathBuf,
        record: PathBuf,
        now: u64,
        end: u64,
    }

    impl TestStore {
        fn new() -> Self {
            let dir = std::env::temp_dir()
                .join(format!("tnd-remember-ui-{:032x}", rand::random::<u128>()));
            fs::create_dir(&dir).unwrap();
            let pin = storage::pin_path(&dir, &test_peer());
            fs::write(&pin, "e".repeat(64)).unwrap();
            let record = pin.with_extension("remember");
            let now = now_unix().unwrap();
            Self {
                dir,
                pin,
                record,
                now,
                end: now + DEVICE_GRANT_TTL_SECS,
            }
        }

        fn credential(&self) -> Credential {
            let peer = test_peer();
            Credential::generate(ViewerOffer {
                target: ViewerTarget {
                    host_key: storage::key(&peer.tailnet_name, &peer.peer_id),
                    viewer_key: storage::key(&peer.tailnet_name, "viewer"),
                    fingerprint: "e".repeat(64),
                    view_only: true,
                },
                expires_at_unix: self.end,
                host_until: self.end,
            })
            .unwrap()
        }

        fn stage(&self) -> R<PreparedCredential> {
            self.credential().prepare(&self.dir, self.end, self.now)
        }

        fn publish(&self) -> Vec<u8> {
            self.stage()
                .unwrap()
                .commit(Some(self.end), self.now)
                .unwrap();
            fs::read(&self.record).unwrap()
        }
    }

    impl Drop for TestStore {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn pin_session(mode: AuthMode) -> Session {
        let mut s = crate::transport::test_session();
        s.peer = Some(test_peer());
        s.info.capabilities.push(EXT_REMEMBER_DEVICE.into());
        s.remember.set_offer(
            mode,
            &test_peer(),
            Some("viewer"),
            &"e".repeat(64),
            None,
            false,
        );
        s
    }

    fn desktop(s: &mut Session, kind: DesktopKind) {
        s.viewer_desktop(kind, true, false);
        s.remember.observe_desktop(kind);
    }

    #[test]
    fn deferred_consent_requires_pin_extensions_and_an_actual_winlogon_origin() {
        assert_eq!(
            serde_json::to_string(&RememberResult::PendingUnlock).unwrap(),
            "\"pendingUnlock\""
        );
        assert_eq!(
            serde_json::to_string(&RememberResult::ExpiresAt(123)).unwrap(),
            "123"
        );
        for mode in [
            AuthMode::HostApprovalPopup,
            AuthMode::SessionResume,
            AuthMode::RememberedDevice,
        ] {
            let mut s = pin_session(mode);
            assert!(arm_deferred(&mut s).is_none());
        }
        for missing in [EXT_REMEMBER_DEVICE, EXT_DESKTOP_STATE] {
            let mut s = pin_session(AuthMode::UnattendedPin);
            s.info.capabilities.retain(|cap| cap != missing);
            assert!(arm_deferred(&mut s).is_none());
        }
        let mut s = pin_session(AuthMode::UnattendedPin);
        desktop(&mut s, DesktopKind::Default);
        desktop(&mut s, DesktopKind::Winlogon);
        assert!(arm_deferred(&mut s).is_none());

        // Consent can beat the first real packet. A placeholder Default or
        // stray barrier cannot unlock a policy-disabled host.
        let mut s = pin_session(AuthMode::UnattendedPin);
        assert!(!s.remember.has_offer());
        let (_, mut result) = arm_deferred(&mut s).unwrap();
        after_desktop_ack(&mut s);
        assert!(matches!(
            result.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        desktop(&mut s, DesktopKind::Default);
        assert!(!result.try_recv().unwrap());
        assert!(arm_deferred(&mut s).is_none());
    }

    #[test]
    fn deferred_consent_waits_for_default_ack_without_hold_or_uipi_and_only_once() {
        let mut s = pin_session(AuthMode::UnattendedPin);
        let (_, mut result) = arm_deferred(&mut s).unwrap();
        assert!(arm_deferred(&mut s).is_none());
        desktop(&mut s, DesktopKind::Winlogon);
        after_desktop_ack(&mut s);
        desktop(&mut s, DesktopKind::Default);
        assert!(matches!(
            result.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        s.desktop_held.set(true);
        after_desktop_ack(&mut s);
        s.desktop_held.set(false);
        s.info.uipi_blocked = true;
        after_desktop_ack(&mut s);
        s.info.uipi_blocked = false;
        s.info.privacy_paused = true;
        after_desktop_ack(&mut s);
        assert!(matches!(
            result.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        s.info.privacy_paused = false;
        resume_enrollment(&mut s);
        assert!(result.try_recv().unwrap());
        after_desktop_ack(&mut s);
        assert!(s.remember.unlock.is_none() && arm_deferred(&mut s).is_none());

        // Fast sign-in can complete while the IPC request is still in flight.
        let mut s = pin_session(AuthMode::UnattendedPin);
        desktop(&mut s, DesktopKind::Winlogon);
        desktop(&mut s, DesktopKind::Default);
        s.info.privacy_paused = true;
        after_desktop_ack(&mut s);
        s.display_epoch += 1;
        s.info.privacy_paused = false;
        resume_enrollment(&mut s);
        assert!(s.remember.unlock.is_some());
        after_desktop_ack(&mut s);
        assert!(arm_deferred(&mut s).unwrap().1.try_recv().unwrap());
    }

    #[test]
    fn forgetting_a_previous_grant_cancels_only_the_matching_deferred_consent() {
        let state = AppState::default();
        let mut s = pin_session(AuthMode::UnattendedPin);
        desktop(&mut s, DesktopKind::Winlogon);
        let (_, mut result) = arm_deferred(&mut s).unwrap();
        state.lock().unwrap().viewers.insert("viewer".into(), s);
        cancel_enrollment(&state, &storage::key("other.test", "host")).unwrap();
        assert!(matches!(
            result.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        cancel_enrollment(&state, &storage::key("example.test", "host")).unwrap();
        assert!(matches!(
            result.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        let mut inner = state.lock().unwrap();
        let s = inner.session("viewer").unwrap();
        desktop(s, DesktopKind::Default);
        after_desktop_ack(s);
        assert!(arm_deferred(s).is_none() && !eligible(s));
    }

    #[tokio::test]
    async fn deferred_cancel_disconnect_and_resume_before_sign_in_leave_no_staging() {
        let store = TestStore::new();
        for attempt in [None, Some(0), Some(1)] {
            let state = AppState::default();
            let (tx, mut rx) = mpsc::channel(2);
            let mut s = pin_session(AuthMode::UnattendedPin);
            s.sender = Some(tx.clone());
            desktop(&mut s, DesktopKind::Winlogon);
            let (deadline, unlocked) = arm_deferred(&mut s).unwrap();
            state.lock().unwrap().viewers.insert("viewer".into(), s);
            let request = enroll_after_sign_in(&state, "viewer", &tx, deadline, unlocked, || {
                panic!("no DPAPI staging before sign-in")
            });
            tokio::pin!(request);
            tokio::select! {
                biased;
                _ = &mut request => panic!("must wait for sign-in"),
                _ = tokio::task::yield_now() => {}
            }
            {
                let mut inner = state.lock().unwrap();
                let s = inner.session("viewer").unwrap();
                if let Some(attempt) = attempt {
                    s.suspend_viewer(attempt);
                } else {
                    s.remember.cancel_offer();
                }
                desktop(s, DesktopKind::Default);
                after_desktop_ack(s);
                assert!(s.remember.deferred.is_none() && s.remember.pending.is_none());
            }
            assert!(timeout(Duration::from_secs(1), request)
                .await
                .unwrap()
                .is_err());
            assert!(rx.try_recv().is_err());
            assert!(!VIEWER_STORE
                .lock()
                .unwrap()
                .pending
                .contains_key(&store.pin));
            assert_eq!(fs::read_dir(&store.dir).unwrap().count(), 1);
        }
    }

    #[tokio::test]
    async fn only_an_observed_winlogon_may_outlast_the_initial_desktop_wait() {
        let state = AppState::default();
        let (tx, mut rx) = mpsc::channel(2);
        let arm = |id: &str, winlogon: bool| {
            let mut s = pin_session(AuthMode::UnattendedPin);
            s.info.session_id = id.to_owned();
            s.sender = Some(tx.clone());
            if winlogon {
                desktop(&mut s, DesktopKind::Winlogon);
            }
            let request = arm_deferred(&mut s).unwrap();
            state.lock().unwrap().viewers.insert(id.into(), s);
            request
        };
        let (end, notice) = arm("silent", false);
        let silent = enroll_after_sign_in(&state, "silent", &tx, end, notice, || {
            panic!("a silent peer cannot enroll")
        });
        let (end, notice) = arm("locked", true);
        let locked = enroll_after_sign_in(&state, "locked", &tx, end, notice, || {
            panic!("a locked desktop cannot enroll")
        });
        tokio::pin!(locked);
        tokio::select! {
            biased;
            _ = &mut locked => panic!("must still be waiting for Windows sign-in"),
            result = timeout(Duration::from_secs(5), silent) => {
                assert_eq!(result.unwrap().unwrap(), None);
            }
        }
        {
            let mut inner = state.lock().unwrap();
            let s = inner.session("silent").unwrap();
            desktop(s, DesktopKind::Winlogon);
            desktop(s, DesktopKind::Default);
            after_desktop_ack(s);
            assert!(s.remember.deferred.is_none() && s.remember.unlock.is_none());
            let s = inner.session("locked").unwrap();
            assert!(s.remember.deferred.is_some());
            s.remember.cancel_offer();
        }
        assert!(locked.await.is_err());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn expired_winlogon_wait_cannot_enroll_on_a_late_desktop_ack() {
        let state = AppState::default();
        let (tx, mut rx) = mpsc::channel(2);
        let mut s = pin_session(AuthMode::UnattendedPin);
        s.sender = Some(tx.clone());
        desktop(&mut s, DesktopKind::Winlogon);
        s.remember.deferred.as_mut().unwrap().deadline = tokio::time::Instant::now();
        let (deadline, unlocked) = arm_deferred(&mut s).unwrap();
        state.lock().unwrap().viewers.insert("viewer".into(), s);
        let expired = enroll_after_sign_in(&state, "viewer", &tx, deadline, unlocked, || {
            panic!("expired request must not touch the store")
        })
        .await;
        assert_eq!(expired.unwrap(), None);
        let mut inner = state.lock().unwrap();
        let s = inner.session("viewer").unwrap();
        desktop(s, DesktopKind::Default);
        after_desktop_ack(s);
        assert!(arm_deferred(s).is_none() && s.remember.unlock.is_none());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn deferred_exchange_commits_only_confirmed_expiry_and_cleans_up_every_response() {
        let store = TestStore::new();
        let original = store.publish();
        for accepted in [
            None,
            Some(store.now),
            Some(store.end + 600),
            Some(store.end + 30),
            Some(store.end - 5),
        ] {
            let state = AppState::default();
            let (tx, mut rx) = mpsc::channel(2);
            let mut s = pin_session(AuthMode::UnattendedPin);
            s.sender = Some(tx.clone());
            desktop(&mut s, DesktopKind::Winlogon);
            let (deadline, unlocked) = arm_deferred(&mut s).unwrap();
            desktop(&mut s, DesktopKind::Default);
            tx.try_send(WireMessage::AckState { epoch: 2 }).unwrap();
            after_desktop_ack(&mut s);
            state.lock().unwrap().viewers.insert("viewer".into(), s);
            let dir = store.dir.clone();
            let request =
                enroll_after_sign_in(&state, "viewer", &tx, deadline, unlocked, move || Ok(dir));
            let peer = async {
                assert!(matches!(
                    rx.recv().await,
                    Some(WireMessage::AckState { epoch: 2 })
                ));
                let Some(WireMessage::RememberDevice { digest }) = rx.recv().await else {
                    panic!("expected consent");
                };
                assert_eq!(fs::read(&store.record).unwrap(), original);
                assert!(dispatch(&state, "viewer", &digest, |_| async { Ok(()) })
                    .await
                    .unwrap());
                let mut inner = state.lock().unwrap();
                let session = inner.session("viewer").unwrap();
                session.remember.complete(accepted);
                digest
            };
            let (result, digest) = timeout(Duration::from_secs(10), async {
                tokio::join!(request, peer)
            })
            .await
            .unwrap();
            assert!(take_unlocked(&state, "viewer", &tx, true).is_none());
            assert!(rx.try_recv().is_err());
            assert!(state
                .lock()
                .unwrap()
                .viewer("viewer")
                .unwrap()
                .remember
                .pending
                .is_none());
            assert!(!VIEWER_STORE
                .lock()
                .unwrap()
                .pending
                .contains_key(&store.pin));
            assert_eq!(fs::read_dir(&store.dir).unwrap().count(), 2);
            if accepted == Some(store.end + 30) {
                // The host's clock is ahead. The grant is kept, but no longer than
                // 24 hours by the clock of this PC.
                let until = result.unwrap().unwrap();
                assert!((store.end..store.end + 30).contains(&until));
                fs::write(&store.record, &original).unwrap();
            } else if accepted == Some(store.end - 5) {
                assert_eq!(result.unwrap(), Some(store.end - 5));
                let (secret, restricted) = proof(
                    &store.pin,
                    &test_peer(),
                    Some("viewer"),
                    &"e".repeat(64),
                    false,
                    store.now,
                )
                .unwrap();
                assert!(!restricted);
                assert_eq!(device_digest(&secret), digest);
                assert_eq!(
                    saved_devices(&store.dir, &test_status(), store.now)[0].expires_at_unix,
                    store.end - 5
                );
            } else {
                assert_eq!(result.unwrap(), None);
                assert_eq!(fs::read(&store.record).unwrap(), original);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn peer_tag_policy_slow_consent_checks_do_not_lose_a_replacement_grant() {
        for delay in [None, Some(CONSENT_REPLY_WAIT), Some(BACKGROUND_CLI_TIMEOUT)] {
            let store = TestStore::new();
            let original = store.publish();
            let state = AppState::default();
            let (tx, mut rx) = mpsc::channel(2);
            let mut session = pin_session(AuthMode::UnattendedPin);
            session.sender = Some(tx.clone());
            desktop(&mut session, DesktopKind::Winlogon);
            let (deadline, unlocked) = arm_deferred(&mut session).unwrap();
            desktop(&mut session, DesktopKind::Default);
            after_desktop_ack(&mut session);
            state
                .lock()
                .unwrap()
                .viewers
                .insert("viewer".into(), session);
            let dir = store.dir.clone();
            let request =
                enroll_after_sign_in(&state, "viewer", &tx, deadline, unlocked, move || Ok(dir));
            let peer = async {
                let Some(WireMessage::RememberDevice { digest }) = rx.recv().await else {
                    panic!("expected consent");
                };
                let mut stale = digest;
                stale[0] ^= 1;
                assert!(!dispatch(&state, "viewer", &stale, |_| async {
                    panic!("stale message")
                })
                .await
                .unwrap());
                let sent = dispatch(&state, "viewer", &digest, |_| async move {
                    if delay.is_none() {
                        std::future::pending::<()>().await;
                    }
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    Ok(())
                })
                .await
                .unwrap();
                assert_eq!(sent, delay.is_some());
                if let Some(wait) = delay {
                    tokio::time::sleep(wait).await;
                }
                assert_eq!(fs::read(&store.record).unwrap(), original);
                let mut inner = state.lock().unwrap();
                inner
                    .session("viewer")
                    .unwrap()
                    .remember
                    .complete(Some(store.end));
                digest
            };
            let (reply, digest) = tokio::join!(request, peer);
            if delay == Some(BACKGROUND_CLI_TIMEOUT) {
                assert_eq!(reply.unwrap(), Some(store.end));
                let (secret, _) = proof(
                    &store.pin,
                    &test_peer(),
                    Some("viewer"),
                    &"e".repeat(64),
                    false,
                    store.now,
                )
                .unwrap();
                assert_eq!(device_digest(&secret), digest);
            } else {
                assert_eq!(reply.unwrap(), None);
                assert_eq!(fs::read(&store.record).unwrap(), original);
            }
        }
    }

    #[tokio::test]
    async fn cancelled_inflight_deferred_exchange_leaves_previous_file_and_no_pending_secret() {
        let store = TestStore::new();
        let original = store.publish();
        for (disconnect, replaced) in [(false, false), (false, true), (true, false)] {
            let state = AppState::default();
            let (tx, mut rx) = mpsc::channel(2);
            let mut s = pin_session(AuthMode::UnattendedPin);
            s.sender = Some(tx.clone());
            desktop(&mut s, DesktopKind::Winlogon);
            let (deadline, unlocked) = arm_deferred(&mut s).unwrap();
            desktop(&mut s, DesktopKind::Default);
            after_desktop_ack(&mut s);
            state.lock().unwrap().viewers.insert("viewer".into(), s);
            let dir = store.dir.clone();
            let request =
                enroll_after_sign_in(&state, "viewer", &tx, deadline, unlocked, move || Ok(dir));
            let interrupt = async {
                let Some(WireMessage::RememberDevice { digest }) = rx.recv().await else {
                    panic!("expected consent");
                };
                assert!(VIEWER_STORE
                    .lock()
                    .unwrap()
                    .pending
                    .contains_key(&store.pin));
                let sent = dispatch(&state, "viewer", &digest, |_| async {
                    if !disconnect {
                        let mut inner = state.lock().unwrap();
                        let session = inner.session("viewer").unwrap();
                        if replaced {
                            session.sender = Some(mpsc::channel(1).0);
                        } else {
                            session.remember.cancel_offer();
                        }
                    }
                    Ok(())
                })
                .await
                .unwrap();
                assert_eq!(sent, disconnect);
                let mut inner = state.lock().unwrap();
                let s = inner.session("viewer").unwrap();
                if disconnect {
                    s.suspend_viewer(1);
                }
                s.remember.complete(Some(store.end));
            };
            let (outcome, ()) = timeout(Duration::from_secs(10), async {
                tokio::join!(request, interrupt)
            })
            .await
            .unwrap();
            assert!(outcome.is_err());
            assert_eq!(fs::read(&store.record).unwrap(), original);
            assert_eq!(fs::read_dir(&store.dir).unwrap().count(), 2);
            assert!(!VIEWER_STORE
                .lock()
                .unwrap()
                .pending
                .contains_key(&store.pin));
        }
    }

    #[test]
    fn small_clock_skew_never_extends_either_deadline() {
        let store = TestStore::new();
        let now = store.now;
        let end = store.end;
        assert_eq!(offer_deadline(now, now), None);
        assert_eq!(offer_deadline(now, now - 1), None);
        assert_eq!(offer_deadline(now, end - 5), Some(end - 5));
        assert_eq!(offer_deadline(now, end), Some(end));
        assert_eq!(offer_deadline(now, end + 5), Some(end));
        assert_eq!(offer_deadline(now, end + CLOCK_SKEW_SECS), Some(end));
        assert_eq!(offer_deadline(now, end + CLOCK_SKEW_SECS + 1), None);
        assert_eq!(offer_deadline(u64::MAX - 1, u64::MAX), None);
        let host_until = end + 5;
        let value = store.credential();
        let stage = || value.prepare(&store.dir, host_until, now + 20).unwrap();
        assert!(stage().commit(Some(end), now + 21).is_err());
        assert!(!store.record.exists());
        assert_eq!(stage().commit(Some(host_until), now + 21).unwrap(), end);
        assert_eq!(
            saved_devices(&store.dir, &test_status(), end - 1)[0].expires_at_unix,
            end
        );
        assert!(saved_devices(&store.dir, &test_status(), end).is_empty());
        assert!(value.prepare(&store.dir, host_until, end).is_err());
    }

    #[test]
    fn destination_must_be_replaceable_before_sending_a_digest() {
        let store = TestStore::new();
        fs::create_dir(&store.record).unwrap();
        assert!(store.stage().is_err());
        fs::remove_dir(&store.record).unwrap();
        let original = store.publish();
        let locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&store.record)
            .unwrap();
        assert!(store.stage().is_err());
        drop(locked);
        fs::write(&store.pin, "f".repeat(64)).unwrap();
        assert!(store.stage().is_err());
        assert_eq!(fs::read(&store.record).unwrap(), original);
        assert_eq!(fs::read_dir(&store.dir).unwrap().count(), 2);
    }

    #[test]
    fn only_confirmed_grants_replace_previous_ciphertext() {
        let store = TestStore::new();
        let original = store.publish();
        let value = store.credential();
        let staged = value.prepare(&store.dir, store.end, store.now).unwrap();
        let pending_path = staged.pending.clone();
        let disk = fs::read(&pending_path).unwrap();
        assert!(!String::from_utf8_lossy(&disk).contains(&value.proof));
        assert_eq!(fs::read(&store.record).unwrap(), original);
        assert!(store.stage().is_err());
        drop(staged); // Dropped network response or timeout.
        assert!(!pending_path.exists());
        for (accepted, now) in [
            (None, store.now),
            (Some(store.end - 1), store.now),
            (Some(store.end), store.end),
        ] {
            let staged = store.stage().unwrap();
            let path = staged.pending.clone();
            assert!(staged.commit(accepted, now).is_err());
            assert!(!path.exists());
            assert_eq!(fs::read(&store.record).unwrap(), original);
        }
        let replacement = store.publish();
        assert_ne!(original, replacement);
        assert_eq!(fs::read_dir(&store.dir).unwrap().count(), 2);
    }

    #[test]
    fn stale_or_corrupted_staging_does_not_resurrect_forgotten_access() {
        let store = TestStore::new();
        let original = store.publish();
        let staged = store.stage().unwrap();
        fs::write(&staged.pending, b"modified").unwrap();
        assert!(staged.commit(Some(store.end), store.now).is_err());
        assert_eq!(fs::read(&store.record).unwrap(), original);

        let staged = store.stage().unwrap();
        fs::write(&store.pin, "f".repeat(64)).unwrap();
        assert!(staged.commit(Some(store.end), store.now).is_err());
        assert_eq!(fs::read(&store.record).unwrap(), original);
        fs::write(&store.pin, "e".repeat(64)).unwrap();

        let staged = store.stage().unwrap();
        fs::write(&store.record, b"newer").unwrap();
        assert!(staged.commit(Some(store.end), store.now).is_err());
        assert_eq!(fs::read(&store.record).unwrap(), b"newer");

        let staged = store.stage().unwrap();
        assert!(remove_for_pin(&store.pin).unwrap());
        assert!(staged.commit(Some(store.end), store.now).is_err());
        assert!(!store.record.exists());

        let staged = store.stage().unwrap();
        assert!(!remove_for_pin(&store.pin).unwrap());
        let next = store.stage().unwrap();
        assert!(staged.commit(Some(store.end), store.now).is_err());
        assert!(!store.record.exists());
        assert!(next.commit(Some(store.end), store.now).is_ok());
    }

    #[test]
    fn saved_list_follows_peer_identity_file_changes_and_expiration() {
        let store = TestStore::new();
        let original = store.publish();
        let mut status = test_status();
        let list = |s: &TailnetStatus| saved_devices(&store.dir, s, store.now);
        assert!(list(&status)[0].view_only);
        status.peers[0].host_name = "Renamed".into();
        assert_eq!(list(&status)[0].peer_name, "Renamed");
        status.running = false;
        assert!(list(&status).is_empty());
        status.running = true;
        assert_eq!(list(&status).len(), 1);
        status.self_peer_id = Some("different".into());
        assert!(list(&status).is_empty());
        status.self_peer_id = Some("viewer".into());
        assert_eq!(list(&status).len(), 1);
        fs::write(&store.pin, "invalid").unwrap();
        assert!(list(&status).is_empty());
        fs::write(&store.pin, "e".repeat(64)).unwrap();
        assert_eq!(list(&status).len(), 1);
        fs::write(&store.record, b"invalid").unwrap();
        assert!(proof(
            &store.pin,
            &test_peer(),
            Some("viewer"),
            &"e".repeat(64),
            true,
            store.now
        )
        .is_err());
        assert!(list(&status).is_empty());
        fs::write(&store.record, original).unwrap();
        assert!(list(&status)[0].view_only);
        let mut next = store.credential();
        next.view_only = false;
        next.prepare(&store.dir, store.end, store.now)
            .unwrap()
            .commit(Some(store.end), store.now)
            .unwrap();
        assert!(!list(&status)[0].view_only);
        assert!(saved_devices(&store.dir, &status, store.end).is_empty());
        assert_eq!(list(&status).len(), 1);
        assert!(remove_for_pin(&store.pin).unwrap());
        assert!(list(&status).is_empty());
    }

    #[test]
    fn a_renewed_device_is_saved_although_the_old_record_is_open_for_a_moment() {
        use storage::refused;
        let store = TestStore::new();
        let save = || {
            store
                .credential()
                .prepare(&store.dir, store.end, store.now)
                .unwrap()
                .commit(Some(store.end), store.now)
        };
        save().unwrap();
        let old = fs::read(&store.record).unwrap();
        let reader = fs::File::open(&store.record).unwrap();
        refused::then(move || drop(reader));
        save().unwrap();
        assert!(!refused::is_waiting());
        assert!(fs::read(&store.record).unwrap() != old);
    }

    #[test]
    fn protected_store_reloads_without_granting_other_devices_or_control() {
        let store = TestStore::new();
        let dir = store.dir.clone();
        let pin = store.pin.clone();
        let peer = test_peer();
        let fp = "e".repeat(64);
        let now = store.now;
        let end = store.end;
        let mut session = ViewerAccess::default();
        session.set_offer(
            AuthMode::HostApprovalPopup,
            &peer,
            Some("viewer"),
            &fp,
            Some(end),
            true,
        );
        assert!(session.has_offer());
        let value = Credential::generate(session.offer.take().unwrap()).unwrap();
        assert_eq!(value.proof.len(), 64);
        assert!(!pin.with_extension("remember").exists());
        let prepared = value.prepare(&dir, end, now).unwrap();
        assert!(!pin.with_extension("remember").exists());
        assert!(prepared.pending.exists());
        assert_eq!(prepared.commit(Some(end), now).unwrap(), end);
        let saved = fs::read(pin.with_extension("remember")).unwrap();
        assert!(!String::from_utf8_lossy(&saved).contains(&value.proof));
        let mut status = test_status();
        let summary = saved_devices(&dir, &status, now);
        assert_eq!(summary.len(), 1);
        let json = serde_json::to_string(&summary).unwrap();
        for forbidden in [&*value.proof, &*fp, "proof", "fingerprint", "viewerKey"] {
            assert!(!json.contains(forbidden));
        }
        assert!(summary[0].view_only);
        assert_eq!(summary[0].expires_at_unix, end);
        let (restored, restricted) =
            proof(&pin, &peer, Some("viewer"), &fp, true, end - 1).unwrap();
        assert!(restricted && *restored == value.proof);
        assert!(proof(&pin, &peer, Some("viewer"), &fp, false, end - 1).is_err());
        assert!(proof(&pin, &peer, Some("viewer"), &fp, true, end).is_err());
        assert!(proof(&pin, &peer, Some("viewer"), &"b".repeat(64), true, now).is_err());
        assert!(proof(&pin, &peer, Some("other"), &fp, true, now).is_err());
        let mut other = peer.clone();
        other.tailnet_name = "other.test".into();
        assert!(proof(&pin, &other, Some("viewer"), &fp, true, now).is_err());
        other = peer.clone();
        other.peer_id = "other-host".into();
        assert!(proof(&pin, &other, Some("viewer"), &fp, true, now).is_err());
        assert!(saved_devices(&dir, &status, end).is_empty());
        status.self_peer_id = Some("other-viewer".into());
        assert!(saved_devices(&dir, &status, now).is_empty());
        fs::write(&pin, "a".repeat(64)).unwrap();
        assert!(proof(&pin, &peer, Some("viewer"), &fp, true, now).is_err());
        fs::write(&pin, &fp).unwrap();
        assert!(remove_for_pin(&pin).unwrap());
        assert!(!remove_for_pin(&pin).unwrap());
        assert!(pin.exists());
        assert!(proof(&pin, &peer, Some("viewer"), &fp, true, now).is_err());
    }

    fn queued_consent(
        prepared: &PreparedCredential,
        sender: &mpsc::Sender<WireMessage>,
        digest: [u8; 32],
    ) -> (PendingConsent, watch::Receiver<ConsentProgress>) {
        let (reply, receiver) =
            watch::channel(ConsentProgress::Queued(Instant::now() + CONSENT_WAIT));
        (
            PendingConsent {
                reply,
                sender: sender.clone(),
                digest,
                pin: prepared.pin.clone(),
                staging: prepared.pending.clone(),
                view_only: prepared.view_only,
            },
            receiver,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn peer_tag_policy_verification_rejects_the_original_transport_even_after_consent_ends() {
        enum Change {
            Cancel,
            Expire,
            Replace,
            Reconnect,
        }
        let fixture = TestStore::new();
        let prepared = fixture.stage().unwrap();
        for (change, error) in [
            (Change::Cancel, TAG_NOT_ALLOWED),
            (Change::Expire, TAG_POLICY_UNAVAILABLE),
            (Change::Replace, "Peer identity changed"),
            (Change::Reconnect, TAG_NOT_ALLOWED),
        ] {
            let state = AppState::default();
            let (tx, _wire) = mpsc::channel(1);
            let (next, _next_wire) = mpsc::channel(1);
            let (original, _waiting) = queued_consent(&prepared, &tx, [1; 32]);
            let mut session = pin_session(AuthMode::UnattendedPin);
            desktop(&mut session, DesktopKind::Default);
            session.info.view_only = prepared.view_only;
            session.sender = Some(tx.clone());
            session.remember.pending = Some(original);
            state
                .lock()
                .unwrap()
                .viewers
                .insert("viewer".into(), session);

            let reconnect = matches!(change, Change::Reconnect);
            let sender = if reconnect { &next } else { &tx };
            let (replacement, _new_waiter) = queued_consent(&prepared, sender, [2; 32]);
            let result = dispatch(&state, "viewer", &[1; 32], |_| async {
                let mut inner = state.lock().unwrap();
                let session = inner.session("viewer").unwrap();
                match change {
                    Change::Cancel => session.remember.cancel_offer(),
                    Change::Expire => session.remember.pending = None,
                    Change::Replace | Change::Reconnect => {
                        session.sender = Some(sender.clone());
                        session.remember.pending = Some(replacement);
                    }
                }
                Err(error.to_owned())
            })
            .await;
            if reconnect {
                assert_eq!(result, Ok(false));
            } else {
                assert_eq!(result.unwrap_err(), error);
            }
            if matches!(change, Change::Replace | Change::Reconnect) {
                let inner = state.lock().unwrap();
                let pending = inner
                    .viewer("viewer")
                    .unwrap()
                    .remember
                    .pending
                    .as_ref()
                    .unwrap();
                assert_eq!(pending.digest, [2; 32]);
                assert!(matches!(
                    *pending.reply.borrow(),
                    ConsentProgress::Queued(_)
                ));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn queued_consent_requires_an_active_waiter_matching_scope_and_staging_file() {
        let fixture = TestStore::new();
        let prepared = fixture.stage().unwrap();
        let (sender, _wire) = mpsc::channel(1);
        let pending = || queued_consent(&prepared, &sender, [1; 32]);
        let (first, _rx) = pending();
        assert!(first.begin_check(false).is_none());
        first.begin_check(true).unwrap();
        assert!(!first.dispatch(false));
        assert!(first.dispatch(true));
        assert!(!first.dispatch(true));
        let (stale, _rx) = pending();
        tokio::time::advance(CONSENT_WAIT).await;
        assert!(stale.begin_check(true).is_none());
        let (late, _rx) = pending();
        late.begin_check(true).unwrap();
        tokio::time::advance(CONSENT_CHECK_WAIT).await;
        assert!(!late.dispatch(true));
        let (stopped, wait) = pending();
        drop(wait);
        assert!(stopped.begin_check(true).is_none());
        let (forgotten, _rx) = pending();
        forgotten.begin_check(true).unwrap();
        remove_for_pin(&prepared.pin).unwrap();
        assert!(!forgotten.dispatch(true));
    }

    #[test]
    fn eligible_only_after_explicit_new_auth_and_only_before_suspend() {
        let now = now_unix().unwrap();
        let peer = test_peer();
        let fp = "a".repeat(64);
        for (mode, viewer, expiry, eligible) in [
            (AuthMode::SessionResume, Some("viewer"), now + 60, false),
            (AuthMode::RememberedDevice, Some("viewer"), now + 60, false),
            (AuthMode::UnattendedPin, None, now + 60, false),
            (AuthMode::UnattendedPin, Some("viewer"), now, false),
            (
                AuthMode::UnattendedPin,
                Some("viewer"),
                now + DEVICE_GRANT_TTL_SECS + CLOCK_SKEW_SECS + 20,
                false,
            ),
            (AuthMode::UnattendedPin, Some("viewer"), now + 60, true),
            (AuthMode::TotpOnly, Some("viewer"), now + 60, true),
            (AuthMode::OneTimeCode, Some("viewer"), now + 60, false),
            (AuthMode::HostApprovalPopup, Some("viewer"), now + 60, true),
        ] {
            let mut access = ViewerAccess::default();
            access.set_offer(mode, &peer, viewer, &fp, Some(expiry), true);
            assert_eq!(access.has_offer(), eligible);
            access.cancel_offer();
            assert!(!access.has_offer());
        }
    }

    #[test]
    fn a_connected_peer_cannot_loosen_its_own_rule_when_the_rule_is_unknown() {
        let dir = std::env::temp_dir().join(format!(
            "tailnet-desk-own-rule-{:032x}",
            rand::random::<u128>()
        ));
        let local = HostStore::for_dir(dir.clone(), false);
        local.ensure_dir().unwrap();
        let loosens = |network: &str, policy| {
            loosens_own_policy(Some(&local), Some("home.ts.net"), network, "peer-1", policy)
        };

        // Only the verified, matching network may clear a rule, even when no
        // rule is present in the requested scope.
        assert!(!loosens("home.ts.net", PeerInboundPolicy::Default));
        assert!(loosens("", PeerInboundPolicy::Default));
        assert!(loosens("work.ts.net", PeerInboundPolicy::AlwaysApprove));
        for active in [None, Some(""), Some("work.ts.net")] {
            for policy in [
                PeerInboundPolicy::Default,
                PeerInboundPolicy::Trusted,
                PeerInboundPolicy::AlwaysApprove,
                PeerInboundPolicy::Blocked,
            ] {
                assert_eq!(
                    loosens_own_policy(Some(&local), active, "home.ts.net", "peer-1", policy),
                    policy != PeerInboundPolicy::Blocked
                );
            }
        }

        let _ = local
            .change_peer_inbound_policy(
                "home.ts.net",
                "peer-1",
                "OFFICE",
                "100.64.1.10",
                PeerInboundPolicy::AlwaysApprove,
            )
            .unwrap();
        assert!(loosens("home.ts.net", PeerInboundPolicy::Default));
        // Tailscale did not answer, so the network is unknown.
        assert!(loosens("", PeerInboundPolicy::Default));
        assert!(!loosens("home.ts.net", PeerInboundPolicy::Blocked));
        // There is no rule here, so this would clear the one of the other tailnet.
        assert!(loosens_own_policy(
            Some(&local),
            Some("work.ts.net"),
            "work.ts.net",
            "peer-1",
            PeerInboundPolicy::Default
        ));
        assert!(!loosens("work.ts.net", PeerInboundPolicy::Blocked));

        fs::write(dir.join("peer-policy.bin"), b"corrupted").unwrap();
        assert!(loosens("home.ts.net", PeerInboundPolicy::Default));
        assert!(!loosens("home.ts.net", PeerInboundPolicy::Blocked));
        assert!(loosens_own_policy(
            None,
            Some("home.ts.net"),
            "home.ts.net",
            "peer-1",
            PeerInboundPolicy::Default
        ));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_view_only_limit_of_another_tailnet_is_not_reported_as_lifted() {
        let dir = std::env::temp_dir().join(format!("tnd-kept-{:032x}", rand::random::<u128>()));
        fs::create_dir_all(&dir).unwrap();
        let store = HostStore::for_dir(dir.clone(), false);
        let save =
            |network, limit| save_view_only(&store, network, ("n1", "pc", "100.64.1.2"), limit);
        let kept = || Err(VIEW_ONLY_KEPT.to_owned());
        assert_eq!(save("new.ts.net", false), Ok(()), "there was no limit");
        save("old.ts.net", true).unwrap();
        let saved = store.peer_inbound_rules().unwrap();
        assert_eq!(save("new.ts.net", false), kept());
        assert_eq!(store.peer_inbound_rules().unwrap(), saved);
        // One of two goes, which is what was asked for.
        save("new.ts.net", true).unwrap();
        assert_eq!(save("new.ts.net", false), Ok(()));
        assert_eq!(save("new.ts.net", false), kept());
        assert_eq!(save("old.ts.net", false), Ok(()));
        let rules = store.peer_inbound_rules().unwrap();
        assert_eq!(view_only_rules(&rules, "n1"), 0);

        // The service may have answered without a list from before.
        save("old.ts.net", true).unwrap();
        let rules = store.peer_inbound_rules().unwrap();
        assert!(limit_was_kept(None, &rules, "n1"));
        assert!(!limit_was_kept(None, &rules, "n2"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_connected_peer_never_gains_from_a_looser_default() {
        use DefaultInboundPolicy::{AllowAll, AllowlistOnly, AlwaysApprove};
        let dir = std::env::temp_dir().join(format!(
            "tailnet-desk-own-default-{:032x}",
            rand::random::<u128>()
        ));
        let local = HostStore::for_dir(dir.clone(), false);
        local.ensure_dir().unwrap();
        let home = Some("home.ts.net");
        for (peer, rule) in [
            ("approved", PeerInboundPolicy::AlwaysApprove),
            ("watching", PeerInboundPolicy::AlwaysApprove),
            ("trusted", PeerInboundPolicy::Trusted),
        ] {
            local
                .set_peer_inbound_policy("home.ts.net", peer, "OFFICE", "100.64.1.10", rule)
                .unwrap();
        }
        for peer in ["watching", "watching-without-rule"] {
            local
                .set_peer_view_only("home.ts.net", peer, "OFFICE", "100.64.1.10", true)
                .unwrap();
        }
        let loosens =
            |network, peer, policy| loosens_default_policy(Some(&local), network, peer, policy);
        for (current, looser) in [
            (AllowAll, &[][..]),
            (AlwaysApprove, &[AllowAll]),
            (AllowlistOnly, &[AllowAll, AlwaysApprove]),
        ] {
            local.change_default_inbound_policy(current).unwrap();
            for policy in [AllowAll, AlwaysApprove, AllowlistOnly] {
                let refused = looser.contains(&policy);
                for peer in [
                    "without-rule",
                    "approved",
                    "watching",
                    "watching-without-rule",
                ] {
                    assert_eq!(
                        loosens(home, peer, policy),
                        refused,
                        "{current:?} {policy:?}"
                    );
                }
                assert!(!loosens(home, "trusted", policy));
                for network in [None, Some("other.ts.net")] {
                    assert_eq!(loosens(network, "watching", policy), refused);
                }
                // Trust counts only in the tailnet that the peer is known in.
                assert_eq!(loosens(None, "trusted", policy), refused);
                assert_eq!(loosens(Some("other.ts.net"), "trusted", policy), refused);
            }
        }

        fs::write(dir.join("peer-policy.bin"), b"corrupted").unwrap();
        assert!(loosens(home, "trusted", AlwaysApprove));
        assert!(loosens(home, "watching", AllowAll));
        assert!(loosens_default_policy(None, home, "trusted", AllowAll));
        assert!(!loosens(home, "trusted", AllowlistOnly));
        let _ = fs::remove_dir_all(dir);
    }

    fn tag_policy(tags: &[&str]) -> PeerTagPolicy {
        PeerTagPolicy {
            network: "example.test".into(),
            dns_suffix: "example.ts.net".into(),
            tags: tags.iter().map(|tag| (*tag).into()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn peer_tag_policy_requires_a_fresh_network_when_enabling_but_not_when_clearing() {
        let policy = tag_policy(&["tag:office"]);
        let first = || Ok((PeerTagPolicy::default(), ()));
        validate_tag_binding(&policy, first, || Some(test_status())).unwrap();
        let mut renamed = test_status();
        renamed.tailnet_name = Some("other.test".into());
        let mut different = test_status();
        different.tag_dns_suffix = Some("other.ts.net".into());
        let mut unknown = test_status();
        unknown.tag_dns_suffix = None;
        let mut offline = test_status();
        offline.running = false;
        for status in [
            None,
            Some(renamed),
            Some(different),
            Some(unknown),
            Some(offline),
        ] {
            assert_eq!(
                validate_tag_binding(&policy, first, || status).unwrap_err(),
                bridge::STATE_CHANGED
            );
        }
        let bound = || Ok((policy.clone(), ()));
        validate_tag_binding(&PeerTagPolicy::default(), bound, || unreachable!()).unwrap();
        let inactive = PeerTagPolicy {
            inactive_tags: policy.tags.clone(),
            ..policy.clone()
        };
        validate_tag_binding(&inactive, bound, || unreachable!()).unwrap();
        assert_eq!(
            validate_tag_binding(&inactive, first, || None).unwrap_err(),
            bridge::STATE_CHANGED
        );
        validate_tag_binding(&inactive, first, || Some(test_status())).unwrap();
    }

    #[test]
    fn peer_tag_policy_checks_permission_before_the_probe_and_again_before_saving() {
        let policy = tag_policy(&["tag:office"]);
        let locked =
            || -> R<(PeerTagPolicy, u32)> { Err(crate::settings_access::SETTINGS_LOCKED.into()) };
        assert_eq!(
            validate_tag_binding(&policy, locked, || panic!("unauthorized probe")).unwrap_err(),
            crate::settings_access::SETTINGS_LOCKED
        );
        let first = || Ok((PeerTagPolicy::default(), 1));
        for (after, error) in [
            (locked(), crate::settings_access::SETTINGS_LOCKED),
            (Ok((PeerTagPolicy::default(), 2)), bridge::STATE_CHANGED),
            (Ok((tag_policy(&["tag:other"]), 1)), bridge::STATE_CHANGED),
        ] {
            let mut replies = [first(), after].into_iter();
            let check = || replies.next().unwrap();
            assert_eq!(
                validate_tag_binding(&policy, check, || Some(test_status())).unwrap_err(),
                error
            );
        }
    }

    #[test]
    fn peer_tag_policy_never_accepts_stale_or_cross_network_evidence() {
        let mut peer = test_peer();
        let now = peer.verified_at_unix;
        let policy = tag_policy(&["tag:office"]);
        let block_only = PeerTagPolicy {
            tags: vec![],
            blocked_tags: vec!["tag:blocked".into()],
            ..policy.clone()
        };
        check_peer_tags(&block_only, &peer, now).unwrap();
        peer.tags_verified = false;
        assert!(check_peer_tags(&block_only, &peer, now).is_err());
        peer.tags_verified = true;
        assert!(check_peer_tags(&policy, &peer, now).is_err());
        peer.tags.push("tag:office".into());
        check_peer_tags(&policy, &peer, now).unwrap();
        assert!(check_peer_tags(&policy, &peer, now + peer.ttl_secs).is_err());
        peer.dns_name = "host.other.ts.net".into();
        assert!(check_peer_tags(&policy, &peer, now).is_err());
        peer.dns_name = "host.example.ts.net".into();
        peer.tailnet_name = "other.test".into();
        assert_eq!(
            check_peer_tags(&policy, &peer, now).unwrap_err(),
            "Peer tag not allowed"
        );
        check_peer_tags(&PeerTagPolicy::default(), &peer, now).unwrap();
    }

    #[test]
    fn peer_tag_policy_does_not_fall_back_on_a_failed_service_or_legacy_downgrade() {
        let restricted = || Ok(tag_policy(&["tag:office"]));
        for answer in [
            Err("pipe closed".into()),
            Ok(Some(ServiceIpcResponse::Ack {
                ok: true,
                detail: String::new(),
            })),
        ] {
            assert_eq!(
                current_tag_policy(answer, || unreachable!()).unwrap_err(),
                TAG_POLICY_UNAVAILABLE
            );
        }
        assert!(current_tag_policy(Ok(None), restricted)
            .unwrap()
            .is_restricted());
        assert!(checked_service_access(None, || unreachable!()).is_err());
        let old = || Some(DeviceAccess::default());
        assert_eq!(
            checked_service_access(old(), restricted).unwrap_err(),
            bridge::SERVICE_OUTDATED
        );
        assert!(checked_service_access(old(), || Err("locked".into())).is_err());
        assert!(checked_service_access(old(), || Ok(PeerTagPolicy::default())).is_ok());
        let mut current = DeviceAccess {
            peer_tag_policy_supported: true,
            peer_tag_policy: tag_policy(&["tag:office"]),
            ..Default::default()
        };
        let access = checked_service_access(Some(current.clone()), || unreachable!()).unwrap();
        assert_eq!(access.peer_tag_policy, current.peer_tag_policy);
        current.peer_tag_policy.tags.clear();
        assert!(checked_service_access(Some(current), || unreachable!()).is_err());
    }

    #[test]
    fn peer_tag_policy_cannot_be_broadened_by_a_connected_or_reconnecting_viewer() {
        let prior = tag_policy(&["tag:office", "tag:ops"]);
        let mut session = pin_session(AuthMode::UnattendedPin);
        for state in ["connected", "reconnecting"] {
            session.info.state = state.into();
            let restricted = |next| tag_change_escalates(Some(&session), &prior, &next);
            assert!(restricted(PeerTagPolicy::default()));
            assert!(restricted(PeerTagPolicy {
                inactive_tags: prior.tags.clone(),
                ..prior.clone()
            }));
            assert!(!restricted(PeerTagPolicy {
                inactive_tags: vec!["tag:office".into()],
                ..prior.clone()
            }));
            assert!(restricted(tag_policy(&["tag:new"])));
            assert!(!restricted(tag_policy(&["tag:ops"])));
            assert!(!restricted(tag_policy(&["tag:ops", "tag:office"])));
        }
        session.peer.as_mut().unwrap().dns_name = "host.EXAMPLE.ts.net".into();
        assert!(!tag_change_escalates(Some(&session), &prior, &prior));
        session.peer.as_mut().unwrap().tags_verified = false;
        assert!(tag_change_escalates(Some(&session), &prior, &prior));
        session.peer.as_mut().unwrap().tags_verified = true;
        session.peer.as_mut().unwrap().dns_name = "host.other.ts.net".into();
        assert!(tag_change_escalates(Some(&session), &prior, &prior));
        session.peer = None;
        assert!(tag_change_escalates(Some(&session), &prior, &prior));
        session.info.privacy_paused = true;
        assert!(!tag_change_escalates(
            Some(&session),
            &prior,
            &PeerTagPolicy::default()
        ));
    }

    #[test]
    fn peer_tag_policy_checks_a_remembered_device_against_the_current_connection() {
        let fixture = TestStore::new();
        let store = HostStore::for_dir(fixture.dir.clone(), false);
        store.set_remember_policy(true).unwrap();
        let mut peer = test_peer();
        let now = peer.verified_at_unix;
        store
            .set_peer_inbound_policy(
                &peer.tailnet_name,
                &peer.peer_id,
                &peer.host_name,
                &peer.tailscale_ip.to_string(),
                PeerInboundPolicy::Trusted,
            )
            .unwrap();
        let devices = DeviceSession::default();
        DeviceAttempt::prepare(
            store.clone(),
            &peer,
            Some("viewer"),
            &"f".repeat(64),
            false,
            now,
        )
        .unwrap()
        .offer(now)
        .unwrap()
        .accept_for(&devices, &peer, [1; 32], now)
        .unwrap();

        let mut rule = tag_policy(&["tag:office"]);
        rule.blocked_tags.push("tag:guest".into());
        store.change_peer_tag_policy(&rule).unwrap();
        assert_eq!(device_permission(&devices, &peer), Some(false));
        peer.tags.push("tag:office".into());
        assert!(device_permitted(&devices, &peer));
        peer.tags.push("tag:guest".into());
        assert_eq!(device_permission(&devices, &peer), Some(false));
        rule.inactive_tags.push("tag:guest".into());
        store.change_peer_tag_policy(&rule).unwrap();
        assert!(device_permitted(&devices, &peer));
        let mut session = pin_session(AuthMode::UnattendedPin);
        session.devices = devices.clone();
        session.peer = Some(peer.clone());
        let state = AppState::default();
        state.lock().unwrap().incoming = Some(session);
        assert!(end_revoked_session(&state, &store).unwrap().is_none());
        peer.dns_name = "host.other.ts.net".into();
        assert!(!device_permitted(&devices, &peer));
        peer.dns_name = "host.example.ts.net".into();
        store.set_remember_policy(false).unwrap();
        assert_eq!(device_permission(&devices, &peer), Some(false));
    }

    #[test]
    fn peer_tag_policy_mirror_requires_matching_confirmation_to_widen_access() {
        let fixture = TestStore::new();
        let local = HostStore::for_dir(fixture.dir.clone(), false);
        let both = tag_policy(&["tag:ops", "tag:office"]);
        let narrow = tag_policy(&["tag:office"]);
        let off = PeerTagPolicy::default();
        let mirror = |ok, next, reported| mirror_service_tag_policy(&local, ok, next, reported);
        // A lost reply to a restriction may already have disconnected the peer.
        assert!(mirror(false, &both, None).is_err());
        assert_eq!(local.peer_tag_policy().unwrap(), both);
        assert!(mirror(false, &narrow, Some(&narrow)).is_err());
        assert_eq!(local.peer_tag_policy().unwrap(), narrow);
        let other = tag_policy(&["tag:other"]);
        let mut different = narrow.clone();
        different.dns_suffix = "different.ts.net".into();
        for next in [&both, &other, &different, &off] {
            assert!(mirror(false, next, Some(next)).is_err());
            assert!(mirror(true, next, None).is_err());
            assert!(mirror(true, next, Some(&narrow)).is_err());
            assert_eq!(local.peer_tag_policy().unwrap(), narrow);
        }
        let inactive = PeerTagPolicy {
            inactive_tags: narrow.tags.clone(),
            ..narrow.clone()
        };
        assert!(mirror(true, &inactive, Some(&narrow)).is_err());
        assert!(mirror(false, &inactive, Some(&inactive)).is_err());
        assert_eq!(local.peer_tag_policy().unwrap(), narrow);
        mirror(true, &inactive, Some(&inactive)).unwrap();
        assert_eq!(local.peer_tag_policy().unwrap(), inactive);
        let paused = PeerTagPolicy {
            disabled: true,
            blocked_tags: vec!["tag:guest".into()],
            ..both.clone()
        };
        for saved in [&inactive, &paused] {
            mirror(true, saved, Some(saved)).unwrap();
            for replacement in [&off, &other, &different] {
                for (ok, requested, reported) in [
                    (false, replacement, None),
                    (false, replacement, Some(replacement)),
                    (true, replacement, None),
                    (true, saved, Some(replacement)),
                ] {
                    assert!(mirror(ok, requested, reported).is_err());
                    assert_eq!(&local.peer_tag_policy().unwrap(), saved);
                }
            }
        }
        let reordered = tag_policy(&["tag:office", "tag:ops"]);
        mirror(true, &both, Some(&reordered)).unwrap();
        assert_eq!(local.peer_tag_policy().unwrap(), reordered);
        mirror(true, &off, Some(&off)).unwrap();
        assert_eq!(local.peer_tag_policy().unwrap(), off);
        fs::write(fixture.dir.join("peer-policy.bin"), b"corrupt").unwrap();
        assert_eq!(
            mirror(true, &both, Some(&both)).unwrap_err(),
            TAG_POLICY_UNAVAILABLE
        );
    }

    #[test]
    fn access_policy_changes_of_the_in_app_host_are_logged() {
        let dir = std::env::temp_dir().join(format!(
            "tailnet-desk-policy-log-{:032x}",
            rand::random::<u128>()
        ));
        let store = HostStore::for_dir(dir.clone(), false);
        store.ensure_dir().unwrap();
        let log = || -> Vec<_> {
            let entries = store.read_security_log(now_unix().unwrap()).unwrap();
            let words = |e: tailnet_desk_protocol::SecurityLogEntry| {
                (e.event, e.peer_id, e.peer_name, e.detail)
            };
            entries.into_iter().map(words).collect()
        };
        let entry = |event: &str, id: &str, name: &str, detail: &str| {
            (event.into(), id.into(), name.into(), detail.into())
        };
        let peer = ("peer-1", "OFFICE", "100.64.1.10");

        // A change that is refused is not logged.
        let invalid = ("peer-1", "OFFICE", "nowhere");
        let blocked = PeerInboundPolicy::Blocked;
        assert!(save_peer_policy(&store, "home.ts.net", invalid, blocked).is_err());
        assert!(log().is_empty());

        let _ = save_peer_policy(&store, "home.ts.net", peer, blocked).unwrap();
        let first = entry("peerPolicyChanged", "peer-1", "OFFICE", "blocked");
        assert_eq!(log(), std::slice::from_ref(&first));
        save_default_policy(&store, DefaultInboundPolicy::AlwaysApprove).unwrap();
        let second = entry("defaultPolicyChanged", "", "", "restricted");
        let both = log();
        assert_eq!(both.len(), 2);
        assert!(both.contains(&first) && both.contains(&second), "{both:?}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn service_policy_readback_requires_the_requested_peer_scope_and_permission() {
        let fixture = TestStore::new();
        let store = HostStore::for_dir(fixture.dir.clone(), false);
        let peer = ("n1", "HOME", "100.64.1.1");
        let scope = "office.ts.net";
        let requested = ServiceIpcRequest::SetPeerInboundPolicy {
            network: scope.into(),
            peer_id: peer.0.into(),
            peer_name: peer.1.into(),
            peer_ip: peer.2.into(),
            policy: PeerInboundPolicy::Trusted,
        };
        let sees = |request| policy_reported(request, &store.device_access(fixture.now).unwrap());
        let _ = save_peer_policy(&store, "other.ts.net", peer, PeerInboundPolicy::Trusted).unwrap();
        assert!(!sees(&requested));
        let _ = save_peer_policy(&store, scope, peer, PeerInboundPolicy::Blocked).unwrap();
        assert!(!sees(&requested));
        let _ = save_peer_policy(&store, scope, peer, PeerInboundPolicy::Trusted).unwrap();
        assert!(sees(&requested));
        let cap = ServiceIpcRequest::SetPeerViewOnly {
            network: scope.into(),
            peer_id: peer.0.into(),
            peer_name: peer.1.into(),
            peer_ip: peer.2.into(),
            view_only_only: true,
        };
        save_view_only(&store, "other.ts.net", peer, true).unwrap();
        assert!(!sees(&cap));
        save_view_only(&store, scope, peer, true).unwrap();
        assert!(sees(&cap) && sees(&requested));
    }

    #[test]
    fn service_policy_mirror_preserves_blocked_on_partial_failure_and_never_relaxes() {
        let dir = std::env::temp_dir().join(format!(
            "tailnet-desk-mirror-{:032x}",
            rand::random::<u128>()
        ));
        let local = HostStore::for_dir(dir.clone(), false);
        local.ensure_dir().unwrap();

        // Blocked MUST still be mirrored to local store even when service returned ok=false.
        mirror_service_peer_policy(
            &local,
            false,
            "home.ts.net",
            "peer-1",
            "OFFICE",
            "100.64.1.10",
            PeerInboundPolicy::Blocked,
        )
        .unwrap();
        assert_eq!(
            local.peer_inbound_policy("home.ts.net", "peer-1").unwrap(),
            PeerInboundPolicy::Blocked
        );

        // Failed relaxation (ok=false + Default/AlwaysApprove) MUST NOT weaken local Blocked.
        for relaxed in [PeerInboundPolicy::Default, PeerInboundPolicy::AlwaysApprove] {
            mirror_service_peer_policy(
                &local,
                false,
                "home.ts.net",
                "peer-1",
                "OFFICE",
                "100.64.1.10",
                relaxed,
            )
            .unwrap();
            assert_eq!(
                local.peer_inbound_policy("home.ts.net", "peer-1").unwrap(),
                PeerInboundPolicy::Blocked
            );
        }

        // Corrupted local store fails Blocked mirroring with typed [td:peer.policyUnavailable].
        fs::write(dir.join("peer-policy.bin"), b"corrupted").unwrap();
        let err = mirror_service_peer_policy(
            &local,
            true,
            "home.ts.net",
            "peer-2",
            "LAB",
            "100.64.1.11",
            PeerInboundPolicy::Blocked,
        )
        .unwrap_err();
        assert!(err.starts_with("[td:peer.policyUnavailable]"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resetting_a_missing_network_rule_revokes_the_grant_of_the_rule_it_cleared() {
        let fixture = TestStore::new();
        let store = HostStore::for_dir(fixture.dir.clone(), false);
        store.set_remember_policy(true).unwrap();
        let peer = test_peer();
        let now = peer.verified_at_unix;
        let _ = store
            .change_peer_inbound_policy(
                &peer.tailnet_name,
                &peer.peer_id,
                &peer.host_name,
                &peer.tailscale_ip.to_string(),
                PeerInboundPolicy::Trusted,
            )
            .unwrap();
        let devices = DeviceSession::default();
        DeviceAttempt::prepare(
            store.clone(),
            &peer,
            Some("viewer"),
            &"f".repeat(64),
            false,
            now,
        )
        .unwrap()
        .offer(now)
        .unwrap()
        .accept_for(&devices, &peer, [1; 32], now)
        .unwrap();

        assert_eq!(devices.grant_revoked(), Some(false));
        mirror_service_peer_policy(
            &store,
            true,
            "moved.test",
            &peer.peer_id,
            "",
            "",
            PeerInboundPolicy::Default,
        )
        .unwrap();
        assert_eq!(devices.grant_revoked(), Some(true));
    }

    #[test]
    fn a_remembered_device_that_could_not_be_removed_is_reported() {
        let store = TestStore::new();
        let local = HostStore::for_dir(store.dir.clone(), false);
        let reset = || {
            mirror_service_peer_policy(
                &local,
                true,
                "home.ts.net",
                "peer-1",
                "OFFICE",
                "100.64.1.10",
                PeerInboundPolicy::Default,
            )
        };
        let strict =
            || mirror_service_default_policy(&local, true, DefaultInboundPolicy::AlwaysApprove);
        // Another process holds the device list, so nothing can be removed from it.
        let held = fs::File::create(store.dir.join("remembered-host.lock")).unwrap();
        held.lock().unwrap();
        assert_eq!(reset().unwrap_err(), POLICY_UNAVAILABLE);
        assert_eq!(strict().unwrap_err(), POLICY_UNAVAILABLE);
        drop(held);
        // The second try finds the grant again and removes it.
        assert_eq!((reset(), strict()), (Ok(()), Ok(())));
    }

    #[test]
    fn failed_service_changes_only_ever_tighten_the_local_policy() {
        use DefaultInboundPolicy::{AllowAll, AllowlistOnly, AlwaysApprove};
        let dir = std::env::temp_dir().join(format!(
            "tailnet-desk-mirror-default-{:032x}",
            rand::random::<u128>()
        ));
        let local = HostStore::for_dir(dir.clone(), false);
        local.ensure_dir().unwrap();

        // (service ok, requested default, resulting local default)
        for (ok, policy, expected) in [
            (false, AllowAll, AllowAll),
            (false, AlwaysApprove, AlwaysApprove),
            (false, AllowAll, AlwaysApprove),
            (false, AllowlistOnly, AllowlistOnly),
            (false, AlwaysApprove, AllowlistOnly),
            (false, AllowAll, AllowlistOnly),
            (true, AlwaysApprove, AlwaysApprove),
            (true, AllowAll, AllowAll),
        ] {
            mirror_service_default_policy(&local, ok, policy).unwrap();
            assert_eq!(local.default_inbound_policy().unwrap(), expected);
        }

        let rule = |ok, network: &str, policy| {
            mirror_service_peer_policy(
                &local,
                ok,
                network,
                "peer-1",
                "OFFICE",
                "100.64.1.10",
                policy,
            )
            .unwrap();
            local.peer_inbound_policy("home.ts.net", "peer-1").unwrap()
        };
        use PeerInboundPolicy::{Blocked, Default as NoRule, Trusted};
        // Trust is the most relaxed rule: it is never granted on a failure...
        assert_eq!(rule(false, "home.ts.net", Trusted), NoRule);
        assert_eq!(rule(true, "home.ts.net", Trusted), Trusted);
        // ...and taking it away is mirrored, also when the tailnet is unknown.
        assert_eq!(rule(false, "home.ts.net", NoRule), NoRule);
        assert_eq!(rule(true, "home.ts.net", Trusted), Trusted);
        assert_eq!(rule(false, "", NoRule), NoRule);
        assert_eq!(
            rule(false, "home.ts.net", PeerInboundPolicy::AlwaysApprove),
            PeerInboundPolicy::AlwaysApprove
        );
        assert_eq!(rule(false, "home.ts.net", Blocked), Blocked);
        for relaxed in [Trusted, PeerInboundPolicy::AlwaysApprove, NoRule] {
            assert_eq!(rule(false, "home.ts.net", relaxed), Blocked);
        }
        assert_eq!(rule(false, "", NoRule), Blocked);

        // A strict default that cannot be mirrored is reported.
        fs::write(dir.join("peer-policy.bin"), b"corrupted").unwrap();
        assert!(mirror_service_default_policy(&local, true, AllowlistOnly)
            .unwrap_err()
            .starts_with("[td:peer.policyUnavailable]"));
        assert!(local.default_inbound_policy().is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconnecting_session_cannot_self_escalate_inbound_policy_view_only_or_default() {
        let dir = std::env::temp_dir().join(format!(
            "tailnet-desk-reconnecting-i11-{:032x}",
            rand::random::<u128>()
        ));
        let store = HostStore::for_dir(dir.clone(), false);
        store.ensure_dir().unwrap();
        store
            .change_default_inbound_policy(DefaultInboundPolicy::AllowlistOnly)
            .unwrap();

        let mut session = pin_session(AuthMode::UnattendedPin);
        let peer_id = session.info.peer_id.clone();
        let network = session.peer.as_ref().unwrap().tailnet_name.clone();

        let promote_self = ServiceIpcRequest::SetPeerInboundPolicy {
            network: network.clone(),
            peer_id: peer_id.clone(),
            peer_name: "Peer".into(),
            peer_ip: "100.64.0.9".into(),
            policy: PeerInboundPolicy::Trusted,
        };
        let lift_view_only = ServiceIpcRequest::SetPeerViewOnly {
            network: network.clone(),
            peer_id: peer_id.clone(),
            peer_name: "Peer".into(),
            peer_ip: "100.64.0.9".into(),
            view_only_only: false,
        };
        let loosen_default = ServiceIpcRequest::SetDefaultInboundPolicy {
            policy: DefaultInboundPolicy::AllowAll,
        };

        // Both "connected" and "reconnecting" (unpaused) must block all I11 escalations.
        for state in ["connected", "reconnecting"] {
            session.info.state = state.into();
            session.info.privacy_paused = false;
            assert!(
                policy_change_escalates(Some(&session), Some(&store), &promote_self),
                "{state}: promote_self"
            );
            assert!(
                policy_change_escalates(Some(&session), Some(&store), &lift_view_only),
                "{state}: lift_view_only"
            );
            assert!(
                policy_change_escalates(Some(&session), Some(&store), &loosen_default),
                "{state}: loosen_default"
            );
        }

        // Blocking self remains allowed; pausing or disconnecting lifts I11 for the local user.
        session.info.state = "reconnecting".into();
        let block_self = ServiceIpcRequest::SetPeerInboundPolicy {
            network,
            peer_id,
            peer_name: "Peer".into(),
            peer_ip: "100.64.0.9".into(),
            policy: PeerInboundPolicy::Blocked,
        };
        assert!(!policy_change_escalates(
            Some(&session),
            Some(&store),
            &block_self
        ));

        session.info.privacy_paused = true;
        assert!(!policy_change_escalates(
            Some(&session),
            Some(&store),
            &promote_self
        ));
        assert!(!policy_change_escalates(
            Some(&session),
            Some(&store),
            &lift_view_only
        ));
        assert!(!policy_change_escalates(
            Some(&session),
            Some(&store),
            &loosen_default
        ));

        session.info.privacy_paused = false;
        session.info.state = "disconnected".into();
        assert!(!policy_change_escalates(
            Some(&session),
            Some(&store),
            &promote_self
        ));

        let _ = fs::remove_dir_all(&dir);
    }
}
