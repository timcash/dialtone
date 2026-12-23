//! Built-in channel-scoped, encrypted, signed, eventually-consistent CRDT key-value store
//! (`dialtone kv`) synced over Iroh Gossip (`dialtone.channel.kv.v1:`) with QUIC anti-entropy
//! catch-up over `dialtone/fetch/1` and optional large-value references in `iroh-blobs`.
//!
//! Every channel gets its own CRDT map keyed by UTF-8 `key`:
//! - Encryption key derived via RFC 5869 HKDF-SHA256 from `ChannelKeys` with label
//!   `"dialtone/channel-kv/v1"` (never the raw channel secret).
//! - Dedicated gossip topic `SHA256("dialtone.channel.kv.v1:" || beats_topic_id)`.
//! - Every mutation (put or tombstone delete) is Ed25519-signed by `author_node_id` and
//!   AEAD-sealed with XChaCha20-Poly1305 bound to `channel_id` via AAD.
//! - Deterministic CRDT conflict resolution supports three merge semantics:
//!   - `lww` (default): Last-Writer-Wins ordered by `(hlc_ms, hlc_seq, author_node_id)`.
//!   - `monotonic`: Join-semilattice ordered by `(rank, hlc_ms, hlc_seq, author_node_id)` so
//!     monotonic stage progressions never regress across network partitions.
//!   - `first_wins`: Immutable first-write-wins ordered by lowest `(hlc_ms, hlc_seq, author_node_id)`
//!     for non-deleted entries (ideal for immutable verifier hashes).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    XChaCha20Poly1305, XNonce,
};
use iroh_gossip::TopicId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::mesh::{channel_dir, ChannelKeys};

pub const CHANNEL_KV_KEY_LABEL: &str = "dialtone/channel-kv/v1";
pub const CHANNEL_KV_MAGIC: &[u8; 4] = b"dtk1";
pub const MAX_CHANNEL_KV_KEY_BYTES: usize = 256;
pub const MAX_CHANNEL_KV_VALUE_BYTES: usize = 32 * 1024;
pub const MAX_CHANNEL_KV_FRAME_BYTES: usize = 48 * 1024;
pub const MAX_CHANNEL_KV_KEYS: usize = 20_000;
pub const MAX_CHANNEL_KV_FILE_BYTES: u64 = 16 * 1024 * 1024;

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_LEN: usize = 64;
    let mut k_block = [0u8; BLOCK_LEN];
    if key.len() > BLOCK_LEN {
        let hashed: [u8; 32] = Sha256::digest(key).into();
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut i_key_pad = [0x36u8; BLOCK_LEN];
    let mut o_key_pad = [0x5cu8; BLOCK_LEN];
    for i in 0..BLOCK_LEN {
        i_key_pad[i] ^= k_block[i];
        o_key_pad[i] ^= k_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(i_key_pad);
    inner.update(data);
    let inner_hash: [u8; 32] = inner.finalize().into();

    let mut outer = Sha256::new();
    outer.update(o_key_pad);
    outer.update(inner_hash);
    outer.finalize().into()
}

/// Derive the 32-byte channel KV encryption key via RFC 5869 HKDF-SHA256 from `ChannelKeys`
/// with label `"dialtone/channel-kv/v1"`.
pub fn derive_channel_kv_key(keys: &ChannelKeys) -> [u8; 32] {
    let mut ikm = [0u8; 64];
    ikm[..32].copy_from_slice(&keys.enc_key);
    ikm[32..].copy_from_slice(&keys.auth_key);
    let prk = hmac_sha256(keys.topic_id.as_bytes(), &ikm);

    let mut msg = Vec::with_capacity(CHANNEL_KV_KEY_LABEL.len() + 1);
    msg.extend_from_slice(CHANNEL_KV_KEY_LABEL.as_bytes());
    msg.push(0x01);
    hmac_sha256(&prk, &msg)
}

/// Dedicated gossip topic for channel-scoped CRDT KV mutations.
pub fn channel_kv_topic_id(beats_topic: TopicId) -> TopicId {
    let mut hasher = Sha256::new();
    hasher.update(b"dialtone.channel.kv.v1:");
    hasher.update(beats_topic.as_bytes());
    let digest: [u8; 32] = hasher.finalize().into();
    TopicId::from_bytes(digest)
}

/// On-disk path for a channel's durable CRDT KV journal:
/// `<state_dir>/channels/<channel_id>/channel-kv.jsonl`.
pub fn channel_kv_path(state_dir: &Path, channel_id: &str) -> PathBuf {
    channel_dir(state_dir, channel_id).join("channel-kv.jsonl")
}

/// Merge semantics for a key in the channel CRDT KV store.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KvMergeMode {
    /// Standard Last-Writer-Wins ordered by `(hlc_ms, hlc_seq, author_node_id)`.
    #[default]
    Lww,
    /// Monotonic join-semilattice ordered by `(rank, hlc_ms, hlc_seq, author_node_id)`.
    Monotonic,
    /// Immutable first-write-wins ordered by lowest `(hlc_ms, hlc_seq, author_node_id)`
    /// among non-deleted entries.
    FirstWins,
}

