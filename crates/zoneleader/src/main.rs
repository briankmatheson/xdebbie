// SPDX-License-Identifier: GPL-3.0-or-later
//! zoneleader: the one leader for a mesh's DNS zones. CoreDNS answers the
//! queries, as a secondary of each zone; this only builds the zones.
//!
//! Stage 1 (this): build the zones from files and write them out, to be
//! compared with the zones served today.
//!
//! ```text
//! zoneleader render DECLARED.json SAID_DIR OUT_DIR
//! ```
//!
//! SAID_DIR holds xdebbied's answers: vms.json, hosts.json, mesh.json and
//! network.json (a missing one counts as empty).

mod declared;
mod names;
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

fn said(dir: &Path) -> Result<xdebbie::Said> {
    Ok(xdebbie::Said {
        vms: read_json(dir, "vms.json")?,
        hosts: read_json(dir, "hosts.json")?,
        mesh: read_json(dir, "mesh.json")?,
        network: read_json(dir, "network.json")?,
    })
}

fn render(declared: &Path, said_dir: &Path, out: &Path) -> Result<()> {
    let d = declared::Declared::from_json(&std::fs::read_to_string(declared)?)?;
    let serial = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    std::fs::create_dir_all(out)?;
    for zone in zones::build(&d, &said(said_dir)?) {
        let path = out.join(format!("db.{}", zone.origin));
        std::fs::write(&path, zonefile::text(&d, &zone, serial))?;
        println!("{} ({} records)", path.display(), zone.records.len());
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [cmd, declared, said_dir, out] if cmd == "render" => {
            render(declared.as_ref(), said_dir.as_ref(), out.as_ref())
        }
        _ => bail!("usage: zoneleader render DECLARED.json SAID_DIR OUT_DIR"),
    }
}
