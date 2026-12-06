// SPDX-License-Identifier: GPL-3.0-or-later
//! The zones being served, each with its serial. A serial changes only
//! when its zone's records do: to the time in seconds, or one more than
//! before if that is later.

use std::collections::BTreeMap;

use crate::zones::Zone;

#[derive(Default)]
pub struct Held {
    zones: BTreeMap<String, (Zone, u32)>,
}

impl Held {
    /// Puts in a fresh build; returns the origins of the zones that changed.
    pub fn update(&mut self, built: Vec<Zone>, now: u32) -> Vec<String> {
        let mut changed = Vec::new();
        for zone in built {
            let old = self.zones.get(&zone.origin);
            if old.is_some_and(|(z, _)| *z == zone) {
                continue;
            }
            let serial = old.map_or(now, |(_, s)| now.max(s.wrapping_add(1)));
            changed.push(zone.origin.clone());
            self.zones
                .insert(zone.origin.to_ascii_lowercase(), (zone, serial));
        }
        changed
    }

    /// The zone whose origin is `origin` (no trailing dot, any case).
    pub fn get(&self, origin: &str) -> Option<&(Zone, u32)> {
        let wanted = origin.trim_end_matches('.').to_ascii_lowercase();
        self.zones.get(&wanted)
    }
}
