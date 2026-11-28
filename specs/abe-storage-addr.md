# abe on the storage network: address, name, gate

Status: part built. This PR has the blackhole gate and the VM cap
(wired); box shares, stored and mirrored, but not yet used to allocate
(section 5); the address, name and `ABE_LISTEN` rules (pure, tested, not
wired); and the storage DNS responder (tested, not wired). Section 9 lists what is left and the
decisions it needs.

The ask (2026-11-28), in order:

1. "abe listens on 10.24.x.y/16:2 where x and y are assigned by the master
   and dhcp."
2. "dns first, lookups and zone xfers 10.24 only, runtime check to ensure
   blackhole route before enabling any storage addressing at all."

abe (abe PR #23) now defaults to `ABE_LISTEN=10.222.222.0:2` on the
loopback and takes a list, so an xdebbie box runs abe with
`ABE_LISTEN=10.222.222.0:2,<storage address>:2`.

## 1. What exists already

- `[network] storage_cidr` (10.24.0.0/16), the same prefix as the overlay.
- `[[hosts]] storage_bridge` (`virbr-abe`). Bootstrap makes it an
  *isolated* libvirt network on every box, with the host at its box
  block's first address: box N has **10.24.N.1** on `virbr-abe`
  (`ensure_storage_networks`, bootstrap/mod.rs). It is static. The host
  never asks DHCP for it.
- VMs get a second NIC there. Their address keeps the host bits of their
  overlay address (10.23.0.21 becomes 10.24.0.21, `NetworkConfig::storage_ip`).
  The overlay address comes from the leader's allocator and reaches the
  VM by DHCP on the overlay bridge. So for a VM, "x and y assigned by the
  master and dhcp" is already true.
- Box ids are allocated by the leader (enroll.rs). They are persisted, kept
  for a box that re-enrolls, and never handed to another host while the
  box is present (`a_present_box_id_is_never_handed_to_another_host`).
- `[mesh] blackholes` defaults to 10.22/16, 10.23/16 and 10.24/16 at the
  worst metric (mesh/plan.rs), so a missing connected route never leaks
  10.24 to the default route.
- The firewall accepts abe's API and NVMe/TCP ports on the storage bridge
  only, from `storage_cidr` (bootstrap/firewall.rs).
- Certificates: a box's cert from the CA carries 10.22.N.1 and 10.23.N.1
  (`box_ips`, enroll.rs). abe uses the same `/etc/xdebbie/api-cert.pem`.

## 2. Order at run time

Every step waits for the one before it:

1. **Gate.** A blackhole route covering `storage_cidr` is in the kernel
   (section 3).
2. **DNS.** The box serves the storage zone on its storage address
   (section 4).
3. **Address.** The box's storage address is the first of its share,
   10.24.S.1 on `virbr-abe` (section 5).
4. **abe.** abe listens on `10.222.222.0:2,10.24.N.1:2` and its cert
   names the address (sections 6 and 7).
5. **URL.** The host record's `abe` becomes `https://<host>.<zone>:2`
   (section 8).

If the gate closes, steps 2-5 stop where they are. Nothing already
written is undone automatically. The status shows the gate closed.

## 3. The blackhole gate (built: storage/gate.rs)

- It reads the live route table, `ip -j -4 route show type blackhole`,
  never the configuration. Any blackhole route at any metric that covers
  all of `storage_cidr` counts. A /8 counts; a /24 inside does not.
- It runs at start and every 30 s while `storage_cidr` is set.
- While closed it logs at ERROR: on the first check, on every change,
  and every 10 minutes after that. It also shows in `GET /v1/network`:
  `"storage": {"cidr", "enabled", "checked", "error"}`. That is what the
  page reads. Before the first check it shows `enabled: false`,
  `error: "not checked yet"`.
- A table that cannot be read keeps the gate closed.
- `storage::gate::enabled()` is what every later step asks.
- Tests: parsing at any metric, coverage (wider, narrower, neighbour,
  default), present, absent and unreadable, and the gate following the
  route as it comes and goes.

## 4. DNS first (responder built: storage/dns.rs; not wired)

- **Zone:** `[network] storage_zone`, defaulting to `storage.<[network] domain>`.
  With neither set, there is no storage DNS and therefore no storage
  addressing (status says why). This puts no site name in the code.
- **Records:** `<label>.<zone> A 10.24.N.1` for every box, plus SOA and NS.
  The label is the host name's first part, cleaned (`storage::addr::label`).
  The serial is the store's revision, or the time of the last change.
- **Source of truth:** the leader's shares (section 5), which followers
  already mirror (`GET /v1/shares`), so every box can build the zone.
  Recommended: the leader
  publishes the zone itself, as a small `storageZone` list in the store
  that followers already mirror. Each box then serves the same zone, and
  no box depends on another box for lookups.
  - Mind `deny_unknown_fields` on `Host`: a new field on the host record
    breaks older followers that mirror it. Use a new top-level store key
    that old followers ignore (check `store.rs`'s own struct first), or
    upgrade every box before the leader writes it.
- **Where it answers:** UDP and TCP port 53, bound to the box's 10.24.N.1
  only (`serve` refuses any address outside `storage_cidr` and never binds
  0.0.0.0). It answers REFUSED to any source outside `storage_cidr`, for
  queries, AXFR and IXFR. Transfers go over TCP only; AXFR or IXFR over
  UDP is refused. A secondary elsewhere (for example the hub's NSD) can
  transfer the zone only from a 10.24 address.
- **Who uses it:** xdebbied's abe client resolves `*.<zone>` through the
  local storage DNS (10.24.N.1:53), not the system resolver. It passes a
  resolver to reqwest for those names only, so the system resolver needs
  no change.
- **Firewall:** add 53/udp and 53/tcp on `virbr-abe` from `storage_cidr`,
  next to abe's ports. Nothing on the LAN.

## 5. Box shares and the address (built: shares.rs, storage/addr.rs, the VM cap)

The user's rule (2026-11-28): "default hard max of 250 VMs per machine,
each box gets assigned a configurable share of the network, defaulting
to /24. Networks are stacked in by the leader, removed and reassigned
when boxes are deleted from the mesh." And: "if the mesh is down, a
disconnected box or split up mesh should become its own leader but make
sure it keeps the address range the same."

**One share, both networks.** A share is one aligned block of
`[network] box_share_prefix` (default 24), given as an offset. The same
offset is used in the overlay (`cidr`, 10.23/16) and in the storage
network (`storage_cidr`, 10.24/16); `validate` already makes them the
same size. So a box with share +1280/24 has 10.23.5.0/24 for its VMs and
10.24.5.1 for abe. The box's own address is the share's first, and its
VM pool is the rest (`Block::pool`).

**The VM cap.** `max_vms_per_box` (top level, default 250) is a hard cap.
Placement, migrate-all, live migration and the dry run all refuse a box
that already runs that many (`place_capped`). The refusal reads
`vm cap per box (max_vms_per_box)`, and a pinned VM gets the same
reason. The config refuses a cap that does not fit the share (a /24 holds
253 addresses, a /25 125). That is what keeps a box's VMs inside its
share.

**Allocation rules** (`Shares`, in the store):

- **Stacked:** a new share is the lowest free aligned block.
- **Kept:** asking again returns the same block, with or without a
  majority. Nothing renumbers a share while its box exists.
- **Majority only:** a new share needs a majority, and so does a free.
  This is the partition fence of #68 (`reconcile::quorum`: more than half
  of the boxes this leader knows of heard within `host_stale_secs`;
  `shares::majority` is the same rule). A standalone box counts as a
  majority, as in #68.
- **Free only on an explicit delete,** never because a box went missing.
- **Quarantine before reuse:** a freed block is not handed out for 25 h
  (longer than the default 24 h DHCP lease), and not until the caller's
  `busy(block)` check says nothing uses it: no VM address in it in either
  network, no route, no DNS record. Wiring has to supply that check from
  the store (VMs), the mesh routes and the storage zone.
- **Adopt at upgrade:** `adopt(host, Block::of_box_id(N))` records the /24
  each existing box uses today (timesink 0, gram 1, backup 2,
  simplyaviary 5). It needs no quorum because it changes nothing on the
  wire, and it refuses overlaps. Live VMs are not renumbered. The next
  new box gets the first gap (box 3's old /24).

**Partitions.** Each side of a split elects its own leader, as today. On
both sides every share stays as it is. A cut-off box keeps giving its VMs
addresses from its own share, up to the cap, so VMs keep starting.
Only the side with a majority can add a box or free one. The minority
side refuses with `no new or freed address shares: this leader hears 2 of
the 5 boxes it knows of, not a majority (partition fence, xdebbie#64)`,
so the two sides can never hand out the same block.

**Heal and mirroring.** `GET /v1/shares` serves the leader's shares.
Followers *merge* them (`Shares::merge`) and never replace them:

- A box only the leader knows is added.
- A free the leader made (with a majority) is applied, and the block
  goes into quarantine on the follower too.
- Two records that disagree, either one box with two blocks or two boxes
  overlapping, are refused. Both boxes stay on their current ranges, and
  the mirror logs it at ERROR for a human to settle (the two-admins or
  owner approval idea fits here).
- A leader older than shares answers 404, and the follower keeps its own.

**Where it is stored, and old followers.** The shares are not on `Host`,
whose `deny_unknown_fields` would make an older follower fail on the
record. They are a new top-level store key, `shares`, and an endpoint
older daemons never call, so older followers just do not see them. The
one gap: if an older box becomes leader, it does not keep shares. When a
new leader takes over again, its own mirrored copy and adoption from box
ids bring them back, but blocks in quarantine are forgotten. Upgrade
every box before enabling share-based joins.

**Invariants for the churn harness** (plain functions in shares.rs):

- `inv_no_overlap(&Shares)`
- `inv_views_agree(&a, &b)`: two sides never give a block to two boxes
  or one box two blocks.
- `inv_unchanged(&before, &after)`
- `inv_changes_need_majority(&before, &after, had_majority)`
- `inv_vm_addr_in_share(&Shares, overlay, host, ip)`
- `majority(known, heard)` is the rule itself.

**Tests:**

- stacking and keeping;
- the same block in both networks;
- running out of space;
- adoption of the four live boxes;
- free needing a majority, and quarantine with `busy`;
- a 3 | 2 split: new box refused on the minority side and allowed on the
  majority side, no free without a majority, a VM address allocated
  inside its own share while cut off, heal with nothing moved;
- disagreeing records refused;
- a free reaching followers, and a stale free not taking a share;
- a seeded churn test over 10 seeds and 200 steps each. It covers
  splits, staggered heals (one pair at a time), joins on either side,
  leaders dying mid-allocation (the result is never written), deletes
  during a split, and VMs starting while cut off. Every invariant is
  checked after every step, with a final heal;
- the scheduler's VM cap: a full box is refused, a pinned VM gets a
  clear error, and the default is 250.

**DHCP.** The box's own interface stays static, as today. VMs get their
addresses from the leader's allocation by DHCP, now from the box's share.

## 6. ABE_LISTEN and when abe restarts (rules built; not wired)

- `abe_listen(10.24.N.1, keep)` gives `10.222.222.0:2,10.24.N.1:2[,keep…]`.
  `keep` holds the old underlay address during the migration (section 10).
- **Where it goes:** not `/etc/default/abe`, which belongs to the
  operator. xdebbied writes `/etc/xdebbie/abe-listen.env` with one line,
  `ABE_LISTEN=…`, plus a drop-in
  `/etc/systemd/system/abe.service.d/xdebbie-listen.conf` containing
  `EnvironmentFile=-/etc/xdebbie/abe-listen.env`. A later EnvironmentFile
  wins, so it overrides the operator's value. The drop-in is written once;
  delete it to give control back.
- **Restart only when needed:** `listen_changed(current, want)` compares
  the address sets, ignoring order and spaces. Nothing happens when they
  are the same.
- **Restart only when it is safe.** An abe restart does not touch the data
  path (nvmet lives in configfs), but its startup re-export pass rebuilds
  the fence from the LV tags. On 2026-11-28 that pass cut 33 live volumes
  whose fences pointed at the wrong box. So before a restart, xdebbied:
  1. holds its claim lock, so no claim it drives is in flight;
  2. reads `GET /claim/<id>` for every volume this abe exports and checks
     that each holder is the box actually using it (the 0.10 upgrade
     check);
  3. restarts only if all of them match. Otherwise it does not restart,
     logs ERROR, and shows `abe restart held: N fences disagree` in status.
- **Default policy:** `[network] storage_abe_restart = "manual"` for the
  first release. xdebbied writes the env file and reports
  `abe restart needed`, and the operator restarts. `"auto"` (with the
  checks above) comes once it has run on both boxes.
- Tests built: rendering, `keep` dedup, and restart only on a set change
  (unset means the local default).

## 7. Certificates

- abe serves `/etc/xdebbie/api-cert.pem`. Clients will connect to
  `https://<host>.<zone>:2` and to 10.24.N.1, so the cert needs DNS
  `<host>.<zone>` and IP 10.24.N.1.
- Change `box_ips` (enroll.rs) to take `storage_cidr` and add
  `host_addr(storage, share)`. The CSR (or the signer) adds the zone name.
  Boxes pick both up at their next renewal; `xdctl` can force one. abe
  loads the cert at start, so time the renewal with the restart in
  section 6.

## 8. The `abe` URL

- Only when the gate is open, the zone serves this box's name, and abe
  answers `GET /version` at `https://<name>:2` (over the storage address,
  verifying the cert) does the box's registrar set its host record's
  `abe = abe_url(name)`. Until then the operator's `[[hosts]] abe` stays.
- **Reachability: a decision is needed before this step.** 10.24.N.0/24
  exists only on box N's isolated bridge, and the 10.24/16 blackhole
  drops it everywhere else, by design. The leader's xdebbied (on another
  box) and abe-csi through it call every host's abe, so they cannot reach
  10.24.N.1 today. Options:
  - (a) Route each box's 10.24.N.1/32 over `wg-flock`: a mesh route
    `10.24.N.1/32 dev wg-flock src 10.24.M.1` on every peer M, the /32 in
    WireGuard AllowedIPs, and abe's ports plus 53 accepted on `wg-flock`
    from `storage_cidr` sources. VMs' 10.24 addresses stay box-local.
    Cross-box AXFR then comes from 10.24 addresses, as the DNS rule wants.
  - (b) Keep the API on the underlay for other boxes (`10.22.N.1:2` stays
    in the list) and use 10.24 only for VMs and the box itself.
  - (c) Make the leader reach each abe through that box's agent.

  Recommended: (a). It is the only one where "the `abe` URL is the 10.24
  name" works for every client.

## 9. What is left

1. **Reachability of other boxes' storage addresses** (section 8, a/b/c).
   This is open with the user.
2. **Wiring the shares:**
   - At start the leader adopts every enrolled box from its box id.
   - Enrolment approval allocates a share. That needs the majority check
     from `reconcile::quorum`, so it has to be exposed to the enrol path.
   - Join hands the share to bootstrap, so `pool_start`/`pool_end` and
     the bridge addresses come from the share and not from the box id.
     Until then, only /24 works end to end, because the box id and the
     share coincide.
   - `DELETE /v1/hosts/<name>` (or a new mesh delete) releases the share,
     with the quorum.
   - The `busy` check: VMs in the block, `proto 230` routes, DNS records.
   - Xdctl and the page show the shares and the reason a request was
     refused.
3. **Wiring the DNS:** the zone in the store (built from the shares), the
   serve task started once the gate opens and the address exists, the abe
   client's resolver, and port 53 in the firewall.
4. **The `storage_zone` and `storage_abe_restart` keys.**
5. **The env file, the drop-in and the restart guard.**
6. **SANs in `box_ips`:** the share's storage address and the name.
7. **The registrar's URL update.**
8. **Old leaders:** carry `shares` once every box is upgraded (section 5,
   "Where it is stored").

## 10. Migration for the two live boxes (do not run from here)

timesink (box 0, `ABE_LISTEN=10.22.0.1:2`) and simplyaviary (box 5,
`ABE_LISTEN=10.22.5.1:2`). Every step is reversible, and the old
address stays until nothing uses it.

1. Install the xdebbie release with all of section 9 on both boxes.
2. Check the gate: `ip route show type blackhole` lists 10.24.0.0/16,
   and `GET /v1/network` shows `storage.enabled: true`.
3. Check DNS from each box: `dig @10.24.N.1 <host>.<zone>` answers. From
   a LAN address it is REFUSED.
4. Renew each box's cert. `openssl x509 -noout -ext subjectAltName` shows
   10.24.N.1 and the name.
5. Set the listen list with the old address kept:
   `ABE_LISTEN=10.222.222.0:2,10.24.N.1:2,10.22.N.1:2`. Run the fence check
   (`GET /claim` for every volume, as in the abe 0.10 upgrade note), then
   restart abe on one box at a time.
   - Undo: remove the drop-in and restart.
6. Check from the other box: `curl https://<host>.<zone>:2/version` with
   the cluster cert.
7. Switch the `abe` URLs, one host record at a time, on the leader
   (`PUT /v1/hosts/<name>` or the registrar). Followers mirror it. Check
   that every store (`GET /v1/hosts` on each box) shows the new URL, and
   that abe-csi attaches and detaches still work.
   - Undo: put the old URL back.
8. Only when no store has a `10.22.N.1:2` URL, drop `10.22.N.1:2` from
   the list. Restart abe with the same fence check.
9. Remove the ufw rule for abe's API on `wg-flock` (aviary-deploy
   `bin/set-ufw.sh`, `ABE_API_PORT`) last, if option (a) did not reuse it.
