// SPDX-License-Identifier: GPL-3.0-or-later
//! Port forwards that follow the front door (`[[frontdoor.forward]]`).
//!
//! | where | what |
//! |---|---|
//! | the holder | DNAT from the door's address (and `public_ip`, for hairpin) to each target: [`render_holder_nat`] |
//! | every box | replies from a target's forwarded ports to anything outside the mesh, for connections this box did not DNAT itself, are marked ([`render_reply_marks`]) and routed to the holder's bridge address ([`reply_via`]), where the DNAT's connection state turns them back |
//! | every box | the firewalls let DNATed flows to the targets through |
//!
//! Replies go back through the holder instead of being masqueraded there,
//! so the services see the client's own address. Only hairpinned traffic
//! (from the VM network itself) is masqueraded, or its replies would skip
//! the holder.
//!
//! Everything here is pure and tested; [`super::ops`] applies it.

use std::net::Ipv4Addr;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// The holder's DNAT table.
pub const NAT_TABLE: &str = "xdebbie_frontdoor";
/// Every box's reply-marking table.
pub const REPLY_TABLE: &str = "xdebbie_frontdoor_reply";
/// The mark on replies that must go back through the holder.
pub const REPLY_MARK: u32 = 0x2323;
/// The routing table those replies use.
pub const ROUTE_TABLE: u32 = 2323;
/// Replies to these stay on the mesh; anything else goes via the holder.
pub const MESH_NETS: [&str; 3] = ["10.22.0.0/16", "10.23.0.0/16", "10.24.0.0/16"];
/// Where hairpinned traffic comes from: the VM network.
const VM_NET: &str = "10.23.0.0/16";

/// One `[[frontdoor.forward]]`: `proto` `ports` on the door go to `to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Forward {
    /// `"tcp"` or `"udp"`.
    pub proto: String,
    pub ports: Vec<u16>,
    /// The target on the VM network: a load balancer's address.
    pub to: Ipv4Addr,
    /// Only from outside the door's LAN (a DNS forward that must not catch
    /// the LAN's own queries to the door).
    #[serde(default)]
    pub outside_only: bool,
}

impl Forward {
    pub fn validate(&self) -> Result<()> {
        if self.proto != "tcp" && self.proto != "udp" {
            bail!(
                "[[frontdoor.forward]] proto must be tcp or udp, not {:?}",
                self.proto
            );
        }
        if self.ports.is_empty() || self.ports.contains(&0) {
            bail!("[[frontdoor.forward]] to {} needs ports (1-65535)", self.to);
        }
        if !in_net(self.to, VM_NET) {
            bail!(
                "[[frontdoor.forward]] to {} is not on the VM network {VM_NET}",
                self.to
            );
        }
        Ok(())
    }

    /// `{ 80, 443 }`.
    fn port_set(&self) -> String {
        set(self.ports.iter().map(u16::to_string))
    }
}

/// `{ a, b }` for nft.
fn set(items: impl IntoIterator<Item = String>) -> String {
    format!("{{ {} }}", items.into_iter().collect::<Vec<_>>().join(", "))
}

fn in_net(addr: Ipv4Addr, net: &str) -> bool {
    let Some((base, len)) = net.split_once('/') else {
        return false;
    };
    let (Ok(base), Ok(len)) = (base.parse::<Ipv4Addr>(), len.parse::<u32>()) else {
        return false;
    };
    let mask = u32::MAX.checked_shl(32 - len).unwrap_or(0);
    u32::from(addr) & mask == u32::from(base) & mask
}

/// The network `addr/prefix` is on, as `A.B.C.D/NN`.
pub fn network_of(addr: Ipv4Addr, prefix: u8) -> String {
    let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
    format!("{}/{prefix}", Ipv4Addr::from(u32::from(addr) & mask))
}

/// What the holder DNATs: the door's address (`door`, on the LAN `lan`)
/// and `public_ip`, from outside; `public_ip` also from this box itself.
pub fn render_holder_nat(
    fw: &[Forward],
    door: Ipv4Addr,
    lan: &str,
    public_ip: Option<Ipv4Addr>,
) -> String {
    let daddrs = set(std::iter::once(door)
        .chain(public_ip)
        .map(|a| a.to_string()));
    let mut pre = String::new();
    let mut out = String::new();
    let mut post = String::new();
    for f in fw {
        let (p, ports, to) = (&f.proto, f.port_set(), f.to);
        let from = if f.outside_only {
            format!("ip saddr != {lan} ")
        } else {
            String::new()
        };
        pre += &format!("    ip daddr {daddrs} {from}{p} dport {ports} counter dnat to {to}\n");
        if let Some(pub_ip) = public_ip {
            out += &format!("    ip daddr {pub_ip} {p} dport {ports} counter dnat to {to}\n");
        }
        post += &format!(
            "    ip saddr {VM_NET} ip daddr {to} {p} dport {ports} ct status dnat counter masquerade\n"
        );
    }
    format!(
        "table ip {NAT_TABLE} {{\n  chain prerouting {{\n    type nat hook prerouting priority dstnat - 5; policy accept;\n{pre}  }}\n  chain output {{\n    type nat hook output priority dstnat - 5; policy accept;\n{out}  }}\n  chain postrouting {{\n    type nat hook postrouting priority srcnat - 5; policy accept;\n{post}  }}\n}}\n"
    )
}

