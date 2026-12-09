// SPDX-License-Identifier: GPL-3.0-or-later
//! A small DHCPv4 client (RFC 2131) for the front door's address: it asks
//! the LAN's DHCP server (usually the router) for a lease on the door's own
//! MAC, `00:00:5e:00:01:VRID`, under the name `aviary` (option 12) and the
//! FQDN `aviary.DOMAIN` (option 81). Because the MAC never changes, the
//! router gives the same address to whichever box holds the door.
//!
//! Only what the door needs: INIT-REBOOT (ask again for the address it had),
//! DISCOVER/OFFER/REQUEST/ACK, and renewal. Packet building and parsing are
//! pure and tested here; [`exchange`] is the one function that touches the
//! network.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::dhcp::wire::{CLIENT_PORT, MsgType, SERVER_PORT, opt};

const MAGIC: [u8; 4] = [99, 130, 83, 99];
/// RFC 4702 client FQDN option.
const OPT_FQDN: u8 = 81;
/// What we ask the server for: mask, router, DNS, domain, lease, server, T1, T2.
const PARAMS: [u8; 8] = [1, 3, 6, 15, 51, 54, 58, 59];
/// How long to wait for one reply.
const REPLY_WAIT: Duration = Duration::from_secs(4);
const TRIES: usize = 3;

/// What the client says about itself.
#[derive(Debug, Clone)]
pub struct Identity {
    pub mac: [u8; 6],
    pub hostname: String,
    /// `aviary.example.org`, or `None` to send the hostname only.
    pub fqdn: Option<String>,
}

/// A lease held (or last held) on the door's MAC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub addr: Ipv4Addr,
    pub prefix: u8,
    pub server: Ipv4Addr,
    pub lease_secs: u32,
    /// Seconds after `obtained` to renew (option 58, else half the lease).
    pub renew_secs: u32,
    pub router: Option<Ipv4Addr>,
    pub domain: Option<String>,
    /// Unix time the ACK arrived.
    pub obtained: u64,
}

impl Lease {
    pub fn renew_due(&self, now: u64) -> bool {
        now >= self.obtained + u64::from(self.renew_secs)
    }
    pub fn expired(&self, now: u64) -> bool {
        now >= self.obtained + u64::from(self.lease_secs)
    }
}

/// One message to send.
#[derive(Debug, Clone)]
pub struct Msg {
    pub kind: MsgType,
    pub xid: u32,
    /// Our address when renewing (ciaddr), else unspecified.
    pub ciaddr: Ipv4Addr,
    pub requested: Option<Ipv4Addr>,
    pub server: Option<Ipv4Addr>,
}

/// The BOOTREQUEST bytes for `m`. Always asks for a broadcast reply: the
/// door's interface has no address until the ACK.
pub fn build(id: &Identity, m: &Msg) -> Vec<u8> {
    let mut b = vec![0u8; 236];
    b[0] = 1; // BOOTREQUEST
    b[1] = 1; // Ethernet
    b[2] = 6;
    b[4..8].copy_from_slice(&m.xid.to_be_bytes());
    b[10] = 0x80; // broadcast flag
    b[12..16].copy_from_slice(&m.ciaddr.octets());
    b[28..34].copy_from_slice(&id.mac);
    b.extend_from_slice(&MAGIC);
    push(&mut b, opt::MSG_TYPE, &[m.kind.as_u8()]);
    let mut cid = vec![1u8];
    cid.extend_from_slice(&id.mac);
    push(&mut b, opt::CLIENT_ID, &cid);
    push(&mut b, opt::HOSTNAME, id.hostname.as_bytes());
    if let Some(f) = &id.fqdn {
        push(&mut b, OPT_FQDN, &fqdn_option(f));
    }
    if let Some(r) = m.requested {
        push(&mut b, opt::REQUESTED_IP, &r.octets());
    }
    if let Some(s) = m.server {
        push(&mut b, opt::SERVER_ID, &s.octets());
    }
    push(&mut b, opt::PARAM_LIST, &PARAMS);
    b.push(opt::END);
    b.resize(b.len().max(300), 0);
    b
}

