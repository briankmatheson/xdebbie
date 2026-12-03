// SPDX-License-Identifier: GPL-3.0-or-later
//! Discovery over the mesh, whenever it can be.
//!
//! WireGuard carries no multicast, so the engine also sends every datagram
//! straight to each mesh peer, and dials a peer's API at its mesh address
//! while the API answers there. The LAN copy still goes out: a box that has
//! not joined yet finds the cluster by it, and a broken mesh must not make
//! two leaders. Receivers drop whichever copy comes second (its sequence
//! number does not rise).

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, RwLock},
    time::Duration,
};

use crate::mesh::MeshManager;

const EVERY: Duration = Duration::from_secs(5);
/// Failed checks in a row before a peer is dialled over the LAN again.
const MISSES: u32 = 3;

/// What discovery knows of the mesh right now.
#[derive(Debug, Clone, Default)]
pub struct View {
    /// This box's mesh address: announced, so peers can match it.
    pub me: Option<Ipv4Addr>,
    /// Every mesh peer's address: where datagrams go.
    pub peers: Vec<Ipv4Addr>,
    /// Peers whose API answers at its mesh address.
    pub up: HashSet<SocketAddr>,
}

pub type Shared = Arc<RwLock<View>>;

impl View {
    /// `url` at the sender's mesh address, if its API answers there. `addrs`
    /// is what the sender announced (signed, unlike a packet's source).
    pub fn url(&self, url: &str, addrs: &[IpAddr]) -> Option<String> {
        let ip = addrs.iter().find(|ip| {
            super::reach::port(url).is_some_and(|p| self.up.contains(&SocketAddr::new(**ip, p)))
        })?;
        super::reach::with_ip(url, *ip)
    }
}

/// Keep `view` current: the peers from the mesh's spec, and which of them
/// answer. `api_url` is this box's own; peers are asked at its port.
pub async fn run(mesh: Arc<MeshManager>, view: Shared, http: reqwest::Client, api_url: String) {
    let scheme = api_url.split("://").next().unwrap_or("https").to_string();
    let Some(port) = super::reach::port(&api_url) else {
        return;
    };
    let mut misses: HashMap<SocketAddr, u32> = HashMap::new();
    loop {
        let (spec, status) = mesh.get().await;
        let me = status
            .wireguard
            .as_ref()
            .and_then(|w| w.address.split('/').next()?.parse().ok());
        let peers: Vec<Ipv4Addr> = spec
            .peers
            .iter()
            .map(|p| p.remote)
            .filter(|ip| spec.enabled && !ip.is_unspecified())
            .collect();
        if let Ok(mut v) = view.write() {
            v.me = me;
            v.peers = peers.clone();
            v.up.retain(|a| peers.iter().any(|p| a.ip() == IpAddr::V4(*p)));
        }
        let checks = peers.iter().map(|ip| {
            let at = SocketAddr::new(IpAddr::V4(*ip), port);
            let get = http.get(format!("{scheme}://{at}/healthz"));
            async move {
                let r = get.timeout(Duration::from_secs(2)).send().await;
                (at, r.is_ok_and(|r| r.status().is_success()))
            }
        });
        for (at, ok) in futures::future::join_all(checks).await {
            let n = misses.entry(at).or_default();
            *n = if ok { 0 } else { *n + 1 };
            let Ok(mut v) = view.write() else { continue };
            if ok {
                v.up.insert(at);
            } else if *n >= MISSES {
                v.up.remove(&at);
            }
        }
        tokio::time::sleep(EVERY).await;
    }
}
