// SPDX-License-Identifier: GPL-3.0-or-later
//! `zoneleader serve`: build the zones, answer for them, take signed
//! updates, and build them again every few seconds, telling the
//! secondaries what changed.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::net::{TcpListener, UdpSocket};

use crate::declared::Declared;
use crate::keys::Keys;
use crate::leader::Leader;
use crate::nets::Net;
use crate::pg::Pg;
use crate::serve;
use crate::source::Source;
use crate::store::Store;
use crate::{notify, now, zones};

const EVERY: Duration = Duration::from_secs(5);

fn env_list<T: std::str::FromStr>(key: &str) -> Result<Vec<T>> {
    let text = std::env::var(key).unwrap_or_default();
    let items = text.split(',').map(str::trim).filter(|s| !s.is_empty());
    items
        .map(|s| s.parse().ok().with_context(|| format!("{key}: {s:?}")))
        .collect()
}

/// `ZONELEADER_NOTIFY`, else each secondary that is one address, on port 53.
fn notify_targets(secondaries: &[Net]) -> Result<Vec<SocketAddr>> {
    let set: Vec<SocketAddr> = env_list("ZONELEADER_NOTIFY")?;
    if !set.is_empty() {
        return Ok(set);
    }
    let singles = secondaries.iter().filter_map(Net::single);
    Ok(singles.map(|ip| SocketAddr::new(ip, 53)).collect())
}

/// Postgres if `PGHOST` is set, else memory (one replica only).
fn store() -> Result<Store> {
    Ok(match Pg::from_env()? {
        Some(pg) => {
            println!("state in postgres");
            Store::Postgres(Box::new(pg))
        }
        None => {
            println!("no PGHOST: state in memory, so run one replica only");
            Store::memory()
        }
    })
}

/// Builds the zones afresh; on a bad read, keeps serving the last.
async fn rebuild(leader: &Leader, source: &Source) -> Vec<String> {
    let said = match source.read().await {
        Ok(said) => said,
        Err(e) => {
            eprintln!("reading xdebbied's answers: {e:#}; serving the zones as they were");
            return Vec::new();
        }
    };
    leader.set_boxes(zones::boxes(&leader.declared, &said));
    let built = zones::build(&leader.declared, &said);
    leader.rebuilt(built, now()).await.unwrap_or_else(|e| {
        eprintln!("the store: {e:#}; serving the zones as they were");
        Vec::new()
    })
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
    let secondaries: Vec<Net> = env_list("ZONELEADER_SECONDARIES")?;
    let targets = notify_targets(&secondaries)?;
    let leader = Leader::new(declared, secondaries, targets, keys()?, store()?);
    let leader = Arc::new(leader);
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
        notify::tell_all(&changed, &leader.notify_targets()).await;
    }
}
