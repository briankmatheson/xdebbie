// SPDX-License-Identifier: GPL-3.0-or-later
//! The storage zone's DNS: a tiny authoritative responder for each box's
//! storage address (`<label>.<zone>` A 10.24.x.y), so `abe` URLs can name
//! a box instead of carrying its address.
//!
//! The rule is "lookups and zone transfers on 10.24 only":
//!
//! - `serve` binds UDP and TCP port 53 on one address inside the storage
//!   network, never the wildcard, and refuses to start otherwise.
//! - Every query from a source outside the storage network is answered
//!   REFUSED with no data over UDP. Over TCP the connection is closed
//!   before anything is read from it, so an outside peer cannot even send
//!   a transfer request.
//! - Zone transfers (AXFR, and IXFR, answered as a full transfer as RFC 1995
//!   allows) go over TCP only; over UDP they are REFUSED, from anywhere.
//!
//! Answers are authoritative (AA), TTL 30 everywhere, no compression. Names
//! are compared without regard to case. The responder knows only its own
//! zone: a name outside it is REFUSED (it does not recurse).

#![allow(dead_code)] // wired in the follow-up (specs/abe-storage-addr.md, "What is left")

use anyhow::{Result, bail};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tracing::{debug, warn};

use crate::dhcp::model::Cidr;

/// One storage zone: its name and every box's storage address.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Zone {
    /// e.g. `storage.example.org`: no trailing dot, lowercase.
    pub name: String,
    /// SOA serial; bump it whenever `records` changes.
    pub serial: u32,
    /// Label relative to `name` (lowercase, e.g. `box5`) -> address.
    pub records: BTreeMap<String, Ipv4Addr>,
}

const TTL: u32 = 30;
const SOA_REFRESH: u32 = 300;
const SOA_RETRY: u32 = 60;
const SOA_EXPIRE: u32 = 86400;
const SOA_MINIMUM: u32 = 30;
/// The largest UDP answer sent; bigger ones go out truncated (TC).
const UDP_MAX: usize = 512;
const TCP_READ_TIMEOUT: Duration = Duration::from_secs(10);

const T_A: u16 = 1;
const T_NS: u16 = 2;
const T_SOA: u16 = 6;
const T_IXFR: u16 = 251;
const T_AXFR: u16 = 252;
const T_ANY: u16 = 255;
const C_IN: u16 = 1;

const RC_NOERROR: u8 = 0;
const RC_FORMERR: u8 = 1;
const RC_NXDOMAIN: u8 = 3;
const RC_NOTIMP: u8 = 4;
const RC_REFUSED: u8 = 5;

/// May `src` ask at all? Only IPv4 sources inside the storage network; an
/// IPv4-mapped IPv6 source counts as its IPv4 address.
pub fn allowed(src: IpAddr, storage: Cidr) -> bool {
    let v4 = match src {
        IpAddr::V4(a) => a,
        IpAddr::V6(a) => match a.to_ipv4_mapped() {
            Some(a) => a,
            None => return false,
        },
    };
    storage.contains(v4)
}

/// The answer to one UDP query, or `None` for something to drop (shorter
/// than a header, or itself a response).
pub fn answer_udp(query: &[u8], src: IpAddr, storage: Cidr, zone: &Zone) -> Option<Vec<u8>> {
    let mut msgs = answer(query, src, storage, zone, false)?;
    let msg = msgs.remove(0);
    if msg.len() <= UDP_MAX {
        return Some(msg);
    }
    // Too big for UDP: header and question only, TC set; the client
    // retries over TCP.
    let q = parse(query)?;
    let qd = q
        .question
        .as_ref()
        .map(|x| x.raw.clone())
        .unwrap_or_default();
    let mut m = header(
        q.id,
        q.rd,
        true,
        msg[3] & 0x0f,
        u16::from(!qd.is_empty()),
        0,
        0,
    );
    m[2] |= 0x02;
    m.extend_from_slice(&qd);
    Some(m)
}

/// The messages (without the two-byte length prefix) answering one TCP
/// query. Empty for something to drop.
pub fn answer_tcp(query: &[u8], src: IpAddr, storage: Cidr, zone: &Zone) -> Vec<Vec<u8>> {
    answer(query, src, storage, zone, true).unwrap_or_default()
}