fn push(b: &mut Vec<u8>, code: u8, val: &[u8]) {
    let val = &val[..val.len().min(255)];
    b.push(code);
    b.push(val.len() as u8);
    b.extend_from_slice(val);
}

/// RFC 4702: flags S (server updates the A record) and E (wire-format
/// name), two zero RCODE bytes, then the name as DNS labels.
fn fqdn_option(fqdn: &str) -> Vec<u8> {
    let mut v = vec![0x05, 0, 0];
    for label in fqdn
        .trim_end_matches('.')
        .split('.')
        .filter(|l| !l.is_empty())
    {
        let l = &label.as_bytes()[..label.len().min(63)];
        v.push(l.len() as u8);
        v.extend_from_slice(l);
    }
    v.push(0);
    v
}

/// A server's reply, the fields the door uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub kind: MsgType,
    pub xid: u32,
    pub yiaddr: Ipv4Addr,
    pub mask: Option<Ipv4Addr>,
    pub server: Option<Ipv4Addr>,
    pub router: Option<Ipv4Addr>,
    pub lease_secs: Option<u32>,
    pub renew_secs: Option<u32>,
    pub domain: Option<String>,
}

/// Parse a BOOTREPLY addressed to `mac`; `None` for anything else.
pub fn parse_reply(buf: &[u8], mac: &[u8; 6]) -> Option<Reply> {
    if buf.len() < 240 || buf[0] != 2 || &buf[28..34] != mac || buf[236..240] != MAGIC {
        return None;
    }
    let mut r = Reply {
        kind: MsgType::Nak,
        xid: u32::from_be_bytes(buf[4..8].try_into().ok()?),
        yiaddr: ip_at(&buf[16..20])?,
        mask: None,
        server: None,
        router: None,
        lease_secs: None,
        renew_secs: None,
        domain: None,
    };
    let mut kind = None;
    for (code, val) in options(&buf[240..]) {
        match code {
            opt::MSG_TYPE => kind = val.first().and_then(|b| MsgType::from_u8(*b)),
            opt::SUBNET_MASK => r.mask = ip_at(val),
            opt::SERVER_ID => r.server = ip_at(val),
            opt::ROUTER => r.router = ip_at(val),
            opt::LEASE_TIME => r.lease_secs = u32_at(val),
            opt::T1 => r.renew_secs = u32_at(val),
            opt::DOMAIN => r.domain = String::from_utf8(val.to_vec()).ok(),
            _ => {}
        }
    }
    r.kind = kind?;
    Some(r)
}

fn options(mut b: &[u8]) -> Vec<(u8, &[u8])> {
    let mut out = vec![];
    while let Some((&code, rest)) = b.split_first() {
        match code {
            opt::PAD => b = rest,
            opt::END => break,
            _ => {
                let Some((&len, rest)) = rest.split_first() else {
                    break;
                };
                let len = usize::from(len);
                if rest.len() < len {
                    break;
                }
                out.push((code, &rest[..len]));
                b = &rest[len..];
            }
        }
    }
    out
}

fn ip_at(v: &[u8]) -> Option<Ipv4Addr> {
    Some(Ipv4Addr::from(<[u8; 4]>::try_from(v.get(..4)?).ok()?))
}

fn u32_at(v: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(v.get(..4)?.try_into().ok()?))
}

/// The lease an ACK grants. Mask and lease time are required.
pub fn lease_from_ack(r: &Reply, now: u64) -> Result<Lease> {
    if r.kind != MsgType::Ack {
        bail!("not an ACK: {}", r.kind.name());
    }
    let mask = r.mask.context("the ACK has no subnet mask")?;
    let lease_secs = r.lease_secs.context("the ACK has no lease time")?;
    Ok(Lease {
        addr: r.yiaddr,
        prefix: u32::from(mask).count_ones() as u8,
        server: r.server.context("the ACK has no server id")?,
        lease_secs,
        renew_secs: r.renew_secs.unwrap_or(lease_secs / 2).min(lease_secs),
        router: r.router,
        domain: r.domain.clone(),
        obtained: now,
    })
}

