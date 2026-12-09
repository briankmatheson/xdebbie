# DNS on every box

The mesh's names (boxes, VMs, services, and any zone the site declares)
are decided in one place, the **zone leader** (`zoneleader serve`,
crates/zoneleader). The leader runs where you put it, usually as a few
copies in a cluster on the mesh, and answers only two questions: a zone's
SOA, and the whole zone (a transfer).

Every box answers the lookups itself, with **`zoneleader follow`**
(`zoneleader-follow.service`, in the xdebbied package):

- it keeps a copy of every zone the leader holds, checks the leader's SOA
  every 15 seconds and at once when the leader sends NOTIFY, and fetches the
  whole zone when the serial moved;
- it keeps the copies on disk (`/var/lib/zoneleader`), so a box that starts
  while the leader is away answers from its last copy. That matters
  because the leader usually runs in a cluster whose own nodes resolve
  through the boxes;
- it answers the zones' names itself, and sends every other question on to
  the box's own resolvers (`/etc/resolv.conf`);
- only the private networks may ask (`ZONELEADER_CLIENTS` to change that).

No box is special: any of them can go away and the others still answer.
Give the VMs every box's bridge address as a resolver (`[network] dns`),
so that one box going away costs nothing.

## Turning it on

The leader lets every box xdebbied lists transfer its zones, and tells
each box when one changes: nothing to add on the leader per box. On each
box, write `/etc/xdebbie/zoneleader-follow.env`:

```sh
# the leader (ADDR or ADDR:PORT, several comma-separated)
ZONELEADER_LEADER=LEADER_ADDRESS
# the zones to copy
ZONELEADER_ZONES=mesh.example.org,lan.example.org,23.10.in-addr.arpa
# where to answer: this box's bridge address
ZONELEADER_LISTEN=BRIDGE_ADDRESS:53
```

then `systemctl start zoneleader-follow`. Nothing else on the box may be
listening on that address's port 53.

## The box itself asks it too

Each time it starts, zoneleader-follow points the box's own resolver at
the follower (`zoneleader resolver on`), so the box itself (ssh, git,
apt, xdebbied) gets the mesh's answers. Without this the box asks the
LAN's resolver, which may answer for the same names with something else:
a public wildcard, for example, that sends `ssh.gitea.MESH` to the router
and so to another machine's ssh (a "host key changed" warning).

| the box uses | what changes |
|---|---|
| systemd-resolved | `/etc/systemd/resolved.conf.d/zoneleader-follow.conf`: the follower's address, for the zones only (`Domains=~ZONE`) |
| NetworkManager | the follower's address is added to the DNS of the default route's connection, ahead of the servers DHCP gives; other names are forwarded on by the follower |
| neither | nothing; it says which `nameserver` line to put first in `/etc/resolv.conf` |

The follower never forwards to its own address, so this cannot loop.
`ZONELEADER_RESOLVER=off` in the env file leaves the resolver alone;
`zoneleader resolver off` (run with the env file's settings) and removing
the package undo it.

All the settings are in crates/zoneleader/src/follow/settings.rs.

## Checking it

```sh
journalctl -u zoneleader-follow          # "serial N from ..." per zone
dig +short SOA mesh.example.org @BRIDGE_ADDRESS    # the leader's serial
dig +short SOA mesh.example.org @LEADER_ADDRESS
dig +short debian.org @BRIDGE_ADDRESS    # forwarded
```

A zone the leader will not give ("the leader said REFUSED"): the box is
not in xdebbied's list of hosts, or its address as the leader sees it is
not its mesh address.
