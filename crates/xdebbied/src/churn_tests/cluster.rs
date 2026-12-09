// SPDX-License-Identifier: GPL-3.0-or-later
//! The simulated cluster under churn: per box a real discovery engine on
//! the simulated LAN (discovery/sim.rs), the real API router, reconciler,
//! dispatcher, agent router, mirror and registrar, the real MAC fence
//! bookkeeping (MeshManager), over a fake libvirt (world.rs). Every
//! connection between boxes (agent calls, the mirror's GETs, the
//! registrar's PUTs) is carried in process and fails while the LAN says
//! the two boxes cannot reach each other both ways, or the target's
//! daemon is down.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use tokio::task::JoinHandle;
use tower::ServiceExt;
use xdebbie_core::{Host, Volume};

use super::world::{SimLibvirt, World};
use crate::{
    agent::{AgentApi, AgentLink, Dispatch, FenceHook, HttpLink},
    api::App,
    config::Config,
    discovery::sim::{Lan, SimBox, Spec},
    election::state::ElectionState,
    enroll::Enrollments,
    mesh::{FakeNetOps, MeshManager, fence},
    mirror::Mirror,
    reconcile::Reconciler,
    registrar::{self, Registrar},
    store::{State, Store},
};

/// `host_stale_secs` (the daemon's default).
pub const STALE: Duration = Duration::from_secs(60);
/// How long the other side of a cut needs before it may elect a leader of
/// its own (discovery's `HEARTBEAT_TIMEOUT`): a leader that has not been
/// connected to a majority for longer than this is a minority leader.
pub const TAKEOVER: Duration = Duration::from_secs(5);

/// The routers a box serves while its daemon runs.
#[derive(Clone)]
struct Endpoint {
    url: String,
    api: axum::Router,
    agent: axum::Router,
    leadership: crate::leader::Leadership,
}

/// One machine of the cluster, across daemon restarts.
pub struct Member {
    pub idx: usize,
    pub name: String,
    pub spec: Spec,
    pub cfg: Arc<Config>,
    /// The running daemon, if any.
    pub sim: Option<SimBox>,
    pub store: Store,
    pub mesh: Option<Arc<MeshManager>>,
    tasks: Vec<JoinHandle<()>>,
    /// Removed from the cluster (`DELETE /v1/hosts`): gone for good.
    pub deleted: bool,
    /// The daemon runs (false between a kill and the next start).
    pub up: bool,
    /// When the daemon first started (identity checks).
    pub own_record: Host,
    dir: tempfile::TempDir,
}

impl Member {
    /// Is the daemon running?
    pub fn alive(&self) -> bool {
        self.up
    }
}

/// Shared with the in-process links.
#[derive(Default)]
pub struct Net {
    endpoints: Vec<Option<Endpoint>>,
}

pub struct Cluster {
    pub lan: Lan,
    pub world: Arc<Mutex<World>>,
    pub members: Vec<Member>,
    net: Arc<Mutex<Net>>,
    /// One client for everything that would speak HTTP. Never used to
    /// reach anything: its proxy is a closed local port, so a request
    /// that escaped the in-process links fails at once instead of going
    /// out to a real network.
    http: reqwest::Client,
    /// Per (a, b): when the two last could reach each other both ways.
    pub last_connected: Arc<Mutex<BTreeMap<(usize, usize), tokio::time::Instant>>>,
    monitor: Option<JoinHandle<()>>,
}

pub fn box_cfg(name: &str) -> Arc<Config> {
    Arc::new(
        toml::from_str(&format!(
            "state_file = 'unused'\n\
             [network]\ncidr = '10.23.0.0/24'\n\
             [[hosts]]\nname = '{name}'\nuri = 'qemu:///system'"
        ))
        .unwrap(),
    )
}

/// libvirtd's listen address on box `idx` (its overlay bridge).
pub fn libvirt_addr(idx: usize) -> String {
    format!("10.23.0.{}", idx + 1)
}

