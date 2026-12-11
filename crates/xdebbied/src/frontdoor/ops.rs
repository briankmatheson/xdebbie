// SPDX-License-Identifier: GPL-3.0-or-later
//! Everything the front door does to the box goes through [`DoorOps`], so
//! the manager can be tested against [`FakeOps`]. The real implementation
//! runs `ip`, `systemctl` and `sysctl` and sends gratuitous ARP itself.

use std::net::Ipv4Addr;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

pub trait DoorOps: Send + Sync {
    fn link_exists(&self, name: &str) -> bool;
    /// A macvlan `name` on `parent` with `mac`, up.
    fn add_vmac(&self, parent: &str, name: &str, mac: [u8; 6]) -> Result<()>;
    fn del_link(&self, name: &str) -> Result<()>;
    /// IPv4 addresses on `dev` with their prefix lengths.
    fn addrs(&self, dev: &str) -> Vec<(Ipv4Addr, u8)>;
    fn addr_add(&self, dev: &str, addr: Ipv4Addr, prefix: u8) -> Result<()>;
    fn addr_del(&self, dev: &str, addr: Ipv4Addr, prefix: u8) -> Result<()>;
    /// `/proc/sys/net/ipv4/conf/DEV/KEY = value`.
    fn sysctl(&self, dev: &str, key: &str, value: &str) -> Result<()>;
    /// Write `content` (mode `mode`) unless the file already holds it.
    /// `Ok(true)` when it was written.
    fn write_if_changed(&self, path: &Path, content: &str, mode: u32) -> Result<bool>;
    fn read(&self, path: &Path) -> Option<String>;
    /// Create `path` or set its mtime to now.
    fn touch(&self, path: &Path) -> Result<()>;
    fn reload_keepalived(&self) -> Result<()>;
    /// Let the other boxes' VRRP adverts in on `dev` (ufw).
    fn allow_vrrp(&self, dev: &str) -> Result<()>;
    /// Replace nft table `ip table` with `ruleset` in one transaction.
    fn nft_replace(&self, table: &str, ruleset: &str) -> Result<()>;
    /// Remove nft table `ip table` if it is there.
    fn nft_delete(&self, table: &str) -> Result<()>;
    /// Marked replies ([`super::forward`]) go via `via` on `dev`, or by
    /// the main table when `None`. Adds the fwmark rule once.
    fn reply_route(&self, via: Option<Ipv4Addr>, dev: &str) -> Result<()>;
    /// Insert an iptables FORWARD rule (ufw's and libvirt's chain) first,
    /// unless it is there.
    fn forward_accept(&self, rule: &[String]) -> Result<()>;
    /// Two gratuitous ARP replies for `addr` from `mac` out of `dev`.
    fn garp(&self, dev: &str, mac: [u8; 6], addr: Ipv4Addr) -> Result<()>;
}

/// The box itself.
pub struct RealOps;

