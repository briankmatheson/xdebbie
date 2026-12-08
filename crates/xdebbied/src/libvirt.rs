// SPDX-License-Identifier: GPL-3.0-or-later
//! libvirt driver. Talks to each host with `virsh -c qemu+ssh://...`, so the
//! only thing a host needs is libvirtd, QEMU/KVM, an SSH key for the xdebbie
//! user, a storage pool holding base images, and a bridge.

use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    path::Path,
    sync::Arc,
};

use anyhow::{Context, Result, anyhow, bail};
use tokio::process::Command;
use xdebbie_core::{
    AbeCapacity, Address, Attachment, Capacity, Disk, DiskRole, Host, Storage, Vm, Volume,
};

use crate::{abe, keyed_lock::KeyedLock, lvm::LvmManager};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DomState {
    Running,
    Off,
    Paused,
    Other,
}

/// Everything the reconciler needs from a hypervisor. A trait so tests can
/// drive the reconciler without real hosts.
pub trait Hypervisor: Send + Sync + 'static {
    fn inventory(&self, host: &Host) -> impl Future<Output = Result<Capacity>> + Send;
    /// What the host's ABE reports (`GET /utilization`), for capacity
    /// accounting; `Ok(None)` when the host has no ABE.
    fn abe_utilization(
        &self,
        host: &Host,
    ) -> impl Future<Output = Result<Option<AbeCapacity>>> + Send {
        let _ = host;
        async { Ok(None) }
    }
    /// ABE re-exports volumes at startup on the port they had, but moves
    /// one whose port was taken meanwhile. For every disk that is not
    /// connected here, ask its ABE where it is now and fix the record.
    /// Returns whether anything changed.
    fn refresh_endpoints(
        &self,
        host: &Host,
        disks: &mut Vec<Disk>,
    ) -> impl Future<Output = Result<bool>> + Send {
        let _ = (host, disks);
        async { Ok(false) }
    }
    /// Where a base image is on this box, and its format, for a box that
    /// lacks it.
    fn image_source(
        &self,
        host: &Host,
        image: &str,
    ) -> impl Future<Output = Result<(String, &'static str)>> + Send {
        let _ = host;
        let e = anyhow::anyhow!("no image {image} here");
        async { Err(e) }
    }
    fn state(&self, host: &Host, vm: &Vm) -> impl Future<Output = Result<Option<DomState>>> + Send;
    /// Allocate and attach the VM's network disks (`storage = abe`) before
    /// `provision`. Appends to `disks` as it goes, so the reconciler can
    /// persist partial progress and a retry never allocates twice.
    fn prepare_disks(
        &self,
        host: &Host,
        vm: &Vm,
        disks: &mut Vec<Disk>,
    ) -> impl Future<Output = Result<()>> + Send {
        let _ = (host, vm, disks);
        async { Ok(()) }
    }
    fn provision(&self, host: &Host, vm: &Vm) -> impl Future<Output = Result<()>> + Send;
    fn start(&self, host: &Host, vm: &Vm) -> impl Future<Output = Result<()>> + Send;
    fn shutdown(
        &self,
        host: &Host,
        vm: &Vm,
        force: bool,
    ) -> impl Future<Output = Result<()>> + Send;
    fn reboot(&self, host: &Host, vm: &Vm) -> impl Future<Output = Result<()>> + Send;
    fn destroy(&self, host: &Host, vm: &Vm) -> impl Future<Output = Result<()>> + Send;
    fn addresses(&self, host: &Host, vm: &Vm) -> impl Future<Output = Result<Vec<Address>>> + Send;
    /// Host-side tap device name → domain name for every running domain.
    /// Used by the mesh to name VMs whose NIC MTU is stale.
    fn tap_owners(
        &self,
        host: &Host,
    ) -> impl Future<Output = Result<HashMap<String, String>>> + Send;
    fn migrate(&self, src: &Host, dst: &Host, vm: &Vm) -> impl Future<Output = Result<()>> + Send;
    /// Make `vol` a virtio disk of `vm` (host-side NVMe connect + libvirt
    /// hot-plug). Idempotent: called every tick while the attachment is
    /// wanted, so a host reboot or a recreated domain heals itself.
    /// Returns the libvirt target (`vdc`, ...).
    /// Copy an attached volume to `vol.moving` while the VM uses it, one step
    /// a call. `None`: both disks are the same now, and stay so.
    fn copy_volume(
        &self,
        host: &Host,
        vm: &Vm,
        vol: &Volume,
        target: &str,
    ) -> impl Future<Output = Result<Option<String>>> + Send {
        let _ = (host, vm, vol, target);
        async { bail!("cannot move volumes here") }
    }
    fn attach_volume(
        &self,
        host: &Host,
        vm: &Vm,
        vol: &Volume,
    ) -> impl Future<Output = Result<String>> + Send {
        let _ = (host, vm, vol);
        async { Ok("vdc".to_string()) }
    }
    /// Unplug `vol` from the domain (which may already be gone) and drop
    /// the host-side NVMe connection.
    fn detach_volume(
        &self,
        host: &Host,
        vol: &Volume,
        att: &Attachment,
    ) -> impl Future<Output = Result<()>> + Send {
        let _ = (host, vol, att);
        async { Ok(()) }
    }
    /// The source half of moving an abe-backed VM to another box (the
    /// user's order, 2026-12-02: pause, sync, move the VM, move the fences,
    /// unpause): pause it, flush its abe devices, save its memory to
    /// `state` (the domain stops there), undefine it, then disconnect and
    /// release every abe disk of it and every volume in `vols`, so the
    /// destination can claim them. A failure before the save resumes it.
    /// Returns the hand-off: the epoch each volume was released at, for
    /// the destination to claim at exactly (see [`crate::fenced::Pins`]).
    fn move_out(
        &self,
        host: &Host,
        vm: &Vm,
        vols: &[Volume],
        state: &std::path::Path,
    ) -> impl Future<Output = Result<crate::fenced::Pins>> + Send {
        let _ = (host, vm, vols, state);
        async { bail!("this hypervisor cannot move abe-backed VMs between boxes") }
    }
    /// The destination half (and the source's way back): claim and connect
    /// the VM's abe disks and `vols` here, define it, restore `state`
    /// paused, then resume it. A failure before the restore undoes what it
    /// did here (domain undefined, disks disconnected and released). A
    /// volume in `pins` is claimed at exactly that epoch (the source's
    /// hand-off); the way back passes none.
    fn move_in(
        &self,
        host: &Host,
        vm: &Vm,
        vols: &[Volume],
        pins: &crate::fenced::Pins,
        state: &std::path::Path,
    ) -> impl Future<Output = Result<()>> + Send {
        let _ = (host, vm, vols, pins, state);
        async { bail!("this hypervisor cannot move abe-backed VMs between boxes") }
    }
    /// Move abe-backed `vm` from `src` to `dst` with its attached `vols`
    /// (move_out there, the saved memory carried over, move_in here; back
    /// on `src` if `dst` fails). Only the leader's dispatcher, which reaches
    /// both boxes, can.
    fn move_vm(
        &self,
        src: &Host,
        dst: &Host,
        vm: &Vm,
        vols: &[Volume],
    ) -> impl Future<Output = Result<()>> + Send {
        let _ = (src, dst, vm, vols);
        async { bail!("moving abe-backed VMs needs the dispatcher") }
    }
    /// After a move: what the source still keeps (its seed image, the
    /// state file). Best effort.
    fn move_done(
        &self,
        host: &Host,
        vm: &Vm,
        state: &std::path::Path,
    ) -> impl Future<Output = Result<()>> + Send {
        let _ = (host, vm, state);
        async { Ok(()) }
    }
}

/// Where a box keeps the saved memory of a VM moving out or in: beside its
/// state file, `moves/<vm id>.save`.
pub fn move_state_path(state_file: &std::path::Path, vm: &Vm) -> std::path::PathBuf {
    state_file
        .parent()
        .unwrap_or_else(|| std::path::Path::new("/var/lib/xdebbie"))
        .join("moves")
        .join(format!("{}.save", vm.id))
}

