//! Blob-backed plugin registry and installer (`dialtone plugin install <plugin>`).
//!
//! Every installed plugin stores its canonical bundle/descriptor inside Dialtone's
//! content-addressed `iroh-blobs` `Blobs` store (tagged by SHA-256 and verified via
//! BLAKE3 streaming on peer pulls) and records its manifest at
//! `<state_dir>/plugins/<name>/manifest.json`.

use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::blob::{digest_of, normalize_digest, Blobs, Store};
use crate::mesh::default_state_dir;
use crate::now_unix;

pub const PLUGIN_MANIFEST_SCHEMA: &str = "dialtone.plugin.v1";
pub const SHELL_PLUGIN_NAME: &str = "shell";
pub const MAX_PLUGIN_BYTES: usize = 32 * 1024 * 1024;

/// Built-in Dialtone CLI subcommands that always take precedence over installed plugins.
pub const BUILTIN_COMMANDS: &[&str] = &[
    "up", "join", "channel", "blob", "link", "invite", "daemon", "probe", "exec", "plugin",
    "shell", "status", "help",
];

pub fn is_builtin_command(cmd: &str) -> bool {
    let lower = cmd.trim().to_ascii_lowercase();
    BUILTIN_COMMANDS.contains(&lower.as_str())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub schema: String,
    pub name: String,
    pub version: String,
    pub kind: String,
    pub description: String,
    #[serde(default)]
    pub protocols: Vec<String>,
    pub blob_digest: String,
    pub blake3_hash: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_repo: Option<String>,
    pub installed_at_unix: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginStatus {
    pub manifest: PluginManifest,
    pub verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginShareReport {
    pub name: String,
    pub version: String,
    pub blob_digest: String,
    pub blake3_hash: String,
    pub bytes: u64,
    pub ticket_uri: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct BuiltinPluginBundle {
    schema: String,
    name: String,
    version: String,
    kind: String,
    description: String,
    protocols: Vec<String>,
    capabilities: Vec<String>,
}

pub fn default_plugins_dir() -> PathBuf {
    default_state_dir().join("plugins")
}

pub fn plugins_dir_for_store(store_dir: &Path) -> PathBuf {
    store_dir
        .parent()
        .map(|p| p.join("plugins"))
        .unwrap_or_else(|| store_dir.join("plugins"))
}

pub fn validate_plugin_name(raw: &str) -> Result<String, String> {
    let name = raw.trim().to_ascii_lowercase();
    if name.is_empty() || name.len() > 64 {
        return Err(format!(
            "invalid plugin name {raw:?}: must be 1..=64 ASCII characters"
        ));
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(format!(
            "invalid plugin name {raw:?}: must start with an ASCII letter or digit"
        ));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
    {
        return Err(format!(
            "invalid plugin name {raw:?}: only [a-z0-9_-] allowed"
        ));
    }
    Ok(name)
}

fn manifest_path(plugins_dir: &Path, name: &str) -> PathBuf {
    plugins_dir.join(name).join("manifest.json")
}

/// Backup of the previous plugin manifest, kept so a failed plugin update can roll back.
pub fn prev_manifest_path(plugins_dir: &Path, name: &str) -> PathBuf {
    plugins_dir.join(name).join("manifest.prev.json")
}

pub fn builtin_plugin_bundle(name: &str) -> Result<(String, String, Vec<String>, Vec<u8>), String> {
    builtin_plugin_bundle_for_version(name, crate::update::running_version())
}

pub fn builtin_plugin_bundle_for_version(
    name: &str,
    version: &str,
) -> Result<(String, String, Vec<String>, Vec<u8>), String> {
    let canonical = validate_plugin_name(name)?;
    match canonical.as_str() {
        SHELL_PLUGIN_NAME => {
            let description =
                "Cross-OS persistent terminal session manager over Dialtone QUIC (replaces SSH + tmux)"
                    .to_string();
            let protocols = vec![crate::shell::ALPN_STR.to_string()];
            let bundle = BuiltinPluginBundle {
                schema: PLUGIN_MANIFEST_SCHEMA.to_string(),
                name: canonical,
                version: version.trim().to_string(),
                kind: "builtin-protocol".to_string(),
                description: description.clone(),
                protocols: protocols.clone(),
                capabilities: vec![
                    "session.new".to_string(),
                    "session.send".to_string(),
                    "session.capture".to_string(),
                    "session.ls".to_string(),
                    "session.kill".to_string(),
                    "shell.bash".to_string(),
                    "shell.powershell".to_string(),
                ],
            };
            let bytes = serde_json::to_vec_pretty(&bundle)
                .map_err(|e| format!("serialize builtin shell plugin bundle: {e}"))?;
            Ok(("builtin-protocol".to_string(), description, protocols, bytes))
        }
        other => Err(format!(
            "unknown built-in plugin '{other}'; pass --ticket <blob-ticket> or --file <path> to install a custom plugin (available built-ins: shell)"
        )),
    }
}

pub fn install_builtin_plugin(
    blobs: &Blobs,
    plugins_dir: &Path,
    name: &str,
) -> Result<PluginManifest, String> {
    let canonical = validate_plugin_name(name)?;
    let (kind, description, protocols, bytes) = builtin_plugin_bundle(&canonical)?;
    install_plugin_from_bytes(
        blobs,
        plugins_dir,
        &canonical,
        &kind,
        &description,
        protocols,
        &bytes,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn install_plugin_from_bytes(
    blobs: &Blobs,
    plugins_dir: &Path,
    name: &str,
    kind: &str,
    description: &str,
    protocols: Vec<String>,
    bytes: &[u8],
    ticket_uri: Option<String>,
) -> Result<PluginManifest, String> {
    let canonical = validate_plugin_name(name)?;
    if bytes.is_empty() || bytes.len() > MAX_PLUGIN_BYTES {
        return Err(format!(
            "plugin '{canonical}' blob size {} bytes is out of bounds (1..={MAX_PLUGIN_BYTES})",
            bytes.len()
        ));
    }
    let (digest, hash) = futures_lite::future::block_on(blobs.put(bytes, None))?;
    let manifest = PluginManifest {
        schema: PLUGIN_MANIFEST_SCHEMA.to_string(),
        name: canonical.clone(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        kind: kind.to_string(),
        description: description.to_string(),
        protocols,
        blob_digest: digest,
        blake3_hash: hash.to_string(),
        bytes: bytes.len() as u64,
        entrypoint: None,
        ticket_uri,
        source_repo: None,
        installed_at_unix: now_unix(),
    };
    write_manifest(plugins_dir, &manifest)?;
    if manifest.kind == "blob-binary" {
        stage_plugin_binary_bytes(plugins_dir, &manifest, bytes)?;
    }
    Ok(manifest)
}

pub fn install_plugin_from_file(
    blobs: &Blobs,
    plugins_dir: &Path,
    name: &str,
    file_path: &Path,
) -> Result<PluginManifest, String> {
    install_plugin_from_file_with_repo(blobs, plugins_dir, name, file_path, None)
}

pub fn install_plugin_from_file_with_repo(
    blobs: &Blobs,
    plugins_dir: &Path,
    name: &str,
    file_path: &Path,
    source_repo: Option<&str>,
) -> Result<PluginManifest, String> {
    let canonical = validate_plugin_name(name)?;
    let validated_repo = match source_repo.map(str::trim).filter(|s| !s.is_empty()) {
        Some(r) => Some(validate_plugin_repo(r)?),
        None => None,
    };
    let meta = fs::metadata(file_path)
        .map_err(|e| format!("read plugin file {}: {e}", file_path.display()))?;
    let size = meta.len();
    if size == 0 || size > MAX_PLUGIN_BYTES as u64 {
        return Err(format!(
            "plugin '{canonical}' blob size {size} bytes is out of bounds (1..={MAX_PLUGIN_BYTES})"
        ));
    }
    let mut header = Vec::new();
    {
        let mut f = fs::File::open(file_path)
            .map_err(|e| format!("read plugin file {}: {e}", file_path.display()))?;
        f.by_ref()
            .take(64 * 1024)
            .read_to_end(&mut header)
            .map_err(|e| format!("read plugin file {}: {e}", file_path.display()))?;
    }
    let (kind, description, protocols) = inspect_bundle_metadata(&canonical, &header);
    let (digest, hash, stored_bytes) = {
        let blobs = blobs.clone();
        let path = file_path.to_path_buf();
        if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::spawn(move || futures_lite::future::block_on(blobs.put_file(&path, None)))
                .join()
                .map_err(|_| "plugin blob import thread panicked".to_string())??
        } else {
            futures_lite::future::block_on(blobs.put_file(&path, None))?
        }
    };
    let manifest = PluginManifest {
        schema: PLUGIN_MANIFEST_SCHEMA.to_string(),
        name: canonical,
        version: env!("CARGO_PKG_VERSION").to_string(),
        kind,
        description,
        protocols,
        blob_digest: digest,
        blake3_hash: hash.to_string(),
        bytes: stored_bytes,
        entrypoint: None,
        ticket_uri: None,
        source_repo: validated_repo,
        installed_at_unix: now_unix(),
    };
    write_manifest(plugins_dir, &manifest)?;
    if manifest.kind == "blob-binary" {
        stage_plugin_binary_file(plugins_dir, &manifest, file_path)?;
    }
    Ok(manifest)
}

pub const DEFAULT_PLUGIN_REGISTRY_URL: &str = "https://dialtone.earth/api/plugins";
pub const DEFAULT_RELEASES_ORIGIN: &str = "https://dialtone.earth";

pub fn plugin_registry_url() -> String {
    std::env::var("DIALTONE_PLUGIN_REGISTRY_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_PLUGIN_REGISTRY_URL.to_string())
}

pub fn validate_plugin_repo(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches(".git");
    let valid_part = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.len() <= 100
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    };
    if let Some((owner, repo)) = trimmed.split_once('/') {
        if !valid_part(owner) || !valid_part(repo) || repo.contains('/') {
            return Err(format!(
                "invalid plugin repo {raw:?}: expected '<repo>' or 'owner/repo' (e.g. dialtone-shell)"
            ));
        }
        return Ok(format!("{owner}/{repo}"));
    }
    if !valid_part(trimmed) {
        return Err(format!(
            "invalid plugin repo {raw:?}: expected '<repo>' or 'owner/repo' (e.g. dialtone-shell)"
        ));
    }
    Ok(trimmed.to_string())
}

pub fn plugin_repo_slug(validated: &str) -> &str {
    validated
        .rsplit_once('/')
        .map(|(_, repo)| repo)
        .unwrap_or(validated)
}

pub fn plugin_asset_name(name: &str) -> Result<String, String> {
    plugin_asset_name_for(name, std::env::consts::OS, std::env::consts::ARCH)
}

pub fn plugin_asset_name_for(name: &str, os: &str, arch: &str) -> Result<String, String> {
    let canonical = validate_plugin_name(name)?;
    let suffix = match (os, arch) {
        ("windows", "x86_64") => "windows-x86_64.exe",
        ("macos", "aarch64") => "macos-arm64",
        ("linux", "x86_64") => "linux-x86_64",
        ("linux", "aarch64") => "linux-arm64",
        (os, arch) => {
            return Err(format!(
                "unsupported platform {os}/{arch} for plugin '{canonical}'"
            ))
        }
    };
    Ok(format!("dialtone-{canonical}-{suffix}"))
}

pub fn plugin_asset_candidates(name: &str) -> Result<Vec<String>, String> {
    plugin_asset_candidates_for(name, std::env::consts::OS, std::env::consts::ARCH)
}

/// Release asset name candidates for `name` on `os`/`arch` (`std::env::consts` names).
/// The canonical Rust naming is first, then the Go `GOOS-GOARCH` naming the release publishes
/// (e.g. `dialtone-logs-windows-amd64.exe`, `dialtone-agent-darwin-arm64`).
pub fn plugin_asset_candidates_for(
    name: &str,
    os: &str,
    arch: &str,
) -> Result<Vec<String>, String> {
    let canonical = validate_plugin_name(name)?;
    let primary = plugin_asset_name_for(&canonical, os, arch)?;
    let go_suffix = match (os, arch) {
        ("windows", "x86_64") => Some("windows-amd64.exe"),
        ("macos", "aarch64") => Some("darwin-arm64"),
        ("linux", "x86_64") => Some("linux-amd64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        _ => None,
    };
    let mut out = vec![primary];
    if let Some(s) = go_suffix {
        let alt = format!("dialtone-{canonical}-{s}");
        if !out.contains(&alt) {
            out.push(alt);
        }
    }
    Ok(out)
}

fn download_verified_plugin_from_urls(
    urls: &[(String, String)],
    asset: &str,
) -> Result<(Vec<u8>, String), String> {
    let candidates: Vec<(String, String)> = urls.to_vec();
    let asset_owned = asset.to_string();
    std::thread::spawn(move || -> Result<(Vec<u8>, String), String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("create http runtime: {e}"))?;
        rt.block_on(async move {
            crate::update::ensure_rustls_crypto_provider();
            let tls = iroh::tls::CaTlsConfig::default()
                .client_config(iroh::tls::default_provider())
                .map_err(|e| format!("configure tls: {e}"))?;
            let client = reqwest::Client::builder()
                .tls_backend_preconfigured(tls)
                .timeout(std::time::Duration::from_secs(60))
                .user_agent(concat!("dialtone/", env!("CARGO_PKG_VERSION")))
                .build()
                .map_err(|e| format!("build http client: {e}"))?;
            let mut last_err = format!("no verified download source found for {asset_owned}");
            for (bin_url, sha_url) in candidates {
                let sha_resp = match client.get(&sha_url).send().await {
                    Ok(r) if r.status().is_success() => r,
                    Ok(r) => {
                        last_err = format!("GET {sha_url}: HTTP {}", r.status());
                        continue;
                    }
                    Err(e) => {
                        last_err = format!("GET {sha_url}: {e}");
                        continue;
                    }
                };
                let sha_text = match sha_resp.text().await {
                    Ok(t) => t,
                    Err(e) => {
                        last_err = format!("read {sha_url}: {e}");
                        continue;
                    }
                };
                let expected_sha =
                    match crate::update::parse_sha256_checksum(&sha_text, &asset_owned) {
                        Ok(d) => d,
                        Err(e) => {
                            last_err = format!("invalid checksum at {sha_url}: {e}");
                            continue;
                        }
                    };
                let bin_resp = match client.get(&bin_url).send().await {
                    Ok(r) if r.status().is_success() => r,
                    Ok(r) => {
                        last_err = format!("GET {bin_url}: HTTP {}", r.status());
                        continue;
                    }
                    Err(e) => {
                        last_err = format!("GET {bin_url}: {e}");
                        continue;
                    }
                };
                let bytes = match bin_resp.bytes().await {
                    Ok(b) => b.to_vec(),
                    Err(e) => {
                        last_err = format!("read {bin_url}: {e}");
                        continue;
                    }
                };
                let actual_sha = format!("sha256:{}", crate::update::sha256_hex(&bytes));
                if actual_sha != expected_sha {
                    return Err(format!(
                        "SHA-256 mismatch for {bin_url}: expected {expected_sha}, got {actual_sha}"
                    ));
                }
                return Ok((bytes, bin_url));
            }
            Err(last_err)
        })
    })
    .join()
    .map_err(|_| "plugin download thread panicked".to_string())?
}

/// Download a standalone plugin binary from the `dialtone.earth` plugin registry
/// (`https://dialtone.earth/api/plugins/<slug>/download/<asset>` + `.sha256`),
/// store it in Dialtone's blob store, and record its verified manifest.
pub fn install_plugin_from_registry(
    blobs: &Blobs,
    plugins_dir: &Path,
    name: &str,
) -> Result<PluginManifest, String> {
    let canonical = validate_plugin_name(name)?;
    let slug = format!("dialtone-{canonical}");
    install_plugin_from_repo(blobs, plugins_dir, &canonical, &slug)
}

/// Install a builtin protocol plugin if registered, otherwise fetch from the
/// `dialtone.earth` plugin registry with SHA-256 verification.
pub fn install_plugin_default(
    blobs: &Blobs,
    plugins_dir: &Path,
    name: &str,
) -> Result<PluginManifest, String> {
    let canonical = validate_plugin_name(name)?;
    if builtin_plugin_bundle(&canonical).is_ok() {
        return install_builtin_plugin(blobs, plugins_dir, &canonical);
    }
    install_plugin_from_registry(blobs, plugins_dir, &canonical)
}

/// Download a standalone plugin binary from `dialtone.earth` (plugin registry or
/// release feed — zero GitHub dependency), verify its `.sha256` checksum, store it
/// in Dialtone's blob store, and record its verified manifest.
pub fn install_plugin_from_repo(
    blobs: &Blobs,
    plugins_dir: &Path,
    name: &str,
    repo: &str,
) -> Result<PluginManifest, String> {
    let canonical = validate_plugin_name(name)?;
    let validated_repo = validate_plugin_repo(repo)?;
    let slug = plugin_repo_slug(&validated_repo).to_string();
    let registry_base = plugin_registry_url();
    let releases_origin = std::env::var("DIALTONE_RELEASES_ORIGIN")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASES_ORIGIN.to_string());

    let asset_candidates = plugin_asset_candidates(&canonical)?;
    let mut slug_candidates = vec![slug.clone()];
    if slug != canonical {
        slug_candidates.push(canonical.clone());
    }

    let tmp_dir = std::env::temp_dir().join(format!(
        "dialtone-plugin-dl-{}-{}",
        std::process::id(),
        now_unix()
    ));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir)
        .map_err(|e| format!("create temp dir {}: {e}", tmp_dir.display()))?;

    let mut last_err = format!("download plugin '{canonical}' from {validated_repo} failed");
    let mut downloaded_path: Option<PathBuf> = None;
    for asset in &asset_candidates {
        let mut urls = Vec::new();
        for s in &slug_candidates {
            let reg_bin = format!("{registry_base}/{s}/download/{asset}");
            urls.push((reg_bin.clone(), format!("{reg_bin}.sha256")));
            let rel_bin = format!("{releases_origin}/releases/{s}/latest/download/{asset}");
            urls.push((rel_bin.clone(), format!("{rel_bin}.sha256")));
        }
        match download_verified_plugin_from_urls(&urls, asset) {
            Ok((bytes, _url)) => {
                let target = tmp_dir.join(asset);
                fs::write(&target, &bytes)
                    .map_err(|e| format!("write {}: {e}", target.display()))?;
                downloaded_path = Some(target);
                break;
            }
            Err(err) => {
                last_err = err;
            }
        }
    }

    let Some(downloaded) = downloaded_path else {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(last_err);
    };

    let res = install_plugin_from_file_with_repo(
        blobs,
        plugins_dir,
        &canonical,
        &downloaded,
        Some(&slug),
    );
    let _ = fs::remove_dir_all(&tmp_dir);
    res
}

fn staged_plugin_binary_path(plugins_dir: &Path, manifest: &PluginManifest) -> (PathBuf, PathBuf) {
    let short_hex = manifest
        .blob_digest
        .strip_prefix("sha256:")
        .unwrap_or(&manifest.blob_digest);
    let short = &short_hex[..short_hex.len().min(12)];
    let ext = if cfg!(windows) { ".exe" } else { "" };
    let bin_dir = plugins_dir.join(&manifest.name).join("bin");
    let bin_path = bin_dir.join(format!("dialtone-{}-{short}{ext}", manifest.name));
    (bin_dir, bin_path)
}

fn finalize_staged_binary(tmp: &Path, bin_path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(tmp, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod staged plugin {}: {e}", tmp.display()))?;
    }
    fs::rename(tmp, bin_path).map_err(|e| {
        let _ = fs::remove_file(tmp);
        format!("install staged plugin {}: {e}", bin_path.display())
    })
}

fn stage_plugin_binary_bytes(
    plugins_dir: &Path,
    manifest: &PluginManifest,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    let (bin_dir, bin_path) = staged_plugin_binary_path(plugins_dir, manifest);
    fs::create_dir_all(&bin_dir)
        .map_err(|e| format!("create plugin bin dir {}: {e}", bin_dir.display()))?;
    if !bin_path.is_file()
        || sha256_file_with_len(&bin_path)
            .map(|(d, _)| d != manifest.blob_digest)
            .unwrap_or(true)
    {
        let tmp = bin_dir.join(format!(".stage-{}-{}.tmp", std::process::id(), now_unix()));
        fs::write(&tmp, bytes)
            .map_err(|e| format!("stage plugin binary {}: {e}", tmp.display()))?;
        finalize_staged_binary(&tmp, &bin_path)?;
    }
    Ok(bin_path)
}

fn stage_plugin_binary_file(
    plugins_dir: &Path,
    manifest: &PluginManifest,
    src_path: &Path,
) -> Result<PathBuf, String> {
    let (bin_dir, bin_path) = staged_plugin_binary_path(plugins_dir, manifest);
    fs::create_dir_all(&bin_dir)
        .map_err(|e| format!("create plugin bin dir {}: {e}", bin_dir.display()))?;
    if !bin_path.is_file()
        || sha256_file_with_len(&bin_path)
            .map(|(d, _)| d != manifest.blob_digest)
            .unwrap_or(true)
    {
        let tmp = bin_dir.join(format!(".stage-{}-{}.tmp", std::process::id(), now_unix()));
        fs::copy(src_path, &tmp)
            .map_err(|e| format!("stage plugin binary {}: {e}", tmp.display()))?;
        finalize_staged_binary(&tmp, &bin_path)?;
    }
    Ok(bin_path)
}

/// Verify an installed `blob-binary` plugin against the `iroh-blobs` store and stage its
/// executable file under `<plugins_dir>/<name>/bin/`. Returns `Ok(None)` for non-binary plugins.
pub fn stage_plugin_binary(
    blobs: &Blobs,
    plugins_dir: &Path,
    name: &str,
) -> Result<Option<(String, PathBuf)>, String> {
    let manifest = verify_installed_plugin(blobs, plugins_dir, name)?;
    if manifest.kind != "blob-binary" {
        return Ok(None);
    }
    let bytes = blobs.get_blocking(&manifest.blob_digest)?;
    let bin_path = stage_plugin_binary_bytes(plugins_dir, &manifest, &bytes)?;
    Ok(Some((manifest.blob_digest, bin_path)))
}

pub fn install_plugin_from_ticket(
    store: &Store,
    plugins_dir: &Path,
    name: &str,
    ticket_uri: &str,
    force: bool,
) -> Result<PluginManifest, String> {
    let canonical = validate_plugin_name(name)?;
    let report = store.pull_blob(ticket_uri, force)?;
    let bytes = store.blobs.get_blocking(&report.digest)?;
    let (kind, description, protocols) = inspect_bundle_metadata(&canonical, &bytes);
    let manifest = PluginManifest {
        schema: PLUGIN_MANIFEST_SCHEMA.to_string(),
        name: canonical,
        version: env!("CARGO_PKG_VERSION").to_string(),
        kind,
        description,
        protocols,
        blob_digest: report.digest,
        blake3_hash: report.blake3_hash,
        bytes: report.bytes,
        entrypoint: None,
        ticket_uri: Some(ticket_uri.to_string()),
        source_repo: None,
        installed_at_unix: now_unix(),
    };
    write_manifest(plugins_dir, &manifest)?;
    if manifest.kind == "blob-binary" {
        stage_plugin_binary_bytes(plugins_dir, &manifest, &bytes)?;
    }
    Ok(manifest)
}

fn looks_like_executable(bytes: &[u8]) -> bool {
    if bytes.len() < 4 {
        return false;
    }
    // ELF, PE/MZ, Mach-O (32/64/universal), or POSIX shebang script
    bytes.starts_with(b"\x7fELF")
        || bytes.starts_with(b"MZ")
        || bytes.starts_with(b"#!")
        || matches!(
            &bytes[..4],
            [0xcf, 0xfa, 0xed, 0xfe]
                | [0xce, 0xfa, 0xed, 0xfe]
                | [0xfe, 0xed, 0xfa, 0xcf]
                | [0xca, 0xfe, 0xba, 0xbe]
        )
}

fn inspect_bundle_metadata(name: &str, bytes: &[u8]) -> (String, String, Vec<String>) {
    if let Ok(bundle) = serde_json::from_slice::<BuiltinPluginBundle>(bytes) {
        if bundle.schema == PLUGIN_MANIFEST_SCHEMA {
            return (bundle.kind, bundle.description, bundle.protocols);
        }
    }
    if looks_like_executable(bytes) {
        let protocols = if name == SHELL_PLUGIN_NAME {
            vec![crate::shell::ALPN_STR.to_string()]
        } else {
            Vec::new()
        };
        return (
            "blob-binary".to_string(),
            format!("Standalone blob-backed Dialtone plugin binary '{name}'"),
            protocols,
        );
    }
    (
        "blob-bundle".to_string(),
        format!("Blob-backed Dialtone plugin '{name}'"),
        Vec::new(),
    )
}

fn write_manifest_at(path: &Path, manifest: &PluginManifest) -> Result<(), String> {
    let dir = path
        .parent()
        .ok_or_else(|| format!("invalid manifest path {}", path.display()))?;
    fs::create_dir_all(dir).map_err(|e| format!("create plugin dir {}: {e}", dir.display()))?;
    let body = serde_json::to_vec_pretty(manifest)
        .map_err(|e| format!("serialize plugin manifest: {e}"))?;
    let fname = path
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_else(|| "manifest.json".to_string());
    let tmp = dir.join(format!("{fname}.tmp.{}", std::process::id()));
    fs::write(&tmp, body).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("install manifest {}: {e}", path.display())
    })
}

fn write_manifest(plugins_dir: &Path, manifest: &PluginManifest) -> Result<(), String> {
    write_manifest_at(&manifest_path(plugins_dir, &manifest.name), manifest)
}

/// Restore `<plugins_dir>/<name>/manifest.prev.json` back to `manifest.json`.
pub fn rollback_installed_plugin(plugins_dir: &Path, name: &str) -> Result<PluginManifest, String> {
    let canonical = validate_plugin_name(name)?;
    let prev_path = prev_manifest_path(plugins_dir, &canonical);
    let raw = fs::read_to_string(&prev_path).map_err(|e| {
        format!(
            "no previous plugin manifest for '{canonical}' at {}: {e}",
            prev_path.display()
        )
    })?;
    let prev: PluginManifest = serde_json::from_str(&raw).map_err(|e| {
        format!(
            "corrupt previous plugin manifest {}: {e}",
            prev_path.display()
        )
    })?;
    if prev.schema != PLUGIN_MANIFEST_SCHEMA || prev.name != canonical {
        return Err(format!(
            "previous plugin manifest mismatch for '{canonical}' at {}",
            prev_path.display()
        ));
    }
    write_manifest(plugins_dir, &prev)?;
    Ok(prev)
}

/// Parameters for verifying and atomically updating an already-installed plugin with rollback.
pub struct PluginUpdatePayload<'a> {
    pub target_version: &'a str,
    pub bytes: &'a [u8],
    pub expected_sha256: Option<&'a str>,
    pub expected_blake3: Option<&'a str>,
    pub expected_size: Option<u64>,
    pub source_repo: Option<String>,
}