impl KvMergeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            KvMergeMode::Lww => "lww",
            KvMergeMode::Monotonic => "monotonic",
            KvMergeMode::FirstWins => "first_wins",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "lww" => Ok(KvMergeMode::Lww),
            "monotonic" => Ok(KvMergeMode::Monotonic),
            "first_wins" | "first-wins" | "immutable" => Ok(KvMergeMode::FirstWins),
            other => Err(format!(
                "invalid kv merge mode '{other}' (expected lww, monotonic, or first_wins)"
            )),
        }
    }

    fn precedence(self) -> u8 {
        match self {
            KvMergeMode::Lww => 0,
            KvMergeMode::Monotonic => 1,
            KvMergeMode::FirstWins => 2,
        }
    }
}

pub fn validate_kv_key(key: &str) -> Result<(), String> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err("kv key must not be empty".to_string());
    }
    if trimmed != key {
        return Err("kv key must not have leading or trailing whitespace".to_string());
    }
    if key.len() > MAX_CHANNEL_KV_KEY_BYTES {
        return Err(format!(
            "kv key exceeds max length ({} > {MAX_CHANNEL_KV_KEY_BYTES})",
            key.len()
        ));
    }
    if key.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("kv key must not contain control characters".to_string());
    }
    Ok(())
}

/// One signed CRDT key-value mutation (live value or tombstone).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelKvEntry {
    pub channel_id: String,
    pub key: String,
    pub value: String,
    #[serde(default)]
    pub deleted: bool,
    #[serde(default)]
    pub mode: KvMergeMode,
    #[serde(default)]
    pub rank: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_ticket: Option<String>,
    pub hlc_ms: u64,
    pub hlc_seq: u32,
    pub author_node_id: String,
    pub author_node: String,
    pub sig_hex: String,
}

impl ChannelKvEntry {
    pub fn hlc_tuple(&self) -> (u64, u32, &str) {
        (self.hlc_ms, self.hlc_seq, self.author_node_id.as_str())
    }

    /// Canonical byte payload signed by `author_node_id`'s Ed25519 key.
    pub fn canonical_signing_bytes(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(160 + self.key.len() + self.value.len());
        buf.extend_from_slice(b"dialtone.channel.kv.entry.v1\0");
        let deleted_str = if self.deleted { "1" } else { "0" };
        let rank_str = self.rank.to_string();
        let hlc_ms_str = self.hlc_ms.to_string();
        let hlc_seq_str = self.hlc_seq.to_string();
        for part in [
            self.channel_id.as_str(),
            self.key.as_str(),
            self.value.as_str(),
            deleted_str,
            self.mode.as_str(),
            rank_str.as_str(),
            self.blob_hash.as_deref().unwrap_or(""),
            self.blob_ticket.as_deref().unwrap_or(""),
            hlc_ms_str.as_str(),
            hlc_seq_str.as_str(),
            self.author_node_id.as_str(),
            self.author_node.as_str(),
        ] {
            buf.extend_from_slice(&(part.len() as u32).to_be_bytes());
            buf.extend_from_slice(part.as_bytes());
        }
        buf
    }

    pub fn sign(&mut self, key: &iroh::SecretKey) {
        let payload = self.canonical_signing_bytes();
        let sig = key.sign(&payload);
        self.sig_hex = crate::hex_encode(&sig.to_bytes());
    }

