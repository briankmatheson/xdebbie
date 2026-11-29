// SPDX-License-Identifier: GPL-3.0-or-later
//! The churn driver: a seeded schedule of network faults, daemon and
//! machine failures and client workload, played on a [`Cluster`] in
//! simulated time, with the invariants (invariants.rs) checked as it goes
//! and once more after everything is healed.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    time::Duration,
};

use rand::{Rng, SeedableRng, rngs::StdRng};
use reqwest::Method;
use serde_json::json;
use tokio::time::Instant;
use uuid::Uuid;
use xdebbie_core::VmPhase;

use super::{
    cluster::{Cluster, TAKEOVER},
    invariants::{self, Checker},
};
use crate::discovery::sim::Lan;

/// How a box drops off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cut {
    /// Hears nobody, heard by nobody.
    Both,
    /// What it sends is lost; it still hears everyone.
    Out,
    /// It hears nobody; what it sends still arrives.
    In,
}

/// A fault that plays out over time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pattern {
    /// Unplugged and plugged back every `period` (under a heartbeat).
    Flap { period: Duration },
    /// Alive, but missing heartbeats in bursts (the OOM-thrashing box of
    /// 2026-11-28): connected 2-15 s, then silent 2-9 s, over and over.
    Thrash,
}

/// One step of a schedule.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    // ---- the network ----
    Drop(usize, Cut),
    Rejoin(usize),
    /// Cut the mesh into these groups (boxes not named stay with group 0).
    Split(Vec<Vec<usize>>),
    /// Join the groups of two boxes again.
    HealGroups(usize, usize),
    HealAll,
    Pattern(usize, Pattern, Duration),
    /// Everything this box sends or hears arrives late, for a while.
    Slow(usize, Duration, Duration),
    // ---- daemons and machines ----
    /// The daemon restarts from its state.json; VMs keep running.
    Restart(usize),
    /// The daemon dies and stays down until a Restart.
    Kill(usize),
    KillLeader,
    /// Power cycle: VMs stop, the daemon restarts, autostart runs.
    Reboot(usize),
    /// The OOM killer takes a running domain.
    CrashVm,
    // ---- workload (the client asks a leader it can reach) ----
    CreateVm,
    /// A client on this box's side creates a VM there.
    CreateVmVia(usize),
    StartVm,
    StopVm,
    DeleteVm,
    CreateVolume,
    AttachVolume,
    DetachVolume,
    JoinBox,
    DeleteBox,
    /// Nothing happens.
    Wait,
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

/// One violation, with where to replay it from.
#[derive(Clone, Debug)]
pub struct Violation {
    pub step: usize,
    pub at: Duration,
    pub invariant: &'static str,
    pub detail: String,
    /// A known bug (sweep.rs, `KNOWN`) this one follows from, when the
    /// check could tell.
    pub cause: Option<&'static str>,
}

/// What a run did.
#[derive(Debug, Default)]
pub struct Report {
    pub seed: u64,
    pub steps: usize,
    pub boxes: usize,
    pub violations: Vec<Violation>,
    pub trace: Vec<String>,
    /// Writes a minority leader acknowledged that the heal dropped: the
    /// documented limit ("writes made on both sides of a partition are not
    /// merged", docs/compute/leader.md).
    pub minority_writes_dropped: usize,
    pub acked_creates: usize,
    pub placements: usize,
    pub elections_to_settle: Vec<Duration>,
    pub sim_time: Duration,
}

