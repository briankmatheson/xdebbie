// SPDX-License-Identifier: GPL-3.0-or-later
//! The real cases, by name. Each plays a hand-written schedule on the
//! churn cluster (with seeded workload), checks the step invariants all
//! along and the at-rest ones after the heal.

use std::time::Duration;

use super::churn::{Cut, Event, Pattern, Report, Run};

fn s(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// No violation but those a known bug explains (sweep.rs, `KNOWN`;
/// `CHURN_STRICT=1`: none at all). Known hits are printed.
fn assert_clean(r: Report) {
    let skip = super::sweep::skipped();
    if !r.violations.is_empty() {
        eprintln!("known bugs hit:\n{}", r.describe(&[]));
    }
    let f = r.failures(&skip);
    assert!(f.is_empty(), "{}", r.describe(&skip));
}

/// The leader of a settled cluster.
async fn leader(run: &Run) -> usize {
    for _ in 0..60 {
        if let Some(l) = run.c.settled().await {
            return l;
        }
        tokio::time::sleep(s(1)).await;
    }
    panic!("no leader");
}

/// Workload for a while: creates, a stop, a start, a delete, volumes.
fn workload(every: Duration) -> Vec<(Duration, Event)> {
    [
        Event::CreateVm,
        Event::CreateVm,
        Event::CreateVolume,
        Event::AttachVolume,
        Event::StopVm,
        Event::CreateVm,
        Event::DeleteVm,
        Event::StartVm,
        Event::DetachVolume,
        Event::CreateVm,
    ]
    .into_iter()
    .map(|e| (every, e))
    .collect()
}

/// 2026-11-28 (xdebbie#64): simply, OOM-thrashing, missed heartbeats in
/// bursts while still alive, won elections on its own side and drove
/// timesink's VMs. Two boxes, the follower thrashes for ten minutes while
/// the client keeps working.
#[tokio::test(start_paused = true)]
async fn simply_oom_thrash_wins_elections() {
    let mut run = Run::new(64, 2).await;
    let l = leader(&run).await;
    let other = 1 - l;
    run.play(&[(s(1), Event::Pattern(other, Pattern::Thrash, s(600)))])
        .await;
    for _ in 0..6 {
        run.play(&workload(s(10))).await;
    }
    run.soak(s(60), s(5)).await;
    assert_clean(run.finish().await);
}

/// The same with three boxes: the thrashing box is the one the others
/// follow.
#[tokio::test(start_paused = true)]
async fn simply_oom_thrash_wins_elections_three_boxes() {
    let mut run = Run::new(6464, 3).await;
    let l = leader(&run).await;
    run.play(&[(s(1), Event::Pattern(l, Pattern::Thrash, s(600)))])
        .await;
    for _ in 0..6 {
        run.play(&workload(s(10))).await;
    }
    run.soak(s(60), s(5)).await;
    assert_clean(run.finish().await);
}

/// The leader is cut off for ten minutes; the other two carry on (create,
/// delete, attach), then it comes back.
#[tokio::test(start_paused = true)]
async fn leader_cut_off_for_10_min() {
    let mut run = Run::new(10, 3).await;
    let l = leader(&run).await;
    run.play(&[(s(1), Event::Drop(l, Cut::Both))]).await;
    run.soak(s(30), s(5)).await;
    for _ in 0..5 {
        run.play(&workload(s(10))).await;
    }
    run.play(&[(s(30), Event::Rejoin(l))]).await;
    run.soak(s(90), s(5)).await;
    assert_clean(run.finish().await);
}

/// Five boxes split three ways ({0,1} {2,3} {4}), the client working on
/// every side; the groups heal one at a time.
#[tokio::test(start_paused = true)]
async fn three_way_split_then_staggered_heal() {
    let mut run = Run::new(3, 5).await;
    run.play(&[(s(1), Event::Split(vec![vec![0, 1], vec![2, 3], vec![4]]))])
        .await;
    run.play(&workload(s(8))).await;
    run.play(&[(s(20), Event::HealGroups(2, 4))]).await;
    run.play(&workload(s(8))).await;
    run.play(&[(s(20), Event::HealGroups(0, 2))]).await;
    run.soak(s(90), s(5)).await;
    assert_clean(run.finish().await);
}

/// A box restarts (process, from its state.json) on each side of a
/// partition while it lasts, the leader's side first.
#[tokio::test(start_paused = true)]
async fn box_restarts_mid_partition() {
    let mut run = Run::new(4, 3).await;
    let l = leader(&run).await;
    let others: Vec<usize> = (0..3).filter(|&i| i != l).collect();
    run.play(&[(s(1), Event::Split(vec![vec![l], others.clone()]))])
        .await;
    run.play(&workload(s(6))).await;
    run.play(&[
        (s(10), Event::Restart(l)),
        (s(20), Event::Restart(others[0])),
        (s(20), Event::Reboot(others[1])),
    ])
    .await;
    run.play(&workload(s(6))).await;
    run.play(&[(s(10), Event::HealAll)]).await;
    run.soak(s(90), s(5)).await;
    assert_clean(run.finish().await);
}

/// A box's link flaps faster than the heartbeat for five minutes.
#[tokio::test(start_paused = true)]
async fn flap_every_heartbeat_for_5_min() {
    let mut run = Run::new(5, 3).await;
    let l = leader(&run).await;
    let f = (l + 1) % 3;
    run.play(&[(
        s(1),
        Event::Pattern(
            f,
            Pattern::Flap {
                period: Duration::from_millis(500),
            },
            s(300),
        ),
    )])
    .await;
    for _ in 0..3 {
        run.play(&workload(s(9))).await;
    }
    run.soak(s(60), s(5)).await;
    assert_clean(run.finish().await);
}

/// The leader's link flaps: elections every few seconds.
#[tokio::test(start_paused = true)]
async fn leader_flaps_for_5_min() {
    let mut run = Run::new(55, 3).await;
    let l = leader(&run).await;
    run.play(&[(
        s(1),
        Event::Pattern(
            l,
            Pattern::Flap {
                period: Duration::from_millis(700),
            },
            s(300),
        ),
    )])
    .await;
    for _ in 0..3 {
        run.play(&workload(s(9))).await;
    }
    run.soak(s(60), s(5)).await;
    assert_clean(run.finish().await);
}

/// One-way loss: the leader hears nobody, but is heard; then a follower
/// is heard by nobody, but hears.
#[tokio::test(start_paused = true)]
async fn one_way_links() {
    let mut run = Run::new(1, 3).await;
    let l = leader(&run).await;
    run.play(&[(s(1), Event::Drop(l, Cut::In))]).await;
    run.play(&workload(s(8))).await;
    run.play(&[(s(5), Event::Rejoin(l))]).await;
    run.soak(s(30), s(5)).await;
    let l = leader(&run).await;
    let f = (l + 1) % 3;
    run.play(&[(s(1), Event::Drop(f, Cut::Out))]).await;
    run.play(&workload(s(8))).await;
    run.play(&[(s(5), Event::Rejoin(f))]).await;
    run.soak(s(60), s(5)).await;
    assert_clean(run.finish().await);
}

/// Heartbeats 6 s late (more than the 5 s leader timeout) from one box.
#[tokio::test(start_paused = true)]
async fn slow_link_past_the_heartbeat_timeout() {
    let mut run = Run::new(2, 3).await;
    let l = leader(&run).await;
    run.play(&[(s(1), Event::Slow(l, Duration::from_secs(6), s(180)))])
        .await;
    for _ in 0..2 {
        run.play(&workload(s(9))).await;
    }
    run.soak(s(60), s(5)).await;
    assert_clean(run.finish().await);
}

/// The leader's daemon dies and stays down; the rest carry on; it comes
/// back from its state.json.
#[tokio::test(start_paused = true)]
async fn leader_dies_and_comes_back() {
    let mut run = Run::new(8, 4).await;
    let l = leader(&run).await;
    run.play(&[(s(1), Event::Kill(l))]).await;
    run.play(&workload(s(8))).await;
    run.play(&[(s(10), Event::Restart(l))]).await;
    run.soak(s(90), s(5)).await;
    assert_clean(run.finish().await);
}

/// Boxes join and leave while the mesh is cut.
#[tokio::test(start_paused = true)]
async fn join_and_delete_boxes_under_churn() {
    let mut run = Run::new(9, 4).await;
    run.play(&[
        (s(1), Event::JoinBox),
        (s(20), Event::CreateVm),
        (s(10), Event::Drop(1, Cut::Both)),
        (s(10), Event::JoinBox),
        (s(20), Event::DeleteBox),
        (s(10), Event::Rejoin(1)),
    ])
    .await;
    run.play(&workload(s(8))).await;
    run.soak(s(60), s(5)).await;
    assert_clean(run.finish().await);
}