    pub fn verify_signature(&self) -> Result<(), String> {
        validate_kv_key(&self.key)?;
        if self.value.len() > MAX_CHANNEL_KV_VALUE_BYTES {
            return Err(format!(
                "kv value exceeds max size ({} > {MAX_CHANNEL_KV_VALUE_BYTES})",
                self.value.len()
            ));
        }
        let pubkey: iroh::PublicKey = self
            .author_node_id
            .trim()
            .parse()
            .map_err(|_| format!("invalid author_node_id '{}'", self.author_node_id))?;
        let sig_vec = crate::hex_decode(&self.sig_hex)?;
        let sig_bytes: [u8; 64] = sig_vec
            .try_into()
            .map_err(|_| "channel kv signature must be 64 bytes".to_string())?;
        let payload = self.canonical_signing_bytes();
        pubkey
            .verify(&payload, &iroh::Signature::from_bytes(&sig_bytes))
            .map_err(|_| {
                format!(
                    "channel kv signature verification failed for author {}",
                    self.author_node_id
                )
            })
    }
}

/// Deterministic, commutative, associative, idempotent CRDT winner check.
/// Returns `true` if `incoming` supersedes `current`.
pub fn kv_entry_wins(incoming: &ChannelKvEntry, current: &ChannelKvEntry) -> bool {
    if incoming == current {
        return false;
    }
    // Never let a weaker merge mode downgrade a stronger invariant across partitions.
    let eff_mode = if incoming.mode.precedence() >= current.mode.precedence() {
        incoming.mode
    } else {
        current.mode
    };
    match eff_mode {
        KvMergeMode::FirstWins => {
            // Non-deleted FirstWins entry beats any LWW/Monotonic or deleted entry.
            let inc_live_fw = incoming.mode == KvMergeMode::FirstWins && !incoming.deleted;
            let cur_live_fw = current.mode == KvMergeMode::FirstWins && !current.deleted;
            match (inc_live_fw, cur_live_fw) {
                (true, false) => true,
                (false, true) => false,
                (true, true) => incoming.hlc_tuple() < current.hlc_tuple(),
                (false, false) => incoming.hlc_tuple() > current.hlc_tuple(),
            }
        }
        KvMergeMode::Monotonic => {
            let inc_mono = incoming.mode == KvMergeMode::Monotonic;
            let cur_mono = current.mode == KvMergeMode::Monotonic;
            match (inc_mono, cur_mono) {
                (true, false) => true,
                (false, true) => false,
                (true, true) => {
                    // Non-deleted higher rank wins; tombstones only win if rank is strictly higher.
                    (incoming.rank, !incoming.deleted, incoming.hlc_tuple())
                        > (current.rank, !current.deleted, current.hlc_tuple())
                }
                (false, false) => incoming.hlc_tuple() > current.hlc_tuple(),
            }
        }
        KvMergeMode::Lww => incoming.hlc_tuple() > current.hlc_tuple(),
    }
}

fn kv_aad(channel_id: &str) -> Vec<u8> {
    format!("dialtone.channel.kv.v1:{channel_id}").into_bytes()
}

/// Seal a signed `ChannelKvEntry` with XChaCha20-Poly1305 under `derive_channel_kv_key(keys)`.
pub fn seal_kv_entry(entry: &ChannelKvEntry, keys: &ChannelKeys) -> Result<Vec<u8>, String> {
    let expected_cid = keys.fingerprint();
    if entry.channel_id != expected_cid {
        return Err(format!(
            "kv entry channel_id '{}' does not match active channel '{expected_cid}'",
            entry.channel_id
        ));
    }
    entry.verify_signature()?;
    let plaintext = serde_json::to_vec(entry).map_err(|e| format!("encode kv entry: {e}"))?;
    let kv_key = derive_channel_kv_key(keys);
    let rand_bytes = iroh::SecretKey::generate().to_bytes();
    let nonce_bytes = &rand_bytes[..24];
    let nonce = XNonce::from_slice(nonce_bytes);
    let cipher = XChaCha20Poly1305::new((&kv_key).into());
    let aad = kv_aad(&expected_cid);
    let ciphertext = cipher
        .encrypt(
            nonce,
            Payload {
                msg: &plaintext,
                aad: &aad,
            },
        )
        .map_err(|_| "channel kv encryption failed".to_string())?;
    let mut frame = Vec::with_capacity(CHANNEL_KV_MAGIC.len() + 24 + ciphertext.len());
    frame.extend_from_slice(CHANNEL_KV_MAGIC);
    frame.extend_from_slice(nonce_bytes);
    frame.extend_from_slice(&ciphertext);
    if frame.len() > MAX_CHANNEL_KV_FRAME_BYTES {
        return Err(format!(
            "channel kv frame exceeds max size ({} > {MAX_CHANNEL_KV_FRAME_BYTES})",
            frame.len()
        ));
    }
    Ok(frame)
}

