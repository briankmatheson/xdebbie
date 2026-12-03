// SPDX-License-Identifier: GPL-3.0-or-later
use anyhow::{Context, Result};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use tracing::debug;

pub const DEFAULT_MULTICAST_ADDR: &str = "239.0.0.42:23442";
const MAX_PACKET_SIZE: usize = 65536;

/// Where discovery datagrams go and come from: the multicast group in the
/// daemon, a simulated LAN in tests (`discovery/sim.rs`).
pub trait Transport: Send + Sync {
    /// Send one datagram (built by [`super::wire::seal`]) to every box.
    fn send(&self, bytes: &[u8]) -> Result<()>;
    /// Send one datagram straight to each of these boxes (mesh peers, which
    /// multicast does not reach). How many it went out to.
    fn send_to(&self, _bytes: &[u8], _peers: &[Ipv4Addr]) -> usize {
        0
    }
    /// One received datagram, unparsed, or `None` when nothing is waiting.
    /// Never blocks.
    fn recv(&self) -> Result<Option<(Vec<u8>, SocketAddr)>>;
}

impl Transport for MulticastSocket {
    fn send(&self, bytes: &[u8]) -> Result<()> {
        MulticastSocket::send(self, bytes)
    }
    fn send_to(&self, bytes: &[u8], peers: &[Ipv4Addr]) -> usize {
        let port = self.multicast_addr.port();
        peers
            .iter()
            .filter(|ip| match self.socket.send_to(bytes, (**ip, port)) {
                Ok(_) => true,
                Err(e) => {
                    debug!(%ip, error = %e, "discovery: not sent over the mesh");
                    false
                }
            })
            .count()
    }
    fn recv(&self) -> Result<Option<(Vec<u8>, SocketAddr)>> {
        MulticastSocket::recv(self)
    }
}

/// Multicast socket for discovery messages
pub struct MulticastSocket {
    socket: UdpSocket,
    multicast_addr: SocketAddr,
}

impl MulticastSocket {
    pub fn new(multicast_addr: &str, bind_addr: &str) -> Result<Self> {
        let multicast_addr: SocketAddr = multicast_addr
            .parse()
            .context("Invalid multicast address")?;

        let bind_addr: SocketAddr = bind_addr.parse().context("Invalid bind address")?;

        // Share the port: a replacement daemon (or a second one on the same
        // box, as in testing) must be able to join while the old one runs.
        let socket = {
            use socket2::{Domain, Protocol, Socket, Type};
            let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
                .context("Failed to create UDP socket")?;
            s.set_reuse_address(true).context("SO_REUSEADDR")?;
            s.set_reuse_port(true).context("SO_REUSEPORT")?;
            s.bind(&bind_addr.into())
                .context("Failed to bind UDP socket")?;
            // Bound to 0.0.0.0, Linux would also hand us every other group
            // any socket on this box joins on the same port (IP_MULTICAST_ALL).
            // Only our own group: a test or another tool on a private group
            // must not be heard as peers.
            if let Err(e) = s.set_multicast_all_v4(false) {
                debug!(error = %e, "IP_MULTICAST_ALL off not supported");
            }
            UdpSocket::from(s)
        };

        // Join the group on every interface that has an IPv4 address, not
        // just the one the default route leaves by. A box with a WireGuard
        // underlay, docker and libvirt bridges has several, and the one the
        // peers are actually on is not always the default (an unspecified
        // join picks exactly one). Sending still follows the routing table.
        if let IpAddr::V4(multicast_ip) = multicast_addr.ip() {
            let mut joined = 0;
            for ifa in super::reach::local_v4_interfaces() {
                match socket.join_multicast_v4(&multicast_ip, &ifa) {
                    Ok(()) => joined += 1,
                    Err(e) => debug!(%ifa, error = %e, "multicast join skipped"),
                }
            }
            if joined == 0 {
                socket
                    .join_multicast_v4(&multicast_ip, &Ipv4Addr::UNSPECIFIED)
                    .context("Failed to join multicast group")?;
            }

            // Set multicast TTL
            socket
                .set_multicast_ttl_v4(1)
                .context("Failed to set multicast TTL")?;

            // Set multicast loop (receive our own messages for testing)
            socket
                .set_multicast_loop_v4(true)
                .context("Failed to set multicast loop")?;
        } else {
            anyhow::bail!("Only IPv4 multicast is supported");
        }

        // Set non-blocking mode
        socket
            .set_nonblocking(true)
            .context("Failed to set non-blocking")?;

        debug!(
            "Multicast socket bound to {} and joined group {}",
            bind_addr, multicast_addr
        );

        Ok(Self {
            socket,
            multicast_addr,
        })
    }

    /// Send one datagram (built by [`super::wire::seal`]) to the group.
    pub fn send(&self, bytes: &[u8]) -> Result<()> {
        if bytes.len() > MAX_PACKET_SIZE {
            anyhow::bail!("Message too large: {} bytes", bytes.len());
        }
        self.socket
            .send_to(bytes, self.multicast_addr)
            .context("Failed to send multicast message")?;
        debug!("Sent {} bytes to {}", bytes.len(), self.multicast_addr);
        Ok(())
    }

    /// One received datagram, unparsed (see [`super::wire::open`]), or
    /// `None` when nothing is waiting.
    pub fn recv(&self) -> Result<Option<(Vec<u8>, SocketAddr)>> {
        let mut buf = vec![0u8; MAX_PACKET_SIZE];
        match self.socket.recv_from(&mut buf) {
            Ok((len, addr)) => {
                buf.truncate(len);
                debug!("Received {len} bytes from {addr}");
                Ok(Some((buf, addr)))
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e).context("Failed to receive from multicast socket"),
        }
    }
}
