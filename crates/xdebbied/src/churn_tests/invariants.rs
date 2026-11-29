// SPDX-License-Identifier: GPL-3.0-or-later
//! The invariants of a cluster whose boxes fall off the mesh and come
//! back. Each is a named function; [`INVARIANTS`] lists them with what
//! they promise. Three kinds:
//!
//! - **sampled** every simulated second while a run plays ([`sample`]);
//! - **per step**, after every event ([`after_step`]);
//! - **at rest**, once the run is healed and settled ([`at_rest`]).
//!
//! An invariant that needs code not merged yet goes in [`PENDING`]: it is
//! written against the world model, skipped unless `CHURN_PENDING=1`, and
//! switched on by the PR that lands that code (as fenced volumes, #70, and
//! address shares, #71, were).

use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
    time::Duration,
};

use uuid::Uuid;
use xdebbie_core::VmPhase;

use super::{
    churn::Run,
    cluster::{TAKEOVER, projection},
};

/// Every invariant, by the name failures carry.
pub const INVARIANTS: &[(&str, &str)] = &[
    (
        "no_twins",
        "never two running instances of the same VM anywhere (xdebbie#64)",
    ),
    (
        "wrong_libvirt",
        "no box runs an op for another box's host record on its own libvirt (xdebbie#64)",
    ),
    (
        "drive_only_reached",
        "a box drives another box's VMs only while it leads and only once its own inventory call reached that box within host_stale_secs",
    ),
    (
        "placement_majority",
        "a leader places a VM only while it is connected to a majority of the cluster's boxes (within TAKEOVER, the time the other side needs to elect); a minority side places nothing new",
    ),
    (
        "placed_once",
        "a VM is placed on one host, ever: no store places it anywhere else (no migrations in the simulation)",
    ),
    (
        "addresses_stable",
        "a VM's overlay IP never changes once allocated, in any store; no two VMs in one store share an IP or a name",
    ),
    (
        "stale_leader_won",
        "after a heal the cluster's one leader is not a box that led without a majority while another box led with one (its store is the stale one)",
    ),
    (
        "leader_converges",
        "once the network is whole and every daemon up for LEADER_BOUND, there is exactly one leader and everyone follows it",
    ),
    (
        "stores_converge",
        "at rest every box's store holds the same hosts, VMs and volumes",
    ),
    (
        "no_lost_records",
        "at rest every VM and volume a majority leader acknowledged is still there unless deleted, and every box's host record",
    ),
    (
        "deleted_stay_deleted",
        "a VM whose delete a majority leader acknowledged is gone at rest and runs nowhere; a deleted box's record does not come back",
    ),
    (
        "identity_kept",
        "a box that fell off and came back keeps its name, API URL and portable record; its VMs keep their host, IP and MAC",
    ),
    (
        "no_orphans",
        "at rest every running domain has a record placing it on that box, and every placed VM that should run, runs there",
    ),
    (
        "fence_consistent",
        "at rest every box's MAC fence lets out the VMs it runs and no other box's fence claims them",
    ),
    (
        "volume_one_holder",
        "a volume has one holder (abe's claim, #70), is connected (NVMe) only on the box that holds it, so never on two, and at rest only where the store says it is attached",
    ),
    (
        "volume_claims_released",
        "at rest no volume wanted on a VM of a running box is refused because a box that was deleted still holds its claim",
    ),
    (
        "shares_consistent",
        "storage shares never overlap, never change during a partition, and change only under a majority leader (#71)",
    ),
];

/// Invariants switched off until the code that keeps them lands, and why.
pub const PENDING: &[(&str, &str)] = &[];

/// How long a whole network may take to settle on one leader.
pub const LEADER_BOUND: Duration = Duration::from_secs(60);

fn pending(name: &str) -> bool {
    PENDING.iter().any(|(n, _)| *n == name)
        && std::env::var("CHURN_PENDING").ok().as_deref() != Some("1")
}

