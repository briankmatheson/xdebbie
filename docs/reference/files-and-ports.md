# Files, ports and interfaces

What xdebbied puts on a box, what it listens on, and what the package
installs.

## Files

| Path | Owner and mode | What |
|---|---|---|
| `/etc/xdebbie/` | root:xdebbie 0750 | Configuration directory. |
| `/etc/xdebbie/xdebbied.toml` | root:xdebbie 0440 | The [configuration](configuration.md). |
| `/etc/xdebbie/xdebbie_env` | root:xdebbie 0440 | `XDEBBIE_URL`, `XDEBBIE_TOKEN` and `XDEBBIE_CA` for `xdctl`. Source it. |
| `/etc/xdebbie/token` | root:root 0400 | The cluster's API bearer token: 64 hex characters. |
| `/etc/xdebbie/token.previous` | root:root 0400 | The old token, only while a rotation is in progress. |
| `/etc/xdebbie/api-ca.pem` | root:xdebbie 0440 | The cluster CA certificate. |
| `/etc/xdebbie/api-ca-key.pem` | root:root 0400 | The CA's private key. First box only. |
| `/etc/xdebbie/api-cert.pem` | root:xdebbie 0440 | This box's certificate, signed by the cluster CA. |
| `/etc/xdebbie/api-key.pem` | root:root 0400 | This box's private key. Never leaves the box. |
| `/etc/xdebbie/peers/*.pem` | root:xdebbie 0440 | Extra CAs to trust. Usually empty. |
| `/var/lib/xdebbie/state.json` | root | Hosts, VMs and volumes. Rewritten atomically. |
| `/var/lib/xdebbie/mesh.json` | root | The mesh spec set through the API. |
| `/var/lib/xdebbie/settings.json` | root | Runtime switches from `PUT /v1/settings`. |
| `/var/lib/xdebbie/client-config.json` | root | What xdj clients are told, from `PUT /v1/client-config`. |
| `/var/lib/xdebbie/dns-reserved.json` | root | Last good set of DNS-reserved addresses. |
| `/var/lib/xdebbie/enroll.json` | root | Enrolment requests (CA box). |
| `/var/lib/xdebbie/fenced.json` | root | abe volumes this box has given up on, kept across restarts until a retry is approved ([Fenced volumes](../storage/fenced-volumes.md)). |
| `/var/lib/xdebbie/join.json` | root | A pending `bootstrap --join`. |
| `/var/lib/xdebbie/wg.key` | root 0600 | This box's WireGuard private key. Kept when the mesh is torn down. |
| `/var/lib/xdebbie/mesh.nft` | root | The mesh's nftables table as last loaded. |
| `/etc/pki/CA/cacert.pem`, `/etc/libvirt/pki/`, `/etc/pki/libvirt/` | root | libvirt's copies of the cluster CA and this box's certificate and key, for libvirt TLS. |
| `/var/lib/libvirt/xdebbie/` | root 0711 | The `xdebbie` storage pool: VM disks and seed images, when LVM is not used. |
| `/etc/sysctl.d/90-xdebbie-forward.conf` | root | Turns on IPv4 forwarding. |
| `/etc/modules-load.d/xdebbie-mesh.conf` | root | Loads `geneve` and `wireguard` at boot. |
| `/etc/apparmor.d/local/wg` | root | Lets `wg` read `/var/lib/xdebbie/wg.key`. |
| `/etc/apparmor.d/abstractions/libvirt-qemu.d/xdebbie` | root | Conffile: lets qemu open seed ISOs (read-only, default pool path), LVM thin LVs (`/dev/dm-*`) and ABE NVMe/TCP namespaces. Your own rules go in `local/abstractions/libvirt-qemu`. |
| `/etc/apparmor.d/local/usr.lib.libvirt.virt-aa-helper` | root | The package's postinst adds one line to it: libvirt may read `/var/lib/libvirt/images/*.qcow2` backing images. |
| `/usr/lib/systemd/system/xdebbied.service` | root | The service. |

The `/var/lib/xdebbie/*.json` files sit beside `state_file`; change
`state_file` and they move with it.

## Ports

Bootstrap opens these in ufw (default deny inbound). Each rule carries a
comment starting `xdebbie`.

