// SPDX-License-Identifier: GPL-3.0-or-later
//! The zones being served, each with the serial the store gave it
//! (store.rs).

use std::collections::BTreeMap;

use crate::zones::Zone;

#[derive(Default)]
pub struct Held {
    zones: BTreeMap<String, (Zone, u32)>,
}

impl Held {
    /// Serves this zone with this serial; true if the serial is new.
    pub fn put(&mut self, zone: Zone, serial: u32) -> bool {
        let key = zone.origin.to_ascii_lowercase();
        let old = self.zones.insert(key, (zone, serial));
        old.is_none_or(|(_, s)| s != serial)
    }

    /// The zone whose origin is `origin` (no trailing dot, any case).
    pub fn get(&self, origin: &str) -> Option<&(Zone, u32)> {
        let wanted = origin.trim_end_matches('.').to_ascii_lowercase();
        self.zones.get(&wanted)
    }
}
