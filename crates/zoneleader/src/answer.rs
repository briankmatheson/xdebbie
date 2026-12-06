// SPDX-License-Identifier: GPL-3.0-or-later
//! What the leader answers. Only two questions, both about a whole zone:
//! its SOA (anyone may ask), and the zone itself (AXFR, only the known
//! secondaries, only over TCP). Everything else is REFUSED: lookups are
//! CoreDNS's job.

use std::net::IpAddr;

use hickory_proto::op::{Message, MessageType, OpCode, ResponseCode};
use hickory_proto::rr::{Record, RecordType};

use crate::declared::Declared;
use crate::held::Held;
use crate::records;

/// Records per message in a zone transfer: well under 64 KiB.
const PER_MESSAGE: usize = 100;

/// Everything an answer needs to know.
pub struct Ask<'a> {
    pub declared: &'a Declared,
    pub held: &'a Held,
    pub from: IpAddr,
    pub tcp: bool,
    /// Who may transfer a zone.
    pub secondaries: &'a [IpAddr],
}

fn reply(ask: &Message, code: ResponseCode) -> Message {
    let mut out = Message::response(ask.metadata.id, ask.metadata.op_code);
    out.metadata.response_code = code;
    out.metadata.authoritative = code == ResponseCode::NoError;
    out.add_queries(ask.queries.clone());
    out
}

/// The answers to one request, as wire messages (a transfer may take several).
pub fn answer(ask: &Ask, bytes: &[u8]) -> Vec<Vec<u8>> {
    let Ok(request) = Message::from_vec(bytes) else {
        return Vec::new();
    };
    let messages = respond(ask, &request);
    messages.iter().filter_map(|m| m.to_vec().ok()).collect()
}

fn respond(ask: &Ask, request: &Message) -> Vec<Message> {
    let plain = request.metadata.message_type == MessageType::Query
        && request.metadata.op_code == OpCode::Query;
    let [query] = request.queries.as_slice() else {
        return vec![reply(request, ResponseCode::Refused)];
    };
    let Some((zone, serial)) = ask.held.get(&query.name().to_ascii()).filter(|_| plain) else {
        return vec![reply(request, ResponseCode::Refused)];
    };
    match query.query_type() {
        RecordType::SOA => with_records(
            request,
            records::soa(ask.declared, &zone.origin, *serial).map(|r| vec![r]),
        ),
        RecordType::AXFR if ask.tcp && ask.secondaries.contains(&ask.from) => {
            transfer(request, records::all(ask.declared, zone, *serial))
        }
        _ => vec![reply(request, ResponseCode::Refused)],
    }
}

fn with_records(request: &Message, built: anyhow::Result<Vec<Record>>) -> Vec<Message> {
    let Ok(answers) = built else {
        return vec![reply(request, ResponseCode::ServFail)];
    };
    let mut out = reply(request, ResponseCode::NoError);
    out.add_answers(answers);
    vec![out]
}

/// A zone transfer: the zone, then its SOA again, a hundred records a message.
fn transfer(request: &Message, built: anyhow::Result<Vec<Record>>) -> Vec<Message> {
    let Ok(mut all) = built else {
        return vec![reply(request, ResponseCode::ServFail)];
    };
    all.push(all[0].clone());
    let mut out = Vec::new();
    for (i, chunk) in all.chunks(PER_MESSAGE).enumerate() {
        let mut m = reply(request, ResponseCode::NoError);
        if i > 0 {
            m.queries.clear();
        }
        m.add_answers(chunk.to_vec());
        out.push(m);
    }
    out
}