/// Every box: mark replies from the targets' forwarded ports, arriving
/// from the VM bridge `bridge`, that leave the mesh.
pub fn render_reply_marks(fw: &[Forward], bridge: &str) -> String {
    let mesh = set(MESH_NETS.iter().map(|n| n.to_string()));
    let mut rules = String::new();
    for f in fw {
        rules += &format!(
            "    iifname \"{bridge}\" ip saddr {} {} sport {} ip daddr != {mesh} ct status & dnat == 0 meta mark set {REPLY_MARK:#x}\n",
            f.to,
            f.proto,
            f.port_set()
        );
    }
    format!(
        "table ip {REPLY_TABLE} {{\n  chain prerouting {{\n    type filter hook prerouting priority mangle; policy accept;\n{rules}  }}\n}}\n"
    )
}

/// Where this box (`me`) sends marked replies: the holder's bridge
/// address, or `None` (the main table) when this box holds the door or
/// no holder is known.
pub fn reply_via(me: u8, holder: Option<u8>, i_hold: bool) -> Option<Ipv4Addr> {
    match holder {
        _ if i_hold => None,
        Some(h) if h != me => Some(crate::mesh::model::bridge_addr(h)),
        _ => None,
    }
}

/// The targets, for the firewalls that must let DNATed flows reach them.
pub fn targets(fw: &[Forward]) -> Vec<Ipv4Addr> {
    let mut t: Vec<Ipv4Addr> = fw.iter().map(|f| f.to).collect();
    t.sort();
    t.dedup();
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fw() -> Vec<Forward> {
        vec![
            Forward {
                proto: "tcp".into(),
                ports: vec![80, 443],
                to: [10, 23, 0, 243].into(),
                outside_only: false,
            },
            Forward {
                proto: "udp".into(),
                ports: vec![53],
                to: [10, 23, 0, 243].into(),
                outside_only: true,
            },
        ]
    }

    #[test]
    fn the_holder_dnats_the_door_and_the_public_address() {
        let door = Ipv4Addr::new(192, 0, 2, 50);
        let t = render_holder_nat(&fw(), door, "192.0.2.0/24", Some([203, 0, 113, 7].into()));
        assert!(t.contains(
            "ip daddr { 192.0.2.50, 203.0.113.7 } tcp dport { 80, 443 } counter dnat to 10.23.0.243"
        ));
        assert!(t.contains("ip saddr != 192.0.2.0/24 udp dport { 53 }"));
        assert!(
            t.contains("ip daddr 203.0.113.7 tcp dport { 80, 443 } counter dnat to 10.23.0.243")
        );
        assert!(t.contains("ip saddr 10.23.0.0/16 ip daddr 10.23.0.243 tcp dport { 80, 443 } ct status dnat counter masquerade"));
    }

    #[test]
    fn without_a_public_address_only_the_door_is_dnatted() {
        let t = render_holder_nat(&fw(), [192, 0, 2, 50].into(), "192.0.2.0/24", None);
        assert!(t.contains("ip daddr { 192.0.2.50 } tcp"));
        assert!(!t.contains("203.0.113"));
    }

    #[test]
    fn replies_leaving_the_mesh_are_marked() {
        let t = render_reply_marks(&fw(), "virbr-xdebbie");
        assert!(t.contains(
            "iifname \"virbr-xdebbie\" ip saddr 10.23.0.243 tcp sport { 80, 443 } ip daddr != { 10.22.0.0/16, 10.23.0.0/16, 10.24.0.0/16 } ct status & dnat == 0 meta mark set 0x2323"
        ));
    }

    #[test]
    fn replies_go_to_the_holder_unless_this_box_holds_it() {
        assert_eq!(reply_via(1, Some(3), false), Some([10, 23, 3, 1].into()));
        assert_eq!(reply_via(3, Some(3), true), None);
        assert_eq!(reply_via(1, Some(3), true), None, "this box took over");
        assert_eq!(reply_via(1, None, false), None);
        assert_eq!(reply_via(1, Some(1), false), None);
    }

    #[test]
    fn forwards_are_checked() {
        let mut f = fw()[0].clone();
        assert!(f.validate().is_ok());
        f.proto = "sctp".into();
        assert!(f.validate().is_err());
        let mut f = fw()[0].clone();
        f.ports.clear();
        assert!(f.validate().is_err());
        let mut f = fw()[0].clone();
        f.to = [192, 0, 2, 9].into();
        assert!(f.validate().is_err(), "not on the VM network");
    }

    #[test]
    fn networks_and_targets() {
        assert_eq!(network_of([192, 168, 1, 168].into(), 24), "192.168.1.0/24");
        assert_eq!(targets(&fw()), vec![Ipv4Addr::new(10, 23, 0, 243)]);
    }
}