/// Serve `zone` on `bind`:53 (UDP and TCP) until an error. `bind` must be
/// a host address inside `storage`; the wildcard is refused.
pub async fn serve(bind: Ipv4Addr, storage: Cidr, zone: Arc<RwLock<Zone>>) -> Result<()> {
    if !storage.contains_host(bind) {
        bail!("storage DNS: {bind} is not a host address in {storage}; refusing to listen");
    }
    let udp = UdpSocket::bind((bind, 53)).await?;
    let tcp = TcpListener::bind((bind, 53)).await?;
    let r = tokio::try_join!(
        udp_loop(udp, storage, zone.clone()),
        tcp_loop(tcp, storage, zone)
    );
    if let Err(e) = &r {
        warn!("storage DNS on {bind}: {e}");
    }
    r.map(|_| ())
}

async fn udp_loop(udp: UdpSocket, storage: Cidr, zone: Arc<RwLock<Zone>>) -> Result<()> {
    let mut buf = vec![0u8; 4096];
    loop {
        let (n, peer) = udp.recv_from(&mut buf).await?;
        if !allowed(peer.ip(), storage) {
            debug!(%peer, "storage DNS: refused a UDP query from outside {storage}");
        }
        let reply = {
            let z = zone.read().unwrap_or_else(|e| e.into_inner());
            answer_udp(&buf[..n], peer.ip(), storage, &z)
        };
        if let Some(r) = reply
            && let Err(e) = udp.send_to(&r, peer).await
        {
            debug!(%peer, "storage DNS: sending a UDP answer: {e}");
        }
    }
}

async fn tcp_loop(tcp: TcpListener, storage: Cidr, zone: Arc<RwLock<Zone>>) -> Result<()> {
    loop {
        let (conn, peer) = tcp.accept().await?;
        if !allowed(peer.ip(), storage) {
            // Closed before anything is read: no transfer request from
            // outside the storage network gets as far as being parsed.
            debug!(%peer, "storage DNS: refused a TCP connection from outside {storage}");
            drop(conn);
            continue;
        }
        let z = zone.clone();
        tokio::spawn(async move {
            if let Err(e) = tcp_conn(conn, peer, storage, z).await {
                debug!(%peer, "storage DNS: TCP connection: {e}");
            }
        });
    }
}

/// One TCP connection: length-prefixed queries until EOF, or until one
/// takes longer than `TCP_READ_TIMEOUT` to arrive. A length prefix caps a
/// message at 64 KiB.
async fn tcp_conn(
    mut conn: TcpStream,
    peer: SocketAddr,
    storage: Cidr,
    zone: Arc<RwLock<Zone>>,
) -> Result<()> {
    loop {
        let mut len = [0u8; 2];
        match tokio::time::timeout(TCP_READ_TIMEOUT, conn.read_exact(&mut len)).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => return Ok(()),
        }
        let n = usize::from(u16::from_be_bytes(len));
        let mut q = vec![0u8; n];
        match tokio::time::timeout(TCP_READ_TIMEOUT, conn.read_exact(&mut q)).await {
            Ok(r) => r?,
            Err(_) => return Ok(()),
        };
        let replies = {
            let z = zone.read().unwrap_or_else(|e| e.into_inner());
            answer_tcp(&q, peer.ip(), storage, &z)
        };
        if replies.is_empty() {
            return Ok(());
        }
        for r in replies {
            let Ok(l) = u16::try_from(r.len()) else {
                bail!("answer of {} bytes is too big for TCP", r.len());
            };
            conn.write_all(&l.to_be_bytes()).await?;
            conn.write_all(&r).await?;
        }
    }
}

// ---------- the pure part ----------

struct Question {
    /// Lowercase, no trailing dot; empty for the root.
    name: String,
    qtype: u16,
    qclass: u16,
    /// The question exactly as asked (name, type, class), to echo back.
    raw: Vec<u8>,
}

struct Query {
    id: u16,
    rd: bool,
    opcode: u8,
    /// `None` when the question section does not parse or is not exactly
    /// one question.
    question: Option<Question>,
}

