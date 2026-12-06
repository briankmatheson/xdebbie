// SPDX-License-Identifier: GPL-3.0-or-later
//! Signed updates for DNS-01 challenges, as cert-manager's RFC 2136 solver
//! sends them (v1.21.3, pkg/issuer/acme/dns/rfc2136): one TXT record,
//! added with class IN, removed with class NONE, signed with HMAC-SHA256.

use base64::{Engine, engine::general_purpose::STANDARD};
use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::rdata::TXT;
use hickory_proto::rr::rdata::tsig::TsigAlgorithm;
use hickory_proto::rr::{DNSClass, Name, RData, Record, RecordType, TSigner};

use super::{declared, said};
use crate::challenges::{KEEP, MOST};
use crate::keys::{FUDGE, Keys};
use crate::leader::{Handled, Leader};
use crate::store::Store;
use crate::zones;

const ZONE: &str = "mesh.example.org.";
const KEY: &str = "w10.";
const T: u32 = 1_000_000;

fn secret(byte: u8) -> String {
    STANDARD.encode([byte; 32])
}

async fn leader() -> Leader {
    let keys = Keys::one(KEY, &secret(7));
    let leader = Leader::new(declared(), Vec::new(), Vec::new(), keys, Store::memory());
    let built = zones::build(&declared(), &said());
    leader.rebuilt(built, T).await.unwrap();
    leader
}

fn txt(name: &str, class: DNSClass, value: &str) -> Record {
    let name = Name::from_ascii(name).unwrap();
    let mut r = if class == DNSClass::ANY {
        Record::update0(name, 0, RecordType::TXT)
    } else {
        Record::from_rdata(
            name,
            60,
            RData::TXT(TXT::try_from(value.to_string()).unwrap()),
        )
    };
    r.dns_class = class;
    r
}

/// An update to ZONE with these records, signed by `key` with `byte`s at `time`.
fn update(records: Vec<Record>, key: Option<(&str, u8)>, time: u32) -> Vec<u8> {
    update_to(ZONE, records, key, time)
}

fn update_to(zone: &str, records: Vec<Record>, key: Option<(&str, u8)>, time: u32) -> Vec<u8> {
    let mut m = Message::new(42, MessageType::Query, OpCode::Update);
    m.add_query(Query::query(
        Name::from_ascii(zone).unwrap(),
        RecordType::SOA,
    ));
    m.add_authorities(records);
    if let Some((name, byte)) = key {
        let raw = STANDARD.decode(secret(byte)).unwrap();
        let name = Name::from_ascii(name).unwrap();
        let signer = TSigner::new(raw, TsigAlgorithm::HmacSha256, name, FUDGE).unwrap();
        m.finalize(&signer, u64::from(time)).unwrap();
    }
    m.to_vec().unwrap()
}

fn signed(records: Vec<Record>, time: u32) -> Vec<u8> {
    update(records, Some((KEY, 7)), time)
}

async fn send(leader: &Leader, bytes: &[u8], now: u32) -> (ResponseCode, Handled) {
    let handled = leader
        .handle("192.0.2.9".parse().unwrap(), false, bytes, now)
        .await;
    let reply = Message::from_vec(&handled.replies[0]).unwrap();
    (reply.metadata.response_code, handled)
}

/// The zone's TXT records and serial, as served.
fn served(leader: &Leader) -> (Vec<String>, u32) {
    let held = leader.held.read().unwrap();
    let (zone, serial) = held.get(ZONE).unwrap();
    let txt = zone.records.iter().filter(|(_, k, _)| *k == "TXT");
    (txt.map(|(o, _, v)| format!("{o} {v}")).collect(), *serial)
}

const CHALLENGE: &str = "_acme-challenge.web-1.mesh.example.org.";

