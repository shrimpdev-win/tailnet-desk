use super::*;
use windows::{
    core::{IUnknown, Interface, BSTR, VARIANT},
    Win32::{
        Foundation::{E_ACCESSDENIED, RPC_E_CHANGED_MODE, S_FALSE, S_OK, VARIANT_TRUE},
        NetworkManagement::WindowsFirewall::{
            INetFwPolicy2, INetFwRule, INetFwRules, NetFwPolicy2, NetFwRule,
        },
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
                COINIT_MULTITHREADED, SAFEARRAY,
            },
            Ole::{
                IEnumVARIANT, SafeArrayCreateVector, SafeArrayGetDim, SafeArrayGetElement,
                SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayGetVartype, SafeArrayPutElement,
            },
            Variant::{VT_ARRAY, VT_BSTR, VT_DISPATCH, VT_UNKNOWN, VT_VARIANT},
        },
    },
};

const LEGACY_ID: &str = "TailnetDesk.41730.TCP.v1";

pub(super) fn reserved_name(name: &str) -> bool {
    name.eq_ignore_ascii_case(LEGACY_ID) || name.eq_ignore_ascii_case(FIREWALL_RULE_NAME)
}

fn com(error: windows::core::Error) -> TailnetError {
    if error.code() == E_ACCESSDENIED {
        failure("firewall permission denied")
    } else {
        failure("firewall COM operation failed")
    }
}

struct Apartment(std::marker::PhantomData<*mut ()>);

impl Apartment {
    fn enter() -> Result<Option<Self>, TailnetError> {
        // SAFETY: The non-Send guard balances S_OK and S_FALSE on this thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == RPC_E_CHANGED_MODE {
            return Ok(None);
        }
        hr.ok().map_err(com)?;
        Ok(Some(Self(std::marker::PhantomData)))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: All COM objects in this scope have already been released.
        unsafe { CoUninitialize() }
    }
}

fn text(value: BSTR) -> Result<String, TailnetError> {
    String::from_utf16(value.as_wide()).map_err(|_| foreign())
}

fn interfaces(alias: &str) -> Result<VARIANT, TailnetError> {
    // SAFETY: The owning VARIANT takes the SAFEARRAY immediately. PutElement
    // copies the BSTR variant; VariantClear releases the array on every exit.
    unsafe {
        let array = SafeArrayCreateVector(VT_VARIANT, 0, 1);
        if array.is_null() {
            return Err(failure("interface allocation failed"));
        }
        let mut raw = *VARIANT::default().as_raw();
        raw.Anonymous.Anonymous.vt = (VT_ARRAY | VT_VARIANT).0;
        raw.Anonymous.Anonymous.Anonymous.parray = array.cast();
        let result = VARIANT::from_raw(raw);
        let item = VARIANT::from(alias);
        SafeArrayPutElement(array, &0, std::ptr::from_ref(&item).cast()).map_err(com)?;
        Ok(result)
    }
}

fn alias_from(value: &VARIANT) -> Result<String, TailnetError> {
    // SAFETY: Check the tag, element type and bounds before copying exactly
    // one element into matching owned storage. Never coerce scalars to names.
    unsafe {
        let raw = &value.as_raw().Anonymous.Anonymous;
        if raw.vt != (VT_ARRAY | VT_VARIANT).0 && raw.vt != (VT_ARRAY | VT_BSTR).0 {
            return Err(foreign());
        }
        let array = raw.Anonymous.parray.cast::<SAFEARRAY>();
        if array.is_null() || SafeArrayGetDim(array) != 1 {
            return Err(foreign());
        }
        let ty = SafeArrayGetVartype(array).map_err(com)?;
        let index = SafeArrayGetLBound(array, 1).map_err(com)?;
        if raw.vt != (VT_ARRAY | ty).0 || index != SafeArrayGetUBound(array, 1).map_err(com)? {
            return Err(foreign());
        }
        if ty == VT_BSTR {
            let mut item = BSTR::default();
            SafeArrayGetElement(array, &index, std::ptr::from_mut(&mut item).cast())
                .map_err(com)?;
            return text(item);
        }
        if ty != VT_VARIANT {
            return Err(foreign());
        }
        let mut item = VARIANT::default();
        SafeArrayGetElement(array, &index, std::ptr::from_mut(&mut item).cast()).map_err(com)?;
        if item.as_raw().Anonymous.Anonymous.vt != VT_BSTR.0 {
            return Err(foreign());
        }
        text(BSTR::try_from(&item).map_err(com)?)
    }
}