/// Optional post-install verification callback invoked after writing the updated plugin
/// manifest and staging its binary, before finalizing the update. Returning `Err` triggers
/// an immediate rollback to the previous plugin manifest.
pub type PluginVerifyHook<'a> =
    &'a (dyn Fn(&PluginManifest, Option<&Path>) -> Result<(), String> + Sync);

fn run_plugin_probe(path: &Path, arg: &str, timeout: std::time::Duration) -> Result<(), String> {
    let mut child = std::process::Command::new(path)
        .arg(arg)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn {} {arg}: {e}", path.display()))?;
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                return Err(format!("{} {arg} exited with {status}", path.display()));
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{} {arg} timed out after {}s",
                        path.display(),
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("wait {} {arg}: {e}", path.display()));
            }
        }
    }
}

/// Production post-install verification hook for `blob-binary` plugins: runs `--version`
/// (falling back to `--help`) with a 5-second timeout and rejects any binary that crashes,
/// hangs, or exits non-zero so `update_installed_plugin_from_bytes` rolls back cleanly.
pub fn verify_staged_plugin_binary(
    manifest: &PluginManifest,
    staged_path: Option<&Path>,
) -> Result<(), String> {
    if manifest.kind != "blob-binary" {
        return Ok(());
    }
    let Some(path) = staged_path else {
        return Err(format!(
            "plugin '{}' self-test failed: missing staged binary path",
            manifest.name
        ));
    };
    if !path.is_file() {
        return Err(format!(
            "plugin '{}' self-test failed: staged binary {} does not exist",
            manifest.name,
            path.display()
        ));
    }
    let timeout = std::time::Duration::from_secs(5);
    if run_plugin_probe(path, "--version", timeout).is_ok() {
        return Ok(());
    }
    run_plugin_probe(path, "--help", timeout).map_err(|e| {
        format!(
            "plugin '{}' self-test failed on --version and --help: {e}",
            manifest.name
        )
    })
}