| Port | Protocol | Accepted from | What |
|---|---|---|---|
| 22 | TCP | anywhere | SSH, so you are never locked out. |
| 23443 | TCP | every network the box has an address on | The xdebbied API (`listen`). |
| 23442 | UDP | local networks | Discovery multicast to 239.0.0.42 (`multicast_addr`). Only while discovery is on. |
| 51820 | UDP | anywhere | The WireGuard underlay (`[mesh.wireguard] listen_port`). |
| 6081 | UDP | the underlay (`wg-flock`) only | Geneve (`[mesh] dstport`). |
| 16514 | TCP | the underlay and the bridge | libvirt TLS. The leader reaches each box's libvirtd here. |
| 67 | UDP | the bridge only | The DHCP responder. |
| 23000-23999 | TCP | the storage bridge only | ABE NVMe/TCP exports, when `storage_cidr` is set. |
| 2 (or the `abe` URL's port) | TCP | the storage bridge only | ABE's API, when `storage_cidr` is set. |
| 23000-23999 (`abe_port_min`..`abe_port_max`) and the `abe` URL's port | TCP | the underlay network, on `wg-flock`, to the `abe` URL's address only | ABE's exports and API for the other boxes, when this box's `[[hosts]]` `abe` URL is an underlay address (`10.22.BOX.1`). |
| 49152-49215 | TCP | other hosts | libvirt's live-migration data. Not opened by bootstrap. |

ABE's ports on the underlay follow the box's own `abe` URL: bootstrap
opens them when that URL's address is on the underlay (see
[abe-backed disks](../storage/abe.md#set-up-abe-on-a-host)). abe's default
listen address, `10.222.222.0:2`, is on the box's loopback (abe adds it
to `lo`) and serves only the box itself, so no rule opens it; other boxes
use the address in the host's `abe` URL.

## Interfaces and addresses

| Name | What |
|---|---|
| `virbr-xdebbie` | The overlay bridge (libvirt network `xdebbie`). Box N is `10.23.N.1/16`, MAC `52:54:00:23:NN:fe`. |
| `wg-flock` | The WireGuard underlay. Box N is `10.22.N.1/16`. |
| `gnv-bN` | Geneve tunnel to box N, a port of the overlay bridge. |
| `virbr-abe` | Optional storage bridge (libvirt network `abe`). Box N is `10.24.N.1`. |

| Network | Default | What |
|---|---|---|
| Underlay | `10.22.0.0/16` | WireGuard between boxes and xdj clients. |
| Overlay | `10.23.0.0/16` | VMs. Box N owns `10.23.N.0/24`: bridge `.1`, VMs `.2`-`.254`. |
| Storage | none (`10.24.0.0/16` in examples) | Optional storage bridge. |

## nftables tables

| Table | What |
|---|---|
| `inet xdebbie_mesh` | Drops Geneve arriving on any interface but the underlay. |
| `ip xdebbie_host` | Masquerades this box's VM /24, forwards VM DNS to `upstream_dns`, and drops new flows into the bridge from other interfaces. |

## The package

One package, `xdebbied`, built with cargo-deb from
`[package.metadata.deb]` in `crates/xdebbied/Cargo.toml` and published for
each tagged release to <https://apt.xdebbie.org> (suite `stable`,
component `main`, amd64). The version is the workspace's.

```bash
scripts/build-deb.sh        # build the release binaries and the .deb
scripts/verify-package.sh   # control fields, maintainer scripts, files
```

| Path | What |
|---|---|
| `/usr/bin/xdebbied`, `/usr/bin/xdctl` | the daemon and the CLI |
| `/usr/lib/systemd/system/xdebbied.service` | the unit |
| `/etc/modules-load.d/xdebbie-mesh.conf` | loads `geneve` and `wireguard` at boot (conffile) |
| `/etc/apparmor.d/local/wg` | lets `wg` read `/var/lib/xdebbie/wg.key` (conffile) |
| `/etc/apparmor.d/abstractions/libvirt-qemu.d/xdebbie` | lets qemu open seed ISOs, LVM thin LVs and ABE namespaces (conffile) |
| `/usr/share/doc/xdebbied/` | `README.md`, `BOOTSTRAP.md` (from `docs/compute/boxes.md`), `mesh.md` (`docs/network/mesh.md`), `network.md` (`docs/network/addresses-and-dhcp.md`), `troubleshooting.md`, `configuration.md` (both from `docs/reference/`), `copyright` |

Depends: libvirt-daemon-system, libvirt-clients, qemu-kvm, qemu-utils,
cloud-image-utils, lvm2, thin-provisioning-tools, iproute2, nftables,
wireguard-tools, ufw, systemd. The maintainer scripts are described in
[Boxes](../compute/boxes.md#the-package).

The shipped docs are flat files, so links between them do not resolve
there. When a shipped page moves, update `assets` in
`crates/xdebbied/Cargo.toml` and the list in `scripts/verify-package.sh`
together.
