// SPDX-License-Identifier: GPL-3.0-or-later
//! Box shares: the slice of the mesh's networks each box owns
//! (specs/abe-storage-addr.md, "Box shares").
//!
//! A share is one aligned block of `[network] box_share_prefix` (default
//! /24) at the same offset in every box-indexed network: the VM overlay
//! (`cidr`, 10.23.0.0/16) and the storage network (`storage_cidr`,
//! 10.24.0.0/16). The box's VMs get their addresses from its share and its
//! own address is the share's first (10.23.S.1, 10.24.S.1). At most
//! `max_vms_per_box` (250) VMs run on a box, which is what keeps them
//! inside a /24.
//!
//! The rules, which hold through any partition:
//!
//! - **Stacked:** a new share is the lowest free aligned block.
//! - **Kept:** a box keeps its share for its whole life. Nothing renumbers
//!   it, and asking again returns the same block.
//! - **Majority only:** a new share is handed out, and a share is freed,
//!   only by a leader that hears a majority of the boxes it knows of (the
//!   partition fence of xdebbie#64). Each side of a split mesh still elects
//!   a leader and its boxes keep starting VMs inside their own shares, but
//!   a minority-side leader refuses to hand out or free a share, so the two
//!   sides can never give out the same block.
//! - **Freed only by an explicit delete**, never because a box went
//!   missing.
//! - **Quarantined:** a freed block waits `QUARANTINE` (longer than a DHCP
//!   lease) and until the caller says nothing uses it any more (no VM
//!   address, route or DNS record in it) before it is handed out again.
//! - **Heal never renumbers:** `merge` adds what the other side knows and
//!   applies its frees. Two records that disagree are refused, both boxes
//!   keep their current ranges, and the conflict is returned so it can be
//!   logged at ERROR for a human.

#![allow(dead_code)] // enrolment, delete and the page are wired in the follow-up (specs/abe-storage-addr.md)

use std::collections::BTreeMap;
use std::net::Ipv4Addr;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::dhcp::model::Cidr;

/// Default share size.
pub const DEFAULT_SHARE_PREFIX: u8 = 24;
/// Default VM cap per box: fits a /24 share (253 addresses after the
/// network, the box's own and the broadcast address).
pub const DEFAULT_MAX_VMS_PER_BOX: usize = xdebbie_core::DEFAULT_MAX_VMS_PER_HOST;
/// How long a freed block waits before it is handed out again: longer than
/// the default DHCP lease (24 h), so no VM of the old box still holds an
/// address in it.
pub fn quarantine() -> Duration {
    Duration::hours(25)
}

/// One aligned block, as an offset from the start of a network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Block {
    pub offset: u32,
    pub prefix: u8,
}

impl Block {
    pub fn size(&self) -> u64 {
        1u64 << (32 - u32::from(self.prefix))
    }
    pub fn overlaps(&self, o: &Block) -> bool {
        let (a, b) = (u64::from(self.offset), u64::from(o.offset));
        a < b + o.size() && b < a + self.size()
    }
    /// The block of a box that has `box_id`'s /24 today (`10.23.<box>.0/24`
    /// in a /16): what an existing box is adopted with at upgrade.
    pub fn of_box_id(box_id: u8) -> Block {
        Block {
            offset: u32::from(box_id) * 256,
            prefix: 24,
        }
    }
    /// This block inside `net` (the overlay or the storage network).
    pub fn in_net(&self, net: Cidr) -> Result<Cidr, ShareError> {
        let room = 1u64 << (32 - u32::from(net.prefix));
        if self.prefix < net.prefix || u64::from(self.offset) + self.size() > room {
            return Err(ShareError::Bad(format!(
                "block +{}/{} is not inside {net}",
                self.offset, self.prefix
            )));
        }
        Cidr::new(
            Ipv4Addr::from(u32::from(net.network) + self.offset),
            self.prefix,
        )
        .map_err(|e| ShareError::Bad(e.to_string()))
    }
    /// The box's own address in `net`: the block's first.
    pub fn host_addr(&self, net: Cidr) -> Result<Ipv4Addr, ShareError> {
        Ok(self.in_net(net)?.first_host())
    }
    /// The VM pool in `net`: after the box's own address, up to the last
    /// host address.
    pub fn pool(&self, net: Cidr) -> Result<(Ipv4Addr, Ipv4Addr), ShareError> {
        let c = self.in_net(net)?;
        Ok((Ipv4Addr::from(u32::from(c.first_host()) + 1), c.last_host()))
    }
}

