// SPDX-License-Identifier: GPL-3.0-or-later
//! NOTIFY (RFC 1996): tell the secondaries a zone changed, so they fetch it
//! now rather than at the next refresh. Lost notices only cost time.

use std::net::SocketAddr;
use std::time::Duration;

use hickory_proto::op::{Message, MessageType, OpCode, Query};
use hickory_proto::rr::{Name, RecordType};
use tokio::net::UdpSocket;
use tokio::time::timeout;

const TRIES: u32 = 3;
const WAIT: Duration = Duration::from_secs(2);

fn notice(origin: &str, id: u16) -> Option<Vec<u8>> {
    let name = Name::from_ascii(format!("{}.", origin.trim_end_matches('.'))).ok()?;
    let mut m = Message::new(id, MessageType::Query, OpCode::Notify);
    m.metadata.authoritative = true;
    m.add_query(Query::query(name, RecordType::SOA));
    m.to_vec().ok()
}

/// Tells one secondary; true once it answers.
async fn tell(origin: &str, to: SocketAddr) -> bool {
    let bind: SocketAddr = if to.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }
        .parse()
        .unwrap();
    let Ok(socket) = UdpSocket::bind(bind).await else {
        return false;
    };
    let Some(bytes) = notice(origin, rand_id()) else {
        return false;
    };
    let mut buf = [0u8; 512];
    for _ in 0..TRIES {
        if socket.send_to(&bytes, to).await.is_err() {
            return false;
        }
        if let Ok(Ok((_, from))) = timeout(WAIT, socket.recv_from(&mut buf)).await {
            return from == to;
        }
    }
    false
}

/// A message id that differs between notices (not a secret).
fn rand_id() -> u16 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    (nanos.subsec_nanos() & 0xffff) as u16
}

/// Tells every secondary about every changed zone, all at once (a box that
/// is down costs its own wait, not everyone's), and says how it went.
pub async fn tell_all(changed: &[String], targets: &[SocketAddr]) {
    let mut all = tokio::task::JoinSet::new();
    for origin in changed {
        for to in targets {
            let (origin, to) = (origin.clone(), *to);
            all.spawn(async move { (tell(&origin, to).await, origin, to) });
        }
    }
    while let Some(Ok((heard, origin, to))) = all.join_next().await {
        let how = if heard { "answered" } else { "no answer" };
        println!("notify {origin} -> {to}: {how}");
    }
}