fn run(bin: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(bin)
        .args(args)
        .output()
        .with_context(|| format!("running {bin}"))?;
    if !out.status.success() {
        bail!(
            "{bin} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Empty a routing table. A table that was never filled does not exist,
/// and `ip` says so: that is already empty, not a failure.
fn flush_table(table: &str) -> Result<String> {
    match run("ip", &["route", "flush", "table", table]) {
        Err(e) if missing_table(&e.to_string()) => Ok(String::new()),
        r => r,
    }
}

fn missing_table(err: &str) -> bool {
    err.contains("FIB table does not exist")
}

/// [`run`] with `input` on stdin (`nft -f -`).
fn run_stdin(bin: &str, args: &[&str], input: &str) -> Result<String> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("running {bin}"))?;
    child
        .stdin
        .take()
        .context("stdin")?
        .write_all(input.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!(
            "{bin} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn mac_str(mac: [u8; 6]) -> String {
    mac.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

impl DoorOps for RealOps {
    fn link_exists(&self, name: &str) -> bool {
        Path::new("/sys/class/net").join(name).exists()
    }

    fn add_vmac(&self, parent: &str, name: &str, mac: [u8; 6]) -> Result<()> {
        let m = mac_str(mac);
        run(
            "ip",
            &[
                "link", "add", name, "link", parent, "address", &m, "type", "macvlan", "mode",
                "private",
            ],
        )?;
        run("ip", &["link", "set", name, "up"]).map(|_| ())
    }

    fn del_link(&self, name: &str) -> Result<()> {
        run("ip", &["link", "del", name]).map(|_| ())
    }

    fn addrs(&self, dev: &str) -> Vec<(Ipv4Addr, u8)> {
        let Ok(out) = run("ip", &["-j", "-4", "addr", "show", "dev", dev]) else {
            return vec![];
        };
        parse_addrs(&out)
    }

    fn addr_add(&self, dev: &str, addr: Ipv4Addr, prefix: u8) -> Result<()> {
        run(
            "ip",
            &["addr", "add", &format!("{addr}/{prefix}"), "dev", dev],
        )
        .map(|_| ())
    }

    fn addr_del(&self, dev: &str, addr: Ipv4Addr, prefix: u8) -> Result<()> {
        run(
            "ip",
            &["addr", "del", &format!("{addr}/{prefix}"), "dev", dev],
        )
        .map(|_| ())
    }

    fn sysctl(&self, dev: &str, key: &str, value: &str) -> Result<()> {
        let p = format!("/proc/sys/net/ipv4/conf/{dev}/{key}");
        std::fs::write(&p, value).with_context(|| format!("writing {p}"))
    }

    fn write_if_changed(&self, path: &Path, content: &str, mode: u32) -> Result<bool> {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::read_to_string(path).ok().as_deref() == Some(content) {
            return Ok(false);
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let tmp = path.with_extension("xdebbie-tmp");
        std::fs::write(&tmp, content).with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
        std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
        Ok(true)
    }

    fn read(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn touch(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        f.set_modified(std::time::SystemTime::now())?;
        Ok(())
    }

    fn reload_keepalived(&self) -> Result<()> {
        // reload-or-restart: starts it the first time, reloads after
        run("systemctl", &["reload-or-restart", "keepalived"]).map(|_| ())
    }

    fn allow_vrrp(&self, dev: &str) -> Result<()> {
        // ufw skips a rule it already has
        crate::bootstrap::firewall::ufw_run(&crate::bootstrap::firewall::frontdoor_vrrp_rule(dev))
            .map(|_| ())
    }

    fn nft_replace(&self, table: &str, ruleset: &str) -> Result<()> {
        // declaring the table first makes the delete safe when it is absent
        let all = format!("table ip {table} {{}}\ndelete table ip {table}\n{ruleset}");
        run_stdin("nft", &["-f", "-"], &all).map(|_| ())
    }

    fn nft_delete(&self, table: &str) -> Result<()> {
        let all = format!("table ip {table} {{}}\ndelete table ip {table}\n");
        run_stdin("nft", &["-f", "-"], &all).map(|_| ())
    }

    fn reply_route(&self, via: Option<Ipv4Addr>, dev: &str) -> Result<()> {
        use super::forward::{REPLY_MARK, ROUTE_TABLE};
        let (mark, table) = (format!("{REPLY_MARK:#x}"), ROUTE_TABLE.to_string());
        let rules = run("ip", &["rule", "show", "fwmark", &mark])?;
        if !rules.contains(&format!("lookup {table}")) {
            run(
                "ip",
                &[
                    "rule", "add", "fwmark", &mark, "lookup", &table, "priority", &table,
                ],
            )?;
        }
        match via {
            Some(v) => run(
                "ip",
                &[
                    "route",
                    "replace",
                    "default",
                    "via",
                    &v.to_string(),
                    "dev",
                    dev,
                    "table",
                    &table,
                ],
            ),
            None => flush_table(&table),
        }
        .map(|_| ())
    }

    fn forward_accept(&self, rule: &[String]) -> Result<()> {
        let args = |op: &str| {
            let mut a = vec![op.to_string(), "FORWARD".into()];
            a.extend(rule.iter().cloned());
            a
        };
        let check: Vec<String> = args("-C");
        let refs: Vec<&str> = check.iter().map(String::as_str).collect();
        if run("iptables", &refs).is_ok() {
            return Ok(());
        }
        let mut insert = args("-I");
        insert.insert(2, "1".into());
        let refs: Vec<&str> = insert.iter().map(String::as_str).collect();
        run("iptables", &refs).map(|_| ())
    }

    fn garp(&self, dev: &str, mac: [u8; 6], addr: Ipv4Addr) -> Result<()> {
        send_garp(dev, mac, addr)
    }
}

/// `ip -j -4 addr show` to (address, prefix) pairs.
pub fn parse_addrs(json: &str) -> Vec<(Ipv4Addr, u8)> {
    let v: serde_json::Value = serde_json::from_str(json).unwrap_or_default();
    let mut out = vec![];
    for link in v.as_array().into_iter().flatten() {
        for a in link["addr_info"].as_array().into_iter().flatten() {
            if let (Some(ip), Some(p)) = (a["local"].as_str(), a["prefixlen"].as_u64())
                && let Ok(ip) = ip.parse()
            {
                out.push((ip, p as u8));
            }
        }
    }
    out
}

/// An Ethernet ARP reply for `addr` at `mac`, sent to everyone: switches
/// learn the port, and neighbours update their caches.
pub fn garp_frame(mac: [u8; 6], addr: Ipv4Addr) -> [u8; 42] {
    let mut f = [0u8; 42];
    f[0..6].copy_from_slice(&[0xff; 6]);
    f[6..12].copy_from_slice(&mac);
    f[12..14].copy_from_slice(&[0x08, 0x06]); // ARP
    f[14..22].copy_from_slice(&[0, 1, 8, 0, 6, 4, 0, 2]); // Ethernet/IPv4, reply
    f[22..28].copy_from_slice(&mac);
    f[28..32].copy_from_slice(&addr.octets());
    f[32..38].copy_from_slice(&[0xff; 6]);
    f[38..42].copy_from_slice(&addr.octets());
    f
}

fn send_garp(dev: &str, mac: [u8; 6], addr: Ipv4Addr) -> Result<()> {
    let frame = garp_frame(mac, addr);
    let name = std::ffi::CString::new(dev)?;
    // SAFETY: plain libc calls on a socket we own and close; the address
    // struct is zeroed and filled before use.
    unsafe {
        let idx = libc::if_nametoindex(name.as_ptr());
        if idx == 0 {
            bail!("no interface {dev}");
        }
        let proto = (libc::ETH_P_ARP as u16).to_be();
        let fd = libc::socket(libc::AF_PACKET, libc::SOCK_RAW, i32::from(proto));
        if fd < 0 {
            bail!("raw socket: {}", std::io::Error::last_os_error());
        }
        let mut sll: libc::sockaddr_ll = std::mem::zeroed();
        sll.sll_family = libc::AF_PACKET as u16;
        sll.sll_protocol = proto;
        sll.sll_ifindex = idx as i32;
        sll.sll_halen = 6;
        sll.sll_addr[..6].copy_from_slice(&[0xff; 6]);
        let mut err = None;
        for _ in 0..2 {
            let n = libc::sendto(
                fd,
                frame.as_ptr().cast(),
                frame.len(),
                0,
                (&raw const sll).cast(),
                std::mem::size_of::<libc::sockaddr_ll>() as u32,
            );
            if n < 0 {
                err = Some(std::io::Error::last_os_error());
            }
        }
        libc::close(fd);
        if let Some(e) = err {
            bail!("sending gratuitous ARP on {dev}: {e}");
        }
    }
    Ok(())
}

/// In-memory stand-in for tests.
#[cfg(test)]
#[derive(Default)]
pub struct FakeOps {
    #[allow(clippy::type_complexity)]
    pub links: std::sync::Mutex<std::collections::BTreeMap<String, Vec<(Ipv4Addr, u8)>>>,
    pub files: std::sync::Mutex<std::collections::BTreeMap<std::path::PathBuf, String>>,
    pub reloads: std::sync::Mutex<usize>,
    pub vrrp_allowed: std::sync::Mutex<Vec<String>>,
    pub nft: std::sync::Mutex<std::collections::BTreeMap<String, String>>,
    pub routes: std::sync::Mutex<Vec<Option<Ipv4Addr>>>,
    pub accepts: std::sync::Mutex<Vec<String>>,
    pub garps: std::sync::Mutex<Vec<Ipv4Addr>>,
    pub sysctls: std::sync::Mutex<Vec<String>>,
}

#[cfg(test)]
impl DoorOps for FakeOps {
    fn link_exists(&self, name: &str) -> bool {
        self.links.lock().unwrap().contains_key(name)
    }
    fn add_vmac(&self, _parent: &str, name: &str, _mac: [u8; 6]) -> Result<()> {
        self.links.lock().unwrap().insert(name.into(), vec![]);
        Ok(())
    }
    fn del_link(&self, name: &str) -> Result<()> {
        self.links.lock().unwrap().remove(name);
        Ok(())
    }
    fn addrs(&self, dev: &str) -> Vec<(Ipv4Addr, u8)> {
        self.links
            .lock()
            .unwrap()
            .get(dev)
            .cloned()
            .unwrap_or_default()
    }
    fn addr_add(&self, dev: &str, addr: Ipv4Addr, prefix: u8) -> Result<()> {
        let mut l = self.links.lock().unwrap();
        let Some(a) = l.get_mut(dev) else {
            bail!("no link {dev}")
        };
        a.push((addr, prefix));
        Ok(())
    }
    fn addr_del(&self, dev: &str, addr: Ipv4Addr, prefix: u8) -> Result<()> {
        if let Some(a) = self.links.lock().unwrap().get_mut(dev) {
            a.retain(|x| *x != (addr, prefix));
        }
        Ok(())
    }
    fn sysctl(&self, dev: &str, key: &str, value: &str) -> Result<()> {
        self.sysctls
            .lock()
            .unwrap()
            .push(format!("{dev}/{key}={value}"));
        Ok(())
    }
    fn write_if_changed(&self, path: &Path, content: &str, _mode: u32) -> Result<bool> {
        let mut f = self.files.lock().unwrap();
        if f.get(path).map(String::as_str) == Some(content) {
            return Ok(false);
        }
        f.insert(path.into(), content.into());
        Ok(true)
    }
    fn read(&self, path: &Path) -> Option<String> {
        self.files.lock().unwrap().get(path).cloned()
    }
    fn touch(&self, path: &Path) -> Result<()> {
        self.files.lock().unwrap().entry(path.into()).or_default();
        Ok(())
    }
    fn reload_keepalived(&self) -> Result<()> {
        *self.reloads.lock().unwrap() += 1;
        Ok(())
    }
    fn allow_vrrp(&self, dev: &str) -> Result<()> {
        self.vrrp_allowed.lock().unwrap().push(dev.to_string());
        Ok(())
    }
    fn nft_replace(&self, table: &str, ruleset: &str) -> Result<()> {
        self.nft
            .lock()
            .unwrap()
            .insert(table.into(), ruleset.into());
        Ok(())
    }
    fn nft_delete(&self, table: &str) -> Result<()> {
        self.nft.lock().unwrap().remove(table);
        Ok(())
    }
    fn reply_route(&self, via: Option<Ipv4Addr>, _dev: &str) -> Result<()> {
        self.routes.lock().unwrap().push(via);
        Ok(())
    }
    fn forward_accept(&self, rule: &[String]) -> Result<()> {
        self.accepts.lock().unwrap().push(rule.join(" "));
        Ok(())
    }
    fn garp(&self, _dev: &str, _mac: [u8; 6], addr: Ipv4Addr) -> Result<()> {
        self.garps.lock().unwrap().push(addr);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_table_never_filled_is_already_empty() {
        let e = "ip route flush table 2323: Error: ipv4: FIB table does not exist.";
        assert!(super::missing_table(e));
        assert!(!super::missing_table(
            "ip route flush table 2323: Operation not permitted"
        ));
    }

    use super::*;

    #[test]
    fn a_garp_is_an_arp_reply_for_the_address_from_the_door_mac() {
        let mac = [0, 0, 0x5e, 0, 1, 23];
        let f = garp_frame(mac, Ipv4Addr::new(192, 0, 2, 50));
        assert_eq!(&f[0..6], &[0xff; 6]);
        assert_eq!(&f[6..12], &mac);
        assert_eq!(&f[12..14], &[8, 6]);
        assert_eq!(&f[20..22], &[0, 2], "opcode reply");
        assert_eq!(&f[28..32], &[192, 0, 2, 50]);
        assert_eq!(&f[38..42], &[192, 0, 2, 50], "target is the same address");
    }

    #[test]
    fn addresses_from_ip_json() {
        let j = r#"[{"ifname":"xdfd23","addr_info":[{"family":"inet","local":"192.0.2.50","prefixlen":24}]}]"#;
        assert_eq!(parse_addrs(j), vec![(Ipv4Addr::new(192, 0, 2, 50), 24)]);
        assert!(parse_addrs("").is_empty());
    }

    #[test]
    fn mac_strings() {
        assert_eq!(mac_str([0, 0, 0x5e, 0, 1, 23]), "00:00:5e:00:01:17");
    }
}
