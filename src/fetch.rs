//! Fetch: ask one node for one thing, over QUIC (ALPN `dialtone/fetch/1`).
//!
//! Gossip carries everything every node needs, and nothing else (see `wire.rs`). A node
//! fetches from a peer only when someone asks:
//!
//! - `details`    what beats leave out, for the HUD's focused node: its devices, full probe,
//!   processes with their status, services, rolling summary, store, stats and transport;
//! - `probe_blob` a fresh probe blob's ticket, for a full probe to pull (`probe.rs`).
//! - `release`    the signed manifest of the release the node runs, for a node that sees a
//!   newer version in its beats (`update.rs`).
//!
//! One request per stream. The allowlist hook admits the connection and the QUIC handshake
//! proves which node answers.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{Endpoint, EndpointId};
use serde::{Deserialize, Serialize};

use crate::api::NodeState;

pub const ALPN: &[u8] = b"dialtone/fetch/1";
const MAX_REQUEST_BYTES: usize = 64 << 10;
const MAX_ANSWER_BYTES: usize = 16 << 20;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "get", rename_all = "snake_case")]
pub enum Request {
    Details,
    ProbeBlob,
    Release,
    KvSnapshot {
        channel_id: String,
        #[serde(default)]
        since_hlc_ms: Option<u64>,
        #[serde(default)]
        prefix: Option<String>,
    },
}

impl Request {
    fn name(&self) -> &'static str {
        match self {
            Request::Details => "details",
            Request::ProbeBlob => "probe_blob",
            Request::Release => "release",
            Request::KvSnapshot { .. } => "kv_snapshot",
        }
    }
}

/// Answers fetches from the node state.
#[derive(Clone, Debug)]
pub struct FetchHandler {
    state: Option<Arc<Mutex<NodeState>>>,
}

impl FetchHandler {
    pub fn new(state: Option<Arc<Mutex<NodeState>>>) -> Self {
        FetchHandler { state }
    }

    async fn answer(&self, request: &[u8]) -> Result<Vec<u8>, String> {
        let request: Request =
            serde_json::from_slice(request).map_err(|e| format!("bad request: {e}"))?;
        let state = self
            .state
            .clone()
            .ok_or("this node has no state to share")?;
        let json = match request {
            Request::Details => lock(&state)?.details_json(),
            Request::Release => {
                let signed = crate::update::Paths::current()?
                    .running_manifest()
                    .ok_or("this node runs no signed release")?;
                serde_json::to_value(signed).map_err(|e| e.to_string())?
            }
            Request::ProbeBlob => {
                // Writing to the store blocks; keep it off the async runtime.
                let ticket = tokio::task::spawn_blocking(move || share_probe_blob(&state))
                    .await
                    .map_err(|_| "probe blob task failed".to_string())??;
                serde_json::json!({ "ticket": ticket })
            }
            Request::KvSnapshot {
                channel_id,
                since_hlc_ms,
                prefix,
            } => {
                let (active_cid, kv_arc) = {
                    let st = lock(&state)?;
                    let cid = st
                        .mesh_config
                        .active_channel_keys()
                        .map(|k| k.fingerprint())
                        .unwrap_or_else(|| st.mesh_config.channel_fingerprint.clone());
                    (cid, st.channel_kv.clone())
                };
                if channel_id.is_empty() || channel_id != active_cid {
                    return Err(format!(
                        "kv_snapshot channel mismatch: requested '{channel_id}', active '{active_cid}'"
                    ));
                }
                let entries = match kv_arc {
                    Some(arc) => arc
                        .lock()
                        .map_err(|_| "channel kv lock poisoned".to_string())?
                        .snapshot_for_sync(since_hlc_ms, prefix.as_deref()),
                    None => Vec::new(),
                };
                serde_json::json!({
                    "channel_id": active_cid,
                    "entries": entries,
                })
            }
        };
        serde_json::to_vec(&json).map_err(|e| e.to_string())
    }
}

