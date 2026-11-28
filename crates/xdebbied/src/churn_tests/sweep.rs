// SPDX-License-Identifier: GPL-3.0-or-later
//! Randomized churn: `CHURN_SEEDS` seeds (default 24) of `CHURN_STEPS`
//! steps (default 100) on 3-7 boxes, in parallel, one paused-clock
//! runtime per seed. The default fits CI's debug build in well under a
//! minute; a debug build plays about 75 steps a second on 16 threads, a
//! release build (`--release`) about 500, so 200 x 300 takes some 2
//! minutes there and 2000 x 300 some 20. A failing seed prints its events and the line that
//! replays it: `CHURN_SEED=S CHURN_STEPS=N cargo test -p xdebbied
//! churn_tests::sweep::replay -- --ignored --nocapture`.
//! `CHURN_FIRST` moves the first seed (nightly runs use a new range).

use std::{
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use super::{
    churn::{Report, Run},
    invariants::{INVARIANTS, PENDING},
};

/// A bug current main has, found by the sweep.
pub struct Known {
    /// The invariant (or, for a bug no invariant names, the cause a
    /// check tags its violations with).
    pub name: &'static str,
    /// The bug, and the `#[ignore]`d regression tests that show it.
    pub why: &'static str,
    /// Invariants excused in a run where `name` was violated (what the
    /// bug causes, when a check cannot tell which records it touched).
    pub excuses_in_run: &'static [&'static str],
}

/// The bugs the default sweep reports but does not fail on: every run
/// prints how many seeds hit each. A violation is excused only when its
/// check tagged it with one of these, or it is in `excuses_in_run` of a
/// bug that happened in the same run; any other failure fails the sweep.
/// `CHURN_STRICT=1` fails on everything.
pub const KNOWN: &[Known] = &[
    Known {
        name: "stale_leader_won",
        why: "xdebbie#74: a leader that led without a majority keeps acting on its stale store after a heal: it can win the election (it outscores on VM count) and its store replaces the majority's (creates lost, deletes undone, domains orphaned), and in the moment a merge gives it a majority, or once it won, it places and starts VMs the majority side already runs (two copies) ; from that view it can also hand out an address share another box holds (regress::stale_leader_wins_the_heal_and_undoes_majority_deletes, regress::stale_leader_wins_the_merge_and_starts_a_second_copy, regress::stale_leader_hands_out_a_share_another_box_holds)",
        excuses_in_run: &[
            "no_lost_records",
            "deleted_stay_deleted",
            "no_orphans",
            "fence_consistent",
        ],
    },
    Known {
        name: "failover_within_mirror_lag",
        why: "xdebbie#75: a box becomes leader with a copy of the store older than the last placement: the leader that placed and started a VM died, was cut off, or its link flapped so every mirror pull failed, before the followers copied it; the new leader places and starts the VM again elsewhere: two copies, no partition needed (regress::failover_right_after_a_placement_starts_a_second_copy; sweep seeds 21, 122 are the cut-off and flapping forms)",
        excuses_in_run: &[],
    },
    Known {
        name: "volume_claims_released",
        why: "xdebbie#77: deleting a box leaves its volume claims with abe: its volumes are refused on every other box until a retry is approved by hand (regress::deleting_a_box_leaves_its_volume_claims_stuck)",
        excuses_in_run: &[],
    },
    Known {
        name: "join_during_split",
        why: "xdebbie#76: a box that joins while the mesh is split is known to its side only, so the other side's majority check counts too few boxes; with a join on each side of an even split both sides place (regress::joins_on_both_sides_of_a_split_give_two_majorities)",
        excuses_in_run: &[],
    },
];

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Boxes for a seed: 3 to 7, from the seed itself.
pub fn boxes_for(seed: u64) -> usize {
    3 + (seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 60) as usize % 5
}

/// One seed, on a runtime of its own.
pub fn run_seed(seed: u64, steps: usize) -> Report {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    rt.block_on(async move {
        let mut run = Run::new(seed, boxes_for(seed)).await;
        for _ in 0..steps {
            run.random_step().await;
        }
        run.finish().await
    })
}

pub fn skipped() -> Vec<&'static str> {
    if std::env::var("CHURN_STRICT").ok().as_deref() == Some("1") {
        vec![]
    } else {
        KNOWN.iter().map(|k| k.name).collect()
    }
}

