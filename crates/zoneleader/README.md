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

## Stage 1 (now): build and compare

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

## Next stages

1. Serve zone transfers (SOA, AXFR) to CoreDNS secondaries, and NOTIFY them
   when a zone changes.
2. Accept DNS-01 challenge TXT records by RFC 2136 update, signed with TSIG,
   only for names already in a zone.
3. Keep the records in Postgres, so replicas share them.