impl Report {
    /// Violations of invariants not in `skip`. A skipped (known) bug also
    /// excuses what it causes, but only in a run where it happened
    /// ([`super::sweep::KNOWN`]).
    pub fn failures<'a>(&'a self, skip: &[&str]) -> Vec<&'a Violation> {
        let mut excused: Vec<&str> = skip.to_vec();
        for k in super::sweep::KNOWN {
            if skip.contains(&k.name) && self.violations.iter().any(|v| v.invariant == k.name) {
                excused.extend(k.excuses_in_run.iter());
            }
        }
        self.violations
            .iter()
            .filter(|v| !excused.contains(&v.invariant))
            .filter(|v| !v.cause.is_some_and(|c| skip.contains(&c)))
            .collect()
    }

    pub fn describe(&self, skip: &[&str]) -> String {
        let fails = self.failures(skip);
        let mut s = format!(
            "churn seed={} boxes={} steps={}: {} violation(s)\n",
            self.seed,
            self.boxes,
            self.steps,
            fails.len()
        );
        let mut by: BTreeMap<&str, Vec<&Violation>> = BTreeMap::new();
        for v in &fails {
            by.entry(v.invariant).or_default().push(v);
        }
        for (inv, vs) in by {
            let v = vs[0];
            s += &format!(
                "  {inv} ({}x), first at step {} ({:.1} s): {}\n",
                vs.len(),
                v.step,
                v.at.as_secs_f64(),
                v.detail
            );
        }
        if let Some(first) = fails.iter().map(|v| v.step).min() {
            s += "  events up to the first violation:\n";
            let step_of = |t: &String| -> usize {
                t.split_whitespace()
                    .nth(1)
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0)
            };
            for t in self
                .trace
                .iter()
                .filter(|t| (first.saturating_sub(25)..=first + 1).contains(&step_of(t)))
            {
                s += &format!("    {t}\n");
            }
        }
        s += &format!(
            "  replay: CHURN_SEED={} CHURN_STEPS={} cargo test -p xdebbied churn_tests::sweep::replay -- --ignored --nocapture\n",
            self.seed, self.steps
        );
        s
    }
}

/// The network as the schedule left it; applied to the LAN as a whole.
#[derive(Default)]
struct NetState {
    group: Vec<u32>,
    unplugged: Vec<bool>,
    out_cut: Vec<bool>,
    in_cut: Vec<bool>,
    delay: Vec<(Duration, Option<Instant>)>,
    pattern: Vec<Option<(Pattern, Instant)>>,
    /// Pattern state: silent now, next toggle.
    pat_off: Vec<bool>,
    pat_next: Vec<Instant>,
}

impl NetState {
    fn grow(&mut self, n: usize) {
        while self.group.len() < n {
            self.group.push(0);
            self.unplugged.push(false);
            self.out_cut.push(false);
            self.in_cut.push(false);
            self.delay.push((Duration::ZERO, None));
            self.pattern.push(None);
            self.pat_off.push(false);
            self.pat_next.push(Instant::now());
        }
    }

    fn healthy(&self, live: &[usize]) -> bool {
        live.iter().all(|&i| {
            self.group[i] == self.group[live[0]]
                && !self.unplugged[i]
                && !self.out_cut[i]
                && !self.in_cut[i]
                && self.delay[i].0.is_zero()
                && self.pattern[i].is_none()
        })
    }
}

pub struct Run {
    pub c: Cluster,
    rng: StdRng,
    net: NetState,
    pub check: Checker,
    pub report: Report,
    step: usize,
    next_vm: usize,
    next_vol: usize,
    /// Boxes ever made, for names.
    made: usize,
    /// Ranks (node ids) not given out yet.
    ranks: Vec<u8>,
}

/// The largest cluster a run grows to.
const MAX_BOXES: usize = 7;

