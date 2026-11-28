// SPDX-License-Identifier: GPL-3.0-or-later
//! A box's address and name on the storage network, and what abe is told
//! to listen on (specs/abe-storage-addr.md).
//!
//! The address is the first of the box's block in `[network] storage_cidr`:
//! box *N* has `10.24.N.1`, which is the address bootstrap already gives
//! the host on its storage bridge (`ensure_storage_networks`). The leader
//! allocates box ids, keeps them while the box exists and never hands a
//! present one to another host (enroll.rs), so the storage address is
//! leader-assigned, stable across leader changes and never reused while a
//! box exists, without a second allocator to keep in step.
//!
//! Clients reach abe by name, `<host>.<zone>`, so readdressing a box
//! changes one DNS record, not every `abe` URL in every store.

#![allow(dead_code)] // wired in the follow-up (specs/abe-storage-addr.md, "What is left")

use std::net::{Ipv4Addr, SocketAddr};

use anyhow::{Result, bail};

use crate::dhcp::model::Cidr;

/// abe's API port.
pub const ABE_PORT: u16 = 2;
/// abe's own default listen address: on the box's loopback, local only.
pub const ABE_LOCAL_LISTEN: &str = "10.222.222.0:2";

/// Box `box_id`'s address on the storage network: its block's first.
pub fn host_addr(storage: Cidr, box_id: u8) -> Result<Ipv4Addr> {
    Ok(crate::bootstrap::addr::box_block(&storage, box_id)?.bridge)
}

/// One DNS label from a host name: lowercase, `[a-z0-9-]`, no leading or
/// trailing `-`, at most 63 bytes. Its first dotted part only
/// (`box5.example.org` -> `box5`). Empty when nothing is left.
pub fn label(host: &str) -> String {
    let first = host.split('.').next().unwrap_or("");
    let l: String = first
        .chars()
        .map(|c| c.to_ascii_lowercase())
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let l = l.trim_matches('-');
    l.chars()
        .take(63)
        .collect::<String>()
        .trim_end_matches('-')
        .to_string()
}

/// The host's name in the storage zone: `<label>.<zone>`.
pub fn dns_name(host: &str, zone: &str) -> Result<String> {
    let l = label(host);
    if l.is_empty() {
        bail!("host name {host:?} has no usable DNS label");
    }
    let zone = zone.trim_end_matches('.').to_ascii_lowercase();
    if zone.is_empty() {
        bail!("no storage zone");
    }
    Ok(format!("{l}.{zone}"))
}

/// The host record's `abe` URL: by name, on abe's port.
pub fn abe_url(name: &str) -> String {
    format!("https://{name}:{ABE_PORT}")
}

/// What `ABE_LISTEN` must say: abe's local default first, the storage
/// address, then `keep` (addresses still in use during a migration, e.g.
/// the underlay `10.22.N.1:2` until every `abe` URL has moved), each once.
pub fn abe_listen(storage_addr: Ipv4Addr, keep: &[SocketAddr]) -> String {
    let mut out: Vec<SocketAddr> = vec![
        ABE_LOCAL_LISTEN.parse().expect("constant"),
        SocketAddr::from((storage_addr, ABE_PORT)),
    ];
    for k in keep {
        if !out.contains(k) {
            out.push(*k);
        }
    }
    out.iter()
        .map(SocketAddr::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// Does abe need a restart to listen on `want`? Only when the set of
/// addresses differs from `current` (what `/etc/default/abe` says now;
/// `None` = unset, abe's default). Order and spacing do not matter.
pub fn listen_changed(current: Option<&str>, want: &str) -> bool {
    fn set(s: &str) -> std::collections::BTreeSet<String> {
        s.split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect()
    }
    set(current.unwrap_or(ABE_LOCAL_LISTEN)) != set(want)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(s: &str) -> Cidr {
        s.parse().unwrap()
    }

    #[test]
    fn a_box_has_its_blocks_first_address_and_two_boxes_never_share() {
        let s = c("10.24.0.0/16");
        assert_eq!(host_addr(s, 0).unwrap(), Ipv4Addr::new(10, 24, 0, 1));
        assert_eq!(host_addr(s, 5).unwrap(), Ipv4Addr::new(10, 24, 5, 1));
        let all: std::collections::BTreeSet<_> =
            (0..=255u8).map(|b| host_addr(s, b).unwrap()).collect();
        assert_eq!(all.len(), 256, "unique per box id");
        assert!(all.iter().all(|a| s.contains_host(*a)));
        assert!(
            host_addr(c("10.24.0.0/24"), 1).is_err(),
            "no room for box 1"
        );
    }

    #[test]
    fn the_address_follows_the_box_id_not_the_leader() {
        // The leader that allocated the id and the one that computes the
        // address need not be the same box: same id, same address.
        let s = c("10.24.0.0/16");
        let on_old_leader = host_addr(s, 7).unwrap();
        let on_new_leader = host_addr(s, 7).unwrap();
        assert_eq!(on_old_leader, on_new_leader);
    }

    #[test]
    fn names_are_one_clean_label_in_the_zone() {
        assert_eq!(
            dns_name("Box5.example.org", "storage.example.").unwrap(),
            "box5.storage.example"
        );
        assert_eq!(dns_name("my_box", "s.example").unwrap(), "my-box.s.example");
        assert_eq!(label("-x-"), "x");
        assert_eq!(label(&"a".repeat(80)).len(), 63);
        assert!(dns_name("___", "s.example").is_err());
        assert!(dns_name("box", "").is_err());
    }

    #[test]
    fn abe_url_is_by_name_on_port_2() {
        assert_eq!(
            abe_url("box5.storage.example"),
            "https://box5.storage.example:2"
        );
    }

    #[test]
    fn listen_keeps_the_local_default_and_any_migration_address() {
        let a = Ipv4Addr::new(10, 24, 5, 1);
        assert_eq!(abe_listen(a, &[]), "10.222.222.0:2,10.24.5.1:2");
        let keep: Vec<SocketAddr> = vec![
            "10.22.5.1:2".parse().unwrap(),
            "10.24.5.1:2".parse().unwrap(),
        ];
        assert_eq!(
            abe_listen(a, &keep),
            "10.222.222.0:2,10.24.5.1:2,10.22.5.1:2"
        );
    }

    #[test]
    fn restart_only_when_the_address_set_changes() {
        let want = "10.222.222.0:2,10.24.5.1:2";
        assert!(
            !listen_changed(Some("10.24.5.1:2, 10.222.222.0:2"), want),
            "order and spaces"
        );
        assert!(listen_changed(Some("10.22.5.1:2"), want));
        assert!(
            listen_changed(None, want),
            "unset is the local default only"
        );
        assert!(!listen_changed(None, "10.222.222.0:2"));
    }
}
