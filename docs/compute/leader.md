# The leader

One box decides: it schedules, reconciles, and answers every cluster
request. The others forward to it, and take over if it goes.

With discovery off (the default) every box is its own leader, state
`standalone`, and decides only about the requests sent to it. With
discovery on, boxes on one LAN elect one leader
([Discovery](../network/discovery.md)).

## What you need

- For an elected leader: discovery on, on every box, on one L2 segment.

## Find the leader

```bash
xdctl leader
```

```text
asked   box0.example.org (https://box0.example.org:23443)  [follower, 2 peers]
leader  box1.example.org (https://box1.example.org:23443)
term    12/4c0e8f2a-6d1b-4f7e-9a53-1f0b2c3d4e5f
```

`GET /v1/leader` gives the same as JSON: `this`, `state` (`standalone`,
`follower`, `election` or `leader`), `is_leader`, `leader` (`null` during
an election), `peers` and `term` (0.28 and later; absent while nobody
leads).

## What the leader does

| Concern | Leader | Follower |
|---|---|---|
| The reconciler | runs every `reconcile_interval_secs` | idle |
| `/v1/hosts`, `/v1/vms`, `/v1/volumes`, `/v1/failure-domains`, `/v1/schedule`, `/v1/qos`, `/v1/token/rotate` | answers | forwards to the leader and relays the reply |
| `/v1/enroll...` | forwarded to the CA box (`ca_url`) | the same |
| `/v1/leader`, `/v1/network`, `/v1/token`, `/v1/enroll/token`, `/v1/mesh...`, `/v1/settings`, `/v1/version`, `/v1/client-config...`, `/v1/ca`, `/v1/cert`, `/v1/agent/...`, `/healthz` | answers for itself | answers for itself |
| The DHCP responder | answers | answers, unless `[network] leader_only = true` |

Forwarding adds the header `X-Xdebbie-Forwarded-By: HOSTNAME`. A request
that already carries it is never forwarded again: if leadership moved
between the two hops, the second box answers 503 and the client retries.
During an election a follower answers 503 with `Retry-After: 2`; if it
cannot reach the leader, 502 naming it. A relayed body may be up to 16 MiB.
The bearer token is checked on the box you asked and travels on with the
request, so every box must share one token.

`xdctl` takes `XDEBBIE_URL` as a list of seeds, asks the first that answers
who leads, and talks to the leader for the rest of the command. It waits up
to 20 seconds for an election. `xdctl mesh`, `xdctl version` and
`xdctl ca --chain` stay on the box you named; `xdctl image` talks to no
daemon at all.

## Election

Bully, by score. A follower that misses the leader's heartbeat for 5
seconds proposes itself. Boxes with a lower score vote for it; a box with a
higher score proposes itself in turn (unless it heard a leader in the last
5 seconds), and a candidate that hears a better proposal stands down and
votes for it. A majority of the boxes a candidate knows of (`n / 2 + 1`)
makes it leader, unless a box it heard in the last 5 seconds outranks it;
so does 10 seconds without a better proposal. A leader that hears a
higher-scored leader steps down.

