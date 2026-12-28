//! Native COM Windows Firewall rule ownership check and removal on uninstall.

use super::ManageError;
use windows::{
    core::{IUnknown, Interface, BSTR, VARIANT},
    Win32::{
        Foundation::{ERROR_ACCESS_DENIED, E_ACCESSDENIED, RPC_E_CHANGED_MODE, S_FALSE, S_OK},
        NetworkManagement::WindowsFirewall::{
            INetFwPolicy2, INetFwRule, INetFwRules, NetFwPolicy2, NET_FW_ACTION_ALLOW,
            NET_FW_IP_PROTOCOL_TCP, NET_FW_RULE_DIR_IN,
        },
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
                COINIT_MULTITHREADED,
            },
            Ole::IEnumVARIANT,
            Variant::{VT_DISPATCH, VT_UNKNOWN},
        },
    },
};

pub const FIREWALL_RULE_NAME: &str = "TailnetDesk-Remote-In";
pub const LEGACY_FIREWALL_RULE_NAME: &str = "TailnetDesk.41730.TCP.v1";
pub const FIREWALL_PORT: &str = "41730";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirewallRuleInfo {
    pub name: String,
    pub description: String,
    pub application_name: String,
    pub direction: i32,
    pub action: i32,
    pub protocol: i32,
    pub local_ports: String,
    pub remote_ports: String,
    pub remote_addresses: String,
}

pub trait FirewallBackend {
    fn list_matching_rules(&mut self) -> Result<Vec<FirewallRuleInfo>, ManageError>;
    fn remove_rule(&mut self, name: &str) -> Result<(), ManageError>;
}

pub fn is_reserved_rule_name(name: &str) -> bool {
    name.eq_ignore_ascii_case(FIREWALL_RULE_NAME)
        || name.eq_ignore_ascii_case(LEGACY_FIREWALL_RULE_NAME)
}

