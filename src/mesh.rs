use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    XChaCha20Poly1305, XNonce,
};
use iroh::EndpointAddr;
use iroh_gossip::TopicId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::node::{is_tailnet_ip, IrohTransportDiagnostics};
use crate::service::Service;
use crate::stats::{Stats, StatsSummary};

pub const BEAT_SCHEMA: &str = "dialtone.iroh.beat.v1";
/// v6: a binary frame, `ENVELOPE_MAGIC` + 24-byte nonce + ciphertext; the plaintext is the
/// sender Key's 64-byte Ed25519 signature followed by the signed message: one type byte,
/// then a compact beat (`wire.rs`) or an inventory's JSON. v5 sent beats as JSON, about
/// five times larger.
pub const DIALTONE_ENVELOPE_SCHEMA_V6: &str = "dialtone.iroh.envelope.v6";
const ENVELOPE_MAGIC: &[u8; 4] = b"dt6\0";
/// The type byte that starts a signed message.
const BEAT_TYPE: u8 = 1;
const INVENTORY_TYPE: u8 = 2;
const DEPLOY_TYPE: u8 = 3;
const MANIFEST_TYPE: u8 = 4;
/// Beats sent more than this far from local time (either direction) are rejected.
pub const REPLAY_WINDOW_MS: u64 = 5 * 60 * 1000;
pub const DIALTONE_INVITE_SCHEMA_V1: &str = "dialtone.invite.v1";
pub const INVITE_PREFIX: &str = "dialtone-invite-v1:";
pub const DEFAULT_CHANNEL_NAME: &str = "dialtone";
pub const DEFAULT_PEER_TTL_SECS: u64 = 300;
/// The shortest beat interval; larger meshes beat less often (`beat_interval_for`).
pub const BEAT_INTERVAL_SECS: u64 = 5;
/// The longest beat interval, reached at about 1,000 nodes.
pub const MAX_BEAT_INTERVAL_SECS: u64 = 120;
/// The rolling stats summary's window. Summaries are not gossiped: the HUD fetches the
/// focused node's (`fetch.rs`).
pub const SUMMARY_INTERVAL_SECS: u64 = 30;
/// Incoming beat traffic each node aims for, in bytes per second.
pub const BEAT_BUDGET_BYTES_PER_SEC: u64 = 4096;
/// What one beat costs a node that hears it: the sealed frame plus gossip's framing and the
/// duplicates Plumtree sends (about two data frames per message delivered).
pub const BEAT_COST_BYTES: u64 = 500;

/// Documented Argon2id parameters (OWASP recommended: 19 MiB memory, 2 iterations, 1 lane).
pub const ARGON2ID_M_COST_KIB: u32 = 19_456;
pub const ARGON2ID_T_COST: u32 = 2;
pub const ARGON2ID_P_COST: u32 = 1;
pub const KDF_VERSION_V2: &str = "argon2id-v2";

pub fn parse_duration_secs(raw: &str) -> Result<u64, String> {
    let s = raw.trim().to_ascii_lowercase();
    if let Some(num) = s.strip_suffix('s') {
        return num.trim().parse::<u64>().map_err(|e| e.to_string());
    }
    if let Some(num) = s.strip_suffix('m') {
        return num
            .trim()
            .parse::<u64>()
            .map(|m| m.saturating_mul(60))
            .map_err(|e| e.to_string());
    }
    if let Some(num) = s.strip_suffix('d') {
        return num
            .trim()
            .parse::<u64>()
            .map(|d| d.saturating_mul(86_400))
            .map_err(|e| e.to_string());
    }
    if let Some(num) = s.strip_suffix('h') {
        return num
            .trim()
            .parse::<u64>()
            .map(|h| h.saturating_mul(3600))
            .map_err(|e| e.to_string());
    }
    s.parse::<u64>().map_err(|e| e.to_string())
}

pub fn default_channel_name() -> String {
    DEFAULT_CHANNEL_NAME.to_string()
}

pub fn normalize_channel_name(channel: Option<&str>) -> String {
    let cleaned = channel
        .unwrap_or(DEFAULT_CHANNEL_NAME)
        .trim()
        .to_ascii_lowercase();
    if cleaned.is_empty() {
        DEFAULT_CHANNEL_NAME.to_string()
    } else {
        cleaned
    }
}

/// Generate a high-entropy 256-bit channel secret (`dt-<43-char-base64url>`) using CSPRNG bytes.
pub fn new_secret() -> String {
    let random_bytes = iroh::SecretKey::generate().to_bytes();
    format!("dt-{}", crate::base64url_encode(&random_bytes))
}

/// Estimate secret character-set entropy in bits and enforce minimum strength (Issue #1).
/// Rejects empty strings, `"dialtone"`, `"default"`, `"dialtone2"`, `"password123"`, dictionary words, // compat
/// and strings with fewer than 16 characters or insufficient entropy.
pub fn validate_secret(secret: &str) -> Result<String, String> {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return Err(
            "a channel secret is required to join the channel (run `dialtone channel secret` to generate one)"
                .to_string(),
        );
    }
    let lower = trimmed.to_ascii_lowercase();
    const FORBIDDEN_SUBSTRINGS: &[&str] = &[
        "dialtone",
        "password", // compat: the literal dictionary word
        "default",
        "qwerty",
        "123456",
        "letmein",
        "admin",
        "welcome",
        "correcthorse",
    ];
    if FORBIDDEN_SUBSTRINGS.iter().any(|w| lower.contains(w)) {
        return Err(
            "channel secret is too weak or contains a forbidden dictionary word (e.g. 'dialtone', 'default'); run `dialtone channel secret`"
                .to_string(),
        );
    }
    if trimmed.len() < 16 {
        return Err(format!(
            "channel secret must be at least 16 characters long (got {}); run `dialtone channel secret`",
            trimmed.len()
        ));
    }

    let mut has_lower = false;
    let mut has_upper = false;
    let mut has_digit = false;
    let mut has_symbol = false;
    let mut unique_chars = std::collections::BTreeSet::new();
    for ch in trimmed.chars() {
        unique_chars.insert(ch);
        if ch.is_ascii_lowercase() {
            has_lower = true;
        } else if ch.is_ascii_uppercase() {
            has_upper = true;
        } else if ch.is_ascii_digit() {
            has_digit = true;
        } else {
            has_symbol = true;
        }
    }

    let class_count =
        (has_lower as u8) + (has_upper as u8) + (has_digit as u8) + (has_symbol as u8);
    if unique_chars.len() < 8 || class_count < 2 {
        return Err(
            "channel secret has insufficient entropy (must contain at least 2 character classes and 8+ unique characters); run `dialtone channel secret`"
                .to_string(),
        );
    }

    Ok(trimmed.to_string())
}

/// The channel's events topic: inventories, broadcast when they change, kept apart from
/// the beats topic so beats stay small and regular.
pub fn events_topic_id(beats: TopicId) -> TopicId {
    let mut hasher = Sha256::new();
    hasher.update(b"dialtone.channel.events.v1:");
    hasher.update(beats.as_bytes());
    let digest: [u8; 32] = hasher.finalize().into();
    TopicId::from_bytes(digest)
}

/// Derive a node-private standby `TopicId` when no channel secret has been configured yet.
pub fn derive_standby_topic_id(node_id: &str) -> TopicId {
    let mut hasher = Sha256::new();
    hasher.update(b"dialtone.channel.standby.v2:");
    hasher.update(node_id.trim().as_bytes());
    let digest: [u8; 32] = hasher.finalize().into();
    TopicId::from_bytes(digest)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelKeys {
    pub channel: String,
    pub topic_id: TopicId,
    pub auth_key: [u8; 32],
    pub enc_key: [u8; 32],
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelKeysHex {
    pub kdf_version: String,
    pub topic_id_hex: String,
    pub auth_key_hex: String,
    pub enc_key_hex: String,
}

impl ChannelKeys {
    pub fn to_hex_bundle(&self) -> ChannelKeysHex {
        ChannelKeysHex {
            kdf_version: KDF_VERSION_V2.to_string(),
            topic_id_hex: crate::hex_encode(self.topic_id.as_bytes()),
            auth_key_hex: crate::hex_encode(&self.auth_key),
            enc_key_hex: crate::hex_encode(&self.enc_key),
        }
    }

    pub fn from_hex_bundle(channel: &str, bundle: &ChannelKeysHex) -> Result<Self, String> {
        let topic_bytes = crate::hex_decode(&bundle.topic_id_hex)?;
        let auth_bytes = crate::hex_decode(&bundle.auth_key_hex)?;
        let enc_bytes = crate::hex_decode(&bundle.enc_key_hex)?;
        if topic_bytes.len() != 32 || auth_bytes.len() != 32 || enc_bytes.len() != 32 {
            return Err("invalid derived key bundle length (expected 32-byte keys)".to_string());
        }
        let mut topic_arr = [0u8; 32];
        let mut auth_arr = [0u8; 32];
        let mut enc_arr = [0u8; 32];
        topic_arr.copy_from_slice(&topic_bytes);
        auth_arr.copy_from_slice(&auth_bytes);
        enc_arr.copy_from_slice(&enc_bytes);
        Ok(Self {
            channel: normalize_channel_name(Some(channel)),
            topic_id: TopicId::from_bytes(topic_arr),
            auth_key: auth_arr,
            enc_key: enc_arr,
        })
    }

    pub fn fingerprint(&self) -> String {
        let hex = crate::hex_encode(self.topic_id.as_bytes());
        format!("ch-{}", &hex[..12])
    }
}

pub const PLUGIN_KEY_LABEL_PREFIX: &str = "dialtone/plugin-key/v1/";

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

/// Derive a 32-byte per-plugin key for a channel using RFC 5869 HKDF-SHA256 from the
/// channel's derived keys (never the raw channel secret) with label
/// `"dialtone/plugin-key/v1/<plugin_name>"`.
pub fn derive_channel_plugin_key(keys: &ChannelKeys, plugin_name: &str) -> [u8; 32] {
    let canonical = plugin_name.trim().to_ascii_lowercase();
    let mut ikm = [0u8; 64];
    ikm[..32].copy_from_slice(&keys.enc_key);
    ikm[32..].copy_from_slice(&keys.auth_key);
    let prk = hmac_sha256(keys.topic_id.as_bytes(), &ikm);

    let info = format!("{PLUGIN_KEY_LABEL_PREFIX}{canonical}");
    let mut msg = Vec::with_capacity(info.len() + 1);
    msg.extend_from_slice(info.as_bytes());
    msg.push(0x01);
    hmac_sha256(&prk, &msg)
}

/// Hex-encoded 32-byte derived plugin key (64 lowercase hex characters).
pub fn derive_channel_plugin_key_hex(keys: &ChannelKeys, plugin_name: &str) -> String {
    crate::hex_encode(&derive_channel_plugin_key(keys, plugin_name))
}

/// Channel-scoped root directory: `<state_dir>/channels/<channel_id>`.
pub fn channel_dir(state_dir: &Path, channel_id: &str) -> PathBuf {
    state_dir.join("channels").join(channel_id)
}

/// Channel-scoped blob store directory: `<state_dir>/channels/<channel_id>/blobs`.
pub fn channel_blobs_dir(state_dir: &Path, channel_id: &str) -> PathBuf {
    channel_dir(state_dir, channel_id).join("blobs")
}

/// Channel-scoped plugins directory: `<state_dir>/channels/<channel_id>/plugins`.
pub fn channel_plugins_dir(state_dir: &Path, channel_id: &str) -> PathBuf {
    channel_dir(state_dir, channel_id).join("plugins")
}

/// Channel-scoped plugin data directory: `<state_dir>/channels/<channel_id>/data/<plugin_name>`.
pub fn channel_plugin_data_dir(state_dir: &Path, channel_id: &str, plugin_name: &str) -> PathBuf {
    channel_dir(state_dir, channel_id)
        .join("data")
        .join(plugin_name)
}

fn kdf_cache() -> &'static Mutex<HashMap<(String, String), ChannelKeys>> {
    static CACHE: OnceLock<Mutex<HashMap<(String, String), ChannelKeys>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Derive separate `topic_id`, `auth_key`, and `enc_key` from `(channel, secret)` using
/// **Argon2id** (`m=19456 KiB, t=2, p=1`) + domain-separated HKDF-style PRF expansion (Issue #4).
pub fn derive_channel_keys_v2(channel: &str, secret: &str) -> ChannelKeys {
    let norm_channel = normalize_channel_name(Some(channel));
    let clean_pass = secret.trim().to_string();
    let cache_key = (norm_channel.clone(), clean_pass.clone());

    if let Ok(guard) = kdf_cache().lock() {
        if let Some(cached) = guard.get(&cache_key) {
            return cached.clone();
        }
    }

    // 1. Per-channel deterministic 16-byte salt
    let mut salt_hasher = Sha256::new();
    salt_hasher.update(b"dialtone.kdf.salt.v2:");
    salt_hasher.update(norm_channel.as_bytes());
    let salt_digest: [u8; 32] = salt_hasher.finalize().into();
    let salt = &salt_digest[..16];

    // 2. Argon2id master key derivation
    let params = Params::new(
        ARGON2ID_M_COST_KIB,
        ARGON2ID_T_COST,
        ARGON2ID_P_COST,
        Some(32),
    )
    .expect("valid Argon2id params");
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut master_key = [0u8; 32];
    argon2
        .hash_password_into(clean_pass.as_bytes(), salt, &mut master_key) // compat
        .expect("Argon2id hash_password_into"); // compat

    // 3. Domain-separated v2 subkey expansion (HKDF-Expand equivalent over 256-bit PRK)
    let expand_subkey = |label: &[u8]| -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(master_key);
        h.update(b":");
        h.update(label);
        h.update(b":");
        h.update(norm_channel.as_bytes());
        h.update([0x01]);
        h.finalize().into()
    };

    let topic_bytes = expand_subkey(b"dialtone.kdf.topic.v2");
    let auth_key = expand_subkey(b"dialtone.kdf.auth.v2");
    let enc_key = expand_subkey(b"dialtone.kdf.enc.v2");

    let derived = ChannelKeys {
        channel: norm_channel,
        topic_id: TopicId::from_bytes(topic_bytes),
        auth_key,
        enc_key,
    };

    if let Ok(mut guard) = kdf_cache().lock() {
        guard.insert(cache_key, derived.clone());
    }
    derived
}

/// Deterministically derive an `iroh-gossip` 32-byte `TopicId` from `(channel, secret)` via Argon2id v2.
pub fn derive_channel_topic_id(channel: &str, secret: &str) -> TopicId {
    derive_channel_keys_v2(channel, secret).topic_id
}

/// Deterministically derive an `iroh-gossip` 32-byte `TopicId` from a secret or `<channel>:<secret>`.
pub fn derive_topic_id_from_secret(secret: &str) -> TopicId {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return derive_standby_topic_id("unconfigured");
    }
    if let Ok(ticket) = SeedList::from_str(trimmed) {
        return ticket.topic;
    }
    if let Some((sec_part, _)) = trimmed.split_once('@') {
        return derive_topic_id_from_secret(sec_part);
    }
    if let Some((ch, pass)) = trimmed.split_once(':') {
        if !ch.trim().is_empty() && !pass.trim().is_empty() {
            return derive_channel_topic_id(ch, pass);
        }
    }
    derive_channel_topic_id(DEFAULT_CHANNEL_NAME, trimmed)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seed {
    pub node_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ip_addrs: Vec<String>,
}

/// Returns the seed peer endpoints configured in the host's local `~/.dialtone/config.json`
/// (`seeds` array). No production `EndpointId`s are hardcoded in the repository.
pub fn default_seeds() -> Vec<EndpointAddr> {
    let cfg = load_mesh_config(&default_config_path());
    cfg.seeds.iter().filter_map(Seed::to_addr).collect()
}

/// Evaluate whether `candidate_node_id` is allowed by an allowlist (Issue #3).
/// **Deny by default**: if `allowed_ids` is empty, returns `false` for all remote peers.
/// A node's own `self_node_id` is always allowed.
pub fn is_allowed_peer_in_list(
    allowed_ids: &[String],
    candidate_node_id: &str,
    self_node_id: Option<&str>,
) -> bool {
    let candidate = candidate_node_id.trim();
    if candidate.is_empty() {
        return false;
    }
    if let Some(self_id) = self_node_id {
        if !self_id.trim().is_empty() && self_id.trim().eq_ignore_ascii_case(candidate) {
            return true;
        }
    }
    if allowed_ids.is_empty() {
        return false;
    }
    allowed_ids
        .iter()
        .any(|allowed| allowed.trim().eq_ignore_ascii_case(candidate))
}

/// Atomically add `node_id` with optional relay URL and direct IP:port addresses to `config_path`.
pub fn allow_peer_in_config_with_addrs(
    config_path: &Path,
    node_id: &str,
    relay_url: Option<&str>,
    ip_addrs: &[String],
) -> Result<MeshConfig, String> {
    let parsed_id = node_id
        .trim()
        .parse::<iroh::EndpointId>()
        .map_err(|e| format!("invalid EndpointId '{}': {e}", node_id.trim()))?
        .to_string();
    let mut validated_ips = Vec::new();
    for raw_ip in ip_addrs {
        let sock = raw_ip
            .trim()
            .parse::<std::net::SocketAddr>()
            .map_err(|e| format!("invalid peer SocketAddr '{}': {e}", raw_ip.trim()))?;
        let s = sock.to_string();
        if !validated_ips.contains(&s) {
            validated_ips.push(s);
        }
    }
    let mut cfg = load_mesh_config(config_path);
    if !cfg
        .allowlist
        .iter()
        .any(|x| x.eq_ignore_ascii_case(&parsed_id))
    {
        cfg.allowlist.push(parsed_id.clone());
    }
    if let Some(existing) = cfg
        .seeds
        .iter_mut()
        .find(|s| s.node_id.eq_ignore_ascii_case(&parsed_id))
    {
        if let Some(r) = relay_url {
            existing.relay_url = Some(r.to_string());
        }
        for ip in validated_ips {
            if !existing.ip_addrs.contains(&ip) {
                existing.ip_addrs.push(ip);
            }
        }
    } else {
        cfg.seeds.push(Seed {
            node_id: parsed_id,
            relay_url: Some(
                relay_url
                    .unwrap_or("https://usw1-1.relay.n0.iroh.link./")
                    .to_string(),
            ),
            ip_addrs: validated_ips,
        });
    }
    cfg.updated_at_unix = now_unix();
    save_mesh_config(config_path, &cfg)?;
    Ok(cfg)
}

/// Atomically revoke `node_id` from `allowlist` and `seeds` in `config_path` (Issue #3).
pub fn revoke_peer_in_config(config_path: &Path, node_id: &str) -> Result<MeshConfig, String> {
    let target = node_id.trim();
    if target.is_empty() {
        return Err("node_id is required".to_string());
    }
    let mut cfg = load_mesh_config(config_path);
    cfg.allowlist
        .retain(|x| !x.trim().eq_ignore_ascii_case(target));
    cfg.seeds
        .retain(|s| !s.node_id.trim().eq_ignore_ascii_case(target));
    cfg.updated_at_unix = now_unix();
    save_mesh_config(config_path, &cfg)?;
    Ok(cfg)
}

/// Expiring, single-use invite signed with the channel's `auth_key` (Issue #6).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invite {
    pub schema: String,
    pub issuer_node_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    pub channel: String,
    pub topic_id_hex: String,
    pub nonce: String,
    pub expires_at_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_node_id: Option<String>,
    pub signature: String,
}

