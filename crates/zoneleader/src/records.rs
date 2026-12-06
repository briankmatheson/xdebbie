// SPDX-License-Identifier: GPL-3.0-or-later
//! A zone as DNS records: its SOA, its NS, then every record.

use anyhow::{Context, Result, bail};
use hickory_proto::rr::rdata::{A, NS, PTR, SOA, TXT};
use hickory_proto::rr::{Name, RData, Record};

use crate::declared::Declared;
use crate::zonefile::TTL;
use crate::zones::Zone;

/// The SOA timers: refresh, retry, expire, negative TTL. A short refresh
/// keeps secondaries current when a NOTIFY is lost.
pub const REFRESH: i32 = 15;
pub const RETRY: i32 = 5;
pub const EXPIRE: i32 = 1_209_600;
pub const NEGATIVE: u32 = 60;

fn name(text: &str) -> Result<Name> {
    let full = if text.ends_with('.') {
        text.to_string()
    } else {
        format!("{text}.")
    };
    Name::from_ascii(&full).with_context(|| format!("the name {text:?}"))
}

/// The zone's SOA record, with this serial.
pub fn soa(d: &Declared, origin: &str, serial: u32) -> Result<Record> {
    let data = SOA::new(
        name(&d.ns)?,
        name(&format!("hostmaster.{}", d.domain))?,
        serial,
        REFRESH,
        RETRY,
        EXPIRE,
        NEGATIVE,
    );
    Ok(Record::from_rdata(name(origin)?, TTL, RData::SOA(data)))
}

/// One (owner, type, value) of a zone as a record.
fn record(origin: &str, (owner, kind, value): &(String, &'static str, String)) -> Result<Record> {
    let owner = match owner.as_str() {
        "@" => name(origin)?,
        _ => name(&format!("{owner}.{origin}"))?,
    };
    let data = match *kind {
        "A" => RData::A(A(value.parse().context("an A record")?)),
        "PTR" => RData::PTR(PTR(name(value)?)),
        "TXT" => RData::TXT(TXT::try_from(value.clone()).context("a TXT record")?),
        other => bail!("no record type {other} here"),
    };
    Ok(Record::from_rdata(owner, TTL, data))
}

/// The whole zone, SOA first: what a zone transfer sends (it then repeats
/// the SOA at the end).
pub fn all(d: &Declared, zone: &Zone, serial: u32) -> Result<Vec<Record>> {
    let ns = Record::from_rdata(name(&zone.origin)?, TTL, RData::NS(NS(name(&d.ns)?)));
    let mut out = vec![soa(d, &zone.origin, serial)?, ns];
    for r in &zone.records {
        out.push(record(&zone.origin, r)?);
    }
    Ok(out)
}
