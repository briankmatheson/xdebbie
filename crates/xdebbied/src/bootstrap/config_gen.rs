// SPDX-License-Identifier: GPL-3.0-or-later
//! Configuration file generation for xdebbied.

use anyhow::{Context, Result};
use std::net::Ipv4Addr;
use std::path::Path;
use tracing::info;

use super::libvirt_setup::{LibvirtResources, get_hostname};
use super::template::{Block, Line, Template, comments, default, example, live, s};

/// What bootstrap writes as `[[hosts]] reserved_memory_mib` on a box with
/// `total_mib` of memory: the larger of 2048 MiB and 15% of it, rounded up
/// to 256 MiB (a 16 GiB box keeps 2560, a 64 GiB box 9984). Unknown: the
/// daemon's default, 4096. The host needs it for its kernel, libvirt,
/// xdebbied, abe and page cache; a flat 4096 was most of a small box and a
/// rounding error on a big one (xdebbie issue #64).
pub fn reserved_memory_for(total_mib: Option<u64>) -> u64 {
    match total_mib {
        Some(t) => (t * 15).div_ceil(100).max(2048).div_ceil(256) * 256,
        None => 4096,
    }
}

/// This box's memory in MiB (`MemTotal` in /proc/meminfo).
pub fn host_memory_mib() -> Option<u64> {
    parse_meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

fn parse_meminfo(s: &str) -> Option<u64> {
    let kb = s
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))?
        .trim()
        .strip_suffix("kB")?
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(kb / 1024)
}

/// Generate default configuration TOML from discovered resources
/// `created_subnet`: the subnet of the libvirt network bootstrap created
/// itself (so it is known to have no dnsmasq DHCP). `None` when an existing
/// network was adopted — then `[network]` is emitted commented out, because
/// turning on a second DHCP server on a bridge that already has one is
/// exactly the mistake we want operators to make on purpose, not by default.
#[cfg(test)]
pub fn generate_config(
    resources: &LibvirtResources,
    uri: &str,
    created_subnet: Option<&str>,
    box_id: u8,
    join: Option<&str>,
) -> String {
    generate_config_for(
        resources,
        uri,
        created_subnet,
        box_id,
        join,
        super::DEFAULT_NETWORK_NAME,
        super::DEFAULT_POOL_NAME,
        None,
        &get_hostname(),
        &[],
        None,
    )
}

/// The generated file, as text: [`template_for`] rendered.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn generate_config_for(
    resources: &LibvirtResources,
    uri: &str,
    created_subnet: Option<&str>,
    box_id: u8,
    join: Option<&str>,
    network_name: &str,
    pool_name: &str,
    cluster_net: Option<&crate::dhcp::NetworkStatus>,
    advertise_host: &str,
    upstream_dns: &[Ipv4Addr],
    host_mem_mib: Option<u64>,
) -> String {
    template_for(
        resources,
        uri,
        created_subnet,
        box_id,
        join,
        network_name,
        pool_name,
        cluster_net,
        advertise_host,
        upstream_dns,
        host_mem_mib,
    )
    .render()
}

/// The file bootstrap writes, as blocks (template.rs), so a regeneration
/// can lay the old file's values into it.
///
/// `advertise_host`: what other boxes put in a URL to reach this one — the
/// FQDN, or its announced address when the name does not resolve (see
/// `bootstrap::reach_host`). The host's *name* stays the hostname.
///
/// `upstream_dns`: where this box's VMs' DNS goes (`[network] upstream_dns`),
/// for a first box; a joiner takes the cluster's from `cluster_net`.
///
/// `network_name` / `pool_name`: what bootstrap ensured exists. Their
/// bridge and name go into the config; the first discovered network is
/// only a fallback (libvirt's `default`, often inactive, sorts first).
///
/// `host_mem_mib`: this box's memory, for `reserved_memory_mib`
/// ([`reserved_memory_for`]).
///
/// Every key the daemon reads appears, set or commented out; a commented
/// line shows the daemon's default unless it says otherwise (the test
/// `every_commented_default_is_the_daemons` holds it to that). Comment
/// lines never start with a key's name: `set_top_level` would take them
/// for that key.
#[allow(clippy::too_many_arguments)]
pub fn template_for(
    resources: &LibvirtResources,
    uri: &str,
    created_subnet: Option<&str>,
    box_id: u8,
    join: Option<&str>,
    network_name: &str,
    pool_name: &str,
    cluster_net: Option<&crate::dhcp::NetworkStatus>,
    advertise_host: &str,
    upstream_dns: &[Ipv4Addr],
    host_mem_mib: Option<u64>,
) -> Template {
    let hostname = get_hostname();
    // Select network and pool: the ones bootstrap ensured, by name.
    let bridge = resources
        .networks
        .iter()
        .find(|n| n.name == network_name)
        .or_else(|| resources.networks.first())
        .map(|n| n.bridge.clone())
        .unwrap_or_else(|| "virbr-xdebbie".to_string());
    let pool = resources
        .pools
        .iter()
        .find(|p| p.name == pool_name)
        .or_else(|| resources.pools.first())
        .map(|p| p.name.clone())
        .unwrap_or_else(|| "xdebbie".to_string());

    let network = match cluster_net {
        Some(n) => cluster_network_block(n, box_id, &bridge).0,
        None => first_network_block(created_subnet, box_id, &bridge, upstream_dns),
    };

    Template {
        blocks: vec![
            header_block(),
            identity_block(advertise_host, join),
            ca_openbao_block(),
            frontdoor_block(),
            cluster_block(),
            storage_block(),
            tools_block(),
            network,
            mesh_block(box_id, &bridge),
            wireguard_block(box_id),
            peers_block(),
            mesh_clients_block(),
            clients_block(),
            clients_dns_block(),
            hosts_block(&hostname, uri, &bridge, &pool, box_id, host_mem_mib),
        ],
    }
}

fn header_block() -> Block {
    Block {
        intro: comments(
            "xdebbied configuration, written by `xdebbied bootstrap`.\n\
             \n\
             Every key is described in docs/reference/configuration.md, and\n\
             docs/reference/xdebbied.example.toml is a whole file from a working\n\
             box. A line that starts with `# key =` is not set: it shows the\n\
             default, or an example for a key that is unset by default. Remove\n\
             the `# ` to set it. Unknown keys are errors: a typo stops the daemon.\n\
             \n\
             `xdebbied bootstrap --force` writes this file again, keeps the old\n\
             one as xdebbied.toml.bak-TIMESTAMP and carries your settings over.\n\
             A kept value that differs from the new default says so above it.",
        ),
        ..Block::default()
    }
}

fn identity_block(advertise_host: &str, join: Option<&str>) -> Block {
    let mut lines = comments(
        "--- Identity and API -----------------------------------------------\n\
         Where the API listens, how other boxes reach it, and the files that\n\
         secure it (docs/compute/security.md). 0.0.0.0 listens on every\n\
         address.",
    );
    lines.push(live("listen", s("0.0.0.0:23443"), ""));
    lines.extend(comments(
        "The URL other boxes and xdctl use for this box: the FQDN, or this\n\
         box's address when the name does not resolve.",
    ));
    // Bootstrap generates api-cert.pem/api-key.pem and enables TLS by default.
    // advertise_url uses https:// to match.
    lines.push(live(
        "advertise_url",
        s(&format!("https://{advertise_host}:23443")),
        "",
    ));
    lines.extend(comments(
        "Hosts, VMs and volumes; the API's saved files sit beside it.",
    ));
    lines.push(live("state_file", s("/var/lib/xdebbie/state.json"), ""));
    lines.extend(comments(
        "Bearer tokens. The cluster token opens everything; each of the\n\
         others opens one endpoint only. Unset token_file: no auth (lab only).",
    ));
    lines.push(live("token_file", s("/etc/xdebbie/token"), ""));
    lines.push(example(
        "settings_token_file",
        s("/etc/xdebbie/settings-token"),
        "/v1/settings only",
    ));
    lines.push(example(
        "enroll_token_file",
        s("/etc/xdebbie/enroll-token"),
        "xdj enrolments only",
    ));
    lines.push(example(
        "boxes_token_file",
        s("/etc/xdebbie/boxes-token"),
        "boxes' enrolments only",
    ));
    lines.push(example(
        "schedule_token_file",
        s("/etc/xdebbie/schedule-token"),
        "POST /v1/schedule only",
    ));
    lines.push(example(
        "volumes_token_file",
        s("/etc/xdebbie/volumes-token"),
        "/v1/volumes, GET /v1/qos",
    ));
    lines.push(example(
        "dns_token_file",
        s("/etc/xdebbie/dns-token"),
        "GET /v1/dns only",
    ));
    lines.extend(comments(
        "HTTPS: bootstrap makes this certificate from the cluster CA. Remove\n\
         both lines for plain HTTP (not on a LAN).",
    ));
    lines.push(live("tls_cert", s("/etc/xdebbie/api-cert.pem"), ""));
    lines.push(live("tls_key", s("/etc/xdebbie/api-key.pem"), ""));
    lines.extend(comments(
        "The cluster CA. Its key exists only on the box bootstrapped first,\n\
         which signs enrolments; peers/ holds other CAs to trust.",
    ));
    lines.push(default("ca_file", s("/etc/xdebbie/api-ca.pem"), ""));
    lines.push(default("ca_key", s("/etc/xdebbie/api-ca-key.pem"), ""));
    lines.push(default("peer_ca_dir", s("/etc/xdebbie/peers"), ""));
    lines.extend(comments(
        "On a box that joined: the box holding the CA key, set by\n\
         `bootstrap --join`. Enrolments and `xdctl approve` sent here are\n\
         forwarded to it. Unset on the first box.",
    ));
    lines.push(match join {
        Some(u) => live("ca_url", s(u.trim_end_matches('/')), ""),
        None => example("ca_url", s("https://box0.example.org:23443"), ""),
    });
    Block {
        lines,
        ..Block::default()
    }
}