/// Decrypt and authenticate a channel KV gossip frame using `derive_channel_kv_key(keys)`,
/// verifying `channel_id` and the author's Ed25519 signature.
pub fn open_kv_entry(frame: &[u8], keys: &ChannelKeys) -> Result<ChannelKvEntry, String> {
    if frame.len() > MAX_CHANNEL_KV_FRAME_BYTES {
        return Err("channel kv frame too large".to_string());
    }
    let Some(rest) = frame.strip_prefix(CHANNEL_KV_MAGIC.as_slice()) else {
        return Err("channel kv frame has invalid magic".to_string());
    };
    if rest.len() < 24 + 16 {
        return Err("channel kv frame too short".to_string());
    }
    let (nonce_bytes, ciphertext) = rest.split_at(24);
    let expected_cid = keys.fingerprint();
    let kv_key = derive_channel_kv_key(keys);
    let cipher = XChaCha20Poly1305::new((&kv_key).into());
    let aad = kv_aad(&expected_cid);
    let plaintext = cipher
        .decrypt(
            XNonce::from_slice(nonce_bytes),
            Payload {
                msg: ciphertext,
                aad: &aad,
            },
        )
        .map_err(|_| {
            "channel kv decryption failed (wrong channel key or tampered frame)".to_string()
        })?;
    let entry: ChannelKvEntry =
        serde_json::from_slice(&plaintext).map_err(|e| format!("decode kv entry: {e}"))?;
    if entry.channel_id != expected_cid {
        return Err(format!(
            "channel kv channel_id mismatch: expected '{expected_cid}', got '{}'",
            entry.channel_id
        ));
    }
    entry.verify_signature()?;
    Ok(entry)
}

#[derive(Clone, Debug, Default)]
pub struct ChannelKvQuery {
    pub prefix: Option<String>,
    pub include_deleted: bool,
    pub since_hlc_ms: Option<u64>,
    pub limit: Option<usize>,
}

/// Durable, channel-scoped CRDT key-value store backed by JSONL.
#[derive(Debug)]
pub struct ChannelKvStore {
    path: PathBuf,
    channel_id: String,
    entries: BTreeMap<String, ChannelKvEntry>,
    last_hlc_ms: u64,
    last_hlc_seq: u32,
}

