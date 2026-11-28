// SPDX-License-Identifier: GPL-3.0-or-later
//! The storage gate: nothing about storage addressing is switched on (no
//! storage address allocated or announced, no DHCP answer on the storage
//! bridge, no `ABE_LISTEN` change, no storage DNS) until the kernel really
//! has a blackhole route covering `[network] storage_cidr`.
//!
//! The route is what keeps 10.24 traffic from leaking to the default route
//! (the LAN, the internet) when a storage bridge or a mesh route is missing
//! (docs/network/routes-and-firewall.md, "Blackhole routes for the mesh
//! networks"). `[mesh] blackholes` asks for it, but asking is not having:
//! the gate reads the live route table (`ip -j -4 route show type
//! blackhole`), never the configuration. Any blackhole route that covers the
//! whole storage network counts, whatever its metric and whoever made it.
//!
//! While the route is missing the gate is closed: it logs at ERROR (on the
//! first check, on every change, and every ten minutes while it stays
//! closed), shows why in `GET /v1/network` (`storage`), and checks again on
//! every tick. It opens once the route is there, and closes again if it
//! goes.

use std::net::Ipv4Addr;
use std::sync::{LazyLock, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{error, info};

use crate::dhcp::model::Cidr;

/// How often a closed gate repeats its ERROR line.
const REPEAT_ERROR_SECS: i64 = 600;

/// What `GET /v1/network` shows under `storage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateStatus {
    /// `[network] storage_cidr`.
    pub cidr: String,
    /// True only while a blackhole route covering `cidr` is installed.
    pub enabled: bool,
    /// Last check, unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<i64>,
    /// Why the gate is closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Default)]
struct State {
    status: Option<GateStatus>,
    last_error_log: Option<i64>,
}

static STATE: LazyLock<RwLock<State>> = LazyLock::new(|| RwLock::new(State::default()));

/// Is storage addressing allowed right now? False until the first check
/// has seen the route.
#[allow(dead_code)] // read by the storage DNS / allocation follow-up (specs/abe-storage-addr.md)
pub fn enabled() -> bool {
    STATE
        .read()
        .unwrap()
        .status
        .as_ref()
        .is_some_and(|s| s.enabled)
}

/// The gate's state, once it has been checked.
pub fn status() -> Option<GateStatus> {
    STATE.read().unwrap().status.clone()
}

/// Every IPv4 blackhole route in `ip -j -4 route show type blackhole`
/// output, at any metric, as (network, prefix). A host route prints its
/// `dst` without `/32`; `default` is 0.0.0.0/0.
pub fn parse_blackholes(json: &str) -> Result<Vec<(Ipv4Addr, u8)>> {
    let arr: Vec<Value> = serde_json::from_str(json)
        .context("parsing `ip -j -4 route show type blackhole` output")?;
    Ok(arr
        .iter()
        .filter_map(|v| v.get("dst").and_then(Value::as_str))
        .filter_map(|d| {
            if d == "default" {
                return Some((Ipv4Addr::UNSPECIFIED, 0));
            }
            let (ip, p) = d.split_once('/').unwrap_or((d, "32"));
            let ip: Ipv4Addr = ip.parse().ok()?;
            let p: u8 = p.parse().ok().filter(|p| *p <= 32)?;
            Some((ip, p))
        })
        .collect())
}

/// Does one of `blackholes` cover all of `cidr`? It must be as wide or
/// wider and contain its network: a /8 covers a /16, a /24 inside it does
/// not.
pub fn covered(cidr: Cidr, blackholes: &[(Ipv4Addr, u8)]) -> bool {
    blackholes.iter().any(|&(net, prefix)| {
        if prefix > cidr.prefix {
            return false;
        }
        let mask = if prefix == 0 {
            0
        } else {
            u32::MAX << (32 - u32::from(prefix))
        };
        u32::from(cidr.network) & mask == u32::from(net) & mask
    })
}

/// One check: the route table read (or why it could not be) -> open, or
/// closed and why. A table that cannot be read keeps the gate closed.
pub fn evaluate(cidr: Cidr, table: Result<String>) -> std::result::Result<(), String> {
    let json = table.map_err(|e| {
        format!("cannot read the blackhole routes, so storage addressing stays off: {e:#}")
    })?;
    let routes = parse_blackholes(&json).map_err(|e| format!("{e:#}"))?;
    if covered(cidr, &routes) {
        Ok(())
    } else {
        Err(format!(
            "no blackhole route covers storage_cidr {cidr}, so storage addressing stays off \
             (want e.g. `ip route add blackhole {cidr}`; [mesh] blackholes adds it)"
        ))
    }
}

/// Record one check's outcome at `now` (unix seconds); logs as the module
/// doc says.
fn record(cidr: Cidr, outcome: std::result::Result<(), String>, now: i64) {
    let mut st = STATE.write().unwrap();
    let was = st.status.as_ref().map(|s| s.enabled);
    match &outcome {
        Ok(()) => {
            if was != Some(true) {
                info!(%cidr, "storage gate open: a blackhole route covers the storage network");
            }
            st.last_error_log = None;
        }
        Err(e) => {
            let repeat = st
                .last_error_log
                .is_none_or(|t| now - t >= REPEAT_ERROR_SECS);
            if was != Some(false) || repeat {
                error!(%cidr, "storage gate closed: {e}");
                st.last_error_log = Some(now);
            }
        }
    }
    st.status = Some(GateStatus {
        cidr: cidr.to_string(),
        enabled: outcome.is_ok(),
        checked: Some(now),
        error: outcome.err(),
    });
}

async fn read_table() -> Result<String> {
    let out = tokio::process::Command::new("ip")
        .args(["-j", "-4", "route", "show", "type", "blackhole"])
        .output()
        .await
        .context("running `ip -j -4 route show type blackhole`")?;
    if !out.status.success() {
        anyhow::bail!(
            "`ip -j -4 route show type blackhole`: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Check now, then every `every`, forever.
pub async fn run(cidr: Cidr, every: Duration) {
    loop {
        let now = chrono::Utc::now().timestamp();
        record(cidr, evaluate(cidr, read_table().await), now);
        tokio::time::sleep(every).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(s: &str) -> Cidr {
        s.parse().unwrap()
    }

    const ABSENT: &str = r#"[{"type":"blackhole","dst":"10.22.0.0/16","metric":4278190080,"flags":[]},
        {"type":"blackhole","dst":"10.23.0.0/16","metric":4278190080,"flags":[]}]"#;
    const PRESENT: &str = r#"[{"type":"blackhole","dst":"10.23.0.0/16","metric":4278190080,"flags":[]},
        {"type":"blackhole","dst":"10.24.0.0/16","metric":4278190080,"flags":[]}]"#;

    #[test]
    fn parses_every_blackhole_at_any_metric() {
        let r = parse_blackholes(
            r#"[{"dst":"10.24.0.0/16","metric":7},{"dst":"192.0.2.1"},{"dst":"default"},{"dst":"bad/99"}]"#,
        )
        .unwrap();
        assert_eq!(
            r,
            vec![
                (Ipv4Addr::new(10, 24, 0, 0), 16),
                (Ipv4Addr::new(192, 0, 2, 1), 32),
                (Ipv4Addr::UNSPECIFIED, 0),
            ]
        );
        assert!(parse_blackholes("not json").is_err());
        assert_eq!(parse_blackholes("[]").unwrap(), vec![]);
    }

    #[test]
    fn only_a_route_over_the_whole_network_counts() {
        let s = c("10.24.0.0/16");
        assert!(covered(s, &[(Ipv4Addr::new(10, 24, 0, 0), 16)]));
        assert!(covered(s, &[(Ipv4Addr::new(10, 0, 0, 0), 8)]), "wider");
        assert!(covered(s, &[(Ipv4Addr::UNSPECIFIED, 0)]), "default");
        assert!(
            !covered(s, &[(Ipv4Addr::new(10, 24, 5, 0), 24)]),
            "a /24 inside leaves the rest open"
        );
        assert!(
            !covered(s, &[(Ipv4Addr::new(10, 23, 0, 0), 16)]),
            "a neighbour"
        );
        assert!(!covered(s, &[]));
    }

    #[test]
    fn route_present_opens_absent_or_unreadable_stays_closed() {
        let s = c("10.24.0.0/16");
        assert_eq!(evaluate(s, Ok(PRESENT.into())), Ok(()));
        let e = evaluate(s, Ok(ABSENT.into())).unwrap_err();
        assert!(
            e.contains("no blackhole route covers storage_cidr 10.24.0.0/16"),
            "{e}"
        );
        let e = evaluate(s, Err(anyhow::anyhow!("ip: not found"))).unwrap_err();
        assert!(
            e.contains("cannot read the blackhole routes") && e.contains("ip: not found"),
            "{e}"
        );
        assert!(evaluate(s, Ok("garbage".into())).is_err());
    }

    #[test]
    fn the_gate_follows_the_route_as_it_comes_and_goes() {
        // the only test that touches the process-wide state
        let s = c("10.24.0.0/16");
        assert!(!enabled(), "closed before the first check");
        record(s, evaluate(s, Ok(ABSENT.into())), 100);
        assert!(!enabled());
        let st = status().unwrap();
        assert_eq!(st.cidr, "10.24.0.0/16");
        assert_eq!(st.checked, Some(100));
        assert!(st.error.unwrap().contains("no blackhole route"));
        record(s, evaluate(s, Ok(PRESENT.into())), 130);
        assert!(enabled());
        assert_eq!(status().unwrap().error, None);
        record(s, evaluate(s, Ok(ABSENT.into())), 160);
        assert!(!enabled(), "closes again when the route goes");
        let js = serde_json::to_value(status().unwrap()).unwrap();
        assert_eq!(js["enabled"], false);
        assert!(js["error"].is_string());
    }
}
