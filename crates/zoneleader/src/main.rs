// SPDX-License-Identifier: GPL-3.0-or-later
//! zoneleader: the one leader for a mesh's DNS zones. CoreDNS answers the
//! queries, as a secondary of each zone; this builds the zones, and takes
//! signed updates for DNS-01 challenges (update.rs).
//!
//! ```text
//! zoneleader render DECLARED.json SAID_DIR OUT_DIR   write the zones as files
//! zoneleader serve DECLARED.json SOURCE              serve them to secondaries
//! zoneleader check ZONE                              is this replica serving it?
//! zoneleader follow                                  a box's copy of the zones, and its DNS
//! zoneleader resolver on|off                         point this box's resolver at it
//! ```
//!
//! `follow` runs on every box (follow/mod.rs; its settings in
//! follow/settings.rs).
//!
//! SAID_DIR holds xdebbied's answers: vms.json, hosts.json, mesh.json and
//! network.json (a missing one counts as empty). SOURCE is such a folder,
//! or xdebbied's address (`https://BOX:23443`, several comma-separated;
//! see source.rs). `serve`
//! reads it again every 5 seconds. Its settings are in the environment:
//!
//! - `ZONELEADER_LISTEN`: the address to answer on (default `0.0.0.0:53`).
//! - `ZONELEADER_SECONDARIES`: who may transfer the zones besides the boxes
//!   xdebbied lists (each box may, and is told of changes), comma-separated
//!   addresses or networks (`ADDR/BITS`).
//! - `ZONELEADER_NOTIFY`: where to send NOTIFY, comma-separated `ADDR:PORT`
//!   (default: each secondary on port 53).
//! - `ZONELEADER_KEYS`: a folder of TSIG keys that may sign updates (see
//!   keys.rs). Unset, every update is refused.
//! - `PGHOST` and the other libpq variables: the Postgres the replicas
//!   share (pg.rs). Unset, the state is in memory: one replica only.

mod answer;
mod challenges;
mod check;
mod declared;
mod follow;
mod held;
mod keys;
mod leader;
mod names;
mod nets;
mod notify;
mod pg;
mod records;
mod run;
mod serve;
mod source;
mod store;
mod tsig;
mod update;
mod xdebbie;
mod zonefile;
mod zones;

#[cfg(test)]
mod tests;

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde_json::Value;

fn read_json(dir: &Path, file: &str) -> Result<Value> {
    let path = dir.join(file);
    if !path.exists() {
        return Ok(Value::Null);
    }
    let text = std::fs::read_to_string(&path).with_context(|| path.display().to_string())?;
    serde_json::from_str(&text).with_context(|| path.display().to_string())
}

pub(crate) fn said(dir: &Path) -> Result<xdebbie::Said> {
    Ok(xdebbie::Said {
        vms: read_json(dir, "vms.json")?,
        hosts: read_json(dir, "hosts.json")?,
        mesh: read_json(dir, "mesh.json")?,
        network: read_json(dir, "network.json")?,
    })
}

fn read_declared(path: &Path) -> Result<declared::Declared> {
    let text = std::fs::read_to_string(path).with_context(|| path.display().to_string())?;
    declared::Declared::from_json(&text)
}

pub(crate) fn now() -> u32 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    u32::try_from(secs).unwrap_or(u32::MAX)
}

fn render(declared: &Path, said_dir: &Path, out: &Path) -> Result<()> {
    let d = read_declared(declared)?;
    let serial = now();
    std::fs::create_dir_all(out)?;
    for zone in zones::build(&d, &said(said_dir)?) {
        let path = out.join(format!("db.{}", zone.origin));
        std::fs::write(&path, zonefile::text(&d, &zone, serial))?;
        println!("{} ({} records)", path.display(), zone.records.len());
    }
    Ok(())
}

const USAGE: &str = "usage: zoneleader render DECLARED.json SAID_DIR OUT_DIR \
    | serve DECLARED.json SOURCE | check ZONE | follow | resolver on|off";

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [cmd, declared, said_dir, out] if cmd == "render" => {
            render(declared.as_ref(), said_dir.as_ref(), out.as_ref())
        }
        [cmd, declared, said_dir] if cmd == "serve" => {
            run::serve(
                read_declared(declared.as_ref())?,
                source::Source::from_arg(said_dir)?,
            )
            .await
        }
        [cmd, zone] if cmd == "check" => check::check(zone).await,
        [cmd] if cmd == "follow" => follow::follow(follow::Settings::from_env()?).await,
        [cmd, on] if cmd == "resolver" && (on == "on" || on == "off") => {
            follow::resolver(on == "on")
        }
        _ => bail!(USAGE),
    }
}
