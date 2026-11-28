// SPDX-License-Identifier: GPL-3.0-or-later
//! What is really out there under the simulated cluster: every box's
//! libvirt (which domains are defined and running), the NVMe connections
//! of standalone volumes, and a log of every hypervisor op and who asked
//! for it. The invariants judge the daemons against this, not against
//! what their stores believe.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Result, bail};
use uuid::Uuid;
use xdebbie_core::{Address, Attachment, Capacity, Host, Vm, Volume};

use crate::{
    discovery::sim::Lan,
    libvirt::{DomState, Hypervisor},
};

#[derive(Default)]
pub struct World {
    /// box name -> VM ids defined / running there.
    pub defined: BTreeMap<String, BTreeSet<Uuid>>,
    pub running: BTreeMap<String, BTreeSet<Uuid>>,
    /// VM id -> name, for messages.
    pub names: BTreeMap<Uuid, String>,
    /// Volume id -> boxes that hold an NVMe connection to it.
    pub connected: BTreeMap<String, BTreeSet<String>>,
    /// abe's claims (abe >= 0.10, xdebbie #70): volume id -> the box that
    /// holds it. Taken before a connect, refused while another box holds
    /// it, kept across a detach.
    pub claims: BTreeMap<String, String>,
    /// Volume id -> (box, VM) it is plugged into: a running guest holds
    /// the namespace open, so the NVMe watch leaves it.
    pub plugged: BTreeMap<String, (String, Uuid)>,
    /// (caller, target box index) -> last successful inventory, by the
    /// caller's own call (the only way a box "reaches" another).
    pub reached: BTreeMap<(usize, usize), Duration>,
    /// Things that went wrong the moment they happened (a start beside a
    /// running copy, an op for another box's host on this box's libvirt).
    pub incidents: Vec<(Duration, &'static str, String, Option<Uuid>)>,
}

impl World {
    pub fn name(&self, id: &Uuid) -> String {
        self.names
            .get(id)
            .cloned()
            .unwrap_or_else(|| id.to_string())
    }

    /// Boxes running VM `id`.
    pub fn running_on(&self, id: &Uuid) -> Vec<String> {
        self.running
            .iter()
            .filter(|(_, s)| s.contains(id))
            .map(|(b, _)| b.clone())
            .collect()
    }

    /// VMs running on more than one box.
    pub fn twins(&self) -> Vec<(Uuid, Vec<String>)> {
        let mut seen = BTreeMap::<Uuid, Vec<String>>::new();
        for (b, doms) in &self.running {
            for d in doms {
                seen.entry(*d).or_default().push(b.clone());
            }
        }
        seen.into_iter().filter(|(_, b)| b.len() > 1).collect()
    }

    /// A box loses power: nothing runs there any more.
    pub fn power_off(&mut self, on: &str) {
        self.running.remove(on);
    }

    /// The OOM killer takes one domain.
    pub fn crash(&mut self, on: &str, id: &Uuid) {
        if let Some(s) = self.running.get_mut(on) {
            s.remove(id);
        }
    }
}

/// One box's libvirt. Whatever host record it is handed, it acts on this
/// box, as `qemu:///system` does: so a record of another box driven here
/// is the split brain of xdebbie#64, and is logged as an incident.
#[derive(Clone)]
pub struct SimLibvirt {
    pub me: String,
    pub idx: usize,
    /// `Some(idx)`: this is the box's own reconciler's local hypervisor
    /// (the caller is this box). `None`: behind the agent router, where
    /// the link logged the caller already.
    pub caller: Option<usize>,
    pub world: Arc<Mutex<World>>,
    pub lan: Lan,
}

impl SimLibvirt {
    fn note(&self, w: &mut World, host: &Host, op: &'static str, vm: Option<&Vm>) {
        let at = self.lan.now();
        if let Some(vm) = vm {
            w.names.insert(vm.id, vm.spec.name.clone());
        }
        if host.name != self.me {
            w.incidents.push((
                at,
                "wrong_libvirt",
                format!(
                    "{op} for host {}'s record{} ran on {}'s own libvirt",
                    host.name,
                    vm.map(|v| format!(" (vm {})", v.spec.name))
                        .unwrap_or_default(),
                    self.me
                ),
                vm.map(|v| v.id),
            ));
        }
    }

