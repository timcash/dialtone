//! The running node as actors: one task per job, joined by channels and stopped by one
//! cancellation token.
//!
//! - **Mesh** owns the gossip subscriptions: beats on the beats topic, inventories on the
//!   events topic (see `Message`), and a few neighbors per topic. It sends nothing outside
//!   gossip: a node learns the mesh from beats, and fetches only what someone asks for.
//! - **Stats** samples the host every second and keeps the rolling summary.
//! - **Supervisor** reconciles processes every second and tells Mesh when they change.
//! - **Devices** lists the cameras, microphones, keyboards and other devices connected to
//!   the node every minute and tells Mesh when they change.
//! - **Paths** reads QUIC's Rtt estimate and selected path (direct or relay) from each
//!   gossip neighbor's open connection, without sending anything.
//! - **Allowlist** reloads the allowlist when `config.json` changes.
//! - **Deploy** pulls, verifies and starts the programs allowlisted peers announce to this
//!   node (`Deploy` messages), and removes copies their origin no longer announces.
//! - **Probe** checks the gossip mesh every 30s, and runs full probes (store, pulls,
//!   programs) on request (see `probe.rs`).
//! - **Watchdog** (a thread, not a task, so it runs when the tasks cannot) restarts a node
//!   whose Mesh stopped beating or whose gossip stopped delivering (`mesh::stuck_reason`).
//!
//! The API runs on its own threads and reaches Mesh through `MeshControlCommand`.
//! Actors share the node's state (`NodeState`) for reads and writes the HUD shows.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dialtone::api::NodeState;
use dialtone::blob::Blobs;
use dialtone::fetch;
use dialtone::mesh::{
    beat_fresh_secs, beat_interval_for, build_mesh_rtt_matrix, cached_local_public_ip_geo,
    default_seeds, events_topic_id, is_valid_node_name, merge_beat, merge_inventory, mesh_offer,
    monotonic_now_ms, node_capabilities_for, node_role_for, normalize_channel_name, now_unix,
    observe_peer_remote_addrs, open_message, prune_stale_peers, refresh_seeds, save_mesh_config,
    seal_message, try_load_mesh_config, Beat, ChannelKeys, Deploy, Inventory, LiveAllowlist,
    MeshControlCommand, Message, NeighborLink, NodeDetails, PeerScores, ReplayGuard, Seed,
    SeedList, BEAT_INTERVAL_SECS, DEFAULT_PEER_TTL_SECS, SUMMARY_INTERVAL_SECS,
};
use dialtone::node::{
    advertised_endpoint_addr, build_diagnostics, detect_non_tailnet_ipv4, is_private_lan_ipv4,
    lan_only_endpoint_addr, same_lan_subnet, GossipConnections, IrohRelayPolicy,
    IrohTransportConfig,
};
use dialtone::probe::{ProbeRequest, PULL_SAMPLE};
use dialtone::service::ProcessSpec;
use dialtone::stats::{sample_stats, StatsSummary, StatsWindow};
use dialtone::update;
use dialtone::wire::{neighbor_prefix, MAX_NEIGHBORS};
use futures_lite::StreamExt;
use iroh::address_lookup::memory::MemoryLookup;
use iroh::{EndpointAddr, EndpointId};
use iroh_gossip::{
    Error as GossipError, Event as GossipEvent, Gossip, GossipReceiver, GossipSender, GossipTopic,
    TopicId,
};
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::self_beat;

/// Handles every actor shares. Cheap to clone.
#[derive(Clone)]
pub(crate) struct Ctx {
    pub node_id: String,
    pub endpoint: iroh::Endpoint,
    pub memory_lookup: MemoryLookup,
    pub transport: IrohTransportConfig,
    pub key_path: PathBuf,
    pub config_path: PathBuf,
    pub blobs: Blobs,
    pub allowlist: LiveAllowlist,
    /// NodeIds this node has had a valid message from: on an open channel (empty allowlist)
    /// the handshake hook admits only them to fetch, blobs and link.
    pub members: LiveAllowlist,
    /// NodeIds revoked by the active signed channel manifest; rejected fail-closed at QUIC & gossip.
    pub revoked: LiveAllowlist,
    /// Channel-scoped blobs protocol handle, used to sever pooled connections on channel switch.
    pub blobs_proto: dialtone::blob::ChannelBlobsProtocol,
    pub state: Option<Arc<Mutex<NodeState>>>,
    pub net: Arc<dialtone::mesh::NetCounters>,
    /// The open gossip connections, read by the Paths actor.
    pub gossip_conns: GossipConnections,
    /// Peer scores (GossipSub-style).
    pub scores: Arc<Mutex<PeerScores>>,
    pub cancel: CancellationToken,
}

impl Ctx {
    /// Run `f` on the peer scores.
    fn scores<R>(&self, f: impl FnOnce(&mut PeerScores) -> R) -> Option<R> {
        Some(f(&mut *self.scores.lock().ok()?))
    }

    /// Run `f` on the node state, if this node has one (the `node` action does not).
    fn with_state<R>(&self, f: impl FnOnce(&mut NodeState) -> R) -> Option<R> {
        let mut st = self.state.as_ref()?.lock().ok()?;
        Some(f(&mut st))
    }
}

/// Sent to Mesh when this node's inventory (processes, services) changed.
pub(crate) struct InventoryChanged;

/// Everything Mesh needs at start; the rest it builds itself.
pub(crate) struct MeshStart {
    pub node: String,
    pub node_key: iroh::SecretKey,
    pub gossip: Gossip,
    pub sender: GossipSender,
    pub receiver: GossipReceiver,
    pub keys: Option<ChannelKeys>,
    pub channel: String,
    pub topic_id: TopicId,
    pub seed_ids: Vec<EndpointId>,
    pub known_peer_addrs: HashMap<EndpointId, EndpointAddr>,
    pub control_rx: mpsc::UnboundedReceiver<MeshControlCommand>,
    /// Optional local mDNS LAN discovery service for zero-internet peer discovery.
    pub mdns: Option<MdnsAddressLookup>,
    /// Where this node updates itself, when it does (`dialtone::update`).
    pub update: Option<update::Paths>,
}

/// Start every actor. The returned handles finish after `ctx.cancel` is cancelled.
pub(crate) fn spawn_all(ctx: Ctx, mut start: MeshStart) -> Vec<JoinHandle<()>> {
    let (update_tx, update_rx) = mpsc::unbounded_channel();
    let update_paths = start.update.take();
    let mdns = start.mdns.take();
    let (rtt_tx, rtt_rx) = watch::channel(BTreeMap::new());
    let (direct_tx, direct_rx) = watch::channel(HashMap::new());
    let (mdns_tx, mdns_rx) = mpsc::unbounded_channel();
    let (summary_tx, summary_rx) = watch::channel(None);
    let (inventory_tx, inventory_rx) = mpsc::unbounded_channel();
    let (deploy_tx, deploy_rx) = mpsc::unbounded_channel();
    let (probe_tx, probe_rx) = mpsc::unbounded_channel();
    let (channel_log_tx, channel_log_rx) = mpsc::unbounded_channel();
    let (channel_kv_tx, channel_kv_rx) = mpsc::unbounded_channel();
    let (channel_kv_sync_tx, channel_kv_sync_rx) = mpsc::unbounded_channel();
    let (manifest_tx, manifest_rx) = mpsc::unbounded_channel();
    let manifest_sync_tx = manifest_tx.clone();
    ctx.with_state(|st| {
        st.probe_tx = Some(probe_tx);
        st.channel_log_tx = Some(channel_log_tx.clone());
        st.channel_kv_tx = Some(channel_kv_tx);
        st.channel_kv_sync_tx = Some(channel_kv_sync_tx);
        st.manifest_tx = Some(manifest_tx);
        if let Some(ref guard) = st.policy_guard {
            guard.set_channel_log_tx(Some(channel_log_tx));
        }
        st.runtime = Some(tokio::runtime::Handle::current());
    });
    let mesh = Mesh::new(
        ctx.clone(),
        start,
        rtt_rx.clone(),
        direct_rx,
        mdns_rx,
        summary_rx,
        inventory_rx,
        deploy_tx,
        update_tx,
        channel_log_rx,
        channel_kv_rx,
        channel_kv_sync_rx,
        manifest_rx,
    );
    let mut actors = vec![
        tokio::spawn(mesh.run()),
        tokio::spawn(stats_actor(ctx.clone(), rtt_rx, summary_tx)),
        tokio::spawn(supervisor_actor(ctx.clone(), inventory_tx.clone())),
        tokio::spawn(devices_actor(ctx.clone())),
        tokio::spawn(paths_actor(ctx.clone(), rtt_tx, direct_tx)),
        tokio::spawn(allowlist_actor(ctx.clone())),
        tokio::spawn(probe_actor(ctx.clone(), probe_rx)),
        tokio::spawn(deploy_actor(ctx.clone(), deploy_rx)),
    ];
    if let Some(mdns) = mdns {
        actors.push(tokio::spawn(mdns_actor(mdns, mdns_tx, ctx.cancel.clone())));
    }
    let has_explicit_manifest_hub = std::env::var("DIALTONE_MANIFEST_HUB_URL")
        .ok()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let manifest_sync_disabled = std::env::var("DIALTONE_MANIFEST_SYNC")
        .ok()
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "off"
            )
        })
        .unwrap_or(false);
    if !manifest_sync_disabled && (update_paths.is_some() || has_explicit_manifest_hub) {
        actors.push(tokio::spawn(manifest_sync_actor(
            ctx.clone(),
            manifest_sync_tx,
        )));
    }
    if let Some(paths) = update_paths {
        actors.push(tokio::spawn(update_actor(ctx, paths, update_rx)));
    }
    actors
}

/// Forward local LAN peers discovered via mDNS into Mesh so same-LAN nodes find and
/// reconnect to each other even when the internet is completely down.
async fn mdns_actor(
    mdns: MdnsAddressLookup,
    tx: mpsc::UnboundedSender<EndpointAddr>,
    cancel: CancellationToken,
) {
    let mut events = mdns.subscribe().await;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            event = events.next() => match event {
                Some(DiscoveryEvent::Discovered { endpoint_info, .. }) => {
                    let addr = EndpointAddr::from(endpoint_info);
                    if tx.send(addr).is_err() {
                        break;
                    }
                }
                Some(DiscoveryEvent::Expired { .. }) | Some(_) => {}
                None => break,
            },
        }
    }
}