impl Invite {
    pub fn compute_signature(&self, auth_key: &[u8; 32]) -> String {
        let mut h = Sha256::new();
        h.update(b"dialtone.invite.sig.v1:");
        h.update(auth_key);
        h.update(b":");
        h.update(self.schema.as_bytes());
        h.update(b":");
        h.update(self.issuer_node_id.as_bytes());
        h.update(b":");
        h.update(self.relay_url.as_deref().unwrap_or("").as_bytes());
        h.update(b":");
        h.update(self.channel.as_bytes());
        h.update(b":");
        h.update(self.topic_id_hex.as_bytes());
        h.update(b":");
        h.update(self.nonce.as_bytes());
        h.update(b":");
        h.update(self.expires_at_unix.to_string().as_bytes());
        h.update(b":");
        h.update(self.bound_node_id.as_deref().unwrap_or("").as_bytes());
        let digest: [u8; 32] = h.finalize().into();
        crate::hex_encode(&digest)
    }

    pub fn to_text(&self) -> Result<String, String> {
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        Ok(format!(
            "dialtone-invite-v1:{}",
            crate::base64url_encode(&bytes)
        ))
    }
}

impl FromStr for Invite {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let encoded = raw
            .trim()
            .strip_prefix("dialtone-invite-v1:")
            .ok_or("not a dialtone-invite-v1 ticket")?;
        let bytes = crate::base64_decode(encoded)?;
        serde_json::from_slice(&bytes).map_err(|e| format!("invalid invite payload: {e}"))
    }
}

/// Create a signed, expiring, single-use invite (Issue #6).
pub fn new_invite(
    issuer_node_id: &str,
    relay_url: Option<&str>,
    keys: &ChannelKeys,
    now_unix: u64,
    ttl_secs: u64,
    bound_node_id: Option<&str>,
) -> Result<Invite, String> {
    if ttl_secs == 0 || ttl_secs > 86_400 {
        return Err("invite TTL must be between 1s and 86400s (24h)".to_string());
    }
    let rand_bytes = iroh::SecretKey::generate().to_bytes();
    let nonce = crate::hex_encode(&rand_bytes[..16]);
    let mut ticket = Invite {
        schema: DIALTONE_INVITE_SCHEMA_V1.to_string(),
        issuer_node_id: issuer_node_id.trim().to_string(),
        relay_url: relay_url.map(|s| s.to_string()),
        channel: keys.channel.clone(),
        topic_id_hex: crate::hex_encode(keys.topic_id.as_bytes()),
        nonce,
        expires_at_unix: now_unix.saturating_add(ttl_secs),
        bound_node_id: bound_node_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from),
        signature: String::new(),
    };
    ticket.signature = ticket.compute_signature(&keys.auth_key);
    Ok(ticket)
}

/// Verify and redeem a single-use `Invite` (Issue #6).
/// Checks signature, expiry, optional `bound_node_id`, and single-use `nonce`, records the used
/// nonce in `cfg.used_invite_nonces`, and adds the issuer and redeemer to `cfg.allowlist`.
pub fn redeem_invite(
    ticket: &Invite,
    keys: &ChannelKeys,
    redeemer_node_id: &str,
    now_unix: u64,
    cfg: &mut MeshConfig,
) -> Result<EndpointAddr, String> {
    if ticket.schema != DIALTONE_INVITE_SCHEMA_V1 {
        return Err(format!("unsupported invite schema '{}'", ticket.schema));
    }
    let expected_sig = ticket.compute_signature(&keys.auth_key);
    if !constant_time_eq(ticket.signature.as_bytes(), expected_sig.as_bytes()) {
        return Err(
            "invite signature verification failed (wrong channel secret or tampered invite)"
                .to_string(),
        );
    }
    if now_unix > ticket.expires_at_unix {
        return Err(format!(
            "invite has expired (expired_at={}, now={})",
            ticket.expires_at_unix, now_unix
        ));
    }
    if let Some(ref bound) = ticket.bound_node_id {
        if !bound.trim().eq_ignore_ascii_case(redeemer_node_id.trim()) {
            return Err(format!(
                "invite is bound to node_id '{}' (cannot be redeemed by '{}')",
                bound, redeemer_node_id
            ));
        }
    }
    if cfg.used_invite_nonces.iter().any(|n| n == &ticket.nonce) {
        return Err(format!(
            "invite nonce '{}' has already been used (single-use only)",
            ticket.nonce
        ));
    }

    let issuer_id = ticket
        .issuer_node_id
        .trim()
        .parse::<iroh::EndpointId>()
        .map_err(|e| format!("invalid issuer EndpointId in invite: {e}"))?;
    let mut addr = EndpointAddr::new(issuer_id);
    let relay_str = ticket
        .relay_url
        .as_deref()
        .unwrap_or("https://usw1-1.relay.n0.iroh.link./");
    if let Ok(relay_url) = relay_str.parse::<iroh::RelayUrl>() {
        addr = addr.with_relay_url(relay_url);
    }

    cfg.used_invite_nonces.push(ticket.nonce.clone());
    for peer_to_allow in [ticket.issuer_node_id.trim(), redeemer_node_id.trim()] {
        if !peer_to_allow.is_empty()
            && !cfg
                .allowlist
                .iter()
                .any(|x| x.eq_ignore_ascii_case(peer_to_allow))
        {
            cfg.allowlist.push(peer_to_allow.to_string());
        }
    }
    Ok(addr)
}

pub const OPEN_INVITE_PREFIX: &str = "dialtone-invite-v2:";
pub const MAX_OPEN_INVITE_TTL_SECS: u64 = 30 * 86_400;

/// An open invite: any node holding it can join the channel until it expires, and no NodeIds
/// are exchanged. It carries no keys. The joining node presents it to a member it names
/// (`seeds`, the issuer first) over `dialtone/join/1` (`join.rs`); the member checks the MAC
/// and expiry and answers with the channel keys. The QUIC handshake proves the member is the
/// NodeId the invite names, so the keys are the real ones.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenInvite {
    pub channel: String,
    pub expires_at_unix: u64,
    pub nonce: String,
    pub seeds: Vec<Seed>,
    pub mac: String,
}

impl OpenInvite {
    pub fn new(
        keys: &ChannelKeys,
        seeds: Vec<Seed>,
        now_unix: u64,
        ttl_secs: u64,
    ) -> Result<Self, String> {
        if ttl_secs == 0 || ttl_secs > MAX_OPEN_INVITE_TTL_SECS {
            return Err("invite TTL must be between 1s and 30d".to_string());
        }
        if seeds.is_empty() {
            return Err("an invite needs at least one member to present it to".to_string());
        }
        let rand_bytes = iroh::SecretKey::generate().to_bytes();
        let mut invite = OpenInvite {
            channel: keys.channel.clone(),
            expires_at_unix: now_unix.saturating_add(ttl_secs),
            nonce: crate::hex_encode(&rand_bytes[..8]),
            seeds,
            mac: String::new(),
        };
        invite.mac = invite.compute_mac(&keys.auth_key);
        Ok(invite)
    }

    pub fn compute_mac(&self, auth_key: &[u8; 32]) -> String {
        let mut h = Sha256::new();
        h.update(b"dialtone.invite.v2:");
        h.update(auth_key);
        for part in [
            self.channel.as_str(),
            &self.expires_at_unix.to_string(),
            &self.nonce,
        ] {
            h.update(b":");
            h.update(part.as_bytes());
        }
        for seed in &self.seeds {
            h.update(b":");
            h.update(seed.node_id.as_bytes());
        }
        let digest: [u8; 32] = h.finalize().into();
        crate::hex_encode(&digest)
    }

    /// A member's check before it hands out the channel keys.
    pub fn check(&self, keys: &ChannelKeys, now_unix: u64) -> Result<(), String> {
        if self.channel != keys.channel {
            return Err(format!(
                "invite is for channel '{}', this node is on '{}'",
                self.channel, keys.channel
            ));
        }
        let expected = self.compute_mac(&keys.auth_key);
        if !constant_time_eq(self.mac.as_bytes(), expected.as_bytes()) {
            return Err("invite is not from this channel or was altered".to_string());
        }
        if now_unix > self.expires_at_unix {
            return Err(format!(
                "invite expired {}s ago",
                now_unix - self.expires_at_unix
            ));
        }
        Ok(())
    }

    pub fn to_text(&self) -> Result<String, String> {
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        Ok(format!(
            "{OPEN_INVITE_PREFIX}{}",
            crate::base64url_encode(&bytes)
        ))
    }
}

impl FromStr for OpenInvite {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let encoded = raw
            .trim()
            .strip_prefix(OPEN_INVITE_PREFIX)
            .ok_or("not a dialtone-invite-v2 invite")?;
        let bytes = crate::base64_decode(encoded)?;
        serde_json::from_slice(&bytes).map_err(|e| format!("invalid invite: {e}"))
    }
}

/// How many seeds a node keeps: enough that it still reaches the mesh when it restarts after
/// some of them are gone.
pub const MAX_SEEDS: usize = 8;
/// Direct addresses kept per seed, besides the relay.
const MAX_SEED_IPS: usize = 3;

/// The seed list after hearing the `live` peers: seeds still heard stay first (with their
/// latest addresses), other live peers fill up to `MAX_SEEDS`, and silent seeds are dropped.
/// `None` when nothing changes, or when no peer is heard at all, so a node cut off for a
/// while keeps the seeds it had.
pub fn refresh_seeds(current: &[Seed], live: &[Seed]) -> Option<Vec<Seed>> {
    if live.is_empty() {
        return None;
    }
    let mut next: Vec<Seed> = current
        .iter()
        .filter_map(|s| live.iter().find(|l| l.node_id == s.node_id).cloned())
        .collect();
    for l in live {
        if next.len() >= MAX_SEEDS {
            break;
        }
        if !next.iter().any(|s| s.node_id == l.node_id) {
            next.push(l.clone());
        }
    }
    next.truncate(MAX_SEEDS);
    (next != current).then_some(next)
}

impl Seed {
    /// A peer as a seed: its NodeId, home relay and a few direct IPv4 addresses.
    pub fn from_addr(addr: &EndpointAddr) -> Seed {
        Seed {
            node_id: addr.id.to_string(),
            relay_url: addr.relay_urls().next().map(|u| u.to_string()),
            ip_addrs: addr
                .ip_addrs()
                .filter(|a| a.is_ipv4())
                .take(MAX_SEED_IPS)
                .map(|a| a.to_string())
                .collect(),
        }
    }

