# zoneleader

The one leader for a mesh's DNS zones. CoreDNS answers every query, as a
`secondary` of each zone; zoneleader only decides what the zones hold.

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
  zoneleader serve DECLARED.json SAID_DIR
```

It reads `SAID_DIR` again every 5 seconds. It answers two questions only:

- **A zone's SOA**, over UDP or TCP, to anyone.
- **The whole zone** (AXFR), over TCP, only to an address in
  `ZONELEADER_SECONDARIES`.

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

## Next stages

1. Read xdebbied's API directly, with a token that opens only the routes it
   needs.
2. Accept DNS-01 challenge TXT records by RFC 2136 update, signed with TSIG,
   only for names already in a zone.
3. Keep the records in Postgres, so replicas share them.
