// SPDX-License-Identifier: GPL-3.0-or-later
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
};

use serde::Deserialize;
use tracing::warn;
use xdebbie_core::{Host, PlacementPolicy};

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct Config {
    /// API listen address. Omit it to listen on the IP of the interface
    /// that holds the default route, port 23443. An explicit value always
    /// wins: `0.0.0.0:23443` listens on every address.
    #[serde(default)]
    pub listen: Option<SocketAddr>,
    /// URL peers and clients use to reach this box's API, e.g.
    /// `https://node0.example.net:23443`. Default: scheme + the listen
    /// address, with an unspecified IP (0.0.0.0) replaced by the
    /// default-route interface address.
    #[serde(default)]
    pub advertise_url: Option<String>,
    #[serde(default = "d_state")]
    pub state_file: PathBuf,
    /// File holding the API bearer token. Unset = no auth (lab use only).
    #[serde(default)]
    pub token_file: Option<PathBuf>,
    /// A second token that opens `/v1/settings` and nothing else, for a
    /// caller that only flips the runtime settings (the aviary page).
    #[serde(default)]
    pub settings_token_file: Option<PathBuf>,
    /// A token that lists and decides xdj client enrolments and nothing
    /// else, for the aviary page, where admins approve them.
    #[serde(default)]
    pub enroll_token_file: Option<PathBuf>,
    /// A token that lists and decides the enrolments of boxes and nothing
    /// else, for the aviary page. An approved box gets the cluster token.
    #[serde(default)]
    pub boxes_token_file: Option<PathBuf>,
    /// A token that opens the placement dry run (`POST /v1/schedule`) and
    /// nothing else, for a caller that asks whether one more VM would fit
    /// before it asks for one (the aviary page's Add node).
    #[serde(default)]
    pub schedule_token_file: Option<PathBuf>,
    /// A token that opens the volume API (`/v1/volumes...`) and `GET
    /// /v1/qos` and nothing else, for a CSI driver (abe-csi) that creates,
    /// attaches, grows and deletes volumes but must not touch VMs, hosts,
    /// tokens or settings.
    #[serde(default)]
    pub volumes_token_file: Option<PathBuf>,
    /// A token that opens `GET /v1/dns` and nothing else: names and
    /// addresses for a DNS zone leader, without VMs' user data or keys.
    #[serde(default)]
    pub dns_token_file: Option<PathBuf>,
    /// PEM certificate chain and key. Both set = HTTPS; neither = plain HTTP.
    #[serde(default)]
    pub tls_cert: Option<PathBuf>,
    #[serde(default)]
    pub tls_key: Option<PathBuf>,
    /// CA certificate this box's API cert chains to (bootstrap writes
    /// `/etc/xdebbie/api-ca.pem`). Trusted by this daemon when it forwards
    /// to the leader, and exported as `XDEBBIE_CA` for xdctl.
    #[serde(default = "d_ca_file")]
    pub ca_file: PathBuf,
    /// Directory of `*.pem` CA certificates for other boxes
    /// (`/etc/xdebbie/peers/<host>.pem`). Every file in it is trusted in
    /// addition to `ca_file`, so a follower can verify the leader's cert.
    #[serde(default = "d_peer_ca_dir")]
    pub peer_ca_dir: PathBuf,
    /// Cluster CA private key. Present only on the box that was
    /// bootstrapped first; it signs enrolments (`xdctl approve`).
    #[serde(default = "d_ca_key")]
    pub ca_key: PathBuf,
    /// API of the box holding the CA key, set by `bootstrap --join`.
    /// Enrolment calls that land here are forwarded there.
    #[serde(default)]
    pub ca_url: Option<String>,
    /// `[ca_openbao]`: sign with the cluster CA key held in OpenBao's
    /// Transit engine instead of `ca_key` (docs/compute/security.md).
    /// Every box configured with it can approve enrolments.
    #[serde(default)]
    pub ca_openbao: Option<crate::bootstrap::ca_openbao::OpenBaoCa>,
    /// `[frontdoor]`: one LAN address any box can hold, elected by VRRP
    /// (docs/network/frontdoor.md). Absent: no front door.
    #[serde(default)]
    pub frontdoor: Option<crate::frontdoor::FrontdoorConfig>,
    #[serde(default)]
    pub policy: PlacementPolicy,
    #[serde(default = "d_interval")]
    pub reconcile_interval_secs: u64,
    #[serde(default = "d_stale")]
    pub host_stale_secs: i64,
    /// How long a box that does not lead waits for the leader to sign an
    /// abe request (abe_sign.rs) before sending it unsigned. Every abe call
    /// on a follower waits on it.
    #[serde(default = "d_abe_sign_timeout")]
    pub abe_sign_timeout_secs: u64,
    /// Hard cap on VMs per box (specs/abe-storage-addr.md, "Box shares"):
    /// placement refuses a box that has this many. It is what keeps a
    /// box's VMs inside its address share, so it may not exceed the share
    /// (`[network] box_share_prefix`): 250 fits a /24.
    #[serde(default = "d_max_vms")]
    pub max_vms_per_box: usize,
    /// Path to the `virsh` binary on the xdebbied machine.
    #[serde(default = "d_virsh")]
    pub virsh: String,
    /// `nvme` and `qemu-img` binaries used for `storage = abe` disks, and the
    /// sysfs directory listing NVMe controllers (overridable for tests).
    #[serde(default = "d_nvme")]
    pub nvme: String,
    #[serde(default = "d_qemu_img")]
    pub qemu_img: String,
    #[serde(default = "d_nvme_sys")]
    pub nvme_sys: String,
    /// `nvme connect --ctrl-loss-tmo`: seconds the kernel keeps
    /// reconnecting a lost abe controller before it gives it up (default
    /// 600; -1 is for ever, as before 0.25).
    #[serde(default = "d_ctrl_loss_tmo")]
    pub nvme_ctrl_loss_tmo_secs: i64,
    /// `nvme connect --reconnect-delay`: seconds between those reconnects.
    #[serde(default = "d_reconnect_delay")]
    pub nvme_reconnect_delay_secs: u64,
    /// xdebbied's own retries of a claim or connect that failed: the
    /// first pause (default 1 s), doubling with jitter up to
    /// `nvme_retry_max_secs` (default 300). A refusal (claim held by
    /// another box, the port fenced off, a controller lost to another
    /// holder) is given up once the pause reaches the cap, until two
    /// admins or an owner approve a retry (docs/storage/fenced-volumes.md).
    #[serde(default = "d_retry_first")]
    pub nvme_retry_first_secs: u64,
    #[serde(default = "d_retry_max")]
    pub nvme_retry_max_secs: u64,
    /// Seconds between passes of the NVMe watch (orphans, lost and stuck
    /// controllers); 0 turns it off. Default 30.
    #[serde(default = "d_watch")]
    pub nvme_watch_secs: u64,
    /// A controller nothing on this box uses is disconnected after this
    /// long (default 120 s).
    #[serde(default = "d_grace")]
    pub nvme_orphan_grace_secs: u64,
    /// A controller in use and not live this long has its claim read
    /// (default 120 s).
    #[serde(default = "d_stuck")]
    pub nvme_stuck_secs: u64,
    /// abe's port range (`ABE_PORT_MIN`, `ABE_PORT_MAX`): only NVMe/TCP
    /// controllers to these ports are ever watched or disconnected.
    #[serde(default = "d_port_min")]
    pub abe_port_min: u16,
    #[serde(default = "d_port_max")]
    pub abe_port_max: u16,
    /// Command used to build the NoCloud seed ISO. `{out}`, `{user}`,
    /// `{meta}`, `{net}`, `{vendor}` are substituted.
    #[serde(default = "d_seed")]
    pub seed_command: Vec<String>,
    /// Hosts to register at startup (merged with persisted state).
    #[serde(default)]
    pub hosts: Vec<Host>,
    /// Take part in multicast discovery and election at startup (default:
    /// false). `PUT /v1/settings` turns it on and off while running.
    #[serde(default = "d_discovery")]
    pub enable_discovery: bool,
    /// Whether what the API saved beside `state_file` overrides this file
    /// at start (default: true): `settings.json` (`PUT /v1/settings`) for
    /// `enable_discovery` and `[network] mesh_routed`, `mesh.json` (`PUT
    /// /v1/mesh`) for `[mesh]`, `client-config.json` (`PUT
    /// /v1/client-config`) for `[clients]`. false: this file wins at start,
    /// and an API change lasts until the next start. Either way every
    /// disagreement is logged at start (crate::sources).
    /// docs/reference/settings-sources.md.
    #[serde(default = "d_api_overrides_configfile")]
    pub api_overrides_configfile: bool,
    /// Multicast address for discovery
    #[serde(default = "d_multicast")]
    pub multicast_addr: String,
    /// Hear unsigned discovery messages too. Discovery is signed with the
    /// cluster token (docs/network/discovery.md); set this only while a rolling
    /// upgrade still has boxes whose daemon does not sign.
    #[serde(default)]
    pub discovery_accept_unsigned: bool,
    /// LVM volume group for VM disks (optional, uses qcow2 if not set)
    #[serde(default)]
    pub volume_group: Option<String>,
    /// Thin pool name for thin provisioning (optional)
    #[serde(default)]
    pub thin_pool: Option<String>,
    /// Geneve mesh between hypervisors (`[mesh]`). On by default; absent
    /// means "mesh on the first host's bridge with a managed WireGuard
    /// underlay" (`mesh_config`). Set `enabled = false` to opt out.
    #[serde(default)]
    pub mesh: Option<crate::mesh::MeshConfig>,
    /// What this hub tells its xdj clients (`[clients]`): DNS zones with
    /// their resolvers, search domains in order, a welcome banner. Served at
    /// `GET /v1/client-config` (public: nothing secret here); a `PUT` there
    /// overrides it (client-config.json beside `state_file`).
    #[serde(default)]
    pub clients: Option<crate::client_config::ClientConfig>,
    /// Overlay addressing + built-in DHCP (`[network]`). Absent = VMs get no
    /// address from xdebbie and some other DHCP server must exist.
    #[serde(default)]
    pub network: Option<crate::dhcp::NetworkConfig>,
    /// Where each setting came from at load: this file or one the API
    /// saved (crate::sources). Not read from the file.
    #[serde(skip)]
    pub sources: crate::sources::Sources,
}

