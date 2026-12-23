use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};

use crate::blob::{BlobTransportReport, Blobs, Store};
use crate::deploy::install_persistent_os_daemon;
use crate::hud::render_hud;
use crate::mesh::{
    build_capability_hosts, build_mesh_rtt_matrix, cached_local_public_ip_geo, default_arch,
    default_config_path, default_os, default_state_dir, node_capabilities_for, node_role_for,
    normalize_capability_name, normalize_channel_name, now_unix, prune_stale_peers,
    save_mesh_config, validate_secret, Beat, BootStageStatus, CapabilityOffer, MeshConfig,
    MeshControlCommand, ProbeReport, BEAT_INTERVAL_SECS, DEFAULT_CHANNEL_NAME,
    DEFAULT_PEER_TTL_SECS, MESH_DEPLOY_ENV, MESH_TARGETS_ENV, SUMMARY_INTERVAL_SECS,
};
use crate::node::IrohTransportDiagnostics;
use crate::record::{AlertRecord, EventRecord, ServiceLogRecord};
use crate::service::{InstalledProgram, ProcessSpec, Service};
use crate::stats::{pct_or_unknown, sample_stats, Stats};
use crate::supervisor::{ensure_probe_program, stage_program, Supervisor, PROBE_PROGRAM_NAME};

pub const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_CONCURRENT_HTTP_CONNECTIONS: usize = 32;
pub const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(2);
/// How long `GET /api/details` keeps what it fetched from a peer.
const DETAILS_TTL_SECS: u64 = 10;

pub fn default_api_token_path() -> PathBuf {
    default_state_dir().join("api-token")
}

