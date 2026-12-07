// SPDX-License-Identifier: GPL-3.0-or-later
//! A real leader on loopback, a stand-in upstream resolver, and a
//! follower asked the way a box's DNS is asked.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, RwLock};

use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::rdata::A;
use hickory_proto::rr::{Name, RData, Record, RecordType};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::Notify;

use super::copy::Copy;
use super::settings::{Settings, from_resolv_conf};
use super::{Follower, listen, lookup, refresh_all};
use crate::declared::Declared;
use crate::keys::Keys;
use crate::leader::Leader;
use crate::store::Store;
use crate::tests::{declared, said};
use crate::{serve, zones};

const ZONES: [&str; 4] = [
    "mesh.example.org",
    "lan.example.org",
    "23.10.in-addr.arpa",
    "apps.mesh.example.org",
];
const FAR: &str = "192.0.2.99";

/// The test list with a zone inside the mesh zone.
fn declared_with_apps() -> Declared {
    let mut d = declared();
    let gateway = "10.23.0.240".parse().unwrap();
    let names = [("@".to_string(), gateway), ("gitea".to_string(), gateway)];
    d.zones.insert("apps.mesh.example.org".into(), names.into());
    d
}

/// A UDP socket and a TCP listener on the same loopback port. A free UDP
/// port's TCP twin may be taken by another test running at the same time,
/// so take a new port until both are free.
async fn port_pair() -> (UdpSocket, TcpListener, SocketAddr) {
    for _ in 0..50 {
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let at = udp.local_addr().unwrap();
        if let Ok(tcp) = TcpListener::bind(at).await {
            return (udp, tcp, at);
        }
    }
    panic!("no port free for both UDP and TCP");
}

/// A leader answering on loopback, letting loopback transfer.
async fn leader() -> (Arc<Leader>, SocketAddr) {
    let d = declared_with_apps();
    let built = zones::build(&d, &said());
    let l = Leader::new(
        d,
        vec!["127.0.0.1".parse().unwrap()],
        vec![],
        Keys::default(),
        Store::memory(),
    );
    l.rebuilt(built, 1000).await.unwrap();
    let l = Arc::new(l);
    let (udp, tcp, at) = port_pair().await;
    tokio::spawn(serve::udp(udp, l.clone()));
    tokio::spawn(serve::tcp(tcp, l.clone()));
    (l, at)
}

/// A resolver that says FAR to every question.
async fn upstream() -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let at = socket.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        while let Ok((n, peer)) = socket.recv_from(&mut buf).await {
            let ask = Message::from_vec(&buf[..n]).unwrap();
            let mut out = lookup::reply(&ask, ResponseCode::NoError);
            out.metadata.authoritative = false;
            let name = ask.queries[0].name().clone();
            out.add_answer(Record::from_rdata(
                name,
                60,
                RData::A(A(FAR.parse().unwrap())),
            ));
            socket.send_to(&out.to_vec().unwrap(), peer).await.unwrap();
        }
    });
    at
}

fn follower(
    leaders: Vec<SocketAddr>,
    upstreams: Vec<SocketAddr>,
    dir: &std::path::Path,
) -> Follower {
    let settings = Settings {
        leaders,
        zones: ZONES
            .iter()
            .map(|z| Name::from_ascii(format!("{z}.")).unwrap())
            .collect(),
        listen: vec![],
        dir: dir.to_path_buf(),
        upstreams,
        clients: vec!["127.0.0.0/8".parse().unwrap()],
    };
    Follower {
        settings,
        copies: RwLock::default(),
        poke: Notify::new(),
    }
}

fn question(name: &str, kind: RecordType, op: OpCode) -> Vec<u8> {
    let mut m = Message::new(9, MessageType::Query, op);
    m.add_query(Query::query(Name::from_ascii(name).unwrap(), kind));
    m.to_vec().unwrap()
}

async fn ask_from(f: &Follower, from: &str, name: &str, kind: RecordType) -> Message {
    let peer = SocketAddr::new(from.parse::<IpAddr>().unwrap(), 5353);
    let out = listen::handle(f, peer, false, &question(name, kind, OpCode::Query)).await;
    Message::from_vec(&out.unwrap()).unwrap()
}

async fn ask(f: &Follower, name: &str, kind: RecordType) -> Message {
    ask_from(f, "127.0.0.1", name, kind).await
}

fn addresses(m: &Message) -> Vec<String> {
    m.answers.iter().map(|r| r.data.to_string()).collect()
}

