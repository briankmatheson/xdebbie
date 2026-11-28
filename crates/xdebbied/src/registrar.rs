// SPDX-License-Identifier: GPL-3.0-or-later
//! Every box tells the leader about its own hypervisor.
//!
//! Stores are per box (docs/compute/leader.md): a `[[hosts]]` entry seeds
//! the store of the daemon that read it, and nobody reads a follower's
//! store. `bootstrap --join` registers once, with the CA box; that is not
//! enough once leadership moves to a box that never saw the entry (the CA
//! box itself registers nowhere), so a VM pinned to such a host sits in
//! `Pending: pinned elsewhere`. This task re-registers with whoever leads,
//! every few seconds, until the leader has the entry as sent, and again
//! every minute in case the leader's store went backwards.
//!
//! What is sent is the local entry as another box must see it
//! ([`remote_view`]): `uri` rewritten to `qemu+tls://<libvirtd listen
//! address>/system`, and `agent` set to this daemon's API URL so the leader
//! hands host-local work to it (`agent.rs`) instead of driving libvirt over
//! TLS and the thin pool from the wrong box.
//!
//! The leader writes the same view of its own entries into its own store
//! at start ([`seed_own_records`]), so a record a follower mirrors never
//! means "this machine's libvirt" (xdebbie#64: the first leader never ran
//! this task, its record stayed `qemu:///system` with no agent, and the
//! box that mirrored it drove that box's VMs on its own libvirt).

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use tracing::{info, warn};
use xdebbie_core::{Host, LeaderRef};

use crate::store::State;

use crate::{config::Config, leader::Leadership, libvirt::uri_is_local, token::Tokens};

const INTERVAL: Duration = Duration::from_secs(5);
/// Re-send even when nothing changed, so a leader that reloaded an older
/// store converges without a restart here.
const REFRESH: Duration = Duration::from_secs(60);

pub struct Registrar {
    pub cfg: Arc<Config>,
    pub leadership: Leadership,
    pub http: reqwest::Client,
    pub tokens: Option<Arc<Tokens>>,
    /// This daemon's API URL: what the leader will call back.
    pub api_url: String,
    /// libvirtd's listen address, when known; `None` looks it up
    /// ([`own_records`]).
    pub libvirt_addr: Option<String>,
    /// Carries the PUTs instead of HTTP when set (agent.rs); `None` in
    /// the daemon.
    pub link: Option<crate::agent::HttpLink>,
}

/// `[[hosts]]` entry as another box must see it: reachable `uri`, this
/// daemon as `agent`, runtime fields cleared (the leader's inventory loop
/// fills them).
pub fn remote_view(h: &Host, api_url: &str, libvirt_addr: &str) -> Host {
    let mut h = h.clone();
    if uri_is_local(&h.uri) {
        h.uri = format!("qemu+tls://{libvirt_addr}/system");
    }
    h.agent = Some(api_url.to_string());
    h.capacity = None;
    h.last_seen = None;
    h
}

/// Every `[[hosts]]` entry of this box as other boxes must see it.
pub fn own_records(cfg: &Config, api_url: &str) -> Vec<Host> {
    // libvirtd listens on the overlay bridge address (bootstrap step 7);
    // the hostname is the fallback the join step uses too.
    let addr = crate::bootstrap::tls_certs::libvirtd_listen_addr()
        .unwrap_or_else(crate::leader::local_hostname);
    own_records_at(cfg, api_url, &addr)
}

/// [`own_records`] with libvirtd's listen address given.
pub fn own_records_at(cfg: &Config, api_url: &str, libvirt_addr: &str) -> Vec<Host> {
    cfg.hosts
        .iter()
        .map(|h| remote_view(h, api_url, libvirt_addr))
        .collect()
}

/// The domains the second-chance autostart at start must skip on `host`
/// (xdebbie#64): every VM the store places on another host, and is not
/// migrating here, as `domain_ref -> that host`. Starting one would run a
/// second copy of a VM that runs there.
pub fn autostart_elsewhere(s: &State, host: &str) -> std::collections::HashMap<String, String> {
    s.vms
        .values()
        .filter_map(|v| {
            let on = v.host.as_deref()?;
            (on != host && v.migrate_to.as_deref() != Some(host))
                .then(|| (v.domain_ref(), on.to_string()))
        })
        .collect()
}