pub fn is_valid_owner_description(description: &str) -> bool {
    description
        .strip_prefix("TailnetDesk-v1-")
        .is_some_and(|hex| {
            hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
}

pub fn is_owned_rule(rule: &FirewallRuleInfo, allowed_programs: &[&str]) -> bool {
    // Hosting accepts its rule under the old name and in any case, so this does too.
    is_reserved_rule_name(&rule.name)
        && rule.direction == NET_FW_RULE_DIR_IN.0
        && rule.action == NET_FW_ACTION_ALLOW.0
        && is_valid_owner_description(&rule.description)
        && allowed_programs
            .iter()
            .any(|p| rule.application_name.eq_ignore_ascii_case(p))
        && rule.protocol == NET_FW_IP_PROTOCOL_TCP.0
        && rule.local_ports == FIREWALL_PORT
        && matches!(rule.remote_ports.as_str(), "*" | "")
        && matches!(
            rule.remote_addresses.as_str(),
            "100.64.0.0/10" | "100.64.0.0/255.192.0.0"
        )
}

pub fn remove_desk_firewall_with<B: FirewallBackend>(
    backend: &mut B,
    allowed_programs: &[&str],
) -> Result<(), ManageError> {
    let rules = backend.list_matching_rules()?;
    if rules.is_empty() {
        return Ok(());
    }
    if rules.len() != 1 || !is_owned_rule(&rules[0], allowed_programs) {
        return Err(ManageError::access_or_policy(
            "Ambiguous or foreign firewall rule. Preserved.",
        ));
    }
    backend.remove_rule(&rules[0].name)?;
    if !backend.list_matching_rules()?.is_empty() {
        return Err(ManageError::access_or_policy("Firewall rule still present"));
    }
    Ok(())
}

struct Apartment(std::marker::PhantomData<*mut ()>);

impl Apartment {
    fn enter() -> Result<Option<Self>, ManageError> {
        // SAFETY: Non-Send guard balances S_OK / S_FALSE on the calling thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == RPC_E_CHANGED_MODE {
            return Ok(None);
        }
        hr.ok()
            .map_err(|e| ManageError::failed(format!("firewall COM init failed: {e}")))?;
        Ok(Some(Self(std::marker::PhantomData)))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: All COM interfaces in the caller scope are released first.
        unsafe { CoUninitialize() };
    }
}

fn bstr_to_string(value: BSTR) -> String {
    String::from_utf16_lossy(value.as_wide())
}

fn read_rule_info(rule: &INetFwRule, name: String) -> Result<FirewallRuleInfo, ManageError> {
    // SAFETY: The interface lives in the calling COM apartment.
    // Query Protocol before ports because Windows rejects port queries on non-TCP/UDP rules.
    unsafe {
        let protocol = rule
            .Protocol()
            .map_err(|e| ManageError::failed(format!("firewall read protocol failed: {e}")))?;
        let (local_ports, remote_ports) =
            if protocol == NET_FW_IP_PROTOCOL_TCP.0 {
                (
                    bstr_to_string(rule.LocalPorts().map_err(|e| {
                        ManageError::failed(format!("firewall read port failed: {e}"))
                    })?),
                    bstr_to_string(rule.RemotePorts().map_err(|e| {
                        ManageError::failed(format!("firewall read remote port failed: {e}"))
                    })?),
                )
            } else {
                (String::new(), String::new())
            };
        Ok(FirewallRuleInfo {
            name,
            description: bstr_to_string(rule.Description().unwrap_or_default()),
            application_name: bstr_to_string(rule.ApplicationName().unwrap_or_default()),
            direction: rule
                .Direction()
                .map_err(|e| ManageError::failed(format!("firewall read direction failed: {e}")))?
                .0,
            action: rule
                .Action()
                .map_err(|e| ManageError::failed(format!("firewall read action failed: {e}")))?
                .0,
            protocol,
            local_ports,
            remote_ports,
            remote_addresses: bstr_to_string(rule.RemoteAddresses().unwrap_or_default()),
        })
    }
}

fn enumerate_matching(rules: &INetFwRules) -> Result<Vec<FirewallRuleInfo>, ManageError> {
    let mut found = Vec::new();
    // SAFETY: IEnumVARIANT::Next owns each returned VARIANT. Borrow punkVal
    // only for QueryInterface into an owning INetFwRule.
    unsafe {
        let iter: IEnumVARIANT = rules
            ._NewEnum()
            .map_err(|e| ManageError::failed(format!("firewall enum failed: {e}")))?
            .cast()
            .map_err(|e| ManageError::failed(format!("firewall enum cast failed: {e}")))?;
        loop {
            let mut item = VARIANT::default();
            let mut fetched = 0u32;
            let hr = iter.Next(std::slice::from_mut(&mut item), &mut fetched);
            if hr == S_FALSE && fetched == 0 {
                return Ok(found);
            }
            hr.ok()
                .map_err(|e| ManageError::failed(format!("firewall enum step failed: {e}")))?;
            if hr != S_OK || fetched != 1 {
                return Err(ManageError::failed("incomplete firewall enumeration"));
            }
            let raw = &item.as_raw().Anonymous.Anonymous;
            if raw.vt != VT_DISPATCH.0 && raw.vt != VT_UNKNOWN.0 {
                return Err(ManageError::failed("invalid firewall enumeration entry"));
            }
            let rule: INetFwRule = IUnknown::from_raw_borrowed(&raw.Anonymous.punkVal)
                .ok_or_else(|| ManageError::failed("missing firewall COM object"))?
                .cast()
                .map_err(|e| ManageError::failed(format!("firewall rule cast failed: {e}")))?;
            let name = bstr_to_string(
                rule.Name()
                    .map_err(|e| ManageError::failed(format!("firewall read name failed: {e}")))?,
            );
            if is_reserved_rule_name(&name) {
                found.push(read_rule_info(&rule, name)?);
            }
        }
    }
}

pub struct ComFirewallBackend;

fn map_fw_error(context: &str, err: windows::core::Error) -> ManageError {
    if err.code() == E_ACCESSDENIED || err.code() == ERROR_ACCESS_DENIED.to_hresult() {
        ManageError::access_or_policy(format!("{context}: {err}"))
    } else {
        ManageError::failed(format!("{context}: {err}"))
    }
}

impl FirewallBackend for ComFirewallBackend {
    fn list_matching_rules(&mut self) -> Result<Vec<FirewallRuleInfo>, ManageError> {
        let _apartment = Apartment::enter()?;
        // SAFETY: All COM objects drop before `_apartment`.
        let rules = unsafe {
            let policy: INetFwPolicy2 = CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| map_fw_error("firewall policy open failed", e))?;
            let rules = policy
                .Rules()
                .map_err(|e| map_fw_error("firewall rules open failed", e))?;
            enumerate_matching(&rules)?
        };
        Ok(rules)
    }

    fn remove_rule(&mut self, name: &str) -> Result<(), ManageError> {
        let _apartment = Apartment::enter()?;
        // SAFETY: All COM objects drop before `_apartment`.
        unsafe {
            let policy: INetFwPolicy2 = CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| map_fw_error("firewall policy open failed", e))?;
            let rules = policy
                .Rules()
                .map_err(|e| map_fw_error("firewall rules open failed", e))?;
            rules
                .Remove(&BSTR::from(name))
                .map_err(|e| map_fw_error("firewall remove failed", e))?;
        }
        Ok(())
    }
}
