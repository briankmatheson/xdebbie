// SPDX-License-Identifier: GPL-3.0-or-later
//! `zoneleader follow`: one box's copy of the mesh's zones, and its DNS.
//!
//! Every box runs one, so no box is special: any of them can go away and
//! the others still answer. Each keeps a copy of every zone the leader
//! holds (copy.rs), checks the leader's SOA every 15 seconds and at once on
//! a NOTIFY, and fetches the whole zone when the serial moved. The copies
//! are kept on disk: a box that starts while the leader is away (the
//! leader runs in a cluster whose nodes resolve through the boxes) answers
//! from its last copy. Questions about other names go on to the box's own
//! resolvers (forward.rs). Settings: settings.rs. The box's own resolver
//! is pointed at the follower by `zoneleader resolver on` (resolver.rs).

mod copy;
mod fetch;
mod forward;
mod listen;
mod lookup;
mod resolver;
mod settings;

#[cfg(test)]
mod tests;

use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::Result;
use hickory_proto::rr::Name;
use tokio::sync::Notify;

pub use resolver::resolver;
pub use settings::Settings;

const EVERY: Duration = Duration::from_secs(15);

pub struct Follower {
    pub settings: Settings,
    pub copies: RwLock<lookup::Copies>,
    /// Woken by a NOTIFY: check the leader now.
    pub poke: Notify,
}

impl Follower {
    fn held_serial(&self, origin: &Name) -> Option<u32> {
        let copies = self.copies.read().unwrap_or_else(|e| e.into_inner());
        copies.get(origin).map(|c| c.serial)
    }

    fn put(&self, copy: copy::Copy) {
        let mut copies = self.copies.write().unwrap_or_else(|e| e.into_inner());
        copies.insert(copy.origin.clone(), copy);
    }

    /// Reads the copies kept on disk, so this box answers before the
    /// leader is reached (or if it never is).
    fn load_saved(&self) {
        for origin in &self.settings.zones {
            match copy::load(&self.settings.dir, origin) {
                Ok(Some(c)) => {
                    println!("{origin}: serial {} from disk", c.serial);
                    self.put(c);
                }
                Ok(None) => println!("{origin}: no copy on disk yet"),
                Err(e) => eprintln!("{origin}: the copy on disk: {e:#}"),
            }
        }
    }
}

/// Brings one zone up to the leader's serial; true if it changed.
async fn refresh(f: &Follower, origin: &Name) -> Result<bool> {
    let mut last = anyhow::anyhow!("no leader");
    for leader in &f.settings.leaders {
        let serial = match fetch::serial(*leader, origin).await {
            Ok(serial) => serial,
            Err(e) => {
                last = e.context(format!("{leader}"));
                continue;
            }
        };
        if f.held_serial(origin) == Some(serial) {
            return Ok(false);
        }
        let new = copy::Copy::from_wire(origin, fetch::transfer(*leader, origin).await?)?;
        copy::save(&f.settings.dir, &new)?;
        println!("{origin}: serial {} from {leader}", new.serial);
        f.put(new);
        return Ok(true);
    }
    Err(last)
}

/// [`refresh`] for every zone; a zone that fails keeps its last copy.
async fn refresh_all(f: &Follower) {
    for origin in &f.settings.zones {
        if let Err(e) = refresh(f, origin).await {
            eprintln!("{origin}: {e:#}; answering from the last copy");
        }
    }
}

pub async fn follow(settings: Settings) -> Result<()> {
    std::fs::create_dir_all(&settings.dir)?;
    let f = Arc::new(Follower {
        settings,
        copies: RwLock::default(),
        poke: Notify::new(),
    });
    f.load_saved();
    listen::start(&f).await?;
    println!("forwarding the rest to {:?}", f.settings.upstreams);
    loop {
        refresh_all(&f).await;
        tokio::select! {
            _ = tokio::time::sleep(EVERY) => {}
            _ = f.poke.notified() => {}
            _ = tokio::signal::ctrl_c() => return Ok(()),
        }
    }
}