/// How many VM addresses a share of `prefix` holds.
pub fn vm_capacity(prefix: u8) -> u64 {
    (1u64 << (32 - u32::from(prefix))).saturating_sub(3)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Share {
    pub block: Block,
    pub since: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Freed {
    pub host: String,
    pub block: Block,
    pub freed: DateTime<Utc>,
}

/// Every box's share, and the blocks freed lately. Kept in the store
/// (`State::shares`, its own key: old followers ignore it).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shares {
    #[serde(default)]
    pub held: BTreeMap<String, Share>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub freed: Vec<Freed>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareError {
    /// This leader does not hear a majority: no new or freed shares.
    NoMajority(String),
    /// No free block of that size is left.
    Full(String),
    /// A record that would overlap another box's share.
    Overlap(String),
    Bad(String),
}

impl std::fmt::Display for ShareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ShareError::NoMajority(w) => write!(f, "no new or freed address shares: {w}"),
            ShareError::Full(w) | ShareError::Overlap(w) | ShareError::Bad(w) => f.write_str(w),
        }
    }
}

impl std::error::Error for ShareError {}

/// The partition fence's rule: more than half of `known` boxes heard.
pub fn majority(known: usize, heard: usize) -> Result<(), String> {
    if heard * 2 > known {
        Ok(())
    } else {
        Err(format!(
            "this leader hears {heard} of the {known} boxes it knows of, not a majority (partition fence, xdebbie#64)"
        ))
    }
}

/// A conflict `merge` refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub host: String,
    pub ours: Option<Block>,
    pub theirs: Block,
    pub why: String,
}

impl Shares {
    pub fn is_empty(&self) -> bool {
        self.held.is_empty() && self.freed.is_empty()
    }

    pub fn get(&self, host: &str) -> Option<&Share> {
        self.held.get(host)
    }

    fn overlaps_held(&self, b: &Block, except: &str) -> Option<&str> {
        self.held
            .iter()
            .find(|(h, s)| h.as_str() != except && s.block.overlaps(b))
            .map(|(h, _)| h.as_str())
    }

    /// `host`'s share: the one it has, whatever the quorum, or else a new
    /// one of `prefix` in a space of `space_prefix` (the overlay's prefix,
    /// e.g. 16), which needs `quorum` Ok. `busy` says whether anything
    /// still uses a block (VM addresses, routes, DNS records); a busy or
    /// quarantined block is skipped.
    pub fn allocate(
        &mut self,
        host: &str,
        prefix: u8,
        space_prefix: u8,
        now: DateTime<Utc>,
        quorum: Result<(), String>,
        busy: impl Fn(Block) -> bool,
    ) -> Result<Share, ShareError> {
        if let Some(s) = self.held.get(host) {
            return Ok(s.clone());
        }
        quorum.map_err(ShareError::NoMajority)?;
        if prefix < space_prefix || prefix > 30 {
            return Err(ShareError::Bad(format!(
                "box_share_prefix /{prefix} does not fit a /{space_prefix} network"
            )));
        }
        let step = 1u64 << (32 - u32::from(prefix));
        let room = 1u64 << (32 - u32::from(space_prefix));
        let mut off = 0u64;
        while off + step <= room {
            let b = Block {
                offset: off as u32,
                prefix,
            };
            let quarantined = self
                .freed
                .iter()
                .any(|f| f.block.overlaps(&b) && now - f.freed < quarantine());
            if self.overlaps_held(&b, host).is_none() && !quarantined && !busy(b) {
                self.freed.retain(|f| !f.block.overlaps(&b));
                let s = Share {
                    block: b,
                    since: now,
                };
                self.held.insert(host.to_string(), s.clone());
                return Ok(s);
            }
            off += step;
        }
        Err(ShareError::Full(format!(
            "no free /{prefix} share left in the /{space_prefix} networks"
        )))
    }

