# Fenced volumes

What a box does when abe will not let it have a volume, and which NVMe
controllers it drops by itself.

abe fences each volume's port to one address and gives each volume one
holder at a time ([abe-backed disks](abe.md#tls-and-the-port-fence)). A box
that is not the holder must not use the volume, must not fight for it, and
must not sit in a reconnect loop that nobody hears about. xdebbied 0.25
does four things about that.

## Claim before connect

With abe 0.10.0 or later (`GET /version` lists `claim`), every
`nvme connect` xdebbied makes for a VM disk or a volume comes after the
volume's claim:

1. `GET /claim/ID` reads the claim: its epoch, holder, VM and client.
2. If another box holds it, xdebbied does not connect and does not start
   the VM. It logs the refusal at error level and backs off (below).
3. Otherwise `POST /claim/ID` with `{"holder": THIS_BOX, "vm": VM_UUID,
   "expect_epoch": EPOCH, "hostnqn": HOST_NQN}` takes it. The holder is the
   box's hostname; the host NQN comes from `/etc/nvme/hostnqn` (left out if
   the file is missing), so nvmet admits only this host. The reply says
   where the volume is exported, so the record follows a moved port.
4. A 409 that names this box means an earlier claim of ours landed; one
   that names anyone else is a refusal.

A claim that nobody holds (epoch 0, or an older xdebbied's `GET /id`, which
leaves the holder empty) is taken. Against an abe without claims xdebbied
asks `GET /id/ID` as before.

## Back off, then give up

A failed claim or connect is not retried on the next reconcile pass. The
pause starts at `nvme_retry_first_secs` (1) and doubles, with 20% jitter, up
to `nvme_retry_max_secs` (300): 1, 2, 4 ... 256, then 300 seconds.

What happens at the cap depends on the failure:

| Failure | What it means | At the cap |
|---|---|---|
| `claim refused` | another box holds the claim (or took it from under us) | given up |
| `fenced off` | `nvme connect` was reset (`-111`): the port admits another address | given up |
| `lost to another holder` | a controller here stopped being live because abe gave the volume to another box; disconnected | given up |
| `split brain` | the same, while a VM here still has the volume open | given up at once |
| `stuck reconnecting` | a controller in use is not live (or gone while its VM runs), and the claim is still ours: abe is away | keeps reporting |
| `abe unreachable` | abe did not answer, or answered an error that is not a refusal | keeps retrying at the cap |

With the defaults a refusal is given up after ten tries, about eight and a
half minutes after the first.

A volume that is **given up** is never tried again by itself: not on the
next pass, and not after `xdebbied` restarts, because the ledger lives in
`fenced.json` beside `state_file`. The VM it belongs to does not start;
its message says why. It stays that way until people approve a retry.

## Approving a retry

A retry needs **two different admins, or one owner**. A dashboard holding
the settings token can collect the approvals (the first admin's click is
recorded, the second admin's or an owner's sends the retry). By hand:

```bash
sudo sed 's/^/Authorization: Bearer /' /etc/xdebbie/token |
  curl --cacert /etc/xdebbie/api-ca.pem -H @- \
     -H 'Content-Type: application/json' -X POST https://BOX:23443/v1/fenced/retry \
     -d '{"box": "BOX_NAME", "agent": "AGENT_URL", "id": "VOLUME_ID", "admins": ["ADMIN_ONE", "ADMIN_TWO"]}'
```

`box` and `agent` are as `GET /v1/fenced` lists them (`agent` is empty for
the box you ask). `{"owner": "OWNER"}` stands in for two admins. One admin
alone, or the same one twice, is a `403`. xdebbied cannot check who the
names are: whoever holds the token vouches for them, and the log says who
approved (`retry of volume ID approved by admins A and B`).

An approved retry starts the backoff over and tries at once, and **it may
take the claim from the box that holds it**: abe cuts that box off first,
and finishes its in-flight writes, before letting this one in. That is what
the approval is for: a person has made sure the other box is not using the
volume (it is down, or its copy of the VM is gone). If the retry fails
again and reaches the cap, it is given up again and needs a new approval.

## The NVMe watch

Every box, leader or not, looks at its own NVMe controllers at start and
then every `nvme_watch_secs` (30). It considers only NVMe/TCP controllers to
a port from `abe_port_min` to `abe_port_max` (23000-23999) whose subsystem
NQN is a volume id: never a local PCIe disk, never anything else.

A controller is **in use** if a VM or volume on this box names it (the
store, or any domain libvirt has here, running or not), if a process has
one of its namespaces open (QEMU, `qemu-img`, a mount), or if something sits
on top of it (`/sys/block/DEV/holders`).

- **Orphans.** A controller nothing uses is disconnected
  (`nvme disconnect -d nvmeN`) once it has been unused for
  `nvme_orphan_grace_secs` (120), and not if this daemon claimed or
  connected it within that time. The log says `nvme watch: disconnecting`.
- **Stuck.** A controller in use that has not been `live` for
  `nvme_stuck_secs` (120) has its claim read. Another holder and nothing has
  it open: disconnected, `lost to another holder`. Another holder and a VM
  here has it open: a **split brain**. xdebbied does not fight for it: it
  pauses the VMs that use it (`virsh suspend`, never destroy), gives the
  volume up and logs at error level. After an approved retry it takes the
  claim back, waits for the controller to be live and resumes them. Still
  our claim: `stuck reconnecting`, reported until it is live again.
- **Lost.** A running domain whose disk has no controller at all (the
  kernel gave it up) is reported as `stuck reconnecting`.

`nvme_watch_secs = 0` turns the watch off.

## The kernel's own reconnects

`nvme connect` runs with `--ctrl-loss-tmo nvme_ctrl_loss_tmo_secs` (600)
and `--reconnect-delay nvme_reconnect_delay_secs` (10): a lost exporter is
retried every 10 seconds for 10 minutes, then the kernel deletes the
controller and the guest gets I/O errors. Before 0.25 it was `-1`, for
ever, which is how one box kept 37 controllers to another box's volumes
reconnecting for hours. `-1` still means for ever. A controller connected
before the change keeps the values it was connected with until it is
connected again.

## Where it shows

- **The log**, at error level, one line per refusal and one when a volume
  is given up: `journalctl -u xdebbied -p err`.
- **`GET /v1/fenced`** (box-local; the cluster token, a cluster
  certificate, or the settings token): every box's entries, gathered by the
  box you ask from the agents in its store. See the
  [REST API](../reference/api.md#fenced-volumes).
- **A dashboard** with the settings token: it can show each entry as an
  error, and send the retry once two admins or an owner approve.

## Settings

| Key | Default | Meaning |
|---|---|---|
| `nvme_ctrl_loss_tmo_secs` | `600` | `--ctrl-loss-tmo`; `-1` for ever |
| `nvme_reconnect_delay_secs` | `10` | `--reconnect-delay` |
| `nvme_retry_first_secs` | `1` | first pause after a failed claim or connect |
| `nvme_retry_max_secs` | `300` | the cap; a refusal is given up there |
| `nvme_watch_secs` | `30` | seconds between watch passes; `0` off |
| `nvme_orphan_grace_secs` | `120` | unused this long: disconnected |
| `nvme_stuck_secs` | `120` | in use and not live this long: its claim is read |
| `abe_port_min`, `abe_port_max` | `23000`, `23999` | abe's `ABE_PORT_MIN`/`ABE_PORT_MAX` |

All of them are in the [configuration file](../reference/configuration.md).