impl ChannelKvStore {
    pub fn open(path: &Path, channel_id: String) -> Result<Self, String> {
        let mut store = ChannelKvStore {
            path: path.to_path_buf(),
            channel_id: channel_id.clone(),
            entries: BTreeMap::new(),
            last_hlc_ms: 0,
            last_hlc_seq: 0,
        };
        if path.exists() {
            let content = fs::read_to_string(path)
                .map_err(|e| format!("read channel kv {}: {e}", path.display()))?;
            for line in content.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(entry) = serde_json::from_str::<ChannelKvEntry>(trimmed) {
                    if entry.channel_id == channel_id && entry.verify_signature().is_ok() {
                        store.observe_hlc(entry.hlc_ms, entry.hlc_seq);
                        let should_insert = match store.entries.get(&entry.key) {
                            Some(cur) => kv_entry_wins(&entry, cur),
                            None => true,
                        };
                        if should_insert {
                            store.entries.insert(entry.key.clone(), entry);
                        }
                    }
                }
            }
        }
        Ok(store)
    }

    pub fn channel_id(&self) -> &str {
        &self.channel_id
    }

    pub fn max_hlc_ms(&self) -> u64 {
        self.last_hlc_ms
    }

    pub fn len(&self) -> usize {
        self.entries.values().filter(|e| !e.deleted).count()
    }

    pub fn total_including_tombstones(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn observe_hlc(&mut self, remote_ms: u64, remote_seq: u32) {
        if remote_ms > self.last_hlc_ms {
            self.last_hlc_ms = remote_ms;
            self.last_hlc_seq = remote_seq;
        } else if remote_ms == self.last_hlc_ms && remote_seq > self.last_hlc_seq {
            self.last_hlc_seq = remote_seq;
        }
    }

    fn next_hlc(&mut self) -> (u64, u32) {
        let wall = now_unix_ms();
        if wall > self.last_hlc_ms {
            self.last_hlc_ms = wall;
            self.last_hlc_seq = 0;
        } else {
            self.last_hlc_seq = self.last_hlc_seq.saturating_add(1);
        }
        (self.last_hlc_ms, self.last_hlc_seq)
    }

    /// Create, sign, locally merge, and persist a put mutation.
    /// Returns `(winning_entry, changed)` so callers know whether the write superseded
    /// an existing entry (for instance, a `first_wins` or higher-rank `monotonic` key).
    #[allow(clippy::too_many_arguments)]
    pub fn put_signed(
        &mut self,
        node_key: &iroh::SecretKey,
        author_node: &str,
        key: &str,
        value: &str,
        mode: KvMergeMode,
        rank: u64,
        blob_hash: Option<String>,
        blob_ticket: Option<String>,
    ) -> Result<(ChannelKvEntry, bool), String> {
        validate_kv_key(key)?;
        if value.len() > MAX_CHANNEL_KV_VALUE_BYTES {
            return Err(format!(
                "kv value exceeds max size ({} > {MAX_CHANNEL_KV_VALUE_BYTES})",
                value.len()
            ));
        }
        if !self.entries.contains_key(key) && self.entries.len() >= MAX_CHANNEL_KV_KEYS {
            return Err(format!(
                "channel kv store reached max keys ({MAX_CHANNEL_KV_KEYS})"
            ));
        }
        let (hlc_ms, hlc_seq) = self.next_hlc();
        let mut entry = ChannelKvEntry {
            channel_id: self.channel_id.clone(),
            key: key.to_string(),
            value: value.to_string(),
            deleted: false,
            mode,
            rank,
            blob_hash,
            blob_ticket,
            hlc_ms,
            hlc_seq,
            author_node_id: node_key.public().to_string(),
            author_node: author_node.to_string(),
            sig_hex: String::new(),
        };
        entry.sign(node_key);
        let changed = self.merge_verified(entry.clone())?;
        let winner = self.entries.get(key).cloned().unwrap_or(entry);
        Ok((winner, changed))
    }

    /// Create, sign, locally merge, and persist a tombstone delete mutation.
    pub fn delete_signed(
        &mut self,
        node_key: &iroh::SecretKey,
        author_node: &str,
        key: &str,
    ) -> Result<(ChannelKvEntry, bool), String> {
        validate_kv_key(key)?;
        let (hlc_ms, hlc_seq) = self.next_hlc();
        let mut entry = ChannelKvEntry {
            channel_id: self.channel_id.clone(),
            key: key.to_string(),
            value: String::new(),
            deleted: true,
            mode: KvMergeMode::Lww,
            rank: 0,
            blob_hash: None,
            blob_ticket: None,
            hlc_ms,
            hlc_seq,
            author_node_id: node_key.public().to_string(),
            author_node: author_node.to_string(),
            sig_hex: String::new(),
        };
        entry.sign(node_key);
        let changed = self.merge_verified(entry.clone())?;
        let winner = self.entries.get(key).cloned().unwrap_or(entry);
        Ok((winner, changed))
    }

    /// Verify and merge a remote or local signed KV entry. Returns `true` if the entry
    /// superseded the current state for `entry.key`.
    pub fn merge_verified(&mut self, entry: ChannelKvEntry) -> Result<bool, String> {
        if entry.channel_id != self.channel_id {
            return Err(format!(
                "kv entry channel_id '{}' does not match store channel '{}'",
                entry.channel_id, self.channel_id
            ));
        }
        entry.verify_signature()?;
        self.observe_hlc(entry.hlc_ms, entry.hlc_seq);
        if !self.entries.contains_key(&entry.key) && self.entries.len() >= MAX_CHANNEL_KV_KEYS {
            return Err(format!(
                "channel kv store reached max keys ({MAX_CHANNEL_KV_KEYS})"
            ));
        }
        let wins = match self.entries.get(&entry.key) {
            Some(current) => kv_entry_wins(&entry, current),
            None => true,
        };
        if !wins {
            return Ok(false);
        }
        self.entries.insert(entry.key.clone(), entry.clone());
        self.append_disk(&entry)?;
        self.compact_if_needed()?;
        Ok(true)
    }

    pub fn get(&self, key: &str, include_deleted: bool) -> Option<ChannelKvEntry> {
        let entry = self.entries.get(key)?;
        if entry.deleted && !include_deleted {
            return None;
        }
        Some(entry.clone())
    }

    pub fn query(&self, filter: &ChannelKvQuery) -> Vec<ChannelKvEntry> {
        let mut out = Vec::new();
        for entry in self.entries.values() {
            if entry.deleted && !filter.include_deleted {
                continue;
            }
            if let Some(ref prefix) = filter.prefix {
                if !prefix.is_empty() && !entry.key.starts_with(prefix) {
                    continue;
                }
            }
            if let Some(since) = filter.since_hlc_ms {
                if entry.hlc_ms < since {
                    continue;
                }
            }
            out.push(entry.clone());
            if let Some(limit) = filter.limit {
                if limit > 0 && out.len() >= limit {
                    break;
                }
            }
        }
        out
    }

    /// Snapshot entries (including tombstones) for QUIC anti-entropy sync.
    pub fn snapshot_for_sync(
        &self,
        since_hlc_ms: Option<u64>,
        prefix: Option<&str>,
    ) -> Vec<ChannelKvEntry> {
        self.query(&ChannelKvQuery {
            prefix: prefix.map(|s| s.to_string()),
            include_deleted: true,
            since_hlc_ms,
            limit: None,
        })
    }

    fn append_disk(&self, entry: &ChannelKvEntry) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create channel kv dir {}: {e}", parent.display()))?;
        }
        let mut line = serde_json::to_string(entry).map_err(|e| format!("encode kv line: {e}"))?;
        line.push('\n');
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| format!("open channel kv {}: {e}", self.path.display()))?;
        f.write_all(line.as_bytes())
            .map_err(|e| format!("write channel kv {}: {e}", self.path.display()))?;
        Ok(())
    }

    fn compact_if_needed(&self) -> Result<(), String> {
        let Ok(meta) = fs::metadata(&self.path) else {
            return Ok(());
        };
        if meta.len() <= MAX_CHANNEL_KV_FILE_BYTES {
            return Ok(());
        }
        let tmp = self.path.with_extension("jsonl.tmp");
        let mut out = String::new();
        for entry in self.entries.values() {
            let line = serde_json::to_string(entry).map_err(|e| format!("encode kv line: {e}"))?;
            out.push_str(&line);
            out.push('\n');
        }
        fs::write(&tmp, out).map_err(|e| format!("write compacted kv {}: {e}", tmp.display()))?;
        fs::rename(&tmp, &self.path)
            .map_err(|e| format!("rename compacted kv {}: {e}", self.path.display()))?;
        Ok(())
    }
}