/// Load or generate a persistent 32-byte random API token stored in `~/.dialtone/api-token` (`0600`) (Issue #7).
pub fn load_or_create_api_token() -> Result<String, String> {
    if let Ok(env_tok) = std::env::var("DIALTONE_API_TOKEN") {
        let trimmed = env_tok.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    let path = default_api_token_path();
    if let Ok(raw) = fs::read_to_string(&path) {
        let trimmed = raw.trim();
        if trimmed.len() >= 16 {
            return Ok(trimmed.to_string());
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create api-token dir {}: {e}", parent.display()))?;
    }
    let rand_bytes = iroh::SecretKey::generate().to_bytes();
    let token = format!("dtk-{}", crate::base64url_encode(&rand_bytes));
    fs::write(&path, format!("{token}\n"))
        .map_err(|e| format!("write api-token {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(token)
}

/// Refuse non-loopback `--listen` addresses unless an explicit API token has been configured (Issue #7).
pub fn validate_listen_addr_security(
    listen: &str,
    explicit_token_configured: bool,
) -> Result<(), String> {
    let trimmed = listen.trim();
    let host_part = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        trimmed.rsplit_once(':').map(|(h, _)| h).unwrap_or(trimmed)
    };
    let is_loopback = matches!(
        host_part.trim().to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1"
    );
    if !is_loopback && !explicit_token_configured {
        return Err(format!(
            "refusing non-loopback --listen address '{listen}' without an explicit API token (pass --api-token <token> or set DIALTONE_API_TOKEN)"
        ));
    }
    Ok(())
}

pub fn default_boot_stages(listen: &str, blob_dir: &std::path::Path) -> Vec<BootStageStatus> {
    let now = now_unix();
    vec![
        BootStageStatus {
            step: 1,
            id: "local_runtime".to_string(),
            title: "Local Runtime & Stdout Logger".to_string(),
            status: "ready".to_string(),
            detail: "Structured stdout logging and local state initialized".to_string(),
            updated_at_unix: now,
        },
        BootStageStatus {
            step: 2,
            id: "local_web_server".to_string(),
            title: "Local Web HUD & Config Server".to_string(),
            status: "ready".to_string(),
            detail: format!("Serving 3D HUD and config API on http://{listen}"),
            updated_at_unix: now,
        },
        BootStageStatus {
            step: 3,
            id: "store".to_string(),
            title: "Content-Addressed Blob Store (iroh-blobs)".to_string(),
            status: "ready".to_string(),
            detail: format!("Store ready at {}", blob_dir.display()),
            updated_at_unix: now,
        },
        BootStageStatus {
            step: 4,
            id: "iroh_endpoint".to_string(),
            title: "Iroh 1.5 QUIC Endpoint (No-Tailnet NIC)".to_string(),
            status: "ready".to_string(),
            detail: "Persistent Ed25519 identity bound to physical IPv4".to_string(),
            updated_at_unix: now,
        },
        BootStageStatus {
            step: 5,
            id: "gossip_mesh".to_string(),
            title: "Gossip Mesh & Channel Secret Gate".to_string(),
            status: "ready".to_string(),
            detail:
                "Protected 'dialtone' channel (enter secret in Web UI or run 'dialtone join <SECRET>')"
                    .to_string(),
            updated_at_unix: now,
        },
    ]
}

#[derive(Clone, Debug, Serialize)]
pub struct NodeState {
    pub node: String,
    pub mode: String,
    pub listen: String,
    pub store_dir: PathBuf,
    #[serde(skip)]
    pub blobs: Blobs,
    #[serde(skip)]
    pub api_token: String,
    #[serde(default)]
    pub boot_stages: Vec<BootStageStatus>,
    #[serde(default)]
    pub mesh_config: MeshConfig,
    #[serde(skip)]
    pub control_tx: Option<tokio::sync::mpsc::UnboundedSender<MeshControlCommand>>,
    #[serde(skip)]
    pub store: Option<Store>,
    #[serde(skip)]
    pub supervisor: Arc<Mutex<Supervisor>>,
    pub iroh_runtime: IrohTransportDiagnostics,
    pub nodes: Vec<Beat>,
    #[serde(default)]
    pub mesh_rtt_ms: std::collections::BTreeMap<String, f64>,
    pub installed_programs: Vec<InstalledProgram>,
    pub processes: Vec<ProcessSpec>,

    /// Devices connected to this node, refreshed by the Devices actor.
    pub devices: Vec<crate::devices::Device>,
    pub blob_fetches: Vec<BlobTransportReport>,
    pub service_endpoints: Vec<Service>,
    #[serde(default)]
    pub capability_offers: Vec<CapabilityOffer>,
    pub stats: Stats,
    pub events: Vec<EventRecord>,
    pub logs: Vec<ServiceLogRecord>,
    pub alerts: Vec<AlertRecord>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<ProbeReport>,
    /// Digests of this node's recent probe blobs, oldest first (see `probe.rs`).
    #[serde(skip)]
    pub probe_blobs: Vec<String>,
    /// Gossip traffic counters (see `GET /api/net`).
    #[serde(skip)]
    pub net: Arc<crate::mesh::NetCounters>,
    /// Peer scores (GossipSub-style), kept by the Mesh and Probe actors.
    #[serde(skip)]
    pub scores: Arc<Mutex<crate::mesh::PeerScores>>,
    /// iroh-gossip's own counters (data and control messages), for `GET /api/net`.
    #[serde(skip)]
    pub gossip_metrics: Option<Arc<iroh_gossip::Metrics>>,
    /// The node's async runtime, for API routes that fetch from a peer (`/api/details`).
    #[serde(skip)]
    pub runtime: Option<tokio::runtime::Handle>,
    /// Details fetched from peers for the HUD, by NodeId, with when they were fetched.
    #[serde(skip)]
    pub details_cache: HashMap<String, (Value, u64)>,
    /// NodeIds of this node's gossip neighbors on the beats topic. Kept by the Mesh actor.
    #[serde(default)]
    pub gossip_neighbors: Vec<String>,
    /// This node's direct links for live media (`link.rs`), when the node runs.
    #[serde(skip)]
    pub links: Option<crate::link::Links>,
    /// Makes and answers open invites (`join.rs`); set once the node is running.
    #[serde(skip)]
    pub joins: Option<crate::join::Joins>,
    /// Asks the Probe actor for a run (`POST /api/probe`), when the node runs actors.
    #[serde(skip)]
    pub probe_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::probe::ProbeRequest>>,
    /// Long-running cross-OS terminal session manager for the `shell` plugin (`dialtone/shell/1`).
    #[serde(skip)]
    pub shell_manager: Arc<crate::shell::ShellManager>,
    /// Built-in durable CRDT channel log store for the active channel (`dialtone log`).
    #[serde(skip)]
    pub channel_log: Option<Arc<Mutex<crate::channel_log::ChannelLogStore>>>,
    /// Outbound channel log broadcast queue drained by the Mesh actor.
    #[serde(skip)]
    pub channel_log_tx:
        Option<tokio::sync::mpsc::UnboundedSender<crate::channel_log::ChannelLogEntry>>,
    /// Built-in durable CRDT channel key-value store for the active channel (`dialtone kv`).
    #[serde(skip)]
    pub channel_kv: Option<Arc<Mutex<crate::channel_kv::ChannelKvStore>>>,
    /// Outbound channel KV broadcast queue drained by the Mesh actor over `iroh-gossip`.
    #[serde(skip)]
    pub channel_kv_tx:
        Option<tokio::sync::mpsc::UnboundedSender<crate::channel_kv::ChannelKvEntry>>,
    /// On-demand QUIC `dialtone/fetch/1` anti-entropy KV sync queue drained by the Mesh actor.
    #[serde(skip)]
    pub channel_kv_sync_tx:
        Option<tokio::sync::mpsc::UnboundedSender<crate::channel_kv::KvSyncRequest>>,
    /// Outbound signed channel manifest broadcast queue drained by the Mesh actor.
    #[serde(skip)]
    pub manifest_tx:
        Option<tokio::sync::mpsc::UnboundedSender<crate::channel_manifest::ChannelManifest>>,
    /// Shared fail-closed channel manifest policy guard (also shared with `ShellHandler`).
    #[serde(skip)]
    pub policy_guard: Option<crate::channel_manifest::ChannelPolicyGuard>,
    /// Daemon-managed per-channel plugin processes (gated behind `MeshConfig.managed_plugins`).
    #[serde(skip)]
    pub managed_plugins: Arc<Mutex<crate::plugin::ManagedPluginManager>>,
    /// Node's Ed25519 signing key (used to sign channel log entries posted via local API).
    #[serde(skip)]
    pub node_key: Option<iroh::SecretKey>,
    /// Live set of node_ids revoked by the active signed channel manifest (shared with AllowlistHook).
    #[serde(skip)]
    pub live_revoked: crate::mesh::LiveAllowlist,
}

impl NodeState {
    pub fn state_dir(&self) -> PathBuf {
        self.store_dir
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(default_state_dir)
    }

    pub fn active_channel_id(&self) -> Option<String> {
        if let Some(keys) = self.mesh_config.active_channel_keys() {
            return Some(keys.fingerprint());
        }
        let fp = self.mesh_config.channel_fingerprint.trim();
        if self.mesh_config.configured
            && !fp.is_empty()
            && fp != "unconfigured"
            && !fp.ends_with(":locked-standby")
        {
            return Some(fp.to_string());
        }
        None
    }

    pub fn check_plugin_policy(
        &self,
        plugin_name: &str,
        version: Option<&str>,
        digest: Option<&str>,
    ) -> Result<crate::channel_manifest::PluginPolicyDecision, String> {
        let state_dir = self.state_dir();
        let active_cid = self.active_channel_id();
        let decision = crate::channel_manifest::check_plugin_allowed(
            &state_dir,
            active_cid.as_deref(),
            plugin_name,
            version,
            digest,
        )?;
        crate::channel_manifest::record_legacy_manifest_warning(
            &state_dir,
            &self.node,
            self.node_key.as_ref(),
            self.channel_log.as_ref(),
            self.channel_log_tx.as_ref(),
            &decision,
        );
        Ok(decision)
    }

    pub fn reconcile_managed_plugins(&mut self) {
        let state_dir = self.state_dir();
        let plugins_dir = crate::plugin::plugins_dir_for_store(&self.store_dir);
        let api_url = if self.listen.starts_with("http://") || self.listen.starts_with("https://") {
            self.listen.clone()
        } else {
            format!("http://{}", self.listen)
        };
        let ctx = crate::plugin::PluginDispatchContext {
            state_dir,
            plugins_dir,
            api_url,
            node_name: self.node.clone(),
            channel_keys: self.mesh_config.active_channel_keys(),
        };
        let desired = self.mesh_config.managed_plugins.clone();
        let guard = self.policy_guard.clone();
        if let Ok(mut mgr) = self.managed_plugins.lock() {
            let _ = mgr.reconcile(&ctx, &desired, &[], guard.as_ref());
        }
    }

    /// Build `GET /api/channels` response matching `dialtone.channels.v1` in `API.md`.
    pub fn channels_json(&self) -> Value {
        let state_dir = self.state_dir();
        let plugins_dir = crate::plugin::plugins_dir_for_store(&self.store_dir);
        let active_cid = self.active_channel_id();
        let self_node_id = self.iroh_runtime.node_id.clone();
        let active_peers = self
            .nodes
            .iter()
            .filter(|n| {
                if self_node_id.is_empty() {
                    n.node != self.node
                } else {
                    n.node_id != self_node_id
                }
            })
            .count();
        let managed_snapshot = self
            .managed_plugins
            .lock()
            .map(|mut m| m.snapshot())
            .unwrap_or_default();

        let mut ordered_ids: Vec<String> = Vec::new();
        if let Some(ref cid) = active_cid {
            ordered_ids.push(cid.clone());
        }
        let channels_root = state_dir.join("channels");
        if let Ok(entries) = fs::read_dir(&channels_root) {
            let mut extra: Vec<String> = entries
                .flatten()
                .filter(|e| e.path().is_dir())
                .filter_map(|e| {
                    let id = e.file_name().to_string_lossy().to_string();
                    let p = e.path();
                    if crate::channel_manifest::validate_channel_id(&id).is_ok()
                        && (p.join("config.json").is_file() || p.join("manifest.json").is_file())
                    {
                        Some(id)
                    } else {
                        None
                    }
                })
                .collect();
            extra.sort();
            for id in extra {
                if !ordered_ids.iter().any(|x| x.eq_ignore_ascii_case(&id)) {
                    ordered_ids.push(id);
                }
            }
        }

        let mut channel_rows = Vec::new();
        for cid in ordered_ids {
            let is_active = active_cid
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(&cid));
            let meta = crate::channel_manifest::load_channel_local_meta(&state_dir, &cid);
            let manifest_opt = crate::channel_manifest::load_channel_manifest(&state_dir, &cid)
                .ok()
                .flatten();
            let name = if is_active {
                self.mesh_config.channel.clone()
            } else if let Some(ref m) = meta {
                m.name.clone()
            } else if let Some(ref man) = manifest_opt {
                man.channel_name.clone()
            } else {
                cid.clone()
            };
            let joined_at_unix = meta
                .as_ref()
                .map(|m| m.joined_at_unix)
                .filter(|t| *t > 0)
                .or(if is_active && self.mesh_config.updated_at_unix > 0 {
                    Some(self.mesh_config.updated_at_unix)
                } else {
                    None
                });
            let is_admin = manifest_opt.as_ref().is_some_and(|m| {
                crate::channel_manifest::is_local_admin(&state_dir, &cid, &self_node_id, m)
            });
            let manifest_summary = manifest_opt.as_ref().map(|m| m.summary());

            let mut installed = crate::plugin::list_plugin_names(
                &crate::mesh::channel_plugins_dir(&state_dir, &cid),
            );
            if is_active {
                for p in crate::plugin::list_plugin_names(&plugins_dir) {
                    if !installed.contains(&p) {
                        installed.push(p);
                    }
                }
            }
            installed.sort();
            installed.dedup();

            let mut plugins_map = serde_json::Map::new();
            for status in &managed_snapshot {
                if status.channel_id.eq_ignore_ascii_case(&cid) {
                    let mut info = crate::channel_manifest::discover_plugin_local_info(
                        &state_dir,
                        &plugins_dir,
                        &cid,
                        &status.name,
                        is_active,
                    );
                    if let Some(obj) = info.as_object_mut() {
                        obj.insert(
                            "data_dir".to_string(),
                            Value::String(status.data_dir.clone()),
                        );
                        if let Some(pid) = status.pid {
                            obj.insert("pid".to_string(), json!(pid));
                        }
                        obj.insert("running".to_string(), json!(status.running));
                    }
                    plugins_map.insert(status.name.clone(), info);
                }
            }
            for plugin_name in &installed {
                if plugins_map.contains_key(plugin_name) {
                    continue;
                }
                let data_dir = crate::mesh::channel_plugin_data_dir(&state_dir, &cid, plugin_name);
                if matches!(plugin_name.as_str(), "task" | "agent") || data_dir.is_dir() {
                    let info = crate::channel_manifest::discover_plugin_local_info(
                        &state_dir,
                        &plugins_dir,
                        &cid,
                        plugin_name,
                        is_active,
                    );
                    plugins_map.insert(plugin_name.clone(), info);
                }
            }

            let mut row = serde_json::Map::new();
            row.insert("channel_id".to_string(), Value::String(cid));
            row.insert("name".to_string(), Value::String(name));
            row.insert("active".to_string(), Value::Bool(is_active));
            if let Some(ts) = joined_at_unix {
                row.insert("joined_at_unix".to_string(), json!(ts));
            }
            row.insert(
                "peers".to_string(),
                json!(if is_active { active_peers } else { 0 }),
            );
            row.insert("is_admin".to_string(), Value::Bool(is_admin));
            row.insert(
                "manifest".to_string(),
                manifest_summary
                    .map(|s| serde_json::to_value(s).unwrap_or(Value::Null))
                    .unwrap_or(Value::Null),
            );
            row.insert("installed_plugins".to_string(), json!(installed));
            row.insert("plugins".to_string(), Value::Object(plugins_map));
            channel_rows.push(Value::Object(row));
        }

        json!({
            "schema": "dialtone.channels.v1",
            "node": self.node,
            "channels": channel_rows,
        })
    }

    /// What this node tells a peer's HUD that focuses it (`fetch.rs` `details`), and its own
    /// HUD: everything beats leave out. Its devices, full probe, processes with their status,
    /// services, rolling summary, store, full stats and transport.
    pub fn details_json(&self) -> Value {
        let me = self
            .nodes
            .iter()
            .find(|n| n.node_id == self.iroh_runtime.node_id);
        json!({
            "node_id": self.iroh_runtime.node_id,
            "devices": self.devices,
            "probe": self.probe,
            "processes": self.processes.iter().map(|p| {
                let mut p = p.clone();
                p.env.clear();
                p.args.clear();
                p
            }).collect::<Vec<_>>(),
            "service_endpoints": self.service_endpoints,
            "summary_stats": me.and_then(|m| m.summary_stats.clone()),
            "store": me.and_then(|m| m.store.clone()),
            "stats": self.stats,
            "iroh_transport": IrohTransportDiagnostics {
                identity_key_path: None,
                ..self.iroh_runtime.clone()
            },
            "os": me.map(|m| m.os.clone()),
            "arch": me.map(|m| m.arch.clone()),
        })
    }

    /// This node's own entry in `nodes`, found by NodeId (a peer may reuse our name).
    pub fn self_entry_mut(&mut self) -> Option<&mut Beat> {
        let id = self.iroh_runtime.node_id.clone();
        let name = self.node.clone();
        self.nodes.iter_mut().find(|n| {
            if id.is_empty() {
                n.node == name
            } else {
                n.node_id == id
            }
        })
    }

    /// Base node capabilities combined with dynamically advertised capability offers.
    pub fn advertised_capabilities(&self) -> Vec<String> {
        let mut caps = node_capabilities_for(&self.node);
        for offer in &self.capability_offers {
            if let Ok(c) = normalize_capability_name(&offer.capability) {
                if !caps.contains(&c) {
                    caps.push(c);
                }
            }
        }
        caps
    }

    pub fn capabilities_file_path(&self) -> PathBuf {
        self.store_dir
            .parent()
            .map(|p| p.join("capabilities.json"))
            .unwrap_or_else(|| default_state_dir().join("capabilities.json"))
    }

    pub fn sync_self_capabilities_into_beat(&mut self) {
        let caps = self.advertised_capabilities();
        let offers = self.capability_offers.clone();
        if let Some(self_beat) = self.self_entry_mut() {
            self_beat.capabilities = caps;
            self_beat.capability_offers = offers;
        }
    }

    pub fn upsert_capability_offers(
        &mut self,
        incoming: Vec<CapabilityOffer>,
        replace: bool,
    ) -> Result<Vec<CapabilityOffer>, String> {
        let mut normalized = Vec::with_capacity(incoming.len());
        for mut offer in incoming {
            offer.capability = normalize_capability_name(&offer.capability)?;
            if offer.endpoint.trim().is_empty() {
                if offer.plugin.trim().is_empty() {
                    offer.endpoint = format!("dialtone://{}", self.node);
                } else {
                    offer.endpoint = format!("dialtone://{}/{}", self.node, offer.plugin.trim());
                }
            }
            normalized.push(offer);
        }
        if replace {
            self.capability_offers = normalized;
        } else {
            for offer in normalized {
                if let Some(existing) = self
                    .capability_offers
                    .iter_mut()
                    .find(|o| o.capability == offer.capability)
                {
                    *existing = offer;
                } else {
                    self.capability_offers.push(offer);
                }
            }
        }
        self.capability_offers
            .sort_by(|a, b| a.capability.cmp(&b.capability));
        self.sync_self_capabilities_into_beat();
        let path = self.capabilities_file_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(raw) = serde_json::to_string_pretty(&self.capability_offers) {
            let _ = fs::write(&path, raw);
        }
        Ok(self.capability_offers.clone())
    }

    pub fn remove_capability_offer(
        &mut self,
        cap: Option<&str>,
        all: bool,
    ) -> Result<usize, String> {
        let before = self.capability_offers.len();
        if all {
            self.capability_offers.clear();
        } else if let Some(raw) = cap {
            let clean = normalize_capability_name(raw)?;
            self.capability_offers.retain(|o| o.capability != clean);
        } else {
            return Err("provide capability name or all=true".to_string());
        }
        let removed = before.saturating_sub(self.capability_offers.len());
        self.sync_self_capabilities_into_beat();
        let path = self.capabilities_file_path();
        if let Ok(raw) = serde_json::to_string_pretty(&self.capability_offers) {
            let _ = fs::write(&path, raw);
        }
        Ok(removed)
    }

    pub fn record_log(
        &mut self,
        service: &str,
        level: &str,
        stream: &str,
        message: impl Into<String>,
    ) {
        let next_cursor = self.logs.last().map(|l| l.cursor + 1).unwrap_or(1);
        self.logs.push(ServiceLogRecord {
            service: service.to_string(),
            level: level.to_string(),
            stream: stream.to_string(),
            cursor: next_cursor,
            message: message.into(),
            timestamp_unix: now_unix(),
        });
        if self.logs.len() > 256 {
            let drain = self.logs.len() - 256;
            self.logs.drain(0..drain);
        }
    }

    pub fn record_event(&mut self, kind: &str, severity: &str, message: impl Into<String>) {
        let now = now_unix();
        let next_idx = self.events.len() + 1;
        self.events.push(EventRecord {
            id: format!("evt-{now}-{next_idx}"),
            kind: kind.to_string(),
            severity: severity.to_string(),
            source: self.node.clone(),
            message: message.into(),
            timestamp_unix: now,
            test_session_id: "session-live".to_string(),
            daemon_owned: true,
        });
        if self.events.len() > 256 {
            let drain = self.events.len() - 256;
            self.events.drain(0..drain);
        }
    }

    pub fn refresh_live_alerts(&mut self) {
        let now = now_unix();
        let self_id = self.iroh_runtime.node_id.clone();
        let mut live_alerts = Vec::new();
        for peer in &mut self.nodes {
            let interval = peer.beat_interval_secs.max(1);
            let age = now.saturating_sub(peer.updated_at_unix);
            let is_self = !self_id.is_empty() && peer.node_id == self_id;
            let missed = if is_self {
                0
            } else {
                (age / interval).min(u32::MAX as u64) as u32
            };
            let status = if missed >= 3 {
                "offline"
            } else if missed >= 2 {
                "degraded"
            } else {
                "online"
            };
            match &mut peer.presence {
                Some(p) => {
                    p.missed_beats = missed;
                    p.status = status.to_string();
                    if p.first_seen_unix == 0 {
                        p.first_seen_unix = peer.updated_at_unix.max(now);
                    }
                    if p.last_beat_unix == 0 {
                        p.last_beat_unix = peer.updated_at_unix;
                    }
                }
                None => {
                    peer.presence = Some(crate::mesh::PeerPresence {
                        first_seen_unix: peer.updated_at_unix.max(now),
                        last_beat_unix: peer.updated_at_unix,
                        beat_count: 1,
                        missed_beats: missed,
                        status: status.to_string(),
                    });
                }
            }
            // Hysteresis: alert only after repeated (>= 3) missed beats so transient jitter never pages.
            if !is_self && missed >= 3 {
                live_alerts.push(AlertRecord {
                    id: format!("alert-{}-missed-beats", peer.node),
                    target_node: peer.node.clone(),
                    status: "active".to_string(),
                    severity: "warning".to_string(),
                    source: "beat_hysteresis".to_string(),
                    summary: format!(
                        "Node {} missed {} consecutive beats (last beat {}s ago)",
                        peer.node, missed, age
                    ),
                    stats_ref: format!("dialtone://{}/presence", peer.node),
                    last_seen_unix: now,
                    acknowledged_by: None,
                });
            }
            if let Some(ref summary) = peer.summary_stats {
                if summary.thrashing_detected {
                    live_alerts.push(AlertRecord {
                        id: format!("alert-{}-thrashing", peer.node),
                        target_node: peer.node.clone(),
                        status: "active".to_string(),
                        severity: "warning".to_string(),
                        source: "summary_beat".to_string(),
                        summary: format!(
                            "Node {} thrashing detected (score {:.1}): {}",
                            peer.node,
                            summary.thrashing_score,
                            summary.thrashing_reasons.join(", ")
                        ),
                        stats_ref: format!("dialtone://{}/stats/summary", peer.node),
                        last_seen_unix: now,
                        acknowledged_by: None,
                    });
                }
            }
            if let Some(pct) = peer.stats.disk_percent.filter(|p| *p >= 85.0) {
                live_alerts.push(AlertRecord {
                    id: format!("alert-{}-disk", peer.node),
                    target_node: peer.node.clone(),
                    status: "active".to_string(),
                    severity: "warning".to_string(),
                    source: "stats".to_string(),
                    summary: format!("Node {} disk usage high ({:.1}%)", peer.node, pct),
                    stats_ref: format!("dialtone://{}/stats/disk", peer.node),
                    last_seen_unix: now,
                    acknowledged_by: None,
                });
            }
            if let Some(pct) = peer.stats.cpu_percent.filter(|p| *p >= 85.0) {
                live_alerts.push(AlertRecord {
                    id: format!("alert-{}-cpu", peer.node),
                    target_node: peer.node.clone(),
                    status: "active".to_string(),
                    severity: "warning".to_string(),
                    source: "stats".to_string(),
                    summary: format!("Node {} CPU usage high ({:.1}%)", peer.node, pct),
                    stats_ref: format!("dialtone://{}/stats/cpu", peer.node),
                    last_seen_unix: now,
                    acknowledged_by: None,
                });
            }
            if let Some(pct) = peer.stats.mem_percent.filter(|p| *p >= 85.0) {
                live_alerts.push(AlertRecord {
                    id: format!("alert-{}-mem", peer.node),
                    target_node: peer.node.clone(),
                    status: "active".to_string(),
                    severity: "warning".to_string(),
                    source: "stats".to_string(),
                    summary: format!("Node {} memory usage high ({:.1}%)", peer.node, pct),
                    stats_ref: format!("dialtone://{}/stats/mem", peer.node),
                    last_seen_unix: now,
                    acknowledged_by: None,
                });
            }
        }
        if live_alerts.is_empty() {
            live_alerts.push(AlertRecord {
                id: format!("alert-{}-nominal", self.node),
                target_node: self.node.clone(),
                status: "active".to_string(),
                severity: "info".to_string(),
                source: "stats".to_string(),
                summary: format!(
                    "Node {} stats nominal (CPU {}, MEM {}, DISK {})",
                    self.node,
                    pct_or_unknown(self.stats.cpu_percent),
                    pct_or_unknown(self.stats.mem_percent),
                    pct_or_unknown(self.stats.disk_percent)
                ),
                stats_ref: format!("dialtone://{}/stats", self.node),
                last_seen_unix: now,
                acknowledged_by: None,
            });
        }
        self.alerts = live_alerts;
    }

    pub fn reconcile_processes(&mut self) {
        let mut started_logs = Vec::new();
        let listen_kv = format!("APP_LISTEN={}", self.listen);
        let sup_arc = self.supervisor.clone();
        if let Ok(mut sup) = sup_arc.lock() {
            for spec in self.processes.iter_mut() {
                if spec.name == PROBE_PROGRAM_NAME
                    && !spec.env.iter().any(|kv| kv.starts_with("APP_LISTEN="))
                {
                    spec.env.push(listen_kv.clone());
                }
                if std::path::Path::new(&spec.path).exists() {
                    let prev_pid = spec.pid;
                    let _ = sup.reconcile(std::slice::from_mut(spec));
                    if spec.desired_state == "running" && spec.pid.is_some() && spec.pid != prev_pid
                    {
                        let msg = format!(
                            "Supervised blob process '{}' active (digest={}, pid={}, path={})",
                            spec.name,
                            spec.digest,
                            spec.pid.unwrap_or(0),
                            spec.path
                        );
                        crate::dt_info!("[SUPERVISOR] {msg}");
                        started_logs.push((spec.name.clone(), msg));
                    }
                } else {
                    spec.pid = None;
                    spec.status = Some("missing_program".to_string());
                }
            }
        }
        for (svc, msg) in started_logs {
            self.record_log(&svc, "INFO", "supervisor", msg);
        }
        let procs_snapshot = self.processes.clone();
        let probe_snapshot = self.probe.clone();
        if let Some(self_beat) = self.self_entry_mut() {
            self_beat.processes = procs_snapshot;
            if probe_snapshot.is_some() {
                self_beat.probe = probe_snapshot;
            }
            if let Some(local_geo) = cached_local_public_ip_geo() {
                self_beat.geo_location = Some(local_geo);
            }
        }
        self.mesh_rtt_ms = build_mesh_rtt_matrix(&self.nodes);
    }

    /// Stop a process and forget it: drop its spec from the node state and `config.json`,
    /// and delete its staged program file when no other spec runs it. False if unknown.
    pub fn remove_process(&mut self, name: &str) -> bool {
        let in_config = self.mesh_config.processes.iter().any(|p| p.name == name);
        let Some(mut spec) = self
            .processes
            .iter()
            .position(|p| p.name == name)
            .map(|i| self.processes.remove(i))
            .or_else(|| {
                self.mesh_config
                    .processes
                    .iter()
                    .find(|p| p.name == name)
                    .cloned()
            })
        else {
            return false;
        };
        spec.desired_state = "removed".to_string();
        if let Ok(mut sup) = self.supervisor.lock() {
            let _ = sup.reconcile(std::slice::from_mut(&mut spec));
        }
        if in_config {
            self.mesh_config.processes.retain(|p| p.name != name);
            self.mesh_config.updated_at_unix = now_unix();
            let _ = save_mesh_config(&default_config_path(), &self.mesh_config);
        }
        let run_dir = self
            .store_dir
            .parent()
            .unwrap_or(&self.store_dir)
            .join("run");
        let staged = std::path::Path::new(&spec.path);
        if staged.starts_with(&run_dir) && !self.processes.iter().any(|p| p.path == spec.path) {
            let _ = fs::remove_file(staged);
        }
        let procs_snapshot = self.processes.clone();
        if let Some(me) = self.self_entry_mut() {
            me.processes = procs_snapshot;
        }
        self.record_log(
            "supervisor",
            "INFO",
            "stdout",
            format!("removed process '{name}'"),
        );
        true
    }

    /// Gather what a probe run needs (see `probe.rs`), keeping the probe program running.
    pub fn probe_inputs(&mut self, all: bool) -> crate::probe::ProbeInputs {
        let _ = ensure_probe_program(&self.blobs, &mut self.processes, None);
        self.reconcile_processes();
        let now = now_unix();
        let own_id = self.iroh_runtime.node_id.clone();
        let peers = self
            .nodes
            .iter()
            .filter(|n| n.node_id != own_id && n.node != self.node)
            .map(|n| crate::probe::PeerView {
                node: n.node.clone(),
                node_id: n.node_id.clone(),
                age_secs: now.saturating_sub(n.updated_at_unix),
                fresh_secs: crate::mesh::beat_fresh_secs(n),
                heard: n.heard,
                blob_ticket: None,
            })
            .collect();
        let expired = crate::probe::expired(&self.probe_blobs);
        self.probe_blobs.retain(|d| !expired.contains(d));
        let seeds = self
            .mesh_config
            .seeds
            .iter()
            .filter(|s| s.node_id != own_id)
            .count();
        crate::probe::ProbeInputs {
            build: self
                .installed_programs
                .iter()
                .find(|p| p.name == "dialtone")
                .map(|p| p.digest.clone())
                .unwrap_or_default(),
            node: self.node.clone(),
            node_id: own_id,
            cycle: self.probe.as_ref().map(|r| r.cycle + 1).unwrap_or(1),
            all,
            neighbors: self.gossip_neighbors.len(),
            blobs: self.blobs.clone(),
            store: self.store.clone(),
            peers,
            allowlist: self.mesh_config.allowlist.clone(),
            seeds,
            probe_program: self
                .processes
                .iter()
                .find(|p| p.name == PROBE_PROGRAM_NAME)
                .cloned(),
            expired_blobs: expired,
            lookup_modes: self.iroh_runtime.address_lookup_modes.clone(),
            config_path: crate::mesh::default_config_path(),
        }
    }

    /// Keep a probe report, publish it in this node's beats and log failed checks.
    pub fn record_probe(&mut self, report: &ProbeReport) {
        if !report.blob_digest.is_empty() {
            self.probe_blobs.push(report.blob_digest.clone());
        }
        for check in report.checks.iter().filter(|c| !c.ok) {
            self.record_log(
                "probe",
                "WARN",
                "stderr",
                format!(
                    "probe #{} {} failed: {}",
                    report.cycle, check.code, check.detail
                ),
            );
        }
        self.probe = Some(report.clone());
        if let Some(me) = self.self_entry_mut() {
            me.probe = Some(report.clone());
        }
    }

    pub fn new_live(
        node: &str,
        mode: &str,
        listen: &str,
        blobs: Blobs,
        iroh_runtime: IrohTransportDiagnostics,
    ) -> Self {
        let store_dir = blobs.dir().to_path_buf();
        let now = now_unix();
        let stats = sample_stats(node, iroh_runtime.bound_non_tailnet_ipv4.as_deref(), 1);
        let service_endpoints = vec![Service {
            name: "dialtone-control".to_string(),
            kind: "http-control-plane".to_string(),
            protocol: "http".to_string(),
            url: format!("http://{listen}"),
            listen: listen.to_string(),
            status: "running".to_string(),
            advertised_by: node.to_string(),
            role: mode.to_string(),
            mesh: "dialtone-iroh-gossip".to_string(),
            subjects: vec!["dialtone.iroh.beat.v1".to_string()],
        }];

        let persisted_offers: Vec<CapabilityOffer> = store_dir
            .parent()
            .map(|p| p.join("capabilities.json"))
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str::<Vec<CapabilityOffer>>(&raw).ok())
            .unwrap_or_default();
        let mut initial_caps = node_capabilities_for(node);
        for offer in &persisted_offers {
            if let Ok(c) = normalize_capability_name(&offer.capability) {
                if !initial_caps.contains(&c) {
                    initial_caps.push(c);
                }
            }
        }

        let self_beat = Beat {
            schema: "dialtone.iroh.beat.v1".to_string(),
            node: node.to_string(),
            node_id: iroh_runtime.node_id.clone(),
            ticket: format!("iroh-gossip-v1:{node}"),
            counter: 1,
            updated_at_unix: now,
            kind: "summary".to_string(),
            beat_interval_secs: BEAT_INTERVAL_SECS,
            summary_interval_secs: SUMMARY_INTERVAL_SECS,
            heard: 0,
            inventory_version: 0,
            peer_rtt_ms: std::collections::BTreeMap::new(),
            neighbors: Vec::new(),
            summary_stats: None,
            sent_unix_ms: 0,
            os: default_os(),
            arch: default_arch(),
            role: node_role_for(node),
            capabilities: initial_caps,
            capability_offers: persisted_offers.clone(),
            stats: stats.clone(),
            service_endpoints: service_endpoints.clone(),
            processes: Vec::new(),
            iroh_transport: iroh_runtime.clone(),
            observed_remote_addrs: Vec::new(),
            tailnet_used: false,
            devices: Vec::new(),
            route_metrics: None,
            presence: None,
            version: crate::update::running_version().to_string(),
            geo_location: cached_local_public_ip_geo(),
            probe: None,
            store: None,
        };

        let mut installed_programs = Vec::new();
        if let Ok(exe_path) = std::env::current_exe() {
            if let Ok(bytes) = fs::read(&exe_path) {
                let digest = crate::blob::digest_of(&bytes);
                installed_programs.push(InstalledProgram {
                    name: "dialtone".to_string(),
                    path: exe_path.to_string_lossy().to_string(),
                    digest,
                });
            }
        }

        let boot_stages = default_boot_stages(listen, &store_dir);
        let mesh_config = MeshConfig {
            node_name: Some(node.to_string()),
            listen_addr: Some(listen.to_string()),
            channel: DEFAULT_CHANNEL_NAME.to_string(),
            configured: false,
            secret_key: None,
            derived_keys: None,
            channel_fingerprint: "unconfigured".to_string(),
            invites: Vec::new(),
            seeds: Vec::new(),
            allowlist: Vec::new(),
            used_invite_nonces: Vec::new(),
            daemon_installed: false,
            daemon_service_path: None,
            processes: Vec::new(),
            managed_plugins: Vec::new(),
            require_exec_approval: false,
            updated_at_unix: now,
        };
        let api_token = load_or_create_api_token().unwrap_or_else(|_| "dtk-live-token".to_string());

        let mut st = Self {
            node: node.to_string(),
            mode: mode.to_string(),
            listen: listen.to_string(),
            api_token,
            store_dir,
            blobs,
            boot_stages,
            mesh_config,
            control_tx: None,
            store: None,
            supervisor: Arc::new(Mutex::new(Supervisor::new())),
            iroh_runtime,
            nodes: vec![self_beat],
            mesh_rtt_ms: std::collections::BTreeMap::new(),
            installed_programs,
            processes: Vec::new(),

            devices: Vec::new(),
            blob_fetches: Vec::new(),
            service_endpoints,
            capability_offers: persisted_offers,
            stats: stats.clone(),
            events: Vec::new(),
            logs: Vec::new(),
            alerts: Vec::new(),
            probe: None,
            probe_blobs: Vec::new(),
            net: Arc::default(),
            scores: Arc::default(),
            gossip_metrics: None,
            runtime: None,
            details_cache: HashMap::new(),
            gossip_neighbors: Vec::new(),
            probe_tx: None,
            links: None,
            joins: None,
            shell_manager: Arc::new(crate::shell::ShellManager::new(node.to_string())),
            channel_log: None,
            channel_log_tx: None,
            channel_kv: None,
            channel_kv_tx: None,
            channel_kv_sync_tx: None,
            manifest_tx: None,
            policy_guard: None,
            managed_plugins: Arc::new(Mutex::new(crate::plugin::ManagedPluginManager::new())),
            node_key: None,
            live_revoked: crate::mesh::LiveAllowlist::default(),
        };
        st.record_event(
            "mesh.boot",
            "info",
            format!(
                "dialtone live mesh daemon initialized on {} ({}/{}, {} cores, {} mem, {} disk)",
                node,
                default_os(),
                default_arch(),
                stats
                    .cpu_cores
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "?".to_string()),
                pct_or_unknown(stats.mem_percent),
                pct_or_unknown(stats.disk_percent)
            ),
        );
        st.record_log(
            "dialtone-daemon",
            "INFO",
            "stdout",
            format!(
                "started live stats & gossip runtime on http://{} (beat={}s, summary={}s, cpu={}, mem={}, disk={})",
                listen,
                BEAT_INTERVAL_SECS,
                SUMMARY_INTERVAL_SECS,
                pct_or_unknown(stats.cpu_percent),
                pct_or_unknown(stats.mem_percent),
                pct_or_unknown(stats.disk_percent)
            ),
        );
        st.refresh_live_alerts();
        st
    }
}