/// The saved domain XML made fit for `host`: the seed image at `seed_path`
/// (its pool's path on this box) in place of the source box's. Everything
/// else stays as saved, the name included: `virsh restore` refuses XML
/// whose name differs from the image's ("Target domain name ... does not
/// match source", 2026-12-02). The VM keeps its old host's name while it
/// runs and takes this host's at its next start (`rename_if_off`).
pub fn move_xml(saved: &str, seed_vol: &str, seed_path: Option<&str>) -> String {
    let mut out = String::with_capacity(saved.len());
    for line in saved.lines() {
        let t = line.trim_start();
        if let (Some(path), true) = (
            seed_path,
            t.starts_with("<source file=") && t.contains(&format!("/{seed_vol}")),
        ) {
            let indent = &line[..line.len() - t.len()];
            out.push_str(&format!("{indent}<source file='{path}'/>"));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

/// The domain name in a domain XML (the first `<name>` line).
pub fn xml_name(xml: &str) -> Option<String> {
    xml.lines().map(str::trim).find_map(|t| {
        t.strip_prefix("<name>")
            .and_then(|r| r.strip_suffix("</name>"))
            .map(str::to_string)
    })
}

#[derive(Clone)]
pub struct Virsh {
    pub bin: String,
    pub seed_command: Vec<String>,
    pub lvm: Option<LvmManager>,
    /// Geneve mesh view: MTU for NICs on the overlay bridge, if managed.
    pub overlay: Arc<crate::mesh::Overlay>,
    /// ABE API client and host-side NVMe ops for `storage = abe` VMs.
    pub abe: abe::Client,
    pub nvme: abe::Nvme,
    /// One base volume per `(abe url, image)` is filled at a time.
    pub base_locks: Arc<KeyedLock<(String, String)>>,
    /// `[network]`, for the storage NIC's address (`storage_cidr`).
    pub network: Option<crate::dhcp::NetworkConfig>,
    /// Claims, backoff and give-ups for abe volumes (crate::fenced).
    pub guard: Arc<crate::fenced::Guard>,
}

/// One block device of a domain on this box that is an abe volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomDisk {
    pub uri: String,
    pub domain: String,
    pub running: bool,
    pub id: String,
}

/// A VM's second NIC, on the host's storage bridge (`virbr-abe`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageNic {
    pub bridge: String,
    pub mac: String,
    pub ip: std::net::Ipv4Addr,
    pub prefix: u8,
    /// The host's own address on the storage bridge (10.24.<box>.1).
    pub via: std::net::Ipv4Addr,
    /// The host's abe, routed over the storage NIC (`/32` via `via`). abe
    /// keeps its own address (the underlay's, 10.22.<box>.1): the host
    /// accepts it on any interface, so nothing about abe changes.
    pub abe: Option<std::net::Ipv4Addr>,
}

/// The storage NIC `vm` gets on `host`: only when the host names a storage
/// bridge, `[network] storage_cidr` is set and the VM has an overlay
/// address to derive its storage address from.
pub fn storage_nic(
    net: Option<&crate::dhcp::NetworkConfig>,
    host: &Host,
    vm: &Vm,
) -> Option<StorageNic> {
    let net = net?;
    let bridge = host.storage_bridge.clone()?;
    let ip = net.storage_ip(vm.ip?)?;
    // Box blocks are /24s (bootstrap/addr.rs): the host is the block's .1.
    let via = std::net::Ipv4Addr::from((u32::from(ip) & 0xffff_ff00) | 1);
    let abe = host
        .abe
        .as_deref()
        .and_then(|u| reqwest::Url::parse(u).ok())
        .and_then(|u| u.host_str().and_then(|h| h.parse().ok()));
    Some(StorageNic {
        bridge,
        mac: vm.storage_mac(),
        ip,
        prefix: net.storage_cidr?.prefix,
        via,
        abe,
    })
}

impl Virsh {
    /// True when `dom` has the virtio-scsi controller, adding it first if it
    /// is missing. False (and a warning) when it cannot be added, e.g. no PCI
    /// slot is left: the caller then hot-plugs virtio-blk as before.
    async fn ensure_scsi_controller(&self, host: &Host, dom: &str) -> bool {
        // A VM with no PCI slot left cannot take the controller until it is
        // redefined; do not ask libvirt (or log) again for a while.
        if no_scsi_slot::recent(dom) {
            return false;
        }
        match self.run(&host.uri, &["dumpxml", dom]).await {
            Ok(x) if has_scsi_controller(&x) => return true,
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(%dom, "dumpxml: {e:#}; hot-plugging virtio-blk");
                return false;
            }
        }
        let r = async {
            let f = tempfile::Builder::new().suffix(".xml").tempfile()?;
            tokio::fs::write(f.path(), scsi_controller_xml().trim()).await?;
            self.run(
                &host.uri,
                &["attach-device", dom, p(f.path()), "--live", "--config"],
            )
            .await
        }
        .await;
        match r {
            Ok(_) => {
                tracing::info!(%dom, "added the virtio-scsi controller for hot-plugged volumes");
                true
            }
            Err(e) => {
                tracing::warn!(%dom, "could not add a virtio-scsi controller ({e:#}); hot-plugging virtio-blk, not trying again for {} min", no_scsi_slot::FOR.as_secs() / 60);
                no_scsi_slot::mark(dom);
                false
            }
        }
    }

    /// Have an attached volume's guest disk match the volume's size after
    /// a grow. ABE re-reads the NVMe namespace size on its side; this host
    /// may need a rescan to see it, and QEMU never notices a backing block
    /// device growing by itself: `virsh blockresize` tells it, and the
    /// guest gets a capacity change on the disk (virtio-scsi: a unit
    /// attention its kernel acts on, or a rescan). Cheap when nothing
    /// changed: one sysfs read, virsh only when this host's size moved.
    async fn sync_volume_size(
        &self,
        host: &Host,
        dom: &str,
        target: &str,
        dev: &str,
        vol: &Volume,
    ) -> Result<()> {
        let sys = Path::new("/sys/class/block");
        let mut have = host_block_bytes(sys, dev)?;
        if have < vol.bytes {
            rescan_nvme(sys, dev);
            have = host_block_bytes(sys, dev)?;
        }
        if have < vol.bytes {
            bail!(
                "this host sees {have} of {}'s {} bytes yet (waiting for its NVMe namespace to re-read the size)",
                vol.id,
                vol.bytes
            );
        }
        if size_sync::seen(&vol.id) == Some(have) {
            return Ok(());
        }
        let info = self
            .run(&host.uri, &["domblkinfo", dom, target])
            .await
            .with_context(|| format!("domblkinfo {dom} {target}"))?;
        let cap = parse_domblkinfo_capacity(&info)
            .ok_or_else(|| anyhow!("domblkinfo {dom} {target}: no Capacity in {info:?}"))?;
        if cap < have {
            self.run(
                &host.uri,
                &["blockresize", dom, target, &format!("{have}B")],
            )
            .await
            .with_context(|| format!("growing {} ({target}) in {dom} to {have} bytes", vol.id))?;
            tracing::info!(%dom, volume = %vol.id, %target, from = cap, to = have, "grew attached volume");
        }
        size_sync::record(&vol.id, have);
        Ok(())
    }

    /// Have QEMU copy the disk at `target` to `to`, and report how far it
    /// is; `None` once every write goes to both.
    async fn copy_step(
        &self,
        host: &Host,
        vm: Option<&Vm>,
        dom: &str,
        target: &str,
        to: &Disk,
    ) -> Result<Option<String>> {
        let xml = self.run(&host.uri, &["dumpxml", dom]).await?;
        let disk = disk_xml(&xml, target).with_context(|| format!("{dom} has no {target}"))?;
        if disk.contains("<mirror ") {
            if disk.contains("ready='yes'") {
                return Ok(None);
            }
            let info = self
                .run(&host.uri, &["blockjob", dom, target, "--info"])
                .await?;
            let pct = info.split_once('[').and_then(|(_, r)| r.split_once(']'));
            return Ok(Some(pct.map_or("0 %", |(p, _)| p.trim()).to_string()));
        }
        // Without it empty space would be written out in full.
        if !disk.contains("detect_zeroes='unmap'") {
            bail!("plugged in by an older xdebbie: detach and attach it once, then it can move");
        }
        let mut to = to.clone();
        self.claim_connect(&mut to, vm, &format!("the copy of {target} of {dom}"))
            .await?;
        let dev = self
            .nvme
            .wait_dev(&to, std::time::Duration::from_secs(15))
            .await?;
        let f = tempfile::Builder::new().suffix(".xml").tempfile()?;
        let dest = format!(
            "<disk type='block'><driver name='qemu' type='raw'/><source dev='{dev}'/></disk>"
        );
        tokio::fs::write(f.path(), dest).await?;
        self.run(
            &host.uri,
            &[
                "blockcopy",
                dom,
                target,
                "--xml",
                p(f.path()),
                "--reuse-external",
                "--transient-job",
                "--synchronous-writes",
                "--bandwidth",
                COPY_MIB_S,
            ],
        )
        .await?;
        tracing::info!(%dom, %target, to = %to.id, "copying a volume");
        Ok(Some("0 %".into()))
    }

    async fn stop_copy(&self, host: &Host, dom: &str, target: &str) -> Result<()> {
        let xml = self.run(&host.uri, &["dumpxml", dom]).await?;
        if disk_xml(&xml, target).is_some_and(|d| d.contains("<mirror ")) {
            self.run(&host.uri, &["blockjob", dom, target, "--abort"])
                .await?;
        }
        Ok(())
    }

    async fn let_go(&self, d: &Disk) -> Result<()> {
        if self.nvme.connected(d.nqn()) {
            self.nvme.disconnect(d.nqn()).await?;
            self.guard.forget(&d.id);
            self.release_claim(d).await;
        }
        Ok(())
    }

    /// Finish a move, or a stopped one: the VM ends up on `vol.disk()` only.
    /// The target, if it had the other disk until now.
    ///
    /// The record names the new disk before the VM is switched to it, when
    /// both hold the same. A VM that restarted in between is on the old disk
    /// and has written to it since, so that one is copied again.
    async fn settle(
        &self,
        host: &Host,
        vm: Option<&Vm>,
        dom: &str,
        blk: &[(String, String)],
        vol: &Volume,
    ) -> Result<Option<String>> {
        let Some(spare) = vol.spare.as_ref().filter(|s| !s.free).map(|s| &s.disk) else {
            return Ok(None);
        };
        let on = |d: &Disk| {
            let dev = d.dev_path();
            blk.iter().find(|(_, s)| *s == dev).map(|(t, _)| t.clone())
        };
        let switched = on(spare);
        if let Some(t) = &switched {
            let what = format!("the old disk of volume {}", vol.id);
            self.claim_connect(&mut spare.clone(), vm, &what).await?;
            if let Some(pct) = self.copy_step(host, vm, dom, t, &vol.disk()).await? {
                bail!("switching to the new disk: {pct}");
            }
            self.run(&host.uri, &["blockjob", dom, t, "--pivot"])
                .await?;
            tracing::info!(%dom, volume = %vol.id, "switched to the new disk");
        } else if let Some(t) = on(&vol.disk()) {
            self.stop_copy(host, dom, &t).await?;
        }
        Ok(switched)
    }

    async fn run(&self, uri: &str, args: &[&str]) -> Result<String> {
        let out = Command::new(&self.bin)
            .arg("-q")
            .arg("-c")
            .arg(uri)
            .args(args)
            .env("LC_ALL", "C")
            .kill_on_drop(true)
            .output()
            .await
            .with_context(|| format!("spawning {}", self.bin))?;
        if !out.status.success() {
            bail!(
                "virsh {} on {uri}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Start any domains that are marked autostart but are shut off.
    ///
    /// libvirt's own autostart runs when the daemon starts, which can be
    /// before LVM thin volumes are active (e.g. after a host reboot). Those
    /// domains fail to start and stay off. We get a second chance here, after
    /// `LvmManager::ensure_activated` has run.
    ///
    /// `elsewhere` maps the domain UUIDs of VMs the store places on another
    /// host to that host: those are skipped with a warning, since starting
    /// one runs a second copy of a VM that runs there (xdebbie#64).
    /// Domains the store does not know are started as before.
    pub async fn start_autostart_domains(
        &self,
        host: &Host,
        elsewhere: &std::collections::HashMap<String, String>,
    ) -> Result<usize> {
        let out = self
            .run(&host.uri, &["list", "--uuid", "--autostart", "--inactive"])
            .await?;
        let mut started = 0;
        for name in out.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if let Some(on) = elsewhere.get(&name.to_ascii_lowercase()) {
                tracing::warn!(
                    "autostart domain {} on {} is a VM the cluster places on {}; not starting it (xdebbie#64). If it is a stale copy, remove its definition here (virsh undefine {}; its disks stay)",
                    name,
                    host.name,
                    on,
                    name
                );
                continue;
            }
            match self.run(&host.uri, &["start", name]).await {
                Ok(_) => {
                    tracing::info!("started autostart domain {} on {}", name, host.name);
                    started += 1;
                }
                Err(e) => {
                    tracing::warn!(
                        "could not start autostart domain {} on {}: {:#}",
                        name,
                        host.name,
                        e
                    )
                }
            }
        }
        Ok(started)
    }

    async fn vol_exists(&self, host: &Host, name: &str) -> bool {
        self.run(&host.uri, &["vol-info", "--pool", &host.storage_pool, name])
            .await
            .is_ok()
    }

    /// Give a shut-off domain its system name before it starts (docs/
    /// compute.md, "VM names"): libvirt renames a domain only while it is
    /// off, so a running VM keeps its old name until its next start or move.
    async fn rename_if_off(&self, host: &Host, vm: &Vm) -> Result<()> {
        if self.state(host, vm).await? != Some(DomState::Off) {
            return Ok(());
        }
        let want = vm.system_name(&host.name);
        let have = self.run(&host.uri, &["domname", &vm.domain_ref()]).await?;
        if have.trim() == want {
            return Ok(());
        }
        tracing::info!(vm = %vm.spec.name, from = %have.trim(), to = %want, "renaming domain");
        self.run(&host.uri, &["domrename", &vm.domain_ref(), &want])
            .await
            .map(drop)
    }
    fn disk_vol(vm: &Vm) -> String {
        format!("{}.qcow2", vm.domain_name())
    }
    fn seed_vol(vm: &Vm) -> String {
        format!("{}-seed.iso", vm.domain_name())
    }
    fn data_vol(vm: &Vm) -> String {
        format!("{}-data.raw", vm.domain_name())
    }
    /// The VM's root and data volumes in the pool, each with the name it
    /// takes when the VM is deleted with `keep_disks`.
    fn pool_disks(vm: &Vm) -> [(String, String); 2] {
        let kept = vm.kept_name();
        [
            (Self::disk_vol(vm), format!("{kept}.qcow2")),
            (Self::data_vol(vm), format!("{kept}-data.raw")),
        ]
    }

    /// Thin qcow2 overlay on the host-local base image, or LVM snapshot if configured.
    async fn ensure_disk(&self, host: &Host, vm: &Vm) -> Result<()> {
        if vm.spec.storage == Storage::Abe {
            return Ok(()); // prepare_disks did it
        }
        // Use LVM if configured
        if let Some(ref lvm) = self.lvm {
            if !lvm.lv_exists(&format!("{}-root", vm.domain_name()))? {
                self.base_image(host, &vm.spec.image).await?;
            }
            let _device = lvm
                .create_root_disk(&vm.domain_name(), &vm.spec.image, vm.spec.disk_gib)
                .map_err(|e| anyhow::anyhow!("creating LVM root disk: {:#}", e))?;
            return Ok(());
        }

        // Fallback to qcow2
        let vol = Self::disk_vol(vm);
        if self.vol_exists(host, &vol).await {
            return Ok(());
        }
        self.base_image(host, &vm.spec.image).await?;
        let size = format!("{}G", vm.spec.disk_gib);
        let backing_vol = format!("{}.qcow2", vm.spec.image);
        self.run(
            &host.uri,
            &[
                "vol-create-as",
                &host.storage_pool,
                &vol,
                &size,
                "--format",
                "qcow2",
                "--backing-vol",
                &backing_vol,
                "--backing-vol-format",
                "qcow2",
            ],
        )
        .await
        .context("creating root disk (is the base image in the pool?)")?;
        Ok(())
    }

    /// Where the base image lives on this host and in what format,
    /// downloaded from the leader first when it is missing.
    async fn base_image(&self, host: &Host, image: &str) -> Result<(String, &'static str)> {
        let missing = match self.find_image(host, image).await {
            Ok(found) => return Ok(found),
            Err(e) => e,
        };
        let Some(puller) = crate::images::PULLER.get() else {
            return Err(missing);
        };
        if !uri_is_local(&host.uri) {
            return Err(missing);
        }
        let key = ("image".to_string(), image.to_string());
        let _g = self.base_locks.lock(key).await;
        if let Ok(found) = self.find_image(host, image).await {
            return Ok(found);
        }
        let (file, format) = puller
            .fetch(image)
            .await
            .with_context(|| format!("{missing:#}"))?;
        self.keep_image(host, image, p(file.path()), &format)
            .await
            .with_context(|| format!("keeping image {image}"))?;
        tracing::info!(%image, "base image downloaded");
        self.find_image(host, image).await
    }

    /// Put a downloaded image where [`Self::find_image`] looks. It gets its
    /// name last, so a half-written one is never used.
    async fn keep_image(&self, host: &Host, image: &str, file: &str, format: &str) -> Result<()> {
        let name = crate::images::name(image)?;
        if let Some(lvm) = &self.lvm {
            let bytes = self.nvme.virtual_size(file, format).await?;
            let part = lvm.new_image(name, bytes)?;
            let zeros = ["-n", "-O", "raw", "--target-is-zero", "-S", "4k"];
            return match self.convert(format, &zeros, file, &part).await {
                Ok(()) => lvm.name_image(name),
                Err(e) => {
                    lvm.drop_image_part(name);
                    Err(e)
                }
            };
        }
        let pool = self
            .run(&host.uri, &["pool-dumpxml", &host.storage_pool])
            .await?;
        let dir = pool
            .split_once("<path>")
            .and_then(|(_, r)| r.split_once("</path>"))
            .map(|(d, _)| Path::new(d.trim()).to_path_buf())
            .with_context(|| format!("pool {} has no directory", host.storage_pool))?;
        let part = dir.join(format!(".{name}.part"));
        let mut kept = self.convert(format, &["-O", "qcow2"], file, p(&part)).await;
        if kept.is_ok() {
            kept = tokio::fs::rename(&part, dir.join(format!("{name}.qcow2")))
                .await
                .context("naming the image");
        }
        if kept.is_err() {
            let _ = tokio::fs::remove_file(&part).await;
        }
        kept?;
        self.run(&host.uri, &["pool-refresh", &host.storage_pool])
            .await
            .map(drop)
    }

    async fn convert(&self, format: &str, args: &[&str], from: &str, to: &str) -> Result<()> {
        let out = tokio::process::Command::new(&self.nvme.qemu_img_bin)
            .args(["convert", "-f", format])
            .args(args)
            .args([from, to])
            .output()
            .await
            .context("running qemu-img")?;
        if !out.status.success() {
            bail!("qemu-img: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    async fn find_image(&self, host: &Host, image: &str) -> Result<(String, &'static str)> {
        if let Some(ref lvm) = self.lvm {
            let lv = if image.starts_with("base-") {
                image.to_string()
            } else {
                format!("base-{image}")
            };
            let path = format!("/dev/{}/{lv}", lvm.vg_name());
            if !Path::new(&path).exists() {
                bail!("base image {path} not found (import it with `xdctl image import`)");
            }
            return Ok((path, "raw"));
        }
        let path = self
            .run(
                &host.uri,
                &[
                    "vol-path",
                    "--pool",
                    &host.storage_pool,
                    &format!("{image}.qcow2"),
                ],
            )
            .await
            .context("locating base image in the pool")?;
        Ok((path.trim().to_string(), "qcow2"))
    }

    /// Attach every disk of an ABE-backed VM on this host (after a host
    /// reboot the domain still exists but its devices do not), each
    /// claimed first.
    async fn ensure_connected(&self, vm: &Vm) -> Result<()> {
        for d in &vm.disks {
            let mut d = d.clone();
            let what = format!("vm {} {}", vm.spec.name, role_word(d.role));
            self.claim_connect(&mut d, Some(vm), &what).await?;
            self.nvme
                .wait_dev(&d, std::time::Duration::from_secs(15))
                .await?;
        }
        Ok(())
    }

    /// Take `d`'s claim for this box (abe >= 0.10), then `nvme connect`.
    /// A no-op when it is connected already. Refused while
    /// [`crate::fenced::Guard`] backs off or has given up on it; every
    /// failure is recorded there.
    pub async fn claim_connect(&self, d: &mut Disk, vm: Option<&Vm>, what: &str) -> Result<()> {
        if self.nvme.connected(d.nqn()) {
            return Ok(());
        }
        let takeover = self.guard.gate(&d.id)?;
        if !self
            .guard
            .touched_within(&d.id, std::time::Duration::from_secs(60))
        {
            self.claim(d, vm, what, takeover).await?;
        }
        if let Err(e) = self.nvme.connect(d).await {
            let msg = format!("{e:#}");
            let kind = match abe::connect_failure(&msg) {
                abe::ConnectFailure::Refused => crate::fenced::Kind::Fenced,
                abe::ConnectFailure::Other => crate::fenced::Kind::Unreachable,
            };
            return Err(self.guard.failed(crate::fenced::Failure {
                id: d.id.clone(),
                server: d.server.clone(),
                what: what.to_string(),
                kind,
                holder: None,
                error: if kind == crate::fenced::Kind::Fenced {
                    format!("{msg} (the port's fence admits another address)")
                } else {
                    msg
                },
            }));
        }
        self.guard.touch(&d.id);
        self.guard.ok(&d.id);
        Ok(())
    }

    /// Claim `d` for this box: read the claim, and take it with that epoch
    /// unless another box holds it. `takeover` (a retry people approved)
    /// takes it from that box too. Updates `d`'s port and address from
    /// abe's reply. An abe without claims: nothing to do (the caller's
    /// `GET /id` placed the fence). Failures are recorded in the guard.
    pub async fn claim(
        &self,
        d: &mut Disk,
        vm: Option<&Vm>,
        what: &str,
        takeover: bool,
    ) -> Result<()> {
        use crate::fenced::{Failure, Kind};
        let fail = |kind: Kind, holder: Option<String>, error: String| {
            self.guard.failed(Failure {
                id: d.id.clone(),
                server: d.server.clone(),
                what: what.to_string(),
                kind,
                holder,
                error,
            })
        };
        match self.abe.has(&d.server, "claim").await {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(e) => return Err(fail(Kind::Unreachable, None, format!("{e:#}"))),
        }
        let me = self.guard.me.clone();
        // A move in: the source handed the volume off at this epoch. Claim
        // at exactly it, without reading: if anyone claimed it since, abe
        // refuses (409) and the move rolls back.
        if let Some(epoch) = self.guard.pinned(&d.id) {
            let req = abe::ClaimReq {
                holder: me.clone(),
                vm: vm.map(|v| v.id.to_string()),
                expect_epoch: epoch,
                hostnqn: self.nvme.hostnqn(),
            };
            return match self.abe.claim(&d.server, &d.id, &req).await {
                Ok(abe::ClaimOutcome::Won(e, c)) => {
                    tracing::info!(volume = %d.id, epoch = c.epoch, "claimed volume {} for {me} at epoch {}, as handed off at {epoch}", d.id, c.epoch);
                    d.traddr = e.traddr;
                    d.port = e.port;
                    self.guard.touch(&d.id);
                    Ok(())
                }
                Ok(abe::ClaimOutcome::Lost(c)) if c.holder.as_deref() == Some(me.as_str()) => {
                    self.guard.touch(&d.id);
                    Ok(())
                }
                Ok(abe::ClaimOutcome::Lost(c)) => Err(fail(
                    Kind::ClaimRefused,
                    c.holder.clone(),
                    format!(
                        "abe {} refused the claim on {}: the source handed it off at epoch {epoch}, but it is at epoch {} now, held by {}; not taking it",
                        d.server,
                        d.id,
                        c.epoch,
                        c.holder.as_deref().unwrap_or("nobody")
                    ),
                )),
                Err(e) => Err(fail(Kind::Unreachable, None, format!("{e:#}"))),
            };
        }
        let cur = match self.abe.claim_get(&d.server, &d.id).await {
            Ok(c) => c,
            Err(e) => return Err(fail(Kind::Unreachable, None, format!("{e:#}"))),
        };
        if let Some(h) = cur.holder.as_deref().filter(|h| *h != me) {
            if !takeover {
                return Err(fail(
                    Kind::ClaimRefused,
                    Some(h.to_string()),
                    format!(
                        "abe {} says {h} holds volume {} (epoch {}, vm {}, since {}); not connecting, not taking it",
                        d.server,
                        d.id,
                        cur.epoch,
                        cur.vm.as_deref().unwrap_or("-"),
                        cur.since.as_deref().unwrap_or("-")
                    ),
                ));
            }
            tracing::warn!(volume = %d.id, holder = %h, "taking volume {} from {h}: a retry was approved", d.id);
        }
        let req = abe::ClaimReq {
            holder: me.clone(),
            vm: vm.map(|v| v.id.to_string()),
            expect_epoch: cur.epoch,
            hostnqn: self.nvme.hostnqn(),
        };
        match self.abe.claim(&d.server, &d.id, &req).await {
            Ok(abe::ClaimOutcome::Won(e, c)) => {
                tracing::info!(volume = %d.id, epoch = c.epoch, "claimed volume {} for {me} at epoch {}", d.id, c.epoch);
                if e.port != d.port || e.traddr != d.traddr {
                    tracing::warn!(volume = %d.id, "abe moved {} from {}:{} to {}:{}", d.id, d.traddr, d.port, e.traddr, e.port);
                    // A controller may still be retrying the old port.
                    if let Err(err) = self.nvme.disconnect_force(d.nqn()).await {
                        tracing::warn!(id = %d.id, "dropping the stale controller: {err:#}");
                    }
                    d.traddr = e.traddr;
                    d.port = e.port;
                }
                self.guard.touch(&d.id);
                Ok(())
            }
            // An earlier claim of ours landed and its reply was lost.
            Ok(abe::ClaimOutcome::Lost(c)) if c.holder.as_deref() == Some(me.as_str()) => {
                self.guard.touch(&d.id);
                Ok(())
            }
            Ok(abe::ClaimOutcome::Lost(c)) => Err(fail(
                Kind::ClaimRefused,
                c.holder.clone(),
                format!(
                    "abe {} refused the claim on {} (409): {} took it at epoch {}",
                    d.server,
                    d.id,
                    c.holder
                        .as_deref()
                        .map(str::to_string)
                        .unwrap_or_else(|| format!(
                            "an unclaimed move from {}",
                            c.client.as_deref().unwrap_or("?")
                        )),
                    c.epoch
                ),
            )),
            Err(e) => Err(fail(Kind::Unreachable, None, format!("{e:#}"))),
        }
    }

    /// Give `d`'s claim back to abe once this box has disconnected it (a
    /// detach, a VM that moved away), so the next box takes it without an
    /// approved takeover. Only when we hold it, and only against an abe
    /// with `release` (>= 0.13); an older abe keeps the claim as before.
    /// Never fails the caller: a claim left standing is logged. Returns
    /// the epoch it was released at (what the next claim must expect).
    pub async fn release_claim(&self, d: &Disk) -> Option<u64> {
        match self.abe.has(&d.server, "release").await {
            Ok(true) => {}
            Ok(false) => return None,
            Err(e) => {
                tracing::warn!(volume = %d.id, "releasing claim on {}: {e:#}", d.id);
                return None;
            }
        }
        let me = self.guard.me.clone();
        let cur = match self.abe.claim_get(&d.server, &d.id).await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(volume = %d.id, "releasing claim on {}: {e:#}", d.id);
                return None;
            }
        };
        if cur.holder.as_deref() != Some(me.as_str()) {
            return None;
        }
        match self.abe.release(&d.server, &d.id, &me, cur.epoch).await {
            Ok(Some(epoch)) => {
                tracing::info!(volume = %d.id, epoch, "released claim on {}", d.id);
                Some(epoch)
            }
            Ok(None) => {
                tracing::warn!(volume = %d.id, "release of {} refused: the claim moved", d.id);
                None
            }
            Err(e) => {
                tracing::warn!(volume = %d.id, "releasing claim on {}: {e:#}", d.id);
                None
            }
        }
    }

    /// Every abe disk of every domain on `hosts` (this box's own), from
    /// libvirt.
    pub async fn domain_disks(&self, hosts: &[Host]) -> Result<Vec<DomDisk>> {
        let mut out = vec![];
        for h in hosts {
            let all = self.run(&h.uri, &["list", "--all", "--name"]).await?;
            let running: std::collections::BTreeSet<String> = self
                .run(&h.uri, &["list", "--name"])
                .await?
                .lines()
                .map(|l| l.trim().to_string())
                .collect();
            for dom in all.lines().map(str::trim).filter(|l| !l.is_empty()) {
                let blk = parse_domblklist(&self.run(&h.uri, &["domblklist", dom]).await?);
                for (_, src) in blk {
                    if let Some(id) = crate::fenced::id_of_dev(&src) {
                        out.push(DomDisk {
                            uri: h.uri.clone(),
                            domain: dom.to_string(),
                            running: running.contains(dom),
                            id,
                        });
                    }
                }
            }
        }
        Ok(out)
    }

    /// Pause a domain (`virsh suspend`): its memory and state are kept;
    /// `virsh resume` goes on where it stopped.
    pub async fn suspend(&self, uri: &str, dom: &str) -> Result<()> {
        self.run(uri, &["suspend", dom]).await.map(drop)?;
        tracing::error!(domain = %dom, "paused {dom}: another box holds one of its volumes (split brain); it stays paused until a retry is approved");
        Ok(())
    }

    /// Resume what a split brain paused, once the volume is back.
    pub async fn resume_paused(&self, e: &crate::fenced::Entry) {
        for p in &e.paused {
            match self.run(&p.uri, &["resume", &p.domain]).await {
                Ok(_) => {
                    tracing::warn!(domain = %p.domain, volume = %e.id, "resumed {} after the approved retry got volume {} back", p.domain, e.id)
                }
                Err(err) => {
                    tracing::error!(domain = %p.domain, "resuming after the approved retry: {err:#}")
                }
            }
        }
    }

    /// Detach and delete every disk. All of them are attempted; the first
    /// error is returned so the reconciler retries.
    async fn release_disks(&self, vm: &Vm) -> Result<()> {
        let mut first_err = None;
        for d in &vm.disks {
            let r = async {
                self.nvme.disconnect(d.nqn()).await?;
                self.abe.delete(&d.server, &d.id).await
            }
            .await;
            if r.is_ok() {
                self.guard.forget(&d.id);
            }
            if let Err(e) = r {
                tracing::warn!(vm = %vm.spec.name, disk = ?d.role, id = %d.id, "releasing disk: {e:#}");
                first_err.get_or_insert(e);
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    /// Power off and undefine the domain, if there is one. The disks stay:
    /// `destroy` decides what happens to them.
    async fn undefine(&self, host: &Host, vm: &Vm) -> Result<()> {
        if self.state(host, vm).await?.is_none() {
            return Ok(());
        }
        let d = vm.domain_ref();
        let _ = self.run(&host.uri, &["destroy", &d]).await; // may be off already
        let flags = ["--nvram", "--managed-save", "--snapshots-metadata"];
        let mut args = vec!["undefine", d.as_str()];
        args.extend(flags);
        self.run(&host.uri, &args).await.map(drop)
    }

    async fn delete_vol(&self, host: &Host, vol: &str) -> Result<()> {
        if !self.vol_exists(host, vol).await {
            return Ok(());
        }
        let pool = host.storage_pool.as_str();
        self.run(&host.uri, &["vol-delete", "--pool", pool, vol])
            .await
            .map(drop)
    }

    /// Delete the VM's local root and data disks: its LVs, and the pool's
    /// qcow2 root and raw data volume (the raw one used to be left behind,
    /// and a new VM of the same name then got the old data).
    async fn remove_local_disks(&self, host: &Host, vm: &Vm) -> Result<()> {
        if let Some(ref lvm) = self.lvm {
            let _ = lvm.remove_disks(&vm.domain_name());
        }
        for (vol, _) in Self::pool_disks(vm) {
            self.delete_vol(host, &vol).await?;
        }
        Ok(())
    }

    /// Rename the VM's local root and data disks to `Vm::kept_name`. Disks
    /// are found by the VM's name, and a provision reuses one it finds (a
    /// retry after a crash), so under the old name a new VM of that name
    /// would boot the old disk.
    async fn keep_local_disks(&self, host: &Host, vm: &Vm) -> Result<()> {
        if let Some(ref lvm) = self.lvm {
            lvm.keep_disks(&vm.domain_name(), &vm.kept_name())?;
        }
        // An earlier try may have renamed a file libvirt still lists.
        self.run(&host.uri, &["pool-refresh", &host.storage_pool])
            .await?;
        for (vol, kept) in Self::pool_disks(vm) {
            self.rename_vol(host, &vol, &kept).await?;
        }
        Ok(())
    }

    /// virsh cannot rename a volume, so rename its file and refresh the
    /// pool. Only on this box's own libvirt, where the file is.
    async fn rename_vol(&self, host: &Host, from: &str, to: &str) -> Result<()> {
        if !self.vol_exists(host, from).await {
            return Ok(()); // none, or kept by an earlier try
        }
        if self.vol_exists(host, to).await {
            bail!("cannot keep {from}: {to} exists already");
        }
        if !host.uri.starts_with("qemu:///") {
            bail!("only {}'s own xdebbied can keep its disks", host.name);
        }
        let pool = host.storage_pool.as_str();
        let path = self
            .run(&host.uri, &["vol-path", "--pool", pool, from])
            .await?;
        let path = std::path::PathBuf::from(path.trim());
        let new = path.with_file_name(to);
        tokio::fs::rename(&path, &new)
            .await
            .with_context(|| format!("renaming {} to {}", path.display(), new.display()))?;
        self.run(&host.uri, &["pool-refresh", pool]).await?;
        tracing::info!(volume = %from, "kept {from} as {}", new.display());
        Ok(())
    }

    /// Disconnect the VM's abe disks and give their claims back, but leave
    /// the volumes on abe. They are named by the VM's id, never its name,
    /// so no new VM finds them.
    async fn keep_abe_disks(&self, vm: &Vm) -> Result<()> {
        for d in &vm.disks {
            self.nvme.disconnect(d.nqn()).await?;
            self.release_claim(d).await;
            self.guard.forget(&d.id);
            tracing::info!(vm = %vm.spec.name, disk = ?d.role, "kept abe volume {} on {}", d.id, d.server);
        }
        Ok(())
    }

    /// Build a NoCloud seed locally and upload it through libvirt.
    async fn ensure_seed(&self, host: &Host, vm: &Vm) -> Result<()> {
        let vol = Self::seed_vol(vm);
        if self.vol_exists(host, &vol).await {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let (user, meta, net, vendor, out) = (
            dir.path().join("user-data"),
            dir.path().join("meta-data"),
            dir.path().join("network-config"),
            dir.path().join("vendor-data"),
            dir.path().join("seed.iso"),
        );
        tokio::fs::write(
            &user,
            vm.spec
                .user_data
                .as_deref()
                .unwrap_or("#cloud-config\n{}\n"),
        )
        .await?;
        tokio::fs::write(&meta, meta_data(vm)).await?;
        let storage = storage_nic(self.network.as_ref(), host, vm);
        tokio::fs::write(
            &net,
            network_config(vm, self.overlay.mtu_for(&host.bridge), storage.as_ref()),
        )
        .await?;
        tokio::fs::write(&vendor, vendor_data()).await?;
        let sub = |s: &str| {
            s.replace("{out}", p(&out))
                .replace("{user}", p(&user))
                .replace("{meta}", p(&meta))
                .replace("{net}", p(&net))
                .replace("{vendor}", p(&vendor))
        };
        let mut argv: Vec<String> = self.seed_command.iter().map(|a| sub(a)).collect();
        // Older configs predate `{vendor}`. If the builder is cloud-localds,
        // inject the flag so those installs still get vendor-data.
        let has_vendor = self.seed_command.iter().any(|a| a.contains("{vendor}"));
        let is_localds = argv
            .first()
            .map(|b| b.ends_with("cloud-localds"))
            .unwrap_or(false);
        if !has_vendor && is_localds {
            argv.insert(1, format!("--vendor-data={}", p(&vendor)));
        }
        let st = Command::new(&argv[0])
            .args(&argv[1..])
            .status()
            .await
            .with_context(|| format!("running seed builder {}", argv[0]))?;
        if !st.success() {
            bail!("seed builder failed: {st}");
        }
        let len = tokio::fs::metadata(&out).await?.len().to_string();
        self.run(
            &host.uri,
            &[
                "vol-create-as",
                &host.storage_pool,
                &vol,
                &len,
                "--format",
                "raw",
            ],
        )
        .await?;
        self.run(
            &host.uri,
            &["vol-upload", "--pool", &host.storage_pool, &vol, p(&out)],
        )
        .await?;
        Ok(())
    }

    /// Create a raw data disk if vm.spec.data_disk_gib is set.
    /// This is used for ABE and other storage workloads.
    /// Uses LVM thin provisioning if configured, otherwise creates a volume in the storage pool.
    async fn ensure_data_disk(&self, host: &Host, vm: &Vm) -> Result<()> {
        let Some(size_gib) = vm.spec.data_disk_gib else {
            return Ok(()); // No data disk requested
        };
        if vm.spec.storage == Storage::Abe {
            return Ok(()); // prepare_disks did it
        }

        // Use LVM if configured
        if let Some(ref lvm) = self.lvm {
            let _device = lvm
                .create_data_disk(&vm.domain_name(), size_gib)
                .context("creating LVM data disk")?;
            return Ok(());
        }

        // Fallback to storage pool volume
        let vol = Self::data_vol(vm);
        if self.vol_exists(host, &vol).await {
            return Ok(());
        }
        let size = format!("{}G", size_gib);
        self.run(
            &host.uri,
            &[
                "vol-create-as",
                &host.storage_pool,
                &vol,
                &size,
                "--format",
                "raw",
            ],
        )
        .await
        .context("creating data disk")?;
        Ok(())
    }
}

impl Virsh {
    /// A blank volume for `role`, named so a retry after a crash finds it
    /// again (abe >= 0.4.0) instead of making a second one.
    async fn allocate(
        &self,
        server: &str,
        vm: &Vm,
        role: DiskRole,
        bytes: u64,
        named: bool,
    ) -> Result<abe::Export> {
        let e = if named {
            let name = abe::vm_disk_abe_name(vm.id, role);
            self.abe.create_named(server, bytes, &name).await
        } else {
            self.abe.create(server, bytes).await
        }
        .with_context(|| format!("allocating {role:?} disk for {} on {server}", vm.spec.name))?;
        tracing::info!(vm = %vm.spec.name, ?role, id = %e.id, traddr = %e.traddr, port = %e.port, existing = e.existing, "abe: allocated volume");
        Ok(e)
    }

    /// The root disk as a thin clone of the image's base volume on
    /// `server`, making and filling the base first if this is the first VM
    /// from that image there. Returns `(base id, clone)`.
    ///
    /// Crash-safe at every step: `base()` returns the same base for the
    /// image (an unsealed one is filled again from the start), `seal` is
    /// idempotent, and `clone(.., name)` returns the clone a previous
    /// attempt made.
    async fn clone_root(
        &self,
        host: &Host,
        vm: &Vm,
        server: &str,
        root_bytes: u64,
    ) -> Result<(String, abe::Export)> {
        let image = vm.spec.image.clone();
        let (src, fmt) = self.base_image(host, &image).await?;
        let image_bytes = self.nvme.virtual_size(&src, fmt).await?;
        if root_bytes < image_bytes {
            bail!(
                "disk_gib {} is smaller than image {} ({} bytes)",
                vm.spec.disk_gib,
                image,
                image_bytes
            );
        }
        let base_id = {
            let _g = self
                .base_locks
                .lock((server.to_string(), image.clone()))
                .await;
            let b = self
                .abe
                .base(server, &image, image_bytes)
                .await
                .with_context(|| format!("base volume for {image} on {server}"))?;
            if !b.sealed {
                let d = Disk {
                    role: DiskRole::Root,
                    server: server.to_string(),
                    traddr: b.export.traddr.clone(),
                    port: b.export.port.clone(),
                    id: b.export.id.clone(),
                    bytes: b.bytes,
                    populated: false,
                    origin: None,
                };
                tracing::info!(%image, id = %d.id, %src, "abe: filling the base volume");
                self.nvme.connect(&d).await?;
                let dev = self
                    .nvme
                    .wait_dev(&d, std::time::Duration::from_secs(15))
                    .await?;
                let filled = self.nvme.populate(&src, fmt, &dev).await;
                self.nvme.flush(&dev).await;
                self.nvme.disconnect(d.nqn()).await?;
                filled?;
                self.abe
                    .seal(server, &d.id)
                    .await
                    .with_context(|| format!("sealing base {} for {image}", d.id))?;
                tracing::info!(%image, id = %d.id, "abe: base sealed");
            }
            b.export.id
        };
        let name = abe::vm_disk_abe_name(vm.id, DiskRole::Root);
        let e = self
            .abe
            .clone(server, &base_id, root_bytes, &name)
            .await
            .with_context(|| format!("cloning base {base_id} for {} on {server}", vm.spec.name))?;
        Ok((base_id, e))
    }
}

/// `root`, `data`, `volume`: how a log line names a disk's role.
fn role_word(r: DiskRole) -> &'static str {
    match r {
        DiskRole::Root => "root",
        DiskRole::Data => "data",
        DiskRole::Volume => "volume",
    }
}

fn p(x: &Path) -> &str {
    x.to_str().expect("utf-8 temp path")
}

/// NoCloud meta-data. `provider-id` lets kubelet set `--provider-id` via
/// `{{ ds.meta_data.provider_id }}` in jinja-templated user-data.
pub fn meta_data(vm: &Vm) -> String {
    let mut m: BTreeMap<String, String> = vm.spec.meta_data.clone();
    m.insert("instance-id".into(), vm.id.to_string());
    m.insert("local-hostname".into(), vm.spec.name.clone());
    m.insert("provider_id".into(), vm.provider_id());
    m.iter()
        .map(|(k, v)| format!("{k}: {}\n", serde_json::to_string(v).unwrap()))
        .collect()
}

/// NoCloud vendor-data: platform-side guest setup that must not collide
/// with the caller's user-data.
///
/// Shipped as a shell script rather than cloud-config so cloud-init runs it
/// via `scripts-vendor` without any YAML merging against user-data (list
/// keys such as `runcmd`/`write_files` would otherwise replace each other).
/// Runs once per instance; everything it installs persists.
///
/// Currently installs `xdebbie-fstrim.service`, a oneshot that runs
/// `fstrim -av` on every boot so freed blocks are returned to the LVM thin
/// pool (the virtio disks are attached with `discard='unmap'`), and enables
/// the distro's weekly `fstrim.timer` as a backstop.
pub fn vendor_data() -> &'static str {
    r#"#!/bin/sh
# xdebbie vendor-data -- runs once on first boot via cloud-init scripts-vendor.
set -eu

cat >/etc/systemd/system/xdebbie-fstrim.service <<'EOF'
[Unit]
Description=xdebbie: return freed blocks to the thin pool (fstrim -av)
Documentation=man:fstrim(8)
After=local-fs.target
ConditionVirtualization=vm

[Service]
Type=oneshot
ExecStart=/sbin/fstrim -av
Nice=19
IOSchedulingClass=idle

[Install]
WantedBy=multi-user.target
EOF

systemctl daemon-reload
systemctl enable --now xdebbie-fstrim.service || true
systemctl enable --now fstrim.timer 2>/dev/null || true
"#
}

/// DHCP on whichever NIC carries our MAC. `mtu` is set when the NIC sits
/// on a mesh-managed overlay bridge (section 2.5 of the mesh spec).
/// `storage`: the second NIC on the storage bridge, with its static
/// address, no default gateway and no DNS, and one route: the host's abe
/// (`/32`) via the host's storage address. So abe traffic takes the
/// storage bridge and nothing else does.
pub fn network_config(vm: &Vm, mtu: Option<u16>, storage: Option<&StorageNic>) -> String {
    let mtu_line = mtu.map(|m| format!("    mtu: {m}\n")).unwrap_or_default();
    let mut s = format!(
        "version: 2\nethernets:\n  primary:\n    match:\n      macaddress: \"{}\"\n{mtu_line}    dhcp4: true\n    dhcp6: false\n",
        vm.mac()
    );
    if let Some(n) = storage {
        s.push_str(&format!(
            "  storage:\n    match:\n      macaddress: \"{}\"\n    dhcp4: false\n    dhcp6: false\n    addresses: [\"{}/{}\"]\n",
            n.mac, n.ip, n.prefix
        ));
        if let Some(abe) = n.abe {
            s.push_str(&format!(
                "    routes:\n      - to: \"{abe}/32\"\n        via: \"{}\"\n",
                n.via
            ));
        }
    }
    s
}

/// `overlay_mtu`: when set, `<mtu size=.../>` goes on the interface so
/// virtio-net hands the mesh MTU to the guest.
/// Spare pcie-root-ports in every domain. On q35 each hot-plugged PCI device
/// (an abe volume attached for abe-csi) needs a free root port, and libvirt
/// only adds enough for the devices in the definition plus one or two, so
/// the third volume failed with "No more available PCI slots". Root ports
/// cannot be hot-plugged themselves, so they have to be there from the start.
pub const HOTPLUG_ROOT_PORTS: usize = 16;

/// The pcie-root plus HOTPLUG_ROOT_PORTS root ports, indexed explicitly (an
/// unindexed first controller would take index 0, which must be pcie-root).
/// libvirt appends whatever else the defined devices need.
fn root_ports_xml() -> String {
    let mut s = String::from("    <controller type='pci' index='0' model='pcie-root'/>\n");
    for i in 1..=HOTPLUG_ROOT_PORTS {
        s.push_str(&format!(
            "    <controller type='pci' index='{i}' model='pcie-root-port'/>\n"
        ));
    }
    s.push_str(&scsi_controller_xml());
    s
}

/// Hot-plugged volumes go on one virtio-scsi controller (one PCI slot) as
/// SCSI disks, one per target: up to `SCSI_MAX_TARGET` of them per VM,
/// instead of one PCIe root port each (which capped a VM at about ten).
pub const SCSI_MAX_TARGET: usize = 255;
/// Queues on the controller: requests from several vCPUs in parallel.
const SCSI_QUEUES: u32 = 4;

/// The virtio-scsi controller, in a domain definition or hot-added to a VM
/// defined before it was part of the definition.
pub fn scsi_controller_xml() -> String {
    format!(
        "    <controller type='scsi' index='0' model='virtio-scsi'>\n      <driver queues='{SCSI_QUEUES}'/>\n    </controller>\n"
    )
}

/// Does this domain XML (`virsh dumpxml`) have the virtio-scsi controller?
pub fn has_scsi_controller(domxml: &str) -> bool {
    domxml.contains("model='virtio-scsi'") || domxml.contains("model=\"virtio-scsi\"")
}

/// The libvirt name of SCSI target `n` (1..): sdb, sdc, ... sdz, sdaa, ...
/// (`sda` is the seed CD-ROM on SATA, and libvirt names both buses `sd*`).
pub fn scsi_name(n: usize) -> String {
    let mut i = n; // 0 = a
    let mut letters = vec![];
    loop {
        letters.push((b'a' + (i % 26) as u8) as char);
        if i < 26 {
            break;
        }
        i = i / 26 - 1;
    }
    letters.reverse();
    format!("sd{}", letters.into_iter().collect::<String>())
}

/// First free SCSI target, as (libvirt name, target number), given the
/// targets the domain already uses.
pub fn free_scsi_target(used: &[String]) -> Option<(String, usize)> {
    (1..=SCSI_MAX_TARGET)
        .map(|n| (scsi_name(n), n))
        .find(|(name, _)| !used.contains(name))
}

pub fn domain_xml(
    host: &Host,
    vm: &Vm,
    volume_group: Option<&str>,
    overlay_mtu: Option<u16>,
    storage: Option<&StorageNic>,
) -> String {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('\'', "&apos;")
    };

    let block_disk = |dev: &str, target: &str| {
        format!(
            r#"    <disk type='block' device='disk'>
      <driver name='qemu' type='raw' cache='none' io='native' discard='unmap'/>
      <source dev='{dev}'/>
      <target dev='{target}' bus='virtio'/>
    </disk>
"#,
            dev = esc(dev)
        )
    };
    let abe_disk = |role: DiskRole| {
        vm.disks
            .iter()
            .find(|d| d.role == role)
            .map(|d| d.dev_path())
    };

    // Root disk: ABE volume, LVM block device or qcow2 volume
    let root_disk_xml =
        if let (Storage::Abe, Some(dev)) = (vm.spec.storage, abe_disk(DiskRole::Root)) {
            block_disk(&dev, "vda")
        } else if let Some(vg) = volume_group {
            format!(
                r#"    <disk type='block' device='disk'>
      <driver name='qemu' type='raw' cache='none' io='native' discard='unmap'/>
      <source dev='/dev/{vg}/{vm}-root'/>
      <target dev='vda' bus='virtio'/>
    </disk>
"#,
                vg = esc(vg),
                vm = esc(&vm.domain_name())
            )
        } else {
            format!(
                r#"    <disk type='volume' device='disk'>
      <driver name='qemu' type='qcow2' discard='unmap'/>
      <source pool='{pool}' volume='{disk}'/>
      <target dev='vda' bus='virtio'/>
    </disk>
"#,
                pool = esc(&host.storage_pool),
                disk = esc(&Virsh::disk_vol(vm))
            )
        };

    // Optional data disk
    let data_disk_xml = if vm.spec.data_disk_gib.is_some() {
        if let (Storage::Abe, Some(dev)) = (vm.spec.storage, abe_disk(DiskRole::Data)) {
            block_disk(&dev, "vdb")
        } else if let Some(vg) = volume_group {
            format!(
                r#"    <disk type='block' device='disk'>
      <driver name='qemu' type='raw' cache='none' io='native' discard='unmap'/>
      <source dev='/dev/{vg}/{vm}-data'/>
      <target dev='vdb' bus='virtio'/>
    </disk>
"#,
                vg = esc(vg),
                vm = esc(&vm.domain_name())
            )
        } else {
            format!(
                r#"    <disk type='volume' device='disk'>
      <driver name='qemu' type='raw' discard='unmap'/>
      <source pool='{pool}' volume='{data}'/>
      <target dev='vdb' bus='virtio'/>
    </disk>
"#,
                pool = esc(&host.storage_pool),
                data = esc(&Virsh::data_vol(vm))
            )
        }
    } else {
        String::new()
    };

    format!(
        r#"<domain type='kvm'>
  <name>{name}</name>
  <uuid>{uuid}</uuid>
  <metadata>
    <xdebbie:vm xmlns:xdebbie='https://xdebbie.dev/xmlns/vm/1'><xdebbie:name>{vmname}</xdebbie:name></xdebbie:vm>
  </metadata>
  <memory unit='MiB'>{mem}</memory>
  <vcpu placement='static'>{cpu}</vcpu>
  <os><type arch='x86_64' machine='q35'>hvm</type><boot dev='hd'/></os>
  <features><acpi/><apic/></features>
  <cpu mode='host-passthrough' check='none' migratable='on'/>
  <clock offset='utc'/>
  <on_poweroff>destroy</on_poweroff><on_reboot>restart</on_reboot><on_crash>restart</on_crash>
  <devices>
{root_ports}{root_disk}{data_disk}<disk type='volume' device='cdrom'>
      <driver name='qemu' type='raw'/>
      <source pool='{pool}' volume='{seed}'/>
      <target dev='sda' bus='sata'/><readonly/>
    </disk>
    <interface type='bridge'>
      <mac address='{mac}'/>
      <source bridge='{bridge}'/>
      <model type='virtio'/>{mtu_xml}
    </interface>
{storage_xml}    <channel type='unix'><target type='virtio' name='org.qemu.guest_agent.0'/></channel>
    <serial type='pty'><target port='0'/></serial>
    <console type='pty'><target type='serial' port='0'/></console>
    <graphics type='vnc' port='-1' autoport='yes' listen='127.0.0.1'/>
    <video><model type='virtio' vram='16384'/></video>
    <rng model='virtio'><backend model='random'>/dev/urandom</backend></rng>
    <memballoon model='virtio'/>
  </devices>
</domain>
"#,
        name = esc(&vm.system_name(&host.name)),
        uuid = vm.id,
        vmname = esc(&vm.spec.name),
        mem = vm.spec.memory_mib,
        cpu = vm.spec.vcpus,
        pool = esc(&host.storage_pool),
        root_ports = root_ports_xml(),
        root_disk = root_disk_xml,
        data_disk = data_disk_xml,
        seed = esc(&Virsh::seed_vol(vm)),
        mac = vm.mac(),
        bridge = esc(&host.bridge),
        mtu_xml = overlay_mtu
            .map(|m| format!("\n      <mtu size='{m}'/>"))
            .unwrap_or_default(),
        storage_xml = storage
            .map(|n| format!(
                "    <interface type='bridge'>\n      <mac address='{}'/>\n      <source bridge='{}'/>\n      <model type='virtio'/>\n    </interface>\n",
                n.mac,
                esc(&n.bridge)
            ))
            .unwrap_or_default()
    )
}

/// The size QEMU gives the guest, from `virsh domblkinfo` (bytes).
pub fn parse_domblkinfo_capacity(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.trim().strip_prefix("Capacity:"))
        .and_then(|v| v.trim().parse().ok())
}

/// The size of a host block device in bytes, by its path (a /dev/disk/by-id
/// link is followed): `<sys>/<name>/size` is in 512-byte sectors.
pub fn host_block_bytes(sys: &Path, dev: &str) -> Result<u64> {
    let real = std::fs::canonicalize(dev).with_context(|| format!("resolving {dev}"))?;
    let name = real
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("{dev}: no device name"))?;
    let f = sys.join(name).join("size");
    let sectors: u64 = std::fs::read_to_string(&f)
        .with_context(|| format!("reading {}", f.display()))?
        .trim()
        .parse()
        .with_context(|| format!("{}: not a number", f.display()))?;
    Ok(sectors * 512)
}

/// Ask the NVMe controller behind a namespace device to rescan (its
/// namespaces re-read their sizes). Best effort: the namespace normally
/// hears of a resize from the target by itself (an AEN).
fn rescan_nvme(sys: &Path, dev: &str) {
    let Some(name) = std::fs::canonicalize(dev)
        .ok()
        .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(String::from))
    else {
        return;
    };
    let f = sys.join(&name).join("device").join("rescan_controller");
    if let Err(e) = std::fs::write(&f, "1") {
        tracing::debug!(dev = %name, "nvme rescan: {e}");
    }
}