/// Atomically update an already-installed plugin from verified `payload` bytes, preserving the
/// previous plugin manifest (`manifest.prev.json`), previous blob, and previous binary on disk.
/// If staging, manifest installation, integrity verification, or `verify_hook` fails, the plugin
/// is immediately rolled back to `current` and the error is returned.
pub fn update_installed_plugin_from_bytes(
    blobs: &Blobs,
    plugins_dir: &Path,
    current: &PluginManifest,
    payload: &PluginUpdatePayload<'_>,
    verify_hook: Option<PluginVerifyHook<'_>>,
) -> Result<PluginManifest, String> {
    let canonical = validate_plugin_name(&current.name)?;
    let bytes = payload.bytes;
    if bytes.is_empty() || bytes.len() > MAX_PLUGIN_BYTES {
        return Err(format!(
            "plugin '{canonical}' update size {} bytes is out of bounds (1..={MAX_PLUGIN_BYTES})",
            bytes.len()
        ));
    }
    if let Some(exp_size) = payload.expected_size {
        if bytes.len() as u64 != exp_size {
            return Err(format!(
                "plugin '{canonical}' update size mismatch: expected {exp_size}, observed {}",
                bytes.len()
            ));
        }
    }
    let observed_digest = digest_of(bytes);
    if let Some(exp_sha) = payload.expected_sha256 {
        let expected_digest = normalize_digest(exp_sha)?;
        if observed_digest != expected_digest {
            return Err(format!(
                "plugin '{canonical}' update SHA-256 mismatch: expected {expected_digest}, observed {observed_digest}"
            ));
        }
    }
    let observed_blake3 = iroh_blobs::Hash::new(bytes).to_hex().to_string();
    if let Some(exp_b3) = payload.expected_blake3 {
        let exp_clean = exp_b3.trim().to_ascii_lowercase();
        if !exp_clean.is_empty() && observed_blake3 != exp_clean {
            return Err(format!(
                "plugin '{canonical}' update BLAKE3 mismatch: expected {exp_clean}, observed {observed_blake3}"
            ));
        }
    }

    let (kind, description, protocols) = inspect_bundle_metadata(&canonical, bytes);
    if current.kind == "blob-binary" && kind != "blob-binary" {
        return Err(format!(
            "plugin '{canonical}' update payload is not a valid executable binary (detected kind='{kind}')"
        ));
    }
    if current.kind == "builtin-protocol" && kind != "builtin-protocol" {
        return Err(format!(
            "plugin '{canonical}' update payload is not a builtin-protocol bundle (detected kind='{kind}')"
        ));
    }

    // Preserve the previous plugin manifest before mutating anything.
    let prev_path = prev_manifest_path(plugins_dir, &canonical);
    write_manifest_at(&prev_path, current)?;

    let old_staged = if current.kind == "blob-binary" {
        Some(staged_plugin_binary_path(plugins_dir, current).1)
    } else {
        None
    };

    // Store the new blob in iroh-blobs (verifying SHA-256 on put).
    let (digest, hash) = {
        let blobs = blobs.clone();
        let bytes_owned = bytes.to_vec();
        let expected_owned = observed_digest.clone();
        if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::spawn(move || {
                futures_lite::future::block_on(blobs.put(&bytes_owned, Some(&expected_owned)))
            })
            .join()
            .map_err(|_| "plugin blob update thread panicked".to_string())??
        } else {
            futures_lite::future::block_on(blobs.put(&bytes_owned, Some(&expected_owned)))?
        }
    };

    let mut new_manifest = PluginManifest {
        schema: PLUGIN_MANIFEST_SCHEMA.to_string(),
        name: canonical.clone(),
        version: payload.target_version.trim().to_string(),
        kind,
        description,
        protocols,
        blob_digest: digest,
        blake3_hash: hash.to_string(),
        bytes: bytes.len() as u64,
        entrypoint: None,
        ticket_uri: None,
        source_repo: payload
            .source_repo
            .clone()
            .or_else(|| current.source_repo.clone()),
        installed_at_unix: now_unix(),
    };

    let mut new_staged: Option<PathBuf> = None;
    let apply_res: Result<(), String> = (|| {
        if new_manifest.kind == "blob-binary" {
            let staged_path = stage_plugin_binary_bytes(plugins_dir, &new_manifest, bytes)?;
            let short_hex = new_manifest
                .blob_digest
                .strip_prefix("sha256:")
                .unwrap_or(&new_manifest.blob_digest);
            let short = &short_hex[..short_hex.len().min(12)];
            let ext = if cfg!(windows) { ".exe" } else { "" };
            // Set content-addressed entrypoint so any older fixed-path binary in the plugin dir
            // never shadows the updated binary and stays intact for rollback.
            new_manifest.entrypoint = Some(format!("bin/dialtone-{canonical}-{short}{ext}"));
            new_staged = Some(staged_path);
        }
        write_manifest(plugins_dir, &new_manifest)?;
        verify_installed_plugin(blobs, plugins_dir, &canonical)?;
        if new_manifest.kind == "blob-binary" {
            resolve_plugin_binary(plugins_dir, &canonical).map_err(|e| e.to_string())?;
        }
        if let Some(hook) = verify_hook {
            hook(&new_manifest, new_staged.as_deref())?;
        }
        Ok(())
    })();

    if let Err(err) = apply_res {
        // Roll back to previous manifest and remove any failed newly staged binary.
        if let Err(rb_err) = rollback_installed_plugin(plugins_dir, &canonical) {
            let _ = write_manifest(plugins_dir, current);
            crate::dt_warn!(
                "[plugin-update] rollback helper for '{canonical}' fell back to in-memory manifest: {rb_err}"
            );
        }
        if let Some(ref staged) = new_staged {
            if old_staged.as_deref() != Some(staged.as_path()) {
                let _ = fs::remove_file(staged);
            }
        }
        return Err(err);
    }

    Ok(new_manifest)
}

pub fn load_plugin_manifest(plugins_dir: &Path, name: &str) -> Result<PluginManifest, String> {
    let canonical = validate_plugin_name(name)?;
    let path = manifest_path(plugins_dir, &canonical);
    let raw = fs::read_to_string(&path).map_err(|_| {
        format!("plugin '{canonical}' is not installed; run 'dialtone plugin install {canonical}'")
    })?;
    let manifest: PluginManifest = serde_json::from_str(&raw)
        .map_err(|e| format!("corrupt plugin manifest {}: {e}", path.display()))?;
    if manifest.schema != PLUGIN_MANIFEST_SCHEMA || manifest.name != canonical {
        return Err(format!(
            "plugin manifest mismatch for '{canonical}' at {}",
            path.display()
        ));
    }
    Ok(manifest)
}

pub fn verify_installed_plugin(
    blobs: &Blobs,
    plugins_dir: &Path,
    name: &str,
) -> Result<PluginManifest, String> {
    let manifest = load_plugin_manifest(plugins_dir, name)?;
    let expected = normalize_digest(&manifest.blob_digest)?;
    let bytes = {
        let blobs = blobs.clone();
        let expected_owned = expected.clone();
        if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::spawn(move || blobs.get_blocking(&expected_owned))
                .join()
                .map_err(|_| "plugin blob verify thread panicked".to_string())?
        } else {
            blobs.get_blocking(&expected_owned)
        }
    }
    .map_err(|e| {
        format!(
            "plugin '{}' blob {} missing from store: {e}",
            manifest.name, expected
        )
    })?;
    let observed = digest_of(&bytes);
    if observed != expected {
        return Err(format!(
            "plugin '{}' blob digest mismatch: expected {expected}, observed {observed}",
            manifest.name
        ));
    }
    if bytes.len() as u64 != manifest.bytes {
        return Err(format!(
            "plugin '{}' size mismatch: expected {}, observed {}",
            manifest.name,
            manifest.bytes,
            bytes.len()
        ));
    }
    Ok(manifest)
}

pub fn is_plugin_installed_and_verified(blobs: &Blobs, plugins_dir: &Path, name: &str) -> bool {
    verify_installed_plugin(blobs, plugins_dir, name).is_ok()
}

