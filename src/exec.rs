//! Exec: run a bash or PowerShell command on this node or an admitted mesh peer over QUIC
//! (ALPN `dialtone/exec/1`).
//!
//! One request per bidirectional stream. The allowlist hook (`AllowlistHook` in `node.rs`)
//! admits only allowlisted peers (or channel members on an open channel), and the QUIC
//! handshake cryptographically authenticates the remote NodeId.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{Endpoint, EndpointId};
use serde::{Deserialize, Serialize};

pub const ALPN: &[u8] = b"dialtone/exec/1";
pub const STREAM_ALPN: &[u8] = b"dialtone/exec-stream/1";
const MAX_REQUEST_BYTES: usize = 64 << 10;
const MAX_RESPONSE_BYTES: usize = 4 << 20;
const MAX_STREAM_CAPTURE_BYTES: usize = 1 << 20;

/// Incremental NDJSON event emitted by `dialtone/exec-stream/1` and `POST /api/exec/stream`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExecStreamEvent {
    Stdout {
        data: String,
    },
    Stderr {
        data: String,
    },
    Exit {
        node: String,
        os: String,
        shell: String,
        exit_code: i32,
        timed_out: bool,
        elapsed_ms: u64,
    },
    Error {
        error: String,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Shell {
    #[default]
    Auto,
    Bash,
    Powershell,
}

impl Shell {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Shell::Auto),
            "bash" | "sh" => Ok(Shell::Bash),
            "powershell" | "pwsh" | "ps" => Ok(Shell::Powershell),
            other => Err(format!(
                "unsupported shell '{other}' (expected auto, bash, or powershell)"
            )),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Shell::Auto => "auto",
            Shell::Bash => "bash",
            Shell::Powershell => "powershell",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecRequest {
    #[serde(default)]
    pub shell: Shell,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub admin: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_lease: Option<crate::admin_lease::AdminLease>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResponse {
    pub node: String,
    pub os: String,
    pub shell: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub elapsed_ms: u64,
}

fn resolve_timeout(timeout_secs: Option<u64>) -> Option<Duration> {
    timeout_secs
        .filter(|&secs| secs > 0)
        .map(Duration::from_secs)
}

/// Source of Machine and User PATH strings from the Windows registry.
/// Injectable so tests can verify PATH refresh logic without touching the real registry.
pub trait WindowsPathSource {
    fn machine_path(&self) -> Option<String>;
    fn user_path(&self) -> Option<String>;
}

fn normalize_windows_path_entry(entry: &str) -> String {
    let mut s = entry.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        s = s[1..s.len() - 1].trim();
    }
    if s.is_empty() {
        return String::new();
    }
    let mut normalized = s.replace('/', "\\");
    let is_unc = normalized.starts_with("\\\\");
    while normalized.contains("\\\\") {
        normalized = normalized.replace("\\\\", "\\");
    }
    if is_unc {
        normalized.insert(0, '\\');
    }
    while normalized.len() > 1 && normalized.ends_with('\\') {
        let bytes = normalized.as_bytes();
        if bytes.len() == 3 && bytes[1] == b':' {
            break;
        }
        normalized.pop();
    }
    normalized.to_ascii_lowercase()
}

/// Merge the daemon's PATH with Machine and User registry PATH values on Windows.
/// Keeps daemon entries first, preserves order, drops empty entries, and deduplicates
/// case-insensitively with normalized separators and trailing backslashes.
pub fn merge_windows_paths(
    daemon_path: &str,
    machine_path: Option<&str>,
    user_path: Option<&str>,
) -> String {
    let mut seen = HashSet::new();
    let mut merged = Vec::new();
    for raw in [Some(daemon_path), machine_path, user_path]
        .into_iter()
        .flatten()
    {
        for part in raw.split(';') {
            let trimmed = part.trim();
            if trimmed.is_empty() || trimmed == "\"\"" {
                continue;
            }
            let key = normalize_windows_path_entry(trimmed);
            if key.is_empty() || !seen.insert(key) {
                continue;
            }
            merged.push(trimmed);
        }
    }
    merged.join(";")
}

/// Build the refreshed child PATH on Windows by merging daemon PATH with registry PATH values.
pub fn build_refreshed_windows_path(daemon_path: &str, source: &dyn WindowsPathSource) -> String {
    let machine = source.machine_path();
    let user = source.user_path();
    merge_windows_paths(daemon_path, machine.as_deref(), user.as_deref())
}

#[cfg(windows)]
mod win_path {
    use super::{build_refreshed_windows_path, WindowsPathSource};
    use std::ptr;
    use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
        KEY_READ, REG_EXPAND_SZ, REG_SZ,
    };

    const MACHINE_ENV_SUBKEY: &str =
        "SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment";
    const USER_ENV_SUBKEY: &str = "Environment";
    const PATH_VALUE_NAME: &str = "Path";

    struct RegKeyGuard(HKEY);

    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: self.0 is a valid HKEY opened by RegOpenKeyExW.
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn expand_environment_strings(raw: &str) -> String {
        let wide = to_wide_null(raw);
        // SAFETY: Query required output length with null destination pointer.
        let needed = unsafe { ExpandEnvironmentStringsW(wide.as_ptr(), ptr::null_mut(), 0) };
        if needed == 0 {
            return raw.to_string();
        }
        let mut buf = vec![0u16; needed as usize];
        // SAFETY: buf has room for `needed` UTF-16 code units.
        let written = unsafe { ExpandEnvironmentStringsW(wide.as_ptr(), buf.as_mut_ptr(), needed) };
        if written == 0 || written > needed {
            return raw.to_string();
        }
        let len = (written as usize).saturating_sub(1);
        while buf.len() > len {
            buf.pop();
        }
        while buf.last() == Some(&0) {
            buf.pop();
        }
        String::from_utf16_lossy(&buf)
    }

    fn read_registry_path(root: HKEY, subkey: &str, value_name: &str) -> Option<String> {
        let subkey_w = to_wide_null(subkey);
        let value_w = to_wide_null(value_name);
        let mut hkey: HKEY = ptr::null_mut();
        // SAFETY: Valid pointers and output handle slot for Win32 RegOpenKeyExW.
        let open_rc = unsafe { RegOpenKeyExW(root, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) };
        if open_rc != 0 || hkey.is_null() {
            return None;
        }
        let _guard = RegKeyGuard(hkey);

        let mut val_type: u32 = 0;
        let mut byte_len: u32 = 0;
        // SAFETY: Probe value type and byte length with null data buffer.
        let probe_rc = unsafe {
            RegQueryValueExW(
                hkey,
                value_w.as_ptr(),
                ptr::null(),
                &mut val_type,
                ptr::null_mut(),
                &mut byte_len,
            )
        };
        if probe_rc != 0 || byte_len == 0 {
            return None;
        }
        if val_type != REG_SZ && val_type != REG_EXPAND_SZ {
            return None;
        }

        let u16_len = (byte_len as usize).div_ceil(2);
        let mut buf = vec![0u16; u16_len];
        let mut actual_len = (buf.len() * 2) as u32;
        // SAFETY: buf holds `actual_len` writable bytes for RegQueryValueExW.
        let read_rc = unsafe {
            RegQueryValueExW(
                hkey,
                value_w.as_ptr(),
                ptr::null(),
                &mut val_type,
                buf.as_mut_ptr().cast::<u8>(),
                &mut actual_len,
            )
        };
        if read_rc != 0 {
            return None;
        }
        let read_u16 = (actual_len as usize / 2).min(buf.len());
        buf.truncate(read_u16);
        while buf.last() == Some(&0) {
            buf.pop();
        }
        let value = String::from_utf16_lossy(&buf);
        if val_type == REG_EXPAND_SZ {
            Some(expand_environment_strings(&value))
        } else {
            Some(value)
        }
    }

    struct LiveWindowsRegistryPathSource;

    impl WindowsPathSource for LiveWindowsRegistryPathSource {
        fn machine_path(&self) -> Option<String> {
            read_registry_path(HKEY_LOCAL_MACHINE, MACHINE_ENV_SUBKEY, PATH_VALUE_NAME)
        }

        fn user_path(&self) -> Option<String> {
            read_registry_path(HKEY_CURRENT_USER, USER_ENV_SUBKEY, PATH_VALUE_NAME)
        }
    }

    pub fn refreshed_exec_path() -> Option<String> {
        let daemon_path = std::env::var("PATH").unwrap_or_default();
        let merged = build_refreshed_windows_path(&daemon_path, &LiveWindowsRegistryPathSource);
        if merged.is_empty() {
            None
        } else {
            Some(merged)
        }
    }
}

