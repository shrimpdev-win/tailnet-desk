use super::*;
use std::{
    path::PathBuf,
    sync::{Mutex, MutexGuard, TryLockError},
    time::{Duration, Instant},
};
use tailnet_desk_protocol::DEFAULT_PORT;

/// Maximum elapsed time before a change of Windows Firewall begins. Strictly below the 35s IPC read timeout so a stalled
/// validation can never commit a rule after the client has already timed out.
const PRE_APPLY_BUDGET: Duration = Duration::from_secs(20);

/// For the search right before a removal. Both together stay below those 35 seconds as well.
const LAST_LOOK_BUDGET: Duration = Duration::from_secs(10);

/// Held while a rule is changed, also after whoever asked for that has given up.
static RULE_LOCK: Mutex<()> = Mutex::new(());

/// An earlier change has not ended yet. It cannot be stopped, so nothing new begins before.
pub const FIREWALL_BUSY: &str = "another firewall update is still running";

fn rule_lock(lock: &Mutex<()>) -> Result<MutexGuard<'_, ()>, TailnetError> {
    match lock.try_lock() {
        Ok(guard) => Ok(guard),
        // It protects nothing that a panic could have left half done.
        Err(TryLockError::Poisoned(err)) => Ok(err.into_inner()),
        Err(TryLockError::WouldBlock) => Err(failure(FIREWALL_BUSY)),
    }
}