pub fn share_installed_plugin(
    store: &Store,
    plugins_dir: &Path,
    name: &str,
) -> Result<PluginShareReport, String> {
    let manifest = verify_installed_plugin(&store.blobs, plugins_dir, name)?;
    let bytes = store.blobs.get_blocking(&manifest.blob_digest)?;
    let report = store.share_blob(&bytes, Some(&manifest.blob_digest))?;
    let mut updated = manifest.clone();
    updated.ticket_uri = Some(report.ticket_uri.clone());
    let _ = write_manifest(plugins_dir, &updated);
    Ok(PluginShareReport {
        name: manifest.name,
        version: manifest.version,
        blob_digest: report.digest,
        blake3_hash: report.blake3_hash,
        bytes: report.bytes,
        ticket_uri: report.ticket_uri,
    })
}

pub fn list_installed_plugins(
    blobs: &Blobs,
    plugins_dir: &Path,
) -> Result<Vec<PluginStatus>, String> {
    if !plugins_dir.exists() {
        return Ok(Vec::new());
    }
    let mut entries = Vec::new();
    let dir = fs::read_dir(plugins_dir)
        .map_err(|e| format!("read plugins dir {}: {e}", plugins_dir.display()))?;
    for entry in dir.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if validate_plugin_name(&name).is_err() {
            continue;
        }
        match load_plugin_manifest(plugins_dir, &name) {
            Ok(manifest) => match verify_installed_plugin(blobs, plugins_dir, &name) {
                Ok(verified_manifest) => entries.push(PluginStatus {
                    manifest: verified_manifest,
                    verified: true,
                    error: None,
                }),
                Err(err) => entries.push(PluginStatus {
                    manifest,
                    verified: false,
                    error: Some(err),
                }),
            },
            Err(_) => continue,
        }
    }
    entries.sort_by(|a, b| a.manifest.name.cmp(&b.manifest.name));
    Ok(entries)
}

pub fn remove_installed_plugin(plugins_dir: &Path, name: &str) -> Result<(), String> {
    let canonical = validate_plugin_name(name)?;
    let dir = plugins_dir.join(&canonical);
    if !dir.exists() {
        return Err(format!("plugin '{canonical}' is not installed"));
    }
    fs::remove_dir_all(&dir)
        .map_err(|e| format!("remove plugin '{canonical}' at {}: {e}", dir.display()))
}

/// Runtime context passed into a dispatched plugin process via environment variables.
/// Raw channel secrets are never placed in argv or forwarded via env.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginDispatchContext {
    pub state_dir: PathBuf,
    pub plugins_dir: PathBuf,
    pub api_url: String,
    pub node_name: String,
    /// Active channel derived keys, used to inject `DIALTONE_CHANNEL_ID`,
    /// `DIALTONE_CHANNEL_PLUGIN_KEY`, and `DIALTONE_CHANNEL_DATA_DIR`.
    pub channel_keys: Option<crate::mesh::ChannelKeys>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedPlugin {
    pub manifest: PluginManifest,
    pub binary_path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginDispatchError {
    NotFound(String),
    Refused(String),
}

impl std::fmt::Display for PluginDispatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PluginDispatchError::NotFound(msg) | PluginDispatchError::Refused(msg) => {
                f.write_str(msg)
            }
        }
    }
}

/// List canonical names of plugins with valid manifests under `plugins_dir` without touching
/// the blob store (safe to call while the `dialtone up` daemon holds `store.lock`).
pub fn list_plugin_names(plugins_dir: &Path) -> Vec<String> {
    let Ok(dir) = fs::read_dir(plugins_dir) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in dir.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if load_plugin_manifest(plugins_dir, &name).is_ok() {
            names.push(name);
        }
    }
    names.sort();
    names.dedup();
    names
}

fn unknown_command_message(plugins_dir: &Path, cmd: &str) -> String {
    let installed = list_plugin_names(plugins_dir);
    if installed.is_empty() {
        format!(
            "unknown command '{cmd}' (no plugins installed; install one with 'dialtone plugin install <plugin>')"
        )
    } else {
        format!(
            "unknown command '{cmd}' (installed plugins: {})",
            installed.join(", ")
        )
    }
}

fn safe_relative_entrypoint(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty plugin entrypoint".to_string());
    }
    let rel = PathBuf::from(trimmed);
    if rel.is_absolute() {
        return Err(format!("plugin entrypoint {raw:?} must be relative"));
    }
    for comp in rel.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "plugin entrypoint {raw:?} cannot escape the plugin directory"
                ));
            }
        }
    }
    Ok(rel)
}

