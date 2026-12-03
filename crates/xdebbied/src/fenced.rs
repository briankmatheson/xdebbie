// SPDX-License-Identifier: GPL-3.0-or-later
//! Fenced volumes: what this box does when abe will not let it have a
//! volume, and the NVMe controllers it must not keep.
//!
//! On 2026-11-28 a box in a split brain had attached some 37 volumes of
//! another box. When the fences went back, its kernel kept every one of
//! those controllers in an endless reconnect loop (`ctrl-loss-tmo -1`,
//! every 10 s, for ever), though nothing on it used them; and the other
//! box's own controllers sat in the same loop for 15 minutes when abe
//! 0.10 cut them, with nobody told but the kernel log. So:
//!
//! * **Claim before connect.** [`crate::libvirt::Virsh`] takes a volume's
//!   claim (`GET /claim`, then `POST /claim` with that epoch) before it
//!   connects. A claim another box holds is never taken on its own: the
//!   connect does not happen, the VM does not start, and it is reported.
//! * **Back off, then give up.** Every refusal or failure of a claim or
//!   connect is recorded here ([`Guard`]) and the next try waits: 1 s,
//!   2 s, 4 s ... with jitter, up to `nvme_retry_max_secs`. A refusal
//!   (claim held elsewhere, the port's fence resets us, a controller lost
//!   to another holder, a split brain) whose pause reaches that cap is
//!   **given up**: no more tries, not even after a restart (the ledger is
//!   `fenced.json` beside the state file), until people approve a retry —
//!   two different admins, or one owner ([`approval_ok`]). An approved
//!   retry may take the claim from the box that holds it (abe cuts that
//!   box off first): that is what the approval is for.
//! * **No orphans.** [`watch`] runs on every box: a controller to an abe
//!   port that no VM, volume or process on this box uses is disconnected
//!   after `nvme_orphan_grace_secs`; one that stays not-live for
//!   `nvme_stuck_secs` has its claim read, and if another box holds it,
//!   it is disconnected (nothing uses it) or, when a VM here still has it
//!   open, that VM is paused (`virsh suspend`, never destroyed) and the
//!   volume given up at once: a split brain, which this box must not
//!   fight. Local PCIe disks, other transports and ports outside abe's
//!   range are never touched.
//! * **Said at error level.** Every refusal is logged at ERROR, and
//!   listed at `GET /v1/fenced` (every box's, gathered by the box asked),
//!   which a dashboard (the settings token) shows, with the retry.
//!   docs/storage/fenced-volumes.md.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The incremental pause between tries: `first`, doubling, at most `cap`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    pub first: Duration,
    pub cap: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            first: Duration::from_secs(1),
            cap: Duration::from_secs(300),
        }
    }
}

impl Backoff {
    /// The pause after `n` failures in a row (n >= 1), before jitter.
    pub fn pause(&self, n: u32) -> Duration {
        let first = self.first.max(Duration::from_millis(1));
        first
            .saturating_mul(1u32 << n.saturating_sub(1).min(30))
            .min(self.cap.max(first))
    }
    /// Has the pause after `n` failures reached the cap?
    pub fn at_cap(&self, n: u32) -> bool {
        self.pause(n) >= self.cap.max(self.first)
    }
    /// `d` with up to 20% taken off or added (`r` in 0..1), never above
    /// the cap: boxes that failed together do not all retry together.
    pub fn jitter(&self, d: Duration, r: f64) -> Duration {
        let f = 0.8 + 0.4 * r.clamp(0.0, 1.0);
        d.mul_f64(f).min(self.cap.max(self.first))
    }
}

/// What went wrong with a volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// abe's claim names another box (409, or `GET /claim` said so).
    ClaimRefused,
    /// `nvme connect` was reset: the port's fence admits someone else.
    Fenced,
    /// A controller here lost its port to another holder; disconnected.
    LostToHolder,
    /// Another box holds the claim while a VM here has the volume open:
    /// the VM is paused and the volume given up at once.
    SplitBrain,
    /// A controller in use has not been live for `nvme_stuck_secs` (or is
    /// gone while its VM runs), and the claim is still this box's: abe is
    /// away. Reported; the kernel keeps reconnecting until ctrl_loss_tmo.
    Stuck,
    /// abe did not answer, or answered an error that is not a refusal.
    /// Backs off, never gives up.
    Unreachable,
}

impl Kind {
    /// A refusal: given up once the pause reaches the cap.
    pub fn gives_up(self) -> bool {
        matches!(
            self,
            Kind::ClaimRefused | Kind::Fenced | Kind::LostToHolder | Kind::SplitBrain
        )
    }
    pub fn label(self) -> &'static str {
        match self {
            Kind::ClaimRefused => "claim refused",
            Kind::Fenced => "fenced off",
            Kind::LostToHolder => "lost to another holder",
            Kind::SplitBrain => "split brain",
            Kind::Stuck => "stuck reconnecting",
            Kind::Unreachable => "abe unreachable",
        }
    }
}

/// Who approved a retry of a given-up volume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    #[serde(default)]
    pub admins: Vec<String>,
    #[serde(default)]
    pub owner: Option<String>,
    pub at: DateTime<Utc>,
}

/// A domain paused because of a split brain, resumed after an approved
/// retry gets the volume back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Paused {
    pub uri: String,
    pub domain: String,
}

/// One volume this box is backing off from, or gave up on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// The abe volume id (== NQN).
    pub id: String,
    /// Its abe (`[[hosts]].abe` of the box that exports it).
    #[serde(default)]
    pub server: String,
    /// What it is to this box: `vm NAME root`, `volume NAME`, `nvme3`.
    #[serde(default)]
    pub what: String,
    pub kind: Kind,
    /// The holder abe names, when it names one.
    #[serde(default)]
    pub holder: Option<String>,
    /// The last error, in full.
    pub error: String,
    /// Failures in a row.
    pub attempts: u32,
    pub first: DateTime<Utc>,
    pub last: DateTime<Utc>,
    /// No try before this. `None` once given up.
    #[serde(default)]
    pub next: Option<DateTime<Utc>>,
    /// Given up: no try until a retry is approved.
    #[serde(default)]
    pub given_up: Option<DateTime<Utc>>,
    /// The approval of the retry under way, if any.
    #[serde(default)]
    pub approved: Option<Approval>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paused: Vec<Paused>,
    /// The box this is on (filled in when listed).
    #[serde(default, rename = "box")]
    pub box_name: String,
    /// The agent URL the listing box reached it at (filled in when
    /// listed; empty for the box asked).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agent: String,
}

/// A failure to record.
#[derive(Debug, Clone)]
pub struct Failure {
    pub id: String,
    pub server: String,
    pub what: String,
    pub kind: Kind,
    pub holder: Option<String>,
    pub error: String,
}

/// Does this approve a retry: one owner, or two different admins?
pub fn approval_ok(admins: &[String], owner: Option<&str>) -> bool {
    owner.map(str::trim).is_some_and(|o| !o.is_empty()) || distinct(admins).len() >= 2
}

fn distinct(admins: &[String]) -> BTreeSet<String> {
    admins
        .iter()
        .map(|a| a.trim().to_lowercase())
        .filter(|a| !a.is_empty())
        .collect()
}

/// Why an approval was not taken.
#[derive(Debug, PartialEq, Eq)]
pub enum ApproveErr {
    NotFound,
    NotEnough,
}

/// The ledger of fenced volumes on this box, kept in `fenced.json` so a
/// give-up outlasts a restart.
pub struct Guard {
    path: Option<PathBuf>,
    /// This box's name: the claim holder.
    pub me: String,
    pub backoff: Backoff,
    entries: Mutex<BTreeMap<String, Entry>>,
    /// Volumes this process claimed or connected lately, by id.
    touched: Mutex<HashMap<String, Instant>>,
    /// Volumes moving in, by id: the epoch their source released them at.
    /// The claim here must expect exactly that epoch (see [`Pins`]).
    pins: Mutex<HashMap<String, u64>>,
}

/// A move's hand-off of its fences: volume id -> the epoch the source
/// released it at. The destination claims each at exactly that epoch,
/// never at whatever it reads, so a claim anyone else made in between
/// (another box, a deposed leader's move) makes the move fail and roll
/// back instead of racing it.
pub type Pins = BTreeMap<String, u64>;