impl Cluster {
    pub fn new(lan: Lan) -> Self {
        lan.no_log();
        let http = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all("http://127.0.0.1:9").unwrap())
            .connect_timeout(Duration::from_secs(1))
            .build()
            .unwrap();
        Self {
            lan,
            world: Arc::default(),
            members: vec![],
            net: Arc::default(),
            http,
            last_connected: Arc::default(),
            monitor: None,
        }
    }

    /// A new box joins: its daemon starts with an empty store.
    pub fn add(&mut self, name: &str, rank: u8) -> usize {
        let spec = Spec::new(name, rank).by_address();
        let sim = self.lan.spawn(spec.clone());
        let idx = sim.idx;
        let cfg = box_cfg(name);
        let own = registrar::own_records_at(&cfg, &sim.api_url, &libvirt_addr(idx));
        let m = Member {
            idx,
            name: name.into(),
            spec,
            cfg,
            sim: None,
            store: Store::in_memory(State::default()),
            mesh: None,
            tasks: vec![],
            deleted: false,
            up: false,
            own_record: own[0].clone(),
            dir: tempfile::tempdir().unwrap(),
        };
        assert_eq!(idx, self.members.len());
        self.members.push(m);
        self.net.lock().unwrap().endpoints.push(None);
        self.start(idx, sim, State::default());
        self.ensure_monitor();
        idx
    }

    /// The daemon of box `idx` dies (its VMs keep running).
    pub fn kill(&mut self, idx: usize) {
        let m = &mut self.members[idx];
        for t in m.tasks.drain(..) {
            t.abort();
        }
        if let Some(s) = &m.sim {
            s.kill();
        }
        self.net.lock().unwrap().endpoints[idx] = None;
        m.mesh = None;
        m.up = false;
        // Keep the SimBox (its bus port) until the restart reuses it.
    }

    /// The daemon of box `idx` starts again from the state.json it left.
    pub async fn restart(&mut self, idx: usize) {
        if self.members[idx].up {
            self.kill(idx);
        }
        let m = &mut self.members[idx];
        // What the dead process last persisted, through JSON as a start
        // reads it.
        let st = m.store.read().await;
        let st: State = serde_json::from_slice(&serde_json::to_vec(&st).unwrap()).unwrap();
        let old = m.sim.take().expect("a box that ran");
        m.spec = m.spec.clone().restarted();
        let sim = self.lan.respawn(old, m.spec.clone());
        self.start(idx, sim, st);
    }

    /// The machine loses power and comes back: its VMs stopped, the daemon
    /// restarts, and the second-chance autostart runs (main.rs).
    pub async fn reboot(&mut self, idx: usize) {
        let name = self.members[idx].name.clone();
        self.world.lock().unwrap().power_off(&name);
        self.restart(idx).await;
        // libvirt autostart: every domain defined here, except those the
        // store places on another host (registrar::autostart_elsewhere).
        let st = self.members[idx].store.read().await;
        let skip = registrar::autostart_elsewhere(&st, &name);
        let mut w = self.world.lock().unwrap();
        let defined = w.defined.get(&name).cloned().unwrap_or_default();
        for id in defined {
            if !skip.contains_key(&id.to_string()) {
                let at = self.lan.now();
                let elsewhere: Vec<String> = w
                    .running_on(&id)
                    .into_iter()
                    .filter(|b| *b != name)
                    .collect();
                if !elsewhere.is_empty() {
                    let n = w.name(&id);
                    w.incidents.push((
                        at,
                        "no_twins",
                        format!(
                            "autostart started vm {n} on {name} while it runs on {elsewhere:?}"
                        ),
                        Some(id),
                    ));
                }
                w.running.entry(name.clone()).or_default().insert(id);
            }
        }
    }

    /// Wire and start every task of one daemon incarnation.
    fn start(&mut self, idx: usize, sim: SimBox, mut st: State) {
        let cfg = self.members[idx].cfg.clone();
        let own = registrar::own_records_at(&cfg, &sim.api_url, &libvirt_addr(idx));
        registrar::seed_own_records(&mut st, own);
        let mine = vec![self.members[idx].name.clone()];
        let own0 = fence::Ownership::of(st.vms.values(), &mine);
        let n0 = st.vms.len();
        let store = Store::in_memory(st);
        let dir = self.members[idx].dir.path().to_path_buf();
        let ops = FakeNetOps::new();
        ops.add_bridge("br-int", 1500, "52:54:00:23:00:fe");
        let mesh = MeshManager::new_for_test(Arc::new(ops), dir.join("mesh"), None).unwrap();
        let hook: FenceHook = {
            let mesh = mesh.clone();
            Arc::new(move |mac: &str, why| mesh.fence_expect(mac, why))
        };
        let local = SimLibvirt {
            me: self.members[idx].name.clone(),
            idx,
            caller: Some(idx),
            world: self.world.clone(),
            lan: self.lan.clone(),
        };
        let agent_hv = SimLibvirt {
            caller: None,
            ..local.clone()
        };
        let agent = crate::agent::router(AgentApi {
            hv: Arc::new(agent_hv),
            cfg: cfg.clone(),
            fence: Some(hook.clone()),
        });
        let abe_ledger: crate::reconcile::AbeLedger = Arc::default();
        let app = App {
            store: store.clone(),
            cfg: cfg.clone(),
            token: None,
            mesh: mesh.clone(),
            dhcp: None,
            abe: crate::abe::Client::new(),
            leadership: sim.leadership.clone(),
            http: self.http.clone(),
            enroll: Arc::new(Enrollments::load(dir.join("enroll.json"), None, vec![]).unwrap()),
            volume_names: Arc::default(),
            abe_ledger: abe_ledger.clone(),
            agent: None,
            settings: None,
            client_config: None,
            fenced: None,
            frontdoor: None,
        };
        let api = crate::api::router(app);
        self.net.lock().unwrap().endpoints[idx] = Some(Endpoint {
            url: sim.api_url.clone(),
            api,
            agent,
            leadership: sim.leadership.clone(),
        });

        let http_link = self.http_link(idx);
        let agent_link = self.agent_link(idx);
        let rec = Reconciler {
            store: store.clone(),
            hv: Arc::new(Dispatch {
                local: Arc::new(local),
                cfg: cfg.clone(),
                http: self.http.clone(),
                tokens: None,
                me: sim.api_url.clone(),
                link: Some(agent_link),
                fence: Some(hook),
            }),
            cfg: cfg.clone(),
            mesh: None,
            leadership: sim.leadership.clone(),
            abe_ledger,
            fence: Default::default(),
        };
        let mut tasks = vec![tokio::spawn(rec.run())];
        tasks.push(tokio::spawn(
            Registrar {
                cfg: cfg.clone(),
                leadership: sim.leadership.clone(),
                http: self.http.clone(),
                tokens: None,
                api_url: sim.api_url.clone(),
                libvirt_addr: Some(libvirt_addr(idx)),
                link: Some(http_link.clone()),
            }
            .run(),
        ));
        tasks.push(tokio::spawn(
            Mirror {
                cfg: cfg.clone(),
                store: store.clone(),
                leadership: sim.leadership.clone(),
                http: self.http.clone(),
                tokens: None,
                link: Some(http_link),
            }
            .run(),
        ));
        // The NVMe watch (#70, fenced.rs): every nvme_watch_secs, this
        // box's controllers that nothing here wants (no volume its store
        // attaches here or wants on a VM here) are dropped after the grace,
        // decided by the real `fenced::plan`. "Open": the volume is plugged
        // into a VM that runs here (the guest holds the namespace).
        {
            let (store, world, lan) = (store.clone(), self.world.clone(), self.lan.clone());
            let me = self.members[idx].name.clone();
            let wcfg = cfg.nvme_watch();
            // `plan` works on std's Instant; simulated time on top of a
            // fixed origin keeps it exact.
            let origin = std::time::Instant::now();
            tasks.push(tokio::spawn(async move {
                let mut mem = crate::fenced::Memory::default();
                loop {
                    tokio::time::sleep(wcfg.every).await;
                    let st = store.read().await;
                    let wanted = |id: &str| {
                        st.volumes.get(id).is_some_and(|v| {
                            v.attached.as_ref().is_some_and(|a| a.host == me)
                                || v.attach_to
                                    .and_then(|vm| st.vms.get(&vm))
                                    .is_some_and(|vm| vm.host.as_deref() == Some(&me))
                        })
                    };
                    let w = world.lock().unwrap();
                    // Open: plugged into a VM that runs here.
                    let open = |id: &str| {
                        w.plugged.get(id).is_some_and(|(b, vm)| {
                            *b == me && w.running.get(&me).is_some_and(|r| r.contains(vm))
                        })
                    };
                    let seen: Vec<crate::fenced::Seen> = w
                        .connected
                        .iter()
                        .filter(|(_, b)| b.contains(&me))
                        .map(|(id, _)| crate::fenced::Seen {
                            ctrl: crate::abe::Ctrl {
                                name: id.clone(),
                                transport: "tcp".into(),
                                subsysnqn: id.clone(),
                                state: "live".into(),
                                traddr: "10.22.0.1".into(),
                                port: 4420,
                                namespaces: vec![],
                            },
                            open: open(id),
                            wanted: wanted(id),
                        })
                        .collect();
                    drop(w);
                    let now = origin + lan.now();
                    let acts = crate::fenced::plan(&seen, &mut mem, now, &wcfg, &|_| false);
                    let mut w = world.lock().unwrap();
                    for (id, act) in acts {
                        if act == crate::fenced::Act::DropOrphan
                            && let Some(b) = w.connected.get_mut(&id)
                        {
                            b.remove(&me);
                        }
                    }
                }
            }));
        }
        // main.rs: the fence's ownership every 2 s, the election's VM
        // count every 10 s.
        {
            let (store, mesh) = (store.clone(), mesh.clone());
            mesh.set_fence_ownership(own0);
            tasks.push(tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    let own = fence::Ownership::of(store.read().await.vms.values(), &mine);
                    mesh.set_fence_ownership(own);
                }
            }));
        }
        {
            let (store, n) = (store.clone(), sim.vm_count.clone());
            n.store(n0, std::sync::atomic::Ordering::Relaxed);
            tasks.push(tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    n.store(
                        store.read().await.vms.len(),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
            }));
        }
        let m = &mut self.members[idx];
        m.store = store;
        m.mesh = Some(mesh);
        m.tasks = tasks;
        m.sim = Some(sim);
        m.up = true;
    }

    /// Who is connected to whom, every 250 ms (for "had a majority").
    fn ensure_monitor(&mut self) {
        if let Some(m) = self.monitor.take() {
            m.abort();
        }
        let (lan, lc) = (self.lan.clone(), self.last_connected.clone());
        let n = self.members.len();
        self.monitor = Some(tokio::spawn(async move {
            loop {
                let now = tokio::time::Instant::now();
                {
                    let mut lc = lc.lock().unwrap();
                    for a in 0..n {
                        for b in 0..n {
                            if a == b || lan.connected(a, b) {
                                lc.insert((a, b), now);
                            }
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }));
    }

    /// In-process HTTP from box `from` (see the module notes).
    fn http_link(&self, from: usize) -> HttpLink {
        let (net, lan) = (self.net.clone(), self.lan.clone());
        Arc::new(move |method, url: String, body: Vec<u8>| {
            let (net, lan) = (net.clone(), lan.clone());
            Box::pin(async move { send(&net, &lan, from, method, &url, body).await })
        })
    }

    /// The dispatcher's agent calls from box `from`, logged in the world:
    /// who reached whom (inventory) and who drove what.
    fn agent_link(&self, from: usize) -> AgentLink {
        let (net, lan, world) = (self.net.clone(), self.lan.clone(), self.world.clone());
        Arc::new(move |agent: String, op: String, body: Vec<u8>| {
            let (net, lan, world) = (net.clone(), lan.clone(), world.clone());
            Box::pin(async move {
                let url = format!("{}/v1/agent/{op}", agent.trim_end_matches('/'));
                let parsed: serde_json::Value =
                    serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                let leadership = net.lock().unwrap().endpoints[from]
                    .as_ref()
                    .map(|e| e.leadership.clone());
                let caller_leads = match leadership {
                    Some(l) => l.is_leader().await,
                    None => false,
                };
                let r = send(&net, &lan, from, reqwest::Method::POST, &url, body).await;
                if let Ok((code, _)) = &r
                    && (200..300).contains(code)
                {
                    let to = net
                        .lock()
                        .unwrap()
                        .endpoints
                        .iter()
                        .position(|e| e.as_ref().is_some_and(|e| same(&e.url, &agent)));
                    let mut w = world.lock().unwrap();
                    let at = lan.now();
                    if let Some(to) = to {
                        if op == "inventory" {
                            w.reached.insert((from, to), at);
                        } else if let Some(op) = mutating(&op) {
                            let host = parsed["host"]["name"].as_str().unwrap_or("?").to_string();
                            let vm = parsed["vm"]["id"]
                                .as_str()
                                .and_then(|s| s.parse().ok())
                                .or_else(|| {
                                    parsed["att"]["vm"].as_str().and_then(|s| s.parse().ok())
                                });
                            // The fence, judged from outside: a box drives
                            // another only while it leads, and only once its
                            // own inventory call reached that box within
                            // host_stale_secs.
                            let fresh = w
                                .reached
                                .get(&(from, to))
                                .is_some_and(|t| at.saturating_sub(*t) <= STALE);
                            if !caller_leads || !fresh {
                                let ago = w
                                    .reached
                                    .get(&(from, to))
                                    .map(|t| {
                                        format!("{:.0} s ago", at.saturating_sub(*t).as_secs_f64())
                                    })
                                    .unwrap_or_else(|| "never".into());
                                w.incidents.push((
                                    at,
                                    "drive_only_reached",
                                    format!(
                                        "box{from} ran {op} for host {host} on box{to} (leading: {caller_leads}, its own inventory reached it: {ago})"
                                    ),
                                    vm,
                                ));
                            }
                        }
                    }
                }
                r
            })
        })
    }

    // ---------- the network ----------

    /// Box indexes of everyone not deleted.
    pub fn live_members(&self) -> Vec<usize> {
        self.members
            .iter()
            .filter(|m| !m.deleted)
            .map(|m| m.idx)
            .collect()
    }

    /// Was `who` connected (both ways) to more than half the cluster's
    /// boxes, itself included, within `within`?
    pub fn had_majority(&self, who: usize, within: Duration) -> bool {
        let now = tokio::time::Instant::now();
        let lc = self.last_connected.lock().unwrap();
        let all = self.live_members();
        let heard = all
            .iter()
            .filter(|&&b| {
                b == who
                    || lc
                        .get(&(who, b))
                        .is_some_and(|t| now.duration_since(*t) <= within)
            })
            .count();
        heard * 2 > all.len()
    }

    /// Running daemons that say they lead.
    pub async fn leaders(&self) -> Vec<usize> {
        let mut v = vec![];
        for m in &self.members {
            if let Some(s) = &m.sim
                && m.up
                && s.is_leader().await
            {
                v.push(m.idx);
            }
        }
        v
    }

    /// One leader, every other running daemon a follower of it.
    pub async fn settled(&self) -> Option<usize> {
        let l = self.leaders().await;
        let [l] = l.as_slice() else { return None };
        let url = self.members[*l].sim.as_ref()?.api_url.clone();
        for m in &self.members {
            let Some(s) = &m.sim else { continue };
            if m.idx == *l || !m.up {
                continue;
            }
            if s.state().await != ElectionState::Follower
                || s.leader_url().await.as_deref() != Some(&url)
            {
                return None;
            }
        }
        Some(*l)
    }

    // ---------- the client ----------

    /// A request as a client on box `via`'s side sends it to that box.
    pub async fn request(
        &self,
        via: usize,
        method: reqwest::Method,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<(u16, serde_json::Value)> {
        let ep = self.net.lock().unwrap().endpoints[via]
            .clone()
            .context("daemon down")?;
        let (code, body) =
            call(&ep, method, path, body.map(|b| b.to_string().into_bytes())).await?;
        Ok((
            code,
            serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
        ))
    }

    /// Insert a standalone volume as `POST /v1/volumes` does once abe made
    /// it (abe itself is not simulated).
    pub async fn put_volume(&self, via: usize, v: Volume) -> Result<()> {
        self.members[via]
            .store
            .update(move |s| {
                s.volumes.insert(v.id.clone(), v);
            })
            .await
    }

    pub async fn store_of(&self, idx: usize) -> State {
        self.members[idx].store.read().await
    }

    pub fn world(&self) -> std::sync::MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        if let Some(m) = &self.monitor {
            m.abort();
        }
        for m in &mut self.members {
            for t in m.tasks.drain(..) {
                t.abort();
            }
        }
    }
}

fn same(a: &str, b: &str) -> bool {
    a.trim_end_matches('/')
        .eq_ignore_ascii_case(b.trim_end_matches('/'))
}

/// Agent ops that change something on the target box.
fn mutating(op: &str) -> Option<&'static str> {
    Some(match op {
        "prepare-disks" => "prepare_disks",
        "provision" => "provision",
        "start" => "start",
        "shutdown" => "shutdown",
        "reboot" => "reboot",
        "destroy" => "destroy",
        "migrate" => "migrate",
        "attach-volume" => "attach_volume",
        "detach-volume" => "detach_volume",
        _ => return None,
    })
}

/// Carry one request from box `from` to whichever box `url` names.
async fn send(
    net: &Arc<Mutex<Net>>,
    lan: &Lan,
    from: usize,
    method: reqwest::Method,
    url: &str,
    body: Vec<u8>,
) -> Result<(u16, Vec<u8>)> {
    let (to, ep) = {
        let n = net.lock().unwrap();
        let hit = n.endpoints.iter().enumerate().find_map(|(i, e)| {
            e.as_ref()
                .filter(|e| url.starts_with(e.url.trim_end_matches('/')))
                .map(|e| (i, e.clone()))
        });
        match hit {
            Some(h) => h,
            None => bail!("connect {url}: connection refused (daemon down)"),
        }
    };
    if !lan.connected(from, to) {
        bail!("connect {url}: no route to host (the link is cut)");
    }
    let path = &url[ep.url.trim_end_matches('/').len()..];
    // A follower would forward a cluster route to its leader over HTTP;
    // here such a request (the mirror or registrar asking a box that just
    // stepped down) answers 503 and is retried, as a forward to a leader
    // that moved on is.
    if !path.starts_with("/v1/agent/") && !ep.leadership.is_leader().await {
        return Ok((
            503,
            br#"{"error":"not the leader (simulated forward refused)"}"#.to_vec(),
        ));
    }
    call(&ep, method, path, Some(body)).await
}

async fn call(
    ep: &Endpoint,
    method: reqwest::Method,
    path: &str,
    body: Option<Vec<u8>>,
) -> Result<(u16, Vec<u8>)> {
    let (router, path) = match path.strip_prefix("/v1/agent/") {
        Some(op) => (ep.agent.clone(), format!("/agent/{op}")),
        None => (ep.api.clone(), path.to_string()),
    };
    let m = axum::http::Method::from_bytes(method.as_str().as_bytes())?;
    let body = body.filter(|b| !b.is_empty());
    let mut req = axum::http::Request::builder().method(m).uri(path);
    if body.is_some() {
        req = req.header("content-type", "application/json");
    }
    let req = req.body(axum::body::Body::from(body.unwrap_or_default()))?;
    let resp = router.oneshot(req).await?;
    let code = resp.status().as_u16();
    let bytes = http_body_util::BodyExt::collect(resp.into_body())
        .await?
        .to_bytes()
        .to_vec();
    Ok((code, bytes))
}

/// The parts of a store every box must agree on once healed, one line
/// per record.
pub fn projection(s: &State) -> String {
    let hosts: Vec<String> = s
        .hosts
        .iter()
        .map(|(n, h)| {
            format!(
                "{n}: {} {:?} {:?} {}",
                h.uri, h.agent, h.unusable, h.cordoned
            )
        })
        .collect();
    let vms: Vec<String> = s
        .vms
        .iter()
        .map(|(id, v)| {
            format!(
                "{id}: {} {:?} {:?} {:?} {:?}",
                v.spec.name, v.host, v.phase, v.power, v.ip
            )
        })
        .collect();
    let vols: Vec<String> = s
        .volumes
        .iter()
        .map(|(id, v)| {
            let att = v.attached.as_ref().map(|a| (a.vm, a.host.clone()));
            format!("{id}: {:?} {att:?}", v.attach_to)
        })
        .collect();
    format!("{hosts:?}\n{vms:?}\n{vols:?}")
}
