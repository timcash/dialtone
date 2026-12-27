//! Temporary, scoped grant client (`dialtone lease`) backed by `dialtone.earth`.
//!
//! Wire-compatible with:
//! - `dialtone.earth` grants API (`/api/grants/request`, `/api/grants/poll`, `/api/grants/pubkey`)
//! - `AUTHBOX1` sealed envelopes (X25519 + HKDF-SHA256 + AES-256-GCM) matching `timcash/auth/internal/authbox`
//! - `dialtone.grant.lease.v1` offline-verifiable Ed25519 grant leases.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::{STANDARD as B64_STD, URL_SAFE_NO_PAD as B64U};
use base64::Engine;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use ring::agreement::{self, EphemeralPrivateKey, UnparsedPublicKey, X25519};
use ring::hkdf::{KeyType, Salt, HKDF_SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{UnparsedPublicKey as SigPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const DEFAULT_GRANTS_HUB_URL: &str = "https://dialtone.earth";
pub const GRANT_LEASE_SCHEMA: &str = "dialtone.grant.lease.v1";

const AUTHBOX_MAGIC: &[u8] = b"AUTHBOX1\n";
const AUTHBOX_PUB_PREFIX: &str = "authpub1_";
const AUTHBOX_HKDF_INFO: &[u8] = b"timcash-authbox-v1";
const AUTHBOX_AAD: &[u8] = b"AUTHBOX1";

struct Aes256KeyLen;
impl KeyType for Aes256KeyLen {
    fn len(&self) -> usize {
        32
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedGrantLease {
    pub schema: String,
    pub grant_id: String,
    pub node_id: String,
    pub node_name: String,
    pub channel: String,
    pub grant_type: String,
    pub scope: String,
    pub issued_at_unix: u64,
    pub expires_at_unix: u64,
    pub approver: String,
    pub approver_pubkey: String,
    pub signature: String,
}

#[derive(Clone, Debug)]
pub struct LeaseRequestOpts {
    pub hub_url: String,
    pub node_id: String,
    pub node_name: String,
    pub channel: String,
    pub grant_type: String,
    pub scope: String,
    pub reason: String,
    pub ttl_sec: u64,
    pub timeout_sec: u64,
    pub out_path: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LeaseOutcome {
    pub status: String,
    pub grant_id: String,
    pub node_id: String,
    pub node_name: String,
    pub channel: String,
    pub grant_type: String,
    pub scope: String,
    pub expires_at: String,
    pub lease_verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease: Option<SignedGrantLease>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload_path: Option<String>,
    pub payload_bytes: usize,
}

pub fn grants_hub_url(explicit: Option<&str>) -> String {
    if let Some(u) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return u.trim_end_matches('/').to_string();
    }
    std::env::var("DIALTONE_GRANTS_HUB_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_GRANTS_HUB_URL.to_string())
}

pub fn canonical_grant_lease_message(lease: &SignedGrantLease) -> String {
    [
        lease.schema.as_str(),
        lease.grant_id.as_str(),
        lease.node_id.as_str(),
        lease.node_name.as_str(),
        lease.channel.as_str(),
        lease.grant_type.as_str(),
        lease.scope.as_str(),
        &lease.issued_at_unix.to_string(),
        &lease.expires_at_unix.to_string(),
        lease.approver.as_str(),
        lease.approver_pubkey.as_str(),
    ]
    .join("\n")
}

/// Offline Ed25519 verification of a `dialtone.grant.lease.v1` grant lease.
pub fn verify_grant_lease(
    lease: &SignedGrantLease,
    expected_pubkey: Option<&str>,
    now_unix: u64,
) -> Result<(), String> {
    if lease.schema != GRANT_LEASE_SCHEMA {
        return Err(format!(
            "unsupported grant lease schema '{}' (expected '{GRANT_LEASE_SCHEMA}')",
            lease.schema
        ));
    }
    if lease.expires_at_unix <= now_unix {
        return Err(format!(
            "grant lease '{}' expired at {} (now={})",
            lease.grant_id, lease.expires_at_unix, now_unix
        ));
    }
    if let Some(exp) = expected_pubkey.map(str::trim).filter(|s| !s.is_empty()) {
        if !lease.approver_pubkey.eq_ignore_ascii_case(exp) {
            return Err(format!(
                "grant lease approver_pubkey '{}' does not match pinned '{}'",
                lease.approver_pubkey, exp
            ));
        }
    }
    let pub_hex = lease
        .approver_pubkey
        .strip_prefix("ed25519:")
        .ok_or_else(|| format!("invalid approver_pubkey '{}'", lease.approver_pubkey))?;
    let pub_bytes = hex::decode(pub_hex).map_err(|_| "invalid approver_pubkey hex".to_string())?;
    if pub_bytes.len() != 32 {
        return Err("approver_pubkey must be 32 bytes".to_string());
    }
    let sig_bytes = hex::decode(lease.signature.trim())
        .map_err(|_| "invalid grant lease signature hex".to_string())?;
    if sig_bytes.len() != 64 {
        return Err("grant lease signature must be 64 bytes".to_string());
    }
    let msg = canonical_grant_lease_message(lease);
    let verifier = SigPublicKey::new(&ED25519, &pub_bytes);
    verifier
        .verify(msg.as_bytes(), &sig_bytes)
        .map_err(|_| "grant lease Ed25519 signature verification failed".to_string())
}

/// Generate an ephemeral X25519 keypair and its `authpub1_<b64u32>` public string.
pub fn generate_ephemeral_x25519() -> Result<(EphemeralPrivateKey, Vec<u8>, String), String> {
    let rng = SystemRandom::new();
    let priv_key = EphemeralPrivateKey::generate(&X25519, &rng)
        .map_err(|_| "generate ephemeral X25519 key failed".to_string())?;
    let pub_key = priv_key
        .compute_public_key()
        .map_err(|_| "compute X25519 public key failed".to_string())?;
    let pub_bytes = pub_key.as_ref().to_vec();
    let auth_pub = format!("{AUTHBOX_PUB_PREFIX}{}", B64U.encode(&pub_bytes));
    Ok((priv_key, pub_bytes, auth_pub))
}

/// Seal plaintext into an `AUTHBOX1` envelope (X25519 + HKDF-SHA256 + AES-256-GCM).
pub fn seal_authbox1(recipient_auth_pub: &str, plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let raw_b64 = recipient_auth_pub
        .trim()
        .strip_prefix(AUTHBOX_PUB_PREFIX)
        .ok_or("x25519 pubkey must start with authpub1_")?;
    let peer_pub = B64U
        .decode(raw_b64)
        .map_err(|_| "invalid authpub1_ base64url")?;
    if peer_pub.len() != 32 {
        return Err("authpub1_ pubkey must decode to 32 bytes".to_string());
    }
    let rng = SystemRandom::new();
    let eph_priv = EphemeralPrivateKey::generate(&X25519, &rng)
        .map_err(|_| "generate ephemeral X25519 key failed")?;
    let eph_pub = eph_priv
        .compute_public_key()
        .map_err(|_| "compute ephemeral X25519 pubkey failed")?;
    let eph_pub_bytes = eph_pub.as_ref().to_vec();

    let mut aes_key_bytes = [0u8; 32];
    agreement::agree_ephemeral(
        eph_priv,
        &UnparsedPublicKey::new(&X25519, &peer_pub),
        |shared| {
            let mut salt_buf = [0u8; 64];
            salt_buf[..32].copy_from_slice(&eph_pub_bytes);
            salt_buf[32..].copy_from_slice(&peer_pub);
            let prk = Salt::new(HKDF_SHA256, &salt_buf).extract(shared);
            let okm = prk
                .expand(&[AUTHBOX_HKDF_INFO], Aes256KeyLen)
                .map_err(|_| "hkdf expand failed")?;
            okm.fill(&mut aes_key_bytes)
                .map_err(|_| "hkdf fill failed")?;
            Ok::<(), &'static str>(())
        },
    )
    .map_err(|_| "x25519 agreement failed")?
    .map_err(|e| e.to_string())?;

    let mut nonce_bytes = [0u8; 12];
    rng.fill(&mut nonce_bytes)
        .map_err(|_| "generate AES-GCM nonce failed")?;
    let unbound =
        UnboundKey::new(&AES_256_GCM, &aes_key_bytes).map_err(|_| "init AES-256-GCM key failed")?;
    let key = LessSafeKey::new(unbound);
    let mut in_out = plaintext.to_vec();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce_bytes),
        Aad::from(AUTHBOX_AAD),
        &mut in_out,
    )
    .map_err(|_| "AES-256-GCM seal failed")?;

    let mut out = Vec::with_capacity(AUTHBOX_MAGIC.len() + 32 + 12 + in_out.len());
    out.extend_from_slice(AUTHBOX_MAGIC);
    out.extend_from_slice(&eph_pub_bytes);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&in_out);
    Ok(out)
}

/// Decrypt an `AUTHBOX1` envelope using the recipient's ephemeral X25519 private key.
pub fn open_authbox1(
    recipient_priv: EphemeralPrivateKey,
    recipient_pub: &[u8],
    box_bytes: &[u8],
) -> Result<Vec<u8>, String> {
    if recipient_pub.len() != 32 {
        return Err("recipient X25519 public key must be 32 bytes".to_string());
    }
    let header_len = AUTHBOX_MAGIC.len() + 32 + 12;
    if box_bytes.len() < header_len + 16 || &box_bytes[..AUTHBOX_MAGIC.len()] != AUTHBOX_MAGIC {
        return Err("invalid AUTHBOX1 envelope header or length".to_string());
    }
    let eph_pub = &box_bytes[AUTHBOX_MAGIC.len()..AUTHBOX_MAGIC.len() + 32];
    let nonce_slice = &box_bytes[AUTHBOX_MAGIC.len() + 32..header_len];
    let mut nonce_bytes = [0u8; 12];
    nonce_bytes.copy_from_slice(nonce_slice);

    let mut aes_key_bytes = [0u8; 32];
    agreement::agree_ephemeral(
        recipient_priv,
        &UnparsedPublicKey::new(&X25519, eph_pub),
        |shared| {
            let mut salt_buf = [0u8; 64];
            salt_buf[..32].copy_from_slice(eph_pub);
            salt_buf[32..].copy_from_slice(recipient_pub);
            let prk = Salt::new(HKDF_SHA256, &salt_buf).extract(shared);
            let okm = prk
                .expand(&[AUTHBOX_HKDF_INFO], Aes256KeyLen)
                .map_err(|_| "hkdf expand failed")?;
            okm.fill(&mut aes_key_bytes)
                .map_err(|_| "hkdf fill failed")?;
            Ok::<(), &'static str>(())
        },
    )
    .map_err(|_| "x25519 agreement failed")?
    .map_err(|e| e.to_string())?;

    let unbound =
        UnboundKey::new(&AES_256_GCM, &aes_key_bytes).map_err(|_| "init AES-256-GCM key failed")?;
    let key = LessSafeKey::new(unbound);
    let mut buf = box_bytes[header_len..].to_vec();
    let plain = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(AUTHBOX_AAD),
            &mut buf,
        )
        .map_err(|_| "AUTHBOX1 decryption failed (tampered ciphertext or wrong key)".to_string())?;
    Ok(plain.to_vec())
}

fn write_secret_file_0600(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create dir {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod 0600 {}: {e}", tmp.display()))?;
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("install {}: {e}", path.display())
    })
}