/// What [`seed_own_records`] changed, for the start log.
#[derive(Debug, Default, PartialEq)]
pub struct Seeded {
    /// Own records that were stored in another form (a local URI, no
    /// agent: written by an older release, or the address moved), now
    /// portable.
    pub rewritten: Vec<String>,
    /// Other boxes' records that say "this machine's libvirt" with no
    /// agent, now marked unusable until that box registers.
    pub marked: Vec<String>,
}

/// Why a mirrored or stored record of another box is unusable.
pub const UNUSABLE_LOCAL: &str =
    "another box's record with a local libvirt URI and no agent (xdebbie#64)";

/// At start: put this box's own records into its store as the portable
/// view (`own`, from [`own_records`]), keeping what the inventory loop
/// learnt (capacity, last seen, cordon). Every box does this, the leader
/// included, so no box's store holds a record of it that means "this
/// machine" to whoever reads it. Then mark every other agentless record
/// with a local URI unusable (such a record names another box's libvirt
/// in the words of this one; the dispatcher refuses it either way).
pub fn seed_own_records(s: &mut State, own: Vec<Host>) -> Seeded {
    let mut out = Seeded::default();
    let names: Vec<String> = own.iter().map(|h| h.name.clone()).collect();
    for mut h in own {
        if let Some(old) = s.hosts.get(&h.name) {
            if old.uri != h.uri || old.agent != h.agent {
                out.rewritten.push(h.name.clone());
            }
            h.capacity = old.capacity;
            h.abe_capacity = old.abe_capacity.clone();
            h.last_seen = old.last_seen;
            h.cordoned |= old.cordoned;
        }
        s.hosts.insert(h.name.clone(), h);
    }
    for h in s.hosts.values_mut() {
        if !names.contains(&h.name)
            && h.agent.is_none()
            && h.unusable.is_none()
            && uri_is_local(&h.uri)
        {
            h.unusable = Some(UNUSABLE_LOCAL.into());
            out.marked.push(h.name.clone());
        }
    }
    out
}

impl Registrar {
    fn hosts(&self) -> Vec<Host> {
        match &self.libvirt_addr {
            Some(a) => own_records_at(&self.cfg, &self.api_url, a),
            None => own_records(&self.cfg, &self.api_url),
        }
    }

    pub async fn run(self) {
        if self.leadership.is_standalone() {
            return;
        }
        // (leader, what it has from us, when): nothing to do while unchanged.
        let mut sent: Option<(String, Vec<Host>, tokio::time::Instant)> = None;
        let mut last_err: Option<String> = None;
        loop {
            tokio::time::sleep(INTERVAL).await;
            if self.leadership.is_leader().await {
                sent = None;
                continue;
            }
            let Some(leader) = self.leadership.leader().await else {
                continue;
            };
            let hosts = self.hosts();
            if let Some((url, h, at)) = &sent
                && *url == leader.api_url
                && *h == hosts
                && at.elapsed() < REFRESH
            {
                continue;
            }
            let mut all = true;
            for h in &hosts {
                match self.put(&leader, h).await {
                    Ok(()) => {
                        if sent.as_ref().is_none_or(|(u, _, _)| *u != leader.api_url) {
                            info!(host = %h.name, uri = %h.uri, leader = %leader.hostname, "registered this box's hypervisor with the leader");
                        }
                        last_err = None;
                    }
                    Err(e) => {
                        all = false;
                        let msg = format!("{e:#}");
                        if last_err.as_deref() != Some(&msg) {
                            warn!(host = %h.name, leader = %leader.hostname, "registering with the leader: {msg}");
                            last_err = Some(msg);
                        }
                    }
                }
            }
            sent = all.then(|| (leader.api_url.clone(), hosts, tokio::time::Instant::now()));
        }
    }

