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
//!
//! The exchange runs on the LAN interface itself, from the door's MAC,
//! through a raw (AF_PACKET) socket: the door's link has no IPv4 address
//! until the ACK, and Linux drops IPv4 arriving on an interface without
//! one while rp_filter is on, so an ordinary UDP socket there never saw
//! the OFFER. UDP 68 on the NIC stays the box's own DHCP client's.

use std::net::Ipv4Addr;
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

/// Send `m` from the door's MAC on the LAN interface `dev` and wait for
/// the matching reply, [`TRIES`] times (module docs: why raw).
pub async fn exchange(dev: &str, id: &Identity, m: &Msg) -> Result<Reply> {
    let (dev, id, m) = (dev.to_string(), id.clone(), m.clone());
    tokio::task::spawn_blocking(move || exchange_blocking(&dev, &id, &m))
        .await
        .context("the DHCP exchange task")?
}

fn exchange_blocking(dev: &str, id: &Identity, m: &Msg) -> Result<Reply> {
    let sock = raw::Socket::open(dev)?;
    let frame = udp_frame(&id.mac, m.ciaddr, &build(id, m));
    let mut buf = vec![0u8; 2048];
    for _ in 0..TRIES {
        sock.send(&frame)?;
        let deadline = std::time::Instant::now() + REPLY_WAIT;
        while std::time::Instant::now() < deadline {
            let Some(n) = sock.recv(&mut buf)? else {
                continue;
            };
            let reply = udp_payload(&buf[..n], CLIENT_PORT)
                .and_then(|p| parse_reply(p, &id.mac))
                .filter(|r| r.xid == m.xid);
            if let Some(r) = reply {
                return Ok(r);
            }
        }
    }
    bail!("no DHCP reply on {dev} after {TRIES} tries")
}

const ETH_HDR: usize = 14;
const IP_HDR: usize = 20;
const UDP_HDR: usize = 8;

/// A broadcast Ethernet frame from `src_mac`: IPv4 `src_ip` (unspecified
/// before a lease) to 255.255.255.255, UDP 68 to 67, carrying `payload`.
pub fn udp_frame(src_mac: &[u8; 6], src_ip: Ipv4Addr, payload: &[u8]) -> Vec<u8> {
    let udp_len = (UDP_HDR + payload.len()) as u16;
    let mut f = Vec::with_capacity(ETH_HDR + IP_HDR + usize::from(udp_len));
    f.extend_from_slice(&[0xff; 6]);
    f.extend_from_slice(src_mac);
    f.extend_from_slice(&[0x08, 0x00]);
    f.extend_from_slice(&ipv4_header(src_ip, Ipv4Addr::BROADCAST, udp_len));
    f.extend_from_slice(&CLIENT_PORT.to_be_bytes());
    f.extend_from_slice(&SERVER_PORT.to_be_bytes());
    f.extend_from_slice(&udp_len.to_be_bytes());
    f.extend_from_slice(&[0, 0]); // no UDP checksum: allowed over IPv4
    f.extend_from_slice(payload);
    f
}

fn ipv4_header(src: Ipv4Addr, dst: Ipv4Addr, udp_len: u16) -> [u8; IP_HDR] {
    let mut h = [0u8; IP_HDR];
    h[0] = 0x45;
    h[2..4].copy_from_slice(&(IP_HDR as u16 + udp_len).to_be_bytes());
    h[8] = 64; // TTL
    h[9] = 17; // UDP
    h[12..16].copy_from_slice(&src.octets());
    h[16..20].copy_from_slice(&dst.octets());
    let sum = ip_checksum(&h);
    h[10..12].copy_from_slice(&sum.to_be_bytes());
    h
}

fn ip_checksum(h: &[u8]) -> u16 {
    let mut sum: u32 = h
        .chunks(2)
        .map(|c| u32::from(u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)])))
        .sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// The UDP payload of an Ethernet frame carrying IPv4 UDP to `dport`.
pub fn udp_payload(frame: &[u8], dport: u16) -> Option<&[u8]> {
    if frame.get(12..14)? != [0x08, 0x00] {
        return None;
    }
    let ip = frame.get(ETH_HDR..)?;
    let ihl = usize::from(ip.first()? & 0x0f) * 4;
    if ip.first()? >> 4 != 4 || ihl < IP_HDR || *ip.get(9)? != 17 {
        return None;
    }
    let udp = ip.get(ihl..)?;
    if u16::from_be_bytes([*udp.get(2)?, *udp.get(3)?]) != dport {
        return None;
    }
    let len = usize::from(u16::from_be_bytes([*udp.get(4)?, *udp.get(5)?]));
    udp.get(UDP_HDR..len.max(UDP_HDR))
}

/// A raw packet socket on one interface, closed on drop.
mod raw {
    use anyhow::{Result, bail};

    pub struct Socket {
        fd: i32,
        ifindex: i32,
    }

    /// How long one `recv` waits before the caller checks its deadline.
    const RECV_SLICE_MS: libc::suseconds_t = 200_000;

    impl Socket {
        /// Every frame on `dev` (ETH_P_ALL): unicast replies to the door's
        /// MAC are handed to its macvlan link before an ETH_P_IP socket
        /// on the NIC would see them.
        pub fn open(dev: &str) -> Result<Self> {
            let name = std::ffi::CString::new(dev)?;
            // SAFETY: plain libc calls; the socket is closed by Drop.
            let (ifindex, fd) = unsafe {
                let idx = libc::if_nametoindex(name.as_ptr());
                let proto = i32::from((libc::ETH_P_ALL as u16).to_be());
                (
                    idx as i32,
                    libc::socket(libc::AF_PACKET, libc::SOCK_RAW, proto),
                )
            };
            if ifindex == 0 {
                bail!("no interface {dev}");
            }
            if fd < 0 {
                bail!("raw socket: {}", std::io::Error::last_os_error());
            }
            let s = Self { fd, ifindex };
            s.bind()?;
            s.set_recv_timeout()?;
            Ok(s)
        }