fn resolve_shell(
    shell: Shell,
    path_override: Option<&str>,
) -> Result<(&'static str, String, Vec<&'static str>), String> {
    let effective = match shell {
        Shell::Auto => {
            if cfg!(windows) {
                Shell::Powershell
            } else {
                Shell::Bash
            }
        }
        other => other,
    };
    match effective {
        Shell::Powershell => {
            let exe = find_executable(&["pwsh", "powershell", "powershell.exe"], path_override)
                .ok_or_else(|| {
                    "PowerShell executable (pwsh or powershell) not found on PATH".to_string()
                })?;
            Ok((
                "powershell",
                exe,
                vec!["-NoProfile", "-NonInteractive", "-Command"],
            ))
        }
        Shell::Bash => {
            let candidates: &[&str] = if cfg!(windows) {
                &[
                    "bash",
                    "C:\\Program Files\\Git\\bin\\bash.exe",
                    "C:\\Program Files\\Git\\usr\\bin\\bash.exe",
                ]
            } else {
                &[
                    "bash",
                    "/bin/bash",
                    "/usr/bin/bash",
                    "sh",
                    "/bin/sh",
                    "/system/bin/sh",
                ]
            };
            let exe = find_executable(candidates, path_override)
                .ok_or_else(|| "bash executable not found on this host".to_string())?;
            Ok(("bash", exe, vec!["-c"]))
        }
        Shell::Auto => unreachable!(),
    }
}

fn find_executable(candidates: &[&str], path_override: Option<&str>) -> Option<String> {
    for candidate in candidates {
        let p = Path::new(candidate);
        if p.is_absolute() {
            if p.is_file() {
                return Some(candidate.to_string());
            }
            continue;
        }
        if let Some(found) = look_path(candidate, path_override) {
            return Some(found);
        }
    }
    None
}

fn look_path(name: &str, path_override: Option<&str>) -> Option<String> {
    let path_var: OsString = match path_override {
        Some(raw) => OsString::from(raw),
        None => std::env::var_os("PATH")?,
    };
    let exts: Vec<String> = if cfg!(windows) {
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        let mut list = vec![String::new()];
        list.extend(
            pathext
                .split(';')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_ascii_lowercase()),
        );
        list
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&path_var) {
        for ext in &exts {
            let candidate = if ext.is_empty() || name.to_ascii_lowercase().ends_with(ext) {
                dir.join(name)
            } else {
                dir.join(format!("{name}{ext}"))
            };
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().to_string());
            }
        }
    }
    None
}

fn read_bounded_sync<R: Read>(mut reader: R, limit: usize) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let remaining = limit.saturating_sub(buf.len());
                if remaining > 0 {
                    buf.extend_from_slice(&chunk[..n.min(remaining)]);
                }
                if n > remaining {
                    truncated = true;
                }
            }
        }
    }
    let mut text = String::from_utf8_lossy(&buf).to_string();
    if truncated {
        text.push_str("\n[output truncated]");
    }
    text
}