/// Result of a QUIC `dialtone/fetch/1` anti-entropy CRDT KV sync pass.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct KvSyncReport {
    pub channel_id: String,
    pub peers_tried: usize,
    pub peers_synced: usize,
    pub entries_received: usize,
    pub entries_merged: usize,
    pub errors: Vec<String>,
}

/// Control request sent from local API (`POST /api/kv/sync`) to the Mesh actor.
pub struct KvSyncRequest {
    pub peer: Option<String>,
    pub since_hlc_ms: Option<u64>,
    pub prefix: Option<String>,
    pub reply: std::sync::mpsc::Sender<KvSyncReport>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::derive_channel_keys_v2;
    use crate::node::{build_endpoint_builder, IrohTransportConfig};
    use futures_lite::StreamExt;
    use iroh::address_lookup::MemoryLookup;
    use iroh::protocol::Router;
    use iroh_gossip::{Event as GossipEvent, Gossip, ALPN as GOSSIP_ALPN};
    use std::time::Duration;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "dialtone-kv-test-{name}-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn channel_kv_lww_first_wins_monotonic_and_tombstone_convergence() {
        let dir = temp_dir("crdt-modes");
        let keys = derive_channel_keys_v2("alpha", concat!("dt-", "kv-crdt-test-secret-001!"));
        let cid = keys.fingerprint();
        let node_a = iroh::SecretKey::generate();
        let node_b = iroh::SecretKey::generate();

        let mut store_a =
            ChannelKvStore::open(&channel_kv_path(&dir.join("a"), &cid), cid.clone()).unwrap();
        let mut store_b =
            ChannelKvStore::open(&channel_kv_path(&dir.join("b"), &cid), cid.clone()).unwrap();

        // 1. FirstWins: node_a locks verifier_sha256; node_b tries to overwrite later -> node_a wins on BOTH peers.
        let (v_a, changed_a) = store_a
            .put_signed(
                &node_a,
                "node-a",
                "loopclimber/verifier/task-1",
                "sha256:aaaa",
                KvMergeMode::FirstWins,
                0,
                None,
                None,
            )
            .unwrap();
        assert!(changed_a);