fn read(rule: &INetFwRule, name: String) -> Result<Rule, TailnetError> {
    // SAFETY: The interface lives in the calling apartment. Read Protocol
    // before ports because Windows rejects port queries for non-TCP/UDP.
    unsafe {
        let protocol = rule.Protocol().map_err(com)?;
        if protocol != NET_FW_IP_PROTOCOL_TCP.0
            || rule.EdgeTraversal().map_err(com)?.as_bool()
            || !rule.ServiceName().map_err(com)?.is_empty()
            || !text(rule.InterfaceTypes().map_err(com)?)?.eq_ignore_ascii_case("All")
        {
            return Err(foreign());
        }
        Ok(Rule {
            name,
            owner: text(rule.Description().map_err(com)?)?,
            program: text(rule.ApplicationName().map_err(com)?)?,
            local: text(rule.LocalAddresses().map_err(com)?)?,
            remote: text(rule.RemoteAddresses().map_err(com)?)?,
            port: text(rule.LocalPorts().map_err(com)?)?,
            remote_port: text(rule.RemotePorts().map_err(com)?)?,
            protocol,
            profile: rule.Profiles().map_err(com)?,
            direction: rule.Direction().map_err(com)?.0,
            action: rule.Action().map_err(com)?.0,
            enabled: rule.Enabled().map_err(com)? == VARIANT_TRUE,
            alias: alias_from(&rule.Interfaces().map_err(com)?)?,
        })
    }
}

/// The reason tells whether a rule that cannot be one of ours has our mark.
fn read_published(rule: &INetFwRule, name: String) -> Result<Rule, TailnetError> {
    read(rule, name).map_err(|error| {
        if !matches!(&error, TailnetError::Firewall(detail) if detail.starts_with("foreign")) {
            return error;
        }
        // SAFETY: The interface lives in the calling apartment.
        let owner = unsafe { rule.Description() }.map_err(com).and_then(text);
        owner.map_or(error, |owner| refused(&owner))
    })
}

fn prepare(ip: Ipv4Addr, owner: &str, alias: &str, exe: &str) -> Result<INetFwRule, TailnetError> {
    // SAFETY: Only configure a detached object. Validate the interface binding
    // and all properties before asking the policy service to publish it.
    unsafe {
        let rule: INetFwRule =
            CoCreateInstance(&NetFwRule, None, CLSCTX_INPROC_SERVER).map_err(com)?;
        rule.SetName(&BSTR::from(FIREWALL_RULE_NAME)).map_err(com)?;
        rule.SetDescription(&BSTR::from(owner)).map_err(com)?;
        rule.SetApplicationName(&BSTR::from(exe)).map_err(com)?;
        rule.SetProtocol(NET_FW_IP_PROTOCOL_TCP.0).map_err(com)?;
        rule.SetLocalPorts(&BSTR::from(DEFAULT_PORT.to_string()))
            .map_err(com)?;
        rule.SetRemotePorts(&BSTR::from("*")).map_err(com)?;
        rule.SetLocalAddresses(&BSTR::from(ip.to_string()))
            .map_err(com)?;
        rule.SetRemoteAddresses(&BSTR::from(TAILNET_CIDR))
            .map_err(com)?;
        rule.SetDirection(NET_FW_RULE_DIR_IN).map_err(com)?;
        rule.SetAction(NET_FW_ACTION_ALLOW).map_err(com)?;
        rule.SetProfiles(NET_FW_PROFILE2_ALL.0).map_err(com)?;
        rule.SetInterfaces(&interfaces(alias)?).map_err(|error| {
            if error.code() == windows::Win32::Foundation::ERROR_NOT_FOUND.to_hresult() {
                TailnetError::TailscaleUnavailable("interface unavailable".into())
            } else {
                com(error)
            }
        })?;
        rule.SetEnabled(VARIANT_TRUE).map_err(com)?;
        let candidate = read(&rule, text(rule.Name().map_err(com)?)?)?;
        if candidate.owner != owner || !candidate.matches(ip, exe, alias) {
            return Err(failure("firewall property roundtrip failed"));
        }
        Ok(rule)
    }
}

