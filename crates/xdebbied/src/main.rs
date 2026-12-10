// SPDX-License-Identifier: GPL-3.0-or-later
//! xdebbied — a small VM scheduler and lifecycle manager for libvirt hosts.

mod abe;
mod abe_sign;
mod agent;
mod api;
mod bootstrap;
#[cfg(test)]
mod churn_tests;
mod client_config;
mod config;
mod dhcp;
mod discovery;
mod election;
mod enroll;
mod fenced;
mod frontdoor;
mod images;
mod keyed_lock;
mod leader;
mod libvirt;
mod lvm;
mod mesh;
#[cfg(test)]
mod mesh_join_tests;
mod mirror;
mod preflight;
mod reconcile;
mod registrar;
mod settings;
mod shares;
mod sources;
mod storage;
mod store;
mod tls;
mod token;

use std::{path::PathBuf, sync::Arc};

use anyhow::Context;
use clap::{Parser, Subcommand};
use tracing::{info, warn};

#[derive(Parser)]
#[command(version, about = "XDebbie VM orchestrator daemon")]
struct Cli {
    #[arg(
        short,
        long,
        env = "XDEBBIED_CONFIG",
        default_value = "/etc/xdebbie/xdebbied.toml"
    )]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the API server and reconciler (default).
    Serve {
        /// Run bootstrap before starting server
        #[arg(long)]
        bootstrap: bool,
        /// Start only the API and the Geneve mesh module: no libvirt, no
        /// LVM, no discovery. Used by the mesh test harness.
        #[arg(long)]
        mesh_only: bool,
    },
    /// Check that every configured host is reachable over libvirt.
    Check,
    /// Bootstrap xdebbied: install deps, create resources, generate config & token.
    Bootstrap {
        /// Regenerate the config (the old one is backed up and your settings
        /// carried over). On the CA box also a new API token and certificate;
        /// on a joined box a new enrolment
        #[arg(long)]
        force: bool,
        /// Libvirt URI to use
        #[arg(long, default_value = "qemu:///system")]
        uri: String,
        /// Network name to create
        #[arg(long, default_value = "xdebbie")]
        network: String,
        /// Overlay subnet (CIDR). One /16 for the cluster; box N's bridge
        /// is <subnet>.N.1 and its VMs get <subnet>.N.2-254
        #[arg(long, default_value = "10.23.0.0/16")]
        subnet: String,
        /// Storage pool name to create
        #[arg(long, default_value = "xdebbie")]
        pool: String,
        /// Storage pool path
        #[arg(long, default_value = "/var/lib/libvirt/xdebbie")]
        pool_path: String,
        /// Mesh box id (0-253, unique per cluster). Normally not needed:
        /// the first box takes 0 and a joining box is assigned one by the
        /// CA box at approval. Written to [mesh] and used for the bridge
        /// MAC 52:54:00:23:<box>:fe when the network is created.
        #[arg(long, value_parser = clap::value_parser!(u8).range(0..=253))]
        r#box: Option<u8>,
        /// Join an existing cluster: API URL of the box bootstrapped first
        /// (it holds the cluster CA), e.g. https://node0:23443. This box
        /// gets a certificate from it once an operator runs
        /// `xdctl approve <this hostname>` there, then the cluster token.
        #[arg(long, value_name = "URL")]
        join: Option<String>,
        /// Expected `sha256:...` fingerprint of the cluster CA (printed by
        /// bootstrap on the CA box). Without it you are asked to confirm.
        #[arg(long, value_name = "FP", requires = "join")]
        ca_fingerprint: Option<String>,
        /// Start a new cluster here without listening for an existing one.
        #[arg(long, conflicts_with = "join")]
        standalone: bool,
        /// Without --join/--standalone: seconds to listen for a running
        /// cluster's announcements before deciding (0 = don't listen).
        #[arg(long, default_value_t = bootstrap::discover::DEFAULT_LISTEN_SECS, value_name = "SECS")]
        discover_secs: u64,
    },
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cli = Cli::parse();

    // Bootstrap runs outside the async runtime: it is plain blocking work
    // (shelling out, and HTTP to the CA box when joining).
    match &cli.cmd {
        Some(Cmd::Bootstrap {
            force,
            uri,
            network,
            subnet,
            pool,
            pool_path,
            r#box,
            join,
            ca_fingerprint,
            standalone,
            discover_secs,
        }) => {
            let opts = bootstrap::BootstrapOptions {
                config_path: cli.config.clone(),
                force: *force,
                libvirt_uri: uri.clone(),
                network_name: network.clone(),
                network_subnet: subnet.clone(),
                pool_name: pool.clone(),
                pool_path: pool_path.clone(),
                box_id: *r#box,
                join: join.as_deref().map(bootstrap::join::normalize_join_url),
                ca_fingerprint: ca_fingerprint.clone(),
                standalone: *standalone,
                discover_secs: *discover_secs,
                ..Default::default()
            };
            bootstrap::bootstrap(&opts)?;
            return Ok(());
        }
        Some(Cmd::Serve {
            bootstrap: true, ..
        }) => {
            // Run bootstrap first
            let opts = bootstrap::BootstrapOptions {
                config_path: cli.config.clone(),
                ..Default::default()
            };
            if let Err(e) = bootstrap::bootstrap(&opts) {
                tracing::warn!("Bootstrap failed, continuing anyway: {:#}", e);
            }
        }
        _ => {}
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting runtime")?
        .block_on(run(cli))
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    if !cli.config.exists() {
        fatal_config(anyhow::anyhow!(
            "{} does not exist: this box was never bootstrapped (run: sudo xdebbied bootstrap)",
            cli.config.display()
        ));
    }
    let cfg = Arc::new(
        config::Config::load(&cli.config)
            .with_context(|| format!("loading {}", cli.config.display()))
            .unwrap_or_else(|e| fatal_config(e)),
    );

    // Geneve mesh. The TOML section is validated here; a bad one stops the
    // daemon with an error naming the field.
    let mesh = mesh::MeshManager::new(
        Arc::new(mesh::IpCliNetOps::default()),
        cfg.state_dir(),
        Some(&cfg.mesh_config()),
        cfg.api_overrides_configfile,
    )
    .context("mesh configuration")
    .unwrap_or_else(|e| fatal_config(e));

    if matches!(
        cli.cmd,
        Some(Cmd::Serve {
            mesh_only: true,
            ..
        })
    ) {
        let token = load_token(&cfg)?;
        let listen = cfg.effective_listen();
        tokio::spawn(mesh.clone().run());
        let v1 = api::mesh::router(api::mesh::MeshApi { mesh }).layer(
            axum::middleware::from_fn_with_state(token, api::authenticate),
        );
        let app = axum::Router::new()
            .route("/healthz", axum::routing::get(|| async { "ok" }))
            .nest("/v1", v1);
        info!("xdebbied --mesh-only: API + mesh module only");
        return serve(&cfg, listen, app).await;
    }

    // What bootstrap should have left here, checked read-only: the unit no
    // longer runs bootstrap before every start (preflight.rs).
    if !matches!(cli.cmd, Some(Cmd::Check)) {
        preflight::run(&cfg, &cli.config);
        // VM NAT/DNS forwarding: an nftables table, gone after a reboot.
        if let Err(e) = bootstrap::firewall::apply_vm_egress(&cfg) {
            tracing::warn!(
                "VM egress (nftables) not applied: {e:#}; VMs here may not reach outside the box until `sudo xdebbied bootstrap`"
            );
        }
    }

    // Initialize LVM if configured
    let lvm_manager = if let Some(ref vg_name) = cfg.volume_group {
        let lvm = lvm::LvmManager::new(vg_name.clone(), cfg.thin_pool.clone());
        if !lvm.vg_exists()? {
            anyhow::bail!(
                "Volume group '{}' not found. Create it with:\n  \
                 sudo pvcreate /dev/sdX\n  \
                 sudo vgcreate {} /dev/sdX",
                vg_name,
                vg_name
            );
        }
        // Self-heal after a host reboot: make sure the thin pool and VM
        // disks are active before libvirt tries to (re)start anything.
        if let Err(e) = lvm.ensure_activated() {
            tracing::error!("{:#}", e);
        }
        tracing::info!("Using LVM volume group: {}", vg_name);
        Some(lvm)
    } else {
        tracing::info!("LVM not configured, using qcow2 storage");
        None
    };

    let hv = Arc::new(libvirt::Virsh {
        bin: cfg.virsh.clone(),
        seed_command: cfg.seed_command.clone(),
        lvm: lvm_manager,
        overlay: mesh.overlay.clone(),
        abe: abe::Client::with_http(cfg.http_client(abe::TIMEOUT)),
        nvme: abe::Nvme {
            nvme_bin: cfg.nvme.clone(),
            qemu_img_bin: cfg.qemu_img.clone(),
            sys_class: cfg.nvme_sys.clone(),
            ctrl_loss_tmo: cfg.nvme_ctrl_loss_tmo_secs,
            reconnect_delay: cfg.nvme_reconnect_delay_secs,
            ..abe::Nvme::default()
        },
        base_locks: Arc::default(),
        network: cfg.network.clone(),
        // The ledger of volumes this box backs off from or gave up on:
        // fenced.json beside the state file, so a give-up outlasts a
        // restart (crate::fenced).
        guard: Arc::new(fenced::Guard::open(
            Some(cfg.state_dir().join("fenced.json")),
            &leader::local_hostname(),
            cfg.nvme_backoff(),
        )),
    });

    if let Some(Cmd::Check) = cli.cmd {
        use libvirt::Hypervisor;
        let mut bad = 0;
        for h in &cfg.hosts {
            match hv.inventory(h).await {
                Ok(c) => println!(
                    "{:<16} ok   {} cpus, {} MiB, {} GiB free in pool {}",
                    h.name, c.cpus, c.memory_mib, c.disk_free_gib, h.storage_pool
                ),
                Err(e) => {
                    bad += 1;
                    println!("{:<16} FAIL {e:#}", h.name)
                }
            }
        }
        std::process::exit(if bad == 0 { 0 } else { 1 });
    }

    // Resolve listen address once: explicit config > default-route IP > loopback.
    let listen = cfg.effective_listen();
    let api_url = cfg.advertise_url(listen);

    // This box's own records go into its store as every other box must see
    // them (qemu+tls to its libvirtd, this daemon as agent), the leader's
    // included; a record of another box that still says "this machine's
    // libvirt" is marked unusable (registrar.rs, xdebbie#64).
    let store = store::Store::open(cfg.state_file.clone()).unwrap_or_else(|e| fatal_config(e));
    let own = registrar::own_records(&cfg, &api_url);
    let seeded = store
        .update(|s| registrar::seed_own_records(s, own))
        .await?;
    for n in &seeded.rewritten {
        info!(host = %n, "store: this box's record rewritten as other boxes must see it (xdebbie#64)");
    }
    for n in &seeded.marked {
        tracing::warn!(host = %n, "store: another box's record points at a local libvirt with no agent; marked unusable until that box registers (xdebbie#64)");
    }

    // The MAC fence (mesh/fence.rs) learns who owns which VM from this
    // box's store: now, before the mesh's first pass, then every 2 s.
    let mine: Vec<String> = cfg.hosts.iter().map(|h| h.name.clone()).collect();
    mesh.set_fence_ownership(mesh::fence::Ownership::of(
        store.read().await.vms.values(),
        &mine,
    ));
    {
        let (store, mesh) = (store.clone(), mesh.clone());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                let own = mesh::fence::Ownership::of(store.read().await.vms.values(), &mine);
                mesh.set_fence_ownership(own);
            }
        });
    }
    let fence: agent::FenceHook = {
        let mesh = mesh.clone();
        Arc::new(move |mac: &str, why| mesh.fence_expect(mac, why))
    };

    // Second chance for libvirt autostart: domains whose disks weren't ready
    // when libvirtd came up (LVM thin pool inactive after reboot) are started
    // now that storage has been activated. Never a domain the store places
    // on another host: that is a second copy of a VM running elsewhere
    // (xdebbie#64).
    {
        let st = store.read().await;
        for h in &cfg.hosts {
            let elsewhere = registrar::autostart_elsewhere(&st, &h.name);
            match hv.start_autostart_domains(h, &elsewhere).await {
                Ok(0) => {}
                Ok(n) => tracing::info!("started {} autostart domain(s) on {}", n, h.name),
                Err(e) => tracing::warn!("checking autostart domains on {}: {:#}", h.name, e),
            }
        }
    }

    // Addresses DNS names are reserved (`[network] reserve_from_dns`): the
    // last good set from disk now, before any allocation; a fresh transfer
    // right after, then every minute.
    if let Some(net) = cfg
        .network
        .as_ref()
        .filter(|n| !n.reserve_from_dns.is_empty())
    {
        let saved = dhcp::dnsres::saved_path(&cfg.state_file);
        dhcp::dnsres::load(&saved);
        tokio::spawn(dhcp::dnsres::run(
            net.reserve_from_dns.clone(),
            net.cidr,
            saved,
            std::time::Duration::from_secs(60),
        ));
    }

    // The storage gate: storage addressing stays off until the kernel has a
    // blackhole route over `storage_cidr` (storage/gate.rs); checked now
    // and every 30 s.
    if let Some(cidr) = cfg.network.as_ref().and_then(|n| n.storage_cidr) {
        tokio::spawn(storage::gate::run(cidr, std::time::Duration::from_secs(30)));
    }

    // Give VMs that predate `[network]` an overlay address; new ones get
    // theirs at creation.
    if let Some(net) = cfg.network.clone() {
        let adopted = store.update(move |s| net.adopt(&mut s.vms)).await?;
        for (id, ip) in adopted {
            info!(vm = %id, %ip, "network: adopted overlay address");
        }
    }

    let token = load_token(&cfg).unwrap_or_else(|e| fatal_config(e));

    // Discovery and election (docs/compute/leader.md). The leader runs the
    // reconciler and answers cluster routes; followers forward to it.
    // No discovery (disabled, or no multicast) means this box decides.
    let hostname = leader::local_hostname();
    // The election prefers the box whose store holds the VMs; keep that
    // number current (the leader's store moves while it leads).
    let vm_count = Arc::new(std::sync::atomic::AtomicUsize::new(
        store.read().await.vms.len(),
    ));
    {
        let (store, vm_count) = (store.clone(), vm_count.clone());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                vm_count.store(
                    store.read().await.vms.len(),
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
        });
    }
    let mesh_view = discovery::mesh::Shared::default();
    tokio::spawn(discovery::mesh::run(
        mesh.clone(),
        mesh_view.clone(),
        cfg.http_client(std::time::Duration::from_secs(5)),
        api_url.clone(),
    ));
    // The front door (frontdoor/mod.rs): keepalived elects the box that
    // holds the LAN address; heartbeats tell every box which one does.
    let door = frontdoor::Shared::new(cfg.mesh_config().box_id, cfg.frontdoor.is_some());
    if let Some(fd) = cfg.frontdoor.clone() {
        let ops: Arc<dyn frontdoor::ops::DoorOps> = Arc::new(frontdoor::ops::RealOps);
        match frontdoor::Manager::new(fd, ops, door.clone(), cfg.state_dir()) {
            Ok(m) => {
                tokio::spawn(m.with_bridge(cfg.mesh_config().bridge()).run());
            }
            Err(e) => fatal_config(e),
        }
    }
    let discovery_cfg = discovery::DiscoveryConfig {
        mesh: mesh_view,
        frontdoor: Some(door.clone()),
        enable_discovery: cfg.enable_discovery,
        multicast_addr: cfg.multicast_addr.clone(),
        api_url: api_url.clone(),
        hostname: hostname.clone(),
        vm_count,
        tokens: token.clone(),
        accept_unsigned: cfg.discovery_accept_unsigned,
        term_file: Some(election::state::term_file(&cfg.state_file)),
        ..Default::default()
    };
    // The engine runs even with discovery off (paused: it leads alone), so
    // `PUT /v1/settings` can switch it on without a restart.
    let (leadership, engine) = match discovery::DiscoveryEngine::new(discovery_cfg) {
        Ok(engine) => {
            let engine = Arc::new(engine);
            info!(node_id = %engine.node_id(), enabled = cfg.enable_discovery, "starting discovery engine");
            let leadership = leader::Leadership::elected(&engine, &hostname, &api_url);
            let run = engine.clone();
            tokio::spawn(async move {
                if let Err(e) = run.run().await {
                    tracing::error!(error = %e, "discovery engine failed");
                }
            });
            (leadership, Some(engine))
        }
        Err(e) => {
            tracing::warn!(error = %e, "discovery engine failed to start; this box is its own leader");
            let term =
                match election::state::standalone_term(election::state::term_file(&cfg.state_file))
                {
                    Ok(t) => t,
                    Err(e) => {
                        tracing::error!("cannot take a term: {e:#}");
                        std::process::exit(1);
                    }
                };
            (
                leader::Leadership::standalone(&hostname, &api_url).with_term(term),
                None,
            )
        }
    };
    let settings = Arc::new(settings::SettingsCtl::new(&cfg, engine));

    // Bytes promised to standalone-volume creates still in flight; the API
    // reserves, the scheduler counts them.
    // Trusts this box's CA and every peer CA in `peer_ca_dir`, so forwarding
    // to the leader over its self-signed bootstrap cert verifies.
    let http = cfg.http_client(std::time::Duration::from_secs(300));

    // The leader drives hosts owned by other boxes through their daemons
    // (agent.rs); an ABE root fill or a migration can take a while.
    let dispatch = Arc::new(agent::Dispatch {
        local: hv.clone(),
        cfg: cfg.clone(),
        http: cfg.http_client(std::time::Duration::from_secs(1800)),
        tokens: token.clone(),
        me: api_url.clone(),
        link: None,
        fence: Some(fence.clone()),
    });
    let _ = images::PULLER.set(images::Puller {
        leadership: leadership.clone(),
        http: cfg.http_client(std::time::Duration::from_secs(1800)),
        tokens: token.clone(),
        dir: cfg.state_dir(),
    });
    let abe_ledger: reconcile::AbeLedger = Arc::default();
    let rec = reconcile::Reconciler {
        store: store.clone(),
        hv: dispatch,
        cfg: cfg.clone(),
        mesh: Some(mesh.clone()),
        leadership: leadership.clone(),
        abe_ledger: abe_ledger.clone(),
        fence: Default::default(),
    };
    tokio::spawn(rec.run());
    tokio::spawn(mesh.clone().run());
    // Every box watches its own NVMe controllers: orphans go, lost and
    // stuck ones are reported (crate::fenced). A pass now, then every
    // nvme_watch_secs; 0 turns it off.
    if cfg.nvme_watch_secs > 0 {
        tokio::spawn(fenced::watch(
            hv.clone(),
            store.clone(),
            cfg.hosts.clone(),
            cfg.nvme_watch(),
        ));
    }

    // Followers: tell the leader about this box's hypervisor and shadow
    // its store (registrar.rs, mirror.rs).
    tokio::spawn(
        registrar::Registrar {
            cfg: cfg.clone(),
            leadership: leadership.clone(),
            http: http.clone(),
            tokens: token.clone(),
            api_url: api_url.clone(),
            libvirt_addr: None,
            link: None,
        }
        .run(),
    );
    tokio::spawn(
        mirror::Mirror {
            cfg: cfg.clone(),
            store: store.clone(),
            leadership: leadership.clone(),
            http: http.clone(),
            tokens: token.clone(),
            link: None,
        }
        .run(),
    );
    if let Some(t) = &token {
        tokio::spawn(
            token::Distributor {
                tokens: t.clone(),
                leadership: leadership.clone(),
                http: http.clone(),
            }
            .run(),
        );
    }

    let dhcp = match (cfg.network.clone(), cfg.dhcp_bridge()) {
        (Some(net), Some(bridge)) => {
            let overlay = mesh.overlay.clone();
            let srv = Arc::new(dhcp::DhcpServer::new(
                net.clone(),
                bridge,
                store.clone(),
                Arc::new(move |b: &str| overlay.mtu_for(b)),
                dhcp::Gate {
                    leader: leadership.flag(),
                    leader_only: net.leader_only,
                },
            ));
            if net.dhcp {
                tokio::spawn(srv.clone().run());
            } else {
                info!("network: dhcp = false, allocating addresses only");
            }
            Some(srv)
        }
        (Some(_), None) => {
            tracing::warn!(
                "[network] set but no bridge known (set network.bridge); allocating addresses only"
            );
            None
        }
        _ => None,
    };

    // Enrolment queue; this box signs only if it holds the CA key.
    let signer =
        bootstrap::api_tls::CaSigner::load(&cfg.ca_file, &cfg.ca_key, cfg.ca_openbao.as_ref())
            .context("loading cluster CA")
            .unwrap_or_else(|e| fatal_config(e));
    if cfg.ca_openbao.is_some() && cfg.ca_key.exists() {
        warn!(ca_key = %cfg.ca_key.display(), "the cluster CA key is in OpenBao but its file is still on this box: once signing works, move the file to the offline backup and delete it here");
    }
    match (&signer, &cfg.ca_url) {
        (Some(s), _) if s.backend() == "openbao" => {
            info!("the cluster CA key is in OpenBao: `xdctl approve` is decided here")
        }
        (Some(_), _) => {
            info!(ca_key = %cfg.ca_key.display(), "this box holds the cluster CA: `xdctl approve` is decided here")
        }
        (None, Some(u)) => info!(ca_url = %u, "enrolment requests are forwarded to the CA box"),
        (None, None) => info!("no cluster CA key and no ca_url: enrolment unavailable on this box"),
    }
    let mesh_cfg = cfg.mesh_config();
    let reserved: Vec<u8> = std::iter::once(mesh_cfg.box_id)
        .chain(mesh_cfg.peers.iter().map(|p| p.box_id))
        .chain(mesh_cfg.clients.iter().map(|c| c.box_id))
        .collect();
    let enroll = Arc::new(
        enroll::Enrollments::load(cfg.state_dir().join("enroll.json"), signer, reserved)
            .unwrap_or_else(|e| fatal_config(e)),
    );

    let fenced_api = fenced::FencedApi {
        guard: hv.guard.clone(),
        store: store.clone(),
        http: cfg.http_client(std::time::Duration::from_secs(10)),
        tokens: token.clone(),
        me_url: api_url.clone(),
    };
    // Sign every abe request as the leader (abe >= 0.14, ABE_LEADER), and
    // name the leader to every abe while this box leads.
    if let (Some(c), Some(k)) = (&cfg.tls_cert, &cfg.tls_key) {
        match abe_sign::Signer::load(
            c,
            k,
            leadership.clone(),
            cfg.http_client(std::time::Duration::from_secs(10)),
            token.clone(),
            std::time::Duration::from_secs(cfg.abe_sign_timeout_secs.max(1)),
        ) {
            Ok(s) => {
                let _ = abe_sign::SIGNER.set(s);
                tokio::spawn(abe_sign::register_loop(
                    store.clone(),
                    leadership.clone(),
                    cfg.http_client(std::time::Duration::from_secs(10)),
                ));
            }
            Err(e) => tracing::warn!(
                "abe requests go unsigned (an abe with ABE_LEADER=require will refuse them): {e:#}"
            ),
        }
    }
    let app = api::router(api::App {
        store,
        cfg: cfg.clone(),
        token,
        mesh,
        dhcp,
        abe: abe::Client::with_http(cfg.http_client(abe::TIMEOUT)),
        leadership,
        http,
        enroll,
        volume_names: Arc::default(),
        abe_ledger,
        agent: Some(agent::AgentApi {
            hv,
            cfg: cfg.clone(),
            fence: Some(fence),
        }),
        settings: Some(settings),
        client_config: Some(Arc::new(client_config::ClientConfigCtl::new(&cfg))),
        fenced: Some(fenced_api),
        frontdoor: Some(door.clone()),
    });
    serve(&cfg, listen, app).await
}