impl Guard {
    /// The ledger at `path` (`None`: in memory only, for tests). A file
    /// that does not parse is moved aside and logged at error level; it is
    /// never silently emptied.
    pub fn open(path: Option<PathBuf>, me: &str, backoff: Backoff) -> Self {
        let mut entries = BTreeMap::new();
        if let Some(p) = &path {
            match std::fs::read(p) {
                Ok(b) => match serde_json::from_slice::<BTreeMap<String, Entry>>(&b) {
                    Ok(m) => entries = m,
                    Err(e) => {
                        let bad = p.with_extension("json.bad");
                        let _ = std::fs::rename(p, &bad);
                        tracing::error!(file = %p.display(), moved_to = %bad.display(), "fenced volumes: cannot parse the ledger ({e}); moved aside, starting empty");
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::error!(file = %p.display(), "fenced volumes: cannot read the ledger: {e}")
                }
            }
        }
        let given_up = entries.values().filter(|e| e.given_up.is_some()).count();
        if given_up > 0 {
            tracing::error!(
                count = given_up,
                "fenced volumes: {given_up} volume(s) given up before this start; nothing retries them until two admins or an owner approve (GET /v1/fenced)"
            );
        }
        Self {
            path,
            me: me.to_string(),
            backoff,
            entries: Mutex::new(entries),
            pins: Mutex::default(),
            touched: Mutex::default(),
        }
    }

    fn save(&self, m: &BTreeMap<String, Entry>) {
        let Some(p) = &self.path else { return };
        let r = (|| -> std::io::Result<()> {
            let tmp = p.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_vec_pretty(m)?)?;
            std::fs::rename(&tmp, p)
        })();
        if let Err(e) = r {
            tracing::error!(file = %p.display(), "fenced volumes: cannot save the ledger: {e}");
        }
    }

    /// May this box try `id` now? `Ok(takeover)`: yes, and `takeover` says
    /// a retry was approved, so a claim held by another box may be taken.
    /// `Err`: given up, or backing off, with the reason.
    pub fn gate(&self, id: &str) -> Result<bool> {
        self.gate_at(id, Utc::now())
    }

    pub fn gate_at(&self, id: &str, now: DateTime<Utc>) -> Result<bool> {
        let m = self.entries.lock().unwrap();
        let Some(e) = m.get(id) else {
            return Ok(false);
        };
        if let Some(at) = e.given_up {
            return Err(anyhow!(
                "gave up on volume {id} ({}: {}) at {}; a retry needs two admins or an owner (POST /v1/fenced/retry, or a dashboard that sends it)",
                e.kind.label(),
                e.error,
                at.format("%Y-%m-%d %H:%M:%S UTC")
            ));
        }
        if let Some(next) = e.next
            && now < next
        {
            return Err(anyhow!(
                "backing off volume {id} after {} failure(s) ({}): next try in {}s; last error: {}",
                e.attempts,
                e.kind.label(),
                (next - now).num_seconds().max(1),
                e.error
            ));
        }
        Ok(e.approved.is_some())
    }

    /// Record a failure, log it, and return the error to hand up.
    pub fn failed(&self, f: Failure) -> anyhow::Error {
        self.failed_at(f, Utc::now(), rand::random::<f64>())
    }

    pub fn failed_at(&self, f: Failure, now: DateTime<Utc>, r: f64) -> anyhow::Error {
        let mut m = self.entries.lock().unwrap();
        let e = m.entry(f.id.clone()).or_insert_with(|| Entry {
            id: f.id.clone(),
            server: f.server.clone(),
            what: f.what.clone(),
            kind: f.kind,
            holder: None,
            error: String::new(),
            attempts: 0,
            first: now,
            last: now,
            next: None,
            given_up: None,
            approved: None,
            paused: vec![],
            box_name: String::new(),
            agent: String::new(),
        });
        if e.given_up.is_some() {
            // Already given up (the watch saw it again): no new count.
            return anyhow!(
                "gave up on volume {} ({}): {}",
                f.id,
                e.kind.label(),
                e.error
            );
        }
        e.attempts += 1;
        e.kind = f.kind;
        e.holder = f.holder.clone();
        e.error = f.error.clone();
        e.last = now;
        if !f.server.is_empty() {
            e.server = f.server.clone();
        }
        if !f.what.is_empty() {
            e.what = f.what.clone();
        }
        let n = e.attempts;
        let give_up = f.kind.gives_up() && (f.kind == Kind::SplitBrain || self.backoff.at_cap(n));
        let holder = f.holder.as_deref().unwrap_or("-");
        let out = if give_up {
            e.given_up = Some(now);
            e.next = None;
            e.approved = None;
            tracing::error!(
                volume = %f.id, what = %f.what, kind = f.kind.label(), holder, attempts = n,
                "gave up on volume {} ({}) after {n} tr{}: {}; no more tries, not even after a restart, until two admins or an owner approve a retry",
                f.id, f.kind.label(), if n == 1 { "y" } else { "ies" }, f.error
            );
            anyhow!(
                "gave up on volume {} ({}): {}; a retry needs two admins or an owner",
                f.id,
                f.kind.label(),
                f.error
            )
        } else {
            let pause = self.backoff.jitter(self.backoff.pause(n), r);
            e.next = Some(now + chrono::Duration::from_std(pause).unwrap_or_default());
            if f.kind == Kind::Unreachable {
                tracing::warn!(volume = %f.id, what = %f.what, attempts = n, "volume {}: {}; next try in {:.1}s", f.id, f.error, pause.as_secs_f64());
            } else {
                tracing::error!(volume = %f.id, what = %f.what, kind = f.kind.label(), holder, attempts = n, "volume {} {}: {}; next try in {:.1}s", f.id, f.kind.label(), f.error, pause.as_secs_f64());
            }
            anyhow!("volume {} {}: {}", f.id, f.kind.label(), f.error)
        };
        self.save(&m);
        out
    }

    /// `id` worked (claimed and connected, or live again): forget it.
    pub fn ok(&self, id: &str) {
        let mut m = self.entries.lock().unwrap();
        if let Some(e) = m.remove(id) {
            tracing::info!(volume = %id, what = %e.what, "volume {id} is this box's again after {} failure(s) ({})", e.attempts, e.kind.label());
            self.save(&m);
        }
    }

    /// Forget `id` whatever its state (its volume was detached or deleted
    /// here: nothing will try it again).
    pub fn forget(&self, id: &str) {
        let mut m = self.entries.lock().unwrap();
        if m.remove(id).is_some() {
            self.save(&m);
        }
        self.touched.lock().unwrap().remove(id);
    }

    /// Approve a retry of `id`: one owner, or two different admins. The
    /// backoff starts over, the next try is now, and it may take the
    /// claim from another holder. Who approved is logged.
    pub fn approve(
        &self,
        id: &str,
        admins: &[String],
        owner: Option<&str>,
    ) -> Result<Entry, ApproveErr> {
        self.approve_at(id, admins, owner, Utc::now())
    }

    pub fn approve_at(
        &self,
        id: &str,
        admins: &[String],
        owner: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Entry, ApproveErr> {
        let mut m = self.entries.lock().unwrap();
        let e = m.get_mut(id).ok_or(ApproveErr::NotFound)?;
        if !approval_ok(admins, owner) {
            tracing::warn!(volume = %id, admins = ?admins, "retry of volume {id} refused: it needs two different admins or an owner");
            return Err(ApproveErr::NotEnough);
        }
        let owner = owner.map(str::trim).filter(|o| !o.is_empty());
        let admins: Vec<String> = distinct(admins).into_iter().collect();
        tracing::warn!(
            volume = %id, what = %e.what, kind = e.kind.label(), holder = e.holder.as_deref().unwrap_or("-"),
            admins = %admins.join(","), owner = owner.unwrap_or("-"),
            "retry of volume {id} approved by {}; it may take the claim from {}",
            match owner {
                Some(o) => format!("owner {o}"),
                None => format!("admins {}", admins.join(" and ")),
            },
            e.holder.as_deref().unwrap_or("whoever holds it")
        );
        e.given_up = None;
        e.attempts = 0;
        e.next = Some(now);
        e.approved = Some(Approval {
            admins,
            owner: owner.map(str::to_string),
            at: now,
        });
        let out = e.clone();
        self.save(&m);
        Ok(out)
    }

    /// Remember the domains a split brain paused, for the resume.
    pub fn set_paused(&self, id: &str, paused: Vec<Paused>) {
        let mut m = self.entries.lock().unwrap();
        if let Some(e) = m.get_mut(id) {
            e.paused = paused;
            self.save(&m);
        }
    }

    pub fn get(&self, id: &str) -> Option<Entry> {
        self.entries.lock().unwrap().get(id).cloned()
    }

    /// Everything, with this box's name on it.
    pub fn list(&self) -> Vec<Entry> {
        self.entries
            .lock()
            .unwrap()
            .values()
            .cloned()
            .map(|mut e| {
                e.box_name = self.me.clone();
                e
            })
            .collect()
    }

    /// Claims of these volumes must expect these epochs (a move in).
    pub fn pin(&self, pins: &Pins) {
        self.pins
            .lock()
            .unwrap()
            .extend(pins.iter().map(|(k, v)| (k.clone(), *v)));
    }

    /// Drop the pins of these volumes (the move in is over).
    pub fn unpin(&self, ids: impl IntoIterator<Item = String>) {
        let mut m = self.pins.lock().unwrap();
        for id in ids {
            m.remove(&id);
        }
    }

    /// The epoch a claim of `id` must expect, if it is pinned.
    pub fn pinned(&self, id: &str) -> Option<u64> {
        self.pins.lock().unwrap().get(id).copied()
    }

    /// This process claimed or connected `id` just now.
    pub fn touch(&self, id: &str) {
        self.touched
            .lock()
            .unwrap()
            .insert(id.to_string(), Instant::now());
    }

    /// Did this process claim or connect `id` within `d`?
    pub fn touched_within(&self, id: &str, d: Duration) -> bool {
        self.touched
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|t| t.elapsed() < d)
    }
}