fn d_nvme() -> String {
    "nvme".into()
}
fn d_qemu_img() -> String {
    "qemu-img".into()
}
fn d_nvme_sys() -> String {
    "/sys/class/nvme".into()
}
fn d_ctrl_loss_tmo() -> i64 {
    crate::abe::CTRL_LOSS_TMO_SECS
}
fn d_reconnect_delay() -> u64 {
    crate::abe::RECONNECT_DELAY_SECS
}
fn d_retry_first() -> u64 {
    1
}
fn d_retry_max() -> u64 {
    300
}
fn d_watch() -> u64 {
    30
}
fn d_grace() -> u64 {
    120
}
fn d_stuck() -> u64 {
    120
}
fn d_port_min() -> u16 {
    23000
}
fn d_port_max() -> u16 {
    23999
}
fn d_api_overrides_configfile() -> bool {
    true
}

fn d_discovery() -> bool {
    false
}
fn d_multicast() -> String {
    "239.0.0.42:23442".to_string()
}
fn d_state() -> PathBuf {
    "/var/lib/xdebbie/state.json".into()
}
fn d_ca_file() -> PathBuf {
    "/etc/xdebbie/api-ca.pem".into()
}
fn d_peer_ca_dir() -> PathBuf {
    "/etc/xdebbie/peers".into()
}
fn d_ca_key() -> PathBuf {
    "/etc/xdebbie/api-ca-key.pem".into()
}
fn d_interval() -> u64 {
    5
}
fn d_stale() -> i64 {
    60
}
fn d_abe_sign_timeout() -> u64 {
    3
}
fn d_max_vms() -> usize {
    crate::shares::DEFAULT_MAX_VMS_PER_BOX
}
fn d_virsh() -> String {
    "virsh".into()
}
fn d_seed() -> Vec<String> {
    [
        "cloud-localds",
        "--network-config={net}",
        "--vendor-data={vendor}",
        "{out}",
        "{user}",
        "{meta}",
    ]
    .map(String::from)
    .to_vec()
}