    /// Record the range an existing box already uses (the upgrade: each box
    /// keeps the /24 its box id gave it). Needs no quorum: it changes
    /// nothing any box uses. Refuses a block that overlaps another box's.
    pub fn adopt(
        &mut self,
        host: &str,
        block: Block,
        now: DateTime<Utc>,
    ) -> Result<Share, ShareError> {
        if let Some(s) = self.held.get(host) {
            if s.block == block {
                return Ok(s.clone());
            }
            return Err(ShareError::Overlap(format!(
                "{host} already has share +{}/{}, not +{}/{}",
                s.block.offset, s.block.prefix, block.offset, block.prefix
            )));
        }
        if let Some(o) = self.overlaps_held(&block, host) {
            return Err(ShareError::Overlap(format!(
                "+{}/{} for {host} overlaps {o}'s share",
                block.offset, block.prefix
            )));
        }
        let s = Share { block, since: now };
        self.held.insert(host.to_string(), s.clone());
        Ok(s)
    }

    /// Free `host`'s share because the box was deleted from the mesh (never
    /// because it went missing). Needs `quorum` Ok. The block goes into
    /// quarantine.
    pub fn release(
        &mut self,
        host: &str,
        now: DateTime<Utc>,
        quorum: Result<(), String>,
    ) -> Result<Option<Share>, ShareError> {
        if !self.held.contains_key(host) {
            return Ok(None);
        }
        quorum.map_err(ShareError::NoMajority)?;
        let s = self.held.remove(host).expect("checked");
        self.freed.push(Freed {
            host: host.to_string(),
            block: s.block,
            freed: now,
        });
        Ok(Some(s))
    }

    /// Take in what `other` (the leader's view, or the other side after a
    /// heal) knows, without changing any share this side holds:
    ///
    /// - a box only `other` knows is added, unless its block overlaps one
    ///   held here;
    /// - a box both know with the same block keeps the earlier `since`;
    /// - a box both know with different blocks is a conflict: ours stays;
    /// - a free in `other` of a block a box holds here is applied only when
    ///   it is the same block and freed after this side recorded it (that
    ///   leader had a majority to free it).
    ///
    /// Returns every conflict; the caller logs them at ERROR.
    pub fn merge(&mut self, other: &Shares) -> Vec<Conflict> {
        let mut conflicts = vec![];
        for f in &other.freed {
            if let Some(s) = self.held.get(&f.host)
                && s.block == f.block
                && f.freed >= s.since
                && !other.held.contains_key(&f.host)
            {
                self.held.remove(&f.host);
            }
            if !self.freed.contains(f) {
                self.freed.push(f.clone());
            }
        }
        for (h, theirs) in &other.held {
            match self.held.get_mut(h) {
                Some(ours) if ours.block == theirs.block => {
                    ours.since = ours.since.min(theirs.since);
                }
                Some(ours) => conflicts.push(Conflict {
                    host: h.clone(),
                    ours: Some(ours.block),
                    theirs: theirs.block,
                    why: "the two records give this box different shares; both stay on their current ranges".into(),
                }),
                None => match self.overlaps_held(&theirs.block, h) {
                    Some(o) => conflicts.push(Conflict {
                        host: h.clone(),
                        ours: self.held.get(o).map(|s| s.block),
                        theirs: theirs.block,
                        why: format!("its share overlaps {o}'s here; not taken in"),
                    }),
                    None => {
                        self.held.insert(h.clone(), theirs.clone());
                    }
                },
            }
        }
        // a free of a block some box holds now is history, not quarantine
        let held: Vec<Block> = self.held.values().map(|s| s.block).collect();
        self.freed
            .retain(|f| !held.iter().any(|b| b.overlaps(&f.block)));
        conflicts
    }
}

