// SPDX-License-Identifier: GPL-3.0-or-later
//! Bugs the churn sweep found, each cut down to the smallest schedule
//! that shows it. A test stays `#[ignore = "bug: ..."]` until its fix
//! lands; the sweep lists the invariant under `KNOWN` meanwhile.

use std::time::Duration;

use super::churn::{Cut, Event, Run};

fn s(n: u64) -> Duration {
    Duration::from_secs(n)
}

async fn leader(run: &Run) -> usize {
    for _ in 0..60 {
        if let Some(l) = run.c.settled().await {
            return l;
        }
        tokio::time::sleep(s(1)).await;
    }
    panic!("no leader");
}

/// Sweep seeds 2, 5 (and most seeds of a long sweep): the leader is cut
/// off; the other two elect, and the client deletes two VMs there. On the
/// heal the old leader wins the election again (its store still holds
/// more VMs, and the score counts them) and its stale store replaces the
/// majority's: the deletes are undone and the VMs run again.
#[tokio::test(start_paused = true)]
#[ignore = "bug xdebbie#74: after a heal the election can pick the stale side's leader, whose store replaces the majority's (lost creates, undone deletes, orphaned domains)"]
async fn stale_leader_wins_the_heal_and_undoes_majority_deletes() {
    let mut run = Run::new(105, 3).await;
    let l = leader(&run).await;
    run.play(&[(s(1), Event::Drop(l, Cut::Both))]).await;
    run.soak(s(30), s(5)).await;
    run.play(&[(s(5), Event::DeleteVm), (s(5), Event::DeleteVm)])
        .await;
    run.soak(s(60), s(5)).await;
    run.play(&[(s(1), Event::Rejoin(l))]).await;
    run.soak(s(60), s(5)).await;
    let r = run.finish().await;
    let f = r.failures(&[]);
    assert!(f.is_empty(), "{}", r.describe(&[]));
}

/// Scenario one_way_links and others: a leader that can no longer reach
/// anyone keeps placing VMs for up to `host_stale_secs` (60 s), because
/// the majority check counts boxes heard within that window. The other
/// side elects a leader of its own after 5 s and places too.
/// Fixed: the check counts only the boxes the latest inventory pass
/// reached (reconcile.rs, `quorum`).
#[tokio::test(start_paused = true)]
async fn cut_off_leader_places_nothing() {
    let mut run = Run::new(106, 3).await;
    let l = leader(&run).await;
    run.play(&[(s(1), Event::Drop(l, Cut::Both))]).await;
    // The client is on the leader's side.
    for i in 0..3u128 {
        let id = uuid::Uuid::from_u128(0x5eed_0000 + i);
        let spec = serde_json::json!({"name": format!("late-{}", id.simple()), "image": "debian-13", "vcpus": 1, "memoryMib": 512, "diskGib": 10});
        let (code, _) = run
            .c
            .request(
                l,
                reqwest::Method::PUT,
                &format!("/v1/vms/{id}"),
                Some(spec),
            )
            .await
            .unwrap();
        assert_eq!(code, 201);
        run.soak(s(5), s(1)).await;
    }
    let r = run.finish().await;
    let f: Vec<_> = r
        .failures(&[])
        .into_iter()
        .filter(|v| v.invariant == "placement_majority")
        .collect();
    assert!(f.is_empty(), "{}", r.describe(&[]));
}

/// Sweep seeds 17, 23, 40, 43, 49, 50 (cut down): a VM waits Pending,
/// mirrored to every running box, because the leader cannot reach a
/// majority. The mesh splits, the boxes that were down come back on the
/// leader's side, and it places the VM there. Then the other side, whose
/// own leader still holds the stale Pending copy, merges back: for a
/// moment both leaders reach a majority, and the stale one places the VM
/// a second time and starts it. Two copies run (the #64 class).
async fn stale_leader_merge(seed: u64) -> super::churn::Report {
    let mut run = Run::new(seed, 5).await;
    let l = leader(&run).await;
    let others: Vec<usize> = (0..5).filter(|&i| i != l).collect();
    let b = others[0];
    // Three daemons down: the leader hears 2 of 5, places nothing.
    run.play(&[
        (s(1), Event::Kill(others[1])),
        (s(1), Event::Kill(others[2])),
        (s(1), Event::Kill(others[3])),
    ])
    .await;
    run.soak(s(20), s(5)).await;
    run.play(&[(s(1), Event::CreateVm), (s(1), Event::CreateVm)])
        .await;
    // Mirrored to b, still Pending everywhere.
    run.soak(s(15), s(5)).await;
    run.play(&[(s(1), Event::Split(vec![vec![l], vec![b]]))])
        .await;
    run.soak(s(20), s(5)).await;
    // A client on b's side creates VMs there (Pending: no majority). Its
    // store now holds the most VMs, which wins it the election later.
    for _ in 0..4 {
        run.play(&[(s(2), Event::CreateVmVia(b))]).await;
    }
    run.soak(s(15), s(5)).await;
    // The three come back on the leader's side: it places the VMs.
    run.play(&[
        (s(1), Event::Restart(others[1])),
        (s(1), Event::Restart(others[2])),
        (s(1), Event::Restart(others[3])),
    ])
    .await;
    run.soak(s(30), s(5)).await;
    run.play(&[(s(1), Event::HealAll)]).await;
    run.soak(s(30), s(1)).await;
    run.finish().await
}

