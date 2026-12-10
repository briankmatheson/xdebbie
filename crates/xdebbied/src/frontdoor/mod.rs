// SPDX-License-Identifier: GPL-3.0-or-later
//! The front door (docs/network/frontdoor.md): one LAN address that any box
//! can hold, so the router's port forward, laptops and people's bookmarks
//! never depend on one box.
//!
//! | who | does |
//! |---|---|
//! | keepalived | VRRP election only: which box holds the door ([`keepalived`]) |
//! | xdebbied (holder) | makes `xdfdVRID`, a macvlan with the VRRP MAC `00:00:5e:00:01:VRID`; puts the door's address on it (fixed, or leased by DHCP on that MAC: [`dhcp_client`]); sends gratuitous ARP |
//! | xdebbied (others) | removes `xdfdVRID` if present |
//! | heartbeats | the holder says so in its signed heartbeat ([`Advert`]), so every box knows which box holds the door and its address |
//!
//! The MAC never changes, so the router's DHCP server keeps giving the same
//! address, its ARP cache stays right across a failover, and its DNS keeps
//! the name (`aviary`) pointing at it.
//!
//! Each pass ([`Manager::pass`]) is: write keepalived's files if they
//! changed, touch the alive file keepalived checks, read the VRRP state,
//! then [`decide`] what to do and do it. `decide` is pure and tested here.

pub mod dhcp_client;
pub mod forward;
pub mod keepalived;
pub mod ops;

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use dhcp_client::Lease;
use keepalived::VrrpState;
use ops::DoorOps;

/// How often a pass runs.
pub const PASS: Duration = Duration::from_secs(2);
/// A holder advert older than this is forgotten.
pub const ADVERT_TTL_SECS: u64 = 15;

/// `[frontdoor]` in xdebbied.toml. Absent: no front door on this box.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrontdoorConfig {
    /// The LAN interface the door's address lives on (`eno1`).
    pub interface: String,
    /// VRRP virtual router id, 1-255; the same on every box and unused by
    /// anything else on the LAN. The door's MAC is `00:00:5e:00:01:VRID`.
    #[serde(default = "d_vrid")]
    pub vrid: u8,
    /// `"dhcp"`, or a fixed `"A.B.C.D/NN"`.
    #[serde(default = "d_address")]
    pub address: String,
    /// DHCP option 12.
    #[serde(default = "d_hostname")]
    pub hostname: String,
    /// DHCP option 81. Unset: `hostname` plus the domain of the last lease.
    #[serde(default)]
    pub fqdn: Option<String>,
    #[serde(default = "d_priority")]
    pub priority: u8,
    #[serde(default = "d_advert")]
    pub advert_secs: u8,
    /// Other boxes' LAN addresses, for VRRP by unicast when the LAN drops
    /// multicast. Empty: multicast to 224.0.0.18.
    #[serde(default)]
    pub unicast_peers: Vec<Ipv4Addr>,
    #[serde(default = "d_keepalived_conf")]
    pub keepalived_conf: PathBuf,
    #[serde(default = "d_notify_script")]
    pub notify_script: PathBuf,
    #[serde(default = "d_check_script")]
    pub check_script: PathBuf,
    #[serde(default = "d_state_file")]
    pub state_file: PathBuf,
    #[serde(default = "d_alive_file")]
    pub alive_file: PathBuf,
    /// The public address the router forwards from, for hairpin: this box
    /// and the VMs reaching their own public name land on the targets too.
    #[serde(default)]
    pub public_ip: Option<Ipv4Addr>,
    /// Port forwards that follow the door ([`forward`]).
    #[serde(default)]
    pub forward: Vec<forward::Forward>,
}

fn d_vrid() -> u8 {
    23
}
fn d_address() -> String {
    "dhcp".into()
}
fn d_hostname() -> String {
    "aviary".into()
}
fn d_priority() -> u8 {
    100
}
fn d_advert() -> u8 {
    1
}
fn d_keepalived_conf() -> PathBuf {
    "/etc/keepalived/keepalived.conf".into()
}
fn d_notify_script() -> PathBuf {
    "/etc/xdebbie/frontdoor-notify".into()
}
fn d_check_script() -> PathBuf {
    "/etc/xdebbie/frontdoor-check".into()
}
fn d_state_file() -> PathBuf {
    "/run/xdebbie/frontdoor.state".into()
}
fn d_alive_file() -> PathBuf {
    "/run/xdebbie/frontdoor.alive".into()
}