        // Advance node_b's clock slightly ahead and try to overwrite with LWW or FirstWins.
        store_b.observe_hlc(v_a.hlc_ms + 50, 0);
        let (v_b, _) = store_b
            .put_signed(
                &node_b,
                "node-b",
                "loopclimber/verifier/task-1",
                "sha256:bbbb-tamper",
                KvMergeMode::FirstWins,
                0,
                None,
                None,
            )
            .unwrap();
        let (del_b, _) = store_b
            .delete_signed(&node_b, "node-b", "loopclimber/verifier/task-1")
            .unwrap();

        // Exchange in opposite orders to verify commutativity.
        assert!(!store_a.merge_verified(v_b.clone()).unwrap());
        assert!(!store_a.merge_verified(del_b.clone()).unwrap());
        assert!(store_b.merge_verified(v_a.clone()).unwrap());

        assert_eq!(
            store_a
                .get("loopclimber/verifier/task-1", false)
                .unwrap()
                .value,
            "sha256:aaaa"
        );
        assert_eq!(
            store_b
                .get("loopclimber/verifier/task-1", false)
                .unwrap()
                .value,
            "sha256:aaaa"
        );

        // 2. Monotonic: rank=2 (work) always beats rank=1 (test_lock) even if rank=1 has a higher HLC.
        let (stage_work, _) = store_a
            .put_signed(
                &node_a,
                "node-a",
                "loopclimber/stage/task-1",
                "work",
                KvMergeMode::Monotonic,
                2,
                None,
                None,
            )
            .unwrap();
        store_b.observe_hlc(stage_work.hlc_ms + 1000, 0);
        let (stage_stale, _) = store_b
            .put_signed(
                &node_b,
                "node-b",
                "loopclimber/stage/task-1",
                "test_lock",
                KvMergeMode::Monotonic,
                1,
                None,
                None,
            )
            .unwrap();
        assert!(!store_a.merge_verified(stage_stale.clone()).unwrap());
        assert!(store_b.merge_verified(stage_work.clone()).unwrap());
        assert_eq!(
            store_a
                .get("loopclimber/stage/task-1", false)
                .unwrap()
                .value,
            "work"
        );
        assert_eq!(
            store_b
                .get("loopclimber/stage/task-1", false)
                .unwrap()
                .value,
            "work"
        );

        // 3. LWW + Tombstone delete propagates and hides deleted key on both peers.
        let (n1, _) = store_a
            .put_signed(
                &node_a,
                "node-a",
                "loopclimber/node/temp-task",
                "{\"id\":\"temp-task\"}",
                KvMergeMode::Lww,
                0,
                None,
                None,
            )
            .unwrap();
        store_b.merge_verified(n1).unwrap();
        assert!(store_b.get("loopclimber/node/temp-task", false).is_some());
        let (tomb, changed_del) = store_b
            .delete_signed(&node_b, "node-b", "loopclimber/node/temp-task")
            .unwrap();
        assert!(changed_del);
        assert!(store_a.merge_verified(tomb).unwrap());
        assert!(store_a.get("loopclimber/node/temp-task", false).is_none());
        assert!(
            store_a
                .get("loopclimber/node/temp-task", true)
                .unwrap()
                .deleted
        );

        // 4. Tampered signature is rejected.
        let mut tampered = stage_work.clone();
        tampered.value = "promoted".to_string();
        assert!(store_b.merge_verified(tampered).is_err());