pub(crate) fn masked_mesh_config(cfg: &MeshConfig) -> MeshConfig {
    let mut c = cfg.clone();
    c.secret_key = None;
    c.derived_keys = None;
    c
}

/// Minimum length for a gateway listener Bearer token (`--gateway-token` / `DIALTONE_GATEWAY_TOKEN`).
pub const MIN_GATEWAY_TOKEN_LEN: usize = 16;

/// Validate that a read-only gateway token is configured and meets minimum length.
pub fn validate_gateway_token(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.len() < MIN_GATEWAY_TOKEN_LEN {
        return Err(format!(
            "gateway listener requires --gateway-token (or DIALTONE_GATEWAY_TOKEN / MESH_ORIGIN_TOKEN) with at least {MIN_GATEWAY_TOKEN_LEN} characters"
        ));
    }
    Ok(trimmed.to_string())
}

/// Read-only route allowlist exposed on the optional `--gateway-listen` origin listener
/// (consumed by dialtone.earth at the Cloudflare edge over a Cloudflare Tunnel).
pub fn is_allowed_gateway_route(path: &str) -> bool {
    matches!(
        path,
        "/api/mesh"
            | "/api/state"
            | "/api/details"
            | "/api/plugins"
            | "/api/shell/sessions"
            | "/api/blob"
            | "/api/processes"
            | "/api/probe"
            | "/api/net"
            | "/api/links"
    )
}

/// Sanitized `/api/state` projection for the read-only gateway listener:
/// strips `mesh_config` completely and trims recent logs/events/alerts/fetches.
pub fn sanitize_gateway_state(st: &NodeState) -> Value {
    let tail_events = &st.events[st.events.len().saturating_sub(25)..];
    let tail_alerts = &st.alerts[st.alerts.len().saturating_sub(25)..];
    let tail_fetches = &st.blob_fetches[st.blob_fetches.len().saturating_sub(25)..];
    json!({
        "node": st.node,
        "events": tail_events,
        "alerts": tail_alerts,
        "blob_fetches": tail_fetches,
        "probe": st.probe,
        "processes": st.processes,
        "stats": st.stats,
    })
}

const GATEWAY_HEADERS: &str =
    "Cache-Control: private, no-store\r\nX-Content-Type-Options: nosniff\r\n";

fn write_gateway_json<W: Write, T: Serialize>(
    stream: &mut W,
    status: u16,
    value: &T,
    head_only: bool,
) -> Result<(), String> {
    let body = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    write_response_with_headers(
        stream,
        status,
        "application/json; charset=utf-8",
        GATEWAY_HEADERS,
        &body,
        head_only,
    )
}

/// Serve the read-only Bearer-authenticated origin gateway listener (`--gateway-listen`).
/// Replaces external sidecar proxies (like Node `mesh-origin-bridge.mjs`) by natively
/// enforcing `GET`/`HEAD`-only, constant-time Bearer auth, route allowlisting, and
/// secret-stripped `/api/state`.
pub fn serve_gateway_http_blocking(
    listener: TcpListener,
    state: Arc<Mutex<NodeState>>,
    gateway_token: String,
    max_requests: Option<usize>,
) -> Result<(), String> {
    let token = Arc::new(validate_gateway_token(&gateway_token)?);
    let active_processes = Arc::new(AtomicUsize::new(0));
    let mut handled = 0usize;
    let mut join_handles = Vec::new();

    for stream in listener.incoming() {
        let mut stream = stream.map_err(|e| format!("accept gateway connection: {e}"))?;
        if active_processes.load(Ordering::SeqCst) >= MAX_CONCURRENT_HTTP_CONNECTIONS {
            let _ = write_gateway_json(
                &mut stream,
                503,
                &json!({ "error": "too many concurrent HTTP connections" }),
                false,
            );
            continue;
        }
        active_processes.fetch_add(1, Ordering::SeqCst);
        let state_clone = state.clone();
        let token_clone = token.clone();
        let active_clone = active_processes.clone();
        let process = thread::spawn(move || {
            let _ = handle_gateway_connection(stream, &state_clone, &token_clone);
            active_clone.fetch_sub(1, Ordering::SeqCst);
        });
        if max_requests.is_some() {
            join_handles.push(process);
        }
        handled += 1;
        if let Some(limit) = max_requests {
            if handled >= limit {
                break;
            }
        }
    }

    for h in join_handles {
        let _ = h.join();
    }
    Ok(())
}

fn handle_gateway_connection(
    mut stream: TcpStream,
    state: &Arc<Mutex<NodeState>>,
    gateway_token: &str,
) -> Result<(), String> {
    let _ = stream.set_read_timeout(Some(HTTP_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HTTP_IO_TIMEOUT));

    let req = match read_request(&mut stream) {
        Ok(Some(req)) => req,
        Ok(None) => return Ok(()),
        Err((status, msg)) => {
            return write_gateway_json(&mut stream, status, &json!({ "error": msg }), false)
        }
    };

    let head_only = req.method.eq_ignore_ascii_case("HEAD");
    if !req.method.eq_ignore_ascii_case("GET") && !head_only {
        return write_gateway_json(
            &mut stream,
            405,
            &json!({ "error": "Method not allowed; gateway listener is read-only" }),
            false,
        );
    }

    if let Err(err) = validate_bearer_token(&req.headers, gateway_token) {
        return write_gateway_json(&mut stream, 401, &json!({ "error": err }), head_only);
    }

    let path = req.path.as_str();
    if !is_allowed_gateway_route(path) {
        return write_gateway_json(
            &mut stream,
            404,
            &json!({ "error": "Route not allowlisted on gateway listener" }),
            head_only,
        );
    }

    if path == "/api/state" {
        let mut st = state.lock().map_err(|_| "state poisoned".to_string())?;
        st.reconcile_processes();
        let sanitized = sanitize_gateway_state(&st);
        drop(st);
        return write_gateway_json(&mut stream, 200, &sanitized, head_only);
    }

    let mut out = Vec::new();
    let routed = route_request(&mut out, "GET", path, &req.query, &req.headers, "", state);
    if let Some(split) = out.windows(4).position(|w| w == b"\r\n\r\n") {
        let head = &out[..split];
        let body = &out[split + 4..];
        let mut patched = Vec::with_capacity(head.len() + GATEWAY_HEADERS.len() + 4 + body.len());
        patched.extend_from_slice(head);
        patched.extend_from_slice(b"\r\n");
        patched.extend_from_slice(GATEWAY_HEADERS.as_bytes());
        patched.extend_from_slice(b"\r\n");
        if !head_only {
            patched.extend_from_slice(body);
        }
        stream.write_all(&patched).map_err(|e| e.to_string())?;
    } else {
        stream.write_all(&out).map_err(|e| e.to_string())?;
    }
    routed
}

pub fn serve_http_blocking(
    listener: TcpListener,
    state: Arc<Mutex<NodeState>>,
    max_requests: Option<usize>,
) -> Result<(), String> {
    let active_processes = Arc::new(AtomicUsize::new(0));
    let mut handled = 0usize;
    let mut join_handles = Vec::new();

    for stream in listener.incoming() {
        let mut stream = stream.map_err(|e| format!("accept connection: {e}"))?;
        if active_processes.load(Ordering::SeqCst) >= MAX_CONCURRENT_HTTP_CONNECTIONS {
            let _ = write_json(
                &mut stream,
                503,
                &json!({ "error": "too many concurrent HTTP connections" }),
            );
            continue;
        }
        active_processes.fetch_add(1, Ordering::SeqCst);
        let state_clone = state.clone();
        let active_clone = active_processes.clone();
        let process = thread::spawn(move || {
            let _ = handle_connection(stream, &state_clone);
            active_clone.fetch_sub(1, Ordering::SeqCst);
        });
        if max_requests.is_some() {
            join_handles.push(process);
        }
        handled += 1;
        if let Some(limit) = max_requests {
            if handled >= limit {
                break;
            }
        }
    }

    for h in join_handles {
        let _ = h.join();
    }
    Ok(())
}

/// Largest request head (request line + headers) the API accepts.
pub const MAX_HTTP_HEAD_BYTES: usize = 64 * 1024;
/// Most headers a request may carry.
pub const MAX_HTTP_HEADERS: usize = 64;

/// One parsed API request. Header names are lower-case; the query is percent-decoded.
struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: String,
}

type HttpError = (u16, String);

fn bad_request(msg: impl Into<String>) -> HttpError {
    (400, msg.into())
}