fn parse(m: &[u8]) -> Option<Query> {
    if m.len() < 12 {
        return None;
    }
    if m[2] & 0x80 != 0 {
        return None; // a response, not a query
    }
    let id = u16::from_be_bytes([m[0], m[1]]);
    let rd = m[2] & 0x01 != 0;
    let opcode = (m[2] >> 3) & 0x0f;
    let qdcount = u16::from_be_bytes([m[4], m[5]]);
    let question = (qdcount == 1).then(|| parse_question(m)).flatten();
    Some(Query {
        id,
        rd,
        opcode,
        question,
    })
}

fn parse_question(m: &[u8]) -> Option<Question> {
    let mut i = 12;
    let mut labels: Vec<String> = vec![];
    loop {
        let l = usize::from(*m.get(i)?);
        if l == 0 {
            i += 1;
            break;
        }
        if l > 63 {
            return None; // compression or a bad label: not in a question
        }
        let label = m.get(i + 1..i + 1 + l)?;
        labels.push(String::from_utf8_lossy(label).to_ascii_lowercase());
        i += 1 + l;
        if i > 12 + 255 {
            return None;
        }
    }
    let t = m.get(i..i + 4)?;
    Some(Question {
        name: labels.join("."),
        qtype: u16::from_be_bytes([t[0], t[1]]),
        qclass: u16::from_be_bytes([t[2], t[3]]),
        raw: m[12..i + 4].to_vec(),
    })
}

fn header(id: u16, rd: bool, aa: bool, rcode: u8, qd: u16, an: u16, ns: u16) -> Vec<u8> {
    let mut h = Vec::with_capacity(512);
    h.extend_from_slice(&id.to_be_bytes());
    h.push(0x80 | if aa { 0x04 } else { 0 } | u8::from(rd));
    h.push(rcode & 0x0f);
    h.extend_from_slice(&qd.to_be_bytes());
    h.extend_from_slice(&an.to_be_bytes());
    h.extend_from_slice(&ns.to_be_bytes());
    h.extend_from_slice(&0u16.to_be_bytes());
    h
}

fn put_name(out: &mut Vec<u8>, name: &str) {
    for l in name.split('.').filter(|l| !l.is_empty()) {
        out.push(l.len() as u8);
        out.extend_from_slice(l.as_bytes());
    }
    out.push(0);
}

fn rr(name: &str, rtype: u16, rdata: &[u8]) -> Vec<u8> {
    let mut r = vec![];
    put_name(&mut r, name);
    r.extend_from_slice(&rtype.to_be_bytes());
    r.extend_from_slice(&C_IN.to_be_bytes());
    r.extend_from_slice(&TTL.to_be_bytes());
    r.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
    r.extend_from_slice(rdata);
    r
}

fn soa(zone: &Zone) -> Vec<u8> {
    let mut d = vec![];
    put_name(&mut d, &format!("ns.{}", zone.name));
    put_name(&mut d, &format!("hostmaster.{}", zone.name));
    for v in [zone.serial, SOA_REFRESH, SOA_RETRY, SOA_EXPIRE, SOA_MINIMUM] {
        d.extend_from_slice(&v.to_be_bytes());
    }
    rr(&zone.name, T_SOA, &d)
}

fn ns(zone: &Zone) -> Vec<u8> {
    let mut d = vec![];
    put_name(&mut d, &format!("ns.{}", zone.name));
    rr(&zone.name, T_NS, &d)
}

fn a(zone: &Zone, label: &str, ip: Ipv4Addr) -> Vec<u8> {
    rr(&format!("{label}.{}", zone.name), T_A, &ip.octets())
}

/// A message: header, the question echoed, then answer and authority.
fn msg(q: &Query, rcode: u8, aa: bool, an: &[Vec<u8>], auth: &[Vec<u8>]) -> Vec<u8> {
    let qd = q.question.as_ref().map(|x| x.raw.as_slice()).unwrap_or(&[]);
    let mut m = header(
        q.id,
        q.rd,
        aa,
        rcode,
        u16::from(!qd.is_empty()),
        an.len() as u16,
        auth.len() as u16,
    );
    m.extend_from_slice(qd);
    for r in an.iter().chain(auth) {
        m.extend_from_slice(r);
    }
    m
}

