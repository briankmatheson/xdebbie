// SPDX-License-Identifier: GPL-3.0-or-later
//! Host-local work on behalf of the leader.
//!
//! The thin pool a root disk is carved from, the NVMe connects an ABE disk
//! needs, the seed image build and the base image an ABE root is filled
//! from all live on the box that runs the VM. Driving its libvirtd over
//! `qemu+tls://` from the leader reaches none of them, so the leader's
//! reconciler goes through [`Dispatch`]: a host whose `agent` is another
//! box gets every [`Hypervisor`] call sent as `POST /v1/agent/<op>` to that
//! box's daemon, which runs it with its own [`Virsh`] (local LVM, NVMe,
//! `qemu:///system`) and answers with the result. Hosts without an `agent`
//! (added by hand with `xdctl host add`) are driven directly, as before.
//!
//! A record is never driven on this box's own libvirt unless it names one
//! of this box's own `[[hosts]]` (xdebbie#64): an agentless record with a
//! local URI (`qemu:///system`) under another box's name means "that box's
//! libvirt" where it was written and "ours" here, and following it ran a
//! second copy of every VM of that box beside the first. Such a record,
//! and one the mirror marked `unusable`, is refused with an error naming
//! the cause ([`Dispatch::target`]). The agent side refuses the same way a
//! request for a host that is not one of its own.
//!
//! The routes are served by every box for itself (never forwarded) and are
//! authenticated like everything else: the cluster token, or a client
//! certificate signed by the cluster CA.

use std::{collections::HashMap, sync::Arc};

use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    extract::State,
    routing::{get, post},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use xdebbie_core::{AbeCapacity, Address, ApiError, Attachment, Capacity, Disk, Host, Vm, Volume};

use crate::{
    api::ApiErr,
    config::Config,
    libvirt::{DomState, Hypervisor, Virsh},
    mesh::fence::Expect,
    token::Tokens,
};

/// Tells this box's MAC fence (mesh/fence.rs) that a VM with this MAC is
/// about to start or arrive here, or to leave, before its store says so.
pub type FenceHook = Arc<dyn Fn(&str, Expect) + Send + Sync>;

// ---------- wire types ----------

#[derive(Serialize, Deserialize)]
pub struct HostReq {
    pub host: Host,
}
#[derive(Serialize, Deserialize)]
pub struct VmReq {
    pub host: Host,
    pub vm: Vm,
}
#[derive(Serialize, Deserialize)]
pub struct ShutdownReq {
    pub host: Host,
    pub vm: Vm,
    pub force: bool,
}
#[derive(Serialize, Deserialize)]
pub struct DisksReq {
    pub host: Host,
    pub vm: Vm,
    pub disks: Vec<Disk>,
}
/// `prepare_disks` reports partial progress even when it fails, so a retry
/// never allocates twice; the error rides along instead of a status code.
#[derive(Serialize, Deserialize)]
pub struct DisksResp {
    pub disks: Vec<Disk>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
#[derive(Serialize, Deserialize)]
pub struct AttachReq {
    pub host: Host,
    pub vm: Vm,
    pub vol: Volume,
}
#[derive(Serialize, Deserialize)]
pub struct CopyReq {
    pub host: Host,
    pub vm: Vm,
    pub vol: Volume,
    pub target: String,
}
#[derive(Serialize, Deserialize)]
pub struct CopyResp {
    pub progress: Option<String>,
}
#[derive(Serialize, Deserialize)]
pub struct DetachReq {
    pub host: Host,
    pub vol: Volume,
    pub att: Attachment,
}
#[derive(Serialize, Deserialize)]
pub struct MigrateReq {
    pub src: Host,
    pub dst: Host,
    pub vm: Vm,
}
/// One VM moving between boxes, as each half of it needs it.
#[derive(Serialize, Deserialize, Clone)]
pub struct MoveReq {
    pub host: Host,
    pub vm: Vm,
    #[serde(default)]
    pub vols: Vec<Volume>,
    /// The source's hand-off (`move-out`'s reply), for the destination:
    /// each volume's claim is taken at exactly this epoch. Empty on the
    /// way back and from an older source.
    #[serde(default)]
    pub pins: crate::fenced::Pins,
}
/// The header that carries a [`MoveReq`] (JSON) beside `move-in`'s body,
/// which is the saved memory itself.
pub const MOVE_HEADER: &str = "x-xdebbie-move";
#[derive(Serialize, Deserialize)]
pub struct ExpectReq {
    pub host: Host,
    pub vm: Vm,
    pub why: Expect,
}
#[derive(Serialize, Deserialize)]
pub struct StateResp {
    pub state: Option<DomState>,
}
#[derive(Serialize, Deserialize)]
pub struct AbeResp {
    pub capacity: Option<AbeCapacity>,
}
#[derive(Serialize, Deserialize)]
pub struct RefreshReq {
    pub host: Host,
    pub disks: Vec<Disk>,
}
#[derive(Serialize, Deserialize)]
pub struct RefreshResp {
    pub disks: Vec<Disk>,
    pub changed: bool,
}
#[derive(Serialize, Deserialize)]
pub struct TargetResp {
    pub target: String,
}
#[derive(Serialize, Deserialize, Default)]
pub struct Empty {}

/// Two API URLs naming the same daemon, give or take a trailing slash.
fn same_url(a: &str, b: &str) -> bool {
    a.trim_end_matches('/')
        .eq_ignore_ascii_case(b.trim_end_matches('/'))
}

/// Why a record is never driven here, as every refused op says it.
fn refusal(host: &Host, why: &str) -> anyhow::Error {
    anyhow::anyhow!("host {}'s record {why}; refusing (xdebbie#64)", host.name)
}

/// Is `name` one of this box's own `[[hosts]]`?
fn is_mine(cfg: &Config, name: &str) -> bool {
    cfg.hosts.iter().any(|h| h.name == name)
}

/// The host as this box drives it: the `[[hosts]]` entry of the same name
/// from the local config when there is one (local URI, local pool), else
/// the record as the leader sent it with `qemu:///system` in place of a
/// TLS URI pointing back at this box. Only for records that are this
/// box's to drive ([`Dispatch::target`], [`own`]).
fn localize(cfg: &Config, host: &Host) -> Host {
    if let Some(mine) = cfg.hosts.iter().find(|h| h.name == host.name) {
        let mut h = host.clone();
        h.uri = mine.uri.clone();
        h.storage_pool = mine.storage_pool.clone();
        h.bridge = mine.bridge.clone();
        return h;
    }
    let mut h = host.clone();
    if h.uri.starts_with("qemu+tls://") || h.uri.starts_with("qemu+tcp://") {
        h.uri = "qemu:///system".into();
    }
    h
}

// ---------- leader side ----------

/// The leader's hypervisor: local for hosts this box owns or that have no
/// agent, remote through that agent otherwise.
pub struct Dispatch<H = Virsh> {
    pub local: Arc<H>,
    pub cfg: Arc<Config>,
    pub http: reqwest::Client,
    pub tokens: Option<Arc<Tokens>>,
    /// This daemon's API URL; a host whose `agent` is this is local.
    pub me: String,
    /// Carries agent calls instead of HTTP when set. `None` in the daemon;
    /// the simulated cluster (discovery/sim_tests.rs) routes them in
    /// process to each box's agent router, and fails them across a cut
    /// link as an unreachable agent fails.
    pub link: Option<AgentLink>,
    /// This box's MAC fence, told before a VM starts or migrates on one of
    /// this box's own hosts.
    pub fence: Option<FenceHook>,
}

/// `(agent URL, op, JSON request) -> (HTTP status, JSON reply)`.
pub type AgentLink = Arc<
    dyn Fn(String, String, Vec<u8>) -> futures::future::BoxFuture<'static, Result<(u16, Vec<u8>)>>
        + Send
        + Sync,
>;

/// `(method, URL, JSON body) -> (HTTP status, body)`: what the mirror and
/// the registrar send to the leader in the simulated cluster
/// (churn_tests), in place of HTTP. `None` in the daemon.
pub type HttpLink = Arc<
    dyn Fn(
            reqwest::Method,
            String,
            Vec<u8>,
        ) -> futures::future::BoxFuture<'static, Result<(u16, Vec<u8>)>>
        + Send
        + Sync,
>;

/// Where one op for a host record goes.
enum Target {
    /// Another box's daemon, at this API URL.
    Agent(String),
    /// This box's own hypervisor, with the host as it is driven here.
    Local(Box<Host>),
}

impl<H: Hypervisor> Dispatch<H> {
    /// Decide where an op for `host` runs, or refuse it.
    ///
    /// - A record the mirror marked `unusable` is refused.
    /// - An `agent` that is another box: that box's daemon.
    /// - One of this box's own `[[hosts]]`: here, as configured.
    /// - An `agent` that is this daemon but a name that is not one of ours
    ///   (a renamed or stale record): refused, it is nobody's to drive.
    /// - No `agent` and a URI that is this machine (`qemu:///system`,
    ///   localhost, one of our names or addresses): refused. Under another
    ///   box's name that is the split brain of xdebbie#64.
    /// - No `agent` and a remote URI (`qemu+ssh://`, `qemu+tls://` to
    ///   another machine): driven directly over that URI, as written.
    fn target(&self, host: &Host) -> Result<Target> {
        if let Some(why) = &host.unusable {
            return Err(refusal(host, &format!("is marked unusable ({why})")));
        }
        match host.agent.as_deref() {
            Some(a) if !same_url(a, &self.me) => return Ok(Target::Agent(a.to_string())),
            _ if is_mine(&self.cfg, &host.name) => {
                return Ok(Target::Local(Box::new(localize(&self.cfg, host))));
            }
            Some(_) => {
                return Err(refusal(
                    host,
                    "names this daemon as its agent but is not one of this box's [[hosts]]",
                ));
            }
            None => {}
        }
        if crate::libvirt::uri_is_local(&host.uri) {
            return Err(refusal(host, "points at this box's own libvirt"));
        }
        Ok(Target::Local(Box::new(host.clone())))
    }

