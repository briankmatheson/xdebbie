// SPDX-License-Identifier: GPL-3.0-or-later
//! The follower's listeners, UDP and TCP on each `ZONELEADER_LISTEN`
//! address, and what happens to one question: refused if the asker is not
//! a client; a NOTIFY wakes the refresh; a held zone is answered from its
//! copy (lookup.rs); anything else is forwarded (forward.rs).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use hickory_proto::op::{Message, OpCode, ResponseCode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::time::timeout;

use super::lookup::{reply, respond};
use super::{Follower, forward};
use crate::nets;

/// How long a TCP peer may take to send its next question.
const IDLE: Duration = Duration::from_secs(10);
/// The most a UDP answer may be without the asker's EDNS saying more.
const UDP_DEFAULT: usize = 512;
/// The most it may be at all (the DNS flag day's size).
const UDP_MOST: usize = 1232;

/// The answer as bytes, cut to a truncated one if it is too big for UDP
/// (the asker then asks again over TCP).
fn fit(answer: &Message, request: &Message, tcp: bool) -> Option<Vec<u8>> {
    let bytes = answer.to_vec().ok()?;
    let most = usize::from(request.max_payload()).clamp(UDP_DEFAULT, UDP_MOST);
    if tcp || bytes.len() <= most {
        return Some(bytes);
    }
    answer.truncate().to_vec().ok()
}

/// The answer to one question from `peer`; None to say nothing.
pub async fn handle(f: &Follower, peer: SocketAddr, tcp: bool, bytes: &[u8]) -> Option<Vec<u8>> {
    let request = Message::from_vec(bytes).ok()?;
    if !nets::allowed(&f.settings.clients, peer.ip()) {
        return fit(&reply(&request, ResponseCode::Refused), &request, tcp);
    }
    if request.metadata.op_code == OpCode::Notify {
        f.poke.notify_one();
        return fit(&reply(&request, ResponseCode::NoError), &request, tcp);
    }
    let held = {
        let copies = f.copies.read().unwrap_or_else(|e| e.into_inner());
        respond(&copies, &request)
    };
    if let Some(answer) = held {
        return fit(&answer, &request, tcp);
    }
    let forwarded = forward::ask(&f.settings.upstreams, bytes, tcp).await;
    forwarded.or_else(|| fit(&reply(&request, ResponseCode::ServFail), &request, tcp))
}

async fn udp(socket: Arc<UdpSocket>, f: Arc<Follower>) {
    let mut buf = vec![0u8; 4096];
    loop {
        let Ok((n, peer)) = socket.recv_from(&mut buf).await else {
            continue;
        };
        let (socket, f, bytes) = (socket.clone(), f.clone(), buf[..n].to_vec());
        // each question on its own: a slow forward holds up nobody else
        tokio::spawn(async move {
            if let Some(out) = handle(&f, peer, false, &bytes).await {
                let _ = socket.send_to(&out, peer).await;
            }
        });
    }
}

async fn tcp(listener: TcpListener, f: Arc<Follower>) {
    loop {
        let Ok((stream, peer)) = listener.accept().await else {
            continue;
        };
        tokio::spawn(conversation(stream, peer, f.clone()));
    }
}

/// One TCP peer: answer each question until it hangs up or goes quiet.
async fn conversation(mut stream: TcpStream, peer: SocketAddr, f: Arc<Follower>) {
    while let Ok(Ok(len)) = timeout(IDLE, stream.read_u16()).await {
        let mut bytes = vec![0u8; usize::from(len)];
        if stream.read_exact(&mut bytes).await.is_err() {
            return;
        }
        let Some(out) = handle(&f, peer, true, &bytes).await else {
            return;
        };
        let Ok(len) = u16::try_from(out.len()) else {
            return;
        };
        if stream.write_u16(len).await.is_err() || stream.write_all(&out).await.is_err() {
            return;
        }
    }
}

/// Starts answering on every `ZONELEADER_LISTEN` address.
pub async fn start(f: &Arc<Follower>) -> Result<()> {
    for at in &f.settings.listen {
        let socket = UdpSocket::bind(at)
            .await
            .with_context(|| format!("UDP {at}"))?;
        let listener = TcpListener::bind(at)
            .await
            .with_context(|| format!("TCP {at}"))?;
        tokio::spawn(udp(Arc::new(socket), f.clone()));
        tokio::spawn(tcp(listener, f.clone()));
        println!("answering on {at}");
    }
    Ok(())
}