fn ca_openbao_block() -> Block {
    Block {
        table: "ca_openbao".into(),
        commented: true,
        intro: comments(
            "Sign with the cluster CA key held in OpenBao's Transit engine\n\
             instead of ca_key; any box set up this way can approve joins and\n\
             renew certificates (docs/compute/security.md).",
        ),
        lines: vec![
            live(
                "url",
                s("https://OPENBAO_ADDRESS:8200"),
                "https; http only to loopback",
            ),
            live(
                "tls_ca_file",
                s("/etc/xdebbie/openbao-ca.pem"),
                "if not in the system roots",
            ),
            live("mount", s("transit"), ""),
            live("key", s("xdebbie-ca"), ""),
            live("approle_mount", s("approle"), ""),
            live("role_id_file", s("/etc/xdebbie/openbao-role-id"), ""),
            live(
                "secret_id_file",
                s("/etc/xdebbie/openbao-secret-id"),
                "root:root 0600",
            ),
        ],
        ..Block::default()
    }
}

fn frontdoor_block() -> Block {
    Block {
        table: "frontdoor".into(),
        commented: true,
        intro: comments(
            "The front door: one LAN address any box can hold, for the router's\n\
             port forward and laptops (docs/network/frontdoor.md). keepalived\n\
             (VRRP) elects the holder; xdebbied puts the address on a link with\n\
             the VRRP MAC 00:00:5e:00:01:VRID, leased by DHCP or fixed. The\n\
             same table on every box, but for interface.",
        ),
        lines: vec![
            live("interface", s("eno1"), "the LAN NIC"),
            live("vrid", "23", "1-255, unique on the LAN"),
            live("address", s("dhcp"), "or a fixed \"A.B.C.D/NN\""),
            live("hostname", s("aviary"), "DHCP option 12"),
            live("fqdn", s("aviary.example.org"), "option 81"),
            live("priority", "100", ""),
            live("advert_secs", "1", ""),
            live(
                "unicast_peers",
                "[]",
                "other boxes on the LAN; [] = multicast",
            ),
            live(
                "keepalived_conf",
                s("/etc/keepalived/keepalived.conf"),
                "written by xdebbied",
            ),
            live("notify_script", s("/etc/xdebbie/frontdoor-notify"), ""),
            live("check_script", s("/etc/xdebbie/frontdoor-check"), ""),
            live("state_file", s("/run/xdebbie/frontdoor.state"), ""),
            live("alive_file", s("/run/xdebbie/frontdoor.alive"), ""),
            live(
                "public_ip",
                s("203.0.113.7"),
                "the router's public address, for hairpin",
            ),
            live("forward", "[]", "[[frontdoor.forward]] tables"),
        ],
        ..Block::default()
    }
}

fn cluster_block() -> Block {
    let mut lines = comments(
        "--- Cluster --------------------------------------------------------\n\
         Discovery and leader election (docs/network/discovery.md and\n\
         docs/compute/leader.md). Off: this box leads alone and decides only\n\
         about the requests sent to it. On: boxes on one LAN elect a leader,\n\
         which schedules and reconciles; the others forward to it.\n\
         \n\
         A box that stops hearing the leader (a lost link, or a box so\n\
         short of memory it misses heartbeats) leads alone within about\n\
         15 seconds. Since xdebbie issue #64 it then drives only hosts it\n\
         reaches itself and places no new VM without a majority: a\n\
         two-box cluster cut in two places nothing until it heals\n\
         (docs/compute/leader.md, \"Partitions\").\n\
         \n\
         PUT /v1/settings switches it at runtime and saves settings.json,\n\
         which beats this line while api_overrides_configfile = true.",
    );
    lines.push(live("enable_discovery", "false", ""));
    lines.push(default(
        "multicast_addr",
        s("239.0.0.42:23442"),
        "group:port, TTL 1",
    ));
    lines.extend(comments(
        "Hear unsigned discovery from daemons older than signing: only\n\
         while a rolling upgrade is under way.",
    ));
    lines.push(default("discovery_accept_unsigned", "false", ""));
    lines.extend(comments(
        "Placement (docs/compute/scheduling.md): \"spread\" puts a VM on the\n\
         emptiest host, \"pack\" on the fullest.",
    ));
    lines.push(live("policy", s("spread"), ""));
    lines.push(default(
        "reconcile_interval_secs",
        "5",
        "seconds between passes",
    ));
    lines.push(default(
        "host_stale_secs",
        "60",
        "unheard this long: no new VMs",
    ));
    lines.push(default(
        "abe_sign_timeout_secs",
        "3",
        "follower waits this for a signature",
    ));
    lines.push(default(
        "max_vms_per_box",
        "250",
        "hard cap; must fit box_share_prefix",
    ));
    lines.extend(comments(
        "Three API calls save what they set beside state_file: settings.json\n\
         (PUT /v1/settings: enable_discovery, [network] mesh_routed),\n\
         mesh.json (PUT /v1/mesh: all of [mesh]) and client-config.json\n\
         (PUT /v1/client-config: [clients]). true: those files beat this one\n\
         at every start. false: this file wins at start, and an API change\n\
         lasts until the next start. Either way the start logs every value\n\
         the two disagree on, and `xdctl config sources` lists them\n\
         (docs/reference/settings-sources.md).",
    ));
    lines.push(default("api_overrides_configfile", "true", ""));
    Block {
        lines,
        ..Block::default()
    }
}

fn storage_block() -> Block {
    let mut lines = comments(
        "--- Storage --------------------------------------------------------\n\
         Local VM disks (docs/storage/local.md). Unset: qcow2 files in the\n\
         [[hosts]] storage_pool. Set both for LVM thin volumes. abe disks\n\
         are set per host: [[hosts]] abe (docs/storage/abe.md).",
    );
    lines.push(example("volume_group", s("vg0"), "an LVM volume group"));
    lines.push(example("thin_pool", s("thin"), "a thin pool in it"));
    lines.extend(comments(
        "abe volumes over NVMe/TCP (docs/storage/fenced-volumes.md). The\n\
         kernel retries a lost controller every nvme_reconnect_delay_secs\n\
         for nvme_ctrl_loss_tmo_secs (-1: for ever), then gives it up.\n\
         xdebbied claims a volume before it connects, and backs off a\n\
         failed claim or connect from nvme_retry_first_secs, doubling to\n\
         nvme_retry_max_secs. A refusal (another box holds the claim, the\n\
         port is fenced off) is given up at the cap, until two admins or\n\
         an owner approve a retry. Every nvme_watch_secs (0: off) it\n\
         disconnects controllers to abe ports that nothing here uses\n\
         (after nvme_orphan_grace_secs) and reads the claim of one in use\n\
         that has not been live for nvme_stuck_secs.",
    ));
    lines.push(default("nvme_ctrl_loss_tmo_secs", "600", ""));
    lines.push(default("nvme_reconnect_delay_secs", "10", ""));
    lines.push(default("nvme_retry_first_secs", "1", ""));
    lines.push(default("nvme_retry_max_secs", "300", ""));
    lines.push(default("nvme_watch_secs", "30", ""));
    lines.push(default("nvme_orphan_grace_secs", "120", ""));
    lines.push(default("nvme_stuck_secs", "120", ""));
    lines.push(default("abe_port_min", "23000", "abe's ABE_PORT_MIN"));
    lines.push(default("abe_port_max", "23999", "abe's ABE_PORT_MAX"));
    Block {
        lines,
        ..Block::default()
    }
}

fn tools_block() -> Block {
    let mut lines = comments(
        "--- Tools ----------------------------------------------------------\n\
         Programs xdebbied runs, found on PATH.",
    );
    lines.push(default("virsh", s("virsh"), ""));
    lines.push(default("nvme", s("nvme"), "abe disks"));
    lines.push(default("qemu_img", s("qemu-img"), "abe disks"));
    lines.push(default("nvme_sys", s("/sys/class/nvme"), "abe disks"));
    lines.extend(comments(
        "Builds each VM's NoCloud seed ISO; {out} {user} {meta} {net} and\n\
         {vendor} become file paths.",
    ));
    lines.push(default(
        "seed_command",
        r#"["cloud-localds", "--network-config={net}", "--vendor-data={vendor}", "{out}", "{user}", "{meta}"]"#,
        "",
    ));
    Block {
        lines,
        ..Block::default()
    }
}

const NETWORK_INTRO: &str = "--- [network]: overlay addresses and DHCP -------------------------\n\
     docs/network/addresses-and-dhcp.md. The scheduler gives every VM an\n\
     address when it is created (`xdctl vm ls` shows it before the first\n\
     boot), and the DHCP responder on the bridge answers only for those\n\
     MACs. One /16 for the cluster, one /24 per box: every box has the\n\
     same `cidr`; box N's bridge is <cidr>.N.1 and its VMs get .N.2-.N.254.\n\
     Without this table VMs get no address from xdebbie.";

/// Values for the `[network]` lines; `None` = commented out.
struct NetValues {
    cidr: String,
    gateway: Line,
    dns: Line,
    upstream_dns: Line,
    pool_start: Line,
    pool_end: Line,
    reserved: String,
    reserve_from_dns: Option<String>,
    domain: Option<String>,
    ntp: Option<String>,
    bridge: Line,
    lease_secs: Line,
}