fn spawn_exec_command(req: &ExecRequest) -> Result<(&'static str, std::process::Child), String> {
    if req.command.trim().is_empty() {
        return Err("command must not be empty".to_string());
    }
    if req.command.len() > MAX_REQUEST_BYTES {
        return Err("command exceeds maximum allowed size".to_string());
    }
    if let Some(cwd) = &req.cwd {
        let p = Path::new(cwd);
        if !p.is_dir() {
            return Err(format!("working directory does not exist: {cwd}"));
        }
    }

    #[cfg(windows)]
    let refreshed_path = win_path::refreshed_exec_path();
    #[cfg(not(windows))]
    let refreshed_path: Option<String> = None;

    let (shell_label, exe, prefix_args) = resolve_shell(req.shell, refreshed_path.as_deref())?;

    let mut cmd = Command::new(&exe);
    cmd.args(&prefix_args)
        .arg(&req.command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(ref path) = refreshed_path {
        cmd.env("PATH", path);
    }
    if req.admin {
        if let Some(ref lease) = req.admin_lease {
            cmd.env("DIALTONE_ADMIN_GRANTED", "1")
                .env("DIALTONE_ADMIN_MODE", &lease.mode)
                .env("DIALTONE_ADMIN_EXPIRES", lease.expires_at_unix.to_string());
        }
    } else {
        cmd.env_remove("DIALTONE_ADMIN_GRANTED")
            .env_remove("DIALTONE_ADMIN_MODE")
            .env_remove("DIALTONE_ADMIN_EXPIRES");
    }
    crate::harden_child_stdio(&mut cmd);
    crate::apply_no_window(&mut cmd);
    if let Some(cwd) = &req.cwd {
        cmd.current_dir(cwd);
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("spawn {shell_label} ({exe}): {e}"))?;
    Ok((shell_label, child))
}

/// Run a bash or PowerShell command on this host with optional timeout and output capture.
pub fn run_local_sync(node_name: &str, req: &ExecRequest) -> Result<ExecResponse, String> {
    let timeout = resolve_timeout(req.timeout_secs);
    let started = Instant::now();
    let (shell_label, mut child) = spawn_exec_command(req)?;
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| "failed to capture child stdout".to_string())?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| "failed to capture child stderr".to_string())?;

    let out_thread =
        thread::spawn(move || read_bounded_sync(stdout_pipe, MAX_STREAM_CAPTURE_BYTES));
    let err_thread =
        thread::spawn(move || read_bounded_sync(stderr_pipe, MAX_STREAM_CAPTURE_BYTES));

    let (exit_code, timed_out) = loop {
        match child.try_wait() {
            Ok(Some(status)) => break (status.code().unwrap_or(-1), false),
            Ok(None) => {
                if let Some(limit) = timeout {
                    if started.elapsed() >= limit {
                        let _ = child.kill();
                        let _ = child.wait();
                        break (-1, true);
                    }
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("wait for {shell_label}: {e}"));
            }
        }
    };

    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();

    Ok(ExecResponse {
        node: node_name.to_string(),
        os: crate::mesh::default_os(),
        shell: shell_label.to_string(),
        exit_code,
        stdout,
        stderr,
        timed_out,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// Async wrapper that keeps process execution off tokio runtime threads.
pub async fn run_local(node_name: &str, req: &ExecRequest) -> Result<ExecResponse, String> {
    let node = node_name.to_string();
    let req = req.clone();
    tokio::task::spawn_blocking(move || run_local_sync(&node, &req))
        .await
        .map_err(|e| format!("exec task failed: {e}"))?
}

/// Answers `dialtone/exec/1` QUIC requests from admitted mesh peers.
#[derive(Clone, Debug)]
pub struct ExecHandler {
    node: String,
    verifier: crate::admin_lease::AdminLeaseVerifier,
    policy: Option<crate::channel_manifest::ChannelPolicyGuard>,
    require_exec_approval: bool,
}

impl ExecHandler {
    pub fn new(node: impl Into<String>) -> Self {
        Self {
            node: node.into(),
            verifier: crate::admin_lease::AdminLeaseVerifier::from_state_dir(None),
            policy: None,
            require_exec_approval: false,
        }
    }

    pub fn with_policy(mut self, policy: crate::channel_manifest::ChannelPolicyGuard) -> Self {
        self.policy = Some(policy);
        self
    }

    pub fn with_require_exec_approval(mut self, require: bool) -> Self {
        self.require_exec_approval = require;
        self
    }

    pub fn with_verifier(
        node: impl Into<String>,
        verifier: crate::admin_lease::AdminLeaseVerifier,
    ) -> Self {
        Self {
            node: node.into(),
            verifier,
            policy: None,
            require_exec_approval: false,
        }
    }

    async fn handle(&self, raw: &[u8], remote_id: &str) -> Vec<u8> {
        if let Some(ref guard) = self.policy {
            if let Err(error) = guard.check_peer_exec_allowed(remote_id) {
                return serde_json::to_vec(&serde_json::json!({ "error": error }))
                    .unwrap_or_default();
            }
        }
        let req: ExecRequest = match serde_json::from_slice(raw) {
            Ok(req) => req,
            Err(e) => {
                return serde_json::to_vec(&serde_json::json!({
                    "error": format!("invalid exec request: {e}")
                }))
                .unwrap_or_default();
            }
        };
        if req.admin || self.require_exec_approval {
            let Some(ref lease) = req.admin_lease else {
                let msg = if self.require_exec_approval && !req.admin {
                    format!(
                        "exec approval required on '{}': this node only allows outgoing commands unless approved via Email or Dialtone iOS app (re-run with --admin)",
                        self.node
                    )
                } else {
                    "admin exec requires an Ed25519-signed email/iOS approval lease (--admin)"
                        .to_string()
                };
                return serde_json::to_vec(&serde_json::json!({ "error": msg }))
                    .unwrap_or_default();
            };
            if let Err(err) = self.verifier.verify_and_consume(
                lease,
                remote_id,
                &self.node,
                "exec",
                &req.command,
                crate::now_unix(),
            ) {
                return serde_json::to_vec(&serde_json::json!({
                    "error": format!("admin approval rejected: {err}")
                }))
                .unwrap_or_default();
            }
        }
        match run_local(&self.node, &req).await {
            Ok(resp) => serde_json::to_vec(&resp).unwrap_or_default(),
            Err(err) => {
                serde_json::to_vec(&serde_json::json!({ "error": err })).unwrap_or_default()
            }
        }
    }
}

impl ProtocolHandler for ExecHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let remote_id = connection.remote_id().to_string();
        while let Ok((mut send, mut recv)) = connection.accept_bi().await {
            let raw = recv
                .read_to_end(MAX_REQUEST_BYTES)
                .await
                .map_err(AcceptError::from_err)?;
            let body = self.handle(&raw, &remote_id).await;
            send.write_all(&body).await.map_err(AcceptError::from_err)?;
            send.finish().map_err(AcceptError::from_err)?;
        }
        Ok(())
    }
}

