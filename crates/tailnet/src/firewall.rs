use super::*;
use std::{path::PathBuf, sync::Mutex};
use tailnet_desk_protocol::DEFAULT_PORT;

static RULE_LOCK: Mutex<()> = Mutex::new(());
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
        validate_tailscale_ip(
            address
                .parse()
                .map_err(|_| failure("foreign firewall rule"))?,
        )
        .map_err(|_| failure("foreign firewall rule"))
    }

    fn matches(&self, ip: Ipv4Addr, exe: &str, alias: &str) -> bool {
        native::reserved_name(&self.name)
            && self
                .owner
                .strip_prefix("TailnetDesk-v1-")
                .is_some_and(|token| {
                    token.len() == 32
                        && token
                            .bytes()
                            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
                })
            && self.program.eq_ignore_ascii_case(exe)
            && self.port == DEFAULT_PORT.to_string()
            && matches!(self.remote_port.as_str(), "*" | "")
            && [
                ip.to_string(),
                format!("{ip}/32"),
                // COM can return a singleton range for a NetSecurity rule.
                format!("{ip}-{ip}"),
                format!("{ip}/255.255.255.255"),
            ]
            .contains(&self.local)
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
        return Err(failure("foreign firewall rule"));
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

impl WindowsFirewallManager {
    pub fn new() -> Self {
        Self
    }
    // An offline user may revoke only the rule for its previously verified IP.
    pub fn remove_tailnet_rule_at(&self, ip: Ipv4Addr) -> Result<(), TailnetError> {
        self.remove_owned(Some(validate_tailscale_ip(ip)?))
    }
    fn remove_owned(&self, expected: Option<Ipv4Addr>) -> Result<(), TailnetError> {
        let exe = Self::owner()?;
        let _guard = RULE_LOCK
            .try_lock()
            .map_err(|_| failure("firewall unavailable"))?;
        if let Some(rule) = execute(Operation::Query)? {
            remove_checked(&rule, &exe, Removal::Revoke(expected), &mut execute)?;
        }
        Ok(())
    }

    fn owner() -> Result<String, TailnetError> {
        let path = installed_service_path()?;
        if !std::env::current_exe()
            .map_err(failure)?
            .to_string_lossy()
            .eq_ignore_ascii_case(&path.to_string_lossy())
        {
            return Err(failure("firewall permission denied"));
        }
        Ok(listener_path()?.to_string_lossy().into_owned())
    }
}
impl FirewallManager for WindowsFirewallManager {
    fn enable_tailnet_rule(&self, ip: Ipv4Addr, port: u16) -> Result<(), TailnetError> {
        validate_ip(ip)?;
        if port != DEFAULT_PORT {
            return Err(failure("unapproved port"));
        }
        let exe = Self::owner()?;
        if !std::path::Path::new(&exe).is_file() {
            return Err(failure("installed listener unavailable"));
        }
        let _guard = RULE_LOCK
            .try_lock()
            .map_err(|_| failure("firewall unavailable"))?;
        let alias = CliTailscaleClient::new().validate_local_ip(ip)?;
        apply(ip, &exe, &alias, execute)
    }
    fn remove_tailnet_rule(&self) -> Result<(), TailnetError> {
        self.remove_owned(None)
    }
    fn rule_exists(&self) -> Result<bool, TailnetError> {
        let Some(rule) = execute(Operation::Query)? else {
            return Ok(false);
        };
        let ip = rule.local_ip()?;
        let alias = CliTailscaleClient::new().validate_local_ip(ip)?;
        if !rule.matches(ip, &listener_path()?.to_string_lossy(), &alias) {
            return Err(foreign());
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