// ---------- the watch: orphans, lost and stuck controllers ----------

/// The watch's settings (`nvme_*` in xdebbied.toml).
#[derive(Debug, Clone)]
pub struct WatchCfg {
    pub every: Duration,
    pub orphan_grace: Duration,
    pub stuck: Duration,
    pub ports: std::ops::RangeInclusive<u16>,
}

/// What the watch knows about one abe controller on this box.
#[derive(Debug, Clone)]
pub struct Seen {
    pub ctrl: crate::abe::Ctrl,
    /// A process has a namespace open, or something sits on top of it.
    pub open: bool,
    /// A VM or volume on this box wants it (libvirt or the store).
    pub wanted: bool,
}

/// What to do with one controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    Keep,
    /// Nobody here uses it: `nvme disconnect -d`.
    DropOrphan,
    /// In use but not live for too long: read its claim.
    CheckClaim,
    /// Live: whatever was wrong with it is over.
    Healthy,
}

/// When each controller was first seen orphaned / not live.
#[derive(Debug, Default)]
pub struct Memory {
    orphan_since: HashMap<String, Instant>,
    down_since: HashMap<String, Instant>,
}

/// Decide for every controller. Never [`Act::DropOrphan`] for one that is
/// open, wanted, or claimed/connected by this process within the grace.
pub fn plan(
    seen: &[Seen],
    mem: &mut Memory,
    now: Instant,
    cfg: &WatchCfg,
    recent: &dyn Fn(&str) -> bool,
) -> Vec<(String, Act)> {
    let names: BTreeSet<&str> = seen.iter().map(|s| s.ctrl.name.as_str()).collect();
    mem.orphan_since.retain(|k, _| names.contains(k.as_str()));
    mem.down_since.retain(|k, _| names.contains(k.as_str()));
    seen.iter()
        .map(|s| {
            let c = &s.ctrl;
            let live = c.state == "live";
            if live {
                mem.down_since.remove(&c.name);
            }
            let act = if !s.open && !s.wanted {
                mem.down_since.remove(&c.name);
                let since = *mem.orphan_since.entry(c.name.clone()).or_insert(now);
                if now.duration_since(since) >= cfg.orphan_grace && !recent(&c.subsysnqn) {
                    Act::DropOrphan
                } else {
                    Act::Keep
                }
            } else {
                mem.orphan_since.remove(&c.name);
                if live {
                    Act::Healthy
                } else {
                    let since = *mem.down_since.entry(c.name.clone()).or_insert(now);
                    if now.duration_since(since) >= cfg.stuck {
                        Act::CheckClaim
                    } else {
                        Act::Keep
                    }
                }
            };
            (c.name.clone(), act)
        })
        .collect()
}