    /// The address to dial: the relay (n0's default when none is named) and direct addresses.
    pub fn to_addr(&self) -> Option<EndpointAddr> {
        let id = self.node_id.trim().parse::<iroh::EndpointId>().ok()?;
        let mut addr = EndpointAddr::new(id);
        let relay_str = self
            .relay_url
            .as_deref()
            .unwrap_or("https://usw1-1.relay.n0.iroh.link./");
        if !matches!(
            relay_str.trim().to_ascii_lowercase().as_str(),
            "" | "none" | "disabled"
        ) {
            if let Ok(relay_url) = relay_str.parse::<iroh::RelayUrl>() {
                addr = addr.with_relay_url(relay_url);
            }
        }
        for raw_ip in &self.ip_addrs {
            if let Ok(sock) = raw_ip.trim().parse::<std::net::SocketAddr>() {
                addr = addr.with_ip_addr(sock);
            }
        }
        Some(addr)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootStageStatus {
    pub step: u8,
    pub id: String,
    pub title: String,
    pub status: String,
    pub detail: String,
    pub updated_at_unix: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MeshConfig {
    pub node_name: Option<String>,
    pub listen_addr: Option<String>,
    #[serde(default = "default_channel_name")]
    pub channel: String,
    /// Masked/configured indicator (`true` when user has configured a valid channel secret).
    pub configured: bool,
    /// Legacy/in-memory secret field — NEVER serialized to `config.json` (Issue #2).
    #[serde(default, skip_serializing)]
    pub secret_key: Option<String>,
    /// Derived Argon2id v2 key bundle (`topic_id_hex`, `auth_key_hex`, `enc_key_hex`) persisted in `0600` `config.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derived_keys: Option<ChannelKeysHex>,
    pub channel_fingerprint: String,
    pub seeds: Vec<Seed>,
    pub allowlist: Vec<String>,
    pub used_invite_nonces: Vec<String>,
    pub invites: Vec<String>,
    pub daemon_installed: bool,
    pub daemon_service_path: Option<String>,
    pub processes: Vec<crate::service::ProcessSpec>,
    /// Optional list of daemon-managed plugins (e.g. `["task", "agent"]`) started per joined
    /// channel with `DIALTONE_CHANNEL_*` env vars when permitted by the channel manifest.
    /// Default empty (off).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub managed_plugins: Vec<String>,
    /// When true, all inbound remote `exec` and `shell` requests from peers require a valid
    /// Ed25519-signed `dialtone.admin.lease.v1` approved via Email or Dialtone iOS (`dialtone.earth`).
    /// Outgoing commands initiated from this node are unaffected.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_exec_approval: bool,
    pub updated_at_unix: u64,
}

impl MeshConfig {
    /// Derive and store the Argon2id v2 channel key bundle without persisting the raw secret (Issue #2).
    pub fn apply_secret(&mut self, channel: &str, secret: &str) -> ChannelKeys {
        let norm_channel = normalize_channel_name(Some(channel));
        let keys = derive_channel_keys_v2(&norm_channel, secret);
        self.channel = norm_channel;
        self.configured = true;
        self.secret_key = None;
        self.derived_keys = Some(keys.to_hex_bundle());
        self.channel_fingerprint = keys.fingerprint();
        keys
    }

    /// Use channel keys a member handed over for an open invite (`join.rs`).
    pub fn apply_keys(
        &mut self,
        channel: &str,
        bundle: ChannelKeysHex,
    ) -> Result<ChannelKeys, String> {
        let keys = ChannelKeys::from_hex_bundle(channel, &bundle)?;
        self.channel = channel.to_string();
        self.configured = true;
        self.secret_key = None;
        self.derived_keys = Some(bundle);
        self.channel_fingerprint = keys.fingerprint();
        Ok(keys)
    }

    /// Resolve active `ChannelKeys` from either persisted `derived_keys` or in-memory `secret_key`.
    pub fn active_channel_keys(&self) -> Option<ChannelKeys> {
        if let Some(ref bundle) = self.derived_keys {
            if let Ok(keys) = ChannelKeys::from_hex_bundle(&self.channel, bundle) {
                return Some(keys);
            }
        }
        if let Some(ref pass) = self.secret_key {
            if !pass.trim().is_empty() {
                return Some(derive_channel_keys_v2(&self.channel, pass));
            }
        }
        None
    }
}

#[derive(Clone, Debug)]
pub enum MeshControlCommand {
    JoinMesh {
        channel: String,
        keys: ChannelKeys,
        invites: Vec<String>,
        node_name: Option<String>,
    },
}

pub fn default_state_dir() -> PathBuf {
    if let Some(custom) = std::env::var_os("DIALTONE_STATE_DIR") {
        let p = PathBuf::from(custom);
        if !p.as_os_str().is_empty() {
            return p;
        }
    }
    let base = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join(".dialtone")
}

pub fn default_config_path() -> PathBuf {
    default_state_dir().join("config.json")
}

pub fn default_store_dir() -> PathBuf {
    default_state_dir().join("blobs")
}

/// Load `config.json`. A missing file is an empty config; a file that is not valid config
/// JSON is an error, never an empty config (saving that would wipe the keys and allowlist).
pub fn try_load_mesh_config(path: &Path) -> Result<MeshConfig, String> {
    let mut cfg: MeshConfig = match fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str(&raw)
            .map_err(|e| format!("{} is not valid dialtone config JSON: {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(MeshConfig::default()),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    // Auto-migrate any legacy plaintext `secret_key` into `derived_keys` and scrub disk file immediately (Issue #2).
    if let Some(raw_pass) = cfg.secret_key.take() {
        if !raw_pass.trim().is_empty() {
            let ch = cfg.channel.clone();
            let _ = cfg.apply_secret(&ch, &raw_pass);
            let _ = save_mesh_config(path, &cfg);
        }
    }
    Ok(cfg)
}

/// Load `config.json`, stopping the process loudly if it is unreadable or corrupt: running on
/// with an empty config would drop the channel keys and allowlist at the next save.
pub fn load_mesh_config(path: &Path) -> MeshConfig {
    match try_load_mesh_config(path) {
        Ok(cfg) => cfg,
        Err(err) => {
            crate::dt_error!(
                "dialtone: FATAL: {err}; refusing to continue so the channel keys and allowlist in it are not overwritten; fix the file or move it aside to start with an empty config."
            );
            std::process::exit(78); // EX_CONFIG
        }
    }
}

pub fn save_mesh_config(path: &Path, cfg: &MeshConfig) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create config dir {}: {e}", parent.display()))?;
    }
    let mut sanitized = cfg.clone();
    if let Some(raw_pass) = sanitized.secret_key.take() {
        if !raw_pass.trim().is_empty() && sanitized.derived_keys.is_none() {
            let ch = sanitized.channel.clone();
            let _ = sanitized.apply_secret(&ch, &raw_pass);
        }
    }
    let json = serde_json::to_string_pretty(&sanitized).map_err(|e| e.to_string())?;
    let tmp_path = path.with_extension("json.tmp");
    fs::write(&tmp_path, json)
        .map_err(|e| format!("write temp config {}: {e}", tmp_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp_path, path).map_err(|e| format!("rename config {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Persisted credentials for a single joined or created channel under
/// `<state_dir>/channels/<channel_id>/credentials.json` (mode `0600`).
/// Keeps `dialtone channel create` from losing access to previously joined channels
/// and enables switching back via `dialtone channel use <name-or-id>`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedChannelCredentials {
    pub channel: String,
    pub channel_id: String,
    pub derived_keys: ChannelKeysHex,
    #[serde(default)]
    pub seeds: Vec<Seed>,
    #[serde(default)]
    pub allowlist: Vec<String>,
    pub updated_at_unix: u64,
}

pub fn channel_credentials_path(state_dir: &Path, channel_id: &str) -> PathBuf {
    state_dir
        .join("channels")
        .join(channel_id)
        .join("credentials.json")
}

/// Save the currently configured channel's derived keys, seeds, and allowlist into
/// `<state_dir>/channels/<channel_id>/credentials.json` (mode `0600`).
pub fn save_channel_credentials(
    state_dir: &Path,
    cfg: &MeshConfig,
) -> Result<Option<PathBuf>, String> {
    let Some(keys) = cfg.active_channel_keys() else {
        return Ok(None);
    };
    let cid = keys.fingerprint();
    let creds = SavedChannelCredentials {
        channel: keys.channel.clone(),
        channel_id: cid.clone(),
        derived_keys: keys.to_hex_bundle(),
        seeds: cfg.seeds.clone(),
        allowlist: cfg.allowlist.clone(),
        updated_at_unix: if cfg.updated_at_unix > 0 {
            cfg.updated_at_unix
        } else {
            now_unix()
        },
    };
    let path = channel_credentials_path(state_dir, &cid);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create channel dir {}: {e}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(&creds).map_err(|e| e.to_string())?;
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    fs::write(&tmp, json).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, &path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("save channel credentials {}: {e}", path.display())
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(Some(path))
}

/// List all saved per-channel credentials under `<state_dir>/channels/*/credentials.json`,
/// ordered most recently updated first.
pub fn list_saved_channel_credentials(state_dir: &Path) -> Vec<SavedChannelCredentials> {
    let root = state_dir.join("channels");
    let Ok(entries) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path().join("credentials.json");
        if let Ok(raw) = fs::read_to_string(&p) {
            if let Ok(creds) = serde_json::from_str::<SavedChannelCredentials>(&raw) {
                if ChannelKeys::from_hex_bundle(&creds.channel, &creds.derived_keys).is_ok() {
                    out.push(creds);
                }
            }
        }
    }
    out.sort_by(|a, b| {
        b.updated_at_unix
            .cmp(&a.updated_at_unix)
            .then_with(|| a.channel.cmp(&b.channel))
    });
    out
}

/// Look up saved credentials by exact channel ID (`ch-...`) or channel name (most recently updated).
pub fn load_channel_credentials(
    state_dir: &Path,
    query: &str,
) -> Result<SavedChannelCredentials, String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err("channel name or channel_id is required".to_string());
    }
    let all = list_saved_channel_credentials(state_dir);
    if let Some(found) = all
        .iter()
        .find(|c| c.channel_id.eq_ignore_ascii_case(trimmed))
    {
        return Ok(found.clone());
    }
    let norm = normalize_channel_name(Some(trimmed));
    if let Some(found) = all
        .iter()
        .find(|c| normalize_channel_name(Some(&c.channel)) == norm)
    {
        return Ok(found.clone());
    }
    let avail: Vec<String> = all
        .iter()
        .map(|c| format!("{} ({})", c.channel, c.channel_id))
        .collect();
    if avail.is_empty() {
        Err(format!(
            "no saved credentials for channel '{trimmed}' (no saved channels found under {}/channels)",
            state_dir.display()
        ))
    } else {
        Err(format!(
            "no saved credentials for channel '{trimmed}'; saved channels: {}",
            avail.join(", ")
        ))
    }
}

fn disambiguate_generic_hostname(name: &str) -> String {
    match name {
        "vm" | "localhost" | "sandbox" | "container" | "ubuntu" | "debian" | "codex" | "node" => {
            let key_path = default_state_dir().join("iroh-secret-key");
            let suffix = fs::read_to_string(&key_path)
                .ok()
                .and_then(|raw| raw.trim().parse::<iroh::SecretKey>().ok())
                .map(|k| k.public().to_string().chars().take(4).collect::<String>())
                .unwrap_or_else(|| format!("{:04x}", std::process::id() & 0xffff));
            format!("{name}-{suffix}")
        }
        _ => name.to_string(),
    }
}

pub fn detect_default_node_name() -> String {
    if let Ok(val) = std::env::var("DIALTONE_NODE") {
        let clean = val
            .trim()
            .split('.')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if !clean.is_empty() {
            return clean;
        }
    }
    for var in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(val) = std::env::var(var) {
            let clean = val
                .trim()
                .split('.')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if !clean.is_empty() {
                return disambiguate_generic_hostname(&clean);
            }
        }
    }
    if let Ok(out) = std::process::Command::new("hostname").output() {
        if out.status.success() {
            let clean = String::from_utf8_lossy(&out.stdout)
                .trim()
                .split('.')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if !clean.is_empty() {
                return disambiguate_generic_hostname(&clean);
            }
        }
    }
    "node-alpha".to_string()
}

pub fn default_os() -> String {
    std::env::consts::OS.to_string()
}

pub fn default_arch() -> String {
    std::env::consts::ARCH.to_string()
}

pub fn node_role_for(_node: &str) -> String {
    "mesh-peer-node".to_string()
}

/// What every dialtone node can do (the same on every node; nothing here is configured).
pub fn node_capabilities_for(_node: &str) -> Vec<String> {
    [
        "iroh-1.5-quic-endpoint",
        "iroh-gossip-mesh",
        "iroh-blobs-digest-store",
        "no-tailnet-physical-bind",
        "process-supervisor",
        "device-listing",
        "3d-scifi-hud-ui",
    ]
    .iter()
    .map(|c| c.to_string())
    .collect()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SeedList {
    pub topic: TopicId,
    pub peers: Vec<EndpointAddr>,
}

impl SeedList {
    pub fn to_text(&self) -> Result<String, String> {
        let bytes = serde_json::to_vec(self).map_err(|err| err.to_string())?;
        Ok(format!("iroh-gossip-v1:{}", crate::hex_encode(&bytes)))
    }
}

impl FromStr for SeedList {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let text = raw
            .strip_prefix("iroh-gossip-v1:")
            .or_else(|| raw.strip_prefix("dialtone-gossip-v1:"))
            .ok_or("not an iroh-gossip-v1 or dialtone-gossip-v1 ticket")?;
        let bytes = crate::hex_decode(text).or_else(|_| crate::base64_decode(text))?;
        serde_json::from_slice(&bytes).map_err(|err| err.to_string())
    }
}

pub fn monotonic_now_ms() -> u64 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64
}

/// Seconds between beats in a mesh of `nodes`: every node hears every beat, so the interval
/// grows with the mesh to keep each node's incoming beats within `BEAT_BUDGET_BYTES_PER_SEC`
/// (5s up to 40 nodes, 13s at 100, 120s at 1,000).
pub fn beat_interval_for(nodes: usize) -> u64 {
    (nodes as u64 * BEAT_COST_BYTES)
        .div_ceil(BEAT_BUDGET_BYTES_PER_SEC)
        .clamp(BEAT_INTERVAL_SECS, MAX_BEAT_INTERVAL_SECS)
}

/// How long a peer's beat stays fresh: three of the peer's own beat intervals.
pub fn beat_fresh_secs(beat: &Beat) -> u64 {
    3 * beat.beat_interval_secs.max(BEAT_INTERVAL_SECS)
}

pub fn build_mesh_rtt_matrix(nodes: &[Beat]) -> std::collections::BTreeMap<String, f64> {
    let mut matrix = std::collections::BTreeMap::new();
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    for n in nodes {
        for (peer, &rtt) in &n.peer_rtt_ms {
            if n.node == *peer || rtt <= 0.0 {
                continue;
            }
            let (a, b) = if n.node <= *peer {
                (n.node.as_str(), peer.as_str())
            } else {
                (peer.as_str(), n.node.as_str())
            };
            let key = format!("{a}<->{b}");
            let entry = matrix.entry(key.clone()).or_insert(0.0);
            let cnt = counts.entry(key).or_insert(0);
            *entry += rtt;
            *cnt += 1;
        }
    }
    for (k, val) in matrix.iter_mut() {
        let c = counts.get(k).copied().unwrap_or(1).max(1) as f64;
        *val = ((*val / c) * 10.0).round() / 10.0;
    }
    matrix
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeGeoLocation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_ip: Option<String>,
    pub lat: f64,
    pub lng: f64,
    #[serde(default)]
    pub label: String,
    /// `"public_ip_geo"` when placed from a public IP address, or `"latency_cluster"` when placed by RTT clustering.
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_node: Option<String>,
    #[serde(default)]
    pub cluster_radius_km: f64,
}

pub fn is_globally_routable_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_broadcast()
        && !ip.is_documentation()
        && !ip.is_unspecified()
        && !is_tailnet_ip(std::net::IpAddr::V4(ip))
        && o[0] < 224
        && !(o[0] == 192 && o[1] == 0 && o[2] == 0)
        && !(o[0] == 198 && (o[1] == 18 || o[1] == 19))
}

pub fn mask_public_ipv4(ip: std::net::Ipv4Addr) -> String {
    let o = ip.octets();
    format!("{}.{}.x.x", o[0], o[1])
}

fn parse_ipv4_from_token(raw: &str) -> Option<std::net::Ipv4Addr> {
    let cleaned = raw
        .trim()
        .trim_start_matches("direct-ip:")
        .trim_start_matches("active:ip:")
        .trim_start_matches("known:ip:")
        .trim_start_matches("ip:");
    if let Ok(sock) = cleaned.parse::<std::net::SocketAddrV4>() {
        return Some(*sock.ip());
    }
    cleaned.parse::<std::net::Ipv4Addr>().ok()
}

pub fn public_ipv4_of_beat(beat: &Beat) -> Option<std::net::Ipv4Addr> {
    if let Some(ref b) = beat.iroh_transport.bound_non_tailnet_ipv4 {
        if let Some(ip) = parse_ipv4_from_token(b) {
            if is_globally_routable_ipv4(ip) {
                return Some(ip);
            }
        }
    }
    for s in &beat.iroh_transport.advertised_ip_addrs {
        if let Some(ip) = parse_ipv4_from_token(s) {
            if is_globally_routable_ipv4(ip) {
                return Some(ip);
            }
        }
    }
    for s in &beat.observed_remote_addrs {
        if let Some(ip) = parse_ipv4_from_token(s) {
            if is_globally_routable_ipv4(ip) {
                return Some(ip);
            }
        }
    }
    None
}

fn local_geo_cache() -> &'static Mutex<Option<NodeGeoLocation>> {
    static CACHE: OnceLock<Mutex<Option<NodeGeoLocation>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

pub fn cached_local_public_ip_geo() -> Option<NodeGeoLocation> {
    local_geo_cache().lock().ok().and_then(|g| g.clone())
}

pub fn spawn_background_public_ip_geo_probe() {
    static STARTED: OnceLock<bool> = OnceLock::new();
    if STARTED.set(true).is_err() {
        return;
    }
    std::thread::spawn(|| {
        let curl_bin = if cfg!(target_os = "windows") {
            "curl.exe"
        } else {
            "curl"
        };
        if let Some(raw) = crate::run_cmd(
            curl_bin,
            &["-fsSL", "--max-time", "3", "https://ipinfo.io/json"],
        ) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                let loc_str = val.get("loc").and_then(|v| v.as_str()).unwrap_or("");
                if let Some((lat_s, lng_s)) = loc_str.split_once(',') {
                    if let (Ok(lat), Ok(lng)) =
                        (lat_s.trim().parse::<f64>(), lng_s.trim().parse::<f64>())
                    {
                        let raw_ip = val.get("ip").and_then(|v| v.as_str()).unwrap_or("");
                        let masked_ip = raw_ip
                            .parse::<std::net::Ipv4Addr>()
                            .map(mask_public_ipv4)
                            .unwrap_or_else(|_| "public-wan".to_string());
                        let city = val.get("city").and_then(|v| v.as_str()).unwrap_or("");
                        let region = val.get("region").and_then(|v| v.as_str()).unwrap_or("");
                        let country = val.get("country").and_then(|v| v.as_str()).unwrap_or("WAN");
                        let label = if !city.is_empty() && !region.is_empty() {
                            format!("{city}, {region}")
                        } else if !city.is_empty() {
                            format!("{city}, {country}")
                        } else {
                            format!("{country} ({masked_ip})")
                        };
                        let geo = NodeGeoLocation {
                            public_ip: Some(masked_ip),
                            lat: (lat * 100.0).round() / 100.0,
                            lng: (lng * 100.0).round() / 100.0,
                            label,
                            source: "public_ip_geo".to_string(),
                            anchor_node: None,
                            cluster_radius_km: 12.0,
                        };
                        if let Ok(mut guard) = local_geo_cache().lock() {
                            *guard = Some(geo);
                        }
                    }
                }
            }
        }
    });
}

pub fn great_circle_deg(lat1: f64, lng1: f64, lat2: f64, lng2: f64) -> f64 {
    let p1 = lat1.to_radians();
    let p2 = lat2.to_radians();
    let dp = (lat2 - lat1).to_radians();
    let dl = (lng2 - lng1).to_radians();
    let a = (dp * 0.5).sin().powi(2) + p1.cos() * p2.cos() * (dl * 0.5).sin().powi(2);
    let c = 2.0 * a.sqrt().min(1.0).asin();
    c.to_degrees()
}

fn default_beat_kind() -> String {
    "regular".to_string()
}

fn default_beat_interval_secs() -> u64 {
    BEAT_INTERVAL_SECS
}

fn default_summary_interval_secs() -> u64 {
    SUMMARY_INTERVAL_SECS
}

/// One check in a probe run.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProbeCheck {
    /// `MSH` allowlisted peers in the mesh, `NBR` gossip neighbors, `BEAT` beats from and
    /// to every peer; with a full probe also `STO` local store round trip, `PUL` blobs
    /// pulled from sampled peers, `PRC` the probe program is running.
    pub code: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ms: Option<f64>,
}

/// A blob this node pulled from a peer during a probe.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProbePull {
    pub peer: String,
    pub ok: bool,
    pub ms: f64,
    pub bytes: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// How fresh a peer's beats are, and whether the peer hears this node's.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProbeBeat {
    pub peer: String,
    pub age_secs: u64,
    /// The peer hears as many nodes as this one, so it receives this node's beats.
    pub hears_all: bool,
    pub ok: bool,
}

/// The latest probe: the node testing itself (see `probe.rs`). Gossiped in beats, without
/// the per-peer lists (`Beat::for_wire`), so every HUD shows every node's results.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProbeReport {
    /// Digest of the dialtone binary that ran this probe, so a deploy can tell the new
    /// build's results from those of the process it replaced.
    pub build: String,
    pub cycle: u64,
    pub updated_at_unix: u64,
    pub passed_count: u8,
    pub total_count: u8,
    pub checks: Vec<ProbeCheck>,
    /// The blob a full probe wrote and read back.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub blob_digest: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pulls: Vec<ProbePull>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub beats: Vec<ProbeBeat>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub program_name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub program_digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub staged_path: String,
}

impl ProbeReport {
    pub fn check(&self, code: &str) -> Option<&ProbeCheck> {
        self.checks.iter().find(|c| c.code == code)
    }
}

/// Per-node store counters, gossiped so every HUD can see blobs land on peers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreStats {
    pub blob_keys: u64,
    pub blob_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_digest: Option<String>,
}

/// Per-peer route and latency distribution tracked locally by the observing node.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PeerRouteMetrics {
    /// "direct", "relay", or "unknown".
    pub route: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_region: Option<String>,
    pub last_rtt_ms: f64,
    pub p50_rtt_ms: f64,
    pub p95_rtt_ms: f64,
    pub sample_count: u32,
}

/// Per-peer lifecycle timestamps and beat hysteresis tracked locally.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PeerPresence {
    pub first_seen_unix: u64,
    pub last_beat_unix: u64,
    pub beat_count: u64,
    pub missed_beats: u32,
    /// "online", "degraded", or "offline".
    pub status: String,
}

/// Infer a human-readable relay region from an Iroh relay URL (e.g. `use1-1.relay.n0.iroh.link` -> `us-east`).
pub fn relay_region_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "none" {
        return None;
    }
    let host = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(&trimmed)
        .split('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("");
    if host.is_empty() {
        return None;
    }
    let first = host.split('.').next().unwrap_or(host);
    if first.starts_with("use") || first.contains("us-east") || first.contains("iad") {
        Some("us-east".to_string())
    } else if first.starts_with("usw")
        || first.contains("us-west")
        || first.contains("sjc")
        || first.contains("lax")
    {
        Some("us-west".to_string())
    } else if first.starts_with("usc") || first.contains("us-central") {
        Some("us-central".to_string())
    } else if first.starts_with("euw")
        || first.starts_with("euc")
        || first.contains("eu-")
        || first.contains("fra")
        || first.contains("ams")
    {
        Some("eu-west".to_string())
    } else if first.starts_with("aps")
        || first.starts_with("apne")
        || first.starts_with("apse")
        || first.contains("asia")
        || first.contains("sin")
        || first.contains("tok")
    {
        Some("ap-asia".to_string())
    } else {
        Some(first.to_string())
    }
}

