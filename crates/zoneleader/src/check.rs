// SPDX-License-Identifier: GPL-3.0-or-later
//! `zoneleader check ZONE`: is this replica serving ZONE? It asks for the
//! zone's SOA on the port it answers on (`ZONELEADER_LISTEN`), over
//! loopback, and succeeds only on an authoritative answer. For a readiness
//! probe: a replica that has not built its zones yet is not ready.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::{Name, RecordType};
use tokio::net::UdpSocket;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(2);

/// Where this replica answers, seen from inside its own pod.
fn own_address() -> Result<SocketAddr> {
    let listen = std::env::var("ZONELEADER_LISTEN").unwrap_or_else(|_| "0.0.0.0:53".into());
    let listen: SocketAddr = listen.parse().context("ZONELEADER_LISTEN")?;
    Ok(SocketAddr::from(([127, 0, 0, 1], listen.port())))
}

fn question(zone: &str) -> Result<Vec<u8>> {
    let name = Name::from_ascii(format!("{}.", zone.trim_end_matches('.')))?;
    let mut m = Message::new(1, MessageType::Query, OpCode::Query);
    m.add_query(Query::query(name, RecordType::SOA));
    Ok(m.to_vec()?)
}

pub async fn check(zone: &str) -> Result<()> {
    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    socket.send_to(&question(zone)?, own_address()?).await?;
    let mut buf = [0u8; 512];
    let (n, _) = timeout(WAIT, socket.recv_from(&mut buf))
        .await
        .context("no answer")??;
    let answer = Message::from_vec(&buf[..n])?;
    if answer.metadata.response_code != ResponseCode::NoError || answer.answers.is_empty() {
        bail!("{zone}: {}", answer.metadata.response_code);
    }
    Ok(())
}