impl Run {
    /// `n` boxes, elected, registered, a few VMs placed: the cluster
    /// every run starts from.
    pub async fn new(seed: u64, n: usize) -> Self {
        let lan = Lan::new();
        let mut c = Cluster::new(lan);
        let mut rng = StdRng::seed_from_u64(seed);
        // Ranks make node ids: unique, as random UUIDs are (two boxes with
        // one id hear each other's datagrams as replays).
        let mut ranks: Vec<u8> = (1..=255).collect();
        for i in 0..n {
            let k = rng.gen_range(0..ranks.len());
            let r = ranks.swap_remove(k);
            c.add(&format!("box{i}"), r);
        }
        let mut run = Self {
            c,
            rng,
            net: NetState::default(),
            check: Checker::default(),
            report: Report {
                seed,
                boxes: n,
                ..Default::default()
            },
            step: 0,
            next_vm: 0,
            next_vol: 0,
            made: n,
            ranks,
        };
        run.net.grow(n);
        // Every box's address share, adopted from its box id (what the
        // leader does at start, xdebbie #71); followers merge them.
        for i in 0..n {
            let all: Vec<String> = (0..n).map(|j| run.c.members[j].name.clone()).collect();
            run.c.members[i]
                .store
                .update(move |s| {
                    for (j, h) in all.iter().enumerate() {
                        let b = crate::shares::Block::of_box_id(j as u8 + 1);
                        s.shares.adopt(h, b, chrono::Utc::now()).unwrap();
                    }
                })
                .await
                .unwrap();
        }
        run.advance(Duration::from_secs(30)).await;
        for _ in 0..n.min(4) {
            run.apply(Event::CreateVm).await;
        }
        run.advance(Duration::from_secs(30)).await;
        run.trace("start: cluster up".into());
        run
    }

    /// A line in the trace between events.
    pub fn note(&mut self, s: String) {
        self.trace(format!("  ({s})"));
    }

    fn trace(&mut self, s: String) {
        let at = self.c.lan.now().as_secs_f64();
        self.report
            .trace
            .push(format!("step {} @ {at:.1}s: {s}", self.step));
    }

    pub fn violation(&mut self, invariant: &'static str, detail: String) {
        self.violation_caused(invariant, detail, None);
    }

    pub fn violation_caused(
        &mut self,
        invariant: &'static str,
        detail: String,
        cause: Option<&'static str>,
    ) {
        let detail = match cause {
            Some(c) => format!("{detail} [follows from known bug {c}]"),
            None => detail,
        };
        self.report.violations.push(Violation {
            step: self.step,
            at: self.c.lan.now(),
            invariant,
            detail,
            cause,
        });
    }

    // ---------- time ----------

    /// Let `d` of simulated time pass: patterns play, and every second the
    /// sampled invariants look at every store.
    pub async fn advance(&mut self, d: Duration) {
        let end = Instant::now() + d;
        let mut next_sample = Instant::now();
        while Instant::now() < end {
            let flapping = self
                .net
                .pattern
                .iter()
                .any(|p| matches!(p, Some((Pattern::Flap { .. }, _))));
            let slice = if flapping {
                Duration::from_millis(100)
            } else {
                Duration::from_millis(500)
            };
            self.play_patterns();
            tokio::time::sleep(slice.min(end - Instant::now())).await;
            if Instant::now() >= next_sample {
                invariants::sample(self).await;
                next_sample = Instant::now() + Duration::from_secs(1);
            }
        }
    }

    fn play_patterns(&mut self) {
        let now = Instant::now();
        let mut changed = false;
        for i in 0..self.net.pattern.len() {
            if self.net.delay[i].1.is_some_and(|until| now >= until) {
                self.net.delay[i] = (Duration::ZERO, None);
                changed = true;
            }
            let Some((p, until)) = self.net.pattern[i] else {
                continue;
            };
            if now >= until {
                self.net.pattern[i] = None;
                self.net.pat_off[i] = false;
                changed = true;
                continue;
            }
            if now < self.net.pat_next[i] {
                continue;
            }
            self.net.pat_off[i] = !self.net.pat_off[i];
            let next = match p {
                Pattern::Flap { period } => period,
                Pattern::Thrash if self.net.pat_off[i] => {
                    Duration::from_millis(self.rng.gen_range(2000..9000))
                }
                Pattern::Thrash => Duration::from_millis(self.rng.gen_range(2000..15000)),
            };
            self.net.pat_next[i] = now + next;
            changed = true;
        }
        if changed {
            self.apply_net();
        }
    }

    fn apply_net(&self) {
        let n = self.c.members.len();
        let lan = &self.c.lan;
        for a in 0..n {
            for b in a + 1..n {
                lan.set_cut(a, &[b], self.net.group[a] != self.net.group[b]);
            }
            let gone = self.c.members[a].deleted;
            lan.set_unplugged(a, gone || self.net.unplugged[a] || self.net.pat_off[a]);
            lan.set_delay(a, self.net.delay[a].0);
            for b in 0..n {
                if a != b {
                    lan.set_oneway(a, b, self.net.out_cut[a] || self.net.in_cut[b]);
                }
            }
        }
    }