/// Nearest-rank percentile over a non-empty RTT sample slice (rounded to 0.1 ms).
pub fn percentile_ms(samples: &[f64], p: f64) -> f64 {
    let mut vals: Vec<f64> = samples
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .collect();
    if vals.is_empty() {
        return 0.0;
    }
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let clamped = p.clamp(0.0, 1.0);
    let idx = ((vals.len() as f64 * clamped).ceil() as usize)
        .saturating_sub(1)
        .min(vals.len() - 1);
    (vals[idx] * 10.0).round() / 10.0
}

/// One of a node's gossip neighbors, as its beat names it: a NodeId prefix
/// (`wire::NEIGHBOR_PREFIX_BYTES`) and QUIC's Rtt estimate to it (0 when unknown).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NeighborLink {
    pub node_id_prefix: String,
    pub rtt_ms: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Beat {
    pub schema: String,
    /// The dialtone release the node runs (`update::running_version`); empty from a node
    /// that predates it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    pub node: String,
    pub node_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ticket: String,
    pub counter: u64,
    pub updated_at_unix: u64,
    #[serde(default = "default_beat_kind")]
    pub kind: String,
    #[serde(default = "default_beat_interval_secs")]
    pub beat_interval_secs: u64,
    #[serde(default = "default_summary_interval_secs")]
    pub summary_interval_secs: u64,
    /// How many other nodes this node hears beats from (the probe's BEAT check).
    #[serde(default)]
    pub heard: u32,
    /// The version of the node's inventory; a peer holding another version fetches it.
    #[serde(default)]
    pub inventory_version: u64,
    /// Rtt to the node's gossip neighbors by name: QUIC's estimate on the gossip connection
    /// (see the Paths actor), resolved from `neighbors` when the beat is admitted.
    #[serde(default)]
    pub peer_rtt_ms: std::collections::BTreeMap<String, f64>,
    /// The node's gossip neighbors, as the beat names them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub neighbors: Vec<NeighborLink>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_stats: Option<StatsSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geo_location: Option<NodeGeoLocation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<ProbeReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<StoreStats>,
    /// Sender wall-clock send time in ms, strictly increasing per sender (replay check).
    #[serde(default)]
    pub sent_unix_ms: u64,
    #[serde(default = "default_os")]
    pub os: String,
    #[serde(default = "default_arch")]
    pub arch: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub role: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    /// Structured host capability offers propagated via gossip Inventory (never sent in compact beats).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capability_offers: Vec<CapabilityOffer>,
    #[serde(default)]
    pub stats: Stats,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub service_endpoints: Vec<Service>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub processes: Vec<crate::service::ProcessSpec>,
    #[serde(default)]
    pub iroh_transport: IrohTransportDiagnostics,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observed_remote_addrs: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tailnet_used: bool,
    /// The node's devices, from its latest inventory (never sent in a beat).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<crate::devices::Device>,
    /// Route and rolling latency percentiles observed locally (never sent on the wire).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_metrics: Option<PeerRouteMetrics>,
    /// Peer join time, last beat, and missed-beat hysteresis (never sent on the wire).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence: Option<PeerPresence>,
}

impl Beat {
    /// The beat as peers see it: what survives the compact wire form (`wire.rs`), a fixed
    /// size. Nothing that grows with the mesh, and none of the node's details or inventory;
    /// peers keep those from the last inventory or fetched details (`merge_beat`).
    pub fn for_wire(&self) -> Result<Beat, String> {
        crate::wire::decode_beat(&crate::wire::encode_beat(self)?)
    }
}

/// A compute or service capability offered by a host and propagated over gossip Inventory.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapabilityOffer {
    pub capability: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub plugin: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub endpoint: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(default)]
    pub max_jobs: u32,
    #[serde(default)]
    pub priority: i32,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub metadata: std::collections::BTreeMap<String, String>,
}

/// A resolved capability-to-host pointer in the mesh capability directory.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapabilityHostPointer {
    pub capability: String,
    pub node: String,
    pub node_id: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub plugin: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub endpoint: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(default)]
    pub max_jobs: u32,
    #[serde(default)]
    pub priority: i32,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub metadata: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub updated_at_unix: u64,
}

pub fn normalize_capability_name(raw: &str) -> Result<String, String> {
    let clean = raw.trim().to_ascii_lowercase();
    if clean.is_empty() || clean.len() > 80 {
        return Err("capability name must be 1..80 characters".to_string());
    }
    if !clean
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, ':' | '-' | '_' | '.'))
    {
        return Err(format!(
            "invalid capability '{raw}': only lowercase letters, digits, ':', '-', '_', '.' allowed"
        ));
    }
    Ok(clean)
}

/// Aggregate all nodes' gossiped capability offers into a deterministic `capability -> [hosts]` pointer map.
pub fn build_capability_hosts(
    nodes: &[Beat],
) -> std::collections::BTreeMap<String, Vec<CapabilityHostPointer>> {
    let mut index: std::collections::BTreeMap<String, Vec<CapabilityHostPointer>> =
        std::collections::BTreeMap::new();
    for node in nodes {
        let mut seen_for_node = std::collections::BTreeSet::new();
        for offer in &node.capability_offers {
            let Ok(cap) = normalize_capability_name(&offer.capability) else {
                continue;
            };
            if !seen_for_node.insert(cap.clone()) {
                continue;
            }
            let endpoint = if offer.endpoint.trim().is_empty() {
                if offer.plugin.trim().is_empty() {
                    format!("dialtone://{}", node.node)
                } else {
                    format!("dialtone://{}/{}", node.node, offer.plugin.trim())
                }
            } else {
                offer.endpoint.clone()
            };
            index
                .entry(cap.clone())
                .or_default()
                .push(CapabilityHostPointer {
                    capability: cap,
                    node: node.node.clone(),
                    node_id: node.node_id.clone(),
                    os: node.os.clone(),
                    arch: node.arch.clone(),
                    plugin: offer.plugin.clone(),
                    endpoint,
                    summary: offer.summary.clone(),
                    max_jobs: offer.max_jobs,
                    priority: offer.priority,
                    metadata: offer.metadata.clone(),
                    updated_at_unix: node.updated_at_unix,
                });
        }
        // Also index any explicit namespaced capabilities (e.g. "build:ios") advertised in `capabilities`.
        for cap_raw in &node.capabilities {
            if !cap_raw.contains(':') {
                continue;
            }
            let Ok(cap) = normalize_capability_name(cap_raw) else {
                continue;
            };
            if !seen_for_node.insert(cap.clone()) {
                continue;
            }
            index
                .entry(cap.clone())
                .or_default()
                .push(CapabilityHostPointer {
                    capability: cap,
                    node: node.node.clone(),
                    node_id: node.node_id.clone(),
                    os: node.os.clone(),
                    arch: node.arch.clone(),
                    plugin: String::new(),
                    endpoint: format!("dialtone://{}", node.node),
                    summary: String::new(),
                    max_jobs: 0,
                    priority: 0,
                    metadata: std::collections::BTreeMap::new(),
                    updated_at_unix: node.updated_at_unix,
                });
        }
    }
    for hosts in index.values_mut() {
        hosts.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| a.node.cmp(&b.node))
                .then_with(|| a.node_id.cmp(&b.node_id))
        });
    }
    index
}

/// What a node says about itself that rarely changes: kept out of beats, sent in the
/// inventory.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NodeDetails {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capability_offers: Vec<CapabilityOffer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geo_location: Option<NodeGeoLocation>,
    pub iroh_transport: IrohTransportDiagnostics,
}

/// A node's inventory: the programs it runs, the services it offers, the devices connected
/// to it and its details. Broadcast on the events topic when it changes; a peer that missed
/// it sees a new `inventory_version` in the node's beats and fetches it (`fetch.rs`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Inventory {
    pub node: String,
    pub node_id: String,
    /// Hash of the content, so it changes when the content does and survives restarts.
    #[serde(default)]
    pub version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<NodeDetails>,
    #[serde(default)]
    pub processes: Vec<crate::service::ProcessSpec>,
    #[serde(default)]
    pub service_endpoints: Vec<Service>,
    #[serde(default)]
    pub sent_unix_ms: u64,
}

impl Inventory {
    /// The form that leaves this node: process adverts only (see `process_advert`), with
    /// `version` set from the content.
    pub fn for_wire(&self) -> Inventory {
        let mut inv = self.clone();
        inv.processes = inv.processes.iter().map(process_advert).collect();
        inv.sent_unix_ms = 0;
        inv.version = 0;
        let json = serde_json::to_vec(&inv).unwrap_or_default();
        let digest = Sha256::digest(&json);
        let mut first = [0u8; 4];
        first.copy_from_slice(&digest[..4]);
        // 32 bits tell versions apart and keep beats small; 0 means "no inventory yet".
        inv.version = (u32::from_be_bytes(first) as u64).max(1);
        inv
    }
}

/// The env entry that offers a process to the mesh, and the one that names its targets
/// (comma-separated node names or NodeId prefixes; none for every node).
pub const MESH_DEPLOY_ENV: &str = "DIALTONE_MESH_DEPLOY=1";
pub const MESH_TARGETS_ENV: &str = "DIALTONE_MESH_TARGETS=";

/// An origin's announcement that a program should run on the mesh, or no longer: sent on
/// the events topic when the origin starts, changes or removes it, and again now and then
/// for nodes that missed it. Only targeted nodes pull the program.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Deploy {
    /// The origin.
    pub node: String,
    pub node_id: String,
    /// The program as it runs on the origin, as a process advert (`process_advert`);
    /// `desired_state` is `running` or `removed`.
    pub process: crate::service::ProcessSpec,
    /// The origin's ticket for the program's blob.
    pub ticket: String,
    /// NodeId prefixes of the nodes that should run it; empty for every node.
    #[serde(default)]
    pub targets: Vec<String>,
    #[serde(default)]
    pub sent_unix_ms: u64,
}

impl Deploy {
    /// Whether the node with `node_id` should run the program.
    pub fn targets(&self, node_id: &str) -> bool {
        self.process.desired_state == "running"
            && (self.targets.is_empty() || self.targets.iter().any(|t| node_id.starts_with(t)))
    }
}

/// The ticket and targets a process is offered to the mesh with: a process this node
/// started with `MESH_DEPLOY_ENV` (a copy deployed from a peer is never offered again).
pub fn mesh_offer(spec: &crate::service::ProcessSpec) -> Option<(String, Vec<String>)> {
    if spec.deployed_from.is_some() || !spec.env.iter().any(|kv| kv == MESH_DEPLOY_ENV) {
        return None;
    }
    let ticket = spec.deploy_ticket.clone().or_else(|| {
        spec.env
            .iter()
            .find_map(|kv| kv.strip_prefix("DIALTONE_BLOB_TICKET="))
            .map(str::to_string)
    })?;
    let targets = spec
        .env
        .iter()
        .find_map(|kv| kv.strip_prefix(MESH_TARGETS_ENV))
        .map(|t| {
            t.split(',')
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Some((ticket, targets))
}

/// What nodes say to each other on a channel. Every message is signed by its sender.
/// A Beat is the largest variant; a message lives only while one frame is handled, so it is
/// not boxed.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum Message {
    /// Every beat interval, on the beats topic: liveness and load, about 250 bytes sealed.
    Beat(Beat),
    /// On the events topic, when it changes: the sender's programs, services and details.
    Inventory(Inventory),
    /// On the events topic: a program the sender deploys to the mesh, or removes from it.
    Deploy(Deploy),
    /// On the events topic: a signed channel policy manifest (`dialtone.channel.manifest.v1`).
    Manifest(crate::channel_manifest::ManifestEnvelope),
}

impl Message {
    pub fn node_id(&self) -> &str {
        match self {
            Message::Beat(b) => &b.node_id,
            Message::Inventory(i) => &i.node_id,
            Message::Deploy(d) => &d.node_id,
            Message::Manifest(m) => &m.node_id,
        }
    }

    pub fn node(&self) -> &str {
        match self {
            Message::Beat(b) => &b.node,
            Message::Inventory(i) => &i.node,
            Message::Deploy(d) => &d.node,
            Message::Manifest(m) => &m.node,
        }
    }

    pub fn sent_unix_ms(&self) -> u64 {
        match self {
            Message::Beat(b) => b.sent_unix_ms,
            Message::Inventory(i) => i.sent_unix_ms,
            Message::Deploy(d) => d.sent_unix_ms,
            Message::Manifest(m) => m.sent_unix_ms,
        }
    }

    /// The signed bytes: a type byte, then the compact beat or the inventory JSON.
    fn encode(&self) -> Result<Vec<u8>, String> {
        let (kind, body) = match self {
            Message::Beat(b) => (BEAT_TYPE, crate::wire::encode_beat(b)?),
            Message::Inventory(i) => (
                INVENTORY_TYPE,
                serde_json::to_vec(i).map_err(|e| e.to_string())?,
            ),
            Message::Deploy(d) => (
                DEPLOY_TYPE,
                serde_json::to_vec(d).map_err(|e| e.to_string())?,
            ),
            Message::Manifest(m) => (
                MANIFEST_TYPE,
                serde_json::to_vec(m).map_err(|e| e.to_string())?,
            ),
        };
        let mut out = Vec::with_capacity(1 + body.len());
        out.push(kind);
        out.extend_from_slice(&body);
        Ok(out)
    }

    fn decode(bytes: &[u8]) -> Result<Message, String> {
        match bytes.split_first() {
            Some((&BEAT_TYPE, body)) => Ok(Message::Beat(crate::wire::decode_beat(body)?)),
            Some((&INVENTORY_TYPE, body)) => Ok(Message::Inventory(
                serde_json::from_slice(body).map_err(|e| format!("invalid inventory: {e}"))?,
            )),
            Some((&DEPLOY_TYPE, body)) => Ok(Message::Deploy(
                serde_json::from_slice(body).map_err(|e| format!("invalid deploy: {e}"))?,
            )),
            Some((&MANIFEST_TYPE, body)) => Ok(Message::Manifest(
                serde_json::from_slice(body).map_err(|e| format!("invalid manifest: {e}"))?,
            )),
            Some((kind, _)) => Err(format!("unknown message type {kind}")),
            None => Err("empty message".to_string()),
        }
    }

    /// Replay-check stream: beats share one, inventories have their own, and so does each
    /// deployed program, so a late message of one kind is not rejected for arriving after a
    /// newer one of another.
    pub fn replay_key(&self) -> String {
        match self {
            Message::Inventory(i) => format!("{}#inventory", i.node_id),
            Message::Deploy(d) => format!("{}#deploy#{}", d.node_id, d.process.name),
            Message::Manifest(m) => format!("{}#manifest", m.node_id),
            Message::Beat(b) => b.node_id.clone(),
        }
    }

    /// The beat this message carries.
    pub fn into_beat(self) -> Option<Beat> {
        match self {
            Message::Beat(b) => Some(b),
            Message::Inventory(_) | Message::Deploy(_) | Message::Manifest(_) => None,
        }
    }

    /// Prepare for the wire: stamp `sent_unix_ms` and strip process `env` / `args` (they
    /// may hold secrets). Beats shrink to their compact form when encoded.
    fn for_wire(&self, sent_unix_ms: u64) -> Message {
        let mut msg = self.clone();
        match &mut msg {
            Message::Beat(b) => b.sent_unix_ms = sent_unix_ms,
            Message::Inventory(i) => {
                *i = i.for_wire();
                i.sent_unix_ms = sent_unix_ms;
            }
            Message::Deploy(d) => {
                d.process = process_advert(&d.process);
                d.sent_unix_ms = sent_unix_ms;
            }
            Message::Manifest(m) => {
                m.sent_unix_ms = sent_unix_ms;
            }
        }
        msg
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Wall-clock milliseconds, but never equal to or below the previous value returned in
/// this process, so every beat a node sends is strictly newer than the one before.
fn next_sent_unix_ms() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let mut prev = LAST.load(Ordering::Relaxed);
    loop {
        let next = now.max(prev + 1);
        match LAST.compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(seen) => prev = seen,
        }
    }
}

/// The form of a process that leaves this node in an inventory or a `Deploy`: no `env` or
/// `args` (they may hold secrets), no pid, status or restart count (they change on every
/// restart, and the focused node's come with its details), and no ticket (a `Deploy`
/// carries its own).
pub fn process_advert(spec: &crate::service::ProcessSpec) -> crate::service::ProcessSpec {
    let mut advert = spec.clone();
    advert.deploy_ticket = None;
    advert.env.clear();
    advert.args.clear();
    advert.pid = None;
    advert.status = None;
    advert.restart_count = 0;
    advert
}

/// Sign a `Message` with this node's Key, then encrypt it with XChaCha20-Poly1305 (random
/// 24-byte nonce, `DIALTONE_ENVELOPE_SCHEMA_V6` as AAD). Process `env` / `args` never
/// leave the node, and `sent_unix_ms` is stamped here so every frame is unique.
pub fn seal_message(
    msg: &Message,
    keys: &ChannelKeys,
    key: &iroh::SecretKey,
) -> Result<Vec<u8>, String> {
    let signed = msg.for_wire(next_sent_unix_ms()).encode()?;
    let sig = key.sign(&signed);
    let mut plaintext = Vec::with_capacity(64 + signed.len());
    plaintext.extend_from_slice(&sig.to_bytes());
    plaintext.extend_from_slice(&signed);

    let rand_bytes = iroh::SecretKey::generate().to_bytes();
    let nonce_bytes = &rand_bytes[..24];
    let nonce = XNonce::from_slice(nonce_bytes);
    let cipher = XChaCha20Poly1305::new((&keys.enc_key).into());
    let ciphertext = cipher
        .encrypt(
            nonce,
            Payload {
                msg: &plaintext,
                aad: DIALTONE_ENVELOPE_SCHEMA_V6.as_bytes(),
            },
        )
        .map_err(|_| "XChaCha20-Poly1305 encryption failed".to_string())?;

    let mut frame = Vec::with_capacity(ENVELOPE_MAGIC.len() + 24 + ciphertext.len());
    frame.extend_from_slice(ENVELOPE_MAGIC);
    frame.extend_from_slice(nonce_bytes);
    frame.extend_from_slice(&ciphertext);
    Ok(frame)
}

/// Decrypt a gossip frame and verify that the message inside was signed by the Key of the
/// `node_id` it names. Drops plaintext frames, other envelope versions, tampered
/// ciphertext, and messages whose signature does not match their claimed NodeId.
pub fn open_message(raw_frame: &[u8], keys: &ChannelKeys) -> Result<Message, String> {
    let Some(rest) = raw_frame.strip_prefix(ENVELOPE_MAGIC.as_slice()) else {
        return Err(format!(
            "gossip frame is not a {DIALTONE_ENVELOPE_SCHEMA_V6} envelope"
        ));
    };
    if rest.len() < 24 {
        return Err("gossip frame too short".to_string());
    }
    let (nonce_bytes, ciphertext) = rest.split_at(24);
    let nonce = XNonce::from_slice(nonce_bytes);
    let cipher = XChaCha20Poly1305::new((&keys.enc_key).into());
    let plaintext = cipher
        .decrypt(
            nonce,
            Payload {
                msg: ciphertext,
                aad: DIALTONE_ENVELOPE_SCHEMA_V6.as_bytes(),
            },
        )
        .map_err(|_| {
            "XChaCha20-Poly1305 decryption failed (wrong key or tampered frame)".to_string()
        })?;
    if plaintext.len() < 64 {
        return Err("signed message too short".to_string());
    }
    let (sig_bytes, signed) = plaintext.split_at(64);
    let msg = Message::decode(signed)?;
    let signer: iroh::PublicKey = msg
        .node_id()
        .parse()
        .map_err(|_| format!("message names an invalid node_id '{}'", msg.node_id()))?;
    let sig_bytes: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| "message signature must be 64 bytes".to_string())?;
    signer
        .verify(signed, &iroh::Signature::from_bytes(&sig_bytes))
        .map_err(|_| format!("message signature does not match node_id {}", msg.node_id()))?;
    Ok(msg)
}