#[tokio::test]
async fn a_signed_challenge_goes_in_and_comes_out() {
    let l = leader().await;
    let add = signed(vec![txt(CHALLENGE, DNSClass::IN, "token-1")], T + 10);
    let (code, handled) = send(&l, &add, T + 10).await;
    assert_eq!(code, ResponseCode::NoError);
    assert_eq!(handled.changed, ["mesh.example.org"]);
    assert_eq!(
        served(&l),
        (vec!["_acme-challenge.web-1 token-1".into()], T + 10)
    );
    let remove = signed(vec![txt(CHALLENGE, DNSClass::NONE, "token-1")], T + 20);
    assert_eq!(send(&l, &remove, T + 20).await.0, ResponseCode::NoError);
    assert_eq!(served(&l), (Vec::new(), T + 20));
}

#[tokio::test]
async fn the_reply_is_signed_so_the_client_can_check_it() {
    let l = leader().await;
    let mut m = Message::new(42, MessageType::Query, OpCode::Update);
    m.add_query(Query::query(
        Name::from_ascii(ZONE).unwrap(),
        RecordType::SOA,
    ));
    m.add_authority(txt(CHALLENGE, DNSClass::IN, "token-1"));
    let raw = STANDARD.decode(secret(7)).unwrap();
    let signer = TSigner::new(
        raw,
        TsigAlgorithm::HmacSha256,
        Name::from_ascii(KEY).unwrap(),
        FUDGE,
    )
    .unwrap();
    let mut check = m.finalize(&signer, u64::from(T)).unwrap().unwrap();
    let handled = l
        .handle("192.0.2.9".parse().unwrap(), true, &m.to_vec().unwrap(), T)
        .await;
    assert!(check.verify(&handled.replies[0]).is_ok());
}

#[tokio::test]
async fn remove_all_takes_every_value_at_the_name() {
    let l = leader().await;
    for (i, v) in ["a", "b"].iter().enumerate() {
        send(
            &l,
            &signed(vec![txt(CHALLENGE, DNSClass::IN, v)], T + i as u32),
            T,
        )
        .await;
    }
    assert_eq!(served(&l).0.len(), 2);
    send(
        &l,
        &signed(vec![txt(CHALLENGE, DNSClass::ANY, "")], T + 5),
        T + 5,
    )
    .await;
    assert!(served(&l).0.is_empty());
}

#[tokio::test]
async fn a_bad_signature_changes_nothing() {
    let l = leader().await;
    let one = || vec![txt(CHALLENGE, DNSClass::IN, "token-1")];
    for (bytes, want) in [
        (update(one(), None, T), ResponseCode::Refused),
        (update(one(), Some(("eyrie.", 7)), T), ResponseCode::NotAuth),
        (update(one(), Some((KEY, 8)), T), ResponseCode::NotAuth),
        (
            signed(one(), T - u32::from(FUDGE) - 1),
            ResponseCode::NotAuth,
        ),
    ] {
        assert_eq!(send(&l, &bytes, T).await.0, want);
    }
    assert!(served(&l).0.is_empty());
}

#[tokio::test]
async fn only_challenges_for_published_names_are_taken() {
    let l = leader().await;
    let refused = [
        txt(
            "_acme-challenge.nobody.mesh.example.org.",
            DNSClass::IN,
            "t",
        ),
        txt("web-1.mesh.example.org.", DNSClass::IN, "t"),
        txt(
            "_acme-challenge.web-1.mesh.example.org.",
            DNSClass::IN,
            "two words",
        ),
        Record::from_rdata(
            Name::from_ascii(CHALLENGE).unwrap(),
            60,
            RData::A("10.0.0.1".parse().unwrap()),
        ),
    ];
    for (i, r) in refused.into_iter().enumerate() {
        let bytes = signed(vec![r], T + i as u32);
        assert_eq!(send(&l, &bytes, T).await.0, ResponseCode::Refused);
    }
}