/// The size each attached volume's guest disk was last brought to, so the
/// size check costs one sysfs read a tick, not a virsh call.
mod size_sync {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};

    static SEEN: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Default::default);

    pub fn seen(id: &str) -> Option<u64> {
        SEEN.lock().ok()?.get(id).copied()
    }
    pub fn record(id: &str, bytes: u64) {
        if let Ok(mut m) = SEEN.lock() {
            m.insert(id.to_string(), bytes);
        }
    }
    pub fn forget(id: &str) {
        if let Ok(mut m) = SEEN.lock() {
            m.remove(id);
        }
    }
}

/// `virsh domblklist` → (target, source) pairs.
pub fn parse_domblklist(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let t = it.next()?;
            let s = it.next().unwrap_or("-");
            (t != "Target" && !t.starts_with('-')).then(|| (t.to_string(), s.to_string()))
        })
        .collect()
}

/// How to unplug `dev` from a domain: (target, `virsh detach-disk` flag)
/// each. `now` and `saved` are its disks as it runs and in its definition.
/// A VM that was moved here runs with disks its definition does not have,
/// and `--persistent` refuses those ("No disk found").
fn unplug_steps(
    now: &[(String, String)],
    saved: &[(String, String)],
    dev: &str,
) -> Vec<(String, &'static str)> {
    let on = |l: &[(String, String)]| l.iter().find(|(_, src)| src == dev).map(|(t, _)| t.clone());
    match (on(now), on(saved)) {
        (Some(a), Some(b)) if a == b => vec![(a, "--persistent")],
        (a, b) => a
            .map(|t| (t, "--live"))
            .into_iter()
            .chain(b.map(|t| (t, "--config")))
            .collect(),
    }
}

