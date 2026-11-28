// SPDX-License-Identifier: GPL-3.0-or-later
//! The MAC fence: `table bridge xdebbie_fence` (docs/network/mesh.md, "The
//! MAC fence").
//!
//! A second copy of a VM (xdebbie#64: a box that drove another box's VMs
//! on its own libvirt) has the same MAC and the same address as the first,
//! so whatever it sends competes with the real VM. The fence keeps such a
//! copy off the overlay, from the box that owns the VM and, when asked,
//! from the box the copy runs on. It knows who owns a VM from this box's
//! own store: a VM's MAC comes from its id (`Vm::mac`), not from its box,
//! so there is nothing in the MAC itself to check.
//!
//! On the overlay bridge, before the bridge learns or forwards a frame:
//!
//! 1. **From a tunnel** (`gnv-bN`), a source MAC of a VM this box's store
//!    places here is dropped: that VM runs here, so a frame carrying its
//!    MAC from another box is a copy or a spoof. So is a box's bridge MAC
//!    (`52:54:00:23:MM:fe`) arriving from any tunnel but `gnv-bMM`. Always
//!    on unless `fence = "off"`.
//! 2. **From a local port** (a VM tap), a source MAC that is not one of this
//!    box's VMs is logged (`fence = "log"`, the default) or logged and
//!    dropped (`fence = "drop"`). Log first: a guest that sends other
//!    source MACs (nested bridges, VRRP virtual MACs) would lose them.
//!
//! VMs that are moving are let through both rules: a VM migrating to or
//! from this box (`migrate_to`), and a VM the leader just told this box to
//! expect ([`Expect`]: it is about to start here, or to arrive or leave by
//! live migration) until this box's store agrees, or for [`EXPECT_TTL`].

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use xdebbie_core::{Vm, VmPhase};

use super::model::{MeshSpec, bridge_mac, tunnel_name};

/// The bridge-family table the fence owns.
pub const FENCE_TABLE: &str = "xdebbie_fence";
/// Prefix of the fence's kernel log lines (`journalctl -k -g xdebbie-fence`).
pub const LOG_PREFIX: &str = "xdebbie-fence: ";
/// An expectation the store never confirms lapses after this.
pub const EXPECT_TTL: Duration = Duration::from_secs(15 * 60);

/// `[mesh] fence`: what happens to frames from local VMs whose source MAC
/// is not one of this box's VMs. Rule 1 (tunnels) is on unless `Off`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FenceMode {
    /// No fence table at all.
    Off,
    /// Tunnels checked; local VMs' foreign MACs logged.
    #[default]
    Log,
    /// Tunnels checked; local VMs' foreign MACs logged and dropped.
    Drop,
}

/// Who owns which VM MAC, as this box's store says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ownership {
    /// VMs placed on one of this box's hosts and not migrating.
    pub here: BTreeSet<String>,
    /// VMs migrating to or from one of this box's hosts.
    pub moving: BTreeSet<String>,
    /// Every other VM the store knows of.
    pub elsewhere: BTreeSet<String>,
}

impl Ownership {
    /// From the store's VMs; `mine` are this box's `[[hosts]]` names.
    pub fn of<'a>(vms: impl IntoIterator<Item = &'a Vm>, mine: &[String]) -> Self {
        let mut o = Self::default();
        let is_mine = |h: &Option<String>| h.as_ref().is_some_and(|h| mine.contains(h));
        for v in vms {
            let mac = v.mac();
            if is_mine(&v.migrate_to)
                || (is_mine(&v.host) && (v.phase == VmPhase::Migrating || v.migrate_to.is_some()))
            {
                o.moving.insert(mac);
            } else if is_mine(&v.host) {
                o.here.insert(mac);
            } else {
                o.elsewhere.insert(mac);
            }
        }
        o
    }
}

/// Why the leader told this box to expect a VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Expect {
    /// It is about to start here, or to arrive here by migration: let its
    /// frames out of the local taps before the store says it is ours.
    Arriving,
    /// It is about to leave by migration: let its frames in from the
    /// tunnels before the store says it is elsewhere.
    Leaving,
}

impl Expect {
    /// Has the store caught up, so the expectation can go?
    pub fn settled(self, mac: &str, o: &Ownership) -> bool {
        match self {
            Expect::Arriving => o.here.contains(mac),
            Expect::Leaving => o.elsewhere.contains(mac),
        }
    }
}

/// MACs that pass both rules whatever the store says, and why.
pub type Expected = BTreeMap<String, Expect>;