fn network_lines(v: NetValues) -> Vec<Line> {
    let mut lines = vec![
        live("cidr", s(&v.cidr), ""),
        v.gateway,
        v.dns,
        v.upstream_dns,
        v.pool_start,
        v.pool_end,
    ];
    lines.extend(comments(
        "Addresses never given to a VM; a zone's A records too (read every\n\
         minute by zone transfer from `server`).",
    ));
    lines.push(live("reserved", v.reserved, ""));
    lines.push(match v.reserve_from_dns {
        Some(z) => live("reserve_from_dns", z, ""),
        None => example(
            "reserve_from_dns",
            r#"[{ zone = "mesh.example.org", server = "10.23.0.1" }]"#,
            "",
        ),
    });
    lines.push(match v.domain {
        Some(d) => live("domain", s(&d), "DHCP option 15"),
        None => example("domain", s("vm.example"), "DHCP option 15"),
    });
    lines.push(match v.ntp {
        Some(n) => live("ntp", n, "option 42: the VMs' NTP servers"),
        None => example("ntp", r#"["10.23.0.1"]"#, "option 42: the VMs' NTP servers"),
    });
    lines.push(v.bridge);
    lines.push(v.lease_secs);
    lines.push(default("dhcp", "true", "false: allocate, answer no DHCP"));
    lines.push(default(
        "mesh_routed",
        "false",
        "true: xdj without Geneve reaches VMs",
    ));
    lines.push(example(
        "storage_cidr",
        s("10.24.0.0/16"),
        "for [[hosts]] storage_bridge",
    ));
    lines.push(default(
        "box_share_prefix",
        "24",
        "each box's slice of cidr and storage_cidr",
    ));
    lines.extend(comments(
        "true answers DHCP only while this box leads; leave false while each\n\
         box keeps its own store (docs/compute/leader.md).",
    ));
    lines.push(default("leader_only", "false", ""));
    lines
}

fn ip_list(a: &[Ipv4Addr]) -> String {
    format!(
        "[{}]",
        a.iter()
            .map(|d| format!("\"{d}\""))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// The first box's `[network]`: the overlay bootstrap created (or, when
/// it adopted a network with its own DHCP, the same commented out).
fn first_network_block(
    created_subnet: Option<&str>,
    box_id: u8,
    bridge: &str,
    upstream_dns: &[Ipv4Addr],
) -> Block {
    let (commented, net_cidr, note) = match created_subnet {
        Some(s) => (
            false,
            s.to_string(),
            "Bootstrap created the libvirt network without a DHCP range; xdebbied\n\
             gives each VM an address at creation and answers DHCP for it itself.",
        ),
        None => (
            true,
            "10.23.0.0/16".to_string(),
            "Commented out because bootstrap adopted an existing libvirt network that\n\
             has a <dhcp> range, so dnsmasq already answers on its bridge. Remove the\n\
             range (virsh net-edit), set `cidr` to the bridge's subnet, then uncomment.",
        ),
    };
    // Box `box_id`'s /24 of the overlay (addr.rs). On a subnet with no room
    // for this box the lines are left commented, as placeholders (the
    // daemon's defaults then apply).
    let (gw, start, end, room) = match super::addr::box_block_str(&net_cidr, box_id) {
        Ok(b) => (
            b.bridge.to_string(),
            b.pool_start.to_string(),
            b.pool_end.to_string(),
            true,
        ),
        Err(_) => (
            "<this bridge's address>".into(),
            "<first VM address>".into(),
            "<last VM address>".into(),
            false,
        ),
    };
    let set = |k: &str, v: String, note: &str| {
        if room {
            live(k, v, note)
        } else {
            example(k, v, note)
        }
    };
    let up_note = if upstream_dns.is_empty() {
        "none in resolv.conf: VMs get no DNS"
    } else {
        "VM DNS to the gateway goes here"
    };
    let mut intro = comments(NETWORK_INTRO);
    let mut when_commented = vec![];
    if commented {
        when_commented = comments(note);
    } else {
        intro.extend(comments(note));
    }
    Block {
        table: "network".into(),
        commented,
        intro,
        when_commented,
        lines: network_lines(NetValues {
            cidr: net_cidr,
            gateway: set("gateway", s(&gw), &format!("box {box_id}'s bridge")),
            dns: set("dns", format!("[{}]", s(&gw)), "the VMs' resolver"),
            upstream_dns: live("upstream_dns", ip_list(upstream_dns), up_note),
            pool_start: set("pool_start", s(&start), ""),
            pool_end: set("pool_end", s(&end), ""),
            reserved: "[]".into(),
            reserve_from_dns: None,
            domain: None,
            ntp: None,
            bridge: example("bridge", s(bridge), "default: the mesh bridge"),
            lease_secs: default("lease_secs", "86400", ""),
        }),
        ..Block::default()
    }
}

fn mesh_block(box_id: u8, bridge: &str) -> Block {
    let intro = comments(
        "--- [mesh]: the Geneve overlay between boxes ----------------------\n\
         docs/network/mesh.md. One Geneve tunnel per peer joins the overlay\n\
         bridge, over a WireGuard underlay xdebbied manages. With no peers it\n\
         still sets the bridge MTU, installs the xdebbie_mesh nftables table\n\
         and brings up WireGuard, so another box can enrol this one. Without\n\
         this table the mesh is on with these defaults; `enabled = false`\n\
         turns it off.\n\
         \n\
         `xdctl mesh ...` changes it at runtime and saves mesh.json, which\n\
         beats the whole table while api_overrides_configfile = true:\n\
         `xdctl mesh ls` says where the running values came from.",
    );
    let mut lines = vec![
        live("enabled", "true", ""),
        live(
            "box",
            box_id.to_string(),
            "this box's id (0-253), from enrolment",
        ),
        live("bridge", s(bridge), ""),
        live("vni", "23", "the same on every box"),
        live("dstport", "6081", "Geneve's UDP port"),
        live(
            "underlay",
            s("wg-flock"),
            "the interface peers are reached by",
        ),
        live(
            "allow_plain_underlay",
            "false",
            "true: you bring it, not WireGuard",
        ),
        live("mtu", s("auto"), "or a number >= 1280 (underlay - 50)"),
        live(
            "fdb",
            s("derived"),
            "static 52:54:00:23:<box>:xx, or \"learn\"",
        ),
        live("firewall", "true", "drop Geneve arriving off the underlay"),
        live("fence", s("log"), "MAC fence for VM copies: off, log, drop"),
    ];
    lines.extend(comments(
        "Peer probes: every interval, down or up after that many in a row.",
    ));
    lines.push(default("probe_interval_ms", "1000", ""));
    lines.push(default("probe_timeout_ms", "800", ""));
    lines.push(default("probe_down_after", "3", ""));
    lines.push(default("probe_up_after", "3", ""));
    lines.extend(comments(
        "Routes that drop traffic to the mesh networks when their link goes\n\
         away, instead of sending it out the default route; [] = none\n\
         (docs/network/routes-and-firewall.md).",
    ));
    lines.push(default(
        "blackholes",
        r#"["10.22.0.0/16", "10.23.0.0/16", "10.24.0.0/16"]"#,
        "",
    ));
    Block {
        table: "mesh".into(),
        intro,
        lines,
        ..Block::default()
    }
}

fn wireguard_block(box_id: u8) -> Block {
    Block {
        table: "mesh.wireguard".into(),
        intro: comments(
            "The WireGuard underlay: `underlay` addressed 10.22.<box>.1/16, keyed\n\
             from wg.key beside state_file, one WireGuard peer per mesh peer.\n\
             `xdctl mesh wg` prints this box's public key.",
        ),
        lines: vec![
            live("listen_port", "51820", ""),
            live("mtu", "1420", ""),
            live("keepalive", "25", "seconds; 0 = off"),
            example(
                "address",
                s(&format!("10.22.{box_id}.1")),
                "default: 10.22.<box>.1",
            ),
            default("prefix", "16", ""),
        ],
        ..Block::default()
    }
}

fn peers_block() -> Block {
    Block {
        table: "mesh.peers".into(),
        array: true,
        commented: true,
        intro: comments(
            "One [[mesh.peers]] per other box. `xdctl mesh peer add` adds them\n\
             through the API (mesh.json), so this file rarely lists any.",
        ),
        lines: vec![
            live("box", "1", ""),
            live(
                "pubkey",
                s("PEER_PUBLIC_KEY"),
                "`xdctl mesh wg` on that box",
            ),
            live(
                "endpoint",
                s("box1.example.org:51820"),
                "omit for a peer behind NAT",
            ),
            example("remote", s("10.22.1.1"), "default: 10.22.<box>.1"),
            example("probe", s("10.23.1.1"), "default: 10.23.<box>.1"),
        ],
        ..Block::default()
    }
}

fn mesh_clients_block() -> Block {
    Block {
        table: "mesh.clients".into(),
        array: true,
        commented: true,
        intro: comments(
            "xdj clients: laptops and servers on WireGuard only, no Geneve\n\
             (docs/network/clients.md). `xdctl mesh client` adds them.",
        ),
        lines: vec![
            live("box", "200", "1-254, unique in the cluster"),
            live("pubkey", s("CLIENT_PUBLIC_KEY"), ""),
            live("name", s("laptop"), ""),
            example("endpoint", s("laptop.example.org:51820"), "usually unset"),
        ],
        ..Block::default()
    }
}

fn clients_block() -> Block {
    Block {
        table: "clients".into(),
        commented: true,
        intro: comments(
            "--- [clients]: what this box tells its xdj clients ----------------\n\
             docs/network/clients.md. Anyone may read it (GET /v1/client-config):\n\
             put nothing secret here. PUT /v1/client-config saves\n\
             client-config.json, which beats this table while\n\
             api_overrides_configfile = true.",
        ),
        lines: vec![
            live("search", r#"["mesh.example.org", "example.org"]"#, ""),
            live(
                "welcome",
                s("gitea: gitea.mesh.example.org"),
                "printed by xdj",
            ),
        ],
        ..Block::default()
    }
}

fn clients_dns_block() -> Block {
    Block {
        table: "clients.dns".into(),
        array: true,
        commented: true,
        intro: comments("One [[clients.dns]] per zone, with its resolver."),
        lines: vec![
            live("zone", s("mesh.example.org"), ""),
            live("server", s("10.23.0.11"), ""),
        ],
        ..Block::default()
    }
}

fn hosts_block(
    hostname: &str,
    uri: &str,
    bridge: &str,
    pool: &str,
    box_id: u8,
    host_mem_mib: Option<u64>,
) -> Block {
    let mut lines = vec![live("name", s(hostname), ""), live("uri", s(uri), "")];
    lines.extend(comments(
        "A rack, PDU or room. Cluster API spreads control planes across\n\
         failure domains: give each box its own unless two share power.",
    ));
    lines.push(live("failure_domain", s("default"), ""));
    lines.push(live("control_plane_eligible", "true", ""));
    lines.push(example(
        "labels",
        r#"{ rack = "r1" }"#,
        "for a VM's placement.requiredLabels",
    ));
    lines.push(live(
        "storage_pool",
        s(pool),
        "libvirt pool: qcow2 disks, seeds",
    ));
    lines.push(live("bridge", s(bridge), "the bridge VMs attach to"));
    lines.push(example(
        "storage_bridge",
        s("virbr-abe"),
        "needs [network] storage_cidr",
    ));
    lines.extend(comments(
        "Capacity (docs/compute/scheduling.md). A VM counts against its host\n\
         from creation to deletion, running or not:\n\
         \x20 allocatable = (physical - reserved) x overcommit",
    ));
    lines.push(live(
        "cpu_overcommit",
        "1.0",
        "vCPUs per CPU thread (1.0: no overcommit)",
    ));
    lines.push(live("reserved_cpus", "2", ""));
    lines.extend(comments(
        "WARNING: keep mem_overcommit at 1.0. Above it, VMs can be promised\n\
         more memory than the box has; when they use it the kernel's OOM\n\
         killer kills whole VMs. reserved_memory_mib is what the host keeps\n\
         for its kernel, libvirt, xdebbied, abe and page cache: bootstrap\n\
         writes the larger of 2048 and 15% of this box's memory. Raise it if\n\
         the box runs anything else. (xdebbie issue #64: a 15 GiB box that\n\
         ran more VMs than it had memory for lost all of them to the OOM\n\
         killer.)",
    ));
    lines.push(live("mem_overcommit", "1.0", ""));
    lines.push(live(
        "reserved_memory_mib",
        reserved_memory_for(host_mem_mib).to_string(),
        "",
    ));
    lines.extend(comments(
        "abe disks (docs/storage/abe.md): this host's abe API, on the\n\
         underlay. abe listens on port 2 unless ABE_LISTEN says otherwise.",
    ));
    lines.push(example(
        "abe",
        s(&format!("https://10.22.{box_id}.1:2")),
        "",
    ));
    lines.push(default(
        "abe_overcommit",
        "1.0",
        "thin pools: promised / pool size",
    ));
    lines.push(default(
        "abe_max_data_percent",
        "85.0",
        "no new abe disks above",
    ));
    lines.push(default("abe_max_metadata_percent", "80.0", ""));
    lines.push(default("cordoned", "false", "`xdctl host cordon` sets it"));
    Block {
        table: "hosts".into(),
        array: true,
        intro: comments(
            "--- [[hosts]]: the hypervisor this daemon registers ---------------\n\
             One entry: this box. Every box registers its own with the leader;\n\
             never list another box here. The daemon fills in agent, capacity,\n\
             abe_capacity, last_seen and unusable itself.",
        ),
        lines,
        ..Block::default()
    }
}
/// Write configuration file to disk as root:xdebbie 0440.
pub fn write_config(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context("creating config directory")?;
    }
    crate::token::write_group_readable(path, content)
        .with_context(|| format!("writing config to {}", path.display()))?;
    info!(
        "Configuration written to {} (root:xdebbie 0440)",
        path.display()
    );
    Ok(())
}

/// Does the existing config parse? `Err` carries the TOML error.
pub fn config_parses(path: &Path) -> Result<()> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    toml::from_str::<toml::Value>(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok(())
}

/// Copy `path` to `path.bak-<timestamp>` and return the copy's path.
pub fn back_up(path: &Path) -> Result<std::path::PathBuf> {
    let stamp = chrono::Local::now().format("%Y%m%d%H%M%S");
    let mut bak = path.as_os_str().to_owned();
    bak.push(format!(".bak-{stamp}"));
    let bak = std::path::PathBuf::from(bak);
    std::fs::copy(path, &bak)
        .with_context(|| format!("backing up {} to {}", path.display(), bak.display()))?;
    Ok(bak)
}

/// Operator settings regeneration must not lose. Each goes back on its
/// own line in the new file, in its section; tables are laid in key by key
/// (template.rs, `carry`). The rest of the top level (`listen`,
/// `state_file`, `token_file`, the tools) is the new template's: an old
/// file's copy of an old default must not outlive the default.
const KEEP_SCALARS: &[&str] = &[
    "advertise_url",
    "settings_token_file",
    "enroll_token_file",
    "boxes_token_file",
    "schedule_token_file",
    "volumes_token_file",
    "dns_token_file",
    "tls_cert",
    "tls_key",
    "ca_url",
    "enable_discovery",
    "multicast_addr",
    "discovery_accept_unsigned",
    "policy",
    "reconcile_interval_secs",
    "host_stale_secs",
    "abe_sign_timeout_secs",
    "max_vms_per_box",
    "api_overrides_configfile",
    "volume_group",
    "thin_pool",
];
const KEEP_TABLES: &[&str] = &["network", "mesh", "clients", "hosts"];

/// Regenerated config with the operator's settings from `old` carried over.
/// `old` that does not parse is an error; the caller decides what to do.
#[cfg(test)]
pub fn carry_over(old: &str, generated: &Template) -> Result<String> {
    carry_over_except(old, generated, &[])
}

/// `content` with `[mesh] box` set to `box_id`, everything else (comments
/// included) untouched. A `[mesh]` section without a `box` line gets one;
/// no `[mesh]` section at all gets a minimal one appended.
pub fn set_mesh_box(content: &str, box_id: u8) -> String {
    let mut out = Vec::with_capacity(content.lines().count() + 3);
    let mut in_mesh = false;
    let mut seen_mesh = false;
    let mut done = false;
    for l in content.lines() {
        if let Some(name) = table_header(l) {
            if in_mesh && !done {
                out.push(format!("box = {box_id}"));
                done = true;
            }
            in_mesh = name == "mesh";
            seen_mesh |= in_mesh;
            out.push(l.to_string());
            continue;
        }
        if in_mesh && !done {
            let key = l.trim_start().split(['=', '#']).next().unwrap_or("").trim();
            if key == "box" && !l.trim_start().starts_with('#') {
                let comment = l.find('#').map(|i| &l[i..]).unwrap_or("");
                let pad = if comment.is_empty() { "" } else { "   " };
                out.push(format!("box = {box_id}{pad}{comment}"));
                done = true;
                continue;
            }
        }
        out.push(l.to_string());
    }
    if in_mesh && !done {
        out.push(format!("box = {box_id}"));
        done = true;
    }
    if !seen_mesh && !done {
        out.push(String::new());
        out.push("[mesh]".to_string());
        out.push(format!("box = {box_id}"));
    }
    let mut s = out.join("\n");
    if content.ends_with('\n') {
        s.push('\n');
    }
    s
}

/// `content` with the top-level scalar `key = value` set, comments and
/// everything else untouched. A live line is rewritten (keeping its
/// comment); otherwise a commented-out `# key = …` template line is
/// replaced; otherwise the line is inserted before the first table.
pub fn set_top_level(content: &str, key: &str, value: &str) -> String {
    let line = format!("{key} = {value}");
    let key_of = |l: &str| {
        l.trim_start()
            .trim_start_matches('#')
            .trim_start()
            .split(['=', ' ', '\t'])
            .next()
            .unwrap_or("")
            .to_string()
    };
    let lines: Vec<&str> = content.lines().collect();
    let top_end = lines
        .iter()
        .position(|l| table_header(l).is_some())
        .unwrap_or(lines.len());
    let live = lines[..top_end]
        .iter()
        .position(|l| !l.trim_start().starts_with('#') && key_of(l) == key);
    let commented = lines[..top_end]
        .iter()
        .position(|l| l.trim_start().starts_with('#') && key_of(l) == key);
    let mut out: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    match (live, commented) {
        (Some(i), _) => {
            let l = lines[i];
            let comment = l.find('#').map(|c| &l[c..]).unwrap_or("");
            out[i] = if comment.is_empty() {
                line
            } else {
                format!("{line}   {comment}")
            };
        }
        (None, Some(i)) => out[i] = line,
        (None, None) => out.insert(top_end, line),
    }
    let mut s = out.join("\n");
    if content.ends_with('\n') || out.len() > lines.len() {
        s.push('\n');
    }
    s
}

/// Regenerated config with the operator's settings from `old` carried
/// over, except `fresh` keys, which take the generated value even if the
/// previous config had one (`ca_url` when re-joining a different CA;
/// `mesh.box` for a key inside a table). A kept value that differs from
/// the generated one gets a comment line above it, `kept from the previous
/// file (default: X)`. Settings that are not carried and differ are
/// logged. `old` that does not parse is an error; the caller decides what
/// to do.
pub fn carry_over_except(old: &str, generated: &Template, fresh: &[&str]) -> Result<String> {
    let old = super::template::parse_old(old)?;
    let (t, report) =
        super::template::carry(&old, generated, KEEP_SCALARS, KEEP_TABLES, fresh, true);
    for k in &report.not_carried {
        tracing::warn!("not carried over from the previous config: {k}; it is in the backup");
    }
    Ok(t.render())
}

/// `bootstrap --force` over an existing config: `generated` with the
/// operator's settings from `old` carried over, and `[mesh] box` set to
/// `box_id` (`[mesh]` is carried over, but the box id is the cluster's,
/// not the operator's). `joining`: `ca_url` is the one being joined now;
/// `advertise_by_name`: false when the name the kept `advertise_url` was
/// built from no longer resolves, so it is regenerated.
pub fn regenerate(
    old: &str,
    generated: &Template,
    joining: bool,
    advertise_by_name: bool,
    box_id: u8,
) -> Result<String> {
    let mut fresh: Vec<&str> = vec!["mesh.box"];
    if joining {
        fresh.push("ca_url");
    }
    if !advertise_by_name {
        fresh.push("advertise_url");
    }
    let c = carry_over_except(old, generated, &fresh)?;
    Ok(set_mesh_box(&c, box_id))
}

/// What a joining box tells its VMs to ask for DNS, given the cluster's
/// `[network]` and this box's bridge `gw`:
///
/// | cluster | joiner's `dns` |
/// |---|---|
/// | none | its own bridge |
/// | its bridge, forwarded to `upstream_dns` | its own bridge (forwarded the same way, `upstream_dns` is copied) |
/// | its bridge, *not* forwarded: a resolver runs there (CoreDNS on timesink) | the cluster's bridge itself: this box's bridge would forward nowhere |
/// | anything else | the same |
///
/// The third row was box 5's: VMs asked nothing that answered (2026-11-26).
fn joiner_dns(n: &crate::dhcp::NetworkStatus, gw: Ipv4Addr) -> Vec<Ipv4Addr> {
    match n.dns.as_slice() {
        [] => vec![gw],
        [d] if *d == n.gateway && !n.upstream_dns.is_empty() => vec![gw],
        _ => n.dns.clone(),
    }
}

/// A `[network]` for box `box_id` on the overlay the cluster already runs:
/// same `cidr`, `domain` and lease; this box's own /24 of it (`addr.rs`) —
/// its bridge as gateway, its VM range as pool. DNS: [`joiner_dns`].
/// Returns the block as text and any warnings: the cluster's pool
/// overlapping this box's /24 means the other box was set up by hand on a
/// different scheme and the operator has to narrow it, or two allocators
/// will collide.
pub fn network_block(
    n: &crate::dhcp::NetworkStatus,
    box_id: u8,
    bridge: &str,
) -> (String, Vec<String>) {
    let (b, w) = cluster_network_block(n, box_id, bridge);
    (Template { blocks: vec![b] }.render(), w)
}

/// [`network_block`] as a template block.
pub fn cluster_network_block(
    n: &crate::dhcp::NetworkStatus,
    box_id: u8,
    bridge: &str,
) -> (Block, Vec<String>) {
    let mut warnings = vec![];
    let block = match super::addr::box_block(&n.cidr, box_id) {
        Ok(b) => b,
        Err(e) => {
            // No room for this box: emit something the daemon rejects loudly
            // rather than a pool that collides with another box's.
            warnings.push(format!(
                "{e:#}; [network] left without a pool — fix cidr on every box"
            ));
            let first = n.cidr.first_host();
            super::addr::BoxBlock {
                bridge: first,
                pool_start: first,
                pool_end: first,
            }
        }
    };
    let (gw, start, end) = (block.bridge, block.pool_start, block.pool_end);
    if u32::from(n.pool_start) <= u32::from(end) && u32::from(start) <= u32::from(n.pool_end) {
        warnings.push(format!(
            "the cluster's pool {}-{} overlaps this box's /24 {start}-{end}; narrow it on the box that serves it \
             (box 0 should use {}-{}) or the two allocators will hand out the same address",
            n.pool_start,
            n.pool_end,
            Ipv4Addr::from(u32::from(n.cidr.network) + 2),
            Ipv4Addr::from(u32::from(n.cidr.network) + 254),
        ));
    }
    // the cluster's DNS-named reservations: every box reads the same zones
    let from_dns = (!n.reserve_from_dns.is_empty()).then(|| {
        format!(
            "[{}]",
            n.reserve_from_dns
                .iter()
                .map(|z| format!("{{ zone = {}, server = {} }}", s(&z.zone), s(&z.server)))
                .collect::<Vec<_>>()
                .join(", ")
        )
    });
    let mut intro = comments(NETWORK_INTRO);
    intro.extend(comments(&format!(
        "Copied from the cluster at join time (`xdebbied bootstrap --join`): the\n\
         same overlay as every other box; box {box_id} owns its /24 of it."
    )));
    for w in &warnings {
        intro.push(Line::Comment(format!("WARNING: {w}")));
    }
    let b = Block {
        table: "network".into(),
        intro,
        lines: network_lines(NetValues {
            cidr: n.cidr.to_string(),
            gateway: live(
                "gateway",
                s(&gw.to_string()),
                &format!("box {box_id}'s bridge"),
            ),
            dns: live("dns", ip_list(&joiner_dns(n, gw)), "the VMs' resolver"),
            upstream_dns: live(
                "upstream_dns",
                ip_list(&n.upstream_dns),
                "VM DNS to the gateway goes here",
            ),
            pool_start: live("pool_start", s(&start.to_string()), ""),
            pool_end: live("pool_end", s(&end.to_string()), ""),
            reserved: ip_list(&n.reserved),
            reserve_from_dns: from_dns,
            domain: n.domain.clone(),
            // the cluster's NTP servers (option 42): every box offers the same ones
            ntp: (!n.ntp.is_empty()).then(|| ip_list(&n.ntp)),
            bridge: live("bridge", s(bridge), ""),
            lease_secs: live("lease_secs", n.lease_secs.to_string(), ""),
        }),
        ..Block::default()
    };
    (b, warnings)
}

/// Whether `content` defines table `name` (live, not commented out).
pub fn has_table(content: &str, name: &str) -> bool {
    content.lines().any(|l| table_header(l) == Some(name))
}

/// `content` with `block` appended as a new top-level table.
pub fn append_table(content: &str, block: &str) -> String {
    let mut out = content.trim_end_matches('\n').to_string();
    out.push_str("\n\n");
    out.push_str(block.trim_end_matches('\n'));
    out.push('\n');
    out
}

/// `[x]`, `[[x]]`, `[x.y]` -> `x`; comments and values -> `None`.
fn table_header(line: &str) -> Option<&str> {
    let l = line.trim_start();
    if !l.starts_with('[') {
        return None;
    }
    let inner = l.trim_start_matches('[');
    let name = inner.split([']', '.']).next()?.trim();
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`generate_config`] as a template, for carrying over into.
    fn template(
        resources: &LibvirtResources,
        subnet: Option<&str>,
        box_id: u8,
        join: Option<&str>,
    ) -> Template {
        template_for(
            resources,
            "qemu:///system",
            subnet,
            box_id,
            join,
            super::super::DEFAULT_NETWORK_NAME,
            super::super::DEFAULT_POOL_NAME,
            None,
            &get_hostname(),
            &[],
            None,
        )
    }

    #[test]
    fn test_generate_config() {
        let resources = LibvirtResources {
            networks: vec![super::super::libvirt_setup::NetworkInfo {
                name: "default".to_string(),
                bridge: "virbr0".to_string(),
            }],
            pools: vec![super::super::libvirt_setup::StoragePoolInfo {
                name: "default".to_string(),
            }],
        };

        // the network bootstrap ensured wins over whatever sorts first
        let mut multi = resources.clone();
        multi.networks.insert(
            0,
            super::super::libvirt_setup::NetworkInfo {
                name: "default".into(),
                bridge: "virbr0".into(),
            },
        );
        multi
            .networks
            .push(super::super::libvirt_setup::NetworkInfo {
                name: "xdebbie".into(),
                bridge: "virbr-xdebbie".into(),
            });
        let named = generate_config_for(
            &multi,
            "qemu:///system",
            None,
            1,
            None,
            "xdebbie",
            "nope",
            None,
            "box.example",
            &[],
            None,
        );
        let parsed: crate::config::Config = toml::from_str(&named).unwrap();
        assert_eq!(
            parsed.mesh_config().to_spec().bridge(),
            "virbr-xdebbie",
            "{named}"
        );
        assert!(named.contains("bridge = \"virbr-xdebbie\""), "{named}");
        // the advertise host is what was passed in, the host's name is still the hostname
        assert_eq!(
            parsed.advertise_url.as_deref(),
            Some("https://box.example:23443"),
            "{named}"
        );
        let by_addr = generate_config_for(
            &multi,
            "qemu:///system",
            Some("10.23.0.0/16"),
            1,
            None,
            "xdebbie",
            "nope",
            None,
            "192.168.1.164",
            &["192.168.1.1".parse().unwrap()],
            None,
        );
        let parsed: crate::config::Config = toml::from_str(&by_addr).unwrap();
        assert_eq!(
            parsed.advertise_url.as_deref(),
            Some("https://192.168.1.164:23443"),
            "{by_addr}"
        );
        assert_eq!(
            parsed.hosts.first().map(|h| h.name.as_str()),
            Some(get_hostname().as_str()),
            "{by_addr}"
        );
        let net = parsed.network.as_ref().unwrap();
        assert_eq!(
            net.upstream_dns
                .iter()
                .map(|d| d.to_string())
                .collect::<Vec<_>>(),
            ["192.168.1.1"],
            "{by_addr}"
        );
        assert_eq!(
            net.gateway.map(|g| g.to_string()).as_deref(),
            Some("10.23.1.1"),
            "{by_addr}"
        );
        net.validate().unwrap();

        let config = generate_config(&resources, "qemu:///system", Some("10.23.0.0/16"), 2, None);
        assert!(
            config.contains("\n[network]\ncidr = \"10.23.0.0/16\""),
            "{config}"
        );
        assert!(config.contains("\ngateway = \"10.23.2.1\""), "{config}");
        assert!(
            config.contains("\npool_start = \"10.23.2.2\"\npool_end = \"10.23.2.254\""),
            "{config}"
        );
        // no room on a /24 for box 2: block lines stay commented, file still parses
        let narrow = generate_config(
            &resources,
            "qemu:///system",
            Some("192.168.100.0/24"),
            2,
            None,
        );
        assert!(
            narrow.contains("\n# gateway = \"<this bridge's address>\""),
            "{narrow}"
        );
        let _: crate::config::Config = toml::from_str(&narrow).unwrap();
        let adopted = generate_config(
            &resources,
            "qemu:///system",
            None,
            0,
            Some("https://ca:23443/"),
        );
        assert!(adopted.contains("\n# [network]\n# cidr = "), "{adopted}");
        // both must parse as config
        let parsed: crate::config::Config = toml::from_str(&config).unwrap();
        let joined: crate::config::Config = toml::from_str(&adopted).unwrap();
        assert_eq!(parsed.ca_url, None);
        assert_eq!(joined.ca_url.as_deref(), Some("https://ca:23443"));
        // A re-join to another CA wins over the carried-over ca_url.
        let config_t = template(&resources, Some("10.23.0.0/16"), 2, None);
        assert_eq!(config_t.render(), config);
        let rejoined = carry_over_except(&adopted, &config_t, &["ca_url"]).unwrap();
        let rejoined: crate::config::Config = toml::from_str(&rejoined).unwrap();
        assert_eq!(rejoined.ca_url, None);
        let kept: crate::config::Config =
            toml::from_str(&carry_over(&adopted, &config_t).unwrap()).unwrap();
        assert_eq!(kept.ca_url.as_deref(), Some("https://ca:23443"));
        // the generated [mesh] is live, on the discovered bridge, with managed WireGuard
        let mesh = parsed.mesh_config().to_spec();
        assert!(
            mesh.enabled && mesh.bridge() == "virbr0" && mesh.wireguard.is_some(),
            "{config}"
        );
        assert_eq!(mesh.box_id, 2);
        assert!(config.contains("listen = \"0.0.0.0:23443\""));
        assert!(config.contains("bridge = \"virbr0\""));
        assert!(config.contains("storage_pool = \"default\""));
        // advertise_url must be live (not commented out) and use https://
        assert!(
            config.contains("\nadvertise_url = \"https://"),
            "advertise_url not set in generated config:\n{config}"
        );
        // tls_cert and tls_key must be live (not commented out)
        assert!(
            config.contains("\ntls_cert = \"/etc/xdebbie/api-cert.pem\""),
            "tls_cert not set:\n{config}"
        );
        assert!(config.contains("\ntls_key"), "tls_key not set:\n{config}");
    }

    #[test]
    fn set_mesh_box_rewrites_only_the_box_line() {
        let c = "listen = \"0.0.0.0:23443\"\n\n[mesh]\nenabled = true\nbox = 0   # old comment\nvni = 23\n\n[[mesh.peers]]\nbox = 7\n";
        let out = set_mesh_box(c, 3);
        assert_eq!(
            out,
            "listen = \"0.0.0.0:23443\"\n\n[mesh]\nenabled = true\nbox = 3   # old comment\nvni = 23\n\n[[mesh.peers]]\nbox = 7\n"
        );
        let t: toml::Table = toml::from_str(&out).unwrap();
        assert_eq!(t["mesh"]["box"].as_integer(), Some(3));

        // [mesh] without a box line gets one; no [mesh] at all gets a section.
        let out = set_mesh_box(
            "[mesh]\nenabled = true\n\n[network]\ncidr = \"10.0.0.0/16\"\n",
            5,
        );
        let t: toml::Table = toml::from_str(&out).unwrap();
        assert_eq!(t["mesh"]["box"].as_integer(), Some(5));
        assert_eq!(t["network"]["cidr"].as_str(), Some("10.0.0.0/16"));
        let out = set_mesh_box("listen = \"0.0.0.0:23443\"\n", 9);
        let t: toml::Table = toml::from_str(&out).unwrap();
        assert_eq!(t["mesh"]["box"].as_integer(), Some(9));
        assert_eq!(t["listen"].as_str(), Some("0.0.0.0:23443"));

        // The generated template round-trips.
        let resources = LibvirtResources {
            networks: vec![],
            pools: vec![],
        };
        let g = generate_config(&resources, "qemu:///system", None, 0, None);
        let t: toml::Table = toml::from_str(&set_mesh_box(&g, 4)).unwrap();
        assert_eq!(t["mesh"]["box"].as_integer(), Some(4));
    }

    #[test]
    fn set_top_level_rewrites_replaces_template_or_inserts() {
        // Live line keeps its comment.
        let c = "listen = \"0.0.0.0:23443\"\nca_url = \"https://old:23443\"   # the CA\n\n[mesh]\nbox = 0\n";
        let out = set_top_level(c, "ca_url", "\"https://new:23443\"");
        assert_eq!(
            out,
            "listen = \"0.0.0.0:23443\"\nca_url = \"https://new:23443\"   # the CA\n\n[mesh]\nbox = 0\n"
        );
        // The template's commented-out line is replaced in place.
        let resources = LibvirtResources {
            networks: vec![],
            pools: vec![],
        };
        let g = generate_config(&resources, "qemu:///system", None, 0, None);
        assert!(g.contains("\n# ca_url = "));
        let out = set_top_level(&g, "ca_url", "\"https://ca:23443\"");
        assert!(!out.contains("\n# ca_url = "));
        let t: toml::Table = toml::from_str(&out).unwrap();
        assert_eq!(t["ca_url"].as_str(), Some("https://ca:23443"));
        assert_eq!(out.lines().count(), g.lines().count());
        // No such line at all: inserted before the first table, not inside one.
        let out = set_top_level(
            "listen = \"0.0.0.0:23443\"\n\n[mesh]\nbox = 0\n",
            "ca_url",
            "\"https://ca:23443\"",
        );
        let t: toml::Table = toml::from_str(&out).unwrap();
        assert_eq!(t["ca_url"].as_str(), Some("https://ca:23443"));
        assert_eq!(t["mesh"]["box"].as_integer(), Some(0));
        assert!(t["mesh"].get("ca_url").is_none());
    }

    #[test]
    fn regeneration_keeps_operator_settings() {
        let resources = LibvirtResources {
            networks: vec![super::super::libvirt_setup::NetworkInfo {
                name: "default".to_string(),
                bridge: "virbr0".to_string(),
            }],
            pools: vec![super::super::libvirt_setup::StoragePoolInfo {
                name: "default".to_string(),
            }],
        };
        let old = r#"
listen = "0.0.0.0:23443"
state_file = "/var/lib/xdebbie/state.json"
policy = "pack"
volume_group = "timesink-vg"
thin_pool = "abe"
advertise_url = "https://timesink.example:23443"

[network]
cidr = "10.23.0.0/16"
leader_only = true

[mesh]
enabled = true
box = 0
underlay = "wg-flock"
allow_plain_underlay = true

[mesh.wireguard]
listen_port = 51820

[[mesh.peers]]
box = 1
pubkey = "k"
endpoint = "gram.example:51820"

[[hosts]]
name = "timesink.example"
uri = "qemu:///system"
abe = "http://10.22.0.1:80"
cpu_overcommit = 4.0
"#;
        // The template emits its own [network] (created subnet) and [[hosts]].
        let generated = template(&resources, Some("192.168.100.0/24"), 0, None);
        let merged = carry_over(old, &generated).unwrap();
        let cfg: crate::config::Config =
            toml::from_str(&merged).unwrap_or_else(|e| panic!("{e}\n{merged}"));

        assert_eq!(cfg.volume_group.as_deref(), Some("timesink-vg"));
        assert_eq!(cfg.thin_pool.as_deref(), Some("abe"));
        assert_eq!(
            cfg.advertise_url.as_deref(),
            Some("https://timesink.example:23443")
        );
        assert!(merged.contains("policy = \"pack\"") && !merged.contains("policy = \"spread\""));
        let net = cfg.network.unwrap();
        assert_eq!(net.cidr.to_string(), "10.23.0.0/16");
        assert!(net.leader_only);
        // the template's cidr is gone; the comment above the kept one names it
        assert!(
            merged.contains(
                "# kept from the previous file (default: \"192.168.100.0/24\")\ncidr = \"10.23.0.0/16\""
            ),
            "{merged}"
        );
        assert!(
            !merged.contains("Kept from") && !merged.contains("# was "),
            "{merged}"
        );
        let mesh = cfg.mesh.unwrap();
        assert!(mesh.enabled);
        assert_eq!(mesh.peers.len(), 1);
        assert_eq!(cfg.hosts.len(), 1);
        assert_eq!(cfg.hosts[0].abe.as_deref(), Some("http://10.22.0.1:80"));
        assert_eq!(cfg.hosts[0].cpu_overcommit, 4.0);
        // Generated things still come from the template.
        assert!(merged.contains("token_file = \"/etc/xdebbie/token\""));

        // Nothing to keep: untouched.
        assert_eq!(
            carry_over("listen = \"1.2.3.4:23443\"\n", &generated).unwrap(),
            generated.render()
        );
        assert!(carry_over("not = [toml", &generated).is_err());
    }

    fn cluster_net(cidr: &str, pool: (&str, &str)) -> crate::dhcp::NetworkStatus {
        let s = format!(
            r#"{{"cidr":"{cidr}","gateway":"10.23.0.1","dns":["10.23.0.1"],"pool_start":"{}","pool_end":"{}",
                "reserved":["10.23.0.9"],"upstream_dns":["192.168.1.1"],"lease_secs":86400,"domain":"vm.example",
                "dhcp":{{"enabled":true,"bridge":"virbr-xdebbie","bound":true,"active":true,"leader_only":false,
                "counters":{{"offers":0,"acks":0,"naks":0,"ignored_unknown":0,"ignored_standby":0,"ignored_other":0,"parse_errors":0,"send_errors":0}},"seen":[]}}}}"#,
            pool.0, pool.1
        );
        serde_json::from_str(&s).unwrap()
    }

    #[test]
    fn network_block_copies_the_dns_zones_that_reserve() {
        let mut n = cluster_net("10.23.0.0/16", ("10.23.0.16", "10.23.0.239"));
        n.reserve_from_dns = vec![crate::dhcp::dnsres::DnsSource {
            zone: "mesh.example.org".into(),
            server: "10.23.0.1".into(),
        }];
        let (block, _) = network_block(&n, 1, "virbr-xdebbie");
        let t: toml::Value = toml::from_str(&block).unwrap();
        let z = &t["network"]["reserve_from_dns"][0];
        assert_eq!(z["zone"].as_str(), Some("mesh.example.org"));
        assert_eq!(z["server"].as_str(), Some("10.23.0.1"));
        // and it parses back as a [network] table
        let _: crate::dhcp::NetworkConfig = t["network"].clone().try_into().unwrap();
    }

    #[test]
    fn network_block_copies_overlay_and_takes_own_slash_24() {
        let n = cluster_net("10.23.0.0/16", ("10.23.0.2", "10.23.0.254"));
        let (block, warnings) = network_block(&n, 2, "virbr-xdebbie");
        assert!(warnings.is_empty(), "{warnings:?}");
        let t: toml::Value = toml::from_str(&block).unwrap();
        let net = &t["network"];
        assert_eq!(net["cidr"].as_str(), Some("10.23.0.0/16"));
        // box 2's own bridge is its VMs' gateway and DNS (the cluster's DNS was just box 0's bridge)
        assert_eq!(net["gateway"].as_str(), Some("10.23.2.1"));
        assert_eq!(
            net["dns"].as_array().unwrap()[0].as_str(),
            Some("10.23.2.1")
        );
        assert_eq!(net["pool_start"].as_str(), Some("10.23.2.2"));
        assert_eq!(net["pool_end"].as_str(), Some("10.23.2.254"));
        assert_eq!(net["domain"].as_str(), Some("vm.example"));
        // the cluster's reservations are kept as-is; nothing is added
        let reserved: Vec<&str> = net["reserved"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(reserved, ["10.23.0.9"]);
        // the cluster's upstream resolver comes along: every box's VMs ask box 0's server
        assert_eq!(
            net["upstream_dns"].as_array().unwrap()[0].as_str(),
            Some("192.168.1.1")
        );
        // and it is a valid [network] for the daemon
        let cfg: crate::config::Config =
            toml::from_str(&format!("state_file = \"/x\"\n{block}")).unwrap();
        cfg.network.unwrap().validate().unwrap();

        // a real DNS server is kept
        let mut named = cluster_net("10.23.0.0/16", ("10.23.0.2", "10.23.0.254"));
        named.dns = vec!["10.23.0.53".parse().unwrap()];
        let (block, _) = network_block(&named, 1, "br");
        let t: toml::Value = toml::from_str(&block).unwrap();
        assert_eq!(
            t["network"]["dns"].as_array().unwrap()[0].as_str(),
            Some("10.23.0.53")
        );

        // a resolver on the cluster's bridge itself (no forwarding there):
        // ask it directly, not this box's bridge, which would forward nowhere
        let mut served = cluster_net("10.23.0.0/16", ("10.23.0.2", "10.23.0.254"));
        served.upstream_dns = vec![];
        let (block, _) = network_block(&served, 5, "br");
        let t: toml::Value = toml::from_str(&block).unwrap();
        assert_eq!(
            t["network"]["dns"].as_array().unwrap()[0].as_str(),
            Some("10.23.0.1")
        );

        // the first box still allocating from the whole range is flagged
        let wide = cluster_net("10.23.0.0/16", ("10.23.0.16", "10.23.255.254"));
        let (_, warnings) = network_block(&wide, 1, "br");
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("10.23.0.2-10.23.0.254"),
            "{}",
            warnings[0]
        );

        // no room for this box on a narrow overlay
        let small = cluster_net("192.168.100.0/24", ("192.168.100.2", "192.168.100.254"));
        let (_, warnings) = network_block(&small, 1, "br");
        assert!(
            warnings.iter().any(|w| w.contains("room for 1 box")),
            "{warnings:?}"
        );
    }

    #[test]
    fn kept_config_gains_network_once() {
        let kept = "listen = \"0.0.0.0:23443\"\n\n# [network]\n# cidr = \"x\"\n\n[mesh]\nbox = 1\n";
        assert!(!has_table(kept, "network"));
        let n = cluster_net("10.23.0.0/16", ("10.23.0.2", "10.23.0.254"));
        let out = append_table(kept, &network_block(&n, 1, "virbr-xdebbie").0);
        assert!(has_table(&out, "network"));
        let t: toml::Value = toml::from_str(&out).unwrap();
        assert_eq!(t["network"]["pool_start"].as_str(), Some("10.23.1.2"));
        assert_eq!(t["network"]["gateway"].as_str(), Some("10.23.1.1"));
        assert_eq!(t["mesh"]["box"].as_integer(), Some(1));
    }

    #[test]
    fn generated_join_config_carries_cluster_network() {
        let resources = LibvirtResources {
            networks: vec![super::super::libvirt_setup::NetworkInfo {
                name: "xdebbie".into(),
                bridge: "virbr-xdebbie".into(),
            }],
            pools: vec![],
        };
        let n = cluster_net("10.23.0.0/16", ("10.23.0.2", "10.23.0.254"));
        let g = generate_config_for(
            &resources,
            "qemu:///system",
            None,
            3,
            Some("https://ca:23443"),
            "xdebbie",
            "xdebbie",
            Some(&n),
            "box.example",
            &[],
            None,
        );
        let cfg: crate::config::Config = toml::from_str(&g).unwrap();
        let net = cfg.network.unwrap();
        assert_eq!(net.cidr.to_string(), "10.23.0.0/16");
        assert_eq!(
            net.pool_start.map(|p| p.to_string()).as_deref(),
            Some("10.23.3.2")
        );
        assert_eq!(
            net.pool_end.map(|p| p.to_string()).as_deref(),
            Some("10.23.3.254")
        );
        assert_eq!(
            net.gateway.map(|p| p.to_string()).as_deref(),
            Some("10.23.3.1")
        );
        assert!(!g.contains("# [network]"), "{g}");
    }

    // ---- the template against the daemon, the docs and a real box ----

    use crate::bootstrap::template::{Key, Line, State, carry};

    fn no_resources() -> LibvirtResources {
        LibvirtResources {
            networks: vec![],
            pools: vec![],
        }
    }

    fn xdebbie_resources() -> LibvirtResources {
        LibvirtResources {
            networks: vec![super::super::libvirt_setup::NetworkInfo {
                name: "xdebbie".into(),
                bridge: "virbr-xdebbie".into(),
            }],
            pools: vec![super::super::libvirt_setup::StoragePoolInfo {
                name: "xdebbie".into(),
            }],
        }
    }

    /// Box 5 of the example cluster: what its `bootstrap --force` would
    /// start from. 15.5 GiB, joined to box0, the cluster's overlay.
    fn box5_template() -> Template {
        let n: crate::dhcp::NetworkStatus = serde_json::from_str(
            r#"{"cidr":"10.23.0.0/16","gateway":"10.23.0.1","dns":["10.23.0.1"],
                "pool_start":"10.23.0.2","pool_end":"10.23.0.254","reserved":["10.23.0.9"],
                "upstream_dns":[],"lease_secs":86400,"domain":"mesh.example.org","ntp":["10.23.0.247"],
                "dhcp":{"enabled":true,"bridge":"virbr-xdebbie","bound":true,"active":true,"leader_only":false,
                "counters":{"offers":0,"acks":0,"naks":0,"ignored_unknown":0,"ignored_standby":0,"ignored_other":0,"parse_errors":0,"send_errors":0},"seen":[]}}"#,
        )
        .unwrap();
        template_for(
            &xdebbie_resources(),
            "qemu:///system",
            None,
            5,
            Some("https://box0.example.org:23443"),
            "xdebbie",
            "xdebbie",
            Some(&n),
            "192.0.2.25",
            &[],
            Some(15_872),
        )
    }

    /// A real box's file from 2026-11-28 (a joiner with abe, discovery on,
    /// its own failure domain), names and addresses replaced. Written by
    /// the bootstrap before this template: kept keys above the header, a
    /// bare banner, a `# was` comment, `[network]` without its comments.
    const BOX5_BEFORE: &str = include_str!("testdata/box5-before.toml");

    /// The repository root.
    fn repo() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    /// Every key line: its table, and the key as the daemon sees it
    /// (a line in a commented-out block is an example).
    fn keys_of(t: &Template) -> Vec<(String, Key)> {
        t.blocks
            .iter()
            .flat_map(|b| {
                b.lines.iter().filter_map(|l| match l {
                    Line::Key(k) if b.commented => Some((
                        b.table.clone(),
                        Key {
                            state: State::Example,
                            ..k.clone()
                        },
                    )),
                    Line::Key(k) => Some((b.table.clone(), k.clone())),
                    _ => None,
                })
            })
            .collect()
    }

    #[test]
    fn reserved_memory_scales_with_the_box() {
        assert_eq!(
            reserved_memory_for(None),
            4096,
            "unknown: the daemon's default"
        );
        assert_eq!(reserved_memory_for(Some(4096)), 2048, "never below 2 GiB");
        assert_eq!(reserved_memory_for(Some(8192)), 2048);
        assert_eq!(reserved_memory_for(Some(15_872)), 2560, "a 15.5 GiB box");
        assert_eq!(reserved_memory_for(Some(65_536)), 9984, "64 GiB");
        assert_eq!(
            parse_meminfo("MemTotal:       16252928 kB\nMemFree: 1 kB\n"),
            Some(15_872)
        );
        assert_eq!(parse_meminfo("nothing"), None);
        let g = generate_config_for(
            &xdebbie_resources(),
            "qemu:///system",
            Some("10.23.0.0/16"),
            0,
            None,
            "xdebbie",
            "xdebbie",
            None,
            "box0.example.org",
            &[],
            Some(65_536),
        );
        let cfg: crate::config::Config = toml::from_str(&g).unwrap();
        assert_eq!(cfg.hosts[0].reserved_memory_mib, 9984);
        assert_eq!(cfg.hosts[0].mem_overcommit, 1.0);
    }

    /// Keys the template sets to what bootstrap found or chose, not to the
    /// daemon's default (docs/reference/configuration.md, "Bootstrap
    /// writes"). Every other set line, and every commented-out line not
    /// marked as an example, must be the daemon's default.
    const BOOTSTRAP_CHOOSES: &[&str] = &[
        ".listen",
        ".advertise_url",
        ".token_file",
        ".tls_cert",
        ".tls_key",
        "mesh.box",
        "mesh.bridge",
        "hosts.name",
        "hosts.uri",
        "hosts.storage_pool",
        "hosts.bridge",
        "hosts.cpu_overcommit",
        "hosts.reserved_memory_mib",
    ];

    #[test]
    fn every_commented_default_is_the_daemons() {
        let t = template(&no_resources(), Some("10.23.0.0/16"), 2, None);
        let base = |table: &str| -> Option<&str> {
            Some(match table {
                "" => "",
                "network" => "[network]\ncidr = \"10.23.0.0/16\"\n",
                "mesh" => "[mesh]\n",
                "mesh.wireguard" => "[mesh.wireguard]\n",
                "clients" => "[clients]\n",
                "hosts" => "[[hosts]]\nname = \"h\"\nuri = \"qemu:///system\"\n",
                _ => return None,
            })
        };
        let mut checked = 0;
        for (table, k) in keys_of(&t) {
            let path = format!("{table}.{}", k.key);
            let set_by_bootstrap = BOOTSTRAP_CHOOSES.contains(&path.as_str())
                || (table == "network" && k.state == State::Live);
            if k.state == State::Example || set_by_bootstrap {
                continue;
            }
            let Some(b) = base(&table) else { continue };
            if b.contains(&format!("\n{} = ", k.key)) {
                continue;
            }
            let without: crate::config::Config = toml::from_str(b).unwrap();
            let doc = format!("{b}{} = {}\n", k.key, k.value);
            let with: crate::config::Config =
                toml::from_str(&doc).unwrap_or_else(|e| panic!("{path}: {e}\n{doc}"));
            assert_eq!(
                format!("{with:?}"),
                format!("{without:?}"),
                "{path} = {} in the template is not the daemon's default",
                k.value
            );
            checked += 1;
        }
        assert!(checked > 30, "only {checked} keys checked");
    }

    /// Field names (serde's) of `pub struct name` in `src`, skipping
    /// `#[serde(skip)]` fields: the same reading as tests/lint-config-doc.sh.
    fn struct_keys(src: &str, name: &str) -> Vec<String> {
        let start = src
            .find(&format!("pub struct {name} {{\n"))
            .unwrap_or_else(|| panic!("struct {name} not found"));
        let body = &src[start..];
        let body = &body[body.find('\n').unwrap() + 1..body.find("\n}").unwrap()];
        let mut out = vec![];
        let mut attrs = String::new();
        for l in body.lines().map(str::trim) {
            if l.is_empty() || l.starts_with("//") {
                continue;
            }
            let Some(field) = l.strip_prefix("pub ").and_then(|r| r.split_once(':')) else {
                attrs.push_str(l);
                continue;
            };
            let skip =
                attrs.contains("(skip)") || attrs.contains("skip,") || attrs.contains(", skip");
            if !skip {
                let renamed = attrs
                    .split_once("rename = \"")
                    .and_then(|(_, r)| r.split_once('"'))
                    .map(|(n, _)| n.to_string());
                out.push(renamed.unwrap_or_else(|| field.0.trim().to_string()));
            }
            attrs.clear();
        }
        out
    }

    #[test]
    fn every_key_the_daemon_reads_is_in_the_template() {
        let structs: &[(&str, &str, &str)] = &[
            (include_str!("../config.rs"), "Config", ""),
            (include_str!("ca_openbao.rs"), "OpenBaoCa", "ca_openbao"),
            (
                include_str!("../frontdoor/mod.rs"),
                "FrontdoorConfig",
                "frontdoor",
            ),
            (include_str!("../dhcp/model.rs"), "NetworkConfig", "network"),
            (include_str!("../mesh/model.rs"), "MeshConfig", "mesh"),
            (
                include_str!("../mesh/model.rs"),
                "WireguardSpec",
                "mesh.wireguard",
            ),
            (include_str!("../mesh/model.rs"), "PeerSpec", "mesh.peers"),
            (
                include_str!("../mesh/model.rs"),
                "ClientSpec",
                "mesh.clients",
            ),
            (
                include_str!("../client_config.rs"),
                "ClientConfig",
                "clients",
            ),
            (include_str!("../client_config.rs"), "Zone", "clients.dns"),
            (
                include_str!("../../../xdebbie-core/src/model.rs"),
                "Host",
                "hosts",
            ),
        ];
        // filled in by the daemon; the [[hosts]] comment names them
        let daemon_fills = [
            "hosts.agent",
            "hosts.capacity",
            "hosts.last_seen",
            "hosts.abe_capacity",
            "hosts.unusable",
        ];
        let t = template(&no_resources(), Some("10.23.0.0/16"), 2, None);
        let keys = keys_of(&t);
        let mut missing = vec![];
        for (src, name, table) in structs {
            let ks = struct_keys(src, name);
            assert!(!ks.is_empty(), "{name}: no fields read");
            for k in ks {
                let sub = if table.is_empty() {
                    k.clone()
                } else {
                    format!("{table}.{k}")
                };
                let path = format!("{table}.{k}");
                let present = keys.iter().any(|(tb, key)| tb == table && key.key == k)
                    || t.blocks.iter().any(|b| b.table == sub);
                if !present && !daemon_fills.contains(&path.as_str()) {
                    missing.push(path);
                }
            }
        }
        assert!(
            missing.is_empty(),
            "not in the generated config: {missing:?}"
        );
        let r = t.render();
        for k in daemon_fills {
            let k = k.trim_start_matches("hosts.");
            assert!(r.contains(k), "the [[hosts]] comment should name {k}");
        }
    }

    /// `docs/...` paths named in `text`.
    fn doc_paths(text: &str) -> Vec<String> {
        let mut out = vec![];
        let mut rest = text;
        while let Some(i) = rest.find("docs/") {
            let tail = &rest[i..];
            let end = tail
                .find(|c: char| !(c.is_ascii_alphanumeric() || "_./-".contains(c)))
                .unwrap_or(tail.len());
            let p = tail[..end].trim_end_matches('.');
            out.push(p.to_string());
            rest = &tail[end..];
        }
        out
    }

    #[test]
    fn every_doc_path_in_the_template_exists() {
        let first = template(&no_resources(), Some("10.23.0.0/16"), 0, None).render();
        let adopted = template(&no_resources(), None, 0, None).render();
        let joiner = box5_template().render();
        let example =
            std::fs::read_to_string(repo().join("docs/reference/xdebbied.example.toml")).unwrap();
        for (what, text) in [
            ("first box", &first),
            ("adopted", &adopted),
            ("joiner", &joiner),
            ("example", &example),
        ] {
            let paths = doc_paths(text);
            assert!(paths.len() > 10, "{what}: {paths:?}");
            for p in paths {
                assert!(
                    repo().join(&p).is_file(),
                    "{what} names {p}, which does not exist"
                );
            }
            // the machine's own name is not the template's: measured as a
            // short one (GitHub's runners are named like
            // runnervm3lb7s.2spmq0clyhdebnsljhn1h5d3vg.ex.internal.cloudapp.net,
            // which made advertise_url 92 columns there, 2026-12-01)
            let host = get_hostname();
            for l in text.lines() {
                let l = l.replace(host.as_str(), "box1.example.org");
                assert!(l.chars().count() <= 80, "{what}: line over 80 columns: {l}");
            }
        }
    }

    #[test]
    fn a_real_box_carries_over_into_its_sections() {
        let out = regenerate(BOX5_BEFORE, &box5_template(), false, true, 5).unwrap();
        // the same daemon config, value for value
        let before: crate::config::Config = toml::from_str(BOX5_BEFORE).unwrap();
        let after: crate::config::Config =
            toml::from_str(&out).unwrap_or_else(|e| panic!("{e}\n{out}"));
        assert_eq!(format!("{after:?}"), format!("{before:?}"), "{out}");
        // nothing above the header, no banner, no trailing `# was`
        assert!(
            out.starts_with("# xdebbied configuration, written by"),
            "{out}"
        );
        assert!(!out.contains("Kept from the previous"), "{out}");
        assert!(!out.contains("# was "), "{out}");
        assert!(!out.contains("docs/autodiscovery.md") && !out.contains("docs/network.md"));
        // every kept key sits in its section, under that section's comments
        let at = |needle: &str| {
            out.find(needle)
                .unwrap_or_else(|| panic!("{needle:?} missing:\n{out}"))
        };
        let storage = at("# --- Storage");
        let tools = at("# --- Tools");
        assert!(
            (storage..tools).contains(&at("\nvolume_group = \"abe\"")),
            "{out}"
        );
        assert!(
            (storage..tools).contains(&at("\nthin_pool = \"abe\"")),
            "{out}"
        );
        let cluster = at("# --- Cluster");
        assert!(
            (cluster..storage).contains(&at("\nenable_discovery = true")),
            "{out}"
        );
        assert!(at("# --- Identity") < at("\nca_url = \"https://box0.example.org:23443\""));
        // [network] keeps its comments, right above its header
        assert!(at("# --- [network]") < at("\n[network]\ncidr = "));
        assert!(at("[network]") < at("\ndomain = \"mesh.example.org\""));
        let hosts = at("\n[[hosts]]\n");
        assert!(at("# --- [[hosts]]") < hosts);
        assert!(hosts < at("\nabe = \"https://10.22.5.1:2\""));
        assert!(out[hosts..].contains("WARNING: keep mem_overcommit at 1.0"));
        // values that differ from the new defaults say so, once each
        for (line, default) in [
            ("enable_discovery = true", "false"),
            ("failure_domain = \"box5\"", "\"default\""),
            ("reserved_memory_mib = 2048", "2560"),
            ("volume_group = \"abe\"", "unset"),
            ("abe = \"https://10.22.5.1:2\"", "unset"),
        ] {
            let want = format!("# kept from the previous file (default: {default})\n{line}");
            assert!(out.contains(&want), "{want:?} missing:\n{out}");
        }
        assert!(
            !out.contains("(default: 1.0)\nmem_overcommit"),
            "1 is 1.0:\n{out}"
        );
        // a second regeneration changes nothing
        assert_eq!(
            regenerate(&out, &box5_template(), false, true, 5).unwrap(),
            out
        );
    }

    const EXAMPLE_HEAD: &str = "\
# A full xdebbied.toml: box 5 of a cluster, joined to box0.example.org,
# with abe disks, an LVM thin pool, discovery on and a failure domain of
# its own. It is a real box's file in the generated layout, with the
# names and addresses replaced; see docs/reference/configuration.md.
#
# Made from the template and that box's old file by the test
# the_example_is_a_real_box_in_the_template (bootstrap/config_gen.rs).
# After changing the template, run it with XDEBBIE_BLESS=1 to rewrite
# this file.
#
";

    #[test]
    fn the_example_is_a_real_box_in_the_template() {
        // the real file's `abe = "https://10.22.5.1:2"` is right: abe's API
        // port is 2 (its ABE_LISTEN default)
        let old = crate::bootstrap::template::parse_old(BOX5_BEFORE).unwrap();
        let (t, report) = carry(
            &old,
            &box5_template(),
            KEEP_SCALARS,
            KEEP_TABLES,
            &["mesh.box"],
            false,
        );
        assert!(report.not_carried.is_empty(), "{report:?}");
        let want = format!("{EXAMPLE_HEAD}{}", t.render());
        let path = repo().join("docs/reference/xdebbied.example.toml");
        if std::env::var_os("XDEBBIE_BLESS").is_some() {
            std::fs::write(&path, &want).unwrap();
        }
        let have = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            have, want,
            "the example is out of date: run this test with XDEBBIE_BLESS=1"
        );
        let cfg: crate::config::Config =
            toml::from_str(&have).unwrap_or_else(|e| panic!("{e}\n{have}"));
        cfg.network.as_ref().unwrap().validate().unwrap();
        assert!(cfg.enable_discovery);
        assert_eq!(cfg.hosts[0].abe.as_deref(), Some("https://10.22.5.1:2"));
        assert_eq!(cfg.hosts[0].failure_domain, "box5");
        assert_eq!(cfg.mesh_config().box_id, 5);
        assert!(!have.contains("kept from the previous file"));
        for site in ["bmath", "timesink", "simply", "192.168."] {
            assert!(!have.contains(site), "site name {site} in the example");
        }
    }
}
