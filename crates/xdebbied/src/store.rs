// SPDX-License-Identifier: GPL-3.0-or-later
//! Durable state: one JSON document, rewritten atomically on every change.
//! Small clouds have tens of hosts and hundreds of VMs; this is plenty.

use std::{collections::BTreeMap, io::Write, path::PathBuf, sync::Arc};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use uuid::Uuid;
use xdebbie_core::{Host, Vm, Volume};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct State {
    pub hosts: BTreeMap<String, Host>,
    pub vms: BTreeMap<Uuid, Vm>,
    /// Standalone volumes keyed by ABE id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub volumes: BTreeMap<String, Volume>,
    /// Every box's address share (shares.rs). Its own key, so followers
    /// that predate it ignore it rather than failing on it.
    #[serde(default, skip_serializing_if = "crate::shares::Shares::is_empty")]
    pub shares: crate::shares::Shares,
}

#[derive(Clone)]
pub struct Store {
    inner: Arc<RwLock<State>>,
    /// `None`: kept in memory only (the simulated cluster, which saves
    /// what a restart reads itself).
    path: Option<Arc<PathBuf>>,
}

impl Store {
    pub fn open(path: PathBuf) -> anyhow::Result<Self> {
        let state = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b)
                .with_context(|| format!("parsing state file {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(e) => {
                return Err(e).with_context(|| format!("reading state file {}", path.display()));
            }
        };
        report_mac_problems(&BTreeMap::new(), &state.vms);
        Ok(Self {
            inner: Arc::new(RwLock::new(state)),
            path: Some(Arc::new(path)),
        })
    }

    /// A store that lives in memory only, starting from `state`.
    #[cfg(test)]
    pub fn in_memory(state: State) -> Self {
        Self {
            inner: Arc::new(RwLock::new(state)),
            path: None,
        }
    }

    pub async fn read(&self) -> State {
        self.inner.read().await.clone()
    }

    /// Mutate under the write lock and persist before releasing it, so no
    /// reader ever observes state that is not on disk.
    pub async fn update<R>(&self, f: impl FnOnce(&mut State) -> R) -> anyhow::Result<R> {
        let mut g = self.inner.write().await;
        let mut next = g.clone();
        let r = f(&mut next);
        if let Some(p) = &self.path {
            persist(p, &next)?;
        }
        *g = next;
        Ok(r)
    }
}

/// Log, as errors, the MAC problems (`mac::problems`) in `after` that
/// `before` did not have: two records sharing a MAC, or one in the box
/// space. The leader never assigns such a MAC, so they come from a state
/// file or a mirror of an older leader. Each is logged once, when it
/// appears; the API shows it as `macProblem` for as long as it lasts.
pub fn report_mac_problems(before: &BTreeMap<Uuid, Vm>, after: &BTreeMap<Uuid, Vm>) {
    let old = xdebbie_core::mac::problems(before.values());
    for (id, why) in xdebbie_core::mac::problems(after.values()) {
        if old.get(&id) != Some(&why) {
            tracing::error!(%id, "vm MAC: {why}");
        }
    }
}

fn persist(path: &std::path::Path, s: &State) -> anyhow::Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(&serde_json::to_vec_pretty(s)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}
