// SPDX-License-Identifier: GPL-3.0-or-later
//! The zones, built from the declared list and xdebbied's records.
//!
//! Who wins a name: a reserved address's name, then a service, then a box,
//! then a VM (a VM named like a service is the real thing). Who wins an
//! address's PTR: a service (first by name), a reserved name, an apex name,
//! a VM, then a box. Every PTR comes from an A record here, so forward and
//! reverse cannot disagree.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;

use crate::declared::Declared;
use crate::names::{Names, put_over};
use crate::xdebbie::{self, Said};

/// One zone: its origin and its records as (owner, type, value).
#[derive(Clone, Debug, PartialEq)]
pub struct Zone {
    pub origin: String,
    pub records: Vec<(String, &'static str, String)>,
}

/// The names of every kind, before they become zones.
struct Parts {
    services: Names,
    reserved: Names,
    boxes: Names,
    vms: Names,
}

fn parts(d: &Declared, said: &Said) -> Parts {
    let boxes = xdebbie::hosts(said, d.ns_address);
    let vms = xdebbie::vms(said);
    let taken: Vec<Ipv4Addr> = [&d.services, &boxes, &vms]
        .iter()
        .flat_map(|n| n.values().copied())
        .collect();
    let free = xdebbie::reserved(said)
        .into_iter()
        .filter(|ip| !taken.contains(ip));
    let reserved = free.map(|ip| (reserved_name(d, ip), ip)).collect();
    Parts {
        services: d.services.clone(),
        reserved,
        boxes,
        vms,
    }
}

/// Every box's mesh address, as xdebbied lists them: the boxes that may
/// copy the zones (`zoneleader follow`) and are told when one changes.
pub fn boxes(d: &Declared, said: &Said) -> Vec<std::net::IpAddr> {
    let boxes = xdebbie::hosts(said, d.ns_address);
    boxes.values().map(|ip| std::net::IpAddr::V4(*ip)).collect()
}

/// A reserved address's declared name, else `reserved-C-D`.
fn reserved_name(d: &Declared, ip: Ipv4Addr) -> String {
    let [_, _, c, e] = ip.octets();
    d.reserved_names
        .get(&ip)
        .cloned()
        .unwrap_or_else(|| format!("reserved-{c}-{e}"))
}

/// The name server's own label, when it lives in the mesh zone.
fn ns_label(d: &Declared) -> Option<&str> {
    d.ns.strip_suffix(&format!(".{}", d.mesh))
}

fn mesh_names(d: &Declared, p: &Parts) -> Names {
    let mut mesh = Names::new();
    for layer in [&p.reserved, &p.services, &p.boxes, &p.vms] {
        put_over(&mut mesh, layer);
    }
    if let Some(label) = ns_label(d) {
        mesh.insert(label.to_string(), d.ns_address);
    }
    mesh
}

fn a_zone(origin: &str, names: &Names) -> Zone {
    let records = names
        .iter()
        .map(|(n, ip)| (n.clone(), "A", ip.to_string()))
        .collect();
    Zone {
        origin: origin.to_string(),
        records,
    }
}

/// Address to the full name its PTR points at, by the order above.
fn ptr_targets(d: &Declared, p: &Parts) -> BTreeMap<Ipv4Addr, String> {
    let full = |n: &str| format!("{n}.{}.", d.mesh);
    let mut ptr = BTreeMap::new();
    for (n, ip) in p.services.iter().chain(&p.reserved) {
        ptr.entry(*ip).or_insert_with(|| full(n));
    }
    for (n, ip) in &d.apex {
        ptr.insert(*ip, format!("{n}.{}.", d.domain));
    }
    for (n, ip) in p.vms.iter().chain(&p.boxes) {
        ptr.insert(*ip, full(n));
    }
    ptr
}

/// The octets a reverse zone already names: 2 for `23.10.in-addr.arpa`.
fn zone_octets(reverse: &str) -> Vec<u8> {
    let labels: Vec<&str> = reverse
        .trim_end_matches(".in-addr.arpa")
        .split('.')
        .collect();
    labels.iter().rev().filter_map(|l| l.parse().ok()).collect()
}

/// An address's PTR owner inside the reverse zone (`D.C`), if it is in it.
fn ptr_owner(reverse: &str, ip: Ipv4Addr) -> Option<String> {
    let known = zone_octets(reverse);
    let octets = ip.octets();
    if octets[..known.len()] != known[..] {
        return None;
    }
    let rest: Vec<String> = octets[known.len()..]
        .iter()
        .rev()
        .map(u8::to_string)
        .collect();
    Some(rest.join("."))
}

fn reverse_zone(d: &Declared, p: &Parts) -> Zone {
    let ptr = ptr_targets(d, p);
    let owned = ptr
        .into_iter()
        .filter_map(|(ip, to)| Some((ptr_owner(&d.reverse, ip)?, "PTR", to)));
    Zone {
        origin: d.reverse.clone(),
        records: owned.collect(),
    }
}

/// Every zone: the mesh, the LAN (if declared), the declared zones, the
/// reverse.
pub fn build(d: &Declared, said: &Said) -> Vec<Zone> {
    let p = parts(d, said);
    let mut zones = vec![a_zone(&d.mesh, &mesh_names(d, &p))];
    if let Some(lan) = &d.lan {
        let mut names = xdebbie::lan(said, &p.boxes);
        put_over(&mut names, &d.lan_hosts);
        zones.push(a_zone(lan, &names));
    }
    for (origin, names) in &d.zones {
        zones.push(a_zone(origin, names));
    }
    zones.push(reverse_zone(d, &p));
    zones
}

impl Zone {
    /// The records as text, one per line: what "the same zone" means.
    pub fn content(&self) -> String {
        let lines = self
            .records
            .iter()
            .map(|(o, k, v)| format!("{o} {k} {v}\n"));
        lines.collect()
    }
}