/// The table for `spec`, or `None` when the fence is off.
///
/// Sets are rendered sorted, so the same inputs give the same text and the
/// manager re-applies only on a change.
pub fn render(spec: &MeshSpec, own: &Ownership, expected: &Expected) -> Option<String> {
    if spec.fence == FenceMode::Off {
        return None;
    }
    let in_transit = |m: &String| own.moving.contains(m) || expected.contains_key(m);
    let local_ok: BTreeSet<&String> = own
        .here
        .iter()
        .chain(own.moving.iter())
        .chain(expected.keys())
        .collect();
    let tunnel_deny: BTreeSet<&String> = own.here.iter().filter(|m| !in_transit(m)).collect();
    let bridge = quote(&spec.bridge());
    let mut boxes: BTreeSet<u8> = spec.peers.iter().map(|p| p.box_id).collect();
    boxes.insert(spec.box_id);
    let vm_macs: BTreeSet<&String> = own
        .here
        .iter()
        .chain(&own.moving)
        .chain(&own.elsewhere)
        .collect();

    let mut t = format!("table bridge {FENCE_TABLE} {{\n");
    t += &set("local_ok", &local_ok);
    t += &set("tunnel_deny", &tunnel_deny);
    t += "  chain prerouting {\n    type filter hook prerouting priority -200; policy accept;\n";
    t += &format!(
        "    meta ibrname {bridge} iifname \"gnv-b*\" ether saddr @tunnel_deny counter drop\n"
    );
    for p in &spec.peers {
        // Another box's bridge MAC only ever comes from that box's tunnel;
        // a VM whose id-derived MAC happens to equal one is let be.
        let spoofed: Vec<String> = boxes
            .iter()
            .filter(|b| **b != p.box_id)
            .map(|b| bridge_mac(*b))
            .filter(|m| !vm_macs.contains(m))
            .collect();
        if !spoofed.is_empty() {
            t += &format!(
                "    meta ibrname {bridge} iifname {} ether saddr {{ {} }} counter drop\n",
                quote(&tunnel_name(p.box_id)),
                spoofed.join(", ")
            );
        }
    }
    t += &format!(
        "    meta ibrname {bridge} iifname != \"gnv-b*\" ether saddr != @local_ok limit rate 5/second burst 20 packets log prefix \"{LOG_PREFIX}\" level warn\n"
    );
    if spec.fence == FenceMode::Drop {
        t += &format!(
            "    meta ibrname {bridge} iifname != \"gnv-b*\" ether saddr != @local_ok counter drop\n"
        );
    }
    t += "  }\n}\n";
    Some(t)
}