/// `/dev/disk/by-id/nvme-uuid.01234567-89ab-...` → the volume id.
pub fn id_of_dev(path: &str) -> Option<String> {
    let u = path.strip_prefix("/dev/disk/by-id/nvme-uuid.")?;
    let id: String = u.chars().filter(|c| *c != '-').collect();
    (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
}

/// One pass of the watch over this box's controllers.
pub async fn watch_pass(
    hv: &crate::libvirt::Virsh,
    store: &crate::store::Store,
    hosts: &[xdebbie_core::Host],
    cfg: &WatchCfg,
    mem: &mut Memory,
) {
    let guard = &hv.guard;
    let ctrls: Vec<crate::abe::Ctrl> = hv
        .nvme
        .controllers()
        .into_iter()
        .filter(|c| c.is_abe(cfg.ports.clone()))
        .collect();
    // What this box wants: the store's VMs and volumes on its hosts, and
    // every block device of every domain libvirt has here.
    let mine: BTreeSet<&str> = hosts.iter().map(|h| h.name.as_str()).collect();
    let mut want: HashMap<String, xdebbie_core::Disk> = HashMap::new();
    {
        let st = store.read().await;
        for vm in st.vms.values() {
            if vm.host.as_deref().is_some_and(|h| mine.contains(h)) {
                for d in &vm.disks {
                    want.insert(d.id.clone(), d.clone());
                }
            }
        }
        for v in st.volumes.values() {
            let here = v
                .attached
                .as_ref()
                .is_some_and(|a| mine.contains(a.host.as_str()))
                || v.attach_to.is_some_and(|vm| {
                    st.vms
                        .get(&vm)
                        .and_then(|vm| vm.host.as_deref())
                        .is_some_and(|h| mine.contains(h))
                });
            if here {
                for d in std::iter::once(v.disk()).chain(v.other_disk().cloned()) {
                    want.insert(d.id.clone(), d);
                }
            }
        }
    }
    // Nothing of abe's here at all: no libvirt calls this pass.
    if ctrls.is_empty() && want.is_empty() {
        return;
    }
    let doms = match hv.domain_disks(hosts).await {
        Ok(d) => d,
        Err(e) => {
            // Without libvirt's view nothing is dropped this pass.
            tracing::warn!(
                "nvme watch: cannot list this box's domains ({e:#}); skipping this pass"
            );
            return;
        }
    };
    let by_libvirt: BTreeSet<&str> = doms.iter().map(|d| d.id.as_str()).collect();
    let open = if ctrls.is_empty() {
        Default::default()
    } else {
        hv.nvme.open_devs()
    };
    let seen: Vec<Seen> = ctrls
        .iter()
        .map(|c| Seen {
            open: hv.nvme.in_use(c, &open),
            wanted: want.contains_key(&c.subsysnqn) || by_libvirt.contains(c.subsysnqn.as_str()),
            ctrl: c.clone(),
        })
        .collect();
    let recent = |id: &str| guard.touched_within(id, cfg.orphan_grace);
    let acts = plan(&seen, mem, Instant::now(), cfg, &recent);
    for (s, (_, act)) in seen.iter().zip(acts) {
        let c = &s.ctrl;
        let id = c.subsysnqn.as_str();
        match act {
            Act::Keep => {}
            Act::Healthy => {
                if let Some(e) = guard.get(id) {
                    if e.kind == Kind::SplitBrain && e.approved.is_some() {
                        hv.resume_paused(&e).await;
                        guard.ok(id);
                    } else if e.kind == Kind::Stuck {
                        guard.ok(id);
                    }
                }
            }
            Act::DropOrphan => {
                tracing::warn!(ctrl = %c.name, volume = %id, state = %c.state, "nvme watch: disconnecting {} (volume {id} at {}:{}, {}): no VM, volume or process on this box uses it", c.name, c.traddr, c.port, c.state);
                if let Err(e) = hv.nvme.disconnect_ctrl(&c.name).await {
                    tracing::error!(ctrl = %c.name, "nvme watch: {e:#}");
                }
            }
            Act::CheckClaim => {
                check_claim(hv, s, want.get(id), &doms, cfg).await;
            }
        }
    }
    // Running domains whose disk has no controller at all: the kernel gave
    // it up (ctrl_loss_tmo) or someone disconnected it.
    let present: BTreeSet<&str> = ctrls.iter().map(|c| c.subsysnqn.as_str()).collect();
    for d in doms.iter().filter(|d| d.running) {
        if present.contains(d.id.as_str()) || guard.gate(&d.id).is_err() {
            continue;
        }
        let _ = guard.failed(Failure {
            id: d.id.clone(),
            server: want.get(&d.id).map(|w| w.server.clone()).unwrap_or_default(),
            what: format!("disk of {}", d.domain),
            kind: Kind::Stuck,
            holder: None,
            error: format!(
                "domain {} runs, but this box has no NVMe controller for its disk any more (the kernel gives one up after nvme_ctrl_loss_tmo_secs)",
                d.domain
            ),
        });
    }
    // Approved retries of split brains: take the claim back; the kernel's
    // controller reconnects by itself, and the next pass resumes the VM.
    for e in guard.list() {
        if e.kind != Kind::SplitBrain || e.approved.is_none() || e.server.is_empty() {
            continue;
        }
        if guard.touched_within(&e.id, Duration::from_secs(60)) {
            continue;
        }
        let mut d = want
            .get(&e.id)
            .cloned()
            .unwrap_or_else(|| xdebbie_core::Disk {
                role: xdebbie_core::DiskRole::Volume,
                server: e.server.clone(),
                traddr: String::new(),
                port: String::new(),
                id: e.id.clone(),
                bytes: 0,
                populated: true,
                origin: None,
            });
        if let Err(err) = hv.claim(&mut d, None, &e.what, true).await {
            tracing::error!(volume = %e.id, "approved retry: {err:#}");
        }
    }
}

async fn check_claim(
    hv: &crate::libvirt::Virsh,
    s: &Seen,
    want: Option<&xdebbie_core::Disk>,
    doms: &[crate::libvirt::DomDisk],
    cfg: &WatchCfg,
) {
    let guard = &hv.guard;
    let c = &s.ctrl;
    let id = c.subsysnqn.as_str();
    match guard.gate(id) {
        Err(_) => return, // backing off, or given up and reported already
        // An approved retry: the loop at the end of the pass takes the
        // claim back; judging it here would give it up again.
        Ok(true) => return,
        Ok(false) => {}
    }
    let what = format!("{} ({}:{})", c.name, c.traddr, c.port);
    let stuck = |error: String| Failure {
        id: id.to_string(),
        server: want.map(|w| w.server.clone()).unwrap_or_default(),
        what: what.clone(),
        kind: Kind::Stuck,
        holder: None,
        error,
    };
    let Some(w) = want else {
        let _ = guard.failed(stuck(format!(
            "{} has been {} for over {}s and is open here, but no VM or volume on this box names its abe",
            c.name,
            c.state,
            cfg.stuck.as_secs()
        )));
        return;
    };
    let claim = match hv.abe.has(&w.server, "claim").await {
        Ok(true) => hv.abe.claim_get(&w.server, id).await,
        Ok(false) => {
            let _ = guard.failed(stuck(format!(
                "{} has been {} for over {}s (abe {} has no claims to ask)",
                c.name,
                c.state,
                cfg.stuck.as_secs(),
                w.server
            )));
            return;
        }
        Err(e) => Err(e),
    };
    let claim = match claim {
        Ok(cl) => cl,
        Err(e) => {
            let _ = guard.failed(stuck(format!(
                "{} has been {} for over {}s, and its abe does not answer: {e:#}",
                c.name,
                c.state,
                cfg.stuck.as_secs()
            )));
            return;
        }
    };
    match claim.holder.as_deref() {
        Some(h) if h != guard.me => {
            if s.open {
                // A VM here has it open while another box holds it: a
                // split brain. Do not fight: pause what uses it, give up.
                let users: Vec<&crate::libvirt::DomDisk> =
                    doms.iter().filter(|d| d.id == id && d.running).collect();
                let mut paused = vec![];
                for u in &users {
                    match hv.suspend(&u.uri, &u.domain).await {
                        Ok(()) => paused.push(Paused {
                            uri: u.uri.clone(),
                            domain: u.domain.clone(),
                        }),
                        Err(e) => {
                            tracing::error!(domain = %u.domain, "split brain: cannot pause: {e:#}")
                        }
                    }
                }
                let names: Vec<&str> = users.iter().map(|u| u.domain.as_str()).collect();
                let _ = guard.failed(Failure {
                    id: id.to_string(),
                    server: w.server.clone(),
                    what,
                    kind: Kind::SplitBrain,
                    holder: Some(h.to_string()),
                    error: format!(
                        "abe gave volume {id} to {h} (epoch {}, vm {}) while {} on this box still use{} it; paused {}",
                        claim.epoch,
                        claim.vm.as_deref().unwrap_or("-"),
                        if names.is_empty() { "processes".to_string() } else { names.join(", ") },
                        if names.len() == 1 { "s" } else { "" },
                        if paused.is_empty() { "nothing".to_string() } else { paused.iter().map(|p| p.domain.as_str()).collect::<Vec<_>>().join(", ") }
                    ),
                });
                guard.set_paused(id, paused);
            } else {
                if let Err(e) = hv.nvme.disconnect_ctrl(&c.name).await {
                    tracing::error!(ctrl = %c.name, "{e:#}");
                }
                let _ = guard.failed(Failure {
                    id: id.to_string(),
                    server: w.server.clone(),
                    what,
                    kind: Kind::LostToHolder,
                    holder: Some(h.to_string()),
                    error: format!(
                        "{} was {} for over {}s: abe gave volume {id} to {h} (epoch {}); disconnected it here",
                        c.name,
                        c.state,
                        cfg.stuck.as_secs(),
                        claim.epoch
                    ),
                });
            }
        }
        _ => {
            let _ = guard.failed(stuck(format!(
                "{} has been {} for over {}s; the claim is still {} (epoch {}), so abe or the path to it is away",
                c.name,
                c.state,
                cfg.stuck.as_secs(),
                claim.holder.as_deref().unwrap_or("nobody's"),
                claim.epoch
            )));
        }
    }
}

/// Run the watch for ever: a pass now (at start), then every `cfg.every`.
pub async fn watch(
    hv: Arc<crate::libvirt::Virsh>,
    store: crate::store::Store,
    hosts: Vec<xdebbie_core::Host>,
    cfg: WatchCfg,
) {
    let mut mem = Memory::default();
    loop {
        watch_pass(&hv, &store, &hosts, &cfg, &mut mem).await;
        tokio::time::sleep(cfg.every).await;
    }
}

// ---------- API ----------

/// `POST /v1/fenced/retry` and `/v1/agent/fenced/retry`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetryReq {
    /// The box the volume is given up on (`box` in the list).
    #[serde(default, rename = "box")]
    pub box_name: String,
    /// Where the list reached that box (`agent` in the list); empty for
    /// the box asked.
    #[serde(default)]
    pub agent: String,
    pub id: String,
    /// Logins of the admins who approved (two different ones), or
    #[serde(default)]
    pub admins: Vec<String>,
    /// the owner who did.
    #[serde(default)]
    pub owner: Option<String>,
}

/// `GET /v1/fenced`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct List {
    pub volumes: Vec<Entry>,
    /// Boxes that did not answer: `{agent, error}`.
    #[serde(default)]
    pub unreachable: Vec<BTreeMap<String, String>>,
}

#[derive(Clone)]
pub struct FencedApi {
    pub guard: Arc<Guard>,
    pub store: crate::store::Store,
    pub http: reqwest::Client,
    pub tokens: Option<Arc<crate::token::Tokens>>,
    /// This box's own API URL, never asked over the network.
    pub me_url: String,
}

/// `/fenced`, `/fenced/retry` (this box and every box it knows of) and
/// `/agent/fenced`, `/agent/fenced/retry` (this box only), under `/v1`.
pub fn router(api: FencedApi) -> axum::Router {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/fenced", get(list_all))
        .route("/fenced/retry", post(retry_any))
        .route("/agent/fenced", post(list_mine))
        .route("/agent/fenced/retry", post(retry_mine))
        .with_state(api)
}

use axum::{Json, extract::State, http::StatusCode};

type R<T> = Result<Json<T>, crate::api::ApiErr>;

fn approve_reply(g: &Guard, q: &RetryReq) -> R<Entry> {
    match g.approve(&q.id, &q.admins, q.owner.as_deref()) {
        Ok(mut e) => {
            e.box_name = g.me.clone();
            Ok(Json(e))
        }
        Err(ApproveErr::NotFound) => Err(crate::api::ApiErr::status(
            StatusCode::NOT_FOUND,
            format!("box {} has nothing on volume {}", g.me, q.id),
        )),
        Err(ApproveErr::NotEnough) => Err(crate::api::ApiErr::status(
            StatusCode::FORBIDDEN,
            "a retry needs two different admins, or an owner",
        )),
    }
}

async fn list_mine(State(a): State<FencedApi>) -> Json<Vec<Entry>> {
    Json(a.guard.list())
}

async fn retry_mine(State(a): State<FencedApi>, Json(q): Json<RetryReq>) -> R<Entry> {
    approve_reply(&a.guard, &q)
}

/// The agent URLs of the other boxes in this box's store.
async fn agents(a: &FencedApi) -> BTreeSet<String> {
    let me = a.me_url.trim_end_matches('/').to_ascii_lowercase();
    a.store
        .read()
        .await
        .hosts
        .values()
        .filter_map(|h| h.agent.clone())
        .map(|u| u.trim_end_matches('/').to_string())
        .filter(|u| u.to_ascii_lowercase() != me)
        .collect()
}