    /// Tell this box's own fence, for a host that is this box's own.
    fn expect_here(&self, host: &Host, vm: &Vm, why: Expect) {
        if let Some(f) = &self.fence
            && is_mine(&self.cfg, &host.name)
        {
            f(&vm.mac(), why);
        }
    }

    async fn call<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        agent: &str,
        op: &str,
        req: &Req,
    ) -> Result<Resp> {
        let url = format!("{}/v1/agent/{op}", agent.trim_end_matches('/'));
        let (status, body) = match &self.link {
            Some(link) => {
                let (code, body) =
                    link(agent.to_string(), op.to_string(), serde_json::to_vec(req)?)
                        .await
                        .with_context(|| format!("agent {url}"))?;
                (
                    reqwest::StatusCode::from_u16(code).context("agent status")?,
                    body.into(),
                )
            }
            None => {
                let mut r = self.http.post(&url).json(req);
                if let Some(t) = &self.tokens {
                    r = r.bearer_auth(t.get().await.current);
                }
                let resp = r.send().await.with_context(|| format!("agent {url}"))?;
                let status = resp.status();
                let body = resp
                    .bytes()
                    .await
                    .with_context(|| format!("agent {url}: reading reply"))?;
                (status, body)
            }
        };
        if !status.is_success() {
            let msg = serde_json::from_slice::<ApiError>(&body)
                .map(|e| e.error)
                .unwrap_or_else(|_| String::from_utf8_lossy(&body).trim().to_string());
            bail!("agent {agent} {op}: {status}: {msg}");
        }
        serde_json::from_slice(&body).with_context(|| format!("agent {url}: parsing reply"))
    }

    /// POST to an agent outside [`Self::call`]: a body that is not JSON
    /// (the saved memory of a moving VM), a reply read as it comes.
    async fn raw(
        &self,
        agent: &str,
        op: &str,
        body: reqwest::Body,
        content_type: &str,
        header: Option<String>,
    ) -> Result<reqwest::Response> {
        if self.link.is_some() {
            bail!("agent {agent} {op}: not carried by the simulated link");
        }
        let url = format!("{}/v1/agent/{op}", agent.trim_end_matches('/'));
        // The agent's Json extractor refuses a body without its type (415).
        let mut r = self
            .http
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body);
        if let Some(h) = header {
            r = r.header(MOVE_HEADER, h);
        }
        if let Some(t) = &self.tokens {
            r = r.bearer_auth(t.get().await.current);
        }
        // Gigabytes over the mesh: no overall timeout, only the client's
        // connect timeout.
        let resp = r
            .timeout(std::time::Duration::from_secs(3600))
            .send()
            .await
            .with_context(|| format!("agent {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.bytes().await.unwrap_or_default();
            let msg = serde_json::from_slice::<ApiError>(&body)
                .map(|e| e.error)
                .unwrap_or_else(|_| String::from_utf8_lossy(&body).trim().to_string());
            bail!("agent {agent} {op}: {status}: {msg}");
        }
        Ok(resp)
    }

    fn move_path(&self, vm: &Vm) -> std::path::PathBuf {
        crate::libvirt::move_state_path(&self.cfg.state_file, vm)
    }

    async fn move_out_on(&self, src: &Host, req: &MoveReq) -> Result<crate::fenced::Pins> {
        match self.target(src)? {
            // An older agent answers `{}`: no pins, claimed as before.
            Target::Agent(a) => {
                self.call::<_, crate::fenced::Pins>(&a, "move-out", req)
                    .await
            }
            Target::Local(h) => {
                let path = self.move_path(&req.vm);
                self.local.move_out(&h, &req.vm, &req.vols, &path).await
            }
        }
    }

    /// The source takes its VM back from the state file it kept.
    async fn move_back_on(&self, src: &Host, req: &MoveReq) -> Result<()> {
        match self.target(src)? {
            Target::Agent(a) => self.call::<_, Empty>(&a, "move-back", req).await.map(drop),
            Target::Local(h) => {
                let path = self.move_path(&req.vm);
                self.local
                    .move_in(&h, &req.vm, &req.vols, &req.pins, &path)
                    .await
            }
        }
    }

    async fn move_done_on(&self, src: &Host, req: &MoveReq) -> Result<()> {
        match self.target(src)? {
            Target::Agent(a) => self.call::<_, Empty>(&a, "move-done", req).await.map(drop),
            Target::Local(h) => {
                let path = self.move_path(&req.vm);
                self.local.move_done(&h, &req.vm, &path).await
            }
        }
    }

    /// Carry the saved memory from the source to the destination and have
    /// the destination move the VM in.
    async fn carry_and_move_in(
        &self,
        src: &Host,
        dst: &Host,
        out: &MoveReq,
        inn: &MoveReq,
    ) -> Result<()> {
        use futures::TryStreamExt;
        let stream: futures::stream::BoxStream<'static, std::io::Result<bytes::Bytes>> =
            match self.target(src)? {
                Target::Agent(a) => {
                    let body = reqwest::Body::from(serde_json::to_vec(out)?);
                    let resp = self
                        .raw(&a, "move-state", body, "application/json", None)
                        .await?;
                    Box::pin(resp.bytes_stream().map_err(std::io::Error::other))
                }
                Target::Local(_) => {
                    let f = tokio::fs::File::open(self.move_path(&out.vm))
                        .await
                        .context("opening the saved memory here")?;
                    Box::pin(tokio_util::io::ReaderStream::new(f))
                }
            };
        match self.target(dst)? {
            Target::Agent(a) => {
                let header = serde_json::to_string(inn)?;
                self.raw(
                    &a,
                    "move-in",
                    reqwest::Body::wrap_stream(stream),
                    "application/octet-stream",
                    Some(header),
                )
                .await
                .map(drop)
            }
            Target::Local(h) => {
                let path = self.move_path(&inn.vm);
                write_stream(&path, stream).await?;
                self.local
                    .move_in(&h, &inn.vm, &inn.vols, &inn.pins, &path)
                    .await
            }
        }
    }
}

/// Write a byte stream to `path` (its directory made first).
async fn write_stream(
    path: &std::path::Path,
    mut stream: futures::stream::BoxStream<'static, std::io::Result<bytes::Bytes>>,
) -> Result<u64> {
    use futures::StreamExt;
    use tokio::io::AsyncWriteExt;
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let mut f = tokio::fs::File::create(path)
        .await
        .with_context(|| format!("creating {}", path.display()))?;
    let mut n = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("receiving the saved memory")?;
        n += chunk.len() as u64;
        f.write_all(&chunk).await?;
    }
    f.sync_all().await?;
    Ok(n)
}

impl<H: Hypervisor> Hypervisor for Dispatch<H> {
    async fn inventory(&self, host: &Host) -> Result<Capacity> {
        match self.target(host)? {
            Target::Agent(a) => {
                self.call(&a, "inventory", &HostReq { host: host.clone() })
                    .await
            }
            Target::Local(h) => self.local.inventory(&h).await,
        }
    }

    /// Asked where the VMs run: the ABE answers anyone, but the reading
    /// is one more thing the agent owns (its client, its TLS trust).
    async fn abe_utilization(&self, host: &Host) -> Result<Option<AbeCapacity>> {
        match self.target(host)? {
            Target::Agent(a) => {
                let r: AbeResp = self
                    .call(&a, "abe-utilization", &HostReq { host: host.clone() })
                    .await?;
                Ok(r.capacity)
            }
            Target::Local(h) => self.local.abe_utilization(&h).await,
        }
    }

