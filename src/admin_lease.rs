//! Ed25519-signed 1-click email admin leases (`dialtone.admin.lease.v1`).
//!
//! Issued by `dialtone.earth` (`/api/grants/request` + 1-tap `/auth/grant`) when the human
//! approver confirms a single-command (`mode = "once"`, bound to `sha256(command)` + one-time
//! nonce) or time-limited window (`mode = "window"`) for `exec` + `shell` on a target node.
//!
//! Verified 100% offline by the target Dialtone daemon using the pinned Ed25519
//! approver public key (`~/.dialtone/admin-approver.pub` or `DIALTONE_ADMIN_APPROVER_PUBKEY`).

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const ADMIN_LEASE_SCHEMA: &str = "dialtone.admin.lease.v1";

/// Default pinned approver public key (live `dialtone.earth` `/api/grants/pubkey`;
/// overridden via `~/.dialtone/admin-approver.pub` or `DIALTONE_ADMIN_APPROVER_PUBKEY`).
pub const DEFAULT_APPROVER_PUBKEY_HEX: &str =
    "a51f155659510af99e7dea5baeed37c107c2517f6b1c55e1b5a17419e0420cae";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminLease {
    pub schema: String,
    pub nonce: String,
    pub caller_id: String,
    pub target: String,
    pub action: String, // "exec" | "shell" | "any"
    pub mode: String,   // "once" | "window"
    #[serde(default)]
    pub cmd_sha256: String,
    pub issued_at_unix: u64,
    pub expires_at_unix: u64,
    pub signature: String, // base64url nopad 64-byte Ed25519 sig
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approver_pubkey: Option<String>,
}

impl AdminLease {
    /// Deterministic canonical payload signed by Ed25519 across the approver service, Go `auth`, and Rust `dialtone`.
    pub fn canonical_string(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}|{}|{}|{}",
            self.schema,
            self.nonce,
            self.caller_id,
            self.target,
            self.action,
            self.mode,
            self.cmd_sha256,
            self.issued_at_unix,
            self.expires_at_unix,
        )
    }
}