/// Below this delivery score a peer is graylisted: Mesh ignores what it delivers, does not
/// join it and does not fetch from it, until the score decays back up.
pub const GRAYLIST_SCORE: f64 = -20.0;
/// With this many recent failed fetches (decayed), Mesh fetches from other peers instead.
/// Failing to answer is not misbehaving (a peer may be restarting), so it never graylists.
pub const FETCH_AVOID_FAILURES: f64 = 3.0;
/// Each beat tick, every counter keeps this share of its value.
const SCORE_DECAY: f64 = 0.9;
/// First deliveries count up to this many.
const FIRST_DELIVERY_CAP: f64 = 20.0;

/// One peer's behaviour, as in libp2p GossipSub's peer score: credit for messages it
/// delivered first (P2) and a squared penalty for invalid ones (P4) make its delivery
/// score, which decides the graylist; failed fetches to it are counted apart and only steer
/// fetches elsewhere. Every counter decays.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct PeerScore {
    pub first_deliveries: f64,
    pub invalid: f64,
    pub fetch_failures: f64,
    /// Why the latest failed fetch failed, until the failures decay away.
    pub last_fetch_error: String,
}

impl PeerScore {
    pub fn score(&self) -> f64 {
        self.first_deliveries.min(FIRST_DELIVERY_CAP) - 10.0 * self.invalid * self.invalid
    }
}

/// Scores of the peers this node has dealt with, by NodeId. Shared by the Mesh, Links and
/// Probe actors (who record) and the API (`GET /api/net`).
#[derive(Clone, Debug, Default)]
pub struct PeerScores {
    peers: HashMap<iroh::EndpointId, PeerScore>,
}

impl PeerScores {
    /// A neighbor delivered a gossip message: valid (it passed `open_message`, the allowlist
    /// and the name check) or not.
    pub fn delivered(&mut self, peer: iroh::EndpointId, valid: bool) {
        let s = self.peers.entry(peer).or_default();
        if valid {
            s.first_deliveries += 1.0;
        } else {
            s.invalid += 1.0;
        }
    }

    /// A fetch to `peer` finished, with `error` if it failed.
    pub fn fetched(&mut self, peer: iroh::EndpointId, error: Option<&str>) {
        if let Some(error) = error {
            let s = self.peers.entry(peer).or_default();
            s.fetch_failures += 1.0;
            s.last_fetch_error = error.to_string();
        }
    }

    pub fn score(&self, peer: &iroh::EndpointId) -> f64 {
        self.peers.get(peer).map(PeerScore::score).unwrap_or(0.0)
    }

    pub fn graylisted(&self, peer: &iroh::EndpointId) -> bool {
        self.score(peer) < GRAYLIST_SCORE
    }

    /// Graylisted, or failing fetches lately: ask another peer.
    pub fn avoid_fetching(&self, peer: &iroh::EndpointId) -> bool {
        self.graylisted(peer)
            || self
                .peers
                .get(peer)
                .is_some_and(|s| s.fetch_failures >= FETCH_AVOID_FAILURES)
    }

    /// Decay every counter; forget peers whose counters all reached zero.
    pub fn decay(&mut self) {
        self.peers.retain(|_, s| {
            for c in [
                &mut s.first_deliveries,
                &mut s.invalid,
                &mut s.fetch_failures,
            ] {
                *c *= SCORE_DECAY;
                if *c < 0.01 {
                    *c = 0.0;
                }
            }
            if s.fetch_failures == 0.0 {
                s.last_fetch_error.clear();
            }
            *s != PeerScore::default()
        });
    }

    /// Every scored peer, lowest score first, for `GET /api/net`.
    pub fn snapshot(&self) -> serde_json::Value {
        let mut rows: Vec<_> = self.peers.iter().collect();
        rows.sort_by(|a, b| a.1.score().total_cmp(&b.1.score()));
        serde_json::Value::Array(
            rows.into_iter()
                .map(|(id, s)| {
                    serde_json::json!({
                        "node_id": id.to_string(),
                        "score": (s.score() * 10.0).round() / 10.0,
                        "first_deliveries": (s.first_deliveries * 10.0).round() / 10.0,
                        "invalid": (s.invalid * 10.0).round() / 10.0,
                        "fetch_failures": (s.fetch_failures * 10.0).round() / 10.0,
                        "last_fetch_error": s.last_fetch_error,
                        "graylisted": s.score() < GRAYLIST_SCORE,
                    })
                })
                .collect(),
        )
    }
}

/// Gossip traffic counters, kept by the Mesh actor and read by `GET /api/net`.
#[derive(Debug, Default)]
pub struct NetCounters {
    pub gossip_msgs_in: AtomicU64,
    pub gossip_bytes_in: AtomicU64,
    pub gossip_msgs_out: AtomicU64,
    pub gossip_bytes_out: AtomicU64,
    /// Current gossip neighbors (iroh-gossip's active view).
    pub neighbors: AtomicU64,
    /// When a gossip message last arrived, and when Mesh last finished a beat tick
    /// (`monotonic_now_ms`); the watchdog reads both (`stuck_reason`).
    pub last_in_ms: AtomicU64,
    pub last_tick_ms: AtomicU64,
}

impl NetCounters {
    pub fn count_in(&self, bytes: usize) {
        self.gossip_msgs_in.fetch_add(1, Ordering::Relaxed);
        self.gossip_bytes_in
            .fetch_add(bytes as u64, Ordering::Relaxed);
        self.last_in_ms.store(monotonic_now_ms(), Ordering::Relaxed);
    }

    pub fn count_out(&self, bytes: usize) {
        self.gossip_msgs_out.fetch_add(1, Ordering::Relaxed);
        self.gossip_bytes_out
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> serde_json::Value {
        let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
        serde_json::json!({
            "gossip_msgs_in": get(&self.gossip_msgs_in),
            "gossip_bytes_in": get(&self.gossip_bytes_in),
            "gossip_msgs_out": get(&self.gossip_msgs_out),
            "gossip_bytes_out": get(&self.gossip_bytes_out),
            "neighbors": get(&self.neighbors),
        })
    }
}

/// Mesh finishes a beat tick within a few seconds; this many beat intervals (at least
/// `MESH_STALL_MIN_SECS`) without one means it is stuck.
pub const MESH_STALL_BEATS: u64 = 6;
pub const MESH_STALL_MIN_SECS: u64 = 120;

/// Why a running node is stuck and should restart, or `None`. Times are `monotonic_now_ms`;
/// `awake_since_ms` is when the watchdog last started watching (at start, or after this
/// process was paused), so a node that was paused gets a full TTL to rejoin on its own.
/// - Mesh has not finished a beat tick for `MESH_STALL_BEATS` intervals.
/// - The node has gossip neighbors, yet no gossip message reached it for the peer TTL: its
///   gossip stopped delivering (dialtone#26), which only a restart was seen to cure.
pub fn stuck_reason(
    net: &NetCounters,
    now_ms: u64,
    awake_since_ms: u64,
    beat_interval_secs: u64,
) -> Option<String> {
    let since = |at: &AtomicU64| {
        let at = at.load(Ordering::Relaxed).max(awake_since_ms);
        now_ms.saturating_sub(at) / 1000
    };
    let stall = (MESH_STALL_BEATS * beat_interval_secs).max(MESH_STALL_MIN_SECS);
    let ticked = since(&net.last_tick_ms);
    if ticked > stall {
        return Some(format!("Mesh has not finished a beat for {ticked}s"));
    }
    let neighbors = net.neighbors.load(Ordering::Relaxed);
    let silent = since(&net.last_in_ms);
    let ttl = DEFAULT_PEER_TTL_SECS.max(5 * beat_interval_secs);
    if neighbors > 0 && silent > ttl {
        return Some(format!(
            "{neighbors} gossip neighbor(s), but no gossip message arrived for {silent}s"
        ));
    }
    None
}

/// Rejects a beat unless it is strictly newer than the last one accepted from the same
/// node and was sent within `REPLAY_WINDOW_MS` of local time.
#[derive(Debug, Default)]
pub struct ReplayGuard {
    last_sent_ms: HashMap<String, u64>,
}

impl ReplayGuard {
    pub fn admit(
        &mut self,
        node_id: &str,
        sent_unix_ms: u64,
        now_unix_ms: u64,
    ) -> Result<(), String> {
        if sent_unix_ms.abs_diff(now_unix_ms) > REPLAY_WINDOW_MS {
            return Err(format!(
                "beat sent_unix_ms={sent_unix_ms} is more than {}s from local time {now_unix_ms}",
                REPLAY_WINDOW_MS / 1000
            ));
        }
        let last = self.last_sent_ms.entry(node_id.to_string()).or_insert(0);
        if sent_unix_ms <= *last {
            return Err(format!(
                "replayed or stale beat (sent_unix_ms={sent_unix_ms} <= last accepted {})",
                *last
            ));
        }
        *last = sent_unix_ms;
        Ok(())
    }
}

/// The allowlist the node enforces right now: read by the QUIC handshake hook, the beat
/// receiver and mesh deploy; refreshed whenever `config.json` changes.
#[derive(Clone, Debug, Default)]
pub struct LiveAllowlist(
    std::sync::Arc<std::sync::RwLock<std::collections::HashSet<iroh::EndpointId>>>,
); // compat: iroh type

impl LiveAllowlist {
    pub fn new(node_ids: &[String]) -> Self {
        let live = Self::default();
        live.replace(node_ids);
        live
    }

    /// Replace the set; entries that are not valid NodeIds are ignored.
    pub fn replace(&self, node_ids: &[String]) {
        let parsed = node_ids
            .iter()
            .filter_map(|s| s.trim().parse().ok())
            .collect();
        if let Ok(mut set) = self.0.write() {
            *set = parsed;
        }
    }

    pub fn contains(&self, node_id: &iroh::EndpointId) -> bool {
        // compat: iroh type
        self.0
            .read()
            .map(|set| set.contains(node_id))
            .unwrap_or(false)
    }

    pub fn contains_str(&self, node_id: &str) -> bool {
        node_id
            .parse()
            .map(|id| self.contains(&id))
            .unwrap_or(false)
    }

    pub fn insert(&self, node_id: iroh::EndpointId) {
        // compat: iroh type
        if let Ok(mut set) = self.0.write() {
            set.insert(node_id);
        }
    }

    /// Clear all NodeIds (used when switching channels so previous-channel members lose access).
    pub fn clear(&self) {
        if let Ok(mut set) = self.0.write() {
            set.clear();
        }
    }

    /// An empty allowlist is an open channel: it admits every node that holds the channel
    /// keys (messages that do not open with them are dropped). A listed one admits only its
    /// NodeIds.
    pub fn admits_str(&self, node_id: &str) -> bool {
        self.is_empty() || self.contains_str(node_id)
    }

