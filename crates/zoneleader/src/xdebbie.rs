// SPDX-License-Identifier: GPL-3.0-or-later
//! Names from xdebbied's own records (`GET /v1/vms`, `/v1/hosts`,
//! `/v1/mesh`, `/v1/network`), the same rules the old CoreDNS sync used.

use std::net::Ipv4Addr;

use serde_json::Value;

use crate::names::{self, Names, short};

/// What xdebbied said, as JSON.
pub struct Said {
    pub vms: Value,
    pub hosts: Value,
    pub mesh: Value,
    pub network: Value,
}

fn ip(v: &Value) -> Option<Ipv4Addr> {
    v.as_str()?.parse().ok()
}

/// A VM's address: `ip`, else its first `InternalIP`.
fn vm_ip(vm: &Value) -> Option<Ipv4Addr> {
    ip(&vm["ip"]).or_else(|| {
        let all = vm["addresses"].as_array()?;
        let internal = all.iter().find(|a| a["type"] == "InternalIP")?;
        ip(&internal["address"])
    })
}

/// Every VM that has a name and an address, by its short name. A name that
/// is not one plain label (a wildcard, say) is left out of DNS.
pub fn vms(said: &Said) -> Names {
    let list = said.vms.as_array().map(Vec::as_slice).unwrap_or_default();
    let named = list
        .iter()
        .filter_map(|vm| Some((short(vm["spec"]["name"].as_str()?), vm_ip(vm)?)));
    named.filter(|(n, _)| names::check(n).is_ok()).collect()
}

/// A box's mesh address, from its libvirt URI (`qemu+tls://ADDR/system`).
/// The box being asked (`qemu:///`) is `local`.
fn host_ip(uri: &str, local: Ipv4Addr) -> Option<Ipv4Addr> {
    if uri.starts_with("qemu:///") {
        return Some(local);
    }
    let rest = uri.split_once("://")?.1;
    rest.split('/').next()?.parse().ok()
}

/// Every box by its short name, on the mesh.
pub fn hosts(said: &Said, local: Ipv4Addr) -> Names {
    let list = said.hosts.as_array().map(Vec::as_slice).unwrap_or_default();
    let named = list.iter().filter_map(|h| {
        let name = short(h["name"].as_str()?);
        Some((name, host_ip(h["uri"].as_str().unwrap_or(""), local)?))
    });
    named.filter(|(n, _)| names::check(n).is_ok()).collect()
}

/// Every box's LAN address, from the mesh's peer list. Box N owns
/// `A.B.N.0/24` and its bridge is `.N.1` (docs/network/addresses-and-dhcp.md),
/// so its number is its mesh address's third octet; its peer endpoint is
/// `LANADDR:PORT`. The box asked is not its own peer: declare its address.
pub fn lan(said: &Said, boxes: &Names) -> Names {
    let peers = said.mesh["spec"]["peers"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let endpoint = |n: u64| peers.iter().find(|p| p["box"] == n)?["endpoint"].as_str();
    let mut out = Names::new();
    for (name, mesh) in boxes {
        let n = u64::from(mesh.octets()[2]);
        let addr = endpoint(n).and_then(|e| e.rsplit_once(':')?.0.parse().ok());
        if let Some(addr) = addr {
            out.insert(name.clone(), addr);
        }
    }
    out
}

/// xdebbied's reserved addresses (DHCP never hands them out).
pub fn reserved(said: &Said) -> Vec<Ipv4Addr> {
    let list = said.network["reserved"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    list.iter().filter_map(ip).collect()
}