/// Read `/proc/net/route` and return the IP address of the interface that
/// carries the default route (destination == 0.0.0.0, mask == 0.0.0.0).
/// Returns `None` if no default route is found or any parse step fails.
fn default_route_ip() -> Option<Ipv4Addr> {
    let table = std::fs::read_to_string("/proc/net/route").ok()?;
    // Find the default-route line: destination field (col 1) == "00000000"
    // and mask field (col 7) == "00000000".
    let iface = table.lines().skip(1).find_map(|line| {
        let mut cols = line.split_whitespace();
        let iface = cols.next()?;
        let dest = cols.next()?;
        // skip flags, refcnt, use, metric
        let _flags = cols.next()?;
        let _refs = cols.next()?;
        let _use = cols.next()?;
        let _metric = cols.next()?;
        let mask = cols.next()?;
        if dest == "00000000" && mask == "00000000" {
            Some(iface.to_string())
        } else {
            None
        }
    })?;

    // Walk the interface list via getifaddrs to find the IPv4 address
    // assigned to that interface.
    // SAFETY: standard getifaddrs usage; all pointers are checked before use.
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) != 0 {
            return None;
        }
        let mut cursor = ifap;
        let mut found: Option<Ipv4Addr> = None;
        while !cursor.is_null() {
            let ifa = &*cursor;
            if !ifa.ifa_name.is_null() && !ifa.ifa_addr.is_null() {
                let name = std::ffi::CStr::from_ptr(ifa.ifa_name).to_string_lossy();
                if name == iface {
                    let sa = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    if (*ifa.ifa_addr).sa_family as i32 == libc::AF_INET {
                        let octets = sa.sin_addr.s_addr.to_ne_bytes();
                        found = Some(Ipv4Addr::from(octets));
                        break;
                    }
                }
            }
            cursor = ifa.ifa_next;
        }
        libc::freeifaddrs(ifap);
        found
    }
}