/// A file on disk is wrong (config, state, token): restarting cannot fix
/// it, so say so and exit with EX_CONFIG, which the unit lists in
/// `RestartPreventExitStatus`. The failure then sits in `systemctl status`
/// instead of cycling through bootstrap every few seconds.
fn fatal_config(e: anyhow::Error) -> ! {
    tracing::error!(
        error = format!("{e:#}"),
        "cannot start; fix the file and `systemctl restart xdebbied` (not retrying)"
    );
    std::process::exit(78)
}

fn load_token(cfg: &config::Config) -> anyhow::Result<Option<Arc<token::Tokens>>> {
    Ok(match &cfg.token_file {
        Some(p) => {
            let read = |f: &Option<std::path::PathBuf>| -> anyhow::Result<Option<String>> {
                Ok(match f {
                    Some(f) => Some(
                        std::fs::read_to_string(f)
                            .with_context(|| format!("reading {}", f.display()))?
                            .trim()
                            .to_owned(),
                    ),
                    None => None,
                })
            };
            Some(Arc::new(
                token::Tokens::load(p)?
                    .with_settings_token(read(&cfg.settings_token_file)?)
                    .with_enroll_token(read(&cfg.enroll_token_file)?)
                    .with_boxes_token(read(&cfg.boxes_token_file)?)
                    .with_schedule_token(read(&cfg.schedule_token_file)?)
                    .with_volumes_token(read(&cfg.volumes_token_file)?)
                    .with_dns_token(read(&cfg.dns_token_file)?),
            ))
        }
        None => {
            tracing::warn!("no token_file configured: API is unauthenticated");
            None
        }
    })
}

