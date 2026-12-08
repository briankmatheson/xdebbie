// SPDX-License-Identifier: GPL-3.0-or-later
//! Followers shadow the leader's store.
//!
//! Everything goes through the leader, so its store is the truth and a
//! follower's stops moving while it follows. Left alone, a leader change
//! hands the cluster to a box that knows nothing about it. This task pulls
//! `/v1/hosts`, `/v1/vms` and `/v1/volumes` from the leader every few
//! seconds into the local store, so a new leader starts from a copy that
//! is seconds old, and every box holds the VM records its DHCP responder
//! answers from (`[network] leader_only = false`).
//!
//! Hosts named in this box's own `[[hosts]]` are kept as this box seeded
//! them; the leader's view of them is the remote one.
//!
//! Another box's record is never stored with a local libvirt URI and no
//! agent (xdebbie#64): on the box that wrote it `qemu:///system` meant its
//! own libvirt, here it would mean ours. [`sanitize`] rewrites such a
//! record from that box's advertised API URL when discovery knows the box,
//! and otherwise keeps it marked `unusable`, which the dispatcher refuses.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use tracing::{info, warn};
use xdebbie_core::{Host, LeaderRef, Vm, Volume};

use crate::{
    config::Config, leader::Leadership, libvirt::uri_is_local, registrar::UNUSABLE_LOCAL,
    store::Store, token::Tokens,
};

const INTERVAL: Duration = Duration::from_secs(5);

pub struct Mirror {
    pub cfg: Arc<Config>,
    pub store: Store,
    pub leadership: Leadership,
    pub http: reqwest::Client,
    pub tokens: Option<Arc<Tokens>>,
    /// Carries the GETs instead of HTTP when set (agent.rs); `None` in
    /// the daemon.
    pub link: Option<crate::agent::HttpLink>,
}

impl Mirror {
    pub async fn run(self) {
        if self.leadership.is_standalone() {
            return;
        }
        let mut from: Option<String> = None;
        let mut last_err: Option<String> = None;
        loop {
            tokio::time::sleep(INTERVAL).await;
            if self.leadership.is_leader().await {
                from = None;
                continue;
            }
            let Some(leader) = self.leadership.leader().await else {
                continue;
            };
            match self.pull(&leader).await {
                Ok(changed) => {
                    if from.as_deref() != Some(&leader.api_url) {
                        info!(leader = %leader.hostname, "mirroring the leader's store");
                        from = Some(leader.api_url.clone());
                    } else if changed {
                        tracing::debug!(leader = %leader.hostname, "mirror: store updated");
                    }
                    last_err = None;
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    if last_err.as_deref() != Some(&msg) {
                        warn!(leader = %leader.hostname, "mirroring the leader's store: {msg}");
                        last_err = Some(msg);
                    }
                }
            }
        }
    }

    /// One pull. Returns whether the local store changed.
    async fn pull(&self, leader: &LeaderRef) -> Result<bool> {
        let hosts: Vec<Host> = self.get(leader, "/v1/hosts").await?;
        let vms: Vec<Vm> = self.get(leader, "/v1/vms").await?;
        let volumes: Vec<Volume> = self.get(leader, "/v1/volumes").await?;
        // A leader older than shares answers 404: keep ours.
        let shares: Option<crate::shares::Shares> = self.get(leader, "/v1/shares").await.ok();
        // Leadership may have moved while we fetched: never write over a
        // store the reconciler has started driving.
        if self.leadership.is_leader().await {
            return Ok(false);
        }
        let mine: Vec<String> = self.cfg.hosts.iter().map(|h| h.name.clone()).collect();
        let mut known = self.leadership.peers().await;
        known.push(leader.clone());
        let cur = self.store.read().await;
        let mut next_hosts = BTreeMap::new();
        for h in hosts {
            if !mine.contains(&h.name) {
                let h = sanitize(h, &known, uri_is_local);
                next_hosts.insert(h.name.clone(), h);
            }
        }
        for n in &mine {
            if let Some(h) = cur.hosts.get(n) {
                next_hosts.insert(n.clone(), h.clone());
            }
        }
        let next_vms: BTreeMap<_, _> = vms.into_iter().map(|v| (v.id, v)).collect();
        let next_vols: BTreeMap<_, _> = volumes.into_iter().map(|v| (v.id.clone(), v)).collect();
        // Shares are merged, never replaced: a heal or a leader change must
        // not renumber any box (shares.rs).
        let mut next_shares = cur.shares.clone();
        let conflicts = shares
            .as_ref()
            .map(|sh| next_shares.merge(sh))
            .unwrap_or_default();
        for c in &conflicts {
            tracing::error!(
                host = %c.host,
                ours = ?c.ours,
                theirs = ?c.theirs,
                "address shares disagree with the leader's; not merged, both boxes stay on their current ranges: {}",
                c.why
            );
        }
        if cur.hosts == next_hosts
            && cur.vms == next_vms
            && cur.volumes == next_vols
            && cur.shares == next_shares
        {
            return Ok(false);
        }
        crate::store::report_mac_problems(&cur.vms, &next_vms);
        self.store
            .update(move |s| {
                s.hosts = next_hosts;
                s.vms = next_vms;
                s.volumes = next_vols;
                s.shares = next_shares;
            })
            .await?;
        Ok(true)
    }