/// First `vdX` not in `used`, after the slots provisioning may use (vda root,
/// vdb data).
pub fn free_target(used: &[String]) -> Option<String> {
    ('c'..='z')
        .map(|c| format!("vd{c}"))
        .find(|t| !used.contains(t))
}

/// How fast a volume is copied: about half of a gigabit network.
const COPY_MIB_S: &str = "60";

/// The `<disk>` of a domain's XML that is plugged in at `target`.
fn disk_xml<'a>(xml: &'a str, target: &str) -> Option<&'a str> {
    let at = format!("<target dev='{target}'");
    xml.split("<disk ")
        .skip(1)
        .filter_map(|d| d.split("</disk>").next())
        .find(|d| d.contains(&at))
}

/// Hot-plug XML for a volume; same driver settings as the provisioned disks.
pub fn volume_disk_xml(vol: &Volume, target: &str) -> String {
    format!(
        r#"<disk type='block' device='disk'>
  <driver name='qemu' type='raw' cache='none' io='native' discard='unmap' detect_zeroes='unmap'/>
  <source dev='{dev}'/>
  <target dev='{target}' bus='virtio'/>
  <serial>{serial}</serial>
</disk>
"#,
        dev = vol.disk().dev_path(),
        serial = vol.serial()
    )
}

