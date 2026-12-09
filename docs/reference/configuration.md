# Configuration file: xdebbied.toml

Every key `xdebbied` reads from `/etc/xdebbie/xdebbied.toml`, with its type,
default and meaning.

The file is TOML. `xdebbied bootstrap` writes it on the first start. It
names every key on this page, grouped as here (identity and API, cluster,
storage, tools, then `[network]`, `[mesh]`, `[clients]` and `[[hosts]]`),
each group opening with what it is for and a link to its page. A key it
does not set is a commented-out line showing the default, or an example
value for a key that is unset by default. [A full example](#a-full-example)
is a real box's file. Set another path with `xdebbied -c PATH` or the
`XDEBBIED_CONFIG` environment variable.

Rules that apply to the whole file:

- **Unknown keys are errors.** Every table rejects keys it does not know, so
  a typo stops the daemon. It exits with status 78 and `systemctl status
  xdebbied` names the key.
- **Defaults below are the daemon's.** Where bootstrap writes a different
  value, the "Bootstrap writes" column says so.
- **The API's files win by default.** Three files beside `state_file`
  take precedence over this one once they exist: `settings.json` (from
  `PUT /v1/settings`) for `enable_discovery` and `[network] mesh_routed`,
  `mesh.json` (from `PUT /v1/mesh`) for the whole `[mesh]` table, and
  `client-config.json` (from `PUT /v1/client-config`) for `[clients]`.
  `api_overrides_configfile = false` makes this file win instead. The
  start logs every value they disagree on, and `xdctl config sources`
  lists them: [Where settings come from](settings-sources.md).
- **`bootstrap --force` keeps your settings.** It regenerates the file and
  carries over `advertise_url`, the three one-endpoint token files,
  `tls_cert`, `tls_key`, `ca_url`, `enable_discovery`, `multicast_addr`,
  `discovery_accept_unsigned`, `policy`, `reconcile_interval_secs`,
  `host_stale_secs`, `abe_sign_timeout_secs`, `max_vms_per_box`, `api_overrides_configfile`, `volume_group`,
  `thin_pool` and the `[network]`, `[mesh]`, `[clients]` and `[[hosts]]`
  tables. Each kept value goes on its own line in its own section, under
  that section's comments. A kept value that differs from the new file's
  default gets one line above it: `# kept from the previous file (default:
  X)`. A key a kept table does not set stays commented out. `[mesh] box` is
  the cluster's, and `ca_url` is the new one when you join again. The other
  top-level keys come from the new template: `listen`, `state_file`,
  `token_file`, `ca_file`, `ca_key`, `peer_ca_dir`, the tools, and the
  `nvme_*` and `abe_port_*` keys. `bootstrap` logs a warning, `not carried
  over from the previous config`, for each one whose old value differed;
  set it again by hand from the backup. The old file is kept as
  `xdebbied.toml.bak-TIMESTAMP`.

## Top-level keys

| Key | Type | Default | Bootstrap writes | Description |
|---|---|---|---|---|
| `listen` | address:port | the default-route interface's address, port 23443 (`127.0.0.1:23443` if there is no default route) | `"0.0.0.0:23443"` | Where the API listens. `0.0.0.0` listens on every address. |
| `advertise_url` | URL | scheme plus `listen`, with `0.0.0.0` replaced by the default-route address | `"https://FQDN:23443"` | The URL other boxes and `xdctl` use to reach this box. Announced in discovery and `GET /v1/leader`. |
| `state_file` | path | `/var/lib/xdebbie/state.json` | same | Hosts, VMs and volumes. Its directory also holds `mesh.json`, `settings.json`, `enroll.json`, `wg.key` and the other runtime files. |
| `token_file` | path | unset: no authentication (lab use only) | `/etc/xdebbie/token` | The cluster's API bearer token. |
| `settings_token_file` | path | unset | commented-out example | A second token that opens `/v1/settings` and nothing else. |
| `enroll_token_file` | path | unset | commented-out example | A token that lists, approves and denies **xdj client** enrolments and nothing else. |
| `boxes_token_file` | path | unset | commented-out example | A token that lists, approves and denies the enrolments of **boxes** and nothing else. Keep it safe: an approved box gets the cluster token. |
| `schedule_token_file` | path | unset | commented-out example | A token that opens the placement dry run, `POST /v1/schedule`, and nothing else. |
| `volumes_token_file` | path | unset | commented-out example | A token that opens the volume API (`/v1/volumes...`) and `GET /v1/qos` and nothing else: what a CSI driver such as abe-csi needs ([Security](../compute/security.md#a-volumes-token-for-a-csi-driver)). |
| `dns_token_file` | path | unset | commented-out example | A token that opens `GET /v1/dns` and nothing else: names and addresses for a DNS zone leader, without VMs' user data or keys ([Security](../compute/security.md#a-dns-token-for-a-zone-leader)). |
| `tls_cert` | path | unset | `/etc/xdebbie/api-cert.pem` | PEM certificate chain. With `tls_key`, the API serves HTTPS. Without both, plain HTTP. |
| `tls_key` | path | unset | `/etc/xdebbie/api-key.pem` | PEM private key for `tls_cert`. |
| `ca_file` | path | `/etc/xdebbie/api-ca.pem` | commented out | The cluster CA. Trusted when this box calls another one, and exported as `XDEBBIE_CA`. |
| `peer_ca_dir` | path | `/etc/xdebbie/peers` | commented out | Extra CA certificates (`*.pem`) to trust. Rarely needed. |
| `ca_key` | path | `/etc/xdebbie/api-ca-key.pem` | commented out | The cluster CA's private key. Exists only on the first box; it signs enrolments. |
| `ca_url` | URL | unset | set by `bootstrap --join` | API of the box that holds the CA key. Enrolment calls that arrive here are forwarded there. |
| `[ca_openbao]` | table | unset | — | Sign with the CA key held in OpenBao's Transit engine instead of `ca_key`: `url` (https; http only to loopback), `tls_ca_file`, `key` (`xdebbie-ca`), `mount` (`transit`), `approle_mount` (`approle`), `role_id_file`, `secret_id_file` (`/etc/xdebbie/openbao-role-id`, `openbao-secret-id`). [Security](../compute/security.md#the-ca-key-in-openbao). |
| `[frontdoor]` | table | unset | — | The front door: `interface` (required), `vrid` (23), `address` (`dhcp` or `A.B.C.D/NN`), `hostname` (`aviary`), `fqdn`, `priority` (100), `advert_secs` (1), `unicast_peers` (`[]`), and the paths of keepalived's file, its scripts and state. [The front door](../network/frontdoor.md). |
| `policy` | `"spread"` or `"pack"` | `"spread"` | `"spread"` | Placement policy. `spread` prefers the emptiest host; `pack` the fullest. |
| `reconcile_interval_secs` | integer | `5` | commented out | Seconds between reconcile passes on the leader. |
| `host_stale_secs` | integer | `60` | commented out | A host not reached for this long is unhealthy and gets no new VMs. |
| `abe_sign_timeout_secs` | integer | `3` | commented out | How long a box that does not lead waits for the leader to sign an abe request before sending it unsigned ([Leader-signed requests](../storage/abe.md#leader-signed-requests)). Every abe call on a follower waits on it. |
| `max_vms_per_box` | integer | `250` | commented out | Hard cap on VMs per box: placement and migration refuse a box that runs this many (`vm cap per box`). Must fit `[network] box_share_prefix` (250 fits a /24). |
| `virsh` | string | `"virsh"` | commented out | The `virsh` binary. |
| `nvme` | string | `"nvme"` | commented out | The `nvme` binary, for ABE disks. |
| `qemu_img` | string | `"qemu-img"` | commented out | The `qemu-img` binary, for ABE disks. |
| `nvme_sys` | string | `"/sys/class/nvme"` | commented out | sysfs directory listing NVMe controllers. |
| `seed_command` | array of strings | `["cloud-localds", "--network-config={net}", "--vendor-data={vendor}", "{out}", "{user}", "{meta}"]` | commented out | Builds the NoCloud seed ISO. `{out}`, `{user}`, `{meta}`, `{net}` and `{vendor}` are replaced with file paths. |
| `enable_discovery` | boolean | `false` | `false` | Multicast discovery and leader election. See [Discovery](../network/discovery.md) and [The leader](../compute/leader.md). `PUT /v1/settings` changes it at runtime. Off, every box leads alone. On, a box that stops hearing the leader leads alone within about 15 seconds; it then drives only hosts it reaches itself and places no VM without a majority ([Partitions](../compute/leader.md#partitions)). |
| `api_overrides_configfile` | boolean | `true` | commented out | `true`: what the API saved (`settings.json`, `mesh.json`, `client-config.json`) beats this file at start. `false`: this file wins at start, and an API change lasts until the next start. See [Where settings come from](settings-sources.md). |
| `multicast_addr` | address:port | `"239.0.0.42:23442"` | commented out | Discovery group and port. |
| `discovery_accept_unsigned` | boolean | `false` | commented out | Also hear unsigned discovery messages. Set it only while a rolling upgrade still has daemons older than signed discovery. |
| `volume_group` | string | unset | commented-out example | LVM volume group for VM disks. Unset: qcow2 files in the libvirt pool. Set it together with `thin_pool` ([Local disks](../storage/local.md)). |
| `thin_pool` | string | unset | commented-out example | Thin pool inside `volume_group`. |
| `nvme_ctrl_loss_tmo_secs` | integer | `600` | commented out | `nvme connect --ctrl-loss-tmo`: how long the kernel keeps reconnecting a lost abe controller before it deletes it. `-1` is for ever (the behaviour before 0.25). See [Fenced volumes](../storage/fenced-volumes.md). |
| `nvme_reconnect_delay_secs` | integer | `10` | commented out | `nvme connect --reconnect-delay`: seconds between those reconnects. |
| `nvme_retry_first_secs` | integer | `1` | commented out | First pause after a failed claim or connect; it doubles, with 20% jitter, up to `nvme_retry_max_secs`. |
| `nvme_retry_max_secs` | integer | `300` | commented out | The cap. A refusal (claim held by another box, port fenced off, controller lost to another holder) is given up there, until two admins or an owner approve a retry. |
| `nvme_watch_secs` | integer | `30` | commented out | Seconds between passes of the NVMe watch (orphans, lost and stuck controllers); `0` turns it off. |
| `nvme_orphan_grace_secs` | integer | `120` | commented out | A controller to an abe port that nothing on this box uses is disconnected after this long. |
| `nvme_stuck_secs` | integer | `120` | commented out | A controller in use that has not been live this long has its claim read. |
| `abe_port_min` | integer | `23000` | commented out | Lowest abe port (abe's `ABE_PORT_MIN`): only NVMe/TCP controllers to `abe_port_min`-`abe_port_max` are ever watched or disconnected. |
| `abe_port_max` | integer | `23999` | commented out | Highest abe port (`ABE_PORT_MAX`). |

`policy = "binpack"` is not valid; the value is `"pack"`. (Releases up to
0.21.0 write a comment that says `"binpack"`.)

## `[network]`

Overlay addressing and the built-in DHCP responder. Without this table, VMs
get no address from xdebbied and another DHCP server must serve the bridge.
See [Addresses and DHCP](../network/addresses-and-dhcp.md).

| Key | Type | Default | Description |
|---|---|---|---|
| `cidr` | CIDR | required | The overlay subnet, the same on every box. Bootstrap uses `--subnet` (default `10.23.0.0/16`). |
| `gateway` | IPv4 | first host of `cidr` | Router (option 3) handed to VMs. Bootstrap writes this box's bridge, `10.23.BOX.1`. |
| `dns` | array of IPv4 | `[gateway]` | Resolvers (option 6) handed to VMs. |
| `pool_start` | IPv4 | network address + 16 | First address the allocator hands out. Bootstrap writes `10.23.BOX.2`. |
| `pool_end` | IPv4 | last host of `cidr` | Last address the allocator hands out. Bootstrap writes `10.23.BOX.254`. |
| `reserved` | array of IPv4 | `[]` | Never allocate these. |
| `reserve_from_dns` | array of `{ zone, server }` | `[]` | Zones whose A records inside `cidr` are reserved too. `server` is an IP address (optionally `IP:PORT`) that allows zone transfers. Refreshed every minute. |
| `upstream_dns` | array of IPv4 | `[]` | Where VM DNS queries to the gateway are forwarded (DNAT to the first entry). Bootstrap writes the first box's resolver; joining boxes copy it. Empty: VMs have no DNS. |
| `mesh_routed` | boolean | `false` | Let routed mesh peers (xdj without Geneve) open connections to this box's VMs. `PUT /v1/settings` changes it at runtime. |
| `storage_cidr` | CIDR | unset | The storage network for `[[hosts]] storage_bridge`, for example `10.24.0.0/16`. Same prefix length as `cidr`. Storage addressing waits for a blackhole route over it in the kernel ([the storage gate](../network/routes-and-firewall.md#the-storage-gate)). |
| `box_share_prefix` | integer | `24` | Size of each box's address share, the same block in `cidr` and `storage_cidr`, stacked by the leader (`specs/abe-storage-addr.md`). Between `cidr`'s prefix and 30. |
| `dhcp` | boolean | `true` | Run the DHCP responder. `false` allocates addresses only. |
| `bridge` | string | the mesh bridge, else the first host's bridge | Bridge the responder listens on. |
| `lease_secs` | integer | `86400` | Lease time offered, at least 60. Renewals are no-ops, so long is fine. |
| `domain` | string | unset | Domain name (option 15), 1-253 characters. |
| `ntp` | array of IPv4 | `[]` | NTP servers (option 42), offered when not empty. |
| `leader_only` | boolean | `false` | Answer DHCP only while this box is the elected leader. |

## `[mesh]`

The Geneve overlay between boxes. On by default: a config with no `[mesh]`
table behaves as if it had one with these defaults, with `bridge` taken from
the first `[[hosts]]` entry. See [The mesh](../network/mesh.md).

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | boolean | `true` | `false` turns the mesh off. |
| `box` | integer 0-253 | `0` | This box's id, unique in the cluster. Assigned by the CA box at enrolment. |
| `bridge` | string | the first `[[hosts]]` bridge, else `br-int` | Overlay bridge the tunnels join. |
| `vni` | integer | `23` | Geneve VNI, the same on every box. |
| `dstport` | integer | `6081` | Geneve UDP port. |
| `underlay` | string | `"wg-flock"` | Interface peers are reached through. |
| `allow_plain_underlay` | boolean | `false` | `true`: you provide the underlay and xdebbied does not manage WireGuard. |
| `mtu` | `"auto"` or integer | `"auto"` | Overlay MTU. `auto` is the underlay MTU minus 50. A fixed value must be at least 1280. |
| `fdb` | `"derived"` or `"learn"` | `"derived"` | `derived` installs static FDB entries from the MAC scheme; `learn` lets the bridge learn. |
| `firewall` | boolean | `true` | Install the `inet xdebbie_mesh` nftables table that drops Geneve arriving on any interface but the underlay. |
| `fence` | `"off"`, `"log"` or `"drop"` | `"log"` | The [MAC fence](../network/mesh.md#the-mac-fence). Not `off`: frames from a tunnel carrying the MAC of a VM that runs here, or another box's bridge MAC, are dropped. `log` logs frames from local VMs with a MAC that is not one of this box's VMs; `drop` also drops them. |
| `probe_interval_ms` | integer | `1000` | Peer probe interval. |
| `probe_timeout_ms` | integer | `800` | Upper bound on a probe's wait. |
| `probe_down_after` | integer | `3` | Failed probes before a peer is `Down`. |
| `probe_up_after` | integer | `3` | Good probes before a peer is `Up`. |
| `blackholes` | array of CIDRs | `["10.22.0.0/16", "10.23.0.0/16", "10.24.0.0/16"]` | Networks to blackhole at metric 4294967295, so traffic to them is dropped when their link goes away. `[]` turns it off. IPv4, no host bits set, prefix 1-32. See [Blackhole routes](../network/routes-and-firewall.md#blackhole-routes-for-the-mesh-networks). |

### `[mesh.wireguard]`

The managed WireGuard underlay. Used whenever `allow_plain_underlay` is
false, with these defaults if the table is absent.

| Key | Type | Default | Description |
|---|---|---|---|
| `listen_port` | integer | `51820` | WireGuard UDP port. |
| `address` | IPv4 | `10.22.BOX.1` | This box's underlay address. |
| `prefix` | integer | `16` | Prefix length of `address`. |
| `mtu` | integer | `1420` | MTU of the WireGuard link. |
| `keepalive` | integer | `25` | Persistent keepalive, seconds. `0` turns it off. |

### `[[mesh.peers]]`

One entry per other box.

| Key | Type | Default | Description |
|---|---|---|---|
| `box` | integer 0-253 | required | The peer's box id. |
| `pubkey` | string | required with managed WireGuard | The peer's WireGuard public key (`xdctl mesh wg` on that box). |
| `endpoint` | `HOST:PORT` | unset | Where to reach the peer's WireGuard. Omit for a peer behind NAT; it connects to you. |
| `remote` | IPv4 | `10.22.BOX.1` with managed WireGuard | The peer's underlay address. Required with `allow_plain_underlay`. |
| `probe` | IPv4 | `10.23.BOX.1` (`derived`), `remote` (`learn`) | Address probed to decide `Up` or `Down`. |

### `[[mesh.clients]]`

xdj clients: WireGuard-only peers. Needs the managed WireGuard underlay.

| Key | Type | Default | Description |
|---|---|---|---|
| `box` | integer 1-254 | required | The client's number, unique across this box, its peers and clients. |
| `pubkey` | string | required | The client's WireGuard public key (44 characters). |
| `name` | string | unset | A label: letters, digits, `.`, `_`, `-`; not all digits; unique. |
| `endpoint` | `HOST:PORT` | unset | Usually omitted: clients connect to the hub. |

## `[clients]`

What this box tells its xdj clients. Served publicly at
`GET /v1/client-config`, so put nothing secret here.

| Key | Type | Default | Description |
|---|---|---|---|
| `search` | array of strings | `[]` | DNS search domains, in order of preference. |
| `welcome` | string | `""` | A banner xdj prints once connected. Printable text, at most 4 KiB. |
| `dns` | array of tables | `[]` | `[[clients.dns]]` entries, below. |

### `[[clients.dns]]`

| Key | Type | Default | Description |
|---|---|---|---|
| `zone` | string | required | A DNS zone, for example `mesh.example.org`. |
| `server` | IP address | required | The resolver for names in `zone`. IPv4 or IPv6. |

## `[[hosts]]`

Hypervisors to register at startup. Bootstrap writes one entry for this
box. Each key also accepts its camelCase spelling (`failureDomain`), which
is how the API spells it.

| Key | Type | Default | Bootstrap writes | Description |
|---|---|---|---|---|
| `name` | string | required | the hostname | Unique host name. |
| `uri` | string | required | `qemu:///system` | libvirt connection URI. |
| `failure_domain` | string | `"default"` | `"default"` | Rack, PDU or room. Cluster API spreads control planes across these, and `--failure-domain` keeps a VM in one. Give each box its own unless two share power or a switch. |
| `control_plane_eligible` | boolean | `true` | `true` | May run control-plane VMs. |
| `labels` | table of strings | `{}` | commented-out example | Matched by a VM's `placement.requiredLabels`. |
| `storage_pool` | string | `"default"` | `"xdebbie"` | libvirt storage pool for VM disks and seeds. |
| `bridge` | string | `"br0"` | `"virbr-xdebbie"` | Bridge VMs attach to. |
| `storage_bridge` | string | unset | commented-out example | Second, isolated bridge for storage traffic (`virbr-abe`). Needs `[network] storage_cidr`. |
| `cpu_overcommit` | float | `1.0` | `1.0` | vCPUs per physical CPU thread (no overcommit; before 0.26 the default was 4.0 and bootstrap wrote 2.0). |
| `mem_overcommit` | float | `1.0` | `1.0` | Memory overcommit ratio. Keep it at `1.0`: above it, VMs can be promised more memory than the box has, and when they use it the kernel's OOM killer kills whole VMs (xdebbie issue #64). |
| `reserved_cpus` | integer | `2` | `2` | CPUs held back for the host. |
| `reserved_memory_mib` | integer | `4096` | the larger of 2048 and 15% of the box's memory, rounded up to 256 (2560 on 16 GiB, 9984 on 64 GiB) | Memory held back for the host's kernel, libvirt, xdebbied, abe and page cache, MiB. Raise it if the box runs anything else. |
| `abe` | URL | unset | commented-out example | This host's ABE API, for example `https://10.22.0.1:2`. Needed for `storage = abe` VMs. |
| `abe_overcommit` | float | `1.0` | commented out | Thin pools: promised bytes may reach pool size times this. |
| `abe_max_data_percent` | float | `85.0` | commented out | Refuse new ABE volumes at or above this pool data fill. |
| `abe_max_metadata_percent` | float | `80.0` | commented out | The same for thin metadata. |
| `cordoned` | boolean | `false` | commented out | No new VMs. Usually set with `xdctl host cordon`. |
| `agent` | URL | unset | not written | API URL of the xdebbied on that host. Set by that daemon when it registers; do not set it by hand. |
| `unusable` | string | unset | not written | Why no box may drive this record. Set by a follower's mirror on another box's record that says `qemu:///system` with no agent ([Which box may drive a host](../compute/leader.md#which-box-may-drive-a-host)); cleared when that box registers. Do not set it by hand. |

The daemon fills `capacity`, `last_seen` and `abe_capacity` itself. They
are accepted in the file but overwritten.

## A minimal file

What bootstrap writes for the first box, without comments and without the
commented-out lines:

```toml
listen = "0.0.0.0:23443"
advertise_url = "https://box0.example.org:23443"
state_file = "/var/lib/xdebbie/state.json"
token_file = "/etc/xdebbie/token"
tls_cert = "/etc/xdebbie/api-cert.pem"
tls_key = "/etc/xdebbie/api-key.pem"
enable_discovery = false
policy = "spread"

[network]
cidr = "10.23.0.0/16"
gateway = "10.23.0.1"
dns = ["10.23.0.1"]
upstream_dns = ["192.0.2.53"]
pool_start = "10.23.0.2"
pool_end = "10.23.0.254"
reserved = []

[mesh]
enabled = true
box = 0
bridge = "virbr-xdebbie"
vni = 23
dstport = 6081
underlay = "wg-flock"
allow_plain_underlay = false
mtu = "auto"
fdb = "derived"
firewall = true
fence = "log"

[mesh.wireguard]
listen_port = 51820
mtu = 1420
keepalive = 25

[[hosts]]
name = "box0"
uri = "qemu:///system"
failure_domain = "default"
control_plane_eligible = true
storage_pool = "xdebbie"
bridge = "virbr-xdebbie"
cpu_overcommit = 1.0
reserved_cpus = 2
mem_overcommit = 1.0
reserved_memory_mib = 9984
```

`reserved_memory_mib` depends on the box's memory (9984 is a 64 GiB box).

## A full example

[xdebbied.example.toml](xdebbied.example.toml) is a whole file, comments
and all, from a real box with the names and addresses replaced: box 5 of a
cluster, joined to `box0.example.org`, with abe disks, an LVM thin pool,
discovery on and a failure domain of its own. It is the generated layout
with that box's values laid in, as `bootstrap --force` would write it. A
test makes it from the template, so it cannot fall behind.

`tests/lint-config-doc.sh` checks that every key the daemon accepts appears
on this page.
