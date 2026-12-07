// SPDX-License-Identifier: GPL-3.0-or-later
//! Answering from the copies. A name in a zone this box holds is answered
//! here, authoritatively: its records, or no such record (NODATA), or no
//! such name (NXDOMAIN), the zone's SOA saying for how long. A name in no
//! zone held is not answered here at all: the caller forwards it.

use std::collections::BTreeMap;

use hickory_proto::op::{Message, OpCode, ResponseCode};
use hickory_proto::rr::{Name, Record, RecordType};

use super::copy::Copy;

/// The copies held, by origin (lowercase).
pub type Copies = BTreeMap<Name, Copy>;

/// What a zone has at a name.
#[derive(Debug, PartialEq)]
pub enum Found {
    Records(Vec<Record>),
    NoData,
    NxDomain,
}

/// The held zone `name` is in: the longest origin above it (so a zone
/// inside another, `aviary.mesh` inside `mesh`, answers for its own names).
pub fn zone_for<'a>(copies: &'a Copies, name: &Name) -> Option<&'a Copy> {
    let holds = copies.values().filter(|c| c.origin.zone_of(name));
    holds.max_by_key(|c| c.origin.num_labels())
}

fn wanted(record: &Record, kind: RecordType) -> bool {
    kind == RecordType::ANY || record.record_type() == kind
}

/// What `copy` has for `name` and `kind`. A name with nothing of its own but
/// names below it (`gitea.aviary` above `_acme-challenge.gitea.aviary`)
/// exists: NODATA, not NXDOMAIN. A CNAME answers for any type.
pub fn find(copy: &Copy, name: &Name, kind: RecordType) -> Found {
    let at: Vec<&Record> = copy.records.iter().filter(|r| r.name == *name).collect();
    let mut hits: Vec<Record> = at
        .iter()
        .filter(|r| wanted(r, kind))
        .map(|r| (*r).clone())
        .collect();
    if hits.is_empty() {
        hits = at
            .iter()
            .filter(|r| r.record_type() == RecordType::CNAME)
            .map(|r| (*r).clone())
            .collect();
    }
    if !hits.is_empty() {
        return Found::Records(hits);
    }
    let below = copy.records.iter().any(|r| name.zone_of(&r.name));
    if below {
        Found::NoData
    } else {
        Found::NxDomain
    }
}

/// The zone's SOA, to say how long a "no" may be kept (its minimum TTL).
fn negative_soa(copy: &Copy) -> Vec<Record> {
    let Some(mut soa) = copy.records.first().cloned() else {
        return Vec::new();
    };
    if let hickory_proto::rr::RData::SOA(data) = &soa.data {
        soa.ttl = soa.ttl.min(data.minimum);
    }
    vec![soa]
}

/// The start of every answer from here, recursion offered (what is not
/// held is forwarded). Not authoritative: [`respond`] says so for a copy's.
pub fn reply(request: &Message, code: ResponseCode) -> Message {
    let mut out = Message::response(request.metadata.id, request.metadata.op_code);
    out.metadata.response_code = code;
    out.metadata.recursion_desired = request.metadata.recursion_desired;
    out.metadata.recursion_available = true;
    out.add_queries(request.queries.clone());
    out
}

/// The answer to a question about a held zone; None for anything else
/// (to be forwarded). Zone transfers are the leader's, not ours: REFUSED.
pub fn respond(copies: &Copies, request: &Message) -> Option<Message> {
    let [query] = request.queries.as_slice() else {
        return None;
    };
    if request.metadata.op_code != OpCode::Query {
        return None;
    }
    let copy = zone_for(copies, query.name())?;
    let kind = query.query_type();
    if matches!(kind, RecordType::AXFR | RecordType::IXFR) {
        return Some(reply(request, ResponseCode::Refused));
    }
    let (code, found) = match find(copy, query.name(), kind) {
        Found::Records(records) => (ResponseCode::NoError, Some(records)),
        Found::NoData => (ResponseCode::NoError, None),
        Found::NxDomain => (ResponseCode::NXDomain, None),
    };
    let mut out = reply(request, code);
    out.metadata.authoritative = true;
    match found {
        Some(records) => out.add_answers(records),
        None => out.add_authorities(negative_soa(copy)),
    };
    Some(out)
}
