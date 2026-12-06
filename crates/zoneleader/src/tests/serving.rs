// SPDX-License-Identifier: GPL-3.0-or-later
use std::net::IpAddr;

use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::{Name, RData, RecordType};

use super::{declared, said};
use crate::answer::{Ask, answer};
use crate::held::Held;
use crate::zones;

const SECONDARY: &str = "192.0.2.53";

fn held(now: u32) -> Held {
    let mut held = Held::default();
    held.update(zones::build(&declared(), &said()), now);
    held
}

fn ask(zone: &str, kind: RecordType, op: OpCode) -> Vec<u8> {
    let mut m = Message::new(7, MessageType::Query, op);
    m.add_query(Query::query(Name::from_ascii(zone).unwrap(), kind));
    m.to_vec().unwrap()
}

/// Asks the leader; returns every message it sends back.
fn asked(from: &str, tcp: bool, request: &[u8]) -> Vec<Message> {
    let (d, h) = (declared(), held(1000));
    let secondaries: Vec<IpAddr> = vec![SECONDARY.parse().unwrap()];
    let a = Ask {
        declared: &d,
        held: &h,
        from: from.parse().unwrap(),
        tcp,
        secondaries: &secondaries,
    };
    answer(&a, &Message::from_vec(request).unwrap())
        .iter()
        .map(|b| Message::from_vec(b).unwrap())
        .collect()
}

fn code(messages: &[Message]) -> ResponseCode {
    messages[0].metadata.response_code
}

#[test]
fn a_serial_moves_only_when_its_zone_does() {
    let mut h = held(1000);
    assert!(
        h.update(zones::build(&declared(), &said()), 2000)
            .is_empty()
    );
    assert_eq!(h.get("mesh.example.org.").unwrap().1, 1000);
    let mut s = said();
    s.vms = serde_json::json!([]);
    assert_eq!(
        h.update(zones::build(&declared(), &s), 999),
        ["mesh.example.org", "23.10.in-addr.arpa"]
    );
    assert_eq!(h.get("MESH.example.org").unwrap().1, 1001);
}

#[test]
fn anyone_may_ask_for_the_soa() {
    let got = asked(
        "198.51.100.1",
        false,
        &ask("mesh.example.org.", RecordType::SOA, OpCode::Query),
    );
    assert_eq!(code(&got), ResponseCode::NoError);
    assert!(got[0].metadata.authoritative);
    let RData::SOA(soa) = got[0].answers[0].data.clone() else {
        panic!("not an SOA")
    };
    assert_eq!(soa.serial, 1000);
}

#[test]
fn lookups_other_zones_and_notices_are_refused() {
    for request in [
        ask("ca.mesh.example.org.", RecordType::A, OpCode::Query),
        ask("mesh.example.org.", RecordType::NS, OpCode::Query),
        ask("example.net.", RecordType::SOA, OpCode::Query),
        ask("mesh.example.org.", RecordType::SOA, OpCode::Notify),
    ] {
        assert_eq!(
            code(&asked(SECONDARY, true, &request)),
            ResponseCode::Refused
        );
    }
}

#[test]
fn only_a_secondary_over_tcp_may_transfer() {
    let axfr = ask("mesh.example.org.", RecordType::AXFR, OpCode::Query);
    assert_eq!(code(&asked(SECONDARY, false, &axfr)), ResponseCode::Refused);
    assert_eq!(
        code(&asked("198.51.100.1", true, &axfr)),
        ResponseCode::Refused
    );
    assert_eq!(code(&asked(SECONDARY, true, &axfr)), ResponseCode::NoError);
}

#[test]
fn a_transfer_is_the_zone_between_two_soas() {
    let got = asked(
        SECONDARY,
        true,
        &ask("mesh.example.org.", RecordType::AXFR, OpCode::Query),
    );
    let records: Vec<_> = got.iter().flat_map(|m| m.answers.clone()).collect();
    assert_eq!(records.first().unwrap().record_type(), RecordType::SOA);
    assert_eq!(records.last().unwrap().record_type(), RecordType::SOA);
    assert_eq!(records.len(), 2 + 1 + 9); // two SOAs, the NS, nine names
}
