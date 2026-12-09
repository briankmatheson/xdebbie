// SPDX-License-Identifier: GPL-3.0-or-later
//! `zoneleader follow`'s settings, from the environment (on a box, the
//! unit reads them from `/etc/xdebbie/zoneleader-follow.env`):
//!
//! - `ZONELEADER_LEADER`: the leader, `ADDR` or `ADDR:PORT`, several
//!   comma-separated (each tried in turn).
//! - `ZONELEADER_ZONES`: the zones to copy, comma-separated.
//! - `ZONELEADER_LISTEN`: where to answer, `ADDR:PORT`, comma-separated
//!   (on a box: its bridge address, port 53).
//! - `ZONELEADER_DIR`: where the copies are kept (default
//!   `/var/lib/zoneleader`).
//! - `ZONELEADER_UPSTREAM`: where other questions go, `ADDR` or
//!   `ADDR:PORT` (default: the box's own resolvers, from resolv.conf;
//!   loopback left out).
//! - `ZONELEADER_CLIENTS`: who may ask, addresses or `ADDR/BITS` (default:
//!   the private networks and loopback). Anyone else is REFUSED.
//! - `ZONELEADER_RESOLVER`: `off` leaves this box's own resolver alone
//!   (default: `zoneleader resolver on` points it at the follower;
//!   resolver.rs).

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use hickory_proto::rr::Name;

use crate::nets::Net;

/// Where the box's resolvers are listed. With systemd-resolved,
/// /etc/resolv.conf names only its stub on loopback; the first file lists
/// the servers the stub itself asks.
const RESOLV_FILES: [&str; 2] = ["/run/systemd/resolve/resolv.conf", "/etc/resolv.conf"];

const PRIVATE: &str = "10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,127.0.0.0/8,fc00::/7,::1";

pub struct Settings {
    pub leaders: Vec<SocketAddr>,
    pub zones: Vec<Name>,
    pub listen: Vec<SocketAddr>,
    pub dir: PathBuf,
    pub upstreams: Vec<SocketAddr>,
    pub clients: Vec<Net>,
}

pub fn items(text: &str) -> impl Iterator<Item = &str> {
    text.split(',').map(str::trim).filter(|s| !s.is_empty())
}

/// `ADDR:PORT`, or `ADDR` on port 53.
pub fn address(text: &str) -> Result<SocketAddr> {
    if let Ok(a) = text.parse() {
        return Ok(a);
    }
    let ip: IpAddr = text
        .parse()
        .with_context(|| format!("not an address: {text}"))?;
    Ok(SocketAddr::new(ip, 53))
}

pub fn zone(text: &str) -> Result<Name> {
    let name = Name::from_ascii(format!("{}.", text.trim_end_matches('.')))?;
    Ok(name.to_lowercase())
}

/// resolv.conf's `nameserver` lines, loopback left out (a stub there may
/// be asking us).
pub fn from_resolv_conf(text: &str) -> Vec<SocketAddr> {
    let lines = text.lines().map(|l| l.split('#').next().unwrap_or(""));
    let servers = lines.filter_map(|l| {
        l.trim()
            .strip_prefix("nameserver")?
            .trim()
            .parse::<IpAddr>()
            .ok()
    });
    servers
        .filter(|ip| !ip.is_loopback())
        .map(|ip| SocketAddr::new(ip, 53))
        .collect()
}

fn var(key: &str) -> String {
    std::env::var(key).unwrap_or_default()
}

/// The first resolv.conf in [`RESOLV_FILES`] that names a usable server.
fn box_resolvers() -> Vec<SocketAddr> {
    let texts = RESOLV_FILES
        .iter()
        .filter_map(|f| std::fs::read_to_string(f).ok());
    let found = texts.map(|t| from_resolv_conf(&t)).find(|s| !s.is_empty());
    found.unwrap_or_default()
}

fn upstreams(listen: &[SocketAddr]) -> Result<Vec<SocketAddr>> {
    let set = var("ZONELEADER_UPSTREAM");
    let all = if set.is_empty() {
        box_resolvers()
    } else {
        items(&set).map(address).collect::<Result<_>>()?
    };
    // never forward to ourselves
    Ok(all.into_iter().filter(|u| !listen.contains(u)).collect())
}

impl Settings {
    pub fn from_env() -> Result<Settings> {
        let listen: Vec<SocketAddr> = items(&var("ZONELEADER_LISTEN"))
            .map(address)
            .collect::<Result<_>>()?;
        let clients = var("ZONELEADER_CLIENTS");
        let clients = if clients.is_empty() {
            PRIVATE.to_string()
        } else {
            clients
        };
        let settings = Settings {
            leaders: items(&var("ZONELEADER_LEADER"))
                .map(address)
                .collect::<Result<_>>()?,
            zones: items(&var("ZONELEADER_ZONES"))
                .map(zone)
                .collect::<Result<_>>()?,
            upstreams: upstreams(&listen)?,
            dir: PathBuf::from(
                std::env::var("ZONELEADER_DIR").unwrap_or_else(|_| "/var/lib/zoneleader".into()),
            ),
            clients: items(&clients)
                .map(|n| n.parse().map_err(anyhow::Error::msg))
                .collect::<Result<_>>()?,
            listen,
        };
        settings.check()?;
        Ok(settings)
    }

    fn check(&self) -> Result<()> {
        for (empty, key) in [
            (self.leaders.is_empty(), "ZONELEADER_LEADER"),
            (self.zones.is_empty(), "ZONELEADER_ZONES"),
            (self.listen.is_empty(), "ZONELEADER_LISTEN"),
        ] {
            if empty {
                bail!("{key} is not set");
            }
        }
        Ok(())
    }
}