/// Serve `app` on `listen`, HTTPS if a cert/key pair is configured. Over
/// HTTPS, client certificates signed by the cluster CA are recognised.
async fn serve(
    cfg: &config::Config,
    listen: std::net::SocketAddr,
    app: axum::Router,
) -> anyhow::Result<()> {
    match (&cfg.tls_cert, &cfg.tls_key) {
        (Some(c), Some(k)) => {
            let roots = tls::client_roots(&cfg.ca_file, &cfg.peer_ca_dir);
            let sc = tls::server_config(c, k, roots).context("loading TLS certificate/key")?;
            let h = axum_server::Handle::new();
            let h2 = h.clone();
            tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                h2.graceful_shutdown(Some(std::time::Duration::from_secs(10)));
            });
            info!(%listen, "xdebbied serving https (client certificates accepted)");
            axum_server::bind(listen)
                .acceptor(tls::PeerCertAcceptor::new(sc))
                .handle(h)
                .serve(app.into_make_service())
                .await?;
        }
        (None, None) => {
            if !listen.ip().is_loopback() {
                tracing::warn!(
                    "serving plain HTTP on a non-loopback address; set tls_cert/tls_key"
                );
            }
            let l = tokio::net::TcpListener::bind(listen).await?;
            info!(%listen, "xdebbied serving http");
            axum::serve(l, app)
                .with_graceful_shutdown(async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await?;
        }
        _ => anyhow::bail!("set both tls_cert and tls_key, or neither"),
    }
    Ok(())
}