/// Where the door's address comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressMode {
    Dhcp,
    Fixed(Ipv4Addr, u8),
}

impl FrontdoorConfig {
    pub fn validate(&self) -> Result<AddressMode> {
        if self.interface.is_empty() {
            bail!("[frontdoor] interface is required");
        }
        if self.vrid == 0 {
            bail!("[frontdoor] vrid must be 1-255");
        }
        if !(1..=254).contains(&self.priority) {
            bail!("[frontdoor] priority must be 1-254");
        }
        if self.hostname.is_empty() || self.hostname.contains('.') {
            bail!("[frontdoor] hostname must be one label (set fqdn for the full name)");
        }
        for f in &self.forward {
            f.validate()?;
        }
        self.address_mode()
    }

    pub fn address_mode(&self) -> Result<AddressMode> {
        if self.address == "dhcp" {
            return Ok(AddressMode::Dhcp);
        }
        let Some((a, p)) = self.address.split_once('/') else {
            bail!("[frontdoor] address must be \"dhcp\" or A.B.C.D/NN");
        };
        let p: u8 = p
            .parse()
            .ok()
            .filter(|p| (8..=32).contains(p))
            .ok_or_else(|| anyhow::anyhow!("[frontdoor] address prefix must be 8-32"))?;
        Ok(AddressMode::Fixed(a.parse()?, p))
    }

    /// The door's interface: `xdfdVRID`.
    pub fn link(&self) -> String {
        format!("xdfd{}", self.vrid)
    }

    /// The VRRP virtual MAC for this VRID (RFC 5798).
    pub fn mac(&self) -> [u8; 6] {
        [0, 0, 0x5e, 0, 1, self.vrid]
    }
}

/// What the holder puts in its heartbeat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Advert {
    pub box_id: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addr: Option<Ipv4Addr>,
}

/// What `GET /v1/frontdoor` shows.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    pub configured: bool,
    /// keepalived's state on this box.
    pub vrrp: Option<VrrpState>,
    /// This box holds the door and its address is up.
    pub holder: bool,
    pub link: Option<String>,
    pub address: Option<String>,
    pub lease: Option<Lease>,
    /// The holder as other boxes' heartbeats tell it: box id and address.
    pub holders_seen: Vec<SeenHolder>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SeenHolder {
    pub box_id: u8,
    pub addr: Option<Ipv4Addr>,
    pub age_secs: u64,
}

/// Shared between the manager, discovery and the API.
pub struct Shared {
    pub box_id: u8,
    status: RwLock<Status>,
    /// box id → (advert, unix time heard)
    seen: RwLock<BTreeMap<u8, (Advert, u64)>>,
}

impl Shared {
    pub fn new(box_id: u8, configured: bool) -> Arc<Self> {
        Arc::new(Self {
            box_id,
            status: RwLock::new(Status {
                configured,
                ..Status::default()
            }),
            seen: RwLock::new(BTreeMap::new()),
        })
    }

    /// For our heartbeat: `Some` only while this box holds the door.
    pub fn advert(&self) -> Option<Advert> {
        let s = self.status.read().ok()?;
        s.holder.then(|| Advert {
            box_id: self.box_id,
            addr: s
                .address
                .as_deref()
                .and_then(|a| a.split('/').next()?.parse().ok()),
        })
    }

    /// Another box's heartbeat said it holds the door.
    pub fn saw(&self, ad: Advert, now: u64) {
        if let Ok(mut s) = self.seen.write() {
            s.insert(ad.box_id, (ad, now));
        }
    }

    /// The box holding the door, as far as this box knows: itself, else
    /// the most recent fresh advert.
    pub fn holder(&self, now: u64) -> Option<Advert> {
        if let Some(a) = self.advert() {
            return Some(a);
        }
        let seen = self.seen.read().ok()?;
        seen.values()
            .filter(|(_, t)| now.saturating_sub(*t) <= ADVERT_TTL_SECS)
            .max_by_key(|(_, t)| *t)
            .map(|(a, _)| *a)
    }

    pub fn status(&self, now: u64) -> Status {
        let mut s = self.status.read().map(|s| s.clone()).unwrap_or_default();
        if let Ok(seen) = self.seen.read() {
            s.holders_seen = seen
                .values()
                .map(|(a, t)| SeenHolder {
                    box_id: a.box_id,
                    addr: a.addr,
                    age_secs: now.saturating_sub(*t),
                })
                .collect();
        }
        s
    }