fn set(name: &str, macs: &BTreeSet<&String>) -> String {
    if macs.is_empty() {
        return format!("  set {name} {{\n    type ether_addr\n  }}\n");
    }
    let list: Vec<&str> = macs.iter().map(|m| m.as_str()).collect();
    format!(
        "  set {name} {{\n    type ether_addr\n    elements = {{ {} }}\n  }}\n",
        list.join(", ")
    )
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::model::{NetworkSpec, PeerSpec};

    fn golden(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    fn spec(fence: FenceMode) -> MeshSpec {
        let peer = |b: u8| -> PeerSpec {
            serde_json::from_value(serde_json::json!({"box": b, "remote": format!("10.22.{b}.1")}))
                .unwrap()
        };
        MeshSpec {
            box_id: 0,
            networks: vec![NetworkSpec {
                bridge: "virbr-xdebbie".into(),
                vni: 23,
            }],
            peers: vec![peer(5), peer(7)],
            fence,
            ..Default::default()
        }
    }

    fn vm(id: &str, host: Option<&str>, phase: &str, to: Option<&str>) -> Vm {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "spec": {"name": "v", "image": "i", "vcpus": 1, "memoryMib": 512, "diskGib": 10},
            "phase": phase, "power": "On", "host": host, "migrateTo": to,
            "created": "2026-01-01T00:00:00Z", "updated": "2026-01-01T00:00:00Z"
        }))
        .unwrap()
    }

    /// box0 : two VMs of its own, one arriving from box5, one
    /// of box5's, and a new VM the leader told it to expect.
    fn box0() -> (Ownership, Expected) {
        let vms = [
            vm(
                "aa010001-0000-4000-8000-000000000001",
                Some("box0"),
                "Running",
                None,
            ),
            vm(
                "aa020002-0000-4000-8000-000000000002",
                Some("box0"),
                "Stopped",
                None,
            ),
            vm(
                "bb030003-0000-4000-8000-000000000003",
                Some("box5"),
                "Migrating",
                Some("box0"),
            ),
            vm(
                "cc040004-0000-4000-8000-000000000004",
                Some("box5"),
                "Running",
                None,
            ),
        ];
        let own = Ownership::of(&vms, &["box0".to_string()]);
        let expected = Expected::from([("52:54:00:dd:00:05".to_string(), Expect::Arriving)]);
        (own, expected)
    }

    #[test]
    fn ownership_sorts_vms_by_where_the_store_puts_them() {
        let (own, _) = box0();
        let set = |v: &[&str]| {
            v.iter()
                .map(|s| s.to_string())
                .collect::<BTreeSet<String>>()
        };
        assert_eq!(own.here, set(&["52:54:00:aa:01:00", "52:54:00:aa:02:00"]));
        assert_eq!(own.moving, set(&["52:54:00:bb:03:00"]));
        assert_eq!(own.elsewhere, set(&["52:54:00:cc:04:00"]));
        // the source side of the same migration sees it moving too
        let src = Ownership::of(
            &[vm(
                "bb030003-0000-4000-8000-000000000003",
                Some("box5"),
                "Migrating",
                Some("box0"),
            )],
            &["box5".to_string()],
        );
        assert_eq!(src.moving, set(&["52:54:00:bb:03:00"]));
    }

    #[test]
    fn golden_log_mode() {
        let (own, exp) = box0();
        assert_eq!(
            render(&spec(FenceMode::Log), &own, &exp).unwrap(),
            golden("nft-fence-log.golden")
        );
    }

    #[test]
    fn golden_drop_mode() {
        let (own, exp) = box0();
        assert_eq!(
            render(&spec(FenceMode::Drop), &own, &exp).unwrap(),
            golden("nft-fence-drop.golden")
        );
    }

    #[test]
    fn off_renders_nothing() {
        let (own, exp) = box0();
        assert!(render(&spec(FenceMode::Off), &own, &exp).is_none());
    }

    /// A fresh box with no VMs yet: empty sets, still valid nft.
    #[test]
    fn empty_sets_have_no_elements_line() {
        let t = render(
            &spec(FenceMode::Log),
            &Ownership::default(),
            &Expected::new(),
        )
        .unwrap();
        assert!(
            t.contains("  set local_ok {\n    type ether_addr\n  }\n"),
            "{t}"
        );
        assert!(!t.contains("elements = {  }"), "{t}");
    }

    /// A VM migrating here, and one the leader said to expect, pass the
    /// tunnel rule (they still run elsewhere) and the local rule (they are
    /// about to run here); this box's settled VMs only pass the local one.
    #[test]
    fn moving_and_expected_vms_pass_both_rules() {
        let (mut own, mut exp) = box0();
        own.here.insert("52:54:00:ee:00:06".into());
        exp.insert("52:54:00:ee:00:06".into(), Expect::Leaving);
        let t = render(&spec(FenceMode::Drop), &own, &exp).unwrap();
        let deny = t
            .split("set tunnel_deny")
            .nth(1)
            .unwrap()
            .split('}')
            .next()
            .unwrap()
            .to_string();
        assert!(deny.contains("52:54:00:aa:01:00"), "{deny}");
        for m in [
            "52:54:00:bb:03:00",
            "52:54:00:dd:00:05",
            "52:54:00:ee:00:06",
        ] {
            assert!(!deny.contains(m), "{m} in {deny}");
        }
    }

    /// The spoof rule never lists a MAC that one of the store's VMs has.
    #[test]
    fn a_vm_mac_that_looks_like_a_bridge_mac_is_not_dropped() {
        let (mut own, exp) = box0();
        own.elsewhere.insert(bridge_mac(7));
        let t = render(&spec(FenceMode::Log), &own, &exp).unwrap();
        let line = t
            .lines()
            .find(|l| l.contains("\"gnv-b5\" ether saddr {"))
            .unwrap();
        assert!(!line.contains(&bridge_mac(7)), "{line}");
        assert!(line.contains(&bridge_mac(0)), "{line}");
    }

    #[test]
    fn expectations_settle_when_the_store_agrees() {
        let (own, _) = box0();
        assert!(Expect::Arriving.settled("52:54:00:aa:01:00", &own));
        assert!(!Expect::Arriving.settled("52:54:00:bb:03:00", &own));
        assert!(Expect::Leaving.settled("52:54:00:cc:04:00", &own));
        assert!(!Expect::Leaving.settled("52:54:00:aa:01:00", &own));
    }
}