/// Run `seeds` from `first`, `steps` each; panic with every failing seed.
fn sweep(first: u64, seeds: u64, steps: usize) {
    let t0 = std::time::Instant::now();
    let next = AtomicU64::new(first);
    let reports = Mutex::new(Vec::<Report>::new());
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(seeds as usize)
        .max(1);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let seed = next.fetch_add(1, Ordering::SeqCst);
                    if seed >= first + seeds {
                        break;
                    }
                    let r = run_seed(seed, steps);
                    reports.lock().unwrap().push(r);
                }
            });
        }
    });
    let mut reports = reports.into_inner().unwrap();
    reports.sort_by_key(|r| r.seed);
    let skip = skipped();
    let mut hits: std::collections::BTreeMap<&str, Vec<u64>> = Default::default();
    for r in &reports {
        for v in &r.violations {
            let e = hits.entry(v.invariant).or_default();
            if e.last() != Some(&r.seed) {
                e.push(r.seed);
            }
        }
    }
    let sim: Duration = reports.iter().map(|r| r.sim_time).sum();
    let placements: usize = reports.iter().map(|r| r.placements).sum();
    let creates: usize = reports.iter().map(|r| r.acked_creates).sum();
    let dropped: usize = reports.iter().map(|r| r.minority_writes_dropped).sum();
    let settle = reports
        .iter()
        .flat_map(|r| r.elections_to_settle.iter())
        .max()
        .copied()
        .unwrap_or_default();
    eprintln!(
        "churn sweep: seeds {first}..{} x {steps} steps on {threads} threads in {:.1} s ({:.1} h simulated); {creates} creates acknowledged, {placements} placements, {dropped} minority writes dropped at heal (documented), slowest settle after heal {:.1} s",
        first + seeds,
        t0.elapsed().as_secs_f64(),
        sim.as_secs_f64() / 3600.0,
        settle.as_secs_f64(),
    );
    for (inv, why) in INVARIANTS {
        let h = hits.get(inv).map(|v| v.len()).unwrap_or(0);
        let tag = if PENDING.iter().any(|(n, _)| n == inv) {
            " [pending]"
        } else if KNOWN.iter().any(|k| k.name == *inv) {
            " [known bug]"
        } else {
            ""
        };
        let first_seeds: Vec<u64> = hits
            .get(inv)
            .map(|v| v.iter().take(8).copied().collect())
            .unwrap_or_default();
        eprintln!("  {inv}{tag}: {h} seed(s) {first_seeds:?} -- {why}");
    }
    for k in KNOWN {
        let n = reports
            .iter()
            .filter(|r| {
                r.violations
                    .iter()
                    .any(|v| v.invariant == k.name || v.cause == Some(k.name))
            })
            .count();
        eprintln!(
            "  known bug {} in {n} seed(s){}: {}",
            k.name,
            if skip.is_empty() {
                ""
            } else {
                ", not failing the sweep"
            },
            k.why
        );
    }
    let failing: Vec<&Report> = reports
        .iter()
        .filter(|r| !r.failures(&skip).is_empty())
        .collect();
    if !failing.is_empty() {
        let mut msg = format!("{} of {seeds} churn seeds failed:\n", failing.len());
        for r in failing.iter().take(5) {
            msg += &r.describe(&skip);
        }
        let all: Vec<u64> = failing.iter().map(|r| r.seed).collect();
        msg += &format!("failing seeds: {all:?}\n");
        panic!("{msg}");
    }
}

/// The CI sweep; `CHURN_SEEDS`, `CHURN_STEPS`, `CHURN_FIRST` for more.
#[test]
fn churn_sweep() {
    let first = env("CHURN_FIRST", 1);
    sweep(
        first,
        env("CHURN_SEEDS", 24),
        env("CHURN_STEPS", 100) as usize,
    );
}

/// One seed, its whole trace printed: `CHURN_SEED=S [CHURN_STEPS=N]`.
#[test]
#[ignore = "replays CHURN_SEED; run by hand"]
fn replay() {
    let Ok(seed) = std::env::var("CHURN_SEED") else {
        eprintln!("set CHURN_SEED");
        return;
    };
    let seed: u64 = seed.parse().expect("CHURN_SEED is a number");
    let r = run_seed(seed, env("CHURN_STEPS", 300) as usize);
    for t in &r.trace {
        eprintln!("{t}");
    }
    let skip = skipped();
    eprintln!("{}", r.describe(&[]));
    assert!(r.failures(&skip).is_empty(), "{}", r.describe(&skip));
}

/// The same seed plays out the same way, side by side with other seeds or
/// alone.
#[test]
fn a_seed_replays_identically() {
    let alone = run_seed(18, 80);
    let side_by_side: Vec<Report> = std::thread::scope(|s| {
        let h: Vec<_> = [18, 19, 18]
            .into_iter()
            .map(|seed| s.spawn(move || run_seed(seed, 80)))
            .collect();
        h.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(alone.trace, side_by_side[0].trace);
    assert_eq!(alone.trace, side_by_side[2].trace);
    let v = |r: &Report| -> Vec<String> { r.violations.iter().map(|v| v.detail.clone()).collect() };
    assert_eq!(v(&alone), v(&side_by_side[0]));
}