/// VMs that could not take the virtio-scsi controller (no PCI slot left),
/// and when: not asked again for `FOR`.
mod no_scsi_slot {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    pub const FOR: Duration = Duration::from_secs(600);

    fn map() -> &'static Mutex<HashMap<String, Instant>> {
        static M: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
        M.get_or_init(Mutex::default)
    }

    pub fn mark(dom: &str) {
        map()
            .lock()
            .unwrap()
            .insert(dom.to_string(), Instant::now());
    }

    pub fn recent(dom: &str) -> bool {
        map()
            .lock()
            .unwrap()
            .get(dom)
            .is_some_and(|at| at.elapsed() < FOR)
    }
}

/// Hot-plug XML for a volume on the virtio-scsi controller: target `n`,
/// unit 0. The serial is the whole volume id (SCSI carries 36 characters),
/// so the guest finds it at `/dev/disk/by-id/scsi-0QEMU_QEMU_HARDDISK_<id>`.
pub fn volume_scsi_xml(vol: &Volume, target: &str, n: usize) -> String {
    format!(
        r#"<disk type='block' device='disk'>
  <driver name='qemu' type='raw' cache='none' io='native' discard='unmap' detect_zeroes='unmap'/>
  <source dev='{dev}'/>
  <target dev='{target}' bus='scsi'/>
  <serial>{serial}</serial>
  <address type='drive' controller='0' bus='0' target='{n}' unit='0'/>
</disk>
"#,
        dev = vol.disk().dev_path(),
        serial = vol.scsi_serial()
    )
}

fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines()
        .find_map(|l| l.strip_prefix(key))
        .map(|v| v.trim_start_matches(':').trim())
}

pub fn parse_nodeinfo(text: &str) -> Result<(u32, u64)> {
    let cpus = field(text, "CPU(s)").context("CPU(s) missing")?.parse()?;
    let kib: u64 = field(text, "Memory size")
        .context("Memory size missing")?
        .split_whitespace()
        .next()
        .unwrap_or("0")
        .parse()?;
    Ok((cpus, kib / 1024))
}

pub fn parse_pool_available(text: &str) -> Result<u64> {
    let bytes: u64 = field(text, "Available")
        .context("Available missing")?
        .split_whitespace()
        .next()
        .unwrap_or("0")
        .parse()?;
    Ok(bytes / (1 << 30))
}