    /// Is the whole network as it should be, every daemon up?
    pub fn healthy(&self) -> bool {
        let live = self.c.live_members();
        !live.is_empty()
            && self.net.healthy(&live)
            && live.iter().all(|&i| self.c.members[i].alive())
    }

    // ---------- events ----------

    fn pick(&mut self, v: &[usize]) -> Option<usize> {
        (!v.is_empty()).then(|| v[self.rng.gen_range(0..v.len())])
    }

    fn alive(&self) -> Vec<usize> {
        self.c
            .live_members()
            .into_iter()
            .filter(|&i| self.c.members[i].alive())
            .collect()
    }

    /// A random event for the sweep, its targets chosen now.
    pub fn random_event(&mut self) -> Event {
        let live = self.c.live_members();
        let dead: Vec<usize> = live
            .iter()
            .copied()
            .filter(|&i| !self.c.members[i].alive())
            .collect();
        let off: Vec<usize> = live
            .iter()
            .copied()
            .filter(|&i| self.net.unplugged[i] || self.net.out_cut[i] || self.net.in_cut[i])
            .collect();
        let split = live
            .iter()
            .any(|&i| self.net.group[i] != self.net.group[live[0]]);
        // Bring things back about as often as they break, so a run spends
        // time both ways.
        if !dead.is_empty() && self.rng.gen_bool(0.3) {
            return Event::Restart(self.pick(&dead).unwrap());
        }
        if !off.is_empty() && self.rng.gen_bool(0.25) {
            return Event::Rejoin(self.pick(&off).unwrap());
        }
        if split && self.rng.gen_bool(0.2) {
            if self.rng.gen_bool(0.5) {
                return Event::HealAll;
            }
            let a = self.pick(&live).unwrap();
            let b = self.pick(&live).unwrap();
            return Event::HealGroups(a, b);
        }
        let b = self.pick(&live).unwrap();
        match self.rng.gen_range(0..100) {
            0..=6 => Event::Drop(b, Cut::Both),
            7..=8 => Event::Drop(b, Cut::Out),
            9..=10 => Event::Drop(b, Cut::In),
            11..=15 => {
                let k = if live.len() >= 5 && self.rng.gen_bool(0.4) {
                    3
                } else {
                    2
                };
                let mut groups = vec![vec![]; k];
                for &i in &live {
                    let g = self.rng.gen_range(0..k);
                    groups[g].push(i);
                }
                Event::Split(groups)
            }
            16..=18 => Event::Pattern(
                b,
                Pattern::Flap {
                    period: Duration::from_millis(self.rng.gen_range(200..900)),
                },
                Duration::from_secs(self.rng.gen_range(10..120)),
            ),
            19..=22 => Event::Pattern(
                b,
                Pattern::Thrash,
                Duration::from_secs(self.rng.gen_range(30..300)),
            ),
            23..=25 => Event::Slow(
                b,
                Duration::from_millis(self.rng.gen_range(500..8000)),
                Duration::from_secs(self.rng.gen_range(10..120)),
            ),
            26..=29 => Event::Restart(b),
            30..=31 => Event::Kill(b),
            32..=33 => Event::KillLeader,
            34..=35 => Event::Reboot(b),
            36..=39 => Event::CrashVm,
            40..=57 => Event::CreateVm,
            58..=63 => Event::StartVm,
            64..=69 => Event::StopVm,
            70..=77 => Event::DeleteVm,
            78..=81 => Event::CreateVolume,
            82..=86 => Event::AttachVolume,
            87..=89 => Event::DetachVolume,
            90..=91 => Event::JoinBox,
            92..=93 => Event::DeleteBox,
            _ => Event::Wait,
        }
    }