fn answer(m: &[u8], src: IpAddr, storage: Cidr, zone: &Zone, tcp: bool) -> Option<Vec<Vec<u8>>> {
    let q = parse(m)?;
    if !allowed(src, storage) {
        return Some(vec![msg(&q, RC_REFUSED, false, &[], &[])]);
    }
    if q.opcode != 0 {
        return Some(vec![msg(&q, RC_NOTIMP, false, &[], &[])]);
    }
    let Some(qq) = &q.question else {
        return Some(vec![msg(&q, RC_FORMERR, false, &[], &[])]);
    };
    let zname = zone.name.to_ascii_lowercase();
    let label = if qq.name == zname {
        Some("")
    } else {
        qq.name
            .strip_suffix(&format!(".{zname}"))
            .filter(|l| !l.is_empty())
    };
    let Some(label) = label else {
        return Some(vec![msg(&q, RC_REFUSED, false, &[], &[])]);
    };
    if qq.qclass != C_IN && qq.qclass != T_ANY {
        return Some(vec![msg(&q, RC_REFUSED, false, &[], &[])]);
    }
    let soa_rr = soa(zone);
    if qq.qtype == T_AXFR || qq.qtype == T_IXFR {
        if !tcp || !label.is_empty() {
            return Some(vec![msg(&q, RC_REFUSED, false, &[], &[])]);
        }
        let mut an = vec![soa_rr.clone(), ns(zone)];
        an.extend(zone.records.iter().map(|(l, ip)| a(zone, l, *ip)));
        an.push(soa_rr);
        return Some(vec![msg(&q, RC_NOERROR, true, &an, &[])]);
    }
    let reply = if label.is_empty() {
        match qq.qtype {
            T_SOA => msg(&q, RC_NOERROR, true, &[soa_rr], &[]),
            T_NS => msg(&q, RC_NOERROR, true, &[ns(zone)], &[]),
            T_ANY => msg(&q, RC_NOERROR, true, &[soa_rr, ns(zone)], &[]),
            _ => msg(&q, RC_NOERROR, true, &[], &[soa_rr]),
        }
    } else if let Some(ip) = zone.records.get(label) {
        match qq.qtype {
            T_A | T_ANY => msg(&q, RC_NOERROR, true, &[a(zone, label, *ip)], &[]),
            _ => msg(&q, RC_NOERROR, true, &[], &[soa_rr]),
        }
    } else {
        msg(&q, RC_NXDOMAIN, true, &[], &[soa_rr])
    };
    Some(vec![reply])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn storage() -> Cidr {
        "10.24.0.0/16".parse().unwrap()
    }

    fn zone() -> Zone {
        Zone {
            name: "storage.example.org".into(),
            serial: 7,
            records: [
                ("box0".to_string(), Ipv4Addr::new(10, 24, 0, 1)),
                ("box5".to_string(), Ipv4Addr::new(10, 24, 5, 1)),
            ]
            .into_iter()
            .collect(),
        }
    }

    fn inside() -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(10, 24, 5, 1))
    }

    fn outside() -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(10, 22, 5, 1))
    }

    fn query(name: &str, qtype: u16) -> Vec<u8> {
        let mut m = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        put_name(&mut m, name);
        m.extend_from_slice(&qtype.to_be_bytes());
        m.extend_from_slice(&C_IN.to_be_bytes());
        m
    }

    fn rcode(m: &[u8]) -> u8 {
        m[3] & 0x0f
    }

    fn count(m: &[u8], at: usize) -> u16 {
        u16::from_be_bytes([m[at], m[at + 1]])
    }

    fn skip_name(m: &[u8], mut i: usize) -> usize {
        loop {
            let l = m[i];
            if l == 0 {
                return i + 1;
            }
            if l & 0xc0 == 0xc0 {
                return i + 2;
            }
            i += 1 + usize::from(l);
        }
    }

    /// (type, rdata) of every answer and authority record.
    fn records(m: &[u8]) -> Vec<(u16, Vec<u8>)> {
        let mut i = 12;
        for _ in 0..count(m, 4) {
            i = skip_name(m, i) + 4;
        }
        let n = count(m, 6) + count(m, 8);
        let mut out = vec![];
        for _ in 0..n {
            i = skip_name(m, i);
            let t = u16::from_be_bytes([m[i], m[i + 1]]);
            let len = usize::from(u16::from_be_bytes([m[i + 8], m[i + 9]]));
            out.push((t, m[i + 10..i + 10 + len].to_vec()));
            i += 10 + len;
        }
        assert_eq!(i, m.len(), "trailing bytes");
        out
    }

    #[test]
    fn a_record_from_inside() {
        let r = answer_udp(
            &query("box5.storage.example.org", T_A),
            inside(),
            storage(),
            &zone(),
        )
        .unwrap();
        assert_eq!(&r[..2], &[0x12, 0x34], "id echoed");
        assert_eq!(r[2] & 0x84, 0x84, "QR and AA");
        assert_eq!(r[2] & 0x01, 0x01, "RD echoed");
        assert_eq!(rcode(&r), RC_NOERROR);
        assert_eq!(count(&r, 4), 1, "question echoed");
        assert_eq!(records(&r), vec![(T_A, vec![10, 24, 5, 1])]);
    }

    #[test]
    fn names_are_case_insensitive() {
        let r = answer_udp(
            &query("BOX5.Storage.Example.ORG", T_A),
            inside(),
            storage(),
            &zone(),
        )
        .unwrap();
        assert_eq!(rcode(&r), RC_NOERROR);
        assert_eq!(records(&r), vec![(T_A, vec![10, 24, 5, 1])]);
    }

    #[test]
    fn a_query_from_outside_is_refused() {
        let r = answer_udp(
            &query("box5.storage.example.org", T_A),
            outside(),
            storage(),
            &zone(),
        )
        .unwrap();
        assert_eq!(rcode(&r), RC_REFUSED);
        assert!(records(&r).is_empty(), "no data to outsiders");
        let t = answer_tcp(
            &query("box5.storage.example.org", T_A),
            outside(),
            storage(),
            &zone(),
        );
        assert_eq!(t.len(), 1);
        assert_eq!(rcode(&t[0]), RC_REFUSED);
        assert!(records(&t[0]).is_empty());
    }

    #[test]
    fn transfers_from_outside_are_refused() {
        for qt in [T_AXFR, T_IXFR] {
            let t = answer_tcp(
                &query("storage.example.org", qt),
                outside(),
                storage(),
                &zone(),
            );
            assert_eq!(t.len(), 1, "type {qt}");
            assert_eq!(rcode(&t[0]), RC_REFUSED, "type {qt}");
            assert!(records(&t[0]).is_empty(), "type {qt}");
        }
    }

    #[test]
    fn transfers_over_udp_are_refused_even_from_inside() {
        for qt in [T_AXFR, T_IXFR] {
            let r = answer_udp(
                &query("storage.example.org", qt),
                inside(),
                storage(),
                &zone(),
            )
            .unwrap();
            assert_eq!(rcode(&r), RC_REFUSED, "type {qt}");
            assert!(records(&r).is_empty());
        }
    }

    #[test]
    fn axfr_from_inside_is_soa_every_record_soa() {
        for qt in [T_AXFR, T_IXFR] {
            let t = answer_tcp(
                &query("storage.example.org", qt),
                inside(),
                storage(),
                &zone(),
            );
            assert_eq!(t.len(), 1);
            assert_eq!(rcode(&t[0]), RC_NOERROR);
            let rs = records(&t[0]);
            assert_eq!(rs.first().unwrap().0, T_SOA);
            assert_eq!(rs.last().unwrap().0, T_SOA);
            let a: Vec<Vec<u8>> = rs
                .iter()
                .filter(|(t, _)| *t == T_A)
                .map(|(_, d)| d.clone())
                .collect();
            assert_eq!(a, vec![vec![10, 24, 0, 1], vec![10, 24, 5, 1]]);
            // serial 7 sits after the two names in the SOA rdata
            let soa = &rs[0].1;
            let at = skip_name(soa, skip_name(soa, 0));
            assert_eq!(u32::from_be_bytes(soa[at..at + 4].try_into().unwrap()), 7);
        }
    }

    #[test]
    fn transfer_of_a_name_below_the_apex_is_refused() {
        let t = answer_tcp(
            &query("box5.storage.example.org", T_AXFR),
            inside(),
            storage(),
            &zone(),
        );
        assert_eq!(rcode(&t[0]), RC_REFUSED);
    }

    #[test]
    fn unknown_name_is_nxdomain_with_soa() {
        let r = answer_udp(
            &query("box9.storage.example.org", T_A),
            inside(),
            storage(),
            &zone(),
        )
        .unwrap();
        assert_eq!(rcode(&r), RC_NXDOMAIN);
        assert_eq!(r[2] & 0x04, 0x04, "authoritative");
        let rs = records(&r);
        assert_eq!(count(&r, 6), 0);
        assert_eq!(rs.len(), 1);
        assert_eq!(rs[0].0, T_SOA);
    }

    #[test]
    fn other_types_for_a_known_name_are_empty_with_soa() {
        let r = answer_udp(
            &query("box5.storage.example.org", 28),
            inside(),
            storage(),
            &zone(),
        )
        .unwrap();
        assert_eq!(rcode(&r), RC_NOERROR);
        assert_eq!(count(&r, 6), 0);
        assert_eq!(records(&r)[0].0, T_SOA);
    }

    #[test]
    fn apex_has_soa_and_ns() {
        let z = zone();
        let r = answer_udp(
            &query("storage.example.org", T_SOA),
            inside(),
            storage(),
            &z,
        )
        .unwrap();
        assert_eq!(records(&r)[0].0, T_SOA);
        let r = answer_udp(&query("storage.example.org", T_NS), inside(), storage(), &z).unwrap();
        assert_eq!(records(&r)[0].0, T_NS);
    }

    #[test]
    fn names_outside_the_zone_are_refused() {
        for n in [
            "example.org",
            "box5.storage.example.com",
            "xstorage.example.org",
        ] {
            let r = answer_udp(&query(n, T_A), inside(), storage(), &zone()).unwrap();
            assert_eq!(rcode(&r), RC_REFUSED, "{n}");
        }
    }

    #[test]
    fn garbage_and_responses_are_dropped() {
        assert!(answer_udp(&[1, 2, 3], inside(), storage(), &zone()).is_none());
        assert!(answer_udp(&[], inside(), storage(), &zone()).is_none());
        assert!(answer_tcp(&[0; 5], inside(), storage(), &zone()).is_empty());
        let mut resp = query("box5.storage.example.org", T_A);
        resp[2] |= 0x80;
        assert!(answer_udp(&resp, inside(), storage(), &zone()).is_none());
        // a header with a broken question: FORMERR, not a crash
        let mut bad = query("box5.storage.example.org", T_A);
        bad.truncate(16);
        let r = answer_udp(&bad, inside(), storage(), &zone()).unwrap();
        assert_eq!(rcode(&r), RC_FORMERR);
    }

    #[test]
    fn v4_mapped_v6_sources_count_as_v4() {
        let mapped: IpAddr = "::ffff:10.24.5.1".parse().unwrap();
        assert!(allowed(mapped, storage()));
        let r = answer_udp(
            &query("box5.storage.example.org", T_A),
            mapped,
            storage(),
            &zone(),
        )
        .unwrap();
        assert_eq!(rcode(&r), RC_NOERROR);
        let out: IpAddr = "::ffff:10.22.5.1".parse().unwrap();
        assert!(!allowed(out, storage()));
        assert!(!allowed("fd00::1".parse().unwrap(), storage()));
    }

    #[tokio::test]
    async fn serve_refuses_a_bind_address_outside_the_storage_network() {
        let z = Arc::new(RwLock::new(zone()));
        for bind in [
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::new(10, 22, 5, 1),
            Ipv4Addr::new(10, 24, 0, 0),
        ] {
            let e = serve(bind, storage(), z.clone()).await.unwrap_err();
            assert!(e.to_string().contains("refusing to listen"), "{bind}: {e}");
        }
    }
}
