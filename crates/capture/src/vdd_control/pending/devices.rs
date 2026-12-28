//! The driver's PnP tree remains readable without opening a desktop. Never persist
//! a DEVINST: the same number can identify a different device after a restart.
use super::{adapter_key, Key};
use crate::{
    display,
    topology::{self, Connector},
    vdd_control::MAX_MANAGED,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use windows::{
    core::{HSTRING, PCWSTR},
    Win32::Devices::{DeviceAndDriverInstallation::*, Display::GUID_DEVINTERFACE_MONITOR},
};

#[derive(PartialEq, Eq)]
struct Monitor {
    interface: String,
    instance: String,
}

pub(super) struct Devices {
    adapter: String,
    monitors: Vec<Monitor>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Roster {
    #[serde(deserialize_with = "roster_count")]
    count: usize,
    digest: Key,
}

fn roster_count<'de, D: serde::Deserializer<'de>>(input: D) -> Result<usize, D::Error> {
    let count = usize::deserialize(input)?;
    (1..=MAX_MANAGED)
        .contains(&count)
        .then_some(count)
        .ok_or_else(|| serde::de::Error::custom("invalid monitor count"))
}

#[derive(Serialize, Deserialize, Clone, Eq, PartialEq)]
pub(super) struct Addition([u8; 32]);

fn only_adapter(driver: &display::Driver) -> Option<u32> {
    if driver.restart || driver.ready_nodes.len() != 1 {
        return None;
    }
    driver.ready_nodes.iter().next().copied()
}

fn started(status: CM_DEVNODE_STATUS_FLAGS, problem: CM_PROB) -> bool {
    const UNSTABLE: u32 = DN_HAS_PROBLEM.0
        | DN_NEED_RESTART.0
        | DN_DEVICE_DISCONNECTED.0
        | DN_QUERY_REMOVE_PENDING.0
        | DN_QUERY_REMOVE_ACTIVE.0
        | DN_WILL_BE_REMOVED.0;
    status.contains(DN_STARTED) && status.0 & UNSTABLE == 0 && problem.0 == 0
}

fn require_started(node: u32) -> Option<()> {
    let (mut status, mut problem) = (Default::default(), Default::default());
    // SAFETY: node is from SetupAPI or CM; both outputs are writable.
    let result = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, node, 0) };
    (result == CR_SUCCESS && started(status, problem)).then_some(())
}

fn adapter_node() -> Option<(u32, String)> {
    let node = only_adapter(&display::driver().ok()?)?;
    let instance = topology::device_instance(node).ok()?;
    require_started(node)?;
    Some((node, instance))
}

type Children = ([u32; MAX_MANAGED], usize);

fn child_nodes(parent: u32) -> Result<Children, &'static str> {
    let mut child = 0;
    // SAFETY: parent is the sole ready MttVDD node; child is writable.
    match unsafe { CM_Get_Child(&mut child, parent, 0) } {
        CR_SUCCESS => {}
        CR_NO_SUCH_DEVNODE => return Err("growthNoChildren"),
        _ => return Err("growthRosterUnstable"),
    }
    let mut nodes = [0; MAX_MANAGED];
    for i in 0..MAX_MANAGED {
        if nodes.contains(&child) {
            return Err("growthRosterUnstable");
        }
        nodes[i] = child;
        // SAFETY: nodes[i] is the preceding CM result, and child is writable.
        match unsafe { CM_Get_Sibling(&mut child, nodes[i], 0) } {
            CR_SUCCESS => {}
            CR_NO_SUCH_DEVNODE => {
                nodes[..=i].sort_unstable();
                return Ok((nodes, i + 1));
            }
            _ => return Err("growthRosterUnstable"),
        }
    }
    Err("growthRosterCount")
}

fn active_link(node: u32, mapped: u32, flags: u32) -> bool {
    mapped == node && flags & (SPINT_ACTIVE | SPINT_REMOVED) == SPINT_ACTIVE
}