fn lock(state: &Arc<Mutex<NodeState>>) -> Result<std::sync::MutexGuard<'_, NodeState>, String> {
    state.lock().map_err(|_| "state poisoned".to_string())
}

/// Write a fresh probe blob and return its ticket. The node forgets it a few probes later
/// (`probe::expired`), so serving pulls does not grow the store.
fn share_probe_blob(state: &Arc<Mutex<NodeState>>) -> Result<String, String> {
    let (store, node) = {
        let st = state.lock().map_err(|_| "state poisoned".to_string())?;
        (st.store.clone().ok_or("no store")?, st.node.clone())
    };
    let payload = format!(
        "dialtone probe blob from {node} ({} ms)",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    let report = store.share_blob(payload.as_bytes(), None)?;
    if let Ok(mut st) = state.lock() {
        st.probe_blobs.push(report.digest);
    }
    Ok(report.ticket_uri)
}

impl ProtocolHandler for FetchHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        while let Ok((mut send, mut recv)) = connection.accept_bi().await {
            let request = recv
                .read_to_end(MAX_REQUEST_BYTES)
                .await
                .map_err(AcceptError::from_err)?;
            let body = match self.answer(&request).await {
                Ok(body) => body,
                Err(err) => {
                    serde_json::to_vec(&serde_json::json!({ "error": err })).unwrap_or_default()
                }
            };
            send.write_all(&body).await.map_err(AcceptError::from_err)?;
            send.finish().map_err(AcceptError::from_err)?;
        }
        Ok(())
    }
}

/// Connect to `peer` for fetches; the connection can carry many requests.
pub async fn connect(
    endpoint: &Endpoint,
    peer: EndpointId,
    timeout: Duration,
) -> Result<Connection, String> {
    tokio::time::timeout(timeout, endpoint.connect(peer, ALPN))
        .await
        .map_err(|_| format!("connect to {} timed out", peer.fmt_short()))?
        .map_err(|e| format!("connect to {}: {e}", peer.fmt_short()))
}

/// Send one request on an open connection and read the answer.
pub async fn request(
    conn: &Connection,
    request: Request,
    timeout: Duration,
) -> Result<serde_json::Value, String> {
    let exchange = async {
        let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
        let body = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
        send.write_all(&body).await.map_err(|e| e.to_string())?;
        send.finish().map_err(|e| e.to_string())?;
        let answer = recv
            .read_to_end(MAX_ANSWER_BYTES)
            .await
            .map_err(|e| e.to_string())?;
        let value: serde_json::Value =
            serde_json::from_slice(&answer).map_err(|e| format!("bad answer: {e}"))?;
        match value.get("error").and_then(|e| e.as_str()) {
            Some(err) => Err(err.to_string()),
            None => Ok(value),
        }
    };
    let name = request.name();
    tokio::time::timeout(timeout, exchange)
        .await
        .map_err(|_| format!("{name} timed out"))?
}

/// Connect, ask once, close.
async fn fetch_once(
    endpoint: &Endpoint,
    peer: EndpointId,
    what: Request,
    timeout: Duration,
) -> Result<serde_json::Value, String> {
    let conn = connect(endpoint, peer, timeout).await?;
    let answer = request(&conn, what, timeout).await;
    conn.close(0u32.into(), b"done");
    answer
}

/// Fetch `peer`'s details (see `NodeState::details_json`); refuses an answer naming another
/// node.
pub async fn details(
    endpoint: &Endpoint,
    peer: EndpointId,
    timeout: Duration,
) -> Result<serde_json::Value, String> {
    let value = fetch_once(endpoint, peer, Request::Details, timeout).await?;
    if value.get("node_id").and_then(|n| n.as_str()) != Some(peer.to_string().as_str()) {
        return Err(format!("{} answered for another node", peer.fmt_short()));
    }
    Ok(value)
}