/// See [`stale_leader_merge`].
#[tokio::test(start_paused = true)]
#[ignore = "bug xdebbie#74: after a heal the stale side's leader can win the election and place, start, a VM the majority side already runs (two copies)"]
async fn stale_leader_wins_the_merge_and_starts_a_second_copy() {
    let r = stale_leader_merge(2).await;
    let t = twins(&r);
    assert!(t.is_empty(), "{t:?}\n{}", r.describe(&[]));
}

fn twins(r: &super::churn::Report) -> Vec<String> {
    r.failures(&[])
        .into_iter()
        .filter(|v| v.invariant == "no_twins" || v.invariant == "placed_once")
        .map(|v| v.detail.clone())
        .collect()
}

/// Sweep seed 27 (cut down): four boxes split two and two, and a new box
/// joins each side. Each side's store knows five boxes (its own joiner
/// only), so each leader, reaching three, counts a majority of five: both
/// sides place, though six boxes are in the cluster.
#[tokio::test(start_paused = true)]
#[ignore = "bug xdebbie#76: a box that joins while the mesh is split is known to its side only; with a join on each side of an even split both sides count a majority and place"]
async fn joins_on_both_sides_of_a_split_give_two_majorities() {
    let mut run = Run::new(27, 4).await;
    run.play(&[(s(1), Event::Split(vec![vec![0, 1], vec![2, 3]]))])
        .await;
    run.soak(s(20), s(5)).await;
    // Each joiner comes up on its own side (moved there before its
    // registrar's first pass, 5 s after start).
    run.play(&[(s(1), Event::JoinBox)]).await;
    run.play(&[(s(0), Event::Split(vec![vec![0, 1, 4], vec![2, 3]]))])
        .await;
    run.play(&[(s(1), Event::JoinBox)]).await;
    run.play(&[(s(0), Event::Split(vec![vec![0, 1, 4], vec![2, 3, 5]]))])
        .await;
    run.soak(s(30), s(5)).await;
    for _ in 0..2 {
        for l in run.c.leaders().await {
            run.play(&[(s(1), Event::CreateVmVia(l))]).await;
        }
        run.soak(s(10), s(5)).await;
    }
    let r = run.finish().await;
    let f: Vec<_> = r
        .failures(&[])
        .into_iter()
        .filter(|v| v.invariant == "placement_majority")
        .collect();
    assert!(f.is_empty(), "{}", r.describe(&[]));
}

/// Sweep seeds 53, 57, 89 (cut down; no partition at all): the leader
/// places and starts a new VM, and its daemon dies a few seconds later
/// (the VM keeps running). The new leader's copy of the store is up to
/// 5 s old and still says Pending, so it places the VM again and starts
/// it on another box: two copies.
async fn failover_case(pre_ms: u64, kill_ms: u64) -> Vec<String> {
    let mut run = Run::new(89, 3).await;
    let l = leader(&run).await;
    let me = run.c.members[l].name.clone();
    // The followers' daemons restart at some moment, so their mirror
    // pulls no longer fall in step with the leader's reconcile passes.
    run.advance(Duration::from_millis(pre_ms)).await;
    for f in (0..3).filter(|&i| i != l) {
        run.apply(Event::Restart(f)).await;
    }
    run.soak(s(20), s(1)).await;
    // New VMs until the leader places one on its own box; it dies right
    // after (before the followers' next pull).
    for _ in 0..8 {
        run.apply(Event::CreateVmVia(l)).await;
        run.advance(Duration::from_millis(kill_ms)).await;
        let st = run.c.store_of(l).await;
        let newest = st.vms.values().max_by_key(|v| {
            v.spec
                .name
                .trim_start_matches("vm-")
                .parse::<u32>()
                .unwrap_or(0)
        });
        if newest.is_some_and(|v| v.host.as_deref() == Some(&me)) {
            break;
        }
        run.soak(Duration::from_millis(20_000 - kill_ms), s(1))
            .await;
    }
    run.apply(Event::Kill(l)).await;
    // The two left elect (up to 15 s) and the new leader places.
    run.soak(s(60), s(1)).await;
    let r = run.finish().await;
    twins(&r)
}