        // 5. Persistence round-trip recovers identical state.
        let reopened =
            ChannelKvStore::open(&channel_kv_path(&dir.join("a"), &cid), cid.clone()).unwrap();
        assert_eq!(
            reopened
                .get("loopclimber/verifier/task-1", false)
                .unwrap()
                .value,
            "sha256:aaaa"
        );
        assert_eq!(
            reopened
                .get("loopclimber/stage/task-1", false)
                .unwrap()
                .value,
            "work"
        );
        assert!(reopened.get("loopclimber/node/temp-task", false).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn channel_kv_gossips_live_over_iroh_and_isolates_channels() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let dir = temp_dir("iroh-gossip");
            let keys_a =
                derive_channel_keys_v2("alpha", concat!("dt-", "kv-gossip-channel-alpha-1!"));
            let keys_b =
                derive_channel_keys_v2("beta", concat!("dt-", "kv-gossip-channel-beta-2!"));
            let topic_a = channel_kv_topic_id(keys_a.topic_id);
            let topic_b = channel_kv_topic_id(keys_b.topic_id);
            assert_ne!(topic_a, topic_b);
            assert_ne!(
                derive_channel_kv_key(&keys_a),
                derive_channel_kv_key(&keys_b)
            );

            let key_a1 = iroh::SecretKey::generate();
            let key_a2 = iroh::SecretKey::generate();

            let cfg = IrohTransportConfig::local_offline();
            let l_a1 = MemoryLookup::new();
            let ep_a1 = build_endpoint_builder(&cfg)
                .unwrap()
                .address_lookup(l_a1.clone())
                .secret_key(key_a1.clone())
                .bind()
                .await
                .unwrap();
            let l_a2 = MemoryLookup::new();
            let ep_a2 = build_endpoint_builder(&cfg)
                .unwrap()
                .address_lookup(l_a2.clone())
                .secret_key(key_a2.clone())
                .bind()
                .await
                .unwrap();

            let gossip_a1 = Gossip::builder().spawn(ep_a1.clone());
            let gossip_a2 = Gossip::builder().spawn(ep_a2.clone());

            let router_a1 = Router::builder(ep_a1.clone())
                .accept(GOSSIP_ALPN, gossip_a1.clone())
                .spawn();
            let router_a2 = Router::builder(ep_a2.clone())
                .accept(GOSSIP_ALPN, gossip_a2.clone())
                .spawn();

            // Register direct addresses so this test requires ZERO internet / relay.
            l_a1.add_endpoint_info(ep_a2.addr());
            l_a2.add_endpoint_info(ep_a1.addr());

            let t_a1 = gossip_a1
                .subscribe(topic_a, vec![ep_a2.id()])
                .await
                .unwrap();
            let t_a2 = gossip_a2
                .subscribe(topic_a, vec![ep_a1.id()])
                .await
                .unwrap();
            let (tx_a1, _rx_a1) = t_a1.split();
            let (_tx_a2, mut rx_a2) = t_a2.split();

            // Wait for neighbor up on A2.
            let mut joined = false;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while tokio::time::Instant::now() < deadline {
                if let Ok(Some(Ok(GossipEvent::NeighborUp(_)))) =
                    tokio::time::timeout(Duration::from_millis(500), rx_a2.next()).await
                {
                    joined = true;
                    break;
                }
            }
            assert!(joined, "iroh gossip peers did not form neighbor link");

            let mut store_a1 = ChannelKvStore::open(
                &channel_kv_path(&dir.join("a1"), &keys_a.fingerprint()),
                keys_a.fingerprint(),
            )
            .unwrap();
            let mut store_a2 = ChannelKvStore::open(
                &channel_kv_path(&dir.join("a2"), &keys_a.fingerprint()),
                keys_a.fingerprint(),
            )
            .unwrap();

            let (entry, _) = store_a1
                .put_signed(
                    &key_a1,
                    "a1",
                    "loopclimber/node/task-iroh-1",
                    "{\"id\":\"task-iroh-1\",\"title\":\"Pure Iroh CRDT\"}",
                    KvMergeMode::Lww,
                    0,
                    None,
                    None,
                )
                .unwrap();
            let frame = seal_kv_entry(&entry, &keys_a).unwrap();

            // Channel B cannot decrypt Channel A's frame.
            assert!(open_kv_entry(&frame, &keys_b).is_err());

            // Broadcast over real Iroh Gossip QUIC.
            tx_a1.broadcast(frame.into()).await.unwrap();

            let mut received = None;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while tokio::time::Instant::now() < deadline {
                if let Ok(Some(Ok(GossipEvent::Received(msg)))) =
                    tokio::time::timeout(Duration::from_millis(500), rx_a2.next()).await
                {
                    let opened = open_kv_entry(&msg.content, &keys_a).unwrap();
                    store_a2.merge_verified(opened.clone()).unwrap();
                    received = Some(opened);
                    break;
                }
            }
            let got = received.expect("peer A2 did not receive gossiped CRDT KV entry");
            assert_eq!(got.key, "loopclimber/node/task-iroh-1");
            assert_eq!(
                store_a2
                    .get("loopclimber/node/task-iroh-1", false)
                    .unwrap()
                    .value,
                "{\"id\":\"task-iroh-1\",\"title\":\"Pure Iroh CRDT\"}"
            );

            let _ = router_a1.shutdown().await;
            let _ = router_a2.shutdown().await;
            let _ = fs::remove_dir_all(&dir);
        });
    }
}
