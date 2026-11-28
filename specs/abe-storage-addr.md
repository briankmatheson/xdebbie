# abe on the storage network: address, name, gate

Status: part built. This PR has the blackhole gate (wired), the address,
name and `ABE_LISTEN` rules (pure, tested, not wired) and the storage DNS
responder (tested, not wired). Section 9 lists what is left and the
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
3. **Address.** The box's storage address is 10.24.N.1 on `virbr-abe`
   (section 5).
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
- **Source of truth:** the leader. It knows host to box id from enrollment.
  Followers need the box id to build the zone. Recommended: the leader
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

## 5. The address (rule built: storage/addr.rs)

`host_addr(storage_cidr, box_id)` is 10.24.N.1, the address bootstrap
already puts on `virbr-abe`. This is the design choice in place of a
second allocator:

- The leader assigns the box id, and the address follows from it. It is
  therefore stable across leader changes and never reused while the box
  exists, because the box id is not.
- It needs no new store field, so there is no `deny_unknown_fields`
  problem for this part.
- **DHCP for the host side:** no. The host's own `virbr-abe` address is
  static from libvirt's network definition, and a DHCP client on a bridge
  the same box serves would only ask itself. DHCP stays where it already
  is: VMs get their overlay address from the leader by DHCP, and their
  storage address follows from it. If "and dhcp" meant the host should
  really ask (for a box whose storage NIC is a physical port on a shared
  storage switch), that is a different topology: a responder on that
  switch answering the box MAC with the same 10.24.N.1. The responder's
  MAC-to-IP model fits it (one more `(MAC, IP)` pair per box, keyed by the
  box's storage NIC MAC). **Decision needed.**
- Tests: the address is unique per box id, follows the id and not the
  leader, and a /24 has room for box 0 only.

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
  `host_addr(storage, box)`. The CSR (or the signer) adds the zone name.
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

1. The mesh routes for option (a), or the user's choice instead.
2. Wiring the DNS: the zone in the store, the serve task started when the
   gate opens and the address exists, the abe client's resolver, and the
   firewall's port 53.
3. The `storage_zone` and `storage_abe_restart` keys: config, the
   template, the generated example and configuration.md.
4. The env file, the drop-in and the restart guard.
5. SANs in `box_ips`.
6. The registrar's URL update.
7. Host-side DHCP, only if the user wants the shared-switch topology
   (section 5).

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