/// Interface names from `virsh domiflist` (skips the header and `-`).
pub fn parse_domiflist(text: &str) -> Vec<String> {
    text.lines()
        .skip(2)
        .filter_map(|l| l.split_whitespace().next())
        .filter(|n| *n != "-" && !n.is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn parse_domifaddr(text: &str) -> Vec<Address> {
    text.lines()
        .filter_map(|l| {
            let cols: Vec<_> = l.split_whitespace().collect();
            let i = cols.iter().position(|c| *c == "ipv4")?;
            let ip = cols.get(i + 1)?.split('/').next()?;
            (!ip.starts_with("127.")).then(|| Address {
                kind: "InternalIP".into(),
                address: ip.into(),
            })
        })
        .collect()
}

/// An abe disk is claimed by, and connected on, the box that runs its VM.
/// Claiming one here for a VM on another box takes it from that box.
fn only_here(host: &Host) -> Result<()> {
    if !uri_is_local(&host.uri) {
        bail!(
            "host {} is another box: its own daemon claims and connects its abe disks",
            host.name
        );
    }
    Ok(())
}

/// Does this libvirt URI point at the machine xdebbied is running on?
/// `qemu:///system`, localhost, or a host that is one of our own names or
/// addresses. Used to decide whether host-local resources (the LVM thin
/// pool) describe this host.
pub fn uri_is_local(uri: &str) -> bool {
    let Some(rest) = uri.split("://").nth(1) else {
        return true;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or("")
        .trim_start_matches('[')
        .split(']')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("");
    if host.is_empty() || host == "localhost" || host.starts_with("127.") || host == "::1" {
        return true;
    }
    let mut names: Vec<String> = Vec::new();
    if let Ok(h) = hostname::get() {
        let h = h.to_string_lossy().to_string();
        names.push(h.split('.').next().unwrap_or(&h).to_string());
        names.push(h);
    }
    if let Ok(out) = std::process::Command::new("hostname").arg("-f").output() {
        names.push(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    if let Ok(out) = std::process::Command::new("ip")
        .args(["-o", "addr", "show"])
        .output()
    {
        for l in String::from_utf8_lossy(&out.stdout).lines() {
            let mut f = l.split_whitespace();
            if f.any(|w| w == "inet" || w == "inet6")
                && let Some(a) = f.next().and_then(|a| a.split('/').next())
            {
                names.push(a.to_string());
            }
        }
    }
    names.iter().any(|n| n == host)
}

impl Hypervisor for Virsh {
    async fn image_source(&self, host: &Host, image: &str) -> Result<(String, &'static str)> {
        self.find_image(host, image).await
    }
    async fn inventory(&self, host: &Host) -> Result<Capacity> {
        let (cpus, memory_mib) = parse_nodeinfo(&self.run(&host.uri, &["nodeinfo"]).await?)?;
        let _ = self
            .run(&host.uri, &["pool-refresh", &host.storage_pool])
            .await;
        let pool_free_gib = parse_pool_available(
            &self
                .run(&host.uri, &["pool-info", "--bytes", &host.storage_pool])
                .await?,
        )?;
        // With LVM configured, root disks are carved from the local thin pool
        // (see ensure_disk), not the libvirt pool -- so for *this* host the
        // thin pool's free space is the number the scheduler must see. Other
        // hosts keep the libvirt-pool figure; their LVM is not visible here.
        let disk_free_gib = match (&self.lvm, uri_is_local(&host.uri)) {
            (Some(lvm), true) => match lvm.free_gib() {
                Ok(g) => {
                    tracing::debug!(host = %host.name, lvm_free_gib = g, pool_free_gib, "using LVM free space for capacity");
                    g
                }
                Err(e) => {
                    tracing::warn!(host = %host.name, error = %e, "LVM free space unavailable; falling back to libvirt pool");
                    pool_free_gib
                }
            },
            _ => pool_free_gib,
        };
        Ok(Capacity {
            cpus,
            memory_mib,
            disk_free_gib,
        })
    }

    async fn state(&self, host: &Host, vm: &Vm) -> Result<Option<DomState>> {
        match self.run(&host.uri, &["domstate", &vm.domain_ref()]).await {
            Ok(s) => Ok(Some(match s.trim() {
                "running" => DomState::Running,
                "shut off" => DomState::Off,
                "paused" => DomState::Paused,
                _ => DomState::Other,
            })),
            Err(e)
                if e.to_string().contains("ailed to get domain")
                    || e.to_string().contains("no domain") =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    async fn abe_utilization(&self, host: &Host) -> Result<Option<AbeCapacity>> {
        let Some(server) = host.abe.as_deref() else {
            return Ok(None);
        };
        let u = self
            .abe
            .utilization(server)
            .await
            .with_context(|| format!("abe utilization on {}", host.name))?;
        let mut c = u.capacity(chrono::Utc::now());
        // cached 60 s in the client; a pre-0.4 ABE answers None
        c.tls = self.abe.features(server).await?.is_some_and(|f| f.tls);
        Ok(Some(c))
    }

    async fn refresh_endpoints(&self, host: &Host, disks: &mut Vec<Disk>) -> Result<bool> {
        only_here(host)?;
        // An abe with claims: the claim is taken here, before anything
        // connects (xdebbie#64, abe#22); its reply says where the volume
        // is. Without: `GET /id`, as before.
        let mut changed = false;
        for d in disks.iter_mut() {
            if self.nvme.connected(d.nqn()) {
                continue;
            }
            if self.abe.has(&d.server, "claim").await.unwrap_or(false) {
                let before = (d.traddr.clone(), d.port.clone());
                let takeover = self.guard.gate(&d.id)?;
                let what = format!("{} disk {}", role_word(d.role), d.id);
                self.claim(d, None, &what, takeover).await?;
                changed |= before != (d.traddr.clone(), d.port.clone());
                continue;
            }
            let e = self
                .abe
                .export(&d.server, &d.id)
                .await
                .with_context(|| format!("asking {} where {} is exported", d.server, d.id))?;
            if e.port == d.port && e.traddr == d.traddr {
                continue;
            }
            tracing::warn!(
                host = %host.name, id = %d.id,
                "abe moved {} from {}:{} to {}:{}; record updated",
                d.id, d.traddr, d.port, e.traddr, e.port
            );
            // A controller may still be retrying the old port.
            if let Err(err) = self.nvme.disconnect_force(d.nqn()).await {
                tracing::warn!(id = %d.id, "dropping the stale controller: {err:#}");
            }
            d.traddr = e.traddr;
            d.port = e.port;
            changed = true;
        }
        Ok(changed)
    }

    async fn prepare_disks(&self, host: &Host, vm: &Vm, disks: &mut Vec<Disk>) -> Result<()> {
        if vm.spec.storage != Storage::Abe {
            return Ok(());
        }
        let server = host.abe.as_deref().ok_or_else(|| {
            anyhow!(
                "host {} has no ABE ([[hosts]].abe) for storage = abe",
                host.name
            )
        })?;
        let named = self.abe.has(server, "name").await?;
        let thin = self.abe.has(server, "base").await? && self.abe.has(server, "clone").await?;
        let mk = |role: DiskRole, e: abe::Export, bytes: u64, origin: Option<String>| Disk {
            role,
            server: server.to_string(),
            traddr: e.traddr,
            port: e.port,
            id: e.id,
            bytes,
            // data disks stay blank; clones carry the image already
            populated: role == DiskRole::Data || origin.is_some(),
            origin,
        };
        if !disks.iter().any(|d| d.role == DiskRole::Root) {
            let root_bytes = abe::gib(vm.spec.disk_gib);
            if thin {
                let (b, e) = self.clone_root(host, vm, server, root_bytes).await?;
                tracing::info!(vm = %vm.spec.name, id = %e.id, base = %b, port = %e.port, existing = e.existing, "abe: root is a thin clone of the base");
                disks.push(mk(DiskRole::Root, e, root_bytes, Some(b)));
            } else {
                let e = self
                    .allocate(server, vm, DiskRole::Root, root_bytes, named)
                    .await?;
                disks.push(mk(DiskRole::Root, e, root_bytes, None));
            }
        }
        if let Some(g) = vm.spec.data_disk_gib
            && !disks.iter().any(|d| d.role == DiskRole::Data)
        {
            let bytes = abe::gib(g);
            let e = self
                .allocate(server, vm, DiskRole::Data, bytes, named)
                .await?;
            disks.push(mk(DiskRole::Data, e, bytes, None));
        }
        only_here(host)?;
        for d in disks.iter_mut() {
            let what = format!("vm {} {}", vm.spec.name, role_word(d.role));
            self.claim_connect(d, Some(vm), &what).await?;
            let dev = self
                .nvme
                .wait_dev(d, std::time::Duration::from_secs(15))
                .await?;
            if !d.populated {
                let (src, fmt) = self.base_image(host, &vm.spec.image).await?;
                tracing::info!(vm = %vm.spec.name, %src, %dev, "abe: filling root disk from base image");
                self.nvme.populate(&src, fmt, &dev).await?;
                d.populated = true;
            }
        }
        Ok(())
    }

    async fn provision(&self, host: &Host, vm: &Vm) -> Result<()> {
        tracing::info!(
            "provision called for VM: {} on host: {}",
            vm.spec.name,
            host.name
        );
        if vm.spec.storage == Storage::Abe {
            if !vm
                .disks
                .iter()
                .any(|d| d.role == DiskRole::Root && d.populated)
            {
                bail!("abe root disk not prepared yet");
            }
            only_here(host)?;
            self.ensure_connected(vm).await?;
        }
        self.ensure_disk(host, vm).await?;
        self.ensure_seed(host, vm).await?;
        self.ensure_data_disk(host, vm).await?;
        if self.state(host, vm).await?.is_none() {
            let f = tempfile::Builder::new().suffix(".xml").tempfile()?;
            let vg = self.lvm.as_ref().map(|l| l.vg_name());
            let mtu = self.overlay.mtu_for(&host.bridge);
            let storage = storage_nic(self.network.as_ref(), host, vm);
            tokio::fs::write(f.path(), domain_xml(host, vm, vg, mtu, storage.as_ref())).await?;
            self.run(&host.uri, &["define", p(f.path())]).await?;
            self.run(&host.uri, &["autostart", &vm.domain_ref()])
                .await?;
        }
        Ok(())
    }

    async fn start(&self, host: &Host, vm: &Vm) -> Result<()> {
        if vm.spec.storage == Storage::Abe {
            only_here(host)?;
            self.ensure_connected(vm).await?;
        }
        // Idempotent: a VM that is already up (started by hand, by libvirt
        // autostart, or by a reconcile that lost its reply) must not wedge
        // in Provisioning with "Domain is already active".
        self.rename_if_off(host, vm).await?;
        match self.run(&host.uri, &["start", &vm.domain_ref()]).await {
            Ok(_) => Ok(()),
            Err(e) if e.to_string().contains("already active") => Ok(()),
            Err(e) => Err(e),
        }
    }
    async fn shutdown(&self, host: &Host, vm: &Vm, force: bool) -> Result<()> {
        let cmd = if force { "destroy" } else { "shutdown" };
        self.run(&host.uri, &[cmd, &vm.domain_ref()])
            .await
            .map(drop)
    }
    async fn reboot(&self, host: &Host, vm: &Vm) -> Result<()> {
        self.run(&host.uri, &["reboot", &vm.domain_ref()])
            .await
            .map(drop)
    }

    /// Power off and undefine the domain, delete its seed, then delete the
    /// VM's disks or, with `keep_disks`, keep them under `Vm::kept_name`.
    /// Every step is safe to repeat: the reconciler calls this until it
    /// succeeds.
    async fn destroy(&self, host: &Host, vm: &Vm) -> Result<()> {
        self.undefine(host, vm).await?;
        // Made from the spec; nothing in it is worth keeping.
        self.delete_vol(host, &Self::seed_vol(vm)).await?;
        if vm.keep_disks {
            self.keep_local_disks(host, vm).await?;
            self.keep_abe_disks(vm).await
        } else {
            self.remove_local_disks(host, vm).await?;
            self.release_disks(vm).await
        }
    }

    async fn copy_volume(
        &self,
        host: &Host,
        vm: &Vm,
        vol: &Volume,
        target: &str,
    ) -> Result<Option<String>> {
        let to = vol.moving.as_ref().context("not being moved")?;
        self.copy_step(host, Some(vm), &vm.domain_ref(), target, to)
            .await
    }

    async fn attach_volume(&self, host: &Host, vm: &Vm, vol: &Volume) -> Result<String> {
        if !uri_is_local(&host.uri) {
            bail!(
                "attaching volumes on remote host {} is not supported yet (needs nvme connect there)",
                host.name
            );
        }
        let mut d = vol.disk();
        let what = format!(
            "volume {} of vm {}",
            if vol.name.is_empty() {
                &vol.id
            } else {
                &vol.name
            },
            vm.spec.name
        );
        self.claim_connect(&mut d, Some(vm), &what).await?;
        let dev = self
            .nvme
            .wait_dev(&d, std::time::Duration::from_secs(15))
            .await?;
        let dom = vm.domain_ref();
        let blk = parse_domblklist(&self.run(&host.uri, &["domblklist", &dom]).await?);
        let switched = self.settle(host, Some(vm), &dom, &blk, vol).await?;
        if let Some(s) = vol.spare.as_ref().filter(|s| !s.free) {
            self.let_go(&s.disk).await?;
        }
        if let Some(t) = switched {
            return Ok(t);
        }
        if let Some((t, _)) = blk.iter().find(|(_, src)| *src == dev) {
            // Plugged in already: the guest sees the size the volume has now
            // (a grow: `POST /volumes/{id}/grow` raised `vol.bytes`).
            self.sync_volume_size(host, &dom, t, &dev, vol).await?;
            return Ok(t.clone());
        }
        let used: Vec<String> = blk.into_iter().map(|(t, _)| t).collect();
        // On the virtio-scsi controller when the VM has one or can be given
        // one (a VM defined before it was in the definition gets it hot-added,
        // which takes its last PCI slot once); else as before, one virtio-blk
        // disk per PCI slot.
        let xml = if self.ensure_scsi_controller(host, &dom).await {
            let (target, n) = free_scsi_target(&used)
                .ok_or_else(|| anyhow!("all {SCSI_MAX_TARGET} SCSI targets on {dom} are in use"))?;
            (target.clone(), volume_scsi_xml(vol, &target, n))
        } else {
            let target =
                free_target(&used).ok_or_else(|| anyhow!("no free virtio slot on {dom}"))?;
            (target.clone(), volume_disk_xml(vol, &target))
        };
        let (target, xml) = xml;
        let f = tempfile::Builder::new().suffix(".xml").tempfile()?;
        tokio::fs::write(f.path(), xml).await?;
        self.run(
            &host.uri,
            &["attach-device", &dom, p(f.path()), "--persistent"],
        )
        .await
        .with_context(|| format!("hot-plugging {} into {dom}", vol.id))?;
        tracing::info!(vm = %vm.spec.name, volume = %vol.id, %target, "attached volume");
        Ok(target)
    }

    async fn move_out(
        &self,
        host: &Host,
        vm: &Vm,
        vols: &[Volume],
        state: &std::path::Path,
    ) -> Result<crate::fenced::Pins> {
        if !uri_is_local(&host.uri) {
            bail!("moving VMs off remote host {} is not supported", host.name);
        }
        let d = vm.domain_ref();
        let disks: Vec<Disk> = vm
            .disks
            .iter()
            .cloned()
            .chain(vols.iter().map(|v| v.disk()))
            .collect();
        if let Some(dir) = state.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        let _ = tokio::fs::remove_file(state).await;
        // 1. pause
        match self.run(&host.uri, &["suspend", &d]).await {
            Ok(_) => {}
            Err(e) if e.to_string().contains("not running") => {}
            Err(e) => return Err(e.context(format!("pausing {}", vm.spec.name))),
        }
        tracing::info!(vm = %vm.spec.name, "move: paused");
        // 2. sync: what the paused guest wrote is on its way to abe; flush
        // every abe device it has so it is there before anything moves.
        let flushed = async {
            for disk in &disks {
                let dev = disk.dev_path();
                let out = tokio::process::Command::new("blockdev")
                    .args(["--flushbufs", &dev])
                    .output()
                    .await
                    .with_context(|| format!("blockdev --flushbufs {dev}"))?;
                if !out.status.success() {
                    bail!(
                        "blockdev --flushbufs {dev}: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    );
                }
            }
            Ok(())
        }
        .await;
        // 3. save its memory; the domain stops
        let saved = match flushed {
            Ok(()) => self
                .run(&host.uri, &["save", &d, p(state), "--paused"])
                .await
                .map(drop),
            Err(e) => Err(e),
        };
        if let Err(e) = saved {
            let _ = self.run(&host.uri, &["resume", &d]).await;
            let _ = tokio::fs::remove_file(state).await;
            return Err(e.context(format!("saving {} (resumed it here)", vm.spec.name)));
        }
        tracing::info!(vm = %vm.spec.name, state = %state.display(), "move: synced and saved");
        self.run(&host.uri, &["undefine", &d, "--nvram"])
            .await
            .with_context(|| format!("undefining {}", vm.spec.name))?;
        // 4a. the source's half of moving the fences: release each claim
        // and hand off the epoch it was released at
        let mut pins = crate::fenced::Pins::new();
        for disk in &disks {
            self.nvme
                .disconnect(disk.nqn())
                .await
                .with_context(|| format!("disconnecting {}", disk.id))?;
            self.guard.forget(&disk.id);
            if let Some(epoch) = self.release_claim(disk).await {
                pins.insert(disk.id.clone(), epoch);
            }
        }
        tracing::info!(vm = %vm.spec.name, disks = disks.len(), pinned = pins.len(), "move: disconnected and released");
        Ok(pins)
    }

    async fn move_in(
        &self,
        host: &Host,
        vm: &Vm,
        vols: &[Volume],
        pins: &crate::fenced::Pins,
        state: &std::path::Path,
    ) -> Result<()> {
        if !uri_is_local(&host.uri) {
            bail!("moving VMs onto remote host {} is not supported", host.name);
        }
        let d = vm.domain_ref();
        self.guard.pin(pins);
        let r = async {
            // 4b. move the fences: claim and connect every abe disk here
            // (provision does the VM's own, then defines the domain)
            self.provision(host, vm).await?;
            for v in vols {
                let mut disk = v.disk();
                let what = format!("volume {} of vm {}", v.id, vm.spec.name);
                self.claim_connect(&mut disk, Some(vm), &what).await?;
                self.nvme
                    .wait_dev(&disk, std::time::Duration::from_secs(15))
                    .await?;
            }
            let saved = self
                .run(
                    &host.uri,
                    &["save-image-dumpxml", p(state), "--security-info"],
                )
                .await?;
            let seed = Self::seed_vol(vm);
            let seed_path = self
                .run(
                    &host.uri,
                    &["vol-path", "--pool", &host.storage_pool, &seed],
                )
                .await
                .ok()
                .map(|s| s.trim().to_string());
            // provision defined the domain (off) under this host's name;
            // the restore needs the image's name on it.
            if let Some(name) = xml_name(&saved) {
                let have = self.run(&host.uri, &["domname", &d]).await?;
                if have.trim() != name {
                    self.run(&host.uri, &["domrename", &d, &name]).await?;
                }
            }
            let xml = move_xml(&saved, &seed, seed_path.as_deref());
            let f = tempfile::Builder::new().suffix(".xml").tempfile()?;
            tokio::fs::write(f.path(), xml).await?;
            self.run(
                &host.uri,
                &["restore", p(state), "--xml", p(f.path()), "--paused"],
            )
            .await?;
            anyhow::Ok(())
        }
        .await;
        self.guard.unpin(pins.keys().cloned());
        if let Err(e) = r {
            // Nothing runs here yet: undo, so the source can take it back.
            if self.state(host, vm).await.ok().flatten() == Some(DomState::Off) {
                let _ = self.run(&host.uri, &["undefine", &d, "--nvram"]).await;
            }
            for disk in vm
                .disks
                .iter()
                .cloned()
                .chain(vols.iter().map(|v| v.disk()))
            {
                if self.nvme.disconnect(disk.nqn()).await.is_ok() {
                    self.guard.forget(&disk.id);
                    self.release_claim(&disk).await;
                }
            }
            return Err(e.context(format!("moving {} in", vm.spec.name)));
        }
        tracing::info!(vm = %vm.spec.name, host = %host.name, "move: fences moved, restored paused");
        // 5. unpause
        self.run(&host.uri, &["resume", &d])
            .await
            .with_context(|| format!("resuming {} (it is here, paused)", vm.spec.name))?;
        let _ = tokio::fs::remove_file(state).await;
        tracing::info!(vm = %vm.spec.name, host = %host.name, "move: running");
        Ok(())
    }

    async fn move_done(&self, host: &Host, vm: &Vm, state: &std::path::Path) -> Result<()> {
        let _ = tokio::fs::remove_file(state).await;
        let seed = Self::seed_vol(vm);
        if self.vol_exists(host, &seed).await {
            let _ = self
                .run(
                    &host.uri,
                    &["vol-delete", "--pool", &host.storage_pool, &seed],
                )
                .await;
        }
        Ok(())
    }

    async fn detach_volume(&self, host: &Host, vol: &Volume, att: &Attachment) -> Result<()> {
        size_sync::forget(&vol.id);
        if !uri_is_local(&host.uri) {
            bail!(
                "detaching volumes on remote host {} is not supported yet",
                host.name
            );
        }
        let dev = vol.disk().dev_path();
        // The domain may have been deleted already; then there is nothing to unplug.
        let doms = self.run(&host.uri, &["list", "--all", "--name"]).await?;
        for dom in doms.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let now = parse_domblklist(&self.run(&host.uri, &["domblklist", dom]).await?);
            let saved = parse_domblklist(
                &self
                    .run(&host.uri, &["domblklist", dom, "--inactive"])
                    .await?,
            );
            self.settle(host, None, dom, &now, vol).await?;
            if vol.moving.is_some()
                && let Some((t, _)) = now.iter().find(|(_, src)| *src == dev)
            {
                self.stop_copy(host, dom, t).await?;
            }
            for (t, how) in unplug_steps(&now, &saved, &dev) {
                self.run(&host.uri, &["detach-disk", dom, &t, how])
                    .await
                    .with_context(|| format!("unplugging {} ({t}) from {dom}", vol.id))?;
                tracing::info!(vm = %att.vm, volume = %vol.id, target = %t, "detached volume");
            }
        }
        if let Some(d) = vol.other_disk() {
            self.let_go(d).await?;
        }
        self.nvme.disconnect(vol.disk().nqn()).await?;
        self.guard.forget(&vol.disk().id);
        // Let the box its next VM is on take it (abe >= 0.13).
        self.release_claim(&vol.disk()).await;
        Ok(())
    }

    async fn tap_owners(&self, host: &Host) -> Result<HashMap<String, String>> {
        let names = self.run(&host.uri, &["list", "--name"]).await?;
        let mut map = HashMap::new();
        for dom in names.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let out = match self.run(&host.uri, &["domiflist", dom]).await {
                Ok(o) => o,
                Err(_) => continue,
            };
            for tap in parse_domiflist(&out) {
                map.insert(tap, dom.to_string());
            }
        }
        Ok(map)
    }

    async fn addresses(&self, host: &Host, vm: &Vm) -> Result<Vec<Address>> {
        for src in ["agent", "arp", "lease"] {
            if let Ok(out) = self
                .run(&host.uri, &["domifaddr", &vm.domain_ref(), "--source", src])
                .await
            {
                let a = parse_domifaddr(&out);
                if !a.is_empty() {
                    return Ok(a);
                }
            }
        }
        Ok(vec![])
    }

    /// Live migration with incremental storage copy. Base images exist on
    /// every host, so only the overlay and seed travel over the wire.
    async fn migrate(&self, src: &Host, dst: &Host, vm: &Vm) -> Result<()> {
        if vm.spec.storage == Storage::Abe {
            // The volumes are reachable from any host, but attaching them
            // there means running nvme on the destination, which this
            // driver cannot do for a remote host yet.
            bail!(
                "live migration of abe-backed VMs is not supported yet (needs nvme connect on {})",
                dst.name
            );
        }
        if src.storage_pool != dst.storage_pool || src.bridge != dst.bridge {
            bail!(
                "migration requires matching pool and bridge names on {} and {}",
                src.name,
                dst.name
            );
        }
        self.ensure_disk(dst, vm).await?;
        self.ensure_seed(dst, vm).await?;
        self.ensure_data_disk(dst, vm).await?;
        self.run(
            &src.uri,
            &[
                "migrate",
                "--live",
                "--persistent",
                "--undefinesource",
                "--copy-storage-inc",
                "--verbose",
                "--dname",
                &vm.system_name(&dst.name),
                &vm.domain_ref(),
                &dst.uri,
            ],
        )
        .await?;
        // Every disk travelled with the VM, the data disk too; what stays
        // here is a stale copy a new VM of the same name would pick up.
        let vols = [Self::disk_vol(vm), Self::data_vol(vm), Self::seed_vol(vm)];
        for vol in vols {
            let _ = self
                .run(&src.uri, &["vol-delete", "--pool", &src.storage_pool, &vol])
                .await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod move_tests {
    use super::{move_xml, parse_domblklist, unplug_steps, xml_name};

    /// A VM moved here: its definition has only the root disk and the seed.
    #[test]
    fn unplugs_a_disk_from_where_it_is() {
        let now =
            parse_domblklist(" vda /dev/root\n sda seed.iso\n sdb /dev/vol1\n sdc /dev/vol2\n");
        let moved = parse_domblklist(" vda /dev/root\n sda seed.iso\n");
        let step = |t: &str, how| vec![(t.to_string(), how)];
        assert_eq!(
            unplug_steps(&now, &now, "/dev/vol1"),
            step("sdb", "--persistent")
        );
        assert_eq!(
            unplug_steps(&now, &moved, "/dev/vol1"),
            step("sdb", "--live")
        );
        assert_eq!(
            unplug_steps(&moved, &now, "/dev/vol1"),
            step("sdb", "--config")
        );
        assert!(unplug_steps(&moved, &moved, "/dev/vol1").is_empty());
        // another name in the definition: each by its own
        let other = parse_domblklist(" sdb /dev/vol2\n sdc /dev/vol1\n");
        assert_eq!(
            unplug_steps(&now, &other, "/dev/vol1"),
            [
                ("sdb".to_string(), "--live"),
                ("sdc".to_string(), "--config")
            ]
        );
    }

    #[test]
    fn keeps_the_name_and_repoints_the_seed_only() {
        let saved = "<domain type='kvm'>\n  <name>w10-md-simplyaviary-AAAA</name>\n  <uuid>u</uuid>\n    <disk type='file' device='cdrom'>\n      <source file='/srv/pool/vm1-seed.iso'/>\n    </disk>\n    <disk type='block' device='disk'>\n      <source dev='/dev/disk/by-id/nvme-uuid.x'/>\n    </disk>\n</domain>\n";
        let out = move_xml(saved, "vm1-seed.iso", Some("/var/lib/pool/vm1-seed.iso"));
        // virsh restore refuses a name that differs from the image's
        assert!(out.contains("  <name>w10-md-simplyaviary-AAAA</name>"));
        assert_eq!(xml_name(&out).as_deref(), Some("w10-md-simplyaviary-AAAA"));
        assert!(out.contains("      <source file='/var/lib/pool/vm1-seed.iso'/>"));
        assert!(out.contains("<source dev='/dev/disk/by-id/nvme-uuid.x'/>"));
        // no seed path known: the seed line stays
        let keep = move_xml(saved, "vm1-seed.iso", None);
        assert!(keep.contains("/srv/pool/vm1-seed.iso"));
    }
}

#[cfg(test)]
mod locality_tests {
    use super::uri_is_local;

    #[test]
    fn local_forms() {
        assert!(uri_is_local("qemu:///system"));
        assert!(uri_is_local("qemu+tls://localhost/system"));
        assert!(uri_is_local("qemu+tcp://127.0.0.1:16509/system"));
        let short = hostname::get().unwrap().to_string_lossy().to_string();
        assert!(uri_is_local(&format!("qemu+ssh://root@{}/system", short)));
    }

    #[test]
    fn remote_forms() {
        assert!(!uri_is_local("qemu+tls://203.0.113.9/system"));
        assert!(!uri_is_local(
            "qemu+ssh://root@not-this-host.invalid/system"
        ));
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn domblkinfo_capacity_is_read_in_bytes() {
        let out = "Capacity:       2147483648\nAllocation:     0\nPhysical:       2147483648\n";
        assert_eq!(parse_domblkinfo_capacity(out), Some(2 << 30));
        assert_eq!(parse_domblkinfo_capacity("Allocation: 1\n"), None);
    }

    #[test]
    fn host_block_size_follows_the_by_id_link_to_sysfs() {
        let d = tempfile::tempdir().unwrap();
        let sys = d.path().join("sys");
        std::fs::create_dir_all(sys.join("nvme3n1")).unwrap();
        std::fs::write(sys.join("nvme3n1").join("size"), "4194304\n").unwrap();
        let dev = d.path().join("nvme3n1");
        std::fs::write(&dev, "").unwrap();
        let link = d.path().join("nvme-uuid.x");
        std::os::unix::fs::symlink(&dev, &link).unwrap();
        assert_eq!(
            host_block_bytes(&sys, link.to_str().unwrap()).unwrap(),
            2 << 30
        );
        assert!(host_block_bytes(&sys, "/no/such/dev").is_err());
    }

    #[test]
    fn size_sync_remembers_until_forgotten() {
        size_sync::record("vol-a", 5);
        assert_eq!(size_sync::seen("vol-a"), Some(5));
        size_sync::forget("vol-a");
        assert_eq!(size_sync::seen("vol-a"), None);
    }

    use super::*;

    #[test]
    fn parses_nodeinfo() {
        let t = "CPU model:           x86_64\nCPU(s):              32\nMemory size:         131072000 KiB\n";
        assert_eq!(parse_nodeinfo(t).unwrap(), (32, 128000));
    }
    #[test]
    fn parses_pool() {
        assert_eq!(
            parse_pool_available("Name: default\nAvailable:      1099511627776\n").unwrap(),
            1024
        );
    }
    #[test]
    fn parses_domblklist_and_picks_a_free_slot() {
        let t = " Target   Source\n---------------------------------------------\n vda      /dev/timesink-vg/node0-root\n vdc      /dev/disk/by-id/nvme-uuid.0123\n sda      -\n";
        let blk = parse_domblklist(t);
        assert_eq!(
            blk,
            vec![
                ("vda".to_string(), "/dev/timesink-vg/node0-root".to_string()),
                (
                    "vdc".to_string(),
                    "/dev/disk/by-id/nvme-uuid.0123".to_string()
                ),
                ("sda".to_string(), "-".to_string()),
            ]
        );
        let used: Vec<String> = blk.into_iter().map(|(t, _)| t).collect();
        assert_eq!(free_target(&used).as_deref(), Some("vdd"));
        assert_eq!(free_target(&[]).as_deref(), Some("vdc"));
    }

    #[test]
    fn scsi_targets_go_past_z_and_skip_the_cdrom() {
        assert_eq!(scsi_name(1), "sdb");
        assert_eq!(scsi_name(25), "sdz");
        assert_eq!(scsi_name(26), "sdaa");
        assert_eq!(scsi_name(51), "sdaz");
        assert_eq!(scsi_name(52), "sdba");
        assert_eq!(scsi_name(SCSI_MAX_TARGET), "sdiv");
        let names: std::collections::BTreeSet<String> =
            (1..=SCSI_MAX_TARGET).map(scsi_name).collect();
        assert_eq!(names.len(), SCSI_MAX_TARGET, "all distinct");
        assert!(!names.contains("sda"), "sda is the seed CD-ROM");
        let used = vec!["sda".to_string(), "sdb".to_string(), "vdc".to_string()];
        assert_eq!(free_scsi_target(&used), Some(("sdc".to_string(), 2)));
        let all: Vec<String> = (1..=SCSI_MAX_TARGET).map(scsi_name).collect();
        assert_eq!(free_scsi_target(&all), None);
    }

    #[test]
    fn new_domains_carry_the_scsi_controller() {
        let host: Host =
            serde_json::from_value(serde_json::json!({"name": "a", "uri": "test:///"})).unwrap();
        let vm: Vm = serde_json::from_value(serde_json::json!({
            "id": "6ba7b810-9dad-11d1-80b4-00c04fd430c8",
            "spec": {"name": "x", "vcpus": 1, "memoryMib": 512, "diskGib": 8, "image": "img"},
            "phase": "Pending", "power": "On",
            "created": "2026-01-01T00:00:00Z", "updated": "2026-01-01T00:00:00Z"
        }))
        .unwrap();
        let xml = domain_xml(&host, &vm, None, None, None);
        assert!(has_scsi_controller(&xml), "{xml}");
        assert_eq!(xml.matches("model='virtio-scsi'").count(), 1);
        assert!(!has_scsi_controller("<domain><devices/></domain>"));
    }
    #[test]
    fn volume_hotplug_xml_carries_the_serial() {
        let now = chrono::Utc::now();
        let v = Volume {
            id: "0123456789abcdef0123456789abcdef".into(),
            name: "pv".into(),
            server: "http://10.22.0.1".into(),
            traddr: "10.22.0.1".into(),
            port: "44002".into(),
            bytes: 1,
            perf: None,
            attach_to: None,
            attached: None,
            message: None,
            deleting: false,
            disk_id: None,
            moving: None,
            spare: None,
            created: now,
            updated: now,
        };
        let x = volume_disk_xml(&v, "vdc");
        assert!(x.contains(
            "<source dev='/dev/disk/by-id/nvme-uuid.01234567-89ab-cdef-0123-456789abcdef'/>"
        ));
        assert!(x.contains("<target dev='vdc' bus='virtio'/>"));
        assert!(x.contains("<serial>0123456789abcdef0123</serial>"));
        assert!(x.contains("discard='unmap'"));

        let s = volume_scsi_xml(&v, "sdc", 2);
        assert!(s.contains("<target dev='sdc' bus='scsi'/>"), "{s}");
        assert!(
            s.contains("<serial>0123456789abcdef0123456789abcdef</serial>"),
            "{s}"
        );
        assert!(s.contains("<address type='drive' controller='0' bus='0' target='2' unit='0'/>"));
        assert!(s.contains("discard='unmap'"));
        assert_eq!(
            v.scsi_guest_dev_path(),
            "/dev/disk/by-id/scsi-0QEMU_QEMU_HARDDISK_0123456789abcdef0123456789abcdef"
        );
    }
    #[test]
    fn parses_ifaddr() {
        let t = " Name       MAC address          Protocol     Address\n-----\n lo  00:00:00:00:00:00 ipv4 127.0.0.1/8\n enp1s0 52:54:00:aa:bb:cc ipv4 10.0.0.50/24\n - - ipv6 fe80::1/64\n";
        assert_eq!(
            parse_domifaddr(t),
            vec![Address {
                kind: "InternalIP".into(),
                address: "10.0.0.50".into()
            }]
        );
    }

    #[test]
    fn domain_xml_uses_by_id_block_devices_for_abe_disks() {
        let host: Host =
            serde_json::from_value(serde_json::json!({"name": "a", "uri": "test:///"})).unwrap();
        let mut vm: Vm = serde_json::from_value(serde_json::json!({
            "id": "6ba7b810-9dad-11d1-80b4-00c04fd430c8",
            "spec": {"name": "x", "vcpus": 1, "memoryMib": 512, "diskGib": 8, "image": "img",
                     "dataDiskGib": 4, "storage": "abe"},
            "phase": "Pending", "power": "On",
            "created": "2026-01-01T00:00:00Z", "updated": "2026-01-01T00:00:00Z"
        }))
        .unwrap();
        let mk = |role: DiskRole, id: &str| Disk {
            role,
            server: "http://10.22.0.1:80".into(),
            traddr: "10.22.0.1".into(),
            port: "44001".into(),
            id: id.into(),
            bytes: 1,
            populated: true,
            origin: None,
        };
        vm.disks = vec![
            mk(DiskRole::Root, "0123456789abcdef0123456789abcdef"),
            mk(DiskRole::Data, "fedcba9876543210fedcba9876543210"),
        ];
        let xml = domain_xml(&host, &vm, Some("vg-that-must-be-ignored"), None, None);
        assert_eq!(
            xml.matches("model='pcie-root-port'").count(),
            HOTPLUG_ROOT_PORTS
        );
        assert!(xml.contains(
            "<source dev='/dev/disk/by-id/nvme-uuid.01234567-89ab-cdef-0123-456789abcdef'/>"
        ));
        assert!(xml.contains(
            "<source dev='/dev/disk/by-id/nvme-uuid.fedcba98-7654-3210-fedc-ba9876543210'/>"
        ));
        assert!(xml.contains("<target dev='vda'"));
        assert!(xml.contains("<target dev='vdb'"));
        assert!(!xml.contains("vg-that-must-be-ignored"));
    }

    /// A host with `storage_bridge` and `[network] storage_cidr` gives its
    /// VMs a second NIC there with a static address and no route; without
    /// either, nothing changes.
    #[test]
    fn storage_bridge_adds_a_second_nic() {
        let mut host: Host = serde_json::from_value(
            serde_json::json!({"name": "a", "uri": "test:///", "abe": "https://10.22.0.1:2"}),
        )
        .unwrap();
        let mut vm: Vm = serde_json::from_value(serde_json::json!({
            "id": "6ba7b810-9dad-11d1-80b4-00c04fd430c8",
            "spec": {"name": "x", "vcpus": 1, "memoryMib": 512, "diskGib": 8, "image": "img"},
            "phase": "Pending", "power": "On",
            "created": "2026-01-01T00:00:00Z", "updated": "2026-01-01T00:00:00Z"
        }))
        .unwrap();
        vm.ip = Some("10.23.0.21".parse().unwrap());
        let mut net: crate::dhcp::NetworkConfig =
            toml::from_str("cidr = \"10.23.0.0/16\"").unwrap();

        assert_eq!(storage_nic(Some(&net), &host, &vm), None, "no storage_cidr");
        net.storage_cidr = Some("10.24.0.0/16".parse().unwrap());
        assert_eq!(
            storage_nic(Some(&net), &host, &vm),
            None,
            "host has no storage bridge"
        );
        host.storage_bridge = Some("virbr-abe".into());
        let nic = storage_nic(Some(&net), &host, &vm).unwrap();
        assert_eq!(nic.ip, "10.24.0.21".parse::<std::net::Ipv4Addr>().unwrap());
        assert_eq!(nic.mac, "52:54:24:6b:a7:b8");
        assert_ne!(nic.mac, vm.mac());

        let xml = domain_xml(&host, &vm, None, None, Some(&nic));
        assert_eq!(xml.matches("<interface type='bridge'>").count(), 2);
        assert!(xml.contains("<source bridge='virbr-abe'/>"));
        assert!(xml.contains("<mac address='52:54:24:6b:a7:b8'/>"));
        assert_eq!(
            domain_xml(&host, &vm, None, None, None)
                .matches("<interface type='bridge'>")
                .count(),
            1
        );

        let nc = network_config(&vm, None, Some(&nic));
        let st = &nc[nc.find("  storage:").expect(&nc)..];
        assert!(st.contains("macaddress: \"52:54:24:6b:a7:b8\""), "{nc}");
        assert!(st.contains("addresses: [\"10.24.0.21/16\"]"), "{nc}");
        assert!(st.contains("dhcp4: false"), "{nc}");
        // one route only: abe's own address via the host's storage address
        assert!(
            st.contains("routes:\n      - to: \"10.22.0.1/32\"\n        via: \"10.24.0.1\"\n"),
            "{nc}"
        );
        assert_eq!(st.matches("- to:").count(), 1, "{nc}");
        assert!(
            !st.contains("default") && !st.contains("gateway") && !st.contains("nameservers"),
            "{nc}"
        );
        assert!(!network_config(&vm, None, None).contains("storage"));
    }
}

#[cfg(test)]
mod keep_tests {
    use super::Virsh;
    use xdebbie_core::Vm;

    fn vm(name: &str, id: &str) -> Vm {
        serde_json::from_value(serde_json::json!({
            "id": id, "phase": "Deleting", "power": "Off",
            "spec": {"name": name, "vcpus": 1, "memoryMib": 512, "diskGib": 8, "image": "img"},
            "created": "2026-12-08T00:00:00Z", "updated": "2026-12-08T00:00:00Z"
        }))
        .unwrap()
    }

    /// Both pool disks are deleted or kept, the raw data disk too, and a
    /// kept disk's name is one no later VM of the same name looks for.
    #[test]
    fn kept_pool_disks_take_a_name_no_new_vm_uses() {
        let old = vm("web1", "06a27c90-3517-4d5d-a41a-6e232b58b152");
        let id = "06a27c90-3517-4d5d-a41a-6e232b58b152";
        assert_eq!(
            Virsh::pool_disks(&old),
            [
                ("web1.qcow2".into(), format!("web1-kept-{id}.qcow2")),
                ("web1-data.raw".into(), format!("web1-kept-{id}-data.raw")),
            ]
        );
        let new = vm("web1", "fbffbf00-0000-4000-8000-0000000000ff");
        let wanted: Vec<String> = Virsh::pool_disks(&new)
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        for (_, kept) in Virsh::pool_disks(&old) {
            assert!(!wanted.contains(&kept), "{kept}");
        }
        assert_ne!(old.kept_name(), new.kept_name());
    }
}