/// Ask `peer` for a fresh probe blob; returns its ticket.
pub async fn probe_blob(
    endpoint: &Endpoint,
    peer: EndpointId,
    timeout: Duration,
) -> Result<String, String> {
    let value = fetch_once(endpoint, peer, Request::ProbeBlob, timeout).await?;
    value
        .get("ticket")
        .and_then(|t| t.as_str())
        .map(str::to_string)
        .ok_or_else(|| "answer has no ticket".to_string())
}

/// Ask `peer` for the signed manifest of the release it runs (verify it before use).
pub async fn release(
    endpoint: &Endpoint,
    peer: EndpointId,
    timeout: Duration,
) -> Result<crate::update::SignedManifest, String> {
    let value = fetch_once(endpoint, peer, Request::Release, timeout).await?;
    serde_json::from_value(value).map_err(|e| format!("bad release answer: {e}"))
}

/// Ask `peer` for a channel-scoped CRDT KV snapshot over QUIC (`dialtone/fetch/1`).
/// Callers must still verify each entry's Ed25519 signature and channel allowlist before merging.
pub async fn kv_snapshot(
    endpoint: &Endpoint,
    peer: EndpointId,
    channel_id: String,
    since_hlc_ms: Option<u64>,
    prefix: Option<String>,
    timeout: Duration,
) -> Result<Vec<crate::channel_kv::ChannelKvEntry>, String> {
    let value = fetch_once(
        endpoint,
        peer,
        Request::KvSnapshot {
            channel_id,
            since_hlc_ms,
            prefix,
        },
        timeout,
    )
    .await?;
    let entries = value
        .get("entries")
        .cloned()
        .ok_or_else(|| "kv_snapshot answer missing entries".to_string())?;
    serde_json::from_value(entries).map_err(|e| format!("bad kv_snapshot entries: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blob::Blobs;
    use crate::channel_kv::{channel_kv_path, ChannelKvStore, KvMergeMode};
    use crate::mesh::derive_channel_keys_v2;
    use crate::node::{build_endpoint_builder, IrohTransportConfig, IrohTransportDiagnostics};
    use iroh::address_lookup::MemoryLookup;

    #[test]
    fn kv_snapshot_anti_entropy_heals_partition_over_iroh_quic() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let dir = std::env::temp_dir().join(format!(
                "dialtone-fetch-kv-test-{}-{}",
                std::process::id(),
                crate::now_unix()
            ));
            let _ = std::fs::create_dir_all(&dir);

            let test_secret = concat!("dt-", "partition-heal-secret-999!");
            let keys = derive_channel_keys_v2("test", test_secret);
            let cid = keys.fingerprint();

            let key_a = iroh::SecretKey::generate();
            let key_b = iroh::SecretKey::generate();

            let cfg = IrohTransportConfig::local_offline();
            let mem_a = MemoryLookup::new();
            let ep_a = build_endpoint_builder(&cfg)
                .unwrap()
                .address_lookup(mem_a.clone())
                .secret_key(key_a.clone())
                .bind()
                .await
                .unwrap();
            let mem_b = MemoryLookup::new();
            let ep_b = build_endpoint_builder(&cfg)
                .unwrap()
                .address_lookup(mem_b.clone())
                .secret_key(key_b.clone())
                .bind()
                .await
                .unwrap();

            let mut store_a =
                ChannelKvStore::open(&channel_kv_path(&dir.join("a"), &cid), cid.clone()).unwrap();
            let mut store_b =
                ChannelKvStore::open(&channel_kv_path(&dir.join("b"), &cid), cid.clone()).unwrap();

            // Offline partition writes on A and B concurrently:
            store_a
                .put_signed(
                    &key_a,
                    "node-a",
                    "loopclimber/node/task-a",
                    "{\"id\":\"task-a\",\"title\":\"Written offline on A\"}",
                    KvMergeMode::Lww,
                    0,
                    None,
                    None,
                )
                .unwrap();
            store_a
                .put_signed(
                    &key_a,
                    "node-a",
                    "loopclimber/verifier/task-shared",
                    "sha256:immutable-first-lock",
                    KvMergeMode::FirstWins,
                    0,
                    None,
                    None,
                )
                .unwrap();

            std::thread::sleep(Duration::from_millis(5));
            store_b
                .put_signed(
                    &key_b,
                    "node-b",
                    "loopclimber/node/task-b",
                    "{\"id\":\"task-b\",\"title\":\"Written offline on B\"}",
                    KvMergeMode::Lww,
                    0,
                    None,
                    None,
                )
                .unwrap();
            store_b
                .put_signed(
                    &key_b,
                    "node-b",
                    "loopclimber/verifier/task-shared",
                    "sha256:later-overwrite-attempt",
                    KvMergeMode::FirstWins,
                    0,
                    None,
                    None,
                )
                .unwrap();

            let kv_a = Arc::new(Mutex::new(store_a));
            let kv_b = Arc::new(Mutex::new(store_b));

            let mut state_a = NodeState::new_live(
                "node-a",
                "hub",
                "127.0.0.1:0",
                Blobs::open_blocking(&dir.join("a/blobs")).unwrap(),
                IrohTransportDiagnostics::default(),
            );
            state_a.mesh_config.channel = "test".to_string();
            state_a.mesh_config.secret_key = Some(test_secret.to_string());
            state_a.mesh_config.channel_fingerprint = cid.clone();
            state_a.channel_kv = Some(kv_a.clone());

            let mut state_b = NodeState::new_live(
                "node-b",
                "hub",
                "127.0.0.1:0",
                Blobs::open_blocking(&dir.join("b/blobs")).unwrap(),
                IrohTransportDiagnostics::default(),
            );
            state_b.mesh_config.channel = "test".to_string();
            state_b.mesh_config.secret_key = Some(test_secret.to_string());
            state_b.mesh_config.channel_fingerprint = cid.clone();
            state_b.channel_kv = Some(kv_b.clone());

            let router_a = iroh::protocol::Router::builder(ep_a.clone())
                .accept(ALPN, FetchHandler::new(Some(Arc::new(Mutex::new(state_a)))))
                .spawn();
            let router_b = iroh::protocol::Router::builder(ep_b.clone())
                .accept(ALPN, FetchHandler::new(Some(Arc::new(Mutex::new(state_b)))))
                .spawn();

            // Direct loopback addresses (zero internet/relay).
            mem_a.add_endpoint_info(ep_b.addr());
            mem_b.add_endpoint_info(ep_a.addr());

            // Partition heals: B fetches A's snapshot over QUIC, A fetches B's snapshot over QUIC.
            let from_a = kv_snapshot(
                &ep_b,
                ep_a.id(),
                cid.clone(),
                None,
                Some("loopclimber/".to_string()),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
            let from_b = kv_snapshot(
                &ep_a,
                ep_b.id(),
                cid.clone(),
                None,
                Some("loopclimber/".to_string()),
                Duration::from_secs(5),
            )
            .await
            .unwrap();

            for e in from_a {
                kv_b.lock().unwrap().merge_verified(e).unwrap();
            }
            for e in from_b {
                kv_a.lock().unwrap().merge_verified(e).unwrap();
            }

            // Both peers must converge to identical KV state, preserving A's immutable FirstWins lock!
            let snap_a = kv_a.lock().unwrap().snapshot_for_sync(None, None);
            let snap_b = kv_b.lock().unwrap().snapshot_for_sync(None, None);
            assert_eq!(snap_a, snap_b);
            assert_eq!(snap_a.len(), 3);
            assert_eq!(
                kv_b.lock()
                    .unwrap()
                    .get("loopclimber/verifier/task-shared", false)
                    .unwrap()
                    .value,
                "sha256:immutable-first-lock"
            );

            let _ = router_a.shutdown().await;
            let _ = router_b.shutdown().await;
            let _ = std::fs::remove_dir_all(&dir);
        });
    }
}


