# Migration

Take a host out of service, and move running VMs between hosts while they
run.

## What you need

For a live migration between two hosts:

- the same base image on both;
- the same storage pool name and bridge name on both;
- CPUs compatible with each other (VMs use `host-passthrough`);
- each host resolves the other's name and reaches it on libvirt's
  migration ports, TCP 49152-49215. Bootstrap's firewall does not open
  these: add a rule on the underlay if you migrate between boxes, for
  example
  `sudo ufw allow in on wg-flock proto tcp from 10.22.0.0/16 to any port 49152:49215 comment 'libvirt migration'`.

It does not work for VMs on LVM disks, between boxes: the destination's
disks are made from the source box, so they end up on the wrong one and the
migration fails.

## abe-backed VMs

A VM with `--storage abe` (and any volume attached to it) moves between
boxes in five steps, the same `xdctl vm migrate` and `xdctl host drain`:

1. **pause** it on the source (`virsh suspend`);
2. **sync**: flush every abe device it has, so what it wrote is on abe;
3. **move the VM**: save its memory (`virsh save --paused`; the domain
   stops and is undefined there) and stream it through the leader to the
   destination, into `moves/VM_ID.save` beside `state_file`;
4. **move the fences**: the source disconnects every abe disk and
   volume and gives its claim back (abe >= 0.13, `POST
   /claim/ID/release`), and hands the leader the epoch each one was
   released at; the destination claims each one at exactly that epoch
   (it never reads the claim first) and connects it, then defines the VM.
   If anyone claimed a volume in between, abe refuses the destination's
   claim and the VM goes back to the source;
5. **unpause**: the destination restores the saved memory paused, with
   its own seed image, and resumes it. The libvirt domain keeps the
   source's name (`w10-md-box0-...`): `virsh restore` takes no other. It
   takes the new host's name (`w10-md-box1-...`) the next time it starts.

The VM is paused from step 1 to step 5: about as long as saving, sending
and restoring its memory takes. Nothing needs both boxes connected to a
volume at once, so abe's fence never admits two. If the destination fails
at any step, it undoes what it did there and the source takes the VM back
from the copy of its memory it kept. Both boxes need abe >= 0.13 for the
claims to move without an approved takeover; with an older abe the
destination's claim is refused and the VM goes back.

## Drain a host

1. Drain it. It cordons the host, then plans a live migration for every
   running VM on it:

   ```bash
   xdctl host drain HOST
   ```

2. Watch the VMs leave:

   ```bash
   xdctl vm ls
   ```

3. Do your maintenance, then let VMs back on:

   ```bash
   xdctl host uncordon HOST
   ```

## Move one VM

```bash
xdctl vm migrate web1 --to box1.example.org
```

Leave out `--to` to let the scheduler pick. Only running VMs migrate (409
otherwise).

`--to` may name a box in another failure domain: the box you name wins
over the VM's failure domain (a CAPI machine's, set when it was made).
The scheduler, when it picks, keeps the VM in its domain.

## Remove a host for good

Drain it, then:

```bash
xdctl host rm HOST
```

`rm` is refused (409) while any VM is still on the host.

## What you should see

`drain` prints its plan: `moves` (VM to new host) and `stuck` (VMs it
cannot move, with the reason, such as a VM that is not running). Moving VMs
show `Migrating`, then `Running` on the new host. A migration that fails
leaves the VM `Running` where it was, with `migration failed: ...` in
`message`.

## How it works

xdebbied runs
`virsh migrate --live --persistent --undefinesource --copy-storage-inc`
from source to destination. Base images exist on every host, so only the
VM's overlay disk, data disk and seed travel: xdebbied creates them on the
destination first, and deletes them from the source after success.

Before it starts, the leader tells the destination's
[MAC fence](../network/mesh.md#vms-that-move) to expect the VM, and the
source that it is leaving, so the VM's frames pass on both boxes while
their stores catch up. Once the destination's store says the VM is its
own, frames carrying the VM's MAC from any other box are dropped there.

## Kubernetes nodes

For VMs that are Cluster API Machines, prefer `kubectl drain` on the node
and let Cluster API replace the Machine. That is the path you rely on when
a host dies, so it is worth using when it has not.

## If it goes wrong

- If a VM is `stuck` with `phase Stopped`, then it is not running: start
  it and drain again, or delete it.
- If the migration fails with a connection error, then TCP 49152-49215 is
  closed between the hosts, or they cannot resolve each other.
- If an abe-backed move says *claim refused*, then the source's abe is
  older than 0.13 (no release): the VM went back to the source.
- If it says *destination NAME did not open its MAC fence*, then the
  leader could not reach the destination's daemon; nothing was moved.

## Reference

[`xdctl host drain`, `xdctl vm migrate`](../reference/xdctl.md#hosts),
[`/v1/hosts/{name}/drain`, `/v1/vms/{uuid}/migrate`](../reference/api.md#hosts),
[Limits](../reference/limits.md).