#[tokio::test]
async fn it_copies_the_zones_and_answers_from_them() {
    let ((_l, at), far) = (leader().await, upstream().await);
    let dir = tempfile::tempdir().unwrap();
    let f = follower(vec![at], vec![far], dir.path());
    refresh_all(&f).await;
    let web = ask(&f, "web-1.mesh.example.org.", RecordType::A).await;
    assert!(web.metadata.authoritative);
    assert_eq!(addresses(&web), ["10.23.0.50"]);
    let none = ask(&f, "nope.mesh.example.org.", RecordType::A).await;
    assert_eq!(none.metadata.response_code, ResponseCode::NXDomain);
    assert!(none.metadata.authoritative);
    assert_eq!(none.authorities[0].record_type(), RecordType::SOA);
    let nodata = ask(&f, "web-1.mesh.example.org.", RecordType::AAAA).await;
    assert_eq!(
        (nodata.metadata.response_code, nodata.answers.len()),
        (ResponseCode::NoError, 0)
    );
    let ptr = ask(&f, "50.0.23.10.in-addr.arpa.", RecordType::PTR).await;
    assert_eq!(addresses(&ptr), ["web-1.mesh.example.org."]);
}

#[tokio::test]
async fn a_zone_inside_another_answers_for_its_own_names() {
    let ((_l, at), far) = (leader().await, upstream().await);
    let dir = tempfile::tempdir().unwrap();
    let f = follower(vec![at], vec![far], dir.path());
    refresh_all(&f).await;
    let gitea = ask(&f, "gitea.apps.mesh.example.org.", RecordType::A).await;
    assert_eq!(addresses(&gitea), ["10.23.0.240"]);
    let soa = ask(&f, "apps.mesh.example.org.", RecordType::SOA).await;
    assert_eq!(soa.answers[0].name.to_ascii(), "apps.mesh.example.org.");
}

#[tokio::test]
async fn other_names_go_to_the_upstream_and_outsiders_are_refused() {
    let ((_l, at), far) = (leader().await, upstream().await);
    let dir = tempfile::tempdir().unwrap();
    let f = follower(vec![at], vec![far], dir.path());
    refresh_all(&f).await;
    let away = ask(&f, "debian.org.", RecordType::A).await;
    assert_eq!(addresses(&away), [FAR]);
    let outsider = ask_from(&f, "203.0.113.5", "web-1.mesh.example.org.", RecordType::A).await;
    assert_eq!(outsider.metadata.response_code, ResponseCode::Refused);
    assert!(!outsider.metadata.authoritative);
    let axfr = ask(&f, "mesh.example.org.", RecordType::AXFR).await;
    assert_eq!(axfr.metadata.response_code, ResponseCode::Refused);
}

#[tokio::test]
async fn with_the_leader_away_the_last_copy_answers() {
    let (_l, at) = leader().await;
    let dir = tempfile::tempdir().unwrap();
    refresh_all(&follower(vec![at], vec![], dir.path())).await;
    // a fresh start, the leader nowhere to be found
    let gone: SocketAddr = "127.0.0.1:9".parse().unwrap();
    let f = follower(vec![gone], vec![], dir.path());
    f.load_saved();
    refresh_all(&f).await;
    let web = ask(&f, "web-1.mesh.example.org.", RecordType::A).await;
    assert_eq!(addresses(&web), ["10.23.0.50"]);
}

#[tokio::test]
async fn a_new_serial_brings_the_new_zone() {
    let (l, at) = leader().await;
    let dir = tempfile::tempdir().unwrap();
    let f = follower(vec![at], vec![], dir.path());
    refresh_all(&f).await;
    let mut s = said();
    s.vms = serde_json::json!([{"spec": {"name": "new-1"}, "ip": "10.23.0.77"}]);
    l.rebuilt(zones::build(&l.declared, &s), 2000)
        .await
        .unwrap();
    let notify = question("mesh.example.org.", RecordType::SOA, OpCode::Notify);
    let peer: SocketAddr = "127.0.0.1:5353".parse().unwrap();
    assert!(listen::handle(&f, peer, false, &notify).await.is_some());
    refresh_all(&f).await;
    let new = ask(&f, "new-1.mesh.example.org.", RecordType::A).await;
    assert_eq!(addresses(&new), ["10.23.0.77"]);
}

#[tokio::test]
async fn the_leader_lets_the_boxes_it_knows_transfer() {
    let l = Leader::new(declared(), vec![], vec![], Keys::default(), Store::memory());
    l.set_boxes(zones::boxes(&l.declared, &said()));
    let targets: Vec<String> = l.notify_targets().iter().map(|t| t.to_string()).collect();
    assert_eq!(targets, ["10.23.0.1:53", "10.23.2.1:53"]);
}

#[test]
fn half_a_transfer_is_not_a_copy() {
    let origin = Name::from_ascii("mesh.example.org.").unwrap();
    let soa = crate::records::soa(&declared(), "mesh.example.org", 5).unwrap();
    let mut m = Message::new(1, MessageType::Response, OpCode::Query);
    m.add_answer(soa);
    assert!(Copy::from_wire(&origin, vec![m.to_vec().unwrap()]).is_err());
}

#[test]
fn resolv_conf_gives_the_servers_but_not_loopback() {
    let text = "# x\nsearch a\nnameserver 127.0.0.53\nnameserver 192.168.1.1 # router\nnameserver 2600::1\n";
    let got: Vec<String> = from_resolv_conf(text)
        .iter()
        .map(|a| a.to_string())
        .collect();
    assert_eq!(got, ["192.168.1.1:53", "[2600::1]:53"]);
}
