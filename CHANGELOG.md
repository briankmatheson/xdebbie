# Changelog

All notable changes to XDebbie will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.37.1] - 2026-12-11

### Fixed
- Front door: the holder no longer fails every pass on
  `ip route flush table 2323` when that table was never filled.

## [0.37.0] - 2026-12-11

### Added
- `[[frontdoor.forward]]`: port forwards that follow the front door. The
  holder DNATs the door's address (and `public_ip`, for hairpin) to each
  target; every other box routes the targets' replies to the holder
  (fwmark `0x2323`, table 2323, via the holder's bridge address), so the
  services see the client's own address and the forwards move with the
  door. Replaces forwards set by hand on one box
  (docs/network/frontdoor.md, "Port forwards").

## [0.36.2] - 2026-12-10

### Fixed
- Every box with `[frontdoor]` held the door at once: ufw dropped the
  other boxes' VRRP adverts (protocol 112), so each keepalived heard only
  itself and the door's address and MAC were on two boxes. xdebbied now
  allows VRRP in on the front door's interface, when the door starts and
  as part of bootstrap's firewall (removed again with `[frontdoor]`).

## [0.36.1] - 2026-12-10

### Fixed
- The front door's DHCP lease: the client asked on the door's own link,
  which has no IPv4 address before the ACK, and Linux drops IPv4 arriving
  on such a link while rp_filter is on, so the router's OFFER never
  reached it ("no DHCP reply"). It now asks on the LAN interface from the
  door's MAC through a raw socket, the way DHCP clients do.
- The front door flapped while DHCP had no answer: a pass waiting on the
  server (up to half a minute) stopped touching the alive file, so
  keepalived gave the door away. The alive file has its own timer now.
- xdebbied could not write `/etc/keepalived/keepalived.conf`: the unit's
  `ProtectSystem=full` left it read-only. `ReadWritePaths` now includes
  `-/etc/keepalived`.

## [0.36.0] - 2026-12-10

### Added
- zoneleader-follow points the box's own resolver at the follower when it
  starts (`zoneleader resolver on`): a systemd-resolved drop-in for the
  zones, or the follower's address on NetworkManager's default-route
  connection. Before, a box asked the LAN's resolver, which could answer
  mesh names with a public address. `ZONELEADER_RESOLVER=off` skips it;
  removing the package undoes it (docs/network/dns.md).
- `[ca_openbao]`: the cluster CA key can live in OpenBao's Transit engine,
  imported once and not exportable, instead of `/etc/xdebbie/api-ca-key.pem`
  on the first box. Each box logs in with its own sign-only AppRole and
  signs approvals and renewals through it; certificates are built here as
  before, and every signature is checked against the CA certificate before
  use. Plain http is refused except to loopback.
- `[frontdoor]`: one LAN address any box can hold, for the router's port
  forward and laptops. keepalived (VRRP) elects the holder; xdebbied writes
  keepalived's configuration, puts the address (fixed, or leased by DHCP as
  `aviary` on the VRRP MAC) on a link with the VRRP virtual MAC, sends
  gratuitous ARP, and says in its heartbeat that it holds the door.
  `GET /v1/frontdoor` shows who does (docs/network/frontdoor.md).

## [0.35.0] - 2026-12-08

### Added
- `xdctl vm rm --keep-disks` (`DELETE /v1/vms/ID?keep_disks=true`) deletes
  a VM but keeps its root and data disks, renamed `NAME-kept-ID` so a new
  VM with the same name never boots them; abe volumes are disconnected and
  released, not deleted. It combines with `--force` for a protected VM;
  a repeated delete can turn it on, never off. Every box needs this
  xdebbied first: an older box is not asked, and the VM waits in
  `Deleting` until it is upgraded (docs/compute/vms.md).

### Fixed
- VM MACs are unique. The leader assigns each new VM a MAC under the same
  lock as its address and stores it on the record: `52:54:00:` plus the
  id's first three bytes when free, otherwise the next free one on a fixed
  walk, never in the boxes' `52:54:00:23`/`:24` space. A clash no longer
  gives two VMs one MAC, and the create still succeeds. Existing VMs keep
  the MAC derived from their id. Two records sharing a MAC are logged as
  an error and shown as `macProblem` in `GET /v1/vms`. Upgrade every box:
  an older one derives MACs from the id.
- Deleting a VM on local storage without LVM now deletes its raw data disk
  (`NAME-data.raw`) too; a new VM of the same name used to get the old
  data. A live migration no longer leaves that disk behind on the old host.

## [0.34.1] - 2026-12-07

### Fixed
- The `zoneleader follow` tests take a loopback port free for both UDP and
  TCP; a clash with another test failed the 0.34.0 build, which published
  nothing.

## [0.34.0] - 2026-12-07

### Added
- `zoneleader follow`: every box's copy of the mesh's DNS zones, and its
  DNS. It copies each zone from the leader (SOA every 15 s, and at once on
  NOTIFY), keeps the last whole copy on disk so a box answers while the
  leader is away, answers the zones' names itself and forwards the rest to
  the box's own resolvers. Shipped in the xdebbied package with
  `zoneleader-follow.service`, which starts once
  `/etc/xdebbie/zoneleader-follow.env` exists (docs/network/dns.md).

### Changed
- The zone leader lets every box xdebbied lists transfer its zones and
  sends each one NOTIFY, with nothing to set per box; NOTIFY goes to every
  target at once.

## [0.33.0] - 2026-12-06

### Added
- `zoneleader` takes DNS-01 challenges by signed update (RFC 2136, TSIG
  HMAC-SHA256): TXT records at `_acme-challenge.NAME`, only for a NAME
  the zone publishes. cert-manager's RFC 2136 solver works with it.
- `zoneleader` can run as several replicas that share their serials and
  challenges in Postgres (`PGHOST` and the other libpq variables; TLS
  required), and can serve other zones with fixed names from the declared
  list (`zones`). Its image is built on every release tag.
- `zoneleader check ZONE`, for a readiness probe; `ZONELEADER_SECONDARIES`
  takes networks (`ADDR/BITS`) as well as addresses.

## [0.32.0] - 2026-12-06

### Added
- `GET /v1/dns` and `dns_token_file`: the names and addresses a DNS zone
  needs (VM names and mesh addresses, box names, peer endpoints, reserved
  addresses) and nothing else, behind a token that opens only that route.
- `zoneleader`: a new crate, the one leader for the mesh's DNS zones. It
  builds the mesh, LAN and reverse zones from `GET /v1/dns` and a declared
  list, never with wildcards, and serves them to CoreDNS secondaries by
  zone transfer, with NOTIFY when they change.

## [0.31.0] - 2026-12-04

### Added
- `boxes_token_file`: a token that lists, approves and denies the enrolments
  of boxes and nothing else, so the Aviary page can let a new box in.

### Fixed
- Creating or moving a volume carries on when the client stops waiting, and
  `xdctl` waits long enough for a slow disk.
- A VM move that fails no longer leaves a copy of the VM's memory on the box
  it was moving to.

## [0.30.0] - 2026-12-03

### Added
- A box that lacks a VM's base image downloads it from the leader.
- `xdctl volume move ID --host HOST` moves a volume to another host's abe
  while its VM uses it.

### Fixed
- Bootstrap could not turn on libvirt's TLS port while libvirtd was running,
  so other boxes could not reach a new box's libvirt and VMs could not move
  to it.

## [0.29.0] - 2026-12-03

### Changed
- Discovery and election go over the mesh whenever they can, and boxes dial
  each other's API at its mesh address while it answers there. The LAN is
  the fallback, and how a box that has not joined finds the cluster.

## [0.28.3] - 2026-12-03

