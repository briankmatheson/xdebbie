// SPDX-License-Identifier: GPL-3.0-or-later
//! The site's declared list: what the zones hold besides xdebbied's boxes
//! and VMs. It lives with the site's deployment, never in this crate.
//!
//! ```json
//! {"domain": "example.org", "mesh": "mesh.example.org",
//!  "lan": "lan.example.org", "reverse": "23.10.in-addr.arpa",
//!  "ns": "ns.mesh.example.org", "ns_address": "10.23.0.1",
//!  "services": {"ca": "10.23.0.13"}, "apex": {"ca": "10.23.0.13"},
//!  "reserved_names": {"10.23.0.9": "cluster-api"},
//!  "lan_hosts": {"box1": "192.0.2.10"},
//!  "zones": {"apps.example.org": {"@": "10.23.0.240", "wiki": "10.23.0.240",
//!                                 "ssh.git": "10.23.0.242"}}}
//! ```

use std::collections::BTreeMap;
use std::net::Ipv4Addr;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::names::{self, Names};

#[derive(Debug, Deserialize)]
pub struct Declared {
    /// The site's own domain: the hostmaster's, and `apex` names.
    pub domain: String,
    /// The mesh zone: boxes, VMs, services.
    pub mesh: String,
    /// The LAN zone, if any: boxes by their LAN address.
    #[serde(default)]
    pub lan: Option<String>,
    /// The reverse zone of the mesh's addresses.
    pub reverse: String,
    /// The name server every zone names (a full name) and its address.
    pub ns: String,
    pub ns_address: Ipv4Addr,
    /// Gateways, the CA, DNS: names in the mesh zone.
    #[serde(default)]
    pub services: Names,
    /// Names directly under `domain` (their PTR wins over a service's).
    #[serde(default)]
    pub apex: Names,
    /// Names for xdebbied's reserved addresses (address to name).
    #[serde(default)]
    pub reserved_names: BTreeMap<Ipv4Addr, String>,
    /// LAN addresses the leader cannot learn from xdebbied.
    #[serde(default)]
    pub lan_hosts: Names,
    /// Other forward zones, with fixed names: zone to (owner to address).
    /// `@` is the zone's own name; an owner may have several labels
    /// (`ssh.git`). They get no PTRs: their addresses are shared gateways.
    #[serde(default)]
    pub zones: BTreeMap<String, Names>,
}

/// An owner in a declared zone: `@`, or labels that each pass the check.
fn check_owner(owner: &str) -> Result<(), names::BadName> {
    if owner == "@" {
        return Ok(());
    }
    owner.split('.').try_for_each(names::check)
}

impl Declared {
    /// Reads and checks the list: one bad name refuses all of it.
    pub fn from_json(json: &str) -> Result<Declared> {
        let d: Declared = serde_json::from_str(json).context("the declared list")?;
        d.check()?;
        Ok(d)
    }

    fn check(&self) -> Result<()> {
        for set in [&self.services, &self.apex, &self.lan_hosts] {
            if let Err(e) = names::check_all(set) {
                bail!("the declared list: {e:?}");
            }
        }
        for name in self.reserved_names.values() {
            if let Err(e) = names::check(name) {
                bail!("the declared list: {e:?}");
            }
        }
        for owner in self.zones.values().flat_map(|names| names.keys()) {
            if let Err(e) = check_owner(owner) {
                bail!("the declared list: {e:?}");
            }
        }
        Ok(())
    }
}
