// SPDX-License-Identifier: GPL-3.0-or-later
//! `zoneleader serve`: build the zones, answer for them, take signed
//! updates, and build them again every few seconds, telling the
//! secondaries what changed.

use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::net::{TcpListener, UdpSocket};

use crate::declared::Declared;
use crate::keys::Keys;
use crate::leader::Leader;
use crate::serve;
use crate::source::Source;
use crate::{notify, now, zones};

const EVERY: Duration = Duration::from_secs(5);

fn env_list<T: std::str::FromStr>(key: &str) -> Result<Vec<T>> {
    let text = std::env::var(key).unwrap_or_default();
    let items = text.split(',').map(str::trim).filter(|s| !s.is_empty());
    items
        .map(|s| s.parse().ok().with_context(|| format!("{key}: {s:?}")))
        .collect()
}

fn notify_targets(secondaries: &[IpAddr]) -> Result<Vec<SocketAddr>> {
    let set: Vec<SocketAddr> = env_list("ZONELEADER_NOTIFY")?;
    Ok(if set.is_empty() {
        secondaries
            .iter()
            .map(|ip| SocketAddr::new(*ip, 53))
            .collect()
    } else {
        set
    })
}

/// Builds the zones afresh; on a bad read, keeps serving the last.
async fn rebuild(leader: &Leader, source: &Source) -> Vec<String> {
    match source.read().await {
        Ok(s) => leader.rebuilt(zones::build(&leader.declared, &s), now()),
        Err(e) => {
            eprintln!("reading xdebbied's answers: {e:#}; serving the zones as they were");
            Vec::new()
        }
    }
}

/// Starts answering on `ZONELEADER_LISTEN`, UDP and TCP.
async fn listen(leader: &Arc<Leader>) -> Result<()> {
    let listen = std::env::var("ZONELEADER_LISTEN").unwrap_or_else(|_| "0.0.0.0:53".into());
    let udp = UdpSocket::bind(&listen).await.context("UDP")?;
    let tcp = TcpListener::bind(&listen).await.context("TCP")?;
    tokio::spawn(serve::udp(udp, leader.clone()));
    tokio::spawn(serve::tcp(tcp, leader.clone()));
    println!("answering on {listen}");
    Ok(())
}

/// The update keys from the folder `ZONELEADER_KEYS`; none if it is unset.
fn keys() -> Result<Keys> {
    let Ok(dir) = std::env::var("ZONELEADER_KEYS") else {
        println!("no ZONELEADER_KEYS: every update is refused");
        return Ok(Keys::default());
    };
    let keys = Keys::from_dir(Path::new(&dir))?;
    println!("update keys: {}", keys.names().join(", "));
    Ok(keys)
}

pub async fn serve(declared: Declared, source: Source) -> Result<()> {
    let secondaries: Vec<IpAddr> = env_list("ZONELEADER_SECONDARIES")?;
    let targets = notify_targets(&secondaries)?;
    let leader = Arc::new(Leader::new(declared, secondaries, targets, keys()?));
    println!("zones: {}", rebuild(&leader, &source).await.join(", "));
    listen(&leader).await?;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(EVERY) => changed(&leader, &source).await,
            _ = tokio::signal::ctrl_c() => return Ok(()),
        }
    }
}

async fn changed(leader: &Leader, source: &Source) {
    let changed = rebuild(leader, source).await;
    if !changed.is_empty() {
        println!("changed: {}", changed.join(", "));
        notify::tell_all(&changed, &leader.targets).await;
    }
}