type Candidate = (INetFwRule, String);

fn consider(
    found: &mut Option<Candidate>,
    rule: &INetFwRule,
    name: String,
) -> Result<(), TailnetError> {
    if reserved_name(&name) {
        if found.is_some() {
            return Err(foreign());
        }
        *found = Some((rule.clone(), name));
    }
    Ok(())
}

fn query(rules: &INetFwRules) -> Result<Option<Candidate>, TailnetError> {
    let mut found = None;
    // SAFETY: Next owns the returned VARIANT. Borrow the embedded COM pointer
    // only for QueryInterface, which gives the rule its own reference.
    unsafe {
        let iter: IEnumVARIANT = rules._NewEnum().map_err(com)?.cast().map_err(com)?;
        loop {
            let mut item = VARIANT::default();
            let mut fetched = 0;
            let hr = iter.Next(std::slice::from_mut(&mut item), &mut fetched);
            if hr == S_FALSE && fetched == 0 {
                return Ok(found);
            }
            hr.ok().map_err(com)?;
            if hr != S_OK || fetched != 1 {
                return Err(failure("incomplete firewall enumeration"));
            }
            let raw = &item.as_raw().Anonymous.Anonymous;
            if raw.vt != VT_DISPATCH.0 && raw.vt != VT_UNKNOWN.0 {
                return Err(failure("invalid firewall enumeration"));
            }
            let rule: INetFwRule = IUnknown::from_raw_borrowed(&raw.Anonymous.punkVal)
                .ok_or_else(|| failure("missing firewall object"))?
                .cast()
                .map_err(com)?;
            let name = text(rule.Name().map_err(com)?)?;
            consider(&mut found, &rule, name)?;
        }
    }
}

fn check_removal(
    (rule, name): &Candidate,
    owner: &str,
    expected: Option<&Rule>,
) -> Result<(), TailnetError> {
    let listener = listener_path()?;
    let listener = listener.to_string_lossy();
    if let Some(old) = expected {
        let current = read(rule, name.clone())?;
        if current != *old
            || current.owner != owner
            || !current.removable(current.local_ip()?, &listener, &current.alias)?
        {
            return Err(foreign());
        }
        return Ok(());
    }
    // SAFETY: Only inspect the unique candidate in the current apartment.
    // A fresh transaction may have lost its interface filter on publication.
    // Its token must still be removable even when strict readback fails.
    unsafe {
        if name != FIREWALL_RULE_NAME
            || text(rule.Description().map_err(com)?)? != owner
            || !text(rule.ApplicationName().map_err(com)?)?.eq_ignore_ascii_case(&listener)
            || rule.Protocol().map_err(com)? != NET_FW_IP_PROTOCOL_TCP.0
            || !matches!(text(rule.RemotePorts().map_err(com)?)?.as_str(), "" | "*")
        {
            return Err(foreign());
        }
    }
    Ok(())
}

/// The search right before a change can take long, and then nobody waits for the change any
/// more. Undoing what was just added is always fine.
fn still_wanted(began: Instant, expected: Option<&Rule>) -> Result<(), TailnetError> {
    if expected.is_some() && began.elapsed() >= LAST_LOOK_BUDGET {
        return Err(failure("firewall update timed out before apply"));
    }
    Ok(())
}