fn sha256_file_with_len(path: &Path) -> Result<(String, u64), String> {
    let mut file =
        fs::File::open(path).map_err(|e| format!("open plugin binary {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("read plugin binary {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((format!("sha256:{}", hex::encode(hasher.finalize())), total))
}

fn locate_plugin_binary(
    plugins_dir: &Path,
    manifest: &PluginManifest,
) -> Result<PathBuf, PluginDispatchError> {
    let plugin_dir = plugins_dir.join(&manifest.name);
    let ext = std::env::consts::EXE_SUFFIX;

    if let Some(ref ep) = manifest.entrypoint {
        let rel = safe_relative_entrypoint(ep).map_err(PluginDispatchError::Refused)?;
        let candidate = plugin_dir.join(&rel);
        if candidate.is_file() {
            return Ok(candidate);
        }
        if !ext.is_empty() && !ep.ends_with(ext) {
            let with_ext = plugin_dir.join(format!("{ep}{ext}"));
            if with_ext.is_file() {
                return Ok(with_ext);
            }
        }
        return Err(PluginDispatchError::Refused(format!(
            "plugin '{}' entrypoint {} not found under {}",
            manifest.name,
            rel.display(),
            plugin_dir.display()
        )));
    }

    let short_hex = manifest
        .blob_digest
        .strip_prefix("sha256:")
        .unwrap_or(&manifest.blob_digest);
    let short = &short_hex[..short_hex.len().min(12)];

    let candidates = [
        plugin_dir.join(format!("dialtone-{}{ext}", manifest.name)),
        plugin_dir.join(format!("{}{ext}", manifest.name)),
        plugin_dir
            .join("bin")
            .join(format!("dialtone-{}-{short}{ext}", manifest.name)),
    ];
    for candidate in &candidates {
        if candidate.is_file() {
            return Ok(candidate.clone());
        }
    }

    Err(PluginDispatchError::Refused(format!(
        "plugin '{}' is installed in manifest.json but no executable binary was found in {} (expected dialtone-{}{ext})",
        manifest.name,
        plugin_dir.display(),
        manifest.name
    )))
}

/// Resolve an installed plugin binary from `<plugins_dir>/<name>/` and verify its SHA-256
/// digest and byte size against `manifest.json` before execution.
pub fn resolve_plugin_binary(
    plugins_dir: &Path,
    raw_name: &str,
) -> Result<ResolvedPlugin, PluginDispatchError> {
    if is_builtin_command(raw_name) {
        return Err(PluginDispatchError::Refused(format!(
            "'{raw_name}' is a built-in dialtone command and cannot be shadowed by a plugin"
        )));
    }
    let Ok(canonical) = validate_plugin_name(raw_name) else {
        return Err(PluginDispatchError::NotFound(unknown_command_message(
            plugins_dir,
            raw_name,
        )));
    };
    let manifest_file = manifest_path(plugins_dir, &canonical);
    if !manifest_file.is_file() {
        return Err(PluginDispatchError::NotFound(unknown_command_message(
            plugins_dir,
            raw_name,
        )));
    }
    let manifest =
        load_plugin_manifest(plugins_dir, &canonical).map_err(PluginDispatchError::Refused)?;
    if manifest.kind == "builtin-protocol" {
        return Err(PluginDispatchError::Refused(format!(
            "plugin '{canonical}' is a built-in protocol plugin, not a standalone executable"
        )));
    }

    let binary_path = locate_plugin_binary(plugins_dir, &manifest)?;
    let expected = normalize_digest(&manifest.blob_digest).map_err(PluginDispatchError::Refused)?;
    let (observed, observed_bytes) =
        sha256_file_with_len(&binary_path).map_err(PluginDispatchError::Refused)?;
    if observed != expected {
        return Err(PluginDispatchError::Refused(format!(
            "refusing to execute plugin '{canonical}': digest mismatch for {} (expected {expected}, observed {observed})",
            binary_path.display()
        )));
    }
    if manifest.bytes > 0 && observed_bytes != manifest.bytes {
        return Err(PluginDispatchError::Refused(format!(
            "refusing to execute plugin '{canonical}': size mismatch for {} (expected {} bytes, observed {observed_bytes} bytes)",
            binary_path.display(),
            manifest.bytes
        )));
    }

    Ok(ResolvedPlugin {
        manifest,
        binary_path,
    })
}

/// Construct the `Command` to execute a verified plugin with passthrough args, inherited stdio,
/// safe Dialtone context env vars, and node secrets stripped.
pub fn build_plugin_command(
    ctx: &PluginDispatchContext,
    resolved: &ResolvedPlugin,
    args: &[String],
) -> Command {
    let mut cmd = Command::new(&resolved.binary_path);
    cmd.args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    crate::apply_no_window(&mut cmd);
    for secret_var in [
        "DIALTONE_SECRET",
        "DIALTONE_SECRET_KEY",
        "DIALTONE_GATEWAY_TOKEN",
        "MESH_ORIGIN_TOKEN",
        "DIALTONE_CHANNEL_ID",
        "DIALTONE_CHANNEL_PLUGIN_KEY",
        "DIALTONE_CHANNEL_DATA_DIR",
    ] {
        cmd.env_remove(secret_var);
    }
    cmd.env("DIALTONE_HOME", &ctx.state_dir)
        .env("DIALTONE_STATE_DIR", &ctx.state_dir)
        .env("DIALTONE_API", &ctx.api_url)
        .env("DIALTONE_NODE", &ctx.node_name)
        .env("DIALTONE_PLUGIN_NAME", &resolved.manifest.name)
        .env(
            "DIALTONE_PLUGIN_DIR",
            ctx.plugins_dir.join(&resolved.manifest.name),
        );
    if let Some(ref keys) = ctx.channel_keys {
        let channel_id = keys.fingerprint();
        let plugin_key_hex =
            crate::mesh::derive_channel_plugin_key_hex(keys, &resolved.manifest.name);
        let data_dir = crate::mesh::channel_plugin_data_dir(
            &ctx.state_dir,
            &channel_id,
            &resolved.manifest.name,
        );
        cmd.env("DIALTONE_CHANNEL_ID", &channel_id)
            .env("DIALTONE_CHANNEL_PLUGIN_KEY", &plugin_key_hex)
            .env("DIALTONE_CHANNEL_DATA_DIR", &data_dir);
    }
    cmd
}

/// Verify and execute `<plugins_dir>/<name>/...` passing through args, stdio, and exit code.
pub fn dispatch_plugin(
    ctx: &PluginDispatchContext,
    name: &str,
    args: &[String],
) -> Result<i32, PluginDispatchError> {
    let resolved = resolve_plugin_binary(&ctx.plugins_dir, name)?;
    if let Some(ref keys) = ctx.channel_keys {
        let cid = keys.fingerprint();
        let decision = crate::channel_manifest::check_plugin_allowed(
            &ctx.state_dir,
            Some(&cid),
            &resolved.manifest.name,
            Some(&resolved.manifest.version),
            Some(&resolved.manifest.blob_digest),
        )
        .map_err(PluginDispatchError::Refused)?;
        crate::channel_manifest::record_legacy_manifest_warning(
            &ctx.state_dir,
            &ctx.node_name,
            None,
            None,
            None,
            &decision,
        );
    }
    let mut cmd = build_plugin_command(ctx, &resolved, args);
    let status = cmd.status().map_err(|e| {
        PluginDispatchError::Refused(format!(
            "failed to execute plugin '{}' ({}): {e}",
            resolved.manifest.name,
            resolved.binary_path.display()
        ))
    })?;
    if let Some(code) = status.code() {
        return Ok(code);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return Ok(128 + sig);
        }
    }
    Ok(1)
}

/// Runtime status of a daemon-managed plugin process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedPluginStatus {
    pub name: String,
    pub channel_id: String,
    pub data_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpc_addr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

struct ManagedPluginChild {
    channel_id: String,
    digest: String,
    data_dir: PathBuf,
    child: std::process::Child,
}

/// Manages daemon-started plugins (e.g. `task`, `agent`) per joined channel.
/// Gated behind `MeshConfig.managed_plugins` (default empty / off) and enforced fail-closed
/// against the channel's signed manifest (`dialtone.channel.manifest.v1`).
#[derive(Default)]
pub struct ManagedPluginManager {
    children: std::collections::BTreeMap<String, ManagedPluginChild>,
    last_errors: std::collections::BTreeMap<String, String>,
}

impl std::fmt::Debug for ManagedPluginManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedPluginManager")
            .field("running", &self.children.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl ManagedPluginManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stop_all(&mut self) {
        for (_, mut entry) in std::mem::take(&mut self.children) {
            let _ = entry.child.kill();
            let _ = entry.child.wait();
        }
    }

    /// Reconcile configured `managed_plugins` for the active channel.
    /// Starts permitted plugins with `DIALTONE_CHANNEL_ID`, `DIALTONE_CHANNEL_PLUGIN_KEY`, and
    /// `DIALTONE_CHANNEL_DATA_DIR`, and stops any plugin no longer configured or denied by manifest.
    pub fn reconcile(
        &mut self,
        ctx: &PluginDispatchContext,
        desired_plugins: &[String],
        extra_args: &[String],
        policy_guard: Option<&crate::channel_manifest::ChannelPolicyGuard>,
    ) -> Vec<ManagedPluginStatus> {
        let Some(ref keys) = ctx.channel_keys else {
            self.stop_all();
            self.last_errors.clear();
            return Vec::new();
        };
        let cid = keys.fingerprint();

        let mut desired_clean: Vec<String> = Vec::new();
        for raw in desired_plugins {
            if let Ok(canon) = validate_plugin_name(raw) {
                if !desired_clean.contains(&canon) {
                    desired_clean.push(canon);
                }
            }
        }

        // Stop plugins removed from config or running for a different channel.
        let to_remove: Vec<String> = self
            .children
            .iter()
            .filter(|(name, entry)| entry.channel_id != cid || !desired_clean.contains(name))
            .map(|(name, _)| name.clone())
            .collect();
        for name in to_remove {
            if let Some(mut entry) = self.children.remove(&name) {
                let _ = entry.child.kill();
                let _ = entry.child.wait();
            }
            self.last_errors.remove(&name);
        }

        let mut statuses = Vec::new();
        for name in desired_clean {
            let resolved = match resolve_plugin_binary(&ctx.plugins_dir, &name) {
                Ok(r) => r,
                Err(err) => {
                    if let Some(mut entry) = self.children.remove(&name) {
                        let _ = entry.child.kill();
                        let _ = entry.child.wait();
                    }
                    let msg = err.to_string();
                    self.last_errors.insert(name.clone(), msg.clone());
                    statuses.push(ManagedPluginStatus {
                        name: name.clone(),
                        channel_id: cid.clone(),
                        data_dir: crate::mesh::channel_plugin_data_dir(&ctx.state_dir, &cid, &name)
                            .to_string_lossy()
                            .to_string(),
                        rpc_addr: None,
                        pid: None,
                        running: false,
                        error: Some(msg),
                    });
                    continue;
                }
            };

            let policy_res = if let Some(guard) = policy_guard {
                guard.check_and_log(
                    &resolved.manifest.name,
                    Some(&resolved.manifest.version),
                    Some(&resolved.manifest.blob_digest),
                )
            } else {
                crate::channel_manifest::check_plugin_allowed(
                    &ctx.state_dir,
                    Some(&cid),
                    &resolved.manifest.name,
                    Some(&resolved.manifest.version),
                    Some(&resolved.manifest.blob_digest),
                )
            };
            if let Err(reason) = policy_res {
                if let Some(mut entry) = self.children.remove(&name) {
                    let _ = entry.child.kill();
                    let _ = entry.child.wait();
                }
                self.last_errors.insert(name.clone(), reason.clone());
                statuses.push(ManagedPluginStatus {
                    name: name.clone(),
                    channel_id: cid.clone(),
                    data_dir: crate::mesh::channel_plugin_data_dir(&ctx.state_dir, &cid, &name)
                        .to_string_lossy()
                        .to_string(),
                    rpc_addr: None,
                    pid: None,
                    running: false,
                    error: Some(reason),
                });
                continue;
            }

            let data_dir = crate::mesh::channel_plugin_data_dir(&ctx.state_dir, &cid, &name);
            let needs_spawn = match self.children.get_mut(&name) {
                Some(entry) => {
                    entry.digest != resolved.manifest.blob_digest
                        || !matches!(entry.child.try_wait(), Ok(None))
                }
                None => true,
            };
            if needs_spawn {
                if let Some(mut old) = self.children.remove(&name) {
                    let _ = old.child.kill();
                    let _ = old.child.wait();
                }
                let _ = fs::create_dir_all(&data_dir);
                let mut args = vec!["serve".to_string()];
                args.extend(extra_args.iter().cloned());
                let mut cmd = build_plugin_command(ctx, &resolved, &args);
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                crate::harden_child_stdio(&mut cmd);
                match cmd.spawn() {
                    Ok(child) => {
                        let pid = child.id();
                        self.children.insert(
                            name.clone(),
                            ManagedPluginChild {
                                channel_id: cid.clone(),
                                digest: resolved.manifest.blob_digest.clone(),
                                data_dir: data_dir.clone(),
                                child,
                            },
                        );
                        self.last_errors.remove(&name);
                        statuses.push(ManagedPluginStatus {
                            name: name.clone(),
                            channel_id: cid.clone(),
                            data_dir: data_dir.to_string_lossy().to_string(),
                            rpc_addr: None,
                            pid: Some(pid),
                            running: true,
                            error: None,
                        });
                    }
                    Err(e) => {
                        let msg = format!("spawn managed plugin '{name}': {e}");
                        self.last_errors.insert(name.clone(), msg.clone());
                        statuses.push(ManagedPluginStatus {
                            name: name.clone(),
                            channel_id: cid.clone(),
                            data_dir: data_dir.to_string_lossy().to_string(),
                            rpc_addr: None,
                            pid: None,
                            running: false,
                            error: Some(msg),
                        });
                    }
                }
            } else if let Some(entry) = self.children.get(&name) {
                statuses.push(ManagedPluginStatus {
                    name: name.clone(),
                    channel_id: cid.clone(),
                    data_dir: entry.data_dir.to_string_lossy().to_string(),
                    rpc_addr: None,
                    pid: Some(entry.child.id()),
                    running: true,
                    error: None,
                });
            }
        }
        statuses
    }

    pub fn snapshot(&mut self) -> Vec<ManagedPluginStatus> {
        let mut out = Vec::new();
        for (name, entry) in &mut self.children {
            let alive = matches!(entry.child.try_wait(), Ok(None));
            out.push(ManagedPluginStatus {
                name: name.clone(),
                channel_id: entry.channel_id.clone(),
                data_dir: entry.data_dir.to_string_lossy().to_string(),
                rpc_addr: None,
                pid: alive.then(|| entry.child.id()),
                running: alive,
                error: None,
            });
        }
        out
    }
}

impl Drop for ManagedPluginManager {
    fn drop(&mut self) {
        self.stop_all();
    }
}

pub const PLUGIN_ROLLOUT_SCHEMA: &str = "dialtone.plugin.rollout.v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginSlot {
    A,
    B,
}

impl PluginSlot {
    pub fn other(self) -> Self {
        match self {
            PluginSlot::A => PluginSlot::B,
            PluginSlot::B => PluginSlot::A,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            PluginSlot::A => "slot-a",
            PluginSlot::B => "slot-b",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginRolloutState {
    pub schema: String,
    pub plugin: String,
    pub active_slot: PluginSlot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_slot: Option<PluginSlot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_digest: Option<String>,
    #[serde(default)]
    pub bad_digests: Vec<String>,
    pub last_rollout_unix: u64,
    #[serde(default)]
    pub last_outcome: String,
}

impl PluginRolloutState {
    pub fn new(plugin: &str) -> Self {
        Self {
            schema: PLUGIN_ROLLOUT_SCHEMA.to_string(),
            plugin: plugin.to_string(),
            active_slot: PluginSlot::A,
            active_digest: None,
            active_version: None,
            previous_slot: None,
            previous_digest: None,
            bad_digests: Vec::new(),
            last_rollout_unix: 0,
            last_outcome: "init".to_string(),
        }
    }

    pub fn record_bad_digest(&mut self, digest: &str) {
        if !self.bad_digests.iter().any(|d| d == digest) {
            self.bad_digests.push(digest.to_string());
            if self.bad_digests.len() > 32 {
                let drop_n = self.bad_digests.len() - 32;
                self.bad_digests.drain(..drop_n);
            }
        }
    }
}

pub fn rollout_state_path(plugins_dir: &Path, name: &str) -> PathBuf {
    plugins_dir.join(name).join("rollout.json")
}

pub fn slot_binary_path(plugins_dir: &Path, name: &str, slot: PluginSlot) -> PathBuf {
    let ext = if cfg!(windows) { ".exe" } else { "" };
    plugins_dir
        .join(name)
        .join("slots")
        .join(slot.as_str())
        .join(format!("dialtone-{name}{ext}"))
}

pub fn load_rollout_state(plugins_dir: &Path, name: &str) -> PluginRolloutState {
    let canonical = validate_plugin_name(name).unwrap_or_else(|_| name.to_string());
    let path = rollout_state_path(plugins_dir, &canonical);
    fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<PluginRolloutState>(&raw).ok())
        .filter(|s| s.schema == PLUGIN_ROLLOUT_SCHEMA && s.plugin == canonical)
        .unwrap_or_else(|| PluginRolloutState::new(&canonical))
}

pub fn save_rollout_state(plugins_dir: &Path, state: &PluginRolloutState) -> Result<(), String> {
    let path = rollout_state_path(plugins_dir, &state.plugin);
    let dir = path
        .parent()
        .ok_or_else(|| format!("invalid rollout state path {}", path.display()))?;
    fs::create_dir_all(dir).map_err(|e| format!("create rollout dir {}: {e}", dir.display()))?;
    let body =
        serde_json::to_vec_pretty(state).map_err(|e| format!("serialize rollout state: {e}"))?;
    let tmp = dir.join(format!("rollout.json.tmp.{}", std::process::id()));
    fs::write(&tmp, body).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, &path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("install rollout state {}: {e}", path.display())
    })
}

#[derive(Clone, Debug)]
pub struct PluginRolloutOptions {
    pub version: String,
    pub bytes: Vec<u8>,
    pub expected_sha256: Option<String>,
    pub expected_blake3: Option<String>,
    pub source_repo: Option<String>,
    pub offline_args: Vec<String>,
    pub canary_args: Vec<String>,
    pub canary_http_paths: Vec<String>,
    pub canary_timeout_secs: u64,
    pub force: bool,
}

impl PluginRolloutOptions {
    pub fn from_file(version: impl Into<String>, path: &Path) -> Result<Self, String> {
        let bytes =
            fs::read(path).map_err(|e| format!("read plugin candidate {}: {e}", path.display()))?;
        Ok(Self {
            version: version.into(),
            bytes,
            expected_sha256: None,
            expected_blake3: None,
            source_repo: None,
            offline_args: Vec::new(),
            canary_args: Vec::new(),
            canary_http_paths: Vec::new(),
            canary_timeout_secs: 10,
            force: false,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginRolloutReport {
    pub ok: bool,
    pub plugin: String,
    pub version: String,
    pub active_slot: PluginSlot,
    pub previous_slot: Option<PluginSlot>,
    pub staged_path: String,
    pub blob_digest: String,
    pub blake3_hash: String,
    pub offline_test_passed: bool,
    pub canary_probes_passed: usize,
    pub rolled_back: bool,
    pub elapsed_ms: u64,
}

fn run_plugin_args_probe(
    path: &Path,
    args: &[String],
    timeout: std::time::Duration,
) -> Result<(), String> {
    let mut child = Command::new(path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn {} {:?}: {e}", path.display(), args))?;
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                let out = child.wait_with_output().ok();
                let detail = out
                    .map(|o| {
                        let se = String::from_utf8_lossy(&o.stderr);
                        let so = String::from_utf8_lossy(&o.stdout);
                        format!("{se}{so}")
                    })
                    .unwrap_or_default();
                let trimmed = detail.trim();
                return Err(format!(
                    "{} {:?} exited with {status}{}",
                    path.display(),
                    args,
                    if trimmed.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", &trimmed[..trimmed.len().min(300)])
                    }
                ));
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{} {:?} timed out after {}s",
                        path.display(),
                        args,
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("wait {} {:?}: {e}", path.display(), args));
            }
        }
    }
}

fn probe_loopback_http_200(port: u16, path: &str) -> Result<(), String> {
    use std::io::Write;
    let addr = format!("127.0.0.1:{port}");
    let mut stream = std::net::TcpStream::connect_timeout(
        &addr.parse().map_err(|e| format!("addr {addr}: {e}"))?,
        std::time::Duration::from_millis(500),
    )
    .map_err(|e| format!("connect {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(2)));
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write GET {path}: {e}"))?;
    let mut buf = [0u8; 256];
    let n = stream
        .read(&mut buf)
        .map_err(|e| format!("read GET {path}: {e}"))?;
    let header = String::from_utf8_lossy(&buf[..n]);
    let status_line = header.lines().next().unwrap_or("");
    if status_line.contains(" 200 ") || status_line.ends_with(" 200") {
        Ok(())
    } else {
        Err(format!("GET {path} returned '{status_line}'"))
    }
}

fn run_loopback_http_canary(
    bin_path: &Path,
    canary_args: &[String],
    http_paths: &[String],
    timeout_secs: u64,
) -> Result<usize, String> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("bind ephemeral canary port: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("canary local_addr: {e}"))?
        .port();
    drop(listener);

    let expanded_args: Vec<String> = canary_args
        .iter()
        .map(|a| a.replace("{port}", &port.to_string()))
        .collect();
    let mut child = Command::new(bin_path)
        .args(&expanded_args)
        .env("DIALTONE_CANARY_PORT", port.to_string())
        .env("PORT", port.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            format!(
                "spawn canary {} {:?}: {e}",
                bin_path.display(),
                expanded_args
            )
        })?;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs.max(2));
    let mut last_err = "canary never became ready".to_string();
    let mut passed_all = false;
    while std::time::Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            last_err = format!("canary exited prematurely with {status}");
            break;
        }
        let mut ok_count = 0usize;
        let mut step_err: Option<String> = None;
        for p in http_paths {
            match probe_loopback_http_200(port, p) {
                Ok(()) => ok_count += 1,
                Err(e) => {
                    step_err = Some(e);
                    break;
                }
            }
        }
        if ok_count == http_paths.len() {
            passed_all = true;
            break;
        }
        if let Some(e) = step_err {
            last_err = e;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    let _ = child.kill();
    let _ = child.wait();
    if passed_all {
        Ok(http_paths.len())
    } else {
        Err(format!(
            "slot canary probe failed on 127.0.0.1:{port}: {last_err}"
        ))
    }
}

/// Zero-downtime A/B slot rollout for a standalone `blob-binary` plugin.
///
/// 1. Safety interlock: refuses rollout when `state_dir` indicates an armed robot.
/// 2. Stages candidate into the INACTIVE slot (`slot-a` / `slot-b`) while active slot stays live.
/// 3. Runs pre-cutover checks (`--version`/`--help`, optional offline self-test, optional loopback
///    HTTP canary) against the inactive slot binary. On any failure, marks the digest bad in
///    `rollout.json`, cleans up the inactive slot, and leaves the active slot untouched.
/// 4. Atomically cuts over `manifest.json` (preserving `manifest.prev.json` for instant rollback)
///    and updates `rollout.json` to flip active/previous slots.
/// 5. Runs optional `post_cutover_hook`; if it fails, automatically rolls back `manifest.json` and
///    `rollout.json` to the previous slot and marks the candidate digest bad.
pub fn rollout_plugin_ab(
    blobs: &Blobs,
    state_dir: &Path,
    plugins_dir: &Path,
    name: &str,
    opts: &PluginRolloutOptions,
    post_cutover_hook: Option<PluginVerifyHook<'_>>,
) -> Result<PluginRolloutReport, String> {
    let started = std::time::Instant::now();
    let canonical = validate_plugin_name(name)?;
    if crate::update::is_robot_armed(state_dir) {
        return Err(format!(
            "refused A/B rollout for '{canonical}': robot drives are armed (safety interlock)"
        ));
    }
    if opts.bytes.is_empty() || opts.bytes.len() > MAX_PLUGIN_BYTES {
        return Err(format!(
            "plugin '{canonical}' candidate size {} bytes is out of bounds (1..={MAX_PLUGIN_BYTES})",
            opts.bytes.len()
        ));
    }
    let observed_digest = digest_of(&opts.bytes);
    if let Some(ref exp) = opts.expected_sha256 {
        let norm = normalize_digest(exp)?;
        if observed_digest != norm {
            return Err(format!(
                "plugin '{canonical}' SHA-256 mismatch: expected {norm}, got {observed_digest}"
            ));
        }
    }
    let observed_blake3 = iroh_blobs::Hash::new(&opts.bytes).to_hex().to_string();
    if let Some(ref exp_b3) = opts.expected_blake3 {
        let clean = exp_b3.trim().to_ascii_lowercase();
        if !clean.is_empty() && observed_blake3 != clean {
            return Err(format!(
                "plugin '{canonical}' BLAKE3 mismatch: expected {clean}, got {observed_blake3}"
            ));
        }
    }

    let mut state = load_rollout_state(plugins_dir, &canonical);
    if !opts.force && state.bad_digests.iter().any(|d| d == &observed_digest) {
        return Err(format!(
            "plugin '{canonical}' candidate {observed_digest} is marked bad in rollout.json (pass --force to retry)"
        ));
    }

    let current_manifest = load_plugin_manifest(plugins_dir, &canonical).ok();
    let target_slot = if current_manifest.is_some() {
        state.active_slot.other()
    } else {
        PluginSlot::A
    };
    let slot_bin = slot_binary_path(plugins_dir, &canonical, target_slot);
    if let Some(parent) = slot_bin.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create slot dir {}: {e}", parent.display()))?;
    }
    let tmp_slot = slot_bin.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp_slot, &opts.bytes)
        .map_err(|e| format!("write inactive slot binary {}: {e}", tmp_slot.display()))?;
    finalize_staged_binary(&tmp_slot, &slot_bin)?;

    // Pre-cutover checks run strictly on the inactive slot while the active slot stays live.
    let probe_manifest = PluginManifest {
        schema: PLUGIN_MANIFEST_SCHEMA.to_string(),
        name: canonical.clone(),
        version: opts.version.trim().to_string(),
        kind: "blob-binary".to_string(),
        description: String::new(),
        protocols: Vec::new(),
        blob_digest: observed_digest.clone(),
        blake3_hash: observed_blake3.clone(),
        bytes: opts.bytes.len() as u64,
        entrypoint: None,
        ticket_uri: None,
        source_repo: opts.source_repo.clone(),
        installed_at_unix: now_unix(),
    };

    let mut offline_passed = false;
    let mut canary_probes_passed = 0usize;
    let pre_check: Result<(), String> = (|| {
        verify_staged_plugin_binary(&probe_manifest, Some(&slot_bin))?;
        if !opts.offline_args.is_empty() {
            let timeout = std::time::Duration::from_secs(opts.canary_timeout_secs.max(5));
            run_plugin_args_probe(&slot_bin, &opts.offline_args, timeout)?;
            offline_passed = true;
        }
        if !opts.canary_http_paths.is_empty() {
            canary_probes_passed = run_loopback_http_canary(
                &slot_bin,
                &opts.canary_args,
                &opts.canary_http_paths,
                opts.canary_timeout_secs,
            )?;
        }
        Ok(())
    })();

    if let Err(err) = pre_check {
        let _ = fs::remove_file(&slot_bin);
        state.record_bad_digest(&observed_digest);
        state.last_rollout_unix = now_unix();
        state.last_outcome = format!("rejected_pre_cutover: {err}");
        let _ = save_rollout_state(plugins_dir, &state);
        return Err(format!(
            "pre-cutover {} check failed for '{canonical}' (active slot {} untouched): {err}",
            target_slot.as_str(),
            state.active_slot.as_str()
        ));
    }

    // Atomic cutover into manifest.json (preserving manifest.prev.json if updating).
    let prev_slot_before = current_manifest.as_ref().map(|_| state.active_slot);
    let prev_digest_before = current_manifest
        .as_ref()
        .map(|m| m.blob_digest.clone())
        .or_else(|| state.active_digest.clone());

    let cutover_res: Result<PluginManifest, String> = if let Some(ref current) = current_manifest {
        let payload = PluginUpdatePayload {
            target_version: opts.version.trim(),
            bytes: &opts.bytes,
            expected_sha256: Some(&observed_digest),
            expected_blake3: Some(&observed_blake3),
            expected_size: Some(opts.bytes.len() as u64),
            source_repo: opts.source_repo.clone(),
        };
        update_installed_plugin_from_bytes(blobs, plugins_dir, current, &payload, post_cutover_hook)
    } else {
        let installed = install_plugin_from_bytes(
            blobs,
            plugins_dir,
            &canonical,
            "blob-binary",
            &format!("Standalone blob-backed Dialtone plugin binary '{canonical}'"),
            Vec::new(),
            &opts.bytes,
            None,
        )?;
        let mut updated = installed;
        updated.version = opts.version.trim().to_string();
        updated.source_repo = opts.source_repo.clone();
        let short_hex = updated
            .blob_digest
            .strip_prefix("sha256:")
            .unwrap_or(&updated.blob_digest);
        let short = &short_hex[..short_hex.len().min(12)];
        let ext = if cfg!(windows) { ".exe" } else { "" };
        updated.entrypoint = Some(format!("bin/dialtone-{canonical}-{short}{ext}"));
        write_manifest(plugins_dir, &updated)?;
        if let Some(hook) = post_cutover_hook {
            if let Err(err) = hook(&updated, Some(&slot_bin)) {
                let _ = remove_installed_plugin(plugins_dir, &canonical);
                return Err(err);
            }
        }
        Ok(updated)
    };

    match cutover_res {
        Ok(new_manifest) => {
            state.previous_slot = prev_slot_before;
            state.previous_digest = prev_digest_before;
            state.active_slot = target_slot;
            state.active_digest = Some(new_manifest.blob_digest.clone());
            state.active_version = Some(new_manifest.version.clone());
            state.last_rollout_unix = now_unix();
            state.last_outcome = format!("promoted_{}", target_slot.as_str());
            save_rollout_state(plugins_dir, &state)?;
            Ok(PluginRolloutReport {
                ok: true,
                plugin: canonical,
                version: new_manifest.version,
                active_slot: target_slot,
                previous_slot: prev_slot_before,
                staged_path: slot_bin.display().to_string(),
                blob_digest: new_manifest.blob_digest,
                blake3_hash: new_manifest.blake3_hash,
                offline_test_passed: offline_passed,
                canary_probes_passed,
                rolled_back: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
            })
        }
        Err(err) => {
            let _ = fs::remove_file(&slot_bin);
            state.record_bad_digest(&observed_digest);
            state.last_rollout_unix = now_unix();
            state.last_outcome = format!("rolled_back_post_cutover: {err}");
            let _ = save_rollout_state(plugins_dir, &state);
            Err(format!(
                "post-cutover check failed for '{canonical}' (automatically rolled back to {}): {err}",
                state.active_slot.as_str()
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::{build_endpoint_builder, IrohTransportConfig};
    use iroh::address_lookup::memory::MemoryLookup;
    use iroh::protocol::Router;
    use iroh_blobs::BlobsProtocol;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn updater_accepts_published_go_plugin_asset_names() {
        let cases = [
            ("linux", "x86_64", "dialtone-logs-linux-amd64"),
            ("linux", "aarch64", "dialtone-logs-linux-arm64"),
            ("macos", "aarch64", "dialtone-logs-darwin-arm64"),
            ("windows", "x86_64", "dialtone-logs-windows-amd64.exe"),
        ];
        for (os, arch, go_name) in cases {
            let names = plugin_asset_candidates_for("logs", os, arch).unwrap();
            assert!(
                names.iter().any(|n| n == go_name),
                "{os}/{arch} candidates {names:?} do not include {go_name}"
            );
        }
    }

    fn temp_plugin_env(tag: &str) -> (PathBuf, PathBuf, Blobs) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "dialtone-plugin-test-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let store_dir = root.join("blobs");
        let plugins_dir = root.join("plugins");
        let blobs = Blobs::open_blocking(&store_dir).expect("open blob store");
        (root, plugins_dir, blobs)
    }

    #[test]
    fn plugin_name_validation_rejects_traversal_and_bad_chars() {
        assert_eq!(validate_plugin_name("shell").unwrap(), "shell");
        assert_eq!(
            validate_plugin_name("  My-Plugin_1 ").unwrap(),
            "my-plugin_1"
        );
        for bad in [
            "",
            "../shell",
            "a/b",
            "a\\b",
            "-leading-dash",
            "has space",
            "semi;colon",
            &"a".repeat(65),
        ] {
            assert!(
                validate_plugin_name(bad).is_err(),
                "expected invalid name {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn plugin_pack_and_install_stores_verified_blob_in_iroh_store() {
        let (root, plugins_dir, blobs) = temp_plugin_env("pack");
        let manifest = install_builtin_plugin(&blobs, &plugins_dir, "shell").unwrap();
        assert_eq!(manifest.name, "shell");
        assert_eq!(manifest.kind, "builtin-protocol");
        assert!(manifest.protocols.iter().any(|p| p == "dialtone/shell/1"));
        assert!(blobs.has_blocking(&manifest.blob_digest));
        assert!(is_plugin_installed_and_verified(
            &blobs,
            &plugins_dir,
            "shell"
        ));
        blobs.close_blocking();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plugin_tamper_detection_fails_closed_on_digest_mismatch() {
        let (root, plugins_dir, blobs) = temp_plugin_env("tamper");
        let mut manifest = install_builtin_plugin(&blobs, &plugins_dir, "shell").unwrap();
        // Tamper manifest to reference a different digest not matching the blob.
        manifest.blob_digest = digest_of(b"tampered payload");
        write_manifest(&plugins_dir, &manifest).unwrap();

        assert!(!is_plugin_installed_and_verified(
            &blobs,
            &plugins_dir,
            "shell"
        ));
        let err = verify_installed_plugin(&blobs, &plugins_dir, "shell").unwrap_err();
        assert!(
            err.contains("missing from store") || err.contains("mismatch"),
            "{err}"
        );

        // Also test size tampering while digest is present in store.
        let mut good = install_builtin_plugin(&blobs, &plugins_dir, "shell").unwrap();
        good.bytes += 42;
        write_manifest(&plugins_dir, &good).unwrap();
        let err = verify_installed_plugin(&blobs, &plugins_dir, "shell").unwrap_err();
        assert!(err.contains("size mismatch"), "{err}");

        blobs.close_blocking();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plugin_list_info_and_remove_lifecycle() {
        let (root, plugins_dir, blobs) = temp_plugin_env("lifecycle");
        install_builtin_plugin(&blobs, &plugins_dir, "shell").unwrap();
        let custom_file = root.join("custom.bin");
        fs::write(&custom_file, b"custom-plugin-bytes-v1").unwrap();
        install_plugin_from_file(&blobs, &plugins_dir, "custom-tool", &custom_file).unwrap();

        let list = list_installed_plugins(&blobs, &plugins_dir).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].manifest.name, "custom-tool");
        assert!(list[0].verified);
        assert_eq!(list[1].manifest.name, "shell");
        assert!(list[1].verified);

        remove_installed_plugin(&plugins_dir, "custom-tool").unwrap();
        let list2 = list_installed_plugins(&blobs, &plugins_dir).unwrap();
        assert_eq!(list2.len(), 1);
        assert_eq!(list2[0].manifest.name, "shell");

        blobs.close_blocking();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plugin_install_from_remote_peer_over_iroh_blobs_quic() {
        let (root_a, plugins_a, blobs_a) = temp_plugin_env("peer-a");
        let (root_b, plugins_b, blobs_b) = temp_plugin_env("peer-b");

        let rt = tokio::runtime::Runtime::new().unwrap();
        let (store_a, store_b, router_a) = rt.block_on(async {
            let bind = || async {
                build_endpoint_builder(&IrohTransportConfig::local_offline())
                    .unwrap()
                    .bind()
                    .await
                    .unwrap()
            };
            let (ep_a, ep_b) = (bind().await, bind().await);
            let router_a = Router::builder(ep_a.clone())
                .accept(iroh_blobs::ALPN, BlobsProtocol::new(blobs_a.api(), None))
                .spawn();
            let cfg = IrohTransportConfig::local_offline();
            let store_a = Store::new(ep_a, blobs_a.clone(), MemoryLookup::new(), cfg.clone());
            let lookup_b = MemoryLookup::new();
            ep_b.address_lookup().unwrap().add(lookup_b.clone());
            let store_b = Store::new(ep_b, blobs_b.clone(), lookup_b, cfg);
            (store_a, store_b, router_a)
        });

        install_builtin_plugin(&blobs_a, &plugins_a, "shell").unwrap();
        let shared = share_installed_plugin(&store_a, &plugins_a, "shell").unwrap();
        assert!(
            !shared.ticket_uri.is_empty() && shared.ticket_uri.contains("blob"),
            "ticket={}",
            shared.ticket_uri
        );

        // Node B installs `shell` purely from Node A's blob ticket over QUIC!
        let installed_b =
            install_plugin_from_ticket(&store_b, &plugins_b, "shell", &shared.ticket_uri, false)
                .unwrap();
        assert_eq!(installed_b.name, "shell");
        assert_eq!(installed_b.blob_digest, shared.blob_digest);
        assert!(is_plugin_installed_and_verified(
            &blobs_b, &plugins_b, "shell"
        ));

        rt.block_on(async {
            let _ = router_a.shutdown().await;
        });
        drop((store_a, store_b));
        blobs_a.close_blocking();
        blobs_b.close_blocking();
        let _ = fs::remove_dir_all(&root_a);
        let _ = fs::remove_dir_all(&root_b);
    }

    fn write_test_plugin(
        plugins_dir: &Path,
        name: &str,
        script_unix: &str,
        script_windows: &str,
        entrypoint_override: Option<&str>,
    ) -> (PathBuf, PluginManifest) {
        let dir = plugins_dir.join(name);
        fs::create_dir_all(&dir).unwrap();
        let (filename, body, entrypoint) = if cfg!(windows) {
            let fname = format!("dialtone-{name}.cmd");
            let ep = entrypoint_override
                .map(str::to_string)
                .or_else(|| Some(fname.clone()));
            (fname, script_windows.as_bytes().to_vec(), ep)
        } else {
            let fname = format!("dialtone-{name}");
            (
                fname,
                script_unix.as_bytes().to_vec(),
                entrypoint_override.map(str::to_string),
            )
        };
        let bin_path = dir.join(&filename);
        fs::write(&bin_path, &body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let manifest = PluginManifest {
            schema: PLUGIN_MANIFEST_SCHEMA.to_string(),
            name: name.to_string(),
            version: "0.1.0".to_string(),
            kind: "blob-binary".to_string(),
            description: format!("test plugin {name}"),
            protocols: Vec::new(),
            blob_digest: digest_of(&body),
            blake3_hash: "00".repeat(32),
            bytes: body.len() as u64,
            entrypoint,
            ticket_uri: None,
            source_repo: None,
            installed_at_unix: now_unix(),
        };
        write_manifest(plugins_dir, &manifest).unwrap();
        (bin_path, manifest)
    }

    #[test]
    fn dispatch_found_verifies_digest_and_passes_args_and_env() {
        let (root, plugins_dir, blobs) = temp_plugin_env("dispatch-found");
        blobs.close_blocking();

        write_test_plugin(
            &plugins_dir,
            "task",
            "#!/bin/sh\nprintf 'NODE=%s\\nAPI=%s\\nHOME=%s\\nNAME=%s\\nSECRET=%s\\nARGS=%s\\n' \"$DIALTONE_NODE\" \"$DIALTONE_API\" \"$DIALTONE_HOME\" \"$DIALTONE_PLUGIN_NAME\" \"$DIALTONE_SECRET\" \"$*\"\n",
            "@echo off\r\necho NODE=%DIALTONE_NODE%\r\necho API=%DIALTONE_API%\r\necho HOME=%DIALTONE_HOME%\r\necho NAME=%DIALTONE_PLUGIN_NAME%\r\necho SECRET=%DIALTONE_SECRET%\r\necho ARGS=%*\r\n",
            None,
        );

        let ctx = PluginDispatchContext {
            state_dir: root.clone(),
            plugins_dir: plugins_dir.clone(),
            api_url: "http://127.0.0.1:8788".to_string(),
            node_name: "alpha".to_string(),
            channel_keys: None,
        };
        let resolved = resolve_plugin_binary(&plugins_dir, "task").unwrap();
        let args = vec![
            "list".to_string(),
            "--json".to_string(),
            "--help".to_string(),
            "hello world".to_string(),
        ];
        let mut cmd = build_plugin_command(&ctx, &resolved, &args);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let out = cmd.output().expect("run dispatched plugin");
        assert!(
            out.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("NODE=alpha"), "{stdout}");
        assert!(stdout.contains("API=http://127.0.0.1:8788"), "{stdout}");
        assert!(
            stdout.contains(&format!("HOME={}", root.display())),
            "{stdout}"
        );
        assert!(stdout.contains("NAME=task"), "{stdout}");
        assert!(
            stdout.contains("SECRET=\n") || stdout.contains("SECRET=\r\n"),
            "{stdout}"
        );
        assert!(
            stdout.contains("ARGS=list --json --help hello world")
                || stdout.contains("ARGS=list --json --help \"hello world\""),
            "{stdout}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_not_found_lists_installed_plugins() {
        let (root, plugins_dir, blobs) = temp_plugin_env("dispatch-not-found");
        blobs.close_blocking();

        let empty_err = resolve_plugin_binary(&plugins_dir, "missing").unwrap_err();
        match empty_err {
            PluginDispatchError::NotFound(msg) => {
                assert!(msg.contains("unknown command 'missing'"), "{msg}");
                assert!(msg.contains("no plugins installed"), "{msg}");
            }
            other => panic!("expected NotFound, got {other:?}"),
        }

        write_test_plugin(
            &plugins_dir,
            "task",
            "#!/bin/sh\nexit 0\n",
            "@echo off\r\nexit /b 0\r\n",
            None,
        );
        write_test_plugin(
            &plugins_dir,
            "alpha",
            "#!/bin/sh\nexit 0\n",
            "@echo off\r\nexit /b 0\r\n",
            None,
        );

        let err = resolve_plugin_binary(&plugins_dir, "missing").unwrap_err();
        match err {
            PluginDispatchError::NotFound(msg) => {
                assert!(msg.contains("unknown command 'missing'"), "{msg}");
                assert!(msg.contains("alpha, task"), "{msg}");
            }
            other => panic!("expected NotFound, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_refuses_digest_mismatch_and_size_mismatch() {
        let (root, plugins_dir, blobs) = temp_plugin_env("dispatch-tamper");
        blobs.close_blocking();

        let (bin_path, mut manifest) = write_test_plugin(
            &plugins_dir,
            "task",
            "#!/bin/sh\necho ok\n",
            "@echo off\r\necho ok\r\n",
            None,
        );

        // Tamper the binary on disk after manifest write.
        fs::write(&bin_path, b"#!/bin/sh\necho tampered\n").unwrap();
        let err = resolve_plugin_binary(&plugins_dir, "task").unwrap_err();
        match err {
            PluginDispatchError::Refused(msg) => {
                assert!(msg.contains("digest mismatch"), "{msg}");
            }
            other => panic!("expected Refused on digest mismatch, got {other:?}"),
        }

        // Restore bytes matching digest, but tamper expected byte size in manifest.
        let bytes = b"#!/bin/sh\necho ok\n";
        fs::write(&bin_path, bytes).unwrap();
        manifest.blob_digest = digest_of(bytes);
        manifest.bytes = (bytes.len() as u64) + 10;
        write_manifest(&plugins_dir, &manifest).unwrap();
        let size_err = resolve_plugin_binary(&plugins_dir, "task").unwrap_err();
        match size_err {
            PluginDispatchError::Refused(msg) => {
                assert!(msg.contains("size mismatch"), "{msg}");
            }
            other => panic!("expected Refused on size mismatch, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_builtin_commands_always_win_over_plugin_names() {
        let (root, plugins_dir, blobs) = temp_plugin_env("dispatch-builtin");
        blobs.close_blocking();

        for builtin in ["status", "exec", "plugin", "channel", "shell", "up", "help"] {
            assert!(is_builtin_command(builtin), "missing builtin {builtin}");
            assert!(
                is_builtin_command(&builtin.to_ascii_uppercase()),
                "case-insensitive check failed for {builtin}"
            );
        }
        assert!(!is_builtin_command("task"));

        // Even if a valid plugin directory named "status" exists, dispatch refuses it.
        write_test_plugin(
            &plugins_dir,
            "status",
            "#!/bin/sh\necho hijacked\n",
            "@echo off\r\necho hijacked\r\n",
            None,
        );
        let err = resolve_plugin_binary(&plugins_dir, "status").unwrap_err();
        match err {
            PluginDispatchError::Refused(msg) => {
                assert!(msg.contains("built-in"), "{msg}");
            }
            other => panic!("expected Refused for builtin name, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_passes_through_exit_code() {
        let (root, plugins_dir, blobs) = temp_plugin_env("dispatch-exit");
        blobs.close_blocking();

        write_test_plugin(
            &plugins_dir,
            "exiter",
            "#!/bin/sh\nexit \"$1\"\n",
            "@echo off\r\nexit /b %1\r\n",
            None,
        );
        let ctx = PluginDispatchContext {
            state_dir: root.clone(),
            plugins_dir: plugins_dir.clone(),
            api_url: "http://127.0.0.1:8788".to_string(),
            node_name: "alpha".to_string(),
            channel_keys: None,
        };
        assert_eq!(
            dispatch_plugin(&ctx, "exiter", &["0".to_string()]).unwrap(),
            0
        );
        assert_eq!(
            dispatch_plugin(&ctx, "exiter", &["42".to_string()]).unwrap(),
            42
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_rejects_entrypoint_path_traversal() {
        let (root, plugins_dir, blobs) = temp_plugin_env("dispatch-traversal");
        blobs.close_blocking();

        write_test_plugin(
            &plugins_dir,
            "evil",
            "#!/bin/sh\nexit 0\n",
            "@echo off\r\nexit /b 0\r\n",
            Some("../outside"),
        );
        let err = resolve_plugin_binary(&plugins_dir, "evil").unwrap_err();
        match err {
            PluginDispatchError::Refused(msg) => {
                assert!(msg.contains("cannot escape"), "{msg}");
            }
            other => panic!("expected Refused on traversal, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_passes_derived_channel_plugin_key_differs_per_plugin_and_channel_and_hides_secret()
    {
        let (root, plugins_dir, blobs) = temp_plugin_env("dispatch-channel-keys");
        blobs.close_blocking();

        let unix_script = "#!/bin/sh\nprintf 'CID=%s\\nPKEY=%s\\nDDIR=%s\\nSEC=%s\\n' \"$DIALTONE_CHANNEL_ID\" \"$DIALTONE_CHANNEL_PLUGIN_KEY\" \"$DIALTONE_CHANNEL_DATA_DIR\" \"$DIALTONE_SECRET\"\n";
        let win_script = "@echo off\r\necho CID=%DIALTONE_CHANNEL_ID%\r\necho PKEY=%DIALTONE_CHANNEL_PLUGIN_KEY%\r\necho DDIR=%DIALTONE_CHANNEL_DATA_DIR%\r\necho SEC=%DIALTONE_SECRET%\r\n";

        write_test_plugin(&plugins_dir, "task", unix_script, win_script, None);
        write_test_plugin(&plugins_dir, "agent", unix_script, win_script, None);

        let raw_secret_a = "dt-Channel_Alpha_Secret_2026_Test!";
        let raw_secret_b = "dt-Channel_Beta_Secret_2026_Test!";
        let keys_a = crate::mesh::derive_channel_keys_v2("alpha", raw_secret_a);
        let keys_b = crate::mesh::derive_channel_keys_v2("beta", raw_secret_b);

        let run_for =
            |plugin: &str, keys: &crate::mesh::ChannelKeys| -> (String, String, String, String) {
                let ctx = PluginDispatchContext {
                    state_dir: root.clone(),
                    plugins_dir: plugins_dir.clone(),
                    api_url: "http://127.0.0.1:8788".to_string(),
                    node_name: "node-alpha".to_string(),
                    channel_keys: Some(keys.clone()),
                };
                let resolved = resolve_plugin_binary(&plugins_dir, plugin).unwrap();
                let mut cmd = build_plugin_command(&ctx, &resolved, &[]);
                cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
                let out = cmd.output().expect("run plugin");
                assert!(
                    out.status.success(),
                    "stderr={}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let stdout = String::from_utf8_lossy(&out.stdout);
                let mut cid = String::new();
                let mut pkey = String::new();
                let mut ddir = String::new();
                let mut sec = String::new();
                for line in stdout.lines() {
                    if let Some(v) = line.strip_prefix("CID=") {
                        cid = v.trim().to_string();
                    } else if let Some(v) = line.strip_prefix("PKEY=") {
                        pkey = v.trim().to_string();
                    } else if let Some(v) = line.strip_prefix("DDIR=") {
                        ddir = v.trim().to_string();
                    } else if let Some(v) = line.strip_prefix("SEC=") {
                        sec = v.trim().to_string();
                    }
                }
                (cid, pkey, ddir, sec)
            };

        let (cid_a_task, key_a_task, ddir_a_task, sec_a_task) = run_for("task", &keys_a);
        let (cid_a_agent, key_a_agent, ddir_a_agent, _) = run_for("agent", &keys_a);
        let (cid_b_task, key_b_task, ddir_b_task, _) = run_for("task", &keys_b);

        assert_eq!(cid_a_task, keys_a.fingerprint());
        assert_eq!(cid_a_agent, keys_a.fingerprint());
        assert_eq!(cid_b_task, keys_b.fingerprint());
        assert_ne!(cid_a_task, cid_b_task);

        // Derived keys are 64-char hex, distinct per plugin and per channel, never raw secret or enc_key.
        for k in [&key_a_task, &key_a_agent, &key_b_task] {
            assert_eq!(k.len(), 64, "expected 32-byte hex key");
            assert!(k.bytes().all(|b| b.is_ascii_hexdigit()));
            assert!(!k.contains(raw_secret_a));
            assert!(!k.contains(raw_secret_b));
        }
        assert_ne!(
            key_a_task, key_a_agent,
            "different plugins must get different keys"
        );
        assert_ne!(
            key_a_task, key_b_task,
            "different channels must get different keys"
        );
        assert_ne!(key_a_task, crate::hex_encode(&keys_a.enc_key));
        assert_ne!(key_a_task, crate::hex_encode(&keys_a.auth_key));

        // Data dirs are channel-scoped and plugin-scoped.
        assert_eq!(
            PathBuf::from(&ddir_a_task),
            crate::mesh::channel_plugin_data_dir(&root, &cid_a_task, "task")
        );
        assert_eq!(
            PathBuf::from(&ddir_a_agent),
            crate::mesh::channel_plugin_data_dir(&root, &cid_a_agent, "agent")
        );
        assert_eq!(
            PathBuf::from(&ddir_b_task),
            crate::mesh::channel_plugin_data_dir(&root, &cid_b_task, "task")
        );
        assert_ne!(ddir_a_task, ddir_b_task);

        // Raw secret is never passed.
        assert!(sec_a_task.is_empty(), "raw secret leaked: {sec_a_task}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn download_verified_plugin_from_urls_uses_preconfigured_tls_without_panic() {
        // Bind a closed/unreachable loopback port so the client builds and attempts a request
        // without needing external internet, verifying reqwest::Client::builder() does NOT panic
        // with "No rustls crypto provider is configured".
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let urls = vec![(
            format!("http://127.0.0.1:{port}/dialtone-assembler-linux-amd64"),
            format!("http://127.0.0.1:{port}/dialtone-assembler-linux-amd64.sha256"),
        )];
        let err = download_verified_plugin_from_urls(&urls, "dialtone-assembler-linux-amd64")
            .expect_err("expected connection refused, not Ok");
        assert!(
            err.contains("GET http://127.0.0.1:"),
            "expected HTTP transport error (proving client built cleanly), got: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ab_rollout_stages_inactive_slot_promotes_rejects_bad_and_rolls_back() {
        let root = std::env::temp_dir().join(format!(
            "dialtone-ab-rollout-test-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let _ = fs::remove_dir_all(&root);
        let state_dir = root.join("state");
        let store_dir = state_dir.join("store");
        let plugins_dir = plugins_dir_for_store(&store_dir);
        fs::create_dir_all(&state_dir).unwrap();
        let blobs = futures_lite::future::block_on(Blobs::open(&store_dir)).unwrap();

        let good_v1 = b"#!/bin/sh\nif [ \"$1\" = \"test\" ]; then echo '{\"ok\":true}'; exit 0; fi\necho 'v1.0.0'\nexit 0\n".to_vec();
        let good_v2 = b"#!/bin/sh\nif [ \"$1\" = \"test\" ]; then echo '{\"ok\":true}'; exit 0; fi\necho 'v2.0.0'\nexit 0\n".to_vec();
        let bad_offline = b"#!/bin/sh\nif [ \"$1\" = \"test\" ]; then echo 'offline fail' >&2; exit 2; fi\necho 'v2.1.0-bad'\nexit 0\n".to_vec();
        let good_v3 = b"#!/bin/sh\nif [ \"$1\" = \"test\" ]; then echo '{\"ok\":true}'; exit 0; fi\necho 'v3.0.0'\nexit 0\n".to_vec();

        // 1. Initial rollout installs into slot-a.
        let mut opts1 = PluginRolloutOptions {
            version: "1.0.0".to_string(),
            bytes: good_v1.clone(),
            expected_sha256: None,
            expected_blake3: None,
            source_repo: Some("robot-chat".to_string()),
            offline_args: vec!["test".to_string(), "--offline".to_string()],
            canary_args: Vec::new(),
            canary_http_paths: Vec::new(),
            canary_timeout_secs: 5,
            force: false,
        };
        let r1 = rollout_plugin_ab(&blobs, &state_dir, &plugins_dir, "robot-chat", &opts1, None)
            .expect("v1 rollout should succeed");
        assert_eq!(r1.active_slot, PluginSlot::A);
        assert!(r1.offline_test_passed);
        assert_eq!(r1.version, "1.0.0");

        // 2. Armed robot safety interlock blocks rollout completely.
        fs::write(state_dir.join("robot.armed"), "1").unwrap();
        opts1.version = "2.0.0".to_string();
        opts1.bytes = good_v2.clone();
        let armed_err =
            rollout_plugin_ab(&blobs, &state_dir, &plugins_dir, "robot-chat", &opts1, None)
                .expect_err("armed robot must block rollout");
        assert!(armed_err.contains("safety interlock"), "got: {armed_err}");
        let _ = fs::remove_file(state_dir.join("robot.armed"));

        // 3. Second good rollout flips from slot-a to slot-b while preserving manifest.prev.json.
        let r2 = rollout_plugin_ab(&blobs, &state_dir, &plugins_dir, "robot-chat", &opts1, None)
            .expect("v2 rollout should flip to slot-b");
        assert_eq!(r2.active_slot, PluginSlot::B);
        assert_eq!(r2.previous_slot, Some(PluginSlot::A));
        assert_eq!(
            load_plugin_manifest(&plugins_dir, "robot-chat")
                .unwrap()
                .version,
            "2.0.0"
        );

        // 4. Candidate failing pre-cutover offline self-test is rejected, recorded in bad_digests,
        // and leaves active slot-b (v2.0.0) untouched!
        let mut opts_bad = opts1.clone();
        opts_bad.version = "2.1.0".to_string();
        opts_bad.bytes = bad_offline.clone();
        let bad_err = rollout_plugin_ab(
            &blobs,
            &state_dir,
            &plugins_dir,
            "robot-chat",
            &opts_bad,
            None,
        )
        .expect_err("failing offline test must abort before cutover");
        assert!(
            bad_err.contains("pre-cutover slot-a check failed"),
            "got: {bad_err}"
        );
        assert_eq!(
            load_plugin_manifest(&plugins_dir, "robot-chat")
                .unwrap()
                .version,
            "2.0.0"
        );
        // Retrying same bad digest without --force is immediately refused.
        let repeat_err = rollout_plugin_ab(
            &blobs,
            &state_dir,
            &plugins_dir,
            "robot-chat",
            &opts_bad,
            None,
        )
        .expect_err("known bad digest must be skipped without --force");
        assert!(repeat_err.contains("marked bad"), "got: {repeat_err}");

        // 5. Post-cutover failure automatically rolls back manifest.json to v2.0.0 on slot-b.
        let mut opts3 = opts1.clone();
        opts3.version = "3.0.0".to_string();
        opts3.bytes = good_v3;
        let fail_hook = |_m: &PluginManifest, _p: Option<&Path>| -> Result<(), String> {
            Err("live /api/health returned 503".to_string())
        };
        let post_err = rollout_plugin_ab(
            &blobs,
            &state_dir,
            &plugins_dir,
            "robot-chat",
            &opts3,
            Some(&fail_hook),
        )
        .expect_err("post-cutover failure must trigger auto-rollback");
        assert!(
            post_err.contains("automatically rolled back"),
            "got: {post_err}"
        );
        assert_eq!(
            load_plugin_manifest(&plugins_dir, "robot-chat")
                .unwrap()
                .version,
            "2.0.0"
        );
        assert_eq!(
            load_rollout_state(&plugins_dir, "robot-chat").active_slot,
            PluginSlot::B
        );

        blobs.close_blocking();
        let _ = fs::remove_dir_all(&root);
    }
}
