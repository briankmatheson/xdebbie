// SPDX-License-Identifier: GPL-3.0-or-later
use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::{Name, RData, RecordType};

use super::{declared, said};
use crate::answer::{Ask, answer};
use crate::held::Held;
use crate::keys::Keys;
use crate::leader::Leader;
use crate::nets::Net;
use crate::store::Store;
use crate::zones;

const SECONDARY: &str = "192.0.2.53";

fn held(now: u32) -> Held {
    let mut held = Held::default();
    for zone in zones::build(&declared(), &said()) {
        held.put(zone, now);
    }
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
    let secondaries: Vec<Net> = vec![SECONDARY.parse().unwrap()];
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

#[tokio::test]
async fn a_serial_moves_only_when_its_zone_does() {
    let l = Leader::new(declared(), vec![], vec![], Keys::default(), Store::memory());
    let build = |s| zones::build(&declared(), &s);
    l.rebuilt(build(said()), 1000).await.unwrap();
    assert!(l.rebuilt(build(said()), 2000).await.unwrap().is_empty());
    let serial = |l: &Leader| l.held.read().unwrap().get("MESH.example.org.").unwrap().1;
    assert_eq!(serial(&l), 1000);
    let mut s = said();
    s.vms = serde_json::json!([]);
    let changed = l.rebuilt(build(s), 999).await.unwrap();
    assert_eq!(changed, ["mesh.example.org", "23.10.in-addr.arpa"]);
    assert_eq!(serial(&l), 1001);
}

#[test]
fn a_network_lets_in_its_addresses_only() {
    let net: Net = "10.244.0.0/16".parse().unwrap();
    assert!(net.contains("10.244.3.7".parse().unwrap()));
    assert!(!net.contains("10.245.0.1".parse().unwrap()));
    assert!(!net.contains("::1".parse().unwrap()));
    let one: Net = "192.0.2.53".parse().unwrap();
    assert_eq!(one.single(), Some("192.0.2.53".parse().unwrap()));
    assert!(net.single().is_none() && "10.0.0.0/33".parse::<Net>().is_err());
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