A lone box leads 15 to 17 seconds after it starts, and so does the
survivor of a two-box cluster. With three or more boxes, the next best
takes over about 6 seconds after the last heartbeat. Winning the election
is not enough to drive another box's VMs or to place new ones: see
[Partitions](#partitions).

The score:

| Part | Points |
|---|---|
| State: VMs in the box's own store | 0 with none; 2000 plus 200 per VM, up to ten VMs |
| Uptime | 0-1000: 250 in the first hour, 750 at a day, then slowly more |
| Capacity | 0-1000: CPUs (128 is full marks) and memory (512 GiB) |
| Free resources | 0-1000 |
| Already the leader | 500 |
| Tiebreak | 0-1, from the node id |

State outweighs everything else, so the box that holds the cluster's VMs
leads, even straight after a restart, and an empty box only ever leads an
empty cluster.

### Terms

Each leadership is a *term* (0.28 and later): a number and a UUID. A box
makes a UUID when it starts an election; when it wins, its term is that
UUID and one more than the highest term number it has seen. The leader's
heartbeats carry its term and followers take it, so every box knows the
current one (`xdctl leader`, `GET /v1/leader`). Each box keeps the highest
number it has seen in `term.json` beside `state_file`, so a restart never
reuses one; a `term.json` that does not parse stops the daemon (move it
aside to start over).

Two leaders that meet (a partition healed) settle by score as before, and
the one that stays takes a term above both, so its term is the newest
anywhere. abe uses terms to answer only the current leader:
[Leader-signed requests](../storage/abe.md#leader-signed-requests).

## Followers keep up

Each box keeps its own `state.json`, and only the leader's moves. Two
tasks on every follower keep a leader change from handing the cluster to a
box that knows nothing:

- **The registrar.** Every box writes its own `[[hosts]]` entries into
  its own store at start as other boxes must see them, the leader
  included: `uri` is `qemu+tls://BRIDGE_ADDRESS/system` and `agent` is its
  own API URL (the *portable record*). Every 5 seconds a follower also
  `PUT`s them to the leader, and again every 60 seconds in case the
  leader's store went backwards. (`bootstrap --join` does it once, with
  the CA box.) A record never says `qemu:///system` to another box, so no
  box can read it as "my own libvirt".
- **The mirror.** Every 5 seconds a follower copies `/v1/hosts`, `/v1/vms`
  and `/v1/volumes` from the leader into its own store, keeping its own
  `[[hosts]]` entries as it wrote them. A new leader starts from a copy at
  most 5 seconds old, and every box's DHCP responder has the records it
  answers from.

The leader drives a host that has an `agent` through that box's daemon
(`POST /v1/agent/OP`): thin-pool disks, NVMe connects, seeds and base
images all live where the VM runs.

## Which box may drive a host

A box drives a host on its own libvirt only when the host is one of its
own `[[hosts]]` entries. Every other record goes to the agent it names, or,
for a host added by hand with no agent, over the URI it names. The leader
refuses, with an error that names the cause, any record that:

- has no `agent` and a URI that means this machine (`qemu:///system`,
  `localhost`, or one of this box's names or addresses), under a name that
  is not one of its own `[[hosts]]`:
  `host box0's record points at this box's own libvirt; refusing (xdebbie#64)`;
- names this daemon as its `agent` under a name it does not have;
- is marked `unusable` (below).

A box's agent refuses (409) a request for a host that is not one of its
own `[[hosts]]`.

The mirror never stores another box's record with a local URI and no
agent. It rewrites it from that box's advertised API URL when discovery
knows the box (`agent` set to that URL, `uri` to `qemu+tls://` the same
address). Otherwise it keeps the record but sets `unusable` to the reason,
and every op on it is refused until that box registers itself. A start
does the same to such records already in the store, and rewrites this
box's own records into the portable form, so a store an older release wrote is put
right before the reconciler runs.

The second-chance autostart at start (domains libvirt could not start
before LVM was active) skips a domain the store places on another host,
and logs it: that would be a second copy of a VM running there.

## Partitions

When the link between boxes is cut, each side may elect its own leader:
the election has no majority rule (with two boxes there is none to have).
What a leader may do is fenced instead (the *partition fence*):

- **It drives only what it reaches itself.** A host that is not one of
  this box's own counts as reachable only once this leader's own
  inventory call has reached it, within `host_stale_secs`. A `last_seen`
  copied from the previous leader proves nothing. Until then the host's
  VMs say `host NAME unreachable` and nothing is started, stopped or
  provisioned there.
- **It places nothing without a majority.** A Pending VM is placed only
  when the inventory pass just before (every `reconcile_interval_secs`)
  reached more than half of the boxes its store knows of (one per
  `agent`, this box included). Boxes heard earlier do not count: the
  other side of a cut elects a leader of its own after 5 seconds. A VM
  is placed only on a host that pass reached.
  Otherwise the VM stays Pending with `not placing: this leader has heard
  1 of the 2 boxes it knows of, not a majority (partition fence,
  xdebbie#64)`.
- **A VM is never moved off a host that cannot be reached.** Each box
  keeps running, and restarting, the VMs of its own hosts.

So in a two-box cluster cut in two, both sides lead, each restarts its own
VMs if they stop, neither touches the other's, and neither places a new
VM until the link is back. A single box with discovery on leads and places
alone (it is all the boxes it knows of). To place VMs while a dead box is
gone for good, remove its host (`xdctl host rm NAME`, after draining or
deleting its VMs).

The [MAC fence](../network/mesh.md#the-mac-fence) keeps a copy of a VM
started by mistake off the overlay, as a second line. With abe set to
`ABE_LEADER=require`, abe itself refuses whichever leader's term is older:
[Leader-signed requests](../storage/abe.md#leader-signed-requests).

## Testing churn

Boxes falling off the mesh and coming back is the common case, so it is
regressed in detail in `crates/xdebbied/src/churn_tests/`. Each simulated
box runs the daemon's real parts: the discovery engine and election, the
API, the reconciler, the dispatcher and agent, the mirror, the registrar
and the MAC fence bookkeeping. They run on the simulated LAN
(`discovery/sim.rs`) with a paused clock, over a fake libvirt that records
what really runs where. Calls between boxes are carried in process and
fail while the two cannot reach each other both ways.

The events are: a box drops off (both ways, or only what it sends or only
what it hears), the mesh splits in two or three, groups heal one at a
time, a link flaps faster than the heartbeat, a link is slow, and a box
OOM-thrashes (alive, but missing heartbeats in bursts). Daemons restart
from their `state.json`, die, or power-cycle (their VMs stop, and the
second-chance autostart runs), and the leader dies. The workload mixed in
creates, starts, stops and deletes VMs, attaches and detaches volumes, and
joins and removes boxes.

The invariants (`invariants.rs`, each a named function) are checked every
simulated second, after every event, and once everything is healed:

- `no_twins`, `wrong_libvirt`: no VM runs twice, and no box runs another
  box's VM on its own libvirt (xdebbie#64);
- `drive_only_reached`: a box drives another box only while it leads and
  after its own inventory call reached that box;
- `placement_majority`, `placed_once`: only a leader connected to a
  majority places a VM, and a VM is placed on one host only;
- `addresses_stable`, `identity_kept`: IPs, MACs, names, hosts and box
  records do not change across a drop and a rejoin;
- `leader_converges`, `stores_converge`: one leader within 60 s of the
  network being whole, and the same hosts, VMs and volumes in every store;
- `stale_leader_won`: the one leader after a heal is not a box that led
  without a majority while another box led with one;
- `no_lost_records`, `deleted_stay_deleted`, `no_orphans`: what a leader
  with a majority acknowledged (and kept a majority for 11 s after, two
  mirror pulls) survives the heal, deletes stay done, and every running
  domain has a record. Writes a minority leader acknowledged and the heal
  dropped are counted, not failed (see *What it does not do yet*);
- `fence_consistent`: each box's MAC fence lets its own VMs out and claims
  no other box's VMs;
- `volume_one_holder`: a volume has one holder (abe's claim, which the
  simulated abe keeps as [fenced volumes](../storage/fenced-volumes.md)
  takes it), and is connected only on that box;
- `shares_consistent`: address shares (`specs/abe-storage-addr.md`)
  never overlap, two boxes' views never disagree, a share never moves, and
  shares are handed out or freed only by a leader with a majority. The
  harness hands them out on join and frees them on box delete, as
  enrolment and delete will once they are wired.

`scenarios.rs` holds the real cases by name (`simply_oom_thrash_wins_elections`,
`leader_cut_off_for_10_min`, `three_way_split_then_staggered_heal`,
`box_restarts_mid_partition`, `flap_every_heartbeat_for_5_min`, and more).
`regress.rs` holds the bugs the sweep found, each cut down to a short
schedule. `sweep.rs` runs seeded random schedules on 3 to 7 boxes: by
default 24 seeds of 100 steps, which fits CI's debug build in under a
minute. Long sweeps want a release build (about 500 steps a second on 16
threads against 75): 200 seeds of 300 steps take some 2 minutes, 2000
some 20. A failure prints the seed, the step, the events before it and
the line that replays it:

```sh
cargo test -p xdebbied churn_tests                 # scenarios + the CI sweep
CHURN_SEEDS=2000 CHURN_STEPS=500 cargo test --release -p xdebbied churn_tests::sweep::churn_sweep -- --nocapture
CHURN_FIRST=10000 CHURN_SEEDS=500 cargo test ...   # another range (nightly)
CHURN_SEED=1234 CHURN_STEPS=300 cargo test -p xdebbied churn_tests::sweep::replay -- --ignored --nocapture
CHURN_WATCH=vm-3 CHURN_SEED=1234 ...               # every box's record of one VM, each second
XDEBBIE_SIM_TRACE=info CHURN_SEED=1234 ...         # every box's log, in simulated time
```

A seed always plays out the same way, and the first N steps of a seed are
the same whatever `CHURN_STEPS` is, so a failure at step N replays with
`CHURN_STEPS=N`. Bugs the current code is known to have are listed in
`sweep.rs` (`KNOWN`), each with its issue (xdebbie #74, #75, #76) and
the ignored regression test that shows it. A check that can tell a violation follows from one of them tags it.
The sweep and the scenarios print the known hits on every run but fail
only on the rest. `CHURN_STRICT=1` fails on those too.

## What it does not do yet

- There is no replicated store: a new leader starts from a copy up to 5
  seconds old. Writes made on both sides of a partition are not merged:
  when it heals, the side that steps down takes the other's store.
- abe does not yet refuse a second holder of a volume. Exclusive claims
  are coming in abe; xdebbied asks for them in a follow-up.
- Discovery needs one L2 segment with multicast. Boxes on different
  networks cannot elect a leader together.
- With discovery off, each box decides alone about what is sent to it.
  Point every client at the same box.

## If it goes wrong

- If `xdctl` prints *waiting for a leader election*, then an election is
  running; it waits up to 20 seconds.
- If a request answers 502 naming the leader, then the box you asked
  cannot reach it.
- If two boxes both say `leader`, then they do not hear each other
  ([Discovery](../network/discovery.md#if-it-goes-wrong)). Each drives
  only its own hosts and places nothing ([Partitions](#partitions)).
- If a VM says `host NAME's record points at this box's own libvirt`, or
  `is marked unusable`, then the leader holds a record of another box
  that only makes sense on that box. Upgrade that box and let it
  register: its portable record replaces the bad one.
- If Pending VMs say `not placing: this leader has heard ...`, then a box
  is unreachable. Bring it back, or remove its host.

## Reference

[`GET /v1/leader`](../reference/api.md#leader),
[`enable_discovery`](../reference/configuration.md#top-level-keys),
[`xdctl leader`](../reference/xdctl.md#boxes-and-the-ca).