### Fixed
- A disk that was plugged into a VM before the VM moved to another box could
  not be unplugged there ("No disk found whose source path or target is
  ..."), so its pod could not move and the volume could not be deleted.

## [0.28.2] - 2026-12-03

### Fixed
- Upgrading a joined box re-registered it without its agent, so for a few
  seconds the leader drove that box itself and tried to claim its abe
  volumes ("claim refused" alarms; abe refused them). Bootstrap now sends
  the agent, the leader keeps the one it knows, and a box never claims or
  connects an abe disk for a VM on another box.
- `xdctl host cordon` (and `drain`) on a box that does not lead was undone
  within a minute, when that box next re-sent its record.

## [0.28.1] - 2026-12-02

### Fixed
- An abe request whose signature cannot be had (the leader does not answer
  within `abe_sign_timeout_secs`, default 3, or this box has no key) goes
  unsigned instead of failing; abe decides. With `ABE_LEADER=none` it
  answers as before, with `require` it refuses. In 0.28.0 a follower's abe calls failed whenever
  the leader could not be reached, even against an abe on its own.

- A move failed at the restore on real libvirt ("Target domain name
  'w10-md-timesink-...' does not match source 'w10-md-simplyaviary-...'")
  and went back to the source: the destination renamed the domain, which
  `virsh restore` refuses. The domain now keeps its name through the move
  and takes the new host's name at its next start.

### Added
- `abe_sign_timeout_secs` (default 3): how long a box that does not lead
  waits for the leader to sign an abe request.

## [0.28.0] - 2026-12-02

### Added
- Election terms: each leadership is a number and a UUID. A box makes a
  UUID when it starts an election; the winner's term is that UUID and one
  more than any number it has seen. Heartbeats carry it, followers take it,
  `xdctl leader` and `GET /v1/leader` show it, and `term.json` beside
  `state_file` keeps the highest number across restarts. Two leaders that
  meet settle by score as before; the one that stays takes a newer term.
- Every abe request is signed by the leader in its term (abe >= 0.14 with
  `ABE_LEADER=log` or `require` checks it; other abes ignore the headers).
  Followers get their requests signed through the leader
  (`POST /v1/abe/sign`), which refuses once it no longer leads. The leader
  names itself to every abe (`POST /leader`). docs/storage/abe.md,
  "Leader-signed requests", has the switch-over.

## [0.27.2] - 2026-12-02

### Changed
- An abe-backed VM's move pins its fences to one epoch: the source hands
  the leader the epoch each claim was released at, and the destination
  claims at exactly that epoch, without reading the claim first. A claim
  anyone made in between (another box, a deposed leader's move) makes the
  destination's claim fail, and the VM goes back to the source. Before,
  the destination took whatever epoch it read, so between the release
  and its claim any box could take the volume.

### Fixed
- Moving an abe-backed VM off a box that is not the leader failed: the
  leader asked the source for the saved memory (`move-state`) without a
  JSON content type, the agent answered 415, and the VM went back.

## [0.27.1] - 2026-12-02

### Fixed
- `xdctl vm migrate --to BOX` moves a VM to the box named even when that
  box is in another failure domain. Before, a CAPI machine's failure
  domain (set once, when it was made) refused it: "no host satisfies the
  request: 1×failure domain, 1×pinned elsewhere". Without `--to` the
  scheduler still keeps the VM in its domain, and the VM's spec keeps it.

## [0.27.0] - 2026-12-02

### Added
- abe-backed VMs move between boxes (`xdctl vm migrate`, `xdctl host
  drain`): pause, sync (flush every abe device), move the VM (its memory
  saved and streamed through the leader), move the fences (the source
  releases each claim, the destination claims and connects), unpause
  (restore paused, resume). Attached volumes go with it. If the
  destination fails, the source takes the VM back. Before, they were
  refused ("live migration of abe-backed VMs is not supported yet").
  Needs abe >= 0.13 on the boxes that export the disks.

### Fixed
- Detaching a volume gives its abe claim back (abe >= 0.13, `POST
  /claim/ID/release`), so the box the volume goes to next can claim it.
  Before, the box it left kept the claim and every other box was refused
  until two admins approved a takeover: a Kubernetes pod on an abe volume
  could not follow a drain to a VM on another box.

## [0.26.0] - 2026-12-01

### Added
- `volumes_token_file`: a token that opens the volume API (`GET`/`POST
  /v1/volumes`, `GET`/`DELETE /v1/volumes/{id}`, `POST
  /v1/volumes/{id}/attach`, `/detach`, `/grow`) and `GET /v1/qos`, and
  answers 403 everywhere else. It is everything abe-csi calls, so the CSI
  driver's Secret no longer has to hold the cluster token, which can also
  delete VMs, rotate the token and change settings. Like the other narrow
  tokens it is optional, not rotated, and the same file goes on every box
  the driver reaches. `bootstrap` sets `/etc/xdebbie/volumes-token` to
  root:root 0400 when it is there.

### Changed
- No CPU overcommit by default: `cpu_overcommit` defaults to 1.0 (was 4.0)
  and bootstrap writes 1.0 (was 2.0), so a host schedules as many vCPUs as
  it has CPU threads, less `reserved_cpus`. Hosts that set it keep their
  value; change `[[hosts]] cpu_overcommit` to move an existing box.
- `xdctl host add --cpu-overcommit` defaults to 1.0 too (was 4.0, missed
  by the change above).
- Docs checked against the code before the release: the 1.0 CPU default
  in scheduling, limits and the API example; `bootstrap --force` on the
  CA box makes a new API token (now said in `xdebbied bootstrap --help`,
  Boxes and the xdebbied reference); which top-level keys it does not
  carry over (also `ca_*`, `nvme_*`, `abe_port_*`); NVMe controller loss
  is 600 s, not for ever, since 0.25; `max_vms_per_box`, address shares
  and the NVMe backoff and watch in Limits; `fenced.json` and the AppArmor
  files in Files and ports; two scheduler reasons in Troubleshooting.

### Fixed
- The package ships `/etc/apparmor.d/abstractions/libvirt-qemu.d/xdebbie`
  (a conffile): qemu may read seed ISOs, LVM thin LVs and ABE NVMe/TCP
  namespaces. simplyaviary's first VM with an ABE root disk could not
  start: AppArmor denied the seed ISO and the namespace's sysfs, and the
  box had no local rules at all. `scripts/verify-package.sh` checks the file
  ships as a conffile.
- Bootstrap opens abe's ports on the underlay: the API port (from the box's
  own `[[hosts]]` `abe` URL) and the export range (`abe_port_min`..
  `abe_port_max`) on `wg-flock`, from the underlay network, to that
  address only, when the URL's address is on the underlay. They were a
  manual setup step; a box that missed it (simply, 2026-11-30) answered
  ping but dropped TCP, so volumes could not be made there from the leader
  nor attached from other boxes. Rules are tagged `xdebbie abe ... on
  wg-flock`; hand-made `abe nvme/tcp` / `abe api` rules may be deleted.

## [0.25.0] - 2026-11-28

Fenced volumes, abe on port 2, and the groundwork for the storage network.

**Upgrade notes**
- abe's API is on port 2 everywhere (examples, firewall fallback, docs);
  the default abe listen address is `10.222.222.0:2` on the loopback (abe
  0.11). Boxes keep working with their explicit `ABE_LISTEN=10.22.X.1:2`.
- New NVMe/TCP connections give up after 10 minutes without abe
  (`nvme_ctrl_loss_tmo_secs = 600`; the guest then sees I/O errors). Set
  `-1` for the old retry-forever behaviour. Connections made before the
  upgrade keep their old setting until they reconnect.
- xdebbied now claims every abe volume before connecting (needs abe 0.10+
  with claims; older abe falls back to `GET /id`). A volume refused or lost
  to another holder is given up after about 8.5 minutes and stays given up,
  also across restarts, until two admins or an owner approve a retry.
- The NVMe watch disconnects controllers no VM on the box uses after
  120 s (`nvme_watch_secs = 0` turns it off).
- Before upgrading abe to 0.10+ on any box: list fences whose client is not
  the host actually using the volume (`GET /claim/<id>`) and fix them first
  (2026-11-28: a stale fence cut the rightful host's connections).
- Address shares (`box_share_prefix`, default /24) and the 250-VM cap
  (`max_vms_per_box`) are recorded and enforced; enrolment and delete don't
  hand out or free shares yet. Upgrade every box before shares are used.
- Known, not fixed in this release (regression tests in place, ignored
  until fixed): a leader that ran a minority side can win the election
  after a heal and replace the majority's store (#74; also hands out an
  address share twice); a failover within the 5 s mirror lag can start a
  VM a second time (#75); joins on both sides of a split give both sides
  a majority (#76). abe claims keep a volume connected on one box only.

### Fixed
- The partition fence's majority check counted the boxes this leader had
  heard within `host_stale_secs` (60 s), so a leader cut off from the rest
  kept placing Pending VMs for up to a minute after the other side had
  elected a leader of its own and placed too. It now counts only the
  boxes its latest inventory pass (the one just before scheduling)
  reached, and places a VM only on a host that pass reached (a host heard
  up to a minute ago could be cut off, and the VM sat Provisioning there).
  Found by the churn tests
  (`churn_tests::regress::cut_off_leader_places_nothing`).

### Added
- The storage gate: with `[network] storage_cidr` set, xdebbied checks the
  kernel's route table (`ip -j -4 route show type blackhole`, any metric)
  at start and every 30 s for a blackhole route over the whole storage
  network, logs at ERROR while there is none, and shows it as `storage`
  in `GET /v1/network`. Storage addressing (abe's 10.24 address, its DNS
  name, its listen list) is built on top of it and stays off while it is
  closed. Nothing else changes yet.
- The groundwork for abe on the storage network
  (`specs/abe-storage-addr.md`): a box's storage address is its block's
  first, `10.24.<box>.1`, from its leader-assigned box id; its name is
  `<host>.<storage zone>`; abe listens on `10.222.222.0:2,10.24.<box>.1:2`;
  and a small authoritative responder for the storage zone that answers
  queries and transfers only from `storage_cidr`. Tested, not wired yet.
- `max_vms_per_box` (default 250): a hard cap on VMs per box. Placement,
  migrate-all, live migration and the dry run refuse a box that runs that
  many (`vm cap per box (max_vms_per_box)`); the config refuses a cap that
  does not fit `[network] box_share_prefix`.
- Box address shares: `[network] box_share_prefix` (default 24) and a
  `shares` key in the store, served at `GET /v1/shares` and merged (never
  replaced) by followers. A share is the same aligned block of the overlay
  and the storage network; the leader stacks them lowest first, a box
  keeps its share for life, and new shares and frees need a leader that
  hears a majority (the partition fence), so a split mesh never hands out
  the same block twice. Freed blocks wait 25 h and until nothing uses
  them. Records that disagree on heal are refused and logged at ERROR.
  Existing boxes are adopted on their current /24. Enrolment and delete
  do not use it yet (`specs/abe-storage-addr.md`, "What is left").
- Fenced volumes (docs/storage/fenced-volumes.md). On 2026-11-28 a box
  kept ~37 NVMe/TCP controllers to another box's volumes reconnecting
  every 10 s for hours after the fences went back, and the other box's own
  controllers sat in the same loop for 15 minutes when abe 0.10 cut them,
  told to nobody but the kernel log. Now:
  - **claim before connect**: with abe 0.10 (`claim`), every connect for a
    VM disk or volume first reads the claim (`GET /claim/ID`) and takes it
    (`POST /claim/ID` with the epoch, this box's hostname as holder, the
    VM and `/etc/nvme/hostnqn`), in `refresh_endpoints`, `prepare_disks`,
    starts and `attach_volume` (the TODOs from 0.24). A claim another box
    holds is not taken: no connect, the VM does not start, an ERROR line;
  - **incremental backoff**: a failed claim or connect waits 1 s, 2 s, 4 s
    ... with 20% jitter, up to 300 s (`nvme_retry_first_secs`,
    `nvme_retry_max_secs`), instead of trying every pass;
  - **give up**: a refusal (claim held elsewhere, the port's fence resets
    the connect, a controller lost to another holder) whose pause reaches
    the cap is given up, in `fenced.json` beside the state file: no more
    tries, not even after a restart, until two different admins or one
    owner approve a retry (`POST /v1/fenced/retry`). An approved retry may
    take the claim from the box holding it;
  - **the NVMe watch** (`nvme_watch_secs`, 30; at start too): every box
    disconnects NVMe/TCP controllers to abe ports (`abe_port_min`-
    `abe_port_max`) that no VM, volume, domain or process on it uses, after
    `nvme_orphan_grace_secs` (120). One in use and not live for
    `nvme_stuck_secs` (120) has its claim read: another holder and nothing
    has it open, disconnected; a VM here has it open, a split brain: the VM
    is paused (`virsh suspend`) and the volume given up, then resumed after
    an approved retry gets it back. Local PCIe disks are never touched;
  - **reported**: ERROR log lines, and `GET /v1/fenced`, every box's
    entries gathered by the box asked (box routes `POST
    /v1/agent/fenced[/retry]`). The settings token opens `/v1/fenced` and
    `/v1/fenced/retry` too, so a dashboard can show them and send the retry.
- Churn regression tests (`crates/xdebbied/src/churn_tests/`): boxes
  dropping off the mesh and coming back (cuts both ways and one way,
  2- and 3-way splits, staggered heals, flapping links, slow links, the
  OOM-thrashing box of 2026-11-28, daemon restarts and deaths, power
  cycles, joins and removals) under VM and volume workload, with named
  invariants checked after every step: hand-written scenarios, and a
  seeded random sweep (24 seeds x 100 steps in CI; `CHURN_SEEDS`,
  `CHURN_STEPS` for longer runs, `CHURN_SEED` to replay one).
  docs/compute/leader.md, *Testing churn*. Fenced volumes (abe's claims)
  and address shares are checked too (`volume_one_holder`,
  `shares_consistent`, with shares.rs's own invariants). They found three
  more bugs, each kept as an ignored regression test and listed in
  `churn_tests/sweep.rs` (`KNOWN`), not fixed here: xdebbie #74 (a stale
  leader wins the heal; from its stale view it can also hand out an
  address share another box holds), #75 (failover within the mirror lag starts a
  second copy), #76 (joins on both sides of a split).
- Churn tests: a deleted box loses its VMs and NVMe controllers, and a
  volume plugged into a running VM counts as open to the NVMe watch, as on
  a real box. New invariant `volume_claims_released`; it found xdebbie #77
  (deleting a box leaves its volume claims with abe, so its volumes are
  refused on every other box until a retry is approved by hand), kept as
  an ignored regression test.

### Changed
- For exact replays in simulated time, and the same in the daemon: the
  discovery loop takes due ticks in a fixed order (`biased`), not tokio's
  random one; the peer table is ordered by node id, so when two peers both
  claim to lead, a box that has not voted follows the same one every
  time; the registrar's 60 s re-send and the volume attach backoff run on
  tokio's clock.
- abe's API port is 2 everywhere (abe's new `ABE_LISTEN` default, and what
  the deployed boxes already use). With `storage_cidr` set and no host
  `abe` URL, bootstrap's firewall now opens port 2 to the storage bridge
  (was 443). The generated config's `abe` example and its help text, the
  example config, the docs (files and ports, API, configuration, abe
  disks) and the test fixtures say `https://10.22.X.1:2`. The example
  config test no longer rewrites the real file's `:2` to `:443`. An `abe`
  URL with an explicit port is used as before. abe's own default listen
  address, `10.222.222.0:2` on the loopback, is local to the box and
  needs no firewall rule; the abe docs set
  `ABE_LISTEN=10.222.222.0:2,10.22.X.1:2` so other boxes still reach it.
- `nvme connect` uses `--ctrl-loss-tmo 600 --reconnect-delay 10`
  (`nvme_ctrl_loss_tmo_secs`, `nvme_reconnect_delay_secs`) instead of
  `--ctrl-loss-tmo -1`: a lost exporter is retried for 10 minutes, then the
  kernel gives the controller up and the guest sees I/O errors. `-1` keeps
  the old for-ever behaviour.

## [0.24.0] - 2026-11-28

### Changed
- The configuration `xdebbied bootstrap` writes is redone. Every key the
  daemon reads is in it, set or commented out with its default, grouped:
  identity and API, cluster, storage, tools, then `[network]`, `[mesh]`,
  `[mesh.wireguard]`, `[[mesh.peers]]`, `[[mesh.clients]]`, `[clients]`
  and `[[hosts]]`. Each group says what it is for and links its page
  (files written by older bootstraps name `docs/autodiscovery.md`,
  `docs/network.md` and `docs/mesh.md`; a test checks every path the
  template names exists). Keys that equal the daemon's default
  (`multicast_addr`, `reconcile_interval_secs`, `host_stale_secs`, `virsh`,
  `seed_command`) are now commented out, so a later default applies.
- Discovery and `[[hosts]]` carry warnings: `mem_overcommit` above 1.0
  lets the OOM killer kill whole VMs (xdebbie issue #64). The discovery
  comment now describes the partition fence instead of warning there is
  none.
- Every box writes its own host records into its own store in the
  portable form (`qemu+tls://BRIDGE/system`, its own API URL as `agent`),
  the leader included; before, only followers sent that form, and the
  leader's own record stayed `qemu:///system`.
- An agentless host record with a `qemu+tls://` or `qemu+tcp://` URI of
  another machine is driven over that URI as written; the leader no longer
  turns it into `qemu:///system`.
- `Host` has a new field, `unusable`. Upgrade every box: a daemon from
  before it refuses host records that carry it.
- Bootstrap writes `reserved_memory_mib` from the box's memory: the larger
  of 2048 MiB and 15%, rounded up to 256 MiB (2560 on 16 GiB, 9984 on
  64 GiB), instead of 4096 everywhere. The daemon's default stays 4096.

### Fixed
- Split brain (xdebbie issue #64): a two-box cluster ran duplicates of one
  box's seven VMs on the other. The first leader's own host record said
  `qemu:///system` with no agent; the other box mirrored it, and when it
  won an election it read that as its own libvirt and started every VM
  of that host beside the real ones. Now:
  - the leader refuses any record with no agent and a local URI under a
    name that is not one of its own `[[hosts]]`, any record that names it
    as agent under a name it does not have, and any record marked
    `unusable`, with an error that names the cause; a box's agent refuses
    (409) a host that is not its own;
  - the mirror never stores another box's record with a local URI and no
    agent: it rewrites it from that box's advertised API URL, or marks it
    `unusable`; a start does the same to the store it finds, and rewrites
    this box's own records into the portable form;
  - the partition fence: a leader drives another box's host only once its
    own inventory reached it (a mirrored `last_seen` no longer counts), and
    places a Pending VM only while it has heard a majority of the boxes it
    knows of. Two boxes cut in two both lead, each keeps its own VMs, and
    neither places anything until the link is back;
  - the second-chance autostart at start skips domains the store places
    on another host.
  Tests: the #64 regression test now runs, and simulated two-box
  partitions (real election, reconcilers, dispatchers and agents over a
  cut link) check that no VM is started by a box that cannot reach its
  host and none is placed twice.
- `bootstrap --force` puts each kept setting back in its own section,
  under that section's comments: no more kept keys above the file's
  header, no bare "Kept from the previous configuration" banner, and a
  kept `[network]` keeps its comments. A kept value that differs from the
  new default gets `# kept from the previous file (default: X)` above it.
  More is kept: the one-endpoint token files, `enable_discovery`,
  `multicast_addr`, `discovery_accept_unsigned`, `api_overrides_configfile`
  and `[clients]`; any other old value that differed is logged.

### Added
- The MAC fence, `[mesh] fence` (`"log"` by default, `"drop"`, `"off"`):
  `table bridge xdebbie_fence` on the overlay bridge. Frames from a tunnel
  that carry the MAC of a VM this box runs, or another box's bridge MAC,
  are dropped, so a copy of a VM cannot reach the box the VM belongs to;
  frames from local VMs with a MAC that is not one of this box's VMs are
  logged (`journalctl -k -g xdebbie-fence`), and dropped with `"drop"`.
  Starting and migrating VMs pass: the leader tells the box that starts
  a VM, and both ends of a live migration (the destination through `POST
  /v1/agent/expect`, before the migration), until their stores agree.
  Golden tables in `tests/fixtures/nft-fence-*.golden`;
  `tests/mesh/fence-frames.sh` sends real frames through the golden table
  in a throwaway network namespace.
- TODOs where xdebbied asks abe for a volume (`refresh_endpoints`,
  `prepare_disks`, `attach_volume`): claim it exclusively once abe has
  claims (abe#22).
- docs/reference/xdebbied.example.toml: a whole file from a real box (a
  joiner with abe, discovery on and its own failure domain), names and
  addresses replaced. A test makes it from the template.
- `api_overrides_configfile` in `xdebbied.toml` (default `true`, as before):
  whether what the API saved beats the file at start, for all three files
  it saves: `settings.json` (`PUT /v1/settings`: `enable_discovery`,
  `[network] mesh_routed`), `mesh.json` (`PUT /v1/mesh`: `[mesh]`) and
  `client-config.json` (`PUT /v1/client-config`: `[clients]`). `false`
  lets the file win; an API change then lasts until the next start, and
  its log line says so.
- Every start logs which saved files it found, then one warning per value
  they and `xdebbied.toml` disagree on, with both values and the one in
  use: `mesh.fdb: xdebbied.toml says "derived", mesh.json (API) says
  "learn"; using "learn" (api_overrides_configfile = true)`. (timesink ran
  with discovery off for days while its file said `enable_discovery =
  true`; both boxes ran `fdb = "learn"` while their files said
  `"derived"`.)
- `GET /v1/config/sources` and `xdctl config sources`: the three files,
  whether each is in effect, and what differs. `xdctl mesh ls` and `xdctl
  mesh client-config` end with where theirs came from.
- Docs: reference/settings-sources.md, "Where settings come from"; the
  generated config says which keys a saved file overrides.

## [0.23.0] - 2026-11-27

Cut without the full release gate (baseline, load, backups and restore,
live grow, a fresh box joining), at the user's call; `alpha` points here.

### Added
- Docs rewritten for 0.23.0 in six parts: getting started, network,
  storage, compute, reference, glossary (every noun and verb), checked
  against the code; a one-screen README.
- `docs/network/proto230/`: proto 230 in seven CALM diagrams for people
  (the mesh at a glance, owning a route, a packet from box 5 to box 0, a
  tunnel drops, a laptop joins, auto MACs, renumbering a box), published
  on the CALM hub as `aviary.proto230`.

### Changed
- VMs are named `CLUSTER-ROLE-HOST-ID` in libvirt: the cluster (capx's
  `xdebbie.dev/cluster` without its namespace, or a hand-made VM's `role`
  label), `cp` or `md`, the host's short name, and the VM's UUID in URL-safe
  base64 (22 characters, never changes). A new VM gets it when defined, a
  moved one on arrival (`virsh migrate --dname`), a shut-off one before it
  starts (`virsh domrename`); a running VM keeps its old name until then
  (libvirt renames only shut-off domains). xdebbied now finds domains by
  UUID, so a rename never loses one. Disk and seed volumes keep their names.

## [0.22.3] - 2026-11-27

### Added
- Every box installs a blackhole route at metric 4294967295 for each mesh
  network (`10.22.0.0/16`, `10.23.0.0/16`, `10.24.0.0/16` by default;
  `blackholes` in `[mesh]` or the API spec, `[]` for none). The connected
  and client routes win while they exist; when a bridge or the WireGuard
  link goes, mesh traffic is dropped instead of leaving by the default
  route. Ours are told apart by the metric; teardown keeps them
  (docs/mesh.md, "Blackhole routes for the mesh networks").

## [0.22.2] - 2026-11-27

### Fixed
- Routes to clients behind another box (0.22.1) used the hub's probe
  address as the gateway; with `fdb = learn` that is its underlay
  `10.22.<hub>.1`, which is not on the bridge, so the kernel refused both
  `/17`s and reconcile stayed at `Reconciling`. The gateway is now always
  the hub's bridge address, `10.23.<hub>.1`.

## [0.22.1] - 2026-11-27

### Fixed
- CI: the package step was OOM-killed at 1024MiB building the release, so
  v0.22.0 was never published; back to 2048MiB. 0.22.1 is 0.22.0 as released.

## [0.22.0] - 2026-11-27 (tagged, never published)

### Fixed (joining a box that was set up before; found joining simplyaviary, 2026-11-25)
- A renumbered box drops its old underlay address: the mesh removes every
  address on its own WireGuard link but `10.22.BOX.1` (new action
  `addr_del`). Box 5, first set up as box 0, kept `10.22.0.1` and refused
  the hub as a peer ("is one of this host's own addresses").
- New blocking condition `BridgeAddressMismatch`: the bridge holds an
  overlay address outside `10.23.BOX.0/24` (box 5's bridge still had the
  hub's `10.23.0.1`). The mesh changes nothing until the bridge is fixed.
- The cluster CA adds the assigned box's `10.22.BOX.1` and `10.23.BOX.1`
  to a joiner's certificate. The request is made before the bridge exists,
  so a first join lacked the address libvirtd listens on and needed a
  second `--join --force`.
- Bootstrap moves libvirtd's `listen_addr` to the current bridge address
  when libvirtd was configured for TLS before (it kept `10.23.0.1`, so
  `libvirtd-tls.socket` could not start and the box registered as
  `qemu+tls://10.23.0.1`).
- `--join timesink` is `--join https://timesink:23443`: a missing scheme
  and port are filled in, and an earlier enrolment is matched on the
  normalized URL instead of being refused as another cluster.

### Docs
- New how-to, Run a cloud server as a mesh client: a Terraform example
  (`examples/do-mesh-client`: droplet, firewall, WireGuard key, wg-quick)
  for a client the hub dials because the hub is not reachable from the
  internet.
- Join a second box: compare the CA fingerprint before answering, check
  both ends (`Ready true AllPeersUp`, fresh handshakes), and a new
  "Start over on a box" section.

### Added
- `POST /v1/volumes/{id}/grow` and `xdctl volume grow ID --gib N`: grow a volume on its
  ABE (abe >= 0.7.2), never shrinking it. An attached VM's host passes the new
  size to the guest (`virsh blockresize`, after an NVMe rescan if needed) in
  the reconciler's attach step, so the guest sees the bigger disk within a
  tick or two. abe-csi 0.6.0 uses it for PVC expansion.

### Changed
- The service no longer runs `xdebbied bootstrap` before every start
  (`ExecStartPre` is gone): a bootstrap that failed kept the hub from
  serving, and every restart ran it again. postinst runs bootstrap on
  install and on upgrade (a failure is reported; the package still
  installs), and it can be run by hand. `serve` checks read-only what
  bootstrap leaves and logs each gap with its fix: a missing API
  certificate, key or token file stops it (exit 78, not retried); an LVM
  volume group not there yet is retried; libvirt not answering, a missing
  libvirt TLS certificate or `xdebbie_env` only turn that part off. `serve`
  puts the VM NAT/DNS nftables table back at start, since it does not
  survive a reboot (ufw rules and the ip_forward sysctl do).

### Fixed
- `bootstrap --join` on a box the package had set up as a cluster of its
  own (discovery off) no longer says "Already enrolled" and stays alone.
  While that cluster is empty (no VMs, volumes, other hosts, approved boxes
  or mesh peers), its identity is moved aside (renamed `*.own-cluster-STAMP`,
  never deleted), the package's libvirt network is made again for the
  assigned box id, and the box enrols. A cluster in use is never left
  behind: `--join` refuses and says what is in it, unless `--force`. A box
  enrolled with a different CA is refused too, instead of being reused.
- The generated `xdebbied.toml` comment named the placement policy
  "binpack"; the value is "pack".

## [0.21.1] - 2026-11-24

### Documentation
- `docs/max-values.md`: every limit and default, with where each is set.

## [0.21.0] - 2026-11-24

### Added
- `[network] ntp = ["ADDR", ...]`: DHCP offers the VMs these NTP servers
  (option 42); systemd-networkd hands them to systemd-timesyncd. Joining
  boxes copy it; `xdctl net ls` shows it.
- `[network] reserve_from_dns = [{ zone, server }]`: every A record inside
  the overlay in those zones is reserved, read by zone transfer at startup
  and every minute; a failed transfer keeps the last good set (also on
  disk). Name an address in DNS and no VM gets it; `xdctl vm create --ip`
  on one is refused, naming the record. Shown in `GET /v1/network` and
  `xdctl net ls`; joining boxes copy it. docs/network.md.
- `[clients]` and `/v1/client-config`: what a hub tells its xdj clients --
  DNS zones each with its resolver, search domains in order of preference,
  and a welcome banner (at most 4 KiB). `GET /v1/client-config` (JSON) and
  `GET /v1/client-config/xdj` (text, for xdj) are public, so nothing secret
  belongs there; `PUT` needs the cluster token or a cluster certificate and
  is kept in `client-config.json` beside `state_file`. Box-local.
  `xdctl mesh client-config [set --zone Z=S... --search A,B --welcome-file F
  | --welcome TEXT | --clear-welcome]`.
- `schedule_token_file`: a token that opens the placement dry run
  (`POST /v1/schedule`) and nothing else, not even reads. For the aviary
  page's Add node, which asks whether one more worker VM fits on the
  hosts before it scales a MachineDeployment up.

### Documentation
- The docs are a site: `book.toml` and `docs/SUMMARY.md` make `mdbook build`
  produce it in `book/`. Pages are grouped as getting started, how-to
  guides, reference and explanation, with new pages for every
  `xdebbied.toml` key, every `xdctl` command, files and ports, DHCP
  options, security, troubleshooting and known limits.
- `BOOTSTRAP.md` moved to `docs/bootstrap.md` (still shipped as
  `/usr/share/doc/xdebbied/BOOTSTRAP.md`); `docs/api.md`,
  `docs/capi-contract.md` and `docs/debian-package.md` moved to
  `docs/reference/`. `docs/operations.md` was split into how-to guides,
  `docs/security.md` and `docs/limits.md`. `docs/aviary-in-a-box.md`
  (external dnsmasq/ISC DHCP setup, replaced by the built-in responder)
  is gone.
- The package also ships `troubleshooting.md` and `configuration.md`.
- Corrected: `policy` is `"spread"` or `"pack"` (not `"binpack"`); joining a
  box the package already bootstrapped needs its own identity cleared
  first; token rotation reaches only boxes known through discovery;
  hot-plugged volumes appear as `scsi-0QEMU_QEMU_HARDDISK_ID`; `nvme`,
  `qemu_img` and `nvme_sys` are top-level keys; VMs have had a video device
  since 0.8.1.
- `tests/lint-links.sh` also checks relative links and anchors, code-block
  languages, placeholders and site-specific names (`tests/lint-docs.py`);
  `tests/lint-config-doc.sh` checks every config key is documented.

## [0.19.0] - 2026-11-20

### Fixed
- Clients reach VMs on every box, not just their hub's. A box with no
  clients of its own routes the underlay back through its hub's bridge
  (`10.22.0.0/17` and `10.22.128.0/17 via 10.23.<hub>.1`, each peer's
  `/32` kept in WireGuard, all `proto 230`, converged every reconcile and
  removed on teardown; `mesh/routes.rs`). VMs on box 5 answered gram into
  WireGuard, where no peer carried it (2026-11-26).
- VM egress masquerades the whole overlay `cidr`, not this box's /24: a VM
  keeps its address wherever it runs (eyrie-4 holds 10.23.0.5 on box 5,
  the w10 nodes 10.23.5.x on timesink).
- A joining box whose cluster runs a resolver on its own bridge (dns = the
  gateway, no `upstream_dns`) tells its VMs to ask that bridge, not its own,
  which forwarded nowhere.

### Added
- `tests/regression/`: live, read-only pytest checks from a machine on the
  mesh (VM reach from any box, client routes, per-box DHCP DNS, VM egress);
  each names the day it broke.

### Added
- Mesh clients (xdj): `spec.clients[]` (`{box, pubkey, name?, endpoint?}`,
  also `[[mesh.clients]]`) for laptops and servers that join with xdj. A
  client is a WireGuard peer only (`allowed-ips 10.22.BOX.1/32`, keepalive,
  optional endpoint): no Geneve tunnel, probe or FDB entries, no row in
  `status.peers`, and it never makes the mesh Degraded or not Ready. It
  shows in `status.wireguard.peers` with `"client": true` and its `name`.
  Validation keeps box numbers unique across this box, peers and clients
  (clients 1-254), checks the key, and needs the managed WireGuard underlay.
- `xdctl mesh client add --pubkey KEY [--name NAME] [--endpoint E] [--box B]
  [--hub-endpoint HOST[:PORT]]`: takes the lowest free box number (or the
  one asked for, never replacing anything; an existing key is just
  reported) and prints the line to run on the client,
  `xdj join BOX HUB_PUBKEY HUB_HOST:PORT`. `xdctl mesh client rm
  BOX|NAME|PUBKEY` removes one. `xdctl mesh ls` lists clients in their own
  table; `xdctl mesh wg` marks them `BOXc`.

### Changed
- `xdctl mesh peer add` refuses a box that belongs to a client: xdj boxes
  added as peers got a Geneve tunnel they never answer (Down/Degraded
  forever), and a hand-picked number replaced another client's entry. To
  move one: `xdctl mesh peer rm BOX`, then
  `xdctl mesh client add --box BOX --pubkey KEY`.

### Fixed
- A volume attach that keeps failing (no PCI slot left on the VM) is retried
  with a pause of 5 s doubling to 5 min instead of every tick, and a VM that
  cannot take the virtio-scsi controller is not asked again (or logged) for
  10 minutes. On 2026-11-18 a full worker produced ~70 warnings a minute.

## [0.18.4] - 2026-11-18

### Changed
- Hot-plugged volumes go on a virtio-scsi controller (`sdb`, `sdc`, ...
  `sdiv`): up to 255 per VM instead of one PCIe root port each (about ten).
  New VMs get the controller in their definition; an existing VM gets it
  hot-added at its next volume attach (one PCI slot), and falls back to
  virtio-blk when no slot is left. The guest sees a SCSI volume at
  `/dev/disk/by-id/scsi-0QEMU_QEMU_HARDDISK_<volume id>` (the whole id), a
  virtio-blk one at `virtio-<first 20>` as before (abe-csi looks for both).
- NVMe/TCP connects use 4 I/O queues (`--nr-io-queues 4`): 5 connections
  per volume on the abe host instead of one per host CPU plus one.

### Added
- Storage bridge: `[network] storage_cidr` (e.g. `10.24.0.0/16`) with
  `[[hosts]] storage_bridge = "virbr-abe"`. Bootstrap creates the isolated
  libvirt network `abe` (bridge `virbr-abe`, this box at `10.24.<box>.1`);
  VMs defined on such a host get a second NIC there (MAC `52:54:24:…`)
  with a static address keeping the host bits of their overlay address
  (10.23.0.21 -> 10.24.0.21), no gateway, no DNS, and one route: the
  host's abe address (`10.22.<box>.1/32`) via `10.24.<box>.1`, so guests
  reach the unchanged abe over the storage bridge. The firewall accepts only
  abe's API and NVMe/TCP ports on it and forwards nothing in or out.
  Existing VMs get the NIC when they are next defined (re-created).

## [0.18.3] - 2026-11-18

### Added
- `GET /v1/qos`: every host's abe IOPS arbiter report (abe 0.7.0
  `GET /qos`) merged into `{"volumes": {"<id>": {"ceiling_iops", ...}},
  "hosts": {...}}`, cached 2 s. abe-csi applies the ceilings; it cannot ask
  abe itself (abe wants a cluster certificate). An abe that is down, older
  or has its arbiter off adds nothing, so its volumes stay unlimited.

### Fixed
- A mesh peer's first probe waits a second, so one that is still
  handshaking when xdebbied starts is not reported Down; and a peer that
  has not answered since it was configured logs "mesh peer not answering",
  not "went away".

## [0.18.2] - 2026-11-18

### Added
- The mesh logs its peers: "mesh peer came up" / "went away" with the
  peer's WireGuard endpoint, round trip and handshake age, and "mesh peer
  moved" (from/to) when a peer's endpoint changes, e.g. a laptop roaming.

### Changed
- Mesh probes wait about 15 smoothed round trips of each peer (250 ms
  floor, the configured timeout as the cap) instead of the fixed timeout,
  so a lost peer is noticed sooner.
- The whole workspace builds as edition 2024.
- Drone runs one build at a time per pipeline (the cargo caches are
  ReadWriteOnce disks).
- `xdj` moved to its own repository,
  [briankmatheson/xdj](https://github.com/briankmatheson/xdj) (history
  kept; it continues at 0.19.0). xdebbie releases no longer carry the xdj
  binaries; the workspace is xdebbie-core, xdebbied, xdctl and capx.

## [0.18.1] - 2026-11-17

### Added
- `xdj` on FreeBSD (13.2+, kernel WireGuard): `ifconfig wg create`,
  `route`, and a `local_unbound` forward zone for `dns_domain` when
  local_unbound runs. Needs `wireguard-tools`; xdj never installs it.
  Releases ship `xdj-freebsd-x86_64`.
- Tags publish the xdebbied `.deb` to the apt repository at
  apt.xdebbie.org.
- Drone: one pipeline per binary, each building in a prepared image with
  a cargo cache on a PVC.

### Fixed
- `xdj` feeds the private key to `wg` on stdin (`wg set … private-key
  <file>` failed with "Permission denied" on some systems, even as root).
- `sudo xdj` reads the invoking user's config (`SUDO_USER`), not root's.
- A failed `xdj up` takes down what it had set up.

## [0.18.0] - 2026-11-17

### Changed
- `xdj` joins routed, the same way on Linux, macOS and Windows: one
  WireGuard link to the hub and `routes` (default `10.23.0.0/16`) sent into
  it. No Geneve tunnel and no bridge any more. Each OS uses its own tools
  (Linux `ip`/`wg`/`resolvectl`; macOS `wireguard-go`, `ifconfig`,
  `route`, `/etc/resolver/<zone>`; Windows the WireGuard tunnel service
  with `Table = off`, `netsh` routes and an NRPT rule). DNS is scoped to
  `dns_domain`. WireGuard is never installed: if it is missing, xdj names
  what is missing and exits 1. On Linux, `up`/`down` clear what an older
  xdj left (the `gnv-b<hub>` tunnel and system-wide nmcli DNS).
- `enable_discovery` defaults to `false`; `PUT /v1/settings` switches it
  at runtime.
- Discovery multicast is signed: an HMAC-SHA256 envelope keyed from the
  cluster token, with a 30 s replay window. Boxes need clocks within 30 s
  (NTP). `discovery_accept_unsigned = true` hears older daemons during a
  rolling upgrade.
- Default ports moved: the API from 7443/tcp to **23443/tcp**, discovery
  multicast from 239.0.0.42:7442 to **239.0.0.42:23442/udp**; `xdctl`'s
  default URL follows. A box whose `xdebbied.toml` sets `listen` and
  `multicast_addr` (every bootstrapped box does) keeps its ports until they
  are changed there; see docs/migration.md, "Ports 23443/23442".
- `xdj` refuses to run on a box where xdebbied is running: the daemon owns
  the mesh links and keys there, and two hands on them only breaks the
  tunnel. Every verb but `help` exits with an error naming the daemon's pid.

### Added
- `GET`/`PUT /v1/settings`: `mesh_routed` and `discovery`, applied in place
  (only each switch's own ufw/nft rules change; `xdebbie_host` is never
  flushed) and kept in `settings.json` beside `state_file`.
  `settings_token_file` names a token that opens only this route.
- `[network] mesh_routed`: routed mesh peers (xdj) may open connections to
  this box's VMs.
- Release builds attach `xdj-linux-x86_64`, `xdj-macos` (universal) and
  `xdj-windows-x86_64.exe`.
- A plain-text connection to the API port gets a bright green 👍 instead
  of a TLS alert.

### Fixed
- `Documentation=` in `xdebbied.service`, the changelog links and
  `Cargo.toml`'s `repository` pointed at placeholder or misspelt GitHub
  accounts.
- `xdj clear` forgets both WireGuard keys: this box's saved private key
  (`~/.config/xdj/wg.key`) and the hub's public key in `xdj.conf`. The
  endpoint and box numbers stay. For when either end has been re-keyed and
  the tunnel no longer handshakes: `xdj down`, `xdj clear`, `xdj up`.
- `xdj` guesses the hub's endpoint when it asks for one: the address most
  sessions on this box are logged in from, read off `w` (a public address
  before a private one). Enter takes the guess, `-` means no endpoint.
- `xdj`, a standalone tool to join the mesh from a box that does not run
  xdebbied (a laptop). It brings up the same WireGuard underlay
  (`wg-flock`, `10.22.<box>.1/16`) and Geneve tunnel (`gnv-b<peer>`) with
  the derived static FDB that the daemon would, driving `ip`/`wg`/`bridge`
  directly. `xdj` with no argument toggles the mesh up or down; it adopts
  this box's xdebbie WireGuard key when one is on disk, otherwise asks for
  one (or mints it), and remembers the hub's key and endpoint in
  `~/.config/xdj/xdj.conf`. No reconcile loop: it writes state once.
- `xdctl image import <file>` puts a raw (or `--format qcow2`) image into
  the host's thin pool as `base-<name>`: it creates the thin LV, copies only
  the written parts of the image and trims the free space of the
  filesystems inside it, so the base takes no more of the pool than its
  files. Runs on the host as root, without xdebbied; the volume group and
  thin pool come from `xdebbied.toml` unless `--vg`/`--pool` are given.
  The "base image not found" errors now point at it (they named an
  `lvm-import-base` that never existed). See docs/storage.md.

### Fixed
- `xdj` on a box without the mesh bridge could not be reached from the hub:
  the tunnel kept its random MAC, and a hub with `fdb = derived` only forwards
  to the MACs its plan gives each box. Bridgeless, the tunnel now takes this
  box's derived bridge MAC (`52:54:00:23:<box>:fe`). `xdj show` prints the
  bridgeless moves on such a box, and `xdj down` no longer tries to take the
  overlay address off a bridge that is not there.
- VM DNS failed when the first `upstream_dns` server was itself on the
  overlay bridge (a DNS service in a VM, e.g. the management cluster's
  gateway): the box DNATed the query to it but did not masquerade, so the
  server answered the VM directly from its own address and the VM dropped
  the answer (UDP ignored, TCP reset). The `xdebbie_host` table now
  masquerades port-53 traffic that hairpins through the bridge to the
  upstream.

## [0.16.6] - 2026-11-13

### Added
- `xdctl ca --chain` prints the signing chain the box at `--url` serves,
  leaf first: its API certificate, then the cluster CA, each PEM preceded
  by `#` lines with subject, issuer, validity and fingerprint (plain PEM
  for `openssl`/bundles; `--json` for the fields). Backed by the new public
  `GET /v1/cert`, which is box-local like `/v1/version` since the leaf is
  per box.

### Fixed
- ABE capacity went stale on every host 60 s after a 0.16.5 leader started
  and never came back: the leader's agent dispatch forwarded every
  hypervisor call but `abe_utilization` and `refresh_endpoints`, which fell
  through to the trait defaults (no reading, nothing refreshed). With both
  readings gone the scheduler answered every ABE VM with "abe capacity
  unknown" on every host. Both now go through `POST /v1/agent/abe-utilization`
  and `/v1/agent/refresh-endpoints` on the host's box (local when that is
  the leader).
- Issued API certificates carry an Authority Key Identifier. OpenSSL 3 in
  strict mode (Python 3.13's default) refused the chain without it:
  "Missing Authority Key Identifier". Existing certs are not reissued;
  remove `api-cert.pem` and re-run `xdebbied bootstrap` to get a new one.
- `virsh start` on a domain that is already running is a no-op instead of
  an error. A VM whose domain briefly looked missing (e.g. across a daemon
  upgrade) was pushed back to `Provisioning` and then stuck there forever on
  "Domain is already active", which also blocked every volume attach to it
  ("waiting for vm (Provisioning)").

## [0.16.5] - 2026-11-13

### Added
- Followers register their hypervisor with whoever leads
  (`registrar.rs`): every 5 s each `[[hosts]]` entry is `PUT` to the
  leader with `uri = qemu+tls://<libvirtd listen address>/system` and the
  new `Host.agent` (this daemon's API URL), again a minute later in case
  the leader's store went backwards. Until now only `bootstrap --join`
  registered, once, with the CA box — so after a restart handed leadership
  to the joiner, the CA box's own host was unknown to the leader and a VM
  pinned there sat in `Pending: no host satisfies the request: 1×pinned
  elsewhere`.
- Followers mirror the leader's store (`mirror.rs`): `/v1/hosts`,
  `/v1/vms` and `/v1/volumes` every 5 s into the local `state.json` (own
  `[[hosts]]` entries kept as configured). A new leader starts from a copy
  seconds old instead of whatever its store held when it last led, and
  every box holds the VM records its DHCP responder answers from.
- The leader drives a host whose `agent` is another box through that
  box's daemon (`agent.rs`, `POST /v1/agent/<op>`, served by every box
  for itself, cluster token or peer certificate): the thin pool a root
  disk is carved from, the NVMe connects, the seed image and the base
  image live where the VM runs, which `qemu+tls://` from the leader
  cannot reach. `attach_volume`/`detach_volume` on a remote host, which
  bailed with "not supported yet", now work through the agent. Hosts
  without an `agent` (added by hand) are driven over `uri` as before.
  Closes the "known gap: the store is per box" in docs/autodiscovery.md.

### Changed
- The scheduler's 0.16.3 rule (no `storage = abe` VM on a host remote
  from the leader) now applies only to hosts without an `agent`. A host
  registered by its own daemon makes the ABE call and runs
  `nvme connect` on its own box, so the port fence follows.
- `Config::http_client` sets a 10 s connect timeout, so a peer that
  down costs the reconciler, the registrar, the mirror or an agent call
  seconds, not the kernel's SYN retry budget.

## [0.16.4] - 2026-11-13

### Fixed
- Domains are defined with 16 spare pcie-root-ports. On q35 every hot-plugged
  PCI device needs a free root port and libvirt only adds one or two beyond
  the defined devices, so attaching a third abe volume to a VM (abe-csi)
  failed with "No more available PCI slots". Root ports cannot be
  hot-plugged, so VMs defined before this need `virsh define` with the extra
  controllers and a restart to get them.

## [0.16.3] - 2026-11-13

### Fixed
- The scheduler no longer places a `storage = abe` VM on a host whose
  libvirt URI is remote from the leader. The leader runs `nvme connect`
  on its own box and then `virsh start` over `qemu+tls://`, so the VM
  failed every pass with `Cannot access storage file
  /dev/disk/by-id/nvme-uuid.…`. Such hosts are rejected with `abe on a
  remote host (nvme connect runs on the leader)` until the follower
  daemon does the attach (docs/storage.md, "What is not done").

## [0.16.2] - 2026-11-13

### Added
- capx: `XDEBBIE_CA` (`--xdebbie-ca`) — the CA that signs xdebbied's API
  certificate, as a PEM file path or the PEM text itself (a Secret key).
  Needed since xdebbied's API went https: a capx still pointed at
  `http://…:7443` fails every call, and VMs of a deleted cluster are
  never torn down (their `XDebbie8sMachine`s sit on the finalizer with
  `error sending request for url (http://…)`). Without it an `https://`
  URL warns that only the system roots are trusted.

## [0.16.1] - 2026-11-13

### Changed
- `xdctl host ls`: the NAME column widens to the longest host name
  (FQDNs no longer push the row out from under the headers); the VCPU
  and MEM GiB headers sit over their `used/total` cells.
- The leader's `abe utilization failed` / inventory warnings log the
  whole error chain (`error=abe utilization on gram…: tls: …` rather
  than just the outer context).
- `tests/abe/set-host-abe.sh <host> <url>` rewrites a host record's `abe`
  URL on the leader (GET, edit, PUT with the `XDEBBIE_*` environment).

## [0.16.0] - 2026-11-13

For ABE 0.5.0 (`abe-block-exporter`), whose API is now HTTPS with mutual
TLS and whose nvmet ports are fenced to the box that asked for them. Spec:
`specs/abe-tls.md`; milestone log: `milestones/2026-11-13-abe-tls.md`.

### Added
- `[[hosts]].abe` takes `https://10.22.<box>.1:443`. The ABE client is
  built from `Config::http_client` (`abe::Client::with_http`): the cluster
  CA (`ca_file` plus `peer_ca_dir`) as roots and this box's
  `tls_cert`/`tls_key` as its client certificate, so an ABE pointed at
  `/etc/xdebbie/api-*.pem` admits exactly the enrolled xdebbieds. The
  scheme is used as written: an `http://` record still reaches a 0.4.0
  ABE.
- A refused TLS handshake (untrusted server certificate, no client
  certificate accepted) is reported as `tls: <reason>` (an `AbeHttpError`
  with status 0, e.g. `tls: invalid peer certificate: UnknownIssuer`) in
  the log and the inventory error, instead of looking like a timeout.
- `Host.abeCapacity.tls` (from `/version`'s `"tls"`, abe ≥ 0.5.0, serde
  default `false`) and a `TLS` column in `xdctl host ls` (`yes` / `no` /
  `-`).
- `tests/lint-abe-client.sh`, run by `make test` and `make lint`: the bare
  `abe::Client::new()` is `#[cfg(test)]` and must not appear outside test
  code.
- `tests/abe/run.sh` phase `tls` (T1): a daemon with
  `tls_cert`/`tls_key`/`ca_file` from an openssl-made CA still provisions
  on the plain-http fake; `fake-abe.py` answers `"tls": false`.

### Changed
- Docs (`docs/storage.md`, `docs/api.md`): https host records, the ABE
  cert variables, a TLS section and a Port fence section (ABE opens an
  nvmet port only to the box that asked for it; after moving a VM or
  restoring ABE the next reconcile re-asks via the existing endpoint
  refresh — no new call sites).
- Debian revision back to 1 for 0.16.0.

## [0.15.0] - 2026-11-12

### Added
- ABE 0.4.0 client. `GET /version` is probed once a minute per server;
  a 404 means a pre-0.4 ABE and the daemon logs `abe at <url> predates
  0.4.0: no thin root clones, no name idempotency` once and keeps the 0.14
  behaviour. Every create carries `?name=` (`vol-<name>` for standalone
  volumes, `vm-<uuid>-root`/`-data` for VM disks), so a retry after a crash
  gets the same volume back instead of a second one.
- Thin root clones. With `base` and `clone` features the root disk of a
  `storage = abe` VM is a thin clone of a per-image base volume
  (`?base=<image>`, filled once with `qemu-img convert`, flushed and
  `/seal`ed under a per-(server, image) lock). `Vm.disks[].origin` records
  the base. Provisioning takes seconds instead of a full image copy;
  `disk_gib` smaller than the image's virtual size is refused.
- ABE capacity accounting. The inventory polls `GET /utilization` into
  `Host.abeCapacity` (kept on error, treated as unknown when older than
  `host_stale_secs`). ABE VMs are placed by `abe_fit`: `no abe`, `abe
  capacity unknown`, `abe pool full` (`abe_max_data_percent` /
  `abe_max_metadata_percent`, defaults 85/80) or `abe capacity`
  (`provisioned + pending + request > bytes × abe_overcommit`, default 1.0)
  keep the VM `Pending` with the reasons in `message`; the libvirt pool is
  no longer consulted for them. Pending disks and in-flight `POST
  /v1/volumes` count. `xdctl host ls` shows an `ABE GiB` column.
- Endpoint refresh. Before a cold start, before provisioning a VM whose
  disks exist and before attaching a standalone volume, the daemon asks
  `GET /id/<id>` where each unconnected disk is exported now; if ABE moved
  it (restart, lowest-free port) the stale controller is dropped, the
  record updated and `abe moved <id> from <old> to <new>; record updated`
  logged.
- `POST /v1/volumes` picks the ABE host with the most headroom (ties by
  name) and answers **507** when none fits; creates are serialized per
  name, so five concurrent POSTs of one name make one ABE call (one 201,
  four 200). `Volume.deleting`: DELETE marks the record first, answers
  **502** if ABE fails and leaves the flag (attach → 409 `volume is being
  deleted`, the reconciler never attaches it); a second DELETE retries.
- `tests/abe/run.sh` runs five phases against a fake ABE 0.4.0 (thin,
  legacy, crash after `/seal`, capacity, no ABE host); `tests/lint-links.sh`
  fails on the k-less spelling of the GitHub account in repo links.
- `bootstrap --join` copies the overlay `[network]` from the CA box
  (`GET /v1/network` over mTLS): same `cidr`/`domain`, and this box's own
  /24 of it. Added to a kept config that lacks `[network]`, in place of
  the template in a regenerated one. Warns if the CA box's pool overlaps
  the /24.
- Overlay addressing is one rule: a /16 (default `10.23.0.0/16`, the new
  `--subnet` default), and box *N* owns `10.23.N.0/24` — bridge at `.N.1`
  (its VMs' gateway and DNS, and where the mesh's derived probe already
  looked), VMs at `.N.2`–`.254`. Replaces the first-host gateway shared
  across boxes, the `cidr + box·256` pool slices with their 16-address
  carve-out, and the `reserved` lists of other boxes' bridges. Bootstrap
  creates the libvirt network at the box's address and warns, with the
  `virsh net-edit` to run, when an adopted bridge sits elsewhere.

- libvirt TLS comes from the cluster CA. Step 7 installs `api-ca.pem` as
  libvirt's CA and this box's enrolled certificate as both server and
  client cert, so every box's libvirtd accepts every other box's client
  with nothing copied by hand. The per-box RSA "XDebbie CA" and its
  `openssl` dependency are gone. libvirtd listens on the overlay bridge
  address; bootstrap warns when the certificate lacks a SAN for it.
- `bootstrap --join` registers the box with the cluster (step 9):
  `PUT /v1/hosts/<fqdn>` at the CA box with the local `[[hosts]]` entry and
  `uri = qemu+tls://<overlay address>/system`. No more `xdctl host add`
  for a joined box.

- VMs can leave the box. The libvirt network is `<forward mode='route'/>`
  (isolated networks make libvirt reject all forwarding), `ip_forward` is
  on, ufw forwards the box's /24 out of the bridge, and a new `ip
  xdebbie_host` nftables table masquerades that /24 behind whatever
  interface the packet leaves by — each box NATs its own VMs and nobody
  else's, VM-to-VM stays on the mesh L2. VM DNS (the bridge, port 53
  udp/tcp) is DNAT'd to `[network] upstream_dns`: the first box's own
  resolver, copied to every joiner via `/v1/network`, so every VM asks the
  same server. New flows into the bridge from any other interface are
  dropped. Bootstrap warns on an adopted network without `<forward>`.
- The LAN interface accepts only ssh, WireGuard, the API and discovery
  multicast. libvirt TLS is accepted on the underlay and bridge only
  (libvirtd listens on the bridge address anyway), Geneve on the
  underlay, DHCP on the bridge. ufw rules are tagged with what they are
  for and tagged rules no longer wanted are deleted, so existing boxes
  converge on the next start.

### Fixed
- API certificates now carry `127.0.0.1` and `::1` SANs, so `xdctl` with
  its default `--url https://127.0.0.1:7443` verifies on the box itself.
- `xdctl mesh …` always followed the leader, so from a follower it silently
  edited the *leader's* peer list and the follower's own mesh could not be
  enrolled with `xdctl` at all. `mesh` is per-box state: it now stays on
  the box at `--url`/`XDEBBIE_URL`. Everything else still goes to the leader.
- Bootstrap built `advertise_url`, the join `api_url` and the registered
  libvirt URI from `hostname -f` even when that name resolves nowhere (or
  only to IPv6 link-local / container addresses), leaving URLs no other box
  could open. Bootstrap now checks the lookup first (2 s budget) and, when
  it fails, uses the address this box announces on discovery throughout;
  a kept `advertise_url` built from the dead name is regenerated. The
  hostname remains the box's name (enrolment, `xdctl host ls`, cert CN).
- `docs/storage.md` and this changelog linked ABE at a misspelt GitHub
  account (the k was missing); fixed and guarded by `tests/lint-links.sh`.
- Bootstrap wrote the bridge of whichever libvirt network sorted first
  (`default`/`virbr0`, usually inactive) into `[mesh]` and `[[hosts]]`
  instead of the `xdebbie` network it had just ensured. The mesh then sat on
  `BridgeMissing virbr0` and VMs would have landed on a bridge that does not
  exist. Now the network and pool bootstrap ensured are selected by name.
- Bootstrap commented `[network]` out for any adopted libvirt network,
  assuming dnsmasq. It now reads the network XML: no `<dhcp>` range means
  the bridge is xdebbied's to serve and `[network]` is written live with the
  bridge's actual subnet.

## [0.14.2] - 2026-11-12

### Added
- Discovery `ANNOUNCE` carries the sender's addresses (`addrs`). When a
  peer's `api_url` hostname does not resolve locally, the daemon dials it by
  the datagram's source address (or an announced one) instead; API
  certificates already list every local address as a SAN. `xdctl leader`
  shows the address form when this happens. The bootstrap discovery listen
  does the same for the join URL it offers. Pre-0.14.2 daemons interoperate.
- Discovery joins the multicast group on every interface with a global IPv4
  address, not only the default route's. A box whose default route leaves by
  a bridge or VPN no longer goes deaf to peers on the LAN.

### Changed
- Election score gains a state term: 2000 for any VM in the box's store plus
  200 per VM (capped at ten), outweighing uptime, capacity and the incumbent
  bonus together. Restarting the leader no longer hands the cluster to a
  peer with an empty store; it takes leadership back within seconds.

## [0.14.1] - 2026-11-12

### Added
- **Box ids are assigned by the cluster.** `--box` is no longer needed:
  the first box is 0 and the CA box hands each joiner the lowest free id at
  enrolment (own id + configured peers + every live enrolment are taken; a
  host that re-enrols keeps its id; `--box` is a wish honoured if free).
  Bootstrap now enrols *before* creating the libvirt network so the
  assigned id drives the bridge MAC and `[mesh] box`. `POST /v1/enroll`'s
  `box` is optional; the reply carries the assigned one.

### Fixed
- A kept `xdebbied.toml` (no `--force`) now learns what the cluster
  decided: its `[mesh] box` line and, for a joiner, `ca_url` are rewritten
  in place with comments intact. Previously a joiner with an existing
  config ended up without `ca_url`, so `xdctl approve` from it could not
  be forwarded and a later `bootstrap` did not know its cluster.
- `bootstrap` bails up front unless run as root, instead of getting as far
  as minting a new key and failing on `/etc/xdebbie`.
- `bootstrap --join` without `--force` never replaces an existing
  `api-key.pem` when there is no enrolment to resume (that would orphan
  an approved certificate); it says to pass `--force`.

## [0.14.0] - 2026-11-12

### Added
- **Cluster enrolment with operator approval.** One CA per cluster: the
  first box bootstrapped keeps the CA key (`/etc/xdebbie/api-ca-key.pem`,
  root:root 0400). A new box runs
  `xdebbied bootstrap --box N --join https://first:7443 [--ca-fingerprint …]`:
  it pins the CA (y/N prompt or pinned fingerprint), generates a key and
  CSR, `POST /v1/enroll`s it and waits. An operator runs `xdctl enroll ls`
  and `xdctl approve <host>` (or `xdctl enroll deny`) from any member; the
  CA box signs, the joiner installs the cert and fetches the cluster token
  over mTLS (`GET /v1/enroll/token`). No tokens or CA files to copy by hand.
- **Client-certificate authentication.** The API asks every TLS client for
  a certificate; one signed by the cluster CA is accepted in place of a
  bearer token. Daemons present their own cert to each other, so leader
  forwarding and token distribution work before tokens are in sync (the
  distributor now also replaces a peer's token when the peer answered on
  its certificate but holds a different one).
- API: `GET/POST /v1/enroll`, `GET /v1/enroll/{id}`,
  `POST /v1/enroll/{id}/{approve,deny}` (forwarded to the CA box via the
  new `ca_url` config key), `GET /v1/enroll/token` (client cert only),
  `GET /v1/ca` (public; `X-Xdebbie-CA-Fingerprint` header).
- `xdebbied bootstrap` with no `--join` listens 20 s for a running
  cluster's discovery announcements and offers to join it (leader first);
  hearing nothing, it asks for a URL, Enter = first box. Non-interactive
  (package install): a found cluster is an error pointing at `--join`.
  `--standalone` and `--discover-secs N` (0 = off) skip the wait.
- xdctl: `enroll ls [--all]`, `enroll approve|deny`, `approve <host>`, `ca`.
- Config: `ca_key` (default `/etc/xdebbie/api-ca-key.pem`), `ca_url`
  (set by `--join`, kept across `--force`; a new `--join` replaces it).

### Changed
- `bootstrap --force` on the CA box reissues the server cert but keeps the
  CA. Certs are issued with serverAuth + clientAuth.
- Bootstrap runs before the async runtime starts (plain blocking work).
- The peer CA directory (`/etc/xdebbie/peers`) is still honoured but no
  longer needed: every box's cert chains to the cluster CA.

## [0.13.0] - 2026-11-12

### Security
- **The API serves HTTPS out of the box.** Bootstrap generates a per-box CA
  and a server certificate signed by it (in-process with `rcgen`, no
  openssl) as `/etc/xdebbie/api-{ca,cert,key}.pem`, and writes
  `tls_cert`/`tls_key` into the config. The bearer token and the WireGuard
  public keys exchanged during mesh enrolment no longer cross the LAN in
  clear. The server cert's SANs cover the hostname, FQDN and every local
  IPv4 address; `bootstrap --force` reissues it after an address change.
- Trust between boxes: each daemon and `xdctl` trust the box's own CA
  (`ca_file`) plus every `*.pem` in `peer_ca_dir` (`/etc/xdebbie/peers`).
  Copy `api-ca.pem` from each box into the other's `peers/` before
  enrolling (recipe in BOOTSTRAP.md). `xdctl --ca` / `XDEBBIE_CA` take a
  comma-separated list of files or directories; `--insecure` /
  `XDEBBIE_INSECURE` skips verification for a lab.
- `xdebbie_env` and `xdebbied.toml` are root:xdebbie 0440 and the config
  directory root:xdebbie 0750. Bootstrap and the package postinst create
  the `xdebbie` system group; add an operator to it
  (`usermod -aG xdebbie`) and `source /etc/xdebbie/xdebbie_env` works
  without sudo. `token`, `token.previous` and `api-key.pem` stay root:root
  0400. Token rotation keeps the env file's group mode.

### Fixed
- Bootstrap wrote `advertise_url` commented out and `XDEBBIE_URL` as
  `http://0.0.0.0:7443`, so peers announced `127.0.0.1` in discovery and
  `xdctl leader` showed every box on loopback. `advertise_url` is now
  emitted live as `https://<fqdn>:7443` and the env file carries the same
  URL (plus `XDEBBIE_CA`).
- Package postinst forced `xdebbie_env` back to root:root 0400 on every
  upgrade; it now applies the 0440/0400 split above.

### Changed
- `xdctl` default `--url` is `https://127.0.0.1:7443`.
- New config keys `ca_file` (default `/etc/xdebbie/api-ca.pem`) and
  `peer_ca_dir` (default `/etc/xdebbie/peers`).
- `examples/four-node/prep-host.sh` masks display managers, cups,
  bluetooth, upower and power-profiles-daemon, sets `multi-user.target`
  and tells logind to ignore lid/idle/suspend — a repurposed desktop
  otherwise goes to sleep under the cluster.

## [0.12.0] - 2026-11-12

### Security
- `/etc/xdebbie/xdebbie_env` was written 0644 by bootstrap and by token
  rotation — the API token, world-readable. It, `token` and
  `token.previous` are now root:root 0400, written to a temp file that
  already has that mode and renamed into place. The package postinst
  fixes existing files on upgrade. Source the env file from a root shell.

### Changed
- xdctl verbs: every `ls` (`host`, `vm`, `volume`, `mesh`, `net`) also
  answers to `list`, `show` and `get`; `net show` is now `net ls`. The
  long form of one object is `describe`: `vm describe <name|id>`,
  `volume describe <id>`, `host describe <name>` (new), `mesh describe`
  (the full `{spec, status}` JSON, formerly `mesh get`). `vm get <id>` and
  `volume get <id>` no longer exist — `get` lists now.
- **The mesh is on by default.** A config with no `[mesh]` section now
  meshes on the first host's bridge with a managed WireGuard underlay
  (`wg-flock`, 10.22.`<box>`.1/16, port 51820) and zero peers: the bridge
  MTU is pinned, the `xdebbie_mesh` nftables table installed and the
  WireGuard link keyed, so the box is ready to be enrolled from another one
  without editing anything. Inside `[mesh]`, `enabled` defaults to true,
  `bridge` defaults to the first `[[hosts]]` bridge, and `[mesh.wireguard]`
  is assumed unless `allow_plain_underlay = true` (you bring the underlay).
  `enabled = false` opts out. `PUT /v1/mesh` without `enabled` also means
  enabled now. Bootstrap writes the `[mesh]` section out live instead of
  commented, and its ufw rules follow the effective mesh (WireGuard and
  Geneve ports open on a default config).
- Why: the regeneration bug fixed in 0.11.2 showed that a dropped `[mesh]`
  silently took a box out of the mesh. The default should be the thing the
  rest of the system assumes.
- `xdebbied bootstrap --box <0-253>` (default 0) sets the mesh box id in
  the generated `[mesh]` and gives the libvirt network bootstrap creates the
  bridge MAC `52:54:00:23:<box>:fe` that the derived FDB scheme expects —
  previously libvirt picked a random one and the mesh reported
  `BridgeMacMismatch` forever. An existing network is not changed; bootstrap
  warns and says how to fix it.

## [0.11.2] - 2026-11-12

### Fixed
- Bootstrap replaced a hand-edited `xdebbied.toml` whenever it failed to
  parse (a typo was enough), silently dropping `volume_group`, `[network]`,
  `[mesh]` and the rest. It now leaves such a file alone and warns; with
  `--force` it backs the old file up as `.bak-<timestamp>` and carries the
  operator's settings (`volume_group`, `thin_pool`, `tls_*`, `advertise_url`,
  `policy`, `reconcile_interval_secs`, `host_stale_secs`, `[network]`,
  `[mesh]`, `[[hosts]]`) into the regenerated one. A `--force` token
  regeneration is backed up and warned about too.
- A config, state or token file that does not load now exits with status
  78 (`EX_CONFIG`) and `xdebbied.service` lists it in
  `RestartPreventExitStatus`, so the failure stays visible in
  `systemctl status` instead of cycling through bootstrap every few
  seconds.

## [0.11.1] - 2026-11-12

### Fixed
- xdebbied exited at startup (`missing field iodepth`) on a state file
  holding a volume created by 0.9.1 or older, whose `perf` had the earlier
  shape. `perf` is an annotation: one that does not parse is now read as
  `null` instead of making the whole state file unreadable. `Store::open`
  errors name the file.

## [0.11.0] - 2026-11-12

### Added
- **Token rotation.** `POST /v1/token/rotate` on the leader (`xdctl token
  rotate`) mints a new bearer token and keeps accepting the old one. The
  leader pushes the pair to every peer (`PUT /v1/token`, with the token the
  peer still knows) and confirms each with `GET /v1/token` using the new
  token; when every peer is confirmed the old token is retired everywhere,
  peers first, leader last. `GET /v1/token` / `xdctl token status` show
  fingerprints and each peer's state (`current`, `overlap`, `installing`,
  `stale`, `unreachable`). On disk: `token_file` always holds the current
  token, `token_file.previous` exists during a rotation (a restart resumes
  it), and `export XDEBBIE_TOKEN=` in `xdebbie_env` is rewritten. A slow
  sweep afterwards tidies peers still holding a retired token and reports
  ones that missed the rotation as `stale`. `TokenStatus`, `TokenNode`,
  `TokenSet`, `TokenRotated` in `xdebbie-core`.

## [0.10.0] - 2026-11-12

### Changed
- **The elected leader decides.** Only the leader runs the reconciler
  (scheduler, VM steps, volume attach); followers log `follower: reconciler
  idle, the leader decides` and wait. Cluster routes (`/v1/hosts`, `/v1/vms`,
  `/v1/volumes`, `/v1/failure-domains`, `/v1/schedule`) asked of a follower
  are forwarded to the leader verbatim and the reply relayed
  (`X-Xdebbie-Forwarded-By` marks the hop; a second hop answers 503). During
  an election followers answer 503 with `Retry-After: 2`; an unreachable
  leader is a 502 naming it. `/v1/leader`, `/v1/network`, `/v1/mesh*` and
  `/healthz` stay local. Standalone (discovery disabled or no multicast
  socket) is unchanged: the box is its own leader.
- `xdctl` talks to the leader: it asks `/v1/leader` on the configured URL
  (now accepts a comma-separated seed list) and uses `leader.api_url` for
  the command; an election in progress is waited out for up to 20 s. Older
  daemons without `/v1/leader` are used as-is.
- The DHCP gate reads the same leadership as everything else.
- Discovery binds the multicast socket with `SO_REUSEADDR`/`SO_REUSEPORT`
  and on the port of `multicast_addr` (it was hard-wired to 7442).

### Added
- `GET /v1/leader`: `{this, state, is_leader, leader, peers}` and
  `xdctl leader`.
- `advertise_url` in `xdebbied.toml`: the URL peers and clients use for this
  box. Default derives from the listen address; `0.0.0.0` is replaced by
  the default-route interface IP instead of being announced as-is.
- `LeaderStatus`/`LeaderRef` in `xdebbie-core`.

### Removed
- Unused discovery leftovers (`PeerInfo.capacity`, `PeerTable::remove`,
  `highest_score`, `DiscoveryMessage::sequence`, `ElectionStateMachine::score`).

## [0.9.0] - 2026-11-11

### Added
- **Standalone volumes** (`/v1/volumes`, `xdctl volume`): ABE volumes with
  their own lifecycle, hot-plugged into a VM as a virtio disk. Create and
  delete talk to ABE synchronously (the caller needs the id ABE assigns);
  attach and detach are reconciled (`attachTo` wish, `attached {vm, host,
  target}` observation, `message`). The host does `nvme connect` and `virsh
  attach-device --persistent` with the volume id as the virtio serial, so
  the guest finds it at `/dev/disk/by-id/virtio-<first 20 chars of id>`
  and never needs a route to ABE. Re-attached every tick while wanted, so
  host reboots and recreated domains heal; a deleted VM just lets go of its
  volumes. ABE's `bytes` and fio `perf` are carried in the record. This is
  the path `abe-csi` uses from inside Kubernetes VMs (3× faster sequential
  reads than an in-guest NVMe/TCP initiator in our tests).
- `DiskRole::Volume` and `Volume`/`Attachment`/`VolumePerf` in
  `xdebbie-core`; `State.volumes` in the store (absent in old files).

## [0.8.6] - 2026-11-11

### Fixed
- `xdebbied.service` lets bootstrap write `/etc/ufw` and `/etc/default/ufw`
  (0.8.5's firewall step failed under `ProtectSystem` with
  "'/etc/default/ufw' is not writable" and ufw was never enabled). The unit
  now also carries `/etc/lvm` and `/dev` itself, replacing the hand-made
  `lvm-access.conf` drop-in hosts needed before.

## [0.8.5] - 2026-11-11

### Changed
- **ufw is the host firewall.** `xdebbied bootstrap` (the unit's
  `ExecStartPre`) replaces the `XDEBBIE-INPUT` iptables chain — which
  allowed all TCP from every local network, overlay included — with ufw:
  default deny inbound, `ufw allow` rules tagged `xdebbie …` for ssh, the
  API and libvirt TLS from local networks, WireGuard from anywhere, Geneve
  on the underlay interface only, discovery multicast, and DHCP on the
  bridge; then `ufw --force enable`. The legacy chain is removed if found.
  Rules are derived from `xdebbied.toml` (`listen`, `[mesh]`,
  `[mesh.wireguard]`, `multicast_addr`, `[network]`). `ufw` is a package
  dependency. See `docs/mesh.md` "Host firewall".
- `get_hostname()` prefers `hostname -f` (FQDN everywhere).

## [0.7.0] - 2026-11-11

### Added
- **ABE-backed VM disks** (`spec.storage = abe`, `docs/storage.md`). Each
  hypervisor runs an [ABE](https://github.com/briankmatheson/abe) NVMe/TCP
  exporter (`[[hosts]].abe = "http://…"`); a VM scheduled there gets its root
  (and optional data) volume from that ABE, attached on the host with
  `nvme connect … --ctrl-loss-tmo -1`, addressed by the stable
  `/dev/disk/by-id/nvme-uuid.<id>` link, root filled once from the base image
  with `qemu-img convert -n`. Volumes are recorded in `Vm.disks[]` (server,
  traddr, port, id, bytes, populated) *before* provisioning continues, so a
  failure or crash never allocates twice; `start` re-attaches after a host
  reboot; delete disconnects and removes every volume. Local storage is
  unchanged and remains the default.
- `xdctl vm create --storage abe`, `xdctl host add --abe URL`; CAPX
  `XDebbie8sMachineTemplate.spec.template.spec.storage` and `dataDiskGib`.
- Config: `nvme`, `qemu_img`, `nvme_sys` (binary/sysfs paths, for tests).
- `tests/abe/run.sh`: unprivileged end-to-end with the real daemon, a fake
  ABE API, stub nvme/qemu-img/virsh and a tmpfs over `/dev/disk/by-id`
  (10 checks incl. retry-without-leak and reboot re-attach).

### Changed
- `Hypervisor` trait gains `prepare_disks(host, vm, &mut disks)` (default
  no-op) and `Patch.disks`; the reconciler persists partial disk allocation
  even when provisioning fails.
- Live migration of `storage = abe` VMs is refused with a clear message
  (attaching on a remote host is the next step).

### Requires
- abe ≥ 0.2.0 on the hosts (`device_uuid`, `traddr` in replies, `raw=true`).

## [0.6.0] - 2026-11-11

### Added
- **Overlay addressing + built-in DHCP responder** (`[network]`,
  `docs/network.md`). The scheduler allocates each VM an IPv4 address in the
  same store transaction that creates it (`vm.ip`, first `InternalIP`, shown
  by `xdctl vm ls` before first boot; pin with `spec.ip` / `xdctl vm create
  --ip`). A small DHCPv4 responder bound to the bridge (`SO_BINDTODEVICE`,
  udp/67) answers *only* for MACs found in the VM store with exactly the
  stored address — OFFER/ACK/NAK/INFORM, unknown MACs ignored — and hands out
  mask, router, DNS, hostname, domain, lease, and **option 26 = the mesh MTU**
  when the bridge is a mesh overlay. No lease database: the (MAC, IP) pair is
  part of the VM record and lives as long as it does. `leader_only` gates
  answering on the election for the day control planes share state.
- Existing VMs are **adopted** on startup: a VM that already reported an
  `InternalIP` in `cidr` keeps it, others are allocated.
- `GET /v1/network`, `xdctl net show` (config, bound/serving/standby, counters)
  and `xdctl net seen` (MACs heard and what they were told).
- Responder rebinds by itself when the bridge is recreated (libvirt
  `net-destroy`/`net-start`) or when udp/67 becomes free.
- `tests/dhcp/run.sh`: unprivileged netns end-to-end with the real daemon and
  busybox `udhcpc` (13 checks: allocation/pinning/conflicts, real client
  bound with all options, stranger ignored, stale REQUEST → NAK, counters,
  address reuse after delete, rebind after bridge recreate).

### Changed
- `xdebbied bootstrap` creates the libvirt network **without** a dnsmasq DHCP
  range and writes an active `[network]`; when adopting a pre-existing
  network the block is emitted commented out.
- Reconcile keeps the allocated address first in `vm.addresses` whatever the
  guest agent / ARP table reports.

## [0.5.2] - 2026-11-11

### Fixed
- **WireGuard key unreadable under AppArmor.** Debian's `wireguard-tools` ships
  an AppArmor profile for `/usr/bin/wg` that only permits key files under
  `/etc/wireguard`, so `wg set <dev> private-key /var/lib/xdebbie/wg.key`
  failed every tick with `fopen: Permission denied` (even as root) and the
  underlay never came up. xdebbied now reads the key itself and feeds it to
  `wg set … private-key /dev/stdin` over a pipe, which AppArmor does not
  path-mediate; the file path is kept only as a fallback.
- The .deb also ships `/etc/apparmor.d/local/wg` (conffile) allowing
  `/var/lib/xdebbie/wg.key r,` and reloads the `wg` profile in postinst so
  manual `wg set … private-key /var/lib/xdebbie/wg.key` works for operators.

## [0.5.1] - 2026-11-11

### Changed
- **STP is forced off on the mesh bridge.** The mesh is loop-free by
  construction (isolated tunnel ports), and BPDUs leaking across Geneve
  tunnels would only make STP block ports or storm topology changes. The
  planner now emits `set_bridge_stp_off` whenever the bridge reports
  `stp_state 1` (libvirt turns it on by default; the next tick turns it
  back off), and `BridgeStpEnabled` only remains set if that write failed.
  Bootstrap creates the libvirt network with `stp='off'`.

### Fixed
- `xdctl … | head` no longer panics with "Broken pipe" (SIGPIPE restored to
  its default disposition).

## [0.5.0] - 2026-11-11

### Added
- **Managed WireGuard underlay for the mesh.** With `[mesh.wireguard]` (or
  `spec.wireguard` over the API) `xdebbied` creates the underlay interface
  named by `underlay` as a WireGuard link, keyed from
  `/var/lib/xdebbie/wg.key` (generated once, 0600), addressed
  `10.22.<box>.1/16`, and keeps one WireGuard peer per mesh peer
  (`allowed-ips <remote>/32`, `persistent-keepalive`). Geneve packets between
  boxes are therefore always encrypted and authenticated; a peer's `remote`
  is derived (`10.22.<box>.1`) so enrolment is just the peer's `pubkey` and
  `endpoint`. Same discipline as the Geneve layer: ownership by name + alias
  + kind, derived from kernel state each tick, zero writes on a converged
  restart, foreign links never touched (`WireguardConflict` blocks instead).
  `status.wireguard` reports this box's public key, port, address and
  per-peer handshake age / byte counters.
- `xdctl mesh wg` prints the local WireGuard identity and the exact
  `xdctl mesh peer add … --pubkey … --endpoint …` line to run on other boxes;
  `xdctl mesh peer add` gains `--pubkey`/`--endpoint` and makes `REMOTE`
  optional.
- Harness test M14: keys, enrolment, encrypted carrier (nft counters prove
  no plaintext Geneve crosses the carrier), silent restart, peer removal,
  teardown.
- Package now depends on `wireguard-tools`; `/etc/modules-load.d/xdebbie-mesh.conf`
  also loads `wireguard`.

### Changed
- `peers[].remote` is optional in the API/TOML when `wireguard` is set
  (required otherwise; validation says so).

## [0.4.1] - 2026-11-10

### Fixed
- **Bootstrap created the libvirt network with the subnet's network address
  as its `<ip address>`** (`192.168.100.0` instead of `192.168.100.1`), so the
  host had no usable gateway on the bridge. `ensure_network` now derives the
  first host address and the netmask from the CIDR for any prefix 8–30.
- **Bootstrap continued after `systemctl start libvirtd` failed** and then
  died three steps later with "failed to connect socket". It now probes the
  URI (`virsh uri`); if nothing answers it stops immediately and prints
  `systemctl status libvirtd` so the real cause (e.g. a `243/CREDENTIALS`
  TPM-sealed secret-driver key on Debian testing) is visible.

## [0.4.0-1] - 2026-11-10

### Added
- **Geneve overlay mesh (X12).** New `mesh` module in `xdebbied` stitches the
  overlay bridge of every host into one L2 segment: one `gnv-b<P>` Geneve
  tunnel per peer (same VNI/dstport, different remote) enslaved to the bridge
  with `isolated on`; `derived` mode pins 17 static FDB entries per peer and
  disables learning/flooding on tunnel ports; MTU = underlay − 50 applied to
  tunnels, bridge and new VM NICs; `nft table inet xdebbie_mesh` drops the
  Geneve port on non-underlay interfaces; in-process ICMP probes with
  hysteresis drive per-peer `Up/Down/Error` and `Ready/Degraded` conditions.
  Reconciliation is derived from kernel state (zero writes on a converged
  restart) and only ever touches links named `gnv-b*` carrying the
  `xdebbie-mesh/v1` alias. Configured via a `[mesh]` TOML section (validated
  at startup) or the new `/v1/mesh` API (`GET`/`PUT` with `If-Match`/`DELETE`,
  `/v1/mesh/peers/{box}`, `POST /v1/mesh/reconcile`), persisted in
  `/var/lib/xdebbie/mesh.json`; API state shadows TOML.
- `xdctl mesh ls|get|apply|peer add|peer rm|delete|reconcile`.
- `xdebbied serve --mesh-only` runs only the mesh manager and its routes.
- `tests/mesh/`: 3-host network-namespace harness and M1–M13 acceptance
  tests (run unprivileged under `unshare -Urnm`).
- Package ships `/etc/modules-load.d/xdebbie-mesh.conf` (`geneve`) and now
  depends on `iproute2` and `nftables`. The generated `xdebbied.toml` carries
  a commented-out `[mesh]` section; the mesh is **off by default**.

## [Unreleased] - 2026-11-08

### Added
- **Guest fstrim on every boot via NoCloud vendor-data.** Seeds now carry a
  vendor-data script (run once by cloud-init `scripts-vendor`, so it never
  merges with the caller's user-data) that installs `xdebbie-fstrim.service`
  -- a oneshot `fstrim -av` after `local-fs.target` -- and enables the distro
  `fstrim.timer`. Freed blocks go back to the thin pool instead of pinning
  allocation at the high-water mark. `seed_command` gains a `{vendor}`
  placeholder; configs without it get `--vendor-data` injected automatically
  when the builder is `cloud-localds`.

### Changed
- **LVM root disks honour `diskGib`** with a 25 GiB floor. Previously a thin
  snapshot silently inherited the base image's size (e.g. 10 GiB) regardless
  of what was requested. Now `create_root_disk` runs `lvextend` after the
  snapshot, and grows existing undersized root LVs on reconcile. The guest's
  cloud-init growpart/resizefs picks up the space on next boot.

### Fixed
- **VMs not coming back after host reboot**: LVM thin pool (and every VM disk
  in it) stayed inactive after reboot because `thin-provisioning-tools`
  (`thin_check`) was not installed, so libvirt autostart failed for all VMs.
  - `lvm2` and `thin-provisioning-tools` are now hard dependencies (deb
    `Depends:` and bootstrap `REQUIRED_PACKAGES`)
  - `LvmManager::ensure_activated()` runs `vgchange -ay -K` at startup and
    reports a clear, actionable error if the thin pool is still inactive
  - After storage activation, xdebbied starts any libvirt domains that are
    marked autostart but shut off (`virsh list --autostart --inactive`)
  - `xdebbied.service` now orders after `lvm2-monitor`, `libvirtd`, `virtqemud`
- **Bootstrap libvirtd check**: Changed from fatal error to warning when libvirtd.service fails
  - Allows bootstrap to continue when libvirt uses socket activation
  - Bootstrap now works on systems where libvirtd.service is broken but socket activation works
  - Emits warning: "libvirtd service not available (this is OK if using socket activation)"

## [0.3.2] - 2026-11-08

### Fixed
- **Systemd dependency issue**: Changed `Requires=libvirtd.service` to `Wants=libvirtd.service virtqemud.service`
  - Resolves "Dependency failed" error on systems with modular libvirt daemons
  - Now works with both monolithic libvirtd and modular virtqemud
  - Compatible with Debian 12+, Ubuntu 22.04+ (default modular setup)
  - Better error messages if libvirt is missing entirely

### Changed
- Systemd service: Hard dependency → Soft preference
- Added support for virtqemud (modular QEMU daemon)
- Service now starts even if libvirt daemons not present (fails with clear error later)

## [0.3.1] - 2026-11-08

### Fixed
- **Bootstrap systemd failure**: Environment file now written to `/etc/xdebbie/xdebbie_env` instead of `/root/.xdebbie_env`
  - Resolves "Read-only file system" error when service runs with ProtectHome=true
  - System-wide environment file accessible to all users
  - Graceful error handling (warns instead of failing)
- **Documentation**: Updated all references from `~/.xdebbie_env` to `/etc/xdebbie/xdebbie_env`
- **Installation**: Service now starts successfully after `dpkg -i`

### Changed
- Environment file constant: `.xdebbie_env` → `xdebbie_env`
- Bootstrap now writes to system directory instead of home directory
- postinst script updated with correct environment file location

## [0.3.0] - 2026-11-08

### Added
- **Auto-Discovery**: Multicast peer discovery on 239.0.0.42:7442
  - Automatic peer detection via multicast UDP
  - ANNOUNCE messages every 5s with node capabilities
  - HEARTBEAT messages every 1s for liveness
  - Zero-configuration clustering
  - Enabled by default, can be disabled
- **Leader Election**: Bully algorithm with score-based ranking
  - Score components: uptime (0-1000) + capacity (0-1000) + load (0-1000) + incumbent bonus (+500) + UUID tiebreaker
  - Automatic failover in <15s
  - ELECTION_PROPOSE and ELECTION_VOTE messages
  - Majority voting for leader selection
  - Self-stabilizing algorithm
- **High Availability**:
  - Leader runs active scheduler
  - Followers maintain shadow state
  - Automatic leader election on failure
  - No single point of failure
  - Peer timeout and cleanup (15s)
- **Documentation**:
  - Discovery and election guide (DISCOVERY.md)
  - Network requirements and troubleshooting
  - Monitoring and debugging instructions

### Changed
- Package description updated to reflect discovery features
- Config file includes discovery settings (enable_discovery, multicast_addr)
- Bootstrap generates discovery-enabled config by default
- Binary size increased to ~9.1 MB (includes discovery code)

### Technical
- New modules: `discovery/` (engine, messages, multicast, peer) and `election/` (state, scoring)
- Dependencies: Added `uuid` with serde support, `num_cpus`
- Discovery engine runs as async tokio task
- Multicast socket with TTL=1 (local network only)

## [0.2.0] - 2026-11-08

### Added
- **Self-Bootstrapping**: Complete automatic setup on stock Debian 13
  - Auto-installs dependencies (libvirt, qemu, cloud-image-utils)
  - Auto-creates libvirt network (virbr-xdebbie on 192.168.100.0/24)
  - Auto-creates storage pool (/var/lib/libvirt/xdebbie)
  - Generates configuration file (/etc/xdebbie/xdebbied.toml)
  - Generates secure API token (256-bit)
  - Creates client environment file (/etc/xdebbie/xdebbie_env)
- **Debian Package**: Professional .deb with systemd integration
  - Systemd service with proper network/disk ordering
  - Auto-runs bootstrap on first install
  - Starts on boot, restarts on failure
  - Clean upgrade/removal paths
  - Maintainer scripts (postinst, prerm, postrm)
- **CLI Tool (xdctl)**: Included in Debian package
  - `xdctl host ls` - List hypervisor hosts
  - `xdctl vm ls` - List virtual machines
  - `xdctl vm create` - Create VMs
  - `xdctl vm delete` - Delete VMs
  - JSON output support (`--json`)
- **Documentation**:
  - Bootstrap guide (BOOTSTRAP.md)
  - Quick start guide (docs/quickstart.md)
  - Migration guide (docs/migration.md)
  - Debian package documentation (docs/debian-package.md)
  - Complete design documents (docs/design/)

### Changed
- **Renamed from qfodufk8s to XDebbie**
  - qfodufk8sd → xdebbied (daemon)
  - qfodufk8sctl → xdctl (CLI tool)
  - CAPQ → CAPX (Cluster API Provider)
  - All paths updated (/etc/xdebbie, /var/lib/xdebbie, etc.)
  - Environment variables (XDEBBIE_URL, XDEBBIE_TOKEN)

### Fixed
- Package name typo in description ("XDebbie8s" → "XDebbie")
- OpenSSL development dependencies documented
- CAPX module reference (qfodufk8s.rs → xdebbie.rs)

## [0.1.0] - 2026-11-02

### Added
- Initial release as qfodufk8s
- VM orchestration via libvirt/QEMU
- HTTP API for VM management (:7443)
- Placement policies (spread/binpack)
- State persistence
- Cloud-init support (NoCloud datasource)
- Cluster API Provider (CAPQ)
- Basic CLI tool (qfodufk8sctl)

[0.3.2]: https://github.com/briankmatheson/xdebbie/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/briankmatheson/xdebbie/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/briankmatheson/xdebbie/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/briankmatheson/xdebbie/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/briankmatheson/xdebbie/releases/tag/v0.1.0