    fn set(&self, f: impl FnOnce(&mut Status)) {
        if let Ok(mut s) = self.status.write() {
            f(&mut s);
        }
    }
}

/// What one pass should do, given what it saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Not the holder: remove the door's link if it exists.
    Release,
    /// Holder: make the link.
    MakeLink,
    /// Holder: get a lease (asking first for this address).
    Acquire(Option<Ipv4Addr>),
    Renew,
    /// Holder: put this address on the link (removing others).
    Hold(Ipv4Addr, u8),
}

/// The inputs of [`decide`].
#[derive(Debug, Clone)]
pub struct Seen<'a> {
    pub vrrp: VrrpState,
    pub link_exists: bool,
    pub mode: AddressMode,
    pub lease: Option<&'a Lease>,
    /// An address to ask for first: our last lease, or the holder's advert.
    pub prefer: Option<Ipv4Addr>,
    pub now: u64,
}

/// What to do this pass. Pure.
pub fn decide(s: &Seen<'_>) -> Action {
    if s.vrrp != VrrpState::Master {
        return Action::Release;
    }
    if !s.link_exists {
        return Action::MakeLink;
    }
    match s.mode {
        AddressMode::Fixed(a, p) => Action::Hold(a, p),
        AddressMode::Dhcp => match s.lease {
            Some(l) if !l.expired(s.now) && l.renew_due(s.now) => Action::Renew,
            Some(l) if !l.expired(s.now) => Action::Hold(l.addr, l.prefix),
            Some(l) => Action::Acquire(Some(l.addr)),
            None => Action::Acquire(s.prefer),
        },
    }
}

/// Runs the passes.
pub struct Manager {
    cfg: FrontdoorConfig,
    mode: AddressMode,
    ops: Arc<dyn DoorOps>,
    shared: Arc<Shared>,
    lease_file: PathBuf,
    lease: Option<Lease>,
    /// The address last put on the link, to send ARP once per change.
    held: Option<Ipv4Addr>,
    /// Its prefix, for the LAN the forwards' `outside_only` means.
    held_prefix: u8,
    /// The VM bridge marked replies leave by.
    bridge: String,
    /// The forwarding last applied: (door address, reply route).
    forwarding: Option<(Option<Ipv4Addr>, Option<Ipv4Addr>)>,
}

/// The iptables FORWARD rule letting DNATed flows reach `to` on `bridge`.
fn accept_rule(bridge: &str, to: Ipv4Addr) -> Vec<String> {
    let rule = format!(
        "-o {bridge} -d {to} -m conntrack --ctstate DNAT -m comment --comment xdebbie-frontdoor -j ACCEPT"
    );
    rule.split(' ').map(String::from).collect()
}

pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Manager {
    pub fn new(
        cfg: FrontdoorConfig,
        ops: Arc<dyn DoorOps>,
        shared: Arc<Shared>,
        state_dir: PathBuf,
    ) -> Result<Self> {
        let mode = cfg.validate()?;
        let lease_file = state_dir.join("frontdoor-lease.json");
        let lease = ops
            .read(&lease_file)
            .and_then(|s| serde_json::from_str(&s).ok());
        Ok(Self {
            cfg,
            mode,
            ops,
            shared,
            lease_file,
            lease,
            held: None,
            held_prefix: 0,
            bridge: "virbr-xdebbie".to_string(),
            forwarding: None,
        })
    }

    /// Forever, every [`PASS`].
    pub async fn run(mut self) {
        info!(interface = %self.cfg.interface, vrid = self.cfg.vrid, address = %self.cfg.address, "front door: keepalived elects the holder");
        self.keep_alive();
        if let Err(e) = self.ops.allow_vrrp(&self.cfg.interface) {
            warn!(error = %format!("{e:#}"), "front door: letting VRRP in (ufw); boxes that cannot hear each other all hold the door");
        }
        if let Err(e) = self.setup_forwarding() {
            warn!(error = %format!("{e:#}"), "front door: setting up the forwards");
        }
        loop {
            if let Err(e) = self.pass(now_unix()).await {
                warn!(error = %format!("{e:#}"), "front door pass failed");
                self.shared.set(|s| s.last_error = Some(format!("{e:#}")));
            }
            tokio::time::sleep(PASS).await;
        }
    }

    /// The VM bridge (the mesh's), where marked replies leave by.
    pub fn with_bridge(mut self, bridge: String) -> Self {
        self.bridge = bridge;
        self
    }

    /// Once at start, on every box with forwards: mark replies, let
    /// DNATed flows through ufw's and libvirt's FORWARD chain, and send
    /// no ICMP redirects on the bridge (a VM caching one would keep
    /// sending replies to an old holder).
    fn setup_forwarding(&self) -> Result<()> {
        let fw = &self.cfg.forward;
        if fw.is_empty() {
            return self.ops.nft_delete(forward::REPLY_TABLE);
        }
        let marks = forward::render_reply_marks(fw, &self.bridge);
        self.ops.nft_replace(forward::REPLY_TABLE, &marks)?;
        self.ops.sysctl(&self.bridge, "send_redirects", "0")?;
        for to in forward::targets(fw) {
            self.ops.forward_accept(&accept_rule(&self.bridge, to))?;
        }
        Ok(())
    }

    /// Each pass: the holder DNATs from its address; every other box
    /// routes marked replies to the holder. Applied only on change.
    fn forward_pass(&mut self, vrrp: VrrpState, now: u64) -> Result<()> {
        if self.cfg.forward.is_empty() {
            return Ok(());
        }
        let door = self.held.filter(|_| vrrp == VrrpState::Master);
        let holder = self.shared.holder(now).map(|a| a.box_id);
        let via = forward::reply_via(self.shared.box_id, holder, door.is_some());
        if self.forwarding == Some((door, via)) {
            return Ok(());
        }
        self.apply_holder_nat(door)?;
        self.ops.reply_route(via, &self.bridge)?;
        info!(door = ?door, reply_via = ?via, "front door: forwarding");
        self.forwarding = Some((door, via));
        Ok(())
    }

    fn apply_holder_nat(&self, door: Option<Ipv4Addr>) -> Result<()> {
        let Some(addr) = door else {
            return self.ops.nft_delete(forward::NAT_TABLE);
        };
        let lan = forward::network_of(addr, self.held_prefix);
        let nat = forward::render_holder_nat(&self.cfg.forward, addr, &lan, self.cfg.public_ip);
        self.ops.nft_replace(forward::NAT_TABLE, &nat)
    }

    /// Touch the alive file every [`PASS`] on its own task, so a pass
    /// waiting on a slow or silent DHCP server (up to half a minute) does
    /// not let keepalived think xdebbied is dead and hand the door over.
    fn keep_alive(&self) {
        let (ops, file) = (self.ops.clone(), self.cfg.alive_file.clone());
        tokio::spawn(async move {
            loop {
                if let Err(e) = ops.touch(&file) {
                    warn!(error = %format!("{e:#}"), "front door: touching the alive file");
                }
                tokio::time::sleep(PASS).await;
            }
        });
    }

    /// One pass (module docs).
    pub async fn pass(&mut self, now: u64) -> Result<()> {
        self.write_keepalived()?;
        self.ops.touch(&self.cfg.alive_file)?;
        let vrrp = VrrpState::parse(self.ops.read(&self.cfg.state_file).as_deref());
        let link = self.cfg.link();
        let prefer = self
            .lease
            .as_ref()
            .map(|l| l.addr)
            .or_else(|| self.shared.holder(now).and_then(|a| a.addr));
        let action = decide(&Seen {
            vrrp,
            link_exists: self.ops.link_exists(&link),
            mode: self.mode,
            lease: self.lease.as_ref(),
            prefer,
            now,
        });
        self.act(action, now).await?;
        self.publish(vrrp);
        self.forward_pass(vrrp, now)
    }

    fn write_keepalived(&self) -> Result<()> {
        let c = &self.cfg;
        self.ops.write_if_changed(
            &c.notify_script,
            &keepalived::notify_script(&c.state_file),
            0o755,
        )?;
        self.ops.write_if_changed(
            &c.check_script,
            &keepalived::check_script(&c.alive_file),
            0o755,
        )?;
        if self
            .ops
            .write_if_changed(&c.keepalived_conf, &keepalived::render(c, None), 0o644)?
        {
            info!(path = %c.keepalived_conf.display(), "front door: keepalived config written; reloading");
            self.ops.reload_keepalived()?;
        }
        Ok(())
    }

    async fn act(&mut self, action: Action, now: u64) -> Result<()> {
        let link = self.cfg.link();
        match action {
            Action::Release => self.release(&link),
            Action::MakeLink => self.make_link(&link),
            Action::Hold(a, p) => self.hold(&link, a, p),
            Action::Acquire(prefer) => {
                let nic = &self.cfg.interface;
                let l = dhcp_client::acquire(nic, &self.identity(), prefer, now).await?;
                info!(addr = %l.addr, prefix = l.prefix, lease_secs = l.lease_secs, "front door: DHCP lease");
                self.keep_lease(l)
            }
            Action::Renew => {
                let cur = self.lease.clone().expect("renew needs a lease");
                match dhcp_client::renew(&self.cfg.interface, &self.identity(), &cur, now).await {
                    Ok(l) => self.keep_lease(l),
                    // keep the address until the lease runs out
                    Err(e) => {
                        warn!(error = %format!("{e:#}"), "front door: renewal failed; retrying");
                        self.hold(&link, cur.addr, cur.prefix)
                    }
                }
            }
        }
    }

    fn release(&mut self, link: &str) -> Result<()> {
        if self.ops.link_exists(link) {
            info!(link, "front door: not the holder; removing the door's link");
            self.ops.del_link(link)?;
        }
        self.held = None;
        Ok(())
    }

    fn make_link(&mut self, link: &str) -> Result<()> {
        info!(link, mac = %ops::mac_str(self.cfg.mac()), "front door: this box holds it; making the door's link");
        self.ops
            .add_vmac(&self.cfg.interface, link, self.cfg.mac())?;
        // answer ARP for an address only on the link that has it, and
        // announce the door's address with the door's MAC
        for dev in [self.cfg.interface.as_str(), link] {
            self.ops.sysctl(dev, "arp_ignore", "1")?;
            self.ops.sysctl(dev, "arp_announce", "2")?;
        }
        self.ops.sysctl(link, "rp_filter", "2")
    }

    fn hold(&mut self, link: &str, addr: Ipv4Addr, prefix: u8) -> Result<()> {
        let have = self.ops.addrs(link);
        for (a, p) in have.iter().filter(|x| **x != (addr, prefix)) {
            self.ops.addr_del(link, *a, *p)?;
        }
        if !have.contains(&(addr, prefix)) {
            self.ops.addr_add(link, addr, prefix)?;
        }
        self.held_prefix = prefix;
        if self.held != Some(addr) {
            info!(%addr, prefix, "front door: address up; announcing it");
            self.ops.garp(link, self.cfg.mac(), addr)?;
            self.held = Some(addr);
        }
        Ok(())
    }

    fn keep_lease(&mut self, l: Lease) -> Result<()> {
        let link = self.cfg.link();
        self.ops
            .write_if_changed(&self.lease_file, &serde_json::to_string_pretty(&l)?, 0o644)?;
        let (a, p) = (l.addr, l.prefix);
        self.lease = Some(l);
        self.hold(&link, a, p)
    }

    fn identity(&self) -> dhcp_client::Identity {
        let domain = self.lease.as_ref().and_then(|l| l.domain.clone());
        dhcp_client::Identity {
            mac: self.cfg.mac(),
            hostname: self.cfg.hostname.clone(),
            fqdn: self
                .cfg
                .fqdn
                .clone()
                .or_else(|| domain.map(|d| format!("{}.{d}", self.cfg.hostname))),
        }
    }

    fn publish(&self, vrrp: VrrpState) {
        let link = self.cfg.link();
        let holder = vrrp == VrrpState::Master && self.held.is_some();
        let address = holder
            .then(|| self.ops.addrs(&link))
            .and_then(|a| a.first().copied());
        let lease = self.lease.clone();
        self.shared.set(|s| {
            s.vrrp = Some(vrrp);
            s.holder = holder;
            s.link = holder.then_some(link);
            s.address = address.map(|(a, p)| format!("{a}/{p}"));
            s.lease = lease;
            s.last_error = None;
        });
    }
}