// ---- invariants, as plain functions (for the churn harness, and tests) ----

/// No two boxes' shares overlap in one view.
pub fn inv_no_overlap(s: &Shares) -> Result<(), String> {
    let v: Vec<(&String, &Share)> = s.held.iter().collect();
    for (i, (a, sa)) in v.iter().enumerate() {
        for (b, sb) in &v[i + 1..] {
            if sa.block.overlaps(&sb.block) {
                return Err(format!(
                    "shares of {a} (+{}/{}) and {b} (+{}/{}) overlap",
                    sa.block.offset, sa.block.prefix, sb.block.offset, sb.block.prefix
                ));
            }
        }
    }
    Ok(())
}

/// Two views (the two sides of a split, or leader and follower) never give
/// a block to two boxes and never give one box two blocks. A box one view
/// has freed (deleted by a majority leader) is ignored.
pub fn inv_views_agree(a: &Shares, b: &Shares) -> Result<(), String> {
    let gone = |v: &Shares, h: &str| v.freed.iter().any(|f| f.host == h);
    for (ha, sa) in &a.held {
        if gone(b, ha) {
            continue;
        }
        for (hb, sb) in &b.held {
            if gone(a, hb) {
                continue;
            }
            if ha == hb && sa.block != sb.block {
                return Err(format!(
                    "{ha} has +{}/{} on one side, +{}/{} on the other",
                    sa.block.offset, sa.block.prefix, sb.block.offset, sb.block.prefix
                ));
            }
            if ha != hb && sa.block.overlaps(&sb.block) {
                return Err(format!(
                    "{ha} on one side and {hb} on the other hold overlapping shares"
                ));
            }
        }
    }
    Ok(())
}

/// Every share held in `before` is held, unchanged, in `after`: what a
/// partition, a heal or a leader change must keep.
pub fn inv_unchanged(before: &Shares, after: &Shares) -> Result<(), String> {
    for (h, s) in &before.held {
        match after.held.get(h) {
            Some(t) if t.block == s.block => {}
            Some(t) => {
                return Err(format!(
                    "{h}'s share moved from +{}/{} to +{}/{}",
                    s.block.offset, s.block.prefix, t.block.offset, t.block.prefix
                ));
            }
            None => return Err(format!("{h}'s share disappeared")),
        }
    }
    Ok(())
}

/// Shares were handed out or freed (`before` -> `after`) only if the leader
/// that did it had a majority.
pub fn inv_changes_need_majority(
    before: &Shares,
    after: &Shares,
    had_majority: bool,
) -> Result<(), String> {
    if had_majority {
        return Ok(());
    }
    let same_keys = before.held.keys().eq(after.held.keys());
    if same_keys {
        inv_unchanged(before, after)
    } else {
        Err(format!(
            "shares changed without a majority: {:?} -> {:?}",
            before.held.keys().collect::<Vec<_>>(),
            after.held.keys().collect::<Vec<_>>()
        ))
    }
}