fn emit_stream_chunk<R: Read>(
    mut reader: R,
    is_stderr: bool,
    tx: tokio::sync::mpsc::UnboundedSender<ExecStreamEvent>,
) {
    let mut chunk = [0u8; 4096];
    let mut pending: Vec<u8> = Vec::new();
    let send_text = |text: String| {
        if text.is_empty() {
            return;
        }
        let ev = if is_stderr {
            ExecStreamEvent::Stderr { data: text }
        } else {
            ExecStreamEvent::Stdout { data: text }
        };
        let _ = tx.send(ev);
    };

    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                pending.extend_from_slice(&chunk[..n]);
                loop {
                    match std::str::from_utf8(&pending) {
                        Ok(valid) => {
                            let text = valid.to_string();
                            pending.clear();
                            send_text(text);
                            break;
                        }
                        Err(e) => {
                            let valid_up_to = e.valid_up_to();
                            if valid_up_to > 0 {
                                let text =
                                    String::from_utf8_lossy(&pending[..valid_up_to]).into_owned();
                                send_text(text);
                                pending.drain(..valid_up_to);
                            }
                            if let Some(err_len) = e.error_len() {
                                let text =
                                    String::from_utf8_lossy(&pending[..err_len]).into_owned();
                                send_text(text);
                                pending.drain(..err_len);
                            } else {
                                // Incomplete trailing multi-byte UTF-8 sequence: wait for next read.
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    if !pending.is_empty() {
        send_text(String::from_utf8_lossy(&pending).into_owned());
    }
}

/// Run a bash or PowerShell command on this host, streaming stdout/stderr chunks immediately
/// to `tx` before the process exits.
pub fn run_local_streaming(
    node_name: &str,
    req: &ExecRequest,
    tx: tokio::sync::mpsc::UnboundedSender<ExecStreamEvent>,
) {
    let timeout = resolve_timeout(req.timeout_secs);
    let started = Instant::now();
    let (shell_label, mut child) = match spawn_exec_command(req) {
        Ok(v) => v,
        Err(error) => {
            let _ = tx.send(ExecStreamEvent::Error { error });
            return;
        }
    };
    let Some(stdout_pipe) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        let _ = tx.send(ExecStreamEvent::Error {
            error: "failed to capture child stdout".to_string(),
        });
        return;
    };
    let Some(stderr_pipe) = child.stderr.take() else {
        let _ = child.kill();
        let _ = child.wait();
        let _ = tx.send(ExecStreamEvent::Error {
            error: "failed to capture child stderr".to_string(),
        });
        return;
    };

    let tx_out = tx.clone();
    let out_thread = thread::spawn(move || emit_stream_chunk(stdout_pipe, false, tx_out));
    let tx_err = tx.clone();
    let err_thread = thread::spawn(move || emit_stream_chunk(stderr_pipe, true, tx_err));

    let (exit_code, timed_out) = loop {
        match child.try_wait() {
            Ok(Some(status)) => break (status.code().unwrap_or(-1), false),
            Ok(None) => {
                if let Some(limit) = timeout {
                    if started.elapsed() >= limit {
                        let _ = child.kill();
                        let _ = child.wait();
                        break (-1, true);
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_thread.join();
                let _ = err_thread.join();
                let _ = tx.send(ExecStreamEvent::Error {
                    error: format!("wait for {shell_label}: {e}"),
                });
                return;
            }
        }
    };

    let _ = out_thread.join();
    let _ = err_thread.join();

    let _ = tx.send(ExecStreamEvent::Exit {
        node: node_name.to_string(),
        os: crate::mesh::default_os(),
        shell: shell_label.to_string(),
        exit_code,
        timed_out,
        elapsed_ms: started.elapsed().as_millis() as u64,
    });
}

/// Answers `dialtone/exec-stream/1` QUIC requests, streaming NDJSON `ExecStreamEvent` lines
/// as soon as bytes arrive from the child process.
#[derive(Clone, Debug)]
pub struct ExecStreamHandler {
    node: String,
    verifier: crate::admin_lease::AdminLeaseVerifier,
    policy: Option<crate::channel_manifest::ChannelPolicyGuard>,
    require_exec_approval: bool,
}

impl ExecStreamHandler {
    pub fn new(node: impl Into<String>) -> Self {
        Self {
            node: node.into(),
            verifier: crate::admin_lease::AdminLeaseVerifier::from_state_dir(None),
            policy: None,
            require_exec_approval: false,
        }
    }

    pub fn with_policy(mut self, policy: crate::channel_manifest::ChannelPolicyGuard) -> Self {
        self.policy = Some(policy);
        self
    }

    pub fn with_require_exec_approval(mut self, require: bool) -> Self {
        self.require_exec_approval = require;
        self
    }

    pub fn with_verifier(
        node: impl Into<String>,
        verifier: crate::admin_lease::AdminLeaseVerifier,
    ) -> Self {
        Self {
            node: node.into(),
            verifier,
            policy: None,
            require_exec_approval: false,
        }
    }
}

impl ProtocolHandler for ExecStreamHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let remote_id = connection.remote_id().to_string();
        while let Ok((mut send, mut recv)) = connection.accept_bi().await {
            let raw = recv
                .read_to_end(MAX_REQUEST_BYTES)
                .await
                .map_err(AcceptError::from_err)?;
            if let Some(ref guard) = self.policy {
                if let Err(error) = guard.check_peer_exec_allowed(&remote_id) {
                    let ev = ExecStreamEvent::Error { error };
                    if let Ok(mut line) = serde_json::to_vec(&ev) {
                        line.push(b'\n');
                        let _ = send.write_all(&line).await;
                    }
                    let _ = send.finish();
                    continue;
                }
            }
            let req: ExecRequest = match serde_json::from_slice(&raw) {
                Ok(req) => req,
                Err(e) => {
                    let ev = ExecStreamEvent::Error {
                        error: format!("invalid exec request: {e}"),
                    };
                    if let Ok(mut line) = serde_json::to_vec(&ev) {
                        line.push(b'\n');
                        let _ = send.write_all(&line).await;
                    }
                    let _ = send.finish();
                    continue;
                }
            };
            if req.admin || self.require_exec_approval {
                let err_msg = match req.admin_lease {
                    None => Some(if self.require_exec_approval && !req.admin {
                        format!(
                            "exec approval required on '{}': this node only allows outgoing commands unless approved via Email or Dialtone iOS app (re-run with --admin)",
                            self.node
                        )
                    } else {
                        "admin exec requires an Ed25519-signed email/iOS approval lease (--admin)"
                            .to_string()
                    }),
                    Some(ref lease) => self
                        .verifier
                        .verify_and_consume(
                            lease,
                            &remote_id,
                            &self.node,
                            "exec",
                            &req.command,
                            crate::now_unix(),
                        )
                        .err()
                        .map(|err| format!("admin approval rejected: {err}")),
                };
                if let Some(error) = err_msg {
                    let ev = ExecStreamEvent::Error { error };
                    if let Ok(mut line) = serde_json::to_vec(&ev) {
                        line.push(b'\n');
                        let _ = send.write_all(&line).await;
                    }
                    let _ = send.finish();
                    continue;
                }
            }

            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let node = self.node.clone();
            let runner = tokio::task::spawn_blocking(move || {
                run_local_streaming(&node, &req, tx);
            });

            while let Some(ev) = rx.recv().await {
                if let Ok(mut line) = serde_json::to_vec(&ev) {
                    line.push(b'\n');
                    if send.write_all(&line).await.is_err() {
                        break;
                    }
                }
            }
            let _ = send.finish();
            let _ = runner.await;
        }
        Ok(())
    }
}

/// Execute a bash or PowerShell command on an admitted remote peer over QUIC (`dialtone/exec-stream/1`),
/// invoking `on_event` immediately as each stdout/stderr chunk arrives. Falls back to `dialtone/exec/1`
/// when talking to an older peer that does not advertise `dialtone/exec-stream/1`.
pub async fn remote_stream<F>(
    endpoint: &Endpoint,
    peer: EndpointId,
    req: &ExecRequest,
    mut on_event: F,
) -> Result<ExecResponse, String>
where
    F: FnMut(&ExecStreamEvent),
{
    use tokio::io::AsyncBufReadExt;

    let cmd_timeout = resolve_timeout(req.timeout_secs);
    let connect_timeout = Duration::from_secs(10);

    let conn =
        match tokio::time::timeout(connect_timeout, endpoint.connect(peer, STREAM_ALPN)).await {
            Ok(Ok(conn)) => conn,
            Ok(Err(err)) => {
                let msg = err.to_string().to_ascii_lowercase();
                // Fallback for older peers that only support dialtone/exec/1.
                if msg.contains("alpn") || msg.contains("application") || msg.contains("protocol") {
                    let resp = remote(endpoint, peer, req).await?;
                    if !resp.stdout.is_empty() {
                        on_event(&ExecStreamEvent::Stdout {
                            data: resp.stdout.clone(),
                        });
                    }
                    if !resp.stderr.is_empty() {
                        on_event(&ExecStreamEvent::Stderr {
                            data: resp.stderr.clone(),
                        });
                    }
                    on_event(&ExecStreamEvent::Exit {
                        node: resp.node.clone(),
                        os: resp.os.clone(),
                        shell: resp.shell.clone(),
                        exit_code: resp.exit_code,
                        timed_out: resp.timed_out,
                        elapsed_ms: resp.elapsed_ms,
                    });
                    return Ok(resp);
                }
                return Err(format!("connect to {}: {err}", peer.fmt_short()));
            }
            Err(_) => return Err(format!("connect to {} timed out", peer.fmt_short())),
        };

    let exchange = async {
        let (mut send, recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
        let payload = serde_json::to_vec(req).map_err(|e| e.to_string())?;
        send.write_all(&payload).await.map_err(|e| e.to_string())?;
        send.finish().map_err(|e| e.to_string())?;

        let mut reader = tokio::io::BufReader::new(recv);
        let mut line = String::new();
        let mut stdout = String::new();
        let mut stderr = String::new();
        let mut final_resp: Option<ExecResponse> = None;

        loop {
            line.clear();
            let n = reader
                .read_line(&mut line)
                .await
                .map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let ev: ExecStreamEvent =
                serde_json::from_str(trimmed).map_err(|e| format!("bad exec stream event: {e}"))?;
            on_event(&ev);
            match ev {
                ExecStreamEvent::Stdout { data } => {
                    if stdout.len() < MAX_STREAM_CAPTURE_BYTES {
                        stdout.push_str(&data);
                    }
                }
                ExecStreamEvent::Stderr { data } => {
                    if stderr.len() < MAX_STREAM_CAPTURE_BYTES {
                        stderr.push_str(&data);
                    }
                }
                ExecStreamEvent::Error { error } => return Err(error),
                ExecStreamEvent::Exit {
                    node,
                    os,
                    shell,
                    exit_code,
                    timed_out,
                    elapsed_ms,
                } => {
                    final_resp = Some(ExecResponse {
                        node,
                        os,
                        shell,
                        exit_code,
                        stdout: std::mem::take(&mut stdout),
                        stderr: std::mem::take(&mut stderr),
                        timed_out,
                        elapsed_ms,
                    });
                }
            }
        }
        final_resp.ok_or_else(|| "remote exec stream ended without exit event".to_string())
    };

    let result = match cmd_timeout {
        Some(limit) => tokio::time::timeout(limit + Duration::from_secs(10), exchange)
            .await
            .map_err(|_| "remote exec timed out".to_string())?,
        None => exchange.await,
    };
    conn.close(0u32.into(), b"done");
    result
}

/// Execute a bash or PowerShell command on an admitted remote peer over QUIC (`dialtone/exec/1`).
pub async fn remote(
    endpoint: &Endpoint,
    peer: EndpointId,
    req: &ExecRequest,
) -> Result<ExecResponse, String> {
    let cmd_timeout = resolve_timeout(req.timeout_secs);
    let connect_timeout = Duration::from_secs(10);

    let conn = tokio::time::timeout(connect_timeout, endpoint.connect(peer, ALPN))
        .await
        .map_err(|_| format!("connect to {} timed out", peer.fmt_short()))?
        .map_err(|e| format!("connect to {}: {e}", peer.fmt_short()))?;

    let exchange = async {
        let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
        let payload = serde_json::to_vec(req).map_err(|e| e.to_string())?;
        send.write_all(&payload).await.map_err(|e| e.to_string())?;
        send.finish().map_err(|e| e.to_string())?;
        let answer = recv
            .read_to_end(MAX_RESPONSE_BYTES)
            .await
            .map_err(|e| e.to_string())?;
        let value: serde_json::Value =
            serde_json::from_slice(&answer).map_err(|e| format!("bad exec answer: {e}"))?;
        if let Some(err) = value.get("error").and_then(|e| e.as_str()) {
            return Err(err.to_string());
        }
        serde_json::from_value(value).map_err(|e| format!("decode exec answer: {e}"))
    };

    let result = match cmd_timeout {
        Some(limit) => tokio::time::timeout(limit + Duration::from_secs(10), exchange)
            .await
            .map_err(|_| "remote exec timed out".to_string())?,
        None => exchange.await,
    };
    conn.close(0u32.into(), b"done");
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::{build_endpoint_builder, IrohTransportConfig};
    use iroh::address_lookup::memory::MemoryLookup;
    use iroh::protocol::Router;
    use iroh::SecretKey;

    #[test]
    fn shell_parser_accepts_expected_aliases() {
        assert_eq!(Shell::parse("").unwrap(), Shell::Auto);
        assert_eq!(Shell::parse("auto").unwrap(), Shell::Auto);
        assert_eq!(Shell::parse("bash").unwrap(), Shell::Bash);
        assert_eq!(Shell::parse("powershell").unwrap(), Shell::Powershell);
        assert_eq!(Shell::parse("pwsh").unwrap(), Shell::Powershell);
        assert_eq!(Shell::parse("ps").unwrap(), Shell::Powershell);
        assert!(Shell::parse("cmd-invalid").is_err());
    }

    #[test]
    fn windows_path_merge_keeps_daemon_first_and_dedupes() {
        let daemon = r#"C:\Daemon\Bin;C:\Windows\System32\;"C:\Program Files\Git\cmd""#;
        let machine = r#"c:\windows\system32;C:\Program Files\Go\bin;;C:/Program Files/Git/cmd/"#;
        let user = r#"C:\Users\demo\.cargo\bin;C:\Users\demo\platform-tools;c:\daemon\bin\"#;

        let merged = merge_windows_paths(daemon, Some(machine), Some(user));
        assert_eq!(
            merged,
            concat!(
                r#"C:\Daemon\Bin;"#,
                r#"C:\Windows\System32\;"#,
                r#""C:\Program Files\Git\cmd";"#,
                r#"C:\Program Files\Go\bin;"#,
                r#"C:\Users\demo\.cargo\bin;"#,
                r#"C:\Users\demo\platform-tools"#
            )
        );

        let only_daemon = merge_windows_paths(daemon, None, None);
        assert_eq!(only_daemon, daemon);
    }

    #[test]
    fn build_refreshed_windows_path_uses_injectable_registry_source() {
        struct FakeRegistryPathSource {
            machine: Option<String>,
            user: Option<String>,
        }

        impl WindowsPathSource for FakeRegistryPathSource {
            fn machine_path(&self) -> Option<String> {
                self.machine.clone()
            }

            fn user_path(&self) -> Option<String> {
                self.user.clone()
            }
        }

        let source = FakeRegistryPathSource {
            machine: Some(r#"C:\Windows\System32;C:\Program Files\Go\bin"#.to_string()),
            user: Some(
                r#"C:\Users\demo\.local\bin;C:\Users\demo\.cargo\bin;C:\Users\demo\platform-tools"#
                    .to_string(),
            ),
        };
        let daemon = r#"C:\Windows\System32;C:\Users\demo\.dialtone\bin"#;
        let refreshed = build_refreshed_windows_path(daemon, &source);
        assert_eq!(
            refreshed,
            concat!(
                r#"C:\Windows\System32;"#,
                r#"C:\Users\demo\.dialtone\bin;"#,
                r#"C:\Program Files\Go\bin;"#,
                r#"C:\Users\demo\.local\bin;"#,
                r#"C:\Users\demo\.cargo\bin;"#,
                r#"C:\Users\demo\platform-tools"#
            )
        );
    }

    #[tokio::test]
    async fn local_exec_runs_auto_shell_and_captures_exit_code() {
        let req = ExecRequest {
            shell: Shell::Auto,
            command: "echo hello-dialtone".to_string(),
            cwd: None,
            timeout_secs: Some(10),
            admin: false,
            admin_lease: None,
        };
        let resp = run_local("self-node", &req).await.unwrap();
        assert_eq!(resp.node, "self-node");
        assert_eq!(resp.exit_code, 0);
        assert!(!resp.timed_out);
        assert!(resp.stdout.contains("hello-dialtone"));

        let fail_req = ExecRequest {
            shell: Shell::Auto,
            command: "exit 7".to_string(),
            cwd: None,
            timeout_secs: Some(10),
            admin: false,
            admin_lease: None,
        };
        let fail = run_local("self-node", &fail_req).await.unwrap();
        assert_eq!(fail.exit_code, 7);
    }

    #[tokio::test]
    async fn remote_exec_runs_over_iroh_quic_between_two_nodes() {
        let cfg = IrohTransportConfig::local_offline();
        let server_ep = build_endpoint_builder(&cfg)
            .unwrap()
            .secret_key(SecretKey::generate())
            .bind()
            .await
            .unwrap();
        let router = Router::builder(server_ep.clone())
            .accept(ALPN, ExecHandler::new("remote-peer"))
            .spawn();

        let lookup = MemoryLookup::new();
        lookup.add_endpoint_info(server_ep.addr());
        let client_ep = build_endpoint_builder(&cfg)
            .unwrap()
            .secret_key(SecretKey::generate())
            .address_lookup(lookup)
            .bind()
            .await
            .unwrap();

        let req = ExecRequest {
            shell: Shell::Auto,
            command: "echo quic-exec-ok".to_string(),
            cwd: None,
            timeout_secs: Some(15),
            admin: false,
            admin_lease: None,
        };
        let resp = remote(&client_ep, server_ep.id(), &req).await.unwrap();
        assert_eq!(resp.node, "remote-peer");
        assert_eq!(resp.exit_code, 0);
        assert!(!resp.timed_out);
        assert!(resp.stdout.contains("quic-exec-ok"));

        client_ep.close().await;
        let _ = router.shutdown().await;
    }

    #[tokio::test]
    async fn quic_admin_exec_enforces_ed25519_lease_and_blocks_replay() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine as _;

        let approver_sk = SecretKey::generate();
        let verifier = crate::admin_lease::AdminLeaseVerifier::new(approver_sk.public());
        let cfg = IrohTransportConfig::default();

        let server_ep = build_endpoint_builder(&cfg)
            .unwrap()
            .secret_key(SecretKey::generate())
            .bind()
            .await
            .unwrap();
        let router = Router::builder(server_ep.clone())
            .accept(ALPN, ExecHandler::with_verifier("remote-peer", verifier))
            .spawn();
        let lookup = MemoryLookup::new();
        lookup.add_endpoint_info(server_ep.addr());
        let client_ep = build_endpoint_builder(&cfg)
            .unwrap()
            .secret_key(SecretKey::generate())
            .address_lookup(lookup)
            .bind()
            .await
            .unwrap();

        let cmd = if cfg!(windows) {
            "Write-Output $env:DIALTONE_ADMIN_GRANTED"
        } else {
            "echo $DIALTONE_ADMIN_GRANTED"
        };

        // 1) Admin request WITHOUT a lease must fail closed.
        let no_lease = ExecRequest {
            shell: Shell::Auto,
            command: cmd.to_string(),
            cwd: None,
            timeout_secs: Some(10),
            admin: true,
            admin_lease: None,
        };
        assert!(remote(&client_ep, server_ep.id(), &no_lease).await.is_err());

        // 2) Signed one-shot lease bound to client_ep.id() and exact command succeeds ONCE.
        let now = crate::now_unix();
        let mut lease = crate::admin_lease::AdminLease {
            schema: crate::admin_lease::ADMIN_LEASE_SCHEMA.to_string(),
            nonce: "test-once-nonce-1".to_string(),
            caller_id: client_ep.id().to_string(),
            target: "remote-peer".to_string(),
            action: "exec".to_string(),
            mode: "once".to_string(),
            cmd_sha256: crate::admin_lease::command_sha256_hex(cmd),
            issued_at_unix: now,
            expires_at_unix: now + 180,
            signature: String::new(),
            approver_pubkey: None,
        };
        let sig = approver_sk.sign(lease.canonical_string().as_bytes());
        lease.signature = URL_SAFE_NO_PAD.encode(sig.to_bytes());

        let with_lease = ExecRequest {
            shell: Shell::Auto,
            command: cmd.to_string(),
            cwd: None,
            timeout_secs: Some(15),
            admin: true,
            admin_lease: Some(lease),
        };
        let resp = remote(&client_ep, server_ep.id(), &with_lease)
            .await
            .unwrap();
        assert_eq!(resp.exit_code, 0);
        assert!(
            resp.stdout.trim().contains('1'),
            "expected DIALTONE_ADMIN_GRANTED=1, got {:?}",
            resp.stdout
        );

        // 3) Replaying the same one-shot lease MUST fail.
        assert!(remote(&client_ep, server_ep.id(), &with_lease)
            .await
            .is_err());

        client_ep.close().await;
        let _ = router.shutdown().await;
    }

    #[test]
    fn resolve_timeout_has_no_default_and_no_upper_cap() {
        assert_eq!(resolve_timeout(None), None);
        assert_eq!(resolve_timeout(Some(0)), None);
        assert_eq!(resolve_timeout(Some(3600)), Some(Duration::from_secs(3600)));
    }

    #[test]
    fn run_local_sync_succeeds_without_timeout_and_honors_explicit_timeout() {
        let req_unbounded = ExecRequest {
            shell: Shell::Auto,
            command: "echo ok".to_string(),
            cwd: None,
            timeout_secs: None,
            admin: false,
            admin_lease: None,
        };
        let resp = run_local_sync("test-node", &req_unbounded).unwrap();
        assert_eq!(resp.exit_code, 0);
        assert!(!resp.timed_out);
        assert!(resp.stdout.contains("ok"));

        let sleep_cmd = if cfg!(windows) {
            "Start-Sleep -Seconds 3"
        } else {
            "sleep 3"
        };
        let req_bounded = ExecRequest {
            shell: Shell::Auto,
            command: sleep_cmd.to_string(),
            cwd: None,
            timeout_secs: Some(1),
            admin: false,
            admin_lease: None,
        };
        let resp_to = run_local_sync("test-node", &req_bounded).unwrap();
        assert!(resp_to.timed_out);
    }

    #[tokio::test]
    async fn remote_exec_stream_delivers_before_exit_and_falls_back_to_v1() {
        let cfg = IrohTransportConfig::local_offline();
        let server_ep = build_endpoint_builder(&cfg)
            .unwrap()
            .secret_key(SecretKey::generate())
            .bind()
            .await
            .unwrap();
        let router = Router::builder(server_ep.clone())
            .accept(ALPN, ExecHandler::new("stream-peer"))
            .accept(STREAM_ALPN, ExecStreamHandler::new("stream-peer"))
            .spawn();

        let lookup = MemoryLookup::new();
        lookup.add_endpoint_info(server_ep.addr());
        let client_ep = build_endpoint_builder(&cfg)
            .unwrap()
            .secret_key(SecretKey::generate())
            .address_lookup(lookup)
            .bind()
            .await
            .unwrap();

        let cmd = if cfg!(windows) {
            "Write-Output STREAM_ONE; [Console]::Out.Flush(); Start-Sleep -Milliseconds 1200; Write-Output STREAM_TWO"
        } else {
            "echo STREAM_ONE; sleep 1.2; echo STREAM_TWO"
        };
        let req = ExecRequest {
            shell: Shell::Auto,
            command: cmd.to_string(),
            cwd: None,
            timeout_secs: Some(15),
            admin: false,
            admin_lease: None,
        };
        let started = Instant::now();
        let mut t_first: Option<Instant> = None;
        let mut t_second: Option<Instant> = None;
        let resp = remote_stream(&client_ep, server_ep.id(), &req, |ev| {
            if let ExecStreamEvent::Stdout { data } = ev {
                if data.contains("STREAM_ONE") && t_first.is_none() {
                    t_first = Some(Instant::now());
                }
                if data.contains("STREAM_TWO") && t_second.is_none() {
                    t_second = Some(Instant::now());
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(resp.exit_code, 0);
        let t1 = t_first.expect("missing STREAM_ONE");
        let t2 = t_second.expect("missing STREAM_TWO");
        assert!(
            t1.duration_since(started) < Duration::from_secs(1),
            "first chunk took {:?}",
            t1.duration_since(started)
        );
        assert!(
            t2.duration_since(t1) >= Duration::from_millis(800),
            "expected live gap >= 800ms, got {:?}",
            t2.duration_since(t1)
        );
        let _ = router.shutdown().await;
        client_ep.close().await;

        // Also confirm fallback to dialtone/exec/1 when server only registers v1 ALPN.
        let v1_ep = build_endpoint_builder(&cfg)
            .unwrap()
            .secret_key(SecretKey::generate())
            .bind()
            .await
            .unwrap();
        let v1_router = Router::builder(v1_ep.clone())
            .accept(ALPN, ExecHandler::new("v1-peer"))
            .spawn();
        let v1_lookup = MemoryLookup::new();
        v1_lookup.add_endpoint_info(v1_ep.addr());
        let v1_client = build_endpoint_builder(&cfg)
            .unwrap()
            .secret_key(SecretKey::generate())
            .address_lookup(v1_lookup)
            .bind()
            .await
            .unwrap();
        let fb_req = ExecRequest {
            shell: Shell::Auto,
            command: "echo fallback-v1-ok".to_string(),
            cwd: None,
            timeout_secs: Some(10),
            admin: false,
            admin_lease: None,
        };
        let mut saw_fallback = false;
        let fb_resp = remote_stream(&v1_client, v1_ep.id(), &fb_req, |ev| {
            if let ExecStreamEvent::Stdout { data } = ev {
                if data.contains("fallback-v1-ok") {
                    saw_fallback = true;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(fb_resp.exit_code, 0);
        assert!(saw_fallback, "v1 fallback did not emit stdout event");
        let _ = v1_router.shutdown().await;
        v1_client.close().await;
    }

    #[tokio::test]
    async fn require_exec_approval_blocks_unapproved_and_allows_signed_lease() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine as _;

        let approver_sk = SecretKey::generate();
        let verifier = crate::admin_lease::AdminLeaseVerifier::new(approver_sk.public());

        let cfg = IrohTransportConfig::local_offline();
        let server_ep = build_endpoint_builder(&cfg)
            .unwrap()
            .secret_key(SecretKey::generate())
            .bind()
            .await
            .unwrap();
        let router = Router::builder(server_ep.clone())
            .accept(
                ALPN,
                ExecHandler::with_verifier("host-a-metal", verifier.clone())
                    .with_require_exec_approval(true),
            )
            .accept(
                STREAM_ALPN,
                ExecStreamHandler::with_verifier("host-a-metal", verifier)
                    .with_require_exec_approval(true),
            )
            .spawn();

        let lookup = MemoryLookup::new();
        lookup.add_endpoint_info(server_ep.addr());
        let client_ep = build_endpoint_builder(&cfg)
            .unwrap()
            .secret_key(SecretKey::generate())
            .address_lookup(lookup)
            .bind()
            .await
            .unwrap();

        let cmd = "echo approved-only-ok".to_string();

        // 1. Plain (non-admin) exec MUST be rejected fail-closed.
        let plain_req = ExecRequest {
            shell: Shell::Auto,
            command: cmd.clone(),
            cwd: None,
            timeout_secs: Some(10),
            admin: false,
            admin_lease: None,
        };
        let err = remote(&client_ep, server_ep.id(), &plain_req)
            .await
            .unwrap_err();
        assert!(
            err.contains("exec approval required"),
            "expected exec approval required, got: {err}"
        );

        // 2. Streaming plain exec MUST also be rejected fail-closed.
        let stream_err = remote_stream(&client_ep, server_ep.id(), &plain_req, |_| {})
            .await
            .unwrap_err();
        assert!(
            stream_err.contains("exec approval required"),
            "expected streaming exec approval required, got: {stream_err}"
        );

        // 3. Valid Ed25519-signed one-shot lease approved via Email/iOS succeeds.
        let now = crate::now_unix();
        let mut lease = crate::admin_lease::AdminLease {
            schema: crate::admin_lease::ADMIN_LEASE_SCHEMA.to_string(),
            nonce: "gr_once_host_a_test_1".to_string(),
            caller_id: client_ep.id().to_string(),
            target: "host-a-metal".to_string(),
            action: "exec".to_string(),
            mode: "once".to_string(),
            cmd_sha256: crate::admin_lease::command_sha256_hex(&cmd),
            issued_at_unix: now.saturating_sub(2),
            expires_at_unix: now + 300,
            signature: String::new(),
            approver_pubkey: None,
        };
        let sig = approver_sk.sign(lease.canonical_string().as_bytes());
        lease.signature = URL_SAFE_NO_PAD.encode(sig.to_bytes());

        let approved_req = ExecRequest {
            shell: Shell::Auto,
            command: cmd,
            cwd: None,
            timeout_secs: Some(10),
            admin: true,
            admin_lease: Some(lease),
        };
        let ok = remote(&client_ep, server_ep.id(), &approved_req)
            .await
            .unwrap();
        assert_eq!(ok.exit_code, 0);
        assert!(ok.stdout.contains("approved-only-ok"));

        // 4. Replay of the one-shot lease is rejected.
        let replay = remote(&client_ep, server_ep.id(), &approved_req)
            .await
            .unwrap_err();
        assert!(replay.contains("already been used"), "got: {replay}");

        let _ = router.shutdown().await;
        client_ep.close().await;
    }
}