async fn agent_post<Req: Serialize, Resp: serde::de::DeserializeOwned>(
    a: &FencedApi,
    agent: &str,
    path: &str,
    body: &Req,
) -> Result<Resp, (u16, String)> {
    let mut r = a
        .http
        .post(format!("{agent}/v1/agent/{path}"))
        .timeout(Duration::from_secs(4))
        .json(body);
    if let Some(t) = &a.tokens {
        r = r.bearer_auth(t.get().await.current);
    }
    let resp = r.send().await.map_err(|e| (502, format!("{e}")))?;
    let st = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !st.is_success() {
        let msg = serde_json::from_str::<xdebbie_core::ApiError>(&text)
            .map(|e| e.error)
            .unwrap_or(text);
        return Err((st.as_u16(), msg));
    }
    serde_json::from_str(&text).map_err(|e| (502, format!("{e}")))
}

async fn list_all(State(a): State<FencedApi>) -> Json<List> {
    let mut out = List {
        volumes: a.guard.list(),
        ..Default::default()
    };
    let others = agents(&a).await;
    let got = futures::future::join_all(others.iter().map(|ag| {
        let a = &a;
        async move {
            (
                ag.clone(),
                agent_post::<_, Vec<Entry>>(a, ag, "fenced", &serde_json::json!({})).await,
            )
        }
    }))
    .await;
    for (ag, r) in got {
        match r {
            Ok(v) => out.volumes.extend(v.into_iter().map(|mut e| {
                e.agent = ag.clone();
                e
            })),
            // An older daemon has no such route: nothing to show from it.
            Err((404, _)) => {}
            Err((_, e)) => out
                .unreachable
                .push(BTreeMap::from([("agent".into(), ag), ("error".into(), e)])),
        }
    }
    out.volumes
        .sort_by(|x, y| (&x.box_name, &x.id).cmp(&(&y.box_name, &y.id)));
    Json(out)
}