/// Periodically poll the cloud control plane (default `https://dialtone.earth`) for newer
/// dual-root signed channel manifests (`seq > local.seq`) and gossip accepted updates over Iroh
/// so LAN / offline peers converge automatically.
async fn manifest_sync_actor(
    ctx: Ctx,
    manifest_tx: mpsc::UnboundedSender<dialtone::channel_manifest::ChannelManifest>,
) {
    let hub_url = std::env::var("DIALTONE_MANIFEST_HUB_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://dialtone.earth".to_string());
    let poll_secs = std::env::var("DIALTONE_MANIFEST_SYNC_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&s| s >= 5)
        .unwrap_or(60);
    let mut tick = every(Duration::from_secs(poll_secs));
    // First quick sync 10s after boot so restarted peers pick up cloud-signed policy fast.
    let first_delay = Duration::from_secs(poll_secs.min(10));
    tokio::select! {
        _ = ctx.cancel.cancelled() => return,
        _ = tokio::time::sleep(first_delay) => {}
    }
    loop {
        let state_dir = ctx
            .config_path
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(dialtone::mesh::default_state_dir);
        let (active_cid, channel_name) = ctx
            .with_state(|st| {
                let cid = st.active_channel_id();
                let name = cid
                    .as_deref()
                    .and_then(|c| {
                        dialtone::channel_manifest::load_channel_local_meta(&state_dir, c)
                    })
                    .map(|m| m.name)
                    .unwrap_or_default();
                (cid, name)
            })
            .unwrap_or((None, String::new()));
        if let Some(cid) = active_cid {
            let ch_name = if channel_name.is_empty() {
                dialtone::mesh::try_load_mesh_config(&ctx.config_path)
                    .map(|c| c.channel)
                    .unwrap_or_else(|_| cid.clone())
            } else {
                channel_name
            };
            match dialtone::channel_manifest::fetch_manifest_from_hub(
                &hub_url, &ch_name, &cid, None,
            )
            .await
            {
                Ok(Some(incoming)) => {
                    let local_seq =
                        dialtone::channel_manifest::load_channel_manifest(&state_dir, &cid)
                            .ok()
                            .flatten()
                            .map(|m| m.seq)
                            .unwrap_or(0);
                    if incoming.seq > local_seq {
                        match dialtone::channel_manifest::apply_incoming_manifest(
                            &state_dir, &cid, &incoming,
                        ) {
                            Ok(true) => {
                                let signer = incoming.effective_signer();
                                dialtone::dt_info!(
                                    "[manifest-sync] pulled & applied manifest for '{}' seq={} from {} (signed_by={})",
                                    cid,
                                    incoming.seq,
                                    hub_url,
                                    &signer[..signer.len().min(12)]
                                );
                                ctx.revoked.replace(&incoming.revoked_nodes);
                                ctx.with_state(|st| {
                                    st.live_revoked.replace(&incoming.revoked_nodes);
                                    st.reconcile_managed_plugins();
                                });
                                let _ = manifest_tx.send(incoming);
                            }
                            Ok(false) => {}
                            Err(reason) => {
                                dialtone::dt_warn!(
                                    "[manifest-sync] rejected manifest from {}: {reason}",
                                    hub_url
                                );
                            }
                        }
                    }
                }
                Ok(None) => {}
                Err(_) => {}
            }
        }
        tokio::select! {
            _ = ctx.cancel.cancelled() => return,
            _ = tick.tick() => {}
        }
    }
}

fn every(period: Duration) -> tokio::time::Interval {
    let mut tick = tokio::time::interval(period);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick
}

// ---------------------------------------------------------------------------------------
// Stats
// ---------------------------------------------------------------------------------------

/// Sample the host every second, keep the rolling summary and publish it for Mesh.
async fn stats_actor(
    ctx: Ctx,
    rtt_rx: watch::Receiver<BTreeMap<String, f64>>,
    summary_tx: watch::Sender<Option<StatsSummary>>,
) {
    let mut window = StatsWindow::new(SUMMARY_INTERVAL_SECS);
    let mut tick = every(Duration::from_secs(1));
    let mut counter = 0u64;
    loop {
        tokio::select! {
            _ = ctx.cancel.cancelled() => break,
            _ = tick.tick() => {}
        }
        counter += 1;
        let (node, bound_ip) = ctx
            .with_state(|st| {
                (
                    st.node.clone(),
                    st.iroh_runtime.bound_non_tailnet_ipv4.clone(),
                )
            })
            .unwrap_or_default();
        let stats = sample_stats(&node, bound_ip.as_deref(), counter);
        let restarts = ctx
            .with_state(|st| st.processes.iter().map(|p| p.restart_count).sum())
            .unwrap_or(0);
        let rtt = rtt_rx.borrow().clone();
        let now = now_unix();
        window.record_sample(now, &stats, &rtt, restarts);
        let summary = window.summarize(now);
        summary_tx.send_replace(Some(summary.clone()));

        ctx.with_state(|st| {
            st.stats = stats.clone();
            let by_name: BTreeMap<String, f64> = rtt
                .iter()
                .filter_map(|(id, ms)| {
                    let peer = st.nodes.iter().find(|n| &n.node_id == id)?;
                    Some((peer.node.clone(), *ms))
                })
                .collect();
            if let Some(me) = st.self_entry_mut() {
                me.stats = stats;
                me.peer_rtt_ms = by_name;
                me.summary_stats = Some(summary);
                if let Some(geo) = cached_local_public_ip_geo() {
                    me.geo_location = Some(geo);
                }
            }
            let matrix = build_mesh_rtt_matrix(&st.nodes);
            st.mesh_rtt_ms = matrix;
            st.refresh_live_alerts();
        });
    }
}

// ---------------------------------------------------------------------------------------
// Supervisor
// ---------------------------------------------------------------------------------------

/// Reconcile processes every second; report spawns, stops and restarts to Mesh so peers
/// see them within about a second.
async fn supervisor_actor(ctx: Ctx, inventory_tx: mpsc::UnboundedSender<InventoryChanged>) {
    let mut tick = every(Duration::from_secs(1));
    let mut last: Option<Vec<ProcessSpec>> = None;
    loop {
        tokio::select! {
            _ = ctx.cancel.cancelled() => break,
            _ = tick.tick() => {}
        }
        let changed = ctx.with_state(|st| {
            st.reconcile_processes();
            if last.as_ref() == Some(&st.processes) {
                return None;
            }
            last = Some(st.processes.clone());
            let (processes, services) = (st.processes.clone(), st.service_endpoints.clone());
            if let Some(me) = st.self_entry_mut() {
                me.processes = processes;
                me.service_endpoints = services;
            }
            Some(())
        });
        if let Some(Some(())) = changed {
            let _ = inventory_tx.send(InventoryChanged);
        }
    }
}

// ---------------------------------------------------------------------------------------
// Devices
// ---------------------------------------------------------------------------------------

/// How often the devices connected to the node are listed again.
const DEVICES_INTERVAL: Duration = Duration::from_secs(60);

/// List this node's devices now and every minute. They stay on the node: peers fetch them
/// with its details when their HUD focuses it (`GET /api/details`).
async fn devices_actor(ctx: Ctx) {
    let mut tick = every(DEVICES_INTERVAL);
    loop {
        tokio::select! {
            _ = ctx.cancel.cancelled() => break,
            _ = tick.tick() => {}
        }
        let listed = tokio::task::spawn_blocking(dialtone::devices::list_devices).await;
        let devices = match listed {
            Ok(Ok(devices)) => devices,
            Ok(Err(err)) => {
                dialtone::dt_warn!("[devices] could not list devices: {err}");
                continue;
            }
            Err(_) => continue,
        };
        ctx.with_state(|st| {
            st.devices = devices.clone();
            if let Some(me) = st.self_entry_mut() {
                me.devices = devices;
            }
        });
    }
}

// ---------------------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------------------

/// How often Paths reads the gossip neighbors' connections.
const PATHS_INTERVAL: Duration = Duration::from_secs(5);
/// Rolling window of recent direct-path QUIC RTT samples (15s) used to filter single-beat
/// Wi-Fi DTIM power-save wakeup spikes while tracking sustained latency changes promptly.
const DIRECT_RTT_WINDOW: usize = 3;

/// Every `PATHS_INTERVAL`, read QUIC's Rtt estimate and selected path to each gossip
/// neighbor from the connection iroh-gossip already has open (`GossipConnections`), and how
/// iroh reaches it (direct IP, relay, tailnet). Nothing is sent: QUIC measures the Rtt from
/// the acknowledgements of the gossip itself. The Rtts, by NodeId, go into this node's beats.
const ROUTE_RTT_HISTORY_MAX: usize = 32;

async fn paths_actor(
    ctx: Ctx,
    rtt_tx: watch::Sender<BTreeMap<String, f64>>,
    direct_tx: watch::Sender<HashMap<EndpointId, bool>>,
) {
    let mut tick = every(PATHS_INTERVAL);
    let mut direct_window: HashMap<EndpointId, VecDeque<f64>> = HashMap::new();
    let mut rtt_history: HashMap<EndpointId, VecDeque<f64>> = HashMap::new();
    loop {
        tokio::select! {
            _ = ctx.cancel.cancelled() => break,
            _ = tick.tick() => {}
        }
        ctx.gossip_conns.prune();
        let neighbors: Vec<EndpointId> = ctx
            .with_state(|st| {
                st.gossip_neighbors
                    .iter()
                    .filter_map(|id| id.parse().ok())
                    .collect()
            })
            .unwrap_or_default();
        let neighbor_set: HashSet<EndpointId> = neighbors.iter().copied().collect();
        direct_window.retain(|id, _| neighbor_set.contains(id));
        rtt_history.retain(|id, _| neighbor_set.contains(id));

        let mut rtt = BTreeMap::new();
        let mut direct_map = HashMap::new();
        for pid in &neighbors {
            let mut route_sample: Option<(bool, f64, f64, f64, u32)> = None;
            if let Some(path) = ctx.gossip_conns.path(pid) {
                direct_map.insert(*pid, path.direct);
                if path.rtt_ms > 0.0 {
                    let reported = if path.direct {
                        let samples = direct_window.entry(*pid).or_default();
                        samples.push_back(path.rtt_ms);
                        while samples.len() > DIRECT_RTT_WINDOW {
                            samples.pop_front();
                        }
                        samples.iter().copied().fold(f64::INFINITY, f64::min)
                    } else {
                        direct_window.remove(pid);
                        path.rtt_ms
                    };
                    rtt.insert(pid.to_string(), reported);

                    let hist = rtt_history.entry(*pid).or_default();
                    hist.push_back(reported);
                    while hist.len() > ROUTE_RTT_HISTORY_MAX {
                        hist.pop_front();
                    }
                    let slice: Vec<f64> = hist.iter().copied().collect();
                    let p50 = dialtone::mesh::percentile_ms(&slice, 0.50);
                    let p95 = dialtone::mesh::percentile_ms(&slice, 0.95);
                    let last = (reported * 10.0).round() / 10.0;
                    route_sample = Some((path.direct, last, p50, p95, slice.len() as u32));
                }
            }
            let observed = tokio::time::timeout(
                Duration::from_millis(350),
                observe_peer_remote_addrs(&ctx.endpoint, &pid.to_string()),
            )
            .await;
            let id = pid.to_string();
            let observed_ok = observed.ok();
            if observed_ok.is_some() || route_sample.is_some() {
                ctx.with_state(|st| {
                    if let Some(peer) = st.nodes.iter_mut().find(|n| n.node_id == id) {
                        if let Some((addrs, tailnet)) = observed_ok {
                            if !addrs.is_empty() {
                                peer.observed_remote_addrs = addrs;
                                peer.tailnet_used = tailnet;
                            }
                        }
                        if let Some((is_direct, last, p50, p95, count)) = route_sample {
                            let relay_url = peer
                                .iroh_transport
                                .advertised_relay_urls
                                .first()
                                .cloned()
                                .or_else(|| {
                                    peer.observed_remote_addrs
                                        .iter()
                                        .find_map(|a| a.strip_prefix("relay:"))
                                        .map(str::to_string)
                                });
                            let relay_region = relay_url
                                .as_deref()
                                .and_then(dialtone::mesh::relay_region_from_url);
                            peer.route_metrics = Some(dialtone::mesh::PeerRouteMetrics {
                                route: if is_direct {
                                    "direct".to_string()
                                } else {
                                    "relay".to_string()
                                },
                                relay_url,
                                relay_region,
                                last_rtt_ms: last,
                                p50_rtt_ms: p50,
                                p95_rtt_ms: p95,
                                sample_count: count,
                            });
                        }
                    }
                });
            }
        }
        let direct_count = direct_map.values().filter(|&&d| d).count() as u64;
        dialtone::update::DIRECT_NEIGHBORS
            .store(direct_count, std::sync::atomic::Ordering::Relaxed);
        rtt_tx.send_replace(rtt);
        direct_tx.send_replace(direct_map);
    }
}

// ---------------------------------------------------------------------------------------
// Allowlist
// ---------------------------------------------------------------------------------------

/// Reload the allowlist when `config.json` changes. A bad file is reported and the last
/// good allowlist stays in force.
async fn allowlist_actor(ctx: Ctx) {
    let mtime = || {
        std::fs::metadata(&ctx.config_path)
            .and_then(|m| m.modified())
            .ok()
    };
    let mut seen = mtime();
    let mut tick = every(Duration::from_secs(BEAT_INTERVAL_SECS));
    loop {
        tokio::select! {
            _ = ctx.cancel.cancelled() => break,
            _ = tick.tick() => {}
        }
        let now = mtime();
        if now == seen {
            continue;
        }
        seen = now;
        match try_load_mesh_config(&ctx.config_path) {
            Ok(disk) => {
                ctx.allowlist.replace(&disk.allowlist);
                ctx.with_state(|st| st.mesh_config.allowlist = disk.allowlist);
                dialtone::dt_info!(
                    "[allowlist] reloaded {} NodeId(s) from {}",
                    ctx.allowlist.len(),
                    ctx.config_path.display()
                );
            }
            Err(err) => dialtone::dt_warn!(
                "[allowlist] NOT reloaded, keeping the current {} NodeId(s): {err}",
                ctx.allowlist.len()
            ),
        }
    }
}

// ---------------------------------------------------------------------------------------
// Probe
// ---------------------------------------------------------------------------------------

/// Wait for the mesh to form, then check it every `PROBE_INTERVAL_SECS`; run a probe
/// whenever one is requested (`POST /api/probe`), full or gossip-only.
async fn probe_actor(ctx: Ctx, mut requests: mpsc::UnboundedReceiver<ProbeRequest>) {
    let Some(state) = ctx.state.clone() else {
        return;
    };
    let period = Duration::from_secs(dialtone::probe::PROBE_INTERVAL_SECS);
    let mut tick = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(10),
        period,
    );
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let (all, reply) = tokio::select! {
            _ = ctx.cancel.cancelled() => break,
            _ = tick.tick() => (false, None),
            Some(req) = requests.recv() => (req.all, Some(req.reply)),
        };
        let tickets = if all {
            sample_probe_blobs(&ctx).await
        } else {
            HashMap::new()
        };
        let state = state.clone();
        let result = tokio::task::spawn_blocking(move || {
            dialtone::probe::run_probe_now(&state, all, tickets)
        })
        .await
        .unwrap_or_else(|_| Err("probe run panicked".to_string()));
        match &result {
            Ok(report) => dialtone::dt_info!(
                "[probe] #{} {}/{} ok{}",
                report.cycle,
                report.passed_count,
                report.total_count,
                report
                    .checks
                    .iter()
                    .filter(|c| !c.ok)
                    .map(|c| format!("; {} failed: {}", c.code, c.detail))
                    .collect::<String>()
            ),
            Err(err) => dialtone::dt_error!("[probe] could not run: {err}"),
        }
        if let Some(reply) = reply {
            let _ = reply.send(result);
        }
    }
}

// ---------------------------------------------------------------------------------------
// Watchdog
// ---------------------------------------------------------------------------------------

/// How often the watchdog looks; a gap well over this means the process was paused.
const WATCHDOG_EVERY: Duration = Duration::from_secs(10);
/// How long a restart may take before the watchdog ends the process itself.
const WATCHDOG_EXIT_AFTER: Duration = Duration::from_secs(30);

/// Watch Mesh from a plain thread: when the node is stuck (`stuck_reason`), restart it, the
/// cure that worked by hand in dialtone#26. `restarts` says whether something starts the node
/// again when it exits (a service, or `supervisor::keep_running`); without one it only logs.
/// A restart that does not finish within `WATCHDOG_EXIT_AFTER` (the tasks are stuck too)
/// ends the process with `EXIT_RESTART`; trees it leaves are reaped at the next start.
pub(crate) fn spawn_watchdog(net: Arc<dialtone::mesh::NetCounters>, restarts: bool) {
    let spawned = std::thread::Builder::new()
        .name("dialtone-watchdog".into())
        .spawn(move || {
            let mut awake_since = monotonic_now_ms();
            let mut last_look = awake_since;
            let mut warned_at = 0;
            loop {
                std::thread::sleep(WATCHDOG_EVERY);
                let now = monotonic_now_ms();
                // Paused (a frozen container, a stopped process): start watching afresh.
                if now.saturating_sub(last_look) > 3 * WATCHDOG_EVERY.as_millis() as u64 {
                    awake_since = now;
                }
                last_look = now;
                let interval = update::BEAT_INTERVAL_SECS
                    .load(std::sync::atomic::Ordering::Relaxed)
                    .max(BEAT_INTERVAL_SECS);
                let Some(reason) = dialtone::mesh::stuck_reason(&net, now, awake_since, interval)
                else {
                    continue;
                };
                if !restarts {
                    if warned_at == 0 || now.saturating_sub(warned_at) >= 600_000 {
                        dialtone::dt_warn!(
                            "[watchdog] {reason}; restart this node (nothing restarts it here)"
                        );
                        warned_at = now;
                    }
                    continue;
                }
                dialtone::dt_warn!("[watchdog] {reason}; restarting the node");
                update::request_restart();
                std::thread::sleep(WATCHDOG_EXIT_AFTER);
                dialtone::dt_error!(
                    "[watchdog] the node did not stop within {WATCHDOG_EXIT_AFTER:?}; exiting"
                );
                std::process::exit(update::EXIT_RESTART);
            }
        });
    if let Err(e) = spawned {
        dialtone::dt_error!("[watchdog] could not start: {e}");
    }
}

/// For a full probe: ask up to `PULL_SAMPLE` live peers, chosen at random, to write a
/// fresh blob, and collect the tickets (or why there is none) by NodeId.
async fn sample_probe_blobs(ctx: &Ctx) -> HashMap<String, Result<String, String>> {
    let now = now_unix();
    let mut peers: Vec<String> = ctx
        .with_state(|st| {
            st.nodes
                .iter()
                .filter(|n| {
                    n.node_id != ctx.node_id
                        && now.saturating_sub(n.updated_at_unix) <= beat_fresh_secs(n)
                })
                .map(|n| n.node_id.clone())
                .collect()
        })
        .unwrap_or_default();
    ctx.scores(|s| {
        peers.retain(|id| {
            id.parse()
                .map(|pid| !s.avoid_fetching(&pid))
                .unwrap_or(false)
        })
    });
    shuffle(&mut peers);
    peers.truncate(PULL_SAMPLE);
    let asks: Vec<_> = peers
        .into_iter()
        .map(|id| {
            let ctx = ctx.clone();
            tokio::spawn(async move {
                let result = match id.parse::<EndpointId>() {
                    Ok(peer) => {
                        let result =
                            fetch::probe_blob(&ctx.endpoint, peer, Duration::from_secs(15)).await;
                        ctx.scores(|s| s.fetched(peer, result.as_ref().err().map(String::as_str)));
                        result
                    }
                    Err(_) => Err("invalid NodeId".to_string()),
                };
                (id, result)
            })
        })
        .collect();
    let mut tickets = HashMap::new();
    for ask in asks {
        if let Ok((id, result)) = ask.await {
            tickets.insert(id, result);
        }
    }
    tickets
}

