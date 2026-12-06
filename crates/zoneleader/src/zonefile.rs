// SPDX-License-Identifier: GPL-3.0-or-later
//! A zone as zone-file text, in the old sync's layout, so the two can be
//! compared line by line (the SOA line, which holds the serial, aside).

use crate::declared::Declared;
use crate::zones::Zone;

/// The SOA's timers: refresh, retry, expire, negative TTL.
pub const TIMERS: &str = "3600 900 1209600 60";
/// Every record's TTL.
pub const TTL: u32 = 60;

pub fn text(d: &Declared, zone: &Zone, serial: u32) -> String {
    let mut lines = vec![
        format!("$ORIGIN {}.", zone.origin),
        format!("$TTL {TTL}"),
        format!(
            "@\tIN SOA\t{}. hostmaster.{}. ({serial} {TIMERS})",
            d.ns, d.domain
        ),
        format!("@\tIN NS\t{}.", d.ns),
    ];
    for (owner, kind, value) in &zone.records {
        let value = if *kind == "TXT" {
            format!("\"{value}\"")
        } else {
            value.clone()
        };
        lines.push(format!("{owner}\tIN {kind}\t{value}"));
    }
    lines.join("\n") + "\n"
}

/// The text without its SOA line: what "the same zone" means.
#[cfg(test)]
pub fn without_soa(text: &str) -> Vec<&str> {
    text.lines().filter(|l| !l.contains("IN SOA")).collect()
}