async fn retry_any(State(a): State<FencedApi>, Json(q): Json<RetryReq>) -> R<Entry> {
    if !approval_ok(&q.admins, q.owner.as_deref()) {
        return Err(crate::api::ApiErr::status(
            StatusCode::FORBIDDEN,
            "a retry needs two different admins, or an owner",
        ));
    }
    let agent = q.agent.trim_end_matches('/');
    if agent.is_empty() {
        return approve_reply(&a.guard, &q);
    }
    // Only an agent this box knows of: never a URL from the request.
    if !agents(&a).await.contains(agent) {
        return Err(crate::api::ApiErr::status(
            StatusCode::BAD_REQUEST,
            format!("{agent} is not the agent of any host this box knows"),
        ));
    }
    agent_post::<_, Entry>(&a, agent, "fenced/retry", &q)
        .await
        .map(|mut e| {
            e.agent = agent.to_string();
            Json(e)
        })
        .map_err(|(st, msg)| {
            crate::api::ApiErr::status(
                StatusCode::from_u16(st).unwrap_or(StatusCode::BAD_GATEWAY),
                format!("{agent}: {msg}"),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fail(id: &str, kind: Kind) -> Failure {
        Failure {
            id: id.into(),
            server: "https://192.0.2.1:2".into(),
            what: "vm web-1 root".into(),
            kind,
            holder: Some("box-b".into()),
            error: "held by box-b".into(),
        }
    }

    #[test]
    fn the_pause_doubles_from_one_second_to_the_cap() {
        let b = Backoff::default();
        let secs: Vec<u64> = (1..=11).map(|n| b.pause(n).as_secs()).collect();
        assert_eq!(secs, vec![1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300]);
        assert!(!b.at_cap(9));
        assert!(b.at_cap(10));
        assert_eq!(b.pause(1000).as_secs(), 300, "no overflow");
        // jitter: 80% to 120%, never above the cap
        assert_eq!(
            b.jitter(Duration::from_secs(10), 0.0),
            Duration::from_secs(8)
        );
        assert_eq!(
            b.jitter(Duration::from_secs(10), 1.0),
            Duration::from_secs(12)
        );
        assert_eq!(
            b.jitter(Duration::from_secs(300), 1.0),
            Duration::from_secs(300)
        );
    }

    #[test]
    fn a_refusal_backs_off_then_gives_up_at_the_cap() {
        let g = Guard::open(None, "box-a", Backoff::default());
        let t0 = Utc::now();
        assert!(!g.gate_at("v", t0).unwrap(), "nothing recorded: go");
        let mut now = t0;
        for n in 1..=9 {
            g.failed_at(fail("v", Kind::ClaimRefused), now, 0.5);
            let e = g.get("v").unwrap();
            assert_eq!(e.attempts, n);
            assert!(e.given_up.is_none(), "not given up at try {n}");
            assert!(g.gate_at("v", now).is_err(), "backing off after try {n}");
            now = e.next.unwrap();
            assert!(g.gate_at("v", now).is_ok(), "may try again after the pause");
        }
        let err = g.failed_at(fail("v", Kind::ClaimRefused), now, 0.5);
        assert!(err.to_string().contains("two admins or an owner"), "{err}");
        let e = g.get("v").unwrap();
        assert!(e.given_up.is_some() && e.next.is_none());
        // no automatic retry, however long one waits
        let later = now + chrono::Duration::days(30);
        let why = g.gate_at("v", later).unwrap_err().to_string();
        assert!(
            why.contains("gave up") && why.contains("two admins or an owner"),
            "{why}"
        );
    }

    #[test]
    fn abe_away_backs_off_but_never_gives_up() {
        let g = Guard::open(None, "box-a", Backoff::default());
        let mut now = Utc::now();
        for _ in 0..40 {
            g.failed_at(fail("v", Kind::Unreachable), now, 0.5);
            now = g.get("v").unwrap().next.unwrap();
        }
        let e = g.get("v").unwrap();
        assert!(e.given_up.is_none());
        assert!(g.gate_at("v", now).is_ok());
        g.ok("v");
        assert!(g.get("v").is_none());
    }

    #[test]
    fn a_split_brain_is_given_up_at_once() {
        let g = Guard::open(None, "box-a", Backoff::default());
        g.failed_at(fail("v", Kind::SplitBrain), Utc::now(), 0.5);
        assert!(g.get("v").unwrap().given_up.is_some());
    }

    #[test]
    fn a_give_up_outlasts_a_restart() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("fenced.json");
        let g = Guard::open(Some(p.clone()), "box-a", Backoff::default());
        g.failed_at(fail("v", Kind::SplitBrain), Utc::now(), 0.5);
        drop(g);
        let g = Guard::open(Some(p.clone()), "box-a", Backoff::default());
        let far = Utc::now() + chrono::Duration::days(365);
        assert!(
            g.gate_at("v", far).is_err(),
            "still given up after a restart"
        );
        // a ledger that does not parse is moved aside, not silently lost
        std::fs::write(&p, "{not json").unwrap();
        let g = Guard::open(Some(p.clone()), "box-a", Backoff::default());
        assert!(g.list().is_empty());
        assert!(p.with_extension("json.bad").exists());
    }

    #[test]
    fn one_admin_is_not_enough_two_admins_or_an_owner_are() {
        assert!(!approval_ok(&[], None));
        assert!(!approval_ok(&["alice".into()], None));
        assert!(
            !approval_ok(&["alice".into(), "Alice ".into()], None),
            "the same admin twice"
        );
        assert!(!approval_ok(&["alice".into(), " ".into()], Some("  ")));
        assert!(approval_ok(&["alice".into(), "bob".into()], None));
        assert!(approval_ok(&[], Some("carol")));

        let g = Guard::open(None, "box-a", Backoff::default());
        assert_eq!(
            g.approve("nope", &["a".into(), "b".into()], None),
            Err(ApproveErr::NotFound)
        );
        g.failed_at(fail("v", Kind::SplitBrain), Utc::now(), 0.5);
        assert_eq!(
            g.approve("v", &["alice".into()], None),
            Err(ApproveErr::NotEnough)
        );
        assert!(g.gate("v").is_err(), "one admin left it given up");
        let e = g
            .approve("v", &["alice".into(), "bob".into()], None)
            .unwrap();
        assert_eq!(e.approved.as_ref().unwrap().admins, vec!["alice", "bob"]);
        assert!(
            g.gate("v").unwrap(),
            "approved: go, and take the claim over"
        );
        // and an owner alone
        g.failed_at(fail("w", Kind::SplitBrain), Utc::now(), 0.5);
        let e = g.approve("w", &[], Some("carol")).unwrap();
        assert_eq!(e.approved.unwrap().owner.as_deref(), Some("carol"));
        assert!(g.gate("w").unwrap());
    }

    #[test]
    fn an_approved_retry_that_fails_again_needs_a_new_approval() {
        let g = Guard::open(
            None,
            "box-a",
            Backoff {
                first: Duration::from_secs(1),
                cap: Duration::from_secs(1),
            },
        );
        g.failed_at(fail("v", Kind::ClaimRefused), Utc::now(), 0.5);
        assert!(
            g.get("v").unwrap().given_up.is_some(),
            "cap 1 s: the first refusal gives up"
        );
        g.approve("v", &[], Some("carol")).unwrap();
        g.failed_at(fail("v", Kind::ClaimRefused), Utc::now(), 0.5);
        let e = g.get("v").unwrap();
        assert!(e.given_up.is_some() && e.approved.is_none());
    }

    fn ctrl(name: &str, state: &str) -> crate::abe::Ctrl {
        crate::abe::Ctrl {
            name: name.into(),
            transport: "tcp".into(),
            subsysnqn: format!("{:0>32}", name.trim_start_matches("nvme")),
            state: state.into(),
            traddr: "192.0.2.1".into(),
            port: 23001,
            namespaces: vec![format!("{name}n1")],
        }
    }

    fn wcfg() -> WatchCfg {
        WatchCfg {
            every: Duration::from_secs(30),
            orphan_grace: Duration::from_secs(120),
            stuck: Duration::from_secs(120),
            ports: 23000..=23999,
        }
    }

    #[test]
    fn the_orphan_plan_never_drops_a_controller_in_use() {
        let seen = vec![
            Seen {
                ctrl: ctrl("nvme1", "connecting"),
                open: false,
                wanted: false,
            },
            Seen {
                ctrl: ctrl("nvme2", "connecting"),
                open: true,
                wanted: false,
            },
            Seen {
                ctrl: ctrl("nvme3", "live"),
                open: false,
                wanted: true,
            },
            Seen {
                ctrl: ctrl("nvme4", "live"),
                open: false,
                wanted: false,
            },
            Seen {
                ctrl: ctrl("nvme5", "connecting"),
                open: true,
                wanted: true,
            },
        ];
        let mut mem = Memory::default();
        let t0 = Instant::now();
        let never = |_: &str| false;
        let first = plan(&seen, &mut mem, t0, &wcfg(), &never);
        assert!(
            first.iter().all(|(_, a)| *a != Act::DropOrphan),
            "nothing dropped on first sight: {first:?}"
        );
        let later = plan(
            &seen,
            &mut mem,
            t0 + Duration::from_secs(121),
            &wcfg(),
            &never,
        );
        let act = |n: &str| later.iter().find(|(c, _)| c == n).unwrap().1.clone();
        assert_eq!(act("nvme1"), Act::DropOrphan);
        assert_eq!(act("nvme2"), Act::CheckClaim, "open: never an orphan");
        assert_eq!(act("nvme3"), Act::Healthy);
        assert_eq!(act("nvme4"), Act::DropOrphan, "unused, even if live");
        assert_eq!(act("nvme5"), Act::CheckClaim);
        // one this process connected lately is not an orphan yet
        let recent = |id: &str| id.ends_with('4');
        let mut mem2 = Memory::default();
        plan(&seen, &mut mem2, t0, &wcfg(), &recent);
        let p = plan(
            &seen,
            &mut mem2,
            t0 + Duration::from_secs(500),
            &wcfg(),
            &recent,
        );
        assert_eq!(p.iter().find(|(c, _)| c == "nvme4").unwrap().1, Act::Keep);
        // a controller that comes back into use starts its grace over
        let mut s2 = seen.clone();
        s2[0].wanted = true;
        let p = plan(
            &s2,
            &mut mem,
            t0 + Duration::from_secs(130),
            &wcfg(),
            &never,
        );
        assert_ne!(p[0].1, Act::DropOrphan);
    }

    #[test]
    fn only_abe_tcp_controllers_count() {
        let mut c = ctrl("nvme0", "live");
        assert!(c.is_abe(23000..=23999));
        c.transport = "pcie".into();
        assert!(!c.is_abe(23000..=23999), "a local disk");
        let mut c = ctrl("nvme0", "live");
        c.port = 4420;
        assert!(!c.is_abe(23000..=23999), "not an abe port");
        let mut c = ctrl("nvme0", "live");
        c.subsysnqn = "nqn.2014-08.org.nvmexpress:uuid:x".into();
        assert!(!c.is_abe(23000..=23999), "not an abe volume id");
    }

    #[test]
    fn dev_links_map_back_to_volume_ids() {
        assert_eq!(
            id_of_dev("/dev/disk/by-id/nvme-uuid.01234567-89ab-cdef-0123-456789abcdef").as_deref(),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(id_of_dev("/var/lib/libvirt/images/x.qcow2"), None);
        assert_eq!(id_of_dev("/dev/disk/by-id/nvme-uuid.zz"), None);
    }

    // ---------- against a fake abe, stub nvme and virsh ----------

    use std::os::unix::fs::PermissionsExt;

    const HELD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const FREE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const RACED: &str = "cccccccccccccccccccccccccccccccc";
    const MINE: &str = "dddddddddddddddddddddddddddddddd";

    /// abe 0.10's claim routes: HELD is box-b's, FREE nobody's, RACED is
    /// free to read but taken (409, box-c) when claimed. Records calls.
    async fn fake_abe() -> (String, Arc<Mutex<Vec<String>>>) {
        use axum::{Json, Router, extract::Path, http::StatusCode, routing::get};
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let (c1, c2, c3) = (calls.clone(), calls.clone(), calls.clone());
        let r = Router::new()
            .route(
                "/version",
                get(|| async { Json(serde_json::json!({"version": "0.13.0", "features": ["name", "base", "clone", "fence", "claim", "release"]})) }),
            )
            .route(
                "/claim/{id}",
                get(move |Path(id): Path<String>| {
                    let c = c1.clone();
                    async move {
                        c.lock().unwrap().push(format!("GET {id}"));
                        let holder = if id == MINE { Some("box-a") } else { (id == HELD).then_some("box-b") };
                        Json(serde_json::json!({"epoch": if id == MINE { 7 } else if holder.is_some() { 3 } else { 0 }, "holder": holder,
                            "vm": null, "since": null, "client": holder.map(|_| "192.0.2.2"), "hostnqn": null}))
                    }
                })
                .post(move |Path(id): Path<String>, Json(b): Json<serde_json::Value>| {
                    let c = c2.clone();
                    async move {
                        c.lock().unwrap().push(format!("POST {id} {b}"));
                        if id == RACED {
                            return (StatusCode::CONFLICT, Json(serde_json::json!({"error": "epoch moved",
                                "epoch": 1, "holder": "box-c", "vm": null, "since": null, "client": "192.0.2.3", "hostnqn": null})));
                        }
                        (StatusCode::OK, Json(serde_json::json!({"message": "", "id": id, "port": "23007",
                            "traddr": "192.0.2.1", "nqn": id, "epoch": b["expect_epoch"].as_u64().unwrap() + 1,
                            "holder": b["holder"], "vm": b["vm"], "since": "x", "client": "192.0.2.9", "hostnqn": null})))
                    }
                }),
            )
            .route(
                "/claim/{id}/release",
                axum::routing::post(move |Path(id): Path<String>, Json(b): Json<serde_json::Value>| {
                    let c = c3.clone();
                    async move {
                        c.lock().unwrap().push(format!("RELEASE {id} {b}"));
                        Json(serde_json::json!({"epoch": b["expect_epoch"].as_u64().unwrap() + 1, "holder": null,
                            "vm": null, "since": "x", "client": null, "hostnqn": null}))
                    }
                }),
            );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, r).await.unwrap() });
        (url, calls)
    }

    fn stub(dir: &std::path::Path, name: &str, body: &str) -> String {
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.to_string_lossy().into()
    }

    fn virsh(dir: &std::path::Path, nvme_body: &str, virsh_body: &str) -> crate::libvirt::Virsh {
        let sys = dir.join("sys");
        std::fs::create_dir_all(&sys).unwrap();
        crate::libvirt::Virsh {
            bin: stub(dir, "virsh", virsh_body),
            seed_command: vec![],
            lvm: None,
            overlay: Arc::default(),
            abe: crate::abe::Client::new(),
            nvme: crate::abe::Nvme {
                nvme_bin: stub(dir, "nvme", nvme_body),
                sys_class: sys.to_string_lossy().into(),
                hostnqn_file: dir.join("hostnqn").to_string_lossy().into(),
                sys_block: dir.join("block").to_string_lossy().into(),
                proc_dir: dir.join("proc").to_string_lossy().into(),
                ..Default::default()
            },
            base_locks: Arc::default(),
            network: None,
            guard: Arc::new(Guard::open(None, "box-a", Backoff::default())),
        }
    }

    fn disk(server: &str, id: &str) -> xdebbie_core::Disk {
        xdebbie_core::Disk {
            role: xdebbie_core::DiskRole::Volume,
            server: server.into(),
            traddr: "192.0.2.1".into(),
            port: "23001".into(),
            id: id.into(),
            bytes: 1,
            populated: true,
            origin: None,
        }
    }

    /// A move's fences: the source's release hands off the epoch it
    /// released at; the destination claims at exactly that epoch without
    /// reading the claim, and a claim someone made in between is refused.
    #[tokio::test]
    async fn a_move_claims_at_exactly_the_epoch_the_source_released_at() {
        let t = tempfile::tempdir().unwrap();
        let (url, calls) = fake_abe().await;
        let hv = virsh(t.path(), "exit 0", "exit 1");
        // the source (box-a holds MINE at epoch 7): released at 8
        assert_eq!(hv.release_claim(&disk(&url, MINE)).await, Some(8));
        assert!(calls.lock().unwrap().iter().any(
            |c| c.starts_with(&format!("RELEASE {MINE}")) && c.contains(r#""expect_epoch":7"#)
        ));
        // not ours: nothing released, nothing handed off
        assert_eq!(hv.release_claim(&disk(&url, HELD)).await, None);

        // the destination, pinned at 8: one POST at 8, no GET
        let n = calls.lock().unwrap().len();
        hv.guard.pin(&Pins::from([(FREE.to_string(), 8)]));
        let mut f = disk(&url, FREE);
        hv.claim(&mut f, None, "volume pv-2", false).await.unwrap();
        let after: Vec<String> = calls.lock().unwrap()[n..].to_vec();
        assert!(!after.iter().any(|c| c.starts_with("GET")), "{after:?}");
        assert!(
            after.iter().any(
                |c| c.starts_with(&format!("POST {FREE}")) && c.contains(r#""expect_epoch":8"#)
            ),
            "{after:?}"
        );

        // someone claimed it since the hand-off: refused, not taken
        hv.guard.pin(&Pins::from([(RACED.to_string(), 8)]));
        let mut r = disk(&url, RACED);
        let e = hv
            .claim(&mut r, None, "volume pv-3", false)
            .await
            .unwrap_err();
        let e = format!("{e:#}");
        assert!(
            e.contains("handed it off at epoch 8") && e.contains("box-c"),
            "{e}"
        );
        hv.guard.unpin([FREE.to_string(), RACED.to_string()]);
        assert_eq!(hv.guard.pinned(FREE), None);
    }

    #[tokio::test]
    async fn a_claim_held_by_another_box_is_never_connected_or_taken() {
        let t = tempfile::tempdir().unwrap();
        let (url, calls) = fake_abe().await;
        let log = t.path().join("argv");
        let hv = virsh(
            t.path(),
            &format!("echo \"$@\" >> {}", log.display()),
            "exit 1",
        );
        std::fs::write(
            t.path().join("hostnqn"),
            "nqn.2014-08.org.nvmexpress:uuid:box-a\n",
        )
        .unwrap();
        let argv = || std::fs::read_to_string(&log).unwrap_or_default();

        // another box holds it: no POST, no connect, recorded
        let mut d = disk(&url, HELD);
        let e = hv
            .claim_connect(&mut d, None, "volume pv-1")
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("claim refused"), "{e:#}");
        assert!(format!("{e:#}").contains("box-b"), "{e:#}");
        assert!(!argv().contains("connect"), "nothing connected: {}", argv());
        assert!(
            !calls.lock().unwrap().iter().any(|c| c.starts_with("POST")),
            "never claimed"
        );
        let ent = hv.guard.get(HELD).unwrap();
        assert_eq!(
            (ent.kind, ent.holder.as_deref()),
            (Kind::ClaimRefused, Some("box-b"))
        );
        // straight away again: backing off, abe not even asked
        let n = calls.lock().unwrap().len();
        let e = hv
            .claim_connect(&mut d, None, "volume pv-1")
            .await
            .unwrap_err();
        assert!(e.to_string().contains("backing off"), "{e}");
        assert_eq!(calls.lock().unwrap().len(), n);

        // a 409 naming someone else: refused too, no connect
        let mut r = disk(&url, RACED);
        let e = hv
            .claim_connect(&mut r, None, "volume pv-3")
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("box-c"), "{e:#}");
        assert!(!argv().contains("connect"));

        // nobody's: claimed with the epoch it saw, then connected where
        // abe says, with a finite ctrl-loss-tmo
        let mut f = disk(&url, FREE);
        hv.claim_connect(&mut f, None, "volume pv-2").await.unwrap();
        let post = calls
            .lock()
            .unwrap()
            .iter()
            .find(|c| c.starts_with(&format!("POST {FREE}")))
            .cloned()
            .unwrap();
        assert!(
            post.contains(r#""holder":"box-a""#) && post.contains(r#""expect_epoch":0"#),
            "{post}"
        );
        assert!(
            post.contains("nqn.2014-08.org.nvmexpress:uuid:box-a"),
            "{post}"
        );
        assert_eq!(f.port, "23007");
        assert!(
            argv().contains(&format!("connect -t tcp -a 192.0.2.1 -s 23007 -n {FREE} --ctrl-loss-tmo 600 --reconnect-delay 10")),
            "{}",
            argv()
        );
        assert!(hv.guard.get(FREE).is_none());

        // an approved retry takes the claim from box-b
        hv.guard.failed(Failure {
            kind: Kind::SplitBrain,
            ..fail(HELD, Kind::SplitBrain)
        });
        assert!(hv.guard.approve(HELD, &["alice".into()], None).is_err());
        hv.guard
            .approve(HELD, &["alice".into(), "bob".into()], None)
            .unwrap();
        hv.claim_connect(&mut d, None, "volume pv-1").await.unwrap();
        let post = calls
            .lock()
            .unwrap()
            .iter()
            .find(|c| c.starts_with(&format!("POST {HELD}")))
            .cloned()
            .unwrap();
        assert!(post.contains(r#""expect_epoch":3"#), "{post}");
        assert!(argv().contains(&format!("-n {HELD}")));
        assert!(hv.guard.get(HELD).is_none(), "worked: forgotten");
    }

    #[tokio::test]
    async fn a_reset_connect_counts_as_fenced_off() {
        let t = tempfile::tempdir().unwrap();
        let (url, _) = fake_abe().await;
        let hv = virsh(
            t.path(),
            "echo 'could not add new controller: failed to connect socket: -111' >&2; exit 1",
            "exit 1",
        );
        let mut f = disk(&url, FREE);
        let e = hv
            .claim_connect(&mut f, None, "volume pv-2")
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("fenced off"), "{e:#}");
        assert_eq!(hv.guard.get(FREE).unwrap().kind, Kind::Fenced);
    }

    fn fake_ctrl(
        sys: &std::path::Path,
        name: &str,
        transport: &str,
        id: &str,
        port: u16,
        state: &str,
    ) {
        let d = sys.join(name);
        std::fs::create_dir_all(d.join(format!("{name}n1"))).unwrap();
        std::fs::write(d.join("transport"), format!("{transport}\n")).unwrap();
        std::fs::write(d.join("subsysnqn"), format!("{id}\n")).unwrap();
        std::fs::write(d.join("state"), format!("{state}\n")).unwrap();
        std::fs::write(
            d.join("address"),
            format!("traddr=192.0.2.1,trsvcid={port},src_addr=192.0.2.5\n"),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn the_watch_drops_orphans_and_nothing_in_use() {
        let t = tempfile::tempdir().unwrap();
        let log = t.path().join("argv");
        let id = |c: char| c.to_string().repeat(32);
        let dashed = {
            let s = id('4');
            format!(
                "{}-{}-{}-{}-{}",
                &s[0..8],
                &s[8..12],
                &s[12..16],
                &s[16..20],
                &s[20..]
            )
        };
        // virsh: one running domain, dom4, with volume 4444... as a disk
        let virsh_body = format!(
            "case \"$*\" in\n\
             *'list --all --name'*) echo dom4 ;;\n\
             *'list --name'*) echo dom4 ;;\n\
             *'domblklist dom4'*) printf ' Target   Source\\n------------------\\n sda   /dev/disk/by-id/nvme-uuid.{dashed}\\n' ;;\n\
             *) exit 1 ;;\n\
             esac"
        );
        let hv = virsh(
            t.path(),
            &format!("echo \"$@\" >> {}", log.display()),
            &virsh_body,
        );
        let sys = t.path().join("sys");
        fake_ctrl(&sys, "nvme1", "tcp", &id('1'), 23001, "connecting"); // the orphan
        fake_ctrl(&sys, "nvme2", "tcp", &id('2'), 23002, "live"); // open by a process
        fake_ctrl(&sys, "nvme3", "pcie", &id('3'), 0, "live"); // a local disk
        fake_ctrl(&sys, "nvme4", "tcp", &id('4'), 23004, "live"); // dom4's disk
        fake_ctrl(&sys, "nvme5", "tcp", &id('5'), 4420, "connecting"); // not an abe port
        fake_ctrl(&sys, "nvme6", "tcp", &id('6'), 23006, "connecting"); // a held namespace
        let fd = t.path().join("proc/4242/fd");
        std::fs::create_dir_all(&fd).unwrap();
        std::os::unix::fs::symlink("/dev/nvme2n1", fd.join("7")).unwrap();
        std::fs::create_dir_all(t.path().join("block/nvme6n1/holders/dm-0")).unwrap();
        let store = crate::store::Store::open(t.path().join("state.json")).unwrap();
        let host: xdebbie_core::Host =
            serde_json::from_value(serde_json::json!({"name": "h1", "uri": "qemu:///system"}))
                .unwrap();
        let cfg = WatchCfg {
            orphan_grace: Duration::ZERO,
            ..wcfg()
        };
        let mut mem = Memory::default();
        watch_pass(&hv, &store, &[host], &cfg, &mut mem).await;
        let argv = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(argv.trim(), "disconnect -d nvme1", "only the orphan goes");
    }

    #[tokio::test]
    async fn the_watch_pauses_a_vm_in_a_split_brain_and_never_disconnects_it() {
        let t = tempfile::tempdir().unwrap();
        let (url, _) = fake_abe().await;
        let (nlog, vlog) = (t.path().join("nvme-argv"), t.path().join("virsh-argv"));
        let dashed = format!(
            "{}-{}-{}-{}-{}",
            &HELD[0..8],
            &HELD[8..12],
            &HELD[12..16],
            &HELD[16..20],
            &HELD[20..]
        );
        let virsh_body = format!(
            "echo \"$@\" >> {}\n\
             case \"$*\" in\n\
             *'list --all --name'*) echo dom7 ;;\n\
             *'list --name'*) echo dom7 ;;\n\
             *'domblklist dom7'*) printf ' Target   Source\\n------------------\\n sda   /dev/disk/by-id/nvme-uuid.{dashed}\\n' ;;\n\
             *suspend*|*resume*) exit 0 ;;\n\
             *) exit 1 ;;\n\
             esac",
            vlog.display()
        );
        let hv = virsh(
            t.path(),
            &format!("echo \"$@\" >> {}", nlog.display()),
            &virsh_body,
        );
        fake_ctrl(
            &t.path().join("sys"),
            "nvme7",
            "tcp",
            HELD,
            23007,
            "connecting",
        );
        let fd = t.path().join("proc/99/fd");
        std::fs::create_dir_all(&fd).unwrap();
        std::os::unix::fs::symlink("/dev/nvme7n1", fd.join("3")).unwrap();
        let store = crate::store::Store::open(t.path().join("state.json")).unwrap();
        let vol: xdebbie_core::Volume = serde_json::from_value(serde_json::json!({
            "id": HELD, "name": "pv-7", "server": url, "traddr": "192.0.2.1", "port": "23007", "bytes": 1,
            "attached": {"vm": uuid::Uuid::nil(), "host": "h1", "target": "sda"},
            "created": "2026-11-28T00:00:00Z", "updated": "2026-11-28T00:00:00Z"
        }))
        .unwrap();
        store
            .update(|s| {
                s.volumes.insert(HELD.into(), vol);
            })
            .await
            .unwrap();
        let host: xdebbie_core::Host =
            serde_json::from_value(serde_json::json!({"name": "h1", "uri": "qemu:///system"}))
                .unwrap();
        let cfg = WatchCfg {
            stuck: Duration::ZERO,
            orphan_grace: Duration::ZERO,
            ..wcfg()
        };
        let mut mem = Memory::default();
        watch_pass(&hv, &store, std::slice::from_ref(&host), &cfg, &mut mem).await;
        assert!(
            !std::fs::read_to_string(&nlog)
                .unwrap_or_default()
                .contains("disconnect"),
            "open: never disconnected"
        );
        assert!(
            std::fs::read_to_string(&vlog)
                .unwrap()
                .contains("suspend dom7")
        );
        let e = hv.guard.get(HELD).unwrap();
        assert_eq!(e.kind, Kind::SplitBrain);
        assert!(e.given_up.is_some(), "given up at once");
        assert_eq!(
            e.paused,
            vec![Paused {
                uri: "qemu:///system".into(),
                domain: "dom7".into()
            }]
        );
        // a second pass changes nothing: no second suspend, no new count
        watch_pass(&hv, &store, std::slice::from_ref(&host), &cfg, &mut mem).await;
        assert_eq!(
            std::fs::read_to_string(&vlog)
                .unwrap()
                .matches("suspend")
                .count(),
            1
        );
        assert_eq!(hv.guard.get(HELD).unwrap().attempts, 1);
        // approved: the claim is taken back; live again: resumed, forgotten
        hv.guard.approve(HELD, &[], Some("carol")).unwrap();
        watch_pass(&hv, &store, std::slice::from_ref(&host), &cfg, &mut mem).await;
        std::fs::write(t.path().join("sys/nvme7/state"), "live\n").unwrap();
        watch_pass(&hv, &store, std::slice::from_ref(&host), &cfg, &mut mem).await;
        assert!(
            std::fs::read_to_string(&vlog)
                .unwrap()
                .contains("resume dom7")
        );
        assert!(hv.guard.get(HELD).is_none());
    }

    #[tokio::test]
    async fn the_settings_token_lists_and_approves_but_one_admin_is_not_enough() {
        use crate::token::Tokens;
        use xdebbie_core::TokenSet;
        let t = tempfile::tempdir().unwrap();
        let tokens = Arc::new(
            Tokens::in_memory(TokenSet {
                current: "secret".into(),
                previous: None,
            })
            .with_settings_token(Some("page".into())),
        );
        let guard = Arc::new(Guard::open(
            Some(t.path().join("fenced.json")),
            "box-a",
            Backoff::default(),
        ));
        guard.failed(fail(HELD, Kind::SplitBrain));
        let api = FencedApi {
            guard: guard.clone(),
            store: crate::store::Store::open(t.path().join("s.json")).unwrap(),
            http: reqwest::Client::new(),
            tokens: Some(tokens.clone()),
            me_url: "http://box-a:23443".into(),
        };
        let app = axum::Router::new().nest(
            "/v1",
            router(api).layer(axum::middleware::from_fn_with_state(
                Some(tokens),
                crate::api::authenticate,
            )),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let c = reqwest::Client::new();
        let list: List = c
            .get(format!("{url}/v1/fenced"))
            .bearer_auth("page")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list.volumes.len(), 1);
        assert_eq!(
            (list.volumes[0].box_name.as_str(), list.volumes[0].kind),
            ("box-a", Kind::SplitBrain)
        );
        let retry = |b: serde_json::Value| {
            c.post(format!("{url}/v1/fenced/retry"))
                .bearer_auth("page")
                .json(&b)
                .send()
        };
        let r = retry(serde_json::json!({"box": "box-a", "id": HELD, "admins": ["alice"]}))
            .await
            .unwrap();
        assert_eq!(r.status(), 403);
        let r =
            retry(serde_json::json!({"box": "box-a", "id": HELD, "admins": ["alice", "ALICE"]}))
                .await
                .unwrap();
        assert_eq!(r.status(), 403, "the same admin twice");
        assert!(guard.gate(HELD).is_err(), "still given up");
        let r = retry(serde_json::json!({"box": "box-b", "agent": "http://192.0.2.66:23443", "id": HELD, "owner": "carol"})).await.unwrap();
        assert_eq!(r.status(), 400, "never an agent the store does not know");
        let r = retry(serde_json::json!({"box": "box-a", "id": HELD, "admins": ["alice", "bob"]}))
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert!(guard.gate(HELD).unwrap());
        // the settings token opens these two, not the box routes
        let r = c
            .post(format!("{url}/v1/agent/fenced"))
            .bearer_auth("page")
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403);
        let r = c
            .post(format!("{url}/v1/agent/fenced"))
            .bearer_auth("secret")
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
    }
}