/// Never begins a late change. Looking, and undoing what this change added, is always fine.
fn in_time(
    started: Instant,
    mut run: impl FnMut(Operation<'_>) -> Result<Option<Rule>, TailnetError>,
) -> impl FnMut(Operation<'_>) -> Result<Option<Rule>, TailnetError> {
    move |op| {
        if matches!(op, Operation::Add(..) | Operation::Remove(_, Some(_)))
            && started.elapsed() >= PRE_APPLY_BUDGET
        {
            return Err(failure("firewall update timed out before apply"));
        }
        run(op)
    }
}

#[derive(Default)]
pub struct WindowsFirewallManager;

mod native;
use native::execute;
use windows::Win32::NetworkManagement::WindowsFirewall::{
    NET_FW_ACTION_ALLOW, NET_FW_IP_PROTOCOL_TCP, NET_FW_PROFILE2_ALL, NET_FW_RULE_DIR_IN,
};

fn foreign() -> TailnetError {
    failure("foreign or ambiguous firewall rule")
}

/// What is refused about a rule with the mark of TailnetDesk that is not as TailnetDesk makes
/// it. It begins like every refusal of a rule that is not ours, because nothing else differs:
/// such a rule is never replaced or removed either. Only the advice for the owner does.
pub const FIREWALL_OWN_RULE_CHANGED: &str = "foreign firewall rule: ours, but changed";

fn refused(owner: &str) -> TailnetError {
    if own_mark(owner) {
        failure(FIREWALL_OWN_RULE_CHANGED)
    } else {
        foreign()
    }
}

fn own_mark(owner: &str) -> bool {
    owner.strip_prefix("TailnetDesk-v1-").is_some_and(|token| {
        token.len() == 32
            && token
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    })
}

fn failure(msg: impl std::fmt::Display) -> TailnetError {
    TailnetError::Firewall(msg.to_string())
}

#[derive(PartialEq, Clone)]
struct Rule {
    name: String,
    owner: String,
    program: String,
    local: String,
    remote: String,
    port: String,
    remote_port: String,
    protocol: i32,
    profile: i32,
    direction: i32,
    action: i32,
    enabled: bool,
    alias: String,
}

impl Rule {
    // Legacy programs qualify only for a fully checked removal, never readback
    // of a new rule or rollback of a partially published transaction.
    fn removable(&self, ip: Ipv4Addr, exe: &str, alias: &str) -> Result<bool, TailnetError> {
        Ok(self.matches(ip, exe, alias)
            || (exe.eq_ignore_ascii_case(&listener_path()?.to_string_lossy())
                && self.matches(ip, &legacy_listener_path()?.to_string_lossy(), alias)))
    }

    fn local_ip(&self) -> Result<Ipv4Addr, TailnetError> {
        let address = self.local.split(['/', '-']).next().unwrap_or_default();
        let ip = address.parse().map_err(|_| refused(&self.owner))?;
        validate_tailscale_ip(ip).map_err(|_| refused(&self.owner))
    }

    fn matches(&self, ip: Ipv4Addr, exe: &str, alias: &str) -> bool {
        native::reserved_name(&self.name)
            && own_mark(&self.owner)
            && self.program.eq_ignore_ascii_case(exe)
            && matches_port(&self.port)
            && matches!(self.remote_port.as_str(), "*" | "")
            && matches_local_ip(&self.local, ip)
            && matches!(
                self.remote.as_str(),
                TAILNET_CIDR | "100.64.0.0/255.192.0.0"
            )
            && self.protocol == NET_FW_IP_PROTOCOL_TCP.0
            && self.direction == NET_FW_RULE_DIR_IN.0
            && self.action == NET_FW_ACTION_ALLOW.0
            && self.enabled
            && self.profile == NET_FW_PROFILE2_ALL.0
            && platform::literal_alias(&self.alias)
            && self.alias.eq_ignore_ascii_case(alias)
    }
}

fn matches_port(port: &str) -> bool {
    port.starts_with(|c: char| ('1'..='9').contains(&c)) && port.parse::<u16>() == Ok(DEFAULT_PORT)
}

fn matches_local_ip(local: &str, ip: Ipv4Addr) -> bool {
    let exact = |s: &str| s.parse::<Ipv4Addr>() == Ok(ip);
    if let Some(prefix) = local
        .strip_suffix("/32")
        .or_else(|| local.strip_suffix("/255.255.255.255"))
    {
        exact(prefix)
    } else if let Some((left, right)) = local.split_once('-') {
        // COM can return a singleton range for a NetSecurity rule.
        exact(left) && exact(right)
    } else {
        exact(local)
    }
}

pub fn installed_service_path() -> Result<PathBuf, TailnetError> {
    Ok(platform::program_files()
        .ok_or_else(|| failure("Program Files unavailable"))?
        .join(r"TailnetDesk\Service\tailnet-desk-svc.exe"))
}

fn listener_path() -> Result<PathBuf, TailnetError> {
    installed_service_path()
}

fn legacy_listener_path() -> Result<PathBuf, TailnetError> {
    Ok(platform::program_files()
        .ok_or_else(|| failure("Program Files unavailable"))?
        .join(r"TailnetDesk\tailnet-desk.exe"))
}

enum Operation<'a> {
    Query,
    Add(Ipv4Addr, &'a str, &'a str),
    Remove(&'a str, Option<&'a Rule>),
}

enum Removal {
    Replace,
    Revoke(Option<Ipv4Addr>),
}