    async fn get<T: DeserializeOwned>(&self, leader: &LeaderRef, path: &str) -> Result<T> {
        let url = format!("{}{path}", leader.api_url.trim_end_matches('/'));
        if let Some(link) = &self.link {
            let (code, body) = link(reqwest::Method::GET, url.clone(), vec![])
                .await
                .with_context(|| format!("GET {url}"))?;
            if !(200..300).contains(&code) {
                bail!(
                    "GET {url}: {code}: {}",
                    String::from_utf8_lossy(&body).trim()
                );
            }
            return serde_json::from_slice(&body).with_context(|| format!("GET {url}: parsing"));
        }
        let mut r = self.http.get(&url);
        if let Some(t) = &self.tokens {
            r = r.bearer_auth(t.get().await.current);
        }
        let resp = r.send().await.with_context(|| format!("GET {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!(
                "GET {url}: {status}: {}",
                resp.text().await.unwrap_or_default().trim()
            );
        }
        resp.json()
            .await
            .with_context(|| format!("GET {url}: parsing"))
    }
}

/// Does a host record's name name this box? Case aside, and a bare name
/// matches its own fully qualified form (`box0` and
/// `box0.example.org`), since a `[[hosts]]` name and the hostname a box
/// announces are written by different hands.
fn names_box(record: &str, hostname: &str) -> bool {
    let (a, b) = (record.to_ascii_lowercase(), hostname.to_ascii_lowercase());
    let short = |s: &str| s.split('.').next().unwrap_or("").to_string();
    a == b || ((!a.contains('.') || !b.contains('.')) && short(&a) == short(&b))
}

/// Another box's record as this box may store it (see the module notes).
/// `is_local` is [`uri_is_local`], passed in for the tests.
///
/// A record with an agent, a remote URI, or a mark already is kept as is.
/// An agentless record with a local URI becomes a portable one when the
/// box it names is the leader or a peer discovery sees: that box's API
/// URL as `agent` (the dispatcher drives it through that daemon) and
/// `qemu+tls://` to the same address as `uri`. Otherwise it is kept,
/// marked unusable, so nothing drives it until that box registers.
pub fn sanitize(mut h: Host, known: &[LeaderRef], is_local: impl Fn(&str) -> bool) -> Host {
    if h.agent.is_some() || h.unusable.is_some() || !is_local(&h.uri) {
        return h;
    }
    let by = known.iter().find(|b| names_box(&h.name, &b.hostname));
    let addr = by
        .and_then(|b| reqwest::Url::parse(&b.api_url).ok())
        .and_then(|u| u.host_str().map(str::to_string));
    match (by, addr) {
        (Some(b), Some(addr)) => {
            info!(host = %h.name, agent = %b.api_url, "mirror: the leader's record of this host points at a local libvirt; using that box's own daemon (xdebbie#64)");
            h.agent = Some(b.api_url.clone());
            h.uri = format!("qemu+tls://{addr}/system");
        }
        _ => {
            warn!(host = %h.name, uri = %h.uri, "mirror: another box's record points at a local libvirt and that box is not known here; marked unusable (xdebbie#64)");
            h.unusable = Some(UNUSABLE_LOCAL.into());
        }
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(name: &str, uri: &str, agent: Option<&str>) -> Host {
        let mut h: Host =
            serde_json::from_value(serde_json::json!({"name": name, "uri": uri})).unwrap();
        h.agent = agent.map(String::from);
        h
    }

    fn local(uri: &str) -> bool {
        uri.contains(":///") || uri.contains("10.23.5.1")
    }

    fn leader() -> LeaderRef {
        LeaderRef {
            node_id: None,
            hostname: "box0".into(),
            api_url: "https://192.0.2.10:23443".into(),
        }
    }

    /// xdebbie#64: the old leader's own record, `qemu:///system` and no
    /// agent, is stored here as that box's daemon, never as "ours".
    #[test]
    fn the_leaders_local_record_is_rewritten_from_its_advertised_agent() {
        let h = sanitize(
            host("box0.example.org", "qemu:///system", None),
            &[leader()],
            local,
        );
        assert_eq!(h.agent.as_deref(), Some("https://192.0.2.10:23443"));
        assert_eq!(h.uri, "qemu+tls://192.0.2.10/system");
        assert!(h.unusable.is_none());
    }

    /// Nobody this box knows has that name: the record stays, marked, and
    /// the dispatcher refuses it (agent.rs).
    #[test]
    fn an_unknown_boxs_local_record_is_marked_unusable() {
        for uri in ["qemu:///system", "qemu+tls://10.23.5.1/system"] {
            let h = sanitize(host("box9", uri, None), &[leader()], local);
            assert_eq!(h.unusable.as_deref(), Some(UNUSABLE_LOCAL), "{uri}");
            assert!(h.agent.is_none());
            assert_eq!(h.uri, uri);
        }
    }

    #[test]
    fn portable_and_remote_records_are_kept() {
        let portable = host(
            "box0",
            "qemu+tls://10.23.0.1/system",
            Some("https://box0:23443"),
        );
        assert_eq!(sanitize(portable.clone(), &[leader()], local), portable);
        let ssh = host("srv5", "qemu+ssh://xdebbie@srv5/system", None);
        assert_eq!(sanitize(ssh.clone(), &[leader()], local), ssh);
    }

    #[test]
    fn names_match_with_or_without_the_domain() {
        assert!(names_box("box0.example.org", "box0"));
        assert!(names_box("Box0", "box0.example.org"));
        assert!(names_box("a.example.org", "a.example.org"));
        assert!(!names_box("a.example.org", "a.example.net"));
        assert!(!names_box("box5", "box0"));
    }
}