fn monitor(parent: u32, node: u32) -> Option<Monitor> {
    let mut actual = 0;
    // SAFETY: node is from the child enumeration and actual is writable.
    if unsafe { CM_Get_Parent(&mut actual, node, 0) } != CR_SUCCESS || actual != parent {
        return None;
    }
    require_started(node)?;
    let instance = topology::device_instance(node).ok()?;
    let id = HSTRING::from(instance.as_str());
    // A single monitorDevicePath (128 WCHARs including NUL) plus the MULTI_SZ terminator.
    let mut paths = [0u16; 129];
    // SAFETY: id is nonempty and terminated, and the binding passes the buffer length.
    if unsafe {
        CM_Get_Device_Interface_ListW(
            &GUID_DEVINTERFACE_MONITOR,
            PCWSTR(id.as_ptr()),
            &mut paths,
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        )
    } != CR_SUCCESS
    {
        return None;
    }
    let end = paths.iter().position(|&c| c == 0)?;
    if end == 0 || paths.get(end + 1) != Some(&0) {
        return None;
    }
    let (mapped, flags) = display::interface_node_and_flags(&paths).ok()?;
    if !active_link(node, mapped, flags) {
        return None;
    }
    let mut interface = String::from_utf16(&paths[..end]).ok()?;
    interface.make_ascii_lowercase();
    Some(Monitor {
        interface,
        instance,
    })
}

impl Devices {
    fn observe(
        matches: impl FnOnce(&str) -> bool,
        expected: Option<usize>,
    ) -> Result<Self, &'static str> {
        Self::observe_with(matches, expected, adapter_node, child_nodes, monitor)
    }

    fn observe_with(
        matches: impl FnOnce(&str) -> bool,
        expected: Option<usize>,
        mut driver: impl FnMut() -> Option<(u32, String)>,
        mut children: impl FnMut(u32) -> Result<Children, &'static str>,
        mut read: impl FnMut(u32, u32) -> Option<Monitor>,
    ) -> Result<Self, &'static str> {
        let first = driver().ok_or("growthNoParent")?;
        if !matches(&first.1) {
            return Err("growthOtherParent");
        }
        let parent = first.0;
        let roster = children(parent)?;
        // While waiting for publication, don't probe every old link on each poll.
        if expected.is_some_and(|n| n != roster.1) {
            return Err("growthRosterCount");
        }
        let nodes = &roster.0[..roster.1];
        let mut monitors = Vec::with_capacity(nodes.len());
        for &node in nodes {
            monitors.push(read(parent, node).ok_or("growthChildPending")?);
        }
        // CM has no atomic tree snapshot. Check the same links, then close the
        // observation by re-enumerating the child set and the sole ready parent.
        for (&node, seen) in nodes.iter().zip(&monitors).rev() {
            if read(parent, node).as_ref() != Some(seen) {
                return Err("growthRosterUnstable");
            }
        }
        if children(parent) != Ok(roster) || driver().as_ref() != Some(&first) {
            return Err("growthRosterUnstable");
        }
        Self::checked(first.1, monitors).ok_or("growthRosterUnstable")
    }

    fn checked(adapter: String, mut monitors: Vec<Monitor>) -> Option<Self> {
        let valid = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_graphic());
        if !valid(&adapter) || !(1..=MAX_MANAGED).contains(&monitors.len()) {
            return None;
        }
        for (i, m) in monitors.iter().enumerate() {
            if !valid(&m.instance)
                || !valid(&m.interface)
                || monitors[..i]
                    .iter()
                    .any(|p| p.instance == m.instance || p.interface == m.interface)
            {
                return None;
            }
        }
        monitors.sort_unstable_by(|a, b| a.interface.cmp(&b.interface));
        Some(Self { adapter, monitors })
    }

    pub(super) fn read<'a>(
        adapter: &str,
        active: impl Iterator<Item = &'a Connector>,
    ) -> Option<Self> {
        let now = Self::observe(|id| id == adapter, None).ok()?;
        now.covers(active.map(|c| c.device.as_str())).then_some(now)
    }

    fn covers<'a>(&self, active: impl Iterator<Item = &'a str>) -> bool {
        let mut paths: Vec<_> = active.collect();
        paths.sort_unstable();
        self.monitors.iter().map(|m| m.interface.as_str()).eq(paths)
    }

    pub(super) fn roster(&self) -> Roster {
        Roster {
            count: self.monitors.len(),
            digest: self.digest(None, self.monitors.iter()),
        }
    }

    pub(super) fn sole_addition(&self) -> Option<Addition> {
        let expected = self.monitors.len() + 1;
        let now = Self::observe(|id| id == self.adapter, Some(expected)).ok()?;
        self.added_in(&now)
    }

    fn added_in(&self, now: &Self) -> Option<Addition> {
        if self.adapter != now.adapter
            || now.monitors.len() != self.monitors.len() + 1
            || !self.monitors.iter().all(|m| now.monitors.contains(m))
        {
            return None;
        }
        let added = now.monitors.iter().find(|m| !self.monitors.contains(m))?;
        Some(now.proof(added))
    }

    // Bind the new instance to its parent and every interface/instance pair.
    fn proof(&self, added: &Monitor) -> Addition {
        Addition(self.digest(Some(&added.instance), self.monitors.iter()))
    }

    // Checked identifiers cannot contain the separator. An addition has one
    // more field than a roster with the same links. Only the digest leaves here.
    fn digest<'a>(&self, added: Option<&str>, links: impl Iterator<Item = &'a Monitor>) -> Key {
        let mut hash = Sha256::new();
        let mut put = |id: &str| {
            hash.update(id);
            hash.update([0]);
        };
        put(&self.adapter);
        if let Some(instance) = added {
            put(instance);
        }
        for m in links {
            put(&m.interface);
            put(&m.instance);
        }
        hash.finalize().into()
    }
}

