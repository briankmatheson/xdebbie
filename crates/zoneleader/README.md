# zoneleader

The one leader for a mesh's DNS zones. zoneleader decides what the zones
hold and takes signed updates for DNS-01 challenges (`serve`); every box
answers the queries from its own copy of the zones (`follow`, see
docs/network/dns.md). A CoreDNS `secondary` can copy the zones too.

## Rules

- **Everything goes in DNS.** A name is in a zone because xdebbied knows the
  box or VM, or because the site's declared list names it.
- **No wildcards.** Every name is one plain label. A wildcard is refused in
  the declared list, and a VM with such a name is left out of DNS.
- **PTRs come from A records**, so forward and reverse never disagree.

## What wins

- **A name:** a reserved address's name, then a service, then a box, then a
  VM. A VM named like a service is the real thing.
- **An address's PTR:** a service (first by name), then a reserved name, an
  apex name, a VM, then a box.

## Build and compare

```bash
zoneleader render DECLARED.json SAID_DIR OUT_DIR
```

- `SAID_DIR` holds xdebbied's answers: `vms.json`, `hosts.json`,
  `mesh.json` and `network.json` (`GET /v1/...`). A missing file counts as
  empty.
- `DECLARED.json` is the site's list. Its fields are described in
  `src/declared.rs`.
- `OUT_DIR` gets one `db.ZONE` file per zone, in the same layout as the
  CoreDNS sync it replaces. Compare the two with the SOA lines left out.

## Serve the zones to CoreDNS

```bash
ZONELEADER_LISTEN=0.0.0.0:53 ZONELEADER_SECONDARIES=192.0.2.53 \
ZONELEADER_XDEBBIE_TOKEN_FILE=/run/secrets/dns-token \
ZONELEADER_XDEBBIE_CA=/run/secrets/cluster-ca.pem \
  zoneleader serve DECLARED.json https://BOX:23443
```

The source is xdebbied's `GET /v1/dns`, read with the DNS token
(`dns_token_file` in `xdebbied.toml`; see docs/compute/security.md) and
trusting only the cluster CA. That route holds names and addresses only:
never a VM's user data. A folder in the `render` layout works as a source
too, for tests. It reads the source again every 5 seconds; if a read
fails, it keeps serving the zones as they were. It answers two questions only
(and takes updates, below):

- **A zone's SOA**, over UDP or TCP, to anyone.
- **The whole zone** (AXFR), over TCP, only to an address or network
  (`ADDR/BITS`, for pods) in `ZONELEADER_SECONDARIES`.

Everything else gets REFUSED: ordinary lookups are CoreDNS's job. When a
zone changes, its serial moves (to the time, or one more than before), and
every secondary gets a NOTIFY (`ZONELEADER_NOTIFY`, `ADDR:PORT` list;
default: each secondary on port 53). The SOA's refresh is 15 seconds, so a
lost notice costs little.

A CoreDNS secondary of the leader:

```text
mesh.example.org lan.example.org 23.10.in-addr.arpa {
    secondary {
        transfer from 192.0.2.1:53
    }
}
```

CoreDNS checks the SOA and transfers over TCP, and accepts a NOTIFY only
from an address in `transfer from`.

## DNS-01 challenges: signed updates

An ACME client proves it holds a name by putting a TXT record at
`_acme-challenge.NAME` (RFC 8555 8.4). zoneleader takes those records by
RFC 2136 update, over UDP or TCP, with these rules:

- **Signed.** Every update is signed with TSIG (RFC 8945), HMAC-SHA256, by a
  key in the folder `ZONELEADER_KEYS`: one file per key, named after the
  key, holding its secret in base64, at least 32 bytes (`openssl rand
  -base64 32`). A mounted Kubernetes Secret has this layout. Without the
  folder, every update is refused.
- **On time.** The signature's time must be within 300 seconds of the
  leader's. A copy of an update already done changes nothing.
- **Only challenges, only for published names.** The only records an update
  may touch are TXT records at `_acme-challenge.NAME`, where NAME has an A
  record in the same zone. A certificate is only for a name DNS publishes.
- **All or nothing.** It may add a value (class IN), remove one (class
  NONE) or remove every value at the name (class ANY). One change that
  breaks a rule refuses the whole update, as does any prerequisite.
- **Short-lived.** At most 8 values per name. A value nobody removes goes
  after an hour. The challenges are held in memory, so a restart forgets
  them, and the ACME client tries again.

The zone changes at once: its serial moves and the secondaries get a
NOTIFY. Each update is logged with its key and zone, never its values.

The replies follow RFC 8945: an unknown key gets BADKEY, a wrong MAC BADSIG
(both unsigned), and a time out of the window BADTIME. Every other reply is
signed, and the client checks it.

cert-manager's RFC 2136 solver works with it as it is:

```yaml
solvers:
  - dns01:
      rfc2136:
        nameserver: 192.0.2.1:53
        tsigKeyName: w10
        tsigAlgorithm: HMACSHA256
        tsigSecretSecretRef:
          name: zoneleader-tsig
          key: secret
```

Checked with cert-manager's own DNS library (miekg/dns v1.1.72, with the
same calls as cert-manager v1.21.3's `changeRecord`) and BIND's `nsupdate`,
through a CoreDNS 1.14.6 secondary.

## Other zones with fixed names

The declared list may add forward zones whose names do not come from
xdebbied, such as the zone of the apps behind a gateway:

```json
"zones": {"apps.example.org": {"@": "10.23.0.240", "wiki": "10.23.0.240",
                               "ssh.git": "10.23.0.242"}}
```

`@` is the zone's own name, and an owner may have several labels. Each
label is checked like any other name: no wildcard. These zones get no
PTRs, because their addresses are gateways that many names share. They
take challenges like the others.

## Several replicas: Postgres

With `PGHOST` set, the replicas share their state in Postgres (`src/pg.rs`):
each zone's serial, the challenges, and the updates already done. The
usual libpq variables say where (`PGHOST`, `PGPORT`, `PGUSER`, `PGPASSWORD`,
`PGDATABASE`), and `PGSSLROOTCERT` names the CA the server's certificate
must chain to: TLS is required, and the server's name is checked.

- A zone's serial moves in the same statement that stores its new content,
  so every replica gives a zone the same serial.
- A challenge taken by one replica is served by the others at their next
  read, within 5 seconds.
- If Postgres is down, the zones are served as they were and updates get
  SERVFAIL. The ACME client tries again, and the connection is made again
  when Postgres is back.

Without `PGHOST`, the state is in memory: run one replica only.

## In Kubernetes

The image is `registry.mesh.bmath.nyc/zoneleader:X.Y.Z`, built by Drone on
every release tag (`ci/zoneleader.Dockerfile`). It runs as nobody and
answers on port 10053 (`ZONELEADER_LISTEN`); a Service maps 53 to it.

- **Readiness:** `zoneleader check ZONE` asks the replica for the zone's SOA
  on its own port. A replica that has not built its zones is not ready.
- **Source addresses:** the transfer allowlist needs the secondaries' real
  addresses. On Cilium with L2 announcements, use `externalTrafficPolicy:
  Local` with one replica on every node (a DaemonSet): Cilium's docs (v1.20)
  call that policy incompatible with L2 announcements only because a node
  without a pod might take the address.
- **NOTIFY** leaves from the node's address, not the Service's, and a
  CoreDNS secondary takes a NOTIFY only from an address in its `transfer
  from`. So behind a load balancer the secondaries learn of changes at
  their next refresh (15 seconds).

## Next stages

1. Read the gateway's routes, so an app's name is in DNS as soon as its
   route is, without a declared list.
