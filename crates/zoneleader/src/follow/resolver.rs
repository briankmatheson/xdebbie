// SPDX-License-Identifier: GPL-3.0-or-later
//! `zoneleader resolver on|off`: point this box's own resolver at its
//! follower, so the box itself (ssh, git, apt, xdebbied) gets the mesh's
//! answers, not whatever the LAN's resolver says about those names (a
//! public wildcard, say, that sends them to the router).
//!
//! zoneleader-follow.service runs `on` each time it starts; the package
//! runs `off` when it is removed. `ZONELEADER_RESOLVER=off` in the env file
//! leaves the box's resolver alone.
//!
//! | the box uses | `on` does |
//! |---|---|
//! | systemd-resolved | writes [`RESOLVED_DROPIN`]: the follower's address for the zones only (`Domains=~ZONE`) |
//! | NetworkManager | adds the follower's address to the DNS of the default route's connection, before the DHCP servers |
//! | neither | says what to put in resolv.conf; changes nothing |
//!
//! No loop: the follower never forwards to its own address (settings.rs).

use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use hickory_proto::rr::Name;

use super::settings::{address, items, zone};

pub const RESOLVED_DROPIN: &str = "/etc/systemd/resolved.conf.d/zoneleader-follow.conf";

/// What the box resolves with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    Resolved,
    /// NetworkManager, with the default route's device and its connection.
    NetworkManager {
        device: String,
        connection: String,
    },
    Neither,
}

/// The follower's addresses a resolver can be given: port 53, not
/// "any". (resolved takes other ports, NetworkManager does not; keep one
/// rule.)
pub fn usable(listen: &[SocketAddr]) -> Vec<SocketAddr> {
    listen
        .iter()
        .filter(|a| a.port() == 53 && !a.ip().is_unspecified())
        .copied()
        .collect()
}

/// The systemd-resolved drop-in.
pub fn resolved_dropin(addrs: &[SocketAddr], zones: &[Name]) -> String {
    let dns: Vec<String> = addrs.iter().map(|a| a.ip().to_string()).collect();
    let domains: Vec<String> = zones
        .iter()
        .map(|z| format!("~{}", z.to_string().trim_end_matches('.')))
        .collect();
    format!(
        "# Written by `zoneleader resolver on` (zoneleader-follow.service): the\n\
         # mesh's zones are asked of this box's follower. `zoneleader resolver off`\n\
         # removes this file.\n\
         [Resolve]\nDNS={}\nDomains={}\n",
        dns.join(" "),
        domains.join(" ")
    )
}

/// The device of `ip -4 route show default`'s first route.
pub fn default_device(ip_route: &str) -> Option<String> {
    let words: Vec<&str> = ip_route.lines().next()?.split_whitespace().collect();
    let at = words.iter().position(|w| *w == "dev")?;
    words.get(at + 1).map(|d| d.to_string())
}

