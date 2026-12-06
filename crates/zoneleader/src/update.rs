// SPDX-License-Identifier: GPL-3.0-or-later
//! Which changes an RFC 2136 update asks for, and whether they are allowed.
//!
//! Only DNS-01 challenges: TXT records at `_acme-challenge.NAME`, where
//! NAME has an A record in the same zone (a certificate only for a name
//! DNS publishes). An update may add one (class IN), remove one (class
//! NONE) or remove all at a name (class ANY). Anything else, and any
//! prerequisite, refuses the whole update. The signature is checked
//! before this (tsig.rs).

use hickory_proto::op::{Message, ResponseCode};
use hickory_proto::rr::{DNSClass, RData, Record, RecordType};

use crate::challenges::Change;
use crate::held::Held;
use crate::zones::Zone;

/// The label a DNS-01 challenge sits under (RFC 8555 8.4).
const LABEL: &str = "_acme-challenge.";
/// The challenge's owner for the zone's own name (`@`).
const APEX_CHALLENGE: &str = "_acme-challenge";
/// The longest TXT string (RFC 1035 3.3).
const LONGEST: usize = 255;

/// The changes the update asks for, or the code to refuse it with.
pub fn changes(held: &Held, request: &Message) -> Result<Vec<Change>, ResponseCode> {
    let [zone] = request.queries.as_slice() else {
        return Err(ResponseCode::FormErr);
    };
    if zone.query_type() != RecordType::SOA {
        return Err(ResponseCode::FormErr);
    }
    let Some((zone, _)) = held.get(&zone.name().to_ascii()) else {
        return Err(ResponseCode::NotAuth);
    };
    if !request.answers.is_empty() || request.authorities.is_empty() {
        return Err(ResponseCode::Refused);
    }
    let changes = request.authorities.iter().map(|r| change(zone, r));
    changes.collect()
}

/// One record of the update section as a change.
fn change(zone: &Zone, record: &Record) -> Result<Change, ResponseCode> {
    let owner = challenge_owner(zone, record)?;
    let origin = zone.origin.to_ascii_lowercase();
    let value = match record.dns_class {
        DNSClass::IN | DNSClass::NONE => Some(value(record)?),
        DNSClass::ANY => None,
        _ => return Err(ResponseCode::FormErr),
    };
    Ok(match (record.dns_class, value) {
        (DNSClass::IN, Some(value)) => Change::Add {
            origin,
            owner,
            value,
        },
        (_, value) => Change::Remove {
            origin,
            owner,
            value,
        },
    })
}

/// The owner, if it is a TXT record at `_acme-challenge.NAME` for a
/// published NAME of this zone.
fn challenge_owner(zone: &Zone, record: &Record) -> Result<String, ResponseCode> {
    let owner = owner_in(zone, record).ok_or(ResponseCode::NotZone)?;
    let challenged = match owner.as_str() {
        APEX_CHALLENGE => "@",
        _ => owner.strip_prefix(LABEL).ok_or(ResponseCode::Refused)?,
    };
    if record.record_type() != RecordType::TXT || !published(zone, challenged) {
        return Err(ResponseCode::Refused);
    }
    Ok(owner)
}

/// The record's owner relative to the zone, lower case; None if outside it.
fn owner_in(zone: &Zone, record: &Record) -> Option<String> {
    let name = record
        .name
        .to_ascii()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let suffix = format!(".{}", zone.origin.to_ascii_lowercase());
    let owner = name.strip_suffix(&suffix)?;
    Some(owner.to_string())
}

/// Whether the zone has an A record at this owner.
fn published(zone: &Zone, owner: &str) -> bool {
    let a = zone.records.iter().filter(|(_, kind, _)| *kind == "A");
    a.map(|(o, _, _)| o.to_ascii_lowercase())
        .any(|o| o == owner)
}

/// A challenge's value: one TXT string of plain printable ASCII.
fn value(record: &Record) -> Result<String, ResponseCode> {
    let RData::TXT(txt) = &record.data else {
        return Err(ResponseCode::FormErr);
    };
    let [one] = &*txt.txt_data else {
        return Err(ResponseCode::Refused);
    };
    let plain = |b: &u8| b.is_ascii_graphic() && *b != b'"' && *b != b'\\';
    if one.is_empty() || one.len() > LONGEST || !one.iter().all(plain) {
        return Err(ResponseCode::Refused);
    }
    Ok(String::from_utf8_lossy(one).into_owned())
}