/// Send `m` on `dev` and wait for the matching reply, [`TRIES`] times.
/// The socket is bound to the device, so a DHCP client on the LAN NIC
/// itself is not disturbed.
pub async fn exchange(dev: &str, id: &Identity, m: &Msg) -> Result<Reply> {
    let sock = client_socket(dev)?;
    let pkt = build(id, m);
    let to = SocketAddrV4::new(Ipv4Addr::BROADCAST, SERVER_PORT);
    let mut buf = vec![0u8; 1500];
    for _ in 0..TRIES {
        sock.send_to(&pkt, to).await.context("sending DHCP")?;
        let deadline = tokio::time::Instant::now() + REPLY_WAIT;
        while let Ok(r) = tokio::time::timeout_at(deadline, sock.recv(&mut buf)).await {
            let n = r.context("receiving DHCP")?;
            if let Some(reply) = parse_reply(&buf[..n], &id.mac).filter(|r| r.xid == m.xid) {
                return Ok(reply);
            }
        }
    }
    bail!("no DHCP reply on {dev} after {TRIES} tries")
}

fn client_socket(dev: &str) -> Result<tokio::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    s.set_reuse_port(true)?;
    s.set_broadcast(true)?;
    s.bind_device(Some(dev.as_bytes()))
        .with_context(|| format!("binding to {dev}"))?;
    s.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, CLIENT_PORT).into())
        .context("binding UDP 68")?;
    s.set_nonblocking(true)?;
    Ok(tokio::net::UdpSocket::from_std(s.into())?)
}

/// Get a lease: first ask again for `prev` (INIT-REBOOT), then the full
/// DISCOVER, OFFER, REQUEST, ACK.
pub async fn acquire(dev: &str, id: &Identity, prev: Option<Ipv4Addr>, now: u64) -> Result<Lease> {
    if let Some(addr) = prev {
        let m = msg(MsgType::Request, Ipv4Addr::UNSPECIFIED, Some(addr), None);
        if let Ok(r) = exchange(dev, id, &m).await
            && r.kind == MsgType::Ack
        {
            return lease_from_ack(&r, now);
        }
    }
    let offer = exchange(
        dev,
        id,
        &msg(MsgType::Discover, Ipv4Addr::UNSPECIFIED, None, None),
    )
    .await?;
    if offer.kind != MsgType::Offer {
        bail!("expected an OFFER, got {}", offer.kind.name());
    }
    let m = msg(
        MsgType::Request,
        Ipv4Addr::UNSPECIFIED,
        Some(offer.yiaddr),
        offer.server,
    );
    lease_from_ack(&exchange(dev, id, &m).await?, now)
}

/// Renew `lease` from its address. A NAK or no answer is an error: the
/// caller keeps the address until the lease runs out, then acquires again.
pub async fn renew(dev: &str, id: &Identity, lease: &Lease, now: u64) -> Result<Lease> {
    let r = exchange(dev, id, &msg(MsgType::Request, lease.addr, None, None)).await?;
    lease_from_ack(&r, now)
}