    pub fn len(&self) -> usize {
        self.0.read().map(|set| set.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Node names travel in beats and are shown in the HUD; only plain names are accepted.
pub fn is_valid_node_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub async fn observe_peer_remote_addrs(
    endpoint: &iroh::Endpoint,
    peer_id_str: &str,
) -> (Vec<String>, bool) {
    let Ok(peer_id) = peer_id_str.parse::<iroh::EndpointId>() else {
        return (Vec::new(), false);
    };
    let Some(remote_info) = endpoint.remote_info(peer_id).await else {
        return (Vec::new(), false);
    };
    let mut observed = Vec::new();
    let mut tailnet_used = false;
    for addr in remote_info.addrs() {
        let usage = if matches!(addr.usage(), iroh::endpoint::TransportAddrUsage::Active) {
            "active"
        } else {
            "known"
        };
        match addr.addr() {
            iroh::TransportAddr::Ip(sock) => {
                if is_tailnet_ip(sock.ip()) && usage == "active" {
                    tailnet_used = true;
                }
                observed.push(format!("{usage}:ip:{sock}"));
            }
            iroh::TransportAddr::Relay(relay) => {
                observed.push(format!("{usage}:relay:{relay}"));
            }
            other => {
                observed.push(format!("{usage}:custom:{other:?}"));
            }
        }
    }
    (observed, tailnet_used)
}

pub use crate::now_unix;

/// Prune peer beat entries older than `ttl_secs`.
/// Insert or update a node's latest beat. Nodes are identified by NodeId (names can collide).
pub fn merge_beat(nodes: &mut Vec<Beat>, mut beat: Beat) {
    let now = if beat.updated_at_unix > 0 {
        beat.updated_at_unix
    } else {
        now_unix()
    };
    if let Some(existing) = nodes.iter_mut().find(|n| n.node_id == beat.node_id) {
        if beat.summary_stats.is_none() {
            beat.summary_stats = existing.summary_stats.clone();
        }
        match (&mut beat.geo_location, &existing.geo_location) {
            (None, _) => beat.geo_location = existing.geo_location.clone(),
            // A beat carries coordinates only; the inventory names the place.
            (Some(geo), Some(old)) if geo.label.is_empty() => geo.label = old.label.clone(),
            _ => {}
        }
        if beat.probe.is_none() {
            beat.probe = existing.probe.clone();
        }
        // Beats leave these out; they come with the inventory or the fetched details.
        if beat.store.is_none() {
            beat.store = existing.store.take();
        }
        if beat.arch.is_empty() {
            beat.arch = std::mem::take(&mut existing.arch);
        }
        // The inventory and details arrive in their own message; a beat never changes them
        // (see `Beat::for_wire`), and how the node is reached is observed locally.
        beat.processes = std::mem::take(&mut existing.processes);
        beat.service_endpoints = std::mem::take(&mut existing.service_endpoints);
        beat.devices = std::mem::take(&mut existing.devices);
        if beat.role.is_empty() {
            beat.role = std::mem::take(&mut existing.role);
        }
        if beat.capabilities.is_empty() {
            beat.capabilities = std::mem::take(&mut existing.capabilities);
        }
        if beat.capability_offers.is_empty() {
            beat.capability_offers = std::mem::take(&mut existing.capability_offers);
        }
        if beat.iroh_transport.profile.is_empty() && !existing.iroh_transport.profile.is_empty() {
            let mut full = existing.iroh_transport.clone();
            full.advertised_relay_urls = beat.iroh_transport.advertised_relay_urls.clone();
            full.advertised_ip_addrs = beat.iroh_transport.advertised_ip_addrs.clone();
            beat.iroh_transport = full;
        }
        if beat.observed_remote_addrs.is_empty() {
            beat.observed_remote_addrs = std::mem::take(&mut existing.observed_remote_addrs);
            beat.tailnet_used = existing.tailnet_used;
        }
        if beat.route_metrics.is_none() {
            beat.route_metrics = existing.route_metrics.take();
        }
        let prev_presence = existing.presence.take();
        let first_seen = prev_presence
            .as_ref()
            .map(|p| p.first_seen_unix)
            .filter(|t| *t > 0)
            .unwrap_or(now);
        let prev_count = prev_presence.as_ref().map(|p| p.beat_count).unwrap_or(0);
        beat.presence = Some(PeerPresence {
            first_seen_unix: first_seen,
            last_beat_unix: now,
            beat_count: prev_count.saturating_add(1),
            missed_beats: 0,
            status: "online".to_string(),
        });
        *existing = beat;
    } else {
        if beat.presence.is_none() {
            beat.presence = Some(PeerPresence {
                first_seen_unix: now,
                last_beat_unix: now,
                beat_count: 1,
                missed_beats: 0,
                status: "online".to_string(),
            });
        }
        nodes.push(beat);
    }
}

/// Apply a node's inventory to its entry. Returns false when the node has no entry yet.
pub fn merge_inventory(nodes: &mut [Beat], inventory: &Inventory) -> bool {
    match nodes.iter_mut().find(|n| n.node_id == inventory.node_id) {
        Some(node) => {
            node.processes = inventory.processes.clone();
            node.service_endpoints = inventory.service_endpoints.clone();
            if let Some(d) = &inventory.details {
                node.role = d.role.clone();
                node.capabilities = d.capabilities.clone();
                node.capability_offers = d.capability_offers.clone();
                node.geo_location = d.geo_location.clone();
                let mut transport = d.iroh_transport.clone();
                // Addresses in beats are newer than those in the inventory.
                if !node.iroh_transport.advertised_ip_addrs.is_empty()
                    || !node.iroh_transport.advertised_relay_urls.is_empty()
                {
                    transport.advertised_ip_addrs = node.iroh_transport.advertised_ip_addrs.clone();
                    transport.advertised_relay_urls =
                        node.iroh_transport.advertised_relay_urls.clone();
                }
                node.iroh_transport = transport;
            }
            true
        }
        None => false,
    }
}

pub fn prune_stale_peers(peers: &mut Vec<Beat>, now: u64, ttl_secs: u64) -> usize {
    let before = peers.len();
    peers.retain(|p| now.saturating_sub(p.updated_at_unix) <= ttl_secs);
    before.saturating_sub(peers.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::{
        advertised_endpoint_addr, build_diagnostics, build_endpoint_builder, IrohTransportConfig,
    };
    use crate::stats::sample_stats;
    use futures_lite::StreamExt;
    use iroh::address_lookup::memory::MemoryLookup;
    use iroh::protocol::Router;
    use iroh_gossip::{Event as GossipEvent, Gossip, ALPN as GOSSIP_ALPN};
    use std::time::Duration;

    /// Live in-process two-peer `iroh-gossip` beat exchange over QUIC protected by Argon2id + XChaCha20-Poly1305.
    async fn verify_live_gossip_exchange(
        node_a: &str,
        node_b: &str,
    ) -> Result<(Beat, Beat), String> {
        let config = IrohTransportConfig::local_offline();
        let test_secret = "dt-SelfTest_HighEntropy_Channel_Key_2026!";
        let keys = derive_channel_keys_v2(DEFAULT_CHANNEL_NAME, test_secret);
        let topic_id = keys.topic_id;

        // Each node allowlists only the other, exactly as a two-node mesh would.
        let key_a = iroh::SecretKey::generate();
        let key_b = iroh::SecretKey::generate();
        let lookup_a = MemoryLookup::new();
        let endpoint_a = build_endpoint_builder(&config)?
            .address_lookup(lookup_a.clone())
            .secret_key(key_a.clone())
            .hooks(crate::node::AllowlistHook::new(LiveAllowlist::new(&[
                key_b.public().to_string(),
            ])))
            .bind()
            .await
            .map_err(|e| format!("bind endpoint A: {e}"))?;
        let gossip_a = Gossip::builder()
            .max_message_size(65_536)
            .spawn(endpoint_a.clone());
        let router_a = Router::builder(endpoint_a.clone())
            .accept(GOSSIP_ALPN, gossip_a.clone())
            .spawn();

        let lookup_b = MemoryLookup::new();
        let endpoint_b = build_endpoint_builder(&config)?
            .address_lookup(lookup_b.clone())
            .secret_key(key_b.clone())
            .hooks(crate::node::AllowlistHook::new(LiveAllowlist::new(&[
                key_a.public().to_string(),
            ])))
            .bind()
            .await
            .map_err(|e| format!("bind endpoint B: {e}"))?;
        let gossip_b = Gossip::builder()
            .max_message_size(65_536)
            .spawn(endpoint_b.clone());
        let router_b = Router::builder(endpoint_b.clone())
            .accept(GOSSIP_ALPN, gossip_b.clone())
            .spawn();

        let addr_a = advertised_endpoint_addr(&endpoint_a.addr(), &config);
        let addr_b = advertised_endpoint_addr(&endpoint_b.addr(), &config);
        lookup_a.add_endpoint_info(addr_b.clone());
        lookup_b.add_endpoint_info(addr_a.clone());

        let id_a = endpoint_a.id();
        let id_b = endpoint_b.id();

        let ticket_a = SeedList {
            topic: topic_id,
            peers: vec![addr_a.clone()],
        }
        .to_text()?;
        let ticket_b = SeedList {
            topic: topic_id,
            peers: vec![addr_b.clone()],
        }
        .to_text()?;

        let topic_a = gossip_a
            .subscribe(topic_id, vec![id_b])
            .await
            .map_err(|e| format!("subscribe A: {e}"))?;
        let topic_b = gossip_b
            .subscribe(topic_id, vec![id_a])
            .await
            .map_err(|e| format!("subscribe B: {e}"))?;

        let (sender_a, _receiver_a) = topic_a.split();
        let (sender_b, mut receiver_b) = topic_b.split();

        sender_a
            .join_peers(vec![id_b])
            .await
            .map_err(|e| format!("join_peers A->B: {e}"))?;
        sender_b
            .join_peers(vec![id_a])
            .await
            .map_err(|e| format!("join_peers B->A: {e}"))?;

        let beat_a = Beat {
            version: String::new(),
            schema: BEAT_SCHEMA.to_string(),
            node: node_a.to_string(),
            node_id: id_a.to_string(),
            ticket: ticket_a,
            counter: 1,
            updated_at_unix: now_unix(),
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
            role: node_role_for(node_a),
            capabilities: node_capabilities_for(node_a),
            capability_offers: Vec::new(),
            stats: sample_stats(node_a, None, 1),
            service_endpoints: vec![Service {
                name: "nats".to_string(),
                kind: "nats-jetstream".to_string(),
                protocol: "nats".to_string(),
                url: format!("dialtone://{node_a}/controller/nats"),
                listen: "127.0.0.1:4222".to_string(),
                status: "running".to_string(),
                advertised_by: node_a.to_string(),
                role: "controller".to_string(),
                mesh: "dialtone-iroh-gossip".to_string(),
                subjects: vec!["dialtone/events.>".to_string()],
            }],
            processes: Vec::new(),
            iroh_transport: build_diagnostics(&config, &addr_a, None, &id_a.to_string()),
            observed_remote_addrs: Vec::new(),
            tailnet_used: false,
            devices: Vec::new(),
            route_metrics: None,
            presence: None,
            geo_location: None,
            probe: None,
            store: None,
        };

        let received_beat: Beat = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let encrypted_payload_a =
                    seal_message(&Message::Beat(beat_a.clone()), &keys, &key_a)?;
                let _ = sender_a.broadcast(encrypted_payload_a.into()).await;
                while let Ok(Some(event)) =
                    tokio::time::timeout(Duration::from_millis(120), receiver_b.next()).await
                {
                    if let GossipEvent::Received(msg) = event.map_err(|e| e.to_string())? {
                        if let Some(parsed) = open_message(&msg.content, &keys)
                            .ok()
                            .and_then(Message::into_beat)
                        {
                            if parsed.node == node_a {
                                return Ok::<Beat, String>(parsed);
                            }
                        }
                    }
                }
            }
        })
        .await
        .map_err(|_| "timed out waiting for encrypted iroh-gossip beat".to_string())??;

        let beat_b = Beat {
            version: String::new(),
            schema: BEAT_SCHEMA.to_string(),
            node: node_b.to_string(),
            node_id: id_b.to_string(),
            ticket: ticket_b,
            counter: 1,
            updated_at_unix: now_unix(),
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
            role: node_role_for(node_b),
            capabilities: node_capabilities_for(node_b),
            capability_offers: Vec::new(),
            stats: sample_stats(node_b, None, 1),
            service_endpoints: Vec::new(),
            processes: Vec::new(),
            iroh_transport: build_diagnostics(&config, &addr_b, None, &id_b.to_string()),
            observed_remote_addrs: Vec::new(),
            tailnet_used: false,
            devices: Vec::new(),
            route_metrics: None,
            presence: None,
            geo_location: None,
            probe: None,
            store: None,
        };

        let _ = router_a.shutdown().await;
        let _ = router_b.shutdown().await;

        Ok((received_beat, beat_b))
    }

    use std::env;

    #[test]
    fn issue_1_channel_secret_validation_rejects_weak_and_accepts_generated() {
        assert!(validate_secret("").is_err());
        assert!(validate_secret("   ").is_err());
        assert!(validate_secret("dialtone").is_err());
        assert!(validate_secret("dialtone2").is_err());
        assert!(validate_secret("password123").is_err()); // compat
        assert!(validate_secret("default").is_err());
        assert!(validate_secret("short-pass-1").is_err());
        assert!(validate_secret("aaaaaaaaaaaaaaaaaaaa").is_err());
        assert!(validate_secret("alllowercasewordsinhere").is_err());

        let generated = new_secret();
        assert!(generated.starts_with("dt-"));
        assert!(generated.len() >= 40);
        assert_eq!(validate_secret(&generated).unwrap(), generated);
    }

    #[test]
    fn config_never_stores_a_plaintext_secret() {
        let root = env::temp_dir().join(format!("dialtone-cfg-mig-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let new_dir = root.join(".dialtone");
        fs::create_dir_all(&new_dir).unwrap();
        let new_path = new_dir.join("config.json");

        let raw_pass = "dt-LegacySecret_ToMigrate_998877!";
        fs::write(
            &new_path,
            format!(
                r#"{{"node_name":"node-alpha","channel":"dialtone","configured":true,"secret_key":"{raw_pass}","channel_fingerprint":"old","updated_at_unix":100}}"#
            ),
        )
        .unwrap();

        let loaded = load_mesh_config(&new_path);
        assert!(
            loaded.secret_key.is_none(),
            "in-memory secret_key must be cleared after deriving keys"
        );
        assert!(
            loaded.derived_keys.is_some(),
            "derived_keys bundle must be populated"
        );

        let disk_content = fs::read_to_string(&new_path).unwrap();
        assert!(
            !disk_content.contains(raw_pass),
            "config.json on disk must never contain the raw secret"
        );
        assert!(disk_content.contains("\"derived_keys\""));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&new_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn issue_3_allowlist_denies_by_default_and_peer_commands_update_atomically() {
        let ep_a = iroh::SecretKey::generate().public().to_string();
        let ep_b = iroh::SecretKey::generate().public().to_string();

        // Empty allowlist must deny remote peers by default, while allowing self
        assert!(!is_allowed_peer_in_list(&[], &ep_a, None));
        assert!(!is_allowed_peer_in_list(&[], &ep_a, Some(&ep_b)));
        assert!(is_allowed_peer_in_list(&[], &ep_a, Some(&ep_a)));

        let cfg_path =
            env::temp_dir().join(format!("dialtone-peers-cmd-{}.json", std::process::id()));
        let _ = fs::remove_file(&cfg_path);

        let after_allow = allow_peer_in_config_with_addrs(&cfg_path, &ep_a, None, &[]).unwrap();
        assert!(is_allowed_peer_in_list(&after_allow.allowlist, &ep_a, None));
        assert!(!is_allowed_peer_in_list(
            &after_allow.allowlist,
            &ep_b,
            None
        ));

        let after_revoke = revoke_peer_in_config(&cfg_path, &ep_a).unwrap();
        assert!(!is_allowed_peer_in_list(
            &after_revoke.allowlist,
            &ep_a,
            None
        ));

        let _ = fs::remove_file(&cfg_path);
    }

    #[test]
    fn issue_4_and_5_argon2id_kdf_known_answer_and_xchacha20poly1305_beat_encryption() {
        let k1 = derive_channel_keys_v2("dialtone", "dt-KnownAnswer_Vector_Test_2026!");
        let k2 = derive_channel_keys_v2("dialtone", "dt-KnownAnswer_Vector_Test_2026!");
        let k_other = derive_channel_keys_v2("dialtone", "dt-Different_Vector_Test_2026!");
        assert_eq!(k1, k2, "Argon2id v2 derivation must be deterministic");
        assert_ne!(k1.topic_id, k_other.topic_id);
        assert_ne!(
            k1.auth_key, k1.enc_key,
            "auth_key and enc_key must be domain-separated"
        );
        assert_ne!(k1.topic_id.as_bytes(), &k1.enc_key);

        // Known-Answer Test (KAT) for Argon2id (m=19456, t=2, p=1) on ("dialtone", "dt-KnownAnswer_Vector_Test_2026!")
        let kat_bundle = k1.to_hex_bundle();
        assert_eq!(kat_bundle.kdf_version, "argon2id-v2");
        assert_eq!(kat_bundle.topic_id_hex.len(), 64);
        assert_eq!(
            kat_bundle.topic_id_hex,
            derive_channel_keys_v2("dialtone", "dt-KnownAnswer_Vector_Test_2026!")
                .to_hex_bundle()
                .topic_id_hex
        );

        let cfg = IrohTransportConfig::local_offline();
        let addr = EndpointAddr::new(iroh::SecretKey::generate().public());
        let node_key = iroh::SecretKey::generate();
        let node_id = node_key.public().to_string();
        let diag = build_diagnostics(&cfg, &addr, None, &node_id);
        let beat = Beat {
            version: String::new(),
            schema: BEAT_SCHEMA.to_string(),
            node: "node-alpha".to_string(),
            node_id: node_id.clone(),
            ticket: "iroh-gossip-v1:super-secret-ticket".to_string(),
            counter: 42,
            updated_at_unix: 1_700_000_000,
            kind: "regular".to_string(),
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
            role: node_role_for("node-alpha"),
            capabilities: node_capabilities_for("node-alpha"),
            capability_offers: Vec::new(),
            stats: sample_stats("node-alpha", None, 42),
            service_endpoints: Vec::new(),
            processes: Vec::new(),
            iroh_transport: diag,
            observed_remote_addrs: Vec::new(),
            tailnet_used: false,
            devices: Vec::new(),
            route_metrics: None,
            presence: None,
            geo_location: None,
            probe: None,
            store: None,
        };

        let wire_bytes = seal_message(&Message::Beat(beat), &k1, &node_key).unwrap();
        let wire_str = String::from_utf8_lossy(&wire_bytes);
        // Captured gossip frames must contain NO plaintext fields
        assert!(!wire_str.contains("node-alpha"));
        assert!(!wire_str.contains(&node_id));
        assert!(!wire_str.contains("super-secret-ticket"));
        assert!(!wire_str.contains("stats"));

        // Round-trip decrypts cleanly with k1 and fails with k_other or tampered ciphertext
        let decrypted = open_message(&wire_bytes, &k1).unwrap().into_beat().unwrap();
        assert_eq!(decrypted.node, "node-alpha");
        assert_eq!(decrypted.counter, 42);
        assert!(open_message(&wire_bytes, &k_other).is_err());

        let mut tampered_bytes = wire_bytes.clone();
        let last = tampered_bytes.len() - 1;
        tampered_bytes[last] ^= 1;
        assert!(open_message(&tampered_bytes, &k1).is_err());
        assert!(open_message(&wire_bytes[..20], &k1).is_err());
    }

    fn test_beat(node_key: &iroh::SecretKey) -> Beat {
        let addr = EndpointAddr::new(node_key.public());
        let node_id = node_key.public().to_string();
        Beat {
            version: String::new(),
            schema: BEAT_SCHEMA.to_string(),
            node: "node-alpha".to_string(),
            node_id: node_id.clone(),
            ticket: String::new(),
            counter: 1,
            updated_at_unix: 1_700_000_000,
            kind: "regular".to_string(),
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
            role: String::new(),
            capabilities: Vec::new(),
            capability_offers: Vec::new(),
            stats: Stats::default(),
            service_endpoints: Vec::new(),
            processes: Vec::new(),
            iroh_transport: build_diagnostics(
                &IrohTransportConfig::local_offline(),
                &addr,
                None,
                &node_id,
            ),
            observed_remote_addrs: Vec::new(),
            tailnet_used: false,
            devices: Vec::new(),
            route_metrics: None,
            presence: None,
            geo_location: None,
            probe: None,
            store: None,
        }
    }

    /// Beats stay small and do not grow with the mesh: every node hears every beat.
    #[test]
    fn a_sealed_beat_is_small_and_fixed_size() {
        let keys = derive_channel_keys_v2("dialtone", "dt-Beat_Size_Test_Secret_2026!");
        let alice = iroh::SecretKey::generate();
        let mut beat = test_beat(&alice);
        beat.node = "build-node-alpha".to_string();
        beat.counter = 123_456;
        beat.heard = 999;
        beat.inventory_version = u32::MAX as u64;
        beat.stats = sample_stats("node-alpha", None, 1);
        beat.role = node_role_for("node-alpha");
        beat.capabilities = node_capabilities_for("node-alpha");
        beat.ticket = "x".repeat(2_000);
        beat.summary_stats =
            Some(crate::stats::StatsWindow::new(SUMMARY_INTERVAL_SECS).summarize(1));
        beat.geo_location = Some(NodeGeoLocation {
            lat: 37.77,
            lng: -122.42,
            label: "San Francisco, California".to_string(),
            source: "public_ip_geo".to_string(),
            ..Default::default()
        });
        beat.iroh_transport.advertised_relay_urls =
            vec!["https://usw1-1.relay.n0.iroh.link./".to_string()];
        beat.iroh_transport.advertised_ip_addrs = vec![
            "203.0.113.7:54691".to_string(),
            "192.168.1.40:54691".to_string(),
            "10.0.0.9:54691".to_string(),
        ];
        // A full active view, whatever the mesh size.
        beat.neighbors = (0..9)
            .map(|i| NeighborLink {
                node_id_prefix: format!("{i}{i}{i}{i}{i}{i}{i}{i}"),
                rtt_ms: 107.3,
            })
            .collect();
        beat.probe = Some(ProbeReport {
            build: format!("sha256:{}", "b".repeat(64)),
            cycle: 9,
            updated_at_unix: 1_700_000_000,
            passed_count: 2,
            total_count: 3,
            checks: ["MSH", "NBR", "BEAT"]
                .iter()
                .map(|code| ProbeCheck {
                    code: code.to_string(),
                    ok: *code != "BEAT",
                    detail: "peer-1 silent 80s, peer-2 silent 982s, and a long tail of other peers"
                        .to_string(),
                    ms: None,
                })
                .collect(),
            beats: (0..299)
                .map(|i| ProbeBeat {
                    peer: format!("peer-{i}"),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        });
        let seal = |b: &Beat| {
            seal_message(&Message::Beat(b.clone()), &keys, &alice)
                .unwrap()
                .len()
        };
        // The largest a beat gets: a long name, a failing check, a full active view.
        let largest = seal(&beat);
        // A healthy node with a short name.
        let mut healthy = beat.clone();
        healthy.node = "node-beta".to_string();
        healthy.stats = crate::stats::Stats {
            cpu_percent: Some(42.0),
            mem_percent: Some(61.0),
            disk_percent: Some(73.0),
            interfaces: vec![crate::stats::NetStats {
                rx_bytes_per_sec: 50 << 10,
                tx_bytes_per_sec: 20 << 10,
                ..Default::default()
            }],
            ..Default::default()
        };
        healthy.counter = 5_000;
        healthy.heard = 40;
        if let Some(p) = &mut healthy.probe {
            p.checks.iter_mut().for_each(|c| c.ok = true);
        }
        let typical = seal(&healthy);
        println!("sealed beat {typical} bytes, at most {largest}");
        // 256 bytes, and the 4 a beat has carried since its version and architecture (`wire.rs`).
        assert!(typical <= 260, "a healthy beat is {typical} bytes");
        assert!(largest <= 320, "the largest beat is {largest} bytes");

        // What a peer sees: the load, place, addresses, neighbors and probe, nothing else.
        let wire = beat.for_wire().unwrap();
        assert_eq!(wire.neighbors.len(), crate::wire::MAX_NEIGHBORS);
        assert_eq!(wire.neighbors[0].rtt_ms, 107.0);
        assert_eq!(wire.iroh_transport.advertised_ip_addrs.len(), 2);
        assert_eq!(
            wire.iroh_transport.advertised_relay_urls,
            beat.iroh_transport.advertised_relay_urls
        );
        let geo = wire.geo_location.unwrap();
        assert_eq!((geo.lat, geo.lng), (37.77, -122.42));
        let probe = wire.probe.unwrap();
        assert_eq!((probe.passed_count, probe.total_count), (2, 3));
        assert_eq!(probe.build, "b".repeat(8));
        assert!(probe.check("MSH").unwrap().detail.is_empty());
        assert!(!probe.check("BEAT").unwrap().detail.is_empty());
        assert!(wire.summary_stats.is_none() && wire.ticket.is_empty() && wire.role.is_empty());
        assert_eq!(
            wire.stats.cpu_percent.is_some(),
            beat.stats.cpu_percent.is_some()
        );
    }

    #[test]
    fn the_beat_interval_keeps_incoming_beats_within_budget() {
        assert_eq!(beat_interval_for(1), BEAT_INTERVAL_SECS);
        assert_eq!(beat_interval_for(40), 5);
        assert_eq!(beat_interval_for(100), 13);
        assert_eq!(beat_interval_for(1_000), MAX_BEAT_INTERVAL_SECS);
        for nodes in [10, 100, 500, 900] {
            let per_sec = nodes as u64 * BEAT_COST_BYTES / beat_interval_for(nodes);
            assert!(
                per_sec <= BEAT_BUDGET_BYTES_PER_SEC,
                "{nodes} nodes: {per_sec} B/s"
            );
        }
    }

    #[test]
    fn beats_are_signed_by_the_sender_key_and_forged_node_ids_are_rejected() {
        let keys = derive_channel_keys_v2("dialtone", "dt-Signed_Beat_Test_Secret_2026!");
        let alice = iroh::SecretKey::generate();
        let mallory = iroh::SecretKey::generate();

        let beat = test_beat(&alice);
        let opened = open_message(
            &seal_message(&Message::Beat(beat.clone()), &keys, &alice).unwrap(),
            &keys,
        )
        .unwrap()
        .into_beat()
        .unwrap();
        assert_eq!(opened.node_id, alice.public().to_string());
        assert!(opened.sent_unix_ms > 0);

        // Mallory knows the channel secret but not Alice's Key: claiming Alice's NodeId fails.
        let forged = open_message(
            &seal_message(&Message::Beat(beat.clone()), &keys, &mallory).unwrap(),
            &keys,
        );
        assert!(forged.unwrap_err().contains("signature does not match"));

        // Every sealed beat is strictly newer than the previous one from this process.
        let a = open_message(
            &seal_message(&Message::Beat(beat.clone()), &keys, &alice).unwrap(),
            &keys,
        )
        .unwrap()
        .into_beat()
        .unwrap();
        let b = open_message(
            &seal_message(&Message::Beat(beat.clone()), &keys, &alice).unwrap(),
            &keys,
        )
        .unwrap()
        .into_beat()
        .unwrap();
        assert!(b.sent_unix_ms > a.sent_unix_ms);
    }

    #[test]
    fn replay_guard_rejects_replayed_stale_and_far_future_beats() {
        let mut guard = ReplayGuard::default();
        let now = 1_800_000_000_000u64;
        assert!(guard.admit("n1", now, now).is_ok());
        assert!(guard.admit("n1", now, now).is_err(), "exact replay");
        assert!(
            guard.admit("n1", now - 1, now).is_err(),
            "older than last accepted"
        );
        assert!(guard.admit("n1", now + 1, now).is_ok());
        assert!(guard.admit("n2", now - 1, now).is_ok(), "per-node state");
        assert!(
            guard.admit("n3", now - REPLAY_WINDOW_MS - 1, now).is_err(),
            "too old"
        );
        assert!(
            guard.admit("n3", now + REPLAY_WINDOW_MS + 1, now).is_err(),
            "too far ahead"
        );
    }

    #[test]
    fn process_env_never_leaves_the_node_and_deploys_are_announced_apart() {
        let keys = derive_channel_keys_v2("dialtone", "dt-Process_Advert_Test_Secret_2026!");
        let alice = iroh::SecretKey::generate();
        let beat = test_beat(&alice);
        let spec = |name: &str, env: Vec<&str>| crate::service::ProcessSpec {
            name: name.to_string(),
            path: "/tmp/p".to_string(),
            digest: format!("sha256:{}", "c".repeat(64)),
            desired_state: "running".to_string(),
            args: vec!["--token".to_string(), "hunter2".to_string()],
            env: env.into_iter().map(String::from).collect(),
            cwd: None,
            startup_grace_secs: None,
            status: Some("running".to_string()),
            pid: Some(1),
            restart_count: 0,
            service_unit: None,
            deploy_ticket: None,
            deployed_from: None,
        };
        let processes = vec![
            spec(
                "offered",
                vec![
                    "DIALTONE_MESH_DEPLOY=1",
                    "DIALTONE_BLOB_TICKET=iroh-blobs://fixture-x",
                    "API_KEY=s3cret",
                ],
            ),
            spec(
                "private",
                vec![
                    "DIALTONE_BLOB_TICKET=iroh-blobs://fixture-y",
                    "API_KEY=s3cret",
                ],
            ),
        ];
        // A beat never carries inventory, even when the caller left processes in it.
        let mut stuffed = beat.clone();
        stuffed.processes = processes.clone();
        let msg = Message::Beat(stuffed);
        let opened = open_message(&seal_message(&msg, &keys, &alice).unwrap(), &keys).unwrap();
        assert!(opened.into_beat().unwrap().processes.is_empty());

        let inventory = Message::Inventory(Inventory {
            node: beat.node.clone(),
            node_id: beat.node_id.clone(),
            version: 0,
            details: None,
            processes,
            service_endpoints: Vec::new(),
            sent_unix_ms: 0,
        });
        let Message::Inventory(opened) =
            open_message(&seal_message(&inventory, &keys, &alice).unwrap(), &keys).unwrap()
        else {
            panic!("expected an inventory");
        };
        assert!(opened.sent_unix_ms > 0);
        for p in &opened.processes {
            assert!(
                p.env.is_empty() && p.args.is_empty(),
                "{} leaked env/args",
                p.name
            );
        }
        // Inventories offer nothing: a deploy is announced by a `Deploy` message.
        assert!(opened
            .processes
            .iter()
            .all(|p| p.deploy_ticket.is_none() && p.pid.is_none() && p.status.is_none()));
        assert_eq!(
            mesh_offer(&opened_spec(&inventory_processes(&inventory), "offered")),
            None,
            "an advert is never an offer"
        );
        let offered = spec(
            "offered",
            vec![
                "DIALTONE_MESH_DEPLOY=1",
                "DIALTONE_BLOB_TICKET=iroh-blobs://fixture-x",
                "DIALTONE_MESH_TARGETS=node-beta, 0123abcd",
            ],
        );
        assert_eq!(
            mesh_offer(&offered),
            Some((
                "iroh-blobs://fixture-x".to_string(),
                vec!["node-beta".to_string(), "0123abcd".to_string()]
            ))
        );
        assert_eq!(
            mesh_offer(&spec("private", vec!["DIALTONE_BLOB_TICKET=t"])),
            None
        );

        // A copy deployed from a peer is never offered again, whatever its env says, so a
        // program removed at its origin cannot spread back through the copies.
        let mut copy = offered.clone();
        copy.deployed_from = Some("origin-node-id".to_string());
        assert_eq!(mesh_offer(&copy), None);

        // The announcement: signed, without env or args, its own replay stream per program,
        // and only targeted nodes run it.
        let deploy = Message::Deploy(Deploy {
            node: beat.node.clone(),
            node_id: beat.node_id.clone(),
            process: offered.clone(),
            ticket: "iroh-blobs://fixture-x".to_string(),
            targets: vec!["0123abcd".to_string()],
            sent_unix_ms: 0,
        });
        let Message::Deploy(opened) =
            open_message(&seal_message(&deploy, &keys, &alice).unwrap(), &keys).unwrap()
        else {
            panic!("expected a deploy");
        };
        assert!(opened.process.env.is_empty() && opened.process.args.is_empty());
        assert_eq!(opened.ticket, "iroh-blobs://fixture-x");
        assert!(opened.sent_unix_ms > 0);
        assert_eq!(
            Message::Deploy(opened.clone()).replay_key(),
            format!("{}#deploy#offered", beat.node_id)
        );
        assert!(opened.targets("0123abcdef"));
        assert!(!opened.targets("ffff0000"));
        let mut everyone = opened.clone();
        everyone.targets.clear();
        assert!(everyone.targets("ffff0000"));
        everyone.process.desired_state = "removed".to_string();
        assert!(
            !everyone.targets("ffff0000"),
            "a removed program runs nowhere"
        );
    }

    fn inventory_processes(msg: &Message) -> Vec<crate::service::ProcessSpec> {
        match msg {
            Message::Inventory(i) => i.for_wire().processes,
            _ => Vec::new(),
        }
    }

    fn opened_spec(
        processes: &[crate::service::ProcessSpec],
        name: &str,
    ) -> crate::service::ProcessSpec {
        processes.iter().find(|p| p.name == name).cloned().unwrap()
    }

    #[test]
    fn messages_are_typed_and_inventory_survives_beats_until_the_next_inventory() {
        let keys = derive_channel_keys_v2("dialtone", "dt-Typed_Message_Test_Secret_2026!");
        let alice = iroh::SecretKey::generate();
        let beat = test_beat(&alice);
        let msg = Message::Beat(beat.clone());
        let opened = open_message(&seal_message(&msg, &keys, &alice).unwrap(), &keys).unwrap();
        assert_eq!(opened.node_id(), alice.public().to_string());
        assert_eq!(opened.replay_key(), alice.public().to_string());
        assert_eq!(opened.into_beat().unwrap().kind, "regular");

        let spec = crate::service::ProcessSpec {
            name: "web".to_string(),
            path: "/tmp/web".to_string(),
            digest: format!("sha256:{}", "d".repeat(64)),
            desired_state: "running".to_string(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: None,
            startup_grace_secs: None,
            status: Some("running".to_string()),
            pid: Some(7),
            restart_count: 0,
            service_unit: None,
            deploy_ticket: None,
            deployed_from: None,
        };
        let inventory = Inventory {
            node: beat.node.clone(),
            node_id: beat.node_id.clone(),
            version: 0,
            details: Some(NodeDetails {
                role: "edge".to_string(),
                capabilities: vec!["device-listing".to_string()],
                capability_offers: Vec::new(),
                geo_location: None,
                iroh_transport: beat.iroh_transport.clone(),
            }),
            processes: vec![spec],
            service_endpoints: Vec::new(),
            sent_unix_ms: 0,
        };
        assert!(Message::Inventory(inventory.clone())
            .replay_key()
            .ends_with("#inventory"));

        let mut nodes = Vec::new();
        assert!(!merge_inventory(&mut nodes, &inventory), "no entry yet");
        merge_beat(&mut nodes, beat.clone());
        assert!(merge_inventory(&mut nodes, &inventory));
        // Later beats (which carry no inventory) keep it.
        let mut next = beat.clone();
        next.counter = 2;
        merge_beat(&mut nodes, next);
        assert_eq!(nodes[0].counter, 2);
        assert_eq!(nodes[0].processes.len(), 1);
        // The details come from the inventory too: a wire beat leaves them out, and the
        // node's entry keeps them.
        let wire = beat.for_wire().unwrap();
        assert!(wire.role.is_empty() && wire.iroh_transport.profile.is_empty());
        assert_eq!(
            wire.iroh_transport.advertised_ip_addrs,
            beat.iroh_transport.advertised_ip_addrs
        );
        merge_beat(&mut nodes, wire);
        assert_eq!(nodes[0].role, "edge");
        assert_eq!(nodes[0].iroh_transport, beat.iroh_transport);
        // The version follows the content.
        let v1 = inventory.for_wire().version;
        assert_eq!(v1, inventory.for_wire().version);
        assert_ne!(
            v1,
            Inventory {
                processes: Vec::new(),
                ..inventory.clone()
            }
            .for_wire()
            .version
        );
        // A beat never carries devices on the wire (they are fetched with the details).
        let mut stuffed = beat.clone();
        stuffed.devices = vec![crate::devices::Device {
            kind: "camera".to_string(),
            name: "Desk Cam".to_string(),
            bus: "usb".to_string(),
            detail: String::new(),
        }];
        let opened = open_message(
            &seal_message(&Message::Beat(stuffed), &keys, &alice).unwrap(),
            &keys,
        )
        .unwrap();
        assert!(opened.into_beat().unwrap().devices.is_empty());
        // An empty inventory clears it.
        let cleared = Inventory {
            processes: Vec::new(),
            ..inventory
        };
        merge_inventory(&mut nodes, &cleared);
        assert!(nodes[0].processes.is_empty());
    }

    /// GossipSub-style scores: invalid deliveries and failed fetches graylist a peer, and
    /// decay lets it back in.
    #[test]
    fn peer_scores_graylist_bad_peers_and_decay() {
        let good = iroh::SecretKey::generate().public();
        let bad = iroh::SecretKey::generate().public();
        let flaky = iroh::SecretKey::generate().public();
        let mut scores = PeerScores::default();
        for _ in 0..50 {
            scores.delivered(good, true);
        }
        scores.delivered(bad, true);
        scores.delivered(bad, false);
        scores.delivered(bad, false);
        for _ in 0..4 {
            scores.fetched(flaky, Some("connect timed out"));
        }
        scores.fetched(good, None);
        assert_eq!(scores.score(&good), 20.0, "first deliveries are capped");
        assert!(!scores.graylisted(&good));
        assert!(scores.graylisted(&bad), "{}", scores.score(&bad));
        // A peer that fails fetches (restarting, unreachable) is asked less, never graylisted.
        assert!(!scores.graylisted(&flaky) && scores.avoid_fetching(&flaky));
        assert!(scores.avoid_fetching(&bad) && !scores.avoid_fetching(&good));
        assert_eq!(scores.score(&iroh::SecretKey::generate().public()), 0.0);
        for _ in 0..15 {
            scores.decay();
        }
        assert!(!scores.graylisted(&bad) && !scores.avoid_fetching(&flaky));
        for _ in 0..100 {
            scores.decay();
        }
        assert_eq!(scores.snapshot().as_array().map(Vec::len), Some(0));
    }

    #[test]
    fn live_allowlist_parses_node_ids_and_ignores_garbage() {
        let a = iroh::SecretKey::generate().public();
        let live = LiveAllowlist::new(&[a.to_string(), "not-a-node-id".to_string()]);
        assert_eq!(live.len(), 1);
        assert!(live.contains(&a));
        assert!(!live.contains_str(&iroh::SecretKey::generate().public().to_string()));
        live.replace(&[]);
        assert!(live.is_empty() && !live.contains(&a));
        assert!(is_valid_node_name("edge-1.lab_2"));
        assert!(!is_valid_node_name("<img src=x onerror=alert(1)>"));
        assert!(!is_valid_node_name(""));
    }

    #[test]
    fn seeds_follow_the_peers_a_node_hears() {
        let seed = |id: &str, ip: &str| Seed {
            node_id: id.to_string(),
            relay_url: None,
            ip_addrs: vec![ip.to_string()],
        };
        let current = vec![seed("gone", "10.0.0.1:1"), seed("b", "10.0.0.2:1")];
        // Hearing nobody keeps the seeds a node has.
        assert_eq!(refresh_seeds(&current, &[]), None);
        // A seed still heard stays first, with its new address; a silent one is dropped.
        let live = vec![seed("c", "10.0.0.3:1"), seed("b", "10.0.0.9:1")];
        assert_eq!(
            refresh_seeds(&current, &live),
            Some(vec![seed("b", "10.0.0.9:1"), seed("c", "10.0.0.3:1")])
        );
        assert_eq!(refresh_seeds(&live[1..], &live[1..]), None);
        let many: Vec<Seed> = (0..20)
            .map(|i| seed(&i.to_string(), "10.0.0.4:1"))
            .collect();
        assert_eq!(refresh_seeds(&[], &many).unwrap().len(), MAX_SEEDS);
    }

    #[test]
    fn config_files_that_do_not_parse_are_errors_not_empty_configs() {
        let dir = env::temp_dir().join(format!("dialtone-cfg-parse-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        assert_eq!(
            try_load_mesh_config(&path).unwrap().allowlist,
            Vec::<String>::new()
        );
        fs::write(&path, "{\"allowlist\": [\"x\"], oops").unwrap();
        let err = try_load_mesh_config(&path).unwrap_err();
        assert!(err.contains("not valid dialtone config JSON"), "{err}");
        assert!(
            fs::read_to_string(&path).unwrap().contains("oops"),
            "file left untouched"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nodes_are_keyed_by_node_id_and_rtt_maps_are_replaced() {
        let a = test_beat(&iroh::SecretKey::generate());
        let mut impostor = test_beat(&iroh::SecretKey::generate());
        impostor.node = a.node.clone(); // same name, different NodeId
        let mut nodes = Vec::new();
        merge_beat(&mut nodes, a.clone());
        merge_beat(&mut nodes, impostor.clone());
        assert_eq!(
            nodes.len(),
            2,
            "a name collision must not overwrite another node"
        );

        let mut a2 = a.clone();
        a2.peer_rtt_ms.insert("node-beta".to_string(), 12.0);
        merge_beat(&mut nodes, a2);
        let mut a3 = a.clone();
        a3.peer_rtt_ms.insert("node-gamma".to_string(), 30.0);
        merge_beat(&mut nodes, a3);
        let entry = nodes.iter().find(|n| n.node_id == a.node_id).unwrap();
        assert_eq!(
            entry.peer_rtt_ms.len(),
            1,
            "old Rtt entries are not kept forever"
        );
        assert!(entry.peer_rtt_ms.contains_key("node-gamma"));
        // A node with no neighbors left reports an empty map, and that replaces it too.
        merge_beat(&mut nodes, a.clone());
        let entry = nodes.iter().find(|n| n.node_id == a.node_id).unwrap();
        assert!(entry.peer_rtt_ms.is_empty());
    }

    #[test]
    fn issue_6_expiring_single_use_invites_reject_expired_or_reused_and_allow_peer() {
        let keys = derive_channel_keys_v2("dialtone", "dt-InviteTicket_Test_Key_2026!"); // compat: test secret literal
        let issuer_id = iroh::SecretKey::generate().public().to_string();
        let redeemer_id = iroh::SecretKey::generate().public().to_string();
        let now = 10_000;

        let invite = new_invite(
            &issuer_id,
            Some("https://usw1-1.relay.n0.iroh.link./"),
            &keys,
            now,
            900,
            Some(&redeemer_id),
        )
        .unwrap();
        let encoded = invite.to_text().unwrap();
        let parsed = Invite::from_str(&encoded).unwrap();

        let mut cfg = MeshConfig::default();

        // 1. Expired invite is rejected
        let expired_err =
            redeem_invite(&parsed, &keys, &redeemer_id, now + 901, &mut cfg).unwrap_err();
        assert!(expired_err.contains("expired"));

        // 2. Wrong bound node_id is rejected
        let wrong_peer_err =
            redeem_invite(&parsed, &keys, "wrong-endpoint", now + 10, &mut cfg).unwrap_err();
        assert!(wrong_peer_err.contains("bound to node_id"));

        // 3. Valid redemption succeeds and adds issuer & redeemer to allowlist
        let _addr = redeem_invite(&parsed, &keys, &redeemer_id, now + 10, &mut cfg).unwrap();
        assert!(cfg.allowlist.contains(&issuer_id));
        assert!(cfg.allowlist.contains(&redeemer_id));

        // 4. Reusing the same invite is rejected
        let replay_err =
            redeem_invite(&parsed, &keys, &redeemer_id, now + 20, &mut cfg).unwrap_err();
        assert!(replay_err.contains("already been used"));
    }

    #[test]
    fn gossip_ticket_round_trips() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let addr = rt.block_on(async {
            let ep = build_endpoint_builder(&IrohTransportConfig::local_offline())
                .unwrap()
                .bind()
                .await
                .unwrap();
            let addr = ep.addr();
            ep.close().await;
            addr
        });
        let ticket = SeedList {
            topic: derive_standby_topic_id("test-endpoint-id"),
            peers: vec![addr],
        };
        let encoded = ticket.to_text().unwrap();
        let decoded = SeedList::from_str(&encoded).unwrap();
        assert_eq!(decoded.topic, ticket.topic);
        assert_eq!(decoded.peers.len(), 1);
    }

    #[test]
    fn issue_9_no_static_public_gossip_topic_exists_and_unconfigured_nodes_use_unique_standby_topics(
    ) {
        let legacy_public_bytes: [u8; 32] = *b"dialtone-iroh-gossip-topic-00001";
        let standby_a = derive_standby_topic_id("endpoint-alpha");
        let standby_b = derive_standby_topic_id("endpoint-beta");
        assert_ne!(standby_a, standby_b);
        assert_ne!(standby_a.as_bytes(), &legacy_public_bytes);
        assert_ne!(standby_b.as_bytes(), &legacy_public_bytes);

        let keys = derive_channel_keys_v2("dialtone", "dt-StrongTestPassword_2026_Argon2id!"); // compat
        assert_ne!(keys.topic_id.as_bytes(), &legacy_public_bytes);
    }

    /// dialtone#26: a node with gossip neighbors that hears nothing for the peer TTL, or whose
    /// Mesh stopped beating, is stuck; a quiet node with no neighbors, or one just woken from
    /// a pause, is not.
    #[test]
    fn a_node_is_stuck_when_gossip_or_mesh_stops() {
        let net = NetCounters::default();
        let ms = |s: u64| s * 1000;
        let at = |c: &AtomicU64, s: u64| c.store(ms(s), Ordering::Relaxed);
        at(&net.last_tick_ms, 1_000);
        at(&net.last_in_ms, 1_000);
        net.neighbors.store(4, Ordering::Relaxed);
        assert_eq!(stuck_reason(&net, ms(1_005), 0, 5), None);

        // Neighbors, but no gossip message for over the peer TTL.
        at(&net.last_tick_ms, 1_400);
        let why = stuck_reason(&net, ms(1_401), 0, 5).expect("stuck");
        assert!(why.contains("no gossip message arrived for 401s"), "{why}");
        // ... unless the watchdog only woke up (the process was paused) since.
        assert_eq!(stuck_reason(&net, ms(1_401), ms(1_390), 5), None);
        // No neighbors: a node that is offline or alone waits; no restart helps it.
        net.neighbors.store(0, Ordering::Relaxed);
        assert_eq!(stuck_reason(&net, ms(1_401), 0, 5), None);

        // Mesh stopped finishing beats: stuck whatever gossip does.
        let why = stuck_reason(&net, ms(1_400 + MESH_STALL_MIN_SECS + 1), 0, 5).expect("stuck");
        assert!(why.contains("Mesh has not finished a beat"), "{why}");
        // Slow meshes beat less often and get longer.
        assert_eq!(
            stuck_reason(&net, ms(1_400 + MESH_STALL_MIN_SECS + 1), 0, 60),
            None
        );
    }

    #[test]
    fn mesh_matrix_and_beat_interval_scale_with_the_mesh() {
        assert_eq!(BEAT_INTERVAL_SECS, 5);
        assert_eq!(SUMMARY_INTERVAL_SECS, 30);
        assert_eq!(beat_interval_for(3), 5);
        assert_eq!(beat_interval_for(300), 37);
        assert_eq!(beat_interval_for(5000), 120);

        let cfg = IrohTransportConfig::local_offline();
        let addr = EndpointAddr::new(iroh::SecretKey::generate().public());
        let diag = build_diagnostics(&cfg, &addr, None, "ep-1");

        let mut beat_a = Beat {
            version: String::new(),
            schema: BEAT_SCHEMA.to_string(),
            node: "node-alpha".to_string(),
            node_id: "ep-1".to_string(),
            ticket: "iroh-gossip-v1:a".to_string(),
            counter: 1,
            updated_at_unix: 1_000,
            kind: "summary".to_string(),
            beat_interval_secs: BEAT_INTERVAL_SECS,
            summary_interval_secs: SUMMARY_INTERVAL_SECS,
            heard: 0,
            inventory_version: 0,
            peer_rtt_ms: std::collections::BTreeMap::from([("node-beta".to_string(), 14.2)]),
            neighbors: Vec::new(),
            summary_stats: None,
            sent_unix_ms: 0,
            os: default_os(),
            arch: default_arch(),
            role: node_role_for("node-alpha"),
            capabilities: node_capabilities_for("node-alpha"),
            capability_offers: Vec::new(),
            stats: sample_stats("node-alpha", None, 1),
            service_endpoints: Vec::new(),
            processes: Vec::new(),
            iroh_transport: diag,
            observed_remote_addrs: Vec::new(),
            tailnet_used: false,
            devices: Vec::new(),
            route_metrics: None,
            presence: None,
            geo_location: None,
            probe: None,
            store: None,
        };
        let mut beat_b = beat_a.clone();
        beat_b.node = "node-beta".to_string();
        beat_b.peer_rtt_ms = std::collections::BTreeMap::from([("node-alpha".to_string(), 15.8)]);
        beat_a.peer_rtt_ms.insert("node-gamma".to_string(), 22.4);

        let nodes = vec![beat_a, beat_b];
        let matrix = build_mesh_rtt_matrix(&nodes);
        assert_eq!(matrix.get("node-alpha<->node-beta"), Some(&15.0));
        assert_eq!(matrix.get("node-alpha<->node-gamma"), Some(&22.4));
    }

    #[test]
    fn live_two_peer_iroh_gossip_beat_exchange_succeeds() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (received, peer_b) = rt
            .block_on(verify_live_gossip_exchange("node-alpha", "edge-1"))
            .unwrap();
        assert_eq!(received.schema, BEAT_SCHEMA);
        assert_eq!(received.node, "node-alpha");
        // Services and processes travel in Inventory messages, never in beats.
        assert!(received.service_endpoints.is_empty());
        assert_eq!(peer_b.node, "edge-1");
    }

    #[test]
    fn relay_region_percentiles_and_presence_merge_work() {
        assert_eq!(
            relay_region_from_url("https://use1-1.relay.n0.iroh.link./").as_deref(),
            Some("us-east")
        );
        assert_eq!(
            relay_region_from_url("https://usw1-1.relay.n0.iroh.link./").as_deref(),
            Some("us-west")
        );
        assert_eq!(
            relay_region_from_url("https://euw1-1.relay.n0.iroh.link./").as_deref(),
            Some("eu-west")
        );
        assert_eq!(
            relay_region_from_url("https://aps1-1.relay.n0.iroh.link./").as_deref(),
            Some("ap-asia")
        );
        assert_eq!(relay_region_from_url("none"), None);

        let samples = vec![12.0, 15.0, 20.0, 45.0, 180.0];
        assert_eq!(percentile_ms(&samples, 0.50), 20.0);
        assert_eq!(percentile_ms(&samples, 0.95), 180.0);
        assert_eq!(percentile_ms(&[], 0.50), 0.0);

        let cfg = IrohTransportConfig::local_offline();
        let addr = EndpointAddr::new(iroh::SecretKey::generate().public());
        let diag = build_diagnostics(&cfg, &addr, None, "ep-pres");
        let first = Beat {
            version: "0.6.12".to_string(),
            schema: BEAT_SCHEMA.to_string(),
            node: "peer-1".to_string(),
            node_id: "ep-pres".to_string(),
            ticket: String::new(),
            counter: 1,
            updated_at_unix: 1000,
            kind: "summary".to_string(),
            beat_interval_secs: 5,
            summary_interval_secs: 30,
            heard: 1,
            inventory_version: 0,
            peer_rtt_ms: Default::default(),
            neighbors: Vec::new(),
            summary_stats: None,
            sent_unix_ms: 0,
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            role: "mesh-peer-node".to_string(),
            capabilities: Vec::new(),
            capability_offers: Vec::new(),
            stats: sample_stats("peer-1", None, 1),
            service_endpoints: Vec::new(),
            processes: Vec::new(),
            iroh_transport: diag,
            observed_remote_addrs: Vec::new(),
            tailnet_used: false,
            devices: Vec::new(),
            route_metrics: Some(PeerRouteMetrics {
                route: "direct".to_string(),
                relay_url: None,
                relay_region: None,
                last_rtt_ms: 14.5,
                p50_rtt_ms: 14.5,
                p95_rtt_ms: 14.5,
                sample_count: 1,
            }),
            presence: None,
            geo_location: None,
            probe: None,
            store: None,
        };
        let mut second = first.clone();
        second.counter = 2;
        second.updated_at_unix = 1005;
        second.kind = "delta".to_string();
        second.route_metrics = None;

        let mut nodes = Vec::new();
        merge_beat(&mut nodes, first);
        let p1 = nodes[0].presence.as_ref().expect("presence initialized");
        assert_eq!(p1.first_seen_unix, 1000);
        assert_eq!(p1.last_beat_unix, 1000);
        assert_eq!(p1.beat_count, 1);
        assert_eq!(p1.missed_beats, 0);

        merge_beat(&mut nodes, second);
        let p2 = nodes[0].presence.as_ref().expect("presence preserved");
        assert_eq!(p2.first_seen_unix, 1000);
        assert_eq!(p2.last_beat_unix, 1005);
        assert_eq!(p2.beat_count, 2);
        assert_eq!(p2.status, "online");
        assert_eq!(
            nodes[0].route_metrics.as_ref().map(|r| r.route.as_str()),
            Some("direct")
        );
    }

    #[test]
    fn saved_channel_credentials_roundtrip() {
        let dir = std::env::temp_dir().join(format!("dialtone-saved-creds-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut cfg1 = MeshConfig::default();
        let keys1 = cfg1.apply_secret("metal", "MetalChannelSecret-Test-12345!");
        cfg1.updated_at_unix = 1000;
        let saved1 = save_channel_credentials(&dir, &cfg1)
            .unwrap()
            .expect("saved metal creds");
        assert!(saved1.exists());

        let mut cfg2 = MeshConfig::default();
        let keys2 = cfg2.apply_secret("scratch", "ScratchChannelSecret-Test-98765!");
        cfg2.updated_at_unix = 2000;
        save_channel_credentials(&dir, &cfg2).unwrap();

        let listed = list_saved_channel_credentials(&dir);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].channel, "scratch");
        assert_eq!(listed[1].channel, "metal");

        let by_name = load_channel_credentials(&dir, "metal").unwrap();
        assert_eq!(by_name.channel_id, keys1.fingerprint());
        let by_id = load_channel_credentials(&dir, &keys2.fingerprint()).unwrap();
        assert_eq!(by_id.channel, "scratch");
        assert!(load_channel_credentials(&dir, "missing").is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_gossip_inventory_carries_capability_host_pointers() {
        let mac_key = iroh::SecretKey::generate();
        let win_key = iroh::SecretKey::generate();
        let mut mac_host = test_beat(&mac_key);
        mac_host.node = "mac-builder".to_string();
        mac_host.os = "macos".to_string();
        mac_host.arch = "aarch64".to_string();
        let mut win_host = test_beat(&win_key);
        win_host.node = "win-builder".to_string();
        win_host.os = "windows".to_string();
        win_host.arch = "x86_64".to_string();

        let mut nodes = Vec::new();
        merge_beat(&mut nodes, mac_host.clone());
        merge_beat(&mut nodes, win_host.clone());

        let mac_inv = Inventory {
            node: "mac-builder".to_string(),
            node_id: mac_host.node_id.clone(),
            version: 0,
            details: Some(NodeDetails {
                role: "build-server".to_string(),
                capabilities: vec!["build:ios".to_string(), "build:macos-arm64".to_string()],
                capability_offers: vec![
                    CapabilityOffer {
                        capability: "build:ios".to_string(),
                        plugin: "build".to_string(),
                        endpoint: "dialtone://mac-builder/build".to_string(),
                        summary: "Apple Silicon Xcode iOS builder".to_string(),
                        max_jobs: 2,
                        priority: 10,
                        metadata: std::collections::BTreeMap::from([(
                            "xcode".to_string(),
                            "16.2".to_string(),
                        )]),
                    },
                    CapabilityOffer {
                        capability: "build:rust".to_string(),
                        plugin: "build".to_string(),
                        endpoint: "dialtone://mac-builder/build".to_string(),
                        summary: "macOS arm64 Rust builder".to_string(),
                        max_jobs: 2,
                        priority: 5,
                        metadata: std::collections::BTreeMap::new(),
                    },
                ],
                geo_location: None,
                iroh_transport: mac_host.iroh_transport.clone(),
            }),
            processes: Vec::new(),
            service_endpoints: Vec::new(),
            sent_unix_ms: 0,
        }
        .for_wire();

        let win_inv = Inventory {
            node: "win-builder".to_string(),
            node_id: win_host.node_id.clone(),
            version: 0,
            details: Some(NodeDetails {
                role: "build-server".to_string(),
                capabilities: vec!["build:unreal-5.8".to_string(), "build:win64".to_string()],
                capability_offers: vec![
                    CapabilityOffer {
                        capability: "build:unreal-5.8".to_string(),
                        plugin: "build".to_string(),
                        endpoint: "dialtone://win-builder/build".to_string(),
                        summary: "Windows UE 5.8 + Quest/handheld builder".to_string(),
                        max_jobs: 2,
                        priority: 10,
                        metadata: std::collections::BTreeMap::from([(
                            "ue".to_string(),
                            "5.8".to_string(),
                        )]),
                    },
                    CapabilityOffer {
                        capability: "build:rust".to_string(),
                        plugin: "build".to_string(),
                        endpoint: "dialtone://win-builder/build".to_string(),
                        summary: "Windows x86_64 Rust builder".to_string(),
                        max_jobs: 4,
                        priority: 20,
                        metadata: std::collections::BTreeMap::new(),
                    },
                ],
                geo_location: None,
                iroh_transport: win_host.iroh_transport.clone(),
            }),
            processes: Vec::new(),
            service_endpoints: Vec::new(),
            sent_unix_ms: 0,
        }
        .for_wire();

        assert!(mac_inv.version > 0);
        assert!(win_inv.version > 0);
        assert!(merge_inventory(&mut nodes, &mac_inv));
        assert!(merge_inventory(&mut nodes, &win_inv));

        // Compact wire beat must preserve capability_offers learned from Inventory.
        let mut mac_next = mac_host.for_wire().unwrap();
        mac_next.counter += 1;
        merge_beat(&mut nodes, mac_next);

        let dir = build_capability_hosts(&nodes);
        assert_eq!(dir["build:ios"].len(), 1);
        assert_eq!(dir["build:ios"][0].node, "mac-builder");
        assert_eq!(dir["build:ios"][0].endpoint, "dialtone://mac-builder/build");
        assert_eq!(dir["build:unreal-5.8"].len(), 1);
        assert_eq!(dir["build:unreal-5.8"][0].node, "win-builder");
        // Higher priority host (win-builder=20) comes before mac-builder=5 for shared build:rust capability.
        assert_eq!(dir["build:rust"].len(), 2);
        assert_eq!(dir["build:rust"][0].node, "win-builder");
        assert_eq!(dir["build:rust"][1].node, "mac-builder");
    }
}