    /// A leader the client can reach: one with a majority most of the
    /// time, any leader otherwise (a client on the small side).
    async fn client_leader(&mut self) -> Option<usize> {
        let leaders = self.c.leaders().await;
        let major: Vec<usize> = leaders
            .iter()
            .copied()
            .filter(|&l| self.c.had_majority(l, TAKEOVER))
            .collect();
        if !major.is_empty() && self.rng.gen_bool(0.7) {
            return self.pick(&major);
        }
        self.pick(&leaders)
    }

    async fn pick_vm(&mut self, via: usize) -> Option<Uuid> {
        let st = self.c.store_of(via).await;
        let ids: Vec<Uuid> = st
            .vms
            .values()
            .filter(|v| v.phase != VmPhase::Deleting)
            .map(|v| v.id)
            .collect();
        (!ids.is_empty()).then(|| ids[self.rng.gen_range(0..ids.len())])
    }

    /// Apply one event and log it.
    pub async fn apply(&mut self, ev: Event) {
        if matches!(
            ev,
            Event::Restart(_)
                | Event::Kill(_)
                | Event::KillLeader
                | Event::Reboot(_)
                | Event::JoinBox
                | Event::DeleteBox
        ) {
            self.check.disturbed = Some(Instant::now());
        }
        let what = self.apply_inner(ev.clone()).await;
        self.trace(format!(
            "{ev}{}",
            what.map(|w| format!(": {w}")).unwrap_or_default()
        ));
    }