/// See [`failover_case`].
#[tokio::test(start_paused = true)]
#[ignore = "bug xdebbie#75: a leader that dies within one mirror pull of placing a VM leaves the next leader a copy that says Pending; it places and starts the VM a second time"]
async fn failover_right_after_a_placement_starts_a_second_copy() {
    let t = failover_case(700, 4500).await;
    assert!(t.is_empty(), "{t:?}");
}

/// Sweep seed 20, first 75 steps (a seed's first N steps are the same
/// whatever CHURN_STEPS is): a leader that led cut off, its view of the
/// address shares stale (leaders do not mirror), gets a majority back for
/// a moment and enrols a new box with the block another leader already
/// gave a box: two boxes, one share (#71's promise, broken by #74).
#[test]
#[ignore = "bug xdebbie#74: a leader with a stale view of the address shares (it led without a majority) hands out a block another box already holds"]
fn stale_leader_hands_out_a_share_another_box_holds() {
    let r = super::sweep::run_seed(20, 75);
    let f: Vec<_> = r
        .violations
        .iter()
        .filter(|v| v.invariant == "shares_consistent")
        .collect();
    assert!(f.is_empty(), "{}", r.describe(&[]));
}

/// Sweep seed 303 (cut down): a volume is attached to a VM on box X,
/// which takes abe's claim. The VM is deleted (the volume is unplugged;
/// the claim stays X's, as fenced volumes keeps it), then box X is removed
/// from the mesh (`DELETE /v1/hosts`). Asked for on a VM of another box,
/// the volume is refused for good: abe still says X holds it, and nothing
/// releases a deleted box's claims. Only an approved retry (two admins or
/// an owner) would take it.
#[tokio::test(start_paused = true)]
#[ignore = "bug xdebbie#77: deleting a box leaves its volume claims with abe; its volumes are refused everywhere until a retry is approved by hand"]
async fn deleting_a_box_leaves_its_volume_claims_stuck() {
    use reqwest::Method;
    use serde_json::json;
    let mut run = Run::new(303, 4).await;
    let l = leader(&run).await;
    run.play(&[(s(1), Event::CreateVolume)]).await;
    let st = run.c.store_of(l).await;
    let vol = st.volumes.keys().next().unwrap().clone();
    // A VM on a box other than the leader.
    let vm = st
        .vms
        .values()
        .find(|v| {
            v.host
                .as_deref()
                .is_some_and(|h| h != run.c.members[l].name)
        })
        .unwrap()
        .clone();
    let x = vm.host.clone().unwrap();
    let attach = |id: uuid::Uuid| Some(json!({ "vm": id }));
    let (code, _) = run
        .c
        .request(
            l,
            Method::POST,
            &format!("/v1/volumes/{vol}/attach"),
            attach(vm.id),
        )
        .await
        .unwrap();
    assert_eq!(code, 202);
    run.soak(s(20), s(5)).await;
    assert_eq!(run.c.world().claims.get(&vol), Some(&x), "attached on {x}");
    // Every VM on X goes, then X itself.
    for v in run.c.store_of(l).await.vms.values() {
        if v.host.as_deref() == Some(&x) {
            run.c
                .request(l, Method::DELETE, &format!("/v1/vms/{}", v.id), None)
                .await
                .unwrap();
        }
    }
    run.soak(s(30), s(5)).await;
    let xi = run.c.members.iter().position(|m| m.name == x).unwrap();
    run.c.kill(xi);
    run.c.members[xi].deleted = true;
    run.c.lan.set_unplugged(xi, true);
    let (code, _) = run
        .c
        .request(l, Method::DELETE, &format!("/v1/hosts/{x}"), None)
        .await
        .unwrap();
    assert_eq!(code, 204);
    // The volume on a VM of another box (not X, not deleted).
    let other = run
        .c
        .store_of(l)
        .await
        .vms
        .values()
        .find(|v| v.host.as_deref().is_some_and(|h| h != x))
        .unwrap()
        .clone();
    let (code, _) = run
        .c
        .request(
            l,
            Method::POST,
            &format!("/v1/volumes/{vol}/attach"),
            attach(other.id),
        )
        .await
        .unwrap();
    assert_eq!(code, 202);
    run.soak(s(60), s(5)).await;
    let r = run.finish().await;
    let f: Vec<_> = r
        .violations
        .iter()
        .filter(|v| v.invariant == "volume_claims_released")
        .collect();
    assert!(f.is_empty(), "{}", r.describe(&[]));
}
