// SPDX-License-Identifier: GPL-3.0-or-later
//! Names and the addresses they stand for, in layers: a later layer wins.
//!
//! Every name is one plain label (`ca`, `eyrie-5`), checked here: no
//! wildcards, ever, and nothing a zone file could misread.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;

/// Why a name was refused.
#[derive(Debug, PartialEq)]
pub enum BadName {
    Wildcard(String),
    NotALabel(String),
}

/// Checks one label: letters, digits and inner hyphens, 1-63 long.
pub fn check(label: &str) -> Result<(), BadName> {
    if label.contains('*') {
        return Err(BadName::Wildcard(label.to_string()));
    }
    let ok_chars = label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    let ok_ends = !label.starts_with('-') && !label.ends_with('-');
    if label.is_empty() || label.len() > 63 || !ok_chars || !ok_ends {
        return Err(BadName::NotALabel(label.to_string()));
    }
    Ok(())
}

/// The short form of a host name: its first label, lower case.
pub fn short(name: &str) -> String {
    name.split('.').next().unwrap_or("").to_ascii_lowercase()
}

/// Name to address, kept sorted so zone files come out the same every time.
pub type Names = BTreeMap<String, Ipv4Addr>;

/// Adds `layer` on top of `names`; a name in both takes the layer's address.
pub fn put_over(names: &mut Names, layer: &Names) {
    for (name, ip) in layer {
        names.insert(name.clone(), *ip);
    }
}

/// Every name checked; the first bad one refuses the lot.
pub fn check_all(names: &Names) -> Result<(), BadName> {
    names.keys().try_for_each(|n| check(n))
}