impl Roster {
    pub(super) fn observe_logout(&self, adapter: &Key) -> Result<Option<Addition>, &'static str> {
        // Both outcomes must describe the same tree, never a later arrival.
        let now = Devices::observe(|id| adapter_key(id) == *adapter, None)?;
        self.classify(&now)
    }

    fn classify(&self, now: &Devices) -> Result<Option<Addition>, &'static str> {
        if now.monitors.len() == self.count {
            return (now.roster() == *self)
                .then_some(None)
                .ok_or("growthRosterDiverged");
        }
        if now.monitors.len() != self.count + 1 {
            return Err("growthRosterCount");
        }
        // Removing exactly one pair must reproduce the entire sorted starter
        // roster. Neither the arrival order nor a count delta identifies it.
        let mut matches = now.monitors.iter().filter(|&candidate| {
            let prior = now.monitors.iter().filter(|&m| m != candidate);
            now.digest(None, prior) == self.digest
        });
        let added = matches.next().ok_or("growthRosterDiverged")?;
        if matches.next().is_some() {
            return Err("growthRosterDiverged");
        }
        Ok(Some(now.proof(added)))
    }
}

impl Addition {
    pub(super) fn matches(&self, adapter: &str, added: &Connector) -> bool {
        Devices::observe(|id| id == adapter, None)
            .is_ok_and(|now| self.matches_in(&now, &added.device))
    }

