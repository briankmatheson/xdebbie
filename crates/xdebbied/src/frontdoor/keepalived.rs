// SPDX-License-Identifier: GPL-3.0-or-later
//! keepalived runs the VRRP election for the front door and nothing else.
//!
//! It holds no address (`virtual_ipaddress` is empty) and makes no
//! interface: xdebbied does both (mod.rs), because the address may come
//! from DHCP and must exist before anyone could write it into keepalived's
//! file. keepalived only tells this box whether it is the VRRP holder,
//! through the notify script, which writes the state to `state_file`.
//!
//! Every box writes the same instance, `state BACKUP` with `nopreempt`: the
//! first box up takes the door and keeps it until it fails, so a box that
//! comes back never takes it away again. `track_script` gives the door up
//! when xdebbied stops touching its alive file (dead or stuck daemon).

use std::fmt::Write as _;
use std::net::Ipv4Addr;
use std::path::Path;

use super::FrontdoorConfig;

/// The VRRP instance's name in keepalived's file and logs.
pub const INSTANCE: &str = "xdebbie_frontdoor";
/// How old the alive file may get before the check fails, in seconds.
pub const ALIVE_MAX_AGE_SECS: u64 = 10;

/// keepalived.conf for this box. Deterministic, so an unchanged file is
/// never rewritten (and keepalived never reloaded for nothing).
pub fn render(cfg: &FrontdoorConfig, unicast_src: Option<Ipv4Addr>) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "# Written by xdebbied from [frontdoor] in xdebbied.toml."
    );
    let _ = writeln!(
        s,
        "# Edits here are replaced; change xdebbied.toml instead."
    );
    let _ = writeln!(
        s,
        "global_defs {{\n    script_user root\n    enable_script_security\n}}\n"
    );
    let _ = writeln!(s, "vrrp_script xdebbied_alive {{");
    let _ = writeln!(s, "    script \"{}\"", cfg.check_script.display());
    let _ = writeln!(s, "    interval 2\n    fall 2\n    rise 2\n}}\n");
    let _ = writeln!(s, "vrrp_instance {INSTANCE} {{");
    let _ = writeln!(s, "    state BACKUP\n    nopreempt");
    let _ = writeln!(s, "    interface {}", cfg.interface);
    let _ = writeln!(s, "    virtual_router_id {}", cfg.vrid);
    let _ = writeln!(s, "    priority {}", cfg.priority);
    let _ = writeln!(s, "    advert_int {}", cfg.advert_secs);
    write_unicast(&mut s, cfg, unicast_src);
    let _ = writeln!(s, "    track_script {{\n        xdebbied_alive\n    }}");
    let _ = writeln!(s, "    notify \"{}\"", cfg.notify_script.display());
    let _ = writeln!(s, "}}");
    s
}

fn write_unicast(s: &mut String, cfg: &FrontdoorConfig, src: Option<Ipv4Addr>) {
    if cfg.unicast_peers.is_empty() {
        return; // multicast to 224.0.0.18 on the LAN
    }
    if let Some(src) = src {
        let _ = writeln!(s, "    unicast_src_ip {src}");
    }
    let _ = writeln!(s, "    unicast_peer {{");
    for p in &cfg.unicast_peers {
        let _ = writeln!(s, "        {p}");
    }
    let _ = writeln!(s, "    }}");
}

/// The notify script: keepalived runs it as `SCRIPT TYPE NAME STATE PRIO`;
/// it records STATE (MASTER, BACKUP, FAULT, STOP) for xdebbied.
pub fn notify_script(state_file: &Path) -> String {
    format!(
        "#!/bin/sh\n# Written by xdebbied ([frontdoor]): keepalived reports the VRRP state.\n\
         [ \"$2\" = \"{INSTANCE}\" ] || exit 0\n\
         mkdir -p \"$(dirname '{f}')\"\n\
         printf '%s\\n' \"$3\" > '{f}.tmp' && mv '{f}.tmp' '{f}'\n",
        f = state_file.display()
    )
}

/// The check script: succeeds while xdebbied touched its alive file in the
/// last [`ALIVE_MAX_AGE_SECS`] seconds.
pub fn check_script(alive_file: &Path) -> String {
    format!(
        "#!/bin/sh\n# Written by xdebbied ([frontdoor]): is xdebbied alive?\n\
         t=$(stat -c %Y '{f}' 2>/dev/null) || exit 1\n\
         [ $(( $(date +%s) - t )) -le {ALIVE_MAX_AGE_SECS} ]\n",
        f = alive_file.display()
    )
}

/// keepalived's view of this box, from the notify script's file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum VrrpState {
    /// This box holds the door.
    Master,
    Backup,
    Fault,
    /// keepalived stopped, or has not reported yet.
    Unknown,
}

impl VrrpState {
    pub fn parse(s: Option<&str>) -> Self {
        match s.map(str::trim) {
            Some("MASTER") => Self::Master,
            Some("BACKUP") => Self::Backup,
            Some("FAULT") => Self::Fault,
            _ => Self::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> FrontdoorConfig {
        toml::from_str("interface = \"eno1\"").unwrap()
    }

    #[test]
    fn every_box_starts_as_backup_without_preemption_or_addresses() {
        let r = render(&cfg(), None);
        assert!(r.contains("state BACKUP\n    nopreempt"), "{r}");
        assert!(r.contains("interface eno1"));
        assert!(r.contains("virtual_router_id 23"));
        assert!(
            !r.contains("virtual_ipaddress"),
            "xdebbied owns the address"
        );
        assert!(
            !r.contains("unicast_peer"),
            "multicast unless peers are named"
        );
        assert!(r.contains("track_script"));
        assert_eq!(r, render(&cfg(), None), "deterministic");
    }

    #[test]
    fn unicast_peers_are_listed_with_our_source() {
        let mut c = cfg();
        c.unicast_peers = vec!["192.0.2.11".parse().unwrap(), "192.0.2.12".parse().unwrap()];
        let r = render(&c, Some("192.0.2.10".parse().unwrap()));
        assert!(r.contains("unicast_src_ip 192.0.2.10"));
        assert!(
            r.contains("        192.0.2.11\n        192.0.2.12\n"),
            "{r}"
        );
    }

    #[test]
    fn states_from_the_notify_file() {
        assert_eq!(VrrpState::parse(Some("MASTER\n")), VrrpState::Master);
        assert_eq!(VrrpState::parse(Some("BACKUP")), VrrpState::Backup);
        assert_eq!(VrrpState::parse(Some("FAULT")), VrrpState::Fault);
        assert_eq!(VrrpState::parse(Some("STOP")), VrrpState::Unknown);
        assert_eq!(VrrpState::parse(None), VrrpState::Unknown);
    }

    #[test]
    fn scripts_name_their_files() {
        let n = notify_script(Path::new("/run/xdebbie/frontdoor.state"));
        assert!(n.contains("/run/xdebbie/frontdoor.state.tmp"));
        assert!(n.contains(INSTANCE));
        let c = check_script(Path::new("/run/xdebbie/frontdoor.alive"));
        assert!(c.contains("-le 10"));
    }
}