    async fn apply_inner(&mut self, ev: Event) -> Option<String> {
        match ev {
            Event::Drop(b, how) => {
                match how {
                    Cut::Both => self.net.unplugged[b] = true,
                    Cut::Out => self.net.out_cut[b] = true,
                    Cut::In => self.net.in_cut[b] = true,
                }
                self.apply_net();
                None
            }
            Event::Rejoin(b) => {
                self.net.unplugged[b] = false;
                self.net.out_cut[b] = false;
                self.net.in_cut[b] = false;
                self.apply_net();
                None
            }
            Event::Split(groups) => {
                let base = self.net.group.iter().max().copied().unwrap_or(0) + 1;
                for i in self.c.live_members() {
                    self.net.group[i] = base;
                }
                for (g, members) in groups.iter().enumerate() {
                    for &i in members {
                        self.net.group[i] = base + g as u32;
                    }
                }
                self.apply_net();
                None
            }
            Event::HealGroups(a, b) => {
                let (ga, gb) = (self.net.group[a], self.net.group[b]);
                for g in self.net.group.iter_mut() {
                    if *g == gb {
                        *g = ga;
                    }
                }
                self.apply_net();
                None
            }
            Event::HealAll => {
                for g in self.net.group.iter_mut() {
                    *g = 0;
                }
                self.apply_net();
                None
            }
            Event::Pattern(b, p, d) => {
                self.net.pattern[b] = Some((p, Instant::now() + d));
                self.net.pat_next[b] = Instant::now();
                None
            }
            Event::Slow(b, delay, d) => {
                self.net.delay[b] = (delay, Some(Instant::now() + d));
                self.apply_net();
                None
            }
            Event::Restart(b) => {
                if self.c.members[b].deleted {
                    return Some("deleted".into());
                }
                self.c.restart(b).await;
                None
            }
            Event::Kill(b) => {
                self.c.kill(b);
                None
            }
            Event::KillLeader => {
                let l = self.c.leaders().await;
                let b = self.pick(&l)?;
                self.c.kill(b);
                Some(format!("killed box{b}"))
            }
            Event::Reboot(b) => {
                if self.c.members[b].deleted {
                    return Some("deleted".into());
                }
                self.c.reboot(b).await;
                None
            }
            Event::CrashVm => {
                let running: Vec<(String, Uuid)> = self
                    .c
                    .world()
                    .running
                    .iter()
                    .flat_map(|(b, s)| s.iter().map(|id| (b.clone(), *id)))
                    .collect();
                if running.is_empty() {
                    return Some("nothing running".into());
                }
                let (b, id) = running[self.rng.gen_range(0..running.len())].clone();
                let mut w = self.c.world();
                let n = w.name(&id);
                w.crash(&b, &id);
                Some(format!("{n} on {b}"))
            }
            Event::CreateVm | Event::CreateVmVia(_) => {
                let via = match ev {
                    Event::CreateVmVia(b) => b,
                    _ => self.client_leader().await?,
                };
                let live = self.c.store_of(via).await.vms.len();
                if live >= 4 * self.c.live_members().len() {
                    return Some("enough VMs".into());
                }
                let id = Uuid::from_u128(self.rng.r#gen());
                let name = format!("vm-{}", self.next_vm);
                self.next_vm += 1;
                let spec = json!({"name": name, "image": "debian-13", "vcpus": 1, "memoryMib": 512, "diskGib": 10});
                let r = self
                    .c
                    .request(via, Method::PUT, &format!("/v1/vms/{id}"), Some(spec))
                    .await;
                let majority = self.c.had_majority(via, Duration::from_millis(300));
                match r {
                    Ok((201, v)) => {
                        let ip = v["ip"].as_str().and_then(|s| s.parse().ok());
                        self.check.oracle_create(id, &name, via, ip);
                        self.report.acked_creates += 1;
                        Some(format!("{name} via box{via} (majority {majority})"))
                    }
                    Ok((code, v)) => Some(format!("{name} via box{via}: {code} {v}")),
                    Err(e) => Some(format!("{name} via box{via}: {e:#}")),
                }
            }
            Event::StartVm | Event::StopVm | Event::DeleteVm => {
                let via = self.client_leader().await?;
                let id = self.pick_vm(via).await?;
                let (m, path) = match ev {
                    Event::StartVm => (Method::POST, format!("/v1/vms/{id}/start")),
                    Event::StopVm => (Method::POST, format!("/v1/vms/{id}/stop")),
                    _ => (Method::DELETE, format!("/v1/vms/{id}")),
                };
                let majority = self.c.had_majority(via, Duration::from_millis(300));
                let r = self.c.request(via, m, &path, None).await;
                let name = self.c.world().name(&id);
                match r {
                    Ok((202, _)) => {
                        if ev == Event::DeleteVm {
                            self.check.oracle_delete(id, via);
                        }
                        Some(format!("{name} via box{via} (majority {majority})"))
                    }
                    Ok((code, v)) => Some(format!("{name} via box{via}: {code} {v}")),
                    Err(e) => Some(format!("{name} via box{via}: {e:#}")),
                }
            }
            Event::CreateVolume => {
                let via = self.client_leader().await?;
                // The seed in the id: the attach backoff (reconcile.rs) is
                // one map for the whole process, and seeds run side by side.
                let id = format!("vol-{}-{}", self.report.seed, self.next_vol);
                self.next_vol += 1;
                let v = serde_json::from_value(json!({
                    "id": id, "name": id, "server": "https://10.22.0.1:2", "traddr": "10.22.0.1",
                    "port": "4420", "bytes": 1u64 << 30,
                    "created": "2026-11-28T00:00:00Z", "updated": "2026-11-28T00:00:00Z"
                }))
                .unwrap();
                let majority = self.c.had_majority(via, Duration::from_millis(300));
                if !self.c.members[via].alive() {
                    return None;
                }
                self.c.put_volume(via, v).await.ok()?;
                self.check.oracle_volume(&id, via);
                Some(format!("{id} via box{via} (majority {majority})"))
            }
            Event::AttachVolume | Event::DetachVolume => {
                let via = self.client_leader().await?;
                let st = self.c.store_of(via).await;
                let vols: Vec<String> = st.volumes.keys().cloned().collect();
                if vols.is_empty() {
                    return Some("no volumes".into());
                }
                let vol = vols[self.rng.gen_range(0..vols.len())].clone();
                let r = if ev == Event::AttachVolume {
                    let vm = self.pick_vm(via).await?;
                    self.c
                        .request(
                            via,
                            Method::POST,
                            &format!("/v1/volumes/{vol}/attach"),
                            Some(json!({"vm": vm})),
                        )
                        .await
                } else {
                    self.c
                        .request(
                            via,
                            Method::POST,
                            &format!("/v1/volumes/{vol}/detach"),
                            None,
                        )
                        .await
                };
                Some(match r {
                    Ok((code, _)) => format!("{vol} via box{via}: {code}"),
                    Err(e) => format!("{vol} via box{via}: {e:#}"),
                })
            }
            Event::JoinBox => {
                if self.c.members.len() >= MAX_BOXES {
                    return Some("cluster full".into());
                }
                let name = format!("box{}", self.made);
                self.made += 1;
                let k = self.rng.gen_range(0..self.ranks.len());
                let rank = self.ranks.swap_remove(k);
                let i = self.c.add(&name, rank);
                self.net.grow(i + 1);
                // A new box comes up wherever the first box's group is.
                let g = self.net.group[self.c.live_members()[0]];
                self.net.group[i] = g;
                self.apply_net();
                // Enrolment, through a leader the new box reaches: it gives
                // the box a share.
                let reach: Vec<usize> = self
                    .c
                    .leaders()
                    .await
                    .into_iter()
                    .filter(|&l| self.c.lan.connected(l, i))
                    .collect();
                let share = match self.pick(&reach) {
                    Some(via) => self.share_op(via, &name, true).await,
                    None => "no leader to enrol with".into(),
                };
                Some(format!("{name} ({share})"))
            }
            Event::DeleteBox => {
                if self.c.live_members().len() <= 3 {
                    return Some("too few boxes".into());
                }
                let leaders: Vec<usize> = self
                    .c
                    .leaders()
                    .await
                    .into_iter()
                    .filter(|&l| self.c.had_majority(l, TAKEOVER))
                    .collect();
                let via = self.pick(&leaders)?;
                let st = self.c.store_of(via).await;
                let busy: BTreeSet<String> =
                    st.vms.values().filter_map(|v| v.host.clone()).collect();
                let idle: Vec<usize> = self
                    .alive()
                    .into_iter()
                    .filter(|&i| i != via && !busy.contains(&self.c.members[i].name))
                    .collect();
                let b = self.pick(&idle)?;
                let name = self.c.members[b].name.clone();
                // The box is switched off for good, then removed: its VMs
                // and NVMe controllers go with it; abe keeps its claims.
                self.c.kill(b);
                self.c.members[b].deleted = true;
                {
                    let mut w = self.c.world();
                    w.power_off(&name);
                    for boxes in w.connected.values_mut() {
                        boxes.remove(&name);
                    }
                    w.plugged.retain(|_, (pb, _)| *pb != name);
                }
                self.apply_net();
                let r = self
                    .c
                    .request(via, Method::DELETE, &format!("/v1/hosts/{name}"), None)
                    .await;
                let share = if matches!(r, Ok((204, _))) {
                    self.share_op(via, &name, false).await
                } else {
                    "share kept".into()
                };
                Some(format!(
                    "{name} via box{via}: {:?} ({share})",
                    r.map(|r| r.0)
                ))
            }
            Event::Wait => None,
        }
    }

    /// Give `host` a share (`alloc`) or free its share, on leader `via`'s
    /// store, as enrolment and box delete will (xdebbie #71, not wired in
    /// the daemon yet): `shares::majority` over the boxes its store knows
    /// and the ones it reaches now. Checked with
    /// `shares::inv_changes_need_majority` against whether `via` really
    /// was connected to a majority of the cluster.
    async fn share_op(&mut self, via: usize, host: &str, alloc: bool) -> String {
        let st = self.c.store_of(via).await;
        let known: Vec<usize> = self
            .c
            .members
            .iter()
            .filter(|m| st.hosts.contains_key(&m.name) || m.name == host)
            .map(|m| m.idx)
            .collect();
        let heard = known
            .iter()
            .filter(|&&b| b == via || self.c.lan.connected(via, b))
            .count();
        let quorum = crate::shares::majority(known.len(), heard);
        // Connected to a majority of the cluster now (the LAN itself, not
        // the 250 ms monitor, which has not seen a box that just started).
        let live = self.c.live_members();
        let reached = live
            .iter()
            .filter(|&&b| b == via || self.c.lan.connected(via, b))
            .count();
        let real = reached * 2 > live.len();
        let before = st.shares.clone();
        // Is this leader's view of the shares behind another box's? Then a
        // share it hands out may be one some box already holds.
        if alloc {
            let mut behind = vec![];
            for m in self.alive() {
                let other = self.c.store_of(m).await.shares;
                for (h, _) in other.held {
                    if !before.held.contains_key(&h) && !behind.contains(&h) {
                        behind.push(h);
                    }
                }
            }
            if !behind.is_empty() {
                self.check.share_from_stale_view(host, via);
            }
        }
        let h = host.to_string();
        let now = chrono::Utc::now();
        let r = self.c.members[via]
            .store
            .update(move |s| {
                if alloc {
                    s.shares
                        .allocate(&h, 24, 16, now, quorum, |_| false)
                        .map(|sh| format!("share +{}/{}", sh.block.offset, sh.block.prefix))
                } else {
                    s.shares
                        .release(&h, now, quorum)
                        .map(|sh| format!("freed {:?}", sh.map(|x| x.block.offset)))
                }
            })
            .await;
        let after = self.c.store_of(via).await.shares;
        if let Err(e) = crate::shares::inv_changes_need_majority(&before, &after, real) {
            // A box this leader's store has never heard of (it joined on
            // the other side of a split) is missing from its count: #76.
            let unknown: Vec<String> = self
                .c
                .live_members()
                .into_iter()
                .map(|i| self.c.members[i].name.clone())
                .filter(|n| !st.hosts.contains_key(n) && n != host)
                .collect();
            let cause = (!unknown.is_empty()).then_some("join_during_split");
            self.check.share_violation(
                format!("box{via}: {e}; its store does not know {unknown:?}"),
                cause,
            );
        }
        if !alloc && after.get(host).is_none() && before.get(host).is_some() {
            self.check.share_freed(host);
        }
        match r {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => format!("no share: {e}"),
            Err(e) => format!("store: {e:#}"),
        }
    }

    // ---------- whole runs ----------

    /// One random step: an event, some time, the step's invariants.
    pub async fn random_step(&mut self) {
        let ev = self.random_event();
        self.apply(ev).await;
        let secs = self.rng.gen_range(1..=12);
        self.advance(Duration::from_secs(secs)).await;
        invariants::after_step(self).await;
        self.step += 1;
    }

    /// Play a hand-written schedule: (time to let pass first, event).
    pub async fn play(&mut self, script: &[(Duration, Event)]) {
        for (wait, ev) in script {
            self.advance(*wait).await;
            self.apply(ev.clone()).await;
            self.advance(Duration::from_secs(1)).await;
            invariants::after_step(self).await;
            self.step += 1;
        }
    }

    /// Wait in steps of `every`, checking the step invariants each time.
    pub async fn soak(&mut self, d: Duration, every: Duration) {
        let end = Instant::now() + d;
        while Instant::now() < end {
            self.advance(every.min(end - Instant::now())).await;
            invariants::after_step(self).await;
            self.step += 1;
        }
    }

    /// Heal everything, bring every daemon back, stop the workload, and
    /// check what must hold once the dust settles.
    pub async fn finish(mut self) -> Report {
        for i in 0..self.net.group.len() {
            self.net.group[i] = 0;
            self.net.unplugged[i] = false;
            self.net.out_cut[i] = false;
            self.net.in_cut[i] = false;
            self.net.delay[i] = (Duration::ZERO, None);
            self.net.pattern[i] = None;
            self.net.pat_off[i] = false;
        }
        self.apply_net();
        for i in self.c.live_members() {
            if !self.c.members[i].alive() {
                self.c.restart(i).await;
            }
        }
        self.trace("finish: healed, every daemon up".into());
        invariants::at_rest(&mut self).await;
        self.report.steps = self.step;
        self.report.sim_time = self.c.lan.now();
        self.report
    }
}