fn remove_checked(
    rule: &Rule,
    exe: &str,
    removal: Removal,
    run: &mut impl FnMut(Operation<'_>) -> Result<Option<Rule>, TailnetError>,
) -> Result<(), TailnetError> {
    let ip = rule.local_ip()?;
    if !rule.removable(ip, exe, &rule.alias)? {
        return Err(refused(&rule.owner));
    }
    // A saved address permits offline revocation even for a localized alias.
    // Without that address keep requiring independent adapter evidence.
    let authorized = match removal {
        Removal::Replace => true,
        Removal::Revoke(Some(expected)) => expected == ip,
        Removal::Revoke(None) => {
            platform::tailscale_name(&rule.alias)
                || platform::adapter(ip).is_ok_and(|alias| rule.alias.eq_ignore_ascii_case(&alias))
        }
    };
    if !authorized {
        return Err(failure("foreign firewall rule"));
    }
    run(Operation::Remove(&rule.owner, Some(rule)))?;
    if run(Operation::Query)?.is_some() {
        return Err(failure("firewall removal failed"));
    }
    Ok(())
}

/// Removes the rule, if there is one.
fn revoke(
    started: Instant,
    exe: &str,
    expected: Option<Ipv4Addr>,
    run: impl FnMut(Operation<'_>) -> Result<Option<Rule>, TailnetError>,
) -> Result<(), TailnetError> {
    let mut run = in_time(started, run);
    match run(Operation::Query)? {
        Some(rule) => remove_checked(&rule, exe, Removal::Revoke(expected), &mut run),
        None => Ok(()),
    }
}

fn apply(
    ip: Ipv4Addr,
    exe: &str,
    alias: &str,
    mut run: impl FnMut(Operation<'_>) -> Result<Option<Rule>, TailnetError>,
) -> Result<(), TailnetError> {
    validate_tailscale_ip(ip)?;
    if !platform::literal_alias(alias) {
        return Err(failure("invalid Tailscale alias"));
    }
    if let Some(previous) = run(Operation::Query)? {
        if previous.matches(ip, exe, alias) {
            return Ok(());
        }
        // Migrate the old listener or interface without restoring a stale
        // binding if creating the replacement fails.
        remove_checked(&previous, exe, Removal::Replace, &mut run)?;
    }
    let owner = format!("TailnetDesk-v1-{:032x}", rand::random::<u128>());
    let result = run(Operation::Add(ip, &owner, alias))
        .and_then(|_| run(Operation::Query))
        .and_then(|rule| match rule {
            Some(r) if r.owner != owner => Err(foreign()),
            Some(r) if r.matches(ip, exe, alias) => Ok(()),
            _ => Err(failure("firewall readback failed")),
        });
    if let Err(error) = result {
        // Removal is conditional on the unique token of this transaction.
        if run(Operation::Remove(&owner, None)).is_err()
            || !matches!(run(Operation::Query), Ok(None))
        {
            if matches!(&error, TailnetError::Firewall(detail) if detail.starts_with("foreign")) {
                return Err(foreign());
            }
            return Err(failure("rollback could not be verified"));
        }
        return Err(error);
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExistingFirewallRule {
    pub ip: Ipv4Addr,
    /// True only when the rule targets the current `tailnet-desk-svc.exe` executable, and
    /// its address is not on another adapter now.
    /// Legacy `tailnet-desk.exe` rules remain revocable/migratable (`false`) without
    /// falsely counting as active inbound coverage for the current service listener.
    pub matches_service_exe: bool,
}

fn existing_rule_info_with(
    exe: &str,
    mut run: impl FnMut(Operation<'_>) -> Result<Option<Rule>, TailnetError>,
    adapter: impl FnOnce(Ipv4Addr) -> Result<String, TailnetError>,
) -> Result<Option<ExistingFirewallRule>, TailnetError> {
    let Some(rule) = run(Operation::Query)? else {
        return Ok(None);
    };
    let ip = rule.local_ip()?;
    if !rule.removable(ip, exe, &rule.alias)? {
        return Err(refused(&rule.owner));
    }
    // Require the exact same independent Tailscale interface evidence as Removal::Revoke(None)
    // so an offline rule bound to a non-Tailscale adapter (e.g. Ethernet) is never trusted.
    // Offline there is no adapter to ask, and the name has to do.
    let on_adapter = adapter(ip)
        .ok()
        .map(|alias| rule.alias.eq_ignore_ascii_case(&alias));
    let authorized = platform::tailscale_name(&rule.alias) || on_adapter == Some(true);
    if !authorized {
        return Err(foreign());
    }
    Ok(Some(ExistingFirewallRule {
        ip,
        matches_service_exe: on_adapter != Some(false) && rule.matches(ip, exe, &rule.alias),
    }))
}

/// `ip` and `alias` are those of the adapter that is there now.
fn checked_live(
    rule: &Rule,
    ip: Ipv4Addr,
    exe: &str,
    alias: &str,
) -> Result<Ipv4Addr, TailnetError> {
    if rule.matches(ip, exe, alias) {
        Ok(ip)
    } else if rule.removable(ip, exe, &rule.alias)? {
        // It is whole, but for another adapter or an older version.
        Err(foreign())
    } else {
        Err(refused(&rule.owner))
    }
}

#[cfg(test)]
fn existing_rule_ip_with(
    exe: &str,
    run: impl FnMut(Operation<'_>) -> Result<Option<Rule>, TailnetError>,
    adapter: impl FnOnce(Ipv4Addr) -> Result<String, TailnetError>,
) -> Result<Option<Ipv4Addr>, TailnetError> {
    existing_rule_info_with(exe, run, adapter).map(|info| info.map(|rule| rule.ip))
}

impl WindowsFirewallManager {
    pub fn new() -> Self {
        Self
    }
    // An offline user may revoke only the rule for its previously verified IP.
    pub fn remove_tailnet_rule_at(&self, ip: Ipv4Addr) -> Result<(), TailnetError> {
        self.remove_owned(Some(validate_tailscale_ip(ip)?))
    }

    /// Inspects any existing TailnetDesk firewall rule and returns both its local
    /// Tailscale IPv4 and whether it targets the current `tailnet-desk-svc.exe` binary.
    pub fn existing_rule_info(&self) -> Result<Option<ExistingFirewallRule>, TailnetError> {
        let exe = listener_path()?.to_string_lossy().into_owned();
        existing_rule_info_with(&exe, execute, platform::adapter)
    }

    /// Inspects any existing TailnetDesk firewall rule and returns its local
    /// Tailscale IPv4 if and only if the rule is verified as owned by TailnetDesk
    /// AND bound to an independently verified Tailscale interface alias.
    /// Returns `Ok(None)` when no rule exists and `Err(foreign)` for foreign rules.
    pub fn existing_rule_ip(&self) -> Result<Option<Ipv4Addr>, TailnetError> {
        self.existing_rule_info()
            .map(|info| info.map(|rule| rule.ip))
    }

    /// Inspects and validates any existing TailnetDesk firewall rule against the
    /// live Tailscale status and adapter, returning its verified Tailscale IPv4.
    pub fn verified_rule_ip(&self) -> Result<Option<Ipv4Addr>, TailnetError> {
        let Some(rule) = execute(Operation::Query)? else {
            return Ok(None);
        };
        let ip = rule.local_ip()?;
        let alias = CliTailscaleClient::new().validate_local_ip(ip)?;
        checked_live(&rule, ip, &listener_path()?.to_string_lossy(), &alias).map(Some)
    }

    fn remove_owned(&self, expected: Option<Ipv4Addr>) -> Result<(), TailnetError> {
        let started = Instant::now();
        let exe = Self::owner()?;
        let _guard = rule_lock(&RULE_LOCK)?;
        revoke(started, &exe, expected, execute)
    }

    fn owner() -> Result<String, TailnetError> {
        let path = installed_service_path()?;
        let expected = path.to_string_lossy();
        if !std::env::current_exe()
            .map_err(failure)?
            .to_string_lossy()
            .eq_ignore_ascii_case(&expected)
        {
            return Err(failure("firewall permission denied"));
        }
        Ok(expected.into_owned())
    }
}
impl FirewallManager for WindowsFirewallManager {
    fn enable_tailnet_rule(&self, ip: Ipv4Addr, port: u16) -> Result<(), TailnetError> {
        let started = Instant::now();
        validate_ip(ip)?;
        if port != DEFAULT_PORT {
            return Err(failure("unapproved port"));
        }
        let exe = Self::owner()?;
        if !std::path::Path::new(&exe).is_file() {
            return Err(failure("installed listener unavailable"));
        }
        let _guard = rule_lock(&RULE_LOCK)?;
        let alias = CliTailscaleClient::new().validate_local_ip(ip)?;
        if started.elapsed() >= PRE_APPLY_BUDGET {
            return Err(failure("firewall update timed out before apply"));
        }
        apply(ip, &exe, &alias, in_time(started, execute))
    }
    fn remove_tailnet_rule(&self) -> Result<(), TailnetError> {
        self.remove_owned(None)
    }
    fn rule_exists(&self) -> Result<bool, TailnetError> {
        self.verified_rule_ip().map(|ip| ip.is_some())
    }
}

#[cfg(test)]
mod tests;