/// An address `host` allocated for a VM lies in its own share of `overlay`
/// (a VM moved later keeps its address, so check at allocation).
pub fn inv_vm_addr_in_share(
    s: &Shares,
    overlay: Cidr,
    host: &str,
    ip: Ipv4Addr,
) -> Result<(), String> {
    let Some(sh) = s.get(host) else {
        return Err(format!("{host} has no share, but allocated {ip}"));
    };
    let c = sh.block.in_net(overlay).map_err(|e| e.to_string())?;
    let (lo, hi) = sh.block.pool(overlay).map_err(|e| e.to_string())?;
    if c.contains(ip) && u32::from(ip) >= u32::from(lo) && u32::from(ip) <= u32::from(hi) {
        Ok(())
    } else {
        Err(format!(
            "{host} allocated {ip}, outside its pool {lo}..{hi}"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(h: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_764_000_000 + h * 3600, 0).unwrap()
    }
    fn net(s: &str) -> Cidr {
        s.parse().unwrap()
    }
    const OK: Result<(), String> = Ok(());
    fn no() -> Result<(), String> {
        majority(5, 2)
    }
    fn free(_: Block) -> bool {
        false
    }

    #[test]
    fn shares_are_stacked_lowest_first_and_kept() {
        let mut s = Shares::default();
        let a = s.allocate("a", 24, 16, t(0), OK, free).unwrap();
        let b = s.allocate("b", 24, 16, t(0), OK, free).unwrap();
        assert_eq!((a.block.offset, b.block.offset), (0, 256));
        assert_eq!(
            s.allocate("a", 24, 16, t(9), OK, free).unwrap(),
            a,
            "kept, not renumbered"
        );
        assert_eq!(
            s.allocate("a", 24, 16, t(9), no(), free).unwrap(),
            a,
            "kept without a majority too"
        );
        // a different size packs at the next aligned block
        let c = s.allocate("c", 23, 16, t(0), OK, free).unwrap();
        assert_eq!(
            c.block,
            Block {
                offset: 512,
                prefix: 23
            }
        );
        let d = s.allocate("d", 24, 16, t(0), OK, free).unwrap();
        assert_eq!(d.block.offset, 1024);
    }

    #[test]
    fn a_share_is_the_same_block_in_both_networks() {
        let b = Block::of_box_id(5);
        assert_eq!(
            b.in_net(net("10.23.0.0/16")).unwrap().to_string(),
            "10.23.5.0/24"
        );
        assert_eq!(
            b.in_net(net("10.24.0.0/16")).unwrap().to_string(),
            "10.24.5.0/24"
        );
        assert_eq!(
            b.host_addr(net("10.24.0.0/16")).unwrap(),
            Ipv4Addr::new(10, 24, 5, 1)
        );
        assert_eq!(
            b.pool(net("10.23.0.0/16")).unwrap(),
            (Ipv4Addr::new(10, 23, 5, 2), Ipv4Addr::new(10, 23, 5, 254))
        );
        assert!(
            Block {
                offset: 65536,
                prefix: 24
            }
            .in_net(net("10.24.0.0/16"))
            .is_err()
        );
        assert!(vm_capacity(24) >= DEFAULT_MAX_VMS_PER_BOX as u64);
        assert!(vm_capacity(25) < DEFAULT_MAX_VMS_PER_BOX as u64);
    }

    #[test]
    fn the_space_runs_out_cleanly() {
        let mut s = Shares::default();
        for i in 0..4 {
            s.allocate(&format!("b{i}"), 24, 22, t(0), OK, free)
                .unwrap();
        }
        let e = s.allocate("b4", 24, 22, t(0), OK, free).unwrap_err();
        assert!(matches!(e, ShareError::Full(_)), "{e}");
    }

    #[test]
    fn existing_boxes_are_adopted_on_their_current_ranges() {
        let mut s = Shares::default();
        for (h, id) in [
            ("timesink", 0u8),
            ("gram", 1),
            ("backup", 2),
            ("simplyaviary", 5),
        ] {
            s.adopt(h, Block::of_box_id(id), t(0)).unwrap();
        }
        assert_eq!(s.get("simplyaviary").unwrap().block.offset, 5 * 256);
        // adopting again is a no-op; a different block or an overlap is refused
        s.adopt("gram", Block::of_box_id(1), t(1)).unwrap();
        assert!(s.adopt("gram", Block::of_box_id(3), t(1)).is_err());
        assert!(s.adopt("new", Block::of_box_id(5), t(1)).is_err());
        // a new box fills the first gap: box 3's old /24
        let n = s.allocate("new", 24, 16, t(1), OK, free).unwrap();
        assert_eq!(n.block, Block::of_box_id(3));
    }

    #[test]
    fn freeing_needs_a_majority_and_reuse_waits_for_quarantine_and_quiet() {
        let mut s = Shares::default();
        s.allocate("a", 24, 16, t(0), OK, free).unwrap();
        s.allocate("b", 24, 16, t(0), OK, free).unwrap();
        let e = s.release("a", t(1), no()).unwrap_err();
        assert!(matches!(e, ShareError::NoMajority(_)), "{e}");
        assert!(s.get("a").is_some(), "a missing box is not deleted");
        assert!(s.release("a", t(1), OK).unwrap().is_some());
        assert_eq!(s.release("a", t(1), OK).unwrap(), None);
        // inside quarantine: the next box skips offset 0
        let c = s.allocate("c", 24, 16, t(2), OK, free).unwrap();
        assert_eq!(c.block.offset, 512);
        // after it, but something still uses the block: still skipped
        let d = s
            .allocate("d", 24, 16, t(30), OK, |b| b.offset == 0)
            .unwrap();
        assert_eq!(d.block.offset, 768);
        // quiet and past quarantine: reused
        let e = s.allocate("e", 24, 16, t(30), OK, free).unwrap();
        assert_eq!(e.block.offset, 0);
        assert!(s.freed.is_empty());
    }

    /// A 5-box mesh splits 3 | 2. Both sides elect a leader and keep
    /// their state; only the majority side may change shares.
    #[test]
    fn a_split_mesh_keeps_every_share_and_only_the_majority_side_hands_out() {
        let mut before = Shares::default();
        for (i, h) in ["b0", "b1", "b2", "b3", "b4"].iter().enumerate() {
            before.adopt(h, Block::of_box_id(i as u8), t(0)).unwrap();
        }
        let mut big = before.clone(); // b0 b1 b2: leader b0 hears 3 of 5
        let mut small = before.clone(); // b3 b4: leader b3 hears 2 of 5
        let big_q = || majority(5, 3);
        let small_q = || majority(5, 2);
        assert!(big_q().is_ok() && small_q().is_err());

        // a new box joins on each side
        let e = small
            .allocate("n-small", 24, 16, t(1), small_q(), free)
            .unwrap_err();
        assert!(e.to_string().contains("not a majority"), "{e}");
        let n = big.allocate("n-big", 24, 16, t(1), big_q(), free).unwrap();
        assert_eq!(n.block, Block::of_box_id(5));

        // nobody frees a missing box's share
        assert!(small.release("b0", t(1), small_q()).is_err());
        assert_eq!(
            big.get("b3"),
            before.get("b3"),
            "b3 is missing, not deleted"
        );

        // a cut-off box still gives its VMs addresses inside its own share
        let pool = small
            .get("b4")
            .unwrap()
            .block
            .pool(net("10.23.0.0/16"))
            .unwrap();
        let cfg: crate::dhcp::NetworkConfig = toml::from_str(&format!(
            "cidr = \"10.23.0.0/16\"\npool_start = \"{}\"\npool_end = \"{}\"",
            pool.0, pool.1
        ))
        .unwrap();
        let ip = cfg
            .allocate_with(None, &Default::default(), &Default::default())
            .unwrap();
        assert_eq!(ip, Ipv4Addr::new(10, 23, 4, 2));

        // every share is unchanged on both sides
        for h in ["b0", "b1", "b2", "b3", "b4"] {
            assert_eq!(big.get(h), before.get(h));
            assert_eq!(small.get(h), before.get(h));
        }

        // heal: each side takes in the other; nothing renumbers, nothing conflicts
        let (b, s) = (big.clone(), small.clone());
        assert!(small.merge(&b).is_empty());
        assert!(big.merge(&s).is_empty());
        assert_eq!(big, small);
        for h in ["b0", "b1", "b2", "b3", "b4"] {
            assert_eq!(big.get(h).unwrap().block, before.get(h).unwrap().block);
        }
        assert_eq!(big.get("n-big").unwrap().block, Block::of_box_id(5));
    }

    #[test]
    fn records_that_disagree_are_refused_and_both_boxes_keep_their_ranges() {
        let mut a = Shares::default();
        a.adopt("x", Block::of_box_id(1), t(0)).unwrap();
        a.adopt("y", Block::of_box_id(2), t(0)).unwrap();
        let mut b = Shares::default();
        b.adopt("x", Block::of_box_id(3), t(0)).unwrap(); // same box, other block
        b.adopt("z", Block::of_box_id(2), t(0)).unwrap(); // other box, y's block
        let c = a.merge(&b);
        assert_eq!(c.len(), 2, "{c:?}");
        assert_eq!(a.get("x").unwrap().block, Block::of_box_id(1));
        assert_eq!(a.get("y").unwrap().block, Block::of_box_id(2));
        assert!(a.get("z").is_none());
    }

    #[test]
    fn a_free_by_the_majority_leader_reaches_the_followers() {
        let mut leader = Shares::default();
        leader.adopt("gone", Block::of_box_id(4), t(0)).unwrap();
        let mut follower = leader.clone();
        leader.release("gone", t(2), OK).unwrap();
        assert!(follower.merge(&leader).is_empty());
        assert!(follower.get("gone").is_none());
        assert_eq!(follower.freed.len(), 1, "quarantined on the follower too");
        // a stale free (older than the share) does not take a share away
        let mut f2 = Shares::default();
        f2.adopt("gone", Block::of_box_id(4), t(5)).unwrap();
        let mut stale = leader.clone();
        stale.held.clear();
        f2.merge(&stale);
        assert!(f2.get("gone").is_some());
    }

    #[test]
    fn the_store_key_round_trips_and_is_absent_when_empty() {
        let mut s = Shares::default();
        s.adopt("a", Block::of_box_id(0), t(0)).unwrap();
        let js = serde_json::to_string(&s).unwrap();
        let back: Shares = serde_json::from_str(&js).unwrap();
        assert_eq!(back, s);
        let empty: Shares = serde_json::from_str("{}").unwrap();
        assert!(empty.is_empty());
    }

    /// Seeded churn: boxes join, fall off, split into groups that each
    /// elect a leader, get deleted, heal in stages; leaders die in the
    /// middle of an allocation. Every invariant is checked after every step.
    #[test]
    fn churn_keeps_every_invariant() {
        use rand::{Rng, SeedableRng, rngs::StdRng};
        let overlay = net("10.23.0.0/16");
        for seed in [1u64, 2, 3, 7, 11, 42, 99, 1234, 2026, 65535] {
            let mut rng = StdRng::seed_from_u64(seed);
            // one view per group; group = (members, view)
            let mut base = Shares::default();
            let mut alive: Vec<String> = (0..5).map(|i| format!("b{i}")).collect();
            for (i, h) in alive.iter().enumerate() {
                base.adopt(h, Block::of_box_id(i as u8), t(0)).unwrap();
            }
            let mut groups: Vec<(Vec<String>, Shares)> = vec![(alive.clone(), base)];
            let mut next = 5;
            for step in 1..200i64 {
                let now = t(step);
                match rng.gen_range(0..7) {
                    // split a random group in two
                    0 => {
                        let gi = rng.gen_range(0..groups.len());
                        if groups[gi].0.len() >= 2 {
                            let (mut m, v) = groups.remove(gi);
                            let cut = rng.gen_range(1..m.len());
                            let other: Vec<String> = m.split_off(cut);
                            groups.push((m, v.clone()));
                            groups.push((other, v));
                        }
                    }
                    // heal two groups (staggered: one pair per step)
                    1 if groups.len() >= 2 => {
                        let (ma, mut va) = groups.remove(0);
                        let gi = rng.gen_range(0..groups.len());
                        let (mb, vb) = groups.remove(gi);
                        let before = va.clone();
                        let c1 = va.merge(&vb);
                        assert!(c1.is_empty(), "seed {seed} step {step}: {c1:?}");
                        inv_unchanged(
                            &{
                                let mut b = before.clone();
                                b.held.retain(|h, _| !vb.freed.iter().any(|f| &f.host == h));
                                b
                            },
                            &va,
                        )
                        .unwrap_or_else(|e| panic!("seed {seed} step {step}: {e}"));
                        let mut m = ma;
                        m.extend(mb);
                        groups.push((m, va));
                    }
                    // a new box joins a random group
                    2 | 3 => {
                        let gi = rng.gen_range(0..groups.len());
                        let (m, v) = &mut groups[gi];
                        let known = v.held.len();
                        let heard = m.iter().filter(|h| v.held.contains_key(*h)).count();
                        let q = majority(known, heard);
                        let had = q.is_ok();
                        let before = v.clone();
                        let name = format!("n{next}");
                        next += 1;
                        // sometimes the leader dies mid-allocation: its
                        // result is never written
                        if rng.gen_bool(0.2) {
                            let mut lost = v.clone();
                            let _ = lost.allocate(&name, 24, 16, now, q.clone(), free);
                        } else {
                            match v.allocate(&name, 24, 16, now, q, free) {
                                Ok(_) => m.push(name),
                                Err(e) => assert!(!had || matches!(e, ShareError::Full(_)), "{e}"),
                            }
                        }
                        inv_changes_need_majority(&before, v, had)
                            .unwrap_or_else(|e| panic!("seed {seed} step {step}: {e}"));
                    }
                    // an explicit delete of a box in a random group
                    4 => {
                        let gi = rng.gen_range(0..groups.len());
                        let (m, v) = &mut groups[gi];
                        if m.len() >= 2 {
                            let known = v.held.len();
                            let heard = m.iter().filter(|h| v.held.contains_key(*h)).count();
                            let q = majority(known, heard);
                            let had = q.is_ok();
                            let before = v.clone();
                            let victim = m[rng.gen_range(0..m.len())].clone();
                            match v.release(&victim, now, q) {
                                Ok(_) => m.retain(|h| *h != victim),
                                Err(e) => assert!(!had, "{e}"),
                            }
                            inv_changes_need_majority(&before, v, had)
                                .unwrap_or_else(|e| panic!("seed {seed} step {step}: {e}"));
                        }
                    }
                    // a box in a random group starts a VM inside its own share
                    _ => {
                        let gi = rng.gen_range(0..groups.len());
                        let (m, v) = &groups[gi];
                        let h = &m[rng.gen_range(0..m.len())];
                        if let Some(sh) = v.get(h) {
                            let (lo, hi) = sh.block.pool(overlay).unwrap();
                            let cfg: crate::dhcp::NetworkConfig = toml::from_str(&format!(
                                "cidr = \"10.23.0.0/16\"\npool_start = \"{lo}\"\npool_end = \"{hi}\""
                            ))
                            .unwrap();
                            let ip = cfg
                                .allocate_with(None, &Default::default(), &Default::default())
                                .unwrap();
                            inv_vm_addr_in_share(v, overlay, h, ip)
                                .unwrap_or_else(|e| panic!("seed {seed} step {step}: {e}"));
                        }
                    }
                }
                for (_, v) in &groups {
                    inv_no_overlap(v).unwrap_or_else(|e| panic!("seed {seed} step {step}: {e}"));
                }
                for i in 0..groups.len() {
                    for j in i + 1..groups.len() {
                        inv_views_agree(&groups[i].1, &groups[j].1)
                            .unwrap_or_else(|e| panic!("seed {seed} step {step}: {e}"));
                    }
                }
                alive = groups.iter().flat_map(|(m, _)| m.clone()).collect();
            }
            // final heal: everyone merges; nothing conflicts or moves
            let mut all = groups[0].1.clone();
            for (_, v) in &groups[1..] {
                assert!(all.merge(v).is_empty(), "seed {seed}: final heal");
            }
            inv_no_overlap(&all).unwrap();
            for h in &alive {
                assert!(all.get(h).is_some(), "seed {seed}: {h} lost its share");
            }
        }
    }
}