// ---------------------------------------------------------------------------------------
// Deploy
// ---------------------------------------------------------------------------------------

/// An origin re-announces each program it deploys this often, for nodes that missed it.
const REANNOUNCE_EVERY: Duration = Duration::from_secs(600);
/// A copy whose origin is in the mesh but has not announced it for this long is removed.
const DEPLOY_EXPIRY_SECS: u64 = 3 * REANNOUNCE_EVERY.as_secs();
/// A program whose pull failed is tried again no sooner than this.
const DEPLOY_RETRY_SECS: u64 = 120;
/// Peers that already run a program, asked for its blob before its origin.
const DEPLOY_PEER_PROVIDERS: usize = 3;

/// Run what allowlisted peers announce to this node: pull each program (from a peer that
/// already runs it when there is one, else from its origin), verify its SHA-256, stage it and
/// start it, after a random delay of up to one beat interval so a large mesh does not pull
/// at once. A copy follows its origin: it is removed when the origin announces it removed or
/// no longer targets this node, or stops announcing it while still in the mesh.
async fn deploy_actor(ctx: Ctx, mut deploys: mpsc::UnboundedReceiver<Deploy>) {
    // (origin NodeId, program name) -> when the origin last announced it to this node.
    let mut heard: HashMap<(String, String), u64> = HashMap::new();
    // (origin NodeId, program name, digest) -> when this node last tried to pull it.
    let mut attempted: HashMap<(String, String, String), u64> = HashMap::new();
    let mut tick = every(Duration::from_secs(60));
    loop {
        let deploy = tokio::select! {
            _ = ctx.cancel.cancelled() => break,
            _ = tick.tick() => {
                expire_copies(&ctx, &mut heard);
                continue;
            }
            deploy = deploys.recv() => match deploy {
                Some(deploy) => deploy,
                None => break,
            },
        };
        let (origin, name) = (deploy.node_id.clone(), deploy.process.name.clone());
        if !deploy.targets(&ctx.node_id) {
            heard.remove(&(origin.clone(), name.clone()));
            remove_copy(&ctx, &origin, &name, &deploy.node);
            continue;
        }
        let now = now_unix();
        heard.insert((origin.clone(), name.clone()), now);
        let Some((running, store, providers, delay)) = ctx.with_state(|st| {
            let running = st.processes.iter().any(|p| {
                p.name == name
                    && p.digest == deploy.process.digest
                    && p.deployed_from.as_deref() == Some(origin.as_str())
            });
            (
                running,
                st.store.clone(),
                peer_providers(st, &ctx.node_id, &origin, &deploy.process.digest),
                st.nodes
                    .iter()
                    .find(|n| n.node_id == ctx.node_id)
                    .map(|me| me.beat_interval_secs)
                    .unwrap_or(BEAT_INTERVAL_SECS),
            )
        }) else {
            continue;
        };
        let Some(store) = store else { continue };
        let key = (origin.clone(), name.clone(), deploy.process.digest.clone());
        if running
            || attempted
                .get(&key)
                .is_some_and(|at| now.saturating_sub(*at) < DEPLOY_RETRY_SECS)
        {
            continue;
        }
        attempted.insert(key, now);
        let state = ctx.state.clone();
        let delay = Duration::from_millis(random_below(delay * 1000));
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = tokio::task::spawn_blocking(move || {
                install_copy(state, store, deploy, providers);
            })
            .await;
        });
    }
}

/// Up to `DEPLOY_PEER_PROVIDERS` peers, other than the origin, whose inventory says they run
/// the program with `digest`: gossip neighbors first, the rest at random.
fn peer_providers(st: &NodeState, own: &str, origin: &str, digest: &str) -> Vec<EndpointId> {
    let mut holders: Vec<&Beat> = st
        .nodes
        .iter()
        .filter(|n| n.node_id != own && n.node_id != origin)
        .filter(|n| n.processes.iter().any(|p| p.digest == digest))
        .collect();
    shuffle(&mut holders);
    holders.sort_by_key(|n| !st.gossip_neighbors.contains(&n.node_id));
    holders
        .iter()
        .filter_map(|n| n.node_id.parse().ok())
        .take(DEPLOY_PEER_PROVIDERS)
        .collect()
}

/// Pull, verify, stage and start one announced program (blocking).
fn install_copy(
    state: Option<Arc<Mutex<NodeState>>>,
    store: dialtone::blob::Store,
    deploy: Deploy,
    providers: Vec<EndpointId>,
) {
    let program = deploy.process;
    let report = match store.pull_blob_from(&deploy.ticket, false, providers) {
        Ok(report) => report,
        Err(err) => {
            dialtone::dt_error!(
                "[deploy] could not pull '{}' from '{}': {err}",
                program.name,
                deploy.node
            );
            return;
        }
    };
    let Ok((digest, staged)) =
        dialtone::supervisor::stage_program(&store.blobs, &program.name, &report.digest)
    else {
        return;
    };
    let Some(Ok(mut st)) = state.as_ref().map(|s| s.lock()) else {
        return;
    };
    if !st
        .blob_fetches
        .iter()
        .any(|f| f.ticket_uri == report.ticket_uri)
    {
        st.blob_fetches.push(report);
    }
    let mut spec = program.clone();
    spec.digest = digest;
    spec.path = staged.to_string_lossy().to_string();
    spec.pid = None;
    spec.status = None;
    spec.deploy_ticket = None;
    spec.deployed_from = Some(deploy.node_id.clone());
    match st.processes.iter_mut().find(|p| p.name == spec.name) {
        Some(existing) => *existing = spec,
        None => st.processes.push(spec),
    }
    st.reconcile_processes();
    st.record_log(
        "blob-supervisor",
        "INFO",
        "stdout",
        format!(
            "deployed '{}' from peer '{}' and started it",
            program.name, deploy.node
        ),
    );
}

/// Remove the copy of `name` deployed from `origin`, if this node runs one.
fn remove_copy(ctx: &Ctx, origin: &str, name: &str, origin_name: &str) {
    ctx.with_state(|st| {
        let is_copy = st
            .processes
            .iter()
            .any(|p| p.name == name && p.deployed_from.as_deref() == Some(origin));
        if is_copy && st.remove_process(name) {
            st.record_log(
                "blob-supervisor",
                "INFO",
                "stdout",
                format!("removed '{name}': peer '{origin_name}' no longer deploys it here"),
            );
        }
    });
}

/// Remove copies whose origin is in the mesh but has not announced them for
/// `DEPLOY_EXPIRY_SECS`. A copy this node has not heard about yet (it was installed before
/// a restart) gets the full time from now.
fn expire_copies(ctx: &Ctx, heard: &mut HashMap<(String, String), u64>) {
    let now = now_unix();
    let stale: Vec<(String, String, String)> = ctx
        .with_state(|st| {
            st.processes
                .iter()
                .filter_map(|p| {
                    let origin = p.deployed_from.clone()?;
                    let at = *heard.entry((origin.clone(), p.name.clone())).or_insert(now);
                    let origin_beat = st.nodes.iter().find(|n| n.node_id == origin)?;
                    let origin_live = now.saturating_sub(origin_beat.updated_at_unix)
                        <= beat_fresh_secs(origin_beat);
                    (origin_live && now.saturating_sub(at) > DEPLOY_EXPIRY_SECS)
                        .then(|| (origin, p.name.clone(), origin_beat.node.clone()))
                })
                .collect()
        })
        .unwrap_or_default();
    for (origin, name, origin_name) in stale {
        heard.remove(&(origin.clone(), name.clone()));
        remove_copy(ctx, &origin, &name, &origin_name);
    }
}

/// A random number of milliseconds below `max` (0 when `max` is 0).
fn random_below(max: u64) -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(max);
    h.finish() % max.max(1)
}

// ---------------------------------------------------------------------------------------
// Update
// ---------------------------------------------------------------------------------------

/// A peer whose beat shows a newer release than this node runs.
pub(crate) struct UpdateHint {
    node_id: String,
    version: String,
}

/// How often a node asks GitHub for the latest release (`DIALTONE_UPDATE_CHECK_SECS`).
const UPDATE_CHECK_EVERY: Duration = Duration::from_secs(3600);
/// The first check comes this long after start (or sooner when checks are more frequent).
const UPDATE_FIRST_CHECK: Duration = Duration::from_secs(60);
/// A peer's beats showing a newer release are followed at most this often (a peer serves its
/// release only once it has kept it, which takes a minute after it restarts into it).
const UPDATE_HINT_GAP: Duration = Duration::from_secs(15);
/// How often the actor looks whether a release it just kept is in the store for peers yet.
const UPDATE_SHARE_EVERY: Duration = Duration::from_secs(10);
/// How long fetching the release binary from peers may take.
const UPDATE_PEER_FETCH: Duration = Duration::from_secs(600);