fn random_pkce_pair() -> Result<(String, String), String> {
    let rng = SystemRandom::new();
    let mut raw = [0u8; 32];
    rng.fill(&mut raw)
        .map_err(|_| "generate PKCE verifier failed".to_string())?;
    let verifier = hex::encode(raw);
    let challenge = B64U.encode(Sha256::digest(verifier.as_bytes()));
    Ok((verifier, challenge))
}

/// Request a temporary scoped grant from `dialtone.earth`, wait for 1-tap email confirmation,
/// verify the returned Ed25519 lease offline, decrypt any `AUTHBOX1` payload locally, and write
/// it to disk with mode `0600` (never echoing secret bytes).
pub async fn request_and_poll_grant(
    opts: &LeaseRequestOpts,
    state_dir: &Path,
) -> Result<LeaseOutcome, String> {
    let hub = opts.hub_url.trim_end_matches('/');
    let (verifier, challenge) = random_pkce_pair()?;
    let (eph_priv, eph_pub, auth_pub) = generate_ephemeral_x25519()?;
    let client = crate::update::http_client()?;

    // Fetch optional pinned Ed25519 verifying key up front.
    let expected_pubkey: Option<String> =
        match client.get(format!("{hub}/api/grants/pubkey")).send().await {
            Ok(r) if r.status().is_success() => r
                .bytes()
                .await
                .ok()
                .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                .and_then(|v| v.get("pubkey").and_then(|p| p.as_str()).map(str::to_string)),
            _ => None,
        };

    let req_body = serde_json::json!({
        "node_id": opts.node_id,
        "node_name": opts.node_name,
        "channel": opts.channel,
        "grant_type": opts.grant_type,
        "scope": opts.scope,
        "reason": opts.reason,
        "ttl_sec": opts.ttl_sec,
        "code_challenge": challenge,
        "x25519_pubkey": auth_pub,
    });
    let req_payload =
        serde_json::to_vec(&req_body).map_err(|e| format!("encode grant request: {e}"))?;
    let req_resp = client
        .post(format!("{hub}/api/grants/request"))
        .header("Content-Type", "application/json")
        .body(req_payload)
        .send()
        .await
        .map_err(|e| format!("POST {hub}/api/grants/request: {e}"))?;
    let req_status = req_resp.status();
    let req_raw = req_resp
        .bytes()
        .await
        .map_err(|e| format!("read grant request response: {e}"))?;
    let req_json: serde_json::Value = serde_json::from_slice(&req_raw)
        .map_err(|e| format!("decode grant request response: {e}"))?;
    if !req_status.is_success() {
        let msg = req_json
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("grant request failed");
        return Err(format!("grant request rejected ({req_status}): {msg}"));
    }
    let grant_id = req_json
        .get("grant_id")
        .and_then(|v| v.as_str())
        .ok_or("grant request response missing grant_id")?
        .to_string();

    eprintln!(
        "dialtone lease: approval email sent via {hub} (grant_id={grant_id}, channel={}, type={}, scope={}, ttl={}s). Waiting for 1-tap confirmation...",
        opts.channel, opts.grant_type, opts.scope, opts.ttl_sec
    );

    let deadline = Instant::now() + Duration::from_secs(opts.timeout_sec.max(10));
    loop {
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for approval of grant '{grant_id}'"
            ));
        }
        let poll_payload = serde_json::to_vec(&serde_json::json!({
            "grant_id": grant_id,
            "code_verifier": verifier,
        }))
        .map_err(|e| format!("encode grant poll: {e}"))?;
        let poll_resp = client
            .post(format!("{hub}/api/grants/poll"))
            .header("Content-Type", "application/json")
            .body(poll_payload)
            .send()
            .await
            .map_err(|e| format!("POST {hub}/api/grants/poll: {e}"))?;
        let poll_status = poll_resp.status();
        let poll_raw = poll_resp
            .bytes()
            .await
            .map_err(|e| format!("read grant poll response: {e}"))?;
        let poll_json: serde_json::Value = serde_json::from_slice(&poll_raw)
            .map_err(|e| format!("decode grant poll response: {e}"))?;
        if poll_status.as_u16() == 404 {
            return Err(format!("grant '{grant_id}' expired before approval"));
        }
        if !poll_status.is_success() {
            let msg = poll_json
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("poll failed");
            return Err(format!("grant poll error ({poll_status}): {msg}"));
        }

        let status = poll_json
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("pending");
        match status {
            "pending" => {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            "denied" => return Err(format!("grant '{grant_id}' was denied")),
            "revoked" => return Err(format!("grant '{grant_id}' was revoked")),
            "approved" => {
                let lease: Option<SignedGrantLease> = poll_json
                    .get("lease")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok());
                let mut lease_verified = false;
                if let Some(ref l) = lease {
                    verify_grant_lease(l, expected_pubkey.as_deref(), crate::now_unix())?;
                    lease_verified = true;
                }

                let mut payload_path: Option<String> = None;
                let mut payload_bytes = 0usize;
                if let Some(sealed_b64) = poll_json
                    .get("sealed_payload_b64")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    let sealed = B64_STD
                        .decode(sealed_b64.trim())
                        .map_err(|_| "invalid base64 in sealed_payload_b64")?;
                    let plaintext = open_authbox1(eph_priv, &eph_pub, &sealed)?;
                    payload_bytes = plaintext.len();
                    let dest = opts.out_path.clone().unwrap_or_else(|| {
                        state_dir.join("leases").join(format!("{grant_id}.json"))
                    });
                    write_secret_file_0600(&dest, &plaintext)?;
                    payload_path = Some(dest.display().to_string());
                }

                return Ok(LeaseOutcome {
                    status: "approved".to_string(),
                    grant_id,
                    node_id: opts.node_id.clone(),
                    node_name: opts.node_name.clone(),
                    channel: opts.channel.clone(),
                    grant_type: opts.grant_type.clone(),
                    scope: opts.scope.clone(),
                    expires_at: poll_json
                        .get("expires_at")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    lease_verified,
                    lease,
                    payload_path,
                    payload_bytes,
                });
            }
            other => return Err(format!("unexpected grant status '{other}'")),
        }
    }
}