    /// Runs where the disks are connected: only that box knows which of
    /// its NVMe controllers are up.
    async fn refresh_endpoints(&self, host: &Host, disks: &mut Vec<Disk>) -> Result<bool> {
        match self.target(host)? {
            Target::Agent(a) => {
                let req = RefreshReq {
                    host: host.clone(),
                    disks: disks.clone(),
                };
                let r: RefreshResp = self.call(&a, "refresh-endpoints", &req).await?;
                *disks = r.disks;
                Ok(r.changed)
            }
            Target::Local(h) => self.local.refresh_endpoints(&h, disks).await,
        }
    }

    async fn state(&self, host: &Host, vm: &Vm) -> Result<Option<DomState>> {
        match self.target(host)? {
            Target::Agent(a) => {
                let r: StateResp = self
                    .call(
                        &a,
                        "state",
                        &VmReq {
                            host: host.clone(),
                            vm: vm.clone(),
                        },
                    )
                    .await?;
                Ok(r.state)
            }
            Target::Local(h) => self.local.state(&h, vm).await,
        }
    }

    async fn prepare_disks(&self, host: &Host, vm: &Vm, disks: &mut Vec<Disk>) -> Result<()> {
        match self.target(host)? {
            Target::Agent(a) => {
                let req = DisksReq {
                    host: host.clone(),
                    vm: vm.clone(),
                    disks: disks.clone(),
                };
                let r: DisksResp = self.call(&a, "prepare-disks", &req).await?;
                *disks = r.disks;
                match r.error {
                    Some(e) => bail!("{e}"),
                    None => Ok(()),
                }
            }
            Target::Local(h) => self.local.prepare_disks(&h, vm, disks).await,
        }
    }

    async fn provision(&self, host: &Host, vm: &Vm) -> Result<()> {
        match self.target(host)? {
            Target::Agent(a) => self
                .call::<_, Empty>(
                    &a,
                    "provision",
                    &VmReq {
                        host: host.clone(),
                        vm: vm.clone(),
                    },
                )
                .await
                .map(drop),
            Target::Local(h) => self.local.provision(&h, vm).await,
        }
    }

    async fn start(&self, host: &Host, vm: &Vm) -> Result<()> {
        match self.target(host)? {
            Target::Agent(a) => self
                .call::<_, Empty>(
                    &a,
                    "start",
                    &VmReq {
                        host: host.clone(),
                        vm: vm.clone(),
                    },
                )
                .await
                .map(drop),
            Target::Local(h) => {
                self.expect_here(host, vm, Expect::Arriving);
                self.local.start(&h, vm).await
            }
        }
    }

    async fn shutdown(&self, host: &Host, vm: &Vm, force: bool) -> Result<()> {
        match self.target(host)? {
            Target::Agent(a) => self
                .call::<_, Empty>(
                    &a,
                    "shutdown",
                    &ShutdownReq {
                        host: host.clone(),
                        vm: vm.clone(),
                        force,
                    },
                )
                .await
                .map(drop),
            Target::Local(h) => self.local.shutdown(&h, vm, force).await,
        }
    }

    async fn reboot(&self, host: &Host, vm: &Vm) -> Result<()> {
        match self.target(host)? {
            Target::Agent(a) => self
                .call::<_, Empty>(
                    &a,
                    "reboot",
                    &VmReq {
                        host: host.clone(),
                        vm: vm.clone(),
                    },
                )
                .await
                .map(drop),
            Target::Local(h) => self.local.reboot(&h, vm).await,
        }
    }

    /// A delete that keeps the disks goes to its own route: an agent from
    /// before `keep_disks` would read the VM without it and delete them.
    /// It has no such route, so the delete waits until it is upgraded.
    async fn destroy(&self, host: &Host, vm: &Vm) -> Result<()> {
        let a = match self.target(host)? {
            Target::Agent(a) => a,
            Target::Local(h) => return self.local.destroy(&h, vm).await,
        };
        let op = if vm.keep_disks {
            "destroy-keeping-disks"
        } else {
            "destroy"
        };
        let req = VmReq {
            host: host.clone(),
            vm: vm.clone(),
        };
        match self.call::<_, Empty>(&a, op, &req).await {
            Err(e) if vm.keep_disks && format!("{e:#}").contains("404") => Err(anyhow::anyhow!(
                "{} cannot keep disks yet: upgrade its xdebbied ({e:#})",
                host.name
            )),
            r => r.map(drop),
        }
    }

    async fn addresses(&self, host: &Host, vm: &Vm) -> Result<Vec<Address>> {
        match self.target(host)? {
            Target::Agent(a) => {
                self.call(
                    &a,
                    "addresses",
                    &VmReq {
                        host: host.clone(),
                        vm: vm.clone(),
                    },
                )
                .await
            }
            Target::Local(h) => self.local.addresses(&h, vm).await,
        }
    }

    async fn tap_owners(&self, host: &Host) -> Result<HashMap<String, String>> {
        match self.target(host)? {
            Target::Agent(a) => {
                self.call(&a, "tap-owners", &HostReq { host: host.clone() })
                    .await
            }
            Target::Local(h) => self.local.tap_owners(&h).await,
        }
    }

    /// Runs where the domain is. The destination's disks are still made by
    /// whoever runs this, so LVM-backed migration between boxes is as
    /// unsupported as it was; qcow2 pools with `--copy-storage-inc` work.
    async fn migrate(&self, src: &Host, dst: &Host, vm: &Vm) -> Result<()> {
        // The destination's fence lets the VM's frames out of its taps
        // before the switchover (mesh/fence.rs); the source's lets them in
        // from the tunnel after it (its agent does that for itself).
        match self.target(dst)? {
            Target::Agent(a) => {
                let req = ExpectReq {
                    host: dst.clone(),
                    vm: vm.clone(),
                    why: Expect::Arriving,
                };
                if let Err(e) = self.call::<_, Empty>(&a, "expect", &req).await {
                    let e = format!("{e:#}");
                    // A daemon from before the fence has no such route.
                    if !e.contains("404") {
                        bail!("destination {} did not open its MAC fence: {e}", dst.name);
                    }
                    tracing::warn!(host = %dst.name, "destination has no MAC fence to open (older xdebbied); migrating anyway");
                }
            }
            Target::Local(_) => self.expect_here(dst, vm, Expect::Arriving),
        }
        if matches!(self.target(src)?, Target::Local(_)) {
            self.expect_here(src, vm, Expect::Leaving);
        }
        match self.target(src)? {
            Target::Agent(a) => self
                .call::<_, Empty>(
                    &a,
                    "migrate",
                    &MigrateReq {
                        src: src.clone(),
                        dst: dst.clone(),
                        vm: vm.clone(),
                    },
                )
                .await
                .map(drop),
            Target::Local(h) => self.local.migrate(&h, dst, vm).await,
        }
    }

    /// pause, sync, move the VM, move the fences, unpause (the user's
    /// order, 2026-12-02). The source saves the paused VM's memory and
    /// releases its claims; the saved memory streams through here to the
    /// destination, which claims, connects, restores paused and resumes.
    /// If the destination fails, the source takes it back from the copy it
    /// kept.
    async fn move_vm(&self, src: &Host, dst: &Host, vm: &Vm, vols: &[Volume]) -> Result<()> {
        // The MAC fences, as for a live migration.
        match self.target(dst)? {
            Target::Agent(a) => {
                let req = ExpectReq {
                    host: dst.clone(),
                    vm: vm.clone(),
                    why: Expect::Arriving,
                };
                if let Err(e) = self.call::<_, Empty>(&a, "expect", &req).await {
                    let e = format!("{e:#}");
                    if !e.contains("404") {
                        bail!("destination {} did not open its MAC fence: {e}", dst.name);
                    }
                }
            }
            Target::Local(_) => self.expect_here(dst, vm, Expect::Arriving),
        }
        if matches!(self.target(src)?, Target::Local(_)) {
            self.expect_here(src, vm, Expect::Leaving);
        }
        let out = MoveReq {
            host: src.clone(),
            vm: vm.clone(),
            vols: vols.to_vec(),
            pins: Default::default(),
        };
        let t0 = std::time::Instant::now();
        let pins = self
            .move_out_on(src, &out)
            .await
            .with_context(|| format!("pausing and saving {} on {}", vm.spec.name, src.name))?;
        // The destination claims each volume at exactly the epoch the
        // source released it at; the way back (`out`) claims as usual.
        let inn = MoveReq {
            host: dst.clone(),
            pins,
            ..out.clone()
        };
        match self.carry_and_move_in(src, dst, &out, &inn).await {
            Ok(()) => {
                tracing::info!(vm = %vm.spec.name, from = %src.name, to = %dst.name, secs = t0.elapsed().as_secs_f32(), "moved abe-backed VM");
                if let Err(e) = self.move_done_on(src, &out).await {
                    tracing::warn!(vm = %vm.spec.name, host = %src.name, "cleaning up after the move: {e:#}");
                }
                Ok(())
            }
            Err(e) => {
                tracing::error!(vm = %vm.spec.name, to = %dst.name, "move failed: {e:#}; taking it back on {}", src.name);
                match self.move_back_on(src, &out).await {
                    Ok(()) => {
                        // It runs on the source: the copy of its memory on
                        // the destination is of no use.
                        if let Err(e) = self.move_done_on(dst, &inn).await {
                            tracing::warn!(vm = %vm.spec.name, host = %dst.name, "cleaning up after the failed move: {e:#}");
                        }
                        Err(e.context(format!("moving to {}; it runs on {} again", dst.name, src.name)))
                    }
                    Err(e2) => Err(e.context(format!(
                        "moving to {}; taking it back on {} failed too ({e2:#}): it is saved there, paused",
                        dst.name, src.name
                    ))),
                }
            }
        }
    }