    fn matches_in(&self, now: &Devices, interface: &str) -> bool {
        now.monitors
            .iter()
            .any(|m| m.interface == interface && now.proof(m) == *self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn devices(adapter: &str, pairs: &[(&str, &str)]) -> Option<Devices> {
        let monitors = pairs
            .iter()
            .map(|&(interface, instance)| Monitor {
                interface: interface.into(),
                instance: instance.into(),
            })
            .collect();
        Devices::checked(adapter.into(), monitors)
    }

    #[test]
    fn transient_or_foreign_children_and_ambiguous_drivers_are_not_evidence() {
        let mut driver = display::Driver::default();
        assert_eq!(only_adapter(&driver), None);
        driver.ready_nodes.insert(7);
        assert_eq!(only_adapter(&driver), Some(7));
        driver.restart = true;
        assert_eq!(only_adapter(&driver), None);
        driver.restart = false;
        driver.ready_nodes.insert(8);
        assert_eq!(only_adapter(&driver), None);
        let healthy = CM_PROB::default();
        assert!(started(DN_STARTED, healthy));
        assert!(!started(Default::default(), healthy));
        assert!(!started(DN_STARTED, CM_PROB_NEED_RESTART));
        for flag in [
            DN_HAS_PROBLEM,
            DN_NEED_RESTART,
            DN_DEVICE_DISCONNECTED,
            DN_QUERY_REMOVE_PENDING,
            DN_QUERY_REMOVE_ACTIVE,
            DN_WILL_BE_REMOVED,
        ] {
            assert!(!started(DN_STARTED | flag, healthy));
        }
        assert!(active_link(7, 7, SPINT_ACTIVE | SPINT_DEFAULT));
        assert!(!active_link(7, 8, SPINT_ACTIVE));
        assert!(!active_link(7, 7, SPINT_DEFAULT));
        assert!(!active_link(7, 7, SPINT_ACTIVE | SPINT_REMOVED));
    }

    #[test]
    fn issued_growth_distinguishes_unavailable_parent_children_and_links() {
        let observe = |parent: Option<&str>, children| {
            Devices::observe_with(
                |id| adapter_key(id) == adapter_key("p"),
                None,
                || parent.map(|id| (7, id.to_owned())),
                |_| children,
                |_, _| None,
            )
            .err()
        };
        let mut nodes = [0; MAX_MANAGED];
        nodes[0] = 11;
        let ready = Ok((nodes, 1));
        assert_eq!(observe(None, ready), Some("growthNoParent"));
        assert_eq!(observe(Some("q"), ready), Some("growthOtherParent"));
        assert_eq!(
            observe(Some("p"), Err("growthNoChildren")),
            Some("growthNoChildren")
        );
        assert_eq!(observe(Some("p"), ready), Some("growthChildPending"));
    }

    #[test]
    fn interrupted_growth_rejects_a_tree_that_changes_during_observation() {
        let observe = |parent: Option<(u32, &str)>, nodes: &[u32], link: (&str, &str)| {
            let mut parents = [Some((7, "p")), parent].into_iter();
            let mut rosters = [&[11][..], nodes].into_iter();
            let mut links = [("a", "1"), link].into_iter();
            Devices::observe_with(
                |id| adapter_key(id) == adapter_key("p"),
                Some(1),
                || {
                    let (node, id) = parents.next()??;
                    Some((node, id.into()))
                },
                |_| {
                    let ids = rosters.next().ok_or("growthNoChildren")?;
                    let mut set = [0; MAX_MANAGED];
                    set[..ids.len()].copy_from_slice(ids);
                    Ok((set, ids.len()))
                },
                |_, _| {
                    let (interface, instance) = links.next()?;
                    Some(Monitor {
                        interface: interface.into(),
                        instance: instance.into(),
                    })
                },
            )
        };
        let parent = Some((7, "p"));
        let link = ("a", "1");
        assert!(observe(parent, &[11], link).is_ok());
        let unstable = Some("growthRosterUnstable");
        assert_eq!(observe(None, &[11], link).err(), unstable);
        assert_eq!(observe(Some((8, "p")), &[11], link).err(), unstable);
        assert_eq!(observe(Some((7, "q")), &[11], link).err(), unstable);
        assert_eq!(observe(parent, &[12], link).err(), unstable);
        assert_eq!(observe(parent, &[11, 12], link).err(), unstable);
        assert_eq!(observe(parent, &[11], ("b", "1")).err(), unstable);
        assert_eq!(observe(parent, &[11], ("a", "2")).err(), unstable);
    }

    #[test]
    fn each_active_interface_must_account_for_exactly_one_child() {
        let old = devices("p", &[("b", "2"), ("a", "1")]).unwrap();
        assert!(old.covers(["b", "a"].into_iter()));
        assert!(!old.covers(["a"].into_iter()));
        assert!(!old.covers(["b", "b"].into_iter()));
        assert!(!old.covers(["a", "c"].into_iter()));
        assert!(devices("p", &[]).is_none());
        for other in [("a", "2"), ("b", "1"), ("", "2"), ("b", " ")] {
            assert!(devices("p", &[("a", "1"), other]).is_none());
        }
    }

    #[test]
    fn issued_growth_persists_only_bounded_roster_evidence() {
        use super::super::{tests::before, IssuedGrowth, Witness};

        let witness = Witness {
            before: before(&[1]),
            devices: devices("driver", &[("panel-1", "child-id")]).unwrap(),
        };
        let receipt = witness.issued();
        let encoded = serde_json::to_string(&receipt).unwrap();
        for id in ["driver", "panel-1", "child-id"] {
            assert!(!encoded.contains(id));
        }
        assert!(serde_json::from_str::<IssuedGrowth>(&encoded).unwrap() == receipt);
        let mut data = serde_json::to_value(&receipt).unwrap();
        for count in [0, MAX_MANAGED + 1] {
            data["roster"]["count"] = count.into();
            assert!(serde_json::from_value::<IssuedGrowth>(data.clone()).is_err());
        }
        data["roster"]["count"] = 1.into();
        data["roster"]["unexpected"] = true.into();
        assert!(serde_json::from_value::<IssuedGrowth>(data.clone()).is_err());
        data["roster"] = serde_json::to_value(&receipt.roster).unwrap();
        data["unexpected"] = true.into();
        assert!(serde_json::from_value::<IssuedGrowth>(data).is_err());
    }

    #[test]
    fn issued_growth_requires_one_new_pair_and_the_exact_starter_roster() {
        let old = devices("p", &[("c", "3"), ("a", "1")]).unwrap();
        let roster = old.roster();
        let reordered = devices("p", &[("a", "1"), ("c", "3")]).unwrap();
        assert!(matches!(roster.classify(&reordered), Ok(None)));

        let grown = devices("p", &[("c", "3"), ("b", "2"), ("a", "1")]).unwrap();
        let proof = roster.classify(&grown).unwrap().unwrap();
        assert!(old.added_in(&grown).unwrap() == proof);
        assert!(proof.matches_in(&grown, "b"));
        assert!(!proof.matches_in(&grown, "a"));
        for other in [
            devices("q", &[("a", "1"), ("c", "3")]).unwrap(),
            devices("p", &[("a", "1"), ("c", "4")]).unwrap(),
            devices("q", &[("a", "1"), ("b", "2"), ("c", "3")]).unwrap(),
            devices("p", &[("a", "3"), ("b", "2"), ("c", "1")]).unwrap(),
            devices("p", &[("a", "1"), ("b", "2"), ("d", "3")]).unwrap(),
            devices("p", &[("a", "1"), ("b", "2"), ("c", "4")]).unwrap(),
        ] {
            assert_eq!(roster.classify(&other).err(), Some("growthRosterDiverged"));
            assert!(!proof.matches_in(&other, "b"));
        }
        for other in [
            devices("p", &[("a", "1")]).unwrap(),
            devices("p", &[("a", "1"), ("b", "2"), ("c", "3"), ("d", "4")]).unwrap(),
        ] {
            assert_eq!(roster.classify(&other).err(), Some("growthRosterCount"));
            assert!(!proof.matches_in(&other, "b"));
        }
    }

    #[test]
    fn interrupted_growth_binds_only_the_new_child_and_all_survivors() {
        let old = devices("p", &[("a", "1")]).unwrap();
        let grown = devices("p", &[("b", "2"), ("a", "1")]).unwrap();
        let proof = old.added_in(&grown).unwrap();
        let rebooted = devices("p", &[("a", "1"), ("b", "2")]).unwrap();
        assert!(proof.matches_in(&rebooted, "b"));
        assert!(!proof.matches_in(&rebooted, "a"));
        let replaced = devices("p", &[("a", "1"), ("b", "3")]).unwrap();
        assert!(!proof.matches_in(&replaced, "b"));
        assert!(old.added_in(&old).is_none());
        for other in [
            devices("q", &[("a", "1"), ("b", "2")]).unwrap(),
            devices("p", &[("a", "2"), ("b", "1")]).unwrap(),
            devices("p", &[("a", "3"), ("b", "2")]).unwrap(),
            devices("p", &[("a", "1"), ("b", "2"), ("c", "3")]).unwrap(),
        ] {
            assert!(old.added_in(&other).is_none());
            assert!(!proof.matches_in(&other, "b"));
        }
    }
}