/// Read and parse one request with httparse. Rejects what the API never needs instead of
/// guessing: chunked or any other `Transfer-Encoding`, duplicate or conflicting
/// `Content-Length`, bodies cut short, non-UTF-8 bodies and oversize heads or bodies.
fn read_request<R: Read>(stream: &mut R) -> Result<Option<Request>, HttpError> {
    let mut buf = Vec::with_capacity(8192);
    let mut chunk = [0u8; 8192];
    loop {
        let mut header_slots = [httparse::EMPTY_HEADER; MAX_HTTP_HEADERS];
        let mut parsed = httparse::Request::new(&mut header_slots);
        let status = match parsed.parse(&buf) {
            Ok(status) => status,
            Err(httparse::Error::TooManyHeaders) => {
                return Err((431, format!("more than {MAX_HTTP_HEADERS} headers")))
            }
            Err(e) => return Err(bad_request(format!("malformed request: {e}"))),
        };
        if let httparse::Status::Complete(head_len) = status {
            if head_len > MAX_HTTP_HEAD_BYTES {
                return Err((431, "HTTP header exceeds 64 KiB limit".to_string()));
            }
            let method = parsed.method.unwrap_or("GET").to_string();
            let target = parsed.path.unwrap_or("/");
            let (path, query_str) = target.split_once('?').unwrap_or((target, ""));
            let path = path.to_string();
            let query = parse_query(query_str);

            let mut headers = HashMap::new();
            let mut content_length: Option<usize> = None;
            for h in parsed.headers.iter() {
                let name = h.name.to_ascii_lowercase();
                let value = std::str::from_utf8(h.value)
                    .map_err(|_| bad_request(format!("header {name} is not UTF-8")))?
                    .trim()
                    .to_string();
                match name.as_str() {
                    "transfer-encoding" => {
                        return Err((501, "Transfer-Encoding is not supported".to_string()))
                    }
                    "content-length" => {
                        let n = value
                            .parse::<usize>()
                            .map_err(|_| bad_request("invalid Content-Length"))?;
                        if content_length.is_some_and(|prev| prev != n) {
                            return Err(bad_request("conflicting Content-Length headers"));
                        }
                        content_length = Some(n);
                    }
                    _ => {}
                }
                headers.insert(name, value);
            }

            let content_length = content_length.unwrap_or(0);
            if content_length > MAX_HTTP_BODY_BYTES {
                return Err((
                    413,
                    format!(
                        "HTTP request body exceeds maximum size of {MAX_HTTP_BODY_BYTES} bytes"
                    ),
                ));
            }
            let mut body = buf.split_off(head_len);
            while body.len() < content_length {
                let to_read = (content_length - body.len()).min(chunk.len());
                let n = stream
                    .read(&mut chunk[..to_read])
                    .map_err(|e| bad_request(e.to_string()))?;
                if n == 0 {
                    return Err(bad_request("request body shorter than Content-Length"));
                }
                body.extend_from_slice(&chunk[..n]);
            }
            body.truncate(content_length);
            let body = String::from_utf8(body).map_err(|_| bad_request("body is not UTF-8"))?;
            return Ok(Some(Request {
                method,
                path,
                query,
                headers,
                body,
            }));
        }

        if buf.len() >= MAX_HTTP_HEAD_BYTES {
            return Err((431, "HTTP header exceeds 64 KiB limit".to_string()));
        }
        let n = stream
            .read(&mut chunk)
            .map_err(|e| bad_request(e.to_string()))?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(bad_request("connection closed mid-request"));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn handle_connection(mut stream: TcpStream, state: &Arc<Mutex<NodeState>>) -> Result<(), String> {
    let _ = stream.set_read_timeout(Some(HTTP_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HTTP_IO_TIMEOUT));

    let req = match read_request(&mut stream) {
        Ok(Some(req)) => req,
        Ok(None) => return Ok(()),
        Err((status, msg)) => return write_json(&mut stream, status, &json!({ "error": msg })),
    };
    let (method, path) = (req.method.as_str(), req.path.as_str());

    if let Err(err) = validate_local_http_request(method, &req.headers) {
        return write_json(&mut stream, 403, &json!({ "error": err }));
    }

    // The HUD's static files need no node state.
    if method.eq_ignore_ascii_case("GET") {
        if let Some((content_type, body, cache)) = crate::hud::hud_asset(path) {
            let headers = format!("Cache-Control: {cache}\r\nX-Content-Type-Options: nosniff\r\n");
            return write_response_with_headers(
                &mut stream,
                200,
                content_type,
                &headers,
                &body,
                false,
            );
        }
    }

    if method.eq_ignore_ascii_case("POST") && path == "/api/exec/stream" {
        return handle_exec_stream(&mut stream, &req.headers, &req.body, state);
    }

    // Routes write their response into a buffer while they hold the node-state lock; the
    // socket write happens after the lock is released, so a slow client never stalls the mesh.
    let mut out = Vec::new();
    let routed = route_request(
        &mut out,
        method,
        path,
        &req.query,
        &req.headers,
        &req.body,
        state,
    );
    stream.write_all(&out).map_err(|e| e.to_string())?;
    routed
}

fn handle_exec_stream(
    stream: &mut TcpStream,
    headers: &HashMap<String, String>,
    body_part: &str,
    state: &Arc<Mutex<NodeState>>,
) -> Result<(), String> {
    let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
    let str_field = |k: &str| {
        parsed
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };

    let (self_node, is_local, peer, runtime, endpoint) = {
        let mut st = state.lock().map_err(|_| "state poisoned".to_string())?;
        if let Err(err) = validate_bearer_token(headers, &st.api_token) {
            return write_json(stream, 401, &json!({ "error": err }));
        }
        let now = now_unix();
        if let Some(self_beat) = st.self_entry_mut() {
            self_beat.updated_at_unix = now;
        }
        prune_stale_peers(&mut st.nodes, now, DEFAULT_PEER_TTL_SECS);

        let target = str_field("node").trim().to_string();
        let self_node = st.node.clone();
        let own_id = st.iroh_runtime.node_id.clone();
        let is_local = target.is_empty()
            || target.eq_ignore_ascii_case("local")
            || target.eq_ignore_ascii_case("self")
            || target == self_node
            || (!own_id.is_empty() && target == own_id);
        let peer = if is_local {
            None
        } else {
            st.nodes
                .iter()
                .find(|n| n.node == target || n.node_id == target)
                .map(|n| n.node_id.clone())
        };
        let runtime = st.runtime.clone();
        let endpoint = st.store.as_ref().map(|s| s.endpoint.clone());
        (self_node, is_local, peer, runtime, endpoint)
    };

    let command = str_field("command");
    if command.trim().is_empty() {
        return write_json(stream, 400, &json!({ "error": "command is required" }));
    }
    let shell = match crate::exec::Shell::parse(&str_field("shell")) {
        Ok(s) => s,
        Err(err) => return write_json(stream, 400, &json!({ "error": err })),
    };
    let cwd = parsed
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let timeout_secs = parsed.get("timeout_secs").and_then(Value::as_u64);
    let admin = parsed
        .get("admin")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let admin_lease: Option<crate::admin_lease::AdminLease> = parsed
        .get("admin_lease")
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let req = crate::exec::ExecRequest {
        shell,
        command,
        cwd,
        timeout_secs,
        admin,
        admin_lease,
    };

    let write_ndjson_header = |s: &mut TcpStream| -> bool {
        let _ = s.set_nodelay(true);
        let _ = s.set_write_timeout(None);
        let hdr = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
        s.write_all(hdr.as_bytes()).is_ok() && s.flush().is_ok()
    };
    let write_ev = |s: &mut TcpStream, ev: &crate::exec::ExecStreamEvent| -> bool {
        let Ok(mut line) = serde_json::to_vec(ev) else {
            return true;
        };
        line.push(b'\n');
        s.write_all(&line).is_ok() && s.flush().is_ok()
    };

    if is_local {
        if !write_ndjson_header(stream) {
            return Ok(());
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let node_copy = self_node.clone();
        let handle = std::thread::spawn(move || {
            crate::exec::run_local_streaming(&node_copy, &req, tx);
        });
        while let Some(ev) = rx.blocking_recv() {
            if !write_ev(stream, &ev) {
                break;
            }
        }
        let _ = handle.join();
        return Ok(());
    }

    let target = str_field("node").trim().to_string();
    let Some(peer_str) = peer else {
        return write_json(
            stream,
            404,
            &json!({ "error": format!("no node '{target}' in the mesh") }),
        );
    };
    let Ok(peer_id) = peer_str.parse::<iroh::EndpointId>() else {
        return write_json(stream, 400, &json!({ "error": "invalid peer node_id" }));
    };
    let (Some(rt), Some(ep)) = (runtime, endpoint) else {
        return write_json(stream, 503, &json!({ "error": "node not running" }));
    };
    if !write_ndjson_header(stream) {
        return Ok(());
    }
    let mut saw_error_event = false;
    let res = rt.block_on(crate::exec::remote_stream(&ep, peer_id, &req, |ev| {
        if matches!(ev, crate::exec::ExecStreamEvent::Error { .. }) {
            saw_error_event = true;
        }
        let _ = write_ev(stream, ev);
    }));
    if let Err(err) = res {
        if !saw_error_event {
            let _ = write_ev(stream, &crate::exec::ExecStreamEvent::Error { error: err });
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn route_request(
    mut stream: &mut Vec<u8>,
    method: &str,
    path: &str,
    query: &HashMap<String, String>,
    headers: &HashMap<String, String>,
    body_part: &str,
    state: &Arc<Mutex<NodeState>>,
) -> Result<(), String> {
    let mut st = state.lock().map_err(|_| "state poisoned".to_string())?;
    if method.eq_ignore_ascii_case("POST") {
        if let Err(err) = validate_bearer_token(headers, &st.api_token) {
            return write_json(&mut stream, 401, &json!({ "error": err }));
        }
    }
    let now = now_unix();
    if let Some(self_beat) = st.self_entry_mut() {
        self_beat.updated_at_unix = now;
    }
    prune_stale_peers(&mut st.nodes, now, DEFAULT_PEER_TTL_SECS);

    match (method, path) {
        ("GET", "/") => {
            st.reconcile_processes();
            let nonce = crate::hex_encode(&iroh::SecretKey::generate().to_bytes()[..16]);
            let html = render_hud(&st, query.get("peer-id").map(String::as_str), &nonce);
            write_response_with_headers(
                &mut stream,
                200,
                "text/html; charset=utf-8",
                &hud_security_headers(&nonce),
                html.as_bytes(),
                false,
            )
        }
        ("GET", "/health") => {
            let body = json!({
                "status": "ok",
                "node": st.node,
                "mode": st.mode,
                "listen": st.listen,
                "local_url": format!("http://{}", st.listen),
                "peers": st.nodes.len(),
                "boot_stages": st.boot_stages,
                "mesh_config": masked_mesh_config(&st.mesh_config)
            });
            write_json(&mut stream, 200, &body)
        }
        ("GET", "/api/boot-status") | ("GET", "/api/config") => {
            let body = json!({
                "schema": "dialtone.boot_status.v1",
                "node": st.node,
                "mode": st.mode,
                "listen": st.listen,
                "local_url": format!("http://{}", st.listen),
                "store_dir": st.store_dir,
                "boot_stages": st.boot_stages,
                "mesh_config": masked_mesh_config(&st.mesh_config),
                "iroh_runtime": st.iroh_runtime
            });
            write_json(&mut stream, 200, &body)
        }
        ("POST", "/api/mesh/join") => {
            let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
            let channel = normalize_channel_name(parsed.get("channel").and_then(Value::as_str));
            let raw_secret = parsed
                .get("secret")
                .or_else(|| parsed.get("channel_secret"))
                .or_else(|| parsed.get("secret_key"))
                .or_else(|| parsed.get("secret"))
                .or_else(|| parsed.get("key"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let raw_ticket = parsed
                .get("invite")
                .or_else(|| parsed.get("ticket"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let new_node_name = parsed
                .get("node")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);

            let validated_secret = match validate_secret(&raw_secret) {
                Ok(p) => p,
                Err(err) => {
                    return write_json(&mut stream, 400, &json!({ "error": err }));
                }
            };

            if let Some(ref nn) = new_node_name {
                st.node = nn.clone();
            }

            let keys = st.mesh_config.apply_secret(&channel, &validated_secret);
            let fp = keys.fingerprint();
            let topic_id = keys.topic_id;

            if raw_ticket.starts_with(crate::mesh::INVITE_PREFIX) {
                let parsed_invite = match raw_ticket.parse::<crate::mesh::Invite>() {
                    Ok(inv) => inv,
                    Err(err) => return write_json(&mut stream, 400, &json!({ "error": err })),
                };
                let self_ep = st.iroh_runtime.node_id.clone();
                if let Err(err) = crate::mesh::redeem_invite(
                    &parsed_invite,
                    &keys,
                    &self_ep,
                    now,
                    &mut st.mesh_config,
                ) {
                    return write_json(&mut stream, 400, &json!({ "error": err }));
                }
            } else if !raw_ticket.is_empty() && !st.mesh_config.invites.contains(&raw_ticket) {
                st.mesh_config.invites.push(raw_ticket.clone());
            }

            let tickets = st.mesh_config.invites.clone();
            st.mesh_config.node_name = Some(st.node.clone());
            st.mesh_config.listen_addr = Some(st.listen.clone());
            st.mesh_config.updated_at_unix = now;
            let _ = save_mesh_config(&default_config_path(), &st.mesh_config);
            let _ = crate::channel_manifest::ensure_channel_local_meta(
                &st.state_dir(),
                &fp,
                &channel,
                now,
            );

            if let Some(stage5) = st.boot_stages.iter_mut().find(|s| s.step == 5) {
                stage5.status = "ready".to_string();
                stage5.detail = format!("Joined secret-protected channel '{}' ({fp})", channel);
                stage5.updated_at_unix = now;
            }

            let node_src = st.node.clone();
            st.events.push(EventRecord {
                id: format!("evt-join-{now}"),
                kind: "mesh.join".to_string(),
                severity: "info".to_string(),
                source: node_src,
                message: format!(
                    "Joined secret-protected gossip channel '{}' ({fp})",
                    channel
                ),
                timestamp_unix: now,
                test_session_id: "session-live".to_string(),
                daemon_owned: true,
            });

            if let Some(tx) = &st.control_tx {
                let _ = tx.send(MeshControlCommand::JoinMesh {
                    channel: channel.clone(),
                    keys,
                    invites: tickets,
                    node_name: new_node_name,
                });
            }

            crate::dt_info!(
                "[MESH-CONFIG] Node '{}' joined channel '{}' ({}) (topic={})",
                st.node,
                channel,
                fp,
                topic_id
            );

            let resp = json!({
                "status": "joined",
                "node": st.node,
                "channel": channel,
                "channel_fingerprint": fp,
                "topic_id": topic_id.to_string(),
                "configured": true,
                "local_url": format!("http://{}", st.listen),
                "boot_stages": st.boot_stages
            });
            write_json(&mut stream, 200, &resp)
        }
        ("POST", "/api/daemon/install") => {
            match install_persistent_os_daemon(
                &st.node,
                &st.listen,
                st.mesh_config.secret_key.as_deref(),
            ) {
                Ok(report) => {
                    st.mesh_config.daemon_installed = true;
                    st.mesh_config.daemon_service_path = Some(report.service_unit_path.clone());
                    st.mesh_config.updated_at_unix = now;
                    let _ = save_mesh_config(&default_config_path(), &st.mesh_config);
                    crate::dt_info!(
                        "[DAEMON-INSTALL] Installed persistent OS daemon for '{}': {}",
                        st.node,
                        report.instructions
                    );
                    write_json(&mut stream, 200, &report)
                }
                Err(err) => write_json(&mut stream, 400, &json!({ "error": err })),
            }
        }
        ("GET", "/api/state") => {
            st.reconcile_processes();
            let mut projected = st.clone();
            projected.mesh_config = masked_mesh_config(&st.mesh_config);
            write_json(&mut stream, 200, &projected)
        }
        ("GET", "/api/net") => {
            // Bytes on the wire (iroh's socket counters) and gossip messages, since boot.
            let socket = st.store.as_ref().map(|s| {
                let m = &s.endpoint.metrics().socket;
                json!({
                    "bytes_out": m.send_ipv4.get() + m.send_ipv6.get() + m.send_relay.get(),
                    "bytes_in": m.recv_data_ipv4.get() + m.recv_data_ipv6.get() + m.recv_data_relay.get(),
                    "conns_opened": m.num_conns_opened.get(),
                    "conns_closed": m.num_conns_closed.get(),
                })
            });
            let body = json!({
                "node": st.node,
                "nodes_known": st.nodes.len(),
                "socket": socket,
                "gossip": st.net.snapshot(),
                "scores": st.scores.lock().map(|s| s.snapshot()).unwrap_or_default(),
                // Every gossip frame, duplicates and control messages (Plumtree IHave /
                // Graft / Prune, HyParView) included.
                "gossip_wire": st.gossip_metrics.as_ref().map(|m| json!({
                    "data_recv": m.msgs_data_recv.get(),
                    "data_recv_bytes": m.msgs_data_recv_size.get(),
                    "data_sent": m.msgs_data_sent.get(),
                    "data_sent_bytes": m.msgs_data_sent_size.get(),
                    "ctrl_recv": m.msgs_ctrl_recv.get(),
                    "ctrl_recv_bytes": m.msgs_ctrl_recv_size.get(),
                    "ctrl_sent": m.msgs_ctrl_sent.get(),
                    "ctrl_sent_bytes": m.msgs_ctrl_sent_size.get(),
                })),
            });
            write_json(&mut stream, 200, &body)
        }
        ("GET", "/api/details") => {
            // The focused node's details (`NodeState::details_json`): this node's own, or fetched from the
            // peer and kept for `DETAILS_TTL_SECS` (the HUD asks every few seconds).
            let node_id = query.get("node_id").cloned().unwrap_or_default();
            let own = st.iroh_runtime.node_id.clone();
            if node_id.is_empty() || node_id == own {
                let body = st.details_json();
                return write_json(&mut stream, 200, &body);
            }
            let now = now_unix();
            if let Some((cached, at)) = st.details_cache.get(&node_id) {
                if now.saturating_sub(*at) < DETAILS_TTL_SECS {
                    return write_json(&mut stream, 200, cached);
                }
            }
            let Ok(peer) = node_id.parse::<iroh::EndpointId>() else {
                return write_json(&mut stream, 400, &json!({ "error": "invalid node_id" }));
            };
            if !st.nodes.iter().any(|n| n.node_id == node_id) {
                return write_json(&mut stream, 404, &json!({ "error": "not in the mesh" }));
            }
            let (Some(runtime), Some(endpoint)) = (
                st.runtime.clone(),
                st.store.as_ref().map(|s| s.endpoint.clone()),
            ) else {
                return write_json(&mut stream, 503, &json!({ "error": "node not running" }));
            };
            let scores = st.scores.clone();
            drop(st);
            let fetched = runtime.block_on(crate::fetch::details(
                &endpoint,
                peer,
                std::time::Duration::from_secs(5),
            ));
            if let Ok(mut s) = scores.lock() {
                s.fetched(peer, fetched.as_ref().err().map(String::as_str));
            }
            match fetched {
                Ok(details) => {
                    if let Ok(mut st) = state.lock() {
                        st.details_cache.insert(node_id, (details.clone(), now));
                    }
                    write_json(&mut stream, 200, &details)
                }
                Err(err) => write_json(&mut stream, 502, &json!({ "error": err })),
            }
        }
        ("POST", "/api/restart") => {
            // The node exits with EXIT_RESTART after answering; its service (systemd, launchd,
            // the Windows loop or its own restart loop) starts it again, on whatever binary is at its path now.
            drop(st);
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(500));
                crate::update::request_restart();
            });
            write_json(&mut stream, 200, &json!({ "status": "restarting" }))
        }
        ("POST", "/api/invites") => {
            let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
            let ttl = parsed
                .get("ttl_secs")
                .and_then(Value::as_u64)
                .unwrap_or(86_400);
            let expected_channel = parsed
                .get("channel")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let expected_channel_id = parsed
                .get("channel_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let Some(joins) = st.joins.clone() else {
                return write_json(&mut stream, 503, &json!({ "error": "node not running" }));
            };
            let now = now_unix();
            let live_peer_ids: std::collections::HashSet<String> = st
                .nodes
                .iter()
                .filter(|n| {
                    now.saturating_sub(n.updated_at_unix) <= crate::mesh::DEFAULT_PEER_TTL_SECS
                })
                .map(|n| n.node_id.clone())
                .collect();
            drop(st);
            match joins
                .mint_checked(
                    ttl,
                    expected_channel.as_deref(),
                    expected_channel_id.as_deref(),
                    &live_peer_ids,
                )
                .and_then(|minted| Ok((minted.invite.to_text()?, minted)))
            {
                Ok((text, minted)) => write_json(
                    &mut stream,
                    200,
                    &json!({
                        "invite": text,
                        "channel": minted.invite.channel,
                        "channel_id": minted.channel_id,
                        "expires_at_unix": minted.invite.expires_at_unix,
                        "seeds": minted.invite.seeds.iter().map(|s| s.node_id.clone()).collect::<Vec<_>>(),
                        "warnings": minted.warnings,
                    }),
                ),
                Err(err) => {
                    let status = if err.contains("mismatch") { 409 } else { 400 };
                    write_json(&mut stream, status, &json!({ "error": err }))
                }
            }
        }
        ("POST", "/api/exec") => {
            let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
            let str_field = |k: &str| {
                parsed
                    .get(k)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            };
            let command = str_field("command");
            if command.trim().is_empty() {
                return write_json(&mut stream, 400, &json!({ "error": "command is required" }));
            }
            let shell = match crate::exec::Shell::parse(&str_field("shell")) {
                Ok(s) => s,
                Err(err) => return write_json(&mut stream, 400, &json!({ "error": err })),
            };
            let cwd = parsed
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let timeout_secs = parsed.get("timeout_secs").and_then(Value::as_u64);
            let admin = parsed
                .get("admin")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let admin_lease: Option<crate::admin_lease::AdminLease> = parsed
                .get("admin_lease")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            let req = crate::exec::ExecRequest {
                shell,
                command,
                cwd,
                timeout_secs,
                admin,
                admin_lease,
            };

            let target = str_field("node").trim().to_string();
            let self_node = st.node.clone();
            let own_id = st.iroh_runtime.node_id.clone();
            let is_local = target.is_empty()
                || target.eq_ignore_ascii_case("local")
                || target.eq_ignore_ascii_case("self")
                || target == self_node
                || (!own_id.is_empty() && target == own_id);

            let runtime = st.runtime.clone();
            if is_local {
                drop(st);
                let result = match runtime {
                    Some(rt) => rt.block_on(crate::exec::run_local(&self_node, &req)),
                    None => crate::exec::run_local_sync(&self_node, &req),
                };
                return match result {
                    Ok(resp) => write_json(&mut stream, 200, &resp),
                    Err(err) => write_json(&mut stream, 400, &json!({ "error": err })),
                };
            }

            let peer = st
                .nodes
                .iter()
                .find(|n| n.node == target || n.node_id == target)
                .map(|n| n.node_id.clone());
            let endpoint = st.store.as_ref().map(|s| s.endpoint.clone());
            drop(st);
            let Some(peer_str) = peer else {
                return write_json(
                    &mut stream,
                    404,
                    &json!({ "error": format!("no node '{target}' in the mesh") }),
                );
            };
            let Ok(peer_id) = peer_str.parse::<iroh::EndpointId>() else {
                return write_json(
                    &mut stream,
                    400,
                    &json!({ "error": "invalid peer node_id" }),
                );
            };
            let (Some(rt), Some(ep)) = (runtime, endpoint) else {
                return write_json(&mut stream, 503, &json!({ "error": "node not running" }));
            };
            match rt.block_on(crate::exec::remote(&ep, peer_id, &req)) {
                Ok(resp) => write_json(&mut stream, 200, &resp),
                Err(err) => write_json(&mut stream, 502, &json!({ "error": err })),
            }
        }
        ("GET", "/api/plugins") => {
            let blobs = st.blobs.clone();
            let plugins_dir = crate::plugin::plugins_dir_for_store(&st.store_dir);
            drop(st);
            match crate::plugin::list_installed_plugins(&blobs, &plugins_dir) {
                Ok(plugins) => write_json(&mut stream, 200, &json!({ "plugins": plugins })),
                Err(err) => write_json(&mut stream, 500, &json!({ "error": err })),
            }
        }
        ("GET", "/api/shell/sessions") => {
            let node = st.node.clone();
            let blobs = st.blobs.clone();
            let plugins_dir = crate::plugin::plugins_dir_for_store(&st.store_dir);
            let mgr = st.shell_manager.clone();
            drop(st);
            let installed = crate::plugin::is_plugin_installed_and_verified(
                &blobs,
                &plugins_dir,
                crate::plugin::SHELL_PLUGIN_NAME,
            );
            let sessions = if installed {
                mgr.list_sessions_with_plugin(&blobs, &plugins_dir)
            } else {
                Vec::new()
            };
            write_json(
                &mut stream,
                200,
                &json!({
                    "node": node,
                    "plugin_installed": installed,
                    "sessions": sessions,
                }),
            )
        }
        ("POST", "/api/plugins/install") => {
            let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
            let name = parsed
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let ticket = parsed
                .get("ticket")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let file = parsed
                .get("file")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let repo = parsed
                .get("repo")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let force = parsed
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let blobs = st.blobs.clone();
            let store = st.store.clone();
            let plugins_dir = crate::plugin::plugins_dir_for_store(&st.store_dir);
            let state_dir = st.state_dir();
            let active_cid = st.active_channel_id();
            if let Err(err) = st.check_plugin_policy(&name, None, None) {
                return write_json(&mut stream, 403, &json!({ "error": err }));
            }
            drop(st);

            let res = if let Some(ticket_uri) = ticket {
                match store {
                    Some(bridge) => crate::plugin::install_plugin_from_ticket(
                        &bridge,
                        &plugins_dir,
                        &name,
                        &ticket_uri,
                        force,
                    ),
                    None => Err("node store not ready for peer ticket pull".to_string()),
                }
            } else if let Some(file_path) = file {
                crate::plugin::install_plugin_from_file_with_repo(
                    &blobs,
                    &plugins_dir,
                    &name,
                    std::path::Path::new(&file_path),
                    repo.as_deref(),
                )
            } else if let Some(repo_slug) = repo {
                crate::plugin::install_plugin_from_repo(&blobs, &plugins_dir, &name, &repo_slug)
            } else {
                crate::plugin::install_plugin_default(&blobs, &plugins_dir, &name)
            };
            match res {
                Ok(manifest) => {
                    if let Err(err) = crate::channel_manifest::check_plugin_allowed(
                        &state_dir,
                        active_cid.as_deref(),
                        &manifest.name,
                        Some(&manifest.version),
                        Some(&manifest.blob_digest),
                    ) {
                        let _ =
                            crate::plugin::remove_installed_plugin(&plugins_dir, &manifest.name);
                        return write_json(&mut stream, 403, &json!({ "error": err }));
                    }
                    write_json(&mut stream, 200, &manifest)
                }
                Err(err) => write_json(&mut stream, 400, &json!({ "error": err })),
            }
        }
        ("POST", "/api/plugins/share") => {
            let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
            let name = parsed
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let store = st.store.clone();
            let plugins_dir = crate::plugin::plugins_dir_for_store(&st.store_dir);
            drop(st);
            let Some(bridge) = store else {
                return write_json(&mut stream, 503, &json!({ "error": "node not running" }));
            };
            match crate::plugin::share_installed_plugin(&bridge, &plugins_dir, &name) {
                Ok(report) => write_json(&mut stream, 200, &report),
                Err(err) => write_json(&mut stream, 400, &json!({ "error": err })),
            }
        }
        ("POST", "/api/plugins/remove") => {
            let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
            let name = parsed
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let plugins_dir = crate::plugin::plugins_dir_for_store(&st.store_dir);
            drop(st);
            match crate::plugin::remove_installed_plugin(&plugins_dir, &name) {
                Ok(()) => write_json(
                    &mut stream,
                    200,
                    &json!({ "status": "removed", "name": name }),
                ),
                Err(err) => write_json(&mut stream, 400, &json!({ "error": err })),
            }
        }
        ("POST", "/api/shell") => {
            let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
            let target = parsed
                .get("node")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let req_val = parsed.get("request").cloned().unwrap_or_else(|| json!({}));
            let req: crate::shell::ShellRequest = match serde_json::from_value(req_val) {
                Ok(r) => r,
                Err(err) => {
                    return write_json(
                        &mut stream,
                        400,
                        &json!({ "error": format!("invalid shell request: {err}") }),
                    );
                }
            };

            let self_node = st.node.clone();
            let own_id = st.iroh_runtime.node_id.clone();
            let is_local = target.is_empty()
                || target.eq_ignore_ascii_case("local")
                || target.eq_ignore_ascii_case("self")
                || target == self_node
                || (!own_id.is_empty() && target == own_id);

            let runtime = st.runtime.clone();
            if is_local {
                if let Err(err) =
                    st.check_plugin_policy(crate::plugin::SHELL_PLUGIN_NAME, None, None)
                {
                    return write_json(&mut stream, 403, &json!({ "error": err }));
                }
                let blobs = st.blobs.clone();
                let plugins_dir = crate::plugin::plugins_dir_for_store(&st.store_dir);
                let mgr = st.shell_manager.clone();
                drop(st);
                let resp = mgr.handle_with_plugin(&blobs, &plugins_dir, req);
                return match resp {
                    crate::shell::ShellResponse::Error { error } => {
                        write_json(&mut stream, 400, &json!({ "error": error }))
                    }
                    other => write_json(&mut stream, 200, &other),
                };
            }

            let peer = st
                .nodes
                .iter()
                .find(|n| n.node == target || n.node_id == target)
                .map(|n| n.node_id.clone());
            let endpoint = st.store.as_ref().map(|s| s.endpoint.clone());
            drop(st);
            let Some(peer_str) = peer else {
                return write_json(
                    &mut stream,
                    404,
                    &json!({ "error": format!("no node '{target}' in the mesh") }),
                );
            };
            let Ok(peer_id) = peer_str.parse::<iroh::EndpointId>() else {
                return write_json(
                    &mut stream,
                    400,
                    &json!({ "error": "invalid peer node_id" }),
                );
            };
            let (Some(rt), Some(ep)) = (runtime, endpoint) else {
                return write_json(&mut stream, 503, &json!({ "error": "node not running" }));
            };
            match rt.block_on(crate::shell::remote_shell(&ep, peer_id, &req)) {
                Ok(crate::shell::ShellResponse::Error { error }) => {
                    write_json(&mut stream, 400, &json!({ "error": error }))
                }
                Ok(resp) => write_json(&mut stream, 200, &resp),
                Err(err) => write_json(&mut stream, 502, &json!({ "error": err })),
            }
        }
        ("GET", "/api/links") => match st.links.clone() {
            Some(links) => {
                drop(st);
                write_json(&mut stream, 200, &links.status())
            }
            None => write_json(&mut stream, 503, &json!({ "error": "node not running" })),
        },
        ("POST", "/api/links/export")
        | ("POST", "/api/links/import")
        | ("POST", "/api/links/close") => {
            // Direct links for live media (`link.rs`): offer a source, open a peer's, or close.
            let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
            let text = |k: &str| {
                parsed
                    .get(k)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string()
            };
            let Some(links) = st.links.clone() else {
                return write_json(&mut stream, 503, &json!({ "error": "node not running" }));
            };
            let target = || -> Result<(crate::link::LinkKind, std::net::SocketAddr), String> {
                let (kind, raw) = match (text("udp"), text("tcp")) {
                    (u, t) if !u.is_empty() && t.is_empty() => (crate::link::LinkKind::Udp, u),
                    (u, t) if u.is_empty() && !t.is_empty() => (crate::link::LinkKind::Tcp, t),
                    _ => return Err("give exactly one of udp or tcp (an ip:port)".to_string()),
                };
                let addr = raw
                    .parse()
                    .map_err(|e| format!("invalid address '{raw}': {e}"))?;
                Ok((kind, addr))
            };
            let result = match path {
                "/api/links/export" => {
                    drop(st);
                    target().and_then(|(kind, addr)| {
                        links.export(&text("name"), kind, addr)?;
                        Ok(json!({ "status": "exported", "name": text("name") }))
                    })
                }
                "/api/links/import" => {
                    // `node` is a node name or NodeId in the mesh.
                    let node = text("node");
                    let peer = st
                        .nodes
                        .iter()
                        .find(|n| n.node == node || n.node_id == node)
                        .map(|n| (n.node.clone(), n.node_id.clone()));
                    drop(st);
                    match peer {
                        None => Err(format!("no node '{node}' in the mesh")),
                        Some((name, id)) => target().and_then(|(kind, addr)| {
                            let peer_id = id.parse().map_err(|_| "invalid NodeId".to_string())?;
                            let id = links.import(&name, peer_id, &text("name"), kind, addr)?;
                            Ok(json!({ "status": "importing", "id": id }))
                        }),
                    }
                }
                _ => {
                    drop(st);
                    let id = text("id");
                    if links.close(&id) {
                        Ok(json!({ "status": "closed", "id": id }))
                    } else {
                        Err(format!("no export or import '{id}'"))
                    }
                }
            };
            match result {
                Ok(body) => write_json(&mut stream, 200, &body),
                Err(err) => write_json(&mut stream, 400, &json!({ "error": err })),
            }
        }
        ("GET", "/api/devices") => {
            let body = json!({ "node": st.node, "devices": st.devices });
            write_json(&mut stream, 200, &body)
        }
        ("GET", "/api/capabilities") => {
            let mut capability_hosts = build_capability_hosts(&st.nodes);
            if let Some(filter_raw) = query.get("cap").or_else(|| query.get("capability")) {
                let filter = filter_raw.trim().to_ascii_lowercase();
                if !filter.is_empty() {
                    capability_hosts
                        .retain(|k, _| k == &filter || k.starts_with(&format!("{filter}:")));
                }
            }
            let body = json!({
                "schema": "dialtone.capabilities.v1",
                "self_node": st.node,
                "local_offers": st.capability_offers,
                "capability_hosts": capability_hosts,
            });
            write_json(&mut stream, 200, &body)
        }
        ("POST", "/api/capabilities") => {
            let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
            let replace = parsed
                .get("replace")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let offers: Vec<CapabilityOffer> = if let Some(arr) = parsed.get("offers") {
                match serde_json::from_value::<Vec<CapabilityOffer>>(arr.clone()) {
                    Ok(v) => v,
                    Err(err) => {
                        return write_json(
                            &mut stream,
                            400,
                            &json!({ "error": format!("invalid offers array: {err}") }),
                        );
                    }
                }
            } else if parsed.get("capability").is_some() {
                match serde_json::from_value::<CapabilityOffer>(parsed.clone()) {
                    Ok(v) => vec![v],
                    Err(err) => {
                        return write_json(
                            &mut stream,
                            400,
                            &json!({ "error": format!("invalid capability offer: {err}") }),
                        );
                    }
                }
            } else {
                return write_json(
                    &mut stream,
                    400,
                    &json!({ "error": "provide 'offers' array or 'capability' object" }),
                );
            };
            match st.upsert_capability_offers(offers, replace) {
                Ok(local_offers) => {
                    let capability_hosts = build_capability_hosts(&st.nodes);
                    let ev_msg = format!(
                        "node {} advertising {} capability offer(s)",
                        st.node,
                        local_offers.len()
                    );
                    st.record_event("mesh.capabilities", "info", ev_msg);
                    write_json(
                        &mut stream,
                        200,
                        &json!({
                            "ok": true,
                            "node": st.node,
                            "local_offers": local_offers,
                            "capability_hosts": capability_hosts,
                        }),
                    )
                }
                Err(err) => write_json(&mut stream, 400, &json!({ "error": err })),
            }
        }
        ("POST", "/api/capabilities/remove") => {
            let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
            let all = parsed.get("all").and_then(Value::as_bool).unwrap_or(false);
            let cap = parsed
                .get("capability")
                .or_else(|| parsed.get("cap"))
                .and_then(Value::as_str);
            match st.remove_capability_offer(cap, all) {
                Ok(removed) => write_json(
                    &mut stream,
                    200,
                    &json!({
                        "ok": true,
                        "node": st.node,
                        "removed": removed,
                        "local_offers": st.capability_offers,
                        "capability_hosts": build_capability_hosts(&st.nodes),
                    }),
                ),
                Err(err) => write_json(&mut stream, 400, &json!({ "error": err })),
            }
        }
        ("GET", "/api/mesh") => {
            st.reconcile_processes();
            let summary = st.blobs.summary();
            let capability_hosts = build_capability_hosts(&st.nodes);
            let body = json!({
                "schema": "dialtone.gossip.v1",
                "mesh": "dialtone-iroh-gossip",
                "self_node": st.node,
                "beat_interval_secs": BEAT_INTERVAL_SECS,
                "summary_interval_secs": SUMMARY_INTERVAL_SECS,
                "self_iroh_runtime": st.iroh_runtime,
                "boot_stages": st.boot_stages,
                "mesh_config": masked_mesh_config(&st.mesh_config),
                "blob_stats": {
                    "blob_keys": summary.blob_keys,
                    "blob_bytes": summary.blob_bytes,
                    "blob_fetches": st.blob_fetches.len(),
                    "installed_programs": st.installed_programs.len()
                },
                "nodes": st.nodes,
                "capability_hosts": capability_hosts,
                "mesh_rtt_ms": st.mesh_rtt_ms,
                "processes": st.processes,
                "service_endpoints": st.service_endpoints
            });
            write_json(&mut stream, 200, &body)
        }
        ("HEAD", "/api/blob") => {
            let sha = query.get("digest").cloned().unwrap_or_default();
            let blobs = st.blobs.clone();
            drop(st);
            if blobs.has_blocking(&sha) {
                write_response(&mut stream, 200, "application/octet-stream", b"", true)
            } else {
                write_response(&mut stream, 404, "application/octet-stream", b"", true)
            }
        }
        ("GET", "/api/blob") => {
            let sha = query.get("digest").cloned().unwrap_or_default();
            let blobs = st.blobs.clone();
            drop(st);
            match blobs.get_blocking(&sha) {
                Ok(bytes) => {
                    write_response(&mut stream, 200, "application/octet-stream", &bytes, false)
                }
                Err(err) => write_json(&mut stream, 404, &json!({ "error": err })),
            }
        }
        ("POST", "/api/blob") | ("POST", "/api/blob/share") => {
            let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
            let expected_sha = parsed
                .get("digest")
                .and_then(Value::as_str)
                .map(String::from);
            let file_path = parsed
                .get("file_path")
                .or_else(|| parsed.get("path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            let maybe_bridge = st.store.clone();
            let blobs = st.blobs.clone();
            let node_name = st.node.clone();
            drop(st);

            if let Some(ref fpath) = file_path {
                if let Some(bridge) = maybe_bridge {
                    match bridge.share_blob_file(fpath, expected_sha.as_deref()) {
                        Ok(rep) => write_json(
                            &mut stream,
                            200,
                            &json!({
                                "status": rep.status,
                                "node": node_name,
                                "digest": rep.digest,
                                "blake3_hash": rep.blake3_hash,
                                "bytes": rep.bytes,
                                "provider_node_id": rep.provider_node_id,
                                "ticket_uri": rep.ticket_uri
                            }),
                        ),
                        Err(err) => write_json(&mut stream, 400, &json!({ "error": err })),
                    }
                } else {
                    match blobs.put_file_blocking(fpath, expected_sha.as_deref()) {
                        Ok((sha, size)) => {
                            write_json(&mut stream, 200, &json!({ "digest": sha, "bytes": size }))
                        }
                        Err(err) => write_json(&mut stream, 400, &json!({ "error": err })),
                    }
                }
            } else {
                let b64 = parsed
                    .get("bytes_base64")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match crate::base64_decode(b64) {
                    Ok(raw_bytes) => {
                        if let Some(bridge) = maybe_bridge {
                            match bridge.share_blob(&raw_bytes, expected_sha.as_deref()) {
                                Ok(rep) => write_json(
                                    &mut stream,
                                    200,
                                    &json!({
                                        "status": rep.status,
                                        "node": node_name,
                                        "digest": rep.digest,
                                        "blake3_hash": rep.blake3_hash,
                                        "bytes": rep.bytes,
                                        "provider_node_id": rep.provider_node_id,
                                        "ticket_uri": rep.ticket_uri
                                    }),
                                ),
                                Err(err) => write_json(&mut stream, 400, &json!({ "error": err })),
                            }
                        } else {
                            match blobs.put_blocking(&raw_bytes, expected_sha.as_deref()) {
                                Ok(sha) => write_json(
                                    &mut stream,
                                    200,
                                    &json!({ "digest": sha, "bytes": raw_bytes.len() }),
                                ),
                                Err(err) => write_json(&mut stream, 400, &json!({ "error": err })),
                            }
                        }
                    }
                    Err(err) => write_json(&mut stream, 400, &json!({ "error": err.to_string() })),
                }
            }
        }
        ("GET", "/api/channels") => {
            let body = st.channels_json();
            write_json(&mut stream, 200, &body)
        }
        ("GET", "/api/channel/manifest") => {
            let requested = query
                .get("channel")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let active_cid = st
                .active_channel_id()
                .unwrap_or_else(|| "unconfigured".to_string());
            let target_cid = requested.unwrap_or_else(|| active_cid.clone());
            let state_dir = st.state_dir();
            let self_node_id = st.iroh_runtime.node_id.clone();
            match crate::channel_manifest::load_channel_manifest(&state_dir, &target_cid) {
                Ok(Some(manifest)) => {
                    let sig_valid = manifest.verify_for_channel(&target_cid).is_ok();
                    let is_admin = crate::channel_manifest::is_local_admin(
                        &state_dir,
                        &target_cid,
                        &self_node_id,
                        &manifest,
                    );
                    write_json(
                        &mut stream,
                        200,
                        &json!({
                            "channel_id": target_cid,
                            "is_admin": is_admin,
                            "signature_valid": sig_valid,
                            "admins": manifest.effective_admins(),
                            "signed_by": manifest.effective_signer(),
                            "manifest": manifest
                        }),
                    )
                }
                Ok(None) => write_json(
                    &mut stream,
                    200,
                    &json!({
                        "channel_id": target_cid,
                        "is_admin": false,
                        "signature_valid": false,
                        "admins": [],
                        "signed_by": "",
                        "manifest": Value::Null
                    }),
                ),
                Err(err) => write_json(&mut stream, 400, &json!({ "error": err })),
            }
        }
        ("POST", "/api/channel/manifest") | ("POST", "/api/channel/manifest/apply") => {
            let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
            let manifest_val = parsed.get("manifest").cloned().unwrap_or(parsed);
            let manifest: crate::channel_manifest::ChannelManifest =
                match serde_json::from_value(manifest_val) {
                    Ok(m) => m,
                    Err(err) => {
                        return write_json(
                            &mut stream,
                            400,
                            &json!({ "error": format!("invalid channel manifest payload: {err}") }),
                        );
                    }
                };
            let Some(active_cid) = st.active_channel_id() else {
                return write_json(
                    &mut stream,
                    400,
                    &json!({ "error": "no active channel configured on this node" }),
                );
            };
            let state_dir = st.state_dir();
            match crate::channel_manifest::apply_incoming_manifest(
                &state_dir,
                &active_cid,
                &manifest,
            ) {
                Ok(changed) => {
                    st.live_revoked.replace(&manifest.revoked_nodes);
                    if let Some(ref tx) = st.manifest_tx {
                        let _ = tx.send(manifest.clone());
                    }
                    st.reconcile_managed_plugins();
                    write_json(
                        &mut stream,
                        200,
                        &json!({
                            "status": if changed { "updated" } else { "unchanged" },
                            "channel_id": active_cid,
                            "signature_valid": true,
                            "admins": manifest.effective_admins(),
                            "signed_by": manifest.effective_signer(),
                            "manifest": manifest
                        }),
                    )
                }
                Err(err) => write_json(&mut stream, 403, &json!({ "error": err })),
            }
        }
        ("GET", "/api/channel/log") => {
            let requested_channel = query
                .get("channel")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let since_ms = query
                .get("since_ms")
                .and_then(|v| v.parse::<u64>().ok())
                .or_else(|| {
                    query.get("since_hlc").and_then(|v| {
                        v.trim()
                            .split([':', '-', '.'])
                            .next()
                            .and_then(|ms| ms.parse::<u64>().ok())
                    })
                });
            let filter = crate::channel_log::ChannelLogQuery {
                source: query.get("source").cloned(),
                task_id: query.get("task_id").cloned(),
                since_ms,
                limit: query.get("limit").and_then(|v| v.parse::<usize>().ok()),
            };
            let active_cid = st
                .mesh_config
                .active_channel_keys()
                .map(|k| k.fingerprint())
                .unwrap_or_else(|| st.mesh_config.channel_fingerprint.clone());
            if let Some(ref req_cid) = requested_channel {
                if !req_cid.eq_ignore_ascii_case(&active_cid)
                    && !req_cid.eq_ignore_ascii_case(&st.mesh_config.channel)
                {
                    return write_json(
                        &mut stream,
                        404,
                        &json!({
                            "error": format!("channel '{req_cid}' is not active on this node (active: '{active_cid}')")
                        }),
                    );
                }
            }
            let Some(log_arc) = st.channel_log.clone() else {
                return write_json(
                    &mut stream,
                    200,
                    &json!({ "channel_id": active_cid, "entries": [] }),
                );
            };
            drop(st);
            let entries = log_arc
                .lock()
                .map(|store| store.query(&filter))
                .unwrap_or_default();
            write_json(
                &mut stream,
                200,
                &json!({
                    "channel_id": active_cid,
                    "entries": entries
                }),
            )
        }
        ("POST", "/api/channel/log") => {
            let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
            let message = parsed
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if message.is_empty() {
                return write_json(&mut stream, 400, &json!({ "error": "message is required" }));
            }
            let source = parsed
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("plugin")
                .trim()
                .to_string();
            let kind = parsed
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("event")
                .trim()
                .to_string();
            let level = parsed
                .get("level")
                .and_then(Value::as_str)
                .unwrap_or("info")
                .trim()
                .to_string();
            let task_id = parsed
                .get("task_id")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let requested_channel = parsed
                .get("channel")
                .or_else(|| parsed.get("channel_id"))
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let active_cid = st
                .mesh_config
                .active_channel_keys()
                .map(|k| k.fingerprint())
                .unwrap_or_else(|| st.mesh_config.channel_fingerprint.clone());
            if let Some(ref req_cid) = requested_channel {
                if !req_cid.eq_ignore_ascii_case(&active_cid)
                    && !req_cid.eq_ignore_ascii_case(&st.mesh_config.channel)
                {
                    return write_json(
                        &mut stream,
                        403,
                        &json!({
                            "error": format!("cannot write to channel '{req_cid}'; active channel is '{active_cid}'")
                        }),
                    );
                }
            }
            let Some(log_arc) = st.channel_log.clone() else {
                return write_json(
                    &mut stream,
                    503,
                    &json!({ "error": "channel log is not initialized (join a channel first)" }),
                );
            };
            let Some(node_key) = st.node_key.clone() else {
                return write_json(
                    &mut stream,
                    503,
                    &json!({ "error": "node signing key is not initialized" }),
                );
            };
            let author_node = st.node.clone();
            let log_tx = st.channel_log_tx.clone();
            drop(st);
            let appended = log_arc
                .lock()
                .map_err(|_| "channel log lock poisoned".to_string())
                .and_then(|mut store| {
                    store.append_local(
                        &node_key,
                        &author_node,
                        &source,
                        &kind,
                        task_id,
                        &level,
                        &message,
                    )
                });
            match appended {
                Ok(entry) => {
                    if let Some(tx) = log_tx {
                        let _ = tx.send(entry.clone());
                    }
                    write_json(
                        &mut stream,
                        200,
                        &json!({ "status": "logged", "entry": entry }),
                    )
                }
                Err(err) => write_json(&mut stream, 400, &json!({ "error": err })),
            }
        }
        ("GET", "/api/kv") => {
            let active_cid = st
                .mesh_config
                .active_channel_keys()
                .map(|k| k.fingerprint())
                .unwrap_or_else(|| st.mesh_config.channel_fingerprint.clone());
            let node_name = st.node.clone();
            let node_id = st.iroh_runtime.node_id.clone();
            let include_deleted = matches!(
                query.get("include_deleted").map(|s| s.trim()),
                Some("1" | "true" | "yes")
            );
            let filter = crate::channel_kv::ChannelKvQuery {
                prefix: query
                    .get("prefix")
                    .map(|s| s.to_string())
                    .filter(|s| !s.is_empty()),
                include_deleted,
                since_hlc_ms: query
                    .get("since_hlc_ms")
                    .and_then(|v| v.parse::<u64>().ok()),
                limit: query.get("limit").and_then(|v| v.parse::<usize>().ok()),
            };
            let Some(kv_arc) = st.channel_kv.clone() else {
                return write_json(
                    &mut stream,
                    200,
                    &json!({
                        "channel_id": active_cid,
                        "node": node_name,
                        "node_id": node_id,
                        "max_hlc_ms": 0,
                        "count": 0,
                        "entries": []
                    }),
                );
            };
            drop(st);
            let (max_hlc_ms, entries) = kv_arc
                .lock()
                .map(|store| (store.max_hlc_ms(), store.query(&filter)))
                .unwrap_or_else(|_| (0, Vec::new()));
            write_json(
                &mut stream,
                200,
                &json!({
                    "channel_id": active_cid,
                    "node": node_name,
                    "node_id": node_id,
                    "max_hlc_ms": max_hlc_ms,
                    "count": entries.len(),
                    "entries": entries
                }),
            )
        }
        ("GET", "/api/kv/get") => {
            let key = query.get("key").map(|s| s.to_string()).unwrap_or_default();
            if key.trim().is_empty() {
                return write_json(
                    &mut stream,
                    400,
                    &json!({ "error": "key query parameter is required" }),
                );
            }
            let include_deleted = matches!(
                query.get("include_deleted").map(|s| s.trim()),
                Some("1" | "true" | "yes")
            );
            let active_cid = st
                .mesh_config
                .active_channel_keys()
                .map(|k| k.fingerprint())
                .unwrap_or_else(|| st.mesh_config.channel_fingerprint.clone());
            let Some(kv_arc) = st.channel_kv.clone() else {
                return write_json(
                    &mut stream,
                    404,
                    &json!({ "error": "channel kv not initialized", "channel_id": active_cid, "found": false }),
                );
            };
            drop(st);
            let found = kv_arc
                .lock()
                .ok()
                .and_then(|store| store.get(&key, include_deleted));
            match found {
                Some(entry) => write_json(
                    &mut stream,
                    200,
                    &json!({ "channel_id": active_cid, "found": true, "entry": entry }),
                ),
                None => write_json(
                    &mut stream,
                    404,
                    &json!({ "error": "key not found", "channel_id": active_cid, "found": false }),
                ),
            }
        }
        ("POST", "/api/kv/put") => {
            let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
            let key = parsed
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let value = parsed
                .get("value")
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_default();
            let mode = match parsed.get("mode").and_then(Value::as_str) {
                Some(raw) => match crate::channel_kv::KvMergeMode::parse(raw) {
                    Ok(m) => m,
                    Err(err) => return write_json(&mut stream, 400, &json!({ "error": err })),
                },
                None => crate::channel_kv::KvMergeMode::Lww,
            };
            let rank = parsed.get("rank").and_then(Value::as_u64).unwrap_or(0);
            let blob_hash = parsed
                .get("blob_hash")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let blob_ticket = parsed
                .get("blob_ticket")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let Some(kv_arc) = st.channel_kv.clone() else {
                return write_json(
                    &mut stream,
                    503,
                    &json!({ "error": "channel kv is not initialized (join a channel first)" }),
                );
            };
            let Some(node_key) = st.node_key.clone() else {
                return write_json(
                    &mut stream,
                    503,
                    &json!({ "error": "node signing key is not initialized" }),
                );
            };
            let author_node = st.node.clone();
            let kv_tx = st.channel_kv_tx.clone();
            drop(st);
            let res = kv_arc
                .lock()
                .map_err(|_| "channel kv lock poisoned".to_string())
                .and_then(|mut store| {
                    store.put_signed(
                        &node_key,
                        &author_node,
                        &key,
                        &value,
                        mode,
                        rank,
                        blob_hash,
                        blob_ticket,
                    )
                });
            match res {
                Ok((entry, changed)) => {
                    if changed {
                        if let Some(tx) = kv_tx {
                            let _ = tx.send(entry.clone());
                        }
                    }
                    write_json(
                        &mut stream,
                        200,
                        &json!({
                            "status": if changed { "stored" } else { "ignored" },
                            "changed": changed,
                            "entry": entry
                        }),
                    )
                }
                Err(err) => write_json(&mut stream, 400, &json!({ "error": err })),
            }
        }
        ("POST", "/api/kv/delete") => {
            let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
            let key = parsed
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let Some(kv_arc) = st.channel_kv.clone() else {
                return write_json(
                    &mut stream,
                    503,
                    &json!({ "error": "channel kv is not initialized (join a channel first)" }),
                );
            };
            let Some(node_key) = st.node_key.clone() else {
                return write_json(
                    &mut stream,
                    503,
                    &json!({ "error": "node signing key is not initialized" }),
                );
            };
            let author_node = st.node.clone();
            let kv_tx = st.channel_kv_tx.clone();
            drop(st);
            let res = kv_arc
                .lock()
                .map_err(|_| "channel kv lock poisoned".to_string())
                .and_then(|mut store| store.delete_signed(&node_key, &author_node, &key));
            match res {
                Ok((entry, changed)) => {
                    if changed {
                        if let Some(tx) = kv_tx {
                            let _ = tx.send(entry.clone());
                        }
                    }
                    write_json(
                        &mut stream,
                        200,
                        &json!({
                            "status": if changed { "deleted" } else { "ignored" },
                            "changed": changed,
                            "entry": entry
                        }),
                    )
                }
                Err(err) => write_json(&mut stream, 400, &json!({ "error": err })),
            }
        }
        ("POST", "/api/kv/sync") => {
            let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
            let peer = parsed
                .get("peer")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let since_hlc_ms = parsed.get("since_hlc_ms").and_then(Value::as_u64);
            let prefix = parsed
                .get("prefix")
                .and_then(Value::as_str)
                .map(|s| s.to_string())
                .filter(|s| !s.is_empty());
            let Some(sync_tx) = st.channel_kv_sync_tx.clone() else {
                return write_json(
                    &mut stream,
                    503,
                    &json!({ "error": "channel kv sync actor is not running" }),
                );
            };
            drop(st);
            let (reply_tx, reply_rx) = std::sync::mpsc::channel();
            if sync_tx
                .send(crate::channel_kv::KvSyncRequest {
                    peer,
                    since_hlc_ms,
                    prefix,
                    reply: reply_tx,
                })
                .is_err()
            {
                return write_json(
                    &mut stream,
                    503,
                    &json!({ "error": "channel kv sync channel closed" }),
                );
            }
            match reply_rx.recv_timeout(std::time::Duration::from_secs(12)) {
                Ok(report) => {
                    write_json(&mut stream, 200, &json!({ "ok": true, "report": report }))
                }
                Err(_) => write_json(
                    &mut stream,
                    504,
                    &json!({ "error": "channel kv sync timed out" }),
                ),
            }
        }
        ("POST", "/api/blob/pull") => {
            let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
            let ticket_uri = parsed
                .get("ticket_uri")
                .or_else(|| parsed.get("uri"))
                .or_else(|| parsed.get("ticket"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            let force = parsed
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if ticket_uri.is_empty() {
                return write_json(
                    &mut stream,
                    400,
                    &json!({ "error": concat!("ticket_uri is required (iroh-blobs://", "ticket/...#sha256:...)") }),
                );
            }
            let Some(bridge) = st.store.clone() else {
                return write_json(
                    &mut stream,
                    503,
                    &json!({ "error": "live iroh-blobs bridge is not initialized on this node" }),
                );
            };
            drop(st);
            match bridge.pull_blob(&ticket_uri, force) {
                Ok(report) => {
                    if let Ok(mut st_after) = state.lock() {
                        st_after.blob_fetches.push(report.clone());
                    }
                    write_json(&mut stream, 200, &report)
                }
                Err(err) => write_json(&mut stream, 400, &json!({ "error": err })),
            }
        }
        ("GET", "/api/processes") => {
            st.reconcile_processes();
            write_json(
                &mut stream,
                200,
                &json!({
                    "schema": "dialtone.processes.v1",
                    "node": st.node,
                    "processes": st.processes
                }),
            )
        }
        ("POST", "/api/processes/blob") | ("POST", "/api/processes") => {
            let parsed: Value = serde_json::from_str(body_part).unwrap_or_else(|_| json!({}));
            let name = parsed
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if name.is_empty() {
                return write_json(&mut stream, 400, &json!({ "error": "name is required" }));
            }
            let desired_state = parsed
                .get("desired_state")
                .and_then(Value::as_str)
                .unwrap_or("running")
                .trim()
                .to_string();
            if desired_state == "removed" {
                return remove_process(&mut stream, &mut st, &name);
            }
            let args: Vec<String> = parsed
                .get("args")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            let mut env_vars: Vec<String> = parsed
                .get("env")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            let deploy_to_mesh = parsed
                .get("deploy_to_mesh")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| {
                    parsed.get("scope").and_then(Value::as_str) == Some("mesh")
                        || env_vars.iter().any(|kv| kv == MESH_DEPLOY_ENV)
                });
            // The nodes to deploy to (names or NodeId prefixes); none means every node.
            let deploy_targets: Vec<String> = parsed
                .get("deploy_targets")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(|t| t.trim().replace(',', ""))
                        .filter(|t| !t.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let cwd = parsed
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);

            // Blob work (disk and network) runs without the node-state lock held.
            let bridge = st.store.clone();
            let blobs = st.blobs.clone();
            let known_digest = st
                .processes
                .iter()
                .find(|p| p.name == name)
                .map(|p| p.digest.clone());
            drop(st);
            let mut pulled = None;

            let mut digest = parsed
                .get("digest")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let mut resolved_ticket_uri = parsed
                .get("ticket_uri")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);

            if let Some(b64) = parsed
                .get("bytes_base64")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                let raw = match crate::base64_decode(b64) {
                    Ok(b) => b,
                    Err(e) => return write_json(&mut stream, 400, &json!({ "error": e })),
                };
                let exp = if digest.is_empty() {
                    None
                } else {
                    Some(digest.as_str())
                };
                if let Some(ref bridge) = bridge {
                    match bridge.share_blob(&raw, exp) {
                        Ok(rep) => {
                            digest = rep.digest;
                            resolved_ticket_uri = Some(rep.ticket_uri);
                        }
                        Err(e) => return write_json(&mut stream, 400, &json!({ "error": e })),
                    }
                } else {
                    match blobs.put_blocking(&raw, exp) {
                        Ok(verified_sha) => digest = verified_sha,
                        Err(e) => return write_json(&mut stream, 400, &json!({ "error": e })),
                    }
                }
            }

            if let Some(ref t_uri) = resolved_ticket_uri {
                if digest.is_empty() || !blobs.has_blocking(&digest) {
                    if let Some(ref bridge) = bridge {
                        match bridge.pull_blob(t_uri, false) {
                            Ok(rep) => {
                                digest = rep.digest.clone();
                                pulled = Some(rep);
                            }
                            Err(e) => return write_json(&mut stream, 400, &json!({ "error": e })),
                        }
                    }
                }
            }

            if digest.is_empty() {
                if let Some(known) = known_digest {
                    digest = known;
                }
            }
            if digest.is_empty() {
                return write_json(
                    &mut stream,
                    400,
                    &json!({ "error": "digest, bytes_base64, or ticket_uri is required to configure a blob process" }),
                );
            }

            if deploy_to_mesh && resolved_ticket_uri.is_none() {
                if let (Some(ref bridge), Ok(cached_bytes)) = (&bridge, blobs.get_blocking(&digest))
                {
                    if let Ok(rep) = bridge.share_blob(&cached_bytes, Some(&digest)) {
                        resolved_ticket_uri = Some(rep.ticket_uri);
                    }
                }
            }
            if deploy_to_mesh && !env_vars.iter().any(|kv| kv == MESH_DEPLOY_ENV) {
                env_vars.push(MESH_DEPLOY_ENV.to_string());
            }
            if deploy_to_mesh && !deploy_targets.is_empty() {
                env_vars.retain(|kv| !kv.starts_with(MESH_TARGETS_ENV));
                env_vars.push(format!("{MESH_TARGETS_ENV}{}", deploy_targets.join(",")));
            }
            if let Some(ref t_uri) = resolved_ticket_uri {
                env_vars.retain(|kv| !kv.starts_with("DIALTONE_BLOB_TICKET="));
                env_vars.push(format!("DIALTONE_BLOB_TICKET={t_uri}"));
            }

            let mut st = state.lock().map_err(|_| "state poisoned".to_string())?;
            if let Some(rep) = pulled {
                st.blob_fetches.push(rep);
            }
            let (verified_sha, staged_path) = match stage_program(&blobs, &name, &digest) {
                Ok(v) => v,
                Err(e) => return write_json(&mut stream, 400, &json!({ "error": e })),
            };

            let prev_restart_count = st
                .processes
                .iter()
                .find(|p| p.name == name && p.digest == verified_sha)
                .map(|p| p.restart_count)
                .unwrap_or(0);

            let mut spec = ProcessSpec {
                name: name.clone(),
                path: staged_path.to_string_lossy().to_string(),
                digest: verified_sha.clone(),
                desired_state: desired_state.clone(),
                args,
                env: env_vars,
                cwd,
                startup_grace_secs: Some(2),
                status: None,
                pid: None,
                restart_count: prev_restart_count,
                service_unit: None,
                deploy_ticket: None,
                deployed_from: None,
            };

            let sup_res = {
                let sup_arc = st.supervisor.clone();
                let mut sup = sup_arc.lock().unwrap();
                sup.reconcile(std::slice::from_mut(&mut spec))
            };
            if let Err(err) = sup_res {
                return write_json(&mut stream, 400, &json!({ "error": err }));
            }

            if let Some(existing) = st.processes.iter_mut().find(|p| p.name == name) {
                *existing = spec.clone();
            } else {
                st.processes.push(spec.clone());
            }

            if let Some(existing_cfg) = st.mesh_config.processes.iter_mut().find(|p| p.name == name)
            {
                *existing_cfg = spec.clone();
            } else {
                st.mesh_config.processes.push(spec.clone());
            }
            st.mesh_config.updated_at_unix = now_unix();
            let _ = save_mesh_config(&default_config_path(), &st.mesh_config);

            let procs_snapshot = st.processes.clone();
            if let Some(self_beat) = st.self_entry_mut() {
                self_beat.processes = procs_snapshot;
            }

            crate::dt_info!(
                "[SUPERVISOR] Configured blob process '{}' (digest={}, desired_state={}, status={:?}, pid={:?})",
                spec.name, spec.digest, spec.desired_state, spec.status, spec.pid
            );

            write_json(
                &mut stream,
                200,
                &json!({
                    "status": "configured",
                    "node": st.node,
                    "process": spec
                }),
            )
        }
        ("POST", "/api/probe") | ("GET", "/api/probe") => {
            if method == "GET" {
                if let Some(report) = st.probe.clone() {
                    return write_json(
                        &mut stream,
                        200,
                        &json!({ "status": "ok", "node": st.node, "probe": report }),
                    );
                }
            }
            // `{"all": true}` adds the store, pull and program checks. A full probe pulls
            // blobs from peers: run it in the Probe actor, without the node-state lock.
            let all = serde_json::from_str::<Value>(body_part)
                .ok()
                .and_then(|v| v.get("all").and_then(|a| a.as_bool()))
                .unwrap_or(false);
            let node = st.node.clone();
            let probe_tx = st.probe_tx.clone();
            drop(st);
            let result = match probe_tx {
                Some(tx) => crate::probe::request_probe(&tx, all),
                None => crate::probe::run_probe_now(state, all, Default::default()),
            };
            match result {
                Ok(report) => write_json(
                    &mut stream,
                    200,
                    &json!({ "status": "ok", "node": node, "probe": report }),
                ),
                Err(err) => write_json(&mut stream, 500, &json!({ "error": err })),
            }
        }
        _ => write_json(
            &mut stream,
            404,
            &json!({ "error": "not found", "path": path }),
        ),
    }
}

/// Answer `POST /api/processes` with `desired_state: "removed"`.
fn remove_process<W: Write>(stream: &mut W, st: &mut NodeState, name: &str) -> Result<(), String> {
    if !st.remove_process(name) {
        return write_json(
            stream,
            404,
            &json!({ "error": format!("no process named {name:?}") }),
        );
    }
    write_json(
        stream,
        200,
        &json!({ "status": "removed", "node": st.node, "process": name }),
    )
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn validate_bearer_token(
    headers: &HashMap<String, String>,
    expected_token: &str,
) -> Result<(), String> {
    if expected_token.trim().is_empty() {
        return Err("API token is not configured on this daemon".to_string());
    }
    let provided = headers
        .get("authorization")
        .and_then(|v| {
            let v = v.trim();
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
                .map(str::trim)
        })
        .or_else(|| headers.get("x-dialtone-token").map(|s| s.trim()));

    match provided {
        Some(tok) if constant_time_eq(tok.as_bytes(), expected_token.trim().as_bytes()) => Ok(()),
        Some(_) => Err("invalid API bearer token".to_string()),
        None => Err(
            "missing API authentication: pass 'Authorization: Bearer <token>' (see ~/.dialtone/api-token)"
                .to_string(),
        ),
    }
}

fn extract_host_only(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .or_else(|| trimmed.strip_prefix("HTTP://"))
        .or_else(|| trimmed.strip_prefix("HTTPS://"))
        .unwrap_or(trimmed);
    let authority = without_scheme.split('/').next().unwrap_or("");
    if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or("").to_ascii_lowercase()
    } else {
        authority
            .split(':')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
    }
}

fn is_allowed_local_or_tailnet_host(host_only: &str) -> bool {
    if matches!(
        host_only,
        "" | "localhost" | "127.0.0.1" | "::1" | "0.0.0.0"
    ) {
        return true;
    }
    if let Ok(ip) = host_only.parse::<std::net::IpAddr>() {
        return ip.is_loopback() || crate::node::is_tailnet_ip(ip);
    }
    host_only.ends_with(".ts.net") || !host_only.contains('.')
}

fn validate_local_http_request(
    method: &str,
    headers: &HashMap<String, String>,
) -> Result<(), String> {
    if let Some(host_val) = headers.get("host") {
        let host_only = extract_host_only(host_val);
        if !is_allowed_local_or_tailnet_host(&host_only) {
            return Err(format!(
                "forbidden Host header '{host_val}': HTTP control plane only accepts localhost, 127.0.0.1, or tailnet (.ts.net / 100.64.0.0/10) hosts"
            ));
        }
    }

    if method.eq_ignore_ascii_case("POST") {
        if let Some(origin_val) = headers.get("origin") {
            let orig = origin_val.trim().to_ascii_lowercase();
            if orig != "null" {
                let origin_host = extract_host_only(&orig);
                if !is_allowed_local_or_tailnet_host(&origin_host) {
                    return Err(format!(
                        "forbidden Origin header '{origin_val}': cross-origin POST requests are blocked"
                    ));
                }
            }
        }
    }

    Ok(())
}

/// Percent-decode a query string (`+` is a space). A repeated key keeps its last value.
fn parse_query(query: &str) -> HashMap<String, String> {
    form_urlencoded::parse(query.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn write_json<W: Write, T: Serialize>(
    stream: &mut W,
    status: u16,
    value: &T,
) -> Result<(), String> {
    let body = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    write_response(stream, status, "application/json", &body, false)
}

/// Headers for the local HUD page. The CSP lets only the page's own nonce-tagged `app.js` run
/// (zero vendored 3D/CDN libraries; the 3D globe lives in `dialtone.earth`), so markup a peer
/// manages to get into the page can never execute; the page may only talk back to this API.
fn hud_security_headers(nonce: &str) -> String {
    format!(
        "Content-Security-Policy: default-src 'none'; script-src 'nonce-{nonce}' 'self'; \
         style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self'; \
         base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         X-Frame-Options: DENY\r\n"
    )
}

fn write_response<W: Write>(
    stream: &mut W,
    status: u16,
    content_type: &str,
    body: &[u8],
    head_only: bool,
) -> Result<(), String> {
    write_response_with_headers(stream, status, content_type, "", body, head_only)
}

/// `extra_headers` is a block of complete `Name: value\r\n` lines.
fn write_response_with_headers<W: Write>(
    stream: &mut W,
    status: u16,
    content_type: &str,
    extra_headers: &str,
    body: &[u8],
    head_only: bool,
) -> Result<(), String> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        503 => "Service Unavailable",
        _ => "Response",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(header.as_bytes())
        .map_err(|e| e.to_string())?;
    if !head_only {
        stream.write_all(body).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::{build_diagnostics, IrohTransportConfig};
    use iroh::{EndpointAddr, SecretKey};
    use std::env;
    use std::thread;

    #[test]
    fn hud_page_runs_only_nonce_scripts_and_never_embeds_the_api_token() {
        let tmp_dir = env::temp_dir().join(format!("dialtone-hud-csp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let ep_addr = EndpointAddr::new(SecretKey::generate().public());
        let diag = build_diagnostics(&IrohTransportConfig::local_offline(), &ep_addr, None, "n1");
        let mut node = NodeState::new_live(
            "node-alpha",
            "hub",
            &addr.to_string(),
            Blobs::open_blocking(&tmp_dir).unwrap(),
            diag,
        );
        let html_tok = concat!("dtk-", "must-never-appear-in-html-0123456789");
        node.api_token = html_tok.to_string();
        let state = Arc::new(Mutex::new(node));
        let state_bg = state.clone();
        let handle = thread::spawn(move || {
            serve_http_blocking(listener, state_bg, Some(1)).unwrap();
        });

        let resp = raw_http_request(
            addr,
            "GET /?peer-id=%3C/script%3E%3Cscript%3Ealert(1)%3C/script%3E HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        handle.join().unwrap();
        let (head, body) = resp.split_once("\r\n\r\n").unwrap();
        let csp = head
            .lines()
            .find(|l| l.starts_with("Content-Security-Policy:"))
            .expect("HUD must send a CSP");
        let nonce = csp
            .split("'nonce-")
            .nth(1)
            .unwrap()
            .split('\'')
            .next()
            .unwrap();
        assert!(nonce.len() >= 16);
        assert!(csp.contains("default-src 'none'") && !csp.contains("unsafe-eval"));
        assert!(!csp.contains("jsdelivr"), "the HUD loads no CDN code");
        // Only the single app.js script carries the nonce; initial-data is an inert JSON block.
        assert_eq!(body.matches(&format!("nonce=\"{nonce}\"")).count(), 1);
        for tag in body.split("<script").skip(1) {
            let open = tag.split('>').next().unwrap();
            assert!(
                open.contains(&format!("nonce=\"{nonce}\""))
                    || open.contains("type=\"application/json\""),
                "script without nonce: <script{open}>"
            );
        }
        assert!(!body.contains("cdn.jsdelivr"));
        assert!(!body.contains(&html_tok[..29]));
        assert!(!body.contains("__API_TOKEN__") && !body.contains("__CSP_NONCE__"));
        assert!(head.contains("X-Content-Type-Options: nosniff"));
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    fn parse(raw: &str) -> Result<Option<Request>, HttpError> {
        read_request(&mut std::io::Cursor::new(raw.as_bytes().to_vec()))
    }

    #[test]
    fn request_parser_decodes_queries_and_reads_exact_bodies() {
        let req = parse(
            "POST /api/x?peer-id=%3Cnode%20a%3E&q=a+b HTTP/1.1\r\nHost: h\r\nContent-Length: 4\r\n\r\nbodyEXTRA",
        )
        .unwrap()
        .unwrap();
        assert_eq!((req.method.as_str(), req.path.as_str()), ("POST", "/api/x"));
        assert_eq!(req.query["peer-id"], "<node a>");
        assert_eq!(req.query["q"], "a b");
        assert_eq!(req.headers["host"], "h");
        assert_eq!(req.body, "body");
        assert!(
            parse("").unwrap().is_none(),
            "an idle connection is not an error"
        );
    }

    #[test]
    fn request_parser_rejects_ambiguous_or_oversize_requests() {
        let status = |raw: &str| parse(raw).err().map(|(code, _)| code);
        let chunked = "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
        assert_eq!(status(chunked), Some(501));
        let conflicting = "POST / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nab";
        assert_eq!(status(conflicting), Some(400));
        assert_eq!(
            status("POST / HTTP/1.1\r\nContent-Length: x\r\n\r\n"),
            Some(400)
        );
        assert_eq!(
            status("POST / HTTP/1.1\r\nContent-Length: 9\r\n\r\nshort"),
            Some(400)
        );
        assert_eq!(
            status("GET / HTTP/1.1\r\nHost: h\r\n"),
            Some(400),
            "head cut short"
        );
        assert_eq!(status("GET /\x01 HTTP/1.1\r\n\r\n"), Some(400));
        let huge = format!(
            "POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_HTTP_BODY_BYTES + 1
        );
        assert_eq!(status(&huge), Some(413));
        let many: String = (0..=MAX_HTTP_HEADERS)
            .map(|i| format!("X-{i}: v\r\n"))
            .collect();
        assert_eq!(status(&format!("GET / HTTP/1.1\r\n{many}\r\n")), Some(431));
        let long = format!(
            "GET / HTTP/1.1\r\nX: {}\r\n\r\n",
            "a".repeat(MAX_HTTP_HEAD_BYTES)
        );
        assert_eq!(status(&long), Some(431));
    }

    #[test]
    fn hud_static_files_are_served_with_their_types_and_cache_policy() {
        let tmp_dir = env::temp_dir().join(format!("dialtone-hud-assets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let ep_addr = EndpointAddr::new(SecretKey::generate().public());
        let diag = build_diagnostics(&IrohTransportConfig::local_offline(), &ep_addr, None, "n1");
        let node = NodeState::new_live(
            "node-alpha",
            "hub",
            &addr.to_string(),
            Blobs::open_blocking(&tmp_dir).unwrap(),
            diag,
        );
        let state = Arc::new(Mutex::new(node));
        let handle = thread::spawn(move || {
            serve_http_blocking(listener, state, Some(4)).unwrap();
        });
        let get = |path: &str| {
            raw_http_request(
                addr,
                &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            )
        };
        let app = get("/hud/app.js");
        assert!(app.starts_with("HTTP/1.1 200"));
        assert!(app.contains("Content-Type: text/javascript") && app.contains("no-cache"));
        let three = get("/hud/vendor/three@0.179.1/three.module.min.js");
        assert!(
            three.starts_with("HTTP/1.1 404"),
            "three.js must not be bundled in dialtone"
        );
        let css = get("/hud/style.css");
        assert!(css.contains("Content-Type: text/css"));
        assert!(get("/hud/../Cargo.toml").starts_with("HTTP/1.1 404"));
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn http_server_serves_hud_and_state_and_rejects_cross_origin_posts() {
        let tmp_dir = env::temp_dir().join(format!("dialtone-http-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let cfg = IrohTransportConfig::local_offline();
        let ep_addr = EndpointAddr::new(SecretKey::generate().public());
        let diag = build_diagnostics(&cfg, &ep_addr, None, "ep-test-123");

        let state = Arc::new(Mutex::new(NodeState::new_live(
            "node-alpha",
            "hub",
            &addr.to_string(),
            Blobs::open_blocking(&tmp_dir).unwrap(),
            diag,
        )));

        let state_bg = state.clone();
        let handle = thread::spawn(move || {
            serve_http_blocking(listener, state_bg, Some(3)).unwrap();
        });

        // 1. GET / hud UI
        let resp_ui = raw_http_request(addr, "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(resp_ui.contains("200 OK"));
        assert!(resp_ui.contains("Dialtone Iroh 1.5 Mesh Control Plane"));

        // 2. GET /api/state
        let resp_state =
            raw_http_request(addr, "GET /api/state HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(resp_state.contains("200 OK"));
        assert!(resp_state.contains("\"processes\""));

        // 5. Reject external Host / cross-origin POST (CSRF / DNS rebinding defense)
        let resp_csrf = raw_http_request(
            addr,
            "POST /api/daemon/install HTTP/1.1\r\nHost: localhost\r\nOrigin: https://evil.example.com\r\nContent-Length: 2\r\n\r\n{}",
        );
        assert!(resp_csrf.contains("403 Forbidden"));

        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn issue_7_post_routes_require_bearer_token_and_non_loopback_listen_is_guarded() {
        assert!(validate_listen_addr_security("127.0.0.1:8787", false).is_ok());
        assert!(validate_listen_addr_security("localhost:8787", false).is_ok());
        assert!(validate_listen_addr_security("[::1]:8787", false).is_ok());
        assert!(validate_listen_addr_security("0.0.0.0:8787", false).is_err());
        assert!(validate_listen_addr_security("0.0.0.0:8787", true).is_ok());

        let tmp_dir = env::temp_dir().join(format!("dialtone-auth-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let cfg = IrohTransportConfig::local_offline();
        let ep_addr = EndpointAddr::new(SecretKey::generate().public());
        let diag = build_diagnostics(&cfg, &ep_addr, None, "ep-test-auth");

        let mut seeded = NodeState::new_live(
            "node-alpha",
            "hub",
            &addr.to_string(),
            Blobs::open_blocking(&tmp_dir).unwrap(),
            diag,
        );
        let blob_tok = concat!("dtk-", "test-token-1234567890abcdef");
        seeded.api_token = blob_tok.to_string();
        let state = Arc::new(Mutex::new(seeded));

        let state_bg = state.clone();
        let handle = thread::spawn(move || {
            serve_http_blocking(listener, state_bg, Some(3)).unwrap();
        });

        // 1. POST without token -> 401 Unauthorized
        let resp_unauth = raw_http_request(
            addr,
            "POST /api/blob HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 27\r\n\r\n{\"bytes_base64\":\"ZGlhbHRvbmU=\"}",
        );
        assert!(resp_unauth.contains("401 Unauthorized"));

        // 2. POST with wrong token -> 401 Unauthorized
        let resp_wrong = raw_http_request(
            addr,
            "POST /api/blob HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer wrong-token\r\nContent-Type: application/json\r\nContent-Length: 27\r\n\r\n{\"bytes_base64\":\"ZGlhbHRvbmU=\"}",
        );
        assert!(resp_wrong.contains("401 Unauthorized"));

        // 3. POST with valid Bearer token -> 200 OK
        let body = "{\"bytes_base64\":\"ZGlhbHRvbmU=\"}";
        let req_ok = format!(
            "POST /api/blob HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {blob_tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let resp_ok = raw_http_request(addr, &req_ok);
        assert!(resp_ok.contains("200 OK"));
        assert!(resp_ok.contains("\"digest\""));

        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn issue_8_concurrent_requests_succeed_while_stalled_connection_is_open() {
        let tmp_dir = env::temp_dir().join(format!("dialtone-conc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let cfg = IrohTransportConfig::local_offline();
        let ep_addr = EndpointAddr::new(SecretKey::generate().public());
        let diag = build_diagnostics(&cfg, &ep_addr, None, "ep-test-conc");

        let state = Arc::new(Mutex::new(NodeState::new_live(
            "node-alpha",
            "hub",
            &addr.to_string(),
            Blobs::open_blocking(&tmp_dir).unwrap(),
            diag,
        )));

        let state_bg = state.clone();
        let handle = thread::spawn(move || {
            serve_http_blocking(listener, state_bg, Some(3)).unwrap();
        });

        // Client 1 opens a TCP connection and stalls (never sends headers)
        let _stalled_stream = TcpStream::connect(addr).unwrap();
        thread::sleep(Duration::from_millis(40));

        // Clients 2 and 3 must still be served immediately in < 500ms without head-of-line blocking
        let start = std::time::Instant::now();
        let resp_2 = raw_http_request(addr, "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let resp_3 = raw_http_request(addr, "GET /api/mesh HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let elapsed = start.elapsed();

        assert!(resp_2.contains("200 OK"));
        assert!(resp_3.contains("200 OK"));
        assert!(
            elapsed < Duration::from_millis(800),
            "concurrent requests took {:?}, expected < 800ms despite stalled connection",
            elapsed
        );

        drop(_stalled_stream);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn gateway_listener_enforces_bearer_auth_blocks_mutations_and_sanitizes_state() {
        assert!(validate_gateway_token("short").is_err());
        assert!(validate_gateway_token("super-secret-gateway-token-12345").is_ok());

        let tmp_dir = env::temp_dir().join(format!("dialtone-gw-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let cfg = IrohTransportConfig::local_offline();
        let ep_addr = EndpointAddr::new(SecretKey::generate().public());
        let diag = build_diagnostics(&cfg, &ep_addr, None, "ep-test-gw");

        let mut seeded = NodeState::new_live(
            "metal-gw-01",
            "hub",
            &addr.to_string(),
            Blobs::open_blocking(&tmp_dir).unwrap(),
            diag,
        );
        let test_secret = concat!("dt-", "must-never-leak-secret");
        seeded.mesh_config.secret_key = Some(test_secret.to_string());
        let state = Arc::new(Mutex::new(seeded));

        let token = "super-secret-gateway-token-12345".to_string();
        let state_bg = state.clone();
        let token_bg = token.clone();
        let handle = thread::spawn(move || {
            serve_gateway_http_blocking(listener, state_bg, token_bg, Some(7)).unwrap();
        });

        // 1. Missing Bearer token -> 401
        let r1 = raw_http_request(
            addr,
            "GET /api/mesh HTTP/1.1\r\nHost: metal.dialtone.earth\r\n\r\n",
        );
        assert!(r1.starts_with("HTTP/1.1 401"), "got: {r1}");

        // 2. Wrong Bearer token -> 401
        let r2 = raw_http_request(
            addr,
            "GET /api/mesh HTTP/1.1\r\nHost: metal.dialtone.earth\r\nAuthorization: Bearer wrong-token\r\n\r\n",
        );
        assert!(r2.starts_with("HTTP/1.1 401"), "got: {r2}");

        // 3. POST mutation -> 405 Method Not Allowed (even with valid token)
        let r3 = raw_http_request(
            addr,
            &format!("POST /api/exec HTTP/1.1\r\nHost: metal.dialtone.earth\r\nAuthorization: Bearer {token}\r\nContent-Length: 2\r\n\r\n{{}}"),
        );
        assert!(r3.starts_with("HTTP/1.1 405"), "got: {r3}");

        // 4. Non-allowlisted GET route (HUD / config) -> 404 Not Found
        let r4 = raw_http_request(
            addr,
            &format!("GET /api/config HTTP/1.1\r\nHost: metal.dialtone.earth\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert!(r4.starts_with("HTTP/1.1 404"), "got: {r4}");

        // 5. Authorized GET /api/mesh with external Host header (Cloudflare Tunnel) -> 200 OK
        let r5 = raw_http_request(
            addr,
            &format!("GET /api/mesh HTTP/1.1\r\nHost: metal.dialtone.earth\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert!(r5.starts_with("HTTP/1.1 200"), "got: {r5}");
        assert!(r5.contains("Cache-Control: private, no-store"));
        assert!(r5.contains("\"nodes\""));

        // 6. Authorized GET /api/state -> 200 OK sanitized (no mesh_config, no secret)
        let r6 = raw_http_request(
            addr,
            &format!("GET /api/state HTTP/1.1\r\nHost: metal.dialtone.earth\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert!(r6.starts_with("HTTP/1.1 200"), "got: {r6}");
        assert!(!r6.contains("mesh_config"), "mesh_config leaked: {r6}");
        assert!(!r6.contains(test_secret), "secret leaked");
        assert!(r6.contains("\"node\":\"metal-gw-01\""));

        // 7. Authorized HEAD /api/mesh -> 200 OK with empty body
        let r7 = raw_http_request(
            addr,
            &format!("HEAD /api/mesh HTTP/1.1\r\nHost: metal.dialtone.earth\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert!(r7.starts_with("HTTP/1.1 200"), "got: {r7}");
        let body_part = r7.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
        assert!(body_part.is_empty(), "HEAD body not empty: {body_part}");

        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    fn raw_http_request(addr: std::net::SocketAddr, req: &str) -> String {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.write_all(req.as_bytes()).unwrap();
        let mut out = Vec::new();
        stream.read_to_end(&mut out).unwrap();
        String::from_utf8_lossy(&out).to_string()
    }

    #[test]
    fn post_blob_share_with_file_path_imports_8mb_file_without_http_body_limit() {
        let tmp_dir = env::temp_dir().join(format!("dialtone-api-bigblob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let big_file = tmp_dir.join("payload-8mb.bin");
        let total = 8 * 1024 * 1024 + 12345;
        std::fs::write(&big_file, vec![0x5au8; total]).unwrap();
        let (expected_digest, _) = crate::blob::digest_of_file(&big_file).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cfg = IrohTransportConfig::local_offline();
        let ep_addr = EndpointAddr::new(SecretKey::generate().public());
        let diag = build_diagnostics(&cfg, &ep_addr, None, "ep-bigblob");

        let mut seeded = NodeState::new_live(
            "node-big",
            "hub",
            &addr.to_string(),
            Blobs::open_blocking(&tmp_dir.join("blobs")).unwrap(),
            diag,
        );
        let bigblob_tok = concat!("dtk-", "bigblob-token-0123456789abcdef");
        seeded.api_token = bigblob_tok.to_string();
        let state = Arc::new(Mutex::new(seeded));
        let state_bg = state.clone();
        let handle = thread::spawn(move || {
            serve_http_blocking(listener, state_bg, Some(1)).unwrap();
        });

        let body = serde_json::to_string(&json!({
            "file_path": big_file.to_string_lossy()
        }))
        .unwrap();
        let req = format!(
            "POST /api/blob/share HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {bigblob_tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let resp = raw_http_request(addr, &req);
        handle.join().unwrap();

        assert!(resp.starts_with("HTTP/1.1 200 OK"), "got: {resp}");
        assert!(resp.contains(&expected_digest), "got: {resp}");
        assert!(resp.contains(&format!("\"bytes\":{total}")), "got: {resp}");
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn channel_log_api_appends_redacts_and_queries_scoped_by_channel() {
        let tmp_dir = env::temp_dir().join(format!("dialtone-api-chlog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cfg = IrohTransportConfig::local_offline();
        let sk = SecretKey::generate();
        let ep_addr = EndpointAddr::new(sk.public());
        let diag = build_diagnostics(&cfg, &ep_addr, None, "ep-chlog");

        let mut seeded = NodeState::new_live(
            "node-log",
            "hub",
            &addr.to_string(),
            Blobs::open_blocking(&tmp_dir.join("blobs")).unwrap(),
            diag,
        );
        let keys = seeded
            .mesh_config
            .apply_secret("alpha", concat!("dt-", "ApiLog_Test_Secret_2026_Key!"));
        let cid = keys.fingerprint();
        let log_store = crate::channel_log::ChannelLogStore::open(
            &crate::channel_log::channel_log_path(&tmp_dir, &cid),
            cid.clone(),
        )
        .unwrap();
        seeded.channel_log = Some(Arc::new(Mutex::new(log_store)));
        seeded.node_key = Some(sk);
        let test_tok = concat!("dtk-", "chlog-token-0123456789abcdef");
        seeded.api_token = test_tok.to_string();

        let state = Arc::new(Mutex::new(seeded));
        let state_bg = state.clone();
        let handle = thread::spawn(move || {
            serve_http_blocking(listener, state_bg, Some(3)).unwrap();
        });

        // 1. POST /api/channel/log appends and redacts secrets.
        let body = serde_json::to_string(&json!({
            "source": "task",
            "kind": "task.event",
            "task_id": "t-99",
            "message": concat!("task started with dt-", "MustNeverLeakSecret123456789")
        }))
        .unwrap();
        let req_post = format!(
            "POST /api/channel/log HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {test_tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let resp_post = raw_http_request(addr, &req_post);
        assert!(resp_post.starts_with("HTTP/1.1 200 OK"), "got: {resp_post}");
        assert!(
            !resp_post.contains("MustNeverLeakSecret"),
            "got: {resp_post}"
        );

        // 2. GET /api/channel/log?channel=<cid>&source=task returns the entry.
        let req_get = format!(
            "GET /api/channel/log?channel={cid}&source=task HTTP/1.1\r\nHost: localhost\r\n\r\n"
        );
        let resp_get = raw_http_request(addr, &req_get);
        assert!(resp_get.starts_with("HTTP/1.1 200 OK"), "got: {resp_get}");
        assert!(resp_get.contains("t-99"), "got: {resp_get}");
        assert!(!resp_get.contains("MustNeverLeakSecret"), "got: {resp_get}");

        // 3. GET /api/channel/log?channel=ch-other0000000 is rejected with 404.
        let req_other =
            "GET /api/channel/log?channel=ch-other0000000 HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let resp_other = raw_http_request(addr, req_other);
        assert!(resp_other.starts_with("HTTP/1.1 404"), "got: {resp_other}");

        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