    async fn copy_volume(
        &self,
        host: &Host,
        vm: &Vm,
        vol: &Volume,
        target: &str,
    ) -> Result<Option<String>> {
        match self.target(host)? {
            Target::Agent(a) => {
                let req = CopyReq {
                    host: host.clone(),
                    vm: vm.clone(),
                    vol: vol.clone(),
                    target: target.to_string(),
                };
                let r: CopyResp = self.call(&a, "copy-volume", &req).await?;
                Ok(r.progress)
            }
            Target::Local(h) => self.local.copy_volume(&h, vm, vol, target).await,
        }
    }

    async fn attach_volume(&self, host: &Host, vm: &Vm, vol: &Volume) -> Result<String> {
        match self.target(host)? {
            Target::Agent(a) => {
                let req = AttachReq {
                    host: host.clone(),
                    vm: vm.clone(),
                    vol: vol.clone(),
                };
                let r: TargetResp = self.call(&a, "attach-volume", &req).await?;
                Ok(r.target)
            }
            Target::Local(h) => self.local.attach_volume(&h, vm, vol).await,
        }
    }

    async fn detach_volume(&self, host: &Host, vol: &Volume, att: &Attachment) -> Result<()> {
        match self.target(host)? {
            Target::Agent(a) => {
                let req = DetachReq {
                    host: host.clone(),
                    vol: vol.clone(),
                    att: att.clone(),
                };
                self.call::<_, Empty>(&a, "detach-volume", &req)
                    .await
                    .map(drop)
            }
            Target::Local(h) => self.local.detach_volume(&h, vol, att).await,
        }
    }
}

// ---------- agent side ----------

pub struct AgentApi<H = Virsh> {
    pub hv: Arc<H>,
    pub cfg: Arc<Config>,
    /// This box's MAC fence (mesh/fence.rs).
    pub fence: Option<FenceHook>,
}

impl<H> Clone for AgentApi<H> {
    fn clone(&self) -> Self {
        Self {
            hv: self.hv.clone(),
            cfg: self.cfg.clone(),
            fence: self.fence.clone(),
        }
    }
}

impl<H> AgentApi<H> {
    fn expect(&self, vm: &Vm, why: Expect) {
        if let Some(f) = &self.fence {
            f(&vm.mac(), why);
        }
    }
}

