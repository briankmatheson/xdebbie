// SPDX-License-Identifier: GPL-3.0-or-later
//! Asking the leader: a zone's SOA serial (over UDP), and the whole zone
//! (AXFR over TCP, each message after its two-byte length).

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
use hickory_proto::rr::{Name, RecordType};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::timeout;

use super::copy::serial_of;

const WAIT: Duration = Duration::from_secs(3);
const TRANSFER: Duration = Duration::from_secs(20);
/// More messages than any zone of ours needs: a leader that goes on
/// sending is cut off.
const MOST: usize = 10_000;

fn question(id: u16, origin: &Name, kind: RecordType) -> Result<Vec<u8>> {
    let mut m = Message::new(id, MessageType::Query, OpCode::Query);
    m.add_query(Query::query(origin.clone(), kind));
    Ok(m.to_vec()?)
}

fn unbound(to: SocketAddr) -> SocketAddr {
    let any = if to.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    any.parse().expect("a literal address")
}

/// The serial of the leader's SOA for `origin`.
pub async fn serial(leader: SocketAddr, origin: &Name) -> Result<u32> {
    let socket = UdpSocket::bind(unbound(leader)).await?;
    let id = super::forward::fresh_id();
    socket
        .send_to(&question(id, origin, RecordType::SOA)?, leader)
        .await?;
    let mut buf = vec![0u8; 4096];
    loop {
        let (n, from) = timeout(WAIT, socket.recv_from(&mut buf))
            .await
            .context("no answer")??;
        let Ok(answer) = Message::from_vec(&buf[..n]) else {
            continue;
        };
        if from == leader && answer.metadata.id == id {
            return serial_of(answer.answers.first()).with_context(|| format!("{origin}: no SOA"));
        }
    }
}

/// How many SOA records `bytes` holds, as a transfer message; an error if
/// the leader said no (REFUSED: it does not know this box).
fn soas(bytes: &[u8]) -> Result<usize> {
    let message = Message::from_vec(bytes)?;
    let code = message.metadata.response_code;
    if code != ResponseCode::NoError {
        bail!("the leader said {code}");
    }
    Ok(message
        .answers
        .iter()
        .filter(|r| r.record_type() == RecordType::SOA)
        .count())
}

async fn read_message(stream: &mut TcpStream) -> Result<Vec<u8>> {
    let len = stream.read_u16().await?;
    let mut bytes = vec![0u8; usize::from(len)];
    stream.read_exact(&mut bytes).await?;
    Ok(bytes)
}

/// The messages of a whole transfer of `origin`: until the second SOA.
async fn transfer_now(leader: SocketAddr, origin: &Name) -> Result<Vec<Vec<u8>>> {
    let mut stream = TcpStream::connect(leader).await?;
    let ask = question(super::forward::fresh_id(), origin, RecordType::AXFR)?;
    stream.write_u16(u16::try_from(ask.len())?).await?;
    stream.write_all(&ask).await?;
    let (mut wire, mut seen) = (Vec::new(), 0);
    while seen < 2 {
        if wire.len() >= MOST {
            bail!("{origin}: the transfer did not end");
        }
        let bytes = read_message(&mut stream).await?;
        seen += soas(&bytes)?;
        wire.push(bytes);
    }
    Ok(wire)
}

/// [`transfer_now`], in [`TRANSFER`] at most.
pub async fn transfer(leader: SocketAddr, origin: &Name) -> Result<Vec<Vec<u8>>> {
    timeout(TRANSFER, transfer_now(leader, origin))
        .await
        .with_context(|| format!("{origin}: the transfer took too long"))?
}
