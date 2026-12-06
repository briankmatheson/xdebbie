// SPDX-License-Identifier: GPL-3.0-or-later
//! The DNS-01 challenges waiting for an ACME server: `_acme-challenge.NAME`
//! TXT records, put in by signed updates (update.rs) and taken out the same
//! way. One nobody takes out goes after an hour. They are held in memory:
//! a restart forgets them, and the ACME client simply tries again.

use std::collections::BTreeMap;

use crate::zones::Zone;

/// How long a challenge stays if nobody removes it, in seconds.
pub const KEEP: u32 = 3600;
/// The most challenges one name may have at once.
pub const MOST: usize = 8;

/// One change an update asks for.
#[derive(Debug, PartialEq)]
pub enum Change {
    Add {
        origin: String,
        owner: String,
        value: String,
    },
    /// `value: None` removes every challenge at the owner.
    Remove {
        origin: String,
        owner: String,
        value: Option<String>,
    },
}

/// (zone origin, owner in the zone), both lower case, to (value, added at).
#[derive(Clone, Default, PartialEq)]
pub struct Challenges {
    txt: BTreeMap<(String, String), Vec<(String, u32)>>,
}

impl Challenges {
    /// Makes one change; false if it would put too many at one name.
    fn apply(&mut self, change: &Change, now: u32) -> bool {
        match change {
            Change::Add {
                origin,
                owner,
                value,
            } => self.add(origin, owner, value, now),
            Change::Remove {
                origin,
                owner,
                value,
            } => {
                self.remove(origin, owner, value.as_deref());
                true
            }
        }
    }

    fn add(&mut self, origin: &str, owner: &str, value: &str, now: u32) -> bool {
        let values = self.txt.entry((origin.into(), owner.into())).or_default();
        if !values.iter().any(|(v, _)| v == value) {
            values.push((value.into(), now));
        }
        values.len() <= MOST
    }

    /// Removes one value at the owner, or every value if `value` is None.
    fn remove(&mut self, origin: &str, owner: &str, value: Option<&str>) {
        if let Some(values) = self.txt.get_mut(&(origin.into(), owner.into())) {
            values.retain(|(v, _)| value.is_some_and(|want| want != v));
        }
        self.txt.retain(|_, values| !values.is_empty());
    }

    /// Makes every change, or none of them (RFC 2136 3.4: all or nothing).
    pub fn apply_all(&mut self, changes: &[Change], now: u32) -> bool {
        let mut next = self.clone();
        if !changes.iter().all(|c| next.apply(c, now)) {
            return false;
        }
        *self = next;
        true
    }

    /// Drops the challenges older than KEEP.
    pub fn expire(&mut self, now: u32) {
        for values in self.txt.values_mut() {
            values.retain(|(_, at)| now.saturating_sub(*at) < KEEP);
        }
        self.txt.retain(|_, values| !values.is_empty());
    }

    /// Every challenge as (origin, owner, value, added at), for storing.
    pub fn rows(&self) -> Vec<(String, String, String, u32)> {
        let all = self.txt.iter().flat_map(|((origin, owner), values)| {
            let row = |(v, at): &(String, u32)| (origin.clone(), owner.clone(), v.clone(), *at);
            values.iter().map(row)
        });
        all.collect()
    }

    /// The challenges from stored rows.
    pub fn from_rows(rows: impl Iterator<Item = (String, String, String, u32)>) -> Challenges {
        let mut challenges = Challenges::default();
        for (origin, owner, value, added) in rows {
            let values = challenges.txt.entry((origin, owner)).or_default();
            values.push((value, added));
        }
        challenges
    }

    /// Adds the challenges to the zones they belong to.
    pub fn put_in(&self, zones: &mut [Zone]) {
        for zone in zones {
            let origin = zone.origin.to_ascii_lowercase();
            for ((o, owner), values) in &self.txt {
                if *o == origin {
                    let txt = values
                        .iter()
                        .map(|(v, _)| (owner.clone(), "TXT", v.clone()));
                    zone.records.extend(txt);
                }
            }
        }
    }
}