/// What the client was told, and what the checks have seen so far.
#[derive(Default)]
pub struct Checker {
    /// VM id -> what the client knows of it.
    vms: BTreeMap<Uuid, Acked>,
    /// Volume id -> who acknowledged it, when.
    volumes: BTreeMap<String, (usize, tokio::time::Instant)>,
    /// VM id -> the host it was first placed on, and the IP it first had.
    placed: BTreeMap<Uuid, String>,
    ip: BTreeMap<Uuid, Ipv4Addr>,
    /// Per box: the VMs its store had placed at the last sample, if it led.
    prev_placed: BTreeMap<usize, BTreeSet<Uuid>>,
    /// The network has been whole since then.
    healthy_since: Option<tokio::time::Instant>,
    reported_unsettled: bool,
    /// World incidents already turned into violations.
    incidents_seen: usize,
    /// Violations already reported, to report each once.
    seen: BTreeSet<(&'static str, String)>,
    /// Every sample: per box, was it up and connected to a majority now?
    history: Vec<(tokio::time::Instant, Vec<bool>)>,
    /// The leaders at the last sample (traced when they change), and the
    /// sample before.
    leaders: Vec<usize>,
    prev_leaders: Vec<usize>,
    /// The last event that changed who is up or who is in the cluster.
    pub disturbed: Option<tokio::time::Instant>,
    /// Boxes leading now that led without a majority in this term, and
    /// whether another box led with one meanwhile.
    minority_term: BTreeMap<usize, bool>,
    /// Each running box's shares at the last check, and the hosts whose
    /// share a majority leader freed (box delete).
    prev_shares: BTreeMap<usize, crate::shares::Shares>,
    freed_shares: BTreeSet<String>,
    share_violations: Vec<(String, Option<&'static str>)>,
    /// Hosts whose share a leader handed out from a stale view, and why.
    share_cause: BTreeMap<String, &'static str>,
    /// Boxes that won a heal with a stale store (`stale_leader_won`), and
    /// the VMs whose double placement that explains.
    stale_winners: BTreeSet<usize>,
    /// VMs whose double placement a known bug explains, and which.
    caused: BTreeMap<Uuid, &'static str>,
    /// Who placed each VM first (a leader, seen by [`placement_majority`]).
    placed_by: BTreeMap<Uuid, (usize, tokio::time::Instant)>,
    /// (VM, host) -> the leader that placed it there.
    placers: BTreeMap<(Uuid, String), usize>,
    /// (box, VM): at the last sample that box's store had the VM
    /// unplaced (Pending), or placed on which host.
    last_seen: BTreeMap<(usize, Uuid), Option<String>>,
    /// When each box last led without a majority.
    minority_led_at: BTreeMap<usize, tokio::time::Instant>,
}

struct Acked {
    name: String,
    /// Which box acknowledged the create, and when.
    by: (usize, tokio::time::Instant),
    /// Which box acknowledged the delete, and when.
    deleted: Option<(usize, tokio::time::Instant)>,
}

/// How long a leader must keep a majority (and stay up) after it
/// acknowledged a write for the write to be the cluster's: one mirror
/// pull (5 s) and the next, so every follower on its side holds it.
/// Writes acknowledged with less are the documented limit (a new leader
/// starts from a copy up to 5 s old; a partition's writes are not merged).
pub const DURABLE: Duration = Duration::from_secs(11);

impl Checker {
    pub fn oracle_create(&mut self, id: Uuid, name: &str, by: usize, ip: Option<Ipv4Addr>) {
        self.vms.insert(
            id,
            Acked {
                name: name.into(),
                by: (by, tokio::time::Instant::now()),
                deleted: None,
            },
        );
        if let Some(ip) = ip {
            self.ip.insert(id, ip);
        }
    }
    pub fn oracle_delete(&mut self, id: Uuid, by: usize) {
        if let Some(a) = self.vms.get_mut(&id) {
            // The first durable delete counts; keep the earliest.
            a.deleted.get_or_insert((by, tokio::time::Instant::now()));
        }
    }
    pub fn share_violation(&mut self, why: String, cause: Option<&'static str>) {
        self.share_violations.push((why, cause));
    }
    /// `host`'s share was handed out by `via` from a view that lacked a
    /// share another box's store held: #74 when `via` led without a
    /// majority lately, else #75 (a copy older than the last change).
    pub fn share_from_stale_view(&mut self, host: &str, via: usize) {
        let stale = self.stale_winners.contains(&via)
            || self
                .minority_led_at
                .get(&via)
                .is_some_and(|t| t.elapsed() <= Duration::from_secs(30));
        let cause = if stale {
            "stale_leader_won"
        } else {
            "failover_within_mirror_lag"
        };
        self.share_cause.insert(host.to_string(), cause);
    }
    pub fn share_freed(&mut self, host: &str) {
        self.freed_shares.insert(host.to_string());
    }
    pub fn oracle_volume(&mut self, id: &str, by: usize) {
        self.volumes
            .insert(id.into(), (by, tokio::time::Instant::now()));
    }

    /// Did box `by` stay up and connected to a majority from `at` for
    /// [`DURABLE`]? (A write it acknowledged at `at` is then the
    /// cluster's.)
    pub fn durable(&self, by: usize, at: tokio::time::Instant) -> bool {
        let end = at + DURABLE;
        let window: Vec<bool> = self
            .history
            .iter()
            .filter(|(t, _)| *t >= at && *t <= end)
            .map(|(_, v)| v.get(by).copied().unwrap_or(false))
            .collect();
        window.len() >= DURABLE.as_secs() as usize - 1 && window.iter().all(|b| *b)
    }
}

/// Report a violation once per (invariant, key).
fn once(run: &mut Run, inv: &'static str, key: String, detail: String) {
    once_caused(run, inv, key, detail, None)
}

fn once_caused(
    run: &mut Run,
    inv: &'static str,
    key: String,
    detail: String,
    cause: Option<&'static str>,
) {
    if pending(inv) {
        return;
    }
    if run.check.seen.insert((inv, key)) {
        run.violation_caused(inv, detail, cause);
    }
}

// ---------- sampled every second ----------

pub async fn sample(run: &mut Run) {
    let now: Vec<bool> = (0..run.c.members.len())
        .map(|i| {
            !run.c.members[i].deleted
                && run.c.members[i].alive()
                && run.c.had_majority(i, Duration::from_millis(300))
        })
        .collect();
    run.check.history.push((tokio::time::Instant::now(), now));
    let leaders = run.c.leaders().await;
    if let Ok(name) = std::env::var("CHURN_WATCH") {
        watch(run, &name, &leaders).await;
    }
    stale_leader_won(run, &leaders);
    if leaders != run.check.leaders {
        run.note(format!("leaders now {leaders:?}"));
        run.check.prev_leaders = std::mem::replace(&mut run.check.leaders, leaders);
    }
    placement_majority(run).await;
    placed_once_and_addresses(run).await;
    leader_converges(run).await;
}

/// `CHURN_WATCH=NAME` (replays): every box's record of one VM, each
/// sample, and where it runs.
async fn watch(run: &mut Run, name: &str, leaders: &[usize]) {
    let mut v = vec![];
    for m in 0..run.c.members.len() {
        if !run.c.members[m].alive() {
            v.push(format!("box{m}: down"));
            continue;
        }
        let st = run.c.store_of(m).await;
        let r = st
            .vms
            .values()
            .find(|x| x.spec.name == name)
            .map(|x| format!("{:?} on {:?}", x.phase, x.host));
        v.push(format!("box{m}: {}", r.unwrap_or_else(|| "-".into())));
    }
    let runs: Vec<String> = {
        let w = run.c.world();
        w.running
            .iter()
            .filter(|(_, ids)| ids.iter().any(|id| w.name(id) == name))
            .map(|(b, _)| b.clone())
            .collect()
    };
    run.note(format!(
        "{name}: {} | runs on {runs:?} | leaders {leaders:?}",
        v.join(", ")
    ));
}

/// `stale_leader_won`: the leader whose store a heal keeps must not be
/// one that led a minority while another leader had the majority.
fn stale_leader_won(run: &mut Run, leaders: &[usize]) {
    let major: Vec<usize> = leaders
        .iter()
        .copied()
        .filter(|&l| run.c.had_majority(l, TAKEOVER))
        .collect();
    let now = tokio::time::Instant::now();
    for &l in leaders {
        if !major.contains(&l) {
            run.check.minority_led_at.insert(l, now);
        }
    }
    let mt = &mut run.check.minority_term;
    mt.retain(|b, _| leaders.contains(b));
    for &l in leaders {
        if !major.contains(&l) {
            mt.entry(l).or_insert(false);
        }
    }
    for (b, other) in mt.iter_mut() {
        if major.iter().any(|m| m != b) {
            *other = true;
        }
    }
    if let [l] = leaders
        && run.check.minority_term.get(l) == Some(&true)
    {
        run.check.minority_term.remove(l);
        run.check.stale_winners.insert(*l);
        let at = run.c.lan.now().as_secs_f64();
        once(
            run,
            "stale_leader_won",
            format!("{l} {at}"),
            format!(
                "box{l} led a minority while another box led the majority, and is now the only leader: its store replaces the majority's"
            ),
        );
    }
}

/// `placement_majority`: a VM newly placed in a leader's store, while it
/// led at the previous sample too, was placed by that leader. It must have
/// been connected to a majority within TAKEOVER (plus the sample period).
async fn placement_majority(run: &mut Run) {
    let leaders = run.c.leaders().await;
    let mut next = BTreeMap::new();
    for l in leaders {
        let st = run.c.store_of(l).await;
        let placed: BTreeSet<Uuid> = st
            .vms
            .values()
            .filter(|v| v.host.is_some())
            .map(|v| v.id)
            .collect();
        if let Some(prev) = run.check.prev_placed.get(&l) {
            let fresh: Vec<Uuid> = placed.difference(prev).copied().collect();
            for id in fresh {
                run.report.placements += 1;
                run.check
                    .placed_by
                    .entry(id)
                    .or_insert((l, tokio::time::Instant::now()));
                if let Some(h) = &st.vms[&id].host {
                    run.check.placers.entry((id, h.clone())).or_insert(l);
                }
                if !run.c.had_majority(l, TAKEOVER + Duration::from_secs(1)) {
                    // A box the placing leader's store has never heard
                    // of (it joined on the other side of a split): the
                    // leader counted a majority of fewer boxes.
                    let unknown: Vec<String> = run
                        .c
                        .live_members()
                        .into_iter()
                        .map(|i| run.c.members[i].name.clone())
                        .filter(|n| !st.hosts.contains_key(n))
                        .collect();
                    let cause = (!unknown.is_empty()).then_some("join_during_split");
                    let v = &st.vms[&id];
                    let detail = format!(
                        "box{l} placed {} on {} without being connected to a majority of {:?} within {:?}",
                        v.spec.name,
                        v.host.as_deref().unwrap_or("?"),
                        run.c.live_members(),
                        TAKEOVER
                    );
                    let detail = if unknown.is_empty() {
                        detail
                    } else {
                        format!("{detail}; its store does not know {unknown:?}")
                    };
                    once_caused(run, "placement_majority", id.to_string(), detail, cause);
                }
            }
        }
        next.insert(l, placed);
    }
    run.check.prev_placed = next;
}

/// `placed_once` and `addresses_stable`, over every running daemon's store.
async fn placed_once_and_addresses(run: &mut Run) {
    for m in 0..run.c.members.len() {
        if !run.c.members[m].alive() {
            continue;
        }
        let st = run.c.store_of(m).await;
        let mut ips: BTreeMap<Ipv4Addr, Uuid> = BTreeMap::new();
        let mut names: BTreeMap<String, Uuid> = BTreeMap::new();
        for v in st.vms.values() {
            if let Some(h) = &v.host {
                match run.check.placed.get(&v.id) {
                    None => {
                        run.check.placed.insert(v.id, h.clone());
                    }
                    Some(first) if first != h => {
                        let d = format!(
                            "vm {} placed on {first} and, in box{m}'s store, on {h}",
                            v.spec.name
                        );
                        // Judge by the leader that placed this copy (the
                        // store it shows up in may only have mirrored it).
                        // Not seen placing (it led for less than a sample):
                        // a leader of the last two samples whose copy said
                        // Pending.
                        let q = run
                            .check
                            .placers
                            .get(&(v.id, h.clone()))
                            .copied()
                            .or_else(|| {
                                run.check
                                    .leaders
                                    .iter()
                                    .chain(run.check.prev_leaders.iter())
                                    .copied()
                                    .find(|b| {
                                        matches!(run.check.last_seen.get(&(*b, v.id)), Some(None))
                                    })
                            })
                            .unwrap_or(m);
                        // A stale leader placed it: one that led without a
                        // majority just now, in the moment a merge (or a
                        // join on its side) gave it one, or after it won
                        // the heal.
                        let stale = run.check.stale_winners.contains(&q)
                            || run
                                .check
                                .minority_led_at
                                .get(&q)
                                .is_some_and(|t| t.elapsed() <= Duration::from_secs(30));
                        // Or it placed from a copy that said Pending: older
                        // than the first placement (the first placer died,
                        // was cut off, every mirror pull in between failed,
                        // or it mirrored such a copy from a leader since).
                        let lost = matches!(run.check.last_seen.get(&(q, v.id)), Some(None));
                        let cause = if stale {
                            Some("stale_leader_won")
                        } else if lost {
                            Some("failover_within_mirror_lag")
                        } else {
                            None
                        };
                        if let Some(c) = cause {
                            run.check.caused.insert(v.id, c);
                        }
                        once_caused(run, "placed_once", v.id.to_string(), d, cause);
                    }
                    _ => {}
                }
            }
            if let Some(ip) = v.ip {
                match run.check.ip.get(&v.id) {
                    None => {
                        run.check.ip.insert(v.id, ip);
                    }
                    Some(first) if *first != ip => {
                        let d = format!(
                            "vm {} had {first}, box{m}'s store now says {ip}",
                            v.spec.name
                        );
                        once(run, "addresses_stable", format!("ip {}", v.id), d);
                    }
                    _ => {}
                }
                if v.phase != VmPhase::Deleting
                    && let Some(other) = ips.insert(ip, v.id)
                {
                    let d = format!(
                        "box{m}'s store gives {ip} to two VMs: {} and {}",
                        st.vms[&other].spec.name, v.spec.name
                    );
                    once(run, "addresses_stable", format!("dup {ip} {m}"), d);
                }
            }
            if v.phase != VmPhase::Deleting
                && let Some(other) = names.insert(v.spec.name.clone(), v.id)
                && other != v.id
            {
                let d = format!("box{m}'s store has two VMs named {}", v.spec.name);
                once(run, "addresses_stable", format!("name {}", v.spec.name), d);
            }
        }
        for v in st.vms.values() {
            run.check.last_seen.insert((m, v.id), v.host.clone());
        }
    }
}

/// `leader_converges`, while the run plays: a whole network for
/// LEADER_BOUND and still not one leader.
async fn leader_converges(run: &mut Run) {
    if !run.healthy() {
        run.check.healthy_since = None;
        run.check.reported_unsettled = false;
        return;
    }
    let mut since = *run
        .check
        .healthy_since
        .get_or_insert_with(tokio::time::Instant::now);
    if let Some(d) = run.check.disturbed {
        since = since.max(d);
    }
    if since.elapsed() >= LEADER_BOUND
        && !run.check.reported_unsettled
        && run.c.settled().await.is_none()
    {
        run.check.reported_unsettled = true;
        let l = run.c.leaders().await;
        let mut seen = vec![];
        for &b in &l {
            if let Some(sb) = &run.c.members[b].sim {
                let links: Vec<String> = l
                    .iter()
                    .filter(|&&o| o != b)
                    .map(|&o| {
                        let c = if run.c.lan.connected(b, o) {
                            "connected"
                        } else {
                            "cut"
                        };
                        format!("box{o} {c}")
                    })
                    .collect();
                seen.push(format!(
                    "box{b} sees peers {:?}, {}",
                    sb.peer_names().await,
                    links.join(", ")
                ));
            }
        }
        run.violation(
            "leader_converges",
            format!(
                "whole network for {:?}, leaders now {l:?} ({})",
                since.elapsed(),
                seen.join("; ")
            ),
        );
    }
}

// ---------- after every step ----------

pub async fn after_step(run: &mut Run) {
    world_incidents(run);
    no_twins(run);
    volume_one_holder(run);
    shares_consistent(run).await;
}

/// `no_twins`, `wrong_libvirt`, `drive_only_reached`: what the fake
/// libvirt and the agent link saw happen (world.rs, cluster.rs).
fn world_incidents(run: &mut Run) {
    let new: Vec<(Duration, &'static str, String, Option<Uuid>)> = {
        let w = run.c.world();
        w.incidents[run.check.incidents_seen..].to_vec()
    };
    run.check.incidents_seen += new.len();
    for (at, inv, d, vm) in new {
        let d = format!("at {:.1} s: {d}", at.as_secs_f64());
        let key = d.clone();
        let cause = vm.and_then(|id| run.check.caused.get(&id).copied());
        once_caused(run, inv, key, d, cause);
    }
}

/// `no_twins`: the state of every libvirt now.
fn no_twins(run: &mut Run) {
    let twins = run.c.world().twins();
    for (id, on) in twins {
        let n = run.c.world().name(&id);
        let d = format!("vm {n} runs on {on:?}");
        let cause = run.check.caused.get(&id).copied();
        once_caused(run, "no_twins", format!("{id} {on:?}"), d, cause);
    }
}

/// `volume_one_holder` (#70): NVMe connections in the world, against
/// abe's claims.
fn volume_one_holder(run: &mut Run) {
    let bad: Vec<(String, String)> = {
        let w = run.c.world();
        w.connected
            .iter()
            .filter_map(|(v, boxes)| {
                let holder = w.claims.get(v);
                let wrong: Vec<&String> = boxes.iter().filter(|b| Some(*b) != holder).collect();
                (boxes.len() > 1 || !wrong.is_empty()).then(|| {
                    (
                        format!("{v} {boxes:?}"),
                        format!(
                            "volume {v} is connected on {boxes:?}, its claim is held by {holder:?}"
                        ),
                    )
                })
            })
            .collect()
    };
    for (k, d) in bad {
        once(run, "volume_one_holder", k, d);
    }
}

/// `shares_consistent` (#71), with shares.rs's own invariants:
///
/// - `inv_no_overlap` in every running box's store;
/// - `inv_views_agree` between every two running boxes, connected or not
///   (a split never gives a block to two boxes, nor a box two blocks);
/// - `inv_unchanged` per store since the last step: a share stays put
///   through partitions, heals and leader changes, unless a majority
///   leader freed it (box delete);
/// - `inv_changes_need_majority` where shares are handed out or freed
///   (Run::share_op, enrolment and box delete as the harness plays them).
///
/// `inv_vm_addr_in_share` waits for VM addresses to come from the share
/// (#71, specs/abe-storage-addr.md "What is left": the pool still comes
/// from `[network]`).
async fn shares_consistent(run: &mut Run) {
    let ops = std::mem::take(&mut run.check.share_violations);
    for (d, cause) in ops {
        once_caused(run, "shares_consistent", d.clone(), d, cause);
    }
    let mut found: Vec<(String, String)> = vec![];
    let mut views = BTreeMap::new();
    for m in run.c.members.iter().filter(|m| m.alive()) {
        views.insert(m.idx, m.store.read().await.shares);
    }
    for (i, v) in &views {
        if let Err(e) = crate::shares::inv_no_overlap(v) {
            found.push((format!("overlap {i} {e}"), format!("box{i}: {e}")));
        }
        if let Some(p) = run.check.prev_shares.get(i) {
            let mut p = p.clone();
            p.held.retain(|h, _| !run.check.freed_shares.contains(h));
            if let Err(e) = crate::shares::inv_unchanged(&p, v) {
                found.push((format!("moved {i} {e}"), format!("box{i}'s store: {e}")));
            }
        }
    }
    let ids: Vec<&usize> = views.keys().collect();
    let mut tagged: Vec<(String, String, Option<&'static str>)> = vec![];
    for (k, a) in ids.iter().enumerate() {
        for b in &ids[k + 1..] {
            if let Err(e) = crate::shares::inv_views_agree(&views[a], &views[b]) {
                // A share handed out from a stale view explains it.
                let cause = views[a]
                    .held
                    .keys()
                    .chain(views[b].held.keys())
                    .find_map(|h| run.check.share_cause.get(h).copied());
                tagged.push((
                    format!("views {a} {b} {e}"),
                    format!("box{a} and box{b}: {e}"),
                    cause,
                ));
            }
        }
    }
    run.check.prev_shares = views;
    for (k, d) in found {
        once(run, "shares_consistent", k, d);
    }
    for (k, d, cause) in tagged {
        once_caused(run, "shares_consistent", k, d, cause);
    }
}

// ---------- at rest ----------

/// After [`Run::finish`] healed everything: settle, converge, then the
/// at-rest invariants.
pub async fn at_rest(run: &mut Run) {
    // One leader within the bound.
    let t0 = tokio::time::Instant::now();
    let mut leader = None;
    while t0.elapsed() <= LEADER_BOUND {
        if let Some(l) = run.c.settled().await {
            leader = Some(l);
            break;
        }
        run.advance(Duration::from_secs(1)).await;
    }
    let Some(leader) = leader else {
        let l = run.c.leaders().await;
        run.violation(
            "leader_converges",
            format!("healed for {LEADER_BOUND:?}, leaders {l:?}"),
        );
        after_step(run).await;
        return;
    };
    run.report.elections_to_settle.push(t0.elapsed());
    // Let reconcilers and mirrors finish (deletes, restarts, attaches).
    run.advance(Duration::from_secs(45)).await;
    after_step(run).await;
    let leader = run.c.settled().await.unwrap_or(leader);

    stores_converge(run).await;
    // Twins seen before their double placement was: tag them now.
    let names: Vec<(String, &'static str)> = {
        let w = run.c.world();
        run.check
            .caused
            .iter()
            .map(|(id, c)| (w.name(id), *c))
            .collect()
    };
    for v in run.report.violations.iter_mut() {
        if v.invariant != "no_twins" || v.cause.is_some() {
            continue;
        }
        if let Some((_, c)) = names
            .iter()
            .find(|(n, _)| v.detail.contains(&format!("vm {n} ")))
        {
            v.cause = Some(c);
            v.detail += &format!(" [follows from known bug {c}]");
        }
    }
    let st = run.c.store_of(leader).await;
    no_lost_records(run, &st);
    deleted_stay_deleted(run, &st);
    identity_kept(run, &st);
    no_orphans(run, &st);
    fence_consistent(run).await;
    // The NVMe watch drops a controller nothing wants only after its grace
    // (nvme_orphan_grace_secs, then the next nvme_watch_secs pass).
    run.advance(Duration::from_secs(150 + 30)).await;
    let st = run.c.store_of(leader).await;
    volumes_at_rest(run, &st);
    volume_claims_released(run, &st);
}

async fn stores_converge(run: &mut Run) {
    let t0 = tokio::time::Instant::now();
    loop {
        let mut views = BTreeMap::new();
        for m in run.c.live_members() {
            views.insert(m, projection(&run.c.store_of(m).await));
        }
        let distinct: BTreeSet<&String> = views.values().collect();
        if distinct.len() <= 1 {
            return;
        }
        if t0.elapsed() > Duration::from_secs(30) {
            let mut it = views.iter();
            let (a, va) = it.next().unwrap();
            let (b, vb) = it.find(|(_, v)| *v != va).unwrap();
            run.violation(
                "stores_converge",
                format!(
                    "box{a} and box{b} disagree 30 s after settling:\n      box{a}: {va}\n      box{b}: {vb}"
                ),
            );
            return;
        }
        run.advance(Duration::from_secs(1)).await;
    }
}

fn no_lost_records(run: &mut Run, st: &crate::store::State) {
    let mut lost = vec![];
    let mut minority = 0;
    let c = &run.check;
    for (id, a) in &c.vms {
        if a.deleted.is_some() || st.vms.contains_key(id) {
            continue;
        }
        if c.durable(a.by.0, a.by.1) {
            lost.push(a.name.clone());
        } else {
            minority += 1;
        }
    }
    for (id, (by, at)) in &c.volumes {
        if !st.volumes.contains_key(id) {
            if c.durable(*by, *at) {
                lost.push(id.clone());
            } else {
                minority += 1;
            }
        }
    }
    run.report.minority_writes_dropped += minority;
    if !lost.is_empty() {
        run.violation(
            "no_lost_records",
            format!("acknowledged by a leader that kept a majority for {DURABLE:?} after, gone at rest: {lost:?}"),
        );
    }
    let missing: Vec<String> = run
        .c
        .live_members()
        .into_iter()
        .map(|i| run.c.members[i].name.clone())
        .filter(|n| !st.hosts.contains_key(n))
        .collect();
    if !missing.is_empty() {
        run.violation(
            "no_lost_records",
            format!("host records missing at rest: {missing:?}"),
        );
    }
}

fn deleted_stay_deleted(run: &mut Run, st: &crate::store::State) {
    let mut back = vec![];
    for (id, a) in &run.check.vms {
        if !a.deleted.is_some_and(|(by, at)| run.check.durable(by, at)) {
            continue;
        }
        let running = run.c.world().running_on(id);
        if st.vms.contains_key(id) || !running.is_empty() {
            back.push(format!(
                "{} (record: {:?}, running on {running:?})",
                a.name,
                st.vms.get(id).map(|v| v.phase)
            ));
        }
    }
    if !back.is_empty() {
        run.violation(
            "deleted_stay_deleted",
            format!("delete acknowledged by a leader that kept a majority for {DURABLE:?} after, back at rest: {back:?}"),
        );
    }
    let ghosts: Vec<String> = run
        .c
        .members
        .iter()
        .filter(|m| m.deleted && st.hosts.contains_key(&m.name))
        .map(|m| m.name.clone())
        .collect();
    if !ghosts.is_empty() {
        run.violation(
            "deleted_stay_deleted",
            format!("deleted boxes' host records back at rest: {ghosts:?}"),
        );
    }
}

fn identity_kept(run: &mut Run, st: &crate::store::State) {
    let mut out = vec![];
    for i in run.c.live_members() {
        let m = &run.c.members[i];
        let Some(h) = st.hosts.get(&m.name) else {
            continue;
        };
        let want = &m.own_record;
        if h.uri != want.uri || h.agent != want.agent || h.unusable.is_some() {
            let d = format!(
                "{}'s record at rest: uri {} agent {:?} unusable {:?}; it registered uri {} agent {:?}",
                m.name, h.uri, h.agent, h.unusable, want.uri, want.agent
            );
            out.push(d);
        }
        let url = m.sim.as_ref().map(|s| s.api_url.clone());
        if url.as_deref() != want.agent.as_deref() {
            out.push(format!("{}'s API URL moved: {url:?}", m.name));
        }
    }
    for d in out {
        run.violation("identity_kept", d);
    }
    for v in st.vms.values() {
        if let Some(first) = run.check.ip.get(&v.id)
            && v.ip != Some(*first)
        {
            let d = format!("vm {} had {first}, has {:?} at rest", v.spec.name, v.ip);
            run.violation("identity_kept", d);
        }
    }
}

fn no_orphans(run: &mut Run, st: &crate::store::State) {
    let running: Vec<(String, Uuid)> = run
        .c
        .world()
        .running
        .iter()
        .flat_map(|(b, s)| s.iter().map(|id| (b.clone(), *id)))
        .collect();
    let mut orphans = vec![];
    for (b, id) in &running {
        let ok = st.vms.get(id).is_some_and(|v| v.host.as_deref() == Some(b));
        if !ok {
            orphans.push(format!(
                "{} on {b} (record: {:?})",
                run.c.world().name(id),
                st.vms.get(id).map(|v| (v.host.clone(), v.phase))
            ));
        }
    }
    if !orphans.is_empty() {
        run.violation(
            "no_orphans",
            format!("domains running with no record placing them there: {orphans:?}"),
        );
    }
    let alive: BTreeSet<String> = run
        .c
        .live_members()
        .into_iter()
        .map(|i| run.c.members[i].name.clone())
        .collect();
    let mut idle = vec![];
    for v in st.vms.values() {
        let Some(h) = &v.host else { continue };
        if v.power != xdebbie_core::PowerIntent::On
            || !alive.contains(h)
            || matches!(
                v.phase,
                VmPhase::Pending | VmPhase::Failed | VmPhase::Deleting
            )
        {
            continue;
        }
        if !run.c.world().running_on(&v.id).contains(h) {
            idle.push(format!(
                "{} on {h} ({:?}: {:?})",
                v.spec.name, v.phase, v.message
            ));
        }
    }
    if !idle.is_empty() {
        run.violation(
            "no_orphans",
            format!("placed, powered on, host up, not running at rest: {idle:?}"),
        );
    }
}

async fn fence_consistent(run: &mut Run) {
    let running: BTreeMap<String, BTreeSet<Uuid>> = run.c.world().running.clone();
    let mut bad = vec![];
    for i in run.c.live_members() {
        let m = &run.c.members[i];
        let Some(mesh) = &m.mesh else { continue };
        let (own, expected) = mesh.fence_inputs();
        let own = own.unwrap_or_default();
        let st = run.c.store_of(i).await;
        let mac = |id: &Uuid| -> String {
            st.vms
                .get(id)
                .map(|v| v.mac())
                .unwrap_or_else(|| mac_of(id))
        };
        for id in running.get(&m.name).into_iter().flatten() {
            let mc = mac(id);
            if !(own.here.contains(&mc) || own.moving.contains(&mc) || expected.contains_key(&mc)) {
                bad.push(format!(
                    "{}'s fence does not let out {} ({mc}), which runs there",
                    m.name,
                    run.c.world().name(id)
                ));
            }
        }
        for (other, ids) in &running {
            if *other == m.name {
                continue;
            }
            for id in ids {
                let mc = mac(id);
                if own.here.contains(&mc) {
                    bad.push(format!(
                        "{}'s fence claims {} ({mc}), which runs on {other}: its frames are dropped",
                        m.name,
                        run.c.world().name(id)
                    ));
                }
            }
        }
    }
    if !bad.is_empty() {
        run.violation("fence_consistent", bad.join("; "));
    }
}

fn mac_of(id: &Uuid) -> String {
    let b = id.as_bytes();
    format!("52:54:00:{:02x}:{:02x}:{:02x}", b[0], b[1], b[2])
}

fn volumes_at_rest(run: &mut Run, st: &crate::store::State) {
    if pending("volume_one_holder") {
        return;
    }
    let conn = run.c.world().connected.clone();
    for (id, v) in &st.volumes {
        let want: BTreeSet<String> = v.attached.iter().map(|a| a.host.clone()).collect();
        let have = conn.get(id).cloned().unwrap_or_default();
        if want != have {
            let vm = v
                .attach_to
                .or(v.attached.as_ref().map(|a| a.vm))
                .and_then(|id| st.vms.get(&id))
                .map(|vm| format!("vm {} {:?} on {:?}", vm.spec.name, vm.phase, vm.host));
            let gone: Vec<&String> = want
                .iter()
                .chain(have.iter())
                .filter(|h| !st.hosts.contains_key(*h))
                .collect();
            // A deleted box whose record a stale store brought back (#74).
            let ghost = want.iter().chain(have.iter()).any(|h| {
                st.hosts.contains_key(h) && run.c.members.iter().any(|m| m.deleted && m.name == *h)
            });
            // Still plugged into a VM that runs where it is connected, and
            // the store has no attachment or detach under way for it: the
            // record was lost when a stale store replaced the majority's.
            let lost = {
                let w = run.c.world();
                v.attached.is_none()
                    && w.plugged.get(id).is_some_and(|(b, vm)| {
                        have.contains(b) && w.running.get(b).is_some_and(|r| r.contains(vm))
                    })
                    && !v
                        .message
                        .as_deref()
                        .is_some_and(|m| m.contains("waiting for host") || m.starts_with("detach"))
            } && run
                .report
                .violations
                .iter()
                .any(|x| x.invariant == "stale_leader_won");
            let ghost = ghost || lost;
            run.violation_caused(
                "volume_one_holder",
                format!(
                    "volume {id}: store says attached on {want:?}, connected on {have:?} (wanted by {vm:?}; hosts with no record: {gone:?}; message {:?})",
                    v.message
                ),
                ghost.then_some("stale_leader_won"),
            );
        }
    }
}

/// `volume_claims_released`: a box deleted from the mesh holds no claim on
/// a volume the store wants on a VM of a box that runs.
fn volume_claims_released(run: &mut Run, st: &crate::store::State) {
    let claims = run.c.world().claims.clone();
    let gone: BTreeSet<String> = run
        .c
        .members
        .iter()
        .filter(|m| m.deleted)
        .map(|m| m.name.clone())
        .collect();
    let live: BTreeSet<String> = run
        .c
        .live_members()
        .into_iter()
        .map(|i| run.c.members[i].name.clone())
        .collect();
    let mut stuck = vec![];
    for (id, v) in &st.volumes {
        let Some(vm) = v.attach_to.and_then(|vm| st.vms.get(&vm)) else {
            continue;
        };
        let on = vm.host.clone().unwrap_or_default();
        if let Some(holder) = claims.get(id)
            && gone.contains(holder)
            && live.contains(&on)
            && holder != &on
        {
            stuck.push(format!(
                "{id} (wanted on {} on {on}, claim held by deleted {holder}: {:?})",
                vm.spec.name, v.message
            ));
        }
    }
    if !stuck.is_empty() {
        run.violation(
            "volume_claims_released",
            format!("volumes stuck on a deleted box's claim: {stuck:?}"),
        );
    }
}