fn msg(
    kind: MsgType,
    ciaddr: Ipv4Addr,
    requested: Option<Ipv4Addr>,
    server: Option<Ipv4Addr>,
) -> Msg {
    Msg {
        kind,
        xid: rand::random(),
        ciaddr,
        requested,
        server,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: [u8; 6] = [0, 0, 0x5e, 0, 1, 23];

    fn id() -> Identity {
        Identity {
            mac: MAC,
            hostname: "aviary".into(),
            fqdn: Some("aviary.example.org".into()),
        }
    }

    fn opts_of(pkt: &[u8]) -> Vec<(u8, Vec<u8>)> {
        options(&pkt[240..])
            .into_iter()
            .map(|(c, v)| (c, v.to_vec()))
            .collect()
    }

    #[test]
    fn a_discover_names_the_door_and_asks_for_broadcast() {
        let p = build(
            &id(),
            &msg(MsgType::Discover, Ipv4Addr::UNSPECIFIED, None, None),
        );
        assert!(p.len() >= 300);
        assert_eq!(&p[28..34], &MAC);
        assert_eq!(p[10], 0x80);
        let o = opts_of(&p);
        assert!(o.contains(&(opt::MSG_TYPE, vec![1])));
        assert!(o.contains(&(opt::HOSTNAME, b"aviary".to_vec())));
        assert!(o.contains(&(opt::CLIENT_ID, vec![1, 0, 0, 0x5e, 0, 1, 23])));
        let fqdn = o.iter().find(|(c, _)| *c == OPT_FQDN).unwrap().1.clone();
        assert_eq!(
            fqdn,
            b"\x05\x00\x00\x06aviary\x07example\x03org\x00".to_vec()
        );
    }

    #[test]
    fn a_request_carries_the_address_and_server() {
        let m = msg(
            MsgType::Request,
            Ipv4Addr::UNSPECIFIED,
            Some([192, 0, 2, 50].into()),
            Some([192, 0, 2, 1].into()),
        );
        let o = opts_of(&build(&id(), &m));
        assert!(o.contains(&(opt::REQUESTED_IP, vec![192, 0, 2, 50])));
        assert!(o.contains(&(opt::SERVER_ID, vec![192, 0, 2, 1])));
    }

    fn ack(xid: u32) -> Vec<u8> {
        let mut b = vec![0u8; 236];
        b[0] = 2;
        b[4..8].copy_from_slice(&xid.to_be_bytes());
        b[16..20].copy_from_slice(&[192, 0, 2, 50]);
        b[28..34].copy_from_slice(&MAC);
        b.extend_from_slice(&MAGIC);
        push(&mut b, opt::MSG_TYPE, &[5]);
        push(&mut b, opt::SUBNET_MASK, &[255, 255, 255, 0]);
        push(&mut b, opt::SERVER_ID, &[192, 0, 2, 1]);
        push(&mut b, opt::ROUTER, &[192, 0, 2, 1]);
        push(&mut b, opt::LEASE_TIME, &3600u32.to_be_bytes());
        push(&mut b, opt::DOMAIN, b"example.org");
        b.push(opt::END);
        b
    }

    #[test]
    fn an_ack_becomes_a_lease() {
        let r = parse_reply(&ack(7), &MAC).unwrap();
        assert_eq!(r.kind, MsgType::Ack);
        assert_eq!(r.xid, 7);
        let l = lease_from_ack(&r, 1000).unwrap();
        assert_eq!(l.addr, Ipv4Addr::new(192, 0, 2, 50));
        assert_eq!(l.prefix, 24);
        assert_eq!(l.renew_secs, 1800, "half the lease without T1");
        assert_eq!(l.domain.as_deref(), Some("example.org"));
        assert!(!l.renew_due(2799) && l.renew_due(2800));
        assert!(!l.expired(4599) && l.expired(4600));
    }

    #[test]
    fn replies_for_other_macs_or_garbage_are_ignored() {
        assert!(parse_reply(&ack(7), &[1, 2, 3, 4, 5, 6]).is_none());
        assert!(parse_reply(&[0u8; 100], &MAC).is_none());
        let mut truncated = ack(7);
        truncated.truncate(245);
        let r = parse_reply(&truncated, &MAC);
        assert!(r.is_none() || r.unwrap().mask.is_none());
    }

    #[test]
    fn a_nak_is_not_a_lease() {
        let mut b = ack(7);
        let pos = 240 + 2; // MSG_TYPE value
        b[pos] = 6;
        let r = parse_reply(&b, &MAC).unwrap();
        assert_eq!(r.kind, MsgType::Nak);
        assert!(lease_from_ack(&r, 0).is_err());
    }
}
