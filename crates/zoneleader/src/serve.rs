// SPDX-License-Identifier: GPL-3.0-or-later
//! The listeners: SOA over UDP, SOA and zone transfers over TCP (each
//! message after a two-byte length, RFC 1035 4.2.2).

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::time::timeout;

use crate::answer::{Ask, answer};
use crate::declared::Declared;
use crate::held::Held;

/// How long a TCP peer may take to send its next message.
const IDLE: Duration = Duration::from_secs(10);

pub struct Leader {
    pub declared: Declared,
    pub held: RwLock<Held>,
    pub secondaries: Vec<IpAddr>,
}

impl Leader {
    fn answer(&self, from: IpAddr, tcp: bool, bytes: &[u8]) -> Vec<Vec<u8>> {
        let held = self.held.read().unwrap_or_else(|e| e.into_inner());
        let ask = Ask {
            declared: &self.declared,
            held: &held,
            from,
            tcp,
            secondaries: &self.secondaries,
        };
        answer(&ask, bytes)
    }
}

pub async fn udp(socket: UdpSocket, leader: Arc<Leader>) {
    let mut buf = vec![0u8; 4096];
    loop {
        let Ok((n, peer)) = socket.recv_from(&mut buf).await else {
            continue;
        };
        for out in leader.answer(peer.ip(), false, &buf[..n]) {
            let _ = socket.send_to(&out, peer).await;
        }
    }
}

pub async fn tcp(listener: TcpListener, leader: Arc<Leader>) {
    loop {
        let Ok((stream, peer)) = listener.accept().await else {
            continue;
        };
        tokio::spawn(conversation(stream, peer, leader.clone()));
    }
}

/// One TCP peer: answer each message until it hangs up or goes quiet.
async fn conversation(mut stream: TcpStream, peer: SocketAddr, leader: Arc<Leader>) {
    while let Ok(Ok(len)) = timeout(IDLE, stream.read_u16()).await {
        let mut bytes = vec![0u8; usize::from(len)];
        if stream.read_exact(&mut bytes).await.is_err() {
            return;
        }
        for out in leader.answer(peer.ip(), true, &bytes) {
            let Ok(len) = u16::try_from(out.len()) else {
                return;
            };
            if stream.write_u16(len).await.is_err() || stream.write_all(&out).await.is_err() {
                return;
            }
        }
    }
}
