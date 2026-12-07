// SPDX-License-Identifier: GPL-3.0-or-later
//! Every question about a zone this box does not hold goes on to the box's
//! own resolvers (`ZONELEADER_UPSTREAM`, else resolv.conf's), unchanged:
//! over UDP from a fresh port, over TCP if it came over TCP. Each resolver
//! is tried in turn; the first answer goes back.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(2);

/// A message id that differs from one question to the next (not a
/// secret: answers are also checked by where they came from).
pub fn fresh_id() -> u16 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    (nanos.subsec_nanos() ^ (nanos.subsec_nanos() >> 16)) as u16
}

fn id(bytes: &[u8]) -> Option<[u8; 2]> {
    Some([*bytes.first()?, *bytes.get(1)?])
}

async fn over_udp(to: SocketAddr, query: &[u8]) -> Option<Vec<u8>> {
    let any = if to.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let socket = UdpSocket::bind(any).await.ok()?;
    socket.send_to(query, to).await.ok()?;
    let mut buf = vec![0u8; 65535];
    loop {
        let (n, from) = timeout(WAIT, socket.recv_from(&mut buf)).await.ok()?.ok()?;
        if from == to && id(&buf[..n]) == id(query) {
            return Some(buf[..n].to_vec());
        }
    }
}

async fn over_tcp_now(to: SocketAddr, query: &[u8]) -> Option<Vec<u8>> {
    let mut stream = TcpStream::connect(to).await.ok()?;
    stream
        .write_u16(u16::try_from(query.len()).ok()?)
        .await
        .ok()?;
    stream.write_all(query).await.ok()?;
    let len = stream.read_u16().await.ok()?;
    let mut answer = vec![0u8; usize::from(len)];
    stream.read_exact(&mut answer).await.ok()?;
    Some(answer)
}

async fn over_tcp(to: SocketAddr, query: &[u8]) -> Option<Vec<u8>> {
    timeout(WAIT * 2, over_tcp_now(to, query)).await.ok()?
}

/// The first answer any of `upstreams` gives to `query`.
pub async fn ask(upstreams: &[SocketAddr], query: &[u8], tcp: bool) -> Option<Vec<u8>> {
    for to in upstreams {
        let answer = if tcp {
            over_tcp(*to, query).await
        } else {
            over_udp(*to, query).await
        };
        if answer.is_some() {
            return answer;
        }
    }
    None
}