    fn has(&self, running: bool, vm: &Vm) -> bool {
        let w = self.world.lock().unwrap();
        let m = if running { &w.running } else { &w.defined };
        m.get(&self.me).is_some_and(|d| d.contains(&vm.id))
    }
}

impl Hypervisor for SimLibvirt {
    async fn inventory(&self, host: &Host) -> Result<Capacity> {
        if host.name != self.me {
            // A box's libvirt answers for itself only; reading another
            // box's record here proves nothing about that box.
            let mut w = self.world.lock().unwrap();
            self.note(&mut w, host, "inventory", None);
        } else if let Some(c) = self.caller {
            let at = self.lan.now();
            self.world.lock().unwrap().reached.insert((c, self.idx), at);
        }
        Ok(Capacity {
            cpus: 16,
            memory_mib: 65536,
            disk_free_gib: 500,
        })
    }
    async fn state(&self, _: &Host, vm: &Vm) -> Result<Option<DomState>> {
        Ok(if self.has(true, vm) {
            Some(DomState::Running)
        } else if self.has(false, vm) {
            Some(DomState::Off)
        } else {
            None
        })
    }
    async fn provision(&self, host: &Host, vm: &Vm) -> Result<()> {
        let mut w = self.world.lock().unwrap();
        self.note(&mut w, host, "provision", Some(vm));
        w.defined.entry(self.me.clone()).or_default().insert(vm.id);
        Ok(())
    }
    async fn start(&self, host: &Host, vm: &Vm) -> Result<()> {
        let mut w = self.world.lock().unwrap();
        self.note(&mut w, host, "start", Some(vm));
        let elsewhere: Vec<String> = w
            .running_on(&vm.id)
            .into_iter()
            .filter(|b| *b != self.me)
            .collect();
        if !elsewhere.is_empty() {
            let at = self.lan.now();
            w.incidents.push((
                at,
                "no_twins",
                format!(
                    "vm {} started on {} while it runs on {:?}",
                    vm.spec.name, self.me, elsewhere
                ),
                Some(vm.id),
            ));
        }
        w.defined.entry(self.me.clone()).or_default().insert(vm.id);
        w.running.entry(self.me.clone()).or_default().insert(vm.id);
        Ok(())
    }
    async fn shutdown(&self, host: &Host, vm: &Vm, _: bool) -> Result<()> {
        let mut w = self.world.lock().unwrap();
        self.note(&mut w, host, "shutdown", Some(vm));
        if let Some(d) = w.running.get_mut(&self.me) {
            d.remove(&vm.id);
        }
        Ok(())
    }
    async fn reboot(&self, host: &Host, vm: &Vm) -> Result<()> {
        let mut w = self.world.lock().unwrap();
        self.note(&mut w, host, "reboot", Some(vm));
        Ok(())
    }
    async fn destroy(&self, host: &Host, vm: &Vm) -> Result<()> {
        let mut g = self.world.lock().unwrap();
        let w = &mut *g;
        self.note(w, host, "destroy", Some(vm));
        for m in [&mut w.defined, &mut w.running] {
            if let Some(d) = m.get_mut(&self.me) {
                d.remove(&vm.id);
            }
        }
        Ok(())
    }
    async fn addresses(&self, _: &Host, _: &Vm) -> Result<Vec<Address>> {
        Ok(vec![])
    }
    async fn tap_owners(&self, _: &Host) -> Result<std::collections::HashMap<String, String>> {
        Ok(Default::default())
    }
    async fn migrate(&self, _: &Host, _: &Host, _: &Vm) -> Result<()> {
        bail!("not in this simulation")
    }
    /// Claim before connect, as the real driver does (libvirt.rs,
    /// `claim_connect`): another box's claim is a refusal and no connect.
    async fn attach_volume(&self, host: &Host, vm: &Vm, vol: &Volume) -> Result<String> {
        let mut w = self.world.lock().unwrap();
        self.note(&mut w, host, "attach_volume", Some(vm));
        if let Some(h) = w.claims.get(&vol.id).filter(|h| **h != self.me) {
            bail!(
                "abe says {h} holds volume {}; not connecting, not taking it",
                vol.id
            );
        }
        w.claims.insert(vol.id.clone(), self.me.clone());
        w.plugged.insert(vol.id.clone(), (self.me.clone(), vm.id));
        w.connected
            .entry(vol.id.clone())
            .or_default()
            .insert(self.me.clone());
        Ok("vdc".into())
    }
    async fn detach_volume(&self, host: &Host, vol: &Volume, _: &Attachment) -> Result<()> {
        let mut w = self.world.lock().unwrap();
        self.note(&mut w, host, "detach_volume", None);
        if let Some(s) = w.connected.get_mut(&vol.id) {
            s.remove(&self.me);
        }
        if w.plugged.get(&vol.id).is_some_and(|(b, _)| *b == self.me) {
            w.plugged.remove(&vol.id);
        }
        Ok(())
    }
}