pub fn command_sha256_hex(command: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(command.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn parse_approver_pubkey(raw: &str) -> Result<iroh::PublicKey, String> {
    let trimmed = raw.trim().trim_start_matches("ed25519:").trim();
    let bytes = hex::decode(trimmed).map_err(|e| format!("invalid approver pubkey hex: {e}"))?;
    let arr: [u8; 32] = bytes
        .try_into()
        .map_err(|_| "approver pubkey must be 32 bytes".to_string())?;
    iroh::PublicKey::from_bytes(&arr).map_err(|e| format!("invalid Ed25519 approver pubkey: {e}"))
}

pub fn load_approver_pubkey(state_dir: Option<&Path>) -> Result<iroh::PublicKey, String> {
    if let Ok(env_val) = std::env::var("DIALTONE_ADMIN_APPROVER_PUBKEY") {
        if !env_val.trim().is_empty() {
            return parse_approver_pubkey(&env_val);
        }
    }
    if let Some(dir) = state_dir {
        let p = dir.join("admin-approver.pub");
        if let Ok(raw) = std::fs::read_to_string(&p) {
            if !raw.trim().is_empty() {
                return parse_approver_pubkey(&raw);
            }
        }
    }
    parse_approver_pubkey(DEFAULT_APPROVER_PUBKEY_HEX)
}

/// Verifies Ed25519 admin leases fail-closed and tracks consumed one-shot nonces.
#[derive(Clone, Debug)]
pub struct AdminLeaseVerifier {
    approver_pubkey: iroh::PublicKey,
    used_nonces: Arc<Mutex<HashSet<String>>>,
}

impl AdminLeaseVerifier {
    pub fn new(approver_pubkey: iroh::PublicKey) -> Self {
        Self {
            approver_pubkey,
            used_nonces: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub fn from_state_dir(state_dir: Option<&Path>) -> Self {
        let key = load_approver_pubkey(state_dir).unwrap_or_else(|_| {
            parse_approver_pubkey(DEFAULT_APPROVER_PUBKEY_HEX).expect("valid default pubkey")
        });
        Self::new(key)
    }

    /// Verify Ed25519 signature, caller, target, action, expiry, and (for once) command hash + single-use nonce.
    pub fn verify_and_consume(
        &self,
        lease: &AdminLease,
        expected_caller_id: &str,
        expected_target: &str,
        expected_action: &str,
        command: &str,
        now_unix: u64,
    ) -> Result<(), String> {
        if lease.schema != ADMIN_LEASE_SCHEMA {
            return Err(format!(
                "unsupported admin lease schema '{}' (expected '{ADMIN_LEASE_SCHEMA}')",
                lease.schema
            ));
        }
        if lease.nonce.trim().is_empty() {
            return Err("admin lease missing nonce".to_string());
        }
        if now_unix >= lease.expires_at_unix {
            return Err("admin lease expired — request a fresh email approval".to_string());
        }
        if lease.issued_at_unix > now_unix.saturating_add(60) {
            return Err("admin lease issued_at is in the future".to_string());
        }
        if !expected_target.is_empty()
            && lease.target != "*"
            && !lease.target.eq_ignore_ascii_case(expected_target)
        {
            return Err(format!(
                "admin lease target '{}' does not match this node '{}'",
                lease.target, expected_target
            ));
        }
        if !expected_caller_id.is_empty()
            && lease.caller_id != "*"
            && !lease.caller_id.eq_ignore_ascii_case(expected_caller_id)
        {
            return Err(format!(
                "admin lease caller '{}' does not match peer '{}'",
                lease.caller_id, expected_caller_id
            ));
        }
        if !expected_action.is_empty() && lease.action != "any" && lease.action != expected_action {
            return Err(format!(
                "admin lease action '{}' does not permit '{}'",
                lease.action, expected_action
            ));
        }
        match lease.mode.as_str() {
            "once" => {
                if command.is_empty() || lease.cmd_sha256 != command_sha256_hex(command) {
                    return Err("one-shot admin lease command hash mismatch".to_string());
                }
            }
            "window" => {}
            other => return Err(format!("unsupported admin lease mode '{other}'")),
        }

        let sig_vec = URL_SAFE_NO_PAD
            .decode(lease.signature.trim())
            .map_err(|e| format!("invalid admin lease signature base64url: {e}"))?;
        let sig_bytes: [u8; 64] = sig_vec
            .try_into()
            .map_err(|_| "admin lease signature must be 64 bytes".to_string())?;
        let canonical = lease.canonical_string();
        self.approver_pubkey
            .verify(
                canonical.as_bytes(),
                &iroh::Signature::from_bytes(&sig_bytes),
            )
            .map_err(|_| "admin lease Ed25519 signature verification failed".to_string())?;

        if lease.mode == "once" {
            let mut guard = self
                .used_nonces
                .lock()
                .map_err(|_| "admin lease nonce lock poisoned".to_string())?;
            if !guard.insert(lease.nonce.clone()) {
                return Err("one-shot admin lease has already been used".to_string());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    fn sign_lease(key: &SecretKey, mut lease: AdminLease) -> AdminLease {
        let sig = key.sign(lease.canonical_string().as_bytes());
        lease.signature = URL_SAFE_NO_PAD.encode(sig.to_bytes());
        lease
    }

    #[test]
    fn once_lease_verifies_and_blocks_replay_and_tampering() {
        let sk = SecretKey::generate();
        let verifier = AdminLeaseVerifier::new(sk.public());
        let now = 1_796_000_000u64;
        let cmd = "sudo systemctl restart dialtone-earth-cloud";
        let lease = sign_lease(
            &sk,
            AdminLease {
                schema: ADMIN_LEASE_SCHEMA.to_string(),
                nonce: "nonce-1".to_string(),
                caller_id: "peer-abc".to_string(),
                target: "vm-us".to_string(),
                action: "exec".to_string(),
                mode: "once".to_string(),
                cmd_sha256: command_sha256_hex(cmd),
                issued_at_unix: now,
                expires_at_unix: now + 180,
                signature: String::new(),
                approver_pubkey: None,
            },
        );

        // Tampered command rejected (without consuming nonce).
        assert!(verifier
            .verify_and_consume(&lease, "peer-abc", "vm-us", "exec", "rm -rf /", now)
            .is_err());
        // Wrong peer rejected.
        assert!(verifier
            .verify_and_consume(&lease, "peer-evil", "vm-us", "exec", cmd, now)
            .is_err());
        // First valid run succeeds.
        assert!(verifier
            .verify_and_consume(&lease, "peer-abc", "vm-us", "exec", cmd, now)
            .is_ok());
        // Replay on 2nd run is rejected!
        assert!(verifier
            .verify_and_consume(&lease, "peer-abc", "vm-us", "exec", cmd, now)
            .is_err());
    }

    #[test]
    fn window_lease_allows_multiple_exec_and_shell_until_expiry() {
        let sk = SecretKey::generate();
        let verifier = AdminLeaseVerifier::new(sk.public());
        let now = 1_796_000_000u64;
        let lease = sign_lease(
            &sk,
            AdminLease {
                schema: ADMIN_LEASE_SCHEMA.to_string(),
                nonce: "nonce-win".to_string(),
                caller_id: "peer-abc".to_string(),
                target: "node-alpha".to_string(),
                action: "any".to_string(),
                mode: "window".to_string(),
                cmd_sha256: String::new(),
                issued_at_unix: now,
                expires_at_unix: now + 900,
                signature: String::new(),
                approver_pubkey: None,
            },
        );
        assert!(verifier
            .verify_and_consume(&lease, "peer-abc", "node-alpha", "exec", "whoami", now + 10)
            .is_ok());
        assert!(verifier
            .verify_and_consume(&lease, "peer-abc", "node-alpha", "shell", "", now + 20)
            .is_ok());
        assert!(verifier
            .verify_and_consume(
                &lease,
                "peer-abc",
                "node-alpha",
                "exec",
                "whoami",
                now + 901
            )
            .is_err());
    }
}