        fn addr(&self) -> libc::sockaddr_ll {
            // SAFETY: an all-zero sockaddr_ll is valid; fields set below.
            let mut sll: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
            sll.sll_family = libc::AF_PACKET as u16;
            sll.sll_protocol = (libc::ETH_P_ALL as u16).to_be();
            sll.sll_ifindex = self.ifindex;
            sll.sll_halen = 6;
            sll.sll_addr[..6].copy_from_slice(&[0xff; 6]);
            sll
        }

        fn bind(&self) -> Result<()> {
            let sll = self.addr();
            let len = std::mem::size_of::<libc::sockaddr_ll>() as u32;
            // SAFETY: sll lives across the call; len is its size.
            if unsafe { libc::bind(self.fd, (&raw const sll).cast(), len) } < 0 {
                bail!(
                    "binding the raw socket: {}",
                    std::io::Error::last_os_error()
                );
            }
            Ok(())
        }

        fn set_recv_timeout(&self) -> Result<()> {
            let tv = libc::timeval {
                tv_sec: 0,
                tv_usec: RECV_SLICE_MS,
            };
            let len = std::mem::size_of::<libc::timeval>() as u32;
            // SAFETY: tv lives across the call; len is its size.
            let r = unsafe {
                libc::setsockopt(
                    self.fd,
                    libc::SOL_SOCKET,
                    libc::SO_RCVTIMEO,
                    (&raw const tv).cast(),
                    len,
                )
            };
            if r < 0 {
                bail!("SO_RCVTIMEO: {}", std::io::Error::last_os_error());
            }
            Ok(())
        }

        pub fn send(&self, frame: &[u8]) -> Result<()> {
            let sll = self.addr();
            let len = std::mem::size_of::<libc::sockaddr_ll>() as u32;
            // SAFETY: frame and sll live across the call.
            let n = unsafe {
                libc::sendto(
                    self.fd,
                    frame.as_ptr().cast(),
                    frame.len(),
                    0,
                    (&raw const sll).cast(),
                    len,
                )
            };
            if n < 0 {
                bail!("sending DHCP: {}", std::io::Error::last_os_error());
            }
            Ok(())
        }

        /// One frame, or `None` when the slice ran out with nothing.
        pub fn recv(&self, buf: &mut [u8]) -> Result<Option<usize>> {
            // SAFETY: buf is writable for its whole length.
            let n = unsafe { libc::recv(self.fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n >= 0 {
                return Ok(Some(n as usize));
            }
            let e = std::io::Error::last_os_error();
            match e.kind() {
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted => Ok(None),
                _ => bail!("receiving DHCP: {e}"),
            }
        }
    }

    impl Drop for Socket {
        fn drop(&mut self) {
            // SAFETY: fd is ours and closed once.
            unsafe { libc::close(self.fd) };
        }
    }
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

    #[test]
    fn a_frame_is_broadcast_from_the_door_with_a_valid_ip_header() {
        let f = udp_frame(&MAC, Ipv4Addr::UNSPECIFIED, b"hello");
        assert_eq!(&f[0..6], &[0xff; 6]);
        assert_eq!(&f[6..12], &MAC);
        let ip = &f[ETH_HDR..ETH_HDR + IP_HDR];
        assert_eq!(ip_checksum(ip), 0, "a valid header sums to zero");
        assert_eq!(&ip[16..20], &[255; 4]);
        assert_eq!(u16::from_be_bytes([f[34], f[35]]), CLIENT_PORT);
        assert_eq!(u16::from_be_bytes([f[36], f[37]]), SERVER_PORT);
        assert_eq!(&f[ETH_HDR + IP_HDR + UDP_HDR..], b"hello");
    }

    /// The server's answer as it arrives on the wire: our frame's shape
    /// with the ports swapped.
    fn reply_frame(payload: &[u8]) -> Vec<u8> {
        let mut f = udp_frame(&[0x80, 0x82, 0xfe, 0, 0, 1], [192, 0, 2, 1].into(), payload);
        f[34..36].copy_from_slice(&SERVER_PORT.to_be_bytes());
        f[36..38].copy_from_slice(&CLIENT_PORT.to_be_bytes());
        f
    }

    #[test]
    fn a_reply_frame_gives_back_the_ack() {
        let f = reply_frame(&ack(9));
        let r = parse_reply(udp_payload(&f, CLIENT_PORT).unwrap(), &MAC).unwrap();
        assert_eq!((r.kind, r.xid), (MsgType::Ack, 9));
    }

    #[test]
    fn other_frames_are_not_dhcp_replies() {
        let ours = udp_frame(&MAC, Ipv4Addr::UNSPECIFIED, &ack(9));
        assert!(udp_payload(&ours, CLIENT_PORT).is_none(), "to port 67");
        let mut arp = reply_frame(&ack(9));
        arp[12..14].copy_from_slice(&[0x08, 0x06]);
        assert!(udp_payload(&arp, CLIENT_PORT).is_none());
        let mut tcp = reply_frame(&ack(9));
        tcp[ETH_HDR + 9] = 6;
        assert!(udp_payload(&tcp, CLIENT_PORT).is_none());
        assert!(udp_payload(&[0u8; 20], CLIENT_PORT).is_none());
    }
}
