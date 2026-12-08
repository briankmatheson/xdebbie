// SPDX-License-Identifier: GPL-3.0-or-later
//! VM MAC addresses: picked once, when the leader creates the record, and
//! unique across every record in the store.
//!
//! A VM's MAC used to be computed from its id alone (`52:54:00:` plus the
//! id's first three bytes). The id is the client's choice (capx uses the
//! Machine's UID), so two VMs could share a MAC, and an id starting `0x23`
//! or `0x24` landed in the boxes' own space (`52:54:00:23:NN:xx` bridge and
//! slot MACs, `52:54:00:24:NN:fe` storage bridges), whose frames the MAC
//! fence drops. Refusing such a create would wedge capx, which retries
//! the same id forever, so the leader assigns a free MAC instead.

use std::collections::{BTreeMap, BTreeSet};

use uuid::Uuid;

use crate::Vm;

/// The prefix every VM's overlay NIC MAC starts with (QEMU's OUI).
const VM_PREFIX: [u8; 3] = [0x52, 0x54, 0x00];

/// Fourth bytes the boxes keep for themselves under `52:54:00`: `0x23`
/// bridge and slot MACs, `0x24` storage bridge MACs.
const BOX_SPACE: [u8; 2] = [0x23, 0x24];

/// How far each retry moves through the 24-bit space. Odd, so the walk
/// visits every value once before it repeats.
const STRIDE: u32 = 0x9e_37_79;

/// Every 24-bit MAC tail there is.
const TAILS: u32 = 1 << 24;

/// The MAC a VM had before MACs were stored: `52:54:00:` plus the id's
/// first three bytes. Still the first choice, and the MAC of every record
/// created before the change.
pub fn derived(id: &Uuid) -> [u8; 6] {
    let b = id.as_bytes();
    [VM_PREFIX[0], VM_PREFIX[1], VM_PREFIX[2], b[0], b[1], b[2]]
}

/// `aa:bb:cc:dd:ee:ff`, lowercase.
pub fn format(m: &[u8; 6]) -> String {
    m.map(|b| format!("{b:02x}")).join(":")
}

/// Six `:`-separated hex bytes, or `None`.
pub fn parse(s: &str) -> Option<[u8; 6]> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 6 {
        return None;
    }
    let mut out = [0u8; 6];
    for (o, p) in out.iter_mut().zip(parts) {
        if p.len() != 2 {
            return None;
        }
        *o = u8::from_str_radix(p, 16).ok()?;
    }
    Some(out)
}

/// Is this MAC one the boxes keep for their bridges and slots?
pub fn in_box_space(m: &[u8; 6]) -> bool {
    m[..3] == VM_PREFIX && BOX_SPACE.contains(&m[3])
}

/// The MAC for a new VM `id`, given every MAC the store's records hold.
/// The derived MAC when it is free and outside the box space; otherwise
/// the next free one on a fixed walk from it, so the same store and id
/// always give the same answer. `None` only when all 2^24 are taken.
pub fn assign(id: &Uuid, taken: &BTreeSet<[u8; 6]>) -> Option<[u8; 6]> {
    let d = derived(id);
    let start = u32::from_be_bytes([0, d[3], d[4], d[5]]);
    (0..TAILS)
        .map(|k| with_tail(start.wrapping_add(k.wrapping_mul(STRIDE)) % TAILS))
        .find(|m| !in_box_space(m) && !taken.contains(m))
}

fn with_tail(t: u32) -> [u8; 6] {
    let [_, a, b, c] = t.to_be_bytes();
    [VM_PREFIX[0], VM_PREFIX[1], VM_PREFIX[2], a, b, c]
}

/// The MACs the records hold, as `assign` wants them. Every record counts,
/// `Deleting` ones too: their domain may still be up until the record goes.
pub fn taken<'a>(vms: impl Iterator<Item = &'a Vm>) -> BTreeSet<[u8; 6]> {
    vms.map(Vm::mac_bytes).collect()
}

/// What is wrong with each VM's MAC, by VM id: shared with another record
/// (a store mirrored from an older leader can hold such pairs), or in the
/// box space (a record from before MACs were assigned). Empty when all is
/// well. Never fixed here: changing a running VM's MAC breaks its DHCP and
/// its fence entry, so the answer is to replace the VM.
pub fn problems<'a>(vms: impl Iterator<Item = &'a Vm>) -> BTreeMap<Uuid, String> {
    let mut by_mac: BTreeMap<[u8; 6], Vec<&Vm>> = BTreeMap::new();
    for v in vms {
        by_mac.entry(v.mac_bytes()).or_default().push(v);
    }
    let mut out = BTreeMap::new();
    for (m, group) in &by_mac {
        for v in group {
            if let Some(p) = problem(m, v, group) {
                out.insert(v.id, p);
            }
        }
    }
    out
}

/// One VM's MAC problem, given the records that share its MAC.
fn problem(m: &[u8; 6], v: &Vm, group: &[&Vm]) -> Option<String> {
    let others: Vec<String> = group
        .iter()
        .filter(|o| o.id != v.id)
        .map(|o| format!("{} ({})", o.spec.name, o.id))
        .collect();
    if !others.is_empty() {
        return Some(format!(
            "MAC {} is shared with {}; replace one of them",
            format(m),
            others.join(", ")
        ));
    }
    in_box_space(m).then(|| {
        format!(
            "MAC {} is in the boxes' own space (52:54:00:23, 52:54:00:24); replace the VM",
            format(m)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(s: &str) -> Uuid {
        s.parse().unwrap()
    }

    #[test]
    fn a_free_derived_mac_is_kept() {
        let i = id("6ba7b810-9dad-11d1-80b4-00c04fd430c8");
        assert_eq!(assign(&i, &BTreeSet::new()), Some(derived(&i)));
        assert_eq!(format(&derived(&i)), "52:54:00:6b:a7:b8");
    }

    #[test]
    fn a_taken_mac_moves_on() {
        let i = id("6ba7b810-9dad-11d1-80b4-00c04fd430c8");
        let taken = BTreeSet::from([derived(&i)]);
        let m = assign(&i, &taken).unwrap();
        assert_ne!(m, derived(&i));
        assert_eq!(m[..3], VM_PREFIX);
        assert_eq!(assign(&i, &taken), Some(m), "deterministic");
    }

    #[test]
    fn ids_in_box_space_get_a_mac_outside_it() {
        for s in [
            "23000000-0000-4000-8000-000000000000",
            "24ff00fe-0000-4000-8000-000000000000",
        ] {
            let i = id(s);
            assert!(in_box_space(&derived(&i)));
            let m = assign(&i, &BTreeSet::new()).unwrap();
            assert!(!in_box_space(&m), "{}", format(&m));
        }
    }

    #[test]
    fn parse_and_format_round_trip() {
        let m = [0x52, 0x54, 0x00, 0xab, 0x01, 0xff];
        assert_eq!(parse(&format(&m)), Some(m));
        assert_eq!(parse("52:54:00:AB:01:FF"), Some(m));
        assert_eq!(parse("52:54:00:ab:01"), None);
        assert_eq!(parse("52:54:00:ab:01:fff"), None);
        assert_eq!(parse("52:54:00:ab:01:zz"), None);
    }
}