pub(super) fn execute(op: Operation<'_>) -> Result<Option<Rule>, TailnetError> {
    let _apartment = Apartment::enter()?;
    // SAFETY: No COM interface escapes this apartment. Add and Remove are
    // name-based; enumerate again immediately before either mutation.
    unsafe {
        let policy: INetFwPolicy2 =
            CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER).map_err(com)?;
        let rules = policy.Rules().map_err(com)?;
        match op {
            Operation::Query => {
                return query(&rules)?
                    .map(|(rule, name)| read_published(&rule, name))
                    .transpose()
            }
            Operation::Add(ip, owner, alias) => {
                let rule = prepare(ip, owner, alias, &listener_path()?.to_string_lossy())?;
                if query(&rules)?.is_some() {
                    return Err(foreign());
                }
                rules.Add(&rule).map_err(com)?;
            }
            Operation::Remove(owner, expected) => {
                let began = Instant::now();
                if let Some(current) = query(&rules)? {
                    check_removal(&current, owner, expected)?;
                    still_wanted(began, expected)?;
                    rules.Remove(&BSTR::from(current.1)).map_err(com)?;
                }
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
pub(super) fn dry_run_removal(expected: &Rule) -> Result<(), TailnetError> {
    let _apartment = Apartment::enter()?;
    // SAFETY: Use the production precondition checks without calling Remove.
    let rules = unsafe {
        let policy: INetFwPolicy2 =
            CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER).map_err(com)?;
        policy.Rules().map_err(com)?
    };
    let candidate = query(&rules)?.ok_or_else(foreign)?;
    let _detached = prepare(
        expected.local_ip()?,
        &expected.owner,
        &expected.alias,
        &listener_path()?.to_string_lossy(),
    )?;
    check_removal(&candidate, &expected.owner, Some(expected))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::COINIT_APARTMENTTHREADED;

    // put_Interfaces resolves a real adapter even for an unpublished rule.
    // Resolve the local loopback alias so CI does not require Tailscale.
    fn local_alias() -> String {
        use windows::Win32::NetworkManagement::{
            IpHelper::{
                ConvertInterfaceIndexToLuid, ConvertInterfaceLuidToAlias, GetBestInterface,
            },
            Ndis::NET_LUID_LH,
        };
        let mut index = 0;
        let mut luid = NET_LUID_LH::default();
        let mut name = [0; 257];
        // SAFETY: All output buffers remain writable throughout these calls.
        unsafe {
            assert_eq!(
                GetBestInterface(u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets()), &mut index),
                0
            );
            ConvertInterfaceIndexToLuid(index, &mut luid).ok().unwrap();
            ConvertInterfaceLuidToAlias(&luid, &mut name).ok().unwrap();
        }
        String::from_utf16(&name[..name.iter().position(|v| *v == 0).unwrap()]).unwrap()
    }

    #[test]
    fn detached_rule_roundtrip_and_duplicate_names() {
        let _guard = Apartment::enter().unwrap();
        let _nested = Apartment::enter().unwrap();
        let exe = listener_path().unwrap();
        let rule = prepare(
            Ipv4Addr::new(100, 64, 1, 1),
            "TailnetDesk-v1-0123456789abcdef0123456789abcdef",
            &local_alias(),
            &exe.to_string_lossy(),
        )
        .unwrap();
        let mut found = None;
        consider(&mut found, &rule, "Other".into()).unwrap();
        assert!(found.is_none());
        consider(&mut found, &rule, FIREWALL_RULE_NAME.into()).unwrap();
        for name in [LEGACY_ID.to_lowercase(), FIREWALL_RULE_NAME.to_uppercase()] {
            assert!(consider(&mut found, &rule, name).is_err());
        }
    }

    #[test]
    fn legacy_rule_requires_exact_snapshot_and_cannot_be_rolled_back() {
        let _guard = Apartment::enter().unwrap();
        let owner = "TailnetDesk-v1-0123456789abcdef0123456789abcdef";
        let rule = prepare(
            Ipv4Addr::new(100, 64, 1, 1),
            owner,
            &local_alias(),
            &legacy_listener_path().unwrap().to_string_lossy(),
        )
        .unwrap();
        let mut old = read(&rule, FIREWALL_RULE_NAME.into()).unwrap();
        let candidate = (rule, FIREWALL_RULE_NAME.into());
        assert!(check_removal(&candidate, owner, Some(&old)).is_ok());
        assert!(check_removal(&candidate, owner, None).is_err());
        assert!(check_removal(&candidate, "other", Some(&old)).is_err());
        old.program = listener_path().unwrap().to_string_lossy().into_owned();
        assert!(check_removal(&candidate, owner, Some(&old)).is_err());
    }

    #[test]
    fn a_removal_that_was_prepared_too_slowly_is_not_made() {
        let _guard = Apartment::enter().unwrap();
        let rule = prepare(
            Ipv4Addr::new(100, 64, 1, 1),
            "TailnetDesk-v1-0123456789abcdef0123456789abcdef",
            &local_alias(),
            &listener_path().unwrap().to_string_lossy(),
        )
        .unwrap();
        let rule = read(&rule, FIREWALL_RULE_NAME.into()).unwrap();
        let late = Instant::now().checked_sub(LAST_LOOK_BUDGET).unwrap();
        assert!(still_wanted(Instant::now(), Some(&rule)).is_ok());
        let refused = still_wanted(late, Some(&rule)).unwrap_err().to_string();
        assert!(refused.contains("timed out before apply"));
        assert!(still_wanted(late, None).is_ok());
    }

    #[test]
    fn only_new_transaction_can_undo_interface_drift() {
        let _guard = Apartment::enter().unwrap();
        let exe = listener_path().unwrap();
        let owner = "TailnetDesk-v1-0123456789abcdef0123456789abcdef";
        let rule = prepare(
            Ipv4Addr::new(100, 64, 1, 1),
            owner,
            &local_alias(),
            &exe.to_string_lossy(),
        )
        .unwrap();
        let old = read(&rule, FIREWALL_RULE_NAME.into()).unwrap();
        // SAFETY: This object is detached and never added to the machine policy.
        unsafe { rule.SetInterfaces(&VARIANT::default()).unwrap() };
        let candidate = (rule, FIREWALL_RULE_NAME.into());
        assert!(check_removal(&candidate, owner, Some(&old)).is_err());
        assert!(check_removal(&candidate, "other", None).is_err());
        assert!(check_removal(&candidate, owner, None).is_ok());
    }

    #[test]
    fn a_rule_of_ours_that_lost_its_interface_is_told_from_a_foreign_one() {
        let _guard = Apartment::enter().unwrap();
        let exe = listener_path().unwrap();
        let rule = prepare(
            Ipv4Addr::new(100, 64, 1, 1),
            "TailnetDesk-v1-0123456789abcdef0123456789abcdef",
            &local_alias(),
            &exe.to_string_lossy(),
        )
        .unwrap();
        let look = || read_published(&rule, FIREWALL_RULE_NAME.into()).map(drop);
        assert!(look().is_ok());
        // SAFETY: This object is detached and never added to the machine policy.
        unsafe { rule.SetInterfaces(&VARIANT::default()).unwrap() };
        let error = look().unwrap_err().to_string();
        assert!(error.contains(FIREWALL_OWN_RULE_CHANGED), "{error}");
        // SAFETY: As above.
        unsafe { rule.SetDescription(&BSTR::from("other")).unwrap() };
        assert_eq!(
            look().unwrap_err().to_string(),
            foreign().to_string(),
            "somebody else's"
        );
    }

    #[test]
    fn sta_remains_owned_by_caller() {
        std::thread::spawn(|| {
            // SAFETY: Balance the fresh thread's STA even across the MTA probe.
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
                .ok()
                .unwrap();
            let _guard = Apartment(std::marker::PhantomData);
            assert!(Apartment::enter().unwrap().is_none());
            assert!(Apartment::enter().unwrap().is_none());
        })
        .join()
        .unwrap();
    }

    #[test]
    fn require_exactly_one_interface() {
        use windows::{core::w, Win32::System::Variant::InitVariantFromStringArray};
        assert!(alias_from(&VARIANT::default()).is_err());
        assert!(alias_from(&VARIANT::from("Tailscale")).is_err());
        assert_eq!(
            alias_from(&interfaces("회사 터널").unwrap()).unwrap(),
            "회사 터널"
        );
        // SAFETY: These static strings are NUL-terminated and copied by the API.
        unsafe {
            let one = InitVariantFromStringArray(&[w!("Tailscale")]).unwrap();
            let two = InitVariantFromStringArray(&[w!("Tailscale"), w!("Ethernet")]).unwrap();
            assert_eq!(alias_from(&one).unwrap(), "Tailscale");
            assert!(alias_from(&two).is_err());
        }
    }
}