pub const DEFAULT_PORT: u16 = 23443;

impl Config {
    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        let mut cfg: Self = toml::from_str(&std::fs::read_to_string(path)?)?;
        // What the API saved against what this file says, logged value by
        // value; then what `PUT /v1/settings` saved is laid over the file
        // (if api_overrides_configfile). The mesh and client config read
        // their own files the same way when they start.
        cfg.sources = crate::sources::gather(&cfg);
        crate::sources::log(&cfg.sources);
        crate::settings::apply_saved(&mut cfg);
        if let Some(n) = &cfg.network {
            n.validate()
                .map_err(|e| anyhow::anyhow!("[network]: {e}"))?;
        }
        cfg.validate_vm_cap()?;
        Ok(cfg)
    }

    /// `max_vms_per_box` is at least 1 and fits the address share.
    pub fn validate_vm_cap(&self) -> anyhow::Result<()> {
        if self.max_vms_per_box == 0 {
            anyhow::bail!("max_vms_per_box must be at least 1");
        }
        if let Some(n) = &self.network {
            let room = crate::shares::vm_capacity(n.box_share_prefix);
            if self.max_vms_per_box as u64 > room {
                anyhow::bail!(
                    "max_vms_per_box {} does not fit a /{} address share ({room} addresses): lower it or widen [network] box_share_prefix",
                    self.max_vms_per_box,
                    n.box_share_prefix
                );
            }
        }
        Ok(())
    }

    /// The effective `[mesh]` section: what was written, with an unset
    /// `bridge` resolved to the first configured host's bridge; or, with no
    /// section at all, the defaults (enabled, managed WireGuard) on that
    /// same bridge.
    pub fn mesh_config(&self) -> crate::mesh::MeshConfig {
        let mut m = self.mesh.clone().unwrap_or_default();
        if m.bridge.is_none() {
            m.bridge = self.hosts.first().map(|h| h.bridge.clone());
        }
        m
    }

    /// Bridge the DHCP responder listens on: explicit, else the mesh bridge
    /// (which itself defaults to the first configured host's bridge).
    pub fn dhcp_bridge(&self) -> Option<String> {
        let n = self.network.as_ref()?;
        n.bridge
            .clone()
            .or_else(|| Some(self.mesh_config().bridge()))
    }

    /// Resolve the effective listen address.
    ///
    /// Priority:
    ///   1. `listen` explicitly set in config — used as-is.
    ///   2. Auto-detected IP of the default-route interface, port 23443.
    ///   3. Fallback: `127.0.0.1:23443` (with a warning).
    pub fn effective_listen(&self) -> SocketAddr {
        // 1. Explicit config value.
        if let Some(addr) = self.listen {
            return addr;
        }

        // 2. Auto-detect from default route.
        if let Some(ip) = default_route_ip() {
            let addr = SocketAddr::new(IpAddr::V4(ip), DEFAULT_PORT);
            tracing::info!(
                "listen not configured — using default-route interface address {}",
                addr
            );
            return addr;
        }

        // 3. Last-resort fallback.
        warn!(
            "could not determine default-route IP; falling back to 127.0.0.1:{}. \
             Set `listen` in xdebbied.toml to fix peer discovery.",
            DEFAULT_PORT
        );
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), DEFAULT_PORT)
    }

    /// Where other boxes and xdctl reach this API (announced in discovery
    /// and `GET /v1/leader`).
    pub fn advertise_url(&self, listen: SocketAddr) -> String {
        if let Some(u) = &self.advertise_url {
            return u.trim_end_matches('/').to_string();
        }
        let scheme = if self.tls_cert.is_some() {
            "https"
        } else {
            "http"
        };
        let ip = if listen.ip().is_unspecified() {
            default_route_ip()
                .map(IpAddr::V4)
                .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
        } else {
            listen.ip()
        };
        format!("{scheme}://{}", SocketAddr::new(ip, listen.port()))
    }

    /// HTTP client for talking to other boxes (leader forwarding, token
    /// distribution): system roots plus `ca_file` and every `*.pem` in
    /// `peer_ca_dir`, so self-signed bootstrap certs verify.
    pub fn http_client(&self, timeout: std::time::Duration) -> reqwest::Client {
        use crate::bootstrap::api_tls::{load_ca_cert, load_ca_dir};
        let mut b = reqwest::Client::builder()
            .use_rustls_tls()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(timeout);
        let mut n = 0;
        if let Some(c) = load_ca_cert(&self.ca_file) {
            b = b.add_root_certificate(c);
            n += 1;
        }
        for c in load_ca_dir(&self.peer_ca_dir) {
            b = b.add_root_certificate(c);
            n += 1;
        }
        // Present our own cert: a box enrolled under the cluster CA is then
        // recognised by every other box without a bearer token.
        let mut ident = false;
        if let (Some(c), Some(k)) = (&self.tls_cert, &self.tls_key) {
            match (std::fs::read(c), std::fs::read(k)) {
                (Ok(mut pem), Ok(key)) => {
                    pem.push(b'\n');
                    pem.extend_from_slice(&key);
                    match reqwest::Identity::from_pem(&pem) {
                        Ok(id) => {
                            b = b.identity(id);
                            ident = true;
                        }
                        Err(e) => tracing::warn!(
                            "client identity from {}/{}: {e}",
                            c.display(),
                            k.display()
                        ),
                    }
                }
                (Err(e), _) | (_, Err(e)) => tracing::warn!(
                    "reading {}/{} for client identity: {e}",
                    c.display(),
                    k.display()
                ),
            }
        }
        tracing::info!(cas = n, client_cert = ident, ca_file = %self.ca_file.display(), peer_ca_dir = %self.peer_ca_dir.display(), "trusted xdebbie CA certificates");
        b.build().expect("reqwest client")
    }

    /// The backoff for claims and connects (`nvme_retry_*`).
    pub fn nvme_backoff(&self) -> crate::fenced::Backoff {
        crate::fenced::Backoff {
            first: std::time::Duration::from_secs(self.nvme_retry_first_secs.max(1)),
            cap: std::time::Duration::from_secs(
                self.nvme_retry_max_secs
                    .max(self.nvme_retry_first_secs.max(1)),
            ),
        }
    }

    /// The NVMe watch's settings (`nvme_watch_secs` and friends).
    pub fn nvme_watch(&self) -> crate::fenced::WatchCfg {
        use std::time::Duration;
        crate::fenced::WatchCfg {
            every: Duration::from_secs(self.nvme_watch_secs.max(1)),
            orphan_grace: Duration::from_secs(self.nvme_orphan_grace_secs),
            stuck: Duration::from_secs(self.nvme_stuck_secs),
            ports: self.abe_port_min.min(self.abe_port_max)
                ..=self.abe_port_max.max(self.abe_port_min),
        }
    }

    /// Directory holding `state.json`, `mesh.json`, ...
    pub fn state_dir(&self) -> PathBuf {
        self.state_file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mesh_is_on_by_default_on_the_first_hosts_bridge() {
        let base = r#"
[[hosts]]
name = "a.example"
uri = "qemu:///system"
bridge = "virbr-xdebbie"
storage_pool = "boot"
"#;
        let cfg: Config = toml::from_str(base).unwrap();
        let m = cfg.mesh_config();
        let s = m.to_spec();
        assert!(s.enabled);
        assert_eq!(s.bridge(), "virbr-xdebbie");
        assert_eq!(s.underlay, "wg-flock");
        assert!(
            s.wireguard.is_some(),
            "WireGuard underlay is managed by default"
        );
        assert_eq!(cfg.dhcp_bridge(), None, "no [network] => no responder");

        let cfg: Config = toml::from_str(&format!("{base}\n[mesh]\nenabled = false\n")).unwrap();
        assert!(!cfg.mesh_config().to_spec().enabled);

        // bringing your own underlay switches managed WireGuard off
        let cfg: Config = toml::from_str(&format!(
            "{base}\n[mesh]\nunderlay = \"ul0\"\nallow_plain_underlay = true\n"
        ))
        .unwrap();
        let s = cfg.mesh_config().to_spec();
        assert!(s.enabled && s.wireguard.is_none());
        assert_eq!(s.bridge(), "virbr-xdebbie");
    }

    /// docs/network/routes-and-firewall.md, "Blackhole routes for the mesh networks".
    #[test]
    fn mesh_blackholes_default_override_and_validation() {
        use crate::mesh::{
            model::DEFAULT_BLACKHOLES,
            validate::{Env, validate_or_err},
        };
        let spec = |extra: &str| {
            let c: Config = toml::from_str(&format!("state_file = 'x'\n[mesh]\n{extra}")).unwrap();
            c.mesh_config().to_spec()
        };
        assert_eq!(spec("").blackholes, DEFAULT_BLACKHOLES, "key absent");
        assert!(spec("blackholes = []").blackholes.is_empty(), "[] = off");
        assert_eq!(
            spec("blackholes = [\"10.23.0.0/16\"]").blackholes,
            vec!["10.23.0.0/16"]
        );
        let bad = spec("blackholes = [\"10.23.0.0/16\", \"10.23.0.1/16\"]");
        let e = validate_or_err(&bad, &Env::default())
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("blackholes[1]") && e.contains("10.23.0.1/16"),
            "{e}"
        );
    }

    #[test]
    fn advertise_url_follows_listen_unless_set() {
        let c: Config = toml::from_str("state_file = 'x'").unwrap();
        assert_eq!(
            c.advertise_url("10.0.0.5:23443".parse().unwrap()),
            "http://10.0.0.5:23443"
        );

        let c: Config = toml::from_str("state_file = 'x'\ntls_cert = 'c'\ntls_key = 'k'").unwrap();
        assert_eq!(
            c.advertise_url("10.0.0.5:23443".parse().unwrap()),
            "https://10.0.0.5:23443"
        );

        let c: Config =
            toml::from_str("state_file = 'x'\nadvertise_url = 'https://node0.example.net:23443/'")
                .unwrap();
        assert_eq!(
            c.advertise_url("0.0.0.0:23443".parse().unwrap()),
            "https://node0.example.net:23443"
        );

        // 0.0.0.0 is never advertised.
        let c: Config = toml::from_str("state_file = 'x'").unwrap();
        assert!(
            !c.advertise_url("0.0.0.0:23443".parse().unwrap())
                .contains("0.0.0.0")
        );
    }
}