/// Self-update (`dialtone::update`): asks GitHub for the latest release now and then, and
/// follows peers whose beats show a newer one; installs it A/B and restarts into it.
async fn update_actor(
    ctx: Ctx,
    paths: update::Paths,
    mut hints: mpsc::UnboundedReceiver<UpdateHint>,
) {
    let client = match update::http_client() {
        Ok(c) => Some(c),
        Err(e) => {
            dialtone::dt_warn!("[update] {e}; this node updates from peers only");
            None
        }
    };
    let mut share_tick = every(UPDATE_SHARE_EVERY);
    let every = std::env::var("DIALTONE_UPDATE_CHECK_SECS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .map(Duration::from_secs)
        .unwrap_or(UPDATE_CHECK_EVERY);
    // Spread out, so a mesh that restarted together does not ask at once.
    let spread = |d: Duration| {
        let ms = d.as_millis() as u64;
        Duration::from_millis(ms * 4 / 5 + random_below(ms * 2 / 5))
    };
    let mut next_check = tokio::time::Instant::now() + spread(every.min(UPDATE_FIRST_CHECK));
    let mut last_hint: Option<tokio::time::Instant> = None;
    loop {
        let (signed, from) = tokio::select! {
            _ = ctx.cancel.cancelled() => return,
            _ = update::healthy_commit_notify().notified() => {
                share_own_binary(&ctx, &paths).await;
                maybe_update_plugins(&ctx, &paths, client.as_ref()).await;
                continue;
            }
            _ = share_tick.tick() => {
                share_own_binary(&ctx, &paths).await;
                maybe_update_plugins(&ctx, &paths, client.as_ref()).await;
                continue;
            }
            _ = tokio::time::sleep_until(next_check) => {
                next_check = tokio::time::Instant::now() + spread(every);
                let Some(client) = &client else { continue };
                if paths.load().trial.is_some() {
                    continue;
                }
                match update::latest_manifest(client).await {
                    Ok(signed) => (signed, "GitHub".to_string()),
                    Err(e) => {
                        dialtone::dt_warn!("[update] release check: {e}");
                        continue;
                    }
                }
            }
            Some(hint) = hints.recv() => {
                if last_hint.is_some_and(|t| t.elapsed() < UPDATE_HINT_GAP)
                    || paths.load().trial.is_some()
                {
                    continue;
                }
                last_hint = Some(tokio::time::Instant::now());
                let Ok(peer) = hint.node_id.parse::<EndpointId>() else { continue };
                match fetch::release(&ctx.endpoint, peer, Duration::from_secs(10)).await {
                    Ok(signed) => (signed, format!("peer {}", peer.fmt_short())),
                    Err(e) => {
                        dialtone::dt_warn!("[update] {} runs v{}, but its release: {e}", peer.fmt_short(), hint.version);
                        continue;
                    }
                }
            }
        };
        if let Err(e) = consider_release(&ctx, &paths, client.as_ref(), &signed, &from).await {
            dialtone::dt_error!("[update] {e}");
        }
    }
}

/// Install `signed`'s release if it is newer than this node runs and was never rolled back
/// here, then restart into it.
async fn consider_release(
    ctx: &Ctx,
    paths: &update::Paths,
    client: Option<&reqwest::Client>,
    signed: &update::SignedManifest,
    from: &str,
) -> Result<(), String> {
    let manifest = signed
        .verify()
        .map_err(|e| format!("release from {from}: {e}"))?;
    let running = update::running_version();
    if !update::newer(&manifest.version, running) || paths.load().bad.contains(&manifest.version) {
        return Ok(());
    }
    let name = update::own_asset().ok_or("no release binary for this OS and architecture")?;
    let asset = manifest
        .asset(name)
        .ok_or_else(|| format!("v{} has no {name}", manifest.version))?
        .clone();
    if update::is_robot_armed(&paths.state_dir) {
        dialtone::dt_warn!(
            "[update] deferring v{} cutover while robot cell is armed",
            manifest.version
        );
        return Ok(());
    }
    dialtone::dt_info!(
        "[update] v{} is out (this node runs v{running}, heard from {from}); fetching {name}",
        manifest.version
    );
    // Peers that run it on this OS and architecture hold the binary in their stores.
    let providers = same_platform_providers(ctx, &manifest.version);
    let bytes = match binary_from_peers(ctx, &asset, providers, UPDATE_PEER_FETCH).await {
        Ok(bytes) => {
            dialtone::dt_info!("[update] got {name} from peers");
            bytes
        }
        Err(peer_err) => match client {
            Some(client) => update::download_asset(client, &manifest, &asset).await?,
            None => return Err(format!("{name} from peers: {peer_err}")),
        },
    };
    update::install(paths, signed, &manifest, &asset, &bytes)?;
    dialtone::dt_info!(
        "[update] installed v{} (v{running} kept as {}); restarting into it",
        manifest.version,
        paths.prev().display()
    );
    update::request_restart();
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
struct ProviderCandidate {
    endpoint_id: EndpointId,
    same_lan: bool,
    direct_route: bool,
    rtt_p50_ms: f64,
    same_platform: bool,
}

fn rank_blob_providers(mut candidates: Vec<ProviderCandidate>) -> Vec<EndpointId> {
    candidates.sort_by(|a, b| {
        b.same_lan
            .cmp(&a.same_lan)
            .then_with(|| b.direct_route.cmp(&a.direct_route))
            .then_with(|| {
                a.rtt_p50_ms
                    .partial_cmp(&b.rtt_p50_ms)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| b.same_platform.cmp(&a.same_platform))
            .then_with(|| a.endpoint_id.cmp(&b.endpoint_id))
    });
    let mut seen = std::collections::HashSet::new();
    candidates
        .into_iter()
        .filter(|c| seen.insert(c.endpoint_id))
        .map(|c| c.endpoint_id)
        .collect()
}

fn same_platform_providers(ctx: &Ctx, version: &str) -> Vec<EndpointId> {
    same_platform_or_lan_seed_providers(ctx, version, &[])
}

fn same_platform_or_lan_seed_providers(
    ctx: &Ctx,
    version: &str,
    explicit_seed_nodes: &[String],
) -> Vec<EndpointId> {
    let own = ctx.node_id.clone();
    let local_ipv4 = detect_non_tailnet_ipv4();
    let candidates = ctx
        .with_state(|st| {
            st.nodes
                .iter()
                .filter_map(|n| {
                    if n.node_id == own {
                        return None;
                    }
                    let same_platform = n.version == version
                        && n.os == std::env::consts::OS
                        && n.arch == std::env::consts::ARCH;
                    let is_explicit_seed = explicit_seed_nodes
                        .iter()
                        .any(|s| s == &n.node_id || s == &n.node);
                    if !same_platform && !is_explicit_seed {
                        return None;
                    }
                    let endpoint_id = n.node_id.parse::<EndpointId>().ok()?;
                    let direct_route = n
                        .route_metrics
                        .as_ref()
                        .is_some_and(|m| m.route == "direct");
                    let rtt_p50_ms = n
                        .route_metrics
                        .as_ref()
                        .map(|m| m.p50_rtt_ms)
                        .filter(|v| v.is_finite() && *v > 0.0)
                        .unwrap_or(if direct_route { 25.0 } else { 250.0 });
                    let addr_on_same_lan = |raw: &str| -> bool {
                        let clean = raw.strip_prefix("direct-ip:").unwrap_or(raw).trim();
                        let ip = clean
                            .parse::<std::net::SocketAddr>()
                            .map(|s| s.ip())
                            .or_else(|_| clean.parse::<std::net::IpAddr>());
                        match (local_ipv4, ip) {
                            (Some(loc), Ok(std::net::IpAddr::V4(v4))) => same_lan_subnet(loc, v4),
                            _ => false,
                        }
                    };
                    let same_lan = n.observed_remote_addrs.iter().any(|a| addr_on_same_lan(a))
                        || n.iroh_transport
                            .advertised_ip_addrs
                            .iter()
                            .any(|a| addr_on_same_lan(a));
                    Some(ProviderCandidate {
                        endpoint_id,
                        same_lan,
                        direct_route,
                        rtt_p50_ms,
                        same_platform,
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    rank_blob_providers(candidates)
}

/// The release binary from peers' stores, by its BLAKE3 hash, checked against its SHA-256.
async fn binary_from_peers(
    ctx: &Ctx,
    asset: &update::Asset,
    providers: Vec<EndpointId>,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    if providers.is_empty() {
        return Err("no peer runs it on this OS and architecture".into());
    }
    let hash: iroh_blobs::Hash = asset
        .blake3
        .parse()
        .map_err(|e| format!("bad BLAKE3 hash in the manifest: {e}"))?;
    let store = ctx
        .with_state(|st| st.store.clone())
        .flatten()
        .ok_or("no store")?;
    tokio::time::timeout(timeout, store.downloader.download(hash, providers))
        .await
        .map_err(|_| "timed out".to_string())?
        .map_err(|e| e.to_string())?;
    store
        .blobs
        .adopt(hash, &format!("sha256:{}", asset.sha256))
        .await
}

/// After a main binary update has been verified healthy (`commit` cleared `trial` and set
/// `pending_plugin_update`), check and update every already-installed plugin allowed by any
/// subscribed channel on this node.
async fn maybe_update_plugins(ctx: &Ctx, paths: &update::Paths, client: Option<&reqwest::Client>) {
    let state = paths.load();
    if state.trial.is_some() {
        return;
    }
    let Some(target_version) = state.pending_plugin_update else {
        return;
    };
    let active_cid = ctx.with_state(|st| st.active_channel_id()).flatten();
    let plugins_dir = dialtone::plugin::plugins_dir_for_store(ctx.blobs.dir());
    let fetch_asset = |manifest: update::Manifest, asset: update::Asset| async move {
        let providers = same_platform_providers(ctx, &manifest.version);
        match binary_from_peers(ctx, &asset, providers, Duration::from_secs(60)).await {
            Ok(bytes) => Ok((bytes, format!("peers ({})", asset.name))),
            Err(peer_err) => match client {
                Some(http_client) => {
                    let bytes = update::download_asset(http_client, &manifest, &asset).await?;
                    Ok((bytes, format!("signed release ({})", asset.name)))
                }
                None => Err(format!("{} from peers: {peer_err}", asset.name)),
            },
        }
    };

    let report = update::auto_update_plugins_after_healthy_main(
        paths,
        &ctx.blobs,
        &plugins_dir,
        active_cid.as_deref(),
        &target_version,
        fetch_asset,
        client,
        Some(&dialtone::plugin::verify_staged_plugin_binary),
    )
    .await;

    let mut fresh = paths.load();
    if fresh.pending_plugin_update.as_deref() == Some(target_version.as_str()) {
        fresh.pending_plugin_update = None;
        fresh.plugins_updated_for = Some(target_version.clone());
        if let Err(e) = paths.save(&fresh) {
            dialtone::dt_warn!("[plugin-update] could not record completion in update.json: {e}");
        }
    }
    ctx.with_state(|st| st.reconcile_managed_plugins());

    let updated = report
        .outcomes
        .iter()
        .filter(|o| matches!(o, update::PluginUpdateOutcome::Updated { .. }))
        .count();
    let failed = report
        .outcomes
        .iter()
        .filter(|o| matches!(o, update::PluginUpdateOutcome::FailedRolledBack { .. }))
        .count();
    dialtone::dt_info!(
        "[plugin-update] finished post-healthy check for v{}: {} updated, {} failed/rolled back, {} total checked",
        report.target_version,
        updated,
        failed,
        report.outcomes.len()
    );
}

/// Keep the release binary this node runs in its store, so peers on the same OS and
/// architecture can update from it; the one it ran before is let go.
/// Does nothing once it is there.
async fn share_own_binary(ctx: &Ctx, paths: &update::Paths) {
    let Some(signed) = paths.running_manifest() else {
        return;
    };
    let Some(asset) = signed
        .verify()
        .ok()
        .and_then(|m| update::own_asset().and_then(|n| m.asset(n).cloned()))
    else {
        return;
    };
    let digest = format!("sha256:{}", asset.sha256);
    let mut state = paths.load();
    if state.shared.as_deref() == Some(digest.as_str()) {
        return;
    }
    let exe = paths.exe.clone();
    let Ok(Ok(bytes)) = tokio::task::spawn_blocking(move || std::fs::read(exe)).await else {
        return;
    };
    if update::sha256_hex(&bytes) != asset.sha256 {
        return;
    }
    if let Err(e) = ctx.blobs.put(&bytes, Some(&digest)).await {
        dialtone::dt_warn!("[update] could not share this binary with peers: {e}");
        return;
    }
    if let Some(old) = state.shared.replace(digest.clone()) {
        if old != digest {
            let _ = ctx.blobs.forget(&old).await;
        }
    }
    let _ = paths.save(&state);
    dialtone::dt_info!("[update] this node now serves its release binary to peers");
}

// ---------------------------------------------------------------------------------------
// Mesh
// ---------------------------------------------------------------------------------------

/// GossipSub's D_lo: below this many neighbors on a topic, Mesh joins a few more.
const MIN_NEIGHBORS: usize = 2;
/// How many known peers, chosen at random, Mesh joins when it is short of neighbors.
const JOIN_SAMPLE: usize = 3;
/// A peer Mesh dials itself for gossip (`dial_for_gossip`) is dialed at most this often.
const GOSSIP_DIAL_EVERY: Duration = Duration::from_secs(15);
/// Every this many beats, Mesh rebuilds its inventory to catch details that drift slowly
/// (the public-IP lookup, addresses); it is broadcast only when it changed.
const INVENTORY_REFRESH_EVERY: u64 = 6;
/// Every this many beats, Mesh saves the peers it hears as its seeds (`refresh_seeds`).
const SEED_REFRESH_EVERY: u64 = 12;
/// How long Mesh waits for iroh-gossip to answer a subscribe.
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(5);
/// When new nodes join, an origin re-announces its deploys at most this often.
const NEW_NODE_ANNOUNCE_GAP: Duration = Duration::from_secs(60);
/// How long an origin keeps announcing a program it removed (for nodes that missed it).
const REMOVED_ANNOUNCE_FOR: Duration = Duration::from_secs(3600);
/// How often Mesh triggers `endpoint.network_change()` + WAN peer healing while WAN peers are silent.
const WAN_HEAL_EVERY: Duration = Duration::from_secs(30);
/// Max previously seen WAN peers cached across an internet outage so the LAN island rejoins cleanly.
const MAX_CACHED_WAN_PEERS: usize = 32;

/// True when `addr` looks like a peer on the same local LAN (either same `/24` private subnet
/// as `local_lan_ip` or shares our public IPv4 while advertising a private RFC1918 LAN IP).
fn is_same_lan_addr(
    addr: &EndpointAddr,
    local_lan_ip: Option<Ipv4Addr>,
    local_public_ip: Option<Ipv4Addr>,
) -> bool {
    let mut has_private_lan = false;
    let mut shares_public = false;
    for sock in addr.ip_addrs() {
        let IpAddr::V4(v4) = sock.ip() else {
            continue;
        };
        if let Some(local) = local_lan_ip {
            if same_lan_subnet(local, v4) {
                return true;
            }
        }
        if is_private_lan_ipv4(v4) {
            has_private_lan = true;
        } else if let Some(pub_ip) = local_public_ip {
            if v4 == pub_ip {
                shares_public = true;
            }
        }
    }
    has_private_lan && shares_public
}

/// Extract our own non-private public IPv4 from our advertised endpoint address, if known.
fn own_public_ipv4(endpoint: &iroh::Endpoint) -> Option<Ipv4Addr> {
    for sock in endpoint.addr().ip_addrs() {
        if let IpAddr::V4(v4) = sock.ip() {
            if !is_private_lan_ipv4(v4) && !v4.is_loopback() && !v4.is_link_local() {
                return Some(v4);
            }
        }
    }
    None
}

/// Why `admit` dropped a frame.
enum Rejected {
    /// It did not open with the channel key, verify, pass the allowlist or name check.
    Invalid,
    /// This node's own, a replay, or older than one already admitted.
    Ignored,
}

struct Mesh {
    ctx: Ctx,
    node: String,
    node_key: iroh::SecretKey,
    gossip: Gossip,
    sender: GossipSender,
    receiver: GossipReceiver,
    /// The events topic (`events_topic_id`): inventories, when they change.
    events_sender: Option<GossipSender>,
    events_receiver: Option<GossipReceiver>,
    /// The channel log topic (`channel_log_topic_id`): encrypted, signed append-only log entries.
    log_sender: Option<GossipSender>,
    log_receiver: Option<GossipReceiver>,
    /// The channel CRDT KV topic (`channel_kv_topic_id`): encrypted, signed CRDT KV mutations.
    kv_sender: Option<GossipSender>,
    kv_receiver: Option<GossipReceiver>,
    subscribed: bool,
    resubscribe_backoff: Duration,
    keys: Option<ChannelKeys>,
    channel: String,
    topic_id: TopicId,
    /// The configured seeds: joined at start, and when the node has no neighbors left.
    seed_ids: Vec<EndpointId>,
    /// Every peer address learned from beats or mDNS; neighbors are sampled from these.
    known_peer_addrs: HashMap<EndpointId, EndpointAddr>,
    /// Peers known to be on the local LAN (discovered via mDNS or same subnet / NAT).
    lan_peers: HashSet<EndpointId>,
    /// Previously heard WAN peers retained across internet drops so the LAN island self-heals.
    known_wan_peers: HashMap<EndpointId, EndpointAddr>,
    /// Last detected local physical IPv4, used to spot interface/subnet changes.
    local_ipv4: Option<Ipv4Addr>,
    /// Whether WAN peers went silent while this node stayed alive on LAN.
    wan_outage: bool,
    /// Last monotonic timestamp when WAN self-healing ran.
    last_wan_heal_at: u64,
    /// Last wall-clock unix timestamp seen by the heal loop (detects VM pause/resume jumps).
    last_wall_clock_unix: u64,
    counter: u64,
    beat_interval_secs: u64,
    replay_guard: ReplayGuard,
    /// Latest inventory per peer NodeId, applied again when its entry is first created.
    inventories: HashMap<String, Inventory>,
    own_inventory_version: u64,
    /// When `dial_for_gossip` last dialed each peer (monotonic ms).
    gossip_dialed_at: HashMap<EndpointId, u64>,
    /// When `ensure_lan_neighbors` last joined each LAN peer (monotonic ms).
    lan_joined_at: HashMap<EndpointId, u64>,
    /// What this node last announced for each program it deploys, by name, with when it was
    /// removed (monotonic ms) for programs it no longer deploys.
    announced: HashMap<String, (Deploy, Option<u64>)>,
    /// When every deploy was last announced again (monotonic ms).
    announced_all_at: u64,
    /// A node joined since then: announce again soon, so it hears what runs on the mesh.
    new_node_seen: bool,
    control_rx: mpsc::UnboundedReceiver<MeshControlCommand>,
    /// QUIC's Rtt to each gossip neighbor, by NodeId (from Paths).
    rtt_rx: watch::Receiver<BTreeMap<String, f64>>,
    /// Whether each open gossip neighbor is using a direct IP path vs relay (from Paths).
    direct_rx: watch::Receiver<HashMap<EndpointId, bool>>,
    /// Peers discovered on the local LAN via mDNS (zero internet needed).
    mdns_rx: mpsc::UnboundedReceiver<EndpointAddr>,
    summary_rx: watch::Receiver<Option<StatsSummary>>,
    inventory_rx: mpsc::UnboundedReceiver<InventoryChanged>,
    deploy_tx: mpsc::UnboundedSender<Deploy>,
    /// Peers whose beats show a newer release than this node runs (`update_actor`).
    update_tx: mpsc::UnboundedSender<UpdateHint>,
    /// Outbound channel log entries written via local API to be sealed and gossiped.
    channel_log_rx: mpsc::UnboundedReceiver<dialtone::channel_log::ChannelLogEntry>,
    /// Outbound channel CRDT KV entries written via local API to be sealed and gossiped.
    channel_kv_rx: mpsc::UnboundedReceiver<dialtone::channel_kv::ChannelKvEntry>,
    /// On-demand QUIC `dialtone/fetch/1` anti-entropy KV sync requests from local API.
    channel_kv_sync_rx: mpsc::UnboundedReceiver<dialtone::channel_kv::KvSyncRequest>,
    /// Outbound signed channel manifests updated via CLI/API to broadcast on the events topic.
    manifest_rx: mpsc::UnboundedReceiver<dialtone::channel_manifest::ChannelManifest>,
    /// Last monotonic timestamp when the active channel's signed manifest was announced on gossip.
    manifest_announced_at: u64,
}

/// The next event on a topic, or never when not subscribed.
async fn next_event(rx: &mut Option<GossipReceiver>) -> Option<Result<GossipEvent, GossipError>> {
    match rx {
        Some(rx) => rx.next().await,
        None => std::future::pending().await,
    }
}

/// Shuffle in place (Fisher-Yates), seeded by std's random hasher keys.
fn shuffle<T>(items: &mut [T]) {
    use std::hash::{BuildHasher, Hasher};
    for i in (1..items.len()).rev() {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_usize(i);
        let j = (h.finish() % (i as u64 + 1)) as usize;
        items.swap(i, j);
    }
}

impl Mesh {
    #[allow(clippy::too_many_arguments)]
    fn new(
        ctx: Ctx,
        start: MeshStart,
        rtt_rx: watch::Receiver<BTreeMap<String, f64>>,
        direct_rx: watch::Receiver<HashMap<EndpointId, bool>>,
        mdns_rx: mpsc::UnboundedReceiver<EndpointAddr>,
        summary_rx: watch::Receiver<Option<StatsSummary>>,
        inventory_rx: mpsc::UnboundedReceiver<InventoryChanged>,
        deploy_tx: mpsc::UnboundedSender<Deploy>,
        update_tx: mpsc::UnboundedSender<UpdateHint>,
        channel_log_rx: mpsc::UnboundedReceiver<dialtone::channel_log::ChannelLogEntry>,
        channel_kv_rx: mpsc::UnboundedReceiver<dialtone::channel_kv::ChannelKvEntry>,
        channel_kv_sync_rx: mpsc::UnboundedReceiver<dialtone::channel_kv::KvSyncRequest>,
        manifest_rx: mpsc::UnboundedReceiver<dialtone::channel_manifest::ChannelManifest>,
    ) -> Self {
        let local_ipv4 = detect_non_tailnet_ipv4();
        let local_pub = own_public_ipv4(&ctx.endpoint);
        let mut lan_peers = HashSet::new();
        let mut known_wan_peers = HashMap::new();
        for (pid, addr) in &start.known_peer_addrs {
            if is_same_lan_addr(addr, local_ipv4, local_pub) {
                lan_peers.insert(*pid);
            } else if known_wan_peers.len() < MAX_CACHED_WAN_PEERS {
                known_wan_peers.insert(*pid, addr.clone());
            }
        }
        Mesh {
            ctx,
            node: start.node,
            node_key: start.node_key,
            gossip: start.gossip,
            sender: start.sender,
            receiver: start.receiver,
            events_sender: None,
            events_receiver: None,
            log_sender: None,
            log_receiver: None,
            kv_sender: None,
            kv_receiver: None,
            subscribed: true,
            resubscribe_backoff: Duration::from_secs(1),
            keys: start.keys,
            channel: start.channel,
            topic_id: start.topic_id,
            seed_ids: start.seed_ids,
            known_peer_addrs: start.known_peer_addrs,
            lan_peers,
            known_wan_peers,
            local_ipv4,
            wan_outage: false,
            last_wan_heal_at: 0,
            last_wall_clock_unix: now_unix(),
            counter: 1,
            beat_interval_secs: BEAT_INTERVAL_SECS,
            replay_guard: ReplayGuard::default(),
            inventories: HashMap::new(),
            own_inventory_version: 0,
            gossip_dialed_at: HashMap::new(),
            lan_joined_at: HashMap::new(),
            announced: HashMap::new(),
            announced_all_at: 0,
            new_node_seen: false,
            control_rx: start.control_rx,
            rtt_rx,
            direct_rx,
            mdns_rx,
            summary_rx,
            inventory_rx,
            deploy_tx,
            update_tx,
            channel_log_rx,
            channel_kv_rx,
            channel_kv_sync_rx,
            manifest_rx,
            manifest_announced_at: 0,
        }
    }

    async fn run(mut self) {
        self.subscribe_events().await;
        self.subscribe_channel_log().await;
        self.subscribe_channel_kv().await;
        update::READY.store(true, std::sync::atomic::Ordering::Relaxed);
        self.refresh_own_inventory(false).await;
        let mut beat_tick = every(Duration::from_secs(self.beat_interval_secs));
        // When the gossip subscription ends, stop polling it and re-subscribe with backoff.
        let resubscribe_at = tokio::time::sleep(Duration::ZERO);
        tokio::pin!(resubscribe_at);
        loop {
            tokio::select! {
                _ = self.ctx.cancel.cancelled() => break,
                _ = &mut resubscribe_at, if !self.subscribed => {
                    if let Err(retry_in) = self.resubscribe().await {
                        resubscribe_at.as_mut().reset(tokio::time::Instant::now() + retry_in);
                    }
                }
                Some(cmd) = self.control_rx.recv() => self.on_control(cmd).await,
                Some(addr) = self.mdns_rx.recv() => self.on_mdns_discovered(addr).await,
                Some(InventoryChanged) = self.inventory_rx.recv() => {
                    self.refresh_own_inventory(true).await;
                    self.announce_deploys().await;
                }
                Some(entry) = self.channel_log_rx.recv() => {
                    if let (Some(ref keys), Some(ref tx)) = (&self.keys, &self.log_sender) {
                        if let Ok(frame) = dialtone::channel_log::seal_log_entry(&entry, keys) {
                            self.ctx.net.count_out(frame.len());
                            let _ = tokio::time::timeout(
                                Duration::from_millis(600),
                                tx.broadcast(frame.into()),
                            )
                            .await;
                        }
                    }
                }
                Some(entry) = self.channel_kv_rx.recv() => {
                    if let (Some(ref keys), Some(ref tx)) = (&self.keys, &self.kv_sender) {
                        if let Ok(frame) = dialtone::channel_kv::seal_kv_entry(&entry, keys) {
                            self.ctx.net.count_out(frame.len());
                            let _ = tokio::time::timeout(
                                Duration::from_millis(600),
                                tx.broadcast(frame.into()),
                            )
                            .await;
                        }
                    }
                }
                Some(req) = self.channel_kv_sync_rx.recv() => {
                    self.spawn_kv_sync(req);
                }
                Some(manifest) = self.manifest_rx.recv() => {
                    self.broadcast_manifest(manifest).await;
                }
                _ = beat_tick.tick() => {
                    self.on_beat_tick().await;
                    if self.kv_receiver.is_none() && self.keys.is_some() {
                        self.subscribe_channel_kv().await;
                    }
                    // Larger meshes beat less often (`beat_interval_for`).
                    let nodes = self.ctx.with_state(|st| st.nodes.len()).unwrap_or(1);
                    let interval = beat_interval_for(nodes);
                    if interval != self.beat_interval_secs {
                        self.beat_interval_secs = interval;
                        update::BEAT_INTERVAL_SECS.store(interval, std::sync::atomic::Ordering::Relaxed);
                        beat_tick = tokio::time::interval_at(
                            tokio::time::Instant::now() + Duration::from_secs(interval),
                            Duration::from_secs(interval),
                        );
                        beat_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    }
                }
                event = self.receiver.next(), if self.subscribed => {
                    let ended = match event {
                        Some(Ok(GossipEvent::NeighborUp(peer))) => {
                            self.neighbors_changed();
                            if let Some(ref kv_tx) = self.kv_sender {
                                let _ = kv_tx.join_peers(vec![peer]).await;
                            }
                            self.spawn_background_kv_catchup(peer);
                            None
                        }
                        Some(Ok(GossipEvent::NeighborDown(_))) => {
                            self.neighbors_changed();
                            self.keep_neighbors().await;
                            None
                        }
                        Some(Ok(GossipEvent::Received(msg))) => {
                            self.ctx.net.count_in(msg.content.len());
                            self.on_received(&msg.content, msg.delivered_from).await;
                            None
                        }
                        Some(Ok(GossipEvent::Lagged)) => {
                            dialtone::dt_warn!("[gossip-lagged] channel '{}': this node fell behind and missed gossip events", self.channel);
                            None
                        }
                        Some(Ok(_)) => None,
                        Some(Err(err)) => Some(err.to_string()),
                        None => Some(format!("subscription to '{}' ended", self.channel)),
                    };
                    if let Some(reason) = ended {
                        dialtone::dt_warn!("[gossip-err] {reason}; re-subscribing in {:?}", self.resubscribe_backoff);
                        self.subscribed = false;
                        self.events_sender = None;
                        self.events_receiver = None;
                        resubscribe_at.as_mut().reset(tokio::time::Instant::now() + self.resubscribe_backoff);
                    }
                }
                event = next_event(&mut self.events_receiver) => match event {
                    Some(Ok(GossipEvent::Received(msg))) => {
                        self.ctx.net.count_in(msg.content.len());
                        self.on_received(&msg.content, msg.delivered_from).await;
                    }
                    Some(Ok(_)) => {}
                    // Joined again on the next beat tick.
                    Some(Err(_)) | None => {
                        self.events_sender = None;
                        self.events_receiver = None;
                    }
                },
                event = next_event(&mut self.log_receiver) => match event {
                    Some(Ok(GossipEvent::Received(msg))) => {
                        self.ctx.net.count_in(msg.content.len());
                        self.on_channel_log_received(&msg.content);
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => {
                        self.log_sender = None;
                        self.log_receiver = None;
                    }
                },
                event = next_event(&mut self.kv_receiver) => match event {
                    Some(Ok(GossipEvent::NeighborUp(peer))) => {
                        self.spawn_background_kv_catchup(peer);
                    }
                    Some(Ok(GossipEvent::Received(msg))) => {
                        self.ctx.net.count_in(msg.content.len());
                        self.on_channel_kv_received(&msg.content);
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => {
                        self.kv_sender = None;
                        self.kv_receiver = None;
                    }
                },
            }
        }
    }

    /// Subscribe to `topic`, giving up after `SUBSCRIBE_TIMEOUT` so a gossip layer that stopped
    /// answering never stops Mesh (dialtone#26).
    async fn subscribe(
        &self,
        topic: TopicId,
        peers: Vec<EndpointId>,
    ) -> Result<GossipTopic, String> {
        match tokio::time::timeout(SUBSCRIBE_TIMEOUT, self.gossip.subscribe(topic, peers)).await {
            Ok(r) => r.map_err(|e| e.to_string()),
            Err(_) => Err(format!("no answer within {SUBSCRIBE_TIMEOUT:?}")),
        }
    }

    async fn resubscribe(&mut self) -> Result<(), Duration> {
        let first_peers = self.join_candidates(None);
        match self.subscribe(self.topic_id, first_peers).await {
            Ok(topic) => {
                (self.sender, self.receiver) = topic.split();
                self.subscribed = true;
                self.resubscribe_backoff = Duration::from_secs(1);
                self.subscribe_events().await;
                self.subscribe_channel_kv().await;
                dialtone::dt_info!("[gossip] re-subscribed to channel '{}'", self.channel);
                Ok(())
            }
            Err(err) => {
                self.resubscribe_backoff =
                    (self.resubscribe_backoff * 2).min(Duration::from_secs(30));
                dialtone::dt_warn!(
                    "[gossip-err] re-subscribe failed: {err}; retrying in {:?}",
                    self.resubscribe_backoff
                );
                Err(self.resubscribe_backoff)
            }
        }
    }

    /// Subscribe to the events topic, joining the seeds and a few known peers.
    async fn subscribe_events(&mut self) {
        if self.keys.is_none() {
            return;
        }
        let first_peers = self.join_candidates(None);
        match self
            .subscribe(events_topic_id(self.topic_id), first_peers)
            .await
        {
            Ok(topic) => {
                let (sender, receiver) = topic.split();
                self.events_sender = Some(sender);
                self.events_receiver = Some(receiver);
            }
            Err(err) => {
                dialtone::dt_warn!("[gossip-err] could not subscribe to the events topic: {err}")
            }
        }
    }

    /// Subscribe to the channel log topic (`channel_log_topic_id`).
    async fn subscribe_channel_log(&mut self) {
        if self.keys.is_none() {
            return;
        }
        let first_peers = self.join_candidates(None);
        let log_topic = dialtone::channel_log::channel_log_topic_id(self.topic_id);
        match self.subscribe(log_topic, first_peers).await {
            Ok(topic) => {
                let (sender, receiver) = topic.split();
                self.log_sender = Some(sender);
                self.log_receiver = Some(receiver);
            }
            Err(err) => {
                dialtone::dt_warn!(
                    "[gossip-err] could not subscribe to the channel log topic: {err}"
                )
            }
        }
    }

    fn on_channel_log_received(&mut self, content: &[u8]) {
        let Some(ref keys) = self.keys else {
            return;
        };
        let Ok(entry) = dialtone::channel_log::open_log_entry(content, keys) else {
            return;
        };
        if !self.ctx.allowlist.admits_str(&entry.author_node_id) {
            return;
        }
        if let Ok(id) = entry.author_node_id.parse() {
            self.ctx.members.insert(id);
        }
        self.ctx.with_state(|st| {
            if let Some(ref log_arc) = st.channel_log {
                if let Ok(mut store) = log_arc.lock() {
                    let _ = store.merge_verified(entry);
                }
            }
        });
    }

    /// Subscribe to the channel CRDT KV topic (`channel_kv_topic_id`).
    async fn subscribe_channel_kv(&mut self) {
        if self.keys.is_none() {
            return;
        }
        let first_peers = self.join_candidates(None);
        let kv_topic = dialtone::channel_kv::channel_kv_topic_id(self.topic_id);
        match self.subscribe(kv_topic, first_peers).await {
            Ok(topic) => {
                let (sender, receiver) = topic.split();
                self.kv_sender = Some(sender);
                self.kv_receiver = Some(receiver);
            }
            Err(err) => {
                dialtone::dt_warn!(
                    "[gossip-err] could not subscribe to the channel kv topic: {err}"
                )
            }
        }
    }

    fn on_channel_kv_received(&mut self, content: &[u8]) {
        let Some(ref keys) = self.keys else {
            return;
        };
        let Ok(entry) = dialtone::channel_kv::open_kv_entry(content, keys) else {
            return;
        };
        if !self.ctx.allowlist.admits_str(&entry.author_node_id) {
            return;
        }
        if let Ok(id) = entry.author_node_id.parse() {
            self.ctx.members.insert(id);
        }
        self.ctx.with_state(|st| {
            if let Some(ref kv_arc) = st.channel_kv {
                if let Ok(mut store) = kv_arc.lock() {
                    let _ = store.merge_verified(entry);
                }
            }
        });
    }

    fn spawn_background_kv_catchup(&self, peer: EndpointId) {
        let Some(ref keys) = self.keys else {
            return;
        };
        if peer == self.ctx.endpoint.id() {
            return;
        }
        let channel_id = keys.fingerprint();
        let ctx = self.ctx.clone();
        tokio::spawn(async move {
            let Ok(entries) = dialtone::fetch::kv_snapshot(
                &ctx.endpoint,
                peer,
                channel_id,
                None,
                None,
                Duration::from_secs(4),
            )
            .await
            else {
                return;
            };
            let mut merged = 0usize;
            ctx.with_state(|st| {
                if let Some(ref kv_arc) = st.channel_kv {
                    if let Ok(mut store) = kv_arc.lock() {
                        for entry in entries {
                            if !ctx.allowlist.admits_str(&entry.author_node_id) {
                                continue;
                            }
                            if let Ok(true) = store.merge_verified(entry) {
                                merged += 1;
                            }
                        }
                    }
                }
            });
            if merged > 0 {
                dialtone::dt_info!(
                    "[kv-sync] anti-entropy QUIC catch-up from {} merged {} entries",
                    peer.fmt_short(),
                    merged
                );
            }
        });
    }

    fn spawn_kv_sync(&self, req: dialtone::channel_kv::KvSyncRequest) {
        let Some(ref keys) = self.keys else {
            let _ = req.reply.send(dialtone::channel_kv::KvSyncReport {
                errors: vec!["no active channel keys".to_string()],
                ..Default::default()
            });
            return;
        };
        let channel_id = keys.fingerprint();
        let own = self.ctx.endpoint.id();
        let mut targets: Vec<EndpointId> = Vec::new();
        if let Some(ref peer_spec) = req.peer {
            if let Ok(id) = peer_spec.parse::<EndpointId>() {
                if id != own {
                    targets.push(id);
                }
            } else {
                // Match by node name in NodeState.nodes
                self.ctx.with_state(|st| {
                    for node in &st.nodes {
                        if node.node.eq_ignore_ascii_case(peer_spec) {
                            if let Ok(id) = node.node_id.parse::<EndpointId>() {
                                if id != own && !targets.contains(&id) {
                                    targets.push(id);
                                }
                            }
                        }
                    }
                });
            }
        } else {
            for id in self.receiver.neighbors() {
                if id != own && !targets.contains(&id) {
                    targets.push(id);
                }
            }
            for id in self.known_peer_addrs.keys() {
                if *id != own && !targets.contains(id) {
                    targets.push(*id);
                }
            }
            for id in &self.seed_ids {
                if *id != own && !targets.contains(id) {
                    targets.push(*id);
                }
            }
        }

        let ctx = self.ctx.clone();
        let since_hlc_ms = req.since_hlc_ms;
        let prefix = req.prefix;
        let reply = req.reply;
        tokio::spawn(async move {
            let mut report = dialtone::channel_kv::KvSyncReport {
                channel_id: channel_id.clone(),
                ..Default::default()
            };
            for peer in targets {
                report.peers_tried += 1;
                match dialtone::fetch::kv_snapshot(
                    &ctx.endpoint,
                    peer,
                    channel_id.clone(),
                    since_hlc_ms,
                    prefix.clone(),
                    Duration::from_secs(4),
                )
                .await
                {
                    Ok(entries) => {
                        report.peers_synced += 1;
                        report.entries_received += entries.len();
                        let mut merged = 0usize;
                        ctx.with_state(|st| {
                            if let Some(ref kv_arc) = st.channel_kv {
                                if let Ok(mut store) = kv_arc.lock() {
                                    for entry in entries {
                                        if !ctx.allowlist.admits_str(&entry.author_node_id) {
                                            continue;
                                        }
                                        if let Ok(true) = store.merge_verified(entry) {
                                            merged += 1;
                                        }
                                    }
                                }
                            }
                        });
                        report.entries_merged += merged;
                    }
                    Err(err) => {
                        report.errors.push(format!("{}: {err}", peer.fmt_short()));
                    }
                }
            }
            let _ = reply.send(report);
        });
    }

    /// The seeds plus up to `JOIN_SAMPLE` other known peers, prioritizing local LAN peers
    /// first so same-building nodes form direct low-latency paths, then WAN diversity; leaves
    /// out current neighbors of `topic` and graylisted peers.
    fn join_candidates(&self, neighbors: Option<&GossipReceiver>) -> Vec<EndpointId> {
        let own = self.ctx.endpoint.id();
        let mut current: HashSet<EndpointId> = neighbors
            .map(|rx| rx.neighbors().collect())
            .unwrap_or_default();
        self.ctx.scores(|s| {
            current.extend(self.known_peer_addrs.keys().filter(|id| s.graylisted(id)));
            current.extend(self.seed_ids.iter().filter(|id| s.graylisted(id)));
        });

        let mut lan: Vec<EndpointId> = self
            .lan_peers
            .iter()
            .filter(|id| **id != own && !current.contains(*id))
            .copied()
            .collect();
        shuffle(&mut lan);

        let mut seeds: Vec<EndpointId> = self
            .seed_ids
            .iter()
            .filter(|id| **id != own && !current.contains(*id) && !lan.contains(id))
            .copied()
            .collect();
        shuffle(&mut seeds);
        seeds.truncate(JOIN_SAMPLE);

        let mut known: Vec<EndpointId> = self
            .known_peer_addrs
            .keys()
            .filter(|id| {
                **id != own && !current.contains(*id) && !lan.contains(id) && !seeds.contains(id)
            })
            .copied()
            .collect();
        shuffle(&mut known);
        known.truncate(JOIN_SAMPLE);

        let mut out = lan;
        out.extend(seeds);
        out.extend(known);
        out
    }

    /// Neighbors on a topic that are not graylisted.
    fn good_neighbors(&self, rx: &GossipReceiver) -> usize {
        self.ctx
            .scores(|s| rx.neighbors().filter(|id| !s.graylisted(id)).count())
            .unwrap_or(0)
    }

    /// Below `MIN_NEIGHBORS` good neighbors on a topic, join a few peers. HyParView keeps
    /// the active view full from there; no node dials every other node.
    async fn keep_neighbors(&mut self) {
        if self.keys.is_none() {
            return;
        }
        if self.subscribed && self.good_neighbors(&self.receiver) < MIN_NEIGHBORS {
            let peers = self.join_candidates(Some(&self.receiver));
            if !peers.is_empty() {
                self.dial_for_gossip(&peers);
                let _ =
                    tokio::time::timeout(Duration::from_millis(600), self.sender.join_peers(peers))
                        .await;
            }
        }
        if self.events_receiver.is_none() {
            self.subscribe_events().await;
        }
        if let (Some(rx), Some(tx)) = (&self.events_receiver, &self.events_sender) {
            if self.good_neighbors(rx) < MIN_NEIGHBORS {
                let peers = self.join_candidates(Some(rx));
                if !peers.is_empty() {
                    let _ = tokio::time::timeout(Duration::from_millis(600), tx.join_peers(peers))
                        .await;
                }
            }
        }
    }

    /// Dial peers for gossip and hand the connections to it. iroh-gossip (0.101) dials a peer
    /// only when nothing is queued for it, and keeps what it queued when that dial fails, so a
    /// seed that was down for a while when this node started is never dialed again and the
    /// node stays alone after the seed is back. A connection made here sends what it queued.
    fn dial_for_gossip(&mut self, peers: &[EndpointId]) -> Vec<EndpointId> {
        let now = monotonic_now_ms();
        let every = GOSSIP_DIAL_EVERY.as_millis() as u64;
        let mut dialed = Vec::new();
        for &peer in peers {
            if self
                .gossip_dialed_at
                .get(&peer)
                .is_some_and(|at| now.saturating_sub(*at) < every)
            {
                continue;
            }
            self.gossip_dialed_at.insert(peer, now);
            dialed.push(peer);
            let endpoint = self.ctx.endpoint.clone();
            let gossip = self.gossip.clone();
            tokio::spawn(async move {
                let dial = endpoint.connect(peer, iroh_gossip::ALPN);
                if let Ok(Ok(conn)) = tokio::time::timeout(Duration::from_secs(20), dial).await {
                    let _ = gossip.handle_connection(conn).await;
                }
            });
        }
        dialed
    }

    /// Join the seeds this node has heard no fresh beat from. A group of nodes that are each
    /// other's neighbors but split from the rest (they all started while the seed was down)
    /// has neighbors enough, so `keep_neighbors` would never bring it back. A seed that
    /// restarted counts once its beats go stale, not only once it is pruned (minutes later).
    async fn join_unheard_seeds(&mut self) {
        if !self.subscribed || self.keys.is_none() {
            return;
        }
        let own = self.ctx.endpoint.id();
        let now = now_unix();
        let heard: HashSet<String> = self
            .ctx
            .with_state(|st| {
                st.nodes
                    .iter()
                    .filter(|n| now.saturating_sub(n.updated_at_unix) <= beat_fresh_secs(n))
                    .map(|n| n.node_id.clone())
                    .collect()
            })
            .unwrap_or_default();
        let unheard: Vec<EndpointId> = self
            .seed_ids
            .iter()
            .filter(|id| **id != own && !heard.contains(&id.to_string()))
            .copied()
            .collect();
        if !unheard.is_empty() {
            // In iroh-gossip 0.103+, `join_peers` skips any peer still in active_view. If a
            // restarted seed is still listed as a neighbor on a stale connection, closing that
            // connection lets iroh-gossip evict it and immediately complete a fresh Join.
            let neighbors: HashSet<EndpointId> = self.receiver.neighbors().collect();
            for id in &unheard {
                if neighbors.contains(id) {
                    self.ctx.gossip_conns.close_peer(id);
                }
            }
            self.dial_for_gossip(&unheard);
            let _ =
                tokio::time::timeout(Duration::from_millis(600), self.sender.join_peers(unheard))
                    .await;
        }
    }

    /// Publish the beats topic's neighbors for the probe, the Paths actor and `/api/net`.
    fn neighbors_changed(&mut self) {
        let neighbors: Vec<String> = self.receiver.neighbors().map(|id| id.to_string()).collect();
        update::NEIGHBORS.store(neighbors.len() as u64, std::sync::atomic::Ordering::Relaxed);
        self.ctx
            .net
            .neighbors
            .store(neighbors.len() as u64, std::sync::atomic::Ordering::Relaxed);
        self.ctx.with_state(|st| st.gossip_neighbors = neighbors);
    }

    /// Keep the saved seeds to peers this node hears, so after a restart it still reaches the
    /// mesh when the member it joined through is gone.
    fn refresh_saved_seeds(&mut self) {
        let now = now_unix();
        let own = self.ctx.endpoint.id().to_string();
        let live: Vec<Seed> = self
            .ctx
            .with_state(|st| {
                st.nodes
                    .iter()
                    .filter(|n| {
                        n.node_id != own
                            && now.saturating_sub(n.updated_at_unix) <= beat_fresh_secs(n)
                    })
                    .filter_map(|n| n.node_id.parse::<EndpointId>().ok())
                    .filter_map(|id| self.known_peer_addrs.get(&id).map(Seed::from_addr))
                    .collect()
            })
            .unwrap_or_default();
        // Change only the seeds on disk: the CLI may have just edited the rest of the config.
        let config_path = self.ctx.config_path.clone();
        let saved = self
            .ctx
            .with_state(|st| {
                let mut disk = try_load_mesh_config(&config_path).ok()?;
                let next = refresh_seeds(&disk.seeds, &live)?;
                disk.seeds = next.clone();
                save_mesh_config(&config_path, &disk).ok()?;
                st.mesh_config.seeds = next.clone();
                Some(next)
            })
            .flatten();
        if let Some(seeds) = saved {
            self.seed_ids = seeds
                .iter()
                .filter_map(|s| s.node_id.parse().ok())
                .collect();
            dialtone::dt_info!(
                "[mesh] saved {} seed(s): the peers this node hears",
                seeds.len()
            );
        }
    }

    /// Handle a peer advertised on the local LAN via mDNS (works with zero internet).
    async fn on_mdns_discovered(&mut self, addr: EndpointAddr) {
        let pid = addr.id;
        if pid == self.ctx.endpoint.id() {
            return;
        }
        if !self.ctx.allowlist.admits_str(&pid.to_string()) {
            return;
        }
        let newly_lan = self.lan_peers.insert(pid);
        let addr_changed = self.known_peer_addrs.get(&pid) != Some(&addr);
        self.learn_peer(&addr);
        if newly_lan {
            dialtone::dt_info!("[mdns] discovered local LAN peer {}", pid.fmt_short());
        }
        if !self.subscribed || self.keys.is_none() || (!newly_lan && !addr_changed) {
            return;
        }
        let is_neighbor = self.receiver.neighbors().any(|n| n == pid);
        let is_relayed = self
            .direct_rx
            .borrow()
            .get(&pid)
            .is_some_and(|direct| !direct);
        if !is_neighbor || is_relayed {
            if let Some(lan_addr) = lan_only_endpoint_addr(&addr) {
                self.ctx.memory_lookup.add_endpoint_info(lan_addr);
            }
            if is_relayed {
                self.dial_for_gossip(&[pid]);
            }
            let _ = tokio::time::timeout(
                Duration::from_millis(600),
                self.sender.join_peers(vec![pid]),
            )
            .await;
        }
    }

    /// Ensure same-LAN peers join directly over LAN UDP on initial discovery or if short of
    /// LAN neighbors, without opening redundant steady-state connections once already formed.
    async fn ensure_lan_neighbors(&mut self) {
        if !self.subscribed || self.keys.is_none() || self.lan_peers.is_empty() {
            return;
        }
        let own = self.ctx.endpoint.id();
        let current: HashSet<EndpointId> = self.receiver.neighbors().collect();
        let current_lan_neighbors = current
            .iter()
            .filter(|id| self.lan_peers.contains(*id))
            .count();
        if current_lan_neighbors >= MIN_NEIGHBORS {
            return;
        }
        let now = monotonic_now_ms();
        let every = GOSSIP_DIAL_EVERY.as_millis() as u64;
        let missing: Vec<EndpointId> = self
            .lan_peers
            .iter()
            .filter(|id| {
                **id != own
                    && !current.contains(*id)
                    && self.ctx.allowlist.admits_str(&id.to_string())
                    && !self.ctx.scores(|s| s.graylisted(id)).unwrap_or(false)
                    && self
                        .lan_joined_at
                        .get(*id)
                        .is_none_or(|at| now.saturating_sub(*at) >= every)
            })
            .copied()
            .collect();
        if missing.is_empty() {
            return;
        }
        for pid in &missing {
            self.lan_joined_at.insert(*pid, now);
            if let Some(addr) = self.known_peer_addrs.get(pid) {
                if let Some(lan_addr) = lan_only_endpoint_addr(addr) {
                    self.ctx.memory_lookup.add_endpoint_info(lan_addr);
                }
            }
        }
        let _ =
            tokio::time::timeout(Duration::from_millis(600), self.sender.join_peers(missing)).await;
    }

    /// If a same-LAN neighbor is currently stuck on a relay path, re-seed its direct LAN IP
    /// and proactively dial a direct connection so QUIC upgrades relay -> direct LAN.
    async fn upgrade_relayed_lan_peers(&mut self) {
        if !self.subscribed || self.keys.is_none() || self.lan_peers.is_empty() {
            return;
        }
        let direct_snapshot = self.direct_rx.borrow().clone();
        let relayed: Vec<EndpointId> = self
            .lan_peers
            .iter()
            .filter(|id| direct_snapshot.get(*id) == Some(&false))
            .copied()
            .collect();
        if relayed.is_empty() {
            return;
        }
        for pid in &relayed {
            if let Some(addr) = self.known_peer_addrs.get(pid) {
                if let Some(lan_addr) = lan_only_endpoint_addr(addr) {
                    self.ctx.memory_lookup.add_endpoint_info(lan_addr);
                }
            }
        }
        let dialed = self.dial_for_gossip(&relayed);
        if !dialed.is_empty() {
            dialtone::dt_info!(
                "[mesh] upgrading {} relayed LAN peer(s) to direct LAN",
                dialed.len()
            );
        }
    }

    /// Keep LAN peers healthy when the internet drops, detect local interface/IP changes,
    /// and automatically refresh iroh + redial cached WAN peers when internet connectivity returns.
    async fn heal_wan_and_network_changes(&mut self) {
        if !self.subscribed
            || self.keys.is_none()
            || self.ctx.transport.relay_mode == IrohRelayPolicy::Disabled
        {
            return;
        }
        let unix = now_unix();
        let wall_jump = unix.saturating_sub(self.last_wall_clock_unix);
        self.last_wall_clock_unix = unix;
        let resumed_from_pause = wall_jump > 30;
        if resumed_from_pause {
            dialtone::dt_warn!(
                "[net] wall-clock jumped +{}s (VM pause/resume or sleep detected); refreshing endpoint network state and probing WAN peers immediately",
                wall_jump
            );
            self.last_wan_heal_at = 0;
            self.ctx.endpoint.network_change().await;
            self.refresh_own_inventory(true).await;
        }

        let current_ip = detect_non_tailnet_ipv4();
        if current_ip != self.local_ipv4 {
            dialtone::dt_info!(
                "[net] local IPv4 changed ({:?} -> {:?}); refreshing endpoint network state",
                self.local_ipv4,
                current_ip
            );
            self.local_ipv4 = current_ip;
            self.ctx.endpoint.network_change().await;
            self.refresh_own_inventory(true).await;
        }

        let own = self.ctx.endpoint.id();
        let fresh_wan_peers = self
            .ctx
            .with_state(|st| {
                st.nodes
                    .iter()
                    .filter(|n| {
                        n.node_id != self.ctx.node_id
                            && unix.saturating_sub(n.updated_at_unix) <= beat_fresh_secs(n)
                    })
                    .filter_map(|n| n.node_id.parse::<EndpointId>().ok())
                    .filter(|id| !self.lan_peers.contains(id))
                    .count()
            })
            .unwrap_or(0);

        if fresh_wan_peers > 0 && !resumed_from_pause {
            if self.wan_outage {
                dialtone::dt_info!(
                    "[mesh] WAN connectivity restored ({fresh_wan_peers} remote peer(s) fresh); merged with global channel"
                );
                self.wan_outage = false;
            }
            return;
        }

        // No fresh WAN peers: if we know any WAN peers or seeds, periodically notify iroh
        // of network recovery and redial cached WAN endpoints while LAN peers stay connected.
        let mut wan_targets: Vec<EndpointId> = self
            .known_wan_peers
            .keys()
            .chain(self.seed_ids.iter())
            .filter(|id| **id != own && !self.lan_peers.contains(*id))
            .copied()
            .collect();
        wan_targets.sort();
        wan_targets.dedup();
        if wan_targets.is_empty() {
            return;
        }

        let now_ms = monotonic_now_ms();
        if now_ms.saturating_sub(self.last_wan_heal_at) < WAN_HEAL_EVERY.as_millis() as u64 {
            return;
        }
        self.last_wan_heal_at = now_ms;
        if !self.wan_outage {
            dialtone::dt_warn!(
                "[mesh] WAN peers silent (LAN stays active); probing relay and {} cached WAN peer(s) for recovery",
                wan_targets.len()
            );
            self.wan_outage = true;
        }
        self.ctx.endpoint.network_change().await;
        for pid in &wan_targets {
            if let Some(addr) = self.known_wan_peers.get(pid) {
                self.ctx.memory_lookup.add_endpoint_info(addr.clone());
            }
        }
        shuffle(&mut wan_targets);
        wan_targets.truncate(JOIN_SAMPLE);
        let dialed = self.dial_for_gossip(&wan_targets);
        if !dialed.is_empty() {
            let _ =
                tokio::time::timeout(Duration::from_millis(600), self.sender.join_peers(dialed))
                    .await;
        }
    }

    /// Remember a peer's address for fetches and joins.
    fn learn_peer(&mut self, addr: &EndpointAddr) {
        let clean = advertised_endpoint_addr(addr, &self.ctx.transport);
        if clean.id == self.ctx.endpoint.id() {
            return;
        }
        let local_pub = own_public_ipv4(&self.ctx.endpoint);
        if is_same_lan_addr(&clean, self.local_ipv4, local_pub) {
            self.lan_peers.insert(clean.id);
        } else if self.known_wan_peers.len() < MAX_CACHED_WAN_PEERS
            || self.known_wan_peers.contains_key(&clean.id)
        {
            self.known_wan_peers.insert(clean.id, clean.clone());
        }
        if self.known_peer_addrs.get(&clean.id) == Some(&clean) {
            return;
        }
        self.known_peer_addrs.insert(clean.id, clean.clone());
        self.ctx.memory_lookup.add_endpoint_info(clean);
    }

    async fn on_control(&mut self, cmd: MeshControlCommand) {
        match cmd {
            MeshControlCommand::JoinMesh {
                channel,
                keys,
                invites,
                node_name,
            } => {
                if let Some(name) = node_name {
                    self.node = name;
                }
                self.channel = normalize_channel_name(Some(&channel));
                self.topic_id = keys.topic_id;
                let fingerprint = keys.fingerprint();
                self.keys = Some(keys);
                // Revoke previously admitted open-channel members so peers from the old
                // channel immediately lose blob, fetch, link, exec, and shell access.
                self.ctx.members.clear();
                self.ctx.blobs_proto.disconnect_unauthorized();
                let state_dir = self
                    .ctx
                    .config_path
                    .parent()
                    .map(std::path::Path::to_path_buf)
                    .unwrap_or_else(dialtone::mesh::default_state_dir);
                let log_path = dialtone::channel_log::channel_log_path(&state_dir, &fingerprint);
                let _ = dialtone::channel_manifest::ensure_channel_local_meta(
                    &state_dir,
                    &fingerprint,
                    &self.channel,
                    now_unix(),
                );
                let new_log_arc =
                    dialtone::channel_log::ChannelLogStore::open(&log_path, fingerprint.clone())
                        .ok()
                        .map(|s| Arc::new(Mutex::new(s)));
                let kv_path = dialtone::channel_kv::channel_kv_path(&state_dir, &fingerprint);
                let new_kv_arc =
                    dialtone::channel_kv::ChannelKvStore::open(&kv_path, fingerprint.clone())
                        .ok()
                        .map(|s| Arc::new(Mutex::new(s)));
                self.ctx.with_state(|st| {
                    st.channel_log = new_log_arc.clone();
                    st.channel_kv = new_kv_arc.clone();
                    if let Some(ref guard) = st.policy_guard {
                        guard.set_node_name(self.node.clone());
                        guard.set_active_channel(Some(fingerprint.clone()), new_log_arc.clone());
                    }
                    st.reconcile_managed_plugins();
                });
                self.manifest_announced_at = 0;

                let mut boot_ids = Vec::new();
                let mut addrs: Vec<EndpointAddr> = default_seeds();
                for raw in &invites {
                    if let Ok(list) = SeedList::from_str(raw) {
                        addrs.extend(list.peers);
                    }
                }
                for addr in addrs {
                    self.learn_peer(&addr);
                    if addr.id != self.ctx.endpoint.id() && !boot_ids.contains(&addr.id) {
                        boot_ids.push(addr.id);
                    }
                }

                if let Ok(topic) = self.subscribe(self.topic_id, boot_ids.clone()).await {
                    (self.sender, self.receiver) = topic.split();
                    self.subscribed = true;
                    self.seed_ids = boot_ids.clone();
                    self.subscribe_events().await;
                    self.subscribe_channel_log().await;
                    self.subscribe_channel_kv().await;
                    dialtone::dt_info!(
                        "[GOSSIP-JOIN] Unlocked '{}' gossip channel ({}) with {} peers",
                        self.channel,
                        fingerprint,
                        boot_ids.len()
                    );
                }
            }
        }
    }

    /// A beat about this node, with its stats, summary and gossip neighbors.
    fn fresh_beat(&self) -> Beat {
        let adv = advertised_endpoint_addr(&self.ctx.endpoint.addr(), &self.ctx.transport);
        let diag = build_diagnostics(
            &self.ctx.transport,
            &adv,
            Some(&self.ctx.key_path),
            &self.ctx.node_id,
        );
        // This node's own seed list, for `dialtone status`; beats leave it out on the wire.
        let seed_list = SeedList {
            topic: self.topic_id,
            peers: vec![adv],
        }
        .to_text()
        .unwrap_or_default();
        let mut beat = self_beat(
            &self.ctx.blobs,
            &self.node,
            &self.ctx.node_id,
            seed_list,
            self.counter,
            diag,
        );
        beat.beat_interval_secs = self.beat_interval_secs;
        beat.inventory_version = self.own_inventory_version;
        let rtt = self.rtt_rx.borrow().clone();
        beat.neighbors = self
            .receiver
            .neighbors()
            .take(MAX_NEIGHBORS)
            .map(|id| {
                let id = id.to_string();
                NeighborLink {
                    node_id_prefix: neighbor_prefix(&id),
                    rtt_ms: rtt.get(&id).copied().unwrap_or(0.0),
                }
            })
            .collect();
        beat.summary_stats = self.summary_rx.borrow().clone();
        beat
    }

    /// This node's inventory as the node state has it now, with its details.
    fn own_inventory(&self) -> Inventory {
        let (processes, service_endpoints, capabilities, capability_offers) = self
            .ctx
            .with_state(|st| {
                (
                    st.processes.clone(),
                    st.service_endpoints.clone(),
                    st.advertised_capabilities(),
                    st.capability_offers.clone(),
                )
            })
            .unwrap_or_else(|| {
                (
                    Vec::new(),
                    Vec::new(),
                    node_capabilities_for(&self.node),
                    Vec::new(),
                )
            });
        let adv = advertised_endpoint_addr(&self.ctx.endpoint.addr(), &self.ctx.transport);
        Inventory {
            node: self.node.clone(),
            node_id: self.ctx.node_id.clone(),
            version: 0,
            details: Some(NodeDetails {
                role: node_role_for(&self.node),
                capabilities,
                capability_offers,
                geo_location: cached_local_public_ip_geo(),
                iroh_transport: build_diagnostics(
                    &self.ctx.transport,
                    &adv,
                    Some(&self.ctx.key_path),
                    &self.ctx.node_id,
                ),
            }),
            processes,
            service_endpoints,
            sent_unix_ms: 0,
        }
    }

    /// Rebuild this node's inventory; when it changed, broadcast it on the events topic (if
    /// `broadcast`) and announce the new version in the next beat.
    async fn refresh_own_inventory(&mut self, broadcast: bool) {
        let inventory = self.own_inventory().for_wire();
        if inventory.version == self.own_inventory_version {
            return;
        }
        let Some((wire, _)) = self.seal(&Message::Inventory(inventory.clone())) else {
            return;
        };
        self.own_inventory_version = inventory.version;
        if broadcast {
            if let Some(tx) = &self.events_sender {
                self.ctx.net.count_out(wire.len());
                let _ = tokio::time::timeout(Duration::from_millis(600), tx.broadcast(wire.into()))
                    .await;
            }
        }
    }

    /// The programs this node deploys to the mesh, as announcements. Targets named by node
    /// name are announced by NodeId.
    fn own_deploys(&self) -> HashMap<String, Deploy> {
        self.ctx
            .with_state(|st| {
                st.processes
                    .iter()
                    .filter(|p| p.desired_state == "running")
                    .filter_map(|p| {
                        let (ticket, targets) = mesh_offer(p)?;
                        let targets = targets
                            .into_iter()
                            .map(|t| match st.nodes.iter().find(|n| n.node == t) {
                                Some(n) => n.node_id.clone(),
                                None => t,
                            })
                            .collect();
                        let deploy = Deploy {
                            node: self.node.clone(),
                            node_id: self.ctx.node_id.clone(),
                            process: p.clone(),
                            ticket,
                            targets,
                            sent_unix_ms: 0,
                        };
                        Some((p.name.clone(), deploy))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Announce what changed in this node's deploys: new or changed programs, and removed
    /// ones. Every `REANNOUNCE_EVERY`, and soon after a node joins, announce them all again
    /// (removed ones for `REMOVED_ANNOUNCE_FOR`), so nodes that missed one catch up through
    /// gossip alone.
    async fn announce_deploys(&mut self) {
        if self.events_sender.is_none() {
            return;
        }
        let now = monotonic_now_ms();
        let current = self.own_deploys();
        let mut send = Vec::new();
        for (name, deploy) in &current {
            let changed = match self.announced.get(name) {
                Some((last, removed)) => {
                    removed.is_some()
                        || last.process.digest != deploy.process.digest
                        || last.targets != deploy.targets
                        || last.ticket != deploy.ticket
                }
                None => true,
            };
            if changed {
                send.push(deploy.clone());
                self.announced.insert(name.clone(), (deploy.clone(), None));
            }
        }
        for (name, (last, removed)) in self.announced.iter_mut() {
            if removed.is_none() && !current.contains_key(name) {
                last.process.desired_state = "removed".to_string();
                *removed = Some(now);
                send.push(last.clone());
            }
        }
        self.announced.retain(|_, (_, removed)| {
            removed
                .is_none_or(|at| now.saturating_sub(at) < REMOVED_ANNOUNCE_FOR.as_millis() as u64)
        });
        let since_all = now.saturating_sub(self.announced_all_at);
        let again = since_all >= REANNOUNCE_EVERY.as_millis() as u64
            || (self.new_node_seen && since_all >= NEW_NODE_ANNOUNCE_GAP.as_millis() as u64);
        if again && !self.announced.is_empty() {
            send = self.announced.values().map(|(d, _)| d.clone()).collect();
        }
        if again {
            self.announced_all_at = now;
            self.new_node_seen = false;
        }
        for deploy in send {
            dialtone::dt_info!(
                "[deploy] announcing '{}' ({}) to {}",
                deploy.process.name,
                deploy.process.desired_state,
                if deploy.targets.is_empty() {
                    "every node".to_string()
                } else {
                    format!("{} node(s)", deploy.targets.len())
                }
            );
            if let (Some((wire, _)), Some(tx)) =
                (self.seal(&Message::Deploy(deploy)), &self.events_sender)
            {
                self.ctx.net.count_out(wire.len());
                let _ = tokio::time::timeout(Duration::from_millis(600), tx.broadcast(wire.into()))
                    .await;
            }
        }
    }

    /// Seal a message; returns the frame and the `sent_unix_ms` stamped in it.
    fn seal(&self, msg: &Message) -> Option<(Vec<u8>, u64)> {
        let keys = self.keys.as_ref()?;
        let wire = seal_message(msg, keys, &self.node_key).ok()?;
        let sent_ms = open_message(&wire, keys).ok()?.sent_unix_ms();
        Some((wire, sent_ms))
    }

    /// Broadcast a beat on the beats topic.
    async fn broadcast(&mut self, msg: &Message) {
        if let Some((wire, _)) = self.seal(msg) {
            self.ctx.net.count_out(wire.len());
            let _ = tokio::time::timeout(
                Duration::from_millis(600),
                self.sender.broadcast(wire.into()),
            )
            .await;
        }
    }

    async fn on_beat_tick(&mut self) {
        let now = now_unix();
        let ttl = DEFAULT_PEER_TTL_SECS.max(5 * self.beat_interval_secs);
        let pruned = self.ctx.with_state(|st| {
            if let Some(me) = st.self_entry_mut() {
                me.updated_at_unix = now;
            }
            let pruned = prune_stale_peers(&mut st.nodes, now, ttl);
            let live_ids: HashSet<String> = st.nodes.iter().map(|n| n.node_id.clone()).collect();
            (pruned, live_ids)
        });
        if let Some((pruned, live_ids)) = pruned {
            if pruned > 0 {
                self.inventories.retain(|id, _| live_ids.contains(id));
                // A peer that went silent is no longer a join candidate (seeds stay).
                let seeds = self.seed_ids.clone();
                self.known_peer_addrs
                    .retain(|id, _| seeds.contains(id) || live_ids.contains(&id.to_string()));
                dialtone::dt_info!("[mesh] pruned {pruned} peer(s) silent for over {ttl}s");
            }
        }
        self.ctx.scores(PeerScores::decay);
        self.ensure_lan_neighbors().await;
        self.upgrade_relayed_lan_peers().await;
        self.keep_neighbors().await;
        self.join_unheard_seeds().await;
        self.heal_wan_and_network_changes().await;

        let counter = self.counter;
        if counter.is_multiple_of(SEED_REFRESH_EVERY) {
            self.refresh_saved_seeds();
        }
        if counter <= 2 || counter.is_multiple_of(INVENTORY_REFRESH_EVERY) {
            self.refresh_own_inventory(true).await;
        }
        let mut beat = self.fresh_beat();
        let node_id = self.ctx.node_id.clone();
        self.ctx.with_state(|st| {
            st.reconcile_processes();
            beat.heard = st
                .nodes
                .iter()
                .filter(|n| {
                    n.node_id != node_id
                        && now.saturating_sub(n.updated_at_unix) <= beat_fresh_secs(n)
                })
                .count() as u32;
            beat.processes = st.processes.clone();
            beat.service_endpoints = st.service_endpoints.clone();
            beat.devices = st.devices.clone();
            beat.probe = st.probe.clone();
            beat.peer_rtt_ms = st
                .nodes
                .iter()
                .find(|n| n.node_id == node_id)
                .map(|me| me.peer_rtt_ms.clone())
                .unwrap_or_default();
            st.iroh_runtime = beat.iroh_transport.clone();
            st.stats = beat.stats.clone();
            merge_beat(&mut st.nodes, beat.clone());
        });
        self.broadcast(&Message::Beat(beat)).await;
        self.counter += 1;
        self.announce_deploys().await;
        self.maybe_announce_manifest().await;
        self.ctx.with_state(|st| st.reconcile_managed_plugins());
        self.ctx
            .net
            .last_tick_ms
            .store(monotonic_now_ms(), std::sync::atomic::Ordering::Relaxed);
    }

    fn state_dir(&self) -> PathBuf {
        self.ctx
            .config_path
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(dialtone::mesh::default_state_dir)
    }

    async fn broadcast_manifest(&mut self, manifest: dialtone::channel_manifest::ChannelManifest) {
        let Some(ref keys) = self.keys else {
            return;
        };
        if manifest.verify_for_channel(&keys.fingerprint()).is_err() {
            return;
        }
        let env = dialtone::channel_manifest::ManifestEnvelope {
            node: self.node.clone(),
            node_id: self.ctx.node_id.clone(),
            manifest,
            sent_unix_ms: 0,
        };
        if let (Some((wire, _)), Some(tx)) =
            (self.seal(&Message::Manifest(env)), &self.events_sender)
        {
            self.ctx.net.count_out(wire.len());
            let _ =
                tokio::time::timeout(Duration::from_millis(600), tx.broadcast(wire.into())).await;
            self.manifest_announced_at = monotonic_now_ms();
        }
    }

    async fn maybe_announce_manifest(&mut self) {
        let Some(ref keys) = self.keys else {
            return;
        };
        if self.events_sender.is_none() {
            return;
        }
        let now = monotonic_now_ms();
        let due = self.manifest_announced_at == 0
            || self.new_node_seen
            || now.saturating_sub(self.manifest_announced_at)
                >= REANNOUNCE_EVERY.as_millis() as u64;
        if !due {
            return;
        }
        let cid = keys.fingerprint();
        let state_dir = self.state_dir();
        if let Ok(Some(manifest)) =
            dialtone::channel_manifest::load_channel_manifest(&state_dir, &cid)
        {
            if manifest.verify_for_channel(&cid).is_ok() {
                self.broadcast_manifest(manifest).await;
            }
        }
    }

    fn on_manifest(&mut self, env: dialtone::channel_manifest::ManifestEnvelope) {
        let Some(ref keys) = self.keys else {
            return;
        };
        if !self.ctx.allowlist.admits_str(&env.node_id) {
            return;
        }
        let cid = keys.fingerprint();
        let state_dir = self.state_dir();
        match dialtone::channel_manifest::apply_incoming_manifest(&state_dir, &cid, &env.manifest) {
            Ok(true) => {
                let signer = env.manifest.effective_signer();
                dialtone::dt_info!(
                    "[manifest] accepted signed manifest for '{}' seq={} (signed_by={}, admins={}, allowed=[{}])",
                    cid,
                    env.manifest.seq,
                    &signer[..signer.len().min(12)],
                    env.manifest.effective_admins().len(),
                    env.manifest.allowed_plugins.join(", ")
                );
                self.ctx.revoked.replace(&env.manifest.revoked_nodes);
                self.ctx.with_state(|st| {
                    st.live_revoked.replace(&env.manifest.revoked_nodes);
                    st.reconcile_managed_plugins();
                });
            }
            Ok(false) => {}
            Err(reason) => {
                dialtone::dt_warn!(
                    "[manifest-reject] dropped manifest from {}: {reason}",
                    env.node
                );
            }
        }
    }

    /// Admit a message only if it opens with the channel key, its signature matches a
    /// listed node, its name is valid and it is not a replay.
    fn admit(&mut self, content: &[u8]) -> Result<Message, Rejected> {
        let keys = self.keys.as_ref().ok_or(Rejected::Ignored)?;
        let msg = match open_message(content, keys) {
            Ok(msg) => msg,
            Err(reason) => {
                dialtone::dt_warn!(
                    "[gossip-auth-reject] dropped gossip payload on channel '{}': {}",
                    self.channel,
                    reason
                );
                return Err(Rejected::Invalid);
            }
        };
        // open_message verified the signature, so msg.node_id() is the real sender.
        let node_id = msg.node_id().to_string();
        if node_id == self.ctx.node_id {
            return Err(Rejected::Ignored);
        }
        if self.ctx.revoked.contains_str(&node_id) {
            dialtone::dt_warn!(
                "[gossip-revoked-reject] dropped message from revoked node_id={node_id} on channel '{}'",
                self.channel
            );
            return Err(Rejected::Invalid);
        }
        if !self.ctx.allowlist.admits_str(&node_id) {
            dialtone::dt_warn!(
                "[gossip-allowlist-reject] dropped message from unlisted node_id={node_id} on channel '{}' (run 'dialtone channel allowlist add {node_id}' to authorize)",
                self.channel
            );
            return Err(Rejected::Invalid);
        }
        if !is_valid_node_name(msg.node()) {
            dialtone::dt_warn!(
                "[gossip-auth-reject] dropped message from node_id={node_id} with an invalid node name"
            );
            return Err(Rejected::Invalid);
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        if let Err(reason) = self
            .replay_guard
            .admit(&msg.replay_key(), msg.sent_unix_ms(), now_ms)
        {
            dialtone::dt_warn!(
                "[gossip-replay-reject] dropped message from node={} node_id={node_id}: {reason}",
                msg.node()
            );
            return Err(Rejected::Ignored);
        }
        if let Ok(id) = node_id.parse() {
            self.ctx.members.insert(id);
        }
        Ok(msg)
    }

    /// Learn the addresses a beat advertises, for fetches and joins.
    fn learn_addresses(&mut self, beat: &Beat) {
        let Ok(pid) = beat.node_id.parse::<EndpointId>() else {
            return;
        };
        let mut addr = EndpointAddr::new(pid);
        for r in &beat.iroh_transport.advertised_relay_urls {
            if let Ok(url) = r.parse::<iroh::RelayUrl>() {
                addr = addr.with_relay_url(url);
            }
        }
        for ip in &beat.iroh_transport.advertised_ip_addrs {
            if let Ok(sock) = ip.parse::<std::net::SocketAddr>() {
                addr = addr.with_ip_addr(sock);
            }
        }
        self.learn_peer(&addr);
    }

    /// A gossip message `delivered_from` a neighbor: dropped when that neighbor is
    /// graylisted (GossipSub's graylist), otherwise admitted, scored and kept.
    async fn on_received(&mut self, content: &[u8], delivered_from: EndpointId) {
        if self
            .ctx
            .scores(|s| s.graylisted(&delivered_from))
            .unwrap_or(false)
        {
            return;
        }
        let admitted = self.admit(content);
        match &admitted {
            Ok(_) => self.ctx.scores(|s| s.delivered(delivered_from, true)),
            Err(Rejected::Invalid) => self.ctx.scores(|s| s.delivered(delivered_from, false)),
            Err(Rejected::Ignored) => None,
        };
        let Ok(msg) = admitted else {
            return;
        };
        match msg {
            Message::Inventory(inventory) => self.on_inventory(inventory),
            Message::Beat(beat) => self.on_beat(beat).await,
            Message::Deploy(deploy) => {
                let _ = self.deploy_tx.send(deploy);
            }
            Message::Manifest(env) => self.on_manifest(env),
        }
    }

    fn on_inventory(&mut self, inventory: Inventory) {
        if !self.ctx.allowlist.admits_str(&inventory.node_id) {
            return;
        }
        self.ctx
            .with_state(|st| merge_inventory(&mut st.nodes, &inventory));
        self.inventories
            .insert(inventory.node_id.clone(), inventory);
    }

    async fn on_beat(&mut self, mut beat: Beat) {
        self.learn_addresses(&beat);
        if update::newer(&beat.version, update::running_version()) {
            let _ = self.update_tx.send(UpdateHint {
                node_id: beat.node_id.clone(),
                version: beat.version.clone(),
            });
        }
        // Stamp with our clock once admitted, so clock skew between hosts cannot cause
        // early TTL pruning.
        beat.updated_at_unix = now_unix();
        self.merge_peer_beat(beat);
    }

    /// Merge an admitted peer beat into the node state (with its inventory, the first time).
    fn merge_peer_beat(&mut self, mut beat: Beat) {
        let peer = beat.node.clone();
        let inventory = self.inventories.get(&beat.node_id).cloned();
        let joined = self.ctx.with_state(|st| {
            // The beat names its neighbors by NodeId prefix; the HUD wants names.
            beat.peer_rtt_ms = beat
                .neighbors
                .iter()
                .filter(|l| l.rtt_ms > 0.0)
                .filter_map(|l| {
                    let n = st
                        .nodes
                        .iter()
                        .find(|n| n.node_id.starts_with(&l.node_id_prefix))?;
                    Some((n.node.clone(), l.rtt_ms))
                })
                .collect();
            let first_seen = !st.nodes.iter().any(|n| n.node_id == beat.node_id);
            merge_beat(&mut st.nodes, beat);
            if let (true, Some(inv)) = (first_seen, &inventory) {
                merge_inventory(&mut st.nodes, inv);
            }
            if first_seen {
                dialtone::dt_info!("[mesh] peer '{peer}' joined");
                st.record_event(
                    "mesh.peer_joined",
                    "info",
                    format!("Discovered mesh peer '{peer}'"),
                );
                st.record_log(
                    "gossip-mesh",
                    "INFO",
                    "stdout",
                    format!("peer '{peer}' joined the gossip mesh"),
                );
            }
            first_seen
        });
        if joined == Some(true) {
            self.new_node_seen = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_endpoint_id(seed: u8) -> EndpointId {
        iroh::SecretKey::from_bytes(&[seed; 32]).public()
    }

    #[test]
    fn rank_blob_providers_prefers_same_lan_direct_then_rtt_and_cross_arch_lan_seeder() {
        let lan_cross_arch_fast = test_endpoint_id(1);
        let lan_same_arch_slower = test_endpoint_id(2);
        let wan_direct_fast = test_endpoint_id(3);
        let wan_direct_slow = test_endpoint_id(4);
        let wan_relay = test_endpoint_id(5);

        let ranked = rank_blob_providers(vec![
            ProviderCandidate {
                endpoint_id: wan_relay,
                same_lan: false,
                direct_route: false,
                rtt_p50_ms: 42.0,
                same_platform: true,
            },
            ProviderCandidate {
                endpoint_id: wan_direct_slow,
                same_lan: false,
                direct_route: true,
                rtt_p50_ms: 85.0,
                same_platform: true,
            },
            ProviderCandidate {
                endpoint_id: wan_direct_fast,
                same_lan: false,
                direct_route: true,
                rtt_p50_ms: 19.0,
                same_platform: true,
            },
            ProviderCandidate {
                endpoint_id: lan_same_arch_slower,
                same_lan: true,
                direct_route: true,
                rtt_p50_ms: 1.8,
                same_platform: true,
            },
            ProviderCandidate {
                endpoint_id: lan_cross_arch_fast,
                same_lan: true,
                direct_route: true,
                rtt_p50_ms: 0.6,
                same_platform: false,
            },
            // Duplicate candidate should be deduplicated keeping best rank.
            ProviderCandidate {
                endpoint_id: lan_cross_arch_fast,
                same_lan: false,
                direct_route: false,
                rtt_p50_ms: 200.0,
                same_platform: false,
            },
        ]);

        assert_eq!(
            ranked,
            vec![
                lan_cross_arch_fast,
                lan_same_arch_slower,
                wan_direct_fast,
                wan_direct_slow,
                wan_relay,
            ]
        );
    }
}
