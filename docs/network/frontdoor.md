# The front door

One LAN address that any box can hold. Point the router's port forward
(or DMZ) and people's bookmarks at it, and no single box is the way in.

keepalived runs VRRP among the boxes and elects one holder. That box puts
the door's address on a link of its own, `xdfdVRID`, whose MAC is the VRRP
virtual MAC `00:00:5e:00:01:VRID`. The address is fixed, or leased by DHCP
on that MAC under the name `aviary`. Because the MAC never changes, the
router's DHCP server keeps giving the same address, its ARP cache stays
right across a failover, and its DNS keeps answering for the name.

| who | does |
|---|---|
| keepalived | the election only: no address, no interface |
| the holder's xdebbied | makes `xdfdVRID`, puts the address on it, sends gratuitous ARP, renews the lease |
| every other box | removes `xdfdVRID` if it has one |
| heartbeats | the holder says so in its signed heartbeat, so every box knows which box holds the door, and at which address |

Every box starts as `BACKUP` with `nopreempt`: the first box up takes the
door and keeps it until it fails. A box that comes back does not take it
away again. keepalived gives the door up when xdebbied stops touching its
alive file (a dead or stuck daemon), within about 4 seconds; another box
takes it within about 3 more.

## What you need

- `keepalived` installed on every box (`apt install keepalived`). xdebbied
  writes its whole configuration; do not edit `/etc/keepalived/keepalived.conf`.
  Its log line "No VIP specified" is expected: xdebbied holds the address.
- Every box on one LAN segment, the same `[frontdoor]` table on each.
- A VRID nothing else on the LAN uses for VRRP (default 23, MAC
  `00:00:5e:00:01:17`).
- For DHCP: a DHCP server on the LAN. Give MAC `00:00:5e:00:01:VRID` a
  reservation on the router so the address never changes, then point the
  port forward at that address.
- Discovery on (`enable_discovery = true`), so the holder's heartbeat
  reaches the other boxes.

## Set it up

On every box, in `xdebbied.toml`, then restart xdebbied:

```toml
[frontdoor]
interface = "eno1"          # this box's LAN NIC
# vrid = 23
# address = "dhcp"          # or "192.0.2.50/24"
# hostname = "aviary"       # DHCP option 12
# fqdn = "aviary.example.org"   # option 81; default: hostname + the lease's domain
# unicast_peers = []        # other boxes' LAN addresses, if the LAN drops multicast
```

Then check who holds it:

```bash
curl -s --cacert /etc/xdebbie/api-ca.pem -H "Authorization: Bearer $(cat /etc/xdebbie/token)" \
  https://localhost:23443/v1/frontdoor
```

```json
{"configured":true,"vrrp":"master","holder":true,"link":"xdfd23",
 "address":"192.0.2.50/24","lease":{"addr":"192.0.2.50","prefix":24,...},
 "holders_seen":[],"last_error":null}
```

On the other boxes `vrrp` is `backup`, `holder` false, and
`holders_seen` names the holder's box and address.

## Test a failover

Stop xdebbied, or power off, on the holder. Within about 7 seconds
another box shows `"holder": true` with the same address, and the router
still reaches it (same MAC). Start the old holder again: it stays a
backup.

## How it works

| step | detail |
|---|---|
| election | keepalived, `vrrp_instance xdebbie_frontdoor`, `advert_int 1`; the notify script writes the state to `/run/xdebbie/frontdoor.state` |
| liveness | xdebbied touches `/run/xdebbie/frontdoor.alive` every 2 s; keepalived's check fails when it is more than 10 s old |
| the link | `ip link add xdfdVRID link INTERFACE address 00:00:5e:00:01:VRID type macvlan mode private`; `arp_ignore=1` and `arp_announce=2` on both, so only the door's link answers for its address |
| DHCP | on the LAN interface from the door's MAC, through a raw socket (the door's link has no address before the ACK, and Linux drops IPv4 there while rp_filter is on); INIT-REBOOT for the last address (or the one the last holder advertised), else DISCOVER, OFFER, REQUEST, ACK; client id `01` + the door MAC; renews at T1 (half the lease by default); keeps the address until the lease runs out if renewal fails |
| liveness while waiting | the alive file is touched on its own timer, so a slow DHCP server does not hand the door over |
| the lease | kept in `frontdoor-lease.json` beside the state file |

## If it goes wrong

- If no box ever becomes `master`, then keepalived is not running or not
  installed: `systemctl status keepalived`, and look for `xdebbie_frontdoor`
  in `journalctl -u keepalived`.
- If two boxes say `master`, then VRRP adverts do not reach each other:
  the LAN drops multicast, or a firewall drops protocol 112. xdebbied
  adds `ufw allow in on INTERFACE proto vrrp` itself (at start and in
  bootstrap); check it is there with `ufw status`, or set `unicast_peers`
  if the LAN drops multicast.
- If the holder has no address and `last_error` says "no DHCP reply", then
  the router does not answer on that MAC: check its DHCP range, or set a
  fixed `address`.
- If the router still sends traffic to the old box after a failover, then
  it ignored the gratuitous ARP: it will follow within its ARP timeout.

## Port forwards

The router forwards to the door's address; the door's holder forwards on
to the services, and the forwards move with the door.

```toml
[frontdoor]
interface = "eno1"
public_ip = "203.0.113.7"     # optional: the router's public address, for hairpin

[[frontdoor.forward]]
proto = "tcp"
ports = [80, 443]
to = "10.23.0.243"            # a load balancer on the VM network

[[frontdoor.forward]]
proto = "udp"
ports = [53]
to = "10.23.0.243"
outside_only = true           # not the LAN's own queries to the door
```

The same forwards on every box.

| where | what |
|---|---|
| the holder | nft table `xdebbie_frontdoor`: DNAT from the door's address (and `public_ip`) to each target; hairpinned traffic from the VM network is masqueraded |
| every box | nft table `xdebbie_frontdoor_reply` marks replies from the targets' forwarded ports to anything outside the mesh (`0x2323`), unless this box DNATed the connection itself |
| every box | `ip rule fwmark 0x2323 lookup 2323`; table 2323's default route is the holder's bridge address (`10.23.H.1`), empty on the holder |
| every box | an iptables FORWARD accept for DNATed flows to each target, and `xdebbie_host`'s forward chain lets them into the bridge; no ICMP redirects on the bridge |

Replies go back through the holder, where the DNAT's connection state
turns them back, so the services see the client's own address. When the
door moves, every box points table 2323 at the new holder within a pass.

Check on any box:

```bash
ip route show table 2323          # default via the holder (nothing on the holder)
nft list table ip xdebbie_frontdoor   # on the holder only
```

## Not built yet

- Laptops (xdj) using the door's address as their WireGuard endpoint.