/// `GET /v1/frontdoor`.
pub fn router(shared: Arc<Shared>) -> axum::Router {
    use axum::{Json, extract::State, routing::get};
    async fn status(State(s): State<Arc<Shared>>) -> Json<Status> {
        Json(s.status(now_unix()))
    }
    axum::Router::new()
        .route("/frontdoor", get(status))
        .with_state(shared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ops::FakeOps;

    fn cfg(address: &str) -> FrontdoorConfig {
        toml::from_str(&format!("interface = \"eno1\"\naddress = \"{address}\"")).unwrap()
    }

    fn lease(obtained: u64) -> Lease {
        Lease {
            addr: [192, 0, 2, 50].into(),
            prefix: 24,
            server: [192, 0, 2, 1].into(),
            lease_secs: 3600,
            renew_secs: 1800,
            router: None,
            domain: Some("example.org".into()),
            obtained,
        }
    }

    fn seen(
        vrrp: VrrpState,
        link: bool,
        mode: AddressMode,
        lease: Option<&Lease>,
        now: u64,
    ) -> Action {
        decide(&Seen {
            vrrp,
            link_exists: link,
            mode,
            lease,
            prefer: None,
            now,
        })
    }

    #[test]
    fn only_the_vrrp_holder_holds_the_door() {
        for v in [VrrpState::Backup, VrrpState::Fault, VrrpState::Unknown] {
            assert_eq!(seen(v, true, AddressMode::Dhcp, None, 0), Action::Release);
        }
        assert_eq!(
            seen(VrrpState::Master, false, AddressMode::Dhcp, None, 0),
            Action::MakeLink
        );
    }

    #[test]
    fn a_fixed_address_is_held_as_is() {
        let m = AddressMode::Fixed([192, 0, 2, 50].into(), 24);
        assert_eq!(
            seen(VrrpState::Master, true, m, None, 0),
            Action::Hold([192, 0, 2, 50].into(), 24)
        );
    }

    #[test]
    fn a_lease_is_held_renewed_and_reacquired() {
        let l = lease(1000);
        let m = AddressMode::Dhcp;
        assert_eq!(
            seen(VrrpState::Master, true, m, Some(&l), 1500),
            Action::Hold(l.addr, 24)
        );
        assert_eq!(
            seen(VrrpState::Master, true, m, Some(&l), 2800),
            Action::Renew
        );
        assert_eq!(
            seen(VrrpState::Master, true, m, Some(&l), 4600),
            Action::Acquire(Some(l.addr))
        );
        let first = decide(&Seen {
            vrrp: VrrpState::Master,
            link_exists: true,
            mode: m,
            lease: None,
            prefer: Some(l.addr),
            now: 0,
        });
        assert_eq!(
            first,
            Action::Acquire(Some(l.addr)),
            "a new holder asks for the advertised address"
        );
    }

    #[test]
    fn config_checks() {
        assert_eq!(cfg("dhcp").validate().unwrap(), AddressMode::Dhcp);
        assert_eq!(
            cfg("192.0.2.50/24").validate().unwrap(),
            AddressMode::Fixed([192, 0, 2, 50].into(), 24)
        );
        assert!(cfg("192.0.2.50").validate().is_err());
        assert!(cfg("192.0.2.50/40").validate().is_err());
        let mut c = cfg("dhcp");
        c.hostname = "aviary.example.org".into();
        assert!(c.validate().is_err(), "one label; the domain goes in fqdn");
        assert_eq!(cfg("dhcp").link(), "xdfd23");
        assert_eq!(cfg("dhcp").mac(), [0, 0, 0x5e, 0, 1, 23]);
    }

    fn manager(address: &str, ops: Arc<FakeOps>) -> (Manager, Arc<Shared>) {
        let shared = Shared::new(3, true);
        let m = Manager::new(cfg(address), ops, shared.clone(), "/var/lib/xdebbie".into()).unwrap();
        (m, shared)
    }

    #[tokio::test]
    async fn a_box_takes_the_door_and_gives_it_back() {
        let ops = Arc::new(FakeOps::default());
        ops.links.lock().unwrap().insert("eno1".into(), vec![]);
        let (mut m, shared) = manager("192.0.2.50/24", ops.clone());
        let state = PathBuf::from("/run/xdebbie/frontdoor.state");

        m.pass(0).await.unwrap();
        assert_eq!(
            *ops.reloads.lock().unwrap(),
            1,
            "first pass writes keepalived.conf"
        );
        assert!(!ops.link_exists("xdfd23"), "no state yet: not the holder");
        assert!(shared.advert().is_none());

        ops.files
            .lock()
            .unwrap()
            .insert(state.clone(), "MASTER\n".into());
        m.pass(1).await.unwrap(); // makes the link
        m.pass(2).await.unwrap(); // puts the address on it
        assert_eq!(ops.addrs("xdfd23"), vec![([192, 0, 2, 50].into(), 24)]);
        assert_eq!(
            *ops.garps.lock().unwrap(),
            vec![Ipv4Addr::new(192, 0, 2, 50)]
        );
        assert_eq!(
            shared.advert(),
            Some(Advert {
                box_id: 3,
                addr: Some([192, 0, 2, 50].into())
            })
        );
        m.pass(3).await.unwrap();
        assert_eq!(ops.garps.lock().unwrap().len(), 1, "ARP once per change");
        assert_eq!(
            *ops.reloads.lock().unwrap(),
            1,
            "keepalived reloaded only on change"
        );

        ops.files.lock().unwrap().insert(state, "BACKUP\n".into());
        m.pass(4).await.unwrap();
        assert!(!ops.link_exists("xdfd23"));
        assert!(shared.advert().is_none());
    }

    #[test]
    fn other_boxes_learn_the_holder_from_heartbeats() {
        let shared = Shared::new(1, true);
        assert!(shared.holder(100).is_none());
        shared.saw(
            Advert {
                box_id: 2,
                addr: Some([192, 0, 2, 50].into()),
            },
            100,
        );
        assert_eq!(shared.holder(110).map(|a| a.box_id), Some(2));
        assert!(
            shared.holder(100 + ADVERT_TTL_SECS + 1).is_none(),
            "stale adverts are forgotten"
        );
    }

    fn forwarding_manager(ops: Arc<FakeOps>) -> (Manager, Arc<Shared>) {
        let mut c = cfg("192.0.2.50/24");
        c.forward = vec![forward::Forward {
            proto: "tcp".into(),
            ports: vec![80, 443],
            to: [10, 23, 0, 243].into(),
            outside_only: false,
        }];
        let shared = Shared::new(3, true);
        let m = Manager::new(c, ops, shared.clone(), "/var/lib/xdebbie".into()).unwrap();
        (m.with_bridge("virbr-x".into()), shared)
    }

    #[tokio::test]
    async fn the_holder_forwards_and_the_others_send_replies_to_it() {
        let ops = Arc::new(FakeOps::default());
        ops.links.lock().unwrap().insert("eno1".into(), vec![]);
        let (mut m, shared) = forwarding_manager(ops.clone());
        m.setup_forwarding().unwrap();
        assert!(ops.nft.lock().unwrap().contains_key(forward::REPLY_TABLE));
        assert_eq!(ops.accepts.lock().unwrap().len(), 1);

        shared.saw(
            Advert {
                box_id: 5,
                addr: None,
            },
            0,
        );
        m.pass(0).await.unwrap();
        assert_eq!(
            *ops.routes.lock().unwrap(),
            vec![Some([10, 23, 5, 1].into())]
        );
        assert!(!ops.nft.lock().unwrap().contains_key(forward::NAT_TABLE));
        m.pass(1).await.unwrap();
        assert_eq!(
            ops.routes.lock().unwrap().len(),
            1,
            "applied only on change"
        );

        let state = PathBuf::from("/run/xdebbie/frontdoor.state");
        ops.files.lock().unwrap().insert(state, "MASTER\n".into());
        m.pass(2).await.unwrap(); // makes the link
        m.pass(3).await.unwrap(); // holds the address, then forwards
        let nat = ops
            .nft
            .lock()
            .unwrap()
            .get(forward::NAT_TABLE)
            .cloned()
            .unwrap();
        assert!(
            nat.contains(
                "ip daddr { 192.0.2.50 } tcp dport { 80, 443 } counter dnat to 10.23.0.243"
            )
        );
        assert_eq!(
            ops.routes.lock().unwrap().last(),
            Some(&None),
            "the holder uses its own routes"
        );
    }

    #[tokio::test]
    async fn without_forwards_nothing_is_routed() {
        let ops = Arc::new(FakeOps::default());
        let (mut m, _) = manager("192.0.2.50/24", ops.clone());
        m.pass(0).await.unwrap();
        assert!(ops.routes.lock().unwrap().is_empty());
        assert!(ops.nft.lock().unwrap().is_empty());
    }
}