/// `/agent/*`, mounted under `/v1` on every box, inside the auth layer and
/// outside the leader forward.
pub fn router<H: Hypervisor>(api: AgentApi<H>) -> Router {
    Router::new()
        .route("/agent/inventory", post(inventory::<H>))
        .route("/agent/abe-utilization", post(abe_utilization::<H>))
        .route("/agent/refresh-endpoints", post(refresh_endpoints::<H>))
        .route("/agent/state", post(state::<H>))
        .route("/agent/prepare-disks", post(prepare_disks::<H>))
        .route("/agent/provision", post(provision::<H>))
        .route("/agent/start", post(start::<H>))
        .route("/agent/shutdown", post(shutdown::<H>))
        .route("/agent/reboot", post(reboot::<H>))
        .route("/agent/destroy", post(destroy::<H>))
        // The same handler: the VM it gets says what to keep.
        .route("/agent/destroy-keeping-disks", post(destroy::<H>))
        .route("/agent/addresses", post(addresses::<H>))
        .route("/agent/tap-owners", post(tap_owners::<H>))
        .route("/agent/migrate", post(migrate::<H>))
        .route("/agent/expect", post(expect::<H>))
        .route("/agent/attach-volume", post(attach_volume::<H>))
        .route("/agent/detach-volume", post(detach_volume::<H>))
        .route("/agent/copy-volume", post(copy_volume::<H>))
        .route("/agent/move-out", post(move_out::<H>))
        .route("/agent/move-state", post(move_state::<H>))
        .route(
            "/agent/move-in",
            post(move_in::<H>).layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .route("/agent/move-back", post(move_back::<H>))
        .route("/agent/move-done", post(move_done::<H>))
        .route("/agent/image/{name}", get(image::<H>))
        .with_state(api)
}

type R<T> = Result<Json<T>, ApiErr>;

fn err(e: anyhow::Error) -> ApiErr {
    ApiErr::internal(format!("{e:#}"))
}

/// The host a request names, as this box drives it, if it is one of this
/// box's own `[[hosts]]`. The leader only ever sends an agent the records
/// that box registered; anything else would run another box's VM here
/// (xdebbie#64), so it is refused (409) before libvirt is touched.
fn own(cfg: &Config, host: &Host) -> Result<Host, ApiErr> {
    if !is_mine(cfg, &host.name) {
        return Err(ApiErr::refused(format!(
            "host {} is not one of this box's [[hosts]]; refusing (xdebbie#64)",
            host.name
        )));
    }
    Ok(localize(cfg, host))
}

async fn inventory<H: Hypervisor>(
    State(a): State<AgentApi<H>>,
    Json(q): Json<HostReq>,
) -> R<Capacity> {
    a.hv.inventory(&own(&a.cfg, &q.host)?)
        .await
        .map(Json)
        .map_err(err)
}
async fn abe_utilization<H: Hypervisor>(
    State(a): State<AgentApi<H>>,
    Json(q): Json<HostReq>,
) -> R<AbeResp> {
    let capacity =
        a.hv.abe_utilization(&own(&a.cfg, &q.host)?)
            .await
            .map_err(err)?;
    Ok(Json(AbeResp { capacity }))
}
async fn refresh_endpoints<H: Hypervisor>(
    State(a): State<AgentApi<H>>,
    Json(mut q): Json<RefreshReq>,
) -> R<RefreshResp> {
    let changed =
        a.hv.refresh_endpoints(&own(&a.cfg, &q.host)?, &mut q.disks)
            .await
            .map_err(err)?;
    Ok(Json(RefreshResp {
        disks: q.disks,
        changed,
    }))
}
async fn state<H: Hypervisor>(State(a): State<AgentApi<H>>, Json(q): Json<VmReq>) -> R<StateResp> {
    let state =
        a.hv.state(&own(&a.cfg, &q.host)?, &q.vm)
            .await
            .map_err(err)?;
    Ok(Json(StateResp { state }))
}
async fn prepare_disks<H: Hypervisor>(
    State(a): State<AgentApi<H>>,
    Json(mut q): Json<DisksReq>,
) -> R<DisksResp> {
    let r =
        a.hv.prepare_disks(&own(&a.cfg, &q.host)?, &q.vm, &mut q.disks)
            .await;
    Ok(Json(DisksResp {
        disks: q.disks,
        error: r.err().map(|e| format!("{e:#}")),
    }))
}
async fn provision<H: Hypervisor>(State(a): State<AgentApi<H>>, Json(q): Json<VmReq>) -> R<Empty> {
    a.hv.provision(&own(&a.cfg, &q.host)?, &q.vm)
        .await
        .map_err(err)?;
    Ok(Json(Empty {}))
}
async fn start<H: Hypervisor>(State(a): State<AgentApi<H>>, Json(q): Json<VmReq>) -> R<Empty> {
    let h = own(&a.cfg, &q.host)?;
    a.expect(&q.vm, Expect::Arriving);
    a.hv.start(&h, &q.vm).await.map_err(err)?;
    Ok(Json(Empty {}))
}
async fn shutdown<H: Hypervisor>(
    State(a): State<AgentApi<H>>,
    Json(q): Json<ShutdownReq>,
) -> R<Empty> {
    a.hv.shutdown(&own(&a.cfg, &q.host)?, &q.vm, q.force)
        .await
        .map_err(err)?;
    Ok(Json(Empty {}))
}
async fn reboot<H: Hypervisor>(State(a): State<AgentApi<H>>, Json(q): Json<VmReq>) -> R<Empty> {
    a.hv.reboot(&own(&a.cfg, &q.host)?, &q.vm)
        .await
        .map_err(err)?;
    Ok(Json(Empty {}))
}
async fn destroy<H: Hypervisor>(State(a): State<AgentApi<H>>, Json(q): Json<VmReq>) -> R<Empty> {
    a.hv.destroy(&own(&a.cfg, &q.host)?, &q.vm)
        .await
        .map_err(err)?;
    Ok(Json(Empty {}))
}
async fn addresses<H: Hypervisor>(
    State(a): State<AgentApi<H>>,
    Json(q): Json<VmReq>,
) -> R<Vec<Address>> {
    a.hv.addresses(&own(&a.cfg, &q.host)?, &q.vm)
        .await
        .map(Json)
        .map_err(err)
}
async fn tap_owners<H: Hypervisor>(
    State(a): State<AgentApi<H>>,
    Json(q): Json<HostReq>,
) -> R<HashMap<String, String>> {
    a.hv.tap_owners(&own(&a.cfg, &q.host)?)
        .await
        .map(Json)
        .map_err(err)
}
async fn migrate<H: Hypervisor>(
    State(a): State<AgentApi<H>>,
    Json(q): Json<MigrateReq>,
) -> R<Empty> {
    let src = own(&a.cfg, &q.src)?;
    a.expect(&q.vm, Expect::Leaving);
    a.hv.migrate(&src, &q.dst, &q.vm).await.map_err(err)?;
    Ok(Json(Empty {}))
}
/// A VM is about to arrive here (the leader asks before a migration).
async fn expect<H: Hypervisor>(State(a): State<AgentApi<H>>, Json(q): Json<ExpectReq>) -> R<Empty> {
    own(&a.cfg, &q.host)?;
    a.expect(&q.vm, q.why);
    Ok(Json(Empty {}))
}
async fn attach_volume<H: Hypervisor>(
    State(a): State<AgentApi<H>>,
    Json(q): Json<AttachReq>,
) -> R<TargetResp> {
    let target =
        a.hv.attach_volume(&own(&a.cfg, &q.host)?, &q.vm, &q.vol)
            .await
            .map_err(err)?;
    Ok(Json(TargetResp { target }))
}
async fn copy_volume<H: Hypervisor>(
    State(a): State<AgentApi<H>>,
    Json(q): Json<CopyReq>,
) -> R<CopyResp> {
    let progress =
        a.hv.copy_volume(&own(&a.cfg, &q.host)?, &q.vm, &q.vol, &q.target)
            .await
            .map_err(err)?;
    Ok(Json(CopyResp { progress }))
}
async fn move_out<H: Hypervisor>(
    State(a): State<AgentApi<H>>,
    Json(q): Json<MoveReq>,
) -> R<crate::fenced::Pins> {
    let host = own(&a.cfg, &q.host)?;
    a.expect(&q.vm, Expect::Leaving);
    let path = crate::libvirt::move_state_path(&a.cfg.state_file, &q.vm);
    let pins =
        a.hv.move_out(&host, &q.vm, &q.vols, &path)
            .await
            .map_err(err)?;
    Ok(Json(pins))
}
/// The saved memory of a VM moving out, streamed to the leader.
async fn move_state<H: Hypervisor>(
    State(a): State<AgentApi<H>>,
    Json(q): Json<MoveReq>,
) -> Result<axum::response::Response, ApiErr> {
    own(&a.cfg, &q.host)?;
    let path = crate::libvirt::move_state_path(&a.cfg.state_file, &q.vm);
    let f = tokio::fs::File::open(&path)
        .await
        .map_err(|e| ApiErr::internal(format!("{}: {e}", path.display())))?;
    let body = axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(f));
    Ok(axum::response::Response::new(body))
}
/// A base image, for a box that lacks it (images.rs).
async fn image<H: Hypervisor>(
    State(a): State<AgentApi<H>>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Result<axum::response::Response, ApiErr> {
    let r = async {
        let name = crate::images::name(&name)?;
        let host = a.cfg.hosts.first().context("no [[hosts]] here")?;
        let (path, format) = a.hv.image_source(host, name).await?;
        crate::images::send(&path, format).await
    };
    r.await.map_err(err)
}
/// The saved memory of a VM moving in (the body), its [`MoveReq`] in the
/// [`MOVE_HEADER`] header.
async fn move_in<H: Hypervisor>(
    State(a): State<AgentApi<H>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Body,
) -> R<Empty> {
    use futures::TryStreamExt;
    let q: MoveReq = headers
        .get(MOVE_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| serde_json::from_str(v).ok())
        .ok_or_else(|| ApiErr::internal(format!("move-in without a valid {MOVE_HEADER} header")))?;
    let host = own(&a.cfg, &q.host)?;
    a.expect(&q.vm, Expect::Arriving);
    let path = crate::libvirt::move_state_path(&a.cfg.state_file, &q.vm);
    let stream = Box::pin(body.into_data_stream().map_err(std::io::Error::other));
    write_stream(&path, stream).await.map_err(err)?;
    a.hv.move_in(&host, &q.vm, &q.vols, &q.pins, &path)
        .await
        .map_err(err)?;
    Ok(Json(Empty {}))
}
/// The source takes a VM back from the saved memory it kept.
async fn move_back<H: Hypervisor>(
    State(a): State<AgentApi<H>>,
    Json(q): Json<MoveReq>,
) -> R<Empty> {
    let host = own(&a.cfg, &q.host)?;
    let path = crate::libvirt::move_state_path(&a.cfg.state_file, &q.vm);
    a.hv.move_in(&host, &q.vm, &q.vols, &Default::default(), &path)
        .await
        .map_err(err)?;
    Ok(Json(Empty {}))
}
async fn move_done<H: Hypervisor>(
    State(a): State<AgentApi<H>>,
    Json(q): Json<MoveReq>,
) -> R<Empty> {
    let host = own(&a.cfg, &q.host)?;
    let path = crate::libvirt::move_state_path(&a.cfg.state_file, &q.vm);
    a.hv.move_done(&host, &q.vm, &path).await.map_err(err)?;
    Ok(Json(Empty {}))
}
async fn detach_volume<H: Hypervisor>(
    State(a): State<AgentApi<H>>,
    Json(q): Json<DetachReq>,
) -> R<Empty> {
    a.hv.detach_volume(&own(&a.cfg, &q.host)?, &q.vol, &q.att)
        .await
        .map_err(err)?;
    Ok(Json(Empty {}))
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

    fn cfg_with(hosts: Vec<Host>) -> Config {
        let mut c: Config = toml::from_str("").unwrap();
        c.hosts = hosts;
        c
    }

    #[test]
    fn localize_prefers_the_local_config_entry() {
        let cfg = cfg_with(vec![host("box0", "qemu:///system", None)]);
        let sent = host(
            "box0",
            "qemu+tls://10.23.0.1/system",
            Some("https://box0:23443"),
        );
        let h = localize(&cfg, &sent);
        assert_eq!(h.uri, "qemu:///system");
        assert_eq!(h.agent.as_deref(), Some("https://box0:23443"));
    }

    #[test]
    fn localize_falls_back_to_the_system_uri() {
        let cfg = cfg_with(vec![]);
        assert_eq!(
            localize(&cfg, &host("x", "qemu+tls://10.23.0.1/system", None)).uri,
            "qemu:///system"
        );
        assert_eq!(
            localize(&cfg, &host("x", "qemu+ssh://xdebbie@srv5/system", None)).uri,
            "qemu+ssh://xdebbie@srv5/system"
        );
    }

    #[test]
    fn same_url_ignores_trailing_slash_and_case() {
        assert!(same_url("https://Box0:23443/", "https://box0:23443"));
        assert!(!same_url("https://box0:23443", "https://box1:23443"));
    }

    /// Records every call; `state` answers Running for domains it provisioned.
    #[derive(Default)]
    struct Fake {
        calls: std::sync::Mutex<Vec<String>>,
        doms: std::sync::Mutex<std::collections::BTreeSet<String>>,
        /// What `move_out` hands off; the pins each `move_in` got.
        hand_off: crate::fenced::Pins,
        pins_in: std::sync::Mutex<Vec<crate::fenced::Pins>>,
        fail_move_in: bool,
    }
    impl Fake {
        fn log(&self, host: &Host, what: &str) {
            self.calls
                .lock()
                .unwrap()
                .push(format!("{what}@{}:{}", host.name, host.uri));
        }
    }
    impl Hypervisor for Fake {
        async fn inventory(&self, h: &Host) -> Result<Capacity> {
            self.log(h, "inventory");
            Ok(Capacity {
                cpus: 8,
                memory_mib: 4096,
                disk_free_gib: 77,
            })
        }
        async fn abe_utilization(&self, h: &Host) -> Result<Option<AbeCapacity>> {
            self.log(h, "abe_utilization");
            Ok(h.abe.as_ref().map(|_| AbeCapacity {
                thin: true,
                bytes: 100 << 30,
                used_bytes: 10 << 30,
                free_bytes: 90 << 30,
                provisioned_bytes: 30 << 30,
                data_percent: 10.0,
                metadata_percent: None,
                tls: true,
                seen: chrono::Utc::now(),
            }))
        }
        async fn refresh_endpoints(&self, h: &Host, disks: &mut Vec<Disk>) -> Result<bool> {
            self.log(h, "refresh_endpoints");
            let mut changed = false;
            for d in disks.iter_mut().filter(|d| d.port == "4420") {
                d.port = "4421".into();
                changed = true;
            }
            Ok(changed)
        }
        async fn state(&self, h: &Host, v: &Vm) -> Result<Option<DomState>> {
            self.log(h, "state");
            Ok(self
                .doms
                .lock()
                .unwrap()
                .contains(&v.domain_name())
                .then_some(DomState::Running))
        }
        async fn prepare_disks(&self, h: &Host, _: &Vm, disks: &mut Vec<Disk>) -> Result<()> {
            self.log(h, "prepare_disks");
            let d: Disk = serde_json::from_value(serde_json::json!({
                "role": "root", "server": "https://10.22.1.1:2", "traddr": "10.22.1.1", "port": "4420",
                "id": "0123456789abcdef0123456789abcdef", "bytes": 1u64 << 30, "populated": true
            }))
            .unwrap();
            disks.push(d);
            bail!("second disk failed")
        }
        async fn provision(&self, h: &Host, v: &Vm) -> Result<()> {
            self.log(h, "provision");
            self.doms.lock().unwrap().insert(v.domain_name());
            Ok(())
        }
        async fn start(&self, h: &Host, _: &Vm) -> Result<()> {
            self.log(h, "start");
            Ok(())
        }
        async fn shutdown(&self, h: &Host, _: &Vm, force: bool) -> Result<()> {
            self.log(h, if force { "shutdown!" } else { "shutdown" });
            Ok(())
        }
        async fn reboot(&self, h: &Host, _: &Vm) -> Result<()> {
            self.log(h, "reboot");
            bail!("no such domain")
        }
        async fn destroy(&self, h: &Host, v: &Vm) -> Result<()> {
            self.log(
                h,
                if v.keep_disks {
                    "destroy-keep"
                } else {
                    "destroy"
                },
            );
            self.doms.lock().unwrap().remove(&v.domain_name());
            Ok(())
        }
        async fn addresses(&self, h: &Host, _: &Vm) -> Result<Vec<Address>> {
            self.log(h, "addresses");
            Ok(vec![Address {
                kind: "InternalIP".into(),
                address: "10.23.1.5".into(),
            }])
        }
        async fn tap_owners(&self, h: &Host) -> Result<HashMap<String, String>> {
            self.log(h, "tap_owners");
            Ok(HashMap::from([("vnet3".to_string(), "xd-abc".to_string())]))
        }
        async fn migrate(&self, s: &Host, d: &Host, _: &Vm) -> Result<()> {
            self.log(s, &format!("migrate->{}", d.name));
            Ok(())
        }
        async fn attach_volume(&self, h: &Host, _: &Vm, _: &Volume) -> Result<String> {
            self.log(h, "attach_volume");
            Ok("vdd".into())
        }
        async fn detach_volume(&self, h: &Host, _: &Volume, _: &Attachment) -> Result<()> {
            self.log(h, "detach_volume");
            Ok(())
        }
        async fn move_out(
            &self,
            h: &Host,
            _: &Vm,
            _: &[Volume],
            state: &std::path::Path,
        ) -> Result<crate::fenced::Pins> {
            self.log(h, "move_out");
            std::fs::create_dir_all(state.parent().unwrap())?;
            std::fs::write(state, b"memory")?;
            Ok(self.hand_off.clone())
        }
        async fn move_in(
            &self,
            h: &Host,
            _: &Vm,
            _: &[Volume],
            pins: &crate::fenced::Pins,
            state: &std::path::Path,
        ) -> Result<()> {
            self.log(h, "move_in");
            assert_eq!(std::fs::read(state)?, b"memory");
            self.pins_in.lock().unwrap().push(pins.clone());
            if self.fail_move_in {
                bail!("no room here");
            }
            Ok(())
        }
        async fn move_done(&self, h: &Host, _: &Vm, state: &std::path::Path) -> Result<()> {
            self.log(h, "move_done");
            std::fs::remove_file(state)?;
            Ok(())
        }
    }

    /// Serve `fake` as box `name`'s agent; its state files under `dir`.
    async fn serve_box(fake: Arc<Fake>, name: &str, dir: &std::path::Path) -> String {
        let cfg: Config = toml::from_str(&format!(
            "state_file = '{}/state.json'\n[[hosts]]\nname = '{name}'\nuri = 'qemu:///system'\nstorage_pool = 'abe'\nbridge = 'virbr-xdebbie'",
            dir.display()
        ))
        .unwrap();
        let app = Router::new().nest(
            "/v1",
            router(AgentApi {
                hv: fake,
                cfg: Arc::new(cfg),
                fence: None,
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        url
    }

    /// The source's hand-off reaches the destination through the leader:
    /// it claims at exactly those epochs. The way back claims unpinned.
    #[tokio::test]
    async fn a_move_hands_the_released_epochs_to_the_destination() {
        let (t1, t2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let pins = crate::fenced::Pins::from([("0123456789abcdef0123456789abcdef".to_string(), 8)]);
        let src = Arc::new(Fake {
            hand_off: pins.clone(),
            ..Default::default()
        });
        let dst = Arc::new(Fake::default());
        let (u1, u2) = (
            serve_box(src.clone(), "box1", t1.path()).await,
            serve_box(dst.clone(), "box2", t2.path()).await,
        );
        let d = Dispatch {
            local: Arc::new(Fake::default()),
            cfg: Arc::new(toml::from_str("state_file = 'unused'").unwrap()),
            http: reqwest::Client::new(),
            tokens: None,
            me: "http://leader:23443".into(),
            link: None,
            fence: None,
        };
        let (h1, h2) = (
            host("box1", "qemu+tls://10.23.1.1/system", Some(&u1)),
            host("box2", "qemu+tls://10.23.1.2/system", Some(&u2)),
        );
        let v = vm("w1-md-abc");
        d.move_vm(&h1, &h2, &v, &[]).await.unwrap();
        assert_eq!(*dst.pins_in.lock().unwrap(), vec![pins.clone()]);
        assert!(src.pins_in.lock().unwrap().is_empty(), "no way back needed");

        // the destination fails: the source takes it back, unpinned
        let bad = Arc::new(Fake {
            fail_move_in: true,
            ..Default::default()
        });
        let t3 = tempfile::tempdir().unwrap();
        let h3 = host(
            "box3",
            "qemu+tls://10.23.1.3/system",
            Some(&serve_box(bad.clone(), "box3", t3.path()).await),
        );
        let e = d.move_vm(&h1, &h3, &v, &[]).await.unwrap_err();
        assert!(format!("{e:#}").contains("runs on box1 again"), "{e:#}");
        assert_eq!(*bad.pins_in.lock().unwrap(), vec![pins]);
        let left = crate::libvirt::move_state_path(&t3.path().join("state.json"), &v);
        assert!(!left.exists(), "the failed box keeps no copy");
        assert_eq!(
            *src.pins_in.lock().unwrap(),
            vec![crate::fenced::Pins::new()]
        );
    }

    fn vm(name: &str) -> Vm {
        serde_json::from_value(serde_json::json!({
            "id": "11111111-2222-3333-4444-555555555555",
            "spec": {"name": name, "image": "debian-13", "vcpus": 1, "memoryMib": 512, "diskGib": 10},
            "phase": "Pending", "power": "On",
            "created": "2026-01-01T00:00:00Z", "updated": "2026-01-01T00:00:00Z"
        }))
        .unwrap()
    }

    /// The leader (an empty config: it owns no host) drives a host whose
    /// agent is a fake box behind the real router; the fake sees every call
    /// with its own local URI, and results and errors come back intact.
    #[tokio::test]
    async fn every_call_round_trips_through_the_agent() {
        let fake = Arc::new(Fake::default());
        let box1_cfg: Config = toml::from_str(
            "state_file = 'unused'\n[[hosts]]\nname = 'box1'\nuri = 'qemu:///system'\nstorage_pool = 'abe'\nbridge = 'virbr-xdebbie'",
        )
        .unwrap();
        let app = Router::new().nest(
            "/v1",
            router(AgentApi {
                hv: fake.clone(),
                cfg: Arc::new(box1_cfg),
                fence: None,
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let agent_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let d = Dispatch {
            local: Arc::new(Fake::default()),
            cfg: Arc::new(toml::from_str("state_file = 'unused'").unwrap()),
            http: reqwest::Client::new(),
            tokens: None,
            me: "http://leader:23443".into(),
            link: None,
            fence: None,
        };
        // What the leader's store holds for box1: the registrar's remote view.
        let h = host("box1", "qemu+tls://10.23.1.1/system", Some(&agent_url));
        let v = vm("w1-cp-abc");

        let cap = d.inventory(&h).await.unwrap();
        assert_eq!(cap.disk_free_gib, 77);
        // the ABE reading comes from the agent too (0.16.5 left it on the
        // trait default and every host's capacity went stale)
        assert_eq!(d.abe_utilization(&h).await.unwrap(), None);
        let mut with_abe = h.clone();
        with_abe.abe = Some("https://10.22.1.1:2".into());
        let abe = d.abe_utilization(&with_abe).await.unwrap().unwrap();
        assert!(abe.thin && abe.tls && abe.bytes == 100 << 30);
        assert_eq!(d.state(&h, &v).await.unwrap(), None);
        d.provision(&h, &v).await.unwrap();
        assert_eq!(d.state(&h, &v).await.unwrap(), Some(DomState::Running));
        d.start(&h, &v).await.unwrap();
        d.shutdown(&h, &v, true).await.unwrap();
        let e = d.reboot(&h, &v).await.unwrap_err().to_string();
        assert!(e.contains("no such domain") && e.contains("reboot"), "{e}");
        assert_eq!(d.addresses(&h, &v).await.unwrap()[0].address, "10.23.1.5");
        assert_eq!(d.tap_owners(&h).await.unwrap()["vnet3"], "xd-abc");
        let dst = host("box2", "qemu+tls://192.0.2.2/system", None);
        d.migrate(&h, &dst, &v).await.unwrap();
        let vol: Volume = serde_json::from_value(serde_json::json!({
            "id": "fedcba9876543210fedcba9876543210", "name": "data", "server": "https://10.22.1.1:2",
            "traddr": "10.22.1.1", "port": "4420", "bytes": 1u64 << 30,
            "created": "2026-01-01T00:00:00Z", "updated": "2026-01-01T00:00:00Z"
        }))
        .unwrap();
        assert_eq!(d.attach_volume(&h, &v, &vol).await.unwrap(), "vdd");
        let att: Attachment = serde_json::from_value(
            serde_json::json!({"vm": v.id, "host": "box1", "target": "vdd"}),
        )
        .unwrap();
        d.detach_volume(&h, &vol, &att).await.unwrap();
        // partial progress survives a failed prepare_disks
        let mut disks = vec![];
        let e = d
            .prepare_disks(&h, &v, &mut disks)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(e, "second disk failed");
        assert_eq!(disks.len(), 1);
        // endpoints are refreshed where the disks are connected
        assert!(d.refresh_endpoints(&h, &mut disks).await.unwrap());
        assert_eq!(disks[0].port, "4421");
        assert!(!d.refresh_endpoints(&h, &mut disks).await.unwrap());
        d.destroy(&h, &v).await.unwrap();
        assert_eq!(d.state(&h, &v).await.unwrap(), None);

        let calls = fake.calls.lock().unwrap().clone();
        assert!(
            calls.iter().all(|c| c.ends_with("@box1:qemu:///system")),
            "{calls:?}"
        );
        assert_eq!(calls[0], "inventory@box1:qemu:///system");
        assert!(calls.contains(&"shutdown!@box1:qemu:///system".to_string()));
        assert!(calls.contains(&"migrate->box2@box1:qemu:///system".to_string()));
        // the leader's own driver saw nothing
        assert!(d.local.calls.lock().unwrap().is_empty());
    }

    /// A delete that keeps the disks reaches an agent that knows how; an
    /// agent from before `keep_disks` (no such route) is never asked, since
    /// it would delete them, and the error says to upgrade it.
    #[tokio::test]
    async fn a_delete_keeping_disks_needs_an_agent_that_can() {
        let fake = Arc::new(Fake::default());
        let cfg: Config = toml::from_str(
            "state_file = 'unused'\n[[hosts]]\nname = 'box1'\nuri = 'qemu:///system'\nstorage_pool = 'p'\nbridge = 'b'",
        )
        .unwrap();
        let api = AgentApi {
            hv: fake.clone(),
            cfg: Arc::new(cfg),
            fence: None,
        };
        let full = router(api.clone());
        let old = Router::new()
            .route("/agent/destroy", post(destroy::<Fake>))
            .with_state(api);
        let d = Dispatch {
            local: Arc::new(Fake::default()),
            cfg: Arc::new(toml::from_str("state_file = 'unused'").unwrap()),
            http: reqwest::Client::new(),
            tokens: None,
            me: "http://leader:23443".into(),
            link: None,
            fence: None,
        };
        let mut v = vm("w1");
        v.keep_disks = true;
        let h = host(
            "box1",
            "qemu+tls://192.0.2.1/system",
            Some(&serve(old).await),
        );
        let e = d.destroy(&h, &v).await.unwrap_err().to_string();
        assert!(e.contains("box1 cannot keep disks yet: upgrade"), "{e}");
        assert!(
            fake.calls.lock().unwrap().is_empty(),
            "the old agent deleted nothing"
        );
        let h = host(
            "box1",
            "qemu+tls://192.0.2.1/system",
            Some(&serve(full).await),
        );
        d.destroy(&h, &v).await.unwrap();
        assert_eq!(
            fake.calls.lock().unwrap().as_slice(),
            ["destroy-keep@box1:qemu:///system"]
        );
    }

    /// Serve an agent router on a loopback port; its URL.
    async fn serve(r: Router) -> String {
        let app = Router::new().nest("/v1", r);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    /// A host whose agent is this box, or that has none, is driven locally.
    /// xdebbie issue #64 (2026-11-28): a two-box cluster ran duplicates of the
    /// leader's seven VMs on the other box. The first leader (box0) never
    /// registers itself, so its own record stays as its config wrote it:
    /// `qemu:///system`, no agent. Every follower mirrors that record as it
    /// is. When box5 then won an election (box0's heartbeats were lost while
    /// box5 thrashed on memory), its Dispatch drove "box0" directly, and
    /// `qemu:///system` on box5 is box5's own libvirt: box0's VMs were
    /// provisioned and started there, beside the real ones on box0.
    ///
    /// A host record that means "this machine's libvirt" but names another
    /// box must never reach the local hypervisor ([`Dispatch::target`]).
    #[tokio::test]
    async fn split_brain_another_boxs_local_record_is_never_driven_here() {
        let local = Arc::new(Fake::default());
        // box5, as simplyaviary was: its own [[hosts]] entry only
        let d = Dispatch {
            local: local.clone(),
            cfg: Arc::new(
                toml::from_str(
                    "state_file = 'unused'\n[[hosts]]\nname = 'box5'\nuri = 'qemu:///system'",
                )
                .unwrap(),
            ),
            http: reqwest::Client::new(),
            tokens: None,
            me: "https://box5:23443".into(),
            link: None,
            fence: None,
        };
        // box0's record as box5 mirrored it from box0 (the old leader)
        let box0 = host("box0", "qemu:///system", None);
        let v = vm("eyrie-5");
        let provisioned = d.provision(&box0, &v).await;
        let started = d.start(&box0, &v).await;
        let calls = local.calls.lock().unwrap().clone();
        assert!(
            calls.is_empty(),
            "box0's VM reached box5's own libvirt: {calls:?}"
        );
        assert!(
            provisioned.is_err() && started.is_err(),
            "driving box0 from box5 must be refused, not done here"
        );
    }

    fn box5() -> Dispatch<Fake> {
        Dispatch {
            local: Arc::new(Fake::default()),
            cfg: Arc::new(
                toml::from_str(
                    "state_file = 'unused'\n[[hosts]]\nname = 'box5'\nuri = 'qemu:///system'",
                )
                .unwrap(),
            ),
            http: reqwest::Client::new(),
            tokens: None,
            me: "https://box5:23443".into(),
            link: None,
            fence: None,
        }
    }

    /// Every op is refused for such a record, and the error names the
    /// cause, so `xdctl vm ls` shows why nothing happens.
    #[tokio::test]
    async fn every_op_on_another_boxs_local_record_is_refused_with_the_cause() {
        let d = box5();
        let box0 = host("box0", "qemu:///system", None);
        let v = vm("vm-5");
        let want = "host box0's record points at this box's own libvirt; refusing (xdebbie#64)";
        let mut disks = vec![];
        let errs = vec![
            d.inventory(&box0).await.unwrap_err(),
            d.abe_utilization(&box0).await.unwrap_err(),
            d.refresh_endpoints(&box0, &mut disks).await.unwrap_err(),
            d.state(&box0, &v).await.unwrap_err(),
            d.prepare_disks(&box0, &v, &mut disks).await.unwrap_err(),
            d.provision(&box0, &v).await.unwrap_err(),
            d.start(&box0, &v).await.unwrap_err(),
            d.shutdown(&box0, &v, true).await.unwrap_err(),
            d.reboot(&box0, &v).await.unwrap_err(),
            d.destroy(&box0, &v).await.unwrap_err(),
            d.addresses(&box0, &v).await.unwrap_err(),
            d.tap_owners(&box0).await.unwrap_err(),
            d.migrate(&box0, &host("box5", "qemu:///system", None), &v)
                .await
                .unwrap_err(),
        ];
        for e in errs {
            assert_eq!(e.to_string(), want);
        }
        // localhost spelled out is the same machine
        let e = d
            .start(&host("box0", "qemu+tcp://localhost/system", None), &v)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("this box's own libvirt"), "{e}");
        assert!(d.local.calls.lock().unwrap().is_empty());
    }

    /// The mirror's mark, and a record that names this daemon as agent
    /// under a name this box does not have, are refused too.
    #[tokio::test]
    async fn unusable_and_misattributed_records_are_refused() {
        let d = box5();
        let v = vm("vm-5");
        let mut marked = host(
            "box0",
            "qemu+tls://10.23.0.1/system",
            Some("https://box0:23443"),
        );
        marked.unusable = Some("mirrored with a local URI".into());
        let e = d.start(&marked, &v).await.unwrap_err().to_string();
        assert!(
            e.contains("marked unusable") && e.contains("xdebbie#64"),
            "{e}"
        );
        let e = d
            .start(
                &host(
                    "box0",
                    "qemu+tls://10.23.0.1/system",
                    Some("https://box5:23443"),
                ),
                &v,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("not one of this box's [[hosts]]"), "{e}");
        assert!(d.local.calls.lock().unwrap().is_empty());
    }

    /// An agentless record with a remote URI is driven over that URI as
    /// written: a `qemu+tls://` URI of another machine is no longer turned
    /// into `qemu:///system` here (the same mistake as #64, by another
    /// road). This box's own record still runs as configured.
    #[tokio::test]
    async fn agentless_remote_records_keep_their_uri() {
        let d = box5();
        let v = vm("w1");
        d.start(&host("srv7", "qemu+tls://192.0.2.7/system", None), &v)
            .await
            .unwrap();
        d.start(
            &host(
                "box5",
                "qemu+tls://10.23.5.1/system",
                Some("https://box5:23443"),
            ),
            &v,
        )
        .await
        .unwrap();
        assert_eq!(
            d.local.calls.lock().unwrap().clone(),
            vec![
                "start@srv7:qemu+tls://192.0.2.7/system",
                "start@box5:qemu:///system"
            ]
        );
    }

    /// The MAC fence hears of a VM before it shows up: the box it starts
    /// on before the start, and both ends of a migration before it (the
    /// destination first, through its agent's `expect`).
    #[tokio::test]
    async fn starts_and_migrations_tell_the_fences_first() {
        type Log = Arc<std::sync::Mutex<Vec<String>>>;
        let log: Log = Arc::default();
        async fn serve(name: &str, log: &Log, fake: Arc<Fake>) -> String {
            let cfg: Config = toml::from_str(&format!(
                "state_file = 'unused'\n[[hosts]]\nname = '{name}'\nuri = 'qemu:///system'"
            ))
            .unwrap();
            let (l, n) = (log.clone(), name.to_string());
            let fence: FenceHook = Arc::new(move |mac: &str, why| {
                l.lock().unwrap().push(format!("{n} {mac} {why:?}"))
            });
            let app = Router::new().nest(
                "/v1",
                router(AgentApi {
                    hv: fake,
                    cfg: Arc::new(cfg),
                    fence: Some(fence),
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            url
        }
        let fake1 = Arc::new(Fake::default());
        let u1 = serve("box1", &log, fake1.clone()).await;
        let u2 = serve("box2", &log, Arc::new(Fake::default())).await;
        let d = Dispatch {
            local: Arc::new(Fake::default()),
            cfg: Arc::new(toml::from_str("state_file = 'unused'").unwrap()),
            http: reqwest::Client::new(),
            tokens: None,
            me: "http://leader:23443".into(),
            link: None,
            fence: None,
        };
        let b1 = host("box1", "qemu+tls://10.23.1.1/system", Some(&u1));
        let b2 = host("box2", "qemu+tls://10.23.2.1/system", Some(&u2));
        let v = vm("w1-cp-abc");
        let mac = v.mac();
        d.start(&b1, &v).await.unwrap();
        d.migrate(&b1, &b2, &v).await.unwrap();
        assert_eq!(
            log.lock().unwrap().clone(),
            vec![
                format!("box1 {mac} Arriving"),
                format!("box2 {mac} Arriving"),
                format!("box1 {mac} Leaving"),
            ]
        );
        assert!(
            fake1
                .calls
                .lock()
                .unwrap()
                .contains(&"migrate->box2@box1:qemu:///system".to_string())
        );
        // A destination that cannot open its fence stops the migration.
        let gone = host(
            "box3",
            "qemu+tls://10.23.3.1/system",
            Some("http://127.0.0.1:9"),
        );
        let e = d.migrate(&b1, &gone, &v).await.unwrap_err().to_string();
        assert!(e.contains("did not open its MAC fence"), "{e}");
    }

    /// The agent side: a request for a host that is not one of this box's
    /// `[[hosts]]` is refused with 409 before libvirt is touched.
    #[tokio::test]
    async fn the_agent_refuses_a_host_that_is_not_its_own() {
        let fake = Arc::new(Fake::default());
        let cfg: Config = toml::from_str(
            "state_file = 'unused'\n[[hosts]]\nname = 'box1'\nuri = 'qemu:///system'",
        )
        .unwrap();
        let app = Router::new().nest(
            "/v1",
            router(AgentApi {
                hv: fake.clone(),
                cfg: Arc::new(cfg),
                fence: None,
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let agent_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let d = Dispatch {
            local: Arc::new(Fake::default()),
            cfg: Arc::new(toml::from_str("state_file = 'unused'").unwrap()),
            http: reqwest::Client::new(),
            tokens: None,
            me: "http://leader:23443".into(),
            link: None,
            fence: None,
        };
        // a record that names box1's daemon as agent for another box
        let wrong = host("box0", "qemu+tls://10.23.0.1/system", Some(&agent_url));
        let e = d.start(&wrong, &vm("vm-5")).await.unwrap_err().to_string();
        assert!(
            e.contains("409") && e.contains("host box0 is not one of this box's [[hosts]]"),
            "{e}"
        );
        assert!(fake.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn own_and_agentless_hosts_stay_local() {
        let local = Arc::new(Fake::default());
        let d = Dispatch {
            local: local.clone(),
            cfg: Arc::new(
                toml::from_str(
                    "state_file = 'unused'\n[[hosts]]\nname = 'box0'\nuri = 'qemu:///system'",
                )
                .unwrap(),
            ),
            http: reqwest::Client::new(),
            tokens: None,
            me: "https://box0:23443".into(),
            link: None,
            fence: None,
        };
        // mirrored from a previous leader: remote view of ourselves
        d.inventory(&host(
            "box0",
            "qemu+tls://10.23.0.1/system",
            Some("https://box0:23443/"),
        ))
        .await
        .unwrap();
        d.inventory(&host("srv5", "qemu+ssh://xdebbie@srv5/system", None))
            .await
            .unwrap();
        let calls = local.calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![
                "inventory@box0:qemu:///system",
                "inventory@srv5:qemu+ssh://xdebbie@srv5/system"
            ]
        );
    }
}