/// `nmcli -g ipv4.dns connection show CONN`: comma- or space-separated.
pub fn nm_dns(text: &str) -> Vec<String> {
    text.split([',', ' ', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// The `nmcli connection modify` arguments for `on` (add what is missing)
/// or `off` (remove what is there); empty: nothing to change.
pub fn nm_changes(have: &[String], addrs: &[SocketAddr], on: bool) -> Vec<String> {
    let mut args = vec![];
    for a in addrs.iter().filter(|a| a.is_ipv4()) {
        let ip = a.ip().to_string();
        if have.contains(&ip) != on {
            args.push(if on { "+ipv4.dns" } else { "-ipv4.dns" }.to_string());
            args.push(ip);
        }
    }
    args
}

fn run(cmd: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .with_context(|| format!("running {cmd}"))?;
    if !out.status.success() {
        bail!(
            "{cmd} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn active(unit: &str) -> bool {
    run("systemctl", &["is-active", "--quiet", unit]).is_ok()
}

fn detect() -> Result<Backend> {
    if active("systemd-resolved") {
        return Ok(Backend::Resolved);
    }
    if !active("NetworkManager") {
        return Ok(Backend::Neither);
    }
    let route = run("ip", &["-4", "route", "show", "default"])?;
    let device = default_device(&route).context("no default route")?;
    let connection = run(
        "nmcli",
        &["-g", "GENERAL.CONNECTION", "device", "show", &device],
    )?
    .trim()
    .to_string();
    if connection.is_empty() {
        bail!("NetworkManager does not manage {device}");
    }
    Ok(Backend::NetworkManager { device, connection })
}

fn resolved(addrs: &[SocketAddr], zones: &[Name], on: bool) -> Result<()> {
    let path = Path::new(RESOLVED_DROPIN);
    let want = on.then(|| resolved_dropin(addrs, zones));
    let have = std::fs::read_to_string(path).ok();
    if want == have {
        return Ok(());
    }
    match &want {
        Some(text) => {
            std::fs::create_dir_all(path.parent().unwrap_or(Path::new("/")))?;
            std::fs::write(path, text)?;
        }
        None => std::fs::remove_file(path)?,
    }
    run("systemctl", &["reload-or-restart", "systemd-resolved"])?;
    println!(
        "resolver: systemd-resolved {}",
        if on {
            "asks the follower for the zones"
        } else {
            "no longer asks the follower"
        }
    );
    Ok(())
}

fn network_manager(device: &str, connection: &str, addrs: &[SocketAddr], on: bool) -> Result<()> {
    let have = nm_dns(&run(
        "nmcli",
        &["-g", "ipv4.dns", "connection", "show", connection],
    )?);
    let changes = nm_changes(&have, addrs, on);
    if changes.is_empty() {
        return Ok(());
    }
    let mut args = vec!["connection", "modify", connection];
    args.extend(changes.iter().map(String::as_str));
    run("nmcli", &args)?;
    run("nmcli", &["device", "reapply", device])?;
    println!(
        "resolver: NetworkManager connection {connection}: {}",
        changes.join(" ")
    );
    Ok(())
}

/// `zoneleader resolver on|off`, from the follower's own settings.
pub fn resolver(on: bool) -> Result<()> {
    if on && std::env::var("ZONELEADER_RESOLVER").is_ok_and(|v| v == "off") {
        println!("resolver: ZONELEADER_RESOLVER=off; this box's resolver is left alone");
        return Ok(());
    }
    let listen: Vec<SocketAddr> = items(&std::env::var("ZONELEADER_LISTEN").unwrap_or_default())
        .map(address)
        .collect::<Result<_>>()?;
    let zones: Vec<Name> = items(&std::env::var("ZONELEADER_ZONES").unwrap_or_default())
        .map(zone)
        .collect::<Result<_>>()?;
    let addrs = usable(&listen);
    if addrs.is_empty() || zones.is_empty() {
        bail!("ZONELEADER_LISTEN (on port 53) and ZONELEADER_ZONES are needed");
    }
    match detect()? {
        Backend::Resolved => resolved(&addrs, &zones, on),
        Backend::NetworkManager { device, connection } => {
            network_manager(&device, &connection, &addrs, on)
        }
        Backend::Neither => {
            if on {
                let first: Vec<String> = addrs
                    .iter()
                    .map(|a| format!("nameserver {}", a.ip()))
                    .collect();
                println!(
                    "resolver: neither systemd-resolved nor NetworkManager runs here; put {} first in /etc/resolv.conf",
                    first.join(", ")
                );
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn z(s: &str) -> Name {
        zone(s).unwrap()
    }

    #[test]
    fn only_port_53_and_real_addresses_are_given_to_a_resolver() {
        let got = usable(&[a("10.23.0.1:53"), a("0.0.0.0:53"), a("10.23.0.1:5353")]);
        assert_eq!(got, vec![a("10.23.0.1:53")]);
    }

    #[test]
    fn resolved_asks_the_follower_for_the_zones_only() {
        let text = resolved_dropin(
            &[a("10.23.0.1:53")],
            &[z("mesh.example.org"), z("23.10.in-addr.arpa")],
        );
        assert!(
            text.contains(
                "[Resolve]\nDNS=10.23.0.1\nDomains=~mesh.example.org ~23.10.in-addr.arpa\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn the_default_routes_device() {
        let route = "default via 192.0.2.1 dev eno1 proto dhcp src 192.0.2.25 metric 100\n";
        assert_eq!(default_device(route).as_deref(), Some("eno1"));
        assert_eq!(default_device(""), None);
    }

    #[test]
    fn network_manager_gets_the_address_once_and_loses_it_on_off() {
        let addrs = [a("10.23.0.1:53")];
        assert_eq!(
            nm_changes(&[], &addrs, true),
            vec!["+ipv4.dns", "10.23.0.1"]
        );
        let have = nm_dns("10.23.0.1,192.0.2.1");
        assert!(nm_changes(&have, &addrs, true).is_empty(), "already there");
        assert_eq!(
            nm_changes(&have, &addrs, false),
            vec!["-ipv4.dns", "10.23.0.1"]
        );
        assert!(
            nm_changes(&[], &addrs, false).is_empty(),
            "nothing to remove"
        );
    }
}