#[derive(Clone, Debug)]
pub struct AdminLeaseRequestOpts<'a> {
    pub hub_url: &'a str,
    pub channel: &'a str,
    pub node_name: &'a str,
    pub caller_id: &'a str,
    pub target: &'a str,
    pub action: &'a str,
    pub command: &'a str,
    pub reason: Option<&'a str>,
    pub ttl_sec: u64,
    pub timeout_sec: u64,
}

/// Request a 1-tap email-approved `dialtone.admin.lease.v1` directly from `dialtone.earth`
/// (replaces the legacy `timcash/auth` binary for `dialtone exec --admin` / `dialtone shell --admin`).
pub async fn request_admin_lease(
    opts: &AdminLeaseRequestOpts<'_>,
) -> Result<crate::admin_lease::AdminLease, String> {
    let hub = opts.hub_url.trim_end_matches('/');
    let (verifier, challenge) = random_pkce_pair()?;
    let client = crate::update::http_client()?;

    let grant_type = if opts.action == "shell" {
        "admin_shell"
    } else {
        "admin_exec"
    };
    let mode = if opts.command.trim().is_empty() {
        "window"
    } else {
        "once"
    };
    let cmd_sha256 = if mode == "once" {
        crate::admin_lease::command_sha256_hex(opts.command)
    } else {
        String::new()
    };
    let safe_node = if opts.node_name.trim().is_empty() {
        "dialtone-node"
    } else {
        opts.node_name.trim()
    };
    let scope = format!("admin:{}:{}", opts.target, opts.action);
    let req_body = serde_json::json!({
        "node_id": opts.caller_id,
        "node_name": safe_node,
        "channel": opts.channel,
        "grant_type": grant_type,
        "scope": scope,
        "target": opts.target,
        "action": opts.action,
        "mode": mode,
        "cmd_sha256": cmd_sha256,
        "reason": opts.reason.unwrap_or(""),
        "ttl_sec": opts.ttl_sec.clamp(60, 3600),
        "notify": "both",
        "code_challenge": challenge,
    });
    let req_payload =
        serde_json::to_vec(&req_body).map_err(|e| format!("encode admin grant request: {e}"))?;
    let req_resp = client
        .post(format!("{hub}/api/grants/request"))
        .header("Content-Type", "application/json")
        .body(req_payload)
        .send()
        .await
        .map_err(|e| format!("POST {hub}/api/grants/request failed: {e}"))?;
    let status_code = req_resp.status();
    let req_bytes = req_resp
        .bytes()
        .await
        .map_err(|e| format!("read grant response: {e}"))?;
    let req_json: serde_json::Value = serde_json::from_slice(&req_bytes).unwrap_or_default();
    if !status_code.is_success() {
        let msg = req_json
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("admin grant request rejected");
        return Err(format!("admin grant rejected ({status_code}): {msg}"));
    }
    let grant_id = req_json
        .get("grant_id")
        .and_then(|v| v.as_str())
        .ok_or("grant response missing grant_id")?
        .to_string();

    eprintln!(
        "dialtone admin lease: approval request sent via {hub} (Dialtone iOS + email, grant_id={grant_id}, target={}, action={}, mode={mode}). Waiting for 1-tap confirmation...",
        opts.target, opts.action
    );

    let deadline = Instant::now() + Duration::from_secs(opts.timeout_sec.clamp(10, 10800));
    loop {
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for admin lease approval ({grant_id})"
            ));
        }
        let poll_payload = serde_json::to_vec(&serde_json::json!({
            "grant_id": grant_id,
            "code_verifier": verifier,
        }))
        .map_err(|e| format!("encode poll request: {e}"))?;
        let poll_resp = client
            .post(format!("{hub}/api/grants/poll"))
            .header("Content-Type", "application/json")
            .body(poll_payload)
            .send()
            .await
            .map_err(|e| format!("POST {hub}/api/grants/poll failed: {e}"))?;
        let poll_status = poll_resp.status();
        let poll_bytes = poll_resp
            .bytes()
            .await
            .map_err(|e| format!("read poll response: {e}"))?;
        let poll_json: serde_json::Value = serde_json::from_slice(&poll_bytes).unwrap_or_default();
        if !poll_status.is_success() {
            let msg = poll_json
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("poll failed");
            return Err(format!("admin grant poll error ({poll_status}): {msg}"));
        }
        match poll_json
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("pending")
        {
            "pending" => {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            "denied" => return Err(format!("admin grant '{grant_id}' was denied")),
            "revoked" => return Err(format!("admin grant '{grant_id}' was revoked")),
            "approved" => {
                let raw = poll_json
                    .get("admin_lease")
                    .cloned()
                    .ok_or("approved response missing admin_lease (is LEASE_SIGNING_KEY configured on dialtone.earth?)")?;
                let lease: crate::admin_lease::AdminLease =
                    serde_json::from_value(raw).map_err(|e| format!("parse admin_lease: {e}"))?;
                return Ok(lease);
            }
            other => return Err(format!("unexpected admin grant status '{other}'")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    #[test]
    fn authbox1_seal_open_roundtrip_and_tamper_detection() {
        let (priv_key, pub_bytes, auth_pub) = generate_ephemeral_x25519().unwrap();
        let secret_json = br#"{"access_token":"ya29.ephemeral-1h","expires_in":1800}"#;
        let sealed = seal_authbox1(&auth_pub, secret_json).unwrap();
        assert!(sealed.starts_with(AUTHBOX_MAGIC));

        // Tampered ciphertext fails closed.
        let (priv2, pub2, auth_pub2) = generate_ephemeral_x25519().unwrap();
        let mut tampered = seal_authbox1(&auth_pub2, secret_json).unwrap();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xff;
        assert!(open_authbox1(priv2, &pub2, &tampered).is_err());

        // Valid ciphertext decrypts cleanly.
        let opened = open_authbox1(priv_key, &pub_bytes, &sealed).unwrap();
        assert_eq!(opened, secret_json);
    }

    #[test]
    fn ed25519_grant_lease_offline_verification_checks_sig_pubkey_and_expiry() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let pub_str = format!("ed25519:{}", hex::encode(kp.public_key().as_ref()));

        let mut lease = SignedGrantLease {
            schema: GRANT_LEASE_SCHEMA.to_string(),
            grant_id: "gr_0123456789abcdef".to_string(),
            node_id: "a".repeat(64),
            node_name: "cloud-agent".to_string(),
            channel: "metal".to_string(),
            grant_type: "gcp_token".to_string(),
            scope: "gcp:974113796451:youtube-publish".to_string(),
            issued_at_unix: 1_800_000_000,
            expires_at_unix: 1_800_001_800,
            approver: "timcash@gmail.com".to_string(),
            approver_pubkey: pub_str.clone(),
            signature: String::new(),
        };
        let msg = canonical_grant_lease_message(&lease);
        lease.signature = hex::encode(kp.sign(msg.as_bytes()).as_ref());

        // Valid within TTL
        verify_grant_lease(&lease, Some(&pub_str), 1_800_000_500).unwrap();
        // Expired fails closed
        assert!(verify_grant_lease(&lease, Some(&pub_str), 1_800_001_800).is_err());
        // Wrong pinned pubkey fails closed
        assert!(verify_grant_lease(
            &lease,
            Some(&format!("ed25519:{}", "0".repeat(64))),
            1_800_000_500
        )
        .is_err());
        // Tampered scope fails closed
        let mut tampered = lease.clone();
        tampered.scope = "gcp:admin".to_string();
        assert!(verify_grant_lease(&tampered, Some(&pub_str), 1_800_000_500).is_err());
    }
}