    async fn put(&self, leader: &LeaderRef, h: &Host) -> Result<()> {
        let url = format!(
            "{}/v1/hosts/{}",
            leader.api_url.trim_end_matches('/'),
            h.name
        );
        if let Some(link) = &self.link {
            let (code, body) = link(reqwest::Method::PUT, url.clone(), serde_json::to_vec(h)?)
                .await
                .with_context(|| format!("PUT {url}"))?;
            if !(200..300).contains(&code) {
                bail!(
                    "PUT {url}: {code}: {}",
                    String::from_utf8_lossy(&body).trim()
                );
            }
            return Ok(());
        }
        let mut r = self.http.put(&url).json(h);
        if let Some(t) = &self.tokens {
            r = r.bearer_auth(t.get().await.current);
        }
        let resp = r.send().await.with_context(|| format!("PUT {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!(
                "PUT {url}: {status}: {}",
                resp.text().await.unwrap_or_default().trim()
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(uri: &str) -> Host {
        serde_json::from_value(
            serde_json::json!({"name": "box0", "uri": uri, "abe": "https://10.22.0.1:2"}),
        )
        .unwrap()
    }

    #[test]
    fn local_uri_becomes_tls_to_libvirtd_and_agent_is_set() {
        let h = remote_view(&host("qemu:///system"), "https://box0:23443", "10.23.0.1");
        assert_eq!(h.uri, "qemu+tls://10.23.0.1/system");
        assert_eq!(h.agent.as_deref(), Some("https://box0:23443"));
        assert_eq!(h.abe.as_deref(), Some("https://10.22.0.1:2"));
        assert!(h.capacity.is_none() && h.last_seen.is_none());
    }

    /// xdebbie#64's store, as box 5 had it: its own record and the
    /// old leader's, both `qemu:///system` with no agent. At start its own
    /// becomes portable (keeping what inventory learnt) and the other box's
    /// is marked unusable; a hand-added remote host is left alone.
    #[test]
    fn start_rewrites_own_local_records_and_marks_other_boxes_local_ones() {
        let mut st = State::default();
        let mut mine = host("qemu:///system");
        mine.name = "box5".into();
        mine.cordoned = true;
        mine.capacity = Some(xdebbie_core::Capacity {
            cpus: 4,
            memory_mib: 15000,
            disk_free_gib: 9,
        });
        let mut other = host("qemu:///system");
        other.name = "box0".into();
        let mut srv = host("qemu+ssh://xdebbie@203.0.113.9/system");
        srv.name = "srv9".into();
        for h in [mine.clone(), other, srv.clone()] {
            st.hosts.insert(h.name.clone(), h);
        }
        let mut cfg_entry = mine.clone();
        cfg_entry.cordoned = false;
        cfg_entry.capacity = None;
        let own = vec![remote_view(&cfg_entry, "https://box5:23443", "10.23.5.1")];
        let seeded = seed_own_records(&mut st, own.clone());
        assert_eq!(
            seeded,
            Seeded {
                rewritten: vec!["box5".into()],
                marked: vec!["box0".into()]
            }
        );
        let b5 = &st.hosts["box5"];
        assert_eq!(b5.uri, "qemu+tls://10.23.5.1/system");
        assert_eq!(b5.agent.as_deref(), Some("https://box5:23443"));
        assert!(b5.cordoned && b5.capacity.is_some() && b5.unusable.is_none());
        assert_eq!(st.hosts["box0"].unusable.as_deref(), Some(UNUSABLE_LOCAL));
        assert_eq!(st.hosts["srv9"], srv);
        // the next start changes nothing
        assert_eq!(seed_own_records(&mut st, own), Seeded::default());
    }

    #[test]
    fn a_remote_uri_in_config_is_kept() {
        let h = remote_view(
            &host("qemu+ssh://xdebbie@203.0.113.9/system"),
            "https://box0:23443",
            "10.23.0.1",
        );
        assert_eq!(h.uri, "qemu+ssh://xdebbie@203.0.113.9/system");
        assert_eq!(h.agent.as_deref(), Some("https://box0:23443"));
    }
}