#[tokio::test]
async fn a_name_outside_the_zone_is_not_in_it() {
    let l = leader().await;
    let outside = txt("_acme-challenge.web-1.example.net.", DNSClass::IN, "t");
    assert_eq!(
        send(&l, &signed(vec![outside], T), T).await.0,
        ResponseCode::NotZone
    );
}

#[tokio::test]
async fn an_update_is_all_or_nothing() {
    let l = leader().await;
    let good = txt(CHALLENGE, DNSClass::IN, "token-1");
    let bad = txt(
        "_acme-challenge.nobody.mesh.example.org.",
        DNSClass::IN,
        "t",
    );
    assert_eq!(
        send(&l, &signed(vec![good, bad], T), T).await.0,
        ResponseCode::Refused
    );
    let many: Vec<Record> = (0..=MOST)
        .map(|i| txt(CHALLENGE, DNSClass::IN, &format!("v{i}")))
        .collect();
    assert_eq!(
        send(&l, &signed(many, T + 1), T).await.0,
        ResponseCode::Refused
    );
    assert!(served(&l).0.is_empty());
}

#[tokio::test]
async fn a_copy_of_an_update_sent_again_changes_nothing() {
    let l = leader().await;
    let add = signed(vec![txt(CHALLENGE, DNSClass::IN, "token-1")], T);
    send(&l, &add, T).await;
    send(
        &l,
        &signed(vec![txt(CHALLENGE, DNSClass::NONE, "token-1")], T + 1),
        T + 1,
    )
    .await;
    let (code, handled) = send(&l, &add, T + 2).await;
    assert_eq!(code, ResponseCode::NoError);
    assert!(handled.changed.is_empty() && served(&l).0.is_empty());
}

#[tokio::test]
async fn a_challenge_nobody_removes_goes_after_an_hour() {
    let l = leader().await;
    send(
        &l,
        &signed(vec![txt(CHALLENGE, DNSClass::IN, "token-1")], T),
        T,
    )
    .await;
    l.rebuilt(zones::build(&declared(), &said()), T + KEEP - 1)
        .await
        .unwrap();
    assert_eq!(served(&l).0.len(), 1);
    l.rebuilt(zones::build(&declared(), &said()), T + KEEP)
        .await
        .unwrap();
    assert!(served(&l).0.is_empty());
}

#[test]
fn keys_come_from_a_folder_and_must_be_long() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("w10"), secret(7)).unwrap();
    std::fs::write(dir.path().join("..data"), "not a key").unwrap();
    let keys = Keys::from_dir(dir.path()).unwrap();
    assert_eq!(keys.names(), ["w10"]);
    std::fs::write(dir.path().join("short"), STANDARD.encode([1u8; 16])).unwrap();
    assert!(Keys::from_dir(dir.path()).is_err());
}

/// A leader whose declared list adds `apps.example.org`, with its own
/// name and a two-label name.
async fn leader_with_apps() -> Leader {
    let mut d = declared();
    let gateway = "10.23.0.240".parse().unwrap();
    let names = [("@".to_string(), gateway), ("ssh.git".to_string(), gateway)];
    d.zones.insert("apps.example.org".into(), names.into());
    let built = zones::build(&d, &said());
    let keys = Keys::one(KEY, &secret(7));
    let l = Leader::new(d, Vec::new(), Vec::new(), keys, Store::memory());
    l.rebuilt(built, T).await.unwrap();
    l
}

#[tokio::test]
async fn a_declared_zone_takes_challenges_for_its_own_name_too() {
    let l = leader_with_apps().await;
    let names = [
        "_acme-challenge.apps.example.org.",
        "_acme-challenge.ssh.git.apps.example.org.",
    ];
    for (i, name) in names.iter().enumerate() {
        let records = vec![txt(name, DNSClass::IN, "t")];
        let add = update_to("apps.example.org.", records, Some((KEY, 7)), T + i as u32);
        assert_eq!(send(&l, &add, T).await.0, ResponseCode::NoError, "{name}");
    }
}
